"""End-to-end tests for DiagnosticService, FastMCP tool registration, and transport factory."""

from __future__ import annotations

import json
from pathlib import Path

import pytest
from fastmcp import Client

from obd_mcp.config import (
    J2534DllBridgeConfig,
    J2534NativeConfig,
    SafetyPolicyConfig,
    ServerConfig,
    SocketCanConfig,
    StorageConfig,
    TransportConfig,
)
from obd_mcp.core.diagnostics import DiagnosticService
from obd_mcp.mcp.server import create_mcp_server
from obd_mcp.profiles.loader import load_vehicle_profile
from obd_mcp.transport.base import ConnectionState
from obd_mcp.transport.factory import create_transport
from obd_mcp.transport.j2534_dll_bridge import J2534DllBridgeTransport
from obd_mcp.transport.j2534_native import J2534NativeTransport
from obd_mcp.transport.mock import MockVehicleTransport
from obd_mcp.transport.socketcan import SocketCanTransport

PROJECT_ROOT = Path(__file__).resolve().parents[1]


def _make_service(
    tmp_path: Path,
    *,
    allow_clear_dtcs: bool = False,
    scenario: str = "braking_stall_d5",
) -> DiagnosticService:
    profile = load_vehicle_profile(PROJECT_ROOT / "profiles/vehicles/generic_obd2.yaml")
    cfg = ServerConfig(
        vehicle={"context_file": str(tmp_path / "vehicle_context.yaml")},  # type: ignore[arg-type]
        safety=SafetyPolicyConfig(allow_clear_dtcs=allow_clear_dtcs),
        storage=StorageConfig(
            logs_dir=str(tmp_path / "logs"),
            recordings_dir=str(tmp_path / "recordings"),
            backups_dir=str(tmp_path / "backups"),
        ),
    )
    transport = MockVehicleTransport(scenario=scenario)  # type: ignore[arg-type]
    return DiagnosticService(
        config=cfg,
        profile=profile,
        transport=transport,
        project_root=PROJECT_ROOT,
    )


