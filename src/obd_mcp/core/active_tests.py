"""ActiveTestRegistry and server-side watchdog for Tier-1 two-phase diagnostic actions.

Guarantees that:
- At most one active actuator/routine test runs per ECU at a time.
- Every active session has a hard server-side watchdog timer (`max_duration_sec`)
  that automatically executes cleanup (`ReturnControlToECU` / `StopRoutine` +
  `DefaultSession 0x10 0x01`) if the LLM forgets to stop or disconnects.
- `emergency_stop_all()` deterministically stops every active test without confirmation.
"""

from __future__ import annotations

import secrets
import threading
import time
from collections.abc import Callable
from dataclasses import dataclass

from obd_mcp.core.audit import AuditLogger
from obd_mcp.errors import PreconditionFailedError

CleanupCallback = Callable[[], dict[str, object]]


@dataclass(slots=True)
class ActiveTestSession:
    """In-memory record of a running Tier-1 diagnostic/actuator session."""

    session_id: str
    ecu_id: str
    action_id: str
    service: str
    identifier: int
    is_two_phase: bool
    started_at_monotonic: float
    expires_at_monotonic: float
    max_duration_sec: float
    cleanup_fn: CleanupCallback
    timer: threading.Timer | None = None

    @property
    def remaining_sec(self) -> float:
        return max(0.0, round(self.expires_at_monotonic - time.monotonic(), 2))

    def to_summary(self) -> dict[str, object]:
        return {
            "session_id": self.session_id,
            "ecu_id": self.ecu_id,
            "action_id": self.action_id,
            "service": self.service,
            "identifier": f"0x{self.identifier:04X}",
            "is_two_phase": self.is_two_phase,
            "max_duration_sec": self.max_duration_sec,
            "auto_stop_in_sec": self.remaining_sec,
            "required_cleanup_tool": "stop_diagnostic_action",
        }


class ActiveTestRegistry:
    """Thread-safe lifecycle manager and watchdog for Tier-1 active diagnostic tests."""

    def __init__(self, audit: AuditLogger) -> None:
        self._audit = audit
        self._lock = threading.RLock()
        self._sessions: dict[str, ActiveTestSession] = {}
        self._recent_auto_stops: list[dict[str, object]] = []

    def assert_ecu_idle(self, ecu_id: str) -> None:
        """Raise PreconditionFailedError if this ECU already has an active Tier-1 test."""
        with self._lock:
            for sess in self._sessions.values():
                if sess.ecu_id == ecu_id:
                    raise PreconditionFailedError(
                        f"ECU '{ecu_id}' already has an active diagnostic session "
                        f"('{sess.action_id}', session_id='{sess.session_id}'). "
                        "Stop it first via `stop_diagnostic_action` or `emergency_stop_all`."
                    )

    def register(
        self,
        *,
        ecu_id: str,
        action_id: str,
        service: str,
        identifier: int,
        is_two_phase: bool,
        max_duration_sec: float,
        cleanup_fn: CleanupCallback,
    ) -> ActiveTestSession:
        """Register an active Tier-1 session and arm its server-side watchdog timer."""
        with self._lock:
            self.assert_ecu_idle(ecu_id)
            now = time.monotonic()
            session_id = f"sess_{secrets.token_hex(6)}"
            session = ActiveTestSession(
                session_id=session_id,
                ecu_id=ecu_id,
                action_id=action_id,
                service=service,
                identifier=identifier,
                is_two_phase=is_two_phase,
                started_at_monotonic=now,
                expires_at_monotonic=now + max_duration_sec,
                max_duration_sec=max_duration_sec,
                cleanup_fn=cleanup_fn,
            )
            timer = threading.Timer(
                max_duration_sec,
                self._on_watchdog_timeout,
                args=(session_id,),
            )
            timer.daemon = True
            session.timer = timer
            self._sessions[session_id] = session
            timer.start()
            self._audit.log(
                "active_test_registered",
                session_id=session_id,
                ecu_id=ecu_id,
                action_id=action_id,
                max_duration_sec=max_duration_sec,
            )
            return session

    def _on_watchdog_timeout(self, session_id: str) -> None:
        with self._lock:
            session = self._sessions.pop(session_id, None)
        if session is None:
            return
        cleanup_result: dict[str, object]
        try:
            cleanup_result = session.cleanup_fn()
        except Exception as exc:
            cleanup_result = {"error": str(exc)}

        event: dict[str, object] = {
            "session_id": session.session_id,
            "ecu_id": session.ecu_id,
            "action_id": session.action_id,
            "reason": "watchdog_timeout",
            "cleanup": cleanup_result,
        }
        with self._lock:
            self._recent_auto_stops.append(event)
            if len(self._recent_auto_stops) > 10:
                self._recent_auto_stops.pop(0)
        self._audit.log("watchdog_auto_stop", **event)

    def stop_session(self, session_id: str) -> dict[str, object]:
        """Stop a specific active session and return control to the ECU."""
        with self._lock:
            session = self._sessions.pop(session_id, None)
            if session is not None and session.timer is not None:
                session.timer.cancel()

        if session is None:
            return {
                "status": "already_stopped",
                "session_id": session_id,
                "note": "Session was already stopped (manually or by server watchdog).",
            }

        cleanup_result = session.cleanup_fn()
        self._audit.log(
            "active_test_stopped",
            session_id=session.session_id,
            ecu_id=session.ecu_id,
            action_id=session.action_id,
            cleanup=cleanup_result,
        )
        return {
            "status": "stopped",
            "session_id": session.session_id,
            "ecu_id": session.ecu_id,
            "action_id": session.action_id,
            "cleanup": cleanup_result,
        }

    def emergency_stop_all(self) -> list[dict[str, object]]:
        """Immediately stop all active sessions across every ECU."""
        with self._lock:
            active = list(self._sessions.values())
            self._sessions.clear()
            for sess in active:
                if sess.timer is not None:
                    sess.timer.cancel()

        results: list[dict[str, object]] = []
        for sess in active:
            try:
                cleanup_result = sess.cleanup_fn()
            except Exception as exc:
                cleanup_result = {"error": str(exc)}
            entry: dict[str, object] = {
                "session_id": sess.session_id,
                "ecu_id": sess.ecu_id,
                "action_id": sess.action_id,
                "cleanup": cleanup_result,
            }
            results.append(entry)
            self._audit.log("emergency_stop_session", **entry)
        return results

    def list_active(self) -> list[dict[str, object]]:
        """Return live summaries of all currently active sessions."""
        with self._lock:
            return [sess.to_summary() for sess in self._sessions.values()]

    def drain_recent_auto_stops(self) -> list[dict[str, object]]:
        """Return and clear recent watchdog auto-stop events."""
        with self._lock:
            events = list(self._recent_auto_stops)
            self._recent_auto_stops.clear()
            return events
