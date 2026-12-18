//! Safe vehicle/platform/ECU YAML profile browsing, hot-switching, and editing.
//!
//! Enforces strict safety boundaries:
//! - Never allows edits inside `profiles/base/` (universal SAE J1979 definitions).
//! - Rejects path traversal when switching or saving profiles.
//! - Validates every edited YAML file with `load_vehicle_profile` before hot-reloading.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use obd_safety::read_only_envelope;
use obd_types::{
    EcuDefinition, ObdError, PlatformFile, Result, SignalDefinition, VehicleFile, VehicleProfile,
};
use serde_json::{Value, json};

use crate::audit::AuditLogger;
use crate::profile_loader::load_vehicle_profile;

pub const MAX_BATCH_SIGNALS: usize = 256;

/// List all valid YAML vehicle profiles under `profiles/vehicles/`.
pub fn list_vehicle_profiles(project_root: &Path, active_profile_id: &str) -> Result<Value> {
    let vehicles_dir = project_root.join("profiles").join("vehicles");
    if !vehicles_dir.is_dir() {
        return Ok(json!({
            "active_profile_id": active_profile_id,
            "profiles": [],
            "safety": read_only_envelope(),
        }));
    }

    let mut entries = Vec::new();
    let mut paths: Vec<PathBuf> = fs::read_dir(&vehicles_dir)
        .map_err(|e| ObdError::Internal(format!("Failed to list profiles/vehicles: {e}")))?
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .is_some_and(|ext| ext == "yaml" || ext == "yml")
        })
        .collect();
    paths.sort();

    for path in paths {
        let rel = path
            .strip_prefix(project_root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        match load_vehicle_profile(&path) {
            Ok(vp) => entries.push(json!({
                "id": vp.id,
                "name": vp.name,
                "make": vp.make,
                "model": vp.model,
                "year": vp.year,
                "engine_code": vp.engine_code,
                "platform": vp.platform_name,
                "ecu_count": vp.ecus.len(),
                "path": rel,
                "active": vp.id == active_profile_id,
            })),
            Err(err) => entries.push(json!({
                "path": rel,
                "valid": false,
                "error": err.to_string(),
            })),
        }
    }

    Ok(json!({
        "active_profile_id": active_profile_id,
        "count": entries.len(),
        "profiles": entries,
        "safety": read_only_envelope(),
    }))
}

/// Resolve and load a vehicle profile strictly under `profiles/vehicles/`.
pub fn resolve_and_load_vehicle_profile(
    project_root: &Path,
    profile_path: &str,
) -> Result<VehicleProfile> {
    if profile_path.contains("..") || Path::new(profile_path).is_absolute() {
        return Err(ObdError::InvalidArgument(format!(
            "profile_path '{profile_path}' must be a relative path inside profiles/vehicles/."
        )));
    }
    let normalized = if profile_path.starts_with("profiles/vehicles/") {
        PathBuf::from(profile_path)
    } else {
        PathBuf::from("profiles")
            .join("vehicles")
            .join(profile_path)
    };
    let candidate = project_root.join(&normalized);
    let vehicles_root = project_root
        .join("profiles")
        .join("vehicles")
        .canonicalize()
        .map_err(|e| ObdError::Internal(format!("profiles/vehicles directory missing: {e}")))?;
    let canon = candidate.canonicalize().map_err(|_| {
        ObdError::NotFound(format!(
            "Vehicle profile '{}' does not exist.",
            normalized.display()
        ))
    })?;
    if !canon.starts_with(&vehicles_root) {
        return Err(ObdError::InvalidArgument(
            "Target vehicle profile must reside inside profiles/vehicles/.".into(),
        ));
    }
    load_vehicle_profile(&canon)
}

