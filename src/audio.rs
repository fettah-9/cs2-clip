//! Records one endpoint (system loopback or microphone) into a PCM ring.
use crate::ring::{PcmRing, RATE, SEC};
use crate::{now, Shared};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::core::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;

#[derive(Clone, Copy, PartialEq)]
pub enum Source {
    System,
    Mic,
}

fn ring(shared: &Shared, source: Source) -> &Mutex<PcmRing> {
    match source {
        Source::System => &shared.system,
        Source::Mic => &shared.mic,
    }
}

/// Reopens the device after errors or when the Windows default device changes.
/// A missing device only leaves its track silent.
pub fn run(shared: Arc<Shared>, source: Source) {
    let _com = crate::Com::start();
    while !shared.quit.load(Relaxed) {
        if !shared.idle() {
            let _ = unsafe { session(&shared, source) };
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

unsafe fn default_device(e: &IMMDeviceEnumerator, source: Source) -> Result<(IMMDevice, String)> {
    let d = e.GetDefaultAudioEndpoint(if source == Source::System { eRender } else { eCapture }, eConsole)?;
    let id = d.GetId()?;
    let s = id.to_string().unwrap_or_default();
    CoTaskMemFree(Some(id.0 as _));
    Ok((d, s))
}

unsafe fn open(device: &IMMDevice, flags: u32, buffer: i64) -> Result<IAudioClient> {
    let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: 2,
        nSamplesPerSec: RATE as u32,
        nAvgBytesPerSec: RATE as u32 * 4,
        nBlockAlign: 4,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    let flags = flags | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, buffer, 0, &format, None)?;
    Ok(client)
}

/// Delay of an output without effects, used when the measurement is not conclusive.
const USUAL_DELAY: i64 = 170_000;
const CHIRP: usize = 9_600; // 200 ms
const CHIRP_EVERY: usize = 28_800; // 600 ms, leaves 400 ms to search
const CHIRPS: usize = 3;

/// A 15 to 19 kHz sweep at about -66 dB: far too quiet and high to notice.
fn chirp() -> Vec<f32> {
    (0..CHIRP)
        .map(|i| {
            let t = i as f32 / RATE as f32;
            let window = (std::f32::consts::PI * i as f32 / CHIRP as f32).sin();
            (std::f32::consts::TAU * (15_000.0 * t + 10_000.0 * t * t)).sin() * window
        })
        .collect()
}

/// Lag in frames at which `pattern` is found in `pcm`, if it clearly stands out.
fn find(pcm: &[f32], pattern: &[f32]) -> Option<usize> {
    let scores: Vec<f32> =
        pcm.windows(pattern.len()).map(|w| w.iter().zip(pattern).map(|(a, b)| a * b).sum::<f32>().abs()).collect();
    let mean = scores.iter().sum::<f32>() / scores.len().max(1) as f32;
    let best = scores.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1))?;
    (*best.1 > mean * 8.0 && *best.1 > 1.0).then_some(best.0)
}

