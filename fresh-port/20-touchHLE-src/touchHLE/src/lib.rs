/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! touchHLE is a high-level emulator (HLE) for early iOS apps.
//!
//! In various places, the terms "guest" and "host" are used to distinguish
//! between the emulated application (the "guest") and the emulator itself (the
//! "host"), and more generally, their different environments.
//! For example:
//! - The guest is a 32-bit application, so a "guest pointer" is 32 bits.
//! - The host is a 64-bit application, so a "host pointer" is 64 bits.
//! - The guest can only directly access "guest memory".
//! - The host can access both "guest memory" and "host memory".
//! - A "guest function" is emulated Arm code, usually from the app binary.
//! - A "host function" is a Rust function that is part of this emulator.

// Allow the crate to have a non-snake-case name (touchHLE).
// This also allows items in the crate to have non-snake-case names.
#![allow(non_snake_case)]
// The documentation for this crate is intended to include private items.
// rustdoc complains about some public macros that link to private items, but
// we're forced to make those macros public by the weird macro scoping rules,
// so this warning is unhelpful.
#![allow(rustdoc::private_intra_doc_links)]

#[macro_use]
mod log;
mod abi;
mod audio;
mod bundle;
mod cpu;
mod debug;
mod dyld;
mod environment;
mod font;
mod frameworks;
mod fs;
mod gdb;
mod gles;
mod image;
mod libc;
mod licenses;
mod mach_o;
mod matrix;
mod mem;
mod mole_activity;
mod mole_anim;
mod mole_cheats;
mod mole_dev;
mod mole_diag;
mod mole_framecheck;
mod mole_host;
mod mole_items;
pub mod mole_perf;
pub mod fxhash;
// [iOS⇄main 合并 2026-09-24] 唯一调用方是下面 cfg(target_os = "ios") 的 ios_entry;模块里直接声明了
// csops / mach_vm_remap / MAP_JIT 等 Apple 专属符号,门控掉以免 Windows/Linux/安卓构建链接到不存在的符号。
#[cfg(target_os = "ios")]
pub mod mole_jitprobe;
pub mod mole_watchdog;
mod mole_menu;
mod mole_reflow;
mod mole_savebak;
mod mole_sysinfo;
mod mole_uid;
mod objc;
mod save_reset;
mod options;
mod paths;
mod stack;
mod window;

// Environment is used very frequently used and used to be in this module, so
// it is re-exported to avoid having to update lots of imports. The other things
// probably shouldn't be, but they need a new home (TODO).
// Unlike its siblings, this module should be considered private and only used
// via re-exports.
use environment::{Environment, MutexId, MutexType, ThreadId, PTHREAD_MUTEX_DEFAULT};

use std::path::PathBuf;

pub use touchHLE_version::*;

/// This is the true entry point on Android (SDLActivity calls it after
/// initialization). On other platforms the true entry point is in src/bin.rs.
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "C" fn SDL_main(
    _argc: std::ffi::c_int,
    _argv: *const *const std::ffi::c_char,
) -> std::ffi::c_int {
    // Rust's default panic handler prints to stderr, but on Android that just
    // gets discarded, so we set a custom hook to make debugging easier.
    std::panic::set_hook(Box::new(|info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            s
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s
        } else {
            "(non-string payload)"
        };
        if let Some(location) = info.location() {
            echo!("Panic at {}: {}", location, payload);
        } else {
            echo!("Panic: {}", payload);
        }
    }));

    // [MoleWorld 点击即玩] touchHLE 默认传空参数 → 弹出 app 选择器。这里改为:把内置在
    // APK assets 里的 MoleWorld.ipa 复制到外部存储的 touchHLE_apps/(touchHLE 的
    // BundleData 只能从真实文件路径加载,读不了 APK asset),再用该路径直接启动 → 跳过
    // 选择器 = 双击图标即玩。首次启动、以及换装新版 APK 后各复制一次(见 ensure_bundled_moleworld);
    // 更新失败时继续用旧拷贝,连旧拷贝都没有才退回选择器(至少不崩)。
    let args: Vec<String> = match ensure_bundled_moleworld() {
        Some(ipa_path) => vec![
            String::from("touchHLE"), // argv[0],main() 会跳过
            ipa_path,
            String::from("--landscape-right"),
            String::from("--device-family=ipad"),
            // [2026-10-05 v0.0.8] 与 iOS 入口一致:按真机屏幕比例算 guest 逻辑屏(短边锁 768、长边随屏比、钳在 [4:3, 2.4]),
            // 全面屏铺满、不拉伸;以前安卓不传,宽屏手机两侧各留一条大黑边。4:3 平板算出来仍是 1024x768,与原来一样。
            String::from("--fill-screen"),
        ],
        // [2026-10-07 第十一轮 R11-H-4] 复制失败且没有旧拷贝:以前参数留空 → main 进英文应用选择器「No apps were found」,
        //   玩家看不到真正原因。现在弹中文说明(需要多少空间、失败原因)后退出。
        None => {
            let reason = BUNDLED_COPY_ERROR
                .lock()
                .ok()
                .and_then(|e| e.clone())
                .unwrap_or_else(|| "未知原因".to_string());
            window::show_error_messagebox(None, &reason);
            return 0;
        }
    };
    match main(args.into_iter()) {
        Ok(_) => echo!("touchHLE finished"),
        Err(e) => echo!("touchHLE errored: {e:?}"),
    }
    0
}

