//! In-memory display with the same actuation and observation rules as native displays.

use futures::stream;
use std::sync::Mutex;
use tokio::sync::broadcast;

use super::{driver::Held, *};

#[derive(Clone)]
pub struct FakeDesktop {
    core: Arc<DesktopCore>,
    state: Arc<Mutex<State>>,
    events: broadcast::Sender<InputEvent>,
    sensor_events: Arc<EventRing>,
}

struct State {
    monitors: Vec<MonitorInfo>,
    desktop: Rect,
    frame: RgbaImage,
    active_window: Option<WindowInfo>,
    pointer: (i32, i32),
    buttons: [bool; 2],
    recorded: Vec<Primitive>,
    cursor_shape: CursorShape,
    last_physical_at: Option<Instant>,
    /// Optional one-shot or repeating drift (dx, dy, remaining_count) applied to `move_to`.
    move_drift: Option<(i32, i32, usize)>,
    uia_elements: Vec<UiaElementInfo>,
}

impl Default for FakeDesktop {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeDesktop {
    pub fn new() -> Self {
        Self::with_monitors(vec![MonitorInfo {
            id: "primary".into(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1280,
                height: 720,
            },
            scale_factor: 1.0,
            primary: true,
        }])
        .unwrap()
    }

    pub fn with_monitors(monitors: Vec<MonitorInfo>) -> Result<Self, DesktopError> {
        let desktop = CoordinateMapper::new(monitors.clone())?.bounds(None)?;
        Ok(Self {
            core: Arc::default(),
            state: Arc::new(Mutex::new(State {
                monitors,
                desktop,
                frame: RgbaImage::new(desktop.width, desktop.height),
                active_window: None,
                pointer: (desktop.x, desktop.y),
                buttons: [false; 2],
                recorded: Vec::new(),
                cursor_shape: CursorShape::Arrow,
                last_physical_at: None,
                move_drift: None,
                uia_elements: Vec::new(),
            })),
            events: broadcast::channel(256).0,
            sensor_events: Arc::new(EventRing::new(256)),
        })
    }

    pub fn set_monitors(&self, monitors: Vec<MonitorInfo>) -> Result<(), DesktopError> {
        let desktop = CoordinateMapper::new(monitors.clone())?.bounds(None)?;
        let mut state = self.state.lock().unwrap();
        state.monitors = monitors;
        state.desktop = desktop;
        state.frame = RgbaImage::new(desktop.width, desktop.height);
        Ok(())
    }

    pub fn set_frame(&self, frame: RgbaImage) -> Result<(), DesktopError> {
        let mut state = self.state.lock().unwrap();
        if frame.dimensions() != (state.desktop.width, state.desktop.height) {
            return Err(DesktopError::InvalidInput(format!(
                "frame {:?}",
                frame.dimensions()
            )));
        }
        state.frame = frame;
        Ok(())
    }

    pub fn set_active_window(&self, window: Option<WindowInfo>) {
        if let Some(ref w) = window {
            self.sensor_events.push(
                "foreground_changed",
                serde_json::json!({ "id": w.id, "title": w.title, "app": w.app }),
            );
        }
        self.state.lock().unwrap().active_window = window;
    }

    pub fn set_move_drift(&self, dx: i32, dy: i32, count: usize) {
        self.state.lock().unwrap().move_drift = if count > 0 {
            Some((dx, dy, count))
        } else {
            None
        };
    }

    pub fn set_uia_elements(&self, elements: Vec<UiaElementInfo>) {
        self.state.lock().unwrap().uia_elements = elements;
    }

    pub fn set_cursor_shape(&self, shape: CursorShape) {
        self.state.lock().unwrap().cursor_shape = shape;
        self.sensor_events.push(
            "cursor_shape_changed",
            serde_json::json!({ "shape": format!("{shape:?}") }),
        );
    }

    pub fn observations(&self) -> Vec<Observation> {
        self.core.observations()
    }

    pub fn recorded(&self) -> Vec<Primitive> {
        self.state.lock().unwrap().recorded.clone()
    }

