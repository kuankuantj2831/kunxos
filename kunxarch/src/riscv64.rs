//! RISC-V 64（rv64gc，S 模式，经 OpenSBI 启动）后端。
//!
//! 代码来自 `kunxcore/src/{sbi,plic,smp,timer,mmu}.rs` 的架构特化部分，
//! 行为逐字保持——迁移的目的只是把「ISA 怎么写」从内核里挪出来，
//! 不是顺手改行为。因此原有的注释、魔数、回退顺序全部保留。

/// `sstatus.SIE`（bit 1）：S 模式本地中断使能。
/// 与 [`crate::cpu::irq_save`] 的状态宽度一致，用 u64（两个目标都是 64 位）。
const SSTATUS_SIE: u64 = 1 << 1;

pub mod cpu {
    use core::arch::asm;

    use super::SSTATUS_SIE;

    /// 启动汇编把 hartid 写进 `tp`，此处读回。
    #[inline]
    pub fn id() -> u32 {
        let hart: u64;
        unsafe { asm!("mv {}, tp", out(reg) hart, options(nostack)) };
        hart as u32
    }

    #[inline]
    pub fn wait_for_interrupt() {
        unsafe { asm!("wfi", options(nomem, nostack)) };
    }

    #[inline]
    pub fn spin_hint() {
        core::hint::spin_loop();
    }

    #[inline]
    pub fn irq_disable() {
        unsafe { asm!("csrci sstatus, 2", options(nomem, nostack)) };
    }

    #[inline]
    pub fn irq_enable() {
        unsafe { asm!("csrsi sstatus, 2", options(nomem, nostack)) };
    }

    #[inline]
    pub fn irq_save() -> u64 {
        let s: u64;
        unsafe { asm!("csrr {s}, sstatus", s = out(reg) s, options(nomem, nostack)) };
        irq_disable();
        s
    }

    #[inline]
    pub fn irq_restore(state: u64) {
        unsafe { asm!("csrw sstatus, {s}", s = in(reg) state, options(nomem, nostack)) };
    }

    #[inline]
    pub fn irq_enabled() -> bool {
        let s: u64;
        unsafe { asm!("csrr {s}, sstatus", s = out(reg) s, options(nomem, nostack)) };
        s & SSTATUS_SIE != 0
    }

    /// 只读 `sstatus` 全值（含 SIE/SPP/SPIE 等，崩溃转储用）。
    #[inline]
    pub fn irq_state() -> u64 {
        let s: u64;
        unsafe { asm!("csrr {s}, sstatus", s = out(reg) s, options(nomem, nostack)) };
        s
    }

    #[inline]
    pub fn flush_tlb_all() {
        unsafe { asm!("sfence.vma", options(nostack)) };
    }

    #[inline]
    pub fn flush_tlb_addr(va: usize) {
        unsafe { asm!("sfence.vma {v}, zero", v = in(reg) va, options(nostack)) };
    }

    #[inline]
    pub fn fence() {
        unsafe { asm!("fence rw, rw", options(nostack)) };
    }

    /// `fence rw,rw` 不约束 I/O 空间，设备访问必须走 `fence iorw,iorw`。
    #[inline]
    pub fn fence_io() {
        unsafe { asm!("fence iorw, iorw", options(nostack)) };
    }

    /// SBI HSM 扩展 EID（"HSM"）；fid 0 = hart_start。
    const EID_HSM: u64 = 0x4853_4D;

    pub fn start_secondary(hart: u64, entry: u64, opaque: u64) -> i64 {
        super::firmware::sbi_call(EID_HSM, 0, hart, entry, opaque).0
    }
}

pub mod firmware {
    use core::sync::atomic::{AtomicU8, Ordering};

    /// 旧式（SBI v0.1）shutdown：EID 0x08。OpenSBI 仍实现，作 SRST 回退。
    const EID_LEGACY_SHUTDOWN: u64 = 0x08;
    /// SRST 扩展（"SRST"）。
    const EID_SRST: u64 = 0x5352_5354;
    const EID_BASE: u64 = 0x10;

