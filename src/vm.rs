//! The REDengine script VM bridge: interned names, member resolution, calls and argument marshalling.
//! 
use crate::interfaces::*;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

/// First entry of the engine's table of built-in script globals.
const GLOBAL_SLOTS: usize = 0x20;
/// Index of `theGame` in the built-in globals table.
const GLOBAL_GAME: usize = 0;
/// Index of `thePlayer` in the built-in globals table.
const GLOBAL_PLAYER: usize = 1;
/// Address of the engine's script-system global (`W3::ScriptSystem`).
pub static SCRIPT_SYSTEM: AtomicUsize = AtomicUsize::new(0);
/// Address of the interpreter's "current argument address" global.
pub static CURRENT_ARGUMENT: AtomicUsize = AtomicUsize::new(0);
/// The VM instruction that pushes a 4-byte integer literal. Operand: `u32`.
pub const W3_OP_INT: u8 = 4;
/// The VM instruction that pushes a 4-byte float literal. Operand: `f32`.
pub const W3_OP_FLOAT: u8 = 6;
/// The VM instruction that pushes a string literal. Operand: `u32` byte length
/// followed by that many raw bytes (no terminator).
pub const W3_OP_STRING: u8 = 7;
/// The VM instructions that push the 1-byte booleans `false` / `true`.
pub const W3_OP_FALSE: u8 = 0x0B;
pub const W3_OP_TRUE: u8 = 0x0A;
/// The VM instruction that pushes a value out of the caller-built argument
/// frame: `[0x10][u64 descriptor]`.
pub const W3_OP_FRAME_VALUE: u8 = 0x10;
/// Size of the caller-built argument frame [`W3_OP_FRAME_VALUE`] reads from.
const FRAME_SIZE: usize = 0x200;
/// Size of a REDengine string value: `{ char* ptr; u32 capacity; }`.
pub const STRING_SIZE: usize = 12;

static W3_VALUE_VTABLE: [AtomicUsize; 16] = [const { AtomicUsize::new(0) }; 16];

static VALUE_COPIES: AtomicU32 = AtomicU32::new(0);

#[link(name = "kernel32")]
extern "system" {
    /// `kernel32!IsBadReadPtr` -- nonzero when the range cannot be read.
    fn IsBadReadPtr(lp: *const u8, ucb: usize) -> i32;
}

/// One argument of a native call, in declaration order.
pub enum W3NativeArg {
    Int(i32),
    Float(f32),
    Bool(bool),
    String(Vec<u8>),
    Handle(usize),
    Vector([f32; 4]),
}

/// The value type a [`W3_OP_FRAME_VALUE`] push copies through.
#[repr(C)]
struct W3ValueType {
    vtable: usize,
    size: usize,
    refcounted: usize,
}

/// The argument-frame descriptor a [`W3_OP_FRAME_VALUE`] push reads.
#[repr(C)]
#[derive(Default)]
struct W3ValueDescriptor {
    reserved0: u64,
    ty: usize,
    reserved1: u64,
    reserved2: u64,
    offset: u32,
    flags: u32,
}

/// The engine's script system object, or `0` before it exists.
pub unsafe fn script_system() -> usize {
    let global = SCRIPT_SYSTEM.load(Ordering::Relaxed);
    if global == 0 {
        return 0;
    }
    *(global as *const usize)
}

/// A **built-in script global** (theGame, thePlayer, …) out of the engine's own
/// table, or `0` while no session is loaded.
pub unsafe fn global_object(index: usize) -> usize {
    let system = script_system();
    if system == 0 || !is_readable(system, GLOBAL_SLOTS + 8 * index + 8) {
        return 0;
    }
    let handle = *((system + GLOBAL_SLOTS + 8 * index) as *const usize);
    if handle == 0 || !is_readable(handle, 16) {
        return 0;
    }
    let object = *((handle + 8) as *const usize);
    if object == 0 || !is_readable(object, 16) {
        return 0;
    }
    // A live handle and its object point at each other; freed memory that is
    // still mapped does not.
    if *((object + 8) as *const usize) != handle {
        return 0;
    }
    object
}

