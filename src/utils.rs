//! Utility functions for working with Aaronia devices and RF data
//!
//! This module provides common helper functions that make it easier to work
//! with Aaronia SPECTRAN V6 devices and RF data processing.

use crate::{Error, Result};

/// Default TCP port for the Aaronia RTSA-Suite HTTP Server block.
///
/// RTSA-Suite moved its default HTTP Server port from [`LEGACY_HTTP_PORT`]
/// (`54664`) to `42664`. Missions saved with an earlier RTSA-Suite version
/// keep their saved port (`54664`).
pub const DEFAULT_HTTP_PORT: u16 = 42664;

/// Legacy default TCP port used by Aaronia RTSA-Suite HTTP Server blocks in
/// missions saved with earlier RTSA-Suite versions.
pub const LEGACY_HTTP_PORT: u16 = 54664;

/// Default localhost base URL for an Aaronia RTSA-Suite HTTP Server block.
pub const DEFAULT_HTTP_URL: &str = "http://localhost:42664";

/// Extract the explicit TCP port from an `http://` or `https://` URL.
fn extract_http_port(url: &str) -> Option<u16> {
    let trimmed = url.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    let port_str = if let Some(after_bracket) = host_port.strip_prefix('[') {
        let (host, tail) = after_bracket.split_once(']')?;
        if host.is_empty() {
            return None;
        }
        tail.strip_prefix(':')?
    } else {
        let (host, port) = host_port.rsplit_once(':')?;
        if host.is_empty() || host.contains(':') {
            return None;
        }
        port
    };
    port_str.parse::<u16>().ok()
}

/// Diagnostic hint for an Aaronia RTSA-Suite HTTP connection failure when the
/// URL targets either [`DEFAULT_HTTP_PORT`] (`42664`) or [`LEGACY_HTTP_PORT`]
/// (`54664`).
///
/// Returns `None` for any other port or non-HTTP URL.
#[must_use]
pub fn http_port_mismatch_hint(url: &str) -> Option<&'static str> {
    match extract_http_port(url) {
        Some(DEFAULT_HTTP_PORT) => Some(
            "RTSA-Suite missions saved with an earlier version still use port 54664; \
             if the HTTP Server block is on the legacy port, try :54664",
        ),
        Some(LEGACY_HTTP_PORT) => Some(
            "Newer RTSA-Suite HTTP Server blocks default to port 42664; \
             if the mission uses the new default port, try :42664",
        ),
        _ => None,
    }
}

/// HTTP `User-Agent` string used by every outbound request from this
/// crate (both the lightweight endpoints client and the streaming
/// source).
///
/// Picks the first non-empty value of:
///
/// 1. The `AARONIA_USER_AGENT` environment variable (caller-supplied
///    branding — e.g. `MyApp/2.1.0`).
/// 2. The default `sdr-aaronia-rs/<crate version>`.
///
/// This replaces previous hard-coded strings, which leaked a downstream
/// application name into a library that's now used outside that
/// project.
pub fn user_agent() -> String {
    match std::env::var("AARONIA_USER_AGENT") {
        Ok(s) if !s.trim().is_empty() => s,
        _ => format!("sdr-aaronia-rs/{}", env!("CARGO_PKG_VERSION")),
    }
}

/// Which physical RF input(s) a Spectran V6 capture uses.
///
/// Maps to the native SDK's `device/receiverchannel` config item
/// (`NativeSdkSource::set_receiver_channel`, `native-sdk` feature,
/// Windows/Linux). Defined here — always compiled — so cross-platform
/// configuration code can name a channel without feature/target gates;
/// only *applying* it requires the native SDK.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RxChannel {
    /// First RF input (default).
    Rx1,
    /// Second RF input (full V6 only; hardware-unverified).
    Rx2,
    /// Both inputs interleaved into a single stream (full V6 only;
    /// hardware-unverified). Read with `read_samples_dual` on the
    /// native SDK source.
    ///
    /// The device offers two ways to run both inputs and they are not
    /// interchangeable. `"Rx12"`, used here, interleaves the pair into
    /// one stream: four floats per sample, `[I0, Q0, I1, Q1]`, read
    /// from stream 0. `"Rx1+Rx2"` instead delivers two independent
    /// streams that must be fetched and consumed separately, at indices
    /// 0 and 1. Aaronia's `RawIQ2RXInterleave` and `RawIQ2RX` samples
    /// show one each. This crate reads a single stream and
    /// deinterleaves it, so it requires the former.
    Rx1And2,
}

impl RxChannel {
    /// The exact string the SDK config item expects.
    pub fn as_config_str(&self) -> &'static str {
        match self {
            Self::Rx1 => "Rx1",
            Self::Rx2 => "Rx2",
            // Not "Rx1+Rx2": that selects two separate streams, while
            // this crate reads one interleaved stream. See the variant
            // documentation above.
            Self::Rx1And2 => "Rx12",
        }
    }
}

/// Deinterleave one dual-channel IQ packet into per-channel sample pairs.
///
/// In `Rx12` capture ([`RxChannel::Rx1And2`]) the SDK delivers both
/// receivers interleaved in a single packet: each sample occupies
/// `stride` floats, laid out
/// `[I1, Q1, I2, Q2, ...pad]` (channel 1 in floats 0–1, channel 2 in
/// floats 2–3; any remaining floats up to `stride` are padding). On
/// success this yields `(rx1, rx2)` pairs in sample order — as a
/// borrowed iterator, so the per-packet hot path pays no intermediate
/// allocation.
///
/// `floats` must hold at least `(num_samples - 1) * stride + 4` values —
/// the last sample's four channel floats — and `stride` must be ≥ 4;
/// anything less cannot be a dual-channel layout, and callers should
/// treat it as "the stream is not dual-channel" (e.g.
/// `device/receiverchannel` was not set to `Rx12`). All bounds are
/// validated up front, so the iterator itself never panics.
pub fn deinterleave_dual_iq<'a>(
    floats: &'a [f32],
    num_samples: usize,
    stride: usize,
) -> Result<impl ExactSizeIterator<Item = (num_complex::Complex32, num_complex::Complex32)> + 'a> {
    if stride < 4 {
        return Err(Error::Sdk(format!(
            "packet stride {} cannot carry two interleaved IQ channels (need >= 4); \
             is device/receiverchannel set to Rx12?",
            stride
        )));
    }
    if num_samples > 0 {
        let needed = (num_samples - 1)
            .checked_mul(stride)
            .and_then(|n| n.checked_add(4))
            .ok_or_else(|| {
                Error::Sdk(format!(
                    "dual-channel packet dimensions overflow: {} samples x stride {}",
                    num_samples, stride
                ))
            })?;
        if floats.len() < needed {
            return Err(Error::Sdk(format!(
                "dual-channel packet too short: {} floats for {} samples at stride {} (need {})",
                floats.len(),
                num_samples,
                stride,
                needed
            )));
        }
    }
    Ok((0..num_samples).map(move |i| {
        let base = i * stride;
        (
            num_complex::Complex32::new(floats[base], floats[base + 1]),
            num_complex::Complex32::new(floats[base + 2], floats[base + 3]),
        )
    }))
}

/// The SDK normally packs Rx12 into groups of four. Validate the entire
/// packet first, then write the contiguous prefix without a per-sample
/// capacity or spill check. Padded packets can omit the final padding.
#[cfg(any(
    test,
    all(
        feature = "native-sdk",
        any(target_os = "windows", target_os = "linux"),
        target_pointer_width = "64"
    )
))]
pub(crate) fn append_dual_iq(
    floats: &[f32],
    samples: usize,
    stride: usize,
    to_caller: usize,
    rx1: &mut Vec<num_complex::Complex32>,
    rx2: &mut Vec<num_complex::Complex32>,
    carry: &mut std::collections::VecDeque<(num_complex::Complex32, num_complex::Complex32)>,
) -> Result<()> {
    use num_complex::Complex32;
    fn clean(v: f32) -> f32 {
        if v.is_finite() { v } else { 0.0 }
    }
    fn sanitize(c: Complex32) -> Complex32 {
        Complex32::new(clean(c.re), clean(c.im))
    }
    let pairs = deinterleave_dual_iq(floats, samples, stride)?;
    let take = to_caller.min(samples);
    if stride == 4 {
        let frames = floats[..take * 4].as_chunks::<4>().0;
        rx1.extend(
            frames
                .iter()
                .map(|v| Complex32::new(clean(v[0]), clean(v[1]))),
        );
        rx2.extend(
            frames
                .iter()
                .map(|v| Complex32::new(clean(v[2]), clean(v[3]))),
        );
        carry.extend(pairs.skip(take).map(|(x, y)| (sanitize(x), sanitize(y))));
    } else {
        let mut pairs = pairs.map(|(x, y)| (sanitize(x), sanitize(y)));
        rx1.reserve(take);
        rx2.reserve(take);
        for (x, y) in pairs.by_ref().take(take) {
            rx1.push(x);
            rx2.push(y);
        }
        carry.extend(pairs);
    }
    Ok(())
}

