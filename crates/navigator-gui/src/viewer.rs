//! Read-only text viewer window.
//!
//! A single modeless top-level window with a read-only multiline `EDIT` on
//! top and a `Close` button below. Used for screens that are "here is a
//! block of text, copy what you need" — currently:
//!
//!   * Alt+Enter → file / folder properties.
//!   * Alt+L     → recursive TOML dump of the focused folder.
//!
//! Shares one class + one singleton HWND (like `progress`); the text is
//! replaced on each open rather than accumulated, and the window is
//! brought to the front with keyboard focus on the edit so screen readers
//! start reading immediately.
//!
//! Separate from `progress` on purpose: the progress window's API (post
//! log lines, cancel, done) doesn't match a one-shot "set the text" flow,
//! and conflating them would reopen the progress window every time the
//! user hit Alt+Enter.
//!
//! **Copy is a button, not just Ctrl+C.** The text arrives selected so
//! Ctrl+C works the moment the window opens, but that only holds until
//! the user moves the caret to read — and the whole point of these
//! screens is to be read before they're copied. The button copies the
//! entire body regardless of what is selected, and says so, so a
//! screen-reader user gets confirmation the clipboard actually changed.

use std::ffi::c_void;

use once_cell::sync::OnceCell;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{DEFAULT_GUI_FONT, GetStockObject};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::{
    BS_PUSHBUTTON, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW,
    DestroyWindow, GWLP_USERDATA, GetClientRect, GetWindowLongPtrW, HCURSOR, HMENU, IDC_ARROW,
    LoadCursorW, MoveWindow, RegisterClassExW, SW_HIDE, SW_SHOW, SendMessageW, SetWindowLongPtrW,
    SetWindowTextW, ShowWindow, WINDOW_EX_STYLE, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_SETFOCUS,
    WM_SETFONT, WM_SIZE, WNDCLASSEXW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_OVERLAPPED, WS_SIZEBOX,
    WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};
use windows::core::{PCWSTR, w};

const IDC_EDIT: u16 = 401;
const IDC_BTN_CLOSE: u16 = 402;
const IDC_BTN_COPY: u16 = 403;
const IDC_BTN_ACTION: u16 = 404;

const CLASS: PCWSTR = w!("NavigatorTextViewer");

struct Data {
    edit: HWND,
    /// Hidden until a [`ViewerTail`] brings a [`ViewerAction`]; sits
    /// between the field and Copy in the tab order.
    btn_action: HWND,
    btn_copy: HWND,
    btn_close: HWND,
    /// The **main** window — our owner, not this window. Kept so the Copy
    /// button can reach `AppState` for the spoken confirmation.
    ///
    /// It has to be captured at creation: `build_children` is handed the
    /// viewer's own hwnd, and both windows keep a pointer in
    /// `GWLP_USERDATA`, so passing the wrong one to
    /// `crate::window::window_data` reads this very `Data` back as a
    /// `WindowData`.
    owner: HWND,
    /// Exactly what the edit is showing, CR-LF normalised. Copying from
    /// here rather than re-reading the control keeps the button
    /// independent of the selection and skips a second allocation of a
    /// body that can run to megabytes.
    body: String,
    /// Which [`show_tagged`] call put `body` here (0: an untagged show).
    /// A late [`replace_tail`] for an earlier show must not edit a body
    /// that has since been replaced — same title or not.
    token: u64,
    /// The text the last [`replace_tail`] put at the end of `body` (CR-LF
    /// form) — what a pressed action replaces with its pending line.
    tail: String,
    /// What the action button does, while it is shown.
    action: Option<ViewerAction>,
}

/// A late part of a tagged body: replaces `placeholder` at its end.
pub struct ViewerTail {
    pub token: u64,
    pub placeholder: String,
    pub text: String,
    /// Spoken once it lands; the reader is usually elsewhere in the field.
    pub spoken: String,
    /// Shows the action button for this text (hidden otherwise).
    pub action: Option<ViewerAction>,
    /// The user asked for this text (pressed the action button): focus the
    /// field and put the caret at the start of it, rather than leaving the
    /// caret where it was.
    pub focus: bool,
}

/// A one-shot button offered with a [`ViewerTail`]. Pressing it hides the
/// button, focuses the field, swaps the tail for `pending`, and calls
/// `run(token, pending)` on the UI thread — which must not block: it
/// spawns the work and answers later with a [`ViewerTail`] whose
/// placeholder is `pending`.
pub struct ViewerAction {
    pub label: String,
    pub pending: String,
    pub run: Box<dyn FnOnce(u64, String) + Send>,
}

