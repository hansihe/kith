//! Control messages. All of them are JSON objects in a frame; unknown
//! fields are ignored (serde's default) so either side can add some.

use serde::{Deserialize, Serialize};

use crate::InviteToken;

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
}

impl Default for Welcome {
    fn default() -> Self {
        Self {
            version: PROTOCOL_VERSION,
        }
    }
}

/// Phone → server at the start of every bi stream on [`ALPN`](crate::ALPN).
/// Raw bytes follow in both directions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamHeader {
    /// Which app on the node the stream is for. Reserved for subdomain
    /// origins (`notes.<id>.alt`); `None` is the node's only app. Must be a
    /// DNS label, see [`validate_app_name`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
}

impl StreamHeader {
    /// Checks the fields a peer could get wrong.
    pub fn validate(&self) -> Result<(), InvalidAppName> {
        match &self.app {
            Some(app) => validate_app_name(app),
            None => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid app name {0:?}: expected 1-63 of [a-z0-9-], not starting or ending with '-'")]
pub struct InvalidAppName(pub String);

/// An app name has to work as a DNS label in front of the node's host:
/// 1-63 characters of `[a-z0-9-]`, not starting or ending with `-`.
pub fn validate_app_name(name: &str) -> Result<(), InvalidAppName> {
    let valid = (1..=63).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-');
    if valid {
        Ok(())
    } else {
        Err(InvalidAppName(name.to_owned()))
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
    fn app_names() {
        for good in ["a", "notes", "my-app", "x1", "0", &"a".repeat(63)] {
            assert_eq!(validate_app_name(good), Ok(()), "{good}");
        }
        for bad in [
            "",
            "-a",
            "a-",
            "-",
            "Notes",
            "my_app",
            "a.b",
            "ü",
            " a",
            &"a".repeat(64),
        ] {
            assert!(validate_app_name(bad).is_err(), "{bad:?}");
        }
        assert!(StreamHeader::default().validate().is_ok());
        let header = StreamHeader {
            app: Some("Bad".into()),
        };
        assert!(header.validate().is_err());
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
