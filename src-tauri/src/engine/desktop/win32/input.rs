use std::cell::{Cell, OnceCell};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;

use tokio::sync::broadcast;
use windows_sys::Win32::{
    Foundation::{LRESULT, WAIT_FAILED, WPARAM},
    System::LibraryLoader::GetModuleHandleW,
    UI::Input::KeyboardAndMouse::*,
};

use super::*;

const MARKER: usize = 0x4444_5645;

// Lockless synchronization for SetCursorPos jumps, which do not emit WH_MOUSE_LL
// WM_MOUSEMOVE events. Updated without holding any mutex across SetCursorPos or
// CallNextHookEx.
static SYNC_CURSOR: AtomicU64 = AtomicU64::new(0);
static SYNC_SEQ: AtomicU64 = AtomicU64::new(0);

fn pack_point(x: i32, y: i32) -> u64 {
    ((x as u32 as u64) << 32) | (y as u32 as u64)
}

fn unpack_point(packed: u64) -> POINT {
    POINT {
        x: (packed >> 32) as u32 as i32,
        y: packed as u32 as i32,
    }
}

fn record_cursor_sync(x: i32, y: i32) {
    SYNC_CURSOR.store(pack_point(x, y), Ordering::Release);
    SYNC_SEQ.fetch_add(1, Ordering::Release);
}

fn within_move_tolerance(actual: POINT, x: i32, y: i32) -> bool {
    let dx = i64::from(actual.x) - i64::from(x);
    let dy = i64::from(actual.y) - i64::from(y);
    dx * dx + dy * dy <= 4
}

pub(crate) fn is_own_input() -> bool {
    unsafe { GetMessageExtraInfo() as usize == MARKER }
}

fn send(inputs: &[INPUT]) -> Result<(), DesktopError> {
    let sent = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<INPUT>() as i32,
        )
    } as usize;
    if sent != inputs.len() {
        let error = io::Error::last_os_error();
        // The only batches are Unicode down/up pairs. Release a partial pair
        // here, since the outer driver cannot track individual UTF-16 units.
        if sent % 2 == 1 {
            unsafe { SendInput(1, &inputs[sent], size_of::<INPUT>() as i32) };
        }
        let operation = format!("SendInput ({sent}/{})", inputs.len());
        return Err(DesktopError::Backend(if error.raw_os_error() == Some(0) {
            operation
        } else {
            format!("{operation}: {error}")
        }));
    }
    Ok(())
}

fn mouse(dx: i32, dy: i32, data: u32, flags: MOUSE_EVENT_FLAGS) -> Result<(), DesktopError> {
    send(&[INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: MARKER,
            },
        },
    }])
}

fn absolute(pixel: i32, origin: i32, extent: u32) -> Result<i32, DesktopError> {
    let offset = i64::from(pixel) - i64::from(origin);
    if !(0..i64::from(extent)).contains(&offset) {
        return Err(DesktopError::InvalidInput(format!(
            "Screen coordinate {pixel}"
        )));
    }
    // SendInput quantizes an unsigned 16-bit axis into pixel bins. Aim
    // at the center of the target pixel, including on negative-origin screens.
    Ok(((2 * offset + 1) * 32768 / i64::from(extent)) as i32)
}

pub(super) fn move_to(x: i32, y: i32) -> Result<(), DesktopError> {
    let _pixels = gdi::PhysicalPixels::enter().map_err(backend)?;
    let ok = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::SetCursorPos(x, y) };
    if ok != 0 {
        let mut actual = POINT::default();
        if unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut actual) } != 0
            && within_move_tolerance(actual, x, y)
        {
            record_cursor_sync(actual.x, actual.y);
            return Ok(());
        }
    }
    let bounds = gdi::workspace().map_err(backend)?;
    mouse(
        absolute(x, bounds.x, bounds.width)?,
        absolute(y, bounds.y, bounds.height)?,
        0,
        MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK | MOUSEEVENTF_MOVE,
    )?;
    record_cursor_sync(x, y);
    Ok(())
}

