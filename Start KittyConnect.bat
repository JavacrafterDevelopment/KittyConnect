@echo off
rem Starts Portside from this folder, the same as double-clicking
rem KittyConnect.exe. Its data stays in this folder, in data\ (TailCat runs
rem inside KittyConnect.exe and portside_net.dll; nothing is unpacked).
cd /d "%~dp0"
if not exist "%~dp0KittyConnect.exe" (
  echo KittyConnect.exe is not in this folder: %~dp0
  pause
  exit /b 1
)
start "" "%~dp0KittyConnect.exe" %*
