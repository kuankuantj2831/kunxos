//! 单硬件定时器通道的编程。
//!
//! 两套体系都只有一个可编程的绝对到期时刻，内核（`kunxcore/src/timer.rs`）
//! 在其上复用出调度 tick / 动画通道 / 网络超时多路定时器。因此本模块
//! **故意**只提供「设一个绝对到期时刻」的能力，不含队列、不含回调——
//! 多路复用的策略属于内核，不属于架构层。

#[cfg(target_arch = "riscv64")]
use crate::riscv64::timer as imp;

#[cfg(target_arch = "aarch64")]
use crate::aarch64::timer as imp;

#[cfg(not(any(target_arch = "riscv64", target_arch = "aarch64")))]
use crate::host::timer as imp;

/// 定时器后端的两种实现路径。
///
/// RISC-V 上二者并存是历史原因：Sstc 扩展（`stimecmp` CSR）让 S 模式无需
/// 陷入 M 模式固件即可自行编程，比 SBI `ecall` 少一次特权级往返；但
/// Sstc 在 rv64gc 基线里不是必备扩展，QEMU 早期版本与部分真机没有。
/// 内核在启动时探测一次（需要自己的陷入桩，见 `timer.rs` 的 `detect`），
/// 然后把结论交给本模块。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// 直接写硬件（RISC-V `stimecmp` / aarch64 `CNTV_CVAL_EL0`）。
    Direct,
    /// 经固件调用（RISC-V SBI TIME 扩展 / aarch64 无此路径）。
    Firmware,
}

/// 设定后端模式。未调用时默认 [`Mode::Direct`]；aarch64 上
/// 传 [`Mode::Firmware`] 会被忽略并保持 `Direct`（PSCI 无定时器服务）。
pub fn set_mode(mode: Mode) {
    imp::set_mode(mode)
}

/// 当前生效的后端模式。
pub fn mode() -> Mode {
    imp::mode()
}

/// 设定下一次到期时刻（**绝对** tick 值，与 [`crate::time::now`] 同一时基）。
///
/// 到期后触发本地定时器中断；硬件通道为单次触发，内核在中断处理里重装。
/// 传入已经过去的时刻会立即触发中断——调用方需自行保证 `deadline > now`。
pub fn set_deadline(deadline: u64) {
    imp::set_deadline(deadline)
}

/// 关闭定时器中断（调试与关机路径使用）。
pub fn disable() {
    imp::disable()
}
