/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `NSRunLoop`.
//!
//! Resources:
//! - Apple's [Threading Programming Guide](https://developer.apple.com/library/archive/documentation/Cocoa/Conceptual/Multithreading/Introduction/Introduction.html)

use super::{ns_string, ns_timer, NSTimeInterval};
use crate::dyld::{ConstantExports, HostConstant};
use crate::environment::ThreadId;
use crate::frameworks::audio_toolbox::audio_queue::{handle_audio_queue, AudioQueueRef};
use crate::frameworks::audio_toolbox::audio_unit::{render_audio_unit, AudioUnit};
use crate::frameworks::core_animation::ca_transaction;
use crate::frameworks::core_foundation::cf_run_loop::{
    kCFRunLoopCommonModes, kCFRunLoopDefaultMode, CFRunLoopRef,
};
use crate::frameworks::{core_animation, media_player, uikit};
use crate::libc::semaphore::{host_create_semaphore, sem_post, sem_t};
use crate::mem::MutPtr;
use crate::objc::{
    id, msg, msg_class, msg_send, nil, objc_classes, release, retain, Class, ClassExports,
    HostObject, SEL,
};
use crate::Environment;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// `NSString*`
pub type NSRunLoopMode = id;
// FIXME: Maybe this shouldn't be the same value? See: https://developer.apple.com/library/archive/documentation/Cocoa/Conceptual/Multithreading/RunLoopManagement/RunLoopManagement.html
pub const NSRunLoopCommonModes: &str = kCFRunLoopCommonModes;
pub const NSDefaultRunLoopMode: &str = kCFRunLoopDefaultMode;

pub const CONSTANTS: ConstantExports = &[
    (
        "_NSRunLoopCommonModes",
        HostConstant::NSString(NSRunLoopCommonModes),
    ),
    (
        "_NSDefaultRunLoopMode",
        HostConstant::NSString(NSDefaultRunLoopMode),
    ),
    // [2026-09-16] C-01:Foundation 的全局 `double NSFoundationVersionNumber`(不属于 NSRunLoop,只是借
    // Foundation 已注册的常量表导出)。根因:此前没导出,dyld 把游戏的非懒指针槽 0x9c8050 留成 0,
    // -[GameManager iosVerGreaterThan7]@0x1bd18 `vldr d16,[r0]` 读地址 0 → MemoryError panic;好友搜索结果的
    // 「拜访」「加好友」、留言列表的「留言」「拜访好友」「拜访」「删除」(SeekViewController/MessageViewController
    // 共 6 个按钮回调)一点就崩。取值 678.24 = NSFoundationVersionNumber_iPhoneOS_2_0,与 UIDevice
    // systemVersion 报的 "2.0" 一致;≤890.1 时 iosVerGreaterThan7 返回 NO,按钮回调走「按钮→contentView→cell」
    // 分支,且 addBtnTouched: 自带两层/三层 superview 后备分支,取值大小都能找到 cell。
    // 另一个读者是 InMobi 的 -[IMCommonMgr configTimestampUpdate:],只影响其版本分支。
    (
        "_NSFoundationVersionNumber",
        HostConstant::Custom(|env| env.mem.alloc_and_write(678.24f64).cast().cast_const()),
    ),
];

#[derive(Default)]
pub struct ThreadLocalState {
    run_loop: id,
    /// [扫描修 2026-09-15] 主线程 run loop 已处理到的时间旅行跳变代数
    /// (对照 crate::libc::time::time_jump_generation,初值 0 = 从未跳变)。
    /// [2026-10-02 同步上游 v0.3.0] 上游把 NSRunLoop 状态改成按线程存放(e854299b),全局 State 已删除;
    /// 本字段随之迁入线程本地状态,只有主线程(线程 0)的这份会被读写,见 deliver_significant_time_change。
    seen_time_jump_generation: u64,
}

struct NSRunLoopHostObject {
    audio_units: Vec<AudioUnit>,
    /// Weak reference. Audio queue must remove itself when destroyed (TODO).
    /// They are in no particular order.
    audio_queues: Vec<AudioQueueRef>,
    /// Objects to run for performSelector:onThread:(afterDelay:/waitUntilDone:)
    selector_objects: VecDeque<ObjectSelectorSource>,
    /// Strong references to `NSTimer*` in no particular order. Timers are owned
    /// by the run loop. The timer must remove itself when invalidated.
    timers: Vec<id>,
}
impl HostObject for NSRunLoopHostObject {}

