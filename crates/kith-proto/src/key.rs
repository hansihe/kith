//! Per-server phone identities.

use iroh::{EndpointId, SecretKey};

/// blake3 key-derivation context. Changing it changes every phone identity,
/// which unpairs every phone from every server.
const CONTEXT: &str = "kith client key v0";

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
}