@pytest.mark.asyncio
async def test_mcp_read_only_tools_and_hidden_clear_dtcs_by_default(tmp_path: Path) -> None:
    service = _make_service(tmp_path, allow_clear_dtcs=False)
    mcp = create_mcp_server(service)

    async with Client(mcp) as client:
        tools = await client.list_tools()
        tool_names = {t.name for t in tools}

        expected_tier0 = {
            "get_connection_status",
            "list_ecus",
            "read_ecu_info",
            "read_dtcs",
            "read_freeze_frame",
            "read_uds_dtc_details",
            "read_obd_readiness",
            "read_uds_did",
            "discover_uds_dids",
            "add_ecu_signal",
            "add_ecu_signals_batch",
            "add_ecu_identification_did",
            "add_platform_dtcs",
            "list_available_signals",
            "read_snapshot",
            "record_signals",
            "query_recording",
            "discover_ecus",
            "save_discovered_profile",
            "switch_vehicle_profile",
            "list_vehicle_profiles",
            "get_vehicle_context",
            "update_vehicle_context",
            "get_active_diagnostic_sessions",
            "list_diagnostic_actions",
            "prepare_diagnostic_action",
            "execute_diagnostic_action",
            "stop_diagnostic_action",
            "emergency_stop_all",
        }
        assert expected_tier0.issubset(tool_names)
        assert "prepare_clear_dtcs" not in tool_names
        assert "clear_dtcs" not in tool_names

        for tool in tools:
            assert tool.annotations is not None
            if tool.name == "execute_diagnostic_action":
                assert tool.annotations.destructive_hint is True
                assert tool.annotations.read_only_hint is False
            else:
                assert tool.annotations.destructive_hint is False
                if tool.name not in {
                    "update_vehicle_context",
                    "save_discovered_profile",
                    "switch_vehicle_profile",
                    "add_ecu_signal",
                    "add_ecu_signals_batch",
                    "add_ecu_identification_did",
                    "add_platform_dtcs",
                    "stop_diagnostic_action",
                    "emergency_stop_all",
                }:
                    assert tool.annotations.read_only_hint is True

        prompts = await client.list_prompts()
        assert any(p.name == "start_diagnosis" for p in prompts)

        ctx_res = await client.call_tool("get_vehicle_context", {})
        ctx_payload = json.loads(ctx_res.content[0].text)
        assert ctx_payload["configured"] is False
        assert "model_year" in ctx_payload["missing_fields"]

        upd_res = await client.call_tool(
            "update_vehicle_context",
            {
                "make": "Volvo",
                "model": "V70",
                "model_year": 2008,
                "platform": "P3",
                "engine_code": "D5244T4",
                "add_note": "2008 V70 D5 is always P3 D5244T4",
                "signal_notes": {
                    "dpf_diff_pressure": {
                        "ecu_id": "ecm",
                        "identifier": "DID 0x1234",
                        "represents": "DPF differential pressure",
                        "unit": "kPa",
                        "encoding_notes": "Little-endian uint16 (swapped word order), scale 0.01",
                    }
                },
            },
        )
        upd_payload = json.loads(upd_res.content[0].text)
        assert upd_payload["status"] == "saved"
        assert upd_payload["missing_fields"] == []
        assert upd_payload["vehicle_context"]["platform"] == "P3"
        assert "Little-endian" in (
            upd_payload["vehicle_context"]["signal_notes"]["dpf_diff_pressure"]["encoding_notes"]
        )

        prof_res = await client.call_tool("list_vehicle_profiles", {})
        prof_payload = json.loads(prof_res.content[0].text)
        assert prof_payload["currently_loaded_profile_id"] == "generic_obd2"
        assert any(
            p["id"] == "generic_obd2" and p["is_currently_loaded"] is True
            for p in prof_payload["available_profiles"]
        )
        assert prof_payload["vehicle_context"]["model_year"] == 2008

        status_res = await client.call_tool("get_connection_status", {})
        payload = json.loads(status_res.content[0].text)
        assert payload["state"] == "VEHICLE_CONNECTED"
        assert payload["safety_policy"]["coding_and_flashing"] == "PERMANENTLY_BLOCKED"

        dtcs_res = await client.call_tool("read_dtcs", {"ecu_id": "ecm"})
        dtcs_payload = json.loads(dtcs_res.content[0].text)
        codes = {d["code"] for d in dtcs_payload["dtcs"]}
        assert {"P0404", "P0402", "P0087"}.issubset(codes)

        ff_res = await client.call_tool("read_freeze_frame", {"ecu_id": "ecm"})
        ff_payload = json.loads(ff_res.content[0].text)
        assert ff_payload["available"] is True
        assert ff_payload["trigger_dtc"] == "P0404"

        snap_res = await client.call_tool(
            "read_snapshot",
            {"ecu_id": "ecm", "signal_ids": ["engine_rpm", "coolant_temp_c", "egr_error_pct"]},
        )
        snap_payload = json.loads(snap_res.content[0].text)
        assert snap_payload["readings"]["coolant_temp_c"]["value"] == 86.0


@pytest.mark.asyncio
async def test_mcp_optin_clear_dtcs_two_step_backup_and_warning(tmp_path: Path) -> None:
    service = _make_service(tmp_path, allow_clear_dtcs=True)
    mcp = create_mcp_server(service)

    async with Client(mcp) as client:
        tools = {t.name: t for t in await client.list_tools()}
        assert "prepare_clear_dtcs" in tools
        assert "clear_dtcs" in tools
        assert tools["clear_dtcs"].annotations is not None
        assert tools["clear_dtcs"].annotations.destructive_hint is True

        # Wrong token MUST fail
        bad = await client.call_tool(
            "clear_dtcs", {"ecu_id": "ecm", "confirmation_token": "tok_invalid"}
        )
        bad_payload = json.loads(bad.content[0].text)
        assert bad_payload["status"] == "error"
        assert bad_payload["error_type"] == "SafetyBlockedError"

        # Step 1: Prepare -> returns warning envelope & token
        prep = await client.call_tool("prepare_clear_dtcs", {"ecu_id": "ecm"})
        prep_payload = json.loads(prep.content[0].text)
        assert prep_payload["safety"]["is_dangerous"] is True
        assert "WARNING" in prep_payload["safety"]["user_warning"]
        token = prep_payload["confirmation_token"]

        # Step 2: Execute -> creates backup file & clears DTCs
        cleared = await client.call_tool(
            "clear_dtcs", {"ecu_id": "ecm", "confirmation_token": token}
        )
        cleared_payload = json.loads(cleared.content[0].text)
        assert cleared_payload["status"] == "cleared"
        backup_file = Path(cleared_payload["backup_file"])
        assert backup_file.is_file()
        backup_json = json.loads(backup_file.read_text(encoding="utf-8"))
        assert backup_json["dtcs"]["dtc_count"] >= 3

        # Verify DTCs are now empty on ECM
        after = await client.call_tool("read_dtcs", {"ecu_id": "ecm"})
        after_payload = json.loads(after.content[0].text)
        assert after_payload["dtc_count"] == 0


