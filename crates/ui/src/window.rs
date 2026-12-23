//! Native Win32 RAII top-level window for the `frame-ui` desktop manager.
//!
//! Provides authentic Windows 11 framing (dark DWM titlebar, rounded corners, Mica backdrop hint,
//! live system accent color detection, mixed-DPI `WM_DPICHANGED` handling, zero-latency
//! `MsgWaitForMultipleObjectsEx` waking, flicker-free minimize/restore/maximize synchronization,
//! and native `IFileOpenDialog` folder picker).

use std::cell::{Cell, RefCell};
use std::mem::size_of;
use std::num::NonZeroIsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use raw_window_handle::{
    HandleError, HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle,
};
use windows::Win32::Foundation::{
    COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_SYSTEMBACKDROP_TYPE,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DwmGetColorizationColor,
    DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::CreateSolidBrush;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FILEOPENDIALOGOPTIONS, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST,
    FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CreateIconFromResourceEx, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetClientRect, GetWindowLongPtrW, HICON,
    ICON_BIG, ICON_SMALL, IDC_ARROW, IDI_APPLICATION, IsIconic, LR_DEFAULTCOLOR, LoadCursorW,
    LoadIconW, MINMAXINFO, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
    PeekMessageW, QS_ALLINPUT, RegisterClassW, SIZE_MAXIMIZED, SIZE_MINIMIZED, SIZE_RESTORED,
    SW_RESTORE, SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW, SetForegroundWindow,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, UnregisterClassW,
    WINDOW_EX_STYLE, WM_ACTIVATE, WM_CLOSE, WM_DPICHANGED, WM_EXITSIZEMOVE, WM_GETMINMAXINFO,
    WM_SETFOCUS, WM_SETICON, WM_SIZE, WNDCLASSW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};
use windows::core::{BOOL, PCWSTR};

use crate::accent::{WindowsAccentPalette, accent_from_rgb};
use crate::i18n::tr_or;
use crate::protocol::APP_LOGO_PNG;

static NEXT_UI_CLASS_ID: AtomicUsize = AtomicUsize::new(1);

const MIN_WINDOW_WIDTH: i32 = 960;
const MIN_WINDOW_HEIGHT: i32 = 640;
const DWMWCP_ROUND_VAL: u32 = 2;
const DWMSBT_MAINWINDOW_VAL: u32 = 2;
const WA_INACTIVE: usize = 0;

/// Lifecycle sync event emitted by [`UiWindow`] for the hosted WebView2 controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowSyncEvent {
    /// Window was minimized to the taskbar (hide WebView2 surface cleanly).
    Minimized,
    /// Window is visible and sized to `(width, height)` (ensure WebView2 is visible and aligned).
    VisibleSized(u32, u32),
}

type ResizeCallback = Box<dyn Fn(u32, u32)>;

struct UiWindowState {
    close_requested: Cell<bool>,
    minimized: Cell<bool>,
    needs_sync: Cell<bool>,
    last_size: Cell<(u32, u32)>,
    live_resize: RefCell<Option<ResizeCallback>>,
}

/// RAII wrapper around a Win32 `HICON` created from embedded PNG bytes.
struct OwnedIcon(HICON);

impl OwnedIcon {
    fn from_png(png: &[u8], size: i32) -> Option<Self> {
        // SAFETY: Windows Vista+ decodes PNG buffers passed to `CreateIconFromResourceEx`.
        unsafe { CreateIconFromResourceEx(png, true, 0x0003_0000, size, size, LR_DEFAULTCOLOR) }
            .ok()
            .map(Self)
    }
}