#[derive(Clone, Debug)]
struct ObjectSelectorSource {
    target: id,
    selector: SEL,
    argument: id,
    due_by: Option<Instant>,
    // Used for waitUntilDone:, (uses NULL if not waiting)
    semaphore: MutPtr<sem_t>,
}

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

@implementation NSRunLoop: NSObject

+ (id)mainRunLoop {
    run_loop_for_thread(env, this, 0)
}

+ (id)currentRunLoop {
    run_loop_for_thread(env, this, env.current_thread)
}

// TODO: more accessors

- (id) retain { this }
- (()) release {}
- (id) autorelease { this }

- (CFRunLoopRef)getCFRunLoop {
    // In our implementation these are the same type (they aren't in Apple's).
    this
}

- (())addTimer:(id)timer // NSTimer*
       forMode:(NSRunLoopMode)mode {
    let default_mode = ns_string::get_static_str(env, NSDefaultRunLoopMode);
    let common_modes = ns_string::get_static_str(env, NSRunLoopCommonModes);
    // TODO: handle other modes
    assert!(msg![env; mode isEqualToString:default_mode] || msg![env; mode isEqualToString:common_modes]);

    log_dbg!(
        "Adding timer {:?} to run loop {:?} with mode {:?}",
        timer,
        this,
        ns_string::to_rust_string(env, mode),
    );

    retain(env, timer);

    let host_object = env.objc.borrow_mut::<NSRunLoopHostObject>(this);
    assert!(!host_object.timers.contains(&timer)); // TODO: what do we do here?
    host_object.timers.push(timer);
    ns_timer::set_run_loop(env, timer, this);
}

- (())run {
    run_run_loop(env, this, /* single_iteration: */ false, None);
}

- (())runUntilDate:(id)date {
    let time_limit: NSTimeInterval = msg![env; date timeIntervalSince1970];
    run_run_loop(env, this, /* single_iteration: */ false, Some(time_limit));
}

// TODO: other run methods

@end

};

/// For use by Audio Toolbox.
pub fn add_audio_unit(env: &mut Environment, run_loop: id, unit: AudioUnit) {
    env.objc
        .borrow_mut::<NSRunLoopHostObject>(run_loop)
        .audio_units
        .push(unit);
}

/// For use by Audio Toolbox.
pub fn remove_audio_unit(env: &mut Environment, run_loop: id, unit: AudioUnit) -> Result<(), ()> {
    let units = &mut env
        .objc
        .borrow_mut::<NSRunLoopHostObject>(run_loop)
        .audio_units;
    if let Some(unit_idx) = units.iter().position(|&item| item == unit) {
        units.remove(unit_idx);
        Ok(())
    } else {
        Err(())
    }
}

/// For use by Audio Toolbox.
/// TODO: Maybe replace this with a `CFRunLoopObserver` or some other generic
/// mechanism?
/// TODO: Handle run loop modes. Currently assumes the common modes.
pub fn add_audio_queue(env: &mut Environment, run_loop: id, queue: AudioQueueRef) {
    env.objc
        .borrow_mut::<NSRunLoopHostObject>(run_loop)
        .audio_queues
        .push(queue);
}

/// For use by Audio Toolbox.
pub fn remove_audio_queue(env: &mut Environment, run_loop: id, queue: AudioQueueRef) {
    let queues = &mut env
        .objc
        .borrow_mut::<NSRunLoopHostObject>(run_loop)
        .audio_queues;
    let queue_idx = queues.iter().position(|&item| item == queue).unwrap();
    queues.remove(queue_idx);
}

/// For use by NSTimer so it can remove itself once it's invalidated.
pub(super) fn remove_timer(env: &mut Environment, run_loop: id, timer: id) {
    log_dbg!("Removing timer {:?} from run loop {:?}", timer, run_loop,);
    let NSRunLoopHostObject { timers, .. } = env.objc.borrow_mut(run_loop);

    let mut i = 0;
    let mut release_count = 0;
    while i < timers.len() {
        if timers[i] == timer {
            timers.swap_remove(i);
            release_count += 1;
        } else {
            i += 1;
        }
    }
    assert!(release_count == 1); // TODO?
    for _ in 0..release_count {
        release(env, timer);
    }
}

