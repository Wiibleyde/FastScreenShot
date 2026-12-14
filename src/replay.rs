//! Replay buffer: the last N seconds of play on the game's monitor, kept
//! encoded in RAM. Recording runs only while a fullscreen (or borderless
//! fullscreen) window is in the foreground.
//!
//! Threads, only while the replay is enabled:
//! - video: Desktop Duplication → GPU colour conversion (BGRA → NV12) → hardware
//!   H.264/HEVC encoder. Pixels never reach the CPU. Outside games it holds
//!   no GPU object and just checks the foreground window 5 times a second.
//! - audio (optional): WASAPI → AAC, see `audio.rs`.
//!
//! Both push compressed packets into rings pruned by time. Saving clones the
//! packet `Arc`s and remuxes them to MP4 without re-encoding (`mux.rs`).

use std::collections::VecDeque;
use std::error::Error;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL};
use windows::Win32::UI::WindowsAndMessaging::{GWL_STYLE, GetClassNameW, GetForegroundWindow, GetWindowLongW, GetWindowRect, IsZoomed, WS_CAPTION};
use windows::core::Interface;

use crate::capture::{self, Shot};
use crate::encoder::VideoEncoder;
use crate::settings::{Audio, Codec, Settings};

/// Nominal frame rate: sets the encoder's bits per frame.
pub const FPS: u32 = 60;
/// Frames are captured as the game presents them, at most this many per second.
pub const MAX_FPS: u32 = 120;
/// Media Foundation time unit: 100 ns.
pub const HNS: i64 = 10_000_000;
pub const FRAME_DURATION: i64 = HNS / FPS as i64;
/// Shortest gap between two captures.
const MIN_INTERVAL: i64 = HNS / MAX_FPS as i64;
/// Longest wait for the game's next frame: bounds the delay of the foreground
/// check, encoder events and screenshot requests.
const PRESENT_WAIT_MS: u32 = 50;
/// Bounds how far before the requested start a clip may begin.
const KEYFRAME_EVERY: i64 = 2 * HNS;
/// How long the game must stay out of the foreground before the replay
/// pauses. A shorter focus blip only freezes the picture: cutting it out of
/// game time would make the clip jump.
const AWAY_GRACE: i64 = HNS;

/// One compressed access unit (video frame or AAC frame).
#[derive(Clone)]
pub struct Packet {
    pub time: i64,
    pub duration: i64,
    pub key: bool,
    pub data: Arc<[u8]>,
}

/// Packets to write, with their media types serialized by `MFGetAttributesAsBlob`.
pub struct Clip {
    pub video_type: Vec<u8>,
    pub video: Vec<Packet>,
    pub audio_type: Vec<u8>,
    pub audio: Vec<Packet>,
    /// Moment of the save: a static screen keeps showing the last frame until then.
    pub end: i64,
}

#[derive(Default)]
struct Track {
    media_type: Vec<u8>,
    size: (u32, u32),
    packets: VecDeque<Packet>,
}

/// Replay timestamps run on "game time": the QPC clock minus every moment
/// spent outside a game, so the buffer holds the last N seconds of play and
/// the clips have no frozen stretch where the player was on the desktop.
struct Clock {
    paused_since: Option<i64>,
    paused_total: i64,
}

pub struct Shared {
    stop: AtomicBool,
    /// Replay length in 100 ns units.
    window: AtomicI64,
    clock: Mutex<Clock>,
    video: Mutex<Track>,
    audio: Mutex<Track>,
}

impl Shared {
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// A fullscreen game is in the foreground: video and sound are recorded.
    pub fn recording(&self) -> bool {
        self.clock.lock().unwrap().paused_since.is_none()
    }

    fn pause(&self) {
        self.pause_from(now_hns());
    }

