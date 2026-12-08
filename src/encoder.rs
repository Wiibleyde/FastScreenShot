//! Media Foundation encoders: the GPU's hardware H.264/HEVC encoder (NVENC,
//! AMD VCN, Intel Quick Sync) fed with D3D11 textures, and the Windows AAC
//! encoder for sound.

use std::error::Error;
use std::mem::ManuallyDrop;
use std::sync::Arc;

use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::IDXGIAdapter1;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4};
use windows::Win32::Foundation::VARIANT_TRUE;
use windows::core::{GUID, Interface};

use crate::replay::{FPS, FRAME_DURATION, HNS, MAX_FPS, Packet, Shared};
use crate::settings::Codec;

pub struct VideoEncoder {
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    codec_api: Option<ICodecAPI>,
    _manager: IMFDXGIDeviceManager,
    pool: usize,
    /// Inputs the encoder asked for (METransformNeedInput) and has not received.
    credits: u32,
    fed: usize,
    in_flight: usize,
    last_key: i64,
    type_published: bool,
}

impl VideoEncoder {
    /// Opens the first hardware encoder of `adapter` for `codec`. Never falls
    /// back to a software encoder: that would cost the game CPU time.
    pub fn new(adapter: &IDXGIAdapter1, device: &ID3D11Device, codec: Codec, size: (u32, u32), pool: usize) -> Result<Self, Box<dyn Error>> {
        unsafe {
            let luid = adapter.GetDesc1()?.AdapterLuid;
            let mut filter = None;
            MFCreateAttributes(&mut filter, 1)?;
            let filter = filter.ok_or("no attributes")?;
            filter.SetBlob(&MFT_ENUM_ADAPTER_LUID, std::slice::from_raw_parts((&raw const luid).cast(), size_of_val(&luid)))?;
            let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
            let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: subtype(codec) };
            let mut list = std::ptr::null_mut();
            let mut count = 0;
            MFTEnum2(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                Some(&output),
                &filter,
                &mut list,
                &mut count,
            )?;
            let activates: Vec<IMFActivate> = (0..count as usize).filter_map(|i| (*list.add(i)).take()).collect();
            CoTaskMemFree(Some(list.cast()));

            let mut error: Box<dyn Error> = "no hardware video encoder".into();
            for activate in activates {
                match Self::open(&activate, device, codec, size, pool) {
                    Ok(encoder) => return Ok(encoder),
                    Err(e) => {
                        let _ = activate.ShutdownObject();
                        error = e;
                    }
                }
            }
            Err(error)
        }
    }

    unsafe fn open(activate: &IMFActivate, device: &ID3D11Device, codec: Codec, size: (u32, u32), pool: usize) -> Result<Self, Box<dyn Error>> {
        unsafe {
            let transform: IMFTransform = activate.ActivateObject()?;
            let attributes = transform.GetAttributes()?;
            attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);

            let mut token = 0;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or("no DXGI device manager")?;
            manager.ResetDevice(device, token)?;
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;

            // Bits per pixel per frame at the nominal FPS: about 15 Mb/s for
            // 1080p60 in H.264, HEVC gets the same quality with ~40 % less.
            let bpp = if codec == Codec::Hevc { 0.07 } else { 0.12 };
            let bitrate = (size.0 as f64 * size.1 as f64 * FPS as f64 * bpp) as u32;

            // Optional knobs: an encoder that rejects one keeps its default.
            let codec_api = transform.cast::<ICodecAPI>().ok();
            if let Some(api) = &codec_api {
                set(api, &CODECAPI_AVEncCommonRateControlMode, uint(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32));
                set(api, &CODECAPI_AVEncCommonMeanBitRate, uint(bitrate));
                set(api, &CODECAPI_AVEncCommonMaxBitRate, uint(bitrate / 2 * 3));
                // Upper bound only: keyframes are forced every 2 s of game time.
                set(api, &CODECAPI_AVEncMPVGOPSize, uint(MAX_FPS * 2));
                // No B-frames: one output per input, in order.
                set(api, &CODECAPI_AVEncMPVDefaultBPictureCount, uint(0));
                set(api, &CODECAPI_AVLowLatencyMode, boolean());
            }

            let output = video_type(subtype(codec), size)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            let profile = if codec == Codec::Hevc { eAVEncH265VProfile_Main_420_8.0 } else { eAVEncH264VProfile_High.0 };
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile as u32)?;
            transform.SetOutputType(0, &output, 0)?;
            transform.SetInputType(0, &video_type(MFVideoFormat_NV12, size)?, 0)?;

            let events = transform.cast()?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                transform,
                events,
                codec_api,
                _manager: manager,
                pool,
                credits: 0,
                fed: 0,
                in_flight: 0,
                last_key: i64::MIN,
                type_published: false,
            })
        }
    }

    /// The encoder wants a frame and a pool texture is free.
    pub fn ready(&self) -> bool {
        self.credits > 0 && self.in_flight < self.pool
    }

    /// Pool texture to fill next. Outputs arrive in input order, so with
    /// `in_flight < pool` this texture is no longer read by the encoder.
    pub fn slot(&self) -> usize {
        self.fed % self.pool
    }

    /// Time of the newest keyframe produced.
    pub fn last_key(&self) -> i64 {
        self.last_key
    }

    pub fn encode(&mut self, texture: &ID3D11Texture2D, time: i64, force_key: bool) -> Result<(), Box<dyn Error>> {
        unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)?;
            if let Ok(buffer2d) = buffer.cast::<IMF2DBuffer>() {
                buffer.SetCurrentLength(buffer2d.GetContiguousLength()?)?;
            }
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(FRAME_DURATION)?;
            if force_key && let Some(api) = &self.codec_api {
                set(api, &CODECAPI_AVEncVideoForceKeyFrame, uint(1));
            }
            self.transform.ProcessInput(0, &sample, 0)?;
        }
        self.credits -= 1;
        self.fed += 1;
        self.in_flight += 1;
        Ok(())
    }

    /// Handles pending encoder events without blocking.
    pub fn poll(&mut self, shared: &Shared) -> Result<(), Box<dyn Error>> {
        loop {
            let event = match unsafe { self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => event,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(e) => return Err(e.into()),
            };
            let kind = unsafe { event.GetType()? };
            if kind == METransformNeedInput.0 as u32 {
                self.credits += 1;
            } else if kind == METransformHaveOutput.0 as u32 {
                self.output(shared)?;
            }
        }
    }

    fn output(&mut self, shared: &Shared) -> Result<(), Box<dyn Error>> {
        unsafe {
            let Some(sample) = process_output(&self.transform, None)? else {
                // Format change: accept the encoder's new output type.
                let new_type = self.transform.GetOutputAvailableType(0, 0)?;
                self.transform.SetOutputType(0, &new_type, 0)?;
                self.type_published = false;
                return Ok(());
            };
            self.in_flight = self.in_flight.saturating_sub(1);
            let packet = packet(&sample, FRAME_DURATION)?;
            if packet.key {
                self.last_key = self.last_key.max(packet.time);
            }
            if !self.type_published {
                shared.set_video_type(type_blob(&self.transform.GetOutputCurrentType(0)?)?);
                self.type_published = true;
            }
            shared.push_video(packet);
            Ok(())
        }
    }
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
        }
    }
}

