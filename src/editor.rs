//! Clip window: a page served on 127.0.0.1 and shown in our own window (see window.rs).
//! Every request needs the random token, so other programs' web pages cannot reach the clips.
use crate::{clips_dir, free_path, mp4, open_folder, single_instance, window, Com};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};
use windows::core::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const PAGE: &str = include_str!("editor.html");
pub const TITLE: PCWSTR = w!("CS2 Clip Düzenleyici");
/// Marks exported clips; kept when they are renamed.
const EDITED: &str = "_duzenlendi";
/// Video is sent in pieces so thumbnails do not hold connections open.
const PIECE: u64 = 2 << 20;

struct Server {
    dir: PathBuf,
    token: String,
    host: String,
    /// Held during an export: one at a time, and the program waits for it before exiting.
    exporting: Mutex<()>,
}

type Failure = (u16, String);
type Reply = std::result::Result<Response, Failure>;

#[derive(Debug)]
struct Response {
    status: u16,
    kind: &'static str,
    extra: String,
    body: Vec<u8>,
}

fn ok(kind: &'static str, body: impl Into<Vec<u8>>) -> Reply {
    Ok(Response { status: 200, kind, extra: String::new(), body: body.into() })
}

pub fn run(show: bool) -> std::result::Result<(), String> {
    if show && !single_instance(w!("Local\\cs2-clip-editor")) {
        unsafe {
            if let Ok(h) = FindWindowW(None, TITLE) {
                if IsIconic(h).as_bool() {
                    let _ = ShowWindow(h, SW_RESTORE);
                }
                let _ = SetForegroundWindow(h);
            }
        }
        return Ok(());
    }
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let host = listener.local_addr().map_err(|e| e.to_string())?.to_string();
    let token = GUID::new().map_err(|e| e.message())?.to_u128();
    let server = Arc::new(Server { dir: clips_dir(), token: format!("{token:032x}"), host, exporting: Mutex::new(()) });
    let closing = server.clone();
    let url = format!("http://{}/?k={}", server.host, server.token);
    let accept = move || {
        for stream in listener.incoming().flatten() {
            let s = server.clone();
            std::thread::spawn(move || {
                let _com = Com::start();
                let _ = s.serve(stream);
            });
        }
    };
    if !show {
        println!("{url}");
        accept();
        return Ok(());
    }
    std::thread::spawn(accept);

    let r = window::show(&url).map_err(|e| format!("Düzenleyici açılamadı: {}", e.message()));
    drop(closing.exporting.lock());
    r
}

/// Percent and plus decoding for query strings.
fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        let hex = b.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
        match (b[i], hex) {
            (b'%', Some(v)) => {
                out.push(v);
                i += 2;
            }
            (b'+', _) => out.push(b' '),
            (c, _) => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn json(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' | '\\' => o.extend(['\\', c]),
            c if (c as u32) < 32 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o + "\""
}

/// A plain file name stem that Windows accepts.
fn valid_stem(s: &str) -> bool {
    let device = s.split('.').next().unwrap_or("").trim_end().to_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&device.as_str())
        || (device.len() == 4 && (device.starts_with("COM") || device.starts_with("LPT")) && device.ends_with(|c: char| c.is_ascii_digit()));
    !s.trim().is_empty()
        && s.chars().count() <= 120
        && !s.starts_with(['.', ' '])
        && !s.ends_with(['.', ' '])
        && !s.chars().any(|c| c.is_control() || "\\/:*?\"<>|".contains(c))
        && !reserved
}

struct Request {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    host: String,
    range: Option<(u64, Option<u64>)>,
}

impl Request {
    fn read(stream: &TcpStream) -> Option<Self> {
        let mut lines = BufReader::new(stream.take(32 << 10)).lines();
        let first = lines.next()?.ok()?;
        let mut parts = first.split(' ');
        let (method, target) = (parts.next()?.to_string(), parts.next()?);
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let mut r = Request {
            method,
            path: decode(path),
            query: query.split('&').filter_map(|p| p.split_once('=')).map(|(k, v)| (decode(k), decode(v))).collect(),
            host: String::new(),
            range: None,
        };
        for line in lines {
            let line = line.ok()?;
            if line.is_empty() {
                return Some(r);
            }
            let Some((k, v)) = line.split_once(':') else { continue };
            match k.to_ascii_lowercase().as_str() {
                "host" => r.host = v.trim().to_string(),
                "range" => {
                    r.range = v.trim().strip_prefix("bytes=").and_then(|v| v.split_once('-')).and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok())));
                }
                _ => {}
            }
        }
        None
    }
    fn arg(&self, k: &str) -> &str {
        self.query.iter().find(|(q, _)| q == k).map_or("", |(_, v)| v)
    }
    fn number(&self, k: &str) -> std::result::Result<f64, Failure> {
        self.arg(k).parse::<f64>().ok().filter(|v| v.is_finite()).ok_or((400, format!("Geçersiz değer: {k}")))
    }
}

