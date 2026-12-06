//! User settings, stored in `HKCU\Software\FastScreenShots`.

use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::*;
use windows::core::{PCWSTR, w};

const KEY: PCWSTR = w!("Software\\FastScreenShots");
const REPLAY_SECONDS: PCWSTR = w!("ReplaySeconds");
const CODEC: PCWSTR = w!("Codec");
const AUDIO_DEVICE: PCWSTR = w!("AudioDevice");

/// Durations offered in the menu; 0 disables the replay.
pub const REPLAY_CHOICES: [u32; 6] = [0, 15, 30, 60, 120, 300];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
}

/// Sound recorded with the replay. Output devices are captured in loopback.
#[derive(Clone, PartialEq, Eq)]
pub enum Audio {
    None,
    DefaultOutput,
    Device(String),
}

#[derive(Clone, PartialEq, Eq)]
pub struct Settings {
    pub replay_seconds: u32,
    pub codec: Codec,
    pub audio: Audio,
}

pub fn load() -> Settings {
    Settings {
        replay_seconds: read_dword(REPLAY_SECONDS).unwrap_or(0),
        codec: if read_dword(CODEC) == Some(1) { Codec::Hevc } else { Codec::H264 },
        audio: match read_string(AUDIO_DEVICE) {
            None => Audio::DefaultOutput,
            Some(id) if id.is_empty() => Audio::None,
            Some(id) => Audio::Device(id),
        },
    }
}

pub fn save(settings: &Settings) {
    write_dword(REPLAY_SECONDS, settings.replay_seconds);
    write_dword(CODEC, settings.codec as u32);
    match &settings.audio {
        Audio::DefaultOutput => unsafe {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, KEY, AUDIO_DEVICE);
        },
        Audio::None => write_string(AUDIO_DEVICE, ""),
        Audio::Device(id) => write_string(AUDIO_DEVICE, id),
    }
}

fn read_dword(name: PCWSTR) -> Option<u32> {
    let mut value = 0u32;
    let mut size = 4u32;
    let status = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, KEY, name, RRF_RT_REG_DWORD, None, Some((&raw mut value).cast()), Some(&mut size))
    };
    (status == ERROR_SUCCESS).then_some(value)
}

fn read_string(name: PCWSTR) -> Option<String> {
    let mut buf = [0u16; 512];
    let mut size = (buf.len() * 2) as u32;
    let status =
        unsafe { RegGetValueW(HKEY_CURRENT_USER, KEY, name, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut size)) };
    // `size` counts the terminating NUL.
    (status == ERROR_SUCCESS).then(|| String::from_utf16_lossy(&buf[..(size as usize / 2).saturating_sub(1)]))
}

fn write_dword(name: PCWSTR, value: u32) {
    unsafe {
        let _ = RegSetKeyValueW(HKEY_CURRENT_USER, KEY, name, REG_DWORD.0, Some((&raw const value).cast()), 4);
    }
}

fn write_string(name: PCWSTR, value: &str) {
    let wide: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let _ = RegSetKeyValueW(HKEY_CURRENT_USER, KEY, name, REG_SZ.0, Some(wide.as_ptr().cast()), (wide.len() * 2) as u32);
    }
}