    /// Pauses as of `since` (QPC, 100 ns), possibly in the past: the sound
    /// recorded after it is dropped, as no frame was captured after it.
    fn pause_from(&self, since: i64) {
        let mut clock = self.clock.lock().unwrap();
        if clock.paused_since.is_some() {
            return;
        }
        clock.paused_since = Some(since);
        let cut = since - clock.paused_total;
        let mut audio = self.audio.lock().unwrap();
        while audio.packets.back().is_some_and(|p| p.time >= cut) {
            audio.packets.pop_back();
        }
    }

    fn resume(&self) {
        let mut clock = self.clock.lock().unwrap();
        if let Some(since) = clock.paused_since.take() {
            clock.paused_total += now_hns() - since;
        }
    }

    /// Time spent outside games so far: changes on every pause.
    pub fn paused_total(&self) -> i64 {
        self.clock.lock().unwrap().paused_total
    }

    /// How long the current pause has lasted, if any.
    pub fn paused_for(&self) -> Option<i64> {
        self.clock.lock().unwrap().paused_since.map(|since| now_hns() - since)
    }

    /// Game time of a QPC instant (100 ns) taken while recording.
    pub fn game_time(&self, qpc: i64) -> i64 {
        qpc - self.clock.lock().unwrap().paused_total
    }

    fn game_now(&self) -> i64 {
        let clock = self.clock.lock().unwrap();
        clock.paused_since.unwrap_or_else(now_hns) - clock.paused_total
    }

    /// End of the newest sound packet, where a reopened audio stream resumes.
    pub fn audio_end(&self) -> Option<i64> {
        self.audio.lock().unwrap().packets.back().map(|p| p.time + p.duration)
    }

    /// A new encoder starts with a keyframe, so its packets can follow the
    /// previous ones unless the picture size changed.
    fn begin_video(&self, size: (u32, u32)) {
        let mut video = self.video.lock().unwrap();
        if video.size != size {
            video.size = size;
            video.packets.clear();
        }
    }

    pub fn set_video_type(&self, blob: Vec<u8>) {
        self.video.lock().unwrap().media_type = blob;
    }

    pub fn set_audio_type(&self, blob: Vec<u8>) {
        self.audio.lock().unwrap().media_type = blob;
    }

    /// Keeps whole GOPs: drops everything before the newest keyframe that is
    /// still at least `window` old.
    pub fn push_video(&self, packet: Packet) {
        let window = self.window.load(Ordering::Relaxed);
        let mut video = self.video.lock().unwrap();
        if video.packets.is_empty() && !packet.key {
            return;
        }
        let cutoff = packet.time - window;
        video.packets.push_back(packet);
        while let Some(next_key) = video.packets.iter().skip(1).position(|p| p.key).map(|i| i + 1) {
            if video.packets[next_key].time > cutoff {
                break;
            }
            video.packets.drain(..next_key);
        }
    }

    pub fn push_audio(&self, packet: Packet) {
        let cutoff = packet.time - self.window.load(Ordering::Relaxed) - 2 * KEYFRAME_EVERY;
        let clock = self.clock.lock().unwrap();
        let mut audio = self.audio.lock().unwrap();
        // Sound encoded after the start of a pause.
        if clock.paused_since.is_some_and(|since| packet.time >= since - clock.paused_total) {
            return;
        }
        drop(clock);
        // A stream reopened after a pause may overlap the previous one by a few ms.
        if audio.packets.back().is_some_and(|last| packet.time < last.time + last.duration) {
            return;
        }
        audio.packets.push_back(packet);
        while audio.packets.front().is_some_and(|p| p.time < cutoff) {
            audio.packets.pop_front();
        }
    }

    /// The last `window` of game time, starting on a keyframe, plus the audio it spans.
    fn clip(&self) -> Option<Clip> {
        let window = self.window.load(Ordering::Relaxed);
        let video = self.video.lock().unwrap();
        let last = video.packets.back()?;
        if video.media_type.is_empty() {
            return None;
        }
        let end = self.game_now().max(last.time + last.duration);
        let cutoff = end - window;
        let start = video.packets.iter().rposition(|p| p.key && p.time <= cutoff).unwrap_or(0);
        let packets: Vec<Packet> = video.packets.range(start..).cloned().collect();
        let video_type = video.media_type.clone();
        drop(video);

        let begin = packets[0].time;
        let audio = self.audio.lock().unwrap();
        Some(Clip {
            video_type,
            video: packets,
            audio_type: audio.media_type.clone(),
            audio: audio.packets.iter().filter(|p| p.time >= begin && p.time < end).cloned().collect(),
            end,
        })
    }
}

