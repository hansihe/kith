//! The offline screen's logic, for every shell: when an app's main
//! document fails to load, what the screen says and when the page is
//! loaded again.
//!
//! Sans I/O: the shell reports what happens ([`Recovery::failed`],
//! [`Recovery::loaded`], the server's state, the answer to a retry, the
//! user's Try again, the window coming to the front) with the time on its
//! own monotonic clock, and gets back a [`RecoveryUpdate`]: what to show,
//! what to do now ([`RecoveryAction`]), and when to call
//! [`Recovery::tick`] next. The shell draws the screen and words it ("this
//! phone", "this Mac").
//!
//! There is one retry loop, and it is the tunnel's: it dials an
//! unreachable server again in the background (2 s doubling to 30 s, and
//! at once on a network change). This follows its state and loads the
//! page again as soon as the server is connected. On top of that:
//!
//! - Try again (the button, the window coming to the front) dials at once;
//! - while the window is in the front, a dial every [`KEEP_TRYING_MS`]
//!   keeps the server in use: the tunnel stops dialling a server nobody
//!   has used for five minutes;
//! - a page that fails while the server answers (the tunnel can't see why:
//!   the app behind the server is down, say) is loaded again after 5 s,
//!   doubling to 60 s.

use std::mem::discriminant;
use std::sync::Mutex;

use tracing::info;

use crate::ConnectionState;

/// The first wait before loading a page again that failed while its
/// server answers; it doubles up to [`MAX_RELOAD_MS`].
pub const FIRST_RELOAD_MS: i64 = 5_000;
pub const MAX_RELOAD_MS: i64 = 60_000;
/// Below the tunnel's five idle minutes, after which it stops dialling.
pub const KEEP_TRYING_MS: i64 = 4 * 60_000;
/// How long a reload may take before it counts as failed.
pub const LOAD_TIMEOUT_MS: i64 = 60_000;

/// Why the page isn't showing.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum OfflineStatus {
    /// Not known yet: the server is being checked.
    Unknown,
    /// The server doesn't answer; the tunnel keeps trying. `reason` is
    /// for small print.
    Unreachable { reason: String },
    /// The server answers and doesn't know this device: it needs a new
    /// invite.
    NotPaired,
    /// The server answers, but the page failed anyway.
    LoadFailed { detail: String },
}

/// What the offline screen shows.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct OfflineView {
    pub status: OfflineStatus,
    /// The page to load again.
    pub uri: String,
    /// Dialling or loading right now: Try again is off.
    pub checking: bool,
    /// When the page is loaded again (the shell's clock), for
    /// [`OfflineStatus::LoadFailed`]; otherwise the tunnel's dialling
    /// decides, and the screen says when the server was last seen.
    pub retry_at_ms: Option<i64>,
}

/// What the shell is to do now.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum RecoveryAction {
    /// Dial the server now (`Tunnel::retry`) and report its answer to
    /// [`Recovery::retried`] (an error as `Unreachable`).
    Retry,
    /// Load `uri` in the window. Success comes as [`Recovery::loaded`], a
    /// failure as [`Recovery::failed`].
    Load { uri: String },
}

/// The outcome of every call.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct RecoveryUpdate {
    /// The offline screen, or none: the page (or the connecting screen).
    pub offline: Option<OfflineView>,
    pub actions: Vec<RecoveryAction>,
    /// When to call [`Recovery::tick`] (the shell's clock), if at all.
    /// Each update replaces the last one's.
    pub wake_at_ms: Option<i64>,
}

/// What the screen waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    /// The answer to a [`RecoveryAction::Retry`].
    Retry,
    /// The outcome of a [`RecoveryAction::Load`], until `deadline`.
    Load { deadline: i64 },
    /// A change of the server's state, Try again, or `until`.
    News { until: Option<i64> },
}

struct Screen {
    view: OfflineView,
    wait: Wait,
    /// The last failure, not yet shown: the page isn't loaded again
    /// before it has been (and the wait after it is over).
    failure: Option<String>,
    backoff: i64,
    retry_asked: bool,
    /// The server's state changed (or Try again) while waiting for
    /// something else: looked at once that is over.
    poked: bool,
}

