/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Wrapper for OpenAL usage.
use al_sys::alc_types::{ALCcontext, ALCdevice};
use std::marker::PhantomData;
use std::time::{Duration, Instant};
use touchHLE_openal_soft_wrapper as al_sys;
use touchHLE_openal_soft_wrapper::alc_types::ALCint;

pub use al_sys::al_defines::*;
pub use al_sys::al_types;
pub use al_sys::alc_defines::*;
pub use al_sys::alc_types;
pub use al_sys::{alcGetError, alcGetString};

use al_types::*;
use alc_types::{ALCboolean, ALCchar};

/// [2026-12-24 第二十轮] 所有打开着的宿主播放设备(游戏自己 alcOpenDevice 的,加上 AudioQueue / AVAudioPlayer 共用的那个),
/// 以及现在是不是整体暂停着。切后台时要把它们一起停掉,见 [pause_all_devices]。
struct HostDevices {
    open: Vec<usize>,
    paused: bool,
}
static HOST_DEVICES: std::sync::Mutex<HostDevices> = std::sync::Mutex::new(HostDevices {
    open: Vec::new(),
    paused: false,
});

fn host_devices() -> std::sync::MutexGuard<'static, HostDevices> {
    HOST_DEVICES.lock().unwrap_or_else(|e| e.into_inner())
}

/// 设备现在是不是真的接着系统的声音输出。启动失败、耳机被拔掉以后是假的:OpenAL Soft 从此让每个音源一播就停,
/// 只有重新打开才会复原(重新打开的返回值不可信,失败也报成功)。
fn is_connected(device: *mut ALCdevice) -> bool {
    let mut connected: ALCint = 1;
    unsafe { al_sys::alcGetIntegerv(device, ALC_CONNECTED, 1, &mut connected) };
    connected != 0
}

/// 用现在的默认输出重新打开断开了的设备;返回接上了没有。
fn reconnect(device: *mut ALCdevice) -> bool {
    unsafe { al_sys::alcReopenDeviceSOFT(device, std::ptr::null(), std::ptr::null()) };
    is_connected(device)
}

/// 同 OpenAL 的 `alcOpenDevice`,另外登记设备。
pub unsafe fn alcOpenDevice(devicename: *const ALCchar) -> *mut ALCdevice {
    let device = al_sys::alcOpenDevice(devicename);
    if !device.is_null() {
        host_devices().open.push(device as usize);
    }
    device
}

/// 同 OpenAL 的 `alcCloseDevice`,另外注销设备。
pub unsafe fn alcCloseDevice(device: *mut ALCdevice) -> ALCboolean {
    let res = al_sys::alcCloseDevice(device);
    if res != ALC_FALSE {
        host_devices().open.retain(|&d| d != device as usize);
    }
    res
}

/// 停掉全部宿主播放设备(混音线程和系统音频输出都停),音源状态原样冻结;[resume_all_devices] 后从停下的地方接着放。
/// 效果同 iOS 把后台进程整个冻结。
pub fn pause_all_devices() {
    let mut devices = host_devices();
    if devices.paused {
        return;
    }
    devices.paused = true;
    for &device in &devices.open {
        unsafe { al_sys::alcDevicePauseSOFT(device as *mut ALCdevice) };
    }
    log!("[音频] 停掉 {} 个播放设备", devices.open.len());
}

/// 恢复 [pause_all_devices] 停掉的设备。
pub fn resume_all_devices() {
    let mut devices = host_devices();
    if !devices.paused {
        return;
    }
    devices.paused = false;
    for &device in &devices.open {
        let device = device as *mut ALCdevice;
        unsafe { al_sys::alcDeviceResumeSOFT(device) };
        // 系统的声音输出起不来(来电、蓝牙断开等)。这次没接上的,[reopen_lost_devices] 之后还会再试。
        if !is_connected(device) {
            let ok = reconnect(device);
            log!(
                "[音频] 恢复播放设备 {:?} 失败;重新打开后{}",
                device,
                if ok { "正常" } else { "仍没有输出" }
            );
        }
    }
    log!("[音频] 恢复 {} 个播放设备", devices.open.len());
}