/// Parse frequency strings with units (e.g., "146.52M", "2.4G", "162.5k")
///
/// Supports common RF units:
/// - Hz (no suffix)
/// - kHz (k/K suffix)
/// - MHz (m/M suffix)
/// - GHz (g/G suffix)
///
/// # Examples
/// ```
/// use sdr_aaronia_rs::utils::parse_frequency;
///
/// assert_eq!(parse_frequency("146.52M").unwrap(), 146_520_000.0);
/// assert_eq!(parse_frequency("2.4G").unwrap(), 2_400_000_000.0);
/// assert_eq!(parse_frequency("162.5k").unwrap(), 162_500.0);
/// assert_eq!(parse_frequency("100000").unwrap(), 100_000.0);
/// ```
pub fn parse_frequency(s: &str) -> Result<f64> {
    let s = s.trim();
    // Strip optional trailing "Hz" (case-insensitive) so both "146.52M" and
    // "146.52MHz" / "100Hz" parse cleanly.
    // `get`, not indexing: two bytes from the end need not be a char
    // boundary ("433㎒"), and a byte-range index panics there.
    let without_hz = match s.len().checked_sub(2).and_then(|at| s.get(at..)) {
        Some(tail) if tail.eq_ignore_ascii_case("hz") => s[..s.len() - 2].trim_end(),
        _ => s,
    };

    let (value_str, scale) = if let Some(rest) = without_hz
        .strip_suffix('k')
        .or_else(|| without_hz.strip_suffix('K'))
    {
        (rest.trim_end(), 1e3)
    } else if let Some(rest) = without_hz
        .strip_suffix('m')
        .or_else(|| without_hz.strip_suffix('M'))
    {
        (rest.trim_end(), 1e6)
    } else if let Some(rest) = without_hz
        .strip_suffix('g')
        .or_else(|| without_hz.strip_suffix('G'))
    {
        (rest.trim_end(), 1e9)
    } else {
        (without_hz, 1.0)
    };

    let value = value_str
        .parse::<f64>()
        .map_err(|_| Error::Config(format!("Invalid frequency value: {}", s)))?;
    let hz = value * scale;
    if !hz.is_finite() || hz <= 0.0 {
        return Err(Error::Config(format!(
            "Frequency must be finite and positive: {}",
            s
        )));
    }
    Ok(hz)
}

/// Parse sample rate strings with units (e.g., "25M", "10k", "2.5M")
///
/// Same as [`parse_frequency`] but provides better semantic naming for sample rates.
///
/// # Examples
/// ```
/// use sdr_aaronia_rs::utils::parse_sample_rate;
///
/// assert_eq!(parse_sample_rate("25M").unwrap(), 25_000_000.0);
/// assert_eq!(parse_sample_rate("10k").unwrap(), 10_000.0);
/// ```
pub fn parse_sample_rate(s: &str) -> Result<f64> {
    parse_frequency(s)
}

/// Convert linear power ratio to dB
///
/// # Examples
/// ```
/// use sdr_aaronia_rs::utils::linear_to_db;
///
/// assert_eq!(linear_to_db(1.0), 0.0);
/// assert!((linear_to_db(10.0) - 10.0).abs() < 1e-10);
/// assert!((linear_to_db(0.1) - (-10.0)).abs() < 1e-10);
/// ```
pub fn linear_to_db(linear: f64) -> f64 {
    if linear <= 0.0 {
        return f64::NEG_INFINITY;
    }
    10.0 * linear.log10()
}

/// Convert dB to linear power ratio
///
/// # Examples
/// ```
/// use sdr_aaronia_rs::utils::db_to_linear;
///
/// assert_eq!(db_to_linear(0.0), 1.0);
/// assert!((db_to_linear(10.0) - 10.0).abs() < 1e-10);
/// assert!((db_to_linear(-10.0) - 0.1).abs() < 1e-10);
/// ```
pub fn db_to_linear(db: f64) -> f64 {
    10.0_f64.powf(db / 10.0)
}

/// Format frequency for human display
///
/// Automatically chooses appropriate units and precision.
///
/// # Examples
/// ```
/// use sdr_aaronia_rs::utils::format_frequency;
///
/// assert_eq!(format_frequency(146_520_000.0), "146.52 MHz");
/// assert_eq!(format_frequency(2_400_000_000.0), "2.40 GHz");
/// assert_eq!(format_frequency(162_500.0), "162.50 kHz");
/// ```
pub fn format_frequency(freq_hz: f64) -> String {
    if !freq_hz.is_finite() {
        return format!("{} Hz", freq_hz);
    }
    let abs = freq_hz.abs();
    if abs >= 999_995_000.0 {
        format!("{:.2} GHz", freq_hz / 1e9)
    } else if abs >= 999_995.0 {
        format!("{:.2} MHz", freq_hz / 1e6)
    } else if abs >= 999.995 {
        format!("{:.2} kHz", freq_hz / 1e3)
    } else {
        format!("{:.1} Hz", freq_hz)
    }
}

/// Format sample rate for human display
///
/// # Examples
/// ```
/// use sdr_aaronia_rs::utils::format_sample_rate;
///
/// assert_eq!(format_sample_rate(25_000_000.0), "25.0 Msps");
/// assert_eq!(format_sample_rate(10_000.0), "10.0 ksps");
/// ```
pub fn format_sample_rate(rate_hz: f64) -> String {
    if !rate_hz.is_finite() {
        return format!("{} sps", rate_hz);
    }
    let abs = rate_hz.abs();
    if abs >= 999_950.0 {
        format!("{:.1} Msps", rate_hz / 1e6)
    } else if abs >= 999.95 {
        format!("{:.1} ksps", rate_hz / 1e3)
    } else {
        format!("{:.1} sps", rate_hz)
    }
}

/// Default IQ Mode receiver clock for the SpectranV6 family, used when the
/// device hasn't been opened yet. `configure_iq_receiver` writes this same
/// value to `device/receiverclock` at configuration time, so it matches the
/// SDK runtime once a session is established.
///
/// The ConfigItem strings the SDK exposes (`"46MHz"`, `"92MHz"`, etc.) are
/// rounded labels; the actual receiver clock for `"92MHz"` is **92.16 MHz**
/// per the official RTSA-API-Samples README. Use [`receiver_clock_for_label`]
/// to resolve any of the documented labels to its physical rate.
pub const DEFAULT_RECEIVER_CLOCK_HZ: f64 = 92_160_000.0;

/// The `device/receiverclock` ConfigItem label that selects
/// [`DEFAULT_RECEIVER_CLOCK_HZ`]. `configure_iq_receiver` writes this on
/// `spectranv6/raw`, and its pre-write rate check assumes the two agree;
/// `the_92mhz_label_is_the_default_receiver_clock` pins that.
pub const DEFAULT_RECEIVER_CLOCK_LABEL: &str = "92MHz";

/// Resolve a `device/receiverclock` ConfigItem label (e.g. `"92MHz"`) to
/// its actual physical rate in Hz. The mapping comes from the official
/// RTSA-API-Samples README. Unknown labels fall back to the integer-MHz
/// parse so we degrade gracefully on future firmware additions.
pub fn receiver_clock_for_label(label: &str) -> f64 {
    match label.trim() {
        // Documented in the README "ConfigItem ↔ ActualRate" table.
        "46MHz" => 46_080_000.0,
        "61MHz" => 61_440_000.0,
        "76MHz" | "77MHz" => 76_800_000.0, // both labels map to the same rate
        "92MHz" => 92_160_000.0,
        "122MHz" => 122_880_000.0,
        "184MHz" => 184_320_000.0, // not in the README table but in the enum
        "245MHz" => 245_760_000.0,
        "492MHz" => 491_520_000.0, // ditto
        other => {
            // Fallback: parse the leading number and multiply by 1e6. Loses
            // the ".xx MHz" precision, but keeps `validate_iq_mode` working
            // on labels we haven't enumerated. Non-finite or non-positive
            // strings fall back to the default receiver clock.
            other
                .strip_suffix("MHz")
                .unwrap_or(other)
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|mhz| mhz.is_finite() && *mhz > 0.0)
                .map(|mhz| mhz * 1e6)
                .filter(|hz| hz.is_finite())
                .unwrap_or(DEFAULT_RECEIVER_CLOCK_HZ)
        }
    }
}

