//! Session JSONL journal for recording closed-loop desktop actions and observations.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

pub struct SessionJournal {
    dir: PathBuf,
    jsonl_path: PathBuf,
    lock: Mutex<()>,
}

impl SessionJournal {
    /// Creates a new session directory under `%LOCALAPPDATA%\GitDive\sessions\<epoch_secs>\`.
    pub fn open_default() -> Option<Self> {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("XDG_DATA_HOME").map(PathBuf::from))
            .unwrap_or_else(std::env::temp_dir);
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let dir = base
            .join("GitDive")
            .join("sessions")
            .join(format!("{ts}-{}", std::process::id()));
        fs::create_dir_all(&dir).ok()?;
        let jsonl_path = dir.join("events.jsonl");
        Some(Self {
            dir,
            jsonl_path,
            lock: Mutex::new(()),
        })
    }

    pub fn append(&self, entry: &Value) {
        let _guard = self.lock.lock().unwrap();
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.jsonl_path)
        {
            if let Ok(line) = serde_json::to_string(entry) {
                let _ = writeln!(file, "{line}");
            }
        }
    }

    pub fn save_crop(&self, name: &str, png_bytes: &[u8]) -> Option<PathBuf> {
        let path = self.dir.join(name);
        fs::write(&path, png_bytes).ok()?;
        Some(path)
    }

    pub fn session_dir(&self) -> &PathBuf {
        &self.dir
    }
}
