/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! [性能 2026-12-24] 解释器快速循环:按 PC 缓存已译码指令。
//!
//! 起因:`step_one` 每条指令都重新取指(两次边界检查)、判长度、判 SVC / 高地址 / IT 块,再穿过两到四层
//! match 抽字段,实测每条客体指令约 120~150 条宿主指令;而游戏每帧跑的是同一批代码。这里把译码只做一次,
//! 结果按客体地址存进「页」(4 KiB 客体代码 = 2048 个半字槽,每槽 8 字节),以后直接取槽执行。
//!
//! `step_one` 仍是唯一的参考实现,这里不另立语义:
//!  - 冷门编码、访存出错、特殊写法的 IT 块:【不改任何状态】,退回 `step_one` 原样执行那一条,
//!    所以出错时的寄存器、PC、返回值与原来逐位相同。
//!  - ticks 仍是一条指令减一;合并执行的几条按条数减,余量不够就退回逐条执行。
//!  - 单步(`ticks == None`,gdb 用)不经过这里。
//!
//! 失效:与 dynarmic 相同的约定,改写客体代码后必须调用 `invalidate_cache_range`(dyld 改桩、补丁开关、
//! gdb 断点都已经调用)。失效按整页清零;合并指令和 IT 块都不跨页,所以不会残留半截旧译码。

use super::vfp::{neon_modimm, vfp_expand_imm32, vfp_expand_imm64};
use super::{InterpreterCpu, CPSR_THUMB};
use crate::mem::Mem;

/// 这些 PC 永远走 `step_one`:那里对这几处有按 PC 触发的语义钩子(RGBA8888→4444 整段转换、
/// AnimPlayer::updateDt 防死循环),删掉名单钩子就失效。在 `step_one` 里新加按 PC 触发的钩子,必须同时登记到这里。
const STEP_ONLY_PCS: [u32; 3] = [0x002e_7102, 0x0020_f540, 0x0020_f5d2];

/// CPSR 里的 ITSTATE 位。
pub(super) const IT_BITS: u32 = 0x0600_fc00;
const NZCV: u32 = 0xf000_0000;
/// 寄存器表里 s0 的下标:`regs`(16 个)之后紧跟 `extregs`。
const S0: u32 = 16;
/// 访存地址上界。最顶端 128 字节交给 `step_one`,这样一次比较就能保证最长的多寄存器读写也不越界。
const TOP: u32 = 0xffff_ff80;

/// 快速循环为什么停下。
pub(super) enum Exit {
    /// ticks 用完。
    Budget,
    /// PC 处这一条要由 `step_one` 执行(状态已写回,这一条尚未执行、尚未减 ticks)。
    Slow,
    Svc(u32),
}

/// 已译码指令:低 8 位 = [Op],其后三个字节 = a、b、c(多为寄存器号),高 32 位 = 立即数。
type Slot = u64;

/// 操作码。名字末尾的数字 = 指令占几个半字(执行完前进几格)。
#[repr(u8)]
#[rustfmt::skip]
#[allow(dead_code)] // Undecoded 只以「空槽的 0」出现,代码里不构造。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Op {
    // ---- 特殊(0 必须是「未译码」:页清零即失效) ----
    Undecoded, Slow, Cross, Svc, It, Cond2,
    // ---- 写标志 ----
    MovsI1, MovsR1, AddsI1, SubsI1, AddsR1, SubsR1, CmpI1, CmpR1, CmpI2, CmpR2, AddsI2, SubsI2, TstI2,
    LslsI1, LsrsI1, AsrsI1, AndsR1, OrrsR1, EorsR1, TstR1, MulsR1, Dp16S1, DpI2, DpR2, VmrsF2, VcmpSM4,
    VcmpSZM4,
    // ---- 改 PC ----
    B, BFar, Bcc1, Bcc2, BccFar1, BccFar2, Cbz1, Cbnz1, CbzFar1, CbnzFar1, Bl, BlFar, BlxArm, Bx, BlxR1,
    BlxRA2, MovPc1, AddPc2, TbbPc2, TbhPc2, LdrPcI2, LdrPcPost2, LdmPc, PopR7Pc, PopR4R7Pc, PopR4R5R7Pc,
    PopR4To7Pc,
    // ---- 普通:不写标志、不改 PC。只有从 Nop1 起的这一段能出现在 IT 块的非末位 ----
    Nop1, Nop2, MovI1, MovI2, MovR1, MovR2, MovtI2, AddI1, AddI2, AddR1, AddR2, SubR2, RsbI2, AndI2,
    OrrI2, EorI2, AndR2, OrrR2, EorR2, AddLsl2, LslI2, LsrI2, AsrI2, LslR2, LsrR2, AsrR2, Dp16N1, DpNI2,
    DpNR1, DpNR2, Mul2, Mla2, Mls2, Smmla2, Umull2, Smull2, Umlal2, Smlal2, Clz2, Rev1, Rev2, Uxtb1,
    Uxth1, Sxtb1, Sxth1, Uxtb2, Uxth2, Sxtb2, Sxth2, ExtA2, Ubfx2, Sbfx2, Bfi2, Bfc2,
    LdrI1, LdrI2, StrI1, StrI2, LdrbI1, LdrbI2, StrbI1, StrbI2, LdrhI1, LdrhI2, StrhI1, StrhI2,
    LdrsbI2, LdrshI2, LdrR1, StrR1, LdrbR1, StrbR1, LdrhR1, StrhR1, LdrsbR1, LdrshR1, LdrR2, StrR2,
    LdrRS2, StrRS2, LdrbRS2, StrbRS2, LdrhRS2, StrhRS2, LdrsbRS2, LdrshRS2, LdrC1, LdrC2, LdrPost2,
    LdrPre2, StrPost2, StrPre2, LdrbPost2, LdrbPre2, StrbPost2, StrbPre2, Ldrd2, Strd2, PushR7Lr1,
    PushR4R7Lr1, PushR4R5R7Lr1, PushR4To7Lr1, PushHigh2, PopHigh2, Stm1, Stm2, Ldm1, Ldm2,
    MovC4, MovC5, LdrC6, LdrC7, AddPcLdr2,
    VldrS2, VldrD2, VstrS2, VstrD2, VldrSC2, VldrDC2, Vstm2, Vldm2, VstN2, VldN2,
    MovD2, MovDI2, MovDrep2, MovQrep2, MovQ2, VmovDRR2, VmovRRD2, VmrsR2, VmsrR2,
    VaddS2, VsubS2, VmulS2, VnmulS2, VdivS2, VmlaS2, VmlsS2, VnegS2, VabsS2, VsqrtS2,
    VaddD2, VsubD2, VmulD2, VnmulD2, VdivD2, VmlaD2, VmlsD2, VnegD2, VabsD2, VsqrtD2,
    VcmpS2, VcmpSZ2, VcmpD2, VcmpDZ2, CvtSD2, CvtDS2, CvtIS2, CvtUS2, CvtID2, CvtUD2, CvtSI2, CvtSU2,
    CvtDI2, CvtDU2, NaddD2, NsubD2, NmulD2, NaddQ2, NsubQ2, NmulQ2, Nneg2, Nabs2, Ncvt2, Nbit2,
}

const fn mk(op: Op, a: u32, b: u32, c: u32, imm: u32) -> Slot {
    op as u64 | (a as u64) << 8 | (b as u64) << 16 | (c as u64) << 24 | (imm as u64) << 32
}
const SLOW: Slot = mk(Op::Slow, 0, 0, 0, 0);

#[inline(always)]
fn op_of(s: Slot) -> Op {
    // Safety: 槽只由 mk 写入,或为 0(Undecoded)。
    unsafe { std::mem::transmute(s as u8) }
}

/// 条件码 → 16 位掩码:第 i 位 = 「NZCV == i 时条件成立」。
fn cond_mask(cond: u32) -> u32 {
    (0..16).fold(0, |mask, i| {
        let (n, z, c, v) = (i & 8 != 0, i & 4 != 0, i & 2 != 0, i & 1 != 0);
        let base = match cond >> 1 & 7 {
            0 => z,
            1 => c,
            2 => n,
            3 => v,
            4 => c && !z,
            5 => n == v,
            6 => n == v && !z,
            _ => true,
        };
        // 奇数条件是前一个的反面(0xF 除外)
        mask | ((base != (cond & 1 != 0 && cond & 0xf != 0xf)) as u32) << i
    })
}

// ==================== 译码缓存 ====================

const SLOTS: usize = 2048;
/// 页尾多出的哨兵([Op::Cross]):32 位指令可以从最后一个半字开始,执行完会越过页尾一格。
const PAD: usize = 2;
type Page = [Slot; SLOTS + PAD];
/// 缓存页数上限(每页约 16 KiB)。满了就整体清空重来。
const MAX_PAGES: usize = 1024;

pub(super) struct CodeCache {
    /// 下标 = 客体页号 * 2 + 是否 Thumb。16 MiB 只是虚拟地址,碰到的部分才占内存。
    table: Box<[*mut Page; 1 << 21]>,
    /// (表下标, 页)
    pages: Vec<(u32, *mut Page)>,
}

impl CodeCache {
    pub(super) fn new() -> CodeCache {
        CodeCache {
            table: vec![std::ptr::null_mut(); 1 << 21].try_into().unwrap(),
            pages: Vec::new(),
        }
    }

    fn clear(&mut self) {
        for (key, page) in self.pages.drain(..) {
            self.table[key as usize] = std::ptr::null_mut();
            // Safety: 由 page_for 里的 Box::into_raw 得来,只在这里释放。
            drop(unsafe { Box::from_raw(page) });
        }
    }

    /// 给 `target`(位 0 = Thumb)所在的页建缓存;不该缓存的地址返回空指针。
    #[cold]
    #[inline(never)]
    fn page_for(&mut self, target: u32, null: u32) -> *mut Page {
        // 空页取指、跳进栈区的兜底停机、没有按字对齐的 ARM 地址,都由 step_one 处理。
        if (target & !0xfff) < null || target >= 0xe000_0000 || target & 3 == 2 {
            return std::ptr::null_mut();
        }
        if self.pages.len() >= MAX_PAGES {
            self.clear();
        }
        let mut page: Box<Page> = vec![0; SLOTS + PAD].try_into().unwrap();
        page[SLOTS..].fill(mk(Op::Cross, 0, 0, 0, 0));
        let page = Box::into_raw(page);
        let key = target >> 12 << 1 | target & 1;
        self.table[key as usize] = page;
        self.pages.push((key, page));
        page
    }

    /// `[base, base + size)` 的内容变了。32 位指令可能从前一页的最后一个半字开始,所以往前多看 2 字节。
    pub(super) fn invalidate(&mut self, base: u32, size: u32) {
        let first = base.saturating_sub(2) >> 12;
        let last = base.saturating_add(size.saturating_sub(1)) >> 12;
        for &(key, page) in &self.pages {
            if (first..=last).contains(&(key >> 1)) {
                // Safety: `pages` 里的页都还活着。
                unsafe { (&mut *page)[..SLOTS].fill(0) };
            }
        }
    }
}

impl Drop for CodeCache {
    fn drop(&mut self) {
        self.clear();
    }
}

// ==================== 运算小工具 ====================

/// 拼 NZCV。`c`、`v` 为 0 或 1。
#[inline(always)]
fn nzcv(r: u32, c: u32, v: u32) -> u32 {
    r & 1 << 31 | ((r == 0) as u32) << 30 | c << 29 | v << 28
}
/// 只更新 N、Z。
#[inline(always)]
fn nz(f: u32, r: u32) -> u32 {
    f & 0x3000_0000 | nzcv(r, 0, 0)
}
/// 更新 N、Z、C,保留 V。
#[inline(always)]
fn nzc(f: u32, r: u32, c: u32) -> u32 {
    f & 0x1000_0000 | nzcv(r, c, 0)
}
/// (a - b, NZCV)。aarch64 的进位、溢出定义与 ARMv7 相同,直接取宿主标志位。
#[inline(always)]
fn subs(a: u32, b: u32) -> (u32, u32) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        let (r, f): (u32, u64);
        std::arch::asm!("subs {r:w}, {a:w}, {b:w}", "mrs {f}, nzcv", r = lateout(reg) r,
            f = lateout(reg) f, a = in(reg) a, b = in(reg) b, options(pure, nomem, nostack));
        (r, f as u32)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let r = a.wrapping_sub(b);
        (r, nzcv(r, (a >= b) as u32, ((a ^ b) & (a ^ r)) >> 31))
    }
}
#[inline(always)]
fn adds(a: u32, b: u32) -> (u32, u32) {
    let (r, c) = a.overflowing_add(b);
    (r, nzcv(r, c as u32, (!(a ^ b) & (a ^ r)) >> 31))
}
/// VCMP 写进 FPSCR 的 NZCV。
#[inline(always)]
fn fcmp<T: PartialOrd>(a: T, b: T) -> u32 {
    use std::cmp::Ordering::*;
    match a.partial_cmp(&b) {
        Some(Equal) => 0x6000_0000,
        Some(Less) => 0x8000_0000,
        Some(Greater) => 0x2000_0000,
        None => 0x3000_0000,
    }
}
/// 立即数移位(种类 4 = RRX;移位量 0 = 不移、进位不变),返回 (值, 进位)。
#[inline(always)]
fn shift(x: u32, stype: u32, amount: u32, cin: u32) -> (u32, u32) {
    if stype == 4 {
        return (x >> 1 | cin << 31, x & 1);
    }
    let (v, c) = InterpreterCpu::shift_c(x, stype, amount, cin != 0);
    (v, c as u32)
}

// 通用数据处理的操作号:沿用 ARM 编码的 16 种(7 = RSC),外加 Thumb-2 的 ORN。
const AND: u32 = 0;
const EOR: u32 = 1;
const SUB: u32 = 2;
const RSB: u32 = 3;
const ADD: u32 = 4;
const ADC: u32 = 5;
const SBC: u32 = 6;
/// TST、TEQ、CMP、CMN = 8..=11:只写标志,不写寄存器。
const TST: u32 = 8;
const TEQ: u32 = 9;
const CMP: u32 = 10;
const CMN: u32 = 11;
const ORR: u32 = 12;
const MOV: u32 = 13;
const BIC: u32 = 14;
const MVN: u32 = 15;
const ORN: u32 = 16;

fn is_compare(opc: u32) -> bool {
    opc & 0x1c == TST
}

