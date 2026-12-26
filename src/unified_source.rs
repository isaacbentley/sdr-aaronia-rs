//! Unified Aaronia Source API
//!
//! This module provides a unified interface for accessing Aaronia devices
//! and data sources. It automatically detects and prioritizes available
//! connection methods in the following order:
//! 1. Native SDK (if installed and feature enabled)
//! 2. HTTP streaming (if device accessible via network)
//! 3. File sources (RTSA files)
//!
//! The goal is to provide a seamless developer experience where the
//! underlying connection method is abstracted away.

use crate::sample_clock::SampleClock;
use crate::utils::{RECEIVER_CLOCKS_HZ, validate_iq_mode};
use crate::{Error, Result};
use num_complex::Complex32;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{debug, info, warn};

use crate::file_source::RtsaSource;
use crate::http_endpoints::HttpEndpointsClient;
use crate::http_engine::{
    CaptureTuning, Chunks, EngineOptions, HttpStreamEngine, ReconnectPolicy, SharedTuning,
    StreamEvent, StreamGap,
};

#[cfg(all(
    feature = "native-sdk",
    any(target_os = "windows", target_os = "linux"),
    target_pointer_width = "64"
))]
use crate::native_sdk::NativeSdkSource;

#[cfg(all(
    feature = "native-sdk",
    any(target_os = "windows", target_os = "linux"),
    target_pointer_width = "64"
))]
use crate::detection::is_sdk_installed;

/// Represents the different types of Aaronia data sources
#[derive(Debug, Clone, PartialEq)]
pub enum SourceType {
    /// Native SDK connection (highest priority)
    NativeSdk,
    /// HTTP streaming connection
    Http,
    /// File-based source (RTSA files)
    File,
}

pub use crate::utils::RxChannel;

/// Default blocking-read timeout — see [`SpectranConfig::read_timeout`].
pub const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Widest receiver clock across the Spectran V6 family (491.52 MHz), used
/// for HTTP sample-rate bounds checking so wideband V6 / V6 PLUS units
/// (> 61.44 MS/s) are accepted over HTTP.
const MAX_HTTP_RECEIVER_CLOCK_HZ: f64 = RECEIVER_CLOCKS_HZ[RECEIVER_CLOCKS_HZ.len() - 1];

/// Cap on read-deadline offsets so `Instant::now() + timeout` can never
/// overflow/panic when callers pass `Duration::MAX` or `u64::MAX` µs.
const MAX_READ_DEADLINE_TIMEOUT: Duration = Duration::from_secs(86_400 * 365);

fn deadline_after(timeout: Duration) -> tokio::time::Instant {
    let capped = timeout.min(MAX_READ_DEADLINE_TIMEOUT);
    let now = tokio::time::Instant::now();
    now.checked_add(capped)
        .unwrap_or_else(|| now + Duration::from_secs(86_400))
}

/// Attempts made when first reaching the RTSA server, including the
/// initial try. Connecting to a freshly-resolved hostname (notably
/// `*.local` via mDNS) fails on the first attempt often enough that a
/// single shot made "server not running" the default first impression
/// even when the server was up.
const CONNECT_ATTEMPTS: u32 = 4;

/// First backoff after a failed connect attempt; doubles up to
/// [`CONNECT_BACKOFF_MAX`].
const CONNECT_BACKOFF_INITIAL: Duration = Duration::from_millis(250);

/// Ceiling for the connect backoff.
const CONNECT_BACKOFF_MAX: Duration = Duration::from_secs(2);

/// How the HTTP reader reconnects with [`SpectranConfig::auto_reconnect`]:
/// 5 attempts, 250 ms doubling to 4 s (≈8 s across all of them), before it
/// gives up and reads report a closed stream. The ceiling is kept well
/// inside the default [`DEFAULT_READ_TIMEOUT`] so a successful reconnect
/// stays invisible to a caller blocked in `read_samples`. A connection that
/// survives 30 s earns the budget back.
const RECONNECT: ReconnectPolicy = ReconnectPolicy {
    first_delay: Duration::from_millis(250),
    max_delay: Duration::from_secs(4),
    attempts: Some(5),
    healthy_after: Duration::from_secs(30),
};

/// One IQ packet from the HTTP reader task: its samples, whether a break in
/// the stream precedes them, the drop detector's running total, the start
/// timestamp in nanoseconds, and the centre frequency and sample rate it was
/// captured at.
type HttpPacket = (Vec<Complex32>, bool, u64, i64, f64, f64);

/// Samples the HTTP reader task may have queued for the reads at once:
/// 64 MB of `Complex32`.
///
/// The packet channel is bounded in packets, and a packet is as large as the
/// server says it is — up to the parser's payload cap, where a hundred of
/// them is gigabytes. This bounds what is queued in the unit that costs
/// memory. It sits above a full channel of real packets (100 × 49 152
/// samples, the size a V6 sends at full span), so an honest stream never
/// waits on it; past it the reader task waits, the engine's chunk channel
/// fills and TCP flow control holds the server.
const HTTP_QUEUE_SAMPLES: usize = 8 * 1024 * 1024;

/// What a packet of `samples` samples costs against [`HTTP_QUEUE_SAMPLES`]:
/// its length, but never nothing (an empty packet still takes a slot) and
/// never more than the whole budget (or it could not be queued at all).
fn queue_cost(samples: usize) -> u32 {
    samples.clamp(1, HTTP_QUEUE_SAMPLES) as u32
}

/// What the server is actually delivering, read back from packet
/// metadata.
///
/// A requested sample rate is not necessarily the one you get: the
/// device halves its top rate down a ladder and quietly snaps anything
/// else to a rung, so on a V6 ECO, whose top rate is 61.44 MHz, asking
/// for 12.288 MHz yields 15.36 MHz. Reporting the request back to
/// callers made the crate,
/// and every binding above it, describe a capture that was not
/// happening. These fields are `0.0` until the first packet arrives.
#[derive(Debug, Clone, Copy, Default)]
struct ObservedStream {
    sample_rate_hz: f64,
    center_frequency_hz: f64,
    bandwidth_hz: f64,
}

/// Hard ceiling on the total time spent retrying, measured from the
/// first attempt.
///
/// Attempt count alone doesn't bound the wall-clock cost: each attempt
/// can itself burn the client's 5 s connect timeout (a black-holed
/// route, rather than a prompt refusal), so 4 attempts plus backoff
/// could stall an application's startup for ~21 s. A wrong hostname
/// should report itself quickly; this keeps the worst case predictable
/// regardless of how slowly individual attempts fail.
const CONNECT_TOTAL_BUDGET: Duration = Duration::from_secs(10);

/// Whether a failure is worth retrying: transport-level problems (DNS
/// not yet resolvable, connection refused, timeout) and server-side
/// 5xx/408/429 are transient. A 4xx (bad request, unauthorized) or a
/// config error will fail identically on every retry, so those return
/// immediately rather than burning the backoff budget.
fn is_retryable(e: &Error) -> bool {
    match e {
        Error::Transport(_) => true,
        Error::Http { status, .. } => {
            status.is_server_error()
                || *status == reqwest::StatusCode::REQUEST_TIMEOUT
                || *status == reqwest::StatusCode::TOO_MANY_REQUESTS
        }
        _ => false,
    }
}

/// Run `op` until it succeeds, retrying transient failures with
/// exponential backoff. Returns the last error once attempts are
/// exhausted, so the caller's error message is the real one rather than
/// a synthetic "gave up".
async fn retry_connect<F, Fut, T>(what: &str, mut op: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let started = std::time::Instant::now();
    let mut backoff = CONNECT_BACKOFF_INITIAL;
    for attempt in 1..=CONNECT_ATTEMPTS {
        match op().await {
            Ok(v) => {
                if attempt > 1 {
                    info!("{what} succeeded on attempt {attempt}/{CONNECT_ATTEMPTS}");
                }
                return Ok(v);
            }
            Err(e) if attempt < CONNECT_ATTEMPTS && is_retryable(&e) => {
                // Stop if the next attempt couldn't finish inside the
                // budget anyway — slow failures, not just numerous ones,
                // are what stall a caller's startup.
                let elapsed = started.elapsed();
                if elapsed + backoff >= CONNECT_TOTAL_BUDGET {
                    warn!(
                        "{what} failed after {elapsed:?} (attempt {attempt}/{CONNECT_ATTEMPTS}); \
                         retry budget of {CONNECT_TOTAL_BUDGET:?} exhausted: {e}"
                    );
                    return Err(e);
                }
                warn!(
                    "{what} failed (attempt {attempt}/{CONNECT_ATTEMPTS}), retrying in {backoff:?}: {e}"
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(CONNECT_BACKOFF_MAX);
            }
            Err(e) => return Err(e),
        }
    }
    // Only reachable if CONNECT_ATTEMPTS were 0; the final attempt above
    // always returns.
    unreachable!("retry loop returns on the final attempt")
}

/// The HTTP backend's reader task: run `engine` until it gives up or the
/// reads are gone, sending each IQ packet on with the geometry it was
/// captured at and whether a break in the stream precedes it.
///
/// The capture frequency and rate ride with the samples they belong to.
/// Reading them from shared state at consume time instead would race this
/// task, which runs ahead of the reads: a buffer parsed before a retune
/// would be tagged with the frequency after it.
async fn forward_http_stream(
    mut engine: HttpStreamEngine,
    sender: tokio::sync::mpsc::Sender<HttpPacket>,
    observed: Arc<Mutex<ObservedStream>>,
    rate_bits: Arc<std::sync::atomic::AtomicU64>,
    queue_budget: Arc<tokio::sync::Semaphore>,
) {
    // A break the next packet must carry: a server gap or backward
    // timestamp step, a lost packet, or a reconnect — samples were missed,
    // or the packets either side do not follow one another, and a consumer
    // stitching buffers needs to know where.
    let mut break_pending = false;
    // Whether any packet has reached the reads: nothing precedes the first
    // one, so a break before it is no break at all.
    let mut delivered_any = false;
    let mut cumulative_drops = 0u64;
    let mut warned_non_iq = false;
    loop {
        let chunks = match engine.next_chunks(None).await {
            Chunks::Got(chunks) => chunks,
            Chunks::Idle => continue,
            // The budget is spent (or reconnecting is off): ending the task
            // drops `sender`, which reads report as a closed stream.
            Chunks::Finished => return,
        };
        for chunk in &chunks {
            // `Err` gave the connection up; the rest of these chunks came
            // from it.
            let Ok(events) = engine.decode(chunk) else {
                break;
            };
            for event in events {
                let packet = match event {
                    StreamEvent::Iq(packet) => packet,
                    StreamEvent::Break(gap) => {
                        if let StreamGap::Server { drops, .. } = gap {
                            cumulative_drops = drops;
                        }
                        break_pending = true;
                        continue;
                    }
                    StreamEvent::NonIq { payload, undecoded } => {
                        if !std::mem::replace(&mut warned_non_iq, true) {
                            warn!(
                                "The HTTP stream carries {payload:?} packets as well as IQ{}; \
                                 they are skipped",
                                undecoded.map_or(String::new(), |e| format!(" ({e})")),
                            );
                        }
                        continue;
                    }
                };
                // Record what the server says it is sending, so callers see
                // the real rate rather than the one they asked for.
                {
                    let cfg = &packet.sdr_config;
                    let mut obs = observed.lock().unwrap_or_else(|p| p.into_inner());
                    if cfg.sample_rate_hz.is_finite() && cfg.sample_rate_hz > 0.0 {
                        obs.sample_rate_hz = cfg.sample_rate_hz;
                        rate_bits.store(
                            cfg.sample_rate_hz.to_bits(),
                            std::sync::atomic::Ordering::Relaxed,
                        );
                    }
                    if cfg.center_frequency_hz.is_finite() && cfg.center_frequency_hz > 0.0 {
                        obs.center_frequency_hz = cfg.center_frequency_hz;
                    }
                    if cfg.bandwidth_hz.is_finite() && cfg.bandwidth_hz > 0.0 {
                        obs.bandwidth_hz = cfg.bandwidth_hz;
                    }
                }
                let after_break = std::mem::take(&mut break_pending) && delivered_any;
                let timestamp_ns = packet.metadata.start_time_ns().unwrap_or(0);
                let center_hz = packet.sdr_config.center_frequency_hz;
                let rate_hz = packet.sdr_config.sample_rate_hz;
                // Room for this packet's samples, which the read that takes
                // it gives back. Watching the channel as well: a reader
                // that has gone will never make room.
                tokio::select! {
                    permit = queue_budget.acquire_many(queue_cost(packet.samples.len())) => {
                        match permit {
                            Ok(permit) => permit.forget(),
                            Err(_) => return,
                        }
                    }
                    () = sender.closed() => {
                        info!("Receiver dropped, HTTP streaming task exiting.");
                        return;
                    }
                }
                if sender
                    .send((
                        packet.samples,
                        after_break,
                        cumulative_drops,
                        timestamp_ns,
                        center_hz,
                        rate_hz,
                    ))
                    .await
                    .is_err()
                {
                    info!("Receiver dropped, HTTP streaming task exiting.");
                    return;
                }
                delivered_any = true;
            }
        }
    }
}

/// Configuration for the unified Aaronia source
#[derive(Debug, Clone)]
pub struct SpectranConfig {
    /// Explicit native receive mode, RF span and raw clock/decimation.
    pub native: crate::capabilities::NativeReceiverOptions,
    /// Centre frequency in Hz
    pub center_frequency_hz: f64,
    /// IQ **sample rate** (Fs) in Hz. The device key behind it is
    /// `spanfreq`, but in IQ mode that key selects a rate off the
    /// decimation ladder rather than an occupied RF bandwidth — the
    /// alias-free RX bandwidth is strictly smaller (see
    /// [`bandwidth_hz`](field@Self::bandwidth_hz)).
    pub sample_rate_hz: f64,
    /// Usable **RX / real-time bandwidth** in Hz: the alias-free RF span
    /// actually captured. Strictly less than
    /// [`sample_rate_hz`](field@Self::sample_rate_hz) — the anti-alias
    /// filter rolls off the remaining fraction, measured at 0.8 of the
    /// rate on a V6 ECO (49.152 MHz usable inside a 61.44 MHz Fs
    /// capture).
    /// `0.0` means "unknown" (a live backend that hasn't reported it);
    /// file sources populate it from the RTSA sub-stream span.
    pub bandwidth_hz: f64,
    /// Reference level in dBm
    pub reference_level_dbm: f64,
    /// Device serial number (optional, uses first available if None)
    pub device_serial: Option<String>,
    /// HTTP base URL (for HTTP sources)
    pub http_base_url: Option<String>,
    /// File path (for file sources)
    pub file_path: Option<String>,
    /// Force a specific source type (skips auto-detection)
    pub force_source_type: Option<SourceType>,
    /// Stream format for HTTP sources
    pub stream_format: Option<crate::http_streaming::StreamFormat>,
    /// Stream scale for HTTP sources
    pub stream_scale: Option<f64>,
    /// Receiver channel selection. Only meaningful for native-SDK
    /// sources in `spectranv6/raw` mode; `None` keeps the SDK default
    /// (`Rx1`). Ignored by HTTP and file backends (their channel
    /// routing lives in the RTSA Suite mission graph).
    pub receiver_channel: Option<RxChannel>,
    /// How long a blocking read waits for samples before returning
    /// [`Error::Io`] with [`std::io::ErrorKind::TimedOut`]. Applies to
    /// [`SpectranSource::read_samples`] on HTTP and native-SDK sources; the
    /// deadline-taking reads ([`SpectranSource::read_samples_deadline`],
    /// and therefore the SoapySDR/seify paths) use their caller's
    /// timeout instead.
    ///
    /// Default: 30 s. Lower it for dashboards that would rather show a
    /// gap than stall; raise it for slow sweeps.
    pub read_timeout: Duration,
    /// Reconnect the HTTP sample stream automatically when the server
    /// closes it or the transport fails (default: `true`).
    ///
    /// An RTSA-Suite restart or a brief network drop otherwise ends the
    /// session permanently: the reader task exits and every subsequent
    /// read reports a closed stream ([`Error::StreamClosed`]). With this
    /// enabled the reader retries a bounded number of times, re-applies the
    /// current tuning before each attempt (the server may have come back on
    /// its mission's frequency) unless the source is listen-only, and flags
    /// the first packet after the gap as an overrun so callers can tell
    /// that samples were missed. Once the attempts are exhausted the stream
    /// ends exactly as it does with this disabled.
    ///
    /// Ignored by the file and native-SDK backends.
    pub auto_reconnect: bool,
}

impl Default for SpectranConfig {
    fn default() -> Self {
        Self {
            native: Default::default(),
            center_frequency_hz: 2.44e9, // 2.44 GHz (ISM band)
            sample_rate_hz: 15.36e6,     // 15.36 MHz sample rate
            bandwidth_hz: 0.0,           // unknown until a source reports it
            reference_level_dbm: -20.0,  // -20 dBm
            device_serial: None,
            http_base_url: None,
            file_path: None,
            force_source_type: None,
            stream_format: None,
            stream_scale: None,
            receiver_channel: None,
            read_timeout: DEFAULT_READ_TIMEOUT,
            auto_reconnect: true,
        }
    }
}

impl SpectranConfig {
    /// Create a new configuration for file source
    pub fn from_file<P: AsRef<Path>>(file_path: P) -> Self {
        Self {
            file_path: Some(file_path.as_ref().to_string_lossy().to_string()),
            force_source_type: Some(SourceType::File),
            ..Default::default()
        }
    }

    /// Create a new configuration for HTTP source
    pub fn from_http(base_url: &str) -> Self {
        Self {
            http_base_url: Some(base_url.to_string()),
            force_source_type: Some(SourceType::Http),
            ..Default::default()
        }
    }

    /// Force the use of native SDK
    #[must_use]
    pub fn force_native_sdk(mut self) -> Self {
        self.force_source_type = Some(SourceType::NativeSdk);
        self
    }

    /// Set the centre frequency in Hz.
    #[must_use]
    pub fn center_frequency_hz(mut self, hz: f64) -> Self {
        self.center_frequency_hz = hz;
        self
    }

    /// Set the IQ sample rate in Hz.
    ///
    /// Before 0.10 this knob was also spelled `span_frequency`, which
    /// named the same quantity: the request selects a rate off the
    /// device's decimation ladder, and the HTTP backend delivers exactly
    /// it. One name now.
    #[must_use]
    pub fn sample_rate_hz(mut self, hz: f64) -> Self {
        self.sample_rate_hz = hz;
        self
    }

    /// Set the reference level in dBm.
    #[must_use]
    pub fn reference_level_dbm(mut self, dbm: f64) -> Self {
        self.reference_level_dbm = dbm;
        self
    }

    /// Set the HTTP wire format for `/stream` (default when unset:
    /// [`StreamFormat::Float32`](crate::http_streaming::StreamFormat)).
    /// Only meaningful for HTTP sources; ignored by file and native-SDK
    /// backends.
    #[must_use]
    pub fn stream_format(mut self, format: crate::http_streaming::StreamFormat) -> Self {
        self.stream_format = Some(format);
        self
    }

    /// Set the server-side `?scale=N` integer encode multiplier for
    /// `/stream`. Only meaningful for HTTP sources with an integer wire
    /// format.
    #[must_use]
    pub fn stream_scale(mut self, scale: f64) -> Self {
        self.stream_scale = Some(scale);
        self
    }

    /// Convenience method for HTTP streaming over constrained networks.
    ///
    /// Sets the wire format to `Int16` and the scale factor to `32767.0`.
    /// This halves the network bandwidth requirement compared to the
    /// default `Float32` format (e.g. ~370 MB/s instead of ~740 MB/s at
    /// 92 MSPS), at the cost of a slightly higher CPU decode overhead and
    /// 16-bit quantization (~96 dB dynamic range).
    #[must_use]
    pub fn low_bandwidth_mode(mut self) -> Self {
        self.stream_format = Some(crate::http_streaming::StreamFormat::Int16);
        self.stream_scale = Some(32767.0);
        self
    }

    /// Set the device serial number
    #[must_use]
    pub fn device_serial(mut self, serial: String) -> Self {
        self.device_serial = Some(serial);
        self
    }

    /// Select the receiver channel(s) for native-SDK captures
    /// (`spectranv6/raw` only). With [`RxChannel::Rx1And2`], read both
    /// channels via [`SpectranSource::read_samples_dual`]; the mono
    /// [`SpectranSource::read_samples`] on a dual stream is rejected by
    /// the stream's read-mode latch rather than silently returning one
    /// channel.
    #[must_use]
    pub fn receiver_channel(mut self, channel: RxChannel) -> Self {
        self.receiver_channel = Some(channel);
        self
    }

    /// Set how long a blocking read waits before timing out
    /// (default 30 s) — see [`SpectranConfig::read_timeout`].
    #[must_use]
    pub fn read_timeout(mut self, timeout: Duration) -> Self {
        self.read_timeout = timeout;
        self
    }

    /// Enable or disable automatic stream reconnection (default: on) —
    /// see [`SpectranConfig::auto_reconnect`].
    #[must_use]
    pub fn auto_reconnect(mut self, enabled: bool) -> Self {
        self.auto_reconnect = enabled;
        self
    }
}

/// Unified Aaronia source that automatically selects the best available connection method
pub struct SpectranSource {
    config: SpectranConfig,
    source_type: SourceType,
    sample_buffer: VecDeque<Complex32>,
    /// Capture frequency of whatever is sitting in `sample_buffer`, so a
    /// leftover tail is never merged into a read at another frequency.
    sample_buffer_freq_hz: f64,
    sample_buffer_rate_hz: f64,
    /// Whether the stashed samples in `sample_buffer` begin immediately
    /// after a break in the stream.
    ///
    /// A gap has a *position*, not merely a presence. Assembly used to
    /// note a dropped chunk and carry on concatenating, so the block
    /// handed back straddled the hole while the overrun flag said only
    /// "somewhere in there" — and a consumer resetting its filters once,
    /// before the block, still ran the discontinuity through them. The
    /// gap is now put on a read boundary instead, exactly as a retune
    /// is, and this carries the flag to the read that starts there.
    sample_buffer_after_gap: bool,
    /// The times of the samples in `sample_buffer` (HTTP): one anchor per
    /// packet, holding exactly as many samples as the buffer does between
    /// reads.
    sample_clock: SampleClock,
    /// What [`SpectranSource::last_read_first_sample_ns`] answers on HTTP.
    last_read_first_sample_ns: Option<i64>,
    /// Capture frequency of the samples the most recent read returned —
    /// what the stream itself reported, not what was requested. Read it
    /// with [`SpectranSource::capture_frequency_hz`].
    last_read_frequency_hz: f64,
    last_read_sample_rate_hz: f64,

    // Source-specific implementations
    #[cfg(all(
        feature = "native-sdk",
        any(target_os = "windows", target_os = "linux"),
        target_pointer_width = "64"
    ))]
    native_source: Option<NativeSdkSource>,
    #[cfg(all(
        feature = "native-sdk",
        any(target_os = "windows", target_os = "linux"),
        target_pointer_width = "64"
    ))]
    dc_correction: crate::capabilities::DcCorrection,

    http_auth: crate::http_endpoints::AuthMethod,
    /// Shared with the HTTP reader task, which reads it before
    /// re-applying tuning on a reconnect, so [`Self::set_listen_only`]
    /// reaches a stream that is already running.
    listen_only: Arc<AtomicBool>,
    http_client: Option<HttpEndpointsClient>,
    /// Stream parameters as the server reports them, updated by the HTTP
    /// reader task. Preferred over the configured values when reporting
    /// state, because the device may not honour a request exactly.
    http_observed: Option<Arc<Mutex<ObservedStream>>>,
    /// The observed sample rate as `f64` bits, updated by the reader task,
    /// so per-packet readers (`sample_rate_hz`) take no lock.
    http_rate_bits: Option<Arc<std::sync::atomic::AtomicU64>>,
    /// The tuning this source has applied to the device, which the HTTP
    /// reader task re-applies before each reconnect attempt: `None` inside
    /// until a capture write has succeeded (a listen-only start writes
    /// none). The retune setters hold it across their PUT and store the new
    /// tuple only on success — see [`SharedTuning`] and
    /// [`Self::apply_http_tuning`].
    http_tuning: Option<SharedTuning>,
    /// The reader task's allowance of queued samples
    /// ([`HTTP_QUEUE_SAMPLES`]); each packet a read takes gives its share
    /// back.
    http_queue_budget: Option<Arc<tokio::sync::Semaphore>>,
    file_source: Option<RtsaSource>,
    /// IQ packets from the HTTP reader task, each flagged when a break in
    /// the stream precedes it — see `pending_overrun`.
    http_receiver: Option<tokio::sync::mpsc::Receiver<HttpPacket>>,
    /// Background task running the HTTP stream engine. Held so it can be
    /// aborted on `stop_streaming` / drop, which drops the engine and with
    /// it the open `/stream` connection — otherwise the device keeps
    /// streaming to a task nobody reads.
    http_task: Option<tokio::task::JoinHandle<()>>,
    /// Latches `true` when a received HTTP chunk carried a detected
    /// drop, until [`Self::take_overrun`] reads and clears it.
    /// Both the HTTP and native-SDK backends populate overrun detection
    /// (see [`Self::take_overrun`]).
    pending_overrun: bool,
    /// Cumulative number of drops reported by the `DropDetector`.
    cumulative_drops: u64,
    /// Hardware timestamp (in nanoseconds since UNIX epoch) of the most
    /// recently received sample block.
    last_timestamp_ns: i64,
    /// Reusable staging buffer for readers that must hand samples to a
    /// caller-owned slice (the C ABI, seify). Allocating a fresh `Vec`
    /// per read put a 512 KiB malloc/free on every 65536-sample call at
    /// 61.44 MS/s — allocator contention and cache eviction exactly where
    /// a consumer is trying to keep up. Taken with `mem::take` for the
    /// duration of a read and put back, so its capacity survives.
    read_scratch: Vec<Complex32>,
    /// The Rx2 half of the same staging pair, for the dual-channel read
    /// path. Separate from `read_scratch` only because the two channels
    /// must be handed to the caller as two contiguous slices; a stream
    /// is latched to one read mode, so the two are never live at once.
    read_scratch_rx2: Vec<Complex32>,
}

