/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! CPU emulation.
//!
//! Two interchangeable backends, selected at compile time by Cargo feature:
//!  - `cpu_dynarmic` (default on desktop/Android): the C++ dynarmic JIT.
//!  - `cpu_interpreter` (iOS): a pure-Rust ARMv7 interpreter. iOS 18.4+/TXM
//!    forbids JIT for sideloaded apps even with a debugger (CS_DEBUGGED set,
//!    JIT page execution still faults), so a software interpreter is the only
//!    way to run on modern devices. See src/cpu/interpreter/.
//!
//! iPhone OS apps used either ARMv6 or ARMv7-A, which are both 32-bit ISAs.
//! For the moment, only ARMv6 has been tested.

use crate::abi::GuestFunction;
#[allow(unused_imports)]
use crate::mem::{ConstPtr, GuestUSize, Mem, MutPtr, Ptr, SafeRead, SafeWrite};

// Import functions from C++ (dynarmic backend only).
#[cfg(feature = "cpu_dynarmic")]
use touchHLE_dynarmic_wrapper::*;

#[cfg(feature = "cpu_interpreter")]
mod interpreter;

type VAddr = u32;

/// State container used to swap CPU context on guest thread switches.
/// dynarmic backend: the C++ context struct; interpreter backend: a pure-Rust
/// `#[repr(C)]` equivalent.
// When both backends are compiled (differential test build) the unified `Cpu`
// uses the interpreter, so CpuContext must be the interpreter's too — keep this
// in sync with the `inner`/method cfgs below. The dynarmic harness reads its
// context via the raw FFI, not through this alias.
#[cfg(feature = "cpu_interpreter")]
pub type CpuContext = interpreter::CpuContext;
#[cfg(all(feature = "cpu_dynarmic", not(feature = "cpu_interpreter")))]
pub type CpuContext = touchHLE_DynarmicContext;

// ---- dynarmic memory-access callbacks (called from the C++ side) ----
// Only needed by the dynarmic backend. `#[no_mangle]` keeps the exported symbol
// names correct even though the items live inside a module.
#[cfg(feature = "cpu_dynarmic")]
mod dynarmic_callbacks {
    use super::*;

    fn touchHLE_cpu_read_impl<T: SafeRead + Default>(
        mem: *mut touchHLE_Mem,
        addr: VAddr,
        error: *mut bool,
    ) -> T {
        // If a panic occurs (probably due to a null-pointer access), we can't let
        // it keep unwinding as it will hit non-Rust stack frames (dynarmic).
        // Instead we catch the unwind and then tell the C++ code a problem occurred
        // so it can immediately halt CPU execution and then panic itself, now
        // with only Rust stack frames to worry about and with CPU state information
        // available that's useful for debugging.
        //
        // TODO: Disable this in debug mode? This relies on dynarmic's
        // check_halt_on_memory_access option which surely has a significant
        // performance impact.
        //
        // I'm not sure if this actually is unwind-safe, but considering
        // the emulator will crash anyway, maybe this is okay.
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mem = unsafe { &mut *mem.cast::<Mem>() };
            let ptr: ConstPtr<T> = Ptr::from_bits(addr);
            mem.read(ptr)
        }));
        unsafe {
            error.write(res.is_err());
        }
        res.unwrap_or_default()
    }

    fn touchHLE_cpu_write_impl<T: SafeWrite>(mem: *mut touchHLE_Mem, addr: VAddr, value: T) -> bool {
        // See comments above about catch_unwind
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mem = unsafe { &mut *mem.cast::<Mem>() };
            let ptr: MutPtr<T> = Ptr::from_bits(addr);
            mem.write(ptr, value)
        }));
        res.is_err()
    }

    // Export functions for use by C++
    #[no_mangle]
    extern "C" fn touchHLE_cpu_read_u8(mem: *mut touchHLE_Mem, addr: VAddr, error: *mut bool) -> u8 {
        touchHLE_cpu_read_impl(mem, addr, error)
    }
    #[no_mangle]
    extern "C" fn touchHLE_cpu_read_u16(mem: *mut touchHLE_Mem, addr: VAddr, error: *mut bool) -> u16 {
        touchHLE_cpu_read_impl(mem, addr, error)
    }
    #[no_mangle]
    extern "C" fn touchHLE_cpu_read_u32(mem: *mut touchHLE_Mem, addr: VAddr, error: *mut bool) -> u32 {
        touchHLE_cpu_read_impl(mem, addr, error)
    }
    #[no_mangle]
    extern "C" fn touchHLE_cpu_read_u64(mem: *mut touchHLE_Mem, addr: VAddr, error: *mut bool) -> u64 {
        touchHLE_cpu_read_impl(mem, addr, error)
    }
    #[no_mangle]
    extern "C" fn touchHLE_cpu_write_u8(mem: *mut touchHLE_Mem, addr: VAddr, value: u8) -> bool {
        touchHLE_cpu_write_impl(mem, addr, value)
    }
    #[no_mangle]
    extern "C" fn touchHLE_cpu_write_u16(mem: *mut touchHLE_Mem, addr: VAddr, value: u16) -> bool {
        touchHLE_cpu_write_impl(mem, addr, value)
    }
    #[no_mangle]
    extern "C" fn touchHLE_cpu_write_u32(mem: *mut touchHLE_Mem, addr: VAddr, value: u32) -> bool {
        touchHLE_cpu_write_impl(mem, addr, value)
    }
    #[no_mangle]
    extern "C" fn touchHLE_cpu_write_u64(mem: *mut touchHLE_Mem, addr: VAddr, value: u64) -> bool {
        touchHLE_cpu_write_impl(mem, addr, value)
    }
}

