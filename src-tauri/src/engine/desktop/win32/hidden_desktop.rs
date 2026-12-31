//! Safe RAII wrapper around Win32 hidden desktop handles (`CreateDesktopW` / `CloseDesktop`).
//!
//! # Known Win32 Limitation
//!
//! Input synthesis APIs that operate on the physical input queue — notably
//! `SetCursorPos`, `mouse_event`, and `SendInput` — **do not work** on an
//! inactive or hidden desktop. Inside a hidden desktop, interact with windows
//! exclusively through programmatic `IUIAutomation` patterns (`InvokePattern`,
//! `ValuePattern`, `TogglePattern`, etc.) or direct window messages
//! (`SendMessageTimeoutW` / `PostMessageW`).
//!
//! # Wave 2 Cargo Feature Requirements
//!
//! `src-tauri/Cargo.toml` does not currently enable the `windows-sys` features
//! required to compile `CreateDesktopW` / `CloseDesktop` directly. To activate
//! the real Win32 implementation in Wave 2, update `src-tauri/Cargo.toml`:
//!
//! 1. Under `[features]`, add:
//!    `hidden_desktop = []`
//! 2. Under `[target.'cfg(target_os = "windows")'.dependencies]`, add these
//!    features to `windows-sys = { version = "0.61", features = [...] }`:
//!    - `"Win32_System_StationsAndDesktops"` (`CreateDesktopW`, `CloseDesktop`, `HDESK`, `DESKTOP_*`)
//!    - `"Win32_Security"` (`SECURITY_ATTRIBUTES`, required by `CreateDesktopW`'s `lpsa` parameter)
//!    - `"Win32_System_Threading"` (for spawning child processes onto the desktop via `CreateProcessW`)
//!
//! (`"Win32_Graphics_Gdi"`, required by `CreateDesktopW`'s `pdevmode: *const DEVMODEW`
//! parameter, is already enabled in `src-tauri/Cargo.toml`.)

use serde::{Deserialize, Serialize};

/// Maximum allowed length (in characters) for a hidden desktop name.
pub const MAX_DESKTOP_NAME_LEN: usize = 64;

/// `windows-sys` features required to enable the native Win32 hidden desktop backend.
pub const REQUIRED_WINDOWS_SYS_FEATURES: &[&str] = &[
    "Win32_System_StationsAndDesktops",
    "Win32_Security",
    "Win32_System_Threading",
];

/// Default Win32 desktop access mask (`DESKTOP_READOBJECTS | DESKTOP_CREATEWINDOW |
/// DESKTOP_CREATEMENU | DESKTOP_HOOKCONTROL | DESKTOP_JOURNALRECORD |
/// DESKTOP_JOURNALPLAYBACK | DESKTOP_ENUMERATE | DESKTOP_WRITEOBJECTS |
/// DESKTOP_SWITCHDESKTOP`).
pub const DEFAULT_DESKTOP_ACCESS: u32 = 0x01FF;

/// Serializable specification for creating a hidden desktop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiddenDesktopSpec {
    pub name: String,
    pub desired_access: u32,
    pub inherit_handle: bool,
}

impl HiddenDesktopSpec {
    /// Builds a validated specification with default desktop access rights.
    pub fn new(name: impl Into<String>) -> Result<Self, String> {
        let name = name.into();
        validate_desktop_name(&name)?;
        Ok(Self {
            name,
            desired_access: DEFAULT_DESKTOP_ACCESS,
            inherit_handle: false,
        })
    }
}

/// Serializable status snapshot for a [`HiddenDesktop`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiddenDesktopInfo {
    pub name: String,
    /// Raw `HDESK` value when backed by an open Win32 desktop handle.
    pub handle: Option<isize>,
    /// Whether the desktop handle is currently open.
    pub active: bool,
    /// Always `false` for hidden/inactive desktops because `SetCursorPos` /
    /// `mouse_event` do not operate on inactive desktops.
    pub supports_cursor_input: bool,
}