pub(super) fn button(button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
    let flags = match (button, pressed) {
        (MouseButton::Left, true) => MOUSEEVENTF_LEFTDOWN,
        (MouseButton::Left, false) => MOUSEEVENTF_LEFTUP,
        (MouseButton::Right, true) => MOUSEEVENTF_RIGHTDOWN,
        (MouseButton::Right, false) => MOUSEEVENTF_RIGHTUP,
        (MouseButton::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
        (MouseButton::Middle, false) => MOUSEEVENTF_MIDDLEUP,
    };
    mouse(0, 0, 0, flags)
}

pub(super) fn wheel(delta: i32) -> Result<(), DesktopError> {
    mouse(0, 0, (delta * WHEEL_DELTA as i32) as u32, MOUSEEVENTF_WHEEL)
}

fn keyboard(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: MARKER,
            },
        },
    }
}

fn virtual_key(key: &str) -> Option<u16> {
    Some(match key.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => VK_CONTROL,
        "alt" => VK_MENU,
        "shift" => VK_SHIFT,
        "super" | "meta" | "win" | "windows" => VK_LWIN,
        "esc" | "escape" => VK_ESCAPE,
        "return" | "enter" => VK_RETURN,
        "tab" => VK_TAB,
        "backspace" => VK_BACK,
        "space" => VK_SPACE,
        "home" => VK_HOME,
        "end" => VK_END,
        "insert" => VK_INSERT,
        "delete" | "del" => VK_DELETE,
        "left" | "arrowleft" => VK_LEFT,
        "right" | "arrowright" => VK_RIGHT,
        "up" | "arrowup" => VK_UP,
        "down" | "arrowdown" => VK_DOWN,
        "pageup" => VK_PRIOR,
        "pagedown" => VK_NEXT,
        "capslock" => VK_CAPITAL,
        name if name.len() == 1 => {
            let byte = name.as_bytes()[0];
            if byte.is_ascii_alphanumeric() {
                u16::from(byte.to_ascii_uppercase())
            } else {
                let code = unsafe { VkKeyScanW(u16::from(byte)) };
                if code == -1 {
                    return None;
                }
                code as u16 & 0xff
            }
        }
        name => {
            let number = name.strip_prefix('f')?.parse::<u16>().ok()?;
            if !(1..=24).contains(&number) {
                return None;
            }
            VK_F1 + number - 1
        }
    })
}

/// Whether `SendInput` needs `KEYEVENTF_EXTENDEDKEY` for this key.
///
/// `MapVirtualKeyW(MAPVK_VK_TO_VSC_EX)` drops the `0xE0` prefix for the
/// arrow/navigation keys, which share scan codes with the numeric keypad.
/// Without the flag Windows reports the keypad scan code, so browsers see
/// e.g. `code="Numpad2"` for ArrowDown. Match those virtual keys explicitly
/// and keep the prefix check for keys that do carry it (e.g. `VK_LWIN`).
fn is_extended_key(vk: u16, scan_code: u32) -> bool {
    matches!(
        vk,
        VK_LEFT
            | VK_RIGHT
            | VK_UP
            | VK_DOWN
            | VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
            | VK_INSERT
            | VK_DELETE
    ) || scan_code >> 8 == 0xe0
}

pub(super) fn key(key: &str, pressed: bool) -> Result<(), DesktopError> {
    let vk = virtual_key(key).ok_or_else(|| DesktopError::InvalidInput(key.to_owned()))?;
    let code = unsafe { MapVirtualKeyW(vk.into(), MAPVK_VK_TO_VSC_EX) };
    let mut flags = if pressed { 0 } else { KEYEVENTF_KEYUP };
    if is_extended_key(vk, code) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    send(&[keyboard(vk, code as u16 & 0xff, flags)])
}

pub(super) fn type_char(ch: char) -> Result<(), DesktopError> {
    send(unicode_pairs(ch, &mut [INPUT::default(); 4]))
}

fn unicode_pairs(ch: char, inputs: &mut [INPUT; 4]) -> &[INPUT] {
    let mut written = 0;
    for &unit in ch.encode_utf16(&mut [0; 2]).iter() {
        inputs[written] = keyboard(0, unit, KEYEVENTF_UNICODE);
        inputs[written + 1] = keyboard(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP);
        written += 2;
    }
    &inputs[..written]
}

