@echo off
rem  Launch the CliTalkAgent desktop window (Tauri shell with system tray).
rem  Picks the newest versioned exe under .run-data\frontend-versions and starts
rem  it detached via desktop\launch-hidden.vbs so it survives the caller exiting.
rem  Falls back to a browser app-window if no desktop exe has been built yet.
setlocal EnableExtensions
set "ROOT=%~dp0"
set "VERSIONS=%ROOT%.run-data\frontend-versions"
call "%ROOT%scripts\clitalk-port.bat" "%ROOT%"
set "URL=http://127.0.0.1:%PORT%"

set "EXE="
for /f "delims=" %%f in ('dir /b /a-d /o-d "%VERSIONS%\clitalk-tauri-*.exe" 2^>nul') do (
    set "EXE=%VERSIONS%\%%f"
    goto found
)
:found

if defined EXE (
    cd /d "%ROOT%"
    set "CLITALK_URL=%URL%"
    set "CLITALK_PORT=%PORT%"
    if exist "%ROOT%desktop\launch-hidden.vbs" (
        wscript.exe "%ROOT%desktop\launch-hidden.vbs" "%EXE%"
    ) else (
        start "" "%EXE%"
    )
    echo Launched desktop shell: %EXE%
    exit /b 0
)

echo No desktop exe found. Run rebuild-frontend.bat to build it.
echo Falling back to a browser window.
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
start "" "%URL%"
exit /b 0