/// The game object (`theGame`), or `0` while no game session is loaded.
pub unsafe fn session() -> usize {
    global_object(GLOBAL_GAME)
}

/// The script `thePlayer` object, or `0` while no session is loaded. Always
/// resolve it fresh: it becomes dangling across a save load.
pub unsafe fn player_object() -> usize {
    global_object(GLOBAL_PLAYER)
}

/// Whether the script VM entry points were resolved.
fn vm_available() -> bool {
    unsafe {
        W3_FIND_MEMBER_BY_NAME as usize != 0
            && W3_EXECUTE_FUNCTION as usize != 0
            && W3_GET_NAME_TABLE as usize != 0
            && W3_NAME_INDEX_FROM_HASH as usize != 0
    }
}

/// Resolves a script-name string to its interned id (lookup first, intern as a fallback), or `0` when the VM is unavailable.
pub fn vm_name_id(name: &str) -> u32 {
    if !vm_available() || unsafe { W3_INTERN_NAME as usize == 0 } {
        return 0;
    }

    unsafe {
        let pool = W3_GET_NAME_TABLE();
        if pool == 0 {
            return 0;
        }
        let id = W3_NAME_INDEX_FROM_HASH(pool, cname_hash(name));
        if id != 0 {
            return id;
        }
        let mut bytes = Vec::with_capacity(name.len() + 1);
        bytes.extend_from_slice(name.as_bytes());
        bytes.push(0);
        W3_INTERN_NAME(pool, bytes.as_ptr())
    }
}

/// The engine's global script declaration table, or `0`.
pub unsafe fn global_symbols() -> usize {
    if W3_GLOBAL_SYMBOLS as usize == 0 {
        return 0;
    }
    W3_GLOBAL_SYMBOLS()
}

/// Looks a **global** script function up by name, returning its declaration.
pub unsafe fn vm_resolve_global(name: &str) -> Option<usize> {
    let table = global_symbols();
    let id = vm_name_id(name);
    if table == 0 || id == 0 {
        return None;
    }

    let bucket_count = ((table + 0x40) as *const u32).read_unaligned();
    let entry_count = ((table + 0x44) as *const u32).read_unaligned();
    let buckets = ((table + 0x60) as *const usize).read_unaligned();
    if bucket_count == 0 || entry_count == 0 || buckets == 0 {
        return None;
    }

    let mut node =
        ((buckets + 8 * (id as usize % bucket_count as usize)) as *const usize).read_unaligned();
    let mut hops = 0u32;
    while node != 0 && hops < entry_count {
        if ((node + 0x10) as *const u32).read_unaligned() == id {
            let declaration = ((node + 0x08) as *const usize).read_unaligned();
            return if declaration == 0 {
                None
            } else {
                Some(declaration)
            };
        }
        node = ((node + 0x18) as *const usize).read_unaligned();
        hops += 1;
    }
    None
}

/// Resolves a script function on `object` to its member handle, or `None`.
pub unsafe fn vm_resolve(object: usize, name: &str) -> Option<usize> {
    if object == 0 || !vm_available() {
        return None;
    }

    let mut id = vm_name_id(name);
    if id == 0 {
        return None;
    }

    let mut obj = object;
    let mut member: usize = 0;
    if W3_FIND_MEMBER_BY_NAME(&mut obj, &mut id, &mut member, 0) == 0 || member == 0 {
        None
    } else {
        Some(member)
    }
}

/// Runs a resolved **script** member on `object`, writing the raw return value into `result`.
pub unsafe fn vm_call(member: usize, object: usize, args: usize, result: &mut [u8]) -> bool {
    W3_EXECUTE_FUNCTION(member, object, args, result.as_mut_ptr() as usize) != 0
}

