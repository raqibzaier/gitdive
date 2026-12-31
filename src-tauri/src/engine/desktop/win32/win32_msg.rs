//! Direct Win32 window-message bridge for legacy Win32/MFC controls
//! (e.g., `CASTeR.exe`) that do not expose full UI Automation trees.

use serde::{Deserialize, Serialize};
use windows_sys::{
    Win32::{
        Foundation::{ERROR_ACCESS_DENIED, GetLastError, HWND, LPARAM, RECT, SetLastError},
        UI::{
            Input::KeyboardAndMouse::IsWindowEnabled,
            WindowsAndMessaging::{
                BM_CLICK, EnumChildWindows, GetClassNameW, GetDlgCtrlID, GetWindowRect,
                GetWindowTextLengthW, GetWindowTextW, IsWindow, IsWindowVisible, PostMessageW,
                SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_COMMAND, WM_SETTEXT,
            },
        },
    },
    core::BOOL,
};

/// Timeout for synchronous `SendMessageTimeoutW` calls so hung windows never deadlock.
const DEFAULT_SEND_TIMEOUT_MS: u32 = 3000;
/// Win32 maximum class name length in UTF-16 code units.
const MAX_CLASS_NAME_LEN: usize = 256;
/// Upper bound on text fetched per child control via `GetWindowTextW`.
const MAX_WINDOW_TEXT_LEN: usize = 4096;
/// Win32 `ERROR_TIMEOUT` (returned by `SendMessageTimeoutW` when the target is unresponsive).
const ERROR_TIMEOUT_CODE: u32 = 1460;

/// Metadata snapshot of a child Win32 control returned by [`list_child_controls`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildControlInfo {
    pub hwnd: u64,
    pub class_name: String,
    pub text: String,
    pub control_id: i32,
    pub rect: [i32; 4],
    pub is_visible: bool,
    pub is_enabled: bool,
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide_slice(buf: &[u16], len: usize) -> String {
    let clamped = len.min(buf.len());
    String::from_utf16_lossy(&buf[..clamped])
}

fn format_win32_error(action: &str, hwnd: u64, code: u32) -> String {
    match code {
        ERROR_ACCESS_DENIED => format!(
            "{action} denied for hwnd {hwnd:#x} (ERROR_ACCESS_DENIED / 5): \
             blocked by UIPI — target window likely runs with higher privilege (elevated)"
        ),
        ERROR_TIMEOUT_CODE => format!(
            "{action} timed out after {DEFAULT_SEND_TIMEOUT_MS}ms for hwnd {hwnd:#x} \
             (ERROR_TIMEOUT / 1460): target window is hung or unresponsive"
        ),
        _ => format!("{action} failed for hwnd {hwnd:#x} (Win32 error {code})"),
    }
}

fn validate_hwnd(hwnd: u64) -> Result<HWND, String> {
    if hwnd == 0 {
        return Err("invalid window handle: hwnd is 0".to_string());
    }
    let handle = hwnd as usize as HWND;
    if unsafe { IsWindow(handle) } == 0 {
        return Err(format!(
            "invalid window handle: hwnd {hwnd:#x} is not a valid Win32 window"
        ));
    }
    Ok(handle)
}

unsafe fn read_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; MAX_CLASS_NAME_LEN];
    let len = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if len <= 0 {
        return String::new();
    }
    from_wide_slice(&buf, len as usize)
}

unsafe fn read_window_text(hwnd: HWND) -> String {
    let text_len = unsafe { GetWindowTextLengthW(hwnd) };
    if text_len <= 0 {
        return String::new();
    }
    let cap = (text_len as usize).min(MAX_WINDOW_TEXT_LEN) + 1;
    let mut buf = vec![0u16; cap];
    let copied = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if copied <= 0 {
        return String::new();
    }
    from_wide_slice(&buf, copied as usize)
}

unsafe extern "system" fn enum_child_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // EnumChildWindows invokes this callback synchronously on the calling thread.
    let out = unsafe { &mut *(lparam as *mut Vec<ChildControlInfo>) };

    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let rect_arr = if unsafe { GetWindowRect(hwnd, &mut rect) } != 0 {
        [rect.left, rect.top, rect.right, rect.bottom]
    } else {
        [0, 0, 0, 0]
    };

    out.push(ChildControlInfo {
        hwnd: hwnd as usize as u64,
        class_name: unsafe { read_class_name(hwnd) },
        text: unsafe { read_window_text(hwnd) },
        control_id: unsafe { GetDlgCtrlID(hwnd) },
        rect: rect_arr,
        is_visible: unsafe { IsWindowVisible(hwnd) } != 0,
        is_enabled: unsafe { IsWindowEnabled(hwnd) } != 0,
    });

    1
}

/// Enumerates all descendant child controls of `parent_hwnd`.
pub fn list_child_controls(parent_hwnd: u64) -> Result<Vec<ChildControlInfo>, String> {
    let handle = validate_hwnd(parent_hwnd)?;
    let mut controls: Vec<ChildControlInfo> = Vec::new();
    // EnumChildWindows returns 0 both when there are no child windows and on some
    // failure paths, so validity is checked upfront via `validate_hwnd`.
    unsafe {
        EnumChildWindows(
            handle,
            Some(enum_child_proc),
            (&raw mut controls) as LPARAM,
        );
    }
    Ok(controls)
}

