//! Native Windows system tray icon (`Shell_NotifyIconW`) with RAII cleanup,
//! left-click and right-click activation, and a matte-dark custom owner-drawn
//! Win32 popup menu (`Open frame-rust`, `Pause/Resume`, `Mute/Unmute`, `Reload`, `Exit`).

use std::cell::RefCell;
use std::collections::VecDeque;
use std::mem::size_of;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreatePen, CreateSolidBrush,
    DEFAULT_CHARSET, DT_LEFT, DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW, FillRect,
    GetStockObject, HBRUSH, HFONT, HGDIOBJ, HPEN, LineTo, MONITOR_DEFAULTTONEAREST,
    MonitorFromPoint, MoveToEx, NULL_PEN, OUT_TT_PRECIS, PS_SOLID, RoundRect, SelectObject,
    SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODA_DRAWENTIRE, ODS_SELECTED,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconFromResourceEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DispatchMessageW, GWLP_USERDATA, GetCursorPos, GetWindowLongPtrW,
    HICON, HMENU, IDI_APPLICATION, LR_DEFAULTCOLOR, LoadIconW, MENUINFO, MF_DISABLED, MF_ENABLED,
    MF_GRAYED, MF_OWNERDRAW, MIM_BACKGROUND, MIM_STYLE, MNS_NOCHECK, PBT_APMRESUMEAUTOMATIC,
    PBT_APMSUSPEND, PM_REMOVE, PeekMessageW, PostMessageW, RegisterClassW, RegisterWindowMessageW,
    SetForegroundWindow, SetMenuInfo, SetWindowLongPtrW, TPM_LEFTBUTTON, TPM_NONOTIFY,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE, WM_APP,
    WM_DRAWITEM, WM_ENDSESSION, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_MEASUREITEM, WM_NULL,
    WM_POWERBROADCAST, WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
};
use windows::core::PCWSTR;

use crate::error::{Result, last_win32_err, win32_err};
use crate::raii::{OwnedHwnd, WindowClassGuard};
pub use crate::{TrayCommand, TrayLabels};

const WM_TRAY_CALLBACK: u32 = WM_APP + 42;
const TRAY_ICON_UID: u32 = 1;

const CMD_OPEN_UI: usize = 1000;
const CMD_TOGGLE_PAUSE: usize = 1001;
const CMD_TOGGLE_MUTE: usize = 1002;
const CMD_RELOAD: usize = 1003;
const CMD_EXIT: usize = 1004;
const CMD_NEXT_WALLPAPER: usize = 1005;

// Native Windows 11 dark context menu palette (Win32 COLORREF is 0x00BBGGRR).
const COLOR_MENU_BG: COLORREF = COLORREF(0x002B_2B2B); // #2b2b2b
const COLOR_MENU_HOVER: COLORREF = COLORREF(0x0038_3838); // #383838
const COLOR_MENU_SEP: COLORREF = COLORREF(0x003E_3E3E); // #3e3e3e
const COLOR_MENU_TEXT: COLORREF = COLORREF(0x00F3_F3F3); // #f3f3f3
const COLOR_MENU_CHECK: COLORREF = COLORREF(0x00E0_E0E0); // #e0e0e0

static NEXT_TRAY_CLASS_ID: AtomicUsize = AtomicUsize::new(1);

#[derive(Debug, Clone)]
struct TrayMenuItem {
    id: usize,
    is_separator: bool,
    is_primary: bool,
    checked: bool,
    label: Vec<u16>,
}

struct ActiveMenuRenderState {
    items: Vec<TrayMenuItem>,
    dpi: u32,
    font_regular: OwnedFont,
    font_bold: OwnedFont,
    brush_bg: OwnedBrush,
    brush_hover: OwnedBrush,
    brush_sep: OwnedBrush,
    pen_check: OwnedPen,
}

struct TraySharedState {
    has_ui: bool,
    paused: bool,
    muted: bool,
    labels: TrayLabels,
    tooltip: String,
    taskbar_created_msg: u32,
    needs_readd: bool,
    queue: VecDeque<TrayCommand>,
    active_menu: Option<ActiveMenuRenderState>,
}

