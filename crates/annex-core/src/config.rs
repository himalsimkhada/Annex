//! Config files (TOML). Written atomically; on Unix with mode 0600 because
//! they hold the private key.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

use annex_proto::control::{ModePref, SourcePref};

use crate::resolution::ResolutionPref;
use annex_proto::keys::{StaticKeypair, hex32};
use annex_proto::pairing::PeerIdentity;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("config I/O: {0}")]
    Io(#[from] io::Error),
    #[error("config parse: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("config write: {0}")]
    Write(#[from] toml::ser::Error),
}

/// The paired peer, as stored.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PairedPeer {
    pub id: String,
    pub name: String,
    #[serde(with = "hex32")]
    pub public_key: [u8; 32],
}

impl From<PeerIdentity> for PairedPeer {
    fn from(p: PeerIdentity) -> Self {
        PairedPeer { id: p.id, name: p.name, public_key: p.public_key }
    }
}

/// u64 as a decimal string: TOML integers are signed 64-bit.
pub mod u64_str {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &u64, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&v.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
        String::deserialize(d)?.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct MonitorPrefs {
    #[serde(with = "u64_str")]
    pub id: u64,
    pub name: String,
    pub enabled: bool,
    pub priority: u8,
    #[serde(default)]
    pub pinned_mode: ModePref,
    #[serde(default)]
    pub source: SourcePref,
}

/// Windows receiver config: `%APPDATA%\Annex\config.toml`.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ReceiverConfig {
    pub receiver_id: String,
    pub keys: StaticKeypair,
    #[serde(default)]
    pub paired: Option<PairedPeer>,
    #[serde(default)]
    pub show_stats: bool,
    #[serde(default = "default_control_port")]
    pub control_port: u16,
    #[serde(default = "default_video_port")]
    pub video_port: u16,
    #[serde(default)]
    pub monitors: Vec<MonitorPrefs>,
}

fn default_control_port() -> u16 {
    annex_proto::DEFAULT_CONTROL_PORT
}

fn default_video_port() -> u16 {
    annex_proto::DEFAULT_VIDEO_PORT
}

fn default_true() -> bool {
    true
}

impl ReceiverConfig {
    pub fn fresh() -> Self {
        ReceiverConfig {
            receiver_id: uuid::Uuid::new_v4().to_string(),
            keys: StaticKeypair::generate(),
            paired: None,
            show_stats: false,
            control_port: default_control_port(),
            video_port: default_video_port(),
            monitors: Vec::new(),
        }
    }
}

/// Mac sender config: `~/Library/Application Support/Annex/config.toml`.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SenderConfig {
    pub sender_id: String,
    pub keys: StaticKeypair,
    #[serde(default)]
    pub paired: Option<PairedPeer>,
    /// Receiver monitor id → virtual display slot. Slots fix the display
    /// identity, so macOS remembers each monitor's arrangement.
    #[serde(default)]
    pub slots: BTreeMap<String, u32>,
    /// Draw the cursor on the receiver from position updates instead of
    /// baking it into the video.
    #[serde(default = "default_true")]
    pub client_cursor: bool,
    /// Override of the encoder budget (encoded megapixels per second).
    #[serde(default)]
    pub encoder_budget_mpx: Option<f64>,
    /// Receiver monitors whose mirror switches the Mac display to the
    /// monitor's shape instead of fitting it with black bars.
    #[serde(default)]
    pub mirror_match: BTreeSet<String>,
    /// Receiver monitor id → bitrate picked by the user, in kbit/s. A monitor
    /// that isn't listed uses the automatic bitrate for its size and mode.
    #[serde(default)]
    pub bitrate_kbps: BTreeMap<String, u32>,
    /// Receiver monitor id → stream resolution. Missing is native.
    #[serde(default)]
    pub resolution: BTreeMap<String, ResolutionPref>,
    /// Receiver monitor id → HiDPI virtual display. Missing is off.
    #[serde(default)]
    pub hidpi: BTreeMap<String, bool>,
    /// Receiver monitor id → frames per second, 0 for Auto. Missing is Auto.
    #[serde(default)]
    pub fps: BTreeMap<String, u32>,
    /// Receiver monitor id → the last picture setting that showed on the PC
    /// for a while. Missing is the default setting.
    #[serde(default)]
    pub confirmed: BTreeMap<String, PictureSetting>,
    /// Monitors running a picture setting that hasn't been confirmed yet.
    /// Written before the setting is applied, so if Annex dies while trying
    /// it, the next start goes back to the confirmed one.
    #[serde(default)]
    pub trying: BTreeSet<String>,
    /// Fast captures NV12 straight for the encoder, skipping the GPU
    /// conversion. Off brings back the old path (for comparing; needs a
    /// restart of Annex).
    #[serde(default = "default_true")]
    pub fast_direct_capture: bool,
    /// What the link to the PC carried before it lost packets, last time,
    /// so a restart starts below it instead of finding it the hard way.
    #[serde(default)]
    pub link_memory: Option<LinkMemory>,
}