/// Every receiver clock [`receiver_clock_for_label`] knows, in Hz.
///
/// The same table, as data, for the one caller that needs to search it
/// rather than resolve a label: [`snap_to_ladder_top`], which is handed
/// a *measured* rate and has to find the exact rung it belongs to.
pub const RECEIVER_CLOCKS_HZ: [f64; 8] = [
    46_080_000.0,
    61_440_000.0,
    76_800_000.0,
    92_160_000.0,
    122_880_000.0,
    184_320_000.0,
    245_760_000.0,
    491_520_000.0,
];

/// How far a measured native rate may sit from a ladder top and still be
/// taken as that rung.
///
/// A V6 ECO reports `status/iqsamples` as 61_411_246 against a true
/// 61_440_000 — 0.047 % low, because the figure is a running measurement
/// of a real clock and not the clock's nameplate. The nearest other
/// candidate rung is a factor of 1.25 away (76.8 MHz / 1.5 = 51.2 MHz
/// against 61.44), so 1 % is wide enough for measurement wander and far
/// too narrow to reach a neighbour.
const LADDER_TOP_TOLERANCE: f64 = 0.01;

/// The exact decimation-ladder top rung a *measured* native rate names.
///
/// Device-reported rates are measurements: `/healthstatus`'s
/// `status/iqsamples` is the undecimated rate a V6 ECO is actually
/// running, and it wanders in the last digits. Feeding it straight to
/// [`iq_ladder_from_top`] would produce a ladder whose every rung is
/// slightly wrong — and a sample rate advertised to an application must
/// be one the device can be *set* to, not one that is 0.05 % off it.
///
/// So the measurement is snapped to the nearest `clock / 1.5` from
/// [`RECEIVER_CLOCKS_HZ`], and `None` when it lands near none of them
/// (within [`LADDER_TOP_TOLERANCE`]) — an unrecognised clock, or a
/// reading taken while the device was not running. `None` is the signal
/// to fall back rather than to publish a guess.
pub fn snap_to_ladder_top(measured_hz: f64) -> Option<f64> {
    if !measured_hz.is_finite() || measured_hz <= 0.0 {
        return None;
    }
    RECEIVER_CLOCKS_HZ
        .iter()
        .map(|clock| clock / IQ_RATE_CLOCK_RATIO)
        .find(|top| (measured_hz - top).abs() / top <= LADDER_TOP_TOLERANCE)
}

/// Receiver clock cycles per IQ sample at the fastest rate: the top of
/// the decimation ladder is `receiver_clock / IQ_RATE_CLOCK_RATIO`, and
/// [`validate_iq_mode`] refuses a sample rate above that.
///
/// One definition, because the same 1.5 governs the ladder's top rung,
/// the IQ-mode rate check, and the link budget's device-anchored remedy
/// — and because it is a hardware rule that may yet need revising for a
/// full V6 (see [`iq_sample_rates_for_clock`]).
pub const IQ_RATE_CLOCK_RATIO: f64 = 1.5;

/// Highest IQ sample rate available with the default receiver clock.
///
/// This is the [`DEFAULT_RECEIVER_CLOCK_HZ`] divided by
/// [`IQ_RATE_CLOCK_RATIO`], and it matches the maximum measured on a
/// SPECTRAN V6 ECO. A full V6 can select a faster receiver clock, so use
/// [`iq_sample_rates_for_clock`] when the clock is known rather than
/// assuming this ceiling.
pub const IQ_CLOCK_HZ: f64 = 61_440_000.0;

/// Fraction of the sample rate that the device declares as usable RF
/// bandwidth.
///
/// Every sample reaches the caller, so an FFT of them spans the whole
/// rate; this is the part of it that the anti-alias filter keeps flat
/// and that calibration covers. RTSA reports it as
/// `startFrequency..endFrequency`, and the ratio is exactly 0.8 at
/// every rate — a fixed rule rather than a per-rate measurement.
/// Checked at 61.44, 15.36, 7.68 and 3.84 MHz on a SPECTRAN V6 ECO,
/// all reading 0.8000.
///
/// Measuring the receiver's own noise floor on that device backs the
/// figure up: the response is flat to within 0.5 dB across 0.80 of the
/// rate at 15.36 MHz sampling and 0.89 at 7.68 MHz. Full span is the
/// tight case — the analog filter is roughly 1 dB down by the declared
/// edge and 3 dB down at 0.84 of the rate — which is why Aaronia's
/// data sheet quotes 44 MHz for the ECO rather than the 49.152 MHz it
/// declares there.
pub const USABLE_BANDWIDTH_RATIO: f64 = 0.8;

/// The IQ sample rates available at the default receiver clock,
/// highest first.
///
/// The device divides [`IQ_CLOCK_HZ`] by powers of two, which the RTSA
/// GUI shows as Full through `1 / 512`. Nothing between these exists:
/// a request for any other rate is adjusted, so a caller that assumes
/// it got what it asked for will compute every derived frequency
/// wrongly.
///
/// This is a V6 ECO's ladder, measured rung by rung. A full V6 selects
/// its receiver clock and starts higher — pass that clock to
/// [`iq_sample_rates_for_clock`], and read its caveat first.
pub fn iq_sample_rates() -> [f64; 10] {
    iq_sample_rates_for_clock(DEFAULT_RECEIVER_CLOCK_HZ)
}

/// The IQ sample rates available at a given receiver clock, highest
/// first.
///
/// The top rate is `receiver_clock_hz / IQ_RATE_CLOCK_RATIO`, the most
/// that [`validate_iq_mode`] permits, and each step halves it.
///
/// **Measured only at the default clock.** A V6 ECO has a fixed
/// receiver clock and produced exactly the ladder this returns for
/// [`DEFAULT_RECEIVER_CLOCK_HZ`], verified rung by rung. A full V6 can
/// select other clocks — Aaronia's own samples use `"92MHz"` and
/// `"245MHz"` — and the rates there follow the same constraint but have
/// not been confirmed against hardware.
///
/// **The 1.5 may be wrong for a full V6.** Aaronia advertise 245 MHz of
/// real-time bandwidth per input and "the full 250M samples of IQ
/// data", which is the `245MHz` clock label itself rather than the
/// 163.84 MHz this returns for it. That may simply mean the fastest
/// rate needs the `492MHz` clock, where 245.76 MHz of span does
/// satisfy the 1.5 rule; a published Remote Config panel showing a
/// full V6 at a `92MHz` clock with a 92.16 MHz native rate fits
/// neither reading. Until one can be measured, treat this as the ECO's
/// ladder and prefer the rate a device reports in its stream metadata
/// over the one computed here.
pub fn iq_sample_rates_for_clock(receiver_clock_hz: f64) -> [f64; 10] {
    iq_ladder_from_top(receiver_clock_hz / IQ_RATE_CLOCK_RATIO)
}

/// The decimation ladder whose top rung is `top_hz`: that rate and its
/// nine successive halvings, highest first.
///
/// The ladder's shape without the clock rule — for a caller that already
/// holds the top rung (a device-reported rate, say) and must not go
/// through a clock reconstruction whose `× 1.5 / 1.5` round trip is not
/// exact in floating point.
pub fn iq_ladder_from_top(top_hz: f64) -> [f64; 10] {
    let mut rates = [0.0; 10];
    for (n, rate) in rates.iter_mut().enumerate() {
        *rate = top_hz / f64::from(1u32 << n);
    }
    rates
}

/// The ladder whose top rung is `top_hz`, `rungs` deep: that rate and
/// its successive halvings, highest first.
///
/// For a caller that knows how many rungs the device offers — the
/// `decimation0` enum lists them — and must not be capped at the ten a
/// V6 ECO happens to have. A device declaring twelve would otherwise
/// lose its two slowest rates with no diagnostic. Empty for zero rungs.
/// Maximum decimation ladder depth accepted from untrusted metadata.
/// Hardware ladders have 10–16 rungs; capping at 64 prevents both unbounded
/// allocations and IEEE-754 `2f64.powi` overflow at `n >= 1024`.
pub const MAX_LADDER_RUNGS: usize = 64;

pub fn iq_ladder_from_top_n(top_hz: f64, rungs: usize) -> Vec<f64> {
    if !top_hz.is_finite() || top_hz <= 0.0 {
        return Vec::new();
    }
    let capped = rungs.min(MAX_LADDER_RUNGS);
    (0..capped).map(|n| top_hz / 2f64.powi(n as i32)).collect()
}