/// RAII wrapper around a Win32 `HMENU` ensuring `DestroyMenu` runs on drop.
struct OwnedMenu(HMENU);

impl Drop for OwnedMenu {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` was created by `CreatePopupMenu` and owned exclusively by `OwnedMenu`.
            unsafe {
                let _ = DestroyMenu(self.0);
            }
        }
    }
}

/// RAII wrapper around a custom Win32 `HICON` ensuring `DestroyIcon` runs on drop.
struct OwnedIcon(HICON);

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

/// RAII wrapper around a GDI `HBRUSH`.
struct OwnedBrush(HBRUSH);

impl OwnedBrush {
    fn solid(color: COLORREF) -> Self {
        // SAFETY: `CreateSolidBrush` allocates an owned GDI solid brush handle.
        Self(unsafe { CreateSolidBrush(color) })
    }
}

impl Drop for OwnedBrush {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` is an exclusively owned GDI brush not selected into any active DC.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0.0));
            }
        }
    }
}

/// RAII wrapper around a GDI `HPEN`.
struct OwnedPen(HPEN);

impl OwnedPen {
    fn solid(width: i32, color: COLORREF) -> Self {
        // SAFETY: `CreatePen` allocates an owned GDI pen handle.
        Self(unsafe { CreatePen(PS_SOLID, width, color) })
    }
}

impl Drop for OwnedPen {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` is an exclusively owned GDI pen not selected into any active DC.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0.0));
            }
        }
    }
}

/// RAII wrapper around a GDI `HFONT`.
struct OwnedFont(HFONT);

impl OwnedFont {
    fn segoe_ui(px_height: i32, weight: i32) -> Self {
        let face = encode_wide("Segoe UI");
        // SAFETY: `CreateFontW` creates an owned GDI font handle from a NUL-terminated UTF-16 face name.
        let hfont = unsafe {
            CreateFontW(
                -px_height,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_TT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                PCWSTR::from_raw(face.as_ptr()),
            )
        };
        Self(hfont)
    }
}

impl Drop for OwnedFont {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` is an exclusively owned GDI font not selected into any active DC.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0.0));
            }
        }
    }
}

/// Native Windows taskbar notification-area icon with automatic `NIM_DELETE` teardown.
pub struct SystemTrayIcon {
    // Field order: remove tray icon before destroying HWND, custom icon, and unregistering class.
    hwnd: OwnedHwnd,
    custom_icon: Option<OwnedIcon>,
    _class_guard: WindowClassGuard,
    state: Box<RefCell<TraySharedState>>,
    icon_added: bool,
}

impl SystemTrayIcon {
    /// Creates a hidden `HWND_MESSAGE` owner window and registers the tray icon with `tooltip`.
    pub fn new(tooltip: &str) -> Result<Self> {
        Self::new_internal(tooltip, false, None, TrayLabels::default())
    }

    /// Creates a tray icon configured for the desktop GUI app (`Open frame-rust` menu item and
    /// left double-click reopening the UI window).
    pub fn new_with_ui(tooltip: &str) -> Result<Self> {
        Self::new_internal(tooltip, true, None, TrayLabels::default())
    }

    /// Creates a UI-mode tray icon rendered from custom PNG bytes (`tray.png`) when provided.
    pub fn new_with_ui_and_icon(tooltip: &str, custom_icon_png: Option<&[u8]>) -> Result<Self> {
        Self::new_internal(tooltip, true, custom_icon_png, TrayLabels::default())
    }

    /// Creates a UI-mode tray icon with caller-supplied localized menu labels.
    pub fn new_with_ui_and_icon_and_labels(
        tooltip: &str,
        custom_icon_png: Option<&[u8]>,
        labels: TrayLabels,
    ) -> Result<Self> {
        Self::new_internal(tooltip, true, custom_icon_png, labels)
    }

