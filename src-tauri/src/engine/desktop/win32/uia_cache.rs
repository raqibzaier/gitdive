//! Shadow UI Automation (UIA) element cache and direct pattern invocation.
//!
//! Snapshots a window's visible Control View into a deterministic, fingerprinted
//! [`CachedWindowTree`] so agents can address elements by stable `id` within a
//! TTL window without re-walking the tree or guessing pixel coordinates.
//! Direct actions ([`invoke_element`]) run on an isolated MTA worker thread with
//! a bounded timeout and proper COM initialization/teardown.

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::HWND as WinHwnd;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
    IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern, IUIAutomationTreeWalker,
    IUIAutomationValuePattern, UIA_InvokePatternId, UIA_PATTERN_ID,
    UIA_SelectionItemPatternId, UIA_TogglePatternId, UIA_ValuePatternId,
};
use windows::core::BSTR;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowTextLengthW, GetWindowTextW, IsWindow};
use xxhash_rust::xxh3::Xxh3;

/// Default lifetime of a cached window UIA snapshot in milliseconds.
pub const DEFAULT_TTL_MS: u64 = 5_000;

/// Default upper bound on cached elements per snapshot when caller passes `0`.
pub const DEFAULT_MAX_ELEMENTS: usize = 250;

/// Hard ceiling on elements captured in a single snapshot.
const HARD_MAX_ELEMENTS: usize = 1_000;

/// Maximum BFS depth when walking a window's Control View tree.
const MAX_TRAVERSE_DEPTH: usize = 24;

/// Maximum raw UIA nodes visited per snapshot or invoke lookup.
const HARD_NODE_BUDGET: usize = 2_000;

/// Timeout for a snapshot worker thread to avoid hanging on unresponsive windows.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_millis(3_000);

/// Soft deadline checked inside the BFS loop during snapshot capture.
const SNAPSHOT_SOFT_DEADLINE: Duration = Duration::from_millis(2_400);

/// Timeout for an element pattern invocation worker thread.
const INVOKE_TIMEOUT: Duration = Duration::from_millis(3_000);

/// Soft deadline checked inside the BFS loop during element lookup for invocation.
const INVOKE_SOFT_DEADLINE: Duration = Duration::from_millis(2_400);

/// Cached representation of a single UIA element within a window snapshot.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CachedElement {
    /// Deterministic 1-based traversal ID scoped to the snapshot.
    pub id: u32,
    pub name: String,
    pub automation_id: String,
    pub control_type: String,
    /// Physical bounding rectangle `[left, top, right, bottom]`.
    pub rect: [i32; 4],
    pub is_enabled: bool,
    /// Supported UIA control pattern names (e.g. `"invoke"`, `"value"`, `"toggle"`, `"select"`).
    pub patterns: Vec<String>,
}

/// Snapshot of a window's UIA element tree with staleness metadata.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CachedWindowTree {
    pub hwnd: u64,
    pub title: String,
    /// 64-bit XXH3 hash over `hwnd`, `title`, and all cached elements.
    pub fingerprint: u64,
    /// Capture timestamp in milliseconds since Unix epoch.
    pub captured_at_ms: u64,
    pub elements: Vec<CachedElement>,
}

/// Action to execute directly against a cached UIA element via COM patterns.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum InvokeAction {
    Invoke,
    SetValue(String),
    Toggle,
    Select,
}

/// Thread-safe in-memory cache of UIA window snapshots keyed by `HWND`.
pub struct UiaShadowCache {
    entries: Mutex<HashMap<u64, CachedWindowTree>>,
    ttl_ms: u64,
}

impl Default for UiaShadowCache {
    fn default() -> Self {
        Self::new()
    }
}

impl UiaShadowCache {
    pub const DEFAULT_TTL_MS: u64 = DEFAULT_TTL_MS;

    pub fn new() -> Self {
        Self::with_ttl(DEFAULT_TTL_MS)
    }