impl SpectranSource {
    /// Snapshot of the open native receiver's packet warnings and RF offset.
    pub fn instrument_health(&self) -> Option<crate::instrument::InstrumentHealth> {
        #[cfg(all(
            feature = "native-sdk",
            any(target_os = "windows", target_os = "linux"),
            target_pointer_width = "64"
        ))]
        if let Some(source) = &self.native_source
            && source.is_device_open()
        {
            return Some(source.instrument_health());
        }
        None
    }

    /// The latest GPS time in nanoseconds since the Unix epoch, if valid
    /// and available.
    ///
    /// Native SDK only; returns `None` on the HTTP and file backends.
    ///
    /// Nanoseconds to match [`Self::last_timestamp_ns`], one unit for one
    /// dimension, and to keep the conversion in one place: the device
    /// reports `gpstime` as `float64` seconds, and turning that into
    /// nanoseconds correctly is fiddly enough that the SoapySDR plugin
    /// used to carry its own copy of the arithmetic. **It is not more
    /// precise than the vendor's own reading** — see
    /// [`crate::utils::epoch_seconds_to_nanos`], which puts the floor at
    /// roughly 240 ns and explains why a cross-receiver correlation wants
    /// the per-packet stream timestamps instead.
    ///
    /// **GPS has to be switched on first, and this crate does not do it.**
    /// The device ships with `device/gpsmode` set to `Disabled`, in which
    /// state the telemetry this reads never reports a valid fix, so the
    /// method returns `None` forever and looks broken. Aaronia's `GPSTime`
    /// sample enables it by setting `device/gpsmode` to
    /// `"Location and Time"` and `device/sclksource` to `"GPS Provider"`
    /// before starting the device. Configure those in the RTSA-Suite, or
    /// through the config tree, and allow time for a fix.
    ///
    /// Hardware-unverified: no GPS-equipped device has been available to
    /// test against.
    pub fn gps_time_ns(&mut self) -> Option<i64> {
        match self.source_type {
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            SourceType::NativeSdk => {
                if let Some(sdk) = &mut self.native_source
                    && let Ok((_health, gps)) =
                        crate::utils::maybe_block_in_place(|| unsafe { sdk.get_health_and_gps() })
                {
                    return gps.time_s.and_then(crate::utils::epoch_seconds_to_nanos);
                }
                None
            }
            _ => None, // HTTP and File don't support GPS time yet
        }
    }

    /// The device's master stream clock, in nanoseconds since the Unix
    /// epoch — the clock it paces streams against, and the reference a
    /// per-packet timestamp is expressed in.
    ///
    /// Native SDK only; `None` on the HTTP and file backends, where the
    /// SDK call has no counterpart. `None` also when the device is not
    /// open, or when the value is not a representable epoch time.
    ///
    /// Use it to relate a stream to the device's own timebase without
    /// waiting for a packet — [`Self::last_timestamp_ns`] reports 0 until
    /// one arrives, which is indistinguishable from 1970. Across two
    /// receivers on a shared reference it is the clock the alignment is
    /// computed in; the vendor API has neither a set-time nor an
    /// arm-at-time call, so a capture is disciplined first and aligned
    /// afterwards. `docs/SYNC.md` sets out the whole recipe.
    ///
    /// The device reports `double` seconds, so this is quantised at
    /// roughly 240 ns however it is converted — see
    /// [`crate::utils::epoch_seconds_to_nanos`].
    ///
    /// Hardware-unverified.
    pub fn master_stream_time_ns(&mut self) -> Option<i64> {
        match self.source_type {
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            SourceType::NativeSdk => self
                .native_source
                .as_mut()
                .and_then(|sdk| sdk.master_stream_time_ns().ok()),
            _ => None,
        }
    }

    /// Create a new unified Aaronia source with automatic detection
    pub async fn new(config: SpectranConfig) -> Result<Self> {
        Self::new_with_options(config, crate::http_endpoints::AuthMethod::None, false).await
    }

    /// Create a new unified Aaronia source with explicit HTTP authentication
    /// and optional `listen_only` mode (suppresses `/control` and `/remoteconfig`
    /// writes on HTTP sources).
    ///
    /// `listen_only` is an HTTP-backend mode: the native SDK backend has
    /// to configure the device it opens. Forcing
    /// [`SourceType::NativeSdk`] with `listen_only` is a
    /// [`Error::Config`], and auto-detection with `listen_only` skips the
    /// native SDK and falls back to localhost HTTP.
    pub async fn new_with_options(
        config: SpectranConfig,
        http_auth: crate::http_endpoints::AuthMethod,
        listen_only: bool,
    ) -> Result<Self> {
        let mut source = Self {
            config: config.clone(),
            source_type: SourceType::Http, // Will be updated during detection
            sample_buffer: VecDeque::new(),
            sample_buffer_freq_hz: 0.0,
            sample_buffer_rate_hz: 0.0,
            sample_buffer_after_gap: false,
            sample_clock: SampleClock::default(),
            last_read_first_sample_ns: None,
            last_read_frequency_hz: 0.0,
            last_read_sample_rate_hz: 0.0,

            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            native_source: None,
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            dc_correction: Default::default(),

            http_auth,
            listen_only: Arc::new(AtomicBool::new(listen_only)),
            http_client: None,
            http_observed: None,
            http_rate_bits: None,
            http_tuning: None,
            http_queue_budget: None,
            file_source: None,
            http_receiver: None,
            http_task: None,
            pending_overrun: false,
            cumulative_drops: 0,
            last_timestamp_ns: 0,
            read_scratch: Vec::new(),
            read_scratch_rx2: Vec::new(),
        };

        // Determine the best source type
        let source_type = if let Some(forced_type) = &config.force_source_type {
            info!("Forcing source type: {:?}", forced_type);
            // Opening a device through the SDK writes its centre, span
            // and reference level; there is no passive way to attach.
            if listen_only && *forced_type == SourceType::NativeSdk {
                return Err(Error::Config(
                    "listen_only is an HTTP-backend mode; the native SDK backend must \
                     configure the device it opens"
                        .into(),
                ));
            }
            forced_type.clone()
        } else {
            source.detect_best_source_type().await?
        };

        source.source_type = source_type.clone();
        if config.native != crate::capabilities::NativeReceiverOptions::default()
            && source_type != SourceType::NativeSdk
        {
            return Err(Error::Config(
                "native receiver options require the native SDK backend".into(),
            ));
        }
        if config
            .native
            .mode
            .as_deref()
            .is_some_and(|mode| !matches!(mode, "raw" | "iqreceiver" | "iqtransceiver"))
        {
            return Err(Error::Config(
                "receive mode must be raw, iqreceiver, or iqtransceiver".into(),
            ));
        }
        if config
            .native
            .family
            .as_deref()
            .is_some_and(|family| family.is_empty() || family.contains('/'))
        {
            return Err(Error::Config(
                "native family must be a bare SDK family name".into(),
            ));
        }

        // Hardware-bound source types must respect the IQ Mode
        // constraint. File sources read pre-recorded samples and aren't
        // subject to it. Over HTTP we validate against the widest V6
        // receiver clock (491.52 MHz -> up to 327.68 MS/s) so wideband
        // V6 / V6 PLUS units are not rejected by ECO-only limits.
        match source_type {
            SourceType::Http => {
                if !listen_only {
                    validate_iq_mode(config.sample_rate_hz, MAX_HTTP_RECEIVER_CLOCK_HZ)?;
                }
            }
            SourceType::NativeSdk | SourceType::File => {}
        }

        // `receiver_channel` only means something to the native SDK
        // backend — HTTP and file sources get their channel routing from
        // the RTSA Suite mission graph / the recording itself. Warn
        // instead of erroring so a config shared across backends stays
        // usable, but make the ignored setting visible.
        if source.config.receiver_channel.is_some() && source_type != SourceType::NativeSdk {
            warn!(
                "receiver_channel is set but the selected backend is {:?}; \
                 the setting only applies to the native SDK backend and will be ignored",
                source_type
            );
        }

        // Initialize the selected source
        match source_type {
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            SourceType::NativeSdk => {
                source.init_native_sdk().await?;
            }
            #[cfg(not(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            )))]
            SourceType::NativeSdk => {
                return Err(Error::Config(
                    "Native SDK not available on this platform or feature not enabled".to_string(),
                ));
            }
            SourceType::Http => {
                source.init_http_source().await?;
            }
            SourceType::File => {
                source.init_file_source().await?;
            }
        }

        info!("SpectranSource initialized with {:?} backend", source_type);
        Ok(source)
    }

    /// Update the HTTP authentication method used when connecting or querying
    /// HTTP endpoints.
    pub fn set_http_auth(&mut self, auth: crate::http_endpoints::AuthMethod) {
        self.http_auth = auth;
    }

    /// Configure whether an HTTP source operates in read-only (`listen_only`)
    /// mode without issuing `/control` or `/remoteconfig` writes.
    ///
    /// Takes effect on a running stream too: the reader task checks it
    /// before re-applying tuning on a reconnect. HTTP backend only; the
    /// file and native SDK backends ignore it.
    pub fn set_listen_only(&mut self, enabled: bool) {
        self.listen_only
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    /// Return whether `listen_only` mode is enabled.
    pub fn is_listen_only(&self) -> bool {
        self.listen_only.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Detect the best available source type based on configuration
    async fn detect_best_source_type(&self) -> Result<SourceType> {
        info!("Detecting Aaronia source type based on configuration...");

        // Rule 1: If file path provided, use file source only (no fallback)
        if let Some(file_path) = &self.config.file_path {
            if Path::new(file_path).exists() {
                info!("File path provided - using file source: {}", file_path);
                return Ok(SourceType::File);
            } else {
                return Err(Error::Config(format!(
                    "File path provided but file not found: {}",
                    file_path
                )));
            }
        }

        // Rule 2: If HTTP endpoint provided, use HTTP source only (no fallback)
        if let Some(base_url) = &self.config.http_base_url {
            info!(
                "HTTP endpoint provided - using HTTP source: {}",
                crate::http_endpoints::redact_url(base_url)
            );
            return Ok(SourceType::Http);
        }

        // Rule 3: No specific source provided - auto-detect SDK or fallback to localhost HTTP
        info!("No specific source provided - checking SDK then localhost HTTP fallback");

        // Check for Native SDK first, unless the caller asked not to
        // write device settings: only the HTTP backend can attach
        // without configuring the device.
        #[cfg(all(
            feature = "native-sdk",
            any(target_os = "windows", target_os = "linux"),
            target_pointer_width = "64"
        ))]
        {
            if self.is_listen_only() {
                info!("listen_only requested - skipping the native SDK for localhost HTTP");
            } else if is_sdk_installed() {
                info!("Native SDK detected and available");
                return Ok(SourceType::NativeSdk);
            } else {
                info!("Native SDK not installed - falling back to localhost HTTP");
            }
        }

        #[cfg(not(all(
            feature = "native-sdk",
            any(target_os = "windows", target_os = "linux"),
            target_pointer_width = "64"
        )))]
        {
            info!("Native SDK not supported on this platform - falling back to localhost HTTP");
        }

        // Fallback to localhost HTTP
        info!("Using localhost HTTP fallback: {}", crate::DEFAULT_HTTP_URL);
        Ok(SourceType::Http)
    }

    /// Initialize native SDK source
    #[cfg(all(
        feature = "native-sdk",
        any(target_os = "windows", target_os = "linux"),
        target_pointer_width = "64"
    ))]
    async fn init_native_sdk(&mut self) -> Result<()> {
        info!("Initializing Native SDK source");

        let config = &mut self.config;
        let source = crate::utils::maybe_block_in_place(|| unsafe {
            let mut source = NativeSdkSource::new()?;
            source.initialize()?;

            let mut populated = Vec::new();
            let families: Vec<&str> = match config.native.family.as_deref() {
                Some(family) => vec![family],
                None => crate::native_sdk::NativeSdkClient::DEVICE_FAMILIES.to_vec(),
            };
            for family in &families {
                let devices = source.find_devices(family)?;
                if !devices.is_empty() {
                    populated.push((*family, devices));
                }
            }
            if populated.is_empty() {
                return Err(Error::DeviceNotFound {
                    serial: config.device_serial.clone(),
                    families: families.iter().map(|f| f.to_string()).collect(),
                });
            }
            let (device_family, devices) = match &config.device_serial {
                Some(serial) => populated
                    .into_iter()
                    .find(|(_, devices)| {
                        devices
                            .iter()
                            .any(|d| NativeSdkSource::get_device_serial(d) == *serial)
                    })
                    .ok_or_else(|| Error::DeviceNotFound {
                        serial: Some(serial.clone()),
                        families: families.iter().map(|f| f.to_string()).collect(),
                    })?,
                None => populated
                    .iter()
                    .position(|(_, devices)| devices.iter().any(|d| d.ready() && !d.active()))
                    .map(|idx| populated.swap_remove(idx))
                    .unwrap_or_else(|| populated.swap_remove(0)),
            };

            let open_mode = format!(
                "{device_family}/{}",
                config
                    .native
                    .mode
                    .as_deref()
                    .unwrap_or_else(|| crate::native_sdk::raw_mode_for_family(device_family))
            );

            // Select device (use specified serial or first ready & idle device)
            let device_info = if let Some(ref serial) = config.device_serial {
                devices
                    .iter()
                    .find(|d| NativeSdkSource::get_device_serial(d) == *serial)
                    .ok_or_else(|| Error::DeviceNotFound {
                        serial: Some(serial.clone()),
                        families: families.iter().map(|f| f.to_string()).collect(),
                    })?
            } else {
                devices
                    .iter()
                    .find(|d| d.ready() && !d.active())
                    .unwrap_or(&devices[0])
            };

            let selected_serial = NativeSdkSource::get_device_serial(device_info);
            source.open_ready_device(&open_mode, device_info)?;
            if let Err(e) = source.configure_iq_receiver_with_options(
                config.center_frequency_hz,
                config.sample_rate_hz,
                config.reference_level_dbm,
                config.receiver_channel,
                &config.native,
            ) {
                let _ = source.stop_streaming();
                return Err(e);
            }

            source.set_dc_correction(self.dc_correction)?;
            config.device_serial = Some(selected_serial);
            config.native.family = Some(device_family.to_owned());
            config.native.mode = Some(open_mode.split_once('/').unwrap().1.to_owned());
            Ok::<_, Error>(source)
        })?;
        self.native_source = Some(source);

        Ok(())
    }

    /// Initialize HTTP source
    async fn init_http_source(&mut self) -> Result<()> {
        info!("Initializing HTTP source");

        // Use provided URL or default to localhost:42664
        let base_url = self.config.http_base_url.clone().unwrap_or_else(|| {
            info!(
                "No HTTP URL provided, using localhost default: {}",
                crate::DEFAULT_HTTP_URL
            );
            crate::DEFAULT_HTTP_URL.to_string()
        });

        let client = HttpEndpointsClient::new(base_url.clone(), self.http_auth.clone())?;

        // Test connection immediately. Retried: a `*.local` hostname
        // that mDNS hasn't resolved yet refuses the first connection
        // from a cold process, which otherwise looks exactly like "the
        // server isn't running".
        retry_connect("Connection test", || client.test_connection())
            .await
            .map_err(|e| {
                let mut msg = format!(
                    "Failed to connect to Aaronia RTSA Suite Pro at {}. \
                     Is it running and accessible? Error: {e}",
                    crate::http_endpoints::redact_url(&base_url)
                );
                if let Some(hint) = crate::http_port_mismatch_hint(&base_url) {
                    msg.push_str(" (");
                    msg.push_str(hint);
                    msg.push(')');
                }
                Error::Protocol(msg)
            })?;

        let initial_tuning = CaptureTuning {
            center_frequency_hz: self.config.center_frequency_hz,
            sample_rate_hz: self.config.sample_rate_hz,
            reference_level_dbm: self.config.reference_level_dbm,
        };
        // What a reconnect restores: only what was actually applied. A
        // listen-only start applies nothing, so it arms nothing — otherwise
        // switching listen-only off later would let the first reconnect push
        // this configuration (possibly just the defaults) onto a device the
        // caller only ever asked to read.
        let applied_tuning = if !self.is_listen_only() {
            // Tune the hardware to the requested frequency *before* opening the
            // stream. Without this the `/stream` endpoint returns whatever the
            // RTSA Suite is already configured to, completely ignoring the
            // caller's `center_frequency_hz` / `sample_rate_hz`.
            info!(
                "Tuning HTTP source to center={:.3} MHz, rate={:.3} MS/s, ref_level={} dBm",
                self.config.center_frequency_hz / 1e6,
                self.config.sample_rate_hz / 1e6,
                self.config.reference_level_dbm,
            );
            retry_connect("Initial tuning", || {
                client.configure_capture(initial_tuning.control())
            })
            .await?;
            Some(initial_tuning)
        } else {
            info!("HTTP source in listen_only mode; skipping initial /control write");
            None
        };

        // Packets from the reader task to the reads. Each also carries
        // whether a break in the stream precedes it, so `read_samples` can
        // put it on a read boundary and surface it as `take_overrun`.
        let (sender, receiver) = tokio::sync::mpsc::channel(100); // Buffer up to 100 packets

        // Honour the caller's requested wire format; default to Float32
        // (binary, lossless) rather than JSON, which is the slowest format
        // and only appropriate for debugging.
        let stream_format = self
            .config
            .stream_format
            .unwrap_or(crate::http_streaming::StreamFormat::Float32);
        let mut params_builder = HttpEndpointsClient::stream_params().format(stream_format);
        if let Some(scale) = self.config.stream_scale {
            params_builder = params_builder.scale(scale);
        }

        // Tuning shared with the retune setters so a reconnect restores
        // what the caller most recently applied.
        let tuning: SharedTuning = Arc::new(tokio::sync::Mutex::new(applied_tuning));
        let observed = Arc::new(Mutex::new(ObservedStream::default()));
        let rate_bits = Arc::new(std::sync::atomic::AtomicU64::new(0));

        // The engine opens, reads, decodes and reconnects; this backend only
        // labels what it delivers. One `HttpEndpointsClient` for the stream
        // and the control writes alike: it clones cheaply (its inner
        // `reqwest::Client` is `Arc`-backed), so both share one connection
        // pool instead of standing up a duplicate.
        let engine = HttpStreamEngine::new(EngineOptions {
            stream_client: client.clone(),
            control_client: client.clone(),
            params: params_builder.build(),
            // Read before every re-tune, so `set_listen_only` reaches a
            // stream that is already running.
            listen_only: self.listen_only.clone(),
            reconnect: if self.config.auto_reconnect {
                RECONNECT
            } else {
                ReconnectPolicy {
                    attempts: Some(0),
                    ..RECONNECT
                }
            },
            retune_on_reconnect: Some(tuning.clone()),
            streaming_control: false,
        })?;
        let queue_budget = Arc::new(tokio::sync::Semaphore::new(HTTP_QUEUE_SAMPLES));
        let reader_task = tokio::spawn(forward_http_stream(
            engine,
            sender,
            observed.clone(),
            rate_bits.clone(),
            queue_budget.clone(),
        ));

        self.http_client = Some(client);
        self.http_observed = Some(observed);
        self.http_rate_bits = Some(rate_bits);
        self.http_tuning = Some(tuning);
        self.http_queue_budget = Some(queue_budget);
        self.http_receiver = Some(receiver); // Store the receiver
        self.http_task = Some(reader_task); // Held so stop/drop can abort it

        info!(
            "HTTP client initialized for: {}",
            crate::http_endpoints::redact_url(&base_url)
        );

        Ok(())
    }

    /// Initialize file source
    async fn init_file_source(&mut self) -> Result<()> {
        info!("Initializing file source");

        let file_path = self
            .config
            .file_path
            .as_ref()
            .ok_or_else(|| Error::Config("File path required for file source".to_string()))?;

        let source = RtsaSource::open(file_path)?;
        // RTSA files are authoritative for their own tuning: the
        // orchestrator passes placeholder center/span values for file
        // backends (it can't know them ahead of time), so pull the real
        // sample rate *and* center frequency out of the parsed chunk
        // metadata. Without the center-frequency propagation,
        // `source_info()` (and every emitted packet) reports 0 Hz,
        // so any absolute frequency a downstream consumer derives — e.g.
        // a DJI OcuSync detection — is meaningless.
        let meta = source.metadata();
        self.config.sample_rate_hz = meta.sample_rate_hz;
        // The RTSA sub-stream span is the usable RX bandwidth, distinct
        // from (and smaller than) the sample rate above. Surface it so
        // consumers don't mistake the sample rate for the captured RF
        // window.
        if meta.bandwidth_hz > 0.0 {
            self.config.bandwidth_hz = meta.bandwidth_hz;
        }
        if let Some(center) = meta.center_frequency_hz
            && center > 0.0
        {
            self.config.center_frequency_hz = center;
        }
        self.file_source = Some(source);

        Ok(())
    }

    /// Start streaming from the source
    pub async fn start_streaming(&mut self) -> Result<()> {
        info!("▶ Starting streaming with {:?} backend", self.source_type);

        match self.source_type {
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            SourceType::NativeSdk => {
                if !self
                    .native_source
                    .as_ref()
                    .is_some_and(|source| source.is_device_open())
                {
                    // Keep the old client alive until its replacement is ready,
                    // avoiding process-wide SDK shutdown between stop and reopen.
                    self.init_native_sdk().await?;
                }
                if let Some(ref mut source) = self.native_source {
                    crate::utils::maybe_block_in_place(|| unsafe { source.start_streaming() })?;
                }
            }
            #[cfg(not(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            )))]
            SourceType::NativeSdk => {
                return Err(Error::Config("Native SDK not available".to_string()));
            }
            SourceType::Http => {
                // The reader task is spawned at construction, so the first
                // start is a no-op. After `stop_streaming` the task is gone
                // and the receiver is `None`: re-run the HTTP init so a
                // stop/start cycle (SoapySDR deactivate/activate, seify
                // deactivate_at/activate_at) reconnects instead of failing.
                let reader_alive = self.http_receiver.is_some()
                    && self.http_task.as_ref().is_some_and(|t| !t.is_finished());
                if reader_alive {
                    info!("HTTP streaming confirmed active");
                } else {
                    info!("HTTP reader is not running; reconnecting");
                    if let Some(task) = self.http_task.take() {
                        task.abort();
                    }
                    self.sample_buffer.clear();
                    self.sample_clock.clear();
                    self.last_read_first_sample_ns = None;
                    self.pending_overrun = false;
                    self.init_http_source().await?;
                }
            }
            SourceType::File => {
                // File sources are always "streaming" (reading from file)
                info!("File source ready for reading");
            }
        }

        Ok(())
    }

    /// Read IQ samples from the source
    /// Read up to `max_samples` (Rx1, Rx2) sample *pairs* from a
    /// dual-channel native-SDK stream — the unified-level counterpart
    /// of `NativeSdkSource::read_samples_dual`. Requires the source to
    /// have been built with
    /// [`receiver_channel(RxChannel::Rx1And2)`](SpectranConfig::receiver_channel)
    /// on the native SDK backend; every other backend returns a
    /// configuration error, since HTTP and file sources carry one
    /// channel per stream.
    pub async fn read_samples_dual(
        &mut self,
        rx1: &mut Vec<Complex32>,
        rx2: &mut Vec<Complex32>,
        max_samples: usize,
    ) -> Result<usize> {
        // A read's time is its own; the native source dates its own reads.
        self.last_read_first_sample_ns = None;
        match self.source_type {
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            SourceType::NativeSdk => {
                if let Some(ref mut source) = self.native_source {
                    crate::utils::maybe_block_in_place(|| unsafe {
                        source.read_samples_dual(rx1, rx2, max_samples)
                    })
                } else {
                    Err(Error::Config(
                        "Native SDK source not initialized".to_string(),
                    ))
                }
            }
            _ => {
                let _ = (rx1, rx2, max_samples);
                Err(Error::Config(format!(
                    "read_samples_dual requires the native SDK backend with \
                     receiver_channel = Rx1And2; current backend is {:?}",
                    self.source_type
                )))
            }
        }
    }

    /// [`Self::read_samples_dual`] bounded by `timeout`, the dual
    /// counterpart of [`Self::read_samples_deadline`] and for the same
    /// caller: the SoapySDR plugin's `readStream`, which must honour the
    /// application's `timeoutUs`.
    ///
    /// Both vectors grow by exactly the returned count, so they stay
    /// index-aligned in time even on a partial read. Like the mono read,
    /// it never spans a frequency or sample-rate change: the pairs after
    /// one are held for the next call. Hitting the
    /// deadline with some pairs collected returns them; only a deadline
    /// with **zero** pairs yields `Error::Io(TimedOut)`. A `timeout` of
    /// zero drains what is already buffered without waiting.
    ///
    /// Polls on the calling thread, exactly as
    /// [`Self::read_samples_deadline`] does — see its note.
    pub async fn read_samples_dual_deadline(
        &mut self,
        rx1: &mut Vec<Complex32>,
        rx2: &mut Vec<Complex32>,
        max_samples: usize,
        timeout: Duration,
    ) -> Result<usize> {
        self.last_read_first_sample_ns = None;
        match self.source_type {
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            SourceType::NativeSdk => {
                let deadline = deadline_after(timeout).into_std();
                let source = self.native_source.as_mut().ok_or_else(|| {
                    Error::Config("Native SDK source not initialized".to_string())
                })?;
                crate::utils::maybe_block_in_place(|| unsafe {
                    source.read_samples_dual_until(rx1, rx2, max_samples, deadline)
                })
            }
            _ => {
                let _ = (rx1, rx2, max_samples, timeout);
                Err(Error::Config(format!(
                    "read_samples_dual_deadline requires the native SDK backend with \
                     receiver_channel = Rx1And2; current backend is {:?}",
                    self.source_type
                )))
            }
        }
    }

    /// Deadline-bounded read for latency-sensitive callers (the
    /// SoapySDR plugin's `readStream`, which must honour the
    /// application's `timeoutUs` — `read_samples`'s fixed 30-second
    /// full-fill loop violates that contract outright).
    ///
    /// Semantics differ from [`Self::read_samples`] in two deliberate
    /// ways: the wait is bounded by `timeout` instead of a fixed 30 s
    /// per receive, and hitting the deadline with *some* samples
    /// collected returns them as a partial read instead of discarding
    /// them into an error. Only a deadline with **zero** samples yields
    /// `Error::Io(TimedOut)`. `timeout` of zero performs a non-blocking
    /// drain of already-buffered samples.
    ///
    /// File reads delegate to the existing read (disk reads don't wait).
    /// The native-SDK path polls the device with what is left of
    /// `timeout` on each round, so a zero timeout drains without waiting.
    ///
    /// That poll sleeps on the calling thread rather than yielding, so
    /// awaiting this on a tokio worker occupies it for the duration.
    /// The C ABI wraps it in `block_in_place`; a Rust caller inside a
    /// runtime should do the same, or call it from a plain thread.
    /// Append up to `max_samples` samples, giving up at `timeout`.
    ///
    /// A read never spans a frequency or sample-rate change. Samples
    /// captured before the change are returned and the rest are held for
    /// the next call. [`Self::capture_frequency_hz`] and
    /// [`Self::capture_sample_rate_hz`] describe the returned samples.
    /// Expect a short read at either boundary, as on a timeout.
    pub async fn read_samples_deadline(
        &mut self,
        buffer: &mut Vec<Complex32>,
        max_samples: usize,
        timeout: Duration,
    ) -> Result<usize> {
        // Set again only by a read that hands the caller samples.
        self.last_read_first_sample_ns = None;
        let deadline = deadline_after(timeout);
        match self.source_type {
            SourceType::Http => {
                let start_len = buffer.len();
                let receiver = self
                    .http_receiver
                    .as_mut()
                    .ok_or_else(|| Error::Config("HTTP receiver not initialized".to_string()))?;

                let from_buffer = self.sample_buffer.len().min(max_samples);
                // The time of the first sample this read returns.
                let mut first_sample_ns = None;
                if from_buffer > 0 {
                    first_sample_ns = self.sample_clock.next_sample_ns();
                    self.sample_clock.advance(from_buffer);
                    buffer.extend(self.sample_buffer.drain(0..from_buffer));
                    // These samples were stashed because they follow a
                    // gap; this is the read that begins with them, so
                    // this is the read that must be told.
                    if self.sample_buffer_after_gap {
                        self.pending_overrun = true;
                        self.sample_buffer_after_gap = false;
                    }
                }

                // Capture frequency of this read. Seeded from the
                // leftover tail when there is one; otherwise the first
                // packet to arrive sets it. A read never spans two
                // frequencies — see the boundary check below.
                let mut batch_freq_hz = if from_buffer > 0 {
                    self.sample_buffer_freq_hz
                } else {
                    0.0
                };
                let mut batch_rate_hz = if from_buffer > 0 {
                    self.sample_buffer_rate_hz
                } else {
                    0.0
                };
                let mut collected = from_buffer;
                while collected < max_samples {
                    let recv = tokio::time::timeout_at(deadline, receiver.recv()).await;
                    match recv {
                        Ok(Some((
                            mut new_samples,
                            dropped,
                            cum_drops,
                            ts_ns,
                            pkt_freq_hz,
                            pkt_rate_hz,
                        ))) => {
                            // Off the queue: the reader task may queue as
                            // many samples again.
                            if let Some(budget) = &self.http_queue_budget {
                                budget.add_permits(queue_cost(new_samples.len()) as usize);
                            }
                            // The buffer is empty here, so this packet is
                            // the clock's next, whether its samples are
                            // returned now or stashed below.
                            self.sample_clock
                                .push(ts_ns, pkt_rate_hz, new_samples.len());
                            if dropped {
                                if collected > 0 {
                                    // Put the gap on a boundary rather
                                    // than inside this block: stash the
                                    // post-gap chunk and let the next
                                    // read start with it, carrying the
                                    // flag. Same shape as the retune
                                    // boundary below, for the same
                                    // reason — a consumer can only reset
                                    // its state between reads.
                                    self.sample_buffer.extend(new_samples);
                                    self.sample_buffer_freq_hz = pkt_freq_hz;
                                    self.sample_buffer_rate_hz = pkt_rate_hz;
                                    self.sample_buffer_after_gap = true;
                                    self.cumulative_drops = cum_drops;
                                    self.last_timestamp_ns = ts_ns;
                                    break;
                                }
                                // Nothing collected yet, so this chunk
                                // opens the block and the gap really is
                                // immediately before it.
                                self.pending_overrun = true;
                            }
                            self.cumulative_drops = cum_drops;
                            self.last_timestamp_ns = ts_ns;
                            // A frequency or rate change landed mid-read. Stash
                            // the packet with its own metadata and return
                            // what we have: mixing the two would produce
                            // a buffer that is partly stale and wholly
                            // mislabelled, which is the failure this
                            // frequency tag exists to prevent.
                            if collected > 0
                                && ((pkt_freq_hz > 0.0
                                    && batch_freq_hz > 0.0
                                    && (pkt_freq_hz - batch_freq_hz).abs() > 1.0)
                                    // The crate's band test, not `!=`: a
                                    // rate derived from `samples / duration`
                                    // differs in its low bits on every
                                    // packet, and exact comparison split
                                    // every read into one-packet reads.
                                    || (pkt_rate_hz > 0.0
                                        && batch_rate_hz > 0.0
                                        && crate::http_streaming::rate_moved(
                                            batch_rate_hz,
                                            pkt_rate_hz,
                                        )))
                            {
                                self.sample_buffer.extend(new_samples);
                                self.sample_buffer_freq_hz = pkt_freq_hz;
                                self.sample_buffer_rate_hz = pkt_rate_hz;
                                break;
                            }
                            if batch_freq_hz == 0.0 {
                                batch_freq_hz = pkt_freq_hz;
                            }
                            if batch_rate_hz == 0.0 {
                                batch_rate_hz = pkt_rate_hz;
                            }
                            let needed = max_samples - collected;
                            if collected == 0 {
                                first_sample_ns = self.sample_clock.next_sample_ns();
                            }
                            self.sample_clock.advance(new_samples.len().min(needed));
                            if new_samples.len() <= needed {
                                collected += new_samples.len();
                                buffer.append(&mut new_samples);
                            } else {
                                collected += needed;
                                buffer.extend(new_samples.drain(0..needed));
                                self.sample_buffer.extend(new_samples);
                                self.sample_buffer_freq_hz = batch_freq_hz;
                                self.sample_buffer_rate_hz = batch_rate_hz;
                            }
                        }
                        Ok(None) => {
                            // Dead stream: error when nothing was
                            // collected (see read_samples's identical
                            // handling), else return the tail.
                            if collected == 0 {
                                return Err(Error::StreamClosed(
                                    "HTTP sample stream closed (reader task ended)".to_string(),
                                ));
                            }
                            break;
                        }
                        Err(_) => break, // deadline: partial read
                    }
                }
                if collected == 0 && max_samples > 0 {
                    return Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "no samples arrived within the read deadline",
                    )));
                }
                // Both describe the samples just returned, so a read whose
                // packets carried no valid centre reports 0.0 rather than
                // the previous hop's frequency.
                if collected > 0 {
                    self.last_read_frequency_hz =
                        if batch_freq_hz.is_finite() && batch_freq_hz > 0.0 {
                            batch_freq_hz
                        } else {
                            0.0
                        };
                    self.last_read_sample_rate_hz = batch_rate_hz;
                    self.last_read_first_sample_ns = first_sample_ns;
                }
                Ok(buffer.len() - start_len)
            }
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            SourceType::NativeSdk => {
                let source = self.native_source.as_mut().ok_or_else(|| {
                    Error::Config("Native SDK source not initialized".to_string())
                })?;
                // The SDK poll is bounded by what is left of the deadline,
                // so a zero timeout drains without waiting as the C header
                // promises, and stops at a packet-geometry change so the
                // observed frequency describes every sample returned.
                let deadline = deadline.into_std();
                crate::utils::maybe_block_in_place(|| unsafe {
                    source.read_samples_until(buffer, max_samples, deadline)
                })
            }
            _ => Box::pin(self.read_samples(buffer, max_samples)).await,
        }
    }

    /// Append up to `max_samples` samples, waiting up to the config's
    /// read timeout.
    ///
    /// A read never spans a retune — see [`Self::read_samples_deadline`]
    /// for what that means for callers.
    pub async fn read_samples(
        &mut self,
        buffer: &mut Vec<Complex32>,
        max_samples: usize,
    ) -> Result<usize> {
        self.last_read_first_sample_ns = None;
        match self.source_type {
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            SourceType::NativeSdk => {
                self.read_samples_deadline(buffer, max_samples, self.config.read_timeout)
                    .await
            }
            #[cfg(not(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            )))]
            SourceType::NativeSdk => Err(Error::Config("Native SDK not available".to_string())),
            SourceType::Http => {
                self.read_samples_deadline(buffer, max_samples, self.config.read_timeout)
                    .await
            }
            SourceType::File => {
                if let Some(ref mut source) = self.file_source {
                    while let Some(data) = source.read_samples(max_samples, None)? {
                        match data {
                            crate::file_source::SampleData::Iq(samples) => {
                                let n = samples.len();
                                buffer.extend(samples);
                                return Ok(n);
                            }
                            _ => {
                                debug!("Skipping non-IQ chunk in RTSA file");
                            }
                        }
                    }
                    Ok(0)
                } else {
                    Err(Error::Config("File source not initialized".to_string()))
                }
            }
        }
    }

    /// Read and clear whether a drop was detected since the last call.
    /// Both the HTTP backend (via the reader task's `DropDetector`) and
    /// the native-SDK backend (via `AARTSAAPI_PACKET_STREAM_DROP` flags)
    /// populate this; file sources always return `false`.
    /// Callers (e.g. `SdrSource` implementations) call this once per
    /// `read_samples` to tag the resulting `IqPacket::overrun`.
    pub fn take_overrun(&mut self) -> bool {
        let overrun = self.pending_overrun;
        self.pending_overrun = false;
        overrun | self.native_take_overrun()
    }

    /// Centre frequency the samples from the most recent `read_samples`
    /// were actually captured at, as the stream itself reported it.
    ///
    /// This is not the frequency that was requested. After a retune the
    /// device keeps delivering old-centre samples for a short window
    /// (measured at ~24 ms typical, 39 ms worst case on a V6 ECO over
    /// RTSA HTTP), and tagging those with the commanded frequency makes
    /// a signal appear at a centre it was never received on. A read
    /// never spans a retune, so one value describes the whole buffer.
    ///
    /// `0.0` before any IQ packet has been read, when its geometry is invalid,
    /// and on file backends. Callers may use the configured frequency only
    /// when they can establish that it describes these samples.
    pub fn capture_frequency_hz(&self) -> f64 {
        #[cfg(all(
            feature = "native-sdk",
            any(target_os = "windows", target_os = "linux"),
            target_pointer_width = "64"
        ))]
        if let Some(source) = &self.native_source {
            return source.observed_center_frequency_hz().unwrap_or(0.0);
        }
        self.last_read_frequency_hz
    }

    /// Valid RF bandwidth of the most recently returned SDK IQ. Zero means
    /// unavailable; it is never inferred from the sample rate. HTTP and files
    /// use the bandwidth declared in their metadata or configuration.
    pub fn capture_bandwidth_hz(&self) -> f64 {
        #[cfg(all(
            feature = "native-sdk",
            any(target_os = "windows", target_os = "linux"),
            target_pointer_width = "64"
        ))]
        if let Some(source) = &self.native_source {
            return source.observed_bandwidth_hz().unwrap_or(0.0);
        }
        self.config.bandwidth_hz
    }

    /// Sample rate of the most recently returned samples. HTTP reads keep
    /// this metadata with queued samples and stop at a rate change, even
    /// when the background reader has already observed a newer rate.
    /// Other backends, or HTTP packets without a rate, use `sample_rate_hz`.
    pub fn capture_sample_rate_hz(&self) -> f64 {
        if self.last_read_sample_rate_hz.is_finite() && self.last_read_sample_rate_hz > 0.0 {
            self.last_read_sample_rate_hz
        } else {
            self.sample_rate_hz()
        }
    }

    /// Number of timestamp gaps the drop detector has seen since the
    /// source was created: one per gap event, however many samples it
    /// spanned.
    pub fn cumulative_drops(&self) -> u64 {
        self.cumulative_drops + self.native_cumulative_drops()
    }

    /// The device's time, in nanoseconds since the Unix epoch as the stream
    /// states it, of the first sample that the most recent read returned. A
    /// dual-channel read's two channels share it.
    ///
    /// `None` when the most recent read returned no samples (it returned
    /// `Ok(0)`, failed or timed out), before any read, after
    /// [`Self::stop_streaming`] or an HTTP reconnect and, on the native SDK,
    /// after a retune or span change, until the next read that returns
    /// samples. Also `None` on the file backend, and where the device stated
    /// no valid time for the packet holding that sample. A sample inside a
    /// packet is dated from the packet's start and sample rate, so it also has
    /// no time where the packet stated no usable rate; a packet's first sample
    /// needs none.
    ///
    /// It is the device's clock, not UTC. Whether that clock is disciplined
    /// (GPS) is a separate question, answered by the device's `clock_source`
    /// and `gps_mode` settings. The HTTP server prints `startTime` to the
    /// microsecond; where a header also states the time of day
    /// (`startTimeDay`, nanosecond digits on live hardware) that finer value
    /// is used ([`crate::http_streaming::PacketMetadata::start_time_ns`]).
    /// The SDK's `double` seconds are quantized near 240 ns at present-day
    /// values. Nanosecond units are not nanosecond accuracy.
    ///
    /// Unlike [`Self::last_timestamp_ns`], which describes the last packet
    /// received, this follows samples held over from one read to the next.
    ///
    /// The native SDK path is Hardware-unverified.
    pub fn last_read_first_sample_ns(&self) -> Option<i64> {
        #[cfg(all(
            feature = "native-sdk",
            any(target_os = "windows", target_os = "linux"),
            target_pointer_width = "64"
        ))]
        if let Some(source) = &self.native_source {
            return source.last_read_first_sample_ns();
        }
        self.last_read_first_sample_ns
    }

    /// Return the hardware timestamp of the last received block (in nanoseconds).
    pub fn last_timestamp_ns(&self) -> i64 {
        if self.last_timestamp_ns != 0 {
            self.last_timestamp_ns
        } else {
            self.native_last_timestamp_ns()
        }
    }

    // The native source's counters, or zero when this is not a native
    // source. One concrete accessor per statistic rather than a generic
    // closure-taking helper: a closure's parameter is typed against
    // whichever cfg variant is compiled, so `|s| s.cumulative_drops()`
    // fails to type-check on platforms where the fallback takes `&()`.
    #[cfg(all(
        feature = "native-sdk",
        any(target_os = "windows", target_os = "linux"),
        target_pointer_width = "64"
    ))]
    fn native_cumulative_drops(&self) -> u64 {
        self.native_source
            .as_ref()
            .map_or(0, |s| s.cumulative_drops())
    }

    #[cfg(not(all(
        feature = "native-sdk",
        any(target_os = "windows", target_os = "linux"),
        target_pointer_width = "64"
    )))]
    fn native_cumulative_drops(&self) -> u64 {
        0
    }

    #[cfg(all(
        feature = "native-sdk",
        any(target_os = "windows", target_os = "linux"),
        target_pointer_width = "64"
    ))]
    fn native_last_timestamp_ns(&self) -> i64 {
        self.native_source
            .as_ref()
            .map_or(0, |s| s.last_timestamp_ns())
    }

    #[cfg(not(all(
        feature = "native-sdk",
        any(target_os = "windows", target_os = "linux"),
        target_pointer_width = "64"
    )))]
    fn native_last_timestamp_ns(&self) -> i64 {
        0
    }

    #[cfg(all(
        feature = "native-sdk",
        any(target_os = "windows", target_os = "linux"),
        target_pointer_width = "64"
    ))]
    fn native_take_overrun(&mut self) -> bool {
        self.native_source
            .as_mut()
            .is_some_and(|s| s.take_overrun())
    }

    #[cfg(not(all(
        feature = "native-sdk",
        any(target_os = "windows", target_os = "linux"),
        target_pointer_width = "64"
    )))]
    fn native_take_overrun(&mut self) -> bool {
        false
    }

    /// Borrow the reusable staging buffer for one read.
    ///
    /// Returns it cleared; the caller must hand it back with
    /// [`Self::return_scratch`] so the capacity is kept for the next
    /// call. Two-step rather than a `&mut` field because a read borrows
    /// `self` mutably too.
    pub fn take_scratch(&mut self) -> Vec<Complex32> {
        let mut scratch = std::mem::take(&mut self.read_scratch);
        scratch.clear();
        scratch
    }

    /// Hand a buffer from [`Self::take_scratch`] back.
    pub fn return_scratch(&mut self, scratch: Vec<Complex32>) {
        self.read_scratch = scratch;
    }

    /// The dual-channel counterpart of [`Self::take_scratch`]: both
    /// staging buffers, cleared, for one `(Rx1, Rx2)` read.
    ///
    /// Hand them back with [`Self::return_dual_scratch`] in the same
    /// order. The Rx1 buffer is the same one [`Self::take_scratch`]
    /// lends out — a stream is latched to one read path, so no caller
    /// holds both at once.
    pub fn take_dual_scratch(&mut self) -> (Vec<Complex32>, Vec<Complex32>) {
        let mut rx2 = std::mem::take(&mut self.read_scratch_rx2);
        rx2.clear();
        (self.take_scratch(), rx2)
    }

    /// Hand back the pair from [`Self::take_dual_scratch`].
    pub fn return_dual_scratch(&mut self, rx1: Vec<Complex32>, rx2: Vec<Complex32>) {
        self.read_scratch = rx1;
        self.read_scratch_rx2 = rx2;
    }

    /// Stop streaming
    pub async fn stop_streaming(&mut self) -> Result<()> {
        info!("⏹ Stopping streaming");

        match self.source_type {
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            SourceType::NativeSdk => {
                if let Some(ref mut source) = self.native_source {
                    crate::utils::maybe_block_in_place(|| unsafe { source.stop_streaming() })?;
                }
            }
            #[cfg(not(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            )))]
            SourceType::NativeSdk => {
                return Err(Error::Config("Native SDK not available".to_string()));
            }
            SourceType::Http => {
                // Abort the background reader so the open `/stream` connection
                // closes immediately — dropping the receiver alone only stops
                // the task the next time a packet arrives, so an idle stream
                // would keep the device streaming. Then drop the receiver.
                if let Some(task) = self.http_task.take() {
                    task.abort();
                }
                self.http_receiver = None;
                self.last_read_first_sample_ns = None;
                // The next `start_streaming` publishes fresh state; a
                // stale handle here would let retunes made while stopped
                // reach a task that no longer exists.
                self.http_tuning = None;
                self.http_queue_budget = None;
                self.http_observed = None;
                self.http_rate_bits = None;
                info!("HTTP streaming stopped: reader task aborted, receiver dropped.");
            }
            SourceType::File => {
                // No explicit stop needed for file sources
                info!("File source streaming stopped");
            }
        }

        Ok(())
    }

    /// Write `tuning` to the device as a full `/control` capture tuple —
    /// the server ignores a capture `PUT` that lacks `frequencySpan` — and,
    /// once the server has accepted it, record it as what the HTTP reader
    /// task restores if it has to reconnect.
    ///
    /// The shared tuning is held across the write. The reader task holds it
    /// across its own re-tune, so the two cannot interleave: a reconnect
    /// racing this call waits and then restores the value written here,
    /// rather than landing a copy it took beforehand on top of it. And the
    /// record changes only on success, so a write that failed leaves the
    /// next reconnect on what the device was last told. Published before
    /// the write and not taken back, a refused value would be what a
    /// reconnect applies: a frequency the caller was told was not set.
    async fn apply_http_tuning(
        client: &HttpEndpointsClient,
        shared: &Option<SharedTuning>,
        tuning: CaptureTuning,
    ) -> Result<()> {
        let mut applied = match shared {
            Some(shared) => Some(shared.lock().await),
            // Stopped: no reader task, nothing to keep in step.
            None => None,
        };
        client.configure_capture(tuning.control()).await?;
        if let Some(applied) = applied.as_mut() {
            **applied = Some(tuning);
        }
        Ok(())
    }

    /// Retune the source to a new centre frequency without rebuilding it.
    ///
    /// - **HTTP**: wraps `HttpEndpointsClient::configure_capture`, a `PUT`
    ///   to the license-free `/control` endpoint, always sending the
    ///   complete capture tuple (centre, rate, reference level) with the
    ///   unchanged values taken from the cached config. The full tuple is
    ///   load-bearing: RTSA servers return `{"success":true}` for a
    ///   capture `PUT` that carries only one of the two frequency fields
    ///   but silently ignore it — the retune applies only when
    ///   `frequencyCenter` and `frequencySpan` are both present (verified
    ///   live against RTSA-Suite PRO driving a SPECTRAN V6 ECO; the
    ///   reference level, by contrast, does apply on its own). The
    ///   RTSA-Suite "Remote Config" license gates
    ///   the `/remoteconfig` write path, not this one; callers that need
    ///   a `/remoteconfig` write-license check should call
    ///   [`Self::probe_remote_config_license`] separately.
    /// - **Native SDK**: re-issues `configure_iq_receiver` with the new
    ///   centre frequency, the existing sample rate, and the existing reference
    ///   level. The SDK config system applies the change to the open device
    ///   handle without a stream restart.
    /// - **File**: logs a warning and returns `Ok(())`. RTSA capture files
    ///   carry their own frequency in metadata; mid-stream retune is
    ///   meaningless. Hopping orchestrators shouldn't drive a file backend,
    ///   but the no-op keeps the abstraction tidy.
    pub async fn set_center_frequency_hz(&mut self, hz: f64) -> Result<()> {
        if self.source_type == SourceType::File {
            return Ok(());
        }
        if !hz.is_finite() || hz <= 0.0 {
            return Err(Error::Config("setting must be positive and finite".into()));
        }
        #[cfg(all(
            feature = "native-sdk",
            any(target_os = "windows", target_os = "linux"),
            target_pointer_width = "64"
        ))]
        if self.source_type == SourceType::NativeSdk
            && self
                .native_source
                .as_ref()
                .is_some_and(|source| !source.is_device_open())
        {
            self.config.center_frequency_hz = hz;
            return Ok(());
        }
        match self.source_type {
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            SourceType::NativeSdk => {
                // A live downward crossing on the ECO can leave the HF
                // signal path muted despite packets reporting the new center.
                if self.config.center_frequency_hz > 8e6
                    && hz <= 8e6
                    && self.native_source.as_ref().is_some_and(|s| {
                        s.is_streaming()
                            && s.open_mode()
                                == Some(crate::native_sdk::DeviceOpenMode::EcoIqReceiver)
                    })
                {
                    if self
                        .device_capabilities()
                        .await
                        .center_frequency_hz
                        .is_some_and(|r| !r.contains(hz))
                    {
                        return Err(Error::Config(format!("center {hz} outside device bounds")));
                    }
                    let previous = self.config.center_frequency_hz;
                    self.stop_streaming().await?;
                    self.config.center_frequency_hz = hz;
                    if let Err(error) = self.start_streaming().await {
                        self.config.center_frequency_hz = previous;
                        self.start_streaming().await.map_err(|restore| Error::Sdk(format!(
                            "HF retune failed ({error}), restoring previous capture failed ({restore})"
                        )))?;
                        self.pending_overrun = true;
                        return Err(error);
                    }
                    self.pending_overrun = true;
                    return Ok(());
                }
                if let Some(ref mut source) = self.native_source {
                    let sample_rate_hz = self.config.sample_rate_hz;
                    let reference_level_dbm = self.config.reference_level_dbm;
                    let receiver_channel = self.config.receiver_channel;
                    let native_opts = &self.config.native;
                    crate::utils::maybe_block_in_place(|| unsafe {
                        source.configure_iq_receiver_with_options(
                            hz,
                            sample_rate_hz,
                            reference_level_dbm,
                            receiver_channel,
                            native_opts,
                        )
                    })?;
                } else {
                    return Err(Error::Config(
                        "Native SDK source not initialized".to_string(),
                    ));
                }
            }
            #[cfg(not(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            )))]
            SourceType::NativeSdk => {
                return Err(Error::Config("Native SDK not available".to_string()));
            }
            SourceType::Http => {
                if self.is_listen_only() {
                    return Err(Error::Config(
                        "cannot modify device settings on a listen_only HTTP source".into(),
                    ));
                }
                let client = self
                    .http_client
                    .as_ref()
                    .ok_or_else(|| Error::Config("HTTP client not initialized".to_string()))?;
                // Full tuple, not just the changed field: the server
                // ignores capture PUTs that lack frequencySpan (see the
                // doc comment above).
                Self::apply_http_tuning(
                    client,
                    &self.http_tuning,
                    CaptureTuning {
                        center_frequency_hz: hz,
                        sample_rate_hz: self.config.sample_rate_hz,
                        reference_level_dbm: self.config.reference_level_dbm,
                    },
                )
                .await?;
            }
            SourceType::File => {
                warn!(
                    "set_center_frequency_hz called on file source (no-op); RTSA files carry their own frequency"
                );
            }
        }
        self.config.center_frequency_hz = hz;
        Ok(())
    }

    /// Update the IQ sample rate of the running source.
    pub async fn set_sample_rate_hz(&mut self, hz: f64) -> Result<()> {
        if self.source_type == SourceType::File {
            return Ok(());
        }
        // Enforce the IQ-mode constraint at runtime against the widest V6
        // receiver clock so wideband V6 / V6 PLUS units are accepted while
        // impossible rates are rejected before hitting the wire.
        if self.source_type == SourceType::Http {
            if self.is_listen_only() {
                return Err(Error::Config(
                    "cannot modify device settings on a listen_only HTTP source".into(),
                ));
            }
            validate_iq_mode(hz, MAX_HTTP_RECEIVER_CLOCK_HZ)?;
        }
        // Native validation uses the selected device/mode, as at construction.
        #[cfg(all(
            feature = "native-sdk",
            any(target_os = "windows", target_os = "linux"),
            target_pointer_width = "64"
        ))]
        if self.source_type == SourceType::NativeSdk
            && self
                .native_source
                .as_ref()
                .is_some_and(|source| !source.is_device_open())
        {
            if !hz.is_finite() {
                return Err(Error::Config("setting must be finite".into()));
            }
            self.config.native.rf_span_hz = None;
            self.config.native.decimation_factor = None;
            self.config.sample_rate_hz = hz;
            return Ok(());
        }
        match self.source_type {
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            SourceType::NativeSdk => {
                if let Some(ref mut source) = self.native_source {
                    let mut options = self.config.native.clone();
                    options.rf_span_hz = None;
                    options.decimation_factor = None;
                    let center_frequency_hz = self.config.center_frequency_hz;
                    let reference_level_dbm = self.config.reference_level_dbm;
                    let receiver_channel = self.config.receiver_channel;
                    crate::utils::maybe_block_in_place(|| unsafe {
                        source.configure_iq_receiver_with_options(
                            center_frequency_hz,
                            hz,
                            reference_level_dbm,
                            receiver_channel,
                            &options,
                        )
                    })?;
                    self.config.native = options;
                } else {
                    return Err(Error::Config(
                        "Native SDK source not initialized".to_string(),
                    ));
                }
            }
            #[cfg(not(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            )))]
            SourceType::NativeSdk => {
                return Err(Error::Config("Native SDK not available".to_string()));
            }
            SourceType::Http => {
                let client = self
                    .http_client
                    .as_ref()
                    .ok_or_else(|| Error::Config("HTTP client not initialized".to_string()))?;
                // Full tuple: partial capture PUTs are silently ignored
                // by the server (see `set_center_frequency_hz`).
                Self::apply_http_tuning(
                    client,
                    &self.http_tuning,
                    CaptureTuning {
                        center_frequency_hz: self.config.center_frequency_hz,
                        sample_rate_hz: hz,
                        reference_level_dbm: self.config.reference_level_dbm,
                    },
                )
                .await?;
            }
            SourceType::File => {
                warn!(
                    "set_sample_rate_hz called on file source (no-op); RTSA files carry their own rate"
                );
            }
        }
        self.config.sample_rate_hz = hz;
        Ok(())
    }

    /// Override fast DC correction on an open native ECO receiver. The
    /// choice persists across stop/start. Keep restores the original filter.
    pub fn set_dc_correction(&mut self, setting: crate::capabilities::DcCorrection) -> Result<()> {
        #[cfg(all(
            feature = "native-sdk",
            any(target_os = "windows", target_os = "linux"),
            target_pointer_width = "64"
        ))]
        if let Some(source) = self.native_source.as_mut() {
            crate::utils::maybe_block_in_place(|| unsafe { source.set_dc_correction(setting) })?;
            self.dc_correction = setting;
            return Ok(());
        }
        let _ = setting;
        Err(Error::Config(
            "DC correction requires an open native SDK receiver".into(),
        ))
    }

    /// Request native IQ receiver RF span in Hz. Returned value is the SDK's
    /// read-back setting while open, or the queued request while stopped.
    /// Reopen validates deferred requests before writes. This is not the
    /// observed IQ clock or amplitude calibration.
    pub async fn set_rf_span_hz(&mut self, hz: f64) -> Result<f64> {
        #[cfg(all(
            feature = "native-sdk",
            any(target_os = "windows", target_os = "linux"),
            target_pointer_width = "64"
        ))]
        if self.source_type == SourceType::NativeSdk {
            let source = self
                .native_source
                .as_mut()
                .ok_or_else(|| Error::Sdk("SDK source not initialized".into()))?;
            if !source.is_device_open() {
                if !hz.is_finite()
                    || hz <= 0.0
                    || !matches!(
                        self.config.native.mode.as_deref(),
                        Some("iqreceiver" | "iqtransceiver")
                    )
                {
                    return Err(Error::Config(
                        "positive RF span requires iqreceiver mode".into(),
                    ));
                }
                // Deferred request, revalidated against fresh ConfigInfo on
                // reopen. No setting is claimed applied to a closed device.
                self.config.native.rf_span_hz = Some(hz);
                return Ok(hz);
            }
            let applied =
                crate::utils::maybe_block_in_place(|| unsafe { source.set_rf_span_hz(hz) })?;
            self.config.native.rf_span_hz = Some(applied);
            return Ok(applied);
        }
        let _ = hz;
        Err(Error::Config(
            "explicit RF span is available on native iqreceiver mode only".into(),
        ))
    }

    /// Update the reference level (in dBm) of the running source.
    pub async fn set_reference_level_dbm(&mut self, dbm: f64) -> Result<()> {
        if self.source_type == SourceType::File {
            return Ok(());
        }
        if !dbm.is_finite() {
            return Err(Error::Config("setting must be finite".into()));
        }
        #[cfg(all(
            feature = "native-sdk",
            any(target_os = "windows", target_os = "linux"),
            target_pointer_width = "64"
        ))]
        if self.source_type == SourceType::NativeSdk
            && self
                .native_source
                .as_ref()
                .is_some_and(|source| !source.is_device_open())
        {
            self.config.reference_level_dbm = dbm;
            return Ok(());
        }
        match self.source_type {
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            SourceType::NativeSdk => {
                if let Some(ref mut source) = self.native_source {
                    let center_frequency_hz = self.config.center_frequency_hz;
                    let sample_rate_hz = self.config.sample_rate_hz;
                    let receiver_channel = self.config.receiver_channel;
                    let native_opts = &self.config.native;
                    crate::utils::maybe_block_in_place(|| unsafe {
                        source.configure_iq_receiver_with_options(
                            center_frequency_hz,
                            sample_rate_hz,
                            dbm,
                            receiver_channel,
                            native_opts,
                        )
                    })?;
                } else {
                    return Err(Error::Config(
                        "Native SDK source not initialized".to_string(),
                    ));
                }
            }
            #[cfg(not(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            )))]
            SourceType::NativeSdk => {
                return Err(Error::Config("Native SDK not available".to_string()));
            }
            SourceType::Http => {
                if self.is_listen_only() {
                    return Err(Error::Config(
                        "cannot modify device settings on a listen_only HTTP source".into(),
                    ));
                }
                let client = self
                    .http_client
                    .as_ref()
                    .ok_or_else(|| Error::Config("HTTP client not initialized".to_string()))?;
                // Full tuple: partial capture PUTs are silently ignored
                // by the server (see `set_center_frequency_hz`).
                Self::apply_http_tuning(
                    client,
                    &self.http_tuning,
                    CaptureTuning {
                        center_frequency_hz: self.config.center_frequency_hz,
                        sample_rate_hz: self.config.sample_rate_hz,
                        reference_level_dbm: dbm,
                    },
                )
                .await?;
            }
            SourceType::File => {
                warn!("set_reference_level_dbm called on file source (no-op)");
            }
        }
        self.config.reference_level_dbm = dbm;
        Ok(())
    }

    /// Set the device's stream clock source — the frequency/timing
    /// reference (`"10MHz"`, `"GPS"`, `"PPS"`, `"Oscillator"`, and the
    /// `... Provider` variants a V6 offers). This is the basis for
    /// correlating captures across devices that share a reference. Native
    /// SDK and HTTP only; a no-op on file sources.
    pub async fn set_clock_source(&mut self, source: &str) -> Result<()> {
        match self.source_type {
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            SourceType::NativeSdk => {
                if let Some(ref mut source_impl) = self.native_source {
                    crate::utils::maybe_block_in_place(|| unsafe {
                        source_impl.set_clock_source(source)
                    })?;
                } else {
                    return Err(Error::Config(
                        "Native SDK source not initialized".to_string(),
                    ));
                }
            }
            #[cfg(not(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            )))]
            SourceType::NativeSdk => {
                return Err(Error::Config("Native SDK not available".to_string()));
            }
            SourceType::Http => {
                if self.is_listen_only() {
                    return Err(Error::Config(
                        "cannot modify device settings on a listen_only HTTP source".into(),
                    ));
                }
                let client = self
                    .http_client
                    .as_ref()
                    .ok_or_else(|| Error::Config("HTTP client not initialized".to_string()))?;
                client.set_clock_source(source).await?;
            }
            SourceType::File => {
                warn!("set_clock_source called on file source (no-op)");
            }
        }
        Ok(())
    }

    /// Set the device's GPS mode (`device/gpsmode`) — `"Disabled"`,
    /// `"Location"`, `"Time"`, `"Location and Time"` on a measured V6
    /// ECO. Native SDK and HTTP both write it; a file source is a no-op.
    ///
    /// This is the switch [`Self::gps_time_ns`] depends on. The device
    /// ships on `Disabled`, and until this is `Time` or `Location and
    /// Time` no fix is ever reported, so the getter returns `None`
    /// forever and looks broken rather than merely unconfigured. Allow
    /// the receiver time to acquire after setting it.
    ///
    /// [`Self::gps_modes`] lists what the device will currently accept,
    /// already excluding anything it is refusing — but that list is read
    /// over HTTP, so on a native-SDK source without an `http_base_url` it
    /// comes back empty. The write itself works on both backends.
    pub async fn set_gps_mode(&mut self, source: &str) -> Result<()> {
        match self.source_type {
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            SourceType::NativeSdk => {
                if let Some(ref mut source_impl) = self.native_source {
                    crate::utils::maybe_block_in_place(|| unsafe {
                        source_impl.set_gps_mode(source)
                    })?;
                } else {
                    return Err(Error::Config(
                        "Native SDK source not initialized".to_string(),
                    ));
                }
            }
            #[cfg(not(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            )))]
            SourceType::NativeSdk => {
                return Err(Error::Config("Native SDK not available".to_string()));
            }
            SourceType::Http => {
                if self.is_listen_only() {
                    return Err(Error::Config(
                        "cannot modify device settings on a listen_only HTTP source".into(),
                    ));
                }
                let client = self
                    .http_client
                    .as_ref()
                    .ok_or_else(|| Error::Config("HTTP client not initialized".to_string()))?;
                client.set_gps_mode(source).await?;
            }
            SourceType::File => {
                warn!("set_gps_mode called on file source (no-op)");
            }
        }
        Ok(())
    }

    /// The stream clock source the device currently reports, or `None`
    /// when it does not say. A convenience over
    /// [`Self::device_capabilities`], which fetches the whole tree.
    ///
    /// Read over HTTP, like the capabilities behind it: a native-SDK
    /// source with no `http_base_url` configured has nothing to query and
    /// reports `None` here and an empty list from
    /// [`Self::clock_sources`]. The *writes* work on both backends.
    pub async fn clock_source(&self) -> Option<String> {
        self.device_capabilities().await.clock_source
    }

    /// Every stream clock source the device will currently accept —
    /// `Consumer`, `Oscillator`, `PPS`, `10MHz` and the `... Provider`
    /// variants on a measured V6 ECO.
    ///
    /// This is what may be passed to [`Self::set_clock_source`], not
    /// merely what the enum lists: the device publishes a mask of options
    /// it is refusing, and those are already filtered out. On a unit with
    /// no GPS fix, `GPS` and `GPS Provider` are absent for that reason
    /// and would fail if asked for.
    pub async fn clock_sources(&self) -> Vec<String> {
        self.device_capabilities().await.clock_sources
    }

    /// The GPS mode the device currently reports (`device/gpsmode`), or
    /// `None` when it does not say.
    pub async fn gps_mode(&self) -> Option<String> {
        self.device_capabilities().await.gps_mode
    }

    /// Every GPS mode the device will currently accept, filtered the same
    /// way as [`Self::clock_sources`]. Pass one to
    /// [`Self::set_gps_mode`].
    pub async fn gps_modes(&self) -> Vec<String> {
        self.device_capabilities().await.gps_modes
    }

    /// Probe the RTSA-Suite Remote Config license status, returning
    /// [`crate::http_endpoints::RemoteConfigStatus::Active`] for non-HTTP
    /// sources (they don't need it). This concerns **`/remoteconfig`
    /// writes only** — mid-stream retuning via [`Self::set_center_frequency_hz`]
    /// goes through the license-free `/control` endpoint and does not
    /// need this probe. (An earlier revision claimed unlicensed
    /// `configure_capture` calls were silently ignored; live testing
    /// showed the silent ignore was caused by partial capture payloads,
    /// not licensing — see `set_center_frequency_hz`.)
    ///
    /// **On HTTP sources this is an active probe that temporarily
    /// perturbs device state**: it adjusts the reference level by +1 dB
    /// and restores it best-effort (see
    /// [`HttpEndpointsClient::probe_remote_config_write_license`]). That
    /// is the only way to positively confirm write capability — an
    /// unlicensed write returns 200 OK and is silently ignored. Callers
    /// that must not touch the device should use
    /// [`HttpEndpointsClient::detect_remote_config_license`] directly and
    /// accept its weaker, read-only answer.
    pub async fn probe_remote_config_license(
        &self,
    ) -> Result<crate::http_endpoints::RemoteConfigStatus> {
        match self.source_type {
            SourceType::Http => {
                let client = self
                    .http_client
                    .as_ref()
                    .ok_or_else(|| Error::Config("HTTP client not initialized".to_string()))?;
                if self.is_listen_only() {
                    return Ok(client.detect_remote_config_license().await);
                }
                Ok(client.probe_remote_config_write_license().await)
            }
            _ => Ok(crate::http_endpoints::RemoteConfigStatus::Active),
        }
    }

    /// Deprecated alias for [`Self::probe_remote_config_license`].
    ///
    /// Renamed because the "is…" phrasing hid that, on HTTP sources, this
    /// actively perturbs device state (temporary +1 dB reference-level
    /// change) to verify write capability.
    #[deprecated(
        since = "0.1.0",
        note = "renamed to `probe_remote_config_license` — on HTTP sources this is an \
                active probe that temporarily changes the device reference level"
    )]
    pub async fn is_remote_config_licensed(
        &self,
    ) -> Result<crate::http_endpoints::RemoteConfigStatus> {
        self.probe_remote_config_license().await
    }

    /// The sample rate in Hz: what the stream reports once packets are
    /// flowing on HTTP sources, otherwise the configured span. Cheap
    /// enough to call per packet: a relaxed atomic load, no lock, unlike
    /// [`Self::source_info`].
    pub fn sample_rate_hz(&self) -> f64 {
        let observed = self
            .http_rate_bits
            .as_ref()
            .map(|b| f64::from_bits(b.load(std::sync::atomic::Ordering::Relaxed)))
            .unwrap_or(0.0);
        if observed > 0.0 {
            observed
        } else {
            let native = self.native_observed_rate_hz();
            if native > 0.0 {
                native
            } else {
                self.config.sample_rate_hz
            }
        }
    }

    /// What the native SDK's packets say the rate is, or `0.0` when this
    /// is not a native source or nothing has been read yet. Kept
    /// separate from the HTTP observation so each backend reports only
    /// what it has actually seen.
    #[cfg(all(
        feature = "native-sdk",
        any(target_os = "windows", target_os = "linux"),
        target_pointer_width = "64"
    ))]
    fn native_observed_rate_hz(&self) -> f64 {
        self.native_source
            .as_ref()
            .and_then(|s| s.observed_sample_rate_hz())
            .unwrap_or(0.0)
    }

    #[cfg(not(all(
        feature = "native-sdk",
        any(target_os = "windows", target_os = "linux"),
        target_pointer_width = "64"
    )))]
    fn native_observed_rate_hz(&self) -> f64 {
        0.0
    }

    fn observed_stream(&self) -> ObservedStream {
        self.http_observed
            .as_ref()
            .map(|o| *o.lock().unwrap_or_else(|p| p.into_inner()))
            .unwrap_or_default()
    }

    /// Get information about the current source
    /// Current source state.
    ///
    /// On HTTP sources the frequency, rate and bandwidth come from the
    /// stream's own metadata once packets are flowing, which is not
    /// always what was requested: the device snaps a sample rate to a
    /// rung of its ladder. Native-SDK sources likewise report the rate
    /// their packets carry once one has been read. Before the first
    /// packet, and on file sources, the configured values are reported.
    pub fn source_info(&self) -> SourceInfo {
        let observed = self.observed_stream();
        let pick = |seen: f64, configured: f64| if seen > 0.0 { seen } else { configured };
        SourceInfo {
            source_type: self.source_type.clone(),
            center_frequency_hz: pick(
                pick(observed.center_frequency_hz, self.capture_frequency_hz()),
                self.config.center_frequency_hz,
            ),
            sample_rate_hz: pick(
                if observed.sample_rate_hz > 0.0 {
                    observed.sample_rate_hz
                } else {
                    self.native_observed_rate_hz()
                },
                self.config.sample_rate_hz,
            ),
            bandwidth_hz: pick(observed.bandwidth_hz, self.capture_bandwidth_hz()),
            reference_level_dbm: self.config.reference_level_dbm,
            device_serial: self.config.device_serial.clone(),
        }
    }

    /// What the device says about itself: identity, and the bounds it
    /// declares on centre frequency, reference level and the decimation
    /// ladder.
    ///
    /// The point of asking is that a caller advertising a device's
    /// limits should state *this* device's, not constants compiled in
    /// for one model — the SoapySDR plugin publishes exactly these at
    /// probe time.
    ///
    /// HTTP probes use the configured server. Native probes query the opened
    /// SDK device directly, without contacting an HTTP server. Missing fields
    /// remain unknown; file sources have no device capabilities.
    pub async fn device_capabilities(&self) -> crate::http_endpoints::DeviceCapabilities {
        #[cfg(all(
            feature = "native-sdk",
            any(target_os = "windows", target_os = "linux"),
            target_pointer_width = "64"
        ))]
        if self.source_type == SourceType::NativeSdk {
            return self
                .native_source
                .as_ref()
                .and_then(|source| {
                    crate::utils::maybe_block_in_place(|| unsafe {
                        source.device_capabilities().ok()
                    })
                })
                .map(|mut caps| {
                    caps.serial = self.config.device_serial.clone();
                    caps.device_mode = self
                        .native_source
                        .as_ref()
                        .and_then(|source| source.open_mode())
                        .map(|mode| mode.as_open_string().to_string())
                        .or_else(|| {
                            self.config.native.mode.as_ref().map(|mode| {
                                format!(
                                    "{}/{mode}",
                                    self.config.native.family.as_deref().unwrap_or("unknown")
                                )
                            })
                        });
                    caps
                })
                .unwrap_or_default();
        }
        if self.source_type != SourceType::Http {
            return Default::default();
        }
        use crate::http_endpoints::{DeviceCapabilities, HttpEndpointsClient};

        if let Some(client) = &self.http_client {
            return client.get_device_capabilities().await;
        }
        let Some(base_url) = &self.config.http_base_url else {
            return DeviceCapabilities::default();
        };
        match HttpEndpointsClient::new(base_url.clone(), self.http_auth.clone()) {
            Ok(client) => client.get_device_capabilities().await,
            Err(e) => {
                warn!(
                    "device capabilities: could not build a client for {}: {e}",
                    crate::http_endpoints::redact_url(base_url)
                );
                DeviceCapabilities::default()
            }
        }
    }

    /// The device's live sensors — temperatures, ADC headroom, buffer
    /// fill, loss counters, GPS. See [`crate::http_endpoints::DeviceSensors`].
    ///
    /// An **HTTP-backend** feature, from the `/healthstatus` tree (built
    /// from the configured URL without requiring a stream, like
    /// [`Self::device_capabilities`]). The native SDK and file backends
    /// report nothing: the SDK's own `AARTSAAPI_ConfigHealth` tree reads
    /// all zeros in raw-SDK mode — the live telemetry is computed and
    /// populated by RTSA-Suite (the HTTP server), not by the raw SDK —
    /// so exposing it there would report a device permanently at 0 °C.
    pub async fn device_sensors(&self) -> crate::http_endpoints::DeviceSensors {
        if self.source_type != SourceType::Http {
            return Default::default();
        }
        use crate::http_endpoints::{DeviceSensors, HttpEndpointsClient};

        // The native SDK has no usable sensor surface (see the doc above);
        // never fall through to an HTTP fetch for a native source.
        #[cfg(all(
            feature = "native-sdk",
            any(target_os = "windows", target_os = "linux"),
            target_pointer_width = "64"
        ))]
        if self.source_type == SourceType::NativeSdk {
            return DeviceSensors::default();
        }

        if let Some(client) = &self.http_client {
            return client.get_device_sensors().await.unwrap_or_default();
        }
        let Some(base_url) = &self.config.http_base_url else {
            return DeviceSensors::default();
        };
        match HttpEndpointsClient::new(base_url.clone(), self.http_auth.clone()) {
            Ok(client) => client.get_device_sensors().await.unwrap_or_default(),
            Err(e) => {
                warn!(
                    "device sensors: could not build a client for {}: {e}",
                    crate::http_endpoints::redact_url(base_url)
                );
                DeviceSensors::default()
            }
        }
    }

    /// Get the current configuration
    pub fn config(&self) -> &SpectranConfig {
        &self.config
    }

    /// Check if the source is currently streaming
    pub fn is_streaming(&self) -> bool {
        match self.source_type {
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            SourceType::NativeSdk => self
                .native_source
                .as_ref()
                .map(|s| s.is_streaming())
                .unwrap_or(false),
            #[cfg(not(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            )))]
            SourceType::NativeSdk => false,
            SourceType::Http => self.http_receiver.is_some(),
            SourceType::File => {
                // File sources are always considered "streaming"
                self.file_source.is_some()
            }
        }
    }
}

