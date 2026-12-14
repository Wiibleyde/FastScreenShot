//! Replay sound: one WASAPI endpoint, resampled by Windows to 48 kHz stereo
//! 16-bit and encoded to AAC. Output endpoints are captured in loopback.

use std::error::Error;
use std::thread;
use std::time::Duration;

use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, STGM_READ};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL};
use windows::core::{Interface, PCWSTR};

use crate::encoder::{AAC_FRAME, AAC_FRAME_DURATION, AUDIO_CHANNELS, AUDIO_RATE, AacEncoder};
use crate::replay::{HNS, Packet, Shared, now_hns};
use crate::settings::Audio;

const FRAME_BYTES: usize = AUDIO_CHANNELS as usize * 2;
/// Timestamp mismatch tolerated before inserting or dropping samples.
const SLACK: i64 = HNS / 50;
/// The stream stays open this long outside games, so that coming back does
/// not wait for the device (that wait was a hole in the sound).
const KEEP_ALIVE: i64 = 30 * HNS;

pub struct Device {
    pub id: String,
    pub name: String,
    pub output: bool,
}

/// Active endpoints, outputs first.
pub fn devices() -> Vec<Device> {
    unsafe {
        let list = || -> windows::core::Result<Vec<Device>> {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let collection = enumerator.EnumAudioEndpoints(eAll, DEVICE_STATE_ACTIVE)?;
            let mut devices = Vec::new();
            for i in 0..collection.GetCount()? {
                let device = collection.Item(i)?;
                let name = device.OpenPropertyStore(STGM_READ)?.GetValue(&PKEY_Device_FriendlyName)?.to_string();
                devices.push(Device { id: device_id(&device)?, name, output: is_output(&device)? });
            }
            devices.sort_by_key(|d| !d.output);
            Ok(devices)
        };
        list().unwrap_or_default()
    }
}

unsafe fn device_id(device: &IMMDevice) -> windows::core::Result<String> {
    unsafe {
        let raw = device.GetId()?;
        let id = String::from_utf16_lossy(raw.as_wide());
        CoTaskMemFree(Some(raw.0 as *const _));
        Ok(id)
    }
}

unsafe fn is_output(device: &IMMDevice) -> windows::core::Result<bool> {
    unsafe { Ok(device.cast::<IMMEndpoint>()?.GetDataFlow()? == eRender) }
}