    /// SRST 可用性缓存：`u8::MAX` = 未探测。
    static SRST_OK: AtomicU8 = AtomicU8::new(u8::MAX);

    /// SBI v0.2+ ecall：返回 (错误码, 值)。
    ///
    /// 参数按约定进 a0/a1/a2（此前 a1/a2 误入 a2/a3——单参数调用不受影响，
    /// 首个双参数调用 hart_start 把入口地址传成垃圾，次核跳随机地址静默死亡）。
    #[inline]
    pub fn sbi_call(eid: u64, fid: u64, a0: u64, a1: u64, a2: u64) -> (i64, i64) {
        let err: i64;
        let val: i64;
        unsafe {
            core::arch::asm!(
                "ecall",
                inlateout("a0") a0 as i64 => err,
                inlateout("a1") a1 as i64 => val,
                in("a2") a2 as i64,
                in("a6") fid as i64,
                in("a7") eid as i64,
                options(nostack)
            );
        }
        (err, val)
    }

    /// BASE 扩展 fid 3 = probe_extension。
    fn probe_extension(eid: u64) -> bool {
        let (err, val) = sbi_call(EID_BASE, 3, eid, 0, 0);
        err == 0 && val != 0
    }

    pub fn available() -> bool {
        let cached = SRST_OK.load(Ordering::Acquire);
        if cached != u8::MAX {
            return cached != 0;
        }
        let ok = probe_extension(EID_SRST) as u8;
        SRST_OK.store(ok, Ordering::Release);
        ok != 0
    }

    /// 关机：SRST shutdown → 旧式 shutdown → sifive test 器件（0x5555）。
    pub fn shutdown() -> ! {
        if available() {
            // type=0（shutdown）、reason=0
            let _ = sbi_call(EID_SRST, 0, 0, 0, 0);
        }
        let _ = sbi_call(EID_LEGACY_SHUTDOWN, 0, 0, 0, 0);
        unsafe {
            core::ptr::write_volatile(0x0010_0000usize as *mut u32, 0x5555);
        }
        dead()
    }

    /// 重启：SRST cold reboot → sifive test 器件（0x7777）。
    pub fn reset() -> ! {
        if available() {
            // type=1（cold reboot）、reason=0
            let _ = sbi_call(EID_SRST, 0, 1, 0, 0);
        }
        unsafe {
            core::ptr::write_volatile(0x0010_0000usize as *mut u32, 0x7777);
        }
        dead()
    }

    /// 所有路径失败后的兜底：停在 wfi 等外部断电，绝不返回调用方。
    fn dead() -> ! {
        loop {
            unsafe { core::arch::asm!("wfi", options(nomem, nostack)) };
        }
    }
}

pub mod time {
    use core::sync::atomic::{AtomicU64, Ordering};

    static FREQ: AtomicU64 = AtomicU64::new(0);

    #[inline]
    pub fn now() -> u64 {
        let v: u64;
        unsafe { core::arch::asm!("csrr {}, time", out(reg) v, options(nomem, nostack)) };
        v
    }

    #[inline]
    pub fn frequency() -> u64 {
        FREQ.load(Ordering::Acquire)
    }

    pub fn set_frequency(hz: u64) {
        FREQ.store(hz, Ordering::Release);
    }
}

pub mod timer {
    use core::sync::atomic::{AtomicU8, Ordering};

    use crate::timer::Mode;

    /// `stimecmp`（Sstc 扩展，CSR 0x14d）。
    ///
    /// 不用 {@code in(reg)} 传 CSR 号：指令要求「系统寄存器名或 0..4095 的
    /// 立即数」，通用寄存器占位符会让汇编器报 operand must be a valid
    /// system register name。内核原先直接写字面量，此处保持同一形式。
    static MODE: AtomicU8 = AtomicU8::new(Mode::Direct as u8);

    pub fn set_mode(mode: Mode) {
        MODE.store(mode as u8, Ordering::Release)
    }

    pub fn mode() -> Mode {
        if MODE.load(Ordering::Acquire) == Mode::Firmware as u8 {
            Mode::Firmware
        } else {
            Mode::Direct
        }
    }

