@echo off
echo ========================================
echo  IskIn — Integration Tests (Type 2, no LLM)
echo ========================================
echo.
echo Integration tests that do NOT call the real LLM.
echo Includes smoke test, mock LLM flow, persistence, retry.
echo.
echo Building iskin binary first (integration tests spawn it as a subprocess)...
cargo build -p iskin_executable
if %ERRORLEVEL% NEQ 0 (
    echo BUILD FAILED
    pause
    exit /b 1
)
echo.
cargo test -p integration-test -p iskin_session -p iskin_llm --tests
if %ERRORLEVEL% NEQ 0 (
    echo INTEGRATION TESTS FAILED
    pause
    exit /b 1
)
echo.
echo All integration tests passed (no LLM).
pause
