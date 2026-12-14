@echo off
cd /d "%~dp0"
net session >nul 2>&1
if errorlevel 1 (
    mshta "vbscript:CreateObject(""Shell.Application"").ShellExecute(""%~f0"", ""--elevated"", ""%~dp0"", ""runas"", 1)(window.close)"
    exit /b 0
)
if /I "%~1"=="--elevated" shift /1
call "%~dp0scripts\clitalk-cmd.bat" restart-frontend
exit /b %ERRORLEVEL%
