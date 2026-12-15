"""Single-use, short-lived confirmation token gate for Tier-1 warned operations."""

from __future__ import annotations

import secrets
import time
from dataclasses import dataclass, field

from obd_mcp.errors import SafetyBlockedError


@dataclass(slots=True)
class ConfirmationToken:
    """Short-lived single-use confirmation token issued during a `prepare_*` step."""

    token: str
    action_type: str
    scope: str
    created_at_monotonic: float
    expires_at_monotonic: float
    metadata: dict[str, object] = field(default_factory=dict)
    consumed: bool = False

    @property
    def expires_in_sec(self) -> int:
        remaining = self.expires_at_monotonic - time.monotonic()
        return max(0, int(remaining))


class ConfirmationGate:
    """Issues and validates single-use confirmation tokens."""

    def __init__(self, *, ttl_sec: int = 60) -> None:
        self._ttl_sec = ttl_sec
        self._tokens: dict[str, ConfirmationToken] = {}

    @property
    def ttl_sec(self) -> int:
        return self._ttl_sec

    def _prune_expired(self) -> None:
        now = time.monotonic()
        expired = [k for k, v in self._tokens.items() if now > v.expires_at_monotonic or v.consumed]
        for key in expired:
            self._tokens.pop(key, None)

    def issue(
        self,
        *,
        action_type: str,
        scope: str,
        metadata: dict[str, object] | None = None,
    ) -> ConfirmationToken:
        """Create a new single-use confirmation token."""
        self._prune_expired()
        now = time.monotonic()
        token_str = f"tok_{secrets.token_hex(12)}"
        entry = ConfirmationToken(
            token=token_str,
            action_type=action_type,
            scope=scope,
            created_at_monotonic=now,
            expires_at_monotonic=now + self._ttl_sec,
            metadata=dict(metadata or {}),
        )
        self._tokens[token_str] = entry
        return entry

    def verify_and_consume(
        self,
        token: str | None,
        *,
        expected_action_type: str,
        expected_scope: str,
    ) -> ConfirmationToken:
        """Validate a token and atomically consume it so it cannot be replayed."""
        if not token or not isinstance(token, str):
            raise SafetyBlockedError(
                "Action rejected: a valid confirmation token from the prepare step is required.",
                reason="missing_confirmation_token",
            )
        entry = self._tokens.get(token)
        if entry is None:
            raise SafetyBlockedError(
                "Action rejected: confirmation token is unknown or has already been consumed.",
                reason="invalid_confirmation_token",
            )
        if entry.consumed:
            raise SafetyBlockedError(
                "Action rejected: confirmation token has already been used.",
                reason="reused_confirmation_token",
            )
        if time.monotonic() > entry.expires_at_monotonic:
            self._tokens.pop(token, None)
            raise SafetyBlockedError(
                "Action rejected: confirmation token expired. Run the prepare step again.",
                reason="expired_confirmation_token",
            )
        if entry.action_type != expected_action_type or entry.scope != expected_scope:
            raise SafetyBlockedError(
                "Action rejected: confirmation token does not match this action or target ECU.",
                reason="confirmation_token_scope_mismatch",
            )
        entry.consumed = True
        self._tokens.pop(token, None)
        return entry

    def peek_valid(
        self,
        token: str | None,
        *,
        expected_action_type: str,
        expected_scope: str,
    ) -> bool:
        """Non-destructively check whether a token is currently valid."""
        if not token:
            return False
        entry = self._tokens.get(token)
        if entry is None or entry.consumed:
            return False
        if time.monotonic() > entry.expires_at_monotonic:
            return False
        return entry.action_type == expected_action_type and entry.scope == expected_scope
