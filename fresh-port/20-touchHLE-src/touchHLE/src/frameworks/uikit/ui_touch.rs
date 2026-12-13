/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `UITouch`.

use super::ui_event;
use crate::frameworks::core_graphics::{CGPoint, CGRect, CGSize};
use crate::frameworks::foundation::{NSInteger, NSTimeInterval, NSUInteger};
use crate::mem::{ConstPtr, GuestUSize, MutPtr, MutVoidPtr, Ptr};
use crate::objc::{
    autorelease, id, msg, msg_class, msg_send, nil, objc_classes, release, retain, ClassExports,
    HostObject, NSZonePtr, ObjC, SEL,
};
use crate::window::{Coords, Event, FingerId};
use crate::Environment;
use std::collections::hash_map::{Entry, HashMap};
use std::collections::HashSet;

pub type UITouchPhase = NSInteger;
pub const UITouchPhaseBegan: UITouchPhase = 0;
pub const UITouchPhaseMoved: UITouchPhase = 1;
pub const UITouchPhaseStationary: UITouchPhase = 2;
pub const UITouchPhaseEnded: UITouchPhase = 3;
/// [复核修 2026-09-15] R1-3:取消阶段,取值与 UIKit 一致。游戏二进制里没有 -phase 的 selref(不读阶段),
/// 只有宿主侧代码(滚动视图/手势识别器的残留触点判断)会看到这个值。
pub const UITouchPhaseCancelled: UITouchPhase = 4;

#[derive(Default)]
pub struct State {
    current_touches: HashMap<FingerId, id>,
    /// [2026-10-10 触摸 P0] 在村庄/岛上参与过双指缩放的手指(见 [mark_village_pinch]),抬起时按取消结束。
    pinched: HashSet<FingerId>,
}

pub(super) struct UITouchHostObject {
    /// Strong reference to the `UIView`
    pub(super) view: id,
    /// Strong reference to the `UIWindow`, used as a reference for co-ordinate
    /// space conversion
    pub(super) window: id,
    /// Relative to the screen
    location: CGPoint,
    /// Relative to the screen
    previous_location: CGPoint,
    timestamp: NSTimeInterval,
    phase: UITouchPhase,
}
impl HostObject for UITouchHostObject {}

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

@implementation UITouch: NSObject

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::new(UITouchHostObject {
        view: nil,
        window: nil,
        location: CGPoint { x: 0.0, y: 0.0 },
        previous_location: CGPoint { x: 0.0, y: 0.0 },
        timestamp: 0.0,
        phase: UITouchPhaseBegan,
    });
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

- (())dealloc {
    let &mut UITouchHostObject { view, window, .. } = env.objc.borrow_mut(this);
    release(env, view);
    release(env, window);
    env.objc.dealloc_object(this, &mut env.mem)
}

- (CGPoint)locationInView:(id)that_view { // UIView*
    let &UITouchHostObject { location, window, .. } = env.objc.borrow(this);
    let location_in_window: CGPoint = msg![env; window convertPoint:location fromWindow:nil];
    if that_view == nil || !view_is_in_window(env, that_view, window) {
        location_in_window
    } else {
        msg![env; that_view convertPoint:location_in_window fromView:window]
    }
}
- (CGPoint)previousLocationInView:(id)that_view { // UIView*
    let &UITouchHostObject { previous_location, window, .. } = env.objc.borrow(this);
    let location_in_window: CGPoint = msg![env; window convertPoint:previous_location fromWindow:nil];
    if that_view == nil || !view_is_in_window(env, that_view, window) {
        location_in_window
    } else {
        msg![env; that_view convertPoint:location_in_window fromView:window]
    }
}

- (id)view {
    env.objc.borrow::<UITouchHostObject>(this).view
}

- (NSTimeInterval)timestamp {
    env.objc.borrow::<UITouchHostObject>(this).timestamp
}

- (NSUInteger)tapCount {
    1 // TODO: support double-taps etc
}

- (UITouchPhase)phase {
    env.objc.borrow::<UITouchHostObject>(this).phase
}

@end

};

/// [super::handle_events] will forward touch events to this function.
/// [复核修 2026-09-15] locationInView:/previousLocationInView: 的前置检查:视图是否仍在触摸所属窗口里。
/// 游戏代码可能在触摸过程中把视图移出窗口后再对它取坐标(例如 -[TMAUserIDListView touchesEnded:withEvent:]
/// @0x4e3b30 先 removeFromSuperview),这时两边图层没有公共祖先,convertPoint:fromView: 会在
/// ca_layer.rs 里 panic。离窗时退化为返回窗口坐标(真机上结果同样无意义,但不会崩)。
fn view_is_in_window(env: &mut Environment, view: id, window: id) -> bool {
    if window == nil {
        return false;
    }
    let view_window: id = msg![env; view window];
    if view_window == window || view == window {
        true
    } else {
        log_dbg!(
            "UITouch 取坐标:视图 {:?} 不在触摸窗口 {:?} 里(当前窗口 {:?}),退化为窗口坐标",
            view,
            window,
            view_window
        );
        false
    }
}

/// [2026-11-07 第十九轮 R19-D-3] 正在派发的这次触摸事件里只有一根手指时,记下是哪根(否则 None)。
/// 游戏的摆放器 -[Porter processTouch:withType:] 只在单指事件里被调用(-[GameManager processTouch:withType:] 0x1a6f8
/// 见 count==1),宿主的摆放钩子据此按手指配对按下点(见 mole_cheats::porter_body_drag)。只在派发期间有效。
static DISPATCH_SINGLE_FINGER: std::sync::Mutex<Option<FingerId>> = std::sync::Mutex::new(None);

pub fn dispatch_single_finger() -> Option<FingerId> {
    *DISPATCH_SINGLE_FINGER.lock().unwrap_or_else(|e| e.into_inner())
}

/// [2026-11-07 第十九轮 R19-D-3] 这根手指是否在村庄/岛上参与过双指缩放(见 [mark_village_pinch])。
pub fn finger_pinched(env: &Environment, finger: FingerId) -> bool {
    env.framework_state.uikit.ui_touch.pinched.contains(&finger)
}