    fn new_internal(
        tooltip: &str,
        has_ui: bool,
        custom_icon_png: Option<&[u8]>,
        labels: TrayLabels,
    ) -> Result<Self> {
        // SAFETY: `GetModuleHandleW(None)` returns the calling executable's `HMODULE`.
        let hmodule = unsafe { GetModuleHandleW(None) }
            .map_err(|e| win32_err("GetModuleHandleW(tray)", e))?;
        let hinstance = HINSTANCE(hmodule.0);

        let class_id = NEXT_TRAY_CLASS_ID.fetch_add(1, Ordering::Relaxed);
        let class_name_wide = encode_wide(&format!("FrameRustTrayMsgWin_{class_id}"));

        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinstance,
            lpszClassName: PCWSTR::from_raw(class_name_wide.as_ptr()),
            ..Default::default()
        };
        // SAFETY: `wc` holds a valid `tray_wnd_proc` and NUL-terminated UTF-16 `class_name_wide`.
        let atom = unsafe { RegisterClassW(&wc) };
        if atom == 0 {
            return Err(last_win32_err("RegisterClassW(tray)"));
        }
        // SAFETY: `class_name_wide` was just registered against `hinstance`.
        let class_guard = unsafe { WindowClassGuard::new(class_name_wide, hinstance) };

        let taskbar_created_wide = encode_wide("TaskbarCreated");
        // SAFETY: `taskbar_created_wide` is NUL-terminated UTF-16.
        let taskbar_created_msg =
            unsafe { RegisterWindowMessageW(PCWSTR::from_raw(taskbar_created_wide.as_ptr())) };

        let state = Box::new(RefCell::new(TraySharedState {
            has_ui,
            paused: false,
            muted: false,
            labels,
            tooltip: tooltip.to_string(),
            taskbar_created_msg,
            needs_readd: false,
            queue: VecDeque::new(),
            active_menu: None,
        }));