/// Save a newly discovered vehicle + ECU profile YAML bundle under `profiles/`.
#[allow(clippy::too_many_arguments)]
pub fn save_discovered_profile(
    project_root: &Path,
    audit: &AuditLogger,
    profile_id: &str,
    name: &str,
    make: &str,
    model: &str,
    year: u16,
    engine_code: &str,
    platform_path: &str,
    ecus: Vec<EcuDefinition>,
    overwrite: bool,
) -> Result<(VehicleProfile, Value)> {
    validate_slug(profile_id, "profile_id")?;
    if ecus.is_empty() {
        return Err(ObdError::InvalidArgument(
            "At least one ECU definition is required to save a discovered profile.".into(),
        ));
    }
    let platform_rel = platform_path
        .strip_prefix("profiles/")
        .unwrap_or(platform_path);
    if platform_rel.contains("..")
        || (!platform_rel.starts_with("platforms/") && !platform_rel.starts_with("base/"))
    {
        return Err(ObdError::InvalidArgument(
            "platform_path must be a relative path inside profiles/platforms/ or profiles/base/."
                .into(),
        ));
    }

    let vehicle_rel = format!("profiles/vehicles/{profile_id}.yaml");
    let vehicle_abs = project_root.join(&vehicle_rel);
    if vehicle_abs.exists() && !overwrite {
        return Err(ObdError::Conflict(format!(
            "Vehicle profile '{vehicle_rel}' already exists (set overwrite=true to replace)."
        )));
    }

    let ecu_dir = project_root.join("profiles").join("ecus").join(profile_id);
    fs::create_dir_all(&ecu_dir)
        .map_err(|e| ObdError::Internal(format!("Failed to create ECU directory: {e}")))?;

    let mut ecu_rel_paths = Vec::new();
    for mut ecu in ecus {
        ecu.normalize_and_validate()?;
        let abs = ecu_dir.join(format!("{}.yaml", ecu.id));
        write_yaml_atomic(&abs, &ecu)?;
        ecu_rel_paths.push(format!("ecus/{profile_id}/{}.yaml", ecu.id));
    }

    let vf = VehicleFile {
        id: profile_id.to_string(),
        name: name.to_string(),
        make: make.to_string(),
        model: model.to_string(),
        year,
        engine_code: engine_code.to_string(),
        notes: "Generated via save_discovered_profile.".to_string(),
        base_obd2: "base/obd2_generic.yaml".to_string(),
        platform: platform_rel.to_string(),
        ecus: ecu_rel_paths,
        dtc_overrides: Vec::new(),
    };
    write_yaml_atomic(&vehicle_abs, &vf)?;

    let loaded = load_vehicle_profile(&vehicle_abs)?;
    audit.log(
        "save_discovered_profile",
        json!({ "profile_id": profile_id, "path": vehicle_rel, "ecu_count": loaded.ecus.len() }),
    );
    let summary = json!({
        "status": "saved_and_loaded",
        "profile_id": loaded.id,
        "path": vehicle_rel,
        "ecu_count": loaded.ecus.len(),
        "safety": read_only_envelope(),
    });
    Ok((loaded, summary))
}

