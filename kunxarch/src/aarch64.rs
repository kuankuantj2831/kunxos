//! AArch64（EL1，经 UEFI/ATF 或 QEMU 直接装载）后端。
//!
//! 与 [`crate::riscv64`] 逐项对应：
//!
//! | 能力 | rv64 | aarch64 |
//! | --- | --- | --- |
//! | 核号 | `tp`（启动汇编写入） | `MPIDR_EL1.Aff0` |
//! | 本地中断屏蔽 | `sstatus.SIE` | `DAIF.I` |
//! | 时间计数器 | `time` CSR | `CNTVCT_EL0` |
//! | 定时器 | `stimecmp` / SBI TIME | `CNTV_CVAL_EL0` |
//! | 中断控制器 | PLIC | GICv2 |
//! | 关机/重启 | SBI SRST | PSCI `SYSTEM_OFF/RESET` |
//! | TLB 失效 | `sfence.vma` | `tlbi vmalle1` |
//!
//! 本后端的目标是**让第二个 target 编得过且语义正确**，即「换 ISA 只换
//! 这一个文件」的样板；真正的内核启动链（异常向量表、TTBR 页表、`_start`）
//! 属第二阶段，见 `docs/arch-layer.md`。

pub mod cpu {
    use core::arch::asm;

    #[inline]
    pub fn id() -> u32 {
        let mpidr: u64;
        unsafe { asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack)) };
        // Aff0 = bits[7:0]；本项目 ≤4 核，Aff1 及以上恒 0
        (mpidr & 0xFF) as u32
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
        // DAIF.I（bit 7）= 1：屏蔽 IRQ
        unsafe { asm!("msr daifset, #2", options(nomem, nostack)) };
    }

    #[inline]
    pub fn irq_enable() {
        unsafe { asm!("msr daifclr, #2", options(nomem, nostack)) };
    }

    #[inline]
    pub fn irq_save() -> u64 {
        let daif: u64;
        unsafe { asm!("mrs {}, daif", out(reg) daif, options(nomem, nostack)) };
        irq_disable();
        daif
    }

    #[inline]
    pub fn irq_restore(state: u64) {
        unsafe { asm!("msr daif, {}", in(reg) state, options(nomem, nostack)) };
    }

    #[inline]
    pub fn irq_enabled() -> bool {
        let daif: u64;
        unsafe { asm!("mrs {}, daif", out(reg) daif, options(nomem, nostack)) };
        daif & (1 << 7) == 0
    }

    /// 只读 `DAIF` 全值。
    #[inline]
    pub fn irq_state() -> u64 {
        let daif: u64;
        unsafe { asm!("mrs {}, daif", out(reg) daif, options(nomem, nostack)) };
        daif
    }

    #[inline]
    pub fn flush_tlb_all() {
        unsafe {
            asm!("tlbi vmalle1", "dsb nsh", "isb", options(nostack));
        }
    }

    #[inline]
    pub fn flush_tlb_addr(va: usize) {
        // TLBI VAE1 取 VA>>12（页号），且只作用于当前 ASID
        let page = va >> 12;
        unsafe {
            asm!("tlbi vae1, {}", "dsb nsh", "isb", in(reg) page, options(nostack));
        }
    }

    #[inline]
    pub fn fence() {
        unsafe { asm!("dsb sy", options(nostack)) };
    }

    /// `dsb sy` 已覆盖设备访问（nonshareable I/O），与 [`fence`] 同实现。
    #[inline]
    pub fn fence_io() {
        unsafe { asm!("dsb sy", options(nostack)) };
    }

    pub fn start_secondary(hart: u64, entry: u64, opaque: u64) -> i64 {
        // PSCI CPU_ON（SMC64）：0xC400_0003
        super::firmware::psci_call(0xC400_0003, hart, entry, opaque) as i64
    }
}

pub mod firmware {
    use core::arch::asm;

    /// PSCI 调用通道。
    ///
    /// QEMU `virt` 默认不带 EL3，PSCI 由 QEMU 经 `hvc` 提供；`secure=on`
    /// 或真机 ATF 则在 EL3 经 `smc`。设备树 `/psci/method` 给出结论，
    /// 但架构层不解析 DTB——第二阶段由内核在启动时注入（见
    /// `docs/arch-layer.md` 的待办项）。当前默认 `Smc`，覆盖真机与
    /// `secure=on` 的 QEMU。
    pub const USE_SMC: bool = true;

    /// SMCCC 调用：x0..x3 传参，x0 返回。
    #[inline]
    pub fn psci_call(fid: u64, a1: u64, a2: u64, a3: u64) -> u64 {
        let mut r0: u64 = fid;
        unsafe {
            if USE_SMC {
                asm!("smc #0", inout("x0") r0, in("x1") a1, in("x2") a2, in("x3") a3,
                    options(nostack));
            } else {
                asm!("hvc #0", inout("x0") r0, in("x1") a1, in("x2") a2, in("x3") a3,
                    options(nostack));
            }
        }
        r0
    }

