//! Writes a replay clip to MP4 without re-encoding (Media Foundation sink writer).

use std::error::Error;
use std::path::Path;

use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::core::PCWSTR;

use crate::encoder::media_type_from_blob;
use crate::replay::{Clip, Packet};
use crate::wide;

pub fn write_mp4(path: &Path, clip: &Clip) -> Result<(), Box<dyn Error>> {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let result = write(path, clip);
        CoUninitialize();
        result
    }
}

unsafe fn write(path: &Path, clip: &Clip) -> Result<(), Box<dyn Error>> {
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 1)?;
        let attributes = attributes.ok_or("no attributes")?;
        attributes.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
        let url = wide(path.as_os_str());
        let writer = MFCreateSinkWriterFromURL(PCWSTR(url.as_ptr()), None, &attributes)?;

        let video_type = media_type_from_blob(&clip.video_type)?;
        let video = writer.AddStream(&video_type)?;
        writer.SetInputMediaType(video, &video_type, None)?;
        let audio = if clip.audio_type.is_empty() || clip.audio.is_empty() {
            None
        } else {
            let audio_type = media_type_from_blob(&clip.audio_type)?;
            let stream = writer.AddStream(&audio_type)?;
            writer.SetInputMediaType(stream, &audio_type, None)?;
            Some(stream)
        };
        writer.BeginWriting()?;

        let origin = clip.video[0].time;
        let mut sound = clip.audio.iter().peekable();
        for (i, frame) in clip.video.iter().enumerate() {
            if let Some(stream) = audio {
                while let Some(packet) = sound.next_if(|p| p.time <= frame.time) {
                    write_sample(&writer, stream, packet, packet.duration, origin)?;
                }
            }
            // Variable frame rate: a frame lasts until the next one.
            let duration = clip.video.get(i + 1).map_or(clip.end, |next| next.time) - frame.time;
            write_sample(&writer, video, frame, duration, origin)?;
        }
        if let Some(stream) = audio {
            for packet in sound {
                write_sample(&writer, stream, packet, packet.duration, origin)?;
            }
        }
        writer.Finalize()?;
        Ok(())
    }
}

unsafe fn write_sample(writer: &IMFSinkWriter, stream: u32, packet: &Packet, duration: i64, origin: i64) -> windows::core::Result<()> {
    unsafe {
        let buffer = MFCreateMemoryBuffer(packet.data.len() as u32)?;
        let mut data = std::ptr::null_mut();
        buffer.Lock(&mut data, None, None)?;
        std::ptr::copy_nonoverlapping(packet.data.as_ptr(), data, packet.data.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(packet.data.len() as u32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(packet.time - origin)?;
        sample.SetSampleDuration(duration)?;
        if packet.key {
            sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
        }
        writer.WriteSample(stream, &sample)
    }
}
