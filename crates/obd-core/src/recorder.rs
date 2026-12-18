//! Bus-safe live signal recorder with hard rate limits, token-bucket pacing,
//! adaptive latency/busy backoff, CSV + `.meta.json` persistence, and bounded querying.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use chrono::Utc;
use obd_protocol::{EcuAddress, Obd2Client, UdsClient};
use obd_types::{
    ObdError, Result, SignalDefinition, SignalProtocol, SignalValue, VehicleProfile, decode_signal,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

pub const HARD_MAX_HZ_HS_CAN: f64 = 10.0;
pub const HARD_MAX_HZ_MS_CAN: f64 = 5.0;
pub const HARD_MAX_DURATION_SEC: f64 = 120.0;
pub const HARD_MAX_SIGNALS: usize = 12;
pub const HARD_MAX_REQ_PER_SEC_HS_CAN: f64 = 20.0;
pub const HARD_MAX_REQ_PER_SEC_MS_CAN: f64 = 8.0;
pub const MAX_QUERY_POINTS: usize = 500;

/// Simple token bucket for bus request rate limiting.
#[derive(Debug)]
pub struct TokenBucket {
    rate_per_sec: f64,
    capacity: f64,
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    pub fn new(rate_per_sec: f64) -> Self {
        let rate = rate_per_sec.max(0.5);
        Self {
            rate_per_sec: rate,
            capacity: rate.max(2.0),
            tokens: rate.max(2.0),
            last: Instant::now(),
        }
    }

    /// Block until at least one token is available.
    pub fn acquire(&mut self) {
        loop {
            let now = Instant::now();
            let elapsed = now.duration_since(self.last).as_secs_f64();
            self.last = now;
            self.tokens = (self.tokens + elapsed * self.rate_per_sec).min(self.capacity);
            if self.tokens >= 1.0 {
                self.tokens -= 1.0;
                return;
            }
            let wait_sec = ((1.0 - self.tokens) / self.rate_per_sec).clamp(0.002, 0.25);
            let dur = Duration::try_from_secs_f64(wait_sec).unwrap_or(Duration::from_millis(10));
            thread::sleep(dur);
        }
    }
}

/// Computed safe sampling plan before a recording starts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SamplingPlan {
    pub requested_hz: f64,
    pub effective_hz: f64,
    pub requested_duration_sec: f64,
    pub effective_duration_sec: f64,
    pub requests_per_cycle: usize,
    pub projected_req_per_sec: f64,
    pub bus_max_req_per_sec: f64,
    pub warnings: Vec<String>,
}

/// Compute a safe sampling plan clamped to hard bus and duration ceilings.
pub fn compute_sampling_plan(
    bus_id: &str,
    bus_profile_max_rps: f64,
    requested_hz: f64,
    requested_duration_sec: f64,
    requests_per_cycle: usize,
) -> SamplingPlan {
    let mut warnings = Vec::new();
    let is_ms = bus_id == "ms_can";
    let hard_max_hz = if is_ms {
        HARD_MAX_HZ_MS_CAN
    } else {
        HARD_MAX_HZ_HS_CAN
    };
    let hard_max_rps = if is_ms {
        HARD_MAX_REQ_PER_SEC_MS_CAN
    } else {
        HARD_MAX_REQ_PER_SEC_HS_CAN
    };
    let bus_max_rps = bus_profile_max_rps.clamp(1.0, hard_max_rps);
    let req_per_cycle = requests_per_cycle.max(1);

    let mut effective_duration = requested_duration_sec.max(0.5);
    if effective_duration > HARD_MAX_DURATION_SEC {
        warnings.push(format!(
            "Requested duration {requested_duration_sec:.1}s exceeds hard limit {HARD_MAX_DURATION_SEC:.0}s; clamped."
        ));
        effective_duration = HARD_MAX_DURATION_SEC;
    }

    let mut effective_hz = requested_hz.max(0.2);
    if effective_hz > hard_max_hz {
        warnings.push(format!(
            "Requested rate {requested_hz:.1} Hz exceeds {bus_id} hard limit {hard_max_hz:.1} Hz; clamped."
        ));
        effective_hz = hard_max_hz;
    }

    #[allow(clippy::cast_precision_loss)]
    let max_hz_by_bus = bus_max_rps / (req_per_cycle as f64);
    if effective_hz > max_hz_by_bus {
        warnings.push(format!(
            "Reduced rate from {effective_hz:.2} Hz to {max_hz_by_bus:.2} Hz to respect {bus_id} budget ({bus_max_rps:.1} req/s across {req_per_cycle} requests/cycle)."
        ));
        effective_hz = max_hz_by_bus.max(0.2);
    }

    #[allow(clippy::cast_precision_loss)]
    let projected_rps = effective_hz * (req_per_cycle as f64);

    SamplingPlan {
        requested_hz,
        effective_hz: (effective_hz * 100.0).round() / 100.0,
        requested_duration_sec,
        effective_duration_sec: (effective_duration * 100.0).round() / 100.0,
        requests_per_cycle: req_per_cycle,
        projected_req_per_sec: (projected_rps * 100.0).round() / 100.0,
        bus_max_req_per_sec: bus_max_rps,
        warnings,
    }
}

