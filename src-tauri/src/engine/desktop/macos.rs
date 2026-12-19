//! Quartz desktop. Screen capture, input monitoring and posting have separate
//! macOS permissions. Construction never opens a permission prompt.
use super::*;
use core_graphics::{
    access::ScreenCaptureAccess,
    display::{CFRelease, CGPoint, CGRect},
    event::{
        CGEvent, CGEventFlags as Flags, CGEventTapLocation as Tap, CGEventType as Event,
        CGMouseButton as Button, EventField as Field, KeyCode, ScrollEventUnit,
    },
    event_source::{CGEventSource, CGEventSourceStateID as Source},
    sys::{CGEventRef, CGEventSourceRef},
};
use std::sync::{Mutex, RwLock};

mod monitor;
pub(crate) mod objc;
mod screen;
use screen::Screen;
pub(crate) use screen::{capture_capabilities, screens};

#[derive(Clone, Copy)]
pub(crate) struct Hud {
    pub(crate) ids: [u32; 2],
    pub(crate) pill: CGRect,
}

#[derive(Default)]
pub(crate) struct HudState {
    pub(crate) visible: Option<Hud>,
    generation: u64,
    changing: bool,
}

impl HudState {
    pub(crate) fn begin_visibility_change(&mut self) {
        self.changing = true;
        self.generation = self.generation.wrapping_add(1);
    }

    pub(crate) fn publish(&mut self, visible: Option<Hud>) {
        if self.visible.map(|hud| hud.ids) != visible.map(|hud| hud.ids) {
            self.generation = self.generation.wrapping_add(1);
        }
        self.visible = visible;
        self.changing = false;
    }

    fn snapshot(&self) -> Option<([u32; 2], u64)> {
        if self.changing || self.visible.is_some_and(|hud| hud.ids.contains(&0)) {
            return None;
        }
        Some((
            self.visible.map(|hud| hud.ids).unwrap_or_default(),
            self.generation,
        ))
    }
}

pub(crate) static HUD: Mutex<HudState> = Mutex::new(HudState {
    visible: None,
    generation: 0,
    changing: false,
});

unsafe extern "C" {
    fn CGPreflightPostEventAccess() -> bool;
    fn CGPreflightListenEventAccess() -> bool;
    fn CGEventSourceButtonState(source: Source, button: Button) -> bool;
    // CGEvent::new_scroll_event is behind core-graphics' optional highsierra feature.
    fn CGEventCreateScrollWheelEvent2(
        source: CGEventSourceRef,
        units: u32,
        count: u32,
        y: i32,
        x: i32,
        z: i32,
    ) -> CGEventRef;
    fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    fn CGEventSetLocation(event: CGEventRef, location: CGPoint);
    fn CGEventPost(tap: Tap, event: CGEventRef);
}

#[derive(Default)]
struct Input {
    flags: Flags,
    held: Vec<MouseButton>,
    clicks: u8,
    moved: Option<CGPoint>,
}

#[derive(Clone)]
pub struct MacDesktop {
    core: Arc<DesktopCore>,
    screens: Arc<RwLock<Vec<Screen>>>,
    input: Arc<Mutex<Input>>,
}

impl MacDesktop {
    pub fn new() -> Result<Self, DesktopError> {
        Ok(Self {
            core: Arc::default(),
            screens: Arc::new(RwLock::new(screens()?)),
            input: Arc::default(),
        })
    }
}

fn marker() -> i64 {
    0x4453_4b44_0000_0000 | i64::from(std::process::id())
}

fn event_error(_: ()) -> DesktopError {
    DesktopError::Backend("CGEventCreate".into())
}

fn check_access() -> Result<(), DesktopError> {
    if !unsafe { CGPreflightPostEventAccess() } {
        return Err(DesktopError::Unavailable(
            "CGPreflightPostEventAccess".into(),
        ));
    }
    Ok(())
}

fn source() -> Result<CGEventSource, DesktopError> {
    check_access()?;
    CGEventSource::new(Source::Private).map_err(event_error)
}

fn post(event: &CGEvent) {
    event.set_integer_value_field(Field::EVENT_SOURCE_USER_DATA, marker());
    event.post(Tap::HID);
}

pub(crate) fn hud_pointer() -> Result<Option<(i32, i32)>, DesktopError> {
    let p = cursor()?;
    Ok(screens()?
        .into_iter()
        .find(|s| s.points.contains(&p))
        .map(|s| s.to_pixels(p)))
}

fn cursor() -> Result<CGPoint, DesktopError> {
    let source = CGEventSource::new(Source::CombinedSessionState).map_err(event_error)?;
    Ok(CGEvent::new(source).map_err(event_error)?.location())
}

