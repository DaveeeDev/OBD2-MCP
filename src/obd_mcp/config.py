"""Strongly-typed server configuration loaded from YAML and environment overrides."""

from __future__ import annotations

import os
from pathlib import Path
from typing import Literal

import yaml
from pydantic import BaseModel, ConfigDict, Field, ValidationError

from obd_mcp.errors import ConfigurationError

TransportBackendName = Literal["mock", "j2534_native", "j2534_dll_bridge", "socketcan"]
MockScenarioName = Literal["normal_idle", "braking_stall_d5", "no_vehicle"]
DllBridgeMode = Literal["wine_stdio", "win32_stdio", "tcp"]


class VehicleConfig(BaseModel):
    model_config = ConfigDict(extra="forbid")

    profile: str = Field(
        default="profiles/vehicles/generic_obd2.yaml",
        min_length=1,
    )
    context_file: str = Field(
        default="config/vehicle_context.yaml",
        min_length=1,
    )


class MockTransportConfig(BaseModel):
    model_config = ConfigDict(extra="forbid")

    scenario: MockScenarioName = "braking_stall_d5"
    vbatt_v: float = Field(default=12.6, ge=0.0, le=18.0)


class J2534NativeConfig(BaseModel):
    model_config = ConfigDict(extra="forbid")

    library_path: str = "/usr/local/lib/libmongoose_j2534.so"
    serial_device: str | None = "/dev/ttyACM0"
    device_name: str | None = None
    enable_ms_can: bool = True


class J2534DllBridgeConfig(BaseModel):
    model_config = ConfigDict(extra="forbid")

    mode: DllBridgeMode = "wine_stdio"
    dll_path: str = "auto"
    wine_binary: str = "wine"
    wine_prefix: str | None = None
    win32_python: str = r"C:\Python311-32\python.exe"
    bridge_script: str = "scripts/j2534_win32_bridge.py"
    tcp_host: str = "127.0.0.1"
    tcp_port: int = Field(default=25340, ge=1, le=65535)
    rpc_timeout_sec: float = Field(default=10.0, gt=0.5, le=60.0)
    enable_ms_can: bool = True


class SocketCanConfig(BaseModel):
    model_config = ConfigDict(extra="forbid")

    hs_can_interface: str = "can0"
    ms_can_interface: str | None = None


class TransportConfig(BaseModel):
    model_config = ConfigDict(extra="forbid")

    backend: TransportBackendName = "mock"
    mock: MockTransportConfig = Field(default_factory=MockTransportConfig)
    j2534_native: J2534NativeConfig = Field(default_factory=J2534NativeConfig)
    j2534_dll_bridge: J2534DllBridgeConfig = Field(default_factory=J2534DllBridgeConfig)
    socketcan: SocketCanConfig = Field(default_factory=SocketCanConfig)


class SafetyPolicyConfig(BaseModel):
    """User-controlled policy flags. Never modifiable via MCP tools."""

    model_config = ConfigDict(extra="forbid")

    allow_clear_dtcs: bool = False
    confirmation_token_ttl_sec: int = Field(default=60, ge=10, le=300)


class StorageConfig(BaseModel):
    model_config = ConfigDict(extra="forbid")

    logs_dir: str = "logs"
    recordings_dir: str = "recordings"
    backups_dir: str = "backups"


class ServerConfig(BaseModel):
    model_config = ConfigDict(extra="forbid")

    vehicle: VehicleConfig = Field(default_factory=VehicleConfig)
    transport: TransportConfig = Field(default_factory=TransportConfig)
    safety: SafetyPolicyConfig = Field(default_factory=SafetyPolicyConfig)
    storage: StorageConfig = Field(default_factory=StorageConfig)


def find_project_root(start: Path | None = None) -> Path:
    """Locate the repository root containing pyproject.toml and profiles/."""
    candidates = [start] if start is not None else [Path.cwd(), Path(__file__).resolve().parents[2]]
    for base in candidates:
        for candidate in (base, *base.parents):
            if (candidate / "pyproject.toml").is_file() and (candidate / "profiles").is_dir():
                return candidate
        for candidate in (base, *base.parents):
            if (candidate / "profiles").is_dir():
                return candidate
    return Path.cwd()


