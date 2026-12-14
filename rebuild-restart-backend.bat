@echo off
setlocal EnableExtensions EnableDelayedExpansion
cd /d "%~dp0"
rem Source lives in this folder (dev repo main\); the running system and its data live in
rem RUNTIME_DIR, taken from the CLITALK_RUNTIME_DIR environment variable; deploy stops when it is missing.
if not defined CLITALK_RUNTIME_DIR (echo [CliTalkAgent] CLITALK_RUNTIME_DIR is not set. Set it to the runtime folder, e.g. setx CLITALK_RUNTIME_DIR X:\AgentRuntime, then open a new console. & call :notify "CliTalkAgent deploy refused" "CLITALK_RUNTIME_DIR is not set." & exit /b 1)
set "RUNTIME_DIR=%CLITALK_RUNTIME_DIR%"
rem Deploy only from the main checkout of the dev repo: a git worktree has its own git dir
rem (different from the common dir), and its work reaches production after it is merged back.
rem The "=" inside a for /f command must be escaped as ^= or cmd splits the argument there.
set "HERE_GIT_DIR="
set "HERE_GIT_COMMON="
for /f "delims=" %%g in ('git rev-parse --path-format^=absolute --git-dir 2^>nul') do set "HERE_GIT_DIR=%%g"
for /f "delims=" %%g in ('git rev-parse --path-format^=absolute --git-common-dir 2^>nul') do set "HERE_GIT_COMMON=%%g"
if "%HERE_GIT_DIR%"=="" (
    echo [CliTalkAgent] Cannot read git info for %~dp0. Deploy runs from the main checkout of the dev repo.
    call :notify "CliTalkAgent deploy refused" "Cannot read git info; deploy runs from the main checkout of the dev repo."
    exit /b 1
)
if /I not "%HERE_GIT_DIR%"=="%HERE_GIT_COMMON%" (
    echo [CliTalkAgent] This copy is a git worktree. Merge it back and deploy from the main checkout.
    call :notify "CliTalkAgent deploy refused" "Deploy runs from the main checkout of the dev repo; this copy is a git worktree."
    exit /b 1
)
if /I "%~1"=="--elevated" shift /1
if /I "%~1"=="--no-elevate" (
    set "CLITALK_REBUILD_NO_ELEVATE=1"
    shift /1
)
if /I "%~1"=="--direct" (
    set "CLITALK_REBUILD_DIRECT=1"
    shift /1
)
net session >nul 2>&1
if errorlevel 1 (
    if not "%CLITALK_REBUILD_NO_ELEVATE%"=="1" (
        mshta "vbscript:CreateObject(""Shell.Application"").ShellExecute(""%~f0"", ""--elevated"", ""%~dp0"", ""runas"", 1)(window.close)"
        exit /b 0
    )
)
title CliTalkAgent Rebuild Backend

if /I not "%~1"=="--hidden" if not "%CLITALK_REBUILD_DIRECT%"=="1" (
    set "HIDDEN_LAUNCHER=%~dp0runtime\desktop\launch-hidden.vbs"
    if exist "%HIDDEN_LAUNCHER%" (
        wscript.exe "%HIDDEN_LAUNCHER%" "%~f0" "--hidden"
        exit /b 0
    )
)

rem ===================================================================
rem  Backend rebuild + restart helper.
rem  This script is safe to launch from the running backend: it first
rem  builds into an isolated target dir while the old server keeps
rem  running. Only after build success does it promote the restart marker,
rem  stop the old backend, copy the build to a versioned exe, then start it.
rem ===================================================================

call "%~dp0runtime\scripts\clitalk-port.bat" "%RUNTIME_DIR%"
set "DATA_DIR=%RUNTIME_DIR%\.clitalk-rust"
set "BACKEND_LOG=%DATA_DIR%\backend-stdout.log"
set "RUN_DIR=%RUNTIME_DIR%\.run-data"
set "VERSIONS_DIR=%RUN_DIR%\versions"
set "VERSION_RECORD=%RUN_DIR%\backend-version.json"
set "LATEST_REBUILD_LOG=%RUN_DIR%\backend-rebuild.latest.log"
set "REBUILD_TARGET=%~dp0target-deploy"
set "BUILT_APP=%REBUILD_TARGET%\release\clitalk-rust.exe"
if "%CLITALK_REBUILD_DELAY_SECONDS%"=="" set "CLITALK_REBUILD_DELAY_SECONDS=2"

