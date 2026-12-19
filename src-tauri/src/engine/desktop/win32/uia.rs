//! In-process Windows UI Automation (COM) via `windows` crate.
//! Runs all UIA COM calls on a dedicated persistent `gitdive-uia` MTA worker
//! thread locked to `PerMonitorV2` physical pixels, with bounded traversal and
//! automatic worker recovery if a third-party window hangs.

use std::collections::{HashSet, VecDeque};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::POINT;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationTreeWalker, UIA_CONTROLTYPE_ID,
};
use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, GetClassNameW, GetForegroundWindow, GetWindowRect, IsWindowVisible,
};
use windows_sys::core::w;

use super::super::sensor::UiaElementInfo;
use super::gdi::{self, PhysicalPixels};
use super::sensor::monitor_name_at;

const ELEMENT_FROM_POINT_TIMEOUT: Duration = Duration::from_millis(1200);
const LOCATE_TIMEOUT: Duration = Duration::from_millis(3000);
const LOCATE_SOFT_DEADLINE: Duration = Duration::from_millis(2200);
const SHELL_NODE_BUDGET: usize = 800;
const APP_NODE_BUDGET: usize = 450;
const MAX_TRAVERSE_DEPTH: usize = 24;
const MAX_ALL_WINDOWS: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MonitorBounds {
    pub(crate) id: String,
    pub(crate) rect: [i32; 4],
}

#[derive(Clone, Debug)]
struct LocateQuery {
    name: Option<String>,
    control_type: Option<String>,
    automation_id: Option<String>,
    scope: String,
    monitor: Option<String>,
    max_results: usize,
}

enum UiaJob {
    ElementFromPoint {
        x: i32,
        y: i32,
        reply: mpsc::SyncSender<Option<UiaElementInfo>>,
    },
    Locate {
        query: LocateQuery,
        reply: mpsc::SyncSender<Vec<UiaElementInfo>>,
    },
}

struct UiaWorker {
    id: u64,
    tx: mpsc::SyncSender<UiaJob>,
}

static WORKER: Mutex<Option<UiaWorker>> = Mutex::new(None);
static NEXT_WORKER_ID: AtomicU64 = AtomicU64::new(1);

struct ComGuard(bool);

impl ComGuard {
    fn init() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn create_uia() -> Option<IUIAutomation> {
    unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok() }
}

fn spawn_worker() -> Option<UiaWorker> {
    let (tx, rx) = mpsc::sync_channel::<UiaJob>(8);
    let id = NEXT_WORKER_ID.fetch_add(1, Ordering::Relaxed);
    std::thread::Builder::new()
        .name("gitdive-uia".into())
        .spawn(move || worker_loop(rx))
        .ok()?;
    Some(UiaWorker { id, tx })
}

fn get_or_spawn_worker() -> Option<(u64, mpsc::SyncSender<UiaJob>)> {
    let mut guard = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref w) = *guard {
        return Some((w.id, w.tx.clone()));
    }
    let worker = spawn_worker()?;
    let out = (worker.id, worker.tx.clone());
    *guard = Some(worker);
    Some(out)
}

fn drop_worker_if_id(id: u64) {
    let mut guard = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_some_and(|w| w.id == id) {
        *guard = None;
    }
}

fn dispatch_job<T, F>(timeout: Duration, mut build_job: F) -> Option<T>
where
    F: FnMut() -> (UiaJob, mpsc::Receiver<T>),
{
    for _attempt in 0..2 {
        let (worker_id, tx) = get_or_spawn_worker()?;
        let (job, resp_rx) = build_job();
        match tx.try_send(job) {
            Ok(()) => match resp_rx.recv_timeout(timeout) {
                Ok(val) => return Some(val),
                Err(mpsc::RecvTimeoutError::Timeout) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    drop_worker_if_id(worker_id);
                    return None;
                }
            },
            Err(mpsc::TrySendError::Full(_)) | Err(mpsc::TrySendError::Disconnected(_)) => {
                drop_worker_if_id(worker_id);
            }
        }
    }
    None
}

fn worker_loop(rx: mpsc::Receiver<UiaJob>) {
    // Keep PerMonitorV2 physical pixel awareness active for the entire thread lifetime.
    let _pixels = PhysicalPixels::enter();
    let _com = ComGuard::init();
    let mut uia = create_uia();

    while let Ok(job) = rx.recv() {
        if uia.is_none() {
            uia = create_uia();
        }
        match job {
            UiaJob::ElementFromPoint { x, y, reply } => {
                let res = uia
                    .as_ref()
                    .and_then(|u| element_from_point_worker(u, x, y));
                let _ = reply.send(res);
            }
            UiaJob::Locate { query, reply } => {
                let res = uia
                    .as_ref()
                    .map(|u| locate_elements_worker(u, &query))
                    .unwrap_or_default();
                let _ = reply.send(res);
            }
        }
    }
}

