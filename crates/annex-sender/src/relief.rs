//! Overload protection: what Annex lowers, in which order, when a stream
//! can't keep up or the Mac is overloaded, and how it comes back.
//!
//! Things Annex picked itself go first (an Auto mode's Sharp, an Auto frame
//! rate). Only real overload (heat, a saturated GPU, a stream that stays
//! behind) touches what the user picked, least disruptive first: frame rate
//! (changed live), then Sharp → Fast (encoder rebuilt), then native → 1080p
//! (the virtual display is rebuilt and windows move). Every step is reported.
//!
//! Steps come back one at a time, newest first, after a clean stretch that
//! doubles each time a step had to be taken again soon after coming back.
//! 1080p never comes back on its own: the user restores it with a click.

use std::time::{Duration, Instant};

use annex_core::modes::{MIN_FPS, lower_fps};

/// Seconds behind before an Auto choice is lowered.
pub const LAG_SECS: u32 = 3;
/// Seconds behind before a user's own choice is lowered.
pub const OVERLOAD_LAG_SECS: u32 = 10;
/// Time between two steps on one monitor, so the last one can take effect.
pub const STEP_GAP: Duration = Duration::from_secs(10);
/// First clean stretch before a step comes back.
pub const BASE_CLEAN_SECS: u32 = 60;
pub const MAX_CLEAN_SECS: u32 = 600;
/// Taking a step again within this time after it came back doubles the wait.
const RELAPSE: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Auto mode's Sharp runs as Fast.
    AutoFast,
    /// Auto frame rate lowered to this.
    AutoFps(u32),
    /// The picked frame rate lowered to this.
    Fps(u32),
    /// A Sharp pick runs as Fast.
    Fast,
    /// Native resolution lowered to 1080p.
    P1080,
}

impl Step {
    pub fn describe(self) -> String {
        match self {
            Step::AutoFast | Step::Fast => "Fast instead of Sharp".into(),
            Step::AutoFps(f) | Step::Fps(f) => format!("{f} fps"),
            Step::P1080 => "1080p".into(),
        }
    }

    /// Lowers something the user picked (not an Auto choice).
    pub fn overrides_user(self) -> bool {
        matches!(self, Step::Fps(_) | Step::Fast | Step::P1080)
    }
}

