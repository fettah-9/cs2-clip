#![windows_subsystem = "windows"]
//! cs2-clip: saves the last 60 seconds on Alt+F10. `--editor` opens the clip window.
mod audio;
mod capture;
mod editor;
mod encoder;
mod mp4;
mod ring;
mod setup;
mod window;

use ring::{PcmRing, VideoRing, SEC};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicIsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Diagnostics::Debug::MessageBeep;
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Performance::*;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const WIDTH: u32 = 1920;
pub const HEIGHT: u32 = 1080;
pub const FPS: u32 = 60;
pub const GOP: u32 = 30;
pub const BITRATE: u32 = 20_000_000;
const SPAN: i64 = 60 * SEC;

pub struct Shared {
    pub video: Mutex<VideoRing>,
    pub system: Mutex<PcmRing>,
    pub mic: Mutex<PcmRing>,
    pub paused: AtomicBool,
    /// CS2 is running. Nothing is captured otherwise.
    game: AtomicBool,
    pub quit: AtomicBool,
    /// GPU that produced the buffered video.
    pub adapter: AtomicI64,
    saving: AtomicBool,
    window: AtomicIsize,
    message: Mutex<String>,
}

impl Shared {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            video: Mutex::new(VideoRing::new(SPAN)),
            system: Mutex::new(PcmRing::new(SPAN + 5 * SEC)),
            mic: Mutex::new(PcmRing::new(SPAN + 5 * SEC)),
            paused: AtomicBool::new(false),
            game: AtomicBool::new(true),
            quit: AtomicBool::new(false),
            adapter: AtomicI64::new(0),
            saving: AtomicBool::new(false),
            window: AtomicIsize::new(0),
            message: Mutex::new(String::new()),
        })
    }
    fn start(self: &Arc<Self>) {
        let s = self.clone();
        std::thread::spawn(move || {
            let _com = Com::start();
            capture::run(s)
        });
        for source in [audio::Source::System, audio::Source::Mic] {
            let s = self.clone();
            std::thread::spawn(move || audio::run(s, source));
        }
    }
    pub fn idle(&self) -> bool {
        self.paused.load(Relaxed) || !self.game.load(Relaxed)
    }
    /// Starts and stops recording together with CS2.
    fn watch_game(self: &Arc<Self>) {
        self.game.store(false, Relaxed);
        let s = self.clone();
        std::thread::spawn(move || {
            while !s.quit.load(Relaxed) {
                let running = game_running();
                if s.game.swap(running, Relaxed) != running {
                    if !running {
                        // Let the capture threads stop before their memory is released.
                        std::thread::sleep(Duration::from_millis(500));
                    }
                    s.clear();
                    let _ = unsafe { PostMessageW(HWND(s.window.load(Relaxed) as _), WM_STATE, WPARAM(0), LPARAM(0)) };
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        });
    }
    fn clear(&self) {
        self.video.lock().unwrap().clear();
        self.system.lock().unwrap().clear();
        self.mic.lock().unwrap().clear();
    }
    /// Shows a tray notification from any thread.
    pub fn report(&self, text: String) {
        eprintln!("{text}");
        *self.message.lock().unwrap() = text;
        let h = self.window.load(Relaxed);
        if h != 0 {
            let _ = unsafe { PostMessageW(HWND(h as _), WM_REPORT, WPARAM(0), LPARAM(0)) };
        }
    }
    /// Saves everything buffered up to this moment.
    fn save(&self, path: &Path) -> std::result::Result<f64, String> {
        if !self.game.load(Relaxed) {
            return Err("CS2 açık değil, kayıt yapılmıyor.".into());
        }
        let packets = self.video.lock().unwrap().snapshot();
        let (Some(first), Some(last)) = (packets.first(), packets.last()) else {
            return Err("Henüz kayıt yok, birkaç saniye bekle.".into());
        };
        if !self.paused.load(Relaxed) && now() - last.t > 2 * SEC {
            return Err("Ekran kaydı şu anda çalışmıyor, klip kaydedilmedi.".into());
        }
        // Audio arrives in 40 ms batches; let the final ones land.
        std::thread::sleep(Duration::from_millis(150));
        let (from, to) = (first.t, last.t + SEC / FPS as i64);
        let system = self.system.lock().unwrap().range(from, to);
        let mic = self.mic.lock().unwrap().range(from, to);
        mp4::save(path, &packets, system, mic).map_err(|e| format!("Klip kaydedilemedi: {}", e.message()))?;
        Ok((to - from) as f64 / SEC as f64)
    }
}

/// Looks for cs2.exe in the process list. The game itself is never opened.
fn game_running() -> bool {
    unsafe {
        let Ok(list) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return false };
        let mut p = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(list, &mut p).is_ok();
        let mut found = false;
        while more && !found {
            let name = p.szExeFile.split(|c| *c == 0).next().unwrap_or(&[]);
            found = String::from_utf16_lossy(name).eq_ignore_ascii_case("cs2.exe");
            more = Process32NextW(list, &mut p).is_ok();
        }
        let _ = CloseHandle(list);
        found
    }
}