if not exist "%RUN_DIR%" mkdir "%RUN_DIR%"
if not exist "%VERSIONS_DIR%" mkdir "%VERSIONS_DIR%"

rem Single-instance lock: mkdir is atomic. Failing to acquire the lock = another rebuild is
rem already running (elevation / hidden self-restart chain, or a duplicate trigger); this instance
rem just closes its window -- this avoids a second window fighting the first over the same build
rem dir and getting stuck in cargo file-lock "file is busy" retries.
rem The lock is released at every normal exit point (:die). Stale-lock auto-reclaim: if the lock
rem lingers but no cargo is running (previous build hard-crashed, or a leftover from a reboot),
rem treat it as stale and reclaim it -- otherwise a single crash would deadlock all later deploys.
set "REBUILD_LOCK=%RUN_DIR%\rebuild.lock"
if not exist "%REBUILD_LOCK%" goto acquire_rebuild_lock
tasklist /fi "imagename eq cargo.exe" /nh 2>nul | findstr /i "cargo.exe" >nul
if not errorlevel 1 goto rebuild_lock_busy
echo [CliTalkAgent] Stale rebuild.lock with no cargo build running; reclaiming it.
rmdir /s /q "%REBUILD_LOCK%" 2>nul
:acquire_rebuild_lock
mkdir "%REBUILD_LOCK%" 2>nul
if errorlevel 1 goto rebuild_lock_busy
goto rebuild_lock_ok
:rebuild_lock_busy
echo [CliTalkAgent] Another rebuild is already running; this window will close in 3s.
call :sleep_seconds 3
exit /b 0
:rebuild_lock_ok

rem The version is the one in Cargo.toml; each deploy gets the next build number. Numbering
rem continues from the older clitalk-rust-1.0.N.exe names, so builds keep counting up.
set "PKG_VERSION="
for /f "tokens=2 delims== " %%v in ('findstr /b /c:"version" "%~dp0Cargo.toml"') do if not defined PKG_VERSION set "PKG_VERSION=%%~v"
if "%PKG_VERSION%"=="" goto version_id_error_without_log
set "MAX_BUILD=0"
for /f "delims=" %%f in ('dir /b /a-d "%VERSIONS_DIR%\clitalk-rust-1.0.*.exe" 2^>nul') do (
    set "VERSION_NAME=%%~nf"
    set "PATCH_NUM=!VERSION_NAME:clitalk-rust-1.0.=!"
    if !PATCH_NUM! GTR !MAX_BUILD! set "MAX_BUILD=!PATCH_NUM!"
)
for /f "delims=" %%f in ('dir /b /a-d "%VERSIONS_DIR%\clitalk-rust-build-*.exe" 2^>nul') do (
    set "VERSION_NAME=%%~nf"
    set "PATCH_NUM=!VERSION_NAME:clitalk-rust-build-=!"
    if !PATCH_NUM! GTR !MAX_BUILD! set "MAX_BUILD=!PATCH_NUM!"
)
set /a BUILD_NUM=MAX_BUILD + 1
set "VERSION_ID=%PKG_VERSION%+!BUILD_NUM!"
set "REBUILD_LOG=%RUN_DIR%\backend-rebuild-build-!BUILD_NUM!.log"
set "VERSIONED_APP=%VERSIONS_DIR%\clitalk-rust-build-!BUILD_NUM!.exe"

echo [CliTalkAgent] Rebuild requested at %DATE% %TIME% > "%REBUILD_LOG%"
echo [CliTalkAgent] Version id: %VERSION_ID% >> "%REBUILD_LOG%"
call :notify "CliTalkAgent rebuildstarted" "Building backend %VERSION_ID% (~1-3 min); you will get a notification when it finishes."
copy /Y "%REBUILD_LOG%" "%LATEST_REBUILD_LOG%" >nul 2>&1
echo [CliTalkAgent] Waiting for caller response to finish... >> "%REBUILD_LOG%"
call :sleep_seconds %CLITALK_REBUILD_DELAY_SECONDS%

echo [CliTalkAgent] Building release in isolated target dir... >> "%REBUILD_LOG%"
copy /Y "%REBUILD_LOG%" "%LATEST_REBUILD_LOG%" >nul 2>&1
cargo build --manifest-path "%~dp0Cargo.toml" --release --target-dir "%REBUILD_TARGET%" >> "%REBUILD_LOG%" 2>&1
if errorlevel 1 goto build_error
if not exist "%BUILT_APP%" goto build_missing