/// What a monitor runs now, as far as the next step is concerned.
#[derive(Debug, Clone, Copy)]
pub struct Ctx {
    /// Mode is Auto (not pinned).
    pub auto_mode: bool,
    pub sharp: bool,
    /// Frame rate is Auto.
    pub auto_fps: bool,
    /// Frame rate the stream runs at now (after earlier steps).
    pub fps: u32,
    /// Native resolution taller than 1080 on a display Annex can resize.
    pub can_1080: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Relief {
    steps: Vec<(Step, String)>,
    last_change: Option<Instant>,
    clean_secs: u32,
    undo_after: u32,
    last_undo: Option<(Step, Instant)>,
}

impl Relief {
    pub fn steps(&self) -> impl Iterator<Item = &(Step, String)> {
        self.steps.iter()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    /// Any step runs the monitor as Fast.
    pub fn fast(&self) -> bool {
        self.steps.iter().any(|(s, _)| matches!(s, Step::AutoFast | Step::Fast))
    }

    /// A user's Sharp pick is overridden.
    pub fn overrides_sharp(&self) -> bool {
        self.steps.iter().any(|(s, _)| *s == Step::Fast)
    }

    pub fn p1080(&self) -> bool {
        self.steps.iter().any(|(s, _)| *s == Step::P1080)
    }

    /// The frame rate cap from steps, if any.
    pub fn fps_cap(&self) -> Option<u32> {
        self.steps
            .iter()
            .filter_map(|(s, _)| match s {
                Step::AutoFps(f) | Step::Fps(f) => Some(*f),
                _ => None,
            })
            .min()
    }

    /// The last step was taken long enough ago for another one.
    pub fn may_step(&self, now: Instant) -> bool {
        self.last_change.is_none_or(|t| now.duration_since(t) >= STEP_GAP)
    }

    /// The next step to take, or `None` when nothing (more) may be lowered.
    /// `overload` allows touching the user's own picks.
    pub fn next_step(&self, c: Ctx, overload: bool) -> Option<Step> {
        if c.auto_mode && c.sharp {
            return Some(Step::AutoFast);
        }
        if c.auto_fps && c.fps > MIN_FPS {
            return Some(Step::AutoFps(lower_fps(c.fps)));
        }
        if !overload {
            return None;
        }
        if !c.auto_fps && c.fps > MIN_FPS {
            return Some(Step::Fps(lower_fps(c.fps)));
        }
        if c.sharp {
            return Some(Step::Fast);
        }
        if c.can_1080 && !self.p1080() {
            return Some(Step::P1080);
        }
        None
    }

    pub fn take(&mut self, step: Step, reason: impl Into<String>, now: Instant) {
        let relapse = self.last_undo.is_some_and(|(s, t)| same_kind(s, step) && now.duration_since(t) < RELAPSE);
        self.undo_after = if relapse {
            (self.undo_after.max(BASE_CLEAN_SECS) * 2).min(MAX_CLEAN_SECS)
        } else {
            self.undo_after.max(BASE_CLEAN_SECS)
        };
        self.steps.push((step, reason.into()));
        self.last_change = Some(now);
        self.clean_secs = 0;
    }

    /// One second of trouble (`false`) or of everything keeping up (`true`).
    /// Returns a step that comes back.
    pub fn tick(&mut self, clean: bool, now: Instant) -> Option<Step> {
        if !clean {
            self.clean_secs = 0;
            return None;
        }
        self.clean_secs += 1;
        if self.clean_secs < self.undo_after.max(BASE_CLEAN_SECS) {
            return None;
        }
        let i = self.steps.iter().rposition(|(s, _)| *s != Step::P1080)?;
        let (step, _) = self.steps.remove(i);
        self.clean_secs = 0;
        self.last_change = Some(now);
        self.last_undo = Some((step, now));
        Some(step)
    }

    /// The user asked for native back (or changed the resolution).
    pub fn clear_p1080(&mut self) -> bool {
        let before = self.steps.len();
        self.steps.retain(|(s, _)| *s != Step::P1080);
        before != self.steps.len()
    }

    /// The user changed the mode or frame rate: their new pick starts clean.
    pub fn clear_user_steps(&mut self) {
        self.steps.retain(|(s, _)| *s == Step::P1080);
    }
}

fn same_kind(a: Step, b: Step) -> bool {
    std::mem::discriminant(&a) == std::mem::discriminant(&b)
        || matches!((a, b), (Step::AutoFps(_) | Step::Fps(_), Step::AutoFps(_) | Step::Fps(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> Ctx {
        Ctx { auto_mode: true, sharp: true, auto_fps: true, fps: 60, can_1080: true }
    }

    #[test]
    fn auto_choices_go_first_user_picks_only_on_overload() {
        let r = Relief::default();
        assert_eq!(r.next_step(ctx(), false), Some(Step::AutoFast));
        let c = Ctx { sharp: false, ..ctx() };
        assert_eq!(r.next_step(c, false), Some(Step::AutoFps(30)));
        let c = Ctx { fps: 30, ..c };
        assert_eq!(r.next_step(c, false), None);
        assert_eq!(r.next_step(c, true), Some(Step::P1080));
        // A user's Sharp at 90: frame rate first, then Fast, then 1080p.
        let c = Ctx { auto_mode: false, sharp: true, auto_fps: false, fps: 90, can_1080: true };
        assert_eq!(r.next_step(c, false), None, "a pick is only lowered on overload");
        assert_eq!(r.next_step(c, true), Some(Step::Fps(60)));
        assert_eq!(r.next_step(Ctx { fps: 30, ..c }, true), Some(Step::Fast));
        assert_eq!(r.next_step(Ctx { fps: 30, sharp: false, ..c }, true), Some(Step::P1080));
        assert_eq!(r.next_step(Ctx { fps: 30, sharp: false, can_1080: false, ..c }, true), None);
    }

    #[test]
    fn steps_come_back_newest_first_but_not_1080p() {
        let t0 = Instant::now();
        let mut r = Relief::default();
        r.take(Step::AutoFast, "busy", t0);
        r.take(Step::P1080, "hot", t0);
        r.take(Step::AutoFps(30), "busy", t0);
        assert!(r.fast() && r.p1080() && !r.overrides_sharp());
        assert_eq!(r.fps_cap(), Some(30));
        assert!(!r.may_step(t0 + Duration::from_secs(5)));
        for _ in 0..BASE_CLEAN_SECS - 1 {
            assert_eq!(r.tick(true, t0), None);
        }
        assert_eq!(r.tick(true, t0), Some(Step::AutoFps(30)));
        r.tick(false, t0);
        for _ in 0..BASE_CLEAN_SECS - 1 {
            r.tick(true, t0);
        }
        assert_eq!(r.tick(true, t0), Some(Step::AutoFast));
        for _ in 0..1000 {
            assert_eq!(r.tick(true, t0), None);
        }
        assert!(r.p1080());
        assert!(r.clear_p1080());
        assert!(r.is_empty());
    }

    #[test]
    fn relapse_doubles_the_wait() {
        let t0 = Instant::now();
        let mut r = Relief::default();
        r.take(Step::AutoFps(30), "busy", t0);
        for _ in 0..BASE_CLEAN_SECS {
            r.tick(true, t0);
        }
        assert!(r.is_empty());
        r.take(Step::AutoFps(30), "busy", t0 + Duration::from_secs(5));
        for _ in 0..BASE_CLEAN_SECS {
            assert_eq!(r.tick(true, t0), None);
        }
        for _ in 0..BASE_CLEAN_SECS - 1 {
            r.tick(true, t0);
        }
        assert_eq!(r.tick(true, t0), Some(Step::AutoFps(30)));
    }
}
