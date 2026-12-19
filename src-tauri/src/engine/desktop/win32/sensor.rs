//! Windows closed-loop sensor: ~120 Hz cursor/window/monitor/cursor-shape sampler
//! plus live WH_MOUSE_LL physical-input detection.

use std::collections::VecDeque;
use std::ptr::null_mut;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use serde_json::json;
use tokio::time::Instant;
use windows_sys::Win32::Foundation::{POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFOEXW, MonitorFromPoint,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CURSORINFO, GetClassNameW, GetCursorInfo, GetCursorPos, GetForegroundWindow,
    GetWindowRect, GetWindowTextLengthW, GetWindowTextW, HCURSOR, IDC_ARROW, IDC_CROSS, IDC_HAND,
    IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENS, IDC_SIZEWE, IDC_WAIT, LoadCursorW,
};

use super::gdi::PhysicalPixels;
use super::input;
use super::super::sensor::{CursorShape, EventRing, PointerSample, SensorEvent, now_ms};
use super::super::{InputKind, InputSource, Rect, WindowInfo};

const SAMPLE_RING_CAPACITY: usize = 2000;
const EVENT_RING_CAPACITY: usize = 512;

struct SensorState {
    latest: PointerSample,
    samples: VecDeque<PointerSample>,
    last_physical_at: Option<Instant>,
}

pub(crate) struct Win32Sensor {
    state: Arc<Mutex<SensorState>>,
    events: Arc<EventRing>,
}

impl Win32Sensor {
    pub(crate) fn start() -> Arc<Self> {
        let initial = sample_once(InputSource::Synthetic);
        let state = Arc::new(Mutex::new(SensorState {
            latest: initial,
            samples: VecDeque::with_capacity(SAMPLE_RING_CAPACITY),
            last_physical_at: None,
        }));
        let events = Arc::new(EventRing::new(EVENT_RING_CAPACITY));

        // High-frequency (~120 Hz) sampler thread.
        let poll_state = Arc::clone(&state);
        let poll_events = Arc::clone(&events);
        let _ = std::thread::Builder::new()
            .name("gitdive-sensor".into())
            .spawn(move || {
                let _pixels = PhysicalPixels::enter();
                let mut prev_fg_id: Option<String> = None;
                let mut prev_shape: CursorShape = CursorShape::Arrow;
                loop {
                    let s = sample_once(InputSource::Synthetic);
                    let fg_id = s.foreground.as_ref().map(|w| w.id.clone());
                    if fg_id != prev_fg_id {
                        if let Some(ref w) = s.foreground {
                            poll_events.push(
                                "foreground_changed",
                                json!({
                                    "id": w.id,
                                    "title": w.title,
                                    "app": w.app,
                                }),
                            );
                        }
                        prev_fg_id = fg_id;
                    }
                    if s.cursor_shape != prev_shape {
                        poll_events.push(
                            "cursor_shape_changed",
                            json!({ "shape": format!("{:?}", s.cursor_shape) }),
                        );
                        prev_shape = s.cursor_shape;
                    }
                    {
                        let mut guard = poll_state.lock().unwrap();
                        guard.latest = s.clone();
                        if guard.samples.len() >= SAMPLE_RING_CAPACITY {
                            guard.samples.pop_front();
                        }
                        guard.samples.push_back(s);
                    }
                    std::thread::sleep(Duration::from_millis(8));
                }
            });

        // Wire existing WH_MOUSE_LL / WH_KEYBOARD_LL hook stream to detect human input.
        let hook_state = Arc::clone(&state);
        let hook_events = Arc::clone(&events);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut stream = input::events();
                while let Some(item) = stream.next().await {
                    if let Ok(ev) = item {
                        if ev.source == InputSource::Physical {
                            let is_pointer_override = matches!(
                                ev.kind,
                                InputKind::Motion { dx, dy } if dx.abs() >= 2.0 || dy.abs() >= 2.0
                            ) || matches!(
                                ev.kind,
                                InputKind::Button { pressed: true, .. }
                            );
                            if is_pointer_override {
                                let now = Instant::now();
                                {
                                    let mut guard = hook_state.lock().unwrap();
                                    guard.last_physical_at = Some(now);
                                    guard.latest.source = InputSource::Physical;
                                }
                                hook_events.push(
                                    "human_input",
                                    json!({ "kind": format!("{:?}", ev.kind) }),
                                );
                            }
                        }
                    }
                }
            });
        }

        Arc::new(Self { state, events })
    }

    pub(crate) fn snapshot(&self) -> PointerSample {
        // Fresh read for minimal latency inside closed-loop control, falling back to ring.
        let fresh = sample_once(InputSource::Synthetic);
        let mut guard = self.state.lock().unwrap();
        let mut out = fresh;
        if let Some(ts) = guard.last_physical_at {
            if ts.elapsed() < Duration::from_millis(250) {
                out.source = InputSource::Physical;
            }
        }
        guard.latest = out.clone();
        out
    }

    pub(crate) fn physical_since(&self, since: Instant) -> bool {
        self.state
            .lock()
            .unwrap()
            .last_physical_at
            .is_some_and(|ts| ts >= since)
    }

    pub(crate) fn events_since(&self, since_seq: u64) -> (Vec<SensorEvent>, u64) {
        self.events.since(since_seq)
    }

    pub(crate) fn push_event(&self, kind: impl Into<String>, detail: serde_json::Value) {
        self.events.push(kind, detail);
    }
}