/// [MoleWorld 点击即玩] 确保内置游戏已落到外部存储,返回其 .ipa 路径(失败返回 None)。
/// 游戏以单个 MoleWorld.ipa 内置于 APK assets(见 CI 的"内置 MoleWorld 到 assets"步骤),
/// 复制到 touchHLE_apps/MoleWorld.ipa;同一构建内复用,换装新版 APK 后重新复制一次。
/// [2026-09-16] X2-01 以前只要 target 存在就直接复用,而外部存储目录在 APK 覆盖升级后保留:v0.0.4 装机时复制的
///   无限贝壳破解版 IPA、以及之后新增的宽版底图等资源,老用户永远拿不到。现在旁边写一个戳文件,内容是本次构建的
///   版本串(用户版本 + CI 注入的提交短 hash + git describe)。戳与本构建一致才复用;缺戳(旧版本复制的)或不一致
///   (换了 APK)就重新复制。启动时只读几十字节的戳,不用每次都把几百 MB 的 asset 读一遍来比大小。
///   已知限制:本地同一提交反复出包时戳不变,不会重复复制(需要时删掉戳文件或清应用数据)。
/// [2026-10-07 第十一轮 R11-H-4] 内置游戏包复制失败的中文原因(给玩家看的),SDL_main 在没有可用拷贝时弹出来。
#[cfg(target_os = "android")]
static BUNDLED_COPY_ERROR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

