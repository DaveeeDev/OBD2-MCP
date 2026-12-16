@echo off
setlocal enabledelayedexpansion
cd /d "%~dp0"

echo ========================================
echo   OBD2-MCP Windows Installer
echo ========================================
echo.

where uv >nul 2>nul
if %errorlevel% neq 0 (
    echo `uv` was not found. Installing `uv` now...
    powershell -NoProfile -ExecutionPolicy Bypass -Command "irm https://astral.sh/uv/install.ps1 | iex"
    set "PATH=%USERPROFILE%\.local\bin;%USERPROFILE%\.cargo\bin;%PATH%"
)

where uvx >nul 2>nul
if %errorlevel% equ 0 (
    echo Using uvx ^(recommended^)...
    set "UVX_PYTHON_ARG="
    if /i "%PROCESSOR_ARCHITECTURE%"=="AMD64" set "UVX_PYTHON_ARG=--python cpython-windows-x86_64"
    if /i "%PROCESSOR_ARCHITEW6432%"=="AMD64" set "UVX_PYTHON_ARG=--python cpython-windows-x86_64"
    uvx !UVX_PYTHON_ARG! --from . obd-mcp-setup --uvx
    if %errorlevel% neq 0 goto :error
    echo.
    echo Running desk connection check...
    uvx !UVX_PYTHON_ARG! --from . obd-bench-check --short
    goto :done
)

echo `uvx` unavailable; falling back to local .venv with Python...
where py >nul 2>nul
if %errorlevel% equ 0 (
    py -3 -m venv .venv
) else (
    python -m venv .venv
)
if %errorlevel% neq 0 goto :error

.\.venv\Scripts\pip install -e .
if %errorlevel% neq 0 goto :error
.\.venv\Scripts\obd-mcp-setup
if %errorlevel% neq 0 goto :error
echo.
echo Running desk connection check...
.\.venv\Scripts\obd-bench-check --short

:done
echo.
echo Setup finished. Copy the JSON block above into your MCP client config.
pause
exit /b 0

:error
echo.
echo Setup failed. Check the error message above.
pause
exit /b 1