    pub fn with_ttl(ttl_ms: u64) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            ttl_ms,
        }
    }

    /// Returns a cached snapshot if still fresh, otherwise captures a new one via UIA.
    ///
    /// Does not hold the internal mutex while performing cross-process COM calls.
    pub fn snapshot(
        &self,
        hwnd: u64,
        max_elements: usize,
        force_refresh: bool,
    ) -> Result<CachedWindowTree, String> {
        if hwnd == 0 {
            return Err("invalid hwnd: 0".to_string());
        }
        let limit = if max_elements == 0 {
            DEFAULT_MAX_ELEMENTS
        } else {
            max_elements.min(HARD_MAX_ELEMENTS)
        };

        let now_ms = unix_time_ms();
        let current_title = read_window_title(hwnd).unwrap_or_default();

        if !force_refresh {
            let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get(&hwnd)
                && !self.is_stale(entry, &current_title, now_ms)
            {
                return Ok(entry.clone());
            }
        }

        let tree = capture_window_tree(hwnd, limit, now_ms)?;
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(hwnd, tree.clone());
        Ok(tree)
    }

    /// Returns a clone of the cached snapshot for `hwnd`, if present (without refreshing).
    pub fn get(&self, hwnd: u64) -> Option<CachedWindowTree> {
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(&hwnd).cloned()
    }

    /// Removes and returns the cached snapshot for `hwnd`, if present.
    pub fn invalidate(&self, hwnd: u64) -> Option<CachedWindowTree> {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&hwnd)
    }

    /// Clears all cached window snapshots.
    pub fn clear(&self) {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }

    /// Returns `true` when `entry` has exceeded the TTL, the clock moved backwards,
    /// or the window title changed since capture.
    pub fn is_stale(&self, entry: &CachedWindowTree, current_title: &str, now_ms: u64) -> bool {
        if entry.title != current_title || now_ms < entry.captured_at_ms {
            return true;
        }
        now_ms - entry.captured_at_ms >= self.ttl_ms
    }

    /// Returns the number of cached window entries.
    pub fn len(&self) -> usize {
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.len()
    }

    /// Returns `true` if no window snapshots are cached.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Computes a deterministic 64-bit XXH3 fingerprint over window identity and elements.
pub fn compute_fingerprint(hwnd: u64, title: &str, elements: &[CachedElement]) -> u64 {
    let mut hasher = Xxh3::new();
    hasher.update(&hwnd.to_le_bytes());
    hash_str(&mut hasher, title);
    hasher.update(&(elements.len() as u64).to_le_bytes());

    for el in elements {
        hasher.update(&el.id.to_le_bytes());
        hash_str(&mut hasher, &el.name);
        hash_str(&mut hasher, &el.automation_id);
        hash_str(&mut hasher, &el.control_type);
        for coord in el.rect {
            hasher.update(&coord.to_le_bytes());
        }
        hasher.update(&[u8::from(el.is_enabled)]);
        hasher.update(&(el.patterns.len() as u64).to_le_bytes());
        for p in &el.patterns {
            hash_str(&mut hasher, p);
        }
    }
    hasher.digest()
}

fn hash_str(hasher: &mut Xxh3, s: &str) {
    hasher.update(&(s.len() as u64).to_le_bytes());
    hasher.update(s.as_bytes());
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// RAII guard for COM MTA initialization on a worker thread.
struct ComGuard(bool);

impl ComGuard {
    fn init() -> Result<Self, String> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self(true))
        } else if hr.0 == 0x8001_0106u32 as i32 {
            // RPC_E_CHANGED_MODE: thread already initialized with another apartment model;
            // do not call CoUninitialize because we did not succeed in initializing.
            Ok(Self(false))
        } else {
            Err(format!("CoInitializeEx failed: {:#x}", hr.0))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn create_uia() -> Result<IUIAutomation, String> {
    unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
        .map_err(|e| format!("CoCreateInstance(CUIAutomation) failed: {e}"))
}

fn control_type_label(id: i32) -> &'static str {
    match id {
        50000 => "Button",
        50001 => "Calendar",
        50002 => "CheckBox",
        50003 => "ComboBox",
        50004 => "Edit",
        50005 => "Hyperlink",
        50006 => "Image",
        50007 => "ListItem",
        50008 => "List",
        50009 => "Menu",
        50010 => "MenuBar",
        50011 => "MenuItem",
        50012 => "ProgressBar",
        50013 => "RadioButton",
        50014 => "ScrollBar",
        50015 => "Slider",
        50016 => "Spinner",
        50017 => "StatusBar",
        50018 => "Tab",
        50019 => "TabItem",
        50020 => "Text",
        50021 => "ToolBar",
        50022 => "ToolTip",
        50023 => "Tree",
        50024 => "TreeItem",
        50025 => "Custom",
        50026 => "Group",
        50027 => "Thumb",
        50028 => "DataGrid",
        50029 => "DataItem",
        50030 => "Document",
        50031 => "SplitButton",
        50032 => "Window",
        50033 => "Pane",
        50034 => "Header",
        50035 => "HeaderItem",
        50036 => "Table",
        50037 => "TitleBar",
        50038 => "Separator",
        50039 => "SemanticZoom",
        50040 => "AppBar",
        _ => "Control",
    }
}