#[cfg(target_os = "android")]
fn ensure_bundled_moleworld() -> Option<String> {
    use std::io::{Seek, SeekFrom, Write};
    let apps_dir = paths::user_data_base_path().join(paths::APPS_DIR);
    let target = apps_dir.join("MoleWorld.ipa");
    // 戳文件和下面的临时文件扩展名都不是 .ipa/.app,应用选择器(app_picker.rs enumerate_apps)会跳过它们。
    let stamp = apps_dir.join("MoleWorld.ipa.stamp");
    let build_id = format!("{} | {}", crate::mole_sysinfo::version(), VERSION);
    let have_old = target.is_file();
    if have_old
        && std::fs::read_to_string(&stamp)
            .map(|s| s.trim() == build_id.as_str())
            .unwrap_or(false)
    {
        return Some(target.to_string_lossy().into_owned());
    }
    // 更新失败时:有旧拷贝就照旧用旧的(与改动前的行为一致;旧破解包的贝壳写死由
    // mole_cheats::restore_cracked_vipgold 兜底),没有旧拷贝才返回 None 退回选择器。
    let fallback = || {
        if have_old {
            echo!("[MoleWorld] 更新内置游戏失败,继续使用已有的 {:?}", target);
            Some(target.to_string_lossy().into_owned())
        } else {
            None
        }
    };
    if let Err(e) = std::fs::create_dir_all(&apps_dir) {
        echo!("[MoleWorld] 创建目录 {:?} 失败: {:?}", apps_dir, e);
        return fallback();
    }
    // [2026-10-07 第十一轮 R11-H-4] 失败原因记下来:没有旧拷贝时 SDL_main 用中文弹框告诉玩家,而不是进英文应用选择器。
    let note_failure = |what: String, size: Option<u64>| {
        let need = size
            .map(|n| format!("约 {} MB", n.div_ceil(1024 * 1024) + 50))
            .unwrap_or_else(|| "几百 MB".to_string());
        if let Ok(mut slot) = BUNDLED_COPY_ERROR.lock() {
            *slot = Some(format!(
                "第一次打开游戏(或更新后)需要把内置的游戏包复制到手机存储里,但复制失败了:{what}\n\n\
                 请确认手机至少还有{need}可用空间,然后重新打开游戏。"
            ));
        }
    };
    // 从 APK assets 读取内置的 MoleWorld.ipa(经 SDL2 的 Android assets 封装)。
    // [2026-10-07 第十一轮 R11-H-4] 改成流式复制(std::io::copy),不再 read_to_end 把整份一百多 MB 读进内存。
    let mut rf = match paths::ResourceFile::open("MoleWorld.ipa") {
        Ok(rf) => rf,
        Err(e) => {
            echo!("[MoleWorld] 打开内置 MoleWorld.ipa(APK asset)失败: {}", e);
            note_failure(format!("打不开安装包里的游戏包({e})"), None);
            return fallback();
        }
    };
    let size = rf.get().seek(SeekFrom::End(0)).ok();
    if let Err(e) = rf.get().seek(SeekFrom::Start(0)) {
        echo!("[MoleWorld] 读取内置 MoleWorld.ipa 失败: {:?}", e);
        note_failure(format!("读取安装包里的游戏包出错({e})"), size);
        return fallback();
    }
    // 先写同目录的临时文件并落盘,再 rename 原子替换:中途被杀或空间不足,都不会留下半截的 MoleWorld.ipa。
    let tmp = apps_dir.join("MoleWorld.ipa.tmp");
    let written = std::fs::File::create(&tmp).and_then(|mut f| {
        std::io::copy(rf.get(), &mut f)?;
        f.flush()?;
        f.sync_all()
    });
    if let Err(e) = written {
        echo!("[MoleWorld] 写入 {:?} 失败: {:?}", tmp, e);
        let _ = std::fs::remove_file(&tmp);
        note_failure(format!("写入手机存储出错({e})"), size);
        return fallback();
    }
    if let Err(e) = std::fs::rename(&tmp, &target) {
        echo!("[MoleWorld] 替换 {:?} 失败: {:?}", target, e);
        let _ = std::fs::remove_file(&tmp);
        note_failure(format!("替换游戏包出错({e})"), size);
        return fallback();
    }
    // 戳最后写:替换成功后才记下本构建。戳写失败只会让下次启动再复制一遍,不会误用旧包。
    if let Err(e) = std::fs::write(&stamp, &build_id) {
        echo!(
            "[MoleWorld] 写入戳文件 {:?} 失败: {:?}(下次启动会再复制一次)",
            stamp,
            e
        );
    }
    echo!(
        "[MoleWorld] 已{}内置游戏到 {:?}({} 字节)",
        if have_old { "更新" } else { "复制" },
        target,
        size.unwrap_or(0)
    );
    Some(target.to_string_lossy().into_owned())
}