/// Alias-free bandwidth delivered at `sample_rate_hz`.
///
/// This is the width the stream's `startFrequency`..`endFrequency`
/// covers, and it is smaller than the sample rate. Use it when asking
/// "how much spectrum am I actually seeing", and the sample rate itself
/// when converting sample indices or FFT bins to time or frequency.
pub fn usable_bandwidth_hz(sample_rate_hz: f64) -> f64 {
    sample_rate_hz * USABLE_BANDWIDTH_RATIO
}

/// The supported sample rate closest to `requested_hz`.
///
/// Use this to report an achievable rate before streaming starts. Note
/// that the RTSA server, given an unsupported rate, does not choose the
/// nearest one: see [`iq_sample_rate_for_bandwidth`].
pub fn nearest_iq_sample_rate(requested_hz: f64) -> f64 {
    let rates = iq_sample_rates();
    if requested_hz.is_nan() || requested_hz <= 0.0 {
        return *rates.last().unwrap_or(&IQ_CLOCK_HZ);
    }
    rates
        .into_iter()
        .min_by(|a, b| {
            (a - requested_hz)
                .abs()
                .total_cmp(&(b - requested_hz).abs())
        })
        .unwrap_or(IQ_CLOCK_HZ)
}

/// The lowest sample rate whose alias-free bandwidth covers
/// `bandwidth_hz`.
///
/// This is the calculation to use when a caller thinks in terms of "I
/// need to see N Hz of spectrum". Wanting 8 MHz of usable bandwidth
/// needs 10 MHz of sampling, and the lowest rate that provides it is
/// 15.36 MHz. Multiplying the desired bandwidth by some factor and
/// hoping is how callers end up processing at a rate the hardware is
/// not running: the device would honour such a request by picking its
/// own rate, leaving every derived frequency wrong.
///
/// Returns [`IQ_CLOCK_HZ`] when the request exceeds what the hardware
/// can cover.
pub fn iq_sample_rate_for_bandwidth(bandwidth_hz: f64) -> f64 {
    let rates = iq_sample_rates();
    if bandwidth_hz.is_nan() || bandwidth_hz <= 0.0 {
        return *rates.last().unwrap_or(&IQ_CLOCK_HZ);
    }
    let needed = bandwidth_hz / USABLE_BANDWIDTH_RATIO;
    rates
        .into_iter()
        .filter(|rate| *rate >= needed)
        .fold(None::<f64>, |best, rate| {
            Some(match best {
                Some(b) if b <= rate => b,
                _ => rate,
            })
        })
        .unwrap_or(IQ_CLOCK_HZ)
}

/// The IQ sample rate the `decimation0` enum selects at index `index`,
/// using the default receiver clock.
///
/// The RTSA `decimation0` (a.k.a. `main/decimation`) "Span" enum runs
/// `Full, 1 / 2, 1 / 4, … 1 / 512` at indices `0..=9`, where index `n`
/// selects `IQ_CLOCK_HZ / 2^n` — the same ladder [`iq_sample_rates`]
/// returns. Out-of-range indices clamp to the fastest / slowest rung.
pub fn iq_sample_rate_for_decimation_index(index: usize) -> f64 {
    let rates = iq_sample_rates();
    rates[index.min(rates.len() - 1)]
}

/// The `decimation0` enum index whose IQ sample rate is closest to
/// `sample_rate_hz`.
///
/// Inverse of [`iq_sample_rate_for_decimation_index`]. Use it when the
/// device rate is already known — adopted from stream metadata, say — and
/// the matching enum index has to be written back to `decimation0`.
pub fn decimation_index_for_rate(sample_rate_hz: f64) -> usize {
    let rates = iq_sample_rates();
    if sample_rate_hz.is_nan() || sample_rate_hz <= 0.0 {
        return rates.len() - 1;
    }
    rates
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            (**a - sample_rate_hz)
                .abs()
                .total_cmp(&(**b - sample_rate_hz).abs())
        })
        .map(|(i, _)| i)
        .unwrap_or(0)
}

/// The `decimation0` enum index that covers `bandwidth_hz` at the lowest
/// sample rate the hardware runs — the throughput-minimising choice.
///
/// This is the index whose rate equals [`iq_sample_rate_for_bandwidth`],
/// so the device streams at exactly the rate the pipeline expects: the two
/// must agree, or every frequency derived downstream is wrong. Returns 0
/// (`Full`) when the request exceeds the hardware ceiling, matching that
/// function's clamp.
///
/// Span on an RTSA device is this enum, **not** a `spanfreq` field (there
/// is no such field). A wider span means less decimation — a *lower*
/// index — and index 0 (`Full`) is the widest.
pub fn decimation_index_for_bandwidth(bandwidth_hz: f64) -> usize {
    decimation_index_for_rate(iq_sample_rate_for_bandwidth(bandwidth_hz))
}

/// Convert one of the vendor's clocks — `float64` seconds since the Unix
/// epoch — to integer nanoseconds. Two of them arrive this way: `gpstime`
/// in the health tree, and `AARTSAAPI_GetMasterStreamTime`.
///
/// Done as whole seconds plus fraction rather than one `s * 1e9` multiply.
/// The product is around `1.7e18`, past the point where an `f64` step is
/// one nanosecond: its ULP there is 256 ns, so the multiply alone throws
/// away tens of nanoseconds the input still had.
///
/// It does **not** make the reading more precise than the vendor's own
/// number. An `f64` holding present-day epoch seconds has a ULP of about
/// 238 ns, so GPS time from this device is quantised at roughly that
/// regardless of what it is converted to. Worth knowing before designing
/// around it: for TDOA across receivers, ~240 ns of timing uncertainty is
/// ~70 m of ranging uncertainty. The per-packet stream timestamps, not
/// this, are what a correlation should be built on; GPS time is for
/// disciplining and for wall-clock labelling.
///
/// `None` for a value that is not finite, is negative (neither clock
/// reports a pre-epoch time), or would overflow `i64` nanoseconds, which
/// runs out around the year 2262.
#[must_use]
pub fn epoch_seconds_to_nanos(seconds: f64) -> Option<i64> {
    if !seconds.is_finite() || seconds < 0.0 {
        return None;
    }
    let whole = seconds.floor();
    // Checked all the way out rather than range-guarding first. Comparing
    // `whole` against `i64::MAX / 1_000_000_000` looks like it covers this
    // and does not: the last representable second still has a fraction to
    // add, so 9_223_372_036.9 passes the guard and then overflows. A
    // float-to-int cast saturates in Rust, so an absurd input arrives as
    // `i64::MAX` and the multiply refuses it here.
    (whole as i64)
        .checked_mul(1_000_000_000)?
        .checked_add(((seconds - whole) * 1e9).round() as i64)
}

/// The inverse of [`epoch_seconds_to_nanos`]: integer nanoseconds since
/// the Unix epoch back to the `float64` seconds the vendor's own fields
/// use.
///
/// Needed because [`crate::native_sdk::TxBurst`] carries the vendor's
/// seconds — it feeds the packet header directly — while every clock the
/// crate hands a caller is in nanoseconds. Converting at that one
/// boundary keeps a single unit in the API without misrepresenting the
/// packet contract.
///
/// Lossy in the direction it has to be: an `f64` holding present-day
/// epoch seconds steps about 238 ns, so the result is quantised to
/// roughly that. This loses nothing real — the device's own clock
/// arrived through the same `f64`.
#[must_use]
pub fn epoch_nanos_to_seconds(nanos: i64) -> f64 {
    // Whole seconds and fraction separately, mirroring the forward
    // conversion: `nanos as f64 / 1e9` rounds the 19-digit integer to an
    // f64 first, and that rounding is coarser than the division.
    let whole = nanos.div_euclid(1_000_000_000);
    let rem = nanos.rem_euclid(1_000_000_000);
    whole as f64 + (rem as f64) * 1e-9
}

/// Hardware constraint for IQ Mode: the configured sample rate must
/// satisfy `sample_rate_hz * IQ_RATE_CLOCK_RATIO ≤ receiver_clock`.
/// Misconfigurations cause the SDK to silently emit corrupted samples;
/// reject them at the API boundary instead.
pub fn validate_iq_mode(sample_rate_hz: f64, receiver_clock_hz: f64) -> Result<()> {
    if !sample_rate_hz.is_finite() || sample_rate_hz <= 0.0 {
        return Err(Error::Config(format!(
            "sample rate must be a finite positive number (got {})",
            sample_rate_hz
        )));
    }
    if !receiver_clock_hz.is_finite() || receiver_clock_hz <= 0.0 {
        return Err(Error::Config(format!(
            "receiver_clock must be a finite positive number (got {})",
            receiver_clock_hz
        )));
    }
    let max_sample_rate_hz = receiver_clock_hz / IQ_RATE_CLOCK_RATIO;
    if sample_rate_hz > max_sample_rate_hz {
        return Err(Error::Config(format!(
            "IQ Mode constraint violated: sample rate {:.3} MHz exceeds \
             receiver_clock / {IQ_RATE_CLOCK_RATIO} = {:.3} MHz. Lower the sample rate \
             or raise the receiver clock.",
            sample_rate_hz / 1e6,
            max_sample_rate_hz / 1e6
        )));
    }
    Ok(())
}