/// A link limit learned earlier.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct LinkMemory {
    pub kbps: u32,
    /// "Wi-Fi (en0)", "Ethernet (en7)"…; a different link forgets it.
    pub link: Option<String>,
    /// When it was learned, seconds since the Unix epoch.
    pub at: u64,
}

/// The per-monitor settings that change the virtual display or the encoded
/// size: the ones a bad pick could make fail.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureSetting {
    pub resolution: ResolutionPref,
    pub hidpi: bool,
    /// Frames per second picked, 0 for Auto (the PC monitor's refresh may
    /// lower it).
    #[serde(default = "default_fps")]
    pub fps: u32,
}

fn default_fps() -> u32 {
    crate::modes::DEFAULT_FPS_PREF
}

impl Default for PictureSetting {
    fn default() -> Self {
        PictureSetting { resolution: ResolutionPref::default(), hidpi: false, fps: default_fps() }
    }
}

impl SenderConfig {
    pub fn fresh() -> Self {
        SenderConfig {
            sender_id: uuid::Uuid::new_v4().to_string(),
            keys: StaticKeypair::generate(),
            paired: None,
            slots: BTreeMap::new(),
            client_cursor: true,
            encoder_budget_mpx: None,
            mirror_match: BTreeSet::new(),
            bitrate_kbps: BTreeMap::new(),
            resolution: BTreeMap::new(),
            hidpi: BTreeMap::new(),
            fps: BTreeMap::new(),
            confirmed: BTreeMap::new(),
            trying: BTreeSet::new(),
            fast_direct_capture: true,
            link_memory: None,
        }
    }

    /// The picture setting picked for a monitor.
    pub fn picture(&self, monitor_id: u64) -> PictureSetting {
        let key = monitor_id.to_string();
        let d = PictureSetting::default();
        PictureSetting {
            resolution: self.resolution.get(&key).copied().unwrap_or(d.resolution),
            hidpi: self.hidpi.get(&key).copied().unwrap_or(d.hidpi),
            fps: self.fps.get(&key).copied().filter(|f| crate::modes::valid_fps_pref(*f)).unwrap_or(d.fps),
        }
    }

    /// Stores a monitor's picture setting, leaving defaults out of the file.
    pub fn set_picture(&mut self, monitor_id: u64, p: PictureSetting) {
        let key = monitor_id.to_string();
        let d = PictureSetting::default();
        if p.resolution == d.resolution {
            self.resolution.remove(&key);
        } else {
            self.resolution.insert(key.clone(), p.resolution);
        }
        if p.hidpi == d.hidpi {
            self.hidpi.remove(&key);
        } else {
            self.hidpi.insert(key.clone(), p.hidpi);
        }
        if p.fps == d.fps {
            self.fps.remove(&key);
        } else {
            self.fps.insert(key, p.fps);
        }
    }

    /// The last picture setting known to work on a monitor.
    pub fn confirmed_picture(&self, monitor_id: u64) -> PictureSetting {
        let mut p = self.confirmed.get(&monitor_id.to_string()).copied().unwrap_or_default();
        if !crate::modes::valid_fps_pref(p.fps) {
            p.fps = default_fps();
        }
        p
    }

    /// Slot for a receiver monitor, assigning the lowest free one on first sight.
    pub fn slot_for(&mut self, monitor_id: u64) -> u32 {
        let key = monitor_id.to_string();
        if let Some(s) = self.slots.get(&key) {
            return *s;
        }
        let mut s = 0;
        while self.slots.values().any(|v| *v == s) {
            s += 1;
        }
        self.slots.insert(key, s);
        s
    }
}

