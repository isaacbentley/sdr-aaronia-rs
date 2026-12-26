//! Advanced HTTP Streaming Formats
//!
//! This module implements the complete RTSA HTTP streaming specification including
//! multi-format data support, persistent connections, and proper protocol parsing.

use crate::{Error, Result};
use bytes::Bytes;
use half::f16;
use num_complex::Complex32;
use serde::{Deserialize, Serialize};
use std::time::Instant;

/// The two packet-header terminators the wire uses — see
/// [`scan_packet_header`] for the framing they define. Crate-visible so
/// tests that hand-build wire packets spell the framing in its own terms.
pub(crate) const ASCII_RECORD_SEPARATOR: u8 = 30;
pub(crate) const ASCII_LINE_FEED: u8 = 10;
/// Full-scale int16 encode multiplier assumed when neither the packet
/// metadata nor the `?scale=N` query supplied one: `int16 = value * 32768`,
/// decoded as `value = raw / 32768`.
const DEFAULT_INT16_ENCODE_SCALE: f64 = 32768.0;

/// Relative change in the device-reported sample rate that counts as a
/// real retune rather than jitter.
///
/// The device's rate ladder steps in powers of two, so a genuine retune
/// always clears this band by a wide margin, while a rate inferred from
/// `samples / duration` wobbles well inside it. Shared by the
/// HTTP source's link-budget restart, its `current_sample_rate` adoption
/// hysteresis and its retune detection, and by the unified source's
/// read boundary — all the same question: has the device actually moved?
#[cfg(any(feature = "file", feature = "futuresdr"))]
pub(crate) const RATE_CHANGE_BAND: f64 = 0.1;

/// Whether `current` differs from `previous` by more than
/// [`RATE_CHANGE_BAND`] — the one spelling of "the device has retuned",
/// shared by every rate tracker in the crate. `previous` must be positive.
#[cfg(any(feature = "file", feature = "futuresdr"))]
pub(crate) fn rate_moved(previous: f64, current: f64) -> bool {
    (current - previous).abs() / previous > RATE_CHANGE_BAND
}

#[derive(Debug, Default, Clone)]
struct StatsCounters {
    packets_parsed: u64,
    bytes_processed: u64,
    samples_decoded: u64,
    parse_errors: u64,
}

/// Performance statistics for HTTP streaming.
#[derive(Debug, Clone, Default)]
pub struct StreamingPerformanceStats {
    pub packets_parsed: u64,
    pub bytes_processed: u64,
    pub samples_decoded: u64,
    pub parse_errors: u64,
    pub samples_per_second: f64,
    pub bytes_per_second: f64,
    pub packet_rate: f64,
}

/// Supported streaming data formats from RTSA specification
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StreamFormat {
    /// Pure JSON format (human readable, slower)
    Json,
    /// 16-bit signed integers with scale factor
    Int16,
    /// IEEE 754-2008 half precision (5 exp + 10 mantissa bits)
    Float16,
    /// Full 32-bit floating point
    Float32,
}

impl StreamFormat {
    /// The capture default: what [`crate::http_source::HttpSourceBuilder`]
    /// streams when no format is chosen, what `StreamStats::default`
    /// reports, and what the link-budget convenience helpers assume
    /// ([`crate::link_budget::DEFAULT_LINK_FORMAT`]). One definition, so
    /// those three cannot drift apart — if this ever changes, every
    /// derived byte-rate figure moves with it.
    ///
    /// Distinct from [`crate::http_endpoints::StreamParamsBuilder`]'s
    /// Float32 default, which serves the lossless direct-streaming path.
    pub const CAPTURE_DEFAULT: StreamFormat = StreamFormat::Int16;

    /// Bytes one IQ sample occupies on the wire in this format, or
    /// `None` when the format has no fixed size per sample.
    ///
    /// This is the constant the whole link budget turns on: at 4 bytes a
    /// sample a 30.72 MS/s stream is 123 MB/s, which is past what a
    /// gigabit path delivers, and the server drops what it cannot send.
    /// [`crate::link_budget`] multiplies by it in one direction and
    /// divides by it in the other; `calculate_binary_size` uses it to
    /// find where a packet's payload ends. Those must agree, so there is
    /// one definition.
    ///
    /// A *scalar* payload (spectra, histogram, categories) carries one
    /// value where IQ carries a pair, so it uses half this figure.
    ///
    /// [`Self::Json`] is `None`: its samples are ASCII decimal and have
    /// no fixed width, so "how many bytes is a sample" has no answer —
    /// and the type makes every caller handle that, instead of a `0`
    /// sentinel that a multiplication would silently read as "free".
    pub fn iq_bytes_per_sample(&self) -> Option<usize> {
        match self {
            Self::Int16 => Some(4),   // 2 bytes I + 2 bytes Q
            Self::Float16 => Some(4), // 2 bytes I + 2 bytes Q
            Self::Float32 => Some(8), // 4 bytes I + 4 bytes Q
            Self::Json => None,       // No binary data
        }
    }

    /// Wire-format name used in the `?format=` query parameter.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Int16 => "int16",
            Self::Float16 => "float16",
            Self::Float32 => "float32",
        }
    }

    /// Backwards-compatible alias for `<Self as FromStr>::from_str`.
    ///
    /// A `pub fn from_str(&str) -> Result<Self>` inherent method
    /// existed here long before the canonical `FromStr` impl below
    /// did; this delegate keeps every existing call site
    /// (`StreamFormat::from_str("json")`, both in this crate's tests
    /// and downstream) compiling unchanged. Callers that prefer the
    /// idiomatic `"json".parse::<StreamFormat>()` route through the
    /// trait.
    ///
    /// `clippy::should_implement_trait` fires here because the
    /// signature collides with `FromStr::from_str` — the underlying
    /// concern (no trait, only an inherent method with this name) was
    /// already addressed by the `impl FromStr` below in v0.4.9 / A29.
    /// The allow is preserved to keep this no-op alias intentional
    /// rather than accidental.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Result<Self> {
        <Self as std::str::FromStr>::from_str(s)
    }
}

impl std::str::FromStr for StreamFormat {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "json" => Ok(Self::Json),
            "int16" => Ok(Self::Int16),
            "float16" => Ok(Self::Float16),
            "float32" => Ok(Self::Float32),
            _ => Err(Error::Protocol(format!("Unsupported stream format: {}", s))),
        }
    }
}

/// Data payload types supported by RTSA streaming
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum PayloadType {
    /// IQ sample data
    Iq,
    /// Spectrum analysis data
    Spectra,
    /// Histogram data
    Histogram,
    /// Channel power/category data
    Categories,
}

/// Antenna specification for directional measurements.
///
/// Real RTSA HTTP servers omit fields they have no data for — a
/// SpectranV6 HTTP-server mission emits `"antenna":{"name":""}` with no
/// position at all. Every field therefore defaults; requiring them made
/// packet-metadata deserialization fail on every packet from real
/// hardware, which stalled the stream parser in an endless resync.
///
/// Position/orientation fields are `Option` so "not reported" is
/// distinguishable from a genuine 0.0 (which for lat/lon is a real
/// place).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AntennaSpec {
    pub name: String,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub azimuth: Option<f64>,
    pub declination: Option<f64>,
}

/// Category specification for channel power measurements
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CategorySpec {
    pub name: String,
    pub start_frequency: f64,
    pub end_frequency: f64,
}

/// Deserializer for the `samples` field of [`PacketMetadata`].
///
/// The HTTP stream wire format uses the same `samples` JSON key with
/// two different meanings depending on the stream format:
///
/// * Binary streams (Int16 / Float16 / Float32) put the IQ-pair count
///   here as a JSON number.
/// * JSON streams put the array of sample values here instead, with
///   the pair count implicit in `array.len() / 2` for IQ payloads.
///
/// This helper accepts either form and stores a `u64` count in
/// `PacketMetadata.samples`. For the array form, the stored value is
/// the raw element count — `parse_json_chunk` later overwrites it with
/// the decoded `Complex32` count so downstream stats see the
/// IQ-pair-aware number.
fn deserialize_samples_count<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{Error, SeqAccess, Visitor};
    use std::fmt;

    struct SamplesVisitor;

    impl<'de> Visitor<'de> for SamplesVisitor {
        type Value = u64;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            write!(
                f,
                "either a non-negative integer (count form) or an array (JSON-stream value form)"
            )
        }

        fn visit_u64<E>(self, v: u64) -> Result<u64, E> {
            Ok(v)
        }

        fn visit_i64<E: Error>(self, v: i64) -> Result<u64, E> {
            u64::try_from(v).map_err(|_| E::custom(format!("negative samples count: {v}")))
        }

        fn visit_f64<E: Error>(self, v: f64) -> Result<u64, E> {
            if v.is_finite() && v >= 0.0 && v <= u64::MAX as f64 {
                Ok(v as u64)
            } else {
                Err(E::custom(format!(
                    "samples count is not a non-negative finite number: {v}"
                )))
            }
        }

        fn visit_seq<S>(self, mut seq: S) -> Result<u64, S::Error>
        where
            S: SeqAccess<'de>,
        {
            let mut n: u64 = 0;
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                n = n.saturating_add(1);
            }
            Ok(n)
        }
    }

    deserializer.deserialize_any(SamplesVisitor)
}

/// Complete packet metadata from RTSA HTTP stream
/// Enhanced to capture all real-time streaming parameters
/// **Do not rename these fields.** `rename_all = "camelCase"` derives every
/// JSON key from the Rust field name, so a rename silently moves the wire.
/// On an `Option` field it is quieter still: an unrecognised key
/// deserialises to `None` rather than failing, so the value simply goes
/// missing. The keys are documented in `docs/HTTPSPEC.md` and pinned by
/// `tests/wire_contract.rs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PacketMetadata {
    /// Start time in seconds since Unix epoch
    pub start_time: f64,
    /// End time in seconds since Unix epoch
    pub end_time: f64,
    /// Start time as day offset (seconds from day start)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_time_day: Option<f64>,
    /// End time as day offset (seconds from day start)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_time_day: Option<f64>,
    /// Start of frequency range in Hz
    pub start_frequency: f64,
    /// End of frequency range in Hz
    pub end_frequency: f64,
    /// Sample frequency/rate in Hz
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_frequency: Option<f64>,
    /// Number of IQ sample pairs in this packet.
    ///
    /// On the wire this field can arrive as either a JSON number (binary
    /// streams) or a JSON array of values (JSON streams). The custom
    /// deserializer collapses both forms to a `u64` count; for JSON
    /// streams, `parse_json_chunk` overwrites the value post-parse with
    /// the actual `Complex32` count after decoding.
    #[serde(deserialize_with = "deserialize_samples_count")]
    pub samples: u64,
    /// Unit of sample values (volt, dbm, generic, percentage)
    pub unit: String,
    /// Type of data payload
    pub payload: PayloadType,
    /// Minimum power level
    pub min_power: i32,
    /// Maximum power level
    pub max_power: i32,
    /// Number of sample sets per sample (e.g. histogram bins)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_depth: Option<u32>,
    /// Number of components per sample (2 for IQ)
    pub sample_size: u32,
    /// Scale factor for data conversion
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
    /// Antenna specification
    #[serde(skip_serializing_if = "Option::is_none")]
    pub antenna: Option<AntennaSpec>,
    /// Category specifications for channel data
    #[serde(skip_serializing_if = "Option::is_none")]
    pub categories: Option<Vec<CategorySpec>>,
    /// Compression factor for spectrum data (0 = uncompressed)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compression: Option<u32>,
}

/// Real-time SDR configuration derived from streaming metadata
#[derive(Debug, Clone, PartialEq)]
pub struct StreamingSdrConfig {
    /// Current center frequency in Hz
    pub center_frequency_hz: f64,
    /// Total bandwidth being captured in Hz
    pub bandwidth_hz: f64,
    /// Sample rate in Hz
    pub sample_rate_hz: f64,
    /// Current reference level range
    pub power_range: (i32, i32), // (min, max)
    /// Physical unit of measurements
    pub unit: String,
    /// Data format being streamed
    pub data_format: String,
    /// Antenna configuration
    pub antenna_name: String,
    /// Packet timing statistics
    pub packet_duration_ms: f64,
    /// Samples per packet
    pub samples_per_packet: u64,
}

/// `coarse_ns` with its time of day replaced by `day_s`, seconds since UTC
/// midnight, where the two agree within the coarse time's own resolution.
///
/// A live SpectranV6 header states both: `"startTime":1783032873.309269`,
/// printed to the microsecond, and `"startTimeDay":82473.309268706`, the same
/// instant's time of day with nanosecond digits. The vendor's own example
/// shows an integer there (`17372`), so the finer value is used only where it
/// is the coarse one's time of day: within [`DAY_TIME_AGREES_NS`], on the
/// coarse time's own day or a neighboring one (a time printed to the
/// microsecond can round across midnight). A whole number is never used: it
/// adds no digits to the coarse time, and one that is a day number (that
/// example) can lie this close to the time of day once a day.
fn refined_by_time_of_day(coarse_ns: i64, day_s: Option<f64>) -> Option<i64> {
    const DAY_NS: i64 = 86_400_000_000_000;
    // One second past the day's length, for a leap second.
    let day_s = day_s.filter(|s| (0.0..86_401.0).contains(s) && s.fract() != 0.0)?;
    // At most 8.64e13: a whole number of nanoseconds that an `f64` holds exactly.
    let of_day_ns = (day_s * 1e9).round() as i64;
    let midnight_ns = coarse_ns.div_euclid(DAY_NS).checked_mul(DAY_NS)?;
    [0, -DAY_NS, DAY_NS]
        .into_iter()
        .filter_map(|shift| midnight_ns.checked_add(shift)?.checked_add(of_day_ns))
        .find(|fine_ns| (fine_ns - coarse_ns).abs() <= DAY_TIME_AGREES_NS)
}

/// How far a time of day may lie from the time it refines: the microsecond
/// that `startTime` is printed to, rounded either way or cut, and the
/// ~0.24 µs an `f64` resolves at a Unix-epoch magnitude.
const DAY_TIME_AGREES_NS: i64 = 2_500;

impl PacketMetadata {
    /// The packet's start, nanoseconds since the Unix epoch, at the finest
    /// resolution the header states: `startTime`, refined by `startTimeDay`
    /// where that is the same instant's time of day with a fraction
    /// (nanosecond digits on live SpectranV6 hardware). `None` where
    /// `startTime` is not a representable time.
    ///
    /// Resolution is not accuracy: it is the device's clock as the stream
    /// states it.
    pub fn start_time_ns(&self) -> Option<i64> {
        let coarse_ns = crate::utils::epoch_seconds_to_nanos(self.start_time)?;
        Some(refined_by_time_of_day(coarse_ns, self.start_time_day).unwrap_or(coarse_ns))
    }

    /// The rate this packet reports, in Hz: `sampleFrequency` when the
    /// header carries it, else `samples / duration`, else `0.0`.
    ///
    /// The fallback is only a *sample* rate for an IQ packet. A spectra
    /// or histogram header counts frames in `samples`, so there it is a
    /// frame rate — orders of magnitude below the IQ rate — and a
    /// consumer wanting the device's IQ rate must check `payload` first.
    /// The zero-duration guard keeps a degenerate status header (equal
    /// start and end times) from producing Inf/NaN.
    pub fn sample_rate_hz(&self) -> f64 {
        let duration = self.end_time - self.start_time;
        let rate = self
            .sample_frequency
            .unwrap_or(if duration.is_finite() && duration > 0.0 {
                self.samples as f64 / duration
            } else {
                0.0
            });
        if rate.is_finite() && rate > 0.0 {
            rate
        } else {
            0.0
        }
    }
}

impl StreamingSdrConfig {
    /// Create SDR config from packet metadata
    pub fn from_metadata(metadata: &PacketMetadata) -> Self {
        let raw_center = (metadata.start_frequency + metadata.end_frequency) / 2.0;
        let center_frequency_hz = if raw_center.is_finite() {
            raw_center
        } else {
            0.0
        };
        let raw_bw = metadata.end_frequency - metadata.start_frequency;
        let bandwidth_hz = if raw_bw.is_finite() && raw_bw >= 0.0 {
            raw_bw
        } else {
            0.0
        };
        let duration = metadata.end_time - metadata.start_time;
        let raw_duration_ms = duration * 1000.0;
        let duration_ms = if raw_duration_ms.is_finite() {
            raw_duration_ms
        } else {
            0.0
        };
        let sample_rate_hz = metadata.sample_rate_hz();
        let antenna_name = metadata
            .antenna
            .as_ref()
            .map(|a| a.name.clone())
            .unwrap_or_else(|| "Unknown".to_string());

        Self {
            center_frequency_hz,
            bandwidth_hz,
            sample_rate_hz,
            power_range: (metadata.min_power, metadata.max_power),
            unit: metadata.unit.clone(),
            data_format: format!("{:?}", metadata.payload),
            antenna_name,
            packet_duration_ms: duration_ms,
            samples_per_packet: metadata.samples,
        }
    }

