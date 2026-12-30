//! 海王贝的冷却和抽奖结果由同一次活动存档提交。只在玩家确认摆放到地图写完
//! 这一段临时记录目标地图。重开时比对整份文件，不能用同款物品的数量推断是否已领。
use super::{read_ivar_u32, ActState, STATE_FILE};
use crate::fs::{Fs, FsError};
use crate::mole_items::is_kind_of;
use crate::objc::id;
use crate::{msg, Environment};
use std::fmt::Write;
use std::time::{Duration, Instant};

const MAP: &str = "Documents/map.dat";

// 由原版 generateRandomRewardId 选择，仅读取面板本次已经抽中的编号。
fn valid(object: u32) -> bool {
    matches!(
        object,
        31167 | 31169 | 31171 | 31175 | 31177 | 31178 | 31180
    )
}

pub(super) fn drawn(env: &mut Environment, nm: id) -> Option<u32> {
    let layer: id = msg![env; nm seabedSeekingTreasureActivityResponder];
    if !is_kind_of(env, layer, "SeabedSeekingTreasureMainLayer") {
        return None;
    }
    let panel = crate::mem::Ptr::from_bits(read_ivar_u32(env, layer, 0xb06bc0)?);
    if !is_kind_of(env, panel, "GetItemRewardFromHaiwangLayer") {
        return None;
    }
    let object = read_ivar_u32(env, panel, 0xb0884c)?;
    valid(object).then_some(object)
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Gift {
    pub(super) object: u32,
    target: String,
}

impl Gift {
    pub(super) fn new(object: u32) -> Self {
        Self {
            object,
            target: String::new(),
        }
    }

    pub(super) fn parse(value: &str) -> Option<Self> {
        let (object, target) = value.split_once(',')?;
        let object = object.parse().ok()?;
        if !valid(object) || target.len() % 2 != 0 || !target.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        Some(Self {
            object,
            target: target.to_owned(),
        })
    }

    pub(super) fn append(&self, text: &mut String) {
        writeln!(text, "haiwang={},{}", self.object, self.target).unwrap();
    }

    fn prepare(&mut self, bytes: &[u8]) {
        self.target.clear();
        self.target.reserve(bytes.len() * 2);
        for b in bytes {
            write!(self.target, "{b:02x}").unwrap();
        }
    }

    fn committed(&self, bytes: &[u8]) -> bool {
        !bytes.is_empty()
            && self.target.len() == 2 * bytes.len()
            && bytes
                .iter()
                .zip(self.target.as_bytes().chunks_exact(2))
                .all(|(&byte, pair)| {
                    std::str::from_utf8(pair)
                        .ok()
                        .and_then(|s| u8::from_str_radix(s, 16).ok())
                        == Some(byte)
                })
    }
}

#[derive(Default, Clone, Copy)]
pub(crate) enum Journal {
    #[default]
    Unloaded,
    Idle,
    Waiting(u32),
    Retry(u32, Instant),
    Holding(u32),
    Confirmed(u32),
    Cleanup(u32),
}

fn read(fs: &Fs) -> Option<ActState> {
    let path = fs.home_directory().join("Documents").join(STATE_FILE);
    let bytes = fs.read(path).ok()?;
    ActState::parse_checked(&bytes).ok()
}

fn store(fs: &mut Fs, st: &ActState) -> Result<(), FsError> {
    let path = fs.home_directory().join("Documents").join(STATE_FILE);
    fs.write_atomic(path, st.serialize().as_bytes())
}

impl Journal {
    fn load(&mut self, fs: &mut Fs) -> Result<(), FsError> {
        if !matches!(self, Self::Unloaded) {
            return Ok(());
        }
        let Some(mut st) = read(fs).filter(|s| s.haiwang.is_some()) else {
            *self = Self::Idle;
            return Ok(());
        };
        let gift = st.haiwang.as_mut().unwrap();
        let object = gift.object;
        if !gift.target.is_empty() {
            let map = fs
                .read(fs.home_directory().join(MAP))
                .map_err(|_| FsError::AccessDenied)?;
            if gift.committed(&map) {
                st.haiwang = None;
            } else {
                gift.target.clear();
            }
            store(fs, &st)?;
        }
        *self = if st.haiwang.is_some() {
            Self::Waiting(object)
        } else {
            Self::Idle
        };
        Ok(())
    }

    pub(crate) fn enter(&mut self, fs: &mut Fs) {
        if self.load(fs).is_err() {
            log!("[海王贝] 尚不能核实上次地图写入，暂不发奖");
        }
        if let Self::Waiting(object) = *self {
            *self = Self::Retry(object, Instant::now() + Duration::from_secs(1));
        }
    }

    pub(crate) fn due(&self) -> bool {
        matches!(self, Self::Retry(_, at) if Instant::now() >= *at)
    }

    fn clear(&mut self, fs: &mut Fs, object: u32) -> Result<(), FsError> {
        *self = Self::Cleanup(object);
        let mut st = read(fs).ok_or(FsError::AccessDenied)?;
        if st.haiwang.as_ref().is_some_and(|g| g.object == object) {
            st.haiwang = None;
            store(fs, &st)?;
        }
        *self = Self::Idle;
        Ok(())
    }

    pub(crate) fn write_map(
        &mut self,
        fs: &mut Fs,
        file: &str,
        bytes: &[u8],
        write: impl FnOnce(&mut Fs) -> Result<(), FsError>,
    ) -> Result<(), FsError> {
        if matches!(
            self,
            Self::Idle | Self::Holding(_) | Self::Waiting(_) | Self::Retry(..)
        ) || file != fs.home_directory().join(MAP).as_str()
        {
            return write(fs);
        }
        self.load(fs)?;
        if let Self::Cleanup(object) = *self {
            self.clear(fs, object)?;
        }
        let Self::Confirmed(object) = *self else {
            return write(fs);
        };
        let mut st = read(fs).ok_or(FsError::AccessDenied)?;
        let gift = st
            .haiwang
            .as_mut()
            .filter(|g| g.object == object && !bytes.is_empty())
            .ok_or(FsError::AccessDenied)?;
        gift.prepare(bytes);
        store(fs, &st)?;
        write(fs)?;
        if self.clear(fs, object).is_err() {
            log!("[海王贝] 地图已保存，下次写盘前清理待领记录");
        }
        Ok(())
    }
}

// 只有游戏原本确认摆放的调用点才算入账。点红色按钮或打开确认框不算放弃。
pub(super) fn observe(env: &mut Environment, class: &str, sel: &str) {
    let Journal::Holding(object) = env.haiwang else {
        return;
    };
    match (class, sel) {
        ("VillageMenuLayer", "activityGiftNum") if env.cpu.regs()[14] & !1 == 0x50c2e => {
            env.haiwang = Journal::Confirmed(object);
            crate::mole_items::request_local_save_soon();
        }
        ("EditMenuLayer", "onCancelActivityGift") => {
            if env.haiwang.clear(&mut env.fs, object).is_err() {
                log!("[海王贝] 放弃记录暂未写入");
            }
        }
        _ => {}
    }
}

pub(crate) fn resume(env: &mut Environment) {
    let Journal::Retry(object, _) = env.haiwang else {
        return;
    };
    env.haiwang = Journal::Retry(object, Instant::now() + Duration::from_millis(500));
    let Some(ui) = crate::mole_items::reward_ui(env) else {
        return;
    };
    let gd = super::singleton(env, "GameData", "sharedInstance");
    if gd == crate::objc::nil {
        return;
    }
    env.haiwang = Journal::Holding(object);
    // 与原版奖励面板点击后使用相同入口，数量为一，沿用活动物件的摆放和放弃确认。
    let _: () = msg![env; ui initActivityGiftNum:1i32];
    let _: () = msg![env; ui onAddActivityGiftToMap:(object as i32)];
    let _: () = msg![env; gd setIsGetDigHaiwangShellReward:1u8];
    log!("[海王贝] 继续摆放 {}", object);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_and_committing_gifts_round_trip() {
        let mut st = ActState::default();
        let mut gift = Gift::new(31180);
        assert!(!gift.committed(&[]));
        for step in 0..2 {
            if step == 1 {
                gift.prepare(&[0, 255, 7]);
            }
            st.haiwang = Some(gift.clone());
            let restored = ActState::parse_checked(st.serialize().as_bytes()).unwrap();
            assert_eq!(restored.haiwang.as_ref(), Some(&gift));
            assert_eq!(gift.committed(&[0, 255, 7]), step == 1);
            assert!(!gift.committed(&[0, 255]));
            assert!(!gift.committed(&[0, 255, 8]));
        }
        assert!(Gift::parse("701,").is_none());
        assert!(Gift::parse("31180,abc").is_none());
        assert!(Gift::parse("31180,zz").is_none());
        assert!(ActState::parse_checked(b"v=1\npearl=4\n")
            .unwrap()
            .haiwang
            .is_none());
    }
}
