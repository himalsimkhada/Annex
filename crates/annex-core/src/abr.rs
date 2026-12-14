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
//!
//! Wi-Fi often queues packets before it drops them: lag climbs while loss
//! stays at zero. So lag well above this stream's own recent best, for
//! 3 seconds while it sends a lot, backs off too (without more FEC).
//! The sender applies changes at the next frame boundary.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::modes::MIN_KBPS;

pub const DEFAULT_FEC: u8 = 10;
pub const MAX_ADAPTIVE_FEC: u8 = 30;
const LOSS_BAD: f64 = 0.01;
const LOSS_CLEAN: f64 = 0.001;
/// Recovery stops this far below the rate where loss struck.
pub const CEILING_MARGIN: f64 = 0.85;
/// Clean seconds before the ceiling is tested 10 % higher.
const PROBE_SECS: u32 = 300;
/// After a back-off, loss reports arrive late (bunched up when the network
/// is jammed) and the queue still drains: loss within this time is the
/// same hiccup.
const HICCUP: Duration = Duration::from_secs(3);
/// With no known limit, a stream starts here and climbs to its target.
pub const GENTLE_START_KBPS: u32 = 30_000;
/// Lag this far above the recent best counts as a filling queue.
const LAG_RISE_MS: f32 = 20.0;
const LAG_SECS: u32 = 3;
/// Seconds of lag history the best is taken from.
const LAG_WINDOW: usize = 60;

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
    lag_hist: VecDeque<f32>,
    lag_secs: u32,
    /// Seconds to wait after a lag back-off for the queue to drain.
    lag_cooldown: u32,
    /// The last change was for lag, not loss.
    lag_backoff: bool,
    /// Until when further loss is the same hiccup.
    hiccup_until: Option<Instant>,
    /// This stream's share of what the link carries, if it's limited.
    share_kbps: Option<u32>,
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
            lag_hist: VecDeque::new(),
            lag_secs: 0,
            lag_cooldown: 0,
            lag_backoff: false,
            hiccup_until: None,
            share_kbps: None,
        }
    }

    /// Whether the last change from [`Self::on_report_lag`] was for lag.
    pub fn backed_off_for_lag(&self) -> bool {
        self.lag_backoff
    }

    /// Feeds one second of loss and the stream's lag (capture to screen),
    /// when it was sending enough for the network to matter. Returns the
    /// new `(bitrate, fec)` when they change.
    pub fn on_report_lag(&mut self, loss_ratio: f64, lag_ms: Option<f32>) -> Option<(u32, u8)> {
        self.on_report_lag_at(loss_ratio, lag_ms, Instant::now())
    }

    /// [`Self::on_report_lag`] at a given time (for tests).
    pub fn on_report_lag_at(&mut self, loss_ratio: f64, lag_ms: Option<f32>, now: Instant) -> Option<(u32, u8)> {
        self.lag_backoff = false;
        if loss_ratio <= LOSS_BAD
            && let Some(lag) = lag_ms
        {
            let best = self.lag_hist.iter().copied().fold(f32::INFINITY, f32::min);
            if self.lag_cooldown > 0 {
                self.lag_cooldown -= 1;
                self.lag_secs = 0;
            } else if self.lag_hist.len() >= 5 && lag > best + LAG_RISE_MS {
                self.lag_secs += 1;
            } else {
                self.lag_secs = 0;
            }
            if self.lag_hist.len() == LAG_WINDOW {
                self.lag_hist.pop_front();
            }
            self.lag_hist.push_back(lag);
            if self.lag_secs >= LAG_SECS && self.bitrate_kbps > MIN_KBPS {
                self.lag_secs = 0;
                self.lag_cooldown = 10;
                // Don't climb back into it.
                self.ceiling_kbps = Some(self.bitrate_kbps);
                self.ceiling_clean_secs = 0;
                self.clean_secs = 0;
                self.bitrate_kbps = ((self.bitrate_kbps as f64 * 0.85) as u32).max(MIN_KBPS);
                self.lag_backoff = true;
                return Some((self.bitrate_kbps, self.fec_percent));
            }
        } else {
            self.lag_secs = 0;
        }
        self.on_report_at(loss_ratio, now)
    }

    /// Starts at `kbps` (when nothing is known about the link) and climbs
    /// to the target from there, without treating it as a ceiling.
    pub fn start_at(&mut self, kbps: u32) {
        self.bitrate_kbps = self.bitrate_kbps.min(kbps.max(MIN_KBPS));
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

    /// Sets this stream's share of the link (`None`: no limit known).
    /// Above it the bitrate drops at once; below, it climbs toward it as
    /// usual. Returns the new `(bitrate, fec)` when it dropped.
    pub fn set_share(&mut self, kbps: Option<u32>) -> Option<(u32, u8)> {
        self.share_kbps = kbps.map(|k| k.max(MIN_KBPS));
        let top = self.top();
        (self.bitrate_kbps > top).then(|| {
            self.bitrate_kbps = top;
            (self.bitrate_kbps, self.fec_percent)
        })
    }

    /// Where recovery stops: the cap, the share of the link, and 85 % of
    /// where loss struck, but never under the minimum.
    fn top(&self) -> u32 {
        let mut top = self.cap_kbps.min(self.share_kbps.unwrap_or(u32::MAX));
        if let Some(c) = self.ceiling_kbps {
            top = top.min((c as f64 * CEILING_MARGIN) as u32);
        }
        top.max(MIN_KBPS.min(self.cap_kbps))
    }

    /// Moves to a new target: the bitrate restarts at `kbps`, which is also
    /// the new cap. FEC and the loss history are kept.
    pub fn retarget(&mut self, kbps: u32) {
        self.cap_kbps = kbps;
        self.bitrate_kbps = kbps.min(self.top());
        self.clean_secs = 0;
    }

    pub fn fec_percent(&self) -> u8 {
        self.fec_percent
    }

    /// Feeds one second of loss. Returns the new `(bitrate, fec)` when they change.
    pub fn on_report(&mut self, loss_ratio: f64) -> Option<(u32, u8)> {
        self.on_report_at(loss_ratio, Instant::now())
    }

    /// [`Self::on_report`] at a given time (for tests).
    pub fn on_report_at(&mut self, loss_ratio: f64, now: Instant) -> Option<(u32, u8)> {
        let before = (self.bitrate_kbps, self.fec_percent);
        if loss_ratio > LOSS_BAD && self.hiccup_until.is_some_and(|t| now < t) {
            self.clean_secs = 0;
            self.bad_secs = 0;
            return None;
        }
        if loss_ratio > LOSS_BAD {
            self.clean_secs = 0;
            self.bad_secs += 1;
            self.ceiling_clean_secs = 0;
            if self.bad_secs >= 2 {
                self.bad_secs = 0;
                self.hiccup_until = Some(now + HICCUP);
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
                    let limit = self.top();
                    // Climbs toward the limit, faster when far below it
                    // (a display that just got a bigger share); never
                    // lowers the bitrate.
                    let step = if (self.bitrate_kbps as u64) * 10 < limit as u64 * 7 { 1.25 } else { 1.1 };
                    let up = ((self.bitrate_kbps as f64 * step) as u32).min(limit);
                    self.bitrate_kbps = up.max(self.bitrate_kbps);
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

/// What all streams together carry before the link loses packets.
///
/// Wi-Fi varies and loses the odd burst, so one bad moment mustn't set it:
/// losses right after a stream starts (keyframes, mode switches) are
/// ignored, it drops at most 25 % at a time and once per 30 s, and it rises
/// again when the link carries more without loss, or after 2 clean minutes.
#[derive(Debug, Clone, Default)]
pub struct LinkLimit {
    kbps: Option<u32>,
    set_at: Option<Instant>,
    lowered_at: Option<Instant>,
    clean_secs: u32,
    /// Remembered from an earlier run, not measured in this one.
    seeded: bool,
}

/// Losses this soon after a stream starts say nothing about the link.
pub const SETTLE: Duration = Duration::from_secs(10);
const LOWER_EVERY: Duration = Duration::from_secs(30);
const TTL: Duration = Duration::from_secs(30 * 60);
const RAISE_SECS: u32 = 120;

impl LinkLimit {
    /// Starts from a limit remembered from an earlier run.
    pub fn seed(&mut self, kbps: u32, now: Instant) {
        *self = LinkLimit { kbps: Some(kbps), set_at: Some(now), seeded: true, ..Default::default() };
    }

    /// Drops a remembered limit that turned out to be for another link.
    /// A limit measured in this run stays.
    pub fn forget_seeded(&mut self) -> bool {
        let was = self.seeded;
        if was {
            *self = LinkLimit::default();
        }
        was
    }

    pub fn kbps(&self, now: Instant) -> Option<u32> {
        self.kbps.filter(|_| self.set_at.is_some_and(|t| now.duration_since(t) < TTL))
    }

    /// Loss struck while all streams sent `sending`. `settling`: a stream
    /// started in the last few seconds. Returns the new limit if it changed.
    pub fn on_loss(&mut self, sending: u32, settling: bool, now: Instant) -> Option<u32> {
        self.clean_secs = 0;
        if settling || sending == 0 || self.lowered_at.is_some_and(|t| now.duration_since(t) < LOWER_EVERY) {
            return None;
        }
        let new = match self.kbps(now) {
            None => sending,
            // Loss above the limit says nothing new.
            Some(k) if sending >= k => return None,
            Some(k) => sending.max((k as f64 * 0.75) as u32),
        };
        self.kbps = Some(new);
        self.set_at = Some(now);
        self.lowered_at = Some(now);
        self.seeded = false;
        Some(new)
    }

    /// One second with no loss while all streams sent `sending`. Returns
    /// the new limit if it rose.
    pub fn on_clean(&mut self, sending: u32, now: Instant) -> Option<u32> {
        let k = self.kbps(now)?;
        self.clean_secs += 1;
        let new = if sending > k {
            // Carried more than we thought, cleanly.
            sending
        } else if self.clean_secs >= RAISE_SECS {
            (k as f64 * 1.1) as u32
        } else {
            return None;
        };
        self.clean_secs = 0;
        self.kbps = Some(new);
        self.set_at = Some(now);
        self.seeded = false;
        Some(new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_limit_ignores_blips_and_recovers() {
        let t0 = Instant::now();
        let s = |n: u64| t0 + Duration::from_secs(n);
        let mut l = LinkLimit::default();
        assert_eq!(l.on_loss(40_000, true, s(0)), None);
        assert_eq!(l.on_loss(134_000, false, s(1)), Some(134_000));
        // Again 2 s later: ignored. 40 s later at 60: down only 25 %.
        assert_eq!(l.on_loss(99_000, false, s(3)), None);
        assert_eq!(l.on_loss(60_000, false, s(41)), Some(100_500));
        assert_eq!(l.on_loss(120_000, false, s(80)), None);
        // Carries 110 cleanly: that's the limit now.
        assert_eq!(l.on_clean(110_000, s(81)), Some(110_000));
        for n in 0..119 {
            assert_eq!(l.on_clean(50_000, s(82 + n)), None);
        }
        assert_eq!(l.on_clean(50_000, s(201)), Some(121_000));
        assert_eq!(l.kbps(s(201 + 1800)), None);
    }

    #[test]
    fn backs_off_when_lag_climbs() {
        let mut a = AbrController::new(100_000, 100_000);
        for _ in 0..10 {
            assert_eq!(a.on_report_lag(0.0, Some(20.0)), None);
        }
        assert_eq!(a.on_report_lag(0.0, Some(45.0)), None);
        assert_eq!(a.on_report_lag(0.0, Some(50.0)), None);
        assert_eq!(a.on_report_lag(0.0, Some(48.0)), Some((85_000, DEFAULT_FEC)));
        assert!(a.backed_off_for_lag());
        assert_eq!(a.ceiling_kbps(), Some(100_000));
        // A blip, or no lag figure (a still screen), doesn't count.
        // Still high while the queue drains: waits 10 s before backing off again.
        for _ in 0..10 {
            assert_eq!(a.on_report_lag(0.0, Some(48.0)), None);
        }
        assert_eq!(a.on_report_lag(0.0, Some(60.0)), None);
        assert_eq!(a.on_report_lag(0.0, Some(20.0)), None);
        assert_eq!(a.on_report_lag(0.0, None), None);
        assert!(!a.backed_off_for_lag());
    }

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
    fn one_hiccup_counts_once_and_keeps_the_floor() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut a = AbrController::new(30_000, 70_000);
        a.on_report_at(0.3, at(0));
        assert_eq!(a.on_report_at(0.3, at(1000)), Some((24_000, 15)));
        // Reports of the same hiccup, bunched up and late: no second back-off.
        assert_eq!(a.on_report_at(0.1, at(1300)), None);
        assert_eq!(a.on_report_at(0.1, at(1600)), None);
        assert_eq!(a.on_report_at(0.1, at(3900)), None);
        assert_eq!(a.bitrate_kbps(), 24_000);
        // A new one after 3 s backs off again; recovery stops at 85 % of 24.
        a.on_report_at(0.2, at(5000));
        assert_eq!(a.on_report_at(0.2, at(6000)), Some((20_000, 20)));
        for n in 0..30 {
            a.on_report_at(0.0, at(7000 + n * 1000));
        }
        assert_eq!(a.bitrate_kbps(), 20_400);
        // Struck at 20.4: 85 % would be 17.3, but it holds the 20 floor.
        a.on_report_at(0.2, at(40_000));
        assert_eq!(a.on_report_at(0.2, at(41_000)), Some((20_000, 19)));
        for n in 0..30 {
            a.on_report_at(0.0, at(42_000 + n * 1000));
        }
        assert_eq!(a.bitrate_kbps(), 20_000);
    }

    #[test]
    fn gentle_start_climbs_to_the_target() {
        let mut a = AbrController::new(71_000, 71_000);
        a.start_at(GENTLE_START_KBPS);
        assert_eq!(a.bitrate_kbps(), 30_000);
        for _ in 0..60 {
            a.on_report(0.0);
        }
        assert_eq!(a.bitrate_kbps(), 71_000);
    }

    #[test]
    fn remembered_limit_until_measured() {
        let now = Instant::now();
        let mut l = LinkLimit::default();
        l.seed(60_000, now);
        assert_eq!(l.kbps(now), Some(60_000));
        assert!(l.forget_seeded());
        assert_eq!(l.kbps(now), None);
        // Measured in this run: kept even if the link name changes later.
        l.seed(60_000, now);
        l.on_clean(70_000, now);
        assert!(!l.forget_seeded());
        assert_eq!(l.kbps(now), Some(70_000));
    }

    #[test]
    fn share_caps_and_climbs() {
        let mut a = AbrController::new(70_000, 70_000);
        // The link's share for this display: drops at once.
        assert_eq!(a.set_share(Some(30_000)), Some((30_000, DEFAULT_FEC)));
        for _ in 0..100 {
            a.on_report(0.0);
        }
        assert_eq!(a.bitrate_kbps(), 30_000);
        // The other display went still: the share grows, and it climbs to it.
        assert_eq!(a.set_share(Some(45_000)), None);
        for _ in 0..50 {
            a.on_report(0.0);
        }
        assert_eq!(a.bitrate_kbps(), 45_000);
        // Never below the minimum.
        assert_eq!(a.set_share(Some(5_000)), Some((MIN_KBPS, DEFAULT_FEC)));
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
