@echo off
setlocal
cd /d "%~dp0"
where pnpm >nul 2>nul
if errorlevel 1 (
    call npm -g install pnpm
    if errorlevel 1 exit /b 1
)
call pnpm install --frozen-lockfile || call pnpm install
if errorlevel 1 exit /b 1
set "_PREV_NODE_OPTIONS=%NODE_OPTIONS%"
set "NODE_OPTIONS=--max-old-space-size=4096"
call pnpm run build
set "_BUILD_ERR=%ERRORLEVEL%"
set "NODE_OPTIONS=%_PREV_NODE_OPTIONS%"
if not "%_BUILD_ERR%"=="0" exit /b %_BUILD_ERR%
call node server/node/server.cjs
