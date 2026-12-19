//! In-memory buffers for the last N seconds. Times are QPC based, in 100 ns units.
use std::collections::VecDeque;
use std::sync::Arc;

pub const SEC: i64 = 10_000_000;
pub const RATE: i64 = 48_000;

#[derive(Clone)]
pub struct Packet {
    pub t: i64,
    pub key: bool,
    pub data: Arc<[u8]>,
}

/// Longer than a capture restart, so a short hiccup keeps the history.
const MAX_GAP: i64 = 10 * SEC;

/// Encoded video. Always starts on a keyframe and covers at least `span`.
pub struct VideoRing {
    q: VecDeque<Packet>,
    span: i64,
}

impl VideoRing {
    pub fn new(span: i64) -> Self {
        Self { q: VecDeque::new(), span }
    }
    pub fn clear(&mut self) {
        self.q = VecDeque::new(); // also returns the memory
    }
    pub fn push(&mut self, p: Packet) {
        // After sleep or a long outage the old picture no longer belongs to the last minute.
        if self.q.back().is_some_and(|b| p.t - b.t > MAX_GAP) {
            self.q.clear();
        }
        if self.q.is_empty() && !p.key {
            return;
        }
        let limit = p.t - self.span;
        let key = p.key;
        self.q.push_back(p);
        if !key {
            return;
        }
        // Drop the oldest group only while the next group still covers the span.
        while let Some(next) = self.q.iter().skip(1).position(|p| p.key) {
            if self.q[next + 1].t > limit {
                break;
            }
            self.q.drain(..next + 1);
        }
    }
    pub fn snapshot(&self) -> Vec<Packet> {
        self.q.iter().cloned().collect()
    }
}

/// Interleaved stereo 16-bit PCM placed on the same clock as the video.
pub struct PcmRing {
    q: VecDeque<i16>,
    start: i64,
    cap: i64,
}

/// Clock jitter below this many frames (20 ms) is ignored.
const TOLERANCE: i64 = 960;

pub fn to_frames(t: i64) -> i64 {
    (t as i128 * RATE as i128 / SEC as i128) as i64
}

impl PcmRing {
    pub fn new(span: i64) -> Self {
        Self { q: VecDeque::new(), start: 0, cap: to_frames(span) }
    }
    pub fn clear(&mut self) {
        self.q = VecDeque::new(); // also returns the memory
    }
    pub fn push(&mut self, t: i64, samples: &[i16]) {
        let at = to_frames(t);
        let mut samples = samples;
        if self.q.is_empty() {
            self.start = at;
        } else {
            let gap = at - (self.start + self.q.len() as i64 / 2);
            if gap > self.cap {
                self.q.clear();
                self.start = at;
            } else if gap > TOLERANCE {
                self.q.extend(std::iter::repeat(0).take(gap as usize * 2));
            } else if gap < -TOLERANCE {
                samples = &samples[((-gap) as usize * 2).min(samples.len())..];
            }
        }
        self.q.extend(samples);
        let extra = self.q.len() as i64 / 2 - self.cap;
        if extra > 0 {
            self.q.drain(..extra as usize * 2);
            self.start += extra;
        }
    }
    /// Exactly the requested range; anything not recorded is silence.
    pub fn range(&self, from: i64, to: i64) -> Vec<i16> {
        let (a, b) = (to_frames(from), to_frames(to));
        let mut out = vec![0i16; (b - a).max(0) as usize * 2];
        let end = self.start + self.q.len() as i64 / 2;
        let (s, e) = (a.max(self.start), b.min(end));
        if s < e {
            let src = self.q.range((s - self.start) as usize * 2..(e - self.start) as usize * 2);
            for (o, v) in out[(s - a) as usize * 2..].iter_mut().zip(src) {
                *o = *v;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill(frames: i64) -> VideoRing {
        let mut r = VideoRing::new(60 * SEC);
        for i in 0..frames {
            r.push(Packet { t: i * SEC / 60, key: i % 30 == 0, data: Arc::from([0u8].as_slice()) });
        }
        r
    }

    #[test]
    fn full_ring_starts_on_keyframe_and_covers_span() {
        let s = fill(60 * 200 + 17).snapshot();
        assert!(s[0].key);
        let len = s.last().unwrap().t - s[0].t;
        assert!(len >= 60 * SEC - SEC / 2 && len <= 61 * SEC, "{len}");
    }

    #[test]
    fn short_ring_keeps_everything() {
        let s = fill(300).snapshot();
        assert_eq!(s.len(), 300);
        assert!(s[0].key);
    }

    #[test]
    fn long_gap_starts_over_and_short_gap_does_not() {
        let key = |t| Packet { t, key: true, data: Arc::from([0u8].as_slice()) };
        let mut r = fill(600);
        r.push(key(13 * SEC));
        assert_eq!(r.snapshot().len(), 601);
        r.push(key(3600 * SEC));
        assert_eq!(r.snapshot().len(), 1);
    }

    #[test]
    fn leading_delta_frames_are_dropped() {
        let mut r = VideoRing::new(SEC);
        r.push(Packet { t: 0, key: false, data: Arc::from([0u8].as_slice()) });
        assert!(r.snapshot().is_empty());
    }

    #[test]
    fn gaps_become_silence() {
        let mut r = PcmRing::new(10 * SEC);
        r.push(0, &[5; 960]); // 10 ms
        r.push(SEC, &[7; 960]);
        let v = r.range(0, SEC + SEC / 100);
        assert_eq!(v.len(), (48_000 + 480) * 2);
        assert_eq!((v[0], v[959], v[960], v[95_999], v[96_000]), (5, 5, 0, 0, 7));
    }

    #[test]
    fn jitter_does_not_insert_silence() {
        let mut r = PcmRing::new(10 * SEC);
        r.push(0, &[5; 960]);
        r.push(SEC / 100 + SEC / 200, &[7; 960]);
        assert_eq!(r.q.len(), 1920);
    }

    #[test]
    fn range_outside_data_is_silent_and_ring_is_bounded() {
        let mut r = PcmRing::new(SEC);
        for i in 0..300 {
            r.push(i * SEC / 100, &[1; 960]);
        }
        assert_eq!(r.q.len(), 96_000);
        assert!(r.range(0, SEC).iter().all(|v| *v == 0));
        assert!(r.range(2 * SEC, 3 * SEC).iter().all(|v| *v == 1));
        assert_eq!(r.range(3 * SEC, 4 * SEC).len(), 96_000);
    }
}