impl Drop for SpectranSource {
    fn drop(&mut self) {
        // Abort the background HTTP reader (if any) so a dropped source
        // doesn't leave a task parked on `next().await` holding the open
        // `/stream` connection. Aborting is enough — the task owns its
        // client and stream, both of which drop when it unwinds.
        if let Some(task) = self.http_task.take() {
            task.abort();
        }
    }
}

/// Information about the current Aaronia source
#[derive(Debug, Clone)]
pub struct SourceInfo {
    pub source_type: SourceType,
    pub center_frequency_hz: f64,
    /// IQ sample rate (Fs) in Hz — see [`SpectranConfig::sample_rate_hz`].
    pub sample_rate_hz: f64,
    /// Usable RX/real-time bandwidth in Hz (`0.0` = unknown) — see
    /// [`SpectranConfig::bandwidth_hz`]. Always `<= sample_rate_hz`.
    pub bandwidth_hz: f64,
    pub reference_level_dbm: f64,
    pub device_serial: Option<String>,
}

impl std::fmt::Display for SourceInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The RX bandwidth is a separate, smaller number than the sample
        // rate, and is only shown when the source reported it.
        write!(
            f,
            "Aaronia Source ({:?}): {:.1} MHz center, {:.1} MHz sample-rate",
            self.source_type,
            self.center_frequency_hz / 1e6,
            self.sample_rate_hz / 1e6,
        )?;
        if self.bandwidth_hz > 0.0 {
            write!(f, ", {:.3} MHz RX-BW", self.bandwidth_hz / 1e6)?;
        }
        write!(f, ", {:.1} dBm ref", self.reference_level_dbm)
    }
}

