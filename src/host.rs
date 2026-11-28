//! The Witcher 3 host integration: symbol resolution, engine detours and the
//! CLEO runtime lifecycle.
use std::ffi::CStr;
use std::os::raw::c_char;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::Instant;

use crate::interfaces::*;
use crate::sdk;
use crate::vm;

/// Host name registered in `manifest.json` and in the `.gps` table. CLEO routes
/// commands to the JIT backend by this name.
pub const HOST_NAME: &str = "witcher3";
/// The game build this release is built for. Must match the `host.version` gate
/// in `data/witcher3_5.0.17.31492.gps`.
pub const GAME_VERSION: &str = "5.0.17.31492";
/// Size of `witcher3.exe` for [`GAME_VERSION`], from the same `.gps` host gate.
pub const GAME_SIZE: u64 = 91_227_088;

/// Offset of the pause flag inside `CR4Game`.
const GAME_PAUSED: usize = 0x160;
/// Offset of the engine's simulation counter inside `CR4Game`.
const GAME_SIMULATION: usize = 0x148;

/// The runtime lifecycle, as one state machine.
///
/// * `BOOT` — no runtime yet; wait until the engine actually simulates a session.
/// * `WAITING` — a runtime was live, the session was torn down (menu/exit to menu); the runtime is frozen until the next session appears.
/// * `RUNNING` — the runtime is initialized and is ticked every frame.
/// * `INERT` — `RuntimeInit` was rejected; never retry, never tick.
const BOOT: u32 = 0;
const WAITING: u32 = 1;
const RUNNING: u32 = 2;
const INERT: u32 = 3;

static STATE: AtomicU32 = AtomicU32::new(BOOT);
static SESSION_OBJECT: AtomicUsize = AtomicUsize::new(0);
static PLAYER_OBJECT: AtomicUsize = AtomicUsize::new(0);
/// Accumulated runtime clock (the `current_time` handed to `RuntimeNextTick`).
static START_TIME: AtomicU32 = AtomicU32::new(0);
/// Wall clock of the previous tick (game thread only).
static mut LAST_TICK: Option<Instant> = None;
/// Last observed pause state (used to log transitions once).
static PAUSED: AtomicU32 = AtomicU32::new(0);
/// Last observed simulation counter (`GAME_SIMULATION`).
static SIMULATION: AtomicU32 = AtomicU32::new(0);
/// Whether [`SIMULATION`] has been sampled in the current boot attempt.
static SIMULATION_SEEN: AtomicU32 = AtomicU32::new(0);
/// Set by [`start_runtime`] while it is inside `RuntimeInit`. CLEO fires
/// [`on_runtime_init`] synchronously from that call, so the flag tells "our init
/// succeeded" (cleared by the callback) from "CLEO refused it" (still set).
static INIT_REQUESTED: AtomicU32 = AtomicU32::new(0);

/// Resolves every symbol and installs the two detours.
///
/// On failure the plugin stays inactive (the game is left untouched).
pub unsafe fn setup() -> bool {
    log_environment();

    let mut ok = true;
    let mut required_ok = 0usize;
    let mut optional_ok = 0usize;
    let mut detours_ok = 0usize;
    /// The symbols `setup` cannot work without: the nine VM entry points plus
    /// `W3::ScriptSystem`.
    const REQUIRED_SYMBOLS: usize = 10;
    /// `W3::CurrentArgument` is optional: without it vector and handle arguments
    /// fail, but plain scalars still work.
    const OPTIONAL_SYMBOLS: usize = 1;
    /// The engine function that is detoured (resolved after the VM symbols).
    const DETOURS: usize = 1;

    macro_rules! w3_symbol {
        ($name:expr, $slot:expr) => {{
            let addr = sdk::get_symbol_address($name);
            if addr == 0 {
                error!("{} not found in the locator", $name);
                ok = false;
            } else {
                info!("{} at 0x{:x}", $name, addr);
                $slot = std::mem::transmute(addr);
                required_ok += 1;
            }
        }};
    }

    w3_symbol!("W3::GetNameTable", W3_GET_NAME_TABLE);
    w3_symbol!("W3::GlobalSymbols", W3_GLOBAL_SYMBOLS);
    w3_symbol!("W3::NameIndexFromHash", W3_NAME_INDEX_FROM_HASH);
    w3_symbol!("W3::InternName", W3_INTERN_NAME);
    w3_symbol!("W3::FindMemberByName", W3_FIND_MEMBER_BY_NAME);
    w3_symbol!("W3::CallFunction", W3_CALL_FUNCTION);
    w3_symbol!("W3::ExecuteFunction", W3_EXECUTE_FUNCTION);
    w3_symbol!("W3::StringAssign", W3_STRING_ASSIGN);
    w3_symbol!("W3::StringFree", W3_STRING_FREE);

    match sdk::get_symbol_address("W3::ScriptSystem") {
        addr if addr != 0 => {
            vm::SCRIPT_SYSTEM.store(addr, Ordering::Relaxed);
            required_ok += 1;
        }
        _ => {
            error!("W3::ScriptSystem not found in the locator");
            ok = false;
        }
    }
    match sdk::get_symbol_address("W3::CurrentArgument") {
        addr if addr != 0 => {
            vm::CURRENT_ARGUMENT.store(addr, Ordering::Relaxed);
            optional_ok += 1;
        }
        _ => {
            warn!("W3::CurrentArgument not found in the locator, vector and handle arguments stay off");
        }
    }

    if !ok {
        error!(
            "symbols: {required_ok}/{REQUIRED_SYMBOLS} required, {optional_ok}/{OPTIONAL_SYMBOLS} optional (build {GAME_VERSION}); the plugin is inactive"
        );
        return false;
    }

    macro_rules! w3_detour {
        ($name:expr, $cb:expr, $slot:expr) => {{
            let addr = sdk::get_symbol_address($name);
            if addr == 0 {
                error!("{} not found in the locator", $name);
                ok = false;
            } else {
                info!("Hooking {} at 0x{:x}", $name, addr);
                match minhook::MinHook::create_hook(addr as _, $cb as _) {
                    Ok(hook) => {
                        let _ = minhook::MinHook::enable_hook(addr as _);
                        $slot = std::mem::transmute(hook);
                        detours_ok += 1;
                    }
                    Err(e) => {
                        error!("Failed to hook {} at 0x{:x}: {:?}", $name, addr, e);
                        ok = false;
                    }
                }
            }
        }};
    }

    w3_detour!(
        "W3::ProcessGame",
        process_game as *const () as usize,
        W3_PROCESS_GAME
    );

    info!(
        "symbols: {required_ok}/{REQUIRED_SYMBOLS} required, {optional_ok}/{OPTIONAL_SYMBOLS} optional, {detours_ok}/{DETOURS} detour targets (build {GAME_VERSION})"
    );

    if ok {
        // register showTextBox binding
        sdk::on_show_text_box(show_text_box);
        // the single place the runtime state is reset
        sdk::on_runtime_init(on_runtime_init);
    }

    ok
}

