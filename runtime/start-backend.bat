@echo off
rem  Start the CliTalkAgent backend detached from the calling console.
rem  Picks the newest versioned exe under .run-data\versions and launches it
rem  through desktop\launch-hidden.vbs (WScript.Shell.Run async) so the process
rem  survives the caller exiting. Working dir is the repo root: sessions whose
rem  cwd is "." resolve against it.
setlocal EnableExtensions
set "ROOT=%~dp0"
set "VERSIONS=%ROOT%.run-data\versions"
set "DATA=%ROOT%.clitalk-rust"
set "BACKEND_LOG=%DATA%\backend-stdout.log"
call "%ROOT%scripts\clitalk-port.bat" "%ROOT%"

set "EXE="
for /f "delims=" %%f in ('dir /b /a-d /o-d "%VERSIONS%\clitalk-rust-*.exe" 2^>nul') do (
    set "EXE=%VERSIONS%\%%f"
    goto found
)
:found
if not defined EXE (
    echo No versioned backend exe found in "%VERSIONS%". Run rebuild-restart-backend.bat first.
    exit /b 1
)

cd /d "%ROOT%"
if exist "%ROOT%desktop\launch-hidden.vbs" (
    wscript.exe "%ROOT%desktop\launch-hidden.vbs" "%EXE%" "--host" "127.0.0.1" "--data-dir" "%DATA%" "LOG=%BACKEND_LOG%"
) else (
    if exist "%BACKEND_LOG%" move /Y "%BACKEND_LOG%" "%BACKEND_LOG%.prev" >nul 2>&1
    start "" /MIN cmd /c ""%EXE%" --host 127.0.0.1 --data-dir "%DATA%" >> "%BACKEND_LOG%" 2>&1"
)
echo Launched %EXE% on port %PORT%
exit /b 0
