//! Helpers shared by the tests.

// Each test file uses a different subset.
#![allow(dead_code)]

use std::time::Duration;

/// How long a phone's dial may take in these tests: loopback or a local
/// relay, so anything slower is a failure.
pub const DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a whole test may take. Generous: tests run in parallel, in
/// release builds on a busy machine (`nix flake check`).
pub const TEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Runs a test on a multi-threaded runtime of its own, with an overall
/// timeout so a hang fails with a message instead of stalling the run, and
/// logs on (`RUST_LOG`; shown for failing tests). Shutting the runtime
/// down is bounded too: dropping it would wait for every blocking task.
pub fn run(test: impl Future<Output = ()>) {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init()
        .ok();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        tokio::time::timeout(TEST_TIMEOUT, test)
            .await
            .unwrap_or_else(|_| panic!("test timed out after {TEST_TIMEOUT:?}"))
    });
    runtime.shutdown_timeout(Duration::from_secs(5));
}