pub(crate) fn control_type_label(id: UIA_CONTROLTYPE_ID) -> &'static str {
    match id.0 {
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

pub(crate) fn rect_intersects(a: [i32; 4], b: [i32; 4]) -> bool {
    a[0] < b[2] && a[2] > b[0] && a[1] < b[3] && a[3] > b[1]
}

pub(crate) fn rect_contains_point(r: [i32; 4], x: i32, y: i32) -> bool {
    x >= r[0] && x < r[2] && y >= r[1] && y < r[3]
}

pub(crate) fn element_in_bounds(
    el_rect: [i32; 4],
    cx: i32,
    cy: i32,
    monitors: &[MonitorBounds],
    target_monitor: Option<&str>,
    fallback_workspace: Option<[i32; 4]>,
) -> bool {
    if el_rect[2] <= el_rect[0] || el_rect[3] <= el_rect[1] {
        return false;
    }
    if let Some(mon_id) = target_monitor {
        if let Some(m) = monitors.iter().find(|m| m.id.eq_ignore_ascii_case(mon_id)) {
            return rect_intersects(el_rect, m.rect) && rect_contains_point(m.rect, cx, cy);
        }
        return false;
    }
    if !monitors.is_empty() {
        return monitors.iter().any(|m| rect_intersects(el_rect, m.rect))
            && monitors.iter().any(|m| rect_contains_point(m.rect, cx, cy));
    }
    if let Some(ws) = fallback_workspace {
        return rect_intersects(el_rect, ws) && rect_contains_point(ws, cx, cy);
    }
    true
}

fn enumerate_monitors() -> Vec<MonitorBounds> {
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> i32 {
        unsafe { &mut *(data as *mut Vec<HMONITOR>) }.push(monitor);
        1
    }

    let mut handles: Vec<HMONITOR> = Vec::new();
    let ok = unsafe {
        EnumDisplayMonitors(
            null_mut(),
            null(),
            Some(collect),
            (&raw mut handles) as LPARAM,
        )
    };
    if ok == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(handles.len());
    for hmon in handles {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(hmon, (&raw mut info).cast()) } == 0 {
            continue;
        }
        let device = info
            .szDevice
            .split(|&ch| ch == 0)
            .next()
            .unwrap_or_default();
        let r = info.monitorInfo.rcMonitor;
        out.push(MonitorBounds {
            id: String::from_utf16_lossy(device),
            rect: [r.left, r.top, r.right, r.bottom],
        });
    }
    out
}

fn workspace_bounds_rect() -> Option<[i32; 4]> {
    let ws = gdi::workspace().ok()?;
    let right = ws.x.saturating_add(i32::try_from(ws.width).ok()?);
    let bottom = ws.y.saturating_add(i32::try_from(ws.height).ok()?);
    Some([ws.x, ws.y, right, bottom])
}

fn extract_info(
    el: &IUIAutomationElement,
    monitors: &[MonitorBounds],
    target_monitor: Option<&str>,
    fallback_workspace: Option<[i32; 4]>,
    enforce_bounds: bool,
) -> Option<UiaElementInfo> {
    unsafe {
        if el.CurrentIsOffscreen().map(|b| b.as_bool()).unwrap_or(false) {
            return None;
        }
        let rect = el.CurrentBoundingRectangle().ok()?;
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        if w <= 0 || h <= 0 {
            return None;
        }
        let el_rect = [rect.left, rect.top, rect.right, rect.bottom];
        let cx = rect.left + w / 2;
        let cy = rect.top + h / 2;
        if enforce_bounds
            && !element_in_bounds(
                el_rect,
                cx,
                cy,
                monitors,
                target_monitor,
                fallback_workspace,
            )
        {
            return None;
        }

        let name = el.CurrentName().map(|s| s.to_string()).unwrap_or_default();
        let automation_id = el
            .CurrentAutomationId()
            .map(|s| s.to_string())
            .unwrap_or_default();
        let ctype = el
            .CurrentControlType()
            .map(control_type_label)
            .unwrap_or("Control")
            .to_string();
        let is_enabled = el.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(true);
        let has_keyboard_focus = el
            .CurrentHasKeyboardFocus()
            .map(|b| b.as_bool())
            .unwrap_or(false);
        let mon = monitors
            .iter()
            .find(|m| rect_contains_point(m.rect, cx, cy))
            .map(|m| m.id.clone())
            .unwrap_or_else(|| monitor_name_at(cx, cy));
        Some(UiaElementInfo {
            name,
            control_type: ctype,
            automation_id,
            rect: el_rect,
            center: [cx, cy],
            is_enabled,
            has_keyboard_focus,
            monitor: (!mon.is_empty()).then_some(mon),
        })
    }
}

