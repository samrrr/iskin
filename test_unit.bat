@echo off
echo ========================================
echo  IskIn — Unit Tests (Type 1)
echo ========================================
echo.
echo All in-module tests (lib + bin). No disk I/O, no LLM.
echo.
cargo test --lib --bins
if %ERRORLEVEL% NEQ 0 (
    echo UNIT TESTS FAILED
    pause
    exit /b 1
)
echo.
echo All unit tests passed.
pause
