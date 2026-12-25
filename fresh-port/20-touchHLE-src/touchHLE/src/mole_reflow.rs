//! [2026-12-24] 手机、平板的画布比例在游戏运行中变了(折叠屏开合、三折叠、分屏小窗、iPad 窗口)之后的重新排版。
//! 平时只由 Window::viewport 等比补边;村庄或标题空闲一会儿才照原版流程重建一次场景。
use crate::frameworks::core_graphics::{CGPoint, CGRect, CGSize};
use crate::frameworks::foundation::ns_string::{get_static_str, to_rust_string};
use crate::mem::{ConstPtr, Ptr};
use crate::mole_dev::{
    find_node_by_class, ivar_offset, main_map_loading, main_village_layer, read_id_at,
    running_scene, scene_id, sel, singleton, story_in_progress, wrapper_game_mode,
};
use crate::objc::{id, msg_send, nil};
use crate::Environment;
use std::cell::Cell;
use std::time::{Duration, Instant};

type Size = (u32, u32);

/// 村庄里也重建;只想在标题重排就改成 false。
const REBUILD_VILLAGE: bool = true;
const CHECK_EVERY: Duration = Duration::from_millis(250);
/// +[InGameScene scene]@0x18638 的全局指针。只能直接读:调 scene 会在没有时新建一个。
const INGAME_SCENE: u32 = 0xb40958;
/// +[ManagerViewController sharedManager]@0x19d118 的全局指针。
const FRIEND_LISTS: u32 = 0xb40b50;

#[derive(Clone, Copy)]
enum Stage {
    /// 旧村庄已拆、已换上空场景,等导演在下一帧真正换下旧场景。
    SwapOut,
    /// 已按新尺寸打开加载层,等它进村。
    Enter(Instant),
}

thread_local! {
    static NEXT_CHECK: Cell<Option<Instant>> = const { Cell::new(None) };
    /// 目标逻辑屏与「从什么时候起一直空闲」;目标变了或中途不空闲都重新计时。
    static IDLE: Cell<Option<(Size, Instant)>> = const { Cell::new(None) };
    static STAGE: Cell<Option<Stage>> = const { Cell::new(None) };
    /// 上一次记进日志的「先补边」原因,同一原因不重复记。
    static BUSY_LOGGED: Cell<Option<&'static str>> = const { Cell::new(None) };
}

fn enabled() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("MOLE_REFLOW").map_or(true, |v| v != "0"))
}

pub fn pending(env: &Environment) -> bool {
    // 真后台不能碰图形接口(iOS 会直接结束进程),回到前台再说。
    if !enabled() || env.window.as_ref().is_some_and(|w| w.is_backgrounded()) {
        return false;
    }
    let stage = STAGE.with(|c| c.get());
    if matches!(stage, Some(Stage::SwapOut)) {
        return true;
    }
    let now = Instant::now();
    if NEXT_CHECK.with(|c| c.get()).is_some_and(|t| now < t) {
        return false;
    }
    NEXT_CHECK.with(|c| c.set(Some(now + CHECK_EVERY)));
    let target = env.window.as_ref().and_then(|w| w.reflow_target());
    if target.is_none() {
        IDLE.with(|c| c.set(None));
        BUSY_LOGGED.with(|c| c.set(None));
    }
    target.is_some() || stage.is_some()
}

pub fn poll(env: &mut Environment) {
    let pool_cls = env.objc.get_known_class("NSAutoreleasePool", &mut env.mem);
    let s = sel(env, "new");
    let pool: id = msg_send(env, (pool_cls, s));
    step(env);
    let s = sel(env, "drain");
    let _: () = msg_send(env, (pool, s));
}