fn read_window_title(hwnd: u64) -> Option<String> {
    let raw = hwnd as usize as HWND;
    if raw.is_null() || unsafe { IsWindow(raw) } == 0 {
        return None;
    }
    let len = unsafe { GetWindowTextLengthW(raw) };
    if len <= 0 {
        return Some(String::new());
    }
    let mut buf = vec![0u16; (len as usize) + 1];
    let copied = unsafe { GetWindowTextW(raw, buf.as_mut_ptr(), buf.len() as i32) };
    if copied <= 0 {
        return Some(String::new());
    }
    Some(String::from_utf16_lossy(&buf[..copied as usize]))
}

fn run_on_worker<T, F>(name: &str, timeout: Duration, job: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    let (tx, rx) = mpsc::sync_channel::<Result<T, String>>(1);
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            let outcome = match ComGuard::init() {
                Ok(_com) => job(),
                Err(err) => Err(err),
            };
            let _ = tx.send(outcome);
        })
        .map_err(|e| format!("failed to spawn UIA worker thread: {e}"))?;

    match rx.recv_timeout(timeout) {
        Ok(res) => res,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(format!("UIA operation timed out after {} ms", timeout.as_millis())),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err("UIA worker thread terminated unexpectedly".to_string()),
    }
}

fn probe_patterns(el: &IUIAutomationElement) -> Vec<String> {
    let checks: &[(UIA_PATTERN_ID, &str)] = &[
        (UIA_InvokePatternId, "invoke"),
        (UIA_ValuePatternId, "value"),
        (UIA_TogglePatternId, "toggle"),
        (UIA_SelectionItemPatternId, "select"),
    ];
    let mut patterns = Vec::new();
    for &(pattern_id, label) in checks {
        let supported = match label {
            "invoke" => unsafe {
                el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(pattern_id)
                    .is_ok()
            },
            "value" => unsafe {
                el.GetCurrentPatternAs::<IUIAutomationValuePattern>(pattern_id)
                    .is_ok()
            },
            "toggle" => unsafe {
                el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(pattern_id)
                    .is_ok()
            },
            "select" => unsafe {
                el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(pattern_id)
                    .is_ok()
            },
            _ => false,
        };
        if supported {
            patterns.push(label.to_string());
        }
    }
    patterns
}

fn extract_cached_element(el: &IUIAutomationElement) -> Option<OmittedIdElement> {
    unsafe {
        if el.CurrentIsOffscreen().map(|b| b.as_bool()).unwrap_or(false) {
            return None;
        }
        let rect = el.CurrentBoundingRectangle().ok()?;
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return None;
        }
        let name = el.CurrentName().map(|s| s.to_string()).unwrap_or_default();
        let automation_id = el
            .CurrentAutomationId()
            .map(|s| s.to_string())
            .unwrap_or_default();
        let patterns = probe_patterns(el);
        if name.is_empty() && automation_id.is_empty() && patterns.is_empty() {
            return None;
        }
        let control_type = el
            .CurrentControlType()
            .map(|id| control_type_label(id.0))
            .unwrap_or("Control")
            .to_string();
        let is_enabled = el.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(true);
        Some(OmittedIdElement {
            name,
            automation_id,
            control_type,
            rect: [rect.left, rect.top, rect.right, rect.bottom],
            is_enabled,
            patterns,
        })
    }
}