struct ShotRequest {
    monitor: isize,
    rect: RECT,
    reply: mpsc::SyncSender<Option<Shot>>,
}

struct Worker {
    shared: Arc<Shared>,
    requests: mpsc::Sender<ShotRequest>,
    threads: Vec<JoinHandle<()>>,
    codec: Codec,
    audio: Audio,
}

/// Owns the replay threads; lives on the capture thread.
#[derive(Default)]
pub struct Recorder {
    worker: Option<Worker>,
}

impl Recorder {
    pub fn apply(&mut self, settings: &Settings) {
        let window = settings.replay_seconds as i64 * HNS;
        if let Some(worker) = &self.worker
            && settings.replay_seconds != 0
            && worker.codec == settings.codec
            && worker.audio == settings.audio
        {
            worker.shared.window.store(window, Ordering::Relaxed);
            return;
        }
        self.stop();
        if settings.replay_seconds == 0 {
            return;
        }

        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            window: AtomicI64::new(window),
            clock: Mutex::new(Clock { paused_since: Some(now_hns()), paused_total: 0 }),
            video: Mutex::default(),
            audio: Mutex::default(),
        });
        let (requests, rx) = mpsc::channel();
        let mut threads = Vec::new();
        let (video_shared, codec) = (shared.clone(), settings.codec);
        threads.push(thread::spawn(move || video_thread(&video_shared, codec, &rx)));
        if settings.audio != Audio::None {
            let (audio_shared, source) = (shared.clone(), settings.audio.clone());
            threads.push(thread::spawn(move || crate::audio::record(&source, &audio_shared)));
        }
        self.worker = Some(Worker { shared, requests, threads, codec: settings.codec, audio: settings.audio.clone() });
    }

    pub fn running(&self) -> bool {
        self.worker.is_some()
    }

    /// The latest recorded frame, when the replay records `monitor`.
    pub fn screenshot(&self, monitor: HMONITOR, rect: RECT) -> Option<Shot> {
        let worker = self.worker.as_ref()?;
        let (reply, answer) = mpsc::sync_channel(1);
        worker.requests.send(ShotRequest { monitor: monitor.0 as isize, rect, reply }).ok()?;
        answer.recv_timeout(Duration::from_secs(1)).ok().flatten()
    }

    pub fn clip(&self) -> Option<Clip> {
        self.worker.as_ref()?.shared.clip()
    }

    fn stop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.shared.stop.store(true, Ordering::Relaxed);
            drop(worker.requests);
            for thread in worker.threads {
                let _ = thread.join();
            }
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.stop();
    }
}

/// QueryPerformanceCounter in 100 ns units: the clock of WASAPI timestamps.
pub fn now_hns() -> i64 {
    let mut counter = 0;
    let _ = unsafe { QueryPerformanceCounter(&mut counter) };
    qpc_to_hns(counter)
}

/// QPC ticks to 100 ns units.
fn qpc_to_hns(counter: i64) -> i64 {
    static FREQUENCY: LazyLock<i64> = LazyLock::new(|| {
        let mut frequency = 0;
        let _ = unsafe { QueryPerformanceFrequency(&mut frequency) };
        frequency
    });
    (counter as i128 * HNS as i128 / *FREQUENCY as i128) as i64
}

enum Exit {
    Stop,
    /// No game for a while, or the game is on another monitor.
    Reopen,
}

/// How often the foreground window is checked.
const GAME_CHECK: Duration = Duration::from_millis(100);
/// GPU objects kept after leaving the game, so a quick alt-tab back resumes
/// instantly; after that they are released.
const KEEP_ALIVE: Duration = Duration::from_secs(30);

