@echo off
setlocal EnableExtensions EnableDelayedExpansion

set "ACTION=%~1"
set "ROOT=%~dp0.."
for %%r in ("%ROOT%") do set "ROOT=%%~fr"
set "RUN_DIR=%ROOT%\.run-data"
set "BACKEND_VERSIONS_DIR=%RUN_DIR%\versions"
set "FRONTEND_VERSIONS_DIR=%RUN_DIR%\frontend-versions"
set "DATA_DIR=%ROOT%\.clitalk-rust"
set "BACKEND_LOG=%DATA_DIR%\backend-stdout.log"
call "%~dp0clitalk-port.bat" "%ROOT%"
set "URL=http://127.0.0.1:%PORT%"
set "HIDDEN_LAUNCHER=%ROOT%\desktop\launch-hidden.vbs"

if /I "%ACTION%"=="start-frontend" goto start_frontend
if /I "%ACTION%"=="restart-all" goto restart_all
if /I "%ACTION%"=="restart-backend" goto restart_backend
if /I "%ACTION%"=="restart-frontend" goto restart_frontend
if /I "%ACTION%"=="stop-all" goto stop_all
if /I "%ACTION%"=="stop-backend" goto stop_backend
if /I "%ACTION%"=="stop-frontend" goto stop_frontend

echo Unknown CliTalkAgent action: %ACTION%
exit /b 2

:stop_frontend
for /f "tokens=1,2" %%a in ('tasklist /NH ^| findstr /R /B /C:"clitalk-tauri"') do (
    taskkill /PID %%b /F /T >nul 2>&1
)
call :stop_browser_app "msedge.exe" "%URL%"
call :stop_browser_app "msedge.exe" "http://localhost:%PORT%"
call :stop_browser_app "chrome.exe" "%URL%"
call :stop_browser_app "chrome.exe" "http://localhost:%PORT%"
exit /b 0

:stop_backend
for /f "tokens=5" %%p in ('netstat -ano ^| findstr ":%PORT%" ^| findstr LISTENING') do (
    taskkill /PID %%p /F /T >nul 2>&1
)
for /f "tokens=1,2" %%a in ('tasklist /NH ^| findstr /R /B /C:"clitalk-rust"') do (
    taskkill /PID %%b /F /T >nul 2>&1
)
exit /b 0

:stop_all
call :stop_frontend
call :stop_backend
exit /b 0

:restart_backend
call :stop_backend
call :sleep 1
call :start_backend
exit /b %ERRORLEVEL%

:restart_frontend
call :stop_frontend
call :sleep 1
call :start_frontend
exit /b %ERRORLEVEL%

:restart_all
call :stop_frontend
call :stop_backend
call :sleep 1
call :start_backend
if errorlevel 1 exit /b %ERRORLEVEL%
call :start_frontend
exit /b %ERRORLEVEL%

:start_frontend
call :ensure_backend
if errorlevel 1 exit /b %ERRORLEVEL%
call :stop_frontend
call :sleep 1
if /I "%CLITALK_USE_BROWSER%"=="1" (
    call :start_browser_frontend
    exit /b %ERRORLEVEL%
)
call :latest_frontend_exe
if defined FRONTEND_EXE if exist "%FRONTEND_EXE%" (
    set "CLITALK_URL=%URL%"
    set "CLITALK_PORT=%PORT%"
    start "" /D "%ROOT%" "%FRONTEND_EXE%"
    exit /b 0
)
call :start_browser_frontend
exit /b %ERRORLEVEL%

:ensure_backend
call :health
if not errorlevel 1 exit /b 0
call :start_backend
exit /b %ERRORLEVEL%

:start_backend
call :latest_backend_exe
if not defined BACKEND_EXE (
    echo No versioned backend was found. Run rebuild backend first.
    exit /b 1
)
if not exist "%DATA_DIR%" mkdir "%DATA_DIR%" >nul 2>&1
if exist "%HIDDEN_LAUNCHER%" (
    wscript.exe "%HIDDEN_LAUNCHER%" "%BACKEND_EXE%" "--host" "127.0.0.1" "--data-dir" "%DATA_DIR%" "LOG=%BACKEND_LOG%"
) else (
    if exist "%BACKEND_LOG%" move /Y "%BACKEND_LOG%" "%BACKEND_LOG%.prev" >nul 2>&1
    start "" /MIN /D "%ROOT%" cmd /c ""%BACKEND_EXE%" --host 127.0.0.1 --data-dir "%DATA_DIR%" >> "%BACKEND_LOG%" 2>&1"
)
call :wait_health 40
exit /b %ERRORLEVEL%

:latest_backend_exe
set "BACKEND_EXE="
for /f "delims=" %%f in ('dir /b /a-d /o-d "%BACKEND_VERSIONS_DIR%\clitalk-rust-*.exe" 2^>nul') do (
    set "BACKEND_EXE=%BACKEND_VERSIONS_DIR%\%%f"
    goto latest_backend_done
)
:latest_backend_done
exit /b 0

:latest_frontend_exe
set "FRONTEND_EXE="
for /f "delims=" %%f in ('dir /b /a-d /o-d "%FRONTEND_VERSIONS_DIR%\clitalk-tauri-*.exe" 2^>nul') do (
    set "FRONTEND_EXE=%FRONTEND_VERSIONS_DIR%\%%f"
    goto latest_frontend_done
)
:latest_frontend_done
exit /b 0

:start_browser_frontend
if exist "%ProgramFiles(x86)%\Microsoft\Edge\Application\msedge.exe" (
    start "" "%ProgramFiles(x86)%\Microsoft\Edge\Application\msedge.exe" --app="%URL%" --new-window
    exit /b 0
)
if exist "%ProgramFiles%\Microsoft\Edge\Application\msedge.exe" (
    start "" "%ProgramFiles%\Microsoft\Edge\Application\msedge.exe" --app="%URL%" --new-window
    exit /b 0
)
if exist "%ProgramFiles%\Google\Chrome\Application\chrome.exe" (
    start "" "%ProgramFiles%\Google\Chrome\Application\chrome.exe" --app="%URL%" --new-window
    exit /b 0
)
if exist "%ProgramFiles(x86)%\Google\Chrome\Application\chrome.exe" (
    start "" "%ProgramFiles(x86)%\Google\Chrome\Application\chrome.exe" --app="%URL%" --new-window
    exit /b 0
)
start "" "%URL%"
exit /b 0

:stop_browser_app
set "BROWSER_NAME=%~1"
set "BROWSER_URL=%~2"
for /f "tokens=2 delims==" %%p in ('wmic process where "name='%BROWSER_NAME%' and commandline like '%%--app=%BROWSER_URL%%%'" get processid /value 2^>nul ^| findstr /R "^ProcessId="') do (
    taskkill /PID %%p /F /T >nul 2>&1
)
exit /b 0

:wait_health
set "ATTEMPTS=%~1"
if "%ATTEMPTS%"=="" set "ATTEMPTS=40"
for /L %%i in (1,1,%ATTEMPTS%) do (
    call :health
    if not errorlevel 1 exit /b 0
    call :sleep 1
)
echo Backend did not become ready at %URL%.
exit /b 1

:health
curl.exe -fsS "%URL%/api/health" >nul 2>&1
exit /b %ERRORLEVEL%

:sleep
set "SECONDS=%~1"
if "%SECONDS%"=="" set "SECONDS=1"
timeout /t %SECONDS% /nobreak >nul 2>&1
exit /b 0
