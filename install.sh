#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")"

echo "========================================"
echo "  OBD2-MCP Linux Installer"
echo "========================================"
echo

if command -v uvx >/dev/null 2>&1; then
    echo "Using uvx (recommended)..."
    uvx --from . obd-mcp-setup --uvx
    echo
    echo "Running desk connection check..."
    uvx --from . obd-bench-check --short || true
else
    echo "uvx not found; creating local .venv with python3..."
    python3 -m venv .venv
    .venv/bin/pip install -e .
    .venv/bin/obd-mcp-setup
    echo
    echo "Running desk connection check..."
    .venv/bin/obd-bench-check --short || true
fi

echo
echo "Setup finished. Copy the JSON block above into your MCP client config."
