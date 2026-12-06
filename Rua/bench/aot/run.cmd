@echo off
rem 双击即可。等价于：
rem   powershell -NoProfile -ExecutionPolicy Bypass -File bench\aot\run.ps1
setlocal
set DIR=%~dp0
if "%~1"=="" (
  powershell -NoProfile -ExecutionPolicy Bypass -File "%DIR%run.ps1"
) else (
  powershell -NoProfile -ExecutionPolicy Bypass -File "%DIR%run.ps1" %*
)
endlocal
