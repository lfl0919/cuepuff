#!/usr/bin/env bash
# 启动打包好的 Windows 程序，确认几秒后还活着，并把日志写成 GitHub 注解。用法：smoke_windows.sh <程序目录>
set -uo pipefail
HOME_DIR="$(mktemp -d)"
DESK_AGENT_HOME="$(cygpath -w "$HOME_DIR")" "$1/CuePuff.exe" &
PID=$!
sleep 12
ALIVE=1
kill -0 "$PID" 2> /dev/null || ALIVE=0
TITLES="$(powershell -NoProfile -Command "[Console]::OutputEncoding=[Text.Encoding]::UTF8; Get-Process CuePuff -ErrorAction SilentlyContinue | ForEach-Object { \$_.MainWindowTitle }")"
kill "$PID" 2> /dev/null
LOG="$(cat "$HOME_DIR"/desk-agent.log 2> /dev/null | tail -40)"
TEXT="alive=$ALIVE window=[$TITLES]"$'\n'"$LOG"
TEXT="${TEXT//'%'/%25}"
TEXT="${TEXT//$'\r'/}"
echo "::notice title=smoke::${TEXT//$'\n'/%0A}"
[ "$ALIVE" = 1 ]
