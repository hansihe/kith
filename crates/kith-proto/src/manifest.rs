//! `kith.manifest`: what a signed app consists of, signed by its publisher.
//!
//! A signed app's origin is `https://<publisher key>.alt`. Its source (an
//! https base URL) or its bundle file has `kith.manifest` at its root: one
//! header line, then the manifest as JSON.
//!
//! ```text
//! kith-manifest-v1 <publisher key, z-base-32> <signature, base64url>
//! {"version": 42, "fallback": "/index.html", "files": {"/index.html": {"sha256": "…"}}}
//! ```
//!
//! The signature is Ed25519 by the publisher key over
//! [`SIGNING_CONTEXT`]` || body`, where the body is every byte after the
//! first `\n`. Verifying splits at the first `\n`, checks the header,
//! verifies, and only then parses the JSON, so nothing needs a canonical
//! form. The phone fetches every listed file, checks its hash, and serves
//! the app itself (see docs/design.md, "Signed apps").

use std::collections::BTreeMap;
use std::fmt;

use data_encoding::{BASE64URL_NOPAD, HEXLOWER, HEXLOWER_PERMISSIVE};
use iroh::{PublicKey, SecretKey, Signature};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use url::Url;

use crate::link::check_src;

/// The manifest's file name, at the root of a signed app's source. Kith
/// serves it at `/kith.manifest` too, so it can't be one of the app's files.
pub const MANIFEST_FILE: &str = "kith.manifest";

/// First word of the header line: the format and its version.
pub const MANIFEST_TAG: &str = "kith-manifest-v1";

/// Signed in front of the body, so a manifest signature can never count as
/// anything else the same key signs (an iroh endpoint's handshakes, its
/// pkarr records).
pub const SIGNING_CONTEXT: &[u8] = b"kith-manifest-v1\0";

/// Largest `kith.manifest` accepted, header included.
pub const MAX_MANIFEST_LEN: usize = 4 << 20;

/// Most files one manifest may list.
pub const MAX_FILES: usize = 20_000;

/// A manifest's body: the app's version and every file it may serve.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// Must increase with every release. The phone never installs a version
    /// lower than or equal to the one it has.
    pub version: u64,
    /// Served for navigations to paths that aren't listed (single-page apps
    /// with client-side routing). Must be one of [`files`](Self::files).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
    /// Where updates come from: a base URL with the rules of an add link's
    /// `src` ([`AppLink::src`](crate::AppLink::src)). Phones use it besides
    /// the source they know, and switch to it once it answers with a newer
    /// version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The source has the whole app as this `.kith` file (a file name, no
    /// `/`) next to `kith.manifest`, rather than every file at its path:
    /// for hosts with flat file lists, like GitHub Releases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle: Option<String>,
    /// Every file, by path (`/` first, decoded, e.g. `/a b.txt`).
    pub files: BTreeMap<String, FileEntry>,
}

/// One file of a [`Manifest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileEntry {
    /// SHA-256 of the file's bytes, hex in JSON.
    #[serde(with = "hex32")]
    pub sha256: [u8; 32],
}

impl FileEntry {
    pub fn of(bytes: &[u8]) -> Self {
        Self {
            sha256: Sha256::digest(bytes).into(),
        }
    }

    /// The hash in lowercase hex, e.g. for an `ETag` or a file name.
    pub fn hex(&self) -> String {
        HEXLOWER.encode(&self.sha256)
    }
}

/// What a request for a path resolves to, see [`Manifest::resolve`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resolved<'a> {
    /// The listed path that is served.
    pub path: &'a str,
    pub file: FileEntry,
    /// Whether it is the fallback for an unlisted path.
    pub fallback: bool,
}

impl Manifest {
    /// Checks what the type alone can't: every path is well formed, and
    /// the fallback is one of the files.
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.files.len() > MAX_FILES {
            return Err(ManifestError::Invalid(format!(
                "{} files, at most {MAX_FILES}",
                self.files.len()
            )));
        }
        for path in self.files.keys() {
            check_path(path)?;
        }
        if let Some(fallback) = &self.fallback
            && !self.files.contains_key(fallback)
        {
            return Err(ManifestError::Invalid(format!(
                "fallback {fallback:?} isn't one of the files"
            )));
        }
        if let Some(source) = &self.source {
            check_src(source).map_err(|e| ManifestError::Invalid(format!("source: {e}")))?;
        }
        if let Some(bundle) = &self.bundle {
            check_file_name(bundle)?;
        }
        Ok(())
    }

    /// [`source`](Self::source) as a URL, normalised as an add link's
    /// (a trailing `/` added). `None` without one, or if it isn't valid
    /// (which [`validate`](Self::validate) refuses).
    pub fn source_url(&self) -> Option<Url> {
        check_src(self.source.as_ref()?).ok()
    }

    /// The file for a request to `path` (decoded, without the query): the
    /// listed file, `index.html` in the directory for a path ending in
    /// `/`, or for a navigation the fallback.
    pub fn resolve(&self, path: &str, navigation: bool) -> Option<Resolved<'_>> {
        let index;
        let wanted = if path.ends_with('/') {
            index = format!("{path}index.html");
            &index
        } else {
            path
        };
        if let Some((path, file)) = self.files.get_key_value(wanted) {
            return Some(Resolved {
                path,
                file: *file,
                fallback: false,
            });
        }
        let fallback = self.fallback.as_ref().filter(|_| navigation)?;
        let (path, file) = self.files.get_key_value(fallback)?;
        Some(Resolved {
            path,
            file: *file,
            fallback: true,
        })
    }
}

