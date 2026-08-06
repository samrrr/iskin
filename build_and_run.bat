@echo off
echo Building IskIn...
cargo build --release
if %ERRORLEVEL% NEQ 0 (
    echo BUILD FAILED
    pause
    exit /b 1
)
echo.
echo Running IskIn demo...
cargo run --release --bin iskin
pause
