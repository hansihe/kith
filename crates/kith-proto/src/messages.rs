//! Control messages. All of them are JSON objects in a frame; unknown
//! fields are ignored (serde's default) so either side can add some.

use iroh::EndpointId;
use serde::{Deserialize, Serialize};

use crate::{ExposedLabel, InviteToken};

/// Protocol version within [`ALPN`](crate::ALPN), sent in [`Welcome`].
/// Bumped for backwards-compatible additions; incompatible changes get a
/// new ALPN instead.
pub const PROTOCOL_VERSION: u32 = 0;

/// Server → phone on a uni stream, right after an allowed phone connects on
/// [`ALPN`](crate::ALPN). The phone treats the connection as ready only once
/// this arrives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    pub version: u32,
    /// Whether the server handles [`StreamHeader::exposed`]. Without it the
    /// phone opens no streams for exposed hosts: a server that ignores the
    /// field would take them for the app's own.
    #[serde(default, skip_serializing_if = "is_false")]
    pub exposes: bool,
}

impl Default for Welcome {
    fn default() -> Self {
        Self {
            version: PROTOCOL_VERSION,
            exposes: false,
        }
    }
}

fn is_false(b: &bool) -> bool {
    !b
}

/// Phone → server at the start of every bi stream on [`ALPN`](crate::ALPN).
/// Raw bytes follow in both directions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamHeader {
    /// The app whose pages opened the stream, when the server is one of
    /// that app's backends (reached at `<server id>.<app id>.alt`). `None`
    /// when the app is the server itself (`<server id>.alt`).
    ///
    /// It is the phone's claim: as trustworthy as the phone, but it doesn't
    /// depend on a browser checking anything. On the wire, the app id in
    /// z-base-32.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "z32")]
    pub from: Option<EndpointId>,
    /// What the server exposes by this label, when the stream is for
    /// `<label>-<server id>.alt` rather than the app
    /// ([`exposed`](crate::exposed)). Only to an app's own server, so never
    /// together with [`from`](Self::from); an invalid label is a protocol
    /// error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exposed: Option<ExposedLabel>,
}

/// Endpoint ids as z-base-32 strings, as in hostnames.
mod z32 {
    use iroh::EndpointId;
    use serde::{Deserialize, Deserializer, Serializer, de};

    pub fn serialize<S: Serializer>(id: &Option<EndpointId>, s: S) -> Result<S::Ok, S::Error> {
        match id {
            Some(id) => s.serialize_str(&id.to_z32()),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<EndpointId>, D::Error> {
        let Some(s) = Option::<String>::deserialize(d)? else {
            return Ok(None);
        };
        EndpointId::from_z32(&s)
            .map(Some)
            .map_err(|_| de::Error::custom(format!("not a z-base-32 endpoint id: {s:?}")))
    }
}

/// Phone → server, the only message on a [`PAIR_ALPN`](crate::PAIR_ALPN)
/// stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairRequest {
    pub token: InviteToken,
}

/// Server → phone, the reply to a [`PairRequest`].
///
/// On the wire: `{"status":"ok"}` or `{"status":"error","reason":"used_up"}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PairResponse {
    Ok,
    Error { reason: PairError },
}

impl From<Result<(), PairError>> for PairResponse {
    fn from(result: Result<(), PairError>) -> Self {
        match result {
            Ok(()) => Self::Ok,
            Err(reason) => Self::Error { reason },
        }
    }
}

impl From<PairResponse> for Result<(), PairError> {
    fn from(response: PairResponse) -> Self {
        match response {
            PairResponse::Ok => Ok(()),
            PairResponse::Error { reason } => Err(reason),
        }
    }
}

/// Why redeeming an invite failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum PairError {
    /// No such invite (never created, revoked, or a typo).
    #[error("unknown invite")]
    Unknown,
    #[error("invite expired")]
    Expired,
    /// Every use of the invite has been redeemed already.
    #[error("invite already used")]
    UsedUp,
    /// The server's app refused this phone.
    #[error("pairing denied")]
    Denied,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_header_from() {
        let app = iroh::SecretKey::from_bytes(&[1; 32]).public();
        let header = StreamHeader {
            from: Some(app),
            ..Default::default()
        };
        let json = serde_json::to_string(&header).unwrap();
        assert_eq!(json, format!(r#"{{"from":"{}"}}"#, app.to_z32()));
        assert_eq!(serde_json::from_str::<StreamHeader>(&json).unwrap(), header);
        assert_eq!(
            serde_json::from_str::<StreamHeader>(r#"{"from":null}"#).unwrap(),
            StreamHeader::default()
        );
        // The field reserved before for subdomain origins is ignored.
        assert_eq!(
            serde_json::from_str::<StreamHeader>(r#"{"app":"notes"}"#).unwrap(),
            StreamHeader::default()
        );
        for bad in [r#"{"from":"notes"}"#, r#"{"from":7}"#] {
            assert!(serde_json::from_str::<StreamHeader>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn stream_header_exposed() {
        let header = StreamHeader {
            exposed: Some("dev".parse().unwrap()),
            ..Default::default()
        };
        let json = serde_json::to_string(&header).unwrap();
        assert_eq!(json, r#"{"exposed":"dev"}"#);
        assert_eq!(serde_json::from_str::<StreamHeader>(&json).unwrap(), header);
        for bad in [
            r#"{"exposed":"Dev"}"#,
            r#"{"exposed":""}"#,
            r#"{"exposed":1}"#,
        ] {
            assert!(serde_json::from_str::<StreamHeader>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn welcome_exposes() {
        assert_eq!(
            serde_json::to_string(&Welcome::default()).unwrap(),
            r#"{"version":0}"#
        );
        let welcome = Welcome {
            exposes: true,
            ..Default::default()
        };
        let json = serde_json::to_string(&welcome).unwrap();
        assert_eq!(json, r#"{"version":0,"exposes":true}"#);
        assert_eq!(serde_json::from_str::<Welcome>(&json).unwrap(), welcome);
        // From a server from before exposed hosts.
        assert!(
            !serde_json::from_str::<Welcome>(r#"{"version":0}"#)
                .unwrap()
                .exposes
        );
    }

    #[test]
    fn wire_shapes() {
        assert_eq!(
            serde_json::to_string(&StreamHeader::default()).unwrap(),
            "{}"
        );
        assert_eq!(
            serde_json::to_string(&PairResponse::Error {
                reason: PairError::UsedUp
            })
            .unwrap(),
            r#"{"status":"error","reason":"used_up"}"#
        );
        assert_eq!(
            serde_json::to_string(&PairResponse::Ok).unwrap(),
            r#"{"status":"ok"}"#
        );
    }
}
