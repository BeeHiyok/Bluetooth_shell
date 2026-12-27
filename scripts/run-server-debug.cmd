@echo off
rem ---------------------------------------------------------------------------
rem 在可见的 cmd 窗口里启动蓝牙服务端，方便盯着日志调试。
rem
rem 用法:
rem   scripts\run-server-debug.cmd                     蓝牙 + 随机 token
rem   scripts\run-server-debug.cmd --no-auth            不校验 token
rem   scripts\run-server-debug.cmd --timeout-ms 2000   默认超时 2 秒
rem   scripts\run-server-debug.cmd --transport tcp     走 TCP
rem
rem 窗口不会自动关闭：服务端退出后会暂停，方便看最后的报错。
rem 停止服务端：在这个窗口里按 Ctrl+C。
rem ---------------------------------------------------------------------------
setlocal
set "ROOT=%~dp0.."
set "EXE=%ROOT%\target\x86_64-pc-windows-gnu\release\bsh-server.exe"
if not exist "%EXE%" set "EXE=%ROOT%\target\x86_64-pc-windows-gnu\debug\bsh-server.exe"
if not exist "%EXE%" (
    echo [x] 找不到 bsh-server.exe，请先运行 scripts\build.ps1
    pause
    exit /b 1
)

title bsh-server - Bluetooth Shell
echo ============================================================
echo  Bluetooth Shell 服务端（调试模式）
echo  exe : %EXE%
echo  参数: %*
echo ============================================================
echo.

"%EXE%" --transport bt --log-level debug %*
set "CODE=%ERRORLEVEL%"

echo.
echo ============================================================
echo  服务端已退出，退出码 %CODE%
echo ============================================================
pause
