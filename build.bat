@echo off
chcp 65001 >nul
setlocal
cd /d "%~dp0"

echo === 编译 clash-chain-mux (release) ===
cargo build --release
if errorlevel 1 (
    echo.
    echo 编译失败。
    pause
    exit /b 1
)

if not exist dist mkdir dist
copy /y "target\release\clash-chain-mux.exe" "dist\clash-chain-mux.exe" >nul
echo.
echo 完成：dist\clash-chain-mux.exe
pause