static NEXT_TOKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// A fresh token for [`show_tagged`] / [`replace_tail`]. Callable from any
/// thread: the worker takes one before posting the show.
pub fn new_token() -> u64 {
    NEXT_TOKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Show `text` in the viewer, replacing whatever was there. `parent` is
/// the main application window; the viewer is modeless but owned so it
/// closes with the app. Focuses the edit control so the user can
/// immediately Ctrl+A / Ctrl+C to copy.
pub fn show(parent: HWND, title: &str, text: &str) {
    show_tagged(parent, title, text, 0);
}

/// [`show`], remembering `token` so a later [`replace_tail`] carrying the
/// same token can finish the body in place.
pub fn show_tagged(parent: HWND, title: &str, text: &str, token: u64) {
    let hwnd = match ensure_window(parent) {
        Ok(h) => h,
        Err(e) => {
            tracing::warn!("viewer window create failed: {e:?}");
            return;
        }
    };
    set_title(hwnd, title);
    if let Some(d) = unsafe { data(hwnd) } {
        d.body = set_edit_text(d.edit, text);
        d.token = token;
        d.tail.clear();
        // An action belonged to the body it came with.
        if d.action.take().is_some() {
            unsafe {
                let _ = ShowWindow(d.btn_action, SW_HIDE);
            }
            layout_with(hwnd, d);
        }
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        bring_to_foreground(hwnd, d.edit);
    }
}

static SINGLETON: OnceCell<std::sync::Mutex<Option<isize>>> = OnceCell::new();

fn ensure_window(parent: HWND) -> windows::core::Result<HWND> {
    ensure_class()?;
    let hinstance = unsafe { GetModuleHandleW(None)? };

    // Singleton: reuse the existing viewer if still alive.
    let cell = SINGLETON.get_or_init(|| std::sync::Mutex::new(None));
    if let Some(raw) = *cell.lock().unwrap() {
        let h = HWND(raw as *mut c_void);
        if unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(h)) }.as_bool() {
            return Ok(h);
        }
    }

    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            w!("Viewer"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_SIZEBOX,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            720,
            520,
            Some(parent),
            None,
            Some(hinstance.into()),
            None,
        )?
    };
    let data = Box::new(build_children(hwnd, parent));
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(data) as isize);
    }
    *cell.lock().unwrap() = Some(hwnd.0 as isize);
    // Initial layout pass so the edit fills the client area before first
    // paint (CreateWindowExW uses the initial size; WM_SIZE fires on any
    // later resize).
    layout(hwnd);
    Ok(hwnd)
}

fn bring_to_foreground(hwnd: HWND, focus_target: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::{
        HWND_TOP, SWP_NOMOVE, SWP_NOSIZE, SetForegroundWindow, SetWindowPos,
    };
    unsafe {
        let _ = SetWindowPos(hwnd, Some(HWND_TOP), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(focus_target));
        // EM_SETSEL (0x00B1) with (0, -1) selects everything so the user
        // can Ctrl+C immediately. Narrator reads "selected" on focus.
        SendMessageW(focus_target, 0x00B1, Some(WPARAM(0)), Some(LPARAM(-1)));
    }
}

fn ensure_class() -> windows::core::Result<()> {
    static REG: OnceCell<()> = OnceCell::new();
    if REG.get().is_some() {
        return Ok(());
    }
    let hinstance = unsafe { GetModuleHandleW(None)? };
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or(HCURSOR::default()),
            lpszClassName: CLASS,
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 {
            return Err(windows::core::Error::from_thread());
        }
    }
    let _ = REG.set(());
    Ok(())
}

