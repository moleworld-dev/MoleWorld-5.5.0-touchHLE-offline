/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! [2026-10-29 第十八轮] 宿主平台集成:把游戏用到的系统服务接到 iOS / 安卓宿主上,桌面平台空操作。
//!
//! iOS 端的原生实现在 vendor/SDL/src/video/uikit/SDL_uikitmoleworld.m(SDL 的 UIKit 后端按通配符编译该目录);
//! 安卓端在 android/app/src/main/java/org/touchhle/android/MainActivity.java,宿主→Java 走 SDL_AndroidSendMessage
//! (一律经本文件的 [send_android_message] 切回主栈),Java→宿主走本文件导出的 JNI 原生函数。

use crate::Environment;
#[cfg(target_os = "android")]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicI8, Ordering};

/// [2026-12-24 第二十轮] 给安卓 MainActivity 发命令。本文件的函数都是游戏代码经系统接口调进来的,跑在协程栈上,
/// 而安卓必须在主栈上进 Java(见 [crate::window::Window::send_android_message]),所以统一在这里切栈。
/// 桌面同样走一遍、只是不真正发送,切栈这一步在电脑上就能测到。
#[cfg(not(target_os = "ios"))]
fn send_android_message(env: &mut Environment, command: u32, param: i32) -> bool {
    if env.window.is_none() {
        return true; // 无头模式没有窗口
    }
    env.on_parent_stack_in_coroutine(move |window, _| window.send_android_message(command, param))
}

/// [2026-12-25 第二十轮] 结束进程。安卓上不能走 exit():它先拆系统绘图库(libhwui)的全局对象,而绘图线程还在用里面的锁,最后一步被系统
/// 判成闪退(FORTIFY: pthread_mutex_lock called on a destroyed mutex);从最近任务划掉游戏、系统收回页面时会碰上。存档和日志走到这里
/// 都已经直接写给系统,不靠退出时的收尾。
pub fn quit_process(code: i32) -> ! {
    #[cfg(target_os = "android")]
    unsafe {
        ::libc::_exit(code)
    }
    #[cfg(not(target_os = "android"))]
    std::process::exit(code)
}

// ───────────────────────── 音频会话(R18-C-1) ─────────────────────────
//
// 原版 CocosDenshion:-[GameSoundManager setUpAudioManager]@0x151fe 用模式 2(kAMM_FxPlusMusicIfNoOtherAudio)初始化,
// -[CDAudioManager setMode:]@0x2fc8a8 在 0x2fc8d8 问 isOtherAudioPlaying(AudioSessionGetProperty('othr')):
// 有别的 App 在放音乐 → 会话设成 Ambient(混音)且 willPlayBackgroundMusic=0(-[CDAudioManager playBackgroundMusic:loop:]
// 0x2fd07c 据此不放背景音乐,只出音效);没有 → SoloAmbient(独占,打断别的音频)并放背景音乐。
// 以前 'othr' 写死 0、setCategory: 空操作:iOS 宿主停在系统默认 SoloAmbient,一出声就打断用户的音乐;安卓不申请音频焦点,
// 两路音乐叠着放。

#[cfg(target_os = "android")]
static ANDROID_OTHER_AUDIO: AtomicBool = AtomicBool::new(false);

/// 安卓 MainActivity 在 onCreate / onResume 时调用(AudioManager.isMusicActive())。
/// [2026-12-24 第二十轮] isMusicActive 问的是整机媒体流,不分是哪个 App。自己正在输出时它必然为真,说明不了问题,不采信
/// (没真正切到后台的 onResume,如通知权限框关掉之后);切到后台时自己的输出已停(见 ui_application::suspend_app),这时才准。
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "C" fn Java_org_touchhle_android_MainActivity_nativeSetOtherAudioPlaying(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
    playing: u8,
) {
    if playing == 0 || !crate::audio::openal::is_outputting() {
        ANDROID_OTHER_AUDIO.store(playing != 0, Ordering::Relaxed);
    }
}

