@echo off
setlocal EnableExtensions DisableDelayedExpansion
pushd "%~dp0" || exit /b 1
if not exist "Cargo.toml" (
    if exist "target\release\teaparty.exe" goto runtime
    echo Packaged server missing. Extract the complete Windows release ZIP.
    goto failed
)
set "CARGO=cargo.exe"
where.exe cargo.exe >nul 2>&1 && goto build
if exist "%USERPROFILE%\.cargo\bin\cargo.exe" (
    set "CARGO=%USERPROFILE%\.cargo\bin\cargo.exe"
    goto build
)
if exist "target\release\teaparty.exe" goto runtime
echo Install Rust with rustup for Windows, then reopen teaparty.bat.
goto failed

:build
"%CARGO%" build --release --locked --bin teaparty
if errorlevel 1 goto failed
:runtime
"%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -ExecutionPolicy Bypass -File "%CD%\server\runtime.ps1"
if errorlevel 1 goto failed
"%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -ExecutionPolicy Bypass -File "%CD%\teaparty_tray.ps1" -Mode Launch -Port 8000
if errorlevel 1 goto failed
popd
exit /b 0
:failed
echo TEA PARTY could not start.
pause
popd
exit /b 1
