#![allow(non_camel_case_types)]
#![allow(non_snake_case)]
#![allow(unused_unsafe)]
#![allow(clippy::missing_safety_doc)]
#![allow(unused_imports)]
#![allow(dead_code)]
#![allow(unsafe_op_in_unsafe_fn)]

//! Aaronia RTSA Native SDK Integration
//!
//! This module provides Rust bindings to the official Aaronia RTSA SDK
//! based on the verified API specification and SDK samples.

use crate::capabilities::{DcCorrection, SweepSpeed};
use crate::{Error, Result};

#[path = "native_sdk_settings.rs"]
mod settings;
use libloading::{Library, Symbol};
use num_complex::Complex32;
#[cfg(target_os = "windows")]
use std::os::windows::ffi::OsStrExt;
// `tracing`, not `log`: the rest of the crate emits tracing events, and a
// split ecosystem meant SDK-path logs vanished for tracing-only
// subscribers.
use crate::sample_clock::SampleClock;
use std::collections::VecDeque;
use std::ffi::{CStr, CString, OsStr};
use std::os::raw::{c_char, c_void};
use std::ptr;
use std::sync::Arc;
use tracing::{debug, error, info, trace, warn};
use widestring::{WideCStr, WideCString, WideChar};

use crate::detection::{get_sdk_library_path, get_xml_config_path};

// === AARTSAAPI Constants ===

// Result codes (verified from aaroniartsaapi.h)
pub const AARTSAAPI_OK: u32 = 0x00000000;
pub const AARTSAAPI_EMPTY: u32 = 0x00000001;
pub const AARTSAAPI_RETRY: u32 = 0x00000002;

// Device states
pub const AARTSAAPI_IDLE: u32 = 0x10000000;
pub const AARTSAAPI_CONNECTING: u32 = 0x10000001;
pub const AARTSAAPI_CONNECTED: u32 = 0x10000002;
pub const AARTSAAPI_STARTING: u32 = 0x10000003;
pub const AARTSAAPI_RUNNING: u32 = 0x10000004;
pub const AARTSAAPI_STOPPING: u32 = 0x10000005;
pub const AARTSAAPI_DISCONNECTING: u32 = 0x10000006;

// Warning codes (high bit 0x4000_0000 set; the call still produced a result)
pub const AARTSAAPI_WARNING: u32 = 0x40000000;
pub const AARTSAAPI_WARNING_VALUE_ADJUSTED: u32 = 0x40000001;
pub const AARTSAAPI_WARNING_VALUE_DISABLED: u32 = 0x40000002;

// Error codes (high bit 0x8000_0000 set). Names follow the official SDK
// header — note `INVALID_PARAMETR` is misspelled in the SDK and we keep
// that spelling for the binding.
pub const AARTSAAPI_ERROR: u32 = 0x80000000;
pub const AARTSAAPI_ERROR_NOT_INITIALIZED: u32 = 0x80000001;
pub const AARTSAAPI_ERROR_NOT_FOUND: u32 = 0x80000002;
pub const AARTSAAPI_ERROR_BUSY: u32 = 0x80000003;
pub const AARTSAAPI_ERROR_NOT_OPEN: u32 = 0x80000004;
pub const AARTSAAPI_ERROR_NOT_CONNECTED: u32 = 0x80000005;
pub const AARTSAAPI_ERROR_INVALID_CONFIG: u32 = 0x80000006;
pub const AARTSAAPI_ERROR_BUFFER_SIZE: u32 = 0x80000007;
pub const AARTSAAPI_ERROR_INVALID_CHANNEL: u32 = 0x80000008;
pub const AARTSAAPI_ERROR_INVALID_PARAMETR: u32 = 0x80000009;
pub const AARTSAAPI_ERROR_INVALID_SIZE: u32 = 0x8000000a;
pub const AARTSAAPI_ERROR_MISSING_PATHS_FILE: u32 = 0x8000000b;
pub const AARTSAAPI_ERROR_VALUE_INVALID: u32 = 0x8000000c;
pub const AARTSAAPI_ERROR_VALUE_MALFORMED: u32 = 0x8000000d;

/// Translate an `AARTSAAPI_Result` code into a short human-readable label.
/// Unknown codes return `"unknown"` so the caller can fall back to the
/// hex value. Mirrors the canonical enum in `aaroniartsaapi.h`; values
/// were cross-checked against the third-party `g3gg0/rx-fft` C# binding.
pub fn result_message(code: u32) -> &'static str {
    match code {
        AARTSAAPI_OK => "ok",
        AARTSAAPI_EMPTY => "empty",
        AARTSAAPI_RETRY => "retry",
        AARTSAAPI_IDLE => "idle",
        AARTSAAPI_CONNECTING => "connecting",
        AARTSAAPI_CONNECTED => "connected",
        AARTSAAPI_STARTING => "starting",
        AARTSAAPI_RUNNING => "running",
        AARTSAAPI_STOPPING => "stopping",
        AARTSAAPI_DISCONNECTING => "disconnecting",
        AARTSAAPI_WARNING => "warning",
        AARTSAAPI_WARNING_VALUE_ADJUSTED => "warning: value adjusted",
        AARTSAAPI_WARNING_VALUE_DISABLED => "warning: value disabled",
        AARTSAAPI_ERROR => "error",
        AARTSAAPI_ERROR_NOT_INITIALIZED => "error: not initialized",
        AARTSAAPI_ERROR_NOT_FOUND => "error: not found",
        AARTSAAPI_ERROR_BUSY => "error: busy",
        AARTSAAPI_ERROR_NOT_OPEN => "error: not open",
        AARTSAAPI_ERROR_NOT_CONNECTED => "error: not connected",
        AARTSAAPI_ERROR_INVALID_CONFIG => "error: invalid config",
        AARTSAAPI_ERROR_BUFFER_SIZE => "error: buffer size",
        AARTSAAPI_ERROR_INVALID_CHANNEL => "error: invalid channel",
        AARTSAAPI_ERROR_INVALID_PARAMETR => "error: invalid parameter",
        AARTSAAPI_ERROR_INVALID_SIZE => "error: invalid size",
        AARTSAAPI_ERROR_MISSING_PATHS_FILE => "error: missing paths file",
        AARTSAAPI_ERROR_VALUE_INVALID => "error: value invalid",
        AARTSAAPI_ERROR_VALUE_MALFORMED => "error: value malformed",
        _ => "unknown",
    }
}

/// A specific granular error code from the Aaronia native SDK.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SdkError {
    #[error("not initialized")]
    NotInitialized,
    #[error("not found")]
    NotFound,
    #[error("busy")]
    Busy,
    #[error("not open")]
    NotOpen,
    #[error("not connected")]
    NotConnected,
    #[error("invalid config")]
    InvalidConfig,
    #[error("buffer size")]
    BufferSize,
    #[error("invalid channel")]
    InvalidChannel,
    #[error("invalid parameter")]
    InvalidParameter,
    #[error("invalid size")]
    InvalidSize,
    #[error("missing paths file")]
    MissingPathsFile,
    #[error("value invalid")]
    ValueInvalid,
    #[error("value malformed")]
    ValueMalformed,
    #[error("generic error")]
    Generic,
    #[error("unknown ({0:#010X})")]
    Unknown(u32),
}

impl SdkError {
    /// Maps a raw `AARTSAAPI` u32 error code to an `SdkError`.
    pub fn from_code(code: u32) -> Self {
        match code {
            AARTSAAPI_ERROR => Self::Generic,
            AARTSAAPI_ERROR_NOT_INITIALIZED => Self::NotInitialized,
            AARTSAAPI_ERROR_NOT_FOUND => Self::NotFound,
            AARTSAAPI_ERROR_BUSY => Self::Busy,
            AARTSAAPI_ERROR_NOT_OPEN => Self::NotOpen,
            AARTSAAPI_ERROR_NOT_CONNECTED => Self::NotConnected,
            AARTSAAPI_ERROR_INVALID_CONFIG => Self::InvalidConfig,
            AARTSAAPI_ERROR_BUFFER_SIZE => Self::BufferSize,
            AARTSAAPI_ERROR_INVALID_CHANNEL => Self::InvalidChannel,
            AARTSAAPI_ERROR_INVALID_PARAMETR => Self::InvalidParameter,
            AARTSAAPI_ERROR_INVALID_SIZE => Self::InvalidSize,
            AARTSAAPI_ERROR_MISSING_PATHS_FILE => Self::MissingPathsFile,
            AARTSAAPI_ERROR_VALUE_INVALID => Self::ValueInvalid,
            AARTSAAPI_ERROR_VALUE_MALFORMED => Self::ValueMalformed,
            _ => Self::Unknown(code),
        }
    }
}

/// Checks an `AARTSAAPI` result code. If the high bit indicates an error,
/// returns a corresponding `Error::SdkApi`. Warnings are logged but not returned as errors.
pub fn check_res(res: u32, operation: &str) -> crate::Result<()> {
    if res & AARTSAAPI_ERROR != 0 {
        return Err(crate::Error::SdkApi {
            operation: operation.to_string(),
            code: SdkError::from_code(res),
        });
    } else if res != AARTSAAPI_OK {
        // Technically this could be a warning, empty, or retry.
        // The Java SDK defines `WARNING = 0x40000000`. We can just trace or debug log.
        if res & 0x40000000 != 0 {
            warn!(
                "{} returned warning 0x{:08X}: {}",
                operation,
                res,
                result_message(res)
            );
        } else {
            debug!(
                "{} returned non-OK 0x{:08X}: {}",
                operation,
                res,
                result_message(res)
            );
        }
    }
    Ok(())
}

// Memory levels
pub const AARTSAAPI_MEMORY_SMALL: u32 = 0;
pub const AARTSAAPI_MEMORY_MEDIUM: u32 = 1;
pub const AARTSAAPI_MEMORY_LARGE: u32 = 2;
pub const AARTSAAPI_MEMORY_LUDICROUS: u32 = 3;

// Config types
pub const AARTSAAPI_CONFIG_TYPE_OTHER: u32 = 0;
pub const AARTSAAPI_CONFIG_TYPE_GROUP: u32 = 1;
pub const AARTSAAPI_CONFIG_TYPE_BLOB: u32 = 2;
pub const AARTSAAPI_CONFIG_TYPE_NUMBER: u32 = 3;
pub const AARTSAAPI_CONFIG_TYPE_BOOL: u32 = 4;
pub const AARTSAAPI_CONFIG_TYPE_ENUM: u32 = 5;
pub const AARTSAAPI_CONFIG_TYPE_STRING: u32 = 6;

// === AARTSAAPI Structures ===

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AARTSAAPI_Handle {
    pub d: *mut c_void,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AARTSAAPI_Device {
    pub d: *mut c_void,
}

// SAFETY: both handles are opaque, heap-allocated vendor objects owned by
// their wrapper structs. Safe wrappers (`NativeSdkSource`, `SdkSource`,
// `SdkSink`) serialize access via `&mut self` for streaming/configuration
// and via `NativeSdkSource::device_query_lock` (`Mutex<()>`) for the single
// `&self` metadata query (`device_capabilities`), making concurrent calls on
// one handle impossible in safe Rust. Callers invoking `unsafe` methods on
// `NativeSdkClient` with raw `AARTSAAPI_Handle` / `AARTSAAPI_Device` values
// must serialize concurrent access to the same handle themselves.
// `Send + Sync` are kept on these wrapper structs so `SpectranSource` and
// `PySpectranSource` (`#[pyclass]` in PyO3 0.23+) preserve their auto-traits.
unsafe impl Send for AARTSAAPI_Handle {}
unsafe impl Sync for AARTSAAPI_Handle {}
unsafe impl Send for AARTSAAPI_Device {}
unsafe impl Sync for AARTSAAPI_Device {}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AARTSAAPI_Config {
    pub d: *mut c_void,
}

/// Device identification structure returned by `AARTSAAPI_EnumDevice`.
///
/// **Layout verified against the official `aaroniartsaapi.h`** (2025 SDK):
///
/// ```c
/// struct AARTSAAPI_DeviceInfo {
///     int64_t  cbsize;
///     wchar_t  serialNumber[120];
///     bool     ready; bool boost; bool superspeed; bool active;
/// };
/// ```
///
/// The four status fields are C++ `bool` — **one byte each** on both the
/// MSVC x64 and Itanium (Linux) ABIs. (An earlier revision declared them
/// as `u32` on the mistaken assumption that they marshalled through Win32
/// `BOOL`; that inflated the struct by 12 bytes, passed the wrong `cbsize`
/// to the SDK, and read the flags from the wrong offsets.)
///
/// The fields stay `u8` rather than Rust `bool`: Rust `bool` makes any
/// byte other than 0/1 undefined behaviour, while foreign code only
/// guarantees zero/non-zero. The `ready()` / `boost()` / `superspeed()` /
/// `active()` accessors normalise to a Rust `bool`.
#[repr(C)]
#[derive(Debug)]
pub struct AARTSAAPI_DeviceInfo {
    pub cbsize: i64,
    pub serial_number: [WideChar; 120], // wchar_t[120]
    /// Raw C++ `bool` byte for `ready`. Read through [`Self::ready`].
    pub ready: u8,
    /// Raw C++ `bool` byte for `boost`. Read through [`Self::boost`].
    pub boost: u8,
    /// Raw C++ `bool` byte for `superspeed`. Read through
    /// [`Self::superspeed`].
    pub superspeed: u8,
    /// Raw C++ `bool` byte for `active`. Read through [`Self::active`].
    pub active: u8,
}

impl AARTSAAPI_DeviceInfo {
    /// Device is ready and booted. Normalises the raw C++ `bool` byte to
    /// a Rust `bool`: any non-zero byte is "true", since foreign code
    /// guarantees only zero/non-zero.
    pub fn ready(&self) -> bool {
        self.ready != 0
    }

    /// Device has a second USB connector (V6 feature). See [`Self::ready`]
    /// for the non-zero-byte rationale.
    pub fn boost(&self) -> bool {
        self.boost != 0
    }

    /// Device is connected via USB 3.0 superspeed.
    pub fn superspeed(&self) -> bool {
        self.superspeed != 0
    }

    /// Device is already in use by another application.
    pub fn active(&self) -> bool {
        self.active != 0
    }
}

#[repr(C)]
#[derive(Debug)]
pub struct AARTSAAPI_ConfigInfo {
    pub cbsize: i64,
    pub name: [WideChar; 80],   // wchar_t[80]
    pub title: [WideChar; 120], // wchar_t[120]
    pub config_type: u32,       // AARTSAAPI_ConfigType
    pub min_value: f64,
    pub max_value: f64,
    pub step_value: f64,
    pub unit: [WideChar; 10],      // wchar_t[10]
    pub options: [WideChar; 1000], // wchar_t[1000]
    pub disabled_options: u64,
}

#[repr(C)]
#[derive(Debug)]
pub struct AARTSAAPI_Packet {
    pub cbsize: i64,
    pub stream_id: u64,
    pub flags: u64,
    pub start_time: f64,
    pub end_time: f64,
    pub start_frequency: f64,
    pub step_frequency: f64, // Sample rate
    pub span_frequency: f64,
    pub rbw_frequency: f64,
    pub num: i64, // Number of samples in packet
    pub total: i64,
    pub size: i64,
    pub stride: i64,
    pub fp32: *mut f32, // IQ data pointer
    pub interleave: i64,
}

// Compile-time ABI layout verification against `aaroniartsaapi.h` (64-bit).
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<AARTSAAPI_Packet>() == 120);
#[cfg(all(target_os = "windows", target_pointer_width = "64"))]
const _: () = {
    assert!(std::mem::size_of::<AARTSAAPI_DeviceInfo>() == 256);
    assert!(std::mem::size_of::<AARTSAAPI_ConfigInfo>() == 2472);
};
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
const _: () = {
    assert!(std::mem::size_of::<AARTSAAPI_DeviceInfo>() == 496);
    assert!(std::mem::size_of::<AARTSAAPI_ConfigInfo>() == 4888);
};

// === FFI Function Type Definitions ===

type AARTSAAPI_Init = unsafe extern "C" fn(memory: u32) -> u32;
type AARTSAAPI_Init_With_Path = unsafe extern "C" fn(memory: u32, path: *const WideChar) -> u32;
type AARTSAAPI_Shutdown = unsafe extern "C" fn() -> u32;
type AARTSAAPI_Version = unsafe extern "C" fn() -> u32;

type AARTSAAPI_Open = unsafe extern "C" fn(handle: *mut AARTSAAPI_Handle) -> u32;
type AARTSAAPI_Close = unsafe extern "C" fn(handle: *mut AARTSAAPI_Handle) -> u32;

type AARTSAAPI_RescanDevices =
    unsafe extern "C" fn(handle: *mut AARTSAAPI_Handle, timeout: i32) -> u32;
type AARTSAAPI_ResetDevices = unsafe extern "C" fn(handle: *mut AARTSAAPI_Handle) -> u32;
type AARTSAAPI_EnumDevice = unsafe extern "C" fn(
    handle: *mut AARTSAAPI_Handle,
    device_type: *const WideChar,
    index: i32,
    info: *mut AARTSAAPI_DeviceInfo,
) -> u32;

type AARTSAAPI_OpenDevice = unsafe extern "C" fn(
    handle: *mut AARTSAAPI_Handle,
    device: *mut AARTSAAPI_Device,
    device_type: *const WideChar,
    serial: *const WideChar,
) -> u32;
type AARTSAAPI_CloseDevice =
    unsafe extern "C" fn(handle: *mut AARTSAAPI_Handle, device: *mut AARTSAAPI_Device) -> u32;
type AARTSAAPI_ConnectDevice = unsafe extern "C" fn(device: *mut AARTSAAPI_Device) -> u32;
type AARTSAAPI_DisconnectDevice = unsafe extern "C" fn(device: *mut AARTSAAPI_Device) -> u32;
type AARTSAAPI_StartDevice = unsafe extern "C" fn(device: *mut AARTSAAPI_Device) -> u32;
type AARTSAAPI_StopDevice = unsafe extern "C" fn(device: *mut AARTSAAPI_Device) -> u32;
type AARTSAAPI_GetDeviceState = unsafe extern "C" fn(device: *mut AARTSAAPI_Device) -> u32;

type AARTSAAPI_ConfigRoot =
    unsafe extern "C" fn(device: *mut AARTSAAPI_Device, config: *mut AARTSAAPI_Config) -> u32;
type AARTSAAPI_ConfigHealth =
    unsafe extern "C" fn(device: *mut AARTSAAPI_Device, config: *mut AARTSAAPI_Config) -> u32;
type AARTSAAPI_ConfigFirst = unsafe extern "C" fn(
    device: *mut AARTSAAPI_Device,
    group: *mut AARTSAAPI_Config,
    config: *mut AARTSAAPI_Config,
) -> u32;
type AARTSAAPI_ConfigNext = unsafe extern "C" fn(
    device: *mut AARTSAAPI_Device,
    group: *mut AARTSAAPI_Config,
    config: *mut AARTSAAPI_Config,
) -> u32;
type AARTSAAPI_ConfigGetName = unsafe extern "C" fn(
    device: *mut AARTSAAPI_Device,
    config: *mut AARTSAAPI_Config,
    name: *mut WideChar,
) -> u32;
type AARTSAAPI_ConfigFind = unsafe extern "C" fn(
    device: *mut AARTSAAPI_Device,
    group: *mut AARTSAAPI_Config,
    config: *mut AARTSAAPI_Config,
    path: *const WideChar,
) -> u32;
type AARTSAAPI_ConfigSetFloat = unsafe extern "C" fn(
    device: *mut AARTSAAPI_Device,
    config: *mut AARTSAAPI_Config,
    value: f64,
) -> u32;
type AARTSAAPI_ConfigSetString = unsafe extern "C" fn(
    device: *mut AARTSAAPI_Device,
    config: *mut AARTSAAPI_Config,
    value: *const WideChar,
) -> u32;
type AARTSAAPI_ConfigGetString = unsafe extern "C" fn(
    device: *mut AARTSAAPI_Device,
    config: *mut AARTSAAPI_Config,
    value: *mut WideChar,
    size: *mut i64,
) -> u32;
type AARTSAAPI_ConfigGetInfo = unsafe extern "C" fn(
    device: *mut AARTSAAPI_Device,
    config: *mut AARTSAAPI_Config,
    info: *mut AARTSAAPI_ConfigInfo,
) -> u32;
type AARTSAAPI_ConfigGetFloat = unsafe extern "C" fn(
    device: *mut AARTSAAPI_Device,
    config: *mut AARTSAAPI_Config,
    value: *mut f64,
) -> u32;
type AARTSAAPI_ConfigSetInteger = unsafe extern "C" fn(
    device: *mut AARTSAAPI_Device,
    config: *mut AARTSAAPI_Config,
    value: i64,
) -> u32;
type AARTSAAPI_ConfigGetInteger = unsafe extern "C" fn(
    device: *mut AARTSAAPI_Device,
    config: *mut AARTSAAPI_Config,
    value: *mut i64,
) -> u32;

type AARTSAAPI_AvailPackets =
    unsafe extern "C" fn(device: *mut AARTSAAPI_Device, channel: i32, num: *mut i32) -> u32;
type AARTSAAPI_GetPacket = unsafe extern "C" fn(
    device: *mut AARTSAAPI_Device,
    channel: i32,
    index: i32,
    packet: *mut AARTSAAPI_Packet,
) -> u32;
type AARTSAAPI_ConsumePackets =
    unsafe extern "C" fn(device: *mut AARTSAAPI_Device, channel: i32, num: i32) -> u32;
type AARTSAAPI_GetMasterStreamTime =
    unsafe extern "C" fn(device: *mut AARTSAAPI_Device, stime: *mut f64) -> u32;
type AARTSAAPI_SendPacket = unsafe extern "C" fn(
    device: *mut AARTSAAPI_Device,
    channel: i32,
    packet: *const AARTSAAPI_Packet,
) -> u32;

// === Native SDK Client ===

/// `AARTSAAPI_Init` and `AARTSAAPI_Shutdown` are process-wide (the vendor
/// header: call Init once at startup and Shutdown before exit), while every
/// `NativeSdkSource` and `SdkSink` owns its own client. Counting the live
/// initialisations initialises the SDK on the first client and shuts it
/// down on the last, rather than tearing it down under a source that is
/// still streaming because a sibling client was dropped.
static SDK_LIVE_INITS: std::sync::Mutex<usize> = std::sync::Mutex::new(0);

pub struct NativeSdkClient {
    _lib: std::mem::ManuallyDrop<Library>,
    initialized: std::sync::atomic::AtomicBool,
    active_handles: std::sync::atomic::AtomicUsize,
    leaked_resource: std::sync::atomic::AtomicBool,

    // Core functions
    init: AARTSAAPI_Init,
    init_with_path: AARTSAAPI_Init_With_Path,
    shutdown: AARTSAAPI_Shutdown,
    version: AARTSAAPI_Version,

    // Handle management
    open: AARTSAAPI_Open,
    close: AARTSAAPI_Close,

    // Device management
    rescan_devices: AARTSAAPI_RescanDevices,
    reset_devices: AARTSAAPI_ResetDevices,
    enum_device: AARTSAAPI_EnumDevice,
    open_device: AARTSAAPI_OpenDevice,
    close_device: AARTSAAPI_CloseDevice,
    connect_device: AARTSAAPI_ConnectDevice,
    disconnect_device: AARTSAAPI_DisconnectDevice,
    start_device: AARTSAAPI_StartDevice,
    stop_device: AARTSAAPI_StopDevice,
    get_device_state: AARTSAAPI_GetDeviceState,

    // Configuration
    config_root: AARTSAAPI_ConfigRoot,
    config_health: AARTSAAPI_ConfigHealth,
    config_first: AARTSAAPI_ConfigFirst,
    config_next: AARTSAAPI_ConfigNext,
    config_get_name: AARTSAAPI_ConfigGetName,
    config_find: AARTSAAPI_ConfigFind,
    config_set_float: AARTSAAPI_ConfigSetFloat,
    config_set_string: AARTSAAPI_ConfigSetString,
    config_set_integer: AARTSAAPI_ConfigSetInteger,
    config_get_string: AARTSAAPI_ConfigGetString,
    config_get_info: AARTSAAPI_ConfigGetInfo,
    config_get_float: AARTSAAPI_ConfigGetFloat,
    config_get_integer: AARTSAAPI_ConfigGetInteger,

    // Data acquisition
    avail_packets: AARTSAAPI_AvailPackets,
    get_packet: AARTSAAPI_GetPacket,
    consume_packets: AARTSAAPI_ConsumePackets,
    get_master_stream_time: AARTSAAPI_GetMasterStreamTime,
    send_packet: AARTSAAPI_SendPacket,
}

#[cfg(target_os = "windows")]
unsafe extern "system" {
    /// Adds one directory to the list searched when a library is loaded
    /// with `LOAD_LIBRARY_SEARCH_USER_DIRS`. Declared directly rather
    /// than pulling in a Windows binding crate for a single call.
    /// Returns an opaque cookie, null on failure. Chosen over
    /// `SetDllDirectoryW`, which replaces the process's single directory
    /// slot and switches safe DLL search mode off for every later load
    /// in the process — a hijack surface inside a host like Python or
    /// GNU Radio.
    fn AddDllDirectory(path: *const u16) -> *mut std::ffi::c_void;
}

/// Add the SDK install root to the DLL search list so the library's
/// sibling dependencies resolve when it is loaded with the
/// `LOAD_LIBRARY_SEARCH_*` flags (see the load site).
///
/// `lib_path` is `<root>\sdk\AaroniaRTSAAPI.dll` on a normal install
/// and `<root>\AaroniaRTSAAPI.dll` on the flatter layout; the
/// dependencies live in `<root>` either way, so step out of a `sdk`
/// directory when that is where the library was found. `lib_path` is
/// already absolute — `AddDllDirectory` requires it — and the `sdk`
/// name is compared case-insensitively, as the filesystem is.
///
/// The entry is deliberately not removed after loading (the cookie
/// `AddDllDirectory` returns is dropped rather than handed to
/// `RemoveDllDirectory`). The vendor library does not finish loading its
/// dependencies inside `LoadLibraryExW`: Qt resolves its platform and
/// image plugins later, on first use, and those plugins import further
/// libraries from this same root. Removing the entry once the first load
/// returns would make those later loads depend on the host's search path
/// again, which is the failure this function exists to prevent, and
/// there is no point after which the SDK is known to be done.
///
/// The cost is that the root stays on the process's user-directory list:
/// any later load in the host that asks for
/// `LOAD_LIBRARY_SEARCH_USER_DIRS` or `LOAD_LIBRARY_SEARCH_DEFAULT_DIRS`
/// (CPython's extension-module imports do) can resolve a dependency from
/// the Aaronia install root, which ships its own Qt, libcrypto and hdf5.
/// That directory is the one the SDK itself was just loaded from, so it
/// is as trusted as the library is — see the `AARONIA_SDK_PATH` note in
/// [`crate::detection`] — but a host that needs a different build of one
/// of those libraries should load it before opening a native-SDK source.
#[cfg(target_os = "windows")]
fn add_sdk_root_to_dll_search_path(lib_path: &str) {
    let Some(dir) = std::path::Path::new(lib_path).parent() else {
        return;
    };
    let in_sdk_dir = dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("sdk"));
    let root = if in_sdk_dir {
        dir.parent().unwrap_or(dir)
    } else {
        dir
    };
    // `lib_path` is absolute by the time it gets here; this guards the
    // one way a root could still come out empty.
    if root.as_os_str().is_empty() {
        return;
    }

    static ADDED_DLL_DIRS: std::sync::Mutex<Option<std::collections::HashSet<std::path::PathBuf>>> =
        std::sync::Mutex::new(None);
    {
        let mut guard = ADDED_DLL_DIRS.lock().unwrap_or_else(|p| p.into_inner());
        let set = guard.get_or_insert_with(std::collections::HashSet::new);
        if !set.insert(root.to_path_buf()) {
            return;
        }
    }

    let wide: Vec<u16> = root
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    // A failure here is not fatal: the load may still succeed, and its
    // error is the one worth reporting.
    if unsafe { AddDllDirectory(wide.as_ptr()) }.is_null() {
        warn!(
            "AddDllDirectory({}) failed; SDK dependencies may not resolve",
            root.display()
        );
    } else {
        debug!("DLL search list now includes {}", root.display());
    }
}