    /// Get human-readable frequency range
    pub fn frequency_range_mhz(&self) -> (f64, f64) {
        let start_mhz = (self.center_frequency_hz - self.bandwidth_hz / 2.0) / 1e6;
        let end_mhz = (self.center_frequency_hz + self.bandwidth_hz / 2.0) / 1e6;
        (start_mhz, end_mhz)
    }

    /// Get sample rate in MHz
    pub fn sample_rate_mhz(&self) -> f64 {
        self.sample_rate_hz / 1e6
    }

    /// Get bandwidth in MHz
    pub fn bandwidth_mhz(&self) -> f64 {
        self.bandwidth_hz / 1e6
    }
}

/// Outcome of [`scan_packet_header`]: a complete header, or how much of
/// the buffer is spent while waiting for more data.
pub(crate) enum HeaderScan {
    /// A complete header. Boxed because the metadata is ~an order of
    /// magnitude wider than the other variant, which is the common case
    /// while a header arrives.
    Header {
        metadata: Box<PacketMetadata>,
        /// The header's JSON text, as a byte range of the scanned buffer.
        json: std::ops::Range<usize>,
        /// Where the payload begins: past the terminator, and past the
        /// record separator that follows a line feed on the real wire.
        /// Everything before it is spent.
        payload_start: usize,
        /// `{`-candidates that failed to parse as a header on the way.
        rejected: usize,
    },
    /// No complete header in the buffer. The first `skippable` bytes can
    /// never begin one — every candidate there has already failed — and
    /// may be discarded; anything after may be a header still arriving.
    Incomplete { skippable: usize, rejected: usize },
}

/// Header candidates, process-wide, that were well-formed JSON but not a
/// [`PacketMetadata`]. Counts only to rate-limit the warning below.
static SCHEMA_MISMATCHES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Warn — on the first occurrence, then every
/// [`SCHEMA_MISMATCH_REPORT_EVERY`]th — when a rejected header candidate
/// was well-formed JSON.
///
/// Corruption and stray braces in binary payloads fail as syntax errors
/// and are routine during a resync. A complete JSON document that does
/// not deserialize is different: it is what a server speaking a header
/// schema this crate does not know looks like, and every packet it sends
/// is discarded, so the stream yields no samples at all. The parse-error
/// counter alone cannot tell the two apart.
fn note_schema_mismatch(candidate: &[u8], error: &serde_json::Error) {
    if !is_schema_mismatch(candidate, error) {
        return;
    }
    let seen = SCHEMA_MISMATCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if seen.is_multiple_of(SCHEMA_MISMATCH_REPORT_EVERY) {
        tracing::warn!(
            "RTSA stream sent a JSON header this crate cannot read ({error}); its packet \
             is discarded, so a server sending only these yields no samples \
             ({} such header(s) so far)",
            seen + 1
        );
    }
}

/// See [`note_schema_mismatch`].
const SCHEMA_MISMATCH_REPORT_EVERY: u64 = 1000;

/// Whether `error`, from deserializing `candidate` as a header, means a
/// well-formed JSON document of the wrong shape.
fn is_schema_mismatch(candidate: &[u8], error: &serde_json::Error) -> bool {
    // `Data` is the category for a well-formed document of the wrong
    // shape; the second parse rules out one whose shape error came before
    // a syntax error further on, and runs only for those.
    error.classify() == serde_json::error::Category::Data
        && serde_json::from_slice::<serde::de::IgnoredAny>(candidate).is_ok()
}

/// Scan `buf` for the first complete packet JSON header, decoding no
/// payload.
///
/// **The one framing implementation**: `StreamParser` frames every
/// packet through here, and the link-budget probe's header sniff uses it
/// to learn the device's rate without buffering or decoding payloads.
///
/// Wire format: `{JSON}<sep>[PAYLOAD]`, where `<sep>` is a record
/// separator (`0x1E`) or a line feed (`0x0A`). Verified against live
/// SpectranV6 hardware (float32/int16, iq and spectra payloads): the
/// real wire format is `{json}\n\x1e<binary>` — the JSON line ends with
/// LF and the payload is prefixed with RS, i.e. **two** separator bytes.
/// Treating the LF as the sole separator shifted every binary payload by
/// one byte and decoded pure garbage. A lone LF or lone RS is still
/// accepted for spec-conservative peers; and *exactly* one of each — an
/// earlier revision skipped a *run* of separator bytes, which swallowed
/// payloads whose first byte happened to be `0x1E`/`0x0A`.
///
/// **Resync**: a candidate is a `{` followed by a terminator; valid JSON
/// cannot contain a raw `0x1E`/`0x0A` (control characters must be
/// escaped), so a terminated candidate either parses now or never will.
/// One that fails was not a header (mid-stream corruption, or a brace
/// inside a lost packet's binary data), and the scan resyncs **one byte
/// past its `{`** — binary payloads contain separator bytes too, so a
/// real header can share a terminator with a stray `{` ahead of it, and
/// a coarser skip would jump straight over it. Every candidate between
/// one terminator and the next shares that terminator, so it is found
/// once per region rather than once per candidate: the scan is linear
/// in the buffer, whatever the brace density of the garbage.
pub(crate) fn scan_packet_header(buf: &[u8]) -> HeaderScan {
    let mut rejected = 0;
    let mut pos = 0;
    loop {
        let Some(start) = buf[pos..].iter().position(|&b| b == b'{') else {
            // No candidate start remains; a header must begin at a `{`,
            // so the whole buffer is spent.
            return HeaderScan::Incomplete {
                skippable: buf.len(),
                rejected,
            };
        };
        let start = pos + start;
        let Some(end) = buf[start..]
            .iter()
            .position(|&b| b == ASCII_RECORD_SEPARATOR || b == ASCII_LINE_FEED)
        else {
            // A candidate whose terminator has not arrived yet; keep it,
            // spend everything before it.
            return HeaderScan::Incomplete {
                skippable: start,
                rejected,
            };
        };
        let end = start + end;

        // Every `{` in `start..end` is a candidate ending at `end`.
        let mut candidate = start;
        loop {
            match serde_json::from_slice::<PacketMetadata>(&buf[candidate..end]) {
                Ok(metadata) => {
                    let mut payload_start = end + 1;
                    if buf[end] == ASCII_LINE_FEED
                        && buf.get(payload_start) == Some(&ASCII_RECORD_SEPARATOR)
                    {
                        payload_start += 1;
                    }
                    return HeaderScan::Header {
                        metadata: Box::new(metadata),
                        json: candidate..end,
                        payload_start,
                        rejected,
                    };
                }
                Err(error) => note_schema_mismatch(&buf[candidate..end], &error),
            }
            rejected += 1;
            match buf[candidate + 1..end].iter().position(|&b| b == b'{') {
                Some(next) => candidate += 1 + next,
                None => break,
            }
        }
        // Nothing in this region was a header; the terminator is spent
        // with it.
        pos = end + 1;
    }
}

/// Parsed streaming packet with metadata and sample data
#[derive(Debug, Clone)]
pub struct StreamPacket {
    pub metadata: PacketMetadata,
    pub samples: Vec<Complex32>,
    /// Derived SDR configuration from this packet
    pub sdr_config: StreamingSdrConfig,
}

impl StreamPacket {
    /// Create a new stream packet with derived SDR config
    pub fn new(metadata: PacketMetadata, samples: Vec<Complex32>) -> Self {
        let sdr_config = StreamingSdrConfig::from_metadata(&metadata);
        Self {
            metadata,
            samples,
            sdr_config,
        }
    }

    /// Get timing information for this packet
    pub fn get_timing_info(&self) -> (f64, f64, f64) {
        (
            self.metadata.start_time,
            self.metadata.end_time,
            self.sdr_config.packet_duration_ms,
        )
    }

    /// Check if this packet contains a specific frequency
    pub fn contains_frequency(&self, freq_hz: f64) -> bool {
        freq_hz >= self.metadata.start_frequency && freq_hz <= self.metadata.end_frequency
    }
}

/// Timestamp-gap drop detector.
///
/// The v9 RTSA HTTP Stream Server Endpoints document warns that "the RTSA
/// HTTP server block will start dropping data when the outbound TCP buffer
/// exceeds 8 Mbytes" and notes that "a loss of data can be determined by
/// comparing the timestamps of two adjacent data packets". `DropDetector`
/// implements that check: feed it consecutive packets and it reports the
/// gap between this packet's `start_time` and the previous packet's
/// `end_time`.
///
/// **The tolerance is measured from the stream, not fixed.** A fixed
/// 1 ms was right only while a packet lasted longer than that: at
/// 61.44 MS/s a 16 384-sample packet is 267 µs, so a whole lost packet
/// opened a gap well under 1 ms and was spliced over without a word. A
/// gap is now a drop when it exceeds the largest of
///
/// - [`Self::PACKET_FRACTION`] of the shorter of this packet's and the
///   previous packet's own duration — a lost packet opens a gap of about
///   one packet, so it always clears this;
/// - [`Self::JITTER_MARGIN`] times the residual `start - prev_end`
///   observed on packets judged contiguous (a decaying peak), so a server
///   whose timestamps wobble calibrates the detector upwards rather than
///   raising false gaps — but only as far as [`Self::PACKET_CEILING`] of
///   a packet, because an accepted residual feeds the estimate and would
///   otherwise ratchet the tolerance past the one thing it must catch;
/// - [`Self::RESOLUTION_FLOOR`], the timestamps' own resolution: the
///   server prints them to the microsecond (`"startTime":1783032873.309269`
///   on live SpectranV6 hardware), and at a Unix-epoch magnitude an `f64`
///   resolves only ~0.24 µs besides,
///
/// and never more than [`Self::tolerance`] (1 ms by default), so a stream
/// whose packets last longer than 2 ms behaves exactly as before.
///
/// The server's timestamps are not documented as sample counts divided by
/// the rate — the live header above carries a *measured*
/// `sampleFrequency` of 61 439 951.213 Hz — so no exactness is assumed
/// beyond what the residuals show. Live verification of the calibration
/// against a real RTSA stream at a high rate is still pending.
#[derive(Debug, Clone)]
pub struct DropDetector {
    /// Upper bound on the tolerated `start_time - prev.end_time`: a gap
    /// longer than this is always a drop, whatever the stream-derived
    /// tolerance says.
    pub tolerance: f64,
    /// Last seen `end_time`, in seconds since the Unix epoch.
    last_end_time: Option<f64>,
    /// Duration of the last seen packet, when its timestamps gave one.
    last_duration: Option<f64>,
    /// Decaying peak of `|start - prev_end|` over contiguous packets.
    jitter: f64,
    /// Cumulative number of drops detected.
    drops: u64,
    /// Cumulative number of backward timestamp steps detected.
    backward_steps: u64,
    /// Cumulative gap (in seconds) attributed to drops.
    cumulative_gap: f64,
}

/// One-shot result from feeding a packet to `DropDetector`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DropResult {
    /// First packet ever seen, or contiguous with the prior packet.
    Continuous,
    /// A gap larger than the detector's tolerance was detected.
    /// `gap_seconds` is the span between this packet's `start_time` and
    /// the previous packet's `end_time`.
    Drop {
        /// Length of the detected gap, in seconds.
        gap_seconds: f64,
    },
    /// This packet starts *before* the previous one ended, by more than
    /// the detector's tolerance. No samples are known to be missing, but
    /// the timeline is not continuous either: the two packets overlap or
    /// the server's clock stepped back, and a demodulator stitching them
    /// together is as wrong as across a gap. Not counted in
    /// [`DropDetector::drops`] or its cumulative gap, which measure
    /// signal that was never sent.
    Backward {
        /// How far this packet's `start_time` precedes the previous
        /// packet's `end_time`, in seconds (positive).
        overlap_seconds: f64,
    },
}

impl Default for DropDetector {
    fn default() -> Self {
        // A 1 ms ceiling: below every packet duration at low rates, which
        // is where it came from. Above ~2 ms packets the stream-derived
        // tolerance never reaches it.
        Self::new(1e-3)
    }
}

impl DropDetector {
    /// Fraction of a packet's duration a gap must exceed to be a drop.
    /// Half: a lost packet opens a gap of one packet, twice this.
    pub const PACKET_FRACTION: f64 = 0.5;
    /// How far above the observed contiguous-packet residual the
    /// tolerance is held.
    pub const JITTER_MARGIN: f64 = 4.0;
    /// Fraction of a packet's duration jitter may raise the tolerance to.
    /// Below one, so a whole lost packet shows however noisy the
    /// timestamps have been.
    pub const PACKET_CEILING: f64 = 0.75;
    /// Smallest tolerance ever used, in seconds: four times the
    /// microsecond the server prints its timestamps to.
    pub const RESOLUTION_FLOOR: f64 = 4e-6;
    /// Per-packet decay of the jitter peak, so one outlier does not
    /// desensitise the detector for the rest of the stream.
    const JITTER_DECAY: f64 = 0.999;

    /// Create a detector whose tolerance is capped at `tolerance` seconds.
    pub fn new(tolerance: f64) -> Self {
        Self {
            tolerance,
            last_end_time: None,
            last_duration: None,
            jitter: 0.0,
            drops: 0,
            backward_steps: 0,
            cumulative_gap: 0.0,
        }
    }

    /// A packet's own duration from its timestamps, when they give one.
    fn duration_of(packet: &StreamPacket) -> Option<f64> {
        let duration = packet.metadata.end_time - packet.metadata.start_time;
        (duration.is_finite() && duration > 0.0).then_some(duration)
    }

    /// The gap tolerance for a packet of `duration` following the last
    /// one: the stream-derived figure, capped at [`Self::tolerance`].
    fn tolerance_for(&self, duration: Option<f64>) -> f64 {
        let shortest = match (self.last_duration, duration) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        // With no duration from either packet there is nothing to scale
        // by, and the cap is the only figure left.
        let Some(shortest) = shortest else {
            return self.tolerance;
        };
        (Self::JITTER_MARGIN * self.jitter)
            .min(Self::PACKET_CEILING * shortest)
            .max(Self::PACKET_FRACTION * shortest)
            .max(Self::RESOLUTION_FLOOR)
            .min(self.tolerance)
    }

    /// Inspect a packet's timing info and return whether the stream is
    /// still continuous.
    pub fn observe(&mut self, packet: &StreamPacket) -> DropResult {
        let start = packet.metadata.start_time;
        let end = packet.metadata.end_time;
        let duration = Self::duration_of(packet);
        let result = match self.last_end_time {
            Some(prev_end) => {
                let gap = start - prev_end;
                let tolerance = self.tolerance_for(duration);
                if gap > tolerance {
                    self.drops += 1;
                    self.cumulative_gap += gap;
                    DropResult::Drop { gap_seconds: gap }
                } else if -gap > tolerance {
                    // The same tolerance in the other direction: past it
                    // the step is not rounding, and it must not reach the
                    // jitter estimate, where it would hold the tolerance
                    // at its ceiling for everything after it.
                    self.backward_steps += 1;
                    DropResult::Backward {
                        overlap_seconds: -gap,
                    }
                } else {
                    // Contiguous: whatever separates the two timestamps
                    // is the server's rounding and jitter, which is what
                    // the tolerance has to stay clear of.
                    self.jitter = (self.jitter * Self::JITTER_DECAY).max(gap.abs());
                    DropResult::Continuous
                }
            }
            None => DropResult::Continuous,
        };
        self.last_end_time = Some(end);
        self.last_duration = duration;
        result
    }

    /// The residual between contiguous packets the detector has observed
    /// (a decaying peak), in seconds. Zero until two contiguous packets
    /// have been seen.
    pub fn observed_jitter_seconds(&self) -> f64 {
        self.jitter
    }

    /// Cumulative number of drops detected so far.
    pub fn drops(&self) -> u64 {
        self.drops
    }

    /// Cumulative number of backward timestamp steps detected so far
    /// (see [`DropResult::Backward`]).
    pub fn backward_steps(&self) -> u64 {
        self.backward_steps
    }

    /// Cumulative gap time, in seconds, attributed to detected drops.
    pub fn cumulative_gap_seconds(&self) -> f64 {
        self.cumulative_gap
    }

    /// Clear all accumulated drop statistics and the jitter calibration,
    /// and forget the last observed packet.
    pub fn reset(&mut self) {
        self.resync();
        self.jitter = 0.0;
        self.drops = 0;
        self.backward_steps = 0;
        self.cumulative_gap = 0.0;
    }

    /// Forget the last observed packet while **keeping** the accumulated
    /// drop statistics.
    ///
    /// For use across a deliberate discontinuity — a stream reconnect,
    /// say — where the next packet's timestamp bears no relation to the
    /// previous one and would otherwise be reported as one enormous
    /// drop. [`Self::reset`] would zero the counters instead, making the
    /// cumulative total that consumers read as monotonic jump backwards
    /// and corrupting anything computing deltas from it.
    ///
    /// The jitter calibration is **kept**. A lost packet or a reconnect
    /// does not change how the server stamps its packets, and the
    /// calibration cannot be relearned quickly: it grows only from
    /// residuals already judged contiguous, so a server whose residuals
    /// sit between half a packet and the tolerance it had learned would
    /// raise a false drop on each, relearning only from the smaller
    /// residuals in between. Keeping
    /// it is safe even across a rate change — its effect is capped at
    /// [`Self::PACKET_CEILING`] of the *current* packet, and it decays.
    pub fn resync(&mut self) {
        self.last_end_time = None;
        self.last_duration = None;
    }
}

