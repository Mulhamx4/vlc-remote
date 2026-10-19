@echo off
rem One click: starts VLC (with its web interface), the remote server and the public tunnel.
rem Drag a video file onto this .bat to open it in VLC straight away.
title VLC Remote
chcp 65001 >nul
cd /d "%~dp0"
where python >nul 2>nul
if errorlevel 1 (
  echo Python was not found. Install it from python.org and try again.
  pause
  exit /b 1
)
python app.py --vlc --tunnel %*
echo.
echo Stopped. Press any key to close this window.
pause >nul
