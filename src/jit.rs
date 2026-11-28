//! The Witcher 3 command backend, registered with `RegisterJitBackend`.
//! It receives input values from CLEO, executes the command on REDengine VM, and returns the result.
//!
//! # The backend contract
//!
//! CLEO creates a fresh state with [`create`] for **every command call**, feeds the
//! arguments through the `input_*` callbacks in declaration order, announces the
//! declared outputs with `alloc_*`, calls [`execute`], and finally reads the results
//! back through `get_*` (each output index at most once).
//!
//! Two conventions of that contract are not spelled out by the SDK:
//!
//! * **The receiver is the first input.** For a non-static command the SBL
//!   library declares `self` as `input[0]`, and the generated method call passes
//!   the object as the first JavaScript argument, so CLEO delivers it through
//!   `input_int` before any declared argument. The backend therefore stores the
//!   first `input_int` value as the receiver and never lays it out in the argument
//!   frame. Static commands have no receiver.
//! * **`index` is an output slot, not a byte offset.** A `Vector` output occupies
//!   three consecutive float slots; every other output is one slot. The Witcher 3
//!   library gives every command at most one output, so in practice an index is 0
//!   (or 0..2 for a vector).
//!
//! The result reads are driven by the **declared** output type.

use crate::sdk::{
    register_jit_backend, CleoCommand, CleoJitBackend, CleoParam, CleoParamType, HandlerResult,
    JitState,
};
use crate::vm;
use std::collections::HashSet;
use std::ffi::CStr;
use std::os::raw::c_char;
use std::sync::{Mutex, OnceLock};

/// The `CleoJitBackend` layout this plugin implements. CLEO rejects a vtable
/// whose value differs from the ABI it was built for (1 in CLEO Redux 1.6).
pub const BACKEND_ABI: u32 = 1;
/// The lowest SDK version that provides [`CleoJitBackend`], `OnRuntimeInit` and
/// `TriggerEvent`.
const MIN_SDK_VERSION: i32 = 8;

static BACKEND: CleoJitBackend = CleoJitBackend {
    abi_version: BACKEND_ABI,
    create,
    destroy,
    input_int,
    input_float,
    input_string,
    input_vector,
    input_global_var,
    end_of_arguments,
    before_alloc,
    alloc_int,
    alloc_float,
    alloc_string,
    alloc_vector,
    get_int,
    get_float,
    get_string,
    get_handle,
    execute,
};

/// A declared argument, in the order the SBL `input` list declares it (the receiver is stored separately).
enum W3Arg {
    Int(isize),
    Float(f32),
    Vector([f32; 3]),
    String(Vec<u8>),
}

/// How an argument is laid out in the VM argument buffer.
#[derive(Clone, Copy, PartialEq, Debug)]
enum W3ArgKind {
    Int,
    Float,
    Bool,
    String,
    Vector,
    /// A class instance: a REDengine class **handle**.
    Handle,
    /// A type the bridge cannot marshal (only variadic `Arguments` lists today).
    Unsupported,
}

/// How an output is laid out in the result buffer, as declared by the library.
#[derive(Clone, Copy, PartialEq, Debug)]
enum W3OutKind {
    Int,
    Float,
    Bool,
    String,
    Vector { len: usize },
    Handle,
    Unsupported,
}

/// The command metadata CLEO hands to [`create`].
struct CommandInfo {
    name: String,
    member: String,
    is_static: bool,
    arg_types: Vec<W3ArgKind>,
    /// The declared outputs (the Witcher 3 library declares at most one).
    outputs: Vec<W3OutKind>,
    /// The declared class name of an output handle, for diagnostics only.
    output_class: Option<String>,
    /// Why this command can never run, decided at create time.
    defect: Option<String>,
}

impl CommandInfo {
    unsafe fn from_cleo(command: &CleoCommand) -> Self {
        let is_static = command.is_static != 0;
        let skip = if is_static { 0 } else { 1 };
        let name = read_cstr(command.name);
        let member = read_cstr(command.member);

        let inputs: &[CleoParam] = if command.inputs.is_null() || command.input_count == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(command.inputs, command.input_count as usize)
        };
        let output_params: &[CleoParam] = if command.outputs.is_null() || command.output_count == 0
        {
            &[]
        } else {
            std::slice::from_raw_parts(command.outputs, command.output_count as usize)
        };

