//! Session state machine and stream management (spec 5 and 8).
//!
//! One engine thread owns all state and the backend. Network reads, connects
//! and pairing run on helper threads and report back as events.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use annex_core::abr::{AbrController, LinkLimit};
use annex_core::config::{self, PictureSetting, SenderConfig};
use annex_core::modes::{AUTO_FPS, EncoderBudget, MAX_KBPS, MIN_KBPS, MonitorDemand, assign_modes, effective_fps, valid_fps_pref};
use annex_core::resolution::{ResolutionPref, fit_within, stream_size_for};
use annex_core::stats::us_since;
use annex_proto::control::{
    ControlMsg, CursorShape, Hello, MacDisplay, ModePref, MonitorInfo, ReceiverStreamStats, SenderStreamStats,
    SourcePref, StreamConfig, StreamSource, VideoMode,
};
use annex_proto::crypto::PacketCipher;
use annex_proto::cursor::{self, CursorPos};
use annex_proto::addr::is_lan_addr;
use annex_proto::discovery::{Browser, DiscoveredReceiver};
use annex_proto::framing::secure_pair;
use annex_proto::pairing::{self, PairError, PeerIdentity};
use annex_proto::{APP_VERSION, DEFAULT_VIDEO_PORT, MAX_STREAMS, PROTO_VERSION, noise};
use crossbeam_channel::{Receiver, Sender, bounded, select, tick, unbounded};
use serde::Serialize;

use crate::advisor::{Advice, Facts, MonitorFacts, advise};
use crate::relief::{Ctx as ReliefCtx, LAG_SECS, OVERLOAD_LAG_SECS, Relief, Step};
use crate::sharp_pick::{Candidate as SharpCandidate, Ctx as SharpCtx, SharpPicker};
use crate::sink::{CursorEvent, CursorSink, FrameSink, SinkShared, StreamMeters};
use crate::transport::{self, FecTable, SendMeters, Transport, TransportCmd};
use crate::{Backend, StreamRequest};

/// Silence on the control channel after which the session counts as lost.
const SESSION_TIMEOUT: Duration = Duration::from_secs(4);
/// Virtual displays survive a dropped connection this long (spec 3.4).
const GRACE: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);
/// The encoder isn't keeping up when it skips frames while busy, or encodes
/// take longer than two frame intervals (a queue builds). A long but
/// pipelined encode alone is fine.
fn slow_encode_ms(fps: u32) -> f64 {
    2000.0 / fps.max(1) as f64
}
const SLOW_SECS: u32 = 3;
const MAX_SHAPES: usize = 32;
/// A new resolution, frame rate or HiDPI setting is kept once the PC has shown its
/// picture for this many seconds in a row.
const TRIAL_OK_SECS: u32 = 10;
/// ... and dropped for the last one that worked if that hasn't happened by then.
const TRIAL_TIMEOUT: Duration = Duration::from_secs(40);
/// How long the Mac must stay below "serious" heat before it counts as cool.
const COOL_SECS: u32 = 60;
/// GPU this busy for [`GPU_BUSY_SECS`] seconds counts as overload.
const GPU_BUSY_PERCENT: u8 = 95;
const GPU_BUSY_SECS: u32 = 5;
/// Below this the GPU counts as fine again.
const GPU_OK_PERCENT: u8 = 85;
/// A link limit learned this long ago no longer says much.
/// How long a remembered link limit is trusted after a restart.
const LINK_MEMORY_SECS: u64 = 24 * 3600;
/// A stream sending less than this has too little traffic for its lag to
/// say anything about the network.
const LAG_MIN_KBPS: u32 = 10_000;
/// How far back the advisor looks at what overload protection did.
const ADVICE_WINDOW: Duration = Duration::from_secs(10 * 60);

pub struct EngineOptions {
    pub config_path: PathBuf,
    /// Shown on the PC during pairing and in its menu.
    pub host_name: String,
    /// Skip discovery and use this receiver's control address.
    pub manual_receiver: Option<SocketAddr>,
    /// Video port for `manual_receiver`.
    pub manual_video_port: u16,
    /// Names the kind of link ("Wi-Fi", "Ethernet"…) that reaches an
    /// address. Runs off the engine thread; may block briefly.
    pub link_probe: Option<fn(IpAddr) -> Option<String>>,
}

