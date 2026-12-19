//! The setup file is this same program under a name containing "Setup".
//! It installs for the current user only, so it needs no administrator rights.
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Registry::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const EXE: &str = "CS2 Clip.exe";
const LINK: &str = "CS2 Clip.lnk";
const UNINSTALL_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\CS2 Clip");

type Outcome = std::result::Result<(), String>;

pub fn is_setup() -> bool {
    std::env::current_exe().is_ok_and(|p| p.file_stem().is_some_and(|n| n.to_string_lossy().to_lowercase().contains("setup")))
}

fn ask(text: &str, kind: MESSAGEBOX_STYLE) -> bool {
    let r = unsafe { MessageBoxW(None, &HSTRING::from(text), w!("CS2 Clip Kurulumu"), kind | MB_SETFOREGROUND) };
    r == IDYES || r == IDOK
}

fn folder(id: &GUID) -> Option<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s.map(PathBuf::from)
    }
}

fn install_dir() -> std::result::Result<PathBuf, String> {
    Ok(folder(&FOLDERID_LocalAppData).ok_or("Kullanıcı klasörü bulunamadı.")?.join("Programs").join("CS2 Clip"))
}

fn links() -> Vec<PathBuf> {
    [FOLDERID_Programs, FOLDERID_Desktop].iter().filter_map(folder).map(|d| d.join(LINK)).collect()
}

/// Asks running windows to close. The recorder first finishes a clip it is writing.
fn close_running() {
    unsafe {
        if let Ok(h) = FindWindowW(w!("cs2-clip-editor"), None) {
            let _ = PostMessageW(h, WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        if let Ok(h) = FindWindowW(w!("cs2-clip"), None) {
            let _ = PostMessageW(h, WM_COMMAND, WPARAM(crate::CMD_QUIT), LPARAM(0));
        }
    }
}

/// Retries while the old program is still closing.
fn patiently<T>(mut f: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    for _ in 0..70 {
        match f() {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => std::thread::sleep(Duration::from_millis(500)),
            r => return r,
        }
    }
    f()
}

unsafe fn shortcut(link: &Path, target: &Path) -> Result<()> {
    let s: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
    s.SetPath(&HSTRING::from(target.as_os_str()))?;
    s.SetDescription(w!("CS2'de son 60 saniyeyi kaydeder"))?;
    s.cast::<IPersistFile>()?.Save(&HSTRING::from(link.as_os_str()), true)
}

unsafe fn register(exe: &Path) -> Result<()> {
    let text = |name: PCWSTR, value: String| {
        let v = HSTRING::from(value);
        RegSetKeyValueW(HKEY_CURRENT_USER, UNINSTALL_KEY, name, REG_SZ.0, Some(v.as_ptr() as _), (v.len() as u32 + 1) * 2).ok()
    };
    text(w!("DisplayName"), "CS2 Clip".into())?;
    text(w!("DisplayVersion"), env!("CARGO_PKG_VERSION").into())?;
    text(w!("DisplayIcon"), exe.display().to_string())?;
    text(w!("UninstallString"), format!("\"{}\" --uninstall", exe.display()))?;
    for name in [w!("NoModify"), w!("NoRepair")] {
        RegSetKeyValueW(HKEY_CURRENT_USER, UNINSTALL_KEY, name, REG_DWORD.0, Some(&1u32 as *const _ as _), 4).ok()?;
    }
    Ok(())
}

pub fn install() -> Outcome {
    let question = "CS2 Clip kurulsun mu?\n\n\
        CS2 açıkken ekranını, bilgisayarın sesini ve mikrofonunu son 60 saniye için RAM'de tutar. \
        Alt+F10'a basınca bunu bilgisayarına klip olarak kaydeder. CS2 kapalıyken kayıt yapmaz, internete bir şey göndermez.";
    if !ask(question, MB_YESNO | MB_ICONQUESTION) {
        return Ok(());
    }
    let _com = crate::Com::start();
    let failed = |e: std::io::Error| format!("Kurulamadı: {e}");
    let dir = install_dir()?;
    let exe = dir.join(EXE);
    std::fs::create_dir_all(&dir).map_err(failed)?;
    close_running();
    let me = std::env::current_exe().map_err(failed)?;
    let bytes = std::fs::read(me).map_err(failed)?;
    patiently(|| std::fs::write(&exe, &bytes)).map_err(failed)?;
    unsafe {
        for link in links() {
            shortcut(&link, &exe).map_err(|e| format!("Kısayol oluşturulamadı: {}", e.message()))?;
        }
        register(&exe).map_err(|e| format!("Kurulum kaydedilemedi: {}", e.message()))?;
    }
    Command::new(&exe).spawn().map_err(failed)?;
    ask(
        "Kuruldu ve çalışıyor. Simgesi saatin yanında: gri nokta CS2'yi bekler, kırmızı nokta kaydeder.\n\n\
         Oyunda Alt+F10: son 60 saniyeyi kaydeder.\nSimgeye çift tık: kliplerini açar.",
        MB_OK | MB_ICONINFORMATION,
    );
    Ok(())
}

pub fn uninstall() -> Outcome {
    if !ask("CS2 Clip kaldırılsın mı?\n\nKliplerin silinmez, Videolar\\CS2 Clips klasöründe kalır.", MB_YESNO | MB_ICONQUESTION) {
        return Ok(());
    }
    let dir = install_dir()?;
    close_running();
    for link in links() {
        let _ = std::fs::remove_file(link);
    }
    let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, UNINSTALL_KEY) };
    if let Some(data) = folder(&FOLDERID_LocalAppData).map(|d| d.join("cs2-clip")).filter(|d| d.is_dir()) {
        for _ in 0..10 {
            if std::fs::remove_dir_all(&data).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    ask("CS2 Clip kaldırıldı.", MB_OK | MB_ICONINFORMATION);
    // A running program cannot delete itself; the command waits for this one to end.
    // `rmdir` without /s removes the folder only if it is empty.
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let script = format!("/d /c \"ping -n 3 127.0.0.1 >nul & del \"{}\" & rmdir \"{}\"\"", dir.join(EXE).display(), dir.display());
    let _ = Command::new("cmd.exe").raw_arg(script).current_dir(std::env::temp_dir()).creation_flags(CREATE_NO_WINDOW).spawn();
    Ok(())
}