        let arg_types: Vec<W3ArgKind> = inputs
            .iter()
            .skip(skip)
            .map(|param| match param.r#type {
                CleoParamType::CLEO_PARAM_INT => W3ArgKind::Int,
                CleoParamType::CLEO_PARAM_FLOAT => W3ArgKind::Float,
                CleoParamType::CLEO_PARAM_BOOL => W3ArgKind::Bool,
                CleoParamType::CLEO_PARAM_STRING => W3ArgKind::String,
                CleoParamType::CLEO_PARAM_VECTOR => W3ArgKind::Vector,
                CleoParamType::CLEO_PARAM_HANDLE => W3ArgKind::Handle,
                CleoParamType::CLEO_PARAM_ANY => W3ArgKind::Int, // name hashes and engine enums
                _ => W3ArgKind::Unsupported,
            })
            .collect();

        let outputs: Vec<W3OutKind> = output_params
            .iter()
            .map(|param| match param.r#type {
                CleoParamType::CLEO_PARAM_INT => W3OutKind::Int,
                CleoParamType::CLEO_PARAM_FLOAT => W3OutKind::Float,
                CleoParamType::CLEO_PARAM_BOOL => W3OutKind::Bool,
                CleoParamType::CLEO_PARAM_STRING => W3OutKind::String,
                CleoParamType::CLEO_PARAM_VECTOR => W3OutKind::Vector {
                    len: param.size.max(1) as usize,
                },
                CleoParamType::CLEO_PARAM_HANDLE => W3OutKind::Handle,
                CleoParamType::CLEO_PARAM_ANY => W3OutKind::Int, // enum / name hash
                _ => W3OutKind::Unsupported,
            })
            .collect();

        let output_class = output_params.first().and_then(|param| {
            if param.class_name.is_null() {
                None
            } else {
                Some(read_cstr(param.class_name))
            }
        });

        // Everything that can be decided from the metadata is decided here.
        let defect = if outputs.len() > 1 {
            Some(format!(
                "declares {} outputs; the bridge models a single result and the engine's multi-output layout is not known",
                outputs.len()
            ))
        } else if let Some(kind @ W3OutKind::Unsupported) = outputs.first() {
            Some(format!("declares an unsupported output type ({kind:?})"))
        } else if let Some((index, _)) = arg_types
            .iter()
            .enumerate()
            .find(|(_, kind)| **kind == W3ArgKind::Unsupported)
        {
            Some(format!(
                "argument {index} has a type the VM bridge cannot marshal (a variadic list?)"
            ))
        } else {
            None
        };

        Self {
            name,
            member,
            is_static,
            arg_types,
            outputs,
            output_class,
            defect,
        }
    }
}

/// The engine-pool string buffers behind the string values of an argument frame.
#[derive(Default)]
struct PoolStrings(Vec<usize>);

impl PoolStrings {
    fn track(&mut self, pointer: usize) {
        if pointer != 0 {
            self.0.push(pointer);
        }
    }
}

impl Drop for PoolStrings {
    fn drop(&mut self) {
        for pointer in self.0.drain(..) {
            unsafe { vm::string_free(pointer) };
        }
    }
}

pub struct W3Jit {
    name: String,
    member: String,
    is_static: bool,
    arg_types: Vec<W3ArgKind>,
    outputs: Vec<W3OutKind>,
    output_class: Option<String>,
    /// Cursor over [`W3Jit::outputs`] for the `alloc_*` callbacks.
    alloc_index: usize,
    defect: Option<String>,
    receiver: Option<usize>,
    args: Vec<W3Arg>,
    result: [u8; Self::RESULT_SIZE],
    ok: bool,
    static_handle: Option<usize>,
    /// Engine-pool buffers behind string results, released when CLEO destroys
    /// this per-command state (see [`W3Jit::get_string`]).
    result_strings: Vec<usize>,
}

impl W3Jit {
    /// Wide enough for the widest declared value (a 3-float vector or a
    /// REDengine string value, both 12 bytes) plus engine slack.
    const RESULT_SIZE: usize = 128;

