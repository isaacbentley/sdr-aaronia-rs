//! The device's time of each IQ sample, followed from packet to read.
//!
//! The device stamps a packet with the time of its first sample, while a read
//! may begin inside a packet and span several. [`SampleClock`] holds one anchor
//! per packet that still has samples to hand out. It performs no I/O.

use std::collections::VecDeque;

/// A packet with samples not yet handed out or skipped.
#[derive(Debug)]
struct HeldPacket {
    /// Start time in nanoseconds, or `None` where the packet stated none
    /// that is representable.
    start_ns: Option<i64>,
    /// Sample rate in Hz, or `None` where the packet stated none that is
    /// finite and positive. The packet's first sample needs no rate.
    rate_hz: Option<f64>,
    /// Samples of this packet already handed out or skipped.
    consumed: u64,
    /// Samples of this packet still to come.
    left: u64,
}

/// Follows packets in and samples out, in the order they arrived.
///
/// Each packet keeps its own anchor, since packets need not be contiguous in
/// time. A time is computed from the anchor each time it is asked for, so
/// rounding does not add up across reads.
#[derive(Debug, Default)]
pub(crate) struct SampleClock {
    packets: VecDeque<HeldPacket>,
}

impl SampleClock {
    /// Queue a packet of `samples` samples whose first was taken at
    /// `start_ns`. A start of zero or less (no representable time) leaves
    /// this packet's times unknown. A rate that is not finite and positive
    /// leaves them unknown but for its first sample, which is the start.
    pub(crate) fn push(&mut self, start_ns: i64, rate_hz: f64, samples: usize) {
        if samples == 0 {
            return;
        }
        self.packets.push_back(HeldPacket {
            start_ns: (start_ns > 0).then_some(start_ns),
            rate_hz: (rate_hz.is_finite() && rate_hz > 0.0).then_some(rate_hz),
            consumed: 0,
            left: samples as u64,
        });
    }

    /// The time of the next sample to be handed out, in nanoseconds. `None`
    /// with no sample held, or where its packet's time is unknown.
    pub(crate) fn next_sample_ns(&self) -> Option<i64> {
        let packet = self.packets.front()?;
        let start_ns = packet.start_ns?;
        if packet.consumed == 0 {
            return Some(start_ns);
        }
        let rate_hz = packet.rate_hz?;
        // A float-to-int cast saturates, so an absurd offset fails the add.
        let offset_ns = (packet.consumed as f64 * 1e9 / rate_hz).round() as i64;
        start_ns.checked_add(offset_ns)
    }

    /// Account for `samples` samples handed out or skipped.
    pub(crate) fn advance(&mut self, samples: usize) {
        let mut remaining = samples as u64;
        while remaining > 0 {
            let Some(packet) = self.packets.front_mut() else {
                return;
            };
            let taken = remaining.min(packet.left);
            packet.consumed += taken;
            packet.left -= taken;
            remaining -= taken;
            if packet.left == 0 {
                self.packets.pop_front();
            }
        }
    }

