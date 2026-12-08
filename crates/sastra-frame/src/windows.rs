//! Windows: the frameless window's snap layouts and system menu.
//!
//! The frameless window keeps its real Windows styles (Tauri only removes the
//! visible frame), so animations, snapping, shadows, and rounded corners stay.
//! Two things need help, because the webview covers the whole window:
//!
//! - **Snap layouts.** Windows 11 offers them only over something that answers
//!   hit-tests with `HTMAXBUTTON`, and the webview can't. So an invisible child
//!   window sits exactly over the interface's maximise button and answers for
//!   it. The interface draws the button; this reports hover and press to it.
//! - **The system menu.** Right-clicking the bar should open it, as on any window.
//! - **The top edge.** A frameless window with a shadow resizes from its sides and
//!   bottom through the shadow, but its top needs a strip inside the window. Tauri's
//!   own strip is a window as large as the page, cut down to its edges with a region
//!   and drawn through a GDI surface, and keeping it composed over the webview makes
//!   every animation stutter while the window isn't maximised. So it's hidden, and a
//!   strip like the maximise button (layered, nothing to draw) covers only the top
//!   edge instead.
//!
//! The interface says where its button is in CSS pixels, measured from the
//! window's right edge. The window keeps it there at every size and scale, without
//! waiting for the interface, so the target never lags behind a resize.
//!
//! Each attached window has its own `Frame`, found from its handle; the child
//! windows' procedures find theirs through their parent.

use crate::FrameState;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const CLASS: &str = "SastraMaximiseButton";
const EDGE_CLASS: &str = "SastraTopEdge";
/// Tauri's resize strip (`tauri-runtime-wry`, `undecorated_resizing.rs`).
const TAURI_EDGE_CLASS: &str = "TAURI_DRAG_RESIZE_BORDERS";
const SUBCLASS_ID: usize = 0x5A57;
/// Not in every header: sent when a click would pass through to a non-client area.
const WM_NCMOUSELEAVE: u32 = 0x02A2;

/// One attached window: its handles, where the interface's maximise button is (in CSS
/// pixels), and what the bar draws.
struct Frame {
    parent: isize,
    /// Tells the window's interface what changed.
    notify: Box<dyn Fn(FrameState) + Send + Sync>,
    button: AtomicIsize,
    edge: AtomicIsize,
    right: AtomicU32,
    width: AtomicU32,
    height: AtomicU32,
    active: AtomicBool,
    hover: AtomicBool,
    pressed: AtomicBool,
    tracking: AtomicBool,
}

/// The attached windows. Looked up and released before any call into Windows, which
/// can send messages back to the procedures below.
static FRAMES: Mutex<Vec<Arc<Frame>>> = Mutex::new(Vec::new());

fn frame_of(parent: HWND) -> Option<Arc<Frame>> {
    let frames = FRAMES.lock().unwrap_or_else(|e| e.into_inner());
    frames.iter().find(|f| f.parent == parent as isize).cloned()
}

/// The frame of the button or edge child window `child`.
fn frame_of_child(child: HWND) -> Option<Arc<Frame>> {
    // SAFETY: GetParent accepts any handle, and returns null for an invalid one.
    frame_of(unsafe { GetParent(child) })
}

impl Frame {
    fn parent(&self) -> HWND {
        self.parent as HWND
    }

    fn state(&self) -> FrameState {
        FrameState {
            // SAFETY: IsZoomed accepts any handle, and returns false for an invalid one.
            maximized: unsafe { IsZoomed(self.parent()) } != 0,
            active: self.active.load(Ordering::Relaxed),
            hover: self.hover.load(Ordering::Relaxed),
            pressed: self.pressed.load(Ordering::Relaxed),
        }
    }

    fn tell_interface(&self) {
        (self.notify)(self.state());
    }
}