    pub fn held_buttons(&self) -> Vec<MouseButton> {
        self.core
            .held()
            .into_iter()
            .filter_map(|item| match item {
                Held::Button(button) => Some(button),
                _ => None,
            })
            .collect()
    }

    pub fn held_keys(&self) -> Vec<String> {
        self.core
            .held()
            .into_iter()
            .filter_map(|item| match item {
                Held::Key(key) => Some(key),
                _ => None,
            })
            .collect()
    }

    pub fn inject_physical(&self, kind: InputKind) {
        if let InputKind::Scroll { delta } = kind {
            self.core.wheel(delta);
        }
        self.state.lock().unwrap().last_physical_at = Some(Instant::now());
        self.sensor_events.push(
            "human_input",
            serde_json::json!({ "kind": format!("{kind:?}") }),
        );
        self.inject(InputSource::Physical, kind);
    }

    pub fn inject_synthetic(&self, kind: InputKind) {
        self.inject(InputSource::Synthetic, kind);
    }

    fn inject(&self, source: InputSource, kind: InputKind) {
        let _ = self.events.send(InputEvent {
            source,
            kind,
            at: Instant::now(),
        });
    }
}

impl Driver for FakeDesktop {
    fn core(&self) -> &DesktopCore {
        &self.core
    }

    fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
        Ok(self.state.lock().unwrap().monitors.clone())
    }

    fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
        let s = self.state.lock().unwrap();
        if bounds == s.desktop {
            return Ok(s.frame.clone());
        }
        let x = bounds.x.abs_diff(s.desktop.x);
        let y = bounds.y.abs_diff(s.desktop.y);
        if !s.monitors.iter().any(|m| m.bounds == bounds) {
            return Err(DesktopError::Backend("capture geometry".into()));
        }
        Ok(image::imageops::crop_imm(&s.frame, x, y, bounds.width, bounds.height).to_image())
    }

    fn active_window(&self) -> Result<Option<WindowInfo>, DesktopError> {
        Ok(self.state.lock().unwrap().active_window.clone())
    }

    fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
        let s = self.state.lock().unwrap();
        Ok(Some((s.pointer.0, s.pointer.1, s.buttons[0], s.buttons[1])))
    }

    fn move_to(&self, x: i32, y: i32) -> Result<(), DesktopError> {
        let mut s = self.state.lock().unwrap();
        let (ax, ay) = if let Some((dx, dy, rem)) = s.move_drift {
            if rem > 1 {
                s.move_drift = Some((dx, dy, rem - 1));
            } else {
                s.move_drift = None;
            }
            (x + dx, y + dy)
        } else {
            (x, y)
        };
        let (old_x, old_y) = std::mem::replace(&mut s.pointer, (ax, ay));
        drop(s);
        self.inject_synthetic(InputKind::Motion {
            dx: f64::from(ax) - f64::from(old_x),
            dy: f64::from(ay) - f64::from(old_y),
        });
        Ok(())
    }

    fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
        match button {
            MouseButton::Left => self.state.lock().unwrap().buttons[0] = pressed,
            MouseButton::Right => self.state.lock().unwrap().buttons[1] = pressed,
            MouseButton::Middle => {}
        }
        self.inject_synthetic(InputKind::Button {
            button,
            pressed,
            on_overlay: false,
        });
        Ok(())
    }

    fn wheel(&self, delta: i32) -> Result<(), DesktopError> {
        self.inject_synthetic(InputKind::Scroll { delta });
        Ok(())
    }

    fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
        self.inject_synthetic(InputKind::Key {
            key: key.into(),
            pressed,
        });
        Ok(())
    }

    async fn type_text(&self, text: &str) -> Result<(), DesktopError> {
        driver::type_chars(text, |ch| {
            let key = ch.to_string();
            self.key(&key, true)?;
            self.key(&key, false)
        })
        .await
    }

    fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        Box::pin(stream::unfold(
            self.events.subscribe(),
            |mut rx| async move {
                match rx.recv().await {
                    Ok(event) => Some((Ok(event), rx)),
                    Err(broadcast::error::RecvError::Closed) => None,
                    Err(e) => Some((Err(DesktopError::Backend(e.to_string())), rx)),
                }
            },
        ))
    }

    fn caps(&self) -> Capabilities {
        Capabilities {
            capture: true,
            capture_exclusion: true,
            input_injection: true,
            physical_input_monitoring: true,
        }
    }

    fn record(&self, primitive: Primitive) {
        self.state.lock().unwrap().recorded.push(primitive);
    }

    fn sensor_snapshot(&self) -> Option<PointerSample> {
        let s = self.state.lock().unwrap();
        let monitor = s
            .monitors
            .iter()
            .find(|m| {
                s.pointer.0 >= m.bounds.x
                    && s.pointer.0 < m.bounds.x + m.bounds.width as i32
                    && s.pointer.1 >= m.bounds.y
                    && s.pointer.1 < m.bounds.y + m.bounds.height as i32
            })
            .or_else(|| s.monitors.first())
            .map(|m| m.id.clone())
            .unwrap_or_default();
        let source = if s
            .last_physical_at
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(250))
        {
            InputSource::Physical
        } else {
            InputSource::Synthetic
        };
        Some(PointerSample {
            t_ms: sensor::now_ms(),
            phys: s.pointer,
            monitor,
            cursor_shape: s.cursor_shape,
            foreground: s.active_window.clone(),
            source,
        })
    }

    fn physical_input_since(&self, since: Instant) -> bool {
        self.state
            .lock()
            .unwrap()
            .last_physical_at
            .is_some_and(|ts| ts >= since)
    }

    fn sensor_events_since(&self, since_seq: u64) -> (Vec<SensorEvent>, u64) {
        self.sensor_events.since(since_seq)
    }

    fn uia_element_at(&self, x: i32, y: i32) -> Option<UiaElementInfo> {
        let s = self.state.lock().unwrap();
        s.uia_elements
            .iter()
            .find(|el| x >= el.rect[0] && x <= el.rect[2] && y >= el.rect[1] && y <= el.rect[3])
            .cloned()
    }

    fn uia_locate(
        &self,
        name: Option<&str>,
        control_type: Option<&str>,
        automation_id: Option<&str>,
        scope: &str,
        max_results: usize,
    ) -> Vec<UiaElementInfo> {
        Driver::uia_locate_in_monitor(self, name, control_type, automation_id, scope, None, max_results)
    }

    fn uia_locate_in_monitor(
        &self,
        name: Option<&str>,
        control_type: Option<&str>,
        automation_id: Option<&str>,
        _scope: &str,
        monitor: Option<&str>,
        max_results: usize,
    ) -> Vec<UiaElementInfo> {
        let s = self.state.lock().unwrap();
        let nq = name.map(|v| v.to_lowercase());
        let tq = control_type.map(|v| v.to_lowercase());
        let aq = automation_id.map(|v| v.to_lowercase());
        s.uia_elements
            .iter()
            .filter(|el| {
                if let Some(mon) = monitor {
                    let matches_mon = match el.monitor.as_deref() {
                        Some(m) => m.eq_ignore_ascii_case(mon),
                        None => s.monitors.iter().any(|m| {
                            m.id.eq_ignore_ascii_case(mon)
                                && el.center[0] >= m.bounds.x
                                && el.center[0] < m.bounds.x + m.bounds.width as i32
                                && el.center[1] >= m.bounds.y
                                && el.center[1] < m.bounds.y + m.bounds.height as i32
                        }),
                    };
                    if !matches_mon {
                        return false;
                    }
                }
                if let Some(ref n) = nq {
                    if !el.name.to_lowercase().contains(n) {
                        return false;
                    }
                }
                if let Some(ref t) = tq {
                    if el.control_type.to_lowercase() != *t {
                        return false;
                    }
                }
                if let Some(ref a) = aq {
                    if !el.automation_id.to_lowercase().contains(a) {
                        return false;
                    }
                }
                true
            })
            .take(max_results.max(1))
            .cloned()
            .collect()
    }

    fn capture_region_hash(&self, center: (i32, i32), radius: u32) -> Option<u64> {
        let s = self.state.lock().unwrap();
        let rx = (center.0 - s.desktop.x - radius as i32).max(0) as u32;
        let ry = (center.1 - s.desktop.y - radius as i32).max(0) as u32;
        let w = (radius * 2).min(s.frame.width().saturating_sub(rx)).max(1);
        let h = (radius * 2).min(s.frame.height().saturating_sub(ry)).max(1);
        if rx >= s.frame.width() || ry >= s.frame.height() {
            return None;
        }
        let crop = image::imageops::crop_imm(&s.frame, rx, ry, w, h).to_image();
        Some(xxhash_rust::xxh3::xxh3_64(crop.as_raw()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn multi_monitor_fake() -> FakeDesktop {
        FakeDesktop::with_monitors(vec![
            MonitorInfo {
                id: "\\\\.\\DISPLAY1".into(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                scale_factor: 1.25,
                primary: true,
            },
            MonitorInfo {
                id: "\\\\.\\DISPLAY2".into(),
                bounds: Rect {
                    x: 1080,
                    y: -2160,
                    width: 4096,
                    height: 2160,
                },
                scale_factor: 1.5,
                primary: false,
            },
        ])
        .unwrap()
    }

    #[test]
    fn uia_locate_in_monitor_filters_before_max_results() {
        let desktop = multi_monitor_fake();
        let mut elements = Vec::new();
        for i in 0..5 {
            elements.push(UiaElementInfo {
                name: "Start".into(),
                control_type: "Button".into(),
                automation_id: format!("StartBtn2_{i}"),
                rect: [1200 + i * 50, -50, 1240 + i * 50, 0],
                center: [1220 + i * 50, -25],
                is_enabled: true,
                has_keyboard_focus: false,
                monitor: Some("\\\\.\\DISPLAY2".into()),
            });
        }
        elements.push(UiaElementInfo {
            name: "Start".into(),
            control_type: "Button".into(),
            automation_id: "StartButton".into(),
            rect: [412, 1020, 468, 1080],
            center: [440, 1050],
            is_enabled: true,
            has_keyboard_focus: false,
            monitor: Some("\\\\.\\DISPLAY1".into()),
        });
        desktop.set_uia_elements(elements);

        // Even with max_results=1 and 5 matching DISPLAY2 elements first,
        // filtering by DISPLAY1 before .take(1) returns DISPLAY1's StartButton.
        let found = DesktopBackend::uia_locate_in_monitor(
            &desktop,
            Some("Start"),
            None,
            None,
            "all",
            Some("\\\\.\\DISPLAY1"),
            1,
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].automation_id, "StartButton");
        assert_eq!(found[0].monitor.as_deref(), Some("\\\\.\\DISPLAY1"));
    }

    #[test]
    fn uia_locate_in_monitor_infers_monitor_from_center_when_none() {
        let desktop = multi_monitor_fake();
        desktop.set_uia_elements(vec![
            UiaElementInfo {
                name: "File".into(),
                control_type: "MenuItem".into(),
                automation_id: "MenuFile2".into(),
                rect: [2000, -1000, 2060, -970],
                center: [2030, -985],
                is_enabled: true,
                has_keyboard_focus: false,
                monitor: None,
            },
            UiaElementInfo {
                name: "File".into(),
                control_type: "MenuItem".into(),
                automation_id: "MenuFile1".into(),
                rect: [100, 100, 160, 130],
                center: [130, 115],
                is_enabled: true,
                has_keyboard_focus: false,
                monitor: None,
            },
        ]);

        let found = DesktopBackend::uia_locate_in_monitor(
            &desktop,
            Some("File"),
            None,
            None,
            "all",
            Some("\\\\.\\DISPLAY1"),
            1,
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].automation_id, "MenuFile1");
    }
}
