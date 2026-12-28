/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Abstraction of window setup, OpenGL context creation and event handling.
//!
//! Implemented using the sdl2 crate (a Rust wrapper for SDL2). All usage of
//! SDL should be confined to this module.
//!
//! There is currently no separation of concerns between a single window and
//! window system interaction in general, because it is assumed only one window
//! will be needed for the runtime of the app.

mod motion;

use crate::gles::present::present_frame;
use crate::gles::{create_gles1_ctx_no_parent_stack, GLESContext, GLES};
use crate::image::Image;
use crate::matrix::Matrix;
use crate::options::Options;
use crate::Environment;
use sdl2::mouse::MouseButton;
use sdl2::pixels::PixelFormatEnum;
use sdl2::surface::Surface;
use sdl2_sys::SDL_PowerState;
use std::collections::{HashMap, VecDeque};
use std::env;
use std::f32::consts::{FRAC_PI_2, PI};
use std::num::NonZeroU32;
use std::ptr::null_mut;
use std::time::{Duration, Instant};

#[allow(non_camel_case_types)]
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum DeviceFamily {
    iPhone,
    iPad,
}
impl std::fmt::Display for DeviceFamily {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}
impl DeviceFamily {
    pub fn portrait_size(&self) -> (u32, u32) {
        // [MoleWorld 智能分辨率] 第一层:--logical-size=WxH 显式覆盖 guest 逻辑屏(点,portrait 维度)。
        // 用途="物理满屏不黑边"折中:喂一个更宽的 winSize → 游戏世界场景(村庄/岛,checkBounding 读
        // winSize)自然扩视野铺满 + winSize 相对 UI(底部菜单/弹窗)自动重锚;顶部 HUD 等写死坐标保持
        // 老位(后续 targeted 重锚 + present 模糊填缝补)。★portrait 维度:landscape 时 size_for_orientation
        // 交换宽高,故"加宽 landscape"=加大这里的 height(如 768x1366 → landscape 1366x768=16:9)。
        // ui_screen bounds(guest winSize)与 window size 都走本函数 → 窗口自动匹配 guest 宽高比=无 letterbox。
        // 仅显式传参时生效;默认(不传)逐字节不变,零回归。
        if let Some(sz) = guest_portrait_override() {
            return sz;
        }
        // [MoleWorld 智能分辨率] 第二层:--fill-screen 时由 Window::new 按目标屏宽高比自动算的 guest 逻辑屏。
        if let Some(sz) = auto_portrait() {
            return sz;
        }
        match self {
            DeviceFamily::iPhone => (320, 480),
            DeviceFamily::iPad => (768, 1024),
        }
    }
}

/// [MoleWorld 智能分辨率] 自动适配(--fill-screen)时按屏幕宽高比算好的 guest portrait 逻辑屏:(短 << 32) | 长,0 = 没有。
/// [2026-12-24 第二十轮] 从「启动时算一次」改成可更新:手机、平板的画布由系统定,建窗之后还可能变(先竖后横、信箱窗口、
/// 分屏),见 [Window::fit_logical_screen_to_canvas]。
static AUTO_PORTRAIT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn auto_portrait() -> Option<(u32, u32)> {
    match AUTO_PORTRAIT.load(std::sync::atomic::Ordering::Relaxed) {
        0 => None,
        v => Some(((v >> 32) as u32, v as u32)),
    }
}

/// 按 `width`×`height`(像素或点都行,只看比例)算自动铺屏的逻辑屏并存下。
fn set_auto_portrait(device_family: DeviceFamily, width: u32, height: u32, source: &str) {
    let (long, short) = (width.max(height), width.min(height));
    if short == 0 {
        return;
    }
    let base_short = match device_family {
        DeviceFamily::iPad => 768u32,
        DeviceFamily::iPhone => 320u32,
    };
    let (pw, ph) = compute_fill_portrait(base_short, long, short);
    let packed = (u64::from(pw) << 32) | u64::from(ph);
    AUTO_PORTRAIT.store(packed, std::sync::atomic::Ordering::Relaxed);
    log!(
        "[MOLE-RES] 自动铺屏适配:{} {}x{} → guest 逻辑屏 portrait={}x{}(landscape={}x{}, 比例上限={:.3})",
        source, width, height, pw, ph, ph, pw, fill_max_aspect()
    );
}

/// 游戏已经读过屏幕尺寸(-[UIScreen bounds]):之后 cocos2d 按它定死 winSize 和所有布局,逻辑屏不能再悄悄换。
static SCREEN_SIZE_USED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub fn mark_screen_size_used() {
    SCREEN_SIZE_USED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// 只用于桌面测试:MOLE_TEST_CANVAS=宽x高 → 窗口按这个大小建,画面与触摸走手机、平板那套(见 [system_sized_canvas]),
/// 截帧截整块画布。用来在电脑上逐个验证各机型的屏幕比例。
fn test_canvas() -> Option<(u32, u32)> {
    static V: std::sync::OnceLock<Option<(u32, u32)>> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        if cfg!(any(target_os = "ios", target_os = "android")) {
            return None;
        }
        let v = std::env::var("MOLE_TEST_CANVAS").ok()?;
        let (w, h) = v.split_once('x')?;
        Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
    })
}
pub fn test_canvas_active() -> bool {
    test_canvas().is_some()
}

/// 当前 window scene 的宽高(点)。SDL 补丁 MoleWorld_UIKit_GetActiveSceneSize。
#[cfg(target_os = "ios")]
fn ios_scene_size() -> Option<(u32, u32)> {
    extern "C" {
        fn MoleWorld_UIKit_GetActiveSceneSize(w: *mut i32, h: *mut i32) -> i32;
    }
    let (mut w, mut h) = (0i32, 0i32);
    (unsafe { MoleWorld_UIKit_GetActiveSceneSize(&mut w, &mut h) } == 1 && w > 0 && h > 0)
        .then_some((w as u32, h as u32))
}

/// 手机、平板:画布就是系统给这个应用的整块屏幕或窗口,比例由系统说了算(折叠屏开合、分屏、小窗、iPad 窗口),
/// 不像桌面窗口是玩家自己拖出来的,所以比例对不上时不能拉伸变形。
fn system_sized_canvas() -> bool {
    cfg!(any(target_os = "ios", target_os = "android")) || test_canvas_active()
}

/// 手机、平板上画布比例与游戏逻辑比例相差在此以内仍然拉伸铺满,超出才等比居中加补边。
/// [2026-10-24 真机反馈] iPhone Duo 开合只差约 2.3%,拉伸后肉眼几乎看不出,远比两条灰边顺眼(用户明确不要灰边)。
/// 华为 Pura X Max 开合差 3.3%~3.4%,同样按拉伸处理,所以取 3.5%。
const CANVAS_STRETCH_TOLERANCE: f32 = 0.035;

/// 运行中重新排版(见 mole_reflow)要重新载入村庄,门槛比补边高:横画布差 6%、竖画布差 20% 以上才值得。
/// 普通手机给导航栏、刘海让位最多差 5.6%,iPad 横竖切换差 7.4%(竖画布),都不触发。
const REFLOW_MIN_GAIN_WIDE: f32 = 0.06;
const REFLOW_MIN_GAIN_TALL: f32 = 0.20;

/// 桌面全屏铺屏的同一个余量放得更宽:逻辑屏按整块屏幕算,刘海屏的 MacBook 全屏时可用区域会矮约 4%,照旧铺满;
/// 只有 32:9 这类远超比例上限的屏幕才等比居中。
const DESKTOP_STRETCH_TOLERANCE: f32 = 0.10;

/// 铺屏模式:画布比例偏离逻辑比例而改为等比放置时(见 [Window::viewport]),present 给空出来的边做环境补边。
/// 桌面窗口总是铺满、没有空边,只有 32:9 之类的屏幕全屏时才用得到。
pub fn canvas_letterbox_active() -> bool {
    custom_guest_size_active()
}

/// [MoleWorld 智能分辨率] CLI `--logical-size=WxH` 显式指定的 guest portrait 逻辑屏(点,已归一
/// 成 portrait=(短,长))。优先级高于 --fill-screen 自动算的尺寸。由 [apply_cli_resolution] 写入。
static CLI_PORTRAIT: std::sync::OnceLock<(u32, u32)> = std::sync::OnceLock::new();
/// [MoleWorld 智能分辨率] CLI `--fill-screen` 开关(自动铺屏适配的唯一入口)。
static CLI_FILL_SCREEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// [MoleWorld 智能分辨率] CLI `--max-aspect=F` 覆盖(自动适配时 guest landscape 宽高比上限)。
static CLI_MAX_ASPECT: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
/// [MoleWorld 智能分辨率]「4:3 完美模式」环境补边开关(--ambient-fill)。present 据此:letterbox
/// 空白处用【画面横向拉伸+压暗】填充代替黑边。默认关。
static AMBIENT_FILL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// [MoleWorld 智能分辨率] 设置环境补边开关(Window::new 从 Options 应用一次)。
pub fn set_ambient_fill(on: bool) {
    AMBIENT_FILL.store(on, std::sync::atomic::Ordering::Relaxed);
}
/// [MoleWorld 智能分辨率] present 查:是否启用环境补边。
pub fn ambient_fill_active() -> bool {
    AMBIENT_FILL.load(std::sync::atomic::Ordering::Relaxed)
}

/// [MoleWorld 智能分辨率] 建窗前把 CLI 分辨率选项写进上面的模块静态量。之所以走静态量:
/// [DeviceFamily::portrait_size] 挂在 DeviceFamily 上,且 ui_screen bounds / 窗口尺寸 / fs 宽图
/// 重定向 / 触摸映射等多路消费者都拿不到 [Options],只能读全局。仅此一处写、建窗前调一次。
pub fn apply_cli_resolution(
    logical_size: Option<(u32, u32)>,
    fill_screen: bool,
    max_aspect: Option<f32>,
) {
    if let Some((w, h)) = logical_size {
        if w != 0 && h != 0 {
            // 归一成 portrait=(短边,长边),用户传 1366x768 或 768x1366 皆可。
            let _ = CLI_PORTRAIT.set((w.min(h), w.max(h)));
        }
    }
    if fill_screen {
        CLI_FILL_SCREEN.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    if let Some(a) = max_aspect {
        let _ = CLI_MAX_ASPECT.set(a);
    }
}

/// [MoleWorld 智能分辨率] 显式 guest portrait 逻辑屏覆盖:只认 CLI `--logical-size`。
/// [2026-09-16] B-06 删掉了分辨率实验期留下的环境变量入口:它早被 --logical-size 收编(CLI 优先),
/// 启动器、安卓、iOS 入口都不用它,留着只是一个能绕过启动器参数改 guest 逻辑屏的隐藏旋钮。
fn guest_portrait_override() -> Option<(u32, u32)> {
    CLI_PORTRAIT.get().copied()
}

/// [MoleWorld 智能分辨率] 是否请求自动铺屏适配(只认 CLI `--fill-screen`)。
/// [2026-09-16] B-06 同上,删掉了等价的环境变量入口。
fn fill_screen_requested() -> bool {
    CLI_FILL_SCREEN.load(std::sync::atomic::Ordering::Relaxed)
}

/// [MoleWorld 智能分辨率] 自动适配时 guest landscape 宽高比上限。默认 2.4(≈21.6:9,覆盖
/// 16:9 / 16:10 / 21:9 等主流桌面比例 → 零黑边);仅超宽屏(如 32:9)会被钳到此值、留极小
/// pillarbox 以避免横向拉伸变形。可用 `--max-aspect=` 或 env MOLE_MAX_ASPECT 调,夹在 [4:3, 4.0]。
fn fill_max_aspect() -> f32 {
    CLI_MAX_ASPECT
        .get()
        .copied()
        .or_else(|| {
            std::env::var("MOLE_MAX_ASPECT")
                .ok()
                .and_then(|s| s.trim().parse().ok())
        })
        .unwrap_or(2.4)
        .clamp(4.0 / 3.0, 4.0)
}

/// [MoleWorld 智能分辨率] 由目标屏长短边算 guest portrait 逻辑屏(FixedHeight Hor+):锁短边
/// = base_short(iPad 768 / iPhone 320),长边按【钳制后的】屏宽高比缩放。比例夹在
/// [4:3(游戏原生下限,更窄会裁掉为 1024 宽设计的内容), max_aspect]。返回 portrait 维度 (短,长)。
fn compute_fill_portrait(base_short: u32, long: u32, short: u32) -> (u32, u32) {
    let raw = if short > 0 {
        long as f32 / short as f32
    } else {
        4.0 / 3.0
    };
    let aspect = raw.clamp(4.0 / 3.0, fill_max_aspect());
    let landscape_long = ((base_short as f32) * aspect).round() as u32;
    // [2026-10-07 第十一轮 R11-P2-6] 只比 4:3 多不到 1 个逻辑点的屏幕按 4:3 处理:12.9 英寸 iPad Pro(1366×1024)
    // 的比例 1.333984375 × 768 = 1024.5 → 1025,被 is_widescreen 当成宽屏,4:3 设备走了 UI43 虚拟化(偏移 0.5 点、
    // 居中直接跳过)和宽版底图重定向那套。贴回 4:3 后走原版 1024×768 路径。
    let four_three_long = ((base_short as f32) * 4.0 / 3.0).round() as u32;
    let landscape_long = if landscape_long <= four_three_long + 1 {
        four_three_long
    } else {
        landscape_long
    };
    (base_short, landscape_long)
}

/// 竖着的画布一般是手机还没转成横屏,等它转过来就好;比整块屏幕还瘦长的只能是窄窗口(iPad 窗口、平板和折叠屏的分屏),
/// 不会再转,横屏画面在里面按 4:3 排版最大。
fn is_narrow_window(video_ctx: &sdl2::VideoSubsystem, w: u32, h: u32) -> bool {
    video_ctx.display_bounds(0).is_ok_and(|db| {
        let (long, short) = (db.width().max(db.height()), db.width().min(db.height()));
        h as f32 / w as f32 > long as f32 / short as f32 * 1.02
    })
}

/// [2026-10-07 第十一轮 R11-H-1] 桌面窗口模式:窗口按 1024×768 客户区建、按整块屏幕(含任务栏)居中,程序也不声明高分屏感知。
/// Windows 笔记本常见的 1920×1080@150% 缩放下逻辑屏只有 1280×720,比 768 的客户区还矮,标题栏跑到屏幕外,顶部或底部
/// 一条被屏幕边缘/任务栏挡住(拖不动窗口、看不到底部按钮)。这里建窗后取窗口所在屏的可用区域(扣任务栏/菜单栏)与边框
/// 尺寸:放得下就不动;放不下就按原比例把客户区缩到放得下,再在可用区域内居中。画面缩放与触摸换算本来就按 drawable_size
/// 跟随窗口大小,不受影响。iOS/安卓不走窗口模式分支。
#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn fit_window_into_usable_area(video_ctx: &sdl2::VideoSubsystem, window: &mut sdl2::video::Window) {
    let Ok(display) = window.display_index() else {
        return;
    };
    let Ok(usable) = video_ctx.display_usable_bounds(display) else {
        return;
    };
    let (top, left, bottom, right) = window.border_size().unwrap_or((0, 0, 0, 0));
    let (w, h) = window.size();
    let border_w = u32::from(left) + u32::from(right);
    let border_h = u32::from(top) + u32::from(bottom);
    let avail_w = usable.width().saturating_sub(border_w);
    let avail_h = usable.height().saturating_sub(border_h);
    if w == 0 || h == 0 || avail_w == 0 || avail_h == 0 || (w <= avail_w && h <= avail_h) {
        return;
    }
    let scale = (avail_w as f64 / w as f64).min(avail_h as f64 / h as f64);
    let new_w = ((w as f64 * scale).floor() as u32).max(256);
    let new_h = ((h as f64 * scale).floor() as u32).max(192);
    if window.set_size(new_w, new_h).is_err() {
        return;
    }
    let x = usable.x() + (usable.width().saturating_sub(new_w + border_w) / 2) as i32 + i32::from(left);
    let y = usable.y() + (usable.height().saturating_sub(new_h + border_h) / 2) as i32 + i32::from(top);
    window.set_position(
        sdl2::video::WindowPos::Positioned(x),
        sdl2::video::WindowPos::Positioned(y),
    );
    log!(
        "[MOLE-RES] 窗口 {}x{} 放不进屏幕可用区域 {}x{}(边框 上{} 左{} 下{} 右{}),缩到 {}x{} 并居中",
        w, h, usable.width(), usable.height(), top, left, bottom, right, new_w, new_h
    );
}

/// [MoleWorld 智能分辨率] 是否有【定制】guest 逻辑屏(显式 --logical-size,或 --fill-screen 已自动算出)。
/// [Window::viewport] 据此:定制时走【等比缩放】(不变形,且 guest 比例≈屏比例故无黑边);默认
/// (无定制)保持窗口模式自由拉伸铺满(零回归)。
fn custom_guest_size_active() -> bool {
    guest_portrait_override().is_some() || auto_portrait().is_some()
}

/// [MoleWorld 宽屏] 当前 guest 逻辑屏是否比 4:3 更宽(landscape 宽 > 1024)。
/// portrait 覆盖 (W,H) → landscape (H,W),故 landscape 宽 = portrait 高。用于 fs 层在宽屏时
/// 把整屏底图 `X.png` 透明重定向到宽版 `X_wide.png`(见 src/fs.rs lookup_node)。默认(无覆盖)
/// = 4:3 → false → 不重定向,零回归。
pub fn is_widescreen() -> bool {
    let (_w, h) = guest_portrait_override()
        .or_else(auto_portrait)
        .unwrap_or((0, 0));
    h > 1024
}
impl TryFrom<u64> for DeviceFamily {
    type Error = ();
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(DeviceFamily::iPhone),
            2 => Ok(DeviceFamily::iPad),
            _ => Err(()),
        }
    }
}
impl TryFrom<&str> for DeviceFamily {
    type Error = ();
    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "iphone" => Ok(DeviceFamily::iPhone),
            "ipad" => Ok(DeviceFamily::iPad),
            _ => Err(()),
        }
    }
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum DeviceOrientation {
    Portrait,
    PortraitUpsideDown,
    LandscapeLeft,
    LandscapeRight,
}
fn size_for_orientation(
    family: DeviceFamily,
    orientation: DeviceOrientation,
    scale_hack: NonZeroU32,
) -> (u32, u32) {
    let (width, height) = family.portrait_size();
    let scale_hack = scale_hack.get();
    match orientation {
        DeviceOrientation::Portrait => (width * scale_hack, height * scale_hack),
        DeviceOrientation::PortraitUpsideDown => (width * scale_hack, height * scale_hack),
        DeviceOrientation::LandscapeLeft => (height * scale_hack, width * scale_hack),
        DeviceOrientation::LandscapeRight => (height * scale_hack, width * scale_hack),
    }
}
fn rotate_fullscreen_size(orientation: DeviceOrientation, screen_size: (u32, u32)) -> (u32, u32) {
    let (short_side, long_side) = if screen_size.0 < screen_size.1 {
        (screen_size.0, screen_size.1)
    } else {
        (screen_size.1, screen_size.0)
    };
    match orientation {
        DeviceOrientation::Portrait | DeviceOrientation::PortraitUpsideDown => {
            (short_side, long_side)
        }
        DeviceOrientation::LandscapeLeft | DeviceOrientation::LandscapeRight => {
            (long_side, short_side)
        }
    }
}
/// Tell SDL2 what orientation we want. Only useful on Android.
fn set_sdl2_orientation(orientation: DeviceOrientation) {
    // Despite the name, this hint works on Android too.
    let hint = match orientation {
        DeviceOrientation::Portrait => "Portrait",
        // The inversion is deliberate. These probably correspond to
        // iPhone OS content orientations?
        DeviceOrientation::PortraitUpsideDown => "PortraitUpsideDown",
        DeviceOrientation::LandscapeLeft => "LandscapeRight",
        DeviceOrientation::LandscapeRight => "LandscapeLeft",
    };
    // [2026-10-06 第九轮 R9-B7] 安卓横屏时两个横屏方向都放开,与原版 iPad 一致:Info.plist
    // UISupportedInterfaceOrientations~ipad = [LandscapeRight, LandscapeLeft],-[RootViewController
    // shouldAutorotateToInterfaceOrientation:]@0x142a4 对方向 3、4 都返回 YES(0x142dc..0x142e4)。以前只给一个方向,
    // 手机倒过来横拿画面不跟着翻。SDLActivity 见到两个横屏会选 SENSOR_LANDSCAPE(无视系统方向锁),
    // MainActivity.setOrientationBis 改成 USER_LANDSCAPE(遵守方向锁,与 iPad 一致)。AndroidManifest 的 configChanges
    // 含 orientation|screenSize,180° 翻转不重建 Activity、画布尺寸不变,渲染与触摸换算不受影响。
    // 重力感应照原版按机身坐标、不跟画面翻转,见 android_accel_to_ipad_body。iOS 本来就两个横屏都支持,不走这里。
    #[cfg(target_os = "android")]
    let hint = match orientation {
        DeviceOrientation::LandscapeLeft | DeviceOrientation::LandscapeRight => {
            "LandscapeLeft LandscapeRight"
        }
        _ => hint,
    };
    sdl2::hint::set("SDL_IOS_ORIENTATIONS", hint);
}

/// [2026-11-07 第十九轮 R19-G-01] 同一组手指的连续移动按 UIKit 语义合并成一条,坐标取最新。
/// 真机 UIKit 每次主运行循环最多给一次 touchesMoved(同一 UITouch 的多次采样合并,previousLocationInView 是上次
/// 交给 app 的位置),原版 iPad 触摸采样又与 60Hz 刷新同频。touchHLE 以前把两帧之间攒下的每个采样逐条派发:
/// 高刷安卓(90~144Hz)、ProMotion iPhone、桌面鼠标(120Hz 轮询),以及游戏掉帧时,一帧要派发好几次移动。
/// 游戏的滚动列表 -[CCScrollView ccTouchMoved:withEvent:]@0x8fc04 把【最后一次事件】的位移记进 scrollDistance_
/// (0x8ffe4–0x9000a),松手后 deaccelerateScrolling:@0x8f320 每帧按它滑行再乘 0.95,于是惯性只剩整帧位移的几分之一
/// (仓库、岛上商品、建造商店、选关等所有列表「甩不动、只能一格格拖」;桌面同距离 3 次事件滑 1382 点、24 次只滑 262 点);
/// 拖地图、拖摆放物件时每个采样都完整走一遍 GameManager/ObjSelector/Porter,事件越多帧越卡。
/// 只在刚入队的一条与它前一条都是 TouchesMove、手指集合完全相同时合并;Down/Up/Cancel、手指集合变化处不跨越。
/// 越过起拖阈值时补发的中间点(touch_slop_move)入队那一轮不调这里,补发点保留为单独一条。
fn coalesce_queued_touch_move(queue: &mut VecDeque<Event>) {
    let n = queue.len();
    if n < 2 {
        return;
    }
    let same_fingers = match (&queue[n - 2], &queue[n - 1]) {
        (Event::TouchesMove(prev), Event::TouchesMove(last)) => {
            prev.len() == last.len() && prev.keys().all(|k| last.contains_key(k))
        }
        _ => false,
    };
    if same_fingers {
        let last = queue.pop_back().unwrap();
        *queue.back_mut().unwrap() = last;
    }
}

/// [2026-10-06 第九轮 R9-B2] 安卓加速度 → 原版 iPad 的 UIAcceleration 机身坐标(x 沿竖屏短边、y 沿竖屏长边)。
/// SDL 传感器(SDL_androidsensor.c:168-178)原样交出 ASensorEvent.data,轴以【设备自然方向】为准,不按屏幕旋转。
/// 自然竖屏的手机:原始轴就是竖屏机身坐标,与 iPad 一致,原样用(现状)。自然横屏的平板(多数三星 Tab、联想平板):
/// 原始 x 沿长边,差 90°。换算口径:平板在游戏的主横屏方向(REVERSE_LANDSCAPE,旋转码 180)时,要和手机在同一方向
/// (旋转码 270)给出同样的值。按 SDLSurface.onSensorChanged 的屏幕坐标规则 M(r)(90°:(-y,x),180°:(-x,-y),
/// 270°:(y,-x)),guest = M(270)⁻¹·M(180)·raw = (raw_y, -raw_x)。用户拍板「照原版」:固定按机身换算,手机/平板翻转 180°
/// 后倾斜方向跟原版 iPad、我们的 iOS 版一样反过来,不跟画面走。
/// `rotation`:当前显示旋转码(0/90/180/270,来自 SDL_GetDisplayOrientation;安卓上它把旋转 0 一律叫 PORTRAIT,
/// 只当旋转码用)。窗口永远是横屏,所以旋转码 0/180 = 设备自然方向是横屏;None(拿不到)按原样。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn android_accel_to_ipad_body(x: f32, y: f32, rotation: Option<u32>) -> (f32, f32) {
    match rotation {
        Some(0) | Some(180) => (y, -x),
        _ => (x, y),
    }
}