/// 通用数据处理:返回 结果 | 新 NZCV << 32。`sc` 是移位器进位。
#[inline(never)]
fn dp(opc: u32, n: u32, m: u32, sc: u32, f: u32) -> u64 {
    let cin = f >> 29 & 1 != 0;
    let (x, y, cin) = match opc {
        SUB | CMP => (n, !m, true),
        RSB => (!n, m, true),
        ADD | CMN => (n, m, false),
        ADC => (n, m, cin),
        SBC => (n, !m, cin),
        7 => (!n, m, cin),
        _ => {
            let r = match opc {
                AND | TST => n & m,
                EOR | TEQ => n ^ m,
                ORR => n | m,
                MOV => m,
                BIC => n & !m,
                MVN => !m,
                _ => n | !m,
            };
            return r as u64 | (nzc(f, r, sc) as u64) << 32;
        }
    };
    let (r, c, v) = InterpreterCpu::add_with_carry(x, y, cin);
    r as u64 | (nzcv(r, c as u32, v as u32) as u64) << 32
}
/// 16 位数据处理(0x4000~0x43FF)里较少见的几种;返回值同 [dp]。CMN 返回原值,调用者一律写回。
#[inline(never)]
fn dp16(op: u32, x: u32, y: u32, f: u32) -> u64 {
    let c = f >> 29 & 1;
    match op {
        // LSL LSR ASR ROR(移位量在寄存器里)
        2 | 3 | 4 | 7 => {
            let (r, c) = InterpreterCpu::shift_c(x, [0, 1, 2, 0, 0, 3][op as usize - 2], y & 0xff, c != 0);
            r as u64 | (nzc(f, r, c as u32) as u64) << 32
        }
        9 => dp(RSB, y, 0, c, f),
        11 => dp(CMN, x, y, c, f) & NZCV_HIGH | x as u64,
        13 => {
            let r = x.wrapping_mul(y);
            r as u64 | (nz(f, r) as u64) << 32
        }
        _ => {
            let opc = match op {
                0 => AND,
                1 => EOR,
                5 => ADC,
                6 => SBC,
                12 => ORR,
                14 => BIC,
                _ => MVN,
            };
            dp(opc, x, y, c, f)
        }
    }
}
const NZCV_HIGH: u64 = (NZCV as u64) << 32;

/// 扩展指令的取值部分。kind = Thumb-2 编码的 insn[22:20]:0 SXTH、1 UXTH、4 SXTB、5 UXTB。
#[inline(always)]
fn extend(kind: u32, v: u32) -> u32 {
    match kind {
        0 => v as i16 as u32,
        1 => v as u16 as u32,
        4 => v as i8 as u32,
        _ => v as u8 as u32,
    }
}

#[inline(always)]
unsafe fn write<T>(p: *mut u8, v: T) {
    p.cast::<T>().write_unaligned(v)
}

// ==================== 执行 ====================

