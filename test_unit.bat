@echo off
echo ========================================
echo  IskIn — Unit Tests (Type 1)
echo ========================================
echo.
cargo test --lib
if %ERRORLEVEL% NEQ 0 (
    echo UNIT TESTS FAILED
    pause
    exit /b 1
)
echo.
echo All unit tests passed.
pause