    /// PSCI `PSCI_VERSION`：返回 (major << 16) | minor，0 表示无 PSCI。
    pub fn available() -> bool {
        psci_call(0x8400_0000, 0, 0, 0) != 0
    }

    pub fn shutdown() -> ! {
        psci_call(0x8400_0008, 0, 0, 0); // SYSTEM_OFF
        dead()
    }

    pub fn reset() -> ! {
        psci_call(0x8400_0009, 0, 0, 0); // SYSTEM_RESET
        dead()
    }

    fn dead() -> ! {
        loop {
            unsafe { asm!("wfi", options(nomem, nostack)) };
        }
    }
}

pub mod time {
    use core::arch::asm;

    #[inline]
    pub fn now() -> u64 {
        let v: u64;
        unsafe { asm!("mrs {}, cntvct_el0", out(reg) v, options(nomem, nostack)) };
        v
    }

    /// `CNTFRQ_EL0` 由固件在启动时写好，只读。
    #[inline]
    pub fn frequency() -> u64 {
        let v: u64;
        unsafe { asm!("mrs {}, cntfrq_el0", out(reg) v, options(nomem, nostack)) };
        v
    }

    /// 硬件自带频率，注入被忽略（保持接口一致）。
    pub fn set_frequency(_hz: u64) {}
}

pub mod timer {
    use core::arch::asm;
    use core::sync::atomic::{AtomicU8, Ordering};

    use crate::timer::Mode;

    static MODE: AtomicU8 = AtomicU8::new(Mode::Direct as u8);

    /// 只有 Direct 一条路：PSCI 不提供定时器服务。
    pub fn set_mode(_mode: Mode) {
        MODE.store(Mode::Direct as u8, Ordering::Release)
    }

    pub fn mode() -> Mode {
        Mode::Direct
    }

    /// `CNTV_CVAL_EL0` 与 `CNTVCT_EL0` 同一时基（虚拟计数器），
    /// 因此 deadline 的语义与 RISC-V 的 `stimecmp` 完全一致。
    pub fn set_deadline(deadline: u64) {
        unsafe {
            asm!("msr cntv_cval_el0, {}", in(reg) deadline, options(nomem, nostack));
            // ENABLE=1、IMASK=0
            asm!("msr cntv_ctl_el0, {}", in(reg) 1u64, options(nomem, nostack));
            asm!("isb", options(nostack));
        }
    }

    pub fn disable() {
        unsafe {
            // ENABLE=0
            asm!("msr cntv_ctl_el0, {}", in(reg) 0u64, options(nomem, nostack));
        }
    }
}

pub mod irq {
    use core::ptr::{read_volatile, write_volatile};

    /// GIC distributor 基地址默认值（QEMU virt）。
    pub const DEFAULT_BASE: usize = 0x0800_0000;
    /// GICv2 CPU interface 基地址（QEMU virt），每核间隔 0x2000。
    const GICC_BASE: usize = 0x0801_0000;
    const GICC_STRIDE: usize = 0x2000;

    // Distributor 寄存器偏移
    const GICD_CTLR: usize = 0x000;
    const GICD_ISENABLER: usize = 0x100;
    const GICD_ICENABLER: usize = 0x180;
    const GICD_IPRIORITYR: usize = 0x400;
    const GICD_ITARGETSR: usize = 0x800;

    // CPU interface 寄存器偏移
    const GICC_CTLR: usize = 0x00;
    const GICC_PMR: usize = 0x04;
    /// 读 IAR：取号即应答（低 10 位为中断号，1023 为伪中断）。
    const GICC_IAR: usize = 0x0C;
    /// 写 EOIR：完成。
    const GICC_EOIR: usize = 0x10;

    const MAX_IRQ: usize = 256;

    static mut GICD: usize = DEFAULT_BASE;

    fn gicd() -> usize {
        unsafe { GICD }
    }

    fn gicc() -> usize {
        GICC_BASE + GICC_STRIDE * crate::cpu::id() as usize
    }

    pub fn init(base: usize) {
        unsafe {
            GICD = base;
            write_volatile((gicd() + GICD_CTLR) as *mut u32, 0);
            for i in 0..(MAX_IRQ / 32) {
                write_volatile((gicd() + GICD_ICENABLER + i * 4) as *mut u32, !0);
            }
            // 优先级统一 0xA0（GIC 惯例默认值，数值越低优先级越高）
            for i in 0..MAX_IRQ {
                write_volatile((gicd() + GICD_IPRIORITYR + i) as *mut u8, 0xA0);
            }
            write_volatile((gicd() + GICD_CTLR) as *mut u32, 1);
            write_volatile((gicc() + GICC_PMR) as *mut u32, 0xF0);
            write_volatile((gicc() + GICC_CTLR) as *mut u32, 1);
        }
    }

