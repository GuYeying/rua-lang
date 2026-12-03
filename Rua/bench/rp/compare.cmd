@echo off
setlocal
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0compare.ps1" %*
endlocal
