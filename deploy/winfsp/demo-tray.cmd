@echo off
setlocal
set "app=%~dp0brewfs-winfsp.exe"
if not exist "%app%" set "app=%~dp0..\..\target\debug\brewfs-winfsp.exe"
if not exist "%app%" set "app=%~dp0..\..\target\release\brewfs-winfsp.exe"
if not exist "%app%" (
    echo Put demo-tray.cmd next to brewfs-winfsp.exe and try again.
    pause
    exit /b 1
)
start "" "%app%" tray --demo
exit /b %errorlevel%