/// Build the viewer's children. `hwnd` is the viewer; `owner` is the main
/// window it belongs to (see [`Data::owner`]).
fn build_children(hwnd: HWND, owner: HWND) -> Data {
    let font = unsafe { GetStockObject(DEFAULT_GUI_FONT) };
    let apply_font = |h: HWND| unsafe {
        SendMessageW(
            h,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
    };

    let edit = mkmulti(hwnd, 10, 10, 700, 440, IDC_EDIT);
    apply_font(edit);
    // Release Tab to the parent so Tab cycles edit → Copy → Close instead
    // of inserting a tab character.
    crate::window::install_tab_nav(edit);
    // Multi-line EDIT swallows VK_ESCAPE — subclass turns it into
    // WM_CLOSE on the parent so Esc actually closes the window.
    crate::window::install_esc_close(edit);
    // Created first among the buttons so Tab runs edit → action → Copy →
    // Close; hidden (and so out of the tab order) until offered.
    let btn_action = mkbutton(hwnd, "", 300, 460, 210, 28, IDC_BTN_ACTION);
    apply_font(btn_action);
    crate::window::install_esc_close(btn_action);
    unsafe {
        let _ = ShowWindow(btn_action, SW_HIDE);
    }
    // Created before Close so Tab runs edit → Copy → Close.
    let btn_copy = mkbutton(hwnd, "Cop&y all", 520, 460, 90, 28, IDC_BTN_COPY);
    apply_font(btn_copy);
    crate::window::install_esc_close(btn_copy);
    let btn_close = mkbutton(hwnd, "&Close", 620, 460, 80, 28, IDC_BTN_CLOSE);
    apply_font(btn_close);
    crate::window::install_esc_close(btn_close);
    Data {
        edit,
        btn_action,
        btn_copy,
        btn_close,
        owner,
        body: String::new(),
        token: 0,
        tail: String::new(),
        action: None,
    }
}

fn layout(hwnd: HWND) {
    if let Some(d) = unsafe { data(hwnd) } {
        layout_with(hwnd, d);
    }
}

/// [`layout`] for callers already holding the window's `Data`.
fn layout_with(hwnd: HWND, d: &Data) {
    let mut rc = windows::Win32::Foundation::RECT::default();
    if unsafe { GetClientRect(hwnd, &raw mut rc) }.is_err() {
        return;
    }
    let w = (rc.right - rc.left).max(0);
    let h = (rc.bottom - rc.top).max(0);
    let pad = 10;
    let btn_w = 80;
    let copy_w = 90;
    let btn_h = 28;
    let edit_h = (h - btn_h - pad * 3).max(40);
    let btn_y = pad + edit_h + pad;
    let close_x = (w - btn_w - pad).max(pad);
    unsafe {
        let _ = MoveWindow(d.edit, pad, pad, (w - pad * 2).max(40), edit_h, true);
        let _ = MoveWindow(
            d.btn_copy,
            (close_x - copy_w - pad).max(pad),
            btn_y,
            copy_w,
            btn_h,
            true,
        );
        let _ = MoveWindow(d.btn_close, close_x, btn_y, btn_w, btn_h, true);
        let action_w = 210;
        let copy_x = (close_x - copy_w - pad).max(pad);
        let _ = MoveWindow(
            d.btn_action,
            (copy_x - action_w - pad).max(pad),
            btn_y,
            action_w,
            btn_h,
            true,
        );
    }
}

/// The action button was pressed: hide it, keep the user in the field,
/// show the pending line in place of the offer, and start the work.
fn press_action(hwnd: HWND) {
    let Some(d) = (unsafe { data(hwnd) }) else {
        return;
    };
    let Some(action) = d.action.take() else {
        return;
    };
    unsafe {
        // Focus first: hiding the focused button would leave focus nowhere.
        let _ = SetFocus(Some(d.edit));
        let _ = ShowWindow(d.btn_action, SW_HIDE);
    }
    layout_with(hwnd, d);
    let tail = std::mem::take(&mut d.tail);
    let pending = crlf(&action.pending);
    if splice(d, &tail, &pending).is_some() {
        d.tail = pending;
    }
    (action.run)(d.token, action.pending);
}

/// Put the whole body on the clipboard and say whether it landed. Routed
/// through `AppState` for the announcement because a screen-reader user
/// gets no other feedback from a button that changes nothing on screen.
fn copy_all(hwnd: HWND) {
    let Some(d) = (unsafe { data(hwnd) }) else {
        return;
    };
    let state = unsafe { crate::window::window_data(d.owner) }.map(|w| w.state.clone());
    if d.body.is_empty() {
        if let Some(s) = state {
            s.say("nothing to copy", true);
        }
        return;
    }
    let chars = d.body.chars().count();
    match crate::app::set_clipboard_text(Some(hwnd), &d.body) {
        Ok(()) => {
            if let Some(s) = state {
                s.say(&format!("copied, {chars} characters"), true);
            }
        }
        Err(e) => {
            tracing::warn!("viewer copy failed: {e}");
            if let Some(s) = state {
                s.say("copy failed", true);
            }
        }
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_SIZE => {
            layout(hwnd);
            LRESULT(0)
        }
        WM_COMMAND => unsafe {
            let cmd = (wp.0 & 0xFFFF) as u16;
            match cmd {
                IDC_BTN_COPY => copy_all(hwnd),
                IDC_BTN_ACTION => press_action(hwnd),
                IDC_BTN_CLOSE => {
                    let _ = DestroyWindow(hwnd);
                }
                // IDOK (1) — Enter on the default button path. Close too.
                1 => {
                    let _ = DestroyWindow(hwnd);
                }
                // IDCANCEL (2) — Esc.
                2 => {
                    let _ = DestroyWindow(hwnd);
                }
                _ => {}
            }
            LRESULT(0)
        },
        // Activation (alt-tab back, a UAC prompt closing) focuses the
        // frame itself; the field is where the reader belongs. Found by id
        // rather than through `Data`, which a caller up the stack may hold.
        WM_SETFOCUS => unsafe {
            if let Ok(edit) =
                windows::Win32::UI::WindowsAndMessaging::GetDlgItem(Some(hwnd), i32::from(IDC_EDIT))
            {
                let _ = SetFocus(Some(edit));
            }
            LRESULT(0)
        },
        WM_CLOSE => unsafe {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        },
        WM_DESTROY => unsafe {
            let raw = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
            if raw != 0 {
                let _ = Box::from_raw(raw as *mut Data);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            if let Some(cell) = SINGLETON.get() {
                *cell.lock().unwrap() = None;
            }
            LRESULT(0)
        },
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

unsafe fn data<'a>(hwnd: HWND) -> Option<&'a mut Data> {
    let raw = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
    if raw == 0 {
        None
    } else {
        Some(unsafe { &mut *(raw as *mut Data) })
    }
}

/// Finish the body shown by `tail.token`: replace its `placeholder`
/// suffix with `tail.text`, offer `tail.action` if any, and — only when
/// `tail.focus` — move focus and caret to the new text. Otherwise the
/// reader is not disturbed (see [`splice`]). Returns false, changing
/// nothing, when the window is gone, shows a different body, or no longer
/// ends with the placeholder.
pub fn replace_tail(tail: ViewerTail) -> bool {
    if tail.token == 0 {
        return false;
    }
    let Some(raw) = SINGLETON.get().and_then(|c| *c.lock().unwrap()) else {
        return false;
    };
    let hwnd = HWND(raw as *mut c_void);
    if !unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(hwnd)) }.as_bool() {
        return false;
    }
    let Some(d) = (unsafe { data(hwnd) }) else {
        return false;
    };
    if d.token != tail.token {
        return false;
    }
    let text = crlf(&tail.text);
    let Some(start) = splice(d, &crlf(&tail.placeholder), &text) else {
        return false;
    };
    d.tail = text.clone();

    if let Some(action) = tail.action {
        let label: Vec<u16> = action.label.encode_utf16().chain([0]).collect();
        unsafe {
            let _ = SetWindowTextW(d.btn_action, PCWSTR(label.as_ptr()));
            let _ = ShowWindow(d.btn_action, SW_SHOW);
        }
        d.action = Some(action);
        layout_with(hwnd, d);
    }

    if tail.focus {
        // Land on the section's first line (past the blank line it opens
        // with), scrolled into view, with the field focused.
        let lead = text.len() - text.trim_start_matches(['\r', '\n']).len();
        let caret = start + lead;
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(hwnd);
            let _ = SetFocus(Some(d.edit));
            SendMessageW(
                d.edit,
                EM_SETSEL,
                Some(WPARAM(caret)),
                Some(LPARAM(caret as isize)),
            );
            SendMessageW(d.edit, EM_SCROLLCARET, None, None);
        }
    }
    true
}

/// Replace the `placeholder` suffix of the body (both CR-LF form) with
/// `text` through `EM_REPLACESEL`, keeping the caret, the selection and
/// the scroll position where they were (`SetWindowTextW` would put the
/// caret back at the top). A body that was entirely selected — the state
/// it opens in — stays entirely selected, so Ctrl+C still copies
/// everything. Returns the UTF-16 offset the new text starts at, or
/// `None` when the body doesn't end with `placeholder`.
fn splice(d: &mut Data, placeholder: &str, text: &str) -> Option<usize> {
    if placeholder.is_empty() || !d.body.ends_with(placeholder) {
        return None;
    }
    let old_len = d.body.encode_utf16().count();
    let start = old_len - placeholder.encode_utf16().count();
    let new_body = format!("{}{}", &d.body[..d.body.len() - placeholder.len()], text);
    let new_len = new_body.encode_utf16().count();

    let edit = d.edit;
    let (mut sel_a, mut sel_b) = (0u32, 0u32);
    unsafe {
        SendMessageW(
            edit,
            EM_GETSEL,
            Some(WPARAM(&raw mut sel_a as usize)),
            Some(LPARAM(&raw mut sel_b as isize)),
        );
        let first = SendMessageW(edit, EM_GETFIRSTVISIBLELINE, None, None).0;
        SendMessageW(
            edit,
            EM_SETSEL,
            Some(WPARAM(start)),
            Some(LPARAM(old_len as isize)),
        );
        let w: Vec<u16> = text.encode_utf16().chain([0]).collect();
        SendMessageW(
            edit,
            EM_REPLACESEL,
            Some(WPARAM(0)),
            Some(LPARAM(w.as_ptr() as isize)),
        );
        // Entirely selected stays entirely selected; anything else is
        // restored as it was — clamped, in case it reached into the
        // placeholder that is now gone.
        let (a, b) = if sel_a == 0 && sel_b as usize >= old_len {
            (0, new_len)
        } else {
            ((sel_a as usize).min(start), (sel_b as usize).min(start))
        };
        SendMessageW(edit, EM_SETSEL, Some(WPARAM(a)), Some(LPARAM(b as isize)));
        let now = SendMessageW(edit, EM_GETFIRSTVISIBLELINE, None, None).0;
        if now != first {
            SendMessageW(
                edit,
                EM_LINESCROLL,
                Some(WPARAM(0)),
                Some(LPARAM(first - now)),
            );
        }
    }
    d.body = new_body;
    Some(start)
}

fn set_title(hwnd: HWND, s: &str) {
    let w: Vec<u16> = s.encode_utf16().chain([0]).collect();
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR(w.as_ptr()));
    }
}