/// One outcome of [`StreamParser::process_data_recovering`], in stream
/// order.
// Nearly every item is a `Packet`; boxing it to shrink the rare `Lost`
// would add an allocation per packet on the hot path for nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum ParsedItem {
    /// A packet that parsed.
    Packet(StreamPacket),
    /// A packet whose framing was found but whose header or payload could
    /// not be decoded. Its bytes have been skipped, so the samples it
    /// carried are gone: the packets either side of it are not contiguous.
    Lost(Error),
    /// A packet whose header was read and names a payload that is **not**
    /// IQ, but which could not be decoded — a compressed spectra packet,
    /// which carries no byte length to frame it by, is the ordinary case.
    ///
    /// Distinct from [`Self::Lost`] because it costs an IQ consumer
    /// nothing: only this packet's own bytes were dropped, and they held
    /// power scalars, so the IQ packets either side of it are as
    /// contiguous as their timestamps say. Reporting it as `Lost` made a
    /// source mark a gap in an IQ stream that had none.
    Skipped {
        /// The payload type the packet's header declared.
        payload: PayloadType,
        /// Why it could not be decoded.
        reason: Error,
    },
}

/// What one attempt at the front of the buffer produced. `Err` from
/// `try_parse_complete_packet` is reserved for the unrecoverable case.
#[allow(clippy::large_enum_variant)] // As `ParsedItem`.
enum ParseStep {
    Packet(StreamPacket),
    NeedMore,
    /// Lost with nothing known about what was dropped: no header, or a
    /// declared extent too large to trust.
    Lost(Error),
    /// The header was read and exactly this packet was dropped, so its
    /// payload type says what the loss cost.
    Undecoded {
        payload: PayloadType,
        error: Error,
    },
}

/// Simple HTTP stream parser for Aaronia RTSA format
pub struct StreamParser {
    format: StreamFormat,
    buffer: Vec<u8>,
    /// Number of already-consumed bytes at the front of `buffer`. Consumed
    /// data is compacted away lazily (see `consume_buffer`) so byte-at-a-
    /// time resync over a corrupt region doesn't trigger an O(n²) memmove
    /// cascade.
    consumed: usize,
    /// The server-side encode scale requested via `?scale=N`, used as the
    /// fallback when a packet's `scale` field is absent. **Semantics
    /// (verified on live hardware)**: `scale` is the multiplier the server
    /// applies when quantising, `int16 = round(value * scale)`, so decoding
    /// *divides*: `value = raw / scale`. (A live dBm spectra packet with
    /// `scale: 100` carries raw values like `-11378` = −113.78 dBm; the
    /// earlier implementation multiplied instead, producing values wrong by
    /// a factor of scale².)
    default_encode_scale: Option<f64>,
    counters: StatsCounters,
    started_at: Instant,
}

/// Whether `scale` can be used as an int16 encode scale: finite, positive,
/// and with a reciprocal — the multiplier every sample is decoded with —
/// that is a normal `f32`.
///
/// The last part is what the first two miss. `1e-40` is finite and
/// positive, but its reciprocal overflows `f32` to `inf`, so every non-zero
/// sample decodes to `±inf` and every zero one to `NaN`; `1e40` underflows
/// it to `0.0` and silences the packet. The float formats sanitise
/// non-finite samples on the way in; this is the int16 path's equivalent.
fn usable_int16_encode_scale(scale: f64) -> bool {
    scale.is_finite() && scale > 0.0 && ((1.0 / scale) as f32).is_normal()
}

impl StreamParser {
    /// `scale` is the server-side `?scale=N` encode multiplier, if one was
    /// requested — see `Self::int16_decode_scale` for the semantics.
    pub fn new(format: StreamFormat, scale: Option<f64>) -> Result<Self> {
        Ok(Self {
            format,
            buffer: Vec::new(),
            consumed: 0,
            default_encode_scale: scale,
            counters: StatsCounters::default(),
            started_at: Instant::now(),
        })
    }

    /// Snapshot the live performance counters.
    pub fn stats(&self) -> StreamingPerformanceStats {
        let elapsed = self.started_at.elapsed().as_secs_f64().max(1e-9);
        StreamingPerformanceStats {
            packets_parsed: self.counters.packets_parsed,
            bytes_processed: self.counters.bytes_processed,
            samples_decoded: self.counters.samples_decoded,
            parse_errors: self.counters.parse_errors,
            samples_per_second: self.counters.samples_decoded as f64 / elapsed,
            bytes_per_second: self.counters.bytes_processed as f64 / elapsed,
            packet_rate: self.counters.packets_parsed as f64 / elapsed,
        }
    }

    /// Reset counters and the elapsed-time origin.
    pub fn reset_stats(&mut self) {
        self.counters = StatsCounters::default();
        self.started_at = Instant::now();
    }

    /// Discard any partially buffered packet. Call this when the
    /// connection is replaced: a header left over from the old stream
    /// would otherwise be applied to the new stream's first bytes.
    /// Counters are kept; use [`Self::reset_stats`] for those.
    pub fn reset(&mut self) {
        self.buffer.clear();
        self.consumed = 0;
    }

    /// The wire's encode scale for this packet: the per-packet `scale`
    /// field, else the `?scale=N` the stream was opened with, else the
    /// full-scale default (32768).
    ///
    /// A scale is used only if it is usable ([`usable_int16_encode_scale`]):
    /// the per-packet field is the server's to set on every packet, and one
    /// whose reciprocal is not a normal `f32` would turn every sample of the
    /// packet into `inf`, `NaN` or zero.
    fn int16_encode_scale(&self, metadata: &PacketMetadata) -> f64 {
        metadata
            .scale
            .filter(|s| usable_int16_encode_scale(*s))
            .or(self
                .default_encode_scale
                .filter(|s| usable_int16_encode_scale(*s)))
            .unwrap_or(DEFAULT_INT16_ENCODE_SCALE)
    }

    /// Multiplier that decodes a raw `i16` to its value:
    /// `value = raw * int16_decode_scale(..)` = `raw / encode_scale`.
    fn int16_decode_scale(&self, metadata: &PacketMetadata) -> f32 {
        (1.0 / self.int16_encode_scale(metadata)) as f32
    }

    /// Process incoming stream data and return completed packets.
    ///
    /// This is the only parsing entry point: it buffers across HTTP chunk
    /// boundaries and returns *every* packet completed by `data` (an HTTP
    /// chunk routinely contains zero, one, or several packets). The old
    /// `parse_chunk` API — which returned at most one packet per chunk and
    /// erred on partials — was removed because it silently dropped the
    /// remaining packets in multi-packet chunks.
    pub fn process_data(&mut self, data: &Bytes) -> Result<Vec<StreamPacket>> {
        // Stop at the first loss, leaving whatever follows it buffered for
        // the next call — the contract this method has always had.
        let mut completed_packets = Vec::new();
        for item in self.parse_buffered(data, true)? {
            match item {
                ParsedItem::Packet(packet) => completed_packets.push(packet),
                ParsedItem::Lost(e) | ParsedItem::Skipped { reason: e, .. } => return Err(e),
            }
        }
        Ok(completed_packets)
    }

    /// Like [`Self::process_data`], but a malformed packet costs only
    /// itself.
    ///
    /// `process_data` answers a bad packet with `Err`, which throws away
    /// every packet the same chunk completed — and a streaming caller that
    /// reconnects on `Err` loses the connection's backlog besides. The
    /// parser has already skipped the bad packet's bytes by the time it
    /// reports one (header, and payload when its size was knowable), so
    /// there is nothing to recover by reconnecting. Here each such packet
    /// becomes a [`ParsedItem::Lost`] **in stream order**, so the caller
    /// knows exactly which samples it falls between and can mark the hole
    /// there — or a [`ParsedItem::Skipped`] when its header named a
    /// non-IQ payload, whose loss leaves no hole in the IQ.
    ///
    /// `Err` is kept for what skipping cannot cure: a header that never
    /// terminates within [`Self::MAX_JSON_BUFFER`], where the stream has
    /// no framing left to resync on.
    pub fn process_data_recovering(&mut self, data: &Bytes) -> Result<Vec<ParsedItem>> {
        self.parse_buffered(data, false)
    }

    /// Buffer `data` and parse every packet it completes. With
    /// `stop_at_loss`, parsing ends at (and including) the first
    /// [`ParsedItem::Lost`].
    fn parse_buffered(&mut self, data: &Bytes, stop_at_loss: bool) -> Result<Vec<ParsedItem>> {
        self.counters.bytes_processed += data.len() as u64;
        self.buffer.extend_from_slice(data);

        let mut items = Vec::new();
        loop {
            match self.try_parse_complete_packet() {
                Ok(ParseStep::Packet(packet)) => items.push(ParsedItem::Packet(packet)),
                Ok(ParseStep::NeedMore) => break,
                Ok(ParseStep::Lost(e)) => {
                    self.counters.parse_errors += 1;
                    items.push(ParsedItem::Lost(e));
                    if stop_at_loss {
                        break;
                    }
                }
                Ok(ParseStep::Undecoded { payload, error }) => {
                    self.counters.parse_errors += 1;
                    // An undecodable IQ packet took samples with it; any
                    // other payload took only itself.
                    items.push(if payload == PayloadType::Iq {
                        ParsedItem::Lost(error)
                    } else {
                        ParsedItem::Skipped {
                            payload,
                            reason: error,
                        }
                    });
                    if stop_at_loss {
                        break;
                    }
                }
                Err(e) => {
                    self.counters.parse_errors += 1;
                    return Err(e);
                }
            }
        }

        Ok(items)
    }

    /// Upper bound on how much un-parseable data we buffer while waiting
    /// for a packet's JSON header to complete. Past this, the stream is
    /// declared corrupt rather than growing without bound.
    const MAX_JSON_BUFFER: usize = 10 * 1024 * 1024;

    /// Upper bound on a single packet's binary payload. Metadata is
    /// attacker-/corruption-controlled, so an insane `samples` count must
    /// error instead of making the parser wait forever (and buffer
    /// gigabytes) for a payload that will never arrive.
    ///
    /// 16 MiB: some forty times the largest packet a V6 has been seen to
    /// send — 49 152 float32 IQ pairs at full span is 384 KiB, a
    /// 512-frame × 88-bin spectra packet 176 KiB — and still room for a
    /// spectra block with a far larger FFT. It was 256 MiB, which let one
    /// header make the parser buffer that much and then decode it into as
    /// much as a gigabyte of `Complex32`; every bound downstream of the
    /// parser counts packets, so the size of one packet is the unit of
    /// everything a hostile server can make this process hold.
    pub(crate) const MAX_BINARY_PAYLOAD: usize = 16 * 1024 * 1024;

    /// Compact the buffer once this many consumed bytes have accumulated.
    /// Deferring the memmove keeps single-byte resync steps O(1) amortised
    /// instead of shifting up to `MAX_JSON_BUFFER` bytes per skipped byte.
    const COMPACT_THRESHOLD: usize = 64 * 1024;

    /// Un-consumed bytes: the parser's working view of the buffer.
    fn pending(&self) -> &[u8] {
        &self.buffer[self.consumed..]
    }

    /// Mark `n` pending bytes (a parsed packet, or corrupt data being
    /// skipped) as consumed. Compaction is deferred until the consumed
    /// prefix crosses `COMPACT_THRESHOLD`.
    fn consume_buffer(&mut self, n: usize) {
        self.consumed += n;
        if self.consumed >= self.buffer.len() {
            self.buffer.clear();
            self.consumed = 0;
        } else if self.consumed >= Self::COMPACT_THRESHOLD {
            self.buffer.copy_within(self.consumed.., 0);
            let remaining = self.buffer.len() - self.consumed;
            self.buffer.truncate(remaining);
            self.consumed = 0;
        }
    }

    /// Parse one complete packet from the front of the buffer, if present.
    ///
    /// Framing — the header's extent, the one- or two-byte separator, and
    /// the resync past a `{` that is not a header — is
    /// [`scan_packet_header`]'s; this adds the payload: sized from the
    /// header and awaited for the binary formats, carried inside the
    /// header document for the pure-JSON format. Nothing is consumed
    /// until the whole packet is buffered, so a payload whose second
    /// separator byte has not arrived yet is not mis-framed: the re-scan
    /// after the next chunk sees it.
    fn try_parse_complete_packet(&mut self) -> Result<ParseStep> {
        let (metadata, json, payload_start) = match scan_packet_header(self.pending()) {
            HeaderScan::Incomplete {
                skippable,
                rejected,
            } => {
                self.counters.parse_errors += rejected as u64;
                // Spent bytes are a cheap offset bump (no memmove), so
                // walking through a corrupt region stays linear overall.
                self.consume_buffer(skippable);
                // Bound how long an unterminated header is waited for.
                if self.pending().len() > Self::MAX_JSON_BUFFER {
                    return Err(Error::Protocol(format!(
                        "packet JSON header exceeded {} bytes without terminating",
                        Self::MAX_JSON_BUFFER
                    )));
                }
                return Ok(ParseStep::NeedMore);
            }
            HeaderScan::Header {
                metadata,
                json,
                payload_start,
                rejected,
            } => {
                self.counters.parse_errors += rejected as u64;
                (*metadata, json, payload_start)
            }
        };

        // Pure-JSON streams carry the sample values inside the header
        // document, so that path (and only that path) pays for a full
        // `serde_json::Value` DOM. Binary streams — the throughput formats
        // — never build one: the header the scan deserialized is the
        // packet's metadata as is.
        if self.format == StreamFormat::Json {
            // The scan just parsed this text as `PacketMetadata`, so it is
            // valid JSON; the error arm is unreachable but not worth a
            // panic path.
            let json_value =
                match serde_json::from_slice::<serde_json::Value>(&self.pending()[json]) {
                    Ok(value) => value,
                    Err(e) => {
                        self.consume_buffer(payload_start);
                        return Ok(ParseStep::Lost(Error::Protocol(format!(
                            "packet header is not a JSON document: {e}"
                        ))));
                    }
                };
            let samples = match self.parse_json_samples(&metadata, &json_value) {
                Ok(samples) => samples,
                Err(e) => {
                    // The header parsed but the body did not: skip the
                    // packet so the next call moves on instead of failing
                    // on the same bytes forever.
                    self.consume_buffer(payload_start);
                    return Ok(ParseStep::Undecoded {
                        payload: metadata.payload,
                        error: e,
                    });
                }
            };
            let mut metadata = metadata;
            // The wire `samples` field holds the raw array length; for IQ
            // payloads each Complex32 comes from two entries. Reconcile so
            // downstream stats see the pair-aware count.
            metadata.samples = samples.len() as u64;
            self.counters.packets_parsed += 1;
            self.counters.samples_decoded += samples.len() as u64;
            self.consume_buffer(payload_start);
            return Ok(ParseStep::Packet(StreamPacket::new(metadata, samples)));
        }

        let expected_bytes = match self.calculate_binary_size(&metadata) {
            Ok(n) => n,
            Err(e) => {
                // Same as the oversized case below: the header is bad,
                // skip it rather than fail on it forever. Only the header
                // is consumed and the scan resyncs on the next one, so
                // nothing beyond this packet is dropped.
                self.consume_buffer(payload_start);
                return Ok(ParseStep::Undecoded {
                    payload: metadata.payload,
                    error: e,
                });
            }
        };
        if expected_bytes > Self::MAX_BINARY_PAYLOAD {
            // Do NOT trust `expected_bytes` from a corrupt/untrusted header
            // to set a multi-gigabyte blind skip budget (which would discard
            // live RF data forever in `process_data_recovering`). Consume
            // only the rejected header and let `scan_packet_header` resync
            // on the next valid `{...}\x1e` packet boundary (bounded by
            // `MAX_JSON_BUFFER`, which returns a fatal error to force a TCP
            // reconnect if un-framed bytes exceed the cap).
            self.consume_buffer(payload_start);
            return Ok(ParseStep::Lost(Error::Protocol(format!(
                "packet declares a binary payload of {} bytes (cap: {})",
                expected_bytes,
                Self::MAX_BINARY_PAYLOAD
            ))));
        }
        let binary_end = payload_start + expected_bytes;

        if self.pending().len() < binary_end {
            return Ok(ParseStep::NeedMore);
        }

        let samples = {
            let binary_data = &self.pending()[payload_start..binary_end];
            self.parse_binary_samples(&metadata, binary_data)
        };
        let samples = match samples {
            Ok(samples) => samples,
            Err(e) => {
                // Header and payload are both buffered, so the whole packet
                // can be skipped. Leaving it in place made every later call
                // fail on the same packet while the buffer grew unbounded.
                self.consume_buffer(binary_end);
                return Ok(ParseStep::Undecoded {
                    payload: metadata.payload,
                    error: e,
                });
            }
        };
        self.counters.packets_parsed += 1;
        self.counters.samples_decoded += samples.len() as u64;
        let packet = StreamPacket::new(metadata, samples);
        self.consume_buffer(binary_end);
        Ok(ParseStep::Packet(packet))
    }