pub fn load<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, ConfigError> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(toml::from_str(&s)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Loads `path`, or creates it from `fresh()` if missing.
pub fn load_or_create<T: Serialize + DeserializeOwned>(
    path: &Path,
    fresh: impl FnOnce() -> T,
) -> Result<T, ConfigError> {
    if let Some(c) = load(path)? {
        return Ok(c);
    }
    let c = fresh();
    save(path, &c)?;
    Ok(c)
}

pub fn save<T: Serialize>(path: &Path, value: &T) -> Result<(), ConfigError> {
    let text = toml::to_string_pretty(value)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
    }
    let tmp: PathBuf = path.with_extension("toml.tmp");
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receiver_config_roundtrip() {
        let dir = std::env::temp_dir().join(format!("annex-cfg-{}", uuid::Uuid::new_v4()));
        let path = dir.join("config.toml");
        let mut c = ReceiverConfig::fresh();
        c.monitors.push(MonitorPrefs {
            id: u64::MAX - 3,
            name: "DELL".into(),
            enabled: true,
            priority: 0,
            pinned_mode: ModePref::Sharp,
            source: SourcePref::Mirror { display_uuid: "X".into() },
        });
        c.paired = Some(PairedPeer { id: "m".into(), name: "Mac".into(), public_key: [1; 32] });
        save(&path, &c).unwrap();
        let back: ReceiverConfig = load(&path).unwrap().unwrap();
        assert_eq!(back.monitors, c.monitors);
        assert_eq!(back.keys, c.keys);
        assert_eq!(back.paired, c.paired);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn slots_are_stable() {
        let mut c = SenderConfig::fresh();
        assert_eq!(c.slot_for(10), 0);
        assert_eq!(c.slot_for(20), 1);
        assert_eq!(c.slot_for(10), 0);
    }

    #[test]
    fn sender_config_without_bitrates_loads() {
        let mut c = SenderConfig::fresh();
        c.bitrate_kbps.insert("42".into(), 60_000);
        let text = toml::to_string_pretty(&c).unwrap();
        let back: SenderConfig = toml::from_str(&text).unwrap();
        assert_eq!(back.bitrate_kbps.get("42"), Some(&60_000));
        // Configs written before the setting existed still load.
        let old: String = text.lines().take_while(|l| !l.starts_with("[bitrate_kbps]")).collect::<Vec<_>>().join("\n");
        let back: SenderConfig = toml::from_str(&old).unwrap();
        assert!(back.bitrate_kbps.is_empty());
        // ... and keep direct capture on.
        assert!(back.fast_direct_capture);
    }

    #[test]
    fn picture_settings_roundtrip() {
        let mut c = SenderConfig::fresh();
        assert_eq!(c.picture(7), PictureSetting::default());
        let p = PictureSetting { resolution: ResolutionPref::P1080, hidpi: true, fps: 30 };
        c.set_picture(7, p);
        c.confirmed.insert("7".into(), p);
        c.trying.insert("8".into());
        let back: SenderConfig = toml::from_str(&toml::to_string_pretty(&c).unwrap()).unwrap();
        assert_eq!(back.picture(7), p);
        assert_eq!(back.confirmed_picture(7), p);
        assert!(back.trying.contains("8"));
        c.set_picture(7, PictureSetting::default());
        assert!(c.resolution.is_empty() && c.hidpi.is_empty() && c.fps.is_empty());
        // Defaults: native, HiDPI off, Auto frame rate.
        assert_eq!(PictureSetting::default(), PictureSetting { resolution: ResolutionPref::Native, hidpi: false, fps: 0 });
        // Older settings: "1440p" reads as native, 120 fps as Auto, and a
        // setting saved before frame rates existed is Auto.
        let old: PictureSetting = toml::from_str("resolution = \"1440p\"\nhidpi = true").unwrap();
        assert_eq!((old.resolution, old.fps), (ResolutionPref::Native, 0));
        c.fps.insert("9".into(), 120);
        c.confirmed.insert("9".into(), PictureSetting { fps: 120, ..p });
        assert_eq!(c.picture(9).fps, 0);
        assert_eq!(c.confirmed_picture(9).fps, 0);
    }
}