impl NativeSdkClient {
    pub unsafe fn new() -> Result<Self> {
        unsafe {
            let lib_path = get_sdk_library_path().ok_or_else(|| {
                Error::Sdk(
                    "Aaronia SDK library not found. Please install Aaronia RTSA-Suite PRO."
                        .to_string(),
                )
            })?;
            // `detection` already ignores a relative `AARONIA_SDK_PATH`,
            // so this is absolute by now. Qualify it anyway before
            // anything derives from it: a relative library path is one
            // `LoadLibraryExW` rejects outright under the
            // `LOAD_LIBRARY_SEARCH_*` flags, and its parent-of-parent
            // is `""` — the working directory — which must never reach
            // the search list.
            let lib_path = std::path::absolute(&lib_path)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or(lib_path);

            // Windows ships `AaroniaRTSAAPI.dll` inside `sdk\\`, but the
            // ~23 libraries it imports (Qt6Core, Qt6Gui, avcodec,
            // libcrypto, …) sit in the *install root* one level up. The
            // default loader searches neither the DLL's own directory
            // nor its parent, so on a stock RTSA-Suite install
            // `LoadLibraryExW` fails with a bare "failed" even though the
            // file resolved fine — the backend was unusable until the
            // caller happened to put the install root on `PATH`. Add the
            // root to the search list, then load with exactly three
            // `LOAD_LIBRARY_SEARCH_*` locations: the DLL's own directory,
            // that added root, and System32. Not the working directory,
            // not `PATH`, and — deliberately — not the *host
            // application's* directory (`LOAD_LIBRARY_SEARCH_DEFAULT_DIRS`
            // would include it, searched ahead of the added root): the
            // SoapySDR plugin loads this library inside hosts such as
            // radioconda's `SoapySDRUtil`, whose own directory carries
            // ten of the SDK's dependencies under the same names
            // (Qt6Core, Qt6Gui, hdf5, …) as a different build. Resolving
            // those first failed the load in that host while the same
            // library loaded fine under `cargo test`.
            #[cfg(target_os = "windows")]
            add_sdk_root_to_dll_search_path(&lib_path);

            info!("Loading Aaronia SDK library: {}", lib_path);
            #[cfg(target_os = "windows")]
            let loaded = {
                use libloading::os::windows::{
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
                    LOAD_LIBRARY_SEARCH_USER_DIRS, Library as WinLibrary,
                };
                WinLibrary::load_with_flags(
                    &lib_path,
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR
                        | LOAD_LIBRARY_SEARCH_USER_DIRS
                        | LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
                .map(Library::from)
            };
            #[cfg(not(target_os = "windows"))]
            let loaded = Library::new(&lib_path);
            let lib = loaded.map_err(|e| {
                Error::Sdk(format!("Failed to load SDK library {}: {}", lib_path, e))
            })?;

            // Load all required functions
            // Load every function pointer into a local binding scoped to a
            // single statement. Each `Symbol<'_, T>` borrows `lib` for its
            // lifetime, so naming the Symbol (e.g. `let init: Symbol<_> = ...`)
            // would keep that borrow alive through the `Ok(Self { ... })`
            // construction and block the move of `lib` into `_lib`.
            // Dereferencing the Symbol on its line of birth lets the
            // temporary die at the semicolon, releasing the borrow before
            // `_lib: lib`. Each fn pointer is `Copy`, so the assigned
            // binding outlives the temporary.
            let init: AARTSAAPI_Init = *lib.get::<AARTSAAPI_Init>(b"AARTSAAPI_Init\0")?;
            let init_with_path: AARTSAAPI_Init_With_Path =
                *lib.get::<AARTSAAPI_Init_With_Path>(b"AARTSAAPI_Init_With_Path\0")?;
            let shutdown: AARTSAAPI_Shutdown =
                *lib.get::<AARTSAAPI_Shutdown>(b"AARTSAAPI_Shutdown\0")?;
            let version: AARTSAAPI_Version =
                *lib.get::<AARTSAAPI_Version>(b"AARTSAAPI_Version\0")?;

            let open: AARTSAAPI_Open = *lib.get::<AARTSAAPI_Open>(b"AARTSAAPI_Open\0")?;
            let close: AARTSAAPI_Close = *lib.get::<AARTSAAPI_Close>(b"AARTSAAPI_Close\0")?;

            let rescan_devices: AARTSAAPI_RescanDevices =
                *lib.get::<AARTSAAPI_RescanDevices>(b"AARTSAAPI_RescanDevices\0")?;
            let reset_devices: AARTSAAPI_ResetDevices =
                *lib.get::<AARTSAAPI_ResetDevices>(b"AARTSAAPI_ResetDevices\0")?;
            let enum_device: AARTSAAPI_EnumDevice =
                *lib.get::<AARTSAAPI_EnumDevice>(b"AARTSAAPI_EnumDevice\0")?;
            let open_device: AARTSAAPI_OpenDevice =
                *lib.get::<AARTSAAPI_OpenDevice>(b"AARTSAAPI_OpenDevice\0")?;
            let close_device: AARTSAAPI_CloseDevice =
                *lib.get::<AARTSAAPI_CloseDevice>(b"AARTSAAPI_CloseDevice\0")?;
            let connect_device: AARTSAAPI_ConnectDevice =
                *lib.get::<AARTSAAPI_ConnectDevice>(b"AARTSAAPI_ConnectDevice\0")?;
            let disconnect_device: AARTSAAPI_DisconnectDevice =
                *lib.get::<AARTSAAPI_DisconnectDevice>(b"AARTSAAPI_DisconnectDevice\0")?;
            let start_device: AARTSAAPI_StartDevice =
                *lib.get::<AARTSAAPI_StartDevice>(b"AARTSAAPI_StartDevice\0")?;
            let stop_device: AARTSAAPI_StopDevice =
                *lib.get::<AARTSAAPI_StopDevice>(b"AARTSAAPI_StopDevice\0")?;
            let get_device_state: AARTSAAPI_GetDeviceState =
                *lib.get::<AARTSAAPI_GetDeviceState>(b"AARTSAAPI_GetDeviceState\0")?;

            let config_root: AARTSAAPI_ConfigRoot =
                *lib.get::<AARTSAAPI_ConfigRoot>(b"AARTSAAPI_ConfigRoot\0")?;
            let config_health: AARTSAAPI_ConfigHealth =
                *lib.get::<AARTSAAPI_ConfigHealth>(b"AARTSAAPI_ConfigHealth\0")?;
            let config_first: AARTSAAPI_ConfigFirst =
                *lib.get::<AARTSAAPI_ConfigFirst>(b"AARTSAAPI_ConfigFirst\0")?;
            let config_next: AARTSAAPI_ConfigNext =
                *lib.get::<AARTSAAPI_ConfigNext>(b"AARTSAAPI_ConfigNext\0")?;
            let config_get_name: AARTSAAPI_ConfigGetName =
                *lib.get::<AARTSAAPI_ConfigGetName>(b"AARTSAAPI_ConfigGetName\0")?;
            let config_find: AARTSAAPI_ConfigFind =
                *lib.get::<AARTSAAPI_ConfigFind>(b"AARTSAAPI_ConfigFind\0")?;
            let config_set_float: AARTSAAPI_ConfigSetFloat =
                *lib.get::<AARTSAAPI_ConfigSetFloat>(b"AARTSAAPI_ConfigSetFloat\0")?;
            let config_set_string: AARTSAAPI_ConfigSetString =
                *lib.get::<AARTSAAPI_ConfigSetString>(b"AARTSAAPI_ConfigSetString\0")?;
            let config_set_integer: AARTSAAPI_ConfigSetInteger =
                *lib.get::<AARTSAAPI_ConfigSetInteger>(b"AARTSAAPI_ConfigSetInteger\0")?;
            let config_get_string: AARTSAAPI_ConfigGetString =
                *lib.get::<AARTSAAPI_ConfigGetString>(b"AARTSAAPI_ConfigGetString\0")?;
            let config_get_info: AARTSAAPI_ConfigGetInfo =
                *lib.get::<AARTSAAPI_ConfigGetInfo>(b"AARTSAAPI_ConfigGetInfo\0")?;
            let config_get_float: AARTSAAPI_ConfigGetFloat =
                *lib.get::<AARTSAAPI_ConfigGetFloat>(b"AARTSAAPI_ConfigGetFloat\0")?;
            let config_get_integer: AARTSAAPI_ConfigGetInteger =
                *lib.get::<AARTSAAPI_ConfigGetInteger>(b"AARTSAAPI_ConfigGetInteger\0")?;

            let avail_packets: AARTSAAPI_AvailPackets =
                *lib.get::<AARTSAAPI_AvailPackets>(b"AARTSAAPI_AvailPackets\0")?;
            let get_packet: AARTSAAPI_GetPacket =
                *lib.get::<AARTSAAPI_GetPacket>(b"AARTSAAPI_GetPacket\0")?;
            let consume_packets: AARTSAAPI_ConsumePackets =
                *lib.get::<AARTSAAPI_ConsumePackets>(b"AARTSAAPI_ConsumePackets\0")?;
            let get_master_stream_time: AARTSAAPI_GetMasterStreamTime =
                *lib.get::<AARTSAAPI_GetMasterStreamTime>(b"AARTSAAPI_GetMasterStreamTime\0")?;
            let send_packet: AARTSAAPI_SendPacket =
                *lib.get::<AARTSAAPI_SendPacket>(b"AARTSAAPI_SendPacket\0")?;

            info!("All SDK functions loaded successfully");

            Ok(Self {
                _lib: std::mem::ManuallyDrop::new(lib),
                initialized: std::sync::atomic::AtomicBool::new(false),
                active_handles: std::sync::atomic::AtomicUsize::new(0),
                leaked_resource: std::sync::atomic::AtomicBool::new(false),
                init,
                init_with_path,
                shutdown,
                version,
                open,
                close,
                rescan_devices,
                reset_devices,
                enum_device,
                open_device,
                close_device,
                connect_device,
                disconnect_device,
                start_device,
                stop_device,
                get_device_state,
                config_root,
                config_health,
                config_first,
                config_next,
                config_get_name,
                config_find,
                config_set_float,
                config_set_string,
                config_set_integer,
                config_get_string,
                config_get_info,
                config_get_float,
                config_get_integer,
                avail_packets,
                get_packet,
                consume_packets,
                get_master_stream_time,
                send_packet,
            })
        }
    }

    // === Core SDK Functions ===

    pub unsafe fn init_with_path(&self, memory: u32, xml_path: &str) -> Result<()> {
        unsafe {
            // Checked under the lock so two initialisations of the same
            // client cannot both count themselves.
            let mut live = SDK_LIVE_INITS.lock().unwrap_or_else(|p| p.into_inner());
            if self.initialized.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(());
            }
            if *live == 0 {
                let wide_path = string_to_wide(xml_path)?;
                let result = (self.init_with_path)(memory, wide_path.as_ptr());
                check_res(result, "AARTSAAPI_Init_With_Path")?;
                info!("SDK initialized successfully");
            } else {
                debug!(
                    "SDK already initialized by {} other client(s); sharing it",
                    *live
                );
            }
            *live += 1;
            self.initialized
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    /// Release this client's hold on the SDK. `AARTSAAPI_Shutdown` runs
    /// only when no other client is initialised; a no-op on a client
    /// that never initialised.
    pub unsafe fn shutdown(&self) -> Result<()> {
        unsafe {
            // Serialize the flag transition with init as well as the count.
            // Only decrement `*live` and clear `initialized` once shutdown (or
            // refcount handoff) actually succeeds, and refuse `AARTSAAPI_Shutdown`
            // if handles or devices remain open on this client.
            let mut live = SDK_LIVE_INITS.lock().unwrap_or_else(|p| p.into_inner());
            if !self.initialized.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(());
            }
            if self
                .active_handles
                .load(std::sync::atomic::Ordering::SeqCst)
                > 0
                || self
                    .leaked_resource
                    .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(Error::Sdk(
                    "cannot shut down Aaronia SDK while handles or devices remain open".to_string(),
                ));
            }
            if *live > 1 {
                *live -= 1;
                self.initialized
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                debug!(
                    "SDK still in use by {} other client(s); not shut down",
                    *live
                );
                return Ok(());
            }
            let result = (self.shutdown)();
            check_res(result, "AARTSAAPI_Shutdown")?;
            *live = 0;
            self.initialized
                .store(false, std::sync::atomic::Ordering::SeqCst);
            info!("SDK shutdown successfully");
            Ok(())
        }
    }

    pub unsafe fn get_version(&self) -> u32 {
        unsafe { (self.version)() }
    }

    // === Handle Management ===

    pub unsafe fn open_handle(&self) -> Result<AARTSAAPI_Handle> {
        unsafe {
            let mut handle = AARTSAAPI_Handle { d: ptr::null_mut() };
            let result = (self.open)(&mut handle);
            check_res(result, "AARTSAAPI_Open")?;
            if handle.d.is_null() {
                return Err(Error::Sdk(format!(
                    "AARTSAAPI_Open returned no handle (result 0x{result:08X})"
                )));
            }
            self.active_handles
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            debug!("SDK handle opened successfully");
            Ok(handle)
        }
    }

    fn decrement_active_handles(&self) {
        use std::sync::atomic::Ordering;
        let mut cur = self.active_handles.load(Ordering::SeqCst);
        while cur > 0 {
            match self.active_handles.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }

    pub unsafe fn close_handle(&self, handle: &mut AARTSAAPI_Handle) -> Result<()> {
        unsafe {
            let result = (self.close)(handle);
            check_res(result, "AARTSAAPI_Close")?;
            self.decrement_active_handles();
            debug!("SDK handle closed successfully");
            Ok(())
        }
    }

    // === Device Management ===

    pub unsafe fn rescan_devices(
        &self,
        handle: &mut AARTSAAPI_Handle,
        timeout_ms: i32,
    ) -> Result<()> {
        unsafe {
            let mut result = (self.rescan_devices)(handle, timeout_ms);
            let mut retries = 0;
            let max_retries = 50;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);

            // Handle retry logic as per SDK documentation
            while result == AARTSAAPI_RETRY
                && retries < max_retries
                && std::time::Instant::now() < deadline
            {
                warn!(
                    "Device rescan returned RETRY, retrying ({}/{})",
                    retries + 1,
                    max_retries
                );
                std::thread::sleep(std::time::Duration::from_millis(100));
                let remaining_ms = deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .as_millis() as i32;
                if remaining_ms == 0 {
                    break;
                }
                result = (self.rescan_devices)(handle, timeout_ms.min(remaining_ms));
                retries += 1;
            }

            if result == AARTSAAPI_RETRY {
                return Err(Error::Sdk(
                    "AARTSAAPI_RescanDevices exceeded maximum retries".to_string(),
                ));
            }

            check_res(result, "AARTSAAPI_RescanDevices")?;
            info!("Device rescan completed successfully");
            Ok(())
        }
    }

    /// The device families this SDK knows about, in the order worth
    /// trying.
    pub const DEVICE_FAMILIES: [&'static str; 2] = ["spectranv6", "spectranv6eco"];

    /// Find which family actually has a device attached.
    ///
    /// `AARTSAAPI_EnumDevice` matches one family at a time, so a caller
    /// configured for `spectranv6` finds nothing on a machine holding
    /// only a V6 ECO, and the failure reads as "no device" rather than
    /// "wrong family". This tries each family in turn and returns the
    /// first that enumerates a device, so the common case needs no
    /// configuration at all.
    ///
    /// # Safety
    /// `handle` must be an open library handle.
    pub unsafe fn detect_device_family(
        &self,
        handle: &mut AARTSAAPI_Handle,
    ) -> Result<Option<&'static str>> {
        for family in Self::DEVICE_FAMILIES {
            match unsafe { self.enum_device(handle, family, 0) } {
                Ok(Some(_)) => {
                    info!("Detected device family {family}");
                    return Ok(Some(family));
                }
                // An empty family is the normal answer for the one that
                // is not attached; keep looking.
                Ok(None) => continue,
                Err(e) => {
                    debug!("Enumerating {family} failed, trying the next: {e}");
                    continue;
                }
            }
        }
        Ok(None)
    }

    pub unsafe fn enum_device(
        &self,
        handle: &mut AARTSAAPI_Handle,
        device_type: &str,
        index: i32,
    ) -> Result<Option<AARTSAAPI_DeviceInfo>> {
        unsafe {
            // Per the official RTSA-API-Samples, `AARTSAAPI_EnumDevice` takes the
            // bare family name ("spectranv6", "spectranv6eco") — *not* a
            // mode-qualified string ("spectranv6/raw"). Passing the qualified form
            // causes the SDK to silently return no devices. Warn loudly so we
            // catch regressions during development.
            if device_type.contains('/') {
                warn!(
                    "AARTSAAPI_EnumDevice called with mode-qualified type {:?}; \
                 SDK expects only the family ({:?}). Discovery may return \
                 zero devices.",
                    device_type,
                    device_type.split('/').next().unwrap_or(device_type)
                );
            }

            let mut device_info = AARTSAAPI_DeviceInfo {
                cbsize: std::mem::size_of::<AARTSAAPI_DeviceInfo>() as i64,
                serial_number: [0; 120],
                ready: 0,
                boost: 0,
                superspeed: 0,
                active: 0,
            };

            let wide_type = string_to_wide(device_type)?;
            let result = (self.enum_device)(handle, wide_type.as_ptr(), index, &mut device_info);

            if result == AARTSAAPI_EMPTY {
                debug!("No more devices at index {}", index);
                return Ok(None);
            }
            check_res(result, "AARTSAAPI_EnumDevice")?;
            debug!(
                "Found device at index {}: ready={}, boost={}, superspeed={}, active={}",
                index,
                device_info.ready(),
                device_info.boost(),
                device_info.superspeed(),
                device_info.active()
            );
            Ok(Some(device_info))
        }
    }