/// How the window looks right now; for a window that isn't attached, only `maximized`
/// is real.
pub fn state(hwnd: isize) -> FrameState {
    match frame_of(hwnd as HWND) {
        Some(frame) => frame.state(),
        // SAFETY: IsZoomed accepts any handle, and returns false for an invalid one.
        None => FrameState { maximized: unsafe { IsZoomed(hwnd as HWND) } != 0, active: true, hover: false, pressed: false },
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Sets up a window, once. If this fails, the title bar still works: the interface's
/// own button handles clicks, and only the snap layouts on hover are missing.
pub fn attach(hwnd: isize, notify: Box<dyn Fn(FrameState) + Send + Sync>) {
    let parent = hwnd as HWND;
    if frame_of(parent).is_some() {
        return;
    }
    let frame = Arc::new(Frame {
        parent: hwnd,
        notify,
        button: AtomicIsize::new(0),
        edge: AtomicIsize::new(0),
        right: AtomicU32::new(0),
        width: AtomicU32::new(0),
        height: AtomicU32::new(0),
        active: AtomicBool::new(true),
        hover: AtomicBool::new(false),
        pressed: AtomicBool::new(false),
        tracking: AtomicBool::new(false),
    });
    // In the list before the children exist, so their procedures find it from the start.
    FRAMES.lock().unwrap_or_else(|e| e.into_inner()).push(frame.clone());
    frame.button.store(invisible_child(parent, CLASS, Some(button_proc)) as isize, Ordering::Relaxed);
    frame.edge.store(invisible_child(parent, EDGE_CLASS, Some(edge_proc)) as isize, Ordering::Relaxed);
    // SAFETY: called on the main thread with the app's own window.
    unsafe { SetWindowSubclass(parent, Some(parent_proc), SUBCLASS_ID, 0) };
    place_button(&frame);
}

/// A child window that only answers hit-tests: layered with no bitmap, so there is
/// nothing to draw and the webview shows through. Null if Windows refused it.
fn invisible_child(parent: HWND, name: &str, proc: WNDPROC) -> HWND {
    let class = wide(name);
    // SAFETY: on the main thread with the app's own window. The class name outlives
    // RegisterClassExW and CreateWindowExW, which copy what they need. Registering a
    // class again, for a second window, fails harmlessly: the first one is used.
    unsafe {
        let instance = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null());
        let info = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: proc,
            hInstance: instance,
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassExW(&info);
        let child = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_NOREDIRECTIONBITMAP,
            class.as_ptr(),
            std::ptr::null(),
            WS_CHILD | WS_CLIPSIBLINGS,
            0,
            0,
            0,
            0,
            parent,
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        if !child.is_null() {
            SetLayeredWindowAttributes(child, 0, 255, LWA_ALPHA);
        }
        child
    }
}

/// The interface reports where its maximise button is, from the window's right edge.
pub fn set_button(hwnd: isize, right: f64, width: f64, height: f64) {
    let Some(frame) = frame_of(hwnd as HWND) else { return };
    let clean = |v: f64| if v.is_finite() { v.clamp(0.0, 4096.0).round() as u32 } else { 0 };
    frame.right.store(clean(right), Ordering::Relaxed);
    frame.width.store(clean(width), Ordering::Relaxed);
    frame.height.store(clean(height), Ordering::Relaxed);
    place_button(&frame);
}

/// Keeps the invisible button over the drawn one and the top edge along the top, both
/// above the webview.
fn place_button(frame: &Frame) {
    place_edge(frame);
    let button = frame.button.load(Ordering::Relaxed) as HWND;
    if button.is_null() {
        return;
    }
    let parent = frame.parent();
    // SAFETY: both handles belong to this app; these calls fail harmlessly if either is gone.
    unsafe {
        let dpi = GetDpiForWindow(parent).max(96) as i64;
        let scale = |css: u32| ((css as i64 * dpi + 95) / 96) as i32;
        let (width, height) = (scale(frame.width.load(Ordering::Relaxed)), scale(frame.height.load(Ordering::Relaxed)));
        if width == 0 || height == 0 {
            ShowWindow(button, SW_HIDE);
            return;
        }
        let mut client: RECT = std::mem::zeroed();
        GetClientRect(parent, &mut client);
        // The top few pixels resize the window, as on a normal title bar, except when
        // maximised, where the very top of the screen should still hit the button.
        let top = if IsZoomed(parent) != 0 { 0 } else { GetSystemMetricsForDpi(SM_CYFRAME, dpi as u32) };
        let x = client.right - scale(frame.right.load(Ordering::Relaxed)) - width;
        SetWindowPos(button, HWND_TOP, x, top, width, (height - top).max(1), SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOSENDCHANGING);
    }
}

/// The top edge runs the window's width, as tall as a resize border, and goes away when
/// maximised. Tauri's strip is hidden here every time: Tauri adds it again if the window
/// is made resizable again, and it never shows a hidden one itself.
fn place_edge(frame: &Frame) {
    let parent = frame.parent();
    let tauri_class = wide(TAURI_EDGE_CLASS);
    // SAFETY: handles belonging to this app, or null; these calls fail harmlessly if one is gone.
    unsafe {
        let tauri = FindWindowExW(parent, std::ptr::null_mut(), tauri_class.as_ptr(), std::ptr::null());
        if !tauri.is_null() {
            ShowWindow(tauri, SW_HIDE);
        }
        let edge = frame.edge.load(Ordering::Relaxed) as HWND;
        if edge.is_null() {
            return;
        }
        let resizable = GetWindowLongPtrW(parent, GWL_STYLE) as u32 & WS_SIZEBOX != 0;
        if IsZoomed(parent) != 0 || !resizable {
            ShowWindow(edge, SW_HIDE);
            return;
        }
        let dpi = GetDpiForWindow(parent).max(96);
        let mut client: RECT = std::mem::zeroed();
        GetClientRect(parent, &mut client);
        let height = GetSystemMetricsForDpi(SM_CYFRAME, dpi);
        SetWindowPos(edge, HWND_TOP, 0, 0, client.right, height, SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOSENDCHANGING);
    }
}

/// Which part of the top edge a point in screen pixels is on: the corners resize two ways.
unsafe fn edge_hit(edge: HWND, lparam: LPARAM) -> u32 {
    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
    let mut rect: RECT = std::mem::zeroed();
    GetWindowRect(edge, &mut rect);
    let dpi = GetDpiForWindow(edge).max(96);
    let corner = GetSystemMetricsForDpi(SM_CXFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
    if x < rect.left + corner {
        HTTOPLEFT
    } else if x >= rect.right - corner {
        HTTOPRIGHT
    } else {
        HTTOP
    }
}

fn set_hover(frame: &Frame, hover: bool, pressed: bool) {
    let was = (frame.hover.swap(hover, Ordering::Relaxed), frame.pressed.swap(pressed, Ordering::Relaxed));
    if was != (hover, pressed) {
        frame.tell_interface();
    }
}

fn toggle_maximize(parent: HWND) {
    // SAFETY: posting to the app's own window; WM_SYSCOMMAND takes the usual route, so
    // the system's animation plays and the interface's other windows are told.
    unsafe {
        let command = if IsZoomed(parent) != 0 { SC_RESTORE } else { SC_MAXIMIZE };
        PostMessageW(parent, WM_SYSCOMMAND, command as WPARAM, 0);
    }
}

/// Opens the window's system menu at the pointer, or at the bar's corner if it came from
/// the keyboard. Must run on the main thread.
pub fn show_system_menu(hwnd: isize, from_keyboard: bool) {
    let parent = hwnd as HWND;
    // SAFETY: the app's own window on its own thread. The menu belongs to the window
    // and isn't destroyed here.
    unsafe {
        let mut at = POINT { x: 0, y: 0 };
        if from_keyboard {
            let mut window: RECT = std::mem::zeroed();
            GetWindowRect(parent, &mut window);
            let dpi = GetDpiForWindow(parent).max(96) as i32;
            at = POINT { x: window.left + 8 * dpi / 96, y: window.top + 56 * dpi / 96 };
        } else {
            GetCursorPos(&mut at);
        }
        let menu = GetSystemMenu(parent, 0);
        if menu.is_null() {
            return;
        }
        // Windows only keeps these up to date when it opens the menu itself.
        let maximized = IsZoomed(parent) != 0;
        let enable = |item: u32, on: bool| {
            EnableMenuItem(menu, item, MF_BYCOMMAND | if on { MF_ENABLED } else { MF_GRAYED });
        };
        enable(SC_RESTORE, maximized);
        enable(SC_MOVE, !maximized);
        enable(SC_SIZE, !maximized);
        enable(SC_MINIMIZE, true);
        enable(SC_MAXIMIZE, !maximized);
        enable(SC_CLOSE, true);
        SetMenuDefaultItem(menu, if maximized { SC_RESTORE } else { SC_MAXIMIZE }, 0);
        SetForegroundWindow(parent);
        let chosen = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_LEFTBUTTON | TPM_RIGHTBUTTON, at.x, at.y, 0, parent, std::ptr::null());
        if chosen != 0 {
            PostMessageW(parent, WM_SYSCOMMAND, chosen as WPARAM, 0);
        }
    }
}

/// Windows places the snap layouts menu under the rectangle it's given here. Left alone
/// it assumes a standard, shorter title bar, and the menu opens on top of the button.
/// Reporting the real one, which runs to the bar's bottom, opens it clear of the button.
unsafe fn report_button(frame: &Frame, lparam: LPARAM) {
    const MAXIMIZE_BUTTON: usize = 3;
    let button = frame.button.load(Ordering::Relaxed) as HWND;
    if button.is_null() || lparam == 0 {
        return;
    }
    let mut rect: RECT = std::mem::zeroed();
    if GetWindowRect(button, &mut rect) != 0 {
        (*(lparam as *mut TITLEBARINFOEX)).rgrect[MAXIMIZE_BUTTON] = rect;
    }
}

unsafe extern "system" fn button_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // The whole point: Windows now treats this as the window's maximise button.
    if msg == WM_NCHITTEST {
        return HTMAXBUTTON as LRESULT;
    }
    let Some(frame) = frame_of_child(hwnd) else { return DefWindowProcW(hwnd, msg, wparam, lparam) };
    match msg {
        WM_NCMOUSEMOVE => {
            if !frame.tracking.swap(true, Ordering::Relaxed) {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE | TME_NONCLIENT,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut track);
            }
            set_hover(&frame, true, frame.pressed.load(Ordering::Relaxed));
            // Left to run by default, so the system's handling of the button still happens.
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_NCMOUSELEAVE => {
            frame.tracking.store(false, Ordering::Relaxed);
            set_hover(&frame, false, false);
            0
        }
        // Handled here: by default these would act on this child, not on the app's window.
        WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK => {
            set_hover(&frame, true, true);
            0
        }
        WM_NCLBUTTONUP => {
            let pressed = frame.pressed.load(Ordering::Relaxed);
            set_hover(&frame, true, false);
            if pressed {
                toggle_maximize(frame.parent());
            }
            0
        }
        WM_NCRBUTTONDOWN => 0,
        WM_NCRBUTTONUP => {
            show_system_menu(frame.parent, false);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn edge_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        // The resize cursors come from this, through WM_SETCURSOR's default handling.
        WM_NCHITTEST => edge_hit(hwnd, lparam) as LRESULT,
        // Resizing belongs to the app's window: handed over with the same edge and point,
        // so the system's own sizing loop runs as from a real frame (and a double-click on
        // the top edge stretches the window to the screen's height).
        WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK => {
            PostMessageW(GetParent(hwnd), msg, wparam, lparam);
            0
        }
        WM_NCRBUTTONUP => {
            show_system_menu(GetParent(hwnd) as isize, false);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn parent_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, _id: usize, _data: usize) -> LRESULT {
    if msg == WM_NCDESTROY {
        RemoveWindowSubclass(hwnd, Some(parent_proc), SUBCLASS_ID);
        FRAMES.lock().unwrap_or_else(|e| e.into_inner()).retain(|f| f.parent != hwnd as isize);
        return DefSubclassProc(hwnd, msg, wparam, lparam);
    }
    let watched = matches!(msg, WM_NCACTIVATE | WM_GETTITLEBARINFOEX | WM_SIZE | WM_DPICHANGED);
    let Some(frame) = watched.then(|| frame_of(hwnd)).flatten() else { return DefSubclassProc(hwnd, msg, wparam, lparam) };
    // wparam says whether the window now looks active, which is what the bar shows.
    if msg == WM_NCACTIVATE && frame.active.swap(wparam != 0, Ordering::Relaxed) != (wparam != 0) {
        frame.tell_interface();
    }
    let result = DefSubclassProc(hwnd, msg, wparam, lparam);
    if msg == WM_GETTITLEBARINFOEX {
        report_button(&frame, lparam);
    }
    if msg == WM_SIZE || msg == WM_DPICHANGED {
        if wparam != SIZE_MINIMIZED as WPARAM {
            place_button(&frame);
        }
        if msg == WM_SIZE {
            frame.tell_interface();
        }
    }
    result
}