/// A path a manifest may list: absolute, no empty, `.` or `..` segments,
/// no trailing `/`, no `\`, control characters, `?` or `#`, and not
/// `/kith.manifest`.
fn check_path(path: &str) -> Result<(), ManifestError> {
    let bad = |why: &str| Err(ManifestError::Invalid(format!("path {path:?}: {why}")));
    let Some(rest) = path.strip_prefix('/') else {
        return bad("must start with /");
    };
    if path.len() > 1024 {
        return bad("longer than 1024 bytes");
    }
    if rest
        .split('/')
        .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return bad("empty, . or .. segment (or a trailing /)");
    }
    if path
        .chars()
        .any(|c| c.is_control() || matches!(c, '\\' | '?' | '#'))
    {
        return bad("control character, \\, ? or #");
    }
    if rest == MANIFEST_FILE {
        return bad("reserved for the manifest");
    }
    Ok(())
}

/// A bundle's file name: one path segment, as in a URL.
fn check_file_name(name: &str) -> Result<(), ManifestError> {
    let bad = |why: &str| Err(ManifestError::Invalid(format!("bundle {name:?}: {why}")));
    if name.is_empty() || name == "." || name == ".." || name.len() > 255 {
        return bad("not a file name");
    }
    if name
        .chars()
        .any(|c| c.is_control() || matches!(c, '/' | '\\' | '?' | '#'))
    {
        return bad("control character, /, \\, ? or #");
    }
    if name == MANIFEST_FILE {
        return bad("that's the manifest");
    }
    Ok(())
}

/// A verified `kith.manifest`: the publisher, the manifest, and the file
/// as it was signed.
#[derive(Clone, PartialEq, Eq)]
pub struct SignedManifest {
    publisher: PublicKey,
    manifest: Manifest,
    raw: Vec<u8>,
}

impl fmt::Debug for SignedManifest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignedManifest")
            .field("publisher", &format_args!("{}", self.publisher.fmt_short()))
            .field("version", &self.manifest.version)
            .field("files", &self.manifest.files.len())
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("larger than {MAX_MANIFEST_LEN} bytes")]
    TooLarge,
    #[error("not a {MANIFEST_TAG} file: {0}")]
    Header(String),
    #[error("signed by {found}, expected {expected}")]
    WrongKey { expected: String, found: String },
    #[error("bad signature")]
    BadSignature,
    #[error("body: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid manifest: {0}")]
    Invalid(String),
}

impl SignedManifest {
    /// Validates `manifest` and signs it with `key`. The body is the JSON,
    /// pretty-printed, with a final newline.
    pub fn sign(key: &SecretKey, manifest: Manifest) -> Result<Self, ManifestError> {
        manifest.validate()?;
        let mut body = serde_json::to_vec_pretty(&manifest)?;
        body.push(b'\n');
        let signature = key.sign(&signed_bytes(&body));
        let mut raw = format!(
            "{MANIFEST_TAG} {} {}\n",
            key.public().to_z32(),
            BASE64URL_NOPAD.encode(&signature.to_bytes())
        )
        .into_bytes();
        raw.extend_from_slice(&body);
        if raw.len() > MAX_MANIFEST_LEN {
            return Err(ManifestError::TooLarge);
        }
        Ok(Self {
            publisher: key.public(),
            manifest,
            raw,
        })
    }