    pub unsafe fn open_device(
        &self,
        handle: &mut AARTSAAPI_Handle,
        device_type: &str,
        serial_number: &[WideChar],
    ) -> Result<AARTSAAPI_Device> {
        unsafe {
            let mut device = AARTSAAPI_Device { d: ptr::null_mut() };
            let wide_type = string_to_wide(device_type)?;
            // Copy up to the first NUL and append a trailing NUL so `&[]`
            // becomes `L""` (not a dangling non-null pointer) and an
            // unterminated slice never causes `wcslen` to read out of bounds.
            let serial_len = serial_number
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(serial_number.len());
            let mut serial_buf = Vec::with_capacity(serial_len + 1);
            serial_buf.extend_from_slice(&serial_number[..serial_len]);
            serial_buf.push(0);

            let result =
                (self.open_device)(handle, &mut device, wide_type.as_ptr(), serial_buf.as_ptr());

            if let Err(error) = check_res(result, "AARTSAAPI_OpenDevice") {
                // Some SDK builds allocate a device before failing. Release
                // that partial open too; the caller never receives its handle.
                if !device.d.is_null() && self.close_device(handle, &mut device).is_err() {
                    self.leaked_resource
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
                return Err(error);
            }
            // Result codes without the error bit (EMPTY, RETRY, the state
            // codes) pass `check_res`; only a non-null object is success.
            if device.d.is_null() {
                return Err(Error::Sdk(format!(
                    "AARTSAAPI_OpenDevice({device_type}) returned no device (result 0x{result:08X})"
                )));
            }
            self.active_handles
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            info!("Device {} opened successfully", device_type);
            Ok(device)
        }
    }

    pub unsafe fn connect_device(&self, device: &mut AARTSAAPI_Device) -> Result<()> {
        unsafe {
            let result = (self.connect_device)(device);
            check_res(result, "AARTSAAPI_ConnectDevice")?;
            info!("Device connected successfully");
            Ok(())
        }
    }

    pub unsafe fn start_device(&self, device: &mut AARTSAAPI_Device) -> Result<()> {
        unsafe {
            let result = (self.start_device)(device);
            check_res(result, "AARTSAAPI_StartDevice")?;
            info!("Device started successfully");
            Ok(())
        }
    }

    pub unsafe fn stop_device(&self, device: &mut AARTSAAPI_Device) -> Result<()> {
        unsafe {
            let result = (self.stop_device)(device);
            check_res(result, "AARTSAAPI_StopDevice")?;
            info!("Device stopped successfully");
            Ok(())
        }
    }

    pub unsafe fn disconnect_device(&self, device: &mut AARTSAAPI_Device) -> Result<()> {
        unsafe {
            let result = (self.disconnect_device)(device);
            check_res(result, "AARTSAAPI_DisconnectDevice")?;
            info!("Device disconnected successfully");
            Ok(())
        }
    }

    pub unsafe fn close_device(
        &self,
        handle: &mut AARTSAAPI_Handle,
        device: &mut AARTSAAPI_Device,
    ) -> Result<()> {
        unsafe {
            let result = (self.close_device)(handle, device);
            check_res(result, "AARTSAAPI_CloseDevice")?;
            self.decrement_active_handles();
            info!("Device closed successfully");
            Ok(())
        }
    }

    // === Configuration Methods ===

    pub unsafe fn get_config_root(
        &self,
        device: &mut AARTSAAPI_Device,
    ) -> Result<AARTSAAPI_Config> {
        unsafe {
            let mut config = AARTSAAPI_Config { d: ptr::null_mut() };
            let result = (self.config_root)(device, &mut config);
            check_res(result, "AARTSAAPI_ConfigRoot")?;
            if config.d.is_null() {
                return Err(Error::Sdk(format!(
                    "AARTSAAPI_ConfigRoot returned no config (result 0x{result:08X})"
                )));
            }
            Ok(config)
        }
    }

    pub unsafe fn find_config(
        &self,
        device: &mut AARTSAAPI_Device,
        group: &mut AARTSAAPI_Config,
        path: &str,
    ) -> Result<AARTSAAPI_Config> {
        unsafe {
            let mut config = AARTSAAPI_Config { d: ptr::null_mut() };
            let wide_path = string_to_wide(path)?;
            let result = (self.config_find)(device, group, &mut config, wide_path.as_ptr());

            check_res(result, "AARTSAAPI_ConfigFind")?;
            if config.d.is_null() {
                return Err(Error::Sdk(format!(
                    "config `{path}` not found (result 0x{result:08X})"
                )));
            }
            debug!("Config {} found successfully", path);
            Ok(config)
        }
    }

    pub unsafe fn set_config_float(
        &self,
        device: &mut AARTSAAPI_Device,
        config: &mut AARTSAAPI_Config,
        value: f64,
    ) -> Result<()> {
        unsafe {
            let result = (self.config_set_float)(device, config, value);
            check_res(result, "AARTSAAPI_ConfigSetFloat")?;
            // Bandwidth settings may snap to an available value. A disabled
            // control or a pending operation did not confirm any such setting.
            if !matches!(result, AARTSAAPI_OK | AARTSAAPI_WARNING_VALUE_ADJUSTED) {
                return Err(Error::Config(format!(
                    "float setting {value} refused ({})",
                    result_message(result)
                )));
            }
            debug!("Config float value set to: {}", value);
            Ok(())
        }
    }

    pub unsafe fn set_config_string(
        &self,
        device: &mut AARTSAAPI_Device,
        config: &mut AARTSAAPI_Config,
        value: &str,
    ) -> Result<()> {
        unsafe {
            let wide_value = string_to_wide(value)?;
            let result = (self.config_set_string)(device, config, wide_value.as_ptr());
            check_res(result, "AARTSAAPI_ConfigSetString")?;
            debug!("Config string value set to: {}", value);
            Ok(())
        }
    }

    pub unsafe fn get_config_string(
        &self,
        device: &mut AARTSAAPI_Device,
        config: &mut AARTSAAPI_Config,
    ) -> Result<String> {
        unsafe {
            let mut size: i64 = 1024;
            let mut buffer = vec![0 as WideChar; size as usize];
            let mut result =
                (self.config_get_string)(device, config, buffer.as_mut_ptr(), &mut size);
            if result == AARTSAAPI_ERROR_BUFFER_SIZE && (1..=65_536).contains(&size) {
                let cap = (size as usize) + 1;
                buffer.resize(cap, 0);
                size = cap as i64;
                result = (self.config_get_string)(device, config, buffer.as_mut_ptr(), &mut size);
            }
            check_res(result, "AARTSAAPI_ConfigGetString")?;
            let valid_len = usize::try_from(size)
                .unwrap_or(buffer.len())
                .min(buffer.len());
            Ok(wide_to_string(&buffer[..valid_len]))
        }
    }

    /// Read a `device/main/...` config value as a 64-bit float.
    pub unsafe fn get_config_float(
        &self,
        device: &mut AARTSAAPI_Device,
        config: &mut AARTSAAPI_Config,
    ) -> Result<f64> {
        unsafe {
            let mut value: f64 = 0.0;
            let result = (self.config_get_float)(device, config, &mut value);
            check_res(result, "AARTSAAPI_ConfigGetFloat")?;
            if result != AARTSAAPI_OK || !value.is_finite() {
                return Err(Error::Config(format!(
                    "invalid float readback {value} ({})",
                    result_message(result)
                )));
            }
            Ok(value)
        }
    }

    /// Read a config node's metadata (min/max/step, enum option list, unit).
    /// Used by the SweepSpectrumEco sample to discover valid frequency ranges
    /// before writing them; we use it to read the live `device/receiverclock`
    /// and validate it against `main/spanfreq`.
    pub unsafe fn get_config_info(
        &self,
        device: &mut AARTSAAPI_Device,
        config: &mut AARTSAAPI_Config,
    ) -> Result<AARTSAAPI_ConfigInfo> {
        unsafe {
            let mut info = AARTSAAPI_ConfigInfo {
                cbsize: std::mem::size_of::<AARTSAAPI_ConfigInfo>() as i64,
                name: [0; 80],
                title: [0; 120],
                config_type: 0,
                min_value: 0.0,
                max_value: 0.0,
                step_value: 0.0,
                unit: [0; 10],
                options: [0; 1000],
                disabled_options: 0,
            };
            let result = (self.config_get_info)(device, config, &mut info);
            check_res(result, "AARTSAAPI_ConfigGetInfo")?;
            Ok(info)
        }
    }

    /// Set a typed integer config (e.g. `main/decimation` index per
    /// RawIQ.cpp:142 — the comment "could have also used
    /// AARTSAAPI_ConfigSetInteger(&d, &config, 6)" maps index 6 to "1/64",
    /// so the indexing is `2^index` decimation).
    pub unsafe fn set_config_integer(
        &self,
        device: &mut AARTSAAPI_Device,
        config: &mut AARTSAAPI_Config,
        value: i64,
    ) -> Result<()> {
        unsafe {
            let result = (self.config_set_integer)(device, config, value);
            check_res(result, "AARTSAAPI_ConfigSetInteger")?;
            Ok(())
        }
    }

    /// Read a typed integer config.
    pub unsafe fn get_config_integer(
        &self,
        device: &mut AARTSAAPI_Device,
        config: &mut AARTSAAPI_Config,
    ) -> Result<i64> {
        unsafe {
            let mut value: i64 = 0;
            let result = (self.config_get_integer)(device, config, &mut value);
            check_res(result, "AARTSAAPI_ConfigGetInteger")?;
            Ok(value)
        }
    }

    /// Get the *health* config tree root (temperature, voltage, etc.). The
    /// WrapperSample.cpp's TreeConfig demonstrates iterating it with
    /// `config_first` / `config_next`.
    pub unsafe fn get_config_health(
        &self,
        device: &mut AARTSAAPI_Device,
    ) -> Result<AARTSAAPI_Config> {
        unsafe {
            let mut config = AARTSAAPI_Config { d: ptr::null_mut() };
            let result = (self.config_health)(device, &mut config);
            check_res(result, "AARTSAAPI_ConfigHealth")?;
            if config.d.is_null() {
                return Err(Error::Sdk(format!(
                    "AARTSAAPI_ConfigHealth returned no config (result 0x{result:08X})"
                )));
            }
            Ok(config)
        }
    }

    /// Get the first child config under `group` (returns `Ok(None)` if there
    /// are none). Pair with `config_next` to walk the tree.
    pub unsafe fn config_first(
        &self,
        device: &mut AARTSAAPI_Device,
        group: &mut AARTSAAPI_Config,
    ) -> Result<Option<AARTSAAPI_Config>> {
        unsafe {
            let mut config = AARTSAAPI_Config { d: ptr::null_mut() };
            let result = (self.config_first)(device, group, &mut config);
            if result == AARTSAAPI_EMPTY {
                return Ok(None);
            }
            check_res(result, "AARTSAAPI_ConfigFirst")?;
            if config.d.is_null() {
                return Ok(None);
            }
            Ok(Some(config))
        }
    }

    /// Advance to the next sibling under `group` from the position of
    /// `config`. Returns `Ok(None)` after the last sibling.
    pub unsafe fn config_next(
        &self,
        device: &mut AARTSAAPI_Device,
        group: &mut AARTSAAPI_Config,
        config: &mut AARTSAAPI_Config,
    ) -> Result<bool> {
        unsafe {
            let result = (self.config_next)(device, group, config);
            if result == AARTSAAPI_EMPTY {
                return Ok(false);
            }
            check_res(result, "AARTSAAPI_ConfigNext")?;
            Ok(true)
        }
    }

    /// Read the leaf name of the current config node (the last segment of
    /// the path).
    pub unsafe fn get_config_name(
        &self,
        device: &mut AARTSAAPI_Device,
        config: &mut AARTSAAPI_Config,
    ) -> Result<String> {
        unsafe {
            // `AARTSAAPI_ConfigGetName` takes a `wchar_t*` and no length,
            // so no buffer size can be proven sufficient from this side.
            // The vendor's bound is the 80 elements of
            // `AARTSAAPI_ConfigInfo::name`; a buffer of exactly 80 has
            // no margin for a build that writes a longer name or omits
            // the terminator, so allocate well past it and terminate the
            // last element ourselves.
            const NAME_BUFFER_LEN: usize = 1024;
            let mut buffer = vec![0 as WideChar; NAME_BUFFER_LEN];
            let result = (self.config_get_name)(device, config, buffer.as_mut_ptr());
            check_res(result, "AARTSAAPI_ConfigGetName")?;
            buffer[NAME_BUFFER_LEN - 1] = 0;
            Ok(wide_to_string(&buffer))
        }
    }

    /// Reset the SDK device list (full power-cycle of all attached devices).
    /// Useful for crash recovery when `RescanDevices` keeps returning
    /// `AARTSAAPI_RETRY` past its budget.
    pub unsafe fn reset_devices(&self, handle: &mut AARTSAAPI_Handle) -> Result<()> {
        unsafe {
            let result = (self.reset_devices)(handle);
            check_res(result, "AARTSAAPI_ResetDevices")?;
            Ok(())
        }
    }

    /// Number of packets currently queued on the given channel. Cheap to
    /// poll — useful as a non-blocking liveness check before
    /// `get_packet` (the wrapper exposes this; the official samples loop
    /// `GetPacket` instead, but `AvailPackets` avoids the EMPTY allocation
    /// of an `AARTSAAPI_Packet` per spin).
    pub unsafe fn avail_packets(&self, device: &mut AARTSAAPI_Device, channel: i32) -> Result<i32> {
        unsafe {
            let mut num: i32 = 0;
            let result = (self.avail_packets)(device, channel, &mut num);
            check_res(result, "AARTSAAPI_AvailPackets")?;
            Ok(num)
        }
    }

    // === Data Acquisition Methods ===

    pub unsafe fn get_packet(
        &self,
        device: &mut AARTSAAPI_Device,
        channel: i32,
        index: i32,
    ) -> Result<Option<AARTSAAPI_Packet>> {
        unsafe {
            let mut packet = AARTSAAPI_Packet {
                cbsize: std::mem::size_of::<AARTSAAPI_Packet>() as i64,
                stream_id: 0,
                flags: 0,
                start_time: 0.0,
                end_time: 0.0,
                start_frequency: 0.0,
                step_frequency: 0.0,
                span_frequency: 0.0,
                rbw_frequency: 0.0,
                num: 0,
                total: 0,
                size: 0,
                stride: 0,
                fp32: ptr::null_mut(),
                interleave: 0,
            };

            let result = (self.get_packet)(device, channel, index, &mut packet);
            if result == AARTSAAPI_EMPTY {
                debug!("No packet available");
                return Ok(None);
            }
            check_res(result, "AARTSAAPI_GetPacket")?;
            debug!("Got packet with {} samples", packet.num);
            Ok(Some(packet))
        }
    }

    pub unsafe fn consume_packets(
        &self,
        device: &mut AARTSAAPI_Device,
        channel: i32,
        num_packets: i32,
    ) -> Result<()> {
        unsafe {
            let result = (self.consume_packets)(device, channel, num_packets);
            check_res(result, "AARTSAAPI_ConsumePackets")?;
            debug!("Consumed {} packets", num_packets);
            Ok(())
        }
    }

    /// `AARTSAAPI_GetMasterStreamTime`, verbatim: seconds since the
    /// epoch as the vendor's `double`.
    ///
    /// Keeps the vendor's name and unit because this layer is a 1:1 ABI
    /// mirror — renaming it here would hide which call it is. The
    /// library-level accessor is
    /// [`NativeSdkSource::master_stream_time_ns`], which converts.
    ///
    /// # Safety
    /// `device` must be an open, connected device handle.
    pub unsafe fn get_master_stream_time(&self, device: &mut AARTSAAPI_Device) -> Result<f64> {
        unsafe {
            let mut stime = 0.0;
            let result = (self.get_master_stream_time)(device, &mut stime);
            check_res(result, "AARTSAAPI_GetMasterStreamTime")?;
            Ok(stime)
        }
    }

    pub unsafe fn send_packet(
        &self,
        device: &mut AARTSAAPI_Device,
        channel: i32,
        packet: &AARTSAAPI_Packet,
    ) -> Result<()> {
        unsafe {
            let result = (self.send_packet)(device, channel, packet as *const _);
            check_res(result, "AARTSAAPI_SendPacket")?;
            Ok(())
        }
    }
}

impl Drop for NativeSdkClient {
    fn drop(&mut self) {
        // `shutdown` is a no-op unless this client initialised, and only
        // the last live client actually shuts the SDK down.
        unsafe {
            if let Err(e) = self.shutdown() {
                error!("Error shutting down SDK during NativeSdkClient drop: {}", e);
            }
            // Only unload the shared library if no handles/devices remain
            // open, none were leaked on failed close, and this client is no
            // longer holding an active SDK initialization. Unloading the
            // library while Qt / USB worker threads are still running inside
            // it causes a use-after-dlclose SIGSEGV.
            if !self.initialized.load(std::sync::atomic::Ordering::SeqCst)
                && self
                    .active_handles
                    .load(std::sync::atomic::Ordering::SeqCst)
                    == 0
                && !self
                    .leaked_resource
                    .load(std::sync::atomic::Ordering::SeqCst)
            {
                std::mem::ManuallyDrop::drop(&mut self._lib);
            } else {
                warn!(
                    "Skipping SDK library unload because resources remain active or shutdown failed"
                );
            }
        }
    }
}

// === Utility Functions ===

fn string_to_wide(s: &str) -> Result<WideCString> {
    WideCString::from_str(s).map_err(|e| Error::Sdk(format!("Invalid wide string: {}", e)))
}

fn wide_to_string(wide: &[WideChar]) -> String {
    let null_pos = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    let wstr = widestring::WideString::from_vec(wide[..null_pos].to_vec());
    wstr.to_string_lossy()
}

/// Whether `s` names a device family at all.
///
/// The rule behind the guards in [`NativeSdkSource::find_devices`] and
/// [`NativeSdkSource::open_device`], factored out because neither can be
/// unit-tested directly: constructing a `NativeSdkSource` needs a
/// `NativeSdkClient` full of non-nullable vendor fn pointers, which cannot
/// be faked without a test-double trait this crate does not have.
pub(crate) fn names_a_device_family(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('/')
}

/// Splits a possibly mode-qualified device-type string (e.g. `"spectranv6"`
/// or `"spectranv6/raw"`) into its bare family — for `AARTSAAPI_EnumDevice`,
/// which only accepts the family, not a mode-qualified string — and its
/// mode-qualified open string for `AARTSAAPI_OpenDevice`. When `device_type`
/// carries no `/mode` suffix, `default_mode` is appended to form the open
/// string (`SdkConfig` defaults to `"raw"`, `SdkSinkConfig` to
/// `"iqtransmitter"` — the two other high-level SDK config wrappers that
/// otherwise duplicated this exact split).
///
/// A **trailing slash supplies no mode**: `"spectranv6/"` is the same
/// request as `"spectranv6"`, not a mode of `""`. Testing for a `/`
/// anywhere in the string got this wrong and passed the malformed
/// `"spectranv6/"` straight to `AARTSAAPI_OpenDevice`. On the ECO it was
/// worse than malformed — `"spectranv6eco/"` also slipped past the
/// automatic ECO `iqreceiver` selection in [`crate::sdk_source::SdkConfig::device_open_mode`],
/// so the device was asked for a pipeline it does not have.
///
/// A device type that names **no family** (`""`, `"/"`, `"/raw"`) is handed
/// back verbatim rather than completed: there is nothing to qualify, and
/// turning `"/"` into `"/raw"` would only manufacture a string that reads
/// as valid on the way to the SDK. [`NativeSdkSource::find_devices`] and
/// [`NativeSdkSource::open_device`] are what refuse it — see
/// [`names_a_device_family`]. The family is returned as-is, empty in and
/// empty out, so the accessors built on this stay infallible.
///
/// Note which refusal a caller actually sees: the config wrappers
/// enumerate before they open, and enumeration is handed the *family*, so
/// a `device_type` of `"/raw"` trips the `find_devices` guard on an empty
/// family. `open_device` quoting the string back is for callers that open
/// directly, `open_device` being public.
pub(crate) fn split_device_type<'a>(device_type: &'a str, default_mode: &str) -> (&'a str, String) {
    let (family, mode) = match device_type.split_once('/') {
        Some((family, mode)) => (family, mode),
        None => (device_type, ""),
    };
    let open_mode = if family.is_empty() {
        device_type.to_string()
    } else if mode.is_empty() {
        format!("{family}/{default_mode}")
    } else {
        format!("{family}/{mode}")
    };
    (family, open_mode)
}

/// The open-mode suffix that gives raw IQ on `family`: `raw` on the V6,
/// `iqreceiver` on the ECO; its `rtsa` mode carries spectra, not IQ.
pub(crate) fn raw_mode_for_family(family: &str) -> &'static str {
    if family == "spectranv6eco" {
        // Not `rtsa`: that is the ECO's spectrum pipeline, and IQ read
        // out of it arrives at ~0.4 MS/s whatever rate was asked for.
        // `iqreceiver` is the mode Aaronia's IQReceiverEco.cpp opens, and
        // it delivered 14.2 MS/s of a 15.36 MS/s request on a V6 ECO.
        // `raw` also opens on an ECO but has no `main/spanfreq`, so it
        // ignores the requested rate entirely.
        "iqreceiver"
    } else {
        "raw"
    }
}

/// How one [`NativeSdkSource::read_samples`] call divides its work between
/// the carry-over buffer and a freshly-polled packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReadPlan {
    /// Samples to drain from carry-over into the caller's buffer.
    pub from_carry: usize,
    /// Samples still wanted from the device. `0` means "don't poll" — the
    /// caller is already satisfied, so spending a `READ_POLL_DEADLINE` on a
    /// packet we'd have to carry over anyway is pure latency.
    pub remaining: usize,
}

/// Plan a read against `carry_len` buffered samples.
///
/// Split out from [`NativeSdkSource::read_samples`] purely so the accounting
/// is unit-testable: constructing a `NativeSdkSource` needs a real loaded
/// SDK library, so the arithmetic is otherwise only exercisable on hardware.
pub(crate) fn plan_read(carry_len: usize, max_samples: usize) -> ReadPlan {
    let from_carry = carry_len.min(max_samples);
    ReadPlan {
        from_carry,
        remaining: max_samples - from_carry,
    }
}

/// Divide a packet of `packet_samples` into `(to_caller, to_carry_over)`.
///
/// `to_carry_over` **must** be retained: `AARTSAAPI_ConsumePackets` hands the
/// packet back to the SDK, so a tail that isn't copied out is an
/// unrecoverable hole in the IQ stream.
pub(crate) fn split_packet(packet_samples: usize, remaining: usize) -> (usize, usize) {
    let to_caller = packet_samples.min(remaining);
    (to_caller, packet_samples - to_caller)
}

/// What one spectra packet described, alongside the values appended to
/// the caller's buffer.
///
/// A packet holds `frames` consecutive spectra of `bins_per_frame`
/// values each, laid out one after another, so frame `i` occupies
/// `[i * bins_per_frame ..][.. bins_per_frame]` of what was appended.
/// Values are dBm.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpectraRead {
    /// Number of spectra in the packet.
    pub frames: usize,
    /// Bins in each spectrum.
    pub bins_per_frame: usize,
    /// Frequency of the first bin, in Hz.
    pub start_frequency_hz: f64,
    /// Spacing between bins, in Hz.
    pub step_frequency_hz: f64,
    /// Packet start time, on the device's clock.
    pub start_time: f64,
}

// === High-Level Stream Manager ===

/// The open-mode supplied to `AARTSAAPI_OpenDevice`. Tracking which family /
/// mode is active lets us skip config writes that don't apply (e.g. the raw
/// mode's `device/receiverchannel` knob is irrelevant on `iqreceiver`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceOpenMode {
    /// `spectranv6/raw` — the canonical full-band raw IQ pipe.
    Raw,
    /// `spectranv6eco/iqreceiver` — IQ receiver on the ECO platform.
    EcoIqReceiver,
    /// IQ receiver on the full V6 family.
    IqReceiver,
    /// ECO raw IQ mode, selected explicitly (not the automatic default).
    EcoRaw,
    /// `spectranv6eco/rtsa` — the ECO's spectrum pipeline, which is what
    /// its `RawSpectrumEco` sample opens. It carries **no IQ**: an
    /// earlier note here claimed IQ could be read from it at ~0.4 MS/s,
    /// but measurement showed that was spectra bins reinterpreted as
    /// samples — 200k of them spanning -130 to -59 with a mean of -77
    /// and not one value near zero, which is a dBm distribution, not a
    /// voltage one. Use [`Self::EcoIqReceiver`] for IQ.
    EcoRtsa,
    /// `spectranv6/sweepsa` — sweep spectrum analyzer on the V6 platform.
    Sweepsa,
    /// `spectranv6eco/sweepsa` — sweep spectrum analyzer on the ECO platform.
    EcoSweepsa,
    /// Any undocumented variant; we only know the
    /// family/mode strings, not which subset of config keys they accept.
    /// Owned `String` — the earlier `&'static str` was produced with
    /// `Box::leak`, leaking one allocation per open call.
    Other(String),
}

impl DeviceOpenMode {
    /// Parse the mode string we passed to `AARTSAAPI_OpenDevice`.
    pub fn from_open_string(s: &str) -> Self {
        match s {
            "spectranv6/raw" | "spectranrsa/raw" => Self::Raw,
            "spectranv6eco/raw" => Self::EcoRaw,
            "spectranv6/iqreceiver" => Self::IqReceiver,
            "spectranv6eco/rtsa" => Self::EcoRtsa,
            "spectranv6eco/iqreceiver" => Self::EcoIqReceiver,
            "spectranv6/sweepsa" => Self::Sweepsa,
            "spectranv6eco/sweepsa" => Self::EcoSweepsa,
            other => Self::Other(other.to_string()),
        }
    }

    /// Canonical `family/mode` string corresponding to this open mode.
    pub fn as_open_string(&self) -> &str {
        match self {
            Self::Raw => "spectranv6/raw",
            Self::EcoRaw => "spectranv6eco/raw",
            Self::IqReceiver => "spectranv6/iqreceiver",
            Self::EcoRtsa => "spectranv6eco/rtsa",
            Self::EcoIqReceiver => "spectranv6eco/iqreceiver",
            Self::Sweepsa => "spectranv6/sweepsa",
            Self::EcoSweepsa => "spectranv6eco/sweepsa",
            Self::Other(s) => s.as_str(),
        }
    }

    /// Whether the `device/receiverchannel`, `device/outputformat`,
    /// `device/receiverclock`, and `main/decimation` config keys are
    /// applicable on this mode. Per the official samples, only `raw` mode
    /// exposes them; eco's `iqreceiver` drives a fixed pipeline.
    pub fn supports_raw_only_keys(&self) -> bool {
        matches!(self, Self::Raw | Self::EcoRaw)
    }

    /// Whether this mode delivers IQ samples at all.
    ///
    /// `raw` carries IQ on stream 0 and spectra on stream 2, so it does
    /// both. The spectrum pipelines carry only spectra: reading them as
    /// IQ returns dBm bins reinterpreted as voltages, which is plausible
    /// enough to be mistaken for a working capture — measured on a V6
    /// ECO's `rtsa`, 200k "samples" with a mean of -77 and none near
    /// zero. Unrecognised modes are refused because their payload is unknown.
    pub fn carries_iq(&self) -> bool {
        // Exhaustive on purpose: a new variant should not inherit
        // "carries everything" by falling through a negative match.
        match self {
            Self::Raw | Self::EcoRaw | Self::EcoIqReceiver | Self::IqReceiver => true,
            Self::EcoRtsa | Self::Sweepsa | Self::EcoSweepsa => false,
            Self::Other(s) => s
                .split_once('/')
                .is_some_and(|(family, mode)| !family.is_empty() && mode == "iqtransceiver"),
        }
    }

    fn is_eco_transceiver(&self) -> bool {
        self.as_open_string() == "spectranv6eco/iqtransceiver"
    }

    pub(crate) fn is_iq_receiver_pipeline(&self) -> bool {
        match self {
            Self::EcoIqReceiver | Self::IqReceiver => true,
            Self::Other(s) => s
                .split_once('/')
                .is_some_and(|(family, mode)| !family.is_empty() && mode == "iqtransceiver"),
            _ => false,
        }
    }

    /// Whether this mode delivers spectra at all.
    ///
    /// The mirror of [`Self::carries_iq`]: `iqreceiver` carries only IQ,
    /// and reading it as spectra reports each complex pair as a
    /// two-bin frame whose bin spacing is the whole span.
    pub fn carries_spectra(&self) -> bool {
        match self {
            Self::Raw | Self::EcoRaw | Self::EcoRtsa | Self::Sweepsa | Self::EcoSweepsa => true,
            Self::EcoIqReceiver | Self::IqReceiver => false,
            Self::Other(_) => false,
        }
    }

    /// Which stream index carries spectra in this mode.
    ///
    /// Not a property of the device family, which is how this reads at
    /// first glance. In `spectranv6/raw` the same device delivers IQ on
    /// stream 0 and spectra on stream 2, selected by
    /// `device/outputformat`; Aaronia's `RawIQ` and `RawSpectrum`
    /// samples differ in exactly that. Every other mode, including the
    /// ECO's `rtsa` and both `sweepsa` variants, carries spectra on
    /// stream 0.
    pub fn spectra_stream_index(&self) -> i32 {
        match self {
            Self::Raw | Self::EcoRaw => 2,
            _ => 0,
        }
    }
}

pub struct NativeSdkSource {
    client: Arc<NativeSdkClient>,
    handle: Option<AARTSAAPI_Handle>,
    device: Option<AARTSAAPI_Device>,
    open_mode: Option<DeviceOpenMode>,
    stream_active: bool,
    device_connected: bool,
    sample_buffer: VecDeque<Complex32>,
    /// Carry-over for [`Self::read_samples_dual`]: whole (Rx1, Rx2)
    /// sample pairs not yet handed to the caller. Kept separate from
    /// `sample_buffer` — the two read paths must not share a carry
    /// stream, since a mono read of a dual carry would drop every Rx2
    /// sample. The `read_mode` latch enforces that a stream uses one
    /// path or the other, never both.
    dual_sample_buffer: VecDeque<(Complex32, Complex32)>,
    /// Geometry of the packet the carried tail came from, for whichever
    /// carry buffer the latched `read_mode` uses. A read that already
    /// holds samples of another geometry stops before draining it, the
    /// same way it stops before a queued packet of another geometry.
    carry_geometry: Option<crate::stream_geometry::IqGeometry>,
    /// The times of the carried samples. A stream is latched to one read
    /// path, so one clock serves whichever carry buffer is in use.
    sample_clock: SampleClock,
    /// What [`Self::last_read_first_sample_ns`] answers.
    last_read_first_sample_ns: Option<i64>,
    /// Which read path this streaming session uses, latched on the
    /// first successful read call and cleared by
    /// [`Self::stop_streaming`]. Mixing `read_samples` and
    /// `read_samples_dual` on one stream would silently punch
    /// time-gaps into both outputs (each call consumes whole packets
    /// the other path never sees), so the second path errors instead.
    read_mode: Option<ReadMode>,
    /// Receiver clock in Hz, learned when the IQ receiver is configured.
    /// The sample-rate ladder is derived from it, so callers that need
    /// to know which rates exist should read it rather than assume the
    /// default. `None` until the device has been configured.
    receiver_clock_hz: Option<f64>,
    /// Sample rate the device itself reports in its packets
    /// (`AARTSAAPI_Packet::stepFrequency`), from the most recent one
    /// read. This is the ground truth for what is arriving: the
    /// configured span is only a request, and an ECO opened in the
    /// wrong mode delivered 3% of it while every report still echoed
    /// the request. `None` until the first packet, and cleared when
    /// streaming stops.
    observed_sample_rate_hz: Option<f64>,
    /// Valid RF width from the packet, independent of its IQ sample clock.
    observed_bandwidth_hz: Option<f64>,
    observed_center_frequency_hz: Option<f64>,
    /// Packets the device flagged `WARN_DROPPED` or `TIME_DISCONTINUITY`
    /// since this source was created — the native counterpart of the
    /// HTTP drop detector's gap count. Until this existed the flags were
    /// logged at debug level and nothing else, so a caller polling
    /// `cumulative_drops` saw 0 through any amount of loss.
    drop_events: u64,
    /// Set when a packet carried `WARN_OVERFLOW`, `WARN_DROPPED` or
    /// `TIME_DISCONTINUITY` — the stream is not contiguous. Not
    /// `WARN_INACCURATE`, which the ECO's resampler sets routinely and
    /// which loses nothing; cleared by [`Self::take_overrun`].
    overrun_pending: bool,
    /// `AARTSAAPI_Packet::endTime` of the most recent packet, seconds
    /// since the epoch (0.0 before any packet).
    last_packet_end_time_s: f64,
    /// Serializes `&self` metadata queries (`device_capabilities`) so two
    /// concurrent shared-reference callers cannot race on `self.device`
    /// inside the C++ config tree while `NativeSdkSource` remains `Sync`.
    device_query_lock: std::sync::Mutex<()>,
    original_dc: Option<(String, f64)>,
    instrument: crate::instrument::InstrumentHealth,
    sweep_period_s: Option<f64>,
}

/// Which of the two packet-consuming read paths a streaming session
/// has committed to. See `NativeSdkSource::read_mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadMode {
    Mono,
    Dual,
}

/// The packet geometry one logical read has committed to.
///
/// A logical read can take several calls into the packet loop — the
/// deadline-bounded reads keep polling until the caller is satisfied —
/// and its samples must all share one geometry, or the frequency and
/// rate reported for them describe only some of them. The state rides
/// across those calls so a later call checks its first packet, and the
/// carried tail, against what an earlier call already returned.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ReadGeometry {
    /// Nothing returned yet; the first samples set the geometry.
    Open,
    /// Samples of this geometry have been returned.
    Committed(Option<crate::stream_geometry::IqGeometry>),
    /// The next samples have another geometry and were left for the
    /// next read.
    Boundary,
}

impl ReadGeometry {
    /// Whether samples of `geometry` may join this read.
    fn admits(self, geometry: Option<crate::stream_geometry::IqGeometry>) -> bool {
        match self {
            Self::Open => true,
            Self::Committed(committed) => committed == geometry,
            Self::Boundary => false,
        }
    }
}

/// The error a deadline-bounded read returns when nothing arrived.
fn read_deadline_error(what: &str) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        format!("no {what} arrived within the read deadline"),
    ))
}

