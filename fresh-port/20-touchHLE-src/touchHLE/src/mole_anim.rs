/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! [2026-12-24 第二十轮] 角色、动物、建筑的动画:画面没变就不重画。
//!
//! 每帧 `-[AnimManager updateTick:]`(0x20f9b0)对每个动画发 `-[AnimPlayer render]`(0x20f2f4)→
//! `-[ASprite PaintAFrame:…]`(0x20c894):把承载精灵的子节点全部拆掉,再给这一帧的每张小图新建一个 CCSprite 挂回去。
//! 动画每秒只换十来次画面,其余帧拆掉的和建出来的一模一样。老存档的村里每帧为此新建、销毁七十来个精灵,
//! 占全部消息的将近一半。
//!
//! 做法:真方法照常跑,跑完把「输入 + 画出来的结果」记成摘要;下次重画前再算一遍,完全相同才跳过。
//! 结果也算在内,所以别处动过这些精灵(染色、挪位置、拆子节点)时摘要对不上,照原版重画一遍覆盖回去。
//! 不跳帧、不限速,画面和原版逐帧一致。MOLE_ANIM_CHECK=1 时该跳过的也照画,再核对前后是否相同。

use crate::mem::{ConstPtr, Ptr};
use crate::objc::id;
use crate::Environment;
use rustc_hash::FxHashMap;
use std::cell::RefCell;
use std::sync::OnceLock;

// 游戏类的成员偏移(5.5.0)。
/// AnimPlayer:posX、posY、curFlags、sprite、curAnim、curFrame、m_BatchNode、m_parent。
const PLAYER_WORDS: [u32; 8] = [8, 12, 16, 20, 24, 28, 60, 64];
const PLAYER_PAUSE: u32 = 4;
const PLAYER_ANIM: u32 = 24;
const PLAYER_NEED_CLEAR: u32 = 41;
const PLAYER_PARENT: u32 = 64;
/// 为真时只换承载精灵自己的显示帧(NPC、摩尔),为假时重建子节点(建筑、装饰、动物)。
const PLAYER_FRAME_ONLY: u32 = 68;
/// 承载精灵里被重画读取的量:缩放、透明度和颜色、未修正颜色、翻转。
const PARENT_WORDS: [u32; 4] = [8, 12, 420, 424];
const SPRITE_FLIPS: u32 = 428;
/// 只换显示帧时写在承载精灵上的结果:位置、尺寸、贴图、贴图区域、修剪偏移、拉伸标志。
const FRAME_WORDS: [u32; 13] = [16, 20, 64, 68, 264, 288, 292, 296, 300, 304, 316, 320, 456];
/// 新建的子精灵的样子:旋转、缩放、位置、斜切、可见、锚点、尺寸、层级、自己的子节点、父节点、所属批、混合、贴图、
/// 贴图区域、透明度和颜色、拉伸标志。
const CHILD_WORDS: [u32; 29] = [
    4, 8, 12, 16, 20, 32, 36, 40, 52, 56, 64, 68, 204, 208, 212, 244, 256, 260, 264, 288, 292, 296,
    300, 304, 316, 320, 420, 424, 456,
];
const NODE_CHILDREN: u32 = 208;
const ARRAY_DATA: u32 = 4;
/// (_OBJC_IVAR_ 变量地址, 上面用的偏移):真正的偏移以运行时为准,有一个对不上就整个不启用。
/// AnimPlayer.m_parent / isModuleCacheFrame、CCNode.position_ / children_ / parent_、CCSprite.texture_ / opacity_ / flipX_ /
/// isStrechTexel_、CCArray.data。
const LAYOUT: [(u32, u32); 10] = [
    (0xb05c34, PLAYER_PARENT),
    (0xb05c30, PLAYER_FRAME_ONLY),
    (0xb06ea8, 16),
    (0xb06ee4, NODE_CHILDREN),
    (0xb06eec, 212),
    (0xb07128, 264),
    (0xb070d8, 420),
    (0xb070ec, SPRITE_FLIPS),
    (0xb0711c, 456),
    (0xb073d8, ARRAY_DATA),
];

thread_local! {
    /// AnimPlayer 指针 → 上次画完时的摘要。
    static DRAWN: RefCell<FxHashMap<u32, u64>> = RefCell::new(FxHashMap::default());
}