fn step(env: &mut Environment) {
    match STAGE.with(|c| c.get()) {
        Some(Stage::SwapOut) => return enter_village(env),
        Some(Stage::Enter(since)) => return watch_enter(env, since),
        None => {}
    }
    let Some(target) = env.window.as_ref().and_then(|w| w.reflow_target()) else {
        return;
    };
    let mut busy = host_busy(env);
    let mut title = false;
    if busy.is_none() {
        busy = if REBUILD_VILLAGE { village_busy(env) } else { Some("只在标题重排") };
        title = busy.is_some() && title_idle(env);
    }
    let village = busy.is_none();
    if !village && !title {
        IDLE.with(|c| c.set(None));
        note_busy(busy);
        return;
    }
    let now = Instant::now();
    let since = match IDLE.with(|c| c.get()) {
        Some((t, since)) if t == target => since,
        _ => {
            IDLE.with(|c| c.set(Some((target, now))));
            return;
        }
    };
    let (dw, dh) = env.window.as_ref().unwrap().drawable_size();
    let settle = Duration::from_millis(if dw >= dh { 1500 } else { 3000 });
    if now.duration_since(since) < settle {
        return;
    }
    IDLE.with(|c| c.set(None));
    if village {
        leave_village(env);
    } else {
        rebuild_title(env, target);
    }
}

/// 画布比例变了却还不能重排时记一行原因(玩家反馈「展开后四周有边」时从日志就能看出在等什么)。
fn note_busy(why: Option<&'static str>) {
    let Some(why) = why else { return };
    // 按着手指是常态,不记。
    if why != TOUCHING && BUSY_LOGGED.with(|c| c.replace(Some(why))) != Some(why) {
        log!("[重排] 画布比例变了,先补边等空闲:{}", why);
    }
}

const TOUCHING: &str = "手指按着";

/// 宿主这边不能重排的原因;None = 可以。
fn host_busy(env: &Environment) -> Option<&'static str> {
    [
        (env.options.network_access, "联机模式"),
        (crate::mole_cheats::island_session_active(), "在黄金岛上"),
        (crate::mole_menu::is_open(), "修改器菜单开着"),
        (crate::window::mole_text_input_active(), "正在输入文字"),
        (
            crate::frameworks::uikit::ui_view::ui_alert_view::overlay_showing(env),
            "系统弹框开着",
        ),
        (crate::frameworks::uikit::any_touch_down(env), TOUCHING),
    ]
    .into_iter()
    .find_map(|(busy, why)| busy.then_some(why))
}

fn director(env: &mut Environment) -> id {
    singleton(env, "CCDirector", "sharedDirector")
}

/// 导演没暂停、没有等着换的场景、场景栈里只有当前这一个。
fn director_steady(env: &mut Environment) -> bool {
    let d = director(env);
    if d == nil {
        return false;
    }
    let paused: ConstPtr<u8> = Ptr::from_bits(d.to_bits() + ivar_offset(env, 0xb06d18, 48));
    let next = read_id_at(env, d.to_bits() + ivar_offset(env, 0xb06cf0, 60));
    let stack = read_id_at(env, d.to_bits() + ivar_offset(env, 0xb06d00, 68));
    if env.mem.read(paused) != 0 || next != nil || stack == nil {
        return false;
    }
    let s = sel(env, "count");
    let n: u32 = msg_send(env, (stack, s));
    n == 1
}