echo [CliTalkAgent] Creating versioned backend exe %VERSIONED_APP% ... >> "%REBUILD_LOG%"
copy /Y "%REBUILD_LOG%" "%LATEST_REBUILD_LOG%" >nul 2>&1
copy /Y "%BUILT_APP%" "%VERSIONED_APP%" >> "%REBUILD_LOG%" 2>&1
if errorlevel 1 goto version_error

rem  Install the runtime scripts (start/stop/restart, watchdog, hidden launcher) from runtime\
rem  while the old backend is still running, so a failed install leaves the system up.
rem  robocopy copies only changed files; exit codes below 8 mean success.
echo [CliTalkAgent] Installing runtime scripts into %RUNTIME_DIR% ... >> "%REBUILD_LOG%"
robocopy "%~dp0runtime" "%RUNTIME_DIR%" /E /NJH /NJS /NP /NDL >> "%REBUILD_LOG%" 2>&1
if errorlevel 8 goto runtime_install_error

if not exist "%DATA_DIR%" mkdir "%DATA_DIR%"

echo [CliTalkAgent] Stopping backend on port %PORT% after successful build... >> "%REBUILD_LOG%"
copy /Y "%REBUILD_LOG%" "%LATEST_REBUILD_LOG%" >nul 2>&1
call :request_graceful_shutdown
rem Wait for the backend to gracefully drain in-flight turns (waiting on
rem external MCP / heartbeats) before proceeding. Poll the port; as soon as it is
rem free we continue, and only fall back to taskkill after ~96s.
set /a "DRAIN_WAITED=0"
:wait_drain
set "NEEDS_FORCE_STOP="
for /f "tokens=5" %%p in ('netstat -ano ^| findstr ":%PORT%" ^| findstr LISTENING') do (
    set "NEEDS_FORCE_STOP=1"
)
if not "%NEEDS_FORCE_STOP%"=="1" goto backend_stopped
if %DRAIN_WAITED% GEQ 96 goto force_stop_backend
call :sleep_seconds 3
set /a "DRAIN_WAITED+=3"
goto wait_drain
:force_stop_backend
echo [CliTalkAgent] Graceful shutdown did not stop the backend within grace; falling back to taskkill. >> "%REBUILD_LOG%"
for /f "tokens=5" %%p in ('netstat -ano ^| findstr ":%PORT%" ^| findstr LISTENING') do (
    taskkill /PID %%p /F /T >> "%REBUILD_LOG%" 2>&1
)
for /f "tokens=1,2" %%a in ('tasklist /NH ^| findstr /R /B /C:"clitalk-rust"') do (
    taskkill /PID %%b /F /T >> "%REBUILD_LOG%" 2>&1
)
call :sleep_seconds 1
:backend_stopped
set "STILL_LISTENING="
set "STUCK_PID="
for /f "tokens=5" %%p in ('netstat -ano ^| findstr ":%PORT%" ^| findstr LISTENING') do (
    set "STILL_LISTENING=1"
    set "STUCK_PID=%%p"
)
if not "%STILL_LISTENING%"=="1" goto backend_confirmed_stopped

rem Build succeeded but the first stop attempt failed. Do ONE more retry cycle
rem before giving up (do not loop forever): wait 10s, retry taskkill /F /T, re-check the port.
echo [CliTalkAgent] Backend still listening on port %PORT% after first stop attempt; waiting 10s then retrying taskkill... >> "%REBUILD_LOG%"
copy /Y "%REBUILD_LOG%" "%LATEST_REBUILD_LOG%" >nul 2>&1
call :sleep_seconds 10
for /f "tokens=5" %%p in ('netstat -ano ^| findstr ":%PORT%" ^| findstr LISTENING') do (
    taskkill /PID %%p /F /T >> "%REBUILD_LOG%" 2>&1
)
call :sleep_seconds 2
set "STILL_LISTENING="
set "STUCK_PID="
for /f "tokens=5" %%p in ('netstat -ano ^| findstr ":%PORT%" ^| findstr LISTENING') do (
    set "STILL_LISTENING=1"
    set "STUCK_PID=%%p"
)
if not "%STILL_LISTENING%"=="1" goto backend_confirmed_stopped
echo [CliTalkAgent] MANUAL ACTION REQUIRED: backend PID %STUCK_PID% is STILL listening on port %PORT% after retry; it may be an unkillable kernel-zombie process. Kill it manually or REBOOT before the new backend can start. >> "%REBUILD_LOG%"
copy /Y "%REBUILD_LOG%" "%LATEST_REBUILD_LOG%" >nul 2>&1
goto stop_error