/// Run a potentially blocking synchronous operation without starving a
/// multi-threaded Tokio worker pool when called from an `async fn`.
///
/// Safe on non-Tokio threads, `current_thread` runtimes, and `LocalSet`s
/// (where `tokio::task::block_in_place` panics before invoking its closure).
#[allow(dead_code)]
pub(crate) fn maybe_block_in_place<F: FnOnce() -> R, R>(f: F) -> R {
    #[cfg(feature = "http")]
    {
        if let Ok(handle) = tokio::runtime::Handle::try_current()
            && handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        {
            let mut f = Some(f);
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                tokio::task::block_in_place(|| (f.take().expect("closure called once"))())
            })) {
                Ok(res) => return res,
                Err(_panic) if f.is_some() => {
                    // `block_in_place` panicked before invoking `f` (e.g. inside a `LocalSet`).
                }
                Err(panic) => std::panic::resume_unwind(panic),
            }
            return (f.take().expect("closure still present"))();
        }
        f()
    }
    #[cfg(not(feature = "http"))]
    {
        f()
    }
}

#[cfg(test)]
mod ladder_tests {
    use super::*;

    /// The ten rates the device reports in its own decimation enum.
    /// A V6 with a faster receiver clock reaches higher rates. Aaronia's
    /// samples select "245MHz", which the constraint puts at 163.84 MHz
    /// of span. Inferred from the constraint, not measured.
    #[test]
    fn faster_clock_raises_the_ceiling() {
        let fast = iq_sample_rates_for_clock(245_760_000.0);
        assert!((fast[0] - 163_840_000.0).abs() < 1.0);
        assert!(
            fast[0] > iq_sample_rates()[0],
            "a faster clock must reach further"
        );
        for pair in fast.windows(2) {
            assert!((pair[0] / pair[1] - 2.0).abs() < 1e-9);
        }
    }

    #[test]
    fn ladder_matches_the_device() {
        let rates = iq_sample_rates();
        assert_eq!(rates[0], 61_440_000.0, "Full");
        assert_eq!(rates[2], 15_360_000.0, "1 / 4");
        assert_eq!(rates[9], 120_000.0, "1 / 512");
        for pair in rates.windows(2) {
            assert!((pair[0] / pair[1] - 2.0).abs() < 1e-9, "each step halves");
        }
    }

    /// Measured on hardware at four separate rates.
    #[test]
    fn usable_bandwidth_is_four_fifths_of_the_rate() {
        assert_eq!(usable_bandwidth_hz(15_360_000.0), 12_288_000.0);
        assert_eq!(usable_bandwidth_hz(30_720_000.0), 24_576_000.0);
        assert_eq!(usable_bandwidth_hz(7_680_000.0), 6_144_000.0);
        assert_eq!(usable_bandwidth_hz(120_000.0), 96_000.0);
    }

    #[test]
    fn nearest_rate_snaps_to_the_ladder() {
        assert_eq!(nearest_iq_sample_rate(15_360_000.0), 15_360_000.0);
        // 10 MHz sits between 7.68 and 15.36, closer to 7.68.
        assert_eq!(nearest_iq_sample_rate(10_000_000.0), 7_680_000.0);
        assert_eq!(nearest_iq_sample_rate(1.0e9), 61_440_000.0);
        assert_eq!(nearest_iq_sample_rate(1.0), 120_000.0);
    }

    #[test]
    fn decimation_index_maps_to_the_ladder_rung() {
        // Index n selects IQ_CLOCK_HZ / 2^n; the enum labels are Full,
        // 1 / 2, … so index and ladder position are the same thing.
        assert_eq!(iq_sample_rate_for_decimation_index(0), 61_440_000.0);
        assert_eq!(iq_sample_rate_for_decimation_index(5), 1_920_000.0); // 1 / 32
        assert_eq!(iq_sample_rate_for_decimation_index(9), 120_000.0); // 1 / 512
        // Out-of-range clamps to the slowest rung rather than panicking.
        assert_eq!(iq_sample_rate_for_decimation_index(99), 120_000.0);
    }

    #[test]
    fn index_for_rate_is_the_inverse() {
        for (idx, rate) in iq_sample_rates().into_iter().enumerate() {
            assert_eq!(
                decimation_index_for_rate(rate),
                idx,
                "rate {rate} round-trips"
            );
        }
        // A rate off the ladder snaps to the nearest rung's index.
        assert_eq!(decimation_index_for_rate(2_000_000.0), 5); // nearest 1.92 MS/s
    }

    /// The index chosen for a span must select the same rate
    /// `iq_sample_rate_for_bandwidth` reports, or the device would stream
    /// at a rate the pipeline is not computing against.
    #[test]
    fn decimation_index_matches_rate_for_bandwidth() {
        for want in [50_000.0, 1.0e6, 2.0e6, 5.0e6, 8.0e6, 20.0e6, 49.0e6, 1.0e9] {
            let idx = decimation_index_for_bandwidth(want);
            assert_eq!(
                iq_sample_rate_for_decimation_index(idx),
                iq_sample_rate_for_bandwidth(want),
                "index {idx} for {want} Hz must select the covering rate",
            );
        }
        // 8 MHz of spectrum needs 10 MHz sampling -> 15.36 MS/s == index 2.
        assert_eq!(decimation_index_for_bandwidth(8_000_000.0), 2);
        // Beyond the hardware, fall back to Full (index 0).
        assert_eq!(decimation_index_for_bandwidth(1.0e9), 0);
    }

