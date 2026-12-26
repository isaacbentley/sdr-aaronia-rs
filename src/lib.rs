#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("../README.md")]
//! Aaronia RTSA Suite SDK and HTTP Streaming Client
//!
//! Provides a unified interface for connecting to Aaronia Spectran V6 units over
//! the Aaronia RTSA HTTP API, the Native C++ SDK, or reading raw IQ data from files.

/// Compile-checks the Rust snippets in the standalone guides.
///
/// `README.md` is doctested by the `include_str!` above; the guides in
/// `docs/` live outside the API documentation but must not rot either —
/// a snippet that no longer compiles is worse than no snippet.
/// `cfg(doctest)` means this module exists only while doctests run, so
/// nothing is added to the rendered docs.
#[cfg(doctest)]
#[doc = include_str!("../docs/QUICKSTART.md")]
mod quickstart_guide {}

#[cfg(doctest)]
#[doc = include_str!("../docs/USAGE.md")]
mod usage_guide {}

#[cfg(doctest)]
#[doc = include_str!("../PLUGINS.md")]
mod plugins_guide {}

#[cfg(doctest)]
#[doc = include_str!("../docs/SYNC.md")]
mod sync_guide {}

#[cfg(feature = "ffi")]
#[cfg_attr(docsrs, doc(cfg(feature = "ffi")))]
pub mod c_api;
pub mod capabilities;
pub mod instrument;
/// Version of the driver linked into this build, for capture provenance.
pub const DRIVER_VERSION: &str = env!("CARGO_PKG_VERSION");
#[cfg(feature = "file")]
#[cfg_attr(docsrs, doc(cfg(feature = "file")))]
pub mod decompression;
pub mod detection;
pub mod error;
#[cfg(feature = "file")]
#[cfg_attr(docsrs, doc(cfg(feature = "file")))]
pub mod file_source;
#[cfg(feature = "http")]
#[cfg_attr(docsrs, doc(cfg(feature = "http")))]
pub mod http_endpoints;
// The `/stream` client `HttpSource` and `SpectranSource`'s HTTP backend
// share: opening, stall timeouts, decoding, reconnecting.
#[cfg(any(feature = "futuresdr", all(feature = "http", feature = "file")))]
mod http_engine;
#[cfg(feature = "futuresdr")]
#[cfg_attr(docsrs, doc(cfg(feature = "futuresdr")))]
pub mod http_sink;
#[cfg(feature = "futuresdr")]
#[cfg_attr(docsrs, doc(cfg(feature = "futuresdr")))]
pub mod http_source;
#[cfg(feature = "http")]
#[cfg_attr(docsrs, doc(cfg(feature = "http")))]
pub mod http_streaming;
pub mod kwargs;
#[cfg(feature = "http")]
#[cfg_attr(docsrs, doc(cfg(feature = "http")))]
pub mod link_budget;
#[cfg(feature = "seify")]
#[cfg_attr(docsrs, doc(cfg(feature = "seify")))]
pub mod seify_impl;
/// Where the sample stream broke, and what that invalidates
pub mod stream_break;
pub mod stream_geometry;
pub mod unified_sink;
#[cfg(all(feature = "http", feature = "file"))]
#[cfg_attr(docsrs, doc(cfg(all(feature = "http", feature = "file"))))]
pub mod unified_source;
pub mod utils;

pub use error::{Error, Result};
pub use num_complex::Complex32;
pub use utils::RxChannel;

#[cfg(all(
    feature = "native-sdk",
    any(target_os = "windows", target_os = "linux"),
    target_pointer_width = "64"
))]
#[cfg_attr(docsrs, doc(cfg(feature = "native-sdk")))]
pub mod native_sdk;

#[cfg(all(
    feature = "native-sdk",
    any(target_os = "windows", target_os = "linux"),
    target_pointer_width = "64"
))]
#[cfg_attr(docsrs, doc(cfg(feature = "native-sdk")))]
pub mod sdk_source;

#[cfg(all(
    feature = "native-sdk",
    any(target_os = "windows", target_os = "linux"),
    target_pointer_width = "64"
))]
#[cfg_attr(docsrs, doc(cfg(feature = "native-sdk")))]
pub mod sdk_sink;

#[cfg(any(
    all(feature = "http", feature = "file"),
    all(
        feature = "native-sdk",
        any(target_os = "windows", target_os = "linux"),
        target_pointer_width = "64"
    )
))]
mod sample_clock;

#[cfg(all(
    feature = "native-sdk",
    any(target_os = "windows", target_os = "linux"),
    target_pointer_width = "64"
))]
#[cfg_attr(docsrs, doc(cfg(feature = "native-sdk")))]
pub use native_sdk::{NativeSdkClient, NativeSdkSource};