/// iOS entry, called from the app executable's `SDL_UIKitRunApp` callback in
/// bin.rs (that callback is the `SDL_main_func` SDL invokes after UIApplication
/// setup). Defined as a normal `pub fn` (NOT `#[no_mangle]`) so it survives
/// cross-crate fat-LTO when the bin references it — a bare `#[no_mangle]` symbol
/// in the lib gets internalized by the lib's LTO and isn't visible to the bin.
/// The game (MoleWorld.ipa) is bundled inside the .app; we load it directly from
/// the read-only bundle (BundleData reads the zip in place, no copy) and skip the
/// app picker → tap the icon to play. Saves go to the writable pref_path (see
/// paths.rs get_macos_bundled_resources_path iOS arm).
#[cfg(target_os = "ios")]
pub fn ios_entry() {
    std::panic::set_hook(Box::new(|info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            s
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s
        } else {
            "(non-string payload)"
        };
        if let Some(location) = info.location() {
            echo!("Panic at {}: {}", location, payload);
        } else {
            echo!("Panic: {}", payload);
        }
    }));

    // [扫描修 2026-09-15] iOS 黑屏脚手架拆除(present.rs 里的 4 个真修复保留不动)。
    // 这里曾有两类临时改动,都已删除,勿复活:
    //  ① 分辨率实验三件套(用 set_var 强开的铺屏环境变量 / MOLE_HIDPI / --scale-hack=2):把 guest 逻辑屏改成
    //     与物理屏不匹配的尺寸,dump 出现精确对半黑白,早已注释停用。[2026-09-16] B-06 铺屏的环境变量入口已从
    //     window.rs 删除;现在只由下面的 --fill-screen 按真机屏比算逻辑屏,尺寸与屏幕一致,不是当年的错配。
    //  ② 强开 MOLE_DIAG:每帧 glReadPixels 截帧,在真机 TBDR GPU 上会 resolve+discard 掉随后
    //     presentRenderbuffer 要呈现的 renderbuffer → 屏幕黑(见 mole_diag.rs diag_enabled 的注释),
    //     是真机黑屏元凶之一。桌面截帧仍由外部环境变量 MOLE_DIAG=1 开启,不受影响。
    // 同时删去冗余的 --scale-hack=1:options.rs 默认值就是 1,默认选项文件也没给本游戏设 scale-hack。

    // [MoleWorld iOS · JIT 探针] 让设备自己回答「能不能拿到可执行内存」,别再引用旧结论(见 mole_jitprobe)。
    crate::mole_jitprobe::probe();
    crate::mole_perf::init_guest_measure();

    let base = sdl2::filesystem::base_path().unwrap_or_else(|_| String::from("./"));
    let game = std::path::Path::new(&base).join("MoleWorld.ipa");
    let args = vec![
        String::from("touchHLE"), // argv[0], skipped by main()
        game.to_string_lossy().into_owned(),
        String::from("--landscape-right"),
        String::from("--device-family=ipad"),
        // [MoleWorld iOS 宽屏适配] 对齐桌面「启动摩尔庄园-宽屏.command」:按真机屏幕比例自动算 guest 逻辑屏
        // (FixedHeight Hor+,短边锁 768、长边随屏比、钳在 [4:3, 2.4])→ iPhone 全面屏铺满无黑边、不拉伸;
        // 世界场景多显示海洋,整屏底图走 X_wide.png 重定向,UI 场景由 UI43(宽屏自动开)按 4:3 原设计居中。
        // iPad(4:3)算出来仍是 1024x768,逐字节等同原路径。
        String::from("--fill-screen"),
    ];
    match main(args.into_iter()) {
        Ok(_) => echo!("touchHLE finished"),
        Err(e) => echo!("touchHLE errored: {e:?}"),
    }
}

const USAGE: &str = "\
Usage:
    touchHLE [PATH] [OPTIONS]

PATH should be a path to a .app bundle or .ipa file.

If no app path or special option is specified, a GUI app picker is displayed.

Special options:
    --help
        Display this help text.

    --copyright
        Display copyright, authorship and license information.

    --info
        Print basic information about the app bundle without running the app.
";

/// [crash logging] Windows 顶层异常过滤器:GL 调用等触发的 native 访问违例是 SEH
/// 异常、不是 Rust panic,现有 panic 钩子收不到 → 没有它日志会在崩溃处干净截断。
/// 这里在进程被系统终结前往 touchHLE_log.txt 追加一行错误,然后返回
/// EXCEPTION_CONTINUE_SEARCH(放行默认处理,进程照常崩溃退出,行为不变)。
/// 全程裸指针判空、不上 logging 锁、不 unwrap;writeln! 直写文件不经 String。
#[cfg(windows)]
unsafe extern "system" fn native_exception_filter(
    info: *const windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS,
) -> i32 {
    use std::io::Write;
    use windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_CONTINUE_SEARCH;
    let (code, addr): (u32, usize) = if !info.is_null() && !(*info).ExceptionRecord.is_null() {
        let rec = &*(*info).ExceptionRecord;
        (rec.ExceptionCode as u32, rec.ExceptionAddress as usize)
    } else {
        (0, 0)
    };
    let kind = match code {
        0xC0000005 => "access violation (segfault)",
        0xC000001D => "illegal instruction",
        0xC00000FD => "stack overflow",
        0xC0000094 => "integer divide by zero",
        _ => "native exception",
    };
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(
            crate::log::log_file_path()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| crate::paths::user_data_base_path().join("touchHLE_log.txt")),
        )
    {
        // [2026-09-16] B-08 文案里的定位标记要与日志里实际输出的一致:早期的 [marker] 已被
        // mole_sysinfo::milestone 输出的 [足迹] 取代,并补上 environment.rs 加载主程序前后的 [boot]。
        let _ = writeln!(
            f,
            "FATAL native exception 0x{:08X} ({}) at 0x{:016X} — 崩溃点见上方最后一条 [足迹]/[boot]/[splash]/[appframe] 日志",
            code, kind, addr
        );
        let _ = f.flush();
    }
    EXCEPTION_CONTINUE_SEARCH
}