    fn new(info: CommandInfo) -> Self {
        Self {
            name: info.name,
            member: info.member,
            is_static: info.is_static,
            arg_types: info.arg_types,
            outputs: info.outputs,
            output_class: info.output_class,
            alloc_index: 0,
            defect: info.defect,
            receiver: None,
            args: Vec::new(),
            result: [0u8; Self::RESULT_SIZE],
            ok: false,
            static_handle: None,
            result_strings: Vec::new(),
        }
    }

    /// Lays the collected arguments out in a fresh `member + 0x58` byte buffer.
    ///
    /// String arguments get an engine-pool buffer, so the frame is returned with
    /// the [`PoolStrings`] that owns them: keep it alive until the call is over.
    unsafe fn build_args(&self, member: usize, size: usize) -> Option<(Vec<u8>, PoolStrings)> {
        let mut buffer = vec![0u8; size];
        let mut strings = PoolStrings::default();

        for (index, arg) in self.args.iter().enumerate() {
            let kind = self
                .arg_types
                .get(index)
                .copied()
                .unwrap_or(W3ArgKind::Unsupported);

            if kind == W3ArgKind::Unsupported {
                warn!(
                    "JIT: {} argument {} has a type the VM bridge cannot pass yet",
                    self.name, index
                );
                return None;
            }

            let Some(offset) = vm::member_arg_offset(member, index) else {
                warn!(
                    "JIT: {} exposes no descriptor for argument {}",
                    self.name, index
                );
                return None;
            };

            let written = match (kind, arg) {
                (W3ArgKind::Int, W3Arg::Int(value)) => {
                    write_at(&mut buffer, offset, &(*value as i32).to_le_bytes())
                }
                (W3ArgKind::Float, W3Arg::Float(value)) => {
                    write_at(&mut buffer, offset, &value.to_le_bytes())
                }
                (W3ArgKind::Bool, W3Arg::Int(value)) => {
                    write_at(&mut buffer, offset, &[(*value != 0) as u8])
                }
                (W3ArgKind::Handle, W3Arg::Int(object)) => {
                    let Some(handle) = vm::object_handle(*object as usize) else {
                        warn!(
                            "JIT: {} argument {} is not a class instance",
                            self.name, index
                        );
                        return None;
                    };
                    vm::retain_handle(handle);
                    write_at(&mut buffer, offset, &handle.to_le_bytes())
                }
                (W3ArgKind::Vector, W3Arg::Vector([x, y, z])) => {
                    let mut bytes = [0u8; 16];
                    bytes[0..4].copy_from_slice(&x.to_le_bytes());
                    bytes[4..8].copy_from_slice(&y.to_le_bytes());
                    bytes[8..12].copy_from_slice(&z.to_le_bytes());
                    write_at(&mut buffer, offset, &bytes)
                }
                (W3ArgKind::String, W3Arg::String(text)) => {
                    // The frame carries the engine's own string value: the
                    // 12-byte `{ ptr, capacity }` whose buffer comes from the
                    // engine pool. The callee copies it (opcode 0x10 runs the
                    // descriptor's value copy constructor), so the buffer can be
                    // released once the call returns -- when `strings` drops.
                    let Some(end) = offset.checked_add(vm::STRING_SIZE) else {
                        return None;
                    };
                    if end > buffer.len() {
                        warn!(
                            "JIT: {} argument {} does not fit the frame (offset {}, size {})",
                            self.name, index, offset, size
                        );
                        return None;
                    }
                    let mut cstring = Vec::with_capacity(text.len() + 1);
                    cstring.extend_from_slice(text);
                    cstring.push(0);
                    let slot = buffer.as_mut_ptr().add(offset);
                    strings.track(vm::string_assign(slot, cstring.as_ptr()));
                    true
                }
                _ => {
                    warn!(
                        "JIT: {} argument {} does not match its declared type",
                        self.name, index
                    );
                    return None;
                }
            };

            if !written {
                warn!(
                    "JIT: {} argument {} does not fit the frame (offset {}, size {})",
                    self.name, index, offset, size
                );
                return None;
            }
        }

        Some((buffer, strings))
    }