#[cfg(feature = "ffi")]
#[cfg_attr(docsrs, doc(cfg(feature = "ffi")))]
pub use c_api::{
    CSpectranSourceType, FfiComplex, FfiDeviceCapabilities, FfiDeviceSensors, FfiServerInfo,
    FfiSourceInfo, SpectranFfiError, spectran_endpoints_client_control_recording,
    spectran_endpoints_client_control_streaming, spectran_endpoints_client_free,
    spectran_endpoints_client_get_info, spectran_endpoints_client_get_sensors,
    spectran_endpoints_client_new, spectran_get_error_message,
    spectran_iq_sample_rate_for_bandwidth, spectran_last_error, spectran_sdk_installed,
    spectran_server_info_free, spectran_sink_build, spectran_sink_builder_center_frequency_hz,
    spectran_sink_builder_device_serial, spectran_sink_builder_free, spectran_sink_builder_new,
    spectran_sink_builder_sample_rate_hz, spectran_sink_builder_trans_gain_db, spectran_sink_free,
    spectran_sink_get_master_stream_time_ns, spectran_sink_initialize,
    spectran_sink_set_center_frequency_hz, spectran_sink_set_sample_rate_hz,
    spectran_sink_set_trans_gain_db, spectran_sink_stop_streaming, spectran_sink_supported,
    spectran_sink_write_samples, spectran_source_build, spectran_source_builder_auto_reconnect,
    spectran_source_builder_center_frequency_hz, spectran_source_builder_device_serial,
    spectran_source_builder_file_source, spectran_source_builder_force_source_type,
    spectran_source_builder_free, spectran_source_builder_http_source,
    spectran_source_builder_listen_only, spectran_source_builder_native_options,
    spectran_source_builder_new, spectran_source_builder_read_timeout_us,
    spectran_source_builder_receiver_channel, spectran_source_builder_reference_level_dbm,
    spectran_source_builder_sample_rate_hz, spectran_source_builder_stream_format,
    spectran_source_builder_stream_scale, spectran_source_capabilities_free,
    spectran_source_capabilities_json, spectran_source_free, spectran_source_get_capabilities,
    spectran_source_get_cumulative_drops, spectran_source_get_gps_time_ns,
    spectran_source_get_last_timestamp_ns, spectran_source_get_master_stream_time_ns,
    spectran_source_get_sensors, spectran_source_get_source_info, spectran_source_info_free,
    spectran_source_read_samples, spectran_source_read_samples_dual,
    spectran_source_read_samples_dual_timeout, spectran_source_read_samples_timeout,
    spectran_source_rf_span_range, spectran_source_set_center_frequency_hz,
    spectran_source_set_clock_source, spectran_source_set_reference_level_dbm,
    spectran_source_set_rf_span_hz, spectran_source_set_sample_rate_hz,
    spectran_source_start_streaming, spectran_source_stop_streaming, spectran_source_take_overrun,
    spectran_string_free, spectran_usable_bandwidth_hz,
};
pub use detection::{get_sdk_library_path, get_sdk_path, get_xml_config_path, is_sdk_installed};
#[cfg(feature = "file")]
#[cfg_attr(docsrs, doc(cfg(feature = "file")))]
pub use file_source::{RtsaMetadata, RtsaSource, SampleData};
/// HTTP Endpoints management
#[cfg(feature = "http")]
#[cfg_attr(docsrs, doc(cfg(feature = "http")))]
pub use http_endpoints::{AuthMethod, HttpEndpointsClient, ServerInfo, UserInfo};
#[cfg(feature = "futuresdr")]
#[cfg_attr(docsrs, doc(cfg(feature = "futuresdr")))]
pub use http_sink::{HttpSink, HttpSinkBuilder};
/// HTTP IQ streaming client
#[cfg(feature = "futuresdr")]
#[cfg_attr(docsrs, doc(cfg(feature = "futuresdr")))]
pub use http_source::{HttpSource, HttpSourceBuilder, StreamStats};
/// Stream parsing for HTTP IQ packets
#[cfg(feature = "http")]
#[cfg_attr(docsrs, doc(cfg(feature = "http")))]
pub use http_streaming::{
    PacketMetadata, ParsedItem, PayloadType, StreamFormat, StreamPacket, StreamParser,
    StreamingPerformanceStats,
};
/// Link budget: whether the path can carry the span that was asked for
#[cfg(feature = "http")]
#[cfg_attr(docsrs, doc(cfg(feature = "http")))]
pub use link_budget::{
    LINK_PROBE_SETTLE, LinkBudgetVerdict, MIN_PROBE_WINDOW, ThroughputMeasurement, ThroughputMeter,
    max_sustainable_bandwidth, max_sustainable_bandwidth_for_format,
    max_sustainable_sample_rate_below, max_sustainable_sample_rate_for_format,
    measure_link_throughput, measure_link_throughput_with, required_byte_rate,
    required_byte_rate_for_format,
};
/// Stream-break reporting, shared by every source that can lose continuity
pub use stream_break::{RecordingBreakSink, StreamBreakSink, StreamDiscontinuity};
/// Unified SDR Source abstraction
#[cfg(all(feature = "http", feature = "file"))]
#[cfg_attr(docsrs, doc(cfg(all(feature = "http", feature = "file"))))]
pub use unified_source::{
    SourceInfo, SourceType, SpectranConfig, SpectranSource, SpectranSourceBuilder,
};
/// Utilities for DB/linear conversions and string parsing
pub use utils::{
    DEFAULT_HTTP_PORT, DEFAULT_HTTP_URL, IQ_CLOCK_HZ, LEGACY_HTTP_PORT, USABLE_BANDWIDTH_RATIO,
    db_to_linear, decimation_index_for_bandwidth, decimation_index_for_rate, format_frequency,
    format_sample_rate, http_port_mismatch_hint, iq_sample_rate_for_bandwidth,
    iq_sample_rate_for_decimation_index, iq_sample_rates, iq_sample_rates_for_clock, linear_to_db,
    nearest_iq_sample_rate, parse_frequency, parse_sample_rate, usable_bandwidth_hz,
};
