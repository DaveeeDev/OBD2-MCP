"""Bus-safe multi-signal live recorder with hardcoded server-side caps and adaptive backoff.

Hard caps (non-overridable by MCP tool arguments or vehicle profiles):
- HS-CAN (>= 250 kbps): max 10 Hz, token bucket 20 req/s
- MS-CAN (< 250 kbps):  max  5 Hz, token bucket  8 req/s
- Max duration:         120 s per recording
- Max signals:          12 signals per recording
- Auto-backoff:         halves polling frequency when round-trip latency > 50 ms
                        or ECU responds with NRC 0x21 (BusyRepeatRequest)
"""

from __future__ import annotations

import csv
import json
import math
import secrets
import time
from collections.abc import Callable
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from typing import Final

from obd_mcp.core.audit import AuditLogger
from obd_mcp.errors import UdsNegativeResponseError
from obd_mcp.profiles.scaling import decode_signal
from obd_mcp.profiles.schema import BusDefinition, EcuDefinition, SignalDefinition
from obd_mcp.protocol.obd2 import Obd2Client
from obd_mcp.protocol.uds import UdsClient

# --- Hardcoded Server-Side Safety Limits (NEVER overridable by LLM or profile) ---
HARD_MAX_HZ_HS_CAN: Final[float] = 10.0
HARD_MAX_HZ_MS_CAN: Final[float] = 5.0
HARD_MAX_DURATION_SEC: Final[float] = 120.0
HARD_MAX_SIGNALS: Final[int] = 12
HARD_MAX_REQ_PER_SEC_HS_CAN: Final[float] = 20.0
HARD_MAX_REQ_PER_SEC_MS_CAN: Final[float] = 8.0
MIN_POLL_HZ: Final[float] = 0.5
BACKOFF_LATENCY_THRESHOLD_MS: Final[float] = 50.0
MAX_QUERY_POINTS: Final[int] = 500


class TokenBucket:
    """Simple monotonic token bucket enforcing strict per-bus request rate budgets."""

    def __init__(self, rate_per_sec: float, *, capacity: float | None = None) -> None:
        self._rate = max(0.5, rate_per_sec)
        self._capacity = capacity if capacity is not None else max(2.0, self._rate * 0.5)
        self._tokens = self._capacity
        self._last_refill = time.monotonic()

    @property
    def rate_per_sec(self) -> float:
        return self._rate

    def acquire(
        self,
        tokens: float = 1.0,
        *,
        sleep_fn: Callable[[float], None] = time.sleep,
    ) -> None:
        """Wait until `tokens` are available within the bus request budget."""
        while True:
            now = time.monotonic()
            elapsed = max(0.0, now - self._last_refill)
            self._tokens = min(self._capacity, self._tokens + elapsed * self._rate)
            self._last_refill = now
            if self._tokens >= tokens:
                self._tokens -= tokens
                return
            wait_sec = (tokens - self._tokens) / self._rate
            sleep_fn(min(wait_sec, 0.25))


@dataclass(frozen=True, slots=True)
class SamplingPlan:
    """Calculated safe polling plan before starting a recording."""

    requested_hz: float
    effective_hz: float
    clamped: bool
    clamp_reasons: list[str]
    requested_duration_sec: float
    effective_duration_sec: float
    bus_req_budget_per_sec: float
    requests_per_sample: int
    uses_multi_did_batching: bool