def test_no_vehicle_desk_state(tmp_path: Path) -> None:
    service = _make_service(tmp_path, scenario="no_vehicle")
    status = service.get_connection_status()
    assert status["state"] == ConnectionState.ADAPTER_READY_NO_VEHICLE.value
    assert status["vehicle_responding"] is False


def test_uds_read_dtcs_filters_non_fault_status_0x40_0x50_by_default(tmp_path: Path) -> None:
    """Regression test: UDS 0x19 should filter healthy 0x40/0x50 monitors when querying mask 0x2F."""
    service = _make_service(tmp_path)
    transport = service._transport
    assert isinstance(transport, MockVehicleTransport)
    transport._ecus[0x7E0].stored_dtcs = [
        ("P0404", 0x2F),  # real active/confirmed fault
        ("P0101", 0x50),  # testNotCompleted only -> NOT a fault
        ("P0409", 0x40),  # testNotCompletedThisOpCycle only -> NOT a fault
    ]

    default_res = service.read_dtcs(ecu_id="ecm")
    default_dtcs = default_res["dtcs"]
    assert isinstance(default_dtcs, list)
    uds_default = [d["code"] for d in default_dtcs if d["protocol"] == "uds"]
    assert uds_default == ["P0404"]

    all_res = service.read_dtcs(ecu_id="ecm", include_inactive=True)
    all_dtcs = all_res["dtcs"]
    assert isinstance(all_dtcs, list)
    uds_all = {d["code"] for d in all_dtcs if d["protocol"] == "uds"}
    assert uds_all == {"P0404", "P0101", "P0409"}