struct Inner {
    connection: Option<ConnectionState>,
    foreground: bool,
    screen: Option<Screen>,
}

/// The offline screen of one window. Every call returns what to show and
/// do; see the [module docs](self).
#[derive(uniffi::Object)]
pub struct Recovery {
    /// The app's host, for logs.
    host: String,
    inner: Mutex<Inner>,
}

#[uniffi::export]
impl Recovery {
    /// For the window of the app at `host`, whose server is in state
    /// `connection` now (None if not known yet).
    #[uniffi::constructor]
    pub fn new(host: String, connection: Option<ConnectionState>) -> Self {
        Self {
            host,
            inner: Mutex::new(Inner {
                connection,
                foreground: true,
                screen: None,
            }),
        }
    }

    /// The main document of `uri` failed to load (`detail` for the small
    /// print): show why, and recover.
    pub fn failed(&self, uri: String, detail: String, now_ms: i64) -> RecoveryUpdate {
        let mut inner = self.lock();
        let mut actions = Vec::new();
        match &mut inner.screen {
            Some(screen) => {
                if let Wait::Load { .. } = screen.wait {
                    screen.failure = Some(detail);
                    self.load_failed(screen, now_ms);
                    self.after_load(&mut inner, now_ms, &mut actions);
                }
                // Otherwise not a load of ours: the screen goes on.
            }
            None => {
                info!("OFFLINE_SHOWN {} {detail}", self.host);
                inner.screen = Some(Screen {
                    view: OfflineView {
                        status: OfflineStatus::Unknown,
                        uri,
                        checking: true,
                        retry_at_ms: None,
                    },
                    wait: Wait::Retry,
                    // The load that brought us here: not repeated at once.
                    failure: Some(detail),
                    backoff: FIRST_RELOAD_MS,
                    retry_asked: false,
                    poked: false,
                });
                self.run(&mut inner, now_ms, &mut actions);
            }
        }
        Self::update(&inner, actions)
    }

    /// A page of the app finished loading: the screen goes.
    pub fn loaded(&self) -> RecoveryUpdate {
        let mut inner = self.lock();
        if inner.screen.take().is_some() {
            info!("OFFLINE_RECOVERED {}", self.host);
        }
        Self::update(&inner, Vec::new())
    }

    /// The server's state, after a change.
    pub fn connection_changed(&self, connection: ConnectionState, now_ms: i64) -> RecoveryUpdate {
        let mut inner = self.lock();
        let changed = !inner
            .connection
            .as_ref()
            .is_some_and(|c| discriminant(c) == discriminant(&connection));
        inner.connection = Some(connection);
        let mut actions = Vec::new();
        if changed && let Some(screen) = &mut inner.screen {
            match screen.wait {
                Wait::News { .. } => self.run(&mut inner, now_ms, &mut actions),
                // The retry's answer decides; a load's outcome first.
                Wait::Retry => {}
                Wait::Load { .. } => screen.poked = true,
            }
        }
        Self::update(&inner, actions)
    }

    /// The answer to a [`RecoveryAction::Retry`]: the server's state once
    /// the attempt was over.
    pub fn retried(&self, connection: ConnectionState, now_ms: i64) -> RecoveryUpdate {
        let mut inner = self.lock();
        inner.connection = Some(connection);
        let mut actions = Vec::new();
        if let Some(screen) = &inner.screen
            && screen.wait == Wait::Retry
        {
            self.decide(&mut inner, now_ms, &mut actions);
        }
        Self::update(&inner, actions)
    }

    /// Try again (`why`, for logs: the button, the window coming to the
    /// front, ...): dial now, and load the page if the server answers.
    /// Nothing while no screen is up.
    pub fn retry_now(&self, why: String, now_ms: i64) -> RecoveryUpdate {
        let mut inner = self.lock();
        let mut actions = Vec::new();
        if let Some(screen) = &mut inner.screen {
            info!("OFFLINE_RETRY {} {why}", self.host);
            screen.retry_asked = true;
            if let Wait::News { .. } = screen.wait {
                self.run(&mut inner, now_ms, &mut actions);
            } else {
                screen.poked = true;
            }
        }
        Self::update(&inner, actions)
    }