:backend_confirmed_stopped
rem  The port going quiet is NOT the same as the old backend being gone. /api/shutdown
rem  closes the listener first and then drains in-flight sessions, so the process can stay
rem  alive for up to graceSeconds while still holding the data-dir lock (clitalk.lock).
rem  Starting the new instance at that moment makes it fail lock acquisition and exit(1)
rem  immediately -- the health checks fail, the script gives up, and by the time the old
rem  process finishes draining nothing is running at all. So wait for the SERVER process
rem  itself to exit, not just the port, so the new instance can take the data lock.
rem
rem  Match on --host to skip the --mcp-stdio bridges, which share the exe name and are
rem  legitimately alive for as long as their resident claude is.
set /a "EXIT_WAITED=0"
:wait_server_exit
set "SERVER_ALIVE="
for /f "tokens=2 delims==" %%p in ('wmic process where "name like 'clitalk-rust%%' and commandline like '%%--host%%'" get processid /value 2^>nul ^| findstr /R "^ProcessId="') do (
    if not "%%p"=="" set "SERVER_ALIVE=1"
)
if not "%SERVER_ALIVE%"=="1" goto server_exit_confirmed
if %EXIT_WAITED% GEQ 96 (
    echo [CliTalkAgent] Old backend process still alive after %EXIT_WAITED%s of draining; forcing it down. >> "%REBUILD_LOG%"
    for /f "tokens=2 delims==" %%p in ('wmic process where "name like 'clitalk-rust%%' and commandline like '%%--host%%'" get processid /value 2^>nul ^| findstr /R "^ProcessId="') do (
        taskkill /PID %%p /F /T >> "%REBUILD_LOG%" 2>&1
    )
    call :sleep_seconds 2
    goto server_exit_confirmed
)
call :sleep_seconds 3
set /a "EXIT_WAITED+=3"
goto wait_server_exit
:server_exit_confirmed
echo [CliTalkAgent] Old backend process confirmed gone after %EXIT_WAITED%s; data-dir lock is free. >> "%REBUILD_LOG%"
rem  Semantic search loads onnxruntime.dll at runtime. Copy it to the versions dir HERE
rem  (after the old backend is confirmed stopped), because the old backend keeps the dll
rem  loaded and locked during the build phase.
rem  Missing dll = semantic search disabled, trigram still runs (non-fatal), so keep it guarded.
if exist "%RUNTIME_DIR%\onnxruntime.dll" copy /Y "%RUNTIME_DIR%\onnxruntime.dll" "%VERSIONS_DIR%\onnxruntime.dll" >> "%REBUILD_LOG%" 2>&1

if not "%CLITALK_RESTART_STAGED_MARKER%"=="" (
    if not "%CLITALK_RESTART_MARKER%"=="" (
        if exist "%CLITALK_RESTART_STAGED_MARKER%" (
            echo [CliTalkAgent] Promoting restart marker after successful build and stop... >> "%REBUILD_LOG%"
            copy /Y "%REBUILD_LOG%" "%LATEST_REBUILD_LOG%" >nul 2>&1
            copy /Y "%CLITALK_RESTART_STAGED_MARKER%" "%CLITALK_RESTART_MARKER%" >> "%REBUILD_LOG%" 2>&1
            if errorlevel 1 goto marker_error
            del /Q "%CLITALK_RESTART_STAGED_MARKER%" >> "%REBUILD_LOG%" 2>&1
        )
    )
)

