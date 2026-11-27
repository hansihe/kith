//! Per-server phone identities.

use iroh::{EndpointId, SecretKey};

/// blake3 key-derivation contexts. Changing one changes every phone
/// identity it derives, which unpairs those phones.
const CONTEXT: &str = "kith client key v0";
const BACKEND_CONTEXT: &str = "kith backend key v0";

/// The phone's secret key for talking to `server`.
///
/// The phone has one master secret and a separate identity per server, so
/// servers can't tell they are talking to the same phone. Deterministic, so
/// the phone stores only the master secret and re-derives each key when it
/// creates the endpoint for that server.
pub fn derive_client_key(master: &[u8; 32], server: EndpointId) -> SecretKey {
    let mut material = [0; 64];
    material[..32].copy_from_slice(master);
    material[32..].copy_from_slice(server.as_bytes());
    SecretKey::from_bytes(&blake3::derive_key(CONTEXT, &material))
}

/// The phone's secret key for talking to `backend` on behalf of `app`: a
/// server the app's pages reach at `<backend>.<app>.alt`.
///
/// Separate from [`derive_client_key`] and per app, so a backend can't link
/// the phone's identities across the apps that use it, or to the phone's
/// identity for the backend's own app. When `app == backend` this is
/// [`derive_client_key`] (the app's own server).
pub fn derive_backend_key(master: &[u8; 32], app: EndpointId, backend: EndpointId) -> SecretKey {
    if app == backend {
        return derive_client_key(master, backend);
    }
    let mut material = [0; 96];
    material[..32].copy_from_slice(master);
    material[32..64].copy_from_slice(app.as_bytes());
    material[64..].copy_from_slice(backend.as_bytes());
    SecretKey::from_bytes(&blake3::derive_key(BACKEND_CONTEXT, &material))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_and_separate_per_server() {
        let master = [7; 32];
        let a = SecretKey::generate().public();
        let b = SecretKey::generate().public();
        let key_a = derive_client_key(&master, a);
        assert_eq!(key_a.public(), derive_client_key(&master, a).public());
        assert_ne!(key_a.public(), derive_client_key(&master, b).public());
        assert_ne!(key_a.public(), derive_client_key(&[8; 32], a).public());
        // Not the master secret itself.
        assert_ne!(key_a.to_bytes(), master);
    }

    #[test]
    fn backend_keys_are_separate_per_app() {
        let master = [7; 32];
        let app = SecretKey::generate().public();
        let other_app = SecretKey::generate().public();
        let backend = SecretKey::generate().public();
        let key = derive_backend_key(&master, app, backend);
        assert_eq!(
            key.public(),
            derive_backend_key(&master, app, backend).public()
        );
        assert_ne!(
            key.public(),
            derive_backend_key(&master, other_app, backend).public()
        );
        assert_ne!(key.public(), derive_client_key(&master, backend).public());
        assert_ne!(key.public(), derive_client_key(&master, app).public());
        // Order matters: (app, backend) isn't (backend, app).
        assert_ne!(
            key.public(),
            derive_backend_key(&master, backend, app).public()
        );
        // An app's own server keeps today's key.
        assert_eq!(
            derive_backend_key(&master, backend, backend).public(),
            derive_client_key(&master, backend).public()
        );
    }

    /// Pins the derivations: a change here unpairs every phone.
    #[test]
    fn derivations_are_stable() {
        let master = [7; 32];
        let a = SecretKey::from_bytes(&[1; 32]).public();
        let b = SecretKey::from_bytes(&[2; 32]).public();
        let hex = |key: SecretKey| data_encoding::HEXLOWER.encode(&key.to_bytes());
        assert_eq!(
            hex(derive_client_key(&master, a)),
            "bd6ff6ac6c8ea6e0817a2e16a5992ef025d5d9adcefb66c63c081c7e76c18ff0"
        );
        assert_eq!(
            hex(derive_backend_key(&master, a, b)),
            "c689dac673473686dfda7b4bfcbbd1f2847363a0cc00def09dcee4ab1cb6b7f0"
        );
    }
}