/// Sends `BM_CLICK` via `SendMessageTimeoutW` so hung targets cannot deadlock the caller.
pub fn send_click(hwnd: u64) -> Result<(), String> {
    let handle = validate_hwnd(hwnd)?;
    let mut result: usize = 0;
    unsafe { SetLastError(0) };
    let ok = unsafe {
        SendMessageTimeoutW(
            handle,
            BM_CLICK,
            0,
            0,
            SMTO_ABORTIFHUNG,
            DEFAULT_SEND_TIMEOUT_MS,
            &mut result,
        )
    };
    if ok == 0 {
        let code = unsafe { GetLastError() };
        return Err(format_win32_error("BM_CLICK", hwnd, code));
    }
    Ok(())
}

/// Posts `WM_COMMAND` with `LOWORD(wParam) = command_id` to `hwnd`.
pub fn send_command(hwnd: u64, command_id: u16) -> Result<(), String> {
    let handle = validate_hwnd(hwnd)?;
    unsafe { SetLastError(0) };
    let ok = unsafe { PostMessageW(handle, WM_COMMAND, usize::from(command_id), 0) };
    if ok == 0 {
        let code = unsafe { GetLastError() };
        return Err(format_win32_error("WM_COMMAND", hwnd, code));
    }
    Ok(())
}

/// Sends `WM_SETTEXT` with a null-terminated UTF-16 buffer via `SendMessageTimeoutW`.
pub fn set_text(hwnd: u64, text: &str) -> Result<(), String> {
    let handle = validate_hwnd(hwnd)?;
    let wide = to_wide_null(text);
    let mut result: usize = 0;
    unsafe { SetLastError(0) };
    let ok = unsafe {
        SendMessageTimeoutW(
            handle,
            WM_SETTEXT,
            0,
            wide.as_ptr() as LPARAM,
            SMTO_ABORTIFHUNG,
            DEFAULT_SEND_TIMEOUT_MS,
            &mut result,
        )
    };
    if ok == 0 {
        let code = unsafe { GetLastError() };
        return Err(format_win32_error("WM_SETTEXT", hwnd, code));
    }
    if result == 0 {
        return Err(format!(
            "WM_SETTEXT was rejected by target control for hwnd {hwnd:#x} (result=0)"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_wide_null_handles_empty_ascii_and_unicode() {
        assert_eq!(to_wide_null(""), vec![0]);
        assert_eq!(to_wide_null("OK"), vec![b'O' as u16, b'K' as u16, 0]);
        let unicode = to_wide_null("حفظ ✓");
        assert_eq!(unicode.last(), Some(&0));
        assert_eq!(
            String::from_utf16(&unicode[..unicode.len() - 1]).unwrap(),
            "حفظ ✓"
        );
    }

    #[test]
    fn from_wide_slice_clamps_length() {
        let buf = [b'A' as u16, b'B' as u16, 0];
        assert_eq!(from_wide_slice(&buf, 2), "AB");
        assert_eq!(from_wide_slice(&buf, 0), "");
        assert_eq!(from_wide_slice(&buf, 99), "AB\0");
    }

    #[test]
    fn format_win32_error_describes_uipi_timeout_and_generic() {
        let uipi = format_win32_error("BM_CLICK", 0x1234, ERROR_ACCESS_DENIED);
        assert!(uipi.contains("UIPI"));
        assert!(uipi.contains("ERROR_ACCESS_DENIED"));
        assert!(uipi.contains("0x1234"));

        let timeout = format_win32_error("WM_SETTEXT", 0x5678, ERROR_TIMEOUT_CODE);
        assert!(timeout.contains("ERROR_TIMEOUT"));
        assert!(timeout.contains("timed out"));

        let generic = format_win32_error("WM_COMMAND", 0x42, 87);
        assert!(generic.contains("Win32 error 87"));
    }

    #[test]
    fn child_control_info_round_trips_json() {
        let info = ChildControlInfo {
            hwnd: 0x0001_0203,
            class_name: "Button".to_string(),
            text: "&Apply".to_string(),
            control_id: 1001,
            rect: [10, 20, 110, 48],
            is_visible: true,
            is_enabled: false,
        };
        let json = serde_json::to_value(&info).unwrap();
        assert_eq!(json["hwnd"], 0x0001_0203);
        assert_eq!(json["class_name"], "Button");
        assert_eq!(json["text"], "&Apply");
        assert_eq!(json["control_id"], 1001);
        assert_eq!(json["rect"], serde_json::json!([10, 20, 110, 48]));
        assert_eq!(json["is_visible"], true);
        assert_eq!(json["is_enabled"], false);

        let decoded: ChildControlInfo = serde_json::from_value(json).unwrap();
        assert_eq!(decoded, info);
    }

    #[test]
    fn validate_hwnd_rejects_zero() {
        let err = validate_hwnd(0).unwrap_err();
        assert!(err.contains("hwnd is 0"));
    }
}