fn sample_once(source: InputSource) -> PointerSample {
    let _pixels = PhysicalPixels::enter();
    let mut pt = POINT::default();
    let phys = unsafe {
        if GetCursorPos(&mut pt) != 0 {
            let _ = windows_sys::Win32::UI::HiDpi::LogicalToPhysicalPointForPerMonitorDPI(
                windows_sys::Win32::UI::WindowsAndMessaging::GetDesktopWindow(),
                &mut pt,
            );
            (pt.x, pt.y)
        } else {
            (0, 0)
        }
    };
    let monitor = monitor_name_at(phys.0, phys.1);
    let cursor_shape = current_cursor_shape();
    let foreground = foreground_window();
    PointerSample {
        t_ms: now_ms(),
        phys,
        monitor,
        cursor_shape,
        foreground,
        source,
    }
}

pub(crate) fn monitor_name_at(x: i32, y: i32) -> String {
    let _pixels = PhysicalPixels::enter();
    unsafe {
        let hmon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        if hmon.is_null() {
            return String::new();
        }
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmon, (&raw mut info).cast()) == 0 {
            return String::new();
        }
        let device = info
            .szDevice
            .split(|&ch| ch == 0)
            .next()
            .unwrap_or_default();
        String::from_utf16_lossy(device)
    }
}

fn current_cursor_shape() -> CursorShape {
    unsafe {
        let mut ci = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if GetCursorInfo(&mut ci) == 0 || ci.hCursor.is_null() {
            return CursorShape::Other;
        }
        let h = ci.hCursor;
        let matches_std = |id: *const u16| -> bool {
            let std_h: HCURSOR = LoadCursorW(null_mut(), id);
            !std_h.is_null() && std_h == h
        };
        if matches_std(IDC_ARROW) {
            CursorShape::Arrow
        } else if matches_std(IDC_HAND) {
            CursorShape::Hand
        } else if matches_std(IDC_IBEAM) {
            CursorShape::IBeam
        } else if matches_std(IDC_WAIT) {
            CursorShape::Wait
        } else if matches_std(IDC_CROSS) {
            CursorShape::Cross
        } else if matches_std(IDC_SIZEALL) {
            CursorShape::SizeAll
        } else if matches_std(IDC_SIZENS) {
            CursorShape::SizeNs
        } else if matches_std(IDC_SIZEWE) {
            CursorShape::SizeWe
        } else if matches_std(IDC_NO) {
            CursorShape::No
        } else {
            CursorShape::Other
        }
    }
}

fn foreground_window() -> Option<WindowInfo> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        let mut title = vec![0u16; GetWindowTextLengthW(hwnd) as usize + 1];
        let length = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
        let mut class = [0u16; 256];
        let class_len = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
        let mut raw_rect = RECT::default();
        let bounds = (GetWindowRect(hwnd, &mut raw_rect) != 0).then(|| Rect {
            x: raw_rect.left,
            y: raw_rect.top,
            width: raw_rect.right.abs_diff(raw_rect.left),
            height: raw_rect.bottom.abs_diff(raw_rect.top),
        });
        Some(WindowInfo {
            id: format!("{hwnd:p}"),
            title: String::from_utf16_lossy(&title[..length.max(0) as usize]),
            app: (class_len > 0)
                .then(|| String::from_utf16_lossy(&class[..class_len as usize])),
            bounds,
        })
    }
}
