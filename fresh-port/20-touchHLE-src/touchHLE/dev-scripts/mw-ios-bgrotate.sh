#!/bin/bash
# iOS 模拟器切后台 / 回前台 / 旋转检查。先用 mw-ios-sim.sh 装好 App。
# 用法:mw-ios-bgrotate.sh <模拟器 UDID> <输出目录>(不要写 booted:同时开着几台时会选错)
set -uo pipefail
U="$1"; OUT="$2"; BID=org.touchhle.moleworldhd
HERE="$(cd "$(dirname "$0")" && pwd)"
[ -e "$OUT" ] && { echo "输出目录已存在,换一个:$OUT"; exit 2; }; mkdir -p "$OUT"
export SIMCTL_CHILD_MOLE_NATIVE_ALERT_FAKE_CLICK=1   # 现成的测试开关:首启提示框不真弹,按点了「确定」走
S=""   # 冷启动那一组的文件名后缀
go() { xcrun simctl launch "$U" "$BID" | awk '{print $NF}' >> "$OUT/pids$S.txt"; }   # 已在运行时只回前台,进程号不变
keeplog() {
  local d; d=$(xcrun simctl get_app_container "$U" "$BID" data)
  cp "$d/Documents/touchHLE_log.txt" "$OUT/touchHLE_log$S.txt"
}
away() { xcrun simctl launch "$U" com.apple.Preferences >/dev/null; sleep "${1:-4}"; }
turn() { xcrun devicectl device orientation set --device "$U" "$1" >/dev/null; sleep 3; }
shot() {
  sleep "${2:-5}"; xcrun simctl io "$U" screenshot "$OUT/$1.png" >/dev/null 2>&1 && return
  xcrun simctl io "$U" screenshot --display="$(lit)" "$OUT/$1.png" >/dev/null 2>&1   # 折叠屏有两块屏,要指明才截得到
}
lit() { xcrun devicectl device info displays --device "$U" 2>/dev/null | awk '/^▿/ {id = $2 + 0} /backlight is on/ && id {print id; exit}'; }   # 亮着的那块屏的编号

xcrun simctl terminate "$U" "$BID" 2>/dev/null
turn landscapeLeft;  go; shot 01_横屏启动 25
away; go;                 shot 02_横屏切后台回来
turn landscapeRight;      shot 03_翻到另一侧横屏
turn portrait;            shot 04_竖拿
away; go;                 shot 05_竖拿时切后台回来
turn landscapeLeft;       shot 06_转回横屏
away 2; turn portrait; turn landscapeLeft; go; shot 07_后台里转过再回来
keeplog
xcrun simctl terminate "$U" "$BID"; S=_cold; turn portrait; go; shot 08_竖拿冷启动 25
turn landscapeLeft;       shot 09_冷启动后转横屏
go; keeplog
grep -h "画布尺寸变化" "$OUT"/touchHLE_log*.txt
python3 "$HERE/mw-smoke-judge.py" ios "$OUT"
