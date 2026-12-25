/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! MoleWorld offline port: lightweight on-disk diagnostic logger.
//!
//! GUI verification is blocked — the emulator window lives on its own macOS
//! Space and cannot be screenshotted — so instead of watching the screen we
//! record key runtime signals to a file the developer can read after a normal
//! play session. This turns "I can't see the screen" into a file-based
//! feedback loop.
//!
//! Two signals are recorded by callers in `objc::messages`:
//!  * `log_unique(class, selector)` — every Objective-C selector that silently
//!    no-ops (the "does not respond" compatibility shim). De-duplicated, so the
//!    file stays a compact list of every method that returned nil instead of
//!    running. This is the #1 suspect for both invisible buildings (a sprite
//!    setup call no-ops) and the broken leveling chain (an addXp sub-call
//!    no-ops).
//!  * `log_line(line)` — an unconditional line, used to trace the
//!    experience/leveling chain (addXp:/checkUpgrade/...) with its argument.
//!
//! Output goes to `/tmp/mole_diag.log`, truncated once per emulator run.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
// [扫描修 2026-09-15] AtomicU32 只剩桌面帧转储计数器在用,iOS 上不导入,免得出现未使用告警。
// [合并注 2026-09-24] iOS 上还有真机取景器 ios_shot 在用(见下),所以两个平台都要导入。
use std::sync::atomic::AtomicU32;
use std::sync::{Mutex, OnceLock};

const DIAG_NAME: &str = "mole_diag.log";

/// [2026-12-24 第二十轮] 诊断日志、截帧、旧命令文件所在的目录:默认 /tmp;设了 `MOLE_DIAG_DIR` 就用它,
/// 这样能同时跑两局测试而互不抢命令、互不覆盖截图。每进程只查一次环境变量。
fn diag_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        std::env::var_os("MOLE_DIAG_DIR").map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
    })
}

/// Truncate the log exactly once per process, the first time anything is logged.
static TRUNCATED: AtomicBool = AtomicBool::new(false);
/// De-dup set for `log_unique`. `Mutex::new(None)` is const; the set is created
/// lazily on first use so no non-const initializer is needed for the static.
static SEEN: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// 诊断脚手架(截帧 + 注点 + NO-OP 选择器记录)是给无头 macOS 验证流程用的
/// **开发者工具**,默认【关闭】,仅当设置环境变量 `MOLE_DIAG` 时启用。原因:
///   (1) Windows 没有 `/tmp` 目录,截帧的 `File::create("/tmp/...").unwrap()`
///       会在首帧直接 panic(实测 ea5c0f3 在 RTX 5090 上崩于 debug.rs:16);
///   (2) 对正式游戏而言,每 30 帧一次 glReadPixels + 每次 runloop 读 /tmp 文件
///       是纯开销,还会乱写文件。
/// 验证脚本(launch_game.sh)设 `MOLE_DIAG=1` 即可照常截帧。每进程只查一次环境变量。
fn diag_enabled() -> bool {
    static STATE: AtomicU8 = AtomicU8::new(0); // 0=未知, 1=关, 2=开
    match STATE.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            // NB: do NOT force-enable on iOS — maybe_dump_frame's glReadPixels,
            // on the device's tile-based deferred GPU, resolves+discards the
            // renderbuffer that presentRenderbuffer then presents, blanking the
            // on-screen frame (the dump file still reads the image, which made
            // this maddening to diagnose). Env-var-gated only.
            let on = std::env::var_os("MOLE_DIAG").is_some();
            STATE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
    }
}

/// [2026-09-16] A1-04 无头注入通道(next_inject 读命令文件)的开关:设置了 `MOLE_DEV` 且值不是 "0"
/// (与 MOLE_HUD 同一口径),或者设置了 `MOLE_DIAG`。
/// 根因:原来 next_inject 只看 diag_enabled(),脚本想发一条命令就得开 MOLE_DIAG,连带打开每 30 帧 glReadPixels
/// 截帧和 NO-OP 选择子记录,测试环境与正式环境不一致。MOLE_DEV 只打开注入通道(含文本开发命令),
/// 不截帧、不写 /tmp/mole_diag.log。MOLE_DIAG 仍按 diag_enabled() 的口径(设了就开),老脚本行为不变。
/// 两个都没设时与原来一样,每轮只读一次原子量,不碰文件;环境变量每进程只查一次。
fn dev_input_enabled() -> bool {
    static STATE: AtomicU8 = AtomicU8::new(0); // 0=未知, 1=关, 2=开
    match STATE.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let dev = std::env::var("MOLE_DEV").map(|v| v != "0").unwrap_or(false);
            let on = dev || diag_enabled();
            STATE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
    }
}

fn ensure_fresh() {
    if !TRUNCATED.swap(true, Ordering::SeqCst) {
        let _ = std::fs::write(diag_dir().join(DIAG_NAME), b"=== mole_diag (fresh run) ===\n");
    }
}

fn append(line: &str) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(diag_dir().join(DIAG_NAME)) {
        let _ = writeln!(f, "{}", line);
    }
}

/// Append a line unconditionally (used for the exp/leveling trace).
pub fn log_line(line: &str) {
    if !diag_enabled() {
        return;
    }
    ensure_fresh();
    append(line);
}