    /// Verifies a `kith.manifest` file. With `expected`, a manifest by any
    /// other key is refused before its signature or body are looked at.
    pub fn verify(raw: &[u8], expected: Option<PublicKey>) -> Result<Self, ManifestError> {
        if raw.len() > MAX_MANIFEST_LEN {
            return Err(ManifestError::TooLarge);
        }
        let header_err = |why: &str| ManifestError::Header(why.to_owned());
        let newline = raw
            .iter()
            .position(|&b| b == b'\n')
            .ok_or_else(|| header_err("no header line"))?;
        let (header, body) = (&raw[..newline], &raw[newline + 1..]);
        let header = std::str::from_utf8(header).map_err(|_| header_err("not UTF-8"))?;
        let mut words = header.split(' ');
        if words.next() != Some(MANIFEST_TAG) {
            return Err(header_err(&format!("doesn't start with {MANIFEST_TAG:?}")));
        }
        let (Some(key), Some(signature), None) = (words.next(), words.next(), words.next()) else {
            return Err(header_err("expected a key and a signature"));
        };
        let publisher = PublicKey::from_z32(key).map_err(|_| header_err("bad key"))?;
        if let Some(expected) = expected
            && expected != publisher
        {
            return Err(ManifestError::WrongKey {
                expected: expected.to_z32(),
                found: publisher.to_z32(),
            });
        }
        let signature: [u8; Signature::LENGTH] = BASE64URL_NOPAD
            .decode(signature.as_bytes())
            .ok()
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| header_err("bad signature encoding"))?;
        publisher
            .verify(&signed_bytes(body), &Signature::from_bytes(&signature))
            .map_err(|_| ManifestError::BadSignature)?;
        let manifest: Manifest = serde_json::from_slice(body)?;
        manifest.validate()?;
        Ok(Self {
            publisher,
            manifest,
            raw: raw.to_vec(),
        })
    }

    pub fn publisher(&self) -> PublicKey {
        self.publisher
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn version(&self) -> u64 {
        self.manifest.version
    }

    /// The file, byte for byte as signed.
    pub fn as_bytes(&self) -> &[u8] {
        &self.raw
    }
}

fn signed_bytes(body: &[u8]) -> Vec<u8> {
    [SIGNING_CONTEXT, body].concat()
}

mod hex32 {
    use super::*;

