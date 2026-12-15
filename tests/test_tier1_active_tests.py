"""Tests for Phase 3 Tier-1 active diagnostic/actuator tests, preconditions, and watchdog auto-stop."""

from __future__ import annotations

import time
from pathlib import Path

import pytest

from obd_mcp.config import ServerConfig, StorageConfig
from obd_mcp.core.diagnostics import DiagnosticService
from obd_mcp.errors import PreconditionFailedError, SafetyBlockedError
from obd_mcp.profiles.loader import load_vehicle_profile
from obd_mcp.profiles.schema import DiagnosticActionDefinition, PreconditionSpec
from obd_mcp.transport.mock import MockVehicleTransport

PROJECT_ROOT = Path(__file__).resolve().parents[1]


def _make_tier1_service(
    tmp_path: Path,
    *,
    engine_running: bool = False,
) -> tuple[DiagnosticService, MockVehicleTransport]:
    base_profile = load_vehicle_profile(PROJECT_ROOT / "profiles/vehicles/generic_obd2.yaml")
    ecm = base_profile.get_ecu("ecm")
    actions = [
        DiagnosticActionDefinition(
            id="egr_valve_test",
            name="EGR Valve Actuation Test",
            description="Actuate EGR valve (0-100%)",
            service="io_control_0x2f",
            identifier=0x1234,
            allowed_param_min=0,
            allowed_param_max=100,
            default_params_hex="32",
            risk_level="active_test",
            is_two_phase=True,
            max_duration_sec=10,
            preconditions=PreconditionSpec(
                engine_state="off",
                max_vehicle_speed_kmh=0.0,
                min_vbatt_v=11.8,
            ),
            user_warning="WARNING: Physically actuates EGR valve. Keep hands clear and engine OFF.",
            verified=True,
            source="unit_test",
        ),
        DiagnosticActionDefinition(
            id="fan_routine_test",
            name="Cooling Fan Routine Test",
            service="routine_0x31",
            identifier=0x0201,
            risk_level="active_test",
            is_two_phase=True,
            max_duration_sec=10,
            preconditions=PreconditionSpec(
                engine_state="off",
                max_vehicle_speed_kmh=0.0,
                min_vbatt_v=11.8,
            ),
            user_warning="WARNING: Spins radiator cooling fan. Keep hands out of engine bay.",
            verified=True,
            source="unit_test",
        ),
        DiagnosticActionDefinition(
            id="egr_flow_running_test",
            name="EGR Flow Check (Engine Idling)",
            service="routine_0x31",
            identifier=0x0202,
            risk_level="active_test",
            is_two_phase=True,
            max_duration_sec=10,
            preconditions=PreconditionSpec(
                engine_state="running",
                max_vehicle_speed_kmh=0.0,
                min_vbatt_v=11.8,
            ),
            user_warning="WARNING: Exercises EGR valve while engine idles.",
            verified=True,
            source="unit_test",
        ),
        DiagnosticActionDefinition(
            id="any_state_test",
            name="Stationary Relay Check",
            service="io_control_0x2f",
            identifier=0x1235,
            preconditions=PreconditionSpec(
                engine_state="any",
                max_vehicle_speed_kmh=0.0,
                min_vbatt_v=11.8,
            ),
            user_warning="WARNING: Cycles auxiliary relay while stationary.",
            verified=True,
            source="unit_test",
        ),
        DiagnosticActionDefinition(
            id="unverified_test",
            name="Unverified Actuator",
            service="io_control_0x2f",
            identifier=0x9999,
            user_warning="WARNING: Unverified action must always be rejected.",
            verified=False,
        ),
    ]
    ecm_with_actions = ecm.model_copy(update={"diagnostic_actions": actions})
    profile = base_profile.model_copy(update={"ecus": {**base_profile.ecus, "ecm": ecm_with_actions}})

    # When engine_running=False, force braking_stall_d5 at stalled phase (t=20s -> 0 rpm, 0 km/h, 12.6V)
    transport = MockVehicleTransport(
        scenario="normal_idle" if engine_running else "braking_stall_d5",
        vbatt_v=12.6,
    )
    if not engine_running:
        transport._start_monotonic = time.monotonic() - 20.0

    cfg = ServerConfig(
        vehicle={"context_file": str(tmp_path / "vehicle_context.yaml")},  # type: ignore[arg-type]
        storage=StorageConfig(
            logs_dir=str(tmp_path / "logs"),
            recordings_dir=str(tmp_path / "recordings"),
            backups_dir=str(tmp_path / "backups"),
        ),
    )
    service = DiagnosticService(
        config=cfg,
        profile=profile,
        transport=transport,
        project_root=PROJECT_ROOT,
    )
    return service, transport


