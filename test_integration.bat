@echo off
echo ========================================
echo  IskIn — Integration Tests (Type 2, no LLM)
echo ========================================
echo.
echo Integration tests that do NOT call the real LLM.
echo Includes smoke test, mock LLM flow, persistence, retry.
echo.
cargo test -p iskin_executable -p iskin_session -p iskin_llm -p iskin_logger --tests
if %ERRORLEVEL% NEQ 0 (
    echo INTEGRATION TESTS FAILED
    pause
    exit /b 1
)
echo.
echo All integration tests passed (no LLM).
pause
