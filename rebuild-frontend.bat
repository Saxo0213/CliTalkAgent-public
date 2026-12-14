@echo off
rem  Desktop shell (Tauri) rebuild + restart helper.
rem  Builds src-tauri in release, promotes it to a versioned exe under
rem  .run-data\frontend-versions, then restarts the desktop window.
rem  The backend is NOT touched by this script.
setlocal EnableExtensions EnableDelayedExpansion
set "ROOT=%~dp0"
rem Source lives in this folder (dev repo main\); the running system lives in RUNTIME_DIR, taken from CLITALK_RUNTIME_DIR.
if not defined CLITALK_RUNTIME_DIR (echo [CliTalkAgent] CLITALK_RUNTIME_DIR is not set. Set it to the runtime folder, e.g. setx CLITALK_RUNTIME_DIR X:\AgentRuntime, then open a new console. & exit /b 1)
set "RUNTIME_DIR=%CLITALK_RUNTIME_DIR%"
set "RUN_DIR=%RUNTIME_DIR%\.run-data"
set "VERSIONS_DIR=%RUN_DIR%\frontend-versions"

if not exist "%RUN_DIR%" mkdir "%RUN_DIR%"
if not exist "%VERSIONS_DIR%" mkdir "%VERSIONS_DIR%"

rem The version is the one in Cargo.toml; each deploy gets the next build number. Numbering
rem continues from the older clitalk-tauri-1.0.N.exe names.
set "PKG_VERSION="
for /f "tokens=2 delims== " %%v in ('findstr /b /c:"version" "%ROOT%Cargo.toml"') do if not defined PKG_VERSION set "PKG_VERSION=%%~v"
set "MAX_BUILD=0"
for /f "delims=" %%f in ('dir /b /a-d "%VERSIONS_DIR%\clitalk-tauri-1.0.*.exe" 2^>nul') do (
    set "VNAME=%%~nf"
    set "PATCH=!VNAME:clitalk-tauri-1.0.=!"
    if !PATCH! GTR !MAX_BUILD! set "MAX_BUILD=!PATCH!"
)
for /f "delims=" %%f in ('dir /b /a-d "%VERSIONS_DIR%\clitalk-tauri-build-*.exe" 2^>nul') do (
    set "VNAME=%%~nf"
    set "PATCH=!VNAME:clitalk-tauri-build-=!"
    if !PATCH! GTR !MAX_BUILD! set "MAX_BUILD=!PATCH!"
)
set /a BUILD_NUM=MAX_BUILD + 1
set "VERSION_ID=%PKG_VERSION%+!BUILD_NUM!"
set "VERSIONED_APP=%VERSIONS_DIR%\clitalk-tauri-build-!BUILD_NUM!.exe"
set "BUILD_LOG=%RUN_DIR%\frontend-rebuild-build-!BUILD_NUM!.log"

echo [CliTalkAgent Desktop] Building %VERSION_ID% ... this takes a few minutes.
echo [CliTalkAgent Desktop] Building %VERSION_ID% > "%BUILD_LOG%"
cargo build --manifest-path "%ROOT%src-tauri\Cargo.toml" --release >> "%BUILD_LOG%" 2>&1
if errorlevel 1 (
    echo [CliTalkAgent Desktop] BUILD FAILED. See "%BUILD_LOG%".
    exit /b 1
)

set "BUILT_APP=%ROOT%src-tauri\target\release\clitalk-tauri.exe"
if not exist "%BUILT_APP%" (
    echo [CliTalkAgent Desktop] Built exe not found at "%BUILT_APP%".
    exit /b 1
)
copy /Y "%BUILT_APP%" "%VERSIONED_APP%" >> "%BUILD_LOG%" 2>&1
if errorlevel 1 (
    echo [CliTalkAgent Desktop] Failed to create versioned exe.
    exit /b 1
)

rem  Stop any running desktop window, then start the new one.
for /f "tokens=1,2" %%a in ('tasklist /NH ^| findstr /R /B /C:"clitalk-tauri"') do (
    taskkill /PID %%b /F /T >nul 2>&1
)
call "%RUNTIME_DIR%\start-desktop.bat"
echo [CliTalkAgent Desktop] %VERSION_ID% is running.
exit /b 0