impl Drop for OwnedIcon {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` was created via `CreateIconFromResourceEx` and owned exclusively here.
            unsafe {
                let _ = DestroyIcon(self.0);
            }
        }
    }
}

/// Top-level native Windows window hosting the `frame-ui` WebView2 interface.
pub struct UiWindow {
    hwnd: HWND,
    hinstance: HINSTANCE,
    class_name_wide: Vec<u16>,
    _icon_big: Option<OwnedIcon>,
    _icon_small: Option<OwnedIcon>,
    state: Box<UiWindowState>,
}

impl UiWindow {
    /// Creates and shows a native Windows 11 dark-themed desktop window.
    pub fn new(title: &str, width: i32, height: i32) -> Result<Self, String> {
        // SAFETY: `GetModuleHandleW(None)` retrieves the calling module handle.
        let hmodule = unsafe { GetModuleHandleW(None) }
            .map_err(|e| format!("GetModuleHandleW(ui) failed: {e}"))?;
        let hinstance = HINSTANCE(hmodule.0);

        let class_id = NEXT_UI_CLASS_ID.fetch_add(1, Ordering::Relaxed);
        let class_name_wide = encode_wide(&format!("FrameRustUiWindow_{class_id}"));
        let title_wide = encode_wide(title);

        let icon_big = OwnedIcon::from_png(APP_LOGO_PNG, 48);
        let icon_small = OwnedIcon::from_png(APP_LOGO_PNG, 16);

        // SAFETY: Standard Win32 cursor, fallback icon, and solid `#202020` Windows 11 dark brush.
        let (cursor, fallback_icon, bg_brush) = unsafe {
            let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
            let icon = LoadIconW(None, IDI_APPLICATION).unwrap_or_default();
            let bg = CreateSolidBrush(COLORREF(0x0020_2020));
            (cursor, icon, bg)
        };
        let class_icon = icon_big.as_ref().map_or(fallback_icon, |i| i.0);

        let wc = WNDCLASSW {
            lpfnWndProc: Some(ui_wnd_proc),
            hInstance: hinstance,
            hCursor: cursor,
            hIcon: class_icon,
            hbrBackground: bg_brush,
            lpszClassName: PCWSTR::from_raw(class_name_wide.as_ptr()),
            ..Default::default()
        };

        // SAFETY: `wc` holds a valid window procedure and NUL-terminated UTF-16 class name.
        let atom = unsafe { RegisterClassW(&wc) };
        if atom == 0 {
            return Err("RegisterClassW(ui) failed".to_string());
        }

        let state = Box::new(UiWindowState {
            close_requested: Cell::new(false),
            minimized: Cell::new(false),
            needs_sync: Cell::new(false),
            last_size: Cell::new((
                width.max(MIN_WINDOW_WIDTH) as u32,
                height.max(MIN_WINDOW_HEIGHT) as u32,
            )),
            live_resize: RefCell::new(None),
        });

