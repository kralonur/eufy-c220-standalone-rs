//! Timing and retry policy for the 8 kHz mono PCMA microphone.

/// Microseconds per mono PCMA byte (one sample). A configured 320-sample
/// block spans 40 ms, but the encoder can also deliver shorter blocks.
const CAPTURE_SAMPLE_US: u64 = 1_000_000 / 8_000;

/// Each block starts after the *previous* block's samples. For a stream
/// starting unstamped, retain the counter's one-block initial offset.
#[derive(Default)]
pub(super) struct CaptureClock {
    next_us: Option<u64>,
}

impl CaptureClock {
    pub(super) fn timestamp(&mut self, stamp: u64, bytes: usize) -> u64 {
        let duration = bytes as u64 * CAPTURE_SAMPLE_US;
        let start = if stamp == 0 {
            self.next_us.unwrap_or(duration)
        } else {
            stamp
        };
        self.next_us = Some(start.saturating_add(duration));
        start
    }
}

/// Back off from 10 ms to 320 ms, keeping shutdown responsive.
pub(super) fn capture_retry_us(failures: u32) -> u32 {
    10_000 << failures.saturating_sub(1).min(5)
}

#[cfg(test)]
#[test]
fn microphone_fallback_uses_previous_block_length_and_reanchors() {
    let mut clock = CaptureClock::default();
    assert_eq!(clock.timestamp(0, 320), 40_000);
    assert_eq!(clock.timestamp(0, 160), 80_000);
    assert_eq!(clock.timestamp(0, 320), 100_000);
    assert_eq!(clock.timestamp(1_000_000, 320), 1_000_000);
    assert_eq!(clock.timestamp(0, 160), 1_040_000);
    assert_eq!(clock.timestamp(0, 160), 1_060_000);
}

#[cfg(test)]
#[test]
fn microphone_retry_is_delayed_and_bounded() {
    assert_eq!(capture_retry_us(1), 10_000);
    assert_eq!(capture_retry_us(2), 20_000);
    assert_eq!(capture_retry_us(6), 320_000);
    assert_eq!(capture_retry_us(u32::MAX), 320_000);
}