    /// Turns the collected arguments into the values a native call takes.
    fn build_native_args(&self) -> Option<Vec<vm::W3NativeArg>> {
        let mut args = Vec::with_capacity(self.args.len());

        for (index, arg) in self.args.iter().enumerate() {
            let kind = self
                .arg_types
                .get(index)
                .copied()
                .unwrap_or(W3ArgKind::Unsupported);

            let value = match (kind, arg) {
                (W3ArgKind::Int, W3Arg::Int(value)) => vm::W3NativeArg::Int(*value as i32),
                (W3ArgKind::Bool, W3Arg::Int(value)) => vm::W3NativeArg::Bool(*value != 0),
                (W3ArgKind::Float, W3Arg::Float(value)) => vm::W3NativeArg::Float(*value),
                (W3ArgKind::Float, W3Arg::Int(value)) => vm::W3NativeArg::Float(*value as f32),
                (W3ArgKind::String, W3Arg::String(bytes)) => vm::W3NativeArg::String(bytes.clone()),
                (W3ArgKind::Vector, W3Arg::Vector([x, y, z])) => {
                    vm::W3NativeArg::Vector([*x, *y, *z, 0.0])
                }
                (W3ArgKind::Handle, W3Arg::Int(object)) => {
                    let Some(handle) = (unsafe { vm::object_handle(*object as usize) }) else {
                        warn!(
                            "JIT: native {} argument {} is not a class instance",
                            self.name, index
                        );
                        return None;
                    };
                    vm::W3NativeArg::Handle(handle)
                }
                _ => {
                    warn!(
                        "JIT: native {} argument {} has a type the VM bridge cannot pass yet",
                        self.name, index
                    );
                    return None;
                }
            };
            args.push(value);
        }

        Some(args)
    }

    fn input_int(&mut self, arg: isize) {
        if !self.is_static && self.receiver.is_none() {
            self.receiver = Some(arg as usize);
        } else {
            self.args.push(W3Arg::Int(arg));
        }
    }

    fn input_float(&mut self, arg: f32) {
        self.args.push(W3Arg::Float(arg));
    }

    fn input_string(&mut self, arg: &[u8]) {
        self.args.push(W3Arg::String(arg.to_vec()));
    }

    fn input_vector(&mut self, x: f32, y: f32, z: f32) {
        self.args.push(W3Arg::Vector([x, y, z]));
    }

    unsafe fn execute(&mut self) {
        self.result = [0u8; Self::RESULT_SIZE];
        self.ok = false;

        // An unsupported command already said why, once, when it was created.
        if self.defect.is_some() {
            return;
        }

        // The two engine globals are the only receiver-less *values*.
        if self.is_static {
            if let Some(resolve) = static_resolver(&self.member) {
                let object = resolve();
                if object != 0 {
                    self.static_handle = Some(object);
                    self.ok = true;
                } else {
                    // Normal before the save has finished loading (the main menu
                    // has a game object but no player); say it once.
                    warn_once(
                        &self.name,
                        "the engine global is not available yet (no player object before a save loads?)",
                    );
                }
                return;
            }
        }

        let member = if self.is_static {
            match vm::vm_resolve_global(&self.member) {
                Some(declaration) => declaration,
                None => {
                    warn!("JIT: static command {} is not supported", self.name);
                    return;
                }
            }
        } else {
            let Some(receiver) = self.receiver else {
                warn!("JIT: {} was called without a receiver", self.name);
                return;
            };
            if receiver == 0 {
                warn!("JIT: {} was called on a null receiver", self.name);
                return;
            }

            let Some(member) = vm::vm_resolve(receiver, &self.member) else {
                let (first, second) = {
                    let p = receiver as *const u64;
                    (
                        p.read_unaligned(),
                        ((receiver + 8) as *const u64).read_unaligned(),
                    )
                };
                warn!(
                    "JIT: could not resolve {} on 0x{:x} ([0]=0x{:x}, [+8]=0x{:x})",
                    self.name, receiver, first, second
                );
                return;
            };
            member
        };

        let receiver = self.receiver.unwrap_or(0);

        if vm::vm_is_native(member) {
            let Some(args) = self.build_native_args() else {
                return;
            };
            self.ok = vm::vm_call_native(member, receiver, &args, &mut self.result);
            if !self.ok {
                warn!("JIT: native {} failed", self.name);
            }
            return;
        }

        if self.args.is_empty() {
            self.ok = vm::vm_call(member, receiver, 0, &mut self.result);
            if !self.ok {
                warn!("JIT: {} failed", self.name);
            }
            return;
        }

        let size = vm::member_arg_size(member);
        if size == 0 {
            warn!(
                "JIT: {} takes {} arguments but exposes no argument frame",
                self.name,
                self.args.len()
            );
            return;
        }

        let Some((buffer, strings)) = self.build_args(member, size) else {
            return;
        };

        self.ok = vm::vm_call(member, receiver, buffer.as_ptr() as usize, &mut self.result);
        // The callee has copied the frame, so the engine-pool buffers behind its
        // string values can be released now.
        drop(strings);

        if !self.ok {
            warn!("JIT: {} failed", self.name);
        }
    }