/// Whether a resolved member is a native (`import final`) function.
pub unsafe fn vm_is_native(member: usize) -> bool {
    member != 0 && (((member + 0x18) as *const u32).read_unaligned() & 1) != 0
}

/// Runs a resolved **native** member on `object` through the engine's own
/// dispatcher (`CallFunction`).
pub unsafe fn vm_call_native(
    member: usize,
    object: usize,
    args: &[W3NativeArg],
    result: &mut [u8],
) -> bool {
    let mut stream: Vec<u8> = Vec::with_capacity(args.len() * 12 + 16);
    let mut frame = vec![0u8; FRAME_SIZE];
    let mut descriptors: Vec<W3ValueDescriptor> = Vec::with_capacity(args.len());
    let mut types: Vec<W3ValueType> = Vec::with_capacity(args.len());
    let mut used = 0usize;

    for arg in args {
        match arg {
            W3NativeArg::Int(value) => {
                stream.push(W3_OP_INT);
                stream.extend_from_slice(&value.to_le_bytes());
            }
            W3NativeArg::Bool(value) => {
                stream.push(if *value { W3_OP_TRUE } else { W3_OP_FALSE });
            }
            W3NativeArg::Float(value) => {
                stream.push(W3_OP_FLOAT);
                stream.extend_from_slice(&value.to_le_bytes());
            }
            W3NativeArg::String(bytes) => {
                stream.push(W3_OP_STRING);
                stream.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                stream.extend_from_slice(bytes);
            }
            W3NativeArg::Vector(v) => {
                let mut bytes = [0u8; 16];
                for (i, value) in v.iter().enumerate() {
                    bytes[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
                }
                if !push_frame_value(
                    &mut stream,
                    &mut frame,
                    &mut descriptors,
                    &mut types,
                    &mut used,
                    &bytes,
                    false,
                ) {
                    warn!("a vector argument does not fit the argument frame");
                    return false;
                }
            }
            W3NativeArg::Handle(handle) => {
                if !push_frame_value(
                    &mut stream,
                    &mut frame,
                    &mut descriptors,
                    &mut types,
                    &mut used,
                    &handle.to_le_bytes(),
                    true,
                ) {
                    warn!("a handle argument does not fit the argument frame");
                    return false;
                }
            }
        }
    }

    let mut context = [0u64; 0x28];
    let mut locals = [0u8; 0x100];
    stream.extend_from_slice(&[W3_OP_FALSE; 8]);

    context[0] = object as u64; // +0x00 receiver
    context[3] = member as u64; // +0x18 member
    context[4] = locals.as_mut_ptr() as u64; // +0x20 locals base
    context[5] = frame.as_mut_ptr() as u64; // +0x28 argument frame
    context[6] = stream.as_mut_ptr() as u64; // +0x30 instruction pointer
    context[7] = args.len() as u64; // +0x38 argument count

    W3_CALL_FUNCTION(
        member,
        object,
        context.as_mut_ptr() as usize,
        result.as_mut_ptr() as usize,
    ) != 0
}

fn value_vtable() -> usize {
    use std::sync::Once;
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        W3_VALUE_VTABLE[COPY_CTOR_SLOT].store(
            w3_copy_value as *const () as usize,
            Ordering::Relaxed,
        );
    });
    W3_VALUE_VTABLE.as_ptr() as usize
}

/// Vtable slot the `W3_OP_FRAME_VALUE` handler tail-calls as
/// `type->vtable[COPY_CTOR_SLOT]`, with `rcx = type` and `rdx = destination`.
///
/// Build-specific, and the one thing that broke on 5.0.17: the handler is at
/// `0x2790670` (`mov rax,[rcx]; jmp [rax + 0x70]`), while on 5.0.16 it was
/// `0x2778830` (`jmp [rax + 0x68]`). Everything else about the descriptor is
/// unchanged (`ty` at `+0x08`, `offset` at `+0x20`, `flags` at `+0x24`).
const COPY_CTOR_SLOT: usize = 14;