    pub fn serialize<S: Serializer>(bytes: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&HEXLOWER.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        let s = String::deserialize(d)?;
        HEXLOWER_PERMISSIVE
            .decode(s.as_bytes())
            .ok()
            .and_then(|b| b.try_into().ok())
            .ok_or_else(|| serde::de::Error::custom("expected 64 hex characters"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> Manifest {
        Manifest {
            version: 3,
            fallback: Some("/index.html".into()),
            files: [
                ("/index.html", &b"<p>hi"[..]),
                ("/a/app.js", b"1"),
                ("/a/index.html", b"<p>a"),
            ]
            .into_iter()
            .map(|(p, b)| (p.to_owned(), FileEntry::of(b)))
            .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn sign_and_verify() {
        let key = SecretKey::generate();
        let signed = SignedManifest::sign(&key, manifest()).unwrap();
        let raw = signed.as_bytes();
        let text = std::str::from_utf8(raw).unwrap();
        assert!(
            text.starts_with(&format!("kith-manifest-v1 {} ", key.public().to_z32())),
            "{text}"
        );
        assert!(text.contains("\"sha256\": \""), "{text}");

        let verified = SignedManifest::verify(raw, Some(key.public())).unwrap();
        assert_eq!(verified, signed);
        assert_eq!(verified.manifest(), &manifest());
        assert_eq!(SignedManifest::verify(raw, None).unwrap(), signed);
    }

    #[test]
    fn refuses_tampering_and_other_keys() {
        let key = SecretKey::generate();
        let raw = SignedManifest::sign(&key, manifest())
            .unwrap()
            .as_bytes()
            .to_vec();
        let other = SecretKey::generate().public();
        assert!(matches!(
            SignedManifest::verify(&raw, Some(other)),
            Err(ManifestError::WrongKey { .. })
        ));

        // Any change to the body, even whitespace or line endings.
        let text = String::from_utf8(raw.clone()).unwrap();
        for changed in [
            text.replace("\"version\": 3", "\"version\": 4"),
            text.replace('\n', "\r\n").replacen("\r\n", "\n", 1),
            format!("{text} "),
        ] {
            assert!(
                matches!(
                    SignedManifest::verify(changed.as_bytes(), None),
                    Err(ManifestError::BadSignature)
                ),
                "{changed}"
            );
        }

        // Someone else's key in the header, with the original signature.
        let forged = text.replacen(&key.public().to_z32(), &other.to_z32(), 1);
        assert!(matches!(
            SignedManifest::verify(forged.as_bytes(), None),
            Err(ManifestError::BadSignature)
        ));

        // A signature over the body alone, without the context.
        let (header, body) = text.split_once('\n').unwrap();
        let bare = key.sign(body.as_bytes());
        let mut words: Vec<&str> = header.split(' ').collect();
        let encoded = BASE64URL_NOPAD.encode(&bare.to_bytes());
        words[2] = &encoded;
        let no_context = format!("{}\n{body}", words.join(" "));
        assert!(matches!(
            SignedManifest::verify(no_context.as_bytes(), None),
            Err(ManifestError::BadSignature)
        ));
    }

    #[test]
    fn header_errors() {
        let key = SecretKey::generate().public().to_z32();
        for bad in [
            "".to_owned(),
            "kith-manifest-v1".to_owned(),
            format!("kith-manifest-v2 {key} AAAA\n{{}}"),
            format!("kith-manifest-v1 {key}\n{{}}"),
            "kith-manifest-v1 nope AAAA\n{}".to_owned(),
            format!("kith-manifest-v1 {key} !!\n{{}}"),
            format!("kith-manifest-v1 {key} AAAA extra\n{{}}"),
        ] {
            assert!(
                matches!(
                    SignedManifest::verify(bad.as_bytes(), None),
                    Err(ManifestError::Header(_))
                ),
                "{bad}"
            );
        }
        assert!(matches!(
            SignedManifest::verify(&vec![b'x'; MAX_MANIFEST_LEN + 1], None),
            Err(ManifestError::TooLarge)
        ));
    }

    #[test]
    fn sources_and_bundles() {
        let key = SecretKey::generate();
        let with = Manifest {
            source: Some("https://github.com/a/b/releases/latest/download".into()),
            bundle: Some("notes.kith".into()),
            ..manifest()
        };
        let signed = SignedManifest::sign(&key, with.clone()).unwrap();
        let verified = SignedManifest::verify(signed.as_bytes(), None).unwrap();
        assert_eq!(verified.manifest(), &with);
        assert_eq!(
            with.source_url().unwrap().as_str(),
            "https://github.com/a/b/releases/latest/download/"
        );
        // Without them, the JSON doesn't mention them.
        let plain = SignedManifest::sign(&key, manifest()).unwrap();
        let text = std::str::from_utf8(plain.as_bytes()).unwrap();
        assert!(
            !text.contains("source") && !text.contains("bundle"),
            "{text}"
        );
        assert_eq!(manifest().source_url(), None);

        for (source, bundle) in [
            (Some("http://example.com/"), None),
            (Some("nope"), None),
            (Some("https://example.com/?x"), None),
            (None, Some("")),
            (None, Some("a/b.kith")),
            (None, Some("..")),
            (None, Some("kith.manifest")),
        ] {
            let bad = Manifest {
                source: source.map(Into::into),
                bundle: bundle.map(Into::into),
                ..manifest()
            };
            assert!(
                matches!(bad.validate(), Err(ManifestError::Invalid(_))),
                "{source:?} {bundle:?}"
            );
        }
    }

    #[test]
    fn paths_are_checked() {
        let key = SecretKey::generate();
        for path in [
            "index.html",
            "/",
            "/a/",
            "/a//b",
            "/a/../b",
            "/./a",
            "/a\\b",
            "/a?b",
            "/a\nb",
            "/kith.manifest",
        ] {
            let mut m = manifest();
            m.files.insert(path.into(), FileEntry::of(b""));
            assert!(
                matches!(
                    SignedManifest::sign(&key, m),
                    Err(ManifestError::Invalid(_))
                ),
                "{path:?}"
            );
        }
        let mut m = manifest();
        m.fallback = Some("/missing.html".into());
        assert!(matches!(m.validate(), Err(ManifestError::Invalid(_))));

        // Fine: other characters, a directory called kith.manifest.
        let mut m = manifest();
        for path in ["/a b.txt", "/ü.js", "/kith.manifest/x", "/.well-known/x"] {
            m.files.insert(path.into(), FileEntry::of(b""));
        }
        m.validate().unwrap();
    }

    #[test]
    fn resolves_paths() {
        let m = manifest();
        let hit = |path, nav| m.resolve(path, nav).map(|r| (r.path, r.fallback));
        assert_eq!(hit("/index.html", false), Some(("/index.html", false)));
        assert_eq!(hit("/", false), Some(("/index.html", false)));
        assert_eq!(hit("/a/", false), Some(("/a/index.html", false)));
        assert_eq!(hit("/a/app.js", true), Some(("/a/app.js", false)));
        assert_eq!(hit("/a", false), None);
        assert_eq!(hit("/notes/7", false), None);
        assert_eq!(hit("/notes/7", true), Some(("/index.html", true)));

        let mut m = m;
        m.fallback = None;
        assert_eq!(m.resolve("/notes/7", true), None);
    }

    #[test]
    fn unknown_fields_and_hex_case() {
        let json = format!(
            r#"{{"version": 1, "new": true, "files": {{"/x": {{"sha256": "{}", "size": 1}}}}}}"#,
            "AB".repeat(32)
        );
        let m: Manifest = serde_json::from_str(&json).unwrap();
        assert_eq!(m.files["/x"].sha256, [0xab; 32]);
        assert_eq!(m.fallback, None);
    }
}