/// 村庄不能重建的原因;None = 空闲。
fn village_busy(env: &mut Environment) -> Option<&'static str> {
    // main_village_layer 非空 = 正在显示的就是 InGameScene;它必须排第一,hasTopView 等会顺手新建 InGameScene。
    if main_village_layer(env) == nil {
        return Some("不在自己的村庄");
    }
    if !director_steady(env) || scene_id(env) != 1 || main_map_loading(env) {
        return Some("正在切换或装载场景");
    }
    if story_in_progress(env) {
        return Some("剧情进行中");
    }
    if wrapper_game_mode(env) != 1 {
        return Some("搬动、摆放或小游戏中");
    }
    let scene = running_scene(env);
    // 深度从 13 起:只看场景的直接子节点,不遍历整张地图。
    if find_node_by_class(env, scene, "LoadingLayer", 13) != nil {
        return Some("加载画面开着");
    }
    let gm = singleton(env, "GameManager", "sharedManager");
    // 首充礼包窗口挂在村庄界面层上却不带 tag(0x38052c),hasTopView 只认 tag > 0(0x1b798),认不出;它的待办在弹出那一刻
    // 就清了,被重新进村拆掉的话奖励再也领不到。
    let ui = read_id_at(env, gm.to_bits() + ivar_offset(env, 0xb03200, 240));
    if find_node_by_class(env, ui, "FirstChargeGiftsLayer", 13) != nil {
        return Some("首充礼包开着");
    }
    for (name, want, why) in [
        ("isInteractEnabled", 1u8, "村庄暂时不能操作(引导、提示框或动画中)"),
        ("hasTopView", 0, "有界面开着"),
        ("isLogicLayersOpen", 0, "有任务或提示框开着"),
    ] {
        let s = sel(env, name);
        let v: u8 = msg_send(env, (gm, s));
        if v != want {
            return Some(why);
        }
    }
    // 一键收菜/加速等靠调度器分步做,半路清调度器会让「正在进行」标志永远停在 1。
    let wm = singleton(env, "WrapperManager", "sharedManager");
    let s = sel(env, "getOneKeyFuncState:");
    for i in 0..9i32 {
        let busy: u8 = msg_send(env, (wm, s, i));
        if busy != 0 {
            return Some("一键操作进行中");
        }
    }
    // 不足 14 件时原版 -[GameData saveMapData:]@0x76934 不存地图,重进会丢东西:只补边。
    let om = singleton(env, "ObjectManager", "sharedManager");
    let s = sel(env, "objects");
    let objects: id = msg_send(env, (om, s));
    let n: u32 = if objects == nil {
        0
    } else {
        let s = sel(env, "count");
        msg_send(env, (objects, s))
    };
    (n < 14).then_some("村里物件不足 14 件")
}

/// 只认冷启动的标题。标题底下还压着旧村庄(从商店「菜单」回来)时场景栈有两层,留给进村后的 village_busy。
fn title_idle(env: &mut Environment) -> bool {
    let ingame: ConstPtr<u32> = Ptr::from_bits(INGAME_SCENE);
    if env.mem.read(ingame) != 0 || !director_steady(env) {
        return false;
    }
    let scene = running_scene(env);
    let title = find_node_by_class(env, scene, "MainMenuScene", 0);
    if title == nil {
        return false;
    }
    // isEnable=1(点了进村或正在登录会清 0)、isClickingMenu=0、isOptionLayerShow_=0。
    for (slot, off, want) in [(0xb03fa0, 235, 1u8), (0xb03fac, 268, 0), (0xb03fa8, 276, 0)] {
        let p: ConstPtr<u8> = Ptr::from_bits(title.to_bits() + ivar_offset(env, slot, off));
        if env.mem.read(p) != want {
            return false;
        }
    }
    ["OptionLayer", "HelpLayer", "LoadingLayer"]
        .into_iter()
        .all(|c| find_node_by_class(env, scene, c, 0) == nil)
}

fn rebuild_title(env: &mut Environment, target: Size) {
    log!("[重排] 标题空闲,按新画布比例重建标题场景");
    purge_panels(env);
    switch_logical_screen(env, target);
    let scene = singleton(env, "MainMenuScene", "scene");
    replace_scene(env, scene);
}

fn replace_scene(env: &mut Environment, scene: id) {
    let d = director(env);
    let s = sel(env, "replaceScene:");
    let _: () = msg_send(env, (d, s, scene));
}

fn gl_view(env: &mut Environment) -> id {
    let d = director(env);
    let s = sel(env, "openGLView");
    msg_send(env, (d, s))
}

fn leave_village(env: &mut Environment) {
    // 先存档并确认两份存档都真的写进去了;没写成就什么都不拆,继续补边。
    let before = crate::mole_savebak::main_save_mtimes(env);
    let gd = singleton(env, "GameData", "sharedInstance");
    for name in ["saveUserInfoData", "saveMapData"] {
        send(env, gd, name);
    }
    let after = crate::mole_savebak::main_save_mtimes(env);
    if (0..2).any(|i| after[i].is_none() || after[i] == before[i]) {
        log!("[重排] 存档没有写盘,这次不重排,继续补边");
        NEXT_CHECK.with(|c| c.set(Some(Instant::now() + Duration::from_secs(10))));
        return;
    }
    log!("[重排] 村庄空闲且已存档,先拆旧村庄");
    teardown_village(env);
    purge_panels(env);
    // 原版拆完也马上换场景(0x253468 换成加载画面)。旧场景要到下一帧才释放,逻辑屏等那之后再改,旧图层始终见不到新尺寸。
    let blank = singleton(env, "CCScene", "node");
    replace_scene(env, blank);
    STAGE.with(|c| c.set(Some(Stage::SwapOut)));
}

