//! Which display Automatic gives Sharp to, from what Annex measures.
//!
//! Sharp sends full colour (crisper text and fine detail) but costs twice
//! the encoder work and about twice the bitrate. It's worth it on a display
//! showing text that the Mac encodes comfortably, and not on one playing
//! video, or when the GPU or the network is already pressed. The usual
//! result is the smaller display, where Sharp costs least; but it follows
//! what's on screen, and may be no display at all.
//!
//! Switching restarts the display's encoder (its virtual display and
//! windows stay put; the PC sees a keyframe), so changes wait until the
//! better choice has held for a while, happen at most every few minutes,
//! and wait for a still moment. Reasons that protect the Mac (an encoder
//! that can't keep up, a busy GPU) act sooner.

use std::time::{Duration, Instant};

/// Sharp should take at most this share of the frame interval.
const FIT: f32 = 0.8;
/// With the GPU busy, only displays this cheap keep Sharp.
const FIT_GPU_BUSY: f32 = 0.6;
const GPU_BUSY: u8 = 75;
/// Changed frames a second, averaged over half a minute, that mean video,
/// a game or animation: Sharp gains nothing visible there.
const MOTION_VIDEO: f32 = 20.0;
/// With the network near its limit, Sharp only on displays this still.
const MOTION_LINK_TIGHT: f32 = 8.0;
/// Encoder ms per million stream pixels in Sharp (the frame is twice the
/// picture), until a display has been measured: 1080p ≈ 8 ms, 1440p ≈ 14.
const SHARP_MS_PER_MPX: f32 = 3.9;

/// How long a better choice must hold before switching for it.
const HOLD_BETTER: Duration = Duration::from_secs(60);
/// Protective reasons: how long before acting on them.
const HOLD_PROTECT: Duration = Duration::from_secs(10);
/// Least time between two switches made for a better picture.
const MIN_BETWEEN: Duration = Duration::from_secs(180);
/// Giving Sharp to a still display when none has it takes nothing from
/// another display and isn't visible: it waits less, and comes back soon
/// after a video stops.
const HOLD_UPGRADE: Duration = Duration::from_secs(15);
const MIN_BETWEEN_UPGRADE: Duration = Duration::from_secs(60);
/// How long a switch waits for a still moment before going ahead anyway.
const QUIET_WAIT: Duration = Duration::from_secs(20);

/// A display on Automatic that could run Sharp.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub id: u64,
    pub name: String,
    pub pixels: u64,
    pub fps: u32,
    /// Changed frames a second, averaged over the last half minute.
    pub motion: f32,
    /// Changed frames in the last 2 seconds: zero-ish means a still moment.
    pub recent_frames: u32,
    /// Measured Sharp encode time, if it has run Sharp lately.
    pub sharp_ms: Option<f32>,
}

impl Candidate {
    fn sharp_cost_ms(&self) -> f32 {
        self.sharp_ms.unwrap_or(self.pixels as f32 / 1e6 * SHARP_MS_PER_MPX)
    }

    fn interval_ms(&self) -> f32 {
        1000.0 / self.fps.max(1) as f32
    }

    fn quiet(&self) -> bool {
        self.recent_frames <= 2
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Ctx {
    /// Mean GPU busy over the last half minute.
    pub gpu_avg: Option<u8>,
    /// All displays together send close to what the link carries.
    pub link_tight: bool,
}

/// Why a display may not have Sharp; protective ones act sooner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unfit {
    TooCostly,
    GpuBusy,
    Video,
    LinkTight,
}

impl Unfit {
    fn protective(self) -> bool {
        matches!(self, Unfit::TooCostly | Unfit::GpuBusy)
    }