/// The value copy constructor the interpreter calls through
/// `descriptor->type->vtable[COPY_CTOR_SLOT]`.
unsafe extern "C" fn w3_copy_value(ty: usize, dest: usize) -> usize {
    if ty == 0 || dest == 0 {
        return 0;
    }
    let size = *((ty + 8) as *const usize);
    let refcounted = *((ty + 16) as *const usize);
    let global = CURRENT_ARGUMENT.load(Ordering::Relaxed);
    if global == 0 || size == 0 {
        return 0;
    }
    let source = *(global as *const usize);
    if source == 0 || !is_readable(source, size) {
        return 0;
    }
    let copied = VALUE_COPIES.fetch_add(1, Ordering::Relaxed);
    if copied < 24 {
        info!(
            "value copy #{}: size={} refcounted={} source={:#x} value={:#x} dest={:#x}",
            copied,
            size,
            refcounted,
            source,
            *(source as *const u64),
            dest
        );
    }
    std::ptr::copy_nonoverlapping(source as *const u8, dest as *mut u8, size);
    if refcounted != 0 {
        retain_handle(*(dest as *const usize));
    }
    0
}

/// Takes a reference on a REDengine class handle (the refcount block whose
/// `+8` is the object).
pub unsafe fn retain_handle(handle: usize) {
    if handle != 0 {
        let refcount = handle as *mut i32;
        *refcount = refcount.read().wrapping_add(1);
    }
}

/// Builds a REDengine string value at `value` (a zero-initialised
/// [`STRING_SIZE`]-byte slot) from a NUL-terminated C string, allocating the
/// buffer from the engine pool. Returns the allocated buffer (`0` for an empty
/// string), to be released with [`string_free`] once the value is no longer read.
pub unsafe fn string_assign(value: *mut u8, text: *const u8) -> usize {
    W3_STRING_ASSIGN(value, text);
    (value as *const usize).read_unaligned()
}

/// Releases an engine-pool buffer (the `ptr` of a string value).
///
/// `W3::StringFree` is the engine's small-block `Free(void*)`, which recovers the
/// owning pool from the block's page header — the same function the engine uses
/// to release a replaced `String` buffer, so it pairs with whatever allocator
/// [`string_assign`] used. Resolution is required (see `host::setup`), so this is
/// never called without a target.
pub unsafe fn string_free(pointer: usize) {
    if pointer != 0 {
        W3_STRING_FREE(pointer);
    }
}

/// showTextMessage binding through `theGame.GetGuiManager().ShowNotification`
pub unsafe fn show_notification(text: &[u8]) -> bool {
    let game = session();
    if game == 0 {
        return false;
    }

    // theGame.GetGuiManager() -> Cr4GuiManager: a native returning a handle.
    let Some(getter) = vm_resolve(game, "GetGuiManager") else {
        return false;
    };
    let mut result = [0u8; 128];
    if !vm_call_native(getter, game, &[], &mut result) {
        return false;
    }
    let handle = usize::from_le_bytes(result[0..8].try_into().unwrap());
    let Some(object) = handle.checked_add(8) else {
        return false;
    };
    if handle == 0 || !is_readable(object, std::mem::size_of::<usize>()) {
        return false;
    }
    let manager = *(object as *const usize);
    if manager == 0 {
        return false;
    }

    // Cr4GuiManager::ShowNotification(messageText, duration, queue).
    let Some(member) = vm_resolve(manager, "ShowNotification") else {
        return false;
    };
    let size = member_arg_size(member);
    let Some(offset) = member_arg_offset(member, 0) else {
        return false;
    };
    let Some(end) = offset.checked_add(STRING_SIZE) else {
        return false;
    };
    if size == 0 || end > size {
        return false;
    }

    let mut frame = vec![0u8; size];
    let mut cstring = Vec::with_capacity(text.len() + 1);
    cstring.extend_from_slice(text);
    cstring.push(0);
    let buffer = string_assign(frame.as_mut_ptr().add(offset), cstring.as_ptr());

    let ok = vm_call(member, manager, frame.as_ptr() as usize, &mut result);
    string_free(buffer);
    ok
}