echo [CliTalkAgent] Starting backend on http://127.0.0.1:%PORT% ... >> "%REBUILD_LOG%"
copy /Y "%REBUILD_LOG%" "%LATEST_REBUILD_LOG%" >nul 2>&1
rem  LOG=... makes the launcher capture the backend's own stdout/stderr (panics, fatal
rem  startup errors) into .clitalk-rust\backend-stdout.log; the rebuild log below only
rem  records this launcher call, which returns immediately.
rem  The backend inherits this working directory, so switch to the runtime folder first.
cd /d "%RUNTIME_DIR%"
if exist "%RUNTIME_DIR%\desktop\launch-hidden.vbs" (
    wscript.exe "%RUNTIME_DIR%\desktop\launch-hidden.vbs" "%VERSIONED_APP%" "--host" "127.0.0.1" "--data-dir" "%DATA_DIR%" "LOG=%BACKEND_LOG%" >> "%REBUILD_LOG%" 2>&1
) else (
    if exist "%BACKEND_LOG%" move /Y "%BACKEND_LOG%" "%BACKEND_LOG%.prev" >nul 2>&1
    start "" /MIN /D "%RUNTIME_DIR%" cmd /c ""%VERSIONED_APP%" --host 127.0.0.1 --data-dir "%DATA_DIR%" >> "%BACKEND_LOG%" 2>&1"
)

echo [CliTalkAgent] Waiting for backend health... >> "%REBUILD_LOG%"
for /L %%i in (1,1,60) do (
    curl.exe -fsS "http://127.0.0.1:%PORT%/api/health" >> "%REBUILD_LOG%" 2>&1
    if not errorlevel 1 goto start_ok
    call :sleep_seconds 1
)
goto start_error

:start_ok

echo [CliTalkAgent] Writing backend version record... >> "%REBUILD_LOG%"
(
  echo {
  echo   "version": "%PKG_VERSION%",
  echo   "build": "%BUILD_NUM%",
  echo   "exe": "%VERSIONED_APP:\=\\\\%",
  echo   "port": %PORT%
  echo }
) > "%VERSION_RECORD%"
if errorlevel 1 goto version_record_error

echo [CliTalkAgent] Confirming backend health after version record update... >> "%REBUILD_LOG%"
curl.exe -fsS "http://127.0.0.1:%PORT%/api/health" >> "%REBUILD_LOG%" 2>&1
if errorlevel 1 goto start_error

for /f "skip=10 delims=" %%f in ('dir /b /a-d /o-d "%VERSIONS_DIR%\clitalk-rust-*.exe" 2^>nul') do del /Q "%VERSIONS_DIR%\%%f" >> "%REBUILD_LOG%" 2>&1

echo [CliTalkAgent] Backend rebuild and restart completed at %DATE% %TIME%. >> "%REBUILD_LOG%"
copy /Y "%REBUILD_LOG%" "%LATEST_REBUILD_LOG%" >nul 2>&1
call :notify "CliTalkAgent rebuildDONE" "Backend %VERSION_ID% is running on http://127.0.0.1:%PORT%"
set "EXITRC=0" & goto die

:build_error
echo [CliTalkAgent] Build failed at %DATE% %TIME%; old backend was left running. >> "%REBUILD_LOG%"
call :notify "CliTalkAgent rebuildFAILED" "Build failed; the OLD backend is still running. See .run-data\backend-rebuild.latest.log"
if not "%CLITALK_RESTART_STAGED_MARKER%"=="" del /Q "%CLITALK_RESTART_STAGED_MARKER%" >> "%REBUILD_LOG%" 2>&1
copy /Y "%REBUILD_LOG%" "%LATEST_REBUILD_LOG%" >nul 2>&1
set "EXITRC=1" & goto die

:build_missing
echo [CliTalkAgent] Build reported success but built exe was missing: %BUILT_APP% >> "%REBUILD_LOG%"
if not "%CLITALK_RESTART_STAGED_MARKER%"=="" del /Q "%CLITALK_RESTART_STAGED_MARKER%" >> "%REBUILD_LOG%" 2>&1
copy /Y "%REBUILD_LOG%" "%LATEST_REBUILD_LOG%" >nul 2>&1
set "EXITRC=1" & goto die

:runtime_install_error
echo [CliTalkAgent] Failed to install runtime scripts into %RUNTIME_DIR%; old backend was left running. >> "%REBUILD_LOG%"
call :notify "CliTalkAgent rebuildFAILED" "Runtime scripts could not be installed; the OLD backend is still running. See .run-data\backend-rebuild.latest.log"
if not "%CLITALK_RESTART_STAGED_MARKER%"=="" del /Q "%CLITALK_RESTART_STAGED_MARKER%" >> "%REBUILD_LOG%" 2>&1
copy /Y "%REBUILD_LOG%" "%LATEST_REBUILD_LOG%" >nul 2>&1
set "EXITRC=1" & goto die

:marker_error
echo [CliTalkAgent] Failed to promote restart marker; old backend was left running. >> "%REBUILD_LOG%"
copy /Y "%REBUILD_LOG%" "%LATEST_REBUILD_LOG%" >nul 2>&1
set "EXITRC=1" & goto die