    fn calculate_binary_size(&self, metadata: &PacketMetadata) -> Result<usize> {
        // Unreachable for `Json` today — `try_parse_complete_packet`
        // branches to the pure-JSON path first — but enforced rather than
        // assumed: a refactor that let JSON through would otherwise frame
        // zero-length payloads and silently desync the stream.
        let bytes_per_sample: usize = self.format.iq_bytes_per_sample().ok_or_else(|| {
            Error::Protocol("JSON streams have no fixed-size binary payload to frame".to_string())
        })?;

        match metadata.payload {
            PayloadType::Iq => {
                // IQ data: samples is the number of IQ pairs. The count is
                // wire-controlled, so refuse values that don't fit.
                usize::try_from(metadata.samples)
                    .ok()
                    .and_then(|n| n.checked_mul(bytes_per_sample))
                    .ok_or_else(|| {
                        Error::Protocol(format!(
                            "IQ sample count {} overflows payload size",
                            metadata.samples
                        ))
                    })
            }
            PayloadType::Spectra | PayloadType::Histogram
                if metadata.compression.is_some_and(|c| c > 0) =>
            {
                // A compressed payload is a Rice-coded bitstream whose
                // length the header does not give: the HTTP endpoints
                // document (v9) defines no compression field and no byte
                // count, and the file format's spectra compression
                // (RTSA File Format 4, "Compression of Spectrum Data") is
                // delimited by its chunk's size, which this wire lacks.
                // Framing it at the uncompressed size would swallow the
                // packets behind it — IQ included — so refuse instead:
                // the caller drops only the header, the scan resyncs on
                // the next one, and the packet is reported lost.
                Err(Error::Protocol(format!(
                    "{:?} packet with compression factor {} carries no byte length; \
                     skipped and resynchronised on the next header",
                    metadata.payload,
                    metadata.compression.unwrap_or(0)
                )))
            }
            PayloadType::Spectra | PayloadType::Histogram => {
                // A packet holds `samples` frames of `sample_size` bins ×
                // `sample_depth` planes, one scalar each. Verified on live
                // SpectranV6 hardware: an IQ-Power-Spectrum packet with
                // samples=64, sampleSize=820, depth=1 carries exactly
                // 64·820·4 bytes of float32 — the earlier formula ignored
                // `samples` and under-read every multi-frame packet 64×,
                // desyncing the stream.
                let depth = metadata.sample_depth.unwrap_or(1).max(1) as usize;
                usize::try_from(metadata.samples)
                    .ok()
                    .and_then(|frames| frames.checked_mul(metadata.sample_size as usize))
                    .and_then(|n| n.checked_mul(depth))
                    .and_then(|n| n.checked_mul(bytes_per_sample / 2))
                    .ok_or_else(|| {
                        Error::Protocol(format!(
                            "spectra frame count {} × {} bins overflows payload size",
                            metadata.samples, metadata.sample_size
                        ))
                    })
            }
            PayloadType::Categories => {
                // Category data: one value per category, per frame. The
                // per-frame multiplication mirrors the spectra layout
                // (inferred — no live categories source available to verify).
                let num_categories = metadata
                    .categories
                    .as_ref()
                    .map(|cats| cats.len())
                    .unwrap_or(metadata.sample_size as usize);
                usize::try_from(metadata.samples.max(1))
                    .ok()
                    .and_then(|frames| frames.checked_mul(num_categories))
                    .and_then(|n| n.checked_mul(bytes_per_sample / 2))
                    .ok_or_else(|| Error::Protocol("categories payload size overflows".to_string()))
            }
        }
    }

    fn parse_binary_samples(
        &self,
        metadata: &PacketMetadata,
        data: &[u8],
    ) -> Result<Vec<Complex32>> {
        match metadata.payload {
            PayloadType::Iq => self.parse_iq_samples(metadata, data),
            PayloadType::Spectra => self.parse_spectrum_samples(metadata, data),
            PayloadType::Histogram => self.parse_histogram_samples(metadata, data),
            PayloadType::Categories => self.parse_category_samples(metadata, data),
        }
    }

    /// Parse binary IQ payload bytes. IQ payloads are never compressed on
    /// the HTTP stream (compression applies to spectrum data only), so the
    /// bytes decode directly per the wire format.
    fn parse_iq_samples(&self, metadata: &PacketMetadata, data: &[u8]) -> Result<Vec<Complex32>> {
        match self.format {
            StreamFormat::Int16 => {
                let scale = self.int16_decode_scale(metadata);
                self.parse_iq_int16_optimized(data, scale)
            }
            StreamFormat::Float16 => self.parse_iq_float16_optimized(data),
            StreamFormat::Float32 => self.parse_iq_float32_optimized(data),
            StreamFormat::Json => Err(Error::Protocol(
                "Binary IQ parsing not applicable for JSON format".to_string(),
            )),
        }
    }

    /// Optimized Int16 IQ parsing with bulk operations and pre-allocation.
    /// `scale` is the decode multiplier — `1 / metadata.scale`, see
    /// [`int16_decode_scale`] — so `f32 = scale * raw_i16`.
    fn parse_iq_int16_optimized(&self, data: &[u8], scale: f32) -> Result<Vec<Complex32>> {
        // `collect` over the slice iterator, not `with_capacity` + `push`.
        // The iterator is `TrustedLen`, so the vector is sized once and the
        // loop carries no per-element capacity check — which is what was
        // blocking vectorisation. Measured on this host at 40k-sample
        // packets: 495 -> 2433 MS/s.
        Ok(data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| {
                let i_raw = i16::from_le_bytes([chunk[0], chunk[1]]);
                let q_raw = i16::from_le_bytes([chunk[2], chunk[3]]);
                Complex32::new((i_raw as f32) * scale, (q_raw as f32) * scale)
            })
            .collect())
    }

    /// Convert half-float IQ in bulk so `half` can use SIMD conversion.
    fn parse_iq_float16_optimized(&self, data: &[u8]) -> Result<Vec<Complex32>> {
        #[cfg(target_endian = "little")]
        {
            use half::slice::HalfFloatSliceExt;

            let num_samples = data.len() / 4;
            let payload = &data[..num_samples * 4];
            let mut samples = vec![Complex32::default(); num_samples];
            // Complex32 is repr(C), with two adjacent f32 fields. Pin
            // their size and alignment before borrowing them as scalars.
            const _: () = {
                assert!(std::mem::size_of::<Complex32>() == 2 * std::mem::size_of::<f32>());
                assert!(std::mem::align_of::<Complex32>() == std::mem::align_of::<f32>());
            };
            // SAFETY: the vector contains initialized, exclusively borrowed
            // pairs of f32. The length covers exactly those fields; there
            // is no padding or allocation/deallocation through this view.
            let output = unsafe {
                std::slice::from_raw_parts_mut(samples.as_mut_ptr().cast::<f32>(), num_samples * 2)
            };
            // SAFETY: f16 is repr(transparent) over u16 and all bit patterns
            // are valid. align_to checks alignment before forming the
            // middle slice, and little-endian wire bytes are native here.
            let (prefix, halves, suffix) = unsafe { payload.align_to::<f16>() };
            if prefix.is_empty() && suffix.is_empty() {
                halves.convert_to_f32_slice(output);
            } else {
                // A JSON header can place the payload at an odd address.
                // Copy bounded blocks into aligned storage instead of
                // manufacturing an unaligned f16 reference or allocating
                // a second packet-sized vector.
                let mut scratch = [f16::ZERO; 512];
                for (bytes, values) in payload.chunks(1024).zip(output.chunks_mut(512)) {
                    for (half, raw) in scratch.iter_mut().zip(bytes.as_chunks::<2>().0) {
                        *half = f16::from_le_bytes(*raw);
                    }
                    scratch[..values.len()].convert_to_f32_slice(values);
                }
            }
            for v in output.iter_mut() {
                if !v.is_finite() {
                    *v = 0.0;
                }
            }
            Ok(samples)
        }

        #[cfg(not(target_endian = "little"))]
        {
            Ok(data
                .as_chunks::<4>()
                .0
                .iter()
                .map(|chunk| {
                    let i = f16::from_le_bytes([chunk[0], chunk[1]]).to_f32();
                    let q = f16::from_le_bytes([chunk[2], chunk[3]]).to_f32();
                    Complex32::new(
                        if i.is_finite() { i } else { 0.0 },
                        if q.is_finite() { q } else { 0.0 },
                    )
                })
                .collect())
        }
    }

    /// Optimized Float32 IQ parsing.
    ///
    /// On a little-endian host the wire payload is byte-identical to a
    /// `[Complex32]` (`repr(C) { re: f32, im: f32 }`, little-endian), so the
    /// whole payload is copied in one `memcpy` rather than decoding each
    /// `f32` individually. Big-endian hosts fall back to the portable
    /// per-element decode. The input bytes are unaligned (a subslice of the
    /// parser buffer), so we copy *into* an aligned `Vec<Complex32>` rather
    /// than reinterpreting the source in place.
    fn parse_iq_float32_optimized(&self, data: &[u8]) -> Result<Vec<Complex32>> {
        let num_samples = data.len() / 8;

        #[cfg(target_endian = "little")]
        {
            // `Complex32` is `#[repr(C)] { re: f32, im: f32 }`; pin the layout
            // assumption at compile time.
            const _: () =
                assert!(std::mem::size_of::<Complex32>() == 2 * std::mem::size_of::<f32>());
            let mut samples = Vec::<Complex32>::with_capacity(num_samples);
            // SAFETY: `samples` was allocated for `num_samples` Complex32
            // (= num_samples * 8 bytes), and `data` holds at least that many
            // bytes (`num_samples == data.len() / 8`). A raw byte copy has no
            // alignment requirement on either end, and on little-endian the
            // source bytes are exactly the Complex32 representation, so every
            // byte of the first `num_samples` elements is initialised before
            // `set_len`.
            #[allow(clippy::uninit_vec)]
            unsafe {
                std::ptr::copy_nonoverlapping(
                    data.as_ptr(),
                    samples.as_mut_ptr() as *mut u8,
                    num_samples * 8,
                );
                samples.set_len(num_samples);
            }
            for s in &mut samples {
                if !s.re.is_finite() {
                    s.re = 0.0;
                }
                if !s.im.is_finite() {
                    s.im = 0.0;
                }
            }
            Ok(samples)
        }

        #[cfg(not(target_endian = "little"))]
        {
            let mut samples = Vec::with_capacity(num_samples);
            for chunk in data.as_chunks::<8>().0 {
                let i_val = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                let q_val = f32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
                samples.push(Complex32::new(
                    if i_val.is_finite() { i_val } else { 0.0 },
                    if q_val.is_finite() { q_val } else { 0.0 },
                ));
            }
            Ok(samples)
        }
    }

    fn parse_spectrum_samples(
        &self,
        metadata: &PacketMetadata,
        data: &[u8],
    ) -> Result<Vec<Complex32>> {
        use tracing::{debug, warn};

        // Handle compression if present
        let data_to_parse: std::borrow::Cow<'_, [u8]> =
            if let Some(compression_factor) = metadata.compression {
                if compression_factor > 0 {
                    debug!(
                        "Decompressing spectrum data: {} bytes with compression factor {}",
                        data.len(),
                        compression_factor
                    );

                    match self.decompress_spectrum_data(data, compression_factor, metadata) {
                        Ok(decompressed_data) => {
                            debug!(
                                "Successfully decompressed spectrum data: {} -> {} bytes",
                                data.len(),
                                decompressed_data.len()
                            );
                            std::borrow::Cow::Owned(decompressed_data)
                        }
                        Err(e) => {
                            warn!(
                                "Failed to decompress spectrum data (compression factor {}): {:?}.",
                                compression_factor, e
                            );
                            return Err(e);
                        }
                    }
                } else {
                    debug!("Spectrum data is uncompressed (compression factor 0)");
                    std::borrow::Cow::Borrowed(data)
                }
            } else {
                // No compression metadata - assume uncompressed
                debug!("No compression metadata found - treating as uncompressed spectrum data");
                std::borrow::Cow::Borrowed(data)
            };

        let data_to_parse: &[u8] = &data_to_parse;

        // Spectra, histograms and categories all carry one real component
        // per bin. Slice iterators keep the output length known up front.
        let real = |v: f32| Complex32::new(if v.is_finite() { v } else { 0.0 }, 0.0);
        let samples = match self.format {
            StreamFormat::Int16 => {
                let scale = self.int16_decode_scale(metadata);
                data_to_parse
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&raw| Complex32::new(i16::from_le_bytes(raw) as f32 * scale, 0.0))
                    .collect()
            }
            StreamFormat::Float16 => data_to_parse
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&raw| real(f16::from_le_bytes(raw).to_f32()))
                .collect(),
            StreamFormat::Float32 => data_to_parse
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&raw| real(f32::from_le_bytes(raw)))
                .collect(),
            StreamFormat::Json => {
                return Err(Error::Protocol(
                    "Binary spectrum parsing not applicable for JSON format".to_string(),
                ));
            }
        };
        Ok(samples)
    }

    fn parse_histogram_samples(
        &self,
        metadata: &PacketMetadata,
        data: &[u8],
    ) -> Result<Vec<Complex32>> {
        // Similar to spectrum but with 2D structure flattened to 1D
        self.parse_spectrum_samples(metadata, data)
    }

    fn parse_category_samples(
        &self,
        metadata: &PacketMetadata,
        data: &[u8],
    ) -> Result<Vec<Complex32>> {
        // Category data is single values per category
        self.parse_spectrum_samples(metadata, data)
    }

    fn parse_json_samples(
        &self,
        metadata: &PacketMetadata,
        json: &serde_json::Value,
    ) -> Result<Vec<Complex32>> {
        let samples_array = json["samples"]
            .as_array()
            .ok_or_else(|| Error::Protocol("Missing samples array in JSON".to_string()))?;

        match metadata.payload {
            PayloadType::Iq => {
                // IQ samples are flat array of alternating I and Q values
                let mut samples = Vec::new();
                let values: Result<Vec<f32>, _> = samples_array
                    .iter()
                    .map(|v| {
                        v.as_f64()
                            .ok_or_else(|| Error::Protocol("Invalid sample value".to_string()))
                            .map(|f| {
                                let f = f as f32;
                                if f.is_finite() { f } else { 0.0 }
                            })
                    })
                    .collect();

                let values = values?;
                for chunk in values.as_chunks::<2>().0 {
                    samples.push(Complex32::new(chunk[0], chunk[1]));
                }
                Ok(samples)
            }
            PayloadType::Spectra => {
                // Spectrum samples can be 2D array
                let mut samples = Vec::new();
                for spectrum in samples_array {
                    if let Some(spectrum_array) = spectrum.as_array() {
                        for value in spectrum_array {
                            let val = value.as_f64().ok_or_else(|| {
                                Error::Protocol("Invalid spectrum value".to_string())
                            })? as f32;
                            samples
                                .push(Complex32::new(if val.is_finite() { val } else { 0.0 }, 0.0));
                        }
                    }
                }
                Ok(samples)
            }
            PayloadType::Histogram | PayloadType::Categories => {
                // Single dimension arrays
                let mut samples = Vec::new();
                for value in samples_array {
                    let val = value
                        .as_f64()
                        .ok_or_else(|| Error::Protocol("Invalid value".to_string()))?
                        as f32;
                    samples.push(Complex32::new(if val.is_finite() { val } else { 0.0 }, 0.0));
                }
                Ok(samples)
            }
        }
    }

    /// Decompress spectrum data using RTSA-style decompression algorithms
    #[cfg(feature = "file")]
    fn decompress_spectrum_data(
        &self,
        compressed_data: &[u8],
        compression_factor: u32,
        metadata: &PacketMetadata,
    ) -> Result<Vec<u8>> {
        use crate::decompression::Decompressor;
        use tracing::debug;

        debug!(
            "Starting RTSA-style spectrum decompression: {} bytes, compression factor {}, sample_size {}",
            compressed_data.len(),
            compression_factor,
            metadata.sample_size
        );

        // The grid is the packet's own shape: one row per spectrum frame,
        // one column per bin. RTSA File Format 4 transforms "up to 16
        // spectra in one block", alternating time (rows) and frequency
        // (columns) steps. Nothing documents how several blocks, or a
        // histogram's depth planes, are laid out in one bitstream, so
        // those shapes are refused rather than decoded into a wrong one.
        let (num_rows, num_cols) = Self::spectra_wavelet_grid(metadata)?;
        debug!(
            "Using wavelet dimensions: {} frames × {} bins",
            num_rows, num_cols
        );

        // Use the existing RTSA decompression infrastructure
        let decompressor = Decompressor::new();
        let decompressed_f32 =
            decompressor.decompress(compressed_data, compression_factor, num_rows, num_cols)?;

        let encode_scale = self.int16_encode_scale(metadata);
        let result_bytes = self.convert_f32_to_target_format(&decompressed_f32, encode_scale)?;

        debug!(
            "Successfully decompressed using RTSA algorithms: {} -> {} bytes",
            compressed_data.len(),
            result_bytes.len()
        );

        Ok(result_bytes)
    }

    /// Decompress spectrum data using RTSA-style decompression algorithms
    #[cfg(not(feature = "file"))]
    fn decompress_spectrum_data(
        &self,
        _compressed_data: &[u8],
        _compression_factor: u32,
        _metadata: &PacketMetadata,
    ) -> Result<Vec<u8>> {
        Err(Error::Config(
            "The 'file' feature is required for RTSA spectrum decompression".to_string(),
        ))
    }

    /// The inverse-wavelet grid of a compressed spectra packet: `samples`
    /// frames by `sample_size` bins, or an error for a shape whose layout
    /// is undocumented. Never a shape with fewer cells than the packet has
    /// bins.
    #[cfg(feature = "file")]
    fn spectra_wavelet_grid(metadata: &PacketMetadata) -> Result<(usize, usize)> {
        /// Spectra per wavelet block, per RTSA File Format 4.
        const MAX_FRAMES_PER_BLOCK: u64 = 16;
        if metadata.payload != PayloadType::Spectra {
            return Err(Error::Protocol(format!(
                "compressed {:?} payloads have no documented layout",
                metadata.payload
            )));
        }
        let depth = metadata.sample_depth.unwrap_or(1);
        if depth > 1 {
            return Err(Error::Protocol(format!(
                "compressed spectra with sample depth {depth} have no documented layout"
            )));
        }
        let frames = metadata.samples;
        if frames == 0 || metadata.sample_size == 0 {
            return Err(Error::Protocol(format!(
                "compressed spectra packet declares {frames} frames of {} bins",
                metadata.sample_size
            )));
        }
        if frames > MAX_FRAMES_PER_BLOCK {
            return Err(Error::Protocol(format!(
                "compressed spectra packet holds {frames} frames; the layout of more than \
                 {MAX_FRAMES_PER_BLOCK} (one wavelet block) is undocumented"
            )));
        }
        Ok((frames as usize, metadata.sample_size as usize))
    }

    /// Convert f32 decompressed data back to the target format.
    /// `encode_scale` is the wire's int16 encode multiplier
    /// (`int16 = round(value * encode_scale)`), already validated by
    /// [`Self::int16_encode_scale`].
    #[cfg(feature = "file")]
    fn convert_f32_to_target_format(&self, f32_data: &[f32], encode_scale: f64) -> Result<Vec<u8>> {
        let mut result = Vec::new();

        match self.format {
            StreamFormat::Int16 => {
                let scale = encode_scale as f32;
                for &value in f32_data {
                    let int_val = (value * scale)
                        .round()
                        .clamp(i16::MIN as f32, i16::MAX as f32)
                        as i16;
                    result.extend_from_slice(&int_val.to_le_bytes());
                }
            }
            StreamFormat::Float16 => {
                // Convert f32 to f16
                for &value in f32_data {
                    let f16_val = f16::from_f32(value);
                    result.extend_from_slice(&f16_val.to_le_bytes());
                }
            }
            StreamFormat::Float32 => {
                // Direct f32 conversion
                for &value in f32_data {
                    result.extend_from_slice(&value.to_le_bytes());
                }
            }
            StreamFormat::Json => {
                return Err(Error::Protocol("Cannot convert to JSON format".to_string()));
            }
        }

        Ok(result)
    }
}