fn element_from_point_worker(uia: &IUIAutomation, x: i32, y: i32) -> Option<UiaElementInfo> {
    let el = unsafe { uia.ElementFromPoint(POINT { x, y }).ok()? };
    extract_info(&el, &[], None, None, false)
}

pub(crate) fn is_taskbar_class(class: &str) -> bool {
    class == "Shell_TrayWnd" || class == "Shell_SecondaryTrayWnd"
}

pub(crate) fn is_desktop_host_class(class: &str) -> bool {
    class == "Progman" || class == "WorkerW"
}

fn window_class(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if len > 0 {
        String::from_utf16_lossy(&buf[..len as usize])
    } else {
        String::new()
    }
}

fn window_rect(hwnd: HWND) -> Option<[i32; 4]> {
    let mut r = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut r) } == 0 {
        return None;
    }
    if r.right <= r.left || r.bottom <= r.top {
        return None;
    }
    Some([r.left, r.top, r.right, r.bottom])
}

fn is_dwm_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        )
    };
    hr == 0 && cloaked != 0
}

fn enum_top_level_windows() -> Vec<HWND> {
    unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> i32 {
        unsafe { &mut *(lparam as *mut Vec<HWND>) }.push(hwnd);
        1
    }

    let mut hwnds: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect), (&raw mut hwnds) as LPARAM);
    }
    hwnds
}

fn find_desktop_view_in_host(host: HWND) -> Option<HWND> {
    unsafe {
        let mut def_view = FindWindowExW(host, null_mut(), w!("SHELLDLL_DefView"), null());
        if def_view.is_null() {
            // Fallback for hierarchies where WorkerW is nested under Progman.
            let mut child_worker = FindWindowExW(host, null_mut(), w!("WorkerW"), null());
            while !child_worker.is_null() {
                def_view = FindWindowExW(child_worker, null_mut(), w!("SHELLDLL_DefView"), null());
                if !def_view.is_null() {
                    break;
                }
                child_worker = FindWindowExW(host, child_worker, w!("WorkerW"), null());
            }
        }
        if def_view.is_null() || IsWindowVisible(def_view) == 0 {
            return None;
        }
        let list_view = FindWindowExW(def_view, null_mut(), w!("SysListView32"), null());
        Some(if !list_view.is_null() {
            list_view
        } else {
            def_view
        })
    }
}

fn window_intersects_scope_bounds(
    hwnd: HWND,
    monitors: &[MonitorBounds],
    target_rect: Option<[i32; 4]>,
) -> bool {
    let Some(wr) = window_rect(hwnd) else {
        return false;
    };
    if let Some(tr) = target_rect {
        return rect_intersects(wr, tr);
    }
    if !monitors.is_empty() {
        return monitors.iter().any(|m| rect_intersects(wr, m.rect));
    }
    true
}

struct WindowCandidate {
    hwnd: HWND,
    node_budget: usize,
}

