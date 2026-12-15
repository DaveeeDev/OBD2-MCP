"""Structured safety response envelope mandated by DESIGN_RULES.md."""

from __future__ import annotations

from typing import Literal

from pydantic import BaseModel, ConfigDict, Field

RiskLevel = Literal["read_only", "caution", "active_test"]


class SafetyEnvelope(BaseModel):
    """Safety metadata returned alongside tool payloads so the LLM warns the user."""

    model_config = ConfigDict(extra="forbid")

    risk_level: RiskLevel
    is_dangerous: bool
    is_two_phase: bool = False
    user_warning: str | None = None
    assistant_instruction: str | None = None
    active_sessions: list[dict[str, object]] = Field(default_factory=list)
    auto_stop_in_sec: float | None = None


def read_only_envelope() -> SafetyEnvelope:
    """Return a standard read-only (Tier 0) safety envelope."""
    return SafetyEnvelope(
        risk_level="read_only",
        is_dangerous=False,
        is_two_phase=False,
    )


def clear_dtcs_warning_envelope(*, phase: Literal["prepare", "executed"]) -> SafetyEnvelope:
    """Return the mandatory warning envelope for DTC clearing (Tier 1 opt-in)."""
    if phase == "prepare":
        return SafetyEnvelope(
            risk_level="caution",
            is_dangerous=True,
            is_two_phase=False,
            user_warning=(
                "WARNING: Clearing DTCs removes all stored diagnostic trouble codes, "
                "clears freeze-frame data, and resets emissions readiness monitors. "
                "Before clearing, the server automatically creates a full backup of all "
                "current DTCs and freeze frames."
            ),
            assistant_instruction=(
                "IMPORTANT: Relay 'user_warning' clearly to the user and obtain explicit "
                "confirmation BEFORE calling `clear_dtcs` with this `confirmation_token`."
            ),
        )
    return SafetyEnvelope(
        risk_level="caution",
        is_dangerous=True,
        is_two_phase=False,
        user_warning=(
            "DTCs have been cleared. Previous trouble codes and freeze frames were saved "
            "to a local backup file. Note that emissions readiness monitors have been reset."
        ),
        assistant_instruction=(
            "Inform the user that DTCs were cleared, report the backup file path, and "
            "remind them that emissions readiness monitors were reset."
        ),
    )


def active_test_envelope(
    *,
    phase: Literal["prepare", "running", "stopped"],
    risk_level: RiskLevel,
    is_two_phase: bool,
    user_warning: str,
    active_sessions: list[dict[str, object]] | None = None,
    auto_stop_in_sec: float | None = None,
) -> SafetyEnvelope:
    """Return the mandatory safety envelope for Tier-1 active diagnostic / actuator tests."""
    sessions = list(active_sessions or [])
    if phase == "prepare":
        two_phase_hint = (
            " Because `is_two_phase=true`, you MUST call `stop_diagnostic_action` once finished."
            if is_two_phase
            else ""
        )
        return SafetyEnvelope(
            risk_level=risk_level,
            is_dangerous=True,
            is_two_phase=is_two_phase,
            user_warning=user_warning,
            assistant_instruction=(
                "IMPORTANT: Relay `user_warning` clearly to the user and obtain explicit "
                "confirmation BEFORE calling `execute_diagnostic_action` with this "
                "`confirmation_token`." + two_phase_hint
            ),
            active_sessions=sessions,
            auto_stop_in_sec=auto_stop_in_sec,
        )
    if phase == "running":
        return SafetyEnvelope(
            risk_level=risk_level,
            is_dangerous=True,
            is_two_phase=is_two_phase,
            user_warning=user_warning,
            assistant_instruction=(
                "An active diagnostic function is currently running on the vehicle. "
                "Call `stop_diagnostic_action(session_id)` as soon as testing is complete "
                "(or `emergency_stop_all` to abort immediately). Server watchdog auto-stop is active."
            ),
            active_sessions=sessions,
            auto_stop_in_sec=auto_stop_in_sec,
        )
    return SafetyEnvelope(
        risk_level="read_only",
        is_dangerous=False,
        is_two_phase=is_two_phase,
        user_warning="Active diagnostic function stopped and control returned to the ECU.",
        assistant_instruction="Confirm to the user that control has been returned to the ECU.",
        active_sessions=sessions,
        auto_stop_in_sec=None,
    )
