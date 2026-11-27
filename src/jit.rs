//! The Witcher 3 command backend, registered with `RegisterJitBackend`.
//! It receives input values from CLEO, executes the command on REDengine VM, and returns the result.

use crate::sdk::{
    register_jit_backend, CleoCommand, CleoJitBackend, CleoParam, CleoParamType, HandlerResult,
    JitState,
};
use crate::vm;
use std::ffi::CStr;
use std::os::raw::c_char;

static BACKEND: CleoJitBackend = CleoJitBackend {
    abi_version: 1,
    create,
    destroy,
    input_int,
    input_float,
    input_string,
    input_vector,
    input_global_var,
    end_of_arguments: noop,
    before_alloc: noop,
    alloc_int: noop,
    alloc_float: noop,
    alloc_string: noop,
    alloc_vector: noop_value,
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
    Unsupported,
}

/// The command metadata CLEO hands to [`create`]
struct CommandInfo {
    name: String,
    member: String,
    is_static: bool,
    arg_types: Vec<W3ArgKind>,
}

impl CommandInfo {
    unsafe fn from_cleo(command: &CleoCommand) -> Self {
        let is_static = command.is_static != 0;
        let skip = if is_static { 0 } else { 1 };

        let inputs: &[CleoParam] = if command.inputs.is_null() || command.input_count == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(command.inputs, command.input_count as usize)
        };

        Self {
            name: read_cstr(command.name),
            member: read_cstr(command.member),
            is_static,
            arg_types: inputs
                .iter()
                .skip(skip)
                .map(|param| match param.r#type {
                    CleoParamType::CLEO_PARAM_INT => W3ArgKind::Int,
                    CleoParamType::CLEO_PARAM_FLOAT => W3ArgKind::Float,
                    CleoParamType::CLEO_PARAM_BOOL => W3ArgKind::Bool,
                    CleoParamType::CLEO_PARAM_STRING => W3ArgKind::String,
                    CleoParamType::CLEO_PARAM_VECTOR => W3ArgKind::Vector,
                    CleoParamType::CLEO_PARAM_HANDLE => W3ArgKind::Handle,
                    _ => W3ArgKind::Unsupported,
                })
                .collect(),
        }
    }
}

/// The engine-pool string buffers behind the string values of an argument frame.
///
/// The callee copies each string value into its own frame, so the caller
/// releases the buffers once the call has returned. Keeping them in a guard
/// makes that happen on the failure paths of [`W3Jit::build_args`] too, where
/// the frame is abandoned before it reaches the VM.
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
    receiver: usize,
    args: Vec<W3Arg>,
    result: [u8; Self::RESULT_SIZE],
    ok: bool,
    static_handle: Option<usize>,
}

impl W3Jit {
    const RESULT_SIZE: usize = 128;

    fn new(info: CommandInfo) -> Self {
        Self {
            name: info.name,
            member: info.member,
            is_static: info.is_static,
            arg_types: info.arg_types,
            receiver: 0,
            args: Vec::new(),
            result: [0u8; Self::RESULT_SIZE],
            ok: false,
            static_handle: None,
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
        if !self.is_static && self.receiver == 0 {
            self.receiver = arg as usize;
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

        // The two engine globals are the only receiver-less *values*.
        if self.is_static {
            let object = match self.member.as_str() {
                "thePlayer" => vm::player_object(),
                "theGame" => vm::session(),
                _ => 0,
            };
            if object != 0 {
                self.static_handle = Some(object);
                self.ok = true;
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
            if self.receiver == 0 {
                warn!("JIT: {} was called without a receiver", self.name);
                return;
            }

            let Some(member) = vm::vm_resolve(self.receiver, &self.member) else {
                let (first, second) = {
                    let p = self.receiver as *const u64;
                    (
                        p.read_unaligned(),
                        ((self.receiver + 8) as *const u64).read_unaligned(),
                    )
                };
                warn!(
                    "JIT: could not resolve {} on 0x{:x} ([0]=0x{:x}, [+8]=0x{:x})",
                    self.name, self.receiver, first, second
                );
                return;
            };
            member
        };

        if vm::vm_is_native(member) {
            let Some(args) = self.build_native_args() else {
                return;
            };
            self.ok = vm::vm_call_native(member, self.receiver, &args, &mut self.result);
            if !self.ok {
                warn!("JIT: native {} failed", self.name);
            }
            return;
        }


        if self.args.is_empty() {
            self.ok = vm::vm_call(member, self.receiver, 0, &mut self.result);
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

        self.ok = vm::vm_call(
            member,
            self.receiver,
            buffer.as_ptr() as usize,
            &mut self.result,
        );
        // The callee has copied the frame, so the engine-pool buffers behind its
        // string values can be released now.
        drop(strings);

        if !self.ok {
            warn!("JIT: {} failed", self.name);
        }
    }

    /// Reads an integer output. A class handle is a full 64-bit pointer; every
    /// other scalar is 32 bits. The buffer is zeroed before each call.
    fn get_int(&self, index: usize) -> isize {
        if let Some(handle) = self.static_handle {
            return handle as isize;
        }
        if !self.ok {
            return 0;
        }
        let offset = index * 4;
        if let Some(bytes) = self.result.get(offset..offset + 8) {
            let upper = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
            if upper != 0 {
                return u64::from_le_bytes(bytes.try_into().unwrap()) as isize;
            }
        }
        if offset + 4 > self.result.len() {
            return 0;
        }
        i32::from_le_bytes([
            self.result[offset],
            self.result[offset + 1],
            self.result[offset + 2],
            self.result[offset + 3],
        ]) as isize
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
                "JIT: {} produced a non-handle output {:#x}",
                self.name, handle
            );
            return 0;
        }
        unsafe { *(address as *const usize) as isize }
    }

    fn get_float(&self, index: usize) -> f32 {
        if !self.ok {
            return f32::NAN;
        }
        let offset = index * 4;
        if offset + 4 > self.result.len() {
            return f32::NAN;
        }
        f32::from_bits(u32::from_le_bytes([
            self.result[offset],
            self.result[offset + 1],
            self.result[offset + 2],
            self.result[offset + 3],
        ]))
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

extern "C" fn input_global_var(state: JitState, index: u64) {
    unsafe { jit_mut(state).input_int(index as isize) };
}

extern "C" fn noop(_state: JitState) {}
extern "C" fn noop_value(_state: JitState, _value: u64) {}

extern "C" fn get_int(state: JitState, index: u64) -> i64 {
    unsafe { jit_mut(state).get_int(index as usize) as i64 }
}

extern "C" fn get_float(state: JitState, index: u64) -> f32 {
    unsafe { jit_mut(state).get_float(index as usize) }
}

extern "C" fn get_string(state: JitState, index: u64, dest: *mut c_char, max_len: u64) {
    if dest.is_null() || max_len == 0 {
        return;
    }
    // The result buffer does not carry strings yet; always report empty.
    let _ = state;
    let _ = index;
    unsafe { *dest = 0 };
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
pub fn register_backend() {
    info!("registering the JIT backend...");
    let host = crate::sdk::get_host_name();
    info!("host name is \"{}\"", host);
    register_jit_backend(&host, &BACKEND);
    info!("registered the JIT backend for host \"{}\"", host);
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