    /// Wanting N Hz of spectrum needs N / 0.8 of sampling, rounded up to
    /// a rate that exists.
    #[test]
    fn rate_for_bandwidth_covers_the_request() {
        // 8 MHz of spectrum needs 10 MHz of sampling; 7.68 is too slow.
        assert_eq!(iq_sample_rate_for_bandwidth(8_000_000.0), 15_360_000.0);
        // An exact fit is not rounded up unnecessarily.
        assert_eq!(iq_sample_rate_for_bandwidth(12_288_000.0), 15_360_000.0);
        assert_eq!(iq_sample_rate_for_bandwidth(6_144_000.0), 7_680_000.0);
        // Beyond the hardware, report the maximum rather than nothing.
        assert_eq!(iq_sample_rate_for_bandwidth(1.0e9), 61_440_000.0);

        for want in [50_000.0, 1.0e6, 5.0e6, 20.0e6, 49.0e6] {
            let rate = iq_sample_rate_for_bandwidth(want);
            assert!(
                usable_bandwidth_hz(rate) >= want || rate == IQ_CLOCK_HZ,
                "{want} Hz should be covered by {rate} Hz sampling"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The measurement a live V6 ECO reports for its own native rate,
    /// across two readings taken minutes apart. Both must name the same
    /// exact rung: a ladder built from the raw figure would advertise
    /// rates 0.05 % off, and every one of them unsettable.
    #[test]
    fn a_measured_native_rate_snaps_to_its_exact_rung() {
        for measured in [61_411_246.421, 61_421_522.294, 61_439_323.0] {
            assert_eq!(
                snap_to_ladder_top(measured),
                Some(61_440_000.0),
                "{measured} is the 92.16 MHz clock's top rung",
            );
        }
    }

    #[test]
    fn every_documented_clock_has_a_reachable_top_rung() {
        for clock in RECEIVER_CLOCKS_HZ {
            let top = clock / IQ_RATE_CLOCK_RATIO;
            assert_eq!(
                snap_to_ladder_top(top),
                Some(top),
                "a clock's own top rung must snap to itself",
            );
        }
    }

    /// The point of the tolerance is to absorb measurement wander
    /// without ever reaching a neighbouring rung. `None` is the caller's
    /// signal to fall back, so a rate belonging to no known clock must
    /// not be rounded into one.
    #[test]
    fn an_unrecognised_rate_snaps_to_nothing() {
        assert_eq!(snap_to_ladder_top(50_000_000.0), None);
        assert_eq!(snap_to_ladder_top(1_000.0), None);
        // 2 % low: past the 1 % tolerance, so not the 61.44 rung.
        assert_eq!(snap_to_ladder_top(61_440_000.0 * 0.98), None);
        // …while 0.5 % low still is.
        assert_eq!(snap_to_ladder_top(61_440_000.0 * 0.995), Some(61_440_000.0));
    }

    /// A device that is not running reports 0, and NaN is what a
    /// malformed reading deserializes to. Neither may become a ladder.
    #[test]
    fn a_nonsense_rate_snaps_to_nothing() {
        assert_eq!(snap_to_ladder_top(0.0), None);
        assert_eq!(snap_to_ladder_top(-1.0), None);
        assert_eq!(snap_to_ladder_top(f64::NAN), None);
        assert_eq!(snap_to_ladder_top(f64::INFINITY), None);
    }

    /// The snap table and the label table describe the same hardware, so
    /// every clock in one must be reachable from the other. The labels
    /// are Aaronia's and are not derivable — most truncate the rate
    /// ("76MHz" for 76.8) but `492MHz` rounds up from 491.52 — so the
    /// pairing is spelled out rather than computed.
    #[test]
    fn the_clock_table_matches_the_label_table() {
        const PAIRS: [(&str, f64); 8] = [
            ("46MHz", 46_080_000.0),
            ("61MHz", 61_440_000.0),
            ("76MHz", 76_800_000.0),
            ("92MHz", 92_160_000.0),
            ("122MHz", 122_880_000.0),
            ("184MHz", 184_320_000.0),
            ("245MHz", 245_760_000.0),
            ("492MHz", 491_520_000.0),
        ];
        for (label, clock) in PAIRS {
            assert_eq!(receiver_clock_for_label(label), clock, "label {label}");
            assert!(
                RECEIVER_CLOCKS_HZ.contains(&clock),
                "{label} resolves to {clock}, which the snap table is missing",
            );
        }
        assert_eq!(
            RECEIVER_CLOCKS_HZ.len(),
            PAIRS.len(),
            "a clock in the snap table with no label, or vice versa",
        );
    }

    #[test]
    fn test_rx_channel_config_strings() {
        // Exact strings the SDK's device/receiverchannel item expects,
        // per the official RTSA-API-Samples.
        assert_eq!(RxChannel::Rx1.as_config_str(), "Rx1");
        assert_eq!(RxChannel::Rx2.as_config_str(), "Rx2");
        // "Rx12" interleaves both inputs into one stream, which is
        // what this crate reads. "Rx1+Rx2" would deliver two separate
        // streams and silently break the deinterleave.
        assert_eq!(RxChannel::Rx1And2.as_config_str(), "Rx12");
    }

    #[test]
    fn dual_packet_preserves_prefix_and_carry_and_sanitizes_each_component() {
        use num_complex::Complex32 as C;
        use std::collections::VecDeque;

        let sentinel = C::new(-20., 3.);
        let expected = [
            (C::new(0., 2.), C::new(3., 0.)),
            (C::new(5., 0.), C::new(0., 8.)),
            (C::new(-9., 10.), C::new(11., -12.)),
        ];
        for stride in [4, 5, 8] {
            let mut data = vec![42.; stride * 2 + 4];
            data[..4].copy_from_slice(&[f32::NAN, 2., 3., f32::INFINITY]);
            data[stride..stride + 4].copy_from_slice(&[5., f32::NEG_INFINITY, f32::NAN, 8.]);
            data[2 * stride..].copy_from_slice(&[-9., 10., 11., -12.]);
            for take in 0..=3 {
                let mut a = vec![sentinel];
                let mut b = vec![sentinel];
                let mut carry = VecDeque::from([(sentinel, sentinel)]);
                append_dual_iq(&data, 3, stride, take, &mut a, &mut b, &mut carry).unwrap();
                assert_eq!((a[0], b[0]), (sentinel, sentinel));
                assert_eq!(a.len(), take + 1);
                assert_eq!(b.len(), take + 1);
                assert!(
                    a[1..]
                        .iter()
                        .copied()
                        .zip(b[1..].iter().copied())
                        .eq(expected[..take].iter().copied())
                );
                assert_eq!(carry.pop_front(), Some((sentinel, sentinel)));
                assert!(carry.iter().eq(&expected[take..]));
            }
        }
    }

    #[test]
    fn dual_packet_checks_dimensions_before_mutating_outputs() {
        let mut a = Vec::new();
        let mut b = Vec::new();
        let mut carry = std::collections::VecDeque::new();
        append_dual_iq(&[], 0, 4, 0, &mut a, &mut b, &mut carry).unwrap();
        for (n, stride) in [(2, 3), (2, 4), (usize::MAX, 8)] {
            assert!(append_dual_iq(&[0.; 7], n, stride, 1, &mut a, &mut b, &mut carry).is_err());
        }
        assert!(a.is_empty() && b.is_empty() && carry.is_empty());
    }

    #[test]
    fn test_deinterleave_dual_iq_tight_stride() {
        // Two samples, tightly packed at stride 4: [I1 Q1 I2 Q2] each.
        let floats = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
        let pairs: Vec<_> = deinterleave_dual_iq(&floats, 2, 4).unwrap().collect();
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0].0, num_complex::Complex32::new(1.0, 2.0));
        assert_eq!(pairs[0].1, num_complex::Complex32::new(3.0, 4.0));
        assert_eq!(pairs[1].0, num_complex::Complex32::new(5.0, 6.0));
        assert_eq!(pairs[1].1, num_complex::Complex32::new(7.0, 8.0));
    }

    #[test]
    fn test_deinterleave_dual_iq_padded_stride() {
        // Stride 6 with two padding floats per sample; the pad values
        // (99.0) must never appear in either channel. The buffer ends
        // at the last sample's fourth float — no trailing pad — which
        // also pins the `(num-1)*stride + 4` length rule.
        let floats = [
            1.0, 2.0, 3.0, 4.0, 99.0, 99.0, // sample 0 + pad
            5.0, 6.0, 7.0, 8.0, // sample 1, no trailing pad
        ];
        let pairs: Vec<_> = deinterleave_dual_iq(&floats, 2, 6).unwrap().collect();
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[1].0, num_complex::Complex32::new(5.0, 6.0));
        assert_eq!(pairs[1].1, num_complex::Complex32::new(7.0, 8.0));
    }

    #[test]
    fn test_deinterleave_dual_iq_rejects_narrow_stride() {
        // Stride 2 is a single-channel layout: the caller almost
        // certainly forgot to set device/receiverchannel to Rx1+Rx2.
        // (`match` instead of `unwrap_err`: the Ok type is an opaque
        // iterator without Debug.)
        let floats = [1.0, 2.0, 3.0, 4.0];
        let err = match deinterleave_dual_iq(&floats, 2, 2) {
            Err(e) => e,
            Ok(_) => panic!("stride 2 must be rejected"),
        };
        assert!(err.to_string().contains("Rx12"), "got: {err}");
    }

    #[test]
    fn test_deinterleave_dual_iq_rejects_short_buffer() {
        // Claims 3 samples at stride 4 but only carries 2.
        let floats = [0.0; 8];
        assert!(deinterleave_dual_iq(&floats, 3, 4).is_err());
    }

    #[test]
    fn test_deinterleave_dual_iq_empty() {
        assert_eq!(deinterleave_dual_iq(&[], 0, 4).unwrap().count(), 0);
    }

    #[test]
    fn test_parse_frequency() {
        assert_eq!(parse_frequency("146.52M").unwrap(), 146_520_000.0);
        assert_eq!(parse_frequency("2.4G").unwrap(), 2_400_000_000.0);
        assert_eq!(parse_frequency("162.5k").unwrap(), 162_500.0);
        assert_eq!(parse_frequency("100000").unwrap(), 100_000.0);
        assert_eq!(parse_frequency("146.52 MHz").unwrap(), 146_520_000.0);
        assert_eq!(parse_frequency("100Hz").unwrap(), 100.0);
    }

    /// A multi-byte last character is an invalid value, not a panic on
    /// a byte slice that splits it.
    #[test]
    fn parse_frequency_rejects_a_multibyte_suffix_without_panicking() {
        for input in ["433㎒", "㎒", "1é", "2.4 GHz€"] {
            assert!(parse_frequency(input).is_err(), "{input:?}");
        }
    }

    #[test]
    fn test_db_conversions() {
        assert_eq!(linear_to_db(1.0), 0.0);
        assert!((linear_to_db(10.0) - 10.0).abs() < 1e-10);
        assert_eq!(db_to_linear(0.0), 1.0);
        assert!((db_to_linear(10.0) - 10.0).abs() < 1e-10);
    }

