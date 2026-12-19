//! Reads the primary monitor through Desktop Duplication and feeds the encoder at a fixed rate.
use crate::encoder::{nv12_type, Encoder, Frame};
use crate::ring::SEC;
use crate::{now, Shared, FPS, HEIGHT, WIDTH};
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{sync_channel, TrySendError};
use std::sync::Arc;
use std::time::Duration;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;

/// Keeps a capture session alive. Any device loss ends a session and starts a new one.
pub fn run(shared: Arc<Shared>) {
    let mut failures = 0;
    while !shared.quit.load(Relaxed) {
        if shared.idle() {
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        let started = now();
        if let Err(e) = unsafe { session(&shared) } {
            // Expected while the lock screen is up; keep trying quietly.
            if e.code() == E_ACCESSDENIED {
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
            failures = if now() - started > 10 * SEC { 1 } else { failures + 1 };
            if failures == 5 {
                shared.report(format!("Ekran kaydı başlamıyor: {}", e.message()));
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

unsafe fn primary_output() -> Result<(IDXGIAdapter1, IDXGIOutput1)> {
    let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
    let mut first = None;
    let mut a = 0;
    while let Ok(adapter) = factory.EnumAdapters1(a) {
        let mut o = 0;
        while let Ok(output) = adapter.EnumOutputs(o) {
            let r = output.GetDesc()?.DesktopCoordinates;
            let found = (adapter.clone(), output.cast()?);
            if r.left == 0 && r.top == 0 {
                return Ok(found);
            }
            first.get_or_insert(found);
            o += 1;
        }
        a += 1;
    }
    first.ok_or_else(|| Error::new(DXGI_ERROR_NOT_FOUND, "Ekran bulunamadı"))
}

/// GPU and monitor name, to notice when the primary monitor changes.
unsafe fn screen_id(adapter: &IDXGIAdapter1, output: &IDXGIOutput1) -> Result<(i64, [u16; 32])> {
    let luid = adapter.GetDesc1()?.AdapterLuid;
    Ok(((luid.HighPart as i64) << 32 | luid.LowPart as i64, output.GetDesc()?.DeviceName))
}

/// The most recent desktop image plus the scaler set up for its size.
struct Held {
    texture: ID3D11Texture2D,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    processor: ID3D11VideoProcessor,
    enumerator: ID3D11VideoProcessorEnumerator,
    input: ID3D11VideoProcessorInputView,
    outputs: HashMap<(usize, u32), ID3D11VideoProcessorOutputView>,
}

struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
}

impl Gpu {
    unsafe fn held(&self, src: &D3D11_TEXTURE2D_DESC) -> Result<Held> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: src.Width,
            Height: src.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: src.Format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..Default::default()
        };
        let mut texture = None;
        self.device.CreateTexture2D(&desc, None, Some(&mut texture))?;
        let texture = texture.unwrap();

        let rate = DXGI_RATIONAL { Numerator: FPS, Denominator: 1 };
        let enumerator = self.video.CreateVideoProcessorEnumerator(&D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: src.Width,
            InputHeight: src.Height,
            OutputFrameRate: rate,
            OutputWidth: WIDTH,
            OutputHeight: HEIGHT,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        })?;
        let processor = self.video.CreateVideoProcessor(&enumerator, 0)?;
        let vc = &self.video_context;
        vc.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
        // Full range RGB in, BT.709 limited range out.
        vc.VideoProcessorSetStreamColorSpace(&processor, 0, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 });
        vc.VideoProcessorSetOutputColorSpace(&processor, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 2 | 1 << 4 });

        let mut view = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC::default();
        view.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
        let mut input = None;
        self.video.CreateVideoProcessorInputView(&texture, &enumerator, &view, Some(&mut input))?;
        Ok(Held {
            texture,
            width: src.Width,
            height: src.Height,
            format: src.Format,
            processor,
            enumerator,
            input: input.unwrap(),
            outputs: HashMap::new(),
        })
    }

    unsafe fn convert(&self, held: &mut Held, sample: &IMFSample) -> Result<()> {
        let buffer: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
        let mut texture: Option<ID3D11Texture2D> = None;
        buffer.GetResource(&ID3D11Texture2D::IID, &mut texture as *mut _ as _)?;
        let texture = texture.unwrap();
        let slice = buffer.GetSubresourceIndex()?;
        let key = (texture.as_raw() as usize, slice);
        if !held.outputs.contains_key(&key) {
            let mut desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC::default();
            let mut info = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut info);
            if info.ArraySize > 1 {
                desc.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2DARRAY;
                desc.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_VPOV { MipSlice: 0, FirstArraySlice: slice, ArraySize: 1 };
            } else {
                desc.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
            }
            let mut view = None;
            self.video.CreateVideoProcessorOutputView(&texture, &held.enumerator, &desc, Some(&mut view))?;
            held.outputs.insert(key, view.unwrap());
        }
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: TRUE,
            pInputSurface: ManuallyDrop::new(Some(held.input.clone())),
            ..Default::default()
        };
        let r = self.video_context.VideoProcessorBlt(&held.processor, &held.outputs[&key], 0, std::slice::from_ref(&stream));
        ManuallyDrop::drop(&mut stream.pInputSurface);
        r
    }
}