fn collect_scope_candidates(
    scope: &str,
    monitors: &[MonitorBounds],
    target_monitor: Option<&str>,
) -> Vec<WindowCandidate> {
    let target_rect = if let Some(mon_id) = target_monitor {
        let Some(m) = monitors.iter().find(|m| m.id.eq_ignore_ascii_case(mon_id)) else {
            return Vec::new();
        };
        Some(m.rect)
    } else {
        None
    };

    match scope {
        "taskbar" => {
            let top = enum_top_level_windows();
            let mut out = Vec::new();
            for hwnd in top {
                if unsafe { IsWindowVisible(hwnd) } == 0 {
                    continue;
                }
                let class = window_class(hwnd);
                if is_taskbar_class(&class)
                    && window_intersects_scope_bounds(hwnd, monitors, target_rect)
                {
                    out.push(WindowCandidate {
                        hwnd,
                        node_budget: SHELL_NODE_BUDGET,
                    });
                }
            }
            out
        }
        "desktop" => {
            let top = enum_top_level_windows();
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for hwnd in top {
                let class = window_class(hwnd);
                if is_desktop_host_class(&class) {
                    if let Some(view) = find_desktop_view_in_host(hwnd) {
                        if seen.insert(view as usize)
                            && window_intersects_scope_bounds(view, monitors, target_rect)
                        {
                            out.push(WindowCandidate {
                                hwnd: view,
                                node_budget: SHELL_NODE_BUDGET,
                            });
                        }
                    }
                }
            }
            out
        }
        "all" => {
            let top = enum_top_level_windows();
            let fg = unsafe { GetForegroundWindow() };
            let mut taskbars = Vec::new();
            let mut desktops = Vec::new();
            let mut apps = Vec::new();
            let mut seen = HashSet::new();

            if !fg.is_null()
                && unsafe { IsWindowVisible(fg) } != 0
                && !is_dwm_cloaked(fg)
                && window_intersects_scope_bounds(fg, monitors, target_rect)
            {
                let fg_class = window_class(fg);
                if !is_desktop_host_class(&fg_class) && seen.insert(fg as usize) {
                    let budget = if is_taskbar_class(&fg_class) {
                        SHELL_NODE_BUDGET
                    } else {
                        APP_NODE_BUDGET
                    };
                    apps.push(WindowCandidate {
                        hwnd: fg,
                        node_budget: budget,
                    });
                }
            }

            let mut other_apps = Vec::new();
            for hwnd in top {
                let class = window_class(hwnd);
                if is_taskbar_class(&class) {
                    if unsafe { IsWindowVisible(hwnd) } != 0
                        && window_intersects_scope_bounds(hwnd, monitors, target_rect)
                        && seen.insert(hwnd as usize)
                    {
                        taskbars.push(WindowCandidate {
                            hwnd,
                            node_budget: SHELL_NODE_BUDGET,
                        });
                    }
                    continue;
                }
                if is_desktop_host_class(&class) {
                    if let Some(view) = find_desktop_view_in_host(hwnd) {
                        if window_intersects_scope_bounds(view, monitors, target_rect)
                            && seen.insert(view as usize)
                        {
                            desktops.push(WindowCandidate {
                                hwnd: view,
                                node_budget: SHELL_NODE_BUDGET,
                            });
                        }
                    }
                    continue;
                }
                if unsafe { IsWindowVisible(hwnd) } == 0 || is_dwm_cloaked(hwnd) {
                    continue;
                }
                let Some(wr) = window_rect(hwnd) else {
                    continue;
                };
                if wr[2] - wr[0] <= 1 || wr[3] - wr[1] <= 1 {
                    continue;
                }
                if !window_intersects_scope_bounds(hwnd, monitors, target_rect) {
                    continue;
                }
                if seen.insert(hwnd as usize) {
                    other_apps.push(WindowCandidate {
                        hwnd,
                        node_budget: APP_NODE_BUDGET,
                    });
                }
            }

            // Order: foreground app -> taskbars -> desktop views -> other visible windows.
            // Ensures taskbar & desktop icons are never starved behind background windows.
            let mut combined = Vec::new();
            combined.extend(apps);
            combined.extend(taskbars);
            combined.extend(desktops);
            let remaining = MAX_ALL_WINDOWS.saturating_sub(combined.len());
            combined.extend(other_apps.into_iter().take(remaining));
            combined
        }
        _ => {
            // "active"
            let fg = unsafe { GetForegroundWindow() };
            if fg.is_null() {
                Vec::new()
            } else {
                vec![WindowCandidate {
                    hwnd: fg,
                    node_budget: SHELL_NODE_BUDGET,
                }]
            }
        }
    }
}

struct LocateFilter {
    name_q: Option<String>,
    type_q: Option<String>,
    aid_q: Option<String>,
}

impl LocateFilter {
    fn matches(&self, info: &UiaElementInfo) -> bool {
        if info.name.is_empty() && info.automation_id.is_empty() {
            return false;
        }
        if let Some(ref nq) = self.name_q {
            if !info.name.to_lowercase().contains(nq) {
                return false;
            }
        }
        if let Some(ref tq) = self.type_q {
            if info.control_type.to_lowercase() != *tq {
                return false;
            }
        }
        if let Some(ref aq) = self.aid_q {
            if !info.automation_id.to_lowercase().contains(aq) {
                return false;
            }
        }
        true
    }
}