        // Use a hidden top-level `WS_OVERLAPPED` window (never shown, 0x0) rather than
        // `HWND_MESSAGE` so Windows delivers the `TaskbarCreated` broadcast when Explorer starts
        // after logon or restarts, allowing the tray icon to auto-register reliably.
        // SAFETY: Creating a hidden top-level window using our registered class.
        let raw_hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_guard.as_pcwstr(),
                PCWSTR::null(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance),
                None,
            )
        }
        .map_err(|e| win32_err("CreateWindowExW(tray)", e))?;
        // SAFETY: `raw_hwnd` was just created on this thread and is owned by `OwnedHwnd`.
        let hwnd = unsafe { OwnedHwnd::from_raw(raw_hwnd) };

        let state_ptr = (&*state) as *const RefCell<TraySharedState> as isize;
        // SAFETY: `state` is heap-boxed and remains at a stable address for the lifetime of `Self`,
        // and `Drop` removes the tray icon and destroys `hwnd` before `state` is dropped.
        unsafe {
            let _ = SetWindowLongPtrW(hwnd.raw(), GWLP_USERDATA, state_ptr);
        }

        let custom_icon = custom_icon_png.and_then(|png| {
            // SAFETY: Windows Vista+ natively decodes PNG buffers passed to `CreateIconFromResourceEx`.
            unsafe { CreateIconFromResourceEx(png, true, 0x0003_0000, 32, 32, LR_DEFAULTCOLOR) }
                .ok()
                .map(OwnedIcon)
        });
        let icon_override = custom_icon.as_ref().map(|i| i.0);

        let nid = build_notify_icon_data(hwnd.raw(), tooltip, icon_override)?;
        // SAFETY: `nid` has `cbSize == size_of::<NOTIFYICONDATAW>()` and valid `hWnd`.
        let added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid).as_bool() };
        if !added {
            // Early Windows logon can run before `Shell_TrayWnd` is ready; keep the tray owner
            // alive and let `TaskbarCreated` / `poll_commands()` retry `NIM_ADD` cleanly.
            tracing::warn!("Shell_NotifyIconW(NIM_ADD) deferred; will retry when taskbar is ready");
        }

        Ok(Self {
            hwnd,
            custom_icon,
            _class_guard: class_guard,
            state,
            icon_added: added,
        })
    }

    /// Replaces the native menu labels (e.g. after switching UI language).
    pub fn set_labels(&mut self, labels: TrayLabels) {
        self.state.borrow_mut().labels = labels;
    }

    /// Updates menu checkmarks (`paused`, `muted`) and refreshes the tray tooltip text.
    pub fn update_status(&mut self, paused: bool, muted: bool, tooltip: &str) {
        {
            let mut st = self.state.borrow_mut();
            st.paused = paused;
            st.muted = muted;
            st.tooltip.clear();
            st.tooltip.push_str(tooltip);
        }
        let icon_override = self.custom_icon.as_ref().map(|i| i.0);
        if let Ok(nid) = build_notify_icon_data(self.hwnd.raw(), tooltip, icon_override) {
            if self.icon_added {
                // SAFETY: `nid` is properly sized and references our live tray icon.
                unsafe {
                    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
                }
            } else {
                // SAFETY: `nid` is properly sized; retry `NIM_ADD` once taskbar is available.
                self.icon_added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid).as_bool() };
            }
        }
    }

    /// Pumps pending Win32 messages for the tray window (non-blocking) and drains queued commands.
    pub fn poll_commands(&mut self) -> Vec<TrayCommand> {
        let mut msg = windows::Win32::UI::WindowsAndMessaging::MSG::default();
        // SAFETY: `PeekMessageW` scoped to `self.hwnd.raw()` pumps only tray window messages.
        unsafe {
            while PeekMessageW(&mut msg, Some(self.hwnd.raw()), 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let (needs_readd, tooltip) = {
            let mut st = self.state.borrow_mut();
            let flag = std::mem::take(&mut st.needs_readd);
            (flag || !self.icon_added, st.tooltip.clone())
        };
        if needs_readd {
            let icon_override = self.custom_icon.as_ref().map(|i| i.0);
            if let Ok(nid) = build_notify_icon_data(self.hwnd.raw(), &tooltip, icon_override) {
                // SAFETY: `nid` is properly sized and re-registers the icon after early boot or Explorer restart.
                self.icon_added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid).as_bool() };
            }
        }
        let mut st = self.state.borrow_mut();
        st.queue.drain(..).collect()
    }
}

impl Drop for SystemTrayIcon {
    fn drop(&mut self) {
        if self.icon_added {
            let nid = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.hwnd.raw(),
                uID: TRAY_ICON_UID,
                ..Default::default()
            };
            // SAFETY: `NIM_DELETE` cleanly removes the notification icon from the taskbar.
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            self.icon_added = false;
        }
        // Clear GWLP_USERDATA before `OwnedHwnd` destroys the window so `tray_wnd_proc`
        // cannot dereference `state` during teardown.
        // SAFETY: `self.hwnd` is still valid until field drop runs after this `Drop::drop`.
        unsafe {
            let _ = SetWindowLongPtrW(self.hwnd.raw(), GWLP_USERDATA, 0);
        }
    }
}

fn build_notify_icon_data(
    hwnd: HWND,
    tooltip: &str,
    custom_icon: Option<HICON>,
) -> Result<NOTIFYICONDATAW> {
    let icon = match custom_icon {
        Some(h) => h,
        None => {
            // SAFETY: `LoadIconW(None, IDI_APPLICATION)` loads the standard system application icon.
            unsafe { LoadIconW(None, IDI_APPLICATION) }
                .map_err(|e| win32_err("LoadIconW(IDI_APPLICATION)", e))?
        }
    };
    let mut nid = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_UID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY_CALLBACK,
        hIcon: icon,
        ..Default::default()
    };
    let tip_wide: Vec<u16> = tooltip.encode_utf16().take(nid.szTip.len() - 1).collect();
    nid.szTip[..tip_wide.len()].copy_from_slice(&tip_wide);
    nid.szTip[tip_wide.len()] = 0;
    Ok(nid)
}