fn check_mode() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("MOLE_ANIM_CHECK").is_ok_and(|v| v == "1"))
}

struct Digest(u64);
impl Digest {
    fn add(&mut self, word: u32) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(word)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    fn add_words(&mut self, env: &Environment, base: u32, offsets: &[u32]) {
        for &offset in offsets {
            self.add(word(env, base + offset));
        }
    }
}

fn word(env: &Environment, addr: u32) -> u32 {
    env.mem.read(ConstPtr::<u32>::from_bits(addr))
}
fn byte(env: &Environment, addr: u32) -> u8 {
    env.mem.read(ConstPtr::<u8>::from_bits(addr))
}
/// 承载精灵是 AnimPlayer 不持有的弱引用,读它之前先确认还活着。
fn is_live(env: &Environment, object: u32) -> bool {
    env.objc.get_host_object(Ptr::from_bits(object)).is_some()
}

fn layout_matches(env: &Environment) -> bool {
    static MATCHES: OnceLock<bool> = OnceLock::new();
    *MATCHES.get_or_init(|| {
        let matches = LAYOUT
            .iter()
            .all(|&(slot, offset)| word(env, slot) == offset);
        if !matches {
            log!("[动画] 成员偏移和预期不同,不跳过重画");
        }
        matches
    })
}

/// 这个动画此刻的「输入 + 结果」。None = 真方法会提前返回,或者重画不是「先清空再画」,不能跳过。
fn digest(env: &Environment, player: id, with_child_pointers: bool) -> Option<u64> {
    if !layout_matches(env) {
        return None;
    }
    let player = player.to_bits();
    let parent = word(env, player + PLAYER_PARENT);
    let frame_only = byte(env, player + PLAYER_FRAME_ONLY) != 0;
    if byte(env, player + PLAYER_PAUSE) != 0
        || (word(env, player + PLAYER_ANIM) as i32) < 0
        || !(frame_only || byte(env, player + PLAYER_NEED_CLEAR) != 0)
        || parent == 0
        || !is_live(env, parent)
    {
        return None;
    }
    let mut digest = Digest(u64::from(frame_only));
    digest.add_words(env, player, &PLAYER_WORDS);
    digest.add_words(env, parent, &PARENT_WORDS);
    digest.add(word(env, parent + SPRITE_FLIPS) & 0xffff);
    if frame_only {
        digest.add_words(env, parent, &FRAME_WORDS);
        return Some(digest.0);
    }
    let children = word(env, parent + NODE_CHILDREN);
    if children == 0 || !is_live(env, children) {
        return None;
    }
    // CCArray.data → { num, max, arr }
    let data = word(env, children + ARRAY_DATA);
    if data == 0 {
        return None;
    }
    let count = word(env, data);
    let items = word(env, data + 8);
    digest.add(count);
    for i in 0..count {
        let child = word(env, items + i * 4);
        if with_child_pointers {
            digest.add(child);
        }
        digest.add_words(env, child, &CHILD_WORDS);
        digest.add(word(env, child + SPRITE_FLIPS) & 0xffff);
    }
    Some(digest.0)
}

/// 代替直接执行 `-[AnimPlayer render]`(见 objc/messages.rs):画面还是上次画完的样子就跳过,否则执行 `real`(真方法)。
pub fn render(env: &mut Environment, player: id, real: impl FnOnce(&mut Environment)) {
    let key = player.to_bits();
    let now = digest(env, player, true);
    let unchanged = now.is_some() && DRAWN.with(|d| d.borrow().get(&key).copied()) == now;
    if unchanged && !check_mode() {
        return;
    }
    let before = unchanged.then(|| digest(env, player, false));
    real(env);
    if before.is_some_and(|before| before != digest(env, player, false)) {
        log!("[动画] 自检不符:{:?} 重画前后不同", player);
    }
    let now = digest(env, player, true);
    DRAWN.with(|d| {
        let mut d = d.borrow_mut();
        if d.len() >= 4096 {
            // 早已释放的动画留下的条目;清掉只是各自多画一次。
            d.clear();
        }
        match now {
            Some(now) => d.insert(key, now),
            None => d.remove(&key),
        };
    });
}
