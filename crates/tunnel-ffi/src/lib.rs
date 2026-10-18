//! Android bindings, generated with uniffi (proc-macro mode).
//!
//! Phase 0 only proves the toolchain: build with cargo-ndk, generate Kotlin,
//! load the library in the app. The proxy API (`start`, `stop`, host
//! mappings) lands here in Phase 3.

uniffi::setup_scaffolding!();

/// Version of the native library, shown by the app to prove it loaded.
#[uniffi::export]
pub fn version() -> String {
    format!("tunnel-ffi {}", env!("CARGO_PKG_VERSION"))
}