const CLSID_AAC_ENCODER: GUID = GUID::from_u128(0x93af0c51_2275_45d2_a35b_f2ba21caed00);
pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;
/// Samples per channel in one AAC frame.
pub const AAC_FRAME: i64 = 1024;
/// Rounded down; packet times are computed from the frame count instead.
pub const AAC_FRAME_DURATION: i64 = AAC_FRAME * HNS / AUDIO_RATE as i64;
const FRAME_BYTES: i64 = AUDIO_CHANNELS as i64 * 2;

/// 48 kHz stereo 16-bit PCM in, 192 kb/s AAC-LC out.
pub struct AacEncoder {
    transform: IMFTransform,
    output_size: u32,
}

impl AacEncoder {
    pub fn new() -> Result<(Self, Vec<u8>), Box<dyn Error>> {
        unsafe {
            let transform: IMFTransform = CoCreateInstance(&CLSID_AAC_ENCODER, None, CLSCTX_INPROC_SERVER)?;
            let output = audio_type(MFAudioFormat_AAC)?;
            output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000)?;
            output.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            transform.SetOutputType(0, &output, 0)?;
            let input = audio_type(MFAudioFormat_PCM)?;
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, AUDIO_CHANNELS * 2)?;
            input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AUDIO_RATE * AUDIO_CHANNELS * 2)?;
            transform.SetInputType(0, &input, 0)?;
            let output_size = transform.GetOutputStreamInfo(0)?.cbSize.max(8192);
            let blob = type_blob(&transform.GetOutputCurrentType(0)?)?;
            Ok((Self { transform, output_size }, blob))
        }
    }

    /// Encodes interleaved PCM starting at `time`; calls `out` with each
    /// finished AAC frame.
    pub fn encode(&mut self, pcm: &[u8], time: i64, mut out: impl FnMut(Arc<[u8]>)) -> Result<(), Box<dyn Error>> {
        unsafe {
            let buffer = MFCreateMemoryBuffer(pcm.len() as u32)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr(), data, pcm.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(pcm.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(pcm.len() as i64 / FRAME_BYTES * HNS / AUDIO_RATE as i64)?;
            self.transform.ProcessInput(0, &sample, 0)?;

            loop {
                let output = MFCreateSample()?;
                output.AddBuffer(&MFCreateMemoryBuffer(self.output_size)?)?;
                match process_output(&self.transform, Some(output)) {
                    Ok(Some(sample)) => out(packet(&sample, 0)?.data),
                    Ok(None) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) => return Err(e.into()),
                }
            }
        }
    }
}