#[cfg(test)]
mod tests {

    /// Framing throughput: the full `process_data` path — buffer append,
    /// JSON metadata parse, separator scan, payload split — fed realistic
    /// int16 packets in network-sized chunks. Run with
    /// `cargo test --release --all-features -- --ignored framing_throughput --nocapture`.
    #[test]
    #[ignore = "throughput meter, run with --release and --nocapture"]
    fn framing_throughput_meter() {
        let n = 49_152usize;
        // One wire packet: JSON metadata, RS, payload, newline+RS framing
        // as the server sends it.
        let header = format!(
            "{{\"startTime\":1786000000.0,\"endTime\":1786000000.0008,\"startFrequency\":821180250.0,\"endFrequency\":882132250.0,\"sampleFrequency\":61440000.0,\"payload\":\"iq\",\"unit\":\"generic\",\"minPower\":-2,\"maxPower\":2,\"sampleSize\":2,\"sampleDepth\":1,\"scale\":1000000.0,\"samples\":{n}}}"
        );
        let payload: Vec<u8> = (0..n * 4).map(|i| (i * 31 % 251) as u8).collect();
        let mut wire = Vec::new();
        wire.extend_from_slice(header.as_bytes());
        wire.push(0x1e);
        wire.extend_from_slice(&payload);
        wire.push(b'\n');
        // ~24 packets, split into 157 KiB chunks like reqwest delivers.
        let mut stream_bytes = Vec::new();
        for _ in 0..24 {
            stream_bytes.extend_from_slice(&wire);
        }
        let chunks: Vec<Bytes> = stream_bytes
            .chunks(157 * 1024)
            .map(Bytes::copy_from_slice)
            .collect();

        let mut parser = StreamParser::new(StreamFormat::Int16, Some(1e6)).unwrap();
        // Warm up.
        for c in &chunks {
            let _ = parser.process_data(c).unwrap();
        }
        let iters = 60;
        let t0 = std::time::Instant::now();
        let mut samples = 0usize;
        for _ in 0..iters {
            for c in &chunks {
                for p in parser.process_data(c).unwrap() {
                    samples += p.samples.len();
                }
            }
        }
        let dt = t0.elapsed().as_secs_f64();
        println!(
            "framing+decode int16   {:8.1} MS/s   {:7.1} MB/s",
            samples as f64 / dt / 1e6,
            (iters * stream_bytes.len()) as f64 / dt / 1e6
        );
    }

    /// Not a correctness test: a decode-throughput meter for the three IQ
    /// wire formats, run explicitly with
    /// `cargo test --release --all-features -- --ignored decode_throughput --nocapture`.
    /// It exists because the transport ceiling is measurable with `curl`,
    /// and whether the parser can stay above it decides where optimisation
    /// effort goes.
    #[test]
    #[ignore = "throughput meter, run with --release and --nocapture"]
    fn decode_throughput_meter() {
        let parser_i16 = StreamParser::new(StreamFormat::Int16, Some(1e6)).unwrap();
        let parser_f16 = StreamParser::new(StreamFormat::Float16, None).unwrap();
        let parser_f32 = StreamParser::new(StreamFormat::Float32, None).unwrap();
        let bench_meta = |scale: Option<f64>| PacketMetadata {
            start_time: 0.0,
            end_time: 0.001,
            start_time_day: None,
            end_time_day: None,
            start_frequency: 0.0,
            end_frequency: 1e6,
            sample_frequency: Some(61.44e6),
            samples: 49_152,
            unit: "generic".to_string(),
            payload: PayloadType::Iq,
            min_power: -100,
            max_power: 0,
            sample_depth: None,
            sample_size: 2,
            scale,
            antenna: None,
            categories: None,
            compression: None,
        };
        let meta_i16 = bench_meta(Some(1e6));
        let meta_plain = bench_meta(None);

        // 49_152 samples, the packet size a V6 sends at full span.
        let n = 49_152usize;
        let payload_4: Vec<u8> = (0..n * 4).map(|i| (i * 31 % 251) as u8).collect();
        let payload_8: Vec<u8> = (0..n * 8).map(|i| (i * 31 % 251) as u8).collect();

        let run = |name: &str, f: &mut dyn FnMut() -> usize, bytes_per_iter: usize| {
            // Warm up, then time enough iterations for a stable figure.
            for _ in 0..20 {
                f();
            }
            let iters = 400;
            let t0 = std::time::Instant::now();
            let mut total = 0usize;
            for _ in 0..iters {
                total += f();
            }
            let dt = t0.elapsed().as_secs_f64();
            println!(
                "{name:<22} {:8.1} MS/s   {:7.1} MB/s",
                total as f64 / dt / 1e6,
                (iters * bytes_per_iter) as f64 / dt / 1e6
            );
        };

        run(
            "int16 decode",
            &mut || {
                parser_i16
                    .parse_iq_samples(&meta_i16, &payload_4)
                    .unwrap()
                    .len()
            },
            payload_4.len(),
        );
        run(
            "float16 decode",
            &mut || {
                parser_f16
                    .parse_iq_samples(&meta_plain, &payload_4)
                    .unwrap()
                    .len()
            },
            payload_4.len(),
        );
        run(
            "float32 decode",
            &mut || {
                parser_f32
                    .parse_iq_samples(&meta_plain, &payload_8)
                    .unwrap()
                    .len()
            },
            payload_8.len(),
        );
    }
    use super::*;

