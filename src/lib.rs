//! CLEO Redux external host plugin for The Witcher 3: Wild Hunt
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

/// The SDK crate declares the import library link (`cleo_redux64.lib`, found through `-L sdk`).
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
    log_line(format!(
        "Witcher 3 plugin {} for game build {}",
        env!("CARGO_PKG_VERSION"),
        host::GAME_VERSION
    ));

    unsafe {
        if !host::setup() {
            error!("The Witcher 3 host setup failed; the plugin is inactive");
            return;
        }
    }

    if !jit::register_backend() {
        error!("The plugin is loaded but inert: Witcher 3 commands are not available");
        return;
    }

    log_line(format!(
        "ready: SDK v{} / JIT ABI v{}, host \"{}\" (int/float/bool/string/vector/handle args; scalar/string/handle/vector results)",
        sdk::get_sdk_version(),
        jit::BACKEND_ABI,
        host::HOST_NAME
    ));
}