pub fn handle_event(env: &mut Environment, event: Event) {
    // before processing anything, we mark all current touches as stationary
    let current_touches = &env.framework_state.uikit.ui_touch.current_touches;
    for &touch in (*current_touches).values() {
        env.objc.borrow_mut::<UITouchHostObject>(touch).phase = UITouchPhaseStationary;
    }
    let single = match &event {
        Event::TouchesDown(map) | Event::TouchesMove(map) | Event::TouchesUp(map) | Event::TouchesCancel(map)
            if map.len() == 1 =>
        {
            map.keys().next().copied()
        }
        _ => None,
    };
    *DISPATCH_SINGLE_FINGER.lock().unwrap_or_else(|e| e.into_inner()) = single;
    match event {
        Event::TouchesDown(map) => handle_touches_down(env, map),
        Event::TouchesMove(map) => handle_touches_move(env, map),
        Event::TouchesUp(map) => handle_touches_up(env, map),
        // [复核修 2026-09-15] R1-3:取消(目前只由 window.rs 结束滚轮虚拟捏合时发出)。
        Event::TouchesCancel(map) => handle_touches_cancelled(env, map),
        _ => unreachable!(),
    }
    *DISPATCH_SINGLE_FINGER.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn handle_touches_down(env: &mut Environment, map: HashMap<FingerId, Coords>) {
    // UIKit creates and drains autorelease pools when handling events.
    let pool: id = msg_class![env; NSAutoreleasePool new];

    // Note: if the emulator is heavily lagging, this timestamp is going
    // to be far off from the truth, since it should represent the
    // time when the event actually happened, not the time when the
    // event was dispatched. Maybe we'll need to fix this eventually.
    let timestamp: NSTimeInterval = {
        let process_info = msg_class![env; NSProcessInfo processInfo];
        msg![env; process_info systemUptime]
    };

    let touches: id = msg_class![env; NSMutableSet allocWithZone:(MutVoidPtr::null())];
    // [2026-11-07 第十九轮 R19-G-05] 交给本函数的自动释放池(派发、取消收尾之后才排空),以前从不释放。
    autorelease(env, touches);

    // [扫描修 2026-09-15] 已按下的手指又收到 Down:先记下来,本次 Down 分发完再按移动处理。
    let mut repeated_downs: HashMap<FingerId, Coords> = HashMap::new();
    // [扫描修 2026-09-15] 本次新建的滚轮虚拟捏合手指(FingerId::PinchA/PinchB)对应的 UITouch。
    let mut pinch_touches: HashSet<id> = HashSet::new();
    // [2026-11-07 第十九轮] 这次按下里滚轮虚拟捏合是否投给游戏(两根虚拟手指共用一次判定,见 [wheel_pinch_allowed_for])。
    let mut wheel_pinch_allowed: Option<bool> = None;

    for (finger_id, coords) in map {
        let current_touches = &mut env.framework_state.uikit.ui_touch.current_touches;

        if current_touches.contains_key(&finger_id) {
            // [扫描修 2026-09-15] 原来这里 assert_eq!(current_touches.len(), 1) 后直接 return:
            // ① 多指并存(左键 / 真触屏 / 滚轮虚拟捏合手指同时按住)时断言直接 panic;
            // ② 提前 return 会丢掉同一批里的其它新手指,还漏掉上面 autorelease pool 的 release。
            // 改为容错:记下这根手指,本次 Down 正常分发完后统一当作移动处理。
            log!(
                "Warning: New touch {:?} initiated but current touch did not end yet, treating as movement.",
                finger_id
            );
            repeated_downs.insert(finger_id, coords);
            continue;
        }

        log_dbg!("Finger {:?} touch down: {:?}", finger_id, coords);
        current_touches_pinched_clear(env, finger_id);

        let location = CGPoint {
            x: coords.0,
            y: coords.1,
        };

        // TODO: is this the correct state of the UITouch and UIEvent during
        //       hit testing?

        let new_touch: id = msg_class![env; UITouch alloc];
        *env.objc.borrow_mut(new_touch) = UITouchHostObject {
            view: nil,
            window: nil,
            location,
            previous_location: location,
            timestamp,
            phase: UITouchPhaseBegan,
        };
        autorelease(env, new_touch);
        if matches!(finger_id, FingerId::PinchA | FingerId::PinchB) {
            pinch_touches.insert(new_touch);
        }

        let _: () = msg![env; touches addObject:new_touch];

        let _ = &env
            .framework_state
            .uikit
            .ui_touch
            .current_touches
            .insert(finger_id, new_touch);
        retain(env, new_touch);
    }

    let all_touches: id = msg_class![env; NSMutableSet allocWithZone:(MutVoidPtr::null())];
    // [2026-11-07 第十九轮 R19-G-05] 交给本函数的自动释放池(派发、取消收尾之后才排空),以前从不释放。
    autorelease(env, all_touches);
    for &touch in env
        .framework_state
        .uikit
        .ui_touch
        .current_touches
        .clone()
        .values()
    {
        let _: () = msg![env; all_touches addObject:touch];
    }

    let event = ui_event::new_event(env, all_touches);
    autorelease(env, event);

    // views with existing touches (see isMultipleTouchEnabled check below)
    let views_with_existing_touches: HashSet<id> = env
        .framework_state
        .uikit
        .ui_touch
        .current_touches
        .values()
        .map(|&touch| env.objc.borrow::<UITouchHostObject>(touch).view)
        .collect();

    // view to set of touches for this view
    let mut view_touches: HashMap<id, id> = HashMap::new();

    let touches_arr: id = msg![env; touches allObjects];
    let touches_count: NSUInteger = msg![env; touches_arr count];
    for i in 0..touches_count {
        let touch: id = msg![env; touches_arr objectAtIndex:i];
        let &UITouchHostObject { location, .. } = env.objc.borrow(touch);

        // Assumes the windows in the list are ordered back-to-front.
        // TODO: this may not be correct once we support windowLevel.
        let windows = env.framework_state.uikit.ui_view.ui_window.windows.clone();
        let Some((window, location_in_window)) = windows.into_iter().rev().find_map(|window| {
            let location_in_window: CGPoint =
                msg![env; window convertPoint:location fromWindow:nil];
            if msg![env; window pointInside:location_in_window withEvent:event] {
                Some((window, location_in_window))
            } else {
                None
            }
        }) else {
            log!(
                "Couldn't find a window for touch at {:?}, discarding",
                location,
            );
            continue;
        };

        let view: id = msg![env; window hitTest:location_in_window withEvent:event];
        if view == nil {
            log!(
                "Couldn't find a view for touch at {:?} in window {:?}, discarding",
                location_in_window,
                window,
            );
            continue;
        } else {
            log_dbg!(
                "Found view {:?} with frame {:?} for touch at {:?} in window {:?}",
                view,
                {
                    let f: CGRect = msg![env; view frame];
                    f
                },
                location_in_window,
                window,
            );
        }

        let is_multi_touch_enabled: bool = msg![env; view isMultipleTouchEnabled];
        // [2026-11-07 第十九轮 R19-A-1/B-1/B-2/C-2/E-1/G-04] 滚轮合成的虚拟捏合只在村庄/岛上地图真能缩放时投给游戏,
        // 两根虚拟手指同进同退(判一次)。原版 iPad 没有滚轮,这是桌面给地图缩放加的便利;以前不看落点:在仓库、岛上
        // 商品/店铺、建造商店、选关等列表上滚一格,短列表(canDrag_=0)把结束时的取消当成抬起点中光标那一格(物品被取出、
        // 商品被选中、直接进关),虚拟手指落在抽屉外还会把抽屉关掉;小游戏(挖矿、犁地、钓鱼、切水果)把两根虚拟手指当成
        // 两次真实按下。不投递时照下面 !isMultipleTouchEnabled 的办法处理:触点照常跟踪到取消,但 view 为 nil。
        if pinch_touches.contains(&touch) && is_multi_touch_enabled {
            let allowed = *wheel_pinch_allowed.get_or_insert_with(|| wheel_pinch_allowed_for(env, view));
            if !allowed {
                log_dbg!("滚轮虚拟捏合不投递:地图不能缩放或前台有列表/抽屉 {:?}", view);
                continue;
            }
        }
        if !is_multi_touch_enabled && pinch_touches.contains(&touch) {
            // [扫描修 2026-09-15] 滚轮合成的虚拟捏合手指只投给允许多点触控的视图(游戏的 EAGLView,
            // -[iMoleVillageAppDelegate applicationDidFinishLaunching:] 里 setMultipleTouchEnabled:YES)。
            // 落在不支持多点触控的 UIKit 视图(列表、输入框等)上时不投递,否则第一根虚拟手指会被当成
            // 单指拖动,滚一下滚轮列表就被拖走。处理方式与下面相同:触点照常跟踪到抬起,但 view 为 nil。
            log_dbg!(
                "Ignoring virtual pinch touch {:?} for view {:?}, !isMultipleTouchEnabled",
                touch,
                view
            );
            continue;
        }
        if !is_multi_touch_enabled {
            // When a view has multi-touch disabled, it can only have one active
            // touch at once. So, we can only report a new touch to the view if
            // there are no other touches currently associated with it, and if
            // there are multiple new touches for this view, we can only report
            // one of them.
            let view_has_other_new_touches = view_touches.contains_key(&view);
            let view_has_existing_touches = views_with_existing_touches.contains(&view);
            if view_has_other_new_touches || view_has_existing_touches {
                log!(
                    "Ignoring new touch {:?} for view {:?}, !isMultipleTouchEnabled",
                    touch,
                    view
                );
                // The touch will continue to be tracked until it ends, but the
                // view will be nil, so messages sent to it will be ignored.
                // TODO: Figure out if/how these should be delivered elsewhere
                //       in the responder chain.
                // FIXME: The fact the view is nil might be observed via
                //        touchesForView:nil or allTouches on UIEvent.
                //        This might cause problems. What does the real OS do?
                //        Does this need to be prevented?
                continue;
            }
        }

        // Only create the set after the isMultipleTouchEnabled checks so we
        // won't end up with an empty set.
        if let Entry::Vacant(e) = view_touches.entry(view) {
            let touches: id = msg_class![env; NSMutableSet allocWithZone:(MutVoidPtr::null())];
            // [2026-11-07 第十九轮 R19-G-05] 交给本函数的自动释放池(派发、取消收尾之后才排空),以前从不释放。
            autorelease(env, touches);
            e.insert(touches);
        }
        let touches: id = *view_touches.get(&view).unwrap();
        let _: () = msg![env; touches addObject:touch];

        retain(env, view);
        retain(env, window);
        {
            let new_touch = env.objc.borrow_mut::<UITouchHostObject>(touch);
            new_touch.view = view;
            new_touch.window = window;
        }
    }

    for (view, touches) in view_touches {
        log_dbg!(
            "Sending [{:?} touchesBegan:{:?} withEvent:{:?}]",
            view,
            touches,
            event
        );
        let _: () = msg![env; view touchesBegan:touches withEvent:event];
    }

    release(env, pool);

    // [扫描修 2026-09-15] 重复 Down 的手指按移动处理。它们的 phase 已在 handle_event 开头置为
    // Stationary,本函数没有改动,满足 handle_touches_move 里的断言。
    if !repeated_downs.is_empty() {
        handle_touches_move(env, repeated_downs);
    }
}

fn handle_touches_move(env: &mut Environment, map: HashMap<FingerId, Coords>) {
    let pool: id = msg_class![env; NSAutoreleasePool new];

    let timestamp: NSTimeInterval = {
        let process_info = msg_class![env; NSProcessInfo processInfo];
        msg![env; process_info systemUptime]
    };

    let touches: id = msg_class![env; NSMutableSet allocWithZone:(MutVoidPtr::null())];
    // [2026-11-07 第十九轮 R19-G-05] 交给本函数的自动释放池(派发、取消收尾之后才排空),以前从不释放。
    autorelease(env, touches);

    // view to set of touches for this view
    let mut view_touches: HashMap<id, id> = HashMap::new();
    // [2026-10-10 触摸 P0] 视图 → 本次移动的 (手指, 触点),给 [mark_village_pinch] 用。
    let mut view_fingers: HashMap<id, Vec<(FingerId, id)>> = HashMap::new();

    // [2026-10-10 触摸 P0] 两指捏合时坐标没变的那根手指也报成 Moved。
    // 触点坐标在 window.rs transform_input_coords 里取整到整数 guest 点,慢速捏合时每指每次只动零点几个点,两指的取整坐标常在
    // 不同事件里各自跳变;下面原来把坐标没变的手指跳过,游戏收到的 touches 只剩 1 根:-[GameManager processTouch:withType:]
    // 0x1a6f8 见 count==1 走单指平移(地图抖、ObjSelector 置已拖动),count≥2 才 0x1a7ce zoom:touch2:——而 zoom:touch2:@0x35668
    // 按两指 location/previousLocation 的间距增量缩放,单指事件里那根手指的 previous 已被更新,这段间距变化永远补不回来,
    // 玩家觉得慢慢捏合基本不缩放、一顿一顿。桌面滚轮捏合当初专门用整数半间距规避了同一机制(window.rs PinchState.half)。
    // 做法:本次事件里有 ≥2 根已跟踪手指、且至少一根真的变了,就把没变的那根也作为零位移 Moved 放进集合(previous=location)。
    // 只补本次事件里出现的手指(SDL 只对原始坐标真变了的手指发 FingerMotion,等于真机里它也动了亚点距离),不从当前触点里补
    // 没上报的手指,保留真机「一指不动、另一指拖」走单指平移的语义;单指事件完全不变。
    let tracked: Vec<(FingerId, id, CGPoint)> = map
        .iter()
        .filter_map(|(finger_id, coords)| {
            env.framework_state
                .uikit
                .ui_touch
                .current_touches
                .get(finger_id)
                .map(|&touch| {
                    (
                        *finger_id,
                        touch,
                        CGPoint {
                            x: coords.0,
                            y: coords.1,
                        },
                    )
                })
        })
        .collect();
    let report_unchanged = tracked.len() >= 2
        && tracked
            .iter()
            .any(|&(_, touch, location)| env.objc.borrow::<UITouchHostObject>(touch).location != location);

    for (finger_id, coords) in map {
        let Some(&touch) = env
            .framework_state
            .uikit
            .ui_touch
            .current_touches
            .get(&finger_id)
        else {
            log!(
                "Warning: Finger {:?} touch move event received but no current touch, ignoring.",
                finger_id
            );
            continue;
        };

        let location = CGPoint {
            x: coords.0,
            y: coords.1,
        };

        let view = env.objc.borrow::<UITouchHostObject>(touch).view;
        let host_object = env.objc.borrow_mut::<UITouchHostObject>(touch);

        if host_object.location == location && !report_unchanged {
            continue;
        }

        log_dbg!("Finger {:?} touch move: {:?}", finger_id, coords);

        host_object.previous_location = host_object.location;
        host_object.location = location;
        host_object.timestamp = timestamp;
        assert_eq!(host_object.phase, UITouchPhaseStationary);
        host_object.phase = UITouchPhaseMoved;

        let _: () = msg![env; touches addObject:touch];

        if let Entry::Vacant(e) = view_touches.entry(view) {
            let touches: id = msg_class![env; NSMutableSet allocWithZone:(MutVoidPtr::null())];
            // [2026-11-07 第十九轮 R19-G-05] 交给本函数的自动释放池(派发、取消收尾之后才排空),以前从不释放。
            autorelease(env, touches);
            e.insert(touches);
        }
        let touches: id = *view_touches.get(&view).unwrap();
        let _: () = msg![env; touches addObject:touch];
        view_fingers.entry(view).or_default().push((finger_id, touch));
    }

    for (view, list) in view_fingers {
        mark_village_pinch(env, view, &list);
    }

    let all_touches: id = msg_class![env; NSMutableSet allocWithZone:(MutVoidPtr::null())];
    // [2026-11-07 第十九轮 R19-G-05] 交给本函数的自动释放池(派发、取消收尾之后才排空),以前从不释放。
    autorelease(env, all_touches);
    for &touch in env
        .framework_state
        .uikit
        .ui_touch
        .current_touches
        .clone()
        .values()
    {
        let _: () = msg![env; all_touches addObject:touch];
    }

    let event = ui_event::new_event(env, all_touches);
    autorelease(env, event);

    for (view, touches) in view_touches {
        log_dbg!(
            "Sending [{:?} touchesMoved:{:?} withEvent:{:?}]",
            view,
            touches,
            event
        );
        let _: () = msg![env; view touchesMoved:touches withEvent:event];
    }

    release(env, pool);
}

fn handle_touches_up(env: &mut Environment, mut map: HashMap<FingerId, Coords>) {
    // [2026-10-10 触摸 P0] 在村庄/岛上参与过双指缩放的手指按取消结束(见 [mark_village_pinch])。
    let pinched: HashMap<FingerId, Coords> = {
        let set = &env.framework_state.uikit.ui_touch.pinched;
        map.iter()
            .filter(|(finger, _)| set.contains(finger))
            .map(|(&finger, &coords)| (finger, coords))
            .collect()
    };
    if !pinched.is_empty() {
        map.retain(|finger, _| !pinched.contains_key(finger));
        log!(
            "[触摸 P0] 双指缩放后抬起 {} 根手指:按取消交给游戏(不点建筑、不确认摆放、不瞬移)",
            pinched.len()
        );
        handle_touches_cancelled(env, pinched);
        // [2026-11-07 第十九轮 R19-D-2] 立即把摆放器从拖动中(state 2/3)复位成 1,不等最后一根手指结束。
        // 取消不经过 -[Porter touchEnd:],以前要等剩下那根手指也抬起才复位:这期间它一挪,建筑就带着第一根手指留下的
        // putRef 跳到它下面并一路跟着走(GameManager 见 state>1 不平移地图)。复位相当于原版第一根手指 touchEnd: 走
        // 0x30cda→0x30d44 的「移动过」分支(state=1、编辑菜单 update:),不确认、不瞬移;剩下的手指照原版平移地图。
        // ObjSelector 的已选中/已拖动标志仍等最后一根手指结束再清。重复调用无副作用(state 已是 1 就跳过)。
        reset_porters_after_cancel(env);
        if map.is_empty() {
            return;
        }
    }
    let pool: id = msg_class![env; NSAutoreleasePool new];

    let timestamp: NSTimeInterval = {
        let process_info = msg_class![env; NSProcessInfo processInfo];
        msg![env; process_info systemUptime]
    };

    let touches: id = msg_class![env; NSMutableSet allocWithZone:(MutVoidPtr::null())];
    // [2026-11-07 第十九轮 R19-G-05] 交给本函数的自动释放池(派发、取消收尾之后才排空),以前从不释放。
    autorelease(env, touches);

    // We need to construct all touches set _BEFORE_ removing touches!
    // (as removed one are reported as the part of the event)
    let all_touches: id = msg_class![env; NSMutableSet allocWithZone:(MutVoidPtr::null())];
    // [2026-11-07 第十九轮 R19-G-05] 交给本函数的自动释放池(派发、取消收尾之后才排空),以前从不释放。
    autorelease(env, all_touches);
    for &touch in env
        .framework_state
        .uikit
        .ui_touch
        .current_touches
        .clone()
        .values()
    {
        let _: () = msg![env; all_touches addObject:touch];
    }

    // view to set of touches for this view
    let mut view_touches: HashMap<id, id> = HashMap::new();

    for (finger_id, coords) in map {
        let Some(&touch) = env
            .framework_state
            .uikit
            .ui_touch
            .current_touches
            .get(&finger_id)
        else {
            log!(
                "Warning: Finger {:?} touch up event received but no current touch, ignoring.",
                finger_id
            );
            continue;
        };

        log_dbg!("Finger {:?} touch up: {:?}", finger_id, coords);

        let location = CGPoint {
            x: coords.0,
            y: coords.1,
        };

        let view = env.objc.borrow::<UITouchHostObject>(touch).view;
        let host_object = env.objc.borrow_mut::<UITouchHostObject>(touch);
        host_object.previous_location = host_object.location;
        host_object.location = location;
        host_object.timestamp = timestamp;
        assert_eq!(host_object.phase, UITouchPhaseStationary);
        host_object.phase = UITouchPhaseEnded;

        let _: () = msg![env; touches addObject:touch];

        if let Entry::Vacant(e) = view_touches.entry(view) {
            let touches: id = msg_class![env; NSMutableSet allocWithZone:(MutVoidPtr::null())];
            // [2026-11-07 第十九轮 R19-G-05] 交给本函数的自动释放池(派发、取消收尾之后才排空),以前从不释放。
            autorelease(env, touches);
            e.insert(touches);
        }
        let touches: id = *view_touches.get(&view).unwrap();
        let _: () = msg![env; touches addObject:touch];

        let _ = &env
            .framework_state
            .uikit
            .ui_touch
            .current_touches
            .remove(&finger_id);
        current_touches_pinched_clear(env, finger_id);
        release(env, touch); // only owner now should be the NSSet
    }

    let event = ui_event::new_event(env, all_touches);
    autorelease(env, event);

    for (view, touches) in view_touches {
        log_dbg!(
            "Sending [{:?} touchesEnded:{:?} withEvent:{:?}]",
            view,
            touches,
            event
        );
        let _: () = msg![env; view touchesEnded:touches withEvent:event];
    }

    // [2026-12-13 第十九轮补查 R19B-MAP-2] 最后一根手指抬起:图身拖动的抓取偏移若还没收尾(另一指点 ✓ 完成摆放、两指同帧抬起、
    // 拖动中交互被关,原版都不派发 -[Porter touchEnd:]),在这里复位。摆放器自己的 touchEnd: 钩子在上面的派发里先收尾过就是空操作。
    if env.framework_state.uikit.ui_touch.current_touches.is_empty() {
        crate::mole_cheats::porter_grab_restore(env, "最后一根手指抬起");
    }

    release(env, pool);
}

/// [复核修 2026-09-15] R1-3:触摸被取消。与 [handle_touches_up] 一样结束触点跟踪,但阶段记为 Cancelled,
/// 并给视图发 touchesCancelled:withEvent:(真机 UIKit 在来电、手势识别器接管等情况下也这样结束触摸)。
/// 目前只有 window.rs 结束滚轮虚拟捏合时发出。游戏侧:-[EAGLView touchesCancelled:withEvent:]@0x2f7750 转给
/// -[CCTouchDispatcher touchesCancelled:withEvent:]@0x2f62ec(类型 3):目标代理走 ccTouchCancelled:
/// (CCMenu@0x2ceb10 只 unselected,不 activate),标准代理走 ccTouchesCancelled:(VillageLayer@0x3558c /
/// InGameLayer@0x2403f8 → processTouch:withType:3,各子处理器只对类型 2 做点击)。
/// [复核修 2026-09-15] R1-3 返修:游戏自己的取消处理不完整(真机上取消极少,原版没踩到;滚轮捏合以取消
/// 结束后就很容易踩到),给 EAGLView 发取消的前后各补一段 cocos2d 收尾:发之前清"不认取消"的目标代理的
/// 门控([cocos2d_prepare_cancel]),发完清村庄 ObjSelector 的残留标志([reset_obj_selector_after_cancel])。
fn handle_touches_cancelled(env: &mut Environment, map: HashMap<FingerId, Coords>) {
    let pool: id = msg_class![env; NSAutoreleasePool new];

    let timestamp: NSTimeInterval = {
        let process_info = msg_class![env; NSProcessInfo processInfo];
        msg![env; process_info systemUptime]
    };

    // 与抬起相同:必须在移除触点【之前】收集全部触点(被取消的触点也属于本次事件)。
    let all_touches: id = msg_class![env; NSMutableSet allocWithZone:(MutVoidPtr::null())];
    // [2026-11-07 第十九轮 R19-G-05] 交给本函数的自动释放池(派发、取消收尾之后才排空),以前从不释放。
    autorelease(env, all_touches);
    for &touch in env
        .framework_state
        .uikit
        .ui_touch
        .current_touches
        .clone()
        .values()
    {
        let _: () = msg![env; all_touches addObject:touch];
    }

    // view to set of touches for this view
    let mut view_touches: HashMap<id, id> = HashMap::new();
    // [复核修 2026-09-15] R1-3 返修:视图 → 本次被取消的触点(与 view_touches 里的集合一一对应)。
    let mut view_touch_lists: HashMap<id, Vec<id>> = HashMap::new();

    for (finger_id, coords) in map {
        let Some(&touch) = env
            .framework_state
            .uikit
            .ui_touch
            .current_touches
            .get(&finger_id)
        else {
            log!(
                "Warning: Finger {:?} touch cancel event received but no current touch, ignoring.",
                finger_id
            );
            continue;
        };

        log_dbg!("Finger {:?} touch cancelled: {:?}", finger_id, coords);

        let location = CGPoint {
            x: coords.0,
            y: coords.1,
        };

        let view = env.objc.borrow::<UITouchHostObject>(touch).view;
        let host_object = env.objc.borrow_mut::<UITouchHostObject>(touch);
        host_object.previous_location = host_object.location;
        host_object.location = location;
        host_object.timestamp = timestamp;
        // 不像抬起那样断言 Stationary:取消只做收尾,不该因为阶段异常让模拟器 panic。
        host_object.phase = UITouchPhaseCancelled;

        if let Entry::Vacant(e) = view_touches.entry(view) {
            let touches: id = msg_class![env; NSMutableSet allocWithZone:(MutVoidPtr::null())];
            // [2026-11-07 第十九轮 R19-G-05] 交给本函数的自动释放池(派发、取消收尾之后才排空),以前从不释放。
            autorelease(env, touches);
            e.insert(touches);
        }
        let touches: id = *view_touches.get(&view).unwrap();
        let _: () = msg![env; touches addObject:touch];
        // [复核修 2026-09-15] R1-3 返修:同样按视图记一份触点列表,给 cocos2d 收尾查 claimedTouches 用。
        view_touch_lists.entry(view).or_default().push(touch);

        let _ = &env
            .framework_state
            .uikit
            .ui_touch
            .current_touches
            .remove(&finger_id);
        current_touches_pinched_clear(env, finger_id);
        release(env, touch); // only owner now should be the NSSet
    }

    let event = ui_event::new_event(env, all_touches);
    autorelease(env, event);

    let cancel_sel: SEL = env
        .objc
        .register_host_selector("touchesCancelled:withEvent:".to_string(), &mut env.mem);
    // [复核修 2026-09-15] R1-3 返修:本次取消送到了走 GameManager/NewGameManager 的村庄层,发完要清 ObjSelector 残留。
    let mut village_cancel = false;
    // [2026-10-11 触摸 P0] 本次取消送到了好友地图层,发完要复位头像单元的按下标志(见 reset_friends_village_after_cancel)。
    let mut friends_layers: Vec<id> = Vec::new();
    for (view, touches) in view_touches {
        // 开始时没投递给任何视图的触点(view 为 nil,见 handle_touches_down)无处可发。
        if view == nil {
            continue;
        }
        let responds: bool = msg![env; view respondsToSelector:cancel_sel];
        if !responds {
            // 命中视图都是 UIView 子类,宿主 UIView 实现了 touchesCancelled:withEvent:,正常走不到这里。
            // 刻意不退回 touchesEnded::那样会把取消重新变回一次点击。
            log!(
                "[复核修 2026-09-15] 视图 {:?} 不响应 touchesCancelled:withEvent:,取消消息丢弃",
                view
            );
            continue;
        }
        // [复核修 2026-09-15] R1-3 返修:发取消之前做 cocos2d 收尾(此时分发器的 claimedTouches 还没移除触点,
        // 才认得出是谁认领了它)。
        if let Some(list) = view_touch_lists.get(&view) {
            village_cancel |= cocos2d_prepare_cancel(env, view, list);
            if let Some(layer) = find_standard_delegate(env, view, &["FriendsVillageLayer"]) {
                friends_layers.push(layer);
            }
        }
        log_dbg!(
            "Sending [{:?} touchesCancelled:{:?} withEvent:{:?}]",
            view,
            touches,
            event
        );
        let _: () = msg_send(env, (view, cancel_sel, touches, event));
    }
    if village_cancel {
        reset_obj_selector_after_cancel(env);
    }
    for layer in friends_layers {
        reset_friends_village_after_cancel(env, layer);
    }

    release(env, pool);
}

fn current_touches_pinched_clear(env: &mut Environment, finger_id: FingerId) {
    env.framework_state.uikit.ui_touch.pinched.remove(&finger_id);
}

/// [2026-10-10 触摸 P0] 双指缩放后先后抬起手指,先抬的那根被游戏当成一次单指点击。
/// 游戏只按本次 NSSet 的触点数区分单双指:-[GameManager processTouch:withType:]@0x1a680 在 0x1a6f8 见 count==1 走单指
/// (依次交给 VillageLayer、Porter、ActorManager、ObjSelector),count≥2 只有移动才在 0x1a7ce zoom:touch2:,按下/抬起直接返回;
/// -[NewGameManager processTouch:withType:]@0x245474(岛、节日村)同构。于是缩放完两指先后松开时,先抬的那根以 count==1 的抬起
/// 收尾:-[ObjSelector touchEnd:]@0x4b284 在 isMoved==0 时点开第二根手指按下处的建筑/作物;-[Porter touchEnd:]@0x30cc0
/// (岛上 NewScenePorter@0x271728)见上一次类型不是移动,手指按过底座就 quickFinish 直接确认摆放(买来的扣钱),否则把物件
/// 瞬移到抬起点;后抬的那根再瞬移一次。
/// 真机上这层很少暴露:UIKit 按显示帧合批,两指在同一帧内松开就是一次 count==2 的抬起被整包忽略;第一根手指按下后的细小抖动
/// 也会先以单指移动把 isMoved 置 1。touchHLE 只合并 4ms 内的事件,触屏起拖容差又吞掉了按下后的小抖动,缩放过程中游戏一次
/// 单指移动也看不到,第一次松手就成了一次干净的点击(0.0.9 起长屏手机最常见)。
/// 做法:两根以上【没被目标代理认领】的手指一起移动、送进标准代理里有 VillageLayer/InGameLayer 的 EAGLView 时(GameManager
/// 收到 count≥2,即真的发生了缩放),把这些手指记为「参与过缩放」;它们抬起时改走 [handle_touches_cancelled]:游戏走
/// processTouch:withType:3(各子处理器只对类型 2 做点击),最后一根结束后由 [reset_obj_selector_after_cancel] 清 ObjSelector
/// 标志、把摆放中的 Porter 复位。效果等于两指在同一帧松开。被 CCMenu 等认领的手指(一指按着按钮、一指拖地图)不记,照常抬起;
/// 单指拖动、小游戏、UIKit 视图都不受影响。缩放后剩下的那根手指照样可以继续单指拖地图,只是松开时不算点击。
fn mark_village_pinch(env: &mut Environment, view: id, list: &[(FingerId, id)]) {
    if list.len() < 2 {
        return;
    }
    {
        let set = &env.framework_state.uikit.ui_touch.pinched;
        if list.iter().all(|(finger, _)| set.contains(finger)) {
            return;
        }
    }
    if class_chain_match(env, view, &["EAGLView"]).is_none() {
        return;
    }
    let Some(dispatcher) = read_id_ivar(env, view, "touchDelegate_") else {
        return;
    };
    if class_chain_match(env, dispatcher, &["CCTouchDispatcher"]).is_none() {
        return;
    }
    let standard = read_id_ivar(env, dispatcher, "standardHandlers").unwrap_or(nil);
    if standard == nil {
        return;
    }
    // [2026-10-11 触摸 P0] 复核返修:标准代理里除了村庄层,还有别的「靠抬起干活」的标准代理时不记——剧情对话
    // StoryLayer/TimeStoryLayer/VipStoryLayer/NewSceneStoryLayer 只实现 ccTouchesEnded:(补全文字/翻页),不认取消;
    // 好友地图 FriendsVillageLayer 按抬起进好友庄园。把它们的抬起改成取消会让这一下没反应。
    let ended_sel: SEL = env
        .objc
        .register_host_selector("ccTouchesEnded:withEvent:".to_string(), &mut env.mem);
    let mut village: Option<&'static str> = None;
    let count: NSUInteger = msg![env; standard count];
    for i in 0..count {
        let handler: id = msg![env; standard objectAtIndex:i];
        let delegate = read_id_ivar(env, handler, "delegate").unwrap_or(nil);
        if delegate == nil {
            continue;
        }
        if let Some(hit) = class_chain_match(env, delegate, COCOS_VILLAGE_LAYERS) {
            village = Some(hit);
            continue;
        }
        let responds: bool = msg![env; delegate respondsToSelector:ended_sel];
        if responds {
            return;
        }
    }
    let Some(village) = village else {
        return;
    };
    // [2026-10-11 触摸 P0] 复核返修:管理器交互关着时(-[StoryLayer beginStory]@0x114724 setIsInteractEnabled:NO 等)
    // -[GameManager processTouch:withType:]@0x1a69a 直接返回,根本没缩放,不记。单例只读静态变量(GameManager
    // +sharedManager@0x18b50 缓存在 0xb4095c,NewGameManager +sharedManager@0x2453e4 缓存在 0xb40be0),不发消息。
    let (static_slot, manager_class) = if village == "VillageLayer" {
        (0xb4095cu32, "GameManager")
    } else {
        (0xb40be0u32, "NewGameManager")
    };
    let manager_bits: GuestUSize = env.mem.read(ConstPtr::<GuestUSize>::from_bits(static_slot));
    let manager: id = Ptr::from_bits(manager_bits);
    if class_chain_match(env, manager, &[manager_class]).is_none() {
        return;
    }
    if let Some(ptr) = env
        .objc
        .object_lookup_ivar(&env.mem, manager, &"isInteractEnabled".to_string())
    {
        // BOOL(char,1 字节)。
        let ptr: MutPtr<u8> = ptr.cast();
        let enabled: u8 = env.mem.read(ptr);
        if enabled == 0 {
            return;
        }
    }
    // 去掉被目标代理认领的触点(-[CCTouchDispatcher touches:withEvent:withTouchType:] 只把没认领的交给标准代理)。
    let mut unclaimed: Vec<FingerId> = list.iter().map(|&(finger, _)| finger).collect();
    let targeted = read_id_ivar(env, dispatcher, "targetedHandlers").unwrap_or(nil);
    if targeted != nil {
        let count: NSUInteger = msg![env; targeted count];
        for i in 0..count {
            let handler: id = msg![env; targeted objectAtIndex:i];
            let claimed = read_id_ivar(env, handler, "claimedTouches").unwrap_or(nil);
            if claimed == nil {
                continue;
            }
            let claimed_count: NSUInteger = msg![env; claimed count];
            if claimed_count == 0 {
                continue;
            }
            for &(finger, touch) in list {
                let contains: bool = msg![env; claimed containsObject:touch];
                if contains {
                    unclaimed.retain(|&f| f != finger);
                }
            }
        }
    }
    if unclaimed.len() < 2 {
        return;
    }
    let set = &mut env.framework_state.uikit.ui_touch.pinched;
    let before = set.len();
    set.extend(unclaimed.iter().copied());
    if set.len() != before {
        log!(
            "[触摸 P0] 村庄/岛上双指缩放:手指 {:?} 抬起时按取消处理",
            unclaimed
        );
    }
}

/// [复核修 2026-09-15] R1-3 返修(复核 issue 1):不认取消、却只靠 ccTouchEnded: 清门控的 cocos2d 目标代理
/// → 门控 ivar(都是 int)。这些类实现了 ccTouchBegan:/ccTouchEnded:,但自己和父类链(CCNode,或
/// CCLayerColor → CCLayer → CCNode)都没有 ccTouchCancelled:withEvent:(整个二进制只有 CCMenu、CCScrollView、
/// InviteFriendsLayer 实现)。CCTouchDispatcher 注册时按 respondsToSelector: 置 enabledSelectors
/// (-[CCTargetedTouchHandler initWithDelegate:priority:swallowsTouches:]@0x2f6712),取消时只把触点移出
/// claimedTouches(0x2f5ed2-0x2f5ee2),取消位没置就不回调(0x2f5eb6),门控于是永远停在 1:
/// - OutputHanlder.state_:ccTouchBegan@0x14ca9a 非 0 直接返回 NO,认领时 @0x14cb0a 置 1,只有
///   ccTouchEnded@0x14cb46 清零;onEnter@0x14b2fe 以优先级 0 注册并吞触摸。卡住后建筑头顶的产出图标
///   再也收不了(触摸落到下面的 ObjSelector,变成打开建筑),直到它被重建。
/// - TreasureRewardLayer._touchState:ccTouchBegan@0x4157ca 判断、@0x4157ee 置 1,ccTouchEnded@0x4158bc 清零;
///   可见时认领任意位置的触摸(优先级 -128)。卡住后宝箱/兔子奖励领不了,层一直留在屏幕上。
/// - FinalRewardAnimation._touchState:@0x2da896 判断、@0x2da8ba 置 1,ccTouchEnded@0x2da8e0 清零;秋季终奖同上。
/// 核查:列出实现 ccTouchBegan: 却不认取消的类,取 Began/Ended 共同读写的 ivar,门控只有这三处
/// (BugGame.m_level/level4、CutFruit.m_touchLayer 只是选关 / 子层引用,不是门控)。
/// 取舍:清零等于 ccTouchEnded: 里"只清零、不调 processTouched / onSpriteTouched:"的那半截,不收产出、
/// 不领奖励;不改成给它们补发 ccTouchEnded:(那样滚一下滚轮就收产出、领奖励,等于把取消又变回点击)。
/// 以后发现新的同类门控,往表里加一行即可;表外不认取消的代理照旧不回调。
/// [2026-10-10 触摸 P0] 补三处同构门控(机器扫描:实现 ccTouchBegan:/ccTouchEnded: 却不认取消、Began 读 Ended 清零的 int 成员;
/// 当初「只有这三处」的核查漏了它们):
/// - AlarmFlag.state_(+476):ccTouchBegan@0xc0588 在 0xc05a6 非 0 返回 NO,ccTouchEnded@0xc064c 0xc0698 清零。成熟作物头顶的
///   收获旗(-[Farm cropMatureHandler]@0x4a0b4)、岛上商铺售罄旗、发现号返航旗。
/// - GameRoomFlag.state_(+476):ccTouchBegan@0xdbcfc / ccTouchEnded@0xdbe6c 同构。游戏屋头顶的小游戏图标。
/// - NpcPrompt.state_(+480):ccTouchBegan@0x123560 / ccTouchEnded@0x123648 同构。NPC/任务对象头顶的感叹号提示。
/// 桌面滚轮捏合两根虚拟手指以取消结束,落在这些图标上就把门控卡在 1:之后收获旗、游戏屋图标、感叹号再也点不动,
/// 点下去落到下面的 ObjSelector 变成打开别的东西;安卓/iOS 切后台、打开修改器时按着的手指同理。
/// (BugGame.level1..4/m_level、CutFruit.m_touchLayer 是选关/子层引用,不是门控。)
const COCOS_CANCEL_GATES: &[(&str, &str)] = &[
    ("OutputHanlder", "state_"),
    ("TreasureRewardLayer", "_touchState"),
    ("FinalRewardAnimation", "_touchState"),
    ("AlarmFlag", "state_"),
    ("GameRoomFlag", "state_"),
    ("NpcPrompt", "state_"),
];

/// [复核修 2026-09-15] R1-3 返修(复核 issue 2):走 GameManager / NewGameManager 的村庄层(标准代理)。
/// -[VillageLayer ccTouchesCancelled:withEvent:]@0x3558c → [GameManager processTouch:withType:3];
/// -[InGameLayer ccTouchesCancelled:withEvent:]@0x2403f8(节日村 HolidayVillageLayer 等子类继承它)→
/// [NewGameManager processTouch:withType:3]。两者单指时都会转给 ObjSelector,见 [reset_obj_selector_after_cancel]。
const COCOS_VILLAGE_LAYERS: &[&str] = &["VillageLayer", "InGameLayer"];

/// [2026-11-07 第十九轮] 前台有这些界面时,滚轮不合成地图缩放(见 [wheel_pinch_allowed_for])。
/// 右侧抽屉/顶层面板的 ccTouchBegan: 多数「永远认领、点到面板外就 detech」(如 -[GoodsViewLayer ccTouchBegan:withEvent:]@0x1b8834),
/// 加上建造商店与岛上的店铺/公寓/餐厅、各列表宿主。
const WHEEL_PINCH_BLOCKERS: &[&str] = &[
    "CCScrollView",
    "GoodsViewLayer",
    "ShopItemsLayer",
    "ShoppingView",
    "ApartmentView",
    "RestaurantView",
    "NewStyleStoreMainLayer",
    "NewStyleStoreMenuView",
    "NewStyleStoreItemsView",
    "PaybackObjectsTableLayer",
    "HouseRecyclerView",
    "AnimalsRecyclerView",
    "GiftViewLayer",
    "DecorateRoomLayer",
    "CropViewLayer",
    "FlowerCropViewLayer",
    "FruitCropViewLayer",
    "CropInfoView",
    "BuildingView",
    "MessagesLayer",
    "MusicHallLayer",
    "JunkShopLayer",
    "CafeShopLayer",
    // [2026-12-13 第十九轮补查 R19X-ISL-1] 同样「始终认领、点面板外就关」的面板(ccTouchBegan 里发 detech/detach,-128 吞触摸):
    // 探险船 @0x368114、超级贝壳树 @0x369dec、领奖弹层 @0x373eb8、圣诞树 @0x348430、水塔 @0x3e99c0。全二进制这类面板共 22 个,
    // 以前漏了这 5 个,滚一下就把面板关掉。
    "DiscoveryShipView",
    "SuperShellTreeView",
    "NewRewardsLayer",
    "ChrismasTreeView",
    "WaterTowerView",
];

/// [2026-11-07 第十九轮 R19-A-1/B-1/B-2/C-2/E-1/G-04] 滚轮虚拟捏合能否投给这个视图:
/// ① 是游戏的 EAGLView,它的 CCTouchDispatcher 标准代理里有村庄层 VillageLayer / 岛上 InGameLayer;
/// ② 对应管理器(GameManager 缓存在 0xb4095c、NewGameManager 缓存在 0xb40be0)的 isInteractEnabled 非 0——小游戏
///    (-[MiniGameManager startMiniGame:playType:callbackTarget:select:] 起)、剧情、任务、升级框都会关掉交互;
/// ③ 目标代理表里没有可见的 [WHEEL_PINCH_BLOCKERS] 界面。
/// 与 [mark_village_pinch] 同一套判据,只读成员、不改游戏状态。
fn wheel_pinch_allowed_for(env: &mut Environment, view: id) -> bool {
    if class_chain_match(env, view, &["EAGLView"]).is_none() {
        return false;
    }
    let Some(dispatcher) = read_id_ivar(env, view, "touchDelegate_") else {
        return false;
    };
    if class_chain_match(env, dispatcher, &["CCTouchDispatcher"]).is_none() {
        return false;
    }
    let standard = read_id_ivar(env, dispatcher, "standardHandlers").unwrap_or(nil);
    if standard == nil {
        return false;
    }
    let mut village: Option<&'static str> = None;
    let count: NSUInteger = msg![env; standard count];
    for i in 0..count {
        let handler: id = msg![env; standard objectAtIndex:i];
        let delegate = read_id_ivar(env, handler, "delegate").unwrap_or(nil);
        if delegate == nil {
            continue;
        }
        if let Some(hit) = class_chain_match(env, delegate, COCOS_VILLAGE_LAYERS) {
            village = Some(hit);
            break;
        }
    }
    let Some(village) = village else {
        wheel_block_log("前台不是村庄或岛上地图(小游戏、全屏界面等)");
        return false;
    };
    let (static_slot, manager_class) = if village == "VillageLayer" {
        (0xb4095cu32, "GameManager")
    } else {
        (0xb40be0u32, "NewGameManager")
    };
    let manager_bits: GuestUSize = env.mem.read(ConstPtr::<GuestUSize>::from_bits(static_slot));
    let manager: id = Ptr::from_bits(manager_bits);
    if class_chain_match(env, manager, &[manager_class]).is_none() {
        return false;
    }
    if let Some(ptr) = env
        .objc
        .object_lookup_ivar(&env.mem, manager, &"isInteractEnabled".to_string())
    {
        let ptr: MutPtr<u8> = ptr.cast();
        let enabled: u8 = env.mem.read(ptr);
        if enabled == 0 {
            wheel_block_log(&format!(
                "{} 的交互已关闭(小游戏、剧情、任务框等)",
                manager_class
            ));
            return false;
        }
    }
    let targeted = read_id_ivar(env, dispatcher, "targetedHandlers").unwrap_or(nil);
    if targeted != nil {
        let count: NSUInteger = msg![env; targeted count];
        for i in 0..count {
            let handler: id = msg![env; targeted objectAtIndex:i];
            let delegate = read_id_ivar(env, handler, "delegate").unwrap_or(nil);
            if delegate == nil {
                continue;
            }
            if let Some(hit) = class_chain_match(env, delegate, WHEEL_PINCH_BLOCKERS) {
                let visible = env
                    .objc
                    .object_lookup_ivar(&env.mem, delegate, &"visible_".to_string())
                    .map(|p| env.mem.read(p.cast::<u8>().cast_const()))
                    .unwrap_or(1);
                // [2026-12-13 第十九轮补查 R19X-L-2] 父节点隐藏的不算:拍照模式的相框列表挂在隐藏的 frameNode_ 下
                // (-[CameraLayer initVipPhotoFrame] 0xab396 setVisible:NO),表格自身 visible_ 仍是 1,以前一直挡住取景缩放。
                if visible != 0 && node_chain_running_visible(env, delegate) {
                    log!("[滚轮] 前台有 {}(可见),这次滚轮不当地图缩放交给游戏", hit);
                    return false;
                }
            }
        }
    }
    true
}

/// [2026-11-07 第十九轮] 滚轮因「前台不是地图」或「交互已关闭」被挡时记一笔(限前 30 次,连续滚动不刷屏),
/// 无头测试据此确认小游戏、选关页里的滚轮没有交给游戏。
fn wheel_block_log(why: &str) {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 30 {
        log!("[滚轮] {},这次滚轮不当地图缩放交给游戏", why);
    }
}

/// [复核修 2026-09-15] R1-3 返修:沿对象的 isa/superclass 链找第一个名字在 names 里的类(不发消息)。
/// 只用于游戏自己的对象(EAGLView、CCTouchDispatcher、cocos2d 节点),它们的类链都是真实类;遇到 NSObject 就停。
fn class_chain_match(env: &Environment, obj: id, names: &[&'static str]) -> Option<&'static str> {
    if obj == nil {
        return None;
    }
    let mut class = ObjC::read_isa(obj, &env.mem);
    for _ in 0..32 {
        if class == nil {
            return None;
        }
        let name = env.objc.try_get_class_name(class)?;
        if let Some(&hit) = names.iter().find(|&&n| n == name) {
            return Some(hit);
        }
        if name == "NSObject" {
            return None;
        }
        class = env.objc.get_superclass(class);
    }
    None
}

/// [复核修 2026-09-15] R1-3 返修:按名字读对象型 ivar(沿类链查,偏移取运行时值,不写死)。没有这个 ivar 返回 None。
fn read_id_ivar(env: &Environment, obj: id, name: &str) -> Option<id> {
    if obj == nil {
        return None;
    }
    let ptr = env
        .objc
        .object_lookup_ivar(&env.mem, obj, &name.to_string())?;
    let bits: GuestUSize = env.mem.read(ptr);
    Some(Ptr::from_bits(bits))
}

/// [复核修 2026-09-15] R1-3 返修:给 EAGLView 发 touchesCancelled:withEvent: 之前的 cocos2d 收尾。
/// ① 目标代理:被取消的触点在某个 CCTargetedTouchHandler 的 claimedTouches 里、代理又不认
///    ccTouchCancelled:withEvent: 时,按 [COCOS_CANCEL_GATES] 把代理的门控清零。必须在发取消之前做:
///    分发器处理取消时会把触点移出 claimedTouches,之后就认不出认领者了;它对这类代理不回调,先清不影响分发。
///    CCMenu 等认取消的照常交给分发器走 ccTouchCancelled:(只 unselected,不 activate)。
/// ② 标准代理里有 [COCOS_VILLAGE_LAYERS] 时返回 true,由调用方发完取消后清 ObjSelector 残留。
/// 在运行循环处理事件时调用(不在 drawScene/mainLoop 帧栈上);只读 ivar、发宿主实现的
/// count / objectAtIndex: / containsObject: / respondsToSelector:,不跑游戏代码。
fn cocos2d_prepare_cancel(env: &mut Environment, view: id, cancelled: &[id]) -> bool {
    // -[EAGLView touchesCancelled:withEvent:]@0x2f7750 把取消转给 touchDelegate_(CCTouchDispatcher)。
    if cancelled.is_empty() || class_chain_match(env, view, &["EAGLView"]).is_none() {
        return false;
    }
    let Some(dispatcher) = read_id_ivar(env, view, "touchDelegate_") else {
        return false;
    };
    if class_chain_match(env, dispatcher, &["CCTouchDispatcher"]).is_none() {
        return false;
    }

    // ① 目标代理(-[CCTouchDispatcher init]@0x2f558c 建的 NSMutableArray,宿主实现)。
    let targeted = read_id_ivar(env, dispatcher, "targetedHandlers").unwrap_or(nil);
    if targeted != nil {
        let cancel_sel: SEL = env
            .objc
            .register_host_selector("ccTouchCancelled:withEvent:".to_string(), &mut env.mem);
        let count: NSUInteger = msg![env; targeted count];
        for i in 0..count {
            let handler: id = msg![env; targeted objectAtIndex:i];
            let claimed = read_id_ivar(env, handler, "claimedTouches").unwrap_or(nil);
            let delegate = read_id_ivar(env, handler, "delegate").unwrap_or(nil);
            if claimed == nil || delegate == nil {
                continue;
            }
            let mut claims_cancelled = false;
            for &touch in cancelled {
                let contains: bool = msg![env; claimed containsObject:touch];
                if contains {
                    claims_cancelled = true;
                    break;
                }
            }
            if !claims_cancelled {
                continue;
            }
            let responds: bool = msg![env; delegate respondsToSelector:cancel_sel];
            if responds {
                continue;
            }
            let mut gate: Option<(&'static str, &'static str)> = None;
            for &(class, ivar) in COCOS_CANCEL_GATES {
                if class_chain_match(env, delegate, &[class]).is_some() {
                    gate = Some((class, ivar));
                    break;
                }
            }
            let Some((class, ivar)) = gate else {
                log_dbg!(
                    "[复核修 2026-09-15] 取消触摸:目标代理 {:?} 不认 ccTouchCancelled:withEvent:,不在门控表里,不回调",
                    delegate
                );
                continue;
            };
            let Some(ptr) = env
                .objc
                .object_lookup_ivar(&env.mem, delegate, &ivar.to_string())
            else {
                log!(
                    "[复核修 2026-09-15] 取消触摸:{} {:?} 找不到门控 ivar {},跳过",
                    class,
                    delegate,
                    ivar
                );
                continue;
            };
            let old: GuestUSize = env.mem.read(ptr);
            if old != 0 {
                env.mem.write(ptr, 0);
            }
            log!(
                "[复核修 2026-09-15] 取消触摸:{} {:?} 认领了被取消的触点但不认 ccTouchCancelled:withEvent:,门控 {} 由 {} 清零(不收产出/不领奖励)",
                class,
                delegate,
                ivar,
                old
            );
        }
    }

    // ② 标准代理里有没有村庄层。
    let standard = read_id_ivar(env, dispatcher, "standardHandlers").unwrap_or(nil);
    if standard != nil {
        let count: NSUInteger = msg![env; standard count];
        for i in 0..count {
            let handler: id = msg![env; standard objectAtIndex:i];
            let delegate = read_id_ivar(env, handler, "delegate").unwrap_or(nil);
            if class_chain_match(env, delegate, COCOS_VILLAGE_LAYERS).is_some() {
                return true;
            }
        }
    }
    false
}

/// [复核修 2026-09-15] R1-3 返修(复核 issue 2):取消后清村庄 ObjSelector 的单次触摸标志。
/// 捏合的一根虚拟手指被 CCMenu 等目标代理吞掉时,另一根以单指身份进 GameManager / NewGameManager:
/// -[ObjSelector touchBegan:] 在 0x4b268 置 isSelected=1,touchMove: 在 0x4b27e 置 isMoved=1;取消(类型 3)
/// ObjSelector 什么也不做(processTouch:withType:@0x4af9a、specialObjectProcessTouch:withType:@0x4b024 只处理
/// 0/1/2),而 touchBegan: 从不清 isMoved,只有 touchEnd: 末尾 0x4bcee/0x4bcf2(specialObjectTouchEnd: 末尾同理)
/// 清两个标志。于是下一次正常点建筑时 touchEnd: 在 0x4b2c8 看到 isMoved=1,直接跳去清零、不选中,这次点击丢失。
/// 这里补上 touchEnd: 那段"不选中、只清零"的收尾。
/// 复核说节日村 HolidayVillageLayer 没有 ccTouchesCancelled:、NewGameManager 收不到类型 3——不对:它继承
/// InGameLayer 的实现(@0x2403f8),分发器按 respondsToSelector: 置位(@0x2f6580)照样回调;但 NewGameManager
/// 单指时同样转给 ObjSelector(@0x2456d2),残留一样,这里一并清掉。
/// 只在没有别的手指还按着时清(别的手指可能正在点建筑,标志归它)。+[ObjSelector instance]@0x4adb4 是原版
/// 单例取法;调用方已确认标准代理里有 VillageLayer/InGameLayer(本游戏的类),类一定存在。
fn reset_obj_selector_after_cancel(env: &mut Environment) {
    if !env
        .framework_state
        .uikit
        .ui_touch
        .current_touches
        .is_empty()
    {
        return;
    }
    let class = env.objc.get_known_class("ObjSelector", &mut env.mem);
    let instance_sel: SEL = env
        .objc
        .register_host_selector("instance".to_string(), &mut env.mem);
    let selector: id = msg_send(env, (class, instance_sel));
    reset_porters_after_cancel(env);
    if selector == nil {
        return;
    }
    for name in ["isSelected", "isMoved"] {
        let Some(ptr) = env
            .objc
            .object_lookup_ivar(&env.mem, selector, &name.to_string())
        else {
            continue;
        };
        // 两个标志都是 BOOL(char,1 字节),不能按 4 字节写。
        let ptr: MutPtr<u8> = ptr.cast();
        let old: u8 = env.mem.read(ptr);
        if old != 0 {
            env.mem.write(ptr, 0u8);
            log!(
                "[复核修 2026-09-15] 取消触摸后清 ObjSelector.{}({} → 0),免得下一次点建筑被当成拖动丢掉",
                name,
                old
            );
        }
    }
}

/// [2026-10-11 触摸 P0] EAGLView 的标准代理里第一个类链命中 names 的代理(只读 ivar、发宿主实现的 count/objectAtIndex:)。
fn find_standard_delegate(env: &mut Environment, view: id, names: &[&'static str]) -> Option<id> {
    if class_chain_match(env, view, &["EAGLView"]).is_none() {
        return None;
    }
    let dispatcher = read_id_ivar(env, view, "touchDelegate_")?;
    if class_chain_match(env, dispatcher, &["CCTouchDispatcher"]).is_none() {
        return None;
    }
    let standard = read_id_ivar(env, dispatcher, "standardHandlers").unwrap_or(nil);
    if standard == nil {
        return None;
    }
    let count: NSUInteger = msg![env; standard count];
    for i in 0..count {
        let handler: id = msg![env; standard objectAtIndex:i];
        let delegate = read_id_ivar(env, handler, "delegate").unwrap_or(nil);
        if class_chain_match(env, delegate, names).is_some() {
            return Some(delegate);
        }
    }
    None
}

/// [2026-10-11 触摸 P0] 取消后复位好友地图头像单元的按下标志。
/// -[FriendsVillageLayer ccTouchesCancelled:withEvent:]@0x104f64 只清 isMoving_;-[FriendVillageUnit touchBeganHandler:withEvent:]
/// @0x10f0ec 命中头像时置 isTouched_=1,只有 touchEndedHandler 末尾与 resetTouch 清零,而 touchEndedHandler@0x10f174 不看抬起位置、
/// 见 isTouched_ 就进那位好友的庄园。系统取消(安卓手势返回等)、切后台时按在头像上的手指被取消后,下一次在空白处单击就进了
/// 之前按过的那位好友的庄园。原版自带 -[FriendsVillageLayer resetAllTouchs]@0x104c68(对全部单元 resetTouch),没有别的手指
/// 还按着时调它。在运行循环处理事件时调用,可以发消息。
fn reset_friends_village_after_cancel(env: &mut Environment, layer: id) {
    if !env
        .framework_state
        .uikit
        .ui_touch
        .current_touches
        .is_empty()
    {
        return;
    }
    let sel: SEL = env
        .objc
        .register_host_selector("resetAllTouchs".to_string(), &mut env.mem);
    let _: () = msg_send(env, (layer, sel));
    log!("[触摸 P0] 取消触摸后复位好友地图头像的按下标志(resetAllTouchs)");
}

/// [2026-10-10 触摸 P0] 取消后把摆放中的 Porter / NewScenePorter 从「按下/拖动中」复位。
/// 原版 -[Porter touchEnd:]@0x30cc0(岛上 -[NewScenePorter touchEnd:]@0x271728 同构):本手势移动过(prevTouchType==1)就
/// state=1 并 [[EditMenuLayer sharedInstance] update:objSprite] 把 ✓⇄⊘ 挪到物件旁;没移动且 state==2(按在底座上)就
/// quickFinish 直接确认摆放;否则把物件瞬移到手指处。processTouch:withType:3(取消)不转给 touch*,state 停在 2/3:
/// 下一次在任意位置单击(touchBegan 没按在底座上不改 state)抬起时见 state==2 就 quickFinish——把还红着/没摆好的物件
/// 直接确认放下(买来的东西扣钱);state==3 时下一次拖动从任意位置都会拖走物件。桌面滚轮捏合以取消结束、
/// 切后台/打开修改器时按着的手指都会走到这里。
/// 修法:照原版「移动过」那一支收尾——state 为 2/3 时置 1 并让编辑菜单跟到物件旁;不确认、不瞬移、不扣钱。
/// 单例只读静态变量(Porter +instance@0x28f40 缓存在 0xb40968,NewScenePorter +instance@0x26adb8 缓存在 0xb40c04),
/// 不存在就不调 +instance,免得凭空建一个。调用方已确认没有别的手指还按着;在运行循环处理事件时调用,可以发消息。
fn reset_porters_after_cancel(env: &mut Environment) {
    // [2026-11-07 第十九轮 R19-D-4] 按图身起拖用的是抓取偏移(putRef 可能在占地范围外),收尾时复位到占地中心。
    crate::mole_cheats::porter_grab_restore(env, "触摸被取消");
    for (static_slot, menu_class) in [(0xb40968u32, "EditMenuLayer"), (0xb40c04u32, "NewSceneEditMenuLayer")] {
        let porter_bits: GuestUSize = env.mem.read(ConstPtr::<GuestUSize>::from_bits(static_slot));
        if porter_bits == 0 {
            continue;
        }
        let porter: id = Ptr::from_bits(porter_bits);
        let Some(state_ptr) = env
            .objc
            .object_lookup_ivar(&env.mem, porter, &"state".to_string())
        else {
            continue;
        };
        let state: GuestUSize = env.mem.read(state_ptr);
        if state != 2 && state != 3 {
            continue;
        }
        env.mem.write(state_ptr, 1);
        let sprite = read_id_ivar(env, porter, "objSprite").unwrap_or(nil);
        if sprite != nil {
            let class = env.objc.get_known_class(menu_class, &mut env.mem);
            let shared_sel: SEL = env
                .objc
                .register_host_selector("sharedInstance".to_string(), &mut env.mem);
            let menu: id = msg_send(env, (class, shared_sel));
            if menu != nil {
                let update_sel: SEL = env
                    .objc
                    .register_host_selector("update:".to_string(), &mut env.mem);
                let _: () = msg_send(env, (menu, update_sel, sprite));
            }
        }
        log!(
            "[触摸 P0] 取消触摸:摆放中的 {:?} state {} → 1(不确认、不瞬移),编辑菜单跟到物件旁",
            porter,
            state
        );
    }
}

/// [2026-11-07 第十九轮] 桌面滚轮翻列表:滚一格移动的点数(主村仓库格子高 192,约三分之一格)。
const WHEEL_SCROLL_STEP: f32 = 64.0;
/// [2026-11-07 第十九轮] +[CCDirector sharedDirector]@0x2c7928 的单例静态变量。只读它,不调 sharedDirector
/// (那会在导演建好之前新建一个)。
const CC_SHARED_DIRECTOR_SLOT: u32 = 0xb40cdc;

/// [2026-11-07 第十九轮] 鼠标滚轮/触控板翻列表(桌面;安卓、iPad 接鼠标时走同一路径)。
/// 原版 iPad 没有滚轮。ecc4400 起光标下有可见列表时,滚轮不再合成虚拟双指交给游戏(以前滚一格会点中格子、
/// 关掉抽屉、在建造商店直接购买),列表于是只能按住拖。这里照游戏自己的门控找光标下的列表,直接改它的滚动位置:
/// ① 光标下的视图按 handle_touches_down 同样的方式命中(窗口从前往后 pointInside → hitTest),必须是游戏的
///    EAGLView,取它的 CCTouchDispatcher;光标经 -[CCDirector convertToGL:] 转成世界坐标。宿主直接发消息,
///    不经过宽屏 UI43 按调用点的坐标换算,用的是真实几何。
/// ② 目标代理里排在最前(优先级最高)、光标落在自身 viewSize 范围内的 CCScrollView(含 CCTableView)就是光标下的列表。
///    判据同 -[CCScrollView ccTouchBegan:withEvent:]@0x8fa9c 与 ccTouchMoved:@0x8fc04:自身和各级父节点 visible_、
///    在运行中(isRunning_),canDrag_ 非 0,没在手指拖动中(isDragging_ = 0)。不能拖(短列表 Drag:NO)就什么都不做。
/// ③ 新位置夹在 [minContainerOffset, maxContainerOffset](@0x8f27c / @0x8f270)之间,再调
///    -[CCScrollView setContentOffset:]@0x8ed88:手指拖动时 ccTouchMoved: 末尾(0x90016)调的就是它,容器移动后
///    经 scrollViewDidScroll: 让 CCTableView 回收、补齐格子。
/// 不产生任何触摸:不会点中格子、不会关抽屉。竖向列表往下滚看后面的格子,横向列表往下滚看右边的格子。
/// 调用上下文与 route_touch 相同(handle_events 内,可以发 msg_send)。
pub(super) fn wheel_scroll_list(env: &mut Environment, at: Coords, notches: f32) {
    if notches == 0.0 || !notches.is_finite() {
        return;
    }
    let location = CGPoint { x: at.0, y: at.1 };
    let windows = env.framework_state.uikit.ui_view.ui_window.windows.clone();
    let Some((window, in_window)) = windows.into_iter().rev().find_map(|window| {
        let p: CGPoint = msg![env; window convertPoint:location fromWindow:nil];
        let inside: bool = msg![env; window pointInside:p withEvent:nil];
        inside.then_some((window, p))
    }) else {
        return;
    };
    let view: id = msg![env; window hitTest:in_window withEvent:nil];
    if class_chain_match(env, view, &["EAGLView"]).is_none() {
        return;
    }
    let Some(dispatcher) = read_id_ivar(env, view, "touchDelegate_") else {
        return;
    };
    if class_chain_match(env, dispatcher, &["CCTouchDispatcher"]).is_none() {
        return;
    }
    let director_bits: GuestUSize =
        env.mem
            .read(ConstPtr::<GuestUSize>::from_bits(CC_SHARED_DIRECTOR_SLOT));
    let director: id = Ptr::from_bits(director_bits);
    if class_chain_match(env, director, &["CCDirector"]).is_none() {
        return;
    }
    let in_view: CGPoint = msg![env; view convertPoint:location fromView:nil];
    let world: CGPoint = msg![env; director convertToGL:in_view];
    let targeted = read_id_ivar(env, dispatcher, "targetedHandlers").unwrap_or(nil);
    if targeted == nil {
        return;
    }
    let count: NSUInteger = msg![env; targeted count];
    for i in 0..count {
        let handler: id = msg![env; targeted objectAtIndex:i];
        let list = read_id_ivar(env, handler, "delegate").unwrap_or(nil);
        if class_chain_match(env, list, &["CCScrollView"]).is_none()
            || !node_chain_running_visible(env, list)
        {
            continue;
        }
        let Some(size) = read_ivar::<CGSize>(env, list, "viewSize_") else {
            continue;
        };
        let local: CGPoint = msg![env; list convertToNodeSpace:world];
        if !(local.x >= 0.0 && local.x <= size.width && local.y >= 0.0 && local.y <= size.height) {
            continue;
        }
        // 光标下最上层的列表:能拖才滚,不再往下找(下面的列表被它盖着)。
        if read_ivar::<u8>(env, list, "canDrag_").unwrap_or(0) == 0
            || read_ivar::<u8>(env, list, "isDragging_").unwrap_or(0) != 0
        {
            return;
        }
        let horizontal = read_ivar::<i32>(env, list, "direction_").unwrap_or(1) == 0;
        let offset: CGPoint = msg![env; list contentOffset];
        let min: CGPoint = msg![env; list minContainerOffset];
        let max: CGPoint = msg![env; list maxContainerOffset];
        let mut new = offset;
        if horizontal {
            if min.x > max.x {
                return;
            }
            new.x = (offset.x + notches * WHEEL_SCROLL_STEP).clamp(min.x, max.x);
        } else {
            if min.y > max.y {
                return;
            }
            new.y = (offset.y - notches * WHEEL_SCROLL_STEP).clamp(min.y, max.y);
        }
        if (new.x - offset.x).abs() < 0.5 && (new.y - offset.y).abs() < 0.5 {
            return;
        }
        // [2026-12-13] 不走 -[CCScrollView setContentOffset:animated:]@0x8edac:它在竖向时把 y 夹到淘米自加的 [offsetY_, 0]
        // (0x8ee36),建造商店商品列表的 offsetY_ 是 0,位置会被夹回原处(仓库、岛上进货列表不受影响,所以上一轮没发现)。
        // 照手指拖动 ccTouchMoved: 的做法(0x8fe20)直接设容器位置,范围已按 min/maxContainerOffset 夹好,再照
        // setContentOffset: 末尾(0x8effc)通知代理 scrollViewDidScroll:,让表格回收、补齐格子。
        let container = read_id_ivar(env, list, "container_").unwrap_or(nil);
        if container == nil {
            return;
        }
        // [2026-12-13] 淘米版 -[CCScrollView deaccelerateScrolling:]@0x8f320 没有「滑停就注销」的分支,松手后一直每帧在跑,
        // 只有手指再按下(isDragging_ = 1,0x8f344)才注销自己。列表被甩到头以后它每帧把容器夹回边界,滚轮改的位置
        // 下一帧就被拉回去(实测建造商店基础建筑列表甩到底后滚轮 0 → -192 → 0)。这里照手指按下的效果先把它注销。
        let deaccel = env.objc.register_host_selector("deaccelerateScrolling:".to_string(), &mut env.mem);
        let _: () = msg![env; list unschedule:deaccel];
        let _: () = msg![env; container setPosition:new];
        let delegate = read_id_ivar(env, list, "delegate_").unwrap_or(nil);
        if delegate != nil {
            let _: () = msg![env; delegate scrollViewDidScroll:list];
        }
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 20 {
            let class = env
                .objc
                .try_get_class_name(ObjC::read_isa(list, &env.mem))
                .unwrap_or("?")
                .to_string();
            let (ox, oy, nx, ny) = (offset.x, offset.y, new.x, new.y);
            log!(
                "[滚轮] 翻列表 {} {:?}:{} ({:.0},{:.0}) → ({:.0},{:.0})",
                class,
                list,
                if horizontal { "横向" } else { "竖向" },
                ox,
                oy,
                nx,
                ny
            );
        }
        return;
    }
}

/// [2026-11-07 第十九轮] 节点在运行中的场景里、自身和各级父节点都可见(visible_ 与 isRunning_ 非 0,一直到 CCScene)。
fn node_chain_running_visible(env: &Environment, node: id) -> bool {
    if read_ivar::<u8>(env, node, "isRunning_").unwrap_or(0) == 0 {
        return false;
    }
    let mut n = node;
    for _ in 0..64 {
        if n == nil {
            return false;
        }
        if read_ivar::<u8>(env, n, "visible_").unwrap_or(1) == 0 {
            return false;
        }
        if class_chain_match(env, n, &["CCScene"]).is_some() {
            return true;
        }
        n = read_id_ivar(env, n, "parent_").unwrap_or(nil);
    }
    false
}

/// [2026-11-07 第十九轮] 按名字读任意可安全读取类型的 ivar(沿类链查,偏移取运行时值)。没有这个 ivar 返回 None。
fn read_ivar<T: crate::mem::SafeRead>(env: &Environment, obj: id, name: &str) -> Option<T> {
    if obj == nil {
        return None;
    }
    let ptr = env
        .objc
        .object_lookup_ivar(&env.mem, obj, &name.to_string())?;
    Some(env.mem.read(ptr.cast::<T>().cast_const()))
}