/// [crash logging] 注册上面的顶层异常过滤器(仅 Windows)。
#[cfg(windows)]
fn install_native_crash_handler() {
    use windows_sys::Win32::System::Diagnostics::Debug::SetUnhandledExceptionFilter;
    // SAFETY: 仅传入一个有效的 extern "system" fn 指针。
    unsafe {
        SetUnhandledExceptionFilter(Some(native_exception_filter));
    }
}

/// [2026-10-04 第八轮 R8-D4] 关掉启动游戏的终端窗口时进程收到 SIGHUP,默认处理是直接结束进程、不存档。
/// 改成置退出请求,由主线程按关闭窗口处理(见 window::request_host_quit)。处理函数里只做一次原子写:
/// 不调 SDL、不发宿主消息、不写日志。之后写 stderr 会失败,log.rs 的 echo! 已忽略写错误。
/// 启动时 SIGHUP 已被忽略(nohup 启动)就保持忽略,不改启动者的选择。
#[cfg(all(unix, not(any(target_os = "android", target_os = "ios"))))]
fn install_sighup_handler() {
    extern "C" fn on_sighup(_sig: ::libc::c_int) {
        window::request_host_quit();
    }
    // SAFETY: sigaction 结构按 libc 定义清零后填写,处理函数只做一次无锁原子写(异步信号安全)。
    unsafe {
        let mut old: ::libc::sigaction = std::mem::zeroed();
        if ::libc::sigaction(::libc::SIGHUP, std::ptr::null(), &mut old) == 0
            && old.sa_sigaction == ::libc::SIG_IGN
        {
            log!("[生命周期] SIGHUP 启动时已被忽略(nohup 等),保持忽略");
            return;
        }
        let mut sa: ::libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_sighup as extern "C" fn(::libc::c_int) as ::libc::sighandler_t;
        ::libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = ::libc::SA_RESTART;
        if ::libc::sigaction(::libc::SIGHUP, &sa, std::ptr::null_mut()) != 0 {
            log!(
                "[生命周期] 装 SIGHUP 处理失败({}),关掉终端时不会先存档",
                std::io::Error::last_os_error()
            );
        }
    }
}

/// [2026-10-07 第十一轮 R11-H-2] 命令行是否允许错误弹框(--no-error-popup 关掉;无头测试脚本都带它)。
static POPUP_ERRORS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// [2026-10-07 第十一轮 R11-H-2] 桌面入口(bin.rs)在 main 返回错误后调用:本次还没弹过错误框、命令行也没关弹框时,
/// 用中文错误框告诉玩家。Windows 发行版是图形程序,没有控制台,以前建窗之前的错误(找不到游戏包、选项错误等)
/// 只写进看不见的 stderr,玩家双击后什么都没发生。
pub fn report_startup_error(error: &str) {
    if !POPUP_ERRORS.load(std::sync::atomic::Ordering::Relaxed) || window::error_messagebox_shown() {
        return;
    }
    window::show_error_messagebox(None, error);
}