/// Audio thread body: records until the replay stops, reopening the device
/// when it disappears or, for the default output, when the default changes.
pub fn record(source: &Audio, shared: &Shared) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
    while !shared.stopped() {
        // Sound is recorded only while a game is in the foreground.
        if !shared.recording() {
            thread::sleep(Duration::from_millis(100));
            continue;
        }
        if session(source, shared).is_err() {
            // Unplugged or busy: try again later.
            for _ in 0..20 {
                if shared.stopped() {
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

/// Continuous PCM timeline starting at `start` (QPC, 100 ns).
struct Timeline {
    start: i64,
    /// Frames already handed to the encoder.
    encoded: i64,
    pending: Vec<u8>,
    aac_frames: i64,
}

impl Timeline {
    fn end(&self) -> i64 {
        self.start + (self.encoded + (self.pending.len() / FRAME_BYTES) as i64) * HNS / AUDIO_RATE as i64
    }

    /// Restarts right after the newest packet kept by the replay.
    fn resume(&mut self, start: i64) {
        self.start = start;
        self.encoded = 0;
        self.pending.clear();
        self.aac_frames = 0;
    }

    fn silence(&mut self, duration: i64) {
        let frames = (duration * AUDIO_RATE as i64 / HNS) as usize;
        self.pending.resize(self.pending.len() + frames * FRAME_BYTES, 0);
    }
}

fn session(source: &Audio, shared: &Shared) -> Result<(), Box<dyn Error>> {
    unsafe {
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = match source {
            Audio::Device(id) => {
                let id: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
                enumerator.GetDevice(PCWSTR(id.as_ptr()))?
            }
            _ => enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?,
        };
        let id = device_id(&device)?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: AUDIO_CHANNELS as u16,
            nSamplesPerSec: AUDIO_RATE,
            nAvgBytesPerSec: AUDIO_RATE * FRAME_BYTES as u32,
            nBlockAlign: FRAME_BYTES as u16,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        // Windows converts from the device mix format, so the encoder always
        // gets the same PCM layout.
        let mut flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if is_output(&device)? {
            flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
        }
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, HNS / 5, 0, &format, None)?;
        let capture: IAudioCaptureClient = client.GetService()?;
        let (mut encoder, media_type) = AacEncoder::new()?;
        shared.set_audio_type(media_type);
        client.Start()?;

        // Continue right after the previous stream (closed by a pause) so the
        // sound has no hole; a long device outage simply starts afresh.
        let now = shared.game_time(now_hns());
        let start = shared.audio_end().filter(|&end| (now - end).abs() < 10 * HNS).unwrap_or(now);
        let mut timeline = Timeline { start, encoded: 0, pending: Vec::new(), aac_frames: 0 };
        let mut next_default_check = now_hns() + 2 * HNS;
        let mut paused_total = shared.paused_total();
        let result = loop {
            thread::sleep(Duration::from_millis(40));
            if shared.stopped() {
                break Ok(());
            }
            if !shared.recording() {
                if let Err(e) = discard(&capture) {
                    break Err(e);
                }
                if shared.paused_for().is_some_and(|d| d >= KEEP_ALIVE) {
                    break Ok(());
                }
                continue;
            }
            if shared.paused_total() != paused_total {
                paused_total = shared.paused_total();
                timeline.resume(shared.audio_end().unwrap_or_else(|| shared.game_time(now_hns())));
            }
            if let Err(e) = drain(&capture, shared, &mut timeline) {
                break Err(e);
            }
            // A loopback stream delivers nothing while the PC is silent: fill
            // the gap so sound stays in sync with the video.
            let now = now_hns();
            let behind = shared.game_time(now) - HNS / 5 - timeline.end();
            if behind > 0 {
                timeline.silence(behind);
            }
            if !timeline.pending.is_empty() {
                let (start, aac_frames) = (timeline.start, &mut timeline.aac_frames);
                let pcm_time = start + timeline.encoded * HNS / AUDIO_RATE as i64;
                let encoded = encoder.encode(&timeline.pending, pcm_time, |data| {
                    let time = start + *aac_frames * AAC_FRAME * HNS / AUDIO_RATE as i64;
                    *aac_frames += 1;
                    shared.push_audio(Packet { time, duration: AAC_FRAME_DURATION, key: true, data });
                });
                if let Err(e) = encoded {
                    break Err(e);
                }
                timeline.encoded += (timeline.pending.len() / FRAME_BYTES) as i64;
                timeline.pending.clear();
            }
            if matches!(source, Audio::DefaultOutput) && now >= next_default_check {
                next_default_check = now + 2 * HNS;
                let current = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).and_then(|d| device_id(&d));
                if current.is_ok_and(|current| current != id) {
                    break Ok(());
                }
            }
        };
        let _ = client.Stop();
        result
    }
}

/// Drops what was captured outside games.
unsafe fn discard(capture: &IAudioCaptureClient) -> Result<(), Box<dyn Error>> {
    unsafe {
        while capture.GetNextPacketSize()? > 0 {
            let mut data = std::ptr::null_mut();
            let mut frames = 0;
            let mut flags = 0;
            capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
            capture.ReleaseBuffer(frames)?;
        }
        Ok(())
    }
}

/// Moves every captured packet into `timeline`, aligned on its timestamp.
unsafe fn drain(capture: &IAudioCaptureClient, shared: &Shared, timeline: &mut Timeline) -> Result<(), Box<dyn Error>> {
    unsafe {
        while capture.GetNextPacketSize()? > 0 {
            let mut data = std::ptr::null_mut();
            let mut frames = 0;
            let mut flags = 0;
            let mut qpc = 0;
            capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
            let at = shared.game_time(qpc as i64);
            let end = timeline.end();
            let mut skip = 0;
            if at > end + SLACK {
                timeline.silence(at - end);
            } else if at < end - SLACK {
                // Overlaps samples already placed (e.g. silence filled just before).
                skip = (((end - at) * AUDIO_RATE as i64 / HNS) as u32).min(frames);
            }
            let bytes = (frames - skip) as usize * FRAME_BYTES;
            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                timeline.pending.resize(timeline.pending.len() + bytes, 0);
            } else {
                let samples = std::slice::from_raw_parts(data.add(skip as usize * FRAME_BYTES), bytes);
                timeline.pending.extend_from_slice(samples);
            }
            capture.ReleaseBuffer(frames)?;
        }
        Ok(())
    }
}