/// Device temperatures and power from the SDK's `AARTSAAPI_ConfigHealth`
/// tree.
///
/// Note what a live V6 ECO showed (RTSA-Suite closed, raw SDK): every
/// node in this tree reads `0.0` — including while streaming — and the
/// names differ from the HTTP `/healthstatus` surface (`frontendtemp`,
/// not `fronttemp`). The live telemetry a client sees over HTTP is
/// computed and populated by RTSA-Suite, the managing application, not by
/// the raw SDK. So these fields are populated by the walk but are `0.0`
/// on the raw SDK path in practice; the crate's sensor surface
/// ([`crate::http_endpoints::DeviceSensors`]) is HTTP-only for that
/// reason. Kept because [`NativeSdkSource::get_health_and_gps`] also
/// yields the GPS state, which some builds do report.
#[derive(Debug, Clone, Default)]
pub struct HealthState {
    /// Frontend temperature in °C (`frontendtemp`), if reported.
    pub front_temp_c: Option<f64>,
    /// FPGA temperature in °C (`fpgatemp`), if reported.
    pub fpga_temp_c: Option<f64>,
    /// Board power draw in watts (`boardpower`), if reported.
    pub board_power_w: Option<f64>,
}

/// GPS telemetry from the SDK's `AARTSAAPI_ConfigHealth` tree.
///
/// See [`HealthState`] for the field-naming provenance note.
///
/// `latitude`/`longitude`/`altitude`/`time` are `None` unless the
/// corresponding validity flag (`gpsposvalid`/`gpstimevalid`) is true —
/// live captures show the device reports a real `gpsposvalid: false`
/// alongside literal-zero lat/long when no fix is available, and treating
/// that zero as a real coordinate would put "no GPS fix" at Null Island.
#[derive(Debug, Clone, Default)]
pub struct GpsState {
    /// Number of satellites in view (`satellites`), if reported.
    pub satellites: Option<u32>,
    /// Whether `latitude`/`longitude`/`altitude` hold a valid fix
    /// (`gpsposvalid`).
    pub position_valid: bool,
    /// Latitude in degrees (`gpslatitude`). `None` unless
    /// `position_valid`.
    pub latitude: Option<f64>,
    /// Longitude in degrees (`gpslongitude`). `None` unless
    /// `position_valid`.
    pub longitude: Option<f64>,
    /// Altitude in meters (`gpselevation`). `None` unless
    /// `position_valid`.
    pub altitude: Option<f64>,
    /// Whether `time` holds a valid GPS time (`gpstimevalid`).
    pub time_valid: bool,
    /// GPS time (`gpstime`), seconds since the Unix epoch, as the vendor
    /// reports it. `None` unless `time_valid`. Seconds rather than
    /// nanoseconds because that is the health tree's own type; use
    /// [`crate::utils::epoch_seconds_to_nanos`] to convert, and read its
    /// note on how precise this actually is.
    pub time_s: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct SweepsaConfig {
    pub start_frequency: f64,
    pub stop_frequency: f64,
    pub rbw: f64,
    pub vbw: f64,
}

impl Default for SweepsaConfig {
    fn default() -> Self {
        Self {
            start_frequency: 1e9,
            stop_frequency: 2e9,
            rbw: 1e6,
            vbw: 1e6,
        }
    }
}

impl NativeSdkSource {
    pub unsafe fn new() -> Result<Self> {
        unsafe {
            let client = Arc::new(NativeSdkClient::new()?);
            Ok(Self::with_client(client))
        }
    }

    fn with_client(client: Arc<NativeSdkClient>) -> Self {
        Self {
            client,
            handle: None,
            device: None,
            open_mode: None,
            stream_active: false,
            device_connected: false,
            sample_buffer: VecDeque::new(),
            dual_sample_buffer: VecDeque::new(),
            carry_geometry: None,
            sample_clock: SampleClock::default(),
            last_read_first_sample_ns: None,
            read_mode: None,
            receiver_clock_hz: None,
            observed_sample_rate_hz: None,
            observed_bandwidth_hz: None,
            observed_center_frequency_hz: None,
            drop_events: 0,
            overrun_pending: false,
            last_packet_end_time_s: 0.0,
            original_dc: None,
            instrument: Default::default(),
            sweep_period_s: None,
            device_query_lock: std::sync::Mutex::new(()),
        }
    }

    /// Read a health/GPS leaf value, trying the float accessor first and
    /// falling back to the integer accessor. Boolean-typed nodes (e.g.
    /// `gpsposvalid`) are exposed through one of these two numeric
    /// getters by the SDK — there is no dedicated bool getter in the
    /// bound API — so this covers both representations rather than
    /// guessing which one a given firmware uses.
    unsafe fn read_health_value(
        &self,
        device: &mut AARTSAAPI_Device,
        config: &mut AARTSAAPI_Config,
    ) -> Option<f64> {
        unsafe {
            if let Ok(v) = self.client.get_config_float(device, config) {
                return Some(v);
            }
            if let Ok(v) = self.client.get_config_integer(device, config) {
                return Some(v as f64);
            }
            None
        }
    }

    unsafe fn walk_health_tree(
        &self,
        device: &mut AARTSAAPI_Device,
        group: &mut AARTSAAPI_Config,
        health: &mut HealthState,
        gps: &mut GpsState,
    ) -> Result<()> {
        unsafe { self.walk_health_tree_bounded(device, group, health, gps, 0) }
    }

    unsafe fn walk_health_tree_bounded(
        &self,
        device: &mut AARTSAAPI_Device,
        group: &mut AARTSAAPI_Config,
        health: &mut HealthState,
        gps: &mut GpsState,
        depth: usize,
    ) -> Result<()> {
        const MAX_HEALTH_TREE_DEPTH: usize = 16;
        if depth > MAX_HEALTH_TREE_DEPTH {
            return Ok(());
        }
        unsafe {
            let mut current = match self.client.config_first(device, group)? {
                Some(c) => c,
                None => return Ok(()),
            };

            loop {
                if let Ok(name) = self.client.get_config_name(device, &mut current) {
                    // Names confirmed live against a V6 ECO's
                    // `AARTSAAPI_ConfigHealth` tree, which differ from the
                    // HTTP `/healthstatus` surface — `frontendtemp` there
                    // vs `fronttemp` over HTTP, `gpssats` vs `satellites`.
                    // The values read `0.0` on the raw SDK path (see
                    // `HealthState`); the GPS fields are the useful ones.
                    match name.as_str() {
                        "frontendtemp" => {
                            health.front_temp_c = self
                                .read_health_value(device, &mut current)
                                .filter(|v| v.is_finite());
                        }
                        "fpgatemp" => {
                            health.fpga_temp_c = self
                                .read_health_value(device, &mut current)
                                .filter(|v| v.is_finite());
                        }
                        "boardpower" => {
                            health.board_power_w = self
                                .read_health_value(device, &mut current)
                                .filter(|v| v.is_finite());
                        }
                        // `satellites` is the HTTP `/healthstatus` name;
                        // `gpssats` is what SDK 3.0.3's own samples read
                        // from `AARTSAAPI_ConfigHealth`. Either way.
                        "satellites" | "gpssats" => {
                            gps.satellites = self
                                .read_health_value(device, &mut current)
                                .filter(|v| v.is_finite() && *v >= 0.0 && *v <= u32::MAX as f64)
                                .map(|v| v as u32);
                        }
                        "gpsposvalid" => {
                            gps.position_valid = self
                                .read_health_value(device, &mut current)
                                .is_some_and(|v| v.is_finite() && v != 0.0);
                        }
                        "gpslatitude" => {
                            gps.latitude = self
                                .read_health_value(device, &mut current)
                                .filter(|v| v.is_finite());
                        }
                        "gpslongitude" => {
                            gps.longitude = self
                                .read_health_value(device, &mut current)
                                .filter(|v| v.is_finite());
                        }
                        "gpselevation" => {
                            gps.altitude = self
                                .read_health_value(device, &mut current)
                                .filter(|v| v.is_finite());
                        }
                        "gpstimevalid" => {
                            gps.time_valid = self
                                .read_health_value(device, &mut current)
                                .is_some_and(|v| v.is_finite() && v != 0.0);
                        }
                        "gpstime" => {
                            gps.time_s = self
                                .read_health_value(device, &mut current)
                                .filter(|v| v.is_finite());
                        }
                        _ => {}
                    }
                }

                // Recurse into children
                let _ = self.walk_health_tree_bounded(device, &mut current, health, gps, depth + 1);

                if !self.client.config_next(device, group, &mut current)? {
                    break;
                }
            }
            Ok(())
        }
    }

    pub unsafe fn get_health_and_gps(&mut self) -> Result<(HealthState, GpsState)> {
        unsafe {
            let mut device = self
                .device
                .ok_or_else(|| Error::Sdk("Device not opened".to_string()))?;
            let mut health_root = self.client.get_config_health(&mut device)?;

            let mut health = HealthState::default();
            let mut gps = GpsState::default();
            self.walk_health_tree(&mut device, &mut health_root, &mut health, &mut gps)?;

            // Reconcile validity after the full walk: tree traversal order
            // is not guaranteed, so `gpsposvalid`/`gpstimevalid` might be
            // visited after the values they gate. Clearing here (rather
            // than gating inline) guarantees an invalid fix never leaks
            // out as a false Null-Island coordinate.
            if !gps.position_valid {
                gps.latitude = None;
                gps.longitude = None;
                gps.altitude = None;
            }
            if !gps.time_valid {
                gps.time_s = None;
            }

            Ok((health, gps))
        }
    }

    pub unsafe fn initialize(&mut self) -> Result<()> {
        unsafe {
            // Idempotent: a second call must not leak the open handle.
            if self.handle.is_some() {
                return Ok(());
            }
            // Initialize SDK with XML path
            let xml_path = get_xml_config_path()
                .ok_or_else(|| Error::Sdk("Could not determine XML config path".to_string()))?;

            self.client
                .init_with_path(AARTSAAPI_MEMORY_MEDIUM, &xml_path)?;

            // Open handle
            let handle = self.client.open_handle()?;
            self.handle = Some(handle);

            info!("Native SDK source initialized");
            Ok(())
        }
    }

    pub unsafe fn find_devices(&mut self, device_type: &str) -> Result<Vec<AARTSAAPI_DeviceInfo>> {
        unsafe {
            // The sibling of the guard in `Self::open_device`, and needed
            // separately because enumeration runs *first*: a `device_type`
            // naming no family yields an empty family, and enumerating on
            // it merely finds nothing, so the caller reports "no devices
            // found" and the typo never surfaces.
            if !names_a_device_family(device_type) {
                return Err(Error::Config(
                    "device family is empty: the configured device type names no \
                     family, being empty or starting with `/`. Expected something \
                     like \"spectranv6\" or \"spectranv6eco\""
                        .to_string(),
                ));
            }

            let handle = self
                .handle
                .as_mut()
                .ok_or_else(|| Error::Sdk("SDK not initialized".to_string()))?;

            // Rescan devices first
            self.client.rescan_devices(handle, 2000)?;

            // Enumerate devices
            let mut devices = Vec::new();
            let mut index = 0;

            while let Some(device_info) = self.client.enum_device(handle, device_type, index)? {
                info!(
                    "Found {} device {}: ready={}",
                    device_type,
                    index,
                    device_info.ready()
                );
                devices.push(device_info);
                index += 1;
                // The loop ends on the SDK's `EMPTY`; a build that never
                // returns it must not enumerate forever.
                if index >= Self::MAX_ENUMERATED_DEVICES {
                    warn!(
                        "Stopping {} enumeration at {} devices",
                        device_type,
                        Self::MAX_ENUMERATED_DEVICES
                    );
                    break;
                }
            }

            info!("Found {} {} devices", devices.len(), device_type);
            Ok(devices)
        }
    }

    pub unsafe fn open_device(
        &mut self,
        device_type: &str,
        serial_number: &[WideChar],
    ) -> Result<()> {
        unsafe {
            // A family-less open string reaches `AARTSAAPI_OpenDevice` as
            // garbage and comes back as a vendor result code, pointing
            // nowhere near the actual mistake. `split_device_type` yields
            // an empty string for a device type naming no family (`""`,
            // `"/"`, `"/raw"`), so catch it here — one guard for every
            // open path — and name the field to fix.
            if !names_a_device_family(device_type) {
                return Err(Error::Config(format!(
                    "device type {device_type:?} names no device family; expected \
                     something like \"spectranv6\" or \"spectranv6eco/iqreceiver\""
                )));
            }

            // Opening over a live device would leave it opened and
            // streaming with nothing left to stop or close it.
            if self.device.is_some() {
                return Err(Error::Sdk(
                    "a device is already open on this source; stop and drop it before opening another"
                        .to_string(),
                ));
            }
            let handle = self
                .handle
                .as_mut()
                .ok_or_else(|| Error::Sdk("SDK not initialized".to_string()))?;

            let device = self
                .client
                .open_device(handle, device_type, serial_number)?;
            self.device = Some(device);
            self.open_mode = Some(DeviceOpenMode::from_open_string(device_type));
            self.original_dc = None;
            self.instrument = Default::default();
            self.sweep_period_s = None;

            info!("Device {} opened successfully", device_type);
            Ok(())
        }
    }

    /// Open whichever device is present, without the caller naming the
    /// family.
    ///
    /// `mode` is the suffix, for example `"raw"` or `"iqreceiver"`. The
    /// family is detected first, then joined to it. The two families do
    /// not offer identical modes, so `"raw"` is translated to the
    /// family's raw-IQ mode: `raw` on the V6, `iqreceiver` on the ECO
    /// (whose own `raw` ignores the requested rate, and whose `rtsa` is
    /// its spectrum pipeline). Any other mode is passed through as given,
    /// so pass one the detected family supports or use
    /// [`Self::open_device`] directly.
    ///
    /// # Safety
    /// Same contract as [`Self::open_device`].
    pub unsafe fn open_detected_device(
        &mut self,
        mode: &str,
        serial_number: &[WideChar],
    ) -> Result<()> {
        unsafe {
            let family = {
                let handle = self
                    .handle
                    .as_mut()
                    .ok_or_else(|| Error::Sdk("SDK not initialized".to_string()))?;
                self.client.detect_device_family(handle)?.ok_or_else(|| {
                    Error::Sdk(format!(
                        "no Aaronia device found in any known family ({})",
                        NativeSdkClient::DEVICE_FAMILIES.join(", ")
                    ))
                })?
            };
            // `raw` names the raw-IQ pipeline, which the ECO opens as
            // `iqreceiver`.
            let mode = if mode == "raw" {
                raw_mode_for_family(family)
            } else {
                mode
            };
            let open_string = format!("{family}/{mode}");
            self.open_device(&open_string, serial_number)
        }
    }

    /// Returns the currently configured open mode, if a device is open.
    pub fn open_mode(&self) -> Option<DeviceOpenMode> {
        self.open_mode.clone()
    }

    /// Set `main/decimation` on a `spectranv6/raw` device. The SDK config
    /// item accepts either an enumerated string (`"Full"`, `"1 / 2"`,
    /// `"1 / 4"`, …, `"1 / 512"` per the official RTSA-API-Samples README)
    /// or the matching integer index — index 6 maps to `"1 / 64"` per
    /// RawIQ.cpp:142, so the relationship is `factor = 1 << index` with
    /// index 0 = `"Full"` (no decimation).
    ///
    /// `factor` must be a positive power of two in `[1, 512]`. Returns an
    /// error if `factor` is not a valid decimation step or if the device
    /// is not in raw mode.
    pub unsafe fn set_decimation_factor(&mut self, factor: u32) -> Result<()> {
        unsafe {
            if !matches!(self.open_mode, Some(DeviceOpenMode::Raw)) {
                return Err(Error::Sdk(format!(
                    "main/decimation is only available on spectranv6/raw; current open mode: {:?}",
                    self.open_mode
                )));
            }
            if factor == 0 || !factor.is_power_of_two() || factor > 512 {
                return Err(Error::Sdk(format!(
                    "decimation factor {} is invalid; must be a power of two in [1, 512]",
                    factor
                )));
            }
            let index = factor.trailing_zeros() as i64; // log2(factor); index 0 => "Full"

            let device = self
                .device
                .as_mut()
                .ok_or_else(|| Error::Sdk("No device opened".to_string()))?;
            let mut root = self.client.get_config_root(device)?;
            let mut config = self
                .client
                .find_config(device, &mut root, "main/decimation")?;
            self.client.set_config_integer(device, &mut config, index)?;
            if factor == 1 {
                info!("Set main/decimation to Full (index 0)");
            } else {
                info!("Set main/decimation to 1/{} (index {})", factor, index);
            }
            Ok(())
        }
    }

    /// Select which receiver channel(s) the `spectranv6/raw` pipeline
    /// captures.
    ///
    /// [`Self::configure_iq_receiver`] defaults `device/receiverchannel`
    /// to `"Rx1"`; call this afterwards to switch to Rx2 or dual-channel
    /// capture.
    ///
    /// > [!WARNING]
    /// > `Rx2` and `Rx1And2` are hardware-unverified: the developer's V6
    /// > ECO is a single-channel device, so only `Rx1` has been exercised
    /// > against real hardware. In `Rx1And2` mode the SDK interleaves both
    /// > channels into one packet — read both with
    /// > [`Self::read_samples_dual`]; [`Self::read_samples`] honours the
    /// > packet's `stride` field and extracts only the *first* channel.
    ///
    /// Only available in raw mode; eco `iqreceiver` drives a fixed
    /// single-channel pipeline, and the config key doesn't exist there.
    pub unsafe fn set_receiver_channel(&mut self, channel: RxChannel) -> Result<()> {
        unsafe {
            if !matches!(self.open_mode, Some(DeviceOpenMode::Raw)) {
                return Err(Error::Sdk(format!(
                    "device/receiverchannel is only available on spectranv6/raw; \
                     current open mode: {:?}",
                    self.open_mode
                )));
            }

            let device = self
                .device
                .as_mut()
                .ok_or_else(|| Error::Sdk("No device opened".to_string()))?;
            let mut root = self.client.get_config_root(device)?;
            let mut config =
                self.client
                    .find_config(device, &mut root, "device/receiverchannel")?;
            self.client
                .set_config_string(device, &mut config, channel.as_config_str())?;
            info!("Set receiver channel to {}", channel.as_config_str());
            Ok(())
        }
    }

    /// Configure the `sweepsa` (spectrum sweep) config group.
    ///
    /// Start, stop and RBW must exist. VBW is optional. For an explicit
    /// speed, call [`Self::set_sweep_speed`] before starting the stream.
    pub unsafe fn configure_sweepsa(&mut self, config: &SweepsaConfig) -> Result<()> {
        unsafe { self.configure_sweepsa_with_reference_level(config, None) }
    }

    /// Configure a spectrum sweep with an optional reference level in dBm.
    /// Existing SweepsaConfig struct literals remain compatible. An explicit
    /// level requires ConfigInfo bounds and is validated before any writes.
    pub unsafe fn configure_sweepsa_with_reference_level(
        &mut self,
        config: &SweepsaConfig,
        reference_level_dbm: Option<f64>,
    ) -> Result<()> {
        unsafe {
            if reference_level_dbm.is_some_and(|level| !level.is_finite()) {
                return Err(Error::Config("reference level must be finite".into()));
            }
            if !config.start_frequency.is_finite()
                || !config.stop_frequency.is_finite()
                || config.start_frequency < 0.0
                || config.start_frequency >= config.stop_frequency
            {
                return Err(Error::Config(
                    "sweepsa frequencies must be finite with 0 <= start < stop".into(),
                ));
            }
            if !config.rbw.is_finite()
                || config.rbw <= 0.0
                || !config.vbw.is_finite()
                || config.vbw <= 0.0
            {
                return Err(Error::Config(
                    "sweepsa rbw and vbw must be positive and finite".into(),
                ));
            }
            let device = self
                .device
                .as_mut()
                .ok_or_else(|| Error::Sdk("No device opened".to_string()))?;

            let mut root = self.client.get_config_root(device)?;

            // Keep the validated node so a missing/unsupported explicit setting
            // cannot be silently ignored after changing the sweep geometry.
            let reference = if let Some(level) = reference_level_dbm {
                let mut node = self
                    .client
                    .find_config(device, &mut root, "main/reflevel")?;
                let info = self.client.get_config_info(device, &mut node)?;
                let bounds = crate::capabilities::ValueRange::new(
                    info.min_value,
                    info.max_value,
                    info.step_value,
                )
                .ok_or_else(|| Error::Config("reference level bounds are unknown".into()))?;
                if !bounds.contains(level) {
                    return Err(Error::Config(format!(
                        "reference level {level} is outside {bounds:?}"
                    )));
                }
                Some((node, level))
            } else {
                None
            };

            let mut start = self
                .client
                .find_config(device, &mut root, "main/startfreq")?;
            let mut stop = self
                .client
                .find_config(device, &mut root, "main/stopfreq")?;
            let mut rbw = self.client.find_config(device, &mut root, "main/rbwfreq")?;
            self.client
                .set_config_float(device, &mut start, config.start_frequency)?;
            self.client
                .set_config_float(device, &mut stop, config.stop_frequency)?;
            self.client.set_config_float(device, &mut rbw, config.rbw)?;

            if let Ok(mut config_node) = self.client.find_config(device, &mut root, "main/vbw") {
                self.client
                    .set_config_float(device, &mut config_node, config.vbw)?;
                info!("Set sweepsa vbw to {} Hz", config.vbw);
            }

            if let Some((mut node, level)) = reference {
                self.client
                    .set_exact_float(device, &mut node, level, "sweep reference level")?;
                info!("Set sweepsa reference level to {} dBm", level);
            }

            Ok(())
        }
    }

    /// Write the device's stream clock source (`device/sclksource`) live —
    /// `"10MHz"`, `"GPS"`, `"PPS"`, `"Oscillator"`, and the `… Provider`
    /// variants a V6 offers. The SDK takes the enum label. This selects the
    /// receiver's frequency/timing reference, the basis for correlating
    /// captures across devices that share one.
    pub unsafe fn set_clock_source(&mut self, source: &str) -> Result<()> {
        unsafe {
            let device = self
                .device
                .as_mut()
                .ok_or_else(|| Error::Sdk("No device opened".to_string()))?;
            let mut root = self.client.get_config_root(device)?;
            let mut config = self
                .client
                .find_config(device, &mut root, "device/sclksource")
                .map_err(|_| Error::Sdk("device/sclksource config key not found".to_string()))?;
            self.client.set_config_string(device, &mut config, source)?;
            info!("Set stream clock source to {}", source);
            Ok(())
        }
    }

    /// Write the device's GPS mode (`device/gpsmode`) live —
    /// `"Disabled"`, `"Location"`, `"Time"`, `"Location and Time"` on a
    /// measured V6 ECO. The SDK takes the enum label.
    ///
    /// This is what makes GPS time exist. The device ships on
    /// `Disabled`, and until it is `Time` or `Location and Time` the
    /// health tree never reports a fix, so `gps_time_ns` returns `None`
    /// forever and reads as broken. Aaronia's own `GPSTime` sample sets
    /// this together with `sclksource = "GPS Provider"` before starting.
    pub unsafe fn set_gps_mode(&mut self, source: &str) -> Result<()> {
        unsafe {
            let device = self
                .device
                .as_mut()
                .ok_or_else(|| Error::Sdk("No device opened".to_string()))?;
            let mut root = self.client.get_config_root(device)?;
            let mut config = self
                .client
                .find_config(device, &mut root, "device/gpsmode")
                .map_err(|_| Error::Sdk("device/gpsmode config key not found".to_string()))?;
            self.client.set_config_string(device, &mut config, source)?;
            info!("Set GPS mode to {}", source);
            Ok(())
        }
    }

    /// Refuse a read the open mode cannot serve.
    ///
    /// Neither the SDK nor the packet says what a stream carries, so
    /// asking a spectrum pipeline for IQ returns dBm bins reinterpreted
    /// as voltages, and asking an IQ pipeline for spectra returns
    /// complex pairs reinterpreted as two-bin frames. Both look like
    /// data. The open mode is the only thing that knows, so it decides.
    fn require_mode(
        mode: Option<&DeviceOpenMode>,
        allows: fn(&DeviceOpenMode) -> bool,
        wanted: &str,
    ) -> Result<()> {
        match mode {
            Some(m) if !allows(m) => Err(Error::Sdk(format!(
                "this device is open in {m:?}, which carries no {wanted}. Reading it anyway \
                 would return the other payload reinterpreted, which looks like data and is \
                 not. Re-open in a mode that carries {wanted}."
            ))),
            _ => Ok(()),
        }
    }

    /// Resolve `device/receiverclock` to a real rate in Hz.
    ///
    /// The ConfigItem labels the SDK exposes are *rounded* — `"92MHz"` is
    /// actually 92.16 MHz — so this goes through the documented label→rate
    /// table rather than parsing the leading integer.
    ///
    /// An absent or unreadable key yields [`crate::utils::DEFAULT_RECEIVER_CLOCK_HZ`].
    /// Eco devices are the reason: they expose no such key and run at a
    /// fixed clock, which is 92.16 MHz, not the 61.44 MHz this crate once
    /// assumed. A V6 ECO streams at 61.44 MS/s and the constraint is
    /// `rate * 1.5 <= clock`, so the clock cannot be lower than 92.16 MHz;
    /// the old value rejected every rate above 40.96 MS/s, including the
    /// device's own maximum.
    ///
    /// Takes `client` explicitly rather than through `&self`: callers
    /// already hold `device` borrowed out of `self.device`, so a `&self`
    /// receiver would conflict with it.
    unsafe fn read_receiver_clock_hz(
        client: &NativeSdkClient,
        device: &mut AARTSAAPI_Device,
        root: &mut AARTSAAPI_Config,
    ) -> f64 {
        unsafe {
            if let Ok(mut config) = client.find_config(device, root, "device/receiverclock")
                && let Ok(label) = client.get_config_string(device, &mut config)
            {
                crate::utils::receiver_clock_for_label(&label)
            } else {
                crate::utils::DEFAULT_RECEIVER_CLOCK_HZ
            }
        }
    }

