@echo off
rem Double-click to install the latest farwire release into your DAW's plug-in folders.
rem Options: "Install farwire.cmd" -UserOnly    (no administrator prompt)
rem          "Install farwire.cmd" -Build       (build from this source instead; never updates)
rem          "Install farwire.cmd" -Uninstall
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0install-windows.ps1" %*
echo.
pause
