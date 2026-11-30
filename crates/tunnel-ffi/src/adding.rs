//! What adding a link or a `.kith` file means, decided once for every
//! shell: [`Tunnel::plan_add`] says whether to ask the user (and what to
//! tell them), open an app already on the list, or refuse; the shell shows
//! that, and [`Tunnel::add_planned`] does it. And updates as every shell
//! has them: [`Tunnel::check_all_updates`], and when updates count as
//! failing ([`SignedAppInfo::failing_from_ms`](crate::SignedAppInfo::failing_from_ms)).

use std::time::Duration;

use crate::{
    CheckResult, LastCheckInfo, LinkInfo, SavedApp, Tunnel, TunnelError, UpdateFailure,
    UpdateResult, inspect_bundle, inspect_link,
};

/// What [`Tunnel::plan_add`] found.
// Not boxed: uniffi passes values.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, uniffi::Enum)]
pub enum AddPlan {
    /// Ask the user (see [`PlannedAdd`]), then [`Tunnel::add_planned`].
    Confirm { plan: PlannedAdd },
    /// The app is on the list, and the link or file adds nothing to it (no
    /// invite, no other source, no newer version): open it.
    Open { app: SavedApp },
    /// It can't be added.
    Refused { reason: AddRefusal },
}

/// Why [`Tunnel::plan_add`] refused.
#[derive(Debug, Clone, PartialEq, uniffi::Enum)]
pub enum AddRefusal {
    /// A `.kith` file of an app the list has as one its server serves
    /// (`label`): switching an app between the two isn't supported yet.
    ServerAppAsFile { label: String },
}

/// Something to confirm: what the link or file is, and what adding it
/// does.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct PlannedAdd {
    /// The link, or the `.kith` file's path, as given.
    pub link: String,
    pub info: LinkInfo,
    /// The app as the list has it, if it does: adding then pairs it again
    /// (a link with an invite), or updates it (`new_source`, `bundle`).
    pub saved: Option<SavedApp>,
    /// A saved signed app's link with another source than it has: adding
    /// makes that its source (the way out when a source stops working).
    pub new_source: bool,
    /// From a `.kith` file.
    pub bundle: Option<PlannedBundle>,
    /// Whether to ask the server if it knows this device ([`Tunnel::probe`])
    /// while asking the user: a server's link without an invite.
    pub probe: bool,
    /// What the name field starts with: the saved app's name, else the
    /// default.
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PlannedBundle {
    pub version: u64,
    /// How many files the manifest lists.
    pub files: u32,
    /// The version this device has, if it has the app.
    pub installed: Option<u64>,
}

/// What [`Tunnel::add_planned`] did.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AddOutcome {
    pub app: SavedApp,
    /// The app is new on the list (rather than paired again or updated).
    pub added: bool,
    /// A newer version is ready, served from the next page load on: an
    /// open window shows the old one until it reloads.
    pub staged: bool,
}

/// How long checks may fail for no answer or a release still uploading
/// before updates count as failing: both usually pass (the device is
/// offline, the publisher is uploading).
pub const FAILING_GRACE: Duration = Duration::from_secs(3 * 24 * 60 * 60);

/// When a signed app's updates count as failing (ms since the Unix epoch),
/// for [`SignedAppInfo::failing_from_ms`](crate::SignedAppInfo::failing_from_ms): from a failed last check at once,
/// unless it failed for no answer or a release still uploading; those count
/// from [`FAILING_GRACE`] after the last check that worked (at once if none
/// did). `None` while the last check worked, or before the first. For an
/// app `shared` from a computer, no answer never counts: the computer is
/// mostly off.
pub(crate) fn failing_from(
    last_check: Option<&LastCheckInfo>,
    last_ok_ms: Option<i64>,
    shared: bool,
) -> Option<i64> {
    let check = last_check?;
    let CheckResult::Failed { reason, .. } = &check.result else {
        return None;
    };
    if shared && *reason == UpdateFailure::Unreachable {
        return None;
    }
    let passing = matches!(
        reason,
        UpdateFailure::Unreachable | UpdateFailure::Incomplete
    );
    Some(match last_ok_ms {
        Some(ok) if passing => ok + FAILING_GRACE.as_millis() as i64,
        _ => check.at_ms,
    })
}