    /// 编程下一次到期时刻。
    ///
    /// Direct：直接写 `stimecmp`，无需陷入 M 模式固件（Sstc 扩展）；
    /// Firmware：SBI TIME 扩展 fid 0。两者时基相同（都是 `time` 计数器），
    /// 因此上层多路定时器的换算逻辑不受后端影响。
    pub fn set_deadline(deadline: u64) {
        match mode() {
            Mode::Direct => unsafe {
                core::arch::asm!("csrw 0x14d, {t}", t = in(reg) deadline, options(nostack));
            },
            Mode::Firmware => {
                // "TIME" 扩展
                super::firmware::sbi_call(0x5449_4D45, 0, deadline, 0, 0);
            }
        }
    }

    pub fn disable() {
        // 无「关闭」口：把到期时刻推到无穷远即等效关闭（中断不再触发）。
        set_deadline(u64::MAX);
    }
}

pub mod irq {
    use core::ptr::{read_volatile, write_volatile};

    /// PLIC 基地址默认值（QEMU virt），设备树解析失败时回退。
    pub const DEFAULT_BASE: usize = 0x0C00_0000;

    /// QEMU virt `riscv,ndev = 95`，含 0 号保留位。
    const MAX_IRQ: usize = 96;

    const PRIO_BASE: usize = 0x0000;
    const ENABLE_BASE: usize = 0x2000;
    /// 每上下文使能位图跨度（0x80 = 128 字，覆盖 4096 源，FU540 兼容布局，
    /// Linux `irq-sifive-plic` 与 QEMU `sifive_plic` 同此值）。
    const ENABLE_STRIDE: usize = 0x80;
    const CONTEXT_BASE: usize = 0x2000_00;
    const CONTEXT_STRIDE: usize = 0x1000;
    const CONTEXT_THRESHOLD: usize = 0x0;
    const CONTEXT_CLAIM: usize = 0x4;

    /// hart0 S 模式上下文号（M=0、S=1）。
    const S_CONTEXT: usize = 1;

    static mut PLIC_BASE: usize = DEFAULT_BASE;

    fn base() -> usize {
        unsafe { PLIC_BASE }
    }

    fn ctx_addr(ctx: usize) -> usize {
        base() + CONTEXT_BASE + ctx * CONTEXT_STRIDE
    }

    /// 当前核的 S 上下文号：每 hart 两个上下文（M 模式 2n、S 模式 2n+1）。
    fn cur_ctx() -> usize {
        S_CONTEXT + 2 * crate::cpu::id() as usize
    }

    pub fn init(b: usize) {
        unsafe {
            PLIC_BASE = b;
            // 优先级 1（最低可投递）；源 0 保留不动
            for irq in 1..MAX_IRQ {
                write_volatile((base() + PRIO_BASE + irq * 4) as *mut u32, 1);
            }
            // 屏蔽 hart0 S 上下文全部源（随后按需 enable）
            for i in 0..(MAX_IRQ / 32) {
                write_volatile(
                    (base() + ENABLE_BASE + S_CONTEXT * ENABLE_STRIDE + i * 4) as *mut u32,
                    0,
                );
            }
            // threshold=0：放行优先级 ≥1 的全部中断
            write_volatile((ctx_addr(S_CONTEXT) + CONTEXT_THRESHOLD) as *mut u32, 0);
        }
    }

    pub fn init_secondary() {
        let ctx = cur_ctx();
        unsafe {
            for i in 0..(MAX_IRQ / 32) {
                let addr = base() + ENABLE_BASE + ctx * ENABLE_STRIDE + i * 4;
                write_volatile(addr as *mut u32, 0);
            }
            write_volatile((ctx_addr(ctx) + CONTEXT_THRESHOLD) as *mut u32, 0);
        }
    }