/// One ProcessOutput call. `Ok(None)` means the output type changed.
unsafe fn process_output(transform: &IMFTransform, sample: Option<IMFSample>) -> windows::core::Result<Option<IMFSample>> {
    unsafe {
        let mut buffer = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        };
        let mut status = 0;
        let result = transform.ProcessOutput(0, std::slice::from_mut(&mut buffer), &mut status);
        let sample = ManuallyDrop::take(&mut buffer.pSample);
        drop(ManuallyDrop::take(&mut buffer.pEvents));
        match result {
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => Ok(None),
            Err(e) => Err(e),
            Ok(()) => Ok(sample),
        }
    }
}

unsafe fn packet(sample: &IMFSample, default_duration: i64) -> Result<Packet, Box<dyn Error>> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut data = std::ptr::null_mut();
        let mut len = 0;
        buffer.Lock(&mut data, None, Some(&mut len))?;
        let bytes: Arc<[u8]> = Arc::from(std::slice::from_raw_parts(data, len as usize));
        buffer.Unlock()?;
        Ok(Packet {
            time: sample.GetSampleTime().unwrap_or(0),
            duration: sample.GetSampleDuration().unwrap_or(default_duration),
            key: sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0,
            data: bytes,
        })
    }
}

fn subtype(codec: Codec) -> GUID {
    match codec {
        Codec::H264 => MFVideoFormat_H264,
        Codec::Hevc => MFVideoFormat_HEVC,
    }
}

unsafe fn video_type(subtype: GUID, size: (u32, u32)) -> windows::core::Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, (size.0 as u64) << 32 | size.1 as u64)?;
        t.SetUINT64(&MF_MT_FRAME_RATE, (FPS as u64) << 32 | 1)?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1 << 32 | 1)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(t)
    }
}

unsafe fn audio_type(subtype: GUID) -> windows::core::Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        t.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE)?;
        t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS)?;
        Ok(t)
    }
}

/// Serialized media type, `Send` unlike the COM object.
fn type_blob(media_type: &IMFMediaType) -> windows::core::Result<Vec<u8>> {
    unsafe {
        let mut blob = vec![0; MFGetAttributesAsBlobSize(media_type)? as usize];
        MFGetAttributesAsBlob(media_type, &mut blob)?;
        Ok(blob)
    }
}

pub fn media_type_from_blob(blob: &[u8]) -> windows::core::Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        MFInitAttributesFromBlob(&t, blob)?;
        Ok(t)
    }
}

fn uint(value: u32) -> VARIANT {
    variant(VT_UI4, VARIANT_0_0_0 { ulVal: value })
}

fn boolean() -> VARIANT {
    variant(VT_BOOL, VARIANT_0_0_0 { boolVal: VARIANT_TRUE })
}

fn variant(vt: windows::Win32::System::Variant::VARENUM, value: VARIANT_0_0_0) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 { vt, wReserved1: 0, wReserved2: 0, wReserved3: 0, Anonymous: value }),
        },
    }
}

fn set(api: &ICodecAPI, property: &GUID, value: VARIANT) {
    unsafe {
        let _ = api.SetValue(property, &value);
    }
}
