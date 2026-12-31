//! Persistent Workflow Memory / App Map storage for GitDive desktop automation.
//!
//! Stores learned UI workflows as versioned JSON documents under
//! `%LOCALAPPDATA%\GitDive\workflows` (or a caller-supplied directory). All writes
//! are atomic (temp file in the target directory + `fs::rename`) and workflow IDs
//! are strictly validated to prevent path traversal.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// Maximum allowed length (in bytes/ASCII chars) for a workflow ID.
const MAX_ID_LEN: usize = 128;

/// Windows reserved device names that cannot be used as file stems.
const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Errors returned by [`WorkflowStore`] operations.
#[derive(Debug, Error)]
pub enum WorkflowError {
    #[error("invalid workflow id '{id}': {reason}")]
    InvalidId { id: String, reason: String },

    #[error("workflow not found: '{id}'")]
    NotFound { id: String },

    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("JSON error at {path}: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
}

/// A single replayable step inside a [`Workflow`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowStep {
    /// Action kind (e.g. `"invoke"`, `"click"`, `"set_value"`, `"key"`, `"batch"`).
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_type: Option<String>,
    /// Bounding rectangle `[left, top, right, bottom]` used when UIA lookup misses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_rect: Option<[i32; 4]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_window: Option<String>,
}

/// Persistent representation of a recorded desktop automation workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workflow {
    pub id: String,
    pub name: String,
    pub app_exe: String,
    pub window_title: String,
    pub version: u32,
    pub steps: Vec<WorkflowStep>,
    pub success_count: u64,
    pub failure_count: u64,
    pub updated_at_ms: u64,
}

/// File-backed store managing `<id>.json` workflow records in a single directory.
#[derive(Debug, Clone)]
pub struct WorkflowStore {
    dir: PathBuf,
}

/// Returns the default workflow store directory: `%LOCALAPPDATA%\GitDive\workflows`,
/// falling back to `XDG_DATA_HOME`, then the system temp directory.
pub fn default_store_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_DATA_HOME").map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir);
    base.join("GitDive").join("workflows")
}

/// Returns the current wall-clock time as Unix epoch milliseconds.
pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Converts an arbitrary human-readable label (such as a workflow `name`) into a
/// safe, path-traversal-free workflow ID containing only `[a-z0-9_-]`.
///
/// Falls back to a deterministic 16-hex-char xxh3 hash when the input yields no
/// ASCII alphanumeric characters (e.g., empty or non-ASCII-only strings).
pub fn sanitize_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_ID_LEN));
    let mut prev_sep = false;

    for ch in raw.chars() {
        if out.len() >= MAX_ID_LEN {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if (ch == '-' || ch == '_' || ch.is_whitespace()) && !out.is_empty() && !prev_sep {
            out.push(if ch == '_' { '_' } else { '-' });
            prev_sep = true;
        }
    }

    while out.ends_with(['-', '_']) {
        out.pop();
    }

    if out.is_empty() || is_windows_reserved(&out) {
        let hash = xxhash_rust::xxh3::xxh3_64(raw.as_bytes());
        return format!("wf-{hash:016x}");
    }

    out
}

fn is_windows_reserved(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    WINDOWS_RESERVED_NAMES.contains(&upper.as_str())
}

fn validate_id(id: &str) -> Result<(), WorkflowError> {
    if id.is_empty() {
        return Err(WorkflowError::InvalidId {
            id: id.to_string(),
            reason: "must not be empty".to_string(),
        });
    }
    if id.len() > MAX_ID_LEN {
        return Err(WorkflowError::InvalidId {
            id: id.to_string(),
            reason: format!("exceeds maximum length of {MAX_ID_LEN} bytes"),
        });
    }
    if id.contains("..") {
        return Err(WorkflowError::InvalidId {
            id: id.to_string(),
            reason: "must not contain '..'".to_string(),
        });
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(WorkflowError::InvalidId {
            id: id.to_string(),
            reason: "only ASCII letters, digits, '-' and '_' are allowed".to_string(),
        });
    }
    if is_windows_reserved(id) {
        return Err(WorkflowError::InvalidId {
            id: id.to_string(),
            reason: "matches a reserved Windows device name".to_string(),
        });
    }
    Ok(())
}

