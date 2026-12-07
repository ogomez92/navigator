//! File → New encrypted folder…: name, password, and the password again.
//!
//! A real `#32770` dialog via [`crate::dialog::run_modal`], like every
//! other prompt. The checks run on OK and keep the dialog open, with a
//! message box (read by the screen reader on its own) naming what to fix
//! and the caret put back in that field.

use std::ffi::c_void;
use std::iter::once;
use std::sync::Arc;

use parking_lot::Mutex;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{DEFAULT_GUI_FONT, GetStockObject};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::{
    BS_PUSHBUTTON, CreateWindowExW, EndDialog, GetWindowLongPtrW, HMENU, MB_ICONWARNING, MB_OK,
    MessageBoxW, SendMessageW, SetWindowLongPtrW, WINDOW_EX_STYLE, WINDOW_LONG_PTR_INDEX,
    WINDOW_STYLE, WM_COMMAND, WM_INITDIALOG, WM_SETFONT, WS_BORDER, WS_CHILD, WS_TABSTOP,
    WS_VISIBLE,
};
use windows::core::{PCWSTR, w};

use navigator_rclone::vault::Secret;

const DWLP_USER: WINDOW_LONG_PTR_INDEX = WINDOW_LONG_PTR_INDEX(16);
const ES_PASSWORD: u32 = 0x0020;
const ES_AUTOHSCROLL: u32 = 0x0080;
const EM_SETSEL: u32 = 0x00B1;

const ID_NAME: u16 = 741;
const ID_PW: u16 = 742;
const ID_PW2: u16 = 743;
const ID_BTN_OK: u16 = 1;
const ID_BTN_CANCEL: u16 = 2;

/// Shortest password accepted for a new vault. The key is derived with
/// scrypt, which slows guessing, but nothing makes a short password long.
pub const MIN_PASSWORD_CHARS: usize = 10;

/// What the user asked for.
pub struct NewVault {
    pub name: String,
    pub password: Secret,
}

struct Data {
    name: HWND,
    pw: HWND,
    pw2: HWND,
    result: Arc<Mutex<Option<NewVault>>>,
}

struct Init {
    location: String,
    result: Arc<Mutex<Option<NewVault>>>,
}

/// Ask for a new vault's folder name and password. `location` is where
/// the folder will be made, shown so the user knows.
pub fn ask(parent: HWND, location: &str) -> Option<NewVault> {
    let result = Arc::new(Mutex::new(None::<NewVault>));
    let init = Box::into_raw(Box::new(Init {
        location: location.to_string(),
        result: result.clone(),
    })) as isize;
    crate::dialog::run_modal(
        parent,
        "New encrypted folder — navigator",
        280,
        190,
        Some(dialog_proc),
        init,
    );
    result.lock().take()
}

/// What is wrong with a new vault's name or passwords, and which field to
/// fix. Pure.
pub fn check(name: &str, pw: &str, pw2: &str) -> Result<(), (u16, &'static str)> {
    let n = name.trim();
    if n.is_empty() {
        return Err((ID_NAME, "Type a name for the new folder."));
    }
    if n == "."
        || n == ".."
        || n.chars()
            .any(|c| "\\/:*?\"<>|".contains(c) || c.is_control())
    {
        return Err((
            ID_NAME,
            "A folder name can't contain \\ / : * ? \" < > | or be . or ..",
        ));
    }
    if pw.chars().count() < MIN_PASSWORD_CHARS {
        return Err((ID_PW, "Use a password of at least 10 characters."));
    }
    if pw.trim() != pw {
        return Err((
            ID_PW,
            "The password starts or ends with a space. Remove it; it is too easy to lose.",
        ));
    }
    if pw != pw2 {
        return Err((
            ID_PW2,
            "The two passwords don't match. Type the password again.",
        ));
    }
    Ok(())
}

