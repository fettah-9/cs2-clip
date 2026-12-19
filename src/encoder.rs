//! Hardware H.264 encoder. It is an asynchronous transform: it asks for input and announces output.
use crate::ring::Packet;
use crate::{Shared, BITRATE, FPS, GOP, HEIGHT, WIDTH};
use std::mem::ManuallyDrop;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, OnceLock};
use windows::core::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;

pub struct Frame(pub IMFSample);
// Media Foundation objects are free threaded and the device is multithread protected.
unsafe impl Send for Frame {}

pub struct Encoder {
    mft: IMFTransform,
    events: IMFMediaEventGenerator,
    input_id: u32,
    output_id: u32,
}
unsafe impl Send for Encoder {}

pub static ENCODER_NAME: OnceLock<String> = OnceLock::new();

pub fn pair(a: u32, b: u32) -> u64 {
    ((a as u64) << 32) | b as u64
}

unsafe fn video_type(subtype: &GUID) -> Result<IMFMediaType> {
    let t = MFCreateMediaType()?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
    t.SetUINT64(&MF_MT_FRAME_SIZE, pair(WIDTH, HEIGHT))?;
    t.SetUINT64(&MF_MT_FRAME_RATE, pair(FPS, 1))?;
    t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
    t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
    t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
    t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
    t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
    Ok(t)
}

pub unsafe fn nv12_type() -> Result<IMFMediaType> {
    video_type(&MFVideoFormat_NV12)
}

pub unsafe fn h264_type() -> Result<IMFMediaType> {
    let t = video_type(&MFVideoFormat_H264)?;
    t.SetUINT32(&MF_MT_AVG_BITRATE, BITRATE)?;
    t.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
    Ok(t)
}

/// Shuts the encoder down when the session ends, which also wakes a stalled `run`.
pub struct Stop(Option<IMFShutdown>);
impl Drop for Stop {
    fn drop(&mut self) {
        if let Some(s) = &self.0 {
            let _ = unsafe { s.Shutdown() };
        }
    }
}

impl Encoder {
    pub fn stopper(&self) -> Stop {
        Stop(self.mft.cast().ok())
    }

    pub unsafe fn new(manager: &IMFDXGIDeviceManager) -> Result<Self> {
        let want = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut n = 0;
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&want),
            &mut list,
            &mut n,
        )?;
        let mut found = Err(Error::new(MF_E_TOPO_CODEC_NOT_FOUND, "Donanım H.264 encoder bulunamadı"));
        for i in 0..n as usize {
            // Taking the value releases the array's reference.
            let Some(activate) = std::ptr::read(list.add(i)) else { continue };
            if found.is_err() {
                found = Self::open(&activate, manager);
                if found.is_ok() {
                    let (mut s, mut l) = (PWSTR::null(), 0);
                    if activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut s, &mut l).is_ok() {
                        let _ = ENCODER_NAME.set(s.to_string().unwrap_or_default());
                        CoTaskMemFree(Some(s.0 as _));
                    }
                }
            }
        }
        if !list.is_null() {
            CoTaskMemFree(Some(list as _));
        }
        found
    }

    unsafe fn open(activate: &IMFActivate, manager: &IMFDXGIDeviceManager) -> Result<Self> {
        let mft: IMFTransform = activate.ActivateObject()?;
        mft.GetAttributes()?.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
        mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;

        let (mut ins, mut outs) = ([0u32; 1], [0u32; 1]);
        // E_NOTIMPL means the ids are simply 0.
        let _ = mft.GetStreamIDs(&mut ins, &mut outs);

        if let Ok(api) = mft.cast::<ICodecAPI>() {
            let set = |k: &GUID, v: VARIANT| {
                let _ = api.SetValue(k, &v);
            };
            set(&CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32));
            set(&CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(BITRATE));
            set(&CODECAPI_AVEncCommonMaxBitRate, VARIANT::from(BITRATE * 3 / 2));
            set(&CODECAPI_AVEncMPVGOPSize, VARIANT::from(GOP));
            set(&CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32));
            set(&CODECAPI_AVLowLatencyMode, VARIANT::from(true));
        }
        mft.SetOutputType(outs[0], &h264_type()?, 0)?;
        mft.SetInputType(ins[0], &nv12_type()?, 0)?;
        Ok(Self { events: mft.cast()?, mft, input_id: ins[0], output_id: outs[0] })
    }

    /// Runs until the frame channel closes or the encoder fails.
    pub unsafe fn run(self, frames: Receiver<Frame>, shared: Arc<Shared>) -> Result<()> {
        self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        loop {
            let event = self.events.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))?;
            event.GetStatus()?.ok()?;
            let kind = event.GetType()? as i32;
            if kind == METransformNeedInput.0 {
                let Ok(frame) = frames.recv() else { break };
                self.mft.ProcessInput(self.input_id, &frame.0, 0)?;
            } else if kind == METransformHaveOutput.0 {
                if let Some(p) = self.output()? {
                    shared.video.lock().unwrap().push(p);
                }
            }
        }
        Ok(())
    }

    unsafe fn output(&self) -> Result<Option<Packet>> {
        let mut out = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: self.output_id, ..Default::default() }];
        let mut status = 0;
        let r = self.mft.ProcessOutput(0, &mut out, &mut status);
        let sample = ManuallyDrop::take(&mut out[0].pSample);
        drop(ManuallyDrop::take(&mut out[0].pEvents));
        if let Err(e) = r {
            if e.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                let t = self.mft.GetOutputAvailableType(self.output_id, 0)?;
                self.mft.SetOutputType(self.output_id, &t, 0)?;
                return Ok(None);
            }
            return Err(e);
        }
        let Some(sample) = sample else { return Ok(None) };
        Ok(Some(Packet {
            t: sample.GetSampleTime()?,
            key: sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0,
            data: sample_bytes(&sample)?.into(),
        }))
    }
}

pub unsafe fn sample_bytes(sample: &IMFSample) -> Result<Vec<u8>> {
    let buf = sample.ConvertToContiguousBuffer()?;
    let (mut p, mut len) = (std::ptr::null_mut(), 0);
    buf.Lock(&mut p, None, Some(&mut len))?;
    let v = if len == 0 { Vec::new() } else { std::slice::from_raw_parts(p, len as usize).to_vec() };
    buf.Unlock()?;
    Ok(v)
}
