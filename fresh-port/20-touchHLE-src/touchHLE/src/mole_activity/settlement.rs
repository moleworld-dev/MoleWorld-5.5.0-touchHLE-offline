//! 主村活动与对应的人物或地图只能同时结算。回调里还没有最终主档，先在本局暂存。
//! 主档即将替换时，把旧活动状态、目标主档与新活动状态写进同一份带校验的活动档。
//! 中断后按主档原文决定保留哪一份。无需依据物品数量或余额猜测，也不另留侧档。
use super::{ActState, STATE_FILE};
use crate::fs::{Fs, FsError};
use std::fmt::Write;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Account {
    Map,
    Player,
}

impl Account {
    fn file(self) -> &'static str {
        match self {
            Self::Map => "Documents/map.dat",
            Self::Player => "Documents/userinfo.dat",
        }
    }
}

#[derive(Default)]
pub(crate) struct Journal {
    pending: Vec<(Account, ActState)>,
    // 主档已经成功替换，但清理临时记录时空间不足。重试前不能改写目标文件。
    cleanup: Option<ActState>,
    refresh: Option<Refresh>,
}

// 确认按钮也可能因余额不足而返回，只有实际执行扣款才生成新五格。
enum Refresh {
    Checked(ActState),
    Charged,
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(2 * bytes.len());
    for b in bytes {
        write!(out, "{b:02x}").unwrap();
    }
    out
}

fn prepare(old: &ActState, new: &ActState, kind: Account, bytes: &[u8]) -> String {
    let mut body = old.serialize();
    body.truncate(body.rfind("sum=").unwrap());
    writeln!(
        body,
        "trade={},{},{}",
        kind.file(),
        hex(new.serialize().as_bytes()),
        hex(bytes)
    )
    .unwrap();
    let sum = crate::mole_items::fnv1a(body.as_bytes());
    writeln!(body, "sum={sum:08x}").unwrap();
    body
}

fn resolve(data: &[u8], read: impl FnOnce(&str) -> Option<Vec<u8>>) -> Option<ActState> {
    let old = ActState::parse_checked(data).ok()?;
    let trade = std::str::from_utf8(data)
        .ok()?
        .lines()
        .find_map(|s| s.strip_prefix("trade="))?;
    let (path, pair) = trade.split_once(',')?;
    let (state, target) = pair.split_once(',')?;
    let kind = [Account::Map, Account::Player]
        .into_iter()
        .find(|k| k.file() == path)?;
    let saved = read(kind.file())?;
    if saved.is_empty() || hex(&saved) != target {
        return Some(old);
    }
    let decoded = state
        .as_bytes()
        .chunks(2)
        .map(|c| {
            if c.len() != 2 {
                return None;
            }
            u8::from_str_radix(std::str::from_utf8(c).ok()?, 16).ok()
        })
        .collect::<Option<Vec<u8>>>()?;
    ActState::parse_checked(&decoded).ok()
}

fn save(fs: &mut Fs, text: &str) -> Result<(), FsError> {
    let path = fs.home_directory().join("Documents").join(STATE_FILE);
    fs.write_atomic(path, text.as_bytes())
}

impl Journal {
    pub(super) fn check_refresh(&mut self, fs: &Fs) -> bool {
        let path = fs.home_directory().join("Documents").join(STATE_FILE);
        self.refresh = fs
            .read(path)
            .ok()
            .and_then(|bytes| ActState::parse_checked(&bytes).ok())
            .filter(|st| st.shells.len() == 5)
            .map(Refresh::Checked);
        self.refresh.is_some()
    }

    pub(super) fn charge_refresh(&mut self) -> bool {
        let Some(Refresh::Checked(mut st)) = self.refresh.take() else {
            return false;
        };
        super::refresh_shells(&mut st);
        self.stage(Account::Player, &st);
        self.refresh = Some(Refresh::Charged);
        true
    }

    pub(super) fn take_refresh(&mut self) -> bool {
        matches!(self.refresh.take(), Some(Refresh::Charged))
    }

    pub(super) fn current(&self) -> Option<&ActState> {
        self.pending
            .last()
            .map(|(_, st)| st)
            .or(self.cleanup.as_ref())
    }

    pub(super) fn update(&mut self, st: &ActState) -> bool {
        if let Some((_, latest)) = self.pending.last_mut() {
            *latest = st.clone();
            return true;
        }
        false
    }

    pub(super) fn stage(&mut self, account: Account, state: &ActState) {
        if let Some((kind, latest)) = self.pending.last_mut() {
            if *kind == account {
                *latest = state.clone();
                return;
            }
        }
        self.pending.push((account, state.clone()));
    }