/// Validates a candidate Win32 desktop name before passing it to `CreateDesktopW`.
///
/// Rejects:
/// - empty strings
/// - names longer than [`MAX_DESKTOP_NAME_LEN`] characters
/// - names containing `\` (Win32 treats `\` as a window-station/desktop separator)
/// - names containing control characters (including NUL, CR, LF, TAB)
pub fn validate_desktop_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("desktop name must not be empty".to_string());
    }
    let len = name.chars().count();
    if len > MAX_DESKTOP_NAME_LEN {
        return Err(format!(
            "desktop name too long: {len} chars (max {MAX_DESKTOP_NAME_LEN})"
        ));
    }
    if name.contains('\\') {
        return Err("desktop name must not contain '\\'".to_string());
    }
    if let Some(ch) = name.chars().find(|c| c.is_control()) {
        return Err(format!(
            "desktop name must not contain control character U+{:04X}",
            ch as u32
        ));
    }
    Ok(())
}

/// RAII handle wrapper for a Win32 hidden desktop (`HDESK`).
///
/// Calls `CloseDesktop` automatically on drop when backed by a live handle so
/// kernel handles are never leaked. Calling [`HiddenDesktop::close`] closes the
/// handle explicitly and surfaces any OS error.
#[derive(Debug)]
pub struct HiddenDesktop {
    name: String,
    /// Raw `HDESK` cast to `isize`; `0` once closed.
    handle: isize,
}

impl HiddenDesktop {
    /// Creates a new hidden desktop using default access flags.
    pub fn create(name: &str) -> Result<Self, String> {
        let spec = HiddenDesktopSpec::new(name)?;
        Self::create_with_spec(&spec)
    }

    /// Creates a new hidden desktop from a validated [`HiddenDesktopSpec`].
    #[cfg(all(windows, feature = "hidden_desktop"))]
    pub fn create_with_spec(spec: &HiddenDesktopSpec) -> Result<Self, String> {
        use std::{io, ptr::null};
        use windows_sys::Win32::System::StationsAndDesktops::CreateDesktopW;

        validate_desktop_name(&spec.name)?;
        let wide_name: Vec<u16> = spec.name.encode_utf16().chain(std::iter::once(0)).collect();

        // SAFETY: `wide_name` is NUL-terminated and outlives the call. Passing
        // null device, devmode, and security attributes is documented by Win32
        // to use defaults with no handle inheritance.
        let raw = unsafe {
            CreateDesktopW(
                wide_name.as_ptr(),
                null(),
                null(),
                0,
                spec.desired_access,
                null(),
            )
        };
        if raw.is_null() {
            let err = io::Error::last_os_error();
            return Err(format!(
                "CreateDesktopW failed for '{}': {err}",
                spec.name
            ));
        }

        Ok(Self {
            name: spec.name.clone(),
            handle: raw as isize,
        })
    }

    /// Stub implementation returned when the `hidden_desktop` Cargo feature is
    /// not yet enabled.
    #[cfg(not(all(windows, feature = "hidden_desktop")))]
    pub fn create_with_spec(spec: &HiddenDesktopSpec) -> Result<Self, String> {
        validate_desktop_name(&spec.name)?;
        Err(format!(
            "hidden desktop '{}' is unavailable: enable Cargo feature `hidden_desktop` \
             and add windows-sys 0.61 features {:?} in src-tauri/Cargo.toml",
            spec.name, REQUIRED_WINDOWS_SYS_FEATURES
        ))
    }

    /// Returns the desktop name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the raw `HDESK` value as `isize` (`0` if already closed).
    pub fn raw_handle(&self) -> isize {
        self.handle
    }

    /// Returns a serializable snapshot of this desktop handle.
    pub fn info(&self) -> HiddenDesktopInfo {
        let active = self.handle != 0;
        HiddenDesktopInfo {
            name: self.name.clone(),
            handle: active.then_some(self.handle),
            active,
            supports_cursor_input: false,
        }
    }

    /// Explicitly closes the desktop handle and reports any Win32 error.
    pub fn close(mut self) -> Result<(), String> {
        self.close_inner()
    }