#[cfg(target_os = "android")]
fn android_display_rotation() -> Option<u32> {
    use sdl2_sys::SDL_DisplayOrientation as O;
    match unsafe { sdl2_sys::SDL_GetDisplayOrientation(0) } {
        O::SDL_ORIENTATION_PORTRAIT => Some(0),
        O::SDL_ORIENTATION_LANDSCAPE => Some(90),
        O::SDL_ORIENTATION_PORTRAIT_FLIPPED => Some(180),
        O::SDL_ORIENTATION_LANDSCAPE_FLIPPED => Some(270),
        _ => None,
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub enum FingerId {
    Mouse,
    Touch(i64),
    VirtualCursor,
    ButtonToTouch(crate::options::Button),
    StickToTouch,
    DpadToTouch,
    /// [扫描修 2026-09-15] 鼠标滚轮/触控板滑动合成的虚拟捏合手指 A(见 poll_for_events 的滚轮处理)。
    PinchA,
    /// [扫描修 2026-09-15] 虚拟捏合手指 B,与 A 关于两指中点对称。
    PinchB,
}
pub type Coords = (f32, f32);

/// [扫描修 2026-09-15] 滚轮模拟双指捏合的参数(长度单位均为 guest 点)。
/// 根因(F12-2):桌面上鼠标只有一根手指,而游戏 -[GameManager processTouch:withType:]@0x1a680
/// 与 -[NewGameManager processTouch:withType:]@0x245474 要求“本次触点数 ≥2 且类型为移动”才调
/// zoom:touch2:,所以村庄/黄金岛在桌面上无法缩放。-[VillageLayer zoom:touch2:]@0x35668 按两指
/// “当前间距/上次间距”算缩放比、以两指中点为锚点,自带 isMaxZoomed/isMinZoomed 与 checkBounding
/// 边界,故合成两根对称的虚拟手指即可走原版缩放逻辑,不改游戏语义。
const PINCH_HALF_START: f32 = 60.0; // 初始半间距 → 两指间距 120pt
const PINCH_HALF_MIN: f32 = 20.0; // 最小半间距 → 两指间距 40pt
const PINCH_HALF_MAX: f32 = 240.0; // 最大半间距 → 两指间距 480pt(另受画面边界限制)
const PINCH_EDGE_MARGIN: f32 = 150.0; // 中点离画面边缘至少这么远(画面够大时),给张开留余量
const PINCH_HALF_PER_NOTCH: f32 = 6.0; // 每格滚轮半间距变 6pt → 间距 ±12pt(约 ±10% 缩放)
const PINCH_MAX_NOTCHES_PER_EVENT: f32 = 5.0; // 单个滚轮事件最多按 5 格算,防触控板猛甩一下到头
const PINCH_IDLE_TIMEOUT: Duration = Duration::from_millis(150); // 停止滚动多久后抬起双指

/// [扫描修 2026-09-15] 进行中的滚轮捏合手势:一段手势内两根虚拟手指一直按住,只发移动。
struct PinchState {
    /// 两指中点(guest 竖屏坐标系,整数点);一段手势内固定不动。
    center: Coords,
    /// 捏合轴:窗口水平方向在 guest 坐标系里的单位向量(分量取 ±1 或 0)。
    axis: Coords,
    /// 当前半间距(整数点)。保持整数,保证每次变化时两指坐标都各动 ≥1 点——ui_touch 会跳过
    /// 位置没变的触点,只动一根会让游戏收到单指移动,误走拖动地图的分支。
    half: f32,
    /// 本段手势允许的最大半间距(受画面边界限制)。
    max_half: f32,
    /// 不足 1 点的滚动累积(触控板会给小数增量)。
    pending: f32,
    /// 最近一次滚轮输入的时刻。
    last_input: Instant,
}
impl PinchState {
    fn touch_map(&self) -> HashMap<FingerId, Coords> {
        let (cx, cy) = self.center;
        let (ax, ay) = self.axis;
        HashMap::from([
            (FingerId::PinchA, (cx - ax * self.half, cy - ay * self.half)),
            (FingerId::PinchB, (cx + ax * self.half, cy + ay * self.half)),
        ])
    }
}

/// [扫描修 2026-09-15] 滚轮捏合总开关:环境变量 MOLE_WHEEL_PINCH=0 关闭(默认开启)。
fn wheel_pinch_enabled() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("MOLE_WHEEL_PINCH")
            .map(|v| v != "0")
            .unwrap_or(true)
    })
}
/// [扫描修 2026-09-15] MOLE_WHEEL_PINCH_INVERT=1 反转缩放方向。默认按 SDL 给出的增量:
/// 向上滚(y>0)= 两指张开 = 放大;SDL 的数值已含系统“自然滚动”设置,这里不再看 direction 字段。
fn wheel_pinch_inverted() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("MOLE_WHEEL_PINCH_INVERT")
            .map(|v| !v.is_empty() && v != "0")
            .unwrap_or(false)
    })
}

/// [2026-09-24 第四轮 K15 I1-8] 桌面鼠标左键的一次性起拖阈值(guest 点),默认 8 点(iOS 常用的起拖容差量级)。
/// 根因:-[ObjSelector touchMove:]@0x4b270 整个方法就是 `isMoved(+234) = 1`,没有任何位移阈值;
/// -[ObjSelector touchEnd:]@0x4b284 在 0x4b2c2 读 isMoved、0x4b2c8 `bne.w 0x4bcde` 见到就跳到尾部只清
/// isSelected/isMoved、不处理点击(-[ObjSelector specialObjectTouchEnd:]@0x4b064 在 0x4b094 `bne 0x4b164`
/// 同样,只 unselect 后清标志)。移动由 -[VillageLayer ccTouchesMoved:withEvent:]@0x35504 /
/// -[HolidayVillageLayer ccTouchesMoved:withEvent:]@0x23d4f0(0x23d51c `movs r3,#1` → processTouch:withType:1)
/// 无条件转发。桌面上按下期间鼠标抖 1 像素就会发出一次 TouchesMove(坐标先取整到 guest 点),这次点击就被吞掉。
/// 只对 FingerId::Mouse 做:触屏手指、手柄映射的触点、滚轮合成的虚拟双指都不挂这个状态,保持原版零容差语义;
/// ui_touch 的通用派发与 UIScrollView 等自带的起拖判定不动。环境变量 MOLE_MOUSE_DRAG_SLOP 可改阈值(点),
/// 0 = 关闭(恢复为任何移动都下发)。
const MOUSE_DRAG_SLOP_DEFAULT: f32 = 8.0;
fn mouse_drag_slop() -> f32 {
    static V: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("MOLE_MOUSE_DRAG_SLOP")
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(MOUSE_DRAG_SLOP_DEFAULT)
    })
}

/// [2026-10-06 第九轮 R9-B3] 同类手指事件合并成一次多指事件的时间窗口(毫秒)。见 poll_for_events 的 Finger* 臂。
const MULTI_TOUCH_MERGE_MS: u32 = 4;

/// [2026-10-05 第九轮 R9-B8] 触屏手指的一次性起拖阈值(guest 点),默认与鼠标相同 8 点。
/// 根因同上(-[ObjSelector touchMove:]@0x4b270 无阈值置 isMoved,touchEnd: 0x4b2c8 见到就不处理点击)。
/// 第四轮只给鼠标加了阈值,触屏手指保持零容差;但安卓触屏按下到抬起之间几乎必然有几像素抖动,
/// 4:3 下 1 个 guest 点只有约 1.4 物理像素(1080 高的屏),坐标取整到点后照样发出 TouchesMove,
/// 于是村里点建筑/作物/摩尔大多被吞掉(HUD 的 CCMenu 按钮不受影响)——玩家反馈的「点不动」。
/// 桌面注入「按下→移动 1 点→抬起」点房子实测面板不弹,原地点击才弹。
/// 只对单指生效:同时按下两根及以上手指时全部立即放行(捏合缩放照原样逐帧下发)。
/// 环境变量 MOLE_TOUCH_DRAG_SLOP 可改阈值(点),0 = 关闭(恢复为任何移动都下发)。
const TOUCH_DRAG_SLOP_DEFAULT: f32 = 8.0;
/// [2026-10-10 触摸 P0] 按屏幕物理尺寸算出的默认阈值(guest 点,f32 位模式;0 = 还没算,用 TOUCH_DRAG_SLOP_DEFAULT)。
/// 8 个 guest 点在平板上约 1.7mm,但长屏手机短边只有约 70mm 却同样是 768 点,8 点只有约 0.7mm,不到安卓系统自己的触摸容差
/// (ViewConfiguration 8dp ≈ 1.3mm)的一半:手指稍抖仍被当成拖动,点建筑/作物/摩尔/好友地图头像吞掉。
/// 改为按物理距离 TOUCH_DRAG_SLOP_MM 换算成 guest 点,且不小于 8 点(平板、桌面触屏不变),不大于 24 点。见 init_touch_drag_slop。
static TOUCH_DRAG_SLOP_AUTO: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
const TOUCH_DRAG_SLOP_MM: f32 = 1.3;
fn touch_drag_slop() -> f32 {
    static V: std::sync::OnceLock<Option<f32>> = std::sync::OnceLock::new();
    let env_value = *V.get_or_init(|| {
        std::env::var("MOLE_TOUCH_DRAG_SLOP")
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
    });
    if let Some(v) = env_value {
        return v;
    }
    let auto = f32::from_bits(TOUCH_DRAG_SLOP_AUTO.load(std::sync::atomic::Ordering::Relaxed));
    if auto > 0.0 {
        auto
    } else {
        TOUCH_DRAG_SLOP_DEFAULT
    }
}

/// [2026-10-10 触摸 P0] 建窗后按显示器 DPI 与画布像素算一次触屏起拖阈值:1.3mm → 物理像素(DPI/25.4)→ guest 点
/// (guest 短边点数 / 画布短边像素)。取不到 DPI 或数值离谱就保持 8 点。
/// 只在安卓/iOS 上算:那里画布(drawable)就是物理像素(iOS 开了 allow_highdpi),SDL 的 DPI 也是物理像素密度。
/// 桌面窗口没开高分屏,画布是逻辑点而 DPI 是物理像素(Mac 视网膜屏 255 会算出 13 点、实际只合 6.5 点),桌面触屏又少,保持 8 点。
#[cfg_attr(not(any(target_os = "android", target_os = "ios")), allow(unused_variables))]
fn init_touch_drag_slop(video_ctx: &sdl2::VideoSubsystem, window: &sdl2::video::Window, guest_short: u32) {
    if !cfg!(any(target_os = "android", target_os = "ios")) {
        return;
    }
    let Ok(display) = window.display_index() else {
        return;
    };
    let Ok((ddpi, hdpi, vdpi)) = video_ctx.display_dpi(display) else {
        return;
    };
    let dpi = if hdpi > 0.0 && vdpi > 0.0 { (hdpi + vdpi) * 0.5 } else { ddpi };
    let (dw, dh) = window.drawable_size();
    // 软件渲染的手机模拟器可以由系统完成最后一步放大。DPI 对应屏幕像素，
    // 起拖距离仍按 UIKit 窗口的原生像素算，不能随绘制倍率改变。
    #[cfg(all(target_os = "ios", target_abi = "sim"))]
    let (dw, dh) = {
        let (mut w, mut h) = (0, 0);
        unsafe { sdl2_sys::SDL_GetWindowSizeInPixels(window.raw(), &mut w, &mut h) };
        if w > 0 && h > 0 {
            (w as u32, h as u32)
        } else {
            (dw, dh)
        }
    };
    let draw_short = dw.min(dh) as f32;
    if !(50.0..=1000.0).contains(&dpi) || draw_short < 100.0 || guest_short == 0 {
        log!("[触屏起拖] DPI {:.0} / 画布 {}x{} 不可用,阈值保持 {} 点", dpi, dw, dh, TOUCH_DRAG_SLOP_DEFAULT);
        return;
    }
    let px = TOUCH_DRAG_SLOP_MM * dpi / 25.4;
    let slop = (px * guest_short as f32 / draw_short).clamp(TOUCH_DRAG_SLOP_DEFAULT, 24.0);
    let previous = TOUCH_DRAG_SLOP_AUTO.swap(slop.to_bits(), std::sync::atomic::Ordering::Relaxed);
    if previous == slop.to_bits() {
        return;
    }
    log!(
        "[触屏起拖] DPI {:.0},画布 {}x{},guest 短边 {} 点 → 阈值 {:.1} 点(约 {}mm)",
        dpi, dw, dh, guest_short, slop, TOUCH_DRAG_SLOP_MM
    );
}

/// [2026-10-10 触摸 P0] iOS 系统取消的触摸打负压力标记,与安卓 SDLSurface.java 的 ACTION_CANCEL 同一约定(见那里的注释)。
/// SDL 自带的 SDL_uikitview(rust-sdl2 捆绑的 C/ObjC 源码,不在 vendor/SDL 里)`touchesCancelled:withEvent:` 直接调
/// `touchesEnded:withEvent:`,来电、下拉通知/控制中心、主屏手势、系统手势识别器接管时,按着的手指被当成普通抬起交给游戏 → 误点。
/// 这里在运行时把 touchesCancelled 换成:置标记 → 调原 touchesEnded → 清标记;`pressureForTouch:` 在标记期间返回 -1,
/// SDL_SendTouch 原样带进 FINGERUP,事件循环见到负压力的抬起就改发 TouchesCancel。正常抬起的压力(touch.force 或 1.0)恒非负。
#[cfg(target_os = "ios")]
mod ios_touch_cancel {
    use std::ffi::{c_char, c_void};
    use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

    type Id = *mut c_void;
    type Sel = *mut c_void; // 与 iOS 线另一处 sel_registerName 声明保持同一签名(否则 clashing_extern_declarations 告警)

    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn class_getInstanceMethod(cls: *mut c_void, sel: Sel) -> *mut c_void;
        fn method_getImplementation(m: *mut c_void) -> *const c_void;
        fn method_setImplementation(m: *mut c_void, imp: *const c_void) -> *const c_void;
    }

    static CANCELLING: AtomicBool = AtomicBool::new(false);
    static ENDED_IMP: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    static ENDED_SEL: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    static PRESSURE_IMP: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

    extern "C" fn touches_cancelled(this: Id, _cmd: Sel, touches: Id, event: Id) {
        let ended: extern "C" fn(Id, Sel, Id, Id) =
            unsafe { std::mem::transmute(ENDED_IMP.load(Ordering::Relaxed)) };
        CANCELLING.store(true, Ordering::Relaxed);
        ended(this, ENDED_SEL.load(Ordering::Relaxed), touches, event);
        CANCELLING.store(false, Ordering::Relaxed);
    }

    extern "C" fn pressure_for_touch(this: Id, cmd: Sel, touch: Id) -> f32 {
        if CANCELLING.load(Ordering::Relaxed) {
            return -1.0;
        }
        let orig: extern "C" fn(Id, Sel, Id) -> f32 =
            unsafe { std::mem::transmute(PRESSURE_IMP.load(Ordering::Relaxed)) };
        orig(this, cmd, touch)
    }

    pub fn install() {
        unsafe {
            let cls = objc_getClass(c"SDL_uikitview".as_ptr());
            if cls.is_null() {
                log!("[触摸] 找不到 SDL_uikitview,iOS 系统取消仍按抬起处理");
                return;
            }
            let sel_ended = sel_registerName(c"touchesEnded:withEvent:".as_ptr());
            let sel_cancelled = sel_registerName(c"touchesCancelled:withEvent:".as_ptr());
            let sel_pressure = sel_registerName(c"pressureForTouch:".as_ptr());
            let m_ended = class_getInstanceMethod(cls, sel_ended);
            let m_cancelled = class_getInstanceMethod(cls, sel_cancelled);
            let m_pressure = class_getInstanceMethod(cls, sel_pressure);
            if m_ended.is_null() || m_cancelled.is_null() || m_pressure.is_null() {
                log!("[触摸] SDL_uikitview 缺少触摸方法,iOS 系统取消仍按抬起处理");
                return;
            }
            ENDED_IMP.store(method_getImplementation(m_ended) as *mut c_void, Ordering::Relaxed);
            ENDED_SEL.store(sel_ended, Ordering::Relaxed);
            PRESSURE_IMP.store(method_getImplementation(m_pressure) as *mut c_void, Ordering::Relaxed);
            method_setImplementation(m_pressure, pressure_for_touch as *const c_void);
            method_setImplementation(m_cancelled, touches_cancelled as *const c_void);
            log!("[触摸] 已接管 SDL_uikitview touchesCancelled:系统取消的触摸按取消交给游戏");
        }
    }
}

/// [2026-10-05 第九轮 R9-B8] 触屏手指按下:记下每根手指的按下点。同一手指号重复按下(漏了抬起)直接覆盖。
/// [2026-10-11 触摸 P0] 以前按着的手指超过一根时全部标为已起拖,多指时不再抑制任何移动。安卓一根手指搭在屏幕上不动
/// (握持时拇指常压着边缘)时,它的细小抖动于是都下发了:与另一根手指的拖动凑成两指移动,GameManager 见 count==2
/// 改做 zoom:touch2:,拖地图变成缩放,摆放中的建筑也拖不动;另一根手指点建筑时第一根的抖动又置了 ObjSelector.isMoved,
/// 点击被吞。改为每根手指各自保留阈值(与真机每个触点各自的起始迟滞一致):搭着不动的手指不越过阈值就一直不报移动;
/// 捏合时两指各自挪过阈值后照常成对下发。
fn touch_slop_down(state: &mut HashMap<i64, MouseDragState>, map: &HashMap<FingerId, Coords>) {
    for (finger, &coords) in map {
        if let FingerId::Touch(id) = *finger {
            state.insert(
                id,
                MouseDragState {
                    down: coords,
                    broke: false,
                    last: None,
                    down_at: Instant::now(),
                },
            );
        }
    }
}

/// [2026-10-05 第九轮 R9-B8] 触屏手指移动:还没越过阈值、离按下点不足阈值的手指从本次事件里去掉
/// (不更新按下点);越过时把本帧真实坐标作为第一个移动下发(ui_touch 的上一位置仍是按下点,位移不丢)。
/// 返回 false = 本次事件里的手指全被抑制,不入队。没有记录的手指(例如挂起前按下)原样下发。
/// [2026-10-10 触摸 P0] 越过阈值时,若之前有被压住的中间点,先把最后一个放进 prefix(调用方在本次移动之前单独下发)。
/// 只按单个采样点判定的游戏代码靠它:切水果 -[TouchTrailLayer ccTouchMoved:withEvent:objectList:]@0x143f86 →
/// checkLists:touchPos:@0x144124 → -[Fruit checkAreaTouched:]@0x148b3c 只看当前这一个点,从果子上起刀的短促快切,
/// 落在果子里的采样都在阈值内被压住,越过阈值的那个已经出了果子,这一刀就不算;手机上阈值按物理距离放大后更明显。
fn touch_slop_move(
    state: &mut HashMap<i64, MouseDragState>,
    map: &mut HashMap<FingerId, Coords>,
    prefix: &mut HashMap<FingerId, Coords>,
) -> bool {
    let slop = touch_drag_slop();
    map.retain(|finger, coords| {
        let FingerId::Touch(id) = *finger else {
            return true;
        };
        let Some(drag) = state.get_mut(&id) else {
            return true;
        };
        if drag.broke {
            return true;
        }
        let (dx, dy) = (coords.0 - drag.down.0, coords.1 - drag.down.1);
        if (dx * dx + dy * dy).sqrt() < slop {
            if *coords != drag.down {
                drag.last = Some(*coords);
            }
            return false;
        }
        drag.broke = true;
        if let Some(last) = drag.last.take() {
            prefix.insert(*finger, last);
        }
        log_dbg!(
            "[触屏起拖] 手指 {} 越过 {}pt 阈值,开始下发移动:按下点 {:?} → {:?}",
            id,
            slop,
            drag.down,
            coords
        );
        true
    });
    !map.is_empty()
}

/// [2026-10-05 第九轮 R9-B8] 触屏手指抬起:没越过阈值(游戏一个移动也没收到)的手指按【按下点】上报,
/// 游戏看到的是原地点击,与鼠标 K15 的处理一致;越过的按真实坐标。
/// 注意 SDL_SendTouch 生成 FINGERUP 时不用抬起时传入的坐标,而是沿用该手指最后一次移动的坐标(SDL_touch.c
/// 「I don't trust the coordinates passed on fingerUp」),所以真机上不存在「位移只体现在抬起事件里」的情况。
/// [2026-12-13 第十九轮补查 R19B-PLAT-1] 搭着的手指:按住超过 [REST_HOLD]、一直没越过阈值、期间有过被压住的位移,且抬起时
/// 屏幕上没有别的手指——抬起前先把最后一个被压住的点作为一次移动补发(prefix,调用方插在抬起之前),抬起按该点上报。
/// 原版 iPad 上搭着的手指必然产生亚点级 touchesMoved,列表(-[CCScrollView ccTouchMoved:]@0x8fc04 置 touchMoved_)和
/// ObjSelector 都已判成「移动过」,抬起不点中;我们把抖动一直压着,手机横握时搭在右侧抽屉上的拇指一松,拇指下那一格就被
/// 当成点了一下(仓库取出物品、岛上进货直接下单)。短促的点按(不到 REST_HOLD)仍按按下点上报,轻点容差不变;
/// 还有别的手指按着时不补(单指移动会进摆放器/地图,见 10-11 触摸 P0),保持现状。与系统取消前补发(a67f2ec)同一做法。
const REST_HOLD: Duration = Duration::from_millis(500);
fn touch_slop_up(
    state: &mut HashMap<i64, MouseDragState>,
    map: &mut HashMap<FingerId, Coords>,
    prefix: &mut HashMap<FingerId, Coords>,
) {
    for (finger, coords) in map.iter_mut() {
        if let FingerId::Touch(id) = *finger {
            if let Some(drag) = state.remove(&id) {
                if !drag.broke {
                    *coords = drag.down;
                    if let Some(last) = drag.last {
                        if state.is_empty() && drag.down_at.elapsed() >= REST_HOLD {
                            prefix.insert(*finger, last);
                            *coords = last;
                            log_dbg!("[触屏起拖] 手指 {} 搭了 {:?} 后抬起:先补发被压住的位移 {:?}", id, drag.down_at.elapsed(), last);
                        }
                    }
                }
            }
        }
    }
}

/// [2026-09-24 第四轮 K15 I1-8] 鼠标左键一次按下的起拖状态(只用于 FingerId::Mouse;
/// 第九轮 R9-B8 起也用于触屏手指,见 touch_slop_down)。
struct MouseDragState {
    /// 按下点(transform_input_coords 之后的 guest 整数点,与发给游戏的 TouchesDown 坐标相同)。
    down: Coords,
    /// 本次按下内是否已越过起拖阈值;越过之后的移动全部原样下发,不再抑制。
    broke: bool,
    /// [2026-10-10 触摸 P0] 最后一个被阈值压住、且与按下点不同的坐标(越过阈值时先补发它,见 touch_slop_move;
    /// [2026-11-07] 鼠标左键拖动同样补发,见 E::MouseMotion 分支)。
    last: Option<Coords>,
    /// [2026-12-13 第十九轮补查 R19B-PLAT-1] 按下的时刻(见 touch_slop_up 的「搭着的手指」)。
    down_at: Instant,
}

struct DpadState {
    left: bool,
    right: bool,
    up: bool,
    down: bool,
    active: bool,
}

#[derive(Debug)]
pub enum TextInputEvent {
    Text(String),
    Backspace,
    Return,
}

#[derive(Debug)]
pub enum Event {
    /// User requested quit.
    Quit,
    /// OS has informed touchHLE it will soon become inactive.
    /// (iOS `applicationWillResignActive:`, Android `onPause()`)
    /// [补完 2026-09-15] Android 上收到后不再退出:frameworks/uikit.rs 走「失活→挂起→激活」
    /// (ui_application::suspend_app → [Window::suspend_until_foreground])。
    /// [同步 2026-09-24] iOS 上也不退出:只暂停(游戏自己存档 + 暂停 CCDirector),真正进后台另见
    /// [Event::AppDidEnterBackground](iOS 分支 6b93bc1)。
    AppWillResignActive,
    /// [MoleWorld iOS] OS told touchHLE the app entered the TRUE background.
    /// (iOS `applicationDidEnterBackground:`) GL is illegal until foreground.
    /// [同步 2026-09-24] 下面三个只在 iOS 上由 poll_for_events 产生;非 iOS 构建里从不构造,放宽 dead_code。
    #[cfg_attr(not(target_os = "ios"), allow(dead_code))]
    AppDidEnterBackground,
    /// [MoleWorld iOS] OS told touchHLE the app is about to return to foreground.
    /// (iOS `applicationWillEnterForeground:`) Only fires after a true background.
    #[cfg_attr(not(target_os = "ios"), allow(dead_code))]
    AppWillEnterForeground,
    /// [MoleWorld iOS] OS told touchHLE the app became active again.
    /// (iOS `applicationDidBecomeActive:`) Fires for every resume, including
    /// foreground overlays (Control Center) that never entered the background.
    #[cfg_attr(not(target_os = "ios"), allow(dead_code))]
    AppDidBecomeActive,
    /// OS has informed touchHLE it will soon terminate.
    /// (iOS `applicationWillTerminate:`, Android `onDestroy()`)
    AppWillTerminate,
    TouchesDown(HashMap<FingerId, Coords>),
    TouchesMove(HashMap<FingerId, Coords>),
    TouchesUp(HashMap<FingerId, Coords>),
    /// [复核修 2026-09-15] R1-3:触摸被取消(UIKit 的 touchesCancelled:withEvent: / UITouchPhaseCancelled)。
    /// 目前只用来结束滚轮虚拟捏合:以抬起结束时,被 cocos2d 目标代理(如 HUD 上的 CCMenu)认领的那根
    /// 虚拟手指会走 ccTouchEnded → activate,被当成一次点击;取消只走 ccTouchCancelled(不 activate)。
    /// 不认取消的 cocos2d 代理由 ui_touch 的 handle_touches_cancelled 收尾([复核修 2026-09-15] R1-3 返修)。
    TouchesCancel(HashMap<FingerId, Coords>),
    /// [2026-11-07 第十九轮] 一个鼠标滚轮/触控板滚动事件:光标处的 guest 坐标(与触摸坐标同一坐标系)和滚动格数
    /// (正数 = 往上/往前看,SDL 已按系统「自然滚动」设置换算成内容方向)。frameworks/uikit.rs 交给
    /// ui_touch::wheel_scroll_list:光标下有可见、可拖动的列表就滚动它,否则忽略(地图缩放仍由虚拟捏合负责)。
    WheelScroll(Coords, f32),
    /// User pressed F12, requesting that execution be paused and the debugger
    /// take over.
    EnterDebugger,
    /// [MoleWorld] User pressed T, requesting the debug/cheat menu be toggled.
    ToggleMoleMenu,
    TextInput(TextInputEvent),
    /// [扫描修 2026-09-15] F12-3:桌面窗口被最小化/隐藏(SDL Minimized/Hidden)。只在状态变化时
    /// 发一次;由 frameworks/uikit.rs 转成 applicationWillResignActive: 与对应通知。
    WindowMinimized,
    /// [扫描修 2026-09-15] F12-3:桌面窗口从最小化/隐藏还原(SDL Restored/Shown/Maximized)。只在此前
    /// 发过 WindowMinimized 时发一次;由 frameworks/uikit.rs 转成 applicationDidBecomeActive: 与对应通知。
    WindowRestored,
    /// [2026-10-06 第十轮 R10-A3] 系统低内存警告(SDL_APP_LOWMEMORY:iOS applicationDidReceiveMemoryWarning、
    /// Android onLowMemory)。由 frameworks/uikit.rs 转成 applicationDidReceiveMemoryWarning: 与对应通知。
    AppLowMemory,
}

/// [补完 2026-09-15] 切后台挂起的结束条件,见 [Window::suspend_until_foreground]。
#[derive(Debug, Clone, Copy)]
pub enum SuspendEnd {
    /// 等 SDL 报告应用已回到前台(`SDL_APP_DIDENTERFOREGROUND`,Android `onResume()`)。
    Foreground,
    /// 计时到点就结束(/tmp/mole_input 注入 `suspend <秒数>`,在桌面上无头验证挂起流程用)。
    Timer(Duration),
}

