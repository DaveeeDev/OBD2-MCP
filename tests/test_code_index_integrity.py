"""Anti-rot integrity test ensuring local .ai/CODE_INDEX.md stays in sync with repository files."""

from __future__ import annotations

import re
from pathlib import Path

import pytest

PROJECT_ROOT = Path(__file__).resolve().parents[1]
CODE_INDEX_PATH = PROJECT_ROOT / ".ai" / "CODE_INDEX.md"


def test_code_index_references_exist_and_cover_all_src_modules() -> None:
    if not CODE_INDEX_PATH.is_file():
        pytest.skip(".ai/CODE_INDEX.md is local-only (gitignored) and not present in this checkout.")

    content = CODE_INDEX_PATH.read_text(encoding="utf-8")

    # Extract backticked relative file paths like `src/obd_mcp/safety/firewall.py`
    referenced_paths = set(
        re.findall(
            r"`((?:src|profiles|scripts|config|docs)/[A-Za-z0-9_./-]+\.(?:py|yaml|md))`",
            content,
        )
    )
    assert referenced_paths, ".ai/CODE_INDEX.md contains no referenced file paths."

    # Local user-created gitignored runtime config is intentionally excluded from existence check
    ignored_local_files = {"config/server.yaml", "config/vehicle_context.yaml"}
    missing = [
        p
        for p in sorted(referenced_paths - ignored_local_files)
        if not (PROJECT_ROOT / p).is_file()
    ]
    assert not missing, f".ai/CODE_INDEX.md references non-existent files: {missing}"

    # Every Python file under src/obd_mcp/ (excluding __init__.py and gitignored local QA files)
    ignored_local_modules = {"src/obd_mcp/transport/mock.py"}
    src_modules = {
        str(p.relative_to(PROJECT_ROOT))
        for p in (PROJECT_ROOT / "src" / "obd_mcp").rglob("*.py")
        if p.name != "__init__.py"
    } - ignored_local_modules
    undocumented = sorted(src_modules - referenced_paths)
    assert not undocumented, (
        f"Missing source modules in .ai/CODE_INDEX.md: {undocumented}"
    )
