@echo off
setlocal
set "SCRIPT_DIR=%~dp0"
echo Requesting Administrator approval (UAC) to install signed WinAgent uiAccess=true binaries...
powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "Start-Process powershell.exe -Verb RunAs -Wait -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-NoExit','-File','\"%SCRIPT_DIR%install-uiaccess.ps1\"'"
endlocal
