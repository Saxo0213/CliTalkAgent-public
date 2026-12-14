@echo off
rem  Backend watchdog: one health-probe pass, restart the backend only if it is really down.
rem  Registered as a Windows scheduled task by install-watchdog.bat (every 5 minutes).
rem  Quiet by design: it writes to .clitalk-rust\watchdog.log only when it acts.
setlocal EnableExtensions
set "ROOT=%~dp0.."
for %%r in ("%ROOT%") do set "ROOT=%%~fr"
set "DATA_DIR=%ROOT%\.clitalk-rust"
set "RUN_DIR=%ROOT%\.run-data"
set "LOG=%DATA_DIR%\watchdog.log"
call "%~dp0clitalk-port.bat" "%ROOT%"
set "URL=http://127.0.0.1:%PORT%"

rem  A deploy stops the backend on purpose for minutes (build, then restart). Never fight it.
if exist "%RUN_DIR%\rebuild.lock" exit /b 0

rem  Three probes 10s apart: one miss is a hiccup or a manual restart, three in a row is a
rem  dead backend. This keeps a scheduled run self-contained, with no state file to track.
call :probe
if not errorlevel 1 exit /b 0
call :sleep 10
call :probe
if not errorlevel 1 exit /b 0
call :sleep 10
call :probe
if not errorlevel 1 exit /b 0

if not exist "%DATA_DIR%" mkdir "%DATA_DIR%" >nul 2>&1
echo [%DATE% %TIME%] backend did not answer %URL%/api/health on 3 probes; restarting >> "%LOG%"

rem  Record WHY before restarting. "Process gone" and "process alive but not answering" are
rem  completely different failures, so the log records which one happened.
rem  A hung process leaves no panic.log or Windows Application Error,
rem  so the diagnosis line below is the only way to tell the two apart.
rem
set "SRV_PID="
for /f "tokens=2 delims==" %%p in ('wmic process where "name like 'clitalk-rust%%' and commandline like '%%--host%%'" get processid /value 2^>nul ^| findstr /R "^ProcessId="') do (
    if not "%%p"=="" set "SRV_PID=%%p"
)
set "PORT_STATE=closed"
for /f "tokens=5" %%q in ('netstat -ano ^| findstr ":%PORT%" ^| findstr LISTENING') do set "PORT_STATE=listening"
if defined SRV_PID (
    echo [%DATE% %TIME%]   diagnosis: server process ALIVE pid=%SRV_PID%, port %PORT_STATE% -- hung, not crashed >> "%LOG%"
    wmic process where "processid=%SRV_PID%" get WorkingSetSize,ThreadCount,UserModeTime /value 2>nul | findstr /R "=[0-9]" >> "%LOG%"
) else (
    echo [%DATE% %TIME%]   diagnosis: no server process, port %PORT_STATE% -- it exited on its own >> "%LOG%"
)

rem  Keep the dying run's stdout: restarting rotates it to .prev, and a second restart would
rem  overwrite that, so copy it aside first.
if exist "%DATA_DIR%\backend-stdout.log" (
    for /f "tokens=1-3 delims=/: " %%a in ("%TIME%") do set "STAMP=%%a%%b%%c"
    copy /Y "%DATA_DIR%\backend-stdout.log" "%DATA_DIR%\backend-stdout.outage-%STAMP%.log" >nul 2>&1
)

call "%~dp0clitalk-cmd.bat" restart-backend >> "%LOG%" 2>&1
call :probe
if errorlevel 1 (
    echo [%DATE% %TIME%] restart FAILED: backend still not answering; see backend-stdout.log.prev >> "%LOG%"
    exit /b 1
)
echo [%DATE% %TIME%] restart OK: backend is answering again >> "%LOG%"
exit /b 0

:probe
curl.exe -fsS -m 10 "%URL%/api/health" >nul 2>&1
exit /b %ERRORLEVEL%

:sleep
set "SLEEP_SECONDS=%~1"
set /a SLEEP_PINGS=SLEEP_SECONDS + 1
ping -n %SLEEP_PINGS% 127.0.0.1 >nul 2>&1
exit /b 0