def resolve_project_path(raw_path: str, project_root: Path) -> Path:
    """Resolve a path relative to project_root unless it is already absolute."""
    path = Path(raw_path)
    if path.is_absolute():
        return path
    return (project_root / path).resolve()


def load_server_config(
    config_path: str | Path | None = None,
    *,
    project_root: Path | None = None,
) -> tuple[ServerConfig, Path]:
    """Load ServerConfig from YAML (optional) with explicit environment overrides.

    Resolution order for config file:
    1. Explicit `config_path` argument
    2. `OBD_CONFIG_PATH` environment variable
    3. `<project_root>/config/server.yaml` (if present)
    4. `<project_root>/config/server.example.yaml` (fallback defaults)
    """
    root = project_root or find_project_root()
    env_cfg = os.environ.get("OBD_CONFIG_PATH")
    raw_cfg = str(config_path) if config_path is not None else env_cfg
    if project_root is None and raw_cfg:
        raw_cfg_path = Path(raw_cfg)
        if raw_cfg_path.is_absolute():
            root = find_project_root(raw_cfg_path.resolve().parent)

    chosen_path: Path | None = None
    if config_path is not None:
        chosen_path = resolve_project_path(str(config_path), root)
        if not chosen_path.is_file():
            raise ConfigurationError(f"Konfigurationsdatei nicht gefunden: {chosen_path}")
    elif env_cfg:
        chosen_path = resolve_project_path(env_cfg, root)
        if not chosen_path.is_file():
            raise ConfigurationError(f"OBD_CONFIG_PATH nicht gefunden: {chosen_path}")
    else:
        local_cfg = root / "config" / "server.yaml"
        example_cfg = root / "config" / "server.example.yaml"
        if local_cfg.is_file():
            chosen_path = local_cfg
        elif example_cfg.is_file():
            chosen_path = example_cfg

    raw_data: dict[str, object] = {}
    if chosen_path is not None:
        try:
            loaded = yaml.safe_load(chosen_path.read_text(encoding="utf-8"))
        except (OSError, yaml.YAMLError) as exc:
            raise ConfigurationError(
                f"Konfigurationsdatei konnte nicht gelesen werden ({chosen_path}): {exc}"
            ) from exc
        if loaded is not None:
            if not isinstance(loaded, dict):
                raise ConfigurationError(
                    f"Configuration file must be a YAML mapping: {chosen_path}"
                )
            raw_data = loaded

    try:
        config = ServerConfig.model_validate(raw_data)
    except ValidationError as exc:
        raise ConfigurationError(f"Invalid server configuration: {exc}") from exc

    # Explicit environment overrides (safe operational overrides only — never bypasses firewall).
    env_backend = os.environ.get("OBD_TRANSPORT_BACKEND")
    if env_backend:
        try:
            config = config.model_copy(
                update={
                    "transport": config.transport.model_copy(
                        update={"backend": env_backend}
                    )
                }
            )
            ServerConfig.model_validate(config.model_dump())
        except ValidationError as exc:
            raise ConfigurationError(f"Invalid OBD_TRANSPORT_BACKEND={env_backend!r}: {exc}") from exc

    env_profile = os.environ.get("OBD_VEHICLE_PROFILE")
    if env_profile:
        config = config.model_copy(
            update={"vehicle": config.vehicle.model_copy(update={"profile": env_profile})}
        )

    env_mock_scenario = os.environ.get("OBD_MOCK_SCENARIO")
    if env_mock_scenario:
        try:
            updated_mock = config.transport.mock.model_copy(
                update={"scenario": env_mock_scenario}
            )
            MockTransportConfig.model_validate(updated_mock.model_dump())
            config = config.model_copy(
                update={
                    "transport": config.transport.model_copy(update={"mock": updated_mock})
                }
            )
        except ValidationError as exc:
            raise ConfigurationError(
                f"Invalid OBD_MOCK_SCENARIO={env_mock_scenario!r}: {exc}"
            ) from exc

    return config, root