    /// Forget every held packet, with the samples it describes.
    pub(crate) fn clear(&mut self) {
        self.packets.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_800_000_000_000_000_000;

    #[test]
    fn reads_smaller_than_a_packet_advance_by_their_length() {
        let mut clock = SampleClock::default();
        assert_eq!(clock.next_sample_ns(), None);
        clock.push(T0, 1e6, 10);
        assert_eq!(clock.next_sample_ns(), Some(T0));
        clock.advance(3);
        assert_eq!(clock.next_sample_ns(), Some(T0 + 3_000));
        clock.advance(4);
        assert_eq!(clock.next_sample_ns(), Some(T0 + 7_000));
        clock.advance(3);
        assert_eq!(clock.next_sample_ns(), None);
    }

    #[test]
    fn a_read_spanning_packets_lands_on_each_packets_own_anchor() {
        let mut clock = SampleClock::default();
        clock.push(T0, 1e6, 4);
        // Not contiguous: 4 us of samples, the next starts 9 us later.
        clock.push(T0 + 9_000, 1e6, 4);
        clock.push(T0 + 100_000, 1e6, 4);
        clock.advance(6);
        assert_eq!(clock.next_sample_ns(), Some(T0 + 11_000));
        clock.advance(2);
        assert_eq!(clock.next_sample_ns(), Some(T0 + 100_000));
    }

    #[test]
    fn a_rate_change_takes_effect_with_its_packet() {
        let mut clock = SampleClock::default();
        clock.push(T0, 1e6, 2);
        clock.push(T0 + 2_000, 2e6, 4);
        clock.advance(1);
        assert_eq!(clock.next_sample_ns(), Some(T0 + 1_000));
        clock.advance(2);
        assert_eq!(clock.next_sample_ns(), Some(T0 + 2_500));
    }

    #[test]
    fn an_invalid_time_is_unknown_until_the_next_valid_packet() {
        for start_ns in [0, -1] {
            let mut clock = SampleClock::default();
            clock.push(start_ns, 1e6, 2);
            clock.push(T0, 1e6, 2);
            assert_eq!(clock.next_sample_ns(), None, "{start_ns}");
            clock.advance(1);
            assert_eq!(clock.next_sample_ns(), None);
            clock.advance(1);
            assert_eq!(clock.next_sample_ns(), Some(T0));
        }
    }

    #[test]
    fn without_a_rate_only_the_packets_first_sample_has_a_time() {
        for rate_hz in [0.0, -1e6, f64::NAN, f64::INFINITY] {
            let mut clock = SampleClock::default();
            clock.push(T0, rate_hz, 2);
            clock.push(T0 + 5_000, 1e6, 2);
            // The first sample is the packet's start, whatever the rate.
            assert_eq!(clock.next_sample_ns(), Some(T0), "{rate_hz}");
            clock.advance(1);
            assert_eq!(clock.next_sample_ns(), None, "{rate_hz}");
            clock.advance(1);
            assert_eq!(clock.next_sample_ns(), Some(T0 + 5_000));
        }
    }

    #[test]
    fn an_unrepresentable_sample_time_is_unknown() {
        let mut clock = SampleClock::default();
        clock.push(i64::MAX - 500, 1e6, 2);
        clock.advance(1);
        assert_eq!(clock.next_sample_ns(), None);
    }

    #[test]
    fn a_packet_without_a_valid_start_is_never_dated_1970() {
        // As both native read paths hand a packet's start to `push`.
        for start_s in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -1.0] {
            let mut clock = SampleClock::default();
            let start_ns = crate::utils::epoch_seconds_to_nanos(start_s).unwrap_or(0);
            clock.push(start_ns, 1e6, 2);
            assert_eq!(clock.next_sample_ns(), None, "{start_s}");
            clock.advance(1);
            assert_eq!(clock.next_sample_ns(), None, "{start_s}");
        }
    }

    #[test]
    fn a_packet_without_samples_does_not_date_the_next_read() {
        let mut clock = SampleClock::default();
        clock.push(T0 - 1_000_000, 1e6, 0);
        assert_eq!(clock.next_sample_ns(), None);
        clock.push(T0, 1e6, 2);
        assert_eq!(clock.next_sample_ns(), Some(T0));
    }

    #[test]
    fn clear_forgets_every_held_packet() {
        let mut clock = SampleClock::default();
        clock.push(T0, 1e6, 4);
        clock.push(T0 + 4_000, 1e6, 4);
        clock.advance(1);
        clock.clear();
        assert_eq!(clock.next_sample_ns(), None);
        clock.push(T0 + 100_000, 1e6, 4);
        assert_eq!(clock.next_sample_ns(), Some(T0 + 100_000));
    }

    #[test]
    fn an_extreme_rate_saturates_without_panicking() {
        let mut clock = SampleClock::default();
        // Each sample is longer than any representable time, then shorter
        // than a nanosecond.
        clock.push(T0, f64::MIN_POSITIVE, 3);
        clock.push(T0 + 5_000, f64::MAX, 3);
        clock.advance(1);
        assert_eq!(clock.next_sample_ns(), None);
        clock.advance(3);
        assert_eq!(clock.next_sample_ns(), Some(T0 + 5_000));
        clock.advance(usize::MAX);
        assert_eq!(clock.next_sample_ns(), None);
    }

    #[test]
    fn no_drift_over_ten_million_samples_in_odd_reads() {
        const TOTAL: u64 = 10_000_000;
        let mut clock = SampleClock::default();
        clock.push(T0, 92.16e6, TOTAL as usize + 1);
        let mut consumed = 0u64;
        for size in [1u64, 7, 333, 4_095, 16_383, 65_537].into_iter().cycle() {
            let size = size.min(TOTAL - consumed);
            clock.advance(size as usize);
            consumed += size;
            // One sample at 92.16 MS/s is 3125/288 ns: the same anchor
            // arithmetic in integers, rounding halves up.
            let offset_ns = (consumed * 3_125 * 2 + 288) / 576;
            assert_eq!(clock.next_sample_ns(), Some(T0 + offset_ns as i64));
            if consumed == TOTAL {
                break;
            }
        }
        assert_eq!(clock.next_sample_ns(), Some(T0 + 108_506_944));
    }
}