/// [补完 2026-09-15] 挂起的结果,见 [Window::suspend_until_foreground]。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuspendOutcome {
    /// 回到前台(或计时到点),继续运行。
    Resumed,
    /// 挂起期间收到 `SDL_QUIT` / `SDL_APP_TERMINATING`(关窗或系统要结束应用),调用方走退出流程。
    Terminate,
    /// 回前台时 SDL 报 `SDL_RENDER_DEVICE_RESET`:恢复原 EGL 上下文失败、SDL 新建了上下文,游戏上传过的
    /// 纹理/缓冲全部失效,touchHLE 其它 GL 上下文再 make current 会失败(unwrap panic)。调用方先存档再退出。
    RenderDeviceLost,
}

/// [补完 2026-09-15] 挂起期间每轮 poll SDL 事件之后的休眠时长(省电)。
const SUSPEND_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// [补完 2026-09-15] 进入挂起循环后,前这么多轮排空事件队列之后不休眠,让 SDL 尽快备份 EGL 上下文。
/// 依据(rust-sdl2 touchHLE-3 自带的 SDL 2.26):SDL_PollEvent 就是 SDL_WaitEventTimeout(ev, 0),只在队列里
/// 没有待取的 SDL_POLLSENTINEL(sentinel_pending == 0)时才 pump 并压入哨兵,取到哨兵即返回 0——所以一个
/// while-let 排空周期只 pump 一次(touchHLE 没关 SDL_HINT_POLL_SENTINEL)。Android 非阻塞泵
/// (Android_PumpEvents_NonBlocking)在 SDL_APP_DIDENTERBACKGROUND 被取走后的下一次 pump 才置 isPaused,
/// 再下一次 pump 才 android_egl_context_backup(置 backup_done)。poll_for_events 取到 WILLENTERBACKGROUND
/// 就停止轮询,DIDENTERBACKGROUND 和哨兵还留在队列里,于是:第 1 轮只取走它们(不 pump)、第 2 轮 pump 置
/// isPaused、第 3 轮 pump 才备份。Java 侧 onNativeSurfaceDestroyed 只等 backup_done 约 49×10ms
/// (SDL_android.c nb_attempt = 50),这段预算还要先扣掉跑完当前帧、取消触点、失活/进后台回调(存档)的时间;
/// 若前两轮各睡 50ms,会平白多占约 100ms,超时后 SDL 会在上下文仍 current 时销毁 surface
/// ("Try to release egl_surface with context probably still active"),部分机型回前台黑屏或崩溃。
/// 计时模式(桌面注入)照此处理也无害,只是多两次立即 poll。
const SUSPEND_FAST_ROUNDS: u32 = 3;

pub enum BatteryState {
    Unknown,
    OnBattery,
    NoBattery,
    Charging,
    Full,
}

pub enum GLVersion {
    /// OpenGL ES 1.1
    GLES11,
    /// OpenGL 2.1 compatibility profile
    GL21Compat,
}

pub struct GLContext(sdl2::video::GLContext);

impl GLContext {
    pub fn is_current(&self) -> bool {
        self.0.is_current()
    }
}

fn surface_from_image(image: &Image) -> Surface<'_> {
    let src_pixels = image.pixels();
    let (width, height) = image.dimensions();

    let mut surface = Surface::new(width, height, PixelFormatEnum::RGBA32).unwrap();
    let (width, height) = (width as usize, height as usize);
    let pitch = surface.pitch() as usize;
    surface.with_lock_mut(|dst_pixels| {
        for y in 0..height {
            for x in 0..width {
                for channel in 0..4 {
                    let src_idx = y * width * 4 + x * 4 + channel;
                    let dst_idx = y * pitch + x * 4 + channel;
                    dst_pixels[dst_idx] = src_pixels[src_idx];
                }
            }
        }
    });
    surface
}

/// [2026-10-04 第八轮 R8-D4] 宿主要求结束进程:启动游戏的终端被关掉(SIGHUP)、Windows 注销/关机。
/// SDL 只把 SIGINT/SIGTERM 和关窗转成 SDL_QUIT,这几种它不管,进程会被直接结束、不走存档链。
/// 置位方只做这一次原子写(SIGHUP 处理函数里只能做异步信号安全的事;Windows 消息在 SDL 抽消息中途送来),
/// [Window::poll_for_events] 读到后推一个 [Event::Quit],走与关窗相同的退出流程(ui_application::exit:
/// 失活存档、终止回调、岛档、vip.dat)。原版 iOS 被用户划掉或被系统回收前也总会先收到失活回调并存档。
static HOST_QUIT_REQUESTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// [2026-10-04 第八轮 R8-D4] 见 [HOST_QUIT_REQUESTED]。只有一次无锁原子写,可以在信号处理函数里调用。
/// 调用者只在桌面 Unix(lib.rs 的 SIGHUP 处理)与 Windows(install_session_end_filter);iOS/安卓没有这两条路。
#[cfg_attr(any(target_os = "ios", target_os = "android"), allow(dead_code))]
pub fn request_host_quit() {
    HOST_QUIT_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// [2026-10-04 第八轮 R8-D4] Windows 注销/关机:系统先给每个顶层窗口发 WM_QUERYENDSESSION,再发
/// WM_ENDSESSION;SDL 2.26 两条都不处理(交给 DefWindowProc 回 TRUE),之后进程随时会被结束。
/// 这两条是「发送」来的消息,不经过 SDL_SetWindowsMessageHook(它只看抽出来的「投递」消息),
/// 只有 SDL 窗口过程里的 SDL_SYSWMEVENT 看得到,所以打开它、装事件过滤器认出这两条、置退出请求。
/// 置位后主线程跑退出存档链期间不再抽消息,系统送 WM_ENDSESSION 会等着,存完档进程自己退出。
/// 过滤器对 SDL_SYSWMEVENT 一律回 0(不进事件队列),其它事件原样放行。必须在 SDL 视频子系统初始化
/// 之后装(SDL_StartEventLoop 会把 SDL_SYSWMEVENT 重新关掉),且在建窗口之前装
/// (SDL_SetEventFilter 会清空当时已排队的事件)。
#[cfg(windows)]
fn install_session_end_filter() {
    unsafe extern "C" fn filter(
        _userdata: *mut std::ffi::c_void,
        event: *mut sdl2_sys::SDL_Event,
    ) -> std::ffi::c_int {
        /// SDL_syswm.h 里 Windows 版 SDL_SysWMmsg 的 C 布局:version 3 字节、subsystem、联合体里的 win。
        /// sdl2-sys 的绑定是按别的平台预生成的,联合体成员对不上,这里按 C 布局自己声明。
        #[repr(C)]
        struct WinSysWmMsg {
            version: [u8; 3],
            subsystem: std::ffi::c_int,
            hwnd: *mut std::ffi::c_void,
            msg: std::ffi::c_uint,
            wparam: usize,
            lparam: isize,
        }
        const SDL_SYSWM_WINDOWS: std::ffi::c_int = 1;
        const WM_QUERYENDSESSION: std::ffi::c_uint = 0x0011;
        const WM_ENDSESSION: std::ffi::c_uint = 0x0016;
        unsafe {
            if (*event).type_ != sdl2_sys::SDL_EventType::SDL_SYSWMEVENT as u32 {
                return 1;
            }
            // SDL_SendSysWMEvent 传进来的是窗口过程栈上的消息,只在本次回调期间有效。
            let m = (*event).syswm.msg as *const WinSysWmMsg;
            if !m.is_null() && (*m).subsystem == SDL_SYSWM_WINDOWS {
                let msg = (*m).msg;
                if msg == WM_QUERYENDSESSION || (msg == WM_ENDSESSION && (*m).wparam != 0) {
                    request_host_quit();
                }
            }
        }
        0
    }
    unsafe {
        sdl2_sys::SDL_EventState(
            sdl2_sys::SDL_EventType::SDL_SYSWMEVENT as u32,
            sdl2_sys::SDL_ENABLE as std::ffi::c_int,
        );
        sdl2_sys::SDL_SetEventFilter(Some(filter), null_mut());
    }
}

/// [MoleWorld] 文本输入是否激活(某个 UITextField 成为第一响应者)。仅此状态下物理
/// `T` 键当普通字符输入,不再误触发修改器菜单(见 `poll_for_events` 的 T 分支);
/// `start/stop_text_input` 写、事件翻译处读。用全局原子量(那两个方法是 `&self`)。
static MOLE_TEXT_INPUT_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// [MoleWorld] 文本输入是否激活。供 `find_fullscreen_eagl_layer` 查:编辑文本时强制走
/// composition 合成路径(而非 fullscreen-EAGL 快路径),否则 UITextField/UILabel 逐字符
/// 改了文字永远不上屏(快路径只 present 游戏 GL renderbuffer、不画 UIKit overlay,
/// recomposite 又在 fullscreen-EAGL 处早退)→ 表现为"打字途中不显示、回车后才显示"。
pub fn mole_text_input_active() -> bool {
    MOLE_TEXT_INPUT_ACTIVE.load(std::sync::atomic::Ordering::Relaxed)
}

/// [2026-12-24 第二十轮] 电脑上 SDL 一启动就开着文本输入(SDL_video.c:555),Windows 的中文输入法、Linux 的 fcitx/ibus 处在中文
/// 状态时会先把字母键收走,按 T 打不开修改器。没在打字时关掉,点输入框时 start_text_input 会再打开。
/// Windows 只有在窗口已经拿到焦点时才关得掉输入法,所以建窗后调一次,每次拿到焦点再调一次。
#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn stop_idle_text_input() {
    if !MOLE_TEXT_INPUT_ACTIVE.load(std::sync::atomic::Ordering::Relaxed) {
        unsafe { sdl2_sys::SDL_StopTextInput() };
    }
}

pub struct Window {
    _sdl_ctx: sdl2::Sdl,
    video_ctx: sdl2::VideoSubsystem,
    window: sdl2::video::Window,
    event_pump: sdl2::EventPump,
    event_queue: VecDeque<Event>,
    last_polled: Instant,
    /// Separate queue for extremely high-priority events (e.g. app about to
    /// terminate).
    high_priority_event: Option<Event>,
    enable_event_polling: bool,
    /// [MoleWorld iOS] True only between `applicationDidEnterBackground:` and the
    /// next foreground event. While set, NO OpenGL ES may be issued (iOS kills
    /// any app that touches the GPU in the true background). Foreground overlays
    /// (Control Center / home-indicator) do NOT set this — they stay foreground.
    backgrounded: bool,
    #[cfg(target_os = "macos")]
    max_height: u32,
    #[cfg(target_os = "macos")]
    viewport_y_offset: u32,
    /// Copy of `fullscreen` on [Options]. Note that this is meaningless when
    /// [Self::rotatable_fullscreen] returns [true].
    fullscreen: bool,
    scale_hack: NonZeroU32,
    /// [MoleWorld] 窗口模式锁定宽高比(等比 letterbox);false=自由拉伸铺满。见 viewport()。
    lock_aspect: bool,
    internal_gl_ins: Option<Box<dyn GLESContext>>,
    splash_image: Option<Image>,
    /// [MoleWorld iOS] SDL 窗口的默认 framebuffer。桌面/安卓=0;iOS=SDL 绑到 CAEAGLLayer 的
    /// 非 0 viewFramebuffer。present_frame 绘制前绑定它。
    default_framebuffer: crate::gles::gles11_raw::types::GLuint,
    /// [MoleWorld iOS] internal_gl_ins context 的 viewRenderbuffer。iOS 的 SDL swap 走
    /// [presentRenderbuffer:GL_RENDERBUFFER],呈现【当前绑定的 renderbuffer】;故 splash /
    /// composition 在 swap 前必须把它绑回 GL_RENDERBUFFER,否则呈现到错误缓冲=黑屏。桌面/安卓=0。
    default_renderbuffer: crate::gles::gles11_raw::types::GLuint,
    device_family: DeviceFamily,
    device_orientation: DeviceOrientation,
    controller_ctx: sdl2::GameControllerSubsystem,
    controllers: Vec<sdl2::controller::GameController>,
    dpad_state: DpadState,
    stick_active: bool,
    sensor_ctx: sdl2::SensorSubsystem,
    /// 只在游戏要读加速度的时候打开,见 [Window::set_accelerometer_enabled]。
    accelerometer: Option<sdl2::sensor::Sensor>,
    gyroscope: Option<sdl2::sensor::Sensor>,
    tilt: motion::Tilt,
    virtual_cursor_last: Option<(f32, f32, bool, bool)>,
    virtual_cursor_last_unsticky: Option<(f32, f32, Instant)>,
    virtual_accelerometer_last: Option<(f32, f32, bool)>,
    /// [扫描修 2026-09-15] F12-2:滚轮合成的虚拟双指捏合;None = 虚拟手指未按下。
    pinch: Option<PinchState>,
    /// [扫描修 2026-09-15] F12-2:左键是否按住(按 SDL 事件顺序跟踪),左键拖动中的滚轮直接忽略。
    mouse_left_down: bool,
    /// [2026-09-24 第四轮 K15 I1-8] 鼠标左键本次按下的起拖状态;None = 没有在跟踪的按下
    /// (此时左键移动按原样下发)。见 [MouseDragState]、mouse_drag_slop。
    mouse_drag: Option<MouseDragState>,
    /// [2026-10-05 第九轮 R9-B8] 触屏各手指(SDL 手指号)本次按下的起拖状态。见 touch_drag_slop。
    touch_drag: HashMap<i64, MouseDragState>,
    /// [扫描修 2026-09-15] F12-3:上一次发出的窗口最小化状态,用来给 WindowMinimized/WindowRestored 去重。
    window_minimized: bool,
    /// Whether or not we are on the "main" environment stack (rather than
    /// a coroutine stack). Checked in various functions to make sure that
    /// certain SDL functions (that call JNI functions) are on the main
    /// stack on Android.
    pub(super) on_main_stack: bool,
}

impl Window {
    /// [2026-10-28] 用系统原生弹窗(SDL_ShowMessageBox:iOS UIAlertController、Mac NSAlert、安卓 AlertDialog、
    /// Windows 系统对话框)显示游戏的 UIAlertView,阻塞到玩家点掉为止。返回被点按钮在 `buttons` 里的下标;
    /// 系统级关闭(Esc、安卓返回键等)有取消键时算点了取消键,没有取消键就重新弹出(原版框只能点按钮关,
    /// 而 Porter 等框的索引 0 是 exit(0),不能替玩家选)。弹窗显示失败返回 None,由调用方退回自绘覆盖层。
    /// 必须在宿主栈上调用(Environment::on_parent_stack_in_coroutine)。
    pub fn show_native_alert(
        &self,
        title: &str,
        message: &str,
        buttons: &[String],
        cancel: Option<usize>,
    ) -> Option<usize> {
        use sdl2::messagebox;
        assert!(self.on_main_stack);
        if buttons.is_empty() {
            return None;
        }
        // 回车默认键:第一个非取消键(只有一个键时就是它)。
        let default_index = (0..buttons.len()).find(|&i| Some(i) != cancel).unwrap_or(0);
        let data: Vec<messagebox::ButtonData> = buttons
            .iter()
            .enumerate()
            .map(|(i, text)| {
                let mut flags = messagebox::MessageBoxButtonFlag::NOTHING;
                if Some(i) == cancel {
                    flags |= messagebox::MessageBoxButtonFlag::ESCAPEKEY_DEFAULT;
                }
                if i == default_index && Some(i) != cancel {
                    flags |= messagebox::MessageBoxButtonFlag::RETURNKEY_DEFAULT;
                }
                messagebox::ButtonData {
                    flags,
                    button_id: i as i32,
                    text: text.as_str(),
                }
            })
            .collect();
        // 文本里不能有 NUL(CString),换成空格。
        let title = title.replace('\0', " ");
        let message = message.replace('\0', " ");
        loop {
            match messagebox::show_message_box(
                messagebox::MessageBoxFlag::INFORMATION,
                &data,
                &title,
                &message,
                Some(&self.window),
                None,
            ) {
                Ok(messagebox::ClickedButton::CustomButton(b)) => return Some(b.button_id as usize),
                Ok(messagebox::ClickedButton::CloseButton) => {
                    // 界面正在被系统销毁(SDLActivity.onDestroy 叫醒了弹框):不替玩家按取消,也不重新弹,交回去走正常的退出存档。
                    #[cfg(target_os = "android")]
                    if unsafe { sdl2_sys::SDL_HasEvent(sdl2_sys::SDL_EventType::SDL_QUIT as u32) }
                        == sdl2_sys::SDL_bool::SDL_TRUE
                    {
                        return None;
                    }
                    if cancel.is_some() {
                        return cancel;
                    }
                    log!("[弹框] 系统弹窗被关闭但没有取消键,重新弹出");
                }
                Err(e) => {
                    log!("[弹框] 系统原生弹窗显示失败:{:?}", e);
                    return None;
                }
            }
        }
    }

