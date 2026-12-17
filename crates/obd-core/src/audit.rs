//! Append-only JSONL audit logger (`logs/audit.jsonl`).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::Utc;
use serde_json::{Map, Value, json};

#[derive(Debug)]
pub struct AuditLogger {
    path: PathBuf,
    lock: Mutex<()>,
}

impl AuditLogger {
    pub fn new(logs_dir: &Path) -> Self {
        let _ = fs::create_dir_all(logs_dir);
        Self {
            path: logs_dir.join("audit.jsonl"),
            lock: Mutex::new(()),
        }
    }

    pub fn log(&self, event: &str, fields: Value) {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut obj = Map::new();
        obj.insert("ts".into(), json!(Utc::now().to_rfc3339()));
        obj.insert("event".into(), json!(event));
        if let Value::Object(extra) = fields {
            for (k, v) in extra {
                obj.insert(k, v);
            }
        }
        if let Ok(line) = serde_json::to_string(&Value::Object(obj))
            && let Ok(mut fh) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
        {
            let _ = writeln!(fh, "{line}");
        }
    }
}