/// Time between a program handing over a sound and loopback reporting it. Effects on some
/// outputs add over 100 ms, which would make the clip's sound lag behind its picture.
unsafe fn output_delay(device: &IMMDevice) -> Result<Option<i64>> {
    let render = open(device, 0, SEC / 25)?;
    let loopback = open(device, AUDCLNT_STREAMFLAGS_LOOPBACK, SEC / 2)?;
    let out: IAudioRenderClient = render.GetService()?;
    let capture: IAudioCaptureClient = loopback.GetService()?;
    let size = render.GetBufferSize()?;
    let pattern = chirp();
    let mut heard = PcmRing::new(3 * SEC);
    loopback.Start()?;
    render.Start()?;
    // Frame 0 of the test signal belongs to this moment.
    let start = now() + SEC / 5;
    let total = (CHIRPS * CHIRP_EVERY) as i64;
    while now() < start + total * SEC / RATE + SEC / 10 {
        let pad = render.GetCurrentPadding()?;
        let n = size - pad;
        if n > 0 {
            let first = (now() - start) * RATE / SEC + pad as i64;
            let data = std::slice::from_raw_parts_mut(out.GetBuffer(n)? as *mut i16, n as usize * 2);
            for (i, frame) in data.chunks_exact_mut(2).enumerate() {
                let at = first + i as i64;
                let v = if (0..total).contains(&at) { pattern.get(at as usize % CHIRP_EVERY).copied().unwrap_or(0.0) * 16.0 } else { 0.0 };
                frame.fill(v.round() as i16);
            }
            out.ReleaseBuffer(n, 0)?;
        }
        while capture.GetNextPacketSize()? > 0 {
            let (mut data, mut frames, mut flags, mut qpc) = (std::ptr::null_mut(), 0, 0, 0);
            capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 && frames > 0 {
                heard.push(qpc as i64, std::slice::from_raw_parts(data as *const i16, frames as usize * 2));
            }
            capture.ReleaseBuffer(frames)?;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = render.Stop();
    let _ = loopback.Stop();

    let mut lags: Vec<i64> = (0..CHIRPS)
        .filter_map(|i| {
            let from = start + (i * CHIRP_EVERY) as i64 * SEC / RATE;
            let pcm: Vec<f32> = heard.range(from, from + CHIRP_EVERY as i64 * SEC / RATE).chunks_exact(2).map(|f| f[0] as f32).collect();
            find(&pcm, &pattern).map(|f| f as i64 * SEC / RATE)
        })
        .collect();
    lags.sort();
    // Two measurements that agree within 10 ms.
    Ok(lags.windows(2).find(|w| w[1] - w[0] < SEC / 100).map(|w| w[0]))
}

unsafe fn session(shared: &Shared, source: Source) -> Result<()> {
    let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
    let (device, id) = default_device(&devices, source)?;
    let (client, delay) = match source {
        Source::System => (open(&device, AUDCLNT_STREAMFLAGS_LOOPBACK, SEC / 2)?, output_delay(&device).unwrap_or(None).unwrap_or(USUAL_DELAY)),
        Source::Mic => (open(&device, 0, SEC / 2)?, 0),
    };
    let capture: IAudioCaptureClient = client.GetService()?;
    client.Start()?;

    let mut check_at = now() + 2 * SEC;
    while !shared.quit.load(Relaxed) && !shared.idle() {
        std::thread::sleep(Duration::from_millis(40));
        while capture.GetNextPacketSize()? > 0 {
            let (mut data, mut frames, mut flags, mut qpc) = (std::ptr::null_mut(), 0, 0, 0);
            capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
            let t = if flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 || qpc == 0 {
                now() - frames as i64 * SEC / RATE
            } else {
                qpc as i64
            };
            // Silent packets are skipped: the ring fills gaps with silence.
            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 && frames > 0 {
                let pcm = std::slice::from_raw_parts(data as *const i16, frames as usize * 2);
                ring(shared, source).lock().unwrap().push(t - delay, pcm);
            }
            capture.ReleaseBuffer(frames)?;
        }
        if now() > check_at {
            check_at = now() + 2 * SEC;
            if default_device(&devices, source)?.1 != id {
                break;
            }
        }
    }
    let _ = client.Stop();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chirp_is_found_under_louder_sound() {
        let p = chirp();
        let mut pcm: Vec<f32> = (0..CHIRP_EVERY).map(|i| (i as f32 * 0.05).sin() * 300.0).collect();
        for (i, v) in p.iter().enumerate() {
            pcm[7_000 + i] += v * 16.0;
        }
        assert!(find(&pcm, &p).unwrap().abs_diff(7_000) <= 2);
        assert_eq!(find(&vec![0.0; CHIRP_EVERY], &p), None);
    }

    /// Prints what each real output reports.
    #[test]
    fn measures_the_default_output() {
        let _com = crate::Com::start();
        unsafe {
            let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let c = e.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE).unwrap();
            for i in 0..c.GetCount().unwrap() {
                let d = output_delay(&c.Item(i).unwrap());
                println!("output {i}: {:?} ms", d.map(|d| d.map(|d| d / 10_000)));
            }
        }
    }
}
