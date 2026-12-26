//! SDK lifecycle fault injection. No Aaronia installation or USB device.
use super::*;
use std::cell::{Cell, RefCell};

static LIFECYCLE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// One queued IQ packet for the fake `GetPacket`/`ConsumePackets`.
struct FakePacket {
    flags: u64,
    times: (f64, f64),
    start_frequency: f64,
    step_frequency: f64,
    span_frequency: f64,
    /// Floats per sample: 2 for mono IQ, 4 for the dual interleave.
    stride: i64,
    floats: Vec<f32>,
    /// `GetPacket` calls answered `EMPTY` before this packet shows: a
    /// packet that arrives while a read is already polling.
    empty_polls_before: u32,
}

impl FakePacket {
    /// `samples` IQ samples of `value`, `stride` floats apart, under the
    /// geometry of a `span` centred on `center`.
    fn iq(center: f64, span: f64, stride: i64, samples: usize, value: f32) -> Self {
        Self {
            flags: 0,
            times: (0., 0.),
            start_frequency: center - span / 2.0,
            step_frequency: span,
            span_frequency: span,
            stride,
            floats: vec![value; samples * stride as usize],
            empty_polls_before: 0,
        }
    }
}

thread_local! {
    static CALLS: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    static FAIL: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    static NODES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static WRITES: RefCell<Vec<(String,String)>> = const { RefCell::new(Vec::new()) };
    static ADJUST: Cell<bool> = const { Cell::new(false) };
    static CONFIG_AVAILABLE: Cell<bool> = const { Cell::new(false) };
    static LAST_OPEN_SERIAL: RefCell<Option<String>> = const { RefCell::new(None) };
    /// Config paths `ConfigFind` reports as absent while the rest of the
    /// tree is available.
    static MISSING_CONFIG: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    /// Rescan succeeds and `EnumDevice` answers every index with a
    /// device, never `EMPTY`.
    static ENUMERATE_FOREVER: Cell<bool> = const { Cell::new(false) };
    static PACKETS: RefCell<std::collections::VecDeque<FakePacket>> =
        const { RefCell::new(std::collections::VecDeque::new()) };
}
fn queue(packet: FakePacket) {
    PACKETS.with(|packets| packets.borrow_mut().push_back(packet));
}
fn queued() -> usize {
    PACKETS.with(|packets| packets.borrow().len())
}
fn call(name: &'static str) -> u32 {
    CALLS.with(|calls| calls.borrow_mut().push(name));
    if FAIL.with(|fail| fail.borrow().contains(&name)) {
        AARTSAAPI_ERROR_BUSY
    } else {
        AARTSAAPI_OK
    }
}
fn reset(fail: &[&'static str]) -> std::sync::MutexGuard<'static, ()> {
    let guard = LIFECYCLE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    *SDK_LIVE_INITS.lock().unwrap_or_else(|p| p.into_inner()) = 0;
    CONFIG_AVAILABLE.with(|available| available.set(false));
    NODES.with(|nodes| nodes.borrow_mut().clear());
    WRITES.with(|writes| writes.borrow_mut().clear());
    ADJUST.set(false);
    LAST_OPEN_SERIAL.with(|serial| *serial.borrow_mut() = None);
    MISSING_CONFIG.with(|missing| missing.borrow_mut().clear());
    ENUMERATE_FOREVER.with(|forever| forever.set(false));
    CALLS.with(|calls| calls.borrow_mut().clear());
    FAIL.with(|failed| *failed.borrow_mut() = fail.to_vec());
    PACKETS.with(|packets| packets.borrow_mut().clear());
    guard
}
fn calls() -> Vec<&'static str> {
    CALLS.with(|calls| calls.borrow().clone())
}
fn last_open_serial() -> Option<String> {
    LAST_OPEN_SERIAL.with(|serial| serial.borrow().clone())
}
unsafe extern "C" fn mock_init(_memory: u32) -> u32 {
    AARTSAAPI_ERROR_NOT_FOUND
}
unsafe extern "C" fn mock_init_with_path(_memory: u32, _path: *const WideChar) -> u32 {
    call("init_with_path")
}
unsafe extern "C" fn mock_shutdown() -> u32 {
    call("shutdown")
}
unsafe extern "C" fn mock_version() -> u32 {
    0x01020304
}
unsafe extern "C" fn mock_open(_handle: *mut AARTSAAPI_Handle) -> u32 {
    AARTSAAPI_ERROR_NOT_FOUND
}
unsafe extern "C" fn mock_close(_handle: *mut AARTSAAPI_Handle) -> u32 {
    call("close")
}
unsafe extern "C" fn mock_rescan_devices(_handle: *mut AARTSAAPI_Handle, _timeout: i32) -> u32 {
    if ENUMERATE_FOREVER.with(Cell::get) {
        return AARTSAAPI_OK;
    }
    AARTSAAPI_ERROR_NOT_FOUND
}
unsafe extern "C" fn mock_reset_devices(_handle: *mut AARTSAAPI_Handle) -> u32 {
    AARTSAAPI_ERROR_NOT_FOUND
}
unsafe extern "C" fn mock_enum_device(
    _handle: *mut AARTSAAPI_Handle,
    _device_type: *const WideChar,
    _index: i32,
    _info: *mut AARTSAAPI_DeviceInfo,
) -> u32 {
    if ENUMERATE_FOREVER.with(Cell::get) {
        return AARTSAAPI_OK;
    }
    AARTSAAPI_ERROR_NOT_FOUND
}
unsafe extern "C" fn mock_open_device(
    _handle: *mut AARTSAAPI_Handle,
    _device: *mut AARTSAAPI_Device,
    _device_type: *const WideChar,
    _serial: *const WideChar,
) -> u32 {
    assert!(!_serial.is_null(), "serial pointer must never be null");
    assert_ne!(
        _serial as usize,
        std::mem::align_of::<WideChar>(),
        "serial pointer must never be a dangling empty-slice pointer"
    );
    unsafe {
        let mut len = 0usize;
        while *_serial.add(len) != 0 {
            len += 1;
            assert!(len <= 256, "serial pointer must be NUL-terminated");
        }
        let slice = std::slice::from_raw_parts(_serial, len);
        LAST_OPEN_SERIAL.with(|s| *s.borrow_mut() = Some(wide_to_string(slice)));
        (*_device).d = std::ptr::dangling_mut::<u8>().cast();
    }
    call("open_device")
}
unsafe extern "C" fn mock_close_device(
    _handle: *mut AARTSAAPI_Handle,
    _device: *mut AARTSAAPI_Device,
) -> u32 {
    call("close_device")
}
unsafe extern "C" fn mock_connect_device(_device: *mut AARTSAAPI_Device) -> u32 {
    call("connect_device")
}
unsafe extern "C" fn mock_disconnect_device(_device: *mut AARTSAAPI_Device) -> u32 {
    call("disconnect_device")
}
unsafe extern "C" fn mock_start_device(_device: *mut AARTSAAPI_Device) -> u32 {
    call("start_device")
}
unsafe extern "C" fn mock_stop_device(_device: *mut AARTSAAPI_Device) -> u32 {
    call("stop_device")
}
unsafe extern "C" fn mock_get_device_state(_device: *mut AARTSAAPI_Device) -> u32 {
    AARTSAAPI_ERROR_NOT_FOUND
}
unsafe extern "C" fn mock_config_root(
    _device: *mut AARTSAAPI_Device,
    _config: *mut AARTSAAPI_Config,
) -> u32 {
    if CONFIG_AVAILABLE.with(Cell::get) {
        unsafe {
            (*_config).d = std::ptr::dangling_mut::<u8>().cast();
        }
        AARTSAAPI_OK
    } else {
        AARTSAAPI_ERROR_NOT_FOUND
    }
}
unsafe extern "C" fn mock_config_health(
    _device: *mut AARTSAAPI_Device,
    _config: *mut AARTSAAPI_Config,
) -> u32 {
    AARTSAAPI_ERROR_NOT_FOUND
}
unsafe extern "C" fn mock_config_first(
    _device: *mut AARTSAAPI_Device,
    _group: *mut AARTSAAPI_Config,
    _config: *mut AARTSAAPI_Config,
) -> u32 {
    AARTSAAPI_ERROR_NOT_FOUND
}
unsafe extern "C" fn mock_config_next(
    _device: *mut AARTSAAPI_Device,
    _group: *mut AARTSAAPI_Config,
    _config: *mut AARTSAAPI_Config,
) -> u32 {
    AARTSAAPI_ERROR_NOT_FOUND
}
unsafe extern "C" fn mock_config_get_name(
    _device: *mut AARTSAAPI_Device,
    _config: *mut AARTSAAPI_Config,
    _name: *mut WideChar,
) -> u32 {
    AARTSAAPI_ERROR_NOT_FOUND
}
fn path_of(config: *mut AARTSAAPI_Config) -> String {
    let index = unsafe { (*config).d.addr() - 1 };
    NODES.with(|nodes| nodes.borrow()[index].clone())
}
fn last_value(path: &str) -> Option<String> {
    WRITES.with(|writes| {
        writes
            .borrow()
            .iter()
            .rev()
            .find(|(name, _)| name == path)
            .map(|(_, v)| v.clone())
    })
}
unsafe extern "C" fn mock_config_find(
    _device: *mut AARTSAAPI_Device,
    _group: *mut AARTSAAPI_Config,
    _config: *mut AARTSAAPI_Config,
    _path: *const WideChar,
) -> u32 {
    let path = unsafe { widestring::WideCStr::from_ptr_str(_path) }.to_string_lossy();
    if MISSING_CONFIG.with(|missing| missing.borrow().contains(&path.as_str())) {
        return AARTSAAPI_ERROR_NOT_FOUND;
    }
    if CONFIG_AVAILABLE.with(Cell::get) {
        unsafe {
            (*_config).d = NODES.with(|nodes| {
                let mut nodes = nodes.borrow_mut();
                nodes.push(path);
                std::ptr::without_provenance_mut(nodes.len())
            });
        }
        AARTSAAPI_OK
    } else {
        AARTSAAPI_ERROR_NOT_FOUND
    }
}
unsafe extern "C" fn mock_config_set_float(
    _device: *mut AARTSAAPI_Device,
    _config: *mut AARTSAAPI_Config,
    _value: f64,
) -> u32 {
    if FAIL.with(|fail| fail.borrow().contains(&"disabled_width")) && _value == 20_000.0 {
        return AARTSAAPI_WARNING_VALUE_DISABLED;
    }
    let value = if ADJUST.get() { _value + 1.0 } else { _value };
    WRITES.with(|w| w.borrow_mut().push((path_of(_config), value.to_string())));
    if ADJUST.get() {
        return AARTSAAPI_WARNING_VALUE_ADJUSTED;
    }
    call("config_write")
}
unsafe extern "C" fn mock_config_set_string(
    _device: *mut AARTSAAPI_Device,
    _config: *mut AARTSAAPI_Config,
    _value: *const WideChar,
) -> u32 {
    let text = unsafe { widestring::WideCStr::from_ptr_str(_value) }.to_string_lossy();
    WRITES.with(|w| w.borrow_mut().push((path_of(_config), text)));
    call("config_write")
}
unsafe extern "C" fn mock_config_set_integer(
    _device: *mut AARTSAAPI_Device,
    _config: *mut AARTSAAPI_Config,
    _value: i64,
) -> u32 {
    AARTSAAPI_ERROR_NOT_FOUND
}
unsafe extern "C" fn mock_config_get_string(
    _device: *mut AARTSAAPI_Device,
    _config: *mut AARTSAAPI_Config,
    _value: *mut WideChar,
    _size: *mut i64,
) -> u32 {
    if !path_of(_config).ends_with("/bypass") {
        return AARTSAAPI_ERROR_NOT_FOUND;
    }
    let state = last_value(&path_of(_config)).unwrap_or_else(|| "true".to_owned());
    let text = string_to_wide(&state).unwrap();
    let words = text.as_slice_with_nul();
    unsafe {
        if *_size < words.len() as i64 {
            return AARTSAAPI_ERROR_BUFFER_SIZE;
        }
        std::ptr::copy_nonoverlapping(words.as_ptr(), _value, words.len());
        *_size = words.len() as i64;
    }
    AARTSAAPI_OK
}
unsafe extern "C" fn mock_config_get_info(
    _device: *mut AARTSAAPI_Device,
    _config: *mut AARTSAAPI_Config,
    _info: *mut AARTSAAPI_ConfigInfo,
) -> u32 {
    if !CONFIG_AVAILABLE.with(Cell::get) {
        return AARTSAAPI_ERROR_NOT_FOUND;
    }
    unsafe {
        let (min, max) = match path_of(_config).as_str() {
            "main/startfreq" | "main/stopfreq" => (9e3, 8e9),
            "main/centerfreq" | "main/centerfreqrx" | "main/demodcenterfreq" => (22e6, 8e9),
            "main/spanfreq" | "main/demodspanfreq" => (1.0, 200e6),
            "calibration/SpectranV6EcoDCFastOffset1/frequency" => (1000.0, 400e3),
            _ => (-55.0, 23.0),
        };
        (*_info).min_value = min;
        (*_info).max_value = max;
        (*_info).step_value = 0.5;
    }
    AARTSAAPI_OK
}
unsafe extern "C" fn mock_config_get_float(
    _device: *mut AARTSAAPI_Device,
    _config: *mut AARTSAAPI_Config,
    _value: *mut f64,
) -> u32 {
    let path = path_of(_config);
    if let Some(value) = last_value(&path).and_then(|v| v.parse().ok()) {
        unsafe {
            *_value = value;
        }
    } else if path.ends_with("/frequency") {
        unsafe {
            *_value = 200e3;
        }
    } else {
        return AARTSAAPI_ERROR_NOT_FOUND;
    }
    AARTSAAPI_OK
}
unsafe extern "C" fn mock_config_get_integer(
    _device: *mut AARTSAAPI_Device,
    _config: *mut AARTSAAPI_Config,
    _value: *mut i64,
) -> u32 {
    AARTSAAPI_ERROR_NOT_FOUND
}
unsafe extern "C" fn mock_avail_packets(
    _device: *mut AARTSAAPI_Device,
    _channel: i32,
    _num: *mut i32,
) -> u32 {
    AARTSAAPI_ERROR_NOT_FOUND
}
unsafe extern "C" fn mock_get_packet(
    _device: *mut AARTSAAPI_Device,
    _channel: i32,
    _index: i32,
    packet: *mut AARTSAAPI_Packet,
) -> u32 {
    PACKETS.with(|packets| {
        let mut packets = packets.borrow_mut();
        let Some(head) = packets.front_mut() else {
            return AARTSAAPI_EMPTY;
        };
        if head.empty_polls_before > 0 {
            head.empty_polls_before -= 1;
            return AARTSAAPI_EMPTY;
        }
        // The floats stay in the queue, unmoved, until consumed: the
        // same lifetime the SDK gives a packet's buffer.
        unsafe {
            (*packet).flags = head.flags;
            (*packet).start_time = head.times.0;
            (*packet).end_time = head.times.1;
            (*packet).start_frequency = head.start_frequency;
            (*packet).step_frequency = head.step_frequency;
            (*packet).span_frequency = head.span_frequency;
            (*packet).num = head.floats.len() as i64 / head.stride;
            (*packet).stride = head.stride;
            (*packet).size = head.stride;
            (*packet).fp32 = head.floats.as_mut_ptr();
        }
        AARTSAAPI_OK
    })
}
unsafe extern "C" fn mock_consume_packets(
    _device: *mut AARTSAAPI_Device,
    _channel: i32,
    num: i32,
) -> u32 {
    PACKETS.with(|packets| {
        let mut packets = packets.borrow_mut();
        for _ in 0..num {
            packets.pop_front();
        }
    });
    AARTSAAPI_OK
}
unsafe extern "C" fn mock_get_master_stream_time(
    _device: *mut AARTSAAPI_Device,
    _stime: *mut f64,
) -> u32 {
    AARTSAAPI_ERROR_NOT_FOUND
}
unsafe extern "C" fn mock_send_packet(
    _device: *mut AARTSAAPI_Device,
    _channel: i32,
    _packet: *const AARTSAAPI_Packet,
) -> u32 {
    AARTSAAPI_ERROR_NOT_FOUND
}
fn client() -> Arc<NativeSdkClient> {
    #[cfg(target_os = "linux")]
    let lib = libloading::os::unix::Library::this().into();
    #[cfg(target_os = "windows")]
    let lib = libloading::os::windows::Library::this().unwrap().into();
    Arc::new(NativeSdkClient {
        _lib: std::mem::ManuallyDrop::new(lib),
        initialized: std::sync::atomic::AtomicBool::new(false),
        active_handles: std::sync::atomic::AtomicUsize::new(0),
        leaked_resource: std::sync::atomic::AtomicBool::new(false),
        init: mock_init,
        init_with_path: mock_init_with_path,
        shutdown: mock_shutdown,
        version: mock_version,
        open: mock_open,
        close: mock_close,
        rescan_devices: mock_rescan_devices,
        reset_devices: mock_reset_devices,
        enum_device: mock_enum_device,
        open_device: mock_open_device,
        close_device: mock_close_device,
        connect_device: mock_connect_device,
        disconnect_device: mock_disconnect_device,
        start_device: mock_start_device,
        stop_device: mock_stop_device,
        get_device_state: mock_get_device_state,
        config_root: mock_config_root,
        config_health: mock_config_health,
        config_first: mock_config_first,
        config_next: mock_config_next,
        config_get_name: mock_config_get_name,
        config_find: mock_config_find,
        config_set_float: mock_config_set_float,
        config_set_string: mock_config_set_string,
        config_set_integer: mock_config_set_integer,
        config_get_string: mock_config_get_string,
        config_get_info: mock_config_get_info,
        config_get_float: mock_config_get_float,
        config_get_integer: mock_config_get_integer,
        avail_packets: mock_avail_packets,
        get_packet: mock_get_packet,
        consume_packets: mock_consume_packets,
        get_master_stream_time: mock_get_master_stream_time,
        send_packet: mock_send_packet,
    })
}
fn source(active: bool, connected: bool) -> NativeSdkSource {
    let c = client();
    c.active_handles
        .store(2, std::sync::atomic::Ordering::SeqCst);
    let mut source = NativeSdkSource::with_client(c);
    source.handle = Some(AARTSAAPI_Handle {
        d: std::ptr::dangling_mut::<u8>().cast(),
    });
    source.device = Some(AARTSAAPI_Device {
        d: std::ptr::dangling_mut::<u8>().cast(),
    });
    source.open_mode = Some(DeviceOpenMode::EcoIqReceiver);
    source.stream_active = active;
    source.device_connected = connected;
    source
}
#[test]
fn stop_attempts_every_cleanup_stage_and_returns_first_failure() {
    let _guard = reset(&["stop_device", "disconnect_device"]);
    let mut source = source(true, true);
    assert!(
        matches!(unsafe { source.stop_streaming() }, Err(Error::SdkApi { operation, .. }) if operation == "AARTSAAPI_StopDevice")
    );
    assert_eq!(
        calls(),
        vec!["stop_device", "disconnect_device", "close_device"]
    );
    assert!(!source.is_device_open());
    assert!(!source.is_streaming());
    unsafe {
        source.stop_streaming().unwrap();
    }
    assert_eq!(calls().len(), 3, "idempotent stop must not close twice");
}
#[test]
fn failed_start_releases_partial_connection() {
    let _guard = reset(&["start_device"]);
    let mut source = source(false, false);
    assert!(unsafe { source.start_streaming() }.is_err());
    assert!(!source.is_device_open());
    assert_eq!(
        calls(),
        vec![
            "connect_device",
            "start_device",
            "stop_device",
            "disconnect_device",
            "close_device"
        ]
    );
}
#[test]
fn failed_connect_releases_partial_connection() {
    let _guard = reset(&["connect_device"]);
    let mut source = source(false, false);
    assert!(unsafe { source.start_streaming() }.is_err());
    assert_eq!(
        calls(),
        vec!["connect_device", "disconnect_device", "close_device"]
    );
}
#[test]
fn drop_closes_an_open_device_that_never_started() {
    let _guard = reset(&[]);
    drop(source(false, false));
    assert_eq!(calls(), vec!["close_device", "close"]);
}
#[test]
fn failed_close_retains_handle_for_drop_cleanup() {
    let _guard = reset(&["close_device"]);
    let mut source = source(true, true);
    assert!(unsafe { source.stop_streaming() }.is_err());
    assert!(source.is_device_open());
    FAIL.with(|failed| failed.borrow_mut().clear());
    drop(source);
    assert_eq!(
        calls(),
        vec![
            "stop_device",
            "disconnect_device",
            "close_device",
            "close_device",
            "close"
        ]
    );
}
#[test]
fn failed_device_open_closes_a_partially_allocated_handle() {
    let _guard = reset(&["open_device"]);
    let client = client();
    let mut handle = AARTSAAPI_Handle {
        d: std::ptr::dangling_mut::<u8>().cast(),
    };
    let serial = string_to_wide("fixture").unwrap();
    assert!(
        unsafe {
            client.open_device(
                &mut handle,
                "spectranv6eco/iqreceiver",
                serial.as_slice_with_nul(),
            )
        }
        .is_err()
    );
    assert_eq!(calls(), vec!["open_device", "close_device"]);
}
#[test]
fn sdk_shutdown_waits_for_the_last_initialized_client() {
    let _guard = reset(&[]);
    let first = client();
    let second = client();
    unsafe {
        first.init_with_path(1, "fixture").unwrap();
        second.init_with_path(1, "fixture").unwrap();
        first.shutdown().unwrap();
        assert_eq!(calls(), vec!["init_with_path"]);
        second.shutdown().unwrap();
        second.shutdown().unwrap();
    }
    assert_eq!(calls(), vec!["init_with_path", "shutdown"]);
}

#[test]
fn failed_shutdown_preserves_live_init_count_and_skips_unload() {
    let _guard = reset(&["shutdown"]);
    let c = client();
    unsafe {
        c.init_with_path(1, "fixture").unwrap();
        assert!(c.shutdown().is_err());
        assert!(c.initialized.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(*SDK_LIVE_INITS.lock().unwrap(), 1);
        FAIL.with(|failed| failed.borrow_mut().clear());
        c.shutdown().unwrap();
        assert!(!c.initialized.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(*SDK_LIVE_INITS.lock().unwrap(), 0);
    }
}

#[test]
fn open_device_accepts_empty_and_unterminated_serial_slices() {
    let _guard = reset(&[]);
    let client = client();
    let mut handle = AARTSAAPI_Handle {
        d: std::ptr::dangling_mut::<u8>().cast(),
    };
    unsafe {
        let mut dev1 = client
            .open_device(&mut handle, "spectranv6eco/iqreceiver", &[])
            .unwrap();
        assert_eq!(last_open_serial().as_deref(), Some(""));
        client.close_device(&mut handle, &mut dev1).unwrap();

        let unterminated = [b'A' as WideChar, b'B' as WideChar];
        let mut dev2 = client
            .open_device(&mut handle, "spectranv6eco/iqreceiver", &unterminated)
            .unwrap();
        assert_eq!(last_open_serial().as_deref(), Some("AB"));
        client.close_device(&mut handle, &mut dev2).unwrap();
    }
}

#[test]
fn sweep_reference_level_is_checked_before_any_write() {
    let _guard = reset(&[]);
    for level in [f64::NAN, f64::INFINITY, -56.0, 24.0] {
        CONFIG_AVAILABLE.with(|available| available.set(true));
        CALLS.with(|calls| calls.borrow_mut().clear());
        let mut source = source(false, false);
        assert!(
            unsafe {
                source.configure_sweepsa_with_reference_level(&Default::default(), Some(level))
            }
            .is_err()
        );
        assert!(!calls().contains(&"config_write"));
    }
    CONFIG_AVAILABLE.with(|available| available.set(true));
    CALLS.with(|calls| calls.borrow_mut().clear());
    let mut source = source(false, false);
    unsafe {
        source
            .configure_sweepsa_with_reference_level(&Default::default(), Some(-50.0))
            .unwrap();
    }
    assert_eq!(
        calls()
            .iter()
            .filter(|&&call| call == "config_write")
            .count(),
        5
    );
}
#[test]
fn missing_explicit_sweep_reference_metadata_fails_before_writes() {
    let _guard = reset(&[]);
    let mut source = source(false, false);
    assert!(
        unsafe { source.configure_sweepsa_with_reference_level(&Default::default(), Some(-50.0)) }
            .is_err()
    );
    assert!(!calls().contains(&"config_write"));
}

const DEADLINE: std::time::Duration = std::time::Duration::from_millis(500);

/// A deadline read keeps polling for more after the queue drains. A
/// packet of a new geometry that arrives during that poll — the first
/// packet after a retune — must end the read, not join it under the new
/// centre: the label would then describe only part of the buffer.
#[test]
fn a_deadline_read_stops_at_a_retune_that_arrives_mid_poll() {
    let _guard = reset(&[]);
    let mut source = source(true, true);
    queue(FakePacket::iq(915e6, 15.36e6, 2, 4, 1.0));
    queue(FakePacket {
        empty_polls_before: 1,
        ..FakePacket::iq(2_400e6, 15.36e6, 2, 4, 2.0)
    });

    let mut buffer = Vec::new();
    let deadline = std::time::Instant::now() + DEADLINE;
    let n = unsafe { source.read_samples_until(&mut buffer, 8, deadline) }.unwrap();
    assert_eq!(n, 4, "the read must stop before the retuned packet");
    assert!(buffer.iter().all(|s| s.re == 1.0));
    assert_eq!(source.observed_center_frequency_hz(), Some(915e6));
    assert_eq!(
        queued(),
        1,
        "the retuned packet stays queued for the next read"
    );

    buffer.clear();
    let deadline = std::time::Instant::now() + DEADLINE;
    let n = unsafe { source.read_samples_until(&mut buffer, 8, deadline) }.unwrap();
    assert_eq!(n, 4);
    assert!(buffer.iter().all(|s| s.re == 2.0));
    assert_eq!(source.observed_center_frequency_hz(), Some(2_400e6));
}

/// A carried tail and the packet after it are separate geometries when a
/// retune falls between them; the read drains the tail and stops.
#[test]
fn a_deadline_read_does_not_join_a_carried_tail_to_a_retuned_packet() {
    let _guard = reset(&[]);
    let mut source = source(true, true);
    queue(FakePacket::iq(915e6, 15.36e6, 2, 8, 1.0));

    let mut buffer = Vec::new();
    let deadline = std::time::Instant::now() + DEADLINE;
    let n = unsafe { source.read_samples_until(&mut buffer, 4, deadline) }.unwrap();
    assert_eq!(n, 4, "half the packet is carried");

    queue(FakePacket::iq(2_400e6, 15.36e6, 2, 4, 2.0));
    buffer.clear();
    let deadline = std::time::Instant::now() + DEADLINE;
    let n = unsafe { source.read_samples_until(&mut buffer, 8, deadline) }.unwrap();
    assert_eq!(n, 4, "only the carried tail belongs to this read");
    assert!(buffer.iter().all(|s| s.re == 1.0));
    assert_eq!(source.observed_center_frequency_hz(), Some(915e6));

    buffer.clear();
    let deadline = std::time::Instant::now() + DEADLINE;
    let n = unsafe { source.read_samples_until(&mut buffer, 8, deadline) }.unwrap();
    assert_eq!(n, 4);
    assert!(buffer.iter().all(|s| s.re == 2.0));
    assert_eq!(source.observed_center_frequency_hz(), Some(2_400e6));
}

/// Packets of one geometry still fill a read across polls.
#[test]
fn a_deadline_read_keeps_filling_from_one_geometry() {
    let _guard = reset(&[]);
    let mut source = source(true, true);
    queue(FakePacket::iq(915e6, 15.36e6, 2, 4, 1.0));
    queue(FakePacket {
        empty_polls_before: 1,
        ..FakePacket::iq(915e6, 15.36e6, 2, 4, 1.0)
    });
    let mut buffer = Vec::new();
    let deadline = std::time::Instant::now() + DEADLINE;
    let n = unsafe { source.read_samples_until(&mut buffer, 8, deadline) }.unwrap();
    assert_eq!(n, 8);
    assert_eq!(queued(), 0);
}

/// The dual path holds the same line, for its carried pairs and for a
/// packet that arrives mid-poll.
#[test]
fn a_dual_deadline_read_stops_at_a_retune() {
    let _guard = reset(&[]);
    let mut source = source(true, true);
    queue(FakePacket::iq(915e6, 15.36e6, 4, 8, 1.0));

    let (mut rx1, mut rx2) = (Vec::new(), Vec::new());
    let deadline = std::time::Instant::now() + DEADLINE;
    let n = unsafe { source.read_samples_dual_until(&mut rx1, &mut rx2, 4, deadline) }.unwrap();
    assert_eq!(n, 4, "half the packet is carried");

    queue(FakePacket {
        empty_polls_before: 1,
        ..FakePacket::iq(2_400e6, 15.36e6, 4, 4, 2.0)
    });
    rx1.clear();
    rx2.clear();
    let deadline = std::time::Instant::now() + DEADLINE;
    let n = unsafe { source.read_samples_dual_until(&mut rx1, &mut rx2, 8, deadline) }.unwrap();
    assert_eq!(n, 4, "only the carried pairs belong to this read");
    assert_eq!((rx1.len(), rx2.len()), (4, 4));
    assert!(rx1.iter().chain(&rx2).all(|s| s.re == 1.0));
    assert_eq!(source.observed_center_frequency_hz(), Some(915e6));

    rx1.clear();
    rx2.clear();
    let deadline = std::time::Instant::now() + DEADLINE;
    let n = unsafe { source.read_samples_dual_until(&mut rx1, &mut rx2, 8, deadline) }.unwrap();
    assert_eq!(n, 4);
    assert!(rx1.iter().chain(&rx2).all(|s| s.re == 2.0));
    assert_eq!(source.observed_center_frequency_hz(), Some(2_400e6));
}

/// Each read is dated by its first sample, carried tail or not, on both
/// paths. The starts are exact in `double` seconds.
#[test]
fn a_read_is_dated_by_its_first_sample() {
    for stride in [2, 4] {
        let _guard = reset(&[]);
        let mut source = source(true, true);
        for start_s in [1_800_000_000.0, 1_800_000_000.5] {
            queue(FakePacket {
                times: (start_s, start_s),
                ..FakePacket::iq(915e6, 1e6, stride, 8, 1.0)
            });
        }
        assert_eq!(source.last_read_first_sample_ns(), None);
        for (count, first_ns) in [
            (3, T0),
            // Only the tail: a mono or dual pass returns it before polling.
            (3, T0 + 3_000),
            // Two carried, one from the second packet.
            (3, T0 + 6_000),
            (3, T0 + 500_001_000),
        ] {
            let (mut rx1, mut rx2) = (Vec::new(), Vec::new());
            let deadline = std::time::Instant::now() + DEADLINE;
            let n = unsafe {
                if stride == 2 {
                    source.read_samples_until(&mut rx1, count, deadline)
                } else {
                    source.read_samples_dual_until(&mut rx1, &mut rx2, count, deadline)
                }
            }
            .unwrap();
            assert_eq!(n, count);
            assert_eq!(source.last_read_first_sample_ns(), Some(first_ns));
        }
    }
}

const T0: i64 = 1_800_000_000_000_000_000;

/// Eight samples (or pairs) starting `T0`, exact in `double` seconds.
fn timed_packet(stride: i64) -> FakePacket {
    FakePacket {
        times: (1_800_000_000.0, 1_800_000_000.0),
        ..FakePacket::iq(915e6, 1e6, stride, 8, 1.0)
    }
}

/// One read of up to `max` through the poll-budget entry point of the path
/// `stride` selects, with nothing to wait for.
fn read_within(source: &mut NativeSdkSource, stride: i64, max: usize) -> Result<usize> {
    let (mut rx1, mut rx2) = (Vec::new(), Vec::new());
    unsafe {
        if stride == 2 {
            source.read_samples_within(&mut rx1, max, std::time::Duration::ZERO)
        } else {
            source.read_samples_dual_within(&mut rx1, &mut rx2, max, std::time::Duration::ZERO)
        }
    }
}

/// The same through the deadline entry point.
fn read_until(source: &mut NativeSdkSource, stride: i64, max: usize) -> Result<usize> {
    let (mut rx1, mut rx2) = (Vec::new(), Vec::new());
    let deadline = std::time::Instant::now();
    unsafe {
        if stride == 2 {
            source.read_samples_until(&mut rx1, max, deadline)
        } else {
            source.read_samples_dual_until(&mut rx1, &mut rx2, max, deadline)
        }
    }
}

#[test]
fn a_poll_budget_read_is_dated_and_an_empty_one_is_not() {
    for stride in [2, 4] {
        let _guard = reset(&[]);
        let mut source = source(true, true);
        queue(timed_packet(stride));
        assert_eq!(read_within(&mut source, stride, 3).unwrap(), 3);
        assert_eq!(source.last_read_first_sample_ns(), Some(T0));
        assert_eq!(read_within(&mut source, stride, 5).unwrap(), 5);
        assert_eq!(source.last_read_first_sample_ns(), Some(T0 + 3_000));

        // Nothing queued: `Ok(0)`, with no time.
        assert_eq!(read_within(&mut source, stride, 8).unwrap(), 0);
        assert_eq!(source.last_read_first_sample_ns(), None);

        // Nothing queued by the deadline: a timeout, with no time.
        queue(timed_packet(stride));
        assert_eq!(read_until(&mut source, stride, 8).unwrap(), 8);
        assert_eq!(source.last_read_first_sample_ns(), Some(T0));
        assert!(read_until(&mut source, stride, 8).is_err());
        assert_eq!(source.last_read_first_sample_ns(), None);

        // A read that fails: the other path on this stream.
        queue(timed_packet(stride));
        assert_eq!(read_within(&mut source, stride, 3).unwrap(), 3);
        assert!(source.last_read_first_sample_ns().is_some());
        let other = 6 - stride;
        assert!(read_within(&mut source, other, 1).is_err());
        // The refusal was of the other entry point, which also began a read.
        assert_eq!(source.last_read_first_sample_ns(), None);
        assert_eq!(read_within(&mut source, stride, 1).unwrap(), 1);
        assert!(read_until(&mut source, other, 1).is_err());
        assert_eq!(source.last_read_first_sample_ns(), None);
    }
}

#[test]
fn a_stop_retune_or_span_change_forgets_the_reads_time() {
    for stride in [2, 4] {
        let _guard = reset(&[]);
        CONFIG_AVAILABLE.set(true);
        let mut source = source(true, true);
        // A packet with a carried tail, read once.
        let dated_read = |source: &mut NativeSdkSource| {
            queue(timed_packet(stride));
            assert_eq!(read_within(source, stride, 3).unwrap(), 3);
            assert_eq!(source.last_read_first_sample_ns(), Some(T0));
        };
        // The tail went with the change: nothing to read, and no time until
        // a read returns samples again.
        let undated_until_the_next_samples = |source: &mut NativeSdkSource| {
            assert_eq!(source.last_read_first_sample_ns(), None);
            assert_eq!(read_within(source, stride, 8).unwrap(), 0);
            assert_eq!(source.last_read_first_sample_ns(), None);
        };

        dated_read(&mut source);
        unsafe { source.configure_iq_receiver(100e6, 1e6, -20.0, None) }.unwrap();
        undated_until_the_next_samples(&mut source);

        dated_read(&mut source);
        unsafe { source.set_rf_span_hz(31e6) }.unwrap();
        undated_until_the_next_samples(&mut source);

        dated_read(&mut source);
        unsafe { source.stop_streaming() }.unwrap();
        assert_eq!(source.last_read_first_sample_ns(), None);
        assert!(read_within(&mut source, stride, 8).is_err());
        assert_eq!(source.last_read_first_sample_ns(), None);
    }
}

/// Nothing within the deadline is a timeout, as the unified read promises.
#[test]
fn a_deadline_read_with_nothing_queued_times_out() {
    let _guard = reset(&[]);
    let mut source = source(true, true);
    let mut buffer = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(20);
    match unsafe { source.read_samples_until(&mut buffer, 8, deadline) } {
        Err(Error::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::TimedOut),
        other => panic!("expected a timeout, got {other:?}"),
    }
}

/// A transmitter must not be started on a frequency or gain that was
/// never written. A device missing any one of the three TX nodes is
/// refused before the other two are touched.
#[test]
fn tx_configuration_refuses_a_missing_node_before_any_write() {
    for missing in ["main/centerfreq", "main/spanfreq", "main/transgain"] {
        let _guard = reset(&[]);
        CONFIG_AVAILABLE.with(|available| available.set(true));
        MISSING_CONFIG.with(|m| m.borrow_mut().push(missing));
        let mut source = source(false, false);
        let err = unsafe { source.configure_iq_transmitter(915e6, 10e6, -20.0) }
            .expect_err("a missing TX node is an error");
        assert!(err.to_string().contains(missing), "{err}");
        assert!(!calls().contains(&"config_write"), "{missing}");
    }
}

/// The mock declares -55 to +23 for gain. A gain outside what the
/// device declares is refused before anything is written; one inside it
/// writes centre, span and gain.
#[test]
fn tx_gain_is_checked_against_the_device_range_before_any_write() {
    let _guard = reset(&[]);
    for gain in [-56.0, 24.0, 1e6] {
        CONFIG_AVAILABLE.with(|available| available.set(true));
        CALLS.with(|calls| calls.borrow_mut().clear());
        let mut source = source(false, false);
        assert!(matches!(
            unsafe { source.configure_iq_transmitter(915e6, 10e6, gain) },
            Err(Error::Config(_))
        ));
        assert!(!calls().contains(&"config_write"));
    }
    CONFIG_AVAILABLE.with(|available| available.set(true));
    CALLS.with(|calls| calls.borrow_mut().clear());
    let mut source = source(false, false);
    unsafe { source.configure_iq_transmitter(915e6, 10e6, -20.0) }.unwrap();
    assert_eq!(
        calls()
            .iter()
            .filter(|&&call| call == "config_write")
            .count(),
        3
    );
}

#[test]
fn tx_gain_validation_refuses_a_device_without_a_usable_range() {
    assert!(validate_tx_gain_db(-20.0, -50.0, 10.0).is_ok());
    assert!(validate_tx_gain_db(-50.0, -50.0, 10.0).is_ok());
    assert!(validate_tx_gain_db(10.0, -50.0, 10.0).is_ok());
    assert!(validate_tx_gain_db(10.5, -50.0, 10.0).is_err());
    assert!(validate_tx_gain_db(f64::NAN, -50.0, 10.0).is_err());
    // No range to check against: nothing says the request can be met.
    assert!(validate_tx_gain_db(0.0, 0.0, 0.0).is_err());
    assert!(validate_tx_gain_db(0.0, f64::NAN, 10.0).is_err());
    assert!(validate_tx_gain_db(0.0, 10.0, -50.0).is_err());
}

/// A packet with no samples, as the SDK queues for metadata.
fn sampleless(stride: i64) -> FakePacket {
    FakePacket::iq(915e6, 15.36e6, stride, 0, 0.0)
}

/// A few sample-less packets ahead of real data do not end a
/// zero-budget drain: the data behind them is already queued.
#[test]
fn a_drain_reads_past_a_few_sampleless_packets() {
    let _guard = reset(&[]);
    let mut source = source(true, true);
    for _ in 0..3 {
        queue(sampleless(2));
    }
    queue(FakePacket::iq(915e6, 15.36e6, 2, 4, 1.0));
    let mut buffer = Vec::new();
    let n =
        unsafe { source.read_samples_within(&mut buffer, 4, std::time::Duration::ZERO) }.unwrap();
    assert_eq!(n, 4);
    assert_eq!(queued(), 0);
}

/// A device that queues nothing but sample-less packets cannot hold a
/// read past its budget: each is consumed without sleeping, so only the
/// budget check ends the loop.
#[test]
fn sampleless_packets_cannot_outlast_the_poll_budget() {
    let _guard = reset(&[]);
    let mut source = source(true, true);
    let allowance = NativeSdkSource::MAX_SAMPLELESS_PACKETS;
    for _ in 0..allowance + 5 {
        queue(sampleless(2));
    }
    let mut buffer = Vec::new();
    let n =
        unsafe { source.read_samples_within(&mut buffer, 4, std::time::Duration::ZERO) }.unwrap();
    assert_eq!(n, 0);
    assert_eq!(queued(), 5, "the read stopped at the allowance");

    // The deadline read reports that as the timeout it is.
    match unsafe { source.read_samples_until(&mut buffer, 4, std::time::Instant::now()) } {
        Err(Error::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::TimedOut),
        other => panic!("expected a timeout, got {other:?}"),
    }
}

/// The dual loop has the same bound.
#[test]
fn sampleless_packets_cannot_outlast_the_dual_poll_budget() {
    let _guard = reset(&[]);
    let mut source = source(true, true);
    let allowance = NativeSdkSource::MAX_SAMPLELESS_PACKETS;
    for _ in 0..allowance + 5 {
        queue(sampleless(4));
    }
    let (mut rx1, mut rx2) = (Vec::new(), Vec::new());
    let n = unsafe {
        source.read_samples_dual_within(&mut rx1, &mut rx2, 4, std::time::Duration::ZERO)
    }
    .unwrap();
    assert_eq!(n, 0);
    assert_eq!(queued(), 5);
}

/// Enumeration ends on the SDK's `EMPTY`; the mock never returns it.
#[test]
fn device_enumeration_is_capped() {
    let _guard = reset(&[]);
    ENUMERATE_FOREVER.with(|forever| forever.set(true));
    let mut source = source(false, false);
    let devices = unsafe { source.find_devices("spectranv6") }.unwrap();
    assert_eq!(
        devices.len(),
        NativeSdkSource::MAX_ENUMERATED_DEVICES as usize
    );
}

#[test]
fn eco_tx_span_is_independent_of_rate_and_adjustment_is_an_error() {
    let _guard = reset(&[]);
    CONFIG_AVAILABLE.set(true);
    let mut sdk = source(false, false);
    sdk.open_mode = Some(DeviceOpenMode::from_open_string(
        "spectranv6eco/iqtransmitter",
    ));
    unsafe {
        assert!(sdk.configure_iq_transmitter(21e6, 1e6, -20.0).is_err());
        assert!(!calls().contains(&"config_write"));
        for (rate, span) in [(1e6, 20e6), (10e6, 20e6), (30e6, 30e6)] {
            sdk.configure_iq_transmitter(915e6, rate, -20.0).unwrap();
            assert_eq!(last_value("main/spanfreq"), Some(span.to_string()));
        }
        sdk.open_mode = Some(DeviceOpenMode::from_open_string("spectranv6/iqtransmitter"));
        sdk.configure_iq_transmitter(915e6, 1e6, -20.0).unwrap();
        assert_eq!(last_value("main/spanfreq").as_deref(), Some("1000000"));
        ADJUST.set(true);
        assert!(sdk.configure_iq_transmitter(915e6, 1e6, -20.0).is_err());
    }
}

#[test]
fn eco_transceiver_uses_separate_rf_and_demodulator_settings() {
    let _guard = reset(&[]);
    CONFIG_AVAILABLE.set(true);
    MISSING_CONFIG.with(|m| m.borrow_mut().push("main/centerfreq"));
    let mut sdk = source(false, false);
    sdk.open_mode = Some(DeviceOpenMode::from_open_string(
        "spectranv6eco/iqtransceiver",
    ));
    unsafe {
        sdk.configure_iq_receiver(100e6, 3e6, -20.0, None).unwrap();
        assert_eq!(last_value("device/transmittermode").as_deref(), Some("Off"));
        assert_eq!(
            last_value("main/demodcenterfreq").as_deref(),
            Some("100000000")
        );
        assert_eq!(
            last_value("main/centerfreqrx").as_deref(),
            Some("102500000")
        );
        assert_eq!(sdk.instrument_health().receiver_offset_hz, Some(2.5e6));
        assert_eq!(last_value("main/spanfreq").as_deref(), Some("20000000"));
        assert_eq!(last_value("main/demodspanfreq").as_deref(), Some("2000000"));
        assert_eq!(sdk.set_rf_span_hz(31e6).unwrap(), 31e6);
        assert_eq!(
            last_value("main/centerfreqrx").as_deref(),
            Some("100000000")
        );
        assert_eq!(sdk.instrument_health().receiver_offset_hz, Some(0.));
        assert_eq!(last_value("main/spanfreq").as_deref(), Some("31000000"));
    }
}

#[test]
fn refused_dc_width_does_not_leave_the_filter_enabled() {
    let _guard = reset(&["disabled_width"]);
    CONFIG_AVAILABLE.set(true);
    let mut sdk = source(false, false);
    assert!(unsafe { sdk.set_dc_correction(DcCorrection::WidthHz(20_000)) }.is_err());
    assert_eq!(
        last_value("calibration/SpectranV6EcoDCFastOffset1/bypass").as_deref(),
        Some("true")
    );
    assert_eq!(
        last_value("calibration/SpectranV6EcoDCFastOffset1/frequency").as_deref(),
        Some("200000")
    );
}

#[test]
fn ready_open_refuses_a_busy_unit_and_opens_the_selected_serial() {
    let _guard = reset(&[]);
    let mut sdk = source(false, false);
    let mut info = AARTSAAPI_DeviceInfo {
        cbsize: std::mem::size_of::<AARTSAAPI_DeviceInfo>() as i64,
        serial_number: [0; 120],
        ready: 1,
        active: 1,
        superspeed: 1,
        boost: 0,
    };
    info.serial_number[0] = b'X' as WideChar;
    unsafe {
        sdk.stop_streaming().unwrap();
        let mode = "spectranv6eco/iqreceiver";
        assert!(matches!(
            sdk.open_ready_device(mode, &info),
            Err(Error::SdkApi {
                code: SdkError::Busy,
                ..
            })
        ));
        assert!(last_open_serial().is_none());
        info.active = 0;
        sdk.open_ready_device(mode, &info).unwrap();
        assert_eq!(sdk.instrument_health().usb_superspeed, Some(true));
        assert_eq!(last_open_serial().as_deref(), Some("X"));
    }
}

#[test]
fn dc_keep_restores_original_width_and_bypass_and_sweep_is_opt_in() {
    let _guard = reset(&[]);
    let mut sdk = source(false, false);
    const BYPASS: &str = "calibration/SpectranV6EcoDCFastOffset1/bypass";
    const WIDTH: &str = "calibration/SpectranV6EcoDCFastOffset1/frequency";
    unsafe {
        sdk.set_dc_correction(DcCorrection::Keep).unwrap();
        sdk.set_sweep_speed(SweepSpeed::Keep).unwrap();
        assert!(sdk.set_sweep_speed(SweepSpeed::UltraFast).is_err());
        CONFIG_AVAILABLE.set(true);
        assert!(sdk.set_dc_correction(DcCorrection::WidthHz(999)).is_err());
        assert!(!calls().contains(&"config_write"));
        sdk.set_dc_correction(DcCorrection::WidthHz(20_000))
            .unwrap();
        assert_eq!(last_value(WIDTH).as_deref(), Some("20000"));
        assert_eq!(last_value(BYPASS).as_deref(), Some("false"));
        sdk.set_dc_correction(DcCorrection::Off).unwrap();
        assert_eq!(last_value(BYPASS).as_deref(), Some("true"));
        sdk.set_dc_correction(DcCorrection::Keep).unwrap();
        assert_eq!(last_value(WIDTH).as_deref(), Some("200000"));
        assert_eq!(last_value(BYPASS).as_deref(), Some("true"));
        sdk.open_mode = Some(DeviceOpenMode::EcoSweepsa);
        assert!(sdk.set_dc_correction(DcCorrection::Off).is_err());
        sdk.set_sweep_speed(SweepSpeed::UltraFast).unwrap();
        assert_eq!(last_value("main/fsweep").as_deref(), Some("true"));
        sdk.set_sweep_speed(SweepSpeed::Normal).unwrap();
        assert_eq!(last_value("main/fsweep").as_deref(), Some("false"));
        MISSING_CONFIG.with(|m| m.borrow_mut().push("main/fsweep"));
        assert!(sdk.set_sweep_speed(SweepSpeed::UltraFast).is_err());
    }
}

#[test]
fn sweep_reports_its_own_limits_and_preserves_invalid_bin_positions() {
    let _guard = reset(&[]);
    CONFIG_AVAILABLE.set(true);
    let mut sdk = source(true, true);
    sdk.open_mode = Some(DeviceOpenMode::EcoSweepsa);
    let caps = unsafe { sdk.device_capabilities() }.unwrap();
    assert_eq!(caps.sweep_limits_hz(), Some((9e3, 8e9)));
    let mut packet = FakePacket::iq(500e6, 1e6, 3, 2, -93.);
    packet.flags = tx_flags::WARN_INACCURATE;
    packet.times = (2., 2.5);
    packet.floats[1] = f32::NAN;
    packet.floats[3] = f32::INFINITY;
    queue(packet);
    let mut bins = Vec::new();
    let meta = unsafe { sdk.read_spectra(&mut bins) }.unwrap().unwrap();
    assert_eq!(meta.frames, 2);
    assert_eq!(
        bins,
        [-93., f32::NEG_INFINITY, -93., f32::NEG_INFINITY, -93., -93.]
    );
    assert_eq!(sdk.last_sweep_period_s(), Some(0.25));
    assert_eq!(sdk.instrument_health().inaccurate_packets, 1);
    assert!(!sdk.take_overrun());
    assert_eq!(sdk.instrument_health().invalid_spectrum_bins, 2);
    assert_eq!(sdk.instrument_health().packets, 1);
    assert_eq!(queued(), 0);
}