    /// Returns [true] if touchHLE is running on a device where we should always
    /// display fullscreen, but SDL2 will let us control the orientation, i.e.
    /// Android devices.
    pub fn rotatable_fullscreen() -> bool {
        env::consts::OS == "android"
    }
    pub fn new(
        title: &str,
        icon: Option<Image>,
        launch_image: Option<Image>,
        options: &Options,
    ) -> Window {
        let sdl_ctx = sdl2::init().unwrap();
        let video_ctx = sdl_ctx.video().unwrap();
        // [2026-10-04 第八轮 R8-D4] Windows 注销/关机先存档再退出,见 install_session_end_filter。
        #[cfg(windows)]
        install_session_end_filter();

        // The "hidapi" feature of rust-sdl2 is enabled so that sdl2::sensor
        // is available, but we don't want to enable SDL's HIDAPI controller
        // drivers because they cause duplicated controllers on macOS
        // (https://github.com/libsdl-org/SDL/issues/7479). Once that's fixed,
        // remove this (https://github.com/touchHLE/touchHLE/issues/85).
        sdl2::hint::set("SDL_JOYSTICK_HIDAPI", "0");

        if env::consts::OS == "android" {
            // It's important to set context version BEFORE window creation
            // ref. https://wiki.libsdl.org/SDL2/SDL_GLattr
            let attr = video_ctx.gl_attr();
            attr.set_context_version(1, 1);
            attr.set_context_profile(sdl2::video::GLProfile::GLES);

            // Disable blocking of event loop when app is paused.
            // [2026-12-24 第二十轮] 这条提示在上面 sdl_ctx.video() 之后才设,而 SDL 在建视频设备时(SDL_androidvideo.c 的
            // Android_CreateDevice)就读走了,所以实际跑的是默认的「会阻塞的」事件泵:切后台后 pump 停在 SDL 里,回前台才返回。
            // 切后台、锁屏、退出的流程都是在这种泵下跑通的,别把这行挪到前面去;Window::suspend_until_foreground 两种泵都能用。
            sdl2::hint::set("SDL_ANDROID_BLOCK_ON_PAUSE", "0");
        }

        // Separate mouse and touch events
        sdl2::hint::set("SDL_TOUCH_MOUSE_EVENTS", "0");
        // [2026-09-25 第五轮遗留 MISC-5] 反方向也关:鼠标不再合成触摸。SDL 2.26.4 SDL_mouse.c:152-156 在安卓/iOS(非 tvOS)上
        // 默认开,其它平台默认关;开着时外接鼠标左键会再发一路 SDL_MOUSE_TOUCHID 触点(SDL_mouse.c:716-729 按下/抬起、503-512
        // 按住拖动),下面的 Finger* 分支不看 touch_id、一律映射成 FingerId::Touch(finger_id),于是与 FingerId::Mouse 叠成两指
        // (单指拖动被当成双指缩放),也不走第四轮 K15 的起拖阈值。设成 0 后 SDL_touch.c:311-315 丢弃这路合成触点,鼠标只走
        // FingerId::Mouse。实际受益的是安卓(SDLSurface.java:220/236 鼠标走 onNativeMouse → SDL_SendMouseButton);桌面默认本就是 0,
        // macOS 触控板的 SDL_MOUSE_TOUCHID 触点本来就被丢弃,行为不变。这条提示在视频子系统初始化之后设置,SDL 的提示回调会立即生效,
        // 与上一行同理。
        // iOS:[2026-12-24] Info.plist 里把 UIApplicationSupportsIndirectInputEvents 明确写成 false,系统才把鼠标、触控板当普通触摸送达。
        // 用 iOS 17 以后的 SDK 编译时,不写这个键等于 true:点击改走 SDL_SendMouseButton,位置按点算(我们按像素换算,iPad 上落在一半处),
        // 在 Mac 上直接跑 iPad 版时还会收不到抬起(上游 SDL #11131)。
        sdl2::hint::set("SDL_MOUSE_TOUCH_EVENTS", "0");
        // [2026-12-24 第二十轮] Windows:SDL 默认把系统输入法的候选框藏起来、等程序自己画,我们没画,改昵称、搜好友打中文时
        // 只能盲打。这个提示只有 Windows 认,窗口第一次拿到焦点时读一次,所以在建窗之前设。
        #[cfg(windows)]
        sdl2::hint::set("SDL_IME_SHOW_UI", "1");

        // SDL2 disables the screen saver by default, but iPhone OS enables
        // the idle timer that triggers sleep by default, so we turn it back on
        // here, and then the app can disable it if it wants to.
        video_ctx.enable_screen_saver();

        let scale_hack = options.scale_hack;
        // TODO: some apps specify their orientation in Info.plist, we could use
        // that here.
        let device_family = options.device_family.unwrap_or(DeviceFamily::iPhone);
        let device_orientation = options.initial_orientation;
        let fullscreen = options.fullscreen;
        let lock_aspect = options.lock_aspect;

        // [MoleWorld 智能分辨率] 建窗前把 CLI 分辨率选项(--logical-size / --fill-screen / --max-aspect)
        // 写进模块静态量,供 portrait_size / fs 宽图重定向 / viewport 等多路消费者读取。
        apply_cli_resolution(options.logical_size, options.fill_screen, options.max_aspect);
        set_ambient_fill(options.ambient_fill);

        // [MoleWorld 智能分辨率] --fill-screen:按目标屏(主显示器/真机设备屏)宽高比
        // 【自动】算 guest 逻辑屏,实现"物理满屏不黑边、不拉伸"——guest winSize 与屏幕同比例(钳制后)
        // → 世界场景(村庄/岛)扩视野铺满 + winSize 相对 UI 自动重锚,无 letterbox。短边按 device-family
        // 固定(iPad=768/iPhone=320),长边按屏宽高比缩放并夹在 [4:3, max_aspect](见 compute_fill_portrait)。
        // 仅当未显式指定 guest 逻辑屏(--logical-size)时生效(显式优先)。结果存
        // AUTO_PORTRAIT,供 portrait_size(ui_screen bounds + 窗口尺寸都走它)读取。默认(不请求)零回归。
        if fill_screen_requested() && guest_portrait_override().is_none() {
            // [2026-10-24 iPhone Duo] iOS 优先按当前 window scene 的尺寸算(SDL 补丁 MoleWorld_UIKit_GetActiveSceneSize):
            // display_bounds(0) 是 UIScreen.mainScreen,iPhone Duo 展开时它可能仍是外屏(1.455),按它算的逻辑比例画到内屏(1.42)
            // 上下会多出两条边。其它平台与取不到场景时照旧用主显示器。
            #[cfg(target_os = "ios")]
            let scene_size: Option<(u32, u32)> = ios_scene_size();
            #[cfg(target_os = "ios")]
            log!(
                "[MOLE-RES] iOS 取屏:当前场景 {:?},主显示器 {:?}(铺屏比例优先按场景算)",
                scene_size,
                video_ctx.display_bounds(0).ok().map(|db| db.size())
            );
            #[cfg(not(target_os = "ios"))]
            let scene_size: Option<(u32, u32)> = None;
            if let Some((dw, dh)) = scene_size
                .or_else(test_canvas)
                .or_else(|| video_ctx.display_bounds(0).ok().map(|db| db.size()))
            {
                let dh = if is_narrow_window(&video_ctx, dw, dh) { dw * 3 / 4 } else { dh };
                set_auto_portrait(device_family, dw, dh, "屏");
            }
        }

        let mut window = if Self::rotatable_fullscreen() {
            // Without this, SDL will force fullscreen mode to be portrait.
            set_sdl2_orientation(device_orientation);
            let screen_size = video_ctx.display_bounds(0).unwrap().size();
            let (width, height) = rotate_fullscreen_size(device_orientation, screen_size);
            // [MoleWorld 智能分辨率·第三层] MOLE_HIDPI=1:iOS 开 allow_highdpi → SDL drawable_size 变
            // 【设备原生像素】(否则真机上 drawable=点尺寸,游戏只画点分辨率再被 iOS 整屏上采样=糊)。
            // viewport()/触摸映射全基于 drawable_size 自动跟随。仅 iOS/Android 全屏路径,Mac 走 else 窗口
            // 路径不受影响(铁律:iOS 渲染改动不污染 Mac)。env 门控,默认不开,真机 opt-in 实测。
            let mut wb = video_ctx.window(title, width, height);
            // [2026-12-24 第二十轮] 用「桌面全屏」而不是独占全屏:独占全屏要按建窗时的尺寸去匹配显示模式,切后台、锁屏、
            // 折叠屏开合回来时屏幕尺寸对不上就匹配失败,全屏样式不再补上,状态栏、导航栏一直留在画面上。
            wb.fullscreen_desktop().opengl();
            // [同步 iOS 2026-09-16] 移植自 iOS 分支 c9ad2b6:真机默认开高 DPI(原生像素呈现,画面清晰),MOLE_HIDPI=0 可关;
            // 其它平台(安卓全屏)保持环境变量 opt-in。iOS 没有环境变量,沿用 env 门控会退回点分辨率而变糊。
            let hidpi = std::env::var("MOLE_HIDPI")
                .map(|v| v != "0")
                .unwrap_or(cfg!(target_os = "ios"));
            if hidpi {
                wb.allow_highdpi();
                log!("[MOLE-RES] HiDPI 开启(allow_highdpi):drawable=设备原生像素");
            }
            let built = wb.build().unwrap();
            // [2026-10-06 第九轮 R9-B4] 记一行物理屏与画布尺寸。玩家日志证实多台手机的画布比物理屏窄约 3.8%(系统让开挖孔),
            // [2026-12-24 第二十轮] 所以画面改成伸进挖孔一侧铺满(MainActivity.extendIntoCutout),逻辑屏改按画布算
            // (建好 Window 之后的 fit_logical_screen_to_canvas):仍被系统让位、信箱窗口、分屏启动时也不变形。
            #[cfg(target_os = "android")]
            {
                let phys = screen_size;
                let win = built.size();
                let draw = built.drawable_size();
                let phys_l = (phys.0.max(phys.1), phys.0.min(phys.1));
                let draw_l = (draw.0.max(draw.1), draw.0.min(draw.1));
                let squash = if draw_l.0 > 0 && draw_l.1 > 0 && phys_l.1 > 0 {
                    (phys_l.0 as f64 / phys_l.1 as f64) / (draw_l.0 as f64 / draw_l.1 as f64)
                } else {
                    1.0
                };
                log!(
                    "[MOLE-RES] 安卓 物理屏 {}x{},画布 window.size() {}x{} / drawable_size() {}x{};物理屏宽高比 ÷ 画布宽高比 = {:.4}{}",
                    phys.0, phys.1, win.0, win.1, draw.0, draw.1, squash,
                    if (squash - 1.0).abs() > 0.005 {
                        "(系统没把整块屏给我们:刘海让位、信箱窗口或分屏)"
                    } else {
                        ""
                    }
                );
            }
            built
        } else if fullscreen {
            let (width, height) = video_ctx.display_bounds(0).unwrap().size();
            let window = video_ctx
                .window(title, width, height)
                .fullscreen_desktop()
                .opengl()
                .build()
                .unwrap();
            window
        } else {
            let (width, height) = test_canvas()
                .unwrap_or_else(|| size_for_orientation(device_family, device_orientation, scale_hack));
            // [MoleWorld] 窗口可自由改变大小、拉伸适配屏幕(用户要求)。.resizable()
            // 开放拖拽缩放;set_minimum_size 防止缩到 0。画面缩放在 viewport() 里按窗口
            // 实际 drawable_size 算(自由拉伸铺满),触摸映射沿用 viewport() 自动跟随。
            let mut builder = video_ctx.window(title, width, height);
            builder.position_centered().resizable().opengl();
            // [MoleWorld iOS] 开 high-DPI。否则 SDL 的 iOS GL view backing 只有【点】尺寸
            // (如 956×440),游戏帧 present 上去后由 CoreAnimation 放大到原生像素(2868×1320,
            // 3×)= 糊。开了之后 view backing = 原生像素,drawable_size() 返回像素,present 在原生
            // 分辨率出帧 = 清晰。触摸走 finger 路径(归一化坐标 × drawable_size),自动跟随像素
            // 尺寸,viewport()/present/touch 都基于 drawable_size 一致,无需额外改。桌面不开。
            #[cfg(target_os = "ios")]
            builder.allow_highdpi();
            // [2026-10-06] iPad 隐藏状态栏:iOS 不走 rotatable_fullscreen,走这条普通窗口分支,窗口既不是全屏也不是无边框。
            // SDL 的 -[SDL_uikitviewcontroller prefersStatusBarHidden](SDL_uikitviewcontroller.m:207-211)只在
            // FULLSCREEN|BORDERLESS 时返回 YES,UIKit_CreateWindow(SDL_uikitwindow.m:206-211)也按同一标志设 statusBarHidden;
            // iPhone 横屏时系统默认不显示状态栏所以没露馅,iPad 横屏照常显示,时间/电量叠在游戏画面顶上。
            // 加无边框标志即可隐藏;iOS 上 SDL 的视图帧本来就是整块 UIWindow(UIKit_ComputeViewFrame 不扣状态栏),画面与触摸
            // 换算不变。原版 iPad 也不显示状态栏(游戏 Info.plist UIStatusBarHidden = true)。
            // 无边框在 SDL 默认还会把屏幕边缘系统手势全部延迟(preferredScreenEdgesDeferringSystemGestures 返回 UIRectEdgeAll,
            // 回主屏、控制中心都要划两次);设 SDL_IOS_HIDE_HOME_INDICATOR=1:主屏指示条闲置时自动隐藏,手势照常一次生效。
            #[cfg(target_os = "ios")]
            {
                builder.borderless();
                sdl2::hint::set("SDL_IOS_HIDE_HOME_INDICATOR", "1");
            }
            let mut window = builder.build().unwrap();
            window.set_minimum_size(256, 192).ok();
            #[cfg(not(any(target_os = "ios", target_os = "android")))]
            fit_window_into_usable_area(&video_ctx, &mut window);
            window
        };
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        stop_idle_text_input();
        #[cfg(target_os = "ios")]
        ios_touch_cancel::install();

        if env::consts::OS == "android" {
            // Sanity check
            let gl_attr = video_ctx.gl_attr();
            debug_assert_eq!(gl_attr.context_profile(), sdl2::video::GLProfile::GLES);
            debug_assert_eq!(gl_attr.context_version(), (1, 1));
        }

        if let Some(icon) = icon {
            window.set_icon(surface_from_image(&icon));
        }

        let event_pump = sdl_ctx.event_pump().unwrap();

        let controller_ctx = sdl_ctx.game_controller().unwrap();

        let sensor_ctx = sdl_ctx.sensor().unwrap();

        #[cfg(target_os = "macos")]
        let max_height = window.size().1;

        let mut window = Window {
            _sdl_ctx: sdl_ctx,
            video_ctx,
            window,
            event_pump,
            event_queue: VecDeque::new(),
            last_polled: Instant::now() - Duration::from_secs(1),
            high_priority_event: None,
            enable_event_polling: true,
            backgrounded: false,
            #[cfg(target_os = "macos")]
            max_height,
            #[cfg(target_os = "macos")]
            viewport_y_offset: 0,
            fullscreen,
            scale_hack,
            lock_aspect,
            internal_gl_ins: None,
            splash_image: launch_image,
            default_framebuffer: 0,
            default_renderbuffer: 0,
            device_family,
            device_orientation,
            controller_ctx,
            controllers: Vec::new(),
            dpad_state: DpadState {
                left: false,
                right: false,
                up: false,
                down: false,
                active: false,
            },
            stick_active: false,
            sensor_ctx,
            accelerometer: None,
            gyroscope: None,
            tilt: motion::Tilt::default(),
            virtual_cursor_last: None,
            virtual_cursor_last_unsticky: None,
            virtual_accelerometer_last: None,
            pinch: None,
            mouse_left_down: false,
            mouse_drag: None,
            touch_drag: HashMap::new(),
            window_minimized: false,
            on_main_stack: true,
        };

        // Set up OpenGL ES context used for splash screen and app UI rendering
        // (see src/frameworks/core_animation/composition.rs). OpenGL ES is used
        // because SDL2 won't let us use more than one graphics API in the same
        // window, and we also need OpenGL ES for the app's own rendering.
        let mut gl_ins = create_gles1_ctx_no_parent_stack(&mut window, options);
        // [补完 2026-09-15] 消除 "value assigned is never read" 告警:两个变量在下面的块里一定会被赋值,
        // 原先的初值 0 从来没被读过;改成延迟初始化(只赋值一次,也就不需要 mut),各平台取值不变。
        let window_default_fbo: crate::gles::gles11_raw::types::GLuint;
        let window_default_rbo: crate::gles::gles11_raw::types::GLuint;
        {
            let mut gl_ctx = gl_ins.make_current(&mut window);
            let desc = unsafe { gl_ctx.driver_description() };
            log!("Driver info: {}", desc);
            // [MoleWorld] 缓存给「关于」页用(此刻上下文 current,glGetString 安全)。
            crate::mole_sysinfo::set_gpu_desc(desc);
            // [crash log] GPU 已缓存、游戏版本已在 main 缓存 → 输出一次完整运行诊断块,
            // 方便用户贴日志时一眼看清「什么机器 / 什么系统 / 什么版本」。
            echo!("{}", crate::mole_sysinfo::diag_block());
            // [MoleWorld iOS] 此刻 SDL 刚 make_current、把窗口的 viewFramebuffer 留作当前绑定,
            // 抓它作为窗口默认 framebuffer。桌面/安卓=0,iOS=CAEAGLLayer 的非 0 FBO。
            let mut fbo: crate::gles::gles11_raw::types::GLint = 0;
            let mut rbo: crate::gles::gles11_raw::types::GLint = 0;
            unsafe {
                gl_ctx.GetIntegerv(crate::gles::gles11_raw::FRAMEBUFFER_BINDING_OES, &mut fbo);
                gl_ctx.GetIntegerv(crate::gles::gles11_raw::RENDERBUFFER_BINDING_OES, &mut rbo);
            }
            window_default_fbo = fbo as _;
            window_default_rbo = rbo as _;
        }
        window.default_framebuffer = window_default_fbo;
        window.default_renderbuffer = window_default_rbo;
        // [2026-09-16] B-08 前缀从 [ios-present] 改成 [present]:这行没有 cfg 门控,全平台都打(桌面/安卓值为 0),
        // 不是 iOS 专属;仍保留这一行,因为排查 iOS 真机 present 黑屏要看这个非 0 的默认 FBO。
        log!("[present] SDL 窗口默认 framebuffer={} renderbuffer={}", window_default_fbo, window_default_rbo);
        window.internal_gl_ins = Some(gl_ins);
        // [2026-10-24] 起拖阈值要等 GL 视图建好再算:iOS 上建窗后、GL 上下文创建前 SDL_GL_GetDrawableSize 返回的是【点】
        // (iPhone 17 Pro 为 874×402),按像素 DPI 一除阈值被放大 3 倍、一律截到上限 24 点;此时才是原生像素(2622×1206)。
        // [2026-12-24 第二十轮] 安卓:画布落定(最多等 1 秒)再定起拖阈值和逻辑屏、画启动图。尺寸由界面线程即时更新,
        // 这里只等,不取事件。
        #[cfg(target_os = "android")]
        {
            let started = Instant::now();
            while window.canvas_in_transition() && started.elapsed() < Duration::from_secs(1) {
                std::thread::sleep(Duration::from_millis(10));
            }
            log!(
                "[MOLE-RES] 画布落定,等了 {}ms:{:?}",
                started.elapsed().as_millis(),
                window.drawable_size()
            );
        }
        window.refresh_touch_drag_slop();
        window.fit_logical_screen_to_canvas();

        if window.splash_image.is_some() {
            window.display_splash();
        }

        window
    }