fn scale_px(px_at_96: i32, dpi: u32) -> i32 {
    ((px_at_96 as i64 * dpi.max(96) as i64 + 48) / 96) as i32
}

fn dpi_at_point(pt: POINT) -> u32 {
    // SAFETY: `MonitorFromPoint` and `GetDpiForMonitor` safely query effective DPI for `pt`.
    unsafe {
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok() && dpi_x >= 96
        {
            return dpi_x;
        }
    }
    96
}

fn build_menu_items(
    has_ui: bool,
    paused: bool,
    muted: bool,
    labels: &TrayLabels,
) -> Vec<TrayMenuItem> {
    let mut items = Vec::with_capacity(8);
    if has_ui {
        items.push(TrayMenuItem {
            id: CMD_OPEN_UI,
            is_separator: false,
            is_primary: true,
            checked: false,
            label: encode_wide(&labels.open_ui),
        });
        items.push(TrayMenuItem {
            id: 0,
            is_separator: true,
            is_primary: false,
            checked: false,
            label: Vec::new(),
        });
    }
    items.push(TrayMenuItem {
        id: CMD_TOGGLE_PAUSE,
        is_separator: false,
        is_primary: false,
        checked: paused,
        label: encode_wide(if paused {
            &labels.resume
        } else {
            &labels.pause
        }),
    });
    items.push(TrayMenuItem {
        id: CMD_TOGGLE_MUTE,
        is_separator: false,
        is_primary: false,
        checked: muted,
        label: encode_wide(if muted { &labels.unmute } else { &labels.mute }),
    });
    if has_ui {
        items.push(TrayMenuItem {
            id: CMD_NEXT_WALLPAPER,
            is_separator: false,
            is_primary: false,
            checked: false,
            label: encode_wide(&labels.next_wallpaper),
        });
    }
    items.push(TrayMenuItem {
        id: CMD_RELOAD,
        is_separator: false,
        is_primary: false,
        checked: false,
        label: encode_wide(&labels.reload),
    });
    items.push(TrayMenuItem {
        id: 0,
        is_separator: true,
        is_primary: false,
        checked: false,
        label: Vec::new(),
    });
    items.push(TrayMenuItem {
        id: CMD_EXIT,
        is_separator: false,
        is_primary: false,
        checked: false,
        label: encode_wide(&labels.exit),
    });
    items
}

