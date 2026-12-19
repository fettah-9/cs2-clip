//! A plain window that fills itself with a WebView2 control.
use crate::editor::TITLE;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::Graphics::Gdi::CreateSolidBrush;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// Embedded so the program stays a single file.
const LOADER: &[u8] = include_bytes!("../lib/WebView2Loader.dll");
const BACKGROUND: COLORREF = COLORREF(0x1a1816);

type CreateEnvironment =
    unsafe extern "system" fn(PCWSTR, PCWSTR, *mut std::ffi::c_void, *mut std::ffi::c_void) -> HRESULT;

thread_local! {
    static CONTROL: RefCell<Option<ICoreWebView2Controller>> = const { RefCell::new(None) };
}

unsafe fn loader(dir: &Path) -> Result<CreateEnvironment> {
    let path = dir.join("WebView2Loader.dll");
    if std::fs::read(&path).ok().as_deref() != Some(LOADER) {
        std::fs::write(&path, LOADER)?;
    }
    let module = LoadLibraryW(&HSTRING::from(path.as_os_str()))?;
    let f = GetProcAddress(module, s!("CreateCoreWebView2EnvironmentWithOptions")).ok_or_else(Error::from_win32)?;
    Ok(std::mem::transmute::<unsafe extern "system" fn() -> isize, CreateEnvironment>(f))
}

unsafe fn fit(hwnd: HWND) {
    CONTROL.with_borrow(|c| {
        if let Some(c) = c {
            let mut r = RECT::default();
            let _ = GetClientRect(hwnd, &mut r);
            let _ = c.SetBounds(r);
        }
    });
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_SIZE => fit(hwnd),
        WM_SETFOCUS => CONTROL.with_borrow(|c| {
            if let Some(c) = c {
                let _ = c.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
            }
        }),
        WM_DPICHANGED => {
            let r = *(l.0 as *const RECT);
            let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
        }
        WM_DESTROY => {
            if let Some(c) = CONTROL.take() {
                let _ = c.Close();
            }
            PostQuitMessage(0);
        }
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    LRESULT(0)
}

/// Shows `url` and returns when the window is closed.
pub fn show(url: &str) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let dir = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("cs2-clip");
        std::fs::create_dir_all(&dir)?;
        let create = loader(&dir)?;

        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            hIcon: crate::icon(false),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: CreateSolidBrush(BACKGROUND),
            lpszClassName: w!("cs2-clip-editor"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let scale = |v: i32| v * GetDpiForSystem() as i32 / 96;
        let hwnd = CreateWindowExW(
            Default::default(),
            class.lpszClassName,
            TITLE,
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            scale(1100),
            scale(740),
            None,
            None,
            instance,
            None,
        )?;
        let dark = TRUE;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as _, 4);
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        let _ = SetForegroundWindow(hwnd);

        let loaded = load(hwnd, &dir, create, url);
        if !IsWindow(hwnd).as_bool() {
            return Ok(()); // closed while loading
        }
        loaded?;

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

unsafe fn load(hwnd: HWND, dir: &Path, create: CreateEnvironment, url: &str) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |code, env| {
        let _ = tx.send(code.and_then(|_| env.ok_or_else(|| E_POINTER.into())));
        Ok(())
    }));
    let data = HSTRING::from(dir.join("webview").as_os_str());
    create(PCWSTR::null(), PCWSTR(data.as_ptr()), std::ptr::null_mut(), handler.as_raw()).ok()?;
    let environment = wait(&rx)??;

    let (tx, rx) = mpsc::channel();
    let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |code, control| {
        let _ = tx.send(code.and_then(|_| control.ok_or_else(|| E_POINTER.into())));
        Ok(())
    }));
    environment.CreateCoreWebView2Controller(hwnd, &handler)?;
    let control = wait(&rx)??;

    if let Ok(c) = control.cast::<ICoreWebView2Controller2>() {
        let _ = c.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR { A: 255, R: 0x16, G: 0x18, B: 0x1a });
    }
    // A file dropped on the window would replace the page.
    if let Ok(c) = control.cast::<ICoreWebView2Controller4>() {
        let _ = c.SetAllowExternalDrop(FALSE);
    }
    let view = control.CoreWebView2()?;
    let settings = view.Settings()?;
    settings.SetAreDevToolsEnabled(false)?;
    settings.SetIsStatusBarEnabled(false)?;
    settings.SetIsZoomControlEnabled(false)?;
    CONTROL.set(Some(control.clone()));
    fit(hwnd);
    view.Navigate(&HSTRING::from(url))?;
    let _ = control.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
    Ok(())
}

/// Pumps messages until the callback delivers its result.
unsafe fn wait<T>(rx: &mpsc::Receiver<T>) -> Result<T> {
    let mut msg = MSG::default();
    loop {
        if let Ok(v) = rx.try_recv() {
            return Ok(v);
        }
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            // Closed before it finished loading.
            return Err(E_ABORT.into());
        }
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
}