#[allow(clippy::too_many_arguments)]
fn traverse_bounded(
    walker: &IUIAutomationTreeWalker,
    root: &IUIAutomationElement,
    filter: &LocateFilter,
    monitors: &[MonitorBounds],
    target_monitor: Option<&str>,
    fallback_workspace: Option<[i32; 4]>,
    node_budget: usize,
    deadline: Instant,
    results: &mut Vec<UiaElementInfo>,
    limit: usize,
) {
    let mut queue: VecDeque<(IUIAutomationElement, usize)> = VecDeque::new();
    queue.push_back((root.clone(), 0));
    let mut visited = 0usize;

    while let Some((el, depth)) = queue.pop_front() {
        if results.len() >= limit || visited >= node_budget || Instant::now() >= deadline {
            break;
        }
        visited += 1;

        if let Some(info) = extract_info(
            &el,
            monitors,
            target_monitor,
            fallback_workspace,
            true,
        ) {
            if filter.matches(&info) {
                results.push(info);
                if results.len() >= limit {
                    break;
                }
            }
        }

        if depth < MAX_TRAVERSE_DEPTH && visited + queue.len() < node_budget {
            let mut child_opt = unsafe { walker.GetFirstChildElement(&el).ok() };
            while let Some(child) = child_opt {
                if visited + queue.len() >= node_budget || Instant::now() >= deadline {
                    break;
                }
                let next = unsafe { walker.GetNextSiblingElement(&child).ok() };
                queue.push_back((child, depth + 1));
                child_opt = next;
            }
        }
    }
}

fn locate_elements_worker(uia: &IUIAutomation, query: &LocateQuery) -> Vec<UiaElementInfo> {
    let monitors = enumerate_monitors();
    let fallback_workspace = workspace_bounds_rect();
    let limit = query.max_results.clamp(1, 60);
    let target_monitor = query.monitor.as_deref();

    if let Some(mon_id) = target_monitor {
        if !monitors.is_empty() && !monitors.iter().any(|m| m.id.eq_ignore_ascii_case(mon_id)) {
            return Vec::new();
        }
    }

    let filter = LocateFilter {
        name_q: query.name.as_deref().map(|s| s.to_lowercase()),
        type_q: query.control_type.as_deref().map(|s| s.to_lowercase()),
        aid_q: query.automation_id.as_deref().map(|s| s.to_lowercase()),
    };

    let Ok(walker) = (unsafe { uia.ControlViewWalker() }) else {
        return Vec::new();
    };

    let deadline = Instant::now() + LOCATE_SOFT_DEADLINE;
    let candidates = collect_scope_candidates(&query.scope, &monitors, target_monitor);
    let mut results = Vec::new();

    if candidates.is_empty() && !matches!(query.scope.as_str(), "taskbar" | "desktop" | "all") {
        // Fallback for "active" when GetForegroundWindow() is null.
        if let Ok(focused) = unsafe { uia.GetFocusedElement() } {
            traverse_bounded(
                &walker,
                &focused,
                &filter,
                &monitors,
                target_monitor,
                fallback_workspace,
                SHELL_NODE_BUDGET,
                deadline,
                &mut results,
                limit,
            );
        }
        return results;
    }

    for cand in candidates {
        if results.len() >= limit || Instant::now() >= deadline {
            break;
        }
        let Ok(el) = (unsafe { uia.ElementFromHandle(windows::Win32::Foundation::HWND(cand.hwnd)) })
        else {
            continue;
        };
        traverse_bounded(
            &walker,
            &el,
            &filter,
            &monitors,
            target_monitor,
            fallback_workspace,
            cand.node_budget,
            deadline,
            &mut results,
            limit,
        );
    }

    results
}

pub(crate) fn element_from_point(x: i32, y: i32) -> Option<UiaElementInfo> {
    dispatch_job(ELEMENT_FROM_POINT_TIMEOUT, || {
        let (reply, rx) = mpsc::sync_channel(1);
        (UiaJob::ElementFromPoint { x, y, reply }, rx)
    })
    .flatten()
}

pub(crate) fn locate_elements(
    name: Option<&str>,
    control_type: Option<&str>,
    automation_id: Option<&str>,
    scope: &str,
    max_results: usize,
) -> Vec<UiaElementInfo> {
    locate_elements_in_monitor(name, control_type, automation_id, scope, None, max_results)
}