impl InterpreterCpu {
    /// 从当前状态一直执行,直到 ticks 用完、遇到 SVC,或遇到要交给 `step_one` 的指令。
    /// 调用者保证 `*budget > 0` 且 ITSTATE == 0。
    #[inline(never)]
    pub(super) fn run_fast(&mut self, mem: &mut Mem, budget: &mut u64) -> Exit {
        let me: *mut Self = self;
        // Safety:
        //  - `r` 指向 `regs` 与紧随其后的 `extregs`(repr(C)),共 80 个字;译码器给出的下标都小于 80。
        //  - `m` 是整个 4 GiB 客体空间;每次访存前都检查 null <= 地址 <= TOP,TOP 之上留了 128 字节余量。
        //  - `ip` 只指向 CodeCache 里活着的页;页只在 page_for 里释放,释放后立刻换到新页。
        unsafe {
            let r = me.cast::<u32>();
            let m = mem.direct_memory_access_ptr().cast::<u8>();
            let null = (*me).null_segment_size.max(mem.null_segment_size());
            let span = TOP - null;
            // 状态放在局部变量里,离开时写回:余量、NZCV、CPSR 其余位、当前槽。
            let mut n = *budget;
            let mut f = (*me).cpsr & NZCV;
            let mut cp = (*me).cpsr & !NZCV;
            let mut ip: *mut Slot;
            let mut w: Slot;
            // 客体 PC = (ip - bias) / 4
            let mut bias: u64;
            // 最近一条「条件成立」的 IT 指令的地址
            let mut it_pc = 0;
            // 跳转目标,位 0 = Thumb(与 BX 的约定相同)
            let mut target = *r.add(15) | (cp >> 5 & 1);
            if *r.add(15) & 1 != 0 {
                return Exit::Slow;
            }

            // ---- 槽里的字段、寄存器、内存 ----
            macro_rules! a {
                () => {
                    (w >> 8) as u8 as usize
                };
            }
            macro_rules! b {
                () => {
                    (w >> 16) as u8 as usize
                };
            }
            macro_rules! c {
                () => {
                    (w >> 24) as u8 as usize
                };
            }
            macro_rules! imm {
                () => {
                    (w >> 32) as u32
                };
            }
            macro_rules! pc {
                () => {
                    ((ip as u64).wrapping_sub(bias) >> 2) as u32
                };
            }
            macro_rules! R {
                ($i:expr) => {
                    *r.add($i)
                };
            }
            /// 从寄存器表第 i 个字起读 / 写一个 $t
            macro_rules! get {
                ($t:ty, $i:expr) => {
                    r.add($i).cast::<$t>().read_unaligned()
                };
            }
            macro_rules! put {
                ($t:ty, $i:expr, $v:expr) => {{
                    let v: $t = $v;
                    r.add($i).cast::<$t>().write_unaligned(v)
                }};
            }
            macro_rules! passed {
                ($mask:expr) => {
                    ($mask) >> (f >> 28) & 1 != 0
                };
            }

            // 宿主函数返回后总是停在桩的第二条指令 `bx lr`(ARM 态),直接做掉,省一次查页。
            if target & 1 == 0
                && n > 1
                && (null..0xe000_0000).contains(&target)
                && m.add(target as usize).cast::<u32>().read_unaligned() == 0xe12f_ff1e
            {
                n -= 1;
                target = R!(14);
            }

            let exit = 'run: loop {
                // ---- 跳到 target:查页表 ----
                cp = cp & !CPSR_THUMB | (target & 1) << 5;
                let mut page = (*me).code.table[(target >> 12 << 1 | target & 1) as usize];
                if page.is_null() || target & 3 == 2 {
                    page = (*me).code.page_for(target, null);
                    if page.is_null() {
                        R!(15) = target & !1;
                        break 'run Exit::Slow;
                    }
                }
                bias = (page as u64).wrapping_sub((target & !0xfff) as u64 * 4);
                ip = page.cast::<Slot>().add((target as usize & 0xfff) >> 1);
                w = *ip;

                // ---- 顺序执行 ----
                'exec: loop {
                    /// 这一条交给 step_one。必须在改动任何状态之前用。
                    macro_rules! slow {
                        () => {{
                            R!(15) = pc!();
                            break 'run Exit::Slow;
                        }};
                    }
                    /// 减 1 tick,接着执行 ip 处的指令。
                    macro_rules! go {
                        () => {{
                            n -= 1;
                            if n != 0 {
                                w = *ip;
                                continue 'exec;
                            }
                            R!(15) = pc!();
                            break 'run Exit::Budget;
                        }};
                    }
                    /// 前进 k 个半字。
                    macro_rules! next {
                        ($k:literal) => {{
                            ip = ip.add($k);
                            go!()
                        }};
                    }
                    /// 页内跳转 d 个半字。
                    macro_rules! near {
                        ($d:expr) => {{
                            ip = ip.offset($d as isize);
                            go!()
                        }};
                    }
                    /// 跳到任意地址(位 0 = Thumb)。
                    macro_rules! jump {
                        ($t:expr) => {{
                            target = $t;
                            n -= 1;
                            if n != 0 {
                                continue 'run;
                            }
                            cp = cp & !CPSR_THUMB | (target & 1) << 5;
                            R!(15) = target & !1;
                            break 'run Exit::Budget;
                        }};
                    }
                    /// 客体地址 → 宿主指针;越界就把这一条交给 step_one。
                    macro_rules! at {
                        ($addr:expr) => {{
                            let x: u32 = $addr;
                            if x.wrapping_sub(null) > span {
                                slow!();
                            }
                            m.add(x as usize)
                        }};
                    }
                    macro_rules! ld {
                        ($t:ty, $addr:expr) => {
                            at!($addr).cast::<$t>().read_unaligned()
                        };
                    }
                    macro_rules! st {
                        ($t:ty, $addr:expr, $v:expr) => {
                            write(at!($addr), $v as $t)
                        };
                    }

                    // ---- 常见形状 ----
                    /// 结果写进 a 号寄存器,前进 k 格
                    macro_rules! set {
                        ($k:literal, $v:expr) => {{
                            let v: u32 = $v;
                            R!(a!()) = v;
                            next!($k)
                        }};
                    }
                    /// 同上,(值, NZCV)
                    macro_rules! setf {
                        ($k:literal, $e:expr) => {{
                            let (v, nf) = $e;
                            R!(a!()) = v;
                            f = nf;
                            next!($k)
                        }};
                    }
                    /// 同 set,并更新 N、Z
                    macro_rules! setnz {
                        ($k:literal, $v:expr) => {{
                            let v: u32 = $v;
                            setf!($k, (v, nz(f, v)))
                        }};
                    }
                    macro_rules! store {
                        ($k:literal, $t:ty, $addr:expr) => {{
                            st!($t, $addr, R!(a!()));
                            next!($k)
                        }};
                    }
                    /// 带回写的读 / 写:$ad = 访问地址,$wb = 写回基址的值
                    macro_rules! load_wb {
                        ($t:ty, |$base:ident| $ad:expr) => {{
                            let $base = R!(b!());
                            let v = ld!($t, $ad);
                            R!(b!()) = $base.wrapping_add(imm!());
                            set!(2, v as u32)
                        }};
                    }
                    macro_rules! store_wb {
                        ($t:ty, |$base:ident| $ad:expr) => {{
                            let $base = R!(b!());
                            st!($t, $ad, R!(a!()));
                            R!(b!()) = $base.wrapping_add(imm!());
                            next!(2)
                        }};
                    }
                    /// 三种寻址:b + 立即数、b + c、b + (c << 立即数)
                    macro_rules! bi {
                        () => {
                            R!(b!()).wrapping_add(imm!())
                        };
                    }
                    macro_rules! bc {
                        () => {
                            R!(b!()).wrapping_add(R!(c!()))
                        };
                    }
                    macro_rules! bs {
                        () => {
                            R!(b!()).wrapping_add(R!(c!()).wrapping_shl(imm!()))
                        };
                    }
                    /// 固定寄存器表的 PUSH / POP {…, pc}
                    macro_rules! push {
                        ($k:literal, $($i:literal)+) => {{
                            let v = [$(R!($i)),+];
                            let sp = R!(13).wrapping_sub(v.len() as u32 * 4);
                            write(at!(sp), v);
                            R!(13) = sp;
                            next!($k)
                        }};
                    }
                    macro_rules! pop_pc {
                        ($($i:literal)+) => {{
                            let sp = R!(13);
                            let mut p = at!(sp).cast::<u32>();
                            $(
                                R!($i) = p.read_unaligned();
                                p = p.add(1);
                            )+
                            R!(13) = sp.wrapping_add([$($i),+].len() as u32 * 4 + 4);
                            jump!(p.read_unaligned())
                        }};
                    }
                    /// 把寄存器表 list 逐个 读入 / 写出 到 p 起的内存,返回末尾指针
                    macro_rules! load_list {
                        ($p:expr, $list:expr) => {{
                            let (mut p, mut l): (*mut u32, u32) = ($p.cast(), $list);
                            while l != 0 {
                                R!(l.trailing_zeros() as usize) = p.read_unaligned();
                                p = p.add(1);
                                l &= l - 1;
                            }
                            p
                        }};
                    }
                    macro_rules! store_list {
                        ($p:expr, $list:expr) => {{
                            let (mut p, mut l): (*mut u32, u32) = ($p.cast(), $list);
                            while l != 0 {
                                p.write_unaligned(R!(l.trailing_zeros() as usize));
                                p = p.add(1);
                                l &= l - 1;
                            }
                        }};
                    }
                    /// LDM / STM 的起始地址与回写值。a = 基址,b = 回写 | 递减在前 << 1,c = 字节数
                    macro_rules! ldm_stm {
                        ($k:literal, $go:ident) => {{
                            let base = R!(a!());
                            let down = b!() & 2 != 0;
                            let start = if down { base.wrapping_sub(c!() as u32) } else { base };
                            $go!(at!(start), imm!());
                            if b!() & 1 != 0 {
                                R!(a!()) = if down { start } else { base.wrapping_add(c!() as u32) };
                            }
                            next!($k)
                        }};
                    }
                    /// 浮点三操作数 / 两操作数,结果写进 a
                    macro_rules! fp {
                        ($t:ty, |$x:ident, $y:ident| $e:expr) => {{
                            let ($x, $y) = (get!($t, b!()), get!($t, c!()));
                            put!($t, a!(), $e);
                            next!(2)
                        }};
                        ($t:ty, |$x:ident| $e:expr) => {{
                            let $x = get!($t, b!());
                            put!($t, a!(), $e);
                            next!(2)
                        }};
                    }
                    /// 类型转换:从 b 读 $s,写进 a
                    macro_rules! cvt {
                        ($s:ty => $d:ty) => {{
                            put!($d, a!(), get!($s, b!()) as $d);
                            next!(2)
                        }};
                    }
                    macro_rules! vcmp {
                        ($t:ty, $y:expr) => {{
                            let k = fcmp(get!($t, a!()), $y);
                            (*me).fpscr = (*me).fpscr & !NZCV | k;
                            next!(2)
                        }};
                    }

                    match op_of(w) {
                        // ================ 特殊 ================
                        Op::Undecoded => {
                            decode(m, null, pc!(), cp & CPSR_THUMB != 0, ip);
                            w = *ip;
                            continue 'exec;
                        }
                        Op::Slow => slow!(),
                        Op::Cross => {
                            target = pc!() | (cp >> 5 & 1);
                            continue 'run;
                        }
                        Op::Svc => {
                            n -= 1;
                            R!(15) = pc!().wrapping_add(4);
                            break 'run Exit::Svc(imm!());
                        }
                        // a = 块体半字数,b = 块体条数,imm = 条件掩码。成立就往下走,不成立整块跳过。
                        Op::It => {
                            if n <= b!() as u64 {
                                slow!();
                            }
                            if passed!(imm!()) {
                                it_pc = pc!();
                                next!(1)
                            }
                            ip = ip.add(a!());
                            n -= b!() as u64;
                            next!(1)
                        }
                        // ARM 态带条件的指令:本体译在同一条指令的第二个半字槽里,ip 不动。
                        Op::Cond2 => {
                            if passed!(imm!()) {
                                w = *ip.add(1);
                                continue 'exec;
                            }
                            next!(2)
                        }

                        // ================ 写标志 ================
                        Op::MovsI1 => setnz!(1, imm!()),
                        Op::MovsR1 => setnz!(1, R!(b!())),
                        Op::AddsI1 => setf!(1, adds(R!(b!()), imm!())),
                        Op::AddsI2 => setf!(2, adds(R!(b!()), imm!())),
                        Op::AddsR1 => setf!(1, adds(R!(b!()), R!(c!()))),
                        Op::SubsI1 => setf!(1, subs(R!(b!()), imm!())),
                        Op::SubsI2 => setf!(2, subs(R!(b!()), imm!())),
                        Op::SubsR1 => setf!(1, subs(R!(b!()), R!(c!()))),
                        Op::CmpI1 => {
                            f = subs(R!(b!()), imm!()).1;
                            next!(1)
                        }
                        Op::CmpI2 => {
                            f = subs(R!(b!()), imm!()).1;
                            next!(2)
                        }
                        Op::CmpR1 => {
                            f = subs(R!(b!()), R!(c!())).1;
                            next!(1)
                        }
                        Op::CmpR2 => {
                            f = subs(R!(b!()), R!(c!())).1;
                            next!(2)
                        }
                        Op::TstI2 => {
                            f = nz(f, R!(b!()) & imm!());
                            next!(2)
                        }
                        Op::TstR1 => {
                            f = nz(f, R!(a!()) & R!(b!()));
                            next!(1)
                        }
                        // 移位量 1..=31
                        Op::LslsI1 => {
                            let (x, s) = (R!(b!()), c!() as u32);
                            let v = x.wrapping_shl(s);
                            setf!(1, (v, nzc(f, v, x.wrapping_shr(32 - s) & 1)))
                        }
                        // 移位量 1..=32:先移 s - 1 位,最低位就是进位
                        Op::LsrsI1 => {
                            let t = R!(b!()).wrapping_shr(c!() as u32 - 1);
                            setf!(1, (t >> 1, nzc(f, t >> 1, t & 1)))
                        }
                        Op::AsrsI1 => {
                            let t = (R!(b!()) as i32).wrapping_shr(c!() as u32 - 1);
                            let v = (t >> 1) as u32;
                            setf!(1, (v, nzc(f, v, t as u32 & 1)))
                        }
                        Op::AndsR1 => setnz!(1, R!(a!()) & R!(b!())),
                        Op::OrrsR1 => setnz!(1, R!(a!()) | R!(b!())),
                        Op::EorsR1 => setnz!(1, R!(a!()) ^ R!(b!())),
                        Op::MulsR1 => setnz!(1, R!(a!()).wrapping_mul(R!(b!()))),
                        // imm = 操作号
                        Op::Dp16S1 => {
                            let t = dp16(imm!(), R!(a!()), R!(b!()), f);
                            setf!(1, (t as u32, (t >> 32) as u32))
                        }
                        Op::Dp16N1 => set!(1, dp16(imm!(), R!(a!()), R!(b!()), f) as u32),
                        // c = 操作号 | 进位来源 << 6(0 = 不变,1 = 清零,2 = 置一)
                        Op::DpI2 => {
                            let k = c!() as u32;
                            let sc = if k >> 6 == 0 { f >> 29 & 1 } else { (k >> 6) - 1 };
                            let t = dp(k & 0x1f, R!(b!()), imm!(), sc, f);
                            if !is_compare(k) {
                                R!(a!()) = t as u32;
                            }
                            f = (t >> 32) as u32;
                            next!(2)
                        }
                        Op::DpNI2 => set!(2, dp(c!() as u32, R!(b!()), imm!(), 0, f) as u32),
                        // imm = 操作号 | 移位种类 << 8 | 移位量 << 16
                        Op::DpR2 => {
                            let k = imm!();
                            let (y, sc) = shift(R!(c!()), k >> 8 & 0xff, k >> 16, f >> 29 & 1);
                            let t = dp(k & 0x1f, R!(b!()), y, sc, f);
                            if !is_compare(k) {
                                R!(a!()) = t as u32;
                            }
                            f = (t >> 32) as u32;
                            next!(2)
                        }
                        Op::DpNR1 => {
                            let k = imm!();
                            let (y, _) = shift(R!(c!()), k >> 8 & 0xff, k >> 16, f >> 29 & 1);
                            set!(1, dp(k & 0x1f, R!(b!()), y, 0, f) as u32)
                        }
                        Op::DpNR2 => {
                            let k = imm!();
                            let (y, _) = shift(R!(c!()), k >> 8 & 0xff, k >> 16, f >> 29 & 1);
                            set!(2, dp(k & 0x1f, R!(b!()), y, 0, f) as u32)
                        }
                        Op::VmrsF2 => {
                            f = (*me).fpscr & NZCV;
                            next!(2)
                        }
                        // VCMP(E).F32 + VMRS APSR_nzcv, FPSCR
                        Op::VcmpSM4 | Op::VcmpSZM4 => {
                            if n < 2 {
                                slow!();
                            }
                            let y = if op_of(w) == Op::VcmpSM4 { get!(f32, b!()) } else { 0.0 };
                            f = fcmp(get!(f32, a!()), y);
                            (*me).fpscr = (*me).fpscr & !NZCV | f;
                            n -= 1;
                            next!(4)
                        }

                        // ================ 改 PC ================
                        Op::B => near!(imm!() as i32),
                        Op::BFar => jump!(imm!()),
                        // imm = 位移(低 16 位) | 条件掩码 << 16
                        Op::Bcc1 => {
                            if passed!(imm!() >> 16) {
                                near!(imm!() as i16)
                            }
                            next!(1)
                        }
                        Op::Bcc2 => {
                            if passed!(imm!() >> 16) {
                                near!(imm!() as i16)
                            }
                            next!(2)
                        }
                        // a、b 两个字节 = 条件掩码
                        Op::BccFar1 => {
                            if passed!((w >> 8) as u16 as u32) {
                                jump!(imm!())
                            }
                            next!(1)
                        }
                        Op::BccFar2 => {
                            if passed!((w >> 8) as u16 as u32) {
                                jump!(imm!())
                            }
                            next!(2)
                        }
                        Op::Cbz1 => {
                            if R!(a!()) == 0 {
                                near!(imm!() as i32)
                            }
                            next!(1)
                        }
                        Op::Cbnz1 => {
                            if R!(a!()) != 0 {
                                near!(imm!() as i32)
                            }
                            next!(1)
                        }
                        Op::CbzFar1 => {
                            if R!(a!()) == 0 {
                                jump!(imm!())
                            }
                            next!(1)
                        }
                        Op::CbnzFar1 => {
                            if R!(a!()) != 0 {
                                jump!(imm!())
                            }
                            next!(1)
                        }
                        Op::Bl => {
                            R!(14) = pc!().wrapping_add(4) | 1;
                            near!(imm!() as i32)
                        }
                        // Thumb 与 ARM 共用:LR 的位 0 取当前状态
                        Op::BlFar => {
                            R!(14) = pc!().wrapping_add(4) | (cp >> 5 & 1);
                            jump!(imm!())
                        }
                        // Thumb `blx 桩`。目标几乎都是宿主函数桩 `svc #n`,两条一起做掉。目标那个字每次现读
                        // 客体内存,所以 dyld 改写桩之后不需要让这里失效。
                        Op::BlxArm => {
                            R!(14) = pc!().wrapping_add(4) | 1;
                            let word = m.add(imm!() as usize).cast::<u32>().read_unaligned();
                            if word >> 24 == 0xef && n > 1 {
                                n -= 2;
                                cp &= !CPSR_THUMB;
                                R!(15) = imm!().wrapping_add(4);
                                break 'run Exit::Svc(word & 0x00ff_ffff);
                            }
                            jump!(imm!())
                        }
                        Op::Bx => jump!(R!(a!())),
                        Op::BlxR1 => {
                            let t = R!(a!());
                            R!(14) = pc!().wrapping_add(2) | 1;
                            jump!(t)
                        }
                        Op::BlxRA2 => {
                            let t = R!(a!());
                            R!(14) = pc!().wrapping_add(4);
                            jump!(t)
                        }
                        Op::MovPc1 => jump!(R!(a!()) | 1),
                        // ARM `add pc, pc, Rm, lsl #c`(libgcc 除法的跳转表);imm = PC + 8
                        Op::AddPc2 => jump!(imm!().wrapping_add(R!(a!()).wrapping_shl(c!() as u32)) & !1),
                        // imm = 表基址 = PC + 4
                        Op::TbbPc2 => {
                            let off = ld!(u8, imm!().wrapping_add(R!(a!()))) as u32;
                            jump!(imm!().wrapping_add(off << 1) | 1)
                        }
                        Op::TbhPc2 => {
                            let off = ld!(u16, imm!().wrapping_add(R!(a!()) << 1)) as u32;
                            jump!(imm!().wrapping_add(off << 1) | 1)
                        }
                        Op::LdrPcI2 => jump!(ld!(u32, bi!())),
                        Op::LdrPcPost2 => {
                            let base = R!(b!());
                            let t = ld!(u32, base);
                            R!(b!()) = base.wrapping_add(imm!());
                            jump!(t)
                        }
                        // LDM / POP {…, pc}:a = 基址,b = 回写,c = 字节数(含 pc),imm = 其余寄存器
                        Op::LdmPc => {
                            let base = R!(a!());
                            let t = load_list!(at!(base), imm!()).read_unaligned();
                            if b!() != 0 {
                                R!(a!()) = base.wrapping_add(c!() as u32);
                            }
                            jump!(t)
                        }
                        Op::PopR7Pc => pop_pc!(7),
                        Op::PopR4R7Pc => pop_pc!(4 7),
                        Op::PopR4R5R7Pc => pop_pc!(4 5 7),
                        Op::PopR4To7Pc => pop_pc!(4 5 6 7),

                        // ================ 普通:整数 ================
                        Op::Nop1 => next!(1),
                        Op::Nop2 => next!(2),
                        Op::MovI1 => set!(1, imm!()),
                        Op::MovI2 => set!(2, imm!()),
                        Op::MovR1 => set!(1, R!(b!())),
                        Op::MovR2 => set!(2, R!(b!())),
                        Op::MovtI2 => set!(2, R!(a!()) & 0xffff | imm!()),
                        Op::AddI1 => set!(1, bi!()),
                        Op::AddI2 => set!(2, bi!()),
                        Op::AddR1 => set!(1, bc!()),
                        Op::AddR2 => set!(2, bc!()),
                        Op::AddLsl2 => set!(2, bs!()),
                        Op::SubR2 => set!(2, R!(b!()).wrapping_sub(R!(c!()))),
                        Op::RsbI2 => set!(2, imm!().wrapping_sub(R!(b!()))),
                        Op::AndI2 => set!(2, R!(b!()) & imm!()),
                        Op::OrrI2 => set!(2, R!(b!()) | imm!()),
                        Op::EorI2 => set!(2, R!(b!()) ^ imm!()),
                        Op::AndR2 => set!(2, R!(b!()) & R!(c!())),
                        Op::OrrR2 => set!(2, R!(b!()) | R!(c!())),
                        Op::EorR2 => set!(2, R!(b!()) ^ R!(c!())),
                        // 立即数移位,移位量 1..=31
                        Op::LslI2 => set!(2, R!(b!()).wrapping_shl(imm!())),
                        Op::LsrI2 => set!(2, R!(b!()).wrapping_shr(imm!())),
                        Op::AsrI2 => set!(2, (R!(b!()) as i32).wrapping_shr(imm!()) as u32),
                        // 移位量 = c 号寄存器的低 8 位
                        Op::LslR2 => set!(2, R!(b!()).checked_shl(R!(c!()) & 0xff).unwrap_or(0)),
                        Op::LsrR2 => set!(2, R!(b!()).checked_shr(R!(c!()) & 0xff).unwrap_or(0)),
                        Op::AsrR2 => set!(2, (R!(b!()) as i32 >> (R!(c!()) & 0xff).min(31)) as u32),
                        Op::Mul2 => set!(2, R!(b!()).wrapping_mul(R!(c!()))),
                        // imm = 累加寄存器号
                        Op::Mla2 => {
                            let p = R!(b!()).wrapping_mul(R!(c!()));
                            set!(2, R!(imm!() as usize).wrapping_add(p))
                        }
                        Op::Mls2 => {
                            let p = R!(b!()).wrapping_mul(R!(c!()));
                            set!(2, R!(imm!() as usize).wrapping_sub(p))
                        }
                        // imm = 累加寄存器号,15 = 不累加(SMMUL)
                        Op::Smmla2 => {
                            let p = R!(b!()) as i32 as i64 * R!(c!()) as i32 as i64;
                            let hi = (p >> 32) as u32;
                            let acc = if imm!() == 15 { 0 } else { R!(imm!() as usize) };
                            set!(2, hi.wrapping_add(acc))
                        }
                        // a = RdLo,imm = RdHi
                        Op::Umull2 => {
                            let p = R!(b!()) as u64 * R!(c!()) as u64;
                            R!(imm!() as usize) = (p >> 32) as u32;
                            set!(2, p as u32)
                        }
                        Op::Smull2 => {
                            let p = R!(b!()) as i32 as i64 * R!(c!()) as i32 as i64;
                            R!(imm!() as usize) = (p >> 32) as u32;
                            set!(2, p as u32)
                        }
                        Op::Umlal2 | Op::Smlal2 => {
                            let (x, y, hi) = (R!(b!()), R!(c!()), imm!() as usize);
                            let p = if op_of(w) == Op::Umlal2 {
                                x as u64 * y as u64
                            } else {
                                (x as i32 as i64 * y as i32 as i64) as u64
                            };
                            let s = ((R!(hi) as u64) << 32 | R!(a!()) as u64).wrapping_add(p);
                            R!(hi) = (s >> 32) as u32;
                            set!(2, s as u32)
                        }
                        Op::Clz2 => set!(2, R!(b!()).leading_zeros()),
                        Op::Rev1 => set!(1, R!(b!()).swap_bytes()),
                        Op::Rev2 => set!(2, R!(b!()).swap_bytes()),
                        Op::Uxtb1 => set!(1, R!(b!()) as u8 as u32),
                        Op::Uxth1 => set!(1, R!(b!()) as u16 as u32),
                        Op::Sxtb1 => set!(1, R!(b!()) as i8 as u32),
                        Op::Sxth1 => set!(1, R!(b!()) as i16 as u32),
                        Op::Uxtb2 => set!(2, R!(b!()) as u8 as u32),
                        Op::Uxth2 => set!(2, R!(b!()) as u16 as u32),
                        Op::Sxtb2 => set!(2, R!(b!()) as i8 as u32),
                        Op::Sxth2 => set!(2, R!(b!()) as i16 as u32),
                        // imm = 种类 | 循环右移量 << 8 | 是否累加 b << 16
                        Op::ExtA2 => {
                            let v = extend(imm!() & 7, R!(c!()).rotate_right(imm!() >> 8 & 31));
                            let base = if imm!() >> 16 != 0 { R!(b!()) } else { 0 };
                            set!(2, base.wrapping_add(v))
                        }
                        // c = 左移量(把字段顶到最高位),imm = 右移量
                        Op::Ubfx2 => set!(2, R!(b!()).wrapping_shl(c!() as u32).wrapping_shr(imm!())),
                        Op::Sbfx2 => {
                            let v = R!(b!()).wrapping_shl(c!() as u32) as i32;
                            set!(2, v.wrapping_shr(imm!()) as u32)
                        }
                        // c = 最低位,imm = 掩码(已移到位)
                        Op::Bfi2 => {
                            let v = R!(b!()).wrapping_shl(c!() as u32) & imm!();
                            set!(2, R!(a!()) & !imm!() | v)
                        }
                        Op::Bfc2 => set!(2, R!(a!()) & !imm!()),

                        // ================ 普通:读写 ================
                        Op::LdrI1 => set!(1, ld!(u32, bi!())),
                        Op::LdrI2 => set!(2, ld!(u32, bi!())),
                        Op::LdrbI1 => set!(1, ld!(u8, bi!()) as u32),
                        Op::LdrbI2 => set!(2, ld!(u8, bi!()) as u32),
                        Op::LdrhI1 => set!(1, ld!(u16, bi!()) as u32),
                        Op::LdrhI2 => set!(2, ld!(u16, bi!()) as u32),
                        Op::LdrsbI2 => set!(2, ld!(i8, bi!()) as u32),
                        Op::LdrshI2 => set!(2, ld!(i16, bi!()) as u32),
                        Op::StrI1 => store!(1, u32, bi!()),
                        Op::StrI2 => store!(2, u32, bi!()),
                        Op::StrbI1 => store!(1, u8, bi!()),
                        Op::StrbI2 => store!(2, u8, bi!()),
                        Op::StrhI1 => store!(1, u16, bi!()),
                        Op::StrhI2 => store!(2, u16, bi!()),
                        Op::LdrR1 => set!(1, ld!(u32, bc!())),
                        Op::LdrR2 => set!(2, ld!(u32, bc!())),
                        Op::LdrbR1 => set!(1, ld!(u8, bc!()) as u32),
                        Op::LdrhR1 => set!(1, ld!(u16, bc!()) as u32),
                        Op::LdrsbR1 => set!(1, ld!(i8, bc!()) as u32),
                        Op::LdrshR1 => set!(1, ld!(i16, bc!()) as u32),
                        Op::StrR1 => store!(1, u32, bc!()),
                        Op::StrR2 => store!(2, u32, bc!()),
                        Op::StrbR1 => store!(1, u8, bc!()),
                        Op::StrhR1 => store!(1, u16, bc!()),
                        Op::LdrRS2 => set!(2, ld!(u32, bs!())),
                        Op::LdrbRS2 => set!(2, ld!(u8, bs!()) as u32),
                        Op::LdrhRS2 => set!(2, ld!(u16, bs!()) as u32),
                        Op::LdrsbRS2 => set!(2, ld!(i8, bs!()) as u32),
                        Op::LdrshRS2 => set!(2, ld!(i16, bs!()) as u32),
                        Op::StrRS2 => store!(2, u32, bs!()),
                        Op::StrbRS2 => store!(2, u8, bs!()),
                        Op::StrhRS2 => store!(2, u16, bs!()),
                        // 地址是常量(PC 相对)
                        Op::LdrC1 => set!(1, ld!(u32, imm!())),
                        Op::LdrC2 => set!(2, ld!(u32, imm!())),
                        // 带回写:Post = 先访问后加,Pre = 先加后访问
                        Op::LdrPost2 => load_wb!(u32, |base| base),
                        Op::LdrPre2 => load_wb!(u32, |base| base.wrapping_add(imm!())),
                        Op::LdrbPost2 => load_wb!(u8, |base| base),
                        Op::LdrbPre2 => load_wb!(u8, |base| base.wrapping_add(imm!())),
                        Op::StrPost2 => store_wb!(u32, |base| base),
                        Op::StrPre2 => store_wb!(u32, |base| base.wrapping_add(imm!())),
                        Op::StrbPost2 => store_wb!(u8, |base| base),
                        Op::StrbPre2 => store_wb!(u8, |base| base.wrapping_add(imm!())),
                        // a、b = 两个数据寄存器,c = 基址
                        Op::Ldrd2 => {
                            let [x, y] = ld!([u32; 2], R!(c!()).wrapping_add(imm!()));
                            R!(a!()) = x;
                            R!(b!()) = y;
                            next!(2)
                        }
                        Op::Strd2 => {
                            let v = [R!(a!()), R!(b!())];
                            write(at!(R!(c!()).wrapping_add(imm!())), v);
                            next!(2)
                        }
                        Op::PushR7Lr1 => push!(1, 7 14),
                        Op::PushR4R7Lr1 => push!(1, 4 7 14),
                        Op::PushR4R5R7Lr1 => push!(1, 4 5 7 14),
                        Op::PushR4To7Lr1 => push!(1, 4 5 6 7 14),
                        // {r8, r10, r11}
                        Op::PushHigh2 => push!(2, 8 10 11),
                        Op::PopHigh2 => {
                            let sp = R!(13);
                            let [x, y, z] = ld!([u32; 3], sp);
                            R!(8) = x;
                            R!(10) = y;
                            R!(11) = z;
                            R!(13) = sp.wrapping_add(12);
                            next!(2)
                        }
                        Op::Stm1 => ldm_stm!(1, store_list),
                        Op::Stm2 => ldm_stm!(2, store_list),
                        Op::Ldm1 => ldm_stm!(1, load_list),
                        Op::Ldm2 => ldm_stm!(2, load_list),

                        // ================ 合并:位置无关取地址 ================
                        // 编译器取选择子、成员偏移、类引用都是同一串:
                        //   movw rd,#lo / movt rd,#hi / add rd,pc / ldr rt,[rd]
                        // 占村庄画面动态指令的三成。前几条的结果是常量,译码时算好放在 imm。
                        // movw + movt
                        Op::MovC4 => {
                            if n < 2 {
                                slow!();
                            }
                            n -= 1;
                            set!(4, imm!())
                        }
                        // movw + movt + add rd,pc
                        Op::MovC5 => {
                            if n < 3 {
                                slow!();
                            }
                            n -= 2;
                            set!(5, imm!())
                        }
                        // movw + movt + add rd,pc + ldr rt,[rd](末条占 1 格或 2 格);b = rt
                        Op::LdrC6 | Op::LdrC7 => {
                            if n < 4 {
                                slow!();
                            }
                            let v = ld!(u32, imm!());
                            R!(a!()) = imm!();
                            R!(b!()) = v;
                            n -= 3;
                            if op_of(w) == Op::LdrC6 {
                                next!(6)
                            }
                            next!(7)
                        }
                        // add rd,pc + ldr rt,[rd];b = rt,imm = 前一条读到的 PC
                        Op::AddPcLdr2 => {
                            if n < 2 {
                                slow!();
                            }
                            let ad = R!(a!()).wrapping_add(imm!());
                            let v = ld!(u32, ad);
                            R!(a!()) = ad;
                            R!(b!()) = v;
                            n -= 1;
                            next!(2)
                        }

                        // ================ 普通:VFP / NEON ================
                        Op::VldrS2 => set!(2, ld!(u32, bi!())),
                        Op::VldrSC2 => set!(2, ld!(u32, imm!())),
                        Op::VstrS2 => store!(2, u32, bi!()),
                        Op::VldrD2 => {
                            put!(u64, a!(), ld!(u64, bi!()));
                            next!(2)
                        }
                        Op::VldrDC2 => {
                            put!(u64, a!(), ld!(u64, imm!()));
                            next!(2)
                        }
                        Op::VstrD2 => {
                            st!(u64, bi!(), get!(u64, a!()));
                            next!(2)
                        }
                        // a = 起始下标,b = 基址,c = 字数(<= 32),imm = 回写 | 递减在前 << 1
                        Op::Vstm2 | Op::Vldm2 => {
                            let base = R!(b!());
                            let bytes = c!() as u32 * 4;
                            let down = imm!() & 2 != 0;
                            let start = if down { base.wrapping_sub(bytes) } else { base };
                            let (p, q) = (at!(start), r.add(a!()).cast::<u8>());
                            if op_of(w) == Op::Vstm2 {
                                std::ptr::copy_nonoverlapping(q, p, bytes as usize);
                            } else {
                                std::ptr::copy_nonoverlapping(p, q, bytes as usize);
                            }
                            if imm!() & 1 != 0 {
                                R!(b!()) = if down { start } else { base.wrapping_add(bytes) };
                            }
                            next!(2)
                        }
                        // VLD1 / VST1 多元素:a = 起始下标,b = 基址,c = Rm,imm = D 寄存器个数(1..=4)
                        Op::VstN2 | Op::VldN2 => {
                            let base = R!(b!());
                            let p = at!(base).cast::<u64>();
                            for i in 0..imm!() as usize {
                                if op_of(w) == Op::VstN2 {
                                    p.add(i).write_unaligned(get!(u64, a!() + i * 2));
                                } else {
                                    put!(u64, a!() + i * 2, p.add(i).read_unaligned());
                                }
                            }
                            match c!() {
                                15 => {}
                                13 => R!(b!()) = base.wrapping_add(imm!() * 8),
                                rm => R!(b!()) = base.wrapping_add(R!(rm)),
                            }
                            next!(2)
                        }
                        Op::MovD2 => fp!(u64, |x| x),
                        Op::MovQ2 => fp!([u64; 2], |x| x),
                        // 双精度立即数,低 32 位恒为 0
                        Op::MovDI2 => {
                            put!(u64, a!(), (imm!() as u64) << 32);
                            next!(2)
                        }
                        Op::MovDrep2 => {
                            put!([u32; 2], a!(), [imm!(); 2]);
                            next!(2)
                        }
                        Op::MovQrep2 => {
                            put!([u32; 4], a!(), [imm!(); 4]);
                            next!(2)
                        }
                        // 两个核心寄存器 b、c ↔ 相邻两个字(D 或一对 S)
                        Op::VmovDRR2 => {
                            put!([u32; 2], a!(), [R!(b!()), R!(c!())]);
                            next!(2)
                        }
                        Op::VmovRRD2 => {
                            let [x, y] = get!([u32; 2], a!());
                            R!(b!()) = x;
                            R!(c!()) = y;
                            next!(2)
                        }
                        Op::VmrsR2 => set!(2, (*me).fpscr),
                        Op::VmsrR2 => {
                            (*me).fpscr = R!(a!());
                            next!(2)
                        }
                        Op::VaddS2 => fp!(f32, |x, y| x + y),
                        Op::VsubS2 => fp!(f32, |x, y| x - y),
                        Op::VmulS2 => fp!(f32, |x, y| x * y),
                        Op::VnmulS2 => fp!(f32, |x, y| -(x * y)),
                        Op::VdivS2 => fp!(f32, |x, y| x / y),
                        // 两次舍入,不能用 mul_add
                        Op::VmlaS2 => fp!(f32, |x, y| get!(f32, a!()) + x * y),
                        Op::VmlsS2 => fp!(f32, |x, y| get!(f32, a!()) - x * y),
                        Op::VnegS2 => fp!(f32, |x| -x),
                        Op::VabsS2 => fp!(f32, |x| x.abs()),
                        Op::VsqrtS2 => fp!(f32, |x| x.sqrt()),
                        Op::VaddD2 => fp!(f64, |x, y| x + y),
                        Op::VsubD2 => fp!(f64, |x, y| x - y),
                        Op::VmulD2 => fp!(f64, |x, y| x * y),
                        Op::VnmulD2 => fp!(f64, |x, y| -(x * y)),
                        Op::VdivD2 => fp!(f64, |x, y| x / y),
                        Op::VmlaD2 => fp!(f64, |x, y| get!(f64, a!()) + x * y),
                        Op::VmlsD2 => fp!(f64, |x, y| get!(f64, a!()) - x * y),
                        Op::VnegD2 => fp!(f64, |x| -x),
                        Op::VabsD2 => fp!(f64, |x| x.abs()),
                        Op::VsqrtD2 => fp!(f64, |x| x.sqrt()),
                        Op::VcmpS2 => vcmp!(f32, get!(f32, b!())),
                        Op::VcmpSZ2 => vcmp!(f32, 0.0),
                        Op::VcmpD2 => vcmp!(f64, get!(f64, b!())),
                        Op::VcmpDZ2 => vcmp!(f64, 0.0),
                        // Cvt<源><目的>:S/D = 单/双精度,I/U = 有/无符号整数。
                        // Rust 的浮点转整数就是向零截断、饱和、NaN→0,与 fp_to_i32 / fp_to_u32 相同。
                        Op::CvtSD2 => cvt!(f32 => f64),
                        Op::CvtDS2 => cvt!(f64 => f32),
                        Op::CvtIS2 => cvt!(i32 => f32),
                        Op::CvtUS2 => cvt!(u32 => f32),
                        Op::CvtID2 => cvt!(i32 => f64),
                        Op::CvtUD2 => cvt!(u32 => f64),
                        Op::CvtSI2 => cvt!(f32 => i32),
                        Op::CvtSU2 => cvt!(f32 => u32),
                        Op::CvtDI2 => cvt!(f64 => i32),
                        Op::CvtDU2 => cvt!(f64 => u32),
                        // 编译器给 armv7 的单精度运算大量用 NEON 的 D 形式(vadd.f32 d0, d0, d1)
                        Op::NaddD2 => fp!([f32; 2], |x, y| [x[0] + y[0], x[1] + y[1]]),
                        Op::NsubD2 => fp!([f32; 2], |x, y| [x[0] - y[0], x[1] - y[1]]),
                        Op::NmulD2 => fp!([f32; 2], |x, y| [x[0] * y[0], x[1] * y[1]]),
                        Op::NaddQ2 => fp!([f32; 4], |x, y| std::array::from_fn(|i| x[i] + y[i])),
                        Op::NsubQ2 => fp!([f32; 4], |x, y| std::array::from_fn(|i| x[i] - y[i])),
                        Op::NmulQ2 => fp!([f32; 4], |x, y| std::array::from_fn(|i| x[i] * y[i])),
                        // 以下三种 c = 通道数
                        Op::Nneg2 => {
                            for i in 0..c!() {
                                R!(a!() + i) = R!(b!() + i) ^ 0x8000_0000;
                            }
                            next!(2)
                        }
                        Op::Nabs2 => {
                            for i in 0..c!() {
                                R!(a!() + i) = R!(b!() + i) & 0x7fff_ffff;
                            }
                            next!(2)
                        }
                        // imm:0 = i32→f32,1 = u32→f32,2 = f32→i32,3 = f32→u32
                        Op::Ncvt2 => {
                            for i in 0..c!() {
                                let x = R!(b!() + i);
                                R!(a!() + i) = match imm!() {
                                    0 => (x as i32 as f32).to_bits(),
                                    1 => (x as f32).to_bits(),
                                    2 => f32::from_bits(x) as i32 as u32,
                                    _ => f32::from_bits(x) as u32,
                                };
                            }
                            next!(2)
                        }
                        // c 号寄存器起;imm = 运算(0 与,1 与非,2 或,3 或非)| 是否四字 << 8
                        Op::Nbit2 => {
                            for i in 0..=(imm!() >> 8) as usize {
                                let (x, y) = (get!(u64, b!() + 2 * i), get!(u64, c!() + 2 * i));
                                let v = match imm!() & 3 {
                                    0 => x & y,
                                    1 => x & !y,
                                    2 => x | y,
                                    _ => x | !y,
                                };
                                put!(u64, a!() + 2 * i, v);
                            }
                            next!(2)
                        }
                    }
                }
            };
            if matches!(exit, Exit::Slow) && it_pc != 0 {
                // 可能停在 IT 块体中间:补上 ITSTATE,step_one 才知道自己在块里。
                cp |= it_state_at(m, it_pc, R!(15));
            }
            (*me).cpsr = cp | f;
            *budget = n;
            exit
        }
    }
}