def test_unverified_action_always_blocked(tmp_path: Path) -> None:
    service, _ = _make_tier1_service(tmp_path, engine_running=False)
    with pytest.raises(SafetyBlockedError):
        service.prepare_diagnostic_action(ecu_id="ecm", action_id="unverified_test")


def test_engine_running_blocks_preconditions_and_issues_no_token(tmp_path: Path) -> None:
    service, _ = _make_tier1_service(tmp_path, engine_running=True)
    prep = service.prepare_diagnostic_action(ecu_id="ecm", action_id="egr_valve_test")
    assert prep["status"] == "preconditions_failed"
    assert "confirmation_token" not in prep

    # 'running' action passes when engine idles and fails when engine is off
    prep_running = service.prepare_diagnostic_action(
        ecu_id="ecm", action_id="egr_flow_running_test"
    )
    assert prep_running["status"] == "prepared"

    service_off, _ = _make_tier1_service(tmp_path, engine_running=False)
    prep_off_fail = service_off.prepare_diagnostic_action(
        ecu_id="ecm", action_id="egr_flow_running_test"
    )
    assert prep_off_fail["status"] == "preconditions_failed"

    # 'any' action passes regardless of engine state (as long as stationary & VBatt ok)
    assert (
        service.prepare_diagnostic_action(ecu_id="ecm", action_id="any_state_test")["status"]
        == "prepared"
    )
    assert (
        service_off.prepare_diagnostic_action(ecu_id="ecm", action_id="any_state_test")["status"]
        == "prepared"
    )


def test_two_step_io_control_lifecycle_and_manual_stop(tmp_path: Path) -> None:
    service, transport = _make_tier1_service(tmp_path, engine_running=False)

    # Direct execute with invalid token MUST fail
    with pytest.raises(SafetyBlockedError):
        service.execute_diagnostic_action(
            ecu_id="ecm", action_id="egr_valve_test", confirmation_token="tok_fake"
        )

    # Step 1: Prepare
    prep = service.prepare_diagnostic_action(
        ecu_id="ecm", action_id="egr_valve_test", param_value=50
    )
    assert prep["status"] == "prepared"
    token = str(prep["confirmation_token"])

    # Step 2: Execute
    running = service.execute_diagnostic_action(
        ecu_id="ecm", action_id="egr_valve_test", confirmation_token=token
    )
    assert running["status"] == "running"
    session_id = str(running["session_id"])
    assert 0x1234 in transport._ecus[0x7E0].active_io_controls
    assert transport._ecus[0x7E0].session_type == 0x03

    # Second concurrent action on same ECU MUST be rejected
    with pytest.raises(PreconditionFailedError):
        service.prepare_diagnostic_action(ecu_id="ecm", action_id="fan_routine_test")

    # Step 3: Manual stop returns control to ECU + Default Session
    stopped = service.stop_diagnostic_action(session_id)
    assert stopped["status"] == "stopped"
    assert 0x1234 not in transport._ecus[0x7E0].active_io_controls
    assert transport._ecus[0x7E0].session_type == 0x01


def test_watchdog_auto_stops_and_returns_control_to_ecu(tmp_path: Path) -> None:
    service, transport = _make_tier1_service(tmp_path, engine_running=False)
    prep = service.prepare_diagnostic_action(ecu_id="ecm", action_id="egr_valve_test")
    token = str(prep["confirmation_token"])

    service.execute_diagnostic_action(
        ecu_id="ecm",
        action_id="egr_valve_test",
        confirmation_token=token,
        duration_sec=0.15,
    )
    assert 0x1234 in transport._ecus[0x7E0].active_io_controls

    # Wait for server-side watchdog to fire automatically
    time.sleep(0.35)

    assert 0x1234 not in transport._ecus[0x7E0].active_io_controls
    assert transport._ecus[0x7E0].session_type == 0x01
    sessions = service.get_active_diagnostic_sessions()
    assert sessions["active_sessions"] == []
    auto_stops = sessions["recent_watchdog_auto_stops"]
    assert isinstance(auto_stops, list) and len(auto_stops) == 1


def test_emergency_stop_all_stops_routine_immediately(tmp_path: Path) -> None:
    service, transport = _make_tier1_service(tmp_path, engine_running=False)
    prep = service.prepare_diagnostic_action(ecu_id="ecm", action_id="fan_routine_test")
    service.execute_diagnostic_action(
        ecu_id="ecm",
        action_id="fan_routine_test",
        confirmation_token=str(prep["confirmation_token"]),
    )
    assert 0x0201 in transport._ecus[0x7E0].active_routines

    res = service.emergency_stop_all()
    assert res["status"] == "all_stopped"
    assert res["stopped_count"] == 1
    assert 0x0201 not in transport._ecus[0x7E0].active_routines
    assert transport._ecus[0x7E0].session_type == 0x01