pub(crate) fn locate_elements_in_monitor(
    name: Option<&str>,
    control_type: Option<&str>,
    automation_id: Option<&str>,
    scope: &str,
    monitor: Option<&str>,
    max_results: usize,
) -> Vec<UiaElementInfo> {
    let query = LocateQuery {
        name: name.map(str::to_owned),
        control_type: control_type.map(str::to_owned),
        automation_id: automation_id.map(str::to_owned),
        scope: scope.to_owned(),
        monitor: monitor.map(str::to_owned),
        max_results,
    };
    dispatch_job(LOCATE_TIMEOUT, || {
        let (reply, rx) = mpsc::sync_channel(1);
        (
            UiaJob::Locate {
                query: query.clone(),
                reply,
            },
            rx,
        )
    })
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_monitors() -> Vec<MonitorBounds> {
        vec![
            MonitorBounds {
                id: "\\\\.\\DISPLAY1".into(),
                rect: [0, 0, 1920, 1080],
            },
            MonitorBounds {
                id: "\\\\.\\DISPLAY2".into(),
                rect: [1080, -2160, 5176, 0],
            },
        ]
    }

    #[test]
    fn control_type_label_covers_all_standard_ids_50000_to_50040() {
        let mut labels = HashSet::new();
        for id in 50000..=50040 {
            let label = control_type_label(UIA_CONTROLTYPE_ID(id));
            assert_ne!(label, "Control", "missing mapping for {id}");
            assert!(
                labels.insert(label),
                "duplicate label {label} at control type {id}"
            );
        }
        assert_eq!(labels.len(), 41);
        assert_eq!(control_type_label(UIA_CONTROLTYPE_ID(49999)), "Control");
        assert_eq!(control_type_label(UIA_CONTROLTYPE_ID(50041)), "Control");
    }

    #[test]
    fn element_in_bounds_filters_offscreen_dead_zones_and_other_monitors() {
        let monitors = sample_monitors();

        // Start button on DISPLAY1
        assert!(element_in_bounds(
            [412, 1020, 468, 1080],
            440,
            1050,
            &monitors,
            None,
            None,
        ));
        assert!(element_in_bounds(
            [412, 1020, 468, 1080],
            440,
            1050,
            &monitors,
            Some("\\\\.\\DISPLAY1"),
            None,
        ));
        assert!(!element_in_bounds(
            [412, 1020, 468, 1080],
            440,
            1050,
            &monitors,
            Some("\\\\.\\DISPLAY2"),
            None,
        ));

        // Element on DISPLAY2 (negative Y)
        assert!(element_in_bounds(
            [3100, -1100, 3156, -1060],
            3128,
            -1080,
            &monitors,
            Some("\\\\.\\DISPLAY2"),
            None,
        ));
        assert!(!element_in_bounds(
            [3100, -1100, 3156, -1060],
            3128,
            -1080,
            &monitors,
            Some("\\\\.\\DISPLAY1"),
            None,
        ));

        // Scrolled-offscreen node above DISPLAY2 (y = -3855)
        assert!(!element_in_bounds(
            [2600, -3900, 2778, -3810],
            2689,
            -3855,
            &monitors,
            None,
            None,
        ));
        assert!(!element_in_bounds(
            [2600, -3900, 2778, -3810],
            2689,
            -3855,
            &monitors,
            Some("\\\\.\\DISPLAY2"),
            None,
        ));

        // L-shaped dead zone (x=500, y=-500) outside both monitors
        assert!(!element_in_bounds(
            [400, -600, 600, -400],
            500,
            -500,
            &monitors,
            None,
            None,
        ));

        // Degenerate zero-width / negative-height rects
        assert!(!element_in_bounds(
            [100, 100, 100, 120],
            100,
            110,
            &monitors,
            None,
            None,
        ));
        assert!(!element_in_bounds(
            [100, 100, 120, 90],
            110,
            95,
            &monitors,
            None,
            None,
        ));
    }

    #[test]
    fn shell_class_helpers_match_primary_secondary_and_win11_hosts() {
        assert!(is_taskbar_class("Shell_TrayWnd"));
        assert!(is_taskbar_class("Shell_SecondaryTrayWnd"));
        assert!(!is_taskbar_class("Progman"));

        assert!(is_desktop_host_class("Progman"));
        assert!(is_desktop_host_class("WorkerW"));
        assert!(!is_desktop_host_class("Shell_TrayWnd"));
    }

    #[test]
    fn worker_thread_handles_unknown_monitor_cleanly() {
        let out = locate_elements_in_monitor(
            Some("Start"),
            None,
            None,
            "all",
            Some("\\\\.\\DISPLAY_DOES_NOT_EXIST"),
            10,
        );
        assert!(out.is_empty());
    }
}