impl Server {
    fn serve(&self, mut stream: TcpStream) -> std::io::Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let Some(req) = Request::read(&stream) else { return Ok(()) };
        let r = self.route(&req).unwrap_or_else(|(status, text)| Response {
            status,
            kind: "text/plain; charset=utf-8",
            extra: String::new(),
            body: text.into_bytes(),
        });
        write!(
            stream,
            "HTTP/1.1 {} X\r\nContent-Type: {}\r\nContent-Length: {}\r\n{}Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
            r.status,
            r.kind,
            r.body.len(),
            r.extra
        )?;
        stream.write_all(&r.body)?;
        stream.flush()
    }

    fn route(&self, q: &Request) -> Reply {
        if q.host != self.host || q.arg("k") != self.token {
            return Err((403, "Erişim yok".into()));
        }
        let clip = || self.clip(q.arg("name"));
        match (q.method.as_str(), q.path.as_str()) {
            ("GET", "/") => ok("text/html; charset=utf-8", PAGE),
            ("GET", "/clips") => ok("application/json", self.list()),
            ("GET", "/video") => video(&clip()?, q.range),
            ("GET", "/tracks") => ok("application/json", mp4::audio_track_count(&clip()?).map_err(failed)?.to_string()),
            ("GET", "/audio") => {
                let pcm = mp4::decode_track(&clip()?, q.number("track")? as usize).map_err(failed)?;
                ok("audio/wav", wav(&pcm))
            }
            ("POST", "/export") => {
                let src = clip()?;
                let (start, end) = (q.number("start")?.max(0.0), q.number("end")?);
                let gains: Vec<f32> = q.arg("gains").split(',').filter_map(|g| g.parse::<f32>().ok()).map(|g| g.clamp(0.0, 2.0)).collect();
                let _one = self.exporting.lock();
                if end <= start {
                    return Err((400, "Seçilen aralık boş".into()));
                }
                let stem = src.file_stem().unwrap_or_default().to_string_lossy().into_owned();
                let base = stem.split(EDITED).next().unwrap_or(&stem);
                let dst = free_path(&self.dir, &format!("{base}{EDITED}"));
                mp4::export(&src, &dst, start, end, &gains).map_err(failed)?;
                ok("application/json", json(&name_of(&dst)))
            }
            ("POST", "/rename") => {
                let src = clip()?;
                let mut stem = q.arg("to").trim().to_string();
                if !valid_stem(&stem) {
                    return Err((400, "Bu ad kullanılamaz. Şu karakterler olmaz: \\ / : * ? \" < > |".into()));
                }
                if name_of(&src).contains(EDITED) && !stem.contains(EDITED) {
                    stem += EDITED;
                }
                let dst = self.dir.join(format!("{stem}.mp4"));
                if dst.exists() && name_of(&dst).to_lowercase() != name_of(&src).to_lowercase() {
                    return Err((409, "Bu adda bir klip zaten var.".into()));
                }
                std::fs::rename(&src, &dst).map_err(|e| (500, format!("Ad değiştirilemedi: {e}")))?;
                ok("application/json", json(&name_of(&dst)))
            }
            ("POST", "/delete") => {
                recycle(&clip()?)?;
                ok("application/json", "true")
            }
            ("POST", "/folder") => {
                open_folder();
                ok("application/json", "true")
            }
            _ => Err((404, "Bulunamadı".into())),
        }
    }

    /// Only existing .mp4 files directly inside the clips folder.
    fn clip(&self, name: &str) -> std::result::Result<PathBuf, Failure> {
        let path = self.dir.join(name);
        let plain = name.to_lowercase().ends_with(".mp4") && !name.contains(['/', '\\', ':']);
        if plain && path.is_file() {
            Ok(path)
        } else {
            Err((404, "Klip bulunamadı".into()))
        }
    }

    fn list(&self) -> String {
        let mut v: Vec<(u64, u64, String)> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let m = e.metadata().ok()?;
                let t = m.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64;
                (m.is_file() && name.to_lowercase().ends_with(".mp4")).then_some((t, m.len(), name))
            })
            .collect();
        v.sort_by(|a, b| b.cmp(a));
        let items: Vec<String> = v
            .iter()
            .map(|(t, size, n)| format!("{{\"name\":{},\"time\":{t},\"size\":{size},\"edited\":{}}}", json(n), n.contains(EDITED)))
            .collect();
        format!("[{}]", items.join(","))
    }
}

fn failed(e: Error) -> Failure {
    (500, format!("İşlem başarısız: {}", e.message()))
}