/// Adds a selector to perform on the target run loop from
/// performSelector:withObject:onThread:(afterDelay:/waitUntilDone:). The delay
/// arg corrseponds to the afterDelay: arg and should_sync corresponds to
/// waitUntilDone: arg.
///
/// If should_sync is set to true, a semaphore that should
/// be waited on by the calling thread is returned. Otherwise, a null value is
/// returned.
pub(super) fn add_perform_request(
    env: &mut Environment,
    run_loop: id,
    target: id,
    selector: SEL,
    argument: id,
    delay: Option<f64>,
    should_sync: bool,
) -> MutPtr<sem_t> {
    log_dbg!(
        "Adding object selector request {target:?} {:?} {argument:?} on run loop {run_loop:?}",
        selector.as_str(env.mem.as_mut())
    );
    let semaphore = if should_sync {
        host_create_semaphore(env, 0)
    } else {
        MutPtr::null()
    };
    retain(env, target);
    retain(env, argument);

    let NSRunLoopHostObject {
        selector_objects, ..
    } = &mut env.objc.borrow_mut::<NSRunLoopHostObject>(run_loop);
    let due_by = delay.map(|dur| {
        Instant::now()
            .checked_add(Duration::from_secs_f64(dur))
            .unwrap()
    });
    selector_objects.push_back(ObjectSelectorSource {
        target,
        selector,
        argument,
        due_by,
        semaphore,
    });
    semaphore
}

/// Cancels a selector that was previously requested by [add_perform_request].
/// The argument arg is compared via isEqual, [as documented by Apple]
/// (<https://developer.apple.com/documentation/objectivec/nsobject/1410849-cancelpreviousperformrequestswit?language=objc>)
pub(super) fn cancel_perform_requests(
    env: &mut Environment,
    run_loop: id,
    target: id,
    selector: SEL,
    argument: id,
) {
    log_dbg!(
        "Removing object selector request {target:?} {:?} {argument:?} on run loop {run_loop:?}",
        selector.as_str(env.mem.as_mut())
    );
    let mut new_selector_objects = VecDeque::new();
    let host_object = env.objc.borrow_mut::<NSRunLoopHostObject>(run_loop);
    let mut selector_objects = std::mem::take(&mut host_object.selector_objects);
    while let Some(obj) = selector_objects.pop_front() {
        if obj.target != target || obj.selector != selector {
            new_selector_objects.push_back(obj);
            continue;
        }
        let curr_arg = obj.argument;
        let arg_equal = if curr_arg.is_null() {
            argument.is_null()
        } else {
            msg![env; curr_arg isEqual:argument]
        };
        if arg_equal {
            let ObjectSelectorSource {
                target,
                argument,
                semaphore,
                ..
            } = obj;
            release(env, target);
            release(env, argument);
            if !semaphore.is_null() {
                sem_post(env, semaphore);
            }
        } else {
            new_selector_objects.push_back(obj);
        }
    }
    env.objc
        .borrow_mut::<NSRunLoopHostObject>(run_loop)
        .selector_objects = new_selector_objects;
}

/// Run the run loop for just a single iteration. This is a special mode just
/// for the app picker, since we don't have `runMode:beforeDate:` yet.
/// (TODO: implement those to replace this.)
pub fn run_run_loop_single_iteration(env: &mut Environment, run_loop: id) {
    run_run_loop(env, run_loop, /* single_iteration: */ true, None)
}

