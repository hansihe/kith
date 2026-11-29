//! What each app's pages see as `window.kith` (web/kith.d.ts): the app's
//! view, built here for every platform. The platform's page script (Gecko's
//! `extension/page.js`, a WebKit user script on the Mac) turns a view into
//! the API, and the views as JSON are all a platform passes on.
//!
//! A view: `{ host, connection, backends: [{ id, host, url, name,
//! connection }], update }`, where each connection is `{ state, path,
//! rttMs, generation }` (`connection` is null for an app without its own
//! server, a signed app) and `update` is a signed app's `{ version, ready }`
//! (null for others).
//!
//! Every app the tunnel has gets a view: the saved ones, and any it serves
//! without saving (the debug test browser's). An app's backends are the
//! saved ones in the order they were added, then any registered without
//! saving, nameless.

use std::collections::{BTreeMap, HashMap};

use serde::Serialize;

use crate::{ConnectionPath, ConnectionState, ServerState};

/// A saved app's host, with its backends' hosts and names.
pub(crate) type Saved = (String, Vec<(String, Option<String>)>);

/// Everything a view is built from.
#[derive(Default)]
pub(crate) struct Inputs {
    /// Every registered server's state (apps' own and backends), by host.
    pub states: HashMap<String, ServerState>,
    /// The saved apps, in the list's order.
    pub saved: Vec<Saved>,
    /// Signed apps' versions (version, staged), by host.
    pub signed: HashMap<String, (u64, Option<u64>)>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct View {
    host: String,
    connection: Option<Connection>,
    backends: Vec<Backend>,
    update: Option<Update>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Connection {
    state: &'static str,
    path: Option<&'static str>,
    rtt_ms: Option<u32>,
    generation: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct Backend {
    id: String,
    host: String,
    url: String,
    name: Option<String>,
    connection: Connection,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct Update {
    version: u64,
    ready: Option<u64>,
}

/// A backend's connection before the tunnel has said anything about it.
const NO_STATE: Connection = Connection {
    state: "idle",
    path: None,
    rtt_ms: None,
    generation: 0,
};

/// Every app's view, by host.
pub(crate) fn views(inputs: &Inputs) -> BTreeMap<String, View> {
    // App host → its backends' hosts and names, saved ones first.
    let mut apps: BTreeMap<String, Vec<(String, Option<String>)>> = BTreeMap::new();
    for (app, backends) in &inputs.saved {
        apps.entry(app.clone())
            .or_default()
            .extend(backends.iter().cloned());
    }
    for host in inputs.signed.keys() {
        if app_of(host).is_none() {
            apps.entry(host.clone()).or_default();
        }
    }
    let mut unsaved: Vec<_> = inputs.states.keys().collect();
    unsaved.sort();
    for host in unsaved {
        match app_of(host) {
            None => {
                apps.entry(host.clone()).or_default();
            }
            Some(app) => {
                let backends = apps.entry(app.to_owned()).or_default();
                if !backends.iter().any(|(h, _)| h == host) {
                    backends.push((host.clone(), None));
                }
            }
        }
    }
    apps.into_iter()
        .map(|(host, backends)| {
            let view = View {
                connection: inputs.states.get(&host).map(connection),
                backends: backends
                    .into_iter()
                    .map(|(host, name)| Backend {
                        id: host.split('.').next().unwrap_or_default().to_owned(),
                        url: format!("https://{host}"),
                        connection: inputs.states.get(&host).map_or(NO_STATE, connection),
                        host,
                        name,
                    })
                    .collect(),
                update: inputs
                    .signed
                    .get(&host)
                    .map(|&(version, ready)| Update { version, ready }),
                host: host.clone(),
            };
            (host, view)
        })
        .collect()
}

/// The app a backend host (`<backend>.<app>.alt`) belongs to; `None` for
/// an app's own host.
fn app_of(host: &str) -> Option<&str> {
    let (_, app) = host.split_once('.')?;
    app.contains('.').then_some(app)
}

/// What `window.kith.connection` says for `state`.
fn connection(state: &ServerState) -> Connection {
    let (name, path, rtt_ms) = match &state.connection {
        // No connection open, none failing: the next request dials.
        ConnectionState::Idle => ("idle", None, None),
        ConnectionState::Connecting => ("connecting", None, None),
        ConnectionState::Connected { path, rtt_ms } => (
            "connected",
            Some(match path {
                ConnectionPath::Direct => "direct",
                ConnectionPath::Relay => "relay",
            }),
            Some(*rtt_ms),
        ),
        ConnectionState::Unreachable { .. } => ("unreachable", None, None),
        ConnectionState::NotPaired { .. } => ("not-paired", None, None),
    };
    Connection {
        state: name,
        path,
        rtt_ms,
        generation: state.generation,
    }
}

/// `views` as the JSON object the page scripts take.
pub(crate) fn to_json(views: &BTreeMap<String, View>) -> String {
    serde_json::to_string(views).expect("views serialize")
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const APP: &str = "ph7se93cagiidtcynzkthopnbndxrx8zmkfced4hed5wiurafsio.alt";
    const SIGNED: &str = "dwyjcywhqdpgcjynghksbmgwdxreo8uxjx3jd3kwsi4sxpoiya7o.alt";

    fn state(connection: ConnectionState, generation: u64) -> ServerState {
        ServerState {
            connection,
            last_connected_ms: None,
            generation,
        }
    }

    fn json_of(inputs: &Inputs) -> Value {
        serde_json::from_str(&to_json(&views(inputs))).unwrap()
    }

    #[test]
    fn views_of_every_app() {
        let saved_backend = format!("b1.{APP}");
        let unsaved_backend = format!("b0.{APP}");
        let inputs = Inputs {
            states: HashMap::from([
                (
                    APP.to_owned(),
                    state(
                        ConnectionState::Connected {
                            path: ConnectionPath::Relay,
                            rtt_ms: 42,
                        },
                        3,
                    ),
                ),
                (
                    unsaved_backend.clone(),
                    state(ConnectionState::NotPaired { since_ms: 1 }, 1),
                ),
                (
                    format!("b2.{SIGNED}"),
                    state(ConnectionState::Connecting, 0),
                ),
            ]),
            saved: vec![(
                APP.to_owned(),
                vec![(saved_backend.clone(), Some("Photos".to_owned()))],
            )],
            signed: HashMap::from([(SIGNED.to_owned(), (3, Some(4)))]),
        };
        assert_eq!(
            json_of(&inputs),
            json!({
                APP: {
                    "host": APP,
                    "connection": { "state": "connected", "path": "relay", "rttMs": 42, "generation": 3 },
                    "backends": [
                        {
                            "id": "b1", "host": saved_backend, "url": format!("https://{saved_backend}"),
                            "name": "Photos",
                            "connection": { "state": "idle", "path": null, "rttMs": null, "generation": 0 },
                        },
                        {
                            "id": "b0", "host": unsaved_backend, "url": format!("https://{unsaved_backend}"),
                            "name": null,
                            "connection": { "state": "not-paired", "path": null, "rttMs": null, "generation": 1 },
                        },
                    ],
                    "update": null,
                },
                SIGNED: {
                    "host": SIGNED,
                    "connection": null,
                    "backends": [{
                        "id": "b2", "host": format!("b2.{SIGNED}"), "url": format!("https://b2.{SIGNED}"),
                        "name": null,
                        "connection": { "state": "connecting", "path": null, "rttMs": null, "generation": 0 },
                    }],
                    "update": { "version": 3, "ready": 4 },
                },
            })
        );
    }

    #[test]
    fn no_apps_no_views() {
        assert_eq!(json_of(&Inputs::default()), json!({}));
    }
}