struct OmittedIdElement {
    name: String,
    automation_id: String,
    control_type: String,
    rect: [i32; 4],
    is_enabled: bool,
    patterns: Vec<String>,
}

fn is_cacheable_element(el: &IUIAutomationElement) -> bool {
    unsafe {
        if el.CurrentIsOffscreen().map(|b| b.as_bool()).unwrap_or(false) {
            return false;
        }
        let Ok(rect) = el.CurrentBoundingRectangle() else {
            return false;
        };
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return false;
        }
        let has_name = el.CurrentName().map(|s| !s.is_empty()).unwrap_or(false);
        let has_aid = el
            .CurrentAutomationId()
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        if has_name || has_aid {
            return true;
        }
        !probe_patterns(el).is_empty()
    }
}

fn enqueue_children(
    walker: &IUIAutomationTreeWalker,
    el: &IUIAutomationElement,
    depth: usize,
    visited: usize,
    node_budget: usize,
    deadline: Instant,
    queue: &mut VecDeque<(IUIAutomationElement, usize)>,
) {
    if depth >= MAX_TRAVERSE_DEPTH || visited + queue.len() >= node_budget {
        return;
    }
    let mut child_opt = unsafe { walker.GetFirstChildElement(el).ok() };
    while let Some(child) = child_opt {
        if visited + queue.len() >= node_budget || Instant::now() >= deadline {
            break;
        }
        let next = unsafe { walker.GetNextSiblingElement(&child).ok() };
        queue.push_back((child, depth + 1));
        child_opt = next;
    }
}

fn capture_window_tree(
    hwnd: u64,
    max_elements: usize,
    captured_at_ms: u64,
) -> Result<CachedWindowTree, String> {
    let title = read_window_title(hwnd)
        .ok_or_else(|| format!("window {hwnd:#x} does not exist"))?;

    let elements = run_on_worker("gitdive-uia-snapshot", SNAPSHOT_TIMEOUT, move || {
        let uia = create_uia()?;
        let root = unsafe { uia.ElementFromHandle(WinHwnd(hwnd as usize as *mut c_void)) }
            .map_err(|e| format!("ElementFromHandle({hwnd:#x}) failed: {e}"))?;
        let walker = unsafe { uia.ControlViewWalker() }
            .map_err(|e| format!("ControlViewWalker failed: {e}"))?;

        let deadline = Instant::now() + SNAPSHOT_SOFT_DEADLINE;
        let mut queue: VecDeque<(IUIAutomationElement, usize)> = VecDeque::new();
        queue.push_back((root, 0));

        let mut visited = 0usize;
        let mut next_id = 1u32;
        let mut out = Vec::new();

        while let Some((el, depth)) = queue.pop_front() {
            if out.len() >= max_elements || visited >= HARD_NODE_BUDGET || Instant::now() >= deadline
            {
                break;
            }
            visited += 1;

            if let Some(raw) = extract_cached_element(&el) {
                out.push(CachedElement {
                    id: next_id,
                    name: raw.name,
                    automation_id: raw.automation_id,
                    control_type: raw.control_type,
                    rect: raw.rect,
                    is_enabled: raw.is_enabled,
                    patterns: raw.patterns,
                });
                next_id = next_id.saturating_add(1);
                if out.len() >= max_elements {
                    break;
                }
            }

            enqueue_children(
                &walker,
                &el,
                depth,
                visited,
                HARD_NODE_BUDGET,
                deadline,
                &mut queue,
            );
        }

        Ok(out)
    })?;

    let fingerprint = compute_fingerprint(hwnd, &title, &elements);
    Ok(CachedWindowTree {
        hwnd,
        title,
        fingerprint,
        captured_at_ms,
        elements,
    })
}