pub struct Cpu {
    #[cfg(all(feature = "cpu_dynarmic", not(feature = "cpu_interpreter")))]
    dynarmic_wrapper: *mut touchHLE_DynarmicWrapper,
    /// dynarmic 状态里 R0–R15 数组的地址。它在 JIT 对象里的位置建好后就不再变
    /// (`swap_context` 只搬内容),所以只在 [Self::new] 里取一次:一条 guest 消息要读写寄存器
    /// 十来次,每次都穿两层跨语言调用去问同一个地址是白付的。
    #[cfg(all(feature = "cpu_dynarmic", not(feature = "cpu_interpreter")))]
    regs_ptr: std::ptr::NonNull<[u32; 16]>,
    #[cfg(feature = "cpu_interpreter")]
    inner: Box<interpreter::InterpreterCpu>,
    /// Copy of the direct memory access pointer used to check it has not
    /// changed. If this is null, direct memory access is not in use.
    direct_memory_access_ptr: *const std::ffi::c_void,
}

#[cfg(all(feature = "cpu_dynarmic", not(feature = "cpu_interpreter")))]
impl Drop for Cpu {
    fn drop(&mut self) {
        unsafe { touchHLE_DynarmicWrapper_delete(self.dynarmic_wrapper) }
    }
}

/// Why CPU execution ended.
#[derive(Debug)]
pub enum CpuState {
    /// Execution halted due to using up all remaining ticks (normal execution)
    /// or after the single instruction was executed (step execution).
    Normal,
    /// SVC instruction encountered.
    Svc(u32),
    /// An error was encountered.
    Error(CpuError),
}

/// A reason that can cause CPU execution to be interrupted.
#[derive(Debug, Clone, PartialEq)]
pub enum CpuError {
    /// Memory error during execution (probably a null page access).
    MemoryError,
    /// Undefined instruction (perhaps from a GDB software breakpoint).
    UndefinedInstruction,
    /// Breakpoint (`bkpt` instruction).
    Breakpoint,
}

impl Cpu {
    /// The register number of the stack pointer.
    pub const SP: usize = 13;
    /// The register number of the link register.
    #[allow(unused)]
    pub const LR: usize = 14;
    /// The register number of the program counter.
    pub const PC: usize = 15;

    /// When this bit is set in CPSR, the CPU is in Thumb mode.
    pub const CPSR_THUMB: u32 = 0x00000020;

    /// When this bit is set in CPSR, the CPU is in user mode.
    pub const CPSR_USER_MODE: u32 = 0x00000010;

