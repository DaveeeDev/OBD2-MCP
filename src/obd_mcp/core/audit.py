"""Structured JSONL audit logger (`logs/audit.jsonl`) for complete diagnostic traceability."""

from __future__ import annotations

import json
from datetime import UTC, datetime
from pathlib import Path


class AuditLogger:
    """Appends structured JSONL audit records for every tool call and safety decision."""

    def __init__(self, logs_dir: Path) -> None:
        self._logs_dir = logs_dir
        self._logs_dir.mkdir(parents=True, exist_ok=True)
        self._log_path = self._logs_dir / "audit.jsonl"

    @property
    def log_path(self) -> Path:
        return self._log_path

    def log(self, event_type: str, **fields: object) -> None:
        """Write a single JSONL record with UTC timestamp."""
        record: dict[str, object] = {
            "ts": datetime.now(tz=UTC).isoformat(),
            "event": event_type,
            **fields,
        }
        line = json.dumps(record, ensure_ascii=False, default=str) + "\n"
        with self._log_path.open("a", encoding="utf-8") as fh:
            fh.write(line)