/// Append a `class::selector` pair the first time it is seen, so the file
/// becomes a compact unique list of every method that silently no-ops.
pub fn log_unique(class: &str, selector: &str) {
    if !diag_enabled() {
        return;
    }
    ensure_fresh();
    let key = format!("{}::{}", class, selector);
    let mut guard = match SEEN.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    let set = guard.get_or_insert_with(HashSet::new);
    if set.insert(key.clone()) {
        drop(guard);
        append(&format!("NO-OP  {}", key));
    }
}

// ===========================================================================
// Autonomous "eyes + hands": let the developer drive and observe the game even
// though the emulator window lives on its own macOS Space and can't be
// screenshotted or clicked by the host.
//   * maybe_dump_frame() snapshots the presented frame to /tmp/mole_frame.ppm.
//   * next_inject() feeds synthetic taps from /tmp/mole_input ("tap <x> <y>").
// [2026-09-16] A1-04 注入通道改由 dev_input_enabled()(MOLE_DEV 或 MOLE_DIAG)门控,命令文件首选
// 用户数据目录下的 mole_input、兼容 /tmp/mole_input;除触摸外还能发文本开发命令(见 next_inject)。
// 截帧仍只看 MOLE_DIAG。
// ===========================================================================

#[cfg(not(target_os = "ios"))]
const FRAME_NAME: &str = "mole_frame.ppm";

/// [2026-09-16] A1-04 命令文件名。原来硬编码 `/tmp/mole_input`:Windows、Android、iOS 没有可写的 /tmp,
/// 这些平台上没法用脚本驱动做回归。现在首选 paths::user_data_base_path() 下的同名文件(桌面是工作目录,
/// macOS .app 是 SDL pref_path,Android 是外部存储,iOS 是 App 的 Documents),再兼容读旧路径,老脚本不用改。
/// 写入方约定不变:先写临时文件、再 rename 成这个名字;读到就删。
/// [2026-11-07] 注入 fwheel 登记的光标位置(归一化),窗口层合成滚轮捏合时取走一次。
static WHEEL_CURSOR_OVERRIDE: std::sync::Mutex<Option<(f32, f32)>> = std::sync::Mutex::new(None);

pub fn take_wheel_cursor_override() -> Option<(f32, f32)> {
    WHEEL_CURSOR_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()).take()
}

const INPUT_NAME: &str = "mole_input";

/// [2026-09-16] A1-04 命令文件候选路径,按顺序尝试。只算一次并缓存:user_data_base_path() 在 macOS .app 下
/// 每次都调 SDL pref_path、在 iOS 下每次都 create_dir_all,而注入轮询每轮 run loop 都会走到这里。
fn input_paths() -> &'static [PathBuf; 2] {
    static PATHS: OnceLock<[PathBuf; 2]> = OnceLock::new();
    PATHS.get_or_init(|| {
        [
            crate::paths::user_data_base_path().join(INPUT_NAME),
            diag_dir().join(INPUT_NAME),
        ]
    })
}

/// [2026-09-16] A1-04 取走一个命令文件的内容:按 input_paths() 顺序,读到就删掉该文件并返回。
/// 按字节读再宽松解码 UTF-8:原来 read_to_string 遇到非 UTF-8 内容会报错且不删文件,之后每轮都重读一遍。
/// [2026-09-16] 复审修:删不掉的命令文件不执行。原来 `let _ = remove_file` 忽略失败,文件留在原处,
/// 下一轮 run loop 又读到同一条命令:tap 只是反复点,但 give / quest / time 会每帧重复发物品、改任务、快进,
/// 直接把存档打坏(Android 外部存储、iOS Documents 权限异常或文件被占用时会遇到)。
/// 现在只有删成功(或已被别人删掉,NotFound)才返回内容;删不掉就跳过这个文件并只打一次日志,避免刷屏。
fn take_input_file() -> Option<String> {
    static REMOVE_FAIL_LOGGED: AtomicBool = AtomicBool::new(false);
    for path in input_paths() {
        if let Ok(bytes) = std::fs::read(path) {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    if !REMOVE_FAIL_LOGGED.swap(true, Ordering::Relaxed) {
                        log!(
                            "[DEVCMD] 命令文件 {} 删不掉({}),为防止每帧重复执行已忽略其内容",
                            path.display(),
                            e
                        );
                    }
                    continue;
                }
            }
            return Some(String::from_utf8_lossy(&bytes).into_owned());
        }
    }
    None
}

#[cfg(not(target_os = "ios"))]
static FRAME_COUNTER: AtomicU32 = AtomicU32::new(0);