    /// Construct a new CPU instance. If a mutable reference to a [Mem] instance
    /// is provided, direct memory access is enabled, and the CPU instance
    /// becomes bound to that [Mem] instance (subsequent calls must use the same
    /// one).
    pub fn new(direct_memory_access: Option<&mut Mem>) -> Cpu {
        // Null page count is in pages rather than bytes. Mem ensures it is
        // page aligned.
        let null_page_count: usize = direct_memory_access
            .as_ref()
            .map_or(0, |mem| mem.null_segment_size() / 0x1000)
            .try_into()
            .unwrap();
        // Safety: the direct memory access pointer will be retained directly by
        // the dynarmic wrapper and indirectly by cached JIT code, so we must
        // ensure we only execute the CPU while holding a &mut on the Mem object
        // to which that pointer belongs.
        let direct_memory_access_ptr = direct_memory_access
            .map_or(std::ptr::null_mut(), |mem| unsafe {
                mem.direct_memory_access_ptr()
            });

        #[cfg(all(feature = "cpu_dynarmic", not(feature = "cpu_interpreter")))]
        {
            let dynarmic_wrapper =
                unsafe { touchHLE_DynarmicWrapper_new(direct_memory_access_ptr, null_page_count) };
            let regs_ptr = unsafe { touchHLE_DynarmicWrapper_regs_mut(dynarmic_wrapper) };
            return Cpu {
                dynarmic_wrapper,
                regs_ptr: std::ptr::NonNull::new(regs_ptr.cast::<[u32; 16]>()).unwrap(),
                direct_memory_access_ptr,
            };
        }
        #[cfg(feature = "cpu_interpreter")]
        {
            return Cpu {
                inner: interpreter::InterpreterCpu::new(null_page_count as u32),
                direct_memory_access_ptr,
            };
        }
    }

    #[inline(always)]
    pub fn regs(&self) -> &[u32; 16] {
        // Safety: 地址见 regs_ptr 的说明;借用挂在 &self 上,和 &mut self 的执行互斥。
        #[cfg(all(feature = "cpu_dynarmic", not(feature = "cpu_interpreter")))]
        return unsafe { self.regs_ptr.as_ref() };
        #[cfg(feature = "cpu_interpreter")]
        return self.inner.regs();
    }
    #[inline(always)]
    pub fn regs_mut(&mut self) -> &mut [u32; 16] {
        // Safety: 同上。
        #[cfg(all(feature = "cpu_dynarmic", not(feature = "cpu_interpreter")))]
        return unsafe { self.regs_ptr.as_mut() };
        #[cfg(feature = "cpu_interpreter")]
        return self.inner.regs_mut();
    }

    /// Dump the registers of the current cpu to the log output.
    /// Silently ignores panics.
    pub fn dump_regs(&self) {
        let regs = self.regs();
        Self::echo_regs(regs);
    }

    /// [P1 debug] Dump the interpreter's recent-instruction ring buffer. No-op
    /// on the dynarmic backend (it keeps no such trace).
    pub fn dump_interp_trace(&self) {
        #[cfg(feature = "cpu_interpreter")]
        self.inner.dump_trace();
    }