        // SAFETY: Creating an overlapped top-level desktop window using our registered class.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR::from_raw(class_name_wide.as_ptr()),
                PCWSTR::from_raw(title_wide.as_ptr()),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                width.max(MIN_WINDOW_WIDTH),
                height.max(MIN_WINDOW_HEIGHT),
                None,
                None,
                Some(hinstance),
                None,
            )
        }
        .map_err(|e| {
            // SAFETY: Roll back class registration if window creation fails.
            unsafe {
                let _ =
                    UnregisterClassW(PCWSTR::from_raw(class_name_wide.as_ptr()), Some(hinstance));
            }
            format!("CreateWindowExW(ui) failed: {e}")
        })?;

        let state_ptr = (&*state) as *const UiWindowState as isize;
        // SAFETY: `state` is heap-boxed and remains valid until after `DestroyWindow` in `Drop`.
        unsafe {
            let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr);
        }

        apply_windows11_frame_styling(hwnd);

        // Attach high-DPI custom logo icons to both titlebar (`ICON_SMALL`) and taskbar/Alt-Tab (`ICON_BIG`).
        if let Some(ref big) = icon_big {
            // SAFETY: `hwnd` is live and `big.0` lives inside `UiWindow` for its entire lifetime.
            unsafe {
                let _ = SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_BIG as usize)),
                    Some(LPARAM(big.0.0 as isize)),
                );
            }
        }
        if let Some(ref small) = icon_small {
            // SAFETY: `hwnd` is live and `small.0` lives inside `UiWindow` for its entire lifetime.
            unsafe {
                let _ = SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_SMALL as usize)),
                    Some(LPARAM(small.0.0 as isize)),
                );
            }
        }

        // SAFETY: Show and focus the newly created window.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
        }

        let win = Self {
            hwnd,
            hinstance,
            class_name_wide,
            _icon_big: icon_big,
            _icon_small: icon_small,
            state,
        };
        let (cw, ch) = win.client_size();
        win.state.last_size.set((cw, ch));
        Ok(win)
    }

    /// Registers a synchronous `WM_SIZE` callback so WebView2 resizes smoothly during modal edge drags.
    pub fn set_live_resize_handler(&self, cb: Box<dyn Fn(u32, u32)>) {
        *self.state.live_resize.borrow_mut() = Some(cb);
    }

    /// Clears the live resize callback before tearing down child WebView2 resources.
    pub fn clear_live_resize_handler(&self) {
        *self.state.live_resize.borrow_mut() = None;
    }

    /// Returns the physical client area `(width, height)` in pixels.
    #[must_use]
    pub fn client_size(&self) -> (u32, u32) {
        let mut rect = RECT::default();
        // SAFETY: `self.hwnd` is a valid live window owned by `Self`.
        let ok = unsafe { GetClientRect(self.hwnd, &mut rect) }.is_ok();
        if ok {
            (
                (rect.right - rect.left).max(1) as u32,
                (rect.bottom - rect.top).max(1) as u32,
            )
        } else {
            self.state.last_size.get()
        }
    }

    /// Returns `true` if the window is currently minimized (`IsIconic`) to the taskbar.
    #[must_use]
    pub fn is_minimized(&self) -> bool {
        // SAFETY: `IsIconic` queries the authoritative OS minimized state on our live `HWND`.
        unsafe { IsIconic(self.hwnd).as_bool() }
    }

    /// Restores (only if minimized) and brings this window to the foreground without un-maximizing it.
    pub fn focus(&self) {
        // SAFETY: `self.hwnd` is a valid top-level window owned by `Self`.
        unsafe {
            if IsIconic(self.hwnd).as_bool() {
                let _ = ShowWindow(self.hwnd, SW_RESTORE);
            } else {
                let _ = ShowWindow(self.hwnd, SW_SHOW);
            }
            let _ = SetForegroundWindow(self.hwnd);
        }
        self.state.minimized.set(false);
        self.state.needs_sync.set(true);
    }

    /// Pumps all pending Win32 messages on the current thread (non-blocking).
    pub fn pump_messages(&self) {
        let mut msg = MSG::default();
        // SAFETY: Standard thread-local non-blocking Win32 message pump for UI + WebView2.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    /// Returns `true` if the user clicked the window close button (`WM_CLOSE`).
    #[must_use]
    pub fn take_close_requested(&self) -> bool {
        self.state.close_requested.replace(false)
    }

    /// Returns the authoritative current [`WindowSyncEvent`] (`Minimized` or `VisibleSized(w, h)`)
    /// so the caller can reconcile WebView2 visibility and bounds level-triggered without ever
    /// missing a minimize, restore, maximize, Aero Snap, or `Win+D` transition.
    #[must_use]
    pub fn current_sync_state(&self) -> WindowSyncEvent {
        let _ = self.state.needs_sync.replace(false);
        if self.is_minimized() {
            WindowSyncEvent::Minimized
        } else {
            let mut rect = RECT::default();
            // SAFETY: `self.hwnd` is a valid live window owned by `Self`.
            let ok = unsafe { GetClientRect(self.hwnd, &mut rect) }.is_ok();
            let w = if ok {
                (rect.right - rect.left).max(0) as u32
            } else {
                0
            };
            let h = if ok {
                (rect.bottom - rect.top).max(0) as u32
            } else {
                0
            };
            if w == 0 || h == 0 {
                WindowSyncEvent::Minimized
            } else {
                self.state.last_size.set((w, h));
                WindowSyncEvent::VisibleSized(w, h)
            }
        }
    }
}

impl UiWindow {
    /// Builds `builder`'s web view as a child filling this window.
    pub fn build_webview(&self, builder: wry::WebViewBuilder<'_>) -> wry::Result<wry::WebView> {
        builder.build_as_child(self)
    }

    /// Owner for modal dialogs.
    #[must_use]
    pub fn dialog_owner(&self) -> HWND {
        self.hwnd
    }
}

/// Drains all pending Win32 messages on the current UI thread even when no top-level window is
/// open (closed to system tray), preventing stale queued messages from starving
/// [`wait_for_ui_messages_or_event`] or spinning the tray loop.
pub fn pump_thread_messages() {
    let mut msg = MSG::default();
    // SAFETY: Standard thread-local non-blocking Win32 message pump.
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }
}

/// Sleeps efficiently until either a Win32 UI/tray message arrives or `timeout_ms` elapses.
///
/// Delivers 0 ms input/resize responsiveness with near-0% idle CPU usage.
pub fn wait_for_ui_messages(timeout_ms: u32) {
    let _ = wait_for_ui_messages_or_event(timeout_ms, None);
}