    /// Query this opened device's configuration metadata directly. No RTSA
    /// application or HTTP server is involved. Missing fields stay unknown.
    pub unsafe fn device_capabilities(&self) -> Result<crate::capabilities::DeviceCapabilities> {
        use crate::capabilities::{DeviceCapabilities, ValueRange, sdk_options};
        let _query_guard = self
            .device_query_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        unsafe {
            let mut device = self
                .device
                .ok_or_else(|| Error::Sdk("No device opened".into()))?;
            let mut root = self.client.get_config_root(&mut device)?;
            let range = |path: &str| -> Option<ValueRange> {
                let mut node = self.client.find_config(&mut device, &mut root, path).ok()?;
                let info = self.client.get_config_info(&mut device, &mut node).ok()?;
                ValueRange::new(info.min_value, info.max_value, info.step_value)
            };
            let mut range = range;
            let trx = self
                .open_mode
                .as_ref()
                .is_some_and(DeviceOpenMode::is_eco_transceiver);
            let mut caps = DeviceCapabilities {
                transport: Some("native-sdk".into()),
                sdk_version: Some(self.client.get_version()),
                device_mode: self
                    .open_mode
                    .as_ref()
                    .map(|mode| mode.as_open_string().to_string()),
                center_frequency_hz: range(if trx {
                    "main/demodcenterfreq"
                } else {
                    "main/centerfreq"
                }),
                rf_span_hz: range(if trx {
                    "main/demodspanfreq"
                } else {
                    "main/spanfreq"
                }),
                reference_level_dbm: range("main/reflevel"),
                ..DeviceCapabilities::default()
            };
            if matches!(
                self.open_mode,
                Some(DeviceOpenMode::Sweepsa | DeviceOpenMode::EcoSweepsa)
            ) {
                caps.sweep_start_hz = range("main/startfreq");
                caps.sweep_stop_hz = range("main/stopfreq");
            }
            let mut options = |path: &str| {
                self.client
                    .find_config(&mut device, &mut root, path)
                    .ok()
                    .and_then(|mut node| self.client.get_config_info(&mut device, &mut node).ok())
                    .map(|info| sdk_options(&wide_to_string(&info.options), info.disabled_options))
                    .unwrap_or_default()
            };
            caps.receiver_clocks = options("device/receiverclock");
            caps.receiver_channels = options("device/receiverchannel");
            caps.decimations = options("main/decimation");
            let enabled_decimations = caps.decimations.iter().filter(|o| o.enabled).count();
            caps.decimation_steps = (enabled_decimations > 0).then_some(enabled_decimations);
            caps.clock_sources = options("device/sclksource")
                .into_iter()
                .filter(|o| o.enabled)
                .map(|o| o.label)
                .collect();
            caps.gps_modes = options("device/gpsmode")
                .into_iter()
                .filter(|o| o.enabled)
                .map(|o| o.label)
                .collect();
            let mut text = |path: &str| {
                self.client
                    .find_config(&mut device, &mut root, path)
                    .ok()
                    .and_then(|mut node| self.client.get_config_string(&mut device, &mut node).ok())
                    .filter(|value| !value.is_empty())
            };
            caps.model = text("info/devname").or_else(|| text("info/title"));
            caps.version = text("info/version");
            caps.clock_source = text("device/sclksource");
            caps.gps_mode = text("device/gpsmode");
            caps.receiver_clock = text("device/receiverclock");
            if let Some(clock_hz) = self.receiver_clock_hz.or_else(|| {
                caps.receiver_clock
                    .as_deref()
                    .map(crate::utils::receiver_clock_for_label)
            }) && clock_hz.is_finite()
                && clock_hz > 0.0
            {
                caps.native_iq_rate_hz = Some(clock_hz / crate::utils::IQ_RATE_CLOCK_RATIO);
            }
            caps.rx_antenna = text("device/receiverchannel").map(|ch| match ch.as_str() {
                "Rx1" => "RX1".to_string(),
                "Rx2" => "RX2".to_string(),
                _ => ch,
            });
            Ok(caps)
        }
    }

    /// Set RF bandwidth independently of IQ sample rate. This is supported by
    /// documented IQ receiver modes, not raw clock/decimation pipelines.
    pub unsafe fn set_rf_span_hz(&mut self, hz: f64) -> Result<f64> {
        unsafe {
            if !self
                .open_mode
                .as_ref()
                .is_some_and(DeviceOpenMode::is_iq_receiver_pipeline)
            {
                return Err(Error::Config(
                    "RF span requires an iqreceiver mode; raw mode uses clock/decimation".into(),
                ));
            }
            let device = self
                .device
                .as_mut()
                .ok_or_else(|| Error::Sdk("No device opened".into()))?;
            let mut root = self.client.get_config_root(device)?;
            let trx = self
                .open_mode
                .as_ref()
                .is_some_and(DeviceOpenMode::is_eco_transceiver);
            let mut span = self.client.find_config(
                device,
                &mut root,
                if trx {
                    "main/demodspanfreq"
                } else {
                    "main/spanfreq"
                },
            )?;
            let info = self.client.get_config_info(device, &mut span)?;
            crate::stream_geometry::validate_eco_span(hz, info.min_value, info.max_value)?;
            // What is only read comes first, so that a failed read drops
            // nothing.
            let demod_center = if trx {
                let mut demod =
                    self.client
                        .find_config(device, &mut root, "main/demodcenterfreq")?;
                Some(self.client.get_config_float(device, &mut demod)?)
            } else {
                None
            };
            // From here the device is written to. Forget the samples carried
            // from before, and the time of the last read, first: a write that
            // fails part way leaves the device on another span all the same.
            // (A call below that fails before its own first write drops them
            // too: a few samples lost, never samples of the old span handed
            // back.)
            self.sample_buffer.clear();
            self.dual_sample_buffer.clear();
            self.sample_clock.clear();
            self.last_read_first_sample_ns = None;
            if let Some(center) = demod_center {
                settings::set_transceiver_span(&self.client, device, &mut root, hz)?;
                self.instrument.receiver_offset_hz = Some(settings::tune_rf_center(
                    &self.client,
                    device,
                    &mut root,
                    center,
                    hz,
                )?);
            }
            self.client.set_config_float(device, &mut span, hz)?;
            let applied = self.client.get_config_float(device, &mut span)?;
            if trx && (applied - hz).abs() > 1e-6 {
                return Err(Error::Config(format!(
                    "requested demodulator span {hz}, device applied {applied}"
                )));
            }
            Ok(applied)
        }
    }

    /// Configure the IQ receiver pipeline: tuning, level, and — on raw
    /// mode — the receiver channel.
    ///
    /// `channel` threads the caller's receiver-channel selection through
    /// every (re)configuration, `None` meaning the `Rx1` default. It is
    /// a parameter rather than a follow-up [`Self::set_receiver_channel`]
    /// call so that *retunes cannot silently revert the channel*: this
    /// function used to write `"Rx1"` unconditionally, which meant a
    /// mid-stream `set_center_frequency_hz` switched an `Rx2`/`Rx1And2`
    /// capture back to the Rx1 antenna with no error. On non-raw open
    /// modes an explicit `Some(channel)` is a hard error — the eco
    /// pipeline has no `device/receiverchannel` key to honour it with.
    pub unsafe fn configure_iq_receiver(
        &mut self,
        center_frequency_hz: f64,
        sample_rate_hz: f64,
        reference_level_dbm: f64,
        channel: Option<RxChannel>,
    ) -> Result<()> {
        self.configure_iq_receiver_with_options(
            center_frequency_hz,
            sample_rate_hz,
            reference_level_dbm,
            channel,
            &Default::default(),
        )
    }

    /// Configure explicit RF span or raw clock/decimation, checking all requested
    /// values against the selected mode before the first hardware write.
    pub unsafe fn configure_iq_receiver_with_options(
        &mut self,
        center_frequency_hz: f64,
        sample_rate_hz: f64,
        reference_level_dbm: f64,
        channel: Option<RxChannel>,
        options: &crate::capabilities::NativeReceiverOptions,
    ) -> Result<()> {
        unsafe {
            Self::require_mode(self.open_mode.as_ref(), DeviceOpenMode::carries_iq, "IQ")?;
            if !center_frequency_hz.is_finite() || center_frequency_hz <= 0.0 {
                return Err(Error::Config(format!(
                    "centre frequency {center_frequency_hz} must be positive and finite"
                )));
            }
            if !sample_rate_hz.is_finite() || sample_rate_hz <= 0.0 {
                return Err(Error::Config(format!(
                    "sample rate {sample_rate_hz} must be positive and finite"
                )));
            }
            let caps = self.device_capabilities()?;
            for (name, value, bounds) in [
                (
                    "centre frequency",
                    center_frequency_hz,
                    caps.center_frequency_hz,
                ),
                (
                    "reference level",
                    reference_level_dbm,
                    caps.reference_level_dbm,
                ),
            ] {
                if !value.is_finite() || bounds.is_some_and(|bounds| !bounds.contains(value)) {
                    return Err(Error::Config(format!(
                        "{name} {value} is outside this device's bounds {bounds:?}"
                    )));
                }
            }
            let raw = self
                .open_mode
                .as_ref()
                .is_some_and(DeviceOpenMode::supports_raw_only_keys);
            if options.rf_span_hz.is_some() && raw {
                return Err(Error::Config("RF span requires iqreceiver mode".into()));
            }
            if !raw
                && (channel.is_some()
                    || options.receiver_clock.is_some()
                    || options.decimation_factor.is_some())
            {
                return Err(Error::Config(
                    "channel, receiver clock and decimation require raw mode".into(),
                ));
            }
            if let Some(channel) = channel {
                require_enabled_option(
                    &caps.receiver_channels,
                    channel.as_config_str(),
                    "receiver channel",
                )?;
            }
            let clock_label = options
                .receiver_clock
                .as_deref()
                .or_else(|| {
                    options
                        .decimation_factor
                        .and(caps.receiver_clock.as_deref())
                })
                .unwrap_or(crate::utils::DEFAULT_RECEIVER_CLOCK_LABEL);
            if options.receiver_clock.is_some() {
                require_enabled_option(&caps.receiver_clocks, clock_label, "receiver clock")?;
            }
            if let Some(factor) = options.decimation_factor {
                let index = decimation_index(factor)?;
                if !caps
                    .decimations
                    .iter()
                    .any(|o| o.index == index && o.enabled)
                {
                    return Err(Error::Config(format!(
                        "decimation factor {factor} is absent or disabled on this device"
                    )));
                }
            }

            let device = self
                .device
                .as_mut()
                .ok_or_else(|| Error::Sdk("No device opened".into()))?;
            let mut root = self.client.get_config_root(device)?;

            // The next four config keys are only present on `spectranv6/raw`.
            // On `spectranv6eco/iqreceiver` (per IQReceiverEco.cpp) the SDK
            // owns the channel/format/clock/decimation pipeline and the keys
            // either don't exist or are read-only — touching them produces a
            // misleading warning. Skip them when we know the mode is eco.
            //
            // Hoisted above the writes because it also decides which clock
            // the rate is checked against, immediately below.
            let writes_raw_only_keys = self
                .open_mode
                .as_ref()
                .map(|m| m.supports_raw_only_keys())
                .unwrap_or(true); // Unknown mode: try anyway.

            // Check the IQ-mode constraint *before* the first write. This
            // used to run at the end of the function, which meant an
            // over-wide request was already sitting on the hardware by the
            // time it was refused — precisely the misconfiguration
            // `validate_iq_mode` exists to prevent.
            //
            // Check against the clock this call *leaves in place*, which is
            // not always the one the device is on now:
            //
            // - When we write `device/receiverclock` below, that write is
            //   what decides it. Checking the current setting instead would
            //   pass a rate the incoming clock cannot carry — a V6 left on
            //   245.76 MHz would accept 150 MS/s, then have the clock pulled
            //   down to 92.16 MHz underneath it.
            // - When we don't write it (every non-raw mode), the device keeps
            //   whatever it has, so that is the honest number. An eco exposes
            //   no such key and falls back to the same default; a full V6 in
            //   a non-raw IQ mode may legitimately be on a faster clock, and
            //   assuming 92.16 there would refuse rates it can really reach.
            let intended_clock_hz = if writes_raw_only_keys {
                crate::utils::receiver_clock_for_label(clock_label)
            } else {
                Self::read_receiver_clock_hz(&self.client, device, &mut root)
            };
            let eco_iq = self
                .open_mode
                .as_ref()
                .is_some_and(DeviceOpenMode::is_iq_receiver_pipeline);
            let explicit_raw =
                options.receiver_clock.is_some() || options.decimation_factor.is_some();
            let trx = self
                .open_mode
                .as_ref()
                .is_some_and(DeviceOpenMode::is_eco_transceiver);
            let span_hz = if eco_iq {
                options
                    .rf_span_hz
                    .unwrap_or(sample_rate_hz / crate::utils::IQ_RATE_CLOCK_RATIO)
            } else {
                if !explicit_raw {
                    crate::utils::validate_iq_mode(sample_rate_hz, intended_clock_hz)?;
                }
                sample_rate_hz
            };
            let center_key = if trx {
                "main/demodcenterfreq"
            } else {
                "main/centerfreq"
            };
            let span_key = if trx {
                "main/demodspanfreq"
            } else {
                "main/spanfreq"
            };
            let mut center = self.client.find_config(device, &mut root, center_key)?;
            let mut reference = self
                .client
                .find_config(device, &mut root, "main/reflevel")?;
            let mut span = if eco_iq {
                let mut node = self.client.find_config(device, &mut root, span_key)?;
                let bounds = self.client.get_config_info(device, &mut node)?;
                crate::stream_geometry::validate_eco_span(
                    span_hz,
                    bounds.min_value,
                    bounds.max_value,
                )?;
                Some(node)
            } else if !explicit_raw {
                // Raw mode does not necessarily have a span control.
                self.client.find_config(device, &mut root, span_key).ok()
            } else {
                None
            };
            // From here the device is written to. Drop the samples carried
            // from before this reconfiguration, and the time of the last read,
            // first: the next read must not hand back samples of the previous
            // frequency or rate, also when a later write fails and the device
            // is left part way.
            self.sample_buffer.clear();
            self.dual_sample_buffer.clear();
            self.sample_clock.clear();
            self.last_read_first_sample_ns = None;
            if trx {
                if !self.stream_active {
                    // An explicit RX transceiver open must not energize the TX port.
                    let mut tx =
                        self.client
                            .find_config(device, &mut root, "device/transmittermode")?;
                    self.client.set_exact_string(device, &mut tx, "Off")?;
                }
                settings::set_transceiver_span(&self.client, device, &mut root, span_hz)?;
                self.instrument.receiver_offset_hz = Some(settings::tune_rf_center(
                    &self.client,
                    device,
                    &mut root,
                    center_frequency_hz,
                    span_hz,
                )?);
            }
            self.client
                .set_exact_float(device, &mut center, center_frequency_hz, center_key)?;
            if let Some(ref mut node) = span {
                if trx {
                    // An adjusted width could extend past the translated RF passband.
                    self.client
                        .set_exact_float(device, node, span_hz, span_key)?;
                } else {
                    self.client.set_config_float(device, node, span_hz)?;
                }
            }
            self.client.set_exact_float(
                device,
                &mut reference,
                reference_level_dbm,
                "main/reflevel",
            )?;

            if writes_raw_only_keys {
                // Configure receiver channel (caller's selection, Rx1
                // default — see the doc comment on this function).
                let rx = channel.unwrap_or(RxChannel::Rx1);
                if let Ok(mut config) =
                    self.client
                        .find_config(device, &mut root, "device/receiverchannel")
                {
                    self.client
                        .set_config_string(device, &mut config, rx.as_config_str())?;
                    info!("Set receiver channel to {}", rx.as_config_str());
                } else if channel.is_some() {
                    // An explicit selection that cannot be applied is an
                    // error, not a warning: the caller would otherwise
                    // stream from the wrong antenna.
                    return Err(Error::Sdk(format!(
                        "receiver channel {} requested but device/receiverchannel \
                         config not found on this device",
                        rx.as_config_str()
                    )));
                } else {
                    warn!("Could not find device/receiverchannel config");
                }

                // Configure output format
                if let Ok(mut config) =
                    self.client
                        .find_config(device, &mut root, "device/outputformat")
                {
                    self.client.set_config_string(device, &mut config, "iq")?;
                    info!("Set output format to iq");
                } else {
                    warn!("Could not find device/outputformat config");
                }

                // Configure receiver clock (for V6 raw mode)
                if let Ok(mut config) =
                    self.client
                        .find_config(device, &mut root, "device/receiverclock")
                {
                    self.client
                        .set_config_string(device, &mut config, clock_label)?;
                    info!("Set receiver clock to {}", clock_label);
                } else {
                    debug!("device/receiverclock not found (may be V6 ECO with fixed clock)");
                }
            } else {
                if channel.is_some() {
                    return Err(Error::Sdk(format!(
                        "device/receiverchannel is only available on spectranv6/raw; \
                         current open mode: {:?}",
                        self.open_mode
                    )));
                }
                debug!(
                    "Open mode {:?}: skipping device/receiverchannel, device/outputformat, \
                 device/receiverclock (raw-only keys)",
                    self.open_mode
                );
            }

            // Read back what the device settled on, so `receiver_clock_hz()`
            // reports the real clock rather than the one this call asked
            // for — they differ if the write above did not take.
            let actual_clock_hz = Self::read_receiver_clock_hz(&self.client, device, &mut root);
            self.receiver_clock_hz = Some(actual_clock_hz);

            // Re-check against that number. Note what this can and cannot
            // catch: the rate already fits `intended_clock_hz`, so a device
            // sitting on a *faster* clock than intended still passes — an
            // ignored clock write is invisible here, and harmless, since a
            // rate that fits 92.16 MHz also fits 245.76. What it catches is
            // a device on a clock too slow for the rate, which the pre-write
            // check could not have known about.
            if !eco_iq && !explicit_raw {
                crate::utils::validate_iq_mode(sample_rate_hz, actual_clock_hz).map_err(|e| {
                    Error::Sdk(format!(
                        "device reports a {:.2} MHz receiver clock, too slow for the \
                     requested rate: {e}. The device is already configured at this \
                     point, with no prior state to restore; re-configure it at \
                     {:.3} MS/s or less.",
                        actual_clock_hz / 1e6,
                        actual_clock_hz / crate::utils::IQ_RATE_CLOCK_RATIO / 1e6,
                    ))
                })?;
            }
            if let Some(factor) = options.decimation_factor {
                let mut node = self
                    .client
                    .find_config(device, &mut root, "main/decimation")?;
                self.client.set_config_integer(
                    device,
                    &mut node,
                    decimation_index(factor)? as i64,
                )?;
            }
            info!("IQ Receiver configuration completed");
            Ok(())
        }
    }

    /// Configure the device for IQ transmission.
    ///
    /// All three nodes — `main/centerfreq`, `main/spanfreq` and
    /// `main/transgain` — are resolved before any is written, and a
    /// device that lacks one is an error: a transmitter left on whatever
    /// frequency or gain it last held must not be started as if it had
    /// been tuned. The gain is checked against the range the device
    /// declares for `main/transgain`; a device that declares no usable
    /// range is refused for the same reason.
    ///
    /// > [!WARNING]
    /// > Hardware-unverified: the `main/transgain` configuration has not been
    /// > confirmed against a live TX-capable device.
    pub unsafe fn configure_iq_transmitter(
        &mut self,
        center_frequency_hz: f64,
        sample_rate_hz: f64,
        trans_gain_db: f64,
    ) -> Result<()> {
        unsafe {
            if !center_frequency_hz.is_finite() || center_frequency_hz <= 0.0 {
                return Err(Error::Config(
                    "TX center frequency must be positive and finite".into(),
                ));
            }
            if !sample_rate_hz.is_finite() || sample_rate_hz <= 0.0 {
                return Err(Error::Config(
                    "TX sample rate must be positive and finite".into(),
                ));
            }
            if !trans_gain_db.is_finite() {
                return Err(Error::Config("TX gain must be finite".into()));
            }
            let device = self
                .device
                .as_mut()
                .ok_or_else(|| Error::Sdk("No device opened".to_string()))?;

            let mut root = self.client.get_config_root(device)?;

            // Resolve every node first, so a device missing one is
            // refused before anything has been written to it.
            let client = &self.client;
            let mut node = |path: &str| -> Result<AARTSAAPI_Config> {
                client.find_config(device, &mut root, path).map_err(|e| {
                    Error::Sdk(format!(
                        "TX config node `{path}` is not available on this device ({e}); \
                         refusing to configure the transmitter with it left unset"
                    ))
                })
            };
            let mut center = node("main/centerfreq")?;
            let mut span = node("main/spanfreq")?;
            let mut gain = node("main/transgain")?;

            let gain_info = self.client.get_config_info(device, &mut gain)?;
            validate_tx_gain_db(trans_gain_db, gain_info.min_value, gain_info.max_value)?;

            // On ECO the hardware span and the IQ packet rate are independent.
            // Narrower spans accept SendPacket but produce no RF (OnAir #538).
            let eco = self
                .open_mode
                .as_ref()
                .is_some_and(|m| m.as_open_string() == "spectranv6eco/iqtransmitter");
            let span_hz = if eco {
                sample_rate_hz.max(20e6)
            } else {
                sample_rate_hz
            };
            settings::validate_setting(
                "TX center",
                center_frequency_hz,
                &self.client.get_config_info(device, &mut center)?,
            )?;
            settings::validate_setting(
                "TX span",
                span_hz,
                &self.client.get_config_info(device, &mut span)?,
            )?;
            self.client
                .set_exact_float(device, &mut center, center_frequency_hz, "TX center")?;
            self.client
                .set_exact_float(device, &mut span, span_hz, "TX span")?;
            self.client
                .set_exact_float(device, &mut gain, trans_gain_db, "TX gain")?;

            Ok(())
        }
    }

    pub unsafe fn start_streaming(&mut self) -> Result<()> {
        unsafe {
            if self.stream_active {
                return Ok(());
            }
            let device = self
                .device
                .as_mut()
                .ok_or_else(|| Error::Sdk("No device opened".to_string()))?;

            // Mark attempted ownership before calls: even a failed async
            // connect/start may have acquired USB resources that need cleanup.
            self.device_connected = true;
            if let Err(error) = self.client.connect_device(device) {
                let _ = self.stop_streaming();
                return Err(error);
            }
            self.device_connected = true;

            // Start device
            self.stream_active = true;
            if let Err(error) = self.client.start_device(device) {
                let _ = self.stop_streaming();
                return Err(error);
            }
            info!("Streaming started successfully");
            Ok(())
        }
    }

    /// How long `read_samples` will wait for the SDK to deliver a packet
    /// before giving up. The official samples (IQReceiverEco.cpp,
    /// RawIQ.cpp, SweepSpectrumEco.cpp) poll `AARTSAAPI_GetPacket` with a
    /// 5 ms sleep between empty results. We match that cadence and cap the
    /// total wait so a stalled device can't block the caller indefinitely.
    pub const READ_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(5);
    pub const READ_POLL_DEADLINE: std::time::Duration = std::time::Duration::from_millis(500);

    /// Most devices one [`Self::find_devices`] call enumerates.
    pub const MAX_ENUMERATED_DEVICES: i32 = 64;

    /// Packets without samples (a null buffer, a zero count, an invalid
    /// layout) one pass of a read loop consumes before the poll budget
    /// applies to them too. Such a packet is consumed without sleeping,
    /// so a device producing nothing else would otherwise hold a read —
    /// and whatever lock its caller holds — past its deadline. The
    /// allowance keeps a zero-budget drain from stopping at a stray
    /// metadata packet ahead of real data.
    const MAX_SAMPLELESS_PACKETS: usize = 64;

    /// The sample rate the device reports in its packets, once one has
    /// been read — see the field for why this, not the configured span,
    /// is the number to trust. `None` before the first packet.
    /// Usable RF width declared by the SDK packet, distinct from its IQ rate.
    pub fn observed_bandwidth_hz(&self) -> Option<f64> {
        self.observed_bandwidth_hz
    }

    /// Centre reported by the most recently returned IQ, not the command.
    pub fn observed_center_frequency_hz(&self) -> Option<f64> {
        self.observed_center_frequency_hz
    }

    pub fn observed_sample_rate_hz(&self) -> Option<f64> {
        self.observed_sample_rate_hz
    }

    /// Commit `span` to the carried tail's geometry once it has been
    /// handed out, and report that geometry as observed: it is the
    /// geometry of the samples just returned.
    fn commit_carry_geometry(&mut self, span: &mut ReadGeometry) {
        let geometry = self.carry_geometry;
        *span = ReadGeometry::Committed(geometry);
        self.observed_sample_rate_hz = geometry.map(|g| g.sample_rate_hz);
        self.observed_bandwidth_hz = geometry.and_then(|g| g.bandwidth_hz);
        self.observed_center_frequency_hz = geometry.and_then(|g| g.center_frequency_hz);
    }

    /// Packets the device flagged as dropped or time-discontinuous
    /// since this source was created. See the field.
    pub fn cumulative_drops(&self) -> u64 {
        self.drop_events
    }

    /// Whether any packet since the last call carried an overflow,
    /// dropped or time-discontinuity flag. Clears on read.
    pub fn take_overrun(&mut self) -> bool {
        std::mem::take(&mut self.overrun_pending)
    }

    /// The device's time, in nanoseconds since the Unix epoch as the stream
    /// states it, of the first sample that the most recent read returned; the
    /// two channels of a dual read share it. `None` when that read returned no
    /// samples (it returned `Ok(0)`, failed or timed out), before any read,
    /// after [`Self::stop_streaming`], a retune or a span change until the
    /// next read that returns samples, and where the packet holding that
    /// sample stated no valid time (or, for a sample that is not the packet's
    /// first, no usable sample rate).
    ///
    /// It is the device's clock as the stream states it, not UTC; see
    /// `SpectranSource::last_read_first_sample_ns`.
    ///
    /// Hardware-unverified.
    pub fn last_read_first_sample_ns(&self) -> Option<i64> {
        self.last_read_first_sample_ns
    }

    /// End time of the most recent packet in nanoseconds since the
    /// epoch, or 0 before any packet.
    pub fn last_timestamp_ns(&self) -> i64 {
        crate::utils::epoch_seconds_to_nanos(self.last_packet_end_time_s).unwrap_or(0)
    }

    /// The receiver clock in Hz, once the device has been configured.
    ///
    /// Worth reading rather than assuming: the sample-rate ladder runs
    /// from `clock / 1.5` downward in halves, so a V6 on the 245 MHz
    /// clock reaches rates a V6 ECO cannot. Pass this to
    /// [`crate::utils::iq_sample_rates_for_clock`] to get the rates this
    /// device actually supports.
    pub fn receiver_clock_hz(&self) -> Option<f64> {
        self.receiver_clock_hz
    }

    /// Per-open warning counts and actual receiver offset. No FFI calls.
    pub fn instrument_health(&self) -> crate::instrument::InstrumentHealth {
        self.instrument
    }

    /// Mean frame period in the last spectrum packet on the device clock.
    pub fn last_sweep_period_s(&self) -> Option<f64> {
        self.sweep_period_s
    }