def test_discover_ecus_and_save_discovered_profile(tmp_path: Path) -> None:
    """Verify read-only CAN ID discovery and schema-validated local profile draft export."""
    # Point project_root to a temp copy containing profiles/base so we never pollute repo profiles
    base_dir = tmp_path / "profiles" / "base"
    base_dir.mkdir(parents=True)
    for fname in ("obd2_generic.yaml", "generic_platform.yaml", "generic_ecm.yaml"):
        (base_dir / fname).write_text(
            (PROJECT_ROOT / "profiles" / "base" / fname).read_text(encoding="utf-8"),
            encoding="utf-8",
        )

    profile = load_vehicle_profile(PROJECT_ROOT / "profiles/vehicles/generic_obd2.yaml")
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
        transport=MockVehicleTransport(scenario="braking_stall_d5"),
        project_root=tmp_path,
    )

    scan = service.discover_ecus(bus="hs_can", tx_start=0x720, tx_end=0x7E5, timeout_ms=40)
    ecus = scan["discovered_ecus"]
    assert isinstance(ecus, list)
    found_tx = {e["tx_id"] for e in ecus}
    assert {"0x726", "0x760", "0x7E0"}.issubset(found_tx)

    saved = service.save_discovered_profile(
        profile_id="test_volvo_p3",
        name="Test Volvo P3",
        make="Volvo",
        model="V70",
        year=2008,
        engine_code="D5244T4",
        platform="P3",
        ecus=[
            {
                "id": "ecm",
                "name": "Engine Control Module",
                "role": "Engine",
                "bus": "hs_can",
                "tx_id": "0x7E0",
                "rx_id": "0x7E8",
                "supports_obd2": True,
                "identification_dids": ["0xF190"],
            },
            {
                "id": "cem",
                "name": "Central Electronic Module",
                "role": "Gateway",
                "bus": "hs_can",
                "tx_id": "0x726",
                "rx_id": "0x72E",
                "supports_obd2": False,
                "identification_dids": ["0xF190", "0xF188", "0xF191"],
            },
        ],
    )
    assert saved["status"] == "saved"
    assert saved["activated"] is True
    assert saved["ecu_count"] == 2
    assert saved["platform"] == "platforms/volvo_p3/platform.yaml"
    assert saved["profile_path"] == "profiles/vehicles/test_volvo_p3.yaml"
    assert service.profile.id == "test_volvo_p3"
    assert service.profile.platform_id == "p3"
    assert (tmp_path / "profiles/platforms/volvo_p3/ecm_d5244t4.yaml").is_file()
    assert (tmp_path / str(saved["profile_path"])).is_file()

    # Saving a second engine variant on the same platform creates ecm_b6304t2.yaml & reuses cem.yaml
    saved_t6 = service.save_discovered_profile(
        profile_id="test_volvo_p3_t6",
        name="Test Volvo P3 T6",
        make="Volvo",
        model="V70",
        year=2009,
        engine_code="B6304T2",
        platform="P3",
        ecus=[
            {
                "id": "ecm",
                "name": "Engine Control Module (T6)",
                "role": "Engine",
                "bus": "hs_can",
                "tx_id": "0x7E0",
                "rx_id": "0x7E8",
                "supports_obd2": True,
            },
            {
                "id": "cem",
                "name": "Central Electronic Module",
                "role": "Gateway",
                "bus": "hs_can",
                "tx_id": "0x726",
                "rx_id": "0x72E",
                "supports_obd2": False,
            },
        ],
    )
    assert (tmp_path / "profiles/platforms/volvo_p3/ecm_b6304t2.yaml").is_file()
    assert saved_t6["reused_ecus"] == ["platforms/volvo_p3/cem.yaml"]
    assert saved_t6["created_ecus"] == ["platforms/volvo_p3/ecm_b6304t2.yaml"]

    # Verify ms_can discovery is allowed even from generic_obd2 (no Unknown bus error)
    ms_scan = service.discover_ecus(bus="ms_can", tx_start=0x720, tx_end=0x725, timeout_ms=40)
    assert ms_scan["bus"] == "ms_can"
    assert int(str(ms_scan["discovered_count"])) >= 1

    # Verify UDS 0x19 0x04 / 0x06 DTC details and built-in SAE J2012 + FTB decoding
    details = service.read_uds_dtc_details(ecu_id="ecm", dtc_code="P0409", failure_type_byte=0x38)
    assert "EGR" in str(details["dtc_description"])
    assert "Frequency Incorrect" in str(details["failure_type_description"])
    snap = details["snapshot_0x19_0x04"]
    ext = details["extended_data_0x19_0x06"]
    assert isinstance(snap, dict) and snap["available"] is True
    assert isinstance(ext, dict) and ext["available"] is True

    # Verify DTC deduplication across OBD II + UDS
    dedup = service.read_dtcs(ecu_id="ecm", deduplicate=True)
    assert dedup["deduplicated"] is True
    dedup_list = dedup["dtcs"]
    assert isinstance(dedup_list, list)
    p0404_entries = [d for d in dedup_list if d["code"] == "P0404"]
    assert len(p0404_entries) == 1
    assert "obd2:stored" in p0404_entries[0]["sources"]
    assert "uds:uds_0x19" in p0404_entries[0]["sources"]

    # Verify OBD II readiness monitors & counters
    readiness = service.read_obd_readiness(ecu_id="ecm")
    assert readiness["mil_on"] is True
    assert readiness["ignition_type"] == "compression_diesel"
    counters = readiness["counters"]
    assert isinstance(counters, dict) and counters["distance_with_mil_km"] == 142

    # Verify read_uds_did
    did_res = service.read_uds_did(ecu_id="ecm", did="0xF190")
    assert did_res["did"] == "0xF190"
    assert did_res["ascii_preview"] == "YV1BW714081000001"

    # Verify bus-safe discover_uds_dids section scan
    did_scan = service.discover_uds_dids(ecu_id="ecm", did_start="0xF187", did_end="0xF191")
    discovered_dids = did_scan["discovered_dids"]
    assert isinstance(discovered_dids, list)
    found_dids = {d["did"] for d in discovered_dids}
    assert {"0xF187", "0xF188", "0xF190", "0xF191"}.issubset(found_dids)

    # Verify add_ecu_signal writes compact YAML & hot-reloads
    added_sig = service.add_ecu_signal(
        ecu_id="ecm",
        signal_id="vin_uds",
        name="Vehicle Identification Number",
        did="0xF190",
        scaling_kind="ascii",
        byte_length=17,
        category="identification",
        verified=True,
    )
    assert added_sig["status"] == "added"
    assert added_sig["hot_reloaded"] is True
    assert service.profile.get_signal("ecm", "vin_uds").protocol == "uds"

    # Verify add_platform_dtcs writes to platform.yaml & hot-reloads
    added_dtcs = service.add_platform_dtcs(
        {"P1234": "Volvo Manufacturer Specific Test DTC"}
    )
    assert added_dtcs["status"] == "saved"
    assert service.profile.dtc_descriptions["P1234"] == "Volvo Manufacturer Specific Test DTC"