/// Builder pattern for easy SpectranSource configuration
pub struct SpectranSourceBuilder {
    pub(crate) config: SpectranConfig,
    pub(crate) http_auth: crate::http_endpoints::AuthMethod,
    pub(crate) listen_only: bool,
}

impl SpectranSourceBuilder {
    /// Create a new builder with default configuration
    pub fn new() -> Self {
        Self {
            config: SpectranConfig::default(),
            http_auth: crate::http_endpoints::AuthMethod::None,
            listen_only: false,
        }
    }

    /// Create a builder seeded from an existing [`SpectranConfig`].
    pub fn from_config(config: SpectranConfig) -> Self {
        Self {
            config,
            http_auth: crate::http_endpoints::AuthMethod::None,
            listen_only: false,
        }
    }

    /// Set the HTTP authentication method used when connecting to RTSA Suite.
    pub fn http_auth(&mut self, auth: crate::http_endpoints::AuthMethod) -> &mut Self {
        self.http_auth = auth;
        self
    }

    /// Enable or disable read-only (`listen_only`) mode for HTTP sources.
    ///
    /// When enabled, `SpectranSource` streams from `/stream` without issuing
    /// `/control` or `/remoteconfig` writes on startup or reconnect.
    ///
    /// The native SDK backend cannot attach without configuring the
    /// device, so building with this and a forced native SDK backend fails
    /// with [`Error::Config`], and auto-detection picks HTTP over an
    /// installed SDK.
    pub fn listen_only(&mut self, enabled: bool) -> &mut Self {
        self.listen_only = enabled;
        self
    }

