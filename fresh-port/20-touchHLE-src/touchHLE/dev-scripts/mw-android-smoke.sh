#!/bin/bash
# 安卓启动冒烟:全新安装 → 启动 → 点掉首启提示框 → 等到标题音乐引擎初始化 → 再盯 30 秒 → 点「进入游戏」、点过开场剧情
#   → 切后台回前台 → 判定。
# 用法:mw-android-smoke.sh <apk> <输出目录> [模拟器序列号] [附加步骤脚本,如同目录的 mw-android-fold.sh]
set -uo pipefail
APK="$1"; OUT="$2"; SER="${3:-emulator-5580}"
case "$SER" in emulator-*) ;; *) echo "只允许模拟器(本脚本会卸载游戏、清掉存档),拒绝 $SER"; exit 2 ;; esac
ADB="${ANDROID_HOME:-$HOME/Library/Android/sdk}/platform-tools/adb"
a() { "$ADB" -s "$SER" "$@"; }
PKG=org.touchhle.android.unofficial
HERE="$(cd "$(dirname "$0")" && pwd)"
[ -e "$OUT" ] && { echo "输出目录已存在,换一个:$OUT"; exit 2; }; mkdir -p "$OUT"
# 模拟器自己退出后,adb shell 会马上报错,adb logcat 却一直等设备、不返回:取日志前先探一下,免得干等到整个任务超时。
live() { local e; e=$(a shell true 2>&1) || { echo "模拟器掉线,这一台没跑完($e)。先重跑;再掉就要查原因"; exit 4; }; }
grab() { live; a logcat -d -v threadtime > "$OUT/logcat.txt" 2>/dev/null; }
native_alert_open() {   # 弹出次数多于点掉次数 = 还有系统弹窗挂着
  [ "$(grep -cE '\[弹框\] 系统原生弹窗 0x[0-9a-f]+:' "$1")" -gt "$(grep -cE '\[弹框\] 系统原生弹窗 0x[0-9a-f]+ 玩家点了' "$1")" ]
}
pid() { local p; p=$(a shell pidof "$PKG" | tr -d '\r'); echo "$p" >> "$OUT/pids.txt"; }   # 进程没了就记一行空
# 截一张图,并记下游戏当时的画布:竖着的大屏上系统会给横屏游戏加黑边,判定时按画布比,不按整屏比。
shot() {
  live; pid; a exec-out screencap -p > "$OUT/$1.png"
  echo "$1.png $(a logcat -d -s SDL/APP | grep -oE '画布尺寸变化 [0-9]+x[0-9]+' | tail -1 | sed 's/.* //')" >> "$OUT/canvas.txt"
}
# 把游戏拉回最前,等它真的恢复了再往下走。乱点会点开别的应用、划到桌面;模拟器忙的时候切换动画要放好几秒。
# 半分钟还停在挂起:把线程停在哪一句记下来,判定时要看。
top_app() { a shell dumpsys activity activities | tr -d '\r' | sed -nE 's/.*[rR]esumedActivity[:=] *ActivityRecord\{[^ ]+ u[0-9]+ ([^/ ]+)\/.*/\1/p' | head -1; }
suspended() { grab; [ "$(grep -c '模拟器线程挂起' "$OUT/logcat.txt")" -gt "$(grep -c '结束挂起' "$OUT/logcat.txt")" ]; }
bring_back() {
  local p
  for _ in $(seq 1 10); do
    p=$(top_app); [ "$p" = "$PKG" ] && break
    case "$p" in ''|*launcher*|*systemui*) ;; *) echo "前面盖着 $p,关掉它"; a shell am force-stop "$p" ;; esac
    a shell am start -n "$PKG/org.touchhle.android.MainActivity" >/dev/null; sleep 3
  done
  for _ in $(seq 1 15); do suspended || return 0; sleep 2; done
  a shell "su 0 debuggerd -b \$(pidof $PKG)" > "$OUT/hang_stack.txt" 2>&1
}

a wait-for-device
for _ in $(seq 1 100); do [ "$(a shell getprop sys.boot_completed | tr -d '\r')" = 1 ] && break; sleep 3; done
echo "系统 $(a shell getprop ro.build.version.sdk | tr -d '\r'),来宾图形驱动 $(a shell getprop ro.hardware.egl | tr -d '\r')(应为 angle)"
a shell svc power stayon true; a shell wm dismiss-keyguard
a shell settings put secure immersive_mode_confirmations confirmed
a shell settings put global hide_error_dialogs 1   # 构建机上系统桌面偶尔自己卡住,弹出来会挡住游戏
a shell setprop debug.wm.disable_deprecated_target_sdk_dialog 1   # 乱点点开系统自带的旧应用时,别弹「为旧版安卓开发」盖住游戏
a uninstall "$PKG" >/dev/null 2>&1
a install -g "$APK" || exit 3
a shell pm grant "$PKG" android.permission.POST_NOTIFICATIONS   # 不先授权,系统权限框会抢走焦点,游戏线程起不来
a logcat -G 16M; a logcat -c
a shell am start -W -n "$PKG/org.touchhle.android.MainActivity" | grep -E "Status|TotalTime"

# 全新安装首启会先弹「免费游戏」提示框,不点掉游戏线程就一直等着:
#   v1.0.1 起是系统 AlertDialog,「确定」绑在 ESC 键上(SDLActivity.messageboxCreateAndShow);
#   v0.0.9 及以前是自绘覆盖层,「确定」在横向 50%、纵向 55%。
read -r W H < <(a shell wm size | tr -d '\r' | sed -nE 's/.*: ([0-9]+)x([0-9]+).*/\1 \2/p' | tail -1)
[ "$W" -lt "$H" ] && { T=$W; W=$H; H=$T; }
X=$((W / 2)); Y=$((H * 55 / 100))
for _ in $(seq 1 120); do
  sleep 2; grab
  grep -qE 'JNI DETECTED ERROR|Fatal signal [0-9]+.*(SDLActivity|SDLThread|unofficial)|Rust panic' "$OUT/logcat.txt" && break
  grep -q 'App wants to set mixer output sample rate' "$OUT/logcat.txt" && break
  if native_alert_open "$OUT/logcat.txt"; then a shell input keyevent KEYCODE_ESCAPE
  elif grep -q '\[弹框\] 已显示' "$OUT/logcat.txt"; then a shell input swipe "$X" "$Y" "$X" "$Y" 120; fi
done
pid; sleep 30
shot 1_title
grab; native_alert_open "$OUT/logcat.txt" && { a shell input keyevent KEYCODE_ESCAPE; sleep 2; }   # 断网提示框
tap() { a shell input swipe $((W * $1 / 100)) $((H * $2 / 100)) $((W * $1 / 100)) $((H * $2 / 100)) 120; }   # 按一下,横竖都按百分比
tap 50 61; sleep 25
shot 2_enter
for _ in $(seq 1 40); do tap 50 78; sleep 1; done
shot 3_story
a shell input keyevent KEYCODE_HOME; sleep 6
a shell am start -n "$PKG/org.touchhle.android.MainActivity" >/dev/null; sleep 10; bring_back
shot 4_resume
# shellcheck disable=SC1090
[ -n "${4:-}" ] && . "$4"
grab
a pull "/sdcard/Android/data/$PKG/files/touchHLE_log.txt" "$OUT/" >/dev/null 2>&1
a shell dumpsys activity exit-info "$PKG" > "$OUT/exit_info.txt" 2>&1
python3 "$HERE/mw-smoke-judge.py" android "$OUT"