def test_transport_factory_supports_native_and_dll_bridge_switching(tmp_path: Path) -> None:
    native = create_transport(
        TransportConfig(
            backend="j2534_native",
            j2534_native=J2534NativeConfig(library_path=str(tmp_path / "missing.so")),
        ),
        project_root=PROJECT_ROOT,
    )
    assert isinstance(native, J2534NativeTransport)
    status = native.get_status()
    assert status.state == ConnectionState.ADAPTER_DISCONNECTED

    dll_wine = create_transport(
        TransportConfig(
            backend="j2534_dll_bridge",
            j2534_dll_bridge=J2534DllBridgeConfig(mode="wine_stdio"),
        ),
        project_root=PROJECT_ROOT,
    )
    assert isinstance(dll_wine, J2534DllBridgeTransport)

    dll_tcp = create_transport(
        TransportConfig(
            backend="j2534_dll_bridge",
            j2534_dll_bridge=J2534DllBridgeConfig(mode="tcp", tcp_host="127.0.0.1", tcp_port=25340),
        ),
        project_root=PROJECT_ROOT,
    )
    assert isinstance(dll_tcp, J2534DllBridgeTransport)

    can = create_transport(
        TransportConfig(backend="socketcan", socketcan=SocketCanConfig(hs_can_interface="vcan0")),
        project_root=PROJECT_ROOT,
    )
    assert isinstance(can, SocketCanTransport)


def test_parse_dtc_snapshot_and_extended_data() -> None:
    from obd_mcp.profiles.schema import ScalingSpec, SignalDefinition
    from obd_mcp.protocol.uds import parse_dtc_extended_data_record, parse_dtc_snapshot_record

    known = [
        SignalDefinition(
            id="batt_v",
            name="Battery Voltage",
            did=0xDD01,
            unit="V",
            scaling=ScalingSpec(kind="linear", byte_length=2, scale=0.01),
        )
    ]
    # Record 0x10, 2 DIDs: 0xDD01 (0x04B0 = 1200 -> 12.0 V), then unknown 0xDD02
    snap_body = bytes.fromhex("1002DD0104B0DD022F")
    parsed_snap = parse_dtc_snapshot_record(snap_body, known)
    assert parsed_snap["record_number"] == "0x10"
    assert parsed_snap["did_count"] == 2
    decoded = parsed_snap["decoded_dids"]
    assert isinstance(decoded, list) and len(decoded) == 1
    assert decoded[0]["signal_id"] == "batt_v"
    assert decoded[0]["value"] == 12.0
    assert parsed_snap["next_unknown_did"] == "0xDD02"
    assert parsed_snap["unparsed_tail_hex"] == "DD022F"

    ext_parsed = parse_dtc_extended_data_record(bytes.fromhex("01030203"))
    assert ext_parsed["record_number"] == "0x01"
    assert ext_parsed["payload_hex"] == "030203"
    assert ext_parsed["byte_values"] == [3, 2, 3]


