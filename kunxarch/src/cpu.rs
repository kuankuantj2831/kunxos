//! CPU 身份、指令流控制与本地中断屏蔽。
//!
//! 这一组是陷入/调度路径上调用频率最高的原语，全部 `#[inline]`：
//! release 构建开了 fat LTO，跨 crate 内联后与原先直接写 CSR 的代码等长，
//! 热路径不因抽象层变慢（`docs/arch-layer.md` 记录了 csr 的实测对比）。

#[cfg(target_arch = "riscv64")]
use crate::riscv64::cpu as imp;

#[cfg(target_arch = "aarch64")]
use crate::aarch64::cpu as imp;

#[cfg(not(any(target_arch = "riscv64", target_arch = "aarch64")))]
use crate::host::cpu as imp;

/// 当前 CPU（hart / PE）编号。
///
/// RISC-V 读 `tp`（启动汇编为每核写入 hartid）；aarch64 读 `MPIDR_EL1`
/// 的 Aff0。编号范围 `0..MAX_CPUS`，CPU0 为引导核。
#[inline]
pub fn id() -> u32 {
    imp::id()
}

/// 让出 CPU 直到下一次中断（RISC-V `wfi` / aarch64 `wfi`）。
///
/// 只在中断已使能时调用；关中断状态下调用会挂死到下一个不可屏蔽事件。
#[inline]
pub fn wait_for_interrupt() {
    imp::wait_for_interrupt();
}

/// 让出 CPU 但**不进入低功耗**（自旋提示）。
///
/// 用于短临界区末尾、或中断尚未就绪的启动早期。
#[inline]
pub fn spin_hint() {
    imp::spin_hint();
}

// ==================== 本地中断屏蔽 ====================
//
// 语义与体系结构无关：屏蔽/放行「当前核」的外部中断，不影响其它核。
// RISC-V 走 sstatus.SIE，aarch64 走 DAIF.I。
//
// 嵌套临界区必须用 save/restore 配对，bind 版本会在内层提前放行中断，
// 这是本项目早期多处 `csrsi sstatus, 2` 直接放行导致的偶发重入问题根源。

/// 关本地中断（不保存原状态）。
#[inline]
pub fn irq_disable() {
    imp::irq_disable();
}

/// 开本地中断（不检查嵌套）。
#[inline]
pub fn irq_enable() {
    imp::irq_enable();
}

/// 关本地中断并返回进入前的状态，与 [`irq_restore`] 配对使用。
#[inline]
pub fn irq_save() -> u64 {
    imp::irq_save()
}

/// 恢复 [`irq_save`] 返回的状态（原状态为开则开，为关则保持关）。
#[inline]
pub fn irq_restore(state: u64) {
    imp::irq_restore(state)
}

/// 当前是否允许本地中断（不修改状态）。
#[inline]
pub fn irq_enabled() -> bool {
    imp::irq_enabled()
}

/// 读取中断屏蔽状态的原始值（**只读**，不改变中断开关）。
///
/// 与 [`irq_save`] 的区别：诊断/崩溃转储只需「看一眼当前状态」，
/// 顺手关中断会让故障现场失真。要临界区请用 [`irq_save`]。
#[inline]
pub fn irq_state() -> u64 {
    imp::irq_state()
}

// ==================== 多核 ====================

/// 启动一个从核，使其从 `entry` 开始执行（`opaque` 经第一个参数传入）。
///
/// RISC-V 走 SBI HSM 扩展，aarch64 走 PSCI `CPU_ON`。返回 0 表示成功；
/// 该核已在运行或不存在时返回非 0，调用方可忽略（幂等）。
pub fn start_secondary(hart: u64, entry: u64, opaque: u64) -> i64 {
    imp::start_secondary(hart, entry, opaque)
}

/// 全量失效当前核的 TLB（页表切换后调用）。
#[inline]
pub fn flush_tlb_all() {
    imp::flush_tlb_all();
}

/// 失效单个虚拟地址所在的 TLB 项（COW / 解除映射后调用）。
#[inline]
pub fn flush_tlb_addr(va: usize) {
    imp::flush_tlb_addr(va);
}

/// 内存屏障：保证屏障之前的内存访问对其它核可见（全屏障）。
///
/// RISC-V `fence rw,rw`，aarch64 `dsb sy`。跨核握手（如 SCHED_READY、
/// 自旋锁释放）必须过这道屏障，否则 weaker 序下对端可能看不到数据。
#[inline]
pub fn fence() {
    imp::fence();
}

/// I/O 屏障：在 [`fence`] 之上覆盖**设备 MMIO** 的访问序。
///
/// RISC-V 的 `fence rw,rw` **不**约束 I/O 空间，必须写 `fence iorw,iorw`；
/// aarch64 的 `dsb sy` 默认已覆盖设备访问（nonshareable I/O），故两者同实现。
/// virtio 的 avail/used 环、PLIC/GIC 的寄存器写之后都必须用它——这是
/// 驱动层唯一不能省的一道，省了就会在真机上出现「队列已通知但设备没反应」。
#[inline]
pub fn fence_io() {
    imp::fence_io();
}
