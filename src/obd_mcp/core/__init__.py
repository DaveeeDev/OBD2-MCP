"""Core diagnostic orchestration, bus-safe signal recorder, and JSONL audit logging."""

from obd_mcp.core.active_tests import ActiveTestRegistry, ActiveTestSession
from obd_mcp.core.audit import AuditLogger
from obd_mcp.core.diagnostics import DiagnosticService
from obd_mcp.core.recorder import (
    BACKOFF_LATENCY_THRESHOLD_MS,
    HARD_MAX_DURATION_SEC,
    HARD_MAX_HZ_HS_CAN,
    HARD_MAX_HZ_MS_CAN,
    HARD_MAX_REQ_PER_SEC_HS_CAN,
    HARD_MAX_REQ_PER_SEC_MS_CAN,
    HARD_MAX_SIGNALS,
    SamplingPlan,
    SignalRecorder,
    TokenBucket,
    calculate_sampling_plan,
)
from obd_mcp.core.vehicle_context import (
    SignalEncodingNote,
    VehicleContext,
    VehicleContextStore,
)

__all__ = [
    "BACKOFF_LATENCY_THRESHOLD_MS",
    "HARD_MAX_DURATION_SEC",
    "HARD_MAX_HZ_HS_CAN",
    "HARD_MAX_HZ_MS_CAN",
    "HARD_MAX_REQ_PER_SEC_HS_CAN",
    "HARD_MAX_REQ_PER_SEC_MS_CAN",
    "HARD_MAX_SIGNALS",
    "ActiveTestRegistry",
    "ActiveTestSession",
    "AuditLogger",
    "DiagnosticService",
    "SamplingPlan",
    "SignalEncodingNote",
    "SignalRecorder",
    "TokenBucket",
    "VehicleContext",
    "VehicleContextStore",
    "calculate_sampling_plan",
]
