//! Who is allowed in, and which invites are outstanding.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use iroh::EndpointId;
use kith_proto::PairError;
use serde::{Deserialize, Serialize};

/// Seconds since the Unix epoch, the unit of every timestamp here.
pub type UnixTime = u64;

/// How long the built-in stores keep an invite once it has expired or its
/// last use was taken. Until then a phone presenting it learns why it was
/// refused, and a phone that paired with it and lost the reply can retry.
/// After that it is deleted (on the next invite created or redeemed), and
/// presenting it gets [`PairError::Unknown`].
pub const SPENT_INVITE_RETENTION: Duration = Duration::from_secs(7 * 86_400);

pub(crate) fn now() -> UnixTime {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A phone on the allowed list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientRecord {
    /// The phone's identity for this server (each server sees a different
    /// one).
    pub id: EndpointId,
    /// Copied from the invite it paired with.
    #[serde(default)]
    pub label: Option<String>,
    pub added_at: UnixTime,
    /// When it last opened a connection.
    #[serde(default)]
    pub last_seen: Option<UnixTime>,
}

/// An outstanding (or used-up) invite. Only the token's hash is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteRecord {
    /// [`InviteToken::hash`](kith_proto::InviteToken::hash).
    #[serde(with = "hex32")]
    pub token_hash: [u8; 32],
    /// Given to the phones that redeem it, e.g. "Anna's phone".
    #[serde(default)]
    pub label: Option<String>,
    pub created_at: UnixTime,
    #[serde(default)]
    pub expires_at: Option<UnixTime>,
    pub uses_left: u32,
    /// When its last use was taken.
    #[serde(default)]
    pub used_up_at: Option<UnixTime>,
}

impl InviteRecord {
    pub fn is_expired(&self, now: UnixTime) -> bool {
        self.expires_at.is_some_and(|at| at <= now)
    }

    /// Whether it has been expired or used up for longer than
    /// [`SPENT_INVITE_RETENTION`] at `now`, so a store can delete it.
    pub fn is_prunable(&self, now: UnixTime) -> bool {
        // Records from before `used_up_at` existed count from creation.
        let used_up_at = (self.uses_left == 0).then(|| self.used_up_at.unwrap_or(self.created_at));
        let spent_at = self.expires_at.into_iter().chain(used_up_at).min();
        spent_at.is_some_and(|at| at.saturating_add(SPENT_INVITE_RETENTION.as_secs()) <= now)
    }
}

/// Persistence for the allowed list and invites. [`MemoryStore`] and
/// [`FileStore`](crate::FileStore) come with the crate; apps with a
/// database can implement it themselves.
///
/// Errors are for the store failing (I/O, database), not for expected
/// outcomes: a refused invite is the inner `Err` of
/// [`redeem_invite`](Self::redeem_invite).
///
/// Spent invites should not pile up: the built-in stores delete those that
/// [`InviteRecord::is_prunable`] when an invite is created or redeemed.
#[async_trait]
pub trait Store: Send + Sync + 'static {
    async fn is_allowed(&self, id: EndpointId) -> anyhow::Result<bool>;

    /// Updates `last_seen` of an allowed phone. Unknown ids are ignored.
    async fn record_seen(&self, id: EndpointId, at: UnixTime) -> anyhow::Result<()>;

    async fn create_invite(&self, invite: InviteRecord) -> anyhow::Result<()>;

    /// Redeems an invite for `client`, as one atomic step: the invite must
    /// exist, not be expired at `now` and have uses left; then one use is
    /// consumed (setting `used_up_at` if it was the last) and the client
    /// added with the invite's label.
    ///
    /// A client that is already allowed succeeds without consuming a use
    /// (e.g. the phone retried after losing the reply), as long as the
    /// invite exists and is not expired; its existing record is returned.
    async fn redeem_invite(
        &self,
        token_hash: [u8; 32],
        client: EndpointId,
        now: UnixTime,
    ) -> anyhow::Result<Result<ClientRecord, PairError>>;

    async fn list_clients(&self) -> anyhow::Result<Vec<ClientRecord>>;

    /// Removes a phone from the allowed list. Returns whether it was there.
    /// Takes effect on its next connection; see
    /// [`KithServer::remove_client`](crate::KithServer::remove_client) to
    /// also drop live ones.
    async fn remove_client(&self, id: EndpointId) -> anyhow::Result<bool>;

    async fn list_invites(&self) -> anyhow::Result<Vec<InviteRecord>>;

    /// Deletes an invite. Returns whether it existed.
    async fn revoke_invite(&self, token_hash: [u8; 32]) -> anyhow::Result<bool>;
}

/// So an app can keep a handle to the store it gave the server.
#[async_trait]
impl<S: Store + ?Sized> Store for Arc<S> {
    async fn is_allowed(&self, id: EndpointId) -> anyhow::Result<bool> {
        (**self).is_allowed(id).await
    }