def calculate_sampling_plan(
    *,
    bus: BusDefinition,
    ecu: EcuDefinition,
    signals: list[SignalDefinition],
    requested_hz: float,
    requested_duration_sec: float,
) -> SamplingPlan:
    """Compute a guaranteed bus-safe sampling rate and duration respecting all hard caps."""
    if not signals:
        raise ValueError("At least one signal must be specified for recording.")
    if len(signals) > HARD_MAX_SIGNALS:
        raise ValueError(
            f"Too many signals ({len(signals)}). Hard server limit: max {HARD_MAX_SIGNALS} signals per request."
        )
    if requested_hz <= 0 or requested_duration_sec <= 0:
        raise ValueError("Frequency (hz) and duration (duration_sec) must be greater than 0.")

    is_hs = bus.baudrate >= 250_000
    hard_max_hz = HARD_MAX_HZ_HS_CAN if is_hs else HARD_MAX_HZ_MS_CAN
    hard_req_budget = HARD_MAX_REQ_PER_SEC_HS_CAN if is_hs else HARD_MAX_REQ_PER_SEC_MS_CAN
    effective_req_budget = min(hard_req_budget, bus.max_requests_per_sec)

    obd_count = sum(1 for s in signals if s.protocol == "obd2")
    uds_signals = [s for s in signals if s.protocol == "uds"]
    uses_batch = bool(
        ecu.supports_multi_did and ecu.max_dids_per_request > 1 and len(uds_signals) > 1
    )
    if uses_batch:
        uds_reqs = math.ceil(len(uds_signals) / ecu.max_dids_per_request)
    else:
        uds_reqs = len(uds_signals)
    requests_per_sample = max(1, obd_count + uds_reqs)

    raw_budget_hz = effective_req_budget / requests_per_sample
    if raw_budget_hz >= 1.0:
        budget_max_hz = float(math.floor(raw_budget_hz))
    else:
        budget_max_hz = max(MIN_POLL_HZ, round(raw_budget_hz, 2))

    clamp_reasons: list[str] = []

    effective_hz = requested_hz
    if effective_hz > hard_max_hz:
        clamp_reasons.append(
            f"Frequency clamped to hard bus cap ({hard_max_hz:.1f} Hz for {bus.id})."
        )
        effective_hz = hard_max_hz
    if effective_hz > budget_max_hz:
        clamp_reasons.append(
            f"Frequency clamped to bus budget ({budget_max_hz:.2f} Hz for "
            f"{requests_per_sample} req/sample and max {effective_req_budget:.0f} req/s)."
        )
        effective_hz = budget_max_hz
    effective_hz = max(MIN_POLL_HZ, effective_hz)

    effective_duration = requested_duration_sec
    if effective_duration > HARD_MAX_DURATION_SEC:
        clamp_reasons.append(
            f"Duration clamped to hard server cap ({HARD_MAX_DURATION_SEC:.0f} s)."
        )
        effective_duration = HARD_MAX_DURATION_SEC

    return SamplingPlan(
        requested_hz=requested_hz,
        effective_hz=effective_hz,
        clamped=bool(clamp_reasons),
        clamp_reasons=clamp_reasons,
        requested_duration_sec=requested_duration_sec,
        effective_duration_sec=effective_duration,
        bus_req_budget_per_sec=effective_req_budget,
        requests_per_sample=requests_per_sample,
        uses_multi_did_batching=uses_batch,
    )


def _summarize_series(
    timestamps: list[float],
    values_by_signal: dict[str, list[float | int | str | bool | None]],
    units: dict[str, str],
) -> dict[str, dict[str, object]]:
    """Produce a compact statistical + anomaly summary for LLM analysis."""
    summary: dict[str, dict[str, object]] = {}
    for sig_id, vals in values_by_signal.items():
        numeric_points: list[tuple[float, float]] = [
            (t, float(v))
            for t, v in zip(timestamps, vals, strict=False)
            if isinstance(v, (int, float)) and not isinstance(v, bool)
        ]
        if not numeric_points:
            non_null = [v for v in vals if v is not None]
            summary[sig_id] = {
                "unit": units.get(sig_id, ""),
                "valid_samples": len(non_null),
                "first": non_null[0] if non_null else None,
                "last": non_null[-1] if non_null else None,
                "unique_values": list(dict.fromkeys(str(v) for v in non_null))[:10],
            }
            continue

        nums = [v for _, v in numeric_points]
        min_t, min_v = min(numeric_points, key=lambda p: p[1])
        max_t, max_v = max(numeric_points, key=lambda p: p[1])
        mean_v = sum(nums) / len(nums)

        max_step = 0.0
        max_step_t = numeric_points[0][0]
        for idx in range(1, len(numeric_points)):
            delta = numeric_points[idx][1] - numeric_points[idx - 1][1]
            if abs(delta) > abs(max_step):
                max_step = delta
                max_step_t = numeric_points[idx][0]

        notes: list[str] = []
        if sig_id == "engine_rpm" and max_v >= 400.0 and min_v <= 50.0:
            notes.append(f"Motordrehzahl fiel bei t={min_t:.2f}s auf {min_v:.0f} rpm (Absterben/Stall erkannt).")
        elif max_v != min_v and abs(max_step) > 0.25 * (max_v - min_v):
            notes.append(
                f"Starker Sprung ({max_step:+.2f} {units.get(sig_id, '')}) bei t={max_step_t:.2f}s."
            )

        summary[sig_id] = {
            "unit": units.get(sig_id, ""),
            "valid_samples": len(nums),
            "min": round(min_v, 2),
            "min_at_sec": round(min_t, 2),
            "max": round(max_v, 2),
            "max_at_sec": round(max_t, 2),
            "mean": round(mean_v, 2),
            "first": round(nums[0], 2),
            "last": round(nums[-1], 2),
            "largest_step": round(max_step, 2),
            "largest_step_at_sec": round(max_step_t, 2),
            "notable_events": notes,
        }
    return summary