/// Decoded single-signal sample returned by snapshot & recorder.
#[derive(Debug, Clone, Serialize)]
pub struct DecodedSample {
    pub signal_id: String,
    pub name: String,
    pub value: Option<SignalValue>,
    pub unit: String,
    pub raw_hex: Option<String>,
    pub latency_ms: Option<f64>,
    pub error: Option<String>,
}

/// Metadata persisted alongside every CSV recording (`<id>.meta.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordingMetadata {
    pub recording_id: String,
    pub created_at_utc: String,
    pub ecu_id: String,
    pub bus: String,
    pub signals: Vec<String>,
    pub units: BTreeMap<String, String>,
    pub effective_hz: f64,
    pub duration_sec: f64,
    pub sample_count: usize,
    pub min_t_rel_s: Option<f64>,
    pub max_t_rel_s: Option<f64>,
    pub throttle_events: usize,
    pub errors_count: usize,
    pub csv_path: String,
}

/// Manages bus-safe signal snapshots, recordings, and bounded CSV queries.
pub struct SignalRecorder {
    obd2: Obd2Client,
    uds: UdsClient,
    recordings_dir: PathBuf,
    record_lock: Mutex<()>,
}

impl SignalRecorder {
    pub fn new(obd2: Obd2Client, uds: UdsClient, recordings_dir: PathBuf) -> Self {
        let _ = fs::create_dir_all(&recordings_dir);
        Self {
            obd2,
            uds,
            recordings_dir,
            record_lock: Mutex::new(()),
        }
    }

    pub fn recordings_dir(&self) -> &Path {
        &self.recordings_dir
    }

    /// Read one signal from an ECU (OBD II PID or UDS DID) and decode it declaratively.
    pub fn read_single_signal(
        &self,
        addr: &EcuAddress,
        signal: &SignalDefinition,
    ) -> DecodedSample {
        let res = match signal.resolved_protocol() {
            SignalProtocol::Obd2 => match signal.pid {
                Some(pid) => self
                    .obd2
                    .read_pid(addr, pid, 1000)
                    .map(|r| (r.data, r.raw_hex, r.latency_ms)),
                None => Err(ObdError::ProfileValidation(format!(
                    "OBD II signal '{}' is missing pid",
                    signal.id
                ))),
            },
            SignalProtocol::Uds => match signal.did {
                Some(did) => self
                    .uds
                    .read_did(addr, did, 1000)
                    .map(|r| (r.data, r.raw_hex, r.latency_ms)),
                None => Err(ObdError::ProfileValidation(format!(
                    "UDS signal '{}' is missing did",
                    signal.id
                ))),
            },
        };

        match res {
            Ok((data, raw_hex, latency_ms)) => match decode_signal(&data, &signal.scaling) {
                Ok(value) => DecodedSample {
                    signal_id: signal.id.clone(),
                    name: signal.name.clone(),
                    value: Some(value),
                    unit: signal.unit.clone(),
                    raw_hex: Some(raw_hex),
                    latency_ms: Some((latency_ms * 100.0).round() / 100.0),
                    error: None,
                },
                Err(err) => DecodedSample {
                    signal_id: signal.id.clone(),
                    name: signal.name.clone(),
                    value: None,
                    unit: signal.unit.clone(),
                    raw_hex: Some(raw_hex),
                    latency_ms: Some((latency_ms * 100.0).round() / 100.0),
                    error: Some(err.to_string()),
                },
            },
            Err(err) => DecodedSample {
                signal_id: signal.id.clone(),
                name: signal.name.clone(),
                value: None,
                unit: signal.unit.clone(),
                raw_hex: None,
                latency_ms: None,
                error: Some(err.to_string()),
            },
        }
    }