#[uniffi::export]
impl Tunnel {
    /// What adding `link` (anything [`inspect_link`] takes) or the `.kith`
    /// file at the absolute path `link` would do. Blocking: reads the
    /// file. Errors are the link's or the file's ([`TunnelError::InvalidLink`],
    /// [`TunnelError::InvalidApp`], and others for a file that can't be
    /// read).
    pub fn plan_add(&self, link: String) -> Result<AddPlan, TunnelError> {
        let link = link.trim().to_owned();
        if link.starts_with('/') {
            self.plan_bundle(link)
        } else {
            self.plan_link(link)
        }
    }

    /// Does what `plan` (from [`plan_add`](Self::plan_add), confirmed)
    /// says. `name` is what the name field holds: it names a new app only
    /// if it isn't empty or the default, so otherwise the manifest's name
    /// shows once known.
    pub async fn add_planned(
        &self,
        plan: PlannedAdd,
        name: Option<String>,
    ) -> Result<AddOutcome, TunnelError> {
        let name = name
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty() && *n != plan.info.default_name);
        if plan.new_source {
            let result = self.update_from(plan.info.host.clone(), plan.link).await?;
            let app = self
                .saved(&plan.info.host)
                .ok_or_else(|| TunnelError::other(format!("{} was removed", plan.info.host)))?;
            let staged = matches!(result, UpdateResult::Staged { .. });
            return Ok(AddOutcome {
                app,
                added: false,
                staged,
            });
        }
        let added = if plan.bundle.is_some() {
            self.add_app_bundle(plan.link, name).await?
        } else {
            self.add_app(plan.link, name).await?
        };
        Ok(AddOutcome {
            app: added.app,
            added: added.added,
            staged: added.staged,
        })
    }

    /// Checks every signed app that has a source for updates (as
    /// [`check_update`](Self::check_update), one after another), once the
    /// list is restored: the daily check, and "Check for updates" for all.
    /// How many it checked; each one's result is in its
    /// [`signed_app`](Self::signed_app).
    pub async fn check_all_updates(&self) -> u32 {
        self.restored().await;
        let hosts: Vec<String> = self
            .apps()
            .into_iter()
            .filter(|app| app.signed)
            .filter(|app| {
                self.signed_app(app.host.clone())
                    .is_some_and(|s| s.source.is_some() || s.shared)
            })
            .map(|app| app.host)
            .collect();
        for host in &hosts {
            // Kept as its last check either way.
            if let Err(e) = self.check_update(host.clone()).await {
                tracing::info!(%host, "update check failed: {e}");
            }
        }
        hosts.len() as u32
    }
}

impl Tunnel {
    fn saved(&self, host: &str) -> Option<SavedApp> {
        self.apps().into_iter().find(|app| app.host == host)
    }

    fn plan_link(&self, link: String) -> Result<AddPlan, TunnelError> {
        let info = inspect_link(link.clone())?;
        let saved = self.saved(&info.host);
        let mut new_source = false;
        if let Some(saved) = &saved {
            // A share link always: scanning the code again is how a device
            // that has the app updates from the computer.
            if saved.signed
                && (info.shared
                    || info.source.is_some() && info.source != self.signed_source(saved))
            {
                new_source = true;
            } else if !info.has_invite {
                return Ok(AddPlan::Open { app: saved.clone() });
            }
        }
        let name = saved
            .as_ref()
            .map_or_else(|| info.default_name.clone(), |s| s.label.clone());
        Ok(AddPlan::Confirm {
            plan: PlannedAdd {
                probe: !info.has_invite && !info.signed,
                link,
                info,
                saved,
                new_source,
                bundle: None,
                name,
            },
        })
    }