/// Push `s` into the edit and hand the CR-LF normalised form back, which
/// is what the Copy button puts on the clipboard.
fn set_edit_text(edit: HWND, s: &str) -> String {
    let buf = crlf(s);
    let w: Vec<u16> = buf.encode_utf16().chain([0]).collect();
    unsafe {
        let _ = SetWindowTextW(edit, PCWSTR(w.as_ptr()));
    }
    buf
}

/// EDIT expects CR-LF line breaks; LF-only leaves everything on one
/// visible row. Normalise \n to \r\n without doubling up existing \r\n.
fn crlf(s: &str) -> String {
    let mut buf = String::with_capacity(s.len());
    let mut prev = '\0';
    for c in s.chars() {
        if c == '\n' && prev != '\r' {
            buf.push('\r');
        }
        buf.push(c);
        prev = c;
    }
    buf
}

fn mkmulti(parent: HWND, x: i32, y: i32, w: i32, h: i32, id: u16) -> HWND {
    let style = WS_CHILD.0
        | WS_VISIBLE.0
        | WS_BORDER.0
        | WS_VSCROLL
        | WS_HSCROLL
        | ES_MULTILINE
        | ES_READONLY
        | ES_AUTOVSCROLL
        | ES_AUTOHSCROLL
        | WS_TABSTOP.0;
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            w!(""),
            windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(style),
            x,
            y,
            w,
            h,
            Some(parent),
            Some(HMENU(id as isize as *mut c_void)),
            Some(GetModuleHandleW(None).unwrap().into()),
            None,
        )
        .unwrap()
    }
}

fn mkbutton(parent: HWND, text: &str, x: i32, y: i32, w: i32, h: i32, id: u16) -> HWND {
    let t: Vec<u16> = text.encode_utf16().chain([0]).collect();
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            PCWSTR(t.as_ptr()),
            windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(
                WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_PUSHBUTTON as u32,
            ),
            x,
            y,
            w,
            h,
            Some(parent),
            Some(HMENU(id as isize as *mut c_void)),
            Some(GetModuleHandleW(None).unwrap().into()),
            None,
        )
        .unwrap()
    }
}

const EM_GETSEL: u32 = 0x00B0;
const EM_SETSEL: u32 = 0x00B1;
const EM_LINESCROLL: u32 = 0x00B6;
const EM_SCROLLCARET: u32 = 0x00B7;
const EM_REPLACESEL: u32 = 0x00C2;
const EM_GETFIRSTVISIBLELINE: u32 = 0x00CE;

const WS_VSCROLL: u32 = 0x00200000;
const WS_HSCROLL: u32 = 0x00100000;
const ES_MULTILINE: u32 = 0x0004;
const ES_READONLY: u32 = 0x0800;
const ES_AUTOVSCROLL: u32 = 0x0040;
const ES_AUTOHSCROLL: u32 = 0x0080;
