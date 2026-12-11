@echo off
rem Starts Caudal in this window and opens the dashboard. Close the window
rem (or press Ctrl-C) to stop it.
title Caudal
set "CAUDAL_CONFIG=%ProgramData%\Caudal\caudal.toml"
set "CAUDAL_URL=http://127.0.0.1:8080/"

rem Already running (as a second launch, or as a service)? Just open the dashboard.
"%SystemRoot%\System32\curl.exe" -s -o NUL --max-time 2 "%CAUDAL_URL%" && (
  start "" "%CAUDAL_URL%"
  exit /b 0
)

"%~dp0caudal.exe" check "%CAUDAL_CONFIG%" || (
  echo.
  echo The configuration has an error: fix "%CAUDAL_CONFIG%" and start Caudal again.
  pause
  exit /b 1
)

cd /d "%ProgramData%\Caudal"
start "" /b cmd /c "timeout /t 3 /nobreak >nul & start "" "%CAUDAL_URL%""
"%~dp0caudal.exe" --config "%CAUDAL_CONFIG%"
if errorlevel 1 pause
