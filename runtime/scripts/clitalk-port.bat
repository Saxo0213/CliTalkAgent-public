@echo off
rem  Resolve the backend port into PORT for the calling script.
rem  Order: CLITALK_PORT from the environment, then CLITALK_PORT in the runtime .env, then 4318.
rem  The backend reads the same CLITALK_PORT itself, so scripts never pass --port and
rem  never override the port in config.json.
rem  Usage: call "<runtime dir>\scripts\clitalk-port.bat" "<runtime dir>"
set "PORT="
if defined CLITALK_PORT set "PORT=%CLITALK_PORT%"
if not defined PORT if exist "%~1\.env" for /f "usebackq eol=# tokens=1,* delims==" %%a in ("%~1\.env") do if /i "%%a"=="CLITALK_PORT" set "PORT=%%b"
if not defined PORT set "PORT=4318"
exit /b 0
