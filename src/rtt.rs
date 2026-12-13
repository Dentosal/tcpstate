use core::time::Duration;

use crate::options::{MAX_RTO, MIN_RTO};

fn duration_absdiff(a: Duration, b: Duration) -> Duration {
    if a > b {
        a - b
    } else {
        b - a
    }
}

/// Timings per https://datatracker.ietf.org/doc/html/rfc6298
#[derive(Debug, Clone)]
pub struct Timings {
    /// Retransmission timeout
    pub rto: Duration,
    /// Smoothed round-trip time
    srtt: Duration,
    /// RTT variation
    rtt_var: Duration,
    /// At least one RTT sample has been taken
    has_sample: bool,
}
impl Timings {
    /// Smoothed round-trip time, zero before the first sample
    pub fn srtt(&self) -> Duration {
        self.srtt
    }

    /// RFC 6298 section 2
    pub fn update_rtt(&mut self, rtt: Duration) {
        if !self.has_sample {
            self.has_sample = true;
            self.srtt = rtt;
            self.rtt_var = rtt / 2;
        } else {
            self.rtt_var = (3 * self.rtt_var + duration_absdiff(self.srtt, rtt)) / 4;
            self.srtt = (7 * self.srtt + rtt) / 8;
        }
        let clock_granularity = Duration::ZERO; // TODO
        self.rto = (self.srtt + (4 * self.rtt_var).max(clock_granularity))
            .max(MIN_RTO)
            .min(MAX_RTO);
        log::trace!(
            "RTT sample {:?}, srtt={:?} rto={:?}",
            rtt,
            self.srtt,
            self.rto
        );
    }
}
impl Default for Timings {
    fn default() -> Self {
        Self {
            rto: MIN_RTO,
            srtt: Duration::ZERO,
            rtt_var: Duration::ZERO,
            has_sample: false,
        }
    }
}
