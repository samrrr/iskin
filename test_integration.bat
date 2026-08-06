@echo off
echo ========================================
echo  IskIn — Integration Tests (Type 2, no LLM)
echo ========================================
echo.
echo Integration tests that do NOT call the real LLM.
echo Includes binary smoke test, mock LLM flow, persistence.
echo.
cargo test -p integration-test -p iskin_session --tests
if %ERRORLEVEL% NEQ 0 (
    echo INTEGRATION TESTS FAILED
    pause
    exit /b 1
)
echo.
echo All integration tests passed (no LLM).
pause
