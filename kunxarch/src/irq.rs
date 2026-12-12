//! 外部中断控制器（RISC-V PLIC / ARM GICv2）。
//!
//! 语义对齐到「每核一套使能位图 + 一个应答/完成握手」的最大公约数：
//!
//! | 动作 | PLIC | GICv2 |
//! | --- | --- | --- |
//! | 取号即应答 | 读 claim（**claim 即应答**） | 读 IAR |
//! | 完成 | 写回同一号 | 写 EOIR |
//! | 每核使能 | 该核 S 上下文位图 | 该核 GICD_ISENABLER |
//!
//! 顺序差异是本模块存在的主要理由：GIC 先 EOI 再分发也无害，PLIC
//! 必须先 claim 再分发再 complete，否则同源在处理期间重投，表现为
//! 「中断风暴」。调用方只写 `claim() → 处理 → complete(irq)`，顺序由
//! 后端各自保证。

#[cfg(target_arch = "riscv64")]
use crate::riscv64::irq as imp;

#[cfg(target_arch = "aarch64")]
use crate::aarch64::irq as imp;

#[cfg(not(any(target_arch = "riscv64", target_arch = "aarch64")))]
use crate::host::irq as imp;

/// 控制器基地址的兜底默认值（设备树解析失败时使用）。
/// RISC-V PLIC 0x0C00_0000，aarch64 GIC distributor 0x0800_0000。
pub const DEFAULT_BASE: usize = imp::DEFAULT_BASE;

/// 初始化本核（引导核）的控制器状态：全部源置最低优先级并屏蔽，
/// 放行阈值调到最低（优先级 ≥1 全部可投递）。
///
/// 必须在任何 `enable` 之前调用一次。
pub fn init(base: usize) {
    imp::init(base)
}

/// 初始化从核的控制器状态（每核独立，在从核自己的上下文里调用）。
pub fn init_secondary() {
    imp::init_secondary()
}

/// 使能指定中断号（只作用于当前核）。
pub fn enable(irq: u32) {
    imp::enable(irq)
}

/// 屏蔽指定中断号（中断风暴护栏用，冷路径）。
pub fn disable(irq: u32) {
    imp::disable(irq)
}

/// 设置优先级。`gic_style` 沿用 GIC 习惯值（低=高优先级），
/// PLIC 后端内部换算；两套体系的中优先级 `0x80` 行为一致。
pub fn set_priority(irq: u32, gic_style: u8) {
    imp::set_priority(irq, gic_style)
}

/// 设置中断目标核。PLIC 经 hart 上下文天然路由，本调用为空操作。
pub fn set_target(irq: u32, cpu: u8) {
    imp::set_target(irq, cpu)
}

/// 应答并取号：返回当前最高优先级的挂起中断号，0 表示无中断。
///
/// RISC-V 上**读即应答**，取到号之后必须尽快 [`complete`]。
pub fn claim() -> u32 {
    imp::claim()
}

/// 完成处理：写回 [`claim`] 返回的号。
pub fn complete(irq: u32) {
    imp::complete(irq)
}

/// 诊断读取：使能位图第 `word` 个字（风暴探测器转储用）。
pub fn enable_state(word: usize) -> u32 {
    imp::enable_state(word)
}