pub fn main<T: Iterator<Item = String>>(mut args: T) -> Result<(), String> {
    // [crash logging] 强制开启 backtrace(若未设),让 panic 钩子能拿到符号栈。
    if std::env::var_os("RUST_BACKTRACE").is_none() {
        std::env::set_var("RUST_BACKTRACE", "1");
    }
    // [crash logging] Windows 原生崩溃(访问违例/segfault,如 GL 调用)是 SEH 异常、
    // 不是 Rust panic,panic 钩子抓不到。装一个顶层异常过滤器,在进程死前往日志
    // 写一行 "FATAL native exception ...",避免日志干净截断。仅 Windows。
    #[cfg(windows)]
    install_native_crash_handler();
    // [crash logging] 全平台 panic 钩子:把 Rust panic 的消息 + 位置(file:line)+
    // 栈回溯写进 touchHLE_log.txt(echo! 已每行落盘),这样硬崩溃也能留下完整错误。
    std::panic::set_hook(Box::new(|info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            *s
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.as_str()
        } else {
            "(non-string payload)"
        };
        if let Some(location) = info.location() {
            echo!("Rust panic 于 {}: {}", location, payload);
        } else {
            echo!("Rust panic: {}", payload);
        }
        // [crash log] 崩溃日志自带机器信息 + 崩溃前的运行足迹,便于定位/复现/debug。
        echo!("{}", crate::mole_sysinfo::diag_block());
        echo!(
            "最近运行足迹(早 → 晚):\n{}",
            crate::mole_sysinfo::breadcrumbs_dump()
        );
        echo!("栈回溯:\n{}", std::backtrace::Backtrace::force_capture());
    }));

    echo!(
        "touchHLE {}{}{} — https://touchhle.org/",
        branding(),
        if branding().is_empty() { "" } else { " " },
        VERSION,
    );
    if GITHUB_RUN_ID.is_some() && !branding().is_empty() {
        echo!(
            "Built from branch {:?} of {:?} by GitHub Actions workflow run {}/{}/actions/runs/{}.",
            GITHUB_REF_NAME.unwrap(),
            GITHUB_REPOSITORY.unwrap(),
            GITHUB_SERVER_URL.unwrap(),
            GITHUB_REPOSITORY.unwrap(),
            GITHUB_RUN_ID.unwrap()
        );
    }
    echo!();

    // [2026-10-04 第八轮 R8-D4] 关掉启动游戏的终端时先存档再退出。
    #[cfg(all(unix, not(any(target_os = "android", target_os = "ios"))))]
    install_sighup_handler();

    {
        let base_path = paths::user_data_base_path();
        log!("Base path for touchHLE files: {}", base_path.display());
        paths::prepopulate_user_data_dir();
    }

    let _ = args.next().unwrap(); // skip argv[0]

    let mut bundle_path: Option<PathBuf> = None;
    let mut just_info = false;
    let mut option_args = Vec::new();
    let mut options = options::Options::default();
    let mut app_args = None::<Vec<String>>;

    for arg in args {
        if let Some(ref mut app_args) = app_args {
            app_args.push(arg);
        } else if arg == "--args" {
            app_args = Some(Vec::new());
        } else if arg == "--help" {
            echo!("{}", USAGE);
            echo!("{}", options::OPTIONS_HELP);
            return Ok(());
        } else if arg == "--copyright" {
            echo!("{}", licenses::get_text());
            return Ok(());
        } else if arg == "--info" {
            just_info = true;
        // Parse an option and store a backup in option_args so that we can
        // reapply them after file options are loaded. This ensures that
        // command line options take precedence over file options.
        } else if options.parse_argument(&arg)? {
            option_args.push(arg);
        } else if bundle_path.is_none() {
            bundle_path = Some(PathBuf::from(arg));
        } else {
            echo!("{}", USAGE);
            echo!("{}", options::OPTIONS_HELP);
            return Err(format!("Unexpected argument: {arg:?}"));
        }
    }

    POPUP_ERRORS.store(options.popup_errors, std::sync::atomic::Ordering::Relaxed);

    // [2026-10-07 第十一轮 R11-H-2] Windows、Linux 发行版把日志和存档写在游戏所在文件夹(user_data_base_path 为「.」)。
    // 解压到只读位置时存档根本写不进去,继续跑只会在第一次存档时出错,先给中文说明再退出。
    #[cfg(any(windows, target_os = "linux"))]
    {
        let dir = paths::user_data_base_path();
        let probe = dir.join(".touchhle_write_test");
        let writable = std::fs::write(&probe, b"ok").is_ok();
        let _ = std::fs::remove_file(&probe);
        if !writable {
            return Err(format!(
                "游戏所在的文件夹({})不能写入,存档也存不进去。请把整个游戏文件夹解压或移动到桌面等可以写入的位置后再运行。",
                std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.to_path_buf()).display()
            ));
        }
        // [2026-12-24 第二十轮] 在压缩软件里直接双击,整包会解到系统临时文件夹里运行,存档也写在那里,关掉压缩软件就一起删了。
        // 已经有存档的不拦,免得取不出来。
        #[cfg(windows)]
        if let (Ok(here), Ok(temp)) = (
            std::fs::canonicalize(&dir),
            std::fs::canonicalize(std::env::temp_dir()),
        ) {
            // 有人把临时文件夹设成整块盘(如 D:\),那样盘上哪里都算临时文件夹,不能拦。
            if temp.parent().is_some()
                && here.starts_with(&temp)
                && !dir.join(paths::SANDBOX_DIR).exists()
            {
                return Err(
                    "游戏是在压缩包里直接打开的,存档会跟着临时文件一起被删掉。请先把压缩包解压到桌面或 D 盘,再打开里面的游戏。"
                        .to_string(),
                );
            }
        }
    }

    if options.dumping_options.symbols {
        let mut file = std::fs::File::create(&options.dumping_file).map_err(|e| e.to_string())?;
        dyld::Dyld::dump_host_symbols(&mut file).unwrap();
        return Ok(());
    }

    let bundle_path = if let Some(bundle_path) = bundle_path {
        bundle_path
    } else {
        let mut options = options::Options::default();
        // Apply command-line options only (no app-specific options apply)
        for option_arg in &option_args {
            let parse_result = options.parse_argument(option_arg);
            assert!(parse_result == Ok(true));
        }
        if options.headless {
            return Err(
                "No app specified. Use the --help flag to see command-line usage.".to_string(),
            );
        }
        echo!(
            "No app specified, opening app picker. Use the --help flag to see command-line usage."
        );
        let (bundle_path, mut extra_options) = environment::app_picker::app_picker(options)?;
        option_args.append(&mut extra_options);
        bundle_path
    };

    // When PowerShell does tab-completion on a directory, for some reason it
    // expands it to `'..\My Bundle.app\'` and that trailing \ seems to
    // get interpreted as escaping a double quotation mark?
    #[cfg(windows)]
    if let Some(fixed) = bundle_path.to_str().and_then(|s| s.strip_suffix('"')) {
        log!("Warning: The bundle path has a trailing quotation mark! This often happens accidentally on Windows when tab-completing, because '\\\"' gets interpreted by Rust in the wrong way. Did you meant to write {:?}?", fixed);
    }

    let bundle_data = fs::BundleData::open_any(&bundle_path)
        .map_err(|e| format!("Could not open app bundle: {e}"))?;
    // [2026-10-05] 联机模式的存档沙盒单独放(paths::sandbox_dir):建文件系统时就要知道是不是联机,
    // 而应用专属选项要等读出 bundle id 才应用,所以先登记命令行,选项文件由 Fs::new 按 bundle id 自己读。
    paths::note_cmdline_options(&option_args);
    let (bundle, fs) = match bundle::Bundle::new_bundle_and_fs_from_host_path(
        bundle_data,
        /* read_only_mode: */ false,
    ) {
        Ok(bundle) => bundle,
        Err(err) => {
            return Err(format!("Application bundle error: {err}. Check that the path is to an .app directory or an .ipa file."));
        }
    };

    let app_id = bundle.bundle_identifier();
    let minimum_os_version = bundle.minimum_os_version();
    let required_device_capabilities = bundle.required_device_capabilities();
    let device_family = bundle.device_family_array();

    echo!("App bundle info:");
    echo!("- Display name: {}", bundle.display_name());
    echo!("- Version: {}", bundle.bundle_version());
    echo!("- Identifier: {}", app_id);
    // [crash log] 缓存「游戏本体」标识,供诊断块 / panic 日志使用(此处 bundle 信息已知)。
    crate::mole_sysinfo::set_game_version(format!(
        "{} {} ({})",
        bundle.display_name(),
        bundle.bundle_version(),
        app_id
    ));
    if let Some(canonical_name) = bundle.canonical_bundle_name() {
        echo!("- Internal name (canonical): {}.app", canonical_name);
    } else {
        echo!("- Internal name (from FS): {}.app", bundle.bundle_name());
    }
    echo!(
        "- Minimum OS version: {}",
        minimum_os_version.unwrap_or("(not specified)")
    );
    echo!(
        "- Required device capabilities: {}",
        if !required_device_capabilities.is_empty() {
            required_device_capabilities.join(", ")
        } else {
            "(not specified)".to_string()
        }
    );
    echo!(
        "- Device family: {}",
        if !device_family.is_empty() {
            device_family
                .iter()
                .map(|x| x.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            "(not specified)".to_string()
        }
    );
    echo!();

    if let Some(version) = minimum_os_version {
        let (major, minor_etc) = version.split_once('.').unwrap();
        let minor = minor_etc
            .split_once('.')
            .map_or(minor_etc, |(minor, _etc)| minor);
        let major: u32 = major.parse().unwrap();
        let minor: u32 = minor.parse().unwrap();
        if major > 4 || (major == 4 && minor > 0) {
            echo!("Warning: app requires OS version {}. Only apps for iOS 4.0 and earlier are currently supported.", version);
        }
    }

    if required_device_capabilities.contains(&"opengles-2")
        || required_device_capabilities.contains(&"opengles-3")
    {
        echo!("Warning: app requires OpenGL ES 2.0+ support. Only OpenGL ES 1.1 is currently supported.");
    }

    if just_info {
        return Ok(());
    }

    // Apply options from files
    fn apply_options<F: std::io::Read, P: std::fmt::Display>(
        file: F,
        path: P,
        options: &mut options::Options,
        app_id: &str,
    ) -> Result<(), String> {
        match options::get_options_from_file(file, app_id) {
            Ok(Some(options_string)) => {
                echo!(
                    "Using options from {} for this app: {}",
                    path,
                    options_string
                );
                for option_arg in options_string.split_ascii_whitespace() {
                    match options.parse_argument(option_arg) {
                        Ok(true) => (),
                        Ok(false) => return Err(format!("Unknown option {option_arg:?}")),
                        Err(err) => return Err(format!("Invalid option {option_arg:?}: {err}")),
                    }
                }
            }
            Ok(None) => {
                echo!("No options found for this app in {}", path);
            }
            Err(e) => {
                echo!("Warning: {}", e);
            }
        }
        Ok(())
    }
    let default_options_path = paths::DEFAULT_OPTIONS_FILE;
    match paths::ResourceFile::open(default_options_path) {
        Ok(mut file) => apply_options(file.get(), default_options_path, &mut options, app_id)?,
        Err(err) => echo!("Warning: Could not open {}: {}", default_options_path, err),
    }
    let user_options_path = paths::user_data_base_path().join(paths::USER_OPTIONS_FILE);
    match std::fs::File::open(&user_options_path) {
        Ok(file) => apply_options(file, user_options_path.display(), &mut options, app_id)?,
        Err(err) => echo!(
            "Warning: Could not open {}: {}",
            user_options_path.display(),
            err
        ),
    }
    echo!();

    // Apply command-line options
    for option_arg in option_args {
        let parse_result = options.parse_argument(&option_arg);
        assert!(parse_result == Ok(true));
    }

    if options.network_access != paths::online_sandbox() {
        log!(
            "Warning: 联网选项({})与建文件系统时判定的存档沙盒({})不一致",
            options.network_access,
            if paths::online_sandbox() { "联机" } else { "单机" }
        );
    }

    // [2026-09-16] A1-03 选项文件和命令行都应用完了才初始化运行时 log_dbg! 模块表:--log-modules 可能写在
    // touchHLE_options.txt 里(安卓 / iOS 只有这个入口),更早初始化会漏掉它。
    crate::log::init_dbg_modules(&options.log_modules);

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        Environment::new(bundle, fs, options.clone(), app_args.unwrap_or_default())
    }));
    let mut env = match res {
        Ok(ret) => match ret {
            Ok(env) => env,
            Err(e) => {
                if options.popup_errors {
                    window::show_error_messagebox(None, e.as_str());
                }
                return Err(e);
            }
        },
        Err(e) => {
            if options.popup_errors {
                let error_string = if let Some(s) = e.downcast_ref::<&str>() {
                    s
                } else if let Some(s) = e.downcast_ref::<String>() {
                    s
                } else {
                    "(non-string payload)"
                };
                window::show_error_messagebox(None, error_string);
            }
            std::panic::resume_unwind(e)
        }
    };
    // [2026-09-16] X2-01 旧破解版游戏包的贝壳写死还原,必须早于第一次 -[UserInfoData initWithCoder:]。
    // Environment::new 只装载、链接二进制并准备主线程协程,guest 代码(静态初始化器 → _start → UIApplicationMain → 读档)
    // 要等下面 run() 恢复协程才开始执行,所以这里是确定早于读档的最早时机。字节不是破解版时函数什么都不做。
    crate::mole_cheats::restore_cracked_vipgold(&mut env);
    // [2026-12-24] 桥/台阶离线完工后贴图不更新:同样要早于读档。
    crate::mole_cheats::patch_bridge_finish_texture(&mut env);
    // [2026-10-04 第八轮 R8-D1] 主档坏档自检:同样必须早于读档。坏的那份用上一代备份换回(见 mole_savebak)。
    crate::mole_savebak::startup_check(&mut env);
    env.run();
    Ok(())
}