pub fn run_run_loop(
    env: &mut Environment,
    run_loop: id,
    single_iteration: bool,
    unix_time_limit: Option<f64>,
) {
    if single_iteration {
        log_dbg!(
            "Entering run loop {:?} (single iteration), limit {:?}",
            run_loop,
            unix_time_limit
        );
    } else {
        log_dbg!(
            "Entering run loop {:?} (indefinitely), limit {:?}",
            run_loop,
            unix_time_limit
        );
    }

    // Temporary vectors used to track things without needing a reference to the
    // environment or to lock the object. Re-used each iteration for efficiency.
    let mut timers_tmp = Vec::new();
    let mut audio_queues_tmp = Vec::new();
    let mut audio_units_tmp = Vec::new();

    fn limit_sleep_time(current: &mut Option<Instant>, new: Option<Instant>) {
        if let Some(new) = new {
            *current = Some(current.map_or(new, |i| i.min(new)));
        }
    }

    let is_main_run_loop = env.current_thread == 0;

    loop {
        // [2026-12-24 第二十轮] 真机主线程的主循环每一轮都套着一个自动释放池。这里原来只有触摸和定时器各自带池,排队调用
        // (performSelector:)里的临时对象全落进 main() 那个永远不清的池:-[LoadingLayer update:] 用
        // performSelectorOnMainThread: 进村,一趟就漏一万多个对象、十几兆。其它线程由游戏自己建池,不管。
        let pool: id = if is_main_run_loop {
            msg_class![env; NSAutoreleasePool new]
        } else {
            nil
        };

        let mut sleep_until = None;

        // Commit implicit CATransactions
        // From the CATransaction docs:
        //  "Implicit transactions are created automatically when the layer
        //  tree is modified by a thread without an active transaction and are
        //  committed automatically when the thread’s runloop next iterates."
        ca_transaction::ThreadLocalState::commit_implicit_transaction(env);

        // We want to process those only on the main run loop
        if is_main_run_loop {
            let next_due = uikit::handle_events(env);
            limit_sleep_time(&mut sleep_until, next_due);

            let next_due = core_animation::recomposite_if_necessary(env, false);
            limit_sleep_time(&mut sleep_until, next_due);
        }

        // [扫描修 2026-09-15] 时间旅行跳变后,赶在定时器阶段(CADisplayLink → CCDirector mainLoop)之前
        // 补发 applicationSignificantTimeChange:,让 cocos2d 下一帧 dt 归零,见 deliver_significant_time_change。
        if is_main_run_loop {
            deliver_significant_time_change(env);
        }

        assert!(timers_tmp.is_empty());
        timers_tmp.extend_from_slice(&env.objc.borrow::<NSRunLoopHostObject>(run_loop).timers);
        // Retain the timers in case a timer cancels another timer
        // (which releases it)
        for timer in timers_tmp.iter() {
            retain(env, *timer);
        }

        for timer in timers_tmp.drain(..) {
            // [扫描修 2026-09-15] 偏移若在本轮前一个定时器回调里被改,也要赶在下一个定时器(可能正是 mainLoop)前补发。
            if is_main_run_loop {
                deliver_significant_time_change(env);
            }
            let next_due = ns_timer::handle_timer(env, timer);
            limit_sleep_time(&mut sleep_until, next_due);
            release(env, timer);
        }

        // TODO: We currently don't properly handle if an audio queue or audio
        // unit gets deleted while inside another queue's handler. Fixing this
        // would be best done by implementing a more general run loop source
        // system that can handle invalidation.
        assert!(audio_queues_tmp.is_empty());
        audio_queues_tmp.extend_from_slice(
            &env.objc
                .borrow::<NSRunLoopHostObject>(run_loop)
                .audio_queues,
        );

        for audio_queue in audio_queues_tmp.drain(..) {
            handle_audio_queue(env, audio_queue);
        }

        // TODO: not clear if audio units should be processed in the run loop
        assert!(audio_units_tmp.is_empty());
        audio_units_tmp
            .extend_from_slice(&env.objc.borrow::<NSRunLoopHostObject>(run_loop).audio_units);

        for audio_unit in audio_units_tmp.drain(..) {
            render_audio_unit(env, audio_unit);
        }

        // Service the performSelector: queue as a SNAPSHOT batch: run only the requests already due at
        // the start of this run-loop pass. Requests (re-)enqueued WHILE the batch runs stay queued for
        // the NEXT pass — matching CFRunLoop, which services the perform-queue present at the start of a
        // pass and defers ones added during servicing. Without snapshotting, a source that re-arms
        // itself every time it runs (CocoaAsyncSocket's -maybeDequeueRead / -maybeDequeueWrite
        // re-schedule themselves via performSelector:) keeps this queue perpetually non-empty, so the
        // old `loop`/`find` never exits, the timer phase below never runs again, the CCDirector mainLoop
        // timer stops firing, and rendering freezes — while the socket is still serviced, so packets
        // keep flowing (exactly the "village builds but never paints after a disconnect" symptom).
        {
            let mut batch: Vec<ObjectSelectorSource> = Vec::new();
            {
                let selector_objects = &mut env
                    .objc
                    .borrow_mut::<NSRunLoopHostObject>(run_loop)
                    .selector_objects;
                let now = Instant::now();
                let mut i = 0;
                while i < selector_objects.len() {
                    if selector_objects[i].due_by.is_none_or(|due_by| now >= due_by) {
                        // TODO: remove() is linear here
                        batch.push(selector_objects.remove(i).unwrap());
                    } else {
                        i += 1;
                    }
                }
            }
            for ObjectSelectorSource {
                target,
                selector,
                argument,
                due_by: _,
                semaphore,
            } in batch
            {
                log_dbg!(
                    "Running object selector request {target:?} {:?} {argument:?} on run loop {run_loop:?}",
                    selector.as_str(&env.mem)
                );
                if selector.as_str(&env.mem).ends_with(':') {
                    () = msg_send(env, (target, selector, argument));
                } else {
                    // A no-argument (no-colon) selector enqueued via the withObject: API: iOS retains the
                    // object for the request but does NOT pass it to a 0-arg selector. Call without the
                    // argument (it is released by the cleanup below) instead of asserting it is null — the
                    // game does enqueue a 0-arg selector with a non-nil object (hit on entering the village).
                    () = msg_send(env, (target, selector));
                }

                release(env, target);
                release(env, argument);

                if !semaphore.is_null() {
                    sem_post(env, semaphore);
                }
            }
            // Account remaining (not-yet-due, plus any freshly re-enqueued) requests toward the sleep
            // deadline so the loop wakes to service them on the next pass.
            let selector_objects = &env
                .objc
                .borrow::<NSRunLoopHostObject>(run_loop)
                .selector_objects;
            for oss in selector_objects {
                limit_sleep_time(&mut sleep_until, oss.due_by);
            }
        }

        // [2026-09-25 第五轮遗留 V] VIP 信息 1084 回包分发受理点:离线时 getVipInfo 只置排队标志,
        // 这里照原版两条分发臂执行(HUD VIP 徽章、VIP 成就判定、贝壳树重排)。只在主线程;没排队时只有几次原子读。
        // 放在即时落盘之前:岛上 VIP 成就解锁发奖(saveAchieveUnlockData: → showRewards: → addGoldInNewScene:/addXpInNewScene:)
        // 排的即时落盘在同一轮写掉。
        // [2026-10-03] 扩成离线活动的统一受理点(见 mole_activity::run_loop_poll):回环截包应答与喂包、离线进村补发、
        // 岛日常/岛折扣、1084 分发都在这里做,原调用栈(常在 drawScene / CCScheduler 帧栈上)只置标志。
        // [2026-10-03] 进岛 state1 布局注入受理点(见 mole_cheats::island_inject_poll):进岛加载层的帧栈上只置标志。
        if is_main_run_loop && crate::mole_cheats::island_inject_pending() {
            crate::mole_cheats::island_inject_poll(env);
        }
        if is_main_run_loop && crate::mole_activity::run_loop_pending() {
            crate::mole_activity::run_loop_poll(env);
        }
        // [2026-10-03] 道具模块的受理点(进村后检查存档里的负数摩尔豆等,见 mole_items::run_loop_poll),调用方只置标志。
        if is_main_run_loop && crate::mole_items::run_loop_pending(env) {
            crate::mole_items::run_loop_poll(env);
        }
        // [2026-10-28] 放下的物件是红色时往外找最近的空位(见 mole_cheats::porter_free_spot_poll),attach 钩子只置标志。
        if is_main_run_loop && crate::mole_cheats::porter_free_spot_pending() {
            crate::mole_cheats::porter_free_spot_poll(env);
        }
        // [2026-12-24 第二十轮] 画布比例变了之后的重新排版受理点:不在 guest 帧里,可以发消息(见 mole_reflow)。
        if is_main_run_loop && crate::mole_reflow::pending(env) {
            crate::mole_reflow::poll(env);
        }

        // [2026-09-25 第五轮遗留 FLUSH] 黄金岛「关键操作即时落盘」受理点:本轮触摸(handle_events)、定时器(CADisplayLink →
        // CCDirector mainLoop → CCScheduler)、perform 队列都已返回,栈上没有游戏方法体,等价于原 afterDelay:0 的时机,
        // 但置脏钩子不再在帧栈上发任何消息。只在主线程;没排队时只有一次原子读。自动释放池在 poll 里只包住 island_flush
        // (与 deliver_significant_time_change、ns_timer 定时器回调、生命周期落盘同一写法),见 mole_cheats::island_flush_now_poll。
        if is_main_run_loop && crate::mole_cheats::island_flush_now_pending() {
            crate::mole_cheats::island_flush_now_poll(env);
        }

        if is_main_run_loop {
            media_player::handle_players(env);
        }

        // Unfortunately, touchHLE has to poll for certain things repeatedly;
        // it can't just wait until the next event appears.
        //
        // For optimal responsiveness we could poll as often as possible, but
        // this results in 100% usage of a CPU core and excessive energy use.
        // On the other hand, for optimal energy use we could always sleep until
        // the next scheduled event (e.g. the next timer), but this would lead
        // to late handling of unscheduled events (e.g. a finger movement) and
        // events that are scheduled but we can't get the time for currently
        // (audio queue buffer exhaustion).
        //
        // The compromise used here is that we will wait for a 60th of a second,
        // or until the next scheduled event, whichever is sooner. iPhone OS
        // apps can't do more than 60fps so this should be fine.
        // MoleWorld online mode: pump CFStream read/write client callbacks for the
        // game's AsyncSocket connection (no-op when no streams / offline).
        if is_main_run_loop {
            crate::frameworks::core_foundation::cf_stream::drive_streams(env);
        }

        if pool != nil {
            let _: () = msg![env; pool drain];
        }

        let limit = Duration::from_millis(1000 / 60);
        env.sleep(sleep_until.map_or(limit, |i| i.duration_since(Instant::now()).min(limit)));

        if single_iteration {
            break;
        }

        if let Some(limit) = unix_time_limit {
            // We use Unix epoch as a convenience reference date.
            // (Apple's epoch is less convenient in Rust. And "pure"
            // Rust approach with Duration/Instant is just too troublesome
            // and not worthy to convert back and forth)
            // [扫描修 2026-09-15] limit 来自 guest NSDate(runUntilDate: → timeIntervalSince1970),而 NSDate 的
            // "现在"已含时间旅行偏移;这里若仍用宿主 SystemTime::now() 比较,偏移 N 小时后 runUntilDate:
            // 会多跑 N 小时(等于卡死)。改用同一虚拟墙钟。偏移只往前跳,跳变时最多让本次 runUntilDate:
            // 提前返回,不会卡住;偏移为 0 时与原实现一致。
            if crate::libc::time::guest_now_unix_secs_f64() >= limit {
                break;
            }
        }
    }
}

