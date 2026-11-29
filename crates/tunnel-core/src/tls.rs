//! TLS for `https://<id>.alt`, ended here. A local CA, name-constrained to
//! `.alt`, signs a leaf for each host the browser asks for; only Kith's
//! browser trusts the CA (the app hands it to its runtime), and the
//! connector gets the plain bytes as before. The tunnel still never parses
//! HTTP: iroh already authenticates and encrypts the connection, and TLS
//! here only makes each app a secure origin in the browser.
//!
//! The CA is made once per install and kept ([`LocalCa::load_or_create`]),
//! so the browser's trust in it doesn't change from one start to the next.
//! Leaves live in memory.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose,
    GeneralSubtree, IsCa, Issuer, KeyPair, KeyUsagePurpose, NameConstraints,
};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::TlsAcceptor;
use tracing::{info, warn};

/// The CA's common name. The app's browser keeps one CA by this name, and
/// replaces any other it has (an earlier install's).
pub const CA_NAME: &str = "Kith local CA";

/// The file [`LocalCa::load_or_create`] keeps the CA in.
const FILE: &str = "local-ca";
const FILE_MAGIC: &[u8; 8] = b"kithca1\n";

/// How long a leaf is valid for, and how long one is used before a new one
/// is made (so a long-running process never serves an expired one).
const LEAF_VALIDITY: time::Duration = time::Duration::days(90);
const LEAF_REUSE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

pub struct LocalCa {
    issuer: Issuer<'static, KeyPair>,
    der: CertificateDer<'static>,
    leaves: Mutex<HashMap<String, (Instant, TlsAcceptor)>>,
}

impl LocalCa {
    /// A new CA, kept in memory only.
    pub fn new() -> anyhow::Result<Self> {
        let key = KeyPair::generate()?;
        let now = time::OffsetDateTime::now_utc();
        let mut params = ca_params();
        params.not_before = now - time::Duration::days(1);
        // A private root: what limits it is the name constraint and who
        // trusts it, not its expiry.
        params.not_after = now + time::Duration::days(100 * 365);
        let der = params.self_signed(&key)?.der().clone();
        Ok(Self::from_parts(key, der))
    }

    /// The CA kept in `dir`, or a new one, written there (owner-only)
    /// before it is used. One that can't be read is replaced.
    pub fn load_or_create(dir: &Path) -> anyhow::Result<Self> {
        let path = dir.join(FILE);
        match fs::read(&path) {
            Ok(bytes) => match Self::decode(&bytes) {
                Ok(ca) => return Ok(ca),
                Err(e) => warn!(path = %path.display(), "replacing the local CA: {e:#}"),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(anyhow::Error::new(e).context(format!("{}", path.display()))),
        }
        let ca = Self::new()?;
        fs::create_dir_all(dir)?;
        write_private(&path, &ca.encode())?;
        info!(path = %path.display(), "made a local CA");
        Ok(ca)
    }

    fn from_parts(key: KeyPair, der: CertificateDer<'static>) -> Self {
        Self {
            // Leaves name the issuer by its subject and key, which are the
            // same as when the certificate was made.
            issuer: Issuer::new(ca_params(), key),
            der,
            leaves: Mutex::default(),
        }
    }

    /// `magic | key length (u32 BE) | key (PKCS#8 DER) | certificate (DER)`.
    fn encode(&self) -> Vec<u8> {
        let key = self.issuer.key().serialize_der();
        let mut out = FILE_MAGIC.to_vec();
        out.extend_from_slice(&u32::try_from(key.len()).expect("small key").to_be_bytes());
        out.extend_from_slice(&key);
        out.extend_from_slice(&self.der);
        out
    }

    fn decode(bytes: &[u8]) -> anyhow::Result<Self> {
        let rest = bytes
            .strip_prefix(FILE_MAGIC)
            .ok_or_else(|| anyhow::anyhow!("not a local CA file"))?;
        anyhow::ensure!(rest.len() >= 4, "truncated");
        let (len, rest) = rest.split_at(4);
        let len = u32::from_be_bytes(len.try_into().expect("4 bytes")) as usize;
        anyhow::ensure!(rest.len() > len, "truncated");
        let (key, cert) = rest.split_at(len);
        // Both were written together, in one file, all or nothing.
        let key = KeyPair::try_from(key)?;
        Ok(Self::from_parts(key, CertificateDer::from(cert.to_vec())))
    }

    /// The CA certificate, DER: what the browser is to trust.
    pub fn der(&self) -> &[u8] {
        &self.der
    }

    /// An acceptor with a leaf for `host`, which must be an `.alt` host.
    pub fn acceptor(&self, host: &str) -> anyhow::Result<TlsAcceptor> {
        if let Some((made, acceptor)) = self.leaves.lock().unwrap().get(host)
            && made.elapsed() < LEAF_REUSE
        {
            return Ok(acceptor.clone());
        }
        let config = Arc::new(self.leaf_config(host)?);
        let acceptor = TlsAcceptor::from(config);
        self.leaves
            .lock()
            .unwrap()
            .insert(host.to_owned(), (Instant::now(), acceptor.clone()));
        Ok(acceptor)
    }

    fn leaf_config(&self, host: &str) -> anyhow::Result<ServerConfig> {
        anyhow::ensure!(
            host.ends_with(".alt") && host.len() > ".alt".len(),
            "not an .alt host: {host}"
        );
        let mut params = CertificateParams::new(vec![host.to_owned()])?;
        params.distinguished_name = DistinguishedName::new();
        params.is_ca = IsCa::NoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let now = time::OffsetDateTime::now_utc();
        params.not_before = now - time::Duration::days(1);
        params.not_after = now + LEAF_VALIDITY;
        let key = KeyPair::generate()?;
        let leaf = params.signed_by(&key, &self.issuer)?;
        let chain = vec![leaf.der().clone(), self.der.clone()];
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
        let mut config =
            ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()?
                .with_no_client_auth()
                .with_single_cert(chain, key)?;
        // The connector carries bytes, not requests: HTTP/1.1 only.
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(config)
    }
}

/// What the CA certificate says, apart from its key and validity.
fn ca_params() -> CertificateParams {
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, CA_NAME);
    params.distinguished_name = dn;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    // Even a stolen key can't vouch for anything outside .alt.
    params.name_constraints = Some(NameConstraints {
        permitted_subtrees: vec![GeneralSubtree::DnsName("alt".into())],
        excluded_subtrees: vec![],
    });
    params
}

fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!("{:016x}.tmp", rand::random::<u64>()));
    let result = (|| {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&tmp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        fs::remove_file(&tmp).ok();
    }
    result
}

#[cfg(test)]
mod tests {
    use rustls::client::WebPkiServerVerifier;
    use rustls::client::danger::ServerCertVerifier;
    use rustls::pki_types::{ServerName, UnixTime};

    use super::*;

    fn verifier(ca: &LocalCa) -> Arc<WebPkiServerVerifier> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca.der.clone()).unwrap();
        WebPkiServerVerifier::builder_with_provider(
            Arc::new(roots),
            Arc::new(rustls::crypto::ring::default_provider()),
        )
        .build()
        .unwrap()
    }

    /// A leaf for `name` signed by the CA, bypassing the `.alt` check.
    fn forged_leaf(ca: &LocalCa, name: &str) -> CertificateDer<'static> {
        let mut params = CertificateParams::new(vec![name.to_owned()]).unwrap();
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let key = KeyPair::generate().unwrap();
        params.signed_by(&key, &ca.issuer).unwrap().der().clone()
    }

    fn verify(ca: &LocalCa, leaf: &CertificateDer<'_>, name: &str) -> Result<(), rustls::Error> {
        verifier(ca)
            .verify_server_cert(
                leaf,
                &[],
                &ServerName::try_from(name.to_owned()).unwrap(),
                &[],
                UnixTime::now(),
            )
            .map(|_| ())
    }

    #[test]
    fn leaves_verify_for_alt_hosts_only() {
        let ca = LocalCa::new().unwrap();
        let host = "abc.alt";
        verify(&ca, &forged_leaf(&ca, host), host).unwrap();
        verify(&ca, &forged_leaf(&ca, "b.abc.alt"), "b.abc.alt").unwrap();
        // The name constraint: even signed by the CA, a leaf outside .alt
        // is refused (a stolen key can't vouch for other sites).
        for name in ["example.com", "alt.example.com", "xalt"] {
            let err = verify(&ca, &forged_leaf(&ca, name), name).unwrap_err();
            assert!(
                format!("{err:?}").contains("NameConstraint"),
                "{name}: {err:?}"
            );
        }
        // And the CA itself won't sign one.
        for host in ["example.com", ".alt", "alt", "x.alt.example"] {
            assert!(ca.acceptor(host).is_err(), "{host}");
        }
        assert!(ca.acceptor(host).is_ok());
    }

    #[test]
    fn the_ca_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let first = LocalCa::load_or_create(dir.path()).unwrap();
        let again = LocalCa::load_or_create(dir.path()).unwrap();
        assert_eq!(first.der(), again.der());
        // A leaf made after a restart chains to the kept certificate.
        let host = "abc.alt";
        verify(&first, &forged_leaf(&again, host), host).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.path().join(FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "readable by others: {mode:o}");
        }

        // One that can't be read is replaced.
        fs::write(dir.path().join(FILE), b"kithca1\n\0\0").unwrap();
        let replaced = LocalCa::load_or_create(dir.path()).unwrap();
        assert_ne!(replaced.der(), first.der());
        assert_eq!(
            LocalCa::load_or_create(dir.path()).unwrap().der(),
            replaced.der()
        );
    }
}
