//! WebView2 specifics: browser arguments and native mouse messages.

use std::cell::Cell;

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GWL_EXSTYLE, GetClassNameW, GetWindowLongPtrW, IsWindow, PostMessageW,
    SetWindowLongPtrW, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WS_EX_NOACTIVATE,
    WS_EX_TRANSPARENT,
};
use windows::core::BOOL;
use wry::{MemoryUsageLevel, WebView, WebViewBuilder, WebViewBuilderExtWindows, WebViewExtWindows};

use crate::host::WaylandPlacement;

const MK_LBUTTON_FLAG: usize = 0x0001;

/// Compact, memory-hardened WebView2 browser arguments for web wallpapers.
///
/// Must stay strictly under 520 characters (WebView2 Runtime 159+ rejects
/// `AdditionalBrowserArguments` above ~600 chars with `HRESULT(0x80070490)`), and must remain
/// 100% identical across all web wallpapers so shared `webview-wallpaper` profiles never hit
/// `HRESULT(0x8007139F)` (`ERROR_INVALID_STATE`).
const WEB_WALLPAPER_BROWSER_ARGS: &str = "\
--autoplay-policy=no-user-gesture-required \
--disable-features=msWebOOUI,BackForwardCache,Prerender2,PaintHolding,SpareRendererForSitePerProcess,msEdgeSidebarV2 \
--disable-sync \
--disable-extensions \
--renderer-process-limit=1 \
--num-raster-threads=2 \
--js-flags=--max-old-space-size=128,--optimize-for-size \
--force-gpu-mem-available-mb=128 \
--disk-cache-size=8388608 \
--disable-background-timer-throttling \
--disable-renderer-backgrounding \
--disable-backgrounding-occluded-windows";

/// WebView2 needs no start-up step.
#[expect(clippy::unnecessary_wraps, reason = "starting GTK on Linux can fail")]
pub(crate) const fn init() -> Result<(), String> {
    Ok(())
}

/// Creates the WebView2 child of `parent`.
pub(crate) fn build<W: HasWindowHandle>(
    builder: WebViewBuilder<'_>,
    parent: &W,
    _wayland: Option<&WaylandPlacement>,
    devtools: bool,
) -> wry::Result<(WebView, NativeInput)> {
    let webview = builder
        .with_default_context_menus(devtools)
        .with_browser_accelerator_keys(devtools)
        .with_https_scheme(true)
        .with_additional_browser_args(WEB_WALLPAPER_BROWSER_ARGS)
        .build_as_child(parent)?;
    Ok((webview, NativeInput::new(parent)))
}

/// Lowers or restores WebView2's memory target.
pub(crate) fn set_low_memory(webview: &WebView, low: bool) {
    let _ = webview.set_memory_usage_level(if low {
        MemoryUsageLevel::Low
    } else {
        MemoryUsageLevel::Normal
    });
}

/// Native Win32 mouse routing for cross-origin iframes.
pub(crate) struct NativeInput {
    parent_hwnd: isize,
    render_host_hwnd: Cell<isize>,
}

impl NativeInput {
    fn new<W: HasWindowHandle>(parent_window: &W) -> Self {
        let parent_hwnd = parent_window
            .window_handle()
            .ok()
            .and_then(|h| match h.as_raw() {
                RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
                _ => None,
            })
            .unwrap_or(0);
        Self {
            parent_hwnd,
            render_host_hwnd: Cell::new(0),
        }
    }

    /// Makes child windows WebView2 created since the last call ignore the mouse.
    pub(crate) fn refresh(&self) {
        if self.parent_hwnd != 0 {
            make_webview_children_clickthrough(HWND(self.parent_hwnd as *mut core::ffi::c_void));
        }
    }

    /// Returns `false` when the caller must use the JavaScript bridge instead.
    pub(crate) fn mouse_move(&self, webview: &WebView, x: i32, y: i32, held: bool) -> bool {
        let wparam = if held { MK_LBUTTON_FLAG } else { 0 };
        self.post_native_mouse_message(webview, WM_MOUSEMOVE, wparam, x, y)
    }

    /// Returns `false` when the caller must use the JavaScript bridge instead.
    pub(crate) fn mouse_button(&self, webview: &WebView, x: i32, y: i32, is_down: bool) -> bool {
        let (msg, wparam) = if is_down {
            (WM_LBUTTONDOWN, MK_LBUTTON_FLAG)
        } else {
            (WM_LBUTTONUP, 0)
        };
        self.post_native_mouse_message(webview, msg, wparam, x, y)
    }

    /// Locates and caches WebView2's `Chrome_RenderWidgetHostHWND` child window.
    ///
    /// Posting native Win32 mouse messages directly to this HWND feeds Chromium's own
    /// `RenderWidgetHostViewAura` input router (handling cross-origin `<iframe>` OOPIF hit-tests,
    /// DPI conversion, CSS `:hover`, WebGL raycasts, and `isTrusted: true` events) with **zero**
    /// DevTools/CDP agent overhead and **zero** JS IPC heap churn.
    fn resolve_render_host_hwnd(&self, webview: &WebView) -> Option<HWND> {
        let cached = self.render_host_hwnd.get();
        if cached != 0 {
            let hwnd = HWND(cached as *mut core::ffi::c_void);
            // SAFETY: `IsWindow` safely validates whether a cached Win32 `HWND` is still alive.
            if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                return Some(hwnd);
            }
            self.render_host_hwnd.set(0);
        }

