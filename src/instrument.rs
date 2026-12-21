//! Measurements made on the native receive path. No device I/O is needed
//! to read a snapshot. Counters start over when the device is opened.

/// Counts of affected SDK packets, never estimates of samples lost.
/// An accuracy warning can mean missing calibration or clock instability.
/// It is independent of transport loss and does not identify the cause.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "http", derive(serde::Serialize))]
pub struct InstrumentHealth {
    /// USB link speed as reported by the selected device at open. Unknown
    /// for callers who open directly without a discovery record.
    pub usb_superspeed: Option<bool>,
    pub packets: u64,
    pub inaccurate_packets: u64,
    pub consecutive_inaccurate: u64,
    pub overflow_packets: u64,
    pub dropped_warnings: u64,
    /// Excludes the initial stream boundary.
    pub time_discontinuities: u64,
    pub invalid_spectrum_bins: u64,
    /// RF center minus delivered center for ECO transceiver reception.
    /// None when the two centers cannot be configured separately.
    pub receiver_offset_hz: Option<f64>,
}

#[cfg(any(
    test,
    all(
        feature = "native-sdk",
        any(target_os = "linux", target_os = "windows"),
        target_pointer_width = "64"
    )
))]
impl InstrumentHealth {
    pub(crate) fn packet(
        &mut self,
        inaccurate: bool,
        overflow: bool,
        dropped: bool,
        discontinuity: bool,
    ) {
        self.time_discontinuities += u64::from(discontinuity && self.packets != 0);
        self.packets += 1;
        self.overflow_packets += u64::from(overflow);
        self.dropped_warnings += u64::from(dropped);
        self.inaccurate_packets += u64::from(inaccurate);
        self.consecutive_inaccurate = if inaccurate {
            self.consecutive_inaccurate + 1
        } else {
            0
        };
    }

    pub(crate) fn spectrum_bin(&mut self, dbm: f32) -> f32 {
        if dbm.is_finite() {
            dbm
        } else {
            self.invalid_spectrum_bins += 1;
            // Missing dBm must never win a max-hold or count as power.
            f32::NEG_INFINITY
        }
    }
}

/// Average time per sweep within one SDK packet, when the device supplies
/// both edges of the interval. An absent/invalid clock stays unknown.
pub fn sweep_period_s(start: f64, end: f64, frames: usize) -> Option<f64> {
    if frames == 0 || !start.is_finite() || start < 0.0 || !end.is_finite() || end <= start {
        return None;
    }
    Some((end - start) / frames as f64)
}

/// Choose an ECO RF center for a demodulated band, preferring the upper
/// side. Leave the centers aligned when the translated passband cannot
/// fit. The IQ clock is 1.5 times the demodulated width on this path.
#[cfg(any(
    test,
    all(
        feature = "native-sdk",
        any(target_os = "linux", target_os = "windows"),
        target_pointer_width = "64"
    )
))]
pub(crate) fn offset_center_hz(center: f64, width: f64, rf_span: f64, min: f64, max: f64) -> f64 {
    let offset = 0.5 * width * crate::utils::IQ_RATE_CLOCK_RATIO + 1e6;
    if offset + width / 2.0 <= rf_span / 2.0 {
        for candidate in [center + offset, center - offset] {
            if (min..=max).contains(&candidate) {
                return candidate;
            }
        }
    }
    center
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_bins_cannot_turn_into_carriers() {
        let mut h = InstrumentHealth::default();
        let peak = [-100., f32::NAN, f32::INFINITY, f32::NEG_INFINITY]
            .into_iter()
            .map(|x| h.spectrum_bin(x))
            .fold(f32::NEG_INFINITY, f32::max);
        assert_eq!(peak, -100.);
        assert_eq!(h.invalid_spectrum_bins, 3);
        assert_eq!(h.spectrum_bin(0.), 0.);
    }

    #[test]
    fn accuracy_and_startup_are_independent_of_loss() {
        let mut h = InstrumentHealth::default();
        h.packet(true, false, false, true);
        h.packet(true, false, false, false);
        assert_eq!((h.consecutive_inaccurate, h.time_discontinuities), (2, 0));
        h.packet(false, true, true, true);
        assert_eq!(
            (h.packets, h.inaccurate_packets, h.consecutive_inaccurate),
            (3, 2, 0)
        );
        assert_eq!(
            (
                h.overflow_packets,
                h.dropped_warnings,
                h.time_discontinuities
            ),
            (1, 1, 1)
        );
    }

    #[test]
    fn time_is_per_frame_or_unknown() {
        assert_eq!(sweep_period_s(3., 3.75, 3), Some(0.25));
        for (start, end, n) in [
            (1., 1., 2),
            (2., 1., 1),
            (1., 2., 0),
            (f64::NAN, 5., 1),
            (1., f64::INFINITY, 1),
        ] {
            assert_eq!(sweep_period_s(start, end, n), None);
        }
    }

    #[test]
    fn offset_keeps_the_full_demodulated_passband_in_range() {
        assert_eq!(offset_center_hz(100e6, 2e6, 20e6, 22e6, 8e9), 102.5e6);
        assert_eq!(offset_center_hz(8e9, 2e6, 20e6, 22e6, 8e9), 8e9 - 2.5e6);
        assert_eq!(offset_center_hz(100e6, 2e6, 20e6, 99e6, 101e6), 100e6);
        assert_eq!(offset_center_hz(100e6, 8e6, 20e6, 22e6, 8e9), 100e6);
    }
}