/// Locates `element_id` in `hwnd` using the same deterministic Control View BFS order
/// as [`UiaShadowCache::snapshot`] and executes `action` via its UIA COM pattern.
pub fn invoke_element(
    hwnd: u64,
    element_id: u32,
    action: InvokeAction,
) -> Result<String, String> {
    if hwnd == 0 {
        return Err("invalid hwnd: 0".to_string());
    }
    if element_id == 0 {
        return Err("invalid element_id: 0 (IDs are 1-based)".to_string());
    }
    if read_window_title(hwnd).is_none() {
        return Err(format!("window {hwnd:#x} does not exist"));
    }

    run_on_worker("gitdive-uia-invoke", INVOKE_TIMEOUT, move || {
        let uia = create_uia()?;
        let root = unsafe { uia.ElementFromHandle(WinHwnd(hwnd as usize as *mut c_void)) }
            .map_err(|e| format!("ElementFromHandle({hwnd:#x}) failed: {e}"))?;
        let walker = unsafe { uia.ControlViewWalker() }
            .map_err(|e| format!("ControlViewWalker failed: {e}"))?;

        let deadline = Instant::now() + INVOKE_SOFT_DEADLINE;
        let mut queue: VecDeque<(IUIAutomationElement, usize)> = VecDeque::new();
        queue.push_back((root, 0));

        let mut visited = 0usize;
        let mut current_id = 0u32;

        while let Some((el, depth)) = queue.pop_front() {
            if visited >= HARD_NODE_BUDGET || Instant::now() >= deadline {
                break;
            }
            visited += 1;

            if is_cacheable_element(&el) {
                current_id = current_id.saturating_add(1);
                if current_id == element_id {
                    return execute_action_on_element(&el, element_id, &action);
                }
            }

            enqueue_children(
                &walker,
                &el,
                depth,
                visited,
                HARD_NODE_BUDGET,
                deadline,
                &mut queue,
            );
        }

        Err(format!(
            "element {element_id} not found in window {hwnd:#x} (scanned {visited} nodes, matched {current_id} elements)"
        ))
    })
}