/// Snapshot the just-presented window framebuffer to disk every ~30 frames, so
/// the developer can `Read` it as an image and see the game. Cheap enough at
/// ~1-2 dumps/sec; glReadPixels is the only real cost.
///
/// [扫描修 2026-09-15] 删了两段临时代码,勿复活:
///  - iOS 分支:每帧无节流全屏 glReadPixels + 约 3MB 分配,写 Documents/mole_frame.ppm。在真机
///    TBDR GPU 上会 resolve+discard 掉要呈现的 renderbuffer,是真机黑屏元凶之一;而且
///    debug::write_ppm 遇到不可写路径直接 unwrap panic。iOS 上本函数不再做 MOLE_DIAG 周期截帧。
///    [合并注 2026-09-24] iOS 上只保留 iOS 分支 8bc7046 的「真机取景器」ios_shot:文件触发
///    (Documents/mole_shot_now),空闲时每 60 帧一次 metadata 探测,不放触发文件就永不 glReadPixels。
///  - MOLE_FRAMESEQ 逐帧序列转储(/tmp/moleframes/NNN.ppm + SEQ_COUNTER):拖动闪烁排查用的,
///    已经闭环,仓库里没有脚本再用它。
/// 桌面行为与改动前完全一致:MOLE_DIAG=1 时每 30 帧转储一次到 /tmp/mole_frame.ppm
/// (主控无头测试依赖这一点),判断顺序也没变。
pub fn maybe_dump_frame(gles: &mut dyn crate::gles::GLES, viewport: (u32, u32, u32, u32)) {
    #[cfg(target_os = "ios")]
    {
        let (x, y, w, h) = viewport;
        if w == 0 || h == 0 {
            return;
        }
        ios_shot(gles, x, y, w, h);
    }
    #[cfg(not(target_os = "ios"))]
    {
        if !diag_enabled() {
            return;
        }
        let (x, y, w, h) = viewport;
        if w == 0 || h == 0 {
            return;
        }
        let n = FRAME_COUNTER.fetch_add(1, Ordering::Relaxed);
        if n % 30 != 0 {
            return;
        }
        let path = diag_dir().join(FRAME_NAME);
        crate::debug::dump_framebuffer(&path.to_string_lossy(), x, y, w, h, gles);
    }
}

/// [MoleWorld iOS · 真机取景器] 真机既没有环境变量(开不了 MOLE_DIAG),系统截屏又要另装一个签名
/// agent。改成**文件触发**(和 mole_profile_now 剖析器同一套路):容器 `Documents/` 里放一个
/// `mole_shot_now`(内容任意)→ 开发者立刻拿到接下来 8 帧的画面。
///
/// 触发后每 15 帧转储一张 `mole_shot_NN.ppm` 到 Documents(devicectl 可拉),拍满 8 张自动停。
/// **启动前就把触发文件放好,第 0 帧正是 splash**,所以启动画面也能拍到。
/// 空闲开销:每 60 帧一次文件 metadata 探测;拍摄时每张一次 glReadPixels——★在设备的 TBDR GPU 上
/// 这会 resolve+discard 掉随后要 present 的 renderbuffer,被拍的那一帧屏幕上会闪一下黑,
/// **文件里的内容是对的**(见 diag_enabled 里的同款告诫)。诊断用途可以接受。
#[cfg(target_os = "ios")]
fn ios_shot(gles: &mut dyn crate::gles::GLES, x: u32, y: u32, w: u32, h: u32) {
    static LEFT: AtomicU32 = AtomicU32::new(0);
    static SEQ: AtomicU32 = AtomicU32::new(0);
    static POLL: AtomicU32 = AtomicU32::new(0);
    let n = POLL.fetch_add(1, Ordering::Relaxed);
    if LEFT.load(Ordering::Relaxed) == 0 {
        if n % 60 != 0 {
            return;
        }
        let trig = crate::paths::user_data_base_path().join("mole_shot_now");
        if !trig.exists() {
            return;
        }
        let _ = std::fs::remove_file(&trig);
        SEQ.store(0, Ordering::Relaxed);
        LEFT.store(8, Ordering::Relaxed);
        log!("[SHOT] 收到取景请求:接下来 8 帧转储到 Documents/mole_shot_NN.ppm");
    } else if n % 15 != 0 {
        return;
    }
    let k = SEQ.fetch_add(1, Ordering::Relaxed);
    LEFT.fetch_sub(1, Ordering::Relaxed);
    let path = crate::paths::user_data_base_path().join(format!("mole_shot_{k:02}.ppm"));
    crate::debug::dump_framebuffer(&path.to_string_lossy(), x, y, w, h, gles);
    log!("[SHOT] #{} {}x{} @({},{}) → {}", k, w, h, x, y, path.display());
}

/// 直接上屏的画面上又叠了小浮层:刚才那次 [maybe_dump_frame] 要是存了图,重存一份带浮层的。
pub fn dump_frame_again(gles: &mut dyn crate::gles::GLES, viewport: (u32, u32, u32, u32)) {
    #[cfg(target_os = "ios")]
    {
        let _ = (gles, viewport);
    }
    #[cfg(not(target_os = "ios"))]
    {
        let (x, y, w, h) = viewport;
        if diag_enabled() && w != 0 && h != 0 && FRAME_COUNTER.load(Ordering::Relaxed) % 30 == 1 {
            let path = diag_dir().join(FRAME_NAME);
            crate::debug::dump_framebuffer(&path.to_string_lossy(), x, y, w, h, gles);
        }
    }
}

