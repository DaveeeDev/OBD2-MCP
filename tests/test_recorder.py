"""Tests for bus-safe SignalRecorder hard caps, batching, adaptive backoff, and slicing."""

from __future__ import annotations

from pathlib import Path

import pytest

from obd_mcp.core.audit import AuditLogger
from obd_mcp.core.recorder import (
    HARD_MAX_DURATION_SEC,
    HARD_MAX_HZ_HS_CAN,
    HARD_MAX_HZ_MS_CAN,
    HARD_MAX_SIGNALS,
    SignalRecorder,
    calculate_sampling_plan,
)
from obd_mcp.profiles.loader import load_vehicle_profile
from obd_mcp.profiles.schema import BusDefinition, EcuDefinition, SignalDefinition
from obd_mcp.protocol.obd2 import Obd2Client
from obd_mcp.protocol.uds import UdsClient
from obd_mcp.safety.firewall import SafetyFirewall
from obd_mcp.transport.mock import MockVehicleTransport

PROJECT_ROOT = Path(__file__).resolve().parents[1]


def test_sampling_plan_enforces_hard_caps() -> None:
    profile = load_vehicle_profile(PROJECT_ROOT / "profiles/vehicles/generic_obd2.yaml")
    ecm = profile.get_ecu("ecm")
    hs_bus = profile.get_bus("hs_can")
    ms_bus = BusDefinition(
        id="ms_can",
        name="Medium-Speed CAN",
        baudrate=125000,
        obd_pins=[3, 11],
        max_requests_per_sec=8.0,
    )

    # 1 signal at 50 Hz over 300 s -> clamped to 10 Hz & 120 s on HS-CAN
    plan = calculate_sampling_plan(
        bus=hs_bus,
        ecu=ecm,
        signals=[ecm.signals[0]],
        requested_hz=50.0,
        requested_duration_sec=300.0,
    )
    assert plan.clamped is True
    assert plan.effective_hz == HARD_MAX_HZ_HS_CAN
    assert plan.effective_duration_sec == HARD_MAX_DURATION_SEC

    # 6 single-PID OBD signals at 10 Hz on HS-CAN (20 req/s) -> clamped to floor(20/6) = 3.0 Hz
    plan_multi = calculate_sampling_plan(
        bus=hs_bus,
        ecu=ecm,
        signals=ecm.signals[:6],
        requested_hz=10.0,
        requested_duration_sec=10.0,
    )
    assert plan_multi.clamped is True
    assert plan_multi.effective_hz == 3.0

    # MS-CAN hard cap <= 5 Hz
    plan_ms = calculate_sampling_plan(
        bus=ms_bus,
        ecu=ecm,
        signals=[ecm.signals[0]],
        requested_hz=10.0,
        requested_duration_sec=10.0,
    )
    assert plan_ms.effective_hz == HARD_MAX_HZ_MS_CAN

    # Exceeding HARD_MAX_SIGNALS raises ValueError
    with pytest.raises(ValueError):
        calculate_sampling_plan(
            bus=hs_bus,
            ecu=ecm,
            signals=ecm.signals[: HARD_MAX_SIGNALS + 1],
            requested_hz=2.0,
            requested_duration_sec=5.0,
        )


def test_sampling_plan_multi_did_batching_allows_10hz() -> None:
    profile = load_vehicle_profile(PROJECT_ROOT / "profiles/vehicles/generic_obd2.yaml")
    hs_bus = profile.get_bus("hs_can")
    uds_sigs = [
        SignalDefinition(
            id=f"uds_sig_{i}",
            name=f"UDS Signal {i}",
            protocol="uds",
            did=0x1000 + i,
            verified=True,
        )
        for i in range(6)
    ]
    batched_ecu = EcuDefinition(
        id="ecm_batched",
        name="Batched ECM",
        bus="hs_can",
        tx_id=0x7E0,
        rx_id=0x7E8,
        supports_multi_did=True,
        max_dids_per_request=6,
        signals=uds_sigs,
    )
    plan = calculate_sampling_plan(
        bus=hs_bus,
        ecu=batched_ecu,
        signals=uds_sigs,
        requested_hz=10.0,
        requested_duration_sec=30.0,
    )
    assert plan.uses_multi_did_batching is True
    assert plan.requests_per_sample == 1
    assert plan.effective_hz == 10.0
    assert plan.clamped is False


def test_record_signals_and_query_recording_with_backoff(tmp_path: Path) -> None:
    profile = load_vehicle_profile(PROJECT_ROOT / "profiles/vehicles/generic_obd2.yaml")
    ecm = profile.get_ecu("ecm")
    hs_bus = profile.get_bus("hs_can")
    transport = MockVehicleTransport(scenario="braking_stall_d5")
    transport.inject_busy_responses(1)

    fw = SafetyFirewall(allow_clear_dtcs=False)
    audit = AuditLogger(tmp_path / "logs")
    recorder = SignalRecorder(
        obd_client=Obd2Client(transport, fw),
        uds_client=UdsClient(transport, fw),
        recordings_dir=tmp_path / "recordings",
        audit=audit,
    )
    selected = [profile.get_signal("ecm", "engine_rpm"), profile.get_signal("ecm", "vehicle_speed_kmh")]
    result = recorder.record(
        ecu=ecm,
        bus=hs_bus,
        signals=selected,
        duration_sec=0.6,
        hz=10.0,
    )

    rec_id = str(result["recording_id"])
    sample_count = result["sample_count"]
    backoff_events = result["backoff_events"]
    assert isinstance(sample_count, int) and sample_count >= 2
    assert isinstance(backoff_events, int) and backoff_events >= 1
    assert Path(str(result["csv_file"])).is_file()

    sliced = recorder.query(recording_id=rec_id, start_sec=0.0, end_sec=1.0, signal_ids=["engine_rpm"])
    assert sliced["recording_id"] == rec_id
    returned_points = sliced["returned_points"]
    assert isinstance(returned_points, int) and returned_points >= 2

    # Path traversal blocked
    with pytest.raises(ValueError):
        recorder.query(recording_id="../secret")
