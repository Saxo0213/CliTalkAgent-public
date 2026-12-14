@echo off
rem  Register (or remove with --uninstall) the backend watchdog as a Windows scheduled task.
rem  It probes http://127.0.0.1:%CLITALK_PORT%/api/health every 5 minutes and restarts the backend when
rem  three probes in a row fail, so a crashed backend no longer sits dead until someone notices.
rem  The task runs through desktop\launch-hidden.vbs so no console window pops up.
setlocal EnableExtensions
cd /d "%~dp0"
set "ROOT=%~dp0"
set "TASK_NAME=CliTalkAgent Backend Watchdog"
set "WATCHDOG=%ROOT%scripts\clitalk-watchdog.bat"
set "LAUNCHER=%ROOT%desktop\launch-hidden.vbs"

if /I "%~1"=="--uninstall" (
    schtasks /delete /tn "%TASK_NAME%" /f
    exit /b %ERRORLEVEL%
)

if not exist "%WATCHDOG%" (
    echo Watchdog script not found: %WATCHDOG%
    exit /b 1
)
if not exist "%LAUNCHER%" (
    echo Hidden launcher not found: %LAUNCHER%
    exit /b 1
)

schtasks /create /tn "%TASK_NAME%" /tr "wscript.exe \"%LAUNCHER%\" \"%WATCHDOG%\"" /sc minute /mo 5 /f
if errorlevel 1 (
    echo Failed to register the watchdog task.
    exit /b 1
)
echo Watchdog registered: "%TASK_NAME%" runs every 5 minutes.
echo Remove it with: install-watchdog.bat --uninstall
exit /b 0
