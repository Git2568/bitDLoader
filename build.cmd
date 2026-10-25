@echo off
setlocal EnableExtensions DisableDelayedExpansion
pushd "%~dp0"
if errorlevel 1 goto :pushd_failed

set "NPM_CMD="
for /f "delims=" %%N in ('where npm.cmd 2^>nul') do if not defined NPM_CMD set "NPM_CMD=%%N"
if defined NPM_CMD goto :check_tools
if defined FNM_DIR if exist "%FNM_DIR%\aliases\default\npm.cmd" set "PATH=%FNM_DIR%\aliases\default;%PATH%"
for /f "delims=" %%F in ('where fnm.exe 2^>nul') do if not defined NPM_CMD if exist "%%~dpFaliases\default\npm.cmd" set "PATH=%%~dpFaliases\default;%PATH%"
for /f "delims=" %%N in ('where npm.cmd 2^>nul') do if not defined NPM_CMD set "NPM_CMD=%%N"

:check_tools
where node.exe >nul 2>nul
if errorlevel 1 (
  echo ERROR: node.exe was not found on PATH. Install Node.js or configure PATH.
  echo Add the directory containing node.exe and npm.cmd to your Windows user PATH.
  set "RC=1"
  pause
  goto :finish
)
where npm.cmd >nul 2>nul
if errorlevel 1 (
  echo ERROR: npm.cmd was not found on PATH. Install npm with Node.js or configure PATH.
  echo Add the directory containing npm.cmd to your Windows user PATH.
  set "RC=1"
  pause
  goto :finish
)
where cargo.exe >nul 2>nul
if errorlevel 1 (
  echo ERROR: cargo.exe was not found on PATH. Install Rust and Cargo or configure PATH.
  set "RC=1"
  pause
  goto :finish
)

if exist "node_modules\.bin\tauri.cmd" goto :build
if exist "package-lock.json" goto :install_ci
goto :install_npm

:install_ci
echo Installing frontend dependencies with npm ci...
call "%NPM_CMD%" ci
set "RC=%errorlevel%"
if not "%RC%"=="0" goto :finish
goto :build

:install_npm
echo Installing frontend dependencies with npm install...
call "%NPM_CMD%" install
set "RC=%errorlevel%"
if not "%RC%"=="0" goto :finish

:build
call "%NPM_CMD%" run tauri -- build %*
set "RC=%errorlevel%"
if not "%RC%"=="0" goto :finish
echo Default output locations:
echo   src-tauri\target\release\bitdloader.exe
echo   src-tauri\target\release\bundle
goto :finish

:pushd_failed
echo ERROR: Could not change to the project directory.
endlocal & exit /b 1

:finish
popd
endlocal & exit /b %RC%
