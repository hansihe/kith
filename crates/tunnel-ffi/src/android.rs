//! The one JNI entry point, outside uniffi (which talks to Kotlin through
//! JNA and can't pass a `Context`).
//!
//! Android has no `/etc/resolv.conf`. iroh's resolver reads the active
//! network's DNS servers from `ConnectivityManager` over JNI, which needs
//! the JVM and a context published through `ndk_context`. Without them it
//! falls back to public resolvers (Cloudflare, Google, Quad9), which some
//! networks block. The app calls this once, before creating a `Tunnel`:
//!
//! ```kotlin
//! object KithNative {
//!     init { System.loadLibrary("tunnel_ffi") }
//!     external fun installContext(context: Context)
//! }
//! ```

use std::ffi::c_void;
use std::ptr;
use std::sync::Once;

use jni_sys::{JNI_OK, JNIEnv, JavaVM, jobject};
use tracing::warn;

static INSTALLED: Once = Once::new();

/// `KithNative.installContext(context)`. Keeps a global reference to the
/// application context for the life of the process.
///
/// # Safety
///
/// Called by the JVM with a valid `env` for the current thread.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_dev_irohdirect_browser_KithNative_installContext(
    env: *mut JNIEnv,
    _this: jobject,
    context: jobject,
) {
    INSTALLED.call_once(|| {
        // SAFETY: `env` is valid for this call (JNI contract). The global
        // reference is never deleted, and the JavaVM lives as long as the
        // process, as `install_android_jni_context` requires.
        unsafe {
            let functions = &(**env).v1_1;
            let mut vm: *mut JavaVM = ptr::null_mut();
            if (functions.GetJavaVM)(env, &mut vm) != JNI_OK || vm.is_null() {
                warn!("GetJavaVM failed; DNS falls back to public resolvers");
                return;
            }
            let context = (functions.NewGlobalRef)(env, context);
            if context.is_null() {
                warn!("NewGlobalRef failed; DNS falls back to public resolvers");
                return;
            }
            tunnel_core::iroh::dns::install_android_jni_context(
                vm.cast::<c_void>(),
                context.cast::<c_void>(),
            );
        }
    });
}