/// One synthetic touch step. Down and Up are returned on consecutive calls so a
/// tap spans two runloop iterations, which cocos2d buttons expect.
/// [2026-09-16] A1-04 加了带 String 的 Dev 变体,去掉 Copy(只有本文件和 frameworks/uikit.rs 按值使用)。
#[derive(Clone)]
pub enum Inject {
    Down(f32, f32),
    /// A touch-move step (for synthesising a drag/pan gesture).
    Move(f32, f32),
    Up(f32, f32),
    /// [2026-10-05] `pinch` 两指捏合的一步:phase 0 按下 / 1 移动 / 2 抬起,a、b 是两根手指的游戏坐标。
    /// 两根手指用 FingerId::Touch(1001/1002),与真机手指经窗口换算后走同一条触摸分发路径(含系统弹框、UI43 换算)。
    Pinch(u8, (f32, f32), (f32, f32)),
    /// Toggle the debug menu (same as pressing T) — lets the harness drive the
    /// menu without synthesising a keyboard event.
    Menu,
    /// [补完 2026-09-15] `suspend <秒数>`:走与安卓切后台完全相同的 失活→挂起→激活 流程
    /// (frameworks/uikit.rs → ui_application::suspend_app),只是挂起的结束条件换成计时到点,
    /// 用来在桌面上无头验证 guest 侧的切后台流程。
    /// [2026-12-24] `suspend <秒数> <宽> <高>`:进后台的同时把测试画布改成这个大小,模拟切后台、锁屏时开合。
    Suspend(f32, Option<(u32, u32)>),
    /// [2026-09-16] A1-04 文本开发命令(dev / quest / time / give / island / workers / 带页名的 menu,以及认不出的命令):
    /// 整行原样交给 frameworks/uikit.rs,在菜单点击同一上下文里调 mole_dev::run_text_command,
    /// 结果写一行 `[DEVCMD] ok|err`,脚本 grep 这一行判断成败,不再按菜单格子坐标点。
    Dev(String),
}

const FINGER_DOWN: u32 = sdl2::sys::SDL_EventType::SDL_FINGERDOWN as u32;
const FINGER_MOTION: u32 = sdl2::sys::SDL_EventType::SDL_FINGERMOTION as u32;
const FINGER_UP: u32 = sdl2::sys::SDL_EventType::SDL_FINGERUP as u32;

/// [2026-10-05 第九轮] fdrag/fpinch 用:把 (事件类型, 手指号, 归一化 x, 归一化 y) 序列推进 SDL 事件队列。
/// 注意 SDL_PushEvent 会把时间戳改写成推送时刻的 SDL_GetTicks()(毫秒),所以时间戳靠真实间隔来区分:
/// 每条之间睡 3 毫秒(下一步/下一类事件,窗口层不会把它们误当成同一帧);pair_same_ts = true 时同类、相邻两条
/// (两指同一步)紧挨着推、共用同一毫秒;为 false 时两指之间睡 2 毫秒,模拟安卓逐指上报跨毫秒。
/// rust-sdl2 的 push_event 不支持手指事件(event.rs to_ll 对 Finger* 返回 None),所以直接调 SDL_PushEvent;
/// 它是线程安全的。只在注入通道打开时可达;整串最多睡约 1 秒(240 步),只用于测试。
/// [2026-10-10 触摸 P0] edge_gap_ms > 0 时,两指相邻的按下/抬起之间改睡这么久(模拟两指先后落下、先后松开,
/// 超过窗口层同帧合并的 4ms);up_pressure 是抬起事件的压力(-1 = 系统取消,见 window.rs)。
fn push_sdl_finger_events(seq: &[(u32, i64, f32, f32)], pair_same_ts: bool, edge_gap_ms: u64, up_pressure: f32) {
    // [2026-10-11 触摸 P0] dx/dy 按同一手指上一条的坐标算(与 SDL_SendTouchMotion 一致):窗口层丢弃 dx==dy==0 的移动
    // (只有压力变化),注入的移动也要带上真实位移。
    let mut last: HashMap<i64, (f32, f32)> = HashMap::new();
    for (i, &(type_, finger, x, y)) in seq.iter().enumerate() {
        let (x, y) = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
        let (dx, dy) = match last.insert(finger, (x, y)) {
            Some((lx, ly)) if type_ != FINGER_DOWN => (x - lx, y - ly),
            _ => (0.0, 0.0),
        };
        if i > 0 {
            let pair = seq[i - 1].0 == type_ && seq[i - 1].1 != finger;
            let edge = type_ == FINGER_DOWN || type_ == FINGER_UP;
            let gap_ms = match (pair, pair_same_ts) {
                (true, _) if edge && edge_gap_ms > 0 => edge_gap_ms,
                (true, true) => 0,
                (true, false) => 2,
                (false, _) => 3,
            };
            if gap_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(gap_ms));
            }
        }
        let ev = sdl2::sys::SDL_TouchFingerEvent {
            type_,
            timestamp: 0, // SDL_PushEvent 会改写
            // 与真机设备号、SDL_MOUSE_TOUCHID(-1)都不冲突的测试设备号。
            touchId: 0x4d4f4c45,
            fingerId: finger,
            x,
            y,
            dx,
            dy,
            pressure: if type_ == FINGER_UP { up_pressure } else { 1.0 },
            windowID: 0,
        };
        let mut raw: sdl2::sys::SDL_Event = unsafe { std::mem::zeroed() };
        raw.tfinger = ev;
        let ok = unsafe { sdl2::sys::SDL_PushEvent(&mut raw) };
        if ok != 1 {
            log_line(&format!("INJECT 手指事件推送失败(SDL_PushEvent 返回 {})", ok));
        }
    }
}