fn log_environment() {
    let host_dir = sdk::get_directory_path(sdk::Directory::HOST);
    let config = sdk::get_directory_path(sdk::Directory::CONFIG);
    let asi = sdk::get_directory_path(sdk::Directory::ASI);

    info!("game folder: {}", host_dir.display());
    info!(
        "CLEO config: {} (ASI loaded from {})",
        config.display(),
        asi.display()
    );

    let exe = host_dir.join("witcher3.exe");
    match std::fs::metadata(&exe) {
        Ok(meta) if meta.len() == GAME_SIZE => {
            info!("host build: {} ({} bytes)", GAME_VERSION, GAME_SIZE);
        }
        Ok(meta) => {
            warn!(
                "host build: witcher3.exe is {} bytes, this release targets {} ({} bytes); \
                 the .gps host gate decides whether the symbols are usable",
                meta.len(),
                GAME_VERSION,
                GAME_SIZE
            );
        }
        Err(e) => warn!("cannot read {}: {}", exe.display(), e),
    }
}

extern "C" fn show_text_box(text: *const c_char) {
    if text.is_null() {
        return;
    }

    let text = unsafe { CStr::from_ptr(text) }.to_bytes();
    if !unsafe { vm::show_notification(text) } {
        warn!(
            "showTextBox: nothing to show \"{}\" on (no game session?)",
            String::from_utf8_lossy(text)
        );
    }
}

/// Whether the game is paused, or no session is loaded at all.
pub unsafe fn is_paused() -> bool {
    let game = vm::session();
    if game == 0 || !vm::is_readable(game, GAME_PAUSED + 4) {
        return true;
    }
    (game as *const u8)
        .add(GAME_PAUSED)
        .cast::<u32>()
        .read_unaligned()
        != 0
}

/// The engine's simulation counter (`CR4Game + 0x148`), or `0` while no session
/// is loaded.
unsafe fn simulation_counter() -> u32 {
    let game = vm::session();
    if game == 0 || !vm::is_readable(game, GAME_SIMULATION + 4) {
        return 0;
    }
    ((game as *const u8).add(GAME_SIMULATION) as *const u32).read_unaligned()
}

/// Whether the engine has actually begun simulating the world.
unsafe fn is_simulating() -> bool {
    let now = simulation_counter();
    if SIMULATION_SEEN.swap(1, Ordering::Relaxed) == 0 {
        SIMULATION.store(now, Ordering::Relaxed);
        return false;
    }
    let advanced = now != 0 && now != SIMULATION.load(Ordering::Relaxed);
    SIMULATION.store(now, Ordering::Relaxed);
    advanced
}

unsafe fn remember_session() {
    SESSION_OBJECT.store(vm::session(), Ordering::Relaxed);
    PLAYER_OBJECT.store(vm::player_object(), Ordering::Relaxed);
}

/// Whether the engine replaced or cleared the script session objects since the
/// runtime was started.
unsafe fn session_changed() -> bool {
    vm::session() != SESSION_OBJECT.load(Ordering::Relaxed)
        || vm::player_object() != PLAYER_OBJECT.load(Ordering::Relaxed)
}

