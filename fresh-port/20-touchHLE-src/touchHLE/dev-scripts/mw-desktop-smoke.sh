#!/bin/bash
# 桌面启动冒烟:用全新存档把游戏真的开起来 → 到标题 → 点「进入游戏」→ 点过开场剧情 → 再跑一会儿 → 判定。
# 构建机没有显示器:Linux 用 xvfb-run 包一层;Windows 在 Git Bash 里跑,程序旁边放好软件渲染的 opengl32.dll。
# 用法:mw-desktop-smoke.sh <touchHLE 程序> <MoleWorld.app> <新的输出目录> [最后静置几秒,默认 30]
set -uo pipefail
BIN="$1"; APP="$(cd "$2" && pwd)"; OUT="$3"; IDLE="${4:-30}"
HERE="$(cd "$(dirname "$0")" && pwd)"; SRC="$(dirname "$HERE")"
[ -e "$OUT" ] && { echo "输出目录已存在,换一个:$OUT"; exit 2; }
mkdir -p "$OUT/run" && OUT="$(cd "$OUT" && pwd)"
export PYTHONUTF8=1   # Windows 的控制台默认不是 UTF-8,中文会打不出来
PY=python3; for p in python3 python; do "$p" -c "import PIL" 2>/dev/null && PY=$p && break; done   # 挑一个装了 Pillow 的
native() { if command -v cygpath >/dev/null; then cygpath -w "$1"; else echo "$1"; fi; }
cp "$BIN" "$OUT/run/"; cp "$(dirname "$BIN")"/*.dll "$OUT/run/" 2>/dev/null
cp -r "$SRC/touchHLE_dylibs" "$SRC/touchHLE_fonts" "$SRC/touchHLE_default_options.txt" "$OUT/run/"
cd "$OUT/run" || exit 2
export MOLE_DIAG=1 MOLE_ALERT_AUTODISMISS=1 MOLE_NATIVE_ALERT_FAKE_CLICK=1
MOLE_DIAG_DIR="$(native "$OUT")"; export MOLE_DIAG_DIR
"./$(basename "$BIN")" "$(native "$APP")" --landscape-right --device-family=ipad --no-error-popup >"$OUT/stdout.txt" 2>&1 &
PID=$!

alive() { kill -0 "$PID" 2>/dev/null; }
pid() { if alive; then echo "$PID"; else echo; fi >>"$OUT/pids.txt"; }   # 进程没了就记一行空
wait_log() { local n=0; until grep -q "$1" touchHLE_log.txt 2>/dev/null; do alive && [ $n -lt "$2" ] || return 1; sleep 1; n=$((n + 1)); done; }
tap() { echo "fdrag $1 $2 $1 $2 0" >mole_input.tmp && mv -f mole_input.tmp mole_input; }
shot() {
  [ -s "$OUT/mole_frame.ppm" ] || { echo "$1:还没有画面"; return; }
  "$PY" -c 'import sys; from PIL import Image; Image.open(sys.argv[1]).transpose(Image.FLIP_TOP_BOTTOM).save(sys.argv[2])' "$OUT/mole_frame.ppm" "$OUT/$1.png"
}
cpu() {   # 用掉的处理器时间,百分之一秒:Linux 只算主线程(软件渲染另有线程),Mac 算整个进程,Windows 没有
  if [ -r "/proc/$PID/task/$PID/stat" ]; then awk '{print $14 + $15}' "/proc/$PID/task/$PID/stat"
  elif [ "$(uname)" = Darwin ]; then ps -o cputime= -p "$PID" | awk -F'[:.]' '{ if (NF == 4) print ($1 * 3600 + $2 * 60 + $3) * 100 + $4; else print ($1 * 60 + $2) * 100 + $3 }'; fi
}

wait_log 'App wants to set mixer output sample rate' 240; sleep 8; pid; shot 1_title
tap 0.5 0.612; sleep 25; pid; shot 2_enter
for _ in $(seq 1 60); do tap 0.5 0.78; sleep 0.8; done; pid; shot 3_story
BEFORE="$(cpu)"; sleep "$IDLE"; pid; shot 4_idle
[ -n "$BEFORE" ] && echo "静置 $IDLE 秒,用掉处理器 $(($(cpu) - BEFORE)) 厘秒"
kill "$PID" 2>/dev/null; sleep 1; kill -9 "$PID" 2>/dev/null
cp touchHLE_log.txt "$OUT/" 2>/dev/null; rm -f "$OUT/mole_frame.ppm"
"$PY" "$HERE/mw-smoke-judge.py" desktop "$OUT" && exit 0
echo "---- 游戏日志最后 60 行"; tail -60 "$OUT/touchHLE_log.txt" 2>/dev/null | cut -c1-300
echo "---- 标准输出最后 20 行"; tail -20 "$OUT/stdout.txt" | cut -c1-300
exit 1
