//! Persistent, lean local vehicle context (`logs/vehicle_context.yaml`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::Utc;
use obd_types::{ObdError, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VehicleContext {
    #[serde(default)]
    pub make: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub model_year: Option<u16>,
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub engine_code: Option<String>,
    #[serde(default)]
    pub fuel_type: Option<String>,
    #[serde(default)]
    pub transmission: Option<String>,
    #[serde(default)]
    pub known_symptoms: Vec<String>,
    #[serde(default)]
    pub notes: Vec<String>,
    #[serde(default)]
    pub signal_notes: BTreeMap<String, String>,
    #[serde(default)]
    pub updated_at: Option<String>,
}

impl VehicleContext {
    pub fn missing_fields(&self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if self.make.as_deref().is_none_or(|s| s.trim().is_empty()) {
            missing.push("make");
        }
        if self.model.as_deref().is_none_or(|s| s.trim().is_empty()) {
            missing.push("model");
        }
        if self.model_year.is_none() {
            missing.push("model_year");
        }
        if self.platform.as_deref().is_none_or(|s| s.trim().is_empty()) {
            missing.push("platform");
        }
        if self
            .engine_code
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
        {
            missing.push("engine_code");
        }
        missing
    }

    pub fn is_configured(&self) -> bool {
        self.missing_fields().is_empty()
    }
}

pub struct VehicleContextStore {
    path: PathBuf,
    lock: Mutex<()>,
}

impl VehicleContextStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> VehicleContext {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.load_unlocked()
    }

    fn load_unlocked(&self) -> VehicleContext {
        if !self.path.is_file() {
            return VehicleContext::default();
        }
        let Ok(text) = fs::read_to_string(&self.path) else {
            return VehicleContext::default();
        };
        serde_yaml_ng::from_str(&text).unwrap_or_default()
    }

    fn save_unlocked(&self, ctx: &mut VehicleContext) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        ctx.updated_at = Some(Utc::now().to_rfc3339());
        let yaml = serde_yaml_ng::to_string(ctx)
            .map_err(|e| ObdError::Configuration(format!("Failed to serialize context: {e}")))?;
        let tmp_name = format!(
            "{}.{}.tmp",
            self.path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("vehicle_context.yaml"),
            uuid::Uuid::new_v4().simple()
        );
        let tmp_path = self.path.with_file_name(tmp_name);
        fs::write(&tmp_path, yaml)?;
        fs::rename(&tmp_path, &self.path)?;
        Ok(())
    }

    pub fn save(&self, ctx: &mut VehicleContext) -> Result<()> {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.save_unlocked(ctx)
    }

    pub fn merge_update(&self, patch: VehicleContext) -> Result<VehicleContext> {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut ctx = self.load_unlocked();
        if patch.make.is_some() {
            ctx.make = patch.make;
        }
        if patch.model.is_some() {
            ctx.model = patch.model;
        }
        if patch.model_year.is_some() {
            ctx.model_year = patch.model_year;
        }
        if patch.platform.is_some() {
            ctx.platform = patch.platform;
        }
        if patch.engine_code.is_some() {
            ctx.engine_code = patch.engine_code;
        }
        if patch.fuel_type.is_some() {
            ctx.fuel_type = patch.fuel_type;
        }
        if patch.transmission.is_some() {
            ctx.transmission = patch.transmission;
        }
        if !patch.known_symptoms.is_empty() {
            ctx.known_symptoms = patch.known_symptoms;
        }
        if !patch.notes.is_empty() {
            ctx.notes = patch.notes;
        }
        for (k, v) in patch.signal_notes {
            ctx.signal_notes.insert(k, v);
        }
        self.save_unlocked(&mut ctx)?;
        Ok(ctx)
    }
}