/// [2026-12-24 第二十轮] 从挂起回来、恢复自己的音频输出之前调用。安卓上刚离开的那个 App(刷视频、听语音)往往在我们
/// onResume 之后零点几秒才真正停下声音,马上问会当成「别人还在放」,背景音乐就不响了。MainActivity 会接着再查几次,这里等它的
/// 结果,最多 0.6 秒;没有别的声音时不等。
pub fn settle_other_audio() {
    #[cfg(target_os = "android")]
    for _ in 0..12 {
        if !ANDROID_OTHER_AUDIO.load(Ordering::Relaxed) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// [2026-12-24 第二十轮] 每轮事件循环调一次。iOS 上来电、闹钟、Siri 等中断结束,或从后台回来、会话重新激活以后,把自己的声音输出
/// 停一次再启动:系统停掉过它,OpenAL 不知道,不管的话要重开游戏才有声音。别的平台空操作。
pub fn restart_audio_after_interruption() {
    #[cfg(target_os = "ios")]
    {
        extern "C" {
            fn MoleWorld_Audio_TakeRestart() -> std::ffi::c_int;
        }
        if unsafe { MoleWorld_Audio_TakeRestart() } != 0 {
            crate::audio::openal::pause_all_devices();
            crate::audio::openal::resume_all_devices();
        }
    }
}

/// 有没有别的 App 在放音频(原版 kAudioSessionProperty_OtherAudioIsPlaying)。桌面平台恒为假。
pub fn other_audio_playing() -> bool {
    #[cfg(target_os = "ios")]
    {
        extern "C" {
            fn MoleWorld_Audio_OtherIsPlaying() -> std::ffi::c_int;
        }
        unsafe { MoleWorld_Audio_OtherIsPlaying() != 0 }
    }
    #[cfg(target_os = "android")]
    {
        ANDROID_OTHER_AUDIO.load(Ordering::Relaxed)
    }
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    {
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioCategory {
    /// 与别的 App 的音频混音(AVAudioSessionCategoryAmbient / 'ambi')。
    Ambient,
    /// 独占,激活时打断别的 App 的音频(AVAudioSessionCategorySoloAmbient / 'solo',系统默认)。
    SoloAmbient,
}

/// 上次交给宿主的类别(-1 = 还没设过);游戏每次 setMode:/回前台都会重设,相同就不再打扰宿主(iOS 除外)。
static LAST_CATEGORY: AtomicI8 = AtomicI8::new(-1);

/// 把游戏请求的音频会话类别交给宿主。桌面平台空操作。
#[cfg_attr(target_os = "ios", allow(unused_variables))]
pub fn set_audio_category(env: &mut Environment, category: AudioCategory) {
    let mix = category == AudioCategory::Ambient;
    let same = LAST_CATEGORY.swap(mix as i8, Ordering::Relaxed) == mix as i8;
    // [2026-12-24 第二十轮] iOS 每次都交给宿主:接完电话、从后台回来时,要是别的 App 正在放声音,类别前后都是 Ambient、没有变,
    // 会话却已被系统停掉,要借这一步重新激活、把输出重启(见 SDL_uikitmoleworld.m 的 MoleWorld_Audio_SetCategory)。
    if same && !cfg!(target_os = "ios") {
        return;
    }
    if !same {
        log!("[音频会话] 游戏请求类别 {:?}(与别的 App 混音:{})", category, mix);
    }
    #[cfg(target_os = "ios")]
    {
        extern "C" {
            fn MoleWorld_Audio_SetCategory(mix_with_others: std::ffi::c_int);
        }
        unsafe { MoleWorld_Audio_SetCategory(mix as std::ffi::c_int) };
    }
    #[cfg(not(target_os = "ios"))]
    {
        // 与 MainActivity.COMMAND_AUDIO_CATEGORY 一致:参数 1 = 混音(放掉音频焦点),0 = 独占(申请 AUDIOFOCUS_GAIN)。
        const COMMAND_AUDIO_CATEGORY: u32 = 0x8002;
        if !send_android_message(env, COMMAND_AUDIO_CATEGORY, mix as i32) {
            log!("[音频会话] 安卓:设置音频焦点的消息没发出去");
            LAST_CATEGORY.store(-1, Ordering::Relaxed); // 下次再设时重试
        }
    }
}

// ───────────────────────── 本地通知(R18-C-2) ─────────────────────────
//
// 原版切后台时按本地存档预约「作物成熟 / 作物快枯萎 / 摩尔派遣回来 / 太久没来」四条提醒,回前台时
// cancelAllLocalNotifications 清掉;纯本地功能,离线照样有。桌面平台没有对应概念,只记日志。
// iOS:UNUserNotificationCenter(第一次预约前申请通知权限,拒绝就静默跳过)。
// 安卓:每条写成 <外部存储>/mole_notify/<序号>.txt(第 1 行触发时刻的毫秒时间戳,第 2 行正文,第 3 行按钮文字),
// 再发 COMMAND_NOTIFY_SCHEDULE;MainActivity 在 UI 线程读走并用 AlarmManager 排上,读完删除。一条一个文件,
// 免得宿主追加和 Java 读取同一个文件时丢条目。

/// 预约一条 `delay_secs` 秒后触发的本地通知。
#[cfg_attr(target_os = "ios", allow(unused_variables))]
pub fn schedule_notification(env: &mut Environment, delay_secs: f64, body: &str, action: &str) {
    log!(
        "[本地通知] 预约 {:.0} 秒后:{}(按钮「{}」)",
        delay_secs,
        body,
        action
    );
    #[cfg(target_os = "ios")]
    {
        extern "C" {
            fn MoleWorld_Notify_Schedule(
                delay_secs: f64,
                body: *const std::ffi::c_char,
                action: *const std::ffi::c_char,
            );
        }
        let (Ok(body), Ok(action)) = (
            std::ffi::CString::new(body.replace('\0', "")),
            std::ffi::CString::new(action.replace('\0', "")),
        ) else {
            return;
        };
        unsafe { MoleWorld_Notify_Schedule(delay_secs, body.as_ptr(), action.as_ptr()) };
    }
    #[cfg(target_os = "android")]
    if !android_write_notification(delay_secs, body, action) {
        return;
    }
    #[cfg(not(target_os = "ios"))]
    {
        // 与 MainActivity.COMMAND_NOTIFY_SCHEDULE 一致。
        const COMMAND_NOTIFY_SCHEDULE: u32 = 0x8003;
        if !send_android_message(env, COMMAND_NOTIFY_SCHEDULE, 0) {
            log!("[本地通知] 安卓:预约提醒的消息没发出去");
        }
    }
}

/// 取消所有已预约、已投递的本地通知。
#[cfg_attr(target_os = "ios", allow(unused_variables))]
pub fn cancel_all_notifications(env: &mut Environment) {
    log!("[本地通知] 全部取消");
    #[cfg(target_os = "ios")]
    {
        extern "C" {
            fn MoleWorld_Notify_CancelAll();
        }
        unsafe { MoleWorld_Notify_CancelAll() };
    }
    // 还没被 Java 读走的预约文件一并作废。
    #[cfg(target_os = "android")]
    if let Some(dir) = android_notify_dir() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    #[cfg(not(target_os = "ios"))]
    {
        // 与 MainActivity.COMMAND_NOTIFY_CANCEL 一致。
        const COMMAND_NOTIFY_CANCEL: u32 = 0x8004;
        if !send_android_message(env, COMMAND_NOTIFY_CANCEL, 0) {
            log!("[本地通知] 安卓:取消提醒的消息没发出去");
        }
    }
}

/// 应用图标角标数字(原版 -[UIApplication setApplicationIconBadgeNumber:])。只有 iOS 有角标。
pub fn set_badge_number(number: i32) {
    #[cfg(target_os = "ios")]
    {
        extern "C" {
            fn MoleWorld_Notify_SetBadge(number: std::ffi::c_int);
        }
        unsafe { MoleWorld_Notify_SetBadge(number) };
    }
    #[cfg(not(target_os = "ios"))]
    let _ = number;
}

#[cfg(target_os = "android")]
fn android_notify_dir() -> Option<std::path::PathBuf> {
    extern "C" {
        fn SDL_AndroidGetExternalStoragePath() -> *const std::ffi::c_char;
    }
    let path = unsafe { SDL_AndroidGetExternalStoragePath() };
    if path.is_null() {
        return None;
    }
    let base = unsafe { std::ffi::CStr::from_ptr(path) }.to_str().ok()?;
    Some(std::path::Path::new(base).join("mole_notify"))
}

/// 写一条预约文件,返回是否写成。
#[cfg(target_os = "android")]
fn android_write_notification(delay_secs: f64, body: &str, action: &str) -> bool {
    use std::sync::atomic::AtomicU32;
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let Some(dir) = android_notify_dir() else {
        return false;
    };
    if std::fs::create_dir_all(&dir).is_err() {
        return false;
    }
    let fire_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
        + (delay_secs * 1000.0) as u64;
    let one_line = |s: &str| s.replace(['\r', '\n'], " ");
    let text = format!("{}\n{}\n{}\n", fire_ms, one_line(body), one_line(action));
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let name = format!("{}-{}.txt", fire_ms, seq);
    // 先写临时文件再改名,Java 只认 .txt,读不到写了一半的文件。
    let tmp = dir.join(format!("{}.tmp", name));
    if std::fs::write(&tmp, text).is_err() || std::fs::rename(&tmp, dir.join(&name)).is_err() {
        log!("[本地通知] 安卓:写预约文件失败");
        return false;
    }
    true
}

// ───────────────────────── 照片进系统相册 ─────────────────────────
//
// 原版拍照、魔法密码截图用 UIImageWriteToSavedPhotosAlbum 存进系统相册。宿主先把 PNG 写进数据目录的 screenshots
// (ui_image.rs 的 save_image_to_host_album),再由这里交给系统相册。安卓:那是应用专属目录,相册不收录、卸载还会一起删掉,
// MainActivity 把里面的照片搬进「图片/摩尔庄园HD」。iOS:写进「照片」App,第一次弹系统授权框。桌面:文件本来就找得到。

/// 有一张新照片写好了,交给系统相册。
#[allow(unused_variables)]
pub fn publish_photo(env: &mut Environment, path: &std::path::Path) {
    #[cfg(target_os = "ios")]
    {
        extern "C" {
            fn MoleWorld_Photo_Save(path: *const std::ffi::c_char);
        }
        if let Ok(path) = std::ffi::CString::new(path.to_string_lossy().as_bytes()) {
            unsafe { MoleWorld_Photo_Save(path.as_ptr()) };
        }
    }
    #[cfg(not(target_os = "ios"))]
    {
        // 与 MainActivity.COMMAND_PHOTO_SAVED 一致。
        const COMMAND_PHOTO_SAVED: u32 = 0x8005;
        if !send_android_message(env, COMMAND_PHOTO_SAVED, 0) {
            log!("[相册] 安卓:通知相册收录照片的消息没发出去");
        }
    }
}