    // The per-scalar implementation preceding the bulk conversion, updated to
    // apply the same finite-value sanitization (`NaN`/`Inf` -> `+0.0`). Keep
    // this independent reference for exact tests and the opt-in A/B meter.
    fn scalar_float16_iq(data: &[u8]) -> Vec<Complex32> {
        let sanitize = |v: f32| if v.is_finite() { v } else { 0.0 };
        data.as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| {
                Complex32::new(
                    sanitize(f16::from_le_bytes([chunk[0], chunk[1]]).to_f32()),
                    sanitize(f16::from_le_bytes([chunk[2], chunk[3]]).to_f32()),
                )
            })
            .collect()
    }

    fn assert_float16_iq_matches_scalar(data: &[u8]) {
        let parser = StreamFormat::Float16;
        let parser = StreamParser::new(parser, None).unwrap();
        let actual = parser.parse_iq_float16_optimized(data).unwrap();
        let expected = scalar_float16_iq(data);
        assert_eq!(actual.len(), expected.len());
        for (index, (a, e)) in actual.iter().zip(&expected).enumerate() {
            assert_eq!(a.re.to_bits(), e.re.to_bits(), "I sample {index}");
            assert_eq!(a.im.to_bits(), e.im.to_bits(), "Q sample {index}");
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "half SIMD conversion uses hardware intrinsics / inline assembly"
    )]
    fn float16_bulk_matches_every_half_bit_pattern_at_both_alignments() {
        // Exhaust all 65,536 representations, including both zeros,
        // subnormals, infinities, and signed quiet/signaling NaN payloads.
        // Non-finite values are sanitized to +0.0; compare bits rather than
        // float equality so signed-zero and sanitization behavior are exact.
        let payload: Vec<u8> = (0..=u16::MAX).flat_map(u16::to_le_bytes).collect();
        for offset in 0..2 {
            let mut storage = vec![0; payload.len() + offset];
            storage[offset..].copy_from_slice(&payload);
            assert_eq!(storage[offset..].as_ptr() as usize % 2, offset);
            assert_float16_iq_matches_scalar(&storage[offset..]);
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "half SIMD conversion uses hardware intrinsics / inline assembly"
    )]
    fn float16_bulk_handles_odd_pair_counts_and_partial_trailing_bytes() {
        let patterns = [
            0x0000u16, 0x8000, 0x0001, 0x8001, 0x03ff, 0x83ff, 0x0400, 0x8400, 0x3c00, 0xbc00,
            0x7bff, 0xfbff, 0x7c00, 0xfc00, 0x7e00, 0xfe00, 0x7c01, 0xfc01, 0x7fff, 0xffff,
        ];
        for pairs in [0, 1, 2, 3, 7, 255, 256, 257, 511, 512, 513] {
            for offset in 0..2 {
                for trailing in 0..4 {
                    let mut storage = vec![0; offset + pairs * 4 + trailing];
                    for (n, bytes) in storage[offset..offset + pairs * 4]
                        .as_chunks_mut::<2>()
                        .0
                        .iter_mut()
                        .enumerate()
                    {
                        *bytes = patterns[n % patterns.len()].to_le_bytes();
                    }
                    storage[offset + pairs * 4..].fill(0xff);
                    assert_float16_iq_matches_scalar(&storage[offset..]);
                }
            }
        }
    }

    /// Compare the production bulk parser against its preceding scalar
    /// implementation in one binary. Nothing outside these decode calls
    /// is timed. Run without concurrent builds or decoder benchmarks:
    /// `cargo test --release --lib float16_bulk_throughput_meter -- --ignored --nocapture`.
    #[test]
    #[ignore = "A/B throughput meter, run with --release and --nocapture"]
    fn float16_bulk_throughput_meter() {
        use std::hint::black_box;

        const ITERATIONS: usize = 20_000;
        let parser = StreamParser::new(StreamFormat::Float16, None).unwrap();
        let time = |decode: &mut dyn FnMut() -> Vec<Complex32>| {
            for _ in 0..2000 {
                black_box(decode());
            }
            let started = Instant::now();
            for _ in 0..ITERATIONS {
                black_box(decode());
            }
            started.elapsed().as_secs_f64()
        };
        for pairs in [49_152, 65_535] {
            for offset in 0..2 {
                let mut storage = vec![0; offset + pairs * 4];
                for (n, bytes) in storage[offset..]
                    .as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .enumerate()
                {
                    // Finite signed values with varied exponents and
                    // mantissas, representative of IQ amplitude samples.
                    *bytes = (((n as u16).wrapping_mul(37) % 0x7c00) | ((n as u16 & 1) << 15))
                        .to_le_bytes();
                }
                let payload = &storage[offset..];
                for round in 0..3 {
                    let mut scalar = || scalar_float16_iq(black_box(payload));
                    let mut bulk = || {
                        parser
                            .parse_iq_float16_optimized(black_box(payload))
                            .unwrap()
                    };
                    let (before, after) = if round % 2 == 0 {
                        (time(&mut scalar), time(&mut bulk))
                    } else {
                        let after = time(&mut bulk);
                        (time(&mut scalar), after)
                    };
                    println!(
                        "float16 pairs={pairs} offset={offset} round={round} scalar={before:.6}s bulk={after:.6}s reduction={:.1}% throughput={:.1} MS/s",
                        (1.0 - after / before) * 100.0,
                        pairs as f64 * ITERATIONS as f64 / after / 1e6,
                    );
                }
            }
        }
    }

    /// A minimal int16 IQ header for `n` pairs, without its terminator.
    fn scan_header(n: usize) -> Vec<u8> {
        format!(
            r#"{{"startTime":0.0,"endTime":0.001,"startFrequency":95e6,"endFrequency":105e6,"sampleFrequency":15360000.0,"samples":{n},"unit":"volt","payload":"iq","minPower":-120,"maxPower":0,"sampleSize":2}}"#
        )
        .into_bytes()
    }

    /// The scan's framing contract on the hardware-verified wire format:
    /// the header's text, both separator bytes spent, and the payload
    /// starting right after them. A lone terminator of either kind is
    /// still accepted, and consumes exactly one byte — a payload whose
    /// first byte is `0x1E` must not be eaten as a second separator.
    #[test]
    fn the_scan_frames_the_two_byte_separator_and_lone_terminators() {
        let header = scan_header(2);
        let mut wire = header.clone();
        wire.extend_from_slice(&[ASCII_LINE_FEED, ASCII_RECORD_SEPARATOR, 1, 2, 3]);
        let HeaderScan::Header {
            metadata,
            json,
            payload_start,
            rejected,
        } = scan_packet_header(&wire)
        else {
            panic!("a complete header must be found");
        };
        assert_eq!(metadata.samples, 2);
        assert_eq!(&wire[json], &header[..]);
        assert_eq!(payload_start, header.len() + 2);
        assert_eq!(rejected, 0);

        for lone in [ASCII_LINE_FEED, ASCII_RECORD_SEPARATOR] {
            let mut wire = header.clone();
            wire.extend_from_slice(&[lone, ASCII_RECORD_SEPARATOR, 0x42]);
            let HeaderScan::Header { payload_start, .. } = scan_packet_header(&wire) else {
                panic!("a complete header must be found");
            };
            // LF+RS is the two-byte separator; RS+RS is a lone RS and a
            // payload that happens to start with 0x1E.
            let expected = if lone == ASCII_LINE_FEED {
                header.len() + 2
            } else {
                header.len() + 1
            };
            assert_eq!(payload_start, expected, "lone terminator {lone:#04x}");
        }
    }

    /// A stray `{` from binary payload ahead of a real header shares the
    /// header's terminator. The resync must step one byte past the stray
    /// brace, not past the terminator — the coarser skip jumps straight
    /// over the header.
    #[test]
    fn a_stray_brace_sharing_the_terminator_does_not_hide_the_header() {
        let header = scan_header(4);
        let mut wire = vec![0x00, b'{', 0x7F, b'{', 0x01];
        let header_at = wire.len();
        wire.extend_from_slice(&header);
        wire.extend_from_slice(&[ASCII_LINE_FEED, ASCII_RECORD_SEPARATOR]);
        let HeaderScan::Header { json, rejected, .. } = scan_packet_header(&wire) else {
            panic!("the real header must be found");
        };
        assert_eq!(json, header_at..header_at + header.len());
        assert_eq!(rejected, 2, "both stray braces were tried and rejected");
    }

    /// Regions with no header in them are spent whole, and an
    /// unterminated candidate is kept while everything before it goes.
    #[test]
    fn the_scan_spends_headerless_regions_and_keeps_an_unfinished_candidate() {
        let mut wire = b"{not a header}\n{nor this}\x1e".to_vec();
        let junk_len = wire.len();
        wire.extend_from_slice(&scan_header(1));
        wire.push(ASCII_RECORD_SEPARATOR);
        let HeaderScan::Header { json, rejected, .. } = scan_packet_header(&wire) else {
            panic!("the header after the junk must be found");
        };
        assert_eq!(json.start, junk_len);
        assert_eq!(rejected, 2);

        // The candidate at index 7 has no terminator yet: kept, with the
        // junk region and the garbage before it spent.
        let partial = b"{junk}\n\x00{\"startTime\":0.0";
        let HeaderScan::Incomplete {
            skippable,
            rejected,
        } = scan_packet_header(partial)
        else {
            panic!("an unterminated header is not complete");
        };
        assert_eq!(skippable, 8);
        assert_eq!(rejected, 1);

        // No candidate at all: everything is spent.
        let HeaderScan::Incomplete {
            skippable,
            rejected,
        } = scan_packet_header(b"no brace here")
        else {
            panic!("no header without a brace");
        };
        assert_eq!(skippable, 13);
        assert_eq!(rejected, 0);
        assert!(matches!(
            scan_packet_header(b""),
            HeaderScan::Incomplete {
                skippable: 0,
                rejected: 0
            }
        ));
    }

    /// A well-formed header in a schema the crate does not know is told
    /// apart from corruption, so it can be reported rather than silently
    /// counted with the garbage a resync skips.
    #[test]
    fn a_well_formed_header_of_another_schema_is_a_schema_mismatch() {
        let mismatch = |candidate: &[u8]| {
            let error = serde_json::from_slice::<PacketMetadata>(candidate)
                .expect_err("not a header this crate reads");
            is_schema_mismatch(candidate, &error)
        };
        // Missing every required field; an unknown payload kind.
        assert!(mismatch(br#"{"timestamp":1.0,"rate":15360000}"#));
        let header = String::from_utf8(scan_header(1)).unwrap();
        assert!(mismatch(
            header.replace(r#""iq""#, r#""quantum""#).as_bytes()
        ));
        // Corruption, and a shape error followed by junk, are not.
        assert!(!mismatch(b"{junk}"));
        assert!(!mismatch(br#"{"samples":"x" \x00\x01"#));
        assert!(!mismatch(b"{}trailing"));

        // A mismatched candidate is still rejected, and the scan goes on
        // to the real header behind it.
        let mut wire = br#"{"timestamp":1.0}"#.to_vec();
        wire.push(ASCII_LINE_FEED);
        let header_at = wire.len();
        wire.extend_from_slice(&scan_header(1));
        wire.push(ASCII_LINE_FEED);
        let HeaderScan::Header { json, rejected, .. } = scan_packet_header(&wire) else {
            panic!("the header after the mismatch must be found");
        };
        assert_eq!(json.start, header_at);
        assert_eq!(rejected, 1);
    }

    /// Brace-dense garbage without a terminator is the shape that made a
    /// per-candidate terminator search quadratic; every candidate here
    /// shares one terminator and is tried exactly once.
    #[test]
    fn brace_dense_garbage_is_tried_once_per_candidate() {
        let braces = 4096;
        let mut wire = vec![b'{'; braces];
        wire.push(ASCII_LINE_FEED);
        let header_at = wire.len();
        wire.extend_from_slice(&scan_header(1));
        wire.extend_from_slice(&[ASCII_LINE_FEED, ASCII_RECORD_SEPARATOR]);
        let HeaderScan::Header { json, rejected, .. } = scan_packet_header(&wire) else {
            panic!("the header after the garbage must be found");
        };
        assert_eq!(json.start, header_at);
        assert_eq!(rejected, braces);
    }

    fn iq_packet_bytes(samples: &[i16], scale: Option<f64>) -> Vec<u8> {
        let pairs = samples.len() / 2;
        let mut json = format!(
            r#"{{"startTime":0.0,"endTime":1.0,"startFrequency":0.0,"endFrequency":1.0,"samples":{},"unit":"generic","payload":"iq","minPower":-100,"maxPower":0,"sampleSize":2"#,
            pairs
        );
        if let Some(s) = scale {
            json.push_str(&format!(r#","scale":{}"#, s));
        }
        json.push('}');

        let mut out = json.into_bytes();
        out.push(ASCII_RECORD_SEPARATOR);
        for &v in samples {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    #[test]
    fn test_streaming_performance_stats_default_zero() {
        let stats = StreamingPerformanceStats::default();
        assert_eq!(stats.packets_parsed, 0);
        assert_eq!(stats.bytes_processed, 0);
        assert_eq!(stats.samples_decoded, 0);
        assert_eq!(stats.parse_errors, 0);
    }

    /// Build a minimal `PacketMetadata` JSON literal with a custom
    /// `samples` value. Used by the deserializer tests below.
    fn packet_metadata_json(samples_field: &str) -> String {
        format!(
            r#"{{"startTime":0.0,"endTime":1.0,"startFrequency":0.0,"endFrequency":1.0,"samples":{samples_field},"unit":"volt","payload":"iq","minPower":0,"maxPower":1,"sampleSize":2}}"#
        )
    }

    #[test]
    fn spectrum_bins_match_scalar_values_with_unaligned_payloads() {
        let mut meta: PacketMetadata = serde_json::from_str(&packet_metadata_json("257")).unwrap();
        meta.payload = PayloadType::Spectra;
        meta.scale = Some(16384.);
        for format in [
            StreamFormat::Int16,
            StreamFormat::Float16,
            StreamFormat::Float32,
        ] {
            let parser = StreamParser::new(format, None).unwrap();
            let mut data = vec![0xff];
            let mut expected = Vec::new();
            for i in 0..257 {
                let value = match format {
                    StreamFormat::Int16 => {
                        let x = (i as i16).wrapping_mul(257);
                        data.extend_from_slice(&x.to_le_bytes());
                        f32::from(x) / 16384.
                    }
                    StreamFormat::Float16 => {
                        let x = f16::from_bits((i as u16).wrapping_mul(255));
                        data.extend_from_slice(&x.to_le_bytes());
                        x.to_f32()
                    }
                    StreamFormat::Float32 => {
                        let x = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1.5, 0.75][i % 5];
                        data.extend_from_slice(&x.to_le_bytes());
                        x
                    }
                    StreamFormat::Json => unreachable!(),
                };
                expected.push(Complex32::new(
                    if value.is_finite() { value } else { 0.0 },
                    0.,
                ));
            }
            assert_eq!(
                parser.parse_spectrum_samples(&meta, &data[1..]).unwrap(),
                expected
            );
            assert!(
                parser
                    .parse_spectrum_samples(&meta, &[])
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn samples_field_deserializes_from_count() {
        let json = packet_metadata_json("1024");
        let m: PacketMetadata = serde_json::from_str(&json).expect("count form must parse");
        assert_eq!(m.samples, 1024);
    }

    #[test]
    fn samples_field_deserializes_from_array() {
        // Four floats -> array length 4. parse_json_chunk would later
        // overwrite this with the decoded Complex32 count (2 IQ pairs),
        // but the deserializer alone just captures the raw length.
        let json = packet_metadata_json("[1.5, -2.5, 3.5, -4.5]");
        let m: PacketMetadata = serde_json::from_str(&json).expect("array form must parse");
        assert_eq!(m.samples, 4);
    }

    #[test]
    fn samples_field_rejects_unsupported_shapes() {
        for bad in ["true", "\"abc\"", "null", "{\"x\":1}"] {
            let json = packet_metadata_json(bad);
            assert!(
                serde_json::from_str::<PacketMetadata>(&json).is_err(),
                "expected serde error for samples={bad}"
            );
        }
    }

    #[test]
    fn samples_field_rejects_negative_count() {
        let json = packet_metadata_json("-1");
        assert!(serde_json::from_str::<PacketMetadata>(&json).is_err());
    }

    /// The per-packet `scale` is the server's encode multiplier
    /// (`int16 = value * scale`), so decoding divides. Verified on live
    /// hardware: a dBm spectra stream with `"scale":100` carries raw
    /// values like `-11378` = −113.78 dBm. The earlier decoder
    /// multiplied instead — wrong by a factor of scale².
    #[test]
    fn test_int16_uses_metadata_scale() {
        let scale = 16384.0_f64;
        let payload = iq_packet_bytes(&[16384, -16384, 32767, -32768], Some(scale));
        let mut parser = StreamParser::new(StreamFormat::Int16, None).unwrap();
        let packets = parser.process_data(&Bytes::from(payload)).unwrap();
        assert_eq!(packets.len(), 1);
        let s = &packets[0].samples;
        assert_eq!(s.len(), 2);
        assert!((s[0].re - 1.0).abs() < 1e-6, "16384 / 16384 = 1.0");
        assert!((s[0].im - -1.0).abs() < 1e-6);
        assert!((s[1].re - (32767.0 / scale as f32)).abs() < 1e-6);

        let stats = parser.stats();
        assert_eq!(stats.packets_parsed, 1);
        assert_eq!(stats.samples_decoded, 2);
        assert!(stats.parse_errors == 0);
    }

    #[test]
    fn test_int16_default_scale_when_metadata_missing() {
        let payload = iq_packet_bytes(&[16384, -16384], None);
        let mut parser = StreamParser::new(StreamFormat::Int16, None).unwrap();
        let packets = parser.process_data(&Bytes::from(payload)).unwrap();
        assert_eq!(packets.len(), 1);
        let s = &packets[0].samples[0];
        assert!((s.re - 0.5).abs() < 1e-6);
        assert!((s.im - -0.5).abs() < 1e-6);
    }

    /// The constructor `scale` is the `?scale=N` requested from the
    /// server — also an encode multiplier, so decoding divides by it.
    #[test]
    fn test_int16_constructor_scale_used_when_metadata_missing() {
        let constructor_scale = 1000.0_f64;
        let payload = iq_packet_bytes(&[1000, -1000], None);
        let mut parser = StreamParser::new(StreamFormat::Int16, Some(constructor_scale)).unwrap();
        let packets = parser.process_data(&Bytes::from(payload)).unwrap();
        let s = &packets[0].samples[0];
        assert!((s.re - 1.0).abs() < 1e-6, "1000 / 1000 = 1.0");
        assert!((s.im - -1.0).abs() < 1e-6);
    }

    /// A per-packet scale is the server's to choose, and one whose
    /// reciprocal is not a normal `f32` — `1e-40` overflows it to `inf`,
    /// `1e40` underflows it to zero — must not be decoded with: it would
    /// hand the consumer `inf`/`NaN` (0 × inf), or silence. Such a scale
    /// falls back to the one the stream was opened with.
    #[test]
    fn test_int16_scale_with_an_unusable_reciprocal_is_ignored() {
        assert!(usable_int16_encode_scale(32768.0));
        assert!(usable_int16_encode_scale(1.0));
        for bad in [
            0.0,
            -1.0,
            f64::NAN,
            f64::INFINITY,
            1e-40,
            1e-300,
            1e40,
            1e300,
        ] {
            assert!(!usable_int16_encode_scale(bad), "{bad}");
        }

        for bad in [1e-40, 1e-300, 1e40] {
            let payload = iq_packet_bytes(&[1000, 0, -1000, 32767], Some(bad));
            let mut parser = StreamParser::new(StreamFormat::Int16, Some(1000.0)).unwrap();
            let packets = parser.process_data(&Bytes::from(payload)).unwrap();
            let s = &packets[0].samples;
            assert!(
                s.iter().all(|c| c.re.is_finite() && c.im.is_finite()),
                "scale {bad}: {s:?}"
            );
            assert!((s[0].re - 1.0).abs() < 1e-6, "decoded with ?scale=1000");
            assert_eq!(s[0].im, 0.0);
        }

        // With no usable stream scale either, the full-scale default.
        let payload = iq_packet_bytes(&[16384, -16384], Some(1e-40));
        let mut parser = StreamParser::new(StreamFormat::Int16, Some(f64::NAN)).unwrap();
        let packets = parser.process_data(&Bytes::from(payload)).unwrap();
        assert!((packets[0].samples[0].re - 0.5).abs() < 1e-6);
    }

    /// The payload cap is what bounds the memory one header can claim: a
    /// packet just over it is a loss and nothing is buffered for it, while
    /// the largest packets a V6 really sends sit far below it.
    #[test]
    fn test_payload_cap_sits_between_real_packets_and_a_hostile_one() {
        // 49 152 float32 IQ pairs: the largest IQ packet seen live.
        const { assert!(49_152 * 8 * 16 <= StreamParser::MAX_BINARY_PAYLOAD) };
        const { assert!(StreamParser::MAX_BINARY_PAYLOAD <= 32 * 1024 * 1024) };

        let pairs = StreamParser::MAX_BINARY_PAYLOAD / 4 + 1;
        let mut wire = format!(
            r#"{{"startTime":0.0,"endTime":1.0,"startFrequency":0.0,"endFrequency":1.0,"samples":{pairs},"unit":"volt","payload":"iq","minPower":-100,"maxPower":0,"sampleSize":2}}"#
        )
        .into_bytes();
        wire.push(ASCII_RECORD_SEPARATOR);
        wire.extend(iq_packet_bytes(&[1, 2], None));
        let mut parser = StreamParser::new(StreamFormat::Int16, None).unwrap();
        let items = parser
            .process_data_recovering(&Bytes::from(wire))
            .expect("an oversized packet is a loss, not a dead stream");
        assert!(matches!(items[0], ParsedItem::Lost(_)), "{items:?}");
        assert!(
            matches!(&items[1], ParsedItem::Packet(p) if p.samples.len() == 1),
            "the packet behind it is found: {items:?}"
        );
        assert!(parser.pending().is_empty(), "nothing waits for the payload");
    }

    /// A header that parses but whose body cannot be decoded must be
    /// skipped: leaving it buffered made every later call fail on the
    /// same bytes while the buffer grew without bound.
    #[test]
    fn test_undecodable_packet_is_skipped() {
        let mut parser = StreamParser::new(StreamFormat::Float32, None).unwrap();
        // 40M IQ samples at 8 bytes each is 320 MB, over the payload cap.
        let oversized = r#"{"startTime":0.0,"endTime":1.0,"startFrequency":0.0,"endFrequency":1.0,"samples":40000000,"unit":"volt","payload":"iq","minPower":0,"maxPower":1,"sampleSize":2}"#;
        let mut payload = oversized.as_bytes().to_vec();
        payload.push(ASCII_RECORD_SEPARATOR);
        assert!(parser.process_data(&Bytes::from(payload)).is_err());

        // Stray non-header bytes after the rejected header are scanned past
        // without permanently black-holing subsequent valid packets.
        let junk = vec![b'x'; 4096];
        assert!(parser.process_data(&Bytes::from(junk)).unwrap().is_empty());

        // The bad header is gone, so a good packet parses on the next call
        // without touching any private parser state.
        let good = r#"{"startTime":0.0,"endTime":1.0,"startFrequency":0.0,"endFrequency":1.0,"samples":1,"unit":"volt","payload":"iq","minPower":0,"maxPower":1,"sampleSize":2}"#;
        let mut payload = good.as_bytes().to_vec();
        payload.push(ASCII_RECORD_SEPARATOR);
        for v in [0.25f32, -0.25] {
            payload.extend_from_slice(&v.to_le_bytes());
        }
        let packets = parser.process_data(&Bytes::from(payload)).unwrap();
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].samples[0], Complex32::new(0.25, -0.25));
        assert_eq!(parser.stats().parse_errors, 1);
    }

    #[test]
    fn recovering_parser_resyncs_after_corrupt_terabyte_header_without_black_holing_stream() {
        let mut parser = StreamParser::new(StreamFormat::Float32, None).unwrap();
        let corrupt = r#"{"startTime":0.0,"endTime":1.0,"startFrequency":0.0,"endFrequency":1.0,"samples":1000000000000,"unit":"volt","payload":"iq","minPower":0,"maxPower":1,"sampleSize":2}"#;
        let good = r#"{"startTime":1.0,"endTime":2.0,"startFrequency":0.0,"endFrequency":1.0,"samples":1,"unit":"volt","payload":"iq","minPower":0,"maxPower":1,"sampleSize":2}"#;

        let mut wire = corrupt.as_bytes().to_vec();
        wire.push(ASCII_RECORD_SEPARATOR);
        wire.extend_from_slice(b"corrupt-tail-bytes");
        wire.extend_from_slice(good.as_bytes());
        wire.push(ASCII_RECORD_SEPARATOR);
        wire.extend_from_slice(&0.5f32.to_le_bytes());
        wire.extend_from_slice(&(-0.5f32).to_le_bytes());

        let items = parser.process_data_recovering(&Bytes::from(wire)).unwrap();
        assert_eq!(items.len(), 2);
        assert!(matches!(items[0], ParsedItem::Lost(_)));
        match &items[1] {
            ParsedItem::Packet(pkt) => {
                assert_eq!(pkt.samples, vec![Complex32::new(0.5, -0.5)]);
            }
            other => panic!("expected recovered packet, got {other:?}"),
        }
    }

    #[test]
    fn binary_float32_iq_sanitizes_nan_and_infinity() {
        let header = r#"{"startTime":0.0,"endTime":1.0,"startFrequency":0.0,"endFrequency":1.0,"samples":2,"unit":"volt","payload":"iq","minPower":0,"maxPower":1,"sampleSize":2}"#;

        let mut f32_parser = StreamParser::new(StreamFormat::Float32, None).unwrap();
        let mut f32_wire = header.as_bytes().to_vec();
        f32_wire.push(ASCII_RECORD_SEPARATOR);
        for v in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.75f32] {
            f32_wire.extend_from_slice(&v.to_le_bytes());
        }
        let pkts = f32_parser.process_data(&Bytes::from(f32_wire)).unwrap();
        assert_eq!(
            pkts[0].samples,
            vec![Complex32::new(0.0, 0.0), Complex32::new(0.0, 0.75)]
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "half SIMD conversion uses hardware intrinsics / inline assembly"
    )]
    fn binary_float16_iq_sanitizes_nan_and_infinity() {
        let header = r#"{"startTime":0.0,"endTime":1.0,"startFrequency":0.0,"endFrequency":1.0,"samples":2,"unit":"volt","payload":"iq","minPower":0,"maxPower":1,"sampleSize":2}"#;

        let mut f16_parser = StreamParser::new(StreamFormat::Float16, None).unwrap();
        let mut f16_wire = header.as_bytes().to_vec();
        f16_wire.push(ASCII_RECORD_SEPARATOR);
        for v in [
            f16::NAN,
            f16::INFINITY,
            f16::NEG_INFINITY,
            f16::from_f32(-0.5),
        ] {
            f16_wire.extend_from_slice(&v.to_le_bytes());
        }
        let pkts = f16_parser.process_data(&Bytes::from(f16_wire)).unwrap();
        assert_eq!(
            pkts[0].samples,
            vec![Complex32::new(0.0, 0.0), Complex32::new(0.0, -0.5)]
        );
    }

    /// A compressed spectra packet carries no byte length, so framing it
    /// at its uncompressed size swallowed the IQ packets behind it. It is
    /// now reported skipped where it sat — skipped, not lost: it held no
    /// IQ — and the scan resyncs on the next header, stray braces and
    /// separators in its bitstream included.
    #[test]
    fn a_compressed_spectra_packet_is_skipped_without_costing_the_iq_behind_it() {
        let mut parser = StreamParser::new(StreamFormat::Int16, None).unwrap();
        let mut wire = iq_packet_bytes(&[100, -100], Some(1.0));
        // 4 frames of 64 bins would be 512 bytes uncompressed; the
        // bitstream is 12, and holds what a header scan looks for.
        let spectra = r#"{"startTime":0.0,"endTime":1.0,"startFrequency":0.0,"endFrequency":1.0,"samples":4,"unit":"dbm","payload":"spectra","minPower":-120,"maxPower":0,"sampleSize":64,"sampleDepth":1,"compression":3}"#;
        wire.extend_from_slice(spectra.as_bytes());
        wire.push(ASCII_RECORD_SEPARATOR);
        wire.extend_from_slice(&[
            0x93, b'{', 0x0A, 0x1E, 0xA5, b'{', b'"', 0x0A, 0x55, 0x1E, 0x00, 0xFF,
        ]);
        wire.extend_from_slice(&iq_packet_bytes(&[200, -200], Some(1.0)));
        wire.extend_from_slice(&iq_packet_bytes(&[300, -300], Some(1.0)));

        let items = parser.process_data_recovering(&Bytes::from(wire)).unwrap();
        let shape: Vec<Option<f32>> = items
            .iter()
            .map(|item| match item {
                ParsedItem::Packet(p) => Some(p.samples[0].re),
                ParsedItem::Lost(_) | ParsedItem::Skipped { .. } => None,
            })
            .collect();
        assert_eq!(shape, [Some(100.0), None, Some(200.0), Some(300.0)]);
        let ParsedItem::Skipped { payload, reason } = &items[1] else {
            panic!("a non-IQ packet costs no IQ: {:?}", items[1]);
        };
        assert_eq!(*payload, PayloadType::Spectra);
        assert!(reason.to_string().contains("no byte length"), "{reason}");
        assert!(parser.pending().is_empty());
    }

    /// An uncompressed spectra packet still frames at its full size.
    #[test]
    fn an_uncompressed_spectra_packet_still_frames_at_its_size() {
        let parser = StreamParser::new(StreamFormat::Int16, None).unwrap();
        let mut metadata = iq_packet(0.0, 1.0).metadata;
        metadata.payload = PayloadType::Spectra;
        metadata.samples = 4;
        metadata.sample_size = 64;
        for compression in [None, Some(0)] {
            metadata.compression = compression;
            assert_eq!(parser.calculate_binary_size(&metadata).unwrap(), 512);
        }
    }

    /// Rice codes for `values`, per RTSA File Format 4's bit-packing table
    /// (tier 0 only: magnitudes up to 3).
    #[cfg(feature = "file")]
    fn rice_tier0(values: &[i32]) -> Vec<u8> {
        let nibbles: Vec<u8> = values
            .iter()
            .map(|&v| {
                assert!(v.abs() <= 3);
                0b1000 | ((v.unsigned_abs() as u8) << 1) | u8::from(v < 0)
            })
            .collect();
        nibbles
            .chunks(2)
            .map(|pair| (pair[0] << 4) | pair.get(1).copied().unwrap_or(0))
            .collect()
    }

    /// The wavelet grid is frames × bins. It was sized from
    /// `sqrt(sample_size × depth)`, ignoring the frame count: 2 frames of
    /// 8 bins came out as a 2 × 4 grid, half the packet's bins gone.
    #[cfg(feature = "file")]
    #[test]
    fn compressed_spectra_decode_to_every_bin_of_every_frame() {
        use crate::decompression::Decompressor;
        let parser = StreamParser::new(StreamFormat::Float32, None).unwrap();
        let mut metadata = iq_packet(0.0, 1.0).metadata;
        metadata.payload = PayloadType::Spectra;
        metadata.samples = 2;
        metadata.sample_size = 8;
        metadata.compression = Some(1);
        let coefficients: Vec<i32> = (0..16).map(|i| (i % 7) - 3).collect();
        let bitstream = rice_tier0(&coefficients);

        let bytes = parser
            .decompress_spectrum_data(&bitstream, 1, &metadata)
            .unwrap();
        let decoded: Vec<f32> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect();
        assert_eq!(decoded.len(), 16);
        let expected = Decompressor::new().decompress(&bitstream, 1, 2, 8).unwrap();
        assert_eq!(decoded, expected);
    }

    #[cfg(feature = "file")]
    #[test]
    fn compressed_spectra_of_undocumented_shape_are_refused() {
        let parser = StreamParser::new(StreamFormat::Float32, None).unwrap();
        let bitstream = rice_tier0(&[1; 64]);
        let mut metadata = iq_packet(0.0, 1.0).metadata;
        metadata.payload = PayloadType::Spectra;
        metadata.sample_size = 4;
        metadata.compression = Some(1);

        // More than one 16-spectrum wavelet block.
        metadata.samples = 17;
        assert!(
            parser
                .decompress_spectrum_data(&bitstream, 1, &metadata)
                .is_err()
        );
        // Depth planes.
        metadata.samples = 2;
        metadata.sample_depth = Some(4);
        assert!(
            parser
                .decompress_spectrum_data(&bitstream, 1, &metadata)
                .is_err()
        );
        // Histograms.
        metadata.sample_depth = None;
        metadata.payload = PayloadType::Histogram;
        assert!(
            parser
                .decompress_spectrum_data(&bitstream, 1, &metadata)
                .is_err()
        );
    }

    /// A packet that cannot be decoded costs itself, not its neighbours.
    ///
    /// The recovering entry point reports the loss where it happened and
    /// goes on to the packet after it; the strict one keeps its contract
    /// of stopping at the loss with what follows still buffered.
    #[test]
    fn a_malformed_packet_is_lost_in_place_and_parsing_continues() {
        fn good(v: f32) -> Vec<u8> {
            let header = r#"{"startTime":0.0,"endTime":1.0,"startFrequency":0.0,"endFrequency":1.0,"samples":1,"unit":"volt","payload":"iq","minPower":0,"maxPower":1,"sampleSize":2}"#;
            let mut out = header.as_bytes().to_vec();
            out.push(ASCII_RECORD_SEPARATOR);
            out.extend_from_slice(&v.to_le_bytes());
            out.extend_from_slice(&(-v).to_le_bytes());
            out
        }
        // A sample count whose payload size overflows: the header frames,
        // the payload cannot be sized, so the header is skipped.
        let bad = format!(
            r#"{{"startTime":0.0,"endTime":1.0,"startFrequency":0.0,"endFrequency":1.0,"samples":{},"unit":"volt","payload":"iq","minPower":0,"maxPower":1,"sampleSize":2}}"#,
            u64::MAX
        );
        let mut wire = good(0.25);
        wire.extend_from_slice(bad.as_bytes());
        wire.push(ASCII_RECORD_SEPARATOR);
        wire.extend(good(0.5));
        let wire = Bytes::from(wire);

        let mut parser = StreamParser::new(StreamFormat::Float32, None).unwrap();
        let items = parser.process_data_recovering(&wire).unwrap();
        let shape: Vec<&str> = items
            .iter()
            .map(|item| match item {
                ParsedItem::Packet(_) => "packet",
                ParsedItem::Lost(_) => "lost",
                ParsedItem::Skipped { .. } => "skipped",
            })
            .collect();
        assert_eq!(shape, vec!["packet", "lost", "packet"]);
        let ParsedItem::Packet(last) = &items[2] else {
            unreachable!()
        };
        assert_eq!(last.samples[0], Complex32::new(0.5, -0.5));
        assert_eq!(parser.stats().parse_errors, 1);

        let mut strict = StreamParser::new(StreamFormat::Float32, None).unwrap();
        assert!(strict.process_data(&wire).is_err());
        let rest = strict.process_data(&Bytes::new()).unwrap();
        assert_eq!(rest.len(), 1, "the packet after the loss stays buffered");
        assert_eq!(rest[0].samples[0], Complex32::new(0.5, -0.5));
    }

    /// Real Aaronia servers separate the JSON header from the binary
    /// payload with TWO bytes — `{json}\n\x1e<binary>` — verified on live
    /// SpectranV6 hardware across formats and payload types. Consuming
    /// only the LF shifted every binary sample by one byte (garbage
    /// amplitudes that still "parsed" cleanly).
    #[test]
    fn test_lf_rs_two_byte_separator() {
        let header = r#"{"startTime":0.0,"endTime":1.0,"startFrequency":0.0,"endFrequency":1.0,"samples":2,"unit":"volt","payload":"iq","minPower":0,"maxPower":1,"sampleSize":2}"#;
        let mut payload = header.as_bytes().to_vec();
        payload.push(ASCII_LINE_FEED);
        payload.push(ASCII_RECORD_SEPARATOR);
        for v in [0.25f32, -0.25, 0.5, -0.5] {
            payload.extend_from_slice(&v.to_le_bytes());
        }

        let mut parser = StreamParser::new(StreamFormat::Float32, None).unwrap();
        let packets = parser.process_data(&Bytes::from(payload)).unwrap();
        assert_eq!(packets.len(), 1);
        let s = &packets[0].samples;
        assert_eq!(s.len(), 2);
        assert!(
            (s[0].re - 0.25).abs() < 1e-6,
            "first float must not be byte-shifted by the RS: got {}",
            s[0].re
        );
        assert!((s[1].im - -0.5).abs() < 1e-6);
        assert_eq!(parser.stats().parse_errors, 0);
    }

    /// Chunk boundary between the LF and the RS must not cause a
    /// mis-parse: nothing is consumed until the full payload arrives, so
    /// the re-parse after the next chunk sees both separator bytes.
    #[test]
    fn test_lf_rs_separator_split_across_chunks() {
        let header = r#"{"startTime":0.0,"endTime":1.0,"startFrequency":0.0,"endFrequency":1.0,"samples":1,"unit":"volt","payload":"iq","minPower":0,"maxPower":1,"sampleSize":2}"#;
        let mut chunk1 = header.as_bytes().to_vec();
        chunk1.push(ASCII_LINE_FEED);
        let mut chunk2 = vec![ASCII_RECORD_SEPARATOR];
        for v in [0.75f32, -0.75] {
            chunk2.extend_from_slice(&v.to_le_bytes());
        }

        let mut parser = StreamParser::new(StreamFormat::Float32, None).unwrap();
        assert!(
            parser
                .process_data(&Bytes::from(chunk1))
                .unwrap()
                .is_empty(),
            "no packet before the payload arrives"
        );
        let packets = parser.process_data(&Bytes::from(chunk2)).unwrap();
        assert_eq!(packets.len(), 1);
        assert!((packets[0].samples[0].re - 0.75).abs() < 1e-6);
    }

    /// Spectra packets hold `samples` frames × `sampleSize` bins. Live
    /// hardware sends e.g. samples=64, sampleSize=820 with exactly
    /// 64·820·4 payload bytes; the earlier size formula ignored the
    /// frame count and truncated every multi-frame packet.
    #[test]
    fn test_spectra_multi_frame_payload_size() {
        let header = r#"{"startTime":0.0,"endTime":1.0,"startFrequency":100.0,"endFrequency":200.0,"samples":3,"unit":"dBm","payload":"spectra","minPower":-120,"maxPower":-20,"sampleSize":4,"sampleDepth":1}"#;
        let mut payload = header.as_bytes().to_vec();
        payload.push(ASCII_LINE_FEED);
        payload.push(ASCII_RECORD_SEPARATOR);
        // 3 frames × 4 bins of float32.
        for i in 0..12 {
            payload.extend_from_slice(&(-100.0f32 - i as f32).to_le_bytes());
        }
        // Follow with a second packet to prove the first consumed exactly
        // the right number of bytes (no over/under-read desync).
        let header2 = r#"{"startTime":1.0,"endTime":2.0,"startFrequency":100.0,"endFrequency":200.0,"samples":1,"unit":"dBm","payload":"spectra","minPower":-120,"maxPower":-20,"sampleSize":4,"sampleDepth":1}"#;
        payload.extend_from_slice(header2.as_bytes());
        payload.push(ASCII_LINE_FEED);
        payload.push(ASCII_RECORD_SEPARATOR);
        for i in 0..4 {
            payload.extend_from_slice(&(-50.0f32 - i as f32).to_le_bytes());
        }

        let mut parser = StreamParser::new(StreamFormat::Float32, None).unwrap();
        let packets = parser.process_data(&Bytes::from(payload)).unwrap();
        assert_eq!(packets.len(), 2, "both packets must decode");
        assert_eq!(packets[0].samples.len(), 12, "3 frames × 4 bins");
        assert!((packets[0].samples[0].re - -100.0).abs() < 1e-6);
        assert!((packets[0].samples[11].re - -111.0).abs() < 1e-6);
        assert_eq!(packets[1].samples.len(), 4);
        assert!((packets[1].samples[0].re - -50.0).abs() < 1e-6);
        assert_eq!(parser.stats().parse_errors, 0);
    }

    /// Regression from live hardware (SpectranV6 HTTP-server mission):
    /// real packet headers carry `"antenna":{"name":""}` with no position
    /// fields. When `AntennaSpec` required lat/lon/azimuth/declination,
    /// metadata deserialization failed on *every* packet and the parser
    /// resynced endlessly — zero packets ever decoded from a live device.
    /// The header below is byte-for-byte from a real capture (binary
    /// payload shortened).
    #[test]
    fn a_time_of_day_refines_the_start_only_where_it_is_the_same_instant() {
        // The live header's pair: the microsecond print is the nanosecond value, rounded.
        let coarse = crate::utils::epoch_seconds_to_nanos(1783032873.309269).unwrap();
        assert_eq!(
            refined_by_time_of_day(coarse, Some(82473.309268706)),
            Some(1_783_032_873_309_268_706)
        );
        // Absent, not a number, negative, past a day, or another time altogether: not used.
        for day_s in [
            None,
            Some(f64::NAN),
            Some(-1.0),
            Some(86_401.0),
            Some(17372.0),
            Some(82473.309272),
        ] {
            assert_eq!(refined_by_time_of_day(coarse, day_s), None, "{day_s:?}");
        }
        // A start printed to the microsecond can round across midnight, either way.
        const DAY_NS: i64 = 86_400_000_000_000;
        let midnight = 20_637 * DAY_NS;
        assert_eq!(
            refined_by_time_of_day(midnight, Some(86_399.999_999_600)),
            Some(midnight - 400)
        );
        assert_eq!(
            refined_by_time_of_day(midnight - 1_000, Some(0.000_000_300)),
            Some(midnight + 300)
        );
        // Before 1970 the day still begins at a midnight.
        assert_eq!(
            refined_by_time_of_day(-DAY_NS + 5_000_000, Some(0.005_000_100)),
            Some(-DAY_NS + 5_000_100)
        );
    }

    #[test]
    fn a_whole_number_of_seconds_never_moves_the_start() {
        // 81613 is this start's seconds of day, 2 us from it: inside the
        // agreement, but with no digits to add.
        let header = r#"{"startTime":1783032013.000002,"endTime":1783032013.001069,"startTimeDay":81613,"endTimeDay":81613,"startFrequency":175423838.71,"endFrequency":224575838.71,"sampleFrequency":61439951.213,"minPower":-2,"maxPower":2,"sampleSize":2,"sampleDepth":1,"payload":"iq","unit":"volt","scale":16384,"samples":2}"#;
        let metadata: PacketMetadata = serde_json::from_str(header).unwrap();
        assert_eq!(metadata.start_time_day, Some(81613.0));
        let coarse = crate::utils::epoch_seconds_to_nanos(metadata.start_time);
        assert_eq!(metadata.start_time_ns(), coarse);
    }

    #[test]
    fn test_metadata_accepts_partial_antenna_from_real_device() {
        let header = r#"{"startTime":1783032873.309269,"endTime":1783032873.310336,"startTimeDay":82473.309268706,"endTimeDay":82473.310335372,"startFrequency":175423838.71,"endFrequency":224575838.71,"sampleFrequency":61439951.213,"minPower":-2,"maxPower":2,"sampleSize":2,"sampleDepth":1,"payload":"iq","unit":"volt","antenna":{"name":""},"scale":16384,"samples":2}"#;
        let mut payload = header.as_bytes().to_vec();
        payload.push(ASCII_LINE_FEED);
        for v in [0.25f32, -0.25, 0.5, -0.5] {
            payload.extend_from_slice(&v.to_le_bytes());
        }

        let mut parser = StreamParser::new(StreamFormat::Float32, None).unwrap();
        let packets = parser.process_data(&Bytes::from(payload)).unwrap();
        assert_eq!(
            packets.len(),
            1,
            "real-device header with partial antenna must decode"
        );
        assert_eq!(packets[0].samples.len(), 2);
        // The start is dated by the header's time of day, to the nanosecond it states.
        assert_eq!(
            packets[0].metadata.start_time_ns(),
            Some(1_783_032_873_309_268_706)
        );
        let antenna = packets[0].metadata.antenna.as_ref().unwrap();
        assert_eq!(antenna.name, "");
        assert_eq!(
            antenna.latitude, None,
            "unreported position must be None, not a fake 0.0 coordinate"
        );
        assert_eq!(parser.stats().parse_errors, 0);
    }

    #[test]
    fn test_lf_separator_accepted() {
        let payload = {
            let mut p = iq_packet_bytes(&[1000, -1000], None);
            // Replace the RS with a LF to confirm we accept the
            // "line feed (ASCII 10)" separator.
            for b in p.iter_mut() {
                if *b == ASCII_RECORD_SEPARATOR {
                    *b = ASCII_LINE_FEED;
                    break;
                }
            }
            p
        };
        let mut parser = StreamParser::new(StreamFormat::Int16, None).unwrap();
        let packets = parser.process_data(&Bytes::from(payload)).unwrap();
        assert_eq!(packets.len(), 1);
    }

    #[test]
    fn test_stream_format_from_str() {
        assert_eq!(StreamFormat::from_str("json").unwrap(), StreamFormat::Json);
        assert_eq!(
            StreamFormat::from_str("int16").unwrap(),
            StreamFormat::Int16
        );
        assert_eq!(
            StreamFormat::from_str("float16").unwrap(),
            StreamFormat::Float16
        );
        assert_eq!(
            StreamFormat::from_str("float32").unwrap(),
            StreamFormat::Float32
        );

        assert!(StreamFormat::from_str("invalid").is_err());
    }

    #[test]
    fn test_stream_format_as_str() {
        assert_eq!(StreamFormat::Json.as_str(), "json");
        assert_eq!(StreamFormat::Int16.as_str(), "int16");
        assert_eq!(StreamFormat::Float16.as_str(), "float16");
        assert_eq!(StreamFormat::Float32.as_str(), "float32");
    }

    #[test]
    fn test_stream_parser_creation() {
        let parser = StreamParser::new(StreamFormat::Json, None);
        assert!(parser.is_ok());

        let parser = StreamParser::new(StreamFormat::Int16, Some(0.1));
        assert!(parser.is_ok());
    }

    #[test]
    fn test_stream_parser_empty_data() {
        let mut parser = StreamParser::new(StreamFormat::Json, None).unwrap();
        let empty_data = Bytes::from(vec![]);

        let result = parser.process_data(&empty_data);
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "the half crate's f16 conversion uses hardware intrinsics / inline \
                  assembly that Miri cannot interpret"
    )]
    fn test_binary_sample_scale_factors() {
        // Test int16 scale factor calculation
        let scale_factor = 1.0 / 32768.0;
        let test_val = 16384i16;
        let expected = test_val as f32 * scale_factor;
        assert!((expected - 0.5).abs() < 1e-6);

        // Test float16 to float32 conversion
        let f16_val = f16::from_f32(1.5);
        let f32_val = f16_val.to_f32();
        assert!((f32_val - 1.5).abs() < 1e-3);
    }

    #[test]
    fn test_iq_sample_pairing() {
        // Test that IQ samples are properly paired (I,Q,I,Q,...)
        let test_data = [1.0f32, 2.0f32, 3.0f32, 4.0f32];
        let iq_pairs: Vec<Complex32> = test_data
            .chunks(2)
            .map(|pair| Complex32::new(pair[0], pair[1]))
            .collect();

        assert_eq!(iq_pairs.len(), 2);
        assert_eq!(iq_pairs[0], Complex32::new(1.0, 2.0));
        assert_eq!(iq_pairs[1], Complex32::new(3.0, 4.0));
    }

    #[test]
    fn test_ascii_record_separator_constant() {
        // Test that ASCII Record Separator is correctly defined
        assert_eq!(ASCII_RECORD_SEPARATOR, 30);
        assert_eq!(ASCII_RECORD_SEPARATOR, 0x1E);
    }

    #[test]
    fn test_default_int16_scale_constant() {
        // Decoding with the fallback divides by full scale.
        assert!((1.0 / DEFAULT_INT16_ENCODE_SCALE - (1.0 / 32768.0)).abs() < 1e-10);
    }

    fn iq_packet(start_time: f64, end_time: f64) -> StreamPacket {
        let metadata = PacketMetadata {
            start_time,
            end_time,
            start_time_day: None,
            end_time_day: None,
            start_frequency: 0.0,
            end_frequency: 1e6,
            sample_frequency: Some(1e6),
            samples: 1,
            unit: "generic".to_string(),
            payload: PayloadType::Iq,
            min_power: -100,
            max_power: 0,
            sample_depth: None,
            sample_size: 2,
            scale: None,
            antenna: None,
            categories: None,
            compression: None,
        };
        StreamPacket::new(metadata, vec![Complex32::new(0.0, 0.0)])
    }

    #[test]
    fn drop_detector_first_packet_is_continuous() {
        let mut det = DropDetector::default();
        let p = iq_packet(100.0, 100.001);
        assert_eq!(det.observe(&p), DropResult::Continuous);
        assert_eq!(det.drops(), 0);
    }

    #[test]
    fn drop_detector_continuous_packets_have_no_drop() {
        let mut det = DropDetector::default();
        det.observe(&iq_packet(100.000, 100.001));
        let result = det.observe(&iq_packet(100.001, 100.002));
        assert_eq!(result, DropResult::Continuous);
        assert_eq!(det.drops(), 0);
    }

    #[test]
    fn drop_detector_flags_gap_above_tolerance() {
        let mut det = DropDetector::new(1e-3);
        det.observe(&iq_packet(100.000, 100.001));
        let result = det.observe(&iq_packet(100.100, 100.101));
        match result {
            DropResult::Drop { gap_seconds } => {
                assert!((gap_seconds - 0.099).abs() < 1e-6, "gap = {}", gap_seconds);
            }
            _ => panic!("expected Drop, got {:?}", result),
        }
        assert_eq!(det.drops(), 1);
        assert!((det.cumulative_gap_seconds() - 0.099).abs() < 1e-6);
    }

    #[test]
    fn drop_detector_reset_clears_state() {
        let mut det = DropDetector::default();
        det.observe(&iq_packet(100.0, 100.001));
        det.observe(&iq_packet(100.5, 100.501)); // drop
        assert_eq!(det.drops(), 1);
        det.reset();
        assert_eq!(det.drops(), 0);
        assert_eq!(det.cumulative_gap_seconds(), 0.0);
        // After reset, the next observation must be Continuous (no prior).
        assert_eq!(
            det.observe(&iq_packet(200.0, 200.001)),
            DropResult::Continuous
        );
    }

    /// Timestamps of packet `k` in a contiguous run of `n`-sample packets
    /// at `rate`, from a Unix-epoch-sized origin, rounded to the
    /// microsecond the way the server prints them.
    fn wire_times(k: u64, n: u64, rate: f64) -> (f64, f64) {
        const ORIGIN: f64 = 1_786_000_000.0;
        let round_us = |t: f64| format!("{t:.6}").parse::<f64>().unwrap();
        let start = ORIGIN + (k * n) as f64 / rate;
        let end = ORIGIN + ((k + 1) * n) as f64 / rate;
        (round_us(start), round_us(end))
    }

    #[test]
    fn a_lost_packet_at_61_44_msps_is_flagged() {
        // 16 384 samples at 61.44 MS/s is 267 µs: a lost packet opens a
        // gap a quarter of the old fixed 1 ms tolerance.
        const RATE: f64 = 61.44e6;
        const N: u64 = 16_384;
        let mut det = DropDetector::default();
        for k in 0..8 {
            let (s, e) = wire_times(k, N, RATE);
            assert_eq!(det.observe(&iq_packet(s, e)), DropResult::Continuous);
        }
        // Packet 8 never arrives.
        let (s, e) = wire_times(9, N, RATE);
        match det.observe(&iq_packet(s, e)) {
            DropResult::Drop { gap_seconds } => {
                assert!(
                    (gap_seconds - N as f64 / RATE).abs() < 2e-6,
                    "{gap_seconds}"
                );
            }
            other => panic!("a lost 267 µs packet went unreported: {other:?}"),
        }
        assert_eq!(det.drops(), 1);
    }

    #[test]
    fn timestamp_rounding_at_61_44_msps_is_not_a_drop() {
        // Microsecond-rounded Unix-epoch timestamps, whose residuals
        // between contiguous packets reach ±1 µs, over a small packet:
        // 1024 samples is 16.7 µs, so half a packet is only 8.3 µs.
        // Each size's residual pattern repeats every three packets (1024 samples at
        // 61.44 MS/s is exactly 1/60 000 s); 20 000 packets is the detector run long.
        // Miri interprets a thousandfold slower and this is the one test that took the
        // job past its limit, so under Miri 200 packets a size: the same path, sixty
        // times over the pattern.
        const RATE: f64 = 61.44e6;
        let packets = if cfg!(miri) { 200 } else { 20_000 };
        for n in [1024, 16_384, 65_536] {
            let mut det = DropDetector::default();
            for k in 0..packets {
                let (s, e) = wire_times(k, n, RATE);
                det.observe(&iq_packet(s, e));
            }
            assert_eq!(det.drops(), 0, "{n}-sample packets");
            assert!(det.observed_jitter_seconds() <= 1.5e-6);
        }
    }

    #[test]
    fn jittery_timestamps_raise_the_tolerance() {
        // 267 µs packets whose starts wobble ±50 µs around contiguity:
        // half a packet (133 µs) would pass them, and four times the
        // wobble (200 µs) must be the tolerance afterwards.
        const DURATION: f64 = 16_384.0 / 61.44e6;
        let packet_at = |t: f64| iq_packet(t, t + DURATION);
        let gap_of_150us = |det: &mut DropDetector, t: f64| {
            det.observe(&packet_at(t));
            det.observe(&packet_at(t + DURATION + 150e-6))
        };

        let mut calm = DropDetector::default();
        assert!(matches!(
            gap_of_150us(&mut calm, 1000.0),
            DropResult::Drop { .. }
        ));

        let mut jittery = DropDetector::default();
        let mut t = 1000.0;
        for k in 0..100 {
            jittery.observe(&packet_at(t));
            let wobble = if k % 2 == 0 { 50e-6 } else { -50e-6 };
            t += DURATION + wobble;
        }
        assert_eq!(jittery.drops(), 0);
        assert!(jittery.observed_jitter_seconds() >= 45e-6);
        assert_eq!(gap_of_150us(&mut jittery, t), DropResult::Continuous);
        // A whole lost packet still clears it.
        assert!(matches!(
            jittery.observe(&packet_at(t + 3.0 * DURATION + 150e-6)),
            DropResult::Drop { .. }
        ));
    }

    #[test]
    fn low_rate_packets_keep_the_one_millisecond_tolerance() {
        // 16 384 samples at 1 MS/s is 16.4 ms: half a packet is far above
        // 1 ms, so the ceiling is the tolerance, exactly as before.
        const DURATION: f64 = 16_384.0 / 1e6;
        let packet_at = |t: f64| iq_packet(t, t + DURATION);
        let mut det = DropDetector::default();
        det.observe(&packet_at(100.0));
        let t = 100.0 + DURATION + 0.9e-3;
        assert_eq!(det.observe(&packet_at(t)), DropResult::Continuous);
        // Jitter of 0.9 ms would put four times it at 3.6 ms; the ceiling
        // still holds a 1.1 ms gap to be a drop.
        assert!(det.observed_jitter_seconds() > 0.8e-3);
        assert!(matches!(
            det.observe(&packet_at(t + DURATION + 1.1e-3)),
            DropResult::Drop { .. }
        ));
    }

    /// A packet that starts well before the previous one ended is a
    /// broken timeline, not a contiguous one — and the step is not
    /// rounding, so it must not teach the detector to tolerate more.
    #[test]
    fn a_backward_timestamp_is_a_break_and_not_jitter() {
        const DURATION: f64 = 16_384.0 / 61.44e6;
        let packet_at = |t: f64| iq_packet(t, t + DURATION);
        let mut det = DropDetector::default();
        det.observe(&packet_at(1000.0));
        det.observe(&packet_at(1000.0 + DURATION));
        let jitter_before = det.observed_jitter_seconds();

        let back = 1000.0 + 2.0 * DURATION - 150e-6;
        match det.observe(&packet_at(back - DURATION)) {
            DropResult::Backward { overlap_seconds } => {
                assert!((overlap_seconds - (DURATION + 150e-6)).abs() < 1e-9);
            }
            other => panic!("a backward step read as {other:?}"),
        }
        assert_eq!(det.backward_steps(), 1);
        assert_eq!(det.drops(), 0);
        assert_eq!(det.cumulative_gap_seconds(), 0.0);
        assert_eq!(det.observed_jitter_seconds(), jitter_before);

        // The timeline resumes from the packet that stepped back.
        assert_eq!(det.observe(&packet_at(back)), DropResult::Continuous);
    }

    /// Losing a packet does not change how the server stamps the ones
    /// after it, so re-seeding across the loss keeps the calibration a
    /// jittery server needs; forgetting it turned every later residual
    /// above half a packet into a false drop.
    #[test]
    fn a_resync_keeps_the_jitter_calibration() {
        const DURATION: f64 = 16_384.0 / 61.44e6;
        let packet_at = |t: f64| iq_packet(t, t + DURATION);
        let mut det = DropDetector::default();
        let mut t = 1000.0;
        for k in 0..100 {
            det.observe(&packet_at(t));
            let wobble = if k % 2 == 0 { 50e-6 } else { -50e-6 };
            t += DURATION + wobble;
        }
        let learned = det.observed_jitter_seconds();
        assert!(learned >= 45e-6);

        det.resync();
        assert_eq!(det.observed_jitter_seconds(), learned);
        det.observe(&packet_at(t));
        // 150 µs is past half a packet (133 µs) and inside four times the
        // learned wobble.
        assert_eq!(
            det.observe(&packet_at(t + DURATION + 150e-6)),
            DropResult::Continuous
        );

        det.reset();
        assert_eq!(det.observed_jitter_seconds(), 0.0);
    }
}

// End of streaming_formats.rs