    #[cfg(all(windows, feature = "hidden_desktop"))]
    fn close_inner(&mut self) -> Result<(), String> {
        use std::io;
        use windows_sys::Win32::System::StationsAndDesktops::{CloseDesktop, HDESK};

        if self.handle == 0 {
            return Ok(());
        }
        let raw = self.handle as HDESK;
        self.handle = 0;

        // SAFETY: `raw` was returned by `CreateDesktopW` and is closed at most
        // once because `self.handle` is cleared before calling `CloseDesktop`.
        let ok = unsafe { CloseDesktop(raw) };
        if ok == 0 {
            let err = io::Error::last_os_error();
            return Err(format!("CloseDesktop failed for '{}': {err}", self.name));
        }
        Ok(())
    }

    #[cfg(not(all(windows, feature = "hidden_desktop")))]
    fn close_inner(&mut self) -> Result<(), String> {
        self.handle = 0;
        Ok(())
    }
}

impl Drop for HiddenDesktop {
    fn drop(&mut self) {
        let _ = self.close_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_desktop_name_accepts_valid_ascii() {
        assert!(validate_desktop_name("a").is_ok());
        assert!(validate_desktop_name("GitDive_Hidden_1").is_ok());
        assert!(validate_desktop_name("agent-desk.01").is_ok());
        let max_len = "a".repeat(MAX_DESKTOP_NAME_LEN);
        assert!(validate_desktop_name(&max_len).is_ok());
    }

    #[test]
    fn validate_desktop_name_rejects_empty() {
        let err = validate_desktop_name("").unwrap_err();
        assert!(err.contains("empty"), "unexpected error: {err}");
    }

    #[test]
    fn validate_desktop_name_rejects_backslash() {
        assert!(validate_desktop_name("\\").is_err());
        assert!(validate_desktop_name("WinSta0\\Default").is_err());
        assert!(validate_desktop_name("desk\\").is_err());
    }

    #[test]
    fn validate_desktop_name_rejects_control_chars() {
        assert!(validate_desktop_name("bad\0name").is_err());
        assert!(validate_desktop_name("bad\nname").is_err());
        assert!(validate_desktop_name("bad\rname").is_err());
        assert!(validate_desktop_name("bad\tname").is_err());
        assert!(validate_desktop_name("\x1f").is_err());
    }

    #[test]
    fn validate_desktop_name_rejects_overly_long() {
        let too_long = "x".repeat(MAX_DESKTOP_NAME_LEN + 1);
        let err = validate_desktop_name(&too_long).unwrap_err();
        assert!(err.contains("too long"), "unexpected error: {err}");
    }

    #[test]
    fn hidden_desktop_info_serde_roundtrip() {
        let info = HiddenDesktopInfo {
            name: "GitDive_Hidden_1".to_string(),
            handle: Some(0x1234),
            active: true,
            supports_cursor_input: false,
        };
        let json = serde_json::to_string(&info).expect("serialize HiddenDesktopInfo");
        let parsed: HiddenDesktopInfo =
            serde_json::from_str(&json).expect("deserialize HiddenDesktopInfo");
        assert_eq!(parsed, info);
    }

    #[test]
    fn hidden_desktop_spec_validates_name() {
        let spec = HiddenDesktopSpec::new("GitDive_Spec").expect("valid spec");
        assert_eq!(spec.name, "GitDive_Spec");
        assert_eq!(spec.desired_access, DEFAULT_DESKTOP_ACCESS);
        assert!(!spec.inherit_handle);
        assert!(HiddenDesktopSpec::new("bad\\name").is_err());
    }

    #[cfg(not(all(windows, feature = "hidden_desktop")))]
    #[test]
    fn create_stub_explains_missing_features() {
        let err = HiddenDesktop::create("GitDive_Stub").unwrap_err();
        assert!(err.contains("Win32_System_StationsAndDesktops"));
        assert!(err.contains("Win32_Security"));
        assert!(err.contains("Win32_System_Threading"));
    }
}
