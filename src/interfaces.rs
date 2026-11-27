//! Typed engine function pointers for The Witcher 3.
//!
//! Every pointer is resolved by name in [`crate::host::setup`] through
//! `GetSymbolAddress` (backed by the locator named in `manifest.json`) and is a
//! null function until then, so a missing symbol fails softly instead of
//! calling a wild address.

use null_fn::null_fn;

/// Loads the game's mod/DLC scripts. It is
/// called when the game sets up the script layer for a session.
#[null_fn]
pub static mut W3_LOAD_SCRIPTS: extern "C" fn(usize, usize) -> u8 = std::ptr::null();

/// The per-frame script update of a game actor
///
/// The second argument is the frame delta as an `f32` (in `xmm0`). Typing it as
/// `f64` reads 64 bits where the engine wrote 32, so the value comes out as a
/// subnormal double (~5e-172) instead of a frame time.
#[null_fn]
pub static mut W3_PROCESS_GAME: extern "C" fn(usize, f32) = std::ptr::null();

/// Returns the global `CName` string-intern table.
#[null_fn]
pub static mut W3_GET_NAME_TABLE: extern "C" fn() -> usize = std::ptr::null();

/// Returns the engine's **global script declaration table** (free functions).
///
/// | offset | meaning |
/// | --- | --- |
/// | `+0x40` | `u32` bucket count |
/// | `+0x44` | `u32` entry count |
/// | `+0x60` | `usize` bucket array |
///
/// A node is `{ u32 id; u32 _; usize declaration; u32 id; u32 _; usize next; }`:
/// the id at `+0x10`, the declaration at `+0x08` and the next node at `+0x18`.
#[null_fn]
pub static mut W3_GLOBAL_SYMBOLS: extern "C" fn() -> usize = std::ptr::null();

/// Looks an interned name up by its `CName` hash without creating it:
/// `CNamesPool::GetIndexFromHash(pool, hash) -> id` (`0` when the name is unknown).
#[null_fn]
pub static mut W3_NAME_INDEX_FROM_HASH: extern "C" fn(pool: usize, hash: u32) -> u32 =
    std::ptr::null();

/// Interns a NUL-terminated name, returning its id (creating one if unseen):
/// `CNamesPool::AddDynamicPoolName(pool, name) -> id`.
#[null_fn]
pub static mut W3_INTERN_NAME: extern "C" fn(pool: usize, name: *const u8) -> u32 =
    std::ptr::null();

/// Resolves a member (script function or property) of `object` by interned name
/// id: `FindMemberByName(&object, &id, &member, flags) -> found`.
#[null_fn]
pub static mut W3_FIND_MEMBER_BY_NAME: extern "C" fn(
    object: *mut usize,
    id: *mut u32,
    member: *mut usize,
    flags: usize,
) -> u8 = std::ptr::null();

/// Runs a resolved **script** function: `ExecuteFunction(member, object, args,
/// result) -> ok`. Pass `0` for `args` when the function takes none.
#[null_fn]
pub static mut W3_EXECUTE_FUNCTION: extern "C" fn(
    member: usize,
    object: usize,
    args: usize,
    result: usize,
) -> u8 = std::ptr::null();

/// Dispatches a resolved member of any kind (script or native):
/// `CallFunction(member, object, context, result) -> ok`.
#[null_fn]
pub static mut W3_CALL_FUNCTION: extern "C" fn(
    member: usize,
    object: usize,
    context: usize,
    result: usize,
) -> u8 = std::ptr::null();

/// Builds a REDengine **string value** (`{ ptr, capacity }`, 12 bytes, the
/// capacity including the terminating NUL) at `value` from a NUL-terminated C
/// string, allocating the buffer from the engine pool.
///
/// `value` must be zero-initialised: the function overwrites it in place and
/// does not release whatever it pointed at. This is the engine's own conversion
/// (`String::operator=(const char*)`), the same one opcode `0x07` performs for a
/// native's string local.
#[null_fn]
pub static mut W3_STRING_ASSIGN: extern "C" fn(value: *mut u8, text: *const u8) -> usize =
    std::ptr::null();

/// Releases an engine-pool buffer, as produced by [`W3_STRING_ASSIGN`].
///
/// This is the engine's small-block `Free(void*)` (`0xBCC4D0` on 5.0.17): it
/// reads the owning pool from the block's page header, so it pairs with whatever
/// allocator `String::operator=` used. Proven by the engine's own
/// `String::operator=(String&&)` (`0xB86930`), which releases the replaced
/// buffer through this same function.
#[null_fn]
pub static mut W3_STRING_FREE: extern "C" fn(pointer: usize) = std::ptr::null();