/// Add or update one or more signals in an ECU's YAML profile and reload the active vehicle profile.
pub fn upsert_ecu_signals(
    project_root: &Path,
    active_profile: &VehicleProfile,
    audit: &AuditLogger,
    ecu_id: &str,
    mut new_signals: Vec<SignalDefinition>,
    overwrite: bool,
) -> Result<(VehicleProfile, Value)> {
    if new_signals.is_empty() {
        return Err(ObdError::InvalidArgument(
            "At least one signal definition is required.".into(),
        ));
    }
    if new_signals.len() > MAX_BATCH_SIGNALS {
        return Err(ObdError::InvalidArgument(format!(
            "Batch size {} exceeds maximum {MAX_BATCH_SIGNALS}.",
            new_signals.len()
        )));
    }

    let ecu_key = ecu_id.to_lowercase();
    let ecu_path_str = active_profile
        .ecu_source_paths
        .get(&ecu_key)
        .ok_or_else(|| {
            ObdError::NotFound(format!(
                "ECU '{ecu_id}' not found in active profile '{}'.",
                active_profile.id
            ))
        })?;
    let ecu_path = PathBuf::from(ecu_path_str);
    reject_base_profile_edit(project_root, &ecu_path)?;

    let raw = fs::read_to_string(&ecu_path)
        .map_err(|e| ObdError::Internal(format!("Failed to read ECU YAML: {e}")))?;
    let mut ecu_doc: EcuDefinition = serde_yaml_ng::from_str(&raw)
        .map_err(|e| ObdError::ProfileValidation(format!("Failed to parse ECU YAML: {e}")))?;

    let mut added = Vec::new();
    let mut updated = Vec::new();
    let mut skipped = Vec::new();

    for sig in &mut new_signals {
        sig.normalize_and_validate()?;
        if let Some(existing) = ecu_doc.signals.iter_mut().find(|s| s.id == sig.id) {
            if overwrite {
                *existing = sig.clone();
                updated.push(sig.id.clone());
            } else {
                skipped.push(sig.id.clone());
            }
        } else {
            ecu_doc.signals.push(sig.clone());
            added.push(sig.id.clone());
        }
    }

    if !added.is_empty() || !updated.is_empty() {
        write_yaml_atomic(&ecu_path, &ecu_doc)?;
    }

    let reloaded = load_vehicle_profile(Path::new(&active_profile.source_path))?;
    audit.log(
        "upsert_ecu_signals",
        json!({
            "ecu_id": ecu_key,
            "added": added.len(),
            "updated": updated.len(),
            "skipped": skipped.len(),
        }),
    );

    let summary = json!({
        "ecu_id": ecu_key,
        "added": added,
        "updated": updated,
        "skipped": skipped,
        "reloaded_signal_count": reloaded.get_ecu(&ecu_key).map_or(0, |e| e.signals.len()),
        "safety": read_only_envelope(),
    });
    Ok((reloaded, summary))
}

/// Add an identification DID (e.g. `0xF180`, `0xF18C`) to an ECU's YAML file and reload.
pub fn add_ecu_identification_did(
    project_root: &Path,
    active_profile: &VehicleProfile,
    audit: &AuditLogger,
    ecu_id: &str,
    did: u16,
) -> Result<(VehicleProfile, Value)> {
    let ecu_key = ecu_id.to_lowercase();
    let ecu_path_str = active_profile
        .ecu_source_paths
        .get(&ecu_key)
        .ok_or_else(|| {
            ObdError::NotFound(format!("ECU '{ecu_id}' not found in active profile."))
        })?;
    let ecu_path = PathBuf::from(ecu_path_str);
    reject_base_profile_edit(project_root, &ecu_path)?;

    let raw = fs::read_to_string(&ecu_path)
        .map_err(|e| ObdError::Internal(format!("Failed to read ECU YAML: {e}")))?;
    let mut ecu_doc: EcuDefinition = serde_yaml_ng::from_str(&raw)
        .map_err(|e| ObdError::ProfileValidation(format!("Failed to parse ECU YAML: {e}")))?;

    let existed = ecu_doc.identification_dids.contains(&did);
    if !existed {
        ecu_doc.identification_dids.push(did);
        write_yaml_atomic(&ecu_path, &ecu_doc)?;
    }

    let reloaded = load_vehicle_profile(Path::new(&active_profile.source_path))?;
    audit.log(
        "add_ecu_identification_did",
        json!({ "ecu_id": ecu_key, "did": format!("0x{did:04X}"), "existed": existed }),
    );
    let summary = json!({
        "ecu_id": ecu_key,
        "did": format!("0x{did:04X}"),
        "status": if existed { "already_present" } else { "added" },
        "safety": read_only_envelope(),
    });
    Ok((reloaded, summary))
}