static LOCK_PHYSICAL_MOUSE: AtomicBool = AtomicBool::new(false);
static PHYSICAL_MOUSE_BLOCKED_SEQ: AtomicU64 = AtomicU64::new(0);
static DOUBLE_ESC_UNLOCK_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) fn set_physical_mouse_lock(locked: bool) {
    LOCK_PHYSICAL_MOUSE.store(locked, Ordering::Release);
}

pub(crate) fn is_physical_mouse_locked() -> bool {
    LOCK_PHYSICAL_MOUSE.load(Ordering::Acquire)
}

pub(crate) fn physical_mouse_blocked_seq() -> u64 {
    PHYSICAL_MOUSE_BLOCKED_SEQ.load(Ordering::Acquire)
}

pub(crate) fn double_esc_unlock_seq() -> u64 {
    DOUBLE_ESC_UNLOCK_SEQ.load(Ordering::Acquire)
}

struct Watch {
    tx: broadcast::Sender<Result<InputEvent, String>>,
    cursor: Cell<POINT>,
    sync_seq: Cell<u64>,
    escape_down: Cell<bool>,
    last_escape_at: Cell<Option<Instant>>,
}

// Both low-level hooks execute on the thread which installed them. Keep
// callbacks short and never wait for the controller to consume an event.
thread_local! {
    static WATCH: OnceCell<Watch> = const { OnceCell::new() };
}

fn source(flags: u32, injected: u32, marker: usize) -> InputSource {
    if flags & injected != 0 || marker == MARKER {
        InputSource::Synthetic
    } else {
        InputSource::Physical
    }
}

impl Watch {
    fn emit(&self, source: InputSource, kind: InputKind) {
        let _ = self.tx.send(Ok(InputEvent {
            source,
            at: Instant::now(),
            kind,
        }));
    }

    fn on_mouse(&self, message: u32, event: &MSLLHOOKSTRUCT) {
        self.on_mouse_with(message, event, &SYNC_SEQ, &SYNC_CURSOR);
    }

    fn on_mouse_with(
        &self,
        message: u32,
        event: &MSLLHOOKSTRUCT,
        seq_atom: &AtomicU64,
        cursor_atom: &AtomicU64,
    ) {
        // Track both sources and lockless SetCursorPos syncs so the next
        // hardware delta never includes a preceding synthetic jump.
        let mut previous = self.cursor.replace(event.pt);
        let seq = seq_atom.load(Ordering::Acquire);
        if seq != self.sync_seq.get() {
            self.sync_seq.set(seq);
            previous = unpack_point(cursor_atom.load(Ordering::Acquire));
        }
        let kind = match message {
            WM_MOUSEMOVE => InputKind::Motion {
                dx: f64::from(event.pt.x) - f64::from(previous.x),
                dy: f64::from(event.pt.y) - f64::from(previous.y),
            },
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                let raw = i32::from((event.mouseData >> 16) as i16);
                let steps = raw / WHEEL_DELTA as i32;
                InputKind::Scroll {
                    delta: if steps == 0 { raw.signum() } else { steps },
                }
            }
            _ => {
                let button = match message {
                    WM_LBUTTONDOWN | WM_LBUTTONUP => MouseButton::Left,
                    WM_RBUTTONDOWN | WM_RBUTTONUP => MouseButton::Right,
                    WM_MBUTTONDOWN | WM_MBUTTONUP => MouseButton::Middle,
                    _ => return,
                };
                let on_overlay =
                    unsafe { !GetPropW(WindowFromPoint(event.pt), PILL_PROPERTY).is_null() };
                InputKind::Button {
                    button,
                    pressed: matches!(message, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN),
                    on_overlay,
                }
            }
        };
        self.emit(source(event.flags, LLMHF_INJECTED, event.dwExtraInfo), kind);
    }

    fn on_key(&self, event: &KBDLLHOOKSTRUCT) {
        let src = source(event.flags, LLKHF_INJECTED, event.dwExtraInfo);
        let pressed = event.flags & LLKHF_UP == 0;
        let escape = event.vkCode == u32::from(VK_ESCAPE);
        // Auto-repeat from one held Escape must not count as a second tap.
        if escape && src == InputSource::Physical && self.escape_down.replace(pressed) && pressed {
            return;
        }
        if escape && src == InputSource::Physical && pressed {
            let now = Instant::now();
            if let Some(prev) = self.last_escape_at.replace(Some(now)) {
                if now.duration_since(prev).as_millis() <= 500 {
                    LOCK_PHYSICAL_MOUSE.store(false, Ordering::Release);
                    DOUBLE_ESC_UNLOCK_SEQ.fetch_add(1, Ordering::AcqRel);
                }
            }
        }
        // Only Escape carries meaning for takeover. Don't collect typed text.
        let key = if escape { "Escape" } else { "Key" };
        self.emit(
            src,
            InputKind::Key {
                key: key.into(),
                pressed,
            },
        );
    }
}