    async fn record_seen(&self, id: EndpointId, at: UnixTime) -> anyhow::Result<()> {
        (**self).record_seen(id, at).await
    }

    async fn create_invite(&self, invite: InviteRecord) -> anyhow::Result<()> {
        (**self).create_invite(invite).await
    }

    async fn redeem_invite(
        &self,
        token_hash: [u8; 32],
        client: EndpointId,
        now: UnixTime,
    ) -> anyhow::Result<Result<ClientRecord, PairError>> {
        (**self).redeem_invite(token_hash, client, now).await
    }

    async fn list_clients(&self) -> anyhow::Result<Vec<ClientRecord>> {
        (**self).list_clients().await
    }

    async fn remove_client(&self, id: EndpointId) -> anyhow::Result<bool> {
        (**self).remove_client(id).await
    }

    async fn list_invites(&self) -> anyhow::Result<Vec<InviteRecord>> {
        (**self).list_invites().await
    }

    async fn revoke_invite(&self, token_hash: [u8; 32]) -> anyhow::Result<bool> {
        (**self).revoke_invite(token_hash).await
    }
}

/// The data behind the built-in stores, and the operations on it, so the
/// memory and file versions behave the same.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct State {
    #[serde(default)]
    pub clients: Vec<ClientRecord>,
    #[serde(default)]
    pub invites: Vec<InviteRecord>,
}

impl State {
    pub fn is_allowed(&self, id: EndpointId) -> bool {
        self.clients.iter().any(|c| c.id == id)
    }

    pub fn record_seen(&mut self, id: EndpointId, at: UnixTime) {
        if let Some(client) = self.clients.iter_mut().find(|c| c.id == id) {
            client.last_seen = Some(at);
        }
    }

    /// Also prunes spent invites, as of the new one's creation.
    pub fn create_invite(&mut self, invite: InviteRecord) {
        self.prune_invites(invite.created_at);
        self.invites.retain(|i| i.token_hash != invite.token_hash);
        self.invites.push(invite);
    }

    /// Deletes the invites that [`InviteRecord::is_prunable`] at `now`.
    /// Returns whether there were any.
    pub fn prune_invites(&mut self, now: UnixTime) -> bool {
        let before = self.invites.len();
        self.invites.retain(|i| !i.is_prunable(now));
        self.invites.len() != before
    }

    pub fn redeem_invite(
        &mut self,
        token_hash: [u8; 32],
        client: EndpointId,
        now: UnixTime,
    ) -> Result<ClientRecord, PairError> {
        let invite = self
            .invites
            .iter_mut()
            .find(|i| i.token_hash == token_hash)
            .ok_or(PairError::Unknown)?;
        if invite.is_expired(now) {
            return Err(PairError::Expired);
        }
        if let Some(existing) = self.clients.iter().find(|c| c.id == client) {
            return Ok(existing.clone());
        }
        if invite.uses_left == 0 {
            return Err(PairError::UsedUp);
        }
        invite.uses_left -= 1;
        if invite.uses_left == 0 {
            invite.used_up_at = Some(now);
        }
        let record = ClientRecord {
            id: client,
            label: invite.label.clone(),
            added_at: now,
            last_seen: None,
        };
        self.clients.push(record.clone());
        Ok(record)
    }

    pub fn remove_client(&mut self, id: EndpointId) -> bool {
        let before = self.clients.len();
        self.clients.retain(|c| c.id != id);
        self.clients.len() != before
    }

    pub fn revoke_invite(&mut self, token_hash: [u8; 32]) -> bool {
        let before = self.invites.len();
        self.invites.retain(|i| i.token_hash != token_hash);
        self.invites.len() != before
    }
}

/// Keeps everything in memory, for tests and servers that don't need
/// pairings to survive a restart.
#[derive(Debug, Default)]
pub struct MemoryStore {
    state: Mutex<State>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> anyhow::Result<R> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(f(&mut state))
    }
}

#[async_trait]
impl Store for MemoryStore {
    async fn is_allowed(&self, id: EndpointId) -> anyhow::Result<bool> {
        self.with(|s| s.is_allowed(id))
    }

    async fn record_seen(&self, id: EndpointId, at: UnixTime) -> anyhow::Result<()> {
        self.with(|s| s.record_seen(id, at))
    }

    async fn create_invite(&self, invite: InviteRecord) -> anyhow::Result<()> {
        self.with(|s| s.create_invite(invite))
    }

    async fn redeem_invite(
        &self,
        token_hash: [u8; 32],
        client: EndpointId,
        now: UnixTime,
    ) -> anyhow::Result<Result<ClientRecord, PairError>> {
        self.with(|s| {
            s.prune_invites(now);
            s.redeem_invite(token_hash, client, now)
        })
    }

    async fn list_clients(&self) -> anyhow::Result<Vec<ClientRecord>> {
        self.with(|s| s.clients.clone())
    }