def test_add_ecu_identification_did_refuses_base_and_saves_custom(tmp_path: Path) -> None:
    import shutil

    shutil.copytree(PROJECT_ROOT / "profiles" / "base", tmp_path / "profiles" / "base")
    veh_dir = tmp_path / "profiles" / "vehicles"
    veh_dir.mkdir(parents=True)
    shutil.copy2(PROJECT_ROOT / "profiles" / "vehicles" / "generic_obd2.yaml", veh_dir / "generic_obd2.yaml")

    cfg = ServerConfig(
        vehicle={"context_file": str(tmp_path / "vehicle_context.yaml")},  # type: ignore[arg-type]
        safety=SafetyPolicyConfig(allow_clear_dtcs=False),
        storage=StorageConfig(
            logs_dir=str(tmp_path / "logs"),
            recordings_dir=str(tmp_path / "recordings"),
            backups_dir=str(tmp_path / "backups"),
        ),
    )
    service = DiagnosticService(
        config=cfg,
        profile=load_vehicle_profile(veh_dir / "generic_obd2.yaml"),
        transport=MockVehicleTransport(scenario="braking_stall_d5"),
        project_root=tmp_path,
    )
    # Default profile points to profiles/base/ -> must be refused
    with pytest.raises(ValueError, match="profiles/base/"):
        service.add_ecu_identification_did(ecu_id="ecm", did="0xF180")

    plat_dir = tmp_path / "profiles" / "platforms" / "test_plat"
    plat_dir.mkdir(parents=True)
    (plat_dir / "platform.yaml").write_text(
        "id: test_plat\nname: Test Platform\n"
        "buses:\n  - id: hs_can\n    name: HS-CAN\n    baudrate: 500000\n    obd_pins: [6, 14]\n",
        encoding="utf-8",
    )
    (plat_dir / "ecm.yaml").write_text(
        "id: ecm\nname: Engine Control Module\nbus: hs_can\n"
        "tx_id: 0x7E0\nrx_id: 0x7E8\ninherit_obd2_base: true\n"
        "identification_dids: [0xF190]\n",
        encoding="utf-8",
    )
    veh_file = veh_dir / "test_car.yaml"
    veh_file.write_text(
        "id: test_car\nname: Test Car\nmake: Test\nmodel: Car\nyear: 2007\n"
        "base_obd2: ../base/obd2_generic.yaml\n"
        "platform: ../platforms/test_plat/platform.yaml\n"
        "ecus:\n  - ../platforms/test_plat/ecm.yaml\n",
        encoding="utf-8",
    )
    service.switch_vehicle_profile("profiles/vehicles/test_car.yaml")

    res = service.add_ecu_identification_did(ecu_id="ecm", did="0xF18C")
    assert res["status"] == "added"
    assert res["did"] == "0xF18C"
    assert res["did_name"] == "ecu_serial_number"
    assert res["identification_dids"] == ["0xF190", "0xF18C"]

    res_dup = service.add_ecu_identification_did(ecu_id="ecm", did="0xF18C")
    assert res_dup["status"] == "already_present"

    batch_res = service.add_ecu_signals_batch(
        ecu_id="ecm",
        signals=[
            {
                "signal_id": "big_raw_block",
                "name": "Big Raw Block",
                "did": "0xDB1D",
                "scaling_kind": "raw_hex",
                "byte_length": 128,
                "verified": False,
            },
            {
                "signal_id": "verified_test_sig",
                "name": "Verified Test Signal",
                "did": "0xD901",
                "scaling_kind": "linear",
                "byte_length": 2,
                "verified": True,
            },
        ],
    )
    assert batch_res["added"] == 2

    filtered = service.list_available_signals(ecu_id="ecm")
    ecm_ids_default = {s["id"] for s in filtered["signals_by_ecu"]["ecm"]}  # type: ignore[index]
    assert "verified_test_sig" in ecm_ids_default
    assert "big_raw_block" not in ecm_ids_default
    assert filtered["omitted_unverified_by_ecu"] == {"ecm": 1}

    unfiltered = service.list_available_signals(ecu_id="ecm", include_unverified=True)
    ecm_ids_all = {s["id"] for s in unfiltered["signals_by_ecu"]["ecm"]}  # type: ignore[index]
    assert "big_raw_block" in ecm_ids_all


def test_windows_j2534_and_setup_wizard_non_interactive(tmp_path: Path) -> None:
    from obd_mcp.setup_wizard import build_mcp_client_snippet, setup_main
    from obd_mcp.transport.windows_j2534 import discover_windows_j2534_drivers

    # On Linux, Windows Registry discovery cleanly returns []
    assert isinstance(discover_windows_j2534_drivers(), list)

    dll_win32 = create_transport(
        TransportConfig(
            backend="j2534_dll_bridge",
            j2534_dll_bridge=J2534DllBridgeConfig(mode="win32_stdio", dll_path="auto"),
        ),
        project_root=PROJECT_ROOT,
    )
    assert isinstance(dll_win32, J2534DllBridgeTransport)

    setup_main(["--project-root", str(tmp_path), "--non-interactive", "--uvx"])
    cfg_file = tmp_path / "config" / "server.yaml"
    assert cfg_file.is_file()
    text = cfg_file.read_text(encoding="utf-8")
    assert "allow_clear_dtcs: false" in text

    snippet = build_mcp_client_snippet(project_root=tmp_path, use_uvx=True)
    assert snippet["obd2"]["command"] == "uvx"  # type: ignore[index]


def test_bench_check_short_output(tmp_path: Path, capsys: pytest.CaptureFixture[str]) -> None:
    from obd_mcp.cli import bench_check_main

    cfg_path = tmp_path / "server.yaml"
    cfg_path.write_text(
        "transport:\n  backend: mock\n",
        encoding="utf-8",
    )
    bench_check_main(["--config", str(cfg_path), "--short"])
    out = capsys.readouterr().out
    assert "State:   VEHICLE_CONNECTED" in out
    assert "Backend: mock" in out
    assert "Buses:" in out