unsafe extern "system" fn mouse_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let event = unsafe { &*(lp as *const MSLLHOOKSTRUCT) };
        let src = source(event.flags, LLMHF_INJECTED, event.dwExtraInfo);
        if LOCK_PHYSICAL_MOUSE.load(Ordering::Acquire) && src == InputSource::Physical {
            PHYSICAL_MOUSE_BLOCKED_SEQ.fetch_add(1, Ordering::AcqRel);
            return 1;
        }
        WATCH.with(|watch| {
            if let Some(watch) = watch.get() {
                watch.on_mouse(wp as u32, event);
            }
        });
    }
    unsafe { CallNextHookEx(null_mut(), code, wp, lp) }
}

unsafe extern "system" fn key_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        WATCH.with(|watch| {
            if let Some(watch) = watch.get() {
                watch.on_key(unsafe { &*(lp as *const KBDLLHOOKSTRUCT) });
            }
        });
    }
    unsafe { CallNextHookEx(null_mut(), code, wp, lp) }
}

pub(super) struct Hooks([HHOOK; 2]);

impl Hooks {
    pub(super) fn install() -> io::Result<Self> {
        let mut hooks = Self([null_mut(); 2]);
        let module = unsafe { GetModuleHandleW(null()) };
        let callbacks: [(WINDOWS_HOOK_ID, HOOKPROC); 2] = [
            (WH_MOUSE_LL, Some(mouse_hook)),
            (WH_KEYBOARD_LL, Some(key_hook)),
        ];
        for (handle, (id, callback)) in hooks.0.iter_mut().zip(callbacks) {
            *handle = unsafe { SetWindowsHookExW(id, callback, module, 0) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(hooks)
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        for handle in self.0 {
            if !handle.is_null() {
                unsafe { UnhookWindowsHookEx(handle) };
            }
        }
    }
}

fn watch(
    tx: &broadcast::Sender<Result<InputEvent, String>>,
    ready: mpsc::SyncSender<()>,
) -> io::Result<()> {
    let _pixels = PhysicalPixels::enter()?;
    let initial_seq = SYNC_SEQ.load(Ordering::Acquire);
    let mut cursor = POINT::default();
    if unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut cursor) } == 0 {
        return Err(io::Error::last_os_error());
    }
    WATCH.with(|state| {
        let _ = state.set(Watch {
            tx: tx.clone(),
            cursor: Cell::new(cursor),
            sync_seq: Cell::new(initial_seq),
            escape_down: Cell::new(false),
            last_escape_at: Cell::new(None),
        });
    });
    let _hooks = Hooks::install()?;
    let _ = ready.send(());
    let mut msg = MSG::default();
    while tx.receiver_count() != 0 {
        // Low-level events wake the thread immediately. The timeout only
        // bounds teardown after the stream has been dropped.
        unsafe {
            if MsgWaitForMultipleObjectsEx(0, null(), 50, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
                == WAIT_FAILED
            {
                return Err(io::Error::last_os_error());
            }
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_QUIT {
                    return Ok(());
                }
                DispatchMessageW(&msg);
            }
        }
    }
    Ok(())
}