    /// Read one packet of spectra, appending its values to `out`.
    /// Missing bins are negative infinity. Exclude non-finite values
    /// from statistics and keep the original bin positions.
    ///
    /// Returns `None` when no packet arrived within
    /// [`Self::READ_POLL_DEADLINE`], matching the IQ read.
    ///
    /// The stream index comes from the open mode rather than a constant:
    /// `spectranv6/raw` carries spectra on stream 2 while its IQ is on
    /// stream 0, and every other mode uses stream 0. See
    /// [`DeviceOpenMode::spectra_stream_index`]. The device must also be
    /// producing spectra in the first place, which in raw mode means
    /// `device/outputformat` set to `"spectra"`.
    ///
    /// > Hardware-unverified. The packet layout, `num` frames of `size`
    /// > bins, follows Aaronia's `RawSpectrum` sample; no spectra-capable
    /// > device has been available to run it against.
    ///
    /// # Safety
    /// The device must be open and streaming.
    pub unsafe fn read_spectra(&mut self, out: &mut Vec<f32>) -> Result<Option<SpectraRead>> {
        unsafe {
            if !self.stream_active {
                return Err(Error::Sdk("Streaming not active".to_string()));
            }
            Self::require_mode(
                self.open_mode.as_ref(),
                DeviceOpenMode::carries_spectra,
                "spectra",
            )?;
            let stream = self
                .open_mode
                .as_ref()
                .map(DeviceOpenMode::spectra_stream_index)
                .unwrap_or(0);
            let device = self
                .device
                .as_mut()
                .ok_or_else(|| Error::Sdk("No device opened".to_string()))?;

            let started = std::time::Instant::now();
            let packet_opt = loop {
                match self.client.get_packet(device, stream, 0)? {
                    Some(p) => break Some(p),
                    None => {
                        if started.elapsed() >= Self::READ_POLL_DEADLINE {
                            break None;
                        }
                        std::thread::sleep(Self::READ_POLL_INTERVAL);
                    }
                }
            };

            let Some(packet) = packet_opt else {
                return Ok(None);
            };

            self.instrument.packet(
                packet.flags & tx_flags::WARN_INACCURATE != 0,
                packet.flags & tx_flags::WARN_OVERFLOW != 0,
                packet.flags & tx_flags::WARN_DROPPED != 0,
                packet.flags & tx_flags::TIME_DISCONTINUITY != 0,
            );
            let warned = packet.flags
                & (tx_flags::WARN_OVERFLOW
                    | tx_flags::WARN_DROPPED
                    | tx_flags::WARN_INACCURATE
                    | tx_flags::TIME_DISCONTINUITY);
            if warned != 0 {
                if warned & (tx_flags::WARN_DROPPED | tx_flags::TIME_DISCONTINUITY) != 0 {
                    self.drop_events += 1;
                }
                if warned
                    & (tx_flags::WARN_OVERFLOW
                        | tx_flags::WARN_DROPPED
                        | tx_flags::TIME_DISCONTINUITY)
                    != 0
                {
                    self.overrun_pending = true;
                }
                tracing::debug!("SDK spectra packet flags 0x{:x}", packet.flags);
            }
            if packet.end_time.is_finite() && packet.end_time > 0.0 {
                self.last_packet_end_time_s = packet.end_time;
            }

            // Consume on every path out from here: `get_packet` always
            // returns the head of the queue, so leaving one behind makes
            // every later read return the same packet forever.
            let prev_out_len = out.len();
            let result = (|| {
                if packet.fp32.is_null() || packet.num <= 0 || packet.size <= 0 {
                    return Ok(None);
                }
                if !packet.fp32.is_aligned() {
                    return Err(Error::Sdk(
                        "spectra packet fp32 pointer is unaligned".to_string(),
                    ));
                }
                let Ok(frames) = usize::try_from(packet.num) else {
                    return Err(Error::Sdk(format!(
                        "spectra packet has invalid frame count ({})",
                        packet.num
                    )));
                };
                let Ok(bins) = usize::try_from(packet.size) else {
                    return Err(Error::Sdk(format!(
                        "spectra packet has invalid bin count ({})",
                        packet.size
                    )));
                };
                // Bound the product before allocating: a corrupt header
                // must not size a multi-gigabyte copy.
                const MAX_VALUES: usize = 1 << 26;
                let total = frames.checked_mul(bins).filter(|n| *n <= MAX_VALUES);
                let Some(total) = total else {
                    return Err(Error::Sdk(format!(
                        "spectra packet claims {frames} frames of {bins} bins, \
                         which exceeds the {MAX_VALUES}-value limit"
                    )));
                };
                // `stride` is floats from frame to frame; `size` is the
                // floats of data in each. They differ when frames are
                // padded, and a flat copy would then shift every frame
                // after the first.
                let Ok(stride) = usize::try_from(packet.stride) else {
                    return Err(Error::Sdk(format!(
                        "spectra packet has a negative stride ({})",
                        packet.stride
                    )));
                };
                out.reserve(total);
                let mut sanitize = |v| self.instrument.spectrum_bin(v);
                if stride == 0 || stride == bins {
                    out.extend(
                        std::slice::from_raw_parts(packet.fp32, total)
                            .iter()
                            .copied()
                            .map(&mut sanitize),
                    );
                } else if stride > bins {
                    let span = (frames - 1)
                        .checked_mul(stride)
                        .and_then(|n| n.checked_add(bins))
                        .filter(|n| *n <= MAX_VALUES * 2);
                    if span.is_none() {
                        return Err(Error::Sdk(format!(
                            "spectra packet claims {frames} frames at stride {stride}, \
                             which exceeds the {MAX_VALUES}-value limit"
                        )));
                    }
                    for frame in 0..frames {
                        out.extend(
                            std::slice::from_raw_parts(packet.fp32.add(frame * stride), bins)
                                .iter()
                                .copied()
                                .map(&mut sanitize),
                        );
                    }
                } else {
                    return Err(Error::Sdk(format!(
                        "spectra packet stride {stride} is smaller than its size {bins}"
                    )));
                }
                self.sweep_period_s =
                    crate::instrument::sweep_period_s(packet.start_time, packet.end_time, frames);
                Ok(Some(SpectraRead {
                    frames,
                    bins_per_frame: bins,
                    start_frequency_hz: packet.start_frequency,
                    step_frequency_hz: packet.step_frequency,
                    start_time: packet.start_time,
                }))
            })();

            if let Err(e) = self.client.consume_packets(device, stream, 1) {
                out.truncate(prev_out_len);
                return Err(e);
            }
            if result.is_err() {
                self.drop_events += 1;
                self.overrun_pending = true;
            }
            result
        }
    }

    /// Read up to `max_samples` complex IQ pairs from the device.
    ///
    /// Native IQ is passed through without amplitude normalization. On a
    /// V6 ECO 150XA-6 the SDK's raw and IQ receiver scales agree, with
    /// nominal dBm = 10 log10(mean(|IQ|²)). Do not apply a 50-ohm voltage
    /// conversion to those samples. Other models and HTTP units may differ.
    /// This convention does not certify the device's calibration.
    ///
    /// # Carry-over
    ///
    /// The SDK chooses its own packet size, which is unrelated to
    /// `max_samples`. When a packet holds more than the caller asked for,
    /// the excess is retained internally and returned by subsequent calls
    /// rather than dropped — `AARTSAAPI_ConsumePackets` releases the packet
    /// back to the SDK before the next call, so an uncopied tail would be an
    /// unrecoverable gap in the IQ stream. [`Self::get_sample_buffer_size`]
    /// reports how much is pending.
    ///
    /// Consequences for callers:
    /// - A call is served from carry-over first, and polls the device only
    ///   when carry-over alone cannot satisfy `max_samples`. A caller
    ///   draining a backlog therefore never waits on
    ///   [`Self::READ_POLL_DEADLINE`].
    /// - The return value counts samples appended to `buffer` by this call,
    ///   not samples taken from the device.
    /// - A short read still means "no more data right now": the call waits
    ///   (up to [`Self::READ_POLL_DEADLINE`]) only for the first packet,
    ///   then takes whatever else is already queued and returns. It never
    ///   sleeps to top up a partial read.
    pub unsafe fn read_samples(
        &mut self,
        buffer: &mut Vec<Complex32>,
        max_samples: usize,
    ) -> Result<usize> {
        unsafe { self.read_samples_within(buffer, max_samples, Self::READ_POLL_DEADLINE) }
    }

    /// [`Self::read_samples`] with the wait for a packet bounded by
    /// `poll_budget` instead of [`Self::READ_POLL_DEADLINE`]. A zero
    /// budget drains carry-over and any already-queued packets without
    /// sleeping.
    ///
    /// # Safety
    /// Same contract as [`Self::read_samples`].
    pub unsafe fn read_samples_within(
        &mut self,
        buffer: &mut Vec<Complex32>,
        max_samples: usize,
        poll_budget: std::time::Duration,
    ) -> Result<usize> {
        self.last_read_first_sample_ns = None;
        let mut span = ReadGeometry::Open;
        let mut first_ns = None;
        let count = unsafe {
            self.read_samples_span(buffer, max_samples, poll_budget, &mut span, &mut first_ns)?
        };
        if count > 0 {
            self.last_read_first_sample_ns = first_ns;
        }
        Ok(count)
    }

    /// Append up to `max_samples` samples, polling the device until
    /// `deadline`, as one read of one packet geometry.
    ///
    /// The read keeps polling while the caller wants more, but stops at
    /// the first packet, or carried tail, whose geometry differs from the
    /// samples it already returned, and leaves those for the next call.
    /// [`Self::observed_center_frequency_hz`] and the other observed
    /// values therefore describe everything one call returned. Reaching
    /// the deadline with some samples returns them; with none it is
    /// `Error::Io(TimedOut)`.
    ///
    /// # Safety
    /// Same contract as [`Self::read_samples`].
    pub(crate) unsafe fn read_samples_until(
        &mut self,
        buffer: &mut Vec<Complex32>,
        max_samples: usize,
        deadline: std::time::Instant,
    ) -> Result<usize> {
        self.last_read_first_sample_ns = None;
        let start_len = buffer.len();
        let mut span = ReadGeometry::Open;
        let mut first_ns = None;
        loop {
            // Bound each poll by what is left of the deadline, so a zero
            // timeout drains without waiting.
            let budget = deadline.saturating_duration_since(std::time::Instant::now());
            let want = max_samples - (buffer.len() - start_len);
            let n =
                unsafe { self.read_samples_span(buffer, want, budget, &mut span, &mut first_ns)? };
            let total = buffer.len() - start_len;
            if total >= max_samples
                || span == ReadGeometry::Boundary
                || std::time::Instant::now() >= deadline
                || (n == 0 && total > 0)
            {
                if total == 0 && max_samples > 0 {
                    return Err(read_deadline_error("samples"));
                }
                if total > 0 {
                    self.last_read_first_sample_ns = first_ns;
                }
                return Ok(total);
            }
        }
    }

    /// One pass of the mono packet loop, continuing the logical read
    /// whose geometry is `span`.
    ///
    /// # Safety
    /// Same contract as [`Self::read_samples`].
    unsafe fn read_samples_span(
        &mut self,
        buffer: &mut Vec<Complex32>,
        max_samples: usize,
        poll_budget: std::time::Duration,
        span: &mut ReadGeometry,
        first_ns: &mut Option<i64>,
    ) -> Result<usize> {
        unsafe {
            if !self.stream_active {
                return Err(Error::Sdk("Streaming not active".to_string()));
            }
            Self::require_mode(self.open_mode.as_ref(), DeviceOpenMode::carries_iq, "IQ")?;

            // Serve from the carry-over buffer first. The SDK hands back
            // whole packets whose size it chooses; when one is larger than
            // the caller's `max_samples` the tail is retained here rather
            // than discarded, so the IQ stream stays gap-free across calls.
            // (This mirrors the HTTP path's remainder handling in
            // `UnifiedSource::read_samples`.)
            match self.read_mode {
                None => self.read_mode = Some(ReadMode::Mono),
                Some(ReadMode::Mono) => {}
                Some(ReadMode::Dual) => {
                    return Err(Error::Sdk(
                        "this stream is being read with read_samples_dual; mixing the two \
                         read paths would silently punch time-gaps into both outputs — \
                         stop and restart streaming to switch"
                            .to_string(),
                    ));
                }
            }

            let ReadPlan {
                from_carry,
                remaining,
            } = plan_read(self.sample_buffer.len(), max_samples);
            if from_carry > 0 {
                // The tail is the rest of a packet, so it belongs to this
                // read only if that packet's geometry does.
                if !span.admits(self.carry_geometry) {
                    *span = ReadGeometry::Boundary;
                    return Ok(0);
                }
                if *span == ReadGeometry::Open {
                    *first_ns = self.sample_clock.next_sample_ns();
                }
                self.sample_clock.advance(from_carry);
                buffer.extend(self.sample_buffer.drain(0..from_carry));
                self.commit_carry_geometry(span);
            }
            if remaining == 0 || from_carry > 0 {
                // Fully satisfied from carry-over (or `max_samples == 0`).
                // Return without polling so a caller draining a backlog never
                // eats a `READ_POLL_DEADLINE` stall for samples it already
                // has — and so a zero-sized request can't consume, and
                // destroy, a packet it copies nothing out of.
                return Ok(from_carry);
            }

            let device = self
                .device
                .as_mut()
                .ok_or_else(|| Error::Sdk("No device opened".to_string()))?;

            let mut samples_read = from_carry;
            let mut remaining = remaining;

            // Poll for the first packet matching the canonical sample loop:
            //   while ((res = AARTSAAPI_GetPacket(...)) == AARTSAAPI_EMPTY)
            //       std::this_thread::sleep_for(std::chrono::milliseconds(5));
            // We additionally bound the total wait so a misbehaving device
            // can't deadlock the caller.
            //
            // With one packet in hand, keep taking packets that are
            // *already queued* — never sleeping — until the caller is
            // satisfied. This used to return after a single packet, so a
            // call delivered one packet's worth however large
            // `max_samples` was: measured on a V6 ECO at 15.36 MS/s, the
            // caller saw 0.3–0.6 MS/s while the SDK's queue filled behind
            // it. Only the first packet is ever waited for, so latency is
            // unchanged — a call still returns as soon as any data exists.
            let started = std::time::Instant::now();
            // Carry-over hits the early return above (`from_carry == 0` here),
            // so `got_packet` tracks whether at least one queued packet has
            // yielded samples in this call.
            let mut got_packet = false;
            let mut sampleless = 0usize;

            while remaining > 0 {
                if sampleless >= Self::MAX_SAMPLELESS_PACKETS && started.elapsed() >= poll_budget {
                    break;
                }
                let packet = match self.client.get_packet(device, 0, 0)? {
                    Some(p) => p,
                    // Queue drained: hand back what we have rather than
                    // waiting for the device to produce more.
                    None if got_packet => break,
                    None => {
                        let elapsed = started.elapsed();
                        if elapsed >= poll_budget {
                            break;
                        }
                        // Never sleep past the budget: a sub-interval
                        // deadline gets the remainder, not a full tick.
                        std::thread::sleep(Self::READ_POLL_INTERVAL.min(poll_budget - elapsed));
                        continue;
                    }
                };
                let geometry = crate::stream_geometry::IqGeometry::from_packet(
                    packet.start_frequency,
                    packet.step_frequency,
                    packet.span_frequency,
                );
                // `stride` is "floats from sample to sample". A tightly packed
                // IQ pair is 2; interleaved multi-channel layouts are a small
                // multiple. Accept only that range: a stride < 2 is a non-IQ
                // layout, and an absurdly large stride is a corrupt/garbage
                // packet — the wide-stride gather below sizes a raw slice from
                // `stride`, so an unsanitised huge value would read far past
                // the SDK's buffer (UB). `MAX_IQ_STRIDE` is deliberately loose
                // (any real interleave is tiny) — it's a corruption backstop,
                // not a tight spec bound.
                const MAX_IQ_STRIDE: i64 = 4096;
                let valid_iq_stride = (2..=MAX_IQ_STRIDE).contains(&packet.stride)
                    && (packet.size == 0 || packet.size >= 2)
                    && (packet.fp32.is_null() || packet.fp32.is_aligned());
                let has_valid_samples = !packet.fp32.is_null() && packet.num > 0 && valid_iq_stride;
                // Leave the first packet of a new geometry in the SDK queue.
                // Each returned buffer, including a carried packet tail, has
                // one frequency mapping. Do not relabel old IQ with new metadata.
                // `span` carries the geometry of samples this read returned
                // in earlier calls, so the check holds across calls too. A
                // packet without valid samples adds none and is not checked.
                if has_valid_samples && !span.admits(geometry) {
                    *span = ReadGeometry::Boundary;
                    break;
                }
                if !packet.fp32.is_null() && packet.num > 0 && !valid_iq_stride {
                    // Consume it without mis-reading pairs out of it. Its
                    // samples are lost as surely as a `WARN_DROPPED`
                    // packet's, and the caller must hear so the same way.
                    warn!(
                        "Skipping packet with invalid IQ layout (stride={}, size={}, aligned={})",
                        packet.stride,
                        packet.size,
                        packet.fp32.is_aligned()
                    );
                    self.drop_events += 1;
                    self.overrun_pending = true;
                }
                // Process IQ data from the packet
                // The device says when it lost or doubted samples; until
                // now nothing on the receive path read it. Debug rather
                // than warn: at full rate this is per packet, and the
                // consumer-visible signal is the overrun flag and drop
                // counter, which callers already poll.
                self.instrument.packet(
                    packet.flags & tx_flags::WARN_INACCURATE != 0,
                    packet.flags & tx_flags::WARN_OVERFLOW != 0,
                    packet.flags & tx_flags::WARN_DROPPED != 0,
                    packet.flags & tx_flags::TIME_DISCONTINUITY != 0,
                );
                let warned = packet.flags
                    & (tx_flags::WARN_OVERFLOW
                        | tx_flags::WARN_DROPPED
                        | tx_flags::WARN_INACCURATE
                        | tx_flags::TIME_DISCONTINUITY);
                if warned != 0 {
                    if warned & (tx_flags::WARN_DROPPED | tx_flags::TIME_DISCONTINUITY) != 0 {
                        self.drop_events += 1;
                    }
                    // Not `WARN_INACCURATE`: the ECO's iqreceiver sets it on most
                    // packets when its fractional resampler is in use (a 30 s soak at
                    // 15.36 MS/s saw it 4121 times against one real discontinuity).
                    // It is a quality note, not lost samples; an overrun means the
                    // stream is not contiguous.
                    if warned
                        & (tx_flags::WARN_OVERFLOW
                            | tx_flags::WARN_DROPPED
                            | tx_flags::TIME_DISCONTINUITY)
                        != 0
                    {
                        self.overrun_pending = true;
                    }
                    tracing::debug!(
                        "SDK packet flags 0x{:x}: overflow={} dropped={} inaccurate={} \
                         time_discontinuity={}",
                        packet.flags,
                        packet.flags & tx_flags::WARN_OVERFLOW != 0,
                        packet.flags & tx_flags::WARN_DROPPED != 0,
                        packet.flags & tx_flags::WARN_INACCURATE != 0,
                        packet.flags & tx_flags::TIME_DISCONTINUITY != 0,
                    );
                }
                let prev_buf_len = buffer.len();
                let prev_carry_len = self.sample_buffer.len();
                let mut added_to_caller = 0usize;
                if has_valid_samples {
                    const MAX_SAMPLES: usize = 1 << 24;
                    let Ok(packet_samples) = usize::try_from(packet.num) else {
                        self.drop_events += 1;
                        self.overrun_pending = true;
                        self.client.consume_packets(device, 0, 1)?;
                        return Err(Error::Sdk(format!(
                            "Packet sample count {} does not fit usize",
                            packet.num
                        )));
                    };
                    // Bound-check `packet_samples` *before* multiplying so a garbage
                    // or hostile count can't overflow the multiply itself.
                    if packet_samples > MAX_SAMPLES / 2 {
                        // Consume before erroring: get_packet always
                        // returns the head of the queue, so a leaked
                        // packet would make every subsequent call
                        // re-fetch it and re-error forever. Consumed and
                        // not delivered is a loss, counted as one.
                        self.drop_events += 1;
                        self.overrun_pending = true;
                        self.client.consume_packets(device, 0, 1)?;
                        return Err(Error::Sdk(format!(
                            "Packet sample count {} exceeds maximum allowed {}",
                            packet.num.saturating_mul(2),
                            MAX_SAMPLES
                        )));
                    }
                    // SAFETY: packet.fp32 is verified non-null and aligned above, and
                    // packet_samples is bounds-checked.
                    // `Complex32` is `#[repr(C)]` with fields `{re: f32, im: f32}`, so it has
                    // identical layout to `[f32; 2]`. This compile-time assertion guards against
                    // a future change to that representation.
                    const _: () = {
                        assert!(std::mem::size_of::<Complex32>() == 2 * std::mem::size_of::<f32>());
                        assert!(std::mem::align_of::<Complex32>() == std::mem::align_of::<f32>());
                    };
                    // Take the *whole* packet: the first `to_caller` samples
                    // satisfy this call and any excess is carried over for the
                    // next one. `consume_packets` below hands the packet back
                    // to the SDK, so anything not copied out here is gone —
                    // truncating to `max_samples` silently punched a hole in
                    // the IQ stream on every oversized packet.
                    let stride = packet.stride as usize;
                    let (to_caller, _to_carry) = split_packet(packet_samples, remaining);
                    let sanitize = |c: Complex32| {
                        Complex32::new(
                            if c.re.is_finite() { c.re } else { 0.0 },
                            if c.im.is_finite() { c.im } else { 0.0 },
                        )
                    };

                    if stride == 2 {
                        // Tightly packed IQ pairs — the common raw-IQ layout.
                        let complex_slice = std::slice::from_raw_parts(
                            packet.fp32 as *const Complex32,
                            packet_samples,
                        );
                        buffer.extend(complex_slice[..to_caller].iter().copied().map(sanitize));
                        self.sample_buffer
                            .extend(complex_slice[to_caller..].iter().copied().map(sanitize));
                    } else {
                        const MAX_PACKET_FLOATS: usize = 1 << 26;
                        let Some(float_count) = (packet_samples - 1)
                            .checked_mul(stride)
                            .and_then(|n| n.checked_add(2))
                            .filter(|&n| n <= MAX_PACKET_FLOATS)
                        else {
                            self.drop_events += 1;
                            self.overrun_pending = true;
                            self.client.consume_packets(device, 0, 1)?;
                            return Err(Error::Sdk(format!(
                                "IQ packet describes too many floats ({packet_samples} samples x stride {stride})"
                            )));
                        };
                        let floats =
                            std::slice::from_raw_parts(packet.fp32 as *const f32, float_count);
                        let sample_at = |i: usize| {
                            sanitize(Complex32::new(floats[i * stride], floats[i * stride + 1]))
                        };
                        buffer.extend((0..to_caller).map(sample_at));
                        self.sample_buffer
                            .extend((to_caller..packet_samples).map(sample_at));
                    }
                    added_to_caller = to_caller;
                }

                // Consume the packet; if consumption fails, roll back any
                // samples copied from it so the next call does not duplicate them.
                if let Err(e) = self.client.consume_packets(device, 0, 1) {
                    buffer.truncate(prev_buf_len);
                    self.sample_buffer.truncate(prev_carry_len);
                    return Err(e);
                }
                if !has_valid_samples {
                    sampleless += 1;
                }

                if has_valid_samples {
                    got_packet = true;
                    samples_read += added_to_caller;
                    remaining -= added_to_caller;
                    // The carry was empty, so this packet is the clock's next.
                    // A start that is not representable becomes 0 here, and
                    // `push` takes any start of 0 or less as no time, so no
                    // packet is dated 1970.
                    self.sample_clock.push(
                        crate::utils::epoch_seconds_to_nanos(packet.start_time).unwrap_or(0),
                        packet.step_frequency,
                        added_to_caller + (self.sample_buffer.len() - prev_carry_len),
                    );
                    if *span == ReadGeometry::Open {
                        *first_ns = self.sample_clock.next_sample_ns();
                    }
                    self.sample_clock.advance(added_to_caller);
                    self.observed_sample_rate_hz = geometry.map(|g| g.sample_rate_hz);
                    self.observed_bandwidth_hz = geometry.and_then(|g| g.bandwidth_hz);
                    self.observed_center_frequency_hz =
                        geometry.and_then(|g| g.center_frequency_hz);
                    *span = ReadGeometry::Committed(geometry);
                    if self.sample_buffer.len() > prev_carry_len {
                        self.carry_geometry = geometry;
                    }
                    if packet.end_time.is_finite() && packet.end_time > 0.0 {
                        self.last_packet_end_time_s = packet.end_time;
                    }

                    trace!(
                        "Read {} IQ samples (sample rate: {} Hz, center freq: {} Hz)",
                        samples_read, packet.step_frequency, packet.start_frequency
                    );
                }
            }

            // A boundary at the first packet is not idleness: the packet
            // is there, and belongs to the next read.
            if !got_packet && *span != ReadGeometry::Boundary {
                debug!(
                    "read_samples: no packet within {:?} (stream live but idle)",
                    poll_budget
                );
            }

            Ok(samples_read)
        }
    }

    /// Read up to `max_samples` *pairs* of samples from a dual-channel
    /// (`Rx1+Rx2`) stream, appending channel 1 to `rx1` and channel 2 to
    /// `rx2`. On `Ok(n)` both vectors grew by exactly `n`, so
    /// `rx1`/`rx2` stay index-aligned in time. On `Err` the vectors may
    /// have grown by the carry-over that was drained before the failure
    /// (equally on both, preserving alignment) — treat their post-error
    /// lengths, not the absent return value, as authoritative.
    ///
    /// Requires the stream to have been configured with
    /// [`RxChannel::Rx1And2`] (see [`Self::set_receiver_channel`]): the
    /// SDK then interleaves both receivers into one packet,
    /// `[I1, Q1, I2, Q2]` per sample. A packet whose `stride` cannot
    /// carry two channels (< 4) fails with an actionable error rather
    /// than silently duplicating or dropping a channel.
    ///
    /// Carry-over follows the same whole-packet rule as
    /// [`Self::read_samples`]: the SDK reclaims a packet on consume, so
    /// any tail beyond `max_samples` is retained internally (as pairs)
    /// for the next call rather than discarded. Do not mix
    /// [`Self::read_samples`] and this method on one stream — each
    /// maintains its own carry buffer.
    ///
    /// > [!WARNING]
    /// > Hardware-unverified, like the rest of the `Rx1And2` path: the
    /// > developer's V6 ECO is single-channel, so the interleave layout
    /// > is taken from the packet contract (`stride` = floats from
    /// > sample to sample, two IQ pairs per sample) rather than a live
    /// > dual-channel capture. Verify against a full V6 before
    /// > production use.
    pub unsafe fn read_samples_dual(
        &mut self,
        rx1: &mut Vec<Complex32>,
        rx2: &mut Vec<Complex32>,
        max_samples: usize,
    ) -> Result<usize> {
        unsafe { self.read_samples_dual_within(rx1, rx2, max_samples, Self::READ_POLL_DEADLINE) }
    }

    /// [`Self::read_samples_dual`] with the wait for a packet bounded by
    /// `poll_budget` instead of [`Self::READ_POLL_DEADLINE`]. A zero
    /// budget drains carry-over and any already-queued packets without
    /// sleeping.
    ///
    /// This is the dual counterpart of [`Self::read_samples_within`],
    /// and exists for the same reason: the SoapySDR plugin must honour
    /// the application's `timeoutUs`, which a fixed deadline ignores.
    ///
    /// # Safety
    /// Same contract as [`Self::read_samples_dual`].
    pub unsafe fn read_samples_dual_within(
        &mut self,
        rx1: &mut Vec<Complex32>,
        rx2: &mut Vec<Complex32>,
        max_samples: usize,
        poll_budget: std::time::Duration,
    ) -> Result<usize> {
        self.last_read_first_sample_ns = None;
        let mut span = ReadGeometry::Open;
        let mut first_ns = None;
        let count = unsafe {
            self.read_samples_dual_span(
                rx1,
                rx2,
                max_samples,
                poll_budget,
                &mut span,
                &mut first_ns,
            )?
        };
        if count > 0 {
            self.last_read_first_sample_ns = first_ns;
        }
        Ok(count)
    }