    pub fn echo_regs(regs: &[u32; 16]) {
        // Silently ignore panics so it's safe to use in contexts where we
        // can't panic.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            for row in 0..4 {
                use std::fmt::Write;
                let mut line = String::new();
                for col in 0..4 {
                    let reg_idx = row * 4 + col;
                    match reg_idx {
                        Self::SP => write!(&mut line, "\t SP: "),
                        Self::LR => write!(&mut line, "\t LR: "),
                        Self::PC => write!(&mut line, "\t PC: "),
                        _ if reg_idx <= 9 => write!(&mut line, "\t R{reg_idx}: "),
                        _ => write!(&mut line, "\tR{reg_idx}: "),
                    }
                    .unwrap();
                    write!(&mut line, "{:#010x}", regs[reg_idx]).unwrap();
                }
                echo!("{}", line);
            }
        }));
    }

    pub fn cpsr(&self) -> u32 {
        #[cfg(all(feature = "cpu_dynarmic", not(feature = "cpu_interpreter")))]
        return unsafe { touchHLE_DynarmicWrapper_cpsr(self.dynarmic_wrapper) };
        #[cfg(feature = "cpu_interpreter")]
        return self.inner.cpsr();
    }
    pub fn set_cpsr(&mut self, cpsr: u32) {
        #[cfg(all(feature = "cpu_dynarmic", not(feature = "cpu_interpreter")))]
        unsafe {
            touchHLE_DynarmicWrapper_set_cpsr(self.dynarmic_wrapper, cpsr)
        }
        #[cfg(feature = "cpu_interpreter")]
        self.inner.set_cpsr(cpsr);
    }

    /// Swap the current state of the CPU (registers etc) with the state stored
    /// in the context object.
    pub fn swap_context(&mut self, context: &mut CpuContext) {
        #[cfg(all(feature = "cpu_dynarmic", not(feature = "cpu_interpreter")))]
        unsafe {
            touchHLE_DynarmicWrapper_swap_context(self.dynarmic_wrapper, context)
        }
        #[cfg(feature = "cpu_interpreter")]
        self.inner.swap_context(context);
    }

    /// Set PC and the Thumb flag for executing a guest function. Note that this
    /// does not touch LR.
    pub fn branch(&mut self, new_pc: GuestFunction) {
        let cpsr = self.cpsr();
        self.branch_with_known_cpsr(new_pc, cpsr);
    }

    /// The body of [Self::branch]. `cpsr` must be the current CPSR value.
    ///
    /// dynarmic 不直接存 CPSR,读和写各要拼装/拆分六个字段,所以调用方已经读过就传进来;
    /// Thumb 位没变时写回去的是同一个值,直接省掉(宿主桩和返回宿主例程都是 Arm 代码,
    /// 每次宿主调客体返回时都是这种情况)。
    #[inline(always)]
    fn branch_with_known_cpsr(&mut self, new_pc: GuestFunction, cpsr: u32) {
        self.regs_mut()[Self::PC] = new_pc.addr_without_thumb_bit();
        let new_cpsr = (cpsr & !Self::CPSR_THUMB) | ((new_pc.is_thumb() as u32) * Self::CPSR_THUMB);
        if new_cpsr != cpsr {
            self.set_cpsr(new_cpsr);
        }
    }

    /// Set the PC and Thumb flag (like [Self::branch]), but also set the LR,
    /// and return the original PC and LR.
    pub fn branch_with_link(
        &mut self,
        new_pc: GuestFunction,
        new_lr: GuestFunction,
    ) -> (GuestFunction, GuestFunction) {
        let cpsr = self.cpsr();
        let regs = self.regs_mut();
        let old_pc =
            GuestFunction::from_addr_and_thumb_flag(regs[Self::PC], cpsr & Self::CPSR_THUMB != 0);
        let old_lr = GuestFunction::from_addr_with_thumb_bit(regs[Self::LR]);
        regs[Self::LR] = new_lr.addr_with_thumb_bit();
        self.branch_with_known_cpsr(new_pc, cpsr);
        (old_pc, old_lr)
    }

    /// Clear the backend's instruction cache for some range of addresses.
    /// This is of interest to the dynamic linker, which will sometimes rewrite
    /// code.
    pub fn invalidate_cache_range(&mut self, base: VAddr, size: GuestUSize) {
        #[cfg(all(feature = "cpu_dynarmic", not(feature = "cpu_interpreter")))]
        unsafe {
            touchHLE_DynarmicWrapper_invalidate_cache_range(self.dynarmic_wrapper, base, size)
        }
        #[cfg(feature = "cpu_interpreter")]
        self.inner.invalidate_cache_range(base, size);
    }

    /// Start CPU execution.
    ///
    /// If `ticks` is [Some], it is used as an abstract time limit. The value
    /// will be reduced proportionately with the amount of ticks expended.
    ///
    /// If `ticks` is [None], the CPU executes only a single instruction. This
    /// is also known as "stepping".
    ///
    /// This will return either because the CPU ran out of time, or because
    /// something else happened which requires attention from the host.
    #[must_use]
    pub fn run_or_step(&mut self, mem: &mut Mem, ticks: Option<&mut u64>) -> CpuState {
        // See ::new() for why this is done.
        if !self.direct_memory_access_ptr.is_null() {
            assert!(self.direct_memory_access_ptr == unsafe { mem.direct_memory_access_ptr() });
        }

        #[cfg(feature = "cpu_interpreter")]
        return self.inner.run_or_step(mem, ticks);

        #[cfg(all(feature = "cpu_dynarmic", not(feature = "cpu_interpreter")))]
        {
            let res = unsafe {
                touchHLE_DynarmicWrapper_run_or_step(
                    self.dynarmic_wrapper,
                    mem as *mut Mem as *mut touchHLE_Mem,
                    ticks,
                )
            };
            match res {
                -1 => CpuState::Normal,
                -2 => CpuState::Error(CpuError::MemoryError),
                -3 => CpuState::Error(CpuError::UndefinedInstruction),
                -4 => CpuState::Error(CpuError::Breakpoint),
                _ if res < -4 => panic!("Unexpected CPU execution result"),
                svc => CpuState::Svc(svc as u32),
            }
        }
    }
}