    fn say(self, c: &Candidate) -> String {
        match self {
            Unfit::TooCostly => format!(
                "Sharp would take {:.0} of the {:.0} ms each frame has; Fast keeps the lag and the Mac's load down",
                c.sharp_cost_ms(),
                c.interval_ms()
            ),
            Unfit::GpuBusy => "the Mac's GPU is busy, so Annex saves it the extra work".into(),
            Unfit::Video => "it's showing video or motion, where Sharp looks no different".into(),
            Unfit::LinkTight => "the network is near its limit and Sharp needs about twice the data".into(),
        }
    }
}

fn unfit(c: &Candidate, ctx: &Ctx) -> Option<Unfit> {
    let share = c.sharp_cost_ms() / c.interval_ms();
    if share > FIT {
        Some(Unfit::TooCostly)
    } else if ctx.gpu_avg.is_some_and(|g| g >= GPU_BUSY) && share > FIT_GPU_BUSY {
        Some(Unfit::GpuBusy)
    } else if c.motion >= MOTION_VIDEO {
        Some(Unfit::Video)
    } else if ctx.link_tight && c.motion >= MOTION_LINK_TIGHT {
        Some(Unfit::LinkTight)
    } else {
        None
    }
}

/// The best display for Sharp right now: the stillest that fits, then the
/// cheapest. `None` if none fits.
fn ideal(cands: &[Candidate], ctx: &Ctx) -> Option<u64> {
    cands
        .iter()
        .filter(|c| unfit(c, ctx).is_none())
        .min_by_key(|c| ((c.motion / 5.0) as u32, c.pixels, c.id))
        .map(|c| c.id)
}

#[derive(Debug, Default)]
pub struct SharpPicker {
    /// `None` until the first decision; then the display with Sharp, if any.
    current: Option<Option<u64>>,
    /// A different choice and since when it has been the ideal.
    pending: Option<(Option<u64>, Instant)>,
    last_switch: Option<Instant>,
    /// Why the current choice was made, for the app.
    why: Option<String>,
    /// The displays it was made among: a display turned on or off, or
    /// picked by hand, means choosing again at once.
    ids: Vec<u64>,
}

impl SharpPicker {
    /// The display Automatic gives Sharp to; decides at once the first time.
    pub fn choice(&mut self, cands: &[Candidate], ctx: &Ctx) -> Option<u64> {
        let ids: Vec<u64> = cands.iter().map(|c| c.id).collect();
        if self.current.is_none() || ids != self.ids {
            let pick = ideal(cands, ctx);
            self.why = Some(explain(pick, cands, ctx));
            self.current = Some(pick);
            self.pending = None;
            self.ids = ids;
        }
        self.current.flatten()
    }

    pub fn why(&self) -> Option<&str> {
        self.why.as_deref()
    }

    /// Once a second. Returns the new choice when Sharp should move.
    pub fn update(&mut self, cands: &[Candidate], ctx: &Ctx, now: Instant) -> Option<Option<u64>> {
        let current = self.current?;
        if cands.iter().map(|c| c.id).ne(self.ids.iter().copied()) {
            let pick = self.choice(cands, ctx);
            return (pick != current).then_some(pick);
        }
        let want = ideal(cands, ctx);
        if want == current {
            self.pending = None;
            return None;
        }
        let since = match self.pending {
            Some((p, t)) if p == want => t,
            _ => {
                self.pending = Some((want, now));
                now
            }
        };
        let held = now.duration_since(since);
        let protect = current
            .and_then(|id| cands.iter().find(|c| c.id == id))
            .and_then(|c| unfit(c, ctx))
            .is_some_and(Unfit::protective);
        let upgrade = current.is_none() && want.is_some();
        let (hold, between) = if upgrade { (HOLD_UPGRADE, MIN_BETWEEN_UPGRADE) } else { (HOLD_BETTER, MIN_BETWEEN) };
        let ready = if protect {
            held >= HOLD_PROTECT
        } else {
            held >= hold && self.last_switch.is_none_or(|t| now.duration_since(t) >= between)
        };
        if !ready {
            return None;
        }
        // Switch when the displays involved are still, so nobody sees the
        // keyframe; protective reasons and long waits go ahead anyway.
        let involved_quiet = cands.iter().filter(|c| Some(c.id) == current || Some(c.id) == want).all(Candidate::quiet);
        let waited = if protect { HOLD_PROTECT } else { hold } + QUIET_WAIT;
        if !protect && !involved_quiet && held < waited {
            return None;
        }
        self.current = Some(want);
        self.pending = None;
        self.last_switch = Some(now);
        self.why = Some(explain(want, cands, ctx));
        Some(want)
    }
}

fn explain(pick: Option<u64>, cands: &[Candidate], ctx: &Ctx) -> String {
    let name = |id: u64| cands.iter().find(|c| c.id == id).map(|c| c.name.clone()).unwrap_or_default();
    let others: Vec<String> = cands
        .iter()
        .filter(|c| Some(c.id) != pick)
        .filter_map(|c| unfit(c, ctx).map(|u| format!("{} is Fast: {}", c.name, u.say(c))))
        .collect();
    let head = match pick {
        Some(id) => format!("{} is Sharp: it's mostly still and the Mac encodes it comfortably", name(id)),
        None if cands.is_empty() => String::new(),
        None => "No display is Sharp right now".into(),
    };
    std::iter::once(head).chain(others).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(". ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asus() -> Candidate {
        Candidate { id: 1, name: "ASUS".into(), pixels: 1920 * 1080, fps: 60, motion: 1.0, recent_frames: 0, sharp_ms: None }
    }
    fn msi() -> Candidate {
        Candidate { id: 2, name: "MSI".into(), pixels: 2560 * 1440, fps: 60, motion: 1.0, recent_frames: 0, sharp_ms: None }
    }

    #[test]
    fn picks_what_fits_and_helps() {
        let ctx = Ctx::default();
        // 1440p at 60 costs ~14 of 16.7 ms: Fast. The 1080p display is Sharp.
        assert_eq!(ideal(&[asus(), msi()], &ctx), Some(1));
        assert_eq!(ideal(&[msi()], &ctx), None);
        // At 30 fps the 1440p display has the time.
        assert_eq!(ideal(&[Candidate { fps: 30, ..msi() }], &ctx), Some(2));
        // Video on the 1080p display, text on a 1440p one at 30: Sharp moves.
        let busy = Candidate { motion: 30.0, ..asus() };
        assert_eq!(ideal(&[busy.clone(), Candidate { fps: 30, ..msi() }], &ctx), Some(2));
        assert_eq!(ideal(&[busy.clone(), msi()], &ctx), None);
        // Measured beats the estimate.
        assert_eq!(ideal(&[Candidate { sharp_ms: Some(15.0), ..asus() }], &ctx), None);
        // GPU busy: only cheap Sharp. Network tight: only still displays.
        assert_eq!(ideal(&[asus()], &Ctx { gpu_avg: Some(80), ..ctx }), Some(1));
        assert_eq!(ideal(&[Candidate { sharp_ms: Some(11.0), ..asus() }], &Ctx { gpu_avg: Some(80), ..ctx }), None);
        assert_eq!(ideal(&[Candidate { motion: 10.0, ..asus() }], &Ctx { link_tight: true, ..ctx }), None);
    }

    #[test]
    fn switches_slowly_and_at_still_moments() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let ctx = Ctx::default();
        let mut p = SharpPicker::default();
        let text = Candidate { fps: 30, ..msi() };
        assert_eq!(p.choice(&[asus(), text.clone()], &ctx), Some(1));
        // The 1080p display starts playing video: the 1440p one (at 30 fps,
        // text) is better, but only after a minute of it.
        let video = Candidate { motion: 30.0, recent_frames: 60, ..asus() };
        let c = [video.clone(), text.clone()];
        assert_eq!(p.update(&c, &ctx, at(0)), None);
        assert_eq!(p.update(&c, &ctx, at(59)), None);
        // A minute on, but the video display isn't still: waits up to 20 s more.
        assert_eq!(p.update(&c, &ctx, at(61)), None);
        assert_eq!(p.update(&c, &ctx, at(81)), Some(Some(2)));
        assert!(p.why().unwrap().contains("MSI is Sharp"));
        // Back again soon after: not within 3 minutes of the last switch.
        let c = [asus(), Candidate { motion: 30.0, ..text }];
        assert_eq!(p.update(&c, &ctx, at(90)), None);
        assert_eq!(p.update(&c, &ctx, at(200)), None);
        assert_eq!(p.update(&c, &ctx, at(262)), Some(Some(1)));
    }

