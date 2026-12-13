//! Adaptive bitrate and FEC (spec 8.6).
//!
//! Driven by the receiver's once-per-second loss report:
//! - loss > 1 % for 2 consecutive seconds → bitrate × 0.8 and more FEC;
//! - 10 clean seconds → bitrate × 1.1 (up to the cap) and FEC back toward default.
//!
//! The rate where loss struck is remembered as the link's ceiling: recovery
//! climbs to 85 % of it, not back into it, so a Wi-Fi link that tops out at
//! 70 Mbit/s doesn't stutter every minute as the bitrate climbs past it again.
//! After 5 clean minutes the ceiling is raised 10 % to see if the link got better.
//! The sender applies changes at the next frame boundary.

use crate::modes::MIN_KBPS;

pub const DEFAULT_FEC: u8 = 10;
pub const MAX_ADAPTIVE_FEC: u8 = 30;
const LOSS_BAD: f64 = 0.01;
const LOSS_CLEAN: f64 = 0.001;
/// Recovery stops this far below the rate where loss struck.
pub const CEILING_MARGIN: f64 = 0.85;
/// Clean seconds before the ceiling is tested 10 % higher.
const PROBE_SECS: u32 = 300;

#[derive(Debug, Clone)]
pub struct AbrController {
    bitrate_kbps: u32,
    cap_kbps: u32,
    fec_percent: u8,
    bad_secs: u32,
    clean_secs: u32,
    /// The rate loss struck at, if it has.
    ceiling_kbps: Option<u32>,
    ceiling_clean_secs: u32,
}

impl AbrController {
    pub fn new(initial_kbps: u32, cap_kbps: u32) -> Self {
        AbrController {
            bitrate_kbps: initial_kbps.min(cap_kbps),
            cap_kbps,
            fec_percent: DEFAULT_FEC,
            bad_secs: 0,
            clean_secs: 0,
            ceiling_kbps: None,
            ceiling_clean_secs: 0,
        }
    }

    /// Starts no higher than `kbps`, a rate learned to be safe on this link
    /// (by other streams), and treats it as below the ceiling.
    pub fn start_below(&mut self, kbps: u32) {
        let kbps = kbps.max(MIN_KBPS);
        if kbps < self.bitrate_kbps {
            self.bitrate_kbps = kbps;
            self.ceiling_kbps = Some((kbps as f64 / CEILING_MARGIN) as u32);
        }
    }

    /// The rate loss struck at, if it has.
    pub fn ceiling_kbps(&self) -> Option<u32> {
        self.ceiling_kbps
    }

    pub fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps
    }

    /// The most this controller will raise the bitrate to.
    pub fn cap_kbps(&self) -> u32 {
        self.cap_kbps
    }

    /// Moves to a new target: the bitrate restarts at `kbps`, which is also
    /// the new cap. FEC and the loss history are kept.
    pub fn retarget(&mut self, kbps: u32) {
        self.cap_kbps = kbps;
        self.bitrate_kbps = kbps;
        self.clean_secs = 0;
    }

    pub fn fec_percent(&self) -> u8 {
        self.fec_percent
    }

    /// Feeds one second of loss. Returns the new `(bitrate, fec)` when they change.
    pub fn on_report(&mut self, loss_ratio: f64) -> Option<(u32, u8)> {
        let before = (self.bitrate_kbps, self.fec_percent);
        if loss_ratio > LOSS_BAD {
            self.clean_secs = 0;
            self.bad_secs += 1;
            self.ceiling_clean_secs = 0;
            if self.bad_secs >= 2 {
                self.bad_secs = 0;
                self.ceiling_kbps = Some(self.bitrate_kbps);
                self.bitrate_kbps = ((self.bitrate_kbps as f64 * 0.8) as u32).max(MIN_KBPS);
                self.fec_percent = (self.fec_percent + 5).min(MAX_ADAPTIVE_FEC);
            }
        } else {
            self.bad_secs = 0;
            if loss_ratio < LOSS_CLEAN {
                self.clean_secs += 1;
                self.ceiling_clean_secs += 1;
                if self.ceiling_clean_secs >= PROBE_SECS {
                    self.ceiling_clean_secs = 0;
                    self.ceiling_kbps = self.ceiling_kbps.map(|c| (c as f64 * 1.1) as u32).filter(|c| *c < self.cap_kbps);
                }
                if self.clean_secs >= 10 {
                    self.clean_secs = 0;
                    let limit = self.ceiling_kbps.map_or(self.cap_kbps, |c| ((c as f64 * CEILING_MARGIN) as u32).min(self.cap_kbps));
                    let up = ((self.bitrate_kbps as f64 * 1.1) as u32).min(limit);
                    self.bitrate_kbps = up.max(self.bitrate_kbps.min(limit));
                    self.fec_percent = self.fec_percent.saturating_sub(2).max(DEFAULT_FEC);
                }
            } else {
                self.clean_secs = 0;
            }
        }
        let after = (self.bitrate_kbps, self.fec_percent);
        (after != before).then_some(after)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backs_off_and_recovers() {
        let mut a = AbrController::new(80_000, 80_000);
        assert_eq!(a.on_report(0.05), None);
        assert_eq!(a.on_report(0.05), Some((64_000, 15)));
        assert_eq!(a.ceiling_kbps(), Some(80_000));
        for _ in 0..9 {
            assert_eq!(a.on_report(0.0), None);
        }
        // Climbs back, but only to 85 % of where loss struck.
        assert_eq!(a.on_report(0.0), Some((68_000, 13)));
        for _ in 0..200 {
            a.on_report(0.0);
        }
        assert_eq!(a.bitrate_kbps(), 68_000);
        assert_eq!(a.fec_percent(), DEFAULT_FEC);
        // After 5 clean minutes it tries the link 10 % higher, up to the cap.
        for _ in 0..1000 {
            a.on_report(0.0);
        }
        assert_eq!(a.ceiling_kbps(), None);
        assert_eq!(a.bitrate_kbps(), 80_000);
    }

    #[test]
    fn starts_below_a_learned_limit() {
        let mut a = AbrController::new(100_000, 100_000);
        a.start_below(51_000);
        assert_eq!(a.bitrate_kbps(), 51_000);
        for _ in 0..100 {
            a.on_report(0.0);
        }
        assert_eq!(a.bitrate_kbps(), 51_000);
        a.start_below(5_000);
        assert_eq!(a.bitrate_kbps(), MIN_KBPS);
    }

    #[test]
    fn retarget_sets_start_and_cap() {
        let mut a = AbrController::new(80_000, 80_000);
        a.on_report(0.05);
        a.on_report(0.05);
        a.retarget(30_000);
        assert_eq!(a.bitrate_kbps(), 30_000);
        assert_eq!(a.cap_kbps(), 30_000);
        assert_eq!(a.fec_percent(), 15);
        for _ in 0..100 {
            a.on_report(0.0);
        }
        assert_eq!(a.bitrate_kbps(), 30_000);
    }
}