    #[test]
    fn test_format_frequency() {
        assert_eq!(format_frequency(146_520_000.0), "146.52 MHz");
        assert_eq!(format_frequency(2_400_000_000.0), "2.40 GHz");
        assert_eq!(format_frequency(162_500.0), "162.50 kHz");
    }

    /// Process-wide env-var manipulation makes this test inherently
    /// non-parallel-safe; the parallel test suite mutates `AARONIA_USER_AGENT`
    /// in a single thread by setting → reading → unsetting in sequence,
    /// using a `#[serial]`-equivalent restore-on-drop guard. Acceptable
    /// because the helper is small and the test is dirt cheap.
    #[test]
    fn test_user_agent_default_and_override() {
        // Restore the original env value on drop so we don't bleed
        // state into other tests.
        struct Guard {
            original: Option<String>,
        }
        impl Drop for Guard {
            fn drop(&mut self) {
                match self.original.take() {
                    Some(v) => unsafe { std::env::set_var("AARONIA_USER_AGENT", v) },
                    None => unsafe { std::env::remove_var("AARONIA_USER_AGENT") },
                }
            }
        }
        let _g = Guard {
            original: std::env::var("AARONIA_USER_AGENT").ok(),
        };

        // Default: no env var set → "sdr-aaronia-rs/<version>".
        unsafe { std::env::remove_var("AARONIA_USER_AGENT") };
        let default_ua = user_agent();
        assert!(
            default_ua.starts_with("sdr-aaronia-rs/"),
            "default UA should start with crate name; got {default_ua}"
        );

        // Override via env var.
        unsafe { std::env::set_var("AARONIA_USER_AGENT", "MyApp/1.2.3") };
        assert_eq!(user_agent(), "MyApp/1.2.3");

        // Empty env var falls back to default (not the empty string).
        unsafe { std::env::set_var("AARONIA_USER_AGENT", "   ") };
        assert!(user_agent().starts_with("sdr-aaronia-rs/"));
    }

    /// `configure_iq_receiver` refuses an over-wide rate *before* it
    /// writes anything to the device, which it can only do by checking
    /// against the clock the call is about to install rather than the one
    /// currently set. On `spectranv6/raw` it writes the `"92MHz"` label;
    /// on an eco there is no clock key and the fixed clock is the same
    /// rate. Both arms therefore assume this equality — if the label
    /// table and the default ever drift apart, that check would silently
    /// validate against a clock the device does not end up on.
    /// The nanoseconds-to-seconds conversion must be *correctly rounded*,
    /// not merely close, because it is the one place a caller's integer
    /// nanoseconds re-enter the vendor's `f64` seconds (a TX burst time).
    ///
    /// Ground truth comes from exact rational arithmetic in i128, not
    /// from the function under test: `nanos / 1e9` computed as an exact
    /// fraction, then rounded once to the nearest `f64`. The naive
    /// `nanos as f64 / 1e9` rounds a 19-digit integer to an `f64`
    /// *first*, and that rounding is coarser than the division — over
    /// 200k present-day samples it lands on the wrong `f64` 27% of the
    /// time, by up to one full ULP (238 ns). This case is one of them.
    #[test]
    fn epoch_nanos_to_seconds_rounds_the_way_an_exact_division_would() {
        let nanos: i64 = 1_713_565_570_606_665_771;

        // The correctly-rounded result, derived independently: the two
        // f64 candidates that bracket nanos/1e9 are compared by exact
        // i128 cross-multiplication, with no float division anywhere.
        let candidate = epoch_nanos_to_seconds(nanos);
        let below = candidate.min(f64::from_bits(candidate.to_bits() - 1));
        let above = f64::from_bits(below.to_bits() + 1);
        // |below*1e9 - nanos| vs |above*1e9 - nanos|, in exact integers.
        // Both candidates are exactly representable as rationals with a
        // power-of-two denominator, so scaling by 2^30 keeps them whole.
        let err = |x: f64| -> i128 {
            let scaled = (x * (1u64 << 30) as f64) as i128; // exact: x has < 30 fractional bits here
            (scaled * 1_000_000_000 - (nanos as i128) * (1i128 << 30)).abs()
        };
        let expected = if err(below) <= err(above) {
            below
        } else {
            above
        };

        assert_eq!(
            epoch_nanos_to_seconds(nanos).to_bits(),
            expected.to_bits(),
            "not the nearest f64 to {nanos} ns"
        );

        // And the naive form really does miss it, so this test is
        // guarding something rather than restating an identity.
        let naive = nanos as f64 / 1e9;
        assert_ne!(naive.to_bits(), expected.to_bits());
        assert!((naive - expected).abs() > 200e-9);
    }

    /// Round-tripping a time that came from the device must return the
    /// same `f64`. Every value this conversion sees originated as one —
    /// the vendor reports both its clocks that way — so a round trip
    /// that drifted would put a TX burst on a different tick than the
    /// clock read that produced it.
    #[test]
    fn a_device_reading_survives_the_round_trip_to_nanos_and_back() {
        for seconds in [
            0.0,
            1.0,
            1_713_565_570.606_665_8_f64,
            1_800_000_000.25,
            f64::from_bits(1_713_565_570.0_f64.to_bits() + 1),
        ] {
            let nanos = epoch_seconds_to_nanos(seconds).expect("representable");
            assert_eq!(
                epoch_nanos_to_seconds(nanos).to_bits(),
                seconds.to_bits(),
                "round trip changed {seconds}"
            );
        }
    }

    #[test]
    fn the_92mhz_label_is_the_default_receiver_clock() {
        assert_eq!(
            receiver_clock_for_label(DEFAULT_RECEIVER_CLOCK_LABEL),
            DEFAULT_RECEIVER_CLOCK_HZ,
            "configure_iq_receiver's pre-write check depends on these agreeing"
        );
    }

    /// Exactly what an `f64` is worth in nanoseconds, from its bit
    /// pattern in `i128`.
    ///
    /// Deliberately shares no arithmetic with `epoch_seconds_to_nanos`: a
    /// ground truth computed the same whole-plus-fraction way would only
    /// prove the function equals itself. An `f64` is `mantissa * 2^exp`
    /// exactly, so scaling by `1e9` in integers is exact too, and the
    /// only rounding is the final divide.
    fn exact_nanos(seconds: f64) -> i128 {
        let bits = seconds.to_bits();
        let raw_exponent = ((bits >> 52) & 0x7ff) as i32;
        assert!(
            raw_exponent > 0,
            "subnormals are not among the values tested"
        );
        let mantissa = i128::from(bits & 0x000f_ffff_ffff_ffff) | (1i128 << 52);
        let exponent = raw_exponent - 1075;
        let scaled = mantissa * 1_000_000_000;
        if exponent >= 0 {
            scaled << exponent
        } else {
            let divisor = 1i128 << (-exponent);
            // Round half away from zero, as `f64::round` does; every value
            // here is positive.
            (scaled + divisor / 2) / divisor
        }
    }

    /// The split conversion must beat a single `s * 1e9` multiply, which
    /// is the whole reason it exists. At epoch scale the product's ULP is
    /// 256 ns, so the naive form discards tens of nanoseconds the input
    /// still carried.
    #[test]
    fn gps_nanos_beat_a_naive_multiply() {
        // Written as the f64 actually stores it: a longer literal is
        // rounded to this anyway, which is the same lossiness the
        // function exists to handle.
        let seconds = 1_757_376_000.123_456_7_f64;
        let split =
            i128::from(epoch_seconds_to_nanos(seconds).expect("a present-day fix converts"));
        let naive = (seconds * 1e9) as i128;
        let exact = exact_nanos(seconds);

        // One nanosecond of slack: the split rounds once when scaling the
        // fraction, so it is allowed to sit on either side of exact, but
        // nowhere further.
        assert!(
            (split - exact).abs() <= 1,
            "split {split} should be within 1 ns of the exact {exact}"
        );
        assert!(
            (naive - exact).abs() > 1,
            "if the naive multiply were this accurate the split would be pointless; \
             naive {naive} vs exact {exact}"
        );
        assert!(
            (split - exact).abs() < (naive - exact).abs(),
            "split {split} should sit closer to {exact} than naive {naive}"
        );
    }

    /// A value an `f64` holds exactly, whose nanoseconds can therefore be
    /// written down as an integer literal with no arithmetic at all. The
    /// clearest possible ground truth, and it still separates the two
    /// conversions.
    #[test]
    fn gps_nanos_are_exact_for_a_binary_fraction() {
        // 0.125 == 2^-3, exact in binary.
        let seconds = 1_757_376_000.125_f64;
        assert_eq!(
            epoch_seconds_to_nanos(seconds),
            Some(1_757_376_000_125_000_000)
        );
        assert_ne!(
            (seconds * 1e9) as i64,
            1_757_376_000_125_000_000,
            "the naive multiply should miss even an exactly-held input"
        );
    }

