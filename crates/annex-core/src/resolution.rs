//! Resolution rule (spec 3.1).

use serde::{Deserialize, Serialize};

/// Stream height cap when the user hasn't picked one.
pub const DEFAULT_STREAM_H: u32 = 1080;
/// Sharp packs a W×H picture into W×2H (2560×2880 at most, within HEVC Level 5.1).
pub const SHARP_MAX_W: u32 = 2560;
/// HEVC Level 5.1 picture size limit (luma samples). Every encoded frame,
/// Sharp's doubled one included, stays within it, so any D3D11VA HEVC
/// decoder that handles 4K handles it.
pub const MAX_LUMA_PS: u64 = 8_912_896;
/// Longest side of an encoded frame.
pub const MAX_DIM: u32 = 8192;

/// Stream resolution picked per monitor. The stream is never larger than
/// the panel.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ResolutionPref {
    /// At most 1080 lines.
    #[default]
    #[serde(rename = "1080p")]
    P1080,
    /// At most 1440 lines.
    #[serde(rename = "1440p")]
    P1440,
    /// The panel's own size, within the encoder limit.
    #[serde(rename = "native")]
    Native,
}

impl ResolutionPref {
    pub fn as_str(self) -> &'static str {
        match self {
            ResolutionPref::P1080 => "1080p",
            ResolutionPref::P1440 => "1440p",
            ResolutionPref::Native => "native",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "1080p" => Some(ResolutionPref::P1080),
            "1440p" => Some(ResolutionPref::P1440),
            "native" => Some(ResolutionPref::Native),
            _ => None,
        }
    }

    fn max_h(self, native_h: u32) -> u32 {
        match self {
            ResolutionPref::P1080 => 1080,
            ResolutionPref::P1440 => 1440,
            ResolutionPref::Native => native_h,
        }
    }
}

pub fn round_to_even(v: f64) -> u32 {
    let r = (v / 2.0).round() * 2.0;
    r.max(2.0) as u32
}

fn floor_to_even(v: f64) -> u32 {
    let r = (v / 2.0).floor() * 2.0;
    r.max(2.0) as u32
}

/// Stream size for a panel running at `native_w × native_h` at the default
/// resolution (1080 lines at most).
///
/// ```
/// use annex_core::stream_size;
/// assert_eq!(stream_size(3440, 1440), (2580, 1080));
/// ```
pub fn stream_size(native_w: u32, native_h: u32) -> (u32, u32) {
    stream_size_for(native_w, native_h, ResolutionPref::default())
}

/// Stream size for a panel at the picked resolution: the panel's aspect,
/// never taller than the panel or the pick, and within the HEVC limits.
pub fn stream_size_for(native_w: u32, native_h: u32, pref: ResolutionPref) -> (u32, u32) {
    let native_w = native_w.max(2);
    let native_h = native_h.max(2);
    let h = native_h.min(pref.max_h(native_h)) as f64;
    let w = native_w as f64 * h / native_h as f64;
    let scale = (MAX_LUMA_PS as f64 / (w * h)).sqrt().min(MAX_DIM as f64 / w).min(MAX_DIM as f64 / h);
    if scale < 1.0 {
        return (floor_to_even(w * scale), floor_to_even(h * scale));
    }
    (round_to_even(w), round_to_even(h))
}

/// Sharp encodes `stream_w × 2·stream_h`; it must fit the width cap and the
/// HEVC limits.
pub fn sharp_eligible(stream_w: u32, stream_h: u32) -> bool {
    stream_w <= SHARP_MAX_W
        && stream_w as u64 * 2 * stream_h as u64 <= MAX_LUMA_PS
        && stream_h.saturating_mul(2) <= MAX_DIM
}

/// Mirror mode: the largest even size with the source's aspect that fits in
/// the stream box of the target panel.
pub fn fit_within(src_w: u32, src_h: u32, box_w: u32, box_h: u32) -> (u32, u32) {
    let (sw, sh) = (src_w.max(1) as f64, src_h.max(1) as f64);
    let scale = (box_w as f64 / sw).min(box_h as f64 / sh);
    let w = round_to_even(sw * scale).min(box_w - box_w % 2);
    let h = round_to_even(sh * scale).min(box_h - box_h % 2);
    (w.max(2), h.max(2))
}

/// Destination rectangle `(x, y, w, h)` that shows a `src` picture on a `dst`
/// panel with aspect preserved and black bars. Aspect differences under 1 %
/// (rounding to even sizes) fill the panel.
pub fn letterbox(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> (u32, u32, u32, u32) {
    let sa = src_w as f64 / src_h.max(1) as f64;
    let da = dst_w as f64 / dst_h.max(1) as f64;
    if (sa / da - 1.0).abs() < 0.01 {
        return (0, 0, dst_w, dst_h);
    }
    if sa > da {
        let h = (dst_w as f64 / sa).round() as u32;
        (0, (dst_h - h) / 2, dst_w, h)
    } else {
        let w = (dst_h as f64 * sa).round() as u32;
        ((dst_w - w) / 2, 0, w, dst_h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_examples() {
        assert_eq!(stream_size(1920, 1080), (1920, 1080));
        assert_eq!(stream_size(1366, 768), (1366, 768));
        assert_eq!(stream_size(2560, 1440), (1920, 1080));
        assert_eq!(stream_size(3440, 1440), (2580, 1080));
        assert_eq!(stream_size(5120, 1440), (3840, 1080));
        assert_eq!(stream_size(1920, 1200), (1728, 1080));
        assert!(sharp_eligible(2560, 1440));
        assert!(!sharp_eligible(3440, 1440));
    }

    #[test]
    fn picked_resolutions() {
        use ResolutionPref::*;
        // Never above the panel.
        assert_eq!(stream_size_for(1920, 1080, P1440), (1920, 1080));
        assert_eq!(stream_size_for(1920, 1080, Native), (1920, 1080));
        assert_eq!(stream_size_for(2560, 1440, P1440), (2560, 1440));
        assert_eq!(stream_size_for(2560, 1440, Native), (2560, 1440));
        assert_eq!(stream_size_for(3840, 2160, P1440), (2560, 1440));
        assert_eq!(stream_size_for(3840, 2160, Native), (3840, 2160));
        // Too big for HEVC Level 5.1: scaled down, aspect kept.
        let (w, h) = stream_size_for(5120, 2880, Native);
        assert!(w as u64 * h as u64 <= MAX_LUMA_PS, "{w}x{h}");
        assert_eq!((w, h), (3980, 2238));
        let (w, h) = stream_size_for(7680, 2160, Native);
        assert!(w <= MAX_DIM && w as u64 * h as u64 <= MAX_LUMA_PS, "{w}x{h}");
        // Sharp limits.
        assert!(sharp_eligible(2560, 1440));
        assert!(sharp_eligible(1440, 2560));
        assert!(!sharp_eligible(2560, 2160));
        assert!(!sharp_eligible(3840, 2160));
        for p in [P1080, P1440, Native] {
            assert_eq!(ResolutionPref::parse(p.as_str()), Some(p));
        }
    }

    #[test]
    fn mirror_fit_and_letterbox() {
        // 16:10 MacBook onto a 16:9 panel → pillarboxed.
        assert_eq!(fit_within(3024, 1890, 1920, 1080), (1728, 1080));
        assert_eq!(letterbox(1728, 1080, 2560, 1440), (128, 0, 2304, 1440));
        assert_eq!(letterbox(1920, 1080, 3840, 2160), (0, 0, 3840, 2160));
        assert_eq!(letterbox(2580, 1080, 3440, 1440), (0, 0, 3440, 1440));
    }
}