impl EngineOptions {
    pub fn new(config_path: PathBuf, host_name: String) -> Self {
        EngineOptions { config_path, host_name, manual_receiver: None, manual_video_port: DEFAULT_VIDEO_PORT, link_probe: None }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
pub enum ConnState {
    #[default]
    NotPaired,
    Searching,
    Connecting,
    Connected,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub enum PairingState {
    Idle,
    Working,
    Done(String),
    Failed(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct FoundReceiver {
    pub id: String,
    pub name: String,
    pub pairing: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct StreamStatus {
    pub stream_id: u8,
    pub monitor_id: u64,
    pub monitor_name: String,
    pub width: u32,
    pub height: u32,
    pub mode: VideoMode,
    pub mirror: bool,
    pub live: bool,
    pub bitrate_kbps: u32,
    /// Where the bitrate starts and the most adaptation raises it to.
    pub bitrate_cap_kbps: u32,
    pub fec_percent: u8,
    pub fps_sent: f32,
    pub fps_presented: f32,
    /// The frame rate the stream's display runs at.
    pub fps_target: u32,
    /// The frame rate it sends now: lower while Auto or overload
    /// protection holds it down.
    pub fps_now: u32,
    /// What Annex lowered on this monitor and why ("30 fps: the Mac's
    /// encoder can't keep up"). Empty when it runs as set.
    pub lowered: Vec<String>,
    /// One of `lowered` overrides something the user picked.
    pub lowered_pick: bool,
    /// Native resolution was lowered to 1080p; comes back with a click.
    pub lowered_1080: bool,
    /// The stream can't keep up with what the user picked; these would help
    /// (shown as one-click buttons). Annex only applies them itself on overload.
    pub suggest_fast: bool,
    pub suggest_fps: Option<u32>,
    /// On Automatic: why this display is Sharp or Fast right now.
    pub auto_why: Option<String>,
    /// Sender stages, ms (per-second means).
    pub capture_ms: f32,
    pub pack_ms: f32,
    /// Measured send rate (video and FEC), last second.
    pub send_kbps: u32,
    /// What the PC reports for this stream, last second.
    pub rx: Option<ReceiverStreamStats>,
    /// The encoder has been skipping frames for a few seconds: it can't
    /// keep this frame rate at this size.
    pub encoder_behind: bool,
    pub loss_percent: f32,
    pub encode_ms: f32,
    pub e2e_ms: Option<f32>,
    pub downgraded: bool,
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub state: ConnState,
    pub paired_id: Option<String>,
    pub paired_name: Option<String>,
    pub receiver_gpu: Option<String>,
    pub receiver_hevc_ok: bool,
    pub discovered: Vec<FoundReceiver>,
    pub monitors: Vec<MonitorInfo>,
    pub mac_displays: Vec<MacDisplay>,
    pub streams: Vec<StreamStatus>,
    pub client_cursor: bool,
    /// Monitors whose mirror matches the PC monitor's shape (Mac-side setting).
    pub mirror_match: Vec<u64>,
    /// Monitors with a bitrate picked by the user (Mac-side setting), in
    /// kbit/s. Missing monitors are automatic.
    pub bitrate_prefs: BTreeMap<u64, u32>,
    /// Resolution and HiDPI per monitor (Mac-side settings).
    pub pictures: BTreeMap<u64, PictureSetting>,
    /// Monitors trying a picture setting that hasn't shown on the PC yet.
    pub trying: Vec<u64>,
    /// The Mac reports serious heat; overload protection is lowering pictures.
    pub hot: bool,
    /// On battery or Low Power Mode: Auto displays save power.
    pub power_saving: bool,
    /// How busy the Mac's GPU is, percent.
    pub gpu_percent: Option<u8>,
    /// What the link to the PC carried when it started losing packets
    /// (all streams together), kbit/s. New streams start below it.
    pub link_limit_kbps: Option<u32>,
    /// Suggested settings, each with a one-click fix. Never applied by Annex.
    pub advice: Vec<Advice>,
    /// A safety change Annex made on its own (a setting undone, heat), and when.
    pub alert: Option<String>,
    #[serde(skip)]
    pub alert_at: Option<Instant>,
    pub pairing: PairingState,
    /// Last thing worth telling the user.
    pub message: Option<String>,
    /// While the PC is gone, when its displays are unplugged.
    #[serde(skip)]
    pub grace_until: Option<Instant>,
    /// Kind of link to the PC ("Wi-Fi", "Ethernet"…), when known.
    pub link: Option<String>,
    /// Control-channel round trip to the PC, ms (mean of recent pings).
    pub rtt_ms: Option<f32>,
    /// The PC's control and video addresses while connected.
    pub peer_addr: Option<SocketAddr>,
    pub video_addr: Option<SocketAddr>,
}

impl Default for Status {
    fn default() -> Self {
        Status {
            state: ConnState::NotPaired,
            paired_id: None,
            paired_name: None,
            receiver_gpu: None,
            receiver_hevc_ok: true,
            discovered: Vec::new(),
            monitors: Vec::new(),
            mac_displays: Vec::new(),
            streams: Vec::new(),
            client_cursor: true,
            mirror_match: Vec::new(),
            bitrate_prefs: BTreeMap::new(),
            pictures: BTreeMap::new(),
            trying: Vec::new(),
            hot: false,
            power_saving: false,
            gpu_percent: None,
            link_limit_kbps: None,
            advice: Vec::new(),
            alert: None,
            alert_at: None,
            link: None,
            rtt_ms: None,
            pairing: PairingState::Idle,
            message: None,
            grace_until: None,
            peer_addr: None,
            video_addr: None,
        }
    }
}

enum Cmd {
    Pair { receiver_id: Option<String>, pin: String },
    Forget,
    SetMonitorPrefs { monitor_id: u64, enabled: Option<bool>, pinned_mode: Option<ModePref>, source: Option<SourcePref> },
    SetClientCursor(bool),
    SetMirrorMatch { monitor_id: u64, on: bool },
    SetBitrate { monitor_id: u64, kbps: Option<u32> },
    SetPicture { monitor_id: u64, resolution: Option<ResolutionPref>, hidpi: Option<bool>, fps: Option<u32> },
    RestoreResolution { monitor_id: u64 },
    DismissAdvice(String),
    Shutdown(Sender<()>),
}

enum Ev {
    Connected { stream: TcpStream, hs: Box<noise::Handshake>, video: SocketAddr, peer_id: String, name: String },
    ConnectFailed(String),
    Ctl { session: u64, msg: ControlMsg },
    Closed { session: u64, error: Option<String> },
    Paired(Result<PeerIdentity, String>),
    /// Round trip of one of our clock pings, µs.
    Rtt { session: u64, us: u64 },
    Link { session: u64, name: Option<String> },
}

/// Handle for the UI. Cheap to clone.
#[derive(Clone)]
pub struct EngineHandle {
    cmd: Sender<Cmd>,
    status: Arc<Mutex<Status>>,
    version: Arc<AtomicU64>,
}

impl EngineHandle {
    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    /// Increments whenever the status changes.
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Relaxed)
    }

    /// Pairs with a receiver showing `pin`. `receiver_id` picks one of
    /// several PCs; `None` takes the one in pairing mode.
    pub fn pair(&self, receiver_id: Option<String>, pin: String) {
        let _ = self.cmd.send(Cmd::Pair { receiver_id, pin });
    }

    pub fn forget(&self) {
        let _ = self.cmd.send(Cmd::Forget);
    }

    /// Changes a PC monitor's settings. The PC stores them and sends the
    /// updated monitor list back.
    pub fn set_monitor_prefs(
        &self,
        monitor_id: u64,
        enabled: Option<bool>,
        pinned_mode: Option<ModePref>,
        source: Option<SourcePref>,
    ) {
        let _ = self.cmd.send(Cmd::SetMonitorPrefs { monitor_id, enabled, pinned_mode, source });
    }

    pub fn set_client_cursor(&self, on: bool) {
        let _ = self.cmd.send(Cmd::SetClientCursor(on));
    }

    /// Mirror mode for a monitor: `true` switches the Mac display to the
    /// monitor's shape, `false` fits it with black bars.
    pub fn set_mirror_match(&self, monitor_id: u64, on: bool) {
        let _ = self.cmd.send(Cmd::SetMirrorMatch { monitor_id, on });
    }

    /// Bitrate for a monitor in kbit/s, clamped to 20–100 Mbit/s, or `None`
    /// for automatic. It is where the stream starts and the most adaptive
    /// bitrate raises it to; loss still lowers it.
    pub fn set_bitrate(&self, monitor_id: u64, kbps: Option<u32>) {
        let _ = self.cmd.send(Cmd::SetBitrate { monitor_id, kbps });
    }

    /// Stream resolution, HiDPI and frame rate for a monitor. A setting that hasn't
    /// worked before is tried: if the PC doesn't show its picture within
    /// [`TRIAL_TIMEOUT`], or Annex stops meanwhile, the monitor goes back to
    /// the last setting that worked.
    /// `fps` is 0 for Auto or one of the fixed choices; others are ignored.
    pub fn set_picture(&self, monitor_id: u64, resolution: Option<ResolutionPref>, hidpi: Option<bool>, fps: Option<u32>) {
        let _ = self.cmd.send(Cmd::SetPicture { monitor_id, resolution, hidpi, fps });
    }

    /// Brings back native resolution after overload protection lowered it.
    pub fn restore_resolution(&self, monitor_id: u64) {
        let _ = self.cmd.send(Cmd::RestoreResolution { monitor_id });
    }

    /// Hides a suggestion until Annex restarts.
    pub fn dismiss_advice(&self, key: String) {
        let _ = self.cmd.send(Cmd::DismissAdvice(key));
    }

    /// Tells the PC goodbye and unplugs every display. Blocks up to a second.
    pub fn shutdown(&self) {
        let (tx, rx) = bounded(1);
        if self.cmd.send(Cmd::Shutdown(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(1));
        }
    }
}

struct Session {
    id: u64,
    outbox: Sender<ControlMsg>,
    socket: TcpStream,
    video: SocketAddr,
    cursor: PacketCipher,
    writer: Option<std::thread::JoinHandle<()>>,
}

struct Stream {
    stream_id: u8,
    req: StreamRequest,
    live: Arc<AtomicBool>,
    generation: Arc<AtomicU32>,
    /// Session the receiver was last configured in.
    configured: u64,
    abr: AbrController,
    downgraded: bool,
    warning: Option<String>,
    rx: Option<ReceiverStreamStats>,
    fps_sent: f32,
    encode_ms: f32,
    /// Seconds in a row the encoder skipped frames (any mode).
    behind_secs: u32,
    /// Seconds in a row the Mac or the PC didn't keep up.
    lag_secs: u32,
    /// What the lag is ("the Mac's encoder can't keep up"), while lagging.
    lag_why: Option<&'static str>,
    capture_ms: f32,
    pack_ms: f32,
    send_kbps: u32,
    cursor_seq: u32,
    /// The PC has shown a frame since the stream (re)started.
    shown: bool,
}

pub struct Engine<B: Backend> {
    backend: B,
    opts: EngineOptions,
    cfg: SenderConfig,
    me: PeerIdentity,
    budget: EncoderBudget,
    machine: String,

    cmd_rx: Receiver<Cmd>,
    ev_tx: Sender<Ev>,
    ev_rx: Receiver<Ev>,
    cursor_rx: Receiver<CursorEvent>,
    cursor_tx: Sender<CursorEvent>,

    sink: Arc<SinkShared>,
    transport: Transport,
    fec: Arc<FecTable>,
    send_meters: Arc<SendMeters>,

    browser: Option<Browser>,
    session: Option<Session>,
    next_session: u64,
    connecting: bool,
    next_connect: Instant,
    backoff: Duration,
    grace_until: Option<Instant>,

    monitors: Vec<MonitorInfo>,
    mac_displays: Vec<MacDisplay>,
    streams: BTreeMap<u64, Stream>,
    /// What overload protection lowered, per monitor.
    relief: HashMap<u64, Relief>,
    /// Monitors trying a new picture setting: when the trial began and how
    /// many seconds in a row the picture has shown since.
    trials: HashMap<u64, (Instant, u32)>,
    /// Monitors whose stream failed to start, with the reason.
    start_failed: Vec<(u64, String)>,
    hot: bool,
    cool_secs: u32,
    power_saving: bool,
    gpu_percent: Option<u8>,
    gpu_busy_secs: u32,
    /// Total send rate when the link last started losing packets.
    link_limit: LinkLimit,
    /// When a stream last (re)started: losses just after say nothing about the link.
    stream_started: Option<Instant>,
    /// When the link limit was last saved.
    link_saved: Option<Instant>,
    /// Steps overload protection took, per monitor, for the advisor.
    step_log: HashMap<u64, VecDeque<(Instant, Step)>>,
    /// GPU busy percent, last minute.
    gpu_hist: VecDeque<u8>,
    dismissed: HashSet<String>,
    /// Which display Automatic gives Sharp to.
    sharp_pick: SharpPicker,
    /// Changed frames per second, per monitor, last half minute.
    motion: HashMap<u64, VecDeque<u32>>,
    /// Measured Sharp encode time per monitor, and when.
    sharp_ms: HashMap<u64, (f32, Instant)>,
    /// Recent ping round trips, µs.
    rtts: VecDeque<u64>,
    /// Seconds since start, for periodic stats in the log.
    seconds: u64,
    shapes: VecDeque<CursorShape>,
    last_cursor: HashMap<u8, CursorPos>,

    status: Arc<Mutex<Status>>,
    version: Arc<AtomicU64>,
    st: Status,
}

impl<B: Backend> Engine<B> {
    /// Loads (or creates) the config and starts the engine thread.
    pub fn start(backend: B, opts: EngineOptions) -> anyhow::Result<EngineHandle> {
        let cfg: SenderConfig = config::load_or_create(&opts.config_path, SenderConfig::fresh)?;
        let (cmd_tx, cmd_rx) = unbounded();
        let (ev_tx, ev_rx) = unbounded();
        let (cursor_tx, cursor_rx) = bounded(256);
        let (frame_tx, frame_rx) = bounded(8);
        let (pool_tx, pool_rx) = bounded(16);
        let fec = Arc::new(FecTable::default());
        let send_meters = Arc::new(SendMeters::default());
        let transport = transport::start(frame_rx, pool_tx, fec.clone(), send_meters.clone())?;
        let sink = Arc::new(SinkShared { epoch: Instant::now(), tx: frame_tx, pool: pool_rx, meters: Mutex::new(HashMap::new()) });
        let browser = if opts.manual_receiver.is_none() {
            match Browser::start() {
                Ok(b) => Some(b),
                Err(e) => {
                    tracing::error!("discovery: {e}");
                    None
                }
            }
        } else {
            None
        };
        let machine = backend.machine_name();
        let budget = cfg.encoder_budget_mpx.map(|m| EncoderBudget { mpx_per_sec: m }).unwrap_or_else(|| EncoderBudget::for_chip(&machine));
        let me = PeerIdentity { id: cfg.sender_id.clone(), name: opts.host_name.clone(), public_key: cfg.keys.public };
        let status = Arc::new(Mutex::new(Status::default()));
        let version = Arc::new(AtomicU64::new(0));
        let handle = EngineHandle { cmd: cmd_tx, status: status.clone(), version: version.clone() };

        let mut engine = Engine {
            backend,
            opts,
            cfg,
            me,
            budget,
            machine,
            cmd_rx,
            ev_tx,
            ev_rx,
            cursor_rx,
            cursor_tx,
            sink,
            transport,
            fec,
            send_meters,
            browser,
            session: None,
            next_session: 1,
            connecting: false,
            next_connect: Instant::now(),
            backoff: Duration::from_millis(500),
            grace_until: None,
            monitors: Vec::new(),
            mac_displays: Vec::new(),
            streams: BTreeMap::new(),
            relief: HashMap::new(),
            trials: HashMap::new(),
            start_failed: Vec::new(),
            hot: false,
            cool_secs: 0,
            power_saving: false,
            gpu_percent: None,
            gpu_busy_secs: 0,
            link_limit: LinkLimit::default(),
            stream_started: None,
            link_saved: None,
            step_log: HashMap::new(),
            gpu_hist: VecDeque::new(),
            dismissed: HashSet::new(),
            sharp_pick: SharpPicker::default(),
            motion: HashMap::new(),
            sharp_ms: HashMap::new(),
            rtts: VecDeque::new(),
            seconds: 0,
            shapes: VecDeque::new(),
            last_cursor: HashMap::new(),
            status,
            version,
            st: Status::default(),
        };
        std::thread::Builder::new().name("annex-engine".into()).spawn(move || engine.run())?;
        Ok(handle)
    }

    fn run(&mut self) {
        tracing::info!(machine = %self.machine, budget = self.budget.mpx_per_sec, "sender engine started");
        if self.cfg.client_cursor {
            self.backend.set_client_cursor(true, Some(CursorSink { tx: self.cursor_tx.clone() }));
        }
        self.recover_interrupted_trials();
        self.mac_displays = self.backend.mac_displays();
        let fast = tick(Duration::from_millis(100));
        let second = tick(Duration::from_secs(1));
        let mut displays_check = Instant::now();
        self.publish();
        loop {
            select! {
                recv(self.cmd_rx) -> c => match c {
                    Ok(Cmd::Shutdown(ack)) => {
                        self.shutdown();
                        let _ = ack.send(());
                        return;
                    }
                    Ok(c) => self.on_cmd(c),
                    Err(_) => {
                        self.shutdown();
                        return;
                    }
                },
                recv(self.ev_rx) -> e => if let Ok(e) = e { self.on_event(e) },
                recv(self.cursor_rx) -> c => if let Ok(c) = c { self.on_cursor(c) },
                recv(fast) -> _ => self.on_fast_tick(),
                recv(second) -> _ => {
                    self.on_second();
                    if displays_check.elapsed() >= Duration::from_secs(3) {
                        displays_check = Instant::now();
                        let d = self.backend.mac_displays();
                        if d != self.mac_displays {
                            self.mac_displays = d;
                            self.send(ControlMsg::MacDisplays(self.mac_displays.clone()));
                            self.reconcile();
                        }
                    }
                },
            }
        }
    }

    // ----- status -------------------------------------------------------

    fn publish(&mut self) {
        let st = &mut self.st;
        st.paired_id = self.cfg.paired.as_ref().map(|p| p.id.clone());
        st.paired_name = self.cfg.paired.as_ref().map(|p| p.name.clone());
        st.state = if self.cfg.paired.is_none() {
            ConnState::NotPaired
        } else if self.session.is_some() {
            ConnState::Connected
        } else if self.connecting {
            ConnState::Connecting
        } else {
            ConnState::Searching
        };
        st.monitors = self.monitors.clone();
        st.mac_displays = self.mac_displays.clone();
        st.client_cursor = self.cfg.client_cursor;
        st.mirror_match = self.cfg.mirror_match.iter().filter_map(|id| id.parse().ok()).collect();
        st.bitrate_prefs = self.cfg.bitrate_kbps.iter().filter_map(|(id, k)| Some((id.parse().ok()?, *k))).collect();
        st.pictures = self.monitors.iter().map(|m| (m.id, self.cfg.picture(m.id))).collect();
        st.trying = self.cfg.trying.iter().filter_map(|id| id.parse().ok()).collect();
        st.hot = self.hot;
        st.power_saving = self.power_saving;
        st.gpu_percent = self.gpu_percent;
        st.link_limit_kbps = self.link_limit.kbps(Instant::now());
        st.rtt_ms = (!self.rtts.is_empty()).then(|| self.rtts.iter().sum::<u64>() as f32 / self.rtts.len() as f32 / 1000.0);
        st.grace_until = self.grace_until.filter(|_| self.session.is_none() && !self.streams.is_empty());
        st.peer_addr = self.session.as_ref().and_then(|s| s.socket.peer_addr().ok());
        st.video_addr = self.session.as_ref().map(|s| s.video);
        st.streams = self
            .streams
            .iter()
            .map(|(_, s)| {
                let rx = s.rx.as_ref();
                let relief = self.relief.get(&s.req.monitor_id);
                let fps_now = relief.and_then(|r| r.fps_cap()).map_or(s.req.fps, |c| c.min(s.req.fps));
                let pinned_sharp = self
                    .monitors
                    .iter()
                    .any(|m| m.id == s.req.monitor_id && m.pinned_mode.pinned() == Some(VideoMode::Sharp));
                let picked_fps = self.cfg.picture(s.req.monitor_id).fps;
                let lagging = s.lag_secs >= LAG_SECS;
                let lost = rx.map(|r| r.packets_lost as f32).unwrap_or(0.0);
                let got = rx.map(|r| r.packets_received as f32).unwrap_or(0.0);
                StreamStatus {
                    stream_id: s.stream_id,
                    monitor_id: s.req.monitor_id,
                    monitor_name: s.req.monitor_name.clone(),
                    width: s.req.width,
                    height: s.req.height,
                    mode: s.req.mode,
                    mirror: matches!(s.req.source, StreamSource::Mirror { .. }),
                    live: s.live.load(Ordering::Relaxed),
                    bitrate_kbps: s.abr.bitrate_kbps(),
                    bitrate_cap_kbps: s.abr.cap_kbps(),
                    fec_percent: s.abr.fec_percent(),
                    fps_sent: s.fps_sent,
                    fps_target: s.req.fps,
                    fps_now,
                    lowered: relief
                        .map(|r| r.steps().map(|(st, why)| format!("{}: {why}", st.describe())).collect())
                        .unwrap_or_default(),
                    lowered_pick: relief.is_some_and(|r| r.steps().any(|(st, _)| st.overrides_user())),
                    lowered_1080: relief.is_some_and(|r| r.p1080()),
                    suggest_fast: lagging && pinned_sharp && s.req.mode == VideoMode::Sharp,
                    suggest_fps: (lagging && picked_fps != AUTO_FPS && fps_now > 30)
                        .then(|| annex_core::modes::lower_fps(fps_now)),
                    auto_why: self
                        .monitors
                        .iter()
                        .find(|m| m.id == s.req.monitor_id)
                        .filter(|m| m.pinned_mode == ModePref::Auto)
                        .and_then(|_| self.sharp_pick.why().map(str::to_string)),
                    capture_ms: s.capture_ms,
                    pack_ms: s.pack_ms,
                    send_kbps: s.send_kbps,
                    rx: s.rx.clone().filter(|_| s.live.load(Ordering::Relaxed)),
                    encoder_behind: s.behind_secs >= SLOW_SECS,
                    fps_presented: rx.map(|r| r.frames_presented as f32).unwrap_or(0.0),
                    loss_percent: if got + lost > 0.0 { lost * 100.0 / (got + lost) } else { 0.0 },
                    encode_ms: s.encode_ms,
                    e2e_ms: rx.map(|r| r.e2e_ms).filter(|v| *v >= 0.0),
                    downgraded: s.downgraded,
                    warning: s.warning.clone(),
                }
            })
            .collect();
        if let Some(b) = &self.browser {
            st.discovered = b
                .receivers()
                .into_iter()
                .map(|r| FoundReceiver { id: r.id, name: r.name, pairing: r.pairing })
                .collect();
        }
        *self.status.lock().unwrap() = st.clone();
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    fn note(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        tracing::info!("{msg}");
        self.st.message = Some(msg);
    }

    /// A note the UI shows prominently for a while.
    fn alert(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        self.note(msg.clone());
        self.st.alert = Some(msg);
        self.st.alert_at = Some(Instant::now());
    }

    fn save_config(&mut self) {
        if let Err(e) = config::save(&self.opts.config_path, &self.cfg) {
            tracing::error!("saving config: {e}");
        }
    }

    // ----- commands -----------------------------------------------------

    fn on_cmd(&mut self, c: Cmd) {
        match c {
            Cmd::Pair { receiver_id, pin } => self.start_pairing(receiver_id, pin),
            Cmd::Forget => {
                self.end_session(true);
                self.stop_all_streams();
                self.cfg.paired = None;
                self.save_config();
                self.monitors.clear();
                self.st.pairing = PairingState::Idle;
                self.st.receiver_gpu = None;
                self.note("Forgot the paired PC");
            }
            Cmd::SetMonitorPrefs { monitor_id, enabled, pinned_mode, source } => {
                if pinned_mode.is_some() {
                    self.step_log.remove(&monitor_id);
                }
                if pinned_mode.is_some()
                    && let Some(r) = self.relief.get_mut(&monitor_id)
                {
                    r.clear_user_steps();
                    if let Some(s) = self.streams.get(&monitor_id) {
                        self.backend.set_frame_cap(s.stream_id, s.req.fps);
                    }
                }
                self.send(ControlMsg::SetMonitorPrefs { monitor_id, enabled, pinned_mode, source });
            }
            Cmd::SetClientCursor(on) => {
                self.cfg.client_cursor = on;
                self.save_config();
                let sink = on.then(|| CursorSink { tx: self.cursor_tx.clone() });
                self.backend.set_client_cursor(on, sink);
            }
            Cmd::SetMirrorMatch { monitor_id, on } => {
                let key = monitor_id.to_string();
                let changed = if on { self.cfg.mirror_match.insert(key) } else { self.cfg.mirror_match.remove(&key) };
                if changed {
                    self.save_config();
                    self.reconcile();
                }
            }
            Cmd::SetBitrate { monitor_id, kbps } => {
                let key = monitor_id.to_string();
                let kbps = kbps.map(|k| k.clamp(MIN_KBPS, MAX_KBPS));
                let changed = match kbps {
                    Some(k) => self.cfg.bitrate_kbps.insert(key, k) != Some(k),
                    None => self.cfg.bitrate_kbps.remove(&key).is_some(),
                };
                if changed {
                    tracing::info!(monitor = monitor_id, kbps = ?kbps, "bitrate setting changed");
                    self.save_config();
                    self.reconcile();
                }
            }
            Cmd::SetPicture { monitor_id, resolution, hidpi, fps } => {
                let before = self.cfg.picture(monitor_id);
                let mut p = before;
                if let Some(r) = resolution {
                    p.resolution = r;
                }
                if let Some(h) = hidpi {
                    p.hidpi = h;
                }
                if let Some(f) = fps.filter(|f| valid_fps_pref(*f)) {
                    p.fps = f;
                }
                if p != before {
                    // What happened with the old setting says nothing about the new one.
                    self.step_log.remove(&monitor_id);
                    // A new pick starts from what was picked, not from what
                    // overload protection had lowered.
                    if let Some(r) = self.relief.get_mut(&monitor_id) {
                        if p.resolution != before.resolution {
                            r.clear_p1080();
                        }
                        if p.fps != before.fps {
                            r.clear_user_steps();
                            if let Some(s) = self.streams.get(&monitor_id) {
                                self.backend.set_frame_cap(s.stream_id, s.req.fps);
                            }
                        }
                    }
                    tracing::info!(monitor = monitor_id, resolution = p.resolution.as_str(), hidpi = p.hidpi, fps = p.fps, "picture setting changed");
                    self.cfg.set_picture(monitor_id, p);
                    self.save_config();
                    self.reconcile();
                }
            }
            Cmd::DismissAdvice(key) => {
                self.dismissed.insert(key);
                self.update_advice();
            }
            Cmd::RestoreResolution { monitor_id } => {
                if self.relief.get_mut(&monitor_id).is_some_and(|r| r.clear_p1080()) {
                    self.note("Native resolution is back");
                    self.reconcile();
                }
            }
            Cmd::Shutdown(_) => unreachable!(),
        }
        self.publish();
    }

    fn start_pairing(&mut self, receiver_id: Option<String>, pin: String) {
        let target = if let Some(a) = self.opts.manual_receiver {
            Some((vec![a.ip()], None, a.port()))
        } else {
            self.browser.as_mut().map(|b| {
                b.poll();
                b.receivers()
            });
            let found = self.browser.as_ref().map(|b| b.receivers()).unwrap_or_default();
            let pick = match &receiver_id {
                Some(id) => found.into_iter().find(|r| &r.id == id),
                None => {
                    let pairing: Vec<_> = found.iter().filter(|r| r.pairing).cloned().collect();
                    if pairing.len() == 1 { pairing.into_iter().next() } else { found.into_iter().find(|r| r.pairing) }
                }
            };
            pick.map(|r| (r.addrs, Some(r.host), r.control_port))
        };
        let Some(addrs) = target else {
            self.st.pairing = PairingState::Failed("No PC in pairing mode found. Choose \"Pair with a Mac\" on the PC first.".into());
            return;
        };
        self.st.pairing = PairingState::Working;
        let me = self.me.clone();
        let ev = self.ev_tx.clone();
        std::thread::spawn(move || {
            let mut last = String::from("could not reach the PC");
            let addrs: Vec<SocketAddr> = match addrs {
                (ips, Some(host), port) => candidate_ips(&ips, &host).into_iter().map(|ip| SocketAddr::new(ip, port)).collect(),
                (ips, None, port) => ips.into_iter().map(|ip| SocketAddr::new(ip, port)).collect(),
            };
            for a in addrs {
                let mut s = match TcpStream::connect_timeout(&a, CONNECT_TIMEOUT) {
                    Ok(s) => s,
                    Err(e) => {
                        last = format!("could not reach the PC: {e}");
                        continue;
                    }
                };
                let _ = s.set_read_timeout(Some(Duration::from_secs(15)));
                let r = pairing::pair_as_sender(&mut s, &pin, &me).map_err(|e| match e {
                    PairError::WrongPin => "Wrong PIN".to_string(),
                    PairError::Rejected(r) => r,
                    PairError::Io(e) => format!("pairing failed: {e}"),
                });
                let _ = ev.send(Ev::Paired(r));
                return;
            }
            let _ = ev.send(Ev::Paired(Err(last)));
        });
    }

    fn shutdown(&mut self) {
        self.end_session(true);
        self.stop_all_streams();
        self.backend.set_client_cursor(false, None);
    }

    // ----- events -------------------------------------------------------

    fn on_event(&mut self, e: Ev) {
        match e {
            Ev::Connected { stream, hs, video, peer_id, name } => {
                self.connecting = false;
                self.backoff = Duration::from_millis(500);
                if self.cfg.paired.as_ref().map(|p| &p.id) != Some(&peer_id) {
                    // Forgotten (or re-paired) while the connect was under way.
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                } else if let Err(e) = self.begin_session(stream, *hs, video) {
                    self.note(format!("Session setup failed: {e}"));
                } else {
                    tracing::info!(%video, receiver = %name, "connected");
                    self.st.message = None;
                    self.recall_link_limit();
                }
            }
            Ev::ConnectFailed(why) => {
                self.connecting = false;
                self.next_connect = Instant::now() + self.backoff;
                self.backoff = (self.backoff * 2).min(Duration::from_secs(5));
                tracing::debug!("connect failed: {why}");
                if self.cfg.paired.is_some() {
                    self.st.message = Some(why);
                }
            }
            Ev::Ctl { session, msg } => {
                if self.session.as_ref().map(|s| s.id) == Some(session) {
                    self.on_ctl(msg);
                }
            }
            Ev::Closed { session, error } => {
                if self.session.as_ref().map(|s| s.id) == Some(session) {
                    if let Some(e) = error {
                        tracing::info!("session lost: {e}");
                    }
                    self.end_session(false);
                    self.grace_until = Some(Instant::now() + GRACE);
                }
            }
            Ev::Rtt { session, us } => {
                if self.session.as_ref().map(|s| s.id) == Some(session) {
                    if self.rtts.len() == 5 {
                        self.rtts.pop_front();
                    }
                    self.rtts.push_back(us);
                }
                // Shown with the next once-a-second publish.
                return;
            }
            Ev::Link { session, name } => {
                if self.session.as_ref().map(|s| s.id) == Some(session) {
                    tracing::info!(link = name.as_deref().unwrap_or("unknown"), "link to the PC");
                    // A limit remembered for another link says nothing about this one.
                    let other = self.cfg.link_memory.as_ref().is_some_and(|m| m.link.is_some() && name.is_some() && m.link != name);
                    if other && self.link_limit.forget_seeded() {
                        tracing::info!("the remembered limit was for another link: measuring again");
                    }
                    self.st.link = name;
                }
            }
            Ev::Paired(r) => match r {
                Ok(peer) => {
                    tracing::info!(peer = %peer.name, "paired");
                    self.end_session(true);
                    self.stop_all_streams();
                    self.st.pairing = PairingState::Done(peer.name.clone());
                    self.cfg.paired = Some(peer.into());
                    self.cfg.slots.clear();
                    self.save_config();
                    self.next_connect = Instant::now();
                }
                Err(e) => self.st.pairing = PairingState::Failed(e),
            },
        }
        self.publish();
    }

    fn begin_session(&mut self, stream: TcpStream, hs: noise::Handshake, video: SocketAddr) -> std::io::Result<()> {
        let id = self.next_session;
        self.next_session += 1;
        stream.set_read_timeout(Some(SESSION_TIMEOUT))?;
        stream.set_nodelay(true)?;
        let (mut reader, mut writer) = secure_pair(hs.transport, stream.try_clone()?, stream.try_clone()?);
        let (out_tx, out_rx) = unbounded::<ControlMsg>();

        let writer_thread = std::thread::Builder::new().name("annex-ctl-tx".into()).spawn(move || {
            let mut next = Instant::now() + Duration::from_secs(1);
            loop {
                match out_rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
                    Ok(m) => {
                        let bye = matches!(m, ControlMsg::Bye);
                        if writer.send(&m).is_err() || bye {
                            break;
                        }
                    }
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                        next += Duration::from_secs(1);
                        if writer.send(&ControlMsg::Heartbeat).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = writer.get_mut().shutdown(std::net::Shutdown::Both);
        })?;

        let ev = self.ev_tx.clone();
        let pong = out_tx.clone();
        let epoch = self.sink.epoch;
        std::thread::Builder::new().name("annex-ctl-rx".into()).spawn(move || {
            let error = loop {
                match reader.recv() {
                    Ok(ControlMsg::ClockPing { t1 }) => {
                        let t = us_since(epoch, Instant::now());
                        let _ = pong.send(ControlMsg::ClockPong { t1, t2: t, t3: t });
                    }
                    Ok(ControlMsg::Heartbeat) => {}
                    Ok(ControlMsg::ClockPong { t1, t2, t3 }) => {
                        let t4 = us_since(epoch, Instant::now());
                        let us = t4.saturating_sub(t1).saturating_sub(t3.saturating_sub(t2));
                        let _ = ev.send(Ev::Rtt { session: id, us });
                    }
                    Ok(msg) => {
                        let bye = matches!(msg, ControlMsg::Bye);
                        if ev.send(Ev::Ctl { session: id, msg }).is_err() || bye {
                            break None;
                        }
                    }
                    Err(e) => break Some(e.to_string()),
                }
            };
            let _ = ev.send(Ev::Closed { session: id, error });
        })?;

        let _ = self.transport.cmd.send(TransportCmd::Session { video_key: hs.video_key, dest: video });
        self.session = Some(Session {
            id,
            outbox: out_tx,
            socket: stream,
            video,
            cursor: PacketCipher::new(&hs.cursor_key),
            writer: Some(writer_thread),
        });
        self.grace_until = None;
        if let (Some(probe), Some(peer)) =
            (self.opts.link_probe, self.session.as_ref().and_then(|s| s.socket.peer_addr().ok()))
        {
            let ev = self.ev_tx.clone();
            let _ = std::thread::Builder::new()
                .name("annex-link".into())
                .spawn(move || {
                    let _ = ev.send(Ev::Link { session: id, name: probe(peer.ip()) });
                });
        }
        self.relief.clear();
        self.send(ControlMsg::Hello(Hello {
            proto_version: PROTO_VERSION,
            app_version: APP_VERSION.to_string(),
            os: "macOS".into(),
            host_name: self.opts.host_name.clone(),
            gpu_name: self.machine.clone(),
            hevc_decode_ok: false,
            max_streams: MAX_STREAMS,
        }));
        self.send(ControlMsg::MacDisplays(self.mac_displays.clone()));
        for s in self.shapes.clone() {
            self.send(ControlMsg::CursorShape(s));
        }
        Ok(())
    }

    /// Closes the session. With `bye`, the PC unplugs everything at once.
    fn end_session(&mut self, bye: bool) {
        let Some(mut s) = self.session.take() else { return };
        if bye {
            let _ = s.outbox.send(ControlMsg::Bye);
            if let Some(w) = s.writer.take() {
                // The writer exits right after sending Bye.
                let deadline = Instant::now() + Duration::from_millis(500);
                while !w.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        let _ = s.socket.shutdown(std::net::Shutdown::Both);
        let _ = self.transport.cmd.send(TransportCmd::Idle);
        for st in self.streams.values_mut() {
            st.live.store(false, Ordering::Release);
        }
        self.st.receiver_gpu = None;
        self.st.link = None;
        self.rtts.clear();
    }

    fn send(&self, msg: ControlMsg) {
        if let Some(s) = &self.session {
            let _ = s.outbox.send(msg);
        }
    }

    fn on_ctl(&mut self, msg: ControlMsg) {
        match msg {
            ControlMsg::Hello(h) => {
                tracing::info!(host = %h.host_name, gpu = %h.gpu_name, version = %h.app_version, "receiver hello");
                if h.proto_version != PROTO_VERSION {
                    self.note(format!("The PC runs Annex {}; update both sides to the same version", h.app_version));
                }
                self.st.receiver_gpu = Some(h.gpu_name);
                self.st.receiver_hevc_ok = h.hevc_decode_ok;
                if !h.hevc_decode_ok {
                    self.note("The PC's graphics driver reports no HEVC decoding");
                }
            }
            ControlMsg::Monitors(list) => {
                self.monitors = list;
                self.reconcile();
            }
            ControlMsg::StreamReady { stream_id } => {
                if let Some(s) = self.streams.values().find(|s| s.stream_id == stream_id) {
                    s.live.store(true, Ordering::Release);
                    self.backend.request_idr(stream_id);
                    // The cursor image and where it is, so the PC draws it
                    // at once even if nothing moves.
                    for shape in self.shapes.clone() {
                        self.send(ControlMsg::CursorShape(shape));
                    }
                    if let Some(pos) = self.last_cursor.get(&stream_id).copied() {
                        self.send_cursor(&pos);
                    }
                }
            }
            ControlMsg::IdrRequest { stream_id, .. } => {
                if self.streams.values().any(|s| s.stream_id == stream_id) {
                    self.backend.request_idr(stream_id);
                }
            }
            ControlMsg::Stats(list) => self.on_receiver_stats(list),
            ControlMsg::Warning { text, .. } => self.note(text),
            ControlMsg::Bye => {
                self.end_session(false);
                self.stop_all_streams();
                self.note("The PC closed the connection");
            }
            other => tracing::debug!("ignoring {} from receiver", other.kind()),
        }
    }

    fn on_receiver_stats(&mut self, list: Vec<ReceiverStreamStats>) {
        // What all streams sent last second: if loss strikes now, that's
        // about what this link carries.
        let sending: u32 = self.streams.values().map(|s| s.send_kbps).sum();
        let now = Instant::now();
        let settling = self.stream_started.is_some_and(|t| now.duration_since(t) < annex_core::abr::SETTLE);
        let mut any_loss = false;
        let mut remember = None;
        for r in list {
            let Some(s) = self.streams.values_mut().find(|s| s.stream_id == r.stream_id) else { continue };
            let total = r.packets_received + r.packets_lost;
            if s.live.load(Ordering::Relaxed) && total > 0 {
                let loss = r.packets_lost as f64 / total as f64;
                any_loss |= loss > 0.001;
                let before = s.abr.bitrate_kbps();
                // Lag only says something about the network while this
                // stream sends a lot; a still screen sends almost nothing.
                let lag = (s.send_kbps >= LAG_MIN_KBPS && r.e2e_ms > 0.0).then_some(r.e2e_ms);
                if let Some((kbps, fec)) = s.abr.on_report_lag(loss, lag) {
                    if s.abr.backed_off_for_lag() {
                        tracing::info!(stream = s.stream_id, kbps, lag_ms = r.e2e_ms, "lag is climbing: lowering the bitrate");
                    } else if kbps < before
                        && let Some(limit) = self.link_limit.on_loss(sending, settling, now)
                    {
                        tracing::info!(kbps = limit, sending, "the link lost packets: limit for all displays");
                        remember = Some((limit, true));
                    }
                    tracing::info!(stream = s.stream_id, kbps, fec, loss, "bitrate adapted");
                    self.backend.set_bitrate(s.stream_id, kbps);
                    self.fec.set(s.stream_id, fec);
                }
            }
            s.shown |= r.frames_presented > 0;
            s.rx = Some(r);
        }
        if !any_loss
            && !settling
            && let Some(limit) = self.link_limit.on_clean(sending, now)
        {
            tracing::info!(kbps = limit, "the link carries more: limit for all displays raised");
            remember = Some((limit, false));
        }
        if let Some((kbps, dropped)) = remember {
            self.remember_link_limit(kbps, dropped);
        }
    }

    /// At connect: starts from the limit learned in the last day, so a
    /// restart doesn't send more than the link carries before it finds out.
    fn recall_link_limit(&mut self) {
        let now = Instant::now();
        if self.link_limit.kbps(now).is_some() {
            return;
        }
        let Some(m) = self.cfg.link_memory.clone() else { return };
        if unix_now().saturating_sub(m.at) < LINK_MEMORY_SECS {
            tracing::info!(kbps = m.kbps, link = m.link.as_deref().unwrap_or("unknown"), "starting below the link limit remembered from before");
            self.link_limit.seed(m.kbps, now);
        }
    }

    /// Saves the link limit for the next start: at once when it dropped,
    /// at most once a minute when it rose.
    fn remember_link_limit(&mut self, kbps: u32, dropped: bool) {
        if !dropped && self.link_saved.is_some_and(|t| t.elapsed() < Duration::from_secs(60)) {
            return;
        }
        self.link_saved = Some(Instant::now());
        self.cfg.link_memory = Some(annex_core::config::LinkMemory { kbps, link: self.st.link.clone(), at: unix_now() });
        self.save_config();
    }

    // ----- streams ------------------------------------------------------

    /// Picture size and source for a monitor (spec 3.1, mirror letterboxing).
    /// `matched` collects the Mac displays already matched to a monitor's
    /// shape: a display can take only one shape at a time.
    fn picture_for(&self, m: &MonitorInfo, matched: &mut HashSet<String>) -> Picture {
        let res = if self.relief.get(&m.id).is_some_and(|r| r.p1080()) {
            ResolutionPref::P1080
        } else {
            self.cfg.picture(m.id).resolution
        };
        let (w, h) = stream_size_for(m.native_w, m.native_h, res);
        if let SourcePref::Mirror { display_uuid } = &m.source {
            if let Some(d) = self.mac_displays.iter().find(|d| &d.uuid == display_uuid) {
                let source = StreamSource::Mirror { display_uuid: display_uuid.clone() };
                let mut note = None;
                if self.cfg.mirror_match.contains(&m.id.to_string()) {
                    if matched.insert(display_uuid.clone()) {
                        return Picture { width: w, height: h, source, match_mirror: true, note };
                    }
                    note = Some("Another PC monitor already matches this Mac display, so this one fits it".into());
                }
                let (mw, mh) = fit_within(d.width, d.height, w, h);
                return Picture { width: mw, height: mh, source, match_mirror: false, note };
            }
            let note = Some("The mirrored Mac display is not connected; extending instead".into());
            return Picture { width: w, height: h, source: StreamSource::Extend, match_mirror: false, note };
        }
        Picture { width: w, height: h, source: StreamSource::Extend, match_mirror: false, note: None }
    }

    /// Makes the running streams match the PC's monitor list.
    fn reconcile(&mut self) {
        let Some(session) = self.session.as_ref().map(|s| s.id) else { return };
        let Some(receiver_id) = self.cfg.paired.as_ref().map(|p| p.id.clone()) else { return };
        let mut wanted: Vec<&MonitorInfo> = self.monitors.iter().filter(|m| m.enabled).collect();
        wanted.sort_by_key(|m| (m.priority, m.id));
        wanted.truncate(MAX_STREAMS as usize);
        let wanted: Vec<MonitorInfo> = wanted.into_iter().cloned().collect();

        let mut matched = HashSet::new();
        let pictures: Vec<Picture> = wanted.iter().map(|m| self.picture_for(m, &mut matched)).collect();
        let (cands, ctx) = self.sharp_candidates();
        let auto_sharp = self.sharp_pick.choice(&cands, &ctx);
        let demands: Vec<MonitorDemand> = wanted
            .iter()
            .zip(&pictures)
            .map(|(m, p)| {
                let relief = self.relief.get(&m.id);
                let pinned = m.pinned_mode.pinned();
                MonitorDemand {
                    monitor_id: m.id,
                    stream_w: p.width,
                    stream_h: p.height,
                    priority: m.priority,
                    // Overload protection may run a Sharp pick as Fast.
                    pinned: pinned.map(|p| if relief.is_some_and(|r| r.overrides_sharp()) { VideoMode::Fast } else { p }),
                    // Auto runs as Fast while lowered, and on battery.
                    force_fast: relief.is_some_and(|r| r.fast()) || (self.power_saving && pinned.is_none()),
                    fps: effective_fps(self.cfg.picture(m.id).fps, m.refresh_mhz),
                    auto_sharp: auto_sharp == Some(m.id),
                }
            })
            .collect();
        let assigned = assign_modes(&demands, &self.budget);

        let keep: HashSet<u64> = wanted.iter().map(|m| m.id).collect();
        let gone: Vec<u64> = self.streams.keys().filter(|id| !keep.contains(id)).copied().collect();
        for id in gone {
            self.stop_stream(id);
        }

        // A stream (re)starting goes no higher than its share of what the
        // link was seen to carry.
        let link_share = self
            .link_limit
            .kbps(Instant::now())
            .map(|k| (k as f64 * annex_core::abr::CEILING_MARGIN / wanted.len().max(1) as f64) as u32);
        let mut slots_changed = false;
        for (m, p) in wanted.iter().zip(pictures) {
            let Some(a) = assigned.iter().find(|a| a.monitor_id == m.id) else { continue };
            let before = self.cfg.slots.len();
            let slot = self.cfg.slot_for(m.id);
            slots_changed |= self.cfg.slots.len() != before;
            let kbps = self.bitrate_for(m.id, a.bitrate_kbps);
            // Written down before anything is created, so a crash while
            // trying it is undone on the next start.
            self.begin_trial(m.id);
            // Only virtual displays have a HiDPI setting.
            let hidpi = self.cfg.picture(m.id).hidpi && (p.match_mirror || p.source == StreamSource::Extend);
            let req = StreamRequest {
                stream_id: 0,
                monitor_id: m.id,
                monitor_name: m.name.clone(),
                receiver_id: receiver_id.clone(),
                slot,
                source: p.source,
                match_mirror: p.match_mirror,
                width: p.width,
                height: p.height,
                mode: a.mode,
                bitrate_kbps: kbps,
                hidpi,
                fps: effective_fps(self.cfg.picture(m.id).fps, m.refresh_mhz),
                direct_capture: self.cfg.fast_direct_capture,
            };
            let warning = a.warning.clone().or(p.note);
            match self.streams.get_mut(&m.id) {
                Some(s) if same_picture(&s.req, &req) => {
                    s.warning = warning;
                    s.downgraded = a.downgraded;
                    s.req.monitor_name = req.monitor_name;
                    if s.abr.cap_kbps() != kbps {
                        // Only the bitrate changed: tell the running encoder.
                        s.req.bitrate_kbps = kbps;
                        s.abr.retarget(kbps);
                        if s.configured == session {
                            tracing::info!(stream = s.stream_id, kbps, "bitrate target changed");
                            self.backend.set_bitrate(s.stream_id, kbps);
                        }
                    }
                    if s.configured != session {
                        self.restart_stream(m.id);
                    }
                }
                Some(s) => {
                    s.req = StreamRequest { stream_id: s.stream_id, ..req };
                    s.abr = AbrController::new(kbps, kbps);
                    match link_share {
                        Some(share) => s.abr.start_below(share),
                        // Nothing known about the link: start low and climb,
                        // rather than flood it and freeze both displays.
                        None => s.abr.start_at(annex_core::abr::GENTLE_START_KBPS),
                    }
                    s.warning = warning;
                    s.downgraded = a.downgraded;
                    self.restart_stream(m.id);
                }
                None => {
                    let stream_id = self.free_stream_id();
                    let mut abr = AbrController::new(kbps, kbps);
                    match link_share {
                        Some(share) => abr.start_below(share),
                        None => abr.start_at(annex_core::abr::GENTLE_START_KBPS),
                    }
                    self.streams.insert(
                        m.id,
                        Stream {
                            stream_id,
                            req: StreamRequest { stream_id, ..req },
                            live: Arc::new(AtomicBool::new(false)),
                            generation: Arc::new(AtomicU32::new(0)),
                            configured: 0,
                            abr,
                            downgraded: a.downgraded,
                            warning,
                            rx: None,
                            fps_sent: 0.0,
                            behind_secs: 0,
                            lag_secs: 0,
                            lag_why: None,
                            capture_ms: 0.0,
                            pack_ms: 0.0,
                            send_kbps: 0,
                            encode_ms: 0.0,
                            cursor_seq: cursor_seq_start(),
                            shown: false,
                        },
                    );
                    self.restart_stream(m.id);
                }
            }
        }
        if slots_changed {
            self.save_config();
        }
        self.publish();
    }

    // ----- safety -------------------------------------------------------

    /// A previous run stopped while trying a picture setting (it may have
    /// crashed or hung the display system): go back to what worked.
    fn recover_interrupted_trials(&mut self) {
        if self.cfg.trying.is_empty() {
            return;
        }
        let keys = std::mem::take(&mut self.cfg.trying);
        for id in keys.iter().filter_map(|k| k.parse::<u64>().ok()) {
            let good = self.cfg.confirmed_picture(id);
            tracing::warn!(monitor = id, resolution = good.resolution.as_str(), hidpi = good.hidpi, "undoing an untried picture setting");
            self.cfg.set_picture(id, good);
        }
        self.save_config();
        self.alert("Annex stopped while trying a new resolution, frame rate or HiDPI setting, so it went back to the last one that worked");
    }

    /// Starts a trial when a monitor's picture setting hasn't worked before.
    fn begin_trial(&mut self, monitor_id: u64) {
        let key = monitor_id.to_string();
        if self.cfg.picture(monitor_id) == self.cfg.confirmed_picture(monitor_id) {
            self.trials.remove(&monitor_id);
            if self.cfg.trying.remove(&key) {
                self.save_config();
            }
            return;
        }
        self.trials.entry(monitor_id).or_insert((Instant::now(), 0));
        if self.cfg.trying.insert(key) {
            tracing::info!(monitor = monitor_id, "trying a new picture setting");
            self.save_config();
        }
    }

    /// Once a second: keeps settings that have shown on the PC, undoes ones
    /// that failed to start or never showed.
    fn check_trials(&mut self) {
        for (id, why) in std::mem::take(&mut self.start_failed) {
            self.revert_trial(id, &format!("the display could not start: {why}"));
        }
        if self.session.is_none() {
            // Waiting for the PC is not the setting's fault.
            for t in self.trials.values_mut() {
                *t = (Instant::now(), 0);
            }
            return;
        }
        let ids: Vec<u64> = self.trials.keys().copied().collect();
        for id in ids {
            let showing = self.streams.get(&id).is_some_and(|s| s.live.load(Ordering::Relaxed) && s.shown);
            let Some((since, ok)) = self.trials.get_mut(&id) else { continue };
            *ok = if showing { *ok + 1 } else { 0 };
            if *ok >= TRIAL_OK_SECS {
                self.trials.remove(&id);
                let p = self.cfg.picture(id);
                self.cfg.confirmed.insert(id.to_string(), p);
                self.cfg.trying.remove(&id.to_string());
                self.save_config();
                tracing::info!(monitor = id, resolution = p.resolution.as_str(), hidpi = p.hidpi, fps = p.fps, "picture setting works");
            } else if since.elapsed() > TRIAL_TIMEOUT {
                self.revert_trial(id, "the PC showed no picture with it");
            }
        }
    }

    fn revert_trial(&mut self, monitor_id: u64, why: &str) {
        self.trials.remove(&monitor_id);
        if !self.cfg.trying.remove(&monitor_id.to_string()) {
            return;
        }
        let tried = self.cfg.picture(monitor_id);
        let good = self.cfg.confirmed_picture(monitor_id);
        self.cfg.set_picture(monitor_id, good);
        self.save_config();
        let name = self.monitors.iter().find(|m| m.id == monitor_id).map_or("A monitor", |m| m.name.as_str()).to_string();
        tracing::warn!(monitor = monitor_id, tried = tried.resolution.as_str(), "picture setting failed: {why}");
        self.alert(format!(
            "{name}: {} didn't work ({why}), so it's back to {}",
            describe(tried),
            describe(good)
        ));
        if tried != good {
            self.reconcile();
        }
    }

    /// Every few seconds: is macOS reporting serious heat? While it is,
    /// overload protection lowers every display step by step.
    fn check_heat(&mut self) {
        let serious = self.backend.thermal_serious();
        if serious {
            self.cool_secs = 0;
            if !self.hot {
                self.hot = true;
                tracing::warn!("Mac thermal state is serious");
                self.alert("The Mac is running hot, so Annex is lowering the picture until it cools down");
            }
        } else if self.hot {
            self.cool_secs += 5;
            if self.cool_secs >= COOL_SECS {
                self.hot = false;
                tracing::info!("Mac has cooled down");
                self.note("The Mac has cooled down; the picture comes back step by step");
            }
        }
    }

    /// Every few seconds: on battery (or Low Power Mode), displays left on
    /// Auto use Fast. Returns true on a change.
    fn check_power(&mut self) -> bool {
        let saving = self.backend.power_saving();
        if saving == self.power_saving {
            return false;
        }
        self.power_saving = saving;
        tracing::info!(saving, "power saving changed");
        if saving {
            self.alert("On battery: displays on Auto use Fast to save power");
        } else {
            self.note("On power again: displays on Auto pick their mode as usual");
        }
        true
    }

    /// Once a second: lowers what a monitor runs while it (or the Mac) can't
    /// keep up, and brings it back once things have been fine for a while
    /// (relief.rs has the order). Returns true when streams must be rebuilt.
    fn manage_load(&mut self) -> bool {
        let now = Instant::now();
        self.gpu_percent = self.backend.gpu_busy_percent();
        let gpu = self.gpu_percent.unwrap_or(0);
        if let Some(g) = self.gpu_percent {
            self.gpu_hist.push_back(g);
            if self.gpu_hist.len() > 60 {
                self.gpu_hist.pop_front();
            }
        }
        self.gpu_busy_secs = if gpu >= GPU_BUSY_PERCENT { self.gpu_busy_secs + 1 } else { 0 };
        let gpu_busy = self.gpu_busy_secs >= GPU_BUSY_SECS;
        // The GPU is shared: lower only the costliest stream for it.
        let costliest = gpu_busy
            .then(|| {
                self.streams
                    .values()
                    .filter(|s| s.live.load(Ordering::Relaxed))
                    .max_by_key(|s| {
                        let fps = self.relief.get(&s.req.monitor_id).and_then(|r| r.fps_cap()).unwrap_or(s.req.fps);
                        s.req.width as u64 * s.req.height as u64 * fps as u64 * if s.req.mode == VideoMode::Sharp { 2 } else { 1 }
                    })
                    .map(|s| s.req.monitor_id)
            })
            .flatten();

        let mut rebuild = false;
        let ids: Vec<u64> = self.streams.keys().copied().collect();
        for id in ids {
            let Some(s) = self.streams.get(&id) else { continue };
            if !s.live.load(Ordering::Relaxed) {
                continue;
            }
            let Some(m) = self.monitors.iter().find(|m| m.id == id) else { continue };
            let pick = self.cfg.picture(id);
            let relief = self.relief.entry(id).or_default();
            let ctx = ReliefCtx {
                auto_mode: m.pinned_mode.pinned().is_none(),
                sharp: s.req.mode == VideoMode::Sharp,
                auto_fps: pick.fps == AUTO_FPS,
                fps: relief.fps_cap().map_or(s.req.fps, |c| c.min(s.req.fps)),
                can_1080: pick.resolution == ResolutionPref::Native
                    && m.native_h > 1080
                    && matches!(m.source, SourcePref::Extend),
            };
            let lag_overload = s.lag_secs >= OVERLOAD_LAG_SECS;
            let gpu_here = costliest == Some(id);
            let overload = self.hot || gpu_here || lag_overload;
            let why = if self.hot {
                "the Mac is running hot".to_string()
            } else if gpu_here {
                format!("the Mac's GPU is {gpu} % busy")
            } else {
                s.lag_why.unwrap_or("the stream can't keep up").to_string()
            };
            let trouble = s.lag_secs >= LAG_SECS || overload;
            let (stream_id, req_fps, name) = (s.stream_id, s.req.fps, m.name.clone());
            if trouble
                && relief.may_step(now)
                && let Some(step) = relief.next_step(ctx, overload)
            {
                relief.take(step, why.clone(), now);
                self.step_log.entry(id).or_default().push_back((now, step));
                tracing::warn!(monitor = %name, step = ?step, why = %why, "lowering the picture");
                match step {
                    Step::AutoFps(f) | Step::Fps(f) => self.backend.set_frame_cap(stream_id, f),
                    _ => rebuild = true,
                }
                let msg = format!("{name}: {} because {why}", step.describe());
                if step.overrides_user() { self.alert(msg) } else { self.note(msg) }
                continue;
            }
            let clean = !trouble && !self.hot && gpu < GPU_OK_PERCENT;
            if let Some(step) = relief.tick(clean, now) {
                let cap = relief.fps_cap().unwrap_or(req_fps);
                tracing::info!(monitor = %name, step = ?step, "picture comes back");
                match step {
                    Step::AutoFps(_) | Step::Fps(_) => self.backend.set_frame_cap(stream_id, cap),
                    _ => rebuild = true,
                }
                self.note(format!("{name}: no longer {}", step.describe()));
            }
        }
        rebuild
    }

    /// Records how much each display is changing, and what Sharp costs it.
    fn note_motion(&mut self, samples: &[(u64, u32, VideoMode, f32)]) {
        let now = Instant::now();
        for &(id, captured, mode, encode_ms) in samples {
            let h = self.motion.entry(id).or_default();
            if h.len() == 30 {
                h.pop_front();
            }
            h.push_back(captured);
            // A few frames a second give a fair encode time.
            if mode == VideoMode::Sharp && captured >= 5 && encode_ms > 0.0 {
                let e = self.sharp_ms.entry(id).or_insert((encode_ms, now));
                *e = (e.0 * 0.8 + encode_ms * 0.2, now);
            }
        }
        self.motion.retain(|id, _| self.streams.contains_key(id));
        // An old measurement says little about now.
        self.sharp_ms.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(10 * 60));
    }

    /// Splits what the link carries between the displays, by how much each
    /// needs: its pixels (Sharp counts twice) when it's changing, a little
    /// when it's still. A display over its share drops to it at once; one
    /// under climbs toward it. With no known limit there is no split.
    fn share_link(&mut self) {
        let limit = self.link_limit.kbps(Instant::now());
        let need = |s: &Stream, motion: &HashMap<u64, VecDeque<u32>>| {
            let px = s.req.width as f64 * s.req.height as f64 * if s.req.mode == VideoMode::Sharp { 2.0 } else { 1.0 };
            let busy = motion.get(&s.req.monitor_id).is_some_and(|h| h.iter().rev().take(3).sum::<u32>() >= 6);
            px * if busy { 1.0 } else { 0.15 }
        };
        let total: f64 = self.streams.values().map(|s| need(s, &self.motion)).sum();
        for s in self.streams.values_mut() {
            let share = limit
                .filter(|_| total > 0.0)
                .map(|k| (k as f64 * annex_core::abr::CEILING_MARGIN * need(s, &self.motion) / total) as u32);
            if let Some((kbps, fec)) = s.abr.set_share(share) {
                tracing::info!(stream = s.stream_id, kbps, "bitrate lowered to this display's share of the link");
                self.backend.set_bitrate(s.stream_id, kbps);
                self.fec.set(s.stream_id, fec);
            }
        }
    }

    /// The displays on Automatic that could run Sharp, and what bears on it.
    fn sharp_candidates(&self) -> (Vec<SharpCandidate>, SharpCtx) {
        let now = Instant::now();
        let picked_sharp = self.monitors.iter().any(|m| m.enabled && m.pinned_mode == ModePref::Sharp);
        let mut cands = Vec::new();
        for m in self.monitors.iter().filter(|m| m.enabled && m.pinned_mode == ModePref::Auto && !picked_sharp) {
            let relief = self.relief.get(&m.id);
            // Fast anyway: on battery, or lowered by overload protection.
            if self.power_saving || relief.is_some_and(|r| r.fast()) {
                continue;
            }
            let (w, h) = match self.streams.get(&m.id) {
                Some(s) => (s.req.width, s.req.height),
                None => {
                    let res = if relief.is_some_and(|r| r.p1080()) { ResolutionPref::P1080 } else { self.cfg.picture(m.id).resolution };
                    stream_size_for(m.native_w, m.native_h, res)
                }
            };
            if !annex_core::sharp_eligible(w, h) {
                continue;
            }
            let mut fps = effective_fps(self.cfg.picture(m.id).fps, m.refresh_mhz);
            if let Some(cap) = relief.and_then(|r| r.fps_cap()) {
                fps = fps.min(cap);
            }
            let hist = self.motion.get(&m.id);
            cands.push(SharpCandidate {
                id: m.id,
                name: m.name.clone(),
                pixels: w as u64 * h as u64,
                fps,
                motion: hist.filter(|h| !h.is_empty()).map_or(0.0, |h| h.iter().sum::<u32>() as f32 / h.len() as f32),
                recent_frames: hist.map_or(0, |h| h.iter().rev().take(2).sum()),
                sharp_ms: self.sharp_ms.get(&m.id).map(|(ms, _)| *ms),
            });
        }
        let recent: Vec<u8> = self.gpu_hist.iter().rev().take(30).copied().collect();
        let sending: u32 = self.streams.values().map(|s| s.send_kbps).sum();
        let ctx = SharpCtx {
            gpu_avg: (recent.len() >= 10).then(|| (recent.iter().map(|g| *g as u32).sum::<u32>() / recent.len() as u32) as u8),
            link_tight: self.link_limit.kbps(now).is_some_and(|k| sending as f64 >= k as f64 * 0.8),
        };
        (cands, ctx)
    }

    /// Once a second: moves Sharp between displays on Automatic when what
    /// Annex measures has clearly changed. True when streams must change.
    fn update_sharp_pick(&mut self) -> bool {
        if self.session.is_none() {
            return false;
        }
        let (cands, ctx) = self.sharp_candidates();
        let Some(new) = self.sharp_pick.update(&cands, &ctx, Instant::now()) else { return false };
        let name = new.and_then(|id| self.monitors.iter().find(|m| m.id == id)).map_or("none", |m| m.name.as_str());
        tracing::info!(sharp = name, why = self.sharp_pick.why().unwrap_or(""), "Automatic: Sharp moves");
        true
    }

    /// Every few seconds: what the advisor suggests from what was measured.
    fn update_advice(&mut self) {
        for log in self.step_log.values_mut() {
            while log.front().is_some_and(|(t, _)| t.elapsed() > ADVICE_WINDOW) {
                log.pop_front();
            }
        }
        self.step_log.retain(|_, l| !l.is_empty());
        let monitors = self
            .monitors
            .iter()
            .filter(|m| m.enabled)
            .map(|m| {
                let pick = self.cfg.picture(m.id);
                MonitorFacts {
                    id: m.id,
                    name: m.name.clone(),
                    mode_pref: m.pinned_mode,
                    running: self.streams.get(&m.id).filter(|s| s.live.load(Ordering::Relaxed)).map(|s| s.req.mode),
                    fps_pref: pick.fps,
                    resolution: pick.resolution,
                    native_h: m.native_h,
                    hidpi: pick.hidpi && matches!(m.source, SourcePref::Extend),
                    bitrate_pref_kbps: self.cfg.bitrate_kbps.get(&m.id.to_string()).copied(),
                    recent_steps: self.step_log.get(&m.id).map(|l| l.iter().map(|(_, s)| *s).collect()).unwrap_or_default(),
                }
            })
            .collect();
        let facts = Facts {
            monitors,
            link: self.st.link.clone(),
            link_limit_kbps: self.link_limit.kbps(Instant::now()),
            gpu_avg: (self.gpu_hist.len() >= 30)
                .then(|| (self.gpu_hist.iter().map(|g| *g as u32).sum::<u32>() / self.gpu_hist.len() as u32) as u8),
            power_saving: self.power_saving,
        };
        let advice: Vec<Advice> = if self.session.is_some() {
            advise(&facts).into_iter().filter(|a| !self.dismissed.contains(&a.key)).collect()
        } else {
            Vec::new()
        };
        if advice != self.st.advice {
            for a in advice.iter().filter(|a| !self.st.advice.iter().any(|b| b.key == a.key)) {
                tracing::info!(key = %a.key, "suggestion: {}", a.title);
            }
            self.st.advice = advice;
        }
    }

    /// The user's bitrate for a monitor, or `auto_kbps` when it has none.
    fn bitrate_for(&self, monitor_id: u64, auto_kbps: u32) -> u32 {
        self.cfg.bitrate_kbps.get(&monitor_id.to_string()).map_or(auto_kbps, |k| (*k).clamp(MIN_KBPS, MAX_KBPS))
    }

    fn free_stream_id(&self) -> u8 {
        (1..=250u8).find(|id| !self.streams.values().any(|s| s.stream_id == *id)).unwrap_or(1)
    }

    /// (Re)starts the backend stream and (re)configures the receiver.
    fn restart_stream(&mut self, monitor_id: u64) {
        let Some(session) = self.session.as_ref().map(|s| s.id) else { return };
        let cap = self.relief.get(&monitor_id).and_then(|r| r.fps_cap());
        let Some(s) = self.streams.get_mut(&monitor_id) else { return };
        self.stream_started = Some(Instant::now());
        let generation = s.generation.fetch_add(1, Ordering::AcqRel) + 1;
        s.live.store(false, Ordering::Release);
        s.configured = session;
        s.shown = false;
        s.behind_secs = 0;
        s.lag_secs = 0;
        s.lag_why = None;
        let sink = FrameSink {
            stream_id: s.stream_id,
            shared: self.sink.clone(),
            live: s.live.clone(),
            generation: s.generation.clone(),
            my_generation: generation,
        };
        self.sink.meters.lock().unwrap().insert(s.stream_id, StreamMeters::default());
        self.fec.set(s.stream_id, s.abr.fec_percent());
        let mut req = s.req.clone();
        req.bitrate_kbps = s.abr.bitrate_kbps();
        let cfg = StreamConfig {
            stream_id: s.stream_id,
            monitor_id,
            source: req.source.clone(),
            stream_w: req.width,
            stream_h: req.height,
            mode: req.mode,
            bitrate_kbps: req.bitrate_kbps,
            fec_percent: s.abr.fec_percent(),
        };
        tracing::info!(stream = s.stream_id, monitor = %req.monitor_name, w = req.width, h = req.height, mode = req.mode.as_str(), fps = req.fps, "starting stream");
        match self.backend.start_stream(&req, sink) {
            Ok(()) => {
                if let Some(cap) = cap.filter(|c| *c < req.fps) {
                    self.backend.set_frame_cap(req.stream_id, cap);
                }
                self.send(ControlMsg::StreamConfig(cfg))
            }
            Err(e) => {
                let id = s.stream_id;
                tracing::error!(stream = id, "backend could not start the stream: {e:#}");
                s.warning = Some(format!("Could not start this display: {e}"));
                self.backend.stop_stream(id);
                self.start_failed.push((monitor_id, format!("{e}")));
            }
        }
    }

    fn stop_stream(&mut self, monitor_id: u64) {
        self.relief.remove(&monitor_id);
        if let Some(s) = self.streams.remove(&monitor_id) {
            tracing::info!(stream = s.stream_id, monitor = %s.req.monitor_name, "stopping stream");
            s.live.store(false, Ordering::Release);
            s.generation.fetch_add(1, Ordering::AcqRel);
            self.backend.stop_stream(s.stream_id);
            self.send(ControlMsg::StreamStop { stream_id: s.stream_id });
            self.sink.meters.lock().unwrap().remove(&s.stream_id);
            self.last_cursor.remove(&s.stream_id);
        }
    }

    fn stop_all_streams(&mut self) {
        let ids: Vec<u64> = self.streams.keys().copied().collect();
        for id in ids {
            self.stop_stream(id);
        }
        self.grace_until = None;
    }

    // ----- cursor -------------------------------------------------------

    fn on_cursor(&mut self, c: CursorEvent) {
        match c {
            CursorEvent::Position { stream_id, x, y, visible, shape_id } => {
                let Some(s) = self.streams.values_mut().find(|s| s.stream_id == stream_id) else { return };
                s.cursor_seq = s.cursor_seq.wrapping_add(1);
                let pos = CursorPos { stream_id, visible, seq: s.cursor_seq, x, y, shape_id };
                let live = s.live.load(Ordering::Relaxed);
                self.last_cursor.insert(stream_id, pos);
                if live {
                    self.send_cursor(&pos);
                }
            }
            CursorEvent::Shape(shape) => {
                if let Some(i) = self.shapes.iter().position(|s| s.shape_id == shape.shape_id) {
                    self.shapes.remove(i);
                }
                if self.shapes.len() >= MAX_SHAPES {
                    self.shapes.pop_front();
                }
                self.shapes.push_back(shape.clone());
                self.send(ControlMsg::CursorShape(shape));
            }
        }
    }

    fn send_cursor(&self, pos: &CursorPos) {
        if let Some(s) = &self.session {
            let pkt = cursor::encode(pos, &s.cursor);
            let _ = self.transport.socket.send_to(&pkt, s.video);
        }
    }

    // ----- timers -------------------------------------------------------

    fn on_fast_tick(&mut self) {
        let mut changed = false;
        if let Some(b) = &mut self.browser {
            changed |= b.poll();
        }
        if self.session.is_none() && !self.connecting && self.cfg.paired.is_some() && Instant::now() >= self.next_connect {
            self.try_connect();
            changed = true;
        }
        if let Some(t) = self.grace_until
            && self.session.is_none()
            && Instant::now() >= t
        {
            tracing::info!("grace period over, unplugging displays");
            self.stop_all_streams();
            changed = true;
        }
        if changed {
            self.publish();
        }
    }

    fn try_connect(&mut self) {
        let Some(peer) = self.cfg.paired.clone() else { return };
        let targets = if let Some(a) = self.opts.manual_receiver {
            Targets::Manual(vec![(a, SocketAddr::new(a.ip(), self.opts.manual_video_port))])
        } else {
            match self.browser.as_ref().and_then(|b| b.find(&peer.id)) {
                Some(r) => Targets::Found(r),
                None => {
                    self.next_connect = Instant::now() + Duration::from_secs(1);
                    return;
                }
            }
        };
        self.connecting = true;
        let keys = self.cfg.keys.clone();
        let ev = self.ev_tx.clone();
        let name = peer.name.clone();
        let peer_id = peer.id.clone();
        std::thread::spawn(move || {
            let targets: Vec<(SocketAddr, SocketAddr)> = match targets {
                Targets::Manual(t) => t,
                Targets::Found(r) => candidate_ips(&r.addrs, &r.host)
                    .into_iter()
                    .map(|ip| (SocketAddr::new(ip, r.control_port), SocketAddr::new(ip, r.video_port)))
                    .collect(),
            };
            // Report the failure of the best address, not of the last fallback.
            let mut first: Option<String> = None;
            for (ctl, video) in targets {
                let mut s = match TcpStream::connect_timeout(&ctl, CONNECT_TIMEOUT) {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::debug!(%ctl, "connect failed: {e}");
                        first.get_or_insert_with(|| format!("PC not reachable at {}: {e}", ctl.ip()));
                        continue;
                    }
                };
                let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = s.set_nodelay(true);
                match noise::initiate(&mut s, &keys, &peer.public_key) {
                    Ok(hs) => {
                        let _ = ev.send(Ev::Connected { stream: s, hs: Box::new(hs), video, peer_id, name });
                        return;
                    }
                    Err(e) => {
                        let _ = ev.send(Ev::ConnectFailed(format!("The PC refused the connection ({e}). If it was reset, pair again.")));
                        return;
                    }
                }
            }
            let _ = ev.send(Ev::ConnectFailed(first.unwrap_or_else(|| "PC not reachable".into())));
        });
    }

    fn on_second(&mut self) {
        let mut meters = std::mem::take(&mut *self.sink.meters.lock().unwrap());
        let bytes = std::mem::take(&mut *self.send_meters.bytes.lock().unwrap());
        let mut report = Vec::new();
        let mut reassign = false;
        let mut samples = Vec::new();
        self.seconds += 1;
        let log_stats = self.seconds % 10 == 0;
        for s in self.streams.values_mut() {
            let m = meters.entry(s.stream_id).or_default();
            let encode = m.encode_ms.take();
            let pack = m.pack_ms.take();
            s.capture_ms = m.capture_ms.take().unwrap_or(0.0) as f32;
            s.pack_ms = pack.unwrap_or(0.0) as f32;
            s.send_kbps = (bytes.get(&s.stream_id).copied().unwrap_or(0) * 8 / 1000) as u32;
            s.fps_sent = m.sent as f32;
            s.encode_ms = encode.unwrap_or(0.0) as f32;
            samples.push((s.req.monitor_id, m.captured, s.req.mode, s.encode_ms));
            if log_stats {
                let rx = s.rx.as_ref();
                tracing::info!(
                    stream = s.stream_id,
                    mode = s.req.mode.as_str(),
                    fps = s.req.fps,
                    captured = m.captured,
                    sent = m.sent,
                    shown = rx.map(|r| r.frames_presented).unwrap_or(0),
                    pack_ms = format_args!("{:.1}", pack.unwrap_or(0.0)),
                    encode_ms = format_args!("{:.1}", s.encode_ms),
                    kbps = bytes.get(&s.stream_id).copied().unwrap_or(0) * 8 / 1000,
                    lost = rx.map(|r| r.packets_lost).unwrap_or(0),
                    e2e_ms = format_args!("{:.1}", rx.map(|r| r.e2e_ms).unwrap_or(-1.0)),
                    "stream stats"
                );
            }
            // Is this stream keeping up? The Mac's encoder skipping frames
            // or falling behind, or the PC piling frames up or decoding too
            // slowly, feed overload protection (relief.rs).
            let fps_now = self.relief.get(&s.req.monitor_id).and_then(|r| r.fps_cap()).map_or(s.req.fps, |c| c.min(s.req.fps));
            let live = s.live.load(Ordering::Relaxed);
            let skipping = m.captured >= 20 && m.sent * 10 < m.captured * 9;
            let slow = skipping || encode.unwrap_or(0.0) > slow_encode_ms(fps_now);
            let pc_slow = s.rx.as_ref().is_some_and(|r| {
                r.frames_presented > 0 && (r.queue_depth >= 4 || r.decode_ms as f64 > 1000.0 / fps_now.max(1) as f64)
            });
            if live && slow {
                s.behind_secs += 1;
                if s.behind_secs == SLOW_SECS {
                    tracing::warn!(stream = s.stream_id, fps = fps_now, mode = s.req.mode.as_str(), encode_ms = s.encode_ms, captured = m.captured, sent = m.sent, "encoder can't keep up");
                }
            } else {
                s.behind_secs = 0;
            }
            if live && (slow || pc_slow) {
                s.lag_secs += 1;
                s.lag_why = Some(if slow { "the Mac's encoder can't keep up" } else { "the PC can't keep up" });
                if s.lag_secs == SLOW_SECS && pc_slow && !slow {
                    let r = s.rx.as_ref();
                    tracing::warn!(stream = s.stream_id, fps = fps_now, decode_ms = r.map(|r| r.decode_ms), queue = r.map(|r| r.queue_depth), "PC can't keep up");
                }
            } else {
                s.lag_secs = 0;
                s.lag_why = None;
            }
            report.push(SenderStreamStats {
                stream_id: s.stream_id,
                fps_captured: m.captured as f32,
                fps_sent: m.sent as f32,
                pack_ms: pack.unwrap_or(0.0) as f32,
                encode_ms: s.encode_ms,
                send_ms: 0.0,
                bitrate_kbps: (bytes.get(&s.stream_id).copied().unwrap_or(0) * 8 / 1000) as u32,
                fec_percent: s.abr.fec_percent(),
                mode: Some(s.req.mode),
                // The PC shows this as "lowered by the Mac": Auto's budget,
                // or overload protection.
                downgraded: s.downgraded || self.relief.get(&s.req.monitor_id).is_some_and(|r| r.steps().next().is_some()),
            });
        }
        // Keep the meters for live streams (the sinks write into them).
        {
            let mut live = self.sink.meters.lock().unwrap();
            for s in self.streams.values() {
                live.entry(s.stream_id).or_default();
            }
        }
        if !report.is_empty() {
            self.send(ControlMsg::SenderStats(report));
        }
        // Our own round trip to the PC (the PC answers pings as we answer its).
        if self.session.is_some() {
            self.send(ControlMsg::ClockPing { t1: us_since(self.sink.epoch, Instant::now()) });
        }
        // Repeat the cursor position so a lost packet doesn't leave it stale.
        let positions: Vec<CursorPos> = self.last_cursor.values().copied().collect();
        for mut p in positions {
            if let Some(s) = self.streams.values_mut().find(|s| s.stream_id == p.stream_id)
                && s.live.load(Ordering::Relaxed)
            {
                s.cursor_seq = s.cursor_seq.wrapping_add(1);
                p.seq = s.cursor_seq;
                self.send_cursor(&p);
            }
        }
        if self.seconds.is_multiple_of(5) {
            self.check_heat();
            reassign |= self.check_power();
            self.update_advice();
        }
        reassign |= self.manage_load();
        self.note_motion(&samples);
        self.share_link();
        reassign |= self.update_sharp_pick();
        self.check_trials();
        if reassign {
            self.reconcile();
        } else {
            self.publish();
        }
    }
}

/// What a stream shows and at which size.
struct Picture {
    width: u32,
    height: u32,
    source: StreamSource,
    match_mirror: bool,
    note: Option<String>,
}

/// Where to connect: a typed-in address, or a PC found over mDNS.
enum Targets {
    Manual(Vec<(SocketAddr, SocketAddr)>),
    Found(DiscoveredReceiver),
}

/// Addresses to try for a PC found over mDNS, best first. Runs off the engine
/// thread because it may block on the system resolver.
///
/// The receiver listens on IPv4 only. mDNS answers can arrive piecemeal, so a
/// PC may be known by its IPv6 addresses alone for a while; asking the system
/// resolver for its host name fills in the IPv4 address. Real LAN addresses
/// go before the 169.254.x.x addresses of the PC's unconnected adapters.
fn candidate_ips(addrs: &[IpAddr], host: &str) -> Vec<IpAddr> {
    let mut ips: Vec<IpAddr> = addrs.iter().copied().filter(IpAddr::is_ipv4).collect();
    let routable = |ip: &IpAddr| matches!(ip, IpAddr::V4(v4) if !v4.is_link_local());
    if !ips.iter().any(routable)
        && let Ok(resolved) = (host.trim_end_matches('.'), 0).to_socket_addrs()
    {
        for ip in resolved.map(|a| a.ip()) {
            if ip.is_ipv4() && is_lan_addr(ip) && !ips.contains(&ip) {
                ips.push(ip);
            }
        }
    }
    ips.sort_by_key(|ip| !routable(ip));
    ips
}

fn same_picture(a: &StreamRequest, b: &StreamRequest) -> bool {
    a.source == b.source
        && a.match_mirror == b.match_mirror
        && a.width == b.width
        && a.height == b.height
        && a.mode == b.mode
        && a.slot == b.slot
        && a.hidpi == b.hidpi
        && a.fps == b.fps
}

fn describe(p: PictureSetting) -> String {
    let res = match p.resolution {
        ResolutionPref::P1080 => "1080p",
        ResolutionPref::Native => "native resolution",
    };
    let fps = if p.fps == AUTO_FPS { "Auto frame rate".to_string() } else { format!("{} fps", p.fps) };
    format!("{res} at {fps} with HiDPI {}", if p.hidpi { "on" } else { "off" })
}

/// Where a stream's cursor update count starts: the clock in milliseconds.
/// The PC drops updates numbered at or below the last it saw for that
/// monitor, and older PC apps keep that count across a Mac restart; a count
/// that restarted at 0 left the cursor hidden. Ms since the epoch always
/// starts past an earlier run's count, which grows far slower (~125 a second).
fn cursor_seq_start() -> u32 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u32)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}