fn execute_action_on_element(
    el: &IUIAutomationElement,
    element_id: u32,
    action: &InvokeAction,
) -> Result<String, String> {
    let is_enabled = unsafe { el.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(true) };
    if !is_enabled {
        return Err(format!("element {element_id} is disabled"));
    }

    match action {
        InvokeAction::Invoke => {
            let pattern = unsafe {
                el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
            }
            .map_err(|e| format!("element {element_id} does not support InvokePattern: {e}"))?;
            unsafe { pattern.Invoke() }
                .map_err(|e| format!("Invoke failed on element {element_id}: {e}"))?;
            Ok(format!("invoked element {element_id}"))
        }
        InvokeAction::SetValue(value) => {
            let pattern = unsafe {
                el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            }
            .map_err(|e| format!("element {element_id} does not support ValuePattern: {e}"))?;
            let bstr = BSTR::from(value.as_str());
            unsafe { pattern.SetValue(&bstr) }
                .map_err(|e| format!("SetValue failed on element {element_id}: {e}"))?;
            Ok(format!("set value on element {element_id}"))
        }
        InvokeAction::Toggle => {
            let pattern = unsafe {
                el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
            }
            .map_err(|e| format!("element {element_id} does not support TogglePattern: {e}"))?;
            unsafe { pattern.Toggle() }
                .map_err(|e| format!("Toggle failed on element {element_id}: {e}"))?;
            Ok(format!("toggled element {element_id}"))
        }
        InvokeAction::Select => {
            let pattern = unsafe {
                el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                    UIA_SelectionItemPatternId,
                )
            }
            .map_err(|e| {
                format!("element {element_id} does not support SelectionItemPattern: {e}")
            })?;
            unsafe { pattern.Select() }
                .map_err(|e| format!("Select failed on element {element_id}: {e}"))?;
            Ok(format!("selected element {element_id}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_elements() -> Vec<CachedElement> {
        vec![
            CachedElement {
                id: 1,
                name: "OK".to_string(),
                automation_id: "btn_ok".to_string(),
                control_type: "Button".to_string(),
                rect: [10, 20, 90, 50],
                is_enabled: true,
                patterns: vec!["invoke".to_string()],
            },
            CachedElement {
                id: 2,
                name: "Search".to_string(),
                automation_id: "txt_search".to_string(),
                control_type: "Edit".to_string(),
                rect: [10, 60, 210, 88],
                is_enabled: true,
                patterns: vec!["value".to_string()],
            },
        ]
    }

    fn sample_tree(hwnd: u64, title: &str, captured_at_ms: u64) -> CachedWindowTree {
        let elements = sample_elements();
        let fingerprint = compute_fingerprint(hwnd, title, &elements);
        CachedWindowTree {
            hwnd,
            title: title.to_string(),
            fingerprint,
            captured_at_ms,
            elements,
        }
    }

    #[test]
    fn staleness_respects_ttl_title_and_clock_skew() {
        let cache = UiaShadowCache::with_ttl(5_000);
        let entry = sample_tree(0x1234, "Editor", 10_000);

        // Fresh inside TTL with matching title
        assert!(!cache.is_stale(&entry, "Editor", 10_000));
        assert!(!cache.is_stale(&entry, "Editor", 14_999));

        // Expired at TTL boundary and beyond
        assert!(cache.is_stale(&entry, "Editor", 15_000));
        assert!(cache.is_stale(&entry, "Editor", 20_000));

        // Title change invalidates even within TTL
        assert!(cache.is_stale(&entry, "Editor - unsaved", 10_500));

        // Clock moving backwards invalidates the entry
        assert!(cache.is_stale(&entry, "Editor", 9_000));
    }

    #[test]
    fn cache_get_and_invalidate() {
        let cache = UiaShadowCache::new();
        assert!(cache.is_empty());
        let entry = sample_tree(42, "Demo", 1_000);
        cache.entries.lock().unwrap().insert(42, entry.clone());

        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get(42), Some(entry.clone()));
        assert_eq!(cache.get(99), None);

        assert_eq!(cache.invalidate(42), Some(entry));
        assert!(cache.is_empty());
        assert_eq!(cache.invalidate(42), None);
    }

    #[test]
    fn fingerprint_is_deterministic_and_sensitive() {
        let elems = sample_elements();
        let fp1 = compute_fingerprint(0xABCD, "Main", &elems);
        let fp2 = compute_fingerprint(0xABCD, "Main", &elems);
        assert_eq!(fp1, fp2);

        // Different hwnd
        assert_ne!(fp1, compute_fingerprint(0xABCE, "Main", &elems));
        // Different title
        assert_ne!(fp1, compute_fingerprint(0xABCD, "Main*", &elems));

        // Different enabled state
        let mut modified = elems.clone();
        modified[0].is_enabled = false;
        assert_ne!(fp1, compute_fingerprint(0xABCD, "Main", &modified));

        // Different pattern
        let mut modified_pat = elems;
        modified_pat[0].patterns.push("toggle".to_string());
        assert_ne!(fp1, compute_fingerprint(0xABCD, "Main", &modified_pat));
    }

    #[test]
    fn json_roundtrip_tree_and_invoke_action() {
        let tree = sample_tree(777, "Settings", 55_000);
        let json = serde_json::to_string(&tree).expect("serialize CachedWindowTree");
        let parsed: CachedWindowTree =
            serde_json::from_str(&json).expect("deserialize CachedWindowTree");
        assert_eq!(tree, parsed);

        let actions = vec![
            InvokeAction::Invoke,
            InvokeAction::SetValue("hello world".to_string()),
            InvokeAction::Toggle,
            InvokeAction::Select,
        ];
        for action in actions {
            let a_json = serde_json::to_string(&action).expect("serialize InvokeAction");
            let a_parsed: InvokeAction =
                serde_json::from_str(&a_json).expect("deserialize InvokeAction");
            assert_eq!(action, a_parsed);
        }
    }

    #[test]
    fn invalid_inputs_fail_fast() {
        let cache = UiaShadowCache::new();
        assert!(cache.snapshot(0, 10, true).is_err());
        assert!(invoke_element(0, 1, InvokeAction::Invoke).is_err());
        assert!(invoke_element(1, 0, InvokeAction::Invoke).is_err());
    }
}