    #[test]
    fn chooses_again_when_displays_change() {
        let ctx = Ctx::default();
        let mut p = SharpPicker::default();
        assert_eq!(p.choice(&[msi()], &ctx), None);
        // The ASUS comes on: decided at once, no waiting.
        assert_eq!(p.update(&[asus(), msi()], &ctx, Instant::now()), Some(Some(1)));
        assert_eq!(p.choice(&[asus(), msi()], &ctx), Some(1));
    }

    #[test]
    fn sharp_comes_back_soon_after_video() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let ctx = Ctx::default();
        let mut p = SharpPicker::default();
        let video = Candidate { motion: 30.0, recent_frames: 60, ..asus() };
        assert_eq!(p.choice(&[video], &ctx), None);
        // The video stops: Sharp after 15 s, not a minute.
        assert_eq!(p.update(&[asus()], &ctx, at(0)), None);
        assert_eq!(p.update(&[asus()], &ctx, at(14)), None);
        assert_eq!(p.update(&[asus()], &ctx, at(15)), Some(Some(1)));
        // Video again: back to Fast after the usual minute.
        let video = [Candidate { motion: 30.0, recent_frames: 0, ..asus() }];
        assert_eq!(p.update(&video, &ctx, at(100)), None);
        assert_eq!(p.update(&video, &ctx, at(160)), None);
        // (and 3 minutes after the last switch, at 15 s)
        assert_eq!(p.update(&video, &ctx, at(195)), Some(None));
        // Still: Sharp again, but not within a minute of the last switch.
        assert_eq!(p.update(&[asus()], &ctx, at(196)), None);
        assert_eq!(p.update(&[asus()], &ctx, at(211)), None);
        assert_eq!(p.update(&[asus()], &ctx, at(255)), Some(Some(1)));
    }

    #[test]
    fn protects_the_mac_quickly() {
        let t0 = Instant::now();
        let ctx = Ctx::default();
        let mut p = SharpPicker::default();
        assert_eq!(p.choice(&[asus()], &ctx), Some(1));
        // Measured slower than estimated (the other display is busy too).
        let slow = [Candidate { sharp_ms: Some(15.0), recent_frames: 50, ..asus() }];
        assert_eq!(p.update(&slow, &ctx, t0), None);
        assert_eq!(p.update(&slow, &ctx, t0 + Duration::from_secs(10)), Some(None));
        assert!(p.why().unwrap().contains("No display is Sharp"));
    }
}