    /// `i64` nanoseconds run out mid-second in 2262, and the last second
    /// is where a range check that only looks at whole seconds lets an
    /// overflow through.
    #[test]
    fn gps_nanos_refuse_the_final_partial_second() {
        let last_whole = (i64::MAX / 1_000_000_000) as f64; // 9_223_372_036
        assert!(epoch_seconds_to_nanos(last_whole).is_some());
        // Same whole second, but the fraction pushes it past i64::MAX.
        assert_eq!(epoch_seconds_to_nanos(last_whole + 0.9), None);
    }

    #[test]
    fn gps_nanos_round_trip_whole_seconds() {
        assert_eq!(epoch_seconds_to_nanos(0.0), Some(0));
        assert_eq!(epoch_seconds_to_nanos(1.0), Some(1_000_000_000));
        assert_eq!(
            epoch_seconds_to_nanos(1_757_376_000.0),
            Some(1_757_376_000_000_000_000)
        );
    }

    /// Garbage in the health tree must not become a plausible timestamp.
    #[test]
    fn gps_nanos_reject_the_unrepresentable() {
        assert_eq!(epoch_seconds_to_nanos(f64::NAN), None);
        assert_eq!(epoch_seconds_to_nanos(f64::INFINITY), None);
        assert_eq!(epoch_seconds_to_nanos(-1.0), None);
        // i64 nanoseconds run out in 2262; past that there is no answer
        // to give rather than a wrapped one.
        assert_eq!(epoch_seconds_to_nanos(1e19), None);
    }

    #[test]
    fn validate_iq_mode_accepts_at_boundary() {
        // span * 1.5 == clock; ≤ is allowed.
        validate_iq_mode(DEFAULT_RECEIVER_CLOCK_HZ / 1.5, DEFAULT_RECEIVER_CLOCK_HZ)
            .expect("boundary case should validate");
    }

    #[test]
    fn validate_iq_mode_rejects_above_boundary() {
        // span just above the limit must be rejected.
        let just_over = DEFAULT_RECEIVER_CLOCK_HZ / 1.5 * 1.000_001;
        let err = validate_iq_mode(just_over, DEFAULT_RECEIVER_CLOCK_HZ)
            .expect_err("expected violation when span > clock / 1.5");
        let msg = err.to_string();
        assert!(
            msg.contains("IQ Mode constraint"),
            "error should reference IQ Mode constraint, got: {msg}"
        );
    }

    #[test]
    fn validate_iq_mode_rejects_zero_or_negative() {
        assert!(validate_iq_mode(0.0, DEFAULT_RECEIVER_CLOCK_HZ).is_err());
        assert!(validate_iq_mode(-1.0, DEFAULT_RECEIVER_CLOCK_HZ).is_err());
        assert!(validate_iq_mode(15.36e6, 0.0).is_err());
    }

    #[test]
    fn validate_iq_mode_rejects_non_finite() {
        assert!(validate_iq_mode(f64::NAN, DEFAULT_RECEIVER_CLOCK_HZ).is_err());
        assert!(validate_iq_mode(f64::INFINITY, DEFAULT_RECEIVER_CLOCK_HZ).is_err());
        assert!(validate_iq_mode(15.36e6, f64::INFINITY).is_err());
    }

    #[test]
    fn validate_iq_mode_passes_dji_default() {
        // 15.36 MHz IQ span must work on a default 92.16 MHz clock.
        validate_iq_mode(15.36e6, DEFAULT_RECEIVER_CLOCK_HZ)
            .expect("DJI native span must be valid against the default clock");
    }

    #[test]
    fn receiver_clock_for_label_documented_values() {
        // Each entry is taken straight from the official RTSA-API-Samples
        // README ConfigItem ↔ ActualRate table.
        let cases = [
            ("46MHz", 46_080_000.0),
            ("61MHz", 61_440_000.0),
            ("76MHz", 76_800_000.0),
            ("77MHz", 76_800_000.0), // alias
            ("92MHz", 92_160_000.0),
            ("122MHz", 122_880_000.0),
            ("184MHz", 184_320_000.0),
            ("245MHz", 245_760_000.0),
            ("492MHz", 491_520_000.0),
        ];
        for (label, expected) in cases {
            assert_eq!(
                receiver_clock_for_label(label),
                expected,
                "label {} should map to {} Hz",
                label,
                expected
            );
        }
    }

    #[test]
    fn receiver_clock_for_label_unknown_falls_back_to_integer_parse() {
        // A label we haven't enumerated still produces a sensible rate so
        // future SDK revisions don't immediately break validation.
        assert_eq!(receiver_clock_for_label("310MHz"), 310e6);
        // Garbage input falls back to the documented default clock so the
        // IQ-Mode constraint is checked against a known-safe value.
        assert_eq!(
            receiver_clock_for_label("whatever"),
            DEFAULT_RECEIVER_CLOCK_HZ
        );
    }

    #[test]
    fn default_receiver_clock_matches_92mhz_label() {
        // The default constant must agree with the label resolver to avoid
        // drift between code paths.
        assert_eq!(DEFAULT_RECEIVER_CLOCK_HZ, receiver_clock_for_label("92MHz"));
    }

    #[test]
    fn parse_and_helper_functions_reject_or_sanitize_non_finite_values() {
        assert_eq!(parse_frequency("146.52MHz").unwrap(), 146_520_000.0);
        assert_eq!(parse_frequency("100Hz").unwrap(), 100.0);
        for bad in ["NaN", "inf", "-inf", "infM", "0", "-100M", "1e309G"] {
            assert!(parse_frequency(bad).is_err(), "{bad} must be rejected");
        }
        for bad_label in ["NaN", "infMHz", "-92MHz", "0MHz", "92MHzMHz", "1e309MHz"] {
            assert_eq!(
                receiver_clock_for_label(bad_label),
                DEFAULT_RECEIVER_CLOCK_HZ,
                "bad clock label {bad_label} must fall back to default"
            );
        }
        assert_eq!(iq_sample_rate_for_bandwidth(f64::NAN), 120_000.0);
        assert_eq!(nearest_iq_sample_rate(f64::NAN), 120_000.0);
        assert_eq!(decimation_index_for_rate(f64::NAN), 9);
        assert_eq!(format_frequency(999_995.0), "1.00 MHz");
        assert_eq!(format_frequency(999_995_000.0), "1.00 GHz");
        assert_eq!(format_sample_rate(999_950.0), "1.0 Msps");
        assert_eq!(
            iq_ladder_from_top_n(61_440_000.0, 10_000).len(),
            MAX_LADDER_RUNGS
        );
        assert!(iq_ladder_from_top_n(f64::NAN, 10).is_empty());
    }

    #[test]
    fn http_port_mismatch_hint_covers_default_and_legacy_ports() {
        let on_new = http_port_mismatch_hint(DEFAULT_HTTP_URL).unwrap();
        assert!(on_new.contains("54664"), "{on_new}");

        let on_legacy = http_port_mismatch_hint("http://atc.local:54664/stream").unwrap();
        assert!(on_legacy.contains("42664"), "{on_legacy}");

        assert!(http_port_mismatch_hint("HTTPS://user:pass@[::1]:42664/proxy?a=1#b").is_some());
        assert!(http_port_mismatch_hint("http://[::1]:54664").is_some());
        assert_eq!(http_port_mismatch_hint("http://localhost:8080"), None);
        assert_eq!(http_port_mismatch_hint("http://localhost"), None);
        assert_eq!(http_port_mismatch_hint("http://user:54664@localhost"), None);
        assert_eq!(http_port_mismatch_hint("ftp://localhost:42664"), None);
        assert_eq!(http_port_mismatch_hint("http://::42664"), None);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "tokio runtime uses OS I/O driver syscalls unsupported by Miri"
    )]
    fn maybe_block_in_place_handles_all_execution_contexts() {
        // Plain OS thread
        assert_eq!(maybe_block_in_place(|| 42), 42);

        // Current-thread Tokio runtime
        let current_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert_eq!(current_rt.block_on(async { maybe_block_in_place(|| 7) }), 7);

        // Multi-thread Tokio runtime (normal worker + LocalSet)
        let multi_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        assert_eq!(multi_rt.block_on(async { maybe_block_in_place(|| 99) }), 99);
        let local = tokio::task::LocalSet::new();
        assert_eq!(
            multi_rt.block_on(local.run_until(async { maybe_block_in_place(|| 123) })),
            123
        );
    }
}
