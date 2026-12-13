@echo off
rem Double-click to remove farwire from your plug-in folders.
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0install-windows.ps1" -Uninstall
echo.
pause