unsafe extern "system" fn dialog_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    match msg {
        WM_INITDIALOG => unsafe {
            let init: Init = *Box::from_raw(lp.0 as *mut Init);
            let font = GetStockObject(DEFAULT_GUI_FONT);
            let f = |h: HWND| {
                SendMessageW(
                    h,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
                h
            };
            let mut y = 10;
            f(mkstatic(
                hwnd,
                &format!("In {}", init.location),
                10,
                y,
                400,
                20,
            ));
            y += 22;
            f(mkstatic(
                hwnd,
                "Files in it are encrypted with rclone crypt, names included, and open with rclone on any system. \
                 If the password is lost, the files are lost: there is no way to recover them.",
                10,
                y,
                400,
                48,
            ));
            y += 54;
            f(mkstatic(hwnd, "Folder &name:", 10, y + 3, 120, 20));
            let name = f(mkedit(hwnd, 135, y, 275, ID_NAME, false));
            y += 32;
            f(mkstatic(hwnd, "&Password:", 10, y + 3, 120, 20));
            let pw = f(mkedit(hwnd, 135, y, 275, ID_PW, true));
            y += 32;
            f(mkstatic(hwnd, "&Confirm password:", 10, y + 3, 120, 20));
            let pw2 = f(mkedit(hwnd, 135, y, 275, ID_PW2, true));
            y += 40;
            f(mkbutton(hwnd, "Create", 240, y, 80, 26, ID_BTN_OK));
            f(mkbutton(hwnd, "Cancel", 330, y, 80, 26, ID_BTN_CANCEL));
            let data = Box::new(Data {
                name,
                pw,
                pw2,
                result: init.result,
            });
            SetWindowLongPtrW(hwnd, DWLP_USER, Box::into_raw(data) as isize);
            1
        },
        WM_COMMAND => unsafe {
            let cmd = (wp.0 & 0xFFFF) as u16;
            let Some(d) = data(hwnd) else { return 0 };
            match cmd {
                ID_BTN_OK => {
                    let name = crate::password_dialog::get_text(d.name);
                    let mut pw = crate::password_dialog::get_text(d.pw);
                    let mut pw2 = crate::password_dialog::get_text(d.pw2);
                    let verdict = check(&name, &pw, &pw2);
                    navigator_rclone::vault::wipe(&mut pw2);
                    match verdict {
                        Ok(()) => {
                            *d.result.lock() = Some(NewVault {
                                name: name.trim().to_string(),
                                password: Secret::new(pw),
                            });
                            finish(hwnd, cmd);
                        }
                        Err((field, why)) => {
                            navigator_rclone::vault::wipe(&mut pw);
                            let text: Vec<u16> = why.encode_utf16().chain(once(0)).collect();
                            MessageBoxW(
                                Some(hwnd),
                                PCWSTR(text.as_ptr()),
                                w!("New encrypted folder"),
                                MB_OK | MB_ICONWARNING,
                            );
                            let target = match field {
                                ID_NAME => d.name,
                                ID_PW => d.pw,
                                _ => d.pw2,
                            };
                            let _ = SetFocus(Some(target));
                            SendMessageW(target, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
                        }
                    }
                    1
                }
                ID_BTN_CANCEL => {
                    finish(hwnd, cmd);
                    1
                }
                _ => 0,
            }
        },
        _ => 0,
    }
}

fn finish(hwnd: HWND, code: u16) {
    unsafe {
        let raw = GetWindowLongPtrW(hwnd, DWLP_USER);
        if raw != 0 {
            let _ = Box::from_raw(raw as *mut Data);
            SetWindowLongPtrW(hwnd, DWLP_USER, 0);
        }
        let _ = EndDialog(hwnd, code as isize);
    }
}

unsafe fn data<'a>(hwnd: HWND) -> Option<&'a mut Data> {
    let raw = unsafe { GetWindowLongPtrW(hwnd, DWLP_USER) };
    if raw == 0 {
        None
    } else {
        Some(unsafe { &mut *(raw as *mut Data) })
    }
}

fn create(
    parent: HWND,
    class: PCWSTR,
    text: &str,
    style: u32,
    rect: (i32, i32, i32, i32),
    id: u16,
) -> HWND {
    let t: Vec<u16> = text.encode_utf16().chain(once(0)).collect();
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            PCWSTR(t.as_ptr()),
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | style),
            rect.0,
            rect.1,
            rect.2,
            rect.3,
            Some(parent),
            Some(HMENU(id as isize as *mut c_void)),
            Some(GetModuleHandleW(None).unwrap().into()),
            None,
        )
        .unwrap()
    }
}

fn mkstatic(parent: HWND, text: &str, x: i32, y: i32, w: i32, h: i32) -> HWND {
    create(parent, w!("STATIC"), text, 0, (x, y, w, h), 0)
}

fn mkedit(parent: HWND, x: i32, y: i32, w: i32, id: u16, password: bool) -> HWND {
    let style =
        WS_BORDER.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL | if password { ES_PASSWORD } else { 0 };
    create(parent, w!("EDIT"), "", style, (x, y, w, 24), id)
}

fn mkbutton(parent: HWND, text: &str, x: i32, y: i32, w: i32, h: i32, id: u16) -> HWND {
    let kind = if id == ID_BTN_OK {
        0x0001 /* BS_DEFPUSHBUTTON */
    } else {
        BS_PUSHBUTTON as u32
    };
    create(
        parent,
        w!("BUTTON"),
        text,
        WS_TABSTOP.0 | kind,
        (x, y, w, h),
        id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_name_length_and_match() {
        assert_eq!(check("", "x", "x").unwrap_err().0, ID_NAME);
        assert_eq!(
            check("a/b", "0123456789", "0123456789").unwrap_err().0,
            ID_NAME
        );
        assert_eq!(
            check("..", "0123456789", "0123456789").unwrap_err().0,
            ID_NAME
        );
        assert_eq!(check("v", "short", "short").unwrap_err().0, ID_PW);
        assert_eq!(
            check("v", " 0123456789", " 0123456789").unwrap_err().0,
            ID_PW
        );
        assert_eq!(
            check("v", "0123456789", "0123456788").unwrap_err().0,
            ID_PW2
        );
        assert!(check("Secrets", "correct horse", "correct horse").is_ok());
    }
}