    /// Poll for events from the OS. This needs to be done reasonably often
    /// (60Hz is probably fine) so that the host OS doesn't consider touchHLE
    /// to be unresponsive. Note that events are not returned by this function,
    /// since we often need to defer actually handling them.
    ///
    /// Since polling can be quite expensive, this function will skip it if it
    /// was called too recently.
    pub fn poll_for_events(&mut self, options: &Options) {
        assert!(self.on_main_stack);
        let now = Instant::now();
        // poll roughly twice per frame to try to avoid missing frames sometimes
        if now.duration_since(self.last_polled) < Duration::from_secs_f64(1.0 / 120.0) {
            return;
        }
        self.last_polled = now;

        // [2026-10-06 第九轮 R9-B1] 系统自己收起了屏幕键盘(安卓返回键 → SDLActivity DummyEdit.onKeyPreIme →
        // onNativeKeyboardFocusLost → SDL_StopTextInput;iPad 键盘右下角收起键 → keyboardWillHide: → SDL_StopTextInput),
        // touchHLE 不知情,文本输入标志会一直停在 true(物理 T 键被当字符、滚轮捏合被挡)。这里只做单向同步:标志为 true
        // 而 SDL 已不在文本输入时把标志清掉。绝不能直接用 SDL_IsTextInputActive() 赋值——桌面 SDL_VideoInit 在没有屏幕
        // 键盘时默认开着文本输入(SDL_video.c:555-556),直接赋值会让桌面标志恒为 true。输入框本身的第一响应者不动,
        // 再点同一个框时由 -[UITextField becomeFirstResponder] 的早退分支重新 start_text_input 弹出键盘。
        if MOLE_TEXT_INPUT_ACTIVE.load(std::sync::atomic::Ordering::Relaxed)
            && unsafe { sdl2_sys::SDL_IsTextInputActive() } == sdl2_sys::SDL_bool::SDL_FALSE
        {
            MOLE_TEXT_INPUT_ACTIVE.store(false, std::sync::atomic::Ordering::Relaxed);
            log!("[文本输入] 系统收起了键盘(返回键 / 收起键),同步清掉文本输入标志");
        }

        // [2026-10-04 第八轮 R8-D4] 终端关掉(SIGHUP)、Windows 注销/关机置的退出请求,见 HOST_QUIT_REQUESTED。
        if HOST_QUIT_REQUESTED.swap(false, std::sync::atomic::Ordering::SeqCst) {
            log!("[生命周期] 宿主要求结束进程(终端关闭 / 注销 / 关机),按关闭窗口处理:先存档再退出");
            self.event_queue.push_back(Event::Quit);
        }

        fn transform_input_coords(
            window: &Window,
            (in_x, in_y): (f32, f32),
            independent_of_viewport: bool,
        ) -> (f32, f32) {
            let (vx, vy, vw, vh) = if independent_of_viewport {
                let (width, height) = size_for_orientation(
                    window.device_family,
                    window.device_orientation,
                    NonZeroU32::new(1).unwrap(),
                );
                (0, 0, width, height)
            } else {
                window.viewport()
            };
            // normalize to unit square centred on origin
            let x = (in_x - vx as f32) / vw as f32 - 0.5;
            let y = (in_y - vy as f32) / vh as f32 - 0.5;
            // rotate
            let matrix = window.rotation_matrix().inverse().unwrap();
            let [x, y] = matrix.transform([x, y]);
            // back to pixels
            let (out_w, out_h) = window.size_unrotated_unscaled();
            let out_x = (x + 0.5) * out_w as f32;
            let out_y = (y + 0.5) * out_h as f32;
            // Round to match touch precision of official devices.
            let out = (out_x.round(), out_y.round());
            out
        }
        fn transform_virt_accel_coords(window: &Window, (in_x, in_y): (i32, i32)) -> (f32, f32) {
            let (_, _, vw, vh) = window.viewport();
            let out_x = ((in_x as f32 / vw as f32) * 2.0 - 1.0).clamp(-1.0, 1.0);
            let out_y = ((in_y as f32 / vh as f32) * 2.0 - 1.0).clamp(-1.0, 1.0);
            (out_x, out_y)
        }
        fn translate_button(button: sdl2::controller::Button) -> Option<crate::options::Button> {
            match button {
                sdl2::controller::Button::DPadLeft => Some(crate::options::Button::DPadLeft),
                sdl2::controller::Button::DPadUp => Some(crate::options::Button::DPadUp),
                sdl2::controller::Button::DPadRight => Some(crate::options::Button::DPadRight),
                sdl2::controller::Button::DPadDown => Some(crate::options::Button::DPadDown),
                sdl2::controller::Button::Start => Some(crate::options::Button::Start),
                sdl2::controller::Button::A => Some(crate::options::Button::A),
                sdl2::controller::Button::B => Some(crate::options::Button::B),
                sdl2::controller::Button::X => Some(crate::options::Button::X),
                sdl2::controller::Button::Y => Some(crate::options::Button::Y),
                sdl2::controller::Button::LeftShoulder => {
                    Some(crate::options::Button::LeftShoulder)
                }
                _ => None,
            }
        }
        fn finger_absolute_coords(window: &Window, (x, y): (f32, f32)) -> (f32, f32) {
            let (screen_width, screen_height) = window.window.drawable_size();
            (screen_width as f32 * x, screen_height as f32 * y)
        }
        /// [扫描修 2026-09-15] F12-2:结束进行中的滚轮捏合。两根虚拟手指放进同一个事件一起结束:
        /// 游戏 processTouch:withType: 对“触点数 ≥2 且不是移动”的事件直接返回,不会被当成点击
        /// (若分两次结束,后结束的那根会以单指身份走点击/拖动分支)。
        /// [复核修 2026-09-15] R1-3:改用 TouchesCancel 结束,不再用 TouchesUp。两指落在 cocos2d 目标代理上时
        /// (HUD 的 CCMenu 按钮、可点物件),CCTouchDispatcher 让代理认领并吞掉其中一根,游戏只收到单指;
        /// 以抬起结束会走 -[CCMenu ccTouchEnded:withEvent:]@0x2ceac8 → [selectedItem activate](误点按钮),
        /// 剩下那根单指走 processTouch:withType:2 → ObjSelector/ActorManager 的 touchEnd(误点建筑/角色)。
        /// 取消走 -[EAGLView touchesCancelled:withEvent:]@0x2f7750 → CCTouchDispatcher 类型 3:
        /// -[CCMenu ccTouchCancelled:withEvent:]@0x2ceb10 只 unselected;VillageLayer@0x3558c/InGameLayer@0x2403f8
        /// 以 processTouch:withType:3 进 GameManager/NewGameManager,各子处理器只对类型 2 做点击。
        /// [复核修 2026-09-15] R1-3 返修:游戏里有几个目标代理不认取消(没有 ccTouchCancelled:withEvent:),
        /// 却在 ccTouchBegan: 置门控、只在 ccTouchEnded: 清零(OutputHanlder.state_、TreasureRewardLayer /
        /// FinalRewardAnimation._touchState),被取消后门控永远停在 1,产出图标 / 奖励层再也点不动;村庄
        /// ObjSelector 的 isMoved/isSelected 也会残留,下一次点建筑丢一次。这些收尾放在
        /// frameworks/uikit/ui_touch.rs 的 handle_touches_cancelled(发取消前清门控、发完清 ObjSelector 残留),
        /// 这里仍然以取消结束,不回退成抬起(抬起会让 CCMenu 误点按钮)。
        fn end_wheel_pinch(window: &mut Window, reason: &str) {
            if let Some(p) = window.pinch.take() {
                log!(
                    "[滚轮捏合] 结束双指(取消,{}),最终间距 {}pt",
                    reason,
                    p.half * 2.0
                );
                window
                    .event_queue
                    .push_back(Event::TouchesCancel(p.touch_map()));
            }
        }
        /// [扫描修 2026-09-15] F12-2:以光标为中心算一段新捏合手势的初始状态。
        /// 中点先走 transform_input_coords(与左键点击同一条变换,自动适配窗口拉伸、
        /// --fill-screen/--logical-size、letterbox 与旋转),两指偏移直接在 guest 点空间里加,
        /// 与窗口缩放倍率无关。画面太小或坐标异常(如最小化时视口为 0)返回 None,不合成。
        fn begin_wheel_pinch(window: &Window, cursor: Coords, now: Instant) -> Option<PinchState> {
            let (gw, gh) = window.size_unrotated_unscaled();
            let (gw, gh) = (gw as f32, gh as f32);
            let (_, _, vw, vh) = window.viewport();
            if gw < 4.0 || gh < 4.0 || vw == 0 || vh == 0 {
                return None;
            }
            let c = transform_input_coords(window, cursor, false);
            // 窗口水平方向对应 guest 坐标系的哪根轴:取光标右侧一段位移做差(横屏时是 guest 的 y 轴)。
            let probe = transform_input_coords(
                window,
                (cursor.0 + (vw as f32 / 4.0).max(8.0), cursor.1),
                false,
            );
            if !(c.0.is_finite() && c.1.is_finite() && probe.0.is_finite() && probe.1.is_finite()) {
                return None;
            }
            let (dx, dy) = (probe.0 - c.0, probe.1 - c.1);
            let axis: Coords = if dx.abs() >= dy.abs() {
                (if dx < 0.0 { -1.0 } else { 1.0 }, 0.0)
            } else {
                (0.0, if dy < 0.0 { -1.0 } else { 1.0 })
            };
            let along_x = axis.0 != 0.0;
            // 沿捏合轴:中点离边缘至少 PINCH_EDGE_MARGIN(画面不够大时取一半),给张开留余量;
            // 另一根轴只保证不出画面。结果取整,保证两指坐标都是整数点。
            let clamp_along = |v: f32, dim: f32| -> f32 {
                let margin = PINCH_EDGE_MARGIN.min((dim / 2.0 - 1.0).floor()).max(0.0);
                v.clamp(margin, (dim - 1.0 - margin).max(margin)).round()
            };
            let clamp_cross = |v: f32, dim: f32| -> f32 { v.clamp(1.0, dim - 2.0).round() };
            let center: Coords = if along_x {
                (clamp_along(c.0, gw), clamp_cross(c.1, gh))
            } else {
                (clamp_cross(c.0, gw), clamp_along(c.1, gh))
            };
            let (pos, dim) = if along_x {
                (center.0, gw)
            } else {
                (center.1, gh)
            };
            // 两指都不越出画面:最大半间距受中点到两侧边缘的较近距离限制。
            let max_half = PINCH_HALF_MAX.min(pos.min(dim - 1.0 - pos).floor());
            if max_half < PINCH_HALF_MIN + 1.0 {
                return None;
            }
            Some(PinchState {
                center,
                axis,
                half: PINCH_HALF_START.min(max_half),
                max_half,
                pending: 0.0,
                last_input: now,
            })
        }
        /// [扫描修 2026-09-15] F12-2:一个滚轮事件(鼠标一格,或触控板的一段小数增量)→ 虚拟双指捏合。
        /// 状态机:没有进行中的手势时,两根虚拟手指放进同一个 TouchesDown 一起按下(游戏对 ≥2 指的
        /// 按下事件直接返回,不会误判点击);之后每次滚动只发 TouchesMove(半间距按增量变化);
        /// 滚轮停下 PINCH_IDLE_TIMEOUT 后由 poll_for_events 末尾统一结束([复核修 2026-09-15] R1-3:
        /// 以 TouchesCancel 结束,见 end_wheel_pinch)。已按下的虚拟手指绝不再发 Down。
        fn handle_wheel_pinch(window: &mut Window, notches_int: i32, notches_precise: f32) {
            // 不处理的情形:正在输入文字 / 修改器菜单打开(uikit.rs 会把 Down 当成点菜单)。
            if MOLE_TEXT_INPUT_ACTIVE.load(std::sync::atomic::Ordering::Relaxed)
                || crate::mole_menu::is_open()
            {
                return;
            }
            let mouse = window.event_pump.mouse_state();
            // 左键拖动中收到滚轮:直接忽略(否则鼠标手指 + 两根虚拟手指 = 三指)。
            if window.mouse_left_down && mouse.left() {
                return;
            }
            let raw = if notches_precise != 0.0 && notches_precise.is_finite() {
                notches_precise
            } else {
                notches_int as f32
            };
            let raw = raw.clamp(-PINCH_MAX_NOTCHES_PER_EVENT, PINCH_MAX_NOTCHES_PER_EVENT);
            if raw == 0.0 {
                return;
            }
            let mut cursor = (mouse.x() as f32, mouse.y() as f32);
            // [2026-11-07] 诊断注入 fwheel 指定的光标位置(归一化,窗口左上为原点),见 mole_diag。
            if let Some((nx, ny)) = crate::mole_diag::take_wheel_cursor_override() {
                let (w, h) = window.window.size();
                cursor = (nx * w as f32, ny * h as f32);
            }
            // [2026-11-07 第十九轮] 每个滚轮事件都交给 uikit 试着滚动光标下的列表(见 Event::WheelScroll);
            // 光标在列表上时下面合成的虚拟双指会被 ui_touch 的 wheel_pinch_allowed_for 挡下,两者不会同时生效。
            // 方向不受 wheel_pinch_inverted(那是缩放方向的个人设置)影响。
            let at = transform_input_coords(window, cursor, false);
            window.event_queue.push_back(Event::WheelScroll(at, raw));
            // 地图缩放(虚拟双指)受开关控制。
            if !wheel_pinch_enabled() {
                return;
            }
            let delta = if wheel_pinch_inverted() { -raw } else { raw };
            let now = Instant::now();
            if window.pinch.is_none() {
                let Some(p) = begin_wheel_pinch(window, cursor, now) else {
                    return;
                };
                log!(
                    "[滚轮捏合] 按下双指:中点 {:?} 轴 {:?} 间距 {}pt",
                    p.center,
                    p.axis,
                    p.half * 2.0
                );
                window
                    .event_queue
                    .push_back(Event::TouchesDown(p.touch_map()));
                window.pinch = Some(p);
            }
            let p = window.pinch.as_mut().unwrap();
            p.last_input = now;
            p.pending += delta * PINCH_HALF_PER_NOTCH;
            let step = p.pending.trunc();
            if step == 0.0 {
                return;
            }
            p.pending -= step;
            let new_half = (p.half + step).clamp(PINCH_HALF_MIN, p.max_half);
            if new_half == p.half {
                // 已到最大/最小间距:抬起双指,下一次滚动从初始间距重新按下(重握),实现连续缩放。
                // 游戏按相邻两次间距之比缩放,重握不会让画面跳变。
                end_wheel_pinch(window, "间距到头,重握");
                return;
            }
            p.half = new_half;
            let map = p.touch_map();
            log_dbg!("[滚轮捏合] 移动:间距 {}pt", new_half * 2.0);
            window.event_queue.push_back(Event::TouchesMove(map));
        }

        let mut controller_updated = false;
        // [扫描修 2026-09-15] F12-3:只有桌面窗口才把最小化/还原翻译成事件(见循环里的 E::Window 分支)。
        let desktop_window = !Self::rotatable_fullscreen() && !cfg!(target_os = "ios");
        // event_pump doesn't have a method to peek on events
        // so, we keep track of an unconsumed one from a previous loop iteration
        // FIXME: use peek_event() from even_subsystem
        let mut previous_event: Option<sdl2::event::Event> = None;
        while self.enable_event_polling {
            use sdl2::event::Event as E;
            let event = if let Some(e) = previous_event.take() {
                match e {
                    E::Unknown { .. } => (),
                    _ => log_dbg!("Consuming previous event: {:?}", e),
                }
                e
            } else if let Some(e) = self.event_pump.poll_event() {
                match e {
                    E::Unknown { .. } => (),
                    _ => log_dbg!("Consuming new event: {:?}", e),
                }
                e
            } else {
                break;
            };

            // Virtual accelerometer
            match event {
                E::MouseButtonDown {
                    x,
                    y,
                    mouse_btn: MouseButton::Right,
                    ..
                } => {
                    let (x, y) = transform_virt_accel_coords(self, (x, y));
                    self.virtual_accelerometer_last = Some((x, y, true));
                }
                E::MouseMotion {
                    x, y, mousestate, ..
                } if mousestate.right() => {
                    let (x, y) = transform_virt_accel_coords(self, (x, y));
                    self.virtual_accelerometer_last = Some((x, y, true));
                }
                E::MouseButtonUp {
                    x,
                    y,
                    mouse_btn: MouseButton::Right,
                    ..
                } => {
                    let (x, y) = transform_virt_accel_coords(self, (x, y));
                    self.virtual_accelerometer_last = Some((x, y, false));
                }
                // [MoleWorld] 窗口缩放事件:
                // ① 锁比例(仅显式 --lock-aspect):把【窗口本身】约束回 guest 宽高比,拖拽时窗口
                //    始终保持游戏比例,自由铺满即等比不变形无黑边。★注意:这条走 set_size,而 macOS
                //    上 set_size 会触发 framebuffer=max(新,旧) 怪癖 → 缩小窗口后 drawable 错乱、UI 错位;
                //    故【不再】给 --fill-screen/--logical-size 等定制尺寸自动开这条(那会让"resize 后 UI
                //    错位")。定制尺寸想要"无黑边完美填满"请用 --fullscreen(全屏无 resize/无 set_size/
                //    无怪癖,guest 比例=屏比例 → 铺满不变形);windowed 定制尺寸走 viewport 自由铺满
                //    (填满无黑边,仅当把窗口拖成很不同的比例时才轻微拉伸,不会 UI 错位)。
                // ② macOS framebuffer y-offset 补偿(仅 --lock-aspect 的 set_size 路径需要)。
                // push_back 那个 match 对 Window 事件走 `_ => continue` 不入队,故此处只做副作用。
                E::Window {
                    win_event:
                        sdl2::event::WindowEvent::SizeChanged(w, h)
                        | sdl2::event::WindowEvent::Resized(w, h),
                    ..
                } => {
                    // [2026-10-24] 画布尺寸变了(iPhone Duo 开合、窗口缩放)→ 按新画布重算触屏起拖阈值(只在安卓/iOS 生效)。
                    self.refresh_touch_drag_slop();
                    // [2026-10-29] 手机上记一笔画布尺寸变化(iPhone Duo 展开/合上、安卓折叠屏开合),真机排查开合问题时能对上时间点。
                    // SizeChanged 与 Resized 常成对到达,同一尺寸只记一次。
                    if system_sized_canvas() {
                        self.fit_logical_screen_to_canvas();
                        self.log_canvas_size_change();
                    }
                    // 仅显式 --lock-aspect(且非全屏)才 set_size 锁窗口比例。
                    if self.lock_aspect
                        && !self.fullscreen
                        && !Self::rotatable_fullscreen()
                        && w > 0
                        && h > 0
                    {
                        let (app_w, app_h) = size_for_orientation(
                            self.device_family,
                            self.device_orientation,
                            self.scale_hack,
                        );
                        // 取宽/高两方向里更大的缩放比 → 窗口跟随主拖拽方向、保持 app 比例。
                        let scale = (w as f32 / app_w as f32)
                            .max(h as f32 / app_h as f32)
                            .max(0.15);
                        let tw = ((app_w as f32 * scale).round() as u32).max(1);
                        let th = ((app_h as f32 * scale).round() as u32).max(1);
                        // set_size 会再触发一次 resize;约束已满足时不再 set,避免抖动/死循环。
                        if (tw, th) != self.window.size() {
                            let _ = self.window.set_size(tw, th);
                        }
                    }
                    #[cfg(target_os = "macos")]
                    {
                        let (_, fh) = self.window.size();
                        self.max_height = self.max_height.max(fh);
                        self.viewport_y_offset = self.max_height - fh;
                    }
                }
                _ => {}
            }

            // [扫描修 2026-09-15] F12-2 / F12-3:需要一次推入多个事件、或只改状态的输入先在这里处理。
            // (下面 `self.event_queue.push_back(match …)` 的匹配臂里不能再往队列里推事件。)
            match event {
                E::MouseButtonDown {
                    mouse_btn: MouseButton::Left,
                    ..
                } => {
                    self.mouse_left_down = true;
                    // 左键按下前先抬起虚拟双指,避免与鼠标手指叠成三指。
                    end_wheel_pinch(self, "左键按下");
                }
                E::MouseButtonUp {
                    mouse_btn: MouseButton::Left,
                    ..
                } => {
                    self.mouse_left_down = false;
                }
                E::KeyDown {
                    keycode: Some(sdl2::keyboard::Keycode::T),
                    repeat: false,
                    ..
                } if !MOLE_TEXT_INPUT_ACTIVE.load(std::sync::atomic::Ordering::Relaxed) => {
                    // 菜单打开后 uikit.rs 会吞掉 Move/Up,先抬起虚拟双指,免得游戏里残留按住的触点。
                    end_wheel_pinch(self, "切换修改器菜单");
                }
                E::MouseWheel { y, precise_y, .. } => {
                    handle_wheel_pinch(self, y, precise_y);
                    continue;
                }
                // F12-3:窗口最小化/隐藏 → WindowMinimized;还原/显示/最大化 → WindowRestored。
                // 只在状态真正变化时发一次(Hidden+Minimized、Shown+Restored 常成对出现;启动时的
                // Shown 与普通最大化因此不会误发)。普通失焦(FocusLost)不发:点一下别的窗口就暂停、
                // 停音乐太打扰。只在桌面发:安卓/iOS 切后台走 AppWillEnterBackground(安卓挂起、iOS 暂停,
                // 两条路径都自己发失活回调),在这里再发只会重复。
                // [补完 2026-09-15] 注释更新:安卓切后台已从"直接退出"改为挂起等回前台(suspend_until_foreground)。
                // [同步 2026-09-24] iOS 也不再退出:失活只暂停,真进后台由 AppDidEnterBackground 先关 GL 闸门。
                E::Window {
                    win_event:
                        sdl2::event::WindowEvent::Minimized | sdl2::event::WindowEvent::Hidden,
                    ..
                } => {
                    if desktop_window && !self.window_minimized {
                        end_wheel_pinch(self, "窗口最小化");
                        self.window_minimized = true;
                        log!("[窗口] 最小化/隐藏,发出 WindowMinimized");
                        self.event_queue.push_back(Event::WindowMinimized);
                    }
                    continue;
                }
                E::Window {
                    win_event:
                        sdl2::event::WindowEvent::Restored
                        | sdl2::event::WindowEvent::Shown
                        | sdl2::event::WindowEvent::Maximized,
                    ..
                } => {
                    if desktop_window && self.window_minimized {
                        self.window_minimized = false;
                        log!("[窗口] 还原/显示,发出 WindowRestored");
                        self.event_queue.push_back(Event::WindowRestored);
                    }
                    continue;
                }
                #[cfg(not(any(target_os = "ios", target_os = "android")))]
                E::Window {
                    win_event: sdl2::event::WindowEvent::FocusGained,
                    ..
                } => {
                    stop_idle_text_input();
                    continue;
                }
                // [2026-09-24 第四轮 K15 I1-8] 窗口失焦:丢掉鼠标起拖状态,不跨焦点沿用上一次按下的判定
                // (之后若左键仍按着移动,按原样下发;下一次按下重新开始判定)。窗口事件在下面的翻译里本来
                // 就走 `_ => continue` 不入队,这里 continue 不改变其它行为。
                E::Window {
                    win_event: sdl2::event::WindowEvent::FocusLost,
                    ..
                } => {
                    self.mouse_drag = None;
                    // [2026-10-05 第九轮 R9-B8] 触屏起拖状态同理清掉:之后仍按着的手指移动/抬起按原样下发。
                    // 失焦后仍可能先移动、再被系统取消。把暂存位移放回原本的位置，
                    // 后续的真实移动会按正常规则与它合并，不能等到取消时再补旧坐标。
                    let pending: HashMap<_, _> = self.touch_drag.drain()
                        .filter_map(|(id, drag)| {
                            drag.last.filter(|_| !drag.broke).map(|p| (FingerId::Touch(id), p))
                        })
                        .collect();
                    if !pending.is_empty() {
                        self.event_queue.push_back(Event::TouchesMove(pending));
                    }
                    // [2026-12-24 第二十轮] 安卓:划掉应用前先尽快存一次档,见 request_local_save_soon。
                    #[cfg(target_os = "android")]
                    crate::mole_items::request_local_save_soon();
                    continue;
                }
                _ => {}
            }

            // [2026-10-10 触摸 P0] 触屏越过起拖阈值时要先补发的中间点(见 touch_slop_move),在本次事件入队后插到它前面。
            let mut slop_prefix: HashMap<FingerId, Coords> = HashMap::new();
            self.event_queue.push_back(match event {
                E::Quit { .. } => Event::Quit,
                E::MouseButtonDown {
                    x,
                    y,
                    mouse_btn: MouseButton::Left,
                    ..
                } => {
                    let coords = transform_input_coords(self, (x as f32, y as f32), false);
                    log_dbg!("INPUT MouseButtonDown x {}, y {}, coords {:?}", x, y, coords);
                    // [2026-09-24 第四轮 K15 I1-8] 记下按下点,开始本次按下的起拖判定(每次按下都重置)。
                    self.mouse_drag = Some(MouseDragState {
                        down: coords,
                        broke: false,
                        last: None,
                        down_at: Instant::now(),
                    });
                    Event::TouchesDown(HashMap::from([(FingerId::Mouse, coords)]))
                }
                E::MouseMotion {
                    x, y, mousestate, ..
                } if mousestate.left() => {
                    let coords = transform_input_coords(self, (x as f32, y as f32), false);
                    log_dbg!("INPUT MouseMotion x {}, y {}, coords {:?}", x, y, coords);
                    // [2026-09-24 第四轮 K15 I1-8] 一次性起拖阈值:还没越过阈值时,离按下点不足阈值的移动
                    // 不入队(也不更新按下点),游戏收不到 Move,ObjSelector.isMoved 保持 0,点击不被
                    // -[ObjSelector touchEnd:] 的 0x4b2c8 吞掉;一旦越过就把【本帧真实坐标】作为第一个 Move
                    // 下发,此后本次按下内不再抑制。ui_touch 的 previous_location 是上一次下发的位置(即按下点),所以第一个 Move
                    // 的位移包含了被抑制的那几个点,地图平移不会永久少走这段距离,只是起拖晚了一点。
                    // mouse_drag 为 None(没看到按下,例如在窗口外按下再拖进来)时按原样下发。
                    // [2026-11-07 第十九轮 R19-E-2] 照触屏(5e8b429)补上:阈值内记下最后一个与按下点不同的坐标,越过阈值时先把它
                    // 作为一次移动补发(slop_prefix,插在本次移动之前)。切水果 -[TouchTrailLayer ccTouchMoved:...]@0x143e20 只拿下发的
                    // 采样点逐个 checkLists:touchPos:,从水果边缘起刀、阈值内就划出水果时,水果里的那个点以前被吞掉,这一刀落空。
                    let slop = mouse_drag_slop();
                    if let Some(drag) = self.mouse_drag.as_mut() {
                        if !drag.broke {
                            let (dx, dy) = (coords.0 - drag.down.0, coords.1 - drag.down.1);
                            if (dx * dx + dy * dy).sqrt() < slop {
                                if coords != drag.down {
                                    drag.last = Some(coords);
                                }
                                continue;
                            }
                            drag.broke = true;
                            if let Some(last) = drag.last.take() {
                                slop_prefix.insert(FingerId::Mouse, last);
                            }
                            log_dbg!(
                                "[鼠标起拖] 越过 {}pt 阈值,开始下发移动:按下点 {:?} → {:?}",
                                slop,
                                drag.down,
                                coords
                            );
                        }
                    }
                    Event::TouchesMove(HashMap::from([(FingerId::Mouse, coords)]))
                }
                E::MouseButtonUp {
                    x,
                    y,
                    mouse_btn: MouseButton::Left,
                    ..
                } => {
                    let coords = transform_input_coords(self, (x as f32, y as f32), false);
                    log_dbg!("INPUT MouseButtonUp x {}, y {}, coords {:?}", x, y, coords);
                    // [2026-09-24 第四轮 K15 I1-8] 本次按下结束,清掉起拖状态。没越过阈值(游戏一个 Move 也没收到)
                    // 时,抬起按【按下点】上报:游戏看到的是按下、抬起同点的原地点击,与无头注入的点击完全一致;
                    // 否则 UITouch 的 previous_location(按下点)与抬起点之间会凭空多出几点位移。
                    // 越过阈值的拖动按真实坐标抬起。
                    let coords = match self.mouse_drag.take() {
                        Some(MouseDragState { down, broke: false, .. }) => {
                            if down != coords {
                                log_dbg!(
                                    "[鼠标起拖] 未越过 {}pt 阈值,抬起按按下点 {:?} 上报(实际 {:?})",
                                    mouse_drag_slop(),
                                    down,
                                    coords
                                );
                            }
                            down
                        }
                        _ => coords,
                    };
                    Event::TouchesUp(HashMap::from([(FingerId::Mouse, coords)]))
                }
                E::ControllerDeviceAdded { which, .. } => {
                    self.controller_added(which);
                    continue;
                }
                E::ControllerDeviceRemoved { which, .. } => {
                    self.controller_removed(which);
                    continue;
                }
                // Note that accelerometer simulation with analog sticks is
                // handled with polling, rather than being event-based.
                E::ControllerButtonUp { button, .. } | E::ControllerButtonDown { button, .. } => {
                    controller_updated = true;
                    let Some(button) = translate_button(button) else {
                        continue;
                    };
                    // Called whenever a DPad direction is pressed or released
                    if (button == crate::options::Button::DPadLeft
                        || button == crate::options::Button::DPadUp
                        || button == crate::options::Button::DPadRight
                        || button == crate::options::Button::DPadDown)
                        && options.dpad_to_touch.is_some()
                    {
                        let Some((x, y, w, h)) = options.dpad_to_touch else {
                            unreachable!();
                        };

                        // Update held state
                        let pressed = matches!(event, E::ControllerButtonDown { .. });
                        match button {
                            crate::options::Button::DPadLeft => self.dpad_state.left = pressed,
                            crate::options::Button::DPadRight => self.dpad_state.right = pressed,
                            crate::options::Button::DPadUp => self.dpad_state.up = pressed,
                            crate::options::Button::DPadDown => self.dpad_state.down = pressed,
                            _ => unreachable!(),
                        }

                        // Compute center
                        let cx = x + w * 0.5;
                        let cy = y + h * 0.5;

                        // Compute combined delta
                        let mut dx = 0.0;
                        let mut dy = 0.0;

                        if self.dpad_state.left {
                            dx -= 0.5 * w;
                        }
                        if self.dpad_state.right {
                            dx += 0.5 * w;
                        }
                        if self.dpad_state.up {
                            dy -= 0.5 * h;
                        }
                        if self.dpad_state.down {
                            dy += 0.5 * h;
                        }

                        // Final coords: center + movement
                        let coords = transform_input_coords(self, (cx + dx, cy + dy), true);

                        // Send TouchDown if any dpad is held, TouchUp if none
                        let any_held = self.dpad_state.left
                            || self.dpad_state.right
                            || self.dpad_state.up
                            || self.dpad_state.down;

                        if !self.dpad_state.active && any_held {
                            // New touch
                            self.dpad_state.active = true;
                            Event::TouchesDown(HashMap::from([(FingerId::DpadToTouch, coords)]))
                        } else if self.dpad_state.active && any_held {
                            // Move existing touch
                            Event::TouchesMove(HashMap::from([(FingerId::DpadToTouch, coords)]))
                        } else if self.dpad_state.active && !any_held {
                            // Release touch
                            self.dpad_state.active = false;
                            Event::TouchesUp(HashMap::from([(FingerId::DpadToTouch, coords)]))
                        } else {
                            continue;
                        }
                    } else {
                        let Some(&(x, y)) = options.button_to_touch.get(&button) else {
                            continue;
                        };
                        match event {
                            E::ControllerButtonUp { .. } => {
                                let coords = transform_input_coords(self, (x, y), true);
                                Event::TouchesUp(HashMap::from([(
                                    FingerId::ButtonToTouch(button),
                                    coords,
                                )]))
                            }
                            E::ControllerButtonDown { .. } => {
                                let coords = transform_input_coords(self, (x, y), true);
                                Event::TouchesDown(HashMap::from([(
                                    FingerId::ButtonToTouch(button),
                                    coords,
                                )]))
                            }
                            _ => unreachable!(),
                        }
                    }
                }
                E::ControllerAxisMotion { axis, .. } => {
                    controller_updated = true;
                    let Some((x, y, w, h)) = options.stick_to_touch else {
                        continue;
                    };
                    if axis == sdl2::controller::Axis::LeftX
                        || axis == sdl2::controller::Axis::LeftY
                    {
                        let (stick_x, stick_y, _) = self.get_controller_stick(options, true);
                        let coords = transform_input_coords(
                            self,
                            (
                                x + ((stick_x + 1.0) / 2.0) * w,
                                y + ((stick_y + 1.0) / 2.0) * h,
                            ),
                            true,
                        );
                        if stick_x.abs() < options.deadzone && stick_y.abs() < options.deadzone {
                            if !self.stick_active {
                                // Ignore deadzone events when stick is inactive
                                continue;
                            } else {
                                // Release touch when stick returns to deadzone
                                self.stick_active = false;
                                Event::TouchesUp(HashMap::from([(FingerId::StickToTouch, coords)]))
                            }
                        } else if !self.stick_active {
                            // New touch
                            self.stick_active = true;
                            Event::TouchesDown(HashMap::from([(FingerId::StickToTouch, coords)]))
                        } else {
                            // Move existing touch
                            Event::TouchesMove(HashMap::from([(FingerId::StickToTouch, coords)]))
                        }
                    } else {
                        continue;
                    }
                }
                // [同步 2026-09-24] 生命周期事件按平台分两套处理(消费侧 frameworks/uikit.rs 同样按
                // cfg(target_os = "ios") 分两套):
                // - iOS:沿用 iOS 分支 6b93bc1 的语义——resign 只暂停不退出;真正进后台由
                //   AppDidEnterBackground 先关 GL 闸门;不再 assert、不再永久停轮询,回前台时还能继续收事件。
                // - 非 iOS(安卓/桌面):沿用 main 的语义——安卓失活后停轮询,交给
                //   [Window::suspend_until_foreground] 挂起等回前台(main 3bc4529),桌面行为与 main 逐字一致。
                #[cfg(target_os = "ios")]
                E::AppWillEnterBackground { .. } => {
                    // [MoleWorld iOS] SDL's "AppWillEnterBackground" is actually
                    // iOS `applicationWillResignActive:` — it fires for ANY
                    // resign-active, INCLUDING Control Center / home-indicator
                    // overlays where the app stays foreground and never enters
                    // the background. So this must NOT exit or gate GL; it only
                    // means "pause". The TRUE background is a separate event
                    // (AppDidEnterBackground) below.
                    log!("Received app-will-resign-active event.");
                    // [2026-10-07 第十一轮 R11-P2-3] 先向系统申请后台执行时间,让随后在运行循环里才跑的原版失活/进后台存档
                    // 能跑完(见 ios_save_task)。
                    ios_save_task::begin();
                    // [MoleWorld iOS] 不再 assert:重负载帧(好友村等)单帧 drawScene 跑很久会饿死
                    // 事件循环,iOS 的 resign→background 会在 pop_event 消费前接连到达;旧 assert 在
                    // 第二个事件上 panic = 画面定格的"彻底冻死"。改为优先级语义:resign 不覆盖已挂起
                    // 的更高优先级事件(background/terminate)。
                    if self.high_priority_event.is_none() {
                        self.high_priority_event = Some(Event::AppWillResignActive);
                    }
                    // `break` (not the old `continue` + permanent
                    // `enable_event_polling=false` latch): exit the pump for THIS
                    // call so the consumer (pop_event) delivers the high-priority
                    // event before SDL's iOS path could re-block, but let the NEXT
                    // poll pump again so we can still observe the following
                    // foreground/background lifecycle events (needed to resume).
                    break;
                }
                #[cfg(target_os = "ios")]
                E::AppDidEnterBackground { .. } => {
                    // [MoleWorld iOS] iOS `applicationDidEnterBackground:` — the
                    // TRUE background. After this, ANY GL call kills the app
                    // (0x8badf00d); handled by gating GL + delivering the message.
                    log!("Received app-did-enter-background event.");
                    // background 优先级高于 resign:直接覆盖(消费侧 pop_event 取最新状态即可)。不再 assert。
                    // [2026-09-25 第五轮遗留 IOS] 被覆盖的失活由消费侧 ui_application::did_enter_background 补发(它发现本次
                    // 激活以来失活未送达就先发 applicationWillResignActive:),生产侧不改:P0 宿主 GL 闸门
                    // background_or_terminate_pending 只看这个槽,改成排队会让长帧中途进后台时闸门晚关。
                    self.high_priority_event = Some(Event::AppDidEnterBackground);
                    break;
                }
                #[cfg(target_os = "ios")]
                E::AppWillEnterForeground { .. } => {
                    // [MoleWorld iOS] iOS `applicationWillEnterForeground:` —
                    // leaving the background. Ungate GL + resume.
                    log!("Received app-will-enter-foreground event.");
                    Event::AppWillEnterForeground
                }
                #[cfg(target_os = "ios")]
                E::AppDidEnterForeground { .. } => {
                    // [MoleWorld iOS] SDL's "AppDidEnterForeground"
                    // (SDL_APP_DIDENTERFOREGROUND) is iOS
                    // `applicationDidBecomeActive:` — every resume (overlay
                    // dismissal AND background return).
                    log!("Received app-did-become-active event.");
                    Event::AppDidBecomeActive
                }
                #[cfg(target_os = "ios")]
                E::AppTerminating { .. } => {
                    log!("Received app-will-terminate event.");
                    // terminate 优先级最高:直接覆盖。不再 assert。
                    self.high_priority_event = Some(Event::AppWillTerminate);
                    break;
                }
                #[cfg(not(target_os = "ios"))]
                E::AppWillEnterBackground { .. } => {
                    log!("Received app-will-resign-active event.");
                    // [同步 iOS 6b93bc1 · 2026-09-24] 不再 assert:单帧 drawScene 跑很久时生命周期事件会在
                    //   pop_event 消费前接连到达,旧 assert 在第二个事件上 panic(iOS 上实测为画面定格)。
                    //   改为优先级语义:失活不覆盖已挂起的更高优先级事件(终止)。
                    if self.high_priority_event.is_none() {
                        self.high_priority_event = Some(Event::AppWillResignActive);
                    }
                    // For some reason, if we don't pause event polling, we will
                    // never finish handling the event.
                    // [补完 2026-09-15] 上游 TODO(回到前台后重新打开轮询)已实现:Android 上
                    // frameworks/uikit.rs 先在模拟器线程给游戏发失活/进后台回调,再调
                    // [Window::suspend_until_foreground] 自己 poll 等回前台,返回前把轮询恢复为 true。
                    // 这里暂停轮询仍然必要:SDL 在 SDL_APP_DIDENTERBACKGROUND 被取走后的
                    // 下一次 pump 就会备份 EGL 上下文(MakeCurrent NULL);若继续轮询,游戏还没收到失活回调、
                    // 可能还在画帧,上下文就被摘掉了。停轮询把这一步推迟到挂起循环里、游戏回调跑完之后。
                    // [同步 2026-09-24] iOS 不走这里,见上面 cfg(target_os = "ios") 的几个臂。
                    self.enable_event_polling = false;
                    continue;
                }
                // [2026-10-06 第十轮 R10-A3] 系统低内存警告以前落到 `_ => continue` 被丢掉,游戏从没收到过
                //   applicationDidReceiveMemoryWarning:。入队,由 frameworks/uikit.rs 在运行循环里转发。
                E::AppLowMemory { .. } => {
                    log!("[生命周期] 收到系统低内存警告");
                    Event::AppLowMemory
                }
                #[cfg(not(target_os = "ios"))]
                E::AppTerminating { .. } => {
                    log!("Received app-will-terminate event.");
                    // [同步 iOS 6b93bc1 · 2026-09-24] 终止优先级最高:直接覆盖挂起中的失活事件,不再 assert。
                    self.high_priority_event = Some(Event::AppWillTerminate);
                    self.enable_event_polling = false;
                    continue;
                }
                E::FingerUp {
                    timestamp,
                    finger_id,
                    x,
                    y,
                    dx,
                    dy,
                    pressure,
                    ..
                }
                | E::FingerMotion {
                    timestamp,
                    finger_id,
                    x,
                    y,
                    dx,
                    dy,
                    pressure,
                    ..
                }
                | E::FingerDown {
                    timestamp,
                    finger_id,
                    x,
                    y,
                    dx,
                    dy,
                    pressure,
                    ..
                } => {
                    log_dbg!("Starting multi-touch for {:?}", event);
                    // [2026-10-11 触摸 P0] 只有压力变了、坐标没变的移动不算移动(见合并循环里同样的处理)。
                    if matches!(event, E::FingerMotion { .. }) && dx == 0.0 && dy == 0.0 {
                        continue;
                    }
                    // [2026-10-10 触摸 P0] 系统取消的触摸:安卓 SDLSurface.java 对 ACTION_CANCEL、iOS ios_touch_cancel 对
                    // touchesCancelled 都发压力 -1 的抬起(见两处注释)。
                    // 正常抬起压力恒非负。这组抬起改为 TouchesCancel,合并循环只把同样是取消的抬起并进来。
                    let cancelled = matches!(event, E::FingerUp { .. }) && pressure < 0.0;
                    // To implement multi-touch we accumulate here same touch
                    // events at the same timestamp. This is consistent with
                    // UIKit, but could be broken if events come out of order.
                    // (in worst case we separate multi-touches in several ones)
                    // TODO: handle out of order touches
                    let curr_timestamp = timestamp;
                    let abs_coords = finger_absolute_coords(self, (x, y));
                    let coords = transform_input_coords(self, abs_coords, false);
                    log_dbg!("Finger event x {}, y {}, coords {:?}", x, y, coords);
                    let mut map = HashMap::from([(FingerId::Touch(finger_id), coords)]);
                    while let Some(next) = self.event_pump.poll_event() {
                        match next {
                            E::Unknown { .. } => (),
                            _ => log_dbg!("Next possible multi-touch event: {:?}", next),
                        }
                        match next {
                            // [2026-10-11 触摸 P0] 只有压力变了、坐标没变的 FingerMotion 直接丢掉、不打断合并。SDL_SendTouchMotion
                            // 只在坐标和压力都没变时才不发(SDL_touch.c),安卓每次 ACTION_MOVE 都带上全部按着的手指,静止手指的
                            // 压力几乎每帧在变,于是不停发坐标不变的移动。ui_touch 的两指补报(e02b64f)以「SDL 只对坐标真变了的
                            // 手指发移动」为前提,这类事件会把一根搭着不动的手指补报成零位移移动,拖地图变成缩放。
                            E::FingerMotion { dx, dy, .. } if dx == 0.0 && dy == 0.0 => {
                                continue;
                            }
                            E::FingerUp {
                                timestamp,
                                finger_id,
                                x,
                                y,
                                pressure,
                                ..
                            }
                            | E::FingerMotion {
                                timestamp,
                                finger_id,
                                x,
                                y,
                                pressure,
                                ..
                            }
                            | E::FingerDown {
                                timestamp,
                                finger_id,
                                x,
                                y,
                                pressure,
                                ..
                            } if timestamp.wrapping_sub(curr_timestamp) <= MULTI_TOUCH_MERGE_MS
                                && next.is_same_kind_as(&event)
                                && !map.contains_key(&FingerId::Touch(finger_id))
                                && (!matches!(next, E::FingerUp { .. }) || (pressure < 0.0) == cancelled) =>
                            {
                                // [2026-10-06 第九轮 R9-B3] 合并窗口从「毫秒时间戳完全相等」放宽到「与首条相差不超过
                                // MULTI_TOUCH_MERGE_MS 毫秒、且该手指还不在本组里」。安卓 SDLSurface.onTouch 对一次 ACTION_MOVE
                                // 逐个 pointer 调 onNativeTouch,每条的时间戳是各自入队时的 SDL_GetTicks(),跨毫秒就被拆成
                                // 两次单指 TouchesMove:-[GameManager processTouch:withType:] 0x1a6f8 见 count==1 走单指平移
                                // (地图被拖走一截、ObjSelector 置 isMoved),count≥2 才 0x1a7ce zoom:touch2:,缩放一顿一顿。
                                // 同一手指的第二条一出现就停止合并,单指连续移动仍逐条下发(切水果轨迹不变);不跨 Down/Up/Cancel。
                                let abs_coords = finger_absolute_coords(self, (x, y));
                                let coords = transform_input_coords(self, abs_coords, false);
                                map.insert(FingerId::Touch(finger_id), coords);
                            }
                            E::MultiGesture { .. } => {
                                // TODO: handle gestures
                                // [2026-10-10 触摸 P0] 以前只认与首条时间戳完全相等的 MultiGesture。SDL 在两指及以上时于每次
                                // 触点移动后自动追加一条 SDL_MULTIGESTURE(SDL_gesture.c),安卓 onNativeTouch 逐个手指入队、
                                // 跨毫秒时它的时间戳与首条不等,就落到下面的 `_` 分支把合并循环打断:后面同一帧另一根手指的移动
                                // 单独成一次单指 TouchesMove,6f60d7b 的同帧合并失效,捏合又一顿一顿、地图被拖。手势事件本来就
                                // 不处理(外层也是 `_ => continue` 丢掉),在合并循环里无条件跳过即可。
                                continue;
                            }
                            _ => {
                                // event_pump doesn't have a method to peek on
                                // events, so we keep track of an unconsumed
                                // one from a previous loop iteration
                                assert!(previous_event.is_none());
                                previous_event = Some(next);
                                break;
                            }
                        }
                    }
                    log_dbg!("Finishing multi-touch for {:?} with {:?}", event, map);
                    // [2026-10-05 第九轮 R9-B8] 单指起拖阈值(见 touch_drag_slop)。
                    match event {
                        E::FingerUp { .. } if cancelled => {
                            for finger in map.keys() {
                                if let FingerId::Touch(id) = *finger {
                                    // [2026-11-07 第十九轮 R19-A-2] 没越过起拖阈值、但有被压住的位移时,先把最后一个被压住的点
                                    // 作为一次移动补发(插在取消之前,见下方 slop_prefix),游戏看到的是原版的「按下 → 移动 → 取消」。
                                    // 原版真机上 UIKit 对任何位移都发 touchesMoved,系统取消到来前手指几乎总已动过;我们把阈值内的
                                    // 位移全压住,游戏只看到「按下 → 取消」:-[CCScrollView ccTouchCancelled:]@0x900c8 改发
                                    // ccTouchEnded:,-[CCTableView ccTouchEnded:]@0x91da0 见 touchMoved_==0 就 table:cellTouched:
                                    // ——仓库物品被取出、种子被种下、礼物被送出(安卓边缘返回手势、防误触、来电等)。
                                    // 零位移的取消照原版处理。
                                    if let Some(drag) = self.touch_drag.remove(&id) {
                                        if !drag.broke {
                                            if let Some(last) = drag.last {
                                                slop_prefix.insert(*finger, last);
                                            }
                                        }
                                    }
                                }
                            }
                            log!("[触摸] 系统取消了 {} 根手指的触摸,按取消交给游戏(不算点击)", map.len());
                            Event::TouchesCancel(map)
                        }
                        E::FingerUp { .. } => {
                            touch_slop_up(&mut self.touch_drag, &mut map, &mut slop_prefix);
                            Event::TouchesUp(map)
                        }
                        E::FingerMotion { .. } => {
                            if !touch_slop_move(&mut self.touch_drag, &mut map, &mut slop_prefix) {
                                continue;
                            }
                            Event::TouchesMove(map)
                        }
                        E::FingerDown { .. } => {
                            touch_slop_down(&mut self.touch_drag, &map);
                            Event::TouchesDown(map)
                        }
                        _ => unreachable!(),
                    }
                }
                E::KeyDown {
                    keycode: Some(sdl2::keyboard::Keycode::F12),
                    ..
                } => {
                    // Log this so you can tell when touchHLE has received
                    // the event but it's stuck in the queue.
                    echo!("F12 pressed, EnterDebugger event queued.");
                    Event::EnterDebugger
                }
                // [MoleWorld] T toggles the built-in debug/cheat menu — but only when
                // no text field is focused, otherwise typing a name containing 't'
                // would pop the menu instead of inserting the character.
                E::KeyDown {
                    keycode: Some(sdl2::keyboard::Keycode::T),
                    repeat: false, // 按住不放时系统会一直重发,菜单会一开一关闪个不停
                    ..
                } if !MOLE_TEXT_INPUT_ACTIVE.load(std::sync::atomic::Ordering::Relaxed) => {
                    echo!("T pressed, toggling MoleWorld debug menu.");
                    Event::ToggleMoleMenu
                }
                E::KeyDown {
                    keycode: Some(sdl2::keyboard::Keycode::Backspace),
                    ..
                } => {
                    log_dbg!("SDL TextInput Backspace");
                    Event::TextInput(TextInputEvent::Backspace)
                }
                E::KeyDown {
                    keycode:
                        Some(sdl2::keyboard::Keycode::Return | sdl2::keyboard::Keycode::KpEnter),
                    ..
                } => {
                    log_dbg!("SDL TextInput Return");
                    Event::TextInput(TextInputEvent::Return)
                }
                E::TextInput { text, .. } => {
                    log_dbg!("SDL TextInput {}", text);
                    Event::TextInput(TextInputEvent::Text(text))
                }
                _ => continue,
            });
            if !slop_prefix.is_empty() {
                let main = self.event_queue.pop_back().unwrap();
                self.event_queue.push_back(Event::TouchesMove(slop_prefix));
                self.event_queue.push_back(main);
            } else {
                // [2026-12-13 第十九轮补查 R19X-MG-1] 小游戏里不合并(见 mole_cheats::MINI_GAME_ACTIVE)。
                if !crate::mole_cheats::MINI_GAME_ACTIVE.load(std::sync::atomic::Ordering::Relaxed) {
                    coalesce_queued_touch_move(&mut self.event_queue);
                }
            }
        }

        // [扫描修 2026-09-15] F12-2:滚轮停下 PINCH_IDLE_TIMEOUT(约 150ms)后结束两根虚拟手指
        // ([复核修 2026-09-15] R1-3:以取消结束,见 end_wheel_pinch)。
        // 必须放在 controller_updated 分支之前——那个分支的 match 里有 `_ => return`。
        if self
            .pinch
            .as_ref()
            .is_some_and(|p| p.last_input.elapsed() >= PINCH_IDLE_TIMEOUT)
        {
            end_wheel_pinch(self, "滚轮停止");
        }

        if controller_updated {
            let (new_x, new_y, pressed, pressed_changed, moved) =
                self.update_virtual_cursor(options);
            self.event_queue
                .push_back(match (pressed, pressed_changed, moved) {
                    (true, true, _) => {
                        let coords = transform_input_coords(self, (new_x, new_y), false);
                        Event::TouchesDown(HashMap::from([(FingerId::VirtualCursor, coords)]))
                    }
                    (false, true, _) => {
                        let coords = transform_input_coords(self, (new_x, new_y), false);
                        Event::TouchesUp(HashMap::from([(FingerId::VirtualCursor, coords)]))
                    }
                    (true, _, true) => {
                        let coords = transform_input_coords(self, (new_x, new_y), false);
                        Event::TouchesMove(HashMap::from([(FingerId::VirtualCursor, coords)]))
                    }
                    _ => return,
                });
        }
    }