pub unsafe fn is_readable(address: usize, len: usize) -> bool {
    if address == 0 {
        return false;
    }
    IsBadReadPtr(address as *const u8, len) == 0
}

/// Resolves the class **handle** of an object: the value a class-typed argument is passed as.
pub unsafe fn object_handle(object: usize) -> Option<usize> {
    if object == 0 {
        return Some(0);
    }
    let handle = *((object + 8) as *const usize);
    if handle == 0 || *((handle + 8) as *const usize) != object {
        return None;
    }
    Some(handle)
}

/// Copies `bytes` into the argument frame, registers a value type and a
/// descriptor for it, and emits the [`W3_OP_FRAME_VALUE`] push.
fn push_frame_value(
    stream: &mut Vec<u8>,
    frame: &mut [u8],
    descriptors: &mut Vec<W3ValueDescriptor>,
    types: &mut Vec<W3ValueType>,
    used: &mut usize,
    bytes: &[u8],
    refcounted: bool,
) -> bool {
    debug_assert!(descriptors.capacity() > descriptors.len());
    debug_assert!(types.capacity() > types.len());

    let offset = (*used + 7) & !7;
    let Some(end) = offset.checked_add(bytes.len()) else {
        return false;
    };
    if end > frame.len() {
        return false;
    }
    frame[offset..end].copy_from_slice(bytes);
    *used = end;

    types.push(W3ValueType {
        vtable: value_vtable(),
        size: bytes.len(),
        refcounted: refcounted as usize,
    });
    let ty = types.last().unwrap() as *const W3ValueType as usize;
    descriptors.push(W3ValueDescriptor {
        ty,
        offset: offset as u32,
        ..Default::default()
    });
    let descriptor = descriptors.last().unwrap() as *const W3ValueDescriptor as usize;

    stream.push(W3_OP_FRAME_VALUE);
    stream.extend_from_slice(&(descriptor as u64).to_le_bytes());
    true
}

/// Total size in bytes of a member's argument buffer (`member + 0x58`).
pub unsafe fn member_arg_size(member: usize) -> usize {
    if member == 0 {
        return 0;
    }
    ((member + 0x58) as *const u32).read_unaligned() as usize
}

/// Byte offset of argument `index` inside a member's argument buffer, or `None`.
pub unsafe fn member_arg_offset(member: usize, index: usize) -> Option<usize> {
    if member == 0 {
        return None;
    }
    let table = ((member + 0x28) as *const usize).read_unaligned();
    if table == 0 {
        return None;
    }
    let descriptor = ((table + index * 8) as *const usize).read_unaligned();
    if descriptor == 0 {
        return None;
    }
    Some(((descriptor + 0x20) as *const u32).read_unaligned() as usize)
}

/// The Witcher 3 interns script names as 32-bit `CName`s: FNV-1a over the
/// bytes of the name *including* the terminating zero byte.
pub const fn cname_hash(name: &str) -> u32 {
    const FNV_OFFSET_BASIS: u32 = 0x811C_9DC5;
    const FNV_PRIME: u32 = 0x0100_0193;

    let bytes = name.as_bytes();
    let mut hash = FNV_OFFSET_BASIS;
    let mut i = 0;
    while i <= bytes.len() {
        let byte = if i < bytes.len() { bytes[i] } else { 0 };
        hash = (hash ^ byte as u32).wrapping_mul(FNV_PRIME);
        i += 1;
    }
    hash
}