/// [扫描修 2026-09-15] 时间旅行偏移跳变后,像真机"系统时间被改"那样通知 app:给 app delegate 发
/// `applicationSignificantTimeChange:`(若实现),并发 `UIApplicationSignificantTimeChangeNotification`。
/// 每次跳变只发一次;只在主线程 run loop 调用(与定时器回调同一栈层,可以安全 msg_send)。
///
/// 根因:本游戏 cocos2d 帧 dt 用 gettimeofday 计算(-[CCDirector calculateDeltaTime]@0x2c7d74,
/// dt = MAX(0, now − lastUpdate_),无上限),墙钟跳 N 小时 → 下一帧 dt = N×3600 秒。
/// -[iMoleVillageAppDelegate applicationSignificantTimeChange:]@0x11a80 就是
/// [[CCDirector sharedDirector] setNextDeltaTimeZero:YES],补发它即可让下一帧 dt 归零(原版自带的处理)。
///
/// 取舍:NSTimer / performSelector:afterDelay: / CADisplayLink 的截止时间都是 `Instant`(单调时钟),
/// 与墙钟偏移无关,跳变不会让已排队的计时器全部立即触发或永不触发,不需要改它们。
/// 偏移从未改过(代数为 0)时直接返回,零行为变化;UIApplication 尚未创建(应用选择器阶段)时只记账不发送。
fn deliver_significant_time_change(env: &mut Environment) {
    let generation = crate::libc::time::time_jump_generation();
    let clock_jump = guest_clock_jumped();
    // [2026-10-02 同步上游 v0.3.0] 记账字段已迁到线程本地状态;只在主线程 run loop 调用,固定读写线程 0 那份。
    if generation
        == env.threads[0]
            .framework_state
            .foundation
            .ns_run_loop
            .seen_time_jump_generation
        && clock_jump.is_none()
    {
        return;
    }
    // 先记账再发送:回调里若重入 run loop,不会重复补发。
    env.threads[0]
        .framework_state
        .foundation
        .ns_run_loop
        .seen_time_jump_generation = generation;

    let ui_application: id = msg_class![env; UIApplication sharedApplication];
    if ui_application == nil {
        return;
    }
    if let Some(secs) = clock_jump {
        log!(
            "[时间] 游戏墙钟两次检查之间跳了 {} 秒(电脑睡眠唤醒、宿主改钟或运行循环长时间阻塞),补发 applicationSignificantTimeChange:",
            secs
        );
    } else {
        log!(
            "[time travel] clock offset is now {}s (jump #{}), sending applicationSignificantTimeChange:",
            crate::libc::time::time_offset_secs(),
            generation
        );
    }

    let pool: id = msg_class![env; NSAutoreleasePool new];
    let delegate: id = msg![env; ui_application delegate];
    if delegate != nil
        && env
            .objc
            .object_has_method_named(&env.mem, delegate, "applicationSignificantTimeChange:")
    {
        () = msg![env; delegate applicationSignificantTimeChange:ui_application];
    }

    let center: id = msg_class![env; NSNotificationCenter defaultCenter];
    let notif_name =
        ns_string::get_static_str(env, "UIApplicationSignificantTimeChangeNotification");
    () = msg![env; center postNotificationName:notif_name object:ui_application userInfo:nil];

    let _: () = msg![env; pool drain];
}