/// Sleeps efficiently until a Win32 UI/tray message arrives, `wake_event` is signaled (e.g.
/// by a duplicate launch of `frame-rust.exe`), or `timeout_ms` elapses. Returns `true` when
/// `wake_event` was signaled.
pub fn wait_for_ui_messages_or_event(
    timeout_ms: u32,
    wake_event: Option<windows::Win32::Foundation::HANDLE>,
) -> bool {
    if let Some(ev) = wake_event
        && !ev.is_invalid()
    {
        // Poll the auto-reset event non-blockingly first so a queued Win32 message can never
        // mask an already-signaled duplicate-launch activation event.
        // SAFETY: `ev` is a valid kernel event handle owned by `SingleInstanceGuard`.
        if unsafe { WaitForSingleObject(ev, 0) } == WAIT_OBJECT_0 {
            return true;
        }
        let handles = [ev];
        // SAFETY: `ev` is a valid kernel event handle passed in a 1-element slice.
        let res = unsafe {
            MsgWaitForMultipleObjectsEx(
                Some(&handles),
                timeout_ms,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
        if res == WAIT_OBJECT_0 {
            return true;
        }
        // Re-check once after wakeup in case both a message and the event arrived together.
        // SAFETY: `ev` is a valid kernel event handle owned by `SingleInstanceGuard`.
        return unsafe { WaitForSingleObject(ev, 0) } == WAIT_OBJECT_0;
    }
    // SAFETY: `MsgWaitForMultipleObjectsEx` with 0 kernel handles safely sleeps on the thread message queue.
    unsafe {
        let _ = MsgWaitForMultipleObjectsEx(None, timeout_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
    }
    false
}

/// Opens a native Windows File Explorer dialog (`IFileOpenDialog`) filtered to wallpaper files
/// (videos, GIFs, images, HTML web wallpapers, applications, and `.pkg` scenes).
#[must_use]
pub fn pick_wallpaper_file_dialog(owner: Option<HWND>, language: &str) -> Option<PathBuf> {
    let title_wide = encode_wide(tr_or(
        language,
        "dialog.importFileTitle",
        "Import Wallpaper File",
    ));
    let f_all_n = encode_wide(tr_or(
        language,
        "dialog.filter.all",
        "All Supported Wallpapers",
    ));
    let f_all_s = encode_wide(
        "*.mp4;*.mkv;*.webm;*.mov;*.avi;*.gif;*.png;*.jpg;*.jpeg;*.webp;*.bmp;*.html;*.htm;*.exe;*.pkg;*.json;*.zip;*.7z",
    );
    let f_vid_n = encode_wide(tr_or(
        language,
        "dialog.filter.video",
        "Video & GIF (*.mp4, *.mkv, *.webm, *.gif)",
    ));
    let f_vid_s = encode_wide("*.mp4;*.mkv;*.webm;*.mov;*.avi;*.gif");
    let f_img_n = encode_wide(tr_or(
        language,
        "dialog.filter.images",
        "Images (*.png, *.jpg, *.webp)",
    ));
    let f_img_s = encode_wide("*.png;*.jpg;*.jpeg;*.webp;*.bmp");
    let f_web_n = encode_wide(tr_or(
        language,
        "dialog.filter.web",
        "Web & Application (*.html, *.exe)",
    ));
    let f_web_s = encode_wide("*.html;*.htm;*.exe");
    let f_scn_n = encode_wide(tr_or(
        language,
        "dialog.filter.scene",
        "Wallpaper Engine Scene (project.json, *.pkg)",
    ));
    let f_scn_s = encode_wide("project.json;*.pkg;scene.json");
    let f_l2d_n = encode_wide(tr_or(
        language,
        "dialog.filter.live2d",
        "Live2D Cubism Model (*.model3.json)",
    ));
    let f_l2d_s = encode_wide("*.model3.json");
    let f_arc_n = encode_wide(tr_or(
        language,
        "dialog.filter.archives",
        "Wallpaper & Live2D Archives (*.zip, *.7z)",
    ));
    let f_arc_s = encode_wide("*.zip;*.7z");

    let filters = [
        COMDLG_FILTERSPEC {
            pszName: PCWSTR::from_raw(f_all_n.as_ptr()),
            pszSpec: PCWSTR::from_raw(f_all_s.as_ptr()),
        },
        COMDLG_FILTERSPEC {
            pszName: PCWSTR::from_raw(f_vid_n.as_ptr()),
            pszSpec: PCWSTR::from_raw(f_vid_s.as_ptr()),
        },
        COMDLG_FILTERSPEC {
            pszName: PCWSTR::from_raw(f_img_n.as_ptr()),
            pszSpec: PCWSTR::from_raw(f_img_s.as_ptr()),
        },
        COMDLG_FILTERSPEC {
            pszName: PCWSTR::from_raw(f_web_n.as_ptr()),
            pszSpec: PCWSTR::from_raw(f_web_s.as_ptr()),
        },
        COMDLG_FILTERSPEC {
            pszName: PCWSTR::from_raw(f_scn_n.as_ptr()),
            pszSpec: PCWSTR::from_raw(f_scn_s.as_ptr()),
        },
        COMDLG_FILTERSPEC {
            pszName: PCWSTR::from_raw(f_l2d_n.as_ptr()),
            pszSpec: PCWSTR::from_raw(f_l2d_s.as_ptr()),
        },
        COMDLG_FILTERSPEC {
            pszName: PCWSTR::from_raw(f_arc_n.as_ptr()),
            pszSpec: PCWSTR::from_raw(f_arc_s.as_ptr()),
        },
    ];

    // SAFETY: Caller runs on an STA COM-initialized UI thread; all UTF-16 buffers outlive `SetFileTypes`.
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dialog.GetOptions().ok()?;
        let _ =
            dialog.SetOptions(opts | FOS_FILEMUSTEXIST | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST);
        let _ = dialog.SetTitle(PCWSTR::from_raw(title_wide.as_ptr()));
        let _ = dialog.SetFileTypes(&filters);
        dialog.Show(owner).ok()?;
        let item = dialog.GetResult().ok()?;
        let raw_pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path_str = raw_pwstr.to_string().ok();
        CoTaskMemFree(Some(raw_pwstr.0.cast()));
        path_str.map(PathBuf::from)
    }
}

/// Opens a native Windows 11 File Explorer folder picker dialog (`IFileOpenDialog` + `FOS_PICKFOLDERS`).
#[must_use]
pub fn pick_folder_dialog(owner: Option<HWND>, title: &str) -> Option<PathBuf> {
    pick_path_dialog(owner, title, FOS_PICKFOLDERS)
}

/// Opens a native file picker dialog for any file.
#[must_use]
pub fn pick_file_dialog(owner: Option<HWND>, title: &str) -> Option<PathBuf> {
    pick_path_dialog(owner, title, FOS_FILEMUSTEXIST)
}

/// Asks for a picture or a video.
#[must_use]
pub fn pick_media_dialog(owner: Option<HWND>, language: &str) -> Option<PathBuf> {
    let title = tr_or(language, "dialog.chooseMedia", "Choose an image or video");
    pick_path_dialog(owner, title, FOS_FILEMUSTEXIST)
}

fn pick_path_dialog(
    owner: Option<HWND>,
    title: &str,
    kind: FILEOPENDIALOGOPTIONS,
) -> Option<PathBuf> {
    // SAFETY: Caller runs on an STA COM-initialized UI thread; COM interfaces release on drop.
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dialog.GetOptions().ok()?;
        let _ = dialog.SetOptions(opts | kind | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST);
        let title_wide = encode_wide(title);
        let _ = dialog.SetTitle(PCWSTR::from_raw(title_wide.as_ptr()));
        dialog.Show(owner).ok()?;
        let item = dialog.GetResult().ok()?;
        let raw_pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path_str = raw_pwstr.to_string().ok();
        CoTaskMemFree(Some(raw_pwstr.0.cast()));
        path_str.map(PathBuf::from)
    }
}

/// Reads the user's real Windows 10/11 system accent color from DWM and derives a high-contrast
/// dark-mode WinUI 3 palette (falling back to Windows 11's signature `#60cdff` sky accent).
#[must_use]
pub fn read_windows_accent_palette() -> WindowsAccentPalette {
    let mut color: u32 = 0;
    let mut opaque = BOOL(0);
    // SAFETY: `DwmGetColorizationColor` writes ARGB colorization into local stack variables.
    let ok = unsafe { DwmGetColorizationColor(&mut color, &mut opaque) }.is_ok();
    if ok {
        let r = ((color >> 16) & 0xFF) as f32;
        let g = ((color >> 8) & 0xFF) as f32;
        let b = (color & 0xFF) as f32;
        if let Some(palette) = accent_from_rgb(r, g, b) {
            return palette;
        }
    }
    WindowsAccentPalette::default()
}

impl HasWindowHandle for UiWindow {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let raw_hwnd = NonZeroIsize::new(self.hwnd.0 as isize).ok_or(HandleError::Unavailable)?;
        let mut handle = Win32WindowHandle::new(raw_hwnd);
        handle.hinstance = NonZeroIsize::new(self.hinstance.0 as isize);
        // SAFETY: `self.hwnd` remains valid for the entire lifetime of `&self`.
        Ok(unsafe { WindowHandle::borrow_raw(RawWindowHandle::Win32(handle)) })
    }
}