    /// Reads `width` little-endian bytes of the result at `offset`.
    fn read_uint(&self, offset: usize, width: usize) -> u64 {
        let Some(bytes) = self.result.get(offset..offset + width) else {
            return 0;
        };
        let mut value = 0u64;
        for (index, byte) in bytes.iter().enumerate() {
            value |= (*byte as u64) << (index * 8);
        }
        value
    }

    /// Reads an integer output using the **declared** width: a class handle is a
    /// full 64-bit pointer, everything else is a 32-bit scalar (a `bool` is one
    /// byte, but the zeroed buffer makes reading four harmless).
    fn get_int(&self, index: usize) -> isize {
        if let Some(handle) = self.static_handle {
            return handle as isize;
        }
        if !self.ok {
            return 0;
        }
        let width = match self.outputs.first() {
            Some(W3OutKind::Handle) if index == 0 => 8,
            _ => 4,
        };
        self.read_uint(index * 4, width) as isize
    }

    /// Reads a class-instance output and resolves it to the object.
    fn get_handle(&self, index: usize) -> isize {
        if let Some(object) = self.static_handle {
            return object as isize;
        }
        let handle = self.get_int(index) as usize;
        if handle == 0 {
            return 0;
        }
        let Some(address) = handle.checked_add(8) else {
            return 0;
        };
        // The catalogue declares a class, but the engine can return something
        // else (a plain scalar, stale state). Probe before dereferencing: a bad
        // address here is an access violation that kills the game.
        if !unsafe { vm::is_readable(address, std::mem::size_of::<usize>()) } {
            warn!(
                "JIT: {} produced a non-handle output {:#x} (declared {})",
                self.name,
                handle,
                self.output_class.as_deref().unwrap_or("a class")
            );
            return 0;
        }
        unsafe { *(address as *const usize) as isize }
    }

    fn get_float(&self, index: usize) -> f32 {
        if !self.ok {
            return f32::NAN;
        }
        // Float slots are 4 bytes wide; a vector output occupies three of them
        // (index 0..2), which is why the slot index is a byte offset here.
        f32::from_bits(self.read_uint(index * 4, 4) as u32)
    }

    /// Copies a string output out of the REDengine `String` value the engine
    /// wrote into the result buffer: `{ char* buffer; u32 capacity; }`.
    fn get_string(&mut self, index: usize, dest: *mut c_char, max_len: usize) {
        if dest.is_null() || max_len == 0 {
            return;
        }
        unsafe { *dest = 0 };

        if !self.ok || index != 0 || self.outputs.first() != Some(&W3OutKind::String) {
            return;
        }

        let buffer = self.read_uint(0, 8) as usize;
        if buffer == 0 || !unsafe { vm::is_readable(buffer, 1) } {
            return;
        }
        if !self.result_strings.contains(&buffer) {
            self.result_strings.push(buffer);
        }

        // `capacity` includes the terminating NUL. A value that does not look
        // like a small capacity (a plain C string pointer, different layout) is
        // read up to the caller's buffer instead.
        let capacity = self.read_uint(8, 4) as usize;
        let limit = if capacity > 1 && capacity <= max_len {
            capacity - 1
        } else {
            max_len - 1
        };

        let mut written = 0usize;
        while written < limit {
            let address = buffer + written;
            if !unsafe { vm::is_readable(address, 1) } {
                break;
            }
            let byte = unsafe { *(address as *const u8) };
            if byte == 0 {
                break;
            }
            unsafe { *dest.add(written) = byte as c_char };
            written += 1;
        }
        unsafe { *dest.add(written) = 0 };
    }
}