    /// The source a saved signed app updates from, as far as known now.
    fn signed_source(&self, app: &SavedApp) -> Option<String> {
        match self.signed_app(app.host.clone()) {
            Some(signed) => signed.source,
            None => inspect_link(app.link.clone()).ok()?.source,
        }
    }

    fn plan_bundle(&self, path: String) -> Result<AddPlan, TunnelError> {
        let bundle = inspect_bundle(path.clone())?;
        let info = bundle.app;
        let saved = self.saved(&info.host);
        if let Some(saved) = &saved
            && !saved.signed
        {
            return Ok(AddPlan::Refused {
                reason: AddRefusal::ServerAppAsFile {
                    label: saved.label.clone(),
                },
            });
        }
        let installed = saved
            .as_ref()
            .and_then(|s| self.signed_app(s.host.clone()))
            .map(|s| s.version);
        if let (Some(saved), Some(installed)) = (&saved, installed)
            && bundle.version <= installed
        {
            return Ok(AddPlan::Open { app: saved.clone() });
        }
        let name = saved
            .as_ref()
            .map_or_else(|| info.default_name.clone(), |s| s.label.clone());
        Ok(AddPlan::Confirm {
            plan: PlannedAdd {
                link: path,
                info,
                saved,
                new_source: false,
                bundle: Some(PlannedBundle {
                    version: bundle.version,
                    files: bundle.files,
                    installed,
                }),
                probe: false,
                name,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_for;
    use tunnel_core::iroh::SecretKey;
    use tunnel_core::kith_proto::{FileEntry, Manifest, SignedManifest};

    #[test]
    fn updates_fail_at_once_or_after_the_grace() {
        let day = 24 * 60 * 60 * 1000;
        let check = |result| LastCheckInfo {
            at_ms: 10 * day,
            result,
            warning: None,
        };
        let failed = |reason| {
            check(CheckResult::Failed {
                reason,
                detail: String::new(),
            })
        };
        assert_eq!(failing_from(None, None, false), None);
        let up = check(CheckResult::UpToDate { version: 1 });
        assert_eq!(failing_from(Some(&up), Some(day), false), None);
        // Something that isn't the app: from that check on.
        let invalid = failed(UpdateFailure::Invalid);
        assert_eq!(
            failing_from(Some(&invalid), Some(9 * day), false),
            Some(10 * day)
        );
        // No answer: three days after the last that worked, if one did.
        let offline = failed(UpdateFailure::Unreachable);
        assert_eq!(
            failing_from(Some(&offline), Some(9 * day), false),
            Some(12 * day)
        );
        assert_eq!(failing_from(Some(&offline), None, false), Some(10 * day));
        // Shared from a computer: no answer never counts, the rest does.
        assert_eq!(failing_from(Some(&offline), Some(day), true), None);
        let refused = failed(UpdateFailure::SecretRefused);
        assert_eq!(
            failing_from(Some(&refused), Some(9 * day), true),
            Some(10 * day)
        );
    }

    #[test]
    fn plans_links_and_files() {
        let dir = tempfile::tempdir().unwrap();
        let app_dir = dir.path().join("app");
        std::fs::create_dir_all(&app_dir).unwrap();
        let key = SecretKey::generate();
        let bundle = |version| {
            let manifest = Manifest {
                version,
                fallback: None,
                files: [("/index.html".to_owned(), FileEntry::of(b"<p>hi"))].into(),
                ..Default::default()
            };
            std::fs::write(app_dir.join("index.html"), b"<p>hi").unwrap();
            let signed = SignedManifest::sign(&key, manifest).unwrap();
            std::fs::write(app_dir.join("kith.manifest"), signed.as_bytes()).unwrap();
            let out = dir.path().join(format!("v{version}.kith"));
            tunnel_core::bundle::write(&app_dir, &out).unwrap();
            out.to_string_lossy().into_owned()
        };
        let tunnel = Tunnel::new(
            SecretKey::generate().to_bytes().to_vec(),
            Some(dir.path().join("storage").to_string_lossy().into_owned()),
        )
        .unwrap();
        let host = host_for(key.public());

        // A server's link without an invite: confirm, probing.
        let server = SecretKey::generate().public();
        let AddPlan::Confirm { plan } = tunnel.plan_add(host_for(server)).unwrap() else {
            panic!("not a confirm")
        };
        assert!(plan.probe && plan.saved.is_none() && plan.bundle.is_none());
        assert_eq!(plan.name, plan.info.default_name);
        assert!(matches!(
            tunnel.plan_add("nonsense".into()),
            Err(TunnelError::InvalidLink { .. })
        ));

        // The default name in the field isn't the user's choice.
        let AddPlan::Confirm { plan } = tunnel.plan_add(host_for(server)).unwrap() else {
            panic!("not a confirm")
        };
        let default = plan.name.clone();
        let added = tunnel
            .handle
            .block_on(tunnel.add_planned(plan, Some(default)))
            .unwrap();
        assert!(added.added && !added.app.named);

        // A new file: confirm, nothing installed; added, it's the app.
        let v1 = bundle(1);
        let AddPlan::Confirm { plan } = tunnel.plan_add(v1.clone()).unwrap() else {
            panic!("not a confirm")
        };
        assert_eq!(
            plan.bundle,
            Some(PlannedBundle {
                version: 1,
                files: 1,
                installed: None
            })
        );
        assert!(!plan.probe);
        let added = tunnel
            .handle
            .block_on(tunnel.add_planned(plan, Some("  Notes ".into())))
            .unwrap();
        assert_eq!(
            (added.app.host.as_str(), added.app.label.as_str()),
            (host.as_str(), "Notes")
        );

        // The same file again opens it; a newer one updates it.
        assert!(matches!(tunnel.plan_add(v1).unwrap(), AddPlan::Open { .. }));
        let AddPlan::Confirm { plan } = tunnel.plan_add(bundle(2)).unwrap() else {
            panic!("not a confirm")
        };
        assert_eq!(plan.bundle.as_ref().unwrap().installed, Some(1));
        assert_eq!(plan.name, "Notes");
        let added = tunnel
            .handle
            .block_on(tunnel.add_planned(plan, None))
            .unwrap();
        assert!(added.staged);

        // Its link without a source opens it; with another source, it's
        // an update from there.
        let link = format!("kith://add?app={}", key.public().to_z32());
        assert!(matches!(
            tunnel.plan_add(link.clone()).unwrap(),
            AddPlan::Open { .. }
        ));
        let AddPlan::Confirm { plan } = tunnel
            .plan_add(format!("{link}&src=https%3A%2F%2Fexample.com%2F"))
            .unwrap()
        else {
            panic!("not a confirm")
        };
        assert!(plan.new_source && plan.saved.is_some());

        // A server's app on the list refuses a file with its key... which
        // needs a server's app with a key we sign with: the server's key.
        let server_key = SecretKey::generate();
        tunnel
            .handle
            .block_on(tunnel.add_app(host_for(server_key.public()), None))
            .unwrap();
        let server_bundle = {
            let manifest = Manifest {
                version: 1,
                fallback: None,
                files: [("/index.html".to_owned(), FileEntry::of(b"<p>hi"))].into(),
                ..Default::default()
            };
            let signed = SignedManifest::sign(&server_key, manifest).unwrap();
            std::fs::write(app_dir.join("kith.manifest"), signed.as_bytes()).unwrap();
            let out = dir.path().join("server.kith");
            tunnel_core::bundle::write(&app_dir, &out).unwrap();
            out.to_string_lossy().into_owned()
        };
        assert!(matches!(
            tunnel.plan_add(server_bundle).unwrap(),
            AddPlan::Refused {
                reason: AddRefusal::ServerAppAsFile { .. }
            }
        ));
        tunnel.stop();
    }
}