/// Detour of `W3::ProcessGame`. Runs once per actor per rendered frame on the
/// game thread and drives the CLEO runtime through the SDK.
pub unsafe extern "C" fn process_game(object: usize, delta: f32) {
    W3_PROCESS_GAME(object, delta);
    process_frame(delta);
}

/// CLEO's runtime-init notification. Fired by `RuntimeInit` below (and by any
/// other `RuntimeInit` a mod or plugin performs), so this is the one place the
/// session-dependent state is reset.
extern "C" fn on_runtime_init() {
    let requested = INIT_REQUESTED.swap(0, Ordering::Relaxed) != 0;

    unsafe {
        let was_running = STATE.load(Ordering::Relaxed) == RUNNING;

        if !requested && !was_running {
            // Not our runtime: do not touch clocks or re-baseline the session
            // here. `start_runtime` will find out on its own either way -- its
            // `RuntimeInit` succeeds (callback again, this time `requested`), or
            // CLEO refuses it (self-host active) and the host goes `INERT`
            // instead of competing with the other driver.
            info!(
                "an external RuntimeInit initialized the runtime (game={:#x}); this plugin is not driving it",
                vm::session()
            );
            return;
        }

        START_TIME.store(0, Ordering::Relaxed);
        LAST_TICK = Some(Instant::now());
        SIMULATION.store(simulation_counter(), Ordering::Relaxed);
        SIMULATION_SEEN.store(1, Ordering::Relaxed);
        remember_session();
        // seed the latch so the next frame does not log a phantom transition
        PAUSED.store(is_paused() as u32, Ordering::Relaxed);
        STATE.store(RUNNING, Ordering::Relaxed);

        info!(
            "runtime initialized (game={:#x} player={:#x})",
            vm::session(),
            vm::player_object()
        );
    }
}

/// Starts or restarts the runtime. The reset itself happens in
/// [`on_runtime_init`]; this function only reports, calls `RuntimeInit` and
/// announces the session to scripts.
unsafe fn start_runtime(reason: &str) {
    info!(
        "the runtime is starting ({}, game={:#x} player={:#x})",
        reason,
        vm::session(),
        vm::player_object()
    );

    INIT_REQUESTED.store(1, Ordering::Relaxed);
    sdk::runtime_init();

    // The callback clears the flag. If it is still set, CLEO refused the init and
    // the runtime is not running; retrying every frame would only repeat the same
    // error.
    if INIT_REQUESTED.swap(0, Ordering::Relaxed) != 0 {
        STATE.store(INERT, Ordering::Relaxed);
        error!(
            "the runtime did not initialize (see the CLEO error above); the host is now inactive"
        );
    }
}

/// Drives the runtime while a game session is being simulated.
///
/// The engine's per-frame actor update also runs in the frontend and in the
/// pause menu, so the tick is gated on the game's own pause flag. The runtime
/// itself only starts once the engine's simulation counter moves -- the pause
/// flag alone is clear during the boot logos and the loading screens too.
unsafe fn process_frame(delta: f32) {
    let mut state = STATE.load(Ordering::Relaxed);
    if state == INERT {
        return;
    }

    if state != BOOT && session_changed() {
        if vm::session() == 0 {
            // Back to the menu: freeze the runtime, forget the dead session.
            STATE.store(WAITING, Ordering::Relaxed);
            remember_session();
            info!("the game session ended (game={:#x}); the runtime is suspended", vm::session());
            return;
        }

        info!(
            "the game session changed (game={:#x} player={:#x}), the runtime is restarting",
            vm::session(),
            vm::player_object()
        );
        start_runtime("session changed");
        return;
    }

    state = STATE.load(Ordering::Relaxed);

    let paused = is_paused();
    let was_paused = PAUSED.swap(paused as u32, Ordering::Relaxed) != 0;
    if state == RUNNING && paused != was_paused {
        if paused {
            info!("the game is paused, the runtime is suspended");
        } else {
            info!("the game is running, the runtime is resumed");
        }
    }

    if state == BOOT {
        if paused || !is_simulating() {
            return;
        }
        info!(
            "a game session is live, the runtime is starting (game={:#x} player={:#x} counter={})",
            vm::session(),
            vm::player_object(),
            simulation_counter()
        );
        start_runtime("first session");
        return;
    }

    if state != RUNNING {
        return;
    }

    // The detour runs once per actor per rendered frame, so the wall clock is
    // used only to detect a new frame -- the runtime must be ticked exactly once
    // per frame. It is not a time source: the time step is purely the engine's.
    let now = Instant::now();
    let is_new_frame = match LAST_TICK {
        Some(last) => now.duration_since(last).as_millis() > 0,
        None => true,
    };
    if !is_new_frame {
        return;
    }
    // Keep the gate fresh while paused so resuming is not one huge frame.
    LAST_TICK = Some(now);
    if paused {
        return;
    }

    let time_step = ((delta as f64) * 1000.0).round() as i32;
    if time_step <= 0 {
        return;
    }

    let current_time = START_TIME.load(Ordering::Relaxed);
    sdk::runtime_next_tick(current_time, time_step);
    START_TIME.store(
        current_time.wrapping_add(time_step as u32),
        Ordering::Relaxed,
    );
}