    /// Set explicit native receive settings (does not enable TX).
    pub fn native_options(
        &mut self,
        options: crate::capabilities::NativeReceiverOptions,
    ) -> &mut Self {
        self.config.native = options;
        self
    }
    /// RF span request for native iqreceiver mode, separate from sample rate.
    pub fn rf_span_hz(&mut self, hz: f64) -> &mut Self {
        self.config.native.rf_span_hz = Some(hz);
        self
    }

    /// Set the centre frequency in Hz.
    pub fn center_frequency_hz(&mut self, hz: f64) -> &mut Self {
        self.config.center_frequency_hz = hz;
        self
    }

    /// Set the IQ sample rate in Hz.
    pub fn sample_rate_hz(&mut self, hz: f64) -> &mut Self {
        self.config.sample_rate_hz = hz;
        self
    }

    /// Set the reference level in dBm.
    pub fn reference_level_dbm(&mut self, dbm: f64) -> &mut Self {
        self.config.reference_level_dbm = dbm;
        self
    }

    /// Set the device serial number
    /// Select the receiver channel(s) for native-SDK captures
    /// (`spectranv6/raw` only) — see
    /// [`SpectranConfig::receiver_channel`].
    pub fn receiver_channel(&mut self, channel: RxChannel) -> &mut Self {
        self.config.receiver_channel = Some(channel);
        self
    }