pub(super) fn events() -> BoxStream<'static, Result<InputEvent, DesktopError>> {
    let (tx, rx) = broadcast::channel(512);
    let (ready, installed) = mpsc::sync_channel(1);
    let thread = std::thread::Builder::new()
        .name("desktop-input".into())
        .spawn(move || {
            if let Err(error) = watch(&tx, ready) {
                let _ = tx.send(Err(error.to_string()));
            }
        });
    if let Err(error) = thread {
        return Box::pin(futures::stream::once(async move { Err(backend(error)) }));
    }
    // events() must return only after the hooks can observe the first action.
    let _ = installed.recv();
    Box::pin(futures::stream::unfold(rx, |mut rx| async move {
        let event = match rx.recv().await {
            Ok(event) => event.map_err(DesktopError::Backend),
            Err(broadcast::error::RecvError::Closed) => return None,
            Err(error) => Err(DesktopError::Backend(error.to_string())),
        };
        Some((event, rx))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_screen_pixels_round_trip_through_sendinput() {
        let origin = -2560;
        for extent in [1_u32, 1920, 2560 + 3840] {
            for offset in 0..extent {
                let axis = absolute(origin + offset as i32, origin, extent).unwrap();
                assert_eq!((axis as u32 * extent) >> 16, offset);
            }
            assert!(absolute(origin - 1, origin, extent).is_err());
            assert!(absolute(origin + extent as i32, origin, extent).is_err());
        }
    }

    #[test]
    fn injected_flags_and_own_marker_each_identify_synthetic_events() {
        assert_eq!(source(0, LLMHF_INJECTED, MARKER), InputSource::Synthetic);
        assert_eq!(
            source(LLMHF_INJECTED, LLMHF_INJECTED, 0),
            InputSource::Synthetic
        );
        assert_eq!(
            source(LLKHF_INJECTED, LLKHF_INJECTED, 0),
            InputSource::Synthetic
        );
        assert_eq!(source(LLKHF_UP, LLKHF_INJECTED, 0), InputSource::Physical);
    }

    #[test]
    fn unicode_pairs_release_each_tagged_utf16_unit() {
        for ch in ['A', '字', '🌊'] {
            let mut buffer = [INPUT::default(); 4];
            let inputs = unicode_pairs(ch, &mut buffer);
            assert_eq!(inputs.len(), ch.len_utf16() * 2);
            for (pair, unit) in inputs
                .as_chunks::<2>()
                .0
                .iter()
                .zip(ch.encode_utf16(&mut [0; 2]))
            {
                for (input, flags) in pair
                    .iter()
                    .zip([KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP])
                {
                    assert_eq!(input.r#type, INPUT_KEYBOARD);
                    let event = unsafe { input.Anonymous.ki };
                    assert_eq!(
                        (event.wVk, event.wScan, event.dwFlags, event.dwExtraInfo),
                        (0, *unit, flags, MARKER)
                    );
                }
            }
        }
    }

    #[test]
    fn arrow_and_navigation_keys_are_extended_without_e0_prefix() {
        // Scan codes as returned by MapVirtualKeyW(MAPVK_VK_TO_VSC_EX) on
        // Windows 11: no 0xE0 prefix, shared with the numeric keypad.
        for (vk, scan_code) in [
            (VK_LEFT, 0x004b),
            (VK_UP, 0x0048),
            (VK_RIGHT, 0x004d),
            (VK_DOWN, 0x0050),
            (VK_HOME, 0x0047),
            (VK_END, 0x004f),
            (VK_PRIOR, 0x0049),
            (VK_NEXT, 0x0051),
            (VK_INSERT, 0x0052),
            (VK_DELETE, 0x0053),
        ] {
            assert!(is_extended_key(vk, scan_code), "vk {vk:#x}");
        }
        // Keys that do carry the prefix stay extended via the scan code.
        assert!(is_extended_key(VK_LWIN, 0xe05b));
        // Ordinary keys are not extended.
        assert!(!is_extended_key(u16::from(b'A'), 0x001e));
        assert!(!is_extended_key(VK_RETURN, 0x001c));
        assert!(!is_extended_key(VK_ESCAPE, 0x0001));
        assert!(!is_extended_key(VK_F1, 0x003b));
        assert!(!is_extended_key(VK_SPACE, 0x0039));
    }

    #[test]
    fn held_escape_is_one_tap_until_physical_release() {
        let (tx, mut rx) = broadcast::channel(8);
        let watch = Watch {
            tx,
            cursor: Cell::default(),
            sync_seq: Cell::new(0),
            escape_down: Cell::new(false),
            last_escape_at: Cell::new(None),
        };
        let mut event = KBDLLHOOKSTRUCT {
            vkCode: u32::from(VK_ESCAPE),
            ..Default::default()
        };
        for flags in [0, 0, LLKHF_UP | LLKHF_INJECTED, 0, LLKHF_UP, 0] {
            event.flags = flags;
            watch.on_key(&event);
        }
        let taps = std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|event| {
                matches!(event, Ok(InputEvent {
                source: InputSource::Physical, kind: InputKind::Key { key, pressed: true }, ..
            }) if key == "Escape")
            })
            .count();
        assert_eq!(taps, 2);
    }

    #[test]
    fn pack_unpack_cursor_round_trips_negative_and_positive_coords() {
        for (x, y) in [
            (0, 0),
            (491, 1049),
            (3128, -1080),
            (-2560, -2160),
            (i32::MIN, i32::MAX),
        ] {
            let unpacked = unpack_point(pack_point(x, y));
            assert_eq!((unpacked.x, unpacked.y), (x, y));
        }
    }

    #[test]
    fn move_tolerance_accepts_within_two_pixels_and_rejects_clamping() {
        assert!(within_move_tolerance(POINT { x: 491, y: 1049 }, 491, 1049));
        assert!(within_move_tolerance(POINT { x: 493, y: 1049 }, 491, 1049));
        assert!(within_move_tolerance(POINT { x: 492, y: 1050 }, 491, 1049));
        assert!(!within_move_tolerance(POINT { x: 493, y: 1050 }, 491, 1049));
        assert!(!within_move_tolerance(POINT { x: 494, y: 1049 }, 491, 1049));
        // Mixed-DPI clamping (e.g. 1.25x mismatch) must trigger fallback.
        assert!(!within_move_tolerance(POINT { x: 393, y: 839 }, 491, 1049));
    }

    #[test]
    fn watch_on_mouse_syncs_cursor_only_when_sync_seq_advances() {
        let (tx, mut rx) = broadcast::channel(8);
        let watch = Watch {
            tx,
            cursor: Cell::new(POINT { x: 100, y: 100 }),
            sync_seq: Cell::new(0),
            escape_down: Cell::new(false),
            last_escape_at: Cell::new(None),
        };
        let seq = AtomicU64::new(0);
        let cursor = AtomicU64::new(0);

        // Simulate SetCursorPos moving the pointer from (100, 100) to (491, 1049).
        cursor.store(pack_point(491, 1049), Ordering::Release);
        seq.fetch_add(1, Ordering::Release);

        // A 1px physical jitter at (492, 1049) must report dx=1, dy=0 (not dx=392).
        let ev1 = MSLLHOOKSTRUCT {
            pt: POINT { x: 492, y: 1049 },
            ..Default::default()
        };
        watch.on_mouse_with(WM_MOUSEMOVE, &ev1, &seq, &cursor);
        let got1 = rx.try_recv().unwrap().unwrap();
        assert_eq!(got1.source, InputSource::Physical);
        assert_eq!(got1.kind, InputKind::Motion { dx: 1.0, dy: 0.0 });

        // Subsequent motion without a new sync_seq must measure from (492, 1049).
        let ev2 = MSLLHOOKSTRUCT {
            pt: POINT { x: 492, y: 1050 },
            ..Default::default()
        };
        watch.on_mouse_with(WM_MOUSEMOVE, &ev2, &seq, &cursor);
        let got2 = rx.try_recv().unwrap().unwrap();
        assert_eq!(got2.kind, InputKind::Motion { dx: 0.0, dy: 1.0 });

        // Simulate another SetCursorPos onto a negative-Y secondary monitor.
        cursor.store(pack_point(3128, -1080), Ordering::Release);
        seq.fetch_add(1, Ordering::Release);

        let ev3 = MSLLHOOKSTRUCT {
            pt: POINT { x: 3127, y: -1079 },
            ..Default::default()
        };
        watch.on_mouse_with(WM_MOUSEMOVE, &ev3, &seq, &cursor);
        let got3 = rx.try_recv().unwrap().unwrap();
        assert_eq!(got3.kind, InputKind::Motion { dx: -1.0, dy: 1.0 });
    }
}