/// Records sleep, resume and session-end messages, so a log shows what happened to the process
/// around the time it disappeared. Logging only: every message keeps its default handling.
fn log_system_event(msg: u32, wparam: WPARAM, lparam: LPARAM) {
    match msg {
        WM_POWERBROADCAST if wparam.0 == PBT_APMSUSPEND as usize => {
            tracing::info!("Windows is going to sleep");
        }
        WM_POWERBROADCAST if wparam.0 == PBT_APMRESUMEAUTOMATIC as usize => {
            tracing::info!("Windows resumed from sleep");
        }
        // `wparam` is zero when the session end was cancelled.
        WM_ENDSESSION if wparam.0 != 0 => {
            tracing::info!(
                reason = format_args!("{:#x}", lparam.0),
                "Windows asked the app to close (sign-out, shutdown or an installer)"
            );
        }
        _ => {}
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: `GWLP_USERDATA` points to `Box<RefCell<TraySharedState>>` while `SystemTrayIcon` is alive.
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<TraySharedState>;
    log_system_event(msg, wparam, lparam);
    if !ptr.is_null() {
        // SAFETY: Pointer is non-null and cleared in `SystemTrayIcon::drop` before deallocation.
        let state_cell = unsafe { &*ptr };

        if msg == WM_MEASUREITEM {
            let mis_ptr = lparam.0 as *mut MEASUREITEMSTRUCT;
            if !mis_ptr.is_null()
                && let Ok(st) = state_cell.try_borrow()
                && let Some(ref active) = st.active_menu
            {
                // SAFETY: `lparam` is a valid `MEASUREITEMSTRUCT` pointer supplied by Windows during `TrackPopupMenu`.
                let mis = unsafe { &mut *mis_ptr };
                if let Some(item) = active.items.get(mis.itemData) {
                    mis.itemWidth = scale_px(184, active.dpi) as u32;
                    mis.itemHeight = if item.is_separator {
                        scale_px(8, active.dpi) as u32
                    } else {
                        scale_px(28, active.dpi) as u32
                    };
                    return LRESULT(1);
                }
            }
        }

        if msg == WM_DRAWITEM {
            let dis_ptr = lparam.0 as *const DRAWITEMSTRUCT;
            if !dis_ptr.is_null()
                && let Ok(st) = state_cell.try_borrow()
                && let Some(ref active) = st.active_menu
            {
                // SAFETY: `lparam` is a valid `DRAWITEMSTRUCT` pointer supplied by Windows during `TrackPopupMenu`.
                let dis = unsafe { &*dis_ptr };
                if dis.itemAction.0 != 0 || dis.itemAction == ODA_DRAWENTIRE {
                    draw_dark_menu_item(dis, active);
                    return LRESULT(1);
                }
            }
        }

        if let Ok(mut st) = state_cell.try_borrow_mut()
            && st.taskbar_created_msg != 0
            && msg == st.taskbar_created_msg
        {
            st.needs_readd = true;
            return LRESULT(0);
        }

        if msg == WM_TRAY_CALLBACK {
            let event = (lparam.0 as u32) & 0xFFFF;
            if event == WM_LBUTTONDBLCLK {
                let mut st = state_cell.borrow_mut();
                let cmd = if st.has_ui {
                    TrayCommand::OpenUi
                } else {
                    TrayCommand::TogglePause
                };
                st.queue.push_back(cmd);
                return LRESULT(0);
            }
            // Both left-click and right-click open the matte-dark tray menu.
            if event == WM_RBUTTONUP || event == WM_LBUTTONUP {
                let cmd = show_dark_tray_menu(hwnd, state_cell);
                if let Some(cmd) = cmd {
                    state_cell.borrow_mut().queue.push_back(cmd);
                }
                return LRESULT(0);
            }
        }
    }
    // SAFETY: Standard Win32 fallback window procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn draw_dark_menu_item(dis: &DRAWITEMSTRUCT, active: &ActiveMenuRenderState) {
    let Some(item) = active.items.get(dis.itemData) else {
        return;
    };
    let hdc = dis.hDC;
    let rc = dis.rcItem;
    let dpi = active.dpi;

    // SAFETY: `hdc` is a valid GDI device context provided by Windows for `WM_DRAWITEM`;
    // every brush, pen, and font handle in `active` outlives `TrackPopupMenu` and every
    // `SelectObject` call restores the previous GDI object before returning.
    unsafe {
        FillRect(hdc, &rc, active.brush_bg.0);

        if item.is_separator {
            let mid_y = (rc.top + rc.bottom) / 2;
            let sep_rc = RECT {
                left: rc.left + scale_px(8, dpi),
                top: mid_y,
                right: rc.right - scale_px(8, dpi),
                bottom: mid_y + 1,
            };
            FillRect(hdc, &sep_rc, active.brush_sep.0);
            return;
        }

        let selected = (dis.itemState.0 & ODS_SELECTED.0) != 0;
        if selected {
            let pad_x = scale_px(4, dpi);
            let pad_y = scale_px(1, dpi);
            let radius = scale_px(4, dpi);
            let old_brush = SelectObject(hdc, HGDIOBJ(active.brush_hover.0.0));
            let old_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
            let _ = RoundRect(
                hdc,
                rc.left + pad_x,
                rc.top + pad_y,
                rc.right - pad_x + 1,
                rc.bottom - pad_y + 1,
                radius,
                radius,
            );
            let _ = SelectObject(hdc, old_pen);
            let _ = SelectObject(hdc, old_brush);
        }

        // Standard minimal monochrome checkmark for active toggle items.
        if item.checked {
            let cx = rc.left + scale_px(11, dpi);
            let cy = (rc.top + rc.bottom) / 2;
            let old_pen = SelectObject(hdc, HGDIOBJ(active.pen_check.0.0));
            let _ = MoveToEx(hdc, cx, cy, None);
            let _ = LineTo(hdc, cx + scale_px(3, dpi), cy + scale_px(3, dpi));
            let _ = LineTo(hdc, cx + scale_px(8, dpi), cy - scale_px(3, dpi));
            let _ = SelectObject(hdc, old_pen);
        }

        let font = if item.is_primary {
            active.font_bold.0
        } else {
            active.font_regular.0
        };
        let old_font = SelectObject(hdc, HGDIOBJ(font.0));
        let _ = SetBkMode(hdc, TRANSPARENT);
        let _ = SetTextColor(hdc, COLOR_MENU_TEXT);

        let mut text_rc = RECT {
            left: rc.left + scale_px(26, dpi),
            top: rc.top,
            right: rc.right - scale_px(10, dpi),
            bottom: rc.bottom,
        };
        let mut text_buf = item.label.clone();
        if text_buf.last() == Some(&0) {
            text_buf.pop();
        }
        let _ = DrawTextW(
            hdc,
            &mut text_buf,
            &mut text_rc,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        let _ = SelectObject(hdc, old_font);
    }
}

fn show_dark_tray_menu(hwnd: HWND, state_cell: &RefCell<TraySharedState>) -> Option<TrayCommand> {
    let mut pt = POINT::default();
    // SAFETY: `GetCursorPos` writes the current screen cursor coordinates.
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let dpi = dpi_at_point(pt);

    let (has_ui, paused, muted, labels) = {
        let st = state_cell.borrow();
        (st.has_ui, st.paused, st.muted, st.labels.clone())
    };
    let items = build_menu_items(has_ui, paused, muted, &labels);
    let item_count = items.len();

    let render_state = ActiveMenuRenderState {
        items,
        dpi,
        font_regular: OwnedFont::segoe_ui(scale_px(13, dpi), 400),
        font_bold: OwnedFont::segoe_ui(scale_px(13, dpi), 600),
        brush_bg: OwnedBrush::solid(COLOR_MENU_BG),
        brush_hover: OwnedBrush::solid(COLOR_MENU_HOVER),
        brush_sep: OwnedBrush::solid(COLOR_MENU_SEP),
        pen_check: OwnedPen::solid(scale_px(1, dpi).max(1), COLOR_MENU_CHECK),
    };
    let bg_brush_raw = render_state.brush_bg.0;

    // Install active menu state while `TrackPopupMenu` pumps `WM_MEASUREITEM` / `WM_DRAWITEM`.
    // Drop `RefMut` immediately before entering `TrackPopupMenu` so re-entrant `try_borrow()` succeeds.
    state_cell.borrow_mut().active_menu = Some(render_state);

    // SAFETY: `CreatePopupMenu` returns an `HMENU` owned by `OwnedMenu` RAII guard.
    let raw_menu = unsafe { CreatePopupMenu() }.ok();
    let Some(raw_menu) = raw_menu else {
        state_cell.borrow_mut().active_menu = None;
        return None;
    };
    let menu = OwnedMenu(raw_menu);

    // SAFETY: All handles (`menu.0`, `bg_brush_raw`, `hwnd`) remain valid throughout `TrackPopupMenu`.
    let chosen = unsafe {
        let mi = MENUINFO {
            cbSize: size_of::<MENUINFO>() as u32,
            fMask: MIM_BACKGROUND | MIM_STYLE,
            dwStyle: MNS_NOCHECK,
            hbrBack: bg_brush_raw,
            ..Default::default()
        };
        let _ = SetMenuInfo(menu.0, &mi);

        for idx in 0..item_count {
            let (id, is_sep) = {
                let st = state_cell.borrow();
                let item = &st.active_menu.as_ref().unwrap().items[idx];
                (item.id, item.is_separator)
            };
            let flags = if is_sep {
                MF_OWNERDRAW | MF_DISABLED | MF_GRAYED
            } else {
                MF_OWNERDRAW | MF_ENABLED
            };
            // For `MF_OWNERDRAW`, Win32 stores `lpNewItem` verbatim as `itemData` without dereferencing it.
            let _ = AppendMenuW(menu.0, flags, id, PCWSTR::from_raw(idx as *const u16));
        }

        // Per Microsoft Learn (Q135788), call `SetForegroundWindow` before `TrackPopupMenu`
        // and post `WM_NULL` afterward so clicking outside cleanly dismisses the menu.
        let _ = SetForegroundWindow(hwnd);
        let res = TrackPopupMenu(
            menu.0,
            TPM_LEFTBUTTON | TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_RETURNCMD,
            pt.x,
            pt.y,
            Some(0),
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        res
    };

    // Release menu first so Windows no longer references `bg_brush_raw`, then drop GDI resources.
    drop(menu);
    state_cell.borrow_mut().active_menu = None;

    match chosen.0 as usize {
        CMD_OPEN_UI => Some(TrayCommand::OpenUi),
        CMD_NEXT_WALLPAPER => Some(TrayCommand::NextWallpaper),
        CMD_TOGGLE_PAUSE => Some(TrayCommand::TogglePause),
        CMD_TOGGLE_MUTE => Some(TrayCommand::ToggleMute),
        CMD_RELOAD => Some(TrayCommand::Reload),
        CMD_EXIT => Some(TrayCommand::Exit),
        _ => None,
    }
}

fn encode_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_icon_registers_updates_polls_and_removes_cleanly() {
        // On interactive Windows desktops `Shell_NotifyIconW` succeeds; tolerate headless sessions
        // where explorer taskbar is absent while still exercising the full lifecycle when present.
        if let Ok(mut tray) = SystemTrayIcon::new("frame-rust test") {
            tray.update_status(true, false, "frame-rust paused");
            assert!(tray.poll_commands().is_empty());
        }
    }

    #[test]
    fn dark_tray_menu_items_reflect_ui_pause_and_mute_state() {
        let items = build_menu_items(true, true, true, &TrayLabels::default());
        assert_eq!(items.len(), 8);
        assert_eq!(items[0].id, CMD_OPEN_UI);
        assert!(items[0].is_primary);
        assert!(items[1].is_separator);
        assert_eq!(items[2].id, CMD_TOGGLE_PAUSE);
        assert!(items[2].checked);
        assert_eq!(items[3].id, CMD_TOGGLE_MUTE);
        assert!(items[3].checked);
        assert_eq!(items[4].id, CMD_NEXT_WALLPAPER);
        assert_eq!(items[7].id, CMD_EXIT);
    }

    #[test]
    fn tray_labels_default_to_english_and_accept_localized_overrides() {
        let defaults = TrayLabels::default();
        assert_eq!(defaults.open_ui, "Open frame-rust");
        assert_eq!(defaults.pause, "Pause");
        assert_eq!(defaults.resume, "Resume");
        assert_eq!(defaults.mute, "Mute");
        assert_eq!(defaults.unmute, "Unmute");
        assert_eq!(defaults.next_wallpaper, "Next Wallpaper");
        assert_eq!(defaults.reload, "Reload");
        assert_eq!(defaults.exit, "Exit");

        let localized = TrayLabels {
            open_ui: "打开 frame-rust".to_string(),
            pause: "暂停".to_string(),
            resume: "继续".to_string(),
            mute: "静音".to_string(),
            unmute: "取消静音".to_string(),
            next_wallpaper: "下一张壁纸".to_string(),
            reload: "重新加载".to_string(),
            exit: "退出".to_string(),
        };
        let items = build_menu_items(true, false, false, &localized);
        assert_eq!(items[0].label, encode_wide("打开 frame-rust"));
        assert_eq!(items[2].label, encode_wide("暂停"));
        assert_eq!(items[3].label, encode_wide("静音"));
        assert_eq!(items[4].label, encode_wide("下一张壁纸"));
        assert_eq!(items[5].label, encode_wide("重新加载"));
        assert_eq!(items[7].label, encode_wide("退出"));
    }
}