    /// Whether the window is in the front: only then does the screen keep
    /// the server in use. Takes effect at the next wait.
    pub fn set_foreground(&self, foreground: bool) {
        self.lock().foreground = foreground;
    }

    /// The time asked for (`wake_at_ms`) has come.
    pub fn tick(&self, now_ms: i64) -> RecoveryUpdate {
        let mut inner = self.lock();
        let mut actions = Vec::new();
        let connected = matches!(inner.connection, Some(ConnectionState::Connected { .. }));
        if let Some(screen) = &mut inner.screen {
            match screen.wait {
                Wait::Load { deadline } if now_ms >= deadline => {
                    screen.failure = Some("no answer".into());
                    self.load_failed(screen, now_ms);
                    self.after_load(&mut inner, now_ms, &mut actions);
                }
                Wait::News { until: Some(until) } if now_ms >= until => {
                    if !connected {
                        info!("OFFLINE_RETRY {} keep trying", self.host);
                        screen.retry_asked = true;
                    }
                    self.run(&mut inner, now_ms, &mut actions);
                }
                _ => {}
            }
        }
        Self::update(&inner, actions)
    }

    /// What to show now, as the last update said.
    pub fn offline(&self) -> Option<OfflineView> {
        self.lock().screen.as_ref().map(|s| s.view.clone())
    }
}

impl Recovery {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Looks again: dials if asked to (or nothing is known), else decides
    /// by the server's state.
    fn run(&self, inner: &mut Inner, now_ms: i64, actions: &mut Vec<RecoveryAction>) {
        let Some(screen) = &mut inner.screen else {
            return;
        };
        screen.poked = false;
        let unknown = matches!(inner.connection, None | Some(ConnectionState::Idle));
        if screen.retry_asked || unknown {
            screen.retry_asked = false;
            screen.failure = None;
            screen.view.checking = true;
            screen.view.retry_at_ms = None;
            screen.wait = Wait::Retry;
            actions.push(RecoveryAction::Retry);
            return;
        }
        self.decide(inner, now_ms, actions);
    }

    /// What the server's state means for the screen.
    fn decide(&self, inner: &mut Inner, now_ms: i64, actions: &mut Vec<RecoveryAction>) {
        let foreground = inner.foreground;
        let Some(screen) = &mut inner.screen else {
            return;
        };
        let keep_trying = foreground.then_some(now_ms + KEEP_TRYING_MS);
        match &inner.connection {
            Some(ConnectionState::Connected { .. }) => {
                if screen.failure.is_none() {
                    info!("OFFLINE_RELOAD {}", self.host);
                    screen.view.checking = true;
                    screen.view.retry_at_ms = None;
                    screen.wait = Wait::Load {
                        deadline: now_ms + LOAD_TIMEOUT_MS,
                    };
                    actions.push(RecoveryAction::Load {
                        uri: screen.view.uri.clone(),
                    });
                    return;
                }
                self.load_failed(screen, now_ms);
                return;
            }
            Some(ConnectionState::Unreachable { error, .. }) => {
                // The server explains the failure: once it answers, the
                // page loads at once.
                screen.failure = None;
                screen.backoff = FIRST_RELOAD_MS;
                screen.view.status = OfflineStatus::Unreachable {
                    reason: error.clone(),
                };
                screen.view.checking = false;
                screen.view.retry_at_ms = None;
                screen.wait = Wait::News { until: keep_trying };
            }
            Some(ConnectionState::NotPaired { .. }) => {
                screen.failure = None;
                screen.backoff = FIRST_RELOAD_MS;
                screen.view.status = OfflineStatus::NotPaired;
                screen.view.checking = false;
                screen.view.retry_at_ms = None;
                screen.wait = Wait::News { until: keep_trying };
            }
            // Dialling: its outcome comes as a state change.
            Some(ConnectionState::Connecting | ConnectionState::Idle) | None => {
                screen.view.checking = true;
                screen.view.retry_at_ms = None;
                screen.wait = Wait::News { until: None };
            }
        }
        info!("OFFLINE_STATE {} {:?}", self.host, screen.view.status);
    }

