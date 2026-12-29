//! 占卜屋中断续领。游戏从数组末端发奖，交到手上就移出数组，
//! 所以按领取顺序另存原始奖品，直到确认写入对应存档或明确放弃。
//! 人物和地图分别写盘。每次写盘前先记本次要消掉的奖品和目标文件的完整新内容。
//! 若进程在两次原子替换之间退出，重启按文件实际内容裁决，不靠同款数量、余额或时间猜测。
use super::{fnv1a, is_kind_of, process_ms, refuse_if_popup_open, scene_and_mode, shared};
use crate::fs::{Fs, FsError, GuestPath};
use crate::mem::Ptr;
use crate::objc::{id, nil, release};
use crate::{msg, Environment};

const FILE: &str = "Documents/mole_divine.dat";
const MAP: &str = "Documents/map.dat";
const USER: &str = "Documents/userinfo.dat";
const MAX: usize = 5;
const MAGIC: &[u8] = b"MWD1";

#[derive(Clone, Copy, PartialEq, Debug)]
struct Reward {
    object: u32,
    count: u32,
}
impl Reward {
    fn numeric(self) -> bool {
        matches!(self.object, 701 | 702)
    }
    fn valid(self) -> bool {
        crate::mole_activity::is_divine_reward(self.object, self.count)
    }
}

// 只在这一局中暂存已执行、尚未写盘的标记。重开时以实际文件为准。
#[derive(Default)]
pub(crate) struct Journal {
    loaded: bool,
    rewards: Vec<Reward>,
    applied: u8,
    // 进村前只裁决存档，不调游戏代码。
    resume: Resume,
    drawing: bool,
    // 主档已提交但尚未清掉写入意图，后续改写主档前要先完成收尾。
    compact: bool,
}

#[derive(Default)]
enum Resume {
    #[default]
    Idle,
    WaitForVillage,
    At(u64),
}

// 低位对应最先发的奖品。普通记录只含列表，提交中额外附上同一份档涉及的位和目标内容。
fn encode(rewards: &[Reward], mask: u8, target: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(10 + 8 * rewards.len() + target.len());
    bytes.extend(MAGIC);
    bytes.push(rewards.len() as u8);
    bytes.push(mask);
    for item in rewards {
        bytes.extend(item.object.to_le_bytes());
        bytes.extend(item.count.to_le_bytes());
    }
    bytes.extend(target);
    bytes.extend(fnv1a(&bytes).to_le_bytes());
    bytes
}

fn decode(bytes: &[u8]) -> Option<(Vec<Reward>, u8, &[u8])> {
    let (body, sum) = bytes.split_at_checked(bytes.len().checked_sub(4)?)?;
    if !body.starts_with(MAGIC) || fnv1a(body).to_le_bytes() != sum {
        return None;
    }
    let n = *body.get(4)? as usize;
    let mask = *body.get(5)?;
    if n > MAX || mask >> n != 0 {
        return None;
    }
    let (entries, target) = body.get(6..)?.split_at_checked(8 * n)?;
    if (mask == 0) != target.is_empty() {
        return None;
    }
    let mut rewards = Vec::new();
    for entry in entries.chunks_exact(8) {
        let item = Reward {
            object: u32::from_le_bytes(entry[..4].try_into().ok()?),
            count: u32::from_le_bytes(entry[4..].try_into().ok()?),
        };
        if !item.valid() {
            return None;
        }
        rewards.push(item);
    }
    if file_mask(&rewards, mask, true) != 0 && file_mask(&rewards, mask, false) != 0 {
        return None;
    }
    Some((rewards, mask, target))
}

fn file_mask(rewards: &[Reward], applied: u8, numeric: bool) -> u8 {
    rewards.iter().enumerate().fold(0, |mask, (i, r)| {
        if r.numeric() == numeric {
            mask | (applied & (1 << i))
        } else {
            mask
        }
    })
}