    /// Record up to `HARD_MAX_SIGNALS` from an ECU to CSV + `.meta.json`, returning summary statistics.
    pub fn record(
        &self,
        profile: &VehicleProfile,
        ecu_id: &str,
        signal_ids: &[String],
        duration_sec: f64,
        sample_rate_hz: f64,
    ) -> Result<Value> {
        if signal_ids.is_empty() {
            return Err(ObdError::InvalidArgument(
                "At least one signal_id is required for recording.".into(),
            ));
        }
        if signal_ids.len() > HARD_MAX_SIGNALS {
            return Err(ObdError::InvalidArgument(format!(
                "Maximum {HARD_MAX_SIGNALS} signals per recording (requested {}).",
                signal_ids.len()
            )));
        }

        let ecu = profile.get_ecu(ecu_id)?;
        let bus = profile.get_bus(&ecu.bus)?;
        let mut signals = Vec::with_capacity(signal_ids.len());
        let mut units = BTreeMap::new();
        for sid in signal_ids {
            let sig = profile.get_signal(&ecu.id, sid)?;
            units.insert(sig.id.clone(), sig.unit.clone());
            signals.push(sig.clone());
        }

        let plan = compute_sampling_plan(
            &ecu.bus,
            bus.max_requests_per_sec,
            sample_rate_hz,
            duration_sec,
            signals.len(),
        );
        let addr = EcuAddress::from(ecu);

        let _guard = self.record_lock.try_lock().map_err(|_| {
            ObdError::Conflict(
                "Another signal recording is already in progress. Wait for it to finish before starting a new one."
                    .into(),
            )
        })?;

        let uuid_hex = Uuid::new_v4().simple().to_string();
        let short_id = uuid_hex.get(..8).unwrap_or(&uuid_hex);
        let recording_id = format!("rec_{}_{short_id}", Utc::now().format("%Y%m%d_%H%M%S"));
        let _ = fs::create_dir_all(&self.recordings_dir);
        let csv_path = self.recordings_dir.join(format!("{recording_id}.csv"));
        let meta_path = self
            .recordings_dir
            .join(format!("{recording_id}.meta.json"));

        let mut file = File::create(&csv_path).map_err(|e| {
            ObdError::Internal(format!(
                "Failed to create recording CSV '{}': {e}",
                csv_path.display()
            ))
        })?;

        // CSV Header
        let mut header = vec!["t_rel_s".to_string(), "ts_utc".to_string()];
        for sig in &signals {
            header.push(sig.id.clone());
        }
        writeln!(file, "{}", header.join(","))
            .map_err(|e| ObdError::Internal(format!("CSV header write failed: {e}")))?;

        let mut bucket = TokenBucket::new(plan.bus_max_req_per_sec);
        let started = Instant::now();
        let target_duration = Duration::try_from_secs_f64(plan.effective_duration_sec)
            .unwrap_or(Duration::from_secs(1));
        let mut period_sec = 1.0 / plan.effective_hz.max(0.2);

        let mut sample_count: usize = 0;
        let mut throttle_events: usize = 0;
        let mut errors_count: usize = 0;
        let mut min_t_rel: Option<f64> = None;
        let mut max_t_rel: Option<f64> = None;
        let mut numeric_stats: HashMap<String, (f64, f64, f64, usize)> = HashMap::new();

        while started.elapsed() < target_duration {
            let cycle_start = Instant::now();
            let t_rel = (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
            let ts_utc = Utc::now().to_rfc3339();
            if min_t_rel.is_none() {
                min_t_rel = Some(t_rel);
            }
            max_t_rel = Some(t_rel);

            let mut row = vec![format!("{t_rel:.3}"), ts_utc];
            let mut slow_or_busy = false;

            for sig in &signals {
                bucket.acquire();
                let sample = self.read_single_signal(&addr, sig);
                if sample.latency_ms.is_some_and(|ms| ms > 50.0) {
                    slow_or_busy = true;
                }
                if let Some(ref err_msg) = sample.error {
                    errors_count += 1;
                    if err_msg.contains("0x21") || err_msg.contains("Busy") {
                        slow_or_busy = true;
                    }
                    row.push(String::new());
                } else if let Some(val) = sample.value {
                    if let Some(num) = val.as_f64() {
                        let entry = numeric_stats
                            .entry(sig.id.clone())
                            .or_insert((num, num, 0.0, 0));
                        entry.0 = entry.0.min(num);
                        entry.1 = entry.1.max(num);
                        entry.2 += num;
                        entry.3 += 1;
                    }
                    row.push(csv_escape(&val.to_csv_string()));
                } else {
                    row.push(String::new());
                }
            }

            writeln!(file, "{}", row.join(","))
                .map_err(|e| ObdError::Internal(format!("CSV write failed: {e}")))?;
            sample_count += 1;

            if slow_or_busy {
                throttle_events += 1;
                let max_period = period_sec.clamp(2.0, 10.0);
                period_sec = (period_sec * 1.25).min(max_period);
            }

            let elapsed_cycle = cycle_start.elapsed().as_secs_f64();
            if elapsed_cycle < period_sec {
                let remaining = target_duration.saturating_sub(started.elapsed());
                let sleep_dur = Duration::try_from_secs_f64(period_sec - elapsed_cycle)
                    .unwrap_or(Duration::ZERO)
                    .min(remaining);
                if !sleep_dur.is_zero() {
                    thread::sleep(sleep_dur);
                }
            }
        }

        let actual_duration = (started.elapsed().as_secs_f64() * 100.0).round() / 100.0;
        let meta = RecordingMetadata {
            recording_id: recording_id.clone(),
            created_at_utc: Utc::now().to_rfc3339(),
            ecu_id: ecu.id.clone(),
            bus: ecu.bus.clone(),
            signals: signals.iter().map(|s| s.id.clone()).collect(),
            units: units.clone(),
            effective_hz: plan.effective_hz,
            duration_sec: actual_duration,
            sample_count,
            min_t_rel_s: min_t_rel,
            max_t_rel_s: max_t_rel,
            throttle_events,
            errors_count,
            csv_path: csv_path.display().to_string(),
        };
        if let Ok(meta_json) = serde_json::to_string_pretty(&meta) {
            let _ = fs::write(&meta_path, meta_json);
        }

        let mut summary_stats = serde_json::Map::new();
        for sig in &signals {
            if let Some(&(min_v, max_v, sum_v, cnt)) = numeric_stats.get(&sig.id)
                && cnt > 0
            {
                #[allow(clippy::cast_precision_loss)]
                let avg = (sum_v / (cnt as f64) * 1000.0).round() / 1000.0;
                summary_stats.insert(
                    sig.id.clone(),
                    json!({
                        "unit": sig.unit,
                        "samples": cnt,
                        "min": (min_v * 1000.0).round() / 1000.0,
                        "max": (max_v * 1000.0).round() / 1000.0,
                        "avg": avg,
                    }),
                );
            }
        }

        Ok(json!({
            "recording_id": recording_id,
            "ecu_id": ecu.id,
            "bus": ecu.bus,
            "signals": meta.signals,
            "sample_count": sample_count,
            "duration_sec": actual_duration,
            "min_t_rel_s": min_t_rel,
            "max_t_rel_s": max_t_rel,
            "throttle_events": throttle_events,
            "errors_count": errors_count,
            "sampling_plan": plan,
            "stats": summary_stats,
            "csv_path": meta.csv_path,
        }))
    }

    /// Query a bounded slice of a saved recording (strictly validating `recording_id` against path traversal).
    pub fn query(
        &self,
        recording_id: &str,
        start_sec: Option<f64>,
        end_sec: Option<f64>,
        signals: Option<&[String]>,
        max_points: usize,
    ) -> Result<Value> {
        validate_recording_id(recording_id)?;
        let csv_path = self.recordings_dir.join(format!("{recording_id}.csv"));
        if !csv_path.is_file() {
            return Err(ObdError::NotFound(format!(
                "Recording '{recording_id}' not found."
            )));
        }
        let meta_path = self
            .recordings_dir
            .join(format!("{recording_id}.meta.json"));
        let meta: Option<RecordingMetadata> = fs::read_to_string(&meta_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok());

        let effective_max = max_points.clamp(1, MAX_QUERY_POINTS);
        let clamped = max_points > MAX_QUERY_POINTS;

        let fh = File::open(&csv_path)
            .map_err(|e| ObdError::Internal(format!("Failed to open recording CSV: {e}")))?;
        let mut lines = BufReader::new(fh).lines();
        let header_line = lines
            .next()
            .ok_or_else(|| ObdError::Internal("Recording CSV is empty.".into()))?
            .map_err(|e| ObdError::Internal(format!("Failed to read CSV header: {e}")))?;
        let headers: Vec<String> = header_line.split(',').map(str::to_string).collect();

        let requested_cols: Vec<usize> = match signals {
            Some(filter) if !filter.is_empty() => headers
                .iter()
                .enumerate()
                .filter(|(_, h)| *h == "t_rel_s" || filter.iter().any(|f| f == *h))
                .map(|(i, _)| i)
                .collect(),
            _ => (0..headers.len()).collect(),
        };

        let mut filtered_rows: Vec<serde_json::Map<String, Value>> = Vec::new();
        for line_res in lines {
            let line = match line_res {
                Ok(l) if !l.trim().is_empty() => l,
                _ => continue,
            };
            let cols = parse_csv_line(&line);
            let t_rel: f64 = cols.first().and_then(|v| v.parse().ok()).unwrap_or(0.0);
            if start_sec.is_some_and(|s| t_rel < s) {
                continue;
            }
            if end_sec.is_some_and(|e| t_rel > e) {
                continue;
            }
            let mut obj = serde_json::Map::new();
            for &idx in &requested_cols {
                if let (Some(name), Some(raw)) = (headers.get(idx), cols.get(idx)) {
                    let trimmed = raw.trim();
                    let val = if trimmed.is_empty() {
                        Value::Null
                    } else if let Ok(f) = trimmed.parse::<f64>() {
                        json!(f)
                    } else {
                        json!(trimmed)
                    };
                    obj.insert(name.clone(), val);
                }
            }
            filtered_rows.push(obj);
        }

        let total_matching = filtered_rows.len();
        let downsampled = total_matching > effective_max;
        let points: Vec<Value> = if downsampled {
            let step = (total_matching as f64) / (effective_max as f64);
            (0..effective_max)
                .map(|i| {
                    #[allow(
                        clippy::cast_precision_loss,
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss
                    )]
                    let idx = ((i as f64) * step).floor() as usize;
                    filtered_rows
                        .get(idx.min(total_matching.saturating_sub(1)))
                        .cloned()
                        .map_or(Value::Null, Value::Object)
                })
                .collect()
        } else {
            filtered_rows.into_iter().map(Value::Object).collect()
        };