unsafe fn session(shared: &Arc<Shared>) -> Result<()> {
    let (adapter, output) = primary_output()?;
    let (mut device, mut context) = (None, None);
    D3D11CreateDevice(
        &adapter,
        D3D_DRIVER_TYPE_UNKNOWN,
        None,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        None,
        D3D11_SDK_VERSION,
        Some(&mut device),
        None,
        Some(&mut context),
    )?;
    let (device, context): (ID3D11Device, ID3D11DeviceContext) = (device.unwrap(), context.unwrap());
    let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(TRUE);
    // A game can saturate the GPU; ask for our tiny copies to be scheduled first.
    let _ = device.cast::<IDXGIDevice>()?.SetGPUThreadPriority(7);
    // First, because the lock screen refuses it and the rest is expensive to set up.
    let mut duplication: Option<IDXGIOutputDuplication> = Some(output.DuplicateOutput(&device)?);
    let screen = screen_id(&adapter, &output)?;
    if shared.adapter.swap(screen.0, Relaxed) != screen.0 {
        // Another GPU's stream cannot share a file with what is buffered.
        shared.video.lock().unwrap().clear();
    }
    let gpu = Gpu { video: device.cast()?, video_context: context.cast()?, device, context };

    let (mut token, mut manager) = (0, None);
    MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
    let manager = manager.unwrap();
    manager.ResetDevice(&gpu.device, token)?;

    let mut alloc: Option<IMFVideoSampleAllocatorEx> = None;
    MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut alloc as *mut _ as _)?;
    let alloc = alloc.unwrap();
    alloc.SetDirectXManager(&manager)?;
    let mut attrs = None;
    MFCreateAttributes(&mut attrs, 2)?;
    let attrs = attrs.unwrap();
    attrs.SetUINT32(&MF_SA_D3D11_BINDFLAGS, D3D11_BIND_RENDER_TARGET.0 as u32)?;
    alloc.InitializeSampleAllocatorEx(4, 12, &attrs, &nv12_type()?)?;

    let encoder = Encoder::new(&manager)?;
    let _stop = encoder.stopper();
    let (tx, rx) = sync_channel::<Frame>(2);
    let target = shared.clone();
    std::thread::spawn(move || unsafe {
        let _mf = crate::Com::start();
        // An error closes the channel, which ends the capture session.
        let _ = encoder.run(rx, target);
    });

    let mut retry_at = 0;
    let mut full_since = None;
    let mut held: Option<Held> = None;
    let step = SEC / FPS as i64;
    let mut next = now();
    while !shared.quit.load(Relaxed) && !shared.idle() {
        let t = now();
        if t < next {
            std::thread::sleep(Duration::from_nanos((next - t) as u64 * 100));
        } else if t - next > 2 * step {
            next += (t - next) / step * step;
        }
        let stamp = next;
        next += step;

        if duplication.is_none() && now() >= retry_at {
            // The primary monitor may have changed with the same event.
            let (a, o) = primary_output()?;
            if screen_id(&a, &o)? != screen {
                return Err(Error::new(DXGI_ERROR_ACCESS_LOST, "Ana ekran değişti"));
            }
            match output.DuplicateOutput(&gpu.device) {
                Ok(d) => duplication = Some(d),
                // The secure desktop and mode switches refuse access for a moment.
                Err(e) if e.code() == E_ACCESSDENIED || e.code() == DXGI_ERROR_ACCESS_LOST || e.code() == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE => {
                    retry_at = now() + SEC / 4;
                }
                Err(e) => return Err(e),
            }
        }
        if let Some(dup) = &duplication {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            match dup.AcquireNextFrame(0, &mut info, &mut resource) {
                Ok(()) => {
                    if let (Some(r), true) = (resource, info.LastPresentTime != 0 || held.is_none()) {
                        let texture: ID3D11Texture2D = r.cast()?;
                        let mut desc = D3D11_TEXTURE2D_DESC::default();
                        texture.GetDesc(&mut desc);
                        if !held.as_ref().is_some_and(|h| (h.width, h.height, h.format) == (desc.Width, desc.Height, desc.Format)) {
                            held = Some(gpu.held(&desc)?);
                        }
                        gpu.context.CopyResource(&held.as_ref().unwrap().texture, &texture);
                    }
                    let _ = dup.ReleaseFrame();
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST || e.code() == DXGI_ERROR_INVALID_CALL => {
                    duplication = None;
                    retry_at = 0;
                }
                Err(e) => return Err(e),
            }
        }
        let Some(h) = held.as_mut() else { continue };
        let sample = match alloc.AllocateSample() {
            Ok(s) => s,
            Err(e) if e.code() == MF_E_SAMPLEALLOCATOR_EMPTY => continue,
            Err(e) => return Err(e),
        };
        gpu.convert(h, &sample)?;
        sample.SetSampleTime(stamp)?;
        sample.SetSampleDuration(step)?;
        match tx.try_send(Frame(sample)) {
            Ok(()) => full_since = None,
            Err(TrySendError::Full(_)) => {
                if now() - *full_since.get_or_insert(now()) > 2 * SEC {
                    return Err(Error::new(E_FAIL, "Encoder yanıt vermiyor"));
                }
            }
            Err(TrySendError::Disconnected(_)) => return Err(Error::new(E_FAIL, "Encoder durdu")),
        }
    }
    Ok(())
}
