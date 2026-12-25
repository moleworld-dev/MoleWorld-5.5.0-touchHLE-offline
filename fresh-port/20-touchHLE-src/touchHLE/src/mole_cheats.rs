/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! MoleWorld offline port: toggle-style cheats (the "write config + hook getter"
//! features of the user's tweak), implemented by intercepting specific game
//! ObjC messages in `objc::messages`.
//!
//! The debug menu (`mole_menu`) flips these flags; `intercept` is called at the
//! top of `objc_msgSend_inner` for every message when at least one flag is on.
//! It either fully handles the call (returns `true` — the caller then returns
//! without dispatching) or modifies an argument register in place and returns
//! `false` (the real method then runs with the tweaked argument).

use crate::frameworks::core_graphics::cg_geometry::{CGPoint, CGRect, CGSize};
use crate::mem::{ConstPtr, MutPtr, Ptr};
use crate::objc::{autorelease, id, msg_send, nil, release, retain, SEL};
use crate::Environment;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

const O: Ordering = Ordering::Relaxed;

/// [扫描修 2026-09-15] F10-6 同一日志点:首次用 log!(证明钩子生效,保留无头测试依赖的关键字),之后降为 log_dbg!。
/// `$flag` 是该日志点专属的 static AtomicBool。
macro_rules! log_first_then_dbg {
    ($flag:expr, $($arg:tt)+) => {
        if !$flag.swap(true, O) {
            log!($($arg)+);
        } else {
            log_dbg!($($arg)+);
        }
    };
}

/// 强制 VIP 的等级上限。游戏真实上限是 VIP10,但本移植按用户要求封顶 **VIP4**
/// (调试菜单「VIP等级」在 1..=VIP_LEVEL_MAX 循环,getVipInfoDataWithLevel: 也 clamp 到此)。
/// [扫描修 2026-09-15] F5-10/F1-9 纠偏记录:-[GameData loadVipUserInfoData] 只读本地 250_1.dat 的前 4 行
///   (0x7416e cmp r5,#4,第 5/6 行是死数据),与这里封顶 4 一致。property.dat 的 vip_only 字段无效
///   (parseObjectData@0x6efa0 写进 anonym_ 且 <1000 当场清零),250_2 是死表(revokeItems 无任何调用者);
///   真正的 VIP 限购只有 vip_level(主村 14286-14290/14529/相框 90000-90004,岛 32043-32047/32049/32050/32064/32066),
///   强制 VIP 已覆盖,别再拿 vip_only/250_2 当隐藏机制排查。
const VIP_LEVEL_MAX: i32 = 4;

/// [扫描修 2026-09-15] F11-10 在线模式(--allow-network-access)标志。intercept 收到首条消息起置位。
/// 菜单(is_on/toggle/island_arm_entry)没有 env,据此如实反映"在线时离线岛总闸被强制关闭"——以前菜单显示可切,
/// 下一条消息就被 intercept 复位,玩家看不出开关其实无效。
static ONLINE_MODE: AtomicBool = AtomicBool::new(false);
/// [扫描修 2026-09-15] 集成:mole_dev::startup 只调一次(见 intercept)。
static DEV_STARTUP_DONE: AtomicBool = AtomicBool::new(false);
/// [扫描修 2026-09-15] F10-6 去广告/地图上传各日志点的"已打过一次 log!"标志。
// [2026-09-16] B-05 删掉 LOG1_AD_MOLECART:它只服务 getMoleCartAdImageFromServer 诊断臂,那一臂在原版不可达,已一并删除。
//   (用普通注释而非 ///,免得这句挂成下一行 LOG1_AD_PROMPT 的文档注释。)
static LOG1_AD_PROMPT: AtomicBool = AtomicBool::new(false);
static LOG1_AD_MOREGAME: AtomicBool = AtomicBool::new(false);
static LOG1_AD_ZHONGXIN: AtomicBool = AtomicBool::new(false);
static LOG1_MAP_UPLOAD: AtomicBool = AtomicBool::new(false);
/// [2026-09-16] F1-01 岛上 showWithTarget:selector: 非法哨兵 target 被吞掉的首次 log! 标志
/// (每次点击都可能命中,首次 log! 证明钩子生效,之后降为 log_dbg!)。
// [同步 iOS 2026-09-24] 原来同一处还有 F1-02 mapExtend 取景覆盖的 LOG1_MAPEXTEND_VIEW,取景覆盖臂已换成 iOS 的
//   区键安全网 + 对账(见 fix_mapextend_on),它随之删除。(用普通注释,免得挂成下一行的文档注释。)
static LOG1_ISLAND_BAD_TARGET: AtomicBool = AtomicBool::new(false);
/// [扫描修 2026-09-15] F12-10 「左左右右」操作提示本进程是否已弹过(只弹一次)。
static WASHROOM_HINT_SHOWN: AtomicBool = AtomicBool::new(false);

static FREE_SHOP: AtomicBool = AtomicBool::new(false);
static KILL_ANTICHEAT: AtomicBool = AtomicBool::new(false);
static FORCE_VIP: AtomicBool = AtomicBool::new(false);
/// 1 = off (no multiplier). Toggled to 10 by the menu.
static GOLD_MULT: AtomicI32 = AtomicI32::new(1);
static XP_MULT: AtomicI32 = AtomicI32::new(1);
static INSTANT_CROP: AtomicBool = AtomicBool::new(false);
static NO_WITHER: AtomicBool = AtomicBool::new(false);
static NO_COOLDOWN: AtomicBool = AtomicBool::new(false);
static INSTANT_BUILD: AtomicBool = AtomicBool::new(false);
/// 主村工人/空闲工人 getter 只在人力门与抬头显示调用点返回 99(MAXFAC_GATE_LRS,K13),收菜建造不卡人力;房间不再拦。
/// [2026-09-16] G-07 只管主村 UserInfoData,岛上不做(见 intercept 里的说明)。
/// [2026-09-25 第五轮遗留 WK99] 旧版(K13 前)写进 userinfo.dat 的 99 由开发工具「重算工人/房间」(mole_dev::recalc_workers)还原。
static MAX_FACILITY: AtomicBool = AtomicBool::new(false);
/// 收菜结算建筑加成倍率 getter 恒返回 1000(=10倍经验/金币,走原生管线无溢出)。
static HARVEST_MULT: AtomicBool = AtomicBool::new(false);
/// 任务/催熟所需贝壳数 → 0(秒完成免费)。
/// [2026-09-16] G-07 覆盖主线/限时/黄金岛/日常/VIP 任务(Quest/TimeQuest/NewSceneQuest/DailyQuest/VipQuest)。
static FREE_QUEST: AtomicBool = AtomicBool::new(false);
/// 海底寻宝必中稀有:generateRandomRewardId 恒返回最稀档 id(roll6-10 档 = 31169)。
static SEABED_BEST: AtomicBool = AtomicBool::new(false);
/// 小游戏奖励满。
/// [2026-09-16] A2-03+G-04 改成在 -[MiniGameManager enterAchivement:] 结算读 gainCoin/gainXP 时放大 10 倍(封顶 99999),
/// 对所有经这个结算点入账的小游戏生效;原来钩的 getRewardCoin:/getRewardXp: 已删。
static MINIGAME_REWARD: AtomicBool = AtomicBool::new(false);
/// VIP level reported while force_vip is on (cycled 1..=VIP_LEVEL_MAX by the menu).
static VIP_LEVEL: AtomicI32 = AtomicI32::new(VIP_LEVEL_MAX);
/// Forced player level (0 = off; cycled 0/10/.../100 by the menu). Overrides the
/// curLevel getter, mirroring how FORCE_VIP overrides vipLevel.
static FORCE_LEVEL: AtomicI32 = AtomicI32::new(0);
/// [2026-10-03 第六波] 强制 VIP 时 vipLevelWithNewType 返回的等级串(调用方取 intValue),下标 = VIP 等级 − 1。
/// get_static_str 按内容入池,预热(forcevip_prewarm)与取用必须是同一组字面量,所以集中在这里。
const FORCE_VIP_STRS: [&str; 4] = ["1", "2", "3", "4"];

/// [2026-10-03 第六波] 强制 VIP 等级串预热:get_static_str 首次会在宿主侧 alloc 一个 _touchHLE_NSString_Static,
/// 而 vipLevelWithNewType 可能在 CCScheduler 帧栈上被调到(例如商店列表惯性滚动时刷新格子的 VIP 锁、HUD 刷新),
/// 那里不能发宿主消息。由菜单在打开「强制VIP」或切换 VIP 等级的触摸上下文里调一次,之后 intercept 里只查池子。
/// 四个等级一起预热,切换等级时不必再分配。开关关着时不做事。
pub fn forcevip_prewarm(env: &mut Environment) {
    if FORCE_VIP.load(O) {
        for s in FORCE_VIP_STRS {
            let _ = crate::frameworks::foundation::ns_string::get_static_str(env, s);
        }
    }
}

/// All shop / collection items reported as unlocked.
static ALL_UNLOCK: AtomicBool = AtomicBool::new(false);
/// [2026-09-25 第五轮遗留 B] 全解锁放开主村 VIP 锁 15 时 vipLevelWithNewType 在 LR 0x7d95d 返回的伪值串(调用方取 intValue,
/// 大于任何物品的 vip_level)。get_static_str 按内容入池,预热与取用必须是同一个字面量,所以集中在这里。
const ALLUNLOCK_VIP_STR: &str = "99";

/// [2026-09-25 第五轮遗留 B] 全解锁 VIP 门槛伪值串预热:get_static_str 首次会在宿主侧 alloc 一个 _touchHLE_NSString_Static
/// (ns_string.rs get_static_str),而锁函数可能在列表惯性滚动的 CCScheduler 帧栈上被调到,那里不能发宿主消息。
/// 由菜单在打开开关的触摸上下文里调一次(本开关目前只能从菜单打开),之后 intercept 里同一字面量只查池子。
pub fn allunlock_prewarm(env: &mut Environment) {
    if ALL_UNLOCK.load(O) {
        let _ = crate::frameworks::foundation::ns_string::get_static_str(env, ALLUNLOCK_VIP_STR);
    }
}
/// 成就面板全亮:只让 -[AchievementItems unlocked:] 返回 YES(纯显示)。
/// [2026-09-16] G-05 不再拦 checkInAlreadyUnlockList:,真实成就判定、记录与发奖照常进行。
static ALL_ACHIEVE: AtomicBool = AtomicBool::new(false);
/// Tripped when a save field that should be an NSDictionary
/// (UserInfoData.achieveUnlock / attributeValue, or mapData) decoded as an
/// NSMutableArray — the signature of a save corrupted by the old archiver
/// pointer-reuse dedup bug (now fixed in `ns_keyed_archiver.rs`). Set by
/// `note_dict_as_array_corruption()`, called from the foundation layer
/// (ns_array.rs dictionary-message shims, ns_dictionary.rs initWithDictionary:
/// emptying). When set, the harvest achievement re-trigger is suppressed (see
/// `checkInAlreadyUnlockList:`) so already-corrupted saves don't OOM-crash on
/// mass harvest. Healthy saves never trip it, so real achievement logic runs.
static SAVE_HAS_DICT_AS_ARRAY: AtomicBool = AtomicBool::new(false);

/// Called by the Foundation layer when a dictionary-typed value turns out to be
/// an NSMutableArray (corrupted save). Idempotent; logs once.
pub fn note_dict_as_array_corruption() {
    if !SAVE_HAS_DICT_AS_ARRAY.swap(true, O) {
        log!("[MOLECHEAT] 侦测到坏档:本应是字典的字段被还原为数组,启用成就重复触发抑制以防批量收菜 OOM 崩溃(治本在 NSKeyedArchiver,旧坏档下次保存即自愈)");
    }
}
/// Magic-password bypass. Read by the MagicNumberView hook in `objc::messages`
/// (class-gated there, not via `any_enabled()`), so it stays out of that fast
/// path — it never needs to intercept ordinary messages.
static MAGIC_BYPASS: AtomicBool = AtomicBool::new(false);
/// Golden Island (加勒比寻宝 Caribbean) offline fix: locally synthesize the
/// server-only CaribbeanDiscoveringData + dismiss the modal LoadingLayer that
/// otherwise freezes the activity offline. Read by the SHELLHOOK in
/// `objc::messages` (class-gated, not via `any_enabled()`). Defaults ON because
/// it's a repair for a dead server feature (the hooks only touch Caribbean
/// methods), so opening Golden Island in-game just works without toggling.
static FIX_GOLDEN_ISLAND: AtomicBool = AtomicBool::new(true);
/// Golden Island "sail straight to the finish" (curIsland=5, distanceToNext=0).
static GOLDEN_WIN: AtomicBool = AtomicBool::new(false);
/// Set when GOLDEN_WIN flips so `build_caribbean_data` re-applies the fields
/// once — WITHOUT clobbering the player's in-progress sailing on every read.
static CARIBBEAN_DIRTY: AtomicBool = AtomicBool::new(false);

/// 离线**黄金岛(NewScene 可建筑岛,scene id 10)**总开关。注意:这跟上面那个
/// `FIX_GOLDEN_ISLAND`(Caribbean 加勒比寻宝活动)是**两个不同功能**,别混。
/// 用户描述的"小岛/飞机过场/单独可建筑场景"= 本 NewScene 岛。
/// ✅ 一期 ABI 验证桩 `probe_island_abi` 已实测通过(2026-06-03):构造 TMMapDataShop,
/// setObjectId:(int)/setBaseTile:(CGPoint)/setBeginTime:(double) 全部正确落字段,
/// ivar 与 getter(含 CGPoint sret 返回)双向回读 objectId=30101 baseTile=(22,42),
/// 零崩溃。→ mapData 注入(方案A 手工构造 NSMutableDictionary)的 ABI 已确认可行。
/// ★默认 ON(用户要求:不用每次开关,点村里的飞机/岛屿热点即可进岛)。岛上各 hook 仅在
/// 岛专属选择器(enterNewIslands/updateLoading/HolidayVillageLayer 等)上动作,主村期间几乎
/// 全部空过(网络门只在 ISLAND_ENTER_WINDOW>0||ON_ISLAND 时强制,主村两者皆假);看门狗也
/// 改为只在岛上生效。代价仅是 intercept 走全量消息(与开任意作弊时同档,可接受)。
/// ★★2026-06-22 修回 new(true)(曾被搞服务器时误改成 new(false)→离线点飞机进岛卡死:飞机路径
/// 不像作弊菜单 enter_island 会先 island_arm_entry() 置 true,ENABLE=false 时所有岛 hook[网络门/
/// 解活锁/SUCC 调度]全不跑→撞死掉的离线网络→卡死)。在线模式(--allow-network-access)由 intercept
/// 开头强制 store(false),不干扰私服/在线工作;离线(默认)保持 ON,飞机/作弊菜单两条路径等价可进。
static ENABLE_NEWSCENE_ISLAND: AtomicBool = AtomicBool::new(true);

/// 进岛网络门强制窗口(剩余帧数;>0 时把 NetworkManager isConnected/state/isReachable
/// 强制成"在线",**只覆盖进岛加载序列**,不污染主村离线行为)。每帧 drawScene 递减。
/// gate#1 触发时设为约 20 秒(1200 帧),足够走完飞机过场 + LoadingHoliday 全部状态。
static ISLAND_ENTER_WINDOW: AtomicI32 = AtomicI32::new(0);

/// 问题2-A:玩家当前是否在黄金岛上。★事件驱动(loadNewScene 置 true / gobackMainVillage
/// 置 false),绝不在 drawScene 每帧 msg_send 探测——那会在帧定时器栈同步跑 guest=进岛卡死。
/// 网络门在"进岛窗口内 或 在岛上"都强制在线 → 岛上周期/触摸网络检查不再弹断网框踢人,
/// 且触摸时 state==6 走正常 processTouch(否则触摸被网络检查分支吞掉)。
static ON_ISLAND: AtomicBool = AtomicBool::new(false);
/// [审计修] 进岛链确实走到了 gate#1(-[GameManager updateGameDateForEnterNewSceneWithTarget:andCallback:])。
/// 菜单一键进岛据此确认真 enterNewIslands 没有被前置门静默拒绝(以前不查,日志照报成功)。
static ISLAND_GATE1_HIT: AtomicBool = AtomicBool::new(false);
/// [审计修] 岛存档"脏"标志:岛上发生了需要持久化的变化(经营态/增删建筑/任务剧情/经济/碎片)。
/// 由 moleIslandTick(每秒一次,运行循环 perform 相位)节流落盘。以前只在离岛时写,崩溃/关窗=整局丢。
static ISLAND_DIRTY: AtomicBool = AtomicBool::new(false);
/// moleIslandTick 定时器是否在跑(防重复排程)。
static ISLAND_TICK_RUNNING: AtomicBool = AtomicBool::new(false);
/// [2026-09-16 黄金岛审查修 I5-01] 岛农场任务 4「雇一只摩尔」的完成信号本次进岛是否已补发(一次性)。
/// 进岛(loadNewScene:10)时清零,补发成功后置位,避免每拍重发。
static ISLAND_QUEST4_SENT: AtomicBool = AtomicBool::new(false);
/// [2026-12-13] 进岛后要清一次建造商店单例(见 island_purge_village_store)。loadNewScene:10 置位,岛节拍里消费。
static ISLAND_STORE_PURGE_PENDING: AtomicBool = AtomicBool::new(false);
/// [审计修] 岛存档正在落盘(island_flush 内部会调 saveUserinfoToLocal 等,别让它们反过来置脏形成 1.5s 循环)。
static ISLAND_FLUSHING: AtomicBool = AtomicBool::new(false);
/// [审计修] 进岛加载中:[LoadingManager enterLoadingWithDelegate:nextSceneId:10] 起,到 [SceneMannager loadNewScene:10] 止。
/// 以前网络门/加载活锁解除/默认岛注入全挂在 1200 帧窗口上,加载一慢窗口先耗尽就永久卡在加载画面。
static ISLAND_LOADING: AtomicBool = AtomicBool::new(false);
/// [2026-10-03] 进岛 state1 的布局注入(build_default_island_mapdata)待运行循环受理。getAllObjectsListFromServerWithStartId: 臂
/// 跑在 -[LoadingHoliday updateLoading:] 的 CCScheduler 帧栈上,以前就地整套注入(读 8 份岛侧档、建 TMMapData、改 gameMode、
/// 增删任务对象,几十条宿主消息,MOLE_FRAMECHECK 实测);现在帧里只置这个标志,由 island_inject_poll 在本轮运行循环末尾注入。
/// 原版这一步本来就是发包后等回包(异步),state2(下一次 updateLoading:)才判 mapData.count,时机与原版一致。
static ISLAND_INJECT_PENDING: AtomicBool = AtomicBool::new(false);
/// [审计修] 离岛过渡中:startNewSceneFrom:10 toScene:1 起,到 SceneMannager.curSceneId_ 回到 1 止。
static ISLAND_EXITING: AtomicBool = AtomicBool::new(false);
/// SceneMannager 单例指针。drawScene 里只读它 +12 的 curSceneId_ 判定过渡是否完成(绝不在帧栈里发消息)。
static ISLAND_SCENE_MGR: AtomicU32 = AtomicU32::new(0);
/// 离岛过渡超时兜底(drawScene 帧数)。LoadingMainVillage 若卡住 curSceneId_ 会一直停在 2。
static ISLAND_EXIT_FRAMES: AtomicI32 = AtomicI32::new(0);
/// [深扫修 2026-09-11] #7 岛档坏档保护位掩码(ISLAND_FILE_*)。某位置位 = 该岛档的规范路径上是一份【存在但解档为 nil、
/// 且还没能改名隔离成 .corrupt】的文件——置位期间 island_flush 的所有落盘路径(节拍 / 离岛 startNewSceneFrom 出口 /
/// 关窗 AWRA·AWT)都跳过这份文件,绝不拿默认岛/默认进度覆盖玩家唯一的一份数据。
/// 清位时机(想清楚的规则):
///   ① 读档时发现坏档并【改名隔离成功】→ 立即清(数据已安全转移到 .corrupt,原路径上已无可丢的数据;若继续阻塞,
///      本会话在默认岛上的新进度会在退出时白丢,下次启动又是"无档"→ 永远存不下来);
///   ② 之后同一文件【成功解档】(例如玩家手动修好/换回了文件再进岛)→ 清;
///   ③ 落盘前发现原路径上的文件已不存在(玩家手动删了/挪走了)→ 清并恢复落盘。
///   隔离失败时一直保持到进程结束(下次进岛/下次启动会重新判定并重试隔离);不在节拍里反复重试改名,避免失败时
///   每秒在 Documents 里留下空的 .corrupt-* 目标文件。
///   [2026-09-25 第五轮遗留 HOLD] 「有意保留」(原路径上的档完好或未读,只是本会话不该拿默认岛数据覆盖)也借这个掩码
///   拦落盘,但另记在 ISLAND_HOLD_BITS,见该注释;坏档提示/提示名单/岛档快进只认「本掩码 & !ISLAND_HOLD_BITS」。
static ISLAND_LOAD_FAILED: AtomicU32 = AtomicU32::new(0);
/// 各岛档"跳过落盘"日志只打一次(节拍每 1.5s 一次,防刷屏)。兼坏档提示的「首次命中」闩锁(island_save_blocked 坏档分支),
/// 只给「这份文件自己是坏档」用;有意保留与「布局档坏档保护中连带跳过」的日志走 ISLAND_HOLD_LOGGED。
static ISLAND_BLOCK_LOGGED: AtomicU32 = AtomicU32::new(0);
/// [2026-09-25 第五轮遗留 HOLD] ISLAND_LOAD_FAILED 里「有意保留」的那些位(恒为它的子集):原路径上的文件完好或未读、不知好坏,
///   只是本会话不该拿默认岛数据覆盖——布局档缺失/无效回退默认岛时的 island_ships.dat(K1 75035f3)/island_shelltree.dat
///   (8602bea),以及布局档隔离成功后船档随之改名失败(D3)。
///   根因:以前这三处直接把位写进坏档掩码,f1bcd59(K3 I7-07)的坏档提示又按「掩码里全是坏档」设计 → island_save_blocked 首次
///   跳过就挂提示、island_show_block_prompt 按整个掩码列名,完好的船档/贝壳树档被报成「损坏且无法隔离…删掉对应 .dat」,
///   诱导玩家删掉唯一一份好档;岛档快进(island_ff_offline)也被误拒。
///   做法:保留位仍留在 ISLAND_LOAD_FAILED 里(所有既有落盘门按位照旧拦截,失效时只会「多拦」不会「错写」),
///   只在坏档提示、提示名单、岛档快进三个出口过滤掉。
///   读写规则:置位只经 island_hold_file;清位经 island_protect_clear,或在 island_note_load_failure 置坏档位前先摘除
///   (原路径上确是坏档 → 按坏档处理、要提示);其它地方只读。
static ISLAND_HOLD_BITS: AtomicU32 = AtomicU32::new(0);
/// [2026-09-25 第五轮遗留 HOLD] 「本会话保留、跳过落盘」与「布局档坏档保护中连带跳过」两类日志的一次性闩锁,每次进岛
///   (build_default_island_mapdata 开头)清零。低 8 位(ISLAND_FILE_*)给 island_save_blocked 的保留分支,
///   左移 ISLAND_HOLD_LOGGED_MAPGATE 位后给 island_shelltree_flush / save_island_ships 的「布局档坏档保护中连带跳过」,两类各打各的。
///   与 ISLAND_BLOCK_LOGGED 分开:后者同时是坏档提示的「首次命中」闩锁且按进程生效,以前那两行连带跳过日志占掉它的
///   SHIPS/SHELLTREE 位后,同进程里这两份档之后真坏且隔离失败就再也不挂提示。
static ISLAND_HOLD_LOGGED: AtomicU32 = AtomicU32::new(0);
const ISLAND_HOLD_LOGGED_MAPGATE: u32 = 8;
const ISLAND_FILE_MAP: u32 = 1 << 0;
const ISLAND_FILE_USERINFO: u32 = 1 << 1;
const ISLAND_FILE_SHIPS: u32 = 1 << 2;
const ISLAND_FILE_FRAGMENTS: u32 = 1 << 3;
/// [2026-09-24 第四轮骨架] 新增四份岛侧档的坏档保护位,规则与上面四份完全相同(读档走 island_sidecar_load、
///   落盘走 island_sidecar_save)。island_storage.dat=仓库/飞鸟/增强道具,island_cafe.dat=咖啡馆许愿任务三张表,
///   island_shelltree.dat=超级贝壳树成长值与倒计时,island_misc.dat=岛成就累计计数与小游戏前三名。
#[allow(dead_code)]
const ISLAND_FILE_STORAGE: u32 = 1 << 4;
#[allow(dead_code)]
const ISLAND_FILE_CAFE: u32 = 1 << 5;
#[allow(dead_code)]
const ISLAND_FILE_SHELLTREE: u32 = 1 << 6;
#[allow(dead_code)]
const ISLAND_FILE_MISC: u32 = 1 << 7;
thread_local! {
    /// 上次岛存档落盘时刻(节流用)。
    static ISLAND_LAST_FLUSH: Cell<Option<Instant>> = const { Cell::new(None) };
    /// 上一次被受理的 moleIslandTick 时刻(闩锁自愈 + 合并重复节拍链用)。
    static ISLAND_LAST_TICK: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// 岛上 curSceneId 被改成 1/10 以外的值时强制 10,只打一次真实值(防刷屏)。
/// [2026-09-16] B-08 旧标签「[P3 商店空白真因诊断]」已过时:商店空白的真因早已由非脆弱 ivar 偏移写回 guest 修掉,这里只剩一次性状态日志。
static CURSCENE_DIAG_DONE: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// The locally-built CaribbeanDiscoveringData (retained guest object) or nil.
    static CARIBBEAN_DATA: Cell<id> = const { Cell::new(nil) };
    /// 本次进岛是否已注入默认 mapData(每次进岛在 gate#1 reset,避免重复注入)。
    static ISLAND_INJECTED: Cell<bool> = const { Cell::new(false) };
}

// ===== ONLINE MODE statics (boot-login passport bypass; see reference_touchhle_online_mode) =====
/// G3 armed the deferred login synth (set in autoLoginWithUserID: intercept).
static LOGIN_ARMED: AtomicBool = AtomicBool::new(false);
/// Login synth already fired once this launch (latched).
static LOGIN_FIRED: AtomicBool = AtomicBool::new(false);
/// The 米米号 to log in as (= MOLE_MIMI), captured when armed.
static LOGIN_MIMI: AtomicU32 = AtomicU32::new(0);
/// drawScene frame counter for auto-login arming (online mode, no Play tap needed).
static LOGIN_BOOT_FRAMES: AtomicU32 = AtomicU32::new(0);
/// Captured live MainMenuScene instance. CCDirector runningScene is only a CCScene
/// wrapper; the menu layer (which has onButtonChangeIDSelected:) is its child. 0 = unseen.
static MAINMENU_SCENE: AtomicU32 = AtomicU32::new(0);
/// Online login phase-2 one-shot: the login packet has been sent (after the socket connected).
static LOGIN_PKT_SENT: AtomicBool = AtomicBool::new(false);
/// Debug HUD live connection stats, counted in the changeStateTo: hook (state 6 = a packet was
/// written, state 7 = a packet was parsed/received). loss/pending = sent - recv; RTT = the gap
/// between the last state→6 and the next state→7.
static PKTS_SENT: AtomicU32 = AtomicU32::new(0);
static PKTS_RECV: AtomicU32 = AtomicU32::new(0);
static LAST_RTT_MS: AtomicU32 = AtomicU32::new(0);
/// Diagnostic: last logged GameData.remoteMapData.mapdata.count (-99 = never read). Tells us
/// whether the server's 1001 map unarchives to a non-empty dict in THIS unarchiver (#2).
static LAST_MAP_COUNT: AtomicI32 = AtomicI32::new(-99);

/// The HUD must NOT msg_send during the connect window (state 4/6) — doing so starved the run-loop
/// and dropped the cf_stream Open event. STATE_IS_7 (set by the changeStateTo: hook) gates HUD
/// startup to AFTER the connection is up; HUD_TIMER_SET latches a 1s self-rescheduling tick that
/// refreshes the HUD via performSelector:afterDelay: in the run-loop perform phase — never inside
/// the drawScene frame stack — so it can't interfere with packets or the village scene transition.
static STATE_IS_7: AtomicBool = AtomicBool::new(false);
static HUD_TIMER_SET: AtomicBool = AtomicBool::new(false);
/// Village-render workaround. showWithTarget:4 schedules -[LoadingLayer update:] → (performSelector
/// OnMainThread:) loadTarget → case 4 (loadFromLocal + [GameManager startGame]) = build the village.
/// But in touchHLE the LoadingLayer's `update:` re-schedule after a prior loadTarget's
/// unscheduleAllSelectors does NOT re-fire, so the village's loadTarget never runs and we stay on the
/// title. We latch the LoadingLayer pointer at showWithTarget:4 and, if its natural update:/loadTarget
/// hasn't fired within a few frames, drive loadTarget ourselves from the drawScene tick.
static PENDING_LOADTARGET: AtomicU32 = AtomicU32::new(0);
static PENDING_LOADTARGET_FRAMES: AtomicU32 = AtomicU32::new(0);
/// 庄园地图持久化(修法甲)帧计数。进村稳定后(STATE_IS_7)host 周期性 saveMapData+updateInfoToServer
/// 把活图整包(gzip blob)发上来——主庄园持久化唯一上行通道(非 1059 增量,那是黄金岛机制)。
/// 原版自发上传被 saveMapData: 5道闸卡死→map 恒 0B;host 主动调已验证可用的无参 saveMapData 兜上。
static MAP_UPLOAD_FRAMES: AtomicU32 = AtomicU32::new(0);
thread_local! {
    /// MOLE_PASSWORD cleartext (None = unset; server-lenient empty hash).
    static LOGIN_PWD: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    /// Instant of the last state→6 (packet written), for RTT to the next state→7.
    static LAST_SEND_AT: Cell<Option<std::time::Instant>> = const { Cell::new(None) };
}

/// `Some(mimi)` only when online mode is on (`--allow-network-access`) AND `MOLE_MIMI`
/// parses to a u32. Otherwise `None` so every online-login branch is a no-op and the
/// offline single-player path is bit-for-bit unchanged.
fn online_login_mimi(env: &Environment) -> Option<u32> {
    if !env.options.network_access {
        return None;
    }
    let env_mimi = std::env::var("MOLE_MIMI")
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok());
    if account_menu_mode() {
        // [2026-10-05 伪原版登录] 账号菜单模式:启动器指定的号优先,否则用上次在账号菜单登录成功后记住的号;
        // 都没有则 0 —— 不自动登录,停在标题画面等玩家点「切换账号」选号。
        return Some(env_mimi.or_else(|| remembered_account().map(|(u, _)| u)).unwrap_or(0));
    }
    env_mimi
}

/// [2026-10-05 伪原版登录] 账号菜单里登录成功的账号记在用户数据目录(相当于原版存进钥匙串的「记住米米号和密码」),
/// 下次启动直接用它登录。格式两行:米米号、密码。原版钥匙串存的同样是明文密码。
const ONLINE_ACCOUNT_FILE: &str = "mole_online_account.txt";
static REMEMBERED: Mutex<Option<Option<(u32, String)>>> = Mutex::new(None);

fn remembered_account() -> Option<(u32, String)> {
    let mut g = REMEMBERED.lock().unwrap();
    if g.is_none() {
        let path = crate::paths::user_data_base_path().join(ONLINE_ACCOUNT_FILE);
        let v = std::fs::read_to_string(path).ok().and_then(|t| {
            let mut it = t.lines();
            let uid = it.next()?.trim().parse::<u32>().ok().filter(|&u| u != 0)?;
            Some((uid, it.next().unwrap_or("").to_string()))
        });
        *g = Some(v);
    }
    g.clone().flatten()
}

fn remember_account(uid: u32, pwd: &str) {
    if remembered_account().is_some_and(|(u, p)| u == uid && p == pwd) {
        return; // 没变就不重写
    }
    let path = crate::paths::user_data_base_path().join(ONLINE_ACCOUNT_FILE);
    let tmp = path.with_extension("tmp");
    let ok = std::fs::write(&tmp, format!("{uid}\n{pwd}\n")).is_ok() && std::fs::rename(&tmp, &path).is_ok();
    *REMEMBERED.lock().unwrap() = Some(Some((uid, pwd.to_string())));
    log!("[MOLECHEAT] 账号菜单模式:记住账号 米米号={uid}({})", if ok { "已写入" } else { "写入失败,仅本次有效" });
}

/// 武装合成登录(下一帧起由 fire_online_login 两阶段连接并发登录包):记下米米号与密码(启动器的优先,否则记住的),
/// 开庄园持久化补丁(NOP saveMapData 第4道闸),让活图能整包上传。
fn arm_online_login(mimi: u32) {
    if LOGIN_ARMED.swap(true, O) {
        return;
    }
    LOGIN_MIMI.store(mimi, O);
    let boot_pwd = std::env::var("MOLE_PASSWORD")
        .ok()
        .or_else(|| remembered_account().filter(|(u, _)| *u == mimi).map(|(_, p)| p));
    LOGIN_PWD.with(|c| *c.borrow_mut() = boot_pwd);
    MAP_SYNC_PATCH.store(true, O);
    CRACK_PATCHES_DIRTY.store(true, O);
}

/// [2026-10-05 伪原版登录] 淘米账号模块的钥匙串(TMA_SSKeychain,touchHLE 里是假类)在用户数据目录落成一个小文件:
/// 每行「账号\t值」(值里的 \\、\t、\n 转义)。原版登录成功时 setPassword:forService:account: 存
/// 「密码@NickName:昵称@IconIdex:头像」(账号 = 米米号)与设备绑定号(账号 9999),打开账号菜单时
/// passwordForService:account: 取出来静默登录——有了它菜单里才是「你好, 昵称 <米米号>」,修改密码、快速登录才可用。
const KEYCHAIN_FILE: &str = "mole_keychain.txt";
static KEYCHAIN: Mutex<Option<Vec<(String, String)>>> = Mutex::new(None);

fn kc_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\t', "\\t").replace('\n', "\\n")
}

fn kc_unescape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('t') => o.push('\t'),
                Some('n') => o.push('\n'),
                Some(x) => o.push(x),
                None => {}
            }
        } else {
            o.push(c);
        }
    }
    o
}

fn keychain_with<R>(f: impl FnOnce(&mut Vec<(String, String)>) -> R) -> R {
    let mut g = KEYCHAIN.lock().unwrap();
    if g.is_none() {
        let path = crate::paths::user_data_base_path().join(KEYCHAIN_FILE);
        let v = std::fs::read_to_string(path)
            .map(|t| {
                t.lines()
                    .filter_map(|l| l.split_once('\t'))
                    .map(|(a, v)| (kc_unescape(a), kc_unescape(v)))
                    .collect()
            })
            .unwrap_or_default();
        *g = Some(v);
    }
    f(g.as_mut().unwrap())
}

fn keychain_save(items: &[(String, String)]) {
    let path = crate::paths::user_data_base_path().join(KEYCHAIN_FILE);
    let tmp = path.with_extension("tmp");
    let body: String = items
        .iter()
        .map(|(a, v)| format!("{}\t{}\n", kc_escape(a), kc_escape(v)))
        .collect();
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// 游戏服登录用的密码明文:本次登录记下的(账号菜单里输入的 / 记住的)优先,否则启动器的 MOLE_PASSWORD。
fn login_password() -> Option<String> {
    LOGIN_PWD
        .with(|c| c.borrow().clone())
        .or_else(|| std::env::var("MOLE_PASSWORD").ok())
}

// ===== ACCOUNT-MENU MODE: 让 touchHLE 也弹出原版账号管理菜单(切换账号)=====
// 默认在线模式靠 G3 吞掉 autoLoginWithUserID: + 帧180自动合成登录,passport UI 链从不出现。
// MOLE_ACCOUNT_MENU=1 时:不自动合成、不吞 autoLogin,放原版走真 passport 流程(TMALoginViewController/
// TMAccountManagerView);而 touchHLE 的 TMA_ASIHTTPRequest 出站是死桩,故把 app 发的 passport HTTP
// 在 host 侧用 std::net::TcpStream 明文真发到私服 passport shim(已跑通真机),响应异步回灌原版 requestFinish:。
// 全部门控在 account_menu_mode(),默认模式逐字节不变。

/// MOLE_ACCOUNT_MENU 开关(缓存,避免每条消息都查 env)。
fn account_menu_mode() -> bool {
    use std::sync::atomic::AtomicU8;
    static CACHE: AtomicU8 = AtomicU8::new(2); // 2=未初始化, 0=false, 1=true
    let c = CACHE.load(O);
    if c != 2 {
        return c == 1;
    }
    let v = std::env::var_os("MOLE_ACCOUNT_MENU").is_some();
    CACHE.store(u8::from(v), O);
    v
}

/// 一笔在飞的 passport 代理:retain 住的 request/delegate + 后台线程填的响应槽。
struct PassportProxy {
    request: u32,
    delegate: u32,
    /// None=在飞;Some(None)=失败;Some(Some(bytes))=拿到响应体。
    resp: Arc<Mutex<Option<Option<Vec<u8>>>>>,
}
static PASSPORT_PENDING: Mutex<Vec<PassportProxy>> = Mutex::new(Vec::new());
/// 回灌期间原版 [request responseData] 的 hook 从这里取 JSON(request-bits -> body)。
static PASSPORT_RESP: Mutex<Vec<(u32, Vec<u8>)>> = Mutex::new(Vec::new());
/// 最近一次 TMAHttpManager sendRequest: 的命令字(reqID)。touchHLE 模拟原版 ASI 请求构建残缺
/// (postData 丢了 service/extra_data 等字段),故 reqID 从 sendRequest: 参数直取,代理时据此构造 body。
static PENDING_REQID: AtomicU32 = AtomicU32::new(0);
/// [2026-10-05 伪原版登录] 原版淘米请求逐个 -[TMA_ASIFormDataRequest setPostValue:forKey:] 填表单(service、user_id、
/// passwd、extra_data、udid、sign…)。touchHLE 下 postData 拼不完整,所以在这里按请求对象记下每个键值,代理时原样转发:
/// 服务端拿到的就是原版客户端真正发出的字段(玩家在账号菜单里输入的米米号、按原版算好的密码哈希、带请求计数的 extra_data)。
static PASSPORT_FIELDS: Mutex<Vec<(u32, Vec<(String, String)>)>> = Mutex::new(Vec::new());
/// 玩家点了"切换账号"(showAccountManagerViewWithDelegate:)后置真。只代理这之后的 passport;
/// 进村后 app 自动发的 autoLogin(走静默登录分支 onLoginRequestFinishWithStatusCode,touchHLE 缺桩 null deref)不碰。
static MENU_ACTIVE: AtomicBool = AtomicBool::new(false);
/// [2026-10-05 伪原版登录] 已对主菜单派发过 showLoginView(玩家要选号)。establishConnection 的 isReachable 置位
/// 只在这之后(或已登录)才做;连接本身在选号前由「暂不连接游戏服」拦下,不会以游客(米米号 0)身份登录。
static MENU_REQUESTED: AtomicBool = AtomicBool::new(false);
/// 上一次原版登录回调的米米号:换了号才允许用空密码覆盖本次登录密码。
static LOGIN_MIMI_PREV: AtomicU32 = AtomicU32::new(0);
/// [扫描修 2026-09-15] F11-1 账号菜单模式:主菜单「切换账号」被拦下后锁存的 MainMenuScene 指针(0 = 无待办)。
/// 由 drawScene/mainLoop 钩子的寄存器恢复安全区消费(发原版 showLoginView),绝不在按钮回调栈里内联派发。
static PENDING_SHOW_LOGIN: AtomicU32 = AtomicU32::new(0);
/// [扫描修 2026-09-15] F11-1 默认(MOLE_MIMI)模式下「账号由启动器决定」提示,本进程只弹一次。
static CHANGEID_HINT_SHOWN: AtomicBool = AtomicBool::new(false);
/// [扫描修 2026-09-15] F11-4 登录回包 errorID==112(账号校验失败)待弹提示,由 drawScene 安全区消费。
static AUTH_FAIL_HINT_PENDING: AtomicBool = AtomicBool::new(false);
/// [扫描修 2026-09-15] F11-4 112 提示本进程已弹过。密码错时原版会反复重连重登、反复收到 112,只提示一次防刷屏。
static AUTH_FAIL_HINT_SHOWN: AtomicBool = AtomicBool::new(false);

/// application/x-www-form-urlencoded 编码(字母数字与 -_.~ 原样,其余 %XX)。
fn form_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

/// passport 私服端点:连私服 host 的明文 HTTP 端口,发 Host: account-mapi.61.com 让反代路由到 web passport。
/// MOLE_PASSPORT 覆盖 connect host:port(默认 MOLE_SERVER 的 host + 80 = Caddy 的 http://account-mapi.61.com 块)。
fn passport_endpoint() -> (String, u16) {
    if let Ok(p) = std::env::var("MOLE_PASSPORT") {
        if let Some((h, pt)) = p.rsplit_once(':') {
            if let Ok(pt) = pt.parse::<u16>() {
                return (h.to_string(), pt);
            }
        }
        return (p, 80);
    }
    let server =
        std::env::var("MOLE_SERVER").unwrap_or_else(|_| "login.moleworld.net:7821".to_string());
    let host = server
        .rsplit_once(':')
        .map(|(h, _)| h.to_string())
        .unwrap_or(server);
    (host, 80)
}

/// host 侧明文 HTTP/1.1 POST(无 TLS;私服 Caddy:80 明文 + 客户端 setValidatesSecureCertificate:0)。
fn http_post_form(host: &str, port: u16, body: &[u8]) -> Option<Vec<u8>> {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect((host, port)).ok()?;
    let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(8)));
    let _ = s.set_write_timeout(Some(std::time::Duration::from_secs(8)));
    let head = format!(
        "POST /account_service.php HTTP/1.1\r\nHost: account-mapi.61.com\r\n\
         Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).ok()?;
    s.write_all(body).ok()?;
    let mut resp = Vec::new();
    s.read_to_end(&mut resp).ok()?;
    let idx = resp.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    Some(resp[idx..].to_vec())
}

/// 读 NSData 的字节(反向 nsdata_from_bytes;[data length] + [data bytes])。
fn nsdata_to_bytes(env: &mut Environment, data: id) -> Vec<u8> {
    if data == nil {
        return Vec::new();
    }
    let len_sel = env
        .objc
        .register_host_selector("length".to_string(), &mut env.mem);
    let len: crate::mem::GuestUSize = msg_send(env, (data, len_sel));
    if len == 0 {
        return Vec::new();
    }
    let bytes_sel = env
        .objc
        .register_host_selector("bytes".to_string(), &mut env.mem);
    // NSData -bytes 返回 const void*(ConstVoidPtr),host msg_send 的返回类型必须精确匹配,
    // 写成 ConstPtr<u8> 会触发 touchHLE 的 Type mismatch panic。取 ConstVoidPtr 再 cast。
    let ptr: crate::mem::ConstVoidPtr = msg_send(env, (data, bytes_sel));
    if ptr.is_null() {
        return Vec::new();
    }
    env.mem.bytes_at(ptr.cast(), len).to_vec()
}

/// 把扁平 JSON `{"k":v,...}` 解析成 (key,value) 串对(value 去引号)。passport 响应都是扁平的。
/// 用来绕开 touchHLE 没实现的 JSONKit(JKDictionary/JKArray 是 unimplemented class)。
fn parse_flat_json(bytes: &[u8]) -> Vec<(String, String)> {
    let s = String::from_utf8_lossy(bytes);
    let s = s.trim();
    let s = s.strip_prefix('{').unwrap_or(s);
    let s = s.strip_suffix('}').unwrap_or(s);
    let mut out = Vec::new();
    for pair in s.split(',') {
        if let Some((k, v)) = pair.split_once(':') {
            let k = k.trim().trim_matches('"').to_string();
            let v = v.trim().trim_matches('"').to_string();
            if !k.is_empty() {
                out.push((k, v));
            }
        }
    }
    out
}

/// 用串对构造标准 NSMutableDictionary(值用 NSString,客户端 objectForKey: + intValue 可读),
/// 替代 touchHLE 没实现的 JKDictionary。autoreleased。
fn build_nsdict(env: &mut Environment, pairs: &[(String, String)]) -> id {
    let cls = env
        .objc
        .get_known_class("NSMutableDictionary", &mut env.mem);
    let alloc = env
        .objc
        .register_host_selector("alloc".to_string(), &mut env.mem);
    let init = env
        .objc
        .register_host_selector("init".to_string(), &mut env.mem);
    let set = env
        .objc
        .register_host_selector("setObject:forKey:".to_string(), &mut env.mem);
    let dict: id = msg_send(env, (cls, alloc));
    let dict: id = msg_send(env, (dict, init));
    for (k, v) in pairs {
        let key = crate::frameworks::foundation::ns_string::from_rust_string(env, k.clone());
        let val = crate::frameworks::foundation::ns_string::from_rust_string(env, v.clone());
        let _: () = msg_send(env, (dict, set, val, key));
        // [扫描修 2026-09-15] F10-7 from_rust_string 返回 +1;touchHLE 的 setObject:forKey: 会 copy 键、retain 值
        //   (ns_dictionary.rs insert copy_key=true),字典已持有 → 释放我们自己的 +1。
        release(env, key);
        release(env, val);
    }
    autorelease(env, dict)
}

/// [[req url] absoluteString] -> Rust String。
fn asi_request_url(env: &mut Environment, req: id) -> String {
    let url_sel = env
        .objc
        .register_host_selector("url".to_string(), &mut env.mem);
    let nsurl: id = msg_send(env, (req, url_sel));
    if nsurl == nil {
        return String::new();
    }
    let abs_sel = env
        .objc
        .register_host_selector("absoluteString".to_string(), &mut env.mem);
    let s: id = msg_send(env, (nsurl, abs_sel));
    if s == nil {
        return String::new();
    }
    crate::frameworks::foundation::ns_string::to_rust_string(env, s).into_owned()
}

/// 拦 TMA_ASINetworkQueue addOperation:(passport 的实际发送动作)。若是 passport 请求:先 buildPostBody 取
/// body,retain 住 request/delegate,后台线程 host HTTP 发到私服,返回 true 跳过死的真出站;由 drive_passport 回灌。
fn passport_proxy_enqueue(env: &mut Environment, req: id) -> bool {
    if req == nil {
        return false;
    }
    let url = asi_request_url(env, req);
    if !(url.contains("account_service.php") || url.contains("account-mapi")) {
        return false;
    }
    // touchHLE 模拟原版 ASI 请求构建残缺(postData 丢 service/extra_data,sign 也空),没法从请求对象提取 body。
    // 改用 sendRequest: 抓到的 reqID + 登录米米号自己构造最小 passport body:
    //   service=reqID(服务端按它路由)、user_id/userid=米米号(1012 回显要与请求一致)、
    //   extra_data=reqID(客户端 requestFinish: 算 extra_data%65535=reqID 路由;reqID<65535 故就是 reqID)。
    let fields: Option<Vec<(String, String)>> = {
        let mut f = PASSPORT_FIELDS.lock().unwrap();
        let pos = f.iter().position(|(r, _)| *r == req.to_bits());
        pos.map(|i| f.remove(i).1)
    };
    let real = fields.as_ref().is_some_and(|f| f.iter().any(|(k, _)| k == "service"));
    let reqid = match &fields {
        Some(f) if real => f
            .iter()
            .find(|(k, _)| k == "service")
            .and_then(|(_, v)| v.parse::<u32>().ok())
            .unwrap_or(0),
        _ => PENDING_REQID.load(O),
    };
    if reqid == 0 {
        log!("[MOLECHEAT] passport 代理: 未捕获 reqID,放弃代理放行");
        return false;
    }
    let mimi = LOGIN_MIMI.load(O);
    let body = match &fields {
        // 原样转发原版表单(键值按原版顺序,值做表单编码)。
        Some(f) if real => f
            .iter()
            .map(|(k, v)| format!("{}={}", form_escape(k), form_escape(v)))
            .collect::<Vec<_>>()
            .join("&")
            .into_bytes(),
        // 没抓到表单(旧路径):按 reqID + 登录米米号拼最小 body。
        _ => format!("service={reqid}&user_id={mimi}&userid={mimi}&extra_data={reqid}").into_bytes(),
    };
    let del_sel = env
        .objc
        .register_host_selector("delegate".to_string(), &mut env.mem);
    let delegate: id = msg_send(env, (req, del_sel));
    // 跳过了真 addOperation:(queue 不会 retain),自己 retain 住到回灌后再 release。
    let req_r = retain(env, req);
    let del_r = retain(env, delegate);
    let (host, port) = passport_endpoint();
    let preview: String = {
        let txt = String::from_utf8_lossy(&body).into_owned();
        let masked: Vec<String> = txt
            .split('&')
            .map(|kv| match kv.split_once('=') {
                Some((k, _)) if k.contains("passwd") || k == "sign" => format!("{k}=***"),
                _ => kv.to_string(),
            })
            .collect();
        let j = masked.join("&");
        j.chars().take(220).collect()
    };
    log!(
        "[MOLECHEAT] passport 代理: {} ({}B) -> {}:{} body={:?}",
        url,
        body.len(),
        host,
        port,
        preview
    );
    let resp: Arc<Mutex<Option<Option<Vec<u8>>>>> = if reqid == 1012 && !real {
        // ★autoLogin(1012)直接合成 status_code:1011:客户端 requestFinish: 走 case 1011 →
        //   [viewController showAccountManagerView] 弹账号菜单,绕过 status_code:0 走的
        //   onLoginRequestFinishWithStatusCode(touchHLE 缺桩 → null-page 崩)。
        let json =
            format!(r#"{{"status_code":1011,"result":0,"user_id":{mimi},"extra_data":{reqid}}}"#);
        log!("[MOLECHEAT] passport 1012 → 合成 status_code:1011(直接弹账号菜单,绕静默登录崩溃路径)");
        Arc::new(Mutex::new(Some(Some(json.into_bytes()))))
    } else {
        // 抓到原版表单的(账号菜单里玩家输入的登录、换号、改密码…)与其它 reqID 都走真代理到私服,
        // 1012 由服务端验密,回包原样喂回原版 requestFinish:。
        let r: Arc<Mutex<Option<Option<Vec<u8>>>>> = Arc::new(Mutex::new(None));
        let rc = r.clone();
        std::thread::spawn(move || {
            *rc.lock().unwrap() = Some(http_post_form(&host, port, &body));
        });
        r
    };
    PASSPORT_PENDING.lock().unwrap().push(PassportProxy {
        request: req_r.to_bits(),
        delegate: del_r.to_bits(),
        resp,
    });
    true
}

/// 每帧调(drawScene):把后台线程已拿到响应的 passport 代理回灌给原版 requestFinish:/requestFailed:。
/// 含 msg_send(clobber 寄存器),只在 drawScene 的 saved_r0/r1 恢复区内调用。
fn drive_passport(env: &mut Environment) {
    let mut done: Vec<(u32, u32, Option<Vec<u8>>)> = Vec::new();
    {
        let mut pend = match PASSPORT_PENDING.try_lock() {
            Ok(p) => p,
            Err(_) => return,
        };
        if pend.is_empty() {
            return;
        }
        pend.retain(|p| match p.resp.lock().unwrap().take() {
            Some(result) => {
                done.push((p.request, p.delegate, result));
                false
            }
            None => true,
        });
    }
    for (req_bits, del_bits, body) in done {
        let req: id = Ptr::from_bits(req_bits);
        let delegate: id = Ptr::from_bits(del_bits);
        match body {
            Some(bytes) => {
                PASSPORT_RESP.lock().unwrap().push((req_bits, bytes));
                let rf = env
                    .objc
                    .register_host_selector("requestFinish:".to_string(), &mut env.mem);
                let _: () = msg_send(env, (delegate, rf, req));
                PASSPORT_RESP.lock().unwrap().retain(|(b, _)| *b != req_bits);
                log!("[MOLECHEAT] passport 代理回灌 requestFinish: req={:#x}", req_bits);
            }
            None => {
                let rf = env
                    .objc
                    .register_host_selector("requestFailed:".to_string(), &mut env.mem);
                let _: () = msg_send(env, (delegate, rf, req));
                log!("[MOLECHEAT] passport 代理失败 requestFailed: req={:#x}", req_bits);
            }
        }
        release(env, req);
        release(env, delegate);
    }
}

/// Deferred boot-login synth, fired once from the safe drawScene/mainLoop frame edge
/// (NEVER inline from the intercept — cocos2d re-entrancy freezes, same as the island
/// lesson). Builds GameData.taomeeUserInfo = TaomeeUserInfo{MOLE_MIMI, MOLE_PASSWORD},
/// resolves the live login delegate (MainMenuScene), and drives
/// onTaomeeLoginViewDidUnloadWithUserID:password:returnCode: which (because isReachable
/// was forced true) runs establishConnection -> serverlist -> AsyncSocket/CFStream connect.
fn fire_online_login(env: &mut Environment) {
    if LOGIN_PKT_SENT.load(O) {
        return; // both phases done
    }
    // PHASE 2: phase 1 fired the cold native passport callback, which armed the scene (+235) and ran
    // establishConnection. Once the socket reached state 4 (connected), re-fire the SAME callback —
    // its state==4 branch sets delegateLoginMainMenu (so 1234/1001 replies reach
    // onLoginMainMenuCommandReceived:) and sends the native login (sendType 3). One [nm state] read
    // per frame is light enough not to disturb the connect (it was the HUD's MANY per-frame msg_sends
    // that dropped the Open event, not a single state read).
    if LOGIN_FIRED.load(O) {
        let scene: id = Ptr::from_bits(MAINMENU_SCENE.load(O));
        if scene == nil {
            return;
        }
        let nm_cls = env.objc.get_known_class("NetworkManager", &mut env.mem);
        let shared = env
            .objc
            .register_host_selector("sharedInstance".to_string(), &mut env.mem);
        let nm: id = msg_send(env, (nm_cls, shared));
        if nm == nil {
            return;
        }
        let st = env
            .objc
            .register_host_selector("state".to_string(), &mut env.mem);
        let state: i32 = msg_send(env, (nm, st));
        if state != 4 {
            return; // still connecting; retry next frame
        }
        LOGIN_PKT_SENT.store(true, O);
        let mimi = LOGIN_MIMI.load(O);
        let pwd = login_password().unwrap_or_default();
        fire_passport_unload(env, scene, mimi, &pwd);
        log!(
            "[MOLECHEAT] 在线:phase2 原生 passport 回调@state4(挂 delegateLoginMainMenu + 发原生登录),米米号={}",
            mimi
        );
        return;
    }
    // Use the captured live MainMenuScene instance (running scene is just a CCScene wrapper;
    // onButtonChangeIDSelected: lives on this menu layer).
    let scene: id = Ptr::from_bits(MAINMENU_SCENE.load(O));
    if scene == nil {
        return; // MainMenuScene not seen yet; retry next frame
    }
    let resp_btn = env
        .objc
        .object_has_method_named(&env.mem, scene, "onButtonChangeIDSelected:");
    // Wait until MainMenuScene is the running scene (it implements the Play handler).
    if !resp_btn {
        return; // not ready yet; retry next frame (LOGIN_FIRED stays false)
    }

    LOGIN_FIRED.store(true, O);
    // Populate GameData.serverLinkInfoList directly with the private server. This is
    // deterministic and skips the async serverlist HTTP + background NSOperationQueue timing
    // race: establishConnection then sees a non-empty list and goes straight to connectToHost
    // (RE: establishConnection iterates serverLinkInfoList of ServerLinkData(ip,port)).
    // (Tested removing this — the "remote player" disconnect persisted AND the village no longer stayed
    // on screen, so it is NOT the churn cause and is load-bearing for a stable connection. Keep it.)
    if let Ok(server) = std::env::var("MOLE_SERVER") {
        let (ip, port) = match server.trim().rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.trim().parse::<i32>().unwrap_or(7821)),
            None => (server.trim().to_string(), 7821),
        };
        let gd_cls = env.objc.get_known_class("GameData", &mut env.mem);
        let shared0 = env
            .objc
            .register_host_selector("sharedInstance".to_string(), &mut env.mem);
        let gd: id = msg_send(env, (gd_cls, shared0));
        if gd != nil {
            let rm = env.objc.register_host_selector(
                "removeAllObjectFromServerLinkList".to_string(),
                &mut env.mem,
            );
            let _: () = msg_send(env, (gd, rm));
            let sld_cls = env.objc.get_known_class("ServerLinkData", &mut env.mem);
            let alloc_s = env
                .objc
                .register_host_selector("alloc".to_string(), &mut env.mem);
            let sld: id = msg_send(env, (sld_cls, alloc_s));
            let init_s = env
                .objc
                .register_host_selector("init".to_string(), &mut env.mem);
            let sld: id = msg_send(env, (sld, init_s));
            let ip_ns = crate::frameworks::foundation::ns_string::from_rust_string(env, ip.clone());
            let setip = env
                .objc
                .register_host_selector("setIp:".to_string(), &mut env.mem);
            let _: () = msg_send(env, (sld, setip, ip_ns));
            // [扫描修 2026-09-15] F10-7 -[ServerLinkData setIp:]@0x6911c 释放旧值后自己 [[NSString alloc] init…] 重建一份,
            //   不持有参数 → 释放 from_rust_string 的 +1。
            release(env, ip_ns);
            let setport = env
                .objc
                .register_host_selector("setPort:".to_string(), &mut env.mem);
            let _: () = msg_send(env, (sld, setport, port));
            let addobj = env.objc.register_host_selector(
                "addObjectToServerLinkListWithObject:".to_string(),
                &mut env.mem,
            );
            let _: () = msg_send(env, (gd, addobj, sld));
            let rel = env
                .objc
                .register_host_selector("release".to_string(), &mut env.mem);
            let _: () = msg_send(env, (sld, rel));
            log!(
                "[MOLECHEAT] 在线:已直接注入 serverLinkInfoList -> {}:{}",
                ip,
                port
            );
        }
    }
    // Hand off to the game's NATIVE online entry instead of poking the state machine out-of-band
    // (RE-confirmed root cause: out-of-band parked at state 4, where -[NetworkManager
    // sendPacket:commandId:]@0xe231c REDIRECTS every non-1234 packet back into re-login, so the
    // server only ever saw cmd=1234 — AND we never set delegateGameData, the master gate).
    // -[GameManager connect2Server]@0x1aedc: `if [NM isReachable](method, our G1 hook→1) {
    //   setDelegateGameData:GameManager (★the gate); setDelegateFriends:0; if !connected {
    //   setState:2; establishConnection } }`. On connect, -[GameManager onStateChangedTo:]@0x21984
    // case 4 auto-sends login (sendType 3) → the state machine advances 4→6→7, after which the
    // native village fetches (1001/1062) actually transmit. We only pre-seed what establishConnection
    // / the sendType-3 login read directly: the isReachable_ IVAR, the header userId (=米米号), a
    // TaomeeUserInfo password fallback, and serverLinkInfoList (injected just above). Then the game runs.
    let mimi = LOGIN_MIMI.load(O);
    let nm_cls = env.objc.get_known_class("NetworkManager", &mut env.mem);
    let shared = env
        .objc
        .register_host_selector("sharedInstance".to_string(), &mut env.mem);
    let nm: id = msg_send(env, (nm_cls, shared));
    if nm == nil {
        return;
    }
    let set_reach = env
        .objc
        .register_host_selector("setIsReachable:".to_string(), &mut env.mem);
    let _: () = msg_send(env, (nm, set_reach, true));
    // header userId = 米米号 (loginWithDeviceInfo sendType 3 reads getLocalUserInfoDataFromGameData.userId)
    let gd_cls = env.objc.get_known_class("GameData", &mut env.mem);
    let gd: id = msg_send(env, (gd_cls, shared));
    let glu = env
        .objc
        .register_host_selector("getLocalUserInfoDataFromGameData".to_string(), &mut env.mem);
    let uinfo: id = msg_send(env, (gd, glu));
    if uinfo != nil {
        let set_uid = env
            .objc
            .register_host_selector("setUserId:".to_string(), &mut env.mem);
        let _: () = msg_send(env, (uinfo, set_uid, mimi));
    }
    // TaomeeUserInfo{米米号, 密码} — password fallback for the sendType-3 login builder.
    let pwd = login_password().unwrap_or_default();
    let tui_cls = env.objc.get_known_class("TaomeeUserInfo", &mut env.mem);
    let alloc_s = env
        .objc
        .register_host_selector("alloc".to_string(), &mut env.mem);
    let tui: id = msg_send(env, (tui_cls, alloc_s));
    let init_s = env
        .objc
        .register_host_selector("init".to_string(), &mut env.mem);
    let tui: id = msg_send(env, (tui, init_s));
    let set_tuid = env
        .objc
        .register_host_selector("setTaomeeUserID:".to_string(), &mut env.mem);
    let _: () = msg_send(env, (tui, set_tuid, mimi));
    let pwd_ns = crate::frameworks::foundation::ns_string::from_rust_string(env, pwd);
    let set_pwd = env
        .objc
        .register_host_selector("setTaomeePasswordOfUserID:".to_string(), &mut env.mem);
    let _: () = msg_send(env, (tui, set_pwd, pwd_ns));
    // [扫描修 2026-09-15] F10-7 -[TaomeeUserInfo setTaomeePasswordOfUserID:]@0x692b8 用 [[NSString alloc] initWithString:]
    //   自存副本(0x692fa-0x69314),不持有参数 → 释放 +1。
    release(env, pwd_ns);
    let set_tui = env
        .objc
        .register_host_selector("setTaomeeUserInfo:".to_string(), &mut env.mem);
    let _: () = msg_send(env, (gd, set_tui, tui));
    let rel = env
        .objc
        .register_host_selector("release".to_string(), &mut env.mem);
    let _: () = msg_send(env, (tui, rel));
    // Step 2 / Plan A — drive the game's GENUINE passport-success path instead of out-of-band
    // connect2Server. Call the live MainMenuScene's onTaomeeLoginViewDidUnloadWithUserID:password:
    // returnCode:0. In the cold (not-yet-connected) state this ARMS the scene (+235=1) and runs
    // setState:2 + establishConnection — exactly the native cold-start. PHASE 2 (top of this fn)
    // re-fires it at state 4 so its state==4 branch sets delegateLoginMainMenu + sends the native
    // login. The genuine state machine then runs: 1234(sendFlag=1234→byte_B409B0)/1001 replies →
    // onLoginMainMenuCommandReceived: → onButtonPlaySelected:→OnLoginOk→showWithTarget:4 → village.
    // (connect2Server is a FriendsVillageLayer helper; it set delegateGameData but NOT the scene's
    // armed flag / delegateLoginMainMenu, which is why hand-wiring those looped — RE-confirmed.)
    let pwd_unload = login_password().unwrap_or_default();
    fire_passport_unload(env, scene, mimi, &pwd_unload);
    log!(
        "[MOLECHEAT] 在线:phase1 原生 passport 回调(冷态 arm 场景 + establishConnection),米米号={}",
        mimi
    );
}

/// Fire the game's native Taomee-passport success callback on the live MainMenuScene:
/// `-[MainMenuScene onTaomeeLoginViewDidUnloadWithUserID:password:returnCode:]`@0xb7e78.
/// userID is a NUMERIC uint (matched against GameData.userInfoData.userId), password is an NSString,
/// returnCode 0 = success. Cold → arms scene + establishConnection; at state 4 → delegate + login.
fn fire_passport_unload(env: &mut Environment, scene: id, mimi: u32, pwd: &str) {
    let pw_ns = crate::frameworks::foundation::ns_string::from_rust_string(env, pwd.to_string());
    let sel = env.objc.register_host_selector(
        "onTaomeeLoginViewDidUnloadWithUserID:password:returnCode:".to_string(),
        &mut env.mem,
    );
    let _: () = msg_send(env, (scene, sel, mimi, pw_ns, 0i32));
    // [扫描修 2026-09-15] F10-7 from_rust_string 的 +1 以前从不平衡。原版淘米登录界面传进来的密码串就是 autoreleased,
    //   回调(0xb7e78)只把它交给会自拷副本的 setter,所以这里改成 autorelease——与原版调用方的所有权语义逐字一致,
    //   比立即 release 更稳(不依赖回调内部有没有延后使用)。
    autorelease(env, pw_ns);
}

/// Inject the private server into the serverlist, bypassing the dead HTTP path.
/// The game's `-[TaomeeGetServerIpListManager getServerListWithServiceName:andDelegate:]`
/// fetches `http://mlogin.61.com/ipsvr.fcgi?...&Format=json` via TM_ASIHTTPRequest (CFHTTP,
/// which touchHLE doesn't implement → dead) and parses the JSON array
/// `[{"ip":..,"port":..}]` via `parseData:` into TaomeeServerData. We build that exact JSON
/// for MOLE_SERVER, run the game's OWN `parseData:` to get the array, and hand it to the
/// delegate's `getListSuccAndReturnByArray:`/`getListSucc:` exactly like `requestFinished:`.
fn inject_serverlist(env: &mut Environment, manager: id, delegate: id) {
    let server = match std::env::var("MOLE_SERVER") {
        Ok(s) => s,
        Err(_) => return,
    };
    let (ip, port) = match server.trim().rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.to_string()),
        None => (server.trim().to_string(), "7821".to_string()),
    };
    let json = format!("[{{\"ip\":\"{}\",\"port\":\"{}\"}}]", ip, port);
    let json_ns = crate::frameworks::foundation::ns_string::from_rust_string(env, json);
    // NSData via dataUsingEncoding:NSUTF8StringEncoding(4)
    let due = env
        .objc
        .register_host_selector("dataUsingEncoding:".to_string(), &mut env.mem);
    let data: id = msg_send(env, (json_ns, due, 4u32));
    // [扫描修 2026-09-15] F10-7 dataUsingEncoding: 是宿主实现,把字节拷进新 NSData、不持有源串 → 释放 +1。
    release(env, json_ns);
    // Reuse the game's own JSON parser → array of TaomeeServerData.
    let pd = env
        .objc
        .register_host_selector("parseData:".to_string(), &mut env.mem);
    let arr: id = msg_send(env, (manager, pd, data));
    if delegate != nil {
        if env
            .objc
            .object_has_method_named(&env.mem, delegate, "getListSuccAndReturnByArray:")
        {
            let s = env
                .objc
                .register_host_selector("getListSuccAndReturnByArray:".to_string(), &mut env.mem);
            let _: () = msg_send(env, (delegate, s, arr));
        }
        if env
            .objc
            .object_has_method_named(&env.mem, delegate, "getListSucc:")
        {
            let s = env
                .objc
                .register_host_selector("getListSucc:".to_string(), &mut env.mem);
            let _: () = msg_send(env, (delegate, s, data));
        }
    }
    log!(
        "[MOLECHEAT] 在线:已注入 serverlist -> {}:{}(JSON,复用游戏 parseData:)",
        ip,
        port
    );
}

/// Current forced VIP level (for the menu label).
pub fn vip_level() -> i32 {
    VIP_LEVEL.load(O)
}

/// Cycle the forced VIP level 1..=VIP_LEVEL_MAX and make sure force_vip is on so it shows.
pub fn bump_vip_level() {
    let next = if VIP_LEVEL.load(O) >= VIP_LEVEL_MAX { 1 } else { VIP_LEVEL.load(O) + 1 };
    VIP_LEVEL.store(next, O);
    FORCE_VIP.store(true, O);
    log!("[MOLECHEAT] vip_level -> {} (force_vip on)", next);
}

/// Current forced player level (for the menu label; 0 = off).
pub fn level() -> i32 {
    FORCE_LEVEL.load(O)
}

/// Cycle the forced player level 0/10/.../100/0 (one tap = +10; 0 = off). Step
/// of 10 keeps it to a few taps to reach round levels.
pub fn bump_level() {
    let cur = FORCE_LEVEL.load(O);
    let next = if cur >= 100 { 0 } else { cur + 10 };
    FORCE_LEVEL.store(next, O);
    log!("[MOLECHEAT] force_level -> {}", next);
}

/// Whether the magic-password bypass is on (read by the MagicNumberView hook).
pub fn magic_bypass_on() -> bool {
    MAGIC_BYPASS.load(O)
}

/// Whether the Golden Island offline fix is on (read by the Caribbean hooks).
pub fn fix_golden_island_on() -> bool {
    FIX_GOLDEN_ISLAND.load(O)
}

/// Set a single int field on a guest object via its setter, guarding with
/// respondsToSelector first (mirrors the tweak; avoids crashing if a setter is
/// missing on some build).
fn obj_set_int(env: &mut Environment, obj: id, sel_name: &str, v: i32) {
    if env.objc.object_has_method_named(&env.mem, obj, sel_name) {
        let s = env
            .objc
            .register_host_selector(sel_name.to_string(), &mut env.mem);
        let _: () = msg_send(env, (obj, s, v));
    }
}

/// Build (and cache) a local `CaribbeanDiscoveringData` so the Golden Island
/// activity has data offline. The object is constructed once and then left
/// alone (so the game's own sailing progress isn't clobbered on every read);
/// only when GOLDEN_WIN was toggled (CARIBBEAN_DIRTY) are the fields re-applied.
/// Returns nil if the class/init isn't available.
pub fn build_caribbean_data(env: &mut Environment) -> id {
    let mut data = CARIBBEAN_DATA.with(|c| c.get());
    let mut apply = false;
    if data == nil {
        let cls = env
            .objc
            .get_known_class("CaribbeanDiscoveringData", &mut env.mem);
        if cls == nil {
            return nil;
        }
        let alloc_s = env.objc.register_host_selector("alloc".to_string(), &mut env.mem);
        let obj: id = msg_send(env, (cls, alloc_s));
        let init_s = env.objc.register_host_selector("init".to_string(), &mut env.mem);
        let obj: id = msg_send(env, (obj, init_s));
        if obj == nil {
            return nil;
        }
        retain(env, obj);
        CARIBBEAN_DATA.with(|c| c.set(obj));
        data = obj;
        apply = true;
    } else if CARIBBEAN_DIRTY.swap(false, O) {
        apply = true;
    }
    if apply {
        let win = GOLDEN_WIN.load(O);
        obj_set_int(env, data, "setCurIsland:", if win { 5 } else { 1 });
        obj_set_int(env, data, "setDistanceToNext:", if win { 0 } else { 100 });
        obj_set_int(env, data, "setTotleDistance:", 500);
        obj_set_int(env, data, "setCorrectionSoulOfTheSea:", 9999);
        obj_set_int(env, data, "setLeftDaysNum:", 99);
        log!("[MOLECHEAT] built caribbean data (win={})", win);
    }
    data
}

/// Write an `f64` return value into r0:r1 (touchHLE is soft-float, so doubles
/// are returned in the integer register pair, low word first).
fn ret_double(env: &mut Environment, v: f64) {
    let bits = v.to_bits();
    let r = env.cpu.regs_mut();
    r[0] = bits as u32;
    r[1] = (bits >> 32) as u32;
}

/// `[[<class> alloc] init]` for a guest class by name (nil if class missing).
fn island_alloc_init(env: &mut Environment, class_name: &str) -> id {
    let cls = env.objc.get_known_class(class_name, &mut env.mem);
    if cls == nil {
        return nil;
    }
    let alloc_s = env
        .objc
        .register_host_selector("alloc".to_string(), &mut env.mem);
    let obj: id = msg_send(env, (cls, alloc_s));
    let init_s = env
        .objc
        .register_host_selector("init".to_string(), &mut env.mem);
    msg_send(env, (obj, init_s))
}

/// Call a `setFoo:(CGPoint)` setter (struct arg in r2:r3 — ABI verified 2026-06-03).
fn island_set_point(env: &mut Environment, obj: id, sel_name: &str, x: f32, y: f32) {
    if env.objc.object_has_method_named(&env.mem, obj, sel_name) {
        let s = env
            .objc
            .register_host_selector(sel_name.to_string(), &mut env.mem);
        let _: () = msg_send(env, (obj, s, CGPoint { x, y }));
    }
}

/// Call a `setFoo:(double)` setter (f64 arg in r2:r3).
fn island_set_double(env: &mut Environment, obj: id, sel_name: &str, v: f64) {
    if env.objc.object_has_method_named(&env.mem, obj, sel_name) {
        let s = env
            .objc
            .register_host_selector(sel_name.to_string(), &mut env.mem);
        let _: () = msg_send(env, (obj, s, v));
    }
}

/// `dict[key] = [NSMutableArray arrayWithObject:obj]` — the island mapData value
/// is an NSMutableArray wrapping the TMMapData (the renderer fast-enumerates it;
/// see [[feedback_island_mapdata_gate]]), keyed by the decimal-string tile id.
fn island_put(env: &mut Environment, dict: id, key: &'static str, obj: id) {
    if obj == nil {
        return;
    }
    let arr = island_alloc_init(env, "NSMutableArray");
    if arr == nil {
        return;
    }
    let add_s = env
        .objc
        .register_host_selector("addObject:".to_string(), &mut env.mem);
    let _: () = msg_send(env, (arr, add_s, obj));
    let key_ns = crate::frameworks::foundation::ns_string::get_static_str(env, key);
    let set_s = env
        .objc
        .register_host_selector("setObject:forKey:".to_string(), &mut env.mem);
    let _: () = msg_send(env, (dict, set_s, arr, key_ns));
    // [2026-09-24 第四轮 K1 I2-4] arr 是本函数 alloc/init 的 +1,dict 的 setObject:forKey: 已 retain → 交还这份 +1。
    //   obj 的所有权归调用方(addObject: 已 retain,调用方放完自己 release)。
    release(env, arr);
}

/// Build the offline **default Golden Island** `mapData` (3 buildings) and inject
/// it into `[NewSceneData sharedInstance]` via `setMapData:`, so LoadingHoliday's
/// state-2 gate (which requires `mapData.count > 0`, normally filled by the dead
/// server) passes and the island scene loads. All field values come from a
/// byte-level disassembly of the game's own `-[LoadingHoliday createDefaultMapData]`
/// (0x252508); we hand-construct the dict instead of calling that method because
/// it also fires ~8 NetworkManager pushes that are pointless/risky offline.
/// [2026-09-25 第五轮遗留 A] 商铺按原版只放 1 家水果店 30101;另预置 1 艘探险船 34001(原版进岛加载时由
/// -[NewGameManager addDiscoveryShipOnMap]@0x245f54 补建,初态字段全 0,这里预置等价),咖啡馆仍交给原版 addCoffeeBarOnMap。
// ★【已回滚 load_island_shop_atlases】:进岛 loadNewScene 补加载那 4 个建筑商店图集会把黄金岛
// 渲染搞坏成全绿场地(疑这 4 图集的贴图在 CCTextureCache/帧缓存里覆盖/冲突了岛背景贴图)。补图集
// 要换更安全的时机/方式(只在进建设庄园那刻、且不覆盖岛贴图),留后续。
/// Returns whether injection succeeded.
/// [P1 离线持久化] 黄金岛布局存档路径 = Documents/island_map.dat(与 userinfo.dat 同目录,
/// 走游戏 GameData.pathForDataFile: 解析,与主村存档同一套)。失败回 nil(则持久化静默跳过)。
fn island_map_path(env: &mut Environment) -> id {
    let gd_cls = env.objc.get_known_class("GameData", &mut env.mem);
    if gd_cls == nil {
        return nil;
    }
    let shared_s = env
        .objc
        .register_host_selector("sharedInstance".to_string(), &mut env.mem);
    let gd: id = msg_send(env, (gd_cls, shared_s));
    if gd == nil {
        return nil;
    }
    let pfd = env
        .objc
        .register_host_selector("pathForDataFile:".to_string(), &mut env.mem);
    let fname =
        crate::frameworks::foundation::ns_string::from_rust_string(env, "island_map.dat".to_string());
    let path: id = msg_send(env, (gd, pfd, fname));
    // [审查修 2026-09-13] S1 from_rust_string 返回 +1,以前从不释放 → 每次取路径泄漏一个串(节拍落盘每 1.5s 都会走到)。
    //   反汇编 -[GameData pathForDataFile:]@0x75374 实证:参数只暂存 r4,传给 [文档目录 stringByAppendingPathComponent:]
    //   后返回新串,不保存参数;touchHLE 的 stringByAppendingPathComponent: 也是拷成 Rust 串再新建 autorelease 串,
    //   返回值与参数不是同一对象 → 这里直接 release 安全。
    release(env, fname);
    path
}

/// [P1] 进岛时先试读持久化布局:有效(非空 dict)→ setMapData: 并返 true(跳过默认岛注入)。
/// 坏档/无档/空 → false(回退默认岛)。NSKeyedUnarchiver 已有坏档容错(返 nil 不崩)。
fn load_island_map(env: &mut Environment) -> bool {
    let path = island_map_path(env);
    if path == nil {
        return false;
    }
    let unarch_cls = env.objc.get_known_class("NSKeyedUnarchiver", &mut env.mem);
    if unarch_cls == nil {
        return false;
    }
    let unarch_s = env
        .objc
        .register_host_selector("unarchiveObjectWithFile:".to_string(), &mut env.mem);
    let loaded: id = msg_send(env, (unarch_cls, unarch_s, path));
    if loaded == nil {
        // [深扫修 2026-09-11] #7 以前"无档"与"坏档"混为一谈直接回退默认岛,1.5s 后节拍(离岛/关窗更是无条件)
        //   就用默认岛把坏档覆盖掉、再无恢复可能。现在坏档先改名隔离,隔离不了就本会话禁止覆盖。
        island_note_load_failure(env, path, ISLAND_FILE_MAP, "island_map.dat");
        return false;
    }
    island_note_load_ok(ISLAND_FILE_MAP);
    let count_s = env
        .objc
        .register_host_selector("count".to_string(), &mut env.mem);
    let cnt: crate::mem::GuestUSize = msg_send(env, (loaded, count_s));
    if cnt == 0 {
        // [2026-09-24 第四轮 K1 I6-3] 空布局档按坏档处理。以前直接 return false 回退默认岛,而上面 island_note_load_ok 已清了
        //   MAP 位、默认岛分支又不读船档 → 首个节拍 save_island_map 把默认岛写进 island_map.dat、save_island_ships 把默认岛那艘
        //   「需修船」写进 island_ships.dat,玩家真实船态/待领奖品/咖啡馆 isNew 一起被覆盖,两份档都没留 .corrupt。
        //   save_island_map 自己「空不写」,正常流程不会产出空档,出现即写残/外部改坏。现走与解档失败同一条路:文件仍在原路径
        //   → 改名 .corrupt 并连带隔离 island_ships.dat / island_shelltree.dat(island_note_load_failure 里 bit==MAP 那段,
        //   贝壳树侧档自第五轮遗留 HOLD 起一并改名);隔离失败 → 保持 MAP 位,
        //   save_island_map 与 save_island_ships 双双拒写。上面的 island_note_load_ok 不挪(先清后置,结果一样)。
        log!("[MOLECHEAT] island: ⚠️ island_map.dat 解档出空布局(count=0)→ 按坏档处理");
        island_note_load_failure(env, path, ISLAND_FILE_MAP, "island_map.dat");
        return false;
    }
    let nsd_cls = env.objc.get_known_class("NewSceneData", &mut env.mem);
    if nsd_cls == nil {
        return false;
    }
    let shared_s = env
        .objc
        .register_host_selector("sharedInstance".to_string(), &mut env.mem);
    let nsd: id = msg_send(env, (nsd_cls, shared_s));
    if nsd == nil {
        return false;
    }
    let set_s = env
        .objc
        .register_host_selector("setMapData:".to_string(), &mut env.mem);
    let _: () = msg_send(env, (nsd, set_s, loaded));
    log!("[MOLECHEAT] island: 读到持久化布局 island_map.dat(count={}),跳过默认岛", cnt);
    true
}

/// [P1] 退岛时把当前 [NewSceneData mapData] 归档存盘(明文 NSKeyedArchiver,与主村 map.dat 同法)。
/// archive 失败(nil)或空 dict 绝不写文件(避免历史上 36B 空壳坏档崩启动);独立文件,坏了最多回退默认岛。
/// [扫描修 2026-09-15] F10-6 返回本次落盘摘要(没写就 None),由 island_flush 汇总成一行日志;成功时逐文件日志降为 log_dbg!,
///   ok=false 仍用 log!。
fn save_island_map(env: &mut Environment) -> Option<String> {
    // [深扫修 2026-09-11] #7 坏档保护中(读到的 island_map.dat 解档失败且未能隔离)→ 不写,别拿默认岛覆盖它。
    // [审查修 2026-09-13] S1 先判保护位,置位时才取路径(island_flush 每个节拍都走这里,常态零分配、零消息)。
    if (ISLAND_LOAD_FAILED.load(O) & ISLAND_FILE_MAP) != 0 {
        let p = island_map_path(env);
        if island_save_blocked(env, p, ISLAND_FILE_MAP, "island_map.dat") {
            return None;
        }
    }
    let nsd_cls = env.objc.get_known_class("NewSceneData", &mut env.mem);
    if nsd_cls == nil {
        return None;
    }
    let shared_s = env
        .objc
        .register_host_selector("sharedInstance".to_string(), &mut env.mem);
    let nsd: id = msg_send(env, (nsd_cls, shared_s));
    if nsd == nil {
        return None;
    }
    let md_s = env
        .objc
        .register_host_selector("mapData".to_string(), &mut env.mem);
    let md: id = msg_send(env, (nsd, md_s));
    if md == nil {
        return None;
    }
    let count_s = env
        .objc
        .register_host_selector("count".to_string(), &mut env.mem);
    let cnt: crate::mem::GuestUSize = msg_send(env, (md, count_s));
    if cnt == 0 {
        return None; // 没东西可存,留默认岛兜底
    }
    let arch_cls = env.objc.get_known_class("NSKeyedArchiver", &mut env.mem);
    if arch_cls == nil {
        return None;
    }
    let arch_s = env
        .objc
        .register_host_selector("archivedDataWithRootObject:".to_string(), &mut env.mem);
    let data: id = msg_send(env, (arch_cls, arch_s, md));
    if data == nil {
        return None; // 归档失败,绝不写空壳坏档
    }
    let path = island_map_path(env);
    if path == nil {
        return None;
    }
    let write_s = env
        .objc
        .register_host_selector("writeToFile:atomically:".to_string(), &mut env.mem);
    let ok: bool = msg_send(env, (data, write_s, path, true));
    if ok {
        log_dbg!("[MOLECHEAT] island: 存盘 island_map.dat(count={} ok={})", cnt, ok);
    } else {
        ISLAND_SAVE_FAILED.store(true, O); // [2026-09-24 第四轮 K3 I6-5] 交给 island_flush 重新置脏并退避重试
        log!("[MOLECHEAT] island: 存盘 island_map.dat(count={} ok={})", cnt, ok);
    }
    Some(format!("存盘 island_map.dat(count={} ok={})", cnt, ok))
}

/// [2026-09-16] A1-02+A2-02 本岛档的沙原碎片是否已改按「原版获取途径」管理:不再白送商店可买的 31006/31008,
/// 31005/31007 只在任务已完成却缺碎片时兜底。置位后由 save_island_userinfo 写进 island_userinfo.dat 的
/// ISLAND_FRAG_BY_QUEST_KEY 键,load_island_userinfo 每次进岛先清零再读回。老版本读档只认固定键,多一个键无影响。
/// ★为什么必须持久化、不能只看 island_fragments.dat 在不在:save_island_fragments 碎片数为 0 时不写文件(防空壳坏档),
///   真新岛档没买碎片、任务没做到 81 就退岛,只会留下 island_map.dat。第二次进岛它和「P4-b 之前的老档」一模一样,
///   又会被当老档补齐 4 块(island_e2e.sh 两进两出的第二进必现),降级等于白做。
static ISLAND_FRAG_BY_QUEST: AtomicBool = AtomicBool::new(false);
const ISLAND_FRAG_BY_QUEST_KEY: &str = "moleSandFragByQuest";

/// 沙原地图碎片兜底(从 build_default 抽出:持久化路径和默认路径都在 load_island_fragments 之后调用)。
/// [扫描修 2026-09-15] F1-3/F5-10 纠错:31005-31008 是「沙原地图碎片Ⅰ-Ⅳ」,火山是 31009-31012(propertyHV 描述实证),
///   以前的函数名/注释/日志都把它叫"火山",错。原版来源本地齐全:
///   · 31006/31008(以及火山 31009/31011)= 岛建设商店 20 贝壳可买(shop_type=1 sub=2);
///   · 31005/31007 = 岛农场任务 81/83 的 rew_potato(-[NewSceneQuest rewardXP:vipGold:buildValue:]@0x32a49c ≥1000 走物品分支
///     → GET_ITEM_FROM_QUEST 框 → addAdventureMapFragment:@0x32a6d6);火山 31010/31012 = 咖啡任务 16/17 的 rew_object。
///   [2026-09-24 第四轮 K10 I5-03/I5-2/I4-01] 火山 31010/31012 原版与离线都来自咖啡任务 16/17(离线任务链已由
///     island_cafe_restore_and_offer 复活):完成后 -[NewSceneData deleteAcceptedNotifyQusetFromLocalList:] 0x2209c0 以
///     currentRewardObjectID=0 调 updateUnrewardNotifyQuest:andCurrentRewardObjectID:@0x2212f0,本地按 cafeQuestData 生成待领奖
///     物品表(含 rewardObjectID);领奖 CafeShop recieveCafeRewards:@0x36def0 → NewRewardsLayer addObjectToMap: 0x373b14
///     → onAddDiscoveryGiftOrCafeGiftOnMap:target:selector: → addNewObject2Map:gift: 0x25c5b4 addAdventureMapFragment:,
///     随后由 save_island_fragments 落 island_fragments.dat。本函数不兜底火山,也不做「买齐 31009/31011 就补发」
///     (那等于白送两条咖啡任务的奖励)。
/// [2026-09-16] A1-02+A2-02 从「每次进岛无条件补 4 块」降级为兜底,分三种情况:
///   (a) 老档:island_fragments.dat 不存在、island_map.dat 存在,且 island_userinfo.dat 里没有 ISLAND_FRAG_BY_QUEST 标记
///       (P4-b 之前的档,或从没正常退岛落盘过)→ 照旧补齐 4 块。否则老档的 31006/31008 会凭空消失,任务又早就做完、
///       31005/31007 不会再发,沙原被锁。补齐后本次退岛会把 4 块写进 island_fragments.dat,下次进岛自然转入 (c)。
///   (b) 真新岛档(两个文件都不存在)/(c) island_fragments.dat 已存在或已有标记:不注入 31006/31008,
///       31005/31007 只按任务进度兜底 done(N) = nextQuestId > N && curQuestId != N(N=81/83),并置位标记。
///       依据:-[NewSceneQuest accept]@0x3289b0 在 0x328a6c setCurQuestId:next、0x328a88 setNextQuestId:next+1;
///       -[NewSceneQuest postFinish]@0x32a2a0 发完奖在 0x32a334 setCurQuestId:0。两处接收者都是
///       -[NewSceneQuest getUserInfoData]@0x328040 = [[NewSceneData sharedInstance] userInfoDataInNewScene],
///       也就是这里读的同一个对象(getter nextQuestId@0x323a04 / curQuestId@0x323a24 都是纯 ivar 读)。
///       所以「任务 N 进行中」(cur==N、next==N+1)不算完成,不提前送。
///       时序:两个调用点都在 build_default_island_mapdata 里 load_island_userinfo 之后,进度已从 island_userinfo.dat 读回;
///       没档时是 init 默认的 nextQuestId=1。不读 NewSceneQuest 单例的 curQuestId(进岛注入时它可能还没初始化)。
///   读不到进度(userInfoDataInNewScene 为 nil,或 nextQuestId<=0)→ 退回全量注入且不置标记,绝不锁死沙原。
///   31006/31008 即便因坏档丢失,也能在岛建设商店重新买到,不会锁死。
fn inject_sandgarden_fragments(env: &mut Environment, nsd: id) {
    let frags_s = island_sel(env, "mapFragments");
    let frags: id = msg_send(env, (nsd, frags_s));
    if frags == nil {
        return;
    }
    // 情况 (a) 判定。标记已置位时不必再发 fileExistsAtPath:。
    let mut legacy = false;
    if !ISLAND_FRAG_BY_QUEST.load(O) {
        let frag_path = island_data_path(env, "island_fragments.dat");
        if !guest_file_exists(env, frag_path) {
            let map_path = island_map_path(env);
            legacy = guest_file_exists(env, map_path);
        }
    }
    let (ids, mode): (Vec<i32>, &str) = if legacy {
        (vec![31005, 31006, 31007, 31008], "老档补齐")
    } else {
        let ui_s = island_sel(env, "userInfoDataInNewScene");
        let ui: id = msg_send(env, (nsd, ui_s));
        let (next, cur): (i32, i32) = if ui != nil {
            let next_s = island_sel(env, "nextQuestId");
            let cur_s = island_sel(env, "curQuestId");
            let next: i32 = msg_send(env, (ui, next_s));
            let cur: i32 = msg_send(env, (ui, cur_s));
            (next, cur)
        } else {
            (0, 0)
        };
        if next <= 0 {
            log!(
                "[MOLECHEAT] island: 读不到岛任务进度(userInfo 为空={} nextQuestId={}),沙原碎片退回全量兜底(不锁死)",
                ui == nil,
                next
            );
            (vec![31005, 31006, 31007, 31008], "读不到任务进度,全量兜底")
        } else {
            ISLAND_FRAG_BY_QUEST.store(true, O);
            let done = |n: i32| next > n && cur != n;
            let mut v = Vec::new();
            if done(81) {
                v.push(31005);
            }
            if done(83) {
                v.push(31007);
            }
            log_dbg!(
                "[MOLECHEAT] island: 沙原碎片按任务进度兜底 nextQuestId={} curQuestId={} → 候选 {:?}",
                next,
                cur,
                v
            );
            (v, "按岛任务 81/83 进度兜底")
        }
    };
    if ids.is_empty() {
        return;
    }
    let num_cls = env.objc.get_known_class("NSNumber", &mut env.mem);
    let nwi = island_sel(env, "numberWithInt:");
    let add_s = island_sel(env, "addObject:");
    let has_s = island_sel(env, "containsObject:");
    let mut added: Vec<i32> = Vec::new();
    for fid in ids {
        let num: id = msg_send(env, (num_cls, nwi, fid));
        let dup: bool = msg_send(env, (frags, has_s, num));
        if !dup {
            let _: () = msg_send(env, (frags, add_s, num));
            added.push(fid);
        }
    }
    // [扫描修 2026-09-15] F10-6 只在真的补进了碎片时打 log!(老档每次进岛碎片都已在,不再重复刷一行)。
    if !added.is_empty() {
        log!(
            "[MOLECHEAT] island: 补注入沙原地图碎片 {} 块 {:?}({},去重)",
            added.len(),
            added,
            mode
        );
    } else {
        log_dbg!("[MOLECHEAT] island: 沙原地图碎片无需补注入({})", mode);
    }
}

/// [P4-b 探险地图碎片持久化] 退岛把 NewSceneData.mapFragments_(玩家买到/已得的探险地图碎片 NSNumber 数组)
/// 归档存 island_fragments.dat。★为什么需要:mapFragments_ 不入 mapData 也不入 userinfo.dat(淘米设计成
/// 服务器权威 cmd addMapFragments/setModMapFragments 上行、纯内存),离线退岛即丢→玩家在建设庄园【买】的
/// 碎片(沙原 31006/31008、火山 31009/31011,可买;addNewObject2Map→addAdventureMapFragment 本地已加)下次进岛全没。
/// 空(0 个)不写文件(避免空壳坏档),与 save_island_map 一致。
/// [扫描修 2026-09-15] F10-6 返回落盘摘要供 island_flush 汇总;成功时逐文件日志降为 log_dbg!,ok=false 仍 log!。
fn save_island_fragments(env: &mut Environment) -> Option<String> {
    // [深扫修 2026-09-11] #7 坏档保护中 → 不写。
    // [审查修 2026-09-13] S1 先判保护位,置位时才取路径(常态零分配)。
    if (ISLAND_LOAD_FAILED.load(O) & ISLAND_FILE_FRAGMENTS) != 0 {
        let p = island_data_path(env, "island_fragments.dat");
        if island_save_blocked(env, p, ISLAND_FILE_FRAGMENTS, "island_fragments.dat") {
            return None;
        }
    }
    let nsd_cls = env.objc.get_known_class("NewSceneData", &mut env.mem);
    if nsd_cls == nil {
        return None;
    }
    let sh = env
        .objc
        .register_host_selector("sharedInstance".to_string(), &mut env.mem);
    let nsd: id = msg_send(env, (nsd_cls, sh));
    if nsd == nil {
        return None;
    }
    let frags_s = env
        .objc
        .register_host_selector("mapFragments".to_string(), &mut env.mem);
    let frags: id = msg_send(env, (nsd, frags_s));
    if frags == nil {
        return None;
    }
    let cnt_s = env
        .objc
        .register_host_selector("count".to_string(), &mut env.mem);
    let cnt: crate::mem::GuestUSize = msg_send(env, (frags, cnt_s));
    if cnt == 0 {
        return None;
    }
    let arch_cls = env.objc.get_known_class("NSKeyedArchiver", &mut env.mem);
    if arch_cls == nil {
        return None;
    }
    let arch_s = env
        .objc
        .register_host_selector("archivedDataWithRootObject:".to_string(), &mut env.mem);
    let data: id = msg_send(env, (arch_cls, arch_s, frags));
    if data == nil {
        return None;
    }
    let path = island_data_path(env, "island_fragments.dat");
    if path == nil {
        return None;
    }
    let write_s = env
        .objc
        .register_host_selector("writeToFile:atomically:".to_string(), &mut env.mem);
    let ok: bool = msg_send(env, (data, write_s, path, true));
    if ok {
        log_dbg!("[MOLECHEAT] island: 存盘 island_fragments.dat(碎片 count={} ok={})", cnt, ok);
    } else {
        ISLAND_SAVE_FAILED.store(true, O); // [2026-09-24 第四轮 K3 I6-5] 交给 island_flush 重新置脏并退避重试
        log!("[MOLECHEAT] island: 存盘 island_fragments.dat(碎片 count={} ok={})", cnt, ok);
    }
    Some(format!("存盘 island_fragments.dat(碎片 count={} ok={})", cnt, ok))
}

/// [P4-b 探险地图碎片持久化] 进岛读回 island_fragments.dat 里玩家买到的碎片,逐个并入 mapFragments_
/// (containsObject 去重,与 inject_sandgarden_fragments 同法,不发包)。坏档/无档=静默跳过(NSKeyedUnarchiver
/// 已有数值解码容错)。★注:沙原的 31005/31007 商店【不卖】(propertyHV 实证 shop_type=None,原版来源是岛任务 81/83)。
/// 本函数只负责【恢复买到的/已得的】;[2026-09-16] A1-02+A2-02 起 inject_sandgarden_fragments 只做兜底
/// (老档补齐 4 块,其余只补任务 81/83 已完成却缺的 31005/31007),规则见该函数注释。
/// [扫描修 2026-09-15] F1-3/F5-10 纠错:以前这里写成"火山必需",实为沙原碎片;火山 31010/31012 来自咖啡任务 16/17。
/// [2026-09-24 第四轮 K10 I5-03/I5-2/I4-01] 原版与离线都来自咖啡任务 16/17(离线任务链已复活,见 island_cafe_restore_and_offer),
///   领奖时经 addNewObject2Map:gift: 0x25c5b4 进 mapFragments_,本函数照常恢复。
fn load_island_fragments(env: &mut Environment) {
    let path = island_data_path(env, "island_fragments.dat");
    if path == nil {
        return;
    }
    let unarch_cls = env.objc.get_known_class("NSKeyedUnarchiver", &mut env.mem);
    if unarch_cls == nil {
        return;
    }
    let unarch_s = env
        .objc
        .register_host_selector("unarchiveObjectWithFile:".to_string(), &mut env.mem);
    let loaded: id = msg_send(env, (unarch_cls, unarch_s, path));
    if loaded == nil {
        // [深扫修 2026-09-11] #7 区分无档/坏档(坏档隔离或禁止覆盖)。
        island_note_load_failure(env, path, ISLAND_FILE_FRAGMENTS, "island_fragments.dat");
        return;
    }
    island_note_load_ok(ISLAND_FILE_FRAGMENTS);
    let cnt_s = env
        .objc
        .register_host_selector("count".to_string(), &mut env.mem);
    let n: crate::mem::GuestUSize = msg_send(env, (loaded, cnt_s));
    if n == 0 {
        return;
    }
    let nsd_cls = env.objc.get_known_class("NewSceneData", &mut env.mem);
    if nsd_cls == nil {
        return;
    }
    let sh = env
        .objc
        .register_host_selector("sharedInstance".to_string(), &mut env.mem);
    let nsd: id = msg_send(env, (nsd_cls, sh));
    if nsd == nil {
        return;
    }
    let frags_s = env
        .objc
        .register_host_selector("mapFragments".to_string(), &mut env.mem);
    let frags: id = msg_send(env, (nsd, frags_s));
    if frags == nil {
        return;
    }
    let oai = env
        .objc
        .register_host_selector("objectAtIndex:".to_string(), &mut env.mem);
    let has_s = env
        .objc
        .register_host_selector("containsObject:".to_string(), &mut env.mem);
    let add_s = env
        .objc
        .register_host_selector("addObject:".to_string(), &mut env.mem);
    let mut restored = 0i32;
    for i in 0..n {
        let num: id = msg_send(env, (loaded, oai, i));
        if num == nil {
            continue;
        }
        let dup: bool = msg_send(env, (frags, has_s, num));
        if !dup {
            let _: () = msg_send(env, (frags, add_s, num));
            restored += 1;
        }
    }
    if restored > 0 {
        log!(
            "[MOLECHEAT] island: 读回 island_fragments.dat 恢复 {} 个买到的碎片",
            restored
        );
    }
}

// ════════ [2026-09-24 第四轮 K10] 咖啡馆许愿任务链:三张状态表持久化 ════════
// 咖啡任务的全部状态挂在 NewSceneData 的三张本地表上(re.py ivar NewSceneData):
//   acceptedNotifyQusetListInLocal_(+124,元素 NSMutableDictionary{notifyQuestId, notifyQuestRequireThingsCount})、
//   unrewardNotifyQuestListInLocal_(+132,元素 NSMutableDictionary{notifyQuestId, unrewardObjectsListArr})、
//   finishedNotifyQuestListInLocal_(+140,元素 NSNumber)。
// 原版它们只靠上行包(-[NetworkManager updateLocalAcceptedNotifyQuestData]@0x224104 等)留在服务器,进岛由 1062 回包
// -[NewSceneCommand parseMapDataWithPackageData:atIndex:] 经三个本地入口灌回(0x22b0d8 addAcceptedNotifyQusetListInLocal:
// wihtFinishedRequireThingsCount: / 0x22b228 updateUnrewardNotifyQuest:andUnrewardObjectsIds: / 0x22b5e0
// addFinishedNotifyQuestWithQuestId:);回主村时 -[NewSceneData resetNewSceneDataExceptObjectData] 在 0x21e086/0x21e098/0x21e0aa
// 把三张表清空。离线没有这两头 → 接了的任务退岛即丢、完成的任务下次还能重接重复领奖。
// 这里用侧档 island_cafe.dat 充当「服务器那一份」:落盘在 island_flush(离岛出口早于 0x2543fe 的 reset,此刻表还满),
// 读回在 island_after_layout_ready(早于 CafeShop 两个 init 读 getAllShownNotifyQuestIds 算 hasQuest)。

/// [2026-09-24 第四轮 K10 I5-3] 咖啡馆许愿任务侧档(保护位 ISLAND_FILE_CAFE)。
/// 根字典:accepted / unreward / finished(即上面三张表原样归档)+ savedAt(落盘时刻 CFAbsoluteTime,仅诊断用)
/// + day(当天任务池日期 yyyymmdd)/ offered(当天下发的任务号 NSNumber 数组)
/// + rule(当天任务池的选品规则版本,见 CAFE_OFFER_RULE;[2026-09-25 第五轮 CAFE] 新增)。
const ISLAND_CAFE_FILE: &str = "island_cafe.dat";
/// cafeQuestHV.dat 共 17 条咖啡任务,ID 1..=17。
const CAFE_QUEST_MAX_ID: i32 = 17;
/// cafeQuestHV.dat 里 req_work(派遣摩尔打工)的任务:2/8/11/13/16/17。-[CafeQuestData initWithDict:] 0x36d4fc 把
/// req_work 解析成 questType 7;这类任务接取时 -[CafeQuest acceptWithQuestId:] 0x36c608 取 getCurrentServerTime 当
/// notifyQuestRequireThingsCount 存(开始时刻),-[CafeQuestData innerUpdate:]@0x36d7f0 用「现在 − 开始时刻 ≥ 所需秒数」判完成。
const CAFE_REQ_WORK_IDS: [i32; 6] = [2, 8, 11, 13, 16, 17];
/// 已接上限:-[NewSceneData addAcceptedNotifyQusetListInLocal:wihtFinishedRequireThingsCount:] 0x22050c
/// `cmp r0,#2 / bhi` 已有 3 条就拒绝。
const CAFE_ACCEPTED_MAX: usize = 3;
/// 本次进岛 island_cafe_restore_and_offer 是否已跑完。没跑过(在线、表未建好)就不落盘,免得拿空表盖掉玩家进度。
static CAFE_SESSION_READY: AtomicBool = AtomicBool::new(false);
/// [2026-09-25 第五轮 CAFE] 每天下发的咖啡任务条数上限(移植者规则;原版 1081 的下发规则只在服务器,不可考)。
/// 原版客户端对条数没有上限:1081 回包 -[NetworkManager parseWishQuestsList:pos:len:]@0x1c08c8 在 0x1c091a 读 u32 条数,
///   0x1c093c-0x1c0970 逐条 addNotifyQuestList: 不封顶;-[CafeQuestItem numberOfCellsInTableView:]@0x370044 = values_.count,
///   是可滚动表格(initVtable: 0x36e44c 表高 = 单元格高 × 3.6(iPad,常量 0x36e658)/ 2.9 / 2.7(iPhone),多出的行滚动显示)。
/// 第四轮取「每天 3 条」;本轮按用户给的另一选项「逆向核实原版客户端能显示的上限」改为一次列出全部未接任务。理由:
///   原版不能放弃已接任务(deleteAcceptedNotifyQusetFromLocalList: 唯一引用 0x36cd80 在 finishCafeQuestWithId: 里),
///   已接上限 3 条(0x22050c),接取不查等级(checkCanAcceptCafeQuestWithQuestId:@0x36b950);而任务 3/4/10/15/7/9 要买的
///   物品有主庄园等级锁(Lv26/24/24/22/20/20,getLockType4Object: 0x21ebd2),1/14/12 要收的产品只出自雪糕/快餐/西点店
///   (30102/30103/30104,Lv20/21/24)。按号每天只给 3 条时,这些暂时做不了的任务会长期占住当天名额和已接位置,咖啡馆停摆,
///   火山碎片 31010/31012 的唯一来源 16/17 要到约 Lv22~24 才轮得到。全部列出后玩家挑能做的接,不会卡死。
/// 要改回每天 3 条只需把这里改成 3(同时把 CAFE_OFFER_RULE 加 1,让当天按旧条数选好的池子作废重选)。
const CAFE_DAILY_OFFER: usize = CAFE_QUEST_MAX_ID as usize;
/// 当前任务池对应的日期(yyyymmdd,北京时间日界)与当天下发的任务号位图(bit N = 任务 N)。
/// 随 island_cafe.dat 的 day / offered 键往返,保证同一天无论进出岛几次、重启几次,下发的都是同一份。
static CAFE_OFFER_DAY: AtomicU32 = AtomicU32::new(0);
static CAFE_OFFER_MASK: AtomicU32 = AtomicU32::new(0);
/// 任务号 1..=17 对应的全部合法位。
const CAFE_OFFER_MASK_ALL: u32 = ((1u32 << (CAFE_QUEST_MAX_ID + 1)) - 1) & !1;
/// [2026-09-25 第五轮 CAFE] 出题顺序(用户 2026-09-25 拍板「按顺序出题、剧情连贯」:任务号升序,只把 13 挪到 16/17 之后)。
/// 从不在已接/待领奖/已完成三张表里的任务中,
/// 按此顺序取前 CAFE_DAILY_OFFER 条,并按此顺序逐条 addNotifyQuestList:(0x22014e addObject: 追加进 +120);
/// getAllShownNotifyQuestIds@0x222990 先枚举 +120(0x2229fa)再接已接(0x222aea)/待领奖(0x222bbe),不排序,
/// 所以咖啡馆列表里未接任务按这里的顺序排,已接/待领奖排在它们后面。
/// 13 放到最后的依据:zh-Hans cafeQuest_descriptionHV 的剧情是 16(火山区域开发出来、碎片散落岛上)→ 17(火山地图由四块碎片
/// 组成、再去找)→ 13(只找到两张、另外两块在商店里);31010/31012 是 16/17 的奖励,31009/31011 是商店货。
/// 全部列出时改这一行只改列表顺序、不改选中的集合;改回每天 N 条时它决定先出哪几条。改动时把 CAFE_OFFER_RULE 加 1。
/// 必须是 1..=17 的一个排列(下面的编译期检查保证),否则会漏发或重复下发。
const CAFE_OFFER_ORDER: [i32; CAFE_QUEST_MAX_ID as usize] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 14, 15, 16, 17, 13];
const _: () = {
    let mut seen = 0u32;
    let mut i = 0;
    while i < CAFE_OFFER_ORDER.len() {
        let q = CAFE_OFFER_ORDER[i];
        assert!(q >= 1 && q <= CAFE_QUEST_MAX_ID, "CAFE_OFFER_ORDER 里有越界的任务号");
        assert!(seen & (1u32 << q) == 0, "CAFE_OFFER_ORDER 里有重复的任务号");
        seen |= 1u32 << q;
        i += 1;
    }
    assert!(seen == CAFE_OFFER_MASK_ALL, "CAFE_OFFER_ORDER 必须是 1..=17 的排列");
};
/// [2026-09-25 第五轮 CAFE] island_cafe.dat 的 rule 键:当天任务池是按哪版选品规则选的。3 = 按 CAFE_OFFER_ORDER(剧情顺序)取前
/// CAFE_DAILY_OFFER 条(改顺序或条数时加 1)。缺这个键 = 第四轮按天轮转选的池子:读回时作废 day/offered 按新规则重选
/// (一次性;升级当天若旧池里已有任务做完,重选后当天可接的会比原先的份额多)。
/// 老档若已被第四轮开过新一轮(已完成表被 cleanAllFinishedNotifyQuestList 清空),没有记录可追溯,不处理,会按新规则再出一遍。
const CAFE_OFFER_RULE: i32 = 3;

/// 北京时间(UTC+8)日界的 yyyymmdd。与 mole_activity 的 daily_day_key(每日任务选题种子)
/// 同一口径:unix 秒 + 28800 后按 86400 取整,再用 Howard Hinnant civil_from_days 拆年月日(那两个函数在 mole_activity
/// 里是私有的,本包只许改本文件,这里按同一算法复刻)。now_cf 为 CFAbsoluteTime(含开发者时间旅行偏移)。
/// [2026-09-25 第五轮 CAFE] 选品不再按天数轮转,只留 yyyymmdd(当天任务池的日期键)。
fn cafe_day_key(now_cf: f64) -> u32 {
    let cf = if now_cf.is_finite() { now_cf } else { 0.0 };
    let unix = cf.floor() as i64 + 978_307_200;
    let days = (unix + 28_800).div_euclid(86_400);
    let z = days + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let y = y + if m <= 2 { 1 } else { 0 };
    (y.max(0) as u32) * 10_000 + m * 100 + d
}

/// [2026-09-25 第五轮 CAFE] 当天的咖啡任务选品(移植者规则:原版 1081 的规则只在服务器、不可考,顺序由用户拍板)。
/// 按 CAFE_OFFER_ORDER 取前 CAFE_DAILY_OFFER 条不在已接/待领奖/已完成表里的任务号。17 条全部完成时返回空、不再开新一轮,
/// 咖啡馆走原版空池分支(见 island_cafe_restore_and_offer 后半段注释)。取代第四轮的 cafe_rotate_pick(按天轮转)。
fn cafe_ordered_pick(taken: &[i32]) -> Vec<i32> {
    CAFE_OFFER_ORDER
        .iter()
        .copied()
        .filter(|q| !taken.contains(q))
        .take(CAFE_DAILY_OFFER)
        .collect()
}

/// 读活表里的任务号:已接/待领奖是字典(notifyQuestId),已完成是 NSNumber。
fn cafe_live_ids(env: &mut Environment, arr: id, dict_elems: bool) -> Vec<i32> {
    let mut out = Vec::new();
    for o in cafe_array_items(env, arr) {
        let q = if dict_elems {
            cafe_entry_id(env, o)
        } else {
            cafe_int(env, o)
        };
        if let Some(q) = q {
            out.push(q);
        }
    }
    out
}

/// NSArray 的全部元素;不是数组(含 nil)返回空。
fn cafe_array_items(env: &mut Environment, arr: id) -> Vec<id> {
    if arr == nil || !crate::mole_items::is_kind_of(env, arr, "NSArray") {
        return Vec::new();
    }
    let cnt_s = island_sel(env, "count");
    let n: crate::mem::GuestUSize = msg_send(env, (arr, cnt_s));
    let oai = island_sel(env, "objectAtIndex:");
    let mut out = Vec::with_capacity(n as usize);
    for i in 0..n {
        let o: id = msg_send(env, (arr, oai, i));
        out.push(o);
    }
    out
}

/// NSNumber → intValue;不是 NSNumber(含 nil)返回 None,不给坏档里的异类对象发 intValue。
fn cafe_int(env: &mut Environment, obj: id) -> Option<i32> {
    if obj == nil || !crate::mole_items::is_kind_of(env, obj, "NSNumber") {
        return None;
    }
    let s = island_sel(env, "intValue");
    let v: i32 = msg_send(env, (obj, s));
    Some(v)
}

/// dict[key](dict 须已确认是 NSDictionary)。
fn cafe_dict_get(env: &mut Environment, dict: id, key: &'static str) -> id {
    let k = crate::frameworks::foundation::ns_string::get_static_str(env, key);
    let s = island_sel(env, "objectForKey:");
    msg_send(env, (dict, s, k))
}

/// 本地表元素(字典)里的 notifyQuestId;不是字典或 id 越界返回 None。
fn cafe_entry_id(env: &mut Environment, entry: id) -> Option<i32> {
    if !crate::mole_items::is_kind_of(env, entry, "NSDictionary") {
        return None;
    }
    let v = cafe_dict_get(env, entry, "notifyQuestId");
    cafe_int(env, v).filter(|q| (1..=CAFE_QUEST_MAX_ID).contains(q))
}

/// [2026-09-24 第四轮 K10 I5-3/I8-2] 进岛读回 island_cafe.dat,经原版 1062 回包用的同一组本地入口灌回三张表。
/// 挂在 island_after_layout_ready(读档岛/默认岛两条分支都会调),时序早于 CafeShop 两个 init。
/// · 无档 → 不动内存里的表(正常离线首进岛,表本来就是空的);坏档 → island_sidecar_load 负责隔离/保护位,同样不动;
/// · 读到档:先用原版清表方法 cleanAcceptedOldNotifyQuestList@0x220a3c / cleanAllUnrewardNotifyQuestList@0x221e10 /
///   cleanAllFinishedNotifyQuestList@0x22251c(removeAllObjects,数组本体不换),再逐条走
///   addFinishedNotifyQuestWithQuestId:@0x22219c(v12@0:4i8)、updateUnrewardNotifyQuest:andUnrewardObjectsIds:@0x2218e8
///   (v16@0:4i8@12,方法内部新建可变字典 + addObjectsFromArray: 拷一份可变数组)、addAcceptedNotifyQusetListInLocal:
///   wihtFinishedRequireThingsCount:@0x220478(c16@0:4i8L12,方法内部新建可变字典)。元素全由原版方法重建成可变容器,
///   之后 modAcceptNotifyQuestData:withRequireThingsCount:@0x220d08 / updateUnrewardNotifyQuest:andCurrentRewardObjectID:
///   @0x2212f0 对元素 setObject:forKey: 都安全,不依赖解档出来的容器是否可变。
/// · 校验:任务号 1..=17;同一任务只留状态最靠后的一张表(已完成 > 待领奖 > 已接,对应原版迁移方向);待领奖物品表
///   必须是非空的 NSNumber 数组(空表在 0x22195a 走 deleteUnrewardNotifyQuest:@0x221104,它只在表里找到同号时才
///   removeObject:+addFinishedNotifyQuestWithQuestId:(0x221250/0x221280);刚清过的表里找不到 → 原版等于什么也不做,
///   这里直接丢弃,结果一致);已接最多 3 条。
/// · req_work 任务的开始时刻若比现在晚 60 秒以上(时间旅行偏移不落盘、回拨过系统时钟),夹到现在,免得倒计时卡住。
///   [复核修 2026-09-24 K10] 开始时刻 <1(档里缺键 / 手改档 / 坏值)同样夹到现在:-[CafeQuestData innerUpdate:] 0x36d87a
///   `cmp r0,#1 / blt` 小于 1 永不判完成,而 -[CafeQuest minusNeededWorkers] 0x36cf98 对已接(状态 2)打工任务每次进岛
///   都扣人手 → 任务与 1 个工人被永久占住。其它类型的进度计数为负时按 0(`L` 参数,负值会被当成超大无符号数)。
/// · 三个「服务器已有记录」旗标照 1062 回包写 1(0x22b948 / 0x22baac / 0x22bb76 均为 `movs r2,#1`)。旗标只有
///   updateLocal*NotifyQuestData 用来选上行包是 add 还是 setMod(selref 各 1 处,ivar 无其它直读),离线上行包被吞,不影响玩法。
/// [2026-09-24 第四轮 K10 I2-02/I5-02/I5-1] 读回之后紧接着本地等价下发 1081 许愿任务池,见函数后半段注释。
/// 在线(network_access)不做:由私服 1062/1081 原版下发。
fn island_cafe_restore_and_offer(env: &mut Environment) {
    CAFE_SESSION_READY.store(false, O);
    if env.options.network_access {
        return;
    }
    let nsd_cls = env.objc.get_known_class("NewSceneData", &mut env.mem);
    if nsd_cls == nil {
        return;
    }
    let sh = island_sel(env, "sharedInstance");
    let nsd: id = msg_send(env, (nsd_cls, sh));
    if nsd == nil {
        return;
    }
    // 三个 getter(0x223dc4/0x223de4/0x223e04)裸取 ivar,返回 -[NewSceneData init] 0x2192ac/0x2192da/0x219308 建好的本体。
    let g_acc = island_sel(env, "acceptedNotifyQusetListInLocal");
    let g_unr = island_sel(env, "unrewardNotifyQuestListInLocal");
    let g_fin = island_sel(env, "finishedNotifyQuestListInLocal");
    let acc: id = msg_send(env, (nsd, g_acc));
    let unr: id = msg_send(env, (nsd, g_unr));
    let fin: id = msg_send(env, (nsd, g_fin));
    if acc == nil || unr == nil || fin == nil {
        log!("[MOLECHEAT] island: 咖啡馆许愿任务:NewSceneData 的本地任务表还没建好(nil),本次不读档也不落盘");
        return;
    }
    let root = island_sidecar_load(env, ISLAND_CAFE_FILE, ISLAND_FILE_CAFE);
    // 当天任务池的日期与位图:只信档里的(无档/坏档 = 0 → 按今天重新选,见下半段)。
    let mut offer_day = 0u32;
    let mut offer_mask = 0u32;
    if root != nil && !crate::mole_items::is_kind_of(env, root, "NSDictionary") {
        log!("[MOLECHEAT] island: island_cafe.dat 根对象不是字典,按无档处理(不动内存里的咖啡任务表)");
    } else if root != nil {
        let now = now_cf_secs().max(0.0);
        let dv = cafe_dict_get(env, root, "day");
        offer_day = cafe_int(env, dv).filter(|&v| v > 0).map_or(0, |v| v as u32);
        let offered = cafe_dict_get(env, root, "offered");
        for o in cafe_array_items(env, offered) {
            if let Some(q) = cafe_int(env, o) {
                if (1..=CAFE_QUEST_MAX_ID).contains(&q) {
                    offer_mask |= 1u32 << q;
                }
            }
        }
        // [2026-09-25 第五轮 CAFE] 没有 rule 键(或版本不同)的档,任务池是第四轮按天轮转选的(可能 16/17 排在 13 前面):
        //   作废 day/offered,下面按剧情顺序重选。已接/待领奖/已完成三张表照常读回,不受影响。
        let rv = cafe_dict_get(env, root, "rule");
        if cafe_int(env, rv) != Some(CAFE_OFFER_RULE) && (offer_day != 0 || offer_mask != 0) {
            log!(
                "[MOLECHEAT] island: island_cafe.dat 里的任务池(日期 {},位图 {:#x})是旧版选品规则选的,作废,按剧情顺序重选",
                offer_day,
                offer_mask
            );
            offer_day = 0;
            offer_mask = 0;
        }
        // 已完成
        let mut fin_ids: Vec<i32> = Vec::new();
        let fin_arr = cafe_dict_get(env, root, "finished");
        for o in cafe_array_items(env, fin_arr) {
            if let Some(q) = cafe_int(env, o) {
                if (1..=CAFE_QUEST_MAX_ID).contains(&q) && !fin_ids.contains(&q) {
                    fin_ids.push(q);
                }
            }
        }
        // 待领奖
        let mut unr_entries: Vec<(i32, Vec<i32>)> = Vec::new();
        let mut dropped = 0u32;
        let unr_arr = cafe_dict_get(env, root, "unreward");
        for o in cafe_array_items(env, unr_arr) {
            let Some(q) = cafe_entry_id(env, o) else {
                dropped += 1;
                continue;
            };
            if fin_ids.contains(&q) || unr_entries.iter().any(|e| e.0 == q) {
                dropped += 1;
                continue;
            }
            let list = cafe_dict_get(env, o, "unrewardObjectsListArr");
            let items = cafe_array_items(env, list);
            let mut objs: Vec<i32> = Vec::with_capacity(items.len());
            for it in items {
                if let Some(v) = cafe_int(env, it) {
                    objs.push(v);
                } else {
                    objs.clear();
                    break;
                }
            }
            if objs.is_empty() {
                dropped += 1;
                continue;
            }
            unr_entries.push((q, objs));
        }
        // 已接
        let mut acc_entries: Vec<(i32, i32)> = Vec::new();
        let mut clamped = 0u32;
        let acc_arr = cafe_dict_get(env, root, "accepted");
        for o in cafe_array_items(env, acc_arr) {
            let Some(q) = cafe_entry_id(env, o) else {
                dropped += 1;
                continue;
            };
            if fin_ids.contains(&q)
                || unr_entries.iter().any(|e| e.0 == q)
                || acc_entries.iter().any(|e| e.0 == q)
                || acc_entries.len() >= CAFE_ACCEPTED_MAX
            {
                dropped += 1;
                continue;
            }
            let cv = cafe_dict_get(env, o, "notifyQuestRequireThingsCount");
            let mut cnt = cafe_int(env, cv).unwrap_or(0);
            if CAFE_REQ_WORK_IDS.contains(&q) {
                if cnt < 1 || (cnt as f64) > now + 60.0 {
                    cnt = now.min(i32::MAX as f64).max(1.0) as i32;
                    clamped += 1;
                }
            } else if cnt < 0 {
                cnt = 0;
            }
            acc_entries.push((q, cnt));
        }
        // 先清表(原版方法),再走原版 1062 同款入口逐条灌回。
        for name in [
            "cleanAcceptedOldNotifyQuestList",
            "cleanAllUnrewardNotifyQuestList",
            "cleanAllFinishedNotifyQuestList",
        ] {
            let s = island_sel(env, name);
            let _: () = msg_send(env, (nsd, s));
        }
        let add_fin = island_sel(env, "addFinishedNotifyQuestWithQuestId:");
        for &q in &fin_ids {
            let _: () = msg_send(env, (nsd, add_fin, q));
        }
        let num_cls = env.objc.get_known_class("NSNumber", &mut env.mem);
        let nwi = island_sel(env, "numberWithInt:");
        let add_obj = island_sel(env, "addObject:");
        let upd_unr = island_sel(env, "updateUnrewardNotifyQuest:andUnrewardObjectsIds:");
        for (q, objs) in &unr_entries {
            let arr = island_alloc_init(env, "NSMutableArray");
            if arr == nil {
                continue;
            }
            for &v in objs {
                let n: id = msg_send(env, (num_cls, nwi, v));
                let _: () = msg_send(env, (arr, add_obj, n));
            }
            let _: () = msg_send(env, (nsd, upd_unr, *q, arr));
            // 原方法把内容 addObjectsFromArray: 拷进自己新建的数组,这份 +1 用完即放。
            release(env, arr);
        }
        let add_acc = island_sel(env, "addAcceptedNotifyQusetListInLocal:wihtFinishedRequireThingsCount:");
        for &(q, cnt) in &acc_entries {
            let ok: bool = msg_send(env, (nsd, add_acc, q, cnt as u32));
            if !ok {
                log!("[MOLECHEAT] island: 咖啡任务 {} 回灌已接表被原版拒绝(已满 3 条或重复)", q);
            }
        }
        for name in [
            "setHasAcceptedNotifyQusetYetFlag:",
            "setExistUnrewardNotifyQuests:",
            "setHasFinishedNotifyQusetYetFlag:",
        ] {
            let s = island_sel(env, name);
            let _: () = msg_send(env, (nsd, s, true));
        }
        log!(
            "[MOLECHEAT] island: 读回 island_cafe.dat 咖啡馆许愿任务 → 已接 {:?} / 待领奖 {:?} / 已完成 {:?}(丢弃坏条目 {} 条,打工开始时刻夹回现在 {} 条)",
            acc_entries,
            unr_entries.iter().map(|e| e.0).collect::<Vec<i32>>(),
            fin_ids,
            dropped,
            clamped
        );
    }
    // ── [2026-09-24 第四轮 K10 I2-02/I5-02/I5-1] 本地等价下发 1081 许愿任务池 ──
    // 病根:-[CafeShop processTouched]@0x36dda8 在 0x36de28 ldrb 直读 hasQuest(+345),为 0 就弹「NOT_HAVE_CAFE_QUEST」;hasQuest
    //   只在两个 init 按 [[NewSceneData sharedInstance] getAllShownNotifyQuestIds].count 算一次(0x36db48/0x36dc76 取表、
    //   0x36db58/0x36dc86 count、0x36db78/0x36dca6 strb),
    //   而 getAllShownNotifyQuestIds@0x222990 只并集 notifyQuestListFromServer_(+120)与已接/待领奖两张表;+120 唯一的写入口
    //   -[NewSceneData addNotifyQuestList:]@0x21fe54 只被 1081 回包 -[NetworkManager parseWishQuestsList:pos:len:] 0x1c0962 调用
    //   (请求方 getWishQuestList 在 LoadingHoliday updateLoading: 0x252eaa 发,离线被吞)→ 咖啡馆永远没有任务,
    //   CafeQuest acceptWithQuestId: 0x36bf1e 的 questType==1 门也永远过不去。
    // 做法:补回包,不拦 getter。照 parseWishQuestsList 的写法对每个任务号调一次 addNotifyQuestList:(签名 v12@0:4i8,参数是
    //   int 任务号不是数组;方法内部 0x21fecc/0x21ff96/0x22005e 自己跳过已在已完成/已接/待领奖三表里的号,0x220136 numberWithInt:
    //   后 addObject: 进 +120)。之后接取→已接→完成→待领奖→领奖→已完成全走原版。
    // [2026-09-25 第五轮 CAFE] 选品(移植者规则,原版 1081 规则只在服务器、不可考):按剧情顺序(CAFE_OFFER_ORDER:任务号升序、
    //   13 在 16/17 之后)取未接、未待领奖、未完成的任务,条数见 CAFE_DAILY_OFFER(用户 2026-09-25 拍板,见 cafe_ordered_pick)。
    // 17 条全部完成后不再开新一轮:原版 cleanAllFinishedNotifyQuestList@0x22251c 唯一的调用点是回主村 reset(0x21e0aa),
    //   侧档在那次 reset 之前落盘,等价于服务器永不重置已完成表(第四轮在这里主动调它开新一轮、经验和摩尔豆可再领,已删)。
    // 候选为空时不调 addNotifyQuestList:,+120 为空,和服务器回空 1081(parseWishQuestsList 0x1c091e 条数 0 直接返回)同一状态。
    //   getAllShownNotifyQuestIds 只剩已接/待领奖;两者也空时 CafeShop 两个 init 记 hasQuest=0(0x36db78/0x36dca6),
    //   AlarmFlag(0xbfbd8 取 hasQuest,0xbfc04 选图)挂 cafe_quest_no.png,点击时 processTouched 0x36de2c beq → 0x36de72 取
    //   NOT_HAVE_CAFE_QUEST(「暂时没有需要帮忙完成的心愿哦。」)经 MessageBox 0x36deba 弹出;领完最后一份奖励时
    //   minusGiftOfShowGiftsList: 0x36e0c2 把 hasQuest 清 0 并重建标记。这一整条是原版分支,宿主不弹框也不拦截。
    // 守卫:cafeQuestData_(+88,loadFileWithType:andSceneId: 在 sceneId==10 时 0x21e2ee 无条件加载)不足 17 条不下发,
    //   免得 getCafeQuestDataWithId: 取不到数据;已有的 day/offered 照存(第四轮老档已在读档处作废为 0),下次再下发。
    let cqd_s = island_sel(env, "cafeQuestData");
    let cqd: id = msg_send(env, (nsd, cqd_s));
    let cnt_s = island_sel(env, "count");
    let n_def: crate::mem::GuestUSize = if cqd != nil {
        msg_send(env, (cqd, cnt_s))
    } else {
        0
    };
    if n_def as i32 != CAFE_QUEST_MAX_ID {
        log!(
            "[MOLECHEAT] island: 咖啡馆许愿任务池:cafeQuestData 只有 {} 条(应为 {}),表未加载好,本次不下发",
            n_def,
            CAFE_QUEST_MAX_ID
        );
        CAFE_OFFER_DAY.store(offer_day, O);
        CAFE_OFFER_MASK.store(offer_mask, O);
        CAFE_SESSION_READY.store(true, O);
        return;
    }
    let ymd = cafe_day_key(now_cf_secs());
    // 17 条是否已全部完成,只用于日志(不再调 cleanAllFinishedNotifyQuestList 开新一轮)。
    let fin_now = cafe_live_ids(env, fin, false);
    let all_done = (1..=CAFE_QUEST_MAX_ID).all(|q| fin_now.contains(&q));
    // 同一天沿用已选:当天已接或已完成的号由 addNotifyQuestList: 在 0x21fecc/0x21ff96/0x22005e 自己跳过。
    let reuse = offer_day == ymd && (offer_mask & !CAFE_OFFER_MASK_ALL) == 0;
    if !reuse {
        let mut taken = cafe_live_ids(env, acc, true);
        taken.extend(cafe_live_ids(env, unr, true));
        taken.extend(fin_now.iter().copied());
        offer_mask = cafe_ordered_pick(&taken)
            .into_iter()
            .fold(0u32, |m, q| m | (1u32 << q));
        offer_day = ymd;
    }
    CAFE_OFFER_DAY.store(offer_day, O);
    CAFE_OFFER_MASK.store(offer_mask, O);
    // 先用原版 cleanOldNotifyQuestList@0x2201cc 清 +120(原版回主村 reset 0x21e074 也清它;这里只为同一会话重复调用时幂等,
    //   addNotifyQuestList: 自己不查 +120 里的重复),再逐个下发。
    let clean_old = island_sel(env, "cleanOldNotifyQuestList");
    let _: () = msg_send(env, (nsd, clean_old));
    let add_s = island_sel(env, "addNotifyQuestList:");
    // [2026-09-25 第五轮 CAFE] 按 CAFE_OFFER_ORDER 的顺序下发(不是按位图从小到大):addNotifyQuestList: 在 0x22014e addObject:
    //   追加进 +120,咖啡馆列表的未接部分就按这个顺序排。换成剧情顺序时列表顺序也跟着变,不只影响选哪几条。
    let offered: Vec<i32> = CAFE_OFFER_ORDER
        .iter()
        .copied()
        .filter(|&q| offer_mask & (1u32 << q) != 0)
        .collect();
    for &q in &offered {
        let _: () = msg_send(env, (nsd, add_s, q));
    }
    let srv_s = island_sel(env, "notifyQuestListFromServer");
    let srv: id = msg_send(env, (nsd, srv_s));
    let pool = cafe_live_ids(env, srv, false);
    let shown_s = island_sel(env, "getAllShownNotifyQuestIds");
    let shown: id = msg_send(env, (nsd, shown_s));
    let n_shown: crate::mem::GuestUSize = if shown != nil {
        msg_send(env, (shown, cnt_s))
    } else {
        0
    };
    let rule_desc = if CAFE_DAILY_OFFER >= CAFE_QUEST_MAX_ID as usize {
        "按剧情顺序列出全部未接任务".to_string()
    } else {
        format!("按剧情顺序每天 {} 条", CAFE_DAILY_OFFER)
    };
    log!(
        "[MOLECHEAT] island: 咖啡馆许愿任务池(本地等价 1081,日期 {}{})→ 今日任务 {:?},可接 {:?},咖啡馆可见 {} 条{}({},为移植者规则,非原版数据)",
        ymd,
        if reuse { ",沿用当天已选" } else { ",按剧情顺序新选" },
        offered,
        pool,
        n_shown,
        if all_done { ";17 条已全部完成,任务池保持为空,咖啡馆照原版空池表现" } else { "" },
        rule_desc
    );
    CAFE_SESSION_READY.store(true, O);
}

/// [2026-09-24 第四轮 K10 I5-3/I8-2] 咖啡馆三张表落盘到 island_cafe.dat,挂在 island_flush_extras。
/// 只在岛上、离线、且本次进岛已跑过 island_cafe_restore_and_offer 时写(离岛出口在 startNewSceneFrom 10→1 前置臂,
/// 早于 LoadingMainVillage 0x2543fe 的 reset,此刻三张表还满)。三张活表原样放进根字典归档(与 npcs 同一做法),
/// 根字典是本函数 +1,归档后放掉。坏档保护由 island_sidecar_save 按 ISLAND_FILE_CAFE 位处理。
/// [2026-09-25 第五轮 CAFE] 另写 rule 键(CAFE_OFFER_RULE),标明 day/offered 是按哪版选品规则选的;老版本读新档会忽略它。
fn island_cafe_flush(env: &mut Environment) -> Option<String> {
    if env.options.network_access || !ON_ISLAND.load(O) || !CAFE_SESSION_READY.load(O) {
        return None;
    }
    let nsd_cls = env.objc.get_known_class("NewSceneData", &mut env.mem);
    if nsd_cls == nil {
        return None;
    }
    let sh = island_sel(env, "sharedInstance");
    let nsd: id = msg_send(env, (nsd_cls, sh));
    if nsd == nil {
        return None;
    }
    let g_acc = island_sel(env, "acceptedNotifyQusetListInLocal");
    let g_unr = island_sel(env, "unrewardNotifyQuestListInLocal");
    let g_fin = island_sel(env, "finishedNotifyQuestListInLocal");
    let acc: id = msg_send(env, (nsd, g_acc));
    let unr: id = msg_send(env, (nsd, g_unr));
    let fin: id = msg_send(env, (nsd, g_fin));
    if acc == nil || unr == nil || fin == nil {
        return None;
    }
    let root = island_alloc_init(env, "NSMutableDictionary");
    if root == nil {
        return None;
    }
    let sfk = island_sel(env, "setObject:forKey:");
    for (key, arr) in [("accepted", acc), ("unreward", unr), ("finished", fin)] {
        let k = crate::frameworks::foundation::ns_string::get_static_str(env, key);
        let _: () = msg_send(env, (root, sfk, arr, k));
    }
    let num_cls = env.objc.get_known_class("NSNumber", &mut env.mem);
    // [2026-09-24 第四轮 K10 I2-02/I5-02] 当天任务池的日期与任务号,保证同一天重进岛/重启下发同一份。
    {
        let nwi = island_sel(env, "numberWithInt:");
        let day_num: id = msg_send(env, (num_cls, nwi, CAFE_OFFER_DAY.load(O) as i32));
        let k = crate::frameworks::foundation::ns_string::get_static_str(env, "day");
        let _: () = msg_send(env, (root, sfk, day_num, k));
        let offered = island_alloc_init(env, "NSMutableArray");
        if offered != nil {
            let add_obj = island_sel(env, "addObject:");
            let mask = CAFE_OFFER_MASK.load(O);
            for q in 1..=CAFE_QUEST_MAX_ID {
                if mask & (1u32 << q) != 0 {
                    let n: id = msg_send(env, (num_cls, nwi, q));
                    let _: () = msg_send(env, (offered, add_obj, n));
                }
            }
            let k = crate::frameworks::foundation::ns_string::get_static_str(env, "offered");
            let _: () = msg_send(env, (root, sfk, offered, k));
            release(env, offered);
        }
        // [2026-09-25 第五轮 CAFE] 选品规则版本,读回时不一致就作废 day/offered 重选(见 CAFE_OFFER_RULE)。
        let rule_num: id = msg_send(env, (num_cls, nwi, CAFE_OFFER_RULE));
        let k = crate::frameworks::foundation::ns_string::get_static_str(env, "rule");
        let _: () = msg_send(env, (root, sfk, rule_num, k));
    }
    let nwd = island_sel(env, "numberWithDouble:");
    let saved_at: id = msg_send(env, (num_cls, nwd, now_cf_secs()));
    let k = crate::frameworks::foundation::ns_string::get_static_str(env, "savedAt");
    let _: () = msg_send(env, (root, sfk, saved_at, k));
    let cnt_s = island_sel(env, "count");
    let na: crate::mem::GuestUSize = msg_send(env, (acc, cnt_s));
    let nu: crate::mem::GuestUSize = msg_send(env, (unr, cnt_s));
    let nf: crate::mem::GuestUSize = msg_send(env, (fin, cnt_s));
    let res = island_sidecar_save(env, ISLAND_CAFE_FILE, ISLAND_FILE_CAFE, root);
    release(env, root);
    res.map(|s| format!("{}[咖啡任务 已接 {} 待领奖 {} 已完成 {}]", s, na, nu, nf))
}

/// [2026-09-24 第四轮 K10 I5-3] 岛档计时快进:island_cafe.dat 里已接 req_work 任务的开始时刻回拨 secs 秒
/// (等价于这段时间已经流逝)。由 K4 的 island_ff_extras 在主村、离线、不在岛会话时调用;在岛上不做(活表才是权威,
/// 下一次落盘会盖掉侧档)。开始时刻最小夹到 1:-[CafeQuestData innerUpdate:] 0x36d87a `cmp r0,#1 / blt` 小于 1 不判完成。
/// 解档出来的根字典/元素是自动释放对象,这里 mutableCopy(+1)后改、存、放,不改原对象。
fn island_cafe_ff(env: &mut Environment, secs: f64) {
    if env.options.network_access || ON_ISLAND.load(O) || !(secs > 0.0) {
        return;
    }
    let root = island_sidecar_load(env, ISLAND_CAFE_FILE, ISLAND_FILE_CAFE);
    if root == nil || !crate::mole_items::is_kind_of(env, root, "NSDictionary") {
        return;
    }
    let acc_arr = cafe_dict_get(env, root, "accepted");
    let items = cafe_array_items(env, acc_arr);
    if items.is_empty() {
        return;
    }
    let new_acc = island_alloc_init(env, "NSMutableArray");
    if new_acc == nil {
        return;
    }
    let add_obj = island_sel(env, "addObject:");
    let mcopy = island_sel(env, "mutableCopy");
    let sfk = island_sel(env, "setObject:forKey:");
    let num_cls = env.objc.get_known_class("NSNumber", &mut env.mem);
    let nwi = island_sel(env, "numberWithInt:");
    let key_cnt = crate::frameworks::foundation::ns_string::get_static_str(env, "notifyQuestRequireThingsCount");
    let mut shifted: Vec<i32> = Vec::new();
    for o in items {
        if let Some(q) = cafe_entry_id(env, o) {
            let cv = cafe_dict_get(env, o, "notifyQuestRequireThingsCount");
            if let Some(start) = cafe_int(env, cv) {
                if CAFE_REQ_WORK_IDS.contains(&q) && start >= 1 {
                    let copy: id = msg_send(env, (o, mcopy));
                    if copy != nil {
                        let nv = ((start as f64) - secs).max(1.0) as i32;
                        let n: id = msg_send(env, (num_cls, nwi, nv));
                        let _: () = msg_send(env, (copy, sfk, n, key_cnt));
                        let _: () = msg_send(env, (new_acc, add_obj, copy));
                        release(env, copy);
                        shifted.push(q);
                        continue;
                    }
                }
            }
        }
        let _: () = msg_send(env, (new_acc, add_obj, o));
    }
    if shifted.is_empty() {
        release(env, new_acc);
        return;
    }
    let root2: id = msg_send(env, (root, mcopy));
    if root2 == nil {
        release(env, new_acc);
        return;
    }
    let k = crate::frameworks::foundation::ns_string::get_static_str(env, "accepted");
    let _: () = msg_send(env, (root2, sfk, new_acc, k));
    release(env, new_acc);
    let res = island_sidecar_save(env, ISLAND_CAFE_FILE, ISLAND_FILE_CAFE, root2);
    release(env, root2);
    log!(
        "[MOLECHEAT] island: 快进 {} 秒 → island_cafe.dat 已接打工任务 {:?} 开始时刻回拨({})",
        secs,
        shifted,
        res.unwrap_or_else(|| "未写盘".to_string())
    );
}

/// [P5 地基] 确保 NewSceneData.userInfoDataInNewScene 存在 —— NPC(createAllNpcs)/任务(NewSceneQuest)/
/// 剧情(NewSceneStory)/成就 全靠它当【本地载体】。离线首进岛它可能为 nil(原版靠 1001 回包填,离线无)
/// → 这些系统无处挂。nil 则 alloc-init 一个(init 默认 nextQuestId=1/nextStoryId=1/extendMap=1/空 npcs+
/// achieveDict),内容系统即有载体,并能随 userinfo.dat 持久(saveUserinfoToLocal)。
fn ensure_island_userinfo(env: &mut Environment, nsd: id) {
    let ui_s = env
        .objc
        .register_host_selector("userInfoDataInNewScene".to_string(), &mut env.mem);
    let ui: id = msg_send(env, (nsd, ui_s));
    if ui != nil {
        return;
    }
    let uic = env.objc.get_known_class("NewSceneUserInfoData", &mut env.mem);
    if uic == nil {
        return;
    }
    let alloc_s = env
        .objc
        .register_host_selector("alloc".to_string(), &mut env.mem);
    let init_s = env
        .objc
        .register_host_selector("init".to_string(), &mut env.mem);
    let newui: id = msg_send(env, (uic, alloc_s));
    let newui: id = msg_send(env, (newui, init_s));
    if newui == nil {
        return;
    }
    // ★C1 修复:userInfoDataInNewScene 是 readonly ivar 直返、【无 setter】(IDA 实证 getter@0x223cf4
    // 从 _OBJC_IVAR_$_NewSceneData.userInfoDataInNewScene_ 读偏移=4)。原来 msg setUserInfoDataInNewScene:
    // 是【不存在的 selector】→ touchHLE no-op 静默丢弃 → ivar 仍 nil、新对象泄漏、内容持久化整条失效。
    // 改直写 ivar(self+4):alloc-init 的 +1 转给 ivar(NewSceneData dealloc 时 -1 平衡)。
    // [2026-09-24 第四轮 K2 I7-08] 偏移不再写死 4,改从 _OBJC_IVAR 槽 0xb05d4c 现读(re.py ivar NewSceneData 实读:
    //   userInfoDataInNewScene_ +4、槽 0xb05d4c;getter@0x223cf4 同样读这个槽),与 guard_userinfo_before_load
    //   (槽 0xb038c4)/farm_ivar_offsets 同一规矩:引擎的非脆弱 ivar 修正若改了偏移,getter 读的是修正后的槽,
    //   写死 4 就会写错位置 → ivar 仍 nil,内容持久化整条静默失效(C1 故障重现,见 feedback_touchhle_nonfragile_ivar_fixup)。
    //   槽读到 0 或 ≥0x1000 视为异常:回退静态真值 4(从二进制实核),不放弃——放弃 = ivar 保持 nil = 原样搬回 C1。
    //   写完用真 getter 回读确认,不一致就报警(本函数在进岛注入序列里,不在帧栈钩子上,可发消息)。
    let mut off: u32 = env.mem.read(ConstPtr::<u32>::from_bits(0xb05d4c));
    if off == 0 || off >= 0x1000 {
        log!(
            "[MOLECHEAT] island: ⚠️ NewSceneData.userInfoDataInNewScene_ 的 ivar 槽 0xb05d4c 读到异常偏移 {:#x} → 回退静态真值 4",
            off
        );
        off = 4;
    }
    let slot: crate::mem::MutPtr<u32> = crate::mem::Ptr::from_bits(nsd.to_bits() + off);
    env.mem.write(slot, newui.to_bits());
    log!(
        "[MOLECHEAT] island: 补建 NewSceneUserInfoData(直写 ivar self+{},载体挂上)",
        off
    );
    let back: id = msg_send(env, (nsd, ui_s));
    if back != newui {
        log!(
            "[MOLECHEAT] island: ⚠️ 补建 NewSceneUserInfoData 后 getter 回读不一致(写入 {:?} @+{},读回 {:?})→ 岛任务/剧情/成就/扩地/NPC 持久化可能失效",
            newui,
            off,
            back
        );
    }
}

/// [P5 内容持久化] 通用存档路径 = Documents/<fname>(走 GameData.pathForDataFile:)。失败回 nil。
fn island_data_path(env: &mut Environment, fname: &str) -> id {
    let gd_cls = env.objc.get_known_class("GameData", &mut env.mem);
    if gd_cls == nil {
        return nil;
    }
    let shared_s = env
        .objc
        .register_host_selector("sharedInstance".to_string(), &mut env.mem);
    let gd: id = msg_send(env, (gd_cls, shared_s));
    if gd == nil {
        return nil;
    }
    let pfd = env
        .objc
        .register_host_selector("pathForDataFile:".to_string(), &mut env.mem);
    let f = crate::frameworks::foundation::ns_string::from_rust_string(env, fname.to_string());
    let path: id = msg_send(env, (gd, pfd, f));
    // [审查修 2026-09-13] S1 释放 +1 临时串(理由同 island_map_path:pathForDataFile:@0x75374 不保存参数,返回的是新串)。
    release(env, f);
    path
}

/// [深扫修 2026-09-11] #7/#3 guest 文件是否存在:[[NSFileManager defaultManager] fileExistsAtPath:]。
/// 用来区分"文件不存在"与"文件存在但解档为 nil"——NSKeyedUnarchiver unarchiveObjectWithFile: 两种情况都返回 nil。
fn guest_file_exists(env: &mut Environment, path: id) -> bool {
    if path == nil {
        return false;
    }
    let fm_cls = env.objc.get_known_class("NSFileManager", &mut env.mem);
    if fm_cls == nil {
        return false;
    }
    let dm = island_sel(env, "defaultManager");
    let fm: id = msg_send(env, (fm_cls, dm));
    if fm == nil {
        return false;
    }
    let fe = island_sel(env, "fileExistsAtPath:");
    msg_send(env, (fm, fe, path))
}

/// [深扫修 2026-09-11] #7/#3 把坏档改名隔离:<path>.corrupt(已存在则 <path>.corrupt-<unix秒>,绝不覆盖更早的隔离件)。
/// 走 [NSFileManager moveItemAtPath:toPath:error:];error 传 nil(touchHLE 实现里只有 error 非空才会走 todo!)。
/// 源文件都在 Documents(可写节点),不触发 fs.rename 里的 writeable 断言。
/// 返回"原路径上已经没有这份坏档"(= 数据已安全转移),调用方据此决定能否解除落盘保护。
fn quarantine_corrupt_file(env: &mut Environment, path: id) -> bool {
    if path == nil {
        return false;
    }
    let src = crate::frameworks::foundation::ns_string::to_rust_string(env, path).into_owned();
    let mut dst = format!("{}.corrupt", src);
    let probe = crate::frameworks::foundation::ns_string::from_rust_string(env, dst.clone());
    // [审查修 2026-09-13] S1 probe/dst_ns 都是 from_rust_string 的 +1 临时串,以前不释放。fileExistsAtPath: /
    //   moveItemAtPath:toPath:error: 的宿主实现都只把参数拷成 Rust 串、不持有对象,用完立即 release(释放后不再使用)。
    let probe_exists = guest_file_exists(env, probe);
    release(env, probe);
    if probe_exists {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        dst = format!("{}.corrupt-{}", src, secs);
    }
    let fm_cls = env.objc.get_known_class("NSFileManager", &mut env.mem);
    if fm_cls == nil {
        return false;
    }
    let dm = island_sel(env, "defaultManager");
    let fm: id = msg_send(env, (fm_cls, dm));
    if fm == nil {
        return false;
    }
    let dst_ns = crate::frameworks::foundation::ns_string::from_rust_string(env, dst.clone());
    let mv = island_sel(env, "moveItemAtPath:toPath:error:");
    // error 形参是 NSError**(宿主签名 MutPtr<id>):必须传空指针而不是 nil(id),
    // 宿主方法按完整签名做类型校验,类型不符会直接 panic(坏档注入实测 T2 复现过)。
    let no_error: MutPtr<id> = Ptr::null();
    let ok: bool = msg_send(env, (fm, mv, path, dst_ns, no_error));
    release(env, dst_ns); // [审查修 2026-09-13] S1 见上
    let moved = ok && !guest_file_exists(env, path);
    log!("[MOLECHEAT] 坏档隔离:{} → {}(成功={})", src, dst, moved);
    moved
}

/// [深扫修 2026-09-11] #7 岛档解档为 nil 时的分类处理(规则见 ISLAND_LOAD_FAILED 注释)。
///   · 文件不存在 = 正常无档(首进岛/从没存过),清位返回,调用方照旧回退默认值;
///   · 文件存在 = 坏档/写残:置位 → 尝试改名隔离;隔离成功立即清位(数据已保住),失败则保持置位、本会话不覆盖它。
fn island_note_load_failure(env: &mut Environment, path: id, bit: u32, fname: &str) {
    if !guest_file_exists(env, path) {
        island_protect_clear(bit);
        return;
    }
    log!(
        "[MOLECHEAT] island: ⚠️ {} 存在但解档失败(坏档/写残)→ 不当作无档直接覆盖,先隔离保留",
        fname
    );
    // [2026-09-25 第五轮遗留 HOLD] 原路径上确是坏档:先摘掉可能残留的「有意保留」位,按坏档处理(隔离失败要提示)。
    //   这是 ISLAND_LOAD_FAILED 唯一的坏档置位点。
    ISLAND_HOLD_BITS.fetch_and(!bit, O);
    ISLAND_LOAD_FAILED.fetch_or(bit, O);
    if quarantine_corrupt_file(env, path) {
        island_protect_clear(bit);
        log!(
            "[MOLECHEAT] island: {} 已改名保留为 .corrupt,本次按无档处理(可手动改回原名恢复)",
            fname
        );
        // [审查修 2026-09-13] D3 布局档隔离成功 → 船档一并隔离,两份同进退(第五轮 HOLD 起贝壳树侧档也一并,三份同进退)。
        //   根因:island_ships.dat 描述的是 island_map.dat 里那批船/咖啡馆,只在布局读档成功分支(load_island_ships)读回;
        //   布局隔离成功清掉 MAP 位后,save_island_ships 的 MAP 位保护与 SHIPS 保护位都放行,默认岛自带的 1 艘默认船
        //   (34001)在首个节拍/离岛/关窗落盘时就覆盖原船档 → 玩家把 .corrupt 改回原名后 shipState/待领奖品/咖啡馆 isNew 全丢。
        //   取舍:不改成"布局读档失败的会话一律不写船档"(否则默认岛的船每次重进都退回坏船);
        //   船档随之改名失败时置 SHIPS 保留位(island_hold_file:本会话不覆盖、落盘拦截同坏档,但船档本身没坏,不弹坏档提示),
        //   代价仅是本会话默认岛船状态不落盘。
        //   island_fragments.dat 不动:默认岛路径同样 load_island_fragments 读回并去重并入,不会被默认数据覆盖。
        //   [2026-09-25 第五轮遗留 HOLD] island_shelltree.dat 同样依赖布局,一并改名(见下);island_storage/cafe/misc.dat 不动:
        //   默认岛分支同样经 island_after_layout_ready 读回、落盘取的是活表(goodsInStorage / NewSceneData 三张许愿任务表 /
        //   成就与前三名)原样写回,内容不按布局推导,不会被默认岛覆盖成「删除」状态;改名反而让玩家在默认岛上丢掉仓库与任务进度。
        if bit == ISLAND_FILE_MAP {
            let sp = island_data_path(env, "island_ships.dat");
            if guest_file_exists(env, sp) {
                if quarantine_corrupt_file(env, sp) {
                    island_protect_clear(ISLAND_FILE_SHIPS);
                    log!("[MOLECHEAT] island: island_ships.dat 已随布局档一并改名保留 → 恢复时 island_map.dat、island_ships.dat(与 island_shelltree.dat,若也已改名)的隔离件需一起改回原名(船/咖啡馆状态存在船档里)");
                } else {
                    island_hold_file(ISLAND_FILE_SHIPS);
                    log!("[MOLECHEAT] island: island_ships.dat 随布局档改名失败 → 本会话保留原船档不覆盖(船档本身未见损坏,不按坏档提示;默认岛的船状态本会话不落盘)");
                }
            }
            // [2026-09-25 第五轮遗留 HOLD] 贝壳树侧档同理,三份同进退。根因:它描述布局键 40 那棵树(K11/8602bea),
            //   -[TMMapDataSuperShellTree encodeWithCoder:]@0xce3a8 只编 purchaseTime_/harvestTimes_,成长值与 36 小时倒计时
            //   起点只存在侧档里;island_shelltree_flush 按 island_all_objects 推导「布局里没有树 = 写空字典」。以前只靠默认岛分支的
            //   SHELLTREE_HOLD_FOR_DEFAULT 保住本会话,下次进岛读的是本会话写出的默认岛布局(没有树)→ island_shelltree_load
            //   读档清位、落盘写空字典 → 玩家把 .corrupt 改回原名后树回来了,成长值(最多 20)与倒计时却归零。与 D3 给船档补
            //   同进退的理由相同。改名失败 → 文件仍在原路径,默认岛分支照旧置 SHELLTREE_HOLD_FOR_DEFAULT(有意保留、不提示)。
            let tp = island_data_path(env, SHELLTREE_FILE);
            if guest_file_exists(env, tp) {
                if quarantine_corrupt_file(env, tp) {
                    island_protect_clear(ISLAND_FILE_SHELLTREE);
                    log!("[MOLECHEAT] island: island_shelltree.dat 已随布局档一并改名保留 → 恢复旧岛时 island_map.dat / island_ships.dat / island_shelltree.dat 三份隔离件需一起改回原名(贝壳树成长值与倒计时存在贝壳树侧档里)");
                } else {
                    log!("[MOLECHEAT] island: island_shelltree.dat 随布局档改名失败 → 本会话保留原贝壳树侧档不覆盖(默认岛分支置保留位,不按坏档提示)");
                }
            }
        }
    } else {
        log!(
            "[MOLECHEAT] island: {} 改名隔离失败 → 本会话暂停覆盖这份文件(节拍/离岛/关窗落盘都跳过它)",
            fname
        );
    }
}

/// [2026-09-25 第五轮遗留 HOLD] 解除某(几)份岛档的保护:坏档保护与有意保留一起清(保持 ISLAND_HOLD_BITS ⊆ ISLAND_LOAD_FAILED)。
fn island_protect_clear(bits: u32) {
    ISLAND_LOAD_FAILED.fetch_and(!bits, O);
    ISLAND_HOLD_BITS.fetch_and(!bits, O);
}

/// [2026-09-25 第五轮遗留 HOLD] 有意保留:本会话不覆盖原路径上的这份档(落盘拦截与坏档相同),但它不是坏档——
///   不挂坏档提示、不进提示名单、不挡岛档快进。已在坏档保护中的位不降级(那份文件确是坏档,照旧要提示)。
fn island_hold_file(bit: u32) {
    let prev = ISLAND_LOAD_FAILED.fetch_or(bit, O);
    if (prev & bit) == 0 {
        ISLAND_HOLD_BITS.fetch_or(bit, O);
    }
}

/// [深扫修 2026-09-11] #7 岛档解档成功:解除该文件的坏档保护(连同有意保留位)。
fn island_note_load_ok(bit: u32) {
    island_protect_clear(bit);
}

/// [深扫修 2026-09-11] #7 落盘前检查:该岛档是否处于坏档保护中(是 → 调用方跳过写这份文件)。
/// 原路径上的文件已经不在了(玩家手动处理)就解除保护、恢复落盘。
/// [2026-09-25 第五轮遗留 HOLD] 有意保留位(ISLAND_HOLD_BITS)同样跳过落盘,但只打一行「本会话保留」日志,不挂坏档提示。
fn island_save_blocked(env: &mut Environment, path: id, bit: u32, fname: &str) -> bool {
    if (ISLAND_LOAD_FAILED.load(O) & bit) == 0 {
        return false;
    }
    let hold = (ISLAND_HOLD_BITS.load(O) & bit) != 0;
    if !guest_file_exists(env, path) {
        island_protect_clear(bit);
        if hold {
            log!(
                "[MOLECHEAT] island: {} 本会话保留的旧档已不在原路径(被手动删除/挪走)→ 解除保留、恢复落盘",
                fname
            );
        } else {
            log!(
                "[MOLECHEAT] island: {} 原路径上的坏档已不在(被手动处理)→ 解除保护、恢复落盘",
                fname
            );
        }
        return false;
    }
    if hold {
        // [2026-09-25 第五轮遗留 HOLD] 完好/未读的旧档,只是本会话不拿默认岛数据覆盖:不挂坏档提示(以前误弹「损坏且无法隔离
        //   …删掉对应 .dat」,诱导玩家删掉唯一一份好档),也不占 ISLAND_BLOCK_LOGGED(坏档提示的首次闩锁)。
        if (ISLAND_HOLD_LOGGED.fetch_or(bit, O) & bit) == 0 {
            log!(
                "[MOLECHEAT] island: 跳过落盘 {}(本会话保留原路径上的旧档、不覆盖:island_map.dat 缺失/无效,当前是默认岛;不是坏档,不提示)",
                fname
            );
        }
        return true;
    }
    if (ISLAND_BLOCK_LOGGED.fetch_or(bit, O) & bit) == 0 {
        log!(
            "[MOLECHEAT] island: 跳过落盘 {}(原路径仍是未隔离的坏档,绝不用当前内存里的默认数据覆盖)",
            fname
        );
        // [2026-09-24 第四轮 K3 I7-07] 首次跳过某文件时只挂一个"待提示",不在这里弹框:本函数跑在 island_flush 里,
        //   而 island_flush 还在退出链(失活/终止)与离岛 startNewSceneFrom 10→1 的换场边界上跑。由 moleIslandTick 在岛上弹一次。
        ISLAND_BLOCK_PROMPT_PENDING.store(true, O);
    }
    true
}

/// [深扫修 2026-09-11] #3 游戏层兜底(兼 #2 截断档兜底):-[GameData loadUserInfoData] 的前置钩子。
/// 调用方负责快照/恢复 r0-r3(这里要发十几条消息)。
/// #3 根因:偏好 plist(Library/Preferences/com.taomee.MoleWorld.plist)丢失或写残时 NSUserDefaults 退回空字典,
///   -[GameSettings loadSettings] 读到 isEncrypt=NO / EV130=NO;只要 userinfo.dat 存在,loadUserInfoData 在 0x757c6
///   就跳 0x75936 弹 HACK_USERINFO_DATA_ERROR(delegate=self),touchHLE 自动关框 → -[GameData alertView:clickedButtonAtIndex:]
///   @0x754b4 直接 exit(0)。存档完好却每次启动秒退、无任何提示。
/// 修法:仅当 isEncrypt=NO、userinfo.dat 存在、长度符合 5.5.0 格式(密文 16 字节整数倍 + 4 字节 + 16 字节 md5)、
///   且【复用原版 -[GameData CheckUserInfoData:]】(0x754c0 → checkUserinfoMd5:)自校验通过时,补 setIsEncrypt:YES +
///   setEncryVersion:YES + saveSettings。5.5.0 只会写这种加密档(-[NewSceneData saveUserinfoToLocal] 0x21de92 同样
///   先 setEncryVersion:1/setIsEncrypt:1),所以补写是忠实的;两个必须同时补(只补 isEncrypt 会走 0x7584c 不去尾解密、静默失败)。
///   不自己重算 md5(免得算法不一致);不吞 exit(否则带着空 UserInfoData 继续跑,自动存档会用默认值覆盖好档)。
///   CheckUserInfoData: 有副作用:入口把 isHackData_(ivar 槽 0xb038c4)清 0、md5 失败再置 1;失败时这里把它恢复原值,
///   不给后续流程留下我们造成的"作弊"标记。成功时真方法紧接着自己也会调一次、结果相同。
/// #2 兜底:游戏自己写档长度必 ≥20(0x7563e/0x75652 追加 4+16 字节),<20 只可能是写一半被截断;这种文件在
///   checkUserinfoMd5: 里 len-16 下溢,<16 时 touchHLE 宿主直接 panic(每次启动崩溃循环),16~19 则走原版删档分支把
///   完好的 map.dat 一起删掉。这里把它改名为 userinfo.dat.corrupt 隔离:游戏按"无 userinfo"启动,map.dat 保住。
///   (≥20 字节但 md5 不符的档仍交给原版反作弊分支处理,不在这里改语义。)
/// [2026-10-05 v0.0.8 P0] 离线新号:读地图前若盘上有 userinfo.dat 却没有 map.dat,照原版注册新号的流程先存一份默认地图。
/// 原版 -[GameData saveMapData:]@0x7681c 在 ObjectManager 物件数 < 14 时直接不存(0x76934 cmp #0xe / blo),新号的默认
/// 地图不到 14 个物件,所以离线新号凑满 14 个物件之前一次地图档都不会写。联网时没这个问题:注册完成
/// -[MainMenuScene onRegisterFinished] 0xb8310 / -[LoadingLayer onRegisterFinished] 0x131a28 会调
/// -[GameData saveDefaultMapData]@0x7ae48(createDefaultMapData → archiveRootObject:toFile: map.dat → saveUserInfoData),
/// 不受这道门槛限制;离线没有注册这一步。于是下一次 -[GameData loadFromLocal] 走到 loadMapData@0x79054 读不到地图,
/// 0x79370 resetUserGameData 删档换新号:新号玩到 14 个物件之前退出重开、或去好友村逛完回家
/// (-[FriendsVillageLayer goToHomeVillage] 同样走 loadFromLocal),等级、摩尔豆全部清零(实测 3 级新号回家变回 1 级)。
/// 做法:照注册流程补调 saveDefaultMapData,原版随后读到的就是这份默认地图。没存进地图档的新建筑会回到默认布局,
/// 与联网时(盘上同样只有注册时那份默认地图)一致;等级、经验、摩尔豆等在 userinfo.dat 里,照常保留。
/// 盘上连 userinfo.dat 都没有(真正的第一次启动)就不动,走原版新游戏流程。
fn seed_default_map_before_load(env: &mut Environment, gd: id) {
    if gd == nil
        || crate::mole_savebak::main_map_exists(env)
        || !crate::mole_savebak::main_userinfo_exists(env)
    {
        return;
    }
    let s = island_sel(env, "saveDefaultMapData");
    let _: () = msg_send(env, (gd, s));
    log!(
        "[MOLECHEAT] 离线新号:有 userinfo.dat 却没有地图档(原版物件不足 14 个不存地图,联网注册时才会先存默认地图),照原版 saveDefaultMapData 补存默认地图,避免 loadMapData 删档换新号。现在 map.dat {}",
        if crate::mole_savebak::main_map_exists(env) {
            "已写出"
        } else {
            "仍不存在"
        }
    );
}

fn guard_userinfo_before_load(env: &mut Environment, gd: id) {
    if gd == nil {
        return;
    }
    let path: id = {
        let pfd = island_sel(env, "pathForDataFile:");
        let f = crate::frameworks::foundation::ns_string::from_rust_string(
            env,
            "userinfo.dat".to_string(),
        );
        let p: id = msg_send(env, (gd, pfd, f));
        // [审查修 2026-09-13] S1 释放 +1 临时串(每次 -[GameData loadUserInfoData] 都会走到;
        //   pathForDataFile:@0x75374 不保存参数、返回新串,释放安全)。
        release(env, f);
        p
    };
    if path == nil || !guest_file_exists(env, path) {
        return; // 无档:原版自己走新档路径
    }
    let data_cls = env.objc.get_known_class("NSData", &mut env.mem);
    if data_cls == nil {
        return;
    }
    let dwc = island_sel(env, "dataWithContentsOfFile:");
    let data: id = msg_send(env, (data_cls, dwc, path));
    if data == nil {
        return;
    }
    let len_s = island_sel(env, "length");
    let len: crate::mem::GuestUSize = msg_send(env, (data, len_s));
    if len < 20 {
        log!(
            "[MOLECHEAT] ⚠️ userinfo.dat 只有 {} 字节(游戏自己写档必 ≥20,判定为写一半被截断)→ 改名隔离,防止 checkUserinfoMd5: 崩溃循环/连带删 map.dat",
            len
        );
        let _ = quarantine_corrupt_file(env, path);
        return;
    }
    let gs_cls = env.objc.get_known_class("GameSettings", &mut env.mem);
    if gs_cls == nil {
        return;
    }
    let sh = island_sel(env, "sharedInstance");
    let gs: id = msg_send(env, (gs_cls, sh));
    if gs == nil {
        return;
    }
    let ie = island_sel(env, "isEncrypt");
    let is_enc: u8 = msg_send(env, (gs, ie));
    if is_enc != 0 {
        return; // 偏好正常,零干预
    }
    if (len - 20) % 16 != 0 {
        log!(
            "[MOLECHEAT] userinfo.dat 长度 {} 不符合 5.5.0 加密档格式,isEncrypt=NO 时不补偏好(交给原版处理)",
            len
        );
        return;
    }
    // 快照 isHackData_(GameData BOOL ivar,偏移从 _OBJC_IVAR 槽现读)。
    let hack_off: u32 = env.mem.read(ConstPtr::<u32>::from_bits(0xb038c4));
    let hack_ptr: Option<MutPtr<u8>> = if hack_off != 0 && hack_off < 0x1000 {
        Some(Ptr::from_bits(gd.to_bits() + hack_off))
    } else {
        None
    };
    let hack_before: Option<u8> = match hack_ptr {
        Some(p) => Some(env.mem.read(p)),
        None => None,
    };
    let cud = island_sel(env, "CheckUserInfoData:");
    // 方法类型串 i12@0:4@8(返回 int):0=校验失败,非 0=通过(0x754ea-0x754f2)。
    let ok: i32 = msg_send(env, (gd, cud, data));
    if ok == 0 {
        if let (Some(p), Some(v)) = (hack_ptr, hack_before) {
            env.mem.write(p, v);
        }
        log!(
            "[MOLECHEAT] 偏好缺失(isEncrypt=NO)但 userinfo.dat md5 自校验未通过 → 不补偏好(交给原版处理)"
        );
        return;
    }
    let sie = island_sel(env, "setIsEncrypt:");
    let _: () = msg_send(env, (gs, sie, true));
    let sev = island_sel(env, "setEncryVersion:");
    let _: () = msg_send(env, (gs, sev, true));
    let ss = island_sel(env, "saveSettings");
    let _: () = msg_send(env, (gs, ss));
    log!(
        "[MOLECHEAT] ⚠️ 偏好 plist 缺 isEncrypt/EV130,但 userinfo.dat({} 字节)md5 自校验通过 → 补 isEncrypt=YES/EV130=YES 并 saveSettings,避免原版弹框 exit(0)",
        len
    );
}

/// [P5 内容持久化命门] 黄金岛专属进度(任务/剧情/成就/扩地/建设值/NPC)淘米设计成【服务器权威+纯内存】:
/// NewSceneUserInfoData 无 NSCoding、无本地存读,saveUserinfoToLocal 存的是另一个对象(主庄园 UserInfoData)。
/// → 离线退岛即丢。这里自建 island_userinfo.dat:退岛把岛 userInfo 标量字段 + npcs(NpcData 有 NSCoding)
/// + achieveAlreadyUnlock(标准 NSMutableDict)塞进一个 dict 整体 NSKeyedArchiver 归档落盘。
/// [扫描修 2026-09-15] F10-6 返回落盘摘要供 island_flush 汇总(没写就 None);F10-7 固定键名一律用 get_static_str
///   (零分配、永不释放,也就不存在释放时机问题),以前每个键 from_rust_string 一个 +1 串从不释放、每次落盘泄漏约 10 个。
fn save_island_userinfo(env: &mut Environment) -> Option<String> {
    // [深扫修 2026-09-11] #7 坏档保护中 → 不写(否则 init 默认的任务/剧情/扩地进度会覆盖玩家的档)。
    // [审查修 2026-09-13] S1 先判保护位,置位时才取路径(常态零分配)。
    if (ISLAND_LOAD_FAILED.load(O) & ISLAND_FILE_USERINFO) != 0 {
        let p = island_data_path(env, "island_userinfo.dat");
        if island_save_blocked(env, p, ISLAND_FILE_USERINFO, "island_userinfo.dat") {
            return None;
        }
    }
    let nsd_cls = env.objc.get_known_class("NewSceneData", &mut env.mem);
    if nsd_cls == nil {
        return None;
    }
    let sh = env
        .objc
        .register_host_selector("sharedInstance".to_string(), &mut env.mem);
    let nsd: id = msg_send(env, (nsd_cls, sh));
    if nsd == nil {
        return None;
    }
    let ui_s = env
        .objc
        .register_host_selector("userInfoDataInNewScene".to_string(), &mut env.mem);
    let ui: id = msg_send(env, (nsd, ui_s));
    if ui == nil {
        return None;
    }
    let dict = island_alloc_init(env, "NSMutableDictionary");
    if dict == nil {
        return None;
    }
    let num_cls = env.objc.get_known_class("NSNumber", &mut env.mem);
    let nwi = env
        .objc
        .register_host_selector("numberWithInt:".to_string(), &mut env.mem);
    let sfk = env
        .objc
        .register_host_selector("setObject:forKey:".to_string(), &mut env.mem);
    // 标量 int 字段
    for key in [
        "nextQuestId",
        "curQuestId",
        "nextStoryId",
        "extendMap",
        "buildValue",
        "curTotalWorkersCount",
        "curIdleWorkerCount",
    ] {
        let g = env.objc.register_host_selector(key.to_string(), &mut env.mem);
        let v: i32 = msg_send(env, (ui, g));
        let num: id = msg_send(env, (num_cls, nwi, v));
        let k = crate::frameworks::foundation::ns_string::get_static_str(env, key);
        let _: () = msg_send(env, (dict, sfk, num, k));
    }
    // [2026-09-16] A1-02+A2-02 沙原碎片「按任务进度兜底」标记(见 ISLAND_FRAG_BY_QUEST)。只在置位时写,
    //   没有这个键 = 老档语义;老版本读档只认固定键,多一个键无影响。
    if ISLAND_FRAG_BY_QUEST.load(O) {
        let num: id = msg_send(env, (num_cls, nwi, 1i32));
        let k = crate::frameworks::foundation::ns_string::get_static_str(env, ISLAND_FRAG_BY_QUEST_KEY);
        let _: () = msg_send(env, (dict, sfk, num, k));
    }
    // curQuestResult 是 double
    {
        let g = env
            .objc
            .register_host_selector("curQuestResult".to_string(), &mut env.mem);
        let v: f64 = msg_send(env, (ui, g));
        let nwd = env
            .objc
            .register_host_selector("numberWithDouble:".to_string(), &mut env.mem);
        let num: id = msg_send(env, (num_cls, nwd, v));
        let k = crate::frameworks::foundation::ns_string::get_static_str(env, "curQuestResult");
        let _: () = msg_send(env, (dict, sfk, num, k));
    }
    // 对象字段 npcs(NSMutableArray<NpcData>)/ achieveAlreadyUnlock(NSMutableDict)整体入 dict,
    // 随 NSKeyedArchiver 递归归档(NpcData 有 encodeWithCoder、字典 keyed-archive 往返已支持)。
    for key in ["npcs", "achieveAlreadyUnlock"] {
        let g = env.objc.register_host_selector(key.to_string(), &mut env.mem);
        let o: id = msg_send(env, (ui, g));
        if o != nil {
            let k = crate::frameworks::foundation::ns_string::get_static_str(env, key);
            let _: () = msg_send(env, (dict, sfk, o, k));
        }
    }
    let arch_cls = env.objc.get_known_class("NSKeyedArchiver", &mut env.mem);
    if arch_cls == nil {
        // [2026-09-16 黄金岛审查修] dict 是本函数 island_alloc_init 出来的 +1,四个出口原来全都直接 return,
        //   于是岛上每 1.5 秒的节拍落盘就泄漏一个 NSMutableDictionary 连同里面约 10 个 NSNumber。
        release(env, dict);
        return None;
    }
    let arch_s = env
        .objc
        .register_host_selector("archivedDataWithRootObject:".to_string(), &mut env.mem);
    let data: id = msg_send(env, (arch_cls, arch_s, dict));
    // dict 的最后一次使用就是上面这次归档,归档结果 data 与它无所有权关系 → 这里放掉,
    // 后面 data==nil / path==nil / 正常写盘三条出口就都平衡了。
    release(env, dict);
    if data == nil {
        return None;
    }
    let path = island_data_path(env, "island_userinfo.dat");
    if path == nil {
        return None;
    }
    let write_s = env
        .objc
        .register_host_selector("writeToFile:atomically:".to_string(), &mut env.mem);
    let ok: bool = msg_send(env, (data, write_s, path, true));
    if ok {
        log_dbg!("[MOLECHEAT] island: 存盘 island_userinfo.dat(任务/剧情/成就/扩地 ok={})", ok);
    } else {
        ISLAND_SAVE_FAILED.store(true, O); // [2026-09-24 第四轮 K3 I6-5] 交给 island_flush 重新置脏并退避重试
        log!("[MOLECHEAT] island: 存盘 island_userinfo.dat(任务/剧情/成就/扩地 ok={})", ok);
    }
    Some(format!("存盘 island_userinfo.dat(ok={})", ok))
}

/// [P5] 进岛读回 island_userinfo.dat,覆盖到岛 userInfo(在 server-fed/默认值之后、渲染之前)。
fn load_island_userinfo(env: &mut Environment) -> bool {
    // [2026-09-16] A1-02+A2-02 每次进岛先清零沙原碎片标记,只由本次读到的档决定(无档/坏档 = 未置位),
    //   防止上一个岛会话的值串到删档重建或换档之后。
    ISLAND_FRAG_BY_QUEST.store(false, O);
    let path = island_data_path(env, "island_userinfo.dat");
    if path == nil {
        return false;
    }
    let unarch_cls = env.objc.get_known_class("NSKeyedUnarchiver", &mut env.mem);
    if unarch_cls == nil {
        return false;
    }
    let unarch_s = env
        .objc
        .register_host_selector("unarchiveObjectWithFile:".to_string(), &mut env.mem);
    let dict: id = msg_send(env, (unarch_cls, unarch_s, path));
    if dict == nil {
        // [深扫修 2026-09-11] #7 区分无档/坏档(坏档隔离或禁止覆盖)。
        island_note_load_failure(env, path, ISLAND_FILE_USERINFO, "island_userinfo.dat");
        return false;
    }
    // [2026-09-24 第四轮 K2 I6-2] 解档非 nil ≠ 档有效:形状 + 已知键校验,必须在 island_note_load_ok 清保护位之前。
    //   根因:原来只判 dict==nil。解出空字典、非字典根(字符串/数组)、或错档(比如被换成 island_map.dat,根是以
    //   "28"/"29" 为键的布局字典)时照样清保护位、下面的 objectForKey: 全部取空跳过、最后 return true —— 岛进度
    //   停在 -[NewSceneUserInfoData init] 默认值,1.5 秒后首个节拍把默认值写回 island_userinfo.dat,坏档没被改名成
    //   .corrupt、原始数据不可恢复;had_userinfo=true 还让全新岛判据失效、开场剧情不播。
    //   判据(任一成立即当坏档):根对象不是 NSDictionary(isKindOfClass:);count==0;下面这张已知键表一个都不命中。
    //   ★非字典判据用 isKindOfClass: 而不用「响应 objectForKey:」:_touchHLE_NSMutableArray 为坏档伪字典带了
    //   objectForKey:/setObject:forKey: 等空操作(ns_array.rs),根是数组的错档(比如被换成 island_ships.dat)会通过
    //   响应检查,随后每次 objectForKey: 都调 note_dict_as_array_corruption 置全局 SAVE_HAS_DICT_AS_ARRAY → 本会话
    //   checkInAlreadyUnlockList: 恒返 1、主村与岛上新成就一个都不记录不发奖。先判类就不会对数组发任何字典消息。
    //   已知键表 = save_island_userinfo 自 a890e3b 起历来写过的全部键(git 历史逐版核对:7 个标量 + curQuestResult +
    //   npcs + achieveAlreadyUnlock 从未变过,09-16 起多一个 ISLAND_FRAG_BY_QUEST_KEY),命中 1 个即有效,老档不会被误判。
    //   不采纳「落盘侧全是默认值就不写」的护栏:全新岛的合法状态恰好就是那组默认值,会误伤;读档侧走
    //   island_note_load_failure 后,save_island_userinfo 现有的保护位检查已足以挡住覆盖。
    {
        let is_dict: bool = {
            let dcls = env.objc.get_known_class("NSDictionary", &mut env.mem);
            let isk = island_sel(env, "isKindOfClass:");
            msg_send(env, (dict, isk, dcls))
        };
        let why: Option<String> = if !is_dict {
            Some("根对象不是字典".to_string())
        } else {
            let cnt_s = island_sel(env, "count");
            let n: crate::mem::GuestUSize = msg_send(env, (dict, cnt_s));
            if n == 0 {
                Some("空字典".to_string())
            } else {
                let ofk0 = island_sel(env, "objectForKey:");
                let mut hit = false;
                for key in [
                    "nextQuestId",
                    "curQuestId",
                    "nextStoryId",
                    "extendMap",
                    "buildValue",
                    "curTotalWorkersCount",
                    "curIdleWorkerCount",
                    "curQuestResult",
                    "npcs",
                    "achieveAlreadyUnlock",
                    ISLAND_FRAG_BY_QUEST_KEY,
                ] {
                    let k = crate::frameworks::foundation::ns_string::get_static_str(env, key);
                    let o: id = msg_send(env, (dict, ofk0, k));
                    if o != nil {
                        hit = true;
                        break;
                    }
                }
                if hit {
                    None
                } else {
                    Some(format!("{} 个键里没有一个岛进度键(错档?)", n))
                }
            }
        };
        if let Some(why) = why {
            log!(
                "[MOLECHEAT] island: ⚠️ island_userinfo.dat 解档非 nil 但内容无效({})→ 按坏档处理(隔离/禁写),本次按无档",
                why
            );
            island_note_load_failure(env, path, ISLAND_FILE_USERINFO, "island_userinfo.dat");
            return false;
        }
    }
    island_note_load_ok(ISLAND_FILE_USERINFO);
    let nsd_cls = env.objc.get_known_class("NewSceneData", &mut env.mem);
    if nsd_cls == nil {
        return false;
    }
    let sh = env
        .objc
        .register_host_selector("sharedInstance".to_string(), &mut env.mem);
    let nsd: id = msg_send(env, (nsd_cls, sh));
    if nsd == nil {
        return false;
    }
    let ui_s = env
        .objc
        .register_host_selector("userInfoDataInNewScene".to_string(), &mut env.mem);
    let ui: id = msg_send(env, (nsd, ui_s));
    if ui == nil {
        return false;
    }
    let ofk = env
        .objc
        .register_host_selector("objectForKey:".to_string(), &mut env.mem);
    let iv = env
        .objc
        .register_host_selector("intValue".to_string(), &mut env.mem);
    for (setter, key) in [
        ("setNextQuestId:", "nextQuestId"),
        ("setCurQuestId:", "curQuestId"),
        ("setNextStoryId:", "nextStoryId"),
        // [2026-09-24 第四轮 K2 I7-4] ("setExtendMap:", "extendMap") 从这张表拿出去,在下面单独读回并规整。
        ("setBuildValue:", "buildValue"),
        ("setCurTotalWorkersCount:", "curTotalWorkersCount"),
    ] {
        // [扫描修 2026-09-15] F10-7 固定键名改 get_static_str(以前每键一个从不释放的 +1 串,每次进岛泄漏约 9 个)。
        let k = crate::frameworks::foundation::ns_string::get_static_str(env, key);
        let num: id = msg_send(env, (dict, ofk, k));
        if num != nil {
            let v: i32 = msg_send(env, (num, iv));
            let s = env.objc.register_host_selector(setter.to_string(), &mut env.mem);
            let _: () = msg_send(env, (ui, s, v));
        }
    }
    // [2026-09-24 第四轮 K2 I7-4 读档半] 岛扩地掩码 extendMap(NewSceneUserInfoData.extendMap_ +36,getter 0x3239a4)
    //   读回时夹到「最长连续低位前缀」。合法值只有 1/3/7/15/31:-[HolidayVillageLayer setAreas]@0x23b708 只注册了
    //   这 5 个区键(0x23b7ca/0x23bcb2/0x23c092/0x23c3f4/0x23c944 的立即数);curVisibleArea@0x23cf28 在 0x23cf86
    //   `and r2,r0,#0x1f` 后查 visibleAreas_,查不到走 0x23cfcc 返回 CGRectZero(curWalkableArea/curBornArea 同构)
    //   → 可视/可行走/出生三区同时塌 0,整岛拖不动、摩尔无处出生,且值已落盘、重进照样复现。
    //   原版置位端 addNewObject2Map:gift: 的四处 orr(0x25c280 #2 / 0x25c318 #4 / 0x25c55c #8 / 0x25c62c #0x10)
    //   靠 getLockType4Object: 的扩地顺序锁 5 保证连续;坏档或绕过顺序锁(全解锁跳序买)会造出 5/9/11/17 这类非法值。
    //   规整规则:v=raw&0x1f,从位 0(底图,-[NewSceneUserInfoData init]@0x3232d4 默认就写 1)起只保留连续置位的
    //   低位(9/17/0→1、11→3;超出 0x1f 的坏值含负数→1),只向下夹、不向上抹平(否则等于白送扩地)。不挂全局 setExtendMap: 钩子
    //   (游戏自己的购买链本来就连续)。缺键时保留 init 默认值 1。
    {
        let k = crate::frameworks::foundation::ns_string::get_static_str(env, "extendMap");
        let num: id = msg_send(env, (dict, ofk, k));
        if num != nil {
            let raw: i32 = msg_send(env, (num, iv));
            // 超出 5 位(含负数)只可能来自坏档:按底图 1 处理,不按 raw&0x1f 取成 31(那等于白送满扩地)。
            let v = if (raw as u32) > 0x1f { 1 } else { raw as u32 };
            let mut m: u32 = 1;
            while m < 0x1f && (v & (m + 1)) != 0 {
                m = m * 2 + 1;
            }
            if m != raw as u32 {
                log!(
                    "[MOLECHEAT] island: extendMap 非法({})→规整为 {}(合法值仅 1/3/7/15/31,只保留连续低位前缀)",
                    raw,
                    m
                );
            }
            let s = island_sel(env, "setExtendMap:");
            let _: () = msg_send(env, (ui, s, m as i32));
        }
    }
    // [2026-09-16] A1-02+A2-02 读回沙原碎片「按任务进度兜底」标记(见 ISLAND_FRAG_BY_QUEST;函数开头已清零)。
    {
        let k = crate::frameworks::foundation::ns_string::get_static_str(env, ISLAND_FRAG_BY_QUEST_KEY);
        let num: id = msg_send(env, (dict, ofk, k));
        if num != nil {
            let v: i32 = msg_send(env, (num, iv));
            ISLAND_FRAG_BY_QUEST.store(v != 0, O);
        }
    }
    {
        let k = crate::frameworks::foundation::ns_string::get_static_str(env, "curQuestResult");
        let num: id = msg_send(env, (dict, ofk, k));
        if num != nil {
            let dv = env
                .objc
                .register_host_selector("doubleValue".to_string(), &mut env.mem);
            let v: f64 = msg_send(env, (num, dv));
            // [审计修] 打工类任务(questType 7)的开始时刻;4294967295.0 哨兵与计数值由 cf_fix_residue 自动避开。
            let v = cf_fix_residue(v, now_cf_secs()).unwrap_or(v);
            let s = env
                .objc
                .register_host_selector("setCurQuestResult:".to_string(), &mut env.mem);
            let _: () = msg_send(env, (ui, s, v));
        }
    }
    for (setter, key, needs_retain) in [
        // ★ -[NewSceneUserInfoData setNpcs:]@0x323ac0 是**裸赋值**(`str r2,[r0,r1]; bx lr`,属性
        //   `T@"NSMutableArray",N,Vnpcs_` 没有 `&`)→ 不 retain。而这里给它的数组是解档出来的、
        //   只被 NSKeyedUnarchiver 持有;解档器一 dealloc(或它自己的对象表被释放)数组就没了,
        //   岛上 NPC 数据变野指针。以前不崩只是因为解档器本身泄漏、从来没 dealloc 过——那个泄漏
        //   现在已修(ns_keyed_unarchiver.rs unarchiveObjectWithData:),这里必须自己补上所有权。
        //   [2026-09-16 黄金岛审查修]
        ("setNpcs:", "npcs", true),
        // -[NewSceneUserInfoData setAchieveAlreadyUnlock:]@0x323ae0 走 _objc_setProperty(属性带 `&`),
        //   自带 retain,不能再补一次,否则泄漏。
        ("setAchieveAlreadyUnlock:", "achieveAlreadyUnlock", false),
    ] {
        let k = crate::frameworks::foundation::ns_string::get_static_str(env, key); // [扫描修 2026-09-15] F10-7
        let o: id = msg_send(env, (dict, ofk, k));
        if o != nil {
            if needs_retain {
                retain(env, o);
            }
            let s = env.objc.register_host_selector(setter.to_string(), &mut env.mem);
            let _: () = msg_send(env, (ui, s, o));
        }
    }
    // ★[审计修 2026-09-11] 空闲工人数不回读,一律从总数起算。原版每次进岛由服务器 1062 重新下发空闲数
    //   (parseMapDataWithPackageData: setCurIdleWorkerCount: @0x22b18e);而进岛加载时游戏会把所有持久占用自己重扣一遍:
    //   [NewGameManager loadMapObjects:] 的 subAvailableWorker(0x24347e,商店卖货)、DiscoveryShip initWithMapData 的
    //   changeAvailableMolerForTask:(0x360e5c,出海)、endLoadMap 后 1 秒调度的 createIdleWorkers:(进行中的岛任务/每日/
    //   咖啡任务 minusNeededWorkers,0x242008)。离线回读的是"已扣过"的值 → 每进一次岛再扣一遍,实测空闲数 1→0→-1。
    {
        let tot = island_sel(env, "curTotalWorkersCount");
        let t: i32 = msg_send(env, (ui, tot));
        let set_idle = island_sel(env, "setCurIdleWorkerCount:");
        let _: () = msg_send(env, (ui, set_idle, t));
        log!("[MOLECHEAT] island: 空闲工人数从总数起算 = {}(占用由游戏加载时自行重扣)", t);
    }
    // [审计修] 成就解锁时间与 NPC 冷却里的 unix 纪元残留(09-06 旧时钟修复写入)。
    {
        let now_cf = now_cf_secs();
        let s_ach = island_sel(env, "achieveAlreadyUnlock");
        let s_keys = island_sel(env, "allKeys");
        let s_cnt = island_sel(env, "count");
        let s_oai = island_sel(env, "objectAtIndex:");
        let s_num = island_sel(env, "numberWithInt:");
        let s_sfk = island_sel(env, "setObject:forKey:");
        let s_npcs = island_sel(env, "npcs");
        let s_lcd = island_sel(env, "lastCoolDownTime");
        let s_slcd = island_sel(env, "setLastCoolDownTime:");
        let num_cls = env.objc.get_known_class("NSNumber", &mut env.mem);
        let ach: id = msg_send(env, (ui, s_ach));
        if ach != nil && env.objc.object_has_method_named(&env.mem, ach, "setObject:forKey:") {
            let keys: id = msg_send(env, (ach, s_keys));
            let n: crate::mem::GuestUSize = if keys != nil { msg_send(env, (keys, s_cnt)) } else { 0 };
            for i in 0..n {
                let key: id = msg_send(env, (keys, s_oai, i));
                let val: id = msg_send(env, (ach, ofk, key));
                if val == nil || !env.objc.object_has_method_named(&env.mem, val, "intValue") {
                    continue;
                }
                let v: i32 = msg_send(env, (val, iv));
                if let Some(nv) = cf_fix_residue(v as f64, now_cf) {
                    let num: id = msg_send(env, (num_cls, s_num, nv as i32));
                    let _: () = msg_send(env, (ach, s_sfk, num, key));
                    log!("[MOLECHEAT] island: 成就解锁时间纪元修正 {} → {}", v, nv as i32);
                }
            }
        }
        let npcs: id = msg_send(env, (ui, s_npcs));
        if npcs != nil {
            let n: crate::mem::GuestUSize = msg_send(env, (npcs, s_cnt));
            for i in 0..n {
                let npc: id = msg_send(env, (npcs, s_oai, i));
                if npc == nil || !env.objc.object_has_method_named(&env.mem, npc, "lastCoolDownTime") {
                    continue;
                }
                let v: f64 = msg_send(env, (npc, s_lcd));
                if let Some(nv) = cf_fix_residue(v, now_cf) {
                    let _: () = msg_send(env, (npc, s_slcd, nv));
                    log!("[MOLECHEAT] island: NPC 冷却时间纪元修正 {} → {}", v, nv);
                }
            }
        }
    }
    log!("[MOLECHEAT] island: 读回 island_userinfo.dat(任务/剧情/成就/扩地进度恢复)");
    true
}

/// [2026-09-24 第四轮 K12 I7-03/I6-01] 岛侧档 island_misc.dat:NSKeyedArchiver 根字典,键见下面几个常量。
const ISLAND_MISC_FILE: &str = "island_misc.dat";
/// 根字典键:NSMutableDictionary<NSNumber 成就号 → NSNumber 累计数/状态位>,原样照抄 NewSceneData.achievementStateRecord_。
const ISLAND_MISC_KEY_ACH: &str = "achievementStateRecord";
/// [2026-09-24 第四轮 K12 I7-05] 根字典键:NSMutableArray<NSNumber>,原样照抄 NewSceneData.top3RecordOfMiniGame_
/// (岛上沙滩 WC 小游戏「左左右右」的前三名成绩)。
const ISLAND_MISC_KEY_TOP3: &str = "top3RecordOfMiniGame";

/// [2026-09-24 第四轮 K12 I7-03/I6-01] 岛成就累计计数落盘 → island_misc.dat(挂在 island_flush_extras 的 K12 槽位)。
///
/// **病根**:「累计做 N 次」类岛成就的进度存在 NewSceneData.achievementStateRecord_(+84,槽 0xb05d98,
/// NSMutableDictionary<NSNumber 成就号 → NSNumber>;[2026-09-25 第五轮遗留 ACH 更正] 键由 saveAchieveUnlockData: 用
/// `numberWithInt:` 构造(0x33503e),由 checkReqConditionOk:/checkBuildShopOK: 用 `numberWithUnsignedInt:` 构造
/// (0x336120/0x335b9c 发送);宿主 NSNumber 跨类型相等,是同一个键。值是 `numberWithUnsignedInt:`)。玩法侧两个计数点(checkAchieve:itemId:
/// 按 achieveType 分派):类型 0x10/0x400/0x800 走 -[NewSceneAchievement checkReqConditionOk:itemId:]@0x335fbc——
/// 0x336138 取表、0x33619c 首次写 1、0x33620e 写 count+1、0x33628a `cmp/bhs` 与 requireConditions 的需求数比较;
/// 类型 0x20(建店类)走 -[NewSceneAchievement checkBuildShopOK:]@0x335af8——0x335bd2 取表、0x335c44 写 count+1。
/// 另外 -[NewSceneAchievement saveAchieveUnlockData:] 在 0x335080 把已解锁项写成 0x10000000 状态位。
/// 原版把这张表交给服务器存:唯一的填充来源是 1062
/// -[NewSceneCommand parseMapDataWithPackageData:atIndex:](0x22b1c6 取选择子),NewSceneData init 只 alloc 空表,
/// 回主村时 -[NewSceneData resetNewSceneDataExceptObjectData](LoadingMainVillage updateLoading: 0x2543fa 调)在
/// 0x21e030 removeAllObjects。离线没有 1062 → 每次进岛从 0 数起。200_0.dat 的成就 14-18(薯条/西瓜/布丁/香草甜筒/
/// 烤肉各卖出 100 份,触发点 -[NewSceneShop onAlarmFlagTouched] 0x31ff2a 每次收货 checkConditions:0x800 只 +1)
/// 除非一次进岛连卖 100 份,永远解不开;其它「累计 N 次」条目同理。
///
/// **做法**(补全原版该由服务器保管的数据,让原版判定链自己跑):只在岛上(ON_ISLAND)把这张表原样归档写盘——
/// 不在岛上时它已被 reset 清空,写盘等于拿空表覆盖玩家进度。值整值照抄(可能带 0x10000000 状态位):
/// 回档后 -[NewSceneAchievement checkConditions:itemId:] 在 0x334ab4 先问 checkInAlreadyUnlockList:(读的是已随
/// island_userinfo.dat 持久化的 achieveAlreadyUnlock),0x334abc `bne` 直接跳过已解锁项——两份档一致时不会重复发奖;
/// island_userinfo.dat 丢失或落后时,由 island_misc_restore 丢弃孤立的已解锁位(第五轮遗留 ACH)。
/// 在线模式由私服 1062 下发,这里一律不动。归档对象是 NewSceneData 上的活表,不是 userInfoDataInNewScene
/// (后者没有这个字段)。返回落盘摘要并入 island_flush 的汇总日志。
/// [2026-09-24 第四轮 K12 I7-05] 同一份档再存 top3RecordOfMiniGame 键(小游戏前三名,病根与读回见 island_misc_restore_top3)。
fn island_misc_flush(env: &mut Environment) -> Option<String> {
    if env.options.network_access || ONLINE_MODE.load(O) || !ON_ISLAND.load(O) {
        return None;
    }
    let nsd_cls = env.objc.get_known_class("NewSceneData", &mut env.mem);
    if nsd_cls == nil {
        return None;
    }
    let sh = island_sel(env, "sharedInstance");
    let nsd: id = msg_send(env, (nsd_cls, sh));
    if nsd == nil {
        return None;
    }
    // -[NewSceneData achievementStateRecord]@0x223cb0(@8@0:4,纯 ivar 读)
    let ach_s = island_sel(env, "achievementStateRecord");
    let ach: id = msg_send(env, (nsd, ach_s));
    // [2026-09-24 第四轮 K12 I7-05] -[NewSceneData top3RecordOfMiniGame]@0x223e44(@8@0:4,纯 ivar 读 +152,
    //   槽 0xb05de0;0xb05de4 是 mapFragments_,别弄混)。元素是 -[WashRoomGame updateTop3Record] 0x35c40e
    //   numberWithInt: 出来的 NSNumber,原样归档。
    let top3_s = island_sel(env, "top3RecordOfMiniGame");
    let top3: id = msg_send(env, (nsd, top3_s));
    if ach == nil && top3 == nil {
        return None;
    }
    let cnt_s = island_sel(env, "count");
    let ach_n: crate::mem::GuestUSize = if ach != nil {
        msg_send(env, (ach, cnt_s))
    } else {
        0
    };
    let top3_n: crate::mem::GuestUSize = if top3 != nil {
        msg_send(env, (top3, cnt_s))
    } else {
        0
    };
    let root = island_alloc_init(env, "NSMutableDictionary");
    if root == nil {
        return None;
    }
    let sfk = island_sel(env, "setObject:forKey:");
    if ach != nil {
        let k = crate::frameworks::foundation::ns_string::get_static_str(env, ISLAND_MISC_KEY_ACH);
        let _: () = msg_send(env, (root, sfk, ach, k));
    }
    if top3 != nil {
        let k = crate::frameworks::foundation::ns_string::get_static_str(env, ISLAND_MISC_KEY_TOP3);
        let _: () = msg_send(env, (root, sfk, top3, k));
    }
    let r = island_sidecar_save(env, ISLAND_MISC_FILE, ISLAND_FILE_MISC, root);
    // root 是本函数 alloc-init 的 +1,归档已结束;活表 ach/top3 是 getter 取回的,不 release。
    release(env, root);
    r.map(|s| format!("{}[成就累计 {} 项/小游戏前三 {} 条]", s, ach_n, top3_n))
}

/// [2026-09-24 第四轮 K12 I7-03/I6-01] 进岛读回 island_misc.dat(挂在 island_after_layout_ready 的 K12 槽位)。
/// 时序:布局就绪挂钩早于 HolidayVillageLayer onEnter 的 8 次 checkConditions: 与玩家的第一次收货,
/// 等价于原版 1062 在进岛加载时把服务器保管的计数下发下来。
/// · 无档 / 坏档(island_sidecar_load 已按统一口径隔离或置保护位)→ 保持 NewSceneData init/reset 后的空表;
/// · 缺 achievementStateRecord 键 = 老档语义,跳过;
/// · 有键:逐项校验键/值都是 NSNumber(手改坏的项丢弃并记数,避免游戏对非 NSNumber 发 unsignedIntValue),
///   灌进一张新 alloc 的 NSMutableDictionary,发 -[NewSceneData setAchievementStateRecord:]@0x223cc0
///   (v12@0:4@8,属性 `&,N`,0x223cdc 走 _objc_setProperty 自带 retain 并释放旧表)后放掉我们的 +1。
///   setter 必须给可变容器:checkReqConditionOk: 会直接对它 setObject:forKey:。接收者是 NewSceneData。
/// · [2026-09-24 第四轮 K12 I7-05] 小游戏前三名由 island_misc_restore_top3 读回,与成就计数互不依赖。
/// · [2026-09-25 第五轮遗留 ACH] 带 0x10000000 位的项先核对已解锁表。原版两张表都在服务器:1062
///   -[NewSceneCommand parseMapDataWithPackageData:atIndex:] 在 0x22b1c6/0x22b1d4 取选择子、0x22c538/0x22c362 分别取
///   achievementStateRecord / achieveAlreadyUnlock 灌数;-[NewSceneAchievement saveAchieveUnlockData:]@0x334fc4 在 0x3350a4
///   写状态位、0x3350f8 写解锁时刻,两边同时写——原版不变量「计数带 0x10000000 位 ⇔ 已解锁表里有这个成就」。
///   离线两份分存(计数在 island_misc.dat、已解锁表在 island_userinfo.dat):后者被隔离、删掉,或合法但落后于本档
///   (island_flush 先写 userinfo 后写 misc,前者写失败后者写成功再崩)时,checkInAlreadyUnlockList:@0x33538c 返回假,
///   checkConditions:itemId: 不再在 0x334abc 跳过;checkReqConditionOk: 在 0x3361f8 把 0x10000000 加 1,0x33628a `cmp/bhs`
///   对任何需求数都成立(checkBuildShopOK: 在 0x335c20/0x335ca0 同理)→ saveAchieveUnlockData: 重新解锁,0x335188
///   showRewards: 再发一次经验/摩尔豆/贝壳(进主档)与建设值。
///   规则:位在、表里没有 → 整项丢弃(计数回到 0,要真做满需求数才会再解锁;saveAchieveUnlockData: 在 0x335080 写的是
///   `mov.w #0x10000000` 整值,原计数本就没保留,丢弃与剥位对正常值等价,但丢弃不会留下 0x10000000|n 残值);表里有的项和
///   不带位的进行中计数照原样恢复,两份一致时一项不改。只读已解锁表、不写(不伪造解锁时刻,也不改「进度档丢了按新岛
///   重来」的既定口径)。本函数在 load_island_userinfo 之后跑(build_default_island_mapdata 先读进度档再调布局就绪挂钩),
///   取到的就是本次读档结果;读档失败时那张表停在 NewSceneUserInfoData init / reset(0x32397c removeAllObjects)后的空表。
fn island_misc_restore(env: &mut Environment) {
    if env.options.network_access || ONLINE_MODE.load(O) {
        return;
    }
    let nsd_cls = env.objc.get_known_class("NewSceneData", &mut env.mem);
    if nsd_cls == nil {
        return;
    }
    let sh = island_sel(env, "sharedInstance");
    let nsd: id = msg_send(env, (nsd_cls, sh));
    if nsd == nil {
        return;
    }
    // 解档器返回的是自动释放对象;下面只从中取值灌进我们自己的新容器,不长期持有它。
    let root = island_sidecar_load(env, ISLAND_MISC_FILE, ISLAND_FILE_MISC);
    if root == nil {
        return;
    }
    let dict_cls = env.objc.get_known_class("NSDictionary", &mut env.mem);
    let num_cls = env.objc.get_known_class("NSNumber", &mut env.mem);
    if !island_misc_is_kind(env, root, dict_cls) {
        log!("[MOLECHEAT] island: island_misc.dat 根对象不是字典,忽略(下次落盘按当前进度重写)");
        return;
    }
    let ofk = island_sel(env, "objectForKey:");
    let cnt_s = island_sel(env, "count");
    let oai_s = island_sel(env, "objectAtIndex:");
    // [2026-09-24 第四轮 K12 I7-05] 小游戏前三名先恢复(与成就计数互不依赖;成就段有多处提前 return)。
    island_misc_restore_top3(env, nsd, root);
    let sfk = island_sel(env, "setObject:forKey:");
    let uiv = island_sel(env, "unsignedIntValue");
    let k = crate::frameworks::foundation::ns_string::get_static_str(env, ISLAND_MISC_KEY_ACH);
    let ach_in: id = msg_send(env, (root, ofk, k));
    if ach_in == nil {
        return; // 老档没有这个键
    }
    if !island_misc_is_kind(env, ach_in, dict_cls) {
        log!("[MOLECHEAT] island: island_misc.dat 的 achievementStateRecord 不是字典,跳过");
        return;
    }
    // [2026-09-25 第五轮遗留 ACH] 已解锁位与已解锁表的跨档一致性(规则见函数头)。判据照抄
    //   -[NewSceneAchievement checkInAlreadyUnlockList:]@0x33538c 那三条消息:NewSceneData sharedInstance →
    //   userInfoDataInNewScene → achieveAlreadyUnlock(selref 0xadd840),再 objectForKey:[NSNumber numberWithInt:id](0x3353ea)
    //   非 nil 即已解锁。不经宿主调原方法:要先 +shareInstance 造 NewSceneAchievement 单例,且 SAVE_HAS_DICT_AS_ARRAY
    //   止血臂置位时它恒返回 1,会把孤立项误判成已解锁而留下。
    let unlocked: id = {
        let ui_s = island_sel(env, "userInfoDataInNewScene"); // @8@0:4,getter 0x223cf4(纯 ivar 读)
        let ui: id = msg_send(env, (nsd, ui_s));
        if ui == nil {
            nil
        } else {
            let s = island_sel(env, "achieveAlreadyUnlock"); // @8@0:4,getter 0x323ad0(纯 ivar 读)
            let d: id = msg_send(env, (ui, s));
            // 只对真字典发 objectForKey:(对坏档伪字典数组发会置 SAVE_HAS_DICT_AS_ARRAY,见 load_island_userinfo 的 K2 注释);
            // nil / 伪字典一律按「不在表里」处理,与游戏自身判「未解锁」一致。
            if island_misc_is_kind(env, d, dict_cls) {
                d
            } else {
                nil
            }
        }
    };
    let nwi = island_sel(env, "numberWithInt:");
    let mut orphan: Vec<u32> = Vec::new();
    let fresh = island_alloc_init(env, "NSMutableDictionary");
    if fresh == nil {
        return;
    }
    let ak_s = island_sel(env, "allKeys");
    let keys: id = msg_send(env, (ach_in, ak_s));
    let n: crate::mem::GuestUSize = if keys != nil {
        msg_send(env, (keys, cnt_s))
    } else {
        0
    };
    let mut kept: Vec<(u32, u32)> = Vec::new();
    let mut dropped = 0u32;
    for i in 0..n {
        let key: id = msg_send(env, (keys, oai_s, i));
        let val: id = if key != nil {
            msg_send(env, (ach_in, ofk, key))
        } else {
            nil
        };
        if !island_misc_is_kind(env, key, num_cls) || !island_misc_is_kind(env, val, num_cls) {
            dropped += 1;
            continue;
        }
        let kv: u32 = msg_send(env, (key, uiv));
        let vv: u32 = msg_send(env, (val, uiv));
        // [2026-09-25 第五轮遗留 ACH] 带已解锁位但已解锁表里查不到 → 孤立位,整项丢弃(见函数头)。
        if vv & 0x1000_0000 != 0 {
            let listed = unlocked != nil && {
                // 与 0x3353ea 同一构键法(numberWithInt:,i32);宿主 NSNumber 的 hash/compare 跨 Int/LongLong 一致,
                // 能命中解档出来的 LongLong 键——游戏自己的 checkInAlreadyUnlockList: 本来就依赖这一点。
                let k2: id = msg_send(env, (num_cls, nwi, kv as i32));
                let o: id = msg_send(env, (unlocked, ofk, k2));
                o != nil
            };
            if !listed {
                orphan.push(kv);
                continue;
            }
        }
        let _: () = msg_send(env, (fresh, sfk, val, key));
        kept.push((kv, vv));
    }
    let set_s = island_sel(env, "setAchievementStateRecord:");
    let _: () = msg_send(env, (nsd, set_s, fresh));
    release(env, fresh);
    kept.sort_unstable();
    orphan.sort_unstable();
    let desc: Vec<String> = kept
        .iter()
        .map(|&(k, v)| {
            if v & 0x1000_0000 != 0 {
                format!("{}={:#x}", k, v)
            } else {
                format!("{}={}", k, v)
            }
        })
        .collect();
    log!(
        "[MOLECHEAT] island: 读回 island_misc.dat 岛成就累计 {} 项 [{}]{}{}",
        kept.len(),
        desc.join(","),
        if dropped > 0 {
            format!("(丢弃非数字项 {} 个)", dropped)
        } else {
            String::new()
        },
        if orphan.is_empty() {
            String::new()
        } else {
            format!(
                "(丢弃孤立已解锁位 {} 项 {:?}:已解锁表里没有这些成就(island_userinfo.dat 无档/坏档/落后于本档)→ 计数回到 0,免得下一次 +1 就重新解锁重发奖)",
                orphan.len(),
                orphan
            )
        }
    );
}

/// [2026-09-24 第四轮 K12] island_misc.dat 读档校验用:`[obj isKindOfClass:cls]`(c12@0:4#8),obj/cls 为 nil 时返回 false。
fn island_misc_is_kind(env: &mut Environment, obj: id, cls: id) -> bool {
    if obj == nil || cls == nil {
        return false;
    }
    let s = island_sel(env, "isKindOfClass:");
    msg_send(env, (obj, s, cls))
}

/// [2026-09-24 第四轮 K12 I7-05] 读回岛上沙滩 WC 小游戏「左左右右」的前三名成绩(island_misc_restore 调用)。
///
/// **病根**:前三名存在 NewSceneData.top3RecordOfMiniGame_(+152,槽 0xb05de0;紧挨着的 0xb05de4 是
/// mapFragments_,写错槽会把玩家的探险碎片数组指针覆盖掉)。唯一的填充来源是服务器 1062
/// -[NewSceneCommand parseMapDataWithPackageData:atIndex:](0x22b0ca 取选择子);玩法侧 -[WashRoomGame updateTop3Record]
/// (0x35c2a0 取表,0x35c40e numberWithInt: + insertObject:atIndex: 写入)与 -[WashRoomLevelChoose init](0x35cfa0 取表,
/// 0x35d1dc 按 count 判界后 stringWithFormat:"%d" 贴标签)只读写内存;回主村时 resetNewSceneDataExceptObjectData 在
/// 0x21e0c4 removeAllObjects。离线没有 1062 → 退岛重进就只剩本次会话打出来的成绩。
///
/// **做法**(补全原版该由服务器保管的数据):缺 top3RecordOfMiniGame 键 = 老档,跳过;有键就只保留 NSNumber 元素
/// (保持原顺序)灌进一张新 alloc 的 NSMutableArray——等价于「先清空再灌」,不会每次进岛翻倍——然后发
/// -[NewSceneData setTop3RecordOfMiniGame:]@0x223e54(v12@0:4@8,属性 `&,N`,0x223e70 走 _objc_setProperty 自带 retain
/// 并释放旧数组)再放掉我们的 +1。必须给可变数组:updateTop3Record 会对它 removeObjectAtIndex:/insertObject:atIndex:。
/// 接收者是 NewSceneData(不是 userInfoDataInNewScene),不直写 ivar。落盘见 island_misc_flush。
fn island_misc_restore_top3(env: &mut Environment, nsd: id, root: id) {
    let ofk = island_sel(env, "objectForKey:");
    let k = crate::frameworks::foundation::ns_string::get_static_str(env, ISLAND_MISC_KEY_TOP3);
    let src: id = msg_send(env, (root, ofk, k));
    if src == nil {
        return; // 老档没有这个键
    }
    let arr_cls = env.objc.get_known_class("NSArray", &mut env.mem);
    let num_cls = env.objc.get_known_class("NSNumber", &mut env.mem);
    if !island_misc_is_kind(env, src, arr_cls) {
        log!("[MOLECHEAT] island: island_misc.dat 的 top3RecordOfMiniGame 不是数组,跳过");
        return;
    }
    let fresh = island_alloc_init(env, "NSMutableArray");
    if fresh == nil {
        return;
    }
    let cnt_s = island_sel(env, "count");
    let oai_s = island_sel(env, "objectAtIndex:");
    let add_s = island_sel(env, "addObject:");
    let iv = island_sel(env, "intValue");
    let n: crate::mem::GuestUSize = msg_send(env, (src, cnt_s));
    let mut kept: Vec<i32> = Vec::new();
    let mut dropped = 0u32;
    for i in 0..n {
        let o: id = msg_send(env, (src, oai_s, i));
        if !island_misc_is_kind(env, o, num_cls) {
            dropped += 1;
            continue;
        }
        let _: () = msg_send(env, (fresh, add_s, o));
        let v: i32 = msg_send(env, (o, iv));
        kept.push(v);
    }
    let set_s = island_sel(env, "setTop3RecordOfMiniGame:");
    let _: () = msg_send(env, (nsd, set_s, fresh));
    release(env, fresh);
    log!(
        "[MOLECHEAT] island: 读回 island_misc.dat 小游戏前三 {:?}{}",
        kept,
        if dropped > 0 {
            format!("(丢弃非数字项 {} 个)", dropped)
        } else {
            String::new()
        }
    );
}

/// [P2b] 快照 TMMapData → mapData 的类型 key(只在"全表按 seqId 找不到、需要新增条目"时才用)。
/// ★订正(2026-09 审计,objc 元数据 superclass 实读):15 个 TMMapData* 类**全部直接继承 TMMapDataBase、互为兄弟**,
/// 并不存在"餐厅/公寓继承 TMMapDataShop"——判定顺序无所谓,"28" 也不能当父类兜底。表外的类(Building/装饰/
/// 黄鸭等)返回 None,由落盘时 merge_new_island_objects_into_mapdata 用活对象 [obj type] 定 key(=loadMapObjects: 读的键)。
fn island_class_to_key(env: &mut Environment, snap: id) -> Option<&'static str> {
    let isk = env
        .objc
        .register_host_selector("isKindOfClass:".to_string(), &mut env.mem);
    for (cls_name, key) in [
        ("TMMapDataRestaurant", "29"),
        ("TMMapDataApartment", "32"),
        ("TMMapDataCafeShop", "41"),
        ("TMMapDataShip", "39"),
        ("TMMapDataSuperShellTree", "40"),
        ("TMMapDataShop", "28"),
    ] {
        let cls = env.objc.get_known_class(cls_name, &mut env.mem);
        if cls != nil {
            let is: bool = msg_send(env, (snap, isk, cls));
            if is {
                return Some(key);
            }
        }
    }
    None
}

/// [2026-09-06 审计修] 在 mapData 的**全部** key 数组里按 objectSequenceId 找对象,返回(数组, 下标)。
/// 为什么要全表搜:mapData 的 key 是**对象 type**(loadMapObjects: 的 67-case 跳表键),而
/// island_class_to_key 只认得 6 个经营类;普通建筑/装饰/黄鸭等落在别的 key 上,按 key 定位必然落空。
/// 而 seqId 在整张 mapData 内唯一(NewSceneCommand.currentMaxSequenceId_ 全局自增),全表搜是安全的。
fn island_find_by_seqid(env: &mut Environment, md: id, seqid: i32) -> Option<(id, crate::mem::GuestUSize)> {
    if md == nil || seqid == 0 {
        return None;
    }
    let ak_s = env
        .objc
        .register_host_selector("allKeys".to_string(), &mut env.mem);
    let keys: id = msg_send(env, (md, ak_s));
    if keys == nil {
        return None;
    }
    let cnt_s = env
        .objc
        .register_host_selector("count".to_string(), &mut env.mem);
    let oai = env
        .objc
        .register_host_selector("objectAtIndex:".to_string(), &mut env.mem);
    let ofk = env
        .objc
        .register_host_selector("objectForKey:".to_string(), &mut env.mem);
    let seq_s = env
        .objc
        .register_host_selector("objectSequenceId".to_string(), &mut env.mem);
    let nk: crate::mem::GuestUSize = msg_send(env, (keys, cnt_s));
    for ki in 0..nk {
        let k: id = msg_send(env, (keys, oai, ki));
        if k == nil {
            continue;
        }
        let arr: id = msg_send(env, (md, ofk, k));
        if arr == nil {
            continue;
        }
        let n: crate::mem::GuestUSize = msg_send(env, (arr, cnt_s));
        for i in 0..n {
            let old: id = msg_send(env, (arr, oai, i));
            if old == nil {
                continue;
            }
            let oseq: i32 = msg_send(env, (old, seq_s));
            if oseq == seqid {
                return Some((arr, i));
            }
        }
    }
    None
}

/// [2026-09-06 审计修] 取 [NewSceneData sharedInstance].mapData(nil 安全)。
fn island_mapdata(env: &mut Environment) -> id {
    let nsd_cls = env.objc.get_known_class("NewSceneData", &mut env.mem);
    if nsd_cls == nil {
        return nil;
    }
    let sh = env
        .objc
        .register_host_selector("sharedInstance".to_string(), &mut env.mem);
    let nsd: id = msg_send(env, (nsd_cls, sh));
    if nsd == nil {
        return nil;
    }
    let md_s = env
        .objc
        .register_host_selector("mapData".to_string(), &mut env.mem);
    msg_send(env, (nsd, md_s))
}

/// [2026-09-16 黄金岛审查修] 取 [NewSceneData sharedInstance].userInfoDataInNewScene(nil 安全),
/// 与 island_mapdata 同构。岛上的等级/任务/剧情/工人/建设值都挂在这个对象上。
fn island_userinfo_data(env: &mut Environment) -> id {
    let nsd_cls = env.objc.get_known_class("NewSceneData", &mut env.mem);
    if nsd_cls == nil {
        return nil;
    }
    let sh = island_sel(env, "sharedInstance");
    let nsd: id = msg_send(env, (nsd_cls, sh));
    if nsd == nil {
        return nil;
    }
    let ui_s = island_sel(env, "userInfoDataInNewScene");
    msg_send(env, (nsd, ui_s))
}

// ════════ [2026-09-24 第四轮 K11] 超级贝壳树(32015)离线复活 ════════
// 原版这棵树的「成长值 / 36 小时倒计时起点 / 可收获标志」全部由服务器下发:
//   · 1085 回包 -[NetworkManager parseSuperShellTreeInfoFromServer:pos:len:]@0x1c0790 按 0x1c07ea
//     getUniqueObjectByObjectId:32015 找到活树,0x1c0862 setGrowthValue:、0x1c08ba setBeginCountDownTime:,
//     然后 parseData 在 0xe74e8 起把回包分发给 NetworkManager.delegateSuperShellTree 的 onCommandReceived:;
//   · 可收获标志 GameData.canHarvestSuperShellTree_ 全二进制唯一写入点是圣诞奖励回包
//     -[NetworkManager parseChristmasRewardFlagFromServer:pos:len:]@0x1c074a。
// 离线三者都没人写 → 树点了只 unselect(processTouched 0x36acee beq)、面板永不弹、头顶永不出收获图标。
// 这里补一个离线等价的「服务器应答」,让原版 onCommandReceived:/updateView/收获链自己跑。

/// 超级贝壳树的物品号(propertyHV 32015,limit_count=1;原版回包解析在 0x1c07de `movw r2,#0x7d0f` 查活表)。
const SHELLTREE_OBJECT_ID: i32 = 32015;
/// 成长值满值:-[NewGameManager activateWaterSuperShellTree]@0x2469c2 `cmp r0,#0x13` + `it hi` + `pophi`,>19 即浇满。
const SHELLTREE_FULL_GROWTH: u32 = 20;
/// [2026-09-24 第四轮 K11 I2-01] 离线「服务器侧」贝壳树状态:倒计时起点(CFAbsoluteTime 秒,0=没有进行中的倒计时)
///   与成长值。只在应答(moleIslandShellTreeInfo)、收获/删除时的重置(resetSuperShellTreeInfo)与读档时改写。
static SHELLTREE_BC: AtomicU32 = AtomicU32::new(0);
static SHELLTREE_GV: AtomicU32 = AtomicU32::new(0);
/// [2026-09-24 第四轮 集成补漏] 本次进岛因 island_map.dat 缺失/无效回退到默认岛,而 island_shelltree.dat 还在原路径 →
///   本会话不读也不覆盖它(与 K1 对 island_ships.dat 的做法同一规则)。每次进岛在 build_default_island_mapdata 开头清零。
static SHELLTREE_HOLD_FOR_DEFAULT: AtomicBool = AtomicBool::new(false);

/// [2026-09-24 第四轮 K11 I2-01] 取活表里的超级贝壳树,与原版 1085 回包解析同法:0x1c07d6 [ObjectManager sharedManager]
///   → 0x1c07ea getUniqueObjectByObjectId:32015(签名 @12@0:4i8;@0x41dbc 只返回 isFinished 的唯一物件)
///   → 0x1c0820 isKindOfClass:[SuperShellTree class]。没有(还没建好/已删除/不在岛上)返回 nil。
fn island_shelltree_live(env: &mut Environment) -> id {
    let om_cls = env.objc.get_known_class("ObjectManager", &mut env.mem);
    let tree_cls = env.objc.get_known_class("SuperShellTree", &mut env.mem);
    if om_cls == nil || tree_cls == nil {
        return nil;
    }
    let sm = island_sel(env, "sharedManager");
    let om: id = msg_send(env, (om_cls, sm));
    if om == nil {
        return nil;
    }
    let g = island_sel(env, "getUniqueObjectByObjectId:");
    let obj: id = msg_send(env, (om, g, SHELLTREE_OBJECT_ID));
    if obj == nil {
        return nil;
    }
    let isk = island_sel(env, "isKindOfClass:");
    let is_tree: bool = msg_send(env, (obj, isk, tree_cls));
    if is_tree {
        obj
    } else {
        nil
    }
}

/// [2026-09-24 第四轮 K11 I2-01 / I3-3] 离线等价的 1085「贝壳树信息」回包。由 getSuperShellTreeInfo: 臂用
///   performSelector:withObject:afterDelay:0 排到运行循环 perform 相位,接收者是 NetworkManager(r0),栈上没有游戏方法体,
///   可以自由发宿主消息;选择子由 intercept 无条件接住(NetworkManager 不实现它)。
///   ① 复刻 parseSuperShellTreeInfoFromServer: 的写入:有活树时 setGrowthValue:(0x36af14,v12@0:4L8)、
///      setBeginCountDownTime:(0x36b870,v12@0:4L8)。取值 = 离线「服务器侧」状态;倒计时起点为 0(新树或刚收获)时
///      开始新一轮:起点=当前岛时钟、成长值=20。原版成长值要靠好友来浇水(activateWaterSuperShellTree 只在串门
///      gameMode 6 生效),离线没有好友,这里是移植者自拟的设计等价「好友已浇满」,不是原版数据。
///      purchaseTime_ 一律不碰:它是「首次收获时刻」,只由原版 setHarvestTimes:@0x36af46 写(树的寿命从它起算)。
///   ② 复刻 parseData 的分发(0xe74e8-0xe751e):对 NetworkManager.delegateSuperShellTree 发 onCommandReceived:(代理不在
///      或不响应时退回活树本身)。原版 onCommandReceived:@0x36b784 自己收加载遮罩(0x36b7b4 hideLoadingLayer)→ [nil errorID]
///      为 0 → m_view 在(showInfoView 路径)就 showWithTarget:self selector:onViewClosed 弹面板 → updateView 刷新
///      倒计时/收获图标 → activateWaterSuperShellTree(自家岛 0x246968 gameMode!=6 早退)。参数传 nil:
///      唯一读它的是 0x36b7c6 [r5 errorID],nil 消息返回 0 = 「成功」。
///   ③ 既没有代理也没有活树:只收掉 showInfoView 在 0x36aea6 挂上的加载遮罩,不留永不消失的转圈。
fn island_shelltree_answer(env: &mut Environment) {
    let nm: id = Ptr::from_bits(env.cpu.regs()[0]);
    let tree = island_shelltree_live(env);
    if tree != nil {
        let mut bc = SHELLTREE_BC.load(O);
        let mut gv = SHELLTREE_GV.load(O);
        let fresh = bc == 0;
        if fresh {
            bc = now_cf_secs().max(1.0) as u32;
        }
        // 倒计时一旦开始,原版的成长值必然已浇满(满了服务器才开始 36 小时),离线同样保持满值。
        if gv < SHELLTREE_FULL_GROWTH {
            gv = SHELLTREE_FULL_GROWTH;
        }
        let s_gv = island_sel(env, "setGrowthValue:");
        let _: () = msg_send(env, (tree, s_gv, gv));
        let s_bc = island_sel(env, "setBeginCountDownTime:");
        let _: () = msg_send(env, (tree, s_bc, bc));
        SHELLTREE_BC.store(bc, O);
        SHELLTREE_GV.store(gv, O);
        island_mark_dirty();
        log!(
            "[MOLECHEAT] island: 贝壳树应答 bc={} gv={}{}",
            bc,
            gv,
            if fresh { "(开始新一轮 36 小时倒计时)" } else { "(续上已有倒计时)" }
        );
    } else {
        log!("[MOLECHEAT] island: 贝壳树应答:活表里没有已建好的贝壳树(32015),只做回包分发/收加载遮罩");
    }
    let ocr = island_sel(env, "onCommandReceived:");
    let mut target: id = nil;
    if nm != nil && env.objc.object_has_method_named(&env.mem, nm, "delegateSuperShellTree") {
        let g = island_sel(env, "delegateSuperShellTree");
        let d: id = msg_send(env, (nm, g));
        if d != nil {
            let rs = island_sel(env, "respondsToSelector:");
            let responds: bool = msg_send(env, (d, rs, ocr));
            if responds {
                target = d;
            }
        }
    }
    if target == nil {
        target = tree;
    }
    if target != nil {
        let _: () = msg_send(env, (target, ocr, nil));
    } else {
        let ll_cls = env.objc.get_known_class("LoadingLayer", &mut env.mem);
        if ll_cls != nil {
            let sh = island_sel(env, "sharedInstance");
            let ll: id = msg_send(env, (ll_cls, sh));
            if ll != nil {
                let hide = island_sel(env, "hideLoadingLayer");
                let _: () = msg_send(env, (ll, hide));
            }
        }
    }
}

/// [2026-09-24 第四轮 K11 I2-04] 贝壳树旁路档。取证:TMMapDataSuperShellTree 只有 purchaseTime_(+24)/harvestTimes_(+28)
///   两个 ivar,encodeWithCoder:@0xce3a8 也只编这两个;+[NewGameManager saveTMMapDataFromObject:] 的 type==0x28 分支
///   (0x244660 起)同样只写 setPurchaseTime:/setHarvestTimes:。活树的 beginCountDownTime_(+356)与 growthValue_(+360)
///   原版每次进岛由 1085 回包重新下发,离线没有服务器 → 退岛再进倒计时从头来。这里把离线「服务器侧」状态存成
///   根字典 {beginCountDownTime: NSNumber(u32,CF 秒), growthValue: NSNumber(u32), savedAt: NSNumber(double,落盘时刻,诊断用)},
///   树已删除时写空字典。isAvailable_(+364)不存:它是 updateView 从 purchaseTime_ 现算的派生量(0x36b1b2 在重算分支里),
///   而 purchaseTime/harvestTimes 已随 island_map.dat 的 TMMapDataSuperShellTree 持久化、purchaseTime 已在 ISLAND_TIME_FIELDS。
///   growthValue 是计数(上限 20),不进纪元迁移;倒计时起点的「未来值」在读档时夹到现在。
const SHELLTREE_FILE: &str = "island_shelltree.dat";

/// [2026-09-24 第四轮 K11 I2-04] 解析侧档根对象 → (倒计时起点, 成长值)。根不是字典返回 None;缺键或值不是 NSNumber 按 0
///   (不对非 NSNumber 发数值消息,坏档/手改档不会落到未实现的选择子上)。
fn island_shelltree_read(env: &mut Environment, root: id) -> Option<(u32, u32)> {
    if root == nil {
        return None;
    }
    let dict_cls = env.objc.get_known_class("NSDictionary", &mut env.mem);
    let num_cls = env.objc.get_known_class("NSNumber", &mut env.mem);
    if dict_cls == nil || num_cls == nil {
        return None;
    }
    let isk = island_sel(env, "isKindOfClass:");
    let is_dict: bool = msg_send(env, (root, isk, dict_cls));
    if !is_dict {
        return None;
    }
    let ofk = island_sel(env, "objectForKey:");
    let uiv = island_sel(env, "unsignedIntValue");
    let get = |env: &mut Environment, key: &'static str| -> u32 {
        let k = crate::frameworks::foundation::ns_string::get_static_str(env, key);
        let v: id = msg_send(env, (root, ofk, k));
        if v == nil {
            return 0;
        }
        let is_num: bool = msg_send(env, (v, isk, num_cls));
        if !is_num {
            return 0;
        }
        msg_send(env, (v, uiv))
    };
    let bc = get(env, "beginCountDownTime");
    let gv = get(env, "growthValue");
    Some((bc, gv))
}

/// [2026-09-24 第四轮 K11 I2-04] 组侧档根字典(+1 NSMutableDictionary,调用方 release)。entry 为 None = 树已删除,写空字典。
///   NSNumber 都是自动释放对象,放进字典后不 release;键用 get_static_str(不泄漏 +1 串)。
fn island_shelltree_root(env: &mut Environment, entry: Option<(u32, u32)>) -> id {
    let root = island_alloc_init(env, "NSMutableDictionary");
    if root == nil {
        return nil;
    }
    if let Some((bc, gv)) = entry {
        let num_cls = env.objc.get_known_class("NSNumber", &mut env.mem);
        let n_u32 = island_sel(env, "numberWithUnsignedInt:");
        let n_f64 = island_sel(env, "numberWithDouble:");
        let sfk = island_sel(env, "setObject:forKey:");
        let bc_num: id = msg_send(env, (num_cls, n_u32, bc));
        let gv_num: id = msg_send(env, (num_cls, n_u32, gv));
        let at_num: id = msg_send(env, (num_cls, n_f64, now_cf_secs()));
        for (key, num) in [
            ("beginCountDownTime", bc_num),
            ("growthValue", gv_num),
            ("savedAt", at_num),
        ] {
            if num == nil {
                continue;
            }
            let k = crate::frameworks::foundation::ns_string::get_static_str(env, key);
            let _: () = msg_send(env, (root, sfk, num, k));
        }
    }
    root
}

/// [2026-09-24 第四轮 K11 I2-04] 进岛读档(K1 的 island_after_layout_ready 挂钩调用):此刻活树还没建(loadMapObjects 在
///   更晚的 loadNewScene 里),只把侧档读进离线状态,等 initWithMapData:type: 0x36a846 发的 getSuperShellTreeInfo: 应答时
///   再经真 setter 写到活树上。倒计时起点比现在晚 60 秒以上(改过系统时间/时间旅行后回退)就夹到现在,免得 36 小时永远走不完。
///   island_map.dat 坏档保护中(内存里是默认岛,没有这棵树)时不读,免得以后新买的树继承旧档的倒计时。
fn island_shelltree_load(env: &mut Environment) {
    SHELLTREE_BC.store(0, O);
    SHELLTREE_GV.store(0, O);
    // [2026-09-24 第四轮 集成补漏] 布局档缺失/无效回退默认岛时保住贝壳树侧档:默认岛布局里没有树,不拦的话首个节拍
    //   island_shelltree_flush 按「布局里没有树 = 树已删除」写空字典,玩家事后把原布局档放回,树回来了倒计时却从头开始
    //   (最多白等 36 小时)。这里置保留位(island_hold_file)后直接返回、不走 island_sidecar_load(它读档成功会
    //   island_note_load_ok 清位),保留位让 island_sidecar_save → island_save_blocked 本会话跳过它(只打「本会话保留」日志,
    //   不弹坏档提示——[2026-09-25 第五轮遗留 HOLD] 以前直接写坏档掩码,完好的贝壳树档被报成「损坏且无法隔离」);
    //   下次走读档岛分支时本标志为假,照常读档清位。
    if SHELLTREE_HOLD_FOR_DEFAULT.load(O) {
        island_hold_file(ISLAND_FILE_SHELLTREE);
        log!("[MOLECHEAT] island: island_map.dat 缺失/无效(当前是默认岛),本会话不读也不覆盖 island_shelltree.dat");
        return;
    }
    if (ISLAND_LOAD_FAILED.load(O) & ISLAND_FILE_MAP) != 0 {
        log!("[MOLECHEAT] island: island_map.dat 坏档保护中(当前是默认岛),不读 island_shelltree.dat");
        return;
    }
    let root = island_sidecar_load(env, SHELLTREE_FILE, ISLAND_FILE_SHELLTREE);
    if root == nil {
        return; // 无档(或坏档已由 island_sidecar_load 隔离/保护):按新树处理
    }
    let Some((mut bc, mut gv)) = island_shelltree_read(env, root) else {
        log!("[MOLECHEAT] island: island_shelltree.dat 根对象不是字典,按无档处理(下次落盘覆盖)");
        return;
    };
    let now = now_cf_secs();
    if bc != 0 && (bc as f64) > now + 60.0 {
        let nb = now.max(1.0) as u32;
        log!("[MOLECHEAT] island: 贝壳树倒计时起点在未来({} > 现在 {:.0})→ 夹到现在 {}", bc, now, nb);
        bc = nb;
    }
    if gv > SHELLTREE_FULL_GROWTH {
        gv = SHELLTREE_FULL_GROWTH;
    }
    SHELLTREE_BC.store(bc, O);
    SHELLTREE_GV.store(gv, O);
    log!("[MOLECHEAT] island: 读回 island_shelltree.dat(贝壳树倒计时起点 bc={} 成长值 gv={})", bc, gv);
}

/// [2026-09-24 第四轮 K11 I2-04] 落盘(K1 的 island_flush_extras 挂钩调用;此刻活表仍满载岛对象、新放置的建筑已合并进 mapData)。
///   · 有活树:读 beginCountDownTime(0x36b860,L8@0:4)/growthValue(0x36b880)。唯一例外:活树起点为 0 而离线状态非 0 ——
///     只会出现在「读档建树后、getSuperShellTreeInfo: 应答还没跑到」的窗口(initWithMapData:type: 不恢复这两项),
///     此时以离线状态为准,免得进岛那一拍的节拍落盘把正在走的 36 小时抹成 0。收获时重置臂先把离线状态清零、原版再把
///     活树起点置 0,两者一致,不受这条影响。
///   · 布局里没有 TMMapDataSuperShellTree(树已删除/收纳)→ 写空字典并清离线状态,不管活表里还查不查得到树:
///     -[ObjectManager uniqueObjects_] 只在 addObject:(0x43b12,limit_count==1)写入、removeAllObjects(0x46746)清空,
///     removeObject:@0x44198 不动它 → onChooseDelete/收纳之后那棵树仍被字典持有,getUniqueObjectByObjectId: 照样返回它
///     (isFinished 也还是 1)。只看活表会把已删掉的树的倒计时写回侧档,下次买的新树直接继承旧倒计时;
///     布局是 merge_new_island_objects_into_mapdata 刚并过新放置建筑、删除/收纳已由 deleteObjectFromServer: 臂移除的结果,可信。
///   · 布局里有但活表里还没有(还没加载成活对象)→ 不写,保留侧档原样。
///   只在岛上落盘;island_map.dat 坏档保护中(内存是默认岛)不写,与 island_ships.dat 同口径。
fn island_shelltree_flush(env: &mut Environment) -> Option<String> {
    if !ON_ISLAND.load(O) {
        return None;
    }
    if (ISLAND_LOAD_FAILED.load(O) & ISLAND_FILE_MAP) != 0 {
        // [2026-09-25 第五轮遗留 HOLD] 闩锁用 ISLAND_HOLD_LOGGED(每次进岛清零),不占坏档提示的首次闩锁 ISLAND_BLOCK_LOGGED。
        let lb = ISLAND_FILE_SHELLTREE << ISLAND_HOLD_LOGGED_MAPGATE;
        if (ISLAND_HOLD_LOGGED.fetch_or(lb, O) & lb) == 0 {
            log!("[MOLECHEAT] island: 跳过落盘 island_shelltree.dat(island_map.dat 坏档保护中,当前是默认岛)");
        }
        return None;
    }
    let in_layout = island_all_objects(env)
        .iter()
        .any(|(_, cname)| cname == "TMMapDataSuperShellTree");
    let entry = if !in_layout {
        // 树已删除/收纳(见函数注释:活表里可能还残留着它,不能以活表为准)。
        SHELLTREE_BC.store(0, O);
        SHELLTREE_GV.store(0, O);
        None
    } else {
        let tree = island_shelltree_live(env);
        if tree == nil {
            return None;
        }
        let g_bc = island_sel(env, "beginCountDownTime");
        let g_gv = island_sel(env, "growthValue");
        let bc: u32 = msg_send(env, (tree, g_bc));
        let gv: u32 = msg_send(env, (tree, g_gv));
        let cache_bc = SHELLTREE_BC.load(O);
        if bc == 0 && cache_bc != 0 {
            Some((cache_bc, SHELLTREE_GV.load(O)))
        } else {
            Some((bc, gv))
        }
    };
    let root = island_shelltree_root(env, entry);
    if root == nil {
        return None;
    }
    let r = island_sidecar_save(env, SHELLTREE_FILE, ISLAND_FILE_SHELLTREE, root);
    release(env, root);
    log_dbg!("[MOLECHEAT] island: 贝壳树侧档内容 {:?}(None=树已删除,写空字典)", entry);
    r
}

/// [2026-09-24 第四轮 K11 I2-04] 岛档计时快进(K4 的 island_ff_extras 挂钩调用,只在主村、离线、不在岛会话时):
///   把侧档里的倒计时起点回拨 secs 秒,等价于这段时间已经流逝;不低于 1(0 的语义是「没有进行中的倒计时」,
///   会让下次查询重开一轮)。起点为 0 或无档不动。离线状态不用改:下次进岛 island_after_layout_ready 会重读侧档。
fn island_shelltree_ff(env: &mut Environment, secs: f64) {
    if !(secs > 0.0) {
        return;
    }
    let root = island_sidecar_load(env, SHELLTREE_FILE, ISLAND_FILE_SHELLTREE);
    let Some((bc, gv)) = island_shelltree_read(env, root) else {
        return;
    };
    if bc == 0 {
        return;
    }
    let nb = ((bc as f64) - secs).max(1.0) as u32;
    let out = island_shelltree_root(env, Some((nb, gv)));
    if out == nil {
        return;
    }
    let r = island_sidecar_save(env, SHELLTREE_FILE, ISLAND_FILE_SHELLTREE, out);
    release(env, out);
    log!(
        "[MOLECHEAT] island: 快进 island_shelltree.dat:贝壳树倒计时起点 {} → {}(回拨 {:.0} 秒)→ {}",
        bc,
        nb,
        secs,
        r.unwrap_or_else(|| "未写入".to_string())
    );
}

/// [P2b 经营进度回写] 升级餐厅/雇用公寓/出海等改的是活建筑,游戏把快照喂 setModObjectToServer:
/// (离线被吞、从不写回 mapData)→ 退岛 archive 的只是进岛初始态、经营进度丢。这里把快照按
/// objectSequenceId 写回 [NewSceneData mapData][key] 数组(find→replace,无则 add),使 island_map.dat
/// 能存到最新经营态。全程 nil-guard;seqId==0(未分配)或非核心经营类则跳过(安全 no-op,不污染)。
fn writeback_island_object(env: &mut Environment, snap: id) {
    if snap == nil {
        return;
    }
    let seq_s = env
        .objc
        .register_host_selector("objectSequenceId".to_string(), &mut env.mem);
    let seqid: i32 = msg_send(env, (snap, seq_s));
    if seqid == 0 {
        return;
    }
    let md = island_mapdata(env);
    if md == nil {
        return;
    }
    // ★先全表按 seqId 找(2026-09-06 审计修):原来只在 island_class_to_key 给出的那一个 key 里找,
    //   而该表只认 6 个经营类 → 建设庄园买的普通建筑/装饰/黄鸭等的经营态改动全部静默丢弃
    //   (且原方法还被 return true 吞掉,连原版的缓冲都没进)。seqId 全局唯一,全表搜是精确的。
    if let Some((arr, idx)) = island_find_by_seqid(env, md, seqid) {
        let rep = env.objc.register_host_selector(
            "replaceObjectAtIndex:withObject:".to_string(),
            &mut env.mem,
        );
        let _: () = msg_send(env, (arr, rep, idx, snap));
        // [扫描修 2026-09-15] F10-6 岛上每次升级/雇用/出海都会走这里,逐次日志降为 log_dbg!。
        log_dbg!(
            "[MOLECHEAT] island: 经营态写回 mapData seqId={} (replace @{})",
            seqid,
            idx
        );
        return;
    }
    // 全表都没有 → 这是个还没进 mapData 的对象,需要新建条目,此时才需要知道该放进哪个 key。
    let key = match island_class_to_key(env, snap) {
        Some(k) => k,
        None => {
            // 类不在表内:留给退岛时的 merge_new_island_objects_into_mapdata 用活对象的
            // [obj type] 定 key(那是 loadMapObjects: 读 mapData 用的同一个键),这里安全跳过。
            return;
        }
    };
    // [扫描修 2026-09-15] F10-7 key 来自 island_class_to_key(&'static str)→ 用 get_static_str,不再泄漏 +1 串。
    let keystr = crate::frameworks::foundation::ns_string::get_static_str(env, key);
    let ofk = env
        .objc
        .register_host_selector("objectForKey:".to_string(), &mut env.mem);
    let mut arr: id = msg_send(env, (md, ofk, keystr));
    // [2026-09-24 第四轮 K2 I2-4] 新建分支的 +1 由本函数平衡,见下方 release。
    let mut created = false;
    if arr == nil {
        arr = island_alloc_init(env, "NSMutableArray");
        if arr == nil {
            return;
        }
        created = true;
        let sfk = env
            .objc
            .register_host_selector("setObject:forKey:".to_string(), &mut env.mem);
        let _: () = msg_send(env, (md, sfk, arr, keystr));
    }
    let add = env
        .objc
        .register_host_selector("addObject:".to_string(), &mut env.mem);
    let _: () = msg_send(env, (arr, add, snap));
    // [2026-09-24 第四轮 K2 I2-4] island_alloc_init 给的是 alloc+init 的 +1;可变字典 setObject:forKey: 已自己 retain,
    //   这份 +1 原来无人平衡,每新建一个类型桶就泄漏一个数组。只在新建分支放(objectForKey: 取回的既有数组是 +0,
    //   绝不能 release)。放在 addObject: 之后而不是紧跟 setObject:forKey::mapData 若是坏档塌成的伪字典
    //   (NSMutableArray 的 setObject:forKey: 是吞掉不存的空操作,见 ns_array.rs)就没人 retain,先放会让
    //   addObject: 打到已释放对象;放在最后则两种情况都平衡(正常时 md 持有,伪字典时数组连同 snap 的那次 retain 一起释放)。
    if created {
        release(env, arr);
    }
    log_dbg!(
        "[MOLECHEAT] island: 经营态写回 mapData[key={}] seqId={} (add)",
        key,
        seqid
    );
}

/// [审计修 2026-09-11] 当前 CFAbsoluteTime 秒数(2001-01-01 纪元)。游戏的"服务器时间"就是这个纪元。
/// [扫描修 2026-09-15] F7-5 加上开发者「时间旅行」偏移 crate::libc::time::time_offset_secs()。
///   根因:W13 让 CFAbsoluteTimeGetCurrent/time()/gettimeofday/NSDate 等 guest 墙钟源统一加偏移;这里若不加,
///   黄金岛 getCurrentServerTime 钩子(岛上计时)、作物瞬熟算的 beginTime 目标、cf_fix_residue 的"未来"判据
///   都会和游戏读到的时钟差一个偏移(岛计时整体落后、残留修正误判)。偏移只增不减、在线模式由 mole_dev 拒绝设置,
///   所以无条件相加即可;单调时钟(Instant/mach_absolute_time)不受影响,本文件的节拍节流仍用 Instant。
/// [2026-09-24 第四轮 K4 I4-05] 改成【单调】实现,墙钟取值挪到 wall_cf_secs。
///   根因:原版 -[NewSceneTimer getCurrentServerTime]@0x22f60c 返回 latestServerTime_(+8)+currentTimerCount_(+12)
///   (0x22f67e-0x22f68a),计数器由每秒调度一次的 -[NewSceneTimer timeCounterAdded]@0x22f54c(`adds r2,#1`)累加,
///   会话内与设备时钟无关、只增不减;回前台时原版重新向服务器 getServerTime 对时。以前这里直读宿主墙钟,
///   系统时间一往回拨,岛上的「现在」当场倒退,刚写下的 beginTime/beginDiscoverTime/beginUpgradeTime 全变成未来值
///   (DiscoveryShip 完成判据 0x361e4e vsub + 0x361e56 vcmpe 恒判未完成),还会被节拍落盘写进 island_map.dat。
///   做法(移植者自拟的离线等价):t = max(上次返回值 + 距上次的单调流逝, 墙钟 CF 秒 + 时间旅行偏移)。
///   墙钟回拨 → 按单调时钟继续走、不倒退;休眠后墙钟领先 → 向前追平(等价原版回前台对时);时间旅行偏移只增不减,
///   仍即时生效。进程内状态,重启后从墙钟重新起算(与原版每次登录由服务器 1065 重新对时同理)。
///   用它的:getCurrentServerTime 离线臂、纪元迁移 migrate_island_timestamps、cf_fix_residue 的判据、未来时间戳收敛 island_clamp_future_timestamps;
///   [2026-09-25 第五轮遗留 MISC-4] 另有宿主侧「服务器」逻辑:mole_activity 的 now_cf_u32 / local_date / local_today_and_midnight
///   (签到、海底寻宝、每日任务 1074、折扣 1049/1073、节日与烟花的日界与时间戳)和 mole_items 的 local_wall_secs(节日商店、
///   进村连续登录日界),让宿主「服务器」与游戏经 getCurrentServerTime 看到的「现在」同源,宿主时间回拨时两边日界不再差一天。
///   该臂主村与岛共用(selref 0xade774 共 86 处):主村水塔 -[WaterTower innerupdate:]、-[RewardBox currentTime]、
///   -[DailySignLayer getServerTime]、各活动倒计时也随之单调,与原版「服务器时间不随设备时钟回拨」一致;
///   主村作物进度 -[CropInfoView updateObjectProgress:] 在主村分支直读 CFAbsoluteTimeGetCurrent(0xc435e),不受影响。
///   ★游戏自己直读 CFAbsoluteTimeGetCurrent 的计时(作物 -[Farm innerupdate:]、NPC 冷却 -[NpcActor checkGiftMode:]
///   0xef9de)不走 NewSceneTimer,凡是要与它们对齐的地方用 wall_cf_secs,不要用本函数。
pub(crate) fn now_cf_secs() -> f64 {
    let wall = wall_cf_secs();
    let now = Instant::now();
    let mut g = ISLAND_MONO_CLOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (t, lead_before) = match *g {
        Some((last_t, last_at, last_lead)) => {
            let mono = last_t + now.saturating_duration_since(last_at).as_secs_f64();
            (if wall > mono { wall } else { mono }, last_lead)
        }
        None => (wall, 0.0),
    };
    let lead = t - wall;
    *g = Some((t, now, lead));
    drop(g);
    // 墙钟回拨(领先量突增)/追平时各打一行,供无头测试核对;平时不打印(领先量稳定,不会刷屏)。
    if lead - lead_before > 2.0 {
        log!(
            "[MOLECHEAT] island: 宿主墙钟回拨约 {:.0} 秒 → 岛时钟按单调计时继续 t={:.0}(墙钟 {:.0},领先 {:.0} 秒)",
            lead - lead_before,
            t,
            wall,
            lead
        );
    } else if lead_before > 2.0 && lead <= 0.0 {
        log!(
            "[MOLECHEAT] island: 宿主墙钟已追上岛时钟 t={:.0}(此前领先 {:.0} 秒)",
            t,
            lead_before
        );
    }
    t
}

/// [2026-09-24 第四轮 K4 I4-05] now_cf_secs 的单调状态:(上次返回的 CF 秒, 当时的 Instant, 当时领先墙钟的秒数)。
static ISLAND_MONO_CLOCK: Mutex<Option<(f64, Instant, f64)>> = Mutex::new(None);

/// [2026-09-24 第四轮 K4 I4-05] guest 可见的墙钟 CFAbsoluteTime 秒(SystemTime::now + 时间旅行偏移,
/// 即原 now_cf_secs 的实现,与 touchHLE 的 CFAbsoluteTimeGetCurrent 同源)。游戏直读 CFAbsoluteTimeGetCurrent 的
/// 计时(作物、NPC 冷却)要和它对齐,不能用单调的 now_cf_secs。
fn wall_cf_secs() -> f64 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(978307200.0);
    unix - 978307200.0 + crate::libc::time::time_offset_secs() as f64
}

/// [审计修 2026-09-11] unix 纪元残留 → CFAbsoluteTime。2026-09-06~11 之间旧的时钟修复误把 unix 秒当服务器时间,
/// 可能在存档里留下"比真实时间快约 31 年"的时间戳:DiscoveryShip 负差值不会自愈,会一直卡到 2057 年。
/// 规则:v > now+半个纪元差 且 v < 4294967295(NewSceneQuest finish 的哨兵值)→ 减 978307200。0 与小值一律不动:
/// 0 有"未开始/冷却已结束"语义;旧小基准值的差值为正=到时即完成,属良性(取证结论)。
/// [复核修 2026-09-15] R7-2:判据从"比现在晚 1 天以上"收紧到"比现在晚半个纪元差(978307200/2 秒≈15.5 年)以上"。
///   根因:开发者「时间旅行」偏移只在进程内生效、不落盘;前进超过 1 天后岛上存下的时间戳,重启后都比现实晚 1 天以上,
///   旧判据会把它们当 unix 残留减掉 978307200(变成约 1995 年),并随下次落盘写进 island_*.dat,不可逆。
///   真正的残留比 CF 时间超前约 31 年,新判据仍能命中(残留写下后 15.5 年内都能识别,2026-09 的残留到 2042 年仍可修);
///   时间旅行累计前进不到 15.5 年不会误判。
fn cf_fix_residue(v: f64, now_cf: f64) -> Option<f64> {
    const RESIDUE_MIN_LEAD: f64 = 978307200.0 * 0.5;
    if v > now_cf + RESIDUE_MIN_LEAD && v < 4294967295.0 {
        Some(v - 978307200.0)
    } else {
        None
    }
}

/// [深扫修 2026-09-11] #11「作物瞬熟」:-[Farm innerupdate:](及 FlowerFarm/FruitFarm 继承)的前置钩子。
/// 反汇编 0x48590-0x4874e:
///   · 0x485aa 读 farmState_(ivar 槽 0xb033e0),≠4(非生长中)直接去 unschedule,不算时间;
///   · 0x485ce elapsed = CFAbsoluteTimeGetCurrent − beginTime(Object ivar,经 __nl_symbol_ptr 0x9c8064 → 槽 0xb03358);
///     elapsed<0 时把 beginTime 重置成 now;
///   · 0x48614-0x4863a 先比 elapsed ≥ matureTime+witherTime(f32,槽 0xb033d0/0xb033d4)→ 枯萎(unschedule + cropWitherHandler:0),
///     再比 elapsed ≥ matureTime → cropStage_(槽 0xb033d8)=4 + cropMatureHandler;否则按 elapsed/(mature*0.25) 算生长阶段。
/// 做法:生长中且未成熟时,把 beginTime 写成 now − matureTime − 0.5,让真方法这一拍算出的 elapsed 刚好越过成熟点、
/// 又远小于 matureTime+witherTime(要求 witherTime>2s;否则不动,免得把作物推进枯萎分支——开着「永不枯萎」时枯萎事件
/// 被吞、innerupdate: 已被 unschedule,地块会卡死不成熟)。偏移一律从 guest 的 _OBJC_IVAR 槽现读(兼容 touchHLE 非脆弱
/// ivar 修正写回),不写死。只写一个 double ivar,不发消息、不碰寄存器;beginTime 会随 map.dat 落盘,关掉开关后作物保持
/// 已成熟,之后按原版计时枯萎(与"瞬熟"语义一致)。
fn farm_instant_mature(env: &mut Environment) {
    let recv = env.cpu.regs()[0];
    // [2026-09-16] G-03 主体拆成单地块接口 farm_instant_mature_at(菜单「一键收获全部」共用),钩子行为不变。
    let _ = farm_instant_mature_at(env, recv);
}

/// [2026-09-16] G-03 Farm 相关 ivar 偏移 [beginTime, farmState_, cropStage_, matureTime, witherTime],从 guest 的 _OBJC_IVAR 槽现读
/// (兼容 touchHLE 非脆弱 ivar 修正写回)。原样从 farm_instant_mature 里抽出来给钩子和菜单共用;槽内容不符或偏移越界返回 None。
fn farm_ivar_offsets(env: &Environment) -> Option<[u32; 5]> {
    // __nl_symbol_ptr 0x9c8064 静态绑定到 _OBJC_IVAR_$_Object.beginTime(0xb03358);不符说明二进制不对,直接放弃。
    let begin_slot: u32 = env.mem.read(ConstPtr::<u32>::from_bits(0x9c8064));
    if begin_slot != 0xb03358 {
        return None;
    }
    let offs: [u32; 5] = [
        env.mem.read(ConstPtr::<u32>::from_bits(begin_slot)),
        env.mem.read(ConstPtr::<u32>::from_bits(0xb033e0)),
        env.mem.read(ConstPtr::<u32>::from_bits(0xb033d8)),
        env.mem.read(ConstPtr::<u32>::from_bits(0xb033d0)),
        env.mem.read(ConstPtr::<u32>::from_bits(0xb033d4)),
    ];
    // Farm instanceSize=404;偏移越界说明槽没按预期初始化,放弃(宁可不瞬熟也不乱写内存)。
    if offs.iter().any(|&o| o == 0 || o >= 0x1000) {
        return None;
    }
    Some(offs)
}

/// [2026-09-16] G-03 读地块的 (farmState_, cropStage_),菜单「一键收获全部」据此分类。只读内存、不发消息;偏移读不到返回 None。
pub(crate) fn farm_state_stage(env: &Environment, recv: u32) -> Option<(i32, i32)> {
    if recv == 0 {
        return None;
    }
    let [_, off_state, off_stage, _, _] = farm_ivar_offsets(env)?;
    let state: i32 = env.mem.read(ConstPtr::<i32>::from_bits(recv + off_state));
    let stage: i32 = env.mem.read(ConstPtr::<i32>::from_bits(recv + off_stage));
    Some((state, stage))
}

/// [2026-09-16] G-03 单地块「作物瞬熟」,算法与原 farm_instant_mature 逐行相同(说明见上)。
/// 返回 true = 这块地生长中、未成熟,且 beginTime 已在成熟点之前(本来就过了,或刚拨过去),下一次 innerupdate: 就会成熟;
/// 返回 false = 不是生长中、已成熟、偏移或时长异常,什么都没写。
pub(crate) fn farm_instant_mature_at(env: &mut Environment, recv: u32) -> bool {
    if recv == 0 {
        return false;
    }
    let Some([off_begin, off_state, off_stage, off_mature, off_wither]) = farm_ivar_offsets(env)
    else {
        return false;
    };
    let state: i32 = env.mem.read(ConstPtr::<i32>::from_bits(recv + off_state));
    if state != 4 {
        return false; // 非生长中:真方法自己 unschedule,不关我们的事
    }
    let stage: i32 = env.mem.read(ConstPtr::<i32>::from_bits(recv + off_stage));
    if stage == 4 {
        return false; // 已成熟
    }
    let mature: f32 = env.mem.read(ConstPtr::<f32>::from_bits(recv + off_mature));
    let wither: f32 = env.mem.read(ConstPtr::<f32>::from_bits(recv + off_wither));
    if !(mature > 0.0) || !(wither > 2.0) {
        return false;
    }
    let begin_ptr: MutPtr<f64> = Ptr::from_bits(recv + off_begin);
    let begin: f64 = env.mem.read(begin_ptr);
    // wall_cf_secs 与 touchHLE 的 CFAbsoluteTimeGetCurrent 同源(SystemTime::now + 时间旅行偏移,见 F7-5),真方法紧接着取的 now 只会≥它。
    // [2026-09-24 第四轮 K4 I4-05] now_cf_secs 已改成单调(墙钟回拨后会领先墙钟),这里必须用墙钟:
    //   否则 target 可能落在 guest 的「现在」之后,innerupdate 0x485ce 见 elapsed<0 把 beginTime 重置成 now,瞬熟变成重种。
    let target = wall_cf_secs() - mature as f64 - 0.5;
    if begin <= target {
        return true; // 本来就已过成熟点,交给原版
    }
    env.mem.write(begin_ptr, target);
    true
}

fn island_sel(env: &mut Environment, name: &str) -> SEL {
    env.objc.register_host_selector(name.to_string(), &mut env.mem)
}

/// 岛上 mapData 里的全部 TMMapData 对象(key → 数组 → 对象),附精确类名。key 间顺序不保证,
/// 但同一 objectId 的对象总在同一个 key 数组里、相对顺序随归档保持。
fn island_all_objects(env: &mut Environment) -> Vec<(id, String)> {
    let mut out = Vec::new();
    let md = island_mapdata(env);
    if md == nil {
        return out;
    }
    let ak = island_sel(env, "allKeys");
    let cnt = island_sel(env, "count");
    let oai = island_sel(env, "objectAtIndex:");
    let ofk = island_sel(env, "objectForKey:");
    let keys: id = msg_send(env, (md, ak));
    if keys == nil {
        return out;
    }
    let nk: crate::mem::GuestUSize = msg_send(env, (keys, cnt));
    for ki in 0..nk {
        let k: id = msg_send(env, (keys, oai, ki));
        let arr: id = msg_send(env, (md, ofk, k));
        if arr == nil {
            continue;
        }
        let n: crate::mem::GuestUSize = msg_send(env, (arr, cnt));
        for i in 0..n {
            let obj: id = msg_send(env, (arr, oai, i));
            if obj == nil {
                continue;
            }
            let cls = crate::objc::ObjC::read_isa(obj, &env.mem);
            let name = env.objc.get_class_name(cls).to_string();
            out.push((obj, name));
        }
    }
    out
}

/// [审计修 2026-09-11] 岛布局里的绝对时间字段:(类名, [(getter, setter, 是否 double)])。类型与"是否绝对时间"均经
/// objc 元数据与存档路径 +[NewGameManager saveTMMapDataFromObject:] 逐字段取证;次数/时长字段(harvestTimes/
/// outputTimes/touchTimes/TransObject duration_)刻意不列入。
const ISLAND_TIME_FIELDS: &[(&str, &[(&str, &str, bool)])] = &[
    ("TMMapDataRestaurant", &[("beginUpgradeTime", "setBeginUpgradeTime:", false), ("lastCoolTime", "setLastCoolTime:", false)]),
    ("TMMapDataShop", &[("beginTime", "setBeginTime:", true)]),
    ("TMMapDataApartment", &[("lastMoleFinishTrainingTime", "setLastMoleFinishTrainingTime:", false)]),
    ("TMMapDataShip", &[("beginDiscoverTime", "setBeginDiscoverTime:", true), ("beginFixTime", "setBeginFixTime:", true)]),
    ("TMMapDataSuperShellTree", &[("purchaseTime", "setPurchaseTime:", false)]),
    ("TMMapDataBuilding", &[("beginTime", "setBeginTime:", true), ("coolingTime", "setCoolingTime:", true), ("gameCoolTime", "setGameCoolTime:", true)]),
    ("TMMapDataSpacials", &[("coolingTime", "setCoolingTime:", true)]),
    ("TMMapDataTransObject", &[("beginTime", "setBeginTime:", true)]),
    ("TMMapDataYellowDuck", &[("purchaseTime", "setPurchaseTime:", true), ("lastTransformTime", "setLastTransformTime:", true), ("coolingTime", "setCoolingTime:", true)]),
];

/// [审计修 2026-09-11] 读档后修正岛布局里的 unix 纪元残留时间戳(见 cf_fix_residue)。
fn migrate_island_timestamps(env: &mut Environment) {
    let now_cf = now_cf_secs();
    let mut fixed = 0;
    for (obj, cname) in island_all_objects(env) {
        let Some((_, fields)) = ISLAND_TIME_FIELDS.iter().find(|(c, _)| *c == cname) else {
            continue;
        };
        for &(getter, setter, is_double) in fields.iter() {
            if !env.objc.object_has_method_named(&env.mem, obj, getter) {
                continue;
            }
            let g = island_sel(env, getter);
            let st = island_sel(env, setter);
            if is_double {
                let v: f64 = msg_send(env, (obj, g));
                if let Some(nv) = cf_fix_residue(v, now_cf) {
                    let _: () = msg_send(env, (obj, st, nv));
                    log!("[MOLECHEAT] island: 时间戳纪元修正 {}.{} {} → {}", cname, getter, v, nv);
                    fixed += 1;
                }
            } else {
                let v: u32 = msg_send(env, (obj, g));
                if let Some(nv) = cf_fix_residue(v as f64, now_cf) {
                    let _: () = msg_send(env, (obj, st, nv as u32));
                    log!("[MOLECHEAT] island: 时间戳纪元修正 {}.{} {} → {}", cname, getter, v, nv as u32);
                    fixed += 1;
                }
            }
        }
    }
    if fixed > 0 {
        log!("[MOLECHEAT] island: 岛布局 unix 纪元残留已修正 {} 处", fixed);
    }
}

/// [审计修 2026-09-11] 船与咖啡馆的旁路存档 island_ships.dat。
/// 取证:-[TMMapDataShip encodeWithCoder:]@0xcd860 只编 6 个键,**shipState_ 与 showGiftsList_ 不在 NSCoding 里**
/// (原版靠服务器 1062 下发,parseMapDataWithPackageData: 0x22b3e8/0x22b420);TMMapDataCafeShop 连 NSCoding
/// 方法都没有,isNew_ 也丢。后果:每次重进岛船都退回"坏了"(shipState=1)要重修;出海归来没当场领的奖品清空;
/// 若退岛时正在出海,重进后本会话跳过"船在海上"分支、不调度 innerUpdate,船一直点不动。
/// 礼物元素是 DiscoverRewardData(无 NSCoding,只需 rewardObjId:原版上行包 encodeMapdata: 也只传这个),
/// 故只存 rewardObjId 的 int 列表,读回时用 DiscoverRewardData 重建(不能用 NSNumber:initShowGiftsListData:
/// 会对元素发 rewardObjId,NSNumber 当 no-op 返回 0,匹配不到奖励却照样挂领奖旗 = 空奖励)。
/// 定位用 (类别, objectId, 同 objectId 内序号),不用 seqId(seqId 不入档,读档时会重新分配)。
/// [扫描修 2026-09-15] F10-6 返回落盘摘要供 island_flush 汇总;F10-7 put 闭包的键与 "gifts" 改用 get_static_str
///   (以前每船 3-5 个 +1 串从不释放)。
fn save_island_ships(env: &mut Environment) -> Option<String> {
    let path = island_data_path(env, "island_ships.dat");
    if path == nil {
        return None;
    }
    // [深扫修 2026-09-11] #7 船档描述的是 island_map.dat 里那批船/咖啡馆:布局坏档仍在保护中(当前内存是默认岛)时,
    //   船档也不能用默认岛的船状态覆盖;自身坏档保护中同理。
    if (ISLAND_LOAD_FAILED.load(O) & ISLAND_FILE_MAP) != 0 {
        // [2026-09-25 第五轮遗留 HOLD] 闩锁用 ISLAND_HOLD_LOGGED(每次进岛清零),不占坏档提示的首次闩锁 ISLAND_BLOCK_LOGGED。
        let lb = ISLAND_FILE_SHIPS << ISLAND_HOLD_LOGGED_MAPGATE;
        if (ISLAND_HOLD_LOGGED.fetch_or(lb, O) & lb) == 0 {
            log!("[MOLECHEAT] island: 跳过落盘 island_ships.dat(island_map.dat 坏档保护中,当前是默认岛)");
        }
        return None;
    }
    if island_save_blocked(env, path, ISLAND_FILE_SHIPS, "island_ships.dat") {
        return None;
    }
    let out = island_alloc_init(env, "NSMutableArray");
    if out == nil {
        return None;
    }
    let num_cls = env.objc.get_known_class("NSNumber", &mut env.mem);
    let n_int = island_sel(env, "numberWithInt:");
    let sfk = island_sel(env, "setObject:forKey:");
    let add = island_sel(env, "addObject:");
    let cnt = island_sel(env, "count");
    let oai = island_sel(env, "objectAtIndex:");
    let oid_s = island_sel(env, "objectId");
    let mut seen: Vec<(i32, i32)> = Vec::new();
    let mut total = 0;
    for (obj, cname) in island_all_objects(env) {
        let kind = match cname.as_str() {
            "TMMapDataShip" => 1,
            "TMMapDataCafeShop" => 2,
            _ => continue,
        };
        let oid: i32 = msg_send(env, (obj, oid_s));
        let ord = seen.iter().filter(|&&(k, o)| k == kind && o == oid).count() as i32;
        seen.push((kind, oid));
        let entry = island_alloc_init(env, "NSMutableDictionary");
        if entry == nil {
            continue;
        }
        let put = |env: &mut Environment, key: &'static str, v: i32| {
            let num: id = msg_send(env, (num_cls, n_int, v));
            let k = crate::frameworks::foundation::ns_string::get_static_str(env, key); // [扫描修 2026-09-15] F10-7
            let _: () = msg_send(env, (entry, sfk, num, k));
        };
        put(env, "kind", kind);
        put(env, "objectId", oid);
        put(env, "ord", ord);
        if kind == 1 {
            let ss = island_sel(env, "shipState");
            let state: i32 = msg_send(env, (obj, ss));
            put(env, "shipState", state);
            let gs = island_sel(env, "showGiftsList");
            let gifts: id = msg_send(env, (obj, gs));
            let garr = island_alloc_init(env, "NSMutableArray");
            if garr != nil {
                if gifts != nil {
                    let gn: crate::mem::GuestUSize = msg_send(env, (gifts, cnt));
                    for j in 0..gn {
                        let g: id = msg_send(env, (gifts, oai, j));
                        if g == nil || !env.objc.object_has_method_named(&env.mem, g, "rewardObjId") {
                            continue;
                        }
                        let rs = island_sel(env, "rewardObjId");
                        let rid: i32 = msg_send(env, (g, rs));
                        let num: id = msg_send(env, (num_cls, n_int, rid));
                        let _: () = msg_send(env, (garr, add, num));
                    }
                }
                let k = crate::frameworks::foundation::ns_string::get_static_str(env, "gifts"); // [扫描修 2026-09-15] F10-7
                let _: () = msg_send(env, (entry, sfk, garr, k));
                release(env, garr);
            }
        } else {
            let ns = island_sel(env, "isNew");
            let is_new: u8 = msg_send(env, (obj, ns));
            put(env, "isNew", is_new as i32);
        }
        let _: () = msg_send(env, (out, add, entry));
        release(env, entry);
        total += 1;
    }
    // [2026-09-16] 这里【刻意】不加 `total == 0 就不写` 的护栏(与 save_island_map / save_island_fragments
    //   的 cnt==0 早退不对称,是有理由的):① 读档失败回退默认岛时,build_default_island_mapdata 必定注入
    //   一艘 TMMapDataShip(objectId 34001,key "39")→ total 恒 ≥1;② 布局坏档保护中由上面的
    //   ISLAND_LOAD_FAILED & ISLAND_FILE_MAP 早退顶住;③ 船档自身坏档由 island_save_blocked 顶住;
    //   ④ 内存里真的既无船也无咖啡馆时,写空数组与内存一致,不是丢档(load_island_ships 按
    //   (kind, objectId, ord) 匹配,本来也没有对象可回填)。加护栏反而会留下一份过期的旧船档。
    let arch_cls = env.objc.get_known_class("NSKeyedArchiver", &mut env.mem);
    let arch_s = island_sel(env, "archivedDataWithRootObject:");
    let data: id = msg_send(env, (arch_cls, arch_s, out));
    release(env, out);
    if data == nil {
        return None;
    }
    let write_s = island_sel(env, "writeToFile:atomically:");
    let ok: bool = msg_send(env, (data, write_s, path, true));
    if ok {
        log_dbg!("[MOLECHEAT] island: 存盘 island_ships.dat(船/咖啡馆 {} 个 ok={})", total, ok);
    } else {
        ISLAND_SAVE_FAILED.store(true, O); // [2026-09-24 第四轮 K3 I6-5] 交给 island_flush 重新置脏并退避重试
        log!("[MOLECHEAT] island: 存盘 island_ships.dat(船/咖啡馆 {} 个 ok={})", total, ok);
    }
    Some(format!("存盘 island_ships.dat(船/咖啡馆 {} 个 ok={})", total, ok))
}

/// [审计修 2026-09-11] 读回 island_ships.dat,在建筑实例化(loadNewScene: → loadMapFromData:forNPC:)之前回填到
/// [NewSceneData mapData] 里的同一批 TMMapData 对象上(setMapData: 是浅 mutableCopy,对象同源,直接发 setter 即生效)。
fn load_island_ships(env: &mut Environment) {
    let path = island_data_path(env, "island_ships.dat");
    if path == nil {
        return;
    }
    let unarch_cls = env.objc.get_known_class("NSKeyedUnarchiver", &mut env.mem);
    let unarch_s = island_sel(env, "unarchiveObjectWithFile:");
    let arr: id = msg_send(env, (unarch_cls, unarch_s, path));
    if arr == nil {
        // [深扫修 2026-09-11] #7 区分无档/坏档(坏档隔离或禁止覆盖)。
        island_note_load_failure(env, path, ISLAND_FILE_SHIPS, "island_ships.dat");
        return;
    }
    island_note_load_ok(ISLAND_FILE_SHIPS);
    let cnt = island_sel(env, "count");
    let oai = island_sel(env, "objectAtIndex:");
    let ofk = island_sel(env, "objectForKey:");
    let iv = island_sel(env, "intValue");
    let oid_s = island_sel(env, "objectId");
    let objs = island_all_objects(env);
    let n: crate::mem::GuestUSize = msg_send(env, (arr, cnt));
    let mut restored = 0;
    for i in 0..n {
        let entry: id = msg_send(env, (arr, oai, i));
        if entry == nil {
            continue;
        }
        // [扫描修 2026-09-15] F10-7 键名固定 → get_static_str(以前每次进岛每船 3-4 个 +1 串从不释放)。
        let get = |env: &mut Environment, key: &'static str| -> Option<i32> {
            let k = crate::frameworks::foundation::ns_string::get_static_str(env, key);
            let num: id = msg_send(env, (entry, ofk, k));
            if num == nil {
                None
            } else {
                Some(msg_send(env, (num, iv)))
            }
        };
        let (Some(kind), Some(oid), Some(ord)) = (get(env, "kind"), get(env, "objectId"), get(env, "ord")) else {
            continue;
        };
        let want = if kind == 1 { "TMMapDataShip" } else { "TMMapDataCafeShop" };
        let mut hit: Option<id> = None;
        let mut seen = 0;
        for &(obj, ref cname) in objs.iter() {
            if cname != want {
                continue;
            }
            let o: i32 = msg_send(env, (obj, oid_s));
            if o != oid {
                continue;
            }
            if seen == ord {
                hit = Some(obj);
                break;
            }
            seen += 1;
        }
        let Some(obj) = hit else { continue };
        if kind == 1 {
            // [2026-09-24 第四轮 K2 I5-8] 读侧不再只回填 1/2,全量回填,与 save_island_ships 的无条件保存对称。
            //   原来丢弃 0 与 ≥3:原版 shipState 不止两种取值(-[DiscoveryShip innerUpdate:]@0x362966 对 ≥3 走 unschedule 分支,
            //   checkIsFixShipFinished@0x3620bc 把 0 或 >2 归一成 1,parseMapDataWithPackageData:atIndex: 可下发任意值),
            //   被丢弃的值会让 mapData 里的 shipState_ 停在 NSCoding 缺省 0(encodeWithCoder:@0xcd860 不编该字段),
            //   下一拍被归一成 1 = 船退回「需修船」。回填 0 无副作用(目标对象在读档/默认岛两条路径上本来就是 0);
            //   不另设上界(原版 innerUpdate 只判 ≥3,没约定最大值)。
            if let Some(state) = get(env, "shipState") {
                let s2 = island_sel(env, "setShipState:");
                let _: () = msg_send(env, (obj, s2, state));
            }
            let gk = crate::frameworks::foundation::ns_string::get_static_str(env, "gifts"); // [扫描修 2026-09-15] F10-7
            let gifts: id = msg_send(env, (entry, ofk, gk));
            let gn: crate::mem::GuestUSize = if gifts != nil { msg_send(env, (gifts, cnt)) } else { 0 };
            if gn > 0 {
                let rd_cls = env.objc.get_known_class("DiscoverRewardData", &mut env.mem);
                let garr = island_alloc_init(env, "NSMutableArray");
                if rd_cls != nil && garr != nil {
                    let alloc_s = island_sel(env, "alloc");
                    let init_s = island_sel(env, "init");
                    let set_rid = island_sel(env, "setRewardObjId:");
                    let add = island_sel(env, "addObject:");
                    for j in 0..gn {
                        let num: id = msg_send(env, (gifts, oai, j));
                        let rid: i32 = msg_send(env, (num, iv));
                        let a: id = msg_send(env, (rd_cls, alloc_s));
                        let rd: id = msg_send(env, (a, init_s));
                        let _: () = msg_send(env, (rd, set_rid, rid));
                        let _: () = msg_send(env, (garr, add, rd));
                        release(env, rd);
                    }
                    let sg = island_sel(env, "setShowGiftsList:");
                    let _: () = msg_send(env, (obj, sg, garr));
                    release(env, garr);
                }
            }
        } else if let Some(is_new) = get(env, "isNew") {
            if is_new != 0 {
                let sn = island_sel(env, "setIsNew:");
                let _: () = msg_send(env, (obj, sn, true));
            }
        }
        restored += 1;
    }
    log!("[MOLECHEAT] island: 读回 island_ships.dat(船/咖啡馆状态恢复 {} 个)", restored);
}

/// [审计修 2026-09-11] 兜底唯一会永久卡死的船状态组合:isSailing=1 且 beginDiscoverTime≤0 且
/// (searchMapId<1 或 onBoardMoleNum≤0)。此时 checkIsDiscoverFinished 恒 NO、也没有 innerUpdate 去清 isSailing,
/// processTouched 在 isSailing≠0 时直接返回 → 每次读档船都点不动(取证 0x361f6a-0x361f96 / 0x361620)。
fn fix_stuck_ships(env: &mut Environment) {
    for (obj, cname) in island_all_objects(env) {
        if cname != "TMMapDataShip" {
            continue;
        }
        let s1 = island_sel(env, "isSailing");
        let s2 = island_sel(env, "beginDiscoverTime");
        let s3 = island_sel(env, "searchMapId");
        let s4 = island_sel(env, "onBoardMoleNum");
        let sailing: u8 = msg_send(env, (obj, s1));
        let begin: f64 = msg_send(env, (obj, s2));
        let smid: i32 = msg_send(env, (obj, s3));
        let onb: i32 = msg_send(env, (obj, s4));
        // [2026-09-24 第四轮 K2 I4-06] 待领礼物与航线/人数对不上 → 复位成原版「礼物领完」的干净可出海态。
        //   根因:load_island_ships 把船档里的 rewardObjId 原样 new 成 DiscoverRewardData 塞回 showGiftsList,不校验。
        //   -[DiscoveryShip initWithMapData:type:] 见列表非空(0x360a52-0x360aac)就调 initShowGiftsListData:@0x361844,
        //   它拿每个 rewardObjId 去 getDiscoveryRewardsListWithMapId:searchMapId_ sailMoleNum:onBoardMoleNum_ 返回的那行里配,
        //   配不上就不加(列表变空),但 0x361a9a 照样无条件挂领奖旗;onAlarmFlagTouched@0x3610d8 空列表也弹 NewRewardsLayer,
        //   没有 cell 可点 → 永远不回调 minusGiftOfShowGiftsList:@0x363470 摘旗 → 船挂着消不掉的旗、再也点不出航海面板。
        //   240_0.dat 只有 801/802/803 × molenumber 1-4;航线/人数落在外面就必然配不上。原版里「有待领礼物」只出现在
        //   getSailGifts@0x361ad0 之后,它入口就要求 onBoardMoleNum≥1(0x361b04)且 searchMapId∈801..=804(0x361b18 subw #0x321/
        //   cmp #3),并把 isSailing/beginDiscoverTime 清 0(0x361d4e/0x361d58);两字段一直保留到礼物领完才由
        //   minusGiftOfShowGiftsList:(0x36357c/0x363592)清 0。所以「礼物非空 + 航线/人数非法」原版不可达,只来自档不一致。
        //   上界取 804 与 onButtonDiscoverSelected 0x36231e `cmp #3` 一致(收得比原版严会误伤)。只做范围校验,
        //   不发 getDiscoveryRewardsListWithMapId: 逐项比对(多一次 guest 消息换一点精度不值,范围已挡住已知触发路径)。
        //   复位 = 礼物领完后的原版终态:showGiftsList 给空 NSMutableArray(不传 nil,免得 initWithMapData:type: 0x360b84
        //   「二次读为 nil」的异常分支可达;setShowGiftsList: 走 _objc_setProperty 自带 retain,新建的 +1 用后 release)、
        //   searchMapId/onBoardMoleNum 置 0、isSailing 置 NO,beginDiscoverTime 也置 0(getSailGifts 本就清它;若残留 >0,
        //   checkIsDiscoverFinished@0x361f98 会把 isSailing 又置回 1、船重新「出海」)。此时 checkIsDiscoverFinished 走
        //   begin<=0 && isSailing==0 返回 YES,不挂旗,船回到可出海态。必须在建筑实例化之前做(本函数就在
        //   load_island_ships 之后、实例化之前;实例化后旗已挂上,改 TMMapData 没用)。
        {
            let sg = island_sel(env, "showGiftsList");
            let gifts: id = msg_send(env, (obj, sg));
            let gn: crate::mem::GuestUSize = if gifts != nil {
                let cnt_s = island_sel(env, "count");
                msg_send(env, (gifts, cnt_s))
            } else {
                0
            };
            if gn > 0 && (!(801..=804).contains(&smid) || !(1..=4).contains(&onb)) {
                let empty = island_alloc_init(env, "NSMutableArray");
                if empty != nil {
                    let ssg = island_sel(env, "setShowGiftsList:");
                    let _: () = msg_send(env, (obj, ssg, empty));
                    release(env, empty);
                    let ssm = island_sel(env, "setSearchMapId:");
                    let _: () = msg_send(env, (obj, ssm, 0i32));
                    let sob = island_sel(env, "setOnBoardMoleNum:");
                    let _: () = msg_send(env, (obj, sob, 0i32));
                    let sis = island_sel(env, "setIsSailing:");
                    let _: () = msg_send(env, (obj, sis, false));
                    let sbd = island_sel(env, "setBeginDiscoverTime:");
                    let _: () = msg_send(env, (obj, sbd, 0.0f64));
                    log!(
                        "[MOLECHEAT] island: 船礼物校验复位(待领 {} 件,但 searchMapId={} onBoard={} 配不上 240_0.dat 奖励行)→ 清空礼物/航线/人数、isSailing=0,船回到可出海态",
                        gn,
                        smid,
                        onb
                    );
                    continue;
                }
            }
        }
        if sailing != 0 && begin <= 0.0 && (smid < 1 || onb <= 0) {
            let set = island_sel(env, "setIsSailing:");
            let _: () = msg_send(env, (obj, set, false));
            log!(
                "[MOLECHEAT] island: 船状态卡死兜底(isSailing=1 begin={} searchMapId={} onBoard={})→ isSailing=0",
                begin,
                smid,
                onb
            );
        }
    }
}

/// [2026-09-24 第四轮 K4 I4-05] 进岛读档后收敛「超前」的计时起点(由 island_after_layout_ready 调用,读档岛/默认岛两条分支都跑,
/// 读档岛在 fix_stuck_ships 之后)。
/// 病根:用过开发者「时间旅行」(偏移只在进程内、重启归零)或宿主系统时间回拨过的会话,会把「未来」的起点写进岛档;
///   重启后这几个字段原版【不自愈】,要等现实时间追上才恢复:
///   · TMMapDataShip.beginDiscoverTime/beginFixTime:-[DiscoveryShip checkIsDiscoverFinished] 0x361e4e vsub + 0x361e56 vcmpe + blt
///     (now−begin < 时长就不完成),没有负差重置 → 船永远停在海上点不动 / 修船进度条永远不动;
///   · NewSceneUserInfoData.curQuestResult(打工类任务 questType 7 的开始时刻):-[NewSceneQuest update:] 0x329ef0 vsub +
///     0x329ef4 vcmpe + 0x329efc bge,负差只在显示处钳 0(0x329efe-0x329f0c),完成要等 now−begin ≥ requireCount;
///   · NpcData.lastCoolDownTime:-[YaliNpcActor checkCooltimeOver] 0x1b9934 vsub 后有符号比较、无重置,NPC 一直在冷却。
/// 做法(移植者自拟的离线等价,语义同 Restaurant/Apartment 原版的「负差重置成 now」自愈):比「现在 + 60 秒」还晚的一律夹到「现在」,
///   即从这一刻重新计时;每处 log!。60 秒容差防浮点/落盘抖动。判定用含时间旅行偏移的时钟,旅行会话内进岛不会误夹。
///   · 船与打工任务走 NewSceneTimer(0x361e2a / 0x329eb4 取 getCurrentServerTime)→ 用单调的 now_cf_secs;
///   · NPC 冷却直读 CFAbsoluteTimeGetCurrent(0x1b992a、-[NpcActor checkGiftMode:] 0xef9de,写入点 exitGiftMode: 0x1b9a6c
///     同样取 CFAbsoluteTimeGetCurrent)→ 用墙钟 wall_cf_secs。
///   刻意不推广到 Restaurant/Apartment/Shop:它们原版 innerupdate 自己会把负差重置成 now(0x31c20c、0x320c9e、0x31dc30),
///   再夹一次会和原版逻辑打架、让在建/训练进度被清两次。curQuestResult 的计数型取值远小于阈值、4294967295 哨兵单独排除。
///   只改 mapData 快照与岛 userInfo,不影响在线与主村。
fn island_clamp_future_timestamps(env: &mut Environment) {
    if env.options.network_access || ONLINE_MODE.load(O) {
        return;
    }
    let now = now_cf_secs();
    let limit = now + 60.0;
    let mut fixed = 0;
    // ① 探险船:mapData 里的 TMMapDataShip 快照(此刻 DiscoveryShip 还没实例化,initWithMapData: 读的就是它)。
    for (obj, cname) in island_all_objects(env) {
        if cname != "TMMapDataShip" {
            continue;
        }
        // 两个 getter 都是 d8@0:4、setter 都是 v16@0:4d8(objc 元数据核对)。
        for (getter, setter, what) in [
            ("beginDiscoverTime", "setBeginDiscoverTime:", "出海开始"),
            ("beginFixTime", "setBeginFixTime:", "修船开始"),
        ] {
            if !env.objc.object_has_method_named(&env.mem, obj, getter)
                || !env.objc.object_has_method_named(&env.mem, obj, setter)
            {
                continue;
            }
            let g = island_sel(env, getter);
            let v: f64 = msg_send(env, (obj, g));
            if v > limit {
                let s = island_sel(env, setter);
                let _: () = msg_send(env, (obj, s, now));
                log!(
                    "[MOLECHEAT] island: 未来时间戳收敛 TMMapDataShip.{}({})超前 {:.0} 秒 → 夹到现在 {:.0}",
                    getter,
                    what,
                    v - now,
                    now
                );
                fixed += 1;
            }
        }
    }
    let ui = island_userinfo_data(env);
    if ui != nil {
        // ② 打工类任务开始时刻(curQuestResult d8@0:4 / setCurQuestResult: v16@0:4d8)。
        if env.objc.object_has_method_named(&env.mem, ui, "curQuestResult") {
            let g = island_sel(env, "curQuestResult");
            let v: f64 = msg_send(env, (ui, g));
            if v > limit && v < 4294967295.0 {
                let s = island_sel(env, "setCurQuestResult:");
                let _: () = msg_send(env, (ui, s, now));
                log!(
                    "[MOLECHEAT] island: 未来时间戳收敛 岛任务 curQuestResult(打工开始时刻)超前 {:.0} 秒 → 夹到现在 {:.0}",
                    v - now,
                    now
                );
                fixed += 1;
            }
        }
        // ③ NPC 冷却(NpcData lastCoolDownTime d8@0:4 / setLastCoolDownTime: v16@0:4d8),按墙钟判定。
        let wall = wall_cf_secs();
        let wall_limit = wall + 60.0;
        let s_npcs = island_sel(env, "npcs");
        let npcs: id = msg_send(env, (ui, s_npcs));
        if npcs != nil && env.objc.object_has_method_named(&env.mem, npcs, "objectAtIndex:") {
            let s_cnt = island_sel(env, "count");
            let s_oai = island_sel(env, "objectAtIndex:");
            let s_lcd = island_sel(env, "lastCoolDownTime");
            let s_slcd = island_sel(env, "setLastCoolDownTime:");
            let n: crate::mem::GuestUSize = msg_send(env, (npcs, s_cnt));
            for i in 0..n {
                let npc: id = msg_send(env, (npcs, s_oai, i));
                if npc == nil
                    || !env.objc.object_has_method_named(&env.mem, npc, "lastCoolDownTime")
                    || !env.objc.object_has_method_named(&env.mem, npc, "setLastCoolDownTime:")
                {
                    continue;
                }
                let v: f64 = msg_send(env, (npc, s_lcd));
                if v > wall_limit {
                    let _: () = msg_send(env, (npc, s_slcd, wall));
                    log!(
                        "[MOLECHEAT] island: 未来时间戳收敛 NPC[{}].lastCoolDownTime 超前 {:.0} 秒 → 夹到现在 {:.0}",
                        i,
                        v - wall,
                        wall
                    );
                    fixed += 1;
                }
            }
        }
    }
    if fixed > 0 {
        // 直接置脏(此刻还在加载、ON_ISLAND 未置,island_mark_dirty 会忽略;写法同 build_default_island_mapdata 新岛 newGame 段):
        //   上岛后首个节拍就把收敛后的值写回岛档。否则本会话没有别的改动时盘上仍是未来值,一旦被强杀,下次进岛又从那一刻重新计时。
        ISLAND_DIRTY.store(true, O);
        log!("[MOLECHEAT] island: 未来时间戳收敛共 {} 处(从进岛这一刻重新计时)", fixed);
    }
}

/// [2026-09-24 第四轮 K4 I4-05] 岛档快进的取值规则:只动「像 CF 绝对时间戳」的值——≥1e6 秒(CF 纪元下任何真实时刻
/// 都远大于它)且 <4294967295(NewSceneQuest 等处的哨兵);0(未开始/冷却已结束)、旧的小基准值、时长/计数一律不动。
/// 回拨后不低于 1(u32 字段 0 有「未开始」语义)。返回 None = 不改。
fn island_ff_shift(v: f64, secs: f64) -> Option<f64> {
    if !(v >= 1.0e6 && v < 4294967295.0) {
        return None;
    }
    let nv = (v - secs).max(1.0);
    if nv < v {
        Some(nv)
    } else {
        None
    }
}

/// [2026-09-24 第四轮 K4 I4-05] 岛档快进读盘:Documents/<fname> 不存在 → Ok(nil);存在但解档为 nil 或根对象不响应 `must`
/// → Err(什么都不写、也不改名隔离,坏档留给下次进岛的读档流程按 #7 规则处理);成功 → Ok(根对象,解档器返回的自动释放对象)。
fn island_ff_load(env: &mut Environment, fname: &str, must: &str) -> Result<id, String> {
    let path = island_data_path(env, fname);
    if path == nil {
        return Err(format!("取不到 {} 的存档路径(GameData 未就绪)", fname));
    }
    if !guest_file_exists(env, path) {
        return Ok(nil);
    }
    let unarch_cls = env.objc.get_known_class("NSKeyedUnarchiver", &mut env.mem);
    if unarch_cls == nil {
        return Err("NSKeyedUnarchiver 不可用".to_string());
    }
    let s = island_sel(env, "unarchiveObjectWithFile:");
    let root: id = msg_send(env, (unarch_cls, s, path));
    if root == nil || !env.objc.object_has_method_named(&env.mem, root, must) {
        return Err(format!(
            "{} 存在但解档失败或格式不对(坏档/写残),为免覆盖不回拨;下次进岛时读档流程会自动隔离它",
            fname
        ));
    }
    Ok(root)
}

/// [2026-09-24 第四轮 K4 I4-05] 一份 mapData 形状的字典(key → NSArray<TMMapData>)里的全部对象,附精确类名。
/// 与 island_all_objects 同构,区别是作用在岛档快进从盘上解出来的字典上(不碰 NewSceneData 的活表);值不是数组的条目跳过。
fn island_ff_dict_objects(env: &mut Environment, md: id) -> Vec<(id, String)> {
    let mut out = Vec::new();
    let ak = island_sel(env, "allKeys");
    let cnt = island_sel(env, "count");
    let oai = island_sel(env, "objectAtIndex:");
    let ofk = island_sel(env, "objectForKey:");
    let keys: id = msg_send(env, (md, ak));
    if keys == nil {
        return out;
    }
    let nk: crate::mem::GuestUSize = msg_send(env, (keys, cnt));
    for ki in 0..nk {
        let k: id = msg_send(env, (keys, oai, ki));
        let arr: id = msg_send(env, (md, ofk, k));
        if arr == nil || !env.objc.object_has_method_named(&env.mem, arr, "objectAtIndex:") {
            continue;
        }
        let n: crate::mem::GuestUSize = msg_send(env, (arr, cnt));
        for i in 0..n {
            let obj: id = msg_send(env, (arr, oai, i));
            if obj == nil {
                continue;
            }
            let cls = crate::objc::ObjC::read_isa(obj, &env.mem);
            let name = env.objc.get_class_name(cls).to_string();
            out.push((obj, name));
        }
    }
    out
}

/// [2026-09-24 第四轮 K4 I4-05] 岛档计时快进(验证工具:开发工具页「岛档快进」按钮 / 文本命令 `island ff <分钟>`,
/// 经 mole_dev::island_fast_forward_minutes 调用;UIKit 事件分派上下文,不在帧栈里,可以自由发宿主消息)。
/// 背景:开发工具「对象计时快进」(-[TestLayer updateTime] 对活对象 setAccTime:)在岛上被拒,岛上的售卖/升级/出海/修船/
///   公寓/打工任务全都没法无头验证;而直接改岛上的活对象也没用——离岛时 -[NewSceneData updateBeginTime]→setModObjectToServer:
///   与我们的回写/节拍落盘会拿活对象把改动覆盖掉。所以反过来:在主村、离线、没有岛会话时,把【盘上】岛档里的绝对时间一律
///   减 secs(等价于这段时间已经流逝),下次进岛读档时原版计时逻辑自己算出「已完成」。移植者自拟的调试工具,不是原版功能。
/// 前置:离线;不在岛会话(进岛窗口/在岛/加载/离岛过渡都算);全部岛档坏档保护位为 0(有意保留位 ISLAND_HOLD_BITS 不算);两份岛档都能正常解档。
///   任一不满足直接拒绝、什么都不写。校验通过后先调 mole_dev::snapshot_save 存一份快照(失败就不改),可用快照撤销。
/// 回拨范围:
///   · island_map.dat:ISLAND_TIME_FIELDS 列出的每个绝对时间字段(规则见 island_ff_shift);
///   · island_userinfo.dat:curQuestResult(打工开始时刻,>1e6 且非哨兵才改)、npcs 各 NpcData.lastCoolDownTime;
///   · 其余岛侧档由 island_ff_extras 各包自己回拨;
///   · 主村主档里的出海冷却:DiscoveryShip.lastSailingTime(+448,L)由 -[DiscoveryShip initWithMapData:type:] 0x360a1c 从
///     [[GameData sharedInstance] getLocalUserInfoDataFromGameData] 的 getLastDiscoverShipSailingTime(L8@0:4,
///     attributeValue_[0xff000004])灌入,-[DiscoveryShip checkIsSailingAlready] 0x3610b0 用 now−lastSailingTime ≥ coolDownTime_
///     判冷却结束 → 同样回拨,写回用 setDiscoverShipSailingTime:(v12@0:4L8),再 -[GameData saveUserInfoData](v8@0:4)落盘。
pub fn island_ff_offline(env: &mut Environment, secs: f64) -> Result<String, String> {
    if env.options.network_access || ONLINE_MODE.load(O) {
        return Err("在线模式下岛上进度以服务器为准,不能回拨岛档".to_string());
    }
    if island_session_active() {
        return Err(
            "黄金岛上不能快进岛档(离岛落盘会用岛上内存把改动覆盖掉),请回主村执行,下次进岛生效".to_string(),
        );
    }
    if !(secs.is_finite() && secs >= 1.0) {
        return Err("快进的秒数必须是正数".to_string());
    }
    // [2026-09-25 第五轮遗留 HOLD] 有意保留位不拦:它只管那次(默认岛)岛会话的落盘;快进在主村进行,只把盘上的旧侧档计时
    //   回拨,与「这段时间流逝了」一致(island_shelltree_ff 经 island_sidecar_load 读档成功会清掉该位,下次进岛重新判定)。
    let bad = ISLAND_LOAD_FAILED.load(O) & !ISLAND_HOLD_BITS.load(O);
    if bad != 0 {
        return Err(format!(
            "有岛档处于坏档保护中(保护位 {:#x}:本会话读档失败且未能隔离),为免覆盖不回拨",
            bad
        ));
    }
    // ① 先把两份岛档都读进来并校验,坏档直接拒绝(此时什么都还没写)。
    let md = island_ff_load(env, "island_map.dat", "allKeys")?;
    let ui = island_ff_load(env, "island_userinfo.dat", "objectForKey:")?;
    if md == nil && ui == nil {
        return Err("还没有岛档(没上过岛或删过档),没有可快进的计时".to_string());
    }
    // ② 改盘之前先存快照(主村时 snapshot_save 会先让游戏把主档/地图落盘),失败就不动。
    let snap = crate::mole_dev::snapshot_save(env)
        .map_err(|e| format!("回拨前保存快照失败:{},为安全起见没有改动岛档", e))?;
    log!("[MOLECHEAT] island: 岛档快进 {} 秒:回拨前快照 → {}", secs, snap);
    // island_sidecar_save 的摘要固定是「存盘 <文件>(ok=<bool>)」,归档失败返回 None。
    let wrote = |r: &Option<String>| r.as_deref().map_or(false, |s| s.contains("ok=true"));
    let mut failed: Vec<&str> = Vec::new();
    // ③ island_map.dat:布局里各对象的绝对时间。
    let mut map_n = 0;
    if md != nil {
        for (obj, cname) in island_ff_dict_objects(env, md) {
            let Some((_, fields)) = ISLAND_TIME_FIELDS.iter().find(|(c, _)| *c == cname) else {
                continue;
            };
            for &(getter, setter, is_double) in fields.iter() {
                if !env.objc.object_has_method_named(&env.mem, obj, getter)
                    || !env.objc.object_has_method_named(&env.mem, obj, setter)
                {
                    continue;
                }
                let g = island_sel(env, getter);
                let st = island_sel(env, setter);
                if is_double {
                    let v: f64 = msg_send(env, (obj, g));
                    if let Some(nv) = island_ff_shift(v, secs) {
                        let _: () = msg_send(env, (obj, st, nv));
                        log_dbg!("[MOLECHEAT] island: 岛档快进 {}.{} {} → {}", cname, getter, v, nv);
                        map_n += 1;
                    }
                } else {
                    let v: u32 = msg_send(env, (obj, g));
                    if let Some(nv) = island_ff_shift(v as f64, secs) {
                        let _: () = msg_send(env, (obj, st, nv as u32));
                        log_dbg!("[MOLECHEAT] island: 岛档快进 {}.{} {} → {}", cname, getter, v, nv as u32);
                        map_n += 1;
                    }
                }
            }
        }
        if map_n > 0 {
            let r = island_sidecar_save(env, "island_map.dat", ISLAND_FILE_MAP, md);
            if !wrote(&r) {
                failed.push("island_map.dat");
            }
        }
    }
    // ④ island_userinfo.dat:打工开始时刻与 NPC 冷却。根字典先 mutableCopy(+1,归档后 release),npcs 数组里的 NpcData 原地改。
    let mut ui_n = 0;
    if ui != nil {
        let mc = island_sel(env, "mutableCopy");
        let mu: id = msg_send(env, (ui, mc));
        if mu != nil {
            let ofk = island_sel(env, "objectForKey:");
            let k = crate::frameworks::foundation::ns_string::get_static_str(env, "curQuestResult");
            let num: id = msg_send(env, (mu, ofk, k));
            if num != nil && env.objc.object_has_method_named(&env.mem, num, "doubleValue") {
                let dv = island_sel(env, "doubleValue");
                let v: f64 = msg_send(env, (num, dv));
                if let Some(nv) = island_ff_shift(v, secs) {
                    let num_cls = env.objc.get_known_class("NSNumber", &mut env.mem);
                    let nwd = island_sel(env, "numberWithDouble:");
                    let nn: id = msg_send(env, (num_cls, nwd, nv)); // 自动释放,放进字典后不 release
                    let sfk = island_sel(env, "setObject:forKey:");
                    let _: () = msg_send(env, (mu, sfk, nn, k));
                    log_dbg!("[MOLECHEAT] island: 岛档快进 curQuestResult {} → {}", v, nv);
                    ui_n += 1;
                }
            }
            let k = crate::frameworks::foundation::ns_string::get_static_str(env, "npcs");
            let npcs: id = msg_send(env, (mu, ofk, k));
            if npcs != nil && env.objc.object_has_method_named(&env.mem, npcs, "objectAtIndex:") {
                let s_cnt = island_sel(env, "count");
                let s_oai = island_sel(env, "objectAtIndex:");
                let s_lcd = island_sel(env, "lastCoolDownTime");
                let s_slcd = island_sel(env, "setLastCoolDownTime:");
                let n: crate::mem::GuestUSize = msg_send(env, (npcs, s_cnt));
                for i in 0..n {
                    let npc: id = msg_send(env, (npcs, s_oai, i));
                    if npc == nil
                        || !env.objc.object_has_method_named(&env.mem, npc, "lastCoolDownTime")
                        || !env.objc.object_has_method_named(&env.mem, npc, "setLastCoolDownTime:")
                    {
                        continue;
                    }
                    let v: f64 = msg_send(env, (npc, s_lcd));
                    if let Some(nv) = island_ff_shift(v, secs) {
                        let _: () = msg_send(env, (npc, s_slcd, nv));
                        ui_n += 1;
                    }
                }
            }
            if ui_n > 0 {
                let r = island_sidecar_save(env, "island_userinfo.dat", ISLAND_FILE_USERINFO, mu);
                if !wrote(&r) {
                    failed.push("island_userinfo.dat");
                }
            }
            release(env, mu);
        }
    }
    // ⑤ 其余岛侧档(仓库/咖啡馆/贝壳树)各自回拨。
    island_ff_extras(env, secs);
    // ⑥ 主村主档里的出海冷却起点。
    let mut sail: Option<(u32, u32)> = None;
    let gd_cls = env.objc.get_known_class("GameData", &mut env.mem);
    if gd_cls != nil {
        let sh = island_sel(env, "sharedInstance");
        let gd: id = msg_send(env, (gd_cls, sh));
        if gd != nil {
            let gl = island_sel(env, "getLocalUserInfoDataFromGameData");
            let uid: id = msg_send(env, (gd, gl));
            if uid != nil
                && env.objc.object_has_method_named(&env.mem, uid, "getLastDiscoverShipSailingTime")
                && env.objc.object_has_method_named(&env.mem, uid, "setDiscoverShipSailingTime:")
            {
                let g = island_sel(env, "getLastDiscoverShipSailingTime");
                let v: u32 = msg_send(env, (uid, g));
                if let Some(nv) = island_ff_shift(v as f64, secs) {
                    let s = island_sel(env, "setDiscoverShipSailingTime:");
                    let _: () = msg_send(env, (uid, s, nv as u32));
                    let save = island_sel(env, "saveUserInfoData");
                    let _: () = msg_send(env, (gd, save));
                    sail = Some((v, nv as u32));
                }
            }
        }
    }
    let sail_text = match sail {
        Some((a, b)) => format!("出海冷却起点 {} → {}", a, b),
        None => "出海冷却无需回拨".to_string(),
    };
    log!(
        "[MOLECHEAT] island: 岛档快进 {} 秒 → island_map.dat {} 处 / island_userinfo.dat {} 处 / {}{}",
        secs,
        map_n,
        ui_n,
        sail_text,
        if failed.is_empty() {
            String::new()
        } else {
            format!(" / ⚠️ 写盘失败:{}", failed.join("、"))
        }
    );
    if !failed.is_empty() {
        return Err(format!(
            "{} 写盘失败(其余已回拨,可用「快照:下次启动恢复」撤销)",
            failed.join("、")
        ));
    }
    Ok(format!(
        "已把岛档计时回拨 {} 分钟(布局 {} 处、岛任务/NPC {} 处,{}),下次进岛生效;回拨前已存快照",
        (secs / 60.0).round() as i64,
        map_n,
        ui_n,
        sail_text
    ))
}

/// [2026-09-16 黄金岛审查修 I5-01] 补发岛农场任务 4 的完成动作 action 13。
///
/// **病根**:farmquestHV.dat 的 ID=4(「雇一只摩尔」)既没有 req_*、也没有 cli_step,于是
/// `-[QuestData initWithDict:needLevel:timeQuest:]`@0x1126e4 给它的 questType_=0、requireThings 为空。
/// `-[NewSceneQuest checkAction:object:]`@0x32a758 在 0x32a822 用
/// `cmp r4,#0xd / it eq / cmpeq.w r10,#4 / beq finish` 把 **action 13 + curQuestId 4** 写成这条任务的
/// **唯一**完成判据(后面 0x32a8ea 起的泛化段没有任何一项配 action 13,questType 0 更是全不命中)。
/// 而 action 13 全二进制只有两个发出点,都要求 `currentProduceMoleNums >= 1`:
/// `-[ApartmentView innerupdate:]`@0x3256c8(0x3257d8 `cmp r0,#1`)与 `-[ApartmentView onChooseUse]`@0x325344
/// (0x32537e `cmp r0,#1`)。我们的「公寓雇用即时出摩尔」钩子把在产数压回旧值(恒 0),这两条路径永久不可达
/// → **91 条岛任务链在第 4 条硬停**,后面 87 条任务、story 4 起的全部剧情、任务 81/83 奖励的沙原碎片
/// 31005/31007 全部拿不到。原版 accept 里那条旁路(0x329378,curQuestId∈{3,4} 且工人数 ≥ 80)新号不可达。
///
/// **做法**:不动「即时出摩尔」这个已拍板的设计等价(见 2026-06 记录),只把它吃掉的那个信号补回来。
/// 每拍廉价自检「在岛 + curQuestId==4 + 工人数 ≥1」,满足就对 `+[NewSceneQuest sharedInstance]` 发一次
/// `checkAction:13 object:0`(签名 `v16@0:4i8i12`,**两个参数都是 int**,与游戏自己的 0x325b7c `movs r2,#0xd`
/// / 0x325b82 `movs r3,#0` 完全一致),然后置一次性标志。这样「先雇摩尔后接任务 4」的顺序也能覆盖
/// (原版只在产出完成那一刻发,顺序反了就永远卡死)。
/// checkAction:object: 是纯本地状态机(gameMode∈{0,6} 早退、questState!=1 早退),不发包;
/// action 13 只与 curQuestId==4 配对,别的任务不受影响。
fn island_resend_quest4_action(env: &mut Environment) {
    if ISLAND_QUEST4_SENT.load(O) || !ON_ISLAND.load(O) {
        return;
    }
    let ui = island_userinfo_data(env);
    if ui == nil {
        return;
    }
    let cq_s = island_sel(env, "curQuestId");
    let cur_quest: i32 = msg_send(env, (ui, cq_s));
    if cur_quest != 4 {
        return; // 不是这条任务,不做任何事(也不置位:玩家可能还没走到)
    }
    let tw_s = island_sel(env, "curTotalWorkersCount");
    let workers: i32 = msg_send(env, (ui, tw_s));
    if workers < 1 {
        return; // 还没雇到摩尔,原版此时也不该完成
    }
    let q_cls = env.objc.get_known_class("NewSceneQuest", &mut env.mem);
    if q_cls == nil {
        return;
    }
    let sh = island_sel(env, "sharedInstance");
    // +[NewSceneQuest sharedInstance]@0x327e08 在 curSceneId==1 时返回 nil;岛上 curSceneId 已被现有钩子
    // 强制成 10,但仍旧 nil 守卫。
    let quest: id = msg_send(env, (q_cls, sh));
    if quest == nil {
        return;
    }
    let ca_s = island_sel(env, "checkAction:object:");
    let _: () = msg_send(env, (quest, ca_s, 13i32, 0i32));
    ISLAND_QUEST4_SENT.store(true, O);
    island_mark_dirty();
    log!("[MOLECHEAT] island: 岛任务 4(雇一只摩尔)完成信号补发 checkAction:13 —— 即时雇用钩子吃掉了原版的发出点,任务链不再卡在第 4 条");
}

/// [2026-09-06 审计修] 岛存档统一落盘。原来这四件套只挂在 `gobackMainVillage` 一个点上,
/// 而岛上 HUD 的「返回」/「串门」按钮(`-[NewSceneVillageMenuLayer onButtonReturnSelected:]`@0x25a97c 等)
/// **直接调 startNewSceneFrom:10→1**、根本不经过 gobackMainVillage → 走那条路离岛,本次上岛盖的建筑、
/// 升的餐厅、雇的摩尔、出海收获全部静默蒸发。现在把它挂到全局出口上,覆盖所有离岛路径。
/// 幂等:save_island_map 自带 count==0 不写盘的护栏,重复调用安全。
/// [扫描修 2026-09-15] F10-6 以前每次落盘打 5 行(节拍 1 行 + 四个 save_* 各 1 行),建岛期间 1.5s 一组持续刷屏。
///   现在四个 save_* 只返回摘要,这里汇总成【一行】log!:`island: <reason> → 存盘 island_userinfo.dat(..) / 存盘 island_map.dat(..) / …`。
///   每个实际写入的文件名仍以「存盘 island_xxx.dat」原样出现(无头测试依赖该关键字);没写的文件不出现(与以前一致)。
/// [2026-09-24 第四轮骨架] 通用岛侧档读档:Documents/<fname> 走 NSKeyedUnarchiver unarchiveObjectWithFile:。
///   · 文件不存在 → 清保护位,返回 nil(正常无档,调用方按默认值处理);
///   · 文件存在但解档为 nil → island_note_load_failure(改名隔离成 .corrupt;隔离失败则保持保护位、本会话不覆盖);
///   · 成功 → 清保护位,返回根对象(解档器返回的是自动释放对象,调用方要长期持有就自己 retain 或拷贝)。
///   与 island_map/userinfo/ships/fragments 四份老档同一口径。
#[allow(dead_code)]
fn island_sidecar_load(env: &mut Environment, fname: &str, bit: u32) -> id {
    let path = island_data_path(env, fname);
    if path == nil {
        return nil;
    }
    let unarch_cls = env.objc.get_known_class("NSKeyedUnarchiver", &mut env.mem);
    if unarch_cls == nil {
        return nil;
    }
    let s = island_sel(env, "unarchiveObjectWithFile:");
    let loaded: id = msg_send(env, (unarch_cls, s, path));
    if loaded == nil {
        island_note_load_failure(env, path, bit, fname);
        return nil;
    }
    island_note_load_ok(bit);
    loaded
}

/// [2026-09-24 第四轮骨架] 通用岛侧档落盘:保护位置位时先问 island_save_blocked(原路径仍是未隔离的坏档就跳过;
///   [2026-09-25 第五轮遗留 HOLD] 本会话有意保留的旧侧档同样跳过,只是不挂坏档提示),
///   再 archivedDataWithRootObject: + writeToFile:atomically:YES。返回落盘摘要「存盘 xxx.dat(ok=..)」供 island_flush 汇总;
///   root 为 nil 或归档失败返回 None。成功只打 log_dbg!,ok=false 用 log!(与四份老档一致)。root 的所有权不变(不 release)。
#[allow(dead_code)]
fn island_sidecar_save(env: &mut Environment, fname: &str, bit: u32, root: id) -> Option<String> {
    if (ISLAND_LOAD_FAILED.load(O) & bit) != 0 {
        let p = island_data_path(env, fname);
        if island_save_blocked(env, p, bit, fname) {
            return None;
        }
    }
    if root == nil {
        return None;
    }
    let arch_cls = env.objc.get_known_class("NSKeyedArchiver", &mut env.mem);
    if arch_cls == nil {
        return None;
    }
    let arch_s = island_sel(env, "archivedDataWithRootObject:");
    let data: id = msg_send(env, (arch_cls, arch_s, root));
    if data == nil {
        log!("[MOLECHEAT] island: 存盘 {} 失败(归档返回 nil)", fname);
        return None;
    }
    let path = island_data_path(env, fname);
    if path == nil {
        return None;
    }
    let write_s = island_sel(env, "writeToFile:atomically:");
    let ok: bool = msg_send(env, (data, write_s, path, true));
    if ok {
        log_dbg!("[MOLECHEAT] island: 存盘 {}(ok={})", fname, ok);
    } else {
        ISLAND_SAVE_FAILED.store(true, O); // [2026-09-24 第四轮 K3 I6-5] 新侧档同一口径:交给 island_flush 重新置脏并退避重试
        log!("[MOLECHEAT] island: 存盘 {}(ok={})", fname, ok);
    }
    Some(format!("存盘 {}(ok={})", fname, ok))
}

// ════════ [2026-09-24 第四轮骨架] 岛档统一挂钩点 ════════
// 各实施包只在自己的「── [Kx] ──」槽位注释【下方】追加调用行,不改签名、不动别的槽位,也不删槽位注释
// (槽位注释是合并锚点:相邻两包的插入之间隔着一行未改动的注释,git 合并不会冲突)。

/// 进岛布局就绪挂钩:build_default_island_mapdata 两条分支(读档岛/默认岛)在 setMapData: 与 restore_seqid_cursor
/// 之后、return true 之前各调一次。此刻 NewSceneData.mapData 已就位,时序早于 LoadingHoliday case3 的
/// -[ObjectManager removeAllObjects](0x252f9e)与 loadNewScene→loadMapFromData→loadMapObjects,
/// 也早于 CafeShop 两个 init(hasQuest 只在 init 算一次)与 HolidayVillageLayer onEnter 的 8 次 checkConditions:。
/// [2026-10-03] 跑在运行循环受理点 island_inject_poll 里(getAllObjectsListFromServerWithStartId: 臂只置标志),或 state2 兜底里;
/// 可以自由发宿主消息,不涉及 r0-r3。
fn island_after_layout_ready(env: &mut Environment) {
    log_dbg!("[MOLECHEAT] island: 挂钩 island_after_layout_ready");
    // ── [K4] 未来时间戳收敛 ──
    island_clamp_future_timestamps(env); // [2026-09-24 第四轮 K4 I4-05] 船/打工任务/NPC 冷却的超前起点夹到现在
    // ── [K9] 仓库/飞鸟/增强道具回灌 mapData 键 8/11/21 ──
    island_storage_inject(env); // [2026-09-24 第四轮 K9] island_storage.dat → mapData,交给原版 loadMapObjects 回填
    // ── [K10] 咖啡馆许愿任务三张表恢复 + 当日任务池下发 ──
    island_cafe_restore_and_offer(env);
    // ── [K11] 超级贝壳树侧档读入缓存 ──
    island_shelltree_load(env); // [2026-09-24 第四轮 K11 I2-04]
    // ── [K12] 岛成就累计计数/小游戏前三名恢复 ──
    island_misc_restore(env); // [2026-09-24 第四轮 K12 I7-03/I6-01/I7-05] island_misc.dat 读回岛成就累计计数与小游戏前三名
    let _ = env;
}

/// 落盘前置挂钩:island_flush 在主档 saveUserinfoToLocal 之后、save_island_userinfo 之前调用。
/// 此刻 ObjectManager 活表仍满载岛对象(unloadMap 尚未执行)。
fn island_flush_prepare(env: &mut Environment) {
    log_dbg!("[MOLECHEAT] island: 挂钩 island_flush_prepare");
    // ── [K9] 仓库/飞鸟/增强道具落盘 + 清掉读档时注入 mapData 的 8/11/21 键 ──
    island_storage_flush(env); // [2026-09-24 第四轮 K9] 活表 → island_storage.dat,并移除注入键
    let _ = env;
}

/// 落盘附加挂钩:island_flush 在 save_island_fragments 之后调用,返回各侧档的落盘摘要,并入 island_flush 的汇总日志。
fn island_flush_extras(env: &mut Environment) -> Vec<String> {
    log_dbg!("[MOLECHEAT] island: 挂钩 island_flush_extras");
    #[allow(unused_mut)]
    let mut out: Vec<String> = Vec::new();
    // ── [K10] 咖啡馆 island_cafe.dat ──
    if let Some(sum) = island_cafe_flush(env) {
        out.push(sum);
    }
    // ── [K11] 超级贝壳树 island_shelltree.dat ──
    out.extend(island_shelltree_flush(env)); // [2026-09-24 第四轮 K11 I2-04]
    // ── [K12] 成就累计/小游戏前三 island_misc.dat ──
    out.extend(island_misc_flush(env)); // [2026-09-24 第四轮 K12 I7-03/I6-01/I7-05] 只在岛上落盘,摘要并入汇总
    let _ = &mut *env;
    out
}

/// 岛档计时快进挂钩:K4 的 island_ff_offline 在回拨完 island_map.dat / island_userinfo.dat 之后调用,
/// 各侧档把自己存的绝对时间按 secs 回拨(等价于这段时间已经流逝)。只在主村、离线、不在岛会话时被调用。
#[allow(dead_code)]
fn island_ff_extras(env: &mut Environment, secs: f64) {
    log_dbg!("[MOLECHEAT] island: 挂钩 island_ff_extras(secs={})", secs);
    // ── [K9] island_storage.dat 增强道具剩余时间 ──
    island_storage_ff(env, secs); // [2026-09-24 第四轮 K9] savedAt 前拨 secs,下次进岛多扣这段剩余秒
    // ── [K10] island_cafe.dat 已接打工类任务开始时刻 ──
    island_cafe_ff(env, secs);
    // ── [K11] island_shelltree.dat 倒计时起点 ──
    island_shelltree_ff(env, secs); // [2026-09-24 第四轮 K11 I2-04]
    let _ = env;
}

fn island_flush(env: &mut Environment, reason: &str) {
    // [2026-09-24 第四轮 K3 I6-5] 本轮写盘失败标志先清(四个 save_* 与 island_sidecar_save 在 writeToFile:atomically: 返回 NO 时置位);
    //   放在时间旅行闸之前:闸内提前返回时本轮"没有失败",末次落盘的当场重试不会被上一轮的旧标志误触发。
    ISLAND_SAVE_FAILED.store(false, O);
    // [2026-09-24 第五轮补挖 M-M6-1] 一进门就取走「跳过主档写」标志,任何早退都不会把它留给之后的节拍/离岛/生命周期落盘。
    let skip_main_save = ISLAND_SKIP_MAIN_SAVE_ONCE.swap(false, O);
    // [2026-09-24 第四轮 K3 I7-01] 时间旅行落盘闸:开发者「时间旅行」偏移(只增不减、只在本进程)期间,岛上所有计时
    //   (TMMapDataShip.beginDiscoverTime/beginFixTime、TMMapDataShop.beginTime、TMMapDataRestaurant.beginUpgradeTime、
    //   各 coolingTime、curQuestResult、NpcData.lastCoolDownTime 等)都是"未来"时刻;写进岛档后重启回到现实时间,
    //   -[DiscoveryShip checkIsDiscoverFinished] 0x361e56 vcmpe + 0x361e5e blt.w 对未来起点恒判未完成(不像餐厅/公寓会把起点重置成 now),
    //   cf_fix_residue 只修超前 15.5 年以上的残留 → 出海/NPC 冷却/打工任务长期卡死且不可逆。照 mole_items.rs on_enter_village
    //   与 mole_activity 侧档的既有做法:旅行期间岛档只留在内存、不落盘。
    //   [2026-09-25 第五轮遗留 C] 只挡落盘不够:每次进岛 build_default_island_mapdata 都从磁盘读岛档,离岛再进或重启后岛上进度
    //   回到旅行前,交任务的奖励却已经 add*InNewScene: 当场进了主档 → 同一条岛任务能反复领奖。现在旅行期间进不了岛
    //   (enterNewIslands 臂拦下并延迟弹原版风格提示,修改器「一键进入黄金岛」也先拒),岛会话中也开始不了旅行
    //   (mole_dev::time_travel_hours 用 island_session_active() 拒绝);本函数所有调用点都要求 ON_ISLAND,正常流程走不到本闸。
    //   闸保留作兜底:将来若出现绕过 enterNewIslands 的进岛路径,至少不把未来时间戳写进岛档;命中时日志直接点明有漏网路径。
    //   · 放在置 FLUSHING / 清 DIRTY 之前:不清 DIRTY、不更新 ISLAND_LAST_FLUSH(旅行只在重启时结束,留给那之后);
    //   · 节拍因此每拍都会走到这里(due 恒真),日志只在第一次打(偏移只增不减,一次就够),本分支零消息;
    //   · 有意连开头那次 [NewSceneData saveUserinfoToLocal](主档)也一起跳过:游戏自己的存档路径(add*InNewScene: 等)照常写主档,
    //     这里只是不再额外触发,不是漏写。四个 save_island_* 只有本函数一个调用点,不再各加重复闸。
    let tt_offset = crate::libc::time::time_offset_secs();
    if tt_offset != 0 {
        if !ISLAND_TT_SKIP_LOGGED.swap(true, O) {
            log!(
                "[MOLECHEAT] island: 时间旅行中不保存岛档(偏移 {} 秒,{}):兜底命中——旅行期间本不应在岛上,说明存在绕过 enterNewIslands 拦截的进岛路径;岛上进度只留在内存",
                tt_offset,
                reason
            );
        }
        return;
    }
    // [2026-09-24 第四轮 K3 N-D6-1] 整轮落盘与合并各自计时,log_dbg! 打出来供改前改后对比(大岛铺路场景)。
    let t_flush = Instant::now();
    // 先清脏标记:落盘过程中若又有新变化(理论上 merge/归档本身不会触发),会重新置脏、下个节拍再存。
    ISLAND_FLUSHING.store(true, O);
    ISLAND_DIRTY.store(false, O);
    // 先让游戏自己把主存档(经济/等级)落盘,再存我们的岛档。注:saveUserinfoToLocal@0x21dcac 归档的是【主村】
    // UserInfoData(GameData.userInfoData_),与岛 NewSceneUserInfoData 无关,岛进度由下面 save_island_userinfo 负责。
    // [2026-09-24 第五轮补挖 M-M6-1] 关键操作即时落盘且本批原版已经自己存过主档(见 ISLAND_BATCH_MAIN_SAVED)→ 不再重复写。
    let nsd_cls = if skip_main_save {
        log_dbg!("[MOLECHEAT] island: {}:本批原版已存过主档,跳过重复的 saveUserinfoToLocal", reason);
        nil
    } else {
        env.objc.get_known_class("NewSceneData", &mut env.mem)
    };
    if nsd_cls != nil {
        let sh = env
            .objc
            .register_host_selector("sharedInstance".to_string(), &mut env.mem);
        let nsd: id = msg_send(env, (nsd_cls, sh));
        if nsd != nil {
            let save_ui = env
                .objc
                .register_host_selector("saveUserinfoToLocal".to_string(), &mut env.mem);
            let _: () = msg_send(env, (nsd, save_ui));
        }
    }
    // [2026-09-24 第四轮骨架] 落盘前置挂钩(活表仍满载,见函数注释)。
    island_flush_prepare(env);
    let s_ui = save_island_userinfo(env);
    // ★必须在真 startNewSceneFrom→unloadMap 清空 ObjectManager 活表【之前】,此刻活表满载岛对象。
    let t_merge = Instant::now();
    let merged = merge_new_island_objects_into_mapdata(env);
    let merge_ms = t_merge.elapsed().as_secs_f64() * 1000.0;
    let s_map = save_island_map(env);
    let s_ships = save_island_ships(env);
    let s_frag = save_island_fragments(env);
    // [2026-09-24 第四轮骨架] 新侧档落盘挂钩,摘要并入下面的汇总日志。
    let extras = island_flush_extras(env);
    ISLAND_LAST_FLUSH.with(|c| c.set(Some(Instant::now())));
    ISLAND_FLUSHING.store(false, O);
    // [扫描修 2026-09-15] F10-6 汇总成一行(见函数注释)。
    let mut parts: Vec<String> = [s_ui, s_map, s_ships, s_frag].into_iter().flatten().collect();
    parts.extend(extras);
    // [2026-09-24 第四轮 K3 I6-5] 有岛档写盘失败(writeToFile:atomically: 返回 NO;坏档保护的跳过返回 None、不算失败):
    //   以前 DIRTY 已在开头清掉、调用方又不看返回值,失败后只剩日志,要等玩家恰好再产生一次变化才会重写 → 留下错版组合。
    //   现在重新置脏,让节拍在 10 秒后自动重试(退避:别每 1.5 秒重跑一次含主档 AES 加密的整套落盘)。
    //   不做"任一档失败就跳过后续档":四个文件各自 tmp+rename 原子写,userinfo 已先写成功时跳过 map/ships/fragments 只会扩大损失面;
    //   也不做跨档代号/按最旧一代回滚(fragments 为空时按设计不写文件,代号天然落后,按最旧一代为准等于每次进岛回滚真实进度)。
    let failed = ISLAND_SAVE_FAILED.load(O);
    let failed_names = if failed {
        island_failed_file_names(&parts)
    } else {
        String::new()
    };
    if failed {
        ISLAND_DIRTY.store(true, O);
        ISLAND_RETRY_AFTER
            .with(|c| c.set(Some(Instant::now() + std::time::Duration::from_secs(ISLAND_RETRY_BACKOFF_SECS))));
    } else {
        ISLAND_RETRY_AFTER.with(|c| c.set(None));
    }
    ISLAND_FAILED_FILES.with(|c| *c.borrow_mut() = failed_names.clone());
    let body = if parts.is_empty() {
        "本次没有需要写入的岛档".to_string()
    } else {
        parts.join(" / ")
    };
    if merged > 0 {
        log!("[MOLECHEAT] island: {} → {}(合并新放置建筑 {} 个)", reason, body, merged);
    } else {
        log!("[MOLECHEAT] island: {} → {}", reason, body);
    }
    if failed {
        log!(
            "[MOLECHEAT] island: 岛档写盘失败({})→ 已重新标记为未保存,节拍 {} 秒后自动重试",
            failed_names,
            ISLAND_RETRY_BACKOFF_SECS
        );
    }
    log_dbg!(
        "[MOLECHEAT] island: island_flush 耗时 {:.1} ms(其中合并新放置 {:.1} ms)",
        t_flush.elapsed().as_secs_f64() * 1000.0,
        merge_ms
    );
}

/// [2026-09-24 第四轮 K3 I7-01] 「时间旅行中不保存岛档」日志是否已打过(本进程只打一次,见 island_flush 开头)。
static ISLAND_TT_SKIP_LOGGED: AtomicBool = AtomicBool::new(false);

/// [2026-09-25 第五轮遗留 C] 时间旅行中进岛被拦时给玩家看的提示(enterNewIslands 臂的延迟弹框与修改器「一键进入黄金岛」的
/// 底部提示共用同一段正文;get_static_str 静态串,不释放)。标点照 mole_activity 的 TIME_TRAVEL_PAID_BLOCKED_MSG 用全角。
pub const ISLAND_TT_ENTER_BLOCKED_MSG: &str = "时间旅行中不能进入黄金岛（这段时间岛上进度无法保存）。重新启动游戏回到现实时间后即可进岛；要测岛上计时，请重启后在主村用开发工具「岛档快进」。";
/// [2026-09-25 第五轮遗留 C] 时间旅行拦岛提示已排队(moleIslandTimeTravelNotice 还没弹出或还在等别的框关掉)。
/// 仿 ISLAND_FLUSH_NOW_PENDING:置位期间再拦进岛不重复排队(只把重试计数清零、延长那条链),免得先后弹出两个相同的框;
/// 由 island_show_tt_notice 在弹出/放弃/排不上时清零。
static ISLAND_TT_NOTICE_PENDING: AtomicBool = AtomicBool::new(false);
/// [2026-09-25 第五轮遗留 C] 延迟提示的重试次数:每拦一次进岛清零;别的提示框占着屏时 0.5 秒后再试。
static ISLAND_TT_NOTICE_TRIES: AtomicU32 = AtomicU32::new(0);
/// [2026-09-25 第五轮遗留 C] 重试上限:40 次 × 0.5 秒 ≈ 20 秒。旅行 +1h/+24h 之后主村可能先冒出计时类提示框,
/// 玩家手动关掉它往往要好几秒;每次重试只发 sharedInstance/parent 两条轻量消息,开销可以忽略。
const ISLAND_TT_NOTICE_MAX_TRIES: u32 = 40;

/// [2026-09-25 第五轮遗留 C] 把 [GameManager moleIslandTimeTravelNotice] 用 performSelector:withObject:afterDelay: 排到运行循环的
/// perform 相位(宿主实现只登记请求、不同步跑游戏逻辑;参数 (SEL, id, f64) 与 island_request_flush_now 相同)。
/// GameManager 不实现该选择子,由 intercept 里开关块外的同名臂接住。会打乱 r0-r3,调用方都是吞掉调用的臂。返回是否排上了。
fn island_schedule_tt_notice(env: &mut Environment, gm: id, delay: f64) -> bool {
    if gm == nil {
        log!("[MOLECHEAT] island: 时间旅行拦岛提示排不上(GameManager 为 nil)");
        return false;
    }
    let s = island_sel(env, "moleIslandTimeTravelNotice");
    let perform = island_sel(env, "performSelector:withObject:afterDelay:");
    let _: () = msg_send(env, (gm, perform, s, nil, delay));
    true
}

/// [2026-09-25 第五轮遗留 C] 弹「时间旅行中不能进入黄金岛」(只在 moleIslandTimeTravelNotice 臂里调用:宿主自排的选择子、
/// perform 相位,栈上没有游戏方法体,不在 drawScene/mainLoop 帧栈上,可以发消息)。
/// 为什么必须延迟弹、不能在 enterNewIslands 臂里当场弹:飞机热区(-[VillageLayer checkSpecailZone:] 0x374f4)与活动公告
///   (-[ActivityBulletinLayer onJoinInActivity] 0x3aac42)都是先弹原版「去黄金岛」确认框,玩家点「是」后
///   -[MessageBox onButtonYes:]@0xcb6e4 先在 0xcb742 [target performSelector:enterNewIslands],之后才在 0xcb754 detech
///   (0xcbb8e removeFromParentAndCleanup: + 0xcbbaa purgeMessageBox 释放单例)。当场弹时确认框还挂在场景上,
///   -[MessageBox showWithTarget:…object:]@0xca650 在 0xca66e 取 [self parent]、0xca674 非 nil 就 bne.w 0xcaa4e 直接返回
///   → 提示被静默吞掉,随即连框一起被 detech 关掉,玩家什么也看不到。排到运行循环后确认框已被 purge,sharedInstance 新建的框
///   parent 为 nil,能正常显示。仍有别的框占着屏(parent 非 nil)时 0.5 秒后再试,最多 ISLAND_TT_NOTICE_MAX_TRIES 次。
/// 调用序列照原版本方法自己的拒绝分支 0x3773c-0x377ae:[[MessageBox sharedInstance] showWithTarget:nil selector:0 title:nil
///   message:msg type:6 vipgold:0](type 6 只有「确定」、关框无回调),见 show_game_message_box。
fn island_show_tt_notice(env: &mut Environment) {
    let mb_cls = env.objc.get_known_class("MessageBox", &mut env.mem);
    if mb_cls == nil {
        ISLAND_TT_NOTICE_PENDING.store(false, O);
        return;
    }
    let sh = island_sel(env, "sharedInstance");
    let mb: id = msg_send(env, (mb_cls, sh));
    if mb == nil {
        ISLAND_TT_NOTICE_PENDING.store(false, O);
        return;
    }
    let parent_s = island_sel(env, "parent");
    let parent: id = msg_send(env, (mb, parent_s));
    if parent != nil {
        // 别的提示框还开着(show 会在 0xca674 直接返回):留着排队标志,0.5 秒后再试。
        if ISLAND_TT_NOTICE_TRIES.fetch_add(1, O) < ISLAND_TT_NOTICE_MAX_TRIES {
            let gm_cls = env.objc.get_known_class("GameManager", &mut env.mem);
            let gm: id = if gm_cls != nil {
                let smgr = island_sel(env, "sharedManager");
                msg_send(env, (gm_cls, smgr))
            } else {
                nil
            };
            if island_schedule_tt_notice(env, gm, 0.5) {
                return;
            }
        } else {
            log!("[MOLECHEAT] island: 时间旅行拦岛提示放弃(别的提示框一直开着);进岛照样已拦下");
        }
        ISLAND_TT_NOTICE_PENDING.store(false, O);
        return;
    }
    ISLAND_TT_NOTICE_PENDING.store(false, O);
    let msg = crate::frameworks::foundation::ns_string::get_static_str(env, ISLAND_TT_ENTER_BLOCKED_MSG);
    if show_game_message_box(env, msg, 6, nil, SEL::null()) {
        log!("[MOLECHEAT] island: 已弹「时间旅行中不能进入黄金岛」提示");
    }
}

/// [2026-09-24 第四轮 K3 I6-5] 当前这轮 island_flush 里有岛档 writeToFile:atomically: 返回 NO。
/// island_flush 开头清零;四个 save_island_* 与 island_sidecar_save 在 ok==false 分支置位;坏档保护的跳过(返回 None)不算。
static ISLAND_SAVE_FAILED: AtomicBool = AtomicBool::new(false);
/// [2026-09-24 第四轮 K3 I6-5] 写盘失败后节拍重试的退避秒数。
const ISLAND_RETRY_BACKOFF_SECS: u64 = 10;
thread_local! {
    /// [2026-09-24 第四轮 K3 I6-5] 写盘失败后,节拍/即时落盘最早在这个时刻之后才重试(None = 不退避)。
    static ISLAND_RETRY_AFTER: Cell<Option<Instant>> = const { Cell::new(None) };
    /// [2026-09-24 第四轮 K3 I6-5] 最近一轮 island_flush 写失败的文件名(顿号分隔,空 = 没失败),供末次落盘重试打日志。
    static ISLAND_FAILED_FILES: RefCell<String> = const { RefCell::new(String::new()) };
}

/// [2026-09-24 第四轮 K3 I6-5] 从 island_flush 的落盘摘要里挑出 ok=false 的文件名。摘要格式统一是
/// 「存盘 <文件名>(…ok=false)」(四个 save_island_* 与 island_sidecar_save),取「存盘 」之后、第一个括号之前。
fn island_failed_file_names(parts: &[String]) -> String {
    let names: Vec<&str> = parts
        .iter()
        .filter(|p| p.contains("ok=false"))
        .map(|p| {
            let s = p.strip_prefix("存盘 ").unwrap_or(p.as_str());
            s.split(['(', '(']).next().unwrap_or(s)
        })
        .collect();
    if names.is_empty() {
        "未知文件".to_string()
    } else {
        names.join("、")
    }
}

/// [2026-09-24 第四轮 K3 I6-5] 写盘失败的退避期是否已过(节拍 due 判定与关键操作即时落盘都看它)。
fn island_retry_ready() -> bool {
    ISLAND_RETRY_AFTER
        .with(|c| c.get())
        .map_or(true, |t| Instant::now() >= t)
}

/// [2026-09-24 第四轮 K3 I6-5] 末次落盘(离岛 startNewSceneFrom 10→1、应用失活/进后台/终止):这之后不会再有节拍替它重试
/// (离岛后 ON_ISLAND 清零;进后台后线程挂起;终止后进程退出),所以有文件写失败时当场重试一次(不看退避),
/// 仍失败就把文件名打进 log!。重试也跑整套 island_flush:各档幂等,且与节拍重试同一条路径,不另起一套写法。
fn island_flush_final(env: &mut Environment, reason: &str) {
    island_flush(env, reason);
    if !ISLAND_SAVE_FAILED.load(O) {
        return;
    }
    let names = ISLAND_FAILED_FILES.with(|c| c.borrow().clone());
    log!(
        "[MOLECHEAT] island: {} 有岛档写盘失败({})→ 末次落盘,当场重试一次",
        reason,
        names
    );
    island_flush(env, &format!("{}·重试", reason));
    if ISLAND_SAVE_FAILED.load(O) {
        let names = ISLAND_FAILED_FILES.with(|c| c.borrow().clone());
        log!(
            "[MOLECHEAT] island: {} 重试后仍写盘失败({}):这些岛档保持上一次成功写入的内容",
            reason,
            names
        );
    }
}

/// [2026-09-24 第四轮 K3 I7-02/I9-06] 应用生命周期后置落盘:由 frameworks/uikit/ui_application.rs 在
/// send_will_resign_active / send_did_enter_background 的 pool drain 之前、exit() 的 WillTerminate 通知之后直接调用
/// ——此刻委托回调与对应通知都已发完:-[iMoleVillageAppDelegate applicationWillResignActive:]@0xfdb8 在 0x10102 调的
/// [NewSceneData updateBeginTime](0x21f49c)已让各岛对象在 onApplicationWillResignActive 里 setModObjectToServer: 回写进
/// mapData(商铺 0x32050a/0x3205de、Building 0xb2c74、DiscoveryShip 0x36103e),这时落盘才收得全。
/// 宿主直接调用、不在 intercept 里:零重入(不经 objc_msgSend 拦截)、不涉及 r0-r3 快照。
/// 门控:离线岛总闸开、非在线模式、在岛上(离岛过渡/进岛加载中不写,离岛那次已在 startNewSceneFrom 10→1 臂落过)。
/// only_if_dirty:失活那次无条件落(与原来退出落盘一致,顺带收下不经置脏路径的活对象字段);进后台/终止紧跟在失活之后,
///   只在这之间又有变化(或上一轮失败被重新置脏)时再落,免得同一时刻连写两三遍。失败时 island_flush_final 当场重试一次。
pub fn island_lifecycle_flush(env: &mut Environment, reason: &str, only_if_dirty: bool) {
    if !ENABLE_NEWSCENE_ISLAND.load(O)
        || env.options.network_access
        || ONLINE_MODE.load(O)
        || !ON_ISLAND.load(O)
        || ISLAND_FLUSHING.load(O)
    {
        return;
    }
    if only_if_dirty && !ISLAND_DIRTY.load(O) {
        return;
    }
    island_flush_final(env, reason);
}

/// [2026-09-24 第四轮 K3 I5-04] 「关键操作即时落盘」已排队(还没被受理)。置位期间不再重复排队。
/// [2026-09-25 第五轮遗留 FLUSH] 只由运行循环受理点 island_flush_now_poll 清零(含岛总闸关闭/在线模式时的兜底;
///   以前由 moleIslandFlushNow 臂清零,该臂已删)。
static ISLAND_FLUSH_NOW_PENDING: AtomicBool = AtomicBool::new(false);
/// [2026-09-24 第五轮补挖 M-M6-1] 本批即时落盘排队之后,原版是否已经自己存过主档(且之后没有再改主村 UserInfoData)。
///   原版 -[NewSceneData addGoldInNewScene:]@0x21f748 在 0x21f7a2、addXpInNewScene: 在 0x21f6fe 各自立即 saveUserinfoToLocal,
///   addVipGoldInNewScene: 在 0x21f65a 经 saveUserinfoBothInLocalAndRemote 转调同一方法;这时 island_flush 开头再存一次主档
///   (整份 UserInfoData 归档 + AES 加密写盘)纯属重复。由置脏臂维护:排队时清零,之后见到 NewSceneData saveUserinfoToLocal
///   置 1,再见到主村 UserInfoData 的 add*/set* 清零(改了还没存)。
static ISLAND_BATCH_MAIN_SAVED: AtomicBool = AtomicBool::new(false);
/// [2026-09-24 第五轮补挖 M-M6-1] 下一次 island_flush 跳过开头那次主档写(只由 island_flush_now_poll 在确认本批已存过主档时置位,
///   island_flush 一进门就取走并清零,早退路径也不会留给后面的节拍/离岛落盘)。
static ISLAND_SKIP_MAIN_SAVE_ONCE: AtomicBool = AtomicBool::new(false);

/// [2026-09-24 第四轮 K3 I5-04] 这条消息是不是「关键操作」:原版在这些点上已经【立即】写了主档(或改了只存在岛档里的进度指针),
/// 岛档却要等节拍(每秒一拍、距上次 ≥1.5 秒)才写,窗口内强杀就会出现"钱扣了/奖励领了、岛上没变"或任务指针回滚可重复领奖。
///   · -[NewSceneData addGoldInNewScene:]@0x21f748 → 0x21f7a2 saveUserinfoToLocal;addVipGoldInNewScene:@0x21f600 → 0x21f65a
///     saveUserinfoBothInLocalAndRemote;addXpInNewScene:@0x21f6a4 同样立即存主档;addBuildValueInNewScene:@0x21f7cc 本身不存,人气值只靠岛档。
///     调用方含 -[NewSceneQuest postFinish]@0x32a2a0(0x32a30e rewardXP:vipGold:buildValue: 先发奖,0x32a334 才 setCurQuestId:0)、
///     -[NewScenePorter finishBuild:] 扣款 0x26d428/0x26d502、商铺进货 -[NewSceneShop showCostGold:] 等。
///   · -[NewSceneUserInfoData setCurQuestId:/setNextQuestId:/setExtendMap:]:任务指针与扩地(0x25c28a)只存在 island_userinfo.dat。
///   · -[NetworkManager addObjectToServer:]:新放置建筑(finishBuild: 0x26d790、finishEdit 0x26fc98 等)要靠落盘时的合并才进 mapData。
fn island_is_key_op(class: &str, sel: &str) -> bool {
    match class {
        "NewSceneData" => matches!(
            sel,
            "addGoldInNewScene:"
                | "addVipGoldInNewScene:"
                | "addXpInNewScene:"
                | "addBuildValueInNewScene:"
        ),
        "NewSceneUserInfoData" => matches!(sel, "setCurQuestId:" | "setNextQuestId:" | "setExtendMap:"),
        "NetworkManager" => sel == "addObjectToServer:",
        // [2026-09-24 第五轮补挖 M-M1-2] 岛日常领奖/小游戏直调主村 UserInfoData 发奖(不经 add*InNewScene:,原版不当场存主档,
        //   而 map.dat 已当场记为领过):排一次即时落盘,island_flush 开头的 saveUserinfoToLocal 把奖励写进 userinfo.dat。
        "UserInfoData" => matches!(sel, "addGold:" | "addXp:"),
        _ => false,
    }
}


/// [2026-09-24 第四轮 集成补漏] 咖啡馆许愿任务三张本地表(island_cafe.dat,K10)的写入点也要置脏。
/// 根因:接任务 -[NewSceneData addAcceptedNotifyQusetListInLocal:wihtFinishedRequireThingsCount:]@0x220478、
///   进度 modAcceptNotifyQuestData:withRequireThingsCount:@0x220d08、交任务 deleteAcceptedNotifyQusetFromLocalList:@0x220848
///   (内部转 updateUnrewardNotifyQuest:andCurrentRewardObjectID:@0x2212f0)、领奖 deleteUnrewardNotifyQuest:@0x221104 /
///   addFinishedNotifyQuestWithQuestId:@0x22219c 都只改内存表,原版随即发包给服务器;离线包被吞,又不经过任何置脏方法,
///   只接一条收获类任务、不做别的操作就被强杀,这次接取与进度会丢。只置脏,不排即时落盘(领奖发的经验/摩尔豆本身走
///   add*InNewScene: 已是关键操作)。
fn island_is_cafe_table_op(sel: &str) -> bool {
    matches!(
        sel,
        "addAcceptedNotifyQusetListInLocal:wihtFinishedRequireThingsCount:"
            | "modAcceptNotifyQuestData:withRequireThingsCount:"
            | "deleteAcceptedNotifyQusetFromLocalList:"
            | "updateUnrewardNotifyQuest:andCurrentRewardObjectID:"
            | "updateUnrewardNotifyQuest:andUnrewardObjectsIds:"
            | "deleteUnrewardNotifyQuest:"
            | "addFinishedNotifyQuestWithQuestId:"
    )
}

/// [2026-09-24 第四轮 K3 I5-04] 关键操作即时落盘:在当前这条游戏调用栈整个返回之后才落盘,postFinish 后续的
/// setCurQuestId:0/setCurQuestResult:、finishBuild: 之后的 addObjectToServer: 等都已完成,一次写盘全收;窗口从 ≤2.5 秒缩到约一帧。
/// 不复用 moleIslandTick(会被 <600ms 的重复节拍去重吞掉),也不拦 saveUserinfoBothInLocalAndRemote(同步写盘会卡在游戏方法中段)。
/// [2026-09-25 第五轮遗留 FLUSH] 只置排队标志,由主线程运行循环本轮 perform 相位之后的 island_flush_now_poll 受理;
/// 纯原子操作,不发消息、不碰寄存器,可以在任何钩子里(含 CCScheduler / innerupdate: 帧栈)调用。
///   以前这里用 [[GameManager sharedManager] performSelector:@selector(moleIslandFlushNow) withObject:nil afterDelay:0] 排队,
///   要在置脏臂里、关键操作的调用栈上发两条宿主消息;而关键操作并不都来自触摸,例如餐厅升级倒计时走完:
///   -[NewSceneRestaurant createBuildingForMapData:] 0x31be1a 以 1.0 秒间隔 scheduleSelector: innerupdate: →
///   -[NewSceneRestaurant innerupdate:] 0x31c2e0 发 onUpgradeFinishHandler → 0x31c5b2 checkConditions:2 →
///   checkConditions:itemId: 0x334ad6 saveAchieveUnlockData: → 0x335188 showRewards: → 0x334dfc addXpInNewScene:(关键操作);
///   商铺自动卖完更常见:-[NewSceneShop innerupdate:] 0x31de6a onFinishHandler → 0x31f40a showOutGoldXP →
///   0x31e7ca addGoldInNewScene: / 0x31e898 addXpInNewScene:。这两条都跑在 CADisplayLink → CCDirector mainLoop →
///   CCScheduler 的帧栈上,违反「帧栈上不发宿主消息」(本仓血泪:帧栈里 msg_send 曾饿死运行循环、触发调度器重入活锁)。
///   另外旧写法的 afterDelay: 排在 currentRunLoop 上(ns_object.rs performSelector:withObject:afterDelay:),关键操作若发生在
///   非主 guest 线程,moleIslandFlushNow 会排到那条线程的运行循环上、可能永不触发,PENDING 就一直卡在 true、此后即时落盘全失效;
///   现在由主线程统一受理,不会卡住。
fn island_request_flush_now() {
    // 落盘过程中(island_flush 自己会触发 add*/set*)不排;时间旅行中落盘闸反正不写,也不排(time_offset_secs 是一次原子读)。
    if ISLAND_FLUSHING.load(O) || crate::libc::time::time_offset_secs() != 0 {
        return;
    }
    if ISLAND_FLUSH_NOW_PENDING.swap(true, O) {
        return; // 已经排过一次,本轮受理时会把本次变化一起写掉
    }
    ISLAND_BATCH_MAIN_SAVED.store(false, O); // [第五轮补挖 M-M6-1] 新批次:还没看到原版存主档
}

/// [2026-10-03] 进岛 state1 布局注入是否在排队(见 ISLAND_INJECT_PENDING)。ns_run_loop 主线程每轮都调,只有一次原子读。
pub fn island_inject_pending() -> bool {
    ISLAND_INJECT_PENDING.load(O)
}

/// [2026-10-03] 进岛 state1 布局注入受理点:ns_run_loop 主线程、本轮 perform 相位之后调用,栈上没有游戏方法体,可以自由发宿主消息。
/// 仍在进岛加载中才注入(与原臂同一条件);state2 兜底(island_state2_reinject_if_empty)若已先注入,它会清掉标志,这里不重复。
/// 定时器回调自带自动释放池,这里没有,自建一个包住整次注入。
pub fn island_inject_poll(env: &mut Environment) {
    if !ISLAND_INJECT_PENDING.swap(false, O) {
        return;
    }
    if !(ISLAND_ENTER_WINDOW.load(O) > 0 || ISLAND_LOADING.load(O)) {
        log!("[MOLECHEAT] island: state1 布局注入受理时已不在进岛加载中,放弃");
        return;
    }
    let pool_cls = env.objc.get_known_class("NSAutoreleasePool", &mut env.mem);
    let new_s = island_sel(env, "new");
    let pool: id = msg_send(env, (pool_cls, new_s));
    let ok = build_default_island_mapdata(env);
    log_dbg!("[MOLECHEAT] island: state1 布局注入(运行循环受理)ok={}", ok);
    let drain_s = island_sel(env, "drain");
    let _: () = msg_send(env, (pool, drain_s));
}

/// [2026-09-25 第五轮遗留 FLUSH] 「关键操作即时落盘」是否在排队。ns_run_loop::run_run_loop 主线程每轮都调,只有一次原子读。
pub fn island_flush_now_pending() -> bool {
    ISLAND_FLUSH_NOW_PENDING.load(O)
}

/// [2026-09-25 第五轮遗留 FLUSH] 「关键操作即时落盘」受理点(顶替原 moleIslandFlushNow 臂)。
/// 只由 ns_run_loop::run_run_loop 在主线程、本轮 perform 相位之后调用:这时本轮触摸(uikit::handle_events)、定时器
/// (CADisplayLink → CCDirectorDisplayLink mainLoop → drawScene → CCScheduler)、perform 队列都已返回,栈上没有任何游戏方法体,
/// 可以自由发宿主消息;不在 intercept 里,不涉及 r0-r3 快照。时机等于原来的 afterDelay:0(同一轮)。
///   嵌套运行循环排查(主线程正常流程只有 ui_application.rs [NSRunLoop run] 这一层):
///   · CFRunLoopRun 桩共 7 处调用:-[IMCommonMgr checkUpdates:] 0x43e7b6/0x43e800、-[IMProductMetricMgr performMetricReporting:]
///     0x4489c8(经 0x448a9a performSelectorInBackground:)、-[IMNiceParamsMgr collectNiceParams] 0x449a78(经 0x44946c
///     performSelectorInBackground:)、三个 ASIHTTPRequest 变体 +runRequests 0x4d44ce/0x517462/0x55bf5a,全部在后台/网络线程;
///     checkUpdates: 由 0x43e96a/0x43e98e performSelectorInBackground: 进入;
///   · CFRunLoopRunInMode 桩共 5 处:-[CCDirectorFast mainLoop] 0x2f4e56/0x2f4e7e(本游戏导演类是 CCDirectorDisplayLink,用不到)、
///     ASIHTTPRequest_AppDriverChina +runRequests 0x6f1a9c(网络线程)、BWCrashReportTextFormatter 0x53f828 与
///     UncaughtExceptionHandler handleException: 0x829eea(只在崩溃/异常时);
///   · runUntilDate: 只有 NewRelic 0x761126 一处;runMode:beforeDate: 虽有第三方 SDK 引用,touchHLE 的 NSRunLoop 没实现它。
/// 自动释放池只包住 island_flush 那一次(与 ns_timer.rs 定时器回调、生命周期落盘同一写法):以前在 perform 相位里落盘时
///   archivedDataWithRootObject: 等返回的自动释放对象全泄漏到最外层池,现在当场 drain;落盘子函数只经 setObject:forKey:/addObject:
///   这类会 retain 的方法挂对象,不缓存对象指针。解释器合并等待期零消息、不建池。
/// 已知的细微时序差异:关键操作若发生在 perform 相位的回调里(节拍臂 island_resend_quest4_action、宿主自排的离线应答等),
///   而游戏在那之前已用 afterDelay:0 排了后续,旧方案按先进先出下一轮先跑那个后续再落盘,现在本轮末就落盘,
///   那个后续的改动会重新置脏、由节拍补写(若本身又是关键操作还会再排一次);原版主档不受影响。
/// 保留的行为:主档去重(ISLAND_SKIP_MAIN_SAVE_ONCE)、解释器 1 秒合并、写盘失败退避(island_retry_ready)、
///   时间旅行闸(island_request_flush_now 一道、island_flush 开头一道)、岛总闸关闭/在线模式时清标志不落盘。
pub fn island_flush_now_poll(env: &mut Environment) {
    if !ISLAND_FLUSH_NOW_PENDING.load(O) {
        return;
    }
    // 岛总闸关着(含在线模式强制关)或在线模式:清掉排队标志,不碰岛档(原 moleIslandFlushNow 开关兜底臂的职责)。
    if !ENABLE_NEWSCENE_ISLAND.load(O) || env.options.network_access || ONLINE_MODE.load(O) {
        ISLAND_FLUSH_NOW_PENDING.store(false, O);
        ISLAND_BATCH_MAIN_SAVED.store(false, O);
        return;
    }
    // [2026-09-24 第五轮补挖 M-M6-1] 只在解释器构建(iOS / cpu_interpreter)上:距上次落盘不到 1 秒就先不落,
    //   PENDING 与 BATCH_MAIN_SAVED 保持不动(期间的关键操作不重复排队),下一轮(≤16ms)再看;连点收店/进货时
    //   第一次立即落盘、之后最迟约 1 秒合并成一次:解释器下一整轮归档(每个 TMMapData 的 encodeWithCoder: 都在 guest 里跑)
    //   加主档加密写盘会明显掉帧。桌面 JIT 构建保持立即落盘。节拍先落了盘也无妨:到时 DIRTY 已清,下面直接空转。
    //   [第五轮遗留 FLUSH] 以前是按剩余时间 (1-el).max(0.05) 再 afterDelay 排一次,现在改为逐轮轮询,语义相同、零消息。
    #[cfg(any(target_os = "ios", feature = "cpu_interpreter"))]
    {
        let recent = ISLAND_LAST_FLUSH
            .with(|c| c.get())
            .is_some_and(|t| t.elapsed().as_secs_f64() < 1.0);
        if recent && ON_ISLAND.load(O) && ISLAND_DIRTY.load(O) && !ISLAND_FLUSHING.load(O) {
            return;
        }
    }
    ISLAND_FLUSH_NOW_PENDING.store(false, O);
    let batch_saved = ISLAND_BATCH_MAIN_SAVED.swap(false, O);
    // 不看 1.5 秒节流(这正是要绕开的窗口),但看写盘失败的退避(免得连续失败时每次操作都重跑整套落盘)。
    if ON_ISLAND.load(O)
        && ISLAND_DIRTY.load(O)
        && !ISLAND_FLUSHING.load(O)
        && island_retry_ready()
    {
        let pool_cls = env.objc.get_known_class("NSAutoreleasePool", &mut env.mem);
        let new_s = island_sel(env, "new");
        let pool: id = msg_send(env, (pool_cls, new_s));
        ISLAND_SKIP_MAIN_SAVE_ONCE.store(batch_saved, O);
        island_flush(env, "关键操作即时落盘");
        let drain_s = island_sel(env, "drain");
        let _: () = msg_send(env, (pool, drain_s));
    }
}

/// [2026-09-24 第四轮 K3 I7-07] 岛档因坏档保护被禁写(原路径是解档失败、又没能改名隔离的坏档)时给玩家的一次性提示:
/// island_save_blocked 首次因坏档跳过某文件时置位,由 moleIslandTick 在岛上弹原版 MessageBox 后清零。
/// [2026-09-25 第五轮遗留 HOLD] 有意保留位(ISLAND_HOLD_BITS)跳过落盘时不置位,见 island_save_blocked 的 hold 分支。
/// 以前只有一行日志,玩家整局照常玩、退出后岛上进度全没,而交任务的经验/贝壳已进主档,下次还能再领。
static ISLAND_BLOCK_PROMPT_PENDING: AtomicBool = AtomicBool::new(false);

/// [2026-09-24 第四轮 K3 I7-07] 坏档保护位 → 文件名(提示里列出具体是哪几份)。
const ISLAND_FILE_NAMES: [(u32, &str); 8] = [
    (ISLAND_FILE_MAP, "island_map.dat"),
    (ISLAND_FILE_USERINFO, "island_userinfo.dat"),
    (ISLAND_FILE_SHIPS, "island_ships.dat"),
    (ISLAND_FILE_FRAGMENTS, "island_fragments.dat"),
    (ISLAND_FILE_STORAGE, "island_storage.dat"),
    (ISLAND_FILE_CAFE, "island_cafe.dat"),
    (ISLAND_FILE_SHELLTREE, "island_shelltree.dat"),
    (ISLAND_FILE_MISC, "island_misc.dat"),
];

/// [2026-09-24 第四轮 K3 I7-07] 在岛上弹一次「岛档损坏且无法隔离,本次进度不会保存」。只在 moleIslandTick 臂里调用
/// (宿主自排的选择子、perform 相位,栈上没有游戏方法体,不在 drawScene/mainLoop 帧栈上)。
/// 调用序列照原版同类提示:[[MessageBox sharedInstance] showWithTarget:nil selector:0 title:nil message:msg type:6 vipgold:0]
/// (type 6 只有「确定」、关框无回调),见 show_game_message_box。
///   · 保护位已全部解除(玩家修好/删掉了文件,island_save_blocked 或读档已自愈)→ 不弹,直接清待提示;
///   · 正有别的提示框在显示([mb parent] 非 nil,原版 -[MessageBox showWithTarget:…object:] 0xca672 此时直接返回、什么都不做)
///     → 留着待提示,下一拍再试,免得这次提示被静默丢掉;
///   · 不把 ISLAND_DIRTY 放回 true(否则每 1.5 秒重跑一次含主档 AES 的整套落盘);靠 island_save_blocked 已有的
///     「原路径坏档没了就解除保护」在玩家下一次真实操作置脏时自愈。
///   · 文案区分两种恢复方式:删掉文件 → 本会话下一次落盘时 island_save_blocked 发现原路径已空即解除保护(当场恢复);
///     修好文件(原路径仍有文件)→ 本会话仍按保护跳过,要等下次进岛解档成功(island_note_load_ok)才解除。
///   · [2026-09-25 第五轮遗留 HOLD] 有意保留位(ISLAND_HOLD_BITS)不提示也不列名(见 island_save_blocked 的 hold 分支):
///     只剩保留位时不弹;布局档真坏又隔离失败时名单里只有真坏的那几份,不再把完好的船档/贝壳树档一起列成「损坏」。
fn island_show_block_prompt(env: &mut Environment) {
    let bits = ISLAND_LOAD_FAILED.load(O) & !ISLAND_HOLD_BITS.load(O);
    if bits == 0 {
        ISLAND_BLOCK_PROMPT_PENDING.store(false, O);
        return;
    }
    let mb_cls = env.objc.get_known_class("MessageBox", &mut env.mem);
    if mb_cls == nil {
        ISLAND_BLOCK_PROMPT_PENDING.store(false, O);
        return;
    }
    let sh = island_sel(env, "sharedInstance");
    let mb: id = msg_send(env, (mb_cls, sh));
    if mb == nil {
        return;
    }
    let parent_s = island_sel(env, "parent");
    let parent: id = msg_send(env, (mb, parent_s));
    if parent != nil {
        return; // 别的提示框还开着,下一拍再弹
    }
    let names: Vec<&str> = ISLAND_FILE_NAMES
        .iter()
        .filter(|(b, _)| (bits & *b) != 0)
        .map(|(_, n)| *n)
        .collect();
    let text = format!(
        "黄金岛存档文件损坏且无法隔离({}),本次岛上进度不会保存。删掉游戏 Documents 目录下对应的 .dat 文件后会自动恢复保存;修好文件则下次进岛时恢复。",
        names.join("、")
    );
    let msg = crate::frameworks::foundation::ns_string::from_rust_string(env, text);
    let shown = show_game_message_box(env, msg, 6, nil, SEL::null());
    // MessageBox 只把文案 setString: 给自己的 CCLabelTTF(0xca6ee),不持有这个串 → 用完释放 from_rust_string 的 +1。
    release(env, msg);
    if shown {
        ISLAND_BLOCK_PROMPT_PENDING.store(false, O);
        log!(
            "[MOLECHEAT] island: 已弹「黄金岛存档文件损坏且无法隔离,本次岛上进度不会保存」提示({})",
            names.join("、")
        );
    }
}

/// [审计修] 标记岛存档需要落盘(纯原子操作,任何 hook 里都能安全调用,不碰寄存器)。
fn island_mark_dirty() {
    if ON_ISLAND.load(O) && !ISLAND_FLUSHING.load(O) {
        ISLAND_DIRTY.store(true, O);
    }
}

/// [审计修] 启动岛存档节拍:与调试悬浮窗 moleHudTick 同一模式——performSelector:withObject:afterDelay: 排到
/// 运行循环的 perform 相位执行,**完全不在 drawScene 帧栈里**(本仓血泪:帧栈里做 msg_send 会饿死运行循环、
/// 甚至触发 cocos2d 调度器重入活锁)。GameManager 不实现 moleIslandTick,由 intercept 接住。
fn start_island_tick(env: &mut Environment) {
    if ISLAND_TICK_RUNNING.swap(true, O) {
        // ★[审查修 2026-09-11] 闩锁自愈:节拍链可能已断而闩锁仍是 true(例如在岛上关掉"可建筑黄金岛·热点开关",
        //   排队的那一拍落到开关块外被当 no-op 丢弃)。距上一拍超过 3 秒就判定链已死、重新排程;链还活着就不重复开链。
        let stale = ISLAND_LAST_TICK
            .with(|c| c.get())
            .map_or(true, |t| t.elapsed().as_secs() >= 3);
        if !stale {
            return;
        }
        log!("[MOLECHEAT] island: 岛存档节拍链已断(>3s 未触发)→ 重新排程");
    } else {
        log!("[MOLECHEAT] island: 岛存档节拍已启动(每秒检查脏标记,节流 1.5s 落盘)");
    }
    ISLAND_LAST_TICK.with(|c| c.set(Some(Instant::now())));
    schedule_island_tick(env);
}

fn schedule_island_tick(env: &mut Environment) {
    let gm_cls = env.objc.get_known_class("GameManager", &mut env.mem);
    let smgr = env
        .objc
        .register_host_selector("sharedManager".to_string(), &mut env.mem);
    let gm: id = msg_send(env, (gm_cls, smgr));
    if gm == nil {
        ISLAND_TICK_RUNNING.store(false, O);
        return;
    }
    let tick = env
        .objc
        .register_host_selector("moleIslandTick".to_string(), &mut env.mem);
    let perform = env.objc.register_host_selector(
        "performSelector:withObject:afterDelay:".to_string(),
        &mut env.mem,
    );
    let _: () = msg_send(env, (gm, perform, tick, nil, 1.0f64));
}

/// [2026-09-06 审计修] 删除接管:原版 `-[NetworkManager deleteObjectFromServer:]` 发 1061 告诉服务器
/// "这个对象没了"。离线包被吞、mapData 从不删条目 → **拆掉/一键收纳掉的建筑下次进岛全部原地复活**,
/// 反复收纳还能凭空刷道具(仓库给了、地上还在)。这里按 seqId 从 mapData 全表移除,再吞掉原方法。
/// 调用者含 NewScenePorter removeEditObject / WrapperManager storeOnekey:(一键收纳,批量)/
/// SuperShellTree onChooseDelete,补在这一臂能一并覆盖。
fn delete_island_object(env: &mut Environment, snap: id) {
    if snap == nil {
        return;
    }
    let seq_s = env
        .objc
        .register_host_selector("objectSequenceId".to_string(), &mut env.mem);
    let seqid: i32 = msg_send(env, (snap, seq_s));
    if seqid == 0 {
        return;
    }
    let md = island_mapdata(env);
    if md == nil {
        return;
    }
    if let Some((arr, idx)) = island_find_by_seqid(env, md, seqid) {
        let rm = env
            .objc
            .register_host_selector("removeObjectAtIndex:".to_string(), &mut env.mem);
        let _: () = msg_send(env, (arr, rm, idx));
        // [扫描修 2026-09-15] F10-6 一键收纳 storeOnekey: 会批量逐个走到这里,逐次日志降为 log_dbg!。
        log_dbg!(
            "[MOLECHEAT] island: 删除写回 mapData seqId={} (removed @{})",
            seqid,
            idx
        );
    } else {
        // 会话内新放置、还没落过盘就被拆掉的对象本就不在 mapData 里,属正常;其余情况值得排查。
        log_dbg!(
            "[MOLECHEAT] island: 删除写回 seqId={} 在 mapData 中未找到(若非本局新放置的对象,请排查)",
            seqid
        );
    }
}

// ════════ [2026-09-24 第四轮 K9] 岛侧档 island_storage.dat:仓库(收纳箱)════════
// 原版岛仓库挂在 ObjectManager 活对象上(goodsInStorage_,+296),持久化是【服务器权威】:
//   · 写:收纳 -[NewSceneEditMenuLayer onChooseConfirm]@0x26a664(0x26a71e)与一键收纳 -[WrapperManager storeOnekey:]@0x392288
//     (0x3923de)都调 -[ObjectManager addGoodsNumber:andCount:]@0x42ea0:键 [NSString stringWithFormat:@"%d",物品号]
//     (0x42fde)→ 值 NSNumber 件数(0x42ff4 setObject:forKey:),随后 0x430f6 addStorageObjectToServerWithId:andCount: 上行
//     (离线被 sendPacket:commandId: 吞掉)。取出 -[NewSceneEditMenuLayer onButtonOkSelected:] 0x2695de 本地 setValue:(n-1);
//     取到只剩 0 件时改走 0x269846 removeObjectForKey: 直接删键(0x2695ca ble 分支)—— 岛会话内仓库的键会被删。
//   · 读:1062 下发的 mapData 键 "11" → -[NewGameManager loadMapObjects:mapData:forNPC:] 跳表(tbh 表基 0x24234c,
//     下标=键-1)→ 0x242ac4:枚举该字典 allKeys,[[NewSceneData sharedInstance] getObjectDataWithId:[键 intValue]] 非空
//     就 [[[ObjectManager sharedManager] goodsInStorage] setObject:原值 forKey:原键](0x242be8,键值原样,无需伪造元素)。
//   · 清:进岛 LoadingHoliday 0x252f9e unloadMap 与离岛 -[NewGameManager unloadMap] 0x2464f0 都走
//     -[ObjectManager removeAllObjects],0x466ce 清空 goodsInStorage_。
// 离线没有 1062 → 收纳进仓库的建筑(地图上已被 delete_island_object 删掉)退岛即连同买它的钱一起蒸发。
// 做法(补全原版回包数据,让原版逻辑自己跑):落盘时从活表拷一份写 island_storage.dat;进岛布局就绪时把它放回
// mapData["11"],由原版 loadMapObjects 在 case3 removeAllObjects 之后回填 —— 等价于服务器下发。
// 不拦截任何原版方法;不做 recycledHouses(一键收纳只有 type 5 已建成房屋走 recycleHouseWithId:level:andNumber:@0x474cc,
// 且 0x4753c 在 curSceneId==10 早退,而岛 propertyHV 580 件没有 type 5,岛上不可达)。
// [2026-09-24 第四轮 K9 I3-04] 同一套路再管两样同样「挂在 ObjectManager、靠 1062 mapData 非数组键回灌」的岛状态:
//   · 飞鸟 14182(15 贝壳,limit_count 1):-[NewSceneVillageMenuLayer addNewObject2Map:gift:] 0x25c198 addBird →
//     0x25c1bc [ObjectManager addUnvisbleObject:2](@0x41f4c,对 unvisbleObjects_(+288,L)按位或),不产生地图对象。
//     下发键 "8" → 跳表 0x242a66:[ObjectManager setUnvisbleObjects:[值 unsignedLongValue]](0x242abc,签名 v12@0:4L8);
//     -[NewGameManager endLoadMap] 0x243a42 isHaveUnvisbleObject:2 成立才 0x243a66 addBird;限购 -[NewSceneData
//     getLockType4Object:] 0x21e8ee 同一判据返回锁 6。removeAllObjects 0x46700 清零;该 ivar 的写入点只有 init / 按位或 /
//     setter / removeAllObjects(槽 0xb03394 全部引用),岛会话内只增不减。NewSceneData.specialFlagBits_ 回主村被
//     resetNewSceneDataExceptObjectData 0x21e060 清零,不能当源。
//   · 增强道具 20201-20204(propertyHV type 28,wilt_time 10800/86400 秒):0x25c42a [ObjectManager addUnvisbleSpeedUpObject:]
//     (@0x41f60)写 speedUpObjects_(+284):键 [NSNumber numberWithInt:物品号] → 值 [NSNumber numberWithInt:wilt_time]。
//     -[CommonEffectController innerupdateMultipleObject:]@0x322a88 每秒(0x3229ec 间隔 1.0)把值减 1(间隔 >4s 再补扣
//     流逝秒数),≤0 移除 —— 值就是剩余秒。下发键 "21" → 跳表 0x242e5e:[[WrapperManager sharedManager] currentGameMode]==1
//     门(0x242e8c)过了才逐条回填 speedUpObjects,再 0x24300c setMultipleBegintime:getCurrentTime + 0x243024
//     startMultipleObjects。removeAllObjects 0x46790 清空;全二进制没有 removeUnvisbleSpeedUpObject: 的调用点,只会到期移除。
//     NewSceneData.multiToolsDic_ 离线恒空,不能当源。
//   原版服务器按真实时间让加速卡过期,所以侧档另存落盘时刻 savedAt,读档时把「离岛期间流逝的秒数」从剩余秒里扣掉。

/// [2026-09-24 第四轮 K9] 侧档文件名(坏档保护位 ISLAND_FILE_STORAGE,规则同其它岛档)。
const ISLAND_STORAGE_FILE: &str = "island_storage.dat";
/// [2026-09-24 第四轮 K9] 本次进岛 island_storage_inject 是否已跑完(已读过盘上侧档、把键交给了 mapData)。
/// 没跑完就不落盘:那时 ObjectManager 活表里不是本岛会话回填出来的值,写下去会把盘上的仓库冲掉。
static ISLAND_STORAGE_ARMED: AtomicBool = AtomicBool::new(false);
thread_local! {
    /// [2026-09-24 第四轮 K9] 读档注入 mapData["11"] 的仓库键串。只用于本次进岛【首次落盘】时核对一次「原版回填了几种」
    /// 并打日志,用完即清,【绝不】把活表里缺的键补回去:取出到 0 件时原版 0x269846 removeObjectForKey: 直接删键,
    /// 「活表缺这个键」多半是玩家把它取光放回了地图,补回去就是凭空复制一份(可无限刷高价建筑)。键 11 的回填分支
    /// 0x242ac4 没有 gameMode 之类的门,只逐条校验 getObjectDataWithId:,活表就是唯一可信来源。
    static ISLAND_STORAGE_INJ_GOODS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// [2026-09-24 第四轮 K9] 上一次落盘内容摘要:变化时 log!,不变时 log_dbg!(节拍每 1.5s 可能落一次,防刷屏)。
    static ISLAND_STORAGE_LAST_SUMMARY: RefCell<String> = const { RefCell::new(String::new()) };
    /// [2026-09-24 第四轮 K9 I3-04] 读档注入 mapData["21"] 的增强道具:(注入时刻 now_cf, [(物品号, 注入时剩余秒)])。
    /// 键 21 的回填有 currentGameMode==1 门(0x242e8c),门没过活表就是空的。落盘时活表里没有、按真实时间推算
    /// 也还没到期的条目,按推算剩余秒原样带过去(保留旧值、不被空活表覆盖);活表里已有的说明回填成功,从这里删掉。
    static ISLAND_STORAGE_INJ_SPEED: RefCell<(f64, Vec<(i32, i32)>)> = const { RefCell::new((0.0, Vec::new())) };
}
/// [2026-09-24 第四轮 K9 I3-04] 读档注入 mapData["8"] 的飞鸟等标志位。落盘时与活表按位或(该 ivar 岛会话内只增不减,
/// 或上去只会补上万一没回填的位,不会复活玩家去掉的东西)。
static ISLAND_STORAGE_INJ_UNV: AtomicU32 = AtomicU32::new(0);
/// [2026-09-24 第四轮 K9 I3-04] 增强道具「回填没生效、保留旧值」这句 log! 每次进岛只打一次。
static ISLAND_STORAGE_SPEED_WARNED: AtomicBool = AtomicBool::new(false);
/// [2026-09-24 第四轮 K9 I3-04] 推算剩余秒低于这个数就当作已到期(innerupdateMultipleObject: 每秒一跳,
/// 留几秒余量吸收节拍抖动,免得把刚在游戏里正常到期的卡又带回去)。
const ISLAND_STORAGE_SPEED_MARGIN: f64 = 5.0;

/// [2026-09-24 第四轮 K9] obj 是否 isKindOfClass: <cls_name>(obj 为 nil 或类不存在返回 false)。读档校验用。
fn island_storage_is_kind(env: &mut Environment, obj: id, cls_name: &str) -> bool {
    if obj == nil {
        return false;
    }
    let cls = env.objc.get_known_class(cls_name, &mut env.mem);
    if cls == nil {
        return false;
    }
    let s = island_sel(env, "isKindOfClass:");
    msg_send(env, (obj, s, cls))
}

/// [2026-09-24 第四轮 K9] 从 mapData 移除本包读档时注入的非数组键(removeObjectForKey: 对不存在的键是空操作)。
/// 目的:不让 save_island_map 把它们写进 island_map.dat,也不让本文件按「键 → 数组」遍历 mapData 的辅助函数
/// (island_all_objects / island_find_by_seqid 等)长时间碰到非数组值。
fn island_storage_strip_keys(env: &mut Environment, md: id) {
    if md == nil {
        return;
    }
    let rm = island_sel(env, "removeObjectForKey:");
    for key in ["8", "11", "21"] {
        let k = crate::frameworks::foundation::ns_string::get_static_str(env, key);
        let _: () = msg_send(env, (md, rm, k));
    }
}

/// [2026-09-24 第四轮 K9 I3-01/I2-1] 进岛读档(island_after_layout_ready 的 K9 槽位调用):
/// 读 island_storage.dat → goods 非空就把它的可变拷贝放进 [NewSceneData mapData]["11"]。
/// 时序:此刻 mapData 刚 setMapData:,晚于它的是 LoadingHoliday case3 的 removeAllObjects(0x252f9e),再之后才是
/// loadNewScene(0x240efa)→ -[NewGameManager loadMapFromData:forNPC:] 逐键调 loadMapObjects: 消费 —— 刚好不会被清掉。
/// 键必须是 NSString(与 addGoodsNumber:andCount: 的 "%d" 键同型,否则之后加减件数对不上号)、值必须是 NSNumber
/// (取出时 [值 intValue]);不符的条目丢弃。无档/坏档(已隔离或禁止覆盖)按空仓库处理。在线模式不生效。
/// [2026-09-24 第四轮 K9 I3-04] 同时:unvisble≠0 → mapData["8"]=NSNumber(u32)(原版读 unsignedLongValue);
/// speedUp 每项剩余秒减去 (now_cf − savedAt),不足 1 秒的丢弃,非空 → mapData["21"](键按原版 numberWithInt:物品号重建)。
fn island_storage_inject(env: &mut Environment) {
    ISLAND_STORAGE_ARMED.store(false, O);
    ISLAND_STORAGE_INJ_GOODS.with(|c| c.borrow_mut().clear());
    ISLAND_STORAGE_LAST_SUMMARY.with(|c| c.borrow_mut().clear());
    ISLAND_STORAGE_INJ_UNV.store(0, O);
    ISLAND_STORAGE_INJ_SPEED.with(|c| *c.borrow_mut() = (0.0, Vec::new()));
    ISLAND_STORAGE_SPEED_WARNED.store(false, O);
    if env.options.network_access {
        return;
    }
    let md = island_mapdata(env);
    if md == nil {
        return;
    }
    // 防御:mapData 是本次进岛新建/新读的,正常不会带这些键;万一旧档里混进来了,先清掉再按侧档重放。
    island_storage_strip_keys(env, md);
    let root = island_sidecar_load(env, ISLAND_STORAGE_FILE, ISLAND_FILE_STORAGE);
    if root == nil {
        // 无档 = 从没存过;坏档 = island_sidecar_load 已改名隔离(隔离失败则保护位保持置位,落盘会被拦下)。
        ISLAND_STORAGE_ARMED.store(true, O);
        return;
    }
    if !island_storage_is_kind(env, root, "NSDictionary") {
        log!("[MOLECHEAT] island: ⚠️ island_storage.dat 根对象不是字典 → 按无档处理(下次落盘会用当前内容覆盖)");
        ISLAND_STORAGE_ARMED.store(true, O);
        return;
    }
    let ofk = island_sel(env, "objectForKey:");
    let sfk = island_sel(env, "setObject:forKey:");
    let ak = island_sel(env, "allKeys");
    let cnt = island_sel(env, "count");
    let oai = island_sel(env, "objectAtIndex:");
    let iv = island_sel(env, "intValue");
    // ① 仓库 → mapData["11"]
    let mut goods_total: i64 = 0;
    let mut goods_snap: Vec<String> = Vec::new();
    let gk = crate::frameworks::foundation::ns_string::get_static_str(env, "goods");
    let goods: id = msg_send(env, (root, ofk, gk));
    if island_storage_is_kind(env, goods, "NSDictionary") {
        let out = island_alloc_init(env, "NSMutableDictionary");
        if out != nil {
            let keys: id = msg_send(env, (goods, ak));
            let n: crate::mem::GuestUSize = if keys != nil { msg_send(env, (keys, cnt)) } else { 0 };
            for i in 0..n {
                let k: id = msg_send(env, (keys, oai, i));
                let v: id = msg_send(env, (goods, ofk, k));
                if !island_storage_is_kind(env, k, "NSString") || !island_storage_is_kind(env, v, "NSNumber") {
                    continue;
                }
                let ks = crate::frameworks::foundation::ns_string::to_rust_string(env, k).into_owned();
                let oid_ok = ks.parse::<i32>().map_or(false, |oid| oid > 0);
                let c: i32 = msg_send(env, (v, iv));
                // 件数 ≤0 的丢弃:原版取到 0 件就删键(0x269846),活表里本不会有 0 件条目,放回去只会在仓库列表里显示空格。
                if !oid_ok || c <= 0 {
                    continue;
                }
                // 键值原样放回(v 归 goods 字典所有,setObject:forKey: 自己 retain,这里不 release)。
                let _: () = msg_send(env, (out, sfk, v, k));
                goods_total += c as i64;
                goods_snap.push(ks);
            }
            if !goods_snap.is_empty() {
                let k11 = crate::frameworks::foundation::ns_string::get_static_str(env, "11");
                let _: () = msg_send(env, (md, sfk, out, k11));
            }
            release(env, out); // alloc/init 的 +1:已被 mapData retain(或没放进去,直接释放)
        }
    }
    let goods_kinds = goods_snap.len();
    ISLAND_STORAGE_INJ_GOODS.with(|c| *c.borrow_mut() = goods_snap);
    let num_cls = env.objc.get_known_class("NSNumber", &mut env.mem);
    // ② 飞鸟等标志位 → mapData["8"](原版 0x242aa8 取 unsignedLongValue,armv7 上 unsigned long 即 u32)
    let uk = crate::frameworks::foundation::ns_string::get_static_str(env, "unvisble");
    let unv_num: id = msg_send(env, (root, ofk, uk));
    let mut unv: u32 = 0;
    if island_storage_is_kind(env, unv_num, "NSNumber") {
        let uiv = island_sel(env, "unsignedIntValue");
        unv = msg_send(env, (unv_num, uiv));
    }
    if unv != 0 && num_cls != nil {
        let nwu = island_sel(env, "numberWithUnsignedInt:");
        let num: id = msg_send(env, (num_cls, nwu, unv));
        let k8 = crate::frameworks::foundation::ns_string::get_static_str(env, "8");
        let _: () = msg_send(env, (md, sfk, num, k8));
        ISLAND_STORAGE_INJ_UNV.store(unv, O);
    }
    // ③ 增强道具 → mapData["21"]:剩余秒扣掉离岛期间真实流逝的时间
    let now = now_cf_secs();
    let sak = crate::frameworks::foundation::ns_string::get_static_str(env, "savedAt");
    let saved_at: f64 = {
        let sa: id = msg_send(env, (root, ofk, sak));
        if island_storage_is_kind(env, sa, "NSNumber") {
            let dv = island_sel(env, "doubleValue");
            msg_send(env, (sa, dv))
        } else {
            0.0
        }
    };
    // savedAt 缺失/非正/比现在还晚(时钟回拨)→ 不扣,宁可少扣也不把卡误判过期。
    let elapsed = if saved_at > 0.0 && now > saved_at { now - saved_at } else { 0.0 };
    let mut speed_snap: Vec<(i32, i32)> = Vec::new();
    let mut speed_expired = 0;
    let spk = crate::frameworks::foundation::ns_string::get_static_str(env, "speedUp");
    let speed: id = msg_send(env, (root, ofk, spk));
    if island_storage_is_kind(env, speed, "NSDictionary") && num_cls != nil {
        let out = island_alloc_init(env, "NSMutableDictionary");
        if out != nil {
            let nwi = island_sel(env, "numberWithInt:");
            let keys: id = msg_send(env, (speed, ak));
            let n: crate::mem::GuestUSize = if keys != nil { msg_send(env, (keys, cnt)) } else { 0 };
            for i in 0..n {
                let k: id = msg_send(env, (keys, oai, i));
                let v: id = msg_send(env, (speed, ofk, k));
                if !island_storage_is_kind(env, k, "NSNumber") || !island_storage_is_kind(env, v, "NSNumber") {
                    continue;
                }
                let oid: i32 = msg_send(env, (k, iv));
                let rem: i32 = msg_send(env, (v, iv));
                if oid <= 0 || rem <= 0 {
                    continue;
                }
                let left = rem as f64 - elapsed;
                if left < 1.0 {
                    speed_expired += 1;
                    continue;
                }
                let left = left.floor() as i32; // left ≤ rem ≤ i32::MAX,不会溢出
                let kn: id = msg_send(env, (num_cls, nwi, oid));
                let vn: id = msg_send(env, (num_cls, nwi, left));
                let _: () = msg_send(env, (out, sfk, vn, kn));
                speed_snap.push((oid, left));
            }
            if !speed_snap.is_empty() {
                let k21 = crate::frameworks::foundation::ns_string::get_static_str(env, "21");
                let _: () = msg_send(env, (md, sfk, out, k21));
            }
            release(env, out); // alloc/init 的 +1:已被 mapData retain(或没放进去,直接释放)
        }
    }
    let speed_n = speed_snap.len();
    ISLAND_STORAGE_INJ_SPEED.with(|c| *c.borrow_mut() = (now, speed_snap));
    ISLAND_STORAGE_ARMED.store(true, O);
    log!(
        "[MOLECHEAT] island: 读回 island_storage.dat → 仓库 {} 种 {} 件(键 11)/ 飞鸟等标志 0x{:x}(键 8)/ 增强道具 {} 张(键 21,离岛流逝 {:.0} 秒,到期丢弃 {} 张),交给原版 loadMapObjects 回填",
        goods_kinds,
        goods_total,
        unv,
        speed_n,
        elapsed,
        speed_expired
    );
}

/// [2026-09-24 第四轮 K9 I3-01/I2-1] 落盘(island_flush_prepare 的 K9 槽位调用;此刻 unloadMap 未跑、活表满载):
/// 先把读档时注入 mapData 的键移除(此时 ON_ISLAND 已由 loadNewScene:10 置位,而原版在同一次 loadNewScene 里同步消费了
/// 这些键,见 0x240efa → 0x245e96),再读 [[ObjectManager sharedManager] goodsInStorage] 做可变拷贝原样写 island_storage.dat
/// (活表是唯一来源,不拿读档快照补键,原因见 ISLAND_STORAGE_INJ_GOODS)。只在「在岛上 + 本次进岛已读过侧档」时落盘;
/// 在线模式不生效。
/// [2026-09-24 第四轮 K9 I3-04] 另存 unvisble = [om unvisbleObjects] | 读档注入值、speedUp = [om speedUpObjects] 的拷贝
/// (补上键 21 回填没生效、按真实时间又还没到期的读档条目)、savedAt = now_cf_secs()。
fn island_storage_flush(env: &mut Environment) {
    if env.options.network_access || !ON_ISLAND.load(O) || !ISLAND_STORAGE_ARMED.load(O) {
        return;
    }
    let md = island_mapdata(env);
    island_storage_strip_keys(env, md);
    let om_cls = env.objc.get_known_class("ObjectManager", &mut env.mem);
    if om_cls == nil {
        return;
    }
    let sm = island_sel(env, "sharedManager");
    let om: id = msg_send(env, (om_cls, sm));
    if om == nil {
        return;
    }
    let root = island_alloc_init(env, "NSMutableDictionary");
    if root == nil {
        return;
    }
    let ofk = island_sel(env, "objectForKey:");
    let sfk = island_sel(env, "setObject:forKey:");
    let mc = island_sel(env, "mutableCopy");
    let ak = island_sel(env, "allKeys");
    let cnt = island_sel(env, "count");
    let oai = island_sel(env, "objectAtIndex:");
    let iv = island_sel(env, "intValue");
    let num_cls = env.objc.get_known_class("NSNumber", &mut env.mem);
    let nwi = island_sel(env, "numberWithInt:");
    // ① 仓库:活表的可变拷贝(+1)
    let gis = island_sel(env, "goodsInStorage");
    let live_goods: id = msg_send(env, (om, gis));
    let goods: id = if live_goods != nil {
        msg_send(env, (live_goods, mc))
    } else {
        island_alloc_init(env, "NSMutableDictionary")
    };
    if goods == nil {
        release(env, root); // 拷贝失败就整次不写,绝不写出缺仓库的档
        return;
    }
    let mut goods_kinds = 0;
    let mut goods_total: i64 = 0;
    if goods != nil {
        // 本次进岛首次落盘:核对读档注入的键有几种在活表里,只打日志、不改数据(取走即清,之后的落盘不再核对)。
        let snap = ISLAND_STORAGE_INJ_GOODS.with(|c| std::mem::take(&mut *c.borrow_mut()));
        if !snap.is_empty() {
            let mut hit = 0usize;
            for ks in &snap {
                let k = crate::frameworks::foundation::ns_string::from_rust_string(env, ks.clone());
                let cur: id = msg_send(env, (goods, ofk, k));
                release(env, k); // from_rust_string 的 +1
                if cur != nil {
                    hit += 1;
                }
            }
            if hit < snap.len() {
                log!(
                    "[MOLECHEAT] island: 仓库回填核对(本次进岛首次落盘):读档注入 {} 种,活表里现有其中 {} 种 —— 缺的若不是玩家已取光放回地图,就是原版 loadMapObjects 键 11 没回填(0x242ac4,请查)",
                    snap.len(),
                    hit
                );
            } else {
                log_dbg!("[MOLECHEAT] island: 仓库回填核对:读档注入 {} 种全部在活表里", snap.len());
            }
        }
        let keys: id = msg_send(env, (goods, ak));
        let n: crate::mem::GuestUSize = if keys != nil { msg_send(env, (keys, cnt)) } else { 0 };
        for i in 0..n {
            let k: id = msg_send(env, (keys, oai, i));
            let v: id = msg_send(env, (goods, ofk, k));
            if v != nil {
                let c: i32 = msg_send(env, (v, iv));
                goods_total += c as i64;
            }
        }
        goods_kinds = n;
        let gk = crate::frameworks::foundation::ns_string::get_static_str(env, "goods");
        let _: () = msg_send(env, (root, sfk, goods, gk));
        release(env, goods); // mutableCopy / alloc-init 的 +1,已被 root retain
    }
    // ② [I3-04] 飞鸟等标志位:活表 unvisbleObjects(签名 L8@0:4 → u32)| 读档注入值
    let uo = island_sel(env, "unvisbleObjects");
    let live_unv: u32 = msg_send(env, (om, uo));
    let unv = live_unv | ISLAND_STORAGE_INJ_UNV.load(O);
    if num_cls != nil {
        let nwu = island_sel(env, "numberWithUnsignedInt:");
        let num: id = msg_send(env, (num_cls, nwu, unv));
        let uk = crate::frameworks::foundation::ns_string::get_static_str(env, "unvisble");
        let _: () = msg_send(env, (root, sfk, num, uk));
    }
    // ③ [I3-04] 增强道具:活表 speedUpObjects 的可变拷贝(+1),值 = 剩余秒;补上「回填没生效」的读档条目
    let now = now_cf_secs();
    let suo = island_sel(env, "speedUpObjects");
    let live_speed: id = msg_send(env, (om, suo));
    let speed: id = if live_speed != nil {
        msg_send(env, (live_speed, mc))
    } else {
        island_alloc_init(env, "NSMutableDictionary")
    };
    if speed == nil {
        release(env, root); // 同上:拷贝失败整次不写
        return;
    }
    let mut speed_n: crate::mem::GuestUSize = 0;
    let mut speed_carried = 0;
    if speed != nil {
        if num_cls != nil {
            let (inj_t, snap) = ISLAND_STORAGE_INJ_SPEED.with(|c| std::mem::take(&mut *c.borrow_mut()));
            let mut keep: Vec<(i32, i32)> = Vec::new();
            for (oid, rem) in snap {
                let kn: id = msg_send(env, (num_cls, nwi, oid));
                let cur: id = msg_send(env, (speed, ofk, kn));
                if cur != nil {
                    continue; // 原版已回填(之后到期由 innerupdateMultipleObject: 自己移除),不再跟踪
                }
                let left = rem as f64 - (now - inj_t).max(0.0);
                if left < ISLAND_STORAGE_SPEED_MARGIN {
                    continue; // 按真实时间也该到期了
                }
                let left = left.floor() as i32;
                let vn: id = msg_send(env, (num_cls, nwi, left));
                let _: () = msg_send(env, (speed, sfk, vn, kn));
                speed_carried += 1;
                keep.push((oid, rem));
            }
            ISLAND_STORAGE_INJ_SPEED.with(|c| *c.borrow_mut() = (inj_t, keep));
        }
        if speed_carried > 0 && !ISLAND_STORAGE_SPEED_WARNED.swap(true, O) {
            log!(
                "[MOLECHEAT] island: ⚠️ 读档注入的增强道具有 {} 张没回填进活表(键 21 的 currentGameMode==1 门 0x242e8c 没过?)→ 保留旧值按真实时间续算,不用空活表覆盖",
                speed_carried
            );
        }
        speed_n = msg_send(env, (speed, cnt));
        let spk = crate::frameworks::foundation::ns_string::get_static_str(env, "speedUp");
        let _: () = msg_send(env, (root, sfk, speed, spk));
        release(env, speed); // mutableCopy / alloc-init 的 +1,已被 root retain
    }
    if num_cls != nil {
        let nwd = island_sel(env, "numberWithDouble:");
        let num: id = msg_send(env, (num_cls, nwd, now));
        let sak = crate::frameworks::foundation::ns_string::get_static_str(env, "savedAt");
        let _: () = msg_send(env, (root, sfk, num, sak));
    }
    let saved = island_sidecar_save(env, ISLAND_STORAGE_FILE, ISLAND_FILE_STORAGE, root);
    release(env, root);
    let Some(saved) = saved else { return };
    let mut summary = format!("仓库 {} 种 {} 件", goods_kinds, goods_total);
    // 剩余秒每秒都在变,摘要只记张数,免得每次落盘都算「变化」刷 log!。
    summary.push_str(&format!(" / 飞鸟等标志 0x{:x} / 增强道具 {} 张", unv, speed_n));
    let changed = ISLAND_STORAGE_LAST_SUMMARY.with(|c| {
        let mut last = c.borrow_mut();
        if *last == summary {
            false
        } else {
            *last = summary.clone();
            true
        }
    });
    if changed {
        log!("[MOLECHEAT] island: {}:{}", saved, summary);
    } else {
        log_dbg!("[MOLECHEAT] island: {}:{}", saved, summary);
    }
}

/// [2026-09-24 第四轮 K9 I3-04] 岛档计时快进(island_ff_extras 的 K9 槽位调用;K4 的 island_ff_offline 只在主村、离线、
/// 不在岛会话时调用):把 island_storage.dat 的 savedAt 往前拨 secs 秒,下次进岛读档时增强道具剩余秒就多扣 secs,
/// 等价于这段时间已经流逝(到期的由 island_storage_inject 丢弃,原版进岛后 HUD 加速图标随之消失)。
/// 仓库与飞鸟没有时间字段,不动。savedAt 缺失时按「现在」起拨。无档/坏档/无增强道具时什么都不做。
fn island_storage_ff(env: &mut Environment, secs: f64) {
    if env.options.network_access || island_session_active() || !(secs > 0.0) {
        return;
    }
    let root = island_sidecar_load(env, ISLAND_STORAGE_FILE, ISLAND_FILE_STORAGE);
    if !island_storage_is_kind(env, root, "NSDictionary") {
        return;
    }
    let ofk = island_sel(env, "objectForKey:");
    let cnt = island_sel(env, "count");
    let spk = crate::frameworks::foundation::ns_string::get_static_str(env, "speedUp");
    let speed: id = msg_send(env, (root, ofk, spk));
    let n: crate::mem::GuestUSize = if island_storage_is_kind(env, speed, "NSDictionary") {
        msg_send(env, (speed, cnt))
    } else {
        0
    };
    if n == 0 {
        log_dbg!("[MOLECHEAT] island: 计时快进 island_storage.dat 没有增强道具,跳过");
        return;
    }
    let num_cls = env.objc.get_known_class("NSNumber", &mut env.mem);
    if num_cls == nil {
        return;
    }
    let sak = crate::frameworks::foundation::ns_string::get_static_str(env, "savedAt");
    let sa: id = msg_send(env, (root, ofk, sak));
    let saved_at: f64 = if island_storage_is_kind(env, sa, "NSNumber") {
        let dv = island_sel(env, "doubleValue");
        msg_send(env, (sa, dv))
    } else {
        0.0
    };
    let base = if saved_at > 0.0 { saved_at } else { now_cf_secs() };
    let mc = island_sel(env, "mutableCopy");
    let m: id = msg_send(env, (root, mc)); // +1
    if m == nil {
        return;
    }
    let nwd = island_sel(env, "numberWithDouble:");
    let num: id = msg_send(env, (num_cls, nwd, base - secs));
    let sfk = island_sel(env, "setObject:forKey:");
    let _: () = msg_send(env, (m, sfk, num, sak));
    let r = island_sidecar_save(env, ISLAND_STORAGE_FILE, ISLAND_FILE_STORAGE, m);
    release(env, m);
    log!(
        "[MOLECHEAT] island: 计时快进 island_storage.dat 增强道具 {} 张,savedAt 前拨 {:.0} 秒 → {}",
        n,
        secs,
        r.unwrap_or_else(|| "未写入(坏档保护中或归档失败)".to_string())
    );
}

/// [扫描修 2026-09-15] F10-6 返回本次合并的新放置对象个数(由 island_flush 汇总进一行日志);F10-7 动态键串用完即释放。
/// [2026-09-24 第四轮 K3 N-D6-1] 只改算法、不改语义:以前每次落盘对【每个】活对象都先调
///   +[NewGameManager saveTMMapDataFromObject:](0x243d8c,普通 Object 要过约 13 次 isKindOfClass: 再 alloc/init/十来个 set/autorelease),
///   再在同键数组里逐个 objectAtIndex:+objectSequenceId 线性去重;地块全落进 mapData["1"](-[NewScenePorter finishBuild:] 0x26deb6
///   对 type 4 地表装饰建 Object type:1),铺几百格后每 1.5 秒一次 O(N²) 客户端 getter,关键操作即时落盘后更频繁。
///   现在:开头遍历一次 mapData.allValues,把已有的 objectSequenceId(TMMapDataBase 0xcc779,L8@0:4)收进 HashSet;活对象先发
///   -[Object objSequenceId](0x41539,L8@0:4)——快照函数各分支都是原样抄这个值(0x243f06/0x24411e/…/0x2453d0 → setObjectSequenceId:),
///   所以跟以前"快照 seq 为 0 就跳过/已在表就跳过"逐一等价;只有新对象才造快照、定键、入数组,并把 seq 补回集合。
///   去重从"按键"变成"全表":seqId 在整张 mapData 里本来就唯一(island_find_by_seqid / writeback 都依赖这一点)。
///   mapData 的值只处理数组(宿主侧 object_has_method 判 objectAtIndex:,零客户端消息),跳过其它包注入的字典/数字值。
fn merge_new_island_objects_into_mapdata(env: &mut Environment) -> i32 {
    let om_cls = env.objc.get_known_class("ObjectManager", &mut env.mem);
    if om_cls == nil {
        return 0;
    }
    let sm = env
        .objc
        .register_host_selector("sharedManager".to_string(), &mut env.mem);
    let om: id = msg_send(env, (om_cls, sm));
    if om == nil {
        return 0;
    }
    let objs_s = env
        .objc
        .register_host_selector("objects".to_string(), &mut env.mem);
    let objs: id = msg_send(env, (om, objs_s));
    if objs == nil {
        return 0;
    }
    let av_s = env
        .objc
        .register_host_selector("allValues".to_string(), &mut env.mem);
    let all: id = msg_send(env, (objs, av_s));
    if all == nil {
        return 0;
    }
    let cnt_s = env
        .objc
        .register_host_selector("count".to_string(), &mut env.mem);
    let n: crate::mem::GuestUSize = msg_send(env, (all, cnt_s));
    if n == 0 {
        return 0;
    }
    let nsd_cls = env.objc.get_known_class("NewSceneData", &mut env.mem);
    if nsd_cls == nil {
        return 0;
    }
    let sh = env
        .objc
        .register_host_selector("sharedInstance".to_string(), &mut env.mem);
    let nsd: id = msg_send(env, (nsd_cls, sh));
    if nsd == nil {
        return 0;
    }
    let md_s = env
        .objc
        .register_host_selector("mapData".to_string(), &mut env.mem);
    let md: id = msg_send(env, (nsd, md_s));
    if md == nil {
        return 0;
    }
    let ngm_cls = env.objc.get_known_class("NewGameManager", &mut env.mem);
    if ngm_cls == nil {
        return 0;
    }
    let save_snap = env
        .objc
        .register_host_selector("saveTMMapDataFromObject:".to_string(), &mut env.mem);
    let type_s = env
        .objc
        .register_host_selector("type".to_string(), &mut env.mem);
    let seq_s = env
        .objc
        .register_host_selector("objectSequenceId".to_string(), &mut env.mem);
    let oai = env
        .objc
        .register_host_selector("objectAtIndex:".to_string(), &mut env.mem);
    let ofk = env
        .objc
        .register_host_selector("objectForKey:".to_string(), &mut env.mem);
    let sfk = env
        .objc
        .register_host_selector("setObject:forKey:".to_string(), &mut env.mem);
    let add_s = env
        .objc
        .register_host_selector("addObject:".to_string(), &mut env.mem);
    // [2026-09-24 第四轮 K3 N-D6-1] 活对象的 seq getter(-[Object objSequenceId],L8@0:4)。
    let obj_seq_s = island_sel(env, "objSequenceId");
    // ① 一次性收集 mapData 里已有的全部 seqId(读档对象、种子对象、上一拍已合并/回写的对象)。
    let mut known: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let md_vals: id = msg_send(env, (md, av_s));
    if md_vals != nil {
        let nv: crate::mem::GuestUSize = msg_send(env, (md_vals, cnt_s));
        for vi in 0..nv {
            let v: id = msg_send(env, (md_vals, oai, vi));
            // 只处理数组值;字典/数字等其它值(宿主侧判定,不发客户端消息)直接跳过。
            if v == nil || !env.objc.object_has_method(&env.mem, v, oai) {
                continue;
            }
            let an: crate::mem::GuestUSize = msg_send(env, (v, cnt_s));
            for j in 0..an {
                let old: id = msg_send(env, (v, oai, j));
                if old == nil || !env.objc.object_has_method(&env.mem, old, seq_s) {
                    continue;
                }
                let oseq: u32 = msg_send(env, (old, seq_s));
                if oseq != 0 {
                    known.insert(oseq);
                }
            }
        }
    }
    let mut merged = 0i32;
    for i in 0..n {
        let obj: id = msg_send(env, (all, oai, i));
        if obj == nil {
            continue;
        }
        // ② 先读活对象 seq(1 次 getter):未分配(0)或已在表里 → 跳过,不再造快照、不再定键。
        let seqid: u32 = msg_send(env, (obj, obj_seq_s));
        if seqid == 0 || known.contains(&seqid) {
            continue; // 未分配 seqId 无法去重/持久化;已在表 = 种子/读档/经营回写/上一拍已存
        }
        // 活对象 → TMMapData 快照(原版编码器,按 class/type 各写各字段;Firework 返 nil)。
        let snap: id = msg_send(env, (ngm_cls, save_snap, obj));
        if snap == nil {
            continue;
        }
        // key:精确6类(island_class_to_key)优先,否则活对象 type 字符串(=mapData key)。
        let key: String = match island_class_to_key(env, snap) {
            Some(k) => k.to_string(),
            None => {
                let t: i32 = msg_send(env, (obj, type_s));
                if t <= 0 {
                    continue;
                }
                t.to_string()
            }
        };
        let keystr = crate::frameworks::foundation::ns_string::from_rust_string(env, key);
        let mut arr: id = msg_send(env, (md, ofk, keystr));
        if arr == nil {
            arr = island_alloc_init(env, "NSMutableArray");
            if arr == nil {
                release(env, keystr); // [扫描修 2026-09-15] F10-7 提前 continue 也要平衡 +1
                continue;
            }
            let _: () = msg_send(env, (md, sfk, arr, keystr));
            // [2026-09-24 第四轮 K3 N-D6-1 / I2-4] alloc/init 得到的 +1 已被 mapData retain,这里平衡掉(以前每新建一个键漏一个数组)。
            //   arr 仍由 mapData 持有,下面 addObject: 照常可用。
            release(env, arr);
        }
        // [扫描修 2026-09-15] F10-7 键串本轮已用完(objectForKey: 只读;setObject:forKey: 会 copy 键)→ 释放 from_rust_string 的 +1。
        release(env, keystr);
        // 去重已在上面 ② 用全表 seq 集合做完(以前这里对同键数组逐个 objectAtIndex:+objectSequenceId 线性扫)。
        let _: () = msg_send(env, (arr, add_s, snap));
        known.insert(seqid);
        merged += 1;
    }
    if merged > 0 {
        // [扫描修 2026-09-15] F10-6 节拍每次落盘都会走到;个数已并入 island_flush 的汇总行,这里降为 log_dbg!。
        log_dbg!(
            "[MOLECHEAT] island: 退岛合并 {} 个新放置建筑进 mapData(持久化)",
            merged
        );
    }
    merged
}

/// [岛持久化·读档补发 seqId] `TMMapDataBase encodeWithCoder:` 只存 objectId/baseTile/isFlip(IDA 0xcc5d4),
/// **objectSequenceId 不在 NSCoding 键里** → 从 island_map.dat 读回来的每个对象 seqId 都是 0。
/// 而经营回写(writeback_island_object)与退岛合并(merge_new_island_objects_into_mapdata)都以
/// seqId 为键、且 `seqId==0 → 跳过`,于是**第二次进岛起,餐厅升级/公寓雇佣/出海状态全部不再落盘**
/// (2026-09-06 无头实测:雇佣 +1 后退岛,存档里 moleNumInWaitingQueue_ 仍为 0)。
/// 首进用默认岛时种子给的是 90001/90006/90007/90008(水果店/餐厅/公寓/船),这里对读档对象做同样的事:把所有 seqId==0 的对象
/// 从 max(90000, 已有最大) 起顺序补发。seqId 本就是会话内主键(原版由服务器 1062 下发、不入本地档),
/// 读档时重发与原版语义一致;之后 restore_seqid_cursor 会把游标抬到新最大值防新放置撞号。
fn assign_island_seqids(env: &mut Environment) {
    let nsd_cls = env.objc.get_known_class("NewSceneData", &mut env.mem);
    if nsd_cls == nil {
        return;
    }
    let sh = env
        .objc
        .register_host_selector("sharedInstance".to_string(), &mut env.mem);
    let nsd: id = msg_send(env, (nsd_cls, sh));
    if nsd == nil {
        return;
    }
    let md_s = env
        .objc
        .register_host_selector("mapData".to_string(), &mut env.mem);
    let md: id = msg_send(env, (nsd, md_s));
    if md == nil {
        return;
    }
    let av_s = env
        .objc
        .register_host_selector("allValues".to_string(), &mut env.mem);
    let vals: id = msg_send(env, (md, av_s));
    if vals == nil {
        return;
    }
    let cnt_s = env
        .objc
        .register_host_selector("count".to_string(), &mut env.mem);
    let oai = env
        .objc
        .register_host_selector("objectAtIndex:".to_string(), &mut env.mem);
    let seq_s = env
        .objc
        .register_host_selector("objectSequenceId".to_string(), &mut env.mem);
    let n: crate::mem::GuestUSize = msg_send(env, (vals, cnt_s));
    // 第一遍:已有最大 seqId(读档一般全 0;混合情况也不撞)
    let mut max_seq: i32 = 90000;
    let mut zero_objs: Vec<id> = Vec::new();
    for i in 0..n {
        let arr: id = msg_send(env, (vals, oai, i));
        if arr == nil {
            continue;
        }
        let an: crate::mem::GuestUSize = msg_send(env, (arr, cnt_s));
        for j in 0..an {
            let obj: id = msg_send(env, (arr, oai, j));
            if obj == nil {
                continue;
            }
            let seq: i32 = msg_send(env, (obj, seq_s));
            if seq > max_seq {
                max_seq = seq;
            } else if seq == 0 {
                zero_objs.push(obj);
            }
        }
    }
    if zero_objs.is_empty() {
        return;
    }
    let total = zero_objs.len();
    for obj in zero_objs {
        max_seq += 1;
        obj_set_int(env, obj, "setObjectSequenceId:", max_seq);
    }
    log!(
        "[MOLECHEAT] island: 读档对象补发 seqId ×{}(→{}),经营回写/退岛合并恢复有效",
        total,
        max_seq
    );
}

/// [P3-a 跨会话 seqId 防撞] 进岛(load 或默认注入)后,把 NewSceneCommand.currentMaxSequenceId_ 抬到
/// 当前 mapData 里所有对象 objectSequenceId 的最大值——否则新建筑 seqId 来自 getCurrentSequenceId
/// (currentMaxSequenceId_+1,跨会话重启归 0)→ 第二次进岛新放置 seqId 从 1 自增,会与上次持久的
/// 低号(或种子 90001+)无关但与【上一会话的新放置】撞号 → merge/writeback 去重误判覆盖。抬高游标后
/// 新建筑 seqId 永远 > 已存最大 = 全局单调唯一。NewSceneCommand 实例=[[NetworkManager sharedInstance]
/// commandController](getter 实证);currentMaxSequenceId_ ivar 偏移=32(实读 _OBJC_IVAR);★只抬高不调小
/// (max>cur 才写)=零副作用,全程 nil-guard。
fn restore_seqid_cursor(env: &mut Environment) {
    let nsd_cls = env.objc.get_known_class("NewSceneData", &mut env.mem);
    if nsd_cls == nil {
        return;
    }
    let sh = env
        .objc
        .register_host_selector("sharedInstance".to_string(), &mut env.mem);
    let nsd: id = msg_send(env, (nsd_cls, sh));
    if nsd == nil {
        return;
    }
    let md_s = env
        .objc
        .register_host_selector("mapData".to_string(), &mut env.mem);
    let md: id = msg_send(env, (nsd, md_s));
    if md == nil {
        return;
    }
    let av_s = env
        .objc
        .register_host_selector("allValues".to_string(), &mut env.mem);
    let vals: id = msg_send(env, (md, av_s));
    if vals == nil {
        return;
    }
    let cnt_s = env
        .objc
        .register_host_selector("count".to_string(), &mut env.mem);
    let oai = env
        .objc
        .register_host_selector("objectAtIndex:".to_string(), &mut env.mem);
    let seq_s = env
        .objc
        .register_host_selector("objectSequenceId".to_string(), &mut env.mem);
    let n: crate::mem::GuestUSize = msg_send(env, (vals, cnt_s));
    let mut max_seq: u32 = 0;
    for i in 0..n {
        let arr: id = msg_send(env, (vals, oai, i));
        if arr == nil {
            continue;
        }
        let an: crate::mem::GuestUSize = msg_send(env, (arr, cnt_s));
        for j in 0..an {
            let obj: id = msg_send(env, (arr, oai, j));
            if obj == nil {
                continue;
            }
            let seq: i32 = msg_send(env, (obj, seq_s));
            if seq > 0 && (seq as u32) > max_seq {
                max_seq = seq as u32;
            }
        }
    }
    if max_seq == 0 {
        return;
    }
    let nm_cls = env.objc.get_known_class("NetworkManager", &mut env.mem);
    if nm_cls == nil {
        return;
    }
    let nm: id = msg_send(env, (nm_cls, sh));
    if nm == nil {
        return;
    }
    let cc_s = env
        .objc
        .register_host_selector("commandController".to_string(), &mut env.mem);
    let cc: id = msg_send(env, (nm, cc_s));
    if cc == nil {
        return;
    }
    // 直写 currentMaxSequenceId_(ivar 偏移 32,u32);只在比当前大时抬高(单调,绝不调小)。
    let slot: crate::mem::MutPtr<u32> = crate::mem::Ptr::from_bits(cc.to_bits() + 32);
    let cur: u32 = env.mem.read(slot);
    if max_seq > cur {
        env.mem.write(slot, max_seq);
        log!(
            "[MOLECHEAT] island: seqId 游标恢复 currentMaxSequenceId_={}(防跨会话新放置撞号)",
            max_seq
        );
    }
}

fn build_default_island_mapdata(env: &mut Environment) -> bool {
    let nsd_cls = env.objc.get_known_class("NewSceneData", &mut env.mem);
    if nsd_cls == nil {
        return false;
    }
    let shared_s = env
        .objc
        .register_host_selector("sharedInstance".to_string(), &mut env.mem);
    let nsd: id = msg_send(env, (nsd_cls, shared_s));
    if nsd == nil {
        return false;
    }
    // [2026-09-24 第四轮 集成补漏] 每次进岛重新判定是否要替贝壳树侧档挡覆盖(默认岛分支里按需置位)。
    SHELLTREE_HOLD_FOR_DEFAULT.store(false, O);
    // [2026-09-25 第五轮遗留 HOLD] 「本会话保留/连带跳过」日志每次进岛各打一次。state2 补注入重跑本函数时还没到任何落盘,重复清零无副作用。
    ISLAND_HOLD_LOGGED.store(0, O);
    // [P5 地基] 先确保岛 userInfo 载体存在(NPC/任务/剧情/成就),持久化与默认两条路径都要。
    ensure_island_userinfo(env, nsd);
    start_island_tick(env);
    // [P5 内容持久化] 读回岛专属进度(任务/剧情/成就/扩地/建设值/NPC),覆盖到载体上。
    // [审查修 2026-09-13] D2 删掉读档前算的 userinfo_on_disk。根因:load 遇到坏档会先改名隔离,隔离成功后内存里已是
    //   init 默认进度,按"读档前磁盘上有档"判成老玩家就不补 newGame;首个节拍把默认进度写成新 island_userinfo.dat 后,
    //   以后每次进岛 had_userinfo 恒真,开场剧情永久不播。newGame 判据改为读档之后看 ISLAND_FILE_USERINFO 保护位(见下)。
    // [2026-09-24 第四轮 K1 I6-04/I4-3] 返回值不再用:newGame 判据改看读档后的 nextStoryId(见 load_island_map 之前那段)。
    load_island_userinfo(env);
    // [P3 商店空白治本] 建设庄园(NewStyleStoreMainLayer)读 NewSceneData.storeBuildingsArray_/
    //   storeDecorationsArray_、食材商店(ShopItemsLayer)读 5 个食材桶——这些桶 init 时全空,【只由
    //   LoadingHoliday case11 的 loadFileWithType:1 andSceneId:10 解 propertyHV.dat 本地填】(★岛的
    //   NewSceneData store 数组主村启动期根本没碰,只岛 case11 填)。离线状态机活锁可能到不了 case11 →
    //   桶空 → 商店空白。这里直接 host 侧补一发(幂等:objectsData_ 非空即跳过),绕过状态机时序强制
    //   本地填满 469 件建筑/装饰 + 食材桶。布局持久化与默认两条路径都要(catalog 与布局无关)。
    {
        let lf = env
            .objc
            .register_host_selector("loadFileWithType:andSceneId:".to_string(), &mut env.mem);
        let _: () = msg_send(env, (nsd, lf, 1i32, 10i32));
    }
    // ★[P3 商店空白真因·治本(2026-06-22 runtime 实测 storeBuildings[0]=0、curSceneId=10 坐实)]:
    //   loadFileWithType:andSceneId: 只在 objectsData_.count==0 时才加载 propertyHV 填 catalog(store
    //   数组)。但 resetNewSceneDataExceptObjectData(退岛/重置)清空 storeBuildingsArray/storeDecorations
    //   /食材桶却【保留 objectsData_】→ 再进岛时 loadFileWithType 的 guard 见 objectsData_ 非空即跳过
    //   propertyHV → store 数组恒空 → 建设庄园/食材店物品网格全空(curSceneId=10 没错、外层6桶都在,纯
    //   内层空,买不了)。修:查 storeBuildingsArray[0],若空则强制 loadPropertyWithType:andSceneId:
    //   (0x21e11c,无 guard,重跑 parseObjectData 重填空的 store 数组)。此时其余桶也被 reset 一并清空,
    //   重填一次不 dup(store 空 ⟺ 其余桶空,因 reset 一起清)。
    {
        let sba_s = env
            .objc
            .register_host_selector("storeBuildingsArray".to_string(), &mut env.mem);
        let sba: id = msg_send(env, (nsd, sba_s));
        let cnt_s = env
            .objc
            .register_host_selector("count".to_string(), &mut env.mem);
        let oai_s = env
            .objc
            .register_host_selector("objectAtIndex:".to_string(), &mut env.mem);
        let outer: u32 = if sba != nil {
            msg_send(env, (sba, cnt_s))
        } else {
            0
        };
        let inner0: u32 = if sba != nil && outer > 0 {
            let b: id = msg_send(env, (sba, oai_s, 0u32));
            if b != nil {
                msg_send(env, (b, cnt_s))
            } else {
                0
            }
        } else {
            0
        };
        if inner0 == 0 {
            let lp = env
                .objc
                .register_host_selector("loadPropertyWithType:andSceneId:".to_string(), &mut env.mem);
            let _: () = msg_send(env, (nsd, lp, 1i32, 10i32));
            log!("[MOLECHEAT] island: store 数组空(reset 清+objectsData_ guard 跳过)→ 强制 loadPropertyWithType 重填 catalog");
        }
    }
    // ★[P3 gameMode seed·补全原版 LoadingHoliday case4@0x252f38(workflow A 路实证)]:进岛后
    //   NewGameManager.gameMode 的"正常浏览态=1"靠原版 case4 `[NewGameManager setGameMode:
    //   [GameManager gameMode]]`(主村 GameManager.gameMode 在 startGame: 里=1)拷过来 seed;若没跑到
    //   case4 → gameMode 残留 init 的 -1 → 所有 gameMode==1 严判失效:
    //   ①布兰的家 RestaurantView(0x249769)/②公寓 ApartmentView(0x3263fc)面板入口【直读
    //   NewGameManager.gameMode==1】(curSceneId 路由对它们无效!)③食材店 ShopItemsLayer(0x24be80)
    //   读 currentGameMode==1(curSceneId=10 修复后已正确路由到 NewGameManager.gameMode)。这里在进岛
    //   数据就绪点等价补一发:读主村 GameManager.gameMode 透传(异常≤0 兜底 1=岛浏览态),一次性、
    //   非每帧(gameMode 有合法瞬态 9 临时/11 编辑放置/0 串门,绝不每帧钉死 1)。与现有 3 个 LR 门 hook
    //   叠加无害;runtime 验证 gameMode=1 已落实后,那 3 个零散 LR hook 可化简删除(A 路结论)。
    // [2026-09-24 第四轮 K1 I1-05 注释更正] 原注释称「离线进岛常没完整跑到 case4(case2/3 是硬网络门)」,不对:本函数由
    //   getAllObjectsListFromServerWithStartId: 臂在 updateLoading:(0x252c38)curStep 2 那档(跳表项 → 0x252da0)触发,
    //   原版 case4(curStep 4,跳表项 → 0x252eb0)在更晚一步照常执行,lastSceneId==1(0x252f36,从主村进岛恒成立)时于
    //   0x252f84 `[[NewGameManager sharedManager] setGameMode:[[GameManager sharedManager] gameMode]]` 再拷一次主村
    //   gameMode,会覆盖这里的 seed。那次拷贝由 K7 的 (NewGameManager, setGameMode:) LR==0x252f89 夹取臂兜底(非 1 夹成 1);
    //   这里的 seed 只在 case4 不跑(lastSceneId≠1)时起作用,保留作兜底。
    {
        let sm_sel = env
            .objc
            .register_host_selector("sharedManager".to_string(), &mut env.mem);
        let ngm_cls = env.objc.get_known_class("NewGameManager", &mut env.mem);
        let gm_cls = env.objc.get_known_class("GameManager", &mut env.mem);
        let ngm: id = msg_send(env, (ngm_cls, sm_sel));
        let gm: id = msg_send(env, (gm_cls, sm_sel));
        if ngm != nil && gm != nil {
            let gm_get = env
                .objc
                .register_host_selector("gameMode".to_string(), &mut env.mem);
            let gmode: i32 = msg_send(env, (gm, gm_get));
            // ★[审计修 2026-09-11] 一律 seed 1(岛浏览态)。原来 `gmode>0 → 原样透传` 会把主村的合法瞬态
            //   6(-[VillageMenuLayer updateUI]@0x608ea 置)/9(临时)/11(编辑放置)拷进岛:整个岛会话里任务判定
            //   (checkAction:object: 的 0/6 门)与布兰的家/公寓/食材店(==1 门)全部静默 bail,重进岛才恢复。
            //   原版 case4 有 `lastSceneId==1` 前置(0x252f36)天然免疫,一键进岛绕过了它。0=串门离线不存在。
            let seed = 1;
            let set_gm = env
                .objc
                .register_host_selector("setGameMode:".to_string(), &mut env.mem);
            let _: () = msg_send(env, (ngm, set_gm, seed));
            log!(
                "[MOLECHEAT] island: gameMode seed(补原版 case4)NewGameManager.gameMode={}(主村 GameManager={})",
                seed,
                gmode
            );
        }
    }
    // ★[审计修 2026-09-11] 开场剧情没播完的岛补"新岛"标志 newGame|=1。原版置位点是 -[NewSceneCommand parseMapDataWithPackageData:atIndex:]
    //   (0x22bd34 setNewGame: 旧值|1,条件:服务器下发的岛剧情进度 nextStoryId==0 且非串门);唯一消费者 -[NewGameManager checkActiveStoryQuest]
    //   (0x246710,endLoadMap 末尾调用)在 0x2467c8 见到 bit0 就 [[NewSceneStory sharedInstance] startFromScratch](0x32f30c = nextSection:1)
    //   播开场剧情并清位。离线 NewSceneUserInfoData init(0x323228)的 nextStoryId 默认是 1,永远满足不了原版 ==0 的条件;
    //   而不置位时 checkActiveStoryQuest 走 -[NewSceneStory activate](0x32f324),它在 0x32f438/0x32f440 要 [section triggerLevel]>=1,
    //   farmstoryHV 第 1 节没有 level 键 → 恒返回 NO,开场剧情永远不播。
    // [2026-09-24 第四轮 K1 I6-04/I4-3] 判据由「没读到 island_userinfo.dat」改为「读档后 nextStoryId<=1」,并从默认岛分支上移到
    //   这里,读档岛/默认岛两条路径共用。根因:原判据下首个节拍(约 1.5 秒)就把 island_userinfo.dat 写出去了,开场剧情(第 1 节 8 步)
    //   中途退出/关窗/崩溃后,下次进岛 had_userinfo 恒真、且 island_map.dat 已存在走读档岛分支早返回,newGame 再也不置 → 第 1 节永久丢失。
    //   nextStoryId 离线唯一写点是 -[NewSceneStory nextStep](0x32f5c4):0x32f5fc 判「当前步==stepCount」整节播完才在 0x32f748
    //   setNextStoryId:(curSection+1),所以「nextStoryId<=1」精确等价于「开场第 1 节还没播完」;与原版服务器判据 ==0 等价(离线默认值是 1)。
    //   播完的老档 nextStoryId>=2,绝不重播、不回退进度;剧情本身不发奖,重播第 1 节无副作用,播完 setNextStoryId:2 自动关掉条件。
    //   前置保留两条:① 主村 GameManager.gameMode ∉ {0,6}——这正是原版置位点自身的门:parseMapDataWithPackageData:atIndex:
    //   在 0x22bcd6-0x22bcfc 先判 [[WrapperManager sharedManager] currentGameMode] 不为 6(0x22bce0 beq)、不为 0(0x22bcfc cbz)才置位。
    //   [2026-09-25 第五轮遗留 MISC-1] 核实:解析 1073 时仍在 LoadingHoliday 中,startNewSceneFrom:toScene: 已在 0x24152a 把 curSceneId
    //   写成 2,-[WrapperManager currentGameMode]@0x261518 只在 curSceneId==10 时(0x26154a)读 NewGameManager,否则读主村 GameManager,
    //   所以原版这道门读到的就是主村 gameMode;本函数同样运行在 LoadingHoliday 期间,读主村 GameManager 逐位等价。消费端
    //   checkActiveStoryQuest 0x24674a/0x24675a 的同名门那时已在岛上(curSceneId=10),读的是 NewGameManager(seed 段/K7 夹取臂已定为 1),
    //   恒放行,不是这里要对的门。主村为 6 时这次不播、下次进岛再播,与联网一致;去掉这条反而会比联网多播一次,不改;
    //   ② ISLAND_FILE_USERINFO 保护位未置:坏档改名隔离失败、原坏档仍在原路径时(本会话落盘被阻塞,玩家修好文件还能恢复旧进度)
    //   内存里是 init 默认进度,nextStoryId=1 不可信,不补,免得给老玩家重播。
    //   反之坏档改名隔离成功(原档已挪到 .corrupt、位已清)时,内存与之后落盘的都是默认进度(任务链也从第 1 条重来),
    //   按新岛补播开场剧情,与 [审查修 2026-09-13] D2 的定案一致。以前读档岛分支早返回走不到这里,所以坏档注入 T6
    //   (只截断 island_userinfo.dat、布局档完好)从来看不到 newGame;现在会出现一次,属预期。
    //   nextStoryId 必须在 load_island_userinfo 之后读,读到的才是档里的值。置脏让首个节拍尽快写出 island_userinfo.dat。
    //   不动 activate 的等级门、不往 farmstoryHV 加 level:第 2-24 节同样没有 level,靠 -[NewSceneQuest postFinish] 调 nextSection: 推进。
    //   唯一残留窗口:第 1 节刚播完但 1.5 秒内退出会多播一次,可接受。
    if (ISLAND_LOAD_FAILED.load(O) & ISLAND_FILE_USERINFO) == 0 {
        let gm_cls = env.objc.get_known_class("GameManager", &mut env.mem);
        let sm_s = island_sel(env, "sharedManager");
        let gm: id = msg_send(env, (gm_cls, sm_s));
        let gmode: i32 = if gm != nil {
            let g = island_sel(env, "gameMode");
            msg_send(env, (gm, g))
        } else {
            -1
        };
        let ui_s = island_sel(env, "userInfoDataInNewScene");
        let ui: id = msg_send(env, (nsd, ui_s));
        // -[NewSceneUserInfoData nextStoryId]@0x323a44 属性 Ti(i32)。载体缺失时读不到进度,不补。
        let next_story: i32 = if ui != nil {
            let ns = island_sel(env, "nextStoryId");
            msg_send(env, (ui, ns))
        } else {
            i32::MAX
        };
        if gmode != 0 && gmode != 6 && next_story <= 1 {
            let ng = island_sel(env, "newGame");
            let cur: i32 = msg_send(env, (nsd, ng));
            let sng = island_sel(env, "setNewGame:");
            let _: () = msg_send(env, (nsd, sng, cur | 1));
            ISLAND_DIRTY.store(true, O);
            log!(
                "[MOLECHEAT] island: 开场剧情第 1 节未播完(nextStoryId={})→ newGame|=1,进岛将播开场剧情",
                next_story
            );
        }
    }
    // [P1 离线持久化] 先试读 island_map.dat;读到有效布局就用它、跳过默认岛注入(沙原碎片仍补)。
    if load_island_map(env) {
        assign_island_seqids(env); // [P2b/P3a 修] 读档对象没有 seqId(不在 NSCoding 键里)→ 补发,否则回写/合并全被 seqId==0 守卫跳过
        load_island_fragments(env); // [P4-b] 先恢复玩家买到的碎片
        // [扫描修 2026-09-15] F1-3/F5-10 纠错:补的是沙原碎片(31005/31007 原版是岛任务 81/83 奖励、商店不卖),不是火山。
        inject_sandgarden_fragments(env, nsd); // [2026-09-16] 再兜底沙原碎片:老档补齐 4 块,其余只补任务 81/83 已完成却缺的 31005/31007(去重)
        migrate_island_timestamps(env); // [审计修] unix 纪元残留 → CFAbsoluteTime
        load_island_ships(env); // [审计修] 船 shipState/待领奖品、咖啡馆 isNew(不在 NSCoding 里)
        fix_stuck_ships(env); // [审计修] 唯一会永久卡死的船状态组合兜底
        restore_seqid_cursor(env); // [P3-a] 抬 seqId 游标到已存最大,防新放置撞号
        island_after_layout_ready(env); // [2026-09-24 第四轮骨架] 布局就绪挂钩(读档岛)
        return true;
    }
    let dict = island_alloc_init(env, "NSMutableDictionary");
    if dict == nil {
        return false;
    }

    // 物件1 水果店 TMMapDataShop 30101 @(22,42) → key "28"。[2026-09-25 第五轮遗留 A] 按原版只放这一家(用户拍板「尊重原版默认岛商铺」)。
    //   原版 -[LoadingHoliday createDefaultMapData]@0x252508 只 alloc 一个 TMMapDataShop(0x25259c):0x2525b0 setObjectId:0x7595、
    //   0x2525d6 isFlip 0、0x2525e8/0x2525ec baseTile=(0x41b00000,0x42280000)=(22,42)、0x252610 beginTime 0.0(常量 0x2529f0 实读 8 字节全 0)、
    //   isShopping/isUpgrading/saleItemId/property 全 0、0x252640 currentLevel 4(=建成的 1 星店:-[NewSceneShop onQuickBuild:] 0x31e594
    //   建成即 4,进货门 getLockType4ShopItem:shop: 0x21ef5a 按 currentUpgradeLevel−3 算星级),装进键 "28"(0x2527f2 "%d" 格式化 0x1c)。
    //   该方法 5.5.0 没人调用(selref 0xaddd5c 只在 GameData 两处用),联网新岛布局由服务器 1062(0x426)回包下发;淘米服务器实际下发什么
    //   已无从核实,私服 island.rs default_island_objects 就是照本方法写的,不算独立证据。独立旁证是岛任务文案(zh-Hans farmquest_descriptionHV):
    //   任务 5/6 让玩家「去水果店」加速/售卖,任务 7「供不应求」开场白就是「岛上只有一家水果店忙不过来了」,21「雪糕店!」/32「快餐店!」/
    //   39「西点店!」都是「来开家/建一家」——默认只有水果店才对得上。
    //   雪糕/快餐/西点/烧烤店 30102-30105 由玩家在建设庄园买(propertyHV 不设 limit_count):getLockType4Object: 主村等级门 20/21/24/25
    //   (0x21ebd2)、空闲工人门(need_farmer_to_build=1,0x21ec74 锁 2;新岛 -[NewSceneUserInfoData init] 0x32328c curIdleWorkerCount=1)、
    //   摩尔豆门(0x21ecbe),烧烤店另要布兰的家 5 级(0x21e604-0x21e69e 锁 14)。以前白送这 4 家,这些门全被跳过,玩家一进岛就能经营
    //   四种食材店;成就 10「企业家」(拥有 3 种以上商铺)的条件也一开始就满足,首家新店建成(-[NewSceneShop onFinishHandler] 0x31f4c2
    //   checkConditions:0x80 → checkExistShopOK:)就发奖。
    //   岛上商铺类任务(7/21/23/32/34/39/45,req_own)与成就 8「新事业」都按购买/建造事件计数,预置店不会让它们白完成:
    //   -[NewSceneQuest checkAction:object:] 在动作 1(addNewObject2Map:gift: 0x25c35a 发)× questType 3 时 0x32aad0 curQuestResult+1;
    //   读图补判 checkWetherHasAlreadyFinishedQuestWithId:(0x328888-0x3288a8,只在 endLoadMap 0x243d18 调)与 accept(0x3290a0-0x3290ba)
    //   只数 limit_count==1 或 type 0x10/0x14 的对象,商铺 type 0x20 不计;成就 8 由 checkBuildShopOK:(0x335af8,0x335c44 写回 count+1)累计。
    //   所以 5 店默认下任务 21「来开家雪糕店」时图上早摆着一家,还得再买一家,与任务链逐家引导的设计相悖。
    //   食材店面板只按被点那家店的 shopId 取桶(ShopItemsLayer showWithTarget: 0x24bf46 → getShopItemsIds: 0x21e4a4,全二进制唯一调用点
    //   0x24bf62),单店时水果店照常 4 件货。当年「商店空格子」另有真因,都已另修、与店数无关:showWithTarget: 开头的 currentGameMode==1 门
    //   (本文件 LR 0x24bec3 臂与上面的 gameMode seed)、reset 清空食材桶(本函数前段 loadPropertyWithType 重填)、非脆弱 ivar 偏移写回。
    //   seqId:原版由 getPackageDataForAddObjectWithMapData:(0x22a16a getCurrentSequenceId → 0x22a184 setObjectSequenceId:)按游标现分配;
    //   离线没有服务器,仍用种子 90001,与餐厅 90006/公寓 90007/船 90008 同一套,中间空号无害(restore_seqid_cursor 只抬不降)。
    //   建设值:原版 0x25273e-0x25276e 对默认对象调 addBuildValueInNewScene:,但 30101/30002/30001 在 propertyHV 里没有 build_value,
    //   0x21f7da 小于 1 直接返回,这里不加,等价。
    //   只影响没有有效 island_map.dat 的岛(新号,或布局档坏档隔离后回退)。已有岛档走上面的读档分支;玩家已有的店是他的资产,不迁移、不删除。
    let shop = island_alloc_init(env, "TMMapDataShop");
    if shop != nil {
        obj_set_int(env, shop, "setObjectId:", 30101);
        // [P2b 持久化命门] 非0 seqId:升级/操作回写靠 objectSequenceId 匹配;种子建筑 seqId=0 会被回写的 seqId==0 守卫跳过=升级丢。
        obj_set_int(env, shop, "setObjectSequenceId:", 90001);
        island_set_point(env, shop, "setBaseTile:", 22.0, 42.0);
        obj_set_int(env, shop, "setIsFlip:", 0);
        island_set_double(env, shop, "setBeginTime:", 0.0);
        obj_set_int(env, shop, "setIsShopping:", 0);
        obj_set_int(env, shop, "setIsUpgrading:", 0);
        obj_set_int(env, shop, "setCurrentLevel:", 4);
        obj_set_int(env, shop, "setSaleItemId:", 0);
        obj_set_int(env, shop, "setProperty:", 0);
        island_put(env, dict, "28", shop);
        release(env, shop); // [2026-09-24 第四轮 K1 I2-4] 数组已 retain,交还 alloc 的 +1(同原版 0x2527ea)
    }
    // 物件2 餐厅 TMMapDataRestaurant 30002 @(11,39) → key "29"
    let rest = island_alloc_init(env, "TMMapDataRestaurant");
    if rest != nil {
        obj_set_int(env, rest, "setObjectId:", 30002);
        obj_set_int(env, rest, "setObjectSequenceId:", 90006); // [P2b] 非0 seqId,升级回写命门
        island_set_point(env, rest, "setBaseTile:", 11.0, 39.0);
        obj_set_int(env, rest, "setIsFlip:", 0);
        obj_set_int(env, rest, "setBeginUpgradeTime:", 0);
        // [2026-09-25 第五轮遗留 A] property 改回原版 0:原版 0x252898 ldr r1,[sp,#0x8](0x252676 存入的 setProperty:)、0x25289c r2=0,
        //   私服也是 0。以前写 1,是早期《默认岛数据提取.md》把 0x25288e 取 [sp,#0xc](0x25264c 存入的 setCurrentLevel:)r2=1 和
        //   setProperty:0 两个 setter 对调抄错;Bug B 改回了 currentLevel,property 漏改。TMMapDataRestaurant.property_(ivar 槽 0xb041ec)
        //   与 NewSceneRestaurant.property_(槽 0xb076cc)只被 init/编解码/getter/setter 与 initWithTile/initWithMapData(0x31b536 拷入)、
        //   saveTMMapDataFromObject:(0x243fe6 拷回)引用,没有玩法读者;改 0 只为忠于原版,老档保持 1 无害,不迁移。
        obj_set_int(env, rest, "setProperty:", 0);
        // ★Bug B(摩尔公寓雇用恒弹"升级布兰的家")治本:餐厅 level 决定 moleUpperLimit。
        // levelupHV.dat 餐厅 30002 最低 level=1(→上限16),【没有 level 0】→ 注入 0 时
        // getUpgradeDataWithId:30002 andLevel:0 查无行 → moleUpperLimit=0 → 公寓雇用门
        // `produce+work >= 0` 恒真 → 永远弹框。改 1(workflow 解密 levelupHV 实证)。
        obj_set_int(env, rest, "setCurrentLevel:", 1);
        obj_set_int(env, rest, "setConstructValue:", 0);
        obj_set_int(env, rest, "setIslandValue:", 0);
        island_put(env, dict, "29", rest);
        release(env, rest); // [2026-09-24 第四轮 K1 I2-4] 同上
    }
    // 物件3 公寓/训练屋 TMMapDataApartment 30001 @(15,26) → key "32"
    let apt = island_alloc_init(env, "TMMapDataApartment");
    if apt != nil {
        obj_set_int(env, apt, "setObjectId:", 30001);
        obj_set_int(env, apt, "setObjectSequenceId:", 90007); // [P2b] 非0 seqId,雇用回写命门
        island_set_point(env, apt, "setBaseTile:", 15.0, 26.0);
        obj_set_int(env, apt, "setIsFlip:", 0);
        obj_set_int(env, apt, "setMoleNumInWaitingQueue:", 0);
        obj_set_int(env, apt, "setLastMoleFinishTrainingTime:", 0);
        island_put(env, dict, "32", apt);
        release(env, apt); // [2026-09-24 第四轮 K1 I2-4] 同上
    }
    // [P4-a 航海] 默认岛注入 1 艘探险船 DiscoveryShip(objectId 34001,mapData key "39")。其余字段
    //   (isFixing/isSailing/searchMapId/onBoardMoleNum/beginFixTime/beginDiscoverTime)默认 0 = 原版
    //   "需修船"初态(玩家点船→修船→出海,原版正确流程)。在 mapData 里→随 island_map.dat 持久,出海
    //   状态(isSailing_/searchMapId_/beginDiscoverTime_)一并存。DiscoveryShipView 面板无 gameMode 门。
    let ship = island_alloc_init(env, "TMMapDataShip");
    if ship != nil {
        obj_set_int(env, ship, "setObjectId:", 34001);
        obj_set_int(env, ship, "setObjectSequenceId:", 90008); // 非0 seqId,出海状态回写命门
        island_set_point(env, ship, "setBaseTile:", 37.0, -30.0); // 原版 addDiscoveryShipOnMap 水域坐标
        island_put(env, dict, "39", ship);
        release(env, ship); // [2026-09-24 第四轮 K1 I2-4] 同上
    }

    let set_s = env
        .objc
        .register_host_selector("setMapData:".to_string(), &mut env.mem);
    let _: () = msg_send(env, (nsd, set_s, dict));
    // [2026-09-24 第四轮 K1 I2-4] -[NewSceneData setMapData:]@0x21f458 先 release 旧 ivar,再在 0x21f492 存参数的 mutableCopy
    //   (浅拷贝,每个值数组再 retain 一次),不接管参数这份 +1 → 交还。之后的碎片/seqId/挂钩都只经 [nsd mapData] 拿 ivar 里
    //   那份拷贝,不再引用 dict。以前(5 店时期)默认岛这 8 个 TMMapData*、4 个数组和 dict 全都多一个 +1 永不释放(现为 4 个 TMMapData*)。
    //   与原版 -[LoadingHoliday createDefaultMapData](0x252508)同一所有权模式:对象 addObject: 后 release(0x2527ea),
    //   数组 setValue:forKey: 后 release(0x252b54),dict 在 setMapData:(0x252b78)之后紧接着 release(0x252b80)。
    release(env, dict);

    // [2026-09-24 第四轮 K1 I4-03] 走到默认岛 = island_map.dat 不存在或无效(解档失败/空布局),若 island_ships.dat 还在原路径,
    //   本会话就不覆盖它。根因:船档描述的是 island_map.dat 里那批船/咖啡馆,只在读档岛分支 load_island_ships 读回;
    //   island_note_load_failure 对「文件不存在」只清位返回,走不到「布局隔离成功 → 船档一并隔离」那段,save_island_ships
    //   的 MAP 位门与 SHIPS 位门全放行,首个节拍就拿默认船(shipState=0、无礼物)覆盖玩家的船态/出海战利品/咖啡馆 isNew。
    //   做法:置 SHIPS 保留位(island_hold_file:落盘拦截同坏档、代价是本会话默认岛的船态不落盘;但船档本身完好,
    //   不弹坏档提示、不进提示名单——[2026-09-25 第五轮遗留 HOLD] 以前直接写坏档掩码,被 f1bcd59 的提示报成「损坏且无法隔离」)。
    //   · 不在这里补调 load_island_ships:默认船 searchMapId=0、onBoardMoleNum=0,把旧礼物回填上去会命中空奖励锁死(I4-06);
    //   · 不改名隔离船档:那是一份完好的档,改名只会让玩家更难恢复;island_save_blocked 有「原路径文件没了就解除保护」的自愈。
    //   坏档隔离成功时船档已随布局档改名(原路径不在)→ 这里不置位;船档随之改名失败时 SHIPS 保留位已置,再置一次无副作用;
    //   布局档本身隔离失败时 MAP 位已置(save_island_ships 先被 MAP 位门挡住),这里补 SHIPS 位只是多一道保险。
    //   保护只管本会话:本会话节拍照常把默认岛写进 island_map.dat(MAP 位没置);下次进岛(同进程重进或重启)走读档岛分支,
    //   load_island_ships 读档成功即 island_note_load_ok 清掉 SHIPS 位,并按 (kind, objectId, ord) 把旧船态/礼物回填到默认岛
    //   那艘 34001 上,礼物与 searchMapId/onBoardMoleNum 对不上的由 fix_stuck_ships 的礼物校验(I4-06)兜底。
    //   所以想原样恢复旧岛,要在离岛/退出之后、下次进岛之前把原布局档放回原名(覆盖本会话写出的默认岛档);
    //   在岛上时放回会被下一次节拍用默认岛覆盖。
    //   只在离线岛档路径上执行(在线模式 ENABLE_NEWSCENE_ISLAND 被强制关,不经过本函数)。
    {
        let sp = island_data_path(env, "island_ships.dat");
        if guest_file_exists(env, sp) {
            island_hold_file(ISLAND_FILE_SHIPS);
            log!("[MOLECHEAT] island: island_map.dat 缺失/无效,本会话不覆盖 island_ships.dat(保留原船档;要恢复旧岛请在离岛/退出后、下次进岛前把原布局档放回原名)");
        }
    }
    // [2026-09-24 第四轮 集成补漏] 贝壳树侧档(K11)同样描述 island_map.dat 里那棵树(键 40),同一规则:还在原路径就本会话不覆盖。
    //   [2026-09-25 第五轮遗留 HOLD] 布局档坏档改名隔离成功时它已随之改名(原路径不在)→ 这里不置标志;随之改名失败时文件还在,照旧置。
    //   只置标志,由 island_after_layout_ready → island_shelltree_load 置保留位(island_hold_file,见 SHELLTREE_HOLD_FOR_DEFAULT)。
    {
        let tp = island_data_path(env, SHELLTREE_FILE);
        if guest_file_exists(env, tp) {
            SHELLTREE_HOLD_FOR_DEFAULT.store(true, O);
        }
    }

    // ★Bug D(探险地图碎片)补偿:mapFragments 离线无回包→恒空→探险船凑不齐;原来无条件注入沙原 4 块 31005-31008。
    //   已抽成 inject_sandgarden_fragments,持久化路径也复用。
    //   [2026-09-16] A1-02+A2-02 已降级为兜底:真新岛档不送商店可买的 31006/31008,31005/31007 按任务 81/83 进度补,规则见该函数注释。
    // [扫描修 2026-09-15] F5-10 纠错:-[NewSceneData activatedAdventureMap] 判的是 12 槽 / 3 张图(0x222f12 cmp #0xb),
    //   不是"只判这 4 槽";这里只保证沙原一张图可探险,火山(31009-31012)仍靠商店购买 + 咖啡任务 16/17。
    //   [2026-09-24 第四轮 K10 I5-03/I5-2/I4-01] 火山:31009/31011 原版与离线都在岛建设商店买,31010/31012 原版与离线都来自
    //   咖啡任务 16/17(离线任务链已由 island_cafe_restore_and_offer 复活,领奖走原版 addNewObject2Map:gift: → addAdventureMapFragment:)。
    load_island_fragments(env); // [P4-b] 先恢复玩家买到的碎片(默认岛首进通常无,空过)
    inject_sandgarden_fragments(env, nsd); // [2026-09-16] 再兜底沙原碎片(真新岛档:31006/31008 走商店购买,31005/31007 按任务 81/83 进度补)
    restore_seqid_cursor(env); // [P3-a] 默认岛种子 seqId 90001/90006-90008,抬游标到 90008 防新放置撞号
    island_after_layout_ready(env); // [2026-09-24 第四轮骨架] 布局就绪挂钩(默认岛)

    log!("[MOLECHEAT] island: injected default mapData (shop 30101 / restaurant 30002 / apartment 30001 / ship 34001)");
    true
}

/// 调试菜单「进入黄金岛(一键)」入口准备:只开启 NewScene 岛功能。随后 mole_menu 调
/// `[村庄层 enterNewIslands]` 走游戏自然进岛链——开窗(enterNewIslands hook)、异步 SUCC
/// (gate#1)、注入 mapData(getAllObjects hook)、解 state1 活锁(updateLoading hook)
/// 全部由本模块 intercept 自动接管。不要直接调 startNewSceneFrom(会绕过前置、网络门 bail)。
pub fn island_arm_entry() {
    // [扫描修 2026-09-15] F11-10 在线模式下离线岛总闸由 intercept 强制关闭,这里置 true 下一条消息就会被复位,
    //   等于假动作;直接不置(在线进岛走私服 1062 原版路径,由 mole_menu 的在线分支处理)。
    if ONLINE_MODE.load(O) {
        return;
    }
    ENABLE_NEWSCENE_ISLAND.store(true, O);
}

/// 岛会话是否活跃(进岛窗口开着或已在岛上)。菜单据此判断 isChangeSceneButtonSelected 卡 1 能否安全复位。
pub fn island_session_active() -> bool {
    ISLAND_ENTER_WINDOW.load(O) > 0
        || ON_ISLAND.load(O)
        || ISLAND_LOADING.load(O)
        || ISLAND_EXITING.load(O)
}

/// [2026-10-04 第八轮 R8-A1] 已经稳稳在岛上:ON_ISLAND 且不在进岛窗口/加载/离岛过场中。只读原子,不发消息。
/// 给 mole_items 判断「岛上能不能照原版当场弹首充大礼包」用(过场期间不弹)。
pub fn island_settled() -> bool {
    ON_ISLAND.load(O)
        && ISLAND_ENTER_WINDOW.load(O) == 0
        && !ISLAND_LOADING.load(O)
        && !ISLAND_EXITING.load(O)
}

/// 本次进岛请求是否已走到 gate#1(=真 enterNewIslands 通过了前置门)。
pub fn island_gate1_hit() -> bool {
    ISLAND_GATE1_HIT.load(O)
}

/// [2026-09-24 第四轮 K7 I1-02] 本次进岛的 LoadingManager 单例指针:[LoadingManager enterLoadingWithDelegate:nextSceneId:10]
/// 前置臂里记下 r0。updateLoading: 臂据它读 baseLoading_,只给【当前】加载器强清暂停(见 island_loader_is_current)。
static ISLAND_LOADING_MGR: AtomicU32 = AtomicU32::new(0);
/// [2026-09-24 第四轮 K7] 进岛加载期的「每次进岛只打一次」日志位(enterLoading:10 臂清零)。
const K7_LOG_STALE_LOADER: u32 = 1 << 0;
const K7_LOG_ALERT_PAUSE: u32 = 1 << 1;
static ISLAND_K7_LOGGED: AtomicU32 = AtomicU32::new(0);

/// [2026-09-24 第四轮 K7 I1-02] loader 是不是 LoadingManager 当前持有的加载器(baseLoading_)。
///   原版中止分支 -[LoadingHoliday alertView:didDismissWithButtonIndex:]@0x251de0 在 0x252064 发
///   unscheduleSelector:forTarget: 时 r2 取的是 [sp+8] = 自己的 _cmd(alertView:didDismissWithButtonIndex:),不是 updateLoading:
///   → 被中止的 LoadingHoliday 仍挂在调度器上(restartUpdateLoading@0x241eaa 用 scheduleSelector:forTarget:interval:paused: 挂的),
///   每帧照跑 updateLoading:,原版全靠 showNetConnectErrorMessage 在 0x25213e 置的 updatePause_=1 把它冻住;LoadingManager
///   也不释放它(下次 enterLoading 在 0x2382c0 直接覆盖 baseLoading_)。所以中止后再进岛时场上同时有新旧两个 LoadingHoliday,
///   强清暂停只能作用于新的那个,否则旧的被解冻,会再跑一遍 freeCommonResources/endLoading,把新加载器的 exitLoading 抢先打掉。
///   纯内存读:偏移从 _OBJC_IVAR_$_LoadingManager.baseLoading_ 槽(0xb05f3c)现读,读不到用 4(re.py ivar 实证 +4)。
///   不知道管理器(0)或 baseLoading_ 为空时一律当作当前 —— 宁可沿用旧行为,也不冒「永远不清暂停 = 永久卡加载」的险。
fn island_loader_is_current(env: &Environment, loader: u32) -> bool {
    let mgr = ISLAND_LOADING_MGR.load(O);
    if mgr == 0 {
        return true;
    }
    let off: u32 = env.mem.read(ConstPtr::<u32>::from_bits(0xb05f3c));
    let off = if off != 0 && off < 0x100 { off } else { 4 };
    let cur: u32 = env.mem.read(ConstPtr::<u32>::from_bits(mgr + off));
    cur == 0 || cur == loader
}

/// [2026-09-24 第四轮 K7 I9-04] 本次进岛 state2 的 mapData 补注入是否已经判过(一次性闸;enterLoading:10 臂复位)。
static ISLAND_REINJECT_TRIED: AtomicBool = AtomicBool::new(false);
/// [2026-09-24 第四轮 K7 I9-04] 本次进岛已吞掉的 LoadingHoliday 弹框数:前 4 次打完整诊断(log!),之后只打 log_dbg!。
static ISLAND_ALERT_SWALLOWED: AtomicU32 = AtomicU32::new(0);

/// [2026-09-24 第四轮 K7 I9-04] [[NewSceneData sharedInstance] mapData] 的 count;单例拿不到返回 None,mapData 为 nil 算 0。
/// 会发宿主消息,调用方负责护住寄存器。
fn island_mapdata_count(env: &mut Environment) -> Option<u32> {
    let nsd_cls = env.objc.get_known_class("NewSceneData", &mut env.mem);
    if nsd_cls == nil {
        return None;
    }
    let sh = island_sel(env, "sharedInstance");
    let nsd: id = msg_send(env, (nsd_cls, sh));
    if nsd == nil {
        return None;
    }
    let md = island_sel(env, "mapData");
    let map: id = msg_send(env, (nsd, md));
    if map == nil {
        return Some(0);
    }
    let c = island_sel(env, "count");
    let n: crate::mem::GuestUSize = msg_send(env, (map, c));
    Some(n)
}

/// [2026-09-24 第四轮 K7 I9-04] state2(-[LoadingHoliday updateLoading:] 跳表 index2 = 0x252e3e,进入时 curStep_==3)判
/// [[NewSceneData sharedInstance] mapData].count(0x252e68/0x252e7c cbnz)之前的兜底:此刻为 0 就补跑一次
/// build_default_island_mapdata(读档岛/默认岛两条路径它自己选),本次进岛只判一次。正常进岛 state1 的
/// getAllObjectsListFromServerWithStartId: 臂早已注入过,这里只读一次 count 就走;兜住的是 state1 注入没生效
/// (ISLAND_INJECTED 残留、index1 走了 0x253a70 连接失败分支没发 getAllObjects、注入被别的调用清空)的情形——
/// 原版在这里 count==0 会去 showNetConnectErrorMessage,而那时 curStep_ 已自增成 4,方法在 0x25210a(curStep_>3)直接返回、
/// 什么都不弹,加载带着空 mapData 继续 → 进的是一座空岛。相位与 state1 注入相同(都在 updateLoading: 的调用栈上,
/// 不在 drawScene 前置臂里),调用方负责快照/恢复 r0-r3。
fn island_state2_reinject_if_empty(env: &mut Environment) {
    if ISLAND_REINJECT_TRIED.swap(true, O) {
        return;
    }
    if island_mapdata_count(env) != Some(0) {
        return;
    }
    log!(
        "[MOLECHEAT] island: state2 判 mapData 前 count=0(state1 注入 ISLAND_INJECTED={})→ 补注入一次(build_default_island_mapdata)",
        ISLAND_INJECTED.with(|c| c.get())
    );
    ISLAND_INJECTED.with(|c| c.set(true));
    // [2026-10-03] 在这里补注入了,运行循环那次就不要再注入一遍。
    ISLAND_INJECT_PENDING.store(false, O);
    let ok = build_default_island_mapdata(env);
    let after = island_mapdata_count(env);
    log!(
        "[MOLECHEAT] island: state2 补注入结束 ok={} mapData.count={:?}",
        ok,
        after
    );
}

/// [2026-09-24 第四轮 K7 I9-04] 吞 LoadingHoliday 三个断网/登录弹框之前留痕:把真实原因一起打出来,别让坏档/注入失败
/// 被「网络连接中断」掩盖成无迹可查。本次进岛前 4 次打完整诊断(log!,会发几条宿主消息),之后只打一行 log_dbg!。
fn island_loading_alert_swallow_log(env: &mut Environment, sel: &str) {
    let n = ISLAND_ALERT_SWALLOWED.fetch_add(1, O);
    if n >= 4 {
        log_dbg!("[MOLECHEAT] island: 吞掉 LoadingHoliday {}(本次进岛第 {} 次)", sel, n + 1);
        return;
    }
    let cnt = island_mapdata_count(env);
    let path = island_map_path(env);
    let map_exists = guest_file_exists(env, path);
    let failed = ISLAND_LOAD_FAILED.load(O);
    log!(
        "[MOLECHEAT] island: 吞掉 LoadingHoliday {}(离线进岛不弹「网络连接中断」,也不走 reconnectUsingNewHD)诊断:mapData.count={:?} island_map.dat 存在={} 布局坏档保护={} ISLAND_LOAD_FAILED={:#x} ISLAND_HOLD_BITS={:#x} ISLAND_INJECTED={} state2 补注入已判={}",
        sel,
        cnt,
        map_exists,
        (failed & ISLAND_FILE_MAP) != 0,
        failed,
        ISLAND_HOLD_BITS.load(O),
        ISLAND_INJECTED.with(|c| c.get()),
        ISLAND_REINJECT_TRIED.load(O)
    );
}

// 曾有 force_gamemode_standby(把岛上 NewGameManager.gameMode 顶成 1),因会暂停 cocos2d director 冻结整岛而删除,勿复活。

// ===== 死循环看门狗(进岛卡死定位)=====
// 进岛卡死 = guest 陷入死循环、永远到不了下一帧 drawScene。看门狗在 run_inner 的每个
// yield 点检查:若 drawScene 帧计数 >3 秒没推进(=卡住),就自动 dump 当前 PC/LR/寄存器
// + FP 回溯链(rate-limit 1/秒),把死循环位置打到日志。仅 ENABLE_NEWSCENE_ISLAND 开时
// 启用(常态零开销)。比 GDB 省事:无需导航/中断,卡死自动抓现场。
static WD_FRAME: AtomicU64 = AtomicU64::new(0);
thread_local! {
    static WD_SEEN_FRAME: Cell<u64> = const { Cell::new(0) };
    static WD_SEEN_AT: Cell<Option<Instant>> = const { Cell::new(None) };
    static WD_LAST_DUMP: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// 每帧 drawScene 调用:推进看门狗帧计数(证明游戏还在出帧)。
pub fn watchdog_frame() {
    WD_FRAME.fetch_add(1, O);
}
/// 供 environment.rs 的调度器层冻结转储器读取。
/// [同步 iOS 2026-09-24] 来自 iOS 分支 91eb00f(调度器层 [STALL] 转储用);桌面若没有调用者也不报未使用。
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
pub fn watchdog_frame_count() -> u64 {
    WD_FRAME.load(O)
}

/// 在 run_inner 每个 yield 点调用:若帧计数 >3 秒没推进(卡死),dump 死循环现场。
pub fn watchdog_check(env: &mut Environment) {
    // [同步 iOS 2026-09-24] 两个平台的触发范围不同,用 cfg 分开,桌面与 main 完全一致。
    // [诊断·点好友卡死取证 · 仅 iOS] 放开看门狗到全场景:watchdog_frame 现每帧 drawScene 无条件推进(iOS 的
    // messages.rs 在 drawScene 入口直接调),正常帧都秒级完成、WD_FRAME 持续增长 → 只有【单帧 drawScene 卡 >3s】
    // 才会触发 dump,不会误报正常慢帧。只排除启动早期(<100 帧,首屏解码可能单帧较久)。点好友若真死循环,
    // 这里会 dump 出卡住的 PC/LR/回溯。
    #[cfg(target_os = "ios")]
    {
        if WD_FRAME.load(O) < 100 {
            return;
        }
    }
    // ★只在岛上(进岛窗口开 / 已在岛)才看门狗。ENABLE 现已默认 ON,若仍只 gate ENABLE,
    // 主村/启动期任何正常的慢帧(首屏解码等)都会误报死循环。岛会话外一律早退。
    #[cfg(not(target_os = "ios"))]
    {
        if !island_session_active() {
            return;
        }
    }
    let now = Instant::now();
    let cur = WD_FRAME.load(O);
    if cur != WD_SEEN_FRAME.with(|c| c.get()) {
        WD_SEEN_FRAME.with(|c| c.set(cur));
        WD_SEEN_AT.with(|c| c.set(Some(now)));
        return;
    }
    let Some(t0) = WD_SEEN_AT.with(|c| c.get()) else {
        WD_SEEN_AT.with(|c| c.set(Some(now)));
        return;
    };
    if now.duration_since(t0).as_secs() < 3 {
        return;
    }
    // 卡死 >3 秒:rate-limit 1/秒 dump。
    let do_dump = WD_LAST_DUMP.with(|c| match c.get() {
        Some(t) if now.duration_since(t).as_millis() < 1000 => false,
        _ => {
            c.set(Some(now));
            true
        }
    });
    if !do_dump {
        return;
    }
    let regs = *env.cpu.regs();
    log!(
        "[WATCHDOG] guest 卡死 ~{}s — PC=0x{:08x} LR=0x{:08x} SP=0x{:08x} R0=0x{:08x} R1=0x{:08x} R4=0x{:08x}",
        now.duration_since(t0).as_secs(),
        regs[15],
        regs[14],
        regs[13],
        regs[0],
        regs[1],
        regs[4],
    );
    // FP 回溯链(保存的 LR):[fp]=上层 fp,[fp+4]=上层 lr。
    let mut fp = regs[crate::abi::FRAME_POINTER];
    let mut bt = String::new();
    for _ in 0..10 {
        if fp == 0 || fp & 3 != 0 {
            break;
        }
        let lr_ptr: ConstPtr<u32> = Ptr::from_bits(fp + 4);
        let saved_lr: u32 = env.mem.read(lr_ptr);
        bt.push_str(&format!(" 0x{:08x}", saved_lr));
        let fp_ptr: ConstPtr<u32> = Ptr::from_bits(fp);
        let next_fp: u32 = env.mem.read(fp_ptr);
        if next_fp <= fp {
            break;
        }
        fp = next_fp;
    }
    log!("[WATCHDOG] 回溯(LR链):{}", bt);
}

/// Flip a cheat on/off by its menu key.
pub fn toggle(key: &str) {
    match key {
        "free_shop" => FREE_SHOP.store(!FREE_SHOP.load(O), O),
        "kill_anticheat" => KILL_ANTICHEAT.store(!KILL_ANTICHEAT.load(O), O),
        "force_vip" => FORCE_VIP.store(!FORCE_VIP.load(O), O),
        "gold_x10" => GOLD_MULT.store(if GOLD_MULT.load(O) > 1 { 1 } else { 10 }, O),
        "xp_x10" => XP_MULT.store(if XP_MULT.load(O) > 1 { 1 } else { 10 }, O),
        "instant_crop" => INSTANT_CROP.store(!INSTANT_CROP.load(O), O),
        "no_wither" => NO_WITHER.store(!NO_WITHER.load(O), O),
        "no_cooldown" => NO_COOLDOWN.store(!NO_COOLDOWN.load(O), O),
        "instant_build" => INSTANT_BUILD.store(!INSTANT_BUILD.load(O), O),
        "all_unlock" => ALL_UNLOCK.store(!ALL_UNLOCK.load(O), O),
        "max_facility" => MAX_FACILITY.store(!MAX_FACILITY.load(O), O),
        "harvest_mult" => HARVEST_MULT.store(!HARVEST_MULT.load(O), O),
        "free_quest" => FREE_QUEST.store(!FREE_QUEST.load(O), O),
        "seabed_best" => SEABED_BEST.store(!SEABED_BEST.load(O), O),
        "minigame_reward" => MINIGAME_REWARD.store(!MINIGAME_REWARD.load(O), O),
        "all_achieve" => ALL_ACHIEVE.store(!ALL_ACHIEVE.load(O), O),
        "magic_bypass" => MAGIC_BYPASS.store(!MAGIC_BYPASS.load(O), O),
        "fix_golden_island" => FIX_GOLDEN_ISLAND.store(!FIX_GOLDEN_ISLAND.load(O), O),
        "golden_win" => {
            let v = !GOLDEN_WIN.load(O);
            GOLDEN_WIN.store(v, O);
            CARIBBEAN_DIRTY.store(true, O); // re-apply island fields on next read
            if v {
                FIX_GOLDEN_ISLAND.store(true, O); // "sail to finish" needs the fix on
            }
        }
        "enable_newscene_island" => {
            // [扫描修 2026-09-15] F11-10 在线模式下总闸每条消息都被 intercept 强制关闭,翻转没有意义且会误导(菜单显示已开、
            //   实际无效)。拒绝翻转并说明;is_on 也如实返回 false。
            if ONLINE_MODE.load(O) {
                log!("[MOLECHEAT] 在线模式:可建筑黄金岛由私服 1062 原版流程驱动,离线岛总闸保持关闭(开关不生效)");
            } else {
                ENABLE_NEWSCENE_ISLAND.store(!ENABLE_NEWSCENE_ISLAND.load(O), O)
            }
        }
        // 破解功能"按需复刻"开关 —— 改字节标志后置 dirty,下次 intercept 应用补丁。
        "kill_jailbreak" => {
            KILL_JAILBREAK.store(!KILL_JAILBREAK.load(O), O);
            CRACK_PATCHES_DIRTY.store(true, O);
        }
        "fix_divine" => {
            FIX_DIVINE.store(!FIX_DIVINE.load(O), O);
            CRACK_PATCHES_DIRTY.store(true, O);
        }
        "enter_holiday" => {
            ENTER_HOLIDAY.store(!ENTER_HOLIDAY.load(O), O);
            CRACK_PATCHES_DIRTY.store(true, O);
        }
        "store_no_vip" => {
            STORE_NO_VIP.store(!STORE_NO_VIP.load(O), O);
            CRACK_PATCHES_DIRTY.store(true, O);
        }
        "enter_newislands" => {
            ENTER_NEWISLANDS.store(!ENTER_NEWISLANDS.load(O), O);
            CRACK_PATCHES_DIRTY.store(true, O);
        }
        "skip_parse_check" => {
            SKIP_PARSE_CHECK.store(!SKIP_PARSE_CHECK.load(O), O);
            CRACK_PATCHES_DIRTY.store(true, O);
        }
        _ => {
            log!("[MOLECHEAT] unknown toggle key {}", key);
        }
    }
    log!("[MOLECHEAT] {} -> {}", key, is_on(key));
}

pub fn is_on(key: &str) -> bool {
    match key {
        "free_shop" => FREE_SHOP.load(O),
        "kill_anticheat" => KILL_ANTICHEAT.load(O),
        "force_vip" => FORCE_VIP.load(O),
        "gold_x10" => GOLD_MULT.load(O) > 1,
        "xp_x10" => XP_MULT.load(O) > 1,
        "instant_crop" => INSTANT_CROP.load(O),
        "no_wither" => NO_WITHER.load(O),
        "no_cooldown" => NO_COOLDOWN.load(O),
        "instant_build" => INSTANT_BUILD.load(O),
        "all_unlock" => ALL_UNLOCK.load(O),
        "max_facility" => MAX_FACILITY.load(O),
        "harvest_mult" => HARVEST_MULT.load(O),
        "free_quest" => FREE_QUEST.load(O),
        "seabed_best" => SEABED_BEST.load(O),
        "minigame_reward" => MINIGAME_REWARD.load(O),
        "all_achieve" => ALL_ACHIEVE.load(O),
        "magic_bypass" => MAGIC_BYPASS.load(O),
        "fix_golden_island" => FIX_GOLDEN_ISLAND.load(O),
        "golden_win" => GOLDEN_WIN.load(O),
        // [扫描修 2026-09-15] F11-10 在线模式如实显示"关"(总闸被 intercept 强制关闭)。
        "enable_newscene_island" => ENABLE_NEWSCENE_ISLAND.load(O) && !ONLINE_MODE.load(O),
        "kill_jailbreak" => KILL_JAILBREAK.load(O),
        "fix_divine" => FIX_DIVINE.load(O),
        "enter_holiday" => ENTER_HOLIDAY.load(O),
        "store_no_vip" => STORE_NO_VIP.load(O),
        "enter_newislands" => ENTER_NEWISLANDS.load(O),
        "skip_parse_check" => SKIP_PARSE_CHECK.load(O),
        _ => false,
    }
}

// ============================================================================
// 破解功能"按需复刻"层(香草基底)。把无限贝壳破解包的 inline 字节补丁做成运行时可开关
// 的菜单功能:每个开关 ON 时把破解作者的【精确字节】写到模拟内存对应 vaddr(并失效
// dynarmic JIT 缓存),OFF 时还原香草原字节 —— 逐字节复刻破解、可开可关、可验证。
// 字节表由 vanilla vs cracked 自动 diff 生成(勿手改)。不含贝壳写死 0xb9ce0:它不是可开关的功能。
// [2026-09-16] X2-01 原先这里写的「由 UserInfoData.initWithCoder hook 忠于存档处理」已过时:那个钩子在 be464e6(F1-05)
// 已删除。现在由下方 restore_cracked_vipgold 在 guest 代码运行前无条件检查,只在加载的是旧破解版二进制时写回
// 原版字节,永远不会写入破解字节。
// ============================================================================
#[derive(Clone, Copy, PartialEq)]
enum CrackGroup {
    Jailbreak,
    DivineFix,
    Holiday,
    StoreVip,
    Island,
    ParseSkip,
    /// 庄园持久化:NOP 掉 -[GameData saveMapData:] 的第4道闸(m_isLoadMap!=0→bail,0x768fa BNE.W)。
    /// 仅在线模式开(MAP_SYNC_PATCH);活图 objects.count=111 满图,其余4道闸都过,卡这一道→map 发 0B。
    MapSync,
}
struct CrackPatch {
    vaddr: u32,
    group: CrackGroup,
    vanilla: &'static [u8],
    cracked: &'static [u8],
}

/// 越狱检测去除(各 SDK 的 isJailbroken→NO)。touchHLE 下本无越狱痕迹,多为冗余,留作完整覆盖。
static KILL_JAILBREAK: AtomicBool = AtomicBool::new(false);
/// 修复占卜功能(@萌新迎风听雨 实测:占卜要正常,需 enterMiniGame 进门 + DivineGame 免费
/// 两组补丁【同时】生效,故合并为一个开关)。涵盖 MiniGameManager.enterMiniGame:stage: 绕门
/// + DivineGame.firstCostPlay / costGoldToDivine 免费。**默认开** —— 占卜开箱即用。
static FIX_DIVINE: AtomicBool = AtomicBool::new(true);
/// 节日村进入(HolidayVillageLayer.onEnter 去门)。
static ENTER_HOLIDAY: AtomicBool = AtomicBool::new(false);
/// 商城免 VIP 购买等级(NewStyleStoreMainLayer.purchaseCallback 去判断)。
static STORE_NO_VIP: AtomicBool = AtomicBool::new(false);
/// 进新岛门(VillageLayer.enterNewIslands 去 beq)。**默认 ON**:保留我们已稳定的黄金岛
/// 行为(破解包一直这么跑),换香草基底后关掉它可能把进岛门重新关上。
static ENTER_NEWISLANDS: AtomicBool = AtomicBool::new(true);
/// 跳过对象数据校验(GameData.parseObjectData: 一处取值强制 0)。默认 OFF=香草真值。
static SKIP_PARSE_CHECK: AtomicBool = AtomicBool::new(false);
/// 庄园持久化补丁(NOP saveMapData 第4道闸)开关。默认 OFF=香草;在线登录 arm 时置 ON(见 fire_online_login
/// 上游),让客户端能把活图整包经 updateInfoToServer 发上来。离线单机永不开,零污染。
static MAP_SYNC_PATCH: AtomicBool = AtomicBool::new(false);
/// 任一破解开关变更后置位;下次 intercept 把补丁写入/还原到模拟内存。初始 true=启动即按默认态应用。
static CRACK_PATCHES_DIRTY: AtomicBool = AtomicBool::new(true);

// 自动生成自 vanilla vs cracked diff —— 请勿手改字节
static CRACK_PATCHES: &[CrackPatch] = &[
    CrackPatch{vaddr:0x37650, group:CrackGroup::Island, vanilla:&[0x74,0xd0], cracked:&[0x00,0xbf]},
    CrackPatch{vaddr:0x6f1ea, group:CrackGroup::ParseSkip, vanilla:&[0x15,0xf0,0xb2,0xcf], cracked:&[0x4f,0xf0,0x00,0x00]},
    CrackPatch{vaddr:0x21638e, group:CrackGroup::DivineFix, vanilla:&[0x10,0xf0,0xff,0x0f,0x00,0xf0,0x91,0x80], cracked:&[0x00,0xbf,0x00,0xbf,0x00,0xbf,0x00,0xbf]},
    CrackPatch{vaddr:0x21718e, group:CrackGroup::DivineFix, vanilla:&[0x10,0xf0,0xff,0x0f,0x00,0xf0,0x95,0x80], cracked:&[0x00,0xbf,0x00,0xbf,0x00,0xbf,0x00,0xbf]},
    CrackPatch{vaddr:0xf4102, group:CrackGroup::DivineFix, vanilla:&[0x01,0x2b,0x40,0xf0,0x70,0x81,0x47,0xf6,0x50,0x40,0xc0,0xf2,0x9e,0x00,0x48,0xf2,0xfe,0x46,0xc0,0xf2,0x9f,0x06,0x78,0x44,0x7e,0x44,0x05,0x68,0x30,0x68,0x29,0x46,0x91,0xf3,0x16,0xe0,0x47,0xf6,0xae,0x51,0xc0,0xf2,0x9e,0x01,0x79,0x44,0x09,0x68,0x91,0xf3,0x0e,0xe0,0x10,0xf0,0xff,0x0f,0x00,0xf0,0x59,0x81,0x48,0xf2,0xac,0x50,0x29,0x46,0xc0,0xf2,0x9f,0x00,0x78,0x44,0x00,0x68,0x91,0xf3,0x00,0xe0,0x48,0xf2,0x34,0x61,0xc0,0xf2,0x9e,0x01,0x79,0x44,0x09,0x68,0x90,0xf3,0xf8], cracked:&[0x28,0xe0,0x47,0xf6,0x5c,0x50,0xc0,0xf2,0x9e,0x00,0x48,0xf6,0x6a,0x32,0xc0,0xf2,0x9f,0x02,0x78,0x44,0x7a,0x44,0x01,0x68,0x10,0x68,0x91,0xf3,0x18,0xe0,0x40,0xf2,0x04,0x41,0xc0,0xf2,0xa1,0x01,0x79,0x44,0x0e,0x68,0x4a,0xf6,0x90,0x51,0xc0,0xf2,0x9e,0x01,0x79,0x44,0xa0,0x51,0xa0,0x59,0x09,0x68,0x91,0xf3,0x08,0xe0,0x49,0xf2,0xf4,0x60,0xc0,0xf2,0x9e,0x00,0x4a,0xf6,0xb2,0x52,0xc0,0xf2,0x9e,0x02,0x78,0x44,0x7a,0x44,0x62,0xe0,0x01,0x2b,0x40,0xf0,0x46,0x81,0xd2,0xe7,0xe1]},
    CrackPatch{vaddr:0x2393ec, group:CrackGroup::Holiday, vanilla:&[0x23,0xd0], cracked:&[0x00,0xbf]},
    CrackPatch{vaddr:0x23940a, group:CrackGroup::Holiday, vanilla:&[0x1a,0xd0], cracked:&[0x00,0xbf]},
    CrackPatch{vaddr:0x239429, group:CrackGroup::Holiday, vanilla:&[0xd1], cracked:&[0xe0]},
    CrackPatch{vaddr:0x3b22c0, group:CrackGroup::StoreVip, vanilla:&[0x2b,0xd1], cracked:&[0x00,0xbf]},
    CrackPatch{vaddr:0x2fb9ec, group:CrackGroup::Jailbreak, vanilla:&[0x06], cracked:&[0x00]},
    CrackPatch{vaddr:0x4850ca, group:CrackGroup::Jailbreak, vanilla:&[0x07], cracked:&[0x00]},
    CrackPatch{vaddr:0x4f6d00, group:CrackGroup::Jailbreak, vanilla:&[0x45,0xf2,0xd8,0x30,0xc0,0xf2,0x5e,0x00,0x45,0xf6,0xa2,0x1a,0xc0,0xf2,0x5f,0x0a], cracked:&[0x40,0xf2,0x00,0x00,0xc0,0xf2,0x00,0x00,0x5c,0xe0,0x00,0xbf,0x00,0xbf,0x00,0xbf]},
    CrackPatch{vaddr:0x562c16, group:CrackGroup::Jailbreak, vanilla:&[0x07], cracked:&[0x00]},
    CrackPatch{vaddr:0x5757d8, group:CrackGroup::Jailbreak, vanilla:&[0x01], cracked:&[0x00]},
    CrackPatch{vaddr:0x606bb0, group:CrackGroup::Jailbreak, vanilla:&[0x04,0x00,0xa0,0xe1], cracked:&[0x00,0x00,0xa0,0xe3]},
    CrackPatch{vaddr:0x6b60d6, group:CrackGroup::Jailbreak, vanilla:&[0x05,0xd0], cracked:&[0x00,0xbf]},
    CrackPatch{vaddr:0x74c984, group:CrackGroup::Jailbreak, vanilla:&[0x01], cracked:&[0x00]},
    CrackPatch{vaddr:0x7c8de6, group:CrackGroup::Jailbreak, vanilla:&[0x01], cracked:&[0x00]},
    CrackPatch{vaddr:0x7c8e1c, group:CrackGroup::Jailbreak, vanilla:&[0x01], cracked:&[0x00]},
    CrackPatch{vaddr:0x85aaa0, group:CrackGroup::Jailbreak, vanilla:&[0x01,0x26,0x2a,0xf0,0x56,0xeb,0x10,0xf0,0xff,0x0f,0x18,0xbf,0x01], cracked:&[0x00,0x26,0x2a,0xf0,0x56,0xeb,0x10,0xf0,0xff,0x0f,0x18,0xbf,0x00]},
    // 庄园持久化:NOP -[GameData saveMapData:]@0x768fa 的 `BNE.W loc_7902C`(第4道闸 m_isLoadMap!=0→bail)。
    // 原字节 42 f0 97 83 = BNE.W;改成两个 16位 NOP(00 bf 00 bf)→落空不 bail→序列化活图 111 对象。
    // 仅在线模式(MAP_SYNC_PATCH)生效;离线为香草字节零改动。
    CrackPatch{vaddr:0x768fa, group:CrackGroup::MapSync, vanilla:&[0x42,0xf0,0x97,0x83], cracked:&[0x00,0xbf,0x00,0xbf]},
];

fn crack_group_on(g: CrackGroup) -> bool {
    match g {
        CrackGroup::Jailbreak => KILL_JAILBREAK.load(O),
        CrackGroup::DivineFix => FIX_DIVINE.load(O),
        CrackGroup::Holiday => ENTER_HOLIDAY.load(O),
        CrackGroup::StoreVip => STORE_NO_VIP.load(O),
        CrackGroup::Island => ENTER_NEWISLANDS.load(O),
        CrackGroup::ParseSkip => SKIP_PARSE_CHECK.load(O),
        CrackGroup::MapSync => MAP_SYNC_PATCH.load(O),
    }
}

/// 把各破解开关的当前状态写入模拟内存(ON→破解字节,OFF→香草字节)并失效 JIT 缓存。
/// 仅在 CRACK_PATCHES_DIRTY 时由 intercept 调用一次。写 __TEXT 是 host 侧直写(绕过 guest 只读页)。
fn apply_crack_patches(env: &mut Environment) {
    for p in CRACK_PATCHES {
        // [2026-10-04 第八轮 R8-C2] 「修复占卜功能」离线不再写破解字节:0xf4102 那段改写会跳过 1138 取奖池(divineDataArray 只剩
        //   init 建的 5 个空子数组,水晶球没奖品、每轮只出兜底物、每天第一次免费也没了)。离线改为原版流程 + 按调用点放行三道
        //   isConnected 门(mole_activity 的 SITE_DIVINE_*)+ 回环应答 1138/1139;在线维持原样(私服是否实现 1138 不在本轮范围)。
        let on = if p.group == CrackGroup::DivineFix {
            crack_group_on(p.group) && env.options.network_access
        } else {
            crack_group_on(p.group)
        };
        let bytes: &[u8] = if on { p.cracked } else { p.vanilla };
        let n = bytes.len() as u32;
        let ptr: MutPtr<u8> = Ptr::from_bits(p.vaddr);
        env.mem.bytes_at_mut(ptr, n).copy_from_slice(bytes);
        env.cpu.invalidate_cache_range(p.vaddr, n);
    }
    // 米米号 = QQ 号:放开账号界面 10 位米米号、资料栏按无符号显示(见 mole_uid.rs)。
    crate::mole_uid::apply(env);
    log!(
        "[MOLECHEAT] 破解补丁应用: 越狱={} 修复占卜={}({}) 节日村={} 商城免VIP={} 进新岛={} 跳校验={}",
        KILL_JAILBREAK.load(O), FIX_DIVINE.load(O),
        if !FIX_DIVINE.load(O) {
            "关:原版字节,离线进占卜屋得到原版联网提示"
        } else if env.options.network_access {
            "在线:破解字节"
        } else {
            "离线:原版字节+按调用点放行+回环奖池"
        },
        ENTER_HOLIDAY.load(O),
        STORE_NO_VIP.load(O), ENTER_NEWISLANDS.load(O), SKIP_PARSE_CHECK.load(O)
    );
}

/// [2026-09-16] X2-01 旧破解版游戏包的「贝壳写死」强制还原,不受任何开关控制。
/// 为什么:v0.0.4 及更早的安卓 APK 内置的是无限贝壳破解包。首次启动复制到外部存储后,旧版 ensure_bundled_moleworld
///   从不覆盖,覆盖升级上来的老用户至今仍在跑破解二进制。破解包把 -[UserInfoData initWithCoder:]@0xb99f4 里
///   VA 0xb9ce0 的原版 `add r2,pc; mov r1,r6; blx`(即 [coder decodeIntForKey:@"vipGold"])换成
///   `movw r0,#0xffff; movt r0,#0x1f`(r0=2097151),后面的 encryptInt: → setNewVipGold: 两版相同。结果每次读档贝壳
///   都回满,花掉或买进的贝壳重启就失效。以前靠 messages.rs 的 initWithCoder: 钩子按存档真实值补救,F1-05(be464e6)
///   删掉钩子后这批用户没了兜底,CRACK_PATCHES 也不管这一处。lib.rs 已改成换 APK 后重新复制游戏包,这里再兜底一次:
///   复制失败退回旧拷贝,或者玩家自己放了旧破解包时,贝壳也不会被写死。
/// 做法:8 字节恰好等于破解版才写回原版字节并失效 JIT 缓存;香草基底(桌面、iOS、新复制的安卓包)什么都不做,也不打日志。
/// 时机:lib.rs 的 main() 在 Environment::new 返回之后、env.run() 之前调用。此时各二进制已装入内存并完成链接,
///   而 guest 代码(静态初始化器、_start → UIApplicationMain → 读档)要等 run() 恢复主线程协程才开始执行,
///   所以一定早于第一次 initWithCoder:。这里也不在任何帧栈上,不发 msg_send,dynarmic 和解释器都还没翻译过这段指令。
pub fn restore_cracked_vipgold(env: &mut Environment) {
    const VADDR: u32 = 0xb9ce0;
    const CRACKED: [u8; 8] = [0x4f, 0xf6, 0xff, 0x70, 0xc0, 0xf2, 0x1f, 0x00];
    const VANILLA: [u8; 8] = [0x7a, 0x44, 0x31, 0x46, 0xcb, 0xf3, 0x34, 0xe2];
    // 任何 app 启动都会调到这里。别的 app 的空页段如果盖住这个地址,bytes_at 会 panic;盖住就不可能是本游戏
    // (本游戏 __TEXT 从 0x4000 开始),直接跳过。
    if VADDR < env.mem.null_segment_size() {
        return;
    }
    let ptr: MutPtr<u8> = Ptr::from_bits(VADDR);
    if env.mem.bytes_at(ptr, 8) != &CRACKED[..] {
        return;
    }
    env.mem.bytes_at_mut(ptr, 8).copy_from_slice(&VANILLA);
    env.cpu.invalidate_cache_range(VADDR, 8);
    log!(
        "[MOLECHEAT] 检测到旧破解版游戏包(0xb9ce0 处贝壳写死为 2097151),已写回原版 decodeIntForKey:@\"vipGold\",贝壳按存档真实值读取"
    );
}

/// [2026-12-24] 桥和台阶离线建好后,贴图还停在断桥(群反馈,退出重进一次才好)。
/// 根因是原版漏写:读档 1 秒后重建状态的 -[Bridge createBridgeForMapData:]@0xd8e60 与
/// -[Ladder createLadderForMapData:]@0xdf6e8 先算 n = 取整(已过时间 / 每阶段时间 + 2),封顶 4;n==4(离开满 2 倍建造时间,
/// 小木桥 1 小时)这一支只写「状态 4」并 onFinishHandler,没有 setTexture:phase:。
/// 普通建筑的同一支 -[Building createBuildingForMapData:]@0xafd64 是先换贴图再完工的。
/// 做法:把封顶从 4 改成 3,并进原版「1~2 倍」那条本来就对的路——先换完整贴图,1 秒后由 innerupdate: 正常完工。
/// 只改 4 条 Thumb 指令的立即数(原版包与旧破解包这几处字节相同);有一处原字节对不上就整组跳过,绝不盲写。
pub fn patch_bridge_finish_texture(env: &mut Environment) {
    const PATCHES: [(u32, [u8; 2], [u8; 2]); 4] = [
        (0xd8f36, [0x04, 0x28], [0x03, 0x28]), // 桥:cmp r0,#4 → #3
        (0xd8f44, [0x04, 0x20], [0x03, 0x20]), // 桥:movgt r0,#4 → #3
        (0xdf7be, [0x04, 0x28], [0x03, 0x28]), // 台阶:cmp r0,#4 → #3
        (0xdf7cc, [0x04, 0x20], [0x03, 0x20]), // 台阶:movgt r0,#4 → #3
    ];
    // 别的 app 的空页段如果盖住这些地址,bytes_at 会 panic;盖住就不可能是本游戏(同 restore_cracked_vipgold)。
    if PATCHES[0].0 < env.mem.null_segment_size() {
        return;
    }
    let intact = PATCHES.iter().all(|(va, old, _)| {
        let ptr: MutPtr<u8> = Ptr::from_bits(*va);
        env.mem.bytes_at(ptr, 2) == &old[..]
    });
    if !intact {
        log!("[桥梁] 桥/台阶完工贴图修正:原字节不符,跳过");
        return;
    }
    for (va, _, new) in PATCHES {
        let ptr: MutPtr<u8> = Ptr::from_bits(va);
        env.mem.bytes_at_mut(ptr, 2).copy_from_slice(&new);
        env.cpu.invalidate_cache_range(va, 2);
    }
}

/// [MoleWorld] 在线进村存档 mapExtend 写错的修复开关。mapExtend 低5位=已扩展地图区域位掩码;
/// -[VillageLayer curVisibleArea] 取 `(unsigned __int8)mapExtend & 0x1F` 查可视区矩形。在线下发
/// 的 userinfo.mapExtend=6(只2区)却配满图内容(到 y148)→ 查到小/空可视区 → 拖动摄像机夹值
/// 震荡闪屏错位。
///
/// ★现版只做「区键安全网」:只有 getter 被三个区域查表函数调用(见 [MAPEXTEND_AREA_LRS])、且低 5 位
/// 不是 `setAreas` 建过表的合法键时,才临时补成包含它的最小合法键(见 [mapextend_area_key])。
/// 其余所有调用者(存档、建桥/梯子的 `set(get() | bit)`、商店锁、成就、放置可达判定)一律拿真值——
/// **绝不改玩法、绝不写存档、绝不白送扩地**(用户明令:白送会影响游戏机制)。合法存档上本修复等于不存在。
/// 另整体接管 `-[ObjectManager checkMapExtendError]` 按存档证据对账(见 [mapextend_reconcile])。
/// iOS 默认开,桌面由启动器 `MOLE_FIX_MAPEXTEND=1` 打开;`MOLE_FIX_MAPEXTEND=0` 可关。
///
/// ★血泪坑(v0.0.7 P0「更新后拖不到、缩不出下方扩展地图」):旧版让 getter 对**所有调用者**恒返回 0x1F。
/// ①「扩展下方地图」是 **bit 0x100**(`-[UserInfoData extendBottomMap]` 直接 `mapExtend_ |= 0x100`),
///   `-[UserInfoData isBottomMapExtended]` **直读 ivar 高字节**,getter 的返回值管不到它;
/// ② 游戏会把 getter 的值**写回**:`encodeWithCoder:`(0xba240 `encodeInt:[self mapExtend] forKey:@"mapExtend"`)、
///   `encodeUserInfoData`,以及建桥/梯子/摆扩地物件的 `setMapExtend:([self mapExtend] | bit)`
///   ⇒ 每次存档或建桥都把 0x100 抹成 0x1F → 重启后 isBottomMapExtended=NO → `curVisibleArea` 不再把
///   可视区扩到 y=0、h=mapMaxHeight(iPad 1110pt),`checkBounding` 把摄像机 y 夹在 extendHeight(315)以上,
///   `zoom:touch2:` 的最小缩放 = winH/区高 从 768/1110≈0.69 抬到 768/795≈0.97 = 玩家看到的「拖不下去、缩不小」;
/// ③ 同时低 5 位被永久写成 0x1F = 白送了左右桥/梯子/雪桥区并绕过它们的前置条件。
/// 教训:拦截 getter 强改返回值前,必须查这个值会不会被写回持久化,以及同字段有没有绕过 getter 直读 ivar 的判定。
///
/// ★[深扫修 2026-09-11] #12 语义改成与 ui43_mode 一致的 `!= "0"`:以前 `var_os().is_some()` 让 MOLE_FIX_MAPEXTEND=0
///   也算开启,与启动器注释"设 0 可关"矛盾。此前不敢改,是因为启动器靠 export 它来"保住 any_enabled 为真";
///   现在 any_enabled 已与环境变量脱钩(见下),设 0 只会关掉 mapExtend 修复本身,不再连带关掉常驻钩子。
/// [同步 iOS 2026-09-24] main 09-16 F1-02 曾把覆盖收窄为「setBkg/curVisibleArea/curWalkableArea/curBornArea 4 个取景
///   调用点返回 真值|0x1F」(MAPEXTEND_VIEW_LRS)。那版不再写进存档,但可行走区/出生区仍按满图 0x1F 算、setBkg 的雪桥位
///   也被置上,等于继续白送扩地区;也没有收回已写进存档的 0x1F、补回被抹掉的下扩。合并时按用户明令改用 iOS 1b74a59 的
///   区键安全网 + 对账,删掉了取景覆盖臂与 MAPEXTEND_VIEW_LRS。F1-02 查到的 23 个调用点里会写回的那些(encodeWithCoder:
///   0xba246、encodeUserInfoData 0xbc47c、Bridge/Ladder onFinishHandler、moveBridge:/checkMapExtendError、
///   addNewObject2Map:gift:)在区键安全网下一律读真值,不会再被写坏。
fn fix_mapextend_on() -> bool {
    use std::sync::OnceLock;
    static V: OnceLock<bool> = OnceLock::new();
    // [同步 iOS 2026-09-16] 移植自 iOS 分支 c9ad2b6:桌面启动器已把 MOLE_FIX_MAPEXTEND 默认置 1(区键安全网防拖地图闪,
    // 离线无服务器修不了坏存档只能客户端兜底);iOS 没有启动器和环境变量,默认开(MOLE_FIX_MAPEXTEND=0 可关)。
    // 其它平台行为不变。
    *V.get_or_init(|| {
        // 首次求值时抓启动存档修改时间:此刻 guest 还没来得及存档(见 mapextend_reconcile 的污染窗口判定;
        // intercept 的一次性启动入口会先求值一次)。
        let _ = mapextend_boot_snapshot();
        std::env::var("MOLE_FIX_MAPEXTEND")
            .map(|v| v != "0")
            .unwrap_or(cfg!(target_os = "ios"))
    })
}

/// `-[VillageLayer setAreas]`(0x33bb4)给 visibleAreas/bornAreas/walkableAreas 建表用的合法区键(低 5 位):
/// 基础 1 → 左右桥 2/4 → 梯子 8 → 雪桥 0x10 的前置链组合,与 `+[GameData isValidMapExtend:]` 位图 0xa000a0aa 一致。
const MAPEXTEND_VALID_KEYS: [u16; 8] = [1, 3, 5, 7, 13, 15, 29, 31];

/// 三个区域查表函数里 `[userInfoData mapExtend]` 调用的返回地址(Thumb 位已清):
/// curVisibleArea 0x350a4 / curWalkableArea 0x351d8 / curBornArea 0x3535c 处 `blx _objc_msgSend` 的下一条指令。
const MAPEXTEND_AREA_LRS: [u32; 3] = [0x350a8, 0x351dc, 0x35360];

/// 低 5 位不是合法区键时,补成包含它的最小合法键(高位原样保留);合法时返回 None = 放行真值。
fn mapextend_area_key(v: u16) -> Option<u16> {
    let key = v & 0x1F;
    if MAPEXTEND_VALID_KEYS.contains(&key) {
        return None;
    }
    let k = MAPEXTEND_VALID_KEYS
        .iter()
        .copied()
        .find(|&k| k & key == key)
        .unwrap_or(0x1F);
    Some((v & !0x1F) | k)
}

/// 下扩带(bit 0x100)格子判据,iPad:`-[Porter isBeyondMapBottom]`(0x3035c)= 基准点图层 y <
/// extendHeight − halfTileHeight = 300;图层 y = 1065 − 30·line + 15·(col&1)
/// ⇒ 偶数列 line≥26、奇数列 line≥27。网格固定 36 行 × 185 列(`-[Map init]` 0x27a30)。
fn mapextend_in_bottom_band(line: i32, col: i32) -> bool {
    (0..=35).contains(&line)
        && (-36..=148).contains(&col)
        && line >= if col & 1 == 0 { 26 } else { 27 }
}

/// 本移植的存档沙盒宿主目录:与 `Fs::new` 同源(paths::sandbox_dir),单机 `<沙盒>/com.taomee.MoleWorld/Documents`,
/// 联机 `<沙盒>/com.taomee.MoleWorld-online/Documents`——两边的存档修改时间与一次性对账标记各管各的。
fn mapextend_save_dir() -> std::path::PathBuf {
    crate::paths::sandbox_dir("com.taomee.MoleWorld").join("Documents")
}

/// 带病 getter(对所有调用者强返 0x1F)的生效起点:启动时存档修改时间不早于此刻的存档才可能被污染。按平台分开:
/// - iOS:带病 getter 最早进入 iOS 树(且 iOS 默认开)是 c9ad2b6(2026-09-05 17:27 +08:00);
///   取当天 00:00 +08:00 = 2026-09-04T16:00:00Z 作界。
#[cfg(target_os = "ios")]
const MAPEXTEND_TAINT_EPOCH_UNIX: u64 = 1_788_537_600;
/// - 桌面:同一个「对所有调用者恒返回 0x1F」的 getter 随 a4cca3a(2026-06-11 01:15 -0700 = 16:15 +08:00)进入 main,
///   mac 启动器(先是账号菜单测试启动器,主启动器 dcc37f9 于 09-05 跟进)从那时起默认 MOLE_FIX_MAPEXTEND=1,
///   直到 main 09-16 F1-02 才把覆盖收窄(之前写过盘的 0x1F 仍留在存档里)。
///   取 a4cca3a 当天 00:00 +08:00 = 2026-06-10T16:00:00Z(unix 1_781_107_200)作界。
#[cfg(not(target_os = "ios"))]
const MAPEXTEND_TAINT_EPOCH_UNIX: u64 = 1_781_107_200;

/// 启动时(guest 任何代码运行之前)`userinfo.dat` 的修改时间 = 上一次会话最后一次存档的时刻。
/// 由 [fix_mapextend_on] 首次求值时抓取(intercept 的一次性启动入口会先求值一次,早于游戏第一次存档)。
static MAPEXTEND_BOOT_MTIME: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
fn mapextend_boot_snapshot() -> Option<u64> {
    *MAPEXTEND_BOOT_MTIME.get_or_init(|| {
        std::fs::metadata(mapextend_save_dir().join("userinfo.dat"))
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
    })
}

/// 「收回白送低位」只做一次的标记,放在存档同目录,随「文件」App 导入导出一起走。
/// 不能占 mapExtend 高位:`checkAchieve_ReqMap`(0x1f57a6)数的是全部置位。
fn mapextend_marker_path() -> std::path::PathBuf {
    mapextend_save_dir().join("mole_mapextend_v007_reconciled")
}

/// [MoleWorld · v0.0.7 事故善后] 整体接管 `-[ObjectManager checkMapExtendError]`(0x44b10)。
///
/// 挂点:全二进制唯一调用点 `-[GameManager endLoadCallBack]` 0x1a314,在 `startGame:` 同步加载完
/// 地图物件之后执行;返回 YES 时调用方 0x1a338 会 `[villageLayer setAreas]`。
/// 只凭存档里的证据改 mapExtend,**绝不白送**(用户明令),只动自家 `GameData.userInfoData_`:
/// - 原版语义(每次):已完工左/右桥(getter 0x419bc/0x41abc 按 isFinished 过滤)补位 2/4。
/// - ① 收回 v0.0.7 白送的低位(用户选「稳妥收回」),**一次性**,且只对「低 5 位 == 0x1F、
///   启动时存档修改时间晚于 [MAPEXTEND_TAINT_EPOCH_UNIX]」的存档(之前没被带病版本写过盘的老档一律不碰)。
///   证据 = 任意状态(含在建)的桥/梯子原始 ivar 数组,加「底座格所在区有物件」(与原版准入
///   `-[Porter isReachable]` 0x294ac 只看 baseTile 一致):
///   · 雪桥 0x10 = 有梯子 || 4 区有物件 || 地图上有雪桥物件本体(objectId 20002);
///   · 梯子 8 = 有梯子 || 3 区有物件 || 保留雪桥;
///   · 右桥 4 = 有右桥 || 2 区有物件 || 保留梯子(梯子格全在 2 区,且原版可视区要求右桥);
///   · 左桥 2 = 有左桥 || 0 区有物件。
///   在建的桥/梯子算证据:它们完工时 onFinishHandler 本就会无条件补位,提前保留不算白送,
///   还避免事后补位写出 setAreas 没建表的键(9/11)。结果恒为 {1,3,5,7,13,15,29,31}。
///   收回后立刻 `[GameData saveToLocal]` 落盘,再写标记;之后删梯子、挪桥等合法变化不会再触发收回。
/// - ② 补回被抹掉的下扩 bit 0x100(每次,只加不减):成就 16「领主」(req_map=6,v0.0.7 下最多 5 位
///   刷不出来)已解锁——`achieveAlreadyUnlock` 有键 16,或 `achievementStateRecord[16]` 带解锁标志
///   0x10000000(0x1f4d88);或有非桥梯物件的 baseTile 落在下扩带。补位只用 `setMapExtend:`,
///   不调 `extendBottomMap`(它会触发成就检查)。
/// 已知残留(已向用户说明):买过下扩但下扩带没物件、也没领主成就的存档,数据层面无从取证;
/// 按规则保留下来的白送位 + 补回的下扩可能凑满 6 位,原版约 0.1 秒后会解锁领主成就。
/// [同步 iOS 2026-09-24] 在线模式(--allow-network-access)只做原版语义那一段(已完工桥补位 2/4),①收回、②补下扩、
/// 写标记都不做:在线时私服是 mapExtend 的权威,服务端本来就给所有人发 map_extend=0x1F,本地收回会和服务器下发的值
/// 打架(下次登录又被覆盖回去,还可能把收回结果经 updateInfoToServer 传上去)。离线单机照上面的规则对账。
fn mapextend_reconcile(env: &mut Environment, om: id) -> bool {
    fn sel(env: &mut Environment, name: &str) -> SEL {
        env.objc.register_host_selector(name.to_string(), &mut env.mem)
    }
    fn count(env: &mut Environment, arr: id) -> u32 {
        if arr == nil {
            return 0;
        }
        let s = sel(env, "count");
        msg_send(env, (arr, s))
    }
    fn at(env: &mut Environment, arr: id, i: u32) -> id {
        let s = sel(env, "objectAtIndex:");
        msg_send(env, (arr, s, i))
    }
    fn ivar_id(env: &mut Environment, obj: id, name: &str) -> id {
        env.objc
            .object_lookup_ivar(&env.mem, obj, &name.to_string())
            .map(|p| -> MutPtr<u32> { p.cast() })
            .map(|p| Ptr::from_bits(env.mem.read(p)))
            .unwrap_or(nil)
    }
    fn any_finished(env: &mut Environment, arr: id) -> bool {
        let s_fin = sel(env, "isFinished");
        for i in 0..count(env, arr) {
            let o = at(env, arr, i);
            if o != nil {
                let fin: bool = msg_send(env, (o, s_fin));
                if fin {
                    return true;
                }
            }
        }
        false
    }
    fn is_dict(env: &mut Environment, obj: id) -> bool {
        if obj == nil {
            return false;
        }
        let cls = env.objc.get_known_class("NSDictionary", &mut env.mem);
        let s = sel(env, "isKindOfClass:");
        msg_send(env, (obj, s, cls))
    }
    /// 字典里键 intValue == want 的值;`with_flag` 非 0 时还要求该值 unsignedIntValue 含此标志。
    fn dict_has(env: &mut Environment, dict: id, want: i32, with_flag: u32) -> bool {
        if !is_dict(env, dict) {
            return false;
        }
        let s_keys = sel(env, "allKeys");
        let keys: id = msg_send(env, (dict, s_keys));
        let s_int = sel(env, "intValue");
        for i in 0..count(env, keys) {
            let k = at(env, keys, i);
            if k == nil {
                continue;
            }
            let v: i32 = msg_send(env, (k, s_int));
            if v != want {
                continue;
            }
            if with_flag == 0 {
                return true;
            }
            let s_get = sel(env, "objectForKey:");
            let val: id = msg_send(env, (dict, s_get, k));
            if val != nil {
                let s_u = sel(env, "unsignedIntValue");
                let bits: u32 = msg_send(env, (val, s_u));
                if bits & with_flag != 0 {
                    return true;
                }
            }
        }
        false
    }

    let gd_cls = env.objc.get_known_class("GameData", &mut env.mem);
    let s = sel(env, "sharedInstance");
    let gd: id = msg_send(env, (gd_cls, s));
    if gd == nil {
        return false;
    }
    let s = sel(env, "userInfoData");
    let ui: id = msg_send(env, (gd, s));
    if ui == nil {
        return false;
    }
    // gameMode 为 0/6 时 userInfoData 返回别人的 remoteUserInfoData_;迁移只动自家 userInfoData_@100。
    let own = ivar_id(env, gd, "userInfoData_");
    let slot = env
        .objc
        .object_lookup_ivar(&env.mem, ui, &"mapExtend_".to_string())
        .map(|p| -> MutPtr<u16> { p.cast() });
    let Some(slot) = slot else {
        return false;
    };
    let orig: u16 = env.mem.read(slot);
    let mut m = orig;

    // 原版 checkMapExtendError(0x44bea / 0x44c96):只认已完工的桥。
    let s = sel(env, "leftBridges");
    let left_done: id = msg_send(env, (om, s));
    let s = sel(env, "rightBridges");
    let right_done: id = msg_send(env, (om, s));
    let e2 = any_finished(env, left_done);
    let e4 = any_finished(env, right_done);
    if e2 {
        m |= 2;
    }
    if e4 {
        m |= 4;
    }

    // 在线模式私服权威:只做上面的原版补桥位,不收回、不补下扩、不写标记(见函数注释)。
    let online = env.options.network_access;
    let mine = ui == own;
    let marker = mapextend_marker_path().exists();
    let boot_mtime = mapextend_boot_snapshot();
    let tainted = boot_mtime.is_some_and(|t| t >= MAPEXTEND_TAINT_EPOCH_UNIX);
    let mut want_revert = !online && mine && !marker && tainted && (orig & 0x1F) == 0x1F;
    let want_bottom = !online && mine && (orig & 0x100) == 0;

    // 任意状态(含在建)的桥/梯子:ObjectManager 原始 ivar 数组(@244/@248/@252)。
    let left_any = ivar_id(env, om, "leftBridges");
    let right_any = ivar_id(env, om, "rightBridges");
    let ladders_any = ivar_id(env, om, "ladders");
    let has_left = count(env, left_any) > 0;
    let has_right = count(env, right_any) > 0;
    let has_ladder = count(env, ladders_any) > 0;

    let mut occ = [false; 6];
    let mut snow_obj = false;
    let mut band: Option<(i32, i32, i32)> = None;
    // 本该判收回、却因为拿不到占区证据而没判:这种情况下【不写】一次性标记,下次进村再判。
    let mut revert_deferred = false;
    if want_revert || want_bottom {
        let s = sel(env, "objects");
        let objs: id = msg_send(env, (om, s));
        let vals: id = if objs == nil {
            nil
        } else {
            let s = sel(env, "allValues");
            msg_send(env, (objs, s))
        };
        let wm_cls = env.objc.get_known_class("WrapperManager", &mut env.mem);
        let s = sel(env, "sharedManager");
        let wm: id = msg_send(env, (wm_cls, s));
        let map: id = if wm == nil {
            nil
        } else {
            let s = sel(env, "runtimeMap");
            msg_send(env, (wm, s))
        };
        if want_revert && (vals == nil || map == nil) {
            // 拿不到占区证据就不收回,宁可留着白送也不误收。
            log!("[MOLECHEAT] mapExtend 对账:objects/runtimeMap 为空,本次跳过收回(不写标记,下次进村再判)");
            want_revert = false;
            revert_deferred = true;
        }
        let s_type = sel(env, "type");
        let s_base = sel(env, "baseTile");
        let s_data = sel(env, "data");
        let s_oid = sel(env, "objectId");
        let s_line = sel(env, "line");
        let s_col = sel(env, "column");
        let s_region = sel(env, "regionOfTile:");
        for i in 0..count(env, vals) {
            let o = at(env, vals, i);
            if o == nil {
                continue;
            }
            let ty: i32 = msg_send(env, (o, s_type));
            if ty == 6 || ty == 7 {
                continue; // 桥 / 梯子本身,另作证据
            }
            let base: id = msg_send(env, (o, s_base));
            if base == nil {
                continue;
            }
            let data: id = msg_send(env, (o, s_data));
            if data != nil {
                let oid: i32 = msg_send(env, (data, s_oid));
                if oid == 0x4e22 {
                    snow_obj = true; // addObject: 0x4377c 路径进来的雪桥物件本体
                }
            }
            if want_bottom && band.is_none() {
                let line: i32 = msg_send(env, (base, s_line));
                let col: i32 = msg_send(env, (base, s_col));
                if mapextend_in_bottom_band(line, col) {
                    band = Some((ty, line, col));
                }
            }
            if want_revert {
                let r: i32 = msg_send(env, (map, s_region, base));
                if (0..6).contains(&r) {
                    occ[r as usize] = true;
                }
            }
        }
    }

    let mut revoked = 0u16;
    if want_revert {
        let keep10 = has_ladder || occ[4] || snow_obj;
        let keep8 = has_ladder || occ[3] || keep10;
        let keep4 = has_right || occ[2] || keep8;
        let keep2 = has_left || occ[0];
        let new_low = 1
            | if keep2 { 2 } else { 0 }
            | if keep4 { 4 } else { 0 }
            | if keep8 { 8 } else { 0 }
            | if keep10 { 0x10 } else { 0 };
        let new = (m & !0x1F) | new_low;
        revoked = m & !new & 0x1F;
        m = new;
    }
    let mut ach16 = false;
    if want_bottom {
        let s = sel(env, "achieveAlreadyUnlock");
        let d1: id = msg_send(env, (ui, s));
        let s = sel(env, "achievementStateRecord");
        let d2: id = msg_send(env, (gd, s));
        ach16 = dict_has(env, d1, 16, 0) || dict_has(env, d2, 16, 0x1000_0000);
        if ach16 || band.is_some() {
            m |= 0x100;
        }
    }

    let changed = m != orig;
    if changed {
        let s = sel(env, "setMapExtend:");
        let _: () = msg_send(env, (ui, s, m));
        if revoked & 0x10 != 0 {
            // endLoadMap 0x20224 已按旧值塞了雪桥占位、setBkg 0x3358a 已跳过挡路石头:本局就地还原。
            let s = sel(env, "snowBridge");
            let snow: id = msg_send(env, (om, s));
            if snow != nil {
                let s = sel(env, "removeAllObjects");
                let _: () = msg_send(env, (snow, s));
            }
            mapextend_restore_stone(env);
        }
    }
    // [2026-09-24 融合复核修] 原来只要 !online && mine && !marker 就写标记,连「证据缺失、本次跳过收回」
    //   也写 → 被污染的存档从此失去收回机会。改为跳过收回的那一次不写标记。
    if !online && mine && !marker && !revert_deferred {
        if revoked != 0 {
            // 先让游戏把对账结果落盘,再写标记:标记在、档没落盘时下次会跳过收回。
            let s = sel(env, "saveToLocal");
            let _: () = msg_send(env, (gd, s));
        }
        if let Err(e) = std::fs::write(mapextend_marker_path(), b"v0.0.7 mapExtend reconciled\n") {
            log!("[MOLECHEAT] mapExtend 对账标记写入失败:{e}");
        }
    }
    log!(
        "[MOLECHEAT] mapExtend 对账 {:#x} → {:#x} | 收回低位 {:#x}(已判:{}) | 证据 左桥{} 右桥{} 梯子{} 雪桥物件{} 底座占区{:?} | 下扩补回证据 成就16={} 下扩带物件={:?} | 标记{} 启动存档时间{:?} 自家{} 在线{}",
        orig,
        m,
        revoked,
        want_revert,
        has_left,
        has_right,
        has_ladder,
        snow_obj,
        occ,
        ach16,
        band,
        marker,
        boot_mtime,
        mine,
        online
    );
    changed
}

/// 收回雪桥后本局补回挡路石头:照抄 `-[VillageLayer setBkg]` 0x334c8~0x335a6(iPad 分支)。
fn mapextend_restore_stone(env: &mut Environment) {
    fn sel(env: &mut Environment, name: &str) -> SEL {
        env.objc.register_host_selector(name.to_string(), &mut env.mem)
    }
    let gm_cls = env.objc.get_known_class("GameManager", &mut env.mem);
    let s = sel(env, "sharedManager");
    let gm: id = msg_send(env, (gm_cls, s));
    if gm == nil {
        return;
    }
    let s = sel(env, "villageLayer");
    let vl: id = msg_send(env, (gm, s));
    if vl == nil {
        return;
    }
    let s = sel(env, "getChildByTag:");
    let old: id = msg_send(env, (vl, s, 0x63i32));
    if old != nil {
        return;
    }
    let dev_cls = env.objc.get_known_class("TMDevice", &mut env.mem);
    let s = sel(env, "sharedDevice");
    let dev: id = msg_send(env, (dev_cls, s));
    if dev == nil {
        return;
    }
    let s = sel(env, "isIpad");
    let ipad: bool = msg_send(env, (dev, s));
    let s = sel(env, "isRetinaDisplay");
    let retina: bool = msg_send(env, (dev, s));
    if !ipad && !retina {
        // iPhone 非 retina 在 setBkg 里走另一分支(0x3385a,stone@iphone.png),本移植是 iPad,不复刻。
        return;
    }
    let name = crate::frameworks::foundation::ns_string::from_rust_string(env, "stone.png".to_string());
    let sp_cls = env.objc.get_known_class("CCSprite", &mut env.mem);
    let s = sel(env, "spriteWithSpriteFrameName:");
    let sp: id = msg_send(env, (sp_cls, s, name));
    let s = sel(env, "release");
    let _: () = msg_send(env, (name, s));
    if sp == nil {
        return;
    }
    let s = sel(env, "setAnchorPoint:");
    let _: () = msg_send(env, (sp, s, CGPoint { x: 0.5, y: 1.0 }));
    let pos = if retina {
        CGPoint { x: 2000.0, y: 475.0 }
    } else {
        CGPoint { x: 4000.0, y: 950.0 }
    };
    let s = sel(env, "setPosition:");
    let _: () = msg_send(env, (sp, s, pos));
    let s = sel(env, "addChild:z:tag:");
    let _: () = msg_send(env, (vl, s, sp, 8i32, 0x63i32));
}

/// objc/messages.rs 进入 intercept 的总闸。
/// ★[深扫修 2026-09-11] #12 无条件返回 true。
///   根因:intercept 里除了作弊开关,还有不受任何开关控制、必须常驻的钩子——去广告(checkPromptForLoadingNewApp /
///   showMoreGame* / AutoPopZhongXinLayer)、NewSceneTimer getCurrentServerTime 离线时钟、在线登录链(米米号注入 /
///   逐帧取包 / 地图上传 / moleHudTick)、moleIslandTick 节拍、以及本次新增的 GameData loadUserInfoData 偏好兜底。
///   旧实现只看作弊开关,默认能为真全靠 FIX_DIVINE/ENTER_NEWISLANDS/ENABLE_NEWSCENE_ISLAND 三个默认开;玩家在菜单把
///   它们关掉(且没开别的作弊)后,CRACK_PATCHES_DIRTY 被 swap 回 false,此后 intercept 永远不再被调用,常驻钩子全部
///   静默失效(发行包都不设 MOLE_FIX_MAPEXTEND,必中)。
///   为什么直接返回 true 最稳:默认配置下它本来就恒真,零行为/零性能变化;热路径开销由 intercept_wants 的零分配粗筛兜住,
///   不靠这里省;逐项补条件的写法以后每加一个常驻钩子都要记得同步,漏一个就复发。保留函数签名,调用方(messages.rs)不用改。
pub fn any_enabled() -> bool {
    true
}

// 曾有 any_cheat_toggle_on(旧总闸开关清单),因 any_enabled 已恒真、全仓零引用而删除,勿复活。

/// [扫描修 2026-09-15] F10-8 调试悬浮窗开关:默认【关】,MOLE_HUD 设为非 "0" 才开(只解析一次)。
/// 根因:以前 `unwrap_or(true)` 出厂即开,在线进 state 7 后每秒 24+ 次跨宿主 msg_send 外加一个泄漏串,
///   而 CCLabelTTF 文字至今不可见 = 纯开销。两个联网 .command 启动器的 MOLE_HUD 默认值也已同步改为 0。
fn hud_enabled() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("MOLE_HUD").map(|v| v != "0").unwrap_or(false))
}

/// Intercept a `[class sel ...]` message. Returns `true` if fully handled (the
/// caller must `return` without dispatching); `false` to let the real method
/// run (possibly with an argument register tweaked in place).
/// Schedule one HUD refresh ~1s out via performSelector:afterDelay: (run-loop perform phase). The
/// moleHudTick intercept runs update_debug_hud then calls this again, forming a 1s repeating timer
/// that lives entirely OUTSIDE the drawScene frame stack (so it never starves the run-loop / drops
/// the cf_stream Open event the way per-frame drawScene-stack msg_sends did).
fn schedule_hud_tick(env: &mut Environment) {
    let gm_cls = env.objc.get_known_class("GameManager", &mut env.mem);
    let smgr = env
        .objc
        .register_host_selector("sharedManager".to_string(), &mut env.mem);
    let gm: id = msg_send(env, (gm_cls, smgr));
    if gm == nil {
        return;
    }
    let tick = env
        .objc
        .register_host_selector("moleHudTick".to_string(), &mut env.mem);
    let perform = env.objc.register_host_selector(
        "performSelector:withObject:afterDelay:".to_string(),
        &mut env.mem,
    );
    let _: () = msg_send(env, (gm, perform, tick, nil, 1.0f64));
}

/// Draw/refresh the debug HUD overlay (connection state / RTT / packet counters) over whatever
/// scene is running. Mirrors the game's own HUD idiom (a CCLabelTTF on a CCLayer added to the
/// running scene at a high z; cf. TestLayer@0x1444a0). It self-heals across scene swaps: if the
/// tagged layer is gone (scene changed) it rebuilds, otherwise it just updates the label text.
/// 默认关,MOLE_HUD=1(非 "0")才开。armv7 ObjC ABI: float args to objc_msgSend are raw f32 bit
/// patterns in core registers; CGPoint = two consecutive 32-bit slots.
fn update_debug_hud(env: &mut Environment, mimi: u32) {
    // [扫描修 2026-09-15] F10-8 以前每个 1s 节拍都 std::env::var 一次;改读缓存。
    if !hud_enabled() {
        return;
    }
    let dir_cls = env.objc.get_known_class("CCDirector", &mut env.mem);
    let shared_dir = env
        .objc
        .register_host_selector("sharedDirector".to_string(), &mut env.mem);
    let dir: id = msg_send(env, (dir_cls, shared_dir));
    if dir == nil {
        return;
    }
    let running = env
        .objc
        .register_host_selector("runningScene".to_string(), &mut env.mem);
    let scene: id = msg_send(env, (dir, running));
    if scene == nil {
        return;
    }
    let nm_cls = env.objc.get_known_class("NetworkManager", &mut env.mem);
    let shared = env
        .objc
        .register_host_selector("sharedInstance".to_string(), &mut env.mem);
    let nm: id = msg_send(env, (nm_cls, shared));
    let state: i32 = if nm == nil {
        -1
    } else {
        let st = env.objc.register_host_selector("state".to_string(), &mut env.mem);
        msg_send(env, (nm, st))
    };
    let state_label = match state {
        0 => "空闲",
        1 => "连接中",
        2 => "请求连接",
        4 => "已连接",
        6 => "发送中",
        7 => "在线就绪",
        8 => "错误/断开",
        9 => "登录完成",
        _ => "?",
    };
    let sent = PKTS_SENT.load(O);
    let recv = PKTS_RECV.load(O);
    let rtt = LAST_RTT_MS.load(O);
    let pending = sent.saturating_sub(recv);
    // SAFE to read here: the HUD runs in the run-loop perform phase (the moleHudTick timer), NOT in
    // the packet-handler critical path, so these msg_sends can't clobber any in-flight method's args.
    // count: did the 1001 map unarchive (gzipInflate→NSKeyedUnarchiver) into a non-empty dict?
    // byte_B409B0: did the native 1234-reply handler set the fresh-login flag (the village-branch gate)?
    let map_count: i64 = {
        let gd_cls = env.objc.get_known_class("GameData", &mut env.mem);
        let gd: id = msg_send(env, (gd_cls, shared));
        let rmd: id = if gd == nil {
            nil
        } else {
            let s = env
                .objc
                .register_host_selector("remoteMapData".to_string(), &mut env.mem);
            msg_send(env, (gd, s))
        };
        let md: id = if rmd == nil {
            nil
        } else {
            let s = env
                .objc
                .register_host_selector("mapdata".to_string(), &mut env.mem);
            msg_send(env, (rmd, s))
        };
        if md == nil {
            -1
        } else {
            let dc = env.objc.get_known_class("NSDictionary", &mut env.mem);
            let ik = env
                .objc
                .register_host_selector("isKindOfClass:".to_string(), &mut env.mem);
            let isd: bool = msg_send(env, (md, ik, dc));
            if isd {
                let c = env
                    .objc
                    .register_host_selector("count".to_string(), &mut env.mem);
                let n: u32 = msg_send(env, (md, c));
                n as i64
            } else {
                -2
            }
        }
    };
    let b409: u8 = env.mem.read(crate::mem::ConstPtr::<u8>::from_bits(0xb409b0));
    // Which scene is actually on screen? -1 dir nil / -2 scene nil / 0 = NOT InGameScene (still title)
    // / 1 = InGameScene (village transitioned). Distinguishes "replaceScene didn't switch" from
    // "switched but InGameScene renders nothing".
    let scene_is_ingame: i32 = {
        let cd = env.objc.get_known_class("CCDirector", &mut env.mem);
        let sdir = env
            .objc
            .register_host_selector("sharedDirector".to_string(), &mut env.mem);
        let dir: id = msg_send(env, (cd, sdir));
        if dir == nil {
            -1
        } else {
            let rss = env
                .objc
                .register_host_selector("runningScene".to_string(), &mut env.mem);
            let scene: id = msg_send(env, (dir, rss));
            if scene == nil {
                -2
            } else {
                let igc = env.objc.get_known_class("InGameScene", &mut env.mem);
                let ik = env
                    .objc
                    .register_host_selector("isKindOfClass:".to_string(), &mut env.mem);
                let isig: bool = msg_send(env, (scene, ik, igc));
                if isig {
                    1
                } else {
                    0
                }
            }
        }
    };
    if LAST_MAP_COUNT.swap(map_count as i32, O) != map_count as i32 {
        log!(
            "[MOLECHEAT] 在线诊断(HUD,安全): remoteMapData.mapdata.count={} byte_B409B0={} runningScene_isInGame={}",
            map_count,
            b409,
            scene_is_ingame
        );
    }
    let text = format!(
        "[摩尔私服 DEBUG]\n米米号 {}\n状态 {} ({})\n延迟 {} ms\n发包 {}  收包 {}\n在途/丢 {}\n地图 {}  B409 {}",
        mimi, state_label, state, rtt, sent, recv, pending, map_count, b409
    );
    let ns_text = crate::frameworks::foundation::ns_string::from_rust_string(env, text);
    let get_tag = env
        .objc
        .register_host_selector("getChildByTag:".to_string(), &mut env.mem);
    let set_str = env
        .objc
        .register_host_selector("setString:".to_string(), &mut env.mem);
    let hud: id = msg_send(env, (scene, get_tag, 9000i32));
    if hud != nil {
        let lbl: id = msg_send(env, (hud, get_tag, 9001i32));
        if lbl != nil {
            let _: () = msg_send(env, (lbl, set_str, ns_text));
        }
        // [扫描修 2026-09-15] F10-7 -[CCLabelTTF setString:]@0x2ccde0 对参数 copy 后自存,不持有我们的 +1 → 释放。
        release(env, ns_text);
        return;
    }
    // Build it: a CCLayer holding one multi-line CCLabelTTF, anchored bottom-left.
    let set_tag = env
        .objc
        .register_host_selector("setTag:".to_string(), &mut env.mem);
    let node = env
        .objc
        .register_host_selector("node".to_string(), &mut env.mem);
    let layer_cls = env.objc.get_known_class("CCLayer", &mut env.mem);
    let hud: id = msg_send(env, (layer_cls, node));
    if hud == nil {
        release(env, ns_text); // [扫描修 2026-09-15] F10-7
        return;
    }
    let _: () = msg_send(env, (hud, set_tag, 9000i32));
    let lbl_cls = env.objc.get_known_class("CCLabelTTF", &mut env.mem);
    // [扫描修 2026-09-15] F10-7 字体名是固定串 → get_static_str(原 from_rust_string 的 +1 从不释放)。
    let font = crate::frameworks::foundation::ns_string::get_static_str(env, "Times New Roman");
    let label_with = env.objc.register_host_selector(
        "labelWithString:fontName:fontSize:".to_string(),
        &mut env.mem,
    );
    let lbl: id = msg_send(env, (lbl_cls, label_with, ns_text, font, 18.0f32.to_bits()));
    // [扫描修 2026-09-15] F10-7 initWithString:fontName:fontSize:@0x2ccd1c 内部 setString: 会 copy 文本 → 此后不再用 ns_text,释放 +1。
    release(env, ns_text);
    if lbl == nil {
        return;
    }
    let set_anchor = env
        .objc
        .register_host_selector("setAnchorPoint:".to_string(), &mut env.mem);
    let _: () = msg_send(env, (lbl, set_anchor, 0u32, 0u32)); // (0,0) = bottom-left
    let set_pos = env
        .objc
        .register_host_selector("setPosition:".to_string(), &mut env.mem);
    let _: () = msg_send(env, (lbl, set_pos, 8.0f32.to_bits(), 8.0f32.to_bits()));
    let set_color = env
        .objc
        .register_host_selector("setColor:".to_string(), &mut env.mem);
    let _: () = msg_send(env, (lbl, set_color, 0x00_FF00u32)); // green ccColor3B
    let _: () = msg_send(env, (lbl, set_tag, 9001i32));
    let add_child = env
        .objc
        .register_host_selector("addChild:".to_string(), &mut env.mem);
    let _: () = msg_send(env, (hud, add_child, lbl));
    let add_child_z = env
        .objc
        .register_host_selector("addChild:z:".to_string(), &mut env.mem);
    let _: () = msg_send(env, (scene, add_child_z, hud, 99_999i32));
    log!("[MOLECHEAT] 调试悬浮窗已创建(默认关,MOLE_HUD=1 开启)");
}

/// [MoleWorld iOS perf · 点好友卡死根治] 单个 AnimPlayer 两次「重画」之间的最小 host 墙钟间隔
/// (≈15fps/头像)。用【host 时间】而非 curFrame 判据 → 对解释器单帧耗时免疫(dt 死亡螺旋里
/// curFrame 每帧都变也不会让它疯狂重建)。测试可用 MOLE_ANIM_MIN_INTERVAL_MS 覆盖。
#[cfg_attr(
    not(any(target_os = "ios", feature = "cpu_interpreter")),
    allow(dead_code)
)]
const ANIM_REBUILD_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_millis(66);
/// [MoleWorld iOS perf] 单个 drawScene 帧内【真重建总数】的硬上限(首建与重画共用一个计数)。这是防冻结的
/// 关键:无论好友村有多少头像、dt 多大,一帧最多重建这么多个,其余留到后续帧摊销 → drawScene 必然快速返回、
/// 必然出帧。每帧在 drawScene 入口复位。测试可用 MOLE_ANIM_BUDGET 覆盖(模拟慢机)。
#[cfg_attr(
    not(any(target_os = "ios", feature = "cpu_interpreter")),
    allow(dead_code)
)]
const ANIM_REBUILD_BUDGET_PER_FRAME: u32 = 16;
/// [2026-10-15 隐形 P0] 运行时读取的 ivar 偏移槽(游戏二进制的 _OBJC_IVAR_ 变量,值是 touchHLE 非脆弱 ivar 修正后的
/// 真实偏移;读到 0 或离谱值时退回括号里的静态偏移)。
#[cfg_attr(not(any(target_os = "ios", feature = "cpu_interpreter")), allow(dead_code))]
const ANIM_SLOT_CCNODE_CHILDREN: (u32, u32) = (0xb06ee4, 208); // CCNode.children_(CCArray*,延迟创建,可为 nil)
#[cfg_attr(not(any(target_os = "ios", feature = "cpu_interpreter")), allow(dead_code))]
const ANIM_SLOT_CCARRAY_DATA: (u32, u32) = (0xb073d8, 4); // CCArray.data → ccArray{num@0,max@4,arr@8}
#[cfg_attr(not(any(target_os = "ios", feature = "cpu_interpreter")), allow(dead_code))]
const ANIM_SLOT_CCSPRITE_TEXTURE: (u32, u32) = (0xb07128, 264); // CCSprite.texture_
#[cfg_attr(not(any(target_os = "ios", feature = "cpu_interpreter")), allow(dead_code))]
const ANIM_SLOT_CCSPRITE_OPACITY: (u32, u32) = (0xb070d8, 420); // CCSprite.opacity_,紧跟 color_ 三字节

/// [2026-10-15 隐形 P0] 决定一次 render 能不能跳过所看的状态:AnimPlayer 的 m_parent@64 / curAnim@24 / curFrame@28 /
/// curFlags@16 / sprite(ASprite)@20 / m_BatchNode@60 / posX@8 / posY@12,加上 m_parent 的 opacity_+color_(4 字节一起读)。
/// posX/posY 是 render 传给 PaintAFrame 的坐标(0x20f3c6 / 0x20f3ec):NPC/摩尔复用已有实例只换位置重播时(-[NpcAnimation
/// playASpriteAnimation…] 0xde0f6、-[MoleAnimation …] 0x38cba setPosX:posY:,同一动画 setAnim: 0x20f0fc 直接返回不动帧),
/// 不进快照的话目标精灵会停在旧位置。
/// 透明度与颜色只在重建时由 PaintModule(0x20d0fa-0x20d170)复制给模块精灵,不进快照的话,移动模式(MoveLayer 模式 3
/// 把物品调成 0x404040/0x40,退出再调回)里重建过的静止物品退出后会一直停在半透明灰色。
#[cfg_attr(not(any(target_os = "ios", feature = "cpu_interpreter")), allow(dead_code))]
#[derive(Clone, Copy, PartialEq, Eq)]
struct AnimSnap {
    parent: u32,
    anim: u32,
    frame: u32,
    flags: u32,
    sprite: u32,
    batch: u32,
    pos_x: u32,
    pos_y: u32,
    tint: u32,
}

#[cfg_attr(not(any(target_os = "ios", feature = "cpu_interpreter")), allow(dead_code))]
struct AnimSnapEntry {
    /// 上次【本对象】被放行真重建时的状态。
    snap: AnimSnap,
    /// 上次真重建的 host 时刻。
    last: Instant,
}

/// [2026-10-15 隐形 P0] 每帧的重建调度状态(drawScene 入口由 [anim_render_reset_frame_budget] 结算并复位)。
#[cfg_attr(not(any(target_os = "ios", feature = "cpu_interpreter")), allow(dead_code))]
#[derive(Default)]
struct AnimFrameState {
    /// 本帧已放行的真重建总数(首建 + 重画),不超过 [anim_cap]。
    used: u32,
    /// 本帧重画最多可用 = 上限 − 给首建预留的名额(上一帧首建被挡多少就预留多少)。
    redraw_quota: u32,
    redraw_used: u32,
    /// 本帧首建被挡次数,下一帧据此预留名额。
    first_denied: u32,
    /// 公平门槛:None = 不限;Some(t) = 本帧重画只放行「上次重建时刻 ≤ t」的对象(上一帧想重画的对象里最久没重画的
    /// 前 redraw_quota 个)。时刻为 None 表示表里没有记录,视为最久。
    redraw_limit: Option<Option<Instant>>,
    /// 本帧所有想重画的对象的上次重建时刻(含被挡的),下一帧据此算门槛。
    redraw_wants: Vec<Option<Instant>>,
    diag_frames: u32,
    diag_rebuilds: u32,
    diag_max: u32,
    diag_first: u32,
    diag_first_denied: u32,
    diag_redraw: u32,
    diag_redraw_denied: u32,
}

thread_local! {
    /// [MoleWorld iOS perf · 点好友卡死根治] 每个 AnimPlayer(按指针)上次真重建时的状态与时刻,见 [anim_render_should_skip]。
    /// [2026-10-15 隐形 P0] 新 AnimPlayer 初始化时由 [anim_render_forget] 清掉同地址旧对象留下的表项。
    static ANIM_RENDER_SNAP: RefCell<HashMap<u32, AnimSnapEntry>> = RefCell::new(HashMap::new());
    static ANIM_FRAME: RefCell<AnimFrameState> = RefCell::new(AnimFrameState::default());
    /// (children, data, texture, opacity) 的实际偏移,首次用到时从槽里读一次。
    static ANIM_OFFS: Cell<Option<(u32, u32, u32, u32)>> = const { Cell::new(None) };
}

#[cfg_attr(not(any(target_os = "ios", feature = "cpu_interpreter")), allow(dead_code))]
fn anim_diag() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var_os("MOLE_ANIM_DIAG").is_some())
}

#[cfg_attr(not(any(target_os = "ios", feature = "cpu_interpreter")), allow(dead_code))]
fn anim_cap() -> u32 {
    static V: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("MOLE_ANIM_BUDGET")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(ANIM_REBUILD_BUDGET_PER_FRAME)
    })
}

#[cfg_attr(not(any(target_os = "ios", feature = "cpu_interpreter")), allow(dead_code))]
fn anim_min_interval() -> std::time::Duration {
    static V: std::sync::OnceLock<std::time::Duration> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("MOLE_ANIM_MIN_INTERVAL_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(std::time::Duration::from_millis)
            .unwrap_or(ANIM_REBUILD_MIN_INTERVAL)
    })
}

/// [MoleWorld iOS perf] 每帧(drawScene 入口)结算上一帧、复位本帧的重建调度。由 objc/messages.rs 在派发
/// `-[CCDirector drawScene]` 时调用,早于本帧的 updateTick→render 遍历。
#[cfg_attr(
    not(any(target_os = "ios", feature = "cpu_interpreter")),
    allow(dead_code)
)]
pub fn anim_render_reset_frame_budget() {
    let cap = anim_cap();
    let table_len = if anim_diag() {
        ANIM_RENDER_SNAP.with(|m| m.borrow().len())
    } else {
        0
    };
    ANIM_FRAME.with(|f| {
        let mut f = f.borrow_mut();
        if anim_diag() {
            f.diag_frames += 1;
            f.diag_rebuilds += f.used;
            f.diag_max = f.diag_max.max(f.used);
            if f.diag_frames >= 300 {
                log!(
                    "[ANIM] 近 {} 帧:真重建 {} 次(单帧最多 {},上限 {}),首建 {} / 被挡 {},重画 {} / 被挡 {},快照表 {} 项",
                    f.diag_frames,
                    f.diag_rebuilds,
                    f.diag_max,
                    cap,
                    f.diag_first,
                    f.diag_first_denied,
                    f.diag_redraw,
                    f.diag_redraw_denied,
                    table_len
                );
                f.diag_frames = 0;
                f.diag_rebuilds = 0;
                f.diag_max = 0;
                f.diag_first = 0;
                f.diag_first_denied = 0;
                f.diag_redraw = 0;
                f.diag_redraw_denied = 0;
            }
        }
        let reserve = f.first_denied.min(cap);
        let quota = cap - reserve;
        let mut wants = std::mem::take(&mut f.redraw_wants);
        f.redraw_limit = if quota == 0 || wants.len() <= quota as usize {
            None
        } else {
            let (_, nth, _) = wants.select_nth_unstable(quota as usize - 1);
            Some(*nth)
        };
        wants.clear();
        f.redraw_wants = wants;
        f.used = 0;
        f.redraw_used = 0;
        f.redraw_quota = quota;
        f.first_denied = 0;
    });
}

/// [2026-10-15 隐形 P0] -[AnimPlayer initAnimPlayer:batchNode:parent:posX:posY:]@0x20edd4 派发前调用(messages.rs):
/// 这个地址上的快照属于已释放的旧对象,清掉。touchHLE 的分配器同尺寸后进先出复用(AnimPlayer 80 字节块、CCSprite 480),
/// -[StableAnimation playASpriteAnimation…] 先在 0xf8cb0 拆旧批节点、0xf8ce0 stopASAnimation 释放旧实例,紧接着
/// 0xf8d4a 新建;新 AnimPlayer 与新 m_parent 落在旧地址、又从第 0 帧开始时,快照与旧的完全一样。
#[cfg_attr(
    not(any(target_os = "ios", feature = "cpu_interpreter")),
    allow(dead_code)
)]
pub fn anim_render_forget(receiver: id) {
    let base = receiver.to_bits();
    ANIM_RENDER_SNAP.with(|m| {
        m.borrow_mut().remove(&base);
    });
}

#[cfg_attr(not(any(target_os = "ios", feature = "cpu_interpreter")), allow(dead_code))]
fn anim_offs(env: &Environment) -> (u32, u32, u32, u32) {
    ANIM_OFFS.with(|c| {
        if let Some(v) = c.get() {
            return v;
        }
        let rd = |(slot, fallback): (u32, u32)| {
            let v: u32 = env.mem.read(ConstPtr::<u32>::from_bits(slot));
            if v != 0 && v < 0x1000 {
                v
            } else {
                fallback
            }
        };
        let v = (
            rd(ANIM_SLOT_CCNODE_CHILDREN),
            rd(ANIM_SLOT_CCARRAY_DATA),
            rd(ANIM_SLOT_CCSPRITE_TEXTURE),
            rd(ANIM_SLOT_CCSPRITE_OPACITY),
        );
        c.set(Some(v));
        v
    })
}

/// [2026-10-15 隐形 P0] 指针是否指向一个活着的 ObjC 对象(在 touchHLE 对象表里)。m_parent 是 AnimPlayer 不持有的弱引用,
/// 读它之前先确认,绝不在可能悬空的指针上往下读(空页读取会 panic)。
#[cfg_attr(not(any(target_os = "ios", feature = "cpu_interpreter")), allow(dead_code))]
fn anim_obj_live(env: &Environment, p: u32) -> bool {
    p >= env.mem.null_segment_size() && p % 4 == 0 && env.objc.get_host_object(Ptr::from_bits(p)).is_some()
}

/// [2026-10-15 隐形 P0] 承载节点上现在有没有画面。None = 指针不可靠,调用方按「不跳过」处理(照原版真 render)。
/// 动态物品没有静态底图兜底:-[StableAnimation addAnimation:finish:] 在 0xf5bfc-0xf5c08 把物品本体精灵 setOpacity:0,
/// 能看见的只有 render 建出来的东西。
/// - 路径 B(isModuleCacheFrame@68 == 0,建筑/装饰/商店图标/摆放物/动物):m_parent 是 [CCSprite spriteWithBatchNode:rect:
///   CGRectZero](0x20e622),模块精灵在 PaintModule 0x20d1b2 addChild 到它下面 → 数 m_parent.children_ 的 num。
///   不能数 m_BatchNode 的子节点:m_parent 自己就是它的子节点(0x20e72a),恒 ≥ 1。
/// - 路径 A(isModuleCacheFrame == 1,NPC/摩尔,m_BatchNode 为 nil):只对目标精灵 setDisplayFrame:(0x20d066),
///   目标精灵 init 时 setTexture:nil(0x2e0bec)→ texture_ 为 nil 即从未画过。
#[cfg_attr(not(any(target_os = "ios", feature = "cpu_interpreter")), allow(dead_code))]
fn anim_container_empty(env: &Environment, m_parent: u32, path_a: bool) -> Option<bool> {
    if !anim_obj_live(env, m_parent) {
        return None;
    }
    let (off_children, off_data, off_texture, _) = anim_offs(env);
    if path_a {
        let texture: u32 = env.mem.read(ConstPtr::<u32>::from_bits(m_parent + off_texture));
        return Some(texture == 0);
    }
    let children: u32 = env.mem.read(ConstPtr::<u32>::from_bits(m_parent + off_children));
    if children == 0 {
        return Some(true);
    }
    if !anim_obj_live(env, children) {
        return None;
    }
    let data: u32 = env.mem.read(ConstPtr::<u32>::from_bits(children + off_data));
    if data == 0 {
        return Some(true);
    }
    if data < env.mem.null_segment_size() || data % 4 != 0 {
        return None;
    }
    let num: u32 = env.mem.read(ConstPtr::<u32>::from_bits(data));
    Some(num == 0)
}

/// [MoleWorld iOS perf] 跳过冗余的每帧动画重建(★"点好友卡死"根治)。
///
/// 真因(IDA RE 5.5.0 armv7 + 影子调用栈交叉印证):每帧 `-[AnimManager updateTick:]`(0x20f9b0)
/// 对 m_AnimInstList 里**每个** AnimInstance 无条件发 `render` → `-[AnimPlayer render]`(0x20f2f4)
/// → `-[ASprite PaintAFrame…]`(0x20c894):先清空再为该帧每个 module 新建一个 CCSprite。好友村里几十个
/// 好友头像 → 每帧 alloc/init/dealloc 数百个 CCSprite + 数千次 objc_msgSend。JIT 桌面无感;**无 JIT 的
/// iOS 解释器上单帧 drawScene 跑不完 = 从不出帧 = 点好友卡死**。而绝大多数重建是冗余的:动画帧每秒才推进
/// 几次,render 却每显示帧都重建一份一模一样的 sprite。本函数返回 `true` 让 messages.rs 直接 `return` 不派发
/// 真 IMP(=跳过整次重建),`false` 则放行真重建。
///
/// [2026-10-15 隐形 P0] 改写调度,修「iOS 上摆放多个物品后动态物品/NPC/商店图标隐形」:
/// 旧版每帧 16 个名额按 m_AnimInstList 的顺序先到先得(-[AnimManager addAsprite:] 0x20fd74 addObject: 追加到表尾,
/// updateTick: 0x20fbe8 起从表头正序发 render),新实例没有快照也要抢名额,抢不到不留记录。表头是进村就建好、持续
/// 播放的动画,真机解释器一帧常超过 66ms(节流②不再错峰),每帧都有资格重画、先吃光名额 → 表尾从没画过的实例
/// (新摆的动态物品、商店预览、后出现的 NPC/动物/工人)永远拿不到第一次重建;动态物品本体透明(见上),于是整件
/// 隐形。摆得越多,抢名额的越多。另一条:快照按地址作键、释放不清,复用旧地址的新实例第一帧就被规则①误判为未变。
/// 新规则(单帧真重建总数仍封顶 [anim_cap],不放宽卡死保护):
///   ① 状态与【本对象】上次被放行时完全相同 → 跳过(含它自己画出的合法空帧)。
///   ② 承载节点上没有画面(从没画过,或状态变了而当前为空)→ 走「首建」:不受节流,优先占名额;上一帧首建被挡几个,
///      这一帧就给首建预留几个名额(先保证看得见,再保证动起来)。
///   ③ 有画面、状态变了:距本对象上次重建 < [anim_min_interval] → 跳过;否则走「重画」:只能用上限减去预留后的名额,
///      并且按公平门槛只放行上一帧想重画的对象里最久没重画的那些,不再按表序先到先得。
/// 新 AnimPlayer 初始化时清掉同地址的旧表项([anim_render_forget])。读 m_parent 前确认它是活对象。
///
/// AnimPlayer ivar 偏移(IDA `_OBJC_IVAR_$_AnimPlayer.*`,5.5.0,父类 NSObject 不受 fixup 影响):m_pause@4 curFlags@16
/// sprite@20 curAnim@24 curFrame@28 m_BatchNode@60 m_parent@64 isModuleCacheFrame@68。
///
/// [同步 iOS 2026-09-24] 只在无 JIT 构建(iOS / cpu_interpreter 解释器后端)生效,与 messages.rs 调用点的
/// `#[cfg(any(target_os = "ios", feature = "cpu_interpreter"))]` 同一口径;默认桌面(JIT)构建恒返回 false(一律放行
/// 真 render)。函数本身各平台都在,main 线没有调用点,两条线这一段逐字同步。
#[cfg_attr(
    not(any(target_os = "ios", feature = "cpu_interpreter")),
    allow(dead_code)
)]
pub fn anim_render_should_skip(env: &mut Environment, receiver: id) -> bool {
    if !cfg!(any(target_os = "ios", feature = "cpu_interpreter")) {
        return false;
    }
    let base = receiver.to_bits();
    if base == 0 {
        return false;
    }
    let rd = |env: &Environment, off: u32| -> u32 { env.mem.read(ConstPtr::<u32>::from_bits(base + off)) };
    let m_pause: u8 = env.mem.read(ConstPtr::<u8>::from_bits(base + 4));
    let cur_anim = rd(env, 24);
    let m_parent = rd(env, 64);
    // 镜像 -[AnimPlayer render] 自身的前置守卫(0x20f30c / 0x20f322 / 0x20f33a):暂停 / 无动画 / 无父节点时,真 render
    // 本就只做廉价 early-return、不建任何 sprite —— 放行让它自己跑(不跳、不记)。
    if m_pause != 0 || (cur_anim as i32) < 0 || m_parent == 0 {
        return false;
    }
    let path_a: u8 = env.mem.read(ConstPtr::<u8>::from_bits(base + 68));
    let Some(empty) = anim_container_empty(env, m_parent, path_a != 0) else {
        return false;
    };
    let (_, _, _, off_opacity) = anim_offs(env);
    let snap = AnimSnap {
        parent: m_parent,
        anim: cur_anim,
        frame: rd(env, 28),
        flags: rd(env, 16),
        sprite: rd(env, 20),
        batch: rd(env, 60),
        pos_x: rd(env, 8),
        pos_y: rd(env, 12),
        tint: env.mem.read(ConstPtr::<u32>::from_bits(m_parent + off_opacity)),
    };
    let now = Instant::now();
    let min_interval = anim_min_interval();
    #[derive(Clone, Copy)]
    enum Lane {
        First,
        Redraw(Option<Instant>),
    }
    let lane = ANIM_RENDER_SNAP.with(|m| {
        let mut map = m.borrow_mut();
        // 跨场景累积的死指针上限保护(正常情况下 init 时已清旧项):超阈值清空,之后各对象按「无记录」重画一次,无害。
        if map.len() >= 8192 {
            map.clear();
        }
        match map.get(&base) {
            Some(e) if e.snap == snap => None, // ① 同状态 → 跳过
            // 有记录、容器为空:换了承载节点/ASprite/批节点的才算没画过,走首建;同一套节点上为空只说明上一次画的这一帧
            // 本身是空帧(PaintFrame 0x20ca68 模块数为 0 等),按普通重画走节流与公平门槛,不占首建预留。
            Some(e)
                if empty
                    && (e.snap.parent != snap.parent
                        || e.snap.batch != snap.batch
                        || e.snap.sprite != snap.sprite) =>
            {
                Some(Lane::First)
            }
            Some(e) if now.duration_since(e.last) < min_interval => None, // ③ 节流
            Some(e) => Some(Lane::Redraw(Some(e.last))),
            None if empty => Some(Lane::First),
            None => Some(Lane::Redraw(None)),
        }
    });
    let Some(lane) = lane else {
        return true;
    };
    let cap = anim_cap();
    let granted = ANIM_FRAME.with(|f| {
        let mut f = f.borrow_mut();
        match lane {
            Lane::First => {
                if f.used < cap {
                    f.used += 1;
                    f.diag_first = f.diag_first.wrapping_add(1);
                    true
                } else {
                    f.first_denied += 1;
                    f.diag_first_denied = f.diag_first_denied.wrapping_add(1);
                    false
                }
            }
            Lane::Redraw(last) => {
                let fair = match f.redraw_limit {
                    None => true,
                    Some(limit) => last <= limit,
                };
                let ok = fair && f.redraw_used < f.redraw_quota && f.used < cap;
                // 放行的按「现在」记入(它刚重画过),下一帧的门槛才会落到最久没重画、这一帧又被挡的那些上。
                f.redraw_wants.push(if ok { Some(now) } else { last });
                if ok {
                    f.redraw_used += 1;
                    f.used += 1;
                    f.diag_redraw = f.diag_redraw.wrapping_add(1);
                } else {
                    f.diag_redraw_denied = f.diag_redraw_denied.wrapping_add(1);
                }
                ok
            }
        }
    });
    if !granted {
        return true; // 名额不够 → 跳过,留到下一帧(不写快照)
    }
    ANIM_RENDER_SNAP.with(|m| {
        m.borrow_mut().insert(base, AnimSnapEntry { snap, last: now });
    });
    false // 真重建
}

// [同步 iOS 2026-09-24] iOS 分支 91eb00f 在这里有 is_intercept_sel(把 intercept 里出现的选择子预注册成 SEL 指针集合,
//   每条消息做整数二分,不在集合里就跳过字符串化)。它和下面 main 的 intercept_wants 是同一件事的两版实现(都为「每条消息
//   不再堆分配两个 String、99% 的消息不进 intercept」),合并取 main 这版、不再保留 is_intercept_sel,原因:
//   ① 只按选择子的精确集合没法覆盖 main 新增的按前缀/后缀匹配的臂(岛上置脏的 NewSceneUserInfoData set*/add*、
//     NewSceneData *InNewScene:,去广告的 showMoreGame*),拿它做前置筛会把这些钩子静默挡掉(岛档不落盘);
//   ② intercept_wants 同样零分配(借用 &str),且已接入 mole_dev / mole_items / mole_activity 的 wants 和按开关门控的选择子;
//   ③ 两份清单并存要双份维护,漏一个就静默失效(iOS 注释里记着 2026-09-05 黄金岛卡死就是漏收)。
//   messages.rs 请以 intercept_wants 作为唯一粗筛。

/// 热路径粗筛(P0-B):这条消息的 class 或【不绑定 class 的】sel 是否【可能】被 intercept() 命中。
/// 游戏每帧约 16000 次 objc_msgSend 都过这里(any_enabled() 恒真),让 99% 不相关的消息在进
/// intercept(及其两次 to_string 堆分配 + 长比较链)之前就 return false。命中的少数才付出代价。
///
/// ⚠️【不变量——改 intercept() 时必须同步维护,漏一个 → release 下那个 hook 静默失效、破坏游戏】:
///   · CLASSES 必须含 intercept() 里每一个 `class == "X"` 与 `match (class,sel)` 臂里的 X;
///   · SELS 必须含每一个【不绑定具体 class】的 sel(裸 `if sel == "Y"`、`(_, "Y")` 通配臂);
///   · [扫描修 2026-09-15] F10-2 新增第三类「受模式门控的 sel」:intercept 里本身就带 `&& ui43_mode()` 的裸 sel
///     (winSize/onEnter/addChild:*)只在 ui43_mode() 为真时放行,写在下面单独一组;以后给 intercept 加
///     "某模式开才生效"的裸 sel 钩子,也要照此同步门控,别漏进无条件 SELS(白付两次堆分配 + 长比较链);
///   · 集成的 mole_dev / mole_items / mole_activity 各自的 wants 在末尾 OR 进来,由各模块自己维护。
///   class-pinned 的 sel 不必进 SELS——它的 class 已在 CLASSES 里兜住。
///   · [2026-12-24 第二十轮] 看开关、看状态的条件一律写成 `gate(|| …)`(见 wants_impl),派发缓存靠它判断「永远不会拦」。
/// 当前列表 = 对 intercept 全函数体(1614+)穷举 grep `class ==` / `("X",` / 裸 `sel ==` / `(_,`
/// + 对抗式复查(missed_classes=[])得出(2026-06 性能优化)。
#[inline]
pub fn intercept_wants(class: &str, sel: &str) -> bool {
    wants_impl::<false>(class, sel)
}

/// [2026-12-24 第二十轮] 粗筛的上界:把所有开关都当成开着,问这条消息【有没有可能】进 [intercept]。为假 = 不管开关怎么变
/// 都不会被拦,消息派发缓存(objc::messages 的 MessageCache)据此让它整段跳过钩子。结果只由类名和选择子决定。
pub fn intercept_ever_wants(class: &str, sel: &str) -> bool {
    wants_impl::<true>(class, sel)
}

/// ⚠️ 凡是看开关、看状态的条件都必须写成 `gate(|| 开关)`:EVER 为真时恒真。漏写的话,消息第一次派发时开关关着,
/// 缓存就会认定它永远不用拦,之后再打开开关也不生效(MOLE_MSGCACHE_CHECK=1 会在日志里报出来)。
#[inline]
fn wants_impl<const EVER: bool>(class: &str, sel: &str) -> bool {
    let gate = |on: fn() -> bool| EVER || on();
    matches!(
        class,
        "AsyncSocket"
            | "Building"
            | "Farm"
            // [深扫修 2026-09-11] #11 Farm 的两个子类(运行时类名不沿父类链):永不枯萎/作物瞬熟要覆盖花圃、果树
            | "FlowerFarm"
            | "FruitFarm"
            | "GameManager"
            | "HolidayVillageLayer"
            | "LoadingHoliday"
            | "LoadingLayer"
            | "MVPacketHeader"
            | "MainMenuScene"
            | "NetworkManager"
            | "NewSceneApartment"
            | "SeabedSeekingTreasureMainLayer"
            | "TMADataManager"
            | "TMAHttpManager"
            | "TMA_ASIFormDataRequest"
            | "TMA_ASIHTTPRequest"
            | "TMA_ASINetworkQueue"
            | "TMA_SSKeychain"
            | "TaomeeGetServerIpListManager"
            | "TaomeeUserInfo"
            | "UserInfoData"
            | "AchievementControl"
            | "AchievementItems"
            | "AvatarLayer"
            | "DecorateRoomLayer"
            | "FishingGame"
            | "GameData"
            | "MCNpcActor"
            | "MinerGame"
            | "MusicHallLayer"
            | "NewGameManager"
            | "NewSceneAchievement"
            | "NewSceneData"
            | "NewScenePorter"
            | "NewSceneRestaurant"
            | "NewSceneUserInfoData"
            | "ObjectManager"
            | "Quest"
            | "SystemTimeCheck"
            | "TimeQuest"
            | "UserInfoLayer"
            | "UserVIPInfoData"
            | "WrapperManager"
            | "YaliNpcActor"
            | "iMoleVillageAppDelegate"
            | "ShowAdwallBoardLayer" // [去广告] 淘米广告墙板("快来参战/现在去参战")
            | "AutoPopZhongXinLayer" // [去广告·真凶] 进村自动弹的"中心"促销弹窗(赛尔号/卡丁车跨游戏推荐)
            // [扫描修 2026-09-15] F11-3 云存档 compare 前补算远端 upgradePercent(类方法,元类名与类名相同)
            | "GameDataCompareLayer"
            // [扫描修 2026-09-15] F9-4 离线点好友入口给"需要联网"提示
            | "VillageMenuLayer"
            // [2026-09-16 黄金岛审查修] 岛上底部菜单条的同名好友入口(与主村是两个并列类,精确比较不走父类链)
            | "NewSceneVillageMenuLayer"
            // [扫描修 2026-09-15] F9-8 离线微博分享给"连不上网"提示,不进 ShareKit OAuth
            | "SharedInterfaceLayer"
            // [扫描修 2026-09-15] F12-10 左左右右(沙滩WC)开始前一次性操作提示
            | "WashRoomLevelChoose"
            // [2026-10-05] 账号菜单模式:菜单没打开时不显示后台自动登录的通行证超时框(show 时按正文判断)
            | "UIAlertView"
    ) || matches!(
        sel,
        "drawScene"
            | "mainLoop"
            | "moleHudTick"
            | "showWithTarget:"
            | "showWithTarget:selector:"
            | "checkPromptForLoadingNewApp" // [去广告] 赛尔号跨游戏广告弹窗触发器(GameManager)
            // [2026-09-16] B-05 删掉 getMoleCartAdImageFromServer:intercept 里对它只有一个不可达的诊断臂(唯一调用者就是上面的触发器)
            // [去广告·真凶] 淘米「更多游戏」跨游戏推荐弹窗的展示方法(赛尔号/摩尔卡丁车整屏弹窗)
            | "showMoreGameOnRootView:withScale:andOrientationSupported:"
            | "showMoreGameOnRootView:withScale:"
            | "showMoreGameWithScale:andOrientationSupported:"
            | "showMoreGameWithScale:"
            | "showMoreGameWithUrl:"
            | "onServerListResult:"
            | "showAccountManagerViewWithDelegate:andUserID:"
            | "enterLoadingWithDelegate:nextSceneId:"
            | "loadNewScene:"
            | "gobackMainVillage"
            | "deleteObjectFromServer:" // [审计修] 岛上删除/收纳建筑 → 从 mapData 移除
            | "startNewSceneFrom:toScene:" // [审计修] 离岛全局出口,统一落盘
            | "moleIslandTick" // [审计修] 岛存档节拍(GameManager 不实现,intercept 接住)
            | "getCurrentServerTime" // [审计修] 离线时钟返回 CFAbsoluteTime
            | "enterNewIslands"
            | "getAllObjectsListFromServerWithStartId:"
            | "getMatureTime"
            | "isReachable"
            | "sendPacket:commandId:"
            // [2026-10-07 第十一轮 R11-P1-1] 摆放中又来一次放置(孤儿精灵)只读诊断,见 porter_reattach_diag
            | "attachObjectWithHouseLevel:data:"
            // [2026-12-24 第二十轮] 旧档里多出来的矿洞、占卜屋可以拆(见 intercept 同名臂)
            | "destroyable"
            // [2026-09-16 黄金岛审查修 I9-01] 岛上吞掉原版重发队列的入队(接收者 NewSceneNetworkBuffer 不在 CLASSES,
            //   不加进 SELS 这条臂就是死代码)
            | "pushOneObjectIn:withCommandId:andSendFlag:"
            | "sendAllBufferDatas"
            | "sendAllBuffDataInNewSceneLoading"
            | "generateRandomRewardId"
            | "onTaomeeLoginViewDidUnloadWithUserID:password:returnCode:"
            // [2026-10-05 官网账号中心] 原版账号菜单的改密 / 找回 / 申请米米号按钮(接收者是 TMA 系视图类,不在 CLASSES)
            | "passwordModButtonSelected"
            | "passwordForgotButtonSelected"
            | "passwordRetrieveButtonSelected"
            | "applyIDButtonSelected"
            // [P3 商店空白真因] -[SceneMannager curSceneId]:离线进岛后常卡在过场态 2(非10),
            //   loadObjectsDataByType: 据它选数据源→返回空→建设庄园/食材店空格。在岛上强制 10。
            | "curSceneId"
            // [扫描修 2026-09-15] F9-4/F9-8/F11-3/F12-10 新增钩子都绑定具体类,已由上面 CLASSES 兜住,SELS 无需新增
    ) || (gate(ui43_mode)
        // [扫描修 2026-09-15] F10-2 受模式门控的 sel:intercept 里这几个臂本来就要求 ui43_mode()。以前无条件放行,
        //   默认启动器(未设 MOLE_UI43)下每帧几十次 winSize/addChild/onEnter 白白 to_string ×2 + 走完整条比较链。
        //   ui43_mode() 是 OnceLock,初始化后只是一次原子读,几乎零成本。
        && matches!(
            sel,
            "winSize" // [宽屏适配·UI 4:3 虚拟化] MOLE_UI43=1 时返回 1024x768(见 intercept)
                | "onEnter" // [宽屏适配·居中偏移 v2] 白名单 UI 根层进场:自身整体右移居中并登记
                | "addChild:" // [宽屏适配·居中偏移 v2] 已右移根层的迟到全宽背景子节点当场拉伸铺满
                | "addChild:z:"
                | "addChild:z:tag:"
                | "addSubview:" // [宽屏适配·居中偏移 v2] 挂到 EAGLView 上的 UIKit 子视图随根层右移
        ))
        // [2026-12-24 第二十轮] 宽屏:进村、进岛时把镜头夹进可活动范围(见 village_view_clamp)。
        || (sel == "initIconParent" && matches!(class, "VillageLayer" | "HolidayVillageLayer"))
        // [2026-12-24 第二十轮] 客服页四个按钮弹完「网络错误」照样停画面,整局定住(见 intercept 同名臂)。
        || (class == "CustomerServiceLayer" && sel == "pauseGame")
        // [2026-12-24 第二十轮] 宽屏:拍照相框列表的可见宽(见 photo_list_fit)。
        || (class == "CCTableView"
            && matches!(sel, "tableViewWithDataSource:size:" | "reloadData")
            && gate(ui43_mode))
        // [同步 iOS 2026-09-16] 启动第一屏竖屏 winSize 修正:不论是否开 UI43,只在缓存可能还是竖屏时放行(闩住后一次原子读)。
        || (sel == "winSize" && gate(|| WINSIZE_STALE.load(O)))
        // [2026-09-16] 宽屏宽版底图锚点对齐(不依赖 UI43;is_widescreen() 只读两个 OnceLock)。“左左右右”的底图在图集里,4:3 也是宽版。
        || (sel == "addChild:z:tag:" && (class == "WashRoomGame" || gate(crate::window::is_widescreen)))
        // [2026-09-16] G-07 / A2-03+G-04 作弊开关新增臂的粗筛,按 F10-2「受开关门控的 sel」写法:只在对应开关开着时放行这几个选择子。
        //   没把 NewSceneQuest/DailyQuest/VipQuest/NewSceneShop/Bridge/Ladder/SpacialObject/YellowDuck、CutFruit/BugGame/Plow/WashRoomGame
        //   加进上面的 CLASSES:那样开关关着时,这些类的每条消息(地图对象每帧的 innerupdate:/visit、小游戏每帧的更新)也要 to_string 两次、
        //   走完整条比较链,还会被 mole_dev/mole_items/mole_activity 的子拦截看到,改变现有路由。门控写法下关着时只多几次原子读。
        //   臂本身仍按类名精确匹配(小游戏按调用点 LR 匹配),别的类的同名方法进来只会被放行。
        //   CLASSES 里的 FishingGame/MinerGame 原本只给已删掉的 getRewardCoin:/getRewardXp: 臂用,现在没有臂再用;保留是为了不改变消息路由。
        || (gate(|| FREE_QUEST.load(O)) && sel == "shellsNeeded")
        || (gate(|| INSTANT_BUILD.load(O)) && sel == "getBuildTime:")
        || (gate(|| NO_COOLDOWN.load(O)) && sel == "getLastCooldownTime")
        || (gate(|| MINIGAME_REWARD.load(O)) && matches!(sel, "gainCoin" | "gainXP"))
        // [同步 iOS 2026-09-24] iOS 专属臂(intercept 里 #[cfg(target_os = "ios")] 那一块)的粗筛,照上面「受门控的 sel」写法:
        //   (FriendsVillageLayer, getFriendsInfo) 离线吞好友请求、裸 sel loadMapFromData: 离线记地图字典指针。桌面恒为假,
        //   消息路由与 main 完全一致;没把 FriendsVillageLayer 加进 CLASSES,免得它的每条消息都进 intercept 和三个子模块。
        //   (UserInfoData mapExtend / ObjectManager checkMapExtendError 两个 mapExtend 臂的类已在 CLASSES 里。)
        || (cfg!(target_os = "ios") && matches!(sel, "getFriendsInfo" | "loadMapFromData:"))
        // ════ [2026-09-24 第四轮骨架] 粗筛槽位:各实施包只在自己的槽位注释下方追加 `|| (...)` 行,不动别的槽位 ════
        // ── [K3] ──
        // [2026-09-24 第四轮 K3 I5-04] 关键操作即时落盘的旧宿主自排选择子(接收者 GameManager 已在 CLASSES,这里按裸 sel 再放一道)。
        //   [2026-09-25 第五轮遗留 FLUSH] 宿主已不再排它(改由运行循环 island_flush_now_poll 受理),旧选择子只保留吞臂防御,
        //   见 intercept 里不绑类的同名臂;这一行必须留着,否则 release 下吞臂不可达。
        || sel == "moleIslandFlushNow"
        // ── [K7] ──
        // [2026-09-24 第四轮 K7 N-D5-2] SceneMannager 不在 CLASSES:离岛过渡中才放行 loadMainVillageScene(每次回村一次)。
        || (gate(|| ISLAND_EXITING.load(O)) && sel == "loadMainVillageScene")
        // [2026-09-24 第四轮 K7 I1-02] 进岛加载期才放行 setIsChangeSceneButtonSelected:(中止善后臂,SceneMannager 不在 CLASSES)。
        || (gate(|| ISLAND_LOADING.load(O)) && sel == "setIsChangeSceneButtonSelected:")
        // ── [K8] ──
        // [2026-09-24 第四轮 K8 N-D2-1] 进岛加载窗口吞掉打工归还的臂(ActorManager changeAvailableMolerForTask:)。按「受门控的 sel」
        //   写法:没把 ActorManager 加进 CLASSES(那样它每帧的消息都要 to_string 两次、走完整条比较链);岛外只多一次原子读。
        || (gate(|| ON_ISLAND.load(O)) && sel == "changeAvailableMolerForTask:")
        // ── [K11] ──
        // [2026-09-24 第四轮 K11 I2-01] 贝壳树离线应答是不绑类的裸 sel(intercept 里无条件接住,NetworkManager 不实现),
        //   按不变量必须放进粗筛;另外三臂挂在 GameData/NetworkManager 上,两类已在 CLASSES。SuperShellTree 不加进 CLASSES。
        || sel == "moleIslandShellTreeInfo"
        // ── [K13] ──
        // [2026-09-24 第四轮 K13 N-D2-3] 冷却归零覆盖宠物:(Animal, callAnimalSchedule:) 前置清 lastCoolDownTime(Animal 不进 CLASSES)。
        || (gate(|| NO_COOLDOWN.load(O)) && sel == "callAnimalSchedule:")
        // [2026-09-24 第五轮补挖 M-M3-2] 冷却归零的两条帧内前置臂(GameRoomState / OutputHanlder innerupdate:),开关关着时零成本。
        || (gate(|| NO_COOLDOWN.load(O)) && sel == "innerupdate:")
        // [2026-09-24 第四轮 K13 I4-04] 探险船三段时长:(DiscoveryShip, checkIsFixShipFinished/checkIsDiscoverFinished) 前置改 ivar
        //   (DiscoveryShip 不进 CLASSES;臂里还要求 ON_ISLAND)。
        || (gate(|| NO_COOLDOWN.load(O) || INSTANT_BUILD.load(O))
            && matches!(sel, "checkIsFixShipFinished" | "checkIsDiscoverFinished"))
        // [2026-09-24 第四轮 集成补漏] 岛上厕所小游戏前三名写入点置脏(WashRoomGame 不在 CLASSES,按门控 sel 写法)。
        || (gate(|| ON_ISLAND.load(O)) && sel == "updateTop3Record")
        // ── [第五轮 C] ──
        // [2026-09-25 第五轮遗留 C] 时间旅行拦岛的延迟提示:宿主自排的裸 sel(接收者 GameManager 已在 CLASSES,
        //   照 moleIslandFlushNow 再放一道,与 intercept 里不绑类的 `sel == "moleIslandTimeTravelNotice"` 臂对应)。
        || sel == "moleIslandTimeTravelNotice"
        // [2026-10-08 第十二轮] 摆放时按住图身也能拖(见 porter_body_drag);Porter 不进 CLASSES,只放这两个选择子。
        || (matches!(class, "Porter" | "NewScenePorter")
            && matches!(sel, "touchBegan:" | "touchMove:" | "touchEnd:" | "beginToEdit:"))
        // [2026-12-13] 宽屏:抽屉里的新手引导箭头跟着抽屉贴右(见 intercept 里的 ArrowSprite 臂)。
        || (class == "ArrowSprite" && sel == "setArrowPos:direction:")
        // [2026-12-24 第二十轮] 活动公告板关闭时先保住自己(见 intercept 里的 ActivityBulletinLayer 臂)。
        || (class == "ActivityBulletinLayer" && sel == "closeActionCenter")
        // [2026-12-24 第二十轮] 宽版整屏底图按全彩载入(见 wide_bg_full_color)。
        || (class == "CCTexture2D"
            && ((sel == "initWithImage:resolutionType:" && gate(crate::window::is_widescreen))
                || (sel == "initWithData:pixelFormat:pixelsWide:pixelsHigh:contentSize:"
                    && gate(|| WIDE_BG_OLD_FORMAT.load(O) != u32::MAX))))
        // [2026-11-07 第十九轮 R19-E-3] 小游戏期间 iOS 边缘系统手势延迟(见 mini_game_edge_gestures)。
        || (class == "MiniGameManager"
            && matches!(
                sel,
                "startMiniGame:playType:callbackTarget:select:"
                    | "endMiniGame"
                    | "onGetDivineDataListFailed"
                    | "onGetDivineDataListFinished"
            ))
        // [扫描修 2026-09-15] 集成:新模块各自的粗筛(各模块保证只做字符串比较,足够廉价)。
        || (gate(crate::mole_dev::story_replay_on) && crate::mole_dev::wants(class, sel))
        || crate::mole_items::wants(class, sel)
        || crate::mole_activity::wants(class, sel)
}

/// [MoleWorld 宽屏适配·UI 4:3 虚拟化] 喂给白名单 UI 的原生设计尺寸(iPad landscape 4:3)。
const UI43_W: f32 = 1024.0;
const UI43_H: f32 = 768.0;
/// [2026-09-16] 宽屏宽版整屏底图 X_wide.png 的宽度(fs.rs 重定向;原画居中、左右各外扩 411)。
/// 比最宽的逻辑屏(768×2.4=1843)还宽一点,任何屏幕都不露边;换底图时这里要和图宽一致。
const WIDE_BG_W: f32 = 1846.0;
/// [同步 iOS 2026-09-16] cocos2d 缓存的 winSize 是否可能仍是启动时的竖屏值(见 intercept 里「启动第一屏」臂)。
/// 一旦读到横屏就置 false,之后 winSize 在默认模式下不再进 intercept。
static WINSIZE_STALE: AtomicBool = AtomicBool::new(true);
/// [MoleWorld 宽屏适配·居中偏移 v2 · 根层整体右移] 已右移的 UI 根层(对象指针)登记表。
///
/// ★为什么从 v1"子节点逐个 +off"改成 v2"根层自身 position.x += off":
/// v1 让根层自己的坐标系与其子节点错开 off——根层代码拿 convertToGL/硬编码矩形做命中判断、把子节点
/// 摆到触摸点(小游戏鱼钩/放置)全部偏 322pt;商店 MenuView/ItemsView 的 ccTouchBegan 用
/// (0,0,winSize.w=1024,582) 触摸带对【真实】世界坐标做判定,把右 1/3 面板整个拒掉(反汇编 0x3b76b4
/// 实证)。这就是 iOS 上"触摸映射抽风"的真因。v2 下根层及整棵子树保持原 1024 设计坐标(=虚拟世界),
/// 只在【白名单代码与真实世界的交界处】做 ±off 换算——全部集中在 [intercept_fast] 里按 SEL 指针
/// 快判定(零分配,没有任何登记对象时只付一次原子读):
///   · 触摸/世界坐标进入白名单代码:locationInView:/previousLocationInView:/convertToWorldSpace(AR): 的
///     结果 x−off(按调用者 LR 落在白名单类代码段判定,见 [UI43_CODE_RANGES]);
///   · 白名单代码交出世界坐标:convertToNodeSpace(AR):/convertToUI: 的入参 x+off;
///   · 根层自身 position/setPosition:(任何 guest 调用者,含 CCMoveTo 等动作)getter −off / setter +off,
///     游戏侧永远看到虚拟坐标,cocos2d 内部变换直读 position_ ivar 拿真实值;
///   · 挂到 EAGLView 上的 UIKit 子视图(输入框/网页/好友表)见 [UI43_VIEWS]。
/// cocos2d 自己的命中(CCMenu itemForTouch / convertTouchToNodeSpace)走真实坐标 + 真实变换,天然正确。
/// ★例外是滚动表格 CCScrollView/CCTableView 的按下/移动判定:拿【父层坐标】的 {position, viewSize} 去比
/// 【世界坐标】触点,原版根层在 (0,0) 两者重合,根层右移后差 off,见 [UI43_SCROLL_HIT_LRS]。
///
/// ★宿主发起的消息一律不换算(`from_host`):touchHLE 的宿主 `msg_send` 走 CallFromHost,同样把参数写进
/// r0–r3(所以读寄存器对两种来源都成立),但**不会更新 LR**——run loop 里 LR 是陈旧的 main 返回地址
/// (guest 调 UIApplicationMain 时留下的),按它查白名单会把 UIControl/UIScrollView 宿主实现里的
/// `[touch locationInView:]` 误判成"白名单代码在问"而错扣 322 → UIButton 的 TouchUpInside 变成
/// TouchUpOutside。判据取 `message_type_info.is_some()`:由宿主 `msg_send` 设置,guest 派发时恒为 None
/// (见 objc/messages.rs)。本模块所有"转发真方法"都是宿主 msg_send,因此天然不会自我递归。
/// 登记表以对象指针为键,dealloc 时移除 → 地址复用不会误判;★锁绝不跨 msg_send 持有。
static UI43_ROOTS: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
/// 登记表长度镜像(无锁快判定)。
static UI43_ROOTS_LEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
fn ui43_root_contains(p: u32) -> bool {
    if UI43_ROOTS_LEN.load(O) == 0 {
        return false;
    }
    UI43_ROOTS.lock().unwrap().contains(&p)
}
fn ui43_root_add(p: u32) {
    let mut v = UI43_ROOTS.lock().unwrap();
    if !v.contains(&p) {
        v.push(p);
    }
    UI43_ROOTS_LEN.store(v.len(), O);
}
fn ui43_root_remove(p: u32) {
    let mut v = UI43_ROOTS.lock().unwrap();
    v.retain(|&x| x != p);
    UI43_ROOTS_LEN.store(v.len(), O);
}

/// [MoleWorld 宽屏适配·居中偏移 v2 · UIKit 子视图] 已右移的 UIKit 子视图(对象指针)登记表。
///
/// 13 个白名单面板(留言/送礼留言/漂流瓶/公告板/邀请好友/注册/改昵称/海底寻宝/邀请码/活动码/帮助网页/
/// 乌鸦祭司)把 UITextField/UITextView/UIWebView 按 **1024 设计坐标**直接 addSubview 到
/// `[[CCDirector sharedDirector] openGLView]`;好友/消息/搜索三张 UITableView 由非白名单的
/// ManagerViewController 添加,但 frame 是白名单 VC 用(被虚拟成 1024 的)winSize 算的。这些视图不在
/// cocos 节点树里,根层右移后会与自己的面板底图错开 off,而且 UIKit 命中测试先于 EAGLView →
/// "看得见的输入框点不着、点旁边空白反而激活输入"。
/// 故:添加到 EAGLView 且 frame 完全落在设计区 [0,1024] 内的子视图 → frame.x += off 并登记;登记后
/// setFrame: 入参 +off、frame 返回 −off(只对 guest),键盘避让等游戏侧改位置的代码继续按设计坐标工作。
/// 坐标同向的依据:EAGLView 的 bounds 是横屏 1669×768(UIKit 旋转变换),cocos 走 convertToGL 的
/// Portrait 分支 (x, H−y),故 UIKit 视图 x 与 GL 世界 x 同向同尺度,+off 与根层右移一致。
static UI43_VIEWS: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
static UI43_VIEWS_LEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
fn ui43_view_contains(p: u32) -> bool {
    if UI43_VIEWS_LEN.load(O) == 0 {
        return false;
    }
    UI43_VIEWS.lock().unwrap().contains(&p)
}
fn ui43_view_add(p: u32) {
    let mut v = UI43_VIEWS.lock().unwrap();
    if !v.contains(&p) {
        v.push(p);
    }
    UI43_VIEWS_LEN.store(v.len(), O);
}
fn ui43_view_remove(p: u32) {
    let mut v = UI43_VIEWS.lock().unwrap();
    v.retain(|&x| x != p);
    UI43_VIEWS_LEN.store(v.len(), O);
}

/// [MoleWorld 宽屏适配·重入保护] 正在转发真方法的 **guest 线程**位图。`from_host` 已经挡住了本模块
/// 自己的全部转发(都是宿主 msg_send),这里是防御性兜底:万一某条路径以 guest 身份重入,递归转发会爆栈。
/// ★不能用 thread_local:guest 线程是同一 OS 线程上的协程(environment.rs 的 corosensei::Coroutine),
/// 转发中途 run_inner 会 yield 给别的 guest 线程,OS 线程级标志会让那条线程误判"正在转发"而静默跳过
/// 一次换算(症状 = 偶发单次错位 322 且无日志)。
static UI43_INNER: AtomicU64 = AtomicU64::new(0);
fn ui43_inner_bit(env: &Environment) -> u64 {
    1u64 << ((env.current_thread as u64) & 63)
}
fn ui43_inner_active(env: &Environment) -> bool {
    UI43_INNER.load(O) & ui43_inner_bit(env) != 0
}
fn ui43_inner<R>(env: &mut Environment, f: impl FnOnce(&mut Environment) -> R) -> R {
    let bit = ui43_inner_bit(env);
    let was_set = UI43_INNER.fetch_or(bit, O) & bit != 0;
    let r = f(env);
    if !was_set {
        UI43_INNER.fetch_and(!bit, O);
    }
    r
}

/// [MoleWorld 宽屏适配·UI 4:3 虚拟化] 需要「按 4:3 原设计布局」的 `[CCDirector winSize]` 调用点
/// (返回地址 LR,已清 Thumb 位)。
///
/// 为什么用调用点而不是类名:winSize 的 receiver 运行时是 CCDirectorDisplayLink,拿不到"谁在问";
/// 而 LR 精确指向发起调用的那条指令之后(Thumb-2 `blx` 4 字节,LR=指令地址+4),可唯一定位到具体方法。
///
/// 名单由离线分析生成(全二进制反汇编找 winSize 调用点 → ObjC metadata 的 imp 地址表归属到 类.方法):
/// 共 **464 处调用点 / 264 个类**,其中 **170 个 UI 类的 240 处**纳入 4:3,**94 个类保持真实宽度**。
/// [2026-09-16] 生成器与自检已入库:touchHLE 目录下 `python3 dev-scripts/ui43_gen.py`(依赖 capstone),默认把
/// 生成结果与本文件三张表逐项比对。改三张表先改生成器里的分类数据,再按它的输出同步到这里。生成器实测 stret 调用点
/// 445 处 / 264 类(上面的 464 未能复现);纳入类的真实调用点是 239 处,另 1 处 0x1fffd6 是
/// -[NoticeBoardLayer showWithTarget:selector:] 里 [CCDirector sharedDirector](objc_msgSend)的返回地址,不是
/// winSize 调用点,下面查表永远匹配不上、不影响行为;为与已验收名单逐项一致暂留(见生成器 LEGACY_DEAD_CALLSITES)。
/// 保持真实宽度的是:世界场景与相机(VillageLayer/FriendsVillageLayer/InGameLayer/MoveLayer/CameraLayer
/// 的 checkBounding/zoom/moveToBaseTile,必须真实宽才能 Hor+ 显示更多海洋)、贴边 HUD 与菜单条
/// (VillageMenuLayer/TopMenuLayer,必须真实宽才贴得住屏幕边)、全屏画面(MainMenuScene/Logo/Loading,
/// 现已完美不动它)、世界内移动对象与飘字(Porter/GoldSprite/XPSprite…)、天气粒子(TM*/Partical/Wipe*)、
/// cocos2d 内部(CC*)。
/// 纳入 4:3 的是【多元素复杂布局】UI——不喂设计尺寸就会被 Δ=164pt 拉散(实证:商店网格散架、
/// 捉虫结算 "TOTAL" 截断、切水果卡片末项裁切):商店全套、8 类小游戏及其选关/成就面板、
/// 各节日活动弹窗、好友/礼物/任务/VIP/兑换等面板。
/// [2026-09-16 补 4 处] 白名单小游戏的子对象自己调 winSize 算方向/边界/出生点。当初生成名单时按「世界内移动
/// 对象」排除了,于是拿到真实宽 1188,和所在根层的 1024 虚拟坐标对不上:
///   · 0x147280 -[Fruit initWithType:type:parentNode:initPos:maxTime:minTime:]:initPos.x 与 width/3、2·width/3
///     比较来决定抛射方向。同类 -[Fruit genarateVelocity:] 的 0x147572 读的是 height(stret 缓冲在 sp+4、
///     读 [sp,#8]),不用加;
///   · 0x1a3f84 -[FishObject setFishPosition:isLeft:]:结果写进 ivar winSize(+468),再算鱼的入场点(左侧分支用
///     常量加随机数,右侧分支是否用 width 没逐条核实,纳入无害);
///   · 0x1af8c2 -[BugObject initwithFile:]:写进 ivar winSize(+500)。nextPositionFrom: 按它夹紧虫子 x,Level3/4
///     的虫子会跑到右侧 82pt 屏外点不到,左侧 82pt 却没有虫;0x1af96c 还按 width×常量算 speed,宽屏快约 16%;
///   · 0x35e6ac -[WashRoomActor initWithIndex:type:parentNode:pathType:]:写进 ivar winSize(+488),
///     getRandomOriginalPos 在 0x35e98e 取 width×0.5 算出生点,宽屏偏右 82。
/// 四个类都只由白名单小游戏创建(classref:Fruit←CutFruit、FishObject←FishingGame、BugObject←Level2/3/4、
/// WashRoomActor←WashRoomGame),主村不受影响。ActorManager GenarateScreenPos:(主村全局对象)和
/// GoldSprite/XPSprite/MovableIcon(世界飘字)仍保持真实宽度。★插入时必须保持升序,否则 binary_search 静默失效。
const UI43_CALLSITES: &[u32] = &[
    0xb468, 0xa71fe, 0xc93d0, 0xde600, 0xf2386, 0xf29fc, 0xf2b14, 0xf2f46,
    0xfbbe2, 0xfc76a, 0xfdb48, 0xfe6f4, 0xfe91c, 0x10fe60, 0x1102fc, 0x110754,
    0x110c42, 0x111952, 0x123932, 0x129e0a, 0x12d7c2, 0x134144, 0x134a86, 0x13577e,
    0x1358b6, 0x135bae, 0x136024, 0x137042, 0x1371d2, 0x1381d2, 0x13836e, 0x138e24,
    0x139e34, 0x13aab2, 0x13c338, 0x13c6e0, 0x13e318, 0x13f52e, 0x13f82a, 0x140d86,
    0x144532, 0x147280, 0x14cef4, 0x14e130, 0x14f94e, 0x150418, 0x152bd0, 0x156604,
    0x156916, 0x156ab2, 0x156da6, 0x158354, 0x159486, 0x159ac0, 0x164fa6, 0x165146,
    0x16641e, 0x1676d6, 0x168adc, 0x168fa0, 0x169eda, 0x16a06a, 0x16a3d2, 0x16ba8c,
    0x17176a, 0x174ade, 0x177ea2, 0x17b8ba, 0x17e12c, 0x17e51e, 0x17ea02, 0x17ec6c,
    0x17ed3a, 0x17f1ea, 0x17f37a, 0x17f66c, 0x1806c8, 0x180d98, 0x18cc24, 0x18d1fa,
    0x190a2e, 0x192de0, 0x193704, 0x193b36, 0x1940d0, 0x194194, 0x19425c, 0x19432a,
    0x19c3d0, 0x1a3f84, 0x1ac820, 0x1af8c2, 0x1b11ec, 0x1b1c74, 0x1b2898, 0x1bb4a0,
    0x1ccf1c, 0x1d2274, 0x1d33b4, 0x1d40ee, 0x1e299e, 0x1e50aa, 0x1e6206, 0x1e73d4,
    0x1eb2c8, 0x1f00a2, 0x1f21fc, 0x1f2c3c, 0x1fea1e, 0x1fffb6, 0x1fffd6, 0x1fffec,
    0x200314, 0x213060, 0x217e7e, 0x233188, 0x235e68, 0x23687a, 0x23f17e, 0x2553ae,
    0x27abfe, 0x2c0942, 0x2d9d7a, 0x2ec99a, 0x2f68d0, 0x2f8190, 0x301562, 0x30ba98,
    0x30f5d2, 0x310186, 0x3107ec, 0x318ef2, 0x32d78e, 0x32ffea, 0x3319a2, 0x3335fe,
    0x339d5a, 0x345a52, 0x352f00, 0x3565c6, 0x358390, 0x359bae, 0x35cbfc, 0x35e6ac,
    0x36a260, 0x36e3c6, 0x370270, 0x370c80, 0x371140, 0x375fb6, 0x37794a, 0x3796b4,
    0x37af1c, 0x37cb66, 0x37de44, 0x37fb0a, 0x381434, 0x392f4a, 0x396402, 0x3969a8,
    0x397618, 0x39ac00, 0x39ca68, 0x3a035a, 0x3a3ef8, 0x3a8ddc, 0x3ae616, 0x3af228,
    0x3afb16, 0x3b5230, 0x3b770c, 0x3b786c, 0x3b8864, 0x3bda94, 0x3c18ce, 0x3c3284,
    0x3c359e, 0x3c3a0e, 0x3c63f4, 0x3c7d12, 0x3cae1c, 0x3cff0c, 0x3d8ffa, 0x3da4b0,
    0x3dace4, 0x3dc2e0, 0x3df538, 0x3e12e8, 0x3e21a0, 0x3e3b10, 0x3eced0, 0x3ede0c,
    0x3ef0a6, 0x3f032c, 0x3f22d4, 0x3f6f2e, 0x3f73f8, 0x3fa388, 0x3fa85c, 0x3fed4a,
    0x401a52, 0x401b5a, 0x4021f6, 0x40566a, 0x406c8c, 0x40942c, 0x410a44, 0x4147f0,
    0x415254, 0x41664c, 0x41ddf4, 0x41ef5e, 0x41f566, 0x420112, 0x4212c4, 0x4291e4,
    0x42a360, 0x42bd38, 0x4318f6, 0x4319aa, 0x434120, 0x43486c, 0x435a72,
];

/// [MoleWorld 宽屏适配·UI 4:3 虚拟化·居中偏移] 需要整体右移居中的 UI 根层(运行时类名,含父类链匹配)。
/// 由离线分析生成:纳入 4:3 的 170 个类里剔除 Item/Cell/Sprite/Object/Control/Manager 等子节点或非节点类,
/// 剩 162 个"层/场景/视图"根类。按字典序排列供二分查找。
/// [2026-09-16 补 5 个] 共用任务框布局表(`[ResourceManager getPoint:@"quest_box"]` 等,npcdialogback.png 底图)
/// 的弹框:WiltWarningLayer(作物枯萎了)、HelpQuestLayer、TimeQuestLayer、VipQuestLayer、OscarDialogueLayer。
/// 它们从不调 winSize,坐标全来自 1024 设计布局表,所以按 winSize 调用点生成的名单漏掉了它们 → 宽屏下贴左不居中
/// (同模板的 QuestLayer/DailyQuestLayer/LevelUpLayer 早在名单里)。已核实五个类都没有自己的触摸处理和
/// locationInView:/convertTo* 调用(按钮走 CCMenu 真实变换),所以不需要补 UI43_CODE_RANGES。
/// [2026-09-16 补 4 个] 布局表类另补 4 个剧情对话层:StoryLayer(农场剧情)、TimeStoryLayer(限时任务剧情)、
/// VipStoryLayer(VIP 剧情)、NewSceneStoryLayer(黄金岛剧情)。它们同样是 CCLayer 直接子类、从不调 winSize:
/// -[StoryLayer nextStep]@0x114950(另三类在 0x1dde8c/0x385f7c/0x32e3bc,同一套代码)的对话条、左右 NPC、
/// 箭头、点击提示全按 getPoint:@"story_*" 摆放,point_sizeiPad.plist 里是 1024 设计坐标(如 story_right_npc
/// =(910,30)、story_right_arrow=(824,147))→ 宽屏下整体贴左 82pt,右侧露出村庄。挂法与名单里已有的层相同
/// (前三个在 -[InGameScene init] 里 addChild,NewSceneStoryLayer 在 -[GameNewScene addMainVillageLayer:]
/// 里和 NewSceneLevelUp/OscarDialogueLayer 挂到同一父节点)。四个类的 ccTouchesEnded:withEvent:
/// (0x115584/0x1deac0/0x386bb0/0x32efd4)只调 nextStep、不读坐标,所以同样不需要补 UI43_CODE_RANGES。
/// 整屏插图 story%d_wide(1846 宽)直接挂在层上,走 ui43_stretch_child 的 WIDE-KEEP 分支,不会被压扁。
/// ★插入时按字节序(与 &str 的 Ord 一致),否则 binary_search 静默失效。
const UI43_OFFSET_CLASSES: &[&str] = &[
    "AcceptFriendsLayer", "AccountBindingLayer", "AchieveSystemLayer", "AchivementLayer",
    "ActionCenterLayer", "ActionCodeLayer", "ActionLevelLayer", "ActivityBulletinLayer",
    "ActivityCaribbeanBasePopLayer", "ActivityFlameWarsSelectLayer", "ActivityForecastLayer", "ActivityForecastSecondLayer",
    "ActivityHalloweenBasePopLayer", "ActivityXmasBasePopLayer", "Activity_Alice_BasePopLayer", "Activity_FlameWars_BasePopLayer",
    "Activity_FlameWars_MainLayer", "Activity_IceCream_BasePopLayer", "Activity_Shrek_BasePopLayer", "Activity_Totoro_BasePopLayer",
    "AnniversaryMainLayer", "AnniversarySubLayer", "ApplyHongKongTourLayer", "AroundTheWorldMainLayer",
    "AutumnMainLayer", "AvatarLayer", "BugAchivement", "BugGame",
    "BugLevelBase", "BugLevelChoose", "CafeShopLayer", "CandyhouseLayer",
    "CaribbeanMainLayer", "ChangeRewardLayer", "ChooseVillageHelp", "ChooseVillageLayer",
    "ChoosingPagesMainLayer", "CommonChristmasFatherGiftLayer", "CrowPriestMessageLayer", "CustomerServiceLayer",
    "CutFruit", "CutFruitAchivement", "CutFruitLevelChoose", "DailyQuestLayer",
    "DailySignLayer", "DiscountInfoLayer", "DivineGame", "DriftBottleMessageLayer",
    "EasterEggGetRewardLayer", "EasterEggMainLayer", "ExchangeCenterLayer", "FinalRewardAnimation",
    "FirstChargeGiftsLayer", "FishingAchivement", "FishingGame", "FishingLevelChoose",
    "FlyKiteGetRewardLayer", "FlyKiteIntroductionsLayer", "FlyKiteMainLayer", "FriendsViewController",
    "FuncIntroLayer", "GameDataCompareLayer", "GamePlayGoView", "GetItemRewardFromHaiwangLayer",
    "GetLastRewardLayer", "GiftAndMessageLayer", "GiftLayer", "GreenRiceBallMainLayer",
    "GreenhouseLayer", "GuessWorldCupMainLayer", "HalloweenMainLayer", "HelpLayer",
    "HelpQuestLayer", "IceSummerMainLayer", "JunkShopLayer", "LeaveMessageLayer",
    "LeoAdvanceLayer", "Level1", "Level2", "Level3",
    "Level4", "LevelChooseLayer", "LevelUpLayer", "MagicNumberView",
    "MessageBox", "MessageBoxGift", "MinerAchivement", "MinerGame",
    "MinerLevelChoose", "MiniBase", "NaramGetTodayRewardLayer", "NaramSpringIntroduceLayer",
    "NaramSpringMainLayer", "NewRewardsLayer", "NewSceneLevelUp", "NewSceneQuestLayer",
    "NewSceneStoryLayer", "NewSceneTestLayer", "NewStyleStoreItemsView", "NewStyleStoreMainLayer",
    "NewStyleStoreMenuView", "NoticeBoardLayer", "OpenTreasureChestMainLayer", "OptionLayer",
    "OscarDialogueLayer", "PaintingAchivement", "PaintingGame", "PaintingLevelChoose",
    "PersonalTargetLayer", "Plow", "PlowAchivement", "PlowLevelChoose",
    "PopularItemsPKAdvanceLayer", "PopularItemsPKMainLayer", "PopularItemsPKVoteLayer", "PromoteSalesMainLayer",
    "PromoteShowItemsLayer", "QiXiAdvanceLayer", "QuestLayer", "QuestionnaireLayer",
    "ReceiveGiftLayer", "RegisterView", "RequestCodeLayer", "RewardLayer",
    "SeabedSeekingTreasureExchageRewardLayer", "SeabedSeekingTreasureMainLayer", "SeabedSeekingTreasureRuleLayer", "SealExchangeLayer",
    "SharedInterfaceLayer", "ShowActivityRuleLayer", "ShowFreeShellsLayer", "ShowRuleLayer",
    "SpringPoemGetRewardLayer", "SpringPoemIntroduceLayer", "SpringPoemMainLayer", "SpringPoemPageLayer",
    "StoryLayer", "TeamTargetLayer", "TestLayer", "TimeQuestLayer",
    "TimeStoryLayer", "TourLineLayer", "TreasureHuntPopLayer", "TreasureRewardLayer",
    "VIPFunctionsLayer", "VIPLayer", "VerifyInviteCodeLayer", "VipQuestLayer",
    "VipStoryLayer", "WashRoomAchievement", "WashRoomGame", "WashRoomLevelChoose",
    "WaterTowerRewardView", "WiltWarningLayer", "XmasMainLayer",
];

/// [MoleWorld 宽屏适配·虚拟世界换算] 白名单 UI 类(含其子类,按父类链 ≤6 层)全部方法的代码地址区间
/// (已合并、升序、[start,end)),离线生成:`dev-scripts/ui43_gen.py` 直接遍历 __objc_classlist /
/// __objc_catlist 的 class_ro_t.baseMethods 拿到 imp→类.方法 的精确归属,再用 LC_FUNCTION_STARTS
/// 截断每个方法的结尾(191 类 3306 方法 → 100 段)。
/// [2026-09-16] 以前这里写的「dev-scripts 的生成器」其实不在仓库里(草稿区脚本,已丢),现已补进上面的路径;
/// 并入下面两个辅助类后是 193 类 3327 个方法入口 → 仍 100 段。补类、改区间都先改生成器再重跑,别手工改地址。
/// ★两个必须踩住的坑:①不能靠 `otool -ov` 文本行的大小写猜类名(会把 app delegate 的方法记到
/// CommonChristmasFatherGiftLayer 名下);②不能拿"下一个 imp"当方法结尾,那会把方法之间的非 ObjC
/// 代码(含 `main` @0xe890)吞进区间——宿主发消息时 LR 正是 main 里 `blx _UIApplicationMain` 的返回
/// 地址,一旦落在区间内就会把 UIKit 控件的触摸坐标也错扣 off。生成后自检:LC_FUNCTION_STARTS 里
/// 落在区间内的非白名单函数起点必须为 0。
/// 调用者 LR 落在区间内 = "白名单代码在问",此时触摸/世界坐标要按虚拟世界 ±off 换算。
/// [2026-09-16 扩 2 段] 两个不在类名单里、但只在白名单小游戏里用的触摸辅助类,并入紧挨着的下一段
/// (首尾正好相接,段数不变):
///   · TouchTrailLayer [0x143b6c,0x1444a0)(9 个方法):CutFruit 在 ccTouchBegan/Moved 里把触摸原样转发给它;
///     它在 0x143c30/0x143e58 调 locationInView:,再拿去 checkLists:touchPos: 和水果的虚拟坐标比对
///     (-[Fruit checkAreaTouched:] 0x148cac CGRectContainsPoint)→ 宽屏下切中判定和刀光都偏右 82pt。
///     前面的 0x1430c0..0x143b6c 是 CCBlade(刀光绘制),不纳入;
///   · BackgroundSprite [0x17d6e8,0x17e0ac)(12 个方法):ccTouchEnded:withEvent: 在 0x17d9b0 取 locationInView:
///     放进新建的 CCNode,回调 Level1-4 PrintMessage: 把拍打精灵 beat 摆过去 → 特效偏右 82pt。它的命中判定走
///     containsTouchLocation: 里的 convertTouchToNodeSpace:(不在换算表),修前修后都对。前面的
///     0x17d5d0..0x17d6e8 是 SeabedSeekingTreasureData,不纳入。
/// 两段都已按 LC_FUNCTION_STARTS 核对,只含该类的函数起点(自检时把这两个类当白名单);段内没有
/// convertToWorldSpace/convertToNodeSpace/convertToUI 调用,不会引入 +off 误伤;classref 只在 CutFruit、Level1-4。
const UI43_CODE_RANGES: &[(u32, u32)] = &[
    (0xb2c0, 0xe890), (0xa70fc, 0xa7eb8), (0xc92a4, 0xcbda8), (0xde4cc, 0xdf040),
    (0xf2298, 0xf32b8), (0xfbb64, 0xfbd88), (0xfc628, 0x1001d4), (0x10fdd0, 0x111858),
    (0x1118b0, 0x112234), (0x123804, 0x123d9c), (0x128844, 0x12ad80), (0x12d698, 0x12dda0),
    (0x133e4c, 0x1430c0), (0x143b6c, 0x147050), (0x14ce50, 0x151580), (0x152b50, 0x1596f8),
    (0x159a28, 0x165b38), (0x166388, 0x17d5d0), (0x17d6e8, 0x180b54), (0x180c6c, 0x182f90),
    (0x18cb90, 0x18e6f8), (0x190998, 0x193e24), (0x19c330, 0x19cf10), (0x1a47b4, 0x1a66a8),
    (0x1ab468, 0x1ae628), (0x1b10e4, 0x1b35ec), (0x1baef0, 0x1bd7fc), (0x1cce58, 0x1cf480),
    (0x1d1f84, 0x1d4480), (0x1e60b0, 0x1e7814), (0x1eb158, 0x1ef3c4), (0x1efd78, 0x1f49ac),
    (0x1fe968, 0x203124), (0x212f7c, 0x218dec), (0x233040, 0x23669c), (0x23f050, 0x2401c8),
    (0x2552a8, 0x2573b8), (0x27a92c, 0x27dc40), (0x2c0640, 0x2c3394), (0x2d9ce0, 0x2da998),
    (0x2ec868, 0x2edf60), (0x2f67b4, 0x2f6b90), (0x2f8058, 0x2f8a20), (0x3012d8, 0x3029d4),
    (0x30b920, 0x30cc74), (0x30f3a8, 0x310548), (0x3105d4, 0x318c98), (0x32b660, 0x32e130),
    (0x32ff58, 0x331298), (0x331700, 0x332c88), (0x3334c0, 0x333f78), (0x339c90, 0x33f69c),
    (0x3435f4, 0x345fcc), (0x352d60, 0x353fb0), (0x35645c, 0x3573f8), (0x358310, 0x35e040),
    (0x36a144, 0x36a584), (0x3700cc, 0x371028), (0x371088, 0x374028), (0x375e78, 0x378800),
    (0x379578, 0x37aac4), (0x37ae84, 0x37cadc), (0x37dd08, 0x37f930), (0x37fa18, 0x381138),
    (0x392ba8, 0x396c68), (0x396e98, 0x39da08), (0x3a0010, 0x3a19b4), (0x3a3e58, 0x3a50b8),
    (0x3a8938, 0x3aba8c), (0x3ae4e0, 0x3b2cc8), (0x3b4130, 0x3b90f4), (0x3b9130, 0x3be850),
    (0x3c1400, 0x3ca780), (0x3ca988, 0x3d8b40), (0x3da020, 0x3db924), (0x3dc180, 0x3dd244),
    (0x3df49c, 0x3e0418), (0x3e1038, 0x3e300c), (0x3e39ac, 0x3e702c), (0x3ece50, 0x3ed52c),
    (0x3edd00, 0x3f6a10), (0x3f6e84, 0x3fff5c), (0x4019a8, 0x40e7e0), (0x410960, 0x413914),
    (0x4146e8, 0x414d54), (0x4151c4, 0x41592c), (0x416570, 0x41dc20), (0x41dce0, 0x4229e8),
    (0x428e88, 0x42f488), (0x4317b4, 0x432ca4), (0x433f28, 0x43aff4),
];
fn ui43_lr_in_wl(lr: u32) -> bool {
    let i = UI43_CODE_RANGES.partition_point(|&(s, _)| s <= lr);
    i > 0 && lr < UI43_CODE_RANGES[i - 1].1
}

/// [2026-10-08 第十二轮] 滚动表格命中判定里 convertToWorldSpace: 的返回地址(LR,已去 Thumb 位)。
/// -[CCScrollView ccTouchBegan:withEvent:]@0x8fb5c 与 -[CCScrollView ccTouchMoved:withEvent:]@0x8fd70 都是:
/// 触点 convertTouchToNodeSpace: 再 convertToWorldSpace: 得世界坐标,然后 CGRectContainsPoint({position, viewSize}, 世界点)。
/// position 是【父层坐标】,原版根层在 (0,0),父层坐标 = 世界坐标;UI43 v2 把根层整体右移 off 后,同一个点的世界坐标
/// 比父层坐标大 off,判定框等于左移了 off:
///   · 选关表格(矿洞/切水果/耕地/拍虫子/画画)右边超出 1024−off 的格子按下被拒 → iPhone(off=323)矿洞第 4 关点不了;
///   · 商店商品表格的假判定框左移 323,盖住左边详情区的「立即购买」,表格(按下即吞)把触摸截走 → 黄金岛买不了东西。
/// 1188 宽(off=82)下错位小,按钮和格子大多还在判定框内,所以以前没暴露。
/// 修法:这两处的世界坐标在表格挂在已右移根层下时 x−off,换回原版的设计世界坐标,与 position 同一坐标系。
/// CCScrollView 不在白名单代码段(cocos2d 类),所以单列;不在右移根层下的表格(世界场景等)不动。
const UI43_SCROLL_HIT_LRS: [u32; 2] = [0x8fb60, 0x8fd74];

/// [MoleWorld 宽屏适配·居中偏移] 4:3 虚拟窗口整体右移量 = (真实 landscape 宽 − 1024) / 2。
/// 1188 宽 → 82pt;原生 4:3(1024)→ 0(不偏移)。
fn ui43_offset_x(env: &Environment) -> f32 {
    let (_pw, ph) = env.window().device_family().portrait_size();
    ((ph as f32 - UI43_W) / 2.0).max(0.0)
}

/// [MoleWorld 宽屏适配·居中偏移] 对象(或其父类链 ≤6 层)是否属于 UI 根层白名单。
fn ui43_class_hit(env: &Environment, obj: id) -> bool {
    if obj == nil {
        return false;
    }
    let mut cls = crate::objc::ObjC::read_isa(obj, &env.mem);
    for _ in 0..6 {
        if cls == nil {
            return false;
        }
        let hit = {
            let name = env.objc.get_class_name(cls);
            UI43_OFFSET_CLASSES.binary_search(&name).is_ok()
        };
        if hit {
            return true;
        }
        cls = env.objc.get_superclass(cls);
    }
    false
}

/// [MoleWorld 宽屏适配·居中偏移] 对象(或其父类链 ≤6 层)是否为指定类的实例。
fn ui43_is_kind(env: &Environment, obj: id, want: &str) -> bool {
    if obj == nil {
        return false;
    }
    let mut cls = crate::objc::ObjC::read_isa(obj, &env.mem);
    for _ in 0..6 {
        if cls == nil {
            return false;
        }
        if env.objc.get_class_name(cls) == want {
            return true;
        }
        cls = env.objc.get_superclass(cls);
    }
    false
}

/// [MoleWorld 宽屏适配·居中偏移] 一次性注册本模块用到的选择子。
struct Ui43Sels {
    pos: SEL,
    set_pos: SEL,
    cs: SEL,
    ap: SEL,
    sx: SEL,
    set_sx: SEL,
    children: SEL,
    count: SEL,
    oai: SEL,
    parent: SEL,
    rel_ap: SEL,
    set_ap: SEL,
}
fn ui43_sels(env: &mut Environment) -> Ui43Sels {
    let mut r = |n: &str| env.objc.register_host_selector(n.to_string(), &mut env.mem);
    Ui43Sels {
        pos: r("position"),
        set_pos: r("setPosition:"),
        cs: r("contentSize"),
        ap: r("anchorPoint"),
        sx: r("scaleX"),
        set_sx: r("setScaleX:"),
        children: r("children"),
        count: r("count"),
        oai: r("objectAtIndex:"),
        parent: r("parent"),
        rel_ap: r("isRelativeAnchorPoint"),
        set_ap: r("setAnchorPoint:"),
    }
}

/// [MoleWorld 宽屏适配·诊断] [UI43] 逐节点日志:MOLE_UI43_DEBUG=1 才开。
/// [2026-12-24 第二十轮] iOS 以前默认开着(方案验收期没有别的办法看日志),现在各平台一律默认关;原先单独给逐触摸日志
/// 用的 ui43_debug_touch 也就不需要了。
fn ui43_debug() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("MOLE_UI43_DEBUG").is_ok_and(|v| v != "0"))
}

/// [MoleWorld 宽屏适配·诊断] 对象的运行时类名(nil → "nil")。
fn ui43_cls_name(env: &Environment, obj: id) -> String {
    if obj == nil {
        return "nil".to_string();
    }
    let cls = crate::objc::ObjC::read_isa(obj, &env.mem);
    if cls == nil {
        return "?".to_string();
    }
    env.objc.get_class_name(cls).to_string()
}

/// [MoleWorld 宽屏适配·居中偏移 v2] 全宽背景铺满:非白名单、**无子节点的叶子** CCSprite/CCLayerColor、
/// 有效宽 ≥900 = 整屏底图 → `setScaleX:` 横向拉到真实宽(木纹/面板底图拉 16% 肉眼不可见),并把
/// **左边缘**放到根层局部坐标 −off(根层已右移 off,对应世界 x=0)。其余子节点一律不动:它们在根层
/// 局部坐标里就是原 1024 设计坐标,随根层整体右移即居中。
///
/// ★左边缘公式必须按 cocos2d 的 `nodeToParentTransform`(0x2d3910 实证)推:
///   · 相对锚点(CCSprite 默认 YES): T(pos)·S·T(−a)        → left = pos.x − ap.x·real_w
///   · 非相对锚点(CCLayer/CCLayerColor 默认 NO): T(+a)·T(pos)·S·T(−a) → left = pos.x + ap.x·(cs.w − real_w)
/// 即**非相对锚点也照样绕锚点缩放**,只是多了一次 +a 预平移。初版把它当成"position 就是左边"
/// (nx = −off),于是 1024 宽、锚点 0.5 的半透明遮罩(RewardLayer/ReceiveGiftLayer/DiscountInfoLayer
/// 的 `[CCLayerColor layerWithColor:width:winSize.width height:]`)被推到 −645,屏幕右侧 322pt 不被遮罩。
/// 两个分支都只依赖 ap/cs/real_w/off,与当前 position 无关 ⇒ 幂等,addChild 链重复触发无害。
fn ui43_stretch_child(env: &mut Environment, ch: id, off: f32, real_w: f32, s: &Ui43Sels) {
    if ch == nil || ui43_class_hit(env, ch) {
        return;
    }
    if !(ui43_is_kind(env, ch, "CCSprite") || ui43_is_kind(env, ch, "CCLayerColor")) {
        return;
    }
    // [2026-09-16] 文字标签不是底图:CCLabelTTF/CCLabelBMFont/CCLabelAtlas 都继承 CCSprite 链,按 1024 宽
    //   dimensions 建的整行文字(实测一行 w=1024 的 CCLabelTTF)会被当成全宽底图横向拉 16%,字形变宽、居中点偏移。
    if ui43_is_kind(env, ch, "CCLabelTTF")
        || ui43_is_kind(env, ch, "CCLabelBMFont")
        || ui43_is_kind(env, ch, "CCLabelAtlas")
    {
        return;
    }
    let cs: CGSize = msg_send(env, (ch, s.cs));
    let sx: f32 = msg_send(env, (ch, s.sx));
    let kids: id = msg_send(env, (ch, s.children));
    let nkids: crate::mem::GuestUSize = if kids == nil {
        0
    } else {
        msg_send(env, (kids, s.count))
    };
    // [2026-12-24 第二十轮] 小游戏的暂停遮罩(-[MiniBase init]@0xf231c)、收礼弹框的遮罩是 1×1 的图放大成 1024×768,
    // 以前被“宽度大于 1”挡掉,宽屏上一暂停只暗中间 1024,两侧亮着。
    if !(cs.width * sx >= 900.0 && cs.width >= 1.0 && nkids == 0) {
        return;
    }
    let pos: CGPoint = msg_send(env, (ch, s.pos));
    let ap: CGPoint = msg_send(env, (ch, s.ap));
    let rel: bool = msg_send(env, (ch, s.rel_ap));
    // [2026-09-16] 只拉宽、不压窄:本来就不窄于真实宽的底图(宽屏宽版底图 X_wide.png 是 1846 宽;
    //   头像面板底图游戏自己拉到 1228.8)以前也按 real_w/cs.w 重设 scaleX,会被横向压扁——
    //   钓鱼 fishbgiPad_wide.png 被压到 0.66 倍。这类图保持原缩放,只在没盖住整屏时平移补齐
    //   (局部坐标需要盖住 [−off, real_w−off]);左右边缘按与下面同一套 nodeToParentTransform 公式、
    //   用当前 scaleX 推算。居中的宽图本来就盖满 → 不动,幂等。
    let eff_w = cs.width * sx;
    if eff_w >= real_w - 0.5 {
        let left = if rel {
            pos.x - ap.x * eff_w
        } else {
            pos.x + ap.x * cs.width * (1.0 - sx)
        };
        let shift = if left > -off {
            -off - left
        } else if left + eff_w < real_w - off {
            real_w - off - (left + eff_w)
        } else {
            0.0
        };
        if shift != 0.0 {
            let _: () = msg_send(env, (ch, s.set_pos, CGPoint { x: pos.x + shift, y: pos.y }));
        }
        if ui43_debug() {
            let cname = ui43_cls_name(env, ch);
            log!(
                "[UI43]     child {} WIDE-KEEP eff_w={} sx={} left={} shift={}",
                cname, eff_w, sx, left, shift
            );
        }
        return;
    }
    // [2026-12-14] 纯色全屏层(CCLayerColor,不含渐变层)不拉伸、不挪位置,改为把色块四边形扩到整屏(与根层同一做法)。
    // 占卜屋抽球弹框的暗色遮罩建在屏外 (1024,768),显示时游戏再把它挪回 (0,0):按「挂上去那一刻」拉伸并挪到 −off 的做法
    // 被这次挪位冲掉,遮罩右移 off,左侧一条没盖住(1670 宽实测左边 323 点是亮的)。色块四边形按局部坐标 [−off, 真实宽−off]
    // 写,游戏之后怎么设位置、锚点都盖满整屏;停在屏外时仍在屏外。
    if !rel
        && (sx - 1.0).abs() < 0.001
        && ui43_is_kind(env, ch, "CCLayerColor")
        && !ui43_is_kind(env, ch, "CCLayerGradient")
    {
        ui43_extend_color_quad(env, ch, off, real_w, s);
        return;
    }
    let nx = if rel {
        ap.x * real_w - off
    } else {
        ap.x * (real_w - cs.width) - off
    };
    let _: () = msg_send(env, (ch, s.set_sx, real_w / cs.width));
    let _: () = msg_send(env, (ch, s.set_pos, CGPoint { x: nx, y: pos.y }));
    if ui43_debug() {
        let cname = ui43_cls_name(env, ch);
        let (cw, px, py) = (cs.width, pos.x, pos.y);
        log!(
            "[UI43]     child {} STRETCH w={} sx={}→{} pos=({},{})→({},{}) rel={}",
            cname, cw, sx, real_w / cw, px, py, nx, py, rel
        );
    }
}

/// [MoleWorld 宽屏适配·居中偏移 v2] CCLayerColor 根层的色块四边形:根层右移后,自身 (0,0)-(w,h) 的色块
/// 只盖世界 [off, off+w];直接改写 ivar `squareVertices_` 的 x 分量为局部 [−off, real_w−off] = 整屏铺满,
/// 不动 contentSize(游戏侧读到的仍是设计尺寸)。布局按 `-[CCLayerColor setContentSize:]` 反汇编
/// (0x2cd690)实证:v[i] = (x@+8i, y@+8i+4),只写 v1.x/v2.y/v3.x/v3.y,值 = 点 × CC_CONTENT_SCALE_FACTOR。
/// ★缩放因子从**纵向** v2.y/contentSize.height 反推:我们从不改 y 分量,所以本函数幂等
/// (用横向反推的话第二次会拿被自己改过的 x 当基准,把色块越推越偏)。
fn ui43_extend_color_quad(env: &mut Environment, obj: id, off: f32, real_w: f32, s: &Ui43Sels) {
    let name = "squareVertices_".to_string();
    let Some(iv) = env.objc.object_lookup_ivar(&env.mem, obj, &name) else {
        return;
    };
    let base: MutPtr<f32> = iv.cast();
    let cs: CGSize = msg_send(env, (obj, s.cs));
    let cur_h: f32 = env.mem.read(base + 5); // v[2].y = contentSize.height × scale
    let scale = if cs.height > 1.0 && cur_h > 1.0 {
        cur_h / cs.height
    } else {
        1.0
    };
    let x0 = -off * scale;
    let x1 = (real_w - off) * scale;
    env.mem.write(base, x0);
    env.mem.write(base + 4, x0);
    env.mem.write(base + 2, x1);
    env.mem.write(base + 6, x1);
    if ui43_debug() {
        let cw = cs.width;
        log!("[UI43]     root CCLayerColor quad x: [{}..{}] (scale={}, cs.w={})", x0, x1, scale, cw);
    }
}

/// [MoleWorld 宽屏适配·居中偏移 v2] 祖先链里有没有"已经右移过"的层。
/// ★不能只看直接父节点:cocos2d 的 onEnter 是自顶向下派发(`-[CCNode onEnter]` 先被发给自己、
/// 方法体里再 `makeObjectsPerformSelector:@selector(onEnter)` 给孩子),所以根层总是先登记;但白名单层
/// 可能挂在一个**非白名单容器**下面(实证:SpringPoemMainLayer → CCClipZoneLayer(非白名单)→ 三个
/// SpringPoemPageLayer(白名单);ActivityBulletinLayer 把 DailySignLayer 加到自己的背板 ivar 节点上),
/// 只看直接父节点会把它们当成新根层再右移一次(+322 画到屏外)并把它们的 position 也虚拟化。
fn ui43_has_shifted_ancestor(env: &mut Environment, node: id, s: &Ui43Sels) -> bool {
    let mut p: id = msg_send(env, (node, s.parent));
    for _ in 0..32 {
        if p == nil {
            return false;
        }
        if ui43_root_contains(p.to_bits()) || ui43_class_hit(env, p) {
            return true;
        }
        p = msg_send(env, (p, s.parent));
    }
    false
}

/// [MoleWorld 宽屏适配·居中偏移 v2] `onEnter` 拦截:白名单 UI **根层**(祖先链里没有已右移的层)进场 →
/// 自身 position.x += off(整棵子树居中)+ 登记 + 铺底(CCLayerColor 四边形外扩 / 全宽背景子节点拉伸)。
/// 已登记的根层重新进场只补一次色块外扩(游戏可能中途 setContentSize: 把四边形缩回设计宽);
/// 嵌套白名单子层什么都不做——它已随祖先整体右移。
/// 本拦截在真方法之前、之后放行;msg_send 会 clobber r0–r3,故保存/恢复。
fn ui43_center_on_enter(env: &mut Environment) {
    let recv: id = Ptr::from_bits(env.cpu.regs()[0]);
    if !ui43_class_hit(env, recv) {
        return;
    }
    let off = ui43_offset_x(env);
    if off < 1.0 {
        return;
    }
    let real_w = UI43_W + off * 2.0;
    let rb = recv.to_bits();
    let saved = [
        env.cpu.regs()[0],
        env.cpu.regs()[1],
        env.cpu.regs()[2],
        env.cpu.regs()[3],
    ];
    let s = ui43_sels(env);
    let already = ui43_root_contains(rb);
    let nested = !already && ui43_has_shifted_ancestor(env, recv, &s);
    if !already && !nested {
        let pos: CGPoint = msg_send(env, (recv, s.pos));
        let np = CGPoint { x: pos.x + off, y: pos.y };
        ui43_inner(env, |env| {
            let _: () = msg_send(env, (recv, s.set_pos, np));
        });
        ui43_root_add(rb);
    }
    if !already {
        // [2026-12-24 第二十轮] 层自己的缩放绕 contentSize 中点进行,CCLayer 的 contentSize 是真实屏宽,内容却按 1024 设计宽摆放:
        // 提示框 MessageBox 自带 1.2 倍放大,1664 宽的屏上整个框往左偏 64 点。把缩放支点挪到设计区中点;
        // 非相对锚点的层不缩放时,锚点不影响位置。
        let rel: bool = msg_send(env, (recv, s.rel_ap));
        let cs: CGSize = msg_send(env, (recv, s.cs));
        let ap: CGPoint = msg_send(env, (recv, s.ap));
        if !rel && cs.width > UI43_W + 0.5 && (ap.x - 0.5).abs() < 0.001 {
            let np = CGPoint { x: UI43_W / 2.0 / cs.width, y: ap.y };
            let _: () = msg_send(env, (recv, s.set_ap, np));
        }
    }
    if !nested && ui43_is_kind(env, recv, "CCLayerColor") {
        ui43_extend_color_quad(env, recv, off, real_w, &s);
    } else if nested && ui43_is_kind(env, recv, "CCLayerColor") {
        // [2026-10-28 第十四轮审计 #10] 嵌套在已右移根层下的全屏半透明遮罩(海底寻宝规则/兑换、活动规则、环游世界路线、
        //   春天的诗介绍/领奖、加勒比寻宝弹层等九个类,都是 [super initWithColor:0xc8141414])。initWithColor: 自己取 winSize
        //   (真实宽),色块盖的是世界 [原点, 原点+宽],左边 [0, 原点] 那条竖条没被遮住,在原点处有一条硬边。
        //   按它在世界坐标里的原点外扩到整屏 [0, real_w];只认宽 ≥ 900 的全屏遮罩,小色块不动。
        let cs: CGSize = msg_send(env, (recv, s.cs));
        if cs.width >= 900.0 {
            let to_world = env
                .objc
                .register_host_selector("convertToWorldSpace:".to_string(), &mut env.mem);
            let wp: CGPoint = msg_send(env, (recv, to_world, CGPoint { x: 0.0, y: 0.0 }));
            if wp.x > 0.5 && wp.x < real_w {
                ui43_extend_color_quad(env, recv, wp.x, real_w, &s);
            }
        }
    }
    if !already && !nested {
        // [2026-12-24 第二十轮] 徽章收藏夹的木框是上中下三块拼的,底块挂着计数文字、不算叶子不会被拉伸,只拉上面两块就上下错位,
        // 所以这一页不拉伸,整页按 1024 设计宽居中(ui43_on_add_child 里同样跳过)。
        let children: id = if ui43_is_kind(env, recv, "AchieveSystemLayer") {
            nil
        } else {
            msg_send(env, (recv, s.children))
        };
        if children != nil {
            let n: crate::mem::GuestUSize = msg_send(env, (children, s.count));
            for i in 0..n {
                let ch: id = msg_send(env, (children, s.oai, i));
                if ch != nil {
                    ui43_stretch_child(env, ch, off, real_w, &s);
                }
            }
        }
        ui43_fill_fishing(env, recv, off, &s);
    }
    if ui43_debug() {
        let cn = ui43_cls_name(env, recv);
        let parent: id = msg_send(env, (recv, s.parent));
        let pn = ui43_cls_name(env, parent);
        log!(
            "[UI43] onEnter {} @{:#x} parent={} → {}",
            cn, rb, pn,
            if nested { "NESTED(skip)" } else if already { "ROOT(done)" } else { "ROOT-SHIFT" }
        );
    }
    for (i, v) in saved.iter().enumerate() {
        env.cpu.regs_mut()[i] = *v;
    }
}

/// [2026-12-24 第二十轮] 钓鱼小游戏里把东西摆到(或移到)屏幕边外的调用点,返回地址已去 Thumb 位。
#[inline]
fn fishing_edge_site(lr: u32) -> bool {
    // 每条消息都要过这一关,先用地址范围筛掉绝大多数。
    (0x15a0e8..=0x1a44b2).contains(&lr) && matches!(
        lr,
        0x1a44b2 | 0x15a34e | 0x15f568 // setPosition::鱼入场、云绕回左边、潜水小人入场
            | 0x1602c2 | 0x15ff0a | 0x16015e | 0x1601c2 // moveFishes: 第一段
            | 0x1602e2 | 0x16017a // moveFishes: 第二段(游出屏幕)
            | 0x1604f4 // moveFishes: 单段横穿
            | 0x160732 | 0x160bcc // goldFishMove:、moveWasts:
            | 0x15a0e8 | 0x15a266 // cloudsMove
            | 0x15f652 | 0x164708 // 潜水小人游过去、游回来
    )
}

/// [2026-12-24 第二十轮] “左左右右”里按背景图宽度或 winSize 摆东西的调用点,返回地址已去 Thumb 位。
#[inline]
fn washroom_edge_site(lr: u32) -> bool {
    matches!(lr, 0x3588a8 | 0x35bd5c | 0x35bdc2)
}

/// [2026-12-24 第二十轮] “左左右右”小游戏的摆放位置。返回 true = 消息已在这里完成。
/// · 右边的粉色卡车摆在“背景图宽 − 100”(-[WashRoomGame setBg]@0x358640):背景换成宽版以后被推到 1746,整辆车跑出屏幕,
///   只剩背景里的车门洞和台阶。扣掉宽版多出来的宽度,回到 924。
/// · 海上的三条帆船漂到 winSize.宽 + 船宽 就跳回 −船宽(-[WashRoomGame updateMiniGame:]@0x35ba68),宽屏上在海面中间
///   凭空消失又凭空冒出来。改成过了真实右边才跳、跳到真实左边外。
fn washroom_edge_fix(env: &mut Environment, sel: SEL, sb: u32, s: &Ui43FastSels) -> bool {
    let regs = *env.cpu.regs();
    let lr = regs[14] & !1u32;
    // 底图打在图集里,4:3 的屏幕也是宽版,同样要扣。
    if lr == 0x3588a8 && sb == s.set_pos {
        let x = f32::from_bits(regs[2]);
        if x > UI43_W {
            env.cpu.regs_mut()[2] = (x - (WIDE_BG_W - UI43_W)).to_bits();
        }
        return false;
    }
    let off = ui43_offset_x(env);
    if off < 1.0 || !ui43_mode() {
        return false;
    }
    match lr {
        // 只有“过没过右边”这一次读位置要扣掉右移量(stret:r0=缓冲区, r1=船)。
        0x35bd5c if sb == s.pos => {
            let boat: id = Ptr::from_bits(regs[1]);
            let mut p: CGPoint = ui43_inner(env, |env| msg_send(env, (boat, sel)));
            p.x -= off;
            env.mem.write(MutPtr::<CGPoint>::from_bits(regs[0]), p);
            true
        }
        0x35bdc2 if sb == s.set_pos => {
            let x = f32::from_bits(regs[2]);
            env.cpu.regs_mut()[2] = (x - off).to_bits();
            false
        }
        _ => false,
    }
}

thread_local! {
    /// moveFishes: 第一段移动的时长被放大了多少倍;原版第二段用的是同一个时长。
    static FISHING_LEG: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) };
}

/// [2026-12-24 第二十轮] 钓鱼小游戏:鱼、垃圾、云、潜水小人的进场点和退场点都是拿 winSize.宽 算在屏幕外的(原版在 4 吋 iPhone 上
/// 就是这样自动变宽)。宽屏下 winSize 对小游戏报 1024,这些点落在画面里,鱼就从海中间冒出来、游到一半消失,小人停在右边露半截。
/// 这里在调用处把参数换算成“拿真实屏宽 W 算”的结果,坐标仍是根层局部坐标(屏幕左边 = −off,右边 = 1024 + off):
/// 屏幕内的目标点按比例铺开,时长按新旧路程之比放大,游动速度不变。只改寄存器,随后照常执行原方法。
fn fishing_edge_fix(env: &mut Environment, is_move: bool) {
    let off = ui43_offset_x(env);
    if off < 1.0 || !ui43_mode() {
        return;
    }
    let regs = *env.cpu.regs();
    let lr = regs[14] & !1u32;
    if !is_move {
        let x = f32::from_bits(regs[2]);
        let nx = match lr {
            0x1a44b2 if x > UI43_W => x + off,
            0x1a44b2 if x >= 0.0 => return,
            0x1a44b2 | 0x15a34e | 0x15f568 => x - off,
            _ => return,
        };
        env.cpu.regs_mut()[2] = nx.to_bits();
        return;
    }
    // +[CCMoveTo actionWithDuration:position:](r2=时长, r3=x, [sp]=y)
    let t = f32::from_bits(regs[2]);
    let x = f32::from_bits(regs[3]);
    let y: f32 = env.mem.read(ConstPtr::<f32>::from_bits(regs[13]));
    let (nx, k) = match lr {
        // 目标点落在整个屏宽上:x 按比例铺开,时长跟着路程走。鱼对象:moveFishes: 存在 [sp+0x24],另两处在 r11。
        0x1602c2 | 0x15ff0a | 0x16015e | 0x1601c2 | 0x160732 | 0x160bcc => {
            let fish: id = if lr == 0x160732 || lr == 0x160bcc {
                Ptr::from_bits(regs[11])
            } else {
                env.mem.read(ConstPtr::<id>::from_bits(regs[13] + 0x24))
            };
            if fish == nil {
                return;
            }
            let pos = env
                .objc
                .register_host_selector("position".to_string(), &mut env.mem);
            let p: CGPoint = ui43_inner(env, |env| msg_send(env, (fish, pos)));
            env.cpu.regs_mut()[0..4].copy_from_slice(&regs[0..4]);
            let nx = x * (UI43_W + 2.0 * off) / UI43_W - off;
            let (px, py) = (p.x, p.y);
            let (d0, d1) = ((x - px).hypot(y - py), (nx - px).hypot(y - py));
            let k = if d0 > 1.0 { d1 / d0 } else { 1.0 };
            FISHING_LEG.with(|c| c.set(k));
            (nx, k)
        }
        // 第二段的目标是 winSize.宽 − 鱼.x,鱼已经摆在真实屏幕外,目标自动正确。
        0x1602e2 | 0x16017a => (x, FISHING_LEG.with(|c| c.get())),
        // 单段横穿:目标同上;从左往右时原版按 winSize.宽 − 鱼.x 算路程,比真实路程少 off。
        0x1604f4 => (x, if x > 1.0 { (x + off) / x } else { 1.0 }),
        // 云:从左边外飘到右边外,一趟 2x − 1024。
        0x15a0e8 | 0x15a266 => {
            let d = 2.0 * x - UI43_W;
            (x + off, if d > 1.0 { (d + 2.0 * off) / d } else { 1.0 })
        }
        // 潜水小人去程:目标 = |起点.x| + winSize.宽,起点已左移,目标自动正确。
        0x15f652 => {
            let d = 2.0 * x - UI43_W;
            (x, if d > 2.0 * off + 1.0 { d / (d - 2.0 * off) } else { 1.0 })
        }
        // 潜水小人回程:目标是写死的 −400。
        0x164708 => {
            let d = UI43_W - 2.0 * x;
            (x - off, if d > 1.0 { (d + 2.0 * off) / d } else { 1.0 })
        }
        _ => return,
    };
    let r = env.cpu.regs_mut();
    r[2] = (t * k).to_bits();
    r[3] = nx.to_bits();
}

/// [2026-12-24 第二十轮] 钓鱼的选关页和游戏页:海浪是 512 宽的图拼的,只够盖 1024 设计宽,宽屏两侧各缺一截(选关页两头断开,
/// 游戏页海面时不时露出底图),用同一张图两侧各补一块(-[FishingLevelChoose init]@0x166388 给更宽的 iPhone 5 屏补第三块就是
/// 这个做法);两丛珊瑚的图外侧是直边、本来贴着屏幕边,挪到真实屏幕边。右移量最大 409.5,小于一块浪的 512,一侧一块就够。
/// 海浪、珊瑚只在 -[FishingGame setBg]@0x15b320 里建,没有触摸判定。只认这两个类和固定尺寸,认不出就什么都不做。
fn ui43_fill_fishing(env: &mut Environment, recv: id, off: f32, s: &Ui43Sels) {
    let game = ui43_is_kind(env, recv, "FishingGame");
    if !game && !ui43_is_kind(env, recv, "FishingLevelChoose") {
        return;
    }
    let children: id = msg_send(env, (recv, s.children));
    if children == nil {
        return;
    }
    let n: crate::mem::GuestUSize = msg_send(env, (children, s.count));
    // 先收齐再动手:补图会改子节点数组。
    let mut kids: Vec<id> = Vec::new();
    for i in 0..n {
        let ch: id = msg_send(env, (children, s.oai, i));
        if ch != nil && ui43_is_kind(env, ch, "CCSprite") {
            kids.push(ch);
        }
    }
    for ch in kids {
        let cs: CGSize = msg_send(env, (ch, s.cs));
        let pos: CGPoint = msg_send(env, (ch, s.pos));
        let (w, h, x, y) = (cs.width, cs.height, pos.x, pos.y);
        if (w - 512.0).abs() < 0.5 {
            if !game {
                // 选关页:两块从 x=0、512 排起,照左边那块补。
                if x.abs() < 0.5 {
                    for nx in [-512.0f32, 1024.0] {
                        ui43_clone_sprite(env, ch, recv, CGPoint { x: nx, y }, s);
                    }
                }
                continue;
            }
            // 游戏页:每块浪带一块副本(在左或在右),两头各再接一块,跟着主块一起动。
            let subs: id = msg_send(env, (ch, s.children));
            let m: crate::mem::GuestUSize = if subs == nil {
                0
            } else {
                msg_send(env, (subs, s.count))
            };
            if m == 0 {
                continue;
            }
            let copy: id = msg_send(env, (subs, s.oai, 0 as crate::mem::GuestUSize));
            let p: CGPoint = msg_send(env, (copy, s.pos));
            let (px, py) = (p.x, p.y);
            let xs = if px < 256.0 {
                [px - 512.0, px + 1024.0]
            } else {
                [px - 1024.0, px + 512.0]
            };
            for nx in xs {
                ui43_clone_sprite(env, copy, ch, CGPoint { x: nx, y: py }, s);
            }
        } else if game
            && (w - 358.0).abs() < 0.5
            && (h - 230.0).abs() < 0.5
            && (x - 179.0).abs() < 2.0
        {
            let _: () = msg_send(env, (ch, s.set_pos, CGPoint { x: x - off, y }));
        } else if game
            && (w - 293.0).abs() < 0.5
            && (h - 239.0).abs() < 0.5
            && (x - 877.0).abs() < 2.0
        {
            let _: () = msg_send(env, (ch, s.set_pos, CGPoint { x: x + off, y }));
        }
    }
}

/// 用同一张纹理再建一块精灵,锚点与层级照抄,挂到 `parent` 的 `at` 处。
fn ui43_clone_sprite(env: &mut Environment, src: id, parent: id, at: CGPoint, s: &Ui43Sels) {
    let mut r = |n: &str| env.objc.register_host_selector(n.to_string(), &mut env.mem);
    let (tex_s, make_s, z_s, add_s) = (
        r("texture"),
        r("spriteWithTexture:"),
        r("zOrder"),
        r("addChild:z:"),
    );
    let tex: id = msg_send(env, (src, tex_s));
    let cls = env.objc.get_known_class("CCSprite", &mut env.mem);
    if tex == nil || cls == nil {
        return;
    }
    let sp: id = msg_send(env, (cls, make_s, tex));
    if sp == nil {
        return;
    }
    let ap: CGPoint = msg_send(env, (src, s.ap));
    let z: i32 = msg_send(env, (src, z_s));
    let _: () = msg_send(env, (sp, s.set_ap, ap));
    let _: () = msg_send(env, (sp, s.set_pos, at));
    let _: () = msg_send(env, (parent, add_s, sp, z));
}

/// [2026-12-24 第二十轮] 宽屏:拍照相框的上下两条补到左右两条。-[CameraLayer table:cellTouched:]@0xabd58 把 9000x_top.png 按
/// 1024 宽的屏幕居中放在顶、底,横向只放大 1.05 倍(0xac1c0/0xac1ca;原版给 4 吋 iPhone 的宽屏另用 1.3 倍),左右两条却按真实宽
/// 贴边,逻辑宽 1664 时两头各空约 200 点没有边框。有效宽加上多出来的屏宽,两头离屏幕边的距离就和 4:3 时一样。
/// 只认把上下两条挂到相框上的两处调用(返回地址 0xac200、0xac20a)。
fn photo_frame_fit(env: &mut Environment) {
    let strip: id = Ptr::from_bits(env.cpu.regs()[2]);
    let off = ui43_offset_x(env);
    if strip == nil || off < 1.0 {
        return;
    }
    let saved = [
        env.cpu.regs()[0],
        env.cpu.regs()[1],
        env.cpu.regs()[2],
        env.cpu.regs()[3],
    ];
    let s = ui43_sels(env);
    let cs: CGSize = msg_send(env, (strip, s.cs));
    if cs.width > 1.0 {
        let sx: f32 = msg_send(env, (strip, s.sx));
        let _: () = msg_send(env, (strip, s.set_sx, sx + 2.0 * off / cs.width));
    }
    for (i, v) in saved.iter().enumerate() {
        env.cpu.regs_mut()[i] = *v;
    }
}

/// [2026-12-24 第二十轮] 宽屏:拍照相框的抽屉。-[CameraLayer initVipPhotoFrame]@0xaac78 把列表的可见宽写死成 5 格
/// (1045,从 x=70 起),4:3 时正好铺到屏幕外,第六个相框要往左拖才露出来;宽屏上六个全看得见,第六个却在可见宽以外,
/// 点了没反应。可见宽改成抽屉两头包角之间的真实宽度(屏宽 − 140),放得下时照原版的写法关掉拖动。抽屉顶边的木纹条是
/// 4 点宽的图固定放大 300 倍(0xab00e,共 1200),宽屏上两头各缺一截,补到屏宽。两处调用:建表(返回地址 0xab1d2,
/// r3=可见宽)和装数据(0xab372,r11=CameraLayer,这时抽屉的各块都已挂好)。4:3 不变。
fn photo_list_fit(env: &mut Environment, lr: u32) {
    let win_w = UI43_W + 2.0 * ui43_offset_x(env);
    let view_w = win_w - 140.0;
    let regs = *env.cpu.regs();
    if lr == 0xab1d2 {
        if view_w > f32::from_bits(regs[3]) {
            env.cpu.regs_mut()[3] = view_w.to_bits();
        }
        return;
    }
    let table: id = Ptr::from_bits(regs[0]);
    let layer: id = Ptr::from_bits(regs[11]);
    if win_w < UI43_W + 1.0 || table == nil || layer == nil || !ui43_is_kind(env, layer, "CameraLayer") {
        return;
    }
    let ivar = |name: &str| -> id {
        match env.objc.object_lookup_ivar(&env.mem, layer, &name.to_string()) {
            Some(slot) => env.mem.read(slot.cast()),
            None => nil,
        }
    };
    let (drawer, frames) = (ivar("frameNode_"), ivar("photoFrameArray_"));
    if drawer == nil || frames == nil {
        return;
    }
    let s = ui43_sels(env);
    let children: id = msg_send(env, (drawer, s.children));
    let n: u32 = msg_send(env, (children, s.count));
    for i in 0..n {
        let child: id = msg_send(env, (children, s.oai, i));
        let cs: CGSize = msg_send(env, (child, s.cs));
        let sx: f32 = msg_send(env, (child, s.sx));
        if sx == 300.0 && cs.width > 0.0 && cs.width * sx < win_w {
            let _: () = msg_send(env, (child, s.set_sx, win_w / cs.width));
        }
    }
    let cell_class = env.objc.get_known_class("PhotoFrameCell", &mut env.mem);
    let cell_size = env.objc.register_host_selector("cellSize".to_string(), &mut env.mem);
    let drag = env.objc.register_host_selector("Drag:".to_string(), &mut env.mem);
    let cell: CGSize = msg_send(env, (cell_class, cell_size));
    let cells: u32 = msg_send(env, (frames, s.count));
    if cells as f32 * cell.width <= view_w {
        let _: () = msg_send(env, (table, drag, false));
    }
    env.cpu.regs_mut()[0..4].copy_from_slice(&regs[0..4]);
}

/// [2026-12-24 第二十轮] 宽屏:进村时把镜头夹进可活动范围。-[VillageLayer resetPosAndZoom]@0x338b8 把初始位置写死在 x=−1438
/// (按 1024 宽的屏幕定的),而没扩过地的村庄可活动范围只有 x 540~2400(-[VillageLayer setAreas]@0x33bb4)。1664 宽的屏幕
/// 右边多露出约 700 点,房子全挤在左边;玩家第一次拖地图时原版 checkBounding 一夹,整个画面猛跳一大截。4:3 只差 62 点,不动。
/// 挂在 initIconParent 上:两条载入路径(0x205dc、0x20a64)都是 resetPosAndZoom → setBkg → initIconParent。夹位置用原版自己的
/// checkBounding;可活动范围查不到或比屏幕窄时不动。修改器的「视角归位」走同一处。
///
/// 黄金岛同样:-[HolidayVillageLayer init]@0x239218 把进岛位置写死成 (−540, −450),1664 宽的屏幕右边露出 44 点地图外的绿底,
/// 拖一下才被夹回去。-[HolidayVillageLayer initVillageLayer]@0x23ce28 里 setAreas 在前、initIconParent 在最后,挂同一处。
pub fn village_view_clamp(env: &mut Environment, layer: id) {
    let off = ui43_offset_x(env);
    if layer == nil || off < 1.0 {
        return;
    }
    let s_area = env.objc.register_host_selector("curVisibleArea".to_string(), &mut env.mem);
    let s_scale = env.objc.register_host_selector("scale".to_string(), &mut env.mem);
    let s_check = env.objc.register_host_selector("checkBounding".to_string(), &mut env.mem);
    let area: CGRect = msg_send(env, (layer, s_area));
    let scale: f32 = msg_send(env, (layer, s_scale));
    if area.size.width * scale + 0.5 < UI43_W + 2.0 * off || area.size.height * scale + 0.5 < 768.0 {
        return;
    }
    let _: () = msg_send(env, (layer, s_check));
}

/// [2026-12-24 第二十轮] 宽屏:拍照界面的相机按钮(快门)放回右上角木牌上。-[CameraLayer init]@0xaa2a8 把木牌贴着 winSize
/// 右上角摆,按钮的 x 却写死成 885+半宽(0xaa6d4,按 1024 宽算),宽屏下木牌空着、按钮落在画面中间。写绝对值,重复进场无害。
fn camera_button_align(env: &mut Environment) {
    let layer: id = Ptr::from_bits(env.cpu.regs()[0]);
    let off = ui43_offset_x(env);
    if layer == nil || off < 1.0 {
        return;
    }
    let Some(slot) = env.objc.object_lookup_ivar(&env.mem, layer, &"item1".to_string()) else {
        return;
    };
    let button: id = env.mem.read(slot.cast());
    if button == nil {
        return;
    }
    let saved = [
        env.cpu.regs()[0],
        env.cpu.regs()[1],
        env.cpu.regs()[2],
        env.cpu.regs()[3],
    ];
    let s = ui43_sels(env);
    let cs: CGSize = msg_send(env, (button, s.cs));
    let pos_sel = env.objc.register_host_selector("position".to_string(), &mut env.mem);
    let set_pos = env.objc.register_host_selector("setPosition:".to_string(), &mut env.mem);
    let pos: CGPoint = msg_send(env, (button, pos_sel));
    let x = 885.0 + cs.width / 2.0 + 2.0 * off;
    let _: () = msg_send(env, (button, set_pos, CGPoint { x, y: pos.y }));
    for (i, v) in saved.iter().enumerate() {
        env.cpu.regs_mut()[i] = *v;
    }
}

/// [2026-12-24 第二十轮] 拍完照的分享页(SharedInterfaceLayer,布局表 share-iPad.plist):左右两根垂下来的藤蔓 share_1.png
/// 贴着 4:3 屏幕的两个上角(x=180 / 847,图宽 361),图的外侧本来就是切齐的。整层居中以后它们停在画面中间,露出两道竖直的切口。
/// 挪回真实屏幕的左右上角。每次进场都写绝对坐标,反复进出、折叠屏换比例都不会越挪越远。
fn shared_vines_align(env: &mut Environment) {
    let layer: id = Ptr::from_bits(env.cpu.regs()[0]);
    if layer == nil {
        return;
    }
    let off = ui43_offset_x(env);
    let saved = [
        env.cpu.regs()[0],
        env.cpu.regs()[1],
        env.cpu.regs()[2],
        env.cpu.regs()[3],
    ];
    let s = ui43_sels(env);
    let mut host_sel = |name: &str| env.objc.register_host_selector(name.to_string(), &mut env.mem);
    let (children_sel, count, at) = (host_sel("children"), host_sel("count"), host_sel("objectAtIndex:"));
    let (pos_sel, set_pos) = (host_sel("position"), host_sel("setPosition:"));
    let children: id = msg_send(env, (layer, children_sel));
    let n: u32 = if children == nil { 0 } else { msg_send(env, (children, count)) };
    for i in 0..n {
        let child: id = msg_send(env, (children, at, i));
        if child == nil || !ui43_is_kind(env, child, "CCSprite") {
            continue;
        }
        let cs: CGSize = msg_send(env, (child, s.cs));
        if (cs.width - 361.0).abs() > 1.5 || (cs.height - 369.0).abs() > 1.5 {
            continue;
        }
        let pos: CGPoint = msg_send(env, (child, pos_sel));
        let x = if pos.x < UI43_W / 2.0 { 180.0 - off } else { 847.0 + off };
        if (pos.x - x).abs() > 0.5 {
            let _: () = msg_send(env, (child, set_pos, CGPoint { x, y: pos.y }));
        }
    }
    for (i, v) in saved.iter().enumerate() {
        env.cpu.regs_mut()[i] = *v;
    }
}

/// [2026-10-24 iPhone Duo] 标题页右下角那组按钮(设置/帮助/更多游戏/切换账号/弹出钮)在较窄的宽屏上挤到画面中间。
/// -[MainMenuScene init]@0xb2dc0 把整屏底图(tag 12281,宽屏下 fs 层换成 1846×768 的 logoiPad_wide.png)放在 winSize 中心、
/// 锚点 0.5,按钮菜单 CCMenu(tag 12282)position=(0,0) 挂在【底图】下;按钮位置由 popoutMenuPosition@0xb3dec 等按
/// winSize.宽 − 按钮宽/2 算(MainMenuScene 在 KEEP_REAL_WIDTH 名单,winSize 是真实宽 W),即假定底图局部原点就是屏幕左边。
/// 原版底图 1024 宽、屏幕也 1024 宽,两者重合;换成 1846 宽的宽版底图后局部原点落在屏幕 W/2 − 923,按钮整体左移 923 − W/2:
/// W=1670 时左移 88 不明显,iPhone Duo 外屏 W=1117 左移 364、11 英寸 iPad W≈1105 左移 370,按钮压住「点击进入游戏」。
/// 修法:进场时把这个菜单的 x 设成 923 − 底图.x(底图 x = W/2),菜单原点回到屏幕左边;弹出/收起动画都在菜单局部坐标里算,
/// 点击判定走 CCMenu 的真实变换,一并跟着对。只认 1846 宽、锚点 0.5、缩放 1 的底图,其余情况不动。
fn main_menu_wide_align(env: &mut Environment) {
    let scene: id = Ptr::from_bits(env.cpu.regs()[0]);
    if scene == nil {
        return;
    }
    let saved = [
        env.cpu.regs()[0],
        env.cpu.regs()[1],
        env.cpu.regs()[2],
        env.cpu.regs()[3],
    ];
    let s = ui43_sels(env);
    let get_child = env.objc.register_host_selector("getChildByTag:".to_string(), &mut env.mem);
    let bg: id = msg_send(env, (scene, get_child, 12281i32));
    if bg != nil && ui43_is_kind(env, bg, "CCSprite") {
        let cs: CGSize = msg_send(env, (bg, s.cs));
        let sx: f32 = msg_send(env, (bg, s.sx));
        let ap: CGPoint = msg_send(env, (bg, s.ap));
        if (cs.width - WIDE_BG_W).abs() < 0.5 && (sx - 1.0).abs() < 1e-3 && (ap.x - 0.5).abs() < 1e-3 {
            let menu: id = msg_send(env, (bg, get_child, 12282i32));
            if menu != nil {
                let pos_sel = env.objc.register_host_selector("position".to_string(), &mut env.mem);
                let set_pos = env.objc.register_host_selector("setPosition:".to_string(), &mut env.mem);
                let bg_pos: CGPoint = msg_send(env, (bg, pos_sel));
                let menu_pos: CGPoint = msg_send(env, (menu, pos_sel));
                let nx = WIDE_BG_W / 2.0 - bg_pos.x;
                if (menu_pos.x - nx).abs() > 0.5 {
                    let _: () = msg_send(env, (menu, set_pos, CGPoint { x: nx, y: menu_pos.y }));
                    let (old_x, bg_x) = (menu_pos.x, bg_pos.x);
                    log!("[宽屏底图] 标题页按钮菜单原点对齐屏幕左边:x {} → {}(底图中心 {})", old_x, nx, bg_x);
                }
            }
        }
    }
    for (i, v) in saved.iter().enumerate() {
        env.cpu.regs_mut()[i] = *v;
    }
}

/// [MoleWorld 宽屏适配·居中偏移 v2] `addChild:` / `addChild:z:` / `addChild:z:tag:` 拦截(r0=父, r2=子):
/// 父是**已右移根层** → 迟到的全宽背景子节点当场拉伸铺满;普通子节点不用管(局部坐标 = 设计坐标,
/// 随根层整体居中)。[ui43_stretch_child] 写的是绝对值(幂等),所以 addChild 链一次添加触发 2~3 次无害,
/// 不需要 (根,子) 去重表——那种表按裸指针记,子节点释放后地址被新背景复用会让新背景永远拉不开。
fn ui43_on_add_child(env: &mut Environment) {
    let recv: id = Ptr::from_bits(env.cpu.regs()[0]);
    let child: id = Ptr::from_bits(env.cpu.regs()[2]);
    if child == nil || !ui43_root_contains(recv.to_bits()) {
        return;
    }
    let off = ui43_offset_x(env);
    if off < 1.0 || ui43_is_kind(env, recv, "AchieveSystemLayer") {
        return;
    }
    let real_w = UI43_W + off * 2.0;
    let saved = [
        env.cpu.regs()[0],
        env.cpu.regs()[1],
        env.cpu.regs()[2],
        env.cpu.regs()[3],
    ];
    let s = ui43_sels(env);
    ui43_stretch_child(env, child, off, real_w, &s);
    for (i, v) in saved.iter().enumerate() {
        env.cpu.regs_mut()[i] = *v;
    }
}

/// [2026-09-16] 宽屏宽版底图按设计锚点对齐。fs 层在宽屏下把 1024×768 整屏底图换成 X_wide.png(1846×768),
/// 宽图是**原画居中、左右各外扩 411** 生成的。游戏按 1024 宽设计摆放:锚点居中的(钓鱼 fishbg)换图后原画
/// 仍对准设计坐标;锚点贴左的(-[MinerGame setBg]@0x1380d8、-[Plow setBg]@0x15359c 都是
/// setAnchorPoint:(0,0) + setPosition:(0,0),再加到 fakeParent 容器上)换图后原画整体偏右 411,矿石/木桩
/// 与底图错位;叠加 UI43 根层右移后左侧还露出下面的村庄。
/// 修法:加进节点树时(addChild:z:tag: 是 cocos2d 所有 addChild 变体的汇合点)把锚点 x 从设计锚点 a
/// 映射成 (a·1024 + 411)/1846,原画左边缘就回到按 1024 宽设计时的位置。只认 contentSize 恰为 1846×768、
/// scaleX=1、锚点 x 恰为 0 或 1 的 CCSprite:映射后的锚点不再是 0/1,重复触发(子类 addChild 转发 super、
/// 同一精灵再次加入)天然幂等;锚点 0.5 映射后仍是 0.5,不用处理。4:3 下只有“左左右右”进这里:它的底图打在图集里,
/// 不经 fs 层换图,任何比例的屏幕都是宽版。
fn wide_bg_align_on_add_child(env: &mut Environment) {
    let child: id = Ptr::from_bits(env.cpu.regs()[2]);
    if child == nil || !ui43_is_kind(env, child, "CCSprite") {
        return;
    }
    let saved = [
        env.cpu.regs()[0],
        env.cpu.regs()[1],
        env.cpu.regs()[2],
        env.cpu.regs()[3],
    ];
    let s = ui43_sels(env);
    let cs: CGSize = msg_send(env, (child, s.cs));
    if (cs.width - WIDE_BG_W).abs() < 0.5 && (cs.height - UI43_H).abs() < 0.5 {
        let sx: f32 = msg_send(env, (child, s.sx));
        let ap: CGPoint = msg_send(env, (child, s.ap));
        if (sx - 1.0).abs() < 1e-3 && (ap.x == 0.0 || ap.x == 1.0) {
            let nx = (ap.x * UI43_W + (WIDE_BG_W - UI43_W) / 2.0) / WIDE_BG_W;
            let _: () = msg_send(env, (child, s.set_ap, CGPoint { x: nx, y: ap.y }));
            static N: AtomicU32 = AtomicU32::new(0);
            if N.fetch_add(1, O) < 20 {
                let (ax, ay) = (ap.x, ap.y);
                log!("[宽屏底图] 1846×768 宽版底图锚点 ({},{}) → ({},{}),原画对齐 1024 设计坐标", ax, ay, nx, ay);
            }
        }
    }
    for (i, v) in saved.iter().enumerate() {
        env.cpu.regs_mut()[i] = *v;
    }
}

/// cocos2d 的默认像素格式:+[CCTexture2D setDefaultAlphaPixelFormat:]@0x2e7c94 写的全局量。1 = RGBA8888,7 = RGBA4444。
const DEFAULT_ALPHA_FORMAT: u32 = 0xb3bce0;
/// 正在按全彩载入宽版底图时,原来的默认像素格式;u32::MAX = 没有在载入。
static WIDE_BG_OLD_FORMAT: AtomicU32 = AtomicU32::new(u32::MAX);

/// [2026-12-24 第二十轮] 宽版整屏底图按 RGBA8888 载入。游戏默认格式是 RGBA4444,每通道只有 16 级:原画是平涂,压了看不出;
/// 两侧外扩的部分有细微明暗,压完变成一块块斑,接缝两边还会各自取整、差出一级。-[CCTexture2D initWithImage:resolutionType:]
/// @0x2e6e28 在 0x2e6f40 读默认格式,最后发 initWithData:pixelFormat:…(0x2e71cc):进门换成全彩,走到那一步就改回去。
/// 万一中途退出(图比最大纹理还大),下一张图进门时先改回去。只认宽版底图的两种尺寸。
fn wide_bg_full_color(env: &mut Environment, sel: &str) {
    let format: MutPtr<u32> = Ptr::from_bits(DEFAULT_ALPHA_FORMAT);
    let old = WIDE_BG_OLD_FORMAT.swap(u32::MAX, O);
    if old != u32::MAX {
        env.mem.write(format, old);
    }
    let image: id = Ptr::from_bits(env.cpu.regs()[2]);
    if sel != "initWithImage:resolutionType:" || image == nil {
        return;
    }
    let r = env.cpu.regs();
    let saved = [r[0], r[1], r[2], r[3]];
    let cg_sel = env.objc.register_host_selector("CGImage".to_string(), &mut env.mem);
    let cg: id = msg_send(env, (image, cg_sel));
    env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
    if cg == nil {
        return;
    }
    let size = crate::frameworks::core_graphics::cg_image::borrow_image(&env.objc, cg).dimensions();
    if matches!(size, (1846, 768) | (1536, 640)) {
        WIDE_BG_OLD_FORMAT.store(env.mem.read(format), O);
        env.mem.write(format, 1);
    }
}

/// [MoleWorld 宽屏适配·居中偏移 v2 · UIKit 子视图] `addSubview:` 拦截(r0=父 view, r2=子 view)。
/// 见 [UI43_VIEWS]:挂到 EAGLView 上、且 frame 完全落在 1024 设计区内的子视图 → x += off 并登记。
/// 按真实 winSize 布局的全屏视图(HUD/整屏网页)不落在设计区里,天然不动。
/// [2026-10-11 触摸 P0] 不右移的 addSubview: 调用点(返回地址,去掉 Thumb 位)。这些视图由 KEEP_REAL_WIDTH 类按真实屏宽摆放,
/// 本来就对:-[InviteFriendsLayer init]@0x188b28 在 0x1897a0~0x18980c 把米米号输入框放在 x = winSize.宽 − 300、宽 220,
/// 0x189c24 addSubview:。dd7e51e 把 InviteFriendsLayer 改成真实宽度后,逻辑宽 1026~1105 的屏(11 英寸 iPad、7:5 安卓平板)上
/// x+w 恰好 ≤ 1025,下面的几何判定把它当成按 1024 设计坐标摆的视图又右移一次:输入框与底框错位、盖住放大镜按钮左侧。
const UI43_SUBVIEW_KEEP_LRS: [u32; 1] = [0x189c28];

fn ui43_on_add_subview(env: &mut Environment) {
    let recv: id = Ptr::from_bits(env.cpu.regs()[0]);
    let child: id = Ptr::from_bits(env.cpu.regs()[2]);
    if child == nil || recv == nil || ui43_view_contains(child.to_bits()) {
        return;
    }
    if UI43_SUBVIEW_KEEP_LRS.contains(&(env.cpu.regs()[14] & !1u32)) {
        return;
    }
    let off = ui43_offset_x(env);
    if off < 1.0 || !ui43_is_kind(env, recv, "EAGLView") {
        return;
    }
    let saved = [
        env.cpu.regs()[0],
        env.cpu.regs()[1],
        env.cpu.regs()[2],
        env.cpu.regs()[3],
    ];
    let sel_frame = env.objc.register_host_selector("frame".to_string(), &mut env.mem);
    let sel_set_frame = env.objc.register_host_selector("setFrame:".to_string(), &mut env.mem);
    let f: CGRect = msg_send(env, (child, sel_frame));
    let (x, w) = (f.origin.x, f.size.width);
    if w > 0.0 && x >= -1.0 && x + w <= UI43_W + 1.0 {
        let nf = CGRect {
            origin: CGPoint { x: x + off, y: f.origin.y },
            size: f.size,
        };
        let _: () = msg_send(env, (child, sel_set_frame, nf));
        ui43_view_add(child.to_bits());
        if ui43_debug() {
            let cn = ui43_cls_name(env, child);
            log!("[UI43] addSubview {} @{:#x} frame.x {}→{} (w={})", cn, child.to_bits(), x, x + off, w);
        }
    } else if ui43_debug() {
        let cn = ui43_cls_name(env, child);
        log!("[UI43] addSubview {} @{:#x} SKIP(非设计区) frame=({},{})", cn, child.to_bits(), x, w);
    }
    for (i, v) in saved.iter().enumerate() {
        env.cpu.regs_mut()[i] = *v;
    }
}

/// [MoleWorld 宽屏适配·虚拟世界换算] stret 消息的 CGPoint 入参:r0=返回缓冲区, r1=self, r2=sel,
/// r3=点.x(位模式), [sp]=点.y。
fn ui43_point_arg(env: &Environment, regs: &[u32; 16]) -> CGPoint {
    let y: f32 = env.mem.read(ConstPtr::<f32>::from_bits(regs[13]));
    CGPoint { x: f32::from_bits(regs[3]), y }
}

/// [MoleWorld 宽屏适配·热路径] 虚拟世界换算用到的全部选择子的 SEL 指针(只解析一次,零分配)。
#[derive(Clone, Copy)]
struct Ui43FastSels {
    pos: u32,
    set_pos: u32,
    dealloc: u32,
    frame: u32,
    set_frame: u32,
    loc_in_view: u32,
    prev_loc_in_view: u32,
    to_world: u32,
    to_world_ar: u32,
    to_node: u32,
    to_node_ar: u32,
    to_ui: u32,
    move_to: u32,
}
fn ui43_fast_sels(env: &mut Environment) -> Ui43FastSels {
    thread_local! {
        static SELS: std::cell::OnceCell<Ui43FastSels> = const { std::cell::OnceCell::new() };
    }
    SELS.with(|c| {
        *c.get_or_init(|| {
            let mut r = |n: &str| {
                env.objc
                    .register_host_selector(n.to_string(), &mut env.mem)
                    .to_bits()
            };
            Ui43FastSels {
                pos: r("position"),
                set_pos: r("setPosition:"),
                dealloc: r("dealloc"),
                frame: r("frame"),
                set_frame: r("setFrame:"),
                loc_in_view: r("locationInView:"),
                prev_loc_in_view: r("previousLocationInView:"),
                to_world: r("convertToWorldSpace:"),
                to_world_ar: r("convertToWorldSpaceAR:"),
                to_node: r("convertToNodeSpace:"),
                to_node_ar: r("convertToNodeSpaceAR:"),
                to_ui: r("convertToUI:"),
                move_to: r("actionWithDuration:position:"),
            }
        })
    })
}

/// [MoleWorld 宽屏适配·热路径] 虚拟世界换算的 SEL 指针快判定,在 [intercept_wants] 粗筛(取类名/选择子串)之前调用。
/// 没有任何登记对象时只付一次原子读;命中选择子之后才去读寄存器。`from_host` 见 [UI43_ROOTS] 注释。
/// 返回 true = 消息已在宿主侧完成(不再派发)。
pub fn intercept_fast(env: &mut Environment, sel: SEL, from_host: bool) -> bool {
    // 钓鱼、左左右右在 init 里就摆好了东西,那时根层还没登记,所以按返回地址另外放行。
    let lr = env.cpu.regs()[14] & !1u32;
    let fishing = fishing_edge_site(lr);
    let washroom = washroom_edge_site(lr);
    if !fishing && !washroom && UI43_ROOTS_LEN.load(O) == 0 && UI43_VIEWS_LEN.load(O) == 0 {
        return false;
    }
    let s = ui43_fast_sels(env);
    let sb = sel.to_bits();
    // ① dealloc:按对象指针清登记表。guest 的 release 和宿主的 release 都会走到这里,
    //    所以不看 from_host;对象一旦释放就必须除名,否则地址复用会张冠李戴。
    if sb == s.dealloc {
        let p = env.cpu.regs()[0];
        if ui43_root_contains(p) {
            ui43_root_remove(p);
            if ui43_debug() {
                log!("[UI43] root dealloc @{:#x}", p);
            }
        }
        if ui43_view_contains(p) {
            ui43_view_remove(p);
        }
        return false;
    }
    // 宿主发起 / 本模块正在转发:一律看真实坐标。
    if from_host || ui43_inner_active(env) {
        return false;
    }
    if fishing && (sb == s.set_pos || sb == s.move_to) {
        fishing_edge_fix(env, sb == s.move_to);
        return false;
    }
    if washroom {
        return washroom_edge_fix(env, sel, sb, &s);
    }
    let kind = if sb == s.pos {
        1
    } else if sb == s.set_pos {
        2
    } else if sb == s.frame {
        3
    } else if sb == s.set_frame {
        4
    } else if sb == s.loc_in_view || sb == s.prev_loc_in_view {
        5
    } else if sb == s.to_world || sb == s.to_world_ar {
        6
    } else if sb == s.to_node || sb == s.to_node_ar || sb == s.to_ui {
        7
    } else {
        0
    };
    if kind == 0 {
        return false;
    }
    let off = ui43_offset_x(env);
    if off < 1.0 {
        return false;
    }
    let regs = *env.cpu.regs();
    match kind {
        // 已右移根层的 position(stret:r0=缓冲区, r1=self)
        1 => {
            if !ui43_root_contains(regs[1]) {
                return false;
            }
            let recv: id = Ptr::from_bits(regs[1]);
            let mut p: CGPoint = ui43_inner(env, |env| msg_send(env, (recv, sel)));
            p.x -= off;
            env.mem.write(MutPtr::<CGPoint>::from_bits(regs[0]), p);
            true
        }
        // 已右移根层的 setPosition:(r0=self, r2=x, r3=y)
        2 => {
            if !ui43_root_contains(regs[0]) {
                return false;
            }
            let recv: id = Ptr::from_bits(regs[0]);
            let p = CGPoint {
                x: f32::from_bits(regs[2]) + off,
                y: f32::from_bits(regs[3]),
            };
            ui43_inner(env, |env| {
                let _: () = msg_send(env, (recv, sel, p));
            });
            true
        }
        // 已右移 UIKit 子视图的 frame(stret:r0=缓冲区, r1=self)
        3 => {
            if !ui43_view_contains(regs[1]) {
                return false;
            }
            let recv: id = Ptr::from_bits(regs[1]);
            let mut f: CGRect = ui43_inner(env, |env| msg_send(env, (recv, sel)));
            f.origin.x -= off;
            env.mem.write(MutPtr::<CGRect>::from_bits(regs[0]), f);
            true
        }
        // 已右移 UIKit 子视图的 setFrame:(r0=self, r2=x, r3=y, [sp]=w, [sp+4]=h)
        4 => {
            if !ui43_view_contains(regs[0]) {
                return false;
            }
            let recv: id = Ptr::from_bits(regs[0]);
            let w: f32 = env.mem.read(ConstPtr::<f32>::from_bits(regs[13]));
            let h: f32 = env.mem.read(ConstPtr::<f32>::from_bits(regs[13] + 4));
            let f = CGRect {
                origin: CGPoint {
                    x: f32::from_bits(regs[2]) + off,
                    y: f32::from_bits(regs[3]),
                },
                size: CGSize { width: w, height: h },
            };
            ui43_inner(env, |env| {
                let _: () = msg_send(env, (recv, sel, f));
            });
            true
        }
        // 坐标换算:只在【白名单代码在问】且确实有根层被右移过时才动
        _ => {
            if UI43_ROOTS_LEN.load(O) == 0 {
                return false;
            }
            let recv: id = Ptr::from_bits(regs[1]);
            let lr = regs[14] & !1u32;
            if !ui43_lr_in_wl(lr) {
                // [2026-10-08 第十二轮] 滚动表格的两处命中判定(见 [UI43_SCROLL_HIT_LRS]):表格挂在已右移根层下才换算。
                if kind != 6 || !UI43_SCROLL_HIT_LRS.contains(&lr) {
                    return false;
                }
                let p = ui43_point_arg(env, &regs);
                let s = ui43_sels(env);
                if !ui43_has_shifted_ancestor(env, recv, &s) {
                    // 查祖先发的宿主消息会改写 r0–r3,放行真方法前恢复入参。
                    env.cpu.regs_mut()[0..4].copy_from_slice(&regs[0..4]);
                    return false;
                }
                let mut q: CGPoint = ui43_inner(env, |env| msg_send(env, (recv, sel, p)));
                q.x -= off;
                // [2026-12-13 第十九轮补查 R19X-STORE-1] 按下判定(0x8fb60):设计 x 落在 [0,1024) 之外的点在原版 iPad 上是屏幕外、
                // 根本按不到,这里让它不命中。建造商店商品表格的判定框比面板宽,原版多出来的那截被屏幕右边截掉;宽屏下露出来,
                // 画的是空白底板,搭在上面的手指却占住表格(CCScrollView 一次只认一根手指),另一指点商品、拖列表都没反应。
                let qx0 = q.x;
                if lr == 0x8fb60 && !(qx0 >= 0.0 && qx0 < UI43_W) {
                    q.x = -1.0e6;
                }
                env.mem.write(MutPtr::<CGPoint>::from_bits(regs[0]), q);
                if ui43_debug() {
                    let (qx, qy) = (q.x, q.y);
                    log!("[UI43] 滚动表格命中 lr={:#x} 世界点 → 设计 ({:.0},{:.0})", lr, qx, qy);
                }
                return true;
            }
            let out: CGPoint = match kind {
                5 => {
                    let view: id = Ptr::from_bits(regs[3]);
                    let mut p: CGPoint = ui43_inner(env, |env| msg_send(env, (recv, sel, view)));
                    // view==nil 返回窗口(竖屏)坐标,横轴不在 x 上,不动。
                    if view != nil {
                        p.x -= off;
                    }
                    p
                }
                6 => {
                    let p = ui43_point_arg(env, &regs);
                    let mut q: CGPoint = ui43_inner(env, |env| msg_send(env, (recv, sel, p)));
                    q.x -= off;
                    // [2026-11-07 第十九轮 R19-C-1] 建造商店分类页/商品页「吞触摸带」的世界点夹进设计宽:
                    // -[NewStyleStoreMenuView ccTouchBegan:withEvent:]@0x3b76b4、-[NewStyleStoreItemsView ccTouchBegan:withEvent:]@0x3bda3c
                    // 拿 CGRectContainsPoint({0,0,winSize.w,582}, 世界点)(0x3b77aa/0x3bda32)决定吞不吞,原版 iPad 上这条带就是整屏
                    // 下部,底栏按钮都在带内、商店开着时点不到。宽屏下 winSize 与世界点都被虚拟化,带只覆盖真实 [off, off+1024],
                    // 两侧条带被拉伸的商店底板盖着、看着仍是商店,点进去却先到 HUD 的 CCMenu,点中被盖住的免费贝壳、好友等按钮。
                    // 这两处世界点只用于紧接着的这次判定,夹紧没有其它副作用。
                    if lr == 0x3b778c || lr == 0x3bdb14 {
                        q.x = q.x.clamp(0.0, UI43_W - 1.0);
                    }
                    q
                }
                _ => {
                    let mut p = ui43_point_arg(env, &regs);
                    p.x += off;
                    ui43_inner(env, |env| msg_send(env, (recv, sel, p)))
                }
            };
            env.mem.write(MutPtr::<CGPoint>::from_bits(regs[0]), out);
            if ui43_debug() {
                static N: AtomicU32 = AtomicU32::new(0);
                let n = N.fetch_add(1, O);
                if n < 40 || n % 200 == 0 {
                    let (ox, oy) = (out.x, out.y);
                    let lr = env.cpu.regs()[14] & !1u32;
                    log!("[UI43] conv#{} kind={} lr={:#x} → ({:.0},{:.0})", n, kind, lr, ox, oy);
                }
            }
            true
        }
    }
}
/// [MoleWorld 宽屏适配·UI 4:3 虚拟化] MOLE_UI43=1 是否开启(winSize 返回 1024x768)。环境变量只解析一次。
fn ui43_mode() -> bool {
    static FORCED: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
    // [同步 iOS 2026-09-16] 移植自 iOS 分支 c9ad2b6:桌面靠启动器 export MOLE_UI43=1;iOS 没有环境变量,
    // 宽屏(--fill-screen 算出的逻辑屏比 4:3 宽)时自动开。MOLE_UI43=0/1 仍可覆盖。
    // [2026-10-05 v0.0.8] 安卓同 iOS:入口已带 --fill-screen,也没有环境变量,宽屏时自动开(否则 UI 弹框贴左)。桌面默认值不变。
    match *FORCED.get_or_init(|| std::env::var("MOLE_UI43").ok().map(|v| v != "0")) {
        Some(forced) => forced,
        // [2026-12-24 第二十轮] 是否宽屏不缓存:手机、平板的逻辑屏在游戏读屏幕尺寸之前还会按画布重算(先竖后横、信箱窗口、
        // 分屏里启动),而本函数从第一条消息起就被粗筛调用;以前那时算一次就定死,之后逻辑屏变宽,弹框会整局贴左。
        None => {
            (cfg!(any(target_os = "ios", target_os = "android"))
                || crate::window::test_canvas_active())
                && crate::window::is_widescreen()
        }
    }
}

/// [扫描修 2026-09-15] F9-4/F9-8 取游戏本地化文案:[[NSBundle mainBundle] localizedStringForKey:key value:@"" table:nil]
/// (与原版 onSharedToWeChat / DailySignLayer checkNetWork 的取法一致)。返回 autoreleased/静态串,调用方不释放。
/// 宿主方法签名是 (id,id,id)->id,参数类型已逐个对齐。
fn game_localized_string(env: &mut Environment, key: &'static str) -> id {
    let bundle_cls = env.objc.get_known_class("NSBundle", &mut env.mem);
    if bundle_cls == nil {
        return nil;
    }
    let main_s = island_sel(env, "mainBundle");
    let bundle: id = msg_send(env, (bundle_cls, main_s));
    if bundle == nil {
        return nil;
    }
    let k = crate::frameworks::foundation::ns_string::get_static_str(env, key);
    let empty = crate::frameworks::foundation::ns_string::get_static_str(env, "");
    let loc_s = island_sel(env, "localizedStringForKey:value:table:");
    msg_send(env, (bundle, loc_s, k, empty, nil))
}

/// [扫描修 2026-09-15] F9-4/F9-8/F12-10 用游戏自带 MessageBox 弹提示,逐参数照原版调用序列:
///   [[MessageBox sharedInstance] showWithTarget:target selector:callback title:nil message:msg type:type vipgold:0]
///   取证:-[SharedInterfaceLayer onSharedToWeChat]@0x1a5e8e 与 -[GameManager showNetworkErrorMessage]@0x26f3c 用 type 6
///   (buttonok → onButtonOK: 只关框,target/selector 传 0);-[DailySignLayer checkNetWork]@0x39a4ac 用 type 8 带回调
///   (buttonok1 → onButtonOK1:@0xcb650 关框后 [targetCallback_ performSelector:selector_])。
/// ABI:该方法 6 个参数,touchHLE 宿主 msg_send 只实现到"接收者+选择子+5 个参数"(objc/methods.rs impl_HostIMP 到 P5)。
///   AAPCS 下 r2=target、r3=selector,栈 sp+0=title、sp+4=message、sp+8=type、sp+0xc=vipgold;write_next_arg 按槽顺序连续写,
///   u64 低 32 位先写(abi.rs u64::to_regs)→ 把 type(低)与 vipgold(高,恒 0)合成一个 u64 放在第 5 个参数,
///   落到 sp+8/sp+0xc,与分开传逐字节相同。MessageBox 是游戏自己实现的方法,msg_send 不做类型校验。
/// 只能在非 drawScene/mainLoop 帧栈的钩子里调用(菜单/按钮回调);会打乱 r0-r3,由调用方处理。返回是否真的发出了弹框消息。
fn show_game_message_box(
    env: &mut Environment,
    message: id,
    box_type: u32,
    target: id,
    callback: SEL,
) -> bool {
    if message == nil {
        return false;
    }
    let mb_cls = env.objc.get_known_class("MessageBox", &mut env.mem);
    if mb_cls == nil {
        return false;
    }
    let sh = island_sel(env, "sharedInstance");
    let mb: id = msg_send(env, (mb_cls, sh));
    if mb == nil {
        return false;
    }
    let show_s = island_sel(env, "showWithTarget:selector:title:message:type:vipgold:");
    let type_and_vipgold: u64 = box_type as u64; // 低 32 位 = type,高 32 位 = vipgold(0)
    let _: () = msg_send(env, (mb, show_s, target, callback, nil, message, type_and_vipgold));
    true
}

/// 淘米通行证组件的超时提示(TMALocalizable.strings 的 REQUEST_TIME_OUT,感叹号是半角)。
const TMA_REQUEST_TIME_OUT: &str = "请求超时，请稍后重试!";

/// [2026-10-05 官网账号中心] 原版账号菜单里交给官网办的按钮 → (标题, 提示)。
fn account_menu_web_hint(sel: &str) -> Option<(&'static str, &'static str)> {
    match sel {
        "passwordModButtonSelected" => Some((
            "修改密码",
            "游戏里不能改密码了,请到官网 moleworld.net/account 的「修改密码」里改。新密码是 6~15 位英文字母或数字,官网、2016 联机版和摩尔庄园HD 同时生效。",
        )),
        "passwordForgotButtonSelected" | "passwordRetrieveButtonSelected" => Some((
            "找回密码",
            "请到官网 moleworld.net/account 的「找回密码」,填你的米米号(就是 QQ 号),到这个 QQ 的邮箱里点链接重置密码。",
        )),
        "applyIDButtonSelected" => Some((
            "申请米米号",
            "请到官网 moleworld.net/account 注册:填 QQ 号和注册口令(看 QQ 群公告)。米米号就是你的 QQ 号,密码注册后在网页上显示。",
        )),
        _ => None,
    }
}

/// 弹一个只有「知道了」的系统提示框(UIAlertView;touchHLE 的实现排队挂在 keyWindow 最上层,原版账号菜单之上也看得见)。
fn show_system_alert(env: &mut Environment, title: &'static str, text: &'static str) {
    let cls = env.objc.get_known_class("UIAlertView", &mut env.mem);
    if cls == nil {
        return;
    }
    // 不能用 initWithTitle:message:delegate:cancelButtonTitle:otherButtonTitles:——它带可变参数,
    // touchHLE 不支持宿主调宿主的可变参数消息(methods.rs 直接 panic)。改成 init 后逐项设置。
    let alloc = island_sel(env, "alloc");
    let init = island_sel(env, "init");
    let set_title = island_sel(env, "setTitle:");
    let set_message = island_sel(env, "setMessage:");
    let add_button = island_sel(env, "addButtonWithTitle:");
    let set_cancel = island_sel(env, "setCancelButtonIndex:");
    let show = island_sel(env, "show");
    let t = crate::frameworks::foundation::ns_string::get_static_str(env, title);
    let m = crate::frameworks::foundation::ns_string::get_static_str(env, text);
    let ok = crate::frameworks::foundation::ns_string::get_static_str(env, "知道了");
    let a: id = msg_send(env, (cls, alloc));
    let a: id = msg_send(env, (a, init));
    let _: () = msg_send(env, (a, set_title, t));
    let _: () = msg_send(env, (a, set_message, m));
    let idx: i32 = msg_send(env, (a, add_button, ok));
    let _: () = msg_send(env, (a, set_cancel, idx));
    let _: () = msg_send(env, (a, show));
    release(env, a);
}

/// [扫描修 2026-09-15] F11-1 照搬 -[MainMenuScene onButtonChangeIDSelected:]@0xb523c 开头的守卫:
///   0xb5282 isEnable(+235,槽 0xb03fa0)==0 → 返回;0xb5298 isClickingMenu(+268,槽 0xb03fac)!=0 → 返回。
///   偏移从 guest 的 _OBJC_IVAR 槽现读(兼容 touchHLE 非脆弱 ivar 修正写回),不写死。只读内存、不发消息、不碰寄存器。
///   返回 Some(isEnable 字节指针)= 守卫通过(原版会继续往下走);None = 守卫不通过或槽值异常,调用方一律放行原方法。
fn mainmenu_change_id_guard(env: &Environment, scene: u32) -> Option<MutPtr<u8>> {
    if scene == 0 {
        return None;
    }
    let off_enable: u32 = env.mem.read(ConstPtr::<u32>::from_bits(0xb03fa0));
    let off_clicking: u32 = env.mem.read(ConstPtr::<u32>::from_bits(0xb03fac));
    // MainMenuScene 的 ivar 都在 0x120 以内;越界说明槽没按预期初始化,放弃(宁可保持原样也不乱读写内存)。
    if off_enable == 0 || off_enable >= 0x1000 || off_clicking == 0 || off_clicking >= 0x1000 {
        return None;
    }
    let enable_ptr: MutPtr<u8> = Ptr::from_bits(scene + off_enable);
    let enable: u8 = env.mem.read(enable_ptr);
    let clicking: u8 = env
        .mem
        .read(ConstPtr::<u8>::from_bits(scene + off_clicking));
    if enable == 0 || clicking != 0 {
        return None;
    }
    Some(enable_ptr)
}

/// [扫描修 2026-09-15] F11-3 compare 前按原版算法补算远端 upgradePercent(详见 intercept 里的调用点注释)。
/// 与 +[GameDataCompareLayer compareRemoteGameDataWithLocalOne] 自己的前置条件一致:远端 mapdata 为空时原版直接
/// updateInfoToServer 返回 YES、根本不比进度,这里也不动;remoteUserInfoData 为 nil 同样不动。
fn sync_remote_upgrade_percent(env: &mut Environment) {
    let gd_cls = env.objc.get_known_class("GameData", &mut env.mem);
    if gd_cls == nil {
        return;
    }
    let sh = island_sel(env, "sharedInstance");
    let gd: id = msg_send(env, (gd_cls, sh));
    if gd == nil {
        return;
    }
    let rmd_s = island_sel(env, "remoteMapData");
    let rmd: id = msg_send(env, (gd, rmd_s));
    if rmd == nil {
        return;
    }
    let md_s = island_sel(env, "mapdata");
    let md: id = msg_send(env, (rmd, md_s));
    if md == nil {
        return;
    }
    let cnt_s = island_sel(env, "count");
    let cnt: crate::mem::GuestUSize = msg_send(env, (md, cnt_s));
    if cnt == 0 {
        return;
    }
    let rui_s = island_sel(env, "remoteUserInfoData");
    let rui: id = msg_send(env, (gd, rui_s));
    if rui == nil {
        return;
    }
    // -[GameData calculatePercent:]@0x7a730 与 -[UserInfoData upgradePercent] 都是游戏方法,返回值按寄存器原样透传(u32)。
    let calc_s = island_sel(env, "calculatePercent:");
    let pct: u32 = msg_send(env, (gd, calc_s, rui));
    let get_s = island_sel(env, "upgradePercent");
    let old: u32 = msg_send(env, (rui, get_s));
    let set_s = island_sel(env, "setUpgradePercent:");
    let _: () = msg_send(env, (rui, set_s, pct));
    log!(
        "[MOLECHEAT] 在线:云存档 compare 前按原版 calculatePercent: 补算远端 upgradePercent {} → {}",
        old,
        pct
    );
}

// ───── [2026-09-24 第四轮 K5] 岛会话网络门「按调用点放行」表 ─────
// 岛会话期(ISLAND_ENTER_WINDOW>0 || ON_ISLAND || ISLAND_LOADING)intercept 把 (任意类, isReachable) 与
// (NetworkManager, isConnected) 顶成在线,这是进岛链与岛上触摸的刚需;但岛 HUD / 面板上一批纯联网按钮的原版离线分支
// 也被一起顶掉了。下面两张表收的就是这些按钮回调里的门:调用方 LR 命中就不顶,落到 match 的 `_ => {}` 放行真 getter
// (两条臂写 r0 之前都没有宿主 msg_send,r0/r1 原样),玩家在岛上看到的就是主村离线时同一句原版提示。
// 只收按钮回调里的点:进岛链(HolidayVillageLayer/SceneMannager/LoadingHoliday/NewSceneEditMenuLayer)与岛上触摸派发上的门一个不收。
// 写法:LR = blx 指令地址 + 4,带 Thumb 位;严格升序(binary_search);每条注释写「类.方法 + blx 地址 + 假分支原版文案」。
// 下面的编译期自检保证升序与 Thumb 位(历史上 0x24bec2 漏 Thumb 位让整条门静默失效)。

/// [2026-09-24 第四轮 K5] 岛会话期 (c, "isReachable") 通配臂【不】顶成 1 的调用点。
const ISLAND_OFFLINE_REACHABLE_LRS: &[u32] = &[
    // [I8-04] -[UserInfoLayer checkActivityStatus] blx@0x5997a;假分支 0x59a1e 直接返回(不调度 onGetActivityStatusTimeOut、
    //   不发 getActivityStatus)。正常到不了(下一条门已先拦住),收它是兜 onReturnToActionCenterPage 等别的入口。
    0x5997f,
    // [I8-04] -[UserInfoLayer onButtonActionFunctionsSelected:] 活动中心按钮 blx@0x5a42c;假分支 0x5a504 MessageBox
    //   ACTION_CENTER_NETWARNING「该功能需要联网才能使用哦」(不走 checkActivityStatus → onGetActivityStatusTimeOut →
    //   showActionCenterLayer:那条链会置 GameData.hasShowedNewActivities_ 内存标志并去 +[InGameScene scene] 懒建主村场景)。
    //   ★同一方法假分支弹框之后 0x5a5ae isReachable(LR 0x5a5b3)/0x5a5ce isConnected(LR 0x5a5d3)是「可达却未连上就
    //   disconnect + setState:2 + establishConnection 重连」,【不能收】:让它们继续被顶成在线,重连分支才保持不走。
    0x5a431,
    // [I8-03] -[UserInfoLayer onButtonCustomServiceFunctionsSelected:] 客服入口 blx@0x5aad4;假分支 0x5ab8a
    //   MessageBox ACTION_CENTER_NETWARNING(不去建 CustomerServiceLayer)。
    0x5aad9,
    // [2026-09-25 第五轮遗留 E] -[SharedInterfaceLayer onSharedToWeChat]@0x1a5d2c 分享层「微信」图标 blx@0x1a5d8e
    //   (本方法只有这一道门,没有 isConnected 门);假分支 0x1a5e3e MessageBox SINAWEIBO_NO_CONNECT type 6
    //   「哎呀，连接不上互联网呢，真遗憾，不如以后再分享吧！」,留在分享层。
    //   岛上入口:建造 → 商店菜单「相机」(-[NewStyleStoreMainLayer init] 岛分支 0x3aea20 的 4 项菜单 返回/相机/编辑/VIP
    //   含相机,onButtonCameraSelected:@0x3b1c20 无场景门;-[CameraLayer showWithTarget:selector:] 0xaabfc 对场景 10 挂到
    //   NewGameManager curScene)→ 拍照(0xac778 addImageChildWithUIImage: 弹分享层)→ 分享层 ccTouchEnded: 0x1a584e tag 5
    //   (微信图标是 -[SharedInterfaceLayer init] 0x1a5112 另建的 share_wechat.png,0x1a5174 setTag:5,摆在 tag 4 图标正下方
    //   y = y4 − 0.4×(两图高度和);布局表里的 share_5.png 在 0x1a5080 以 tag 4 加入,是微博入口 onSharedToSinaWeibo)。
    //   以前被顶成可达,走 0x1a5e38 sendImageContentToWX: → +[WXApi isWXAppInstalled](宿主 canOpenURL:
    //   对自定义 scheme 恒 NO)→ 0x12f00 UIAlertView「温馨提醒 / WE_CHAT_VERSION_TOO_LOW」,与主村离线、与同层微博入口
    //   (F9-8 已照原版弹 SINAWEIBO_NO_CONNECT)都不一致。离线时真 getter 读 +180 isReachable_ 恒 0(init 0xe037c 写 0,
    //   updateReachable: 的 SCNetworkReachabilityGetFlags 在 !network_access 下恒不可达),放行即走原版假分支。
    0x1a5d93,
    // [I8-03] -[WrapperManager userSelectedAdWallFromPlatform:] 免费贝壳墙选平台 blx@0x2627ac;假分支 0x262886
    //   UIAlertView AD_NOT_AVAIL_TITLE / NETWORK_NOT_AVAIL(不去拉起广告墙平台)。
    0x2627b1,
    // [I8-03] -[WrapperManager addVipGoldByAllAdWalls] blx@0x262ac8;假分支 0x262b30 直接返回(不去各广告墙查积分)。
    0x262acd,
    // [I8-03/I5-05] -[NewSceneQuestLayer onButtonShare] 岛任务面板「分享」blx@0x32d6e2;假分支 0x32d716 SINAWEIBO_NO_CONNECT
    //   (不走 0x32d70e takeScreenshotGetShareReward: 截图写相册 + 微博分享)。★不收同类 checkErrorMessage 的 0x32d4d9:
    //   那是接任务前的网络自检,放行会让岛上每次接任务都弹断网框。
    0x32d6e7,
    // [I8-03] -[DailyQuestLayer onButtonShare] 日常任务面板「分享」blx@0x3459a6;假分支 0x3459da SINAWEIBO_NO_CONNECT。
    0x3459ab,
    // [I9-02/I8-02] -[ExchangeCenterLayer showWithTarget:selector:] blx@0x376e46;假分支 0x376eaa
    //   showMessage: GET_EXCHANGE_INFO_ERROR + showTable:(无转圈层、不发包)。
    0x376e4b,
    // [I8-03] -[CustomerServiceLayer onButtonHotQuestionSelected] 热门问题 blx@0x3a4a70;假分支 0x3a4abc MessageBox IAP_NETWORK_ERROR
    //   (不进 showFeedbackWithModule:)。下面三个按钮同构,各自两道门都已 re.py annot 逐条核对。
    0x3a4a75,
    // [I8-03] -[CustomerServiceLayer onButtonOnlineQuestionSelected] 在线提问 blx@0x3a4bb4;假分支 0x3a4c00 IAP_NETWORK_ERROR。
    0x3a4bb9,
    // [I8-03] -[CustomerServiceLayer onButtonGameForumSelected] 游戏论坛 blx@0x3a4cf8;假分支 0x3a4d44 IAP_NETWORK_ERROR。
    0x3a4cfd,
    // [I8-03] -[CustomerServiceLayer onButtonLookRecallSelected] 找回 blx@0x3a4e3c;假分支 0x3a4e88 IAP_NETWORK_ERROR。
    0x3a4e41,
    // [2026-09-16 E-01,本轮并入表] -[NewStyleStoreMainLayer onItemsMenuSelected:] 0x11 号菜单项「免费贝壳」blx@0x3b23c0;
    //   假分支弹 IAP_NETWORK_ERROR「咦，你的设备没有连接网络哦」,不进 onBuyVIPGold:。
    //   (同类的 -[NewStyleStoreMainLayer onBuyVIPGold:] 门 0x3b2a8f 不收,那道门离线不可达:充值档 itemid 1..7 被 SHELLHOOK
    //   (objc/messages.rs)整段接管;itemid 8 在 0x3b29c4 `cmp r2,#8` 就转去广告墙分支;其余 itemid 在 0x3b2a5e
    //   getShopItemData: 取不到(100_0.dat 只有 1..7)、0x3b2a68 直接返回。)
    0x3b23c5,
];

/// [2026-09-24 第四轮 K5] 岛会话期 (NetworkManager, isConnected) 臂【不】顶成 1 的调用点。
const ISLAND_OFFLINE_CONNECTED_LRS: &[u32] = &[
    // [I8-04] -[UserInfoLayer checkActivityStatus] blx@0x59998;假分支同上 0x59a1e 直接返回。
    0x5999d,
    // [I8-04] -[UserInfoLayer onButtonActionFunctionsSelected:] 活动中心按钮 blx@0x5a44c;假分支同上 0x5a504
    //   ACTION_CENTER_NETWARNING。(0x5a5d3 不收,理由见 isReachable 表同名条目。)
    0x5a451,
    // [I9-02/I8-02] -[ExchangeCenterLayer showWithTarget:selector:] blx@0x376e64;假分支同上 GET_EXCHANGE_INFO_ERROR。
    0x376e69,
    // [I8-03] CustomerServiceLayer 四个按钮的第二道门(isReachable 为真才走到这里),假分支同上 IAP_NETWORK_ERROR:
    //   onButtonHotQuestionSelected blx@0x3a4a8e。
    0x3a4a93,
    //   onButtonOnlineQuestionSelected blx@0x3a4bd2。
    0x3a4bd7,
    //   onButtonGameForumSelected blx@0x3a4d16。
    0x3a4d1b,
    //   onButtonLookRecallSelected blx@0x3a4e5a。
    0x3a4e5f,
    // [2026-09-25 第五轮遗留 E] 刻意不收(已查实岛上点不到):-[UserInfoLayer onButtonBindingAccountSelected:] blx@0x5ad1e
    //   (LR 0x5ad23)与 -[UserInfoLayer displayAccountBindingLayer] blx@0x5c89e(LR 0x5c8a3)。bindingAccountButton_(+324)
    //   在 -[UserInfoLayer init] 0x562e0 setVisible:NO(选择子取自 0x54c30 存的 SEL,r2=0;岛 HUD NewSceneUserInfoLayer
    //   经 0x2573e0 [super init] 同样走到);此后只有 showAccountBindingButton:@0x5c730 会改它的可见性,而它在 0x5c768 要求
    //   curSceneId==1,岛上恒为 10;-[CCMenu itemForTouch:] 0x2ce878/0x2ce972 跳过不可见项。离线时
    //   GameData._hasGotAccountBindingReward(+1036)不存档、init 写 0,调 showAccountBindingButton: 让它显形的全是联网回包。
    //   原版假分支 0x5ad8c 是 MessageBox ACTION_CENTER_NETWARNING「该功能需要联网才能使用哦！」。万一将来要收,只能收 0x5ad23:
    //   真分支 0x5ad74 已先弹 showLoadingLayer,单收 0x5c8a3 会让 displayAccountBindingLayer 在 0x5c992 直接返回、不调度
    //   0x5c8ea 的 8 秒 onGetAccountStatusTimeOut,变成永久转圈。
];

/// [2026-09-24 第四轮 K5] 编译期自检:LR 表严格升序且每条带 Thumb 位,不满足就编译失败。
const fn island_lr_table_ok(t: &[u32]) -> bool {
    let mut i = 0;
    while i < t.len() {
        if t[i] & 1 == 0 {
            return false;
        }
        if i > 0 && t[i - 1] >= t[i] {
            return false;
        }
        i += 1;
    }
    true
}
const _: () = assert!(island_lr_table_ok(ISLAND_OFFLINE_REACHABLE_LRS));
const _: () = assert!(island_lr_table_ok(ISLAND_OFFLINE_CONNECTED_LRS));

/// [2026-09-24 第四轮 K5] 调用方 LR 是否命中表。LR 先补 Thumb 位再查(Thumb 代码里的 blx 返回址本就是奇数,补位只为容错)。
/// 只读寄存器,不发消息。
fn island_lr_in(env: &Environment, table: &[u32]) -> bool {
    table.binary_search(&(env.cpu.regs()[14] | 1)).is_ok()
}

/// [2026-10-07 第十一轮 R11-P1-1] 安全地读客体内存里的一个 u32(避开空页与未对齐地址);只读,不发消息。
fn peek_u32(env: &Environment, addr: u32) -> Option<u32> {
    if addr < 0x1000 || addr & 3 != 0 {
        return None;
    }
    Some(env.mem.read(ConstPtr::<u32>::from_bits(addr)))
}

/// [2026-10-07 第十一轮 R11-P1-1] 按游戏自己的 ivar 偏移槽读对象字段(touchHLE 运行时会修正偏移并写回槽)。
fn peek_ivar(env: &Environment, obj: u32, slot: u32) -> Option<u32> {
    let off = peek_u32(env, slot)?;
    peek_u32(env, obj.checked_add(off)?)
}

/// [2026-10-07 第十一轮 R11-P1-1] 摆放中又来一次放置的诊断(零行为改动)。原版 -[Porter attachObjectWithHouseLevel:data:]
/// @0x298bc 直接覆盖 objSprite 不摘旧精灵,旧的那件变成永久红色、选不中、不进存档、重开就消失的「孤儿」——与测试者 10-07
/// 「占卜屋建筑卡在红区、摆放模式下移不动、强退后消失」的三条症状对得上。正常收尾(finishBuild 0x2c08a、cancelOperation)都会
/// 清 objSprite,所以 attach 入口时 objSprite≠0 就是孤儿的准确信号。这里只读 guest 内存记一行日志:r7 帧链上 6 层返回地址
/// (看出是哪条入口触发)、新旧物件 ID、Porter.state/editObj、EditMenuLayer 是否挂着与 isDivineGoods,供测试者回传
/// touchHLE_log.txt 定位来源。不发宿主消息、不改寄存器,在帧栈上也安全;返回后原方法照常执行。
fn porter_reattach_diag(env: &Environment) {
    let porter = env.cpu.regs()[0];
    let Some(sprite) = peek_ivar(env, porter, 0xb03284) else {
        return;
    };
    if sprite == 0 {
        return;
    }
    let new_data = env.cpu.regs()[3];
    let new_id = peek_ivar(env, new_data, 0xb03c2c);
    let old_data = peek_ivar(env, porter, 0xb0327c).unwrap_or(0);
    let old_id = peek_ivar(env, old_data, 0xb03c2c);
    let state = peek_ivar(env, porter, 0xb03290);
    let edit_obj = peek_ivar(env, porter, 0xb03280);
    let mut chain = vec![env.cpu.regs()[14]];
    let mut fp = env.cpu.regs()[7];
    for _ in 0..6 {
        let (Some(next), Some(lr)) = (peek_u32(env, fp), peek_u32(env, fp.wrapping_add(4))) else {
            break;
        };
        chain.push(lr);
        if next <= fp {
            break;
        }
        fp = next;
    }
    let chain: Vec<String> = chain.iter().map(|a| format!("{:#x}", a)).collect();
    let eml = peek_u32(env, 0xb4097c).unwrap_or(0);
    let eml_parent = peek_ivar(env, eml, 0xb06eec);
    let divine = peek_u32(env, 0xb03420)
        .and_then(|off| eml.checked_add(off))
        .filter(|&a| eml != 0 && a >= 0x1000)
        .map(|a| env.mem.read(ConstPtr::<u8>::from_bits(a)));
    log!(
        "[摆放诊断] 摆放中又来一次放置:旧精灵 {:#x} 将成为孤儿(红色、选不中、不进存档);旧物件 {:?} → 新物件 {:?};\
         Porter.state={:?} editObj={:?};EditMenuLayer={:#x} 挂着={:?} isDivineGoods={:?};返回地址链 {}",
        sprite,
        old_id,
        new_id,
        state,
        edit_obj,
        eml,
        eml_parent.map(|p| p != 0),
        divine,
        chain.join(" ← ")
    );
}

/// [2026-10-28] 刚 attach 过一件物件,等运行循环受理点检查它是不是落在红色(放不下)的位置。
static PORTER_FREE_SPOT_PENDING: AtomicBool = AtomicBool::new(false);

pub fn porter_free_spot_pending() -> bool {
    PORTER_FREE_SPOT_PENDING.load(O)
}

/// 往外找空位的最大圈数(以格为单位;第 r 圈 8r 个格)。12 圈约 600 次判定,只在放下那一刻跑一次。
const PORTER_FREE_SPOT_MAX_RING: i32 = 12;
/// [2026-10-29 R18-D-1] 判定通过、挪过去后重判仍是红色(底边未扩建)的最多试挪次数;每次挪都会带动视角。
const PORTER_FREE_SPOT_MAX_MOVES: i32 = 4;

/// [2026-12-24 第二十轮] 把手上的物件放到指定的格,镜头跟过去。镜头没缩放时就是原版 -[Porter moveToBaseTile:]@0x2fbb8。
/// 镜头缩放过时原版对不上:它按没缩放的坐标挪镜头(0x2fd10~0x2fd50);放大超过 1 倍时干脆不认传进来的格,把物件改放到挪完之后的
/// 屏幕中央(0x2fd84 → 0x2fe4a),逐格试放永远落在别处,镜头还会跳走。这时照它的步骤直接放到那一格,镜头按实际倍数对准,
/// 确认按钮照 -[Porter touchEnd:]@0x30d8a 的写法跟过去。
fn porter_put_on_tile(env: &mut Environment, porter: id, tile: id) {
    let village = crate::mole_dev::main_village_layer(env);
    let scale: f32 = if village == nil {
        1.0
    } else {
        let s = island_sel(env, "scale");
        msg_send(env, (village, s))
    };
    let offs = (
        peek_u32(env, 0xb032a4), // baseTile
        peek_u32(env, 0xb032a0), // lastBaseTile
        peek_u32(env, 0xb03284), // objSprite
        peek_u32(env, 0xb0327c), // objData
    );
    let (Some(base), Some(last), Some(sprite), Some(data)) = offs else {
        return;
    };
    if (scale - 1.0).abs() < 0.001 {
        let s = island_sel(env, "moveToBaseTile:");
        let _: () = msg_send(env, (porter, s, tile));
        return;
    }
    let field = |off: u32| MutPtr::<id>::from_bits(porter.to_bits() + off);
    let old: id = env.mem.read(field(base).cast_const());
    if old != nil {
        let s = island_sel(env, "isDummy");
        let dummy: bool = msg_send(env, (old, s));
        if dummy {
            release(env, old);
        }
    }
    env.mem.write(field(base), tile);
    let s = island_sel(env, "calcBasePoint");
    let at: CGPoint = msg_send(env, (porter, s));
    let sprite: id = env.mem.read(field(sprite).cast_const());
    let data: id = env.mem.read(field(data).cast_const());
    let s = island_sel(env, "setPosition:");
    let _: () = msg_send(env, (sprite, s, at));
    let s = island_sel(env, "objectId");
    let object_id: u32 = msg_send(env, (data, s));
    let s = island_sel(env, "adjustPositionInRect:objectId:");
    let _: () = msg_send(env, (porter, s, sprite, object_id));
    env.mem.write(field(last), tile);
    let view = CGPoint {
        x: UI43_W / 2.0 + ui43_offset_x(env) - at.x * scale,
        y: UI43_H / 2.0 - at.y * scale,
    };
    let s = island_sel(env, "moveTo:");
    let _: () = msg_send(env, (village, s, view));
    let s = island_sel(env, "checkCanPut");
    let _: bool = msg_send(env, (porter, s));
    let menu_class = env.objc.get_known_class("EditMenuLayer", &mut env.mem);
    let s = island_sel(env, "sharedInstance");
    let menu: id = msg_send(env, (menu_class, s));
    let s = island_sel(env, "update:");
    let _: () = msg_send(env, (menu, s, sprite));
}

/// [2026-10-28] 占卜奖励 / 连续购买的物件不再压在别的物件上变红。
/// 原版 -[Porter attachObjectWithHouseLevel:data:]@0x298bc 在 canMultiPut 时调 -[Porter checkCanPutNewPos:]@0x2968c,
/// 只试上一件四周 8 个邻位(按物件尺寸偏移),都放不下就原样返回上一件的格,0x29eae moveToBaseTile: 把新物件压在上一件上,
/// 必红;第一件(canMultiPut=0)放在屏幕中心,也常压在占卜屋或别的建筑上。高大的奖励图又只有 1×1 的底座可拖,
/// 10-07 测试者反馈「卡在红区移不动、强退后消失」。
/// 做法:attach 钩子只置标志;这里(运行循环受理点,栈上没有游戏方法体,可以发消息)若 Porter 手上有物件、刚放下没在拖
/// (state==1)、而且是红的(canPut==0),就以 lastBaseTile(没有就用 baseTile)为中心,一圈一圈往外用原版
/// calNewTile:offsetX:offsetY: 取格、checkCanPut: 判定,找到第一个放得下的格就照原版 moveToBaseTile: 挪过去(它会更新位置、
/// 颜色并把视角移过去),并照 0x29e7e 的写法记进 lastBaseTile,下一件接着贴它放。桥、梯子、美人鱼这类带幻影的特殊物件不动。
/// 找不到就保持原版行为(玩家仍可拖动或收回)。只改落点,不改任何判定与存档。
/// [2026-10-29 R18-D-1] 原版 checkCanPut: 判区域/底边看的是物件当前位置,不是参数格:判定时临时换 baseTile 让区域按候选格算;
/// 挪过去后再读 canPut,仍红(底边未扩建)就接着找,最多试挪 PORTER_FREE_SPOT_MAX_MOVES 次,都不行挪回原格。
pub fn porter_free_spot_poll(env: &mut Environment) {
    if !PORTER_FREE_SPOT_PENDING.swap(false, O) {
        return;
    }
    // +[Porter instance]@0x28f40 的单例缓存;不存在就不调 +instance,免得凭空建一个。
    let Some(porter) = peek_u32(env, 0xb40968).filter(|&p| p != 0) else {
        return;
    };
    let sprite = peek_ivar(env, porter, 0xb03284).unwrap_or(0);
    let state = peek_ivar(env, porter, 0xb03290).unwrap_or(0);
    if sprite == 0 || state != 1 {
        return;
    }
    let Some(can_put_off) = peek_u32(env, 0xb0328c) else {
        return;
    };
    let can_put: u8 = env.mem.read(ConstPtr::<u8>::from_bits(porter + can_put_off));
    if can_put != 0 {
        return;
    }
    // 桥(+316 bridgePhantom)、美人鱼(+320 mermaidPhantom)有自己的可放判定,不动。
    if peek_ivar(env, porter, 0xb032b0).unwrap_or(0) != 0 || peek_ivar(env, porter, 0xb032c0).unwrap_or(0) != 0 {
        return;
    }
    let ladders = peek_ivar(env, porter, 0xb03298).unwrap_or(0);
    if ladders != 0 {
        let count_s = island_sel(env, "count");
        let n: u32 = msg_send(env, (id::from_bits(ladders), count_s));
        if n != 0 {
            return;
        }
    }
    let last = peek_ivar(env, porter, 0xb032a0).unwrap_or(0);
    let origin = if last != 0 {
        last
    } else {
        peek_ivar(env, porter, 0xb032a4).unwrap_or(0)
    };
    if origin == 0 {
        return;
    }
    let Some(base_off) = peek_u32(env, 0xb032a4) else {
        return;
    };
    let base_ptr = MutPtr::<u32>::from_bits(porter + base_off);
    let (porter_id, origin_id) = (id::from_bits(porter), id::from_bits(origin));
    let cal_s = island_sel(env, "calNewTile:offsetX:offsetY:");
    let check_s = island_sel(env, "checkCanPut:");
    // 圆心可能是地图外临时造的「虚拟格」(tileAtPos:needDummy:1):它只由 baseTile 持有,试挪一次就被放掉,后面还要拿它算
    // 邻格、找不到空位时还要挪回去,所以先留住。
    let dummy_s = island_sel(env, "isDummy");
    let origin_is_dummy: bool = msg_send(env, (origin_id, dummy_s));
    if origin_is_dummy {
        retain(env, origin_id);
    }
    let mut moved = false;
    let mut tries = 0;
    let mut found: Option<(id, i32, i32)> = None;
    'rings: for r in 1..=PORTER_FREE_SPOT_MAX_RING {
        // 第 r 圈:格坐标 (a,b) 满足 max(|a|,|b|)==r;a 沿等距网格的一条轴、b 沿另一条。
        // calNewTile 的偏移以半格为单位:沿 a 轴一格 = (+1,+1),沿 b 轴一格 = (+1,-1)(与 checkCanPutNewPos: 的邻位一致)。
        for a in -r..=r {
            for b in -r..=r {
                if a.abs().max(b.abs()) != r {
                    continue;
                }
                let (dx, dy) = (a + b, a - b);
                let tile: id = msg_send(env, (porter_id, cal_s, origin_id, dx, dy));
                if tile == nil {
                    continue;
                }
                // [2026-10-29 R18-D-1] checkCanPut: 只有占格循环用参数格;区域判定 0x3017a [self isReachable] 读的是
                // self.baseTile(0x294a6~0x294b6 regionOfTile: 再比 mapExtend)。判定期间临时把 baseTile 指针换成候选格
                // (裸写、不经 retain 语义的 setter,判完原样写回),区域就按候选格算,不会把物件挪进未扩建地块。
                let saved: u32 = env.mem.read(base_ptr.cast_const());
                env.mem.write(base_ptr, tile.to_bits());
                let ok: bool = msg_send(env, (porter_id, check_s, tile));
                env.mem.write(base_ptr, saved);
                if !ok {
                    continue;
                }
                // 底边判定 0x3009c [self isBeyondMapBottom] 读当前四个顶点 points,判定时还没跟着换;挪过去后
                // moveToBaseTile: 会按新格重判(0x30002/0x2fe28 checkCanPut),再读一次 canPut,仍红就接着找。
                porter_put_on_tile(env, porter_id, tile);
                moved = true;
                let now: u8 = env.mem.read(ConstPtr::<u8>::from_bits(porter + can_put_off));
                if now != 0 {
                    found = Some((tile, a, b));
                    break 'rings;
                }
                tries += 1;
                if tries >= PORTER_FREE_SPOT_MAX_MOVES {
                    break 'rings;
                }
            }
        }
    }
    let Some((tile, a, b)) = found else {
        if moved {
            // 试挪过但都还是红的:挪回原来的格,保持原版落点(虚拟格留住的那一份交还给 baseTile)。
            porter_put_on_tile(env, porter_id, origin_id);
        } else if origin_is_dummy {
            release(env, origin_id);
        }
        log!(
            "[摆放] 放下的物件是红色,{} 圈内找不到空位(试挪 {} 次),保持原位",
            PORTER_FREE_SPOT_MAX_RING,
            tries
        );
        return;
    };
    if let Some(off) = peek_u32(env, 0xb032a0) {
        env.mem.write(MutPtr::<u32>::from_bits(porter + off), tile.to_bits());
    }
    if origin_is_dummy {
        release(env, origin_id);
    }
    log!("[摆放] 放下的物件是红色,已挪到最近的空位(偏移 {} 格,{} 格)", a, b);
}

/// [2026-10-08 第十二轮] 摆放时按住建筑图身也能拖:按下点。
/// [2026-11-07 第十九轮 R19-D-3] 改为按手指记(摆放器指针, 手指, 触点):以前是全局单值,两指时第二根手指的按下点会覆盖
/// 第一根的,第一根手指的单指移动就借用它做图身命中,建筑被甩到第一根手指下(捏合起手、拇指搭着时常见)。
static PORTER_BODY_DOWN: std::sync::Mutex<Vec<(u32, crate::window::FingerId, CGPoint)>> =
    std::sync::Mutex::new(Vec::new());
/// [2026-11-07 第十九轮 R19-D-4] 正在用「抓取偏移」拖动的摆放器(putRef 可能在占地范围外),收尾时要复位到占地中心。
static PORTER_GRAB: AtomicU32 = AtomicU32::new(0);

/// [2026-10-08 第十二轮,用户拍板的交互放宽] 摆放中从建筑图身起拖也能拖动正在摆放的物件。
/// 原版 -[Porter touchBegan:]@0x30a88 只在按下点落在占地菱形格(1×1 奖池物件只有 60×30 的底座)上时置 state=2;
/// -[Porter touchMove:]@0x30c50 只在 state 为 2/3 时跟手;-[GameManager processTouch:withType:] 随后见 state≤1 就平移地图。
/// 高大的占卜奖品/建筑图身占绝大部分面积,玩家按图身拖只会平移地图,10-07 反馈「卡在红区移不动」。
/// 做法:三个前置钩子都只认 -[Porter processTouch:withType:]@0x30a74 这一个调用点(LR 0x30a79)。
///   · touchBegan: 按手指记下按下点;
///   · 本手势第一次 touchMove:(prevTouchType==0)时,若原版没起拖(state==1)、正在摆放(objSprite≠0)、这根手指自己的
///     按下点落在 objSprite 的图上,就置 state=2 并把 putRef 设成「抓取偏移」(见下),然后放行原 touchMove:,由它 moveTo:
///     跟手并置 state=3;GameManager 见 state>1 不再平移地图;
///   · touchEnd: 见 [porter_touch_end]。
/// 从占地格起拖、从图外起拖平移、单击瞬移/确认都与原版一样;✓/⇄/⊘ 是 CCMenu 先吞触摸不受影响。
/// [2026-10-08 第十三轮] 黄金岛的摆放类 NewScenePorter 与 Porter 逐条同构(touchBegan:@0x2714f0、touchMove:@0x2716b8 只在
/// state 2/3 跟手、setPutRefToCenter@0x270820、calcBaseTile@0x270874 同算法),只是成员偏移槽不同、分派调用点是
/// processTouch:withType:@0x2714dc(LR 0x2714e1),一并覆盖:岛上买店后按店的图身也能拖。
/// [2026-11-07 第十九轮 R19-D-4] 以前起拖时一律把 putRef 设成占地中心,而玩家几乎总是按在底座上方的图身中部,第一次移动时
/// 建筑整体朝手指跳一截(多半往上),每从图身中部重拖一次就再窜一次。现在照原版 touchBegan: 的写法让「按下点所在的格」与
/// 「当前底座格」保持原有相对位置:-[Porter calcBaseTile]@0x2f6f8 是 base.col = t.col + putRefY − putRefX、
/// base.line = t.line + trunc((((t.col & 1) ^ 1) + putRefX + putRefY) / 2)(0x2f7b0–0x2f7cc),由按下点的格 t 与当前底座格
/// 反解 putRef,第一次 moveTo: 时底座格不变,抓哪拖哪;解不出才退回占地中心。
/// 触摸在运行循环的事件分派里处理,不在绘制帧内,可以发宿主消息;发完恢复 r0–r3。
struct PorterSlots {
    obj_sprite: u32,
    size: u32,
    put_ref_x: u32,
    put_ref_y: u32,
    state: u32,
    prev_touch_type: u32,
    base_tile: u32,
}
const PORTER_SLOTS: PorterSlots = PorterSlots {
    obj_sprite: 0xb03284,
    size: 0xb032a8,
    put_ref_x: 0xb032b8,
    put_ref_y: 0xb032bc,
    state: 0xb03290,
    prev_touch_type: 0xb03294,
    base_tile: 0xb032a4,
};
const NEW_SCENE_PORTER_SLOTS: PorterSlots = PorterSlots {
    obj_sprite: 0xb062b4,
    size: 0xb062d8,
    put_ref_x: 0xb062e4,
    put_ref_y: 0xb062e8,
    state: 0xb062c0,
    prev_touch_type: 0xb062c4,
    base_tile: 0xb062d4,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum PorterTouch {
    Began,
    Moved,
}

fn porter_body_drag(env: &mut Environment, phase: PorterTouch, slots: &PorterSlots) {
    let regs = *env.cpu.regs();
    let porter = regs[0];
    let p = CGPoint {
        x: f32::from_bits(regs[2]),
        y: f32::from_bits(regs[3]),
    };
    let finger = crate::frameworks::uikit::ui_touch::dispatch_single_finger();
    if phase == PorterTouch::Began {
        let Some(finger) = finger else {
            return;
        };
        let mut down = PORTER_BODY_DOWN.lock().unwrap_or_else(|e| e.into_inner());
        down.retain(|&(_, f, _)| f != finger);
        down.push((porter, finger, p));
        if down.len() > 8 {
            down.remove(0);
        }
        return;
    }
    // 只用正在移动的这根手指自己的按下点(取出即删);参与过双指缩放的手指不做图身起拖。
    let Some(finger) = finger else {
        return;
    };
    let down_pt = {
        let mut down = PORTER_BODY_DOWN.lock().unwrap_or_else(|e| e.into_inner());
        let Some(i) = down.iter().position(|&(q, f, _)| q == porter && f == finger) else {
            return;
        };
        down.remove(i).2
    };
    if crate::frameworks::uikit::ui_touch::finger_pinched(env, finger)
        || peek_ivar(env, porter, slots.state) != Some(1)
        || peek_ivar(env, porter, slots.prev_touch_type) != Some(0)
    {
        return;
    }
    let sprite = peek_ivar(env, porter, slots.obj_sprite).unwrap_or(0);
    if sprite == 0 {
        return;
    }
    let spr: id = Ptr::from_bits(sprite);
    let s_parent = env.objc.register_host_selector("parent".to_string(), &mut env.mem);
    let s_to_node = env
        .objc
        .register_host_selector("convertToNodeSpace:".to_string(), &mut env.mem);
    let s_bbox = env.objc.register_host_selector("boundingBox".to_string(), &mut env.mem);
    let s_children = env.objc.register_host_selector("children".to_string(), &mut env.mem);
    let s_count = env.objc.register_host_selector("count".to_string(), &mut env.mem);
    let s_oai = env
        .objc
        .register_host_selector("objectAtIndex:".to_string(), &mut env.mem);
    let inside = |p: CGPoint, r: CGRect| {
        r.size.width > 0.0
            && r.size.height > 0.0
            && p.x >= r.origin.x
            && p.x <= r.origin.x + r.size.width
            && p.y >= r.origin.y
            && p.y <= r.origin.y + r.size.height
    };
    let parent: id = msg_send(env, (spr, s_parent));
    let mut hit = false;
    if parent != nil {
        let local: CGPoint = msg_send(env, (parent, s_to_node, down_pt));
        let bb: CGRect = msg_send(env, (spr, s_bbox));
        hit = inside(local, bb);
        // 岛上建筑是 StableAnimation 的静态动画精灵(-[NewScenePorter attachObject:] 0x26be08 getStaticImageWithData:):
        // 本身是空容器、contentSize 为 0,图在直接子节点里;用子节点自己的图框(在精灵坐标系里)再判一次。
        if !hit {
            let in_spr: CGPoint = msg_send(env, (spr, s_to_node, down_pt));
            let children: id = msg_send(env, (spr, s_children));
            if children != nil {
                let n: crate::mem::GuestUSize = msg_send(env, (children, s_count));
                for i in 0..n.min(16) {
                    let ch: id = msg_send(env, (children, s_oai, i));
                    if ch != nil {
                        let cb: CGRect = msg_send(env, (ch, s_bbox));
                        if inside(in_spr, cb) {
                            hit = true;
                            break;
                        }
                    }
                }
            }
        }
    }
    if !hit {
        env.cpu.regs_mut()[0..4].copy_from_slice(&regs[0..4]);
        return;
    }
    let (Some(state_off), Some(size_off), Some(rx_off), Some(ry_off)) = (
        peek_u32(env, slots.state),
        peek_u32(env, slots.size),
        peek_u32(env, slots.put_ref_x),
        peek_u32(env, slots.put_ref_y),
    ) else {
        env.cpu.regs_mut()[0..4].copy_from_slice(&regs[0..4]);
        return;
    };
    let grab = porter_grab_put_ref(env, porter, down_pt, slots);
    let (rx, ry) = match grab {
        Some(r) => r,
        None => {
            let size: CGSize = env.mem.read(ConstPtr::<CGSize>::from_bits(porter + size_off));
            ((size.width * 0.5) as i32, (size.height * 0.5) as i32)
        }
    };
    env.mem.write(MutPtr::<i32>::from_bits(porter + rx_off), rx);
    env.mem.write(MutPtr::<i32>::from_bits(porter + ry_off), ry);
    env.mem.write(MutPtr::<i32>::from_bits(porter + state_off), 2);
    PORTER_GRAB.store(if grab.is_some() { porter } else { 0 }, O);
    env.cpu.regs_mut()[0..4].copy_from_slice(&regs[0..4]);
    static N: AtomicU32 = AtomicU32::new(0);
    if N.fetch_add(1, O) < 20 {
        let (dx, dy) = (down_pt.x, down_pt.y);
        if grab.is_some() {
            log!(
                "[摆放] 从图身起拖:按下点 ({:.0},{:.0}) 在摆放物件图上,改为拖动物件(保持抓取位置,putRef=({},{}))",
                dx,
                dy,
                rx,
                ry
            );
        } else {
            log!("[摆放] 从图身起拖:按下点 ({:.0},{:.0}) 在摆放物件图上,改为拖动物件(占地中心对手指)", dx, dy);
        }
    }
}

/// [2026-11-07 第十九轮 R19-D-4] 由按下点所在的格 t 与当前底座格 b 反解 putRef,让 calcBaseTile(见 [porter_body_drag])
/// 第一次就算回 b。按下点到格的换算照原版 -[Porter moveTo:]@0x2fe7c / -[NewScenePorter moveTo:]@0x270e38:
/// [[Coord instance] screenToMap:点] → [[[WrapperManager sharedManager] runtimeMap] tileAtPos:needDummy:YES]。
/// 设 D=b.col−t.col、E=b.line−t.line、c=(t.col&1)^1、S=putRefX+putRefY:要 S≡D(mod 2) 且 trunc((S+c)/2)==E,
/// 则 putRefX=(S−D)/2、putRefY=(S+D)/2。解不出(格取不到、偏得离谱)返回 None。
fn porter_grab_put_ref(env: &mut Environment, porter: u32, down_pt: CGPoint, slots: &PorterSlots) -> Option<(i32, i32)> {
    let base = peek_ivar(env, porter, slots.base_tile).filter(|&b| b != 0)?;
    let s_instance = env.objc.register_host_selector("instance".to_string(), &mut env.mem);
    let s_shared = env.objc.register_host_selector("sharedManager".to_string(), &mut env.mem);
    let s_screen_to_map = env
        .objc
        .register_host_selector("screenToMap:".to_string(), &mut env.mem);
    let s_runtime_map = env.objc.register_host_selector("runtimeMap".to_string(), &mut env.mem);
    let s_tile_at = env
        .objc
        .register_host_selector("tileAtPos:needDummy:".to_string(), &mut env.mem);
    let s_line = env.objc.register_host_selector("line".to_string(), &mut env.mem);
    let s_column = env.objc.register_host_selector("column".to_string(), &mut env.mem);
    let coord_class = env.objc.get_known_class("Coord", &mut env.mem);
    let wrapper_class = env.objc.get_known_class("WrapperManager", &mut env.mem);
    if coord_class == nil || wrapper_class == nil {
        return None;
    }
    let coord: id = msg_send(env, (coord_class, s_instance));
    let wrapper: id = msg_send(env, (wrapper_class, s_shared));
    if coord == nil || wrapper == nil {
        return None;
    }
    let map_pt: CGPoint = msg_send(env, (coord, s_screen_to_map, down_pt));
    let runtime_map: id = msg_send(env, (wrapper, s_runtime_map));
    if runtime_map == nil {
        return None;
    }
    let tile: id = msg_send(env, (runtime_map, s_tile_at, map_pt, true));
    if tile == nil {
        return None;
    }
    let base_tile: id = Ptr::from_bits(base);
    let t_line: i32 = msg_send(env, (tile, s_line));
    let t_col: i32 = msg_send(env, (tile, s_column));
    let b_line: i32 = msg_send(env, (base_tile, s_line));
    let b_col: i32 = msg_send(env, (base_tile, s_column));
    let d = b_col - t_col;
    let e = b_line - t_line;
    let c = (t_col & 1) ^ 1;
    // C 的截断除法(0x2f7c0 add r2,r2,r2,lsr#31 ; asr #1)。
    let trunc_half = |v: i32| v / 2;
    // [2026-12-13 第十九轮补查 R19N-2] 只取 S ≥ 0:原版 putRef 恒在占地范围内(S ≥ 0),截断除法等于向下取整,换列时底座格
    // 一致平移;S < 0 时 trunc 向零取整,奇偶列算出的行差一行,从图身最下沿(底座两侧)起拖再横拖,建筑每跨一列上下跳 30 点。
    // 解不出就退回占地中心(25a4e85 之前的做法)。
    (0..=64)
        .filter(|s| (s - d).rem_euclid(2) == 0 && trunc_half(s + c) == e)
        .map(|s| ((s - d) / 2, (s + d) / 2))
        .find(|&(rx, ry)| {
            // 照 calcBaseTile 回算校验。
            t_col + ry - rx == b_col && t_line + trunc_half(c + rx + ry) == b_line
        })
}

/// [2026-11-07 第十九轮 R19-D-4] 抓取偏移收尾:把 putRef 复位到占地中心(原版 setPutRefToCenter),免得范围外的 putRef 留到
/// 下一次 attachObjectWithHouseLevel:data:(0x29f1a)/岛上 attachObject:(0x26c23c)或放大时 moveToBaseTile:(0x2fe4a/0x270e08)
/// 的 moveTo:(屏幕中心),让下一件物件按抓取偏移错位。原版 touchEnd: 在移动过时直接 state=1,不读 putRef,提前复位没有副作用。
/// [2026-12-13 第十九轮补查 R19B-MAP-2] 调用点:touchEnd: 前置钩子、取消复位(ui_touch::reset_porters_after_cancel)、
/// 最后一根手指抬起(ui_touch::handle_touches_up)、新物件进入摆放前(attachObjectWithHouseLevel:data: / attachObject: /
/// beginToEdit: 前置钩子)。以前只靠前两处,另一指点 ✓ 完成摆放、两指同帧抬起、拖动中被弹框关掉交互时,原版不派发 touchEnd:,
/// 抓取偏移留到下一件物件上。
/// 以前给记下的摆放器发 setPutRefToCenter:岛上摆放器在回主村时被 +[NewScenePorter purgeSharedInstance]@0x26ae00 释放,
/// 记录成了野指针,之后的复位会向已释放的对象发消息。现在只认仍是当前单例(Porter 0xb40968 / NewScenePorter 0xb40c04)的
/// 摆放器,并照原版算法直接写内存,不发消息,绘制帧里调用也安全。
pub fn porter_grab_restore(env: &mut Environment, why: &str) {
    let porter = PORTER_GRAB.swap(0, O);
    if porter == 0 {
        return;
    }
    static N_LOG: AtomicU32 = AtomicU32::new(0);
    if N_LOG.fetch_add(1, O) < 30 {
        log!("[摆放] 抓取偏移收尾({}):putRef 复位到占地中心", why);
    }
    let slots = if peek_u32(env, 0xb40968) == Some(porter) {
        &PORTER_SLOTS
    } else if peek_u32(env, 0xb40c04) == Some(porter) {
        &NEW_SCENE_PORTER_SLOTS
    } else {
        static N: AtomicU32 = AtomicU32::new(0);
        if N.fetch_add(1, O) < 5 {
            log!("[摆放] 抓取偏移收尾:摆放器 {:#x} 已不是当前单例(岛上摆放器已释放),只清记录", porter);
        }
        return;
    };
    porter_put_ref_to_center(env, porter, slots);
}

/// [2026-12-13 第十九轮补查] 诊断(无头命令 `dev porter`):两个摆放器单例的当前状态,只读内存。
/// 每项:(类名, 摆放器指针, [state, prevTouchType, putRefX, putRefY], size, 底座格指针, 物件精灵指针, 是否留有抓取记录)。
pub fn porter_debug_raw(env: &Environment) -> Vec<(&'static str, u32, [i32; 4], CGSize, u32, u32, bool)> {
    let grab = PORTER_GRAB.load(O);
    let mut out = Vec::new();
    for (name, slot, slots) in [
        ("Porter", 0xb40968u32, &PORTER_SLOTS),
        ("NewScenePorter", 0xb40c04u32, &NEW_SCENE_PORTER_SLOTS),
    ] {
        let Some(porter) = peek_u32(env, slot).filter(|&p| p != 0) else {
            continue;
        };
        let iv = |slot: u32| peek_ivar(env, porter, slot).map(|v| v as i32).unwrap_or(-1);
        let size = peek_u32(env, slots.size)
            .map(|off| env.mem.read(ConstPtr::<CGSize>::from_bits(porter + off)))
            .unwrap_or(CGSize { width: 0.0, height: 0.0 });
        out.push((
            name,
            porter,
            [iv(slots.state), iv(slots.prev_touch_type), iv(slots.put_ref_x), iv(slots.put_ref_y)],
            size,
            peek_ivar(env, porter, slots.base_tile).unwrap_or(0),
            peek_ivar(env, porter, slots.obj_sprite).unwrap_or(0),
            grab == porter,
        ));
    }
    out
}

/// [2026-12-13 第十九轮补查] 照 -[Porter setPutRefToCenter]@0x2f6a4 / -[NewScenePorter setPutRefToCenter]@0x270820:
/// putRefX = (int)(size.width × 0.5)、putRefY = (int)(size.height × 0.5)(vcvt.s32.f32 向零截断)。
fn porter_put_ref_to_center(env: &mut Environment, porter: u32, slots: &PorterSlots) {
    let (Some(size_off), Some(rx_off), Some(ry_off)) = (
        peek_u32(env, slots.size),
        peek_u32(env, slots.put_ref_x),
        peek_u32(env, slots.put_ref_y),
    ) else {
        return;
    };
    let size: CGSize = env.mem.read(ConstPtr::<CGSize>::from_bits(porter + size_off));
    env.mem.write(MutPtr::<i32>::from_bits(porter + rx_off), (size.width * 0.5) as i32);
    env.mem.write(MutPtr::<i32>::from_bits(porter + ry_off), (size.height * 0.5) as i32);
}

/// [2026-11-07 第十九轮] -[Porter touchEnd:]@0x30cc0 / -[NewScenePorter touchEnd:]@0x271728 前置钩子(同一分派点)。
///   · 抓取偏移收尾(R19-D-4,见 [porter_grab_restore]);
///   · 按下点记录里删掉这根手指;
///   · R19-D-1 体验修正:进来时 prevTouchType 是 2(上一根手指刚抬起)或 3(取消)就改成 1,让原方法走 0x30cda→0x30d44 的
///     「移动过」分支(state=1、编辑菜单 update:),不 setPutRefToCenter+moveTo:(抬起点)瞬移、也不 quickFinish。
///     单指手势里 touchEnd: 之前一定是本手势的 0(点按)或 1(移动过),2/3 只会出现在「另一根手指已抬起/取消之后」:
///     拇指搭在屏幕边上、另一指拖好建筑抬起后再松开拇指,原版 iPad 上搭着的手指几乎总有亚点级移动(prevTouchType=1),
///     我们按手指的起拖阈值把它吞成 0 位移,它的抬起就成了一次单击,建筑瞬移到拇指下。这是阈值放大的偏差,不改原版逻辑。
fn porter_touch_end(env: &mut Environment, slots: &PorterSlots) {
    porter_grab_restore(env, "摆放器收到抬起");
    let regs = *env.cpu.regs();
    let porter = regs[0];
    if let Some(finger) = crate::frameworks::uikit::ui_touch::dispatch_single_finger() {
        PORTER_BODY_DOWN
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|&(_, f, _)| f != finger);
    }
    let prev = peek_ivar(env, porter, slots.prev_touch_type);
    if matches!(prev, Some(2) | Some(3)) {
        if let Some(off) = peek_u32(env, slots.prev_touch_type) {
            env.mem.write(MutPtr::<i32>::from_bits(porter + off), 1);
            static N: AtomicU32 = AtomicU32::new(0);
            if N.fetch_add(1, O) < 20 {
                log!(
                    "[摆放] 另一根手指先抬起后,这根手指抬起(上次类型 {}):按「移动过」收尾,不瞬移、不确认",
                    prev.unwrap_or(0)
                );
            }
        }
    }
}

/// [2026-12-13] 进岛后清掉主村留下的建造商店单例,岛上第一次点「建造」从岛上的商店首页开始。
/// 建造商店 NewStyleStoreMainLayer 是主村和岛共用的单例(静态 0xb40ff4),关掉时保留上次打开的子页
/// (-[NewStyleStoreMainLayer showWithTarget:selector:]@0x3aee78 的 0x3af294 起:子视图还在就接着显示)。
/// 原版换场景时会清它:回主村在 -[LoadingMainVillage updateLoading:]@0x254594,离开主村在
/// -[VillageMenuLayer dealloc]@0x5edc8(连同 CropViewLayer)。实测(MOLE_TRACE)进岛时 InGameScene 走了 dealloc,
/// VillageMenuLayer 没有,商店单例原样带到岛上:新号在主村「趣味设施」买完面包房再进岛,点「建造」打开的是主村
/// 那一页(主村的商品、图标缺失),引导箭头指着返回。这里在进岛后的第一个岛节拍(宿主自排的选择子,可以发消息)
/// 照原版 dealloc 里那一句发 +[NewStyleStoreMainLayer purgeSharedInstance]@0x3ae554;商店正开着(有父节点)就不动。
fn island_purge_village_store(env: &mut Environment) {
    if !ISLAND_STORE_PURGE_PENDING.swap(false, O) {
        return;
    }
    let Some(store_bits) = peek_u32(env, 0xb40ff4).filter(|&p| p != 0) else {
        return;
    };
    let store: id = Ptr::from_bits(store_bits);
    let s_parent = env.objc.register_host_selector("parent".to_string(), &mut env.mem);
    let parent: id = msg_send(env, (store, s_parent));
    if parent != nil {
        log!("[MOLECHEAT] island: 建造商店正开着,不清主村留下的商店单例");
        return;
    }
    let cls = env.objc.get_known_class("NewStyleStoreMainLayer", &mut env.mem);
    if cls == nil {
        return;
    }
    let s_purge = env
        .objc
        .register_host_selector("purgeSharedInstance".to_string(), &mut env.mem);
    let _: () = msg_send(env, (cls, s_purge));
    log!("[MOLECHEAT] island: 已清掉主村留下的建造商店单例(原版在 VillageMenuLayer dealloc 里清)");
}

/// [2026-11-07 第十九轮 R19-E-3] 小游戏期间把 iOS 屏幕边缘的系统手势改成「先交给游戏、再划一次才给系统」。
/// 平时(a448c75)设 SDL_IOS_HIDE_HOME_INDICATOR=1:主屏指示条自动隐藏、系统手势一次生效;但切水果等划动类小游戏从底边往上
/// 起刀会直接回主屏、从顶边往下划会拉出通知中心,这一刀被系统取消。原版 iOS 5/6 隐藏状态栏的全屏应用,下拉通知中心本来就要
/// 两次。-[MiniGameManager startMiniGame:playType:callbackTarget:select:]@0xf3e34 进场时设 "2"(SDL 的
/// preferredScreenEdgesDeferringSystemGestures 返回 UIRectEdgeAll;代价是这期间主屏指示条常亮,SDL 让两者互斥),所有小游戏的
/// 统一出口 -[MiniGameManager endMiniGame]@0xf4730 改回 "1"。只设 SDL 提示、不发宿主消息;其它平台空操作。
/// [2026-12-13 第十九轮补查 R19X-MAP-1] 长屏上小岛(扩地少、可视区宽 1590)拖地图只能停在两个位置、来回跳 80 点。
/// 原版 -[InGameLayer zoom:touch2:]@0x240640 把最小缩放定为 max(winW/可视区宽, winH/可视区高)(0x2406ee / 0x2406f6 两个
/// vdiv,可视区取 -curVisibleArea@0x240308),保证缩放后的可视区不比屏幕小;但进岛的初始缩放固定 1.0,没经过这条下限。
/// iPad 宽 1024 < 1590 没事;手机宽 1670 时 1.0 × 1590 < 屏宽,-[InGameLayer checkBounding]@0x240434 的左右界反了,
/// 位置每次都被夹到两端之一。这里只把原版自己的缩放下限提前到进岛后应用:当前缩放低于下限就 setScale: 到下限,再让原版
/// checkBounding 夹位置。4:3 和 iPad 上下限 ≤ 1,不触发。在岛存档节拍里调用(宿主自排的选择子,栈上没有游戏方法体,可以发消息)。
/// [2026-12-24 第二十轮] 岛图层建好时先应用一次(initIconParent),进岛第一秒不再跳一下;节拍里的这次照旧兜底(岛上扩地、转屏后)。
fn island_apply_min_zoom(env: &mut Environment) {
    let Some(mgr) = peek_u32(env, 0xb40be0).filter(|&p| p != 0) else {
        return;
    };
    let Some(layer_bits) = peek_ivar(env, mgr, 0xb06008).filter(|&p| p != 0) else {
        return;
    };
    island_fit_min_zoom(env, Ptr::from_bits(layer_bits));
}

fn island_fit_min_zoom(env: &mut Environment, layer: id) {
    let s_area = env.objc.register_host_selector("curVisibleArea".to_string(), &mut env.mem);
    let s_scale = env.objc.register_host_selector("scale".to_string(), &mut env.mem);
    let area: CGRect = msg_send(env, (layer, s_area));
    let (aw, ah) = (area.size.width, area.size.height);
    if !(aw > 1.0 && ah > 1.0) {
        return;
    }
    let win_w = UI43_W + 2.0 * ui43_offset_x(env);
    let min = (win_w / aw).max(768.0 / ah);
    let cur: f32 = msg_send(env, (layer, s_scale));
    if !(min > 1.0 && cur + 0.001 < min && min < 4.0) {
        return;
    }
    let s_set = env.objc.register_host_selector("setScale:".to_string(), &mut env.mem);
    let s_check = env.objc.register_host_selector("checkBounding".to_string(), &mut env.mem);
    let _: () = msg_send(env, (layer, s_set, min));
    let _: () = msg_send(env, (layer, s_check));
    log!(
        "[MOLECHEAT] island: 可视区 {:.0}×{:.0} 比屏幕 {:.0}×768 小,按原版缩放下限把地图缩放 {:.3} → {:.3}",
        aw, ah, win_w, cur, min
    );
}

/// [2026-12-13 第十九轮补查 R19X-MG-1] 小游戏进行中(startMiniGame… 到 endMiniGame 之间)。window.rs 据此不合并排队的移动:
/// 切水果 -[TouchTrailLayer ccTouchMoved:…]@0x143e20 按下发的采样点逐个判定,eed036b 的按帧合并在 iOS 和掉帧机型上让判定点
/// 只剩帧率那么多,快划更容易漏切。小游戏里恢复成合并之前(1.0.1)的逐条下发。
pub static MINI_GAME_ACTIVE: AtomicBool = AtomicBool::new(false);

/// [2026-12-24 第二十轮] 占卜的奖池已经取到(onGetDivineDataListFinished 之后),直到下一次进占卜屋。
///
/// 原版缺口:-[MiniGameManager enterMiniGame:stage:]@0xf41ba 进占卜屋时排一个 8 秒的取奖池超时
/// (onGetDivineDataListFailed),奖池取到后不注销,退出占卜屋也不注销,到点照样执行 0xf4a4c setGameMode:1 与
/// 0xf4a66 setIsInteractEnabled:1。两个后果:
/// - 占卜途中模式从 5(小游戏)变成 1(普通),枯萎弹窗 -[WiltWarningLayer open](只在模式 1 时弹)盖到占卜画面上;没关掉它
///   就点「拿走所有奖励」,Porter 见有弹层拒绝上手,奖品一件都摆不出来,全丢;
/// - 进门又马上退出、8 秒内开始搬动别的建筑,模式从 2(移动)变成 1,确认按钮走成「新建」,旁边多出一座。
/// 奖池已到时吞掉这两次改状态;超时回调里的自我注销、收起转圈照常;奖池真没到时标志为假,原版的超时恢复不变。
static DIVINE_LIST_OK: AtomicBool = AtomicBool::new(false);

fn mini_game_edge_gestures(starting: bool) {
    MINI_GAME_ACTIVE.store(starting, O);
    #[cfg(target_os = "ios")]
    {
        sdl2::hint::set("SDL_IOS_HIDE_HOME_INDICATOR", if starting { "2" } else { "1" });
        log!(
            "[小游戏] {}:屏幕边缘系统手势{}",
            if starting { "进场" } else { "退场" },
            if starting { "改为先交给游戏" } else { "恢复一次生效" }
        );
    }
    #[cfg(not(target_os = "ios"))]
    log!("[小游戏] {}", if starting { "进场" } else { "退场" });
}

/// [2026-12-24 第二十轮] 让某个参数寄存器里的对象活到本次事件结束(自动释放池排空时才析构),真方法照常执行。
/// 用途:原版有几处先把对象移出唯一持有者、再读它的成员。iOS 上刚释放的内存内容还在,碰巧读得到;touchHLE 释放即清零,读到 0。
fn keep_alive_for_guest(env: &mut Environment, reg: usize) {
    let r = env.cpu.regs();
    let saved = [r[0], r[1], r[2], r[3]];
    let obj: id = Ptr::from_bits(saved[reg]);
    if obj != nil {
        retain(env, obj);
        autorelease(env, obj);
    }
    env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
}

pub fn intercept(env: &mut Environment, class: &str, sel: &str) -> bool {
    if class == "MiniGameManager" {
        if sel == "startMiniGame:playType:callbackTarget:select:" {
            mini_game_edge_gestures(true);
            // 7 = 占卜(见 DIVINE_LIST_OK)。别的小游戏不清:刚离开占卜屋时那个超时可能还没到点。
            if env.cpu.regs()[2] == 7 {
                DIVINE_LIST_OK.store(false, O);
            }
        } else if sel == "onGetDivineDataListFinished" {
            DIVINE_LIST_OK.store(true, O);
        } else if sel == "endMiniGame" {
            mini_game_edge_gestures(false);
        } else if sel == "onGetDivineDataListFailed" {
            // [2026-12-13 第十九轮补查 R19N-5] 占卜屋取奖池超时(-[MiniGameManager onGetDivineDataListFailed]@0xf49bc)自己恢复
            // 村庄状态、不经过 endMiniGame,这里一并收尾。
            // [2026-12-14] 只在占卜没开起来时收尾:这个超时定时器是 enterMiniGame:stage:@0xf41ba 排的,成功回调
            // onGetDivineDataListFinished@0xf4a6c 并不注销它,奖池到了以后它照样触发一次(实测进场后几秒)。那时
            // m_curMiniGame(+236,0xf4ac2 写入 DivineGame)已经有值,占卜正在进行,不能标成退场。
            let this = env.cpu.regs()[0];
            let running = peek_ivar(env, this, 0xb04530).map_or(false, |p| p != 0);
            if !running {
                mini_game_edge_gestures(false);
            }
        }
        // MiniGameManager 的其它钩子在下面照常处理。
    }
    // [2026-12-13 第十九轮补查 R19N-5] 占卜屋不联网进不去的分支:-[MiniGameManager enterMiniGame:stage:] 在 0xf44ae 调
    // [GameManager setIsInteractEnabled:] 恢复村庄后直接返回(返回地址 0xf44b2),同样不经过 endMiniGame。
    if class == "GameManager"
        && sel == "setIsInteractEnabled:"
        && MINI_GAME_ACTIVE.load(O)
        && env.cpu.regs()[14] & !1u32 == 0xf44b2
    {
        mini_game_edge_gestures(false);
    }
    // [2026-12-24 第二十轮] 奖池已到,吞掉没注销的占卜超时定时器改的两处状态(见 DIVINE_LIST_OK)。
    if class == "GameManager" && DIVINE_LIST_OK.load(O) {
        let lr = env.cpu.regs()[14] & !1u32;
        if (sel == "setGameMode:" && lr == 0xf4a50)
            || (sel == "setIsInteractEnabled:" && lr == 0xf4a6a)
        {
            log!("[占卜] 奖池已取到,忽略 8 秒超时回调的 {}", sel);
            return true;
        }
    }
    // [2026-12-24 第二十轮] 以前的版本里,占卜超时会把「搬动」变成「新建」(见 DIVINE_LIST_OK),多出来的那座矿洞、占卜屋已经写进
    // 存档。它们只许有一座,原版既不让收(-[EditMenuLayer attach:…] 0x4cd86)也不让拆(-[EditMenuLayer onButtonDeleteSelected:]
    // 0x5177a),就永远占着地。同一种有两座以上时让删除按钮照原版的流程走(先弹「确定要拆掉」),拆到只剩一座就和原来一样。
    if sel == "destroyable" && env.cpu.regs()[14] & !1u32 == 0x5177a {
        let saved: [u32; 4] = env.cpu.regs()[0..4].try_into().unwrap();
        let data: id = Ptr::from_bits(saved[0]);
        let mut extra = false;
        if data != nil {
            let s = crate::mole_dev::sel(env, "limit_count");
            let limit: i32 = msg_send(env, (data, s));
            if limit == 1 {
                let s = crate::mole_dev::sel(env, "objectId");
                let oid: i32 = msg_send(env, (data, s));
                let om = crate::mole_dev::singleton(env, "ObjectManager", "sharedManager");
                let s = crate::mole_dev::sel(env, "objectCount:type:");
                let count: i32 = msg_send(env, (om, s, oid, 2i32));
                extra = count >= 2;
                if extra {
                    log!("[摆放] 只许有一座的建筑 {} 有 {} 座,可以拆掉多出来的", oid, count);
                }
            }
        }
        env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
        if extra {
            env.cpu.regs_mut()[0] = 1;
        }
        return extra;
    }
    // 拆掉它时头上的图标牌要一起摘。牌子直接挂在村庄层上(-[GameRoomFlag initWithObjectTarget:…] 0xdba6e),不跟着建筑走;原版能拆的
    // 建筑都没有牌子,-[Porter removeEditObject]@0x2f324、-[Building reset] 都不管它,会悬在空地上直到重进村。
    // 0x2f3fa 是那里唯一一次 unsetTiles 的返回地址(已经点过确定,建筑还完整)。removeFunctionIcon@0xda7b8 可能又挂回游戏牌,所以排在前面。
    if class == "Building" && sel == "unsetTiles" && env.cpu.regs()[14] & !1u32 == 0x2f3fa {
        let saved: [u32; 4] = env.cpu.regs()[0..4].try_into().unwrap();
        let state: id = Ptr::from_bits(peek_ivar(env, saved[0], 0xb03f78).unwrap_or(0));
        if state != nil {
            for name in ["removeFunctionIcon", "removeGameIcon"] {
                let s = crate::mole_dev::sel(env, name);
                let _: () = msg_send(env, (state, s));
            }
        }
        env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
        return false;
    }
    // [2026-12-24 第二十轮] 活动公告板领奖(或点确定)后活动中心关不掉、中间一片空白:-[ActivityBulletinLayer closeActionCenter]
    // @0x3a8c78 先用 detach(0x3a8c8c)把自己移出父节点——那是唯一的持有者,当场析构清零——再读 selector_/target_(0x3a8cb4 起)
    // 去通知 -[ActionCenterLayer closeActionLayer],读到 0,收尾(注销触摸、恢复村庄界面)整个没跑。先保住它。
    if class == "ActivityBulletinLayer" && sel == "closeActionCenter" {
        keep_alive_for_guest(env, 0);
        return false;
    }
    // [2026-12-24 第二十轮] 漂流瓶点开后奖励到账、瓶子图却留在村里:-[Object processTouched]@0x3e100 在 0x3e3fe 先把自己移出
    // 物件表(唯一的持有者),再在 0x3e440 读精灵指针去移除图片,读到 0。不 return,removeObject: 的其它处理照常。
    if class == "ObjectManager"
        && sel == "removeObject:"
        && env.cpu.regs()[14] & !1u32 == 0x3e402
    {
        keep_alive_for_guest(env, 2);
    }
    // [2026-12-24 第二十轮] 占卜一次抽到多件物品时逐件摆放。-[VillageMenuLayer onAddAllDivineGifts]@0x62cd4 把当前这件
    // 交给 Porter 后先 removeObjectAtIndex:(0x62e6a,数组是奖品唯一的持有者,当场释放),再向它要编号去问
    // canBeEditedObject:(0x62e9a),是就停下等玩家确认,确认后才接下一件。iOS 上刚释放的内存内容还在,读得到编号;
    // touchHLE 释放即清零,对象变成空、编号读成 0,canBeEditedObject:0 返回否,原版以为这件不用摆,马上接着取下一件:
    // 前一件被顶掉,成了染红、点不动、不进存档的残影。这里把编号换回同一方法 0x62d7a 已记下的 cuObjectId_。
    // Porter 手上确实有东西才换:有弹层时上手会被拒绝,仍答「是」就会永远等一个不存在的确认。
    if class == "ObjectManager" && sel == "canBeEditedObject:" {
        let (this, id, lr) = {
            let r = env.cpu.regs();
            (r[4], r[2], r[14] & !1u32)
        };
        if lr == 0x62e9e && id == 0 {
            let holding = peek_u32(env, 0xb40968)
                .filter(|&porter| porter != 0)
                .and_then(|porter| peek_ivar(env, porter, 0xb03284))
                .is_some_and(|sprite| sprite != 0);
            let current = peek_ivar(env, this, 0xb035a8).unwrap_or(0);
            log!("[占卜] 逐件摆放:当前物件 {},Porter 已拿起:{}", current, holding);
            if holding {
                env.cpu.regs_mut()[2] = current;
            }
        }
        return false;
    }
    if (class == "Porter" || class == "NewScenePorter")
        && (sel == "touchBegan:" || sel == "touchMove:" || sel == "touchEnd:")
    {
        let lr = env.cpu.regs()[14] & !1u32;
        let slots = if class == "Porter" && lr == 0x30a78 {
            Some(&PORTER_SLOTS)
        } else if class == "NewScenePorter" && lr == 0x2714e0 {
            Some(&NEW_SCENE_PORTER_SLOTS)
        } else {
            None
        };
        if let Some(slots) = slots {
            match sel {
                "touchBegan:" => porter_body_drag(env, PorterTouch::Began, slots),
                "touchMove:" => porter_body_drag(env, PorterTouch::Moved, slots),
                _ => porter_touch_end(env, slots),
            }
        }
        return false;
    }
    // [2026-12-13] 宽屏:贴右缘的界面上的新手引导箭头跟着贴右。
    // -[ArrowSprite attach4UI:type:]@0x131ff0 用写死的 1024 设计坐标摆箭头,而它指的东西按 winSize 真实宽度贴右缘:
    //   · 0x13227e:指主界面右下「建造」按钮,iPad (886,46),箭头挂在 VillageMenuLayer 上;
    //   · 0x13269c:指右侧信息抽屉(CropInfoView)里的按钮,iPad (700,100)/(700,220)/(672,80),箭头挂在 CropInfoView 上。
    // 这两个层都不右移、拿真实宽,宽屏下按钮和抽屉在右缘,箭头却留在屏幕中间(1670 宽时差 646 点,指着空地)。
    // 这里只给这两个调用点的 x 加上 (真实宽 − 1024),和它们指的东西同样的位移;原生 4:3 位移为 0,不变。
    // 其余调用点(商店格子、地图物件等)挂在已居中的层或地图上,不动。
    if class == "ArrowSprite" && sel == "setArrowPos:direction:" {
        let lr = env.cpu.regs()[14] & !1u32;
        if ui43_mode() && matches!(lr, 0x132282 | 0x1326a0) {
            let shift = 2.0 * ui43_offset_x(env);
            let x = f32::from_bits(env.cpu.regs()[2]);
            if shift > 0.0 {
                env.cpu.regs_mut()[2] = (x + shift).to_bits();
            }
            log!("[UI43] 贴右引导箭头 x {} → {}(调用点 {:#x})", x, x + shift, lr);
        } else {
            log_dbg!("[UI43] 引导箭头 setArrowPos 调用点 {:#x},不换算", lr);
        }
        return false;
    }
    // [2026-12-13 第十九轮补查 R19B-MAP-2] 新物件进入摆放(仓库/商店取出、编辑模式拿起)前,抓取偏移一定复位,
    // 见 [porter_grab_restore]。只写内存、不发消息。
    if (class == "Porter" && (sel == "attachObjectWithHouseLevel:data:" || sel == "beginToEdit:"))
        || (class == "NewScenePorter" && (sel == "attachObject:" || sel == "beginToEdit:"))
    {
        porter_grab_restore(env, "新物件进入摆放前");
    }
    if sel == "attachObjectWithHouseLevel:data:" {
        if class == "Porter" {
            porter_reattach_diag(env);
            // [2026-10-28] 放下后若是红色(邻位全满),由运行循环受理点往外找最近的空位(见 porter_free_spot_poll)。
            PORTER_FREE_SPOT_PENDING.store(true, O);
        }
        return false;
    }
    // ★[2026-06-22 飞机进岛卡死修复] 离线黄金岛总开关 ENABLE_NEWSCENE_ISLAND 默认 ON(飞机/作弊菜单
    // 两条进岛路径等价)。仅【在线模式】(--allow-network-access)强制 OFF——在线下岛 hook(网络门强制
    // 在线/吞包/解活锁)会干扰私服真连接,且在线岛非功能点;离线(默认)保持 ON,飞机点击即进岛。
    // 注:主村期间岛 hook 本就空过(网络门 gated ISLAND_ENTER_WINDOW||ON_ISLAND),此处只为在线模式
    // 额外保险关掉总闸,确保你的服务器/在线工作零干扰。
    if env.options.network_access {
        // [扫描修 2026-09-15] F11-10 记下在线模式供菜单如实显示;先读再写,常态(已是 false)不做写操作。
        if !ONLINE_MODE.load(O) {
            ONLINE_MODE.store(true, O);
        }
        if ENABLE_NEWSCENE_ISLAND.load(O) {
            ENABLE_NEWSCENE_ISLAND.store(false, O);
        }
    }
    // 启动时 / 任一破解开关变更后,按当前开关状态把破解补丁写入或还原到模拟内存(香草基底)。
    // 写在最前面、只在 dirty 时跑一次:invalidate_cache_range 让 dynarmic 重新编译被改的指令。
    // [扫描修 2026-09-15] F10-2 先 load 再 swap:常态 dirty=false 时只做一次原子读,不再每条命中消息都做一次读-改-写。
    if CRACK_PATCHES_DIRTY.load(O) && CRACK_PATCHES_DIRTY.swap(false, O) {
        apply_crack_patches(env);
    }

    // [MoleWorld 宽屏适配·UI 4:3 虚拟化] MOLE_UI43=1:拦截 `[[CCDirector sharedDirector] winSize]`
    // 返回原生 4:3(1024x768),让【按 winSize 定位的 UI】(商店 NewStyleStoreMainLayer init 实证
    // 0x3ae612 走 msgSend_stret 调 winSize 后 setContentSize:)仍按原设计布局,不被宽 winSize 拉散。
    // ★ABI:CGSize(两个 CGFloat=f32)>4 字节 → objc_msgSend_stret,r0=返回缓冲区指针(r1=self)。
    // touchHLE 的 intercept 挂在 objc_msgSend_inner(messages.rs:260),stret 与普通 msgSend 同源,
    // 故这里直接把 8 字节写进 r0 缓冲区即可完成"返回"。
    // 现版:按调用者 LR 白名单区分——UI 类的 240 处调用点拿 4:3,世界场景相机/边界、贴边 HUD、全屏画面、
    // cocos2d 内部拿真实宽度(世界 Hor+ 不受影响)。开关见 [ui43_mode]:桌面 MOLE_UI43=1,iOS 宽屏时自动开。
    // [同步 iOS 2026-09-16] 启动第一屏(淘米游戏 logo)「右侧黑边 / 一半白一半黑」根治,移植自 iOS 分支 8bc7046,
    // 桌面 4:3 默认模式同样适用(无头实测:4:3 下前两帧右侧 22% 全黑,之后正常)。
    // cocos2d 的 winSize 是缓存 ivar(winSizeInPoints_,写于 setOpenGLView:/reshapeProjection:)。touchHLE 上 guest
    // 建 EAGLView 时窗口还是【竖屏】bounds(4:3 为 768×1024,--fill-screen 为 768×长边),横屏 bounds 要等旋转后
    // 才更新;而 iMoleVillageAppDelegate 的启动序列是 setOpenGLView:(0xf5a8)→ setDeviceOrientation:(0xf63e)
    // → runWithScene:(0xf8ba),首个场景 TaomeeLogoLayer::init(0x3c0c32)在旋转之前就按竖屏宽度布局了
    // 白底和 logo → 横屏画布右侧露黑。本游戏 Info.plist 只支持横屏,竖屏 winSize 任何时候都是错的:
    // 缓存值高>宽时直接返回对调后的横屏尺寸(UI43 开且调用点在白名单时返回 4:3 设计尺寸);ivar 一旦变成横屏
    // 就闩住,之后 winSize 只付一次原子读。纯 ivar 读,不发消息、不碰 r0-r3 以外的状态。
    if sel == "winSize" && WINSIZE_STALE.load(O) {
        let recv: id = Ptr::from_bits(env.cpu.regs()[1]);
        let cached = env
            .objc
            .object_lookup_ivar(&env.mem, recv, &"winSizeInPoints_".to_string())
            .map(|p| {
                let f: MutPtr<f32> = p.cast();
                (env.mem.read(f), env.mem.read(f + 1))
            });
        match cached {
            Some((cw, ch)) if ch > cw + 1.0 => {
                let lr = env.cpu.regs()[14] & !1u32;
                let (rw, rh) = if ui43_mode() && UI43_CALLSITES.binary_search(&lr).is_ok() {
                    (UI43_W, UI43_H)
                } else {
                    (ch, cw)
                };
                let buf = env.cpu.regs()[0];
                let w: MutPtr<f32> = Ptr::from_bits(buf);
                let h: MutPtr<f32> = Ptr::from_bits(buf + 4);
                env.mem.write(w, rw);
                env.mem.write(h, rh);
                static N: AtomicU32 = AtomicU32::new(0);
                let n = N.fetch_add(1, O);
                // [2026-09-16] 每次启动首屏布局期间都会命中约 5 次,以前每次启动往 touchHLE_log.txt 刷 5 行。
                // 首条保留 log! 作为修正生效的证据,其余降为 log_dbg!(调试时仍能打开);修正逻辑本身不变。
                if n == 0 {
                    log!("[启动第一屏] winSize 竖屏缓存修正 #{n} lr={lr:#x} ({cw},{ch}) → ({rw},{rh})");
                } else if n < 12 {
                    log_dbg!("[启动第一屏] winSize 竖屏缓存修正 #{n} lr={lr:#x} ({cw},{ch}) → ({rw},{rh})");
                }
                return true;
            }
            // 已经是横屏,或拿不到这个 ivar(不是 CCDirector):闩住,以后不再查。
            _ => WINSIZE_STALE.store(false, O),
        }
    }
    if sel == "winSize" && ui43_mode() {
        // 调用者返回地址(Thumb blx: LR = 调用点+4+1;查表前清 Thumb 位)。
        let lr = env.cpu.regs()[14] & !1u32;
        // 数组按地址升序生成 → 二分查找(winSize 每帧被调多次,避免 240 项线性扫描)。
        if UI43_CALLSITES.binary_search(&lr).is_ok() {
            let buf = env.cpu.regs()[0];
            let w: MutPtr<f32> = Ptr::from_bits(buf);
            let h: MutPtr<f32> = Ptr::from_bits(buf + 4);
            env.mem.write(w, UI43_W);
            env.mem.write(h, UI43_H);
            return true;
        }
        // 非白名单调用点(世界场景相机/边界、贴边 HUD、cocos2d 内部)→ 放行真方法拿真实宽度,
        // 世界 Hor+ 与贴边 UI 完全不受影响。
        return false;
    }

    // [MoleWorld 宽屏适配·居中偏移] 白名单 UI 根层进场 → 整体右移居中(见 ui43_center_on_enter)。
    // 永远 return false 让真 onEnter 继续跑(只是顺手改了 position)。
    if sel == "onEnter" && ui43_mode() {
        // [2026-10-24 iPhone Duo] 标题页按钮菜单挂在宽版底图下,先把菜单原点拉回屏幕左边(见 main_menu_wide_align)。
        match class {
            "MainMenuScene" => main_menu_wide_align(env),
            "CameraLayer" => camera_button_align(env),
            "SharedInterfaceLayer" => shared_vines_align(env),
            _ => {}
        }
        ui43_center_on_enter(env);
        return false;
    }
    if class == "CCTexture2D" && sel.starts_with("initWith") {
        wide_bg_full_color(env, sel);
        return false;
    }
    if sel == "initIconParent" && matches!(class, "VillageLayer" | "HolidayVillageLayer") {
        let saved = [
            env.cpu.regs()[0],
            env.cpu.regs()[1],
            env.cpu.regs()[2],
            env.cpu.regs()[3],
        ];
        let layer: id = Ptr::from_bits(saved[0]);
        if class == "HolidayVillageLayer" {
            island_fit_min_zoom(env, layer);
        }
        village_view_clamp(env, layer);
        for (i, v) in saved.iter().enumerate() {
            env.cpu.regs_mut()[i] = *v;
        }
        return false;
    }
    // 客服页的反馈网页早已关停,永远等不到关闭回调 onFeedbackViewClosed 来恢复:不停画面(0x3a4b44 等四处)。
    if class == "CustomerServiceLayer" && sel == "pauseGame" {
        return true;
    }
    if class == "CCTableView" && ui43_mode() {
        let lr = env.cpu.regs()[14] & !1u32;
        if (sel == "tableViewWithDataSource:size:" && lr == 0xab1d2) || (sel == "reloadData" && lr == 0xab372) {
            photo_list_fit(env, lr);
        }
    }
    // [2026-09-16] 宽屏宽版底图按设计锚点对齐(见 wide_bg_align_on_add_child);不 return,下面的 UI43 臂照常处理。
    if sel == "addChild:z:tag:" && (class == "WashRoomGame" || crate::window::is_widescreen()) {
        wide_bg_align_on_add_child(env);
    }
    // [MoleWorld 宽屏适配·居中偏移 v2] 已右移根层收到迟到的全宽背景子节点 → 当场拉伸铺满(见 ui43_on_add_child)。
    if ui43_mode() && (sel == "addChild:" || sel == "addChild:z:" || sel == "addChild:z:tag:") {
        // 拍照相框的上下两条(见 photo_frame_fit)。
        if sel == "addChild:" && matches!(env.cpu.regs()[14] & !1u32, 0xac200 | 0xac20a) {
            photo_frame_fit(env);
        }
        ui43_on_add_child(env);
        return false;
    }
    // [MoleWorld 宽屏适配·居中偏移 v2 · UIKit 子视图] 挂到 EAGLView 上的输入框/网页/好友表随根层右移。
    if ui43_mode() && sel == "addSubview:" {
        ui43_on_add_subview(env);
        return false;
    }

    // [扫描修 2026-09-15] 集成新模块(依次调度 mole_dev → mole_items → mole_activity)。
    //   位置铁律:必须在破解补丁与 UI43 两段【之后】,且【早于】下面的去广告、岛上 isReachable/isConnected/state 通配臂
    //   与 sendPacket:commandId: 吞包臂——活动模块要按精确调用方 LR 先拿到这些调用,晚了就被通配臂吞掉。
    //   startup 只调一次(早于游戏读档:GameData 在 CLASSES 里,loadUserInfoData 首次进来时它已先跑)。
    //   startup 可能发宿主消息,而本条消息稍后可能被放行 → 快照并恢复 r0-r3。
    if !DEV_STARTUP_DONE.load(O) && !DEV_STARTUP_DONE.swap(true, O) {
        // [同步 iOS 2026-09-24] mapExtend 对账要的「启动时 userinfo.dat 修改时间」在 fix_mapextend_on() 首次求值时抓取
        //   (见 mapextend_boot_snapshot)。iOS 分支靠 any_enabled() 每条消息都调它;main 的 any_enabled 已恒真、不再调,
        //   所以改在这个一次性入口先求值一次:存档都由 GameData 的消息发起(GameData 在 CLASSES 里),必定晚于这里。
        //   只读环境变量和宿主文件元数据,不发消息、不碰寄存器。
        let _ = fix_mapextend_on();
        let saved = [
            env.cpu.regs()[0],
            env.cpu.regs()[1],
            env.cpu.regs()[2],
            env.cpu.regs()[3],
        ];
        crate::mole_dev::startup(env);
        env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
    }
    // [复核修 2026-09-15] R7-1:模块返回 None(不归它管)之前可能已经发过宿主 msg_send(如 mole_activity 的节日判定
    //   读 [NSTimeZone systemTimeZone]、旁路档读盘),r0-r3 已被改写;落到下面的 mole_cheats 逻辑后若最终放行,真方法就拿
    //   错的 self/参数执行(sendPacket:commandId: 会先写 self+204 再给野指针发 setSendFlag:)。在第一个模块前快照一次,
    //   每个模块返回 None 后都恢复,一次兜住所有模块的 None 路径;Some(r) 照旧直接返回(Some(false) 可能是模块有意改了参数)。
    let module_regs = [
        env.cpu.regs()[0],
        env.cpu.regs()[1],
        env.cpu.regs()[2],
        env.cpu.regs()[3],
    ];
    if let Some(r) = crate::mole_dev::intercept(env, class, sel) {
        return r;
    }
    env.cpu.regs_mut()[0..4].copy_from_slice(&module_regs);
    if let Some(r) = crate::mole_items::intercept(env, class, sel) {
        return r;
    }
    env.cpu.regs_mut()[0..4].copy_from_slice(&module_regs);
    if let Some(r) = crate::mole_activity::intercept(env, class, sel) {
        return r;
    }
    env.cpu.regs_mut()[0..4].copy_from_slice(&module_regs);

    // [MoleWorld 去广告] 淘米跨游戏广告弹窗 AdViewForMoleCart(如"赛尔号:王者归来 / 立即参战")。
    // 实测:它【不】走 showWithTarget(那条没命中过),而是 -[GameManager checkPromptForLoadingNewApp]
    // 触发 → getMoleCartAdImageFromServer → onImageRecieved → 直接 addChild 上屏(有 defaultAdImage 兜底,
    // 本端 HTTP 已 drop 也照弹)。所以正确的拦点是【触发器本身】:掐掉 checkPromptForLoadingNewApp,
    // 整条广告流程不启动。按 selector 收窄,不影响别的类。
    // [2026-09-16] B-05 拉图入口 getMoleCartAdImageFromServer 全二进制只有 1 处调用,在 -[GameManager checkPromptForLoadingNewApp]@0x25a24
    //   内(+0xce,0x25af2),下面已在触发器处无条件吞掉,所以原来这里的诊断臂永远走不到,已删。
    // [扫描修 2026-09-15] F10-6 去广告各日志点:每个点本进程首次用 log!(证明钩子生效、保留「去广告」关键字),之后降为 log_dbg!。
    // ★将来接私服「自定义公告推送」:这里改成——不 return,而是放行/改喂我们后台的 PNG;现在=纯 ban。
    if sel == "checkPromptForLoadingNewApp"
        || (class == "AdViewForMoleCart" && (sel == "showWithTarget:selector:" || sel == "showWithTarget:"))
    {
        log_first_then_dbg!(
            LOG1_AD_PROMPT,
            "[MOLECHEAT] 去广告:吞掉 {class} {sel}(淘米跨游戏广告/赛尔号弹窗触发器)"
        );
        return true; // handled —— 跳过真方法,广告不展示
    }
    // [去广告·真凶] 淘米「更多游戏」跨游戏推荐弹窗(赛尔号/摩尔卡丁车整屏弹窗):直接吞掉它的展示方法
    // showMoreGame*(OnRootView/WithScale/WithUrl)。无论推荐数据从哪来,整屏弹窗都不再展示。
    // 比 fake SDK 数据类干净(fake 数据反而可能弹"无游戏可推→试试其他"兜底)。showMoreGameButton(村里
    // 的小入口按钮)没列入白名单,保留不动,只掐自动整屏弹窗。
    if sel.starts_with("showMoreGame") {
        log_first_then_dbg!(
            LOG1_AD_MOREGAME,
            "[MOLECHEAT] 去广告:吞掉 {class} {sel}(淘米「更多游戏」跨游戏推荐弹窗)"
        );
        return true;
    }
    // [去广告·真凶确认] 淘米广告墙板 ShowAdwallBoardLayer("快来参战/现在去参战",赛尔号/卡丁车跨游戏推荐
    // 整屏弹窗)。它是 cocos2d 单例层,展示入口是 open(配 shareInstance)。直接吞掉 open → 板子永不展示。
    // 它不是 SDK 类(fake AdWalls* 拦不到),所以前面全没用;这才是真凶。
    // [去广告·真凶] 进村自动弹出的"中心"促销弹窗(赛尔号/卡丁车跨游戏推荐,Activity_zhongxin):
    // AutoPopZhongXinLayer(自动弹出中心层),展示入口 open/showLayer;连同广告墙板 ShowAdwallBoardLayer
    // 一起吞掉其展示方法。这俩是 cocos2d 单例层、进村被加进场景(onEnter 实证),fake SDK 类拦不到——
    // 这才是真凶。OnTouchPopZhongXinLayer 是玩家手动点开的中心,不碰它。
    if (class == "AutoPopZhongXinLayer" || class == "ShowAdwallBoardLayer")
        && (sel == "open" || sel == "showLayer")
    {
        log_first_then_dbg!(
            LOG1_AD_ZHONGXIN,
            "[MOLECHEAT] 去广告:吞掉 {class} {sel}(进村自动弹的跨游戏推荐弹窗 真凶)"
        );
        return true;
    }

    // ★[深扫修 2026-09-11] #3/#2 常驻钩子:主村读档前的偏好/截断档兜底(详见 guard_userinfo_before_load)。
    //   不受任何作弊开关控制(any_enabled 已恒真)。前置钩子里发了十几条消息,必须快照并恢复 r0-r3 再放行真方法。
    if class == "GameData" && sel == "loadUserInfoData" {
        let saved = [
            env.cpu.regs()[0],
            env.cpu.regs()[1],
            env.cpu.regs()[2],
            env.cpu.regs()[3],
        ];
        let gd: id = Ptr::from_bits(saved[0]);
        guard_userinfo_before_load(env, gd);
        env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
        return false;
    }
    // [2026-10-05 v0.0.8 P0] 离线新号读地图前补存默认地图(详见 seed_default_map_before_load)。在线时地图以服务器为准,不碰。
    //   前置钩子里发了消息,快照并恢复 r0-r3 再放行真方法(与上面 loadUserInfoData 同一调用点 -[GameData loadFromLocal])。
    if class == "GameData" && sel == "loadMapData" && !env.options.network_access {
        let saved = [
            env.cpu.regs()[0],
            env.cpu.regs()[1],
            env.cpu.regs()[2],
            env.cpu.regs()[3],
        ];
        let gd: id = Ptr::from_bits(saved[0]);
        seed_default_map_before_load(env, gd);
        env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
        return false;
    }
    // [深扫修 2026-09-11] #3 醒目日志:-[GameData alertView:clickedButtonAtIndex:]@0x754b4 就是 `exit(0)`
    //   (HACK_USERINFO_DATA_ERROR 弹框的回调,touchHLE 自动关框会立刻点到它)。只打日志、不吞 exit、不碰寄存器。
    if class == "GameData" && sel == "alertView:clickedButtonAtIndex:" {
        log!("[MOLECHEAT] ⚠️ GameData alertView:clickedButtonAtIndex: → 原版即将 exit(0)(本地存档校验失败/偏好缺失弹框被自动关闭,排查 userinfo.dat 与偏好 plist)");
    }

    // [扫描修 2026-09-15] F11-3 云存档 compare 前置(仅在线):+[GameDataCompareLayer compareRemoteGameDataWithLocalOne]@0x1bcbb8
    //   是无参类方法,逐项比 remoteUserInfoData 与本地 userInfoData 的 curLevel / vipGoldWithNewType / gold / upgradePercent。
    //   根因:1001 解析器 -[NetworkManager parseUserInfoData:pos:header:] 从不给远端 setUpgradePercent:(全二进制 5 处调用无它),
    //   远端恒 0 → 本地有进度就恒不等 → 服务端一改发 sendFlag≠1234,每次重登都弹选存档框。
    //   做法照原版自己的算法补上:ChooseVillageLayer onButtonPreviewRemoteSelected:@0x1828ac-0x1828d0 与
    //   -[GameData saveMapDataAndUserInfoToLocal]@0x7b4c4 都是 `pct = [x calculatePercent:userInfo]; [userInfo setUpgradePercent:pct]`,
    //   这里对远端用 [[GameData sharedInstance] calculatePercent:remoteUserInfoData](与 ChooseVillageLayer 版逐指令同构,不依赖 self)。
    //   只补算、不拿本地值抹平,三项真不等时照样弹框(保留原版"让玩家选"的语义)。发了宿主消息 → 恢复 r0-r3 后放行真方法。
    if class == "GameDataCompareLayer"
        && sel == "compareRemoteGameDataWithLocalOne"
        && env.options.network_access
    {
        let saved = [
            env.cpu.regs()[0],
            env.cpu.regs()[1],
            env.cpu.regs()[2],
            env.cpu.regs()[3],
        ];
        sync_remote_upgrade_percent(env);
        env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
        return false;
    }

    // [扫描修 2026-09-15] F9-4 离线点好友(排行/推荐/访客/串门都从这里进):原版 -[VillageMenuLayer onButtonFriendSelected:]@0x615dc
    //   全程无网络门,先 saveToLocal + 卸载主村地图再进空好友图,之后 getFriendsInfo 因 isReachable=0 静默 return,
    //   玩家只看到一张只有自己的空图、没有任何提示。改为在卸图之前弹游戏自带文案 ACTION_CENTER_NETWARNING
    //   (「该功能需要联网才能使用哦!」,与活动中心离线体验一致),吞掉按钮回调。菜单回调不在 drawScene 帧栈上,可以发消息。
    // [2026-09-16 黄金岛审查修] 黄金岛底部菜单条是另一个类 NewSceneVillageMenuLayer,它的
    //   -[NewSceneVillageMenuLayer onButtonFriendSelected:]@0x25a4bc 与主村同构:一路过 gameMode/hasTopView 等
    //   本地门后,0x25a70a 调 [NewSceneData saveUserinfoToLocal]、0x25a728 调 startNewSceneFrom:toScene: 离岛去好友村,
    //   同样没有任何网络门 → 离线点了就被甩进只有自己的空好友图,且岛也退了。原来这道拦截只认主村的类名,
    //   岛上这个入口是漏的。两个类的这个选择子行为一致,合并进同一道拦截即可(弹框失败仍旧恢复寄存器走原版)。
    // [2026-10-04 第八轮 R8-B1] 主村不再拦,只拦岛上。根因:主线任务 11「看看外面的世界!」与任务 353「拜访丝尔特的庄园」
    //   (QuestData init 0x112ba2/0x112c06 置 operationType 1)只能由好友村回家时 -[FriendsVillageLayer
    //   reduceMemoryCallBack_goToHomeVillage] 0x108f38 [Quest checkAction:6 object:0] 完成,且要 hasVisitedNPC==1
    //   (0x1279ea;全二进制唯一置 1 点是特色庄园分支 0x10844a)。主村入口被拦后离线新号主线永远卡在第 11 条,
    //   包内本地的丝尔特庄园(xiaotulv_map,0x108546 loadMapdataFromResource:)也进不去。原版好友村离线并不挂死:
    //   好友/推荐/访客格在 0x107d6c/0x108106 的 isReachable 门失败时走 0x10832a showErrorMessage(原版连接错误框),
    //   getFriendsInfo/getTop10Info 离线 isReachable 门直接返回;特色庄园与丝尔特庄园两条本地分支无网络门。
    //   用户拍板:按原版离线表现,不加额外提示。岛上 NewSceneVillageMenuLayer 继续拦(离岛串门要走岛档落盘与跨场景过场,
    //   风险大,任务 11/353 在主村就能做)。串门时 gameMode=0,原版 saveToLocal 遇 0/6 跳过;移植层直接 saveMapData 的入口
    //   (mole_items give_goods_inner、mole_dev quest_jump 限时/VIP 分支、snapshot_save)已补 currentGameMode==1 门。
    if class == "NewSceneVillageMenuLayer"
        && sel == "onButtonFriendSelected:"
        && !env.options.network_access
    {
        let saved = [
            env.cpu.regs()[0],
            env.cpu.regs()[1],
            env.cpu.regs()[2],
            env.cpu.regs()[3],
        ];
        let msg = game_localized_string(env, "ACTION_CENTER_NETWARNING");
        if show_game_message_box(env, msg, 6, nil, SEL::null()) {
            log!("[MOLECHEAT] 离线:黄金岛上的好友/排行/串门入口需要联网 → 弹「该功能需要联网」提示,不离岛");
            env.cpu.regs_mut()[0] = 0;
            return true;
        }
        // 弹框没发出去(类/文案缺失):不静默吞按钮,恢复寄存器走原版(最坏只是离岛进空好友图,能正常回村)。
        env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
    }

    // [2026-09-16 黄金岛审查修] 离线点「免费贝壳」(HUD 菜单条上的 buttonFreeShells.png,ivar buttonAdwall):
    //   -[NewSceneVillageMenuLayer onButtonAdwallSelected:]@0x25cb28 与主村 -[VillageMenuLayer …] 同构,
    //   先 setGameMode:1(0x25cb56,没人还原)再打开淘米广告墙 ShowFreeShellsLayer —— 离线时广告墙拉不到
    //   任何数据,玩家看到一张空板,关掉之后 gameMode 已被改过,岛上交互跟着不对。
    //   照 F9-4 的写法在【按钮回调】这一层拦:既掐掉 setGameMode,也掐掉关闭时跨场景的那次 onButtonBuildSelected:。
    //   ★不拦 ShowFreeShellsLayer.open 本身 —— 作弊菜单的「免费贝壳墙」正是主动调它,拦了就废。
    if (class == "NewSceneVillageMenuLayer" || class == "VillageMenuLayer")
        && sel == "onButtonAdwallSelected:"
        && !env.options.network_access
    {
        let saved = [
            env.cpu.regs()[0],
            env.cpu.regs()[1],
            env.cpu.regs()[2],
            env.cpu.regs()[3],
        ];
        let msg = game_localized_string(env, "ACTION_CENTER_NETWARNING");
        if show_game_message_box(env, msg, 6, nil, SEL::null()) {
            log!("[MOLECHEAT] 离线:免费贝壳(广告墙)需要联网 → 弹「该功能需要联网」提示,不进空广告墙、不改 gameMode");
            env.cpu.regs_mut()[0] = 0;
            return true;
        }
        // 弹框没发出去:恢复寄存器走原版(不静默吞)。
        env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
    }

    // [扫描修 2026-09-15] F9-8 离线微博分享:-[SharedInterfaceLayer onSharedToSinaWeibo]@0x1a58b8 与
    //   onSharedToSinaWeiboGetShareReward@0x1a5a30 都没有网络门,直接进 ShareKit(钥匙串恒空 → 未授权 → 弹 OAuth WebView,
    //   网页必失败、关闭按钮依赖缺失的 UIBarButtonItem)。原版微信分支 onSharedToWeChat@0x1a5d8a 离线时弹
    //   SINAWEIBO_NO_CONNECT 并留在分享层;这里对微博两个入口照搬这个分支(同一文案、type 6、不 detech),不进 OAuth。
    //   分享奖励原由服务器发放,来源未核实,不在本地凭空发奖。
    if class == "SharedInterfaceLayer"
        && (sel == "onSharedToSinaWeibo" || sel == "onSharedToSinaWeiboGetShareReward")
        && !env.options.network_access
    {
        let saved = [
            env.cpu.regs()[0],
            env.cpu.regs()[1],
            env.cpu.regs()[2],
            env.cpu.regs()[3],
        ];
        let msg = game_localized_string(env, "SINAWEIBO_NO_CONNECT");
        if show_game_message_box(env, msg, 6, nil, SEL::null()) {
            log!("[MOLECHEAT] 离线:微博分享需要联网 → 照原版微信分支弹「连接不上互联网」提示,不进 ShareKit 授权页({sel})");
            env.cpu.regs_mut()[0] = 0;
            return true;
        }
        // 弹框没发出去:恢复寄存器走原版(不静默吞)。
        env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
    }

    // [扫描修 2026-09-15] F12-10 「左左右右」(沙滩WC,game_id 8,-[MiniGameManager enterMiniGame:stage:] tbb 第 8 路)靠
    //   IFAccelerometer 重力感应左右移动指挥官,ccTouchBegan: 只处理暂停/退出,触摸移动不了;touchHLE 桌面端只能
    //   "按住鼠标右键拖动"或手柄左摇杆模拟倾斜,原来只在日志里提示,玩家以为不能操作。
    //   做法:选关层 -[WashRoomLevelChoose startGame]@0x35dbfc(菜单按钮回调,不在帧栈上)本进程第一次被点时,
    //   弹游戏自带 MessageBox(type 8 = 带回调的确认按钮 buttonok1 → onButtonOK1: → [target performSelector:selector],
    //   同 -[DailySignLayer checkNetWork]@0x39a4ac 的用法),回调就是 startGame 本身 → 玩家点「确定」后照常开局;
    //   万一回调没触发,再点一次开始也会放行(标志已置)。只在桌面端弹:Android/iOS 有真传感器,提示反而误导。
    if class == "WashRoomLevelChoose"
        && sel == "startGame"
        && cfg!(not(any(target_os = "android", target_os = "ios")))
        && !WASHROOM_HINT_SHOWN.swap(true, O)
    {
        let this: id = Ptr::from_bits(env.cpu.regs()[0]);
        let saved = [
            env.cpu.regs()[0],
            env.cpu.regs()[1],
            env.cpu.regs()[2],
            env.cpu.regs()[3],
        ];
        let start_sel = island_sel(env, "startGame");
        let msg = crate::frameworks::foundation::ns_string::get_static_str(
            env,
            "「左左右右」靠重力感应左右移动:电脑上请按住鼠标右键拖动,或用手柄左摇杆倾斜。点「确定」开始游戏。",
        );
        log!("[MOLECHEAT] 左左右右(沙滩WC)操作提示:用右键拖拽或手柄左摇杆倾斜(首次开始时弹一次)");
        if show_game_message_box(env, msg, 8, this, start_sel) {
            env.cpu.regs_mut()[0] = 0;
            return true; // 等玩家点「确定」由 MessageBox 回调 startGame 开局
        }
        // 弹框失败(MessageBox 类缺失等):恢复寄存器,照常开局。
        env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
    }

    // [同步 iOS 2026-09-24 · 91eb00f] 下面这一块是 iOS 无 JIT 解释器上「点好友卡死 + 返回主村空村」根治在本文件里的部分,
    //   整块 #[cfg(target_os = "ios")]:桌面(JIT)上发包风暴很快跑完、main 一直放行原方法,离线点好友也已由上面 F9-4
    //   弹「需要联网」提示,不进好友村。
    //   位置:放在新模块调度【之后】(iOS 分支原来在 UI43 臂之后、模块调度之前)。mole_activity 的离线回环要按命令号先拿到
    //   sendPacket:commandId:,它不认识的命令(返回 None,寄存器已恢复)才落到这里被吞;黄金岛会话里下面岛臂的吞包本来也是吞。
    #[cfg(target_os = "ios")]
    {
        // [MoleWorld iOS · P0 修复] 离线"发包风暴"死循环根治(★点好友/进好友村卡死的真因)。
        // 离线下游戏仍调 sendPacket:commandId: 发网络包:残留缓冲/各联网界面里成百上千个包逐个发,
        // 每包都被 encodeWithCoder: 深度序列化(touchHLE 归档器每步新建 NSMutableData、去重命不中→
        // 不收敛),在一次 drawScene 的同步栈里刷成千上万次 = 永不返回 run-loop = 从不出帧(present 冻结)
        // = 整局卡死(看门狗/心跳症状 CCNode visit 0x2d30cc、FriendVillageUnit/Map 渲染同源)。
        // 已有掐断(下方)只在【进岛窗口/在岛】生效;主村点好友进好友村不在该窗口 → 风暴未被掐 → 卡死。
        // 这里把它扩到【全程离线】:离线本就发不出包(无服务器),吞掉 = 空过且根治风暴;对在线
        // (--allow-network-access)零影响(network_access 为真时不进此分支)。
        if !env.options.network_access
            && (sel == "sendPacket:commandId:"
                || sel == "sendAllBufferDatas"
                || sel == "sendAllBuffDataInNewSceneLoading")
        {
            return true;
        }

        // [MoleWorld iOS · P0 ★点好友卡死【真正根因,IDA 静态铁证 + 真机日志双证】]:
        // -[FriendsVillageLayer getFriendsInfo](点好友后 showWithParent 用 scheduleSelector 触发)在
        // isReachable==true 时:showLoadingLayer(弹 LoadingLayer 半透明遮罩 + [MBProgressHUD showHUDAddedTo:openGLView])
        // + connect2Server + [NetworkManager getFriendsInfo:/getFriendsVIPInfo:/getIsHaveNewVisitor](发好友列表请求)。
        // 那个 MBProgressHUD 加载转圈【只靠网络回包才 dismiss】。离线下回包永不到达(且请求已被上面 sendPacket 吞)→
        // 加载遮罩永不消失、UIKit HUD 盖住全屏 CAEAGLLayer → find_fullscreen_eagl_layer 返 nil → present 跌入
        // glReadPixels 慢路径 → 画面定格 = 用户看到的"点好友卡死"。★真相:guest 根本没冻,一直每帧出帧转圈
        // (真机日志 [PRESENT] 持续涨到 10496、[ANIMDT] frameDur≠0、零 [WATCHDOG] 已铁证),不是 CPU 死循环、
        // 也不是解释器指令算错。之所以"只在离线/仿佛只在 no-JIT":桌面若带 --allow-network-access 就真连服务器、
        // 回包 dismiss 加载层,故长期被误判。
        // 修:离线吞掉 getFriendsInfo(= 游戏自身"isReachable 为 false 即整段空过"的等价路径)→ 不弹会死等的加载
        // 遮罩、不发注定无回的请求 → 好友村照常显示(离线自然无好友数据)、留在全屏快路径、可正常浏览/返回,不再冻。
        // 在线(--allow-network-access)不进此分支,好友真连服务器正常拉列表,零影响。
        // 同族修复:showLoadingLayer 是好友村真正卡死的元凶——它挂 LoadingLayer 半透明遮罩 + MBProgressHUD,
        // 而 hideLoadingLayer 只在【网络回包】(onCommandReceived:/onStateChangedTo:)里触发。离线无回包 → 遮罩永驻、
        // 盖住全屏 → present 跌慢路径 → 画面定格=用户看到的"卡死"。它被 getFriendsInfo / getRandomMapdata /
        // onUnitTouched:(点好友村里的格子,含"我的村"入口)多处调用。离线吞掉它 = 一刀端掉所有路径的死等遮罩:
        // 好友村能进(onEnter 三件套全本地:setBackground 读本地 friendFront.plist + updateUnits/UI4Friends → 空村可渲染),
        // 点"我的村"格子能触发 goToHomeVillage(纯本地读档重建主村,不需网络)回到主村。离线 loading 本无意义,零副作用。
        // ★注意:这里【只吞 getFriendsInfo】,不再吞 showLoadingLayer——后者是【地图分步加载的驱动器】,
        // -[GameManager loadMapFromData:selector:mapData:forNPC:](0x2099c)在 0x20b28 处正是靠它启动
        // 回主村的加载流程。之前连它一起吞,导致"从好友村返回后:背景画了,地面/建筑/人物和村庄UI全没加载"。
        // 好友村卡死的真正修法是 ca_eagl_layer 的"跳过未聚焦小浮层"(留在全屏快路径),不需要吞加载层。
        // [同步 iOS 2026-09-24] 粗筛:FriendsVillageLayer 不在 intercept_wants 的 CLASSES 里,getFriendsInfo 按 G-07 的
        //   「受门控的 sel」写法只在 iOS 放行(见 intercept_wants 末尾),不改桌面的消息路由。
        if !env.options.network_access
            && class == "FriendsVillageLayer"
            && sel == "getFriendsInfo"
        {
            static FRIEND_CUT_LOGGED: AtomicBool = AtomicBool::new(false);
            if !FRIEND_CUT_LOGGED.swap(true, O) {
                log!(
                    "[MOLECHEAT] 离线:吞掉 FriendsVillageLayer.getFriendsInfo(不发注定无回的好友请求/不弹死等遮罩)"
                );
            }
            return true;
        }

        // 注:曾在此全局吞掉 MBProgressHUD.showHUD*(为把好友村拉回快路径)。现已撤除——真正的修法是
        // ca_eagl_layer::find_fullscreen_eagl_layer 跳过未聚焦的小浮层;而全局吞 HUD 有把游戏自身加载流程
        // 一并掐断的风险(返回主村的分步加载正是由加载层驱动)。

        // ★★ 血泪教训(勿再犯):intercept 在 objc_msgSend 真正派发【之前】被调用,此刻 guest 的调用
        // 参数还活在 CPU 寄存器(r0-r3)里。若在这里对一个【打算放行(return false)】的消息做 msg_send
        // 观测(哪怕只是读个 count),host 会去跑 guest 代码,把参数寄存器冲掉 → 放行后原方法拿到垃圾参数。
        // 实测:曾在此对 loadMapFromData: 加"读 mapdata.count"的诊断 → 主村地图加载失败、整屏纯绿(HUD 正常)。
        // 规则:intercept 里做 msg_send 只允许配 `return true`(吞掉该调用);要观测放行路径,另找安全时机
        // (如帧边界、或在 host 实现的框架函数里),不要在派发前动寄存器。
    }

    // ===== ONLINE MODE:登录通行证绕过 + 米米号注入(全 gate 在 online_login_mimi) =====
    // 离线(默认)每条分支都是空过,单机路径逐字节不变。仅 --allow-network-access + MOLE_MIMI 时生效。
    if let Some(mimi) = online_login_mimi(env) {
        // 捕获真正的 MainMenuScene 实例(runningScene 只是 CCScene 壳,菜单层在其子节点)。
        if class == "MainMenuScene" {
            let s = env.cpu.regs()[0];
            if s != 0 {
                MAINMENU_SCENE.store(s, O);
            }
        }
        // [扫描修 2026-09-15] F11-1 主菜单「切换账号」-[MainMenuScene onButtonChangeIDSelected:]@0xb523c。
        //   原版分支:isConnected 且 GameData.userInfoData.userId!=0(0xb5342)→ byte_B409B0=0 + setDelegateLoginMainMenu:
        //   + MBProgressHUD,state==4 时 loginWith...InSendType:3,否则 getLocalUserAndMapInfo(重拉 1001→compare);
        //   只有 userId==0 且 nextStorySectionId<=1 才走 showLoginView@0xb6140(→ reconnectUsingNewHD + setGameId:
        //   + [TMALoginViewController showAccountManagerViewWithDelegate:andUserID:])。在线合成登录后 userId 恒为米米号,
        //   所以这个按钮永远到不了账号菜单。
        //   · 账号菜单模式(MOLE_ACCOUNT_MENU)且登录包已发出:守卫(isEnable/isClickingMenu)照原版判;通过则吞掉原方法,
        //     照原版 0xb52ba 先把 isEnable 清 0 挡连点,锁存场景指针;下一帧在 drawScene 寄存器恢复安全区发原版
        //     showLoginView(它自带重连 + 弹账号菜单,之后 MENU_ACTIVE → passport 代理 → P3 抓 user_id 的现成链路照常接上)。
        //     不在这里内联派发:showLoginView 会断开重连并弹 UIKit 视图,嵌在菜单触摸派发栈里有重入卡死风险。
        //   · 默认模式(账号来自启动器 MOLE_MIMI):本进程第一次点时弹游戏自带 MessageBox 说明「账号由启动器决定」,
        //     type 8 的回调就是 onButtonChangeIDSelected: 本身(原方法不读 sender,r2 任意),玩家点「确定」后照原版继续
        //     (重拉存档语义不变),不改账号;之后再点直接走原版。按钮回调不在 drawScene 帧栈上,同 F12-10 的用法。
        //   · 登录包发出前 / 守卫不通过 / 槽值异常:一律放行原方法(= 修前行为)。
        // [2026-10-05 伪原版登录] 账号菜单模式、还没有账号(没记住、启动器也没给):
        //   · 标题「点击进入游戏」改为弹原版账号菜单(和「切换账号」同一路径),先登录再进村,不以游客身份离线开档;
        //   · 原版自己连上服务器后发的游客登录包(米米号 0)拦掉 —— 选号成功后由原版回调用选中的号重新登录。
        if account_menu_mode() && !LOGIN_ARMED.load(O) {
            // 启动时的新设备注册检查(LoadingLayer checkRegister@0x12fe94):不可达且本机没有米米号时原版弹
            // 「你的设备现在无法连接网络…」再进标题。账号菜单模式下登录走账号菜单,不需要这条提示,也不做设备注册:
            // 照原版「本机已有米米号」那条分支(0x12ff88)直接 loadMenuScene。先照原方法开头把自己从调度器摘掉。
            if class == "LoadingLayer" && sel == "checkRegister" {
                let this: id = Ptr::from_bits(env.cpu.regs()[0]);
                let sched_cls = env.objc.get_known_class("CCScheduler", &mut env.mem);
                let shared = island_sel(env, "sharedScheduler");
                let sched: id = msg_send(env, (sched_cls, shared));
                let unsched = island_sel(env, "unscheduleSelector:forTarget:");
                let cr = island_sel(env, "checkRegister");
                let _: () = msg_send(env, (sched, unsched, cr, this));
                let lm = island_sel(env, "loadMenuScene");
                let _: () = msg_send(env, (this, lm));
                log!("[MOLECHEAT] 账号菜单模式:跳过新设备注册与无网提示,直接进标题画面(登录走账号菜单)");
                return true;
            }
            if class == "MainMenuScene" && sel == "onButtonPlaySelected:" {
                let scene = env.cpu.regs()[0];
                if let Some(enable_ptr) = mainmenu_change_id_guard(env, scene) {
                    env.mem.write(enable_ptr, 0u8);
                    if mimi != 0 {
                        // 记住的号(或启动器指定的号):照原版「进入游戏」直接登录进村。
                        arm_online_login(mimi);
                        log!("[MOLECHEAT] 账号菜单模式:「进入游戏」用记住的账号登录 米米号={}", mimi);
                    } else {
                        PENDING_SHOW_LOGIN.store(scene, O);
                        log!("[MOLECHEAT] 账号菜单模式:还没有账号,「进入游戏」改为弹原版账号菜单");
                    }
                    env.cpu.regs_mut()[0] = 0;
                    return true;
                }
            }
            // 没选号之前不建立游戏服连接(打开菜单时原版 showLoginView 会 reconnectUsingNewHD → establishConnection):
            // 否则这条连接只能发游客登录包,拦掉后又会在服务端「60 秒内必须登录」到点被断开。选号成功后原版回调
            // onTaomeeLoginViewDidUnload… 会再调 establishConnection(那时已武装,放行)。
            if class == "NetworkManager" && sel == "establishConnection" {
                log!("[MOLECHEAT] 账号菜单模式:还没选号,暂不连接游戏服");
                return true;
            }
            if class == "NetworkManager" && sel == "loginWithDeviceInfoAndUserIDInfoInSendType:" {
                log!("[MOLECHEAT] 账号菜单模式:还没选号,拦下游客登录包(选号后由原版回调重新登录)");
                return true;
            }
        }
        if class == "MainMenuScene"
            && sel == "onButtonChangeIDSelected:"
            && (LOGIN_PKT_SENT.load(O) || account_menu_mode())
        {
            let scene = env.cpu.regs()[0];
            if let Some(enable_ptr) = mainmenu_change_id_guard(env, scene) {
                if account_menu_mode() {
                    env.mem.write(enable_ptr, 0u8);
                    PENDING_SHOW_LOGIN.store(scene, O);
                    log!("[MOLECHEAT] 账号菜单模式:主菜单点「切换账号」→ 吞掉原方法,下一帧改派原版 showLoginView(弹账号管理菜单)");
                    env.cpu.regs_mut()[0] = 0;
                    return true;
                } else if !CHANGEID_HINT_SHOWN.swap(true, O) {
                    let saved = [
                        env.cpu.regs()[0],
                        env.cpu.regs()[1],
                        env.cpu.regs()[2],
                        env.cpu.regs()[3],
                    ];
                    let this: id = Ptr::from_bits(scene);
                    let cb = island_sel(env, "onButtonChangeIDSelected:");
                    let msg = crate::frameworks::foundation::ns_string::get_static_str(
                        env,
                        "账号由启动器决定:游戏内不能切换账号。换号请在启动器里修改米米号(MOLE_MIMI)和密码(MOLE_PASSWORD)后重启游戏。点「确定」按原版重新同步存档。",
                    );
                    log!("[MOLECHEAT] 在线:主菜单点「切换账号」→ 提示账号由启动器环境变量决定(本进程只提示一次;要游戏内换号请设 MOLE_ACCOUNT_MENU=1)");
                    if show_game_message_box(env, msg, 8, this, cb) {
                        env.cpu.regs_mut()[0] = 0;
                        return true; // 等玩家点「确定」由 MessageBox 回调 onButtonChangeIDSelected: 走原版
                    }
                    // 弹框没发出去:恢复寄存器,照原版执行。
                    env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
                }
            }
        }
        // [扫描修 2026-09-15] F11-4 登录回包账号校验失败的可见提示(仅默认在线模式)。
        //   -[MainMenuScene onLoginMainMenuCommandReceived:]@0xb6958:r0=self,r2=回包头(0xb696c mov r5,r2;0xb6974 [r5 errorID]
        //   → -[MVPacketHeader errorID]@0x12444c 纯 ivar 取值;commandID@0x1243ec 同理)。私服密码不符回 cmd 1234 + errorID 112
        //   + sendFlag 1234(私服登录处理的密码校验分支)→ 原版 0xb6a14 落到 0xb7024:resetTaomeeUserInfoData,
        //   0xb7480 cmp #0x70 → UIAlertView「LOGIN_ID_PASSWORD_INCORRECT」。touchHLE 的 UIAlertView 立即按索引 0 自动关闭(F11-6),
        //   alertView:didDismissWithButtonIndex:@0xb7db0 断线时还会 setState:2+establishConnection 重连重登,玩家只看到卡在标题。
        //   这里只读 errorID/commandID(游戏自己的取值器,不改任何参数与返回),命中就锁存标志,恢复 r0-r3 后放行原方法;
        //   提示由 drawScene 安全区用游戏自带 MessageBox 弹,每进程一次。日志与提示都不含任何账号凭据内容。
        //   账号菜单模式不弹:那里账号来自 passport 菜单,原版错误链(showLoginView / loginForUser:withDelegate:)才是忠实入口。
        if class == "MainMenuScene"
            && sel == "onLoginMainMenuCommandReceived:"
            && !account_menu_mode()
            && !AUTH_FAIL_HINT_SHOWN.load(O)
        {
            let saved = [
                env.cpu.regs()[0],
                env.cpu.regs()[1],
                env.cpu.regs()[2],
                env.cpu.regs()[3],
            ];
            let hdr: id = Ptr::from_bits(saved[2]);
            if hdr != nil {
                // 方法类型:errorID / commandID 都是 L(unsigned long)getter,返回值按寄存器原样取 u32。
                let err_s = island_sel(env, "errorID");
                let err: u32 = msg_send(env, (hdr, err_s));
                if err == 112 {
                    let cmd_s = island_sel(env, "commandID");
                    let cmd: u32 = msg_send(env, (hdr, cmd_s));
                    if cmd == 1234 && !AUTH_FAIL_HINT_PENDING.swap(true, O) {
                        log!("[MOLECHEAT] 在线:登录回包 errorID=112(账号校验失败)→ 下一帧弹提示,请检查启动器里的米米号/密码配置");
                    }
                }
            }
            env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
            // 落到下面:返回 false,原方法照常处理(本钩子只读)。
        }
        // (0) Serverlist 注入:游戏向 mlogin.61.com/ipsvr.fcgi 发 ASIHTTPRequest 取 JSON(CFHTTP
        // touchHLE 没实现=死路)。直接注入私服、复用游戏 parseData:,跳过死 HTTP,放行后不跑真方法。
        if class == "TaomeeGetServerIpListManager"
            && sel == "getServerListWithServiceName:andDelegate:"
        {
            let manager: id = Ptr::from_bits(env.cpu.regs()[0]);
            let delegate: id = Ptr::from_bits(env.cpu.regs()[3]);
            inject_serverlist(env, manager, delegate);
            return true; // handled; skip the dead real HTTP fetch
        }
        // AsyncSocket.setSocketFromStreamsAndReturnError: pulls the native socket fd via
        // CFReadStreamCopyProperty(kCFStreamPropertySocketNativeHandle), which touchHLE doesn't
        // implement → it returns null and AsyncSocket would closeWithError (or crash) so the
        // connection never reaches didConnect. We don't need the native socket — read/write go
        // through the CFStreams — so force success (BOOL YES) and skip the real method; then
        // doStreamOpen proceeds to onSocket:didConnectToHost: (state=4). connectedHost/connectedPort
        // are nil-safe (return nil/0) when theSocket4/6 stay unset.
        if class == "AsyncSocket" && sel == "setSocketFromStreamsAndReturnError:" {
            env.cpu.regs_mut()[0] = 1; // BOOL YES
            return true;
        }
        // (1) 强制 wire 米米号:MVPacketHeader setUserID: 的入参在 R2,改写后放行真 setter
        //     (覆盖所有 sendType,含 onStateChangedTo:4 走 sendType3 读本地 userId 的路径)。
        if LOGIN_ARMED.load(O) && class == "MVPacketHeader" && sel == "setUserID:" {
            // 账号菜单模式用真正登录的米米号(passport 回的 user_id),默认模式仍用 MOLE_MIMI。
            env.cpu.regs_mut()[2] = if account_menu_mode() {
                LOGIN_MIMI.load(O)
            } else {
                mimi
            };
            // 落到下面:返回 false,真 setUserID: 用我们的值
        }
        // (2) 登录密码 MD5 块的明文来源:taomeePassword getter 返回 MOLE_PASSWORD。
        //     未设则不拦(空哈希,宽松服务器接受)。
        if LOGIN_ARMED.load(O) && class == "TaomeeUserInfo" && sel == "taomeePassword" {
            if let Some(p) = login_password() {
                let ns = crate::frameworks::foundation::ns_string::from_rust_string(env, p);
                // [扫描修 2026-09-15] F10-7 getter 返回值按 Cocoa 约定是 autoreleased(游戏不会 release 它),
                //   以前直接返回 from_rust_string 的 +1 → 每次读密码泄漏一个串。
                let ns = autorelease(env, ns);
                env.cpu.regs_mut()[0] = ns.to_bits();
                return true;
            }
        }
        // (G1) Gate A(onButtonChangeIDSelected:)+ Gate C(onTaomeeLoginViewDidUnload:)。
        if (LOGIN_ARMED.load(O) || (account_menu_mode() && MENU_REQUESTED.load(O))) && class == "NetworkManager" && sel == "isReachable" {
            env.cpu.regs_mut()[0] = 1;
            return true;
        }
        // (G2) Gate B(showAccountManagerViewWithDelegate:)。
        if (LOGIN_ARMED.load(O) || (account_menu_mode() && MENU_REQUESTED.load(O)))
            && class == "TMA_ASIHTTPRequest"
            && sel == "isNetworkReachable"
        {
            env.cpu.regs_mut()[0] = 1;
            return true;
        }
        // (G3) 吞掉死掉的淘米通行证 HTTP(sendRequest:1012),改为 arm 延迟合成。
        // ★账号菜单模式:不吞,放原版发真 passport 1012,让账号管理菜单 UI 走真流程渲染出来。
        if class == "TMADataManager" && sel == "autoLoginWithUserID:" {
            if account_menu_mode() {
                return false;
            }
            if LOGIN_ARMED.load(O) {
                LOGIN_MIMI.store(mimi, O);
                LOGIN_PWD.with(|c| *c.borrow_mut() = std::env::var("MOLE_PASSWORD").ok());
                if !LOGIN_ARMED.swap(true, O) {
                    log!(
                        "[MOLECHEAT] 在线:拦截 autoLoginWithUserID:,改为合成登录成功 米米号={}",
                        mimi
                    );
                }
                return true;
            }
        }
        // ===== 账号菜单模式 passport 代理(让 touchHLE 也弹原版账号菜单)=====
        if account_menu_mode() {
            // [2026-10-05 官网账号中心] 「修改密码」「找回密码」「申请米米号」改到官网办:游戏内改密(passport 1002)
            //   服务端拿不到明文,改了会让官网 / 2016 联机版 / HD 三处密码分叉,已停用;找回(1010)要靠 QQ 邮箱验证;
            //   注册要凭注册口令。点这三个按钮不再打开原版子界面,只弹提示。
            if class.starts_with("TMA") {
                if let Some((title, text)) = account_menu_web_hint(sel) {
                    log!("[MOLECHEAT] 账号菜单:{} → 提示去官网办理", sel);
                    show_system_alert(env, title, text);
                    env.cpu.regs_mut()[0] = 0;
                    return true;
                }
            }
            // 玩家点"切换账号"= showAccountManagerViewWithDelegate:andUserID:,激活 passport 代理。
            // 只代理这之后的 passport;之前进村自动发的 autoLogin 不碰(它走会崩的静默登录分支)。
            if sel == "showAccountManagerViewWithDelegate:andUserID:" {
                if !MENU_ACTIVE.swap(true, O) {
                    log!("[MOLECHEAT] ★切换账号入口,激活 passport 代理");
                }
            }
            // (P0') [2026-10-05 伪原版登录] 记下原版表单的每个键值(r2=值,r3=键),代理时原样转发。宿主 msg_send 会改写
            //      r0-r3,记完恢复快照再放行真方法。
            if class == "TMA_ASIFormDataRequest" && sel == "setPostValue:forKey:" {
                let saved = [
                    env.cpu.regs()[0],
                    env.cpu.regs()[1],
                    env.cpu.regs()[2],
                    env.cpu.regs()[3],
                ];
                let (val, key): (id, id) = (Ptr::from_bits(saved[2]), Ptr::from_bits(saved[3]));
                if key != nil {
                    let k = crate::frameworks::foundation::ns_string::to_rust_string(env, key).into_owned();
                    let v = if val == nil {
                        String::new()
                    } else {
                        let d = env.objc.register_host_selector("description".to_string(), &mut env.mem);
                        let ds: id = msg_send(env, (val, d));
                        if ds == nil {
                            String::new()
                        } else {
                            crate::frameworks::foundation::ns_string::to_rust_string(env, ds).into_owned()
                        }
                    };
                    let mut f = PASSPORT_FIELDS.lock().unwrap();
                    if f.len() > 32 {
                        f.remove(0); // 没被代理掉的旧请求(放行了真发送)不无限累积
                    }
                    match f.iter_mut().find(|(r, _)| *r == saved[0]) {
                        Some((_, kv)) => {
                            kv.retain(|(kk, _)| *kk != k);
                            kv.push((k, v));
                        }
                        None => f.push((saved[0], vec![(k, v)])),
                    }
                }
                env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
            }
            // (P4) [2026-10-05 伪原版登录] requestFinish: 收尾(0x4b0156):回包带错误码时,原版在 keyWindow 子视图里找
            //      UIAlertView,找不到才补弹「系统超时」框——本意是前面已弹过具体错误(如「密码错误」)就不再弹。touchHLE 的
            //      弹框不在 keyWindow 子视图里,于是每次错误都多弹一个「服务器繁忙」。只拦 requestFinish: 内的这一处调用,
            //      真正的超时(checkTimeout 发起)照常弹。
            if class == "TMAHttpManager" && sel == "showSystemTimeoutErrorAlertViewBox" {
                let lr = env.cpu.regs()[14] & !1;
                if (0x4aebcc..0x4b036c).contains(&lr) {
                    log!("[MOLECHEAT] 账号菜单模式:已弹过具体错误提示,略过 requestFinish: 收尾的系统超时框");
                    return true;
                }
            }
            // (P5) [2026-10-05] 账号菜单还没打开过时(用记住的账号直接进村),原版进村后会在后台发自动登录 1012;这时
            //      代理没开(代理它会走静默登录的崩溃分支),请求打到早已不存在的淘米服务器,超时后弹淘米组件的
            //      「请求超时,请稍后重试!」(TMALocalizable REQUEST_TIME_OUT)——玩家什么也没做却看到报错。
            //      菜单没激活时不显示这一句;菜单里的请求都走代理,照常提示。
            if class == "UIAlertView" && sel == "show" && !MENU_ACTIVE.load(O) {
                let saved = [
                    env.cpu.regs()[0],
                    env.cpu.regs()[1],
                    env.cpu.regs()[2],
                    env.cpu.regs()[3],
                ];
                let this: id = Ptr::from_bits(saved[0]);
                let msg_sel = island_sel(env, "message");
                let m: id = msg_send(env, (this, msg_sel));
                let text = if m == nil {
                    String::new()
                } else {
                    crate::frameworks::foundation::ns_string::to_rust_string(env, m).into_owned()
                };
                env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
                if text == TMA_REQUEST_TIME_OUT {
                    log!("[MOLECHEAT] 账号菜单模式:菜单未打开,后台自动登录的通行证请求超时,不弹「{}」", text);
                    return true;
                }
            }
            // (P0) 抓 TMAHttpManager sendRequest: 的命令字(reqID),紧接着的 addOperation: 代理时据此构造 body。
            if class == "TMAHttpManager" && sel == "sendRequest:" {
                PENDING_REQID.store(env.cpu.regs()[2], O);
            }
            // (K') [2026-10-05 伪原版登录] 钥匙串读写落到用户数据目录(见 KEYCHAIN_FILE)。
            //      +passwordForService:account:(r2 服务名,r3 账号)→ 值或 nil;
            //      +setPassword:forService:account:(r2 值,r3 服务名,账号在栈上 [sp])→ YES;
            //      +deletePasswordForService:account:(r2 服务名,r3 账号)→ YES。服务名只有 "Taomee.sskeychain" 一个,按账号存。
            if class == "TMA_SSKeychain"
                && std::env::var("MOLE_REAL_KEYCHAIN").as_deref() != Ok("1")
                && matches!(
                    sel,
                    "passwordForService:account:" | "setPassword:forService:account:" | "deletePasswordForService:account:"
                )
            {
                let r = env.cpu.regs();
                let (r2, r3, sp) = (r[2], r[3], r[13]);
                let s_of = |env: &mut Environment, bits: u32| -> Option<String> {
                    let o: id = Ptr::from_bits(bits);
                    (o != nil).then(|| crate::frameworks::foundation::ns_string::to_rust_string(env, o).into_owned())
                };
                match sel {
                    "passwordForService:account:" => {
                        let acct = s_of(env, r3).unwrap_or_default();
                        let v = keychain_with(|kc| kc.iter().find(|(a, _)| *a == acct).map(|(_, v)| v.clone()));
                        env.cpu.regs_mut()[0] = match v {
                            Some(v) => {
                                let ns = crate::frameworks::foundation::ns_string::from_rust_string(env, v);
                                autorelease(env, ns).to_bits()
                            }
                            None => 0,
                        };
                    }
                    "setPassword:forService:account:" => {
                        let acct_bits: u32 = env.mem.read(ConstPtr::<u32>::from_bits(sp));
                        let (val, acct) = (s_of(env, r2).unwrap_or_default(), s_of(env, acct_bits).unwrap_or_default());
                        // 原版存的是「密码@NickName:…@IconIdex:…」:同一个号改了密码(修改密码成功后原版重存)就同步到记住的账号。
                        if let (Ok(uid), Some((ru, rp))) = (acct.parse::<u32>(), remembered_account()) {
                            let pwd = val.split("@NickName:").next().unwrap_or("").split("@IconIdex:").next().unwrap_or("");
                            let pwd = pwd.split("@showTag:").next().unwrap_or("");
                            if uid == ru && !pwd.is_empty() && pwd != rp {
                                remember_account(uid, pwd);
                                LOGIN_PWD.with(|c| *c.borrow_mut() = Some(pwd.to_string()));
                            }
                        }
                        keychain_with(|kc| {
                            kc.retain(|(a, _)| *a != acct);
                            kc.push((acct, val));
                            keychain_save(kc);
                        });
                        env.cpu.regs_mut()[0] = 1;
                    }
                    _ => {
                        let acct = s_of(env, r3).unwrap_or_default();
                        keychain_with(|kc| {
                            kc.retain(|(a, _)| *a != acct);
                            keychain_save(kc);
                        });
                        env.cpu.regs_mut()[0] = 1;
                    }
                }
                return true;
            }
            // (K) keychain 桩:TMA_SSKeychain 被 touchHLE fake 成 nil,登录成功路径拿 allAccounts(nil)
            //     当指针解引用 → null-page 崩。至少让 allAccounts 回【空数组】(非 nil)。
            //     MOLE_REAL_KEYCHAIN=1 时类是真的(classes.rs 不 fake),交给原版实现。
            if class == "TMA_SSKeychain"
                && sel == "allAccounts"
                && std::env::var("MOLE_REAL_KEYCHAIN").as_deref() != Ok("1")
            {
                let arr = crate::frameworks::foundation::ns_array::from_vec(env, vec![]);
                let arr = autorelease(env, arr);
                env.cpu.regs_mut()[0] = arr.to_bits();
                return true;
            }
            // (J) ★绕开 touchHLE 没实现的 JSONKit(JKDictionary/JKArray 是 unimplemented class → 解析 nil → 崩):
            //     拦 TMAHttpManager getDictionaryWithJsonData:,自己在 Rust 解析 passport 响应 JSON
            //     构造【标准 NSDictionary】喂回,客户端 requestFinish: 照常 objectForKey: 取 status_code/extra_data 分发。
            if class == "TMAHttpManager" && sel == "getDictionaryWithJsonData:" {
                // [2026-09-16] F1-04 nsdata_to_bytes 发了 length/bytes 两次宿主 msg_send(返回后 r0-r3 是被调方留下的值);
                //   空键路径要放行真方法,先快照、落空前恢复。真方法@0x4aeb8c 眼下只用 r2,不恢复也侥幸无害,但不能靠侥幸。
                let saved = [
                    env.cpu.regs()[0],
                    env.cpu.regs()[1],
                    env.cpu.regs()[2],
                    env.cpu.regs()[3],
                ];
                let data: id = Ptr::from_bits(saved[2]);
                let bytes = nsdata_to_bytes(env, data);
                let pairs = parse_flat_json(&bytes);
                if !pairs.is_empty() {
                    let dict = build_nsdict(env, &pairs);
                    log!(
                        "[MOLECHEAT] getDictionaryWithJsonData: 绕 JSONKit → Rust 构造 NSDictionary({} 键)",
                        pairs.len()
                    );
                    env.cpu.regs_mut()[0] = dict.to_bits();
                    return true;
                }
                env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
            }
            // (P1) 拦 TMA_ASINetworkQueue addOperation:(passport 真正的发送动作),代理到私服 shim。
            //      只在切换账号激活后代理(避免碰进村自动 autoLogin 的静默登录崩溃分支)。
            if MENU_ACTIVE.load(O) && class == "TMA_ASINetworkQueue" && sel == "addOperation:" {
                // [2026-09-16] F1-04 passport_proxy_enqueue 先经 asi_request_url 发 url/absoluteString 两次宿主 msg_send;
                //   非 passport URL 或没抓到 reqID 时返回 false、要放行真 addOperation:(@0x4d6ac4 开头 mov r5,r0 取 self),
                //   不恢复就会拿 NSString 当 self 跑。它内部的每个 return false 都由这里统一恢复 r0-r3。
                let saved = [
                    env.cpu.regs()[0],
                    env.cpu.regs()[1],
                    env.cpu.regs()[2],
                    env.cpu.regs()[3],
                ];
                let req: id = Ptr::from_bits(saved[2]);
                if passport_proxy_enqueue(env, req) {
                    return true;
                }
                env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
            }
            // (P2) 回灌:原版 requestFinish: 读 [request responseData] 时,把代理拿到的 JSON 喂回去。
            if sel == "responseData"
                && (class == "TMA_ASIFormDataRequest" || class == "TMA_ASIHTTPRequest")
            {
                let req_bits = env.cpu.regs()[0] as u32;
                let bytes = {
                    let resp = PASSPORT_RESP.lock().unwrap();
                    resp.iter()
                        .find(|(b, _)| *b == req_bits)
                        .map(|(_, v)| v.clone())
                };
                if let Some(bytes) = bytes {
                    let data = crate::frameworks::foundation::ns_url_connection::nsdata_from_bytes(
                        env, &bytes,
                    );
                    env.cpu.regs_mut()[0] = data.to_bits();
                    return true;
                }
            }
            // (P3) passport 登录成功后原版回调 onTaomeeLoginViewDidUnload...,捕获 user_id 武装 TCP 登录链
            //      (setUserID/taomeePassword/isReachable 等门 gate 在 LOGIN_ARMED),让换号后能真连 TCP 1234。
            if class == "MainMenuScene"
                && sel == "onTaomeeLoginViewDidUnloadWithUserID:password:returnCode:"
            {
                let saved = [
                    env.cpu.regs()[0],
                    env.cpu.regs()[1],
                    env.cpu.regs()[2],
                    env.cpu.regs()[3],
                ];
                let uid = saved[2];
                if uid != 0 {
                    LOGIN_MIMI.store(uid, O);
                    // [2026-10-05 伪原版登录] 密码取原版回调的入参(玩家在账号菜单里输入的明文),游戏服登录包据此算哈希;
                    //   登录成功的账号记住,下次启动直接用。
                    let pw_ns: id = Ptr::from_bits(saved[3]);
                    let pwd = if pw_ns == nil {
                        String::new()
                    } else {
                        crate::frameworks::foundation::ns_string::to_rust_string(env, pw_ns).into_owned()
                    };
                    if !pwd.is_empty() || remembered_account().map(|(u, _)| u) != Some(uid) {
                        remember_account(uid, &pwd);
                    }
                    // 空密码不覆盖已有的(我们自己补发回调时传的就是这里记下的密码,不能被空串冲掉)。
                    let changed_uid = LOGIN_MIMI_PREV.swap(uid, O) != uid;
                    if !pwd.is_empty() || changed_uid {
                        LOGIN_PWD.with(|c| *c.borrow_mut() = Some(pwd));
                    }
                    MAP_SYNC_PATCH.store(true, O);
                    CRACK_PATCHES_DIRTY.store(true, O);
                    env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
                    if !LOGIN_ARMED.swap(true, O) {
                        log!(
                            "[MOLECHEAT] 账号菜单模式:passport 登录成功 user_id={},武装 TCP 登录链",
                            uid
                        );
                    }
                }
                // 放行真回调(establishConnection -> serverlist -> TCP)。
            }
        }
        // establishConnection 开头 `if(self->isReachable_)` 读的是 IVAR(G1 只改了方法),
        // 进入前先 [self setIsReachable:YES] 置 ivar,否则直接 bail 不连。放行真方法。
        if (LOGIN_ARMED.load(O) || (account_menu_mode() && MENU_REQUESTED.load(O))) && class == "NetworkManager" && sel == "establishConnection" {
            // [2026-09-16] F1-04 setIsReachable: 是宿主 msg_send,返回后 r0-r3 是被调方留下的值。现在只因
            //   -[NetworkManager setIsReachable:]@0xed30c 恰好是 `strb r2,[r0,r1]; bx lr` 才保住 r0(r1 已变成 180),
            //   真方法@0xe104c 开头 mov r8,r0 取 self。放行前恢复快照,不靠被调方的实现细节。
            let saved = [
                env.cpu.regs()[0],
                env.cpu.regs()[1],
                env.cpu.regs()[2],
                env.cpu.regs()[3],
            ];
            let nm: id = Ptr::from_bits(saved[0]);
            let set = env
                .objc
                .register_host_selector("setIsReachable:".to_string(), &mut env.mem);
            let _: () = msg_send(env, (nm, set, true));
            env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
            // 落到下面 -> 返回 false,真 establishConnection 用 isReachable_=1 运行
        }
        // HUD 统计:state 6 = 发了一个包,state 7 = 解析了一个包。一律 pass-through ——
        // 尤其 state 8(伪 "Error connecting" 断开):实测它是 connect-retry 流程一环,抑制会让
        // 连接建不起来;真正的进村卡点在下游(LoadingLayer update:/loadTarget 不复触发)。
        if class == "NetworkManager" && sel == "changeStateTo:withMessage:" {
            let state = env.cpu.regs()[2] as i32;
            if state == 6 {
                PKTS_SENT.fetch_add(1, O);
                LAST_SEND_AT.with(|c| c.set(Some(std::time::Instant::now())));
            } else if state == 7 {
                PKTS_RECV.fetch_add(1, O);
                STATE_IS_7.store(true, O); // connection is up → safe to start the HUD tick
                LAST_SEND_AT.with(|c| {
                    if let Some(t) = c.get() {
                        LAST_RTT_MS.store(t.elapsed().as_millis() as u32, O);
                    }
                });
            }
            return false;
        }
        // ★ 15s 断连根治(走原版 play-login 语义)。passport 回调以 sendType 3 发登录(1234)→
        // loginWith...InSendType: 末尾 switch 把 sendType 3 映射成 sendFlag=1000;但客户端把发出的命令
        // 按 sendFlag 当 key 存进 UnreadPacketsDic_(sendPacket:commandId:),回包按 sendFlag 移除。
        // 服务端登录回包用 sendFlag=1234(原版语义:onLoginMainMenuCommandReceived 据此置 byte_B409B0
        // 进村)→ 对不上 key "1000" → 清不掉 → checkTimeOut@15s 超时 → disconnect → 重连 churn →
        // socket 回调狂刷饿死 run-loop → 画面冻结。原版 play-login 本就是 sendType 1(switch:1→
        // sendFlag 1234),与 3 的唯一实际差别就是 sendFlag(userID/密码都回落到 taomeeUserID+
        // taomeePassword,mole_cheats 已设)。把 3 改成 1 → 请求 sendFlag=1234 → 回包自然匹配清超时
        // + 置 byte_B409B0 → 进村。服务端一行不改,纯把客户端登录摆回原版姿势。
        if class == "NetworkManager" && sel == "loginWithDeviceInfoAndUserIDInfoInSendType:" {
            if env.cpu.regs()[2] == 3 {
                env.cpu.regs_mut()[2] = 1;
                log!("[MOLECHEAT] 在线:登录 sendType 3→1(原版 play-login,请求 sendFlag=1234,根治 15s 超时断连)");
            }
            return false; // 用改过的 sendType 跑真 loginWith...
        }
        // ★ Spurious-disconnect root cause (empirically pinned via the changeStateTo:8 caller-LR =
        // 0xebc60 = -[NetworkManager onServerListResult:], message "Error connecting to server"):
        // the game's ORIGINAL flow fetches the server list over HTTP, but our private host serves only
        // the raw TCP game protocol (no HTTP list endpoint), so onServerListResult: is invoked with
        // success=NO → it falls straight through to changeStateTo:8 "Error connecting to server" →
        // MainMenuScene goes back to the title (entermainmenu), derailing village loading. Our
        // synthetic passport flow already establishes the TCP link directly (establishConnection
        // cold-connect; 1234→1052→1001 all succeed regardless of this HTTP result), so this HTTP
        // server-list callback is redundant — skip it to kill the bogus disconnect. (Verified: with
        // the island hook OFF the state-8 still fired from here, and no -[NetworkManager disconnect]
        // was ever called, ruling out the OnLoginOk userId-guard / onSocketDidDisconnect: path.)
        // onServerListResult: is called BOTH with success=YES (a3!=0 → it connects to the
        // serverLinkInfoList; THIS is the live connection path — must NOT be skipped) and with
        // success=NO (a3==0 → the HTTP list fetch failed → falls through to changeStateTo:8 "Error
        // connecting to server" → entermainmenu → derails the village). So skip ONLY the a3==0 call
        // (suppress the bogus disconnect) and let the a3!=0 call run normally (keep the connection).
        // onServerListResult:(success) is -[HttpManager callDelegateServerList]'s callback with
        // success = HttpManager.result_ (the HTTP server-list fetch result). Our private host serves
        // only the raw TCP game protocol (no HTTP list endpoint), so result_ == NO → onServerListResult:
        // falls through to changeStateTo:8 "Error connecting to server" → entermainmenu → derails the
        // village. FAITHFUL fix: force success = YES so it takes the connect path instead — if already
        // connected (our establishConnection cold-connect) it just returns; otherwise it connects to
        // the injected serverLinkInfoList. Either way: no bogus disconnect, and the real flow proceeds.
        if sel == "onServerListResult:" {
            return false;
        }
        // Diagnose the village render: -[LoadingLayer update:] (scheduled by showWithTarget:) is what
        // schedules loadTarget on the main thread. If it never fires after showWithTarget:4, the village
        // scene (case 4 → loadFromLocal + startGame) is never built.
        if class == "LoadingLayer" && sel == "update:" {
            // Natural update: fired → loadTarget will run via the perform queue; cancel our fallback.
            PENDING_LOADTARGET.store(0, O);
            return false;
        }
        if sel == "showWithTarget:" {
            let tgt = env.cpu.regs()[2] as i32;
            // Latch the village transition (target 4) so the drawScene tick can drive loadTarget if the
            // LoadingLayer's natural update: never re-fires (see PENDING_LOADTARGET).
            if tgt == 4 {
                PENDING_LOADTARGET.store(env.cpu.regs()[0], O);
                PENDING_LOADTARGET_FRAMES.store(0, O);
            }
            return false;
        }
        // The 1s HUD tick (fired by performSelector:afterDelay: in the run-loop perform phase, NOT
        // the drawScene frame stack). Refresh the overlay, then reschedule the next tick. GameManager
        // doesn't implement moleHudTick — we intercept it before the real (no-op) dispatch.
        if sel == "moleHudTick" {
            update_debug_hud(env, LOGIN_MIMI.load(O));
            schedule_hud_tick(env);
            return true;
        }
        // 在线自动登录:启动若干帧后自动 arm(无需点 Play;离线/未设 MOLE_MIMI 永不到这)。
        // 然后在同一安全帧边界(drawScene/mainLoop)一次性 fire 合成登录,绝不内联派发。
        if sel == "drawScene" || sel == "mainLoop" {
            // ★ Save self/sel. Everything below (fire_online_login, the loadTarget drive, the 8×
            // drive_streams drain) does host msg_sends that clobber r0-r3. We return false so the REAL
            // -[CCDirectorIOS drawScene] runs next, and touchHLE dispatches it with the POST-hook
            // registers — a clobbered r0 = wrong director self → it reads nextScene_ off the wrong
            // object (nil) and never calls setNextScene → scene transitions silently stop after our flow
            // engages (exactly the symptom: nextScene_=InGameScene set in memory but never applied). So
            // restore r0/r1 before falling through. (drawScene/mainLoop take no further args.)
            let saved_r0 = env.cpu.regs()[0];
            let saved_r1 = env.cpu.regs()[1];
            // 账号菜单模式也保留自动合成登录(进村),玩家在游戏里点"切换账号"时 G3 放行真 passport 弹菜单
            //(主菜单的摩尔标志是 placeholder 没登录入口,停标题反而点不动;走熟悉的进村→切换账号流程)。
            if !LOGIN_ARMED.load(O) && !LOGIN_FIRED.load(O) {
                let n = LOGIN_BOOT_FRAMES.fetch_add(1, O);
                // 账号菜单模式下(没有启动器指定的号)不在开机时自动登录:停在标题画面,玩家点「进入游戏」用记住的号登录,
                // 点「切换账号」换号(见 onButtonPlaySelected: 钩子)。
                let auto_boot = !account_menu_mode() || std::env::var_os("MOLE_MIMI").is_some();
                if n >= 180 && mimi != 0 && auto_boot && !LOGIN_ARMED.load(O) {
                    arm_online_login(mimi);
                    log!("[MOLECHEAT] 在线:启动后自动登录 米米号={}(开启 MapSync 持久化补丁)", mimi);
                }
            }
            // Once armed, drive the native passport login: phase 1 (cold connect) then phase 2
            // (send login at state 4). fire_online_login latches both via LOGIN_FIRED/LOGIN_PKT_SENT.
            if LOGIN_ARMED.load(O) && !LOGIN_PKT_SENT.load(O) {
                fire_online_login(env);
            }
            // Village-render fallback (see PENDING_LOADTARGET): showWithTarget:4 latched a LoadingLayer,
            // but in touchHLE its update: doesn't re-fire so loadTarget(case 4) never builds the village.
            // After a short grace (so a natural update: can cancel us), drive loadTarget ourselves.
            {
                let pend = PENDING_LOADTARGET.load(O);
                if pend != 0 && PENDING_LOADTARGET_FRAMES.fetch_add(1, O) >= 6 {
                    PENDING_LOADTARGET.store(0, O);
                    let ll: id = Ptr::from_bits(pend);
                    let lt = env
                        .objc
                        .register_host_selector("loadTarget".to_string(), &mut env.mem);
                    // Queue loadTarget on the main run loop EXACTLY as -[LoadingLayer update:] would
                    // (performSelectorOnMainThread:), so the replaceScene: it triggers is applied by the
                    // director in its normal scene-switch phase rather than inline in this drawScene.
                    let psomt = env.objc.register_host_selector(
                        "performSelectorOnMainThread:withObject:waitUntilDone:".to_string(),
                        &mut env.mem,
                    );
                    let _: () = msg_send(env, (ll, psomt, lt, nil, false));
                    log!("[MOLECHEAT] 在线:★原生 update: 未复活→手动 performSelectorOnMainThread:loadTarget(渲染村庄 case4)");
                }
            }
            // FLAKY FIX (aggressive stream drain) — RE-confirmed root cause: -[AsyncSocket
            // doBytesAvailable] completes only ONE queued read per HasBytes, and a packet is read in
            // stages (a 24B header read, THEN a body read; each reply is 2+ reads). The game's
            // CADisplayLink frame loop doesn't pump the run-loop's CFStream callbacks reliably, so a
            // single pump/frame routinely leaves the login reply header-read-but-body-pending → state
            // stuck at 4 → sendPacket re-login spam → watchdog drop (the intermittent never-reaches-7).
            // Fix: while online, drain the socket SEVERAL times every frame. drive_streams peeks+reads
            // and runs the same stream callbacks the run loop would (cheap no-op when nothing buffered),
            // so header+body+the whole 1234/1052/1001 sequence + ongoing traffic all drain promptly.
            // Continuous (not state-gated, no msg_send) — drive_streams is host-side, never re-enters a
            // scene swap (the village transition is deferred to the next frame via showWithTarget:).
            if LOGIN_FIRED.load(O) || account_menu_mode() {
                for _ in 0..8 {
                    crate::frameworks::core_foundation::cf_stream::drive_streams(env);
                }
            }
            // 账号菜单模式:每帧把后台 HTTP 拿到的 passport 响应回灌原版(在 saved_r0/r1 恢复区内,msg_send 安全)。
            if account_menu_mode() {
                drive_passport(env);
            }
            // Debug HUD: do NOT refresh it from this drawScene frame stack (that starved the
            // run-loop during the connect window and killed the Open event). Instead, ONCE the
            // connection reached state 7, kick off a 1s self-rescheduling tick (performSelector:
            // afterDelay:) that refreshes the HUD entirely in the run-loop perform phase. Gated on
            // STATE_IS_7 so nothing fires during state 4/6 (the疯狂发包 connect window).
            // [扫描修 2026-09-15] F10-8 HUD 出厂关:以前这里 unwrap_or(true) 默认开;改读 hud_enabled()(MOLE_HUD 非 "0" 才开,只解析一次)。
            if LOGIN_FIRED.load(O)
                && STATE_IS_7.load(O)
                && !HUD_TIMER_SET.load(O)
                && hud_enabled()
            {
                HUD_TIMER_SET.store(true, O);
                schedule_hud_tick(env);
            }
            // 曾在此直接调 getLocalUserAndMapInfo 并强写 byte_B409B0,因是绕过原版 1234 回包处理的捷径而删除,勿复活。
            // ★ 庄园地图持久化(修法甲):进村稳定后(STATE_IS_7)host 主动把活图整包发上来。主庄园持久化
            // 唯一上行=updateInfoToServer 追加的 gzip map blob(非 1059 增量=黄金岛机制)。原版自发上传被
            // saveMapData: 的 5 道闸卡死(touchHLE 活图状态不满足)→ map 恒 0B。host 先调已验证可用的无参
            // saveMapData 把活图写进 mapdata_,再 updateInfoToServer(内部 encodeLocalMapData 见 mapdata_
            // 非空→编 blob→发)。服务端 Stage A 已就位存 map_blob、1001 回吐。频率 once/~30s 不每帧探测。
            if LOGIN_PKT_SENT.load(O) && STATE_IS_7.load(O) {
                let n = MAP_UPLOAD_FRAMES.fetch_add(1, O);
                if n == 600 || (n > 600 && (n - 600) % 1800 == 0) {
                    let shared = env
                        .objc
                        .register_host_selector("sharedInstance".to_string(), &mut env.mem);
                    let gd_cls = env.objc.get_known_class("GameData", &mut env.mem);
                    let gd: id = msg_send(env, (gd_cls, shared));
                    if gd != nil {
                        // 把活图写进 mapdata_:无参 saveMapData→saveMapData:0。MapSync 补丁已 NOP 掉第4道闸
                        // (m_isLoadMap!=0→bail),前3道(currentGameMode/curSceneId)+第5道(objects≥14)本就过,
                        // 故 saveMapData 把 ObjectManager 活图序列化进 mapdata_(满村 count=42)。
                        let save = env
                            .objc
                            .register_host_selector("saveMapData".to_string(), &mut env.mem);
                        let _: () = msg_send(env, (gd, save));
                        // 发整图上传 1019:updateInfoToServer→encodeLocalMapData→gzipDeflate(已补 deflate 压缩族)
                        // →gzip blob→sendPacket。服务端 Stage A 存 user_info.map_blob,下次登录 1001 回吐→持久化闭环。
                        let nm_cls = env.objc.get_known_class("NetworkManager", &mut env.mem);
                        let nm: id = msg_send(env, (nm_cls, shared));
                        if nm != nil {
                            let upd = env.objc.register_host_selector(
                                "updateInfoToServer".to_string(),
                                &mut env.mem,
                            );
                            let _: () = msg_send(env, (nm, upd));
                        }
                        // [扫描修 2026-09-15] F10-6 每 ~30s 一次的周期上传:首次 log!(证明链路在跑),之后 log_dbg!。
                        log_first_then_dbg!(
                            LOG1_MAP_UPLOAD,
                            "[MOLECHEAT] 在线:庄园地图持久化上传(saveMapData+updateInfoToServer,帧{})",
                            n
                        );
                    }
                }
            }
            // [扫描修 2026-09-15] F11-1 消费「切换账号」锁存(见 onButtonChangeIDSelected: 钩子):在本安全区对主菜单场景发原版
            //   showLoginView。先照原版按钮回调开头补点击音效 [[GameSoundManager sharedManager] playSound:37](0xb5260-0xb5272,
            //   方法类型串 i12@0:4i8)。锁存的指针与最近一次捕获的 MainMenuScene 不一致(期间换了场景)就丢弃,不对旧指针发消息。
            {
                let pend = PENDING_SHOW_LOGIN.swap(0, O);
                if pend != 0 {
                    MENU_REQUESTED.store(true, O);
                    let scene: id = Ptr::from_bits(pend);
                    if MAINMENU_SCENE.load(O) == pend
                        && env
                            .objc
                            .object_has_method_named(&env.mem, scene, "showLoginView")
                    {
                        let gsm_cls = env.objc.get_known_class("GameSoundManager", &mut env.mem);
                        if gsm_cls != nil {
                            let sm_s = island_sel(env, "sharedManager");
                            let gsm: id = msg_send(env, (gsm_cls, sm_s));
                            if gsm != nil {
                                let ps_s = island_sel(env, "playSound:");
                                let _: i32 = msg_send(env, (gsm, ps_s, 37i32));
                            }
                        }
                        let slv_s = island_sel(env, "showLoginView");
                        let _: () = msg_send(env, (scene, slv_s));
                        log!("[MOLECHEAT] 账号菜单模式:已对主菜单发原版 showLoginView(重连 + 弹账号管理菜单)");
                    } else {
                        log!("[MOLECHEAT] 账号菜单模式:「切换账号」锁存的主菜单场景已失效,放弃派发 showLoginView");
                    }
                }
            }
            // [扫描修 2026-09-15] F11-4 消费 112 提示锁存(见 onLoginMainMenuCommandReceived: 钩子)。MessageBox 挂在
            //   [[CCDirector sharedDirector] runningScene] 上(0xca9e6-0xcaa12),且已有父节点时新的 show 直接返回(0xca672);
            //   所以 runningScene 为空(切场景中)或已有 MessageBox 在屏上时留到之后的帧再弹,保证提示真的看得见。
            if AUTH_FAIL_HINT_PENDING.load(O) && !AUTH_FAIL_HINT_SHOWN.load(O) {
                let dir_cls = env.objc.get_known_class("CCDirector", &mut env.mem);
                let running: id = if dir_cls != nil {
                    let sd_s = island_sel(env, "sharedDirector");
                    let dir: id = msg_send(env, (dir_cls, sd_s));
                    if dir != nil {
                        let rs_s = island_sel(env, "runningScene");
                        msg_send(env, (dir, rs_s))
                    } else {
                        nil
                    }
                } else {
                    nil
                };
                let mb_cls = env.objc.get_known_class("MessageBox", &mut env.mem);
                let mb_busy = if mb_cls != nil {
                    let sh_s = island_sel(env, "sharedInstance");
                    let mb: id = msg_send(env, (mb_cls, sh_s));
                    if mb != nil {
                        let parent_s = island_sel(env, "parent");
                        let parent: id = msg_send(env, (mb, parent_s));
                        parent != nil
                    } else {
                        false
                    }
                } else {
                    false
                };
                if running != nil && !mb_busy {
                    AUTH_FAIL_HINT_PENDING.store(false, O);
                    AUTH_FAIL_HINT_SHOWN.store(true, O);
                    let msg = crate::frameworks::foundation::ns_string::get_static_str(
                        env,
                        "登录失败:服务器提示米米号或密码不正确(错误码 112)。请检查启动器里配置的米米号(MOLE_MIMI)和密码(MOLE_PASSWORD),改好后重新启动游戏。",
                    );
                    if show_game_message_box(env, msg, 6, nil, SEL::null()) {
                        log!("[MOLECHEAT] 在线:已弹「账号校验失败(112),请检查启动器账号配置」提示(本进程只弹一次)");
                    }
                }
            }
            // ★ Restore self/sel so the real drawScene/mainLoop runs on the correct director and its
            // `if(nextScene_) setNextScene` applies pending scene transitions (the village switch).
            env.cpu.regs_mut()[0] = saved_r0;
            env.cpu.regs_mut()[1] = saved_r1;
        }
    }

    // ===== 离线黄金岛(NewScene 可建筑岛,scene id 10)进岛打通 =====
    // 全部 hook 仅在 ENABLE_NEWSCENE_ISLAND 开时生效;网络门强制仅在进岛窗口内,
    // 不污染主村离线行为(铁律:别动已修好的东西)。从 host 嵌套调 guest 的操作只在
    // 运行时就绪后发生(drawScene / 进岛序列),避开启动早期 yielder=None 的坑。
    // [2026-09-25 第五轮遗留 FLUSH] 旧即时落盘选择子:宿主不再排它,改由运行循环 island_flush_now_poll 受理(开关关闭/在线模式的
    //   兜底也搬到那里)。GameManager 不实现该选择子,万一有残留排队或手动发送,不论开关一律吞掉:不落盘、不动标志
    //   (PENDING 仍由 poll 处理)。粗筛 SELS 里的同名裸 sel 保留,本臂才可达。
    if sel == "moleIslandFlushNow" {
        return true;
    }
    // ★[审查修 2026-09-11] 节拍兜底:处理臂在 ENABLE_NEWSCENE_ISLAND 块内,开关关着时排队的那一拍会被跳过、当 no-op 丢掉,
    //   闩锁卡在 true。这里吞掉并清闩锁(开关关着时不碰岛档,所以不落盘)。GameManager 不实现该选择子,必须 return true。
    if sel == "moleIslandTick" && !ENABLE_NEWSCENE_ISLAND.load(O) {
        ISLAND_TICK_RUNNING.store(false, O);
        return true;
    }

    // [2026-09-24 第四轮 K11 I2-01] 贝壳树离线应答(自用选择子,NetworkManager 不实现)同理:开关关着(含在线模式强制关)时
    //   排队到达的那一拍也必须吞掉,否则落到真派发 = 未实现的选择子。开关开着时由岛块里的同名臂处理。
    if sel == "moleIslandShellTreeInfo" && !ENABLE_NEWSCENE_ISLAND.load(O) {
        return true;
    }

    // [2026-09-25 第五轮遗留 C] 时间旅行拦岛的延迟提示(enterNewIslands 臂用 performSelector:withObject:afterDelay: 排进来;
    //   运行循环 perform 相位,栈上没有游戏方法体,不在帧栈上,可以发消息)。放在总闸块外:不管开关怎样,排进来的这一拍都要
    //   接住并清排队标志。GameManager 不实现该选择子,必须 return true,否则落到真派发 = 未实现的选择子。
    if sel == "moleIslandTimeTravelNotice" {
        island_show_tt_notice(env);
        return true;
    }

    // ★[审计修 2026-09-11·取证纠错] 离线时钟:拦 -[NewSceneTimer getCurrentServerTime](0x22f60c)直接返回宿主真实时间,
    //   且**必须是 CFAbsoluteTime(2001 纪元)而非 unix 秒**:原版 -[NetworkManager parseServerTime:pos:len:] 收到 1065 的
    //   u32 unix 秒后先减 kCFAbsoluteTimeIntervalSince1970(978307200)再存(0x226fea vsub.f64)。离线从没人调
    //   resetTimerWithLatestServerTime: → 基准恒 0 → 岛上计时(餐厅升级/公寓训练/出海/商店/打工任务)跨会话全错,
    //   主村 DailySignLayer 算出 2001-01-01、WaterTower isServerTimeCorrect(>394264064)恒假水塔不产水、RewardBox 冷却错乱。
    //   拦 getter 而不调原版 reset:reset 会取消再重新调度 timeCounterAdded(touchHLE 有"取消后重调度不复活"的前科),
    //   且后台/掉帧时计数器不走;三个 ivar 除 NewSceneTimer 自身外无人直读(xref 实证)。返回类型 L,88 个调用点均按无符号用。
    //   原 getter 在 isConnected(岛上被强制为真)时每次调用都发 1065,拦下后顺带消除。仅离线;在线走私服 1065 原版路径。
    // [2026-09-24 第四轮 K4 I4-05] 取值来源 now_cf_secs 已改成单调实现(原版计数器只增不减,见 now_cf_secs 注释),
    //   宿主系统时间回拨时岛上「现在」不再倒退。本臂仍是写 r0 后 return true,不发宿主消息、不碰其它寄存器。
    if class == "NewSceneTimer" && sel == "getCurrentServerTime" && !env.options.network_access {
        env.cpu.regs_mut()[0] = now_cf_secs().max(0.0) as u32;
        return true;
    }

    if ENABLE_NEWSCENE_ISLAND.load(O) {
        // 每帧:递减进岛网络门窗口。(SUCC 回调不再在这里同步 fire——那会在 CADisplayLink
        // 帧定时器栈内同步 startNewSceneFrom→replaceScene→改 CCScheduler,触发 cocos2d
        // 重入 UB=整屏卡死。改由 gate#1 用 performSelector:afterDelay:0 异步排到 run loop
        // 的 perform 相位,在 director 退出 draw 的安全帧边界换场。)
        if sel == "drawScene" || sel == "mainLoop" {
            watchdog_frame(); // 推进看门狗帧计数(出帧=游戏还活着,没卡死)
            let w = ISLAND_ENTER_WINDOW.load(O);
            if w > 0 {
                ISLAND_ENTER_WINDOW.store(w - 1, O);
            }
            // ★绝不在此(CADisplayLink 帧定时器栈)做任何 msg_send / 同步 guest 调用——那正是
            // 进岛卡死(cocos2d scheduler 重入活锁)的病根。会话标志全部事件驱动(enterLoading/loadNewScene/
            // startNewSceneFrom 臂),这里只做【只读内存】的过渡完成判定:SceneMannager+12 = curSceneId_。
            if sel == "drawScene" {
                let mgr = ISLAND_SCENE_MGR.load(O);
                if ISLAND_EXITING.load(O) {
                    let left = ISLAND_EXIT_FRAMES.fetch_sub(1, O);
                    let cur: i32 = if mgr != 0 {
                        let slot: ConstPtr<i32> = Ptr::from_bits(mgr + 12);
                        env.mem.read(slot)
                    } else {
                        -1
                    };
                    if cur == 1 {
                        ISLAND_EXITING.store(false, O);
                        log!("[MOLECHEAT] island: 离岛完成(curSceneId=1)");
                    } else if cur == 10 {
                        ISLAND_EXITING.store(false, O);
                        log!("[MOLECHEAT] island: 离岛过渡异常:curSceneId 仍为 10 → 清离岛标志");
                    } else if left <= 0 {
                        ISLAND_EXITING.store(false, O);
                        log!("[MOLECHEAT] island: 离岛过渡超时(curSceneId={})→ 清离岛标志", cur);
                    }
                }
                if ISLAND_LOADING.load(O) && mgr != 0 {
                    let slot: ConstPtr<i32> = Ptr::from_bits(mgr + 12);
                    let cur: i32 = env.mem.read(slot);
                    if cur == 1 {
                        ISLAND_LOADING.store(false, O);
                        log!("[MOLECHEAT] island: 进岛加载未完成就回到主村(curSceneId=1)→ 清加载标志");
                    }
                }
            }
        }

        // 问题2-B:岛上断网弹框(HolidayVillageLayer)会被 touchHLE 自动按 index0=「返回庄园」
        // → didDismissWithButtonIndex:→returnToMainVillage 踢回村。直接吞掉这三个弹框方法,
        // 彻底消灭"踢"这个动作(不弹框→不自动dismiss→不回村)。配合 2-A 的网络门续期双保险。
        if class == "HolidayVillageLayer"
            && matches!(
                sel,
                "showNoNetConnectErrorMessage"
                    | "showNetConnectErrorMessageWithRetryButton"
                    | "showMultiLoginErrorMessageInNewScene"
            )
        {
            return true; // 吞掉弹框
        }

        // ★岛上点击建筑崩溃(null-page @0x1)根因 + 修复:
        // RestaurantView showWithTarget:(id)target selector:(SEL) 的真方法开头会
        // `[target isKindOfClass:某类]`。它前面虽有 `if(target==nil)return`,但岛上下文里
        // target 实测 = 0x1(不是 nil,绕过空检查),于是 [0x1 isKindOfClass:] 读 isa@0x1 → 崩。
        // (符号化实证:LR=0x2497eb=RestaurantView showWithTarget:selector: imp 0x249769,
        //  R1=0x88aca7="isKindOfClass:",R5=R0=0x1=target。)
        // 而最初的 issue-4 修复(在此顶 gameMode=1)经 workflow 实证=本崩的根因:顶 gameMode 会
        // 提前打开 HolidayVillageLayer.processTouch 触摸派发循环、命中未初始化哨兵槽 0x1。故 gameMode
        // 待机化已移到 HolidayVillageLayer.onEnter 延后顶(见下 onEnter hook);这里只保留硬兜底:
        // target 非零却不像指针(<0x1000)就吞掉整条 showWithTarget:(任意类,防别的建筑面板同样的崩),
        // 作为 0x1 的最后一道防线。寄存器:self=r0, _cmd=r1, target=r2, selector=r3。
        // [2026-09-16] F1-01 nil 不再算无效。岛 HUD 是 NewSceneUserInfoLayer(继承 UserInfoLayer 的按钮回调),点成就/兑换中心/
        //   VIP 功能发的是 [XxxLayer showWithTarget:nil selector:nil](-[UserInfoLayer onButtonAchieveSelected:]@0x59c90 在
        //   0x59e40 movs r2,#0;兑换中心 0x59f3e、VIP 功能 0x5a28a 同样传 nil)。原版各 show 方法都容忍 nil:AchieveSystemLayer@0x310044、
        //   VIPFunctionsLayer@0x37b83c、VIPLayer@0x37ef18、ExchangeCenterLayer@0x376d60;RestaurantView@0x249768 自己在
        //   0x2497ae 起判 nil 就 return。旧判据 `target < 0x1000` 连 0 一起吞 → 这些面板在岛上点了没反应。
        //   只改判据,仍对任意类生效、不按类名收窄(别的岛建筑面板是否会收到 0x1 没核实,收窄会让它们失去这道防线)。
        if ON_ISLAND.load(O) && sel == "showWithTarget:selector:" {
            let target = env.cpu.regs()[2];
            if target != 0 && target < 0x1000 {
                log_first_then_dbg!(
                    LOG1_ISLAND_BAD_TARGET,
                    "[MOLECHEAT] island: {} showWithTarget: 无效 target={:#x},吞掉防崩",
                    class,
                    target
                );
                return true; // 吞掉:不跑真方法 → 不会 [0x1 isKindOfClass:] → 不崩
            }
            // target 为 nil 或有效指针:放行真方法(nil 由原版自己处理;gameMode 门已由 LR 收窄 hook 放行,布兰的家正常弹面板)。
        }

        // ★[2026-09-24 第四轮 K8 N-D2-1] 进岛加载窗口里的打工归还不再虚增工人。
        //   原版时序:-[NewGameManager loadMapFromData:forNPC:] 在 0x245e0e 把 ActorManager.m_isLoadMap 置 1,随后 loadMapObjects
        //   重扣加载期占用(商铺售卖中 0x31d4fc hearWithTarget:…loadData:1、出海船 blx@0x360e64 changeAvailableMolerForTask:(-onBoard)),
        //   再进 endLoadMap@0x243a08:0x243a78 createNpcs(NewSceneQuest init 注册每帧 update:)、0x243ae0 把 createIdleWorkers:
        //   排到 1 秒后、0x243af2 同步 checkActiveStoryQuest。createIdleWorkers:@0x241f74 要到 1 秒后才在 0x241fde 清 m_isLoadMap,
        //   然后 0x24200e 起跑 NewSceneQuest/DailyQuest/CafeQuest 的 minusNeededWorkers(给进行中的打工任务扣人),0x242090 按空闲数
        //   initMoleActors:。而已完成未领奖的岛任务(curQuestResult=哨兵,随 island_userinfo.dat 落盘)经 checkLastTimeState 再 finish、
        //   离岛期间到期的打工任务经 update:@0x329efc 判到期 finish,都早于这一步;finish 在 blx@0x32a22c(-[NewSceneQuest finish])
        //   调 [ActorManager changeAvailableMolerForTask:+n],岛日常同构在 blx@0x3414f6(-[DailyQuest finishCurrentQuest])。
        //   该方法岛上分支只在 0x9daa0「idle>=total」时跳过,否则 0x9dba6 changeAvailableWorkers:(+n)、0x9dbb0 起 addMoleForTask:n
        //   (blx 在 0x9dbd4,与 n<0 的 releaseMoleForTask: 共用)直接生成 n 只摩尔(不看 m_isLoadMap)。宿主 load_island_userinfo
        //   让空闲数从总数起算(占用由加载期自行重扣),这 n 个人本会话从没扣过 → 空闲数 = 总数−k+n(k = 加载期已重扣的占用),
        //   地图还多刷 n 只摩尔。
        //   做法(移植者自拟的离线等价,让结果回到原版联网时服务器下发的净值):m_isLoadMap 仍为 1 = createIdleWorkers: 还没跑 =
        //   本会话尚未给任何打工任务扣过人,此时来自这两个返回址的 +n 一律是虚增,吞掉;之后 minusNeededWorkers 见已完成
        //   (NewSceneQuest 0x32aea2 哨兵 / DailyQuest 0x341c90 result==-1)跳过,空闲数 = 总数−k。窗口外(已清 0)照原版放行;
        //   k=0 时原版护栏本就挡掉,吞不吞一样;窗口内玩家用贝壳秒完成往次会话接的任务走同一个 blx,吞掉同样正确
        //   (本会话 1 秒内先接取 blx@0x3291d8 扣人再秒完成才会误吞,手动操作做不到,不另设判据)。
        //   不改成在 load_island_userinfo 里预扣 n:k=0 时护栏会因此放行,addMoleForTask + initMoleActors:(总数) 反而多刷。
        //   LR = blx 地址 + 4 且带 Thumb 位:0x32a22c → 0x32a231、0x3414f6 → 0x3414fb。签名 v12@0:4i8(返回 void,两处调用点
        //   返回后都不读 r0);本臂只读内存、不发消息、不动寄存器。m_isLoadMap 偏移从 _OBJC_IVAR 槽 0xb03e54 现读(实值 +260,BOOL,
        //   getter 0x9fb40 / setter 0x9fb50 读同一槽),槽值异常就放行。ActorManager 不在 CLASSES,粗筛走 intercept_wants 的 [K8] 槽位。
        if ON_ISLAND.load(O)
            && !env.options.network_access
            && class == "ActorManager"
            && sel == "changeAvailableMolerForTask:"
            && (env.cpu.regs()[2] as i32) > 0
        {
            let lr = env.cpu.regs()[14];
            if lr == 0x32a231 || lr == 0x3414fb {
                let off: u32 = env.mem.read(ConstPtr::<u32>::from_bits(0xb03e54));
                let self_bits = env.cpu.regs()[0];
                if off != 0 && off < 0x1000 && self_bits != 0 {
                    let loading: u8 = env.mem.read(ConstPtr::<u8>::from_bits(self_bits + off));
                    if loading != 0 {
                        log!(
                            "[MOLECHEAT] island: 进岛加载窗口内吞掉打工归还 +{}(LR={:#x},{};m_isLoadMap=1,createIdleWorkers: 尚未扣人)",
                            env.cpu.regs()[2] as i32,
                            lr,
                            if lr == 0x32a231 {
                                "岛任务 NewSceneQuest finish"
                            } else {
                                "岛日常 DailyQuest finishCurrentQuest"
                            }
                        );
                        return true;
                    }
                }
            }
        }

        // ★Bug B 续(公寓雇用按了没真出摩尔):点雇用 NewSceneApartment 走 setCurrentProduceMoleNums:(old+1)
        // 设"在产数";真摩尔靠 createInterupdate 每秒计时器等满 build_time(~3600s)才 addWorker:→
        // initMoleActors: 出来,而计时器由 onInfoViewClosed 才 schedule(布兰的家面板 LR 硬开,关闭可能
        // 不走该回调)→ 永不出。改:hook 此 setter,雇用(new>old)时【立即】对 userInfoDataInNewScene
        // addWorker:(new-old)(实测 types v12@0:4i8=收 int,内含 initMoleActors: 出可见摩尔,无发包),
        // 再把在产数压回 old(改 r2 放行真 setter)避免每秒计时器到点二次 addWorker。
        if ON_ISLAND.load(O) && class == "NewSceneApartment" && sel == "setCurrentProduceMoleNums:" {
            // ★寄存器护栏(2026-09-06 审计发现):本臂 return false 放行真 setter,而 guest IMP 是直接
            // 沿用当前 r0(self)/r1(_cmd)/r2(参数) 取值的(abi.rs call_without_pushing_stack_frame 不重写
            // 它们)。下面每次 host 侧 msg_send 都会 clobber r0-r3(被调方留下的返回值),若只改回 r2 就
            // 放行,真 setter 会拿着**上一次 msg_send 的返回值**当 self 写 ivar = 写野指针。这里先整体
            // 快照 r0-r3,分派完再原样恢复,最后才按需改 r2。
            let saved_regs = [
                env.cpu.regs()[0],
                env.cpu.regs()[1],
                env.cpu.regs()[2],
                env.cpu.regs()[3],
            ];
            let self_id: id = Ptr::from_bits(env.cpu.regs()[0]);
            let new_v = env.cpu.regs()[2] as i32;
            let get_s = env
                .objc
                .register_host_selector("currentProduceMoleNums".to_string(), &mut env.mem);
            let old_v: i32 = msg_send(env, (self_id, get_s));
            if new_v > old_v {
                let nsd_cls = env.objc.get_known_class("NewSceneData", &mut env.mem);
                let shared = env
                    .objc
                    .register_host_selector("sharedInstance".to_string(), &mut env.mem);
                let nsd: id = msg_send(env, (nsd_cls, shared));
                if nsd != nil {
                    let uid_s = env.objc.register_host_selector(
                        "userInfoDataInNewScene".to_string(),
                        &mut env.mem,
                    );
                    let uid: id = msg_send(env, (nsd, uid_s));
                    if uid != nil {
                        let add_s = env
                            .objc
                            .register_host_selector("addWorker:".to_string(), &mut env.mem);
                        let _: () = msg_send(env, (uid, add_s, new_v - old_v));
                        log!(
                            "[MOLECHEAT] island: 公寓雇用 +{} 摩尔(即时本地出)",
                            new_v - old_v
                        );
                    }
                }
                // 先恢复被上面若干次 msg_send 打乱的 r0-r3,再压回在产数,放行真 setter 写 old。
                env.cpu.regs_mut()[0..4].copy_from_slice(&saved_regs);
                env.cpu.regs_mut()[2] = old_v as u32;
                return false;
            }
            // 未命中"雇用(new>old)"分支(tick/道具走的减法路径)同样要恢复:上面已做过两次 msg_send。
            env.cpu.regs_mut()[0..4].copy_from_slice(&saved_regs);
        }

        // ════ [2026-09-24 第四轮 K11 I2-01 / I3-3] 超级贝壳树(32015)离线复活 ════
        // 放在网络门 match 之前、公寓雇用臂之后的独立块(不贴着 showWithTarget:selector: 防崩块,那里是 K8 的插入点);
        // 四个选择子与前后任何臂都不重名,顺序无关。只在岛上且离线时生效(在线模式下整个 ENABLE 块已被关掉,
        // 这里再判一次 network_access 作双保险)。
        // 自用选择子:getSuperShellTreeInfo: 臂排到运行循环的离线应答,无条件接住(NetworkManager 不实现它);
        //   不在岛上/在线时到达就只吞掉。粗筛见 intercept_wants 的 K11 槽位(不绑类的裸 sel)。
        if sel == "moleIslandShellTreeInfo" {
            if ON_ISLAND.load(O) && !env.options.network_access {
                island_shelltree_answer(env);
            }
            return true;
        }
        if ON_ISLAND.load(O) && !env.options.network_access {
            match (class, sel) {
                // ① 收获门:-[GameData canHarvestSuperShellTree](getter 0x8b914,c8@0:4,纯 ivar 读)。原版唯一写入者是
                //   圣诞奖励回包 parseChristmasRewardFlagFromServer:pos:len:@0x1c074a,GameData init@0x6c18c 写 0,离线恒 NO →
                //   processTouched@0x36acee 只 unselect、updateView@0x36b242 不挂收获图标。等价「服务器已下发可收获」返回 1。
                //   本臂之前没有任何宿主消息,直接写 r0 早返回。另一个读点 -[NewGameManager generateSuperShellTreeReward:]
                //   只在串门 gameMode 6 的浇水链上,离线不可达;不改成进岛时 setCanHarvestSuperShellTree:YES,GameData
                //   在岛会话里若被重建会丢。
                ("GameData", "canHarvestSuperShellTree") => {
                    env.cpu.regs_mut()[0] = 1;
                    return true;
                }
                // ② 1085 请求:-[NetworkManager getSuperShellTreeInfo:](imp 0x1cb6e8,v12@0:4L8,发 0x437),调用点
                //   -[SuperShellTree initWithMapData:type:] 0x36a846(读档建树)与 showInfoView 0x36aef6(点树,之前 0x36aea6
                //   已 showLoadingLayer)。离线包被吞、没有回包 → 面板不弹、转圈不收、成长值/倒计时永远是 0。
                //   吞掉 void 方法,把离线应答 moleIslandShellTreeInfo 排到运行循环(与原版回包同样异步到达),
                //   由 island_shelltree_answer 复刻 1085 的解析与分发。只发一条宿主消息且 return true,不需要恢复寄存器。
                ("NetworkManager", "getSuperShellTreeInfo:") => {
                    let nm: id = Ptr::from_bits(env.cpu.regs()[0]);
                    let s_info = island_sel(env, "moleIslandShellTreeInfo");
                    let pf = island_sel(env, "performSelector:withObject:afterDelay:");
                    let _: () = msg_send(env, (nm, pf, s_info, nil, 0.0f64));
                    env.cpu.regs_mut()[0] = 0;
                    return true;
                }
                // ③ 收获/删除时的重置:-[NetworkManager resetSuperShellTreeInfo](imp 0x1cb730,v8@0:4,发 0x438)。调用点
                //   -[SuperShellTreeView onButtonGainSelected:] 0x36a014、-[SuperShellTree onHarverstIconClicked] 0x36b5a2、
                //   onChooseDelete 0x36b688。前两处紧接着把活树 beginCountDownTime 置 0、setHarvestTimes:+1(首次写 purchaseTime
                //   并经 setModObjectToServer: 回写布局)、outputVipGold 出贝壳,这些都照原版跑。这里等价「服务器已清零」:
                //   离线状态清成 (0,0),下次查询(再点树/下次进岛)自动开始新一轮 36 小时(updateView 0x36b0fa+0x36b0fe=129600 秒)。
                ("NetworkManager", "resetSuperShellTreeInfo") => {
                    SHELLTREE_BC.store(0, O);
                    SHELLTREE_GV.store(0, O);
                    island_mark_dirty();
                    log!("[MOLECHEAT] island: 贝壳树重置(收获/删除,等价 0x438 已被服务器受理)→ 离线倒计时与成长值清零,下次查询开始新一轮");
                    return true;
                }
                _ => {}
            }
        }

        // ★解 state1 等服务器回包的活锁(进岛加载卡死的根因):LoadingHoliday.updateLoading
        // 的唯一停点 state1(curStep_=2)置 updatePause_=1 后发 getAllObjects 等服务器回包;
        // 离线无回包→updatePause_ 永为1→每帧入口直接 return→curStep_ 永卡 2 = 活锁。每帧在
        // 真方法执行前,若 curStep_(self+0x10,int)>=2 就强清 updatePause_(self+0xC,char)=0,
        // 让状态机靠 curStep_ 自增走完(state2 的 mapData 已注入,其余态本地无门)。放行真方法。
        // ★[审计修 2026-09-11] 去掉 ISLAND_ENTER_WINDOW>0 前置:窗口按【帧】倒计时(1200 帧),进岛加载一慢(首次解图集/
        //   慢机器/掉帧)就先耗尽 → updatePause_ 不再被强清 → 永久卡在加载画面,且看门狗同谓词一起哑掉、不留痕迹。
        //   LoadingHoliday 只在 nextSceneId==10(进黄金岛)时才会被创建,仅按类名门控零回归。
        // [2026-09-24 第四轮 K7 I1-02] 改为只在进岛加载期(ISLAND_LOADING)、且只对 LoadingManager 当前持有的加载器强清。
        //   原版中止(弹框 CANCEL)后被中止的 LoadingHoliday 并没有真正卸下调度(unschedule 传错了选择子,见 island_loader_is_current),
        //   原版靠 updatePause_=1 把它永久冻住;以前这里只按类名强清,中止后它会被解冻,接着跑 index3 的 freeCommonResources
        //   (0x252ebe,拆主村 NPC/公共资源)一路跑到 endLoading,把玩家留在的主村拆掉。中止臂(setIsChangeSceneButtonSelected:0)
        //   清了 ISLAND_LOADING,这里就不再碰它;中止后再进岛时新旧两个加载器并存,只清新的。正常进岛 LoadingHoliday 只在
        //   enterLoading:10 之后分配(0x238264 cmp r3,#0xa),到 loadNewScene:10 为止 ISLAND_LOADING 恒为真,对正常路径零回归。
        //   仍不给 ISLAND_LOADING 加帧数超时(09-11 回滚过:超时清标志 = 网络门关闭 = 慢机器永久卡加载)。
        if class == "LoadingHoliday" && sel == "updateLoading:" && ISLAND_LOADING.load(O) {
            let self_bits = env.cpu.regs()[0];
            if island_loader_is_current(env, self_bits) {
                let cur_ptr: ConstPtr<i32> = Ptr::from_bits(self_bits + 0x10);
                let cur: i32 = env.mem.read(cur_ptr);
                if cur >= 2 {
                    let pause_ptr: MutPtr<u8> = Ptr::from_bits(self_bits + 0xc);
                    // [2026-09-24 第四轮 K7 I1-04] 本加载器自己弹的系统框在场时不强清,直接放行真方法(它见 updatePause_!=0 就在
                    //   0x252c5a 早退)。原版 showNetConnectErrorMessage@0x2520d0 在 0x25213e 故意置的暂停要等玩家点 CANCEL/RETRY;
                    //   以前不分青红皂白下一拍就冲掉 → 框还挂着、加载已跑完切进岛,点「取消」又去中止一个已结束的加载。离线活锁
                    //   (state1 等回包)照旧每帧解开,别处弹出的框(委托不是本加载器)不拖住它——原版里它们也不暂停 LoadingHoliday。
                    //   判据是宿主 UIAlertView 队列里有没有委托 == self 的框(alert_pending_for_delegate),零消息,不在帧栈上发任何东西。
                    if crate::frameworks::uikit::ui_view::ui_alert_view::alert_pending_for_delegate(
                        env,
                        Ptr::from_bits(self_bits),
                    ) {
                        if (ISLAND_K7_LOGGED.fetch_or(K7_LOG_ALERT_PAUSE, O) & K7_LOG_ALERT_PAUSE) == 0 {
                            log!("[MOLECHEAT] island: LoadingHoliday 自己的系统弹框在场 → 暂不强清 updatePause_(尊重原版弹框暂停,关框后由原版收尾)");
                        }
                    } else {
                        env.mem.write(pause_ptr, 0u8);
                    }
                }
                // [2026-09-24 第四轮 K7 I9-04] 这一拍真方法要跑 state2(跳表 index2,进入时 curStep_==3;tbh 表 0x252c84 第 3 项
                //   0x00dd → 0x252e3e,实抠)判 mapData.count 时,先查一次、为 0 就补注入(见 island_state2_reinject_if_empty)。
                //   只在暂停已解开(真方法这一拍确实会往下跑)时判,本次进岛只判一次。发过宿主消息,放行前整体恢复 r0-r3
                //   (真方法要用 r0=self、r2=dt)。
                if cur == 3 && !ISLAND_REINJECT_TRIED.load(O) {
                    let pause_now: u8 = env.mem.read(ConstPtr::<u8>::from_bits(self_bits + 0xc));
                    if pause_now == 0 {
                        let saved_regs = [
                            env.cpu.regs()[0],
                            env.cpu.regs()[1],
                            env.cpu.regs()[2],
                            env.cpu.regs()[3],
                        ];
                        island_state2_reinject_if_empty(env);
                        env.cpu.regs_mut()[0..4].copy_from_slice(&saved_regs);
                    }
                }
            } else if (ISLAND_K7_LOGGED.fetch_or(K7_LOG_STALE_LOADER, O) & K7_LOG_STALE_LOADER) == 0 {
                log!(
                    "[MOLECHEAT] island: 旧的(已中止的)LoadingHoliday {:#x} 仍挂在调度器上 → 保持原版暂停,不解冻",
                    self_bits
                );
            }
        }

        // [2026-09-24 第四轮 K7 I9-04] 进岛加载期吞掉 LoadingHoliday 自己的三个断网/登录弹框,与上面 HolidayVillageLayer 三框对称。
        //   调用点(selref 实证):showNetConnectErrorMessage 5 处 = updateLoading: 0x252e86(state2 mapData 空)/0x253a66(index0 连接失败)/
        //   0x253a78(index1 连接失败)+ onNewSceneLoadingCommandChangedTo: 0x253fcc + onNewSceneLoadingCommandReceived: 0x254274;
        //   showLoginErrorMessage 0x253fd8/0x25410c、showMultiLoginErrorInNewScene 0x253f76 都在两个 NetworkManager 委托回调里。
        //   离线单机弹「网络连接中断」是误报,且它的收尾 -[LoadingHoliday alertView:didDismissWithButtonIndex:]@0x251de0
        //   index1(RETRY)会去 isReachable/isConnected/reconnectUsingNewHD(0x251f02)、index0 走中止分支。吞掉后加载按原步骤继续
        //   (网络门在加载期把 isConnected/state 强制在线;index0/1 在 show 前已置的暂停由上面的臂下一拍解开),state2 的空 mapData
        //   由上面的补注入兜底。吞之前必留痕(island_loading_alert_swallow_log,用 log! 打 mapData.count / island_map.dat / 保护位 /
        //   ISLAND_INJECTED),坏档或注入失败不会再被「网络连接中断」掩盖。方法签名 v8@0:4(无参 void),r0 置 0 后 return true。
        //   LoadingHoliday 已在 intercept_wants 的 CLASSES 里。
        //   连带后果(有意):离线进岛加载期这三框不再出现,原版 CANCEL 中止分支与 RETRY 分支也就不会再被触发;下面的
        //   setIsChangeSceneButtonSelected:0 中止臂、上面 updateLoading: 臂的 alert_pending_for_delegate 判据与「只清当前加载器」判定,
        //   从此只作防御兜底(别的代码弹出的系统框、ISLAND_LOADING 为假时才到的迟到回调)。测它们要临时去掉本臂。
        if class == "LoadingHoliday"
            && matches!(
                sel,
                "showNetConnectErrorMessage" | "showLoginErrorMessage" | "showMultiLoginErrorInNewScene"
            )
            && ISLAND_LOADING.load(O)
        {
            island_loading_alert_swallow_log(env, sel);
            env.cpu.regs_mut()[0] = 0;
            return true;
        }

        // [2026-09-24 第四轮 K7 I1-05] 原版 LoadingHoliday 跳表 index3(0x252eb0,进入时 curStep_==4)在 [SceneMannager lastSceneId]==1
        //   (0x252f36,进岛 from 恒为 1,故每次都跑)时于 0x252f84 执行 [[NewGameManager sharedManager] setGameMode:[[GameManager
        //   sharedManager] gameMode]],把主村 gameMode 原样拷进岛,覆盖 state1 注入时 build_default_island_mapdata 写的 seed=1。
        //   原版 -[VillageLayer enterNewIslands] 的前置门(0x375ee-0x37618)放行 gameMode ∈ {1,6,0},以 6 或 0 进岛时岛上
        //   NewGameManager.gameMode 就成了 6/0,-[HolidayVillageLayer processTouch:withType:] 0x23d7e4 的 gameMode==1 门直接 bail
        //   → 整局在岛上点建筑、点地面、点 NPC 全无反应。只夹这一次拷贝:LR==0x252f89(blx@0x252f84 的返回址 0x252f88 带 Thumb 位,
        //   annot 实证;与 0x2497a9/0x32643b 同法推导),r2 不是 1 就改成 1;岛上合法瞬态 2/3/9/11 与主村所有 setGameMode:(另 132 个
        //   调用点)LR 都不符,一律不碰,不会每帧钉死 gameMode。签名 v12@0:4i8,只改 r2,零消息,return false 放行真 setter。
        //   不在 loadNewScene: 臂里补发 setGameMode:(那条臂在 endLoadingScene 调度栈上,真方法入口第一件事用 r2 写 curSceneId_,
        //   加宿主消息要整体快照恢复 r0-r3)。build_default_island_mapdata 里的 seed 保留作兜底(lastSceneId≠1 时 index3 不拷贝)。
        //   NewGameManager 已在 intercept_wants 的 CLASSES 里。
        if class == "NewGameManager" && sel == "setGameMode:" && env.cpu.regs()[14] == 0x252f89 {
            let copied = env.cpu.regs()[2] as i32;
            if copied != 1 {
                env.cpu.regs_mut()[2] = 1;
                log!(
                    "[MOLECHEAT] island: LoadingHoliday case4 拷贝 {} → 夹成 1(岛浏览态,主村 GameManager.gameMode 原样拷进岛会让岛上点击全部失效)",
                    copied
                );
            }
            return false;
        }

        // ★[审计修 2026-09-11] 进岛/在岛标志改为【事件驱动】(纯原子操作 + 读寄存器,无 msg_send):
        //   · ISLAND_LOADING:[LoadingManager enterLoadingWithDelegate:nextSceneId:] 且 r3==10。唯一调用点在 startNewSceneFrom
        //     已过网络门之后(0x24155e),LoadingHoliday 也只在此、仅 nextSceneId==10 时分配;r2=SceneMannager 自身。
        //   · ON_ISLAND:[SceneMannager loadNewScene:] 且 r2==10(唯一调用方 endLoadingScene;真方法入口第一件事写 curSceneId_=r2)。
        //     以前还要求 ISLAND_ENTER_WINDOW>0:加载超过 1200 帧就永远置不上 → 岛上全部 hook 静默失效。
        //   · [2026-09-24 第四轮 K7 I1-02] 加载中止:[SceneMannager setIsChangeSceneButtonSelected:0] 且 ISLAND_LOADING
        //     (原版中止分支 0x252012 的真标记;以前挂在 LoadingHoliday alertView:didDismissWithButtonIndex: r3==0 上,不等价,见该臂)。
        if class == "LoadingManager" && sel == "enterLoadingWithDelegate:nextSceneId:" {
            if env.cpu.regs()[3] == 10 {
                ISLAND_LOADING.store(true, O);
                ISLAND_SCENE_MGR.store(env.cpu.regs()[2], O);
                // [2026-09-24 第四轮 K7 I1-02] r0 = LoadingManager 单例;updateLoading: 臂据它认当前加载器。
                ISLAND_LOADING_MGR.store(env.cpu.regs()[0], O);
                ISLAND_K7_LOGGED.store(0, O);
                // [2026-09-24 第四轮 K7 I9-04] 每次进岛重新开 state2 补注入闸、重置吞框诊断计数。
                ISLAND_REINJECT_TRIED.store(false, O);
                ISLAND_ALERT_SWALLOWED.store(0, O);
                log!("[MOLECHEAT] island: >> enterLoading (加载场景开始,ISLAND_LOADING=true)");
            }
        } else if class == "SceneMannager" && sel == "loadNewScene:" && env.cpu.regs()[2] == 10 {
            ON_ISLAND.store(true, O);
            ISLAND_LOADING.store(false, O);
            ISLAND_EXITING.store(false, O);
            ISLAND_QUEST4_SENT.store(false, O); // [I5-01] 每次进岛重新判一次任务 4
            ISLAND_STORE_PURGE_PENDING.store(true, O); // [2026-12-13] 见 island_purge_village_store
            ISLAND_SCENE_MGR.store(env.cpu.regs()[0], O);
            // ★【已回滚】曾在此 load_island_shop_atlases 补加载 4 个建筑商店图集——实测它把黄金岛渲染搞坏成全绿场地。
            log!("[MOLECHEAT] island: >> loadNewScene (建 GameNewScene),ON_ISLAND=true");
        } else if class == "SceneMannager"
            && sel == "setIsChangeSceneButtonSelected:"
            && (env.cpu.regs()[2] & 0xff) == 0
            && ISLAND_LOADING.load(O)
        {
            // [2026-09-24 第四轮 K7 I1-02] 进岛被中止时的完整善后,改挂在中止的真标记上。
            //   ① 触发点:原来挂在 (LoadingHoliday, alertView:didDismissWithButtonIndex:) 且 r3==0 上,并不等价于中止——原方法
            //     index0 还要先匹配 NEW_SCENE_NETWORK_DISCONNECT / LOGIN_ERROR_IN_NEWSCENE / MULTI_LOGIN_ERROR_IN_NEWSCENE 三条文案
            //     才走善后(0x251f08-0x251fe4),匹配不上落到 0x2520c8 直接返回、加载继续,那时却已把标志清了。
            //     setIsChangeSceneButtonSelected: 全二进制 9 个调用点(selref 实证):GameManager 5 处——onStateChangedTo:(0x21a24/0x21bfa)
            //     与 onCommandReceived:(0x2311c/0x238ce)4 处都在 isDownloadDataForEnterNewScene_(+313)为真的分支里,该位只由
            //     updateGameDateForEnterNewSceneWithTarget:andCallback: 置(0x25d6e),它自己在 0x25d30 另有一处清 0,而整个方法离线被 gate#1
            //     吞掉、从不执行,所以该位从不置位;VillageLayer enterNewIslands(0x37692)与 HolidayVillageLayer gobackMainVillage(0x23d1b8)传 1;
            //     -[NewBaseLoading switchToNewScene](0x241d64)清 0 时已在 performSelector:(exitLoading)→endLoadingScene→loadNewScene:10
            //     之后(该 performSelector 在 0x241d16/0x241d26 以 targetCallback_/selector_ 非空为前提,LoadingManager enterLoading 在
            //     0x2382ea 恒以 setCallBack:self selector:exitLoading 设好),ISLAND_LOADING 已为假;宿主菜单的复位(mole_menu)要求
            //     island_session_active() 为假。所以加载期只有中止分支
            //     (-[LoadingHoliday alertView:didDismissWithButtonIndex:] 0x252012)会走到这里。
            //   ② curSceneId_:中止分支只 setIsChangeSceneButtonSelected:0 / hideLoadingLayer / unscheduleSelector(传错了选择子)/
            //     清两个 NetworkManager 委托,不恢复场景号;唯一的复位函数 -[SceneMannager restoreLastScene]@0x2415d8 零引用。
            //     curSceneId_ 永卡 startNewSceneFrom@0x241520 写的 2 → -[NewStyleStoreItemsView loadObjectsDataByType:]@0x3b9534 按场景号
            //     选数据源(1→GameData、10→NewSceneData、其余 nil)→ 主村建设庄园/食材店全空格,-[WrapperManager currentGameMode] 也路由错,
            //     且不会自愈。照 -[SceneMannager endLoadingScene]@0x241660/0x241664 的语义写 curSceneId_=1、nextSceneId_=0
            //     (进岛 from 恒为 1 = lastSceneId_,等价于 restoreLastScene)。r0 就是 SceneMannager 本体(sharedManager 的返回值),
            //     偏移从 _OBJC_IVAR 槽 0xb05f94/0xb05f98 现读(兼容非脆弱 ivar 修正写回),读不到用 12/16(re.py ivar 实证)。
            //   ③ 会话标志:清 ISLAND_LOADING 与 ISLAND_ENTER_WINDOW。[2026-09-16 I9-03] 的理由照旧:窗口 >0 会让岛网络门在主村继续生效
            //     (isConnected=1/state=6/isReachable=1/吞 sendPacket),island_session_active() 为真还会让离线活动回环停摆约 20 秒。
            //     被中止的加载器从此由 updateLoading: 臂的 ISLAND_LOADING 门与当前加载器判定保持原版暂停。
            //   全程纯内存读写,不发消息、不改寄存器,return false 放行真 setter(它照原版把 isChangeSceneButtonSelected_ 清 0)。
            let sm = env.cpu.regs()[0];
            let off_cur: u32 = env.mem.read(ConstPtr::<u32>::from_bits(0xb05f94));
            let off_cur = if off_cur != 0 && off_cur < 0x100 { off_cur } else { 12 };
            let off_next: u32 = env.mem.read(ConstPtr::<u32>::from_bits(0xb05f98));
            let off_next = if off_next != 0 && off_next < 0x100 { off_next } else { 16 };
            let cur_ptr: MutPtr<i32> = Ptr::from_bits(sm + off_cur);
            let next_ptr: MutPtr<i32> = Ptr::from_bits(sm + off_next);
            let old_cur: i32 = env.mem.read(cur_ptr);
            let old_next: i32 = env.mem.read(next_ptr);
            env.mem.write(cur_ptr, 1i32);
            env.mem.write(next_ptr, 0i32);
            ISLAND_LOADING.store(false, O);
            ISLAND_ENTER_WINDOW.store(0, O);
            log!(
                "[MOLECHEAT] island: 进岛加载被中止(setIsChangeSceneButtonSelected:0)→ curSceneId 复位 1(原 {})、nextSceneId 清 0(原 {}),清加载标志与网络窗口",
                old_cur,
                old_next
            );
            return false;
        } else if class == "SceneMannager" && sel == "loadMainVillageScene" {
            // [2026-09-24 第四轮 K7 N-D5-2] 离岛标志的结束点改成事件驱动。回村整条链在同一次调度器 tick 里同步跑完:
            //   -[NewBaseLoading endLoading]@0x241cce → switchToNewScene → 0x241d34 performSelector:(exitLoading)
            //   → -[LoadingManager exitLoading]@0x23848a endLoadingScene → -[SceneMannager endLoadingScene] 0x241660 写
            //   curSceneId_=1、0x241664 写 nextSceneId_=0 → 0x241668 loadMainVillageScene(全二进制唯一调用点,selref 实证)
            //   → 0x241092/0x241138 startGame → startGame:。而 -[CCDirectorIOS drawScene] 先进前置臂、后 [CCScheduler tick:],
            //   上面 drawScene 臂在这一帧只能读到 cur=2,ISLAND_EXITING 要到下一帧才清 → startGame: 被拦时
            //   island_session_active() 仍为真,mole_activity 的进村补发(1074 日常/1058 公告/1112 烟花/1049 折扣)整段跳过,
            //   回环队列也被清掉:回村后日常任务 NPC 头顶的「!」不再出现、公告星标不重置、春节回村不补放烟花。
            //   在这里(写完 cur=1 之后、startGame: 之前)清掉它。纯原子操作:不发消息、不动寄存器、不 return,放行真方法。
            //   此刻 ON_ISLAND 早已在离岛出口清掉,curSceneId 强制 10 的臂不受影响;drawScene 的 cur==1/10 判定与 3600 帧超时兜底保留。
            //   SceneMannager 不在 intercept_wants 的 CLASSES 里,粗筛靠 [K7] 槽位的受门控 sel(ISLAND_EXITING 为真才放行)。
            if ISLAND_EXITING.swap(false, O) {
                log!("[MOLECHEAT] island: 离岛完成(loadMainVillageScene)→ curSceneId 已写 1,清离岛标志(startGame: 的进村补发照常)");
            }
        }
        // 曾有 gobackMainVillage 前置钩子清离岛标志,因真方法 0x23d19c 读到 isChangeSceneButtonSelected 会早退、抢跑会误判离岛而删除,勿复活
        // (离岛统一走网络门块里 startNewSceneFrom:toScene: 10→1 全局出口)。
        // ★[审计修 2026-09-11] 岛存档节拍(见 start_island_tick)。GameManager 不实现该选择子,必须 return true 吞掉。
        //   在岛上且有脏标记、距上次落盘 ≥1.5s → 落盘;岛会话仍活跃就续排下一拍,否则停。
        if sel == "moleIslandTick" {
            // [审查修] 合并重复节拍链:距上一次【被受理】的节拍 <600ms 的视为重复链,吞掉且不续排(单链间隔≈1s;
            //   两条链任意相位差下总有一个间隔 ≤0.5s,重复链必被收敛)。被吞的这拍不更新时间戳,免得误杀主链。
            let dup = ISLAND_LAST_TICK
                .with(|c| c.get())
                .map_or(false, |t| t.elapsed().as_millis() < 600);
            if dup {
                return true;
            }
            ISLAND_LAST_TICK.with(|c| c.set(Some(Instant::now())));
            // [2026-09-16 黄金岛审查修 I5-01] 岛农场任务链第 4 条的完成信号补发,见 island_resend_quest4_action。
            //   放在这里而不是放在 setCurrentProduceMoleNums: 钩子里:本臂是宿主自排的选择子、return true 吞掉,
            //   栈上没有任何游戏方法体(island_flush 本来就在这里发大量 msg_send),是全文件发消息最安全的点;
            //   而 finish 会对正打开的 ApartmentView 发 detech(卸载面板 + 回调),在 setter 钩子里触发它等于
            //   在 onButtonCallSelected: 方法体中段把 self 拆了,后面还要读 self->itemmoney,窗口危险且可能重入。
            // [2026-12-14] 节拍主体包一层自动释放池。本臂由运行循环 perform 相位直接调,外面没有池:这里调到的游戏方法
            // (任务 4 补发里的查询、curVisibleArea 等)返回的自动释放对象没人回收,在岛上每秒漏 1 个 NSNumber + 1 个 NSString
            // (dev objhist 实测 60 秒 NSNumber+62、NSString+61;半小时挂机对象数只增不减)。其它在这个相位发消息的地方
            // (state1 布局注入、即时落盘)早就各自包了池。
            let pool_cls = env.objc.get_known_class("NSAutoreleasePool", &mut env.mem);
            let new_s = island_sel(env, "new");
            let tick_pool: id = msg_send(env, (pool_cls, new_s));
            island_resend_quest4_action(env);
            if ON_ISLAND.load(O) && !ISLAND_EXITING.load(O) && !ISLAND_LOADING.load(O) {
                island_apply_min_zoom(env);
                island_purge_village_store(env);
            }
            if ON_ISLAND.load(O) && ISLAND_DIRTY.load(O) {
                // [2026-09-24 第四轮 K3 I6-5] 上一轮有岛档写盘失败时,退避期(10 秒)过了才重试。
                let due = ISLAND_LAST_FLUSH
                    .with(|c| c.get())
                    .map_or(true, |t| t.elapsed().as_millis() >= 1500)
                    && island_retry_ready();
                if due {
                    // [扫描修 2026-09-15] F10-6 节拍落盘只打一行:原因文本并入 island_flush 的汇总行(含「节拍落盘」与各「存盘 island_xxx.dat」)。
                    island_flush(env, "节拍落盘(岛上有未保存的变化)");
                }
            }
            // [2026-09-24 第四轮 K3 I7-07] 岛档被坏档保护禁写时,在岛上(不在进岛加载/离岛过渡中)弹一次提示,见 island_show_block_prompt。
            if ON_ISLAND.load(O)
                && !ISLAND_EXITING.load(O)
                && !ISLAND_LOADING.load(O)
                && ISLAND_BLOCK_PROMPT_PENDING.load(O)
            {
                island_show_block_prompt(env);
            }
            let drain_s = island_sel(env, "drain");
            let _: () = msg_send(env, (tick_pool, drain_s));
            if island_session_active() {
                schedule_island_tick(env);
            } else {
                ISLAND_TICK_RUNNING.store(false, O);
            }
            return true;
        }

        // [2026-09-24 第五轮补挖 M-M6-1] 原版存过主档之后又改了主村 UserInfoData(add*/set*)→ 本批主档还没存,落盘时照常写。
        //   纯原子;UserInfoData 已在 CLASSES。存主档过程中若调到 UserInfoData 的 set*,只会让这批多写一次(安全方向)。
        if ON_ISLAND.load(O)
            && class == "UserInfoData"
            && (sel.starts_with("add") || sel.starts_with("set"))
            && ISLAND_FLUSH_NOW_PENDING.load(O)
        {
            ISLAND_BATCH_MAIN_SAVED.store(false, O);
        }

        // ★[审计修 2026-09-11] 置脏:岛上经营/任务/剧情/成就/扩地/工人数都落在 NewSceneUserInfoData 的 set*/add*,
        //   经验/贝壳/金币/建设值/碎片走 NewSceneData 的 add*InNewScene:/addAdventureMapFragment:/setMapFragments:,
        //   新放置走 NetworkManager addObjectToServer:(这里只置脏不拦截,seqId 在它内部分配)。纯原子操作。
        // [2026-09-24 第四轮 集成补漏] 另加咖啡馆许愿任务三张表的写入点(见 island_is_cafe_table_op)与岛上厕所小游戏
        //   -[WashRoomGame updateTop3Record]@0x35c230(前三名只写内存、原版随即发 addTop3MiniGameRecord:/setModTop3MiniGameRecord:,
        //   不经过任何置脏方法;island_misc.dat 由 K12 落盘)。WashRoomGame 不在 CLASSES,粗筛走 intercept_wants 的门控 sel 行。
        // [2026-09-24 第五轮补挖 M-M1-2] 岛上直接改主村 UserInfoData 金币/经验/贝壳的发奖路径也置脏:岛日常领奖
        //   -[DailyQuest postCurrentQuest]@0x34229c → rewardXP:gold:@0x342ec4 在 0x342f0c/0x342f6e 直接 [[GameData userInfoData] addXp:/addGold:]
        //   (-[UserInfoData addGold:]@0xbb1d8、addXp:@0xbb040 本身不存盘),随后 0x342520 saveQuestResults → 0x7b19a 当场把
        //   「已领/切下一条」写进 map.dat;岛上小游戏 -[Building onMiniGameFinished] 0xb254e/0xb25cc 同样直调。以前这条路不置脏,
        //   领完奖后岛上没有别的操作就硬崩,map.dat 已记领过、userinfo.dat 却没有这笔奖励。addGold:/addXp: 另列为关键操作
        //   (即时落盘会先 saveUserinfoToLocal,两份档一帧内对齐)。UserInfoData 已在 CLASSES。
        // [2026-09-24 第五轮补挖 M-M2-1] 岛宠物领礼物:-[Animal exitGiftMode:]@0xdd4f0 在 0xdd632 写 NpcData.lastCoolDownTime,
        //   只有带 update_build_value 的宠物才经 0xdd8a8 addBuildValueInNewScene: 置脏;16012~16016 这 5 只没有,冷却时刻要等
        //   别的操作才落盘,硬崩后重进礼物又冒出来。0xdd8d0 [NetworkManager setModAnimalsOrNPCsWithData:] 是原版把冷却上报
        //   服务器的点(只在 0xdd7e4 curSceneId==10 分支),离线当作「服务器已记账」置脏。NetworkManager 已在 CLASSES。
        if ON_ISLAND.load(O)
            && ((class == "NewSceneUserInfoData" && (sel.starts_with("set") || sel.starts_with("add")))
                || (class == "NewSceneData"
                    && (sel.ends_with("InNewScene:")
                        || sel == "addAdventureMapFragment:"
                        || sel == "setMapFragments:"
                        || sel == "saveUserinfoToLocal"
                        || island_is_cafe_table_op(sel)))
                || (class == "NetworkManager"
                    && (sel == "addObjectToServer:" || sel == "setModAnimalsOrNPCsWithData:"))
                || (class == "WashRoomGame" && sel == "updateTop3Record")
                || (class == "UserInfoData" && matches!(sel, "addGold:" | "addXp:" | "addVipGold:")))
        {
            island_mark_dirty();
            // [2026-09-24 第五轮补挖 M-M6-1] 本批即时落盘排队中、原版自己存了主档 → 记下,落盘时不再重复写(见 ISLAND_BATCH_MAIN_SAVED)。
            if class == "NewSceneData"
                && sel == "saveUserinfoToLocal"
                && ISLAND_FLUSH_NOW_PENDING.load(O)
                && !ISLAND_FLUSHING.load(O)
            {
                ISLAND_BATCH_MAIN_SAVED.store(true, O);
            }
            // [2026-09-24 第四轮 K3 I5-04] 关键操作(扣款/发奖/任务指针/扩地/新放置)再排一次即时落盘,见 island_request_flush_now。
            //   [2026-09-25 第五轮遗留 FLUSH] 只置排队标志(纯原子,不发消息、不碰 r0-r3;本臂可能在 CCScheduler 帧栈上),
            //   本臂之后照旧往下走、放行真方法;实际落盘在主线程运行循环本轮 perform 相位之后,见 island_flush_now_poll。
            if island_is_key_op(class, sel) {
                island_request_flush_now();
            }
        }

        // ★[审计修 2026-09-11] 在岛上直接关窗口/Cmd+Q:touchHLE 的干净退出链(uikit.rs → ui_application::exit)
        //   依次给 AppDelegate 发 applicationWillResignActive: 与 applicationWillTerminate:,然后 process::exit。
        //   以前岛存档只在离岛时写 → 关窗 = 本局岛上进度全丢,而经济(金币/贝壳)早已即时写进 userinfo.dat
        //   (买建筑扣的钱在、建筑没了;交任务的奖励在、任务指针回滚=可无限刷)。
        // [2026-09-24 第四轮 K3 I7-02/I9-06] 这里原来是【前置】落盘(先 island_flush 再放行真方法),顺序反了:
        //   -[iMoleVillageAppDelegate applicationWillResignActive:]@0xfdb8 在 0x10102 才调 [NewSceneData updateBeginTime](0x21f49c),
        //   后者从 0x21f504 起取 onApplicationWillResignActive 逐个发给 ObjectManager 活对象,各对象在里面 setModObjectToServer:
        //   推"暂停那一刻"的经营态(例:-[NewSceneShop onApplicationWillResignActive]@0x3203cc 的 0x32051c-0x3205e4 分支,
        //   在 saleItemId≥1、beginTime==0、actorId≥1 即工人还在走向商铺时补 isShopping=1/beginTime=now 再回写;
        //   Building 0xb2c74、DiscoveryShip 0x36103e 同类),这些回写落在我们落盘之后、只留在内存 →
        //   切后台被杀再进岛,那家店按 beginTime=0 读档(0x31d44c-0x31d472)当场判卖完。安卓切后台还会接着发
        //   applicationDidEnterBackground:(ui_application.rs send_did_enter_background,以前注释说"永不投递"已过时)。
        //   现在改为宿主在 ui_application 的失活/进后台/终止三处,等委托回调与通知都发完、pool drain 之前调 island_lifecycle_flush,
        //   天然零重入、零寄存器问题。本臂只打日志放行:不在臂内转发真方法(会重入同一臂无限递归),也不手动先调 updateBeginTime
        //   (其 NewSceneShop 分支有 setOpacity:/setTexture:/removeChildByTag:cleanup: 等 UI 副作用 0x32044e/0x320460/0x320488,幂等未证)。
        if class == "iMoleVillageAppDelegate"
            && (sel == "applicationWillResignActive:"
                || sel == "applicationDidEnterBackground:"
                || sel == "applicationWillTerminate:")
            && ON_ISLAND.load(O)
        {
            log!(
                "[MOLECHEAT] island: 应用生命周期回调 {} → 放行原版回调,岛存档等回调与通知都发完后由宿主统一落盘",
                sel
            );
            return false;
        }

        // 曾在 HolidayVillageLayer onEnter 顶 gameMode=1,因会暂停 cocos2d director 冻结全岛(NPC/动画全停)而删除,勿复活
        // (点建筑 0x1 崩已由 messages.rs 根治)。

        // 网络门 #2/#3:进岛窗口内【或在岛上全程】把 NetworkManager 在线判定强制为真
        // (state==6=已登录)。在岛上续期是问题2 的核心:否则窗口20s过期后岛上周期/触摸
        // 网络检查恢复离线值→弹断网框→被自动「返回」踢人;且触摸需 state∈{5,6,7} 才走
        // 正常 processTouch(state=6 满足),否则触摸被网络检查分支吞掉。
        // [审计修 2026-09-11] 加上 ISLAND_LOADING:LoadingHoliday 在加载各步读 [NetworkManager isConnected]/state==6,
        //   读到离线就走 showNetConnectErrorMessage;以前只靠帧窗口,加载一慢就踩到。
        if ISLAND_ENTER_WINDOW.load(O) > 0 || ON_ISLAND.load(O) || ISLAND_LOADING.load(O) {
            match (class, sel) {
                // [2026-09-24 第四轮 K5 I9-02] 与下面 isReachable 通配臂同一套「按调用点放行」:LR 命中
                //   ISLAND_OFFLINE_CONNECTED_LRS(兑换中心等纯联网按钮的门)就不顶,落到 `_ => {}` 放行真 getter
                //   (-[NetworkManager isConnected]@0xe152c 只读 connected ivar +68,离线为 0)。本臂之前没有宿主 msg_send,
                //   r0/r1 原样。只排 isReachable 挡不住:-[NetworkManager isReachable]@0xed2fc 读的是 isReachable_ ivar(+180),
                //   一旦被置过 1(可达性回调 updateReachable: / setIsReachable:),第一道门就放过去了,只剩这道门能拦回离线分支。
                ("NetworkManager", "isConnected")
                    if !island_lr_in(env, ISLAND_OFFLINE_CONNECTED_LRS) =>
                {
                    env.cpu.regs_mut()[0] = 1;
                    return true;
                }
                ("NetworkManager", "state") => {
                    env.cpu.regs_mut()[0] = 6;
                    return true;
                }
                // ★[P3 商店空白真因·治本] -[SceneMannager curSceneId]:startNewSceneFrom:toScene:
                //   (0x241420)进岛时把 curSceneId_ 设成【2=过场/loading 态】,只有 loading 真正完成
                //   才推到 nextSceneId(=10)。离线流靠 host hook 驱动加载把岛渲染出来了,但 loading
                //   完成"把 curSceneId_→10"那一步常没触发 → 它卡在 2。而 -[NewStyleStoreItemsView
                //   loadObjectsDataByType:](0x3b9534)按 curSceneId 选数据源:==1→GameData、==10→
                //   NewSceneData,【既非1非10→数据源=nil→menuItemBuy=nil→numberOfCells=0→建设庄园/
                //   食材店全空格、买不了】。catalog(store 数组/食材桶)主村 boot loadPropertyWithType:
                //   + 我们 force-call loadFileWithType: 早填满了,空白纯是 curSceneId 读偏。
                //   修:在岛上(ON_ISLAND)把 curSceneId 强制为 10——loadObjectsDataByType: 读到已填满的
                //   NewSceneData store 数组→出货;并连带修好所有 curSceneId==10 门控的岛功能。
                //   安全:ON_ISLAND 只在 loadNewScene(GameNewScene 已建)后置 true、gobackMainVillage
                //   置 false=正好框在岛会话期;real==1(主村)不覆盖(防 ON_ISLAND 残留误伤);LoadingHoliday
                //   状态机用 curStep_(self+0x10)推进、不读 curSceneId,故不破坏加载。ivar 偏移=12
                //   (实读 _OBJC_IVAR_$_SceneMannager.curSceneId_=12)。
                // [2026-09-06 审计修] 离岛全局出口:岛上 HUD「返回」/「串门」按钮直调
                //   startNewSceneFrom:10→1,完全绕过 gobackMainVillage → 那条路离岛不存档、
                //   ON_ISLAND 还永久残留(回主村后建筑操作被一直吞掉)。这里按 fromScene==10 兜底。
                //   pre-hook,此刻 unloadMap 还没清空活表,merge 拿得到新放置的建筑。放行原方法。
                ("SceneMannager", "startNewSceneFrom:toScene:") if ON_ISLAND.load(O) => {
                    let from = env.cpu.regs()[2] as i32;
                    let to = env.cpu.regs()[3] as i32;
                    if from == 10 && to == 1 {
                        let saved = [
                            env.cpu.regs()[0],
                            env.cpu.regs()[1],
                            env.cpu.regs()[2],
                            env.cpu.regs()[3],
                        ];
                        log!("[MOLECHEAT] island: 离岛(startNewSceneFrom {}→{})→ 统一落盘", from, env.cpu.regs()[3] as i32);
                        island_flush_final(env, "离岛统一落盘"); // [2026-09-24 第四轮 K3 I6-5] 末次落盘失败当场重试一次
                        // 4 条离岛路径(gobackMainVillage/菜单返回/串门/exitNewIsland:)都经过这里,且 to==1 跳过网络门,
                        // 放行后必定成功(0x24142e beq)。在岛标志在此清,curSceneId→10 强制随之停止,不会误路由主村加载。
                        ON_ISLAND.store(false, O);
                        // [2026-09-24 第四轮 集成补漏] 本次进岛的侧档「已注入/已恢复」标志随离岛失效:落盘已在上面做完,
                        //   回主村后 LoadingMainVillage 的 reset(0x2543fe)会清空仓库活表与咖啡馆三张表。标志若残留,
                        //   ON_ISLAND 万一异常残留(例如在岛上关掉「可建筑黄金岛」总闸再离岛,出口臂不跑)或将来出现
                        //   绕过 build_default_island_mapdata 的进岛路径时,节拍/关窗落盘会把清空后的空表写进
                        //   island_storage.dat / island_cafe.dat。下次进岛由各自的注入/恢复函数重新置位。
                        ISLAND_STORAGE_ARMED.store(false, O);
                        CAFE_SESSION_READY.store(false, O);
                        ISLAND_ENTER_WINDOW.store(0, O);
                        ISLAND_SCENE_MGR.store(saved[0], O);
                        ISLAND_EXIT_FRAMES.store(3600, O);
                        ISLAND_EXITING.store(true, O);
                        env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
                    }
                    return false;
                }
                ("SceneMannager", "curSceneId") if ON_ISLAND.load(O) => {
                    let recv = env.cpu.regs()[0];
                    let slot: ConstPtr<i32> = Ptr::from_bits(recv + 12);
                    let real: i32 = env.mem.read(slot);
                    if real != 10 && real != 1 {
                        if !CURSCENE_DIAG_DONE.swap(true, O) {
                            log!(
                                "[MOLECHEAT] island: curSceneId 真实={} → 强制 10(修商店/岛功能空白)",
                                real
                            );
                        }
                        env.cpu.regs_mut()[0] = 10;
                        return true;
                    }
                    // 已是 10(loading 正常完成)或在主村(1):放行真 getter,不覆盖。
                }
                // ★[Barbara's House 雇佣摩尔修复·2026-06-23] -[NewSceneData moleUpperLimit] 是公寓雇佣门
                //   -[ApartmentView onButtonCallSelected:](0x325e80)的容量上限:门
                //   `curTotalWorkersCount + currentProduceMoleNums >= moleUpperLimit` 为真就弹
                //   "EXCEED_RESTAURANT_LIMIT"、雇不了。IDA 实证 moleUpperLimit 唯一非餐厅设值点是
                //   -[NewSceneData init] 设 0;餐厅 initWithMapData:type:(0x31b4f0)本应 setMoleUpperLimit:
                //   [getMoleUpperLimit](=levelupHV[30002][level].upgradeFinishMoleUpperCount),但离线这条没
                //   把它设成非0(实测=0:连第一只都雇不了=门 0>=0 恒真)。在岛上把 moleUpperLimit 顶到 ≥16
                //   (餐厅 level1 原版上限,内存实证),real≥16(餐厅真升过级)则保留真值不降。ivar 偏移=180
                //   (实读 _OBJC_IVAR_$_NewSceneData.moleUpperLimit)。配合已有 setCurrentProduceMoleNums:→
                //   addWorker hook,雇佣即时增加 curTotalWorkersCount(addWorker@0x3233e0 实证 +总数+空闲+出摩尔)。
                ("NewSceneData", "moleUpperLimit") if ON_ISLAND.load(O) => {
                    let recv = env.cpu.regs()[0];
                    let slot: ConstPtr<u32> = Ptr::from_bits(recv + 180);
                    let real: u32 = env.mem.read(slot);
                    if real < 16 {
                        env.cpu.regs_mut()[0] = 16;
                        return true;
                    }
                    // real≥16(餐厅已升级到更高上限):放行真 getter,不降级。
                }
                // ★isReachable 必须匹配【几乎任意类】= 进岛刚需(workflow 实证):进岛链上多处
                // `[self isReachable]` 的接收者是 NetworkManager 之外的类(GameManager/VillageLayer/
                // SceneMannager/HolidayVillageLayer/NewSceneQuestLayer/LoadingHoliday 等),
                // 收窄到 NetworkManager 会让这些门判离线走偏。任意类→1 的门已收在窗口/在岛,主村空过;
                // 触摸 0x1 崩另有 showWithTarget 兜底独立挡住,不靠收窄它。
                // ★[深扫修 2026-09-11] #10 排除 NewScenePorter 与 Porter(以前注释把 NewScenePorter 误列为"网络门接收者")。
                //   取证:-[NewScenePorter isReachable]@0x26b114 是【扩地边界判定】,与网络无关——读
                //   [[NewSceneData sharedInstance] userInfoDataInNewScene].extendMap,目标格 line/column 超出已购扩地带就返回 0;
                //   全二进制唯一对 NewScenePorter 发 isReachable 的是 -[NewScenePorter checkCanPut:]@0x271270(接收者=self),
                //   返回 NO 就写可放置标志=0。主村 -[Porter isReachable]@0x29228 / checkCanPut:@0x3017a 同构。以前通配臂吞掉它们 →
                //   未购买的扩地区域也能盖建筑、还被写回 island_map.dat。排除后这两个类落到下面 `_ => {}`,intercept 返回 false、
                //   放行真方法:本臂之前没有任何 msg_send,r0(self)/r1(_cmd)原样未动,真方法读 self 正确。
                //   不改成"类自己实现了 isReachable 就放行":NetworkManager 自己也实现了(imp 0xed2fc),那样会把进岛最关键的门放掉。
                // [2026-09-16] E-01 再按调用点排除商店主菜单「免费贝壳」按钮:-[NewStyleStoreMainLayer onItemsMenuSelected:]@0x3b2378
                //   对 0x11 号菜单项在 0x3b23c0 `blx [NetworkManager isReachable]`(LR=0x3b23c5,带 Thumb 位),为真才在 0x3b23ce 以
                //   itemid 8 调 onBuyVIPGold:(广告墙「免费贝壳」),为假弹原版 IAP_NETWORK_ERROR「咦，你的设备没有连接网络哦」。以前岛上
                //   这里通配成 1,岛上点它会进 SHELLHOOK 白送贝壳并误触发充值副作用,主村却弹离线提示。排除后落到下面 `_ => {}`,放行真
                //   isReachable(本臂之前没有 msg_send,寄存器未动),岛上与主村一样弹原版离线提示。只精确排除这一个 LR,进岛链上其它门不受影响。
                // [2026-09-24 第四轮 K5 I9-02] 按调用点排除改成查 ISLAND_OFFLINE_REACHABLE_LRS 表(E-01 的 0x3b23c5 并入表,判据不再分两处写),
                //   表里只收岛 HUD/面板上纯联网按钮回调里的门(每条的类.方法与假分支文案见表注释),命中就落到下面 `_ => {}` 放行真 getter。
                (c, "isReachable")
                    if c != "NewScenePorter"
                        && c != "Porter"
                        && !island_lr_in(env, ISLAND_OFFLINE_REACHABLE_LRS) =>
                {
                    env.cpu.regs_mut()[0] = 1;
                    return true;
                }
                // ★进岛卡死真凶硬掐断(workflow 实证):离线下游戏会走 NSKeyedArchiver 归档一个
                // "边走边膨胀"的对象图——缓冲回放(sendAllBufferDatas imp 0x226d84,按包循环逐包
                // encodeWithCoder:,由 LoadingHoliday case0 经 checkBuffDataFileForCurrentUserIdExistOrNot
                // 在【磁盘有残留缓冲文件】时触发,故时有时无)或 save 路径(archivedDataWithRootObject:
                // 37 处)。touchHLE 归档器忠实深度遍历,每步新建 NSMutableData 命不中去重表→不收敛→
                // 看似死锁(看门狗抓到的 CCNode visit 0x2d30cc 是同源的果)。离线岛布局本就每进岛重注入、
                // 无需持久化,故直接掐断安全且治本。【不吞 encodeWithCoder:】——17 个类拿它当自有方法名,
                // 吞它副作用面过大;掐"驱动遍历的入口"比掐"遍历的每一步"精准。
                // [P2b 经营进度回写] 升级餐厅/雇用公寓/出海改的活建筑,游戏 saveTMMapDataFromObject:
                //   现造快照(a3,其 objectSequenceId 已对齐活对象 objSequenceId)喂 setModObjectToServer:
                //   发 1060;离线发包被吞、从不写回 mapData → 经营进度退岛丢。先把快照按 seqId 写回
                //   mapData,再 return true 跳过原方法(原方法只发被吞的包+push buffer,跳过顺带免积压)。
                //   注:新建筑 add 的 seqId 在 addObjectToServer: 内才分配,pre-hook 拿不到 → P3 放置链
                //   另解;此处只保【经营态】(mod,seqId 已就绪,覆盖默认岛 90001+ 的种子建筑)。
                ("NetworkManager", "setModObjectToServer:") => {
                    let snap: id = Ptr::from_bits(env.cpu.regs()[2]);
                    writeback_island_object(env, snap);
                    island_mark_dirty();
                    return true;
                }
                // [2026-09-06 审计修] 删除同理:不接管则 mapData 只增不删,拆掉/收纳掉的建筑下次
                //   进岛原地复活(一键收纳 storeOnekey: 会批量走这里,复活整批)。
                ("NetworkManager", "deleteObjectFromServer:") => {
                    let snap: id = Ptr::from_bits(env.cpu.regs()[2]);
                    delete_island_object(env, snap);
                    island_mark_dirty();
                    return true;
                }
                // (a) ★storm 真驱动:sendPacket:commandId:(imp 0xe231d)——离线下每个包都被
                //     encodeWithCoder: 序列化,残留缓冲里几千个包逐个发=刷屏卡死(看门狗实锤:LR
                //     落在 sendPacket:commandId: imp+0x4a,日志爆刷 encodeWithCoder no-op 7000+ 行)。
                //     离线本就发不出去,直接吞掉整条=根治 storm。(上一版砍 sendAllBufferDatas 砍错
                //     了选择子:storm 是直接循环 sendPacket,不走那个包装方法。)
                (_, "sendPacket:commandId:") => {
                    return true; // 离线无服务器,发包=空过且每包序列化必卡 → 吞掉
                }
                // (a1) [2026-09-24 第四轮 K5 I9-05] 三参发包 -[NetworkManager sendPacket:commandId:sendFlag:](imp 0xe1e88,
                //   签名 v20@0:4@8L12L16:r2=包数据、r3=commandId、sendFlag 在栈上)是另一条独立实现,上面 (a) 吞不到它。
                //   岛上会走到的是 -[NetworkManager deleteAppendObjectsListWithSceneId:andObjectsList:]@0xea880 在 blx@0xeab6a
                //   发的 1072(0xeab5c `mov.w r3,#0x430`,存档里有 sceneId=10 的附加物件时)。真方法在 isReachable_ ivar 为 1 时
                //   (0xe1ea8 那道判断)会经 isTimeoutControllingPacketWithPacketCommandID:andSendFlag:(0xe1f34)把包登记进
                //   UnreadPacketsDic_,之后 -[NetworkManager checkTimeOut]@0xe0748 判超时 → changeStateTo:withMessage: + disconnect,
                //   岛上网络状态机被打成断线态。离线没有服务器,直接吞掉;方法返回 void,调用方不看返回值。
                //   护栏:r3 为登录命令族(0x3e8 / 1234=0x4d2;-[NetworkManager loginWithDeviceInfoAndUserIDInfoInSendType:] 的三参
                //   调用 r3 恒为 0x4d2)时不吞,落到 `_ => {}` 放行(臂内没发宿主 msg_send,寄存器原样)。在线模式整块本就不执行。
                ("NetworkManager", "sendPacket:commandId:sendFlag:")
                    if !matches!(env.cpu.regs()[3], 0x3e8 | 0x4d2) =>
                {
                    env.cpu.regs_mut()[0] = 0;
                    return true;
                }
                // (a2) 缓冲回放包装也一并吞(belt-and-suspenders;其三调用方全空过)。
                //   iOS 上这两个选择子另由 intercept 前段 #[cfg(target_os = "ios")] 的全程离线吞包臂先吞(那条不看岛会话,离线一律吞)。
                (_, "sendAllBufferDatas") | (_, "sendAllBuffDataInNewSceneLoading") => {
                    return true; // 离线无服务器,缓冲回放无意义且必卡 → 吞掉
                }
                // (a3) ★[2026-09-16 黄金岛审查修 I9-01] 入队也一并吞:发包被 (a) 吞掉,但**入队没被吞**。
                //   -[NewSceneNetworkBuffer pushOneObjectIn:withCommandId:andSendFlag:]@0x22e8d0 被
                //   NetworkManager 的 add*/setMod*/delete* 全族调用(selref 33 处),它末尾 0x22eaaa 无条件
                //   `[self saveToFile]`,而 -[NewSceneNetworkBuffer saveToFile]@0x22e164 = 把**整条队列**
                //   NSKeyedArchiver 归档(0x22e27c)→ AES 加密(0x22e2c2)→ 整文件重写(0x22e2ee)。
                //   出队只有三处、全在收包回调里(HolidayVillageLayer/LoadingHoliday 的 onNewScene*Received:),
                //   离线一个都不会跑;push 路径也没有任何队列长度上限。
                //   于是岛上**每放一个建筑 / 每买卖一件食材 / 每接一个任务 / 每解一个成就**都要把历史全队列
                //   重新归档+加密+写盘一次 → 卡顿随本档累计动作数线性增长、跨会话不复位,沙盒里那个 md5 名的
                //   文件也无限变大,进岛一次比一次慢。离线岛的全部状态已由我们自己的四个 island_*.dat 持久化,
                //   这条重发队列没有任何消费者。方法返回 void、所有调用方都丢弃返回值,吞掉零副作用。
                //   在线模式下整块被 ENABLE_NEWSCENE_ISLAND 关掉(见 intercept 开头 network_access 分支),私服的断线重发凭据不受影响。
                // [2026-09-25 第五轮遗留 BUF] 历史积压不会被回放进在线岛,不必清理:缓冲文件名 = md5("%lu%@"(userId,taomeeUDID)
                //   + getEncrypKey 串)(getBuffFileNameForCurrentUser@0x22e4cc,放在 Library/)。离线进程只在启动时
                //   applicationDidFinishLaunching 0xf2b0 [NetworkManager sharedInstance] → -[NetworkManager init] →
                //   -[NewSceneNetworkBuffer init]@0x22d580(0x22d686 算名)算一次,那时 userinfo.dat 还没读
                //   (userInfoData_ 是 GameData init 0x6b6b0 新建的,userId_=0),离线积压全落在 uid 0 那份文件里;
                //   在线 cmd 1234 登录成功时 parseLoginSuccessfullyData 0xe5992 setUserId: → 0xe59b0
                //   resetBuffDataFileNameAndBuffData 按登录号重绑,loadFromFile@0x22de18 先清空内存队列再读,uid 0 文件
                //   不会被任何账号加载。前提:只有 1234 的登录回包会重绑(cmd 1000 的 parseUserIdData 只 setUserId、
                //   不重绑),别让在线流程绕过 1234。也别在删档时按当前 userId 现算文件名去删——那时主档已读入,
                //   算出的是在线账号自己的待重发队列,真正的 uid 0 残留反而删不到。
                (_, "pushOneObjectIn:withCommandId:andSendFlag:") => {
                    env.cpu.regs_mut()[0] = 0;
                    return true;
                }
                // ★Bug A(布兰的家面板不弹)修复——LR 收窄,绝不冻岛:
                // RestaurantView showWithTarget:selector:(imp 0x249769)开头有门
                // `[[NewGameManager sharedManager] gameMode]==1`(实证 0x2497a4 读 gameMode,该 blx
                // 返回址 LR=0x2497a9;cmp#1/bne.w 0x24996a)。一键进岛后 gameMode≠1 → 门 bail → 面板
                // 不弹。绝不能全局顶 gameMode=1(=暂停 cocos2d director=整岛 freeze,本会话血坑)。
                // 改 LR 收窄:仅当"正是这道门在读 gameMode"(LR==0x2497a9,该 blx 独有返回址;实证
                // showWithTarget 体内 gameMode 只读这一次)时返 1,其余 200+ 处 gameMode 读 LR 不符 →
                // 落下面 `_ => {}` 走真值 → scheduler/NPC/触摸不受影响 = 不冻岛。
                // ★回退建设庄园门1(0x25aab9):实测加它后建设庄园渲染崩(numberOfCellsInTableView
                //   self=脏指针@0x12b),且 gmdiag 证明建设庄园 gameMode 天然=1、门没挡、数据照样加载
                //   (count=35)——门改动多余且有害。只保留布兰的家(0x2497a9)。
                // ★P2 公寓面板门:ApartmentView showWithTarget:selector:(imp 0x3263fc)与餐厅同构,
                //   开头也 `[[NewGameManager sharedManager] gameMode]==1` 才弹面板(blx@0x326436 →
                //   返回址 LR=0x32643b)。与餐厅 0x2497a9 一样 LR 收窄放行(各自 showWithTarget 体内
                //   唯一一次 gameMode 读),否则离线进岛点公寓不弹经营面板。绝不全局顶 gameMode(冻岛)。
                ("NewGameManager", "gameMode")
                    if env.cpu.regs()[14] == 0x2497a9 || env.cpu.regs()[14] == 0x32643b =>
                {
                    env.cpu.regs_mut()[0] = 1;
                    return true;
                }
                // [P3-b 食材商店门] ShopItemsLayer showWithTarget:(0x24be80)开头 [WrapperManager
                //   currentGameMode]==1 才显示商店(blx 返回址 LR=0x24bec3;cmp@0x24bec2/bne@0x24bec4)。
                //   岛待机 gameMode≠1 → 食材商店空格。LR 收窄放行(仅这一处 currentGameMode 读;0x1329c7
                //   是 ArrowSprite 的无关门,不碰)。currentGameMode@0x261518:岛(curSceneId10)用 gameMode。
                ("WrapperManager", "currentGameMode") if env.cpu.regs()[14] == 0x24bec3 => {
                    env.cpu.regs_mut()[0] = 1;
                    return true;
                }
                // ★[2026-09-16 黄金岛审查修 I3-02] 这里原来无条件 `regs[0]=0` 把岛食材商品锁全放开,
                //   当时写的理由是「纯本地等级门,只放宽不破坏」—— 这个判断是错的。
                //   -[NewSceneData getLockType4ShopItem:shop:]@0x21eec0 的返回码实抠:
                //     5 = 前置建筑不足(0x21ef2c)  1 = item.level > shop.currentUpgradeLevel(0x21ef5c)
                //     2 = need_worker > 空闲工人(0x21ef9a)  3 = cost_gold > 金币(0x21f000)
                //     4 = cost_vip_gold > 贝壳(0x21f06e)
                //   也就是说 3/4 是**余额门**,不是等级门。而唯一的消费门 -[ShopItemsLayer table:cellTouched:]@0x24af7c
                //   只看 `lock != 0 → showMessageBox:`,lock==0 就一路走到 -[NewSceneShop onSaleItemSelected]@0x31f5a8
                //   → showCostGold:@0x31ea68 → addGoldInNewScene:(-cost_gold),**后面再没有任何余额校验**;
                //   而 -[UserInfoData addGold:]@0xbb1d8 在 0xbb20e 只是 `gold_ += delta`,**没有下限钳位**
                //   (对比 addVipGold:@0xbb418 在 0xbb49c 有 ≤-1→0 的钳位)。
                //   后果:钱不够也能下单 → 摩尔豆被扣成负数 → -[NewSceneData addGoldInNewScene:]@0x21f7a2
                //   立刻 saveUserinfoToLocal 写进主存档 → 回主村后所有商店/种地全被「钱不够」锁死,不刷钱出不来。
                //   贝壳价食材(木瓜 30201/榛果冰淇淋 30208/汉堡 30210/草莓蛋糕 30216/烤鸡 30220)则是贝壳被钳到 0
                //   但货照样上架 = 凭空刷货。另外商店升级解锁高级食材这条玩法也被整个跳过。
                //   propertyHV 实证食材没有 need_worker 也没有 req_id,锁 2/5 本就不会触发,这条臂实际只在
                //   放行【等级门】与【余额门】—— 两个都应该保留。直接删臂放行真方法(本臂之前没有 msg_send,
                //   r0/r1 原样未动,真方法读 self 正确)。
                //   前置条件已实测:岛商店升级链离线可用(点升级扣金 → 12 小时倒计时 → 跨退岛/重进续算 →
                //   贝壳加速扣 12 贝壳 → ★1 变 ★2 且外观更新),所以「新店只能卖 1 级食材」是原版节奏而不是死锁。
                // ★Bug C 真修(岛商店点分类格子全空)——workflow 二进制实证:格子空【不是桶空】(桶在
                // 主村启动期 loadPropertyWithType:1 andSceneId:10 已填满 20 食材),而是 ShopItemsLayer
                // showWithTarget:(imp 0x24be81)开头一道 `[[WrapperManager sharedManager] currentGameMode]
                // ==1` 门(currentGameMode blx@0x24bebe 返回址 LR=0x24bec2,cmp#1/bne.w 0x24c114)——
                // gameMode≠1 就 bail、shopItemsIds_ 永不赋值 → numberOfCellsInTableView 读 nil count=0 =
                // 零格。这是布兰的家(上面 gameMode 臂)的【兄弟门】。同样 LR 收窄:仅这一处返1,放行后
                // getShopItemsIds: 返 4 件桶 → 出 4 格(价格/可买齐;图标/中文名缺=propertyHV 限制,可接受)。
                // ★LR 必须带 thumb 位(=cmp地址+1):食材商店 cmp@0x24bec2 → LR=0x24bec3(上版误写
                //   0x24bec2 漏 thumb 位 = 根本没生效)。★建设庄园门2 NewStyleStoreMainLayer.
                //   showWithTarget:selector: 也读 [WrapperManager currentGameMode]==1(blx@0x3aeec0,
                //   cmp@0x3aeec4 → LR=0x3aeec5;≠1 面板入口 bail、6 分类网格全跳过)——这才是用户点的
                //   "建设庄园(卖建筑)",不是 ShopItemsLayer 食材商店。一并放行,放行后网格自然渲染。
                // ★【已整条回退 currentGameMode hook】:gmdiag 实测建设庄园 currentGameMode 真实 LR
                //   =0x1329c7(我之前的 0x24bec3/0x3aeec5 全错、根本没触发);且建设庄园 gameMode 天然
                //   =1、门没挡、数据照样加载(count=35),空格子是【渲染/明细】问题不是门。门改动多余
                //   且疑似把建设庄园推进到会崩的渲染路径,整条移除。(上面那段 currentGameMode 注释为
                //   历史记录;食材商店若日后真需放行,用 gmdiag 抓到的真 LR 再加。)
                // ★【2026-09-16 黄金岛审查修 I3-03 / I3-05:这两条臂已整体删除】
                //   原来这里把 -[NewScenePorter inRectOfAquaticAreaOrNot:] 与 checkBeyoundLeftCircleBeach:
                //   双双顶成 0,写的理由是「岛屿可建面积扩大(低风险)」。两条都查错了:
                //
                //   ① inRectOfAquaticAreaOrNot:(I3-03,中)——它不是「禁建门」,是**水上物件的准入门**。
                //      -[NewScenePorter checkCanPut:]@0x271051 里,type==36(水上物件)走的是「必须在水域矩形内」
                //      这一支,顶成 0 = 恒「不在水域」= 判定失败。后果:33001-33010 这 11 件水上物件
                //      (鲸鱼/海豚/灯塔/红枫号/游泳摩尔/莲花灯/水上气垫床/水上浮桌/潜水摩尔/彩色游泳摩尔,
                //      贵的要 85~100 贝壳)买下来进入放置模式后,拖到岛周任何一片水面确认键都是灰的,
                //      放不下去;而钱在进入放置模式前就已经扣了,取消不退款 = 纯亏。
                //      陆地建筑根本不发这个选择子(陆地分支在 0x271264 走 isReachable + checkBeyoundLeftCircleBeach:),
                //      所以删掉它对陆地可建面积零影响。
                //
                //   ② checkBeyoundLeftCircleBeach:(I3-05,低)——这才是陆地边界门。顶成 0 之后建筑可以放到
                //      岛轮廓之外的空白格/海面上,视觉穿帮,而且会随 island_map.dat 固化,下次进岛还在那儿。
                //      它同样不带来任何岛内可建收益,保留只剩穿帮。
                //
                //   两条臂内都没有宿主 msg_send,r0/r1 原样未动,直接落到下面的 `_ => {}` 放行真方法即可。
                //   已经放到图外的老档建筑不会被删(loadMapObjects: 照常实例化),只是不能再往外放新的,无需迁移。
                // 曾有 (_,"archivedDataWithRootObject:") 归 nil 兜底,因把岛会话内自动存档写成 36 字节空壳坏档(下次启动崩)而删除,勿复活。
                _ => {}
            }
        }

        // 进岛起点:一看到 enterNewIslands 就开窗 + reset 注入标志,放行原方法。开窗是为
        // 下游 startNewSceneFrom 的三道 NetworkManager 门(isReachable/isConnected/state)在
        // SUCC 帧边界执行时铺路。(注:enterNewIslands 自身真实前置门是 GameManager.gameMode
        // ∈{0,1,6} 与 SceneMannager.isChangeSceneButtonSelected==NO;它的 isReachable 已被
        // 破解版 nop 掉、不是门。)
        if sel == "enterNewIslands" {
            // ★[审计修 2026-09-11] 按真方法(0x375b0)的两道前置门预判:gameMode∈{0,1,6} 且
            //   isChangeSceneButtonSelected==NO。门不过真方法会静默 return,以前窗口照开 1200 帧 → 主村被强制
            //   判成"在线"20 秒(setModObjectToServer: 等被吞)。门不过就不开窗。msg_send 前后护住 r0-r3。
            let saved = [
                env.cpu.regs()[0],
                env.cpu.regs()[1],
                env.cpu.regs()[2],
                env.cpu.regs()[3],
            ];
            let sm_s = env
                .objc
                .register_host_selector("sharedManager".to_string(), &mut env.mem);
            let gm_cls = env.objc.get_known_class("GameManager", &mut env.mem);
            let gm: id = msg_send(env, (gm_cls, sm_s));
            let gmode: i32 = if gm != nil {
                let g = env
                    .objc
                    .register_host_selector("gameMode".to_string(), &mut env.mem);
                msg_send(env, (gm, g))
            } else {
                -1
            };
            let sc_cls = env.objc.get_known_class("SceneMannager", &mut env.mem);
            let sc: id = msg_send(env, (sc_cls, sm_s));
            let busy: u8 = if sc != nil {
                let g = env.objc.register_host_selector(
                    "isChangeSceneButtonSelected".to_string(),
                    &mut env.mem,
                );
                msg_send(env, (sc, g))
            } else {
                0
            };
            env.cpu.regs_mut()[0..4].copy_from_slice(&saved);
            if !matches!(gmode, 0 | 1 | 6) || busy != 0 {
                log!(
                    "[MOLECHEAT] island: enterNewIslands 真方法将早退(gameMode={} isChangeSceneButtonSelected={})→ 不开网络窗口",
                    gmode,
                    busy
                );
                return false;
            }
            // [2026-09-25 第五轮遗留 C] 开发者「时间旅行」期间不让上岛。旅行期间 island_flush 开头的落盘闸不写任何岛档,
            //   每次进岛 build_default_island_mapdata 又从盘上重读岛档;而交任务/经营的收支经 add*InNewScene: 当场写进主档
            //   (如 -[NewSceneData addXpInNewScene:]@0x21f6a4 在 0x21f6ec addXp: 后于 0x21f6fe saveUserinfoToLocal)
            //   → 离岛再进或重启后同一条岛任务能反复领奖,岛上花的钱留在主档而买到的东西回滚。
            //   这里是所有离线进岛路径的必经点(selref enterNewIslands 0xadd028 只有飞机确认框 0x374f4、活动公告 0x3aac42 两处引用,
            //   外加修改器 enter_island 的宿主调用;1→10 的 startNewSceneFrom 只在本方法 gate#1 之后的 SUCC 里),且在真方法
            //   第一处状态改动 0x37692 setIsChangeSceneButtonSelected:1 之前;照原版自己在本方法 0x3773c 用 type 6 MessageBox
            //   拒绝进岛(NEW_SCENE_NO_NETCONNECT)的做法。放在上面两道前置门之后:门不过原版本来也静默返回,不弹框。
            //   吞掉后 ISLAND_INJECTED/GATE1/ENTER_WINDOW 都不动,island_session_active() 仍为假。提示必须延迟弹(见 island_show_tt_notice)。
            let tt_offset = crate::libc::time::time_offset_secs();
            if tt_offset != 0 {
                log!(
                    "[MOLECHEAT] island: 时间旅行中(偏移 {} 秒)拦下进岛 enterNewIslands:不开网络窗口、不置场景切换标志",
                    tt_offset
                );
                ISLAND_TT_NOTICE_TRIES.store(0, O);
                if !ISLAND_TT_NOTICE_PENDING.swap(true, O) && !island_schedule_tt_notice(env, gm, 0.0) {
                    ISLAND_TT_NOTICE_PENDING.store(false, O);
                }
                env.cpu.regs_mut()[0] = 0;
                return true; // 吞掉真 enterNewIslands(v8@0:4)
            }
            ISLAND_INJECTED.with(|c| c.set(false));
            ISLAND_GATE1_HIT.store(false, O);
            if ISLAND_ENTER_WINDOW.load(O) <= 0 {
                ISLAND_ENTER_WINDOW.store(1200, O);
            }
            log!("[MOLECHEAT] island: enterNewIslands — opened network window");
            return false; // 放行原方法
        }

        // 网络门 #1:进岛数据同步。原版发包等服务器回 SUCC 回调;离线无回包 → 开窗 +
        // 把成功回调 onGameDataInMainVillageUpdateSUCC【异步】排到 run loop 的 perform 相位
        // (performSelector:withObject:afterDelay:0)再触发——绝不在当前/draw 栈内同步换场,
        // 避免 cocos2d scheduler 重入活锁(热点路整屏卡死的根因)。吞掉发包。
        if class == "GameManager"
            && sel == "updateGameDateForEnterNewSceneWithTarget:andCallback:"
        {
            let target: id = Ptr::from_bits(env.cpu.regs()[2]); // r2 = target(VillageLayer)
            ISLAND_INJECTED.with(|c| c.set(false));
            ISLAND_ENTER_WINDOW.store(1200, O); // ~20s @60fps,覆盖飞机过场 + 全部加载态
            if target != nil {
                let suc = env.objc.register_host_selector(
                    "onGameDataInMainVillageUpdateSUCC".to_string(),
                    &mut env.mem,
                );
                let pf = env.objc.register_host_selector(
                    "performSelector:withObject:afterDelay:".to_string(),
                    &mut env.mem,
                );
                // [target performSelector:onGameDataInMainVillageUpdateSUCC withObject:nil afterDelay:0]
                let _: () = msg_send(env, (target, pf, suc, nil, 0.0f64));
            }
            ISLAND_GATE1_HIT.store(true, O);
            log!("[MOLECHEAT] island: gate#1 — scheduled SUCC via perform afterDelay:0, swallowed packet");
            return true; // 吞掉发包
        }

        // state-1 向服务器拉岛物件:离线没有回包,改成本地注入默认岛 mapData,使
        // state-2(mapData.count>0)放行;吞掉发包。每次进岛只注入一次。
        // [2026-10-03] 帧栈上只置标志(见 ISLAND_INJECT_PENDING),注入由运行循环受理点 island_inject_poll 执行。
        if sel == "getAllObjectsListFromServerWithStartId:" && (ISLAND_ENTER_WINDOW.load(O) > 0 || ISLAND_LOADING.load(O)) {
            if !ISLAND_INJECTED.with(|c| c.get()) {
                ISLAND_INJECTED.with(|c| c.set(true));
                ISLAND_INJECT_PENDING.store(true, O);
            }
            return true;
        }
    }

    if KILL_ANTICHEAT.load(O) {
        match (class, sel) {
            ("GameData", "isHackData") | ("NewSceneUserInfoData", "isHackData") => {
                env.cpu.regs_mut()[0] = 0; // NO — never flagged as hacked
                return true;
            }
            ("WrapperManager", "showCheatWarningMessage")
            | ("iMoleVillageAppDelegate", "showCheatWarningMessage") => {
                env.cpu.regs_mut()[0..2].fill(0); // swallow the warning UI
                return true;
            }
            ("NewSceneData", "checkUserinfoMd5:") => {
                env.cpu.regs_mut()[0] = 1; // YES — checksum passes
                return true;
            }
            ("NewSceneData", "CheckUserInfoData:") => {
                env.cpu.regs_mut()[0] = 0; // 0 == OK
                return true;
            }
            // Clock-tamper watchdog (would otherwise pop FOUND_TIME_CHEAT_MESSAGE
            // once time-magic features are used). Neuter both its start and check.
            ("SystemTimeCheck", "check") | ("SystemTimeCheck", "start") => {
                env.cpu.regs_mut()[0..2].fill(0);
                return true;
            }
            _ => {}
        }
    }

    // [2026-09-25 第五轮遗留 B] 主村「全物品解锁」只放开锁函数里的门槛,余额锁 3/4、已拥有/限购锁 6 等交还原版自己算。
    //   修了啥:以前下面 ALL_UNLOCK 块把 -[GameData getLockType4Object:/getLockType4Crop:/getLockType4Gift:] 与
    //   -[DecorateRoomLayer getLockType4Decorate:] 整个短路成 0,门槛放开的同时,余额锁和限购锁也一并没了。
    //   根因:-[NewStyleStoreMainLayer onBuyItem:]@0x3b24f0 在主村 0x3b2620 对 GameData 取锁,0x3b269e 只看锁是否非 0;之后
    //   -[VillageMenuLayer showCostGoldView:]@0x64798 在 0x6483e addGold:(−cost_gold)、0x64ad6 addVipGold:(−价格)之前都不比较余额。
    //   -[UserInfoData addGold:]@0xbb1d8 在 0xbb20e 直接相加、没有下限 → 摩尔豆被扣成负数并存盘;addVipGold: 在 0xbb474/0xbb49c
    //   把负结果夹成 0 → 贝壳价物件白拿;豆袋 25005(250 贝壳换 4 万豆)走 0x65076 type==0x19 → 0x65092 扣贝壳 → 0x65168
    //   addGold:(+out_gold),0 贝壳也能反复兑。种子 -[Farm showCostGold:] 0x4a694、房间装扮 -[DecorateRoomLayer showCostGold:isVip:]
    //   同样不验余额。限购锁被顶掉的后果:20001 扩充面积能重复买(每次白扣 50 贝壳),20002 清理障碍能在台阶 16001 完工
    //   (mapExtend|=8)之前买、造出非法区键,同类加速卡能重复买。(印章兑换 -[SealExchangeLayer addAndUpdateExchangeMenu] 只在
    //   0x39bfd4 curSceneId==10 且物品是 NewSceneObjectData 时向 0x39c00a [NewSceneData sharedInstance] 取锁 6,走的是岛上那一臂,
    //   主村不经这几个 GameData 锁函数,不受本段影响。)
    //   不能只把真值 3/4 原样返回:原版余额检查排在门槛锁之后,门槛锁提前返回时根本不算余额。顺序是
    //   Object:5@0x7d336 → 9 → 11/12 → 6 → 13 → 1@0x7d920 → 15@0x7d970 → 2@0x7d9b0 → 3@0x7d9f2 → 4@0x7da18 → 7@0x7dac4 → 8@0x7dbd6;
    //   Crop:5 → 1 → 2 → 3@0x7d02c → 4@0x7d072;Gift:1 → 2 → 库存 3;Decorate:先算 3/4,摩尔豆价再在 0x1d127a 用等级锁 1 覆盖。
    //   前置锁 5 提前返回时,排在后面的已拥有锁 6 也没算。
    //   做法(移植者自拟的作弊收窄,不是离线补数据,所以不按在线模式门控,与岛上 K13/81bf9ae 臂一致):不再拦锁函数,原版照常执行;
    //   只在函数里读门槛数值的那几条 blx 上,按 (类, 选择子, 调用点 LR = blx 地址 + 4 | Thumb 位) 精确匹配,返回一个必然满足门槛的
    //   伪值。其余全由原版自己算:余额 3/4(含折扣价)、已拥有/限购 6、同类卡 11/12、摩尔上限 9(故意不收 totalWorkers@0x7d3bd)、
    //   20002 台阶顺序锁 5(前置计数伪值为 1 后,0x7d372 的 mapExtend&8 检查照跑)、礼物库存锁 3。
    //   为什么按 LR、不像岛上那样宿主重发取真值:列表惯性滚动时 CCScrollView deaccelerateScrolling:@0x8f320(0x900c2 schedule: 驱动)
    //   → scrollViewDidScroll: → table:cellAtIndex: → updateUnlockInfo:data: → 锁函数,整条都在 CCScheduler 帧栈上,不能发宿主消息;
    //   按 LR 只写 r0,不发消息,也不需要重入标志。各 blx 都是 full.asm 核过的 4 字节 blx 0x885150(_objc_msgSend),伪值只参与紧随其后
    //   的那一次 cmp/tst。返回类型:curLevel/availableWorkers/totalWorkers i8@0:4,objectCount:type: i16@0:4i8i12,
    //   findOwnPresentReqItem: B12@0:4i8,gamedataFlag L8@0:4,vipLevelWithNewType @8@0:4(NSString,调用方随即取 intValue)。
    //   必须排在下面 FORCE_VIP / FORCE_LEVEL / MAXFAC 三块之前:它们对 vipLevelWithNewType/curLevel/availableWorkers/totalWorkers
    //   另有返回,排在后面就轮不到这里。GameData getLockType4CropWithId:(全二进制无 selref)与 NewSceneData getLockType4Crop:
    //   (7 处 selref 接收者全是 GameData)是死代码,不拦。
    if ALL_UNLOCK.load(O) {
        const BIG: u32 = i32::MAX as u32;
        // (类, 选择子, 调用点 LR, 伪返回值)
        const ALLUNLOCK_GATE_LRS: [(&str, &str, u32, u32); 16] = [
            ("ObjectManager", "objectCount:type:", 0x7d335, 1), // Object 前置锁 5:blx@0x7d330,0x7d338 cmp #1/blt;20002 的 mapExtend&8(0x7d372)照跑
            ("WrapperManager", "gamedataFlag", 0x7d793, 0x30), // Object 锁 13:14987 在 0x7d796 tst #0x20
            ("WrapperManager", "gamedataFlag", 0x7d7d1, 0x30), // Object 锁 13:14956 在 0x7d7d4 tst #0x10
            ("UserInfoData", "curLevel", 0x7d91f, BIG), // Object 等级锁 1:0x7d922 cmp/bgt
            ("UserInfoData", "availableWorkers", 0x7d9af, BIG), // Object 人力锁 2:0x7d9b2 cmp/bgt
            ("UserInfoData", "totalWorkers", 0x7dac3, BIG), // Object 锁 7(田地/牧场数 ≥ 摩尔总数),排在余额之后
            ("UserInfoData", "curLevel", 0x7dbd3, BIG), // Object 锁 8(居民房数 ≥ 等级;选择子取自 0x7d914 存进 [sp,#4] 的 curLevel),排在余额之后
            ("ObjectManager", "objectCount:type:", 0x7cf81, 1), // Crop 前置锁 5:0x7cf84 cmp #1/blt
            ("UserInfoData", "curLevel", 0x7cfbd, BIG), // Crop 等级锁 1:0x7cfc0 cmp/bgt
            ("UserInfoData", "availableWorkers", 0x7cfed, BIG), // Crop 人力锁 2:0x7cff0 cmp/bgt
            ("GameData", "findOwnPresentReqItem:", 0x7d191, 1), // Gift 前置礼物锁 1:0x7d194 cmp #1/bne,0x7d198 eor 得 r6=0
            ("UserInfoData", "curLevel", 0x7d1d5, BIG), // Gift 等级锁 2:0x7d1d8 cmp/bgt
            ("UserInfoData", "curLevel", 0x1d1277, BIG), // DecorateRoomLayer 摩尔豆价装扮的等级锁 1:0x1d1276 cmp/movgt
            // [2026-10-03 第六波] 岛上 -[NewSceneData getLockType4Object:]@0x21e560 的门槛,同一写法(以前是宿主重发取真值再补算余额):
            ("UserInfoData", "curLevel", 0x21ebcd, BIG), // 岛等级锁 1:blx@0x21ebc8,0x21ebd0 cmp r4,r1 / bgt
            ("NewSceneUserInfoData", "curIdleWorkerCount", 0x21ec6f, BIG), // 岛人力锁 2:blx@0x21ec6a,0x21ec72 cmp / bgt
            ("NewSceneRestaurant", "currentLevel", 0x21e699, BIG), // 岛锁 14(烧烤店 30105 要布兰的家 5 级):blx@0x21e694,0x21e69c cmp #5 / blo
        ];
        static ALLUNLOCK_GATE_LOGGED: AtomicU32 = AtomicU32::new(0);
        let lr = env.cpu.regs()[14];
        if let Some(i) = ALLUNLOCK_GATE_LRS
            .iter()
            .position(|&(c, s, l, _)| l == lr && s == sel && c == class)
        {
            let v = ALLUNLOCK_GATE_LRS[i].3;
            let bit = 1u32 << i;
            if ALLUNLOCK_GATE_LOGGED.fetch_or(bit, O) & bit == 0 {
                log!(
                    "[MOLECHEAT] 全解锁:锁函数门槛 {}.{} @LR {:#x} → {:#x}(只放开门槛;余额 3/4、已拥有/限购 6、同类卡 11/12、摩尔上限 9、台阶/扩地顺序 5 由原版照算)",
                    class,
                    sel,
                    lr,
                    v
                );
            } else {
                log_dbg!(
                    "[MOLECHEAT] 全解锁:锁函数门槛 {}.{} @LR {:#x}",
                    class,
                    sel,
                    lr
                );
            }
            env.cpu.regs_mut()[0] = v;
            return true;
        }
        // Object VIP 锁 15:blx@0x7d958,调用方在 0x7d96a 取 intValue、0x7d972 与物品 vip_level 比较。返回永驻静态串
        //   (与 FORCE_VIP 臂同法)。get_static_str 只有首次会在宿主侧 alloc,已在菜单打开本开关时预热(allunlock_prewarm),
        //   这里落在帧栈上时只查池子、不发消息。
        // [2026-10-03 第六波] 岛上 VIP 锁 15 同法:blx@0x21ec0e,0x21ec22 取 intValue、0x21ec2a 与物品 vip_level 比较。
        if (lr == 0x7d95d || lr == 0x21ec13) && class == "UserVIPInfoData" && sel == "vipLevelWithNewType" {
            let ns = crate::frameworks::foundation::ns_string::get_static_str(env, ALLUNLOCK_VIP_STR);
            let bit = if lr == 0x7d95d { 1u32 << 20 } else { 1u32 << 21 };
            if ALLUNLOCK_GATE_LOGGED.fetch_or(bit, O) & bit == 0 {
                log!(
                    "[MOLECHEAT] 全解锁:锁函数门槛 UserVIPInfoData.vipLevelWithNewType @LR {:#x} → \"{}\"",
                    lr,
                    ALLUNLOCK_VIP_STR
                );
            } else {
                log_dbg!("[MOLECHEAT] 全解锁:锁函数门槛 UserVIPInfoData.vipLevelWithNewType @LR {:#x}", lr);
            }
            env.cpu.regs_mut()[0] = ns.to_bits();
            return true;
        }
    }

    // VIP: force "is VIP user" + a high VIP level/value. Only the methods that
    // actually exist on this build are hooked (verified against the method table):
    //   - WrapperManager checkIsVipUser     (the real "is this a VIP" check)
    //   - UserInfoLayer isShowVIPFunctionsButton:  (show the VIP UI)
    //   - UserVIPInfoData vipLevelWithNewType  (the real VIP-level getter; there
    //     is NO plain `vipLevel` getter, and UserInfoData/GoldSprite have no
    //     isVip/vipLevel at all — those earlier hooks were dead no-ops).
    //   - UserVIPInfoData vipValue           (raw VIP growth points)
    if FORCE_VIP.load(O) {
        match (class, sel) {
            ("WrapperManager", "checkIsVipUser") => {
                env.cpu.regs_mut()[0] = 1; // YES — treat as a VIP user
                return true;
            }
            // 修1:isShowVIPFunctionsButton: 是【带 BOOL 参(r2)的 void setter】,不是
            // getter。原来和 checkIsVipUser 并臂 r0=1+return true,等于把这个 setter 整个
            // 跳过、VIP 按钮的显示逻辑根本没跑。正确做法:把参数 r2 强制成 1(YES)再
            // 放行原方法(return false),让它把 VIP UI 按钮真正接上。
            ("UserInfoLayer", "isShowVIPFunctionsButton:") => {
                env.cpu.regs_mut()[2] = 1; // BOOL arg = YES
                return false; // run the real setter with the forced argument
            }
            // ★ 闪退真凶修复:vipLevelWithNewType 返回的是【NSString*】(类型编码 @8@0:4,
            // 真身 `[NSString stringWithFormat:@"%d", decryptInt(vipLevel_)]`),不是 int。
            // 所有调用方拿到后立刻 `[结果 intValue]`(VIP 总闸 checkIsVipUser 就是
            // `[[...vipLevelWithNewType] intValue] > 0`)。原来这里把 r0 写成裸整数 1..4 当
            // 指针返回 → `[0x00000004 intValue]` 向非法地址发消息 → EXC_BAD_ACCESS 闪退
            // (一开强制VIP、一进 VIP 相关 UI/商店就崩的根因)。改成返回一个永驻 NSString
            // (VIP_LEVEL 的字符串):[intValue] 得到正确等级、VIP 判定通过、且绝不崩。
            ("UserVIPInfoData", "vipLevelWithNewType") => {
                // [2026-10-03 第六波] 等级串取自 FORCE_VIP_STRS,已由菜单预热(forcevip_prewarm),这里只查池子、不在宿主侧分配。
                let lv = VIP_LEVEL.load(O).clamp(1, VIP_LEVEL_MAX) as usize;
                let s = FORCE_VIP_STRS[(lv - 1).min(FORCE_VIP_STRS.len() - 1)];
                let ns = crate::frameworks::foundation::ns_string::get_static_str(env, s);
                env.cpu.regs_mut()[0] = ns.to_bits();
                return true;
            }
            // 曾拦 GameData getVipInfoDataOfCurrentUser(原「修2」),因多余已删,勿复活。
            // [扫描修 2026-09-15] F5-10 纠错:旧注释说"vipDataDic_ 只有服务器下发才填、离线恒空"是错的——
            //   -[GameData load:type:]@0x7b9b6 无条件调 loadVipUserInfoData 从本地 250_1.dat 读 4 级,原版方法离线也返回
            //   对应 VipInfoData,强制 VIP 下 VIP 加成/折扣真实生效。
            ("UserVIPInfoData", "vipValue") => {
                env.cpu.regs_mut()[0] = 999_999; // plenty of VIP growth value
                return true;
            }
            _ => {}
        }
    }

    // Player level: override the curLevel getter (and its scene variant)
    // exactly the way force_vip overrides vipLevel.
    // ★[深扫修 2026-09-11] #5 删掉 ("UserInfoData","encryptCurLevel") 臂。
    //   根因:-[UserInfoData encryptCurLevel]@0xbb030 直接返回【密文槽】原值(ldr r0,[r0,r1]; bx lr),全二进制唯一
    //   调用点 -[UserInfoData intiWithUserInfo:]@0xb960a 把它原样 str 回自己的密文槽(0xb9624)。钩子在这里返回
    //   明文 FORCE_LEVEL → 明文被当密文存进活对象;此后 curLevel 解密(eors #0x01011011)得到约 1684 万,关掉作弊后
    //   任意一次 saveUserInfoData 就把坏等级永久写进 userinfo.dat。encryptCurLevel 只用于对象间复制密文、与显示
    //   无关,删掉无任何功能损失;不采用"返回 FORCE^0x01011011"备选(那会把作弊从显示覆盖变成真实改档,关掉后回不去)。
    // [2026-10-03 第六波] 存档/复制/上传/比较这 14 个调用点放行真实等级,其余调用点(等级门槛与显示,约 140 处)照旧返回强制等级。
    //   根因:以前对所有调用者都返回强制等级,其中 -[UserInfoData encodeWithCoder:] 在 blx@0xba03a 经 curLevel 取值编码,
    //   开着「等级=N」时任何一次存档(收菜、买东西都会触发 saveUserInfoData)都会把强制等级永久写进 userinfo.dat,关掉作弊也回不去
    //   (与第四轮修过的「工人补满把 99 写进存档」同一类问题,第五轮 B 复核指出)。升级逻辑 -[UserInfoData addXp:]@0xbb040 直接读写
    //   等级 ivar、不经 curLevel 取值方法,不受影响。
    //   做法:照工人补满 MAXFAC_GATE_LRS 的思路按调用点 LR(blx 地址 + 4,带 Thumb 位;选择子装载点按 movw/movt + add pc 逐个算出
    //   都是 curLevel 的 selref 0xadc5ec)判断。黑名单而不是白名单:门槛与显示类调用点太多(约 140 处),它们拿强制值正是作弊本意;
    //   会把等级带出内存的只有下面这些。在线时的上传、云存档比较也读真值,不会把假等级报给服务器。
    //   已被旧逻辑写进存档的强制等级无法自动还原(不记得真值)。
    if FORCE_LEVEL.load(O) > 0 {
        const FORCE_LEVEL_REAL_LRS: [u32; 14] = [
            0x7f2fb,  // -[GameData addAlreadyPurchaseVipgoldWithPurchaseInfo:]:写内购记录
            0x812b5,  // -[GameData addFindedUserInfo:]:复制进已找到的用户信息(随后 0x812be setCurLevel:)
            0xba03f,  // -[UserInfoData encodeWithCoder:]:编码存档 userinfo.dat
            0xbbe3d,  // -[UserInfoData isEqual:]:存档比较
            0xbc2ff,  // -[UserInfoData encodeUserInfoData]:上传用编码
            0xe8e3d,  // -[NetworkManager sendInfoToServer]
            0xe8f6b,  // -[NetworkManager sendInfoToServerWithoutSaveToLocal]
            0xe9639,  // -[NetworkManager getRandomUserInfo:]
            0xe9c49,  // -[NetworkManager updateInfoToServer]
            0x117f1f, // -[InAppPurchaseManager onPurchaseSuccessful] 第 1 处
            0x1182b9, // -[InAppPurchaseManager onPurchaseSuccessful] 第 2 处
            0x1bca5b, // +[GameDataCompareLayer checkXPAndVIPGoldForCompare]:云存档比较
            0x1bccbf, // +[GameDataCompareLayer compareRemoteGameDataWithLocalOne]:云存档比较
            0x226a17, // -[NetworkManager updateUserInfoDataInNewScene]:岛上上传主档信息
        ];
        match (class, sel) {
            ("UserInfoData", "curLevel") => {
                let lr = env.cpu.regs()[14];
                if FORCE_LEVEL_REAL_LRS.contains(&lr) {
                    static LOG1_FORCE_LEVEL_REAL: AtomicBool = AtomicBool::new(false);
                    log_first_then_dbg!(
                        LOG1_FORCE_LEVEL_REAL,
                        "[MOLECHEAT] 等级=N:存档/上传调用点 LR {:#x} 读真实等级,不把强制等级写进存档",
                        lr
                    );
                    return false;
                }
                env.cpu.regs_mut()[0] = FORCE_LEVEL.load(O) as u32;
                return true;
            }
            ("NewSceneData", "getLevel") => {
                env.cpu.regs_mut()[0] = FORCE_LEVEL.load(O) as u32;
                return true;
            }
            _ => {}
        }
    }

    // [MoleWorld] mapExtend 区键安全网(见 fix_mapextend_on() 注释):在线进村存档 mapExtend=6 这类
    // 低 5 位非法键会让 curVisibleArea/curWalkableArea/curBornArea 查到 nil → CGRectZero → 拖动闪。
    // 只在这三个查表函数里、且键非法时临时补全;其余调用者一律放行真 getter——不改玩法、不写存档、
    // 不白送扩地(v0.0.7 对所有调用者强返 0x1F 被写回,抹掉了下扩 bit 0x100,见 P0)。
    // ★纯读 ivar,不发消息、不写回(见 touchhle-intercept-register-clobber)。
    // [同步 iOS 2026-09-24] 本臂与下面的 checkMapExtendError 接管臂取代 main 09-16 F1-02 的「4 个取景调用点返回 真值|0x1F」:
    //   那版对 curWalkableArea/curBornArea 也按满图 0x1F 算可行走区/出生区,等于白送扩地区(违反「不许白送任何扩地」);
    //   setBkg 的 0x10 位(雪桥挡路石头)也被改写。现在只在低 5 位不是合法区键时补成包含它的最小合法键,setBkg 读真值。
    if fix_mapextend_on()
        && class == "UserInfoData"
        && sel == "mapExtend"
        && MAPEXTEND_AREA_LRS.contains(&(env.cpu.regs()[14] & !1u32))
    {
        let me: id = Ptr::from_bits(env.cpu.regs()[0]);
        let real: Option<u16> = if me == nil {
            None
        } else {
            env.objc
                .object_lookup_ivar(&env.mem, me, &"mapExtend_".to_string())
                .map(|p| -> MutPtr<u16> { p.cast() })
                .map(|slot| env.mem.read(slot))
        };
        if let Some((real, fixed)) = real.and_then(|r| mapextend_area_key(r).map(|f| (r, f))) {
            static N: AtomicU32 = AtomicU32::new(0);
            if N.fetch_add(1, O) < 8 {
                log!(
                    "[MOLECHEAT] mapExtend 区键安全网 {:#x} → {:#x}(仅区域查表,不写存档)",
                    real,
                    fixed
                );
            }
            env.cpu.regs_mut()[0] = fixed as u32;
            return true;
        }
    }
    // [MoleWorld · v0.0.7 事故善后] 整体接管 -[ObjectManager checkMapExtendError](物件加载完之后的
    // 唯一扩地自检点):保留原版补桥位,并按存档证据收回白送低位、补回被抹掉的下扩。见 mapextend_reconcile。
    // 在线模式(私服权威)只做原版补桥位那一段,见 mapextend_reconcile 的在线说明。
    // 返回 BOOL(类型编码 c8@0:4)写 r0;接管模式,msg_send 安全。
    if fix_mapextend_on() && class == "ObjectManager" && sel == "checkMapExtendError" {
        let om: id = Ptr::from_bits(env.cpu.regs()[0]);
        let changed = mapextend_reconcile(env, om);
        env.cpu.regs_mut()[0] = changed as u32;
        return true;
    }

    // All shop / collection items reported as unlocked.
    if ALL_UNLOCK.load(O) {
        match (class, sel) {
            // 充值/活动资格门 + 头像所需 VIP 等级 → 满足(返回 YES=1)。
            // [2026-09-25 第五轮遗留 B] 注释更正:isUnlockedItem: 全二进制只有 0x7d812/0x7d85e 两处 selref,都在
            //   -[GameData getLockType4Object:] 的锁 13 里(14974/16283 的充值解锁资格,不满足时商店弹 RECHARGE_TO_UNLOCK),
            //   与收藏册显示无关;checkRequiredVipLevel: 是 -[AvatarLayer test] 0xfe180 头像网格的 VIP 门槛。两者都是门槛,照旧放开。
            //   删掉 ("MusicHallLayer","checkIsUnlockMusic:"):它唯一的调用点 -[MusicHallLayer table:cellTouched:] 0x210de8 返回 1 时
            //   0x210df0 直接走 stopPlayBKGMusic:musicId:(0x211794 setMusicIdByUserChoosing: 把所选曲子持久保存),购买分支
            //   (0x210e2c getLockType4Decorate: 余额锁 3/4 → choosePlay: → onChooseUse → 0x211420 showCostGold:isVip: 扣款 →
            //   0x211468 addOneMusicIntoUnlockedListWithMusicId: → 0x2114ce saveToLocal)整条被跳过,等于全部曲子白送。原版音乐只有
            //   价格、没有任何门槛锁可放开;列表显示另走 getAllIdsOfUnlockedMusic(0x211ce0/0x211d9a/0x212306),不受影响。
            //   去掉后音乐厅照原版付费解锁(购买与存盘都在本地,离线可用)。MusicHallLayer 仍留在 CLASSES 里,不改变消息路由。
            ("WrapperManager", "isUnlockedItem:") | ("AvatarLayer", "checkRequiredVipLevel:") => {
                env.cpu.regs_mut()[0] = 1;
                return true;
            }
            // [2026-09-25 第五轮遗留 B] 锁函数的分工(以前这里是「getLockType4* 全族 → 0」,把余额锁与限购锁一起抹掉了,见上方
            //   ALLUNLOCK_GATE_LRS 段的根因):
            //   · 主村 -[GameData getLockType4Object:/getLockType4Crop:/getLockType4Gift:] 与 -[DecorateRoomLayer getLockType4Decorate:]
            //     不再拦,原版照常执行,只由上方 ALLUNLOCK_GATE_LRS 在门槛调用点返回伪值;
            //   · -[MusicHallLayer getLockType4Decorate:]@0x210ef4 只有余额锁 3/4、没有门槛,不拦;
            //   · GameData getLockType4CropWithId:、NewSceneData getLockType4Crop: 是死代码,不拦;
            //   · 岛上 NewSceneData getLockType4Object: [2026-10-03 第六波] 也不再拦,同样由上方 ALLUNLOCK_GATE_LRS 只放开门槛
            //     (等级 1、人力 2、VIP 15、烧烤店要布兰的家 5 级的锁 14);已拥有/限购 6、扩地顺序 5、同类加速卡 11/12、余额 3/4
            //     全由原版照算。以前的写法(K13 + 81bf9ae:重入标志下宿主 msg_send 取真值,再用 allunlock_island_balance_lock 补算余额)
            //     会在商店列表惯性滚动的 CCScheduler 帧栈上发宿主消息,且把同类卡锁 11/12 放开、前置锁 5 先返回时锁 6 漏算,已删。
            _ => {}
        }
    }

    // 工人补满:主村人力门/显示调用点上 totalWorkers/availableWorkers 返回 99 → 收菜/建造永不卡人力。
    // [2026-09-16] G-07 只管主村,菜单标签注明「仅主村」。岛上工人走 -[NewSceneUserInfoData curTotalWorkersCount]@0x3239c4,不在这里全局拦:
    //   save_island_userinfo 用宿主 msg_send 读这个 getter 写进 island_userinfo.dat,读档时再 setCurTotalWorkersCount: 写回,
    //   恒返回 99 会把 99 永久存进岛档。
    // [2026-09-24 第四轮 K13 I3-4] 改成按调用点 LR 的正向白名单,删掉 totalRooms 臂。
    //   根因:以前三个 getter 对所有调用者恒返回 99,而 -[UserInfoData encodeWithCoder:]@0xb9f98 正是经这几个 getter 取值编码的
    //   (0xba0e2 totalWorkers / 0xba108 availableWorkers / 0xba17a totalRooms);落盘入口 -[NewSceneData saveUserinfoToLocal]
    //   归档它并加密写 userinfo.dat,岛上 island_flush 每次落盘都先调一遍(节拍 1.5 秒),99 必然被永久写进存档,关掉开关也回不去。
    //   encodeUserInfoData(0xbc388/0xbc49c,上传)、intiWithUserInfo:(0xb9680/0xb96f8,复制)同样拿到 99。
    //   现在只有下面 MAXFAC_GATE_LRS 里的调用点返回 99(LR = blx 地址 + 4,带 Thumb 位,逐个 re.py annot 核过),其余一律读真值。
    //   收录的是「只做 >= 比较的人力/容量门」和「纯显示」;明确不收:encodeWithCoder:(0xba0e7/0xba10d)、ActorManager
    //   changeAvailableMolerForTask:(0x9db2b/0x9db4d/0x9db93,读-改-写:归还分支 n>=1 在 0x9db4c「空闲 >= 总数」就跳过归还,
    //   返回 99 会让任务完成后工人永远还不回来;扣减分支 n<0 在 0x9db92「空闲 < 1」就不扣,真值保证真没空闲时不扣)、
    //   TaskManager sendMolesToPlayExpression(0x26039b,>=1 就 changeAvailableWorkers:-1)、
    //   FriendVillageUnit(好友数据)、Story nextStep(新手引导)、intiWithUserInfo:/encodeUserInfoData(复制/上传)。
    //   createIdleWorkers: 必须收:-[Object callConsumingWorker:] 过了人力门还要 [ActorManager hearWithTarget:selector:pos:]
    //   (0x41034)叫到一只空闲摩尔才会开工,空闲摩尔数就是 createIdleWorkers: 按 availableWorkers 生成的。
    //   已知后果(作弊语义,不另处理):门被放宽后,派工 subAvailableWorker / 任务扣减 changeAvailableWorkers:-n 都直接改 ivar,
    //   -[UserInfoData addAvailableWorker:]@0xbb34c 只夹上限(<= totalWorkers_)不夹下限,真空闲不够时 availableWorkers 会暂时为负
    //   并可能被存档;摩尔干完活/任务完成归还后自愈,而且读档时 -[GameData loadUserInfoData] 0x7591a → intiWithUserInfo:
    //   (0xb96a2 取 totalWorkers → 0xb96bc 写 availableWorkers_)会把空闲数重置成总数,存档里的负值下次启动也会复位。
    //   关掉开关后本局 HUD 可能短暂显示负数。
    //   totalRooms 臂删掉:selref 全量只有 3 处(intiWithUserInfo:/encodeWithCoder:/encodeUserInfoData),全是复制/编码路径,
    //   没有一个游戏门,拦它零收益、纯污染存档。
    //   [2026-09-25 第五轮遗留 WK99] 已被旧逻辑写成 99 的 userinfo.dat 由开发工具「重算工人/房间」(mole_dev::recalc_workers)按原版
    //   恒等式 totalWorkers = getWorkerCountByRoom − 已建成银行数 + 额外摩尔 还原:居民房人口精确推出,额外摩尔(买来的,香草最多 110 + 已建成银行数,
    //   开过「全物品解锁」或本开关时可能更多)无记录、由寄存器输入;房间只能还原到下界。只在总摩尔与房间同时 ≥ 99(三项同写 99 的
    //   指纹)或总摩尔少于居民房人口时才改,宿主读这些 getter 的返回地址不在下面白名单里,读到的是真值。
    //   纯改返回寄存器,不发消息;没命中白名单就往下走,最后放行真 getter。
    if MAX_FACILITY.load(O)
        && class == "UserInfoData"
        && matches!(sel, "availableWorkers" | "totalWorkers")
    {
        // (选择子, 调用点 LR)。共享尾块(DailyQuest/CafeQuest)里同一条 blx 也会给岛上的 curIdleWorkerCount 用,
        // 按选择子+类名一起匹配,不会误中。
        const MAXFAC_GATE_LRS: [(&str, u32); 20] = [
            ("availableWorkers", 0x1c1d3),  // -[GameManager createIdleWorkers:]+0x15a:生成空闲摩尔(派工要有摩尔应答)
            ("availableWorkers", 0x40d5b),  // -[Object callConsumingWorker:]+0x76:收菜/建造派工门 >=1
            ("availableWorkers", 0x54659),  // -[UserInfoLayer init]:HUD 工人数显示
            ("availableWorkers", 0x58dbb),  // -[UserInfoLayer updateWorkerNumber]:HUD 工人数显示
            ("availableWorkers", 0x64579),  // -[VillageMenuLayer canBuyMultiple:]:连续购买门 >=2
            ("availableWorkers", 0x7cfed),  // -[GameData getLockType4Crop:]:下种人力锁 2
            ("availableWorkers", 0x7d9af),  // -[GameData getLockType4Object:]:摆放人力锁 2
            ("availableWorkers", 0x125f4d), // -[Quest accept]:任务人力门
            ("availableWorkers", 0x14c501), // -[OutputHanlder onGifFlagTouched]:主村领产出人力门 >=1
            ("availableWorkers", 0x1d967d), // -[TimeQuest accept]
            ("availableWorkers", 0x340da7), // -[DailyQuest accept](共享尾块 blx@0x340da2)
            ("availableWorkers", 0x38802b), // -[VipQuest accept]
            ("availableWorkers", 0x36bb01), // -[CafeQuest checkCanAcceptCafeQuestWithQuestId:](共享尾块 blx@0x36bafc)
            ("availableWorkers", 0x36c493), // -[CafeQuest acceptWithQuestId:](共享尾块 blx@0x36c48e)
            ("totalWorkers", 0x5466d),      // -[UserInfoLayer init]:HUD 显示
            ("totalWorkers", 0x58dcf),      // -[UserInfoLayer updateWorkerNumber]:HUD 显示
            ("totalWorkers", 0x64557),      // -[VillageMenuLayer canBuyMultiple:]:连续购买门(已占 < 总数)
            ("totalWorkers", 0x7d3bd),      // -[GameData getLockType4Object:]:type 0x13 锁 9(总数−按房间数 > 109 才锁)
            ("totalWorkers", 0x7dac3),      // -[GameData getLockType4Object:]:锁 7(已占 >= 总数)
            ("totalWorkers", 0xd2825),      // -[BuildingView showBuildingInfo:]:信息面板显示
        ];
        static LOG1_MAXFAC_GATE: AtomicBool = AtomicBool::new(false);
        let lr = env.cpu.regs()[14];
        if MAXFAC_GATE_LRS.iter().any(|&(s, l)| s == sel && l == lr) {
            log_first_then_dbg!(
                LOG1_MAXFAC_GATE,
                "[MOLECHEAT] 工人补满:{} 在人力门/显示调用点 LR={:#x} → 99(编码/复制/读改写点照旧读真值)",
                sel,
                lr
            );
            env.cpu.regs_mut()[0] = 99;
            return true;
        }
    }

    // 产出 ×10:收菜结算的建筑加成倍率 getter(百分比,100=1 倍;公式 reward*multiple/100)
    // 恒返回 1000=10 倍。走游戏原生收菜管线,无溢出风险(比直接加币稳)。
    if HARVEST_MULT.load(O) {
        match (class, sel) {
            ("ObjectManager", "getXPSpeedUpObjectMultiple")
            | ("ObjectManager", "getGoldSpeedUpObjectMultiple") => {
                env.cpu.regs_mut()[0] = 1000;
                return true;
            }
            _ => {}
        }
    }

    // 任务秒完成免费:用贝壳立即完成任务/催熟所需的贝壳数 → 0。
    // [2026-09-16] G-07 补上黄金岛任务 NewSceneQuest、日常任务 DailyQuest、VIP 任务 VipQuest。intercept 拿到的是接收者 isa 的
    //   精确类名、不沿父类链,而这三个类都不继承 Quest(NewSceneQuest : CCNode,DailyQuest/VipQuest : NSObject),各有自己的
    //   shellsNeeded(0x32ab40/0x341d48/0x389268,返回 int)。以前只列 Quest/TimeQuest,岛上、日常、VIP 任务面板的「立即完成」
    //   照样收贝壳。调用者只有各任务层的 updateTimeInfo:/onShellButtonPressed/quickFinish,只读不落盘。
    //   粗筛走 intercept_wants 末尾的 FREE_QUEST 门控,没把类名加进 CLASSES。
    if FREE_QUEST.load(O) {
        match (class, sel) {
            ("Quest", "shellsNeeded")
            | ("TimeQuest", "shellsNeeded")
            | ("NewSceneQuest", "shellsNeeded")
            | ("DailyQuest", "shellsNeeded")
            | ("VipQuest", "shellsNeeded") => {
                env.cpu.regs_mut()[0] = 0;
                return true;
            }
            _ => {}
        }
    }

    // 海底寻宝必中稀有:generateRandomRewardId 掷骰(1-100)按 7 档查 id 表;最稀档(roll6-10)
    // = id 31169(脱壳实证 dump 的 id 表)。恒返回它 = 必中最稀奖励。
    if SEABED_BEST.load(O)
        && class == "SeabedSeekingTreasureMainLayer"
        && sel == "generateRandomRewardId"
    {
        env.cpu.regs_mut()[0] = 31169;
        return true;
    }

    // 小游戏奖励满:在所有小游戏共用的结算点把本局摩尔豆/经验放大。
    // [2026-09-16] A2-03+G-04 原来钩的是 +[FishingGame getRewardCoin:](0x15e3b4,全二进制零调用)和
    //   +[MinerGame getRewardCoin:/getRewardXp:](挖矿每块矿石初始化、MinerAchivement 显示也读):结果只有挖矿石变,矿石初始数值还被
    //   改成 99999;切水果、钓鱼、拍虫子、敲木桩、左左右右完全不变。三个臂已删。
    //   所有小游戏结算都汇入 -[MiniGameManager enterAchivement:]@0xf4544:0xf458c `[m_curMiniGame gainXP]`、0xf45a2
    //   `[m_curMiniGame gainCoin]`(继承自 -[MiniBase gainXP]@0xf3234 / gainCoin@0xf3260,返回 int ivar m_gainXP/m_gainCoin),
    //   写进 m_achivementData,之后 -[Building onMiniGameFinished] 据此 addGold:/addXp: 入账。
    //   只在 LR 精确等于这两处 blx 的返回地址(0xf4591/0xf45a7,带 Thumb 位)时放大:selref gainCoin 的另一处在
    //   -[MinerGame caculateReward],DivineGame 走 enterDivineGameAchivement,都不受影响。接收者类名是子类(CutFruit/BugGame/
    //   Plow/FishingGame/MinerGame/WashRoomGame),ivar 用 object_lookup_ivar 沿父类链按名字查,不写死 +304/+308(兼容非脆弱 ivar
    //   修正写回)。放大规则:原值 >0 时 ×10、封顶 99999、且不小于原值;用倍数不用定值,是怕一次给太多触发 isHackData 反作弊弹框。
    //   会与「金币 x10」「经验 x10」叠乘。前置拦截,没发宿主消息,吞掉后自写 r0;查不到 ivar 就放行真 getter。
    //   粗筛走 intercept_wants 末尾的 MINIGAME_REWARD 门控。
    if MINIGAME_REWARD.load(O) && (sel == "gainCoin" || sel == "gainXP") {
        const LR_ENTER_ACHIVEMENT_GAIN_XP: u32 = 0xf4591;
        const LR_ENTER_ACHIVEMENT_GAIN_COIN: u32 = 0xf45a7;
        let lr = env.cpu.regs()[14];
        if lr == LR_ENTER_ACHIVEMENT_GAIN_XP || lr == LR_ENTER_ACHIVEMENT_GAIN_COIN {
            let recv: id = Ptr::from_bits(env.cpu.regs()[0]);
            let ivar_name = if sel == "gainCoin" {
                "m_gainCoin"
            } else {
                "m_gainXP"
            };
            let slot = env
                .objc
                .object_lookup_ivar(&env.mem, recv, &ivar_name.to_string());
            if let Some(slot) = slot {
                let raw: u32 = env.mem.read(slot);
                let orig = raw as i32;
                let boosted: i32 = if orig > 0 {
                    orig.saturating_mul(10).min(99999).max(orig)
                } else {
                    orig
                };
                log!(
                    "[MOLECHEAT] 小游戏结算放大:{} {} {} → {}",
                    class,
                    sel,
                    orig,
                    boosted
                );
                env.cpu.regs_mut()[0] = boosted as u32;
                return true;
            }
        }
    }

    // Achievements shown as already unlocked. ONLY the BOOL "is in the unlocked
    // list" getters — NEVER the void checkAchieve_* methods (wrong signature ->
    // EXC_BAD_ACCESS; the original tweak hit this and backed off).
    // [2026-09-16] G-05 只保留纯显示的 -[AchievementItems unlocked:](唯一调用点 table:cellAtIndex:+0x2a6@0x319bd6)。
    //   删掉 AchievementControl / NewSceneAchievement 的 checkInAlreadyUnlockList: 两臂:这个选择子的 14 处调用全是判定入口
    //   (13 个 -[AchievementControl checkAchieve_*],加 -[NewSceneAchievement checkConditions:itemId:]@0x334a74)。以 checkAchieve_ReqLevel
    //   为例,0x1f551e 调用后返回非 0 就 cbnz 跳过,只有返回 0 才走到 0x1f5538 saveAchieveUnlockData:(记录解锁)和 0x1f5540
    //   updateInfoToServer。恒返回 1 等于开着开关期间一个新成就都不记录、不发奖,和「全成就」的字面意思正好相反。
    //   菜单标签同步改成「成就面板全亮(仅显示,不发奖)」。下面的坏档止血臂用同一个选择子,只在 SAVE_HAS_DICT_AS_ARRAY 时生效,保留不动。
    if ALL_ACHIEVE.load(O) && class == "AchievementItems" && sel == "unlocked:" {
        env.cpu.regs_mut()[0] = 1;
        return true;
    }

    // 坏档止血(P0:玩家报"批量收菜/快速连收必崩")。某些旧存档因 NSKeyedArchiver 去重
    // bug(已在 ns_keyed_archiver.rs 治本)把 UserInfoData.achieveUnlock 写成了
    // NSMutableArray;真方法 -[AchievementControl checkInAlreadyUnlockList:] 内部
    // `[achieveAlreadyUnlock allKeys]` 在数组上恒空 → 每收一颗作物都把成就重判为"未解锁"
    // → 反复达成、反复发奖(金币暴涨"多了十几万")+ 反复建奖励 UI/AVAudioPlayer → 堆耗尽
    // OOM,进程被直接杀(日志无 Rust panic)。仅在侦测到坏档时报告"已在解锁列表"以打断
    // 重复触发链。只改返回寄存器、不放行真方法、不写任何存档(零毁档风险);健康存档永不
    // 置标志,真成就逻辑照常。不碰 AchievementItems.unlocked:(纯显示,与崩溃无关)。
    if SAVE_HAS_DICT_AS_ARRAY.load(O) {
        match (class, sel) {
            ("AchievementControl", "checkInAlreadyUnlockList:")
            | ("NewSceneAchievement", "checkInAlreadyUnlockList:") => {
                env.cpu.regs_mut()[0] = 1;
                return true;
            }
            _ => {}
        }
    }

    // Currency adds: r2 holds the (signed) delta. free_shop swallows spends
    // (delta < 0); the multipliers scale gains (delta > 0).
    if class == "UserInfoData" {
        match sel {
            "addGold:" => {
                let delta = env.cpu.regs()[2] as i32;
                if FREE_SHOP.load(O) && delta < 0 {
                    env.cpu.regs_mut()[0..3].fill(0);
                    return true;
                }
                let m = GOLD_MULT.load(O);
                if m > 1 && delta > 0 {
                    env.cpu.regs_mut()[2] = delta.saturating_mul(m) as u32;
                }
            }
            "addVipGold:" => {
                let delta = env.cpu.regs()[2] as i32;
                if FREE_SHOP.load(O) && delta < 0 {
                    env.cpu.regs_mut()[0..3].fill(0);
                    return true;
                }
            }
            "addXp:" => {
                let delta = env.cpu.regs()[2] as i32;
                let m = XP_MULT.load(O);
                if m > 1 && delta > 0 {
                    env.cpu.regs_mut()[2] = delta.saturating_mul(m) as u32;
                }
            }
            _ => {}
        }
    }

    // Time-based toggles. The time getters return a double (soft-float r0:r1).
    // ★[深扫修 2026-09-11] #11 类名匹配补上 Farm 的两个子类 FlowerFarm/FruitFarm。
    //   根因:intercept 收到的 class 是接收者 isa 的运行时类名、不沿父类链(objc/messages.rs 取 read_isa)。objc_meta 实证
    //   FlowerFarm(0xaf2698)/FruitFarm(0xaf2fd0)的 superclass 都是 Farm(0xaf00a0),且都没重写 innerupdate:/getMatureTime/
    //   getWitherTime/cropWitherHandler:(全靠继承);再无其它 Farm 子类。以前只认 "Farm" → 花圃/果树永远不命中。
    //   只列这两个具体子类名(不做通用"沿父类链匹配"):后者会把 Building 等父类钩子扩散到所有子类,作用面不可控。
    if matches!(class, "Farm" | "FlowerFarm" | "FruitFarm") {
        // ★[深扫修 2026-09-11] #11「作物瞬熟」换钩子点。取证:getMatureTime 全二进制只被 -[GameData saveMapData:]
        //   (0x779f4)拿去汇总本地推送通知时间,不在玩法路径上 → 以前这个开关对【所有】地块都无效。真正的成熟判定在
        //   -[Farm innerupdate:]@0x48590 内联:elapsed = CFAbsoluteTimeGetCurrent − beginTime(Object ivar),先比
        //   elapsed ≥ matureTime+witherTime → 枯萎,再比 elapsed ≥ matureTime → cropMatureHandler。
        //   这里在真方法前把 beginTime 往前拨到"刚好过了成熟点"(见 farm_instant_mature),然后放行真方法,
        //   由原版自己走 cropStage_=4 + cropMatureHandler。纯内存读写、不发消息,寄存器零改动。
        if INSTANT_CROP.load(O) && sel == "innerupdate:" {
            farm_instant_mature(env);
            return false;
        }
        // 保留:getMatureTime 返回 0 只让 saveMapData: 跳过成熟推送时间的更新(对玩法无作用,无害)。
        if INSTANT_CROP.load(O) && sel == "getMatureTime" {
            ret_double(env, 0.0); // matured at t=0 → already ripe
            return true;
        }
        if NO_WITHER.load(O) {
            match sel {
                "getWitherTime" => {
                    ret_double(env, 1.0e15); // withers far in the future → never
                    return true;
                }
                // [深扫修 2026-09-11] #11 注意:吞之前 innerupdate: 已在 0x486b4 把自己 unschedule,吞掉后地块不写状态 5 也不再更新
                //   (已成熟则停在可收获,基本无害)。createCropForMapData: 读档路径(r2=1)被吞后地块停在哪个状态未实测,
                //   现在也覆盖花圃/果树,主控请实测一次"读档本应枯萎的花圃/果树"。
                "cropWitherHandler:" => {
                    env.cpu.regs_mut()[0..2].fill(0); // swallow the wither event
                    return true;
                }
                _ => {}
            }
        }
    }
    // [2026-09-16] G-07 建筑瞬完成补上 NewSceneShop(黄金岛商铺等)、Bridge、Ladder:三者都直接继承 Object、不是 Building 子类,
    //   各有自己的 getBuildTime:(0x31ecc8/0xd94a0/0xdfd28,与 Building 0xb07c0 同构:build_time × objectCount:type: 转浮点,返回 double)。
    //   调用点只在各自的 initWithTile:sprite:size:data:(0x31cf74/0xd8668/0xdf0a0)里。
    //   [2026-09-25 第五轮遗留 WK99] 更正原句「已经放下的建筑要重进场景才生效」:只对开关打开后新放下的建筑生效。读档的
    //   -[Building initWithMapData:type:] 在 0xae5d8..0xae60c 直接用 [ObjectData build_time](property 第 0 位为 1 时 ×0.5)
    //   写 buildTime_,不经过 getBuildTime:(selref 全量 7 处:Building 两个 initWithTile:…、Bridge/Ladder/NewSceneShop 的
    //   initWithTile:sprite:size:data:、CropInfoView 两个面板);NewSceneShop/Bridge/Ladder 的读档路径同样不调用它,
    //   所以打开前已在建的建筑重进场景也照原版时长。菜单开关 toast 已照实说明(mole_menu::toggle_note)。
    //   CropInfoView getBuildTime: 是信息面板自己的方法,不在此列。粗筛走 intercept_wants 末尾的 INSTANT_BUILD 门控。
    if INSTANT_BUILD.load(O)
        && matches!(class, "Building" | "NewSceneShop" | "Bridge" | "Ladder")
        && sel == "getBuildTime:"
    {
        ret_double(env, 0.0);
        return true;
    }
    // [2026-09-24 第四轮 K13 I4-04] 探险船三段时长(修船 5h / 出海 3h / 冷却 12h)接入「建筑瞬完成」「冷却归零」。
    //   根因:三段时长不是选择子,是 DiscoveryShip 自己的 ivar(u32):-[DiscoveryShip initWithTile:sprite:size:data:] 非 VIP 分支
    //   0x3600b2 写死 discoverTime_=10800、0x3600ba coolDownTime_=43200,0x3600da fixTime_=18000(VIP 分支读 250_1.dat,
    //   initWithMapData:type: 在 0x3606c2-0x36071c 同构再写一遍);innerUpdate:/checkIs*Finished/checkIsSailingAlready 直接读
    //   ivar,上面两个开关的任何一条臂都管不到。
    //   做法:以 checkIsFixShipFinished / checkIsDiscoverFinished(c8@0:4)作前置钩子,两个 init 都在写死时长之后调它们
    //   (0x360400/0x36041a、0x360afc/0x360cba/0x360cd2),改了立刻生效:INSTANT_BUILD → fixTime_(槽 0xb07c2c)与
    //   discoverTime_(槽 0xb07c24)写 1;NO_COOLDOWN → coolDownTime_(槽 0xb07c28)写 1。偏移一律从槽现读(DiscoveryShip
    //   继承 Object,正是非脆弱 ivar 修正写回的形状),偏移为 0 或越过实例大小(456,objc_meta instanceSize)就不写。
    //   置 1 不置 0:checkIsSailingAlready@0x36104c 靠 now−lastSailingTime >= coolDownTime_ 判冷却,1 秒足够且保守。
    //   +[NewGameManager saveTMMapDataFromObject:] 船分支(0x244548-0x24462a)不拷这三项、NSCoding 也不编,改了不落盘,
    //   关掉开关重进岛自动恢复原值;已放下的船要重进岛(重建对象)才生效。只在 ON_ISLAND(离线岛会话,在线模式下总闸关闭、
    //   永不置位)生效。只写 ivar,不发消息、不动寄存器,放行真方法。粗筛走 intercept_wants 末尾 [K13] 槽位,DiscoveryShip
    //   不进 CLASSES(免得它每帧 innerUpdate:/visit 都走完整条比较链)。
    if (INSTANT_BUILD.load(O) || NO_COOLDOWN.load(O))
        && class == "DiscoveryShip"
        && matches!(sel, "checkIsFixShipFinished" | "checkIsDiscoverFinished")
        && ON_ISLAND.load(O)
    {
        const SHIP_INSTANCE_SIZE: u32 = 456;
        const SLOT_DISCOVER_TIME: u32 = 0xb07c24;
        const SLOT_COOLDOWN_TIME: u32 = 0xb07c28;
        const SLOT_FIX_TIME: u32 = 0xb07c2c;
        let recv = env.cpu.regs()[0];
        let instant = INSTANT_BUILD.load(O);
        let nocool = NO_COOLDOWN.load(O);
        let targets: [(u32, bool); 3] = [
            (SLOT_FIX_TIME, instant),
            (SLOT_DISCOVER_TIME, instant),
            (SLOT_COOLDOWN_TIME, nocool),
        ];
        let mut changed = false;
        for (slot, on) in targets {
            if !on || recv == 0 {
                continue;
            }
            let off: u32 = env.mem.read(ConstPtr::<u32>::from_bits(slot));
            // 写成 off > 大小 − 4:槽值若是垃圾(接近 u32::MAX),off + 4 在 debug 构建里会溢出 panic。
            if off == 0 || off > SHIP_INSTANCE_SIZE - 4 {
                continue;
            }
            let p: MutPtr<u32> = Ptr::from_bits(recv + off);
            if env.mem.read(p) > 1 {
                env.mem.write(p, 1u32);
                changed = true;
            }
        }
        if changed {
            static LOG1_SHIP_TIMES: AtomicBool = AtomicBool::new(false);
            log_first_then_dbg!(
                LOG1_SHIP_TIMES,
                "[MOLECHEAT] 探险船时长:{} 前置改写(瞬完成={} → 修船/出海 1 秒,冷却归零={} → 冷却 1 秒)",
                sel,
                instant,
                nocool
            );
        }
        return false;
    }
    if NO_COOLDOWN.load(O) {
        match (class, sel) {
            ("Building", "getCurLevelCoolTime")
            | ("Building", "getLastCooldownTime")
            // [2026-09-16] G-07 特殊装饰 SpacialObject(0x14b154)与小黄鸭 YellowDuck(0x3ac42c)都直接继承 Object,各有自己的
            //   getLastCooldownTime(取 outputHanlder 的 lastCoolDownTime 时间戳,返回 double),与上面 Building 臂同一语义:
            //   上次冷却开始时刻 → 0,即早就冷却完。和 Building 臂一样,-[GameData saveMapData:](0x76d58 取这个选择子)会把 0 写进
            //   map.dat,关掉开关后这批装饰保持已冷却。不加 NewSceneRestaurant getLastCooldownTime:岛餐厅冷却已由下面的
            //   getOutCoolTime 臂覆盖,再加会经 +[NewGameManager saveTMMapDataFromObject:](0x244382 等)把 0 写进岛档。
            //   粗筛走 intercept_wants 末尾的 NO_COOLDOWN 门控。
            | ("SpacialObject", "getLastCooldownTime")
            | ("YellowDuck", "getLastCooldownTime")
            | ("Building", "getLastGameCoolTime")
            | ("MCNpcActor", "getCurLevelCooltime:") => {
                ret_double(env, 0.0);
                return true;
            }
            // [2026-09-24 第四轮 K13 I2-06 / 2026-09-25 第五轮遗留 F] 布兰的家(岛餐厅)冷却时长:按调用点区分,判定点返回 1,其余放行真值。
            //   背景:getOutCoolTime(I8@0:4,@0x31cc2c)= levelupHV 30002 saleFinishCostTime(1~6 级都是 43200),查无数据时为 0;
            //   6 处选择子引用、7 个 blx 调用点(selref 0xadfc70;innerupdate: 在 0x14b826 取一次,供 0x14b82e/0x14b838 两次 blx 复用)。
            //   判定点(返回最小正值 1 → 距上次领取 >=1 秒即算可领,与原版「可领 ⇔ 挂旗 ⇔ 认领点击 ⇔ 点击领取」口径一致):
            //     · -[OutputHanlder innerupdate:] blx@0x14b838(LR 0x14b83d):0x14b84c bge → 0x14b946 挂领取旗(NpcPrompt tag1 → onGifFlagTouched)
            //     · -[OutputHanlder ccTouchBegan:withEvent:] blx@0x14ca6c(LR 0x14ca71):0x14ca8a bmi 不认领,否则吞下整栋建筑的点击
            //     · -[OutputHanlder processTouched] blx@0x14cbf8(LR 0x14cbfd):0x14cbfe bhs → onGifFlagTouched 领取
            //   放行真值:
            //     · innerupdate: blx@0x14b82e(LR 0x14b833):后接 0x14b832 cbz,0 是原版「本级无售卖数据」哨兵,不是「冷却已到」。
            //       以前这里返回 0 → 恒跳 0x14b850 升级图标分支,开关开着时布兰的家永远不冒领取旗,只能盲点本体收取
            //       (K13 复核疑虑,第五轮主控实测查实)。
            //     · initWithMapData:type: blx@0x31b630(LR 0x31b635)/ initWithTile:sprite:size:data: blx@0x31b386(LR 0x31b38b):
            //       lastCoolTime_(槽 0xb076e8,+368)= now − 冷却时长 = 一进岛立刻可收;返回 0 会写成「刚开始冷却」并经
            //       saveTMMapDataFromObject: 落档。
            //     · -[NewSceneRestaurant onUpgradeFinishHandler] blx@0x31c37a(LR 0x31c37f;调用来源 createBuildingForMapData: blx@0x31bd62
            //       读档完工 / -[NewSceneRestaurant innerupdate:] blx@0x31c2e0(帧栈)/ onQuickUpgrade: blx@0x31c046 VIP 加速完工):
            //       0x31c344 仅 last<begin 时换算,0x31c382~0x31c39a 算 lastCoolTime_ = 2·begin + 升级时长 − 冷却 − last,0x31c5e4 当场落档;
            //       返回 0 会算成「完工时刻 + (begin − last)」这个未来值写进 island_map.dat,放行即原版公式。原版公式在开始升级前
            //       已超过冷却时长没领(begin − last > 冷却)时同样会得出晚于完工的值,由 -[OutputHanlder innerupdate:] 0x14b80a 起的
            //       负差重置成 now 在内存里自愈(island_clamp_future_timestamps 刻意不管餐厅),这是原版行为,照样保留。
            //     · 其它(未知)调用点一律放行。
            //   取舍(相对修前是退化,不是纯改善):开着开关时餐厅恒为可领态。原版可领时 innerupdate: 在 0x14b946 挂领取旗后就
            //   unschedule(0x14ba4a),走不到 0x14b850 起的升级图标段(0x14ba96~0x14bac4 NpcPrompt tag1 type6 → onUpgradeIconTouched),
            //   本体点击也被 OutputHanlder 认领去领取,信息/升级面板只在领完后不到 1 秒的窗口里点得开;所以 1~5 级想升级布兰的家
            //   要先关开关(旗若还挂着先点掉,那次残留领取是 onGifFlagTouched 0x14c770 起不复核冷却的原版行为)。修前 cbz 恒跳
            //   0x14b850,1~5 级、没在升级、人气值够时升级图标还会出,经图标 0x31bb6c → showInfoView 能升级,但永远不冒领取旗。
            //   这与同一开关下 Building/SpacialObject/YellowDuck(下面 OutputHanlder innerupdate: 前置臂)点本体即领取的口径一致。
            //   备选(未采用,待用户拍板):只让 LR 0x14b83d 返回 1、另两处放行真值 → 照样冒旗、点旗领取,点本体按「未满 12 小时」
            //   路由弹面板可升级;代价是挂旗时点本体开面板而不是领取,原版不存在这种状态组合。
            //   不改 OutputHanlder.lastCoolDownTime_(槽 0xb04ba4,+240):落盘值只来自它(getLastCooldownTime@0x31c6cc → 0x244382/0x244396
            //   setLastCoolTime:),所以本臂任何返回都不会进存档,关开关即恢复原版计时。innerupdate: 跑在 CCScheduler 帧栈上,
            //   本臂只写 r0,不发消息;放行前不动寄存器。
            ("NewSceneRestaurant", "getOutCoolTime") => {
                const LR_OH_INNERUPDATE_CMP: u32 = 0x14b83d;
                const LR_OH_TOUCH_BEGAN: u32 = 0x14ca71;
                const LR_OH_PROCESS_TOUCHED: u32 = 0x14cbfd;
                let lr = env.cpu.regs()[14];
                if matches!(lr, LR_OH_INNERUPDATE_CMP | LR_OH_TOUCH_BEGAN | LR_OH_PROCESS_TOUCHED) {
                    env.cpu.regs_mut()[0] = 1;
                    static LOG1_RESTAURANT_COOLDOWN: AtomicBool = AtomicBool::new(false);
                    log_first_then_dbg!(
                        LOG1_RESTAURANT_COOLDOWN,
                        "[MOLECHEAT] 冷却归零:布兰的家 getOutCoolTime 在 OutputHanlder 判定处返回 1(LR {:#x}),领取旗按 1 秒冷却挂出",
                        lr
                    );
                    return true;
                }
                return false;
            }
            // [2026-09-24 第四轮 K13 N-D2-3] 宠物送礼冷却(主村 + 黄金岛的小狗/小龟/浣熊/气球鱼等 Animal)。
            //   根因:冷却由 -[Animal callAnimalSchedule:]@0xdd958(v16@0:4d8)自己算:0xdd9e2 [ObjectData use_cool_down]、
            //   0xdd9f8 [m_npcData lastCoolDownTime]、0xdda28 getCurrentTime,m_remainTime = max(0, use+last−now) 后按它调度
            //   enterGiftMode;不经过上面任何一条臂,开关对宠物无效(岛宠物 use_cool_down 28800~86400,要等 8~24 小时)。
            //   做法:前置把 self.m_npcData(Actor ivar,槽 0xb03d78,现值 +572)的 lastCoolDownTime_(NpcData ivar,槽 0xb03fe4,
            //   现值 +8,double)写成 0.0,再放行真方法 → 算出 m_remainTime=0 立即进送礼状态。偏移一律从槽现读(兼容非脆弱
            //   ivar 修正写回),偏移为 0 或超出实例大小(Animal 692、NpcData 24,objc_meta instanceSize)就什么都不写。
            //   只读写内存,不发消息、不动寄存器。TransAnimal 自带空的 callAnimalSchedule:(0x25e774),运行时类名不同,不会误中。
            //   语义与 Building 臂一致:在宠物创建时生效(进场景/回村/购买/从收纳放出,原版只在 initAnimal 0xdcd14 调它);
            //   0 随 npcs 落进 island_userinfo.dat / 主村 userinfo.dat(cf_fix_residue 不动 0),关掉开关后保持已冷却。
            //   本局领完礼物原版不会重新调度(exitGiftMode: 只写 lastCoolDownTime=now),要再领得重进场景,这是原版节奏,不补调度。
            //   粗筛走 intercept_wants 末尾 [K13] 槽位的 NO_COOLDOWN 门控,没把 Animal 加进 CLASSES。
            ("Animal", "callAnimalSchedule:") => {
                const ANIMAL_INSTANCE_SIZE: u32 = 692;
                const NPCDATA_INSTANCE_SIZE: u32 = 24;
                let recv = env.cpu.regs()[0];
                let off_npc: u32 = env.mem.read(ConstPtr::<u32>::from_bits(0xb03d78));
                // 越界护栏写成 off <= 大小 − 字段宽:槽值若是垃圾(接近 u32::MAX),off + 4 在 debug 构建里会溢出 panic。
                if recv != 0 && off_npc != 0 && off_npc <= ANIMAL_INSTANCE_SIZE - 4 {
                    let npc: u32 = env.mem.read(ConstPtr::<u32>::from_bits(recv + off_npc));
                    let off_last: u32 = env.mem.read(ConstPtr::<u32>::from_bits(0xb03fe4));
                    if npc != 0 && off_last != 0 && off_last <= NPCDATA_INSTANCE_SIZE - 8 {
                        let last_ptr: MutPtr<f64> = Ptr::from_bits(npc + off_last);
                        if env.mem.read(last_ptr) != 0.0 {
                            env.mem.write(last_ptr, 0.0f64);
                            static LOG1_ANIMAL_COOLDOWN: AtomicBool = AtomicBool::new(false);
                            log_first_then_dbg!(
                                LOG1_ANIMAL_COOLDOWN,
                                "[MOLECHEAT] 冷却归零:Animal callAnimalSchedule: 前置清 lastCoolDownTime → 0(宠物立即可送礼)"
                            );
                        }
                    }
                }
                return false;
            }
            ("YaliNpcActor", "checkCooltimeOver") => {
                env.cpu.regs_mut()[0] = 1; // YES — cooldown over
                return true;
            }
            // [2026-09-24 第五轮补挖 M-M3-2] 建筑小游戏(沙滩WC、健身馆等)的游戏冷却当场归零。
            //   根因:上面 Building getLastGameCoolTime 臂只影响快照/面板进度,真正的判定 -[GameRoomState innerupdate:]@0xda3f8 在
            //   0xda504 直接读 ivar lastGameTime_(槽 0xb04368,+28,double),0xda51c 用 now−lastGameTime_ 与 gameDuration_ 比,
            //   够了才 showGameIcon;isReady4Game 读同一个 ivar。开关写着「主村+黄金岛」,本局 12 小时内却一直不出游戏图标,
            //   点开面板进度又按 0 显示「已冷却完」,前后矛盾。
            //   做法:前置把 lastGameTime_ 写成 0.0(与重进场景读档到 0 的效果相同,不需要取 now),原版随即自己出图标;
            //   玩完 setStateGamePlayed@0xdad18 写 now,下一拍再次清零。偏移从槽现读,为 0 或超出实例大小(44)就不写。
            //   跑在 CCScheduler 帧栈上:只读写内存,不发消息、不动寄存器,照旧放行真方法。粗筛走 intercept_wants 末尾的
            //   NO_COOLDOWN 门控 innerupdate:,没把 GameRoomState 加进 CLASSES。
            ("GameRoomState", "innerupdate:") => {
                const GAMEROOMSTATE_INSTANCE_SIZE: u32 = 44;
                let recv = env.cpu.regs()[0];
                let off: u32 = env.mem.read(ConstPtr::<u32>::from_bits(0xb04368));
                if recv != 0 && off != 0 && off <= GAMEROOMSTATE_INSTANCE_SIZE - 8 {
                    let p: MutPtr<f64> = Ptr::from_bits(recv + off);
                    if env.mem.read(p) != 0.0 {
                        env.mem.write(p, 0.0f64);
                        static LOG1_GAMEROOM_COOLDOWN: AtomicBool = AtomicBool::new(false);
                        log_first_then_dbg!(
                            LOG1_GAMEROOM_COOLDOWN,
                            "[MOLECHEAT] 冷却归零:GameRoomState innerupdate: 前置清 lastGameTime → 0(建筑小游戏立即可玩)"
                        );
                    }
                }
                return false;
            }
            // [2026-09-24 第五轮补挖 M-M3-2] 装饰/建筑产出(水上物件每日经验、特殊装饰、小黄鸭等)的产出冷却当场归零。
            //   根因:-[OutputHanlder innerupdate:]@0x14b600 在 0x14b68a 直接读 ivar lastCoolDownTime_(槽 0xb04ba4,+240,double)
            //   判冷却,上面 Building/SpacialObject/YellowDuck getLastCooldownTime 臂只经快照写进存档,本局不生效(退岛重进或在编辑
            //   模式里挪一下才能领,而且每挪一次领一次)。
            //   做法:只处理 objectTarget_(槽 0xb04b9c,+236)的运行时类恰好是 Building / SpacialObject / YellowDuck 的处理器,
            //   与上面 getter 臂同一口径;不碰 NewSceneRestaurant(走 0x14b790 分支按 getOutCoolTime 判,由上面
            //   getOutCoolTime 臂在 LR 0x14b83d/0x14ca71/0x14cbfd 返回 1 处理;不改它的 lastCoolDownTime_,免得经 getLastCooldownTime 把怪值写进餐厅档)。
            //   前置把 lastCoolDownTime_ 写成 0.0;领奖后 -[OutputHanlder onGifFlagTouched] 在 0x14c750 重新调度 innerupdate:,
            //   下一拍再次清零。类名经 isa 在宿主侧读,不发 guest 消息;偏移从槽现读,越界(实例大小 260)就不写。只读写内存。
            ("OutputHanlder", "innerupdate:") => {
                const OUTPUTHANLDER_INSTANCE_SIZE: u32 = 260;
                let recv = env.cpu.regs()[0];
                let off_t: u32 = env.mem.read(ConstPtr::<u32>::from_bits(0xb04b9c));
                let off_c: u32 = env.mem.read(ConstPtr::<u32>::from_bits(0xb04ba4));
                if recv != 0
                    && off_t != 0
                    && off_t <= OUTPUTHANLDER_INSTANCE_SIZE - 4
                    && off_c != 0
                    && off_c <= OUTPUTHANLDER_INSTANCE_SIZE - 8
                {
                    let target: id = env.mem.read(ConstPtr::<id>::from_bits(recv + off_t));
                    if target != nil {
                        let cls = crate::objc::ObjC::read_isa(target, &env.mem);
                        let hit = cls != nil
                            && matches!(
                                env.objc.get_class_name(cls),
                                "Building" | "SpacialObject" | "YellowDuck"
                            );
                        if hit {
                            let p: MutPtr<f64> = Ptr::from_bits(recv + off_c);
                            if env.mem.read(p) != 0.0 {
                                env.mem.write(p, 0.0f64);
                                static LOG1_OUTPUT_COOLDOWN: AtomicBool = AtomicBool::new(false);
                                log_first_then_dbg!(
                                    LOG1_OUTPUT_COOLDOWN,
                                    "[MOLECHEAT] 冷却归零:OutputHanlder innerupdate: 前置清 lastCoolDownTime → 0(装饰/建筑产出立即可领)"
                                );
                            }
                        }
                    }
                }
                return false;
            }
            _ => {}
        }
    }

    false
}
