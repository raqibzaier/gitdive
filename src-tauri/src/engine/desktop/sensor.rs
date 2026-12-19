//! Closed-loop desktop sensor types, event ring buffer, and UIA element metadata.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{InputSource, WindowInfo};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CursorShape {
    #[default]
    Arrow,
    Hand,
    IBeam,
    Wait,
    Cross,
    SizeAll,
    SizeNs,
    SizeWe,
    No,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiaElementInfo {
    pub name: String,
    pub control_type: String,
    pub automation_id: String,
    /// `[left, top, right, bottom]` in physical desktop pixels.
    pub rect: [i32; 4],
    /// `[center_x, center_y]` in physical desktop pixels.
    pub center: [i32; 2],
    pub is_enabled: bool,
    pub has_keyboard_focus: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitor: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PointerSample {
    pub t_ms: u64,
    pub phys: (i32, i32),
    pub monitor: String,
    pub cursor_shape: CursorShape,
    pub foreground: Option<WindowInfo>,
    pub source: InputSource,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SensorEvent {
    pub seq: u64,
    pub t_ms: u64,
    pub kind: String,
    pub detail: Value,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Thread-safe ring buffer of monotonic sensor events.
pub struct EventRing {
    capacity: usize,
    inner: Mutex<EventRingInner>,
}

struct EventRingInner {
    next_seq: u64,
    events: VecDeque<SensorEvent>,
}

impl EventRing {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(16),
            inner: Mutex::new(EventRingInner {
                next_seq: 1,
                events: VecDeque::with_capacity(capacity.max(16)),
            }),
        }
    }

    pub fn push(&self, kind: impl Into<String>, detail: Value) -> u64 {
        let mut guard = self.inner.lock().unwrap();
        let seq = guard.next_seq;
        guard.next_seq += 1;
        if guard.events.len() >= self.capacity {
            guard.events.pop_front();
        }
        guard.events.push_back(SensorEvent {
            seq,
            t_ms: now_ms(),
            kind: kind.into(),
            detail,
        });
        seq
    }

    pub fn since(&self, since_seq: u64) -> (Vec<SensorEvent>, u64) {
        let guard = self.inner.lock().unwrap();
        let out = guard
            .events
            .iter()
            .filter(|e| e.seq > since_seq)
            .cloned()
            .collect();
        (out, guard.next_seq)
    }
}