fn enter_village(env: &mut Environment) {
    let d = director(env);
    if read_id_at(env, d.to_bits() + ivar_offset(env, 0xb06cf0, 60)) != nil {
        return;
    }
    // 这一两帧里又折回去了就不用改尺寸,但村庄已经拆了,照样要进。
    if let Some(target) = env.window.as_ref().and_then(|w| w.reflow_target()) {
        switch_logical_screen(env, target);
    }
    reload_shared_frames(env);
    // 与标题「点击进入」同一条路(0xb4c64 / 0xb4cb2):加载层目标 4 → setCurSceneId:1、loadFromLocal、startGame。
    let ll = singleton(env, "LoadingLayer", "sharedInstance");
    let s = sel(env, "showWithTarget:");
    let _: () = msg_send(env, (ll, s, 4i32));
    let view = gl_view(env);
    let hud = env.objc.get_known_class("MBProgressHUD", &mut env.mem);
    let s = sel(env, "showHUDAddedTo:animated:");
    let _: id = msg_send(env, (hud, s, view, false));
    STAGE.with(|c| c.set(Some(Stage::Enter(Instant::now()))));
}

fn watch_enter(env: &mut Environment, since: Instant) {
    let waited = since.elapsed();
    if main_village_layer(env) != nil {
        log!("[重排] 已重新进村,用时 {:.1} 秒", waited.as_secs_f32());
        STAGE.with(|c| c.set(None));
        return;
    }
    let d = director(env);
    let paused: ConstPtr<u8> = Ptr::from_bits(d.to_bits() + ivar_offset(env, 0xb06d18, 48));
    // nextScene_ 非空 = 村庄已经装好,只差下一帧换场景(装载刚好拖过 8 秒,或装载时锁屏、切走又回来)。这时再调 startGame 会走到
    // 0x192c8 的 popScene,把唯一的场景弹掉,画面从此定死。
    let next = read_id_at(env, d.to_bits() + ivar_offset(env, 0xb06cf0, 60));
    if next != nil || env.mem.read(paused) != 0 || waited < Duration::from_secs(8) {
        return;
    }
    log!("[重排] 加载层 8 秒没有进村,直接补调进村");
    // 加载层自己的 update: 可能还没跑过(刚打开就切了后台),先停掉,免得它随后再进一次村。
    let loading = singleton(env, "LoadingLayer", "sharedInstance");
    send(env, loading, "unscheduleAllSelectors");
    STAGE.with(|c| c.set(None));
    let sm = singleton(env, "SceneMannager", "sharedManager");
    let s = sel(env, "setCurSceneId:");
    let _: () = msg_send(env, (sm, s, 1i32));
    let gd = singleton(env, "GameData", "sharedInstance");
    send(env, gd, "loadFromLocal");
    let gm = singleton(env, "GameManager", "sharedManager");
    send(env, gm, "startGame");
    let view = gl_view(env);
    let hud = env.objc.get_known_class("MBProgressHUD", &mut env.mem);
    let s = sel(env, "hideHUDForView:animated:");
    let _: bool = msg_send(env, (hud, s, view, false));
}

fn send(env: &mut Environment, obj: id, name: &str) {
    if obj != nil {
        let s = sel(env, name);
        let _: () = msg_send(env, (obj, s));
    }
}

fn send_flag(env: &mut Environment, obj: id, name: &str, v: bool) {
    if obj != nil {
        let s = sel(env, name);
        let _: () = msg_send(env, (obj, s, v));
    }
}

/// 类方法,无返回值。
fn send_class(env: &mut Environment, class: &str, name: &str) {
    let cls = env.objc.get_known_class(class, &mut env.mem);
    send(env, cls, name);
}