        Ok(json!({
            "recording_id": recording_id,
            "total_matching_samples": total_matching,
            "returned_points": points.len(),
            "downsampled": downsampled,
            "max_points_applied": effective_max,
            "clamped": clamped,
            "window": {
                "min_t_rel_s": meta.as_ref().and_then(|m| m.min_t_rel_s),
                "max_t_rel_s": meta.as_ref().and_then(|m| m.max_t_rel_s),
            },
            "points": points,
        }))
    }
}

fn validate_recording_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.contains("..")
        || id.contains('/')
        || id.contains('\\')
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(ObdError::InvalidArgument(format!(
            "Invalid recording_id '{id}' (path traversal or illegal characters rejected)."
        )));
    }
    Ok(())
}

fn parse_csv_line(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    let _ = chars.next();
                    current.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                current.push(ch);
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == ',' {
            fields.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    fields.push(current);
    fields
}

fn csv_escape(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::mock_transport::MockVehicleTransport;
    use crate::profile_loader::load_vehicle_profile;
    use obd_safety::SafetyFirewall;
    use obd_types::MockScenarioName;
    use std::sync::Arc;

    #[test]
    fn clamps_hz_duration_and_ms_can_budget() {
        let hs = compute_sampling_plan("hs_can", 20.0, 50.0, 300.0, 4);
        assert!((hs.effective_duration_sec - 120.0).abs() < 0.01);
        assert!(hs.effective_hz <= 5.01); // 20 req/s / 4 signals = 5 Hz
        assert_ne!(hs.warnings.len(), 0);

        let ms = compute_sampling_plan("ms_can", 20.0, 10.0, 10.0, 2);
        assert!(ms.bus_max_req_per_sec <= HARD_MAX_REQ_PER_SEC_MS_CAN);
        assert!(ms.effective_hz <= 4.01); // 8 req/s / 2 = 4 Hz
    }

    #[test]
    fn records_and_queries_mock_signals_and_rejects_traversal() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let profile =
            load_vehicle_profile(&root.join("profiles/vehicles/generic_obd2.yaml")).unwrap();

        let transport: Arc<dyn obd_types::TransportAdapter> = Arc::new(MockVehicleTransport::new(
            MockScenarioName::NormalIdle,
            12.6,
        ));
        let fw = SafetyFirewall::new(false);
        let obd2 = Obd2Client::new(Arc::clone(&transport), fw.clone());
        let uds = UdsClient::new(transport, fw);

        let dir = std::env::temp_dir().join(format!("obd_rec_test_{}", Uuid::new_v4().simple()));
        let recorder = SignalRecorder::new(obd2, uds, dir.clone());

        let rec = recorder
            .record(
                &profile,
                "ecm",
                &["engine_rpm".into(), "coolant_temp_c".into()],
                0.6,
                5.0,
            )
            .unwrap();
        let rec_id = rec["recording_id"].as_str().unwrap();
        assert!(rec["sample_count"].as_u64().unwrap() >= 1);

        let q = recorder.query(rec_id, None, None, None, 9999).unwrap();
        assert_eq!(q["clamped"], true);
        assert_eq!(q["max_points_applied"], MAX_QUERY_POINTS);

        assert!(
            recorder
                .query("../etc/passwd", None, None, None, 10)
                .is_err()
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