impl Drop for UiWindow {
    fn drop(&mut self) {
        // SAFETY: Clear `GWLP_USERDATA` before destroying the window so `ui_wnd_proc` never
        // dereferences `self.state` during teardown, then destroy the window and class.
        unsafe {
            let _ = SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
            let _ = UnregisterClassW(
                PCWSTR::from_raw(self.class_name_wide.as_ptr()),
                Some(self.hinstance),
            );
        }
    }
}

fn apply_windows11_frame_styling(hwnd: HWND) {
    let dark = BOOL(1);
    let corner = DWMWCP_ROUND_VAL;
    let backdrop = DWMSBT_MAINWINDOW_VAL;
    // `#202020` in Win32 COLORREF (0x00BBGGRR) matching authentic Windows 11 dark Mica chrome.
    let caption_color: u32 = 0x0020_2020;
    let border_color: u32 = 0x0038_3838;
    // SAFETY: DWM ignores unsupported attributes cleanly on Windows 10 builds.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            std::ptr::from_ref(&dark).cast(),
            size_of::<BOOL>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            std::ptr::from_ref(&corner).cast(),
            size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            std::ptr::from_ref(&backdrop).cast(),
            size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            std::ptr::from_ref(&caption_color).cast(),
            size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            std::ptr::from_ref(&border_color).cast(),
            size_of::<u32>() as u32,
        );
    }
}

