@echo off
echo ========================================
echo  IskIn — Build & Test
echo ========================================
echo.

echo [1/4] cargo build --bin iskin
cargo build --bin iskin
if %ERRORLEVEL% NEQ 0 (
    echo BUILD FAILED
    pause
    exit /b 1
)
echo.

echo [2/4] cargo test --lib
cargo test --lib
if %ERRORLEVEL% NEQ 0 (
    echo UNIT TESTS FAILED
    pause
    exit /b 1
)
echo.

echo [3/4] cargo test -p integration-test
cargo test -p integration-test
if %ERRORLEVEL% NEQ 0 (
    echo INTEGRATION TESTS FAILED
    pause
    exit /b 1
)
echo.

echo [4/4] cargo clippy -- -D warnings
cargo clippy -- -D warnings
if %ERRORLEVEL% NEQ 0 (
    echo CLIPPY FAILED
    pause
    exit /b 1
)
echo.

echo ========================================
echo  ALL CHECKS PASSED
echo ========================================
echo   build --bin iskin   : OK
echo   cargo test --lib    : OK
echo   integration-test    : OK  (no LLM)
echo   cargo clippy        : OK
echo ========================================
pause