impl Drop for W3Jit {
    fn drop(&mut self) {
        // CLEO destroys the state after reading the results, so this is the
        // once-per-command release point for returned string buffers.
        for pointer in self.result_strings.drain(..) {
            unsafe { vm::string_free(pointer) };
        }
    }
}

// --- static engine values ----------------------------------------------------
type StaticResolver = unsafe fn() -> usize;

unsafe fn resolve_the_player() -> usize {
    vm::player_object()
}

unsafe fn resolve_the_game() -> usize {
    vm::session()
}

/// Script globals the plugin resolves itself instead of through the VM. They are
/// object *values*, not members, so they have no declaration to call.
const STATIC_VALUES: &[(&str, StaticResolver)] = &[
    ("thePlayer", resolve_the_player),
    ("theGame", resolve_the_game),
];

fn static_resolver(member: &str) -> Option<StaticResolver> {
    STATIC_VALUES
        .iter()
        .find(|(name, _)| *name == member)
        .map(|(_, resolve)| *resolve)
}

/// Warns once per command name. CLEO calls `create` on every invocation, so the
/// state cannot remember anything across calls; the set is what keeps a broken
/// command from filling the log.
fn warn_once(command: &str, message: &str) {
    static WARNED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let warned = WARNED.get_or_init(|| Mutex::new(HashSet::new()));
    let inserted = match warned.lock() {
        Ok(mut set) => set.insert(command.to_string()),
        Err(poisoned) => poisoned.into_inner().insert(command.to_string()),
    };
    if inserted {
        warn!("JIT: {}: {}", command, message);
    }
}

// --- vtable trampolines -----------------------------------------------------

unsafe fn jit_mut<'a>(state: JitState) -> &'a mut W3Jit {
    &mut *(state as *mut W3Jit)
}

extern "C" fn create(command: *const CleoCommand) -> JitState {
    if command.is_null() {
        return std::ptr::null_mut();
    }
    let info = unsafe { CommandInfo::from_cleo(&*command) };
    if let Some(defect) = &info.defect {
        warn_once(&info.name, defect);
    }
    Box::into_raw(Box::new(W3Jit::new(info))) as JitState
}

extern "C" fn destroy(state: JitState) {
    if !state.is_null() {
        unsafe { drop(Box::from_raw(state as *mut W3Jit)) };
    }
}

extern "C" fn input_int(state: JitState, value: i64) {
    unsafe { jit_mut(state).input_int(value as isize) };
}

extern "C" fn input_float(state: JitState, value: f32) {
    unsafe { jit_mut(state).input_float(value) };
}

extern "C" fn input_string(state: JitState, value: *const c_char) {
    if value.is_null() {
        return;
    }
    let bytes = unsafe { CStr::from_ptr(value) }.to_bytes();
    unsafe { jit_mut(state).input_string(bytes) };
}

extern "C" fn input_vector(state: JitState, x: f32, y: f32, z: f32) {
    unsafe { jit_mut(state).input_vector(x, y, z) };
}

/// A `$global` variable reference. Witcher 3 has no CLEO global variables,
/// so this should never fire
extern "C" fn input_global_var(state: JitState, index: u64) {
    warn_once(
        "global variable",
        "global variables ($vars) are not part of the Witcher 3 host; the index is passed as an integer",
    );
    unsafe { jit_mut(state).input_int(index as isize) };
}

/// Variadic command terminator. The Witcher 3 library declares no variadic
/// command, so this should never fire; it warns instead of pretending to work.
extern "C" fn end_of_arguments(_state: JitState) {
    warn_once(
        "variadic call",
        "the host library has no variadic commands, but CLEO announced a variadic call",
    );
}

extern "C" fn before_alloc(state: JitState) {
    if !state.is_null() {
        unsafe { jit_mut(state) }.alloc_index = 0;
    }
}

/// Output allocation callbacks.
extern "C" fn alloc_int(state: JitState) {
    check_alloc(state, W3OutKind::Int);
}

