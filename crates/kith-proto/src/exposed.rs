//! Exposed hosts: what an app's server exposes besides the app, each at a
//! host of its own, `<label>-<app id>.alt`. Another site than the app's, so
//! it shares no cookies or storage with it (`.alt` is a public suffix).
//!
//! Streams for one go over the app's connection with the label in
//! [`StreamHeader::exposed`](crate::StreamHeader::exposed), to a server that
//! said it handles them ([`Welcome::exposes`](crate::Welcome::exposes)).

use std::fmt;
use std::str::FromStr;

use iroh::EndpointId;
use serde::{Deserialize, Serialize};

/// The longest label: with the hyphen and the 52 characters of an id, the
/// host's first part is one DNS label of 63 characters.
pub const MAX_EXPOSED_LABEL_LEN: usize = 10;

/// The name a server exposes something by: 1 to [`MAX_EXPOSED_LABEL_LEN`]
/// characters of `a-z0-9`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ExposedLabel(String);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "not an exposed host's label: {0:?} (1 to {MAX_EXPOSED_LABEL_LEN} characters of a-z and 0-9)"
)]
pub struct LabelParseError(String);

impl ExposedLabel {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `<label>-<app>.alt`.
    pub fn host(&self, app: EndpointId) -> String {
        format!("{}-{}.alt", self.0, app.to_z32())
    }

    /// Parses a host made by [`host`](Self::host): the app and the label.
    /// Expects it lowercase, without a trailing dot. Ids contain no hyphen,
    /// so what follows the last one is the app's id.
    pub fn from_host(host: &str) -> Option<(EndpointId, Self)> {
        let (label, app) = host.strip_suffix(".alt")?.rsplit_once('-')?;
        Some((EndpointId::from_z32(app).ok()?, label.parse().ok()?))
    }
}

impl FromStr for ExposedLabel {
    type Err = LabelParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let valid = (1..=MAX_EXPOSED_LABEL_LEN).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
        if valid {
            Ok(Self(s.to_owned()))
        } else {
            Err(LabelParseError(s.to_owned()))
        }
    }
}

impl TryFrom<String> for ExposedLabel {
    type Error = LabelParseError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<ExposedLabel> for String {
    fn from(label: ExposedLabel) -> Self {
        label.0
    }
}

impl fmt::Display for ExposedLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        for good in ["a", "dev", "5173", "abcdefghij", "x0"] {
            assert_eq!(good.parse::<ExposedLabel>().unwrap().as_str(), good);
        }
        for bad in ["", "abcdefghijk", "Dev", "dev-1", "a.b", "a_b", "ä", " a"] {
            assert!(bad.parse::<ExposedLabel>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn hosts() {
        let app = iroh::SecretKey::from_bytes(&[1; 32]).public();
        let label: ExposedLabel = "5173".parse().unwrap();
        let host = label.host(app);
        assert_eq!(host, format!("5173-{}.alt", app.to_z32()));
        assert!(host.len() - ".alt".len() <= 63);
        let longest: ExposedLabel = "abcdefghij".parse().unwrap();
        assert_eq!(longest.host(app).len() - ".alt".len(), 63);
        assert_eq!(ExposedLabel::from_host(&host), Some((app, label)));

        let id = app.to_z32();
        for bad in [
            format!("{id}.alt"),
            format!("-{id}.alt"),
            format!("dev-{id}"),
            format!("dev-{id}.alt.alt"),
            format!("dev-x{id}.alt"),
            format!("a-b-{id}.alt"),
            format!("dev.{id}.alt"),
            format!("dev-{id}.{id}.alt"),
            format!("abcdefghijk-{id}.alt"),
            "dev-notanid.alt".to_owned(),
        ] {
            assert_eq!(ExposedLabel::from_host(&bad), None, "{bad}");
        }
    }

    #[test]
    fn serde_validates() {
        let label: ExposedLabel = serde_json::from_str(r#""dev""#).unwrap();
        assert_eq!(serde_json::to_string(&label).unwrap(), r#""dev""#);
        for bad in [r#""""#, r#""DEV""#, r#""a-b""#, "7", "null"] {
            assert!(serde_json::from_str::<ExposedLabel>(bad).is_err(), "{bad}");
        }
    }
}