    async fn remove_client(&self, id: EndpointId) -> anyhow::Result<bool> {
        self.with(|s| s.remove_client(id))
    }

    async fn list_invites(&self) -> anyhow::Result<Vec<InviteRecord>> {
        self.with(|s| s.invites.clone())
    }

    async fn revoke_invite(&self, token_hash: [u8; 32]) -> anyhow::Result<bool> {
        self.with(|s| s.revoke_invite(token_hash))
    }
}

/// `[u8; 32]` as a hex string, so the JSON file stays readable.
mod hex32 {
    use data_encoding::HEXLOWER_PERMISSIVE;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(bytes: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&HEXLOWER_PERMISSIVE.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        let s = String::deserialize(d)?;
        HEXLOWER_PERMISSIVE
            .decode(s.as_bytes())
            .ok()
            .and_then(|v| v.try_into().ok())
            .ok_or_else(|| D::Error::custom("expected 64 hex characters"))
    }
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;

    use super::*;

    fn invite(uses: u32, expires_at: Option<UnixTime>) -> InviteRecord {
        InviteRecord {
            token_hash: [1; 32],
            label: Some("phone".into()),
            created_at: 100,
            expires_at,
            uses_left: uses,
            used_up_at: None,
        }
    }

    #[test]
    fn redeem_rules() {
        let a = SecretKey::generate().public();
        let b = SecretKey::generate().public();
        let mut state = State::default();
        assert_eq!(
            state.redeem_invite([1; 32], a, 100),
            Err(PairError::Unknown)
        );

        state.create_invite(invite(1, Some(200)));
        let record = state.redeem_invite([1; 32], a, 150).unwrap();
        assert_eq!(record.label.as_deref(), Some("phone"));
        assert_eq!(record.added_at, 150);
        // Already allowed: succeeds again without a use left.
        assert_eq!(state.redeem_invite([1; 32], a, 160), Ok(record));
        assert_eq!(state.redeem_invite([1; 32], b, 160), Err(PairError::UsedUp));
        assert_eq!(
            state.redeem_invite([1; 32], b, 200),
            Err(PairError::Expired)
        );
        assert_eq!(state.clients.len(), 1);
        assert_eq!(state.invites[0].used_up_at, Some(150));
    }

    #[test]
    fn prunes_spent_invites_after_retention() {
        let keep = SPENT_INVITE_RETENTION.as_secs();
        let a = SecretKey::generate().public();
        let with_hash = |hash, uses, expires_at| InviteRecord {
            token_hash: [hash; 32],
            ..invite(uses, expires_at)
        };
        let mut state = State::default();
        state.create_invite(with_hash(1, 1, None)); // used up at 150, below
        state.create_invite(with_hash(2, 1, Some(200))); // expires at 200
        state.create_invite(with_hash(3, 2, None)); // never spent
        state.create_invite(with_hash(4, 0, None)); // old record: no used_up_at
        state.redeem_invite([1; 32], a, 150).unwrap();

        // Within retention the reasons are still reported.
        assert!(!state.prune_invites(100 + keep - 1));
        assert_eq!(
            state.redeem_invite([2; 32], a, 210),
            Err(PairError::Expired)
        );
        // Spent since creation (100).
        assert!(state.prune_invites(100 + keep));
        assert_eq!(state.invites.len(), 3);
        // Used up at 150; expired at 200.
        assert!(state.prune_invites(150 + keep));
        assert!(state.prune_invites(200 + keep));
        let left: Vec<_> = state.invites.iter().map(|i| i.token_hash[0]).collect();
        assert_eq!(left, [3]);
        assert!(!state.prune_invites(UnixTime::MAX));
        assert_eq!(
            state.redeem_invite([1; 32], a, 200 + keep),
            Err(PairError::Unknown)
        );
        // The client stays.
        assert!(state.is_allowed(a));
    }

    #[test]
    fn creating_an_invite_prunes() {
        let mut state = State::default();
        state.create_invite(invite(1, Some(200)));
        let later = InviteRecord {
            token_hash: [2; 32],
            created_at: 200 + SPENT_INVITE_RETENTION.as_secs(),
            ..invite(1, None)
        };
        state.create_invite(later);
        assert_eq!(state.invites.len(), 1);
        assert_eq!(state.invites[0].token_hash, [2; 32]);
    }

    #[test]
    fn reads_records_without_used_up_at() {
        let json = format!(
            r#"{{"token_hash":"{}","label":null,"created_at":5,"expires_at":null,"uses_left":0}}"#,
            "01".repeat(32)
        );
        let record: InviteRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(record.used_up_at, None);
        assert!(record.is_prunable(5 + SPENT_INVITE_RETENTION.as_secs()));
    }

    #[test]
    fn record_json_is_readable() {
        let json = serde_json::to_string(&invite(1, None)).unwrap();
        assert!(json.contains(&"01".repeat(32)), "{json}");
        let back: InviteRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(back, invite(1, None));
    }
}
