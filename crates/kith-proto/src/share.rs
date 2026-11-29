//! Sharing a signed app from a computer (`kith share`): the app's files,
//! served over iroh to whoever has the install secret.
//!
//! The computer's endpoint key is the app's publisher key, so the app's id
//! is also where its source is. A phone connects with [`SHARE_ALPN`] and
//! speaks HTTP/1.1 on each bi stream, without TLS (iroh authenticates both
//! ends and encrypts), as to an https directory source: `GET
//! /kith.manifest`, then each file by its path. Every request carries
//! `Authorization: Bearer <install secret>`; without it the answer is a
//! `403`. After installing or staging a version, the phone sends `POST
//! /done` with a [`Done`], so the computer can say a device has it.

use std::fmt;
use std::str::FromStr;

use data_encoding::BASE32_NOPAD;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use subtle::ConstantTimeEq;

/// ALPN of a shared app's source.
pub const SHARE_ALPN: &[u8] = b"kith-share/0";

/// Where the phone reports a version it installed or staged (`POST`).
pub const DONE_PATH: &str = "/done";

/// The body of `POST /done`, as JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Done {
    /// The version the device has now (installed, or staged for its next
    /// page load).
    pub version: u64,
}

const LEN: usize = 16;

/// The secret that lets a device get a shared app's files: install it, and
/// check for updates. 16 random bytes, written as 26 characters of
/// lowercase base32 without padding (like an invite token).
///
/// It keeps the app's source confidential: the app's id isn't a secret
/// (relays and address lookup see it). `Debug` doesn't print it, and
/// [`matches`](Self::matches) compares in constant time.
#[derive(Clone, Copy)]
pub struct InstallSecret([u8; LEN]);

impl InstallSecret {
    /// A fresh secret from the OS random number generator.
    pub fn generate() -> Self {
        Self(rand::random())
    }

    pub fn from_bytes(bytes: [u8; LEN]) -> Self {
        Self(bytes)
    }

    /// Whether `other` is this secret, in constant time.
    pub fn matches(&self, other: &Self) -> bool {
        self.0.ct_eq(&other.0).into()
    }

    /// The `Authorization` header's value: `Bearer <secret>`.
    pub fn bearer(&self) -> String {
        format!("Bearer {self}")
    }

    /// The secret in an `Authorization` header's value, if it is
    /// `Bearer <secret>`.
    pub fn from_bearer(value: &str) -> Option<Self> {
        let (scheme, token) = value.trim().split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("bearer") {
            return None;
        }
        token.parse().ok()
    }
}

impl PartialEq for InstallSecret {
    fn eq(&self, other: &Self) -> bool {
        self.matches(other)
    }
}

impl Eq for InstallSecret {}

impl fmt::Debug for InstallSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("InstallSecret(..)")
    }
}

impl fmt::Display for InstallSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&BASE32_NOPAD.encode(&self.0).to_ascii_lowercase())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid install secret: expected 26 base32 characters")]
pub struct SecretParseError;

impl FromStr for InstallSecret {
    type Err = SecretParseError;

    /// Accepts either case, since people may retype a secret.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bytes = BASE32_NOPAD
            .decode(s.trim().to_ascii_uppercase().as_bytes())
            .map_err(|_| SecretParseError)?;
        Ok(Self(bytes.try_into().map_err(|_| SecretParseError)?))
    }
}

impl Serialize for InstallSecret {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for InstallSecret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_hides() {
        let secret = InstallSecret::generate();
        let s = secret.to_string();
        assert_eq!(s.len(), 26);
        assert_eq!(s.parse::<InstallSecret>().unwrap(), secret);
        assert_eq!(s.to_uppercase().parse::<InstallSecret>().unwrap(), secret);
        assert!(!format!("{secret:?}").contains(&s));
        assert_ne!(InstallSecret::generate(), secret);
        for bad in ["", "abc", &s[..25], &format!("{s}a")] {
            assert!(bad.parse::<InstallSecret>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn bearer() {
        let secret = InstallSecret::generate();
        assert_eq!(InstallSecret::from_bearer(&secret.bearer()), Some(secret));
        assert_eq!(
            InstallSecret::from_bearer(&format!("bearer {secret}")),
            Some(secret)
        );
        assert_eq!(InstallSecret::from_bearer(&format!("Basic {secret}")), None);
        assert_eq!(InstallSecret::from_bearer("Bearer nope"), None);
        assert_eq!(InstallSecret::from_bearer(""), None);
    }
}