impl Journal {
    fn load(&mut self, fs: &mut Fs) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        let path = fs.home_directory().join(FILE);
        if !fs.is_file(&path) {
            return;
        }
        let Ok(bytes) = fs.read(&path) else {
            log!("[占卜] 无法读取待领奖品，未发放");
            return;
        };
        let Some((rewards, mask, target)) = decode(&bytes) else {
            log!("[占卜] 待领奖品文件无效，未发放");
            return;
        };
        self.rewards = rewards;
        if mask != 0 {
            let name = if file_mask(&self.rewards, mask, true) != 0 {
                USER
            } else {
                MAP
            };
            let Ok(saved) = fs.read(fs.home_directory().join(name)) else {
                self.rewards.clear();
                log!("[占卜] 缺少对应存档，无法确认上次写盘，未发放");
                return;
            };
            if saved == target {
                self.remove(mask);
            }
            self.compact = self.persist(fs).is_err();
        }
        if !self.rewards.is_empty() {
            self.resume = Resume::WaitForVillage;
        }
    }

    fn persist(&self, fs: &mut Fs) -> Result<(), FsError> {
        let path = fs.home_directory().join(FILE);
        fs.write_atomic(path, &encode(&self.rewards, 0, &[]))
    }

    fn remove(&mut self, mask: u8) {
        // 人物已存、地图未存时，中间的数值会先出队。同步移动尚未写盘的标记。
        let mut remaining = 0;
        let mut applied = 0;
        for i in 0..self.rewards.len() {
            if mask & (1 << i) == 0 {
                self.rewards[remaining] = self.rewards[i];
                applied |= ((self.applied >> i) & 1) << remaining;
                remaining += 1;
            }
        }
        self.rewards.truncate(remaining);
        self.applied = applied;
    }

    pub(crate) fn write_save(
        &mut self,
        fs: &mut Fs,
        file: &str,
        bytes: &[u8],
        atomic: bool,
    ) -> Result<(), FsError> {
        let path = GuestPath::new(file);
        let normal = |fs: &mut Fs| {
            if atomic {
                fs.write_atomic(path, bytes)
            } else {
                fs.write(path, bytes)
            }
        };
        let numeric = file.ends_with(USER);
        if file
            != fs
                .home_directory()
                .join(if numeric { USER } else { MAP })
                .as_str()
        {
            return normal(fs);
        }
        self.load(fs);
        if self.compact {
            self.persist(fs)?;
            self.compact = false;
        }
        let mask = file_mask(&self.rewards, self.applied, numeric);
        if mask == 0 {
            return normal(fs);
        }
        if bytes.is_empty() {
            return Err(FsError::AccessDenied);
        }
        let journal = fs.home_directory().join(FILE);
        fs.write_atomic(journal, &encode(&self.rewards, mask, bytes))?;
        self.compact = true;
        fs.write_atomic(path, bytes)?;
        self.remove(mask);
        self.compact = self.persist(fs).is_err();
        log!(
            "[占卜] {}已写入，待领 {} 件",
            if numeric { "人物" } else { "地图" },
            self.rewards.len()
        );
        Ok(())
    }

    pub(super) fn due(&self) -> bool {
        matches!(self.resume, Resume::At(at) if process_ms() >= at)
    }
}

fn gift(env: &mut Environment, obj: id) -> Option<Reward> {
    if !is_kind_of(env, obj, "DivineObject") {
        return None;
    }
    let object: u32 = msg![env; obj objectId];
    let count: u32 = msg![env; obj num];
    let r = Reward { object, count };
    r.valid().then_some(r)
}

fn list(env: &mut Environment, array: id) -> Option<Vec<Reward>> {
    let n: u32 = msg![env; array count];
    if !(1..=MAX as u32).contains(&n) {
        return None;
    }
    (0..n)
        .rev()
        .map(|i| {
            let object: id = msg![env; array objectAtIndex:i];
            gift(env, object)
        })
        .collect()
}

pub(super) fn observe(env: &mut Environment, class: &str, sel: &str) {
    let regs = env.cpu.regs();
    let (arg, num, lr) = (regs[2], regs[3], regs[14] & !1);
    let mut save = false;
    match (class, sel) {
        // 奖品正式进入水晶球；滚动预览不进队列。中断后直接接续已抽出的奖励。
        ("DivineGame", "showRewardOnTheCrystal:") => {
            let Some(r) = gift(env, Ptr::from_bits(arg)) else {
                return;
            };
            let j = &mut env.divine;
            if !matches!(j.resume, Resume::Idle) || j.rewards.len() >= MAX {
                return;
            }
            j.drawing = true;
            j.rewards.insert(0, r);
            j.applied <<= 1;
            save = true;
        }
        ("VillageMenuLayer", "setDivineRewardsList:") if lr == 0x2181de => {
            let Some(items) = list(env, Ptr::from_bits(arg)) else {
                return;
            };
            let j = &mut env.divine;
            j.drawing = false;
            if j.rewards != items && matches!(j.resume, Resume::Idle) && j.applied == 0 {
                j.rewards = items;
                save = true;
            }
        }
        // 在占卜屋通过原版放弃确认退出。正常拿走全部会先调用 setDivineRewardsList:。
        ("DivineGame", "exitGame") if env.divine.drawing => {
            env.divine.drawing = false;
            env.divine.rewards.clear();
            env.divine.applied = 0;
            save = true;
        }
        // addInvisibleReward: 内部可能已经写人物档，必须在进入它之前标记。
        ("WrapperManager", "addInvisibleReward:num:") if lr == 0x62dc8 => {
            let j = &mut env.divine;
            let i = j.applied.trailing_ones() as usize;
            if j.rewards
                .get(i)
                .is_some_and(|r| r.numeric() && (r.object, r.count) == (arg, num))
            {
                j.applied |= 1 << i;
            }
        }
        // 这两个调用点分别在 finishBuild: 和明确放弃当前物件之后。
        ("VillageMenuLayer", "isDivineGoodsArrayEmpty") if matches!(lr, 0x504e2 | 0x537f0) => {
            let j = &mut env.divine;
            let i = j.applied.trailing_ones() as usize;
            if j.rewards.get(i).is_some_and(|r| !r.numeric()) {
                if lr == 0x504e2 {
                    j.applied |= 1 << i;
                } else {
                    j.remove(1 << i);
                    save = true;
                }
            }
        }
        _ => {}
    }
    if save && env.divine.persist(&mut env.fs).is_err() {
        log!("[占卜] 未能保存待领奖品");
    }
}

