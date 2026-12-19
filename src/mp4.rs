//! MP4 reading and writing through Media Foundation. Video is never re-encoded here.
use crate::encoder::{h264_type, sample_bytes};
use crate::ring::{Packet, RATE, SEC};
use crate::FPS;
use std::path::Path;
use windows::core::*;
use windows::Win32::Media::MediaFoundation::*;

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const CHUNK: usize = RATE as usize; // half a second of stereo samples

unsafe fn audio_type(subtype: &GUID) -> Result<IMFMediaType> {
    let t = MFCreateMediaType()?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
    t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
    t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE as u32)?;
    t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
    t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
    if *subtype == MFAudioFormat_AAC {
        t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000)?;
    } else {
        t.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
        t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE as u32 * 4)?;
    }
    Ok(t)
}

unsafe fn make_sample(data: &[u8], t: i64, dur: i64) -> Result<IMFSample> {
    let buf = MFCreateMemoryBuffer(data.len() as u32)?;
    let mut p = std::ptr::null_mut();
    buf.Lock(&mut p, None, None)?;
    std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
    buf.Unlock()?;
    buf.SetCurrentLength(data.len() as u32)?;
    let s = MFCreateSample()?;
    s.AddBuffer(&buf)?;
    s.SetSampleTime(t)?;
    s.SetSampleDuration(dur)?;
    Ok(s)
}

/// Writes to `<name>.part` and renames at the end, so a half written clip never shows up.
struct Writer {
    sink: IMFSinkWriter,
    video: u32,
    audio: Vec<(u32, Vec<i16>, usize)>,
    part: std::path::PathBuf,
    // Last field: dropped after the sink, which keeps the file open.
    _part: Part,
}

/// Removes the unfinished file.
struct Part(std::path::PathBuf);
impl Drop for Part {
    fn drop(&mut self) {
        // After a successful rename there is nothing left to remove.
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Writer {
    unsafe fn new(path: &Path, video: &IMFMediaType, tracks: Vec<Vec<i16>>) -> Result<Self> {
        let part = path.with_extension("part");
        let guard = Part(part.clone());
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 2)?;
        let attrs = attrs.unwrap();
        attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
        attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
        let sink = MFCreateSinkWriterFromURL(&HSTRING::from(part.as_os_str()), None, &attrs)?;
        let v = sink.AddStream(video)?;
        sink.SetInputMediaType(v, video, None)?;
        let mut audio = Vec::new();
        for pcm in tracks {
            let a = sink.AddStream(&audio_type(&MFAudioFormat_AAC)?)?;
            sink.SetInputMediaType(a, &audio_type(&MFAudioFormat_PCM)?, None)?;
            audio.push((a, pcm, 0));
        }
        sink.BeginWriting()?;
        Ok(Self { sink, video: v, audio, part, _part: guard })
    }
    /// Writes audio up to `t` so the streams stay interleaved in the file.
    unsafe fn audio_until(&mut self, t: i64) -> Result<()> {
        for (stream, pcm, pos) in &mut self.audio {
            while *pos < pcm.len() && (*pos as i64 / 2) * SEC / RATE <= t {
                let end = (*pos + CHUNK).min(pcm.len());
                let part = &pcm[*pos..end];
                let bytes = std::slice::from_raw_parts(part.as_ptr() as *const u8, part.len() * 2);
                let s = make_sample(bytes, (*pos as i64 / 2) * SEC / RATE, (part.len() as i64 / 2) * SEC / RATE)?;
                self.sink.WriteSample(*stream, &s)?;
                *pos = end;
            }
        }
        Ok(())
    }
    unsafe fn frame(&mut self, data: &[u8], t: i64, dur: i64, key: bool) -> Result<()> {
        self.audio_until(t)?;
        let s = make_sample(data, t, dur)?;
        s.SetUINT32(&MFSampleExtension_CleanPoint, key as u32)?;
        self.sink.WriteSample(self.video, &s)
    }
    unsafe fn finish(mut self, path: &Path) -> Result<()> {
        self.audio_until(i64::MAX)?;
        self.sink.Finalize()?;
        std::fs::rename(&self.part, path)?;
        Ok(())
    }
}

/// SPS and PPS of an Annex B keyframe: everything before the first picture slice.
pub fn parameter_sets(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let starts: Vec<usize> = (0..data.len().saturating_sub(3)).filter(|&i| data[i..i + 3] == [0, 0, 1]).collect();
    for (n, &s) in starts.iter().enumerate() {
        let kind = data[s + 3] & 31;
        if kind == 1 || kind == 5 {
            break;
        }
        if kind == 7 || kind == 8 {
            let mut end = starts.get(n + 1).copied().unwrap_or(data.len());
            while end > s + 4 && data[end - 1] == 0 {
                end -= 1;
            }
            out.extend([0, 0, 0, 1]);
            out.extend(&data[s + 3..end]);
        }
    }
    out
}

/// Saves buffered packets. `system` and `mic` start at the first packet's time.
pub fn save(path: &Path, packets: &[Packet], system: Vec<i16>, mic: Vec<i16>) -> Result<()> {
    unsafe {
        let first = &packets[0];
        let t = h264_type()?;
        t.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &parameter_sets(&first.data))?;
        let mut w = Writer::new(path, &t, vec![system, mic])?;
        for (i, p) in packets.iter().enumerate() {
            let dur = packets.get(i + 1).map_or(SEC / FPS as i64, |n| n.t - p.t);
            w.frame(&p.data, p.t - first.t, dur, p.key)?;
        }
        w.finish(path)
    }
}