impl WorkflowStore {
    /// Creates a store rooted at `dir`. The directory is created lazily on write.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Creates a store rooted at [`default_store_dir()`].
    pub fn open_default() -> Self {
        Self::new(default_store_dir())
    }

    /// Returns the directory managed by this store.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Resolves and validates `<dir>/<id>.json`, refusing any path that escapes `self.dir`.
    fn workflow_path(&self, id: &str) -> Result<PathBuf, WorkflowError> {
        validate_id(id)?;
        let path = self.dir.join(format!("{id}.json"));
        if path.parent() != Some(self.dir.as_path()) {
            return Err(WorkflowError::InvalidId {
                id: id.to_string(),
                reason: "resolved path escapes store directory".to_string(),
            });
        }
        Ok(path)
    }

    /// Atomically saves `wf` to `<dir>/<wf.id>.json` by writing a sibling temp file
    /// and renaming it into place.
    pub fn save(&self, wf: &Workflow) -> Result<PathBuf, WorkflowError> {
        let target = self.workflow_path(&wf.id)?;

        fs::create_dir_all(&self.dir).map_err(|source| WorkflowError::Io {
            path: self.dir.clone(),
            source,
        })?;

        let payload = serde_json::to_vec_pretty(wf).map_err(|source| WorkflowError::Json {
            path: target.clone(),
            source,
        })?;

        // Write into a unique hidden sibling file so rename stays on the same volume.
        let tmp_name = format!(".{}.{}-{}.tmp", wf.id, std::process::id(), Uuid::new_v4());
        let tmp_path = self.dir.join(tmp_name);

        let write_result = (|| -> io::Result<()> {
            let mut file = File::create(&tmp_path)?;
            file.write_all(&payload)?;
            file.sync_all()?;
            Ok(())
        })();

        if let Err(source) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(WorkflowError::Io {
                path: tmp_path,
                source,
            });
        }

        if let Err(source) = fs::rename(&tmp_path, &target) {
            let _ = fs::remove_file(&tmp_path);
            return Err(WorkflowError::Io {
                path: target,
                source,
            });
        }