pub(super) fn enter(env: &mut Environment) {
    env.divine.load(&mut env.fs);
    if !matches!(env.divine.resume, Resume::Idle) {
        env.divine.resume = Resume::At(process_ms() + 1000);
    }
}

pub(super) fn resume(env: &mut Environment) {
    env.divine.resume = Resume::At(process_ms() + 500);
    if env.options.network_access
        || crate::mole_cheats::island_session_active()
        || scene_and_mode(env) != Some((1, 1))
        || refuse_if_popup_open(env).is_err()
    {
        return;
    }
    let am = shared(env, "ActorManager", "Instance");
    let gm = shared(env, "GameManager", "sharedManager");
    if am == nil || gm == nil {
        return;
    }
    let loading: u8 = msg![env; am m_isLoadMap];
    let mode: i32 = msg![env; gm gameMode];
    if loading != 0 || mode != 1 {
        return;
    }
    let ui: id = msg![env; gm villageUILayer];
    if !is_kind_of(env, ui, "VillageMenuLayer") {
        return;
    }
    let menu = shared(env, "EditMenuLayer", "sharedInstance");
    if menu == nil {
        return;
    }
    let items = env.divine.rewards.clone();
    let array = shared(env, "NSMutableArray", "array");
    if array == nil {
        return;
    }
    for r in items.iter().rev() {
        let item = shared(env, "DivineObject", "alloc");
        if item == nil {
            return;
        }
        let item: id = msg![env; item init];
        if item == nil {
            return;
        }
        let _: () = msg![env; item setObjectId:(r.object as i32)];
        let _: () = msg![env; item setNum:(r.count as i32)];
        let _: () = msg![env; array addObject:item];
        release(env, item);
    }
    // 先清本局待恢复标记，避免重入。原版持有数组内容，原有发奖和摆放流程继续执行。
    env.divine.resume = Resume::Idle;
    let _: () = msg![env; menu setIsDivineGoods:1u8];
    let _: () = msg![env; ui setDivineRewardsList:array];
    log!("[占卜] 恢复 {} 件待领奖品", items.len());
    let _: () = msg![env; ui onAddAllDivineGifts];
}

#[cfg(test)]
mod tests {
    use super::*;
    const TOWER: Reward = Reward {
        object: 16046,
        count: 1,
    };
    const XP: Reward = Reward {
        object: 702,
        count: 5000,
    };

    #[test]
    fn same_items_survive_separate_saves() {
        let mut j = Journal {
            rewards: vec![TOWER, XP, TOWER],
            applied: 3,
            ..Default::default()
        };
        let numeric = file_mask(&j.rewards, j.applied, true);
        assert_eq!(numeric, 2);
        j.remove(numeric);
        assert_eq!(j.rewards, [TOWER, TOWER]);
        let map = file_mask(&j.rewards, j.applied, false);
        assert_eq!(map, 1);
        j.remove(map);
        assert_eq!(j.rewards, [TOWER]);
        assert_eq!(j.applied, 0);
    }

    #[test]
    fn journal_rejects_inconsistent_saves() {
        let rewards = [TOWER, XP];
        let bytes = encode(&rewards, 1, b"map");
        let (list, mask, target) = decode(&bytes).unwrap();
        assert_eq!(list, rewards);
        assert_eq!(mask, 1);
        assert_eq!(target, b"map");
        for n in 0..bytes.len() {
            assert!(decode(&bytes[..n]).is_none());
        }
        let mut bad = bytes;
        bad[6] ^= 1;
        assert!(decode(&bad).is_none());
        for mask in [0, 3, 4] {
            assert!(decode(&encode(&rewards, mask, b"map")).is_none());
        }
        assert!(decode(&encode(&rewards, 1, &[])).is_none());
        assert!(decode(&encode(&[TOWER; MAX + 1], 0, &[])).is_none());
        assert!(decode(&encode(&[Reward { count: 2, ..TOWER }], 0, &[])).is_none());
    }
}