/// `pc` 若在 `it_pc` 处那条 IT 的块体里,返回该写进 CPSR 的 ITSTATE 位,否则返回 0。
#[cold]
#[inline(never)]
unsafe fn it_state_at(m: *const u8, it_pc: u32, pc: u32) -> u32 {
    let hw = |a: u32| m.add(a as usize).cast::<u16>().read_unaligned() as u32;
    let mut state = hw(it_pc) & 0xff;
    let mut at = it_pc + 2;
    while state & 0xf != 0 {
        if at == pc {
            return (state >> 2) << 10 | (state & 3) << 25;
        }
        at += if hw(at) & 0xf800 >= 0xe800 { 4 } else { 2 };
        // 与 it_advance 相同
        state = if state & 7 == 0 { 0 } else { state & 0xe0 | state << 1 & 0x1f };
    }
    0
}

// ==================== 译码:公共 ====================

/// 译码 `pc` 处的一条(或可以合并的几条)指令,写进 `ip` 指向的槽。
#[cold]
#[inline(never)]
unsafe fn decode(m: *const u8, null: u32, pc: u32, thumb: bool, ip: *mut Slot) {
    let hw = |a: u32| m.add(a as usize).cast::<u16>().read_unaligned() as u32;
    let word = |a: u32| hw(a) << 16 | hw(a + 2);
    *ip = if STEP_ONLY_PCS.contains(&pc) {
        SLOW
    } else if !thumb {
        let insn = word(pc).rotate_left(16);
        if insn >> 28 < 14 && insn >> 24 & 0xf != 0xa {
            // 带条件的指令(B 除外,它自带条件判断):按无条件译出本体,放在第二个半字槽。
            *ip.add(1) = decode_a32(insn & 0x0fff_ffff | 0xe000_0000, pc);
            mk(Op::Cond2, 0, 0, 0, cond_mask(insn >> 28))
        } else {
            decode_a32(insn, pc)
        }
    } else if is_wide(hw(pc)) {
        fuse_t32(&hw, word(pc), pc, null)
    } else if is_it(hw(pc)) {
        decode_it(&hw, pc, ip)
    } else {
        let (h0, h1) = (hw(pc), hw(pc + 2));
        let rd = h0 & 7;
        // add rd,pc + ldr rt,[rd]
        if h0 == 0x4478 | rd
            && h1 & 0xfff8 == 0x6800 | rd << 3
            && pc & 0xfff < 0xffe
            && !STEP_ONLY_PCS.contains(&(pc + 2))
        {
            mk(Op::AddPcLdr2, rd, h1 & 7, 0, pc.wrapping_add(4))
        } else {
            decode_t16(h0, pc, false)
        }
    };
}