/// [2026-10-29 第十八轮 R18-B-1] 游戏看到的墙钟(宿主墙钟 + 时间旅行偏移)在相邻两次检查之间前进或后退超过 120 秒时,
/// 返回跳变秒数(后退为负)。只在主线程 run loop 的 deliver_significant_time_change 里调用(每轮、每个定时器前各一次,
/// 正常间隔是毫秒级)。
/// 根因:-[CCDirector calculateDeltaTime]@0x2c7d74 用 gettimeofday 算 dt,只有 nextDeltaTimeZero_ 为真才清零、没有上限。
/// 真机睡眠/切后台会经历失活→激活(resume 重设 lastUpdate_),改系统时间会收到 applicationSignificantTimeChange:
/// (游戏 0x11a80 setNextDeltaTimeZero:YES),永远拿不到跨越休眠的 dt。桌面电脑合盖睡眠、宿主大幅校时不发这些回调,
/// 唤醒后第一帧所有 update:/动作/粒子吃到以小时计的 dt:动作一步跳完,持续发射的粒子 emitCounter 留下巨大余量,
/// 从此一直满密度喷发(-[CCParticleSystem update:] 0x2d8bb6)。这里照「系统时间被改」补发通知。
/// 只看墙钟增量、不减单调钟:Windows 的 Instant(QPC)睡眠期间是否走时不确定;运行循环本身被阻塞(原生弹窗挂了很久)
/// 时补发也正好让下一帧 dt 归零。阈值 120 秒,与昼夜对钟(mole_items.rs day_night_clock_jumped)一致,两边各自记账。
fn guest_clock_jumped() -> Option<i64> {
    use std::cell::Cell;
    use std::time::{Duration, SystemTime};
    thread_local! {
        static LAST: Cell<Option<SystemTime>> = const { Cell::new(None) };
    }
    let now = crate::libc::time::guest_wall_clock_now();
    let threshold = Duration::from_secs(120);
    LAST.with(|last| {
        let jumped = last.get().and_then(|prev| match now.duration_since(prev) {
            Ok(fwd) if fwd > threshold => Some(fwd.as_secs() as i64),
            Err(back) if back.duration() > threshold => Some(-(back.duration().as_secs() as i64)),
            _ => None,
        });
        last.set(Some(now));
        jumped
    })
}

/// Helper method for `mainRunLoop` and `currentRunLoop` NSThread class methods
fn run_loop_for_thread(env: &mut Environment, this: Class, thread_id: ThreadId) -> id {
    if env.threads[thread_id]
        .framework_state
        .foundation
        .ns_run_loop
        .run_loop
        == nil
    {
        let host_object = Box::new(NSRunLoopHostObject {
            audio_units: Vec::new(),
            audio_queues: Vec::new(),
            selector_objects: VecDeque::new(),
            timers: Vec::new(),
        });
        // TODO: is it OK to allocate static object for all threads,
        // not only main one?
        let new = env
            .objc
            .alloc_static_object(this, host_object, &mut env.mem);
        env.threads[thread_id]
            .framework_state
            .foundation
            .ns_run_loop
            .run_loop = new;
    }
    env.threads[thread_id]
        .framework_state
        .foundation
        .ns_run_loop
        .run_loop
}