    /// A load failed (or the first failure is still to be shown): say so,
    /// and load again after the backoff.
    fn load_failed(&self, screen: &mut Screen, now_ms: i64) {
        let detail = screen.failure.take().unwrap_or_else(|| "failed".into());
        screen.view.status = OfflineStatus::LoadFailed { detail };
        screen.view.checking = false;
        screen.view.retry_at_ms = Some(now_ms + screen.backoff);
        screen.wait = Wait::News {
            until: Some(now_ms + screen.backoff),
        };
        screen.backoff = (screen.backoff * 2).min(MAX_RELOAD_MS);
        info!(
            "OFFLINE_STATE {} {:?} wait_ms={}",
            self.host,
            screen.view.status,
            screen.retry_at_ms_left(now_ms)
        );
    }

    /// A load just failed: news that came meanwhile (the server lost, Try
    /// again) is looked at now rather than after the backoff. The server
    /// still connected isn't news: the backoff holds.
    fn after_load(&self, inner: &mut Inner, now_ms: i64, actions: &mut Vec<RecoveryAction>) {
        let connected = matches!(inner.connection, Some(ConnectionState::Connected { .. }));
        if let Some(screen) = &inner.screen
            && screen.poked
            && (screen.retry_asked || !connected)
        {
            self.run(inner, now_ms, actions);
        }
    }

    fn update(inner: &Inner, actions: Vec<RecoveryAction>) -> RecoveryUpdate {
        let screen = inner.screen.as_ref();
        RecoveryUpdate {
            offline: screen.map(|s| s.view.clone()),
            actions,
            wake_at_ms: screen.and_then(|s| match s.wait {
                Wait::Load { deadline } => Some(deadline),
                Wait::News { until } => until,
                Wait::Retry => None,
            }),
        }
    }
}