    /// Pop an event from the queue (in FIFO order, except for high priority
    /// events)
    pub fn pop_event(&mut self) -> Option<Event> {
        self.high_priority_event
            .take()
            .or_else(|| self.event_queue.pop_front())
    }

    /// [MoleWorld iOS · P0] Host-side peek (does NOT consume): is a background /
    /// terminate high-priority event pending but not yet processed by the guest?
    ///
    /// The guest only gates GL on its OWN `-[UIApplication did_enter_background]`,
    /// which runs between guest frames (NSRunLoop iteration). During a heavy frame
    /// the guest can't reach that, so if iOS backgrounds us mid-frame, any later
    /// present/GL call touches the GPU on a backgrounded surface → 0x8badf00d kill.
    /// `Environment::run` peeks this at each tick-batch boundary and gates GL host-
    /// side immediately, without waiting for the guest to consume the event.
    pub fn background_or_terminate_pending(&self) -> bool {
        matches!(
            self.high_priority_event,
            Some(Event::AppDidEnterBackground) | Some(Event::AppWillTerminate)
        )
    }

    /// [补完 2026-09-15] 切后台挂起用:丢掉队列里已经翻译好、还没交给游戏的输入事件(触摸、文字输入、
    /// 菜单键),并把窗口侧合成输入的"按住"状态复位(滚轮虚拟捏合、鼠标左键、方向键/摇杆/虚拟光标映射的
    /// 触点、右键虚拟加速度计)。游戏里仍按着的触点由 frameworks/uikit.rs 的 cancel_tracked_touches 以取消
    /// 结束,两边一起清,回来后第一下按键/触摸重新从"按下"开始:不会出现窗口侧以为还按着、只发移动
    /// (ui_touch 不认识而丢掉),也不会让右键倾斜一直生效。只改字段、不调 SDL,可以在协程栈上调用。
    /// 其它事件(Quit、WindowMinimized/Restored、EnterDebugger 等)保留。返回丢掉的事件数。
    /// [2026-11-07 第十九轮 R19-A-2 补全] 外部取消(切后台挂起、打开修改器菜单、系统原生弹窗)之前调用:取出还没越过
    /// 起拖阈值、但有位移被阈值压住的手指(触屏手指与鼠标左键)最后一个被压住的点,并清掉这条记录(不再重复补发)。
    /// 调用方在发取消之前先把它们作为一次移动交给游戏,游戏看到的是原版的「按下 → 移动 → 取消」,与 FingerUp 系统取消
    /// 分支(a67f2ec)一致:列表格子上稍挪一下就被取消,-[CCTableView ccTouchEnded:]@0x91da0 见 touchMoved_ 已置位,
    /// 不再当成点了这一格(仓库取出物品、待领取直接领取等)。已经交付的移动不重复补发;
    /// 零位移的不补,原地被取消照原版当点击。切后台要在 discard_pending_input 清掉起拖状态之前取。
    pub fn take_slop_suppressed_points(&mut self) -> HashMap<FingerId, Coords> {
        let mut out = HashMap::new();
        for (&id, drag) in self.touch_drag.iter_mut() {
            if !drag.broke {
                if let Some(last) = drag.last.take() {
                    out.insert(FingerId::Touch(id), last);
                }
            }
        }
        if let Some(drag) = self.mouse_drag.as_mut() {
            if !drag.broke {
                if let Some(last) = drag.last.take() {
                    out.insert(FingerId::Mouse, last);
                }
            }
        }
        // 挂起会抢在队列中的真实移动或取消前补发的移动之前。由后向前取每根手指
        // 最后一个还没交给游戏的点。遇到新按下就舍弃它之后的移动，不能串到旧触点上。
        // 调用方只把已按下且仍被游戏跟踪的触点交回去。
        for event in self.event_queue.iter().rev() {
            match event {
                Event::TouchesMove(points) => {
                    for (&finger, &point) in points {
                        if matches!(finger, FingerId::Touch(_)) {
                            out.entry(finger).or_insert(point);
                        }
                    }
                }
                Event::TouchesDown(points) => {
                    for finger in points.keys() {
                        out.remove(finger);
                    }
                }
                _ => {}
            }
        }
        out
    }

    pub fn discard_pending_input(&mut self) -> usize {
        let before = self.event_queue.len();
        self.event_queue.retain(|event| {
            !matches!(
                event,
                Event::TouchesDown(_)
                    | Event::TouchesMove(_)
                    | Event::TouchesUp(_)
                    | Event::TouchesCancel(_)
                    | Event::WheelScroll(..)
                    | Event::TextInput(_)
                    | Event::ToggleMoleMenu
            )
        });
        let dropped = before - self.event_queue.len();
        // 虚拟捏合的两根手指若已交给游戏,由 cancel_tracked_touches 取消;这里只清窗口侧状态、不补发取消
        // (补发的话队列里又多一条游戏已经不认识的取消)。
        self.pinch = None;
        self.mouse_left_down = false;
        // [2026-09-24 第四轮 K15 I1-8] 游戏里的鼠标手指由调用方随后的 cancel_tracked_touches 以取消结束,
        // 窗口侧的起拖状态在这里一并清掉(回来后第一次按下重新开始判定)。
        self.mouse_drag = None;
        // [2026-10-05 第九轮 R9-B8] 触屏手指的起拖状态一并清掉(游戏里仍按着的手指由 cancel_tracked_touches 取消)。
        self.touch_drag.clear();
        self.dpad_state.left = false;
        self.dpad_state.right = false;
        self.dpad_state.up = false;
        self.dpad_state.down = false;
        self.dpad_state.active = false;
        self.stick_active = false;
        if let Some(last) = self.virtual_cursor_last.as_mut() {
            // (x, y, pressed, visible):只清"按下",保留光标位置;仍按着的键下次更新时会重新发按下。
            last.2 = false;
        }
        if let Some(last) = self.virtual_accelerometer_last.as_mut() {
            // (x, y, right_click_hold):右键若在挂起期间松开,不清就会一直保持倾斜。
            last.2 = false;
        }
        dropped
    }

    /// [补完 2026-09-15] 切后台时在模拟器线程上挂起,直到回到前台(或计时到点)。
    ///
    /// 调用方(frameworks/uikit/ui_application.rs 的 suspend_app)先给游戏发完失活/进后台回调,再通过
    /// `Environment::on_parent_stack_in_coroutine` 在主栈上调用本方法(Android 的 SDL poll 会走 JNI)。
    /// 挂起期间不跑 guest、不渲染:自己循环 poll SDL 事件,每轮排空队列后休眠 [SUSPEND_POLL_INTERVAL]
    /// ([补完 2026-09-15] 前 [SUSPEND_FAST_ROUNDS] 轮不休眠,见该常量)。
    /// - Android(下面按非阻塞泵 Android_PumpEvents_NonBlocking 说明;实际生效的是阻塞泵,见 Window::new 里那条提示的说明,
    ///   备份上下文之后 pump 会停住直到回前台,其余次序相同):取走
    ///   SDL_APP_DIDENTERBACKGROUND 后,下一次 pump 置 isPaused,再下一次 pump 备份 EGL 上下文(MakeCurrent
    ///   NULL、backup_done=1;Java 侧 onNativeSurfaceDestroyed 最多等约 490ms 就是在等它,之后才销毁
    ///   EGLSurface)。[补完 2026-09-15] 注意 SDL_PollEvent 每个排空周期(取到 SDL_POLLSENTINEL 为止)只 pump
    ///   一次,这里的"下一次 pump"就是"下一轮排空",所以备份发生在进入本循环后的第 3 轮。
    ///   回前台时同一次 pump 里依次发 WILLENTERFOREGROUND / DIDENTERFOREGROUND /
    ///   WINDOWEVENT_RESTORED 并 MakeCurrent 回原上下文,失败则新建上下文并推 SDL_RENDER_DEVICE_RESET。
    ///   所以一直 poll 即可:看到 DIDENTERFOREGROUND 时原上下文已恢复,后续继续用它。每轮先排空队列再判断
    ///   是否结束,既能看到紧随其后的 RENDER_DEVICE_RESET,也能处理"刚回前台又被切走"(继续挂起)。
    /// - 触摸/鼠标/按键/手柄输入一律丢弃;桌面窗口的最小化/还原照常换成 WindowMinimized/WindowRestored
    ///   入队(回来后由 uikit.rs 处理);macOS 窗口尺寸变化只更新 viewport_y_offset(--lock-aspect 的
    ///   窗口比例约束等下一次尺寸事件再做);手柄插拔照常登记。
    /// - 收到 SDL_QUIT / SDL_APP_TERMINATING 立即返回 [SuspendOutcome::Terminate]。
    ///
    /// 返回前再丢一次残留输入(见 [Self::discard_pending_input]),并恢复 enable_event_polling = true。
    pub fn suspend_until_foreground(&mut self, end: SuspendEnd) -> SuspendOutcome {
        use sdl2::event::Event as E;
        use sdl2::event::WindowEvent as WE;

        assert!(self.on_main_stack);
        let started = Instant::now();
        // 后台仍在泵 SDL 事件。停掉硬件采样，回前台再按挂起前的需求重开。
        let resume_motion = self.accelerometer.is_some();
        if resume_motion {
            self.set_accelerometer_enabled(false);
        }
        let deadline = match end {
            SuspendEnd::Foreground => None,
            SuspendEnd::Timer(duration) => Some(started + duration),
        };
        let desktop_window = !Self::rotatable_fullscreen() && !cfg!(target_os = "ios");
        let mut dropped = self.discard_pending_input();
        let mut foreground = false;
        let mut device_lost = false;
        let end_desc = match end {
            SuspendEnd::Foreground => "等待系统通知回到前台".to_string(),
            SuspendEnd::Timer(duration) => format!("计时 {:.1}s 后结束", duration.as_secs_f64()),
        };
        log!(
            "[生命周期] 模拟器线程挂起:{}(不跑 guest、不渲染;前 {} 轮排空后不休眠,好让 SDL 尽快备份 EGL 上下文,之后每 {}ms poll 一次 SDL 事件)",
            end_desc,
            SUSPEND_FAST_ROUNDS,
            SUSPEND_POLL_INTERVAL.as_millis()
        );

        // [补完 2026-09-15] 已完成的排空轮数;前 SUSPEND_FAST_ROUNDS 轮不休眠(依据见该常量)。
        let mut round: u32 = 0;
        let outcome = 'suspend: loop {
            while let Some(event) = self.event_pump.poll_event() {
                match event {
                    E::Quit { .. } => {
                        log!("[生命周期] 挂起期间收到 SDL_QUIT(关闭窗口 / 系统结束应用)");
                        break 'suspend SuspendOutcome::Terminate;
                    }
                    E::AppTerminating { .. } => {
                        log!("[生命周期] 挂起期间收到 SDL_APP_TERMINATING(系统即将结束应用)");
                        break 'suspend SuspendOutcome::Terminate;
                    }
                    E::AppWillEnterBackground { .. } | E::AppDidEnterBackground { .. } => {
                        if foreground {
                            log!("[生命周期] 刚回到前台又被切到后台,继续挂起");
                        }
                        foreground = false;
                    }
                    E::AppWillEnterForeground { .. } => {
                        log!("[生命周期] SDL:应用即将回到前台");
                    }
                    E::AppDidEnterForeground { .. } => {
                        log!("[生命周期] SDL:应用已回到前台(SDL 已在本次 pump 里恢复 EGL 上下文)");
                        foreground = true;
                    }
                    E::AppLowMemory { .. } => {
                        log!("[生命周期] 挂起期间收到系统低内存警告(忽略)");
                    }
                    E::RenderTargetsReset { .. } => {
                        log!("[生命周期] 挂起期间收到 SDL_RENDER_TARGETS_RESET(渲染目标被重置,纹理内容可能已丢失)");
                    }
                    E::RenderDeviceReset { .. } => {
                        log!("[生命周期] 挂起期间收到 SDL_RENDER_DEVICE_RESET:SDL 恢复原 EGL 上下文失败并新建了上下文,游戏上传过的纹理/缓冲全部失效");
                        device_lost = true;
                    }
                    E::Window {
                        win_event: WE::Minimized | WE::Hidden,
                        ..
                    } => {
                        if desktop_window && !self.window_minimized {
                            self.window_minimized = true;
                            log!("[窗口] 挂起期间最小化/隐藏,WindowMinimized 入队,回来后处理");
                            self.event_queue.push_back(Event::WindowMinimized);
                        }
                    }
                    E::Window {
                        win_event: WE::Restored | WE::Shown | WE::Maximized,
                        ..
                    } => {
                        if desktop_window && self.window_minimized {
                            self.window_minimized = false;
                            log!("[窗口] 挂起期间还原/显示,WindowRestored 入队,回来后处理");
                            self.event_queue.push_back(Event::WindowRestored);
                        }
                    }
                    E::Window {
                        win_event: WE::SizeChanged(..) | WE::Resized(..),
                        ..
                    } => {
                        #[cfg(target_os = "macos")]
                        {
                            let (_, fh) = self.window.size();
                            self.max_height = self.max_height.max(fh);
                            self.viewport_y_offset = self.max_height - fh;
                        }
                    }
                    E::ControllerDeviceAdded { which, .. } => {
                        self.controller_added(which);
                    }
                    E::ControllerDeviceRemoved { which, .. } => {
                        self.controller_removed(which);
                    }
                    E::MouseButtonDown { .. }
                    | E::MouseButtonUp { .. }
                    | E::MouseMotion { .. }
                    | E::MouseWheel { .. }
                    | E::FingerDown { .. }
                    | E::FingerUp { .. }
                    | E::FingerMotion { .. }
                    | E::MultiGesture { .. }
                    | E::KeyDown { .. }
                    | E::KeyUp { .. }
                    | E::TextEditing { .. }
                    | E::TextInput { .. }
                    | E::ControllerButtonDown { .. }
                    | E::ControllerButtonUp { .. }
                    | E::ControllerAxisMotion { .. } => {
                        dropped += 1;
                    }
                    _ => {}
                }
            }
            round = round.saturating_add(1);
            let done = match deadline {
                Some(deadline) => Instant::now() >= deadline,
                None => foreground,
            };
            if done {
                break if device_lost {
                    SuspendOutcome::RenderDeviceLost
                } else {
                    SuspendOutcome::Resumed
                };
            }
            // [补完 2026-09-15] 前几轮立即再 poll:第 2、3 轮的 pump 才置 isPaused、备份 EGL 上下文,
            // 不能让 50ms 休眠挤占 Java 侧约 490ms 的等待预算(见 SUSPEND_FAST_ROUNDS)。
            if round < SUSPEND_FAST_ROUNDS {
                continue;
            }
            let nap = match deadline {
                Some(deadline) => deadline
                    .saturating_duration_since(Instant::now())
                    .min(SUSPEND_POLL_INTERVAL),
                None => SUSPEND_POLL_INTERVAL,
            };
            std::thread::sleep(nap);
        };