/// Add or update manufacturer DTC descriptions in the active platform YAML file and reload.
pub fn add_platform_dtcs(
    project_root: &Path,
    active_profile: &VehicleProfile,
    audit: &AuditLogger,
    dtcs: &BTreeMap<String, String>,
    overwrite: bool,
) -> Result<(VehicleProfile, Value)> {
    if dtcs.is_empty() {
        return Err(ObdError::InvalidArgument(
            "Provide at least one DTC code -> description entry.".into(),
        ));
    }
    let platform_path = PathBuf::from(&active_profile.platform_source_path);
    reject_base_profile_edit(project_root, &platform_path)?;

    let raw = fs::read_to_string(&platform_path)
        .map_err(|e| ObdError::Internal(format!("Failed to read platform YAML: {e}")))?;
    let mut plat: PlatformFile = serde_yaml_ng::from_str(&raw)
        .map_err(|e| ObdError::ProfileValidation(format!("Failed to parse platform YAML: {e}")))?;

    let mut added = Vec::new();
    let mut updated = Vec::new();
    let mut skipped = Vec::new();

    for (code, desc) in dtcs {
        let norm = code.trim().to_ascii_uppercase();
        if norm.len() != 5 || !matches!(norm.as_bytes().first(), Some(b'P' | b'C' | b'B' | b'U')) {
            return Err(ObdError::InvalidArgument(format!(
                "Invalid DTC code '{code}' (expected 5-character SAE J2012 code like 'P0671')."
            )));
        }
        if desc.trim().is_empty() {
            return Err(ObdError::InvalidArgument(format!(
                "Description for DTC '{norm}' cannot be empty."
            )));
        }
        if plat.dtcs.contains_key(&norm) {
            if overwrite {
                plat.dtcs.insert(norm.clone(), desc.trim().to_string());
                updated.push(norm);
            } else {
                skipped.push(norm);
            }
        } else {
            plat.dtcs.insert(norm.clone(), desc.trim().to_string());
            added.push(norm);
        }
    }

    if !added.is_empty() || !updated.is_empty() {
        write_yaml_atomic(&platform_path, &plat)?;
    }

    let reloaded = load_vehicle_profile(Path::new(&active_profile.source_path))?;
    audit.log(
        "add_platform_dtcs",
        json!({
            "platform_id": active_profile.platform_id,
            "added": added.len(),
            "updated": updated.len(),
            "skipped": skipped.len(),
        }),
    );

    let summary = json!({
        "platform_id": active_profile.platform_id,
        "added": added,
        "updated": updated,
        "skipped": skipped,
        "safety": read_only_envelope(),
    });
    Ok((reloaded, summary))
}

fn reject_base_profile_edit(project_root: &Path, target: &Path) -> Result<()> {
    let profiles_dir = project_root.join("profiles");
    let base_dir = profiles_dir.join("base");
    let canon_profiles = profiles_dir
        .canonicalize()
        .map_err(|e| ObdError::SafetyBlocked {
            message: format!("Unable to resolve profiles directory: {e}"),
            reason: "profiles_dir_unresolvable".into(),
        })?;
    let canon_target = target.canonicalize().map_err(|e| ObdError::SafetyBlocked {
        message: format!(
            "Unable to resolve target profile path '{}': {e}",
            target.display()
        ),
        reason: "target_profile_unresolvable".into(),
    })?;
    if !canon_target.starts_with(&canon_profiles) {
        return Err(ObdError::SafetyBlocked {
            message: "Refusing to edit a file outside `profiles/`.".into(),
            reason: "profile_path_outside_profiles_dir".into(),
        });
    }
    if let Ok(canon_base) = base_dir.canonicalize()
        && canon_target.starts_with(&canon_base)
    {
        return Err(ObdError::SafetyBlocked {
            message: "Editing universal profiles inside `profiles/base/` is forbidden.".into(),
            reason: "base_profile_immutable".into(),
        });
    }
    Ok(())
}

fn validate_slug(value: &str, field: &str) -> Result<()> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(ObdError::InvalidArgument(format!(
            "{field} '{value}' must match ^[a-z0-9_]+$."
        )));
    }
    Ok(())
}

fn write_yaml_atomic<T: serde::Serialize>(path: &Path, value: &T) -> Result<()> {
    let serialized = serde_yaml_ng::to_string(value)
        .map_err(|e| ObdError::Internal(format!("YAML serialization failed: {e}")))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| ObdError::Internal(format!("Failed to create directory: {e}")))?;
    }
    let tmp_name = format!(
        "{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("profile.yaml"),
        uuid::Uuid::new_v4().simple()
    );
    let tmp = path.with_file_name(tmp_name);
    fs::write(&tmp, serialized)
        .map_err(|e| ObdError::Internal(format!("Failed to write temp YAML: {e}")))?;
    fs::rename(&tmp, path)
        .map_err(|e| ObdError::Internal(format!("Failed to replace YAML file: {e}")))?;
    Ok(())
}
