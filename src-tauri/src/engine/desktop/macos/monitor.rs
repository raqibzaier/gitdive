use super::*;
use core_graphics::event::{CGEventTap, CGEventTapOptions, CGEventTapPlacement, CallbackResult};
use std::{cell::Cell, ffi::c_void};

unsafe extern "C" {
    static kCFRunLoopDefaultMode: *const c_void;
    fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, once: u8) -> i32;
}

fn classify(event: &CGEvent, kind: Event, screens: &[Screen]) -> Option<InputEvent> {
    use Event::*;
    let source = if event.get_integer_value_field(Field::EVENT_SOURCE_USER_DATA) == marker() {
        InputSource::Synthetic
    } else {
        InputSource::Physical
    };
    let kind = match kind {
        MouseMoved | LeftMouseDragged | RightMouseDragged | OtherMouseDragged => {
            let scale = screens
                .iter()
                .find(|s| s.points.contains(&event.location()))
                .map_or(1., |s| s.scale);
            InputKind::Motion {
                dx: event.get_integer_value_field(Field::MOUSE_EVENT_DELTA_X) as f64 * scale,
                dy: event.get_integer_value_field(Field::MOUSE_EVENT_DELTA_Y) as f64 * scale,
            }
        }
        LeftMouseDown | LeftMouseUp | RightMouseDown | RightMouseUp | OtherMouseDown
        | OtherMouseUp => {
            let button = match kind {
                LeftMouseDown | LeftMouseUp => MouseButton::Left,
                RightMouseDown | RightMouseUp => MouseButton::Right,
                _ => MouseButton::Middle,
            };
            let target = event.get_integer_value_field(
                Field::MOUSE_EVENT_WINDOW_UNDER_MOUSE_POINTER_THAT_CAN_HANDLE_THIS_EVENT,
            );
            let on_overlay = HUD.lock().unwrap().visible.is_some_and(|h| {
                if target == 0 {
                    h.pill.contains(&event.location())
                } else {
                    target == i64::from(h.ids[1])
                }
            });
            InputKind::Button {
                button,
                pressed: matches!(kind, LeftMouseDown | RightMouseDown | OtherMouseDown),
                on_overlay,
            }
        }
        ScrollWheel => InputKind::Scroll {
            delta: event.get_integer_value_field(Field::SCROLL_WHEEL_EVENT_DELTA_AXIS_1) as i32,
        },
        KeyDown | KeyUp | FlagsChanged => {
            let code = event.get_integer_value_field(Field::KEYBOARD_EVENT_KEYCODE) as u16;
            if code == KeyCode::ESCAPE
                && matches!(kind, KeyDown)
                && event.get_integer_value_field(Field::KEYBOARD_EVENT_AUTOREPEAT) != 0
            {
                return None;
            }
            // Takeover needs no keystroke data beyond the Escape distinction.
            let key = if code == KeyCode::ESCAPE {
                "Escape"
            } else {
                "Key"
            }
            .into();
            let pressed = matches!(kind, KeyDown)
                || (matches!(kind, FlagsChanged) && event.get_flags().intersects(modifier(code)));
            InputKind::Key { key, pressed }
        }
        _ => return None,
    };
    Some(InputEvent {
        at: Instant::now(),
        kind,
        source,
    })
}

pub(super) fn events(
    screens: Arc<RwLock<Vec<Screen>>>,
) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
    use Event::*;
    let (tx, rx) = tokio::sync::mpsc::channel(512);
    let (ready, installed) = std::sync::mpsc::channel();
    let result = std::thread::Builder::new()
        .name("Quartz input".into())
        .spawn(move || {
            let stopped = Cell::new(None);
            let result = CGEventTap::with_enabled(
                Tap::AnnotatedSession,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::ListenOnly,
                vec![
                    MouseMoved,
                    LeftMouseDragged,
                    RightMouseDragged,
                    OtherMouseDragged,
                    LeftMouseDown,
                    LeftMouseUp,
                    RightMouseDown,
                    RightMouseUp,
                    OtherMouseDown,
                    OtherMouseUp,
                    ScrollWheel,
                    KeyDown,
                    KeyUp,
                    FlagsChanged,
                ],
                |_, kind, event| {
                    if matches!(kind, TapDisabledByTimeout | TapDisabledByUserInput) {
                        stopped.set(Some("CGEventTap disabled"));
                    } else if let Some(event) = classify(event, kind, &screens.read().unwrap())
                        && tx.try_send(Ok(event)).is_err()
                    {
                        stopped.set(Some("CGEventTap queue overflow"));
                    }
                    CallbackResult::Keep
                },
                || {
                    let _ = ready.send(());
                    // Deliver each event immediately, bounding shutdown time when idle.
                    while !tx.is_closed() && stopped.get().is_none() {
                        unsafe {
                            CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.1, 1);
                        }
                    }
                },
            );
            if result.is_err() {
                let _ = tx.blocking_send(Err(DesktopError::Unavailable("CGEventTapCreate".into())));
            } else if let Some(error) = stopped.get() {
                let _ = tx.blocking_send(Err(DesktopError::Backend(error.into())));
            }
        });
    if let Err(error) = result {
        return Box::pin(futures::stream::once(async move {
            Err(DesktopError::Backend(error.to_string()))
        }));
    }
    // Install the tap before the first action can post an event.
    let _ = installed.recv();
    Box::pin(futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|event| (event, rx))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_repeat_and_own_marker_do_not_count_as_two_physical_presses() {
        // Construct in memory only. No tap installation or system event posting.
        let source = CGEventSource::new(Source::Private).unwrap();
        let event = CGEvent::new_keyboard_event(source, KeyCode::ESCAPE, true).unwrap();
        let press = classify(&event, Event::KeyDown, &[]).unwrap();
        assert_eq!(press.source, InputSource::Physical);
        assert_eq!(
            press.kind,
            InputKind::Key {
                key: "Escape".into(),
                pressed: true
            }
        );
        event.set_integer_value_field(Field::KEYBOARD_EVENT_AUTOREPEAT, 1);
        assert!(classify(&event, Event::KeyDown, &[]).is_none());
        event.set_integer_value_field(Field::KEYBOARD_EVENT_AUTOREPEAT, 0);
        event.set_integer_value_field(Field::EVENT_SOURCE_USER_DATA, marker());
        assert_eq!(
            classify(&event, Event::KeyDown, &[]).unwrap().source,
            InputSource::Synthetic
        );
    }
}