unsafe fn open(path: &Path) -> Result<IMFSourceReader> {
    MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), None)
}

/// Audio stream indexes in file order. Media Foundation lists MP4 tracks last to first
/// and numbers them the same way, so the list is reversed.
unsafe fn audio_streams(r: &IMFSourceReader) -> Result<Vec<u32>> {
    let mut v = Vec::new();
    let mut i = 0;
    while let Ok(t) = r.GetNativeMediaType(i, 0) {
        if t.GetGUID(&MF_MT_MAJOR_TYPE)? == MFMediaType_Audio {
            v.push(i);
        }
        i += 1;
    }
    v.reverse();
    Ok(v)
}

pub fn audio_track_count(path: &Path) -> Result<usize> {
    unsafe { Ok(audio_streams(&open(path)?)?.len()) }
}

unsafe fn next(r: &IMFSourceReader, stream: u32) -> Result<Option<(i64, IMFSample)>> {
    loop {
        let (mut flags, mut t, mut s) = (0, 0, None);
        r.ReadSample(stream, 0, None, Some(&mut flags), Some(&mut t), Some(&mut s))?;
        if let Some(s) = s {
            return Ok(Some((t, s)));
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            return Ok(None);
        }
    }
}

/// Decodes audio track `index` to 48 kHz stereo, placed from the start of the clip.
pub fn decode_track(path: &Path, index: usize) -> Result<Vec<i16>> {
    unsafe {
        let r = open(path)?;
        let stream = *audio_streams(&r)?.get(index).ok_or_else(|| Error::new(MF_E_INVALIDSTREAMNUMBER, "Ses kanalı yok"))?;
        r.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        r.SetStreamSelection(stream, true)?;
        r.SetCurrentMediaType(stream, None, &audio_type(&MFAudioFormat_PCM)?)?;
        let mut out: Vec<i16> = Vec::new();
        while let Some((t, s)) = next(&r, stream)? {
            let at = (t.max(0) * RATE / SEC) as usize * 2;
            if at > out.len() + 64 {
                out.resize(at, 0);
            }
            out.extend(sample_bytes(&s)?.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])));
        }
        Ok(out)
    }
}

pub fn mix(tracks: &[Vec<i16>], gains: &[f32], from: usize, to: usize) -> Vec<i16> {
    (from..to)
        .map(|i| {
            let sum: f32 = tracks.iter().zip(gains).map(|(t, g)| t.get(i).copied().unwrap_or(0) as f32 * g).sum();
            sum.round().clamp(-32768.0, 32767.0) as i16
        })
        .collect()
}