/// 照 -[LoadingHoliday updateLoading:]@0x252c38 第 4 步(0x252ebe..0x25341a)离开主村时的清理,次序不变。
/// 不能省的两处:先清调度器再 purge 任务单例(它们 init 时挂了每帧更新,purge 本身不撤,还直接存着旧图层指针);
/// CCActionManager 清空后必须 purge,让它重建时重新挂上自己的更新。
fn teardown_village(env: &mut Environment) {
    // GameManager 要整个换掉,而它的 dealloc 不撤网络层里的弱委托(商店「菜单」0x3b1ac0 也先置空)。
    let nm = singleton(env, "NetworkManager", "sharedInstance");
    let s = sel(env, "setDelegateGameData:");
    let _: () = msg_send(env, (nm, s, nil));
    let cec = singleton(env, "CommonEffectController", "sharedManager");
    send_flag(env, cec, "setFirstBGMPlayFinished:", false);
    let wm = singleton(env, "WrapperManager", "sharedManager");
    send_flag(env, wm, "setResponeOneItem:", false);
    let gd = singleton(env, "GameData", "sharedInstance");
    send(env, gd, "removeAllObjectFromDiscountArr");

    // -[NewBaseLoading freeCommonResources]@0x241d8c
    let am = singleton(env, "ActorManager", "Instance");
    send(env, am, "resetAll");
    let om = singleton(env, "ObjectManager", "sharedManager");
    send(env, om, "removeAllObjects");
    let os = singleton(env, "ObjSelector", "instance");
    send(env, os, "unselect");
    send_flag(env, os, "removeFromParentAndCleanup:", true);

    let sched = singleton(env, "CCScheduler", "sharedScheduler");
    send(env, sched, "unscheduleAllSelectors");
    let gm = singleton(env, "GameManager", "sharedManager");
    send(env, gm, "unloadMap");
    let actions = singleton(env, "CCActionManager", "sharedManager");
    send(env, actions, "removeAllActions");
    send_class(env, "CCActionManager", "purgeSharedManager");
    let map = singleton(env, "Map", "instance");
    send_flag(env, map, "removeFromParentAndCleanup:", true);
    let porter = singleton(env, "Porter", "instance");
    send_flag(env, porter, "removeFromParentAndCleanup:", true);
    send_class(env, "Porter", "purgeSharedInstance");
    let unzoom = singleton(env, "UnZoomLayer", "sharedInstance");
    send_flag(env, unzoom, "removeFromParentAndCleanup:", true);
    send_flag(env, gm, "removeFromParentAndCleanup:", true);
    let payback = singleton(env, "PaybackObjectsTableLayer", "sharedInstance");
    send_flag(env, payback, "removeFromParentAndCleanup:", true);
    send_class(env, "PaybackObjectsTableLayer", "purgeSharedInstance");
    send(env, gm, "destory");
    send_class(env, "Map", "purgeInstance");
    send_class(env, "UnZoomLayer", "purgeSharedInstance");
    send_class(env, "EditMenuLayer", "purgeEditMenuLayer");
    for c in [
        "Story", "Quest", "TimeStory", "TimeQuest", "VipQuest", "VipStory", "DailyQuest",
        "WiltWarning",
    ] {
        send_class(env, c, "purgeShareInstance");
    }
    let scene = read_id_at(env, INGAME_SCENE);
    send_flag(env, scene, "removeAllChildrenWithCleanup:", true);
    send_class(env, "InGameScene", "purgeSharedInstance");
    send_class(env, "GameManager", "purgeSharedManager");
    for (c, made) in [("DiscountInfoLayer", "hasBeenCreated"), ("TMEffectLayer", "hasBeenCreate")] {
        let cls = env.objc.get_known_class(c, &mut env.mem);
        let s = sel(env, made);
        let made: u8 = msg_send(env, (cls, s));
        if made != 0 {
            let layer = singleton(env, c, "sharedInstance");
            send_flag(env, layer, "removeFromParentAndCleanup:", true);
            send_class(env, c, "purgeSharedInstance");
        }
    }
    send_class(env, "ActionLevelLayer", "purgeSharedInstance");
    send_class(env, "DailySignLayer", "purgeSharedInstance");
    let touches = singleton(env, "CCTouchDispatcher", "sharedDispatcher");
    send(env, touches, "removeAllDelegates");
    let anims = singleton(env, "AnimManager", "sharedManager");
    send(env, anims, "resetAll");
    send_class(env, "AnimManager", "purgeSharedManager");

    // 清调度器时一并清掉的常驻定时器:前两个原版自己重挂(0x2533bc / 0x2533fe),在线时长原版离村后会丢,补上。
    let schedule = sel(env, "scheduleSelector:forTarget:interval:paused:");
    let timer = singleton(env, "NewSceneTimer", "sharedInstance");
    for (what, target, every) in [("checkTimeOut", nm, 0.5f32), ("timeCounterAdded", timer, 1.0)] {
        let what = sel(env, what);
        let _: () = msg_send(env, (sched, schedule, what, target, every, false));
    }
    let online = singleton(env, "OnlineTimeManager", "sharedManager");
    send_flag(env, online, "startOrPauseCaculateLoginTime:", true);
}