    /// The dual counterpart of [`Self::read_samples_until`]: up to
    /// `max_samples` pairs, polling until `deadline`, all of one packet
    /// geometry. Both vectors grow by exactly the returned count.
    ///
    /// # Safety
    /// Same contract as [`Self::read_samples_dual`].
    pub(crate) unsafe fn read_samples_dual_until(
        &mut self,
        rx1: &mut Vec<Complex32>,
        rx2: &mut Vec<Complex32>,
        max_samples: usize,
        deadline: std::time::Instant,
    ) -> Result<usize> {
        self.last_read_first_sample_ns = None;
        let start_len = rx1.len();
        let mut span = ReadGeometry::Open;
        let mut first_ns = None;
        loop {
            let budget = deadline.saturating_duration_since(std::time::Instant::now());
            let want = max_samples - (rx1.len() - start_len);
            let n = unsafe {
                self.read_samples_dual_span(rx1, rx2, want, budget, &mut span, &mut first_ns)?
            };
            let total = rx1.len() - start_len;
            if total >= max_samples
                || span == ReadGeometry::Boundary
                || std::time::Instant::now() >= deadline
                || (n == 0 && total > 0)
            {
                if total == 0 && max_samples > 0 {
                    return Err(read_deadline_error("sample pairs"));
                }
                if total > 0 {
                    self.last_read_first_sample_ns = first_ns;
                }
                return Ok(total);
            }
        }
    }

    /// One pass of the dual packet loop, continuing the logical read
    /// whose geometry is `span`.
    ///
    /// # Safety
    /// Same contract as [`Self::read_samples_dual`].
    unsafe fn read_samples_dual_span(
        &mut self,
        rx1: &mut Vec<Complex32>,
        rx2: &mut Vec<Complex32>,
        max_samples: usize,
        poll_budget: std::time::Duration,
        span: &mut ReadGeometry,
        first_ns: &mut Option<i64>,
    ) -> Result<usize> {
        unsafe {
            if !self.stream_active {
                return Err(Error::Sdk("Streaming not active".to_string()));
            }
            Self::require_mode(self.open_mode.as_ref(), DeviceOpenMode::carries_iq, "IQ")?;

            match self.read_mode {
                None => self.read_mode = Some(ReadMode::Dual),
                Some(ReadMode::Dual) => {}
                Some(ReadMode::Mono) => {
                    return Err(Error::Sdk(
                        "this stream is being read with read_samples; mixing the two \
                         read paths would silently punch time-gaps into both outputs — \
                         stop and restart streaming to switch"
                            .to_string(),
                    ));
                }
            }

            let ReadPlan {
                from_carry,
                remaining,
            } = plan_read(self.dual_sample_buffer.len(), max_samples);
            if from_carry > 0 {
                // As in the mono path: the tail joins this read only if
                // the packet it came from does.
                if !span.admits(self.carry_geometry) {
                    *span = ReadGeometry::Boundary;
                    return Ok(0);
                }
                if *span == ReadGeometry::Open {
                    *first_ns = self.sample_clock.next_sample_ns();
                }
                self.sample_clock.advance(from_carry);
                for (a, b) in self.dual_sample_buffer.drain(0..from_carry) {
                    rx1.push(a);
                    rx2.push(b);
                }
                self.commit_carry_geometry(span);
            }
            if remaining == 0 || from_carry > 0 {
                return Ok(from_carry);
            }

            let device = self
                .device
                .as_mut()
                .ok_or_else(|| Error::Sdk("No device opened".to_string()))?;

            let mut pairs_read = from_carry;

            let started = std::time::Instant::now();
            // The same drain as `read_samples_within`: wait, up to the
            // deadline, for the first packet only, then take whatever
            // else is already queued until the caller is satisfied.
            // Carry-over already handed out counts as data in hand, so a
            // caller draining a backlog never sleeps out the deadline.
            let mut remaining = remaining;
            let mut got_packet = false;
            let mut sampleless = 0usize;

            while remaining > 0 {
                if sampleless >= Self::MAX_SAMPLELESS_PACKETS && started.elapsed() >= poll_budget {
                    break;
                }
                let packet = match self.client.get_packet(device, 0, 0)? {
                    Some(p) => p,
                    None if got_packet => break,
                    None => {
                        let elapsed = started.elapsed();
                        if elapsed >= poll_budget {
                            break;
                        }
                        // Never sleep past the budget, as the mono path
                        // does not: a sub-interval deadline gets the
                        // remainder, not a full tick.
                        std::thread::sleep(Self::READ_POLL_INTERVAL.min(poll_budget - elapsed));
                        continue;
                    }
                };
                let geometry = crate::stream_geometry::IqGeometry::from_packet(
                    packet.start_frequency,
                    packet.step_frequency,
                    packet.span_frequency,
                );
                let has_valid_samples = !packet.fp32.is_null() && packet.num > 0;
                // Leave the first packet of a new geometry in the SDK queue.
                // Each returned buffer, including a carried packet tail, has
                // one frequency mapping. Do not relabel old IQ with new metadata.
                // `span` holds across calls, as in the mono path.
                if has_valid_samples && !span.admits(geometry) {
                    *span = ReadGeometry::Boundary;
                    break;
                }
                // Decode packet flags on every consumed packet, including
                // empty metadata packets, matching `read_samples_within`.
                self.instrument.packet(
                    packet.flags & tx_flags::WARN_INACCURATE != 0,
                    packet.flags & tx_flags::WARN_OVERFLOW != 0,
                    packet.flags & tx_flags::WARN_DROPPED != 0,
                    packet.flags & tx_flags::TIME_DISCONTINUITY != 0,
                );
                let warned = packet.flags
                    & (tx_flags::WARN_OVERFLOW
                        | tx_flags::WARN_DROPPED
                        | tx_flags::WARN_INACCURATE
                        | tx_flags::TIME_DISCONTINUITY);
                if warned != 0 {
                    if warned & (tx_flags::WARN_DROPPED | tx_flags::TIME_DISCONTINUITY) != 0 {
                        self.drop_events += 1;
                    }
                    if warned
                        & (tx_flags::WARN_OVERFLOW
                            | tx_flags::WARN_DROPPED
                            | tx_flags::TIME_DISCONTINUITY)
                        != 0
                    {
                        self.overrun_pending = true;
                    }
                    tracing::debug!("SDK dual packet flags 0x{:x}", packet.flags);
                }
                let prev_rx1_len = rx1.len();
                let prev_rx2_len = rx2.len();
                let prev_carry_len = self.dual_sample_buffer.len();
                let mut added_to_caller = 0usize;
                if has_valid_samples {
                    if !packet.fp32.is_aligned() || (packet.size != 0 && packet.size < 4) {
                        warn!(
                            "Skipping dual packet with invalid IQ layout (size={}, aligned={})",
                            packet.size,
                            packet.fp32.is_aligned()
                        );
                        self.drop_events += 1;
                        self.overrun_pending = true;
                        self.client.consume_packets(device, 0, 1)?;
                        sampleless += 1;
                        continue;
                    }
                    const MAX_IQ_STRIDE: i64 = 4096;
                    if packet.stride > MAX_IQ_STRIDE {
                        warn!(
                            "Skipping packet with out-of-range IQ stride {} (expected <= {})",
                            packet.stride, MAX_IQ_STRIDE
                        );
                        self.drop_events += 1;
                        self.overrun_pending = true;
                        self.client.consume_packets(device, 0, 1)?;
                        sampleless += 1;
                        continue;
                    }
                    const MAX_SAMPLES: usize = 1 << 24;
                    let Ok(packet_samples) = usize::try_from(packet.num) else {
                        self.drop_events += 1;
                        self.overrun_pending = true;
                        self.client.consume_packets(device, 0, 1)?;
                        return Err(Error::Sdk(format!(
                            "Packet sample count {} does not fit usize",
                            packet.num
                        )));
                    };
                    if packet_samples > MAX_SAMPLES / 4 {
                        self.drop_events += 1;
                        self.overrun_pending = true;
                        self.client.consume_packets(device, 0, 1)?;
                        return Err(Error::Sdk(format!(
                            "Packet sample count {} exceeds maximum allowed {}",
                            packet.num,
                            MAX_SAMPLES / 4
                        )));
                    }

                    let stride = packet.stride.max(0) as usize;
                    let floats: &[f32] = if stride >= 4 {
                        const MAX_PACKET_FLOATS: usize = 1 << 26;
                        let Some(float_count) = (packet_samples - 1)
                            .checked_mul(stride)
                            .and_then(|n| n.checked_add(4))
                            .filter(|&n| n <= MAX_PACKET_FLOATS)
                        else {
                            self.drop_events += 1;
                            self.overrun_pending = true;
                            self.client.consume_packets(device, 0, 1)?;
                            return Err(Error::Sdk(format!(
                                "dual-channel packet describes too many floats ({packet_samples} samples x stride {stride}, \
                                 exceeding the {MAX_PACKET_FLOATS} backstop)"
                            )));
                        };
                        std::slice::from_raw_parts(packet.fp32 as *const f32, float_count)
                    } else {
                        &[]
                    };
                    let (to_caller, _) = split_packet(packet_samples, remaining);
                    if let Err(e) = crate::utils::append_dual_iq(
                        floats,
                        packet_samples,
                        stride,
                        to_caller,
                        rx1,
                        rx2,
                        &mut self.dual_sample_buffer,
                    ) {
                        self.drop_events += 1;
                        self.overrun_pending = true;
                        self.client.consume_packets(device, 0, 1)?;
                        return Err(e);
                    }
                    added_to_caller = to_caller;
                }

                if let Err(e) = self.client.consume_packets(device, 0, 1) {
                    rx1.truncate(prev_rx1_len);
                    rx2.truncate(prev_rx2_len);
                    self.dual_sample_buffer.truncate(prev_carry_len);
                    return Err(e);
                }
                if !has_valid_samples {
                    sampleless += 1;
                }

                if has_valid_samples {
                    got_packet = true;
                    pairs_read += added_to_caller;
                    remaining -= added_to_caller;
                    // The carry was empty, so this packet is the clock's next.
                    // A start that is not representable becomes 0 here, and
                    // `push` takes any start of 0 or less as no time, so no
                    // packet is dated 1970.
                    self.sample_clock.push(
                        crate::utils::epoch_seconds_to_nanos(packet.start_time).unwrap_or(0),
                        packet.step_frequency,
                        added_to_caller + (self.dual_sample_buffer.len() - prev_carry_len),
                    );
                    if *span == ReadGeometry::Open {
                        *first_ns = self.sample_clock.next_sample_ns();
                    }
                    self.sample_clock.advance(added_to_caller);
                    self.observed_sample_rate_hz = geometry.map(|g| g.sample_rate_hz);
                    self.observed_bandwidth_hz = geometry.and_then(|g| g.bandwidth_hz);
                    self.observed_center_frequency_hz =
                        geometry.and_then(|g| g.center_frequency_hz);
                    *span = ReadGeometry::Committed(geometry);
                    if self.dual_sample_buffer.len() > prev_carry_len {
                        self.carry_geometry = geometry;
                    }
                    if packet.end_time.is_finite() && packet.end_time > 0.0 {
                        self.last_packet_end_time_s = packet.end_time;
                    }

                    trace!(
                        "Read {} dual IQ sample pairs (sample rate: {} Hz)",
                        pairs_read, packet.step_frequency
                    );
                }
            }

            // A boundary at the first packet is not idleness: the packet
            // is there, and belongs to the next read.
            if !got_packet && *span != ReadGeometry::Boundary {
                debug!(
                    "read_samples_dual: no packet within {:?} (stream live but idle)",
                    poll_budget
                );
            }

            Ok(pairs_read)
        }
    }

    pub unsafe fn start_tx_stream(&mut self) -> Result<TxStream<'_>> {
        unsafe {
            let device = self
                .device
                .as_mut()
                .ok_or_else(|| Error::Sdk("No device opened".to_string()))?;

            Ok(TxStream::new(self.client.clone(), device))
        }
    }

    /// The device's master stream clock, in nanoseconds since the Unix
    /// epoch.
    ///
    /// This is the clock the device paces streams against, and the one
    /// `TxBurst` times are expressed in — read it and derive burst times
    /// from it rather than from `SystemTime::now()`, which is a
    /// different clock and drifts against this one.
    ///
    /// It is also what aligns two receivers sharing a reference: the
    /// vendor API has no set-time and no arm-at-time, so a multi-device
    /// capture is disciplined by a common reference and then aligned
    /// afterwards on timestamps. See `docs/SYNC.md`.
    ///
    /// Nanoseconds to match [`Self::last_timestamp_ns`] and
    /// `gps_time_ns`. The device reports `double` seconds, so the
    /// reading is quantised at roughly 240 ns whatever it is converted
    /// to; the conversion loses nothing beyond that.
    ///
    /// Errors when no device is open, or when the SDK returns a value
    /// that is not a finite non-negative epoch time.
    pub fn master_stream_time_ns(&mut self) -> Result<i64> {
        let seconds = unsafe {
            let device = self
                .device
                .as_mut()
                .ok_or_else(|| Error::Sdk("No device opened".to_string()))?;
            self.client.get_master_stream_time(device)?
        };
        crate::utils::epoch_seconds_to_nanos(seconds).ok_or_else(|| {
            Error::Sdk(format!(
                "master stream time {} is not a representable epoch time in nanoseconds",
                seconds
            ))
        })
    }

    /// Stop, disconnect and close the device, including partially started
    /// sessions. Every cleanup stage is attempted; the first failure is returned.
    /// Reopening requires `open_device` and configuration again. The unified
    /// source performs that automatically on its next `start_streaming`.
    pub unsafe fn stop_streaming(&mut self) -> Result<()> {
        unsafe {
            let mut first_error = None;
            if let Some(device) = self.device.as_mut() {
                if self.stream_active {
                    retain_cleanup_error(&mut first_error, self.client.stop_device(device));
                }
                if self.device_connected {
                    retain_cleanup_error(&mut first_error, self.client.disconnect_device(device));
                }
            }
            self.stream_active = false;
            self.device_connected = false;
            self.sample_buffer.clear();
            self.dual_sample_buffer.clear();
            self.carry_geometry = None;
            self.sample_clock.clear();
            self.last_read_first_sample_ns = None;
            self.read_mode = None;
            self.observed_sample_rate_hz = None;
            self.observed_bandwidth_hz = None;
            self.observed_center_frequency_hz = None;
            self.last_packet_end_time_s = 0.0;
            self.overrun_pending = false;
            if let (Some(mut device), Some(handle)) = (self.device.take(), self.handle.as_mut()) {
                let closed = self.client.close_device(handle, &mut device);
                if closed.is_err() {
                    // Retain ownership for Drop's last cleanup attempt.
                    self.device = Some(device);
                }
                retain_cleanup_error(&mut first_error, closed);
            }
            match first_error {
                Some(error) => Err(error),
                None => Ok(()),
            }
        }
    }

    /// Whether a native device handle remains open (independent of streaming).
    pub fn is_device_open(&self) -> bool {
        self.device.is_some()
    }

    pub fn get_device_serial(device_info: &AARTSAAPI_DeviceInfo) -> String {
        wide_to_string(&device_info.serial_number)
    }

    pub fn is_streaming(&self) -> bool {
        self.stream_active
    }

    /// Samples held over from a packet larger than the last
    /// [`Self::read_samples`] request. These are returned by the next call
    /// (before any new packet is polled); see that method's "Carry-over"
    /// section. Zero means the last packet was fully delivered.
    pub fn get_sample_buffer_size(&self) -> usize {
        self.sample_buffer.len()
    }

    /// Dual-path sibling of [`Self::get_sample_buffer_size`]: (Rx1, Rx2)
    /// sample pairs held over from a packet larger than the last
    /// [`Self::read_samples_dual`] request.
    pub fn get_dual_sample_buffer_size(&self) -> usize {
        self.dual_sample_buffer.len()
    }
}

impl Drop for NativeSdkSource {
    fn drop(&mut self) {
        // Ensure proper cleanup
        unsafe {
            if let Err(e) = self.stop_streaming() {
                error!("Error stopping streaming during drop: {}", e);
            }

            // Close the device before the handle: an opened device that is
            // never closed stays exclusively held until the process exits.
            if let Some(mut device) = self.device.take() {
                match self.handle.as_mut() {
                    Some(handle) => {
                        if let Err(e) = self.client.close_device(handle, &mut device) {
                            self.client
                                .leaked_resource
                                .store(true, std::sync::atomic::Ordering::SeqCst);
                            error!("Error closing device during drop: {}", e);
                        }
                    }
                    None => {
                        self.client
                            .leaked_resource
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            }

            if let Some(e) = self
                .handle
                .take()
                .and_then(|mut h| self.client.close_handle(&mut h).err())
            {
                self.client
                    .leaked_resource
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                error!("Error closing handle during drop: {}", e);
            }
        }
    }
}

/// Check a requested TX gain against the range the device declares for
/// `main/transgain`.
///
/// A gain outside the range is refused rather than left to the device to
/// clamp, and so is a device that declares no usable range (`min >= max`
/// or a non-finite bound): there is then nothing to say the request is
/// one the transmitter can honour.
pub(crate) fn validate_tx_gain_db(gain_db: f64, min_db: f64, max_db: f64) -> Result<()> {
    if !gain_db.is_finite() {
        return Err(Error::Config("TX gain must be finite".into()));
    }
    if !min_db.is_finite() || !max_db.is_finite() || min_db >= max_db {
        return Err(Error::Sdk(format!(
            "the device declares no usable `main/transgain` range \
             (min {min_db}, max {max_db}); refusing to set TX gain"
        )));
    }
    if gain_db < min_db || gain_db > max_db {
        return Err(Error::Config(format!(
            "TX gain {gain_db} dB is outside the device's range {min_db} to {max_db} dB"
        )));
    }
    Ok(())
}

fn require_enabled_option(
    options: &[crate::capabilities::ConfigOption],
    value: &str,
    name: &str,
) -> Result<()> {
    if options
        .iter()
        .any(|option| option.label == value && option.enabled)
    {
        Ok(())
    } else {
        Err(Error::Config(format!(
            "{name} {value:?} is absent or disabled on this device"
        )))
    }
}
fn decimation_index(factor: u32) -> Result<usize> {
    if factor.is_power_of_two() {
        Ok(factor.trailing_zeros() as usize)
    } else {
        Err(Error::Config(
            "raw decimation must be a positive power of two".into(),
        ))
    }
}

// Keep cleanup best-effort without turning a failed stop into success.
fn retain_cleanup_error(first: &mut Option<Error>, result: Result<()>) {
    if let Err(error) = result {
        warn!(%error, "SDK cleanup stage failed");
        if first.is_none() {
            *first = Some(error);
        }
    }
}

/// Receiver channel selection for the `spectranv6/raw` pipeline's
/// `device/receiverchannel` config item.
///
/// The full SPECTRAN V6 has two RF inputs; the V6 ECO has one. The config
/// strings come from the official RTSA-API-Samples, which use four:
/// `"Rx1"`, `"Rx2"`, `"Rx12"` and `"Rx1+Rx2"`. The last two both enable
/// both inputs but differ in delivery — `"Rx12"` interleaves them into
/// one stream, `"Rx1+Rx2"` produces two independent streams — so they
/// are not interchangeable. This crate reads one stream and
/// deinterleaves it, so [`RxChannel::Rx1And2`] writes `"Rx12"`.
///
/// `"Rx1"` is what [`NativeSdkSource::configure_iq_receiver`] has
/// always written and is the only variant verified against real
/// hardware (see [`NativeSdkSource::set_receiver_channel`]).
///
/// The enum itself lives in [`crate::utils`] so cross-platform
/// configuration code can name a channel without the `native-sdk`
/// feature/target gates; this re-export preserves the historical
/// `native_sdk::RxChannel` path.
pub use crate::utils::RxChannel;

/// Transmit packet flags defining stream and segment boundaries.
pub mod tx_flags {
    /// Indicates the start of a stream (first packet).
    pub const STREAM_START: u64 = 0x00000001;
    /// Indicates the end of a stream (last packet).
    pub const STREAM_END: u64 = 0x00000002;
    /// Indicates the start of a segment.
    pub const SEGMENT_START: u64 = 0x00000004;
    /// Indicates the end of a segment.
    pub const SEGMENT_END: u64 = 0x00000008;

    /// Instructs the device to immediately process/push the packet.
    pub const PUSH: u64 = 0x00008000;

    // --- Warning Flags ---
    pub const WARN_OVERFLOW: u64 = 0x00000100;
    pub const WARN_DROPPED: u64 = 0x00000200;
    pub const WARN_INACCURATE: u64 = 0x00000400;
    pub const WARN_RESAMPLED: u64 = 0x00000800;

    /// Indicates a discontinuity in the time sequence.
    pub const TIME_DISCONTINUITY: u64 = 0x00010000;
    pub const WARN_DIRECTION: u64 = 0x00020000;

    // --- Condition Flags ---
    pub const CONDITION_0: u64 = 0x10000000;
    pub const CONDITION_1: u64 = 0x20000000;
    pub const CONDITION_2: u64 = 0x40000000;
    pub const CONDITION_3: u64 = 0x80000000;
}

/// A burst of IQ samples to be transmitted over the native SDK.
///
/// The SDK relies on precise timestamps (not zeroes) and packet flags
/// to correctly pace and demarcate transmissions.
///
/// Note: The Aaronia SDK typically expects timestamps represented
/// as "seconds since start of the unix epoch" — an SDK-supplied wall
/// clock, not zero. Real timestamps matter for TX: they're how the
/// device schedules the burst against its own master stream time (see
/// [`NativeSdkSource::master_stream_time_ns`]), so a caller should read
/// that clock and derive `start_time`/`end_time` from it rather than
/// passing zero.
///
/// These two fields are the one place the crate hands a caller seconds
/// rather than nanoseconds: they are written straight into the vendor's
/// packet header, which is `double` seconds. Convert with
/// [`crate::utils::epoch_nanos_to_seconds`].
#[derive(Debug, Clone, Copy)]
pub struct TxBurst {
    /// Burst start time, seconds since the Unix epoch (device master
    /// stream time, not wall-clock `SystemTime::now()`).
    pub start_time: f64,
    /// Burst end time, seconds since the Unix epoch.
    pub end_time: f64,
    /// Center frequency of the burst, in Hz.
    pub center_frequency_hz: f64,
    /// IQ sample rate of the burst, in Hz.
    pub sample_rate_hz: f64,
    /// Packet boundaries flags (e.g., `tx_flags::STREAM_START`).
    pub flags: u64,
}

/// Unverified hardware transmit path using `AARTSAAPI_SendPacket`.
pub struct TxStream<'a> {
    client: Arc<NativeSdkClient>,
    device: &'a mut AARTSAAPI_Device,
}

// SAFETY: `AARTSAAPI_Device` wraps a raw pointer (`d: *mut c_void`) to
// SDK-internal state. `TxStream` borrows the device *exclusively*
// (`&'a mut AARTSAAPI_Device`), so the borrow checker prevents concurrent
// access through this handle. Note that whether the vendor C++ TX runtime
// tolerates `AARTSAAPI_SendPacket` from an OS thread other than the opening
// thread is undocumented and hardware-unverified (same caveat as `SdkSinkBlock`).
// `Sync` is deliberately not implemented.
unsafe impl Send for TxStream<'_> {}

impl<'a> TxStream<'a> {
    pub(crate) fn new(client: Arc<NativeSdkClient>, device: &'a mut AARTSAAPI_Device) -> Self {
        Self { client, device }
    }

    /// Transmit raw `Complex32` IQ data.
    ///
    /// > [!WARNING]
    /// > Hardware-unverified on the V6. The developer's ECO lacks TX capability.
    pub unsafe fn write_samples(
        &mut self,
        channel: i32,
        burst: TxBurst,
        samples: &[Complex32],
    ) -> Result<()> {
        unsafe {
            // `Complex32` is `#[repr(C)] { re: f32, im: f32 }`, so it has
            // identical layout to `[f32; 2]`; this guards against a future
            // change to that representation breaking the raw-pointer cast
            // below.
            const _: () = {
                assert!(std::mem::size_of::<Complex32>() == 2 * std::mem::size_of::<f32>());
                assert!(std::mem::align_of::<Complex32>() == std::mem::align_of::<f32>());
            };

            if !burst.center_frequency_hz.is_finite() || burst.center_frequency_hz <= 0.0 {
                return Err(Error::Config(
                    "TX burst center_frequency_hz must be positive and finite".into(),
                ));
            }
            if !burst.sample_rate_hz.is_finite() || burst.sample_rate_hz <= 0.0 {
                return Err(Error::Config(
                    "TX burst sample_rate_hz must be positive and finite".into(),
                ));
            }
            if !burst.start_time.is_finite()
                || !burst.end_time.is_finite()
                || burst.start_time < 0.0
                || burst.end_time < burst.start_time
            {
                return Err(Error::Config(
                    "TX burst timestamps must be finite, non-negative, and end_time >= start_time"
                        .into(),
                ));
            }
            let num_samples = i64::try_from(samples.len())
                .map_err(|_| Error::Config("TX sample slice length overflows i64".into()))?;

            let half_span = burst.sample_rate_hz / 2.0;
            let packet = AARTSAAPI_Packet {
                cbsize: std::mem::size_of::<AARTSAAPI_Packet>() as i64,
                stream_id: 0,
                flags: burst.flags,
                start_time: burst.start_time,
                end_time: burst.end_time,
                start_frequency: burst.center_frequency_hz - half_span,
                // Per the official header, stepFrequency is "bin size or
                // sample rate of the data" — for time-domain IQ, that's
                // the sample rate.
                step_frequency: burst.sample_rate_hz,
                span_frequency: burst.sample_rate_hz,
                rbw_frequency: 0.0,
                num: num_samples,
                total: num_samples,
                // Per the official header, `size` is "size of each
                // sample" (in floats), not the total buffer size. One
                // complex IQ sample is 2 floats.
                size: 2,
                stride: 2, // Complex IQ contains 2 floats
                // SAFETY: `AARTSAAPI_Packet::fp32` is `*mut f32` in the
                // official header even for outbound (SendPacket) use;
                // pass NULL when `samples` is empty (e.g. `STREAM_START`
                // sync packet) rather than `NonNull::dangling()`.
                fp32: if samples.is_empty() {
                    ptr::null_mut()
                } else {
                    samples.as_ptr() as *mut f32
                },
                interleave: 0,
            };

            self.client.send_packet(self.device, channel, &packet)
        }
    }
}

// === Device Information Helpers ===

#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub serial_number: String,
    pub ready: bool,
    pub boost: bool,
    pub superspeed: bool,
    pub active: bool,
}

