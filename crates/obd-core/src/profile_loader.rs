//! Strict YAML loader and resolver for `base/` -> `platforms/` -> `vehicles/` profiles.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use obd_types::{
    BaseSignalsFile, BusDefinition, DtcOverridesFile, EcuDefinition, ObdError, PlatformFile,
    Result, SignalDefinition, VehicleFile, VehicleProfile,
};
use serde::de::DeserializeOwned;

fn load_yaml_model<T: DeserializeOwned>(path: &Path) -> Result<T> {
    if !path.is_file() {
        return Err(ObdError::ProfileValidation(format!(
            "Profile file not found: {}",
            path.display()
        )));
    }
    let text = std::fs::read_to_string(path).map_err(|e| {
        ObdError::ProfileValidation(format!("Failed to read {}: {e}", path.display()))
    })?;
    serde_yaml_ng::from_str::<T>(&text).map_err(|e| {
        ObdError::ProfileValidation(format!("Schema/YAML error in {}: {e}", path.display()))
    })
}

fn find_profiles_root(vehicle_path: &Path) -> PathBuf {
    let mut cur = vehicle_path.parent();
    while let Some(dir) = cur {
        if dir.file_name().and_then(|n| n.to_str()) == Some("profiles") {
            return dir.to_path_buf();
        }
        cur = dir.parent();
    }
    vehicle_path
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf()
}

fn resolve_profile_ref(ref_str: &str, profiles_root: &Path, relative_to: &Path) -> Result<PathBuf> {
    let p = Path::new(ref_str);
    if p.is_absolute()
        || p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(ObdError::ProfileValidation(format!(
            "Profile reference '{ref_str}' must be a relative path without '..'."
        )));
    }
    let under_profiles = profiles_root.join(p);
    let candidate = if under_profiles.is_file() {
        under_profiles
    } else {
        relative_to
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(p)
    };
    if let (Ok(canon_root), Ok(canon_cand)) =
        (profiles_root.canonicalize(), candidate.canonicalize())
        && !canon_cand.starts_with(&canon_root)
    {
        return Err(ObdError::ProfileValidation(format!(
            "Profile reference '{ref_str}' escapes profiles directory."
        )));
    }
    Ok(candidate)
}

fn validate_profile_slug(id: &str, kind: &str) -> Result<()> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(ObdError::ProfileValidation(format!(
            "{kind} id '{id}' must match ^[a-z0-9_]+$."
        )));
    }
    Ok(())
}