/// 在 init 里按当时屏宽定位、又不随村庄场景一起清掉的常驻层(64 个节点单例逐个核过)。清理方法都是「release 全局指针并置空」,
/// 没建过时是对 nil 发消息;下次打开按新宽度重建。只许发 purge,不许取 sharedInstance:-[FriendsVillageLayer init]
/// 会 setGameMode:0。AutoPopZhongXinLayer / ShowAdwallBoardLayer 不清:本来就被去广告拦着不显示,它们的 dealloc 会把
/// 折扣面板共用的 discountiPad.plist 图集卸掉。
fn purge_panels(env: &mut Environment) {
    for c in [
        "CropInfoView", "FlowerCropViewLayer", "FruitCropViewLayer", "GoodsViewLayer",
        "RestaurantView", "ShopItemsLayer", "VIPLayer", "ExchangeCenterLayer", "BuildingView",
        "GiftViewLayer", "InviteFriendsLayer", "FriendsVillageLayer",
    ] {
        send_class(env, c, "purgeSharedInstance");
    }
    for c in ["OnTouchPopZhongXinLayer", "ReceiveGiftLayer", "ShowFreeShellsLayer"] {
        send_class(env, c, "purgeShareInstance");
    }
    send_class(env, "LoadingLayer", "purgeLoadingLayer");
    // 好友、留言列表是挂在 openGLView 上的系统控件,不随场景走;照原版回家时(0x108c92)拆掉。没建过就不碰。
    let lists = read_id_at(env, FRIEND_LISTS);
    send(env, lists, "destroyAllViews");
}

/// 上面这些层和仓库层析构时都会 -[CCSpriteFrameCache removeUnusedSpriteFrames],把当时没人引用的公共帧一起清掉;而公共图集
/// 只在启动(0x12e228)和从岛上回村(0x2542fc)时加载。不补的话村庄地面(25 块里 23 块)、按钮、商店图标会变成占位图。
/// 照回村那一份(0x254a00..0x254f1a)原样补,次序和像素格式不变;snowiPhone-hd.plist 包里本来就没有,略去。
/// 回村那一份里的 loadMainVillageAsprite(0x254c10)不用补:主村动作包只在上岛时才卸(-[LoadingHoliday updateLoading:]@0x253b96
/// removeMainVillageAsprite),这里没有卸过;动作包的帧被清掉也会在画的时候自己补建(-[ASprite PaintModule:…]@0x20cbf4)。
fn reload_shared_frames(env: &mut Environment) {
    let frames = singleton(env, "CCSpriteFrameCache", "sharedSpriteFrameCache");
    let res = singleton(env, "ResourceManager", "sharedManager");
    let texture = env.objc.get_known_class("CCTexture2D", &mut env.mem);
    let format = sel(env, "setDefaultAlphaPixelFormat:");
    let by_file = "addSpriteFramesWithFile:";
    let by_key = "loadSpriteFramesWithKey:";
    load_all(env, res, "loadCommonFramesWithKey:", &["commonui"]);
    load_all(
        env,
        frames,
        by_file,
        &[
            "ShareUIAddtion.plist",
            "ShareUIAddtion71.plist",
            "scenesShareStore1iPad.plist",
            "scenesShareStore2iPad.plist",
            "store1iPad.plist",
        ],
    );
    load_all(env, res, by_key, &["buttons", "buttons_local"]);
    load_all(env, frames, by_file, &["BackgroundTextureiPad.plist"]);
    load_all(env, res, by_key, &["cropsui", "questui"]);
    // 这两张按 RGBA8888(1)载入,完了改回默认的 RGBA4444(7)。
    let _: () = msg_send(env, (texture, format, 1u32));
    load_all(env, frames, by_file, &["uncompressPiciPad.plist", "uncompressUIiPhone-hd.plist"]);
    let _: () = msg_send(env, (texture, format, 7u32));
    load_all(env, frames, by_file, &["couponsiPad.plist", "scenesRoadItemsiPad.plist"]);
    // 动作帧也是按名现取的(0x1a12f0)。
    let anims = singleton(env, "AnimationManager", "sharedManager");
    send(env, anims, "loadAnimation");
}