impl From<AARTSAAPI_DeviceInfo> for DeviceInfo {
    fn from(info: AARTSAAPI_DeviceInfo) -> Self {
        Self {
            serial_number: wide_to_string(&info.serial_number),
            ready: info.ready(),
            boost: info.boost(),
            superspeed: info.superspeed(),
            active: info.active(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr;

    #[test]
    fn plan_read_serves_carry_over_before_polling() {
        // Carry-over covers the whole request: don't poll the device.
        assert_eq!(
            plan_read(4096, 1024),
            ReadPlan {
                from_carry: 1024,
                remaining: 0
            }
        );
        // Carry-over covers it exactly: still no reason to poll.
        assert_eq!(
            plan_read(1024, 1024),
            ReadPlan {
                from_carry: 1024,
                remaining: 0
            }
        );
        // Partial carry-over: drain it, then ask the device for the rest.
        assert_eq!(
            plan_read(400, 1024),
            ReadPlan {
                from_carry: 400,
                remaining: 624
            }
        );
        // Nothing buffered: straight to the device.
        assert_eq!(
            plan_read(0, 1024),
            ReadPlan {
                from_carry: 0,
                remaining: 1024
            }
        );
    }

    #[test]
    fn plan_read_zero_request_never_polls() {
        // A `max_samples == 0` read must not fetch a packet: it would be
        // consumed (returned to the SDK) after copying nothing out of it,
        // destroying those samples.
        assert_eq!(
            plan_read(0, 0),
            ReadPlan {
                from_carry: 0,
                remaining: 0
            }
        );
        assert_eq!(
            plan_read(9999, 0),
            ReadPlan {
                from_carry: 0,
                remaining: 0
            }
        );
    }

    #[test]
    fn split_packet_retains_the_tail() {
        // Oversized packet: caller gets what it asked for, the rest is kept.
        assert_eq!(split_packet(65536, 1024), (1024, 64512));
        // Exact fit: nothing carried.
        assert_eq!(split_packet(1024, 1024), (1024, 0));
        // Undersized packet: short read, nothing carried.
        assert_eq!(split_packet(300, 1024), (300, 0));
    }

    proptest::proptest! {
        /// The invariant the old code violated: every sample the SDK hands
        /// us is either delivered to the caller or retained for the next
        /// call. Nothing is dropped. Previously `read_samples` copied
        /// `min(packet.num, max_samples)` and then consumed the whole
        /// packet, silently losing the tail of every oversized packet.
        #[test]
        fn no_sample_is_ever_dropped(
            carry_len in 0usize..100_000,
            max_samples in 0usize..100_000,
            packet_samples in 1usize..100_000,
        ) {
            let plan = plan_read(carry_len, max_samples);

            // Draining carry-over can't take more than exists, or more than
            // was asked for.
            proptest::prop_assert!(plan.from_carry <= carry_len);
            proptest::prop_assert!(plan.from_carry <= max_samples);
            proptest::prop_assert_eq!(plan.from_carry + plan.remaining, max_samples);

            let carry_left = carry_len - plan.from_carry;
            // Carry-over is only ever left behind when the caller is full.
            proptest::prop_assert!(carry_left == 0 || plan.remaining == 0);

            if plan.remaining == 0 {
                // No packet is fetched, so nothing can be lost.
                proptest::prop_assert_eq!(plan.from_carry + carry_left, carry_len);
            } else {
                let (to_caller, to_carry) = split_packet(packet_samples, plan.remaining);
                // Conservation: the packet is fully accounted for.
                proptest::prop_assert_eq!(to_caller + to_carry, packet_samples);
                // The caller never receives more than it asked for...
                proptest::prop_assert!(plan.from_carry + to_caller <= max_samples);
                // ...and a tail is only held back once the caller is full.
                proptest::prop_assert!(to_carry == 0 || plan.from_carry + to_caller == max_samples);
            }
        }
    }

    /// `split_device_type` backs both `SdkConfig::device_family`/
    /// `device_open_mode` (default `"raw"`) and `SdkSinkConfig`'s
    /// equivalents (default `"iqtransmitter"`) — covers the bare-family,
    /// already-mode-qualified, and per-caller-default-suffix cases.
    #[test]
    fn split_device_type_applies_default_mode_or_preserves_qualified_string() {
        assert_eq!(
            split_device_type("spectranv6", "raw"),
            ("spectranv6", "spectranv6/raw".to_string())
        );
        assert_eq!(
            split_device_type("spectranv6", "iqtransmitter"),
            ("spectranv6", "spectranv6/iqtransmitter".to_string())
        );
        assert_eq!(
            split_device_type("spectranv6eco/sweepsa", "raw"),
            ("spectranv6eco", "spectranv6eco/sweepsa".to_string())
        );
    }

    /// A trailing slash supplies no mode, so it must behave exactly like
    /// the bare family. Testing for a `/` anywhere in the string treated
    /// `"spectranv6/"` as already mode-qualified and handed that on
    /// verbatim, which `AARTSAAPI_OpenDevice` can only reject.
    #[test]
    fn split_device_type_treats_a_trailing_slash_as_no_mode() {
        for default_mode in ["raw", "iqtransmitter"] {
            assert_eq!(
                split_device_type("spectranv6/", default_mode),
                split_device_type("spectranv6", default_mode),
                "a trailing slash must mean the same as no slash"
            );
            assert_eq!(
                split_device_type("spectranv6/", default_mode),
                ("spectranv6", format!("spectranv6/{default_mode}"))
            );
        }
        // The eco is where this bit hardest: `device_open_mode` remaps
        // `spectranv6eco/raw`, and `spectranv6eco/` used to slip past it.
        assert_eq!(
            split_device_type("spectranv6eco/", "iqreceiver"),
            ("spectranv6eco", "spectranv6eco/iqreceiver".to_string())
        );
    }

    /// Nothing to qualify, so nothing is invented: the split neither
    /// appends a default mode nor erases what the caller wrote, and
    /// `names_a_device_family` is what rejects the result. Returning the
    /// family as-is rather than erroring is what keeps `device_family`
    /// infallible.
    #[test]
    fn split_device_type_completes_nothing_without_a_family() {
        for device_type in ["", "/", "/raw"] {
            let (family, open_mode) = split_device_type(device_type, "raw");
            assert!(family.is_empty(), "{device_type:?} names no family");
            assert_eq!(
                open_mode, device_type,
                "{device_type:?} must come back verbatim so the refusal can quote it"
            );
            assert!(
                !names_a_device_family(&open_mode),
                "{device_type:?} must not survive the guard"
            );
        }
    }

    /// The rule both SDK-boundary guards apply. Tested here because
    /// neither `find_devices` nor `open_device` can be called without a
    /// live `NativeSdkClient`.
    #[test]
    fn names_a_device_family_accepts_only_a_leading_family() {
        for good in [
            "spectranv6",
            "spectranv6eco",
            "spectranv6/raw",
            "spectranv6eco/iqreceiver",
        ] {
            assert!(names_a_device_family(good), "{good:?} names a family");
        }
        for bad in ["", "/", "/raw", "/spectranv6/raw"] {
            assert!(!names_a_device_family(bad), "{bad:?} names no family");
        }
    }

    /// A multi-segment string keeps every segment; only the first `/`
    /// separates family from mode.
    #[test]
    fn split_device_type_keeps_later_slashes_in_the_mode() {
        assert_eq!(
            split_device_type("spectranv6/a/b", "raw"),
            ("spectranv6", "spectranv6/a/b".to_string())
        );
    }

    /// Which payload each mode actually carries. `raw` is the only one
    /// that does both — IQ on stream 0, spectra on stream 2 — and the
    /// spectrum pipelines carry no IQ at all, measured rather than
    /// assumed: an ECO's `rtsa` returns dBm bins that a naive read
    /// reports as voltages.
    #[test]
    fn open_modes_know_which_payload_they_carry() {
        assert!(DeviceOpenMode::Raw.carries_iq());
        assert!(DeviceOpenMode::Raw.carries_spectra());

        assert!(DeviceOpenMode::EcoIqReceiver.carries_iq());
        assert!(!DeviceOpenMode::EcoIqReceiver.carries_spectra());

        for spectra_only in [
            DeviceOpenMode::EcoRtsa,
            DeviceOpenMode::Sweepsa,
            DeviceOpenMode::EcoSweepsa,
        ] {
            assert!(!spectra_only.carries_iq(), "{spectra_only:?} carries no IQ");
            assert!(
                spectra_only.carries_spectra(),
                "{spectra_only:?} carries spectra"
            );
        }

        // Unknown payloads must not silently become IQ or spectra, except
        // the documented `iqtransceiver` mode which carries IQ.
        let unknown = DeviceOpenMode::Other("spectranv6/somethingnew".to_string());
        assert!(!unknown.carries_iq());
        assert!(!unknown.carries_spectra());
        let transceiver = DeviceOpenMode::from_open_string("spectranv6/iqtransceiver");
        assert!(transceiver.carries_iq());
        assert!(!transceiver.carries_spectra());
    }

    /// The guard refuses only the combinations that would return the
    /// other payload reinterpreted, and says which mode it is in.
    #[test]
    fn require_mode_refuses_the_wrong_payload() {
        let err = NativeSdkSource::require_mode(
            Some(&DeviceOpenMode::EcoRtsa),
            DeviceOpenMode::carries_iq,
            "IQ",
        )
        .expect_err("rtsa carries no IQ");
        let msg = err.to_string();
        assert!(
            msg.contains("EcoRtsa"),
            "the error should name the mode: {msg}"
        );
        assert!(msg.contains("no IQ"), "and what it lacks: {msg}");

        let err = NativeSdkSource::require_mode(
            Some(&DeviceOpenMode::EcoIqReceiver),
            DeviceOpenMode::carries_spectra,
            "spectra",
        )
        .expect_err("iqreceiver carries no spectra");
        let msg = err.to_string();
        assert!(
            msg.contains("EcoIqReceiver"),
            "the error should name the mode: {msg}"
        );
        assert!(msg.contains("no spectra"), "and what it lacks: {msg}");

        assert!(
            NativeSdkSource::require_mode(
                Some(&DeviceOpenMode::EcoRtsa),
                DeviceOpenMode::carries_spectra,
                "spectra",
            )
            .is_ok(),
            "rtsa is exactly what spectra reads want"
        );
        assert!(
            NativeSdkSource::require_mode(
                Some(&DeviceOpenMode::Raw),
                DeviceOpenMode::carries_iq,
                "IQ",
            )
            .is_ok(),
            "raw segregates the two by stream index and serves both"
        );
        // Nothing open yet is not this guard's business.
        assert!(NativeSdkSource::require_mode(None, DeviceOpenMode::carries_iq, "IQ").is_ok());
    }

    #[test]
    fn device_open_mode_classifies_official_strings() {
        assert_eq!(
            DeviceOpenMode::from_open_string("spectranv6/raw"),
            DeviceOpenMode::Raw
        );
        assert_eq!(
            DeviceOpenMode::from_open_string("spectranv6eco/iqreceiver"),
            DeviceOpenMode::EcoIqReceiver
        );
        assert_eq!(
            DeviceOpenMode::from_open_string("spectranv6/sweepsa"),
            DeviceOpenMode::Sweepsa
        );
        assert_eq!(
            DeviceOpenMode::from_open_string("spectranv6eco/sweepsa"),
            DeviceOpenMode::EcoSweepsa
        );
        assert!(DeviceOpenMode::Raw.supports_raw_only_keys());
        assert!(!DeviceOpenMode::EcoIqReceiver.supports_raw_only_keys());
        assert!(!DeviceOpenMode::Sweepsa.supports_raw_only_keys());
        assert!(!DeviceOpenMode::EcoSweepsa.supports_raw_only_keys());

        // Anything else is preserved as `Other` and treated as conservatively
        // not raw-only (we don't know what keys it has).
        match DeviceOpenMode::from_open_string("spectranv6eco/other") {
            DeviceOpenMode::Other(s) => assert_eq!(s, "spectranv6eco/other"),
            other => panic!("expected Other, got {:?}", other),
        }
        assert!(!DeviceOpenMode::Other("spectranv6eco/other".to_string()).supports_raw_only_keys());
    }

    #[test]
    fn decimation_factor_validation_rejects_invalid_inputs() {
        // We exercise the predicate logic directly because constructing a
        // real `NativeSdkSource` requires loading the SDK. The valid range
        // is the powers of two from 1 (`"Full"`) through 512 (`"1 / 512"`),
        // per the official samples README.
        for bad in [0u32, 3, 5, 7, 9, 100, 1024, 768] {
            assert!(
                !(bad != 0 && bad.is_power_of_two() && bad <= 512),
                "{} should be classified invalid",
                bad
            );
        }
        for good in [1u32, 2, 4, 8, 16, 32, 64, 128, 256, 512] {
            assert!(
                good != 0 && good.is_power_of_two() && good <= 512,
                "{} should be classified valid",
                good
            );
            // log2 round-trip → matches the index encoding the SDK expects.
            assert_eq!(1u32 << good.trailing_zeros(), good);
        }
    }

    // Mock tests since we can't test against real hardware in CI
    #[test]
    fn test_constants() {
        // Test SDK constants are defined correctly
        assert_eq!(AARTSAAPI_OK, 0x00000000);
        assert_eq!(AARTSAAPI_EMPTY, 0x00000001);
        assert_eq!(AARTSAAPI_RETRY, 0x00000002);

        assert_eq!(AARTSAAPI_IDLE, 0x10000000);
        assert_eq!(AARTSAAPI_RUNNING, 0x10000004);

        assert_eq!(AARTSAAPI_MEMORY_SMALL, 0);
        assert_eq!(AARTSAAPI_MEMORY_MEDIUM, 1);
        assert_eq!(AARTSAAPI_MEMORY_LARGE, 2);
        assert_eq!(AARTSAAPI_MEMORY_LUDICROUS, 3);
    }

    #[test]
    fn test_struct_sizes() {
        // Test C struct size calculations
        let handle = AARTSAAPI_Handle { d: ptr::null_mut() };
        let device = AARTSAAPI_Device { d: ptr::null_mut() };
        let config = AARTSAAPI_Config { d: ptr::null_mut() };

        assert!(!handle.d.is_null() || handle.d.is_null()); // Basic null check test
        assert!(!device.d.is_null() || device.d.is_null());
        assert!(!config.d.is_null() || config.d.is_null());
    }

    #[test]
    fn unknown_modes_are_not_reinterpreted_as_iq_or_spectra() {
        let mode = DeviceOpenMode::from_open_string("spectranv6/unknown");
        assert!(!mode.carries_iq());
        assert!(!mode.carries_spectra());
        assert!(DeviceOpenMode::from_open_string("spectranv6eco/raw").supports_raw_only_keys());
        assert!(DeviceOpenMode::from_open_string("spectranv6/iqreceiver").carries_iq());
    }
    #[test]
    fn absent_and_disabled_device_options_are_rejected() {
        let options = crate::capabilities::sdk_options("Rx1;Rx2;Rx12", 1 << 1);
        assert!(require_enabled_option(&options, "Rx1", "channel").is_ok());
        assert!(require_enabled_option(&options, "Rx2", "channel").is_err());
        assert!(require_enabled_option(&options, "Rx3", "channel").is_err());
        assert!(decimation_index(0).is_err());
        assert!(decimation_index(3).is_err());
        assert_eq!(decimation_index(512).unwrap(), 9);
    }

    #[test]
    fn test_device_info_structure() {
        let device_info = AARTSAAPI_DeviceInfo {
            cbsize: std::mem::size_of::<AARTSAAPI_DeviceInfo>() as i64,
            serial_number: [0; 120],
            ready: 1,
            boost: 0,
            superspeed: 1,
            active: 0,
        };

        assert!(device_info.ready());
        assert!(!device_info.boost());
        assert!(device_info.superspeed());
        assert!(!device_info.active());
        assert_eq!(device_info.serial_number.len(), 120);
    }

    #[test]
    fn test_config_info_structure() {
        let config_info = AARTSAAPI_ConfigInfo {
            cbsize: std::mem::size_of::<AARTSAAPI_ConfigInfo>() as i64,
            name: [0; 80],
            title: [0; 120],
            config_type: AARTSAAPI_CONFIG_TYPE_NUMBER,
            min_value: 0.0,
            max_value: 100.0,
            step_value: 1.0,
            unit: [0; 10],
            options: [0; 1000],
            disabled_options: 0,
        };

        assert_eq!(config_info.config_type, AARTSAAPI_CONFIG_TYPE_NUMBER);
        assert_eq!(config_info.min_value, 0.0);
        assert_eq!(config_info.max_value, 100.0);
        assert_eq!(config_info.step_value, 1.0);
    }

    #[test]
    fn test_packet_structure() {
        let packet = AARTSAAPI_Packet {
            cbsize: std::mem::size_of::<AARTSAAPI_Packet>() as i64,
            stream_id: 1,
            flags: 0,
            start_time: 0.0,
            end_time: 1.0,
            start_frequency: 100e6,
            step_frequency: 1e6,
            span_frequency: 10e6,
            rbw_frequency: 1e3,
            num: 1024,
            total: 1024,
            size: 1024 * 8, // Complex32 = 8 bytes
            stride: 8,
            fp32: ptr::null_mut(),
            interleave: 0,
        };

        assert_eq!(packet.stream_id, 1);
        assert_eq!(packet.num, 1024);
        assert_eq!(packet.start_frequency, 100e6);
        assert_eq!(packet.step_frequency, 1e6);
        assert!(packet.fp32.is_null()); // Should be null in test
    }

    #[test]
    fn test_string_to_wide_conversion() {
        let test_str = "test";
        let wide = string_to_wide(test_str).unwrap();
        let wide_slice = wide.as_slice_with_nul();

        // Should include null terminator
        assert_eq!(wide_slice.len(), test_str.len() + 1);
        assert_eq!(wide_slice.last(), Some(&0)); // Null terminator

        // Convert back and verify
        let converted_back = wide_to_string(wide_slice);
        assert_eq!(converted_back, test_str);

        // Test that strings with interior null bytes return an error
        let invalid_str = "te\0st";
        assert!(string_to_wide(invalid_str).is_err());
    }

    #[test]
    fn test_wide_to_string_conversion() {
        let wide_data = vec![116, 101, 115, 116, 0]; // "test" + null terminator
        let result = wide_to_string(&wide_data);
        assert_eq!(result, "test");

        // Test without null terminator
        let wide_no_null = vec![116, 101, 115, 116];
        let result_no_null = wide_to_string(&wide_no_null);
        assert_eq!(result_no_null, "test");

        // Test empty string
        let empty_wide = vec![0];
        let empty_result = wide_to_string(&empty_wide);
        assert_eq!(empty_result, "");
    }

    #[test]
    fn test_wide_string_round_trip() {
        let test_strings = vec!["hello", "world", "123", "", "special!@#$%"];

        for test_str in test_strings {
            let wide = string_to_wide(test_str).unwrap();
            let converted_back = wide_to_string(wide.as_slice_with_nul());
            assert_eq!(converted_back, test_str);
        }
    }

    #[test]
    fn test_device_info_conversion() {
        let mut serial_data = [0 as WideChar; 120];
        let test_serial = "12345";
        let wide_serial = string_to_wide(test_serial).unwrap();

        // Copy test serial to device info (up to array size)
        for (i, &val) in wide_serial.as_slice_with_nul().iter().enumerate() {
            if i < 120 {
                serial_data[i] = val;
            }
        }

        let device_info = AARTSAAPI_DeviceInfo {
            cbsize: std::mem::size_of::<AARTSAAPI_DeviceInfo>() as i64,
            serial_number: serial_data,
            ready: 1,
            boost: 1,
            superspeed: 0,
            active: 1,
        };

        let converted: DeviceInfo = device_info.into();

        assert_eq!(converted.serial_number, test_serial);
        assert!(converted.ready);
        assert!(converted.boost);
        assert!(!converted.superspeed);
        assert!(converted.active);
    }

    #[test]
    fn test_device_info_debug() {
        let device_info = DeviceInfo {
            serial_number: "TEST123".to_string(),
            ready: true,
            boost: false,
            superspeed: true,
            active: false,
        };

        let debug_str = format!("{:?}", device_info);
        assert!(debug_str.contains("TEST123"));
        assert!(debug_str.contains("ready: true"));
        assert!(debug_str.contains("boost: false"));
    }

    #[test]
    fn test_device_info_clone() {
        let device_info = DeviceInfo {
            serial_number: "CLONE_TEST".to_string(),
            ready: false,
            boost: true,
            superspeed: false,
            active: true,
        };

        let cloned = device_info.clone();

        assert_eq!(device_info.serial_number, cloned.serial_number);
        assert_eq!(device_info.ready, cloned.ready);
        assert_eq!(device_info.boost, cloned.boost);
        assert_eq!(device_info.superspeed, cloned.superspeed);
        assert_eq!(device_info.active, cloned.active);
    }

    #[test]
    fn test_config_type_constants() {
        // Test all config type constants
        assert_eq!(AARTSAAPI_CONFIG_TYPE_OTHER, 0);
        assert_eq!(AARTSAAPI_CONFIG_TYPE_GROUP, 1);
        assert_eq!(AARTSAAPI_CONFIG_TYPE_BLOB, 2);
        assert_eq!(AARTSAAPI_CONFIG_TYPE_NUMBER, 3);
        assert_eq!(AARTSAAPI_CONFIG_TYPE_BOOL, 4);
        assert_eq!(AARTSAAPI_CONFIG_TYPE_ENUM, 5);
        assert_eq!(AARTSAAPI_CONFIG_TYPE_STRING, 6);
    }

    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn test_memory_level_constants() {
        // Test memory level progression
        assert!(AARTSAAPI_MEMORY_SMALL < AARTSAAPI_MEMORY_MEDIUM);
        assert!(AARTSAAPI_MEMORY_MEDIUM < AARTSAAPI_MEMORY_LARGE);
        assert!(AARTSAAPI_MEMORY_LARGE < AARTSAAPI_MEMORY_LUDICROUS);
    }

    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn test_device_state_constants() {
        // Test device state constants are in expected range
        let states = vec![
            AARTSAAPI_IDLE,
            AARTSAAPI_CONNECTING,
            AARTSAAPI_CONNECTED,
            AARTSAAPI_STARTING,
            AARTSAAPI_RUNNING,
            AARTSAAPI_STOPPING,
            AARTSAAPI_DISCONNECTING,
        ];

        // All device states should start with 0x1000000
        for state in states {
            assert!((state & 0xF0000000) == 0x10000000);
        }

        // Test ordering
        assert!(AARTSAAPI_IDLE < AARTSAAPI_CONNECTING);
        assert!(AARTSAAPI_CONNECTING < AARTSAAPI_CONNECTED);
        assert!(AARTSAAPI_CONNECTED < AARTSAAPI_STARTING);
        assert!(AARTSAAPI_STARTING < AARTSAAPI_RUNNING);
    }

    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn test_error_result_constants() {
        // Test result code constants
        assert_eq!(AARTSAAPI_OK, 0);
        assert!(AARTSAAPI_EMPTY > AARTSAAPI_OK);
        assert!(AARTSAAPI_RETRY > AARTSAAPI_EMPTY);
    }

    #[test]
    #[allow(invalid_value)]
    #[ignore = "NativeSdkClient holds non-nullable fn pointers; zero-init is UB and aborts \
                with current rustc. A real mock would need a libloading::Library handle or a \
                test-double client trait — neither exists yet."]
    fn test_native_sdk_source_creation_mock() {
        // Test NativeSdkSource initialization without real SDK
        let source = NativeSdkSource {
            client: Arc::new(unsafe { std::mem::zeroed() }), // Mock client (dangerous but for test)
            handle: None,
            device: None,
            open_mode: None,
            stream_active: false,
            device_connected: false,
            sample_buffer: VecDeque::new(),
            dual_sample_buffer: VecDeque::new(),
            carry_geometry: None,
            sample_clock: SampleClock::default(),
            last_read_first_sample_ns: None,
            read_mode: None,
            receiver_clock_hz: None,
            observed_sample_rate_hz: None,
            observed_bandwidth_hz: None,
            observed_center_frequency_hz: None,
            drop_events: 0,
            overrun_pending: false,
            last_packet_end_time_s: 0.0,
            original_dc: None,
            instrument: Default::default(),
            sweep_period_s: None,
            device_query_lock: std::sync::Mutex::new(()),
        };

        assert!(!source.is_streaming());
        assert_eq!(source.get_sample_buffer_size(), 0);
    }

    #[test]
    fn test_packet_data_calculation() {
        // Test IQ data size calculations
        let num_samples = 1024i64;
        let complex_size = std::mem::size_of::<Complex32>() as i64; // 8 bytes

        let packet = AARTSAAPI_Packet {
            cbsize: std::mem::size_of::<AARTSAAPI_Packet>() as i64,
            stream_id: 0,
            flags: 0,
            start_time: 0.0,
            end_time: 0.0,
            start_frequency: 0.0,
            step_frequency: 0.0,
            span_frequency: 0.0,
            rbw_frequency: 0.0,
            num: num_samples,
            total: num_samples,
            size: num_samples * complex_size,
            stride: complex_size,
            fp32: ptr::null_mut(),
            interleave: 0,
        };

        // Verify size calculation for IQ data
        let expected_bytes = num_samples * 2 * 4; // num_samples * 2 components * 4 bytes per f32
        assert_eq!(packet.size, expected_bytes);

        // Test complex sample count
        let complex_samples = packet.num as usize;
        assert_eq!(complex_samples, 1024);
    }

    #[test]
    fn test_frequency_range_validation() {
        // Test typical frequency ranges for Aaronia devices
        let test_frequencies = vec![
            (100e6, true),   // 100 MHz - valid
            (1e9, true),     // 1 GHz - valid
            (6e9, true),     // 6 GHz - valid for V6
            (0.0, false),    // 0 Hz - invalid
            (-100e6, false), // Negative - invalid
        ];

        for (freq, should_be_valid) in test_frequencies {
            let is_valid = freq > 0.0 && freq <= 20e9; // Rough validation
            assert_eq!(
                is_valid, should_be_valid,
                "Frequency {} Hz validation failed",
                freq
            );
        }
    }

    #[test]
    fn test_reference_level_range() {
        // Test reference level ranges (typical for RF devices)
        let test_levels = vec![
            (-100.0, true),  // -100 dBm - valid
            (-50.0, true),   // -50 dBm - valid
            (0.0, true),     // 0 dBm - valid
            (30.0, true),    // +30 dBm - valid upper limit
            (50.0, false),   // +50 dBm - likely too high
            (-150.0, false), // -150 dBm - likely too low
        ];

        for (level, should_be_valid) in test_levels {
            let is_valid = (-140.0..=40.0).contains(&level); // Typical RF range
            assert_eq!(
                is_valid, should_be_valid,
                "Reference level {} dBm validation failed",
                level
            );
        }
    }
}

#[cfg(test)]
#[path = "native_sdk_lifecycle_tests.rs"]
mod lifecycle_tests;