fn button_events(button: MouseButton) -> (Button, Event, Event, Event) {
    use Event::*;
    match button {
        MouseButton::Left => (Button::Left, LeftMouseDown, LeftMouseUp, LeftMouseDragged),
        MouseButton::Right => (
            Button::Right,
            RightMouseDown,
            RightMouseUp,
            RightMouseDragged,
        ),
        MouseButton::Middle => (
            Button::Center,
            OtherMouseDown,
            OtherMouseUp,
            OtherMouseDragged,
        ),
    }
}

fn modifier(code: u16) -> Flags {
    match code {
        KeyCode::COMMAND | KeyCode::RIGHT_COMMAND => Flags::CGEventFlagCommand,
        KeyCode::SHIFT | KeyCode::RIGHT_SHIFT => Flags::CGEventFlagShift,
        KeyCode::OPTION | KeyCode::RIGHT_OPTION => Flags::CGEventFlagAlternate,
        KeyCode::CONTROL | KeyCode::RIGHT_CONTROL => Flags::CGEventFlagControl,
        KeyCode::FUNCTION => Flags::CGEventFlagSecondaryFn,
        KeyCode::CAPS_LOCK => Flags::CGEventFlagAlphaShift,
        _ => Flags::empty(),
    }
}

fn keycode(key: &str) -> Result<u16, DesktopError> {
    use KeyCode as K;
    let name = key.to_ascii_lowercase();
    // ANSI positions from Carbon Events.h. Text uses Unicode events below.
    const ANSI: &str = "asdfhgzxcv\0bqweryt123465=97-80]ou[ip\0lj'k;\\,/nm.";
    if name.len() == 1
        && key != "\0"
        && let Some(code) = ANSI.find(&name)
    {
        return Ok(code as u16);
    }
    Ok(match name.as_str() {
        "cmd" | "command" | "meta" | "super" | "win" => K::COMMAND,
        "shift" => K::SHIFT,
        "option" | "alt" => K::OPTION,
        "ctrl" | "control" => K::CONTROL,
        "fn" => K::FUNCTION,
        "return" | "enter" => K::RETURN,
        "space" | " " => K::SPACE,
        "tab" => K::TAB,
        "backspace" => K::DELETE,
        "delete" | "del" => K::FORWARD_DELETE,
        "esc" | "escape" => K::ESCAPE,
        "home" => K::HOME,
        "end" => K::END,
        "pageup" | "page_up" => K::PAGE_UP,
        "pagedown" | "page_down" => K::PAGE_DOWN,
        "up" | "arrowup" => K::UP_ARROW,
        "down" | "arrowdown" => K::DOWN_ARROW,
        "left" | "arrowleft" => K::LEFT_ARROW,
        "right" | "arrowright" => K::RIGHT_ARROW,
        "\x60" => K::ANSI_GRAVE,
        _ => name
            .strip_prefix('f')
            .and_then(|s| s.parse::<usize>().ok())
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| {
                [
                    K::F1,
                    K::F2,
                    K::F3,
                    K::F4,
                    K::F5,
                    K::F6,
                    K::F7,
                    K::F8,
                    K::F9,
                    K::F10,
                    K::F11,
                    K::F12,
                ]
                .get(i)
                .copied()
            })
            .ok_or_else(|| DesktopError::InvalidInput(format!("key {key}")))?,
    })
}

impl Driver for MacDesktop {
    fn core(&self) -> &DesktopCore {
        &self.core
    }

    fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
        let current = screens()?;
        let monitors: Vec<MonitorInfo> = current.iter().map(Screen::info).collect();
        let mut guard = self.screens.write().unwrap();
        let changed = guard.iter().map(Screen::info).ne(monitors.iter().cloned());
        *guard = current;
        drop(guard);
        if changed {
            self.input.lock().unwrap().moved = None;
        }
        Ok(monitors)
    }

    fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
        let current = self.screens.read().unwrap().clone();
        screen::capture(&current, bounds)
    }

    fn active_window(&self) -> Result<Option<WindowInfo>, DesktopError> {
        let current = self.screens.read().unwrap().clone();
        Ok(screen::active_window(&current))
    }

    fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
        let p = cursor()?;
        Ok(self
            .screens
            .read()
            .unwrap()
            .iter()
            .find(|s| s.points.contains(&p))
            .map(|s| {
                let (x, y) = s.to_pixels(p);
                let down = |b| unsafe { CGEventSourceButtonState(Source::CombinedSessionState, b) };
                (x, y, down(Button::Left), down(Button::Right))
            }))
    }

    fn move_to(&self, x: i32, y: i32) -> Result<(), DesktopError> {
        let p = self
            .screens
            .read()
            .unwrap()
            .iter()
            .find(|s| s.pixels.contains(x, y))
            .ok_or_else(|| DesktopError::InvalidInput(format!("display gap ({x}, {y})")))?
            .to_point(x, y);
        let mut state = self.input.lock().unwrap();
        let (button, kind) = match state.held.last() {
            Some(&button) => {
                let (b, _, _, drag) = button_events(button);
                (b, drag)
            }
            None => (Button::Left, Event::MouseMoved),
        };
        let event = CGEvent::new_mouse_event(source()?, kind, p, button).map_err(event_error)?;
        post(&event);
        state.moved = Some(p);
        Ok(())
    }

    fn click_count(&self, count: u8) {
        self.input.lock().unwrap().clicks = count;
    }

    fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
        let mut state = self.input.lock().unwrap();
        let (b, down, up, _) = button_events(button);
        let p = state.moved.map_or_else(cursor, Ok)?;
        let event = CGEvent::new_mouse_event(source()?, if pressed { down } else { up }, p, b)
            .map_err(event_error)?;
        event.set_integer_value_field(Field::MOUSE_EVENT_CLICK_STATE, state.clicks.max(1).into());
        post(&event);
        state.held.retain(|&held| held != button);
        if pressed {
            state.held.push(button);
        }
        Ok(())
    }

    fn wheel(&self, delta: i32) -> Result<(), DesktopError> {
        let p = self.input.lock().unwrap().moved.map_or_else(cursor, Ok)?;
        check_access()?;
        // The create-rule event is released after posting, just as CGEvent::drop does.
        unsafe {
            let wheel = CGEventCreateScrollWheelEvent2(
                std::ptr::null_mut(),
                ScrollEventUnit::LINE,
                1,
                delta,
                0,
                0,
            );
            if wheel.is_null() {
                return Err(event_error(()));
            }
            CGEventSetLocation(wheel, p);
            CGEventSetIntegerValueField(wheel, Field::EVENT_SOURCE_USER_DATA, marker());
            CGEventPost(Tap::HID, wheel);
            CFRelease(wheel.cast());
        }
        Ok(())
    }

    fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
        let code = keycode(key)?;
        let event = CGEvent::new_keyboard_event(source()?, code, pressed).map_err(event_error)?;
        let mut state = self.input.lock().unwrap();
        let flag = modifier(code);
        if !flag.is_empty() {
            state.flags.set(flag, pressed);
            event.set_type(Event::FlagsChanged);
        }
        event.set_flags(state.flags);
        post(&event);
        Ok(())
    }

    async fn type_text(&self, text: &str) -> Result<(), DesktopError> {
        driver::type_chars(text, |ch| {
            let source = source()?;
            let down = CGEvent::new_keyboard_event(source.clone(), 0, true).map_err(event_error)?;
            let up = CGEvent::new_keyboard_event(source, 0, false).map_err(event_error)?;
            let mut buf = [0; 2];
            let text = ch.encode_utf16(&mut buf);
            for event in [down, up] {
                event.set_string_from_utf16_unchecked(text);
                post(&event);
            }
            Ok(())
        })
        .await
    }

    fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        monitor::events(self.screens.clone())
    }

    fn caps(&self) -> Capabilities {
        let (capture, capture_exclusion) = capture_capabilities();
        Capabilities {
            capture,
            capture_exclusion,
            input_injection: unsafe { CGPreflightPostEventAccess() },
            physical_input_monitoring: unsafe { CGPreflightListenEventAccess() },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hud_snapshot_detects_transient_visibility_and_requires_both_ids() {
        let mut state = HudState::default();
        let hidden = state.snapshot();
        state.begin_visibility_change();
        assert_eq!(state.snapshot(), None);
        state.publish(Some(Hud {
            ids: [1, 0],
            pill: CGRect::default(),
        }));
        assert_eq!(state.snapshot(), None);
        let hud = Hud {
            ids: [1, 2],
            pill: CGRect::default(),
        };
        state.publish(Some(hud));
        let shown = state.snapshot().unwrap();
        state.publish(Some(hud));
        assert_eq!(state.snapshot(), Some(shown));
        state.begin_visibility_change();
        state.publish(None);
        assert_eq!(state.snapshot().unwrap().0, [0, 0]);
        assert_ne!(state.snapshot(), hidden);
    }

    #[test]
    fn command_chords_distinguish_backspace_from_forward_delete() {
        assert_eq!(keycode("Cmd").unwrap(), KeyCode::COMMAND);
        assert_eq!(keycode("C").unwrap(), KeyCode::ANSI_C);
        assert_eq!(keycode("Backspace").unwrap(), KeyCode::DELETE);
        assert_eq!(keycode("Delete").unwrap(), KeyCode::FORWARD_DELETE);
        assert_eq!(keycode("F12").unwrap(), KeyCode::F12);
        assert!(keycode("F0").is_err());
        assert!(keycode("unknown").is_err());
    }
}