/// COM and Media Foundation for the current thread.
pub struct Com;
impl Com {
    pub fn start() -> Self {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
        }
        Com
    }
}
impl Drop for Com {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

/// QPC time in 100 ns units, the same clock WASAPI reports.
pub fn now() -> i64 {
    static FREQ: OnceLock<i64> = OnceLock::new();
    unsafe {
        let f = *FREQ.get_or_init(|| {
            let mut f = 0;
            let _ = QueryPerformanceFrequency(&mut f);
            f
        });
        let mut c = 0;
        let _ = QueryPerformanceCounter(&mut c);
        (c as i128 * SEC as i128 / f as i128) as i64
    }
}

pub fn clips_dir() -> PathBuf {
    let videos = unsafe {
        SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DEFAULT, None).ok().map(|p| {
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as _));
            PathBuf::from(s)
        })
    };
    let dir = videos.unwrap_or_else(std::env::temp_dir).join("CS2 Clips");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// First free name: `base.mp4`, then `base_2.mp4`, and so on.
pub fn free_path(dir: &Path, base: &str) -> PathBuf {
    (1..).map(|n| dir.join(if n == 1 { format!("{base}.mp4") } else { format!("{base}_{n}.mp4") })).find(|p| !p.exists()).unwrap()
}

fn timestamp() -> String {
    let t = unsafe { GetLocalTime() };
    format!("{:04}-{:02}-{:02}_{:02}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

pub fn message_box(text: &str) {
    unsafe { MessageBoxW(None, &HSTRING::from(text), w!("CS2 Clip"), MB_ICONWARNING) };
}

/// Returns false when another instance already holds the name.
pub fn single_instance(name: PCWSTR) -> bool {
    unsafe {
        match CreateMutexW(None, false, name) {
            Ok(_) => {
                // The handle is never closed, so the name is held until the process ends.
                GetLastError() != ERROR_ALREADY_EXISTS
            }
            Err(_) => true,
        }
    }
}

const WM_TRAY: u32 = WM_APP + 1;
const WM_REPORT: u32 = WM_APP + 2;
const WM_STATE: u32 = WM_APP + 3;
const HOTKEY: i32 = 1;
const CMD_EDIT: usize = 1;
const CMD_FOLDER: usize = 2;
const CMD_PAUSE: usize = 3;
pub const CMD_QUIT: usize = 4;

static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();

fn fill(dst: &mut [u16], s: &str) {
    let mut v: Vec<u16> = s.encode_utf16().take(dst.len() - 1).collect();
    v.push(0);
    dst[..v.len()].copy_from_slice(&v);
}

/// A dot: red while recording, grey otherwise.
pub unsafe fn icon(idle: bool) -> HICON {
    const N: i32 = 32;
    let rgb: [u8; 3] = if idle { [150, 150, 150] } else { [60, 70, 235] };
    let mut px = Vec::with_capacity((N * N * 4) as usize);
    for y in 0..N {
        for x in 0..N {
            let d = (((2 * x + 1 - N).pow(2) + (2 * y + 1 - N).pow(2)) as f32).sqrt() / 2.0;
            let a = ((14.0 - d).clamp(0.0, 1.0) * 255.0) as u8;
            px.extend([rgb[0], rgb[1], rgb[2], a]);
        }
    }
    let mask = [0u8; (N * N / 8) as usize];
    CreateIcon(None, N, N, 1, 32, mask.as_ptr(), px.as_ptr()).unwrap_or_default()
}

unsafe fn tray(hwnd: HWND, action: NOTIFY_ICON_MESSAGE, info: Option<&str>) {
    let paused = SHARED.get().is_some_and(|s| s.paused.load(Relaxed));
    let mut d = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: icon(SHARED.get().is_some_and(|s| s.idle())),
        ..Default::default()
    };
    let tip = if paused {
        "CS2 Clip: duraklatıldı"
    } else if SHARED.get().is_some_and(|s| s.idle()) {
        "CS2 Clip: CS2'nin açılmasını bekliyor"
    } else {
        "CS2 Clip: Alt+F10 son 60 saniyeyi kaydeder"
    };
    fill(&mut d.szTip, tip);
    if let Some(text) = info {
        d.uFlags |= NIF_INFO;
        d.dwInfoFlags = NIIF_WARNING;
        fill(&mut d.szInfoTitle, "CS2 Clip");
        fill(&mut d.szInfo, text);
    }
    let _ = Shell_NotifyIconW(action, &d);
    let _ = DestroyIcon(d.hIcon);
}

fn save_clip(shared: &Arc<Shared>) {
    if shared.saving.swap(true, Relaxed) {
        return;
    }
    let s = shared.clone();
    std::thread::spawn(move || {
        let _com = Com::start();
        let r = s.save(&free_path(&clips_dir(), &timestamp()));
        s.saving.store(false, Relaxed);
        match r {
            Ok(_) => {
                let _ = unsafe { MessageBeep(MB_OK) };
            }
            Err(e) => s.report(e),
        }
    });
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    static TASKBAR: OnceLock<u32> = OnceLock::new();
    let taskbar = *TASKBAR.get_or_init(|| RegisterWindowMessageW(w!("TaskbarCreated")));
    let Some(shared) = SHARED.get() else { return DefWindowProcW(hwnd, msg, w, l) };
    match msg {
        WM_HOTKEY => save_clip(shared),
        WM_REPORT => {
            let text = shared.message.lock().unwrap().clone();
            tray(hwnd, NIM_MODIFY, Some(&text));
        }
        WM_STATE => tray(hwnd, NIM_MODIFY, None),
        WM_TRAY => match l.0 as u32 {
            WM_RBUTTONUP => menu(hwnd, shared),
            WM_LBUTTONDBLCLK => open_editor(),
            _ => {}
        },
        WM_COMMAND => match w.0 & 0xffff {
            CMD_EDIT => open_editor(),
            CMD_FOLDER => open_folder(),
            CMD_PAUSE => {
                let paused = !shared.paused.load(Relaxed);
                shared.paused.store(paused, Relaxed);
                if !paused {
                    shared.clear();
                }
                tray(hwnd, NIM_MODIFY, None);
            }
            CMD_QUIT => {
                let _ = DestroyWindow(hwnd);
            }
            _ => {}
        },
        WM_DESTROY => {
            tray(hwnd, NIM_DELETE, None);
            shared.quit.store(true, Relaxed);
            PostQuitMessage(0);
        }
        // Explorer restarted and lost our icon.
        m if m == taskbar => tray(hwnd, NIM_ADD, None),
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    LRESULT(0)
}

unsafe fn menu(hwnd: HWND, shared: &Shared) {
    let Ok(m) = CreatePopupMenu() else { return };
    let pause = if shared.paused.load(Relaxed) { w!("Devam et") } else { w!("Duraklat") };
    let _ = AppendMenuW(m, MF_STRING, CMD_EDIT, w!("Düzenle"));
    let _ = AppendMenuW(m, MF_STRING, CMD_FOLDER, w!("Klasörü aç"));
    let _ = AppendMenuW(m, MF_STRING, CMD_PAUSE, pause);
    let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(m, MF_STRING, CMD_QUIT, w!("Çıkış"));
    let mut p = POINT::default();
    let _ = GetCursorPos(&mut p);
    let _ = SetForegroundWindow(hwnd);
    let _ = TrackPopupMenu(m, TPM_RIGHTBUTTON, p.x, p.y, 0, hwnd, None);
    let _ = DestroyMenu(m);
}

fn open_editor() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe).arg("--editor").spawn();
    }
}