unsafe extern "system" fn ui_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: `GWLP_USERDATA` points to `Box<UiWindowState>` while `UiWindow` is alive.
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const UiWindowState;
    if !ptr.is_null() {
        // SAFETY: Pointer is cleared in `UiWindow::drop` before deallocation.
        let state = unsafe { &*ptr };
        match msg {
            WM_CLOSE => {
                state.close_requested.set(true);
                return LRESULT(0);
            }
            WM_SIZE => {
                let kind = wparam.0 as u32;
                if kind == SIZE_MINIMIZED {
                    state.minimized.set(true);
                    state.needs_sync.set(true);
                } else if kind == SIZE_RESTORED || kind == SIZE_MAXIMIZED {
                    state.minimized.set(false);
                    let w = (lparam.0 & 0xFFFF) as u32;
                    let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
                    if w > 0 && h > 0 {
                        state.last_size.set((w, h));
                        if let Ok(cb) = state.live_resize.try_borrow()
                            && let Some(ref f) = *cb
                        {
                            f(w, h);
                        }
                    }
                    state.needs_sync.set(true);
                }
            }
            WM_ACTIVATE => {
                if (wparam.0 & 0xFFFF) != WA_INACTIVE && !state.minimized.get() {
                    state.needs_sync.set(true);
                }
            }
            WM_SETFOCUS | WM_EXITSIZEMOVE => {
                if !state.minimized.get() {
                    state.needs_sync.set(true);
                }
            }
            WM_DPICHANGED => {
                let suggested = lparam.0 as *const RECT;
                if !suggested.is_null() {
                    // SAFETY: Windows guarantees `lparam` points to the suggested scaled `RECT`.
                    unsafe {
                        let r = *suggested;
                        let _ = SetWindowPos(
                            hwnd,
                            None,
                            r.left,
                            r.top,
                            (r.right - r.left).max(MIN_WINDOW_WIDTH),
                            (r.bottom - r.top).max(MIN_WINDOW_HEIGHT),
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                }
                state.needs_sync.set(true);
                return LRESULT(0);
            }
            WM_GETMINMAXINFO => {
                let info = lparam.0 as *mut MINMAXINFO;
                if !info.is_null() {
                    // SAFETY: Windows guarantees `lparam` points to a valid `MINMAXINFO` struct.
                    unsafe {
                        (*info).ptMinTrackSize.x = MIN_WINDOW_WIDTH;
                        (*info).ptMinTrackSize.y = MIN_WINDOW_HEIGHT;
                    }
                    return LRESULT(0);
                }
            }
            _ => {}
        }
    }
    // SAFETY: Standard Win32 fallback procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn encode_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_system_accent_and_decodes_icon() {
        let sys = read_windows_accent_palette();
        assert!(sys.base.starts_with('#'));
        let icon = OwnedIcon::from_png(APP_LOGO_PNG, 32);
        assert!(icon.is_some());
    }
}