/// 每轮事件循环调一次,两秒查一次:播放设备断开了(拔掉正在用的耳机、蓝牙断开、输出没起来)就换到现在的默认输出。
pub fn reopen_lost_devices() {
    static NEXT_CHECK: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
    let mut next_check = NEXT_CHECK.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if next_check.is_some_and(|t| now < t) {
        return;
    }
    *next_check = Some(now + Duration::from_secs(2));
    let devices = host_devices();
    if devices.paused {
        return;
    }
    for &device in &devices.open {
        let device = device as *mut ALCdevice;
        if is_connected(device) {
            continue;
        }
        if reconnect(device) {
            log!("[音频] 播放设备 {:?} 断开过,已换到现在的默认输出", device);
        } else {
            // 一个能用的输出都没有,别老试
            *next_check = Some(now + Duration::from_secs(5));
        }
    }
}

/// 现在自己有没有在往系统输出声音(设备开着且没暂停;静音也算在输出)。可从任意线程调用。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn is_outputting() -> bool {
    let devices = host_devices();
    !devices.paused && !devices.open.is_empty()
}

static OPENALMANAGER_INSTANCE_EXISTS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
pub struct OpenALManager {}
impl OpenALManager {
    pub fn new() -> Result<Self, String> {
        if OPENALMANAGER_INSTANCE_EXISTS.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return Err("Only one OpenALManager can exist at a time!".to_string());
        }
        Ok(Self {})
    }
}

impl Drop for OpenALManager {
    fn drop(&mut self) {
        OPENALMANAGER_INSTANCE_EXISTS.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

#[derive(Debug)]
pub struct OpenALContext {
    context: *mut ALCcontext,
    // We don't need to guarantee the lifetime or thread-safety of the device -
    // OpenAL (should) do that for us.
    device: *mut ALCdevice,
}

impl OpenALContext {
    pub fn new(_manager: &mut OpenALManager) -> Result<Self, String> {
        let device = unsafe { alcOpenDevice(std::ptr::null()) };
        if device.is_null() {
            return Err("Could not open OpenAL device".to_string());
        }
        unsafe { Self::new_with_device_and_attrlist(_manager, device, std::ptr::null()) }
            .inspect_err(|_| unsafe {
                alcCloseDevice(device);
            })
    }

    /// 一台播放设备都没有时用:OpenAL Soft 的回环设备,接口照常,只是不出声。不登记进 [HOST_DEVICES],它不能停和恢复。
    pub fn new_silent(manager: &mut OpenALManager) -> Result<Self, String> {
        const ATTRIBUTES: [ALCint; 7] = [
            ALC_FORMAT_CHANNELS_SOFT,
            ALC_STEREO_SOFT,
            ALC_FORMAT_TYPE_SOFT,
            ALC_SHORT_SOFT,
            ALC_FREQUENCY,
            44100,
            0,
        ];
        let device = unsafe { al_sys::alcLoopbackOpenDeviceSOFT(std::ptr::null()) };
        if device.is_null() {
            return Err("Could not open OpenAL loopback device".to_string());
        }
        unsafe { Self::new_with_device_and_attrlist(manager, device, ATTRIBUTES.as_ptr()) }
    }

    pub unsafe fn new_with_device_and_attrlist(
        _manager: &mut OpenALManager,
        device: *mut ALCdevice,
        attrlist: *const ALCint,
    ) -> Result<Self, String> {
        let context = unsafe { al_sys::alcCreateContext(device, attrlist) };
        if context.is_null() {
            return Err("Could not open OpenAL context".to_string());
        }
        log_dbg!(
            "New OpenAL device ({:?}) and context ({:?})",
            device,
            context
        );
        Ok(Self { context, device })
    }

    pub fn make_current<'al_ctx, 'manager: 'al_ctx>(
        &'al_ctx mut self,
        _manager: &'manager mut OpenALManager,
    ) -> OpenAL<'al_ctx> {
        // OpenALsoft already caches the current context, no need to
        // check ourselves.
        let ret = unsafe { al_sys::alcMakeContextCurrent(self.context) };
        assert!(ret == ALC_TRUE);
        OpenAL {
            _al_lifetime: PhantomData,
        }
    }

    pub fn SuspendContext(&mut self) {
        unsafe { al_sys::alcSuspendContext(self.context) };
    }

    pub fn ProcessContext(&mut self) {
        unsafe { al_sys::alcProcessContext(self.context) };
    }

    pub fn GetContextsDevice(&self) -> *mut ALCdevice {
        self.device
    }

    /// 播放设备现在是不是接着系统的声音输出;断开以后由 [reopen_lost_devices] 换到新的默认输出。
    pub fn is_device_connected(&self) -> bool {
        is_connected(self.device)
    }