fn video_thread(shared: &Shared, codec: Codec, requests: &Receiver<ShotRequest>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        // Keeps the frame cadence steady while a game saturates the CPU; the
        // work per frame is a few GPU commands.
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
    let mut backoff = Duration::from_millis(250);
    while !shared.stopped() {
        // Outside games nothing is captured and no GPU object exists.
        let Some(monitor) = fullscreen_monitor() else {
            idle(shared, requests, GAME_CHECK * 2);
            continue;
        };
        let exit = match Pipeline::new(monitor, codec) {
            Ok(mut pipeline) => {
                backoff = Duration::from_millis(250);
                pipeline.run(shared, requests)
            }
            // No hardware encoder, secure desktop...: retry less and less often.
            Err(e) => {
                backoff = (backoff * 2).min(Duration::from_secs(30));
                Err(e)
            }
        };
        shared.pause();
        match exit {
            Ok(Exit::Stop) => return,
            Ok(Exit::Reopen) => {}
            // Mode change, secure desktop (UAC, lock screen), driver reset...
            Err(_) => idle(shared, requests, backoff),
        }
    }
}

/// Waits without leaving screenshot requests hanging.
fn idle(shared: &Shared, requests: &Receiver<ShotRequest>, duration: Duration) {
    let deadline = Instant::now() + duration;
    while !shared.stopped() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        match requests.recv_timeout(left.min(Duration::from_millis(50))) {
            Ok(request) => {
                let _ = request.reply.send(None);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Monitor entirely covered by the foreground window: a game in fullscreen or
/// borderless fullscreen. Not the desktop, nor a maximized ordinary window
/// (which also covers the monitor when the taskbar auto-hides).
fn fullscreen_monitor() -> Option<HMONITOR> {
    unsafe {
        let window = GetForegroundWindow();
        if window.is_invalid() {
            return None;
        }
        let mut class = [0u16; 16];
        let len = GetClassNameW(window, &mut class) as usize;
        if [&b"Progman"[..], b"WorkerW"].iter().any(|desktop| class[..len].iter().copied().eq(desktop.iter().map(|&b| u16::from(b)))) {
            return None;
        }
        let style = GetWindowLongW(window, GWL_STYLE) as u32;
        if IsZoomed(window).as_bool() && style & WS_CAPTION.0 == WS_CAPTION.0 {
            return None;
        }
        let mut rect = RECT::default();
        GetWindowRect(window, &mut rect).ok()?;
        let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let screen = info.rcMonitor;
        (rect.left <= screen.left && rect.top <= screen.top && rect.right >= screen.right && rect.bottom >= screen.bottom).then_some(monitor)
    }
}

/// Number of NV12 textures handed to the encoder in rotation.
const POOL: usize = 8;

struct Pipeline {
    // Dropped first: it may still reference the pool textures.
    encoder: VideoEncoder,
    pool: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    input_view: ID3D11VideoProcessorInputView,
    processor: ID3D11VideoProcessor,
    video_context: ID3D11VideoContext,
    latest: ID3D11Texture2D,
    has_frame: bool,
    dirty: bool,
    /// QPC time (100 ns) at which the game presented `latest`.
    present: i64,
    duplication: IDXGIOutputDuplication,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    desc: DXGI_OUTPUT_DESC,
    monitor: HMONITOR,
    size: (u32, u32),
}

impl Pipeline {
    fn new(monitor: HMONITOR, codec: Codec) -> Result<Self, Box<dyn Error>> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let (adapter, output, desc) = capture::find_output(&factory, monitor)?;
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device = device.ok_or("no D3D11 device")?;
            let context = context.ok_or("no D3D11 context")?;
            // The encoder uses the device from its own threads.
            let _ = device.cast::<ID3D10Multithread>()?.SetMultithreadProtected(true);

            let duplication = output.cast::<IDXGIOutput1>()?.DuplicateOutput(&device)?;
            let mode = duplication.GetDesc().ModeDesc;
            // NV12 needs even dimensions; an odd last row/column is cropped.
            let size = (mode.Width & !1, mode.Height & !1);
            let latest = texture(&device, mode.Width, mode.Height, DXGI_FORMAT_B8G8R8A8_UNORM)?;

            let video_device: ID3D11VideoDevice = device.cast()?;
            let video_context: ID3D11VideoContext = context.cast()?;
            let rate = DXGI_RATIONAL { Numerator: MAX_FPS, Denominator: 1 };
            let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: size.0,
                InputHeight: size.1,
                OutputFrameRate: rate,
                OutputWidth: size.0,
                OutputHeight: size.1,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            let enumerator = video_device.CreateVideoProcessorEnumerator(&content)?;
            let processor = video_device.CreateVideoProcessor(&enumerator, 0)?;
            let mut input_view = None;
            let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
            };
            video_device.CreateVideoProcessorInputView(&latest, &enumerator, &input_desc, Some(&mut input_view))?;
            let input_view = input_view.ok_or("no video processor input view")?;

            // Full-range RGB in, BT.709 limited-range YUV out (matches the
            // colour tags set on the encoder).
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 });
            video_context.VideoProcessorSetOutputColorSpace(&processor, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 2 | 1 << 4 });
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            let source = RECT { left: 0, top: 0, right: size.0 as i32, bottom: size.1 as i32 };
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&source));

            let output_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            };
            let mut pool = Vec::with_capacity(POOL);
            for _ in 0..POOL {
                let nv12 = texture(&device, size.0, size.1, DXGI_FORMAT_NV12)?;
                let mut view = None;
                video_device.CreateVideoProcessorOutputView(&nv12, &enumerator, &output_desc, Some(&mut view))?;
                pool.push((nv12, view.ok_or("no video processor output view")?));
            }

            let encoder = match VideoEncoder::new(&adapter, &device, codec, size, POOL) {
                Err(_) if codec == Codec::Hevc => VideoEncoder::new(&adapter, &device, Codec::H264, size, POOL)?,
                result => result?,
            };

            Ok(Self {
                encoder,
                pool,
                input_view,
                processor,
                video_context,
                latest,
                has_frame: false,
                dirty: false,
                present: 0,
                duplication,
                device,
                context,
                desc,
                monitor,
                size,
            })
        }
    }

    fn run(&mut self, shared: &Shared, requests: &Receiver<ShotRequest>) -> Result<Exit, Box<dyn Error>> {
        shared.begin_video(self.size);
        let mut last_key = i64::MIN;
        let mut last_time = i64::MIN;
        let mut next_capture = now_hns();
        let mut next_game_check = next_capture;
        // QPC instant the game left the foreground.
        let mut away_since: Option<i64> = None;
        loop {
            if shared.stopped() {
                return Ok(Exit::Stop);
            }
            let now = now_hns();
            if now >= next_game_check {
                next_game_check = now + GAME_CHECK.as_nanos() as i64 / 100;
                match fullscreen_monitor() {
                    Some(monitor) if monitor == self.monitor => {
                        away_since = None;
                        shared.resume();
                    }
                    Some(_) => return Ok(Exit::Reopen),
                    None => {
                        let since = *away_since.get_or_insert(now);
                        if now - since >= AWAY_GRACE {
                            shared.pause_from(since);
                        }
                    }
                }
            }

            if let Some(since) = away_since {
                // Out of the game: record nothing, only deliver what the
                // encoder still holds.
                if now - since >= KEEP_ALIVE.as_nanos() as i64 / 100 {
                    return Ok(Exit::Reopen);
                }
                self.encoder.poll(shared)?;
                match requests.recv_timeout(GAME_CHECK) {
                    Ok(request) => self.serve(request),
                    Err(RecvTimeoutError::Disconnected) => return Ok(Exit::Stop),
                    Err(RecvTimeoutError::Timeout) => {}
                }
                continue;
            }

            // At most MAX_FPS captures per second: a faster game is sampled,
            // its newest frame taken once the interval is over. A frame still
            // waiting for the encoder skips the wait.
            let wait = if self.dirty { 0 } else { (next_capture - now).max(0) };
            match requests.recv_timeout(Duration::from_nanos(wait as u64 * 100)) {
                Ok(request) => {
                    self.serve(request);
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return Ok(Exit::Stop),
                Err(RecvTimeoutError::Timeout) => {}
            }

            // Woken by the game's next present; only polled briefly while a
            // frame waits for the encoder.
            if self.grab(if self.dirty { 1 } else { PRESENT_WAIT_MS })? {
                next_capture = now_hns() + MIN_INTERVAL;
            }
            self.encoder.poll(shared)?;
            // Nothing changed on screen: nothing to encode. The previous frame
            // simply lasts longer in the file (variable frame rate).
            if self.dirty && self.encoder.ready() {
                // Stamped when the game showed it, not when it was picked up,
                // so motion keeps its real pace. A frame presented during a
                // pause would land before the previous one.
                let time = shared.game_time(self.present).max(last_time.saturating_add(MIN_INTERVAL));
                let key = time - last_key.max(self.encoder.last_key()) >= KEYFRAME_EVERY;
                self.encode(time, key)?;
                last_time = time;
                if key {
                    last_key = time;
                }
            }
        }
    }

    fn serve(&mut self, request: ShotRequest) {
        let shot = if request.monitor == self.monitor.0 as isize { self.screenshot(request.rect) } else { None };
        let _ = request.reply.send(shot);
    }

    /// Copies the newest desktop image into `latest`; false if the screen did
    /// not change within `timeout_ms`.
    fn grab(&mut self, timeout_ms: u32) -> Result<bool, Box<dyn Error>> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            match self.duplication.AcquireNextFrame(timeout_ms, &mut info, &mut resource) {
                Ok(()) => {
                    // LastPresentTime == 0: only the mouse pointer moved.
                    let changed = info.LastPresentTime != 0 || !self.has_frame;
                    if changed {
                        let frame: ID3D11Texture2D = resource.ok_or("no desktop frame")?.cast()?;
                        self.context.CopyResource(&self.latest, &frame);
                        self.has_frame = true;
                        self.dirty = true;
                        // Only a mouse move can leave it at 0 on the first frame.
                        self.present = if info.LastPresentTime != 0 { qpc_to_hns(info.LastPresentTime) } else { now_hns() };
                    }
                    self.duplication.ReleaseFrame()?;
                    Ok(changed)
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => Ok(false),
                Err(e) => Err(e.into()),
            }
        }
    }

    fn encode(&mut self, time: i64, key: bool) -> Result<(), Box<dyn Error>> {
        let (texture, view) = &self.pool[self.encoder.slot()];
        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(self.input_view.clone())),
            ..Default::default()
        };
        let blit = unsafe { self.video_context.VideoProcessorBlt(&self.processor, view, 0, std::slice::from_ref(&stream)) };
        drop(ManuallyDrop::into_inner(stream.pInputSurface));
        blit?;
        self.encoder.encode(texture, time, key)?;
        self.dirty = false;
        Ok(())
    }

    fn screenshot(&mut self, rect: RECT) -> Option<Shot> {
        self.grab(0).ok()?;
        if !self.has_frame {
            return None;
        }
        let region = capture::crop(&self.desc, rect);
        let staging = capture::staging_texture(&self.device, region.right - region.left, region.bottom - region.top).ok()?;
        unsafe { self.context.CopySubresourceRegion(&staging, 0, 0, 0, 0, &self.latest, 0, Some(&region)) };
        capture::read_staging(&self.context, &staging, region.right - region.left, region.bottom - region.top).ok()
    }
}

fn texture(device: &ID3D11Device, width: u32, height: u32, format: DXGI_FORMAT) -> Result<ID3D11Texture2D, Box<dyn Error>> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
    Ok(texture.ok_or("no texture")?)
}