extern "C" fn alloc_float(state: JitState) {
    check_alloc(state, W3OutKind::Float);
}

extern "C" fn alloc_string(state: JitState) {
    check_alloc(state, W3OutKind::String);
}

extern "C" fn alloc_vector(state: JitState, size: u64) {
    check_alloc(state, W3OutKind::Vector { len: size as usize });
}

fn check_alloc(state: JitState, actual: W3OutKind) {
    if state.is_null() {
        return;
    }
    let jit = unsafe { jit_mut(state) };
    // CLEO allocates a result slot per declared output: `Float` and the vector
    // components get their own callbacks, every other scalar (including a class
    // handle and a bool) is announced as `alloc_int`.
    let index = jit.alloc_index;
    jit.alloc_index = jit.alloc_index.saturating_add(1);
    let declared = jit.outputs.get(index).copied();
    let matches = match declared {
        Some(W3OutKind::Float) => matches!(actual, W3OutKind::Float),
        Some(W3OutKind::String) => matches!(actual, W3OutKind::String),
        Some(W3OutKind::Vector { len: length }) => {
            matches!(actual, W3OutKind::Vector { len } if len == length)
        }
        Some(_) => matches!(actual, W3OutKind::Int),
        None => false,
    };
    if !matches {
        warn_once(
            &jit.name,
            &format!(
                "CLEO announced output slot {index} as {actual:?}, the declaration says {declared:?}"
            ),
        );
    }
}

extern "C" fn get_int(state: JitState, index: u64) -> i64 {
    unsafe { jit_mut(state).get_int(index as usize) as i64 }
}

extern "C" fn get_float(state: JitState, index: u64) -> f32 {
    unsafe { jit_mut(state).get_float(index as usize) }
}

extern "C" fn get_string(state: JitState, index: u64, dest: *mut c_char, max_len: u64) {
    unsafe { jit_mut(state).get_string(index as usize, dest, max_len as usize) }
}

extern "C" fn get_handle(state: JitState, index: u64) -> i64 {
    unsafe { jit_mut(state).get_handle(index as usize) as i64 }
}

extern "C" fn execute(state: JitState, _command_name: *const c_char) -> HandlerResult {
    let jit = unsafe { jit_mut(state) };
    unsafe { jit.execute() };
    if jit.ok {
        HandlerResult::CONTINUE
    } else {
        HandlerResult::FAILED
    }
}

/// Registers the backend under the host name core knows us by.
///
/// Returns `false` when the running CLEO cannot drive a plugin JIT backend.
pub fn register_backend() -> bool {
    let sdk_version = crate::sdk::get_sdk_version();
    let cleo_version = crate::sdk::get_cleo_version();
    let host = crate::sdk::get_host_name();

    info!(
        "CLEO Redux {} (SDK v{}), host \"{}\"",
        if cleo_version.is_empty() {
            "unknown build"
        } else {
            cleo_version.as_str()
        },
        sdk_version,
        host
    );
    info!(
        "JIT backend ABI v{} (needs SDK v{MIN_SDK_VERSION} or newer)",
        BACKEND_ABI
    );

    if sdk_version < MIN_SDK_VERSION {
        error!(
            "the command backend stays disabled: SDK v{MIN_SDK_VERSION} or newer is required, this CLEO Redux reports v{sdk_version}"
        );
        return false;
    }
    if host != crate::host::HOST_NAME {
        error!(
            "the command backend stays disabled: the CLEO host is \"{host}\", expected \"{}\" (manifest.json \"host\")",
            crate::host::HOST_NAME
        );
        return false;
    }

    register_jit_backend(&host, &BACKEND);
    info!("registered the JIT backend for host \"{host}\"");
    true
}

unsafe fn read_cstr(ptr: *const c_char) -> String {
    if ptr.is_null() {
        String::new()
    } else {
        CStr::from_ptr(ptr).to_string_lossy().into_owned()
    }
}

/// Writes `bytes` at `offset`, returning whether they fit the buffer.
fn write_at(buffer: &mut [u8], offset: usize, bytes: &[u8]) -> bool {
    match buffer.get_mut(offset..offset + bytes.len()) {
        Some(slot) => {
            slot.copy_from_slice(bytes);
            true
        }
        None => false,
    }
}
