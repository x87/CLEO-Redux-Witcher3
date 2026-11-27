//! The Witcher 3 host integration: symbol resolution, engine detours and the
//! CLEO runtime lifecycle.
use std::ffi::CStr;
use std::os::raw::c_char;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::Instant;

use crate::interfaces::*;
use crate::sdk;
use crate::vm;

/// Offset of the pause flag inside `CR4Game`.
const GAME_PAUSED: usize = 0x160;
/// Offset of the engine's simulation counter inside `CR4Game`.
const GAME_SIMULATION: usize = 0x148;

static LOAD_CALLS: AtomicU32 = AtomicU32::new(0);
static LAST_LOAD: AtomicU32 = AtomicU32::new(0);
static SESSION_OBJECT: AtomicUsize = AtomicUsize::new(0);
static PLAYER_OBJECT: AtomicUsize = AtomicUsize::new(0);
/// Set once `RuntimeInit` has been called at least once.
static HAS_BEEN_INITIALIZED: AtomicU32 = AtomicU32::new(0);
/// Accumulated runtime clock (the `current_time` handed to `RuntimeNextTick`).
static START_TIME: AtomicU32 = AtomicU32::new(0);
/// Wall clock of the previous tick (game thread only).
static mut LAST_TICK: Option<Instant> = None;
/// Last observed pause state (used to log transitions once).
static PAUSED: AtomicU32 = AtomicU32::new(0);
/// Last observed simulation counter (`GAME_SIMULATION`).
static SIMULATION: AtomicU32 = AtomicU32::new(0);
/// Set once the simulation counter has been sampled
static SIMULATION_SEEN: AtomicU32 = AtomicU32::new(0);

/// Resolves every symbol and installs the two detours.
///
/// On failure the plugin stays inactive (the game is left untouched).
pub unsafe fn setup() -> bool {
    let mut ok = true;

    macro_rules! w3_symbol {
        ($name:expr, $slot:expr) => {{
            let addr = sdk::get_symbol_address($name);
            if addr == 0 {
                error!("{} not found in the locator", $name);
                ok = false;
            } else {
                info!("{} at 0x{:x}", $name, addr);
                $slot = std::mem::transmute(addr);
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
        addr if addr != 0 => vm::SCRIPT_SYSTEM.store(addr, Ordering::Relaxed),
        _ => {
            error!("W3::ScriptSystem not found in the locator");
            ok = false;
        }
    }
    match sdk::get_symbol_address("W3::CurrentArgument") {
        addr if addr != 0 => vm::CURRENT_ARGUMENT.store(addr, Ordering::Relaxed),
        _ => {
            warn!("W3::CurrentArgument not found in the locator, vector and handle arguments stay off");
        }
    }

    if !ok {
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
        "W3::LoadScripts",
        load_scripts as *const () as usize,
        W3_LOAD_SCRIPTS
    );
    w3_detour!(
        "W3::ProcessGame",
        process_game as *const () as usize,
        W3_PROCESS_GAME
    );

    if ok {
        // register showTextBox binding
        sdk::on_show_text_box(show_text_box);
    }

    ok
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
/// runtime was started. This is the only reliable "session changed" signal.
unsafe fn session_changed() -> bool {
    vm::session() != SESSION_OBJECT.load(Ordering::Relaxed)
        || vm::player_object() != PLAYER_OBJECT.load(Ordering::Relaxed)
}

/// Detour of `W3::LoadScripts` (diagnostics only).
pub unsafe extern "C" fn load_scripts(a1: usize, a2: usize) -> u8 {
    let result = W3_LOAD_SCRIPTS(a1, a2);

    let calls = LOAD_CALLS.fetch_add(1, Ordering::Relaxed);
    let now = now_ms();
    let last = LAST_LOAD.load(Ordering::Relaxed);
    if calls < 4 {
        info!(
            "the game loaded its scripts (#{}, {} ms since the last load)",
            calls,
            now.wrapping_sub(last)
        );
    }
    LAST_LOAD.store(now, Ordering::Relaxed);

    result
}

/// Detour of `W3::ProcessGame`. Runs once per frame on the game thread and
/// drives the CLEO runtime through the SDK.
pub unsafe extern "C" fn process_game(object: usize, delta: f32) {
    W3_PROCESS_GAME(object, delta);
    process_frame(delta);
}

/// Milliseconds since the Unix epoch (used only to throttle script reloads).
fn now_ms() -> u32 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u32)
        .unwrap_or(0)
}

/// Drives the runtime while a game session is being simulated.
///
/// The engine's per-frame actor update also runs in the frontend and in the
/// pause menu, so the tick is gated on the game's own pause flag. The runtime
/// itself only starts once the engine's simulation counter moves -- the pause
/// flag alone is clear during the boot logos and the loading screens too.
unsafe fn process_frame(delta: f32) {
    // The engine replaces and frees the script session objects on a save load,
    // a cutscene, an area transition or a new game. Detect it before the tick so
    // a script cannot use a stale object.
    if HAS_BEEN_INITIALIZED.load(Ordering::Relaxed) != 0 && session_changed() {
        info!(
            "the game session changed (game={:#x} player={:#x}), the runtime is restarting",
            vm::session(),
            vm::player_object()
        );
        sdk::runtime_init();
        START_TIME.store(0, Ordering::Relaxed);
        LAST_TICK = Some(Instant::now());
        remember_session();
        return;
    }

    let paused = is_paused();

    let was_paused = PAUSED.swap(paused as u32, Ordering::Relaxed) != 0;
    if paused != was_paused {
        if paused {
            info!("the game is paused, the runtime is suspended");
        } else {
            info!("the game is running, the runtime is resumed");
        }
    }

    if HAS_BEEN_INITIALIZED.load(Ordering::Relaxed) == 0 {
        if paused || !is_simulating() {
            return;
        }
        info!(
            "a game session is live, the runtime is starting (game={:#x} player={:#x} counter={})",
            vm::session(),
            vm::player_object(),
            simulation_counter()
        );
        sdk::runtime_init();
        HAS_BEEN_INITIALIZED.store(1, Ordering::Relaxed);
        START_TIME.store(0, Ordering::Relaxed);
        LAST_TICK = Some(Instant::now());
        remember_session();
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
    START_TIME.store(current_time.wrapping_add(time_step as u32), Ordering::Relaxed);
}