class SignalRecorder:
    """Executes bus-safe time-series recordings and queries stored CSV recordings."""

    def __init__(
        self,
        *,
        obd_client: Obd2Client,
        uds_client: UdsClient,
        recordings_dir: Path,
        audit: AuditLogger,
    ) -> None:
        self._obd = obd_client
        self._uds = uds_client
        self._recordings_dir = recordings_dir
        self._recordings_dir.mkdir(parents=True, exist_ok=True)
        self._audit = audit

    def read_single_sample(
        self,
        *,
        ecu: EcuDefinition,
        signals: list[SignalDefinition],
        bucket: TokenBucket | None = None,
        uses_multi_did_batching: bool = False,
    ) -> tuple[dict[str, float | int | str | bool | None], float, bool, list[str]]:
        """Read one time-correlated sample for the requested signals.

        Returns `(values_by_signal, max_latency_ms, busy_hit, warnings)`.
        """
        values: dict[str, float | int | str | bool | None] = {}
        warnings: list[str] = []
        max_latency_ms = 0.0
        busy_hit = False

        obd_signals = [s for s in signals if s.protocol == "obd2"]
        uds_signals = [s for s in signals if s.protocol == "uds"]

        for sig in obd_signals:
            assert sig.pid is not None
            if bucket is not None:
                bucket.acquire(1.0)
            try:
                resp = self._obd.read_pid(
                    ecu_id=ecu.id,
                    bus=ecu.bus,
                    tx_id=ecu.tx_id,
                    rx_id=ecu.rx_id,
                    pid=sig.pid,
                    timeout_ms=800,
                    extended_addressing=ecu.extended_addressing,
                )
                max_latency_ms = max(max_latency_ms, resp.latency_ms)
                values[sig.id] = decode_signal(resp.data, sig.scaling)
            except UdsNegativeResponseError as exc:
                if exc.nrc == 0x21:
                    busy_hit = True
                values[sig.id] = None
                warnings.append(f"{sig.id}: {exc.message}")

        if uses_multi_did_batching and uds_signals:
            chunk_size = max(1, ecu.max_dids_per_request)
            for idx in range(0, len(uds_signals), chunk_size):
                chunk = uds_signals[idx : idx + chunk_size]
                if bucket is not None:
                    bucket.acquire(1.0)
                try:
                    did_lengths = [
                        (int(s.did or 0), s.scaling.byte_offset + s.scaling.byte_length)
                        for s in chunk
                    ]
                    raw_map, latency = self._uds.read_multi_dids(
                        ecu_id=ecu.id,
                        bus=ecu.bus,
                        tx_id=ecu.tx_id,
                        rx_id=ecu.rx_id,
                        dids_with_lengths=did_lengths,
                        timeout_ms=800,
                        extended_addressing=ecu.extended_addressing,
                    )
                    max_latency_ms = max(max_latency_ms, latency)
                    for sig in chunk:
                        assert sig.did is not None
                        values[sig.id] = decode_signal(raw_map[sig.did], sig.scaling)
                except UdsNegativeResponseError as exc:
                    if exc.nrc == 0x21:
                        busy_hit = True
                    for sig in chunk:
                        values[sig.id] = None
                    warnings.append(exc.message)
        else:
            for sig in uds_signals:
                assert sig.did is not None
                if bucket is not None:
                    bucket.acquire(1.0)
                try:
                    uds_resp = self._uds.read_did(
                        ecu_id=ecu.id,
                        bus=ecu.bus,
                        tx_id=ecu.tx_id,
                        rx_id=ecu.rx_id,
                        did=sig.did,
                        timeout_ms=800,
                        extended_addressing=ecu.extended_addressing,
                    )
                    max_latency_ms = max(max_latency_ms, uds_resp.latency_ms)
                    values[sig.id] = decode_signal(uds_resp.data, sig.scaling)
                except UdsNegativeResponseError as exc:
                    if exc.nrc == 0x21:
                        busy_hit = True
                    values[sig.id] = None
                    warnings.append(f"{sig.id}: {exc.message}")

        return values, max_latency_ms, busy_hit, warnings

    def record(
        self,
        *,
        ecu: EcuDefinition,
        bus: BusDefinition,
        signals: list[SignalDefinition],
        duration_sec: float,
        hz: float,
        sleep_fn: Callable[[float], None] = time.sleep,
    ) -> dict[str, object]:
        """Record signals safely over `duration_sec` at up to `hz`, save CSV, and return summary."""
        plan = calculate_sampling_plan(
            bus=bus,
            ecu=ecu,
            signals=signals,
            requested_hz=hz,
            requested_duration_sec=duration_sec,
        )
        bucket = TokenBucket(plan.bus_req_budget_per_sec)

        current_hz = plan.effective_hz
        backoff_events = 0
        rows: list[dict[str, object]] = []
        timestamps: list[float] = []
        values_by_signal: dict[str, list[float | int | str | bool | None]] = {
            s.id: [] for s in signals
        }
        error_notes: list[str] = []

        t_start = time.monotonic()
        t_end = t_start + plan.effective_duration_sec
        next_tick = t_start

        while True:
            now = time.monotonic()
            if now >= t_end and len(rows) >= 1:
                break
            if now < next_tick:
                sleep_fn(min(next_tick - now, max(0.0, t_end - now)))
            sample_t = round(time.monotonic() - t_start, 3)

            vals, max_lat_ms, busy_hit, sample_warnings = self.read_single_sample(
                ecu=ecu,
                signals=signals,
                bucket=bucket,
                uses_multi_did_batching=plan.uses_multi_did_batching,
            )
            if sample_warnings and len(error_notes) < 10:
                error_notes.extend(sample_warnings[: 10 - len(error_notes)])

            timestamps.append(sample_t)
            row: dict[str, object] = {"t_sec": sample_t}
            for sig in signals:
                v = vals.get(sig.id)
                row[sig.id] = v
                values_by_signal[sig.id].append(v)
            rows.append(row)

            # Adaptive ECU protection (Auto-Backoff)
            if (busy_hit or max_lat_ms > BACKOFF_LATENCY_THRESHOLD_MS) and current_hz > MIN_POLL_HZ:
                new_hz = max(MIN_POLL_HZ, round(current_hz / 2.0, 2))
                if new_hz < current_hz:
                    backoff_events += 1
                    current_hz = new_hz
                    self._audit.log(
                        "recorder_backoff",
                        ecu_id=ecu.id,
                        new_hz=current_hz,
                        max_latency_ms=max_lat_ms,
                        busy_hit=busy_hit,
                    )

            period = 1.0 / current_hz
            next_tick = max(time.monotonic(), next_tick + period)
            if next_tick >= t_end:
                break

        actual_duration = max(0.001, time.monotonic() - t_start)
        actual_avg_hz = round(len(rows) / actual_duration, 2)

        ts_slug = datetime.now(tz=UTC).strftime("%Y%m%dT%H%M%SZ")
        recording_id = f"rec_{ts_slug}_{secrets.token_hex(3)}"
        csv_path = self._recordings_dir / f"{recording_id}.csv"
        meta_path = self._recordings_dir / f"{recording_id}.meta.json"

        fieldnames = ["t_sec", *[s.id for s in signals]]
        with csv_path.open("w", encoding="utf-8", newline="") as fh:
            writer = csv.DictWriter(fh, fieldnames=fieldnames)
            writer.writeheader()
            for r in rows:
                writer.writerow(r)

        units = {s.id: s.unit for s in signals}
        summary = _summarize_series(timestamps, values_by_signal, units)

        meta = {
            "recording_id": recording_id,
            "created_at": datetime.now(tz=UTC).isoformat(),
            "ecu_id": ecu.id,
            "bus_id": bus.id,
            "signals": [s.id for s in signals],
            "units": units,
            "sample_count": len(rows),
            "requested_hz": plan.requested_hz,
            "effective_start_hz": plan.effective_hz,
            "final_hz": current_hz,
            "actual_avg_hz": actual_avg_hz,
            "clamped": plan.clamped,
            "clamp_reasons": plan.clamp_reasons,
            "backoff_events": backoff_events,
            "requested_duration_sec": plan.requested_duration_sec,
            "actual_duration_sec": round(actual_duration, 2),
            "uses_multi_did_batching": plan.uses_multi_did_batching,
            "csv_file": str(csv_path),
        }
        meta_path.write_text(json.dumps(meta, indent=2, ensure_ascii=False), encoding="utf-8")

        self._audit.log(
            "record_signals_completed",
            recording_id=recording_id,
            ecu_id=ecu.id,
            sample_count=len(rows),
            actual_avg_hz=actual_avg_hz,
            backoff_events=backoff_events,
        )

        return {
            **meta,
            "summary": summary,
            "warnings": error_notes,
            "hint": (
                "For full-resolution inspection of a critical time window (e.g. around an "
                f"RPM fluctuation), call `query_recording(recording_id='{recording_id}', "
                "start_sec=..., end_sec=...)`."
            ),
        }

    def query(
        self,
        *,
        recording_id: str,
        start_sec: float = 0.0,
        end_sec: float | None = None,
        signal_ids: list[str] | None = None,
        max_points: int = 200,
    ) -> dict[str, object]:
        """Slice a stored recording by time window at full or bounded resolution."""
        # Prevent path traversal via recording_id
        if "/" in recording_id or "\\" in recording_id or ".." in recording_id:
            raise ValueError(f"Invalid recording_id: {recording_id!r}")

        csv_path = self._recordings_dir / f"{recording_id}.csv"
        meta_path = self._recordings_dir / f"{recording_id}.meta.json"
        if not csv_path.is_file() or not meta_path.is_file():
            raise FileNotFoundError(f"Recording '{recording_id}' not found.")

        meta = json.loads(meta_path.read_text(encoding="utf-8"))
        available_signals: list[str] = list(meta.get("signals", []))
        selected_signals = signal_ids if signal_ids else available_signals
        unknown = [s for s in selected_signals if s not in available_signals]
        if unknown:
            raise ValueError(
                f"Unknown signals in recording '{recording_id}': {', '.join(unknown)}. "
                f"Available: {', '.join(available_signals)}"
            )

        capped_points = max(1, min(max_points, MAX_QUERY_POINTS))
        matched: list[dict[str, object]] = []
        with csv_path.open("r", encoding="utf-8", newline="") as fh:
            reader = csv.DictReader(fh)
            for row in reader:
                t_val = float(row["t_sec"])
                if t_val < start_sec:
                    continue
                if end_sec is not None and t_val > end_sec:
                    continue
                entry: dict[str, object] = {"t_sec": t_val}
                for sig_id in selected_signals:
                    raw_cell = row.get(sig_id, "")
                    if raw_cell == "" or raw_cell is None:
                        entry[sig_id] = None
                    else:
                        try:
                            entry[sig_id] = float(raw_cell)
                        except ValueError:
                            entry[sig_id] = raw_cell
                matched.append(entry)

        downsampled = False
        if len(matched) > capped_points:
            downsampled = True
            step = len(matched) / capped_points
            matched = [matched[int(i * step)] for i in range(capped_points)]

        return {
            "recording_id": recording_id,
            "ecu_id": meta.get("ecu_id"),
            "window": {"start_sec": start_sec, "end_sec": end_sec},
            "units": {s: meta.get("units", {}).get(s, "") for s in selected_signals},
            "returned_points": len(matched),
            "downsampled": downsampled,
            "clamped": max_points > MAX_QUERY_POINTS,
            "max_points_applied": capped_points,
            "samples": matched,
        }
