@echo off
echo ========================================
echo  IskIn — Integration Tests (Type 2, no LLM)
echo ========================================
echo.
cargo test -p integration-test
if %ERRORLEVEL% NEQ 0 (
    echo INTEGRATION TESTS FAILED
    pause
    exit /b 1
)
echo.
echo All integration tests passed (no LLM).
pause