        // [2026-12-24 第二十轮] 折叠、分屏、改显示大小常发生在后台,尺寸事件在上面的循环里被略过了,回来补做一次
        // poll_for_events 里那套。
        if system_sized_canvas() {
            self.refresh_touch_drag_slop();
            self.fit_logical_screen_to_canvas();
            self.log_canvas_size_change();
        }
        dropped += self.discard_pending_input();
        if resume_motion && matches!(outcome, SuspendOutcome::Resumed) {
            self.set_accelerometer_enabled(true);
        }
        self.enable_event_polling = true;
        // 让回来后的第一次 poll_for_events 不被 1/120s 的节流跳过。
        self.last_polled = Instant::now() - Duration::from_secs(1);
        log!(
            "[生命周期] 结束挂起:{:?},历时 {:.1}s,丢弃输入事件 {} 个",
            outcome,
            started.elapsed().as_secs_f64(),
            dropped
        );
        outcome
    }

    fn controller_added(&mut self, joystick_idx: u32) {
        let Ok(controller) = self.controller_ctx.open(joystick_idx) else {
            log!("Warning: A new controller was connected, but it couldn't be accessed!");
            return;
        };

        let controller_name = controller.name();
        if env::consts::OS == "android" && controller_name.starts_with("uinput-") {
            log!("ignoring fingerprint device: {}", controller_name);
            return;
        }
        log!(
            "New controller connected: {}. Left stick = device tilt. Right stick = touch input (press the stick or shoulder button to tap/hold).",
            controller_name
        );
        self.controllers.push(controller);
    }
    fn controller_removed(&mut self, instance_id: u32) {
        let Some(idx) = self
            .controllers
            .iter()
            .position(|controller| controller.instance_id() == instance_id)
        else {
            return;
        };
        let controller = self.controllers.remove(idx);
        log!("Warning: Controller disconnected: {}", controller.name());
    }

    /// 仅在“左左右右”设置 UIAccelerometer 代理期间采样。
    /// 必须在宿主主栈上调用，包括从后台恢复时。
    pub fn set_accelerometer_enabled(&mut self, enabled: bool) {
        assert!(self.on_main_stack);
        if !enabled {
            self.gyroscope = None;
            self.accelerometer = None;
            self.tilt.reset();
            return;
        }
        if self.accelerometer.is_some() {
            return;
        }
        // 安卓枚举的是所有类型的传感器。先看类型，避免为无关设备创建事件队列。
        use sdl2_sys::SDL_SensorType::{SDL_SENSOR_ACCEL, SDL_SENSOR_GYRO};
        let count = self.sensor_ctx.num_sensors().unwrap_or(0);
        let open = |kind| {
            (0..count)
                .filter(|&i| unsafe { sdl2_sys::SDL_SensorGetDeviceType(i as i32) } == kind)
                .find_map(|i| self.sensor_ctx.open(i).ok())
        };
        self.accelerometer = open(SDL_SENSOR_ACCEL);
        if self.accelerometer.is_some() {
            if cfg!(any(target_os = "ios", target_os = "android")) {
                self.gyroscope = open(SDL_SENSOR_GYRO);
            }
            log!(
                "[体感] 开始采样，陀螺仪{}",
                if self.gyroscope.is_some() { "已启用" } else { "未启用，仅用加速度计" }
            );
        }
    }

    pub fn print_accelerometer_notice(&self, options: &Options) {
        log!("This app uses the accelerometer.");

        if !self.controllers.is_empty() && options.analog_stick_tilt_controls {
            log!("Your connected controller's left analog stick will be used for accelerometer simulation.");
            if self.accelerometer.is_some() {
                log!("Disconnect the controller if you want to use your device's accelerometer.");
            }
        } else if self.accelerometer.is_some() {
            log!("Your device's accelerometer will be used for accelerometer simulation.");
            if options.analog_stick_tilt_controls {
                log!("Connect a controller if you would prefer to use an analog stick.");
            }
        } else if self.controllers.is_empty() && options.analog_stick_tilt_controls {
            log!("Connect a controller to get accelerometer simulation.");
        }

        if self.accelerometer.is_none() {
            log!(
                "You can {}hold right click and move the cursor to simulate the accelerometer.",
                if options.analog_stick_tilt_controls {
                    "also "
                } else {
                    ""
                }
            );
        }
    }

    /// Get the real or simulated accelerometer output.
    /// See also [crate::frameworks::uikit::ui_accelerometer].
    pub fn get_acceleration(&self, options: &Options) -> (f32, f32, f32) {
        if self.controllers.is_empty() || !options.analog_stick_tilt_controls {
            if let Some(ref accelerometer) = self.accelerometer {
                use sdl2::sensor::SensorData;
                // SDL 的加速度与 UIAcceleration 正负相反，单位是米每平方秒。
                // 陀螺仪已经用机身弧度每秒表示，不要对它做同样的取反。
                let accel = match accelerometer.get_data() {
                    Ok(SensorData::Accel(a)) => Some(a.map(|v| -v / 9.80665)),
                    _ => None,
                };
                let gyro = match self.gyroscope.as_ref().map(|s| s.get_data()) {
                    Some(Ok(SensorData::Gyro(w))) => Some(w),
                    _ => None,
                };
                // 先在设备自然坐标融合，再按原来的机身方向一次性换轴。
                let [x, y, z] = self.tilt.sample(Instant::now(), accel, gyro);
                // [2026-10-06 第九轮 R9-B2] 自然横屏的安卓平板换算到 iPad 机身坐标(见 android_accel_to_ipad_body)。
                #[cfg(target_os = "android")]
                let (x, y) = {
                    let rotation = android_display_rotation();
                    static LOGGED: std::sync::atomic::AtomicU32 =
                        std::sync::atomic::AtomicU32::new(u32::MAX);
                    let code = rotation.unwrap_or(999);
                    if LOGGED.swap(code, std::sync::atomic::Ordering::Relaxed) != code {
                        log!(
                            "[重力] 显示旋转码 {:?}:{}",
                            rotation,
                            if matches!(rotation, Some(0) | Some(180)) {
                                "设备自然方向是横屏,加速度按 iPad 竖屏机身坐标换算 (y, -x)"
                            } else {
                                "设备自然方向是竖屏,原始轴即机身坐标,原样使用"
                            }
                        );
                    }
                    android_accel_to_ipad_body(x, y, rotation)
                };
                return (x, y, z);
            }
        }

        let (x, y) = if self
            .virtual_accelerometer_last
            .is_some_and(|(_x, _y, right_click_hold)| right_click_hold)
        {
            self.virtual_accelerometer_last
                .map(|(x, y, _right_click_hold)| (x, y))
                .unwrap()
        } else {
            // Get left analog stick input. The range is [-1, 1] on each axis.
            let (x, y, _) = self.get_controller_stick(options, true);
            (x, y)
        };

        // Correct for window rotation
        let [x, y] = self.rotation_matrix().inverse().unwrap().transform([x, y]);
        let (x, y) = (x.clamp(-1.0, 1.0), y.clamp(-1.0, 1.0)); // just in case

        // Let's simulate tilting the device based on the analog stick inputs.
        //
        // If an iPhone is lying flat on its back, level with the ground, and it
        // is on Earth, the accelerometer will report approximately (0, 0, -1).
        // The acceleration x and y axes are aligned with the screen's x and y
        // axes. +x points to the right of the screen, +y points to the top of
        // the screen, and +z points away from the screen. In the example
        // scenario, the z axis is parallel to gravity.

        let gravity: [f32; 3] = [0.0, 0.0, -1.0];

        let neutral_x = options.x_tilt_offset.to_radians();
        let neutral_y = options.y_tilt_offset.to_radians();
        let x_rotation_range = options.x_tilt_range.to_radians() / 2.0;
        let y_rotation_range = options.y_tilt_range.to_radians() / 2.0;
        // (x, y) are swapped because the controller Y axis usually corresponds
        // to forward/backward movement, but rotating about the Y axis means
        // tilting the device left/right.
        let x_rotation = neutral_x - x_rotation_range * y;
        let y_rotation = neutral_y - y_rotation_range * x;
        let matrix =
            Matrix::<3>::y_rotation(y_rotation).multiply(&Matrix::<3>::x_rotation(x_rotation));
        let [x, y, z] = matrix.transform(gravity);

        (x, y, z)
    }

    /// For use when redrawing the screen: Get the cached on-screen position and
    /// press state of the analog stick-controlled virtual cursor, if it is
    /// visible.
    pub fn virtual_cursor_visible_at(&self) -> Option<(f32, f32, bool)> {
        let (x, y, pressed, visible) = self.virtual_cursor_last?;
        if visible {
            // When stickyness is in use, the visual cursor movement appears
            // uncomfortably choppy. Showing the un-sticky position is a bit
            // misleading but it *feels* better, and it is documented.
            if let Some((x_unsticky, y_unsticky, _time)) = self.virtual_cursor_last_unsticky {
                Some((x_unsticky, y_unsticky, pressed))
            } else {
                Some((x, y, pressed))
            }
        } else {
            None
        }
    }

    /// Update the virtual cursor's position, click state and visibility, then
    /// return the new position, pressed state, whether the press state changed
    /// and whether the cursor moved.
    fn update_virtual_cursor(&mut self, options: &Options) -> (f32, f32, bool, bool, bool) {
        // Get right analog stick input. The range is [-1, 1] on each axis.
        let (x, y, pressed) = self.get_controller_stick(options, false);

        // The cursor is intended to only show up once you move the analog stick
        // out of its deadzone, or while the button is held.
        let visible = pressed || x != 0.0 || y != 0.0;

        // Though the analog stick output fits within a square, its actual range
        // is usually a circle enclosed by the square. So we need to cut out the
        // rectangular shape of the screen from that circle within the square.
        let (vx, vy, vw, vh) = self.viewport();
        let (vx, vy, vw, vh) = (vx as f32, vy as f32, vw as f32, vh as f32);

        let (x, y) = {
            // Use Pythagoras's theorem to find the largest size the rectangle
            // can have within the circle.
            let ratio = vw / vh;
            let rect_height = (ratio * ratio + 1.0).powf(-0.5);
            let rect_width = ratio * rect_height;

            let x_abs = x.abs().min(rect_width) / rect_width;
            let y_abs = y.abs().min(rect_height) / rect_height;
            (x_abs.copysign(x), y_abs.copysign(y))
        };

        // Convert to on-screen window co-ordinates
        let x = (x / 2.0 + 0.5) * vw + vx;
        let y = (y / 2.0 + 0.5) * vh + vy;

        let (old_x, old_y, old_pressed, _old_visible) =
            self.virtual_cursor_last.unwrap_or_default();

        let (x, y) = if let Some((smoothing_strength, sticky_radius)) =
            options.stabilize_virtual_cursor
        {
            let new_time = Instant::now();

            let (old_x_unsticky, old_y_unsticky, old_time) = self
                .virtual_cursor_last_unsticky
                .unwrap_or((0.0, 0.0, new_time));

            let delta_t = new_time.saturating_duration_since(old_time).as_secs_f32();

            // Apply a feedback-based smoothing with exponential decay, to try
            // to dampen shakiness in the stick movement.

            let smooth = |old: f32, new: f32| -> f32 {
                if smoothing_strength != 0.0 {
                    let lerp_factor = 1.0 - (0.5_f32).powf(delta_t * (1.0 / smoothing_strength));
                    old + (new - old) * lerp_factor
                } else {
                    new
                }
            };

            let new_x_unsticky = smooth(old_x_unsticky, x);
            let new_y_unsticky = smooth(old_y_unsticky, y);

            self.virtual_cursor_last_unsticky = Some((new_x_unsticky, new_y_unsticky, new_time));

            // Make the reported position "sticky" within a certain radius, i.e.
            // if the new position's distance from the old one is within the
            // radius, report no change in position.

            if (new_x_unsticky - old_x).hypot(new_y_unsticky - old_y) < sticky_radius {
                (old_x, old_y)
            } else {
                (new_x_unsticky, new_y_unsticky)
            }
        } else {
            (x, y)
        };

        self.virtual_cursor_last = Some((x, y, pressed, visible));

        (
            x,
            y,
            pressed,
            pressed != old_pressed,
            x != old_x || y != old_y,
        )
    }

    /// Get the summed X and Y positions and button state of the left or right
    /// analog stick of the game controllers. Each axis value is in the range
    /// [-1, 1].
    fn get_controller_stick(&self, options: &Options, left: bool) -> (f32, f32, bool) {
        fn convert_axis(axis: i16, deadzone: f32) -> f32 {
            assert!(deadzone >= 0.0);
            let axis = ((axis as f32) / (i16::MAX as f32)).clamp(-1.0, 1.0);
            let abs_axis = (axis.abs().max(deadzone) - deadzone) / (1.0 - deadzone);
            abs_axis.copysign(axis)
        }

        let (mut x, mut y) = (0.0, 0.0);
        let mut pressed = false;
        for controller in &self.controllers {
            use sdl2::controller::{Axis, Button};
            let (x_axis, y_axis, button1, button2) = if left {
                (
                    Axis::LeftX,
                    Axis::LeftY,
                    Button::LeftStick,
                    Button::LeftShoulder,
                )
            } else {
                (
                    Axis::RightX,
                    Axis::RightY,
                    Button::RightStick,
                    Button::RightShoulder,
                )
            };
            x += convert_axis(controller.axis(x_axis), options.deadzone);
            y += convert_axis(controller.axis(y_axis), options.deadzone);
            pressed |= controller.button(button1);
            pressed |= controller.button(button2);
        }
        let (x, y) = (x.clamp(-1.0, 1.0), y.clamp(-1.0, 1.0));

        (x, y, pressed)
    }

    pub fn create_gl_context(&self, version: GLVersion) -> Result<GLContext, String> {
        let attr = self.video_ctx.gl_attr();
        match version {
            GLVersion::GLES11 => {
                attr.set_context_version(1, 1);
                attr.set_context_profile(sdl2::video::GLProfile::GLES);
            }
            GLVersion::GL21Compat => {
                attr.set_context_version(2, 1);
                attr.set_context_profile(sdl2::video::GLProfile::Compatibility);
            }
        }
        // [2026-12-24 省电] iPhone、iPad:每次上屏都先清空窗口再整屏重画(见 present_frame),不需要上一帧留在画布里,
        // 也用不到深度。SDL 默认却要求翻页后保留画布(系统每帧把整屏再拷一份),还配一块整屏的深度缓冲(每帧清一遍、
        // 写回内存一遍),两样都是白白发热。
        // 颜色则反过来:SDL 默认只要 16 位色(每个通道 5、6 位),游戏画布是 8 位的,拷过去就在天空、水面这些渐变上压出
        // 一道道色带。要 8 位才跟别的平台一样。
        #[cfg(target_os = "ios")]
        {
            attr.set_red_size(8);
            attr.set_green_size(8);
            attr.set_blue_size(8);
            attr.set_depth_size(0);
            unsafe {
                sdl2_sys::SDL_GL_SetAttribute(sdl2_sys::SDL_GLattr::SDL_GL_RETAINED_BACKING, 0);
            }
        }

        let gl_ctx = self.window.gl_create_context()?;
        // [2026-12-24 第二十轮] 没装显卡驱动的电脑、远程桌面只有 OpenGL 1.1:SDL 要不到 2.1 就退回 1.1 还算成功,要到第一次
        // 用离屏画布才崩,弹出来是一句英文。这里就当没建起来,让 create_gles1_ctx 弹中文说明。没有这个函数本来也玩不了。
        #[cfg(windows)]
        if matches!(version, GLVersion::GL21Compat)
            && self
                .video_ctx
                .gl_get_proc_address("glGenFramebuffersEXT")
                .is_null()
        {
            return Err("only OpenGL 1.1 is available".to_string());
        }

        // [MoleWorld] macOS 26 的窗口服务器对【未同步上屏】的 GL 窗口(尤其独立 Space + 高频刷新)
        // 会合成出闪烁(渲染内容平滑、上屏却闪)。MOLE_VSYNC 让 swap 同步到显示器刷新来消除:
        // 1=VSync(同步),2=自适应撕裂同步(LateSwapTearing),其它/不设=保持原行为(Immediate)。
        // env 门控、便于 A/B,不改默认行为(gl_create_context 后上下文已 current,可设 swap interval)。
        if let Ok(mode) = std::env::var("MOLE_VSYNC") {
            use sdl2::video::SwapInterval;
            let (si, name) = match mode.as_str() {
                "1" => (SwapInterval::VSync, "VSync"),
                "2" => (SwapInterval::LateSwapTearing, "LateSwapTearing(自适应)"),
                _ => (SwapInterval::Immediate, "Immediate"),
            };
            match self.video_ctx.gl_set_swap_interval(si) {
                Ok(()) => {
                    log!("[MoleWorld] gl_set_swap_interval={} 已应用 (MOLE_VSYNC={})", name, mode);
                }
                Err(e) => {
                    log!("[MoleWorld] gl_set_swap_interval={} 失败: {}", name, e);
                }
            }
        }

        Ok(GLContext(gl_ctx))
    }

    pub fn gl_get_proc_address(&self, procname: &str) -> *const std::ffi::c_void {
        // For some reason, rust-sdl2 uses *const (), but () is not meant to be
        // used for void pointees (just void results), so let's fix that.
        Self::gl_proc_ios_fallback(
            self.video_ctx.gl_get_proc_address(procname) as *const _,
            procname,
        )
    }

    /// [MoleWorld iOS] iOS 上的 GL 符号解析:**不信任 SDL_GL_GetProcAddress 的返回,一律
    /// 优先从 OpenGLES.framework 解析。** 实测在 PlayCover / iOS-on-Mac 进程里,桌面
    /// OpenGL.framework(libGL.dylib)被加载且导出同名 glGenTextures/glGetString:SDL 对
    /// 一部分函数(如 glGenTextures)返回的正是【桌面 GL】的指针(addr 非空,它要 CGL/NSOpenGL
    /// 上下文,而我们建的是 GLES/EAGLContext → 调用即崩),对另一些(如 glGetString)返回
    /// NULL。所以「仅在 addr 为空时才回退」是不够的——glGenTextures 这种 addr 非空但指向桌面
    /// GL 的会漏网。改为:只要 OpenGLES.framework 有该符号就用它(覆盖 SDL 的桌面指针),
    /// OpenGLES 没有时才回落到 SDL 的 addr / RTLD_DEFAULT。仅编进 iOS target,桌面/Android
    /// 走原生 SDL(返回 addr,本函数整体不参与)。
    fn gl_proc_ios_fallback(
        addr: *const std::ffi::c_void,
        procname: &str,
    ) -> *const std::ffi::c_void {
        #[cfg(target_os = "ios")]
        if let Ok(cname) = std::ffi::CString::new(procname) {
            unsafe {
                // 优先从 OpenGLES.framework 专属 handle 解析(避开桌面 OpenGL.framework 同名符号)。
                let gles_path = b"/System/Library/Frameworks/OpenGLES.framework/OpenGLES\0"
                    .as_ptr() as *const libc::c_char;
                let mut gles = libc::dlopen(gles_path, libc::RTLD_NOLOAD | libc::RTLD_LAZY);
                if gles.is_null() {
                    gles = libc::dlopen(gles_path, libc::RTLD_LAZY);
                }
                if !gles.is_null() {
                    let sym = libc::dlsym(gles, cname.as_ptr());
                    if !sym.is_null() {
                        return sym as *const std::ffi::c_void;
                    }
                }
                // OpenGLES 无该符号:SDL 的 addr 非空则用它,否则 RTLD_DEFAULT 兜底。
                if !addr.is_null() {
                    return addr;
                }
                let sym = libc::dlsym(libc::RTLD_DEFAULT, cname.as_ptr());
                if !sym.is_null() {
                    return sym as *const std::ffi::c_void;
                }
            }
        }
        // [补完 2026-09-15] 消除非 iOS 平台的 "unused variable: procname" 告警:procname 只在上面的 iOS 分支里用,
        // 这里显式丢弃,行为不变。
        #[cfg(not(target_os = "ios"))]
        let _ = procname;
        addr
    }

    pub fn set_share_with_current_context(&self, value: bool) {
        self.video_ctx
            .gl_attr()
            .set_share_with_current_context(value)
    }

    pub unsafe fn make_gl_context_current(&self, gl_ctx: &GLContext) {
        self.window.gl_make_current(&gl_ctx.0).unwrap();
    }

    /// Make the internal OpenGL ES context (for splash screen and UI rendering)
    /// current.
    #[must_use]
    pub fn make_internal_gl_ctx_current<'win>(&'win mut self) -> Box<dyn GLES + 'win> {
        // The invariant is held up here - since the instance we return is
        // bound to the lifetime of window, it can't outlive the internal GL
        // context and can't outlive the window.
        let gl_ins = unsafe {
            self.internal_gl_ins
                .as_mut()
                .unwrap()
                .make_current_unchecked_for_window(
                    &mut |gl_ctx| self.window.gl_make_current(&gl_ctx.0).unwrap(),
                    &mut |s| {
                        Self::gl_proc_ios_fallback(
                            self.video_ctx.gl_get_proc_address(s) as *const _,
                            s,
                        )
                    },
                )
        };
        gl_ins
    }

    fn display_splash(&mut self) {
        assert!(self.splash_image.is_some());

        // OpenGL ES expects bottom-to-top row order for image data, but our
        // image data will be top-to-bottom. A reflection transform compensates.
        let matrix = self.rotation_matrix().multiply(&Matrix::y_flip());
        let (vx, vy, vw, vh) = self.viewport();
        let viewport = (vx, vy + self.viewport_y_offset(), vw, vh);

        let image = self.splash_image.as_ref().unwrap();
        let window_fbo = self.default_framebuffer();
        // [补完 2026-09-15] 只有下面 iOS 分支(swap 前绑回 viewRenderbuffer)用到它;非 iOS 平台不取,
        // 消除 "unused variable: window_rbo" 告警,行为不变。
        #[cfg(target_os = "ios")]
        let window_rbo = self.default_renderbuffer();
        // [MoleWorld 智能分辨率] 完整 drawable 尺寸,供 present_frame 的 --ambient-fill。
        let full_size = self.window.drawable_size();

        unsafe {
            let mut gl_ctx = self
                .internal_gl_ins
                .as_mut()
                .unwrap()
                .make_current_unchecked_for_window(
                    &mut |gl_ctx| self.window.gl_make_current(&gl_ctx.0).unwrap(),
                    &mut |s| {
                        Self::gl_proc_ios_fallback(
                            self.video_ctx.gl_get_proc_address(s) as *const _,
                            s,
                        )
                    },
                );

            use crate::gles::gles11_raw as gles11; // constants only
            log!("[splash] GL context current (default VAO ensured); uploading splash texture");

            let mut texture = 0;
            gl_ctx.GenTextures(1, &mut texture);
            gl_ctx.BindTexture(gles11::TEXTURE_2D, texture);
            let (width, height) = image.dimensions();
            gl_ctx.TexImage2D(
                gles11::TEXTURE_2D,
                0,
                gles11::RGBA as _,
                width as _,
                height as _,
                0,
                gles11::RGBA,
                gles11::UNSIGNED_BYTE,
                image.pixels().as_ptr() as *const _,
            );
            gl_ctx.TexParameteri(
                gles11::TEXTURE_2D,
                gles11::TEXTURE_MIN_FILTER,
                gles11::LINEAR as _,
            );
            gl_ctx.TexParameteri(
                gles11::TEXTURE_2D,
                gles11::TEXTURE_MAG_FILTER,
                gles11::LINEAR as _,
            );
            // [MoleWorld iOS] The splash texture is NPOT (image-sized). iOS
            // native GLES1 requires CLAMP_TO_EDGE wrap for NPOT textures to be
            // complete; the default GL_REPEAT leaves it incomplete and the
            // textured present draws solid white (the "白色闪一下" the device
            // shows). Harmless on desktop. See composition.rs for the full note.
            // [MoleWorld] CLAMP only on iOS; Mac keeps REPEAT (default). present_frame on
            // Mac rotates texcoords via the TEXTURE matrix outside [0,1] where REPEAT wraps
            // correctly and CLAMP_TO_EDGE would smear the splash into vertical bands.
            #[cfg(target_os = "ios")]
            {
                gl_ctx.TexParameteri(
                    gles11::TEXTURE_2D,
                    gles11::TEXTURE_WRAP_S,
                    gles11::CLAMP_TO_EDGE as _,
                );
                gl_ctx.TexParameteri(
                    gles11::TEXTURE_2D,
                    gles11::TEXTURE_WRAP_T,
                    gles11::CLAMP_TO_EDGE as _,
                );
            }

            log!("[splash] texture ready; calling present_frame (first GL draw / DrawArrays)");
            present_frame(
                gl_ctx.as_mut(),
                viewport,
                full_size,
                matrix,
                /* virtual_cursor_visible_at: */ None,
                window_fbo,
            );
            log!("[splash] present_frame returned OK");
            // [MoleWorld iOS] swap 前把 viewRenderbuffer 绑回 GL_RENDERBUFFER(SDL presentRenderbuffer 契约)。
            #[cfg(target_os = "ios")]
            gl_ctx.BindRenderbufferOES(gles11::RENDERBUFFER_OES, window_rbo);

            gl_ctx.DeleteTextures(1, &texture);
        };

        self.window.gl_swap_window();
        log!("[splash] gl_swap_window done — splash displayed");

        // hold onto GL context so the image doesn't disappear, and hold
        // onto image so we can rotate later if necessary
    }

    /// Swap front-buffer and back-buffer so the result of OpenGL rendering is
    /// presented.
    /// [MoleWorld iOS] 窗口的默认 framebuffer(见字段注释)。供 present_frame 绘制前绑定。
    pub fn default_framebuffer(&self) -> crate::gles::gles11_raw::types::GLuint {
        self.default_framebuffer
    }

    /// [MoleWorld iOS] 窗口的默认 viewRenderbuffer(见字段注释)。各 present 路径 swap 前绑回。
    pub fn default_renderbuffer(&self) -> crate::gles::gles11_raw::types::GLuint {
        self.default_renderbuffer
    }

    /// [MoleWorld iOS] See the `backgrounded` field. While true, every GL /
    /// present path must early-out so we never touch the GPU in the true
    /// background (iOS kills any app that does).
    pub fn is_backgrounded(&self) -> bool {
        self.backgrounded
    }
    pub fn set_backgrounded(&mut self, value: bool) {
        crate::mole_watchdog::BACKGROUNDED.store(value, std::sync::atomic::Ordering::Relaxed);
        if self.backgrounded != value {
            log!(
                "[MoleWorld iOS] backgrounded = {} (GL gate {})",
                value,
                if value { "ON" } else { "OFF" }
            );
        }
        self.backgrounded = value;
    }

    pub fn swap_window(&self) {
        // [MoleWorld iOS] Never flush to the GPU while truly backgrounded — a
        // background present is a guaranteed 0x8badf00d kill by iOS. (Backstop;
        // the present entry points already early-out before emitting any GL.)
        if self.backgrounded {
            return;
        }
        self.window.gl_swap_window();
    }

    /// Consider the emulated device to be rotated to a particular orientation.
    ///
    /// On a PC or laptop, this will make the window be rotated so the app
    /// content appears upright. On a mobile device, this might do something
    /// else, because the user can physically rotate the screen.
    pub fn rotate_device(&mut self, new_orientation: DeviceOrientation) {
        assert!(self.on_main_stack);
        if new_orientation == self.device_orientation {
            return;
        }

        if !self.fullscreen && !Self::rotatable_fullscreen() {
            let (width, height) = if Self::rotatable_fullscreen() {
                set_sdl2_orientation(new_orientation);
                rotate_fullscreen_size(new_orientation, self.window.size())
            } else {
                size_for_orientation(self.device_family, new_orientation, self.scale_hack)
            };

            // macOS quirk: when resizing the window, the new framebuffer's size
            // is apparently max(new_size, old_size) in each dimension, but the
            // viewport is positioned wrong on the y axis for some reason, so we
            // need to apply an offset.
            // Recreating the OpenGL context was an alternative workaround, but
            // that apparently stops other OpenGL contexts drawing to the
            // framebuffer!
            #[cfg(target_os = "macos")]
            {
                let (_old_width, old_height) = self.window.size();
                self.max_height = self.max_height.max(old_height).max(height);
                self.viewport_y_offset = self.max_height - height;
            }

            self.window.set_size(width, height).unwrap();
        }

        if Self::rotatable_fullscreen() {
            set_sdl2_orientation(new_orientation);
            // Hack: from reading SDL2's source code, it seems that SDL2 will
            // only re-do the orientation when changing whether a window is
            // "resizeable" (can be rotated). You can't set the resizeable state
            // on a fullscreen window, so it must be temporarily stop being
            // fulscreen.
            // Apparently, doing this does result in resizing the window.
            self.window
                .set_fullscreen(sdl2::video::FullscreenType::Off)
                .unwrap();
            unsafe {
                let window_raw = self.window.raw();
                sdl2_sys::SDL_SetWindowResizable(window_raw, sdl2_sys::SDL_bool::SDL_FALSE);
                sdl2_sys::SDL_SetWindowResizable(window_raw, sdl2_sys::SDL_bool::SDL_TRUE);
            }
            self.window
                .set_fullscreen(sdl2::video::FullscreenType::Desktop)
                .unwrap();
        }

        self.device_orientation = new_orientation;

        if self.splash_image.is_some() {
            self.display_splash();
        }
    }

    pub fn device_family(&self) -> DeviceFamily {
        self.device_family
    }

    /// Returns the current device orientation
    pub fn current_rotation(&self) -> DeviceOrientation {
        self.device_orientation
    }

    /// Get the size in pixels of the window without rotation or scaling.
    ///
    /// The aspect ratio, scale and orientation reflect the guest app's view of
    /// the world.
    pub fn size_unrotated_unscaled(&self) -> (u32, u32) {
        size_for_orientation(
            self.device_family,
            DeviceOrientation::Portrait,
            NonZeroU32::new(1).unwrap(),
        )
    }

    /// [MoleWorld 智能分辨率] 完整 drawable 尺寸(整个窗口/全屏区,像素)。present 传给
    /// present_frame 判断 letterbox 空白、做 --ambient-fill 环境补边。
    /// [2026-10-24] 按当前画布与显示器 DPI 重算触屏起拖阈值(见 init_touch_drag_slop)。建窗完成后算一次,窗口尺寸变化
    /// (iPhone Duo 展开/合上:内外屏物理尺寸不同,同样 768 个逻辑点对应的毫米数差约三分之一)时再算。
    fn refresh_touch_drag_slop(&self) {
        let (pw, ph) = self.device_family.portrait_size();
        init_touch_drag_slop(&self.video_ctx, &self.window, pw.min(ph));
    }

    /// [2026-10-29] 画布尺寸变化时记一行日志:新画布像素、画布比例与游戏逻辑比例之差、当前视口。同一尺寸只记一次。
    fn log_canvas_size_change(&self) {
        static LAST: std::sync::Mutex<(u32, u32)> = std::sync::Mutex::new((0, 0));
        let (dw, dh) = self.window.drawable_size();
        {
            let mut last = LAST.lock().unwrap_or_else(|p| p.into_inner());
            if *last == (dw, dh) || dw == 0 || dh == 0 {
                return;
            }
            *last = (dw, dh);
        }
        let (aw, ah) = size_for_orientation(self.device_family, self.device_orientation, self.scale_hack);
        let canvas = dw.max(dh) as f32 / dw.min(dh) as f32;
        let logical = aw.max(ah) as f32 / aw.min(ah).max(1) as f32;
        log!(
            "[MOLE-RES] 画布尺寸变化 {}x{}(比例 {:.4}),游戏逻辑比例 {:.4},相差 {:.2}%,视口 {:?}",
            dw,
            dh,
            canvas,
            logical,
            (canvas / logical - 1.0).abs() * 100.0,
            self.viewport()
        );
        // 画布与场景横竖不一致,就是又撞上了「横屏应用拿到竖的窗口」(iPad 错位),日志里一眼能看出来。
        #[cfg(target_os = "ios")]
        log!("[MOLE-RES] 当前场景 {:?}(点)", ios_scene_size());
    }

    /// 安卓:画布还在途中——整块屏还没转到横屏,或已经横过来但系统栏还没收(只差状态栏、导航栏那一条)。
    /// 比 4:3 还方的屏幕怎么转都按 4:3 算,竖着也不用等。
    #[cfg(target_os = "android")]
    fn canvas_in_transition(&self) -> bool {
        let Ok(db) = self.video_ctx.display_bounds(0) else {
            return false;
        };
        let (long, short) = (
            db.width().max(db.height()) as f32,
            db.width().min(db.height()) as f32,
        );
        let (dw, dh) = self.window.drawable_size();
        let (w, h) = (dw as f32, dh as f32);
        let turning = h > w && w >= short * 0.97 && h >= long * 0.85 && long * 3.0 > short * 4.0;
        let bars = w >= h && w >= long * 0.85 && h >= short * 0.80 && h < short * 0.97;
        turning || bars
    }

    /// [2026-12-24 第二十轮] 手机、平板自动铺屏:逻辑屏按画布(系统实际给这个应用的大小)的比例算,而不是按整块物理屏。
    /// 两者不一致的情形:系统让开刘海、安卓大屏把横屏应用放进信箱窗口、分屏或小窗里启动、先建竖屏画布再转横。
    /// 建窗后调一次,游戏读到屏幕尺寸之前画布再变就再调;读过之后布局已定,先由 [Self::viewport] 等比居中补边,
    /// 差得多再由 mole_reflow 找空闲时机重建场景。
    pub fn fit_logical_screen_to_canvas(&self) {
        if !system_sized_canvas()
            || !fill_screen_requested()
            || guest_portrait_override().is_some()
            || SCREEN_SIZE_USED.load(std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        let Some((short, long)) = auto_portrait() else {
            return;
        };
        let (dw, dh) = self.window.drawable_size();
        if dw == 0 || dh == 0 {
            return;
        }
        let dh = if is_narrow_window(&self.video_ctx, dw, dh) { dw * 3 / 4 } else { dh };
        // 点与像素换算的零头(不到 0.5%)不算变化。
        let canvas = (dw.max(dh) as f32 / dw.min(dh) as f32).clamp(4.0 / 3.0, fill_max_aspect());
        if (canvas / (long as f32 / short as f32) - 1.0).abs() > 0.005 {
            set_auto_portrait(self.device_family, dw, dh, "画布");
        }
    }

    /// [2026-12-24 第二十轮] 游戏布局定死之后画布比例又变了:返回该换成的逻辑屏(短, 长),不用重排时返回 None
    /// (桌面窗口、--logical-size、普通手机全屏恒为 None)。
    pub fn reflow_target(&self) -> Option<(u32, u32)> {
        if !system_sized_canvas()
            || !fill_screen_requested()
            || guest_portrait_override().is_some()
            || !SCREEN_SIZE_USED.load(std::sync::atomic::Ordering::Relaxed)
        {
            return None;
        }
        let (short, long) = auto_portrait()?;
        let (dw, dh) = self.window.drawable_size();
        if dw == 0 || dh == 0 {
            return None;
        }
        // 整块竖屏(手机还没转过来):等它转正。
        if dh as f32 / dw as f32 > 1.9 && !is_narrow_window(&self.video_ctx, dw, dh) {
            return None;
        }
        // 竖着的画布(上下分屏、窄窗口)里放横屏画面,4:3 占得最大。
        let wide = dw >= dh;
        let target = if wide {
            compute_fill_portrait(short, dw, dh)
        } else {
            compute_fill_portrait(short, 4, 3)
        };
        let (new, now) = (target.1 as f32, long as f32);
        let need = if wide {
            REFLOW_MIN_GAIN_WIDE
        } else {
            REFLOW_MIN_GAIN_TALL
        };
        ((new / now).max(now / new) - 1.0 > need).then_some(target)
    }

    /// 只给 mole_reflow 用。会重算起拖阈值,安卓要进 Java 取 DPI,必须在主栈上调(on_parent_stack_in_coroutine)。
    pub fn set_logical_screen_for_reflow(&self, (short, long): (u32, u32)) {
        assert!(self.on_main_stack);
        AUTO_PORTRAIT.store(
            (u64::from(short) << 32) | u64::from(long),
            std::sync::atomic::Ordering::Relaxed,
        );
        let (dw, dh) = self.window.drawable_size();
        log!(
            "[MOLE-RES] 运行中重排:画布 {}x{} → guest 逻辑屏 portrait={}x{}(landscape={}x{})",
            dw, dh, short, long, long, short
        );
        self.refresh_touch_drag_slop();
    }

    /// 只用于桌面测试(MOLE_TEST_CANVAS):运行中改画布大小,模拟折叠屏开合、分屏、iPad 窗口缩放。要在宿主主栈上调用。
    pub fn resize_test_canvas(&mut self, width: u32, height: u32) -> bool {
        assert!(self.on_main_stack);
        test_canvas_active() && self.window.set_size(width, height).is_ok()
    }

    pub fn drawable_size(&self) -> (u32, u32) {
        self.window.drawable_size()
    }

    /// Get the region of the on-screen window (x, y, width, height) used to
    /// display the app content.
    ///
    /// The aspect ratio of this region always reflects the guest app's view of
    /// the world, but the scale and orientation might not.
    pub fn viewport(&self) -> (u32, u32, u32, u32) {
        let (app_width, app_height) =
            size_for_orientation(self.device_family, self.device_orientation, self.scale_hack);
        let (screen_width, screen_height) = self.window.drawable_size();

        // [MoleWorld] 「自由铺满」分支(返回整个 drawable,无 letterbox):
        //   (a) 窗口模式 + 无定制 guest 逻辑屏 = 旧默认「自由调节适配屏幕拉伸」,drawable==app 原生
        //       尺寸时逐字节等同旧行为 → 零回归;
        //   (b) ★有定制 guest 逻辑屏时(--fill-screen / --logical-size)
        //       也走这里【无条件铺满、绝不 letterbox】——因为窗口已被 resize 事件钉死在 guest 比例
        //       (见 poll_for_events 的 E::Window 分支,custom_guest_size_active() 触发锁比例),且 fullscreen
        //       下 --fill-screen 的 guest 比例=屏比例 → 铺满即等比、不变形、【永远无黑边(连拖拽瞬间都不闪)】。
        //       这是用户要的「无级调节、无黑边、不拉伸」:拖窗口=无级改大小、恒填满;换比例需重启由
        //       --fill-screen 按新屏重算(cocos2d 有改尺寸的通路,但各图层在 init 里就按当时的屏宽定好了位置,要重建场景
        //       才会重新排版,见 mole_reflow;桌面窗口不做)。
        // 仅【全屏/rotatable-fullscreen 且非定制尺寸】才落到下面的等比 letterbox(原生行为,不回归)。
        // ★以上只说桌面窗口。手机、平板的画布大小由系统决定:折叠屏开合、分屏、小窗、iPad 窗口、比 4:3 还方的内屏(逻辑屏
        //   夹在 4:3)都会让画布比例偏离逻辑比例,一律铺满就变形(近方形内屏纵向拉长一到两成,外屏启动后展开拉长约一倍)。
        //   所以相差 3.5% 以内才铺满,再大就等比居中,空边由 present 用画面延伸补上(canvas_letterbox_active)。
        // ★桌面全屏也有同样的问题:32:9 的屏幕比例超过上限 2.4,铺满会横向拉长近一半,超过 10% 时同样等比居中。
        // [MoleWorld 智能分辨率]「4:3 完美模式」--ambient-fill(仅对非定制尺寸=原生 4:3 生效):强制
        // 走下面的等比 letterbox(不 free-stretch),这样窗口/全屏下 4:3 都居中不变形、露出 letterbox
        // 空白供 present 做环境补边。定制尺寸(--fill-screen)永不 ambient(它本就铺满无空白)。
        let app_aspect = app_width as f32 / app_height as f32;
        let screen_aspect = screen_width as f32 / screen_height as f32;
        let custom = custom_guest_size_active();
        let ambient = ambient_fill_active() && !custom;
        let off = (screen_aspect / app_aspect - 1.0).abs();
        let free_stretch = if system_sized_canvas() {
            custom && off <= CANVAS_STRETCH_TOLERANCE
        } else {
            !self.fullscreen || (custom && off <= DESKTOP_STRETCH_TOLERANCE)
        };
        if free_stretch && !ambient {
            return (0, 0, screen_width, screen_height);
        }

        let (scaled_width, scaled_height) = if app_aspect < screen_aspect {
            (
                (screen_height as f32 * app_aspect).round() as u32,
                screen_height,
            )
        } else {
            (
                screen_width,
                (screen_width as f32 / app_aspect).round() as u32,
            )
        };
        let x = (screen_width - scaled_width) / 2;
        let y = (screen_height - scaled_height) / 2;
        (x, y, scaled_width, scaled_height)
    }

    /// Special offset to add to y co-ordinates, only when drawing to screen.
    pub fn viewport_y_offset(&self) -> u32 {
        #[cfg(target_os = "macos")]
        return self.viewport_y_offset;
        #[cfg(not(target_os = "macos"))]
        return 0;
    }

    /// Transformation matrix for transforming between the window's co-ordinate
    /// space and the app's original co-ordinate space when rotation is in use
    /// (see [Self::rotate_device]). This returns a matrix appropriate for
    /// rotating texture co-ordinates to display the image in the window; when
    /// rotating input co-ordinates, invert the matrix.
    pub fn rotation_matrix(&self) -> Matrix<2> {
        match self.device_orientation {
            DeviceOrientation::Portrait => Matrix::identity(),
            DeviceOrientation::PortraitUpsideDown => Matrix::z_rotation(PI),
            DeviceOrientation::LandscapeLeft => Matrix::z_rotation(-FRAC_PI_2),
            DeviceOrientation::LandscapeRight => Matrix::z_rotation(FRAC_PI_2),
        }
    }

    pub fn is_screen_saver_enabled(&self) -> bool {
        self.video_ctx.is_screen_saver_enabled()
    }
    pub fn set_screen_saver_enabled(&mut self, enabled: bool) {
        assert!(self.on_main_stack);
        match enabled {
            true => self.video_ctx.enable_screen_saver(),
            false => self.video_ctx.disable_screen_saver(),
        }
    }

    pub fn start_text_input(&self) {
        assert!(self.on_main_stack);
        // [MoleWorld] 标记文本输入激活:让物理 T 键在编辑时当普通字符(见 poll_for_events)。
        MOLE_TEXT_INPUT_ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
        unsafe {
            sdl2_sys::SDL_StartTextInput();
        }
    }
    pub fn stop_text_input(&self) {
        assert!(self.on_main_stack);
        MOLE_TEXT_INPUT_ACTIVE.store(false, std::sync::atomic::Ordering::Relaxed);
        unsafe {
            sdl2_sys::SDL_StopTextInput();
        }
    }

    /// [2026-10-29 第十一轮 R11-H-7] 安卓:游戏委托拒收了一段输入(如换头像面板拒收纯空格)后调用。
    /// SDLInputConnection 只拿自己的 Editable 与 mCommittedText 做差量,不知道游戏没收,之后输入法删掉那段
    /// 字会多补退格、删掉游戏里的真字。这里经 SDL_AndroidSendMessage 让 MainActivity 在 UI 线程对输入框
    /// restartInput(),新的输入连接从空文本开始,和刚弹出键盘时一样(删已有字走 KEYCODE_DEL 按键),键盘不收起。
    /// 其他平台没有这层差量,空操作。
    pub fn reset_text_input_connection(&self) {
        // 与 MainActivity.COMMAND_RESTART_INPUT 一致(SDL 的 COMMAND_USER = 0x8000 起为自定义命令)。
        const COMMAND_RESTART_INPUT: u32 = 0x8001;
        if !self.send_android_message(COMMAND_RESTART_INPUT, 0) {
            log!("安卓输入法:重置输入连接的消息没发出去");
        }
    }

    /// [2026-12-24 第二十轮] 给安卓 MainActivity 发一条自定义命令(见 MainActivity.onUnhandledMessage),返回是否发出去;
    /// 其他平台没有接收方,直接算成功。
    ///
    /// 必须在宿主主栈上调用(Environment::on_parent_stack_in_coroutine)。游戏代码跑在协程自己申请的栈上,安卓运行时在从 C
    /// 进 Java 的入口检查栈指针,在协程栈上会误判成栈溢出:命令没执行,还留下一个挂起的 StackOverflowError,SDL 下一次
    /// 手柄检测(每 3 秒)再进 Java 时整个进程被中止。v1.0.1 安卓包点开 2~3 秒必闪退就是这样来的。断言放在所有平台上,
    /// 哪里忘了切栈,在电脑上跑就会立刻暴露。
    pub fn send_android_message(&self, command: u32, param: i32) -> bool {
        assert!(self.on_main_stack);
        #[cfg(target_os = "android")]
        {
            extern "C" {
                fn SDL_AndroidSendMessage(command: u32, param: std::ffi::c_int) -> std::ffi::c_int;
            }
            unsafe { SDL_AndroidSendMessage(command, param) == 0 }
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = (command, param);
            true
        }
    }

    pub fn on_main_stack(&self) -> bool {
        self.on_main_stack
    }
}