/// 32 位 Thumb 指令的前半?
fn is_wide(h0: u32) -> bool {
    h0 & 0xf800 >= 0xe800
}
fn is_it(h0: u32) -> bool {
    h0 & 0xff00 == 0xbf00 && h0 & 0xf != 0
}
/// 有符号化:取低 `bits` 位。
fn sext(v: u32, bits: u32) -> u32 {
    ((v << (32 - bits)) as i32 >> (32 - bits)) as u32
}
/// 偏移量按 U 位取正负。
fn signed(off: u32, u: u32) -> u32 {
    if u != 0 {
        off
    } else {
        off.wrapping_neg()
    }
}

/// 跳转(`target` 位 0 = Thumb):同一页用页内位移,否则用绝对地址。只给 Thumb 用。
fn branch(near: Op, far: Op, a: u32, pc: u32, target: u32) -> Slot {
    if target >> 12 == pc >> 12 {
        mk(near, a, 0, 0, sext(target.wrapping_sub(pc) >> 1, 31))
    } else {
        mk(far, a, 0, 0, target)
    }
}
fn branch_cond(near: Op, far: Op, cond: u32, pc: u32, target: u32) -> Slot {
    let mask = cond_mask(cond);
    if target >> 12 == pc >> 12 {
        mk(near, 0, 0, 0, mask << 16 | target.wrapping_sub(pc) >> 1 & 0xffff)
    } else {
        mk(far, mask & 0xff, mask >> 8, 0, target)
    }
}

/// 立即数数据处理。`sc` = 移位器进位:0 不变,1 清零,2 置一。
fn decode_dp_imm(opc: u32, s: bool, rd: u32, rn: u32, imm: u32, sc: u32) -> Slot {
    if (rd == 15 && !is_compare(opc)) || (rn == 15 && opc != MOV && opc != MVN) {
        return SLOW;
    }
    if s || is_compare(opc) {
        return match opc {
            CMP => mk(Op::CmpI2, 0, rn, 0, imm),
            ADD => mk(Op::AddsI2, rd, rn, 0, imm),
            SUB => mk(Op::SubsI2, rd, rn, 0, imm),
            TST if sc == 0 => mk(Op::TstI2, 0, rn, 0, imm),
            _ => mk(Op::DpI2, rd, rn, opc | sc << 6, imm),
        };
    }
    match opc {
        MOV => mk(Op::MovI2, rd, 0, 0, imm),
        MVN => mk(Op::MovI2, rd, 0, 0, !imm),
        AND => mk(Op::AndI2, rd, rn, 0, imm),
        BIC => mk(Op::AndI2, rd, rn, 0, !imm),
        ORR => mk(Op::OrrI2, rd, rn, 0, imm),
        ORN => mk(Op::OrrI2, rd, rn, 0, !imm),
        EOR => mk(Op::EorI2, rd, rn, 0, imm),
        ADD => mk(Op::AddI2, rd, rn, 0, imm),
        SUB => mk(Op::AddI2, rd, rn, 0, imm.wrapping_neg()),
        RSB => mk(Op::RsbI2, rd, rn, 0, imm),
        _ => mk(Op::DpNI2, rd, rn, opc, imm),
    }
}

/// 寄存器(可带立即数移位)数据处理。`st`、`imm5` 是编码里的移位种类和移位量。
fn decode_dp_reg(opc: u32, s: bool, rd: u32, rn: u32, rm: u32, st: u32, imm5: u32) -> Slot {
    if (rd == 15 && !is_compare(opc)) || (rn == 15 && opc != MOV && opc != MVN) || rm == 15 {
        return SLOW;
    }
    // LSR / ASR #0 其实是 32,ROR #0 其实是 RRX(记作种类 4)
    let (st, amt) = match (st, imm5) {
        (1 | 2, 0) => (st, 32),
        (3, 0) => (4, 0),
        _ => (st, imm5),
    };
    let generic = opc | st << 8 | amt << 16;
    if s || is_compare(opc) {
        return match opc {
            CMP if generic == CMP => mk(Op::CmpR2, 0, rn, rm, 0),
            _ => mk(Op::DpR2, rd, rn, rm, generic),
        };
    }
    match (opc, st, amt) {
        (MOV, 0, 0) => mk(Op::MovR2, rd, rm, 0, 0),
        (MOV, 0, _) => mk(Op::LslI2, rd, rm, 0, amt),
        (MOV, 1, 1..=31) => mk(Op::LsrI2, rd, rm, 0, amt),
        (MOV, 2, _) => mk(Op::AsrI2, rd, rm, 0, amt.min(31)),
        (ADD, 0, 0) => mk(Op::AddR2, rd, rn, rm, 0),
        (ADD, 0, _) => mk(Op::AddLsl2, rd, rn, rm, amt),
        (SUB, 0, 0) => mk(Op::SubR2, rd, rn, rm, 0),
        (AND, 0, 0) => mk(Op::AndR2, rd, rn, rm, 0),
        (ORR, 0, 0) => mk(Op::OrrR2, rd, rn, rm, 0),
        (EOR, 0, 0) => mk(Op::EorR2, rd, rn, rm, 0),
        _ => mk(Op::DpNR2, rd, rn, rm, generic),
    }
}

/// LDM / STM(IA、DB)。SP 在表里、存 PC、加载且回写的基址在表里都是冷门写法,走 step_one。
fn decode_ldm(rn: u32, list: u32, w: u32, load: bool, down: bool) -> Slot {
    let bytes = list.count_ones() * 4;
    let pc = list >> 15 != 0;
    if list == 0
        || rn == 15
        || list >> 13 & 1 != 0
        || (pc && (!load || down))
        || (load && w != 0 && list >> rn & 1 != 0)
    {
        return SLOW;
    }
    if pc {
        return mk(Op::LdmPc, rn, w, bytes, list & 0x7fff);
    }
    // push / pop {r8, r10, r11}:几乎每个大函数的开头和结尾
    if rn == 13 && w != 0 && list == 0x0d00 && down != load {
        return mk(if load { Op::PopHigh2 } else { Op::PushHigh2 }, 0, 0, 0, 0);
    }
    mk(if load { Op::Ldm2 } else { Op::Stm2 }, rn, w | (down as u32) << 1, bytes, list)
}

/// 单寄存器读写,寻址 [rn, #off]。`size`:0 字节、1 半字、2 字。
fn decode_ldst_imm(size: u32, load: bool, sx: bool, rt: u32, rn: u32, off: u32) -> Slot {
    let op = match (load, sx, size) {
        (false, false, 0) => Op::StrbI2,
        (false, false, 1) => Op::StrhI2,
        (false, false, _) => Op::StrI2,
        (true, false, 0) => Op::LdrbI2,
        (true, false, 1) => Op::LdrhI2,
        (true, false, _) => Op::LdrI2,
        (true, true, 0) => Op::LdrsbI2,
        (true, true, 1) => Op::LdrshI2,
        _ => return SLOW,
    };
    mk(op, rt, rn, 0, off)
}
/// 带回写。rn == rt 是 UNPREDICTABLE,走 step_one。
fn decode_ldst_wb(size: u32, load: bool, pre: bool, rt: u32, rn: u32, off: u32) -> Slot {
    let op = match (size, load, pre) {
        (2, true, false) => Op::LdrPost2,
        (2, true, true) => Op::LdrPre2,
        (2, false, false) => Op::StrPost2,
        (2, false, true) => Op::StrPre2,
        (0, true, false) => Op::LdrbPost2,
        (0, true, true) => Op::LdrbPre2,
        (0, false, false) => Op::StrbPost2,
        (0, false, true) => Op::StrbPre2,
        _ => return SLOW,
    };
    if rn == rt || rn == 15 {
        return SLOW;
    }
    mk(op, rt, rn, 0, off)
}

/// 32×32→64 位乘法。
fn decode_mull(op: Op, lo: u32, hi: u32, rn: u32, rm: u32) -> Slot {
    if lo == 15 || hi == 15 || lo == hi || rn == 15 || rm == 15 {
        return SLOW;
    }
    mk(op, lo, rn, rm, hi)
}

/// 符号 / 零扩展,可带累加(rn != 15)。`rot` 以字节计。
fn decode_extend(kind: u32, rd: u32, rn: u32, rm: u32, rot: u32) -> Slot {
    let op = match kind {
        0 => Op::Sxth2,
        1 => Op::Uxth2,
        4 => Op::Sxtb2,
        5 => Op::Uxtb2,
        _ => return SLOW,
    };
    if rn == 15 && rot == 0 {
        mk(op, rd, rm, 0, 0)
    } else {
        mk(Op::ExtA2, rd, rn, rm, kind | rot << 11 | ((rn != 15) as u32) << 16)
    }
}

// ==================== 译码:16 位 Thumb ====================