pub fn open_folder() {
    let dir = HSTRING::from(clips_dir().as_os_str());
    unsafe { ShellExecuteW(None, w!("open"), &dir, None, None, SW_SHOWNORMAL) };
}

fn recorder() -> Result<()> {
    if !single_instance(w!("Local\\cs2-clip-recorder")) {
        message_box("CS2 Clip zaten çalışıyor. Simgesi saatin yanında.");
        return Ok(());
    }
    unsafe {
        let shared = SHARED.get_or_init(Shared::new);
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: w!("cs2-clip"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(Default::default(), class.lpszClassName, w!("CS2 Clip"), WS_OVERLAPPED, 0, 0, 0, 0, None, None, instance, None)?;
        shared.game.store(false, Relaxed);
        tray(hwnd, NIM_ADD, None);
        shared.window.store(hwnd.0 as isize, Relaxed);
        if RegisterHotKey(hwnd, HOTKEY, MOD_ALT | MOD_NOREPEAT, VK_F10.0 as u32).is_err() {
            shared.report("Alt+F10 başka bir programda kullanılıyor (NVIDIA olabilir). Orada kapatıp CS2 Clip'i yeniden aç.".into());
        }
        shared.watch_game();
        shared.start();
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        // Finish a clip that is still being written.
        for _ in 0..300 {
            if !shared.saving.load(Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // Let the threads release the GPU and audio devices.
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

/// `--record <seconds> <file>`: records without the tray, for checks.
fn record_once(seconds: u64, path: &Path) -> std::result::Result<(), String> {
    let _com = Com::start();
    let shared = Shared::new();
    shared.start();
    std::thread::sleep(Duration::from_secs(seconds));
    let packets = shared.video.lock().unwrap().snapshot();
    let started = now();
    let length = shared.save(path)?;
    println!(
        "{} | {} kare, {} keyframe, {length:.2} sn, kayıt {} ms, {} ses kanalı",
        encoder::ENCODER_NAME.get().map_or("?", |s| s),
        packets.len(),
        packets.iter().filter(|p| p.key).count(),
        (now() - started) / 10_000,
        mp4::audio_track_count(path).map_err(|e| e.message())?,
    );
    let worst = packets.windows(2).map(|w| w[1].t - w[0].t).max().unwrap_or(0);
    println!("en uzun kare aralığı {:.1} ms", worst as f64 / 10_000.0);
    for (i, name) in ["sistem", "mikrofon"].iter().enumerate() {
        let pcm = mp4::decode_track(path, i).map_err(|e| e.message())?;
        let peak = pcm.iter().map(|v| v.unsigned_abs()).max().unwrap_or(0);
        println!("{name}: {:.2} sn, tepe {peak}", pcm.len() as f64 / 96_000.0);
    }
    shared.quit.store(true, Relaxed);
    std::thread::sleep(Duration::from_millis(700));
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let r = match args.as_slice() {
        ["--uninstall"] => setup::uninstall(),
        [] if setup::is_setup() => setup::install(),
        ["--editor"] => editor::run(true),
        ["--serve"] => editor::run(false),
        ["--record", seconds, path] => record_once(seconds.parse().unwrap_or(10), Path::new(path)),
        _ => recorder().map_err(|e| e.message()),
    };
    if let Err(e) = r {
        eprintln!("{e}");
        if !args.first().is_some_and(|a| *a == "--record" || *a == "--serve") {
            message_box(&e);
        }
        std::process::exit(1);
    }
}