fn load_all(env: &mut Environment, obj: id, name: &str, items: &[&'static str]) {
    let s = sel(env, name);
    for &item in items {
        let item = get_static_str(env, item);
        let _: () = msg_send(env, (obj, s, item));
    }
}

fn switch_logical_screen(env: &mut Environment, target: Size) {
    let was_wide = crate::window::is_widescreen();
    // 里面会重算起拖阈值,安卓要进 Java 取 DPI:必须切回主栈(v1.0.1 闪退就是在协程栈上进 Java)。
    env.on_parent_stack_in_coroutine(move |window, _| window.set_logical_screen_for_reflow(target));
    let view = gl_view(env);
    let s = sel(env, "superview");
    let window: id = msg_send(env, (view, s));
    // 竖屏坐标(短, 长),与 applicationDidFinishLaunching 建窗时一样;EAGLView 已带 90 度变换,setFrame: 会反算成横的。
    let frame = CGRect {
        origin: CGPoint { x: 0.0, y: 0.0 },
        size: CGSize { width: target.0 as f32, height: target.1 as f32 },
    };
    let s = sel(env, "setFrame:");
    for v in [window, view] {
        if v != nil {
            let _: () = msg_send(env, (v, s, frame));
        }
    }
    // cocos2d 自带通路:重建帧缓冲 → reshapeProjection: 刷新 winSize → 立刻画一帧。
    send(env, view, "layoutSubviews");
    if was_wide != crate::window::is_widescreen() {
        forget_split_backgrounds(env);
    }
}

/// 4:3 与宽屏各用一套整屏底图(fs.rs 按当前逻辑屏把 X.png 换成 X_wide.png),纹理缓存却只认文件名:
/// 跨过这条界线时按名丢掉旧版本。正在用的精灵自己持有纹理,不受影响。
fn forget_split_backgrounds(env: &mut Environment) {
    const NAMES: [&str; 17] = [
        "fishbgiPad", "levelupbkgiPhone", "logoiPad", "minigame4_backiPad", "minigamebg_3iPad",
        "new_feature_background", "plow_backgroundiPad", "questionnaire_bg", "story1iPhone",
        "story2iPhone", "story3iPhone", "story4iPhone", "story5iPhone", "story6iPhone",
        "story7iPhone", "story8iPhone", "story9iPhone",
    ];
    let cache = singleton(env, "CCTextureCache", "sharedTextureCache");
    if cache == nil {
        return;
    }
    let textures = read_id_at(env, cache.to_bits() + ivar_offset(env, 0xb071c4, 4));
    if textures == nil {
        return;
    }
    let s = sel(env, "allKeys");
    let keys: id = msg_send(env, (textures, s));
    let (count, at) = (sel(env, "count"), sel(env, "objectAtIndex:"));
    let remove = sel(env, "removeTextureForKey:");
    let n: u32 = msg_send(env, (keys, count));
    for i in 0..n {
        let key: id = msg_send(env, (keys, at, i));
        let path = to_rust_string(env, key).into_owned();
        let name = path.rsplit('/').next().unwrap_or("").trim_end_matches(".png");
        if NAMES.contains(&name.trim_end_matches("-hd")) {
            let _: () = msg_send(env, (cache, remove, key));
        }
    }
}