    /// GICv2 的 CPU interface 是每核独立的 MMIO 块，init 只需作用于本核；
    /// 从核只需打开自己的 CPU interface（distributor 是全局的）。
    pub fn init_secondary() {
        unsafe {
            write_volatile((gicc() + GICC_PMR) as *mut u32, 0xF0);
            write_volatile((gicc() + GICC_CTLR) as *mut u32, 1);
        }
    }

    pub fn enable(irq: u32) {
        assert!((irq as usize) < MAX_IRQ, "gic：中断号超出范围");
        unsafe {
            // ITARGETSR：把该 SPI 路由到当前核（PPI/SGI 的该字节只读）
            if irq >= 32 {
                write_volatile((gicd() + GICD_ITARGETSR + irq as usize) as *mut u8,
                    1 << crate::cpu::id());
            }
            let (reg, bit) = ((irq / 32) as usize, irq % 32);
            write_volatile((gicd() + GICD_ISENABLER + reg * 4) as *mut u32, 1 << bit);
        }
    }

    pub fn disable(irq: u32) {
        assert!((irq as usize) < MAX_IRQ, "gic：中断号超出范围");
        let (reg, bit) = ((irq / 32) as usize, irq % 32);
        unsafe {
            write_volatile((gicd() + GICD_ICENABLER + reg * 4) as *mut u32, 1 << bit);
        }
    }

    /// GIC 语义：数值越小优先级越高。`gic_style` 直接就是该值。
    pub fn set_priority(irq: u32, gic_style: u8) {
        assert!((irq as usize) < MAX_IRQ, "gic：中断号超出范围");
        unsafe {
            write_volatile((gicd() + GICD_IPRIORITYR + irq as usize) as *mut u8, gic_style);
        }
    }

    /// GICv2 的目标核是每中断一个位图字节（SPI）。
    pub fn set_target(irq: u32, cpu: u8) {
        if irq < 32 {
            return; // PPI / SGI 的目标核由硬件固定
        }
        unsafe {
            write_volatile((gicd() + GICD_ITARGETSR + irq as usize) as *mut u8, 1 << cpu);
        }
    }

    pub fn claim() -> u32 {
        let v = unsafe { read_volatile((gicc() + GICC_IAR) as *const u32) };
        let irq = v & 0x3FF;
        // 1023 = 伪中断（spurious），按「无中断」返回 0
        if irq == 1023 {
            0
        } else {
            irq
        }
    }

    pub fn complete(irq: u32) {
        unsafe {
            write_volatile((gicc() + GICC_EOIR) as *mut u32, irq);
        }
    }

    pub fn enable_state(word: usize) -> u32 {
        if word >= MAX_IRQ / 32 {
            return 0;
        }
        unsafe { read_volatile((gicd() + GICD_ISENABLER + word * 4) as *const u32) }
    }
}

pub mod cap {
    use core::arch::asm;

    use crate::cap::*;

    /// aarch64 的 ISA 能力来自 ID 寄存器，不接受字符串注入。
    pub fn parse_isa(_isa: &str) -> u64 {
        probe()
    }

    fn read(reg: &str) -> u64 {
        // 四个 ID 寄存器分别读，避免在 asm! 里拼寄存器名
        let v: u64;
        match reg {
            "pfr0" => unsafe { asm!("mrs {}, id_aa64pfr0_el1", out(reg) v, options(nomem, nostack)) },
            "isar0" => unsafe { asm!("mrs {}, id_aa64isar0_el1", out(reg) v, options(nomem, nostack)) },
            _ => v = 0,
        }
        v
    }

    pub fn probe() -> u64 {
        let pfr0 = read("pfr0");
        let isar0 = read("isar0");
        let mut bits = MISALIGNED | CACHE_BLOCK | USER_TIME | SELF_TIMER;
        // PFR0.EL0: FP[19:16]、AdvSIMD[23:20]，值为 0xF 表示未实现
        if (pfr0 >> 16) & 0xF != 0xF {
            bits |= FPU;
        }
        if (pfr0 >> 20) & 0xF != 0xF {
            bits |= VECTOR;
        }
        // ISAR0：AES[7:4]、SHA1[11:8]、SHA2[15:12]、CRC32[19:16]
        if (isar0 >> 4) & 0xF != 0 {
            bits |= AES;
        }
        if (isar0 >> 8) & 0xF != 0 || (isar0 >> 12) & 0xF != 0 {
            bits |= SHA;
        }
        if (isar0 >> 16) & 0xF != 0 {
            bits |= CRC32;
        }
        // 独占访存（LDXR/STXR）是 ARMv8 基线
        bits |= ATOMIC;
        bits
    }
}