    pub(super) fn compact(&mut self, fs: &mut Fs) -> Result<(), FsError> {
        if let Some(st) = &self.cleanup {
            save(fs, &st.serialize())?;
            self.cleanup = None;
        }
        Ok(())
    }

    pub(crate) fn recover(&mut self, fs: &mut Fs) {
        let path = fs.home_directory().join("Documents").join(STATE_FILE);
        let Ok(data) = fs.read(path) else { return };
        if !data.windows(7).any(|p| p == b"\ntrade=") {
            return;
        }
        if let Some(st) = resolve(&data, |path| fs.read(fs.home_directory().join(path)).ok()) {
            self.cleanup = Some(st);
            log!(
                "[活动结算] 已按主档核对中断的交易，清理成功={}",
                self.compact(fs).is_ok()
            );
        }
    }

    pub(crate) fn write(
        &mut self,
        fs: &mut Fs,
        file: &str,
        bytes: &[u8],
        write: impl FnOnce(&mut Fs) -> Result<(), FsError>,
    ) -> Result<(), FsError> {
        self.compact(fs)?;
        let Some((kind, new)) = self.pending.first() else {
            return write(fs);
        };
        if file != fs.home_directory().join(kind.file()).as_str() {
            // 遇到上次写盘失败后又产生另一类消费，按产生顺序重试，不能先交付后者。
            if self
                .pending
                .iter()
                .skip(1)
                .any(|(k, _)| file == fs.home_directory().join(k.file()).as_str())
            {
                return Err(FsError::AccessDenied);
            }
            return write(fs);
        }
        if bytes.is_empty() {
            return Err(FsError::AccessDenied);
        }
        let path = fs.home_directory().join("Documents").join(STATE_FILE);
        // 首次活动允许从空账本开始。只有本次会话已原样备份的同一份坏档
        // 才能按默认值处理，读取失败不能当缺档。
        let old = if fs.exists(&path) {
            let prev = fs.read(&path).map_err(|_| FsError::AccessDenied)?;
            match ActState::parse_checked(&prev) {
                Ok(old) => old,
                Err(_)
                    if super::ACT_CORRUPT_BACKED.load(super::O)
                        == (1u64 << 32) | u64::from(crate::mole_items::fnv1a(&prev)) =>
                {
                    ActState::default()
                }
                Err(_) => return Err(FsError::AccessDenied),
            }
        } else {
            ActState::default()
        };
        save(fs, &prepare(&old, new, *kind, bytes))?;
        write(fs)?;
        let (kind, state) = self.pending.remove(0);
        self.cleanup = Some(state);
        log!(
            "[活动结算] {:?} 已保存，清理成功={}",
            kind,
            self.compact(fs).is_ok()
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refresh_only_once_after_charge() {
        let mut journal = Journal::default();
        let old = ActState {
            pearl: 45,
            dug: 27,
            shells: vec![(1, 100); 5],
            ..Default::default()
        };
        journal.refresh = Some(Refresh::Checked(old.clone()));
        assert!(journal.current().is_none());
        assert!(!journal.take_refresh());
        assert!(!journal.charge_refresh());
        journal.refresh = Some(Refresh::Checked(old));
        assert!(journal.charge_refresh());
        assert!(journal.take_refresh());
        assert!(!journal.take_refresh());
        let st = journal.current().unwrap();
        assert_eq!((st.pearl, st.dug, st.shells.len()), (45, 27, 5));
        assert!(st
            .shells
            .iter()
            .all(|&(ty, ts)| (1..=4).contains(&ty) && ts == 0));
        assert_eq!(journal.pending[0].0, Account::Player);
    }

    #[test]
    fn interrupted_before_and_after_main_replace() {
        let old = ActState {
            pearl: 200,
            ..Default::default()
        };
        for kind in [Account::Map, Account::Player] {
            let new = ActState {
                pearl: if kind == Account::Map { 190 } else { 201 },
                ..old.clone()
            };
            let record = prepare(&old, &new, kind, b"new");
            assert_eq!(
                resolve(record.as_bytes(), |_| Some(b"old".to_vec()))
                    .unwrap()
                    .pearl,
                200
            );
            assert_eq!(
                resolve(record.as_bytes(), |file| {
                    assert_eq!(file, kind.file());
                    Some(b"new".to_vec())
                })
                .unwrap()
                .pearl,
                new.pearl
            );
            assert!(resolve(record.as_bytes(), |_| None).is_none());
            assert!(resolve(&record.as_bytes()[..record.len() - 4], |_| Some(
                b"new".to_vec()
            ))
            .is_none());
        }
    }
}