    pub fn device_serial(&mut self, serial: String) -> &mut Self {
        self.config.device_serial = Some(serial);
        self
    }

    /// Configure for HTTP source
    pub fn http_source(&mut self, base_url: String) -> &mut Self {
        self.config.http_base_url = Some(base_url);
        self
    }

    /// Configure for file source
    pub fn file_source<P: AsRef<Path>>(&mut self, file_path: P) -> &mut Self {
        self.config.file_path = Some(file_path.as_ref().to_string_lossy().to_string());
        self
    }

    /// Force a specific source type
    pub fn force_source_type(&mut self, source_type: SourceType) -> &mut Self {
        self.config.force_source_type = Some(source_type);
        self
    }

    /// Set the HTTP `/stream` wire format (default when unset: Float32).
    /// Only meaningful for HTTP sources.
    pub fn stream_format(&mut self, format: crate::http_streaming::StreamFormat) -> &mut Self {
        self.config.stream_format = Some(format);
        self
    }

    /// Set the server-side `?scale=N` integer encode multiplier for the
    /// HTTP `/stream` endpoint. Only meaningful for HTTP sources with an
    /// integer wire format.
    pub fn stream_scale(&mut self, scale: f64) -> &mut Self {
        self.config.stream_scale = Some(scale);
        self
    }

    /// Set how long a blocking read waits before timing out
    /// (default 30 s) — see [`SpectranConfig::read_timeout`].
    pub fn read_timeout(&mut self, timeout: Duration) -> &mut Self {
        self.config.read_timeout = timeout;
        self
    }

    /// Enable or disable automatic stream reconnection (default: on) —
    /// see [`SpectranConfig::auto_reconnect`].
    pub fn auto_reconnect(&mut self, enabled: bool) -> &mut Self {
        self.config.auto_reconnect = enabled;
        self
    }

    /// Build the SpectranSource
    pub async fn build(&self) -> Result<SpectranSource> {
        SpectranSource::new_with_options(
            self.config.clone(),
            self.http_auth.clone(),
            self.listen_only,
        )
        .await
    }
}