/// `in_it`:在 IT 块里时,16 位运算指令不写标志。
fn decode_t16(h: u32, pc: u32, in_it: bool) -> Slot {
    let (r0, r3, r6, r8) = (h & 7, h >> 3 & 7, h >> 6 & 7, h >> 8 & 7);
    let (imm5, imm8) = (h >> 6 & 0x1f, h & 0xff);
    let pc4 = pc.wrapping_add(4);
    let pick = |plain: Op, flags: Op| if in_it { plain } else { flags };
    match h >> 11 {
        // LSL / LSR / ASR 立即数
        st @ 0..=2 => {
            let amt = if imm5 == 0 && st != 0 { 32 } else { imm5 };
            if amt == 0 {
                mk(pick(Op::MovR1, Op::MovsR1), r0, r3, 0, 0)
            } else if in_it {
                mk(Op::DpNR1, r0, 0, r3, MOV | st << 8 | amt << 16)
            } else {
                mk([Op::LslsI1, Op::LsrsI1, Op::AsrsI1][st as usize], r0, r3, amt, 0)
            }
        }
        3 => match h >> 9 & 3 {
            0 => mk(pick(Op::AddR1, Op::AddsR1), r0, r3, r6, 0),
            1 if in_it => mk(Op::DpNR1, r0, r3, r6, SUB),
            1 => mk(Op::SubsR1, r0, r3, r6, 0),
            2 => mk(pick(Op::AddI1, Op::AddsI1), r0, r3, 0, r6),
            _ if in_it => mk(Op::AddI1, r0, r3, 0, r6.wrapping_neg()),
            _ => mk(Op::SubsI1, r0, r3, 0, r6),
        },
        4 => mk(pick(Op::MovI1, Op::MovsI1), r8, 0, 0, imm8),
        5 => mk(Op::CmpI1, 0, r8, 0, imm8),
        6 => mk(pick(Op::AddI1, Op::AddsI1), r8, r8, 0, imm8),
        7 if in_it => mk(Op::AddI1, r8, r8, 0, imm8.wrapping_neg()),
        7 => mk(Op::SubsI1, r8, r8, 0, imm8),
        8 if h < 0x4400 => match h >> 6 & 0xf {
            8 => mk(Op::TstR1, r0, r3, 0, 0),
            10 => mk(Op::CmpR1, 0, r0, r3, 0),
            11 => mk(Op::Dp16S1, r0, r3, 0, 11),
            op if in_it => mk(Op::Dp16N1, r0, r3, 0, op),
            0 => mk(Op::AndsR1, r0, r3, 0, 0),
            1 => mk(Op::EorsR1, r0, r3, 0, 0),
            12 => mk(Op::OrrsR1, r0, r3, 0, 0),
            13 => mk(Op::MulsR1, r0, r3, 0, 0),
            op => mk(Op::Dp16S1, r0, r3, 0, op),
        },
        8 => {
            let (rd, rm) = (h >> 4 & 8 | r0, h >> 3 & 0xf);
            match h >> 8 & 3 {
                0 if rd == 15 => SLOW,
                0 if rm == 15 => mk(Op::AddI1, rd, rd, 0, pc4),
                0 => mk(Op::AddR1, rd, rd, rm, 0),
                1 if rd == 15 || rm == 15 => SLOW,
                1 => mk(Op::CmpR1, 0, rd, rm, 0),
                2 if rd == 15 && rm == 15 => SLOW,
                2 if rd == 15 => mk(Op::MovPc1, rm, 0, 0, 0),
                2 if rm == 15 => mk(Op::MovI1, rd, 0, 0, pc4),
                2 => mk(Op::MovR1, rd, rm, 0, 0),
                _ if rm == 15 => SLOW,
                _ if h & 0x80 != 0 => mk(Op::BlxR1, rm, 0, 0, 0),
                _ => mk(Op::Bx, rm, 0, 0, 0),
            }
        }
        9 => mk(Op::LdrC1, r8, 0, 0, (pc4 & !3).wrapping_add(imm8 * 4)),
        10 | 11 => {
            #[rustfmt::skip]
            const OPS: [Op; 8] = [Op::StrR1, Op::StrhR1, Op::StrbR1, Op::LdrsbR1,
                Op::LdrR1, Op::LdrhR1, Op::LdrbR1, Op::LdrshR1];
            mk(OPS[(h >> 9 & 7) as usize], r0, r3, r6, 0)
        }
        12 => mk(Op::StrI1, r0, r3, 0, imm5 * 4),
        13 => mk(Op::LdrI1, r0, r3, 0, imm5 * 4),
        14 => mk(Op::StrbI1, r0, r3, 0, imm5),
        15 => mk(Op::LdrbI1, r0, r3, 0, imm5),
        16 => mk(Op::StrhI1, r0, r3, 0, imm5 * 2),
        17 => mk(Op::LdrhI1, r0, r3, 0, imm5 * 2),
        18 => mk(Op::StrI1, r8, 13, 0, imm8 * 4),
        19 => mk(Op::LdrI1, r8, 13, 0, imm8 * 4),
        20 => mk(Op::MovI1, r8, 0, 0, (pc4 & !3).wrapping_add(imm8 * 4)),
        21 => mk(Op::AddI1, r8, 13, 0, imm8 * 4),
        22 | 23 => decode_t16_misc(h, pc, in_it),
        24 | 25 if imm8 == 0 => SLOW,
        24 => mk(Op::Stm1, r8, 1, imm8.count_ones() * 4, imm8),
        // 基址在表里则不回写
        25 => mk(Op::Ldm1, r8, 1 ^ imm8 >> r8 & 1, imm8.count_ones() * 4, imm8),
        // 条件 0xE = UDF,0xF = SVC
        26 | 27 if h >> 8 & 0xf >= 0xe || in_it => SLOW,
        26 | 27 => {
            let target = pc4.wrapping_add(sext(imm8, 8) << 1);
            branch_cond(Op::Bcc1, Op::BccFar1, h >> 8 & 0xf, pc, target | 1)
        }
        28 => {
            let target = pc4.wrapping_add(sext(h & 0x7ff, 11) << 1);
            branch(Op::B, Op::BFar, 0, pc, target | 1)
        }
        _ => SLOW,
    }
}

/// 0xB000 ~ 0xBFFF。
fn decode_t16_misc(h: u32, pc: u32, in_it: bool) -> Slot {
    let (r0, r3) = (h & 7, h >> 3 & 7);
    match h >> 8 & 0xf {
        // ADD / SUB SP
        0 => mk(Op::AddI1, 13, 13, 0, signed((h & 0x7f) * 4, !h & 0x80)),
        1 | 3 | 9 | 11 if in_it => SLOW,
        1 | 3 | 9 | 11 => {
            let off = (h >> 9 & 1) << 6 | (h >> 3 & 0x1f) << 1;
            let target = pc.wrapping_add(4 + off) | 1;
            if h >> 11 & 1 == 0 {
                branch(Op::Cbz1, Op::CbzFar1, r0, pc, target)
            } else {
                branch(Op::Cbnz1, Op::CbnzFar1, r0, pc, target)
            }
        }
        2 => {
            const OPS: [Op; 4] = [Op::Sxth1, Op::Sxtb1, Op::Uxth1, Op::Uxtb1];
            mk(OPS[(h >> 6 & 3) as usize], r0, r3, 0, 0)
        }
        4 | 5 => {
            let list = h & 0xff | (h >> 8 & 1) << 14;
            let op = match list {
                0 => return SLOW,
                0x4080 => Op::PushR7Lr1,
                0x4090 => Op::PushR4R7Lr1,
                0x40b0 => Op::PushR4R5R7Lr1,
                0x40f0 => Op::PushR4To7Lr1,
                _ => Op::Stm1,
            };
            mk(op, 13, 3, list.count_ones() * 4, list)
        }
        12 | 13 => {
            let op = match h & 0x1ff {
                0 => return SLOW,
                0x180 => Op::PopR7Pc,
                0x190 => Op::PopR4R7Pc,
                0x1b0 => Op::PopR4R5R7Pc,
                0x1f0 => Op::PopR4To7Pc,
                l if l & 0x100 != 0 => Op::LdmPc,
                _ => Op::Ldm1,
            };
            mk(op, 13, 1, (h & 0x1ff).count_ones() * 4, h & 0xff)
        }
        10 if h >> 6 & 3 == 0 => mk(Op::Rev1, r0, r3, 0, 0),
        15 if h & 0xf == 0 => mk(Op::Nop1, 0, 0, 0, 0),
        _ => SLOW,
    }
}

/// IT 块:块体同一条件时,把块体按「块内语义」译进各自的槽,IT 自己只负责「成立就往下走,不成立就整块跳过」。
/// 其余写法(带 E 的混合块、中途改标志、跨页……)整块走 step_one。
///
/// 直接跳进块体中间在架构上是 UNPREDICTABLE,编译器不会生成。
fn decode_it(hw: &impl Fn(u32) -> u32, pc: u32, ip: *mut Slot) -> Slot {
    let it = hw(pc);
    let (cond, mask) = (it >> 4 & 0xf, it & 0xf);
    let count = 4 - mask.trailing_zeros();
    // 掩码最低的 1 是结束标记,它上面的每一位都要等于条件的最低位
    let tail = mask >> (5 - count);
    if cond == 0xf || tail != if cond & 1 != 0 { (1 << (count - 1)) - 1 } else { 0 } {
        return SLOW;
    }
    let mut body = [(0, SLOW); 4];
    let mut at = pc + 2;
    for k in 0..count {
        // 留 4 字节:块体整个在本页之内
        if at >> 12 != pc >> 12 || at & 0xfff > 0xffc || STEP_ONLY_PCS.contains(&at) {
            return SLOW;
        }
        let h0 = hw(at);
        let (s, len) = if is_wide(h0) {
            (decode_t32(h0 << 16 | hw(at + 2), at, true), 4)
        } else {
            (decode_t16(h0, at, true), 2)
        };
        if op_of(s) == Op::Slow || is_it(h0) || (k + 1 < count && op_of(s) < Op::Nop1) {
            return SLOW;
        }
        body[k as usize] = ((at - pc) as usize / 2, s);
        at += len;
    }
    for &(i, s) in &body[..count as usize] {
        // Safety: 上面已确认块体整个在本页之内。
        unsafe { *ip.add(i) = s };
    }
    mk(Op::It, (at - pc) / 2 - 1, count, 0, cond_mask(cond))
}

// ==================== 译码:32 位 Thumb ====================

fn decode_t32(insn: u32, pc: u32, in_it: bool) -> Slot {
    let pc4 = pc.wrapping_add(4);
    match insn >> 24 & 0x1f {
        // LDM / STM
        8 | 9 if insn >> 22 & 1 == 0 => {
            let (rn, w, load) = (insn >> 16 & 0xf, insn >> 21 & 1, insn >> 20 & 1 != 0);
            match insn >> 23 & 3 {
                1 => decode_ldm(rn, insn & 0xffff, w, load, false),
                2 => decode_ldm(rn, insn & 0xffff, w, load, true),
                _ => SLOW,
            }
        }
        8 | 9 => decode_t32_dual(insn, pc4, in_it),
        10 | 11 => {
            let (rn, rd, rm) = (insn >> 16 & 0xf, insn >> 8 & 0xf, insn & 0xf);
            let imm5 = (insn >> 12 & 7) << 2 | insn >> 6 & 3;
            match t32_opc(insn) {
                Some(opc) => {
                    decode_dp_reg(opc, insn >> 20 & 1 != 0, rd, rn, rm, insn >> 4 & 3, imm5)
                }
                None => SLOW,
            }
        }
        12..=15 | 28..=31 => decode_vfp(insn, pc4),
        16..=23 if insn >> 15 & 1 != 0 => decode_t32_branch(insn, pc, in_it),
        16..=23 => decode_t32_imm(insn, pc4),
        24 | 25 => match insn >> 20 & 0x11 {
            0x10 => decode_vld1(insn),
            _ => decode_t32_ldst(insn, pc4),
        },
        26 => decode_t32_reg(insn),
        27 => decode_t32_mul(insn),
        _ => SLOW,
    }
}

/// 数据处理的操作号(修改立即数与移位寄存器两种编码相同)。
fn t32_opc(insn: u32) -> Option<u32> {
    let compare = insn >> 8 & 0xf == 15 && insn >> 20 & 1 != 0;
    let no_rn = insn >> 16 & 0xf == 15;
    Some(match insn >> 21 & 0xf {
        0 if compare => TST,
        0 => AND,
        1 => BIC,
        2 if no_rn => MOV,
        2 => ORR,
        3 if no_rn => MVN,
        3 => ORN,
        4 if compare => TEQ,
        4 => EOR,
        8 if compare => CMN,
        8 => ADD,
        10 => ADC,
        11 => SBC,
        13 if compare => CMP,
        13 => SUB,
        14 => RSB,
        _ => return None,
    })
}

/// 立即数数据处理。
fn decode_t32_imm(insn: u32, pc4: u32) -> Slot {
    let (rn, rd) = (insn >> 16 & 0xf, insn >> 8 & 0xf);
    let imm12 = (insn >> 26 & 1) << 11 | (insn >> 12 & 7) << 8 | insn & 0xff;
    if insn >> 25 & 1 == 0 {
        // 修改立即数
        let (imm, carry) = InterpreterCpu::thumb_expand_imm_c(imm12, false);
        let sc = if imm12 >> 10 != 0 { 1 + carry as u32 } else { 0 };
        return match t32_opc(insn) {
            Some(opc) => decode_dp_imm(opc, insn >> 20 & 1 != 0, rd, rn, imm, sc),
            None => SLOW,
        };
    }
    if rd == 15 {
        return SLOW;
    }
    let imm16 = rn << 12 | imm12;
    // 位域:lsb = 最低位,w = 宽度 - 1(BFI/BFC 则是最高位)
    let (lsb, w) = ((insn >> 12 & 7) << 2 | insn >> 6 & 3, insn & 0x1f);
    match insn >> 20 & 0x1f {
        op @ (0 | 10) => {
            let off = signed(imm12, (op == 0) as u32);
            if rn == 15 {
                mk(Op::MovI2, rd, 0, 0, (pc4 & !3).wrapping_add(off))
            } else {
                mk(Op::AddI2, rd, rn, 0, off)
            }
        }
        4 => mk(Op::MovI2, rd, 0, 0, imm16),
        12 => mk(Op::MovtI2, rd, 0, 0, imm16 << 16),
        // 字段超出 32 位是 UNPREDICTABLE,走 step_one
        op @ (20 | 28) if rn != 15 && lsb + w < 32 => {
            let op = if op == 20 { Op::Sbfx2 } else { Op::Ubfx2 };
            mk(op, rd, rn, 31 - lsb - w, 31 - w)
        }
        22 if w >= lsb => {
            let mask = u32::MAX >> (31 - (w - lsb)) << lsb;
            mk(if rn == 15 { Op::Bfc2 } else { Op::Bfi2 }, rd, rn, lsb, mask)
        }
        _ => SLOW,
    }
}

