//! CLEO Redux external host plugin for **The Witcher 3** (next-gen, x64).
//!
//! * [`interfaces`] — typed engine function pointers, resolved by name.
//! * [`host`] — the host integration: symbol resolution, the engine detours, the game lifecycle
//! * [`vm`] — the REDengine script VM bridge (interned names, member resolution, calls, argument marshalling).
//! * [`jit`] — the command backend registered with `RegisterJitBackend`.
macro_rules! info {
    ($($arg:tt)*) => { $crate::log_line(format!($($arg)*)) };
}
macro_rules! warn {
    ($($arg:tt)*) => { $crate::log_line(format!("[warn] {}", format!($($arg)*))) };
}
macro_rules! error {
    ($($arg:tt)*) => { $crate::log_line(format!("[error] {}", format!($($arg)*))) };
}

use ctor::*;

/// The SDK crate, re-exported under the name the rest of the plugin uses.
/// It declares the import library link (`cleo_redux64.lib`, found through `-L sdk`).
pub(crate) use cleo_redux_sdk as sdk;

mod host;
mod interfaces;
mod jit;
mod vm;

/// Writes one line to `cleo_redux.log` through the SDK
pub(crate) fn log_line(text: String) {
    sdk::log(text);
}

#[ctor]
fn init() {
    log_line(format!("Witcher 3 plugin {}", env!("CARGO_PKG_VERSION")));

    unsafe {
        if !host::setup() {
            error!("The Witcher 3 host setup failed; the plugin is inactive");
            return;
        }
    }

    jit::register_backend();
}
