#!/bin/bash
# 安卓各种屏幕变化:折叠屏、三折叠、平板、方屏、横屏翻转、锁屏、字号、深色、分屏,最后随机乱点。
# 不单独运行,由 mw-android-smoke.sh 的第 4 个参数引入,用它的 a()、shot()、bring_back()、$OUT、$PKG。
step() { sleep "${2:-9}"; shot "$1"; }
size() { a shell wm size "$1"; step "$2"; }
size 1968x2184 50_折叠内屏; size 1080x2520 51_折叠外屏; size 2232x3184 52_三折叠全开; size 2048x2232 53_三折叠两屏
size 980x980 54_方形外屏; size 1600x2560 55_平板; size 1536x2048 56_四比三; size reset 57_还原
for r in 1 3 0; do a shell cmd window user-rotation lock $r; step "58_转向$r" 6; done; a shell cmd window user-rotation free
a shell input keyevent KEYCODE_SLEEP; sleep 4; a shell input keyevent KEYCODE_WAKEUP; a shell wm dismiss-keyguard; step 60_锁屏回来
a shell settings put system font_scale 1.3; step 61_大字号 6; a shell settings put system font_scale 1.0
a shell cmd uimode night yes; step 62_深色 6; a shell cmd uimode night no
a shell wm density 320; step 63_显示大小 6; a shell wm density reset; sleep 4
TASK=$(a shell am stack list | tr -d '\r' | sed -nE "s/.*taskId=([0-9]+): $(echo "$PKG" | sed 's/\./\\./g').*/\1/p" | head -1)
echo "任务号 $TASK"; a shell wm shell splitscreen moveToSideStage "$TASK" 1; step 64_分屏; a shell wm shell splitscreen exitSplitScreen "$TASK"
a shell am start -n "$PKG/org.touchhle.android.MainActivity" >/dev/null; step 65_退出分屏
a shell am send-trim-memory "$PKG" RUNNING_CRITICAL; sleep 2
a shell am task lock "$TASK"; sleep 3   # 固定在前台:乱点全落在游戏里,不会点开别的应用
a shell monkey -p "$PKG" --throttle 120 --pct-touch 60 --pct-motion 30 --pct-pinchzoom 10 -s 7 -v 1500 2>&1 | grep -E "finished|Dropped|CRASH|ANR|abort"
a shell am task lock stop; sleep 2; bring_back
step 70_乱点之后 4
