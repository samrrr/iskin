@echo off
echo ========================================
echo  IskIn — Integration Tests (Type 3, with LLM)
echo ========================================
echo.
echo WARNING: This test calls the real DeepSeek API.
echo It requires a valid API key.
echo.
cargo test -p integration-test-with-llm -- --ignored --nocapture
if %ERRORLEVEL% NEQ 0 (
    echo LLM INTEGRATION TESTS FAILED
    pause
    exit /b 1
)
echo.
echo LLM integration tests passed.
pause