        Ok(target)
    }

    /// Loads a workflow by ID from `<dir>/<id>.json`.
    pub fn load(&self, id: &str) -> Result<Workflow, WorkflowError> {
        let path = self.workflow_path(id)?;
        let bytes = fs::read(&path).map_err(|source| {
            if source.kind() == io::ErrorKind::NotFound {
                WorkflowError::NotFound { id: id.to_string() }
            } else {
                WorkflowError::Io {
                    path: path.clone(),
                    source,
                }
            }
        })?;
        serde_json::from_slice(&bytes).map_err(|source| WorkflowError::Json { path, source })
    }

    /// Lists all workflows stored in this directory, sorted by `updated_at_ms` descending
    /// then `id` ascending. Returns an empty `Vec` if the directory does not exist yet.
    pub fn list(&self) -> Result<Vec<Workflow>, WorkflowError> {
        if !self.dir.exists() {
            return Ok(Vec::new());
        }

        let entries = fs::read_dir(&self.dir).map_err(|source| WorkflowError::Io {
            path: self.dir.clone(),
            source,
        })?;

        let mut workflows = Vec::new();
        for entry_res in entries {
            let entry = entry_res.map_err(|source| WorkflowError::Io {
                path: self.dir.clone(),
                source,
            })?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if file_name.starts_with('.') || !file_name.ends_with(".json") {
                continue;
            }

            let bytes = fs::read(&path).map_err(|source| WorkflowError::Io {
                path: path.clone(),
                source,
            })?;
            let wf: Workflow =
                serde_json::from_slice(&bytes).map_err(|source| WorkflowError::Json {
                    path: path.clone(),
                    source,
                })?;
            workflows.push(wf);
        }

        workflows.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.id.cmp(&b.id))
        });

        Ok(workflows)
    }

    /// Deletes `<dir>/<id>.json`. Returns [`WorkflowError::NotFound`] if it does not exist.
    pub fn delete(&self, id: &str) -> Result<(), WorkflowError> {
        let path = self.workflow_path(id)?;
        fs::remove_file(&path).map_err(|source| {
            if source.kind() == io::ErrorKind::NotFound {
                WorkflowError::NotFound { id: id.to_string() }
            } else {
                WorkflowError::Io { path, source }
            }
        })
    }

    /// Loads `id`, increments `success_count` (when `ok` is `true`) or `failure_count`,
    /// refreshes `updated_at_ms`, and atomically saves the updated record.
    pub fn record_outcome(&self, id: &str, ok: bool) -> Result<Workflow, WorkflowError> {
        let mut wf = self.load(id)?;
        if ok {
            wf.success_count = wf.success_count.saturating_add(1);
        } else {
            wf.failure_count = wf.failure_count.saturating_add(1);
        }
        wf.updated_at_ms = now_epoch_ms();
        self.save(&wf)?;
        Ok(wf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "gitdive-workflow-test-{label}-{}",
                Uuid::new_v4()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn sample_workflow(id: &str, name: &str, updated_at_ms: u64) -> Workflow {
        Workflow {
            id: id.to_string(),
            name: name.to_string(),
            app_exe: "notepad.exe".to_string(),
            window_title: "Untitled - Notepad".to_string(),
            version: 1,
            steps: vec![
                WorkflowStep {
                    kind: "invoke".to_string(),
                    target_name: Some("File".to_string()),
                    automation_id: Some("menuFile".to_string()),
                    control_type: Some("MenuItem".to_string()),
                    fallback_rect: Some([10, 20, 60, 40]),
                    value: None,
                    expect_window: Some("Notepad".to_string()),
                },
                WorkflowStep {
                    kind: "set_value".to_string(),
                    target_name: Some("Editor".to_string()),
                    automation_id: None,
                    control_type: Some("Document".to_string()),
                    fallback_rect: None,
                    value: Some("hello world".to_string()),
                    expect_window: None,
                },
            ],
            success_count: 0,
            failure_count: 0,
            updated_at_ms,
        }
    }

    #[test]
    fn save_load_list_delete_round_trip() {
        let tmp = TempDir::new("roundtrip");
        let store = WorkflowStore::new(&tmp.path);

        assert!(store.list().unwrap().is_empty());

        let wf_old = sample_workflow("notepad-open", "Open File", 1_000);
        let wf_new = sample_workflow("notepad-save", "Save File", 2_000);

        let saved_path = store.save(&wf_old).unwrap();
        assert_eq!(saved_path, tmp.path.join("notepad-open.json"));
        store.save(&wf_new).unwrap();

        let loaded = store.load("notepad-open").unwrap();
        assert_eq!(loaded, wf_old);

        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, "notepad-save");
        assert_eq!(listed[1].id, "notepad-open");

        store.delete("notepad-open").unwrap();
        assert!(matches!(
            store.load("notepad-open"),
            Err(WorkflowError::NotFound { .. })
        ));
        assert!(matches!(
            store.delete("notepad-open"),
            Err(WorkflowError::NotFound { .. })
        ));
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[test]
    fn rejects_path_traversal_and_invalid_ids() {
        let tmp = TempDir::new("traversal");
        let store = WorkflowStore::new(&tmp.path);

        let bad_ids = [
            "",
            ".",
            "..",
            "../escape",
            "..\\escape",
            "sub/dir",
            "sub\\dir",
            "a..b",
            "C:foo",
            "foo.json",
            "has space",
            "bad\0id",
            "CON",
            "nul",
        ];

        for bad in bad_ids {
            let wf = sample_workflow(bad, "Bad", 100);
            assert!(
                matches!(store.save(&wf), Err(WorkflowError::InvalidId { .. })),
                "expected InvalidId on save for {bad:?}"
            );
            assert!(
                matches!(store.load(bad), Err(WorkflowError::InvalidId { .. })),
                "expected InvalidId on load for {bad:?}"
            );
            assert!(
                matches!(store.delete(bad), Err(WorkflowError::InvalidId { .. })),
                "expected InvalidId on delete for {bad:?}"
            );
            assert!(
                matches!(
                    store.record_outcome(bad, true),
                    Err(WorkflowError::InvalidId { .. })
                ),
                "expected InvalidId on record_outcome for {bad:?}"
            );
        }

        let too_long = "a".repeat(MAX_ID_LEN + 1);
        assert!(matches!(
            store.load(&too_long),
            Err(WorkflowError::InvalidId { .. })
        ));

        // Nothing should have been written to disk.
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn atomic_overwrite_replaces_content_without_leftover_tmp() {
        let tmp = TempDir::new("overwrite");
        let store = WorkflowStore::new(&tmp.path);

        let v1 = sample_workflow("export-flow", "Export v1", 100);
        store.save(&v1).unwrap();

        let mut v2 = v1.clone();
        v2.name = "Export v2".to_string();
        v2.version = 2;
        v2.updated_at_ms = 200;
        store.save(&v2).unwrap();

        let loaded = store.load("export-flow").unwrap();
        assert_eq!(loaded, v2);

        let leftover_tmp: Vec<_> = fs::read_dir(&tmp.path)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover_tmp.is_empty(), "found leftover temp files: {leftover_tmp:?}");
    }

    #[test]
    fn record_outcome_updates_counters_and_timestamp() {
        let tmp = TempDir::new("outcomes");
        let store = WorkflowStore::new(&tmp.path);

        let wf = sample_workflow("build-flow", "Build", 1);
        store.save(&wf).unwrap();

        let after_ok = store.record_outcome("build-flow", true).unwrap();
        assert_eq!(after_ok.success_count, 1);
        assert_eq!(after_ok.failure_count, 0);
        assert!(after_ok.updated_at_ms >= wf.updated_at_ms);

        let after_fail = store.record_outcome("build-flow", false).unwrap();
        assert_eq!(after_fail.success_count, 1);
        assert_eq!(after_fail.failure_count, 1);

        let persisted = store.load("build-flow").unwrap();
        assert_eq!(persisted, after_fail);
        assert!(matches!(
            store.record_outcome("missing-flow", true),
            Err(WorkflowError::NotFound { .. })
        ));
    }

    #[test]
    fn list_handles_nonexistent_dir_and_ignores_temp_files() {
        let base = std::env::temp_dir().join(format!("gitdive-workflow-missing-{}", Uuid::new_v4()));
        let store = WorkflowStore::new(&base);
        assert!(store.list().unwrap().is_empty());

        let wf = sample_workflow("one", "One", 10);
        store.save(&wf).unwrap();
        fs::write(base.join(".hidden.tmp"), b"not json").unwrap();
        fs::write(base.join("notes.txt"), b"ignored").unwrap();

        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "one");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn sanitize_id_produces_valid_ids() {
        assert_eq!(sanitize_id("Save As / Export!"), "save-as-export");
        assert_eq!(sanitize_id("  foo__bar  "), "foo_bar");
        assert!(validate_id(&sanitize_id("../etc/passwd")).is_ok());
        assert!(validate_id(&sanitize_id("")).is_ok());
        assert!(validate_id(&sanitize_id("CON")).is_ok());
        assert!(validate_id(&sanitize_id("مرحبا")).is_ok());
    }

    #[test]
    fn default_store_dir_ends_with_gitdive_workflows() {
        let dir = default_store_dir();
        assert!(dir.ends_with(Path::new("GitDive").join("workflows")));
    }
}