impl Default for SpectranSourceBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::NamedTempFile;

    #[test]
    fn test_source_type_enum() {
        // Test SourceType enum variants
        let native = SourceType::NativeSdk;
        let http = SourceType::Http;
        let file = SourceType::File;

        assert_eq!(native, SourceType::NativeSdk);
        assert_eq!(http, SourceType::Http);
        assert_eq!(file, SourceType::File);

        // Test Debug and Clone traits
        let cloned_native = native.clone();
        assert_eq!(native, cloned_native);
        println!("SourceType debug: {:?}", native);
    }

    #[test]
    fn test_spectran_config_default() {
        // Test default configuration values
        let config = SpectranConfig::default();

        assert_eq!(config.center_frequency_hz, 2.44e9);
        assert_eq!(config.sample_rate_hz, 15.36e6);
        assert_eq!(config.reference_level_dbm, -20.0);
        assert!(config.device_serial.is_none());
        assert!(config.http_base_url.is_none());
        assert!(config.file_path.is_none());
        assert!(config.force_source_type.is_none());
        assert!(config.stream_format.is_none());
        assert!(config.stream_scale.is_none());
        assert!(config.receiver_channel.is_none());
    }

    #[test]
    fn test_spectran_config_receiver_channel_builder() {
        let config = SpectranConfig::default()
            .force_native_sdk()
            .receiver_channel(RxChannel::Rx1And2);
        assert_eq!(config.receiver_channel, Some(RxChannel::Rx1And2));

        let config = SpectranConfig::default().receiver_channel(RxChannel::Rx2);
        assert_eq!(config.receiver_channel, Some(RxChannel::Rx2));
    }

    #[test]
    fn test_spectran_config_from_file() {
        // Test file configuration creation
        let file_path = "/path/to/test.rtsa";
        let config = SpectranConfig::from_file(file_path);

        assert_eq!(config.file_path, Some(file_path.to_string()));
        assert_eq!(config.force_source_type, Some(SourceType::File));
        assert_eq!(config.center_frequency_hz, 2.44e9); // Should inherit defaults
    }

    #[test]
    fn test_spectran_config_from_http() {
        // Test HTTP configuration creation
        let base_url = "http://rtsa-device:54664";
        let config = SpectranConfig::from_http(base_url);

        assert_eq!(config.http_base_url, Some(base_url.to_string()));
        assert_eq!(config.force_source_type, Some(SourceType::Http));
        assert_eq!(config.sample_rate_hz, 15.36e6); // Should inherit defaults
    }

    #[test]
    fn test_spectran_config_builder_methods() {
        // Test configuration builder pattern methods
        let config = SpectranConfig::default()
            .center_frequency_hz(915e6)
            .sample_rate_hz(10e6)
            .reference_level_dbm(-30.0)
            .device_serial("TEST123".to_string())
            .force_native_sdk();

        assert_eq!(config.center_frequency_hz, 915e6);
        assert_eq!(config.sample_rate_hz, 10e6);
        assert_eq!(config.reference_level_dbm, -30.0);
        assert_eq!(config.device_serial, Some("TEST123".to_string()));
        assert_eq!(config.force_source_type, Some(SourceType::NativeSdk));
    }

    #[test]
    fn test_spectran_source_builder_creation() {
        // Test builder creation and default values
        let builder = SpectranSourceBuilder::new();
        assert_eq!(builder.config.center_frequency_hz, 2.44e9);
        assert_eq!(builder.config.sample_rate_hz, 15.36e6);

        let default_builder = SpectranSourceBuilder::default();
        assert_eq!(default_builder.config.center_frequency_hz, 2.44e9);
    }

    #[test]
    fn test_spectran_source_builder_configuration() {
        // Test builder configuration methods
        let mut builder = SpectranSourceBuilder::new();
        builder
            .center_frequency_hz(2.4e9)
            .sample_rate_hz(25e6)
            .reference_level_dbm(-25.0)
            .device_serial("DEV456".to_string())
            .http_source("http://localhost:8080".to_string())
            .force_source_type(SourceType::Http);

        assert_eq!(builder.config.center_frequency_hz, 2.4e9);
        assert_eq!(builder.config.sample_rate_hz, 25e6);
        assert_eq!(builder.config.reference_level_dbm, -25.0);
        assert_eq!(builder.config.device_serial, Some("DEV456".to_string()));
        assert_eq!(
            builder.config.http_base_url,
            Some("http://localhost:8080".to_string())
        );
        assert_eq!(builder.config.force_source_type, Some(SourceType::Http));
    }

    #[test]
    fn test_spectran_source_builder_file_source() {
        // Test file source configuration
        let test_path = "/tmp/test_recording.rtsa";
        let mut builder = SpectranSourceBuilder::new();
        builder.file_source(test_path);

        assert_eq!(builder.config.file_path, Some(test_path.to_string()));
    }

    #[test]
    fn test_source_info_creation() {
        // Test SourceInfo structure
        let info = SourceInfo {
            source_type: SourceType::Http,
            center_frequency_hz: 2.45e9,
            sample_rate_hz: 20e6,
            bandwidth_hz: 16e6,
            reference_level_dbm: -20.0,
            device_serial: Some("SERIAL123".to_string()),
        };

        assert_eq!(info.source_type, SourceType::Http);
        assert_eq!(info.center_frequency_hz, 2.45e9);
        assert_eq!(info.sample_rate_hz, 20e6);
        assert_eq!(info.bandwidth_hz, 16e6);
        assert!(info.bandwidth_hz <= info.sample_rate_hz);
        assert_eq!(info.reference_level_dbm, -20.0);
        assert_eq!(info.device_serial, Some("SERIAL123".to_string()));
    }

    #[test]
    fn test_source_info_display() {
        // Test SourceInfo display formatting
        let info = SourceInfo {
            source_type: SourceType::File,
            center_frequency_hz: 915e6,
            sample_rate_hz: 10e6,
            bandwidth_hz: 8e6,
            reference_level_dbm: -30.0,
            device_serial: None,
        };

        let display_str = format!("{}", info);
        assert!(display_str.contains("File"));
        assert!(display_str.contains("915.0 MHz"));
        assert!(display_str.contains("10.0 MHz")); // sample rate
        assert!(display_str.contains("8.000 MHz RX-BW")); // distinct RX bandwidth
        assert!(display_str.contains("-30.0 dBm"));

        // When the RX bandwidth is unknown (0.0) it is omitted entirely.
        let unknown_bw = SourceInfo {
            bandwidth_hz: 0.0,
            ..info
        };
        assert!(!format!("{}", unknown_bw).contains("RX-BW"));
    }

    #[tokio::test]
    async fn test_detect_best_source_type_file_exists() {
        // Test file detection when file exists
        let temp_file = NamedTempFile::new().expect("Should create temp file");
        let config = SpectranConfig::from_file(temp_file.path());

        // Create a minimal SpectranSource for testing detect_best_source_type
        let source = SpectranSource {
            config,
            source_type: SourceType::Http, // Will be updated
            sample_buffer: VecDeque::new(),
            sample_buffer_freq_hz: 0.0,
            sample_buffer_rate_hz: 0.0,
            sample_buffer_after_gap: false,
            sample_clock: SampleClock::default(),
            last_read_first_sample_ns: None,
            last_read_frequency_hz: 0.0,
            last_read_sample_rate_hz: 0.0,
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            native_source: None,
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            dc_correction: Default::default(),
            http_auth: crate::http_endpoints::AuthMethod::None,
            listen_only: Arc::new(AtomicBool::new(false)),
            http_client: None,
            http_observed: None,
            http_rate_bits: None,
            http_tuning: None,
            http_queue_budget: None,
            file_source: None,
            http_receiver: None,
            http_task: None,
            pending_overrun: false,
            cumulative_drops: 0,
            last_timestamp_ns: 0,
            read_scratch: Vec::new(),
            read_scratch_rx2: Vec::new(),
        };

        let detected_type = source
            .detect_best_source_type()
            .await
            .expect("Should detect source type");
        assert_eq!(detected_type, SourceType::File);
    }

    #[tokio::test]
    async fn file_source_propagates_center_and_rate_from_metadata() {
        // Regression test for the center-frequency wiring: the file
        // source must surface the RTSA metadata's tuning through
        // `source_info()`, overriding the builder's placeholder
        // defaults (2.44 GHz center / 15.36 MS/s). The CW fixture is
        // tuned to 2410 MHz at 1 MSPS — *both* differ from the defaults,
        // so passing assertions prove the file values win rather than a
        // coincidental match. Before the fix, `init_file_source` only
        // propagated the sample rate, so the center stayed at 0.0 / the
        // default and every emitted packet was tagged at the wrong RF
        // frequency.
        let fixture = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/IQ-Sample-Data-CW-2410MHz-1MHzSampleRate.rtsa"
        );
        if std::fs::metadata(fixture).is_ok_and(|meta| meta.len() == 132) {
            println!("Skipping test: LFS fixture missing");
            return;
        }
        let mut builder = SpectranSourceBuilder::new();
        builder.file_source(fixture);

        let source = match builder.build().await {
            Ok(s) => s,
            Err(e) if e.to_string().contains("RTSAFileTool was not found") => {
                println!("Skipping test: RTSAFileTool not found to decompress CW fixture");
                return;
            }
            Err(e) => panic!("CW fixture should open: {}", e),
        };

        let info = source.source_info();
        assert_eq!(info.source_type, SourceType::File);
        assert!(
            (info.center_frequency_hz - 2_410_000_000.0).abs() < 1_000.0,
            "expected ~2410 MHz center from file metadata, got {} Hz (default is 2.44 GHz)",
            info.center_frequency_hz
        );
        assert!(
            (info.sample_rate_hz - 1_000_000.0).abs() < 1_000.0,
            "expected ~1 MS/s from file metadata, got {} Hz (default is 15.36 MS/s)",
            info.sample_rate_hz
        );
    }

    #[tokio::test]
    async fn test_detect_best_source_type_file_not_found() {
        // Test file detection when file doesn't exist
        let config = SpectranConfig::from_file("/nonexistent/path/test.rtsa");

        let source = SpectranSource {
            config,
            source_type: SourceType::Http,
            sample_buffer: VecDeque::new(),
            sample_buffer_freq_hz: 0.0,
            sample_buffer_rate_hz: 0.0,
            sample_buffer_after_gap: false,
            sample_clock: SampleClock::default(),
            last_read_first_sample_ns: None,
            last_read_frequency_hz: 0.0,
            last_read_sample_rate_hz: 0.0,
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            native_source: None,
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            dc_correction: Default::default(),
            http_auth: crate::http_endpoints::AuthMethod::None,
            listen_only: Arc::new(AtomicBool::new(false)),
            http_client: None,
            http_observed: None,
            http_rate_bits: None,
            http_tuning: None,
            http_queue_budget: None,
            file_source: None,
            http_receiver: None,
            http_task: None,
            pending_overrun: false,
            cumulative_drops: 0,
            last_timestamp_ns: 0,
            read_scratch: Vec::new(),
            read_scratch_rx2: Vec::new(),
        };

        let result = source.detect_best_source_type().await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("file not found"));
    }

    #[tokio::test]
    async fn test_detect_best_source_type_http() {
        // Test HTTP detection when URL provided
        let config = SpectranConfig::from_http("http://rtsa-device:54664");

        let source = SpectranSource {
            config,
            source_type: SourceType::File,
            sample_buffer: VecDeque::new(),
            sample_buffer_freq_hz: 0.0,
            sample_buffer_rate_hz: 0.0,
            sample_buffer_after_gap: false,
            sample_clock: SampleClock::default(),
            last_read_first_sample_ns: None,
            last_read_frequency_hz: 0.0,
            last_read_sample_rate_hz: 0.0,
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            native_source: None,
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            dc_correction: Default::default(),
            http_auth: crate::http_endpoints::AuthMethod::None,
            listen_only: Arc::new(AtomicBool::new(false)),
            http_client: None,
            http_observed: None,
            http_rate_bits: None,
            http_tuning: None,
            http_queue_budget: None,
            file_source: None,
            http_receiver: None,
            http_task: None,
            pending_overrun: false,
            cumulative_drops: 0,
            last_timestamp_ns: 0,
            read_scratch: Vec::new(),
            read_scratch_rx2: Vec::new(),
        };

        let detected_type = source
            .detect_best_source_type()
            .await
            .expect("Should detect source type");
        assert_eq!(detected_type, SourceType::Http);
    }

    #[tokio::test]
    async fn test_detect_best_source_type_localhost_fallback() {
        // Test localhost HTTP fallback when no specific source provided
        let config = SpectranConfig::default();

        let source = SpectranSource {
            config,
            source_type: SourceType::NativeSdk,
            sample_buffer: VecDeque::new(),
            sample_buffer_freq_hz: 0.0,
            sample_buffer_rate_hz: 0.0,
            sample_buffer_after_gap: false,
            sample_clock: SampleClock::default(),
            last_read_first_sample_ns: None,
            last_read_frequency_hz: 0.0,
            last_read_sample_rate_hz: 0.0,
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            native_source: None,
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            dc_correction: Default::default(),
            http_auth: crate::http_endpoints::AuthMethod::None,
            listen_only: Arc::new(AtomicBool::new(false)),
            http_client: None,
            http_observed: None,
            http_rate_bits: None,
            http_tuning: None,
            http_queue_budget: None,
            file_source: None,
            http_receiver: None,
            http_task: None,
            pending_overrun: false,
            cumulative_drops: 0,
            last_timestamp_ns: 0,
            read_scratch: Vec::new(),
            read_scratch_rx2: Vec::new(),
        };

        let detected_type = source
            .detect_best_source_type()
            .await
            .expect("Should detect source type");
        // Should fallback to HTTP (since SDK detection is complex in unit tests)
        // Two machines, one rule: with nothing configured, auto-detection
        // takes the native SDK when it is installed and localhost HTTP when
        // it is not. Asserting HTTP unconditionally held only on machines
        // without the SDK and failed on the very box the backend is tested
        // on.
        #[cfg(all(
            feature = "native-sdk",
            any(target_os = "windows", target_os = "linux"),
            target_pointer_width = "64"
        ))]
        let expected = if is_sdk_installed() {
            SourceType::NativeSdk
        } else {
            SourceType::Http
        };
        #[cfg(not(all(
            feature = "native-sdk",
            any(target_os = "windows", target_os = "linux"),
            target_pointer_width = "64"
        )))]
        let expected = SourceType::Http;
        assert_eq!(detected_type, expected);
    }

    #[test]
    fn test_complex_configuration_scenarios() {
        // Test various configuration scenarios
        let config1 = SpectranConfig::default()
            .center_frequency_hz(2.4e9)
            .sample_rate_hz(40e6)
            .reference_level_dbm(-10.0);

        assert_eq!(config1.center_frequency_hz, 2.4e9);
        assert_eq!(config1.sample_rate_hz, 40e6);
        assert_eq!(config1.reference_level_dbm, -10.0);

        // Test overriding default values
        let config2 = SpectranConfig::from_http("http://localhost:8080")
            .center_frequency_hz(915e6)
            .device_serial("OVERRIDE123".to_string());

        assert_eq!(config2.center_frequency_hz, 915e6);
        assert_eq!(config2.device_serial, Some("OVERRIDE123".to_string()));
        assert_eq!(config2.force_source_type, Some(SourceType::Http));
    }

    #[test]
    fn test_edge_case_configurations() {
        // Test edge cases and boundary conditions
        let config = SpectranConfig::default()
            .center_frequency_hz(0.0)
            .sample_rate_hz(-1.0)
            .reference_level_dbm(100.0);

        assert_eq!(config.center_frequency_hz, 0.0);
        assert_eq!(config.sample_rate_hz, -1.0);
        assert_eq!(config.reference_level_dbm, 100.0);

        // Test empty strings
        let config_empty = SpectranConfig::from_http("").device_serial("".to_string());

        assert_eq!(config_empty.http_base_url, Some("".to_string()));
        assert_eq!(config_empty.device_serial, Some("".to_string()));
    }

    #[test]
    fn test_configuration_chaining() {
        // Test method chaining for configuration
        let config = SpectranConfig::default()
            .center_frequency_hz(1e9)
            .sample_rate_hz(10e6)
            .reference_level_dbm(-40.0)
            .device_serial("CHAIN123".to_string())
            .force_native_sdk();

        assert_eq!(config.center_frequency_hz, 1e9);
        assert_eq!(config.sample_rate_hz, 10e6);
        assert_eq!(config.reference_level_dbm, -40.0);
        assert_eq!(config.device_serial, Some("CHAIN123".to_string()));
        assert_eq!(config.force_source_type, Some(SourceType::NativeSdk));
    }

    #[test]
    fn test_builder_immutable_vs_mutable() {
        // Test builder pattern both mutable and return-based approaches
        let mut builder = SpectranSourceBuilder::new();
        builder.center_frequency_hz(2.4e9);
        builder.sample_rate_hz(20e6);

        assert_eq!(builder.config.center_frequency_hz, 2.4e9);
        assert_eq!(builder.config.sample_rate_hz, 20e6);

        // Test chaining
        let mut builder2 = SpectranSourceBuilder::new();
        builder2.center_frequency_hz(915e6);
        assert_eq!(builder2.config.center_frequency_hz, 915e6);
    }

    #[test]
    fn test_pathbuf_file_source() {
        // Test PathBuf compatibility for file sources
        let path = PathBuf::from("/tmp/test.rtsa");
        let mut builder = SpectranSourceBuilder::new();
        builder.file_source(&path);

        assert_eq!(builder.config.file_path, Some("/tmp/test.rtsa".to_string()));

        // Test with SpectranConfig::from_file
        let config = SpectranConfig::from_file(&path);
        assert_eq!(config.file_path, Some("/tmp/test.rtsa".to_string()));
    }

    #[test]
    fn test_source_type_priority_logic() {
        // Test the documented priority logic in configuration

        // Priority 1: File source
        let file_config = SpectranConfig::from_file("/test.rtsa");
        assert_eq!(file_config.force_source_type, Some(SourceType::File));

        // Priority 2: HTTP source
        let http_config = SpectranConfig::from_http("http://localhost:54664");
        assert_eq!(http_config.force_source_type, Some(SourceType::Http));

        // Priority 3: Native SDK (manual force)
        let sdk_config = SpectranConfig::default().force_native_sdk();
        assert_eq!(sdk_config.force_source_type, Some(SourceType::NativeSdk));
    }

    #[test]
    fn test_configuration_validation_boundaries() {
        // Test various frequency and power level boundaries
        let extreme_config = SpectranConfig::default()
            .center_frequency_hz(f64::MAX)
            .sample_rate_hz(f64::MIN)
            .reference_level_dbm(f64::INFINITY);

        assert_eq!(extreme_config.center_frequency_hz, f64::MAX);
        assert_eq!(extreme_config.sample_rate_hz, f64::MIN);
        assert!(extreme_config.reference_level_dbm.is_infinite());

        // Test NaN values
        let nan_config = SpectranConfig::default().center_frequency_hz(f64::NAN);
        assert!(nan_config.center_frequency_hz.is_nan());
    }

    #[test]
    fn test_clone_and_debug_traits() {
        // Test Clone and Debug trait implementations
        let original_config = SpectranConfig::from_http("http://test.com")
            .center_frequency_hz(2.4e9)
            .device_serial("TEST123".to_string());

        let cloned_config = original_config.clone();
        assert_eq!(original_config.http_base_url, cloned_config.http_base_url);
        assert_eq!(
            original_config.center_frequency_hz,
            cloned_config.center_frequency_hz
        );
        assert_eq!(original_config.device_serial, cloned_config.device_serial);

        // Test Debug formatting
        let debug_str = format!("{:?}", original_config);
        assert!(debug_str.contains("http://test.com"));
        assert!(debug_str.contains("TEST123"));
    }

    /// An HTTP-backed source fed by `chunk_rx`, for the read-assembly
    /// tests. Factored out because three of them build the same thing
    /// and a new field otherwise has to be added in every copy.
    fn http_test_source(chunk_rx: tokio::sync::mpsc::Receiver<HttpPacket>) -> SpectranSource {
        SpectranSource {
            config: SpectranConfig::default(),
            source_type: SourceType::Http,
            sample_buffer: VecDeque::new(),
            sample_buffer_freq_hz: 0.0,
            sample_buffer_rate_hz: 0.0,
            sample_buffer_after_gap: false,
            sample_clock: SampleClock::default(),
            last_read_first_sample_ns: None,
            last_read_frequency_hz: 0.0,
            last_read_sample_rate_hz: 0.0,
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            native_source: None,
            #[cfg(all(
                feature = "native-sdk",
                any(target_os = "windows", target_os = "linux"),
                target_pointer_width = "64"
            ))]
            dc_correction: Default::default(),
            http_auth: crate::http_endpoints::AuthMethod::None,
            listen_only: Arc::new(AtomicBool::new(false)),
            http_client: None,
            http_observed: None,
            http_rate_bits: None,
            http_tuning: None,
            http_queue_budget: None,
            file_source: None,
            http_receiver: Some(chunk_rx),
            http_task: None,
            pending_overrun: false,
            cumulative_drops: 0,
            last_timestamp_ns: 0,
            read_scratch: Vec::new(),
            read_scratch_rx2: Vec::new(),
        }
    }

    #[tokio::test]
    async fn queued_samples_keep_their_rate_and_reads_stop_at_rate_changes() {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let mut source = http_test_source(rx);
        // The producer has already seen 2 MS/s while 1 MS/s data is queued.
        source.http_rate_bits = Some(Arc::new(std::sync::atomic::AtomicU64::new(
            2e6_f64.to_bits(),
        )));
        tx.send((vec![Complex32::new(1.0, 0.0); 2], false, 0, 1, 915e6, 1e6))
            .await
            .unwrap();
        tx.send((vec![Complex32::new(2.0, 0.0); 3], false, 0, 2, 915e6, 2e6))
            .await
            .unwrap();
        drop(tx);
        let mut buffer = Vec::new();
        assert_eq!(source.read_samples(&mut buffer, 10).await.unwrap(), 2);
        assert_eq!(source.capture_sample_rate_hz(), 1e6);
        assert!(buffer.iter().all(|s| s.re == 1.0));
        buffer.clear();
        assert_eq!(source.read_samples(&mut buffer, 2).await.unwrap(), 2);
        assert_eq!(source.capture_sample_rate_hz(), 2e6);
        buffer.clear();
        assert_eq!(source.read_samples(&mut buffer, 10).await.unwrap(), 1);
        assert_eq!(source.capture_sample_rate_hz(), 2e6);
        assert_eq!(buffer[0].re, 2.0);
    }

    /// A rate the server did not declare is derived per packet from
    /// `samples / duration`, and wobbles in its low bits. That is jitter,
    /// not a retune, and must not end the read.
    #[tokio::test]
    async fn a_derived_rate_wobble_does_not_split_a_read() {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let mut source = http_test_source(rx);
        for (i, rate) in [1e6, 1.000_3e6, 0.999_8e6].into_iter().enumerate() {
            tx.send((
                vec![Complex32::new(1.0, 0.0); 2],
                false,
                0,
                i as i64,
                915e6,
                rate,
            ))
            .await
            .unwrap();
        }
        drop(tx);
        let mut buffer = Vec::new();
        assert_eq!(source.read_samples(&mut buffer, 6).await.unwrap(), 6);
        assert_eq!(source.capture_sample_rate_hz(), 1e6);
    }

    #[tokio::test]
    async fn read_timeout_is_a_budget_for_the_whole_block() {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let mut source = http_test_source(rx);
        source.config.read_timeout = Duration::from_millis(80);
        tx.send((vec![Complex32::new(1.0, 0.0)], false, 0, 1, 915e6, 1e6))
            .await
            .unwrap();
        let feeder = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(20)).await;
                if tx
                    .send((vec![Complex32::new(2.0, 0.0)], false, 0, 2, 915e6, 1e6))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        let mut buffer = Vec::new();
        let result = tokio::time::timeout(
            Duration::from_millis(400),
            source.read_samples(&mut buffer, 100),
        )
        .await;
        feeder.abort();
        let count = result
            .expect("each new packet restarted the timeout")
            .unwrap();
        assert!((1..100).contains(&count));
        assert_eq!(buffer.len(), count);
    }

    #[tokio::test]
    async fn file_setters_do_not_rewrite_recording_metadata() {
        let (_tx, rx) = tokio::sync::mpsc::channel(1);
        let mut source = http_test_source(rx);
        source.source_type = SourceType::File;
        let before = source.config.clone();
        source.set_center_frequency_hz(915e6).await.unwrap();
        source.set_sample_rate_hz(1e6).await.unwrap();
        source.set_reference_level_dbm(-10.0).await.unwrap();
        assert_eq!(
            source.config.center_frequency_hz,
            before.center_frequency_hz
        );
        assert_eq!(source.config.sample_rate_hz, before.sample_rate_hz);
        assert_eq!(
            source.config.reference_level_dbm,
            before.reference_level_dbm
        );
    }

    /// A gap must land on a read boundary, not inside a block.
    ///
    /// Assembly used to note a dropped chunk and keep concatenating, so
    /// one returned block held samples from both sides of the hole. The
    /// overrun flag said only "somewhere in this block", and a consumer
    /// that resets its filters once — before the block — still ran the
    /// discontinuity through them. A gap has a position, and the only
    /// position a consumer can act on is a boundary.
    #[tokio::test]
    async fn a_stream_gap_ends_the_block_it_precedes() {
        let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel(4);
        let mut source = http_test_source(chunk_rx);

        // Three chunks: two contiguous, then one flagged as following a
        // dropped chunk. All the same frequency, so only the gap can
        // split them.
        chunk_tx
            .send((vec![Complex32::new(1.0, 0.0)], false, 0, 1, 915e6, 1e6))
            .await
            .expect("channel open");
        chunk_tx
            .send((vec![Complex32::new(2.0, 0.0)], false, 0, 2, 915e6, 1e6))
            .await
            .expect("channel open");
        chunk_tx
            .send((vec![Complex32::new(3.0, 0.0)], true, 1, 3, 915e6, 1e6))
            .await
            .expect("channel open");
        drop(chunk_tx);

        // Asking for all three must stop at the gap.
        let mut buffer = Vec::new();
        let n = source
            .read_samples(&mut buffer, 3)
            .await
            .expect("first read succeeds");
        assert_eq!(n, 2, "read should stop before the post-gap chunk");
        assert!(
            !source.take_overrun(),
            "this block is contiguous — the gap is after it, not in it"
        );

        // The next read starts with the post-gap chunk and owns the flag.
        buffer.clear();
        let n = source
            .read_samples(&mut buffer, 3)
            .await
            .expect("second read succeeds");
        assert_eq!(n, 1);
        assert_eq!(buffer[0], Complex32::new(3.0, 0.0));
        assert!(
            source.take_overrun(),
            "the read that begins at the gap must report it"
        );
    }

    /// A gap on the very first chunk of a read has nothing before it to
    /// split from, so it is reported against that read directly.
    #[tokio::test]
    async fn a_gap_on_the_first_chunk_is_reported_immediately() {
        let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel(4);
        let mut source = http_test_source(chunk_rx);
        chunk_tx
            .send((vec![Complex32::new(9.0, 0.0)], true, 1, 1, 915e6, 1e6))
            .await
            .expect("channel open");
        drop(chunk_tx);

        let mut buffer = Vec::new();
        let n = source.read_samples(&mut buffer, 4).await.expect("reads");
        assert_eq!(n, 1);
        assert!(source.take_overrun(), "nothing preceded it to split from");
    }

    /// A read never spans a retune: samples captured before the device
    /// moved must not be handed back tagged with the new frequency.
    /// That mislabelling is what makes a sweep report a signal at a
    /// centre it was never received on.
    #[tokio::test]
    async fn a_read_stops_at_a_capture_frequency_boundary() {
        let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel(4);
        let mut source = http_test_source(chunk_rx);

        // Two chunks either side of a retune, queued before any read.
        chunk_tx
            .send((vec![Complex32::new(1.0, 0.0)], false, 0, 1, 915e6, 1e6))
            .await
            .expect("channel open");
        chunk_tx
            .send((vec![Complex32::new(2.0, 0.0)], false, 0, 2, 2_400e6, 1e6))
            .await
            .expect("channel open");
        drop(chunk_tx);

        // Asking for both must yield only the first: the second belongs
        // to a different capture frequency.
        let mut buffer = Vec::new();
        let n = source
            .read_samples(&mut buffer, 2)
            .await
            .expect("first read succeeds");
        assert_eq!(n, 1, "read must stop at the retune boundary");
        assert_eq!(source.capture_frequency_hz(), 915e6);

        // The stashed chunk comes back next, under its own frequency.
        buffer.clear();
        let n = source
            .read_samples(&mut buffer, 2)
            .await
            .expect("second read succeeds");
        assert_eq!(n, 1);
        assert_eq!(source.capture_frequency_hz(), 2_400e6);
    }

    #[tokio::test]
    async fn take_overrun_reflects_a_dropped_http_chunk() {
        // Regression test for overrun wiring: a chunk arriving from the
        // HTTP reader task flagged as dropped must surface via
        // `take_overrun()`, and clear after being read.
        //
        // It surfaces on the read that *begins* with that chunk, not on
        // one that merely contains it: a gap ends the block before it,
        // so a consumer resetting between reads resets in the right
        // place. See `a_stream_gap_ends_the_block_it_precedes`.
        let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel(4);
        let mut source = http_test_source(chunk_rx);

        assert!(!source.take_overrun(), "no chunk received yet");

        chunk_tx
            .send((
                vec![Complex32::new(1.0, 0.0)],
                false,
                0,
                123456789,
                915e6,
                1e6,
            ))
            .await
            .expect("channel open");
        chunk_tx
            .send((
                vec![Complex32::new(2.0, 0.0)],
                true,
                1,
                123456790,
                915e6,
                1e6,
            ))
            .await
            .expect("channel open");
        drop(chunk_tx);

        let mut buffer = Vec::new();
        let n = source
            .read_samples(&mut buffer, 2)
            .await
            .expect("first read succeeds");
        assert_eq!(n, 1, "the gap ends this block");
        assert!(
            !source.take_overrun(),
            "these samples are contiguous; the gap follows them"
        );

        buffer.clear();
        let n = source
            .read_samples(&mut buffer, 2)
            .await
            .expect("second read succeeds");
        assert_eq!(n, 1);
        assert!(
            source.take_overrun(),
            "a dropped chunk opened this read's block"
        );
        assert!(
            !source.take_overrun(),
            "take_overrun must clear the flag after reading it"
        );
    }

    const T0: i64 = 1_800_000_000_000_000_000;

    /// An HTTP source with `(samples, after a gap, start, center, rate)`
    /// packets queued and the stream then closed.
    async fn timed_source(packets: &[(usize, bool, i64, f64, f64)]) -> SpectranSource {
        let (tx, rx) = tokio::sync::mpsc::channel(packets.len());
        for &(samples, gap, ts_ns, freq_hz, rate_hz) in packets {
            let samples = vec![Complex32::new(1.0, 0.0); samples];
            tx.send((samples, gap, 0, ts_ns, freq_hz, rate_hz))
                .await
                .expect("channel open");
        }
        http_test_source(rx)
    }

    /// Read up to `max` samples; the count and the first sample's time.
    async fn timed_read(source: &mut SpectranSource, max: usize) -> (usize, Option<i64>) {
        let mut buffer = Vec::new();
        let count = source.read_samples(&mut buffer, max).await.expect("reads");
        (count, source.last_read_first_sample_ns())
    }

    #[tokio::test]
    async fn a_read_is_dated_from_the_leftover_it_begins_in() {
        // The second packet starts 2 us late: not contiguous.
        let mut source = timed_source(&[
            (10, false, T0, 915e6, 1e6),
            (10, false, T0 + 12_000, 915e6, 1e6),
            (10, false, T0 + 22_000, 915e6, 1e6),
        ])
        .await;
        assert_eq!(source.last_read_first_sample_ns(), None);
        assert_eq!(timed_read(&mut source, 4).await, (4, Some(T0)));
        assert_eq!(timed_read(&mut source, 4).await, (4, Some(T0 + 4_000)));
        // Two samples of the first packet and two of the second.
        assert_eq!(timed_read(&mut source, 4).await, (4, Some(T0 + 8_000)));
        assert_eq!(timed_read(&mut source, 4).await, (4, Some(T0 + 14_000)));
        // Spans into the third; the packet received last starts later.
        assert_eq!(timed_read(&mut source, 6).await, (6, Some(T0 + 18_000)));
        assert_eq!(source.last_timestamp_ns(), T0 + 22_000);
        assert_eq!(timed_read(&mut source, 20).await, (8, Some(T0 + 24_000)));
        // A read that fails returns nothing, so no time describes it.
        assert!(source.read_samples(&mut Vec::new(), 1).await.is_err());
        assert_eq!(source.last_read_first_sample_ns(), None);
    }

    #[tokio::test]
    async fn a_read_that_returns_no_samples_has_no_time() {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.send((vec![Complex32::new(1.0, 0.0); 10], false, 0, T0, 915e6, 1e6))
            .await
            .expect("channel open");
        let mut source = http_test_source(rx);
        let mut buffer = Vec::new();

        // Nothing asked for.
        assert_eq!(timed_read(&mut source, 4).await, (4, Some(T0)));
        assert_eq!(timed_read(&mut source, 0).await, (0, None));

        // A timeout: the stream is open and nothing more arrives.
        assert_eq!(timed_read(&mut source, 6).await, (6, Some(T0 + 4_000)));
        let timed_out = source
            .read_samples_deadline(&mut buffer, 1, Duration::from_millis(1))
            .await;
        assert!(matches!(timed_out, Err(Error::Io(_))), "{timed_out:?}");
        assert_eq!(source.last_read_first_sample_ns(), None);

        // A dual read, which HTTP refuses.
        source.last_read_first_sample_ns = Some(T0);
        let (mut rx1, mut rx2) = (Vec::new(), Vec::new());
        assert!(
            source
                .read_samples_dual(&mut rx1, &mut rx2, 1)
                .await
                .is_err()
        );
        assert_eq!(source.last_read_first_sample_ns(), None);
        source.last_read_first_sample_ns = Some(T0);
        assert!(
            source
                .read_samples_dual_deadline(&mut rx1, &mut rx2, 1, Duration::ZERO)
                .await
                .is_err()
        );
        assert_eq!(source.last_read_first_sample_ns(), None);
        drop(tx);
    }

    #[tokio::test]
    async fn a_stop_or_a_reconnect_forgets_the_reads_time() {
        let mut source = timed_source(&[(4, false, T0, 915e6, 1e6)]).await;
        assert_eq!(timed_read(&mut source, 4).await, (4, Some(T0)));
        source.stop_streaming().await.expect("stops");
        assert_eq!(source.last_read_first_sample_ns(), None);

        // No reader task, so a start reconnects. The address is refused
        // before anything is sent.
        let mut source = timed_source(&[(4, false, T0, 915e6, 1e6)]).await;
        assert_eq!(timed_read(&mut source, 4).await, (4, Some(T0)));
        source.config.http_base_url = Some("not a url".to_string());
        assert!(source.start_streaming().await.is_err());
        assert_eq!(source.last_read_first_sample_ns(), None);
    }

    #[tokio::test]
    async fn a_packet_stashed_after_a_gap_or_retune_keeps_its_time() {
        let mut source = timed_source(&[
            (4, false, T0, 915e6, 1e6),
            (4, true, T0 + 1_000_000, 915e6, 1e6),
            // A rate change, then a frequency change.
            (4, false, T0 + 2_000_000, 915e6, 2e6),
            (4, false, T0 + 3_000_000, 2_400e6, 2e6),
        ])
        .await;
        assert_eq!(timed_read(&mut source, 100).await, (4, Some(T0)));
        assert_eq!(timed_read(&mut source, 3).await, (3, Some(T0 + 1_000_000)));
        assert!(source.take_overrun());
        assert_eq!(
            timed_read(&mut source, 100).await,
            (1, Some(T0 + 1_003_000))
        );
        assert_eq!(timed_read(&mut source, 1).await, (1, Some(T0 + 2_000_000)));
        assert_eq!(
            timed_read(&mut source, 100).await,
            (3, Some(T0 + 2_000_500))
        );
        assert_eq!(
            timed_read(&mut source, 100).await,
            (4, Some(T0 + 3_000_000))
        );
    }

    #[tokio::test]
    async fn a_sample_from_an_untimed_packet_has_no_time() {
        let mut source =
            timed_source(&[(4, false, 0, 915e6, 1e6), (4, false, T0, 915e6, 1e6)]).await;
        assert_eq!(timed_read(&mut source, 2).await, (2, None));
        // Begins untimed and runs into a timed packet.
        assert_eq!(timed_read(&mut source, 4).await, (4, None));
        assert_eq!(timed_read(&mut source, 4).await, (2, Some(T0 + 2_000)));
    }

    #[tokio::test]
    async fn extreme_read_timeout_does_not_panic_instant_addition() {
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        let mut source = http_test_source(rx);
        tx.send((vec![Complex32::new(1.0, -1.0)], false, 0, 1, 915e6, 1e6))
            .await
            .unwrap();
        drop(tx);
        let mut buffer = Vec::new();
        let n = source
            .read_samples_deadline(&mut buffer, 4, Duration::MAX)
            .await
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn http_wideband_v6_sample_rate_passes_validation() {
        validate_iq_mode(122.88e6, MAX_HTTP_RECEIVER_CLOCK_HZ)
            .expect("122.88 MS/s wideband V6 rate must pass HTTP IQ validation");
        validate_iq_mode(245.76e6, MAX_HTTP_RECEIVER_CLOCK_HZ)
            .expect("245.76 MS/s wideband V6 PLUS rate must pass HTTP IQ validation");
        assert!(validate_iq_mode(400e6, MAX_HTTP_RECEIVER_CLOCK_HZ).is_err());
    }

    #[tokio::test]
    async fn listen_only_http_source_refuses_runtime_writes() {
        let (_tx, rx) = tokio::sync::mpsc::channel(1);
        let mut source = http_test_source(rx);
        source.set_listen_only(true);
        assert!(source.is_listen_only());
        assert!(source.set_center_frequency_hz(915e6).await.is_err());
        assert!(source.set_sample_rate_hz(10e6).await.is_err());
        assert!(source.set_reference_level_dbm(-30.0).await.is_err());
        assert!(source.set_clock_source("Oscillator").await.is_err());
        assert!(source.set_gps_mode("Time").await.is_err());
    }

    /// Opening a device through the SDK writes its tuning, so a caller
    /// asking for a passive attachment must hear that it cannot have one
    /// there, before anything is opened.
    #[tokio::test]
    async fn listen_only_with_a_forced_native_sdk_is_a_config_error() {
        let config = SpectranConfig::default().force_native_sdk();
        match SpectranSource::new_with_options(
            config,
            crate::http_endpoints::AuthMethod::None,
            true,
        )
        .await
        {
            Err(Error::Config(message)) => assert!(
                message.contains("listen_only"),
                "the error must name the conflicting option: {message}"
            ),
            Err(other) => panic!("expected a configuration error, got {other:?}"),
            Ok(_) => panic!("listen_only must not open a native SDK source"),
        }
    }

    /// With no URL or file, detection would take an installed SDK — the
    /// one backend that cannot attach passively. `listen_only` keeps it
    /// on HTTP.
    #[tokio::test]
    async fn listen_only_auto_detection_prefers_http() {
        let (_tx, rx) = tokio::sync::mpsc::channel(1);
        let mut source = http_test_source(rx);
        source.set_listen_only(true);
        assert_eq!(
            source.detect_best_source_type().await.unwrap(),
            SourceType::Http
        );
    }

    /// An HTTP source whose control writes go to `server`, with `applied`
    /// as the tuning its reader task would restore.
    fn http_source_writing_to(
        server: &wiremock::MockServer,
        applied: Option<CaptureTuning>,
    ) -> (SpectranSource, SharedTuning) {
        let (_tx, rx) = tokio::sync::mpsc::channel(1);
        let mut source = http_test_source(rx);
        source.config.center_frequency_hz = 100e6;
        source.config.sample_rate_hz = 10e6;
        source.config.reference_level_dbm = -20.0;
        source.http_client = Some(
            HttpEndpointsClient::new(server.uri(), crate::http_endpoints::AuthMethod::None)
                .unwrap(),
        );
        let shared: SharedTuning = Arc::new(tokio::sync::Mutex::new(applied));
        source.http_tuning = Some(shared.clone());
        (source, shared)
    }

    async fn mount_control(server: &wiremock::MockServer, status: u16) {
        use wiremock::matchers::{method, path};
        wiremock::Mock::given(method("PUT"))
            .and(path("/control"))
            .respond_with(
                wiremock::ResponseTemplate::new(status).set_body_json(serde_json::json!({})),
            )
            .mount(server)
            .await;
    }

    /// A retune the server refused must not become what the next reconnect
    /// applies. Were the intent published before the PUT and not taken
    /// back, the reader task would later tune the device to a frequency
    /// the caller was told was not set — while `config` says otherwise.
    #[tokio::test]
    async fn a_failed_retune_leaves_the_reconnect_tuning_alone() {
        let server = wiremock::MockServer::start().await;
        mount_control(&server, 500).await;
        let before = CaptureTuning {
            center_frequency_hz: 100e6,
            sample_rate_hz: 10e6,
            reference_level_dbm: -20.0,
        };
        let (mut source, shared) = http_source_writing_to(&server, Some(before));

        assert!(source.set_center_frequency_hz(915e6).await.is_err());
        assert!(source.set_sample_rate_hz(20e6).await.is_err());
        assert!(source.set_reference_level_dbm(-35.0).await.is_err());

        let after = shared.lock().await.expect("still armed");
        assert_eq!(after.center_frequency_hz, 100e6);
        assert_eq!(after.sample_rate_hz, 10e6);
        assert_eq!(after.reference_level_dbm, -20.0);
        assert_eq!(source.config.center_frequency_hz, 100e6);
        assert_eq!(source.config.sample_rate_hz, 10e6);
        assert_eq!(source.config.reference_level_dbm, -20.0);
    }

    /// A source that started listening only has applied nothing, so nothing
    /// is armed for a reconnect — until a setter's write succeeds, and then
    /// it is the whole tuple that write carried.
    #[tokio::test]
    async fn a_successful_retune_is_what_a_reconnect_restores() {
        let server = wiremock::MockServer::start().await;
        mount_control(&server, 200).await;
        let (mut source, shared) = http_source_writing_to(&server, None);
        assert!(shared.lock().await.is_none());

        source.set_reference_level_dbm(-35.0).await.unwrap();
        let applied = shared.lock().await.expect("armed by the write");
        assert_eq!(applied.center_frequency_hz, 100e6);
        assert_eq!(applied.sample_rate_hz, 10e6);
        assert_eq!(applied.reference_level_dbm, -35.0);

        source.set_center_frequency_hz(915e6).await.unwrap();
        let applied = shared.lock().await.expect("armed");
        assert_eq!(applied.center_frequency_hz, 915e6);
        assert_eq!(applied.reference_level_dbm, -35.0);
        assert_eq!(source.config.center_frequency_hz, 915e6);
    }

    #[test]
    fn a_packet_costs_its_samples_within_the_budget() {
        assert_eq!(queue_cost(0), 1, "an empty packet still takes a slot");
        assert_eq!(queue_cost(49_152), 49_152);
        assert_eq!(
            queue_cost(usize::MAX),
            HTTP_QUEUE_SAMPLES as u32,
            "one packet can always be queued"
        );
    }

    /// A read gives back the queue allowance of each packet it takes.
    #[tokio::test]
    async fn a_read_returns_its_packets_queue_allowance() {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let mut source = http_test_source(rx);
        let budget = Arc::new(tokio::sync::Semaphore::new(0));
        source.http_queue_budget = Some(budget.clone());
        tx.send((vec![Complex32::new(1.0, 0.0); 3], false, 0, 1, 915e6, 1e6))
            .await
            .unwrap();
        let mut buffer = Vec::new();
        assert_eq!(source.read_samples(&mut buffer, 3).await.unwrap(), 3);
        assert_eq!(budget.available_permits(), 3);
    }

    /// The reader task queues samples only within its allowance, however
    /// many packet slots the channel still has: packet count alone bounds
    /// nothing when the server chooses the packet size.
    #[tokio::test]
    async fn the_reader_task_queues_within_its_sample_allowance() {
        let client = HttpEndpointsClient::new(
            "http://localhost:54664".to_string(),
            crate::http_endpoints::AuthMethod::None,
        )
        .unwrap();
        let mut engine = HttpStreamEngine::new(EngineOptions {
            stream_client: client.clone(),
            control_client: client,
            params: HttpEndpointsClient::stream_params()
                .format(crate::http_streaming::StreamFormat::Int16)
                .build(),
            listen_only: Arc::new(AtomicBool::new(false)),
            reconnect: ReconnectPolicy {
                attempts: Some(0),
                ..RECONNECT
            },
            retune_on_reconnect: None,
            streaming_control: false,
        })
        .unwrap();
        let mut wire = wire_iq_packet(100.000, 100.001, 2);
        wire.extend(wire_iq_packet(100.001, 100.002, 3));
        wire.extend(wire_iq_packet(100.002, 100.003, 4));
        let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel(4);
        chunk_tx.try_send(bytes::Bytes::from(wire)).unwrap();
        drop(chunk_tx);
        engine.attach(chunk_rx);

        // Room for the first two packets (2 + 3 samples), not the third.
        let budget = Arc::new(tokio::sync::Semaphore::new(5));
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let task = tokio::spawn(forward_http_stream(
            engine,
            tx,
            Arc::new(Mutex::new(ObservedStream::default())),
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            budget.clone(),
        ));
        assert_eq!(rx.recv().await.unwrap().0.len(), 2);
        assert_eq!(rx.recv().await.unwrap().0.len(), 3);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), rx.recv())
                .await
                .is_err(),
            "eight slots are free, but the sample allowance is spent"
        );
        // The reads took those five samples.
        budget.add_permits(5);
        let third = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("room again");
        assert_eq!(third.unwrap().0.len(), 4);
        task.await.unwrap();
    }

    /// One int16 IQ packet as the wire carries it.
    fn wire_iq_packet(start: f64, end: f64, pairs: usize) -> Vec<u8> {
        let mut out = format!(
            r#"{{"startTime":{start},"endTime":{end},"startFrequency":95e6,"endFrequency":105e6,"sampleFrequency":15360000,"samples":{pairs},"unit":"volt","payload":"iq","minPower":-120,"maxPower":0,"sampleSize":2}}"#
        )
        .into_bytes();
        out.extend_from_slice(&[0x0A, 0x1E]);
        out.extend(std::iter::repeat_n(0u8, pairs * 4));
        out
    }

    /// The reader task flags the packet after each break the engine
    /// reports — a lost packet, a server gap — except before the first
    /// packet it delivers, which nothing precedes. A lost packet costs only
    /// itself: its neighbours in the same chunk are delivered.
    #[tokio::test]
    async fn the_reader_task_flags_the_packet_after_each_break() {
        let client = HttpEndpointsClient::new(
            "http://localhost:54664".into(),
            crate::http_endpoints::AuthMethod::None,
        )
        .unwrap();
        let mut engine = HttpStreamEngine::new(EngineOptions {
            stream_client: client.clone(),
            control_client: client,
            params: HttpEndpointsClient::stream_params()
                .format(crate::http_streaming::StreamFormat::Int16)
                .build(),
            listen_only: Arc::new(AtomicBool::new(false)),
            // Nothing to reconnect to: the task ends with the chunks.
            reconnect: ReconnectPolicy {
                attempts: Some(0),
                ..RECONNECT
            },
            retune_on_reconnect: None,
            streaming_control: false,
        })
        .unwrap();
        let lost = format!(
            r#"{{"startTime":0,"endTime":0,"startFrequency":95e6,"endFrequency":105e6,"sampleFrequency":15360000,"samples":{},"unit":"volt","payload":"iq","minPower":-120,"maxPower":0,"sampleSize":2}}"#,
            u64::MAX
        )
        .into_bytes();
        let mut first = lost.clone();
        first.extend_from_slice(&[0x0A, 0x1E]);
        first.extend(wire_iq_packet(100.000, 100.001, 2));
        first.extend(lost);
        first.extend_from_slice(&[0x0A, 0x1E]);
        first.extend(wire_iq_packet(100.002, 100.003, 3));
        // 100 ms the server never sent.
        let second = wire_iq_packet(100.103, 100.104, 4);
        let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel(4);
        chunk_tx.try_send(bytes::Bytes::from(first)).unwrap();
        chunk_tx.try_send(bytes::Bytes::from(second)).unwrap();
        drop(chunk_tx);
        engine.attach(chunk_rx);

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        forward_http_stream(
            engine,
            tx,
            Arc::new(Mutex::new(ObservedStream::default())),
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(tokio::sync::Semaphore::new(HTTP_QUEUE_SAMPLES)),
        )
        .await;
        let mut delivered = Vec::new();
        while let Ok((samples, after_break, drops, _, center_hz, rate_hz)) = rx.try_recv() {
            assert_eq!((center_hz, rate_hz), (100e6, 15_360_000.0));
            delivered.push((samples.len(), after_break, drops));
        }
        assert_eq!(
            delivered,
            [(2, false, 0), (3, true, 0), (4, true, 1)],
            "nothing precedes the first packet; the lost one is a break, not a server gap",
        );
    }

    /// A read whose samples carry no valid centre reports 0.0, not the
    /// frequency of the read before it.
    #[tokio::test]
    async fn a_read_without_a_valid_centre_does_not_keep_the_last_label() {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let mut source = http_test_source(rx);
        tx.send((vec![Complex32::new(1.0, 0.0)], false, 0, 1, 915e6, 1e6))
            .await
            .unwrap();
        let mut buffer = Vec::new();
        assert_eq!(source.read_samples(&mut buffer, 1).await.unwrap(), 1);
        assert_eq!(source.capture_frequency_hz(), 915e6);

        tx.send((vec![Complex32::new(2.0, 0.0)], false, 0, 2, 0.0, 1e6))
            .await
            .unwrap();
        buffer.clear();
        assert_eq!(source.read_samples(&mut buffer, 1).await.unwrap(), 1);
        assert_eq!(source.capture_frequency_hz(), 0.0);
    }
}