impl Screen {
    fn retry_at_ms_left(&self, now_ms: i64) -> i64 {
        self.view.retry_at_ms.map_or(0, |at| at - now_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ConnectionPath;

    fn connected() -> ConnectionState {
        ConnectionState::Connected {
            path: ConnectionPath::Direct,
            rtt_ms: 1,
        }
    }

    fn unreachable() -> ConnectionState {
        ConnectionState::Unreachable {
            since_ms: 0,
            error: "no answer within 5s".into(),
        }
    }

    fn status(update: &RecoveryUpdate) -> Option<&OfflineStatus> {
        update.offline.as_ref().map(|o| &o.status)
    }

    const URI: &str = "https://x.alt/";

    fn load() -> Vec<RecoveryAction> {
        vec![RecoveryAction::Load { uri: URI.into() }]
    }

    #[test]
    fn an_unreachable_server_is_shown_and_the_page_loaded_once_it_answers() {
        let r = Recovery::new("x.alt".into(), Some(unreachable()));
        let u = r.failed(URI.into(), "error 3/1".into(), 0);
        assert!(matches!(
            status(&u),
            Some(OfflineStatus::Unreachable { .. })
        ));
        assert!(u.actions.is_empty(), "the tunnel dials already");
        assert_eq!(u.wake_at_ms, Some(KEEP_TRYING_MS));
        assert!(!u.offline.as_ref().unwrap().checking);

        let u = r.connection_changed(ConnectionState::Connecting, 1_000);
        assert!(u.offline.as_ref().unwrap().checking);
        assert_eq!(u.wake_at_ms, None);
        let u = r.connection_changed(connected(), 2_000);
        assert_eq!(u.actions, load());
        assert_eq!(u.wake_at_ms, Some(2_000 + LOAD_TIMEOUT_MS));
        let u = r.loaded();
        assert_eq!(u.offline, None);
        assert_eq!(u.wake_at_ms, None);
    }

    #[test]
    fn nothing_known_dials_first() {
        let r = Recovery::new("x.alt".into(), None);
        let u = r.failed(URI.into(), "e".into(), 0);
        assert_eq!(u.actions, vec![RecoveryAction::Retry]);
        assert_eq!(status(&u), Some(&OfflineStatus::Unknown));
        let u = r.retried(ConnectionState::NotPaired { since_ms: 0 }, 10);
        assert_eq!(status(&u), Some(&OfflineStatus::NotPaired));
    }

    #[test]
    fn a_page_failing_while_the_server_answers_is_loaded_again_with_backoff() {
        let r = Recovery::new("x.alt".into(), Some(connected()));
        // The failure that brought the screen is shown, not repeated.
        let u = r.failed(URI.into(), "error 502".into(), 0);
        assert!(u.actions.is_empty());
        assert_eq!(
            status(&u),
            Some(&OfflineStatus::LoadFailed {
                detail: "error 502".into()
            })
        );
        assert_eq!(u.wake_at_ms, Some(5_000));
        assert_eq!(u.offline.unwrap().retry_at_ms, Some(5_000));

        let u = r.tick(5_000);
        assert_eq!(u.actions, load());
        let u = r.failed(URI.into(), "error 502".into(), 5_100);
        assert_eq!(u.wake_at_ms, Some(5_100 + 10_000), "doubled");
        let u = r.tick(15_100);
        assert_eq!(u.actions, load());
        // No answer to a load counts as a failure.
        let u = r.tick(15_100 + LOAD_TIMEOUT_MS);
        assert_eq!(
            status(&u),
            Some(&OfflineStatus::LoadFailed {
                detail: "no answer".into()
            })
        );
        assert_eq!(u.wake_at_ms, Some(15_100 + LOAD_TIMEOUT_MS + 20_000));
    }

    #[test]
    fn try_again_dials_and_loads_if_the_server_answers() {
        let r = Recovery::new("x.alt".into(), Some(unreachable()));
        r.failed(URI.into(), "e".into(), 0);
        let u = r.retry_now("button".into(), 100);
        assert_eq!(u.actions, vec![RecoveryAction::Retry]);
        assert!(u.offline.unwrap().checking);
        // State changes while dialling: the retry's answer decides.
        assert!(r.connection_changed(connected(), 150).actions.is_empty());
        let u = r.retried(connected(), 200);
        assert_eq!(u.actions, load());
        assert_eq!(r.retry_now("x".into(), 300).actions, Vec::new(), "loading");
    }

    #[test]
    fn keeps_the_server_in_use_only_in_the_front() {
        let r = Recovery::new("x.alt".into(), Some(unreachable()));
        r.failed(URI.into(), "e".into(), 0);
        let u = r.tick(KEEP_TRYING_MS);
        assert_eq!(u.actions, vec![RecoveryAction::Retry]);
        r.set_foreground(false);
        let u = r.retried(unreachable(), KEEP_TRYING_MS + 10);
        assert_eq!(u.wake_at_ms, None);
    }

    #[test]
    fn news_during_a_reload_is_looked_at_once_it_fails() {
        let r = Recovery::new("x.alt".into(), Some(connected()));
        r.failed(URI.into(), "e".into(), 0);
        assert_eq!(r.tick(5_000).actions, load());
        r.connection_changed(unreachable(), 5_100);
        let u = r.failed(URI.into(), "unreachable".into(), 5_200);
        assert!(matches!(
            status(&u),
            Some(OfflineStatus::Unreachable { .. })
        ));
        // Still connected after a failed reload: the backoff holds.
        let r = Recovery::new("x.alt".into(), Some(connected()));
        r.failed(URI.into(), "e".into(), 0);
        r.tick(5_000);
        let u = r.failed(URI.into(), "e".into(), 5_100);
        assert!(u.actions.is_empty());
        assert_eq!(u.wake_at_ms, Some(15_100));
    }

    #[test]
    fn a_failure_not_of_a_reload_changes_nothing() {
        let r = Recovery::new("x.alt".into(), Some(unreachable()));
        let first = r.failed(URI.into(), "e".into(), 0);
        assert_eq!(r.failed(URI.into(), "again".into(), 10), first);
        assert!(r.retry_now("x".into(), 0).offline.is_some());
        let r = Recovery::new("x.alt".into(), None);
        assert_eq!(r.retry_now("x".into(), 0).actions, Vec::new(), "no screen");
    }
}