/// Load and strictly validate a vehicle YAML profile along with its base, platform, and ECU files.
pub fn load_vehicle_profile(vehicle_path: &Path) -> Result<VehicleProfile> {
    let v_path = vehicle_path
        .canonicalize()
        .unwrap_or_else(|_| vehicle_path.to_path_buf());
    let profiles_root = find_profiles_root(&v_path);

    let vehicle: VehicleFile = load_yaml_model(&v_path)?;
    validate_profile_slug(&vehicle.id, "Vehicle")?;
    if vehicle.ecus.is_empty() {
        return Err(ObdError::ProfileValidation(format!(
            "Vehicle profile {} must define at least one ECU",
            v_path.display()
        )));
    }

    let base_path = resolve_profile_ref(&vehicle.base_obd2, &profiles_root, &v_path)?;
    let mut base_signals_file: BaseSignalsFile = load_yaml_model(&base_path)?;
    for sig in &mut base_signals_file.signals {
        sig.normalize_and_validate()?;
    }

    let platform_path = resolve_profile_ref(&vehicle.platform, &profiles_root, &v_path)?;
    let platform: PlatformFile = load_yaml_model(&platform_path)?;
    validate_profile_slug(&platform.id, "Platform")?;
    if platform.buses.is_empty() {
        return Err(ObdError::ProfileValidation(format!(
            "Platform {} must define at least one bus",
            platform_path.display()
        )));
    }

    let mut buses_by_id: BTreeMap<String, BusDefinition> = BTreeMap::new();
    for bus in platform.buses {
        bus.validate()?;
        if buses_by_id.insert(bus.id.clone(), bus.clone()).is_some() {
            return Err(ObdError::ProfileValidation(format!(
                "Duplicate bus ID '{}' in {}",
                bus.id,
                platform_path.display()
            )));
        }
    }

    let mut ecus_by_id: BTreeMap<String, EcuDefinition> = BTreeMap::new();
    let mut ecu_source_paths: BTreeMap<String, String> = BTreeMap::new();

    for ecu_ref in &vehicle.ecus {
        let ecu_path = resolve_profile_ref(ecu_ref, &profiles_root, &v_path)?;
        let mut ecu: EcuDefinition = load_yaml_model(&ecu_path)?;
        ecu.normalize_and_validate()?;

        if ecus_by_id.contains_key(&ecu.id) {
            return Err(ObdError::ProfileValidation(format!(
                "Duplicate ECU ID '{}' in {}",
                ecu.id,
                v_path.display()
            )));
        }
        if !buses_by_id.contains_key(&ecu.bus) {
            let available: Vec<&str> = buses_by_id.keys().map(String::as_str).collect();
            return Err(ObdError::ProfileValidation(format!(
                "ECU '{}' references unknown bus '{}' (available: {})",
                ecu.id,
                ecu.bus,
                available.join(", ")
            )));
        }

        let mut merged: BTreeMap<String, SignalDefinition> = BTreeMap::new();
        if ecu.inherit_obd2_base {
            for base_sig in &base_signals_file.signals {
                merged.insert(base_sig.id.clone(), base_sig.clone());
            }
        }
        let mut seen_ecu_signals = std::collections::HashSet::new();
        for ecu_sig in ecu.signals {
            if !seen_ecu_signals.insert(ecu_sig.id.clone()) {
                return Err(ObdError::ProfileValidation(format!(
                    "Duplicate signal ID '{}' in ECU '{}'",
                    ecu_sig.id, ecu.id
                )));
            }
            merged.insert(ecu_sig.id.clone(), ecu_sig);
        }

        ecu.signals = merged.into_values().collect();
        let canonical_ecu = ecu_path.canonicalize().unwrap_or_else(|_| ecu_path.clone());
        ecu_source_paths.insert(ecu.id.clone(), canonical_ecu.to_string_lossy().to_string());
        ecus_by_id.insert(ecu.id.clone(), ecu);
    }

    if let Some(gw) = &platform.gateway_ecu
        && !ecus_by_id.contains_key(gw)
    {
        return Err(ObdError::ProfileValidation(format!(
            "Platform '{}' defines gateway_ecu='{gw}', but that ECU is not loaded in the vehicle profile.",
            platform.id
        )));
    }

    let mut dtc_descriptions: BTreeMap<String, String> = platform
        .dtcs
        .into_iter()
        .map(|(k, v)| (k.to_ascii_uppercase(), v))
        .collect();

    for dtc_ref in &vehicle.dtc_overrides {
        let dtc_path = resolve_profile_ref(dtc_ref, &profiles_root, &v_path)?;
        let dtc_file: DtcOverridesFile = load_yaml_model(&dtc_path)?;
        for (code, desc) in dtc_file.dtcs {
            dtc_descriptions.insert(code.to_ascii_uppercase(), desc);
        }
    }

    let canonical_platform = platform_path.canonicalize().unwrap_or(platform_path);

    Ok(VehicleProfile {
        id: vehicle.id,
        name: vehicle.name,
        make: vehicle.make,
        model: vehicle.model,
        year: vehicle.year,
        engine_code: vehicle.engine_code,
        notes: vehicle.notes,
        platform_id: platform.id,
        platform_name: platform.name,
        gateway_ecu: platform.gateway_ecu,
        buses: buses_by_id,
        ecus: ecus_by_id,
        dtc_descriptions,
        source_path: v_path.to_string_lossy().to_string(),
        platform_source_path: canonical_platform.to_string_lossy().to_string(),
        ecu_source_paths,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn loads_all_existing_repository_vehicle_profiles() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let generic = load_vehicle_profile(&repo_root.join("profiles/vehicles/generic_obd2.yaml"))
            .expect("generic_obd2.yaml must load");
        assert_eq!(generic.id, "generic_obd2");
        assert!(generic.ecus.contains_key("ecm"));

        let volvo_path = repo_root.join("profiles/vehicles/2007_volvo_v70_p3_d5244t4.yaml");
        if volvo_path.is_file() {
            let volvo = load_vehicle_profile(&volvo_path).expect("Volvo P3 profile must load");
            assert_eq!(volvo.id, "2007_volvo_v70_p3_d5244t4");
            assert!(volvo.ecus.len() >= 14);
            assert!(volvo.buses.contains_key("hs_can"));
            assert!(volvo.buses.contains_key("ms_can"));
        }
    }
}