:version_error
echo [CliTalkAgent] Failed to create versioned backend exe; old backend was left running. >> "%REBUILD_LOG%"
if not "%CLITALK_RESTART_STAGED_MARKER%"=="" del /Q "%CLITALK_RESTART_STAGED_MARKER%" >> "%REBUILD_LOG%" 2>&1
copy /Y "%REBUILD_LOG%" "%LATEST_REBUILD_LOG%" >nul 2>&1
set "EXITRC=1" & goto die

:stop_error
echo [CliTalkAgent] Stop failed at %DATE% %TIME%; old backend was left running and version record was not changed. >> "%REBUILD_LOG%"
if not "%CLITALK_RESTART_STAGED_MARKER%"=="" del /Q "%CLITALK_RESTART_STAGED_MARKER%" >> "%REBUILD_LOG%" 2>&1
copy /Y "%REBUILD_LOG%" "%LATEST_REBUILD_LOG%" >nul 2>&1
set "EXITRC=1" & goto die

:version_id_error
echo [CliTalkAgent] Failed to create backend version id; old backend was left running. >> "%REBUILD_LOG%"
if not "%CLITALK_RESTART_STAGED_MARKER%"=="" del /Q "%CLITALK_RESTART_STAGED_MARKER%" >> "%REBUILD_LOG%" 2>&1
copy /Y "%REBUILD_LOG%" "%LATEST_REBUILD_LOG%" >nul 2>&1
set "EXITRC=1" & goto die

:version_id_error_without_log
echo [CliTalkAgent] Failed to create backend version id; old backend was left running.
set "EXITRC=1" & goto die

:version_record_error
echo [CliTalkAgent] Failed to write backend version record at %DATE% %TIME%. >> "%REBUILD_LOG%"
copy /Y "%REBUILD_LOG%" "%LATEST_REBUILD_LOG%" >nul 2>&1
set "EXITRC=1" & goto die

:start_error
echo [CliTalkAgent] Backend did not become ready at %DATE% %TIME%. >> "%REBUILD_LOG%"
call :notify "CliTalkAgent rebuildFAILED" "New backend %VERSION_ID% did not start. See .run-data\backend-rebuild.latest.log"
copy /Y "%REBUILD_LOG%" "%LATEST_REBUILD_LOG%" >nul 2>&1
set "EXITRC=1" & goto die

:die
rmdir /s /q "%REBUILD_LOCK%" 2>nul
exit /b %EXITRC%

:request_graceful_shutdown
set "AUTH_TOKEN="
if exist "%DATA_DIR%\auth.json" (
    for /f tokens^=4^ delims^=^" %%t in ('findstr /C:"token" "%DATA_DIR%\auth.json"') do set "AUTH_TOKEN=%%t"
)
if not "%AUTH_TOKEN%"=="" (
    echo [CliTalkAgent] Requesting graceful backend shutdown... >> "%REBUILD_LOG%"
    curl.exe -m 10 -fsS -X POST -H "X-CLItalk-Token: %AUTH_TOKEN%" -H "x-clitalk-confirm: 1" "http://127.0.0.1:%PORT%/api/shutdown" >> "%REBUILD_LOG%" 2>&1
)
exit /b 0

:sleep_seconds
set "SLEEP_SECONDS=%~1"
if "%SLEEP_SECONDS%"=="" exit /b 0
if "%SLEEP_SECONDS%"=="0" exit /b 0
set /a SLEEP_PINGS=SLEEP_SECONDS + 1
ping -n %SLEEP_PINGS% 127.0.0.1 >nul 2>&1
exit /b 0

:notify
rem  Best-effort Windows tray balloon/toast (shows even when running hidden). title=%~1 text=%~2
rem  Failures (e.g. no PowerShell) do not affect the main flow (try/catch + redirect to nul).
powershell -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -Command "try{Add-Type -AssemblyName System.Windows.Forms;$n=New-Object System.Windows.Forms.NotifyIcon;$n.Icon=[System.Drawing.SystemIcons]::Information;$n.BalloonTipTitle='%~1';$n.BalloonTipText='%~2';$n.Visible=$true;$n.ShowBalloonTip(5000);Start-Sleep -Seconds 4;$n.Visible=$false;$n.Dispose()}catch{}" >nul 2>&1
exit /b 0