/// LDRD / STRD、TBB / TBH;独占访问走 step_one。
fn decode_t32_dual(insn: u32, pc4: u32, in_it: bool) -> Slot {
    let (rn, rt, rt2, rm) = (insn >> 16 & 0xf, insn >> 12 & 0xf, insn >> 8 & 0xf, insn & 0xf);
    if insn >> 20 & 0x1f == 0b01101 && insn >> 5 & 7 == 0 && rn == 15 && rm != 15 && !in_it {
        let op = if insn >> 4 & 1 == 0 { Op::TbbPc2 } else { Op::TbhPc2 };
        return mk(op, rm, 0, 0, pc4);
    }
    // 只收 [rn, #±imm8 * 4](P = 1,W = 0)
    if insn >> 24 & 1 == 0 || insn >> 21 & 1 != 0 || rn == 15 || rt == 15 || rt2 == 15 {
        return SLOW;
    }
    let off = signed((insn & 0xff) << 2, insn >> 23 & 1);
    mk(if insn >> 20 & 1 != 0 { Op::Ldrd2 } else { Op::Strd2 }, rt, rt2, rn, off)
}

/// 单寄存器读写。
fn decode_t32_ldst(insn: u32, pc4: u32) -> Slot {
    let (rn, rt, rm) = (insn >> 16 & 0xf, insn >> 12 & 0xf, insn & 0xf);
    let (size, load, sx) = (insn >> 21 & 3, insn >> 20 & 1 != 0, insn >> 24 & 1 != 0);
    let (imm12, imm8) = (insn & 0xfff, insn & 0xff);
    let word_load = load && size == 2 && !sx;
    if size == 3 {
        return SLOW;
    }
    if rn == 15 {
        let addr = (pc4 & !3).wrapping_add(signed(imm12, insn >> 23 & 1));
        return if word_load && rt != 15 { mk(Op::LdrC2, rt, 0, 0, addr) } else { SLOW };
    }
    if rt == 15 {
        // LDR.W pc,[rn,#imm] 是跳转;字节、半字形式其实是 PLD / PLI,保持 step_one 的处理
        let jump = word_load && insn >> 23 & 1 != 0;
        return if jump { mk(Op::LdrPcI2, 0, rn, 0, imm12) } else { SLOW };
    }
    if insn >> 23 & 1 != 0 {
        return decode_ldst_imm(size, load, sx, rt, rn, imm12);
    }
    if insn >> 11 & 1 == 0 {
        // [rn, rm, lsl #sh]
        let sh = insn >> 4 & 3;
        let op = match (load, sx, size) {
            _ if insn >> 6 & 0x1f != 0 || rm == 15 => return SLOW,
            (false, false, 0) => Op::StrbRS2,
            (false, false, 1) => Op::StrhRS2,
            (false, false, _) if sh == 0 => Op::StrR2,
            (false, false, _) => Op::StrRS2,
            (true, false, 0) => Op::LdrbRS2,
            (true, false, 1) => Op::LdrhRS2,
            (true, false, _) if sh == 0 => Op::LdrR2,
            (true, false, _) => Op::LdrRS2,
            (true, true, 0) => Op::LdrsbRS2,
            (true, true, 1) => Op::LdrshRS2,
            _ => return SLOW,
        };
        return mk(op, rt, rn, rm, sh);
    }
    let off = signed(imm8, insn >> 9 & 1);
    match (insn >> 10 & 1, insn >> 8 & 1) {
        (1, 0) => decode_ldst_imm(size, load, sx, rt, rn, off),
        _ if sx => SLOW,
        (p, _) => decode_ldst_wb(size, load, p == 1, rt, rn, off),
    }
}

/// 寄存器数据处理:按寄存器移位、扩展、CLZ、REV。
fn decode_t32_reg(insn: u32) -> Slot {
    let (rn, rd, rm) = (insn >> 16 & 0xf, insn >> 8 & 0xf, insn & 0xf);
    let (op1, op2) = (insn >> 20 & 0xf, insn >> 4 & 0xf);
    if rd == 15 || rm == 15 || insn >> 12 & 0xf != 15 {
        return SLOW;
    }
    match (op1, op2) {
        (0, 0) if rn != 15 => mk(Op::LslR2, rd, rn, rm, 0),
        (2, 0) if rn != 15 => mk(Op::LsrR2, rd, rn, rm, 0),
        (4, 0) if rn != 15 => mk(Op::AsrR2, rd, rn, rm, 0),
        (0..=7, 8..=15) => decode_extend(op1, rd, rn, rm, op2 & 3),
        (9, 8) => mk(Op::Rev2, rd, rm, 0, 0),
        (11, 8) => mk(Op::Clz2, rd, rm, 0, 0),
        _ => SLOW,
    }
}

/// 乘法。
fn decode_t32_mul(insn: u32) -> Slot {
    let (rn, ra, rd, rm) = (insn >> 16 & 0xf, insn >> 12 & 0xf, insn >> 8 & 0xf, insn & 0xf);
    if rn == 15 || rd == 15 || rm == 15 {
        return SLOW;
    }
    match (insn >> 20 & 0xf, insn >> 4 & 0xf) {
        (0, 0) if ra == 15 => mk(Op::Mul2, rd, rn, rm, 0),
        (0, 0) => mk(Op::Mla2, rd, rn, rm, ra),
        (0, 1) if ra != 15 => mk(Op::Mls2, rd, rn, rm, ra),
        (5, 0) => mk(Op::Smmla2, rd, rn, rm, ra),
        (8, 0) => decode_mull(Op::Smull2, ra, rd, rn, rm),
        (10, 0) => decode_mull(Op::Umull2, ra, rd, rn, rm),
        (12, 0) => decode_mull(Op::Smlal2, ra, rd, rn, rm),
        (14, 0) => decode_mull(Op::Umlal2, ra, rd, rn, rm),
        _ => SLOW,
    }
}

/// B.W、BL、BLX、屏障与提示。
fn decode_t32_branch(insn: u32, pc: u32, in_it: bool) -> Slot {
    let (s, j1, j2) = (insn >> 26 & 1, insn >> 13 & 1, insn >> 11 & 1);
    let pc4 = pc.wrapping_add(4);
    if insn >> 12 & 1 == 0 && insn >> 14 & 1 == 0 {
        let cond = insn >> 22 & 0xf;
        if cond >= 0xe {
            // 屏障、提示:step_one 也是整段当空操作
            return mk(Op::Nop2, 0, 0, 0, 0);
        }
        if in_it {
            return SLOW;
        }
        let off = s << 20 | j2 << 19 | j1 << 18 | (insn >> 16 & 0x3f) << 12 | (insn & 0x7ff) << 1;
        return branch_cond(Op::Bcc2, Op::BccFar2, cond, pc, pc4.wrapping_add(sext(off, 21)) | 1);
    }
    let hi = s << 24 | (1 ^ j1 ^ s) << 23 | (1 ^ j2 ^ s) << 22 | (insn >> 16 & 0x3ff) << 12;
    let off = sext(hi | (insn & 0x7ff) << 1, 25);
    match (insn >> 14 & 1, insn >> 12 & 1) {
        (0, _) => branch(Op::B, Op::BFar, 0, pc, pc4.wrapping_add(off) | 1),
        (_, 1) => branch(Op::Bl, Op::BlFar, 0, pc, pc4.wrapping_add(off) | 1),
        _ => {
            let target = (pc4 & !3).wrapping_add(off & !3);
            // 执行时会直接读目标那个字,高地址栈区留给 step_one
            if target < 0xe000_0000 {
                mk(Op::BlxArm, 0, 0, 0, target)
            } else {
                SLOW
            }
        }
    }
}

/// 译一条 32 位指令,并尽量把后面几条并进来(都要求在同一页):
///  - movw rd / movt rd / add rd,pc / ldr rt,[rd]
///  - vcmp(e).f32 / vmrs APSR_nzcv, fpscr
fn fuse_t32(hw: &impl Fn(u32) -> u32, insn: u32, pc: u32, null: u32) -> Slot {
    let s = decode_t32(insn, pc, false);
    // 往后第 i 个半字;越过页尾、或者那里有钩子,就给 0xffff(与下面要并的指令都不匹配)
    let at = |i: u32| {
        let p = pc.wrapping_add(i * 2);
        if (pc & 0xfff) + i * 2 < 0x1000 && !STEP_ONLY_PCS.contains(&p) { hw(p) } else { 0xffff }
    };
    let same = s & !0xff;
    match op_of(s) {
        Op::VcmpS2 if (at(2), at(3)) == (0xeef1, 0xfa10) => return same | Op::VcmpSM4 as u64,
        Op::VcmpSZ2 if (at(2), at(3)) == (0xeef1, 0xfa10) => return same | Op::VcmpSZM4 as u64,
        // 只认 MOVW 编码(MovI2 也可能来自 mov.w / adr)
        Op::MovI2 if insn & 0xfbf0_8000 == 0xf240_0000 => {}
        _ => return s,
    }
    let rd = insn >> 8 & 0xf;
    let movt = at(2) << 16 | at(3);
    if movt & 0xfbf0_8f00 != 0xf2c0_0000 | rd << 8 {
        return s;
    }
    let hi = (movt >> 16 & 0xf) << 12
        | (movt >> 26 & 1) << 11
        | (movt >> 12 & 7) << 8
        | movt & 0xff;
    let v = hi << 16 | (s >> 32) as u32;
    if at(4) != 0x4478 | (rd & 8) << 4 | rd & 7 {
        return mk(Op::MovC4, rd, 0, 0, v);
    }
    let v = v.wrapping_add(pc.wrapping_add(12));
    // 常量地址落在空页或最顶端时不并 ldr,让它单独执行、单独报错
    if (null..TOP).contains(&v) {
        let (h5, h6) = (at(5), at(6));
        if rd < 8 && h5 & 0xfff8 == 0x6800 | rd << 3 {
            return mk(Op::LdrC6, rd, h5 & 7, 0, v);
        }
        if h5 == 0xf8d0 | rd && h6 & 0xfff == 0 && h6 >> 12 != 15 {
            return mk(Op::LdrC7, rd, h6 >> 12, 0, v);
        }
    }
    mk(Op::MovC5, rd, 0, 0, v)
}

// ==================== 译码:VFP / NEON ====================
// ARM 与 Thumb-2 的 VFP 编码只有最高 4 位不同,两边共用。

/// S / D 寄存器号(四位字段 + 一位)→ 寄存器表下标。
fn sreg(v: u32, x: u32) -> u32 {
    S0 + (v << 1 | x)
}
fn dreg(v: u32, x: u32) -> u32 {
    S0 + 2 * (x << 4 | v)
}

/// `pc_read`:本条指令读 PC 的值(Thumb = pc + 4,ARM = pc + 8)。
fn decode_vfp(insn: u32, pc_read: u32) -> Slot {
    if matches!(insn >> 24, 0xef | 0xff) {
        return decode_neon_dp(insn);
    }
    if insn >> 28 != 0xe || insn >> 9 & 7 != 0b101 {
        return SLOW;
    }
    let dbl = insn >> 8 & 1 != 0;
    let (vd, vn, vm) = (insn >> 12 & 0xf, insn >> 16 & 0xf, insn & 0xf);
    let (db, nb, mb) = (insn >> 22 & 1, insn >> 7 & 1, insn >> 5 & 1);
    match insn >> 24 & 0xf {
        12 | 13 => return decode_vfp_ldst(insn, pc_read, dbl),
        14 if insn >> 4 & 1 != 0 => return decode_vfp_xfer(insn, dbl),
        14 => {}
        _ => return SLOW,
    }
    let reg = if dbl { dreg } else { sreg };
    let pick = |single: Op, double: Op| if dbl { double } else { single };
    let (rd, rn, rm) = (reg(vd, db), reg(vn, nb), reg(vm, mb));
    // 类型转换里固定是单精度 / 整数的那一侧
    let (sd, sm) = (sreg(vd, db), sreg(vm, mb));
    let op3 = insn >> 6 & 1;
    let three = |single: Op, double: Op| mk(pick(single, double), rd, rn, rm, 0);
    match (insn >> 20 & 0b1011, op3) {
        (3, 0) => return three(Op::VaddS2, Op::VaddD2),
        (3, _) => return three(Op::VsubS2, Op::VsubD2),
        (2, 0) => return three(Op::VmulS2, Op::VmulD2),
        (2, _) => return three(Op::VnmulS2, Op::VnmulD2),
        (8, 0) => return three(Op::VdivS2, Op::VdivD2),
        (0, 0) => return three(Op::VmlaS2, Op::VmlaD2),
        (0, _) => return three(Op::VmlsS2, Op::VmlsD2),
        (11, 0) if insn >> 4 & 0xf != 0 => return SLOW,
        (11, 0) => {
            let imm8 = vn << 4 | vm;
            return if dbl {
                mk(Op::MovDI2, rd, 0, 0, (vfp_expand_imm64(imm8) >> 32) as u32)
            } else {
                mk(Op::MovI2, rd, 0, 0, vfp_expand_imm32(imm8))
            };
        }
        (11, _) => {}
        _ => return SLOW,
    }
    let two = |single: Op, double: Op, d: u32, m: u32| mk(pick(single, double), d, m, 0, 0);
    match (vn, nb) {
        (0, 0) => two(Op::MovR2, Op::MovD2, rd, rm),
        (0, _) => two(Op::VabsS2, Op::VabsD2, rd, rm),
        (1, 0) => two(Op::VnegS2, Op::VnegD2, rd, rm),
        (1, _) => two(Op::VsqrtS2, Op::VsqrtD2, rd, rm),
        (4, _) => two(Op::VcmpS2, Op::VcmpD2, rd, rm),
        (5, _) => two(Op::VcmpSZ2, Op::VcmpDZ2, rd, 0),
        (7, 1) if dbl => mk(Op::CvtDS2, sd, rm, 0, 0),
        (7, 1) => mk(Op::CvtSD2, dreg(vd, db), rm, 0, 0),
        (8, 1) => two(Op::CvtIS2, Op::CvtID2, rd, sm),
        (8, _) => two(Op::CvtUS2, Op::CvtUD2, rd, sm),
        // VCVTR(nb == 0,按 FPSCR 舍入)走 step_one
        (12, 1) => two(Op::CvtSU2, Op::CvtDU2, sd, rm),
        (13, 1) => two(Op::CvtSI2, Op::CvtDI2, sd, rm),
        _ => SLOW,
    }
}

