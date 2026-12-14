//! Recommendations: Annex reads what it measured and suggests settings that
//! should hold up, each with a one-click fix. It never applies them itself.
//!
//! Pure: the engine gathers [`Facts`] every few seconds and shows whatever
//! [`advise`] returns that the user hasn't dismissed.

use annex_core::modes::{AUTO_FPS, MIN_FPS};
use annex_core::resolution::ResolutionPref;
use annex_proto::control::{ModePref, VideoMode};
use serde::Serialize;

use crate::relief::Step;

/// A one-click change, applied by the UI through the usual setting calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Action {
    /// Mbit/s; `None` is Automatic.
    Bitrate(Option<u32>),
    Mode(&'static str),
    /// 0 is Automatic.
    Fps(u32),
    Resolution(&'static str),
    Hidpi(bool),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Advice {
    /// Stable for the same suggestion, so a dismissal sticks.
    pub key: String,
    pub monitor_id: Option<u64>,
    pub title: String,
    pub detail: String,
    pub action: Option<Action>,
    /// Button text for `action`.
    pub action_label: Option<String>,
}

/// What the advisor knows about one monitor that's on.
#[derive(Debug, Clone, Default)]
pub struct MonitorFacts {
    pub id: u64,
    pub name: String,
    pub mode_pref: ModePref,
    pub running: Option<VideoMode>,
    /// 0 is Automatic.
    pub fps_pref: u32,
    pub resolution: ResolutionPref,
    pub native_h: u32,
    pub hidpi: bool,
    /// Picked by the user, kbit/s; `None` is Automatic.
    pub bitrate_pref_kbps: Option<u32>,
    /// Steps overload protection took here in the last 10 minutes.
    pub recent_steps: Vec<Step>,
}

#[derive(Debug, Clone, Default)]
pub struct Facts {
    pub monitors: Vec<MonitorFacts>,
    /// "Wi-Fi (en0)", "Ethernet (en7)"…
    pub link: Option<String>,
    /// What all streams carried when the link started losing packets.
    pub link_limit_kbps: Option<u32>,
    /// Mean GPU busy over the last minute, percent.
    pub gpu_avg: Option<u8>,
    pub power_saving: bool,
}

/// Steps in 10 minutes that make a setting look unsustainable.
const REPEATED: usize = 2;
/// Auto lowering this often means the monitor's picture is too heavy.
const AUTO_REPEATED: usize = 3;
const GPU_HIGH: u8 = 80;
/// Wi-Fi links below this would gain from a cable.
const ETHERNET_HINT_KBPS: u32 = 120_000;

pub fn advise(f: &Facts) -> Vec<Advice> {
    let mut out = Vec::new();
    let live = f.monitors.len().max(1);
    let wifi = f.link.as_deref().is_some_and(|l| l.starts_with("Wi-Fi"));
    let link_name = if wifi { "Wi-Fi" } else { "network" };

    for m in &f.monitors {
        let mut add = |rule: &str, title: String, detail: String, action: Option<(Action, &str)>| {
            out.push(Advice {
                key: format!("{rule}:{}", m.id),
                monitor_id: Some(m.id),
                title,
                detail,
                action: action.map(|a| a.0),
                action_label: action.map(|a| a.1.to_string()),
            });
        };
        let count = |pred: fn(&Step) -> bool| m.recent_steps.iter().filter(|s| pred(s)).count();

        // A picked bitrate above what the link carries.
        if let (Some(pick), Some(limit)) = (m.bitrate_pref_kbps, f.link_limit_kbps) {
            let share = (limit as f64 * annex_core::abr::CEILING_MARGIN / live as f64) as u32;
            if pick > share {
                add(
                    "bitrate",
                    format!("{}: {} Mbps is more than your {link_name} carries", m.name, pick / 1000),
                    format!(
                        "The link started losing packets at about {} Mbps for all displays. Automatic learns that and stays below it, so the picture doesn't stutter.",
                        limit / 1000
                    ),
                    Some((Action::Bitrate(None), "Use Automatic bitrate")),
                );
            }
        }

        // The user's own picks that overload protection keeps lowering.
        let fps_cuts = count(|s| matches!(s, Step::Fps(_)));
        if fps_cuts >= REPEATED && m.fps_pref != AUTO_FPS {
            add(
                "fps",
                format!("{}: {} fps doesn't hold", m.name, m.fps_pref),
                format!("Annex had to lower it {fps_cuts} times in the last 10 minutes. Automatic runs at 60 and steps down only when needed."),
                Some((Action::Fps(AUTO_FPS), "Use Automatic frame rate")),
            );
        }
        let sharp_cuts = count(|s| *s == Step::Fast);
        if sharp_cuts >= REPEATED && m.mode_pref == ModePref::Sharp {
            add(
                "sharp",
                format!("{}: Sharp doesn't hold", m.name),
                format!("Annex had to switch it to Fast {sharp_cuts} times in the last 10 minutes. Automatic uses Sharp when it fits and Fast when it doesn't."),
                Some((Action::Mode("auto"), "Use Automatic mode")),
            );
        }
        if count(|s| *s == Step::P1080) >= 1 && m.resolution == ResolutionPref::Native {
            add(
                "native",
                format!("{}: native resolution was too much", m.name),
                "Annex lowered it to 1080p. Picking 1080p keeps it there, so your windows don't move again when it gets busy.".into(),
                Some((Action::Resolution("1080p"), "Use 1080p")),
            );
        }

        // Automatic choices dropping often: the picture is too heavy.
        let auto_cuts = count(|s| matches!(s, Step::AutoFast | Step::AutoFps(_)));
        if auto_cuts >= AUTO_REPEATED {
            let fix = if m.hidpi {
                Some((Action::Hidpi(false), "Turn HiDPI off", "HiDPI makes the Mac draw twice the pixels."))
            } else if m.resolution == ResolutionPref::Native && m.native_h > 1080 {
                Some((Action::Resolution("1080p"), "Use 1080p", "1080p is about half the work of this monitor's native size."))
            } else if m.mode_pref != ModePref::Fast && m.running == Some(VideoMode::Sharp) {
                Some((Action::Mode("fast"), "Use Fast", "Fast is about half the encoder work of Sharp."))
            } else {
                None
            };
            if let Some((action, label, why)) = fix {
                add(
                    "heavy",
                    format!("{}: often lowered to {} fps or Fast", m.name, MIN_FPS),
                    format!("It happened {auto_cuts} times in the last 10 minutes. {why}"),
                    Some((action, label)),
                );
            }
        }

        // The GPU is busy and this display is drawn at twice the pixels.
        if m.hidpi && f.gpu_avg.is_some_and(|g| g >= GPU_HIGH) {
            add(
                "hidpi",
                format!("{}: HiDPI keeps the Mac's GPU busy", m.name),
                format!(
                    "The GPU averaged {} % over the last minute. With HiDPI off the Mac draws half the pixels for this display.",
                    f.gpu_avg.unwrap_or(0)
                ),
                Some((Action::Hidpi(false), "Turn HiDPI off")),
            );
        }

        // On battery: picks that cost the most power.
        if f.power_saving && m.fps_pref == 90 {
            add(
                "battery-fps",
                format!("{}: 90 fps on battery", m.name),
                "It costs noticeably more battery than 60. Automatic runs at 60.".into(),
                Some((Action::Fps(AUTO_FPS), "Use Automatic frame rate")),
            );
        }
        if f.power_saving && m.mode_pref == ModePref::Sharp {
            add(
                "battery-sharp",
                format!("{}: Sharp on battery", m.name),
                "Sharp is about twice the encoder work of Fast. Automatic uses Fast while the Mac is on battery.".into(),
                Some((Action::Mode("auto"), "Use Automatic mode")),
            );
        }
    }

    // Two displays picked as Sharp share the Mac's one video encoder.
    let sharp: Vec<&MonitorFacts> = f.monitors.iter().filter(|m| m.mode_pref == ModePref::Sharp).collect();
    if sharp.len() >= 2 && sharp.iter().any(|m| !m.recent_steps.is_empty()) {
        let m = sharp[sharp.len() - 1];
        out.push(Advice {
            key: format!("two-sharp:{}", m.id),
            monitor_id: Some(m.id),
            title: "Two Sharp displays share one encoder".into(),
            detail: format!(
                "They slow each other down. Keeping one Sharp and letting Annex pick for {} leaves the encoder room.",
                m.name
            ),
            action: Some(Action::Mode("auto")),
            action_label: Some(format!("Use Automatic for {}", m.name)),
        });
    }

    // The link is the limit: no setting fixes that.
    if wifi && f.link_limit_kbps.is_some_and(|k| k < ETHERNET_HINT_KBPS) {
        out.push(Advice {
            key: "ethernet".into(),
            monitor_id: None,
            title: format!("Your Wi-Fi tops out around {} Mbps", f.link_limit_kbps.unwrap_or(0) / 1000),
            detail: "That's the limit for all displays together. An Ethernet cable on the Mac (a USB-C adapter works) removes it; Annex then shows the link as Ethernet.".into(),
            action: None,
            action_label: None,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(id: u64) -> MonitorFacts {
        MonitorFacts { id, name: format!("M{id}"), native_h: 1440, fps_pref: AUTO_FPS, ..Default::default() }
    }

    fn keys(a: &[Advice]) -> Vec<&str> {
        a.iter().map(|x| x.key.as_str()).collect()
    }

    #[test]
    fn quiet_when_all_is_well() {
        let f = Facts { monitors: vec![mon(1), mon(2)], link: Some("Ethernet (en7)".into()), ..Default::default() };
        assert!(advise(&f).is_empty());
    }

    #[test]
    fn bitrate_above_the_link() {
        let mut m = mon(1);
        m.bitrate_pref_kbps = Some(80_000);
        let f = Facts { monitors: vec![m.clone(), mon(2)], link: Some("Wi-Fi (en0)".into()), link_limit_kbps: Some(90_000), ..Default::default() };
        let a = advise(&f);
        assert_eq!(keys(&a), ["bitrate:1", "ethernet"]);
        assert_eq!(a[0].action, Some(Action::Bitrate(None)));
        // Within its share: nothing to say about the bitrate.
        m.bitrate_pref_kbps = Some(30_000);
        let f = Facts { monitors: vec![m, mon(2)], link_limit_kbps: Some(90_000), ..Default::default() };
        assert!(advise(&f).is_empty());
    }

    #[test]
    fn picks_that_keep_getting_lowered() {
        let mut m = mon(1);
        m.mode_pref = ModePref::Sharp;
        m.fps_pref = 90;
        m.recent_steps = vec![Step::Fps(60), Step::Fast, Step::Fps(60), Step::Fast, Step::P1080];
        m.resolution = ResolutionPref::Native;
        let a = advise(&Facts { monitors: vec![m], ..Default::default() });
        assert_eq!(keys(&a), ["fps:1", "sharp:1", "native:1"]);
        assert_eq!(a[0].action, Some(Action::Fps(AUTO_FPS)));
        assert_eq!(a[1].action, Some(Action::Mode("auto")));
        assert_eq!(a[2].action, Some(Action::Resolution("1080p")));
    }

    #[test]
    fn heavy_auto_display_gets_the_lightest_fix() {
        let mut m = mon(1);
        m.hidpi = true;
        m.recent_steps = vec![Step::AutoFps(30); 3];
        let a = advise(&Facts { monitors: vec![m.clone()], ..Default::default() });
        assert_eq!(a[0].action, Some(Action::Hidpi(false)));
        m.hidpi = false;
        let a = advise(&Facts { monitors: vec![m.clone()], ..Default::default() });
        assert_eq!(a[0].action, Some(Action::Resolution("1080p")));
        m.resolution = ResolutionPref::P1080;
        m.running = Some(VideoMode::Sharp);
        let a = advise(&Facts { monitors: vec![m], ..Default::default() });
        assert_eq!(a[0].action, Some(Action::Mode("fast")));
    }

    #[test]
    fn battery_gpu_and_two_sharp() {
        let mut a1 = mon(1);
        a1.mode_pref = ModePref::Sharp;
        a1.fps_pref = 90;
        a1.hidpi = true;
        let mut a2 = mon(2);
        a2.mode_pref = ModePref::Sharp;
        a2.recent_steps = vec![Step::Fps(60)];
        let f = Facts { monitors: vec![a1, a2], gpu_avg: Some(90), power_saving: true, ..Default::default() };
        let a = advise(&f);
        assert_eq!(keys(&a), ["hidpi:1", "battery-fps:1", "battery-sharp:1", "battery-sharp:2", "two-sharp:2"]);
    }
}