fn name_of(p: &Path) -> String {
    p.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

fn video(path: &Path, range: Option<(u64, Option<u64>)>) -> Reply {
    let io = |e: std::io::Error| (500, e.to_string());
    let mut f = std::fs::File::open(path).map_err(io)?;
    let size = f.metadata().map_err(io)?.len();
    let (from, to) = range.unwrap_or((0, None));
    if from >= size {
        return Ok(Response { status: 416, kind: "text/plain", extra: format!("Content-Range: bytes */{size}\r\n"), body: vec![] });
    }
    let to = to.unwrap_or(u64::MAX).min(size - 1).min(from + PIECE - 1);
    if to < from {
        return Err((400, "Geçersiz aralık".into()));
    }
    let mut body = vec![0; (to - from + 1) as usize];
    f.seek(SeekFrom::Start(from)).map_err(io)?;
    f.read_exact(&mut body).map_err(io)?;
    let extra = format!("Accept-Ranges: bytes\r\nContent-Range: bytes {from}-{to}/{size}\r\n");
    Ok(Response { status: 206, kind: "video/mp4", extra, body })
}

fn wav(pcm: &[i16]) -> Vec<u8> {
    let n = pcm.len() as u32 * 2;
    let mut v = Vec::with_capacity(n as usize + 44);
    v.extend(b"RIFF");
    v.extend((n + 36).to_le_bytes());
    v.extend(b"WAVEfmt ");
    v.extend(16u32.to_le_bytes());
    v.extend(1u16.to_le_bytes());
    v.extend(2u16.to_le_bytes());
    v.extend(48_000u32.to_le_bytes());
    v.extend(192_000u32.to_le_bytes());
    v.extend(4u16.to_le_bytes());
    v.extend(16u16.to_le_bytes());
    v.extend(b"data");
    v.extend(n.to_le_bytes());
    v.extend(pcm.iter().flat_map(|s| s.to_le_bytes()));
    v
}

fn recycle(path: &Path) -> std::result::Result<(), Failure> {
    let mut from: Vec<u16> = path.to_string_lossy().encode_utf16().collect();
    from.extend([0, 0]);
    // Windows asks first when a file cannot go to the bin and would be lost for good.
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_WANTNUKEWARNING | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        ..Default::default()
    };
    let r = unsafe { SHFileOperationW(&mut op) };
    if r == 0 && !op.fAnyOperationsAborted.as_bool() {
        Ok(())
    } else {
        Err((500, "Klip silinemedi. Başka bir program açık tutuyor olabilir.".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(test: &str) -> Server {
        let dir = std::env::temp_dir().join(format!("cs2-clip-test-{test}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.mp4"), b"0123456789").unwrap();
        std::fs::write(dir.join("gizli.txt"), b"x").unwrap();
        Server { dir, token: "t".into(), host: "h".into(), exporting: Mutex::new(()) }
    }
    fn get(s: &Server, host: &str, path: &str, query: &[(&str, &str)]) -> u16 {
        let q = Request {
            method: "GET".into(),
            path: path.into(),
            query: query.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(),
            host: host.into(),
            range: None,
        };
        s.route(&q).map_or_else(|e| e.0, |r| r.status)
    }

    #[test]
    fn token_and_host_are_required() {
        let s = server("token");
        assert_eq!(get(&s, "h", "/clips", &[("k", "t")]), 200);
        assert_eq!(get(&s, "h", "/clips", &[]), 403);
        assert_eq!(get(&s, "evil.com", "/clips", &[("k", "t")]), 403);
    }

    #[test]
    fn only_clips_in_the_folder_are_served() {
        let s = server("folder");
        assert_eq!(get(&s, "h", "/video", &[("k", "t"), ("name", "a.mp4")]), 206);
        for n in ["../a.mp4", "..\\cs2-clip-test-folder\\a.mp4", "C:\\a.mp4", "gizli.txt", "a.mp4:x.mp4", ""] {
            assert_eq!(get(&s, "h", "/video", &[("k", "t"), ("name", n)]), 404, "{n}");
        }
    }

    #[test]
    fn ranges() {
        let p = server("ranges").dir.join("a.mp4");
        assert_eq!(video(&p, Some((2, Some(4)))).unwrap().body, b"234");
        assert_eq!(video(&p, Some((8, None))).unwrap().body, b"89");
        assert_eq!(video(&p, Some((10, None))).unwrap().status, 416);
    }

    #[test]
    fn names() {
        assert!(valid_stem("mirage 4k çok iyi") && valid_stem("1v3.son"));
        for n in ["", " ", "a/b", "a\\b", "a:b", "con", "COM1", "nul.x", "a.", "..", "a\"b"] {
            assert!(!valid_stem(n), "{n}");
        }
        assert_eq!(decode("%C3%A7+a%"), "ç a%");
        assert_eq!(json("a\"\\\n"), "\"a\\\"\\\\\\u000a\"");
    }
}