    // According to both OpenAL docs and OpenALsoft source code, this is
    // context independent, and can be called without one active.
    pub unsafe fn GetEnumValue(enumName: *const ALchar) -> ALenum {
        al_sys::alGetEnumValue(enumName)
    }
}

impl Drop for OpenALContext {
    fn drop(&mut self) {
        unsafe { al_sys::alcDestroyContext(self.context) };
    }
}

pub struct OpenAL<'al_ctx> {
    _al_lifetime: PhantomData<&'al_ctx ()>,
}

impl OpenAL<'_> {
    pub unsafe fn GetError(&self) -> ALenum {
        al_sys::alGetError()
    }

    pub unsafe fn DistanceModel(&self, value: ALenum) {
        al_sys::alDistanceModel(value)
    }

    pub unsafe fn IsBuffer(&self, buffer: ALuint) -> ALboolean {
        al_sys::alIsBuffer(buffer)
    }
    pub unsafe fn IsSource(&self, source: ALuint) -> ALboolean {
        al_sys::alIsSource(source)
    }
    pub unsafe fn IsExtensionPresent(&self, extName: *const ALchar) -> ALboolean {
        al_sys::alIsExtensionPresent(extName)
    }

    pub unsafe fn Enable(&self, capability: ALenum) {
        al_sys::alEnable(capability)
    }

    pub unsafe fn GetBufferi(&self, buffer: ALuint, param: ALenum, value: *const ALint) {
        al_sys::alGetBufferi(buffer, param, value)
    }

    pub unsafe fn Listenerf(&self, param: ALenum, value: ALfloat) {
        al_sys::alListenerf(param, value)
    }
    pub unsafe fn Listener3f(
        &self,
        param: ALenum,
        value1: ALfloat,
        value2: ALfloat,
        value3: ALfloat,
    ) {
        al_sys::alListener3f(param, value1, value2, value3)
    }
    pub unsafe fn Listenerfv(&self, param: ALenum, values: *const ALfloat) {
        al_sys::alListenerfv(param, values)
    }
    pub unsafe fn Listeneri(&self, param: ALenum, value: ALint) {
        al_sys::alListeneri(param, value)
    }
    pub unsafe fn Listener3i(&self, param: ALenum, value1: ALint, value2: ALint, value3: ALint) {
        al_sys::alListener3i(param, value1, value2, value3)
    }
    pub unsafe fn Listeneriv(&self, param: ALenum, values: *const ALint) {
        al_sys::alListeneriv(param, values)
    }

    pub unsafe fn GetListenerf(&self, param: ALenum, value: *mut ALfloat) {
        al_sys::alGetListenerf(param, value)
    }
    pub unsafe fn GetListener3f(
        &self,
        param: ALenum,
        value1: *mut ALfloat,
        value2: *mut ALfloat,
        value3: *mut ALfloat,
    ) {
        al_sys::alGetListener3f(param, value1, value2, value3)
    }
    pub unsafe fn GetListenerfv(&self, param: ALenum, values: *mut ALfloat) {
        al_sys::alGetListenerfv(param, values)
    }
    pub unsafe fn GetListeneri(&self, param: ALenum, value: *mut ALint) {
        al_sys::alGetListeneri(param, value)
    }
    pub unsafe fn GetListener3i(
        &self,
        param: ALenum,
        value1: *mut ALint,
        value2: *mut ALint,
        value3: *mut ALint,
    ) {
        al_sys::alGetListener3i(param, value1, value2, value3)
    }
    pub unsafe fn GetListeneriv(&self, param: ALenum, values: *mut ALint) {
        al_sys::alGetListeneriv(param, values)
    }

    pub unsafe fn GenSources(&self, n: ALsizei, sources: *mut ALuint) {
        al_sys::alGenSources(n, sources)
    }
    pub unsafe fn DeleteSources(&self, n: ALsizei, sources: *const ALuint) {
        al_sys::alDeleteSources(n, sources)
    }

    pub unsafe fn Sourcef(&self, source: ALuint, param: ALenum, value: ALfloat) {
        al_sys::alSourcef(source, param, value)
    }
    pub unsafe fn Source3f(
        &self,
        source: ALuint,
        param: ALenum,
        value1: ALfloat,
        value2: ALfloat,
        value3: ALfloat,
    ) {
        al_sys::alSource3f(source, param, value1, value2, value3)
    }
    pub unsafe fn Sourcefv(&self, source: ALuint, param: ALenum, values: *const ALfloat) {
        al_sys::alSourcefv(source, param, values)
    }
    pub unsafe fn Sourcei(&self, source: ALuint, param: ALenum, value: ALint) {
        al_sys::alSourcei(source, param, value)
    }
    pub unsafe fn Source3i(
        &self,
        source: ALuint,
        param: ALenum,
        value1: ALint,
        value2: ALint,
        value3: ALint,
    ) {
        al_sys::alSource3i(source, param, value1, value2, value3)
    }
    pub unsafe fn Sourceiv(&self, source: ALuint, param: ALenum, values: *const ALint) {
        al_sys::alSourceiv(source, param, values)
    }

    pub unsafe fn GetSourcef(&self, source: ALuint, param: ALenum, value: *mut ALfloat) {
        al_sys::alGetSourcef(source, param, value)
    }
    pub unsafe fn GetSource3f(
        &self,
        source: ALuint,
        param: ALenum,
        value1: *mut ALfloat,
        value2: *mut ALfloat,
        value3: *mut ALfloat,
    ) {
        al_sys::alGetSource3f(source, param, value1, value2, value3)
    }
    pub unsafe fn GetSourcefv(&self, source: ALuint, param: ALenum, values: *mut ALfloat) {
        al_sys::alGetSourcefv(source, param, values)
    }
    pub unsafe fn GetSourcei(&self, source: ALuint, param: ALenum, value: *mut ALint) {
        al_sys::alGetSourcei(source, param, value)
    }
    pub unsafe fn GetSource3i(
        &self,
        source: ALuint,
        param: ALenum,
        value1: *mut ALint,
        value2: *mut ALint,
        value3: *mut ALint,
    ) {
        al_sys::alGetSource3i(source, param, value1, value2, value3)
    }
    pub unsafe fn GetSourceiv(&self, source: ALuint, param: ALenum, values: *mut ALint) {
        al_sys::alGetSourceiv(source, param, values)
    }

    pub unsafe fn SourcePlay(&self, source: ALuint) {
        al_sys::alSourcePlay(source)
    }
    pub unsafe fn SourcePause(&self, source: ALuint) {
        al_sys::alSourcePause(source)
    }
    pub unsafe fn SourceStop(&self, source: ALuint) {
        al_sys::alSourceStop(source)
    }
    pub unsafe fn SourceRewind(&self, source: ALuint) {
        al_sys::alSourceRewind(source)
    }

    pub unsafe fn SourcePlayv(&self, n: ALsizei, sources: *const ALuint) {
        al_sys::alSourcePlayv(n, sources)
    }
    pub unsafe fn SourcePausev(&self, n: ALsizei, sources: *const ALuint) {
        al_sys::alSourcePausev(n, sources)
    }
    pub unsafe fn SourceStopv(&self, n: ALsizei, sources: *const ALuint) {
        al_sys::alSourceStopv(n, sources)
    }
    pub unsafe fn SourceRewindv(&self, n: ALsizei, sources: *const ALuint) {
        al_sys::alSourceRewindv(n, sources)
    }

    pub unsafe fn SourceQueueBuffers(&self, source: ALuint, nb: ALsizei, buffers: *const ALuint) {
        al_sys::alSourceQueueBuffers(source, nb, buffers)
    }
    pub unsafe fn SourceUnqueueBuffers(&self, source: ALuint, nb: ALsizei, buffers: *mut ALuint) {
        al_sys::alSourceUnqueueBuffers(source, nb, buffers)
    }

    pub unsafe fn GenBuffers(&self, n: ALsizei, buffers: *mut ALuint) {
        al_sys::alGenBuffers(n, buffers)
    }
    pub unsafe fn DeleteBuffers(&self, n: ALsizei, buffers: *const ALuint) {
        al_sys::alDeleteBuffers(n, buffers)
    }

    pub unsafe fn BufferData(
        &self,
        buffer: ALuint,
        format: ALenum,
        data: *const ALvoid,
        size: ALsizei,
        samplerate: ALsizei,
    ) {
        al_sys::alBufferData(buffer, format, data, size, samplerate)
    }

    pub unsafe fn DopplerFactor(&self, dopplerFactor: ALfloat) {
        al_sys::alDopplerFactor(dopplerFactor)
    }
    pub unsafe fn DopplerVelocity(&self, dopplerVelocity: ALfloat) {
        al_sys::alDopplerVelocity(dopplerVelocity)
    }
    pub unsafe fn SpeedOfSound(&self, speed: ALfloat) {
        al_sys::alSpeedOfSound(speed)
    }
}