/// Copies the video between `start` and `end` (seconds) and mixes the audio into one track.
/// Returns the real start, which is the keyframe at or before `start`.
pub fn export(src: &Path, dst: &Path, start: f64, end: f64, gains: &[f32]) -> Result<f64> {
    unsafe {
        let r = open(src)?;
        let tracks: Vec<Vec<i16>> = (0..audio_streams(&r)?.len()).map(|i| decode_track(src, i)).collect::<Result<_>>()?;
        r.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        r.SetStreamSelection(VIDEO, true)?;
        let video = r.GetNativeMediaType(VIDEO, 0)?;
        let (start, end) = ((start * SEC as f64) as i64, (end * SEC as f64) as i64);

        // The last keyframe that is not after the requested start.
        let mut t0 = 0;
        while let Some((t, s)) = next(&r, VIDEO)? {
            if t > start {
                break;
            }
            if s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0 {
                t0 = t;
            }
        }
        r.SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from(t0))?;

        let mut frames = Vec::new();
        while let Some((t, s)) = next(&r, VIDEO)? {
            if t >= end {
                break;
            }
            if frames.last().is_some_and(|f: &(i64, i64, bool, Vec<u8>)| t - t0 < f.0) {
                // B-frames, only in files from other programs.
                return Err(Error::new(MF_E_INVALIDMEDIATYPE, "Bu video başka bir programla kaydedilmiş, biçimi desteklenmiyor"));
            }
            if t >= t0 {
                let key = s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
                frames.push((t - t0, s.GetSampleDuration().unwrap_or(SEC / FPS as i64), key, sample_bytes(&s)?));
            }
        }
        let Some(last) = frames.last() else {
            return Err(Error::new(MF_E_INVALIDREQUEST, "Seçilen aralık boş"));
        };
        let length = last.0 + last.1;
        let at = |t: i64| (t * RATE / SEC) as usize * 2;
        let audio = if tracks.is_empty() { vec![] } else { vec![mix(&tracks, gains, at(t0), at(t0 + length))] };
        let mut w = Writer::new(dst, &video, audio)?;
        for (t, dur, key, data) in &frames {
            w.frame(data, *t, *dur, *key)?;
        }
        w.finish(dst)?;
        Ok(t0 as f64 / SEC as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_sps_and_pps_only() {
        let d = [0, 0, 0, 1, 9, 16, 0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 9, 9];
        assert_eq!(parameter_sets(&d), [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3]);
    }

    #[test]
    fn mix_applies_gains_and_clamps() {
        let t = [vec![100, 30000, 10], vec![100, 30000]];
        assert_eq!(mix(&t, &[0.5, 2.0], 0, 3), [250, 32767, 5]);
        assert_eq!(mix(&t, &[0.0, 0.0], 0, 2), [0, 0]);
    }

    fn tone(hz: f32, level: f32, seconds: usize) -> Vec<i16> {
        (0..seconds * 96_000).map(|i| ((i / 2) as f32 / 48_000.0 * hz * std::f32::consts::TAU).sin() * level).map(|v| v as i16).collect()
    }
    /// Zero crossings per second of the left channel, about twice the frequency.
    fn crossings(pcm: &[i16]) -> usize {
        let left: Vec<i16> = pcm[48_000..144_000].iter().step_by(2).copied().collect();
        left.windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count()
    }
    fn peak(pcm: &[i16]) -> u16 {
        pcm.iter().map(|v| v.unsigned_abs()).max().unwrap_or(0)
    }

    /// Needs the hardware encoder and a desktop, so it records two real seconds.
    #[test]
    fn both_tracks_survive_save_and_export() {
        let _com = crate::Com::start();
        let shared = crate::Shared::new();
        let s = shared.clone();
        let worker = std::thread::spawn(move || {
            let _com = crate::Com::start();
            crate::capture::run(s)
        });
        std::thread::sleep(std::time::Duration::from_millis(3500));
        let packets = shared.video.lock().unwrap().snapshot();
        shared.quit.store(true, std::sync::atomic::Ordering::Relaxed);
        worker.join().unwrap();
        assert!(packets.len() > 150, "{} packets", packets.len());

        let dir = std::env::temp_dir().join("cs2-clip-test-mp4");
        std::fs::create_dir_all(&dir).unwrap();
        let (clip, edit) = (dir.join("clip.mp4"), dir.join("edit.mp4"));
        save(&clip, &packets, tone(440.0, 8000.0, 3), tone(1000.0, 100.0, 3)).unwrap();
        assert_eq!(audio_track_count(&clip).unwrap(), 2);
        let (a, b) = (decode_track(&clip, 0).unwrap(), decode_track(&clip, 1).unwrap());
        assert!((870..=890).contains(&crossings(&a)), "{} {}", crossings(&a), peak(&a));
        assert!(peak(&b) > 60, "quiet second track lost: peak {}", peak(&b));
        assert!((1980..=2020).contains(&crossings(&b)), "{}", crossings(&b));

        // A sound must come back at the time it went in.
        let mut click = vec![0i16; 3 * 96_000];
        click[96_000..105_600].copy_from_slice(&tone(1000.0, 8000.0, 1)[..9_600]);
        save(&edit, &packets, click, vec![]).unwrap();
        let onset = decode_track(&edit, 0).unwrap().iter().position(|v| v.unsigned_abs() > 2000).unwrap() as f64 / 96.0;
        assert!((onset - 1000.0).abs() < 5.0, "onset {onset} ms");

        // Hide the file's last track: what remains must be the system sound.
        let mut bytes = std::fs::read(&clip).unwrap();
        let last = bytes.windows(4).rposition(|w| w == b"trak").unwrap();
        bytes[last..last + 4].copy_from_slice(b"free");
        std::fs::write(&edit, bytes).unwrap();
        assert_eq!(audio_track_count(&edit).unwrap(), 1);
        assert!((870..=890).contains(&crossings(&decode_track(&edit, 0).unwrap())));

        // Only the second track, doubled.
        let start = export(&clip, &edit, 0.7, 2.4, &[0.0, 2.0]).unwrap();
        assert!(start <= 0.7 && start > 0.15, "{start}");
        assert_eq!(audio_track_count(&edit).unwrap(), 1);
        let m = decode_track(&edit, 0).unwrap();
        assert!((1980..=2020).contains(&crossings(&m)));
        assert!((150..260).contains(&peak(&m)), "{}", peak(&m));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
