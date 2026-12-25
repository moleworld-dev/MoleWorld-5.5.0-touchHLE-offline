#!/usr/bin/env python3
"""启动冒烟判定。用法:mw-smoke-judge.py android|ios|desktop <输出目录>
android:logcat.txt 必有、touchHLE_log.txt 可选、pids.txt(每行一个阶段的进程号)、canvas.txt(每行「截图名 当时的画布」)、*.png
ios、desktop:touchHLE_log.txt、pids.txt、*.png
任何坏特征、缺里程碑、进程号变过、截图全黑或画面缩在一角 → 退出码 1。"""
import glob, os, re, sys
PKG = r"(?:org\.touchhle\S*|roid\.unofficial|SDLActivity|SDLThread)"
BAD = [("JNI 误用", r"JNI DETECTED ERROR"), ("宿主崩溃", r"Fatal signal \d+.*" + PKG), ("Rust 恐慌", r"Rust panic|panicked at"),
       ("Java 崩溃", r"FATAL EXCEPTION[^\n]*(?:\n[^\n]*){0,2}" + PKG), ("栈溢出误判", r"java\.lang\.StackOverflowError"),
       ("系统报告进程死亡", r"Process org\.touchhle\S* .*has died"), ("无响应", r"ANR in org\.touchhle"), ("游戏自己退出", r"App called exit\(\)")]
NEED = [("启动画面已显示", "splash displayed"), ("主程序加载完成", "主程序 Mach-O 加载完成"),
        ("标题音乐引擎已初始化", "App wants to set mixer output sample rate")]
NEED_VILLAGE = [("进村庄", "进村成就补判"), ("自动存档", "离线定时落盘")]   # 安卓和桌面的脚本会点进游戏,iOS 那份只到标题
DRIVER = r"libGLESv1_enc|libOpenglCodecCommon"

def judge_text(text, need):
    bad = []
    for name, pat in BAD:
        m = re.search(pat, text)
        if m:
            line = text[text.rfind("\n", 0, m.start()) + 1:].split("\n", 1)[0]
            bad.append(f"{name}:{line.strip()[:200]}")
    return bad, [n for n, key in need if key not in text]

def judge_frame(path, canvas):
    try:
        from PIL import Image
    except ImportError:
        print("  (没装 Pillow,跳过截图检查:%s)" % os.path.basename(path))
        return ""
    im = Image.open(path).convert("L")
    small = im.resize((max(1, im.width // 4), max(1, im.height // 4)), Image.BOX)
    w, h = small.size
    px = small.load()
    cols = [x for x in range(w) if sum(px[x, y] > 12 for y in range(h)) > 0.05 * h]
    rows = [y for y in range(h) if sum(px[x, y] > 12 for x in range(w)) > 0.05 * w]
    if not cols or not rows:
        return "整屏全黑"
    if canvas and canvas != im.size:   # 系统只给了屏幕的一部分:画面要正好填满这一部分
        cw, ch = canvas
        pw, ph = (cols[-1] + 1 - cols[0]) * 4, (rows[-1] + 1 - rows[0]) * 4
        return "" if abs(pw - cw) <= 0.03 * cw and abs(ph - ch) <= 0.03 * ch else f"画布 {cw}x{ch},画出来却是 {pw}x{ph}"
    left, right = cols[0] / w, 1 - (cols[-1] + 1) / w
    top, bottom = rows[0] / h, 1 - (rows[-1] + 1) / h
    if abs(left - right) > 0.02 or abs(top - bottom) > 0.02:
        return "画面缩在一角:左 %.1f%% 右 %.1f%% 上 %.1f%% 下 %.1f%% 是黑的" % (left * 100, right * 100, top * 100, bottom * 100)
    return ""

def main(kind, out):
    read = lambda n: open(os.path.join(out, n), encoding="utf-8", errors="replace").read() if os.path.exists(os.path.join(out, n)) else ""
    fails, text = [], ""
    # 每次启动一组:logcat.txt/touchHLE_log.txt/pids.txt,冷启动再来一组用 _cold 后缀
    for suffix in ["", "_cold"]:
        pids = [p.strip() for p in read(f"pids{suffix}.txt").split("\n")[:-1]]
        if suffix and not pids:
            continue
        part = read(f"logcat{suffix}.txt") + "\n" + read(f"touchHLE_log{suffix}.txt")
        text += part
        bad, miss = judge_text(part, NEED if kind == "ios" else NEED + NEED_VILLAGE)
        fails += bad + ["没走到:" + m + suffix for m in miss]
        if part.count("模拟器线程挂起") > part.count("结束挂起"):
            emulator = "vulkan.ranchu.so (gfxstream_vk_WaitForFences" in read("hang_stack.txt")
            note = ";栈停在模拟器自带的 Vulkan 驱动里,不是游戏的问题,重跑即可" if emulator else ""
            fails.append("切到后台以后没恢复(界面线程或游戏线程停住了),看 hang_stack.txt" + suffix + note)
        if not pids or "" in pids or len(set(pids)) != 1:
            fails.append("进程中途没了或重启过,各阶段进程号:" + str(pids))
    shots = sorted(glob.glob(os.path.join(out, "*.png")))
    if not shots:
        fails.append("一张截图都没有")
    canvas = {n: tuple(map(int, wh.split("x"))) for n, _, wh in (l.partition(" ") for l in read("canvas.txt").split("\n")) if wh}
    for png in shots:
        why = judge_frame(png, canvas.get(os.path.basename(png)))
        if why:
            fails.append(os.path.basename(png) + " " + why)
    if kind == "android" and re.search(DRIVER, "\n".join(l for l in text.split("\n") if "DEBUG" in l or "#0" in l)):
        fails.append("注意:崩在模拟器自带的 GLES1 驱动里,不是游戏问题;检查 ro.hardware.egl 是不是 angle")
    print("通过" if not fails else "不通过")
    for f in fails:
        print("  -", f)
    return 1 if fails else 0

if __name__ == "__main__":
    sys.exit(main(sys.argv[1], sys.argv[2]))
