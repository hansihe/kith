//! FileStore: persistence and atomic redeeming across instances sharing a
//! file, as `kith serve` and `kith serve invite` will.

mod common;

use std::sync::Arc;

use iroh::SecretKey;
use kith_server::{
    FileStore, InviteOptions, InviteRecord, PairError, SPENT_INVITE_RETENTION, Store, create_invite,
};

#[test]
fn persists_across_reopen() {
    common::run(async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/clients.json");
        let phone = SecretKey::generate().public();
        let other = SecretKey::generate().public();

        let (kept, revoked) = {
            let store = FileStore::open(&path).unwrap();
            let options = InviteOptions {
                label: Some("Anna's phone".into()),
                uses: 2,
                ..Default::default()
            };
            let kept = create_invite(&store, options).await.unwrap();
            let revoked = create_invite(&store, InviteOptions::default())
                .await
                .unwrap();
            store
                .redeem_invite(kept.hash(), phone, 1000)
                .await
                .unwrap()
                .unwrap();
            store
                .redeem_invite(kept.hash(), other, 1001)
                .await
                .unwrap()
                .unwrap();
            assert!(store.remove_client(other).await.unwrap());
            store.record_seen(phone, 2000).await.unwrap();
            assert!(store.revoke_invite(revoked.hash()).await.unwrap());
            (kept, revoked)
        };

        let store = FileStore::open(&path).unwrap();
        assert!(store.is_allowed(phone).await.unwrap());
        assert!(!store.is_allowed(other).await.unwrap());
        let clients = store.list_clients().await.unwrap();
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].label.as_deref(), Some("Anna's phone"));
        assert_eq!(clients[0].added_at, 1000);
        assert_eq!(clients[0].last_seen, Some(2000));

        let invites = store.list_invites().await.unwrap();
        assert_eq!(invites.len(), 1);
        assert_eq!(invites[0].token_hash, kept.hash());
        assert_eq!(invites[0].uses_left, 0);
        assert_eq!(
            store
                .redeem_invite(revoked.hash(), other, 3000)
                .await
                .unwrap(),
            Err(PairError::Unknown)
        );

        // The token itself is never written.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(&kept.to_string()));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    });
}

#[test]
fn two_instances_race_for_a_single_use_invite() {
    common::run(async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clients.json");
        let a = Arc::new(FileStore::open(&path).unwrap());
        let b = Arc::new(FileStore::open(&path).unwrap());

        // Repeated so an unlocked read-modify-write would very likely show up.
        for round in 0..20u8 {
            let hash = [round; 32];
            a.create_invite(InviteRecord {
                token_hash: hash,
                label: None,
                created_at: 0,
                expires_at: None,
                uses_left: 1,
                used_up_at: None,
            })
            .await
            .unwrap();

            let racers = [
                (a.clone(), SecretKey::generate().public()),
                (b.clone(), SecretKey::generate().public()),
            ];
            let tasks = racers.map(|(store, id)| {
                tokio::spawn(async move { store.redeem_invite(hash, id, 10).await.unwrap() })
            });
            let mut outcomes = Vec::new();
            for task in tasks {
                outcomes.push(task.await.unwrap().map(|_| ()));
            }
            outcomes.sort_by_key(|o| o.is_err());
            assert_eq!(outcomes, [Ok(()), Err(PairError::UsedUp)], "round {round}");
        }
        assert_eq!(b.list_clients().await.unwrap().len(), 20);
    });
}

#[test]
fn concurrent_writers_lose_nothing() {
    common::run(async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clients.json");
        let stores: Vec<_> = (0..4).map(|_| FileStore::open(&path).unwrap()).collect();

        // Separate OS threads with their own runtimes, like separate processes.
        let threads: Vec<_> = stores
            .into_iter()
            .map(|store| {
                std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    rt.block_on(async {
                        for _ in 0..10 {
                            create_invite(&store, InviteOptions::default())
                                .await
                                .unwrap();
                        }
                    })
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let store = FileStore::open(&path).unwrap();
        assert_eq!(store.list_invites().await.unwrap().len(), 40);
    });
}

#[test]
fn spent_invites_are_pruned() {
    common::run(async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clients.json");
        let store = FileStore::open(&path).unwrap();
        let day = 86_400;
        let retention_days = SPENT_INVITE_RETENTION.as_secs() / day;

        // A startup invite a day for 30 days, each valid for a day: only those
        // that expired within the retention period (and today's) are kept.
        for d in 0..30u64 {
            store
                .create_invite(InviteRecord {
                    token_hash: [d as u8; 32],
                    label: None,
                    created_at: d * day,
                    expires_at: Some((d + 1) * day),
                    uses_left: 1,
                    used_up_at: None,
                })
                .await
                .unwrap();
        }
        let kept: Vec<_> = store
            .list_invites()
            .await
            .unwrap()
            .iter()
            .map(|i| i.created_at / day)
            .collect();
        assert_eq!(kept, (29 - retention_days..30).collect::<Vec<_>>());

        // Redeeming prunes too, and writes the result even when refused.
        let phone = SecretKey::generate().public();
        assert_eq!(
            store
                .redeem_invite([29; 32], phone, 60 * day)
                .await
                .unwrap(),
            Err(PairError::Unknown)
        );
        let reopened = FileStore::open(&path).unwrap();
        assert!(reopened.list_invites().await.unwrap().is_empty());
    });
}

#[test]
fn refuses_a_corrupt_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("clients.json");
    std::fs::write(&path, "{ not json").unwrap();
    let err = FileStore::open(&path).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
}