pub fn open_url(env: &mut Environment, url: &str) -> Result<(), String> {
    env.on_parent_stack_in_coroutine(|_, _| sdl2::url::open_url(url).map_err(|e| e.to_string()))
}

/// [2026-10-07 第十一轮 R11-H-2] 本次运行是否已经弹过错误框(桌面入口据此决定是否对 main 返回的错误补弹)。
static ERROR_MESSAGEBOX_SHOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// [2026-10-07 第十一轮 R11-H-2] 见 ERROR_MESSAGEBOX_SHOWN。
pub fn error_messagebox_shown() -> bool {
    ERROR_MESSAGEBOX_SHOWN.load(std::sync::atomic::Ordering::Relaxed)
}

/// Show an SDL messagebox for an error (typically after a panic).
///
/// The window argument allows for passing in the parent window for the
/// messagebox, which is not required but should be done if possible.
///
/// [2026-10-07 第十一轮 R11-P2-2 / R11-H-2] 文案改成中文,并写明请玩家把日志发回来;记下已经弹过
/// (error_messagebox_shown),桌面入口对 main 返回的错误补弹时不重复弹。弹框本身失败只记日志,
/// 不再 panic(以前在 panic 处理途中再 panic 会直接终止)。
pub fn show_error_messagebox(window: Option<&Window>, error_message: &str) {
    assert!(window.is_none_or(|win| win.on_main_stack));
    ERROR_MESSAGEBOX_SHOWN.store(true, std::sync::atomic::Ordering::Relaxed);
    use sdl2::messagebox;
    let mbox = [
        messagebox::ButtonData {
            flags: messagebox::MessageBoxButtonFlag::NOTHING,
            button_id: 0,
            text: "打开日志所在文件夹",
        },
        messagebox::ButtonData {
            flags: messagebox::MessageBoxButtonFlag::NOTHING,
            button_id: 1,
            text: "关闭",
        },
    ];

    let log_hint = if cfg!(any(target_os = "ios", target_os = "android")) {
        "请在「文件」App 里找到摩尔庄园HD 文件夹,把 touchHLE_log.txt(重开游戏后是 touchHLE_log.prev.txt)发给开发者。"
    } else {
        "请点「打开日志所在文件夹」,把里面的 touchHLE_log.txt(重开游戏后是 touchHLE_log.prev.txt)发给开发者。"
    };
    let Ok(clicked_button) = messagebox::show_message_box(
        messagebox::MessageBoxFlag::ERROR,
        &mbox,
        "摩尔庄园出错了",
        &format!("游戏遇到错误,需要退出。\n\n{error_message}\n\n{log_hint}"),
        window.map(|win| &win.window),
        None,
    ) else {
        echo!("错误弹框显示失败;错误内容:{}", error_message);
        return;
    };

    match clicked_button {
        messagebox::ClickedButton::CloseButton => {}
        messagebox::ClickedButton::CustomButton(button) => {
            match button.button_id {
                // Open data directory (contains log file on android)
                0 => match crate::paths::url_for_opening_user_data_dir() {
                    Ok(url) => {
                        if let Err(e) = sdl2::url::open_url(&url).map_err(|e| e.to_string()) {
                            echo!("Couldn't open file manager at {:?}: {}", url, e);
                        } else {
                            echo!("Opened file manager at {:?}, exiting.", url);
                        }
                    }
                    Err(e) => echo!("Couldn't open file manager: {}", e),
                },
                // Close
                1 => {}
                _ => unreachable!(),
            }
        }
    }
}

/// Get current battery state from SDL2.
///
/// Returns:
/// - pct: i32 - percentage of battery remaining.
/// - status: [BatteryState] - the current status of the battery
///   (unplugged, charging, full, etc.)
pub fn get_battery_status() -> (i32, BatteryState) {
    if env::consts::OS == "android" {
        log_once!(
            "Warning: get_battery_status on Android, returning fully charged to avoid SDL crash"
        );
        // Android_JNI_GetPowerInfo is crashing with `JNI DETECTED ERROR IN
        // APPLICATION: JNI ERROR (app bug): jobject is an invalid JNI
        // transition frame reference: 0x7b1bc0c7a0 (use of invalid jobject)`
        // TODO: See if updating SDL fixes that
        return (100, BatteryState::Full);
    }
    let mut pct = 0;
    // Unfortunately, Rust-SDL2 does not expose this function yet.
    // iPhoneOS does not measure the battery in seconds remaining,
    // so we discard this argument.
    let status = unsafe { sdl2_sys::SDL_GetPowerInfo(null_mut(), &mut pct) };
    (
        pct,
        match status {
            SDL_PowerState::SDL_POWERSTATE_UNKNOWN => BatteryState::Unknown,
            SDL_PowerState::SDL_POWERSTATE_ON_BATTERY => BatteryState::OnBattery,
            SDL_PowerState::SDL_POWERSTATE_NO_BATTERY => BatteryState::NoBattery,
            SDL_PowerState::SDL_POWERSTATE_CHARGING => BatteryState::Charging,
            SDL_PowerState::SDL_POWERSTATE_CHARGED => BatteryState::Full,
        },
    )
}

pub fn get_preferred_language_codes(env: &mut Environment) -> Vec<String> {
    env.on_parent_stack_in_coroutine(|_, _| {
        sdl2::locale::get_preferred_locales()
            .map(|loc| loc.lang)
            .collect()
    })
}

pub fn get_preferred_country_codes(env: &mut Environment) -> Vec<String> {
    env.on_parent_stack_in_coroutine(|_, _| {
        sdl2::locale::get_preferred_locales()
            .filter_map(|loc| loc.country)
            .collect()
    })
}

#[cfg(test)]
mod accel_remap_tests {
    use super::android_accel_to_ipad_body as remap;

    #[test]
    fn natural_portrait_phone_unchanged() {
        // 自然竖屏手机在横屏窗口里旋转码是 90/270,原样(与改动前一致)。
        assert_eq!(remap(0.3, -0.7, Some(270)), (0.3, -0.7));
        assert_eq!(remap(0.3, -0.7, Some(90)), (0.3, -0.7));
        assert_eq!(remap(0.3, -0.7, None), (0.3, -0.7));
    }

    #[test]
    fn natural_landscape_tablet_rotated() {
        // 自然横屏平板(旋转码 0/180):M(270)⁻¹·M(180)·raw = (y, -x),翻转 180° 后同一机身换算不变(照原版)。
        assert_eq!(remap(0.3, -0.7, Some(180)), (-0.7, -0.3));
        assert_eq!(remap(0.3, -0.7, Some(0)), (-0.7, -0.3));
    }

    #[test]
    fn tablet_matches_phone_in_same_screen_orientation() {
        // 同一个「屏幕坐标系里的重力」(sx, sy):手机 r=270 时 raw = M(270)⁻¹·S = (-sy, sx);
        // 平板 r=180 时 raw = M(180)⁻¹·S = (-sx, -sy)。两者换算后应相同。
        let (sx, sy) = (0.25_f32, 0.6_f32);
        let phone = remap(-sy, sx, Some(270));
        let tablet = remap(-sx, -sy, Some(180));
        assert_eq!(phone, tablet);
    }
}

/// [2026-10-07 第十一轮 R11-P2-3] iOS 切后台存档的后台执行时间。
///
/// 根因:原版在 -[iMoleVillageAppDelegate applicationWillResignActive:] 里同步 saveToLocal:(0x1009e)后才返回;
/// touchHLE 里 SDL 的 UIKit 回调只把事件记进队列就返回,游戏的失活/进后台处理(主村存档、岛档落盘)要等运行循环
/// 取到事件后才跑(ui_application::resign_active / did_enter_background)。没有申请后台执行时间时,iOS 在
/// applicationDidEnterBackground 返回后很快就挂起进程,存档可能跑到一半被挂起,之后被系统杀掉 / 上滑强退就回滚,
/// 两份主档之间被截断还会出现「钱扣了东西没到」。SDL 文档也写明 iOS 在事件送达后可能不再给任何处理时间。
///
/// 做法:SDL 把失活事件交给我们时(与 UIKit 真正进后台不在同一轮泵事件里)调 -[UIApplication
/// beginBackgroundTaskWithExpirationHandler:] 开始一个后台任务;ui_application 在进后台的原版回调与岛档落盘跑完、
/// 或只是失活又回到激活(控制中心、来电横幅)时调 [end] 结束;到期回调也结束,不会因为没结束被系统杀。
/// 到期回调是一个静态全局块(_NSConcreteGlobalBlock),不需要额外依赖。全部在主线程调用;只在 iOS。
#[cfg(target_os = "ios")]
pub(crate) mod ios_save_task {
    use std::ffi::{c_char, c_void};
    use std::sync::atomic::{AtomicUsize, Ordering};

    extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_msgSend();
        static _NSConcreteGlobalBlock: [*const c_void; 32];
    }

    #[repr(C)]
    struct BlockDescriptor {
        reserved: usize,
        size: usize,
    }

    #[repr(C)]
    struct GlobalBlock {
        isa: *const c_void,
        flags: i32,
        reserved: i32,
        invoke: unsafe extern "C" fn(*const GlobalBlock),
        descriptor: *const BlockDescriptor,
    }
    unsafe impl Sync for GlobalBlock {}

    const BLOCK_IS_GLOBAL: i32 = 1 << 28;
    static DESCRIPTOR: BlockDescriptor = BlockDescriptor {
        reserved: 0,
        size: std::mem::size_of::<GlobalBlock>(),
    };
    static EXPIRATION_HANDLER: GlobalBlock = GlobalBlock {
        isa: std::ptr::addr_of!(_NSConcreteGlobalBlock) as *const c_void,
        flags: BLOCK_IS_GLOBAL,
        reserved: 0,
        invoke: on_expire,
        descriptor: &DESCRIPTOR,
    };

    /// 当前后台任务号;0 = UIBackgroundTaskInvalid。
    static TASK: AtomicUsize = AtomicUsize::new(0);

    unsafe fn shared_application() -> *mut c_void {
        let send: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        send(
            objc_getClass(c"UIApplication".as_ptr()),
            sel_registerName(c"sharedApplication".as_ptr()),
        )
    }

    unsafe extern "C" fn on_expire(_block: *const GlobalBlock) {
        end("系统给的后台时间到期");
    }

    /// 开始一个后台任务(已有就不重复开)。
    pub(crate) fn begin() {
        if TASK.load(Ordering::Relaxed) != 0 {
            return;
        }
        let task = unsafe {
            let app = shared_application();
            if app.is_null() {
                return;
            }
            let send: unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void) -> usize =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            send(
                app,
                sel_registerName(c"beginBackgroundTaskWithExpirationHandler:".as_ptr()),
                std::ptr::addr_of!(EXPIRATION_HANDLER) as *const c_void,
            )
        };
        if task != 0 {
            TASK.store(task, Ordering::Relaxed);
            log!("[生命周期] iOS 失活:已申请后台执行时间,原版失活/进后台存档跑完后再交还");
        }
    }

    /// 结束后台任务(没有就什么都不做)。
    pub(crate) fn end(reason: &str) {
        let task = TASK.swap(0, Ordering::Relaxed);
        if task == 0 {
            return;
        }
        unsafe {
            let app = shared_application();
            if app.is_null() {
                return;
            }
            let send: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            send(app, sel_registerName(c"endBackgroundTask:".as_ptr()), task);
        }
        log!("[生命周期] iOS 交还后台执行时间({})", reason);
    }
}