static PENDING_UP: Mutex<Option<(f32, f32)>> = Mutex::new(None);
/// Queued multi-step gesture (e.g. a drag): one step returned per next_inject() call.
static INJECT_QUEUE: Mutex<std::collections::VecDeque<Inject>> =
    Mutex::new(std::collections::VecDeque::new());

/// Returns the next synthetic touch step, or None. Reads a one-line command file
/// `/tmp/mole_input`:
///   `tap <x> <y>`                      — Down then Up at (x,y)
///   `drag <x1> <y1> <x2> <y2> [steps]` — Down at (x1,y1), `steps` interpolated Moves to (x2,y2), Up
///                                        (synthesises a map pan to reproduce the drag-flashing bug)
///   `menu`                             — toggle the debug menu
///   `suspend [秒数]`                   — [补完 2026-09-15] 模拟切后台:失活→挂起 N 秒(缺省 3,钳到 0–3600)→激活,
///                                        与 Android 切后台走同一条代码路径;日志关键字「[生命周期]」
/// [2026-09-16] A1-04 文本开发命令,整行交给 mole_dev::run_text_command,日志写 `[DEVCMD] ok|err <文案>`:
///   `dev fps` / `dev grid` / `dev center` / `dev speed <倍率>` — FPS 显示 / 地图格线 / 相机回中 / 动画倍速
///   `dev trace` / `dev unlock` / `dev store` / `dev weather <类型>` — 选择子跟踪 / 解锁交互 / 建筑商店 / 天气
///   `quest main|time|vip|island <任务号>`                      — 任务跳转
///   `story <段号>`                                             — 剧情播放
///   `time <分钟>`                                              — 对象计时快进
///   `give <物品ID>`                                            — 物品放到当前地图
///   `island ff <分钟>`                                         — [2026-09-24 第四轮 K4 I4-05] 岛档计时快进(主村离线执行,
///                                                                先自动存快照,把盘上岛档的计时往回拨,下次进岛生效;岛上执行回 err)
///   `workers recalc [force] [n]`                               — [2026-09-25 第五轮遗留 WK99] 主村工人/房间重算预览(不写盘;
///                                                                n = 额外摩尔数,只在存档要改时用)
///   `workers recalc apply [force] [n]`                         — 执行重算(先自动存快照,再按原版路径写回并 saveUserInfoData)
///   `workers set <总摩尔> <房间>`                              — 测试专用:直接设值造旧版 99 档
///   `menu <页名>`                                              — 暂不支持,回 err(不带参数的 menu 照旧开关)
/// 命令文件见 input_paths():用户数据目录下的 mole_input 优先,兼容 /tmp/mole_input;只认第一条非空行。
/// 开关见 dev_input_enabled()。
/// Coordinates are guest screen points. Multi-step gestures are queued and drained one per call.
pub fn next_inject() -> Option<Inject> {
    if !dev_input_enabled() {
        return None;
    }
    // Drain a queued multi-step gesture (drag) first.
    {
        let mut q = INJECT_QUEUE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(step) = q.pop_front() {
            return Some(step);
        }
    }
    // Finish a tap already in progress.
    {
        let mut pend = match PENDING_UP.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some((x, y)) = pend.take() {
            return Some(Inject::Up(x, y));
        }
    }
    // [2026-09-16] A1-04 只取第一条非空行:文本命令要把整行交出去。原来对全文 split_whitespace,
    // 实际也只用到开头几个词,单行命令的行为不变。
    let content = take_input_file()?;
    let line = content.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut it = line.split_whitespace();
    match it.next() {
        // [2026-09-16] A1-04 只有不带参数的 menu 开关菜单;`menu <页名>` 落到最后的文本命令分支。
        Some("menu") if it.clone().next().is_none() => {
            log_line("INJECT menu toggle");
            Some(Inject::Menu)
        }
        Some("tap") => {
            let x: f32 = it.next()?.parse().ok()?;
            let y: f32 = it.next()?.parse().ok()?;
            let mut pend = match PENDING_UP.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            *pend = Some((x, y));
            log_line(&format!("INJECT tap {} {}", x, y));
            Some(Inject::Down(x, y))
        }
        Some("drag") => {
            let x1: f32 = it.next()?.parse().ok()?;
            let y1: f32 = it.next()?.parse().ok()?;
            let x2: f32 = it.next()?.parse().ok()?;
            let y2: f32 = it.next()?.parse().ok()?;
            let steps: u32 = it
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(24)
                .clamp(2, 240);
            let mut q = INJECT_QUEUE.lock().unwrap_or_else(|p| p.into_inner());
            for i in 1..=steps {
                let t = i as f32 / steps as f32;
                q.push_back(Inject::Move(x1 + (x2 - x1) * t, y1 + (y2 - y1) * t));
            }
            q.push_back(Inject::Up(x2, y2));
            log_line(&format!(
                "INJECT drag {} {} -> {} {} ({} steps)",
                x1, y1, x2, y2, steps
            ));
            Some(Inject::Down(x1, y1))
        }
        // [2026-10-05] `pinch <cx> <cy> <起始间距> <结束间距> [步数]`:两指以 (cx,cy) 为中点、沿游戏坐标 x 轴对称,
        // 间距从起始线性变到结束(结束 < 起始 = 捏合缩小,> = 张开放大),逐步排队,最后两指同时抬起。
        Some("pinch") => {
            let cx: f32 = it.next()?.parse().ok()?;
            let cy: f32 = it.next()?.parse().ok()?;
            let d0: f32 = it.next()?.parse().ok()?;
            let d1: f32 = it.next()?.parse().ok()?;
            let steps: u32 = it
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(24)
                .clamp(2, 240);
            let at = |d: f32| ((cx - d / 2.0, cy), (cx + d / 2.0, cy));
            let mut q = INJECT_QUEUE.lock().unwrap_or_else(|p| p.into_inner());
            for i in 1..=steps {
                let d = d0 + (d1 - d0) * (i as f32 / steps as f32);
                let (a, b) = at(d);
                q.push_back(Inject::Pinch(1, a, b));
            }
            let (a, b) = at(d1);
            q.push_back(Inject::Pinch(2, a, b));
            log_line(&format!(
                "INJECT pinch ({}, {}) 间距 {} -> {} ({} steps)",
                cx, cy, d0, d1, steps
            ));
            let (a, b) = at(d0);
            Some(Inject::Pinch(0, a, b))
        }
        // [2026-10-05 第九轮 R9-B8] `fdrag <nx1> <ny1> <nx2> <ny2> [步数]`:往 SDL 事件队列推一组【原始手指事件】
        // (按下 → 若干移动 → 抬起),坐标是窗口归一化 0..1(左上角为原点,按画面所见方向)。和上面 tap/drag 直接把
        // 游戏坐标交给 UIKit 不同,这组事件走真机触屏同一条 window.rs Finger* 分支(坐标换算、起拖阈值都生效),
        // 用来在桌面上验证手指相关的输入层修复。步数 0 = 只按下/抬起,不移动。
        // [2026-10-10 触摸 P0] 第 6 个参数 cancel=1 时抬起的压力填 -1,模拟安卓 ACTION_CANCEL / iOS touchesCancelled。
        Some("fdrag") => {
            let nx1: f32 = it.next()?.parse().ok()?;
            let ny1: f32 = it.next()?.parse().ok()?;
            let nx2: f32 = it.next()?.parse().ok()?;
            let ny2: f32 = it.next()?.parse().ok()?;
            let steps: u32 = it
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(4)
                .min(240);
            // 第 6 个参数:1 = 以系统取消结束(负压力);[2026-11-07] 2 = 按住不放(不推抬起),
            // 留给随后的 suspend / menu 以取消收尾,验证外部取消路径;[2026-12-13] 3 = 只抬起(不推按下和移动,
            // 在终点抬起一根之前用 2 按住的手指)。第 7 个参数:手指号(缺省 0),与模式 2/3 搭配可以分别驱动两根手指,
            // 验证「一根手指搭着不动、另一根手指操作」。
            let mode = it.next();
            let cancel = mode == Some("1");
            let hold = mode == Some("2");
            let lift_only = mode == Some("3");
            let finger: i64 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0).clamp(0, 9);
            let mut seq = Vec::new();
            if !lift_only {
                seq.push((FINGER_DOWN, finger, nx1, ny1));
                for i in 1..=steps {
                    let t = i as f32 / steps as f32;
                    seq.push((FINGER_MOTION, finger, nx1 + (nx2 - nx1) * t, ny1 + (ny2 - ny1) * t));
                }
            }
            if !hold {
                seq.push((FINGER_UP, finger, nx2, ny2));
            }
            push_sdl_finger_events(&seq, false, 0, if cancel { -1.0 } else { 1.0 });
            log_line(&format!(
                "INJECT fdrag 手指 {} ({}, {}) -> ({}, {}) ({} steps, cancel={}, hold={}, lift_only={})",
                finger, nx1, ny1, nx2, ny2, steps, cancel, hold, lift_only
            ));
            None
        }
        // [2026-10-29] `ftaps <次数> <nx> <ny>`:同一根原始手指在同一处连点 N 次,全部按下/抬起一次性压进 SDL 队列,
        // 落在同一轮 handle_events 里处理(模拟卡顿时连点)。用来验证弹框模态是否吞掉同一轮已排队的按下。
        Some("ftaps") => {
            let n: u32 = it.next()?.parse().ok()?;
            let nx: f32 = it.next()?.parse().ok()?;
            let ny: f32 = it.next()?.parse().ok()?;
            let n = n.clamp(1, 10);
            let mut seq = Vec::new();
            for _ in 0..n {
                seq.push((FINGER_DOWN, 0, nx, ny));
                seq.push((FINGER_UP, 0, nx, ny));
            }
            push_sdl_finger_events(&seq, false, 0, 1.0);
            log_line(&format!("INJECT ftaps {} 次 ({}, {})", n, nx, ny));
            None
        }
        // [2026-10-05 第九轮] `fpinch <ncx> <ncy> <起始间距> <结束间距> [步数] [split]`:两根原始手指(0/1)以归一化
        // (ncx,ncy) 为中点、沿画面水平方向对称,间距(归一化宽度)线性变化。split=1 时同一步两根手指的移动用不同
        // 时间戳(两指之间真实间隔 2 毫秒,模拟安卓逐指上报跨毫秒),缺省 0 = 同一毫秒。
        // [2026-10-10 触摸 P0] 第 7 个参数 gap(毫秒):手指 0 先按下、隔 gap 再按手指 1;松开时手指 0 先抬、隔 gap 再抬手指 1。
        Some("fpinch") => {
            let cx: f32 = it.next()?.parse().ok()?;
            let cy: f32 = it.next()?.parse().ok()?;
            let d0: f32 = it.next()?.parse().ok()?;
            let d1: f32 = it.next()?.parse().ok()?;
            let steps: u32 = it
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(24)
                .clamp(1, 240);
            let split = it.next() == Some("1");
            let gap: u64 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0).min(500);
            let mut seq = vec![
                (FINGER_DOWN, 0, cx - d0 / 2.0, cy),
                (FINGER_DOWN, 1, cx + d0 / 2.0, cy),
            ];
            for i in 1..=steps {
                let d = d0 + (d1 - d0) * (i as f32 / steps as f32);
                seq.push((FINGER_MOTION, 0, cx - d / 2.0, cy));
                seq.push((FINGER_MOTION, 1, cx + d / 2.0, cy));
            }
            seq.push((FINGER_UP, 0, cx - d1 / 2.0, cy));
            seq.push((FINGER_UP, 1, cx + d1 / 2.0, cy));
            push_sdl_finger_events(&seq, !split, gap, 1.0);
            log_line(&format!(
                "INJECT fpinch ({}, {}) 间距 {} -> {} ({} steps, split={}, gap={}ms)",
                cx, cy, d0, d1, steps, split, gap
            ));
            None
        }
        // [2026-10-11 触摸 P0] `frest <ax> <ay> <bx0> <by0> <bx1> <by1> [步数] [抖动]`:手指 0 按在 (ax,ay) 不动,手指 1 从 B0 拖到 B1,
        // 每一步两根手指各报一次移动(同一毫秒,像安卓一次 ACTION_MOVE 带上全部手指):手指 0 坐标不变(只有压力变化,dx=dy=0),
        // 抖动 > 0 时改为在按下点左右交替偏这么多(归一化)。复现「一指搭在屏幕上、另一指拖地图」。坐标同 fdrag。
        Some("frest") => {
            let ax: f32 = it.next()?.parse().ok()?;
            let ay: f32 = it.next()?.parse().ok()?;
            let bx0: f32 = it.next()?.parse().ok()?;
            let by0: f32 = it.next()?.parse().ok()?;
            let bx1: f32 = it.next()?.parse().ok()?;
            let by1: f32 = it.next()?.parse().ok()?;
            let steps: u32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(12).clamp(1, 120);
            let jitter: f32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0.0);
            let mut seq = vec![(FINGER_DOWN, 0, ax, ay), (FINGER_DOWN, 1, bx0, by0)];
            for i in 1..=steps {
                let t = i as f32 / steps as f32;
                let jx = if jitter > 0.0 { if i % 2 == 1 { jitter } else { -jitter } } else { 0.0 };
                seq.push((FINGER_MOTION, 0, ax + jx, ay));
                seq.push((FINGER_MOTION, 1, bx0 + (bx1 - bx0) * t, by0 + (by1 - by0) * t));
            }
            seq.push((FINGER_UP, 1, bx1, by1));
            seq.push((FINGER_UP, 0, ax, ay));
            push_sdl_finger_events(&seq, true, 40, 1.0);
            log_line(&format!(
                "INJECT frest 手指0 停在 ({}, {}) 抖动 {},手指1 ({}, {}) -> ({}, {}) ({} steps)",
                ax, ay, jitter, bx0, by0, bx1, by1, steps
            ));
            None
        }
        // [2026-10-06 第九轮 R9-B1] `kbhide`:模拟安卓返回键 / iPad 收起键——系统直接 SDL_StopTextInput,不经过 touchHLE、
        // 不碰文本输入标志,用来在桌面上验证窗口层的单向同步与输入框重新弹键盘。
        Some("kbhide") => {
            unsafe { sdl2::sys::SDL_StopTextInput() };
            log_line("INJECT kbhide(SDL_StopTextInput)");
            None
        }
        // [2026-10-29] `ftext <文字>`:往 SDL 队列压一个 SDL_TEXTINPUT(和键盘/输入法上屏同一个事件),走 window.rs →
        // 输入框 handle_text,含委托拒收分支。命令行按空白切分,所以文字里的 `\s` 当一个空格(`ftext \s` = 单个空格);
        // 最多 31 字节(SDL_TextInputEvent.text 定长 32)。`fbksp [次数]`:压退格键按下(SDL_KEYDOWN Backspace),
        // 写了次数就一轮里连压几个(输入法一次清空拼音)。
        Some("ftext") => {
            let text = it.next()?.replace("\\s", " ");
            let bytes = text.as_bytes();
            if bytes.is_empty() || bytes.len() > 31 {
                log_line("INJECT ftext 文字为空或超过 31 字节,忽略");
                return None;
            }
            unsafe {
                let mut ev: sdl2::sys::SDL_Event = std::mem::zeroed();
                ev.text.type_ = sdl2::sys::SDL_EventType::SDL_TEXTINPUT as u32;
                for (i, b) in bytes.iter().enumerate() {
                    ev.text.text[i] = *b as std::ffi::c_char;
                }
                sdl2::sys::SDL_PushEvent(&mut ev);
            }
            log_line(&format!("INJECT ftext {:?}", text));
            None
        }
        // [2026-10-29] `clockjump <秒>`:只把游戏墙钟往前挪(不发 applicationSignificantTimeChange:),模拟电脑合盖睡眠唤醒。
        Some("clockjump") => {
            let secs: i64 = it.next()?.parse().ok()?;
            crate::libc::time::simulate_host_clock_jump_secs(secs.clamp(-86400 * 30, 86400 * 30));
            log_line(&format!("INJECT clockjump {} 秒", secs));
            None
        }
        // [2026-11-07] `fwheel <nx> <ny> <格数>`:在归一化光标位置(左上为原点)滚一下鼠标滚轮(正数=向上),走窗口层
        // 滚轮合成虚拟捏合的同一条路径;无头时真实光标不可控,这里先登记光标位置再压一条 SDL_MOUSEWHEEL。
        Some("fwheel") => {
            let nx: f32 = it.next()?.parse().ok()?;
            let ny: f32 = it.next()?.parse().ok()?;
            let notches: f32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(1.0);
            *WHEEL_CURSOR_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()) = Some((nx, ny));
            unsafe {
                let mut ev: sdl2::sys::SDL_Event = std::mem::zeroed();
                ev.wheel.type_ = sdl2::sys::SDL_EventType::SDL_MOUSEWHEEL as u32;
                ev.wheel.y = notches.round() as i32;
                ev.wheel.preciseY = notches;
                sdl2::sys::SDL_PushEvent(&mut ev);
            }
            log_line(&format!("INJECT fwheel ({}, {}) {} 格", nx, ny, notches));
            None
        }
        Some("fbksp") => {
            let times: u32 = it.next().and_then(|n| n.parse().ok()).unwrap_or(1).min(64);
            for _ in 0..times {
                unsafe {
                    let mut ev: sdl2::sys::SDL_Event = std::mem::zeroed();
                    ev.key.type_ = sdl2::sys::SDL_EventType::SDL_KEYDOWN as u32;
                    ev.key.keysym.scancode = sdl2::sys::SDL_Scancode::SDL_SCANCODE_BACKSPACE;
                    ev.key.keysym.sym = sdl2::sys::SDL_KeyCode::SDLK_BACKSPACE as i32;
                    sdl2::sys::SDL_PushEvent(&mut ev);
                }
            }
            log_line(&format!("INJECT fbksp(SDL_KEYDOWN Backspace){} 次", times));
            None
        }
        // [2026-10-06 第十轮 R10-A3] `lowmem`:往 SDL 队列压一个 SDL_APP_LOWMEMORY(与 iOS/安卓系统低内存警告同一个事件),
        // 在桌面上验证 poll_for_events → applicationDidReceiveMemoryWarning: 的整条转发链。
        Some("lowmem") => {
            unsafe {
                let mut ev: sdl2::sys::SDL_Event = std::mem::zeroed();
                ev.type_ = sdl2::sys::SDL_EventType::SDL_APP_LOWMEMORY as u32;
                sdl2::sys::SDL_PushEvent(&mut ev);
            }
            log_line("INJECT lowmem(SDL_APP_LOWMEMORY)");
            None
        }
        Some("suspend") => {
            // [补完 2026-09-15] 缺省 3 秒;解析失败或非有限值(如 NaN/inf)按缺省处理;
            // 钳到 0–3600 秒,避免 Duration::from_secs_f32 / Instant 加法溢出 panic。
            let secs: f32 = it
                .next()
                .and_then(|s| s.parse::<f32>().ok())
                .filter(|s| s.is_finite())
                .unwrap_or(3.0)
                .clamp(0.0, 3600.0);
            let canvas = it
                .next()
                .and_then(|w| w.parse().ok())
                .zip(it.next().and_then(|h| h.parse().ok()));
            log_line(&format!("INJECT suspend {} {:?}", secs, canvas));
            Some(Inject::Suspend(secs, canvas))
        }
        // [2026-09-16] A1-04 其余整行交给文本命令台(frameworks/uikit.rs → mole_dev::run_text_command)。
        // 认不出的命令也交过去,由它回一行 `[DEVCMD] err`,脚本不用干等到超时;原来这里静默返回 None。
        _ => {
            log_line(&format!("INJECT dev {}", line));
            Some(Inject::Dev(line.to_string()))
        }
    }
}
