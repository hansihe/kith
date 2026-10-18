//! Invite tokens.

use std::fmt;
use std::str::FromStr;

use data_encoding::BASE32_NOPAD;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

const LEN: usize = 16;

/// A one-time secret that lets a phone add itself to a server's allowed
/// list. 16 random bytes; written as 26 characters of lowercase base32
/// without padding.
///
/// The server stores only [`hash`](Self::hash), so a leaked store doesn't
/// leak usable invites. `Debug` doesn't print the token either; use
/// `Display` where it is meant to be shown.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct InviteToken([u8; LEN]);

impl InviteToken {
    /// A fresh token from the OS random number generator.
    pub fn generate() -> Self {
        Self(rand::random())
    }

    pub fn from_bytes(bytes: [u8; LEN]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; LEN] {
        &self.0
    }

    /// What the server stores instead of the token. A plain hash is
    /// enough: the token is 128 random bits, so there is nothing to brute
    /// force.
    pub fn hash(&self) -> [u8; 32] {
        *blake3::hash(&self.0).as_bytes()
    }
}

impl fmt::Debug for InviteToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("InviteToken(..)")
    }
}

impl fmt::Display for InviteToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&BASE32_NOPAD.encode(&self.0).to_ascii_lowercase())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid invite token: expected 26 base32 characters")]
pub struct TokenParseError;

impl FromStr for InviteToken {
    type Err = TokenParseError;

    /// Accepts either case, since people may retype a token.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bytes = BASE32_NOPAD
            .decode(s.trim().to_ascii_uppercase().as_bytes())
            .map_err(|_| TokenParseError)?;
        Ok(Self(bytes.try_into().map_err(|_| TokenParseError)?))
    }
}

impl Serialize for InviteToken {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for InviteToken {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_round_trip() {
        let token = InviteToken::generate();
        let s = token.to_string();
        assert_eq!(s.len(), 26);
        assert!(
            s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        );
        assert_eq!(s.parse::<InviteToken>().unwrap(), token);
        assert_eq!(s.to_uppercase().parse::<InviteToken>().unwrap(), token);
    }

    #[test]
    fn rejects_bad_input() {
        let s = InviteToken::generate().to_string();
        for bad in ["", "abc", &s[..25], &format!("{s}a"), &format!("{s}====")] {
            assert!(bad.parse::<InviteToken>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn debug_hides_token() {
        let token = InviteToken::generate();
        let debug = format!("{token:?}");
        assert!(!debug.contains(&token.to_string()));
    }

    #[test]
    fn hash_is_stable_and_distinct() {
        let a = InviteToken::from_bytes([1; 16]);
        let b = InviteToken::from_bytes([2; 16]);
        assert_eq!(a.hash(), a.hash());
        assert_ne!(a.hash(), b.hash());
        assert_ne!(a.hash()[..16], a.as_bytes()[..]);
    }
}