    pub fn enable(irq: u32) {
        assert!((irq as usize) < MAX_IRQ, "plic：中断号超出范围");
        let ctx = cur_ctx();
        let (reg, bit) = ((irq / 32) as usize, irq % 32);
        unsafe {
            let addr = base() + ENABLE_BASE + ctx * ENABLE_STRIDE + reg * 4;
            let val = read_volatile(addr as *const u32);
            write_volatile(addr as *mut u32, val | (1 << bit));
        }
    }

    pub fn disable(irq: u32) {
        assert!((irq as usize) < MAX_IRQ, "plic：中断号超出范围");
        let ctx = cur_ctx();
        let (reg, bit) = ((irq / 32) as usize, irq % 32);
        unsafe {
            let addr = base() + ENABLE_BASE + ctx * ENABLE_STRIDE + reg * 4;
            let val = read_volatile(addr as *const u32);
            write_volatile(addr as *mut u32, val & !(1 << bit));
        }
    }

    /// 统一置 1（最低）：内核不依赖 PLIC 优先级抢占（S 模式无 IRQ 抢占层级）。
    pub fn set_priority(irq: u32, _gic_style: u8) {
        assert!((irq as usize) < MAX_IRQ, "plic：中断号超出范围");
        unsafe {
            write_volatile((base() + PRIO_BASE + irq as usize * 4) as *mut u32, 1);
        }
    }

    /// PLIC 经 hart 上下文天然路由，`enable` 只作用于当前核，本调用空操作。
    pub fn set_target(_irq: u32, _cpu: u8) {}

    /// 读 claim 即应答，此后到 complete 之前同源不会重投。
    pub fn claim() -> u32 {
        unsafe { read_volatile((ctx_addr(cur_ctx()) + CONTEXT_CLAIM) as *const u32) }
    }

    pub fn complete(irq: u32) {
        unsafe {
            write_volatile((ctx_addr(cur_ctx()) + CONTEXT_CLAIM) as *mut u32, irq);
        }
    }

    pub fn enable_state(word: usize) -> u32 {
        if word >= MAX_IRQ / 32 {
            return 0;
        }
        unsafe {
            read_volatile((base() + ENABLE_BASE + cur_ctx() * ENABLE_STRIDE + word * 4) as *const u32)
        }
    }
}

pub mod cap {
    use crate::cap::*;

    /// 解析设备树 `riscv,isa` 字符串（形如 `rv64imafdc_zicbom_sstc_v`）。
    ///
    /// 单字母扩展（i/m/a/f/d/c/v）出现在 `rv64` 之后、`_` 之前的连续段里；
    /// 多字母扩展（`zicbom`、`sstc`）以 `_` 分隔。两者都要扫，否则
    /// 「有 V 扩展但被写成 `rv64imafdcv`」这种形式会漏判。
    pub fn parse_isa(isa: &str) -> u64 {
        let b = isa.as_bytes();
        let mut bits = 0u64;
        // 单字母段：跳过 "rv64"/"rv32" 前缀
        let mut i = 0;
        while i + 4 <= b.len() && &b[i..i + 2] == b"rv" {
            i += 4;
            break;
        }
        while i < b.len() {
            let c = b[i];
            if c == b'_' {
                // 多字母扩展：逐个比对
                let rest = &b[i + 1..];
                if rest.starts_with(b"zicbom") {
                    bits |= CACHE_BLOCK;
                } else if rest.starts_with(b"sstc") {
                    bits |= SELF_TIMER;
                } else if rest.starts_with(b"zicntr") {
                    bits |= USER_TIME;
                } else if rest.starts_with(b"zifencei") {
                    bits |= FENCE_I;
                }
                i += 1;
                continue;
            }
            match c {
                b'f' | b'd' => bits |= FPU,
                b'a' => bits |= ATOMIC,
                b'v' => bits |= VECTOR,
                b'c' => {}
                _ => {}
            }
            i += 1;
        }
        // rv64gc = imafdc 基线：无论字符串怎么写，rv64 一定有 F/D/A
        bits |= FPU | ATOMIC;
        bits
    }

    /// 无设备树时的退化探测：按 rv64gc 基线（QEMU virt 的 OpenSBI 保证）。
    pub fn probe() -> u64 {
        FPU | ATOMIC
    }
}