fn decode_vfp_ldst(insn: u32, pc_read: u32, dbl: bool) -> Slot {
    let (p, u, w) = (insn >> 24 & 1, insn >> 23 & 1, insn >> 21 & 1);
    let (d, load) = (insn >> 22 & 1, insn >> 20 & 1 != 0);
    let (rn, vd, imm8) = (insn >> 16 & 0xf, insn >> 12 & 0xf, insn & 0xff);
    let first = if dbl { dreg(vd, d) } else { sreg(vd, d) };
    match (p, u, w) {
        // VMOV:两个核心寄存器 ↔ D(或一对 S)
        (0, 0, 0) => {
            let (rt, rt2, vm, mb) = (vd, rn, insn & 0xf, insn >> 5 & 1);
            let idx = if dbl { dreg(vm, mb) } else { sreg(vm, mb) };
            if d == 0
                || insn >> 4 & 0xd != 1
                || rt == 15
                || rt2 == 15
                || (!dbl && idx == S0 + 31)
                || (load && rt == rt2)
            {
                return SLOW;
            }
            mk(if load { Op::VmovRRD2 } else { Op::VmovDRR2 }, idx, rt, rt2, 0)
        }
        // VLDR / VSTR
        (1, _, 0) => {
            let off = signed(imm8 << 2, u);
            let addr = (pc_read & !3).wrapping_add(off);
            match (load, dbl) {
                (true, false) if rn == 15 => mk(Op::VldrSC2, first, 0, 0, addr),
                (true, true) if rn == 15 => mk(Op::VldrDC2, first, 0, 0, addr),
                _ if rn == 15 => SLOW,
                (true, false) => mk(Op::VldrS2, first, rn, 0, off),
                (true, true) => mk(Op::VldrD2, first, rn, 0, off),
                (false, false) => mk(Op::VstrS2, first, rn, 0, off),
                (false, true) => mk(Op::VstrD2, first, rn, 0, off),
            }
        }
        // VLDM / VSTM:IA(可回写)与 DB!
        (0, 1, _) | (1, 0, 1) => {
            let end = S0 + if dbl { 64 } else { 32 };
            if rn == 15 || !(1..=32).contains(&imm8) || first + imm8 > end || (dbl && imm8 & 1 != 0)
            {
                return SLOW;
            }
            mk(if load { Op::Vldm2 } else { Op::Vstm2 }, first, rn, imm8, w | p << 1)
        }
        _ => SLOW,
    }
}

/// 核心寄存器 ↔ 单精度寄存器 / 双精度的半边 / FPSCR。
fn decode_vfp_xfer(insn: u32, dbl: bool) -> Slot {
    let (load, op) = (insn >> 20 & 1 != 0, insn >> 21 & 7);
    let (rt, vn, nb) = (insn >> 12 & 0xf, insn >> 16 & 0xf, insn >> 7 & 1);
    if op == 7 {
        return match (load, rt) {
            _ if vn != 1 => SLOW,
            (true, 15) => mk(Op::VmrsF2, 0, 0, 0, 0),
            (true, _) => mk(Op::VmrsR2, rt, 0, 0, 0),
            (false, 15) => SLOW,
            (false, _) => mk(Op::VmsrR2, rt, 0, 0, 0),
        };
    }
    let idx = match (dbl, op) {
        _ if insn >> 5 & 3 != 0 || rt == 15 => return SLOW,
        (false, 0) => sreg(vn, nb),
        (true, 0 | 1) => dreg(vn, nb) + op,
        _ => return SLOW,
    };
    if load {
        mk(Op::MovR2, rt, idx, 0, 0)
    } else {
        mk(Op::MovR2, idx, rt, 0, 0)
    }
}

/// NEON 数据处理里游戏用到的那几类(仅 Thumb 编码)。判断顺序与 `neon_data_proc` 一致。
fn decode_neon_dp(insn: u32) -> Slot {
    let (u, q, bit4, cmode) = (insn >> 28 & 1, insn >> 6 & 1, insn >> 4 & 1, insn >> 8 & 0xf);
    let rd = dreg(insn >> 12 & 0xf, insn >> 22 & 1);
    let rn = dreg(insn >> 16 & 0xf, insn >> 7 & 1);
    let rm = dreg(insn & 0xf, insn >> 5 & 1);
    let lanes = 2 + 2 * q;
    // 四字形式要求 D 寄存器号为偶数(下标是 4 的倍数)
    let odd = |regs: u32| q == 1 && regs & 3 != 0;
    let pick = |d: Op, quad: Op| if q == 1 { quad } else { d };
    let sz = insn >> 20 & 3;
    if insn >> 23 & 1 == 0 {
        let op = match (cmode, bit4, u, sz) {
            _ if odd(rd | rn | rm) => return SLOW,
            (13, 0, 0, 0) => pick(Op::NaddD2, Op::NaddQ2),
            (13, 0, 0, 2) => pick(Op::NsubD2, Op::NsubQ2),
            (13, 1, 1, 0) => pick(Op::NmulD2, Op::NmulQ2),
            (1, 1, 0, 2) if rn == rm => {
                return mk(pick(Op::MovD2, Op::MovQ2), rd, rm, 0, 0);
            }
            (1, 1, 0, _) => Op::Nbit2,
            _ => return SLOW,
        };
        return mk(op, rd, rn, rm, sz | q << 8);
    }
    if sz == 3 && insn >> 18 & 3 == 2 {
        return match (insn >> 16 & 3, insn >> 7 & 0x1f) {
            _ if odd(rd | rm) || bit4 != 0 || u == 0 => SLOW,
            (1, 14) => mk(Op::Nabs2, rd, rm, lanes, 0),
            (1, 15) => mk(Op::Nneg2, rd, rm, lanes, 0),
            (3, k @ 12..=15) => mk(Op::Ncvt2, rd, rm, lanes, k & 3),
            _ => SLOW,
        };
    }
    if insn >> 19 & 7 == 0 && insn >> 7 & 1 == 0 && bit4 == 1 {
        let imm8 = u << 7 | (insn >> 16 & 7) << 4 | insn & 0xf;
        let (v, ok) = neon_modimm(cmode, insn >> 5 & 1, imm8);
        // cmode 末位为 1(1111 除外)其实是 VORR / VBIC 立即数,走 step_one
        if !ok || v as u32 != (v >> 32) as u32 || odd(rd) || (cmode & 1 != 0 && cmode != 15) {
            return SLOW;
        }
        return mk(pick(Op::MovDrep2, Op::MovQrep2), rd, 0, 0, v as u32);
    }
    SLOW
}

/// VLD1 / VST1(多个单元素)。
fn decode_vld1(insn: u32) -> Slot {
    let (rn, rm) = (insn >> 16 & 0xf, insn & 0xf);
    let first = dreg(insn >> 12 & 0xf, insn >> 22 & 1);
    let regs = match insn >> 8 & 0xf {
        7 => 1,
        10 => 2,
        6 => 3,
        2 => 4,
        _ => return SLOW,
    };
    if insn >> 23 & 1 != 0 || rn == 15 || first + 2 * regs > S0 + 64 {
        return SLOW;
    }
    mk(if insn >> 21 & 1 == 1 { Op::VldN2 } else { Op::VstN2 }, first, rn, rm, regs)
}

// ==================== 译码:ARM ====================
// 游戏本体是 Thumb;ARM 只有桩和 libgcc(整数除法等)。

/// 只收无条件(0xE)编码与 B<cond>;其他带条件的指令由 [decode] 包一层 [Op::Cond2]。
fn decode_a32(insn: u32, pc: u32) -> Slot {
    let pc8 = pc.wrapping_add(8);
    let (cond, link) = (insn >> 28, insn >> 24 & 1);
    let target = pc8.wrapping_add(sext(insn, 24) << 2);
    let (rn, rd, rm) = (insn >> 16 & 0xf, insn >> 12 & 0xf, insn & 0xf);
    let (s, opc) = (insn >> 20 & 1 != 0, insn >> 21 & 0xf);
    match insn >> 25 & 7 {
        // BLX 立即数:切到 Thumb,H 位在 bit24
        5 if cond == 15 => mk(Op::BlFar, 0, 0, 0, target.wrapping_add(link << 1) | 1),
        5 if link == 1 => mk(Op::BlFar, 0, 0, 0, target),
        5 if cond == 14 => mk(Op::BFar, 0, 0, 0, target),
        5 => branch_cond(Op::Bcc2, Op::BccFar2, cond, pc, target),
        _ if cond != 14 => SLOW,
        0 if insn & 0x0fff_ffd0 == 0x012f_ff10 && rm != 15 => {
            mk(if insn & 0x20 == 0 { Op::Bx } else { Op::BlxRA2 }, rm, 0, 0, 0)
        }
        0 if insn & 0x0fff_0ff0 == 0x016f_0f10 && rm != 15 && rd != 15 => {
            mk(Op::Clz2, rd, rm, 0, 0)
        }
        0 if insn & 0x90 == 0x90 => decode_a32_mul_half(insn),
        // 移位量在寄存器里、以及 MRS / MSR 一类(比较运算却不带 S)走 step_one
        0 if insn & 0x10 != 0 || (is_compare(opc) && !s) => SLOW,
        0 => {
            let (st, imm5) = (insn >> 5 & 3, insn >> 7 & 0x1f);
            match rd {
                // PC 相对寻址
                15 if rn == 15 && opc == ADD && !s && st == 0 && rm != 15 => {
                    mk(Op::AddPc2, rm, 0, imm5, pc8)
                }
                0..=14 if rn == 15 && opc == ADD && !s && st == 0 && imm5 == 0 && rm != 15 => {
                    mk(Op::AddI2, rd, rm, 0, pc8)
                }
                _ => decode_dp_reg(opc, s, rd, rn, rm, st, imm5),
            }
        }
        // MOVW / MOVT
        1 if insn >> 20 & 0b1_1011 == 0b1_0000 => {
            let imm16 = rn << 12 | insn & 0xfff;
            match insn >> 22 & 1 {
                _ if rd == 15 => SLOW,
                0 => mk(Op::MovI2, rd, 0, 0, imm16),
                _ => mk(Op::MovtI2, rd, 0, 0, imm16 << 16),
            }
        }
        1 if is_compare(opc) && !s => SLOW,
        1 => {
            let rot = insn >> 7 & 0x1e;
            let imm = (insn & 0xff).rotate_right(rot);
            if rn == 15 && rd != 15 && !s && matches!(opc, ADD | SUB) {
                let off = signed(imm, (opc == ADD) as u32);
                return mk(Op::MovI2, rd, 0, 0, pc8.wrapping_add(off));
            }
            decode_dp_imm(opc, s, rd, rn, imm, if rot == 0 { 0 } else { 1 + (imm >> 31) })
        }
        2 | 3 => decode_a32_ldst(insn, pc8),
        // LDM / STM:P != U 才是 IA(P=0 U=1)或 DB(P=1 U=0)
        4 if insn >> 22 & 1 == 0 && (insn >> 23 & 3).count_ones() == 1 => {
            decode_ldm(rn, insn & 0xffff, insn >> 21 & 1, s, link == 1)
        }
        4 => SLOW,
        7 if link == 1 => mk(Op::Svc, 0, 0, 0, insn & 0x00ff_ffff),
        _ => decode_vfp(insn, pc8),
    }
}

/// 字、字节读写与不带累加的扩展。
fn decode_a32_ldst(insn: u32, pc8: u32) -> Slot {
    let (rn, rt, rm) = (insn >> 16 & 0xf, insn >> 12 & 0xf, insn & 0xf);
    let (p, u, w) = (insn >> 24 & 1, insn >> 23 & 1, insn >> 21 & 1);
    let (size, load) = (if insn >> 22 & 1 != 0 { 0 } else { 2 }, insn >> 20 & 1 != 0);
    let word_load = load && size == 2;
    if insn >> 25 & 1 != 0 {
        if rt == 15 || rm == 15 {
            return SLOW;
        }
        if insn >> 4 & 1 != 0 {
            let kind = match insn >> 20 & 0xff {
                0x6a => 4,
                0x6b => 0,
                0x6e => 5,
                0x6f => 1,
                _ => return SLOW,
            };
            if insn & 0x3f0 != 0x70 || rn != 15 {
                return SLOW;
            }
            return decode_extend(kind, rt, 15, rm, insn >> 10 & 3);
        }
        // [rn, rm, lsl #sh]
        if p == 0 || w != 0 || u == 0 || insn >> 5 & 3 != 0 || rn == 15 {
            return SLOW;
        }
        let op = match (load, size) {
            (true, 0) => Op::LdrbRS2,
            (true, _) => Op::LdrRS2,
            (false, 0) => Op::StrbRS2,
            (false, _) => Op::StrRS2,
        };
        return mk(op, rt, rn, rm, insn >> 7 & 0x1f);
    }
    let off = signed(insn & 0xfff, u);
    match (p, w) {
        (1, 0) if rn == 15 && word_load && rt != 15 => {
            mk(Op::LdrC2, rt, 0, 0, (pc8 & !3).wrapping_add(off))
        }
        _ if rn == 15 => SLOW,
        (1, 0) if rt == 15 && word_load => mk(Op::LdrPcI2, 0, rn, 0, off),
        (0, _) if rt == 15 && word_load => mk(Op::LdrPcPost2, 0, rn, 0, off),
        _ if rt == 15 => SLOW,
        (1, 0) => decode_ldst_imm(size, load, false, rt, rn, off),
        _ => decode_ldst_wb(size, load, p != 0, rt, rn, off),
    }
}

/// 乘法(带 S 的走 step_one)与半字、带符号字节读写(只收立即数偏移、不回写)。
fn decode_a32_mul_half(insn: u32) -> Slot {
    let (hi, lo, rs, rm) = (insn >> 16 & 0xf, insn >> 12 & 0xf, insn >> 8 & 0xf, insn & 0xf);
    let bit20 = insn >> 20 & 1 != 0;
    let kind = insn >> 5 & 3;
    if kind != 0 {
        let (rn, rt, off) = (hi, lo, signed(rs << 4 | rm, insn >> 23 & 1));
        let plain = insn >> 21 & 0b1011 == 0b1010;
        if !plain || rn == 15 || rt == 15 || (!bit20 && kind != 1) {
            return SLOW;
        }
        // kind:1 = 无符号半字,2 = 带符号字节,3 = 带符号半字
        return decode_ldst_imm((kind != 2) as u32, bit20, kind != 1, rt, rn, off);
    }
    if bit20 || hi == 15 || rs == 15 || rm == 15 {
        return SLOW;
    }
    match insn >> 21 & 0xf {
        0 => mk(Op::Mul2, hi, rm, rs, 0),
        1 if lo != 15 => mk(Op::Mla2, hi, rm, rs, lo),
        4 => decode_mull(Op::Umull2, lo, hi, rm, rs),
        5 => decode_mull(Op::Umlal2, lo, hi, rm, rs),
        6 => decode_mull(Op::Smull2, lo, hi, rm, rs),
        7 => decode_mull(Op::Smlal2, lo, hi, rm, rs),
        _ => SLOW,
    }
}