        let found = find_chrome_render_widget_host(webview.hwnd()).or_else(|| {
            if self.parent_hwnd != 0 {
                find_chrome_render_widget_host(HWND(self.parent_hwnd as *mut core::ffi::c_void))
            } else {
                None
            }
        });
        if let Some(hwnd) = found {
            make_hwnd_clickthrough(hwnd);
            if self.parent_hwnd != 0 {
                make_webview_children_clickthrough(HWND(
                    self.parent_hwnd as *mut core::ffi::c_void,
                ));
            }
            self.render_host_hwnd.set(hwnd.0 as isize);
        }
        found
    }

    /// Posts a native Win32 mouse message directly into `Chrome_RenderWidgetHostHWND`.
    fn post_native_mouse_message(
        &self,
        webview: &WebView,
        msg: u32,
        wparam: usize,
        local_x: i32,
        local_y: i32,
    ) -> bool {
        let Some(rwh) = self.resolve_render_host_hwnd(webview) else {
            return false;
        };
        let lparam = pack_mouse_lparam(local_x, local_y);
        // SAFETY: `rwh` was validated as a live child `HWND` (`Chrome_RenderWidgetHostHWND`);
        // `PostMessageW` enqueues the message asynchronously without blocking or stealing focus.
        unsafe { PostMessageW(Some(rwh), msg, WPARAM(wparam), lparam) }.is_ok()
    }
}

/// Packs client-local `(x, y)` coordinates into Win32 `WM_MOUSE*` `LPARAM` layout (`MAKELPARAM`).
#[inline]
fn pack_mouse_lparam(x: i32, y: i32) -> LPARAM {
    let lo = (x as i16) as u16 as usize;
    let hi = ((y as i16) as u16 as usize) << 16;
    LPARAM((hi | lo) as isize)
}

/// Applies `WS_EX_TRANSPARENT | WS_EX_NOACTIVATE` to a WebView2 child HWND so it never
/// intercepts native desktop hit-testing or steals drag-selection from Explorer's `SysListView32`,
/// while still accepting explicitly posted `WM_MOUSE*` messages via `PostMessageW`.
fn make_hwnd_clickthrough(hwnd: HWND) {
    if hwnd.0.is_null() {
        return;
    }
    // SAFETY: Reading and updating `GWL_EXSTYLE` on a validated live WebView2 child HWND.
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let wanted = ex | WS_EX_TRANSPARENT.0 | WS_EX_NOACTIVATE.0;
        if wanted != ex {
            let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, wanted as isize);
        }
    }
}

fn make_webview_children_clickthrough(root: HWND) {
    if root.0.is_null() {
        return;
    }
    unsafe extern "system" fn enum_proc(hwnd: HWND, _lparam: LPARAM) -> BOOL {
        make_hwnd_clickthrough(hwnd);
        BOOL(1)
    }
    // SAFETY: `EnumChildWindows` synchronously visits live descendant HWNDs under `root`.
    unsafe {
        let _ = EnumChildWindows(Some(root), Some(enum_proc), LPARAM(0));
    }
}

fn find_chrome_render_widget_host(root: HWND) -> Option<HWND> {
    if root.0.is_null() {
        return None;
    }
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let mut buf = [0u16; 64];
        // SAFETY: `buf` is valid writable UTF-16 memory for `GetClassNameW`.
        let len = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
        const TARGET: &[u8] = b"Chrome_RenderWidgetHostHWND";
        if len == TARGET.len()
            && buf[..len]
                .iter()
                .zip(TARGET.iter())
                .all(|(&u, &b)| u == u16::from(b))
        {
            // SAFETY: `lparam` carries a valid `*mut HWND` pointing to `found` in the caller stack.
            unsafe {
                *(lparam.0 as *mut HWND) = hwnd;
            }
            return BOOL(0);
        }
        BOOL(1)
    }

    let mut found = HWND::default();
    // SAFETY: `found` lives on the stack for the entire synchronous `EnumChildWindows` call.
    let _ = unsafe {
        EnumChildWindows(
            Some(root),
            Some(enum_proc),
            LPARAM(std::ptr::from_mut(&mut found) as isize),
        )
    };
    if found.0.is_null() { None } else { Some(found) }
}

#[cfg(test)]
mod tests {
    use super::{WEB_WALLPAPER_BROWSER_ARGS, pack_mouse_lparam};

    #[test]
    fn web_wallpaper_browser_args_stay_under_webview2_length_limit() {
        assert!(
            WEB_WALLPAPER_BROWSER_ARGS.len() < 520,
            "WEB_WALLPAPER_BROWSER_ARGS length {} risks WebView2 0x80070490",
            WEB_WALLPAPER_BROWSER_ARGS.len()
        );
        assert!(WEB_WALLPAPER_BROWSER_ARGS.contains("SpareRendererForSitePerProcess"));
        assert!(WEB_WALLPAPER_BROWSER_ARGS.contains("--optimize-for-size"));
        assert!(WEB_WALLPAPER_BROWSER_ARGS.contains("--num-raster-threads=2"));
    }

    #[test]
    fn pack_mouse_lparam_matches_win32_makelparam_layout() {
        let lp = pack_mouse_lparam(1234, 567);
        assert_eq!((lp.0 as usize) & 0xFFFF, 1234);
        assert_eq!(((lp.0 as usize) >> 16) & 0xFFFF, 567);
    }
}
