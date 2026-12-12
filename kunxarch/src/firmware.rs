//! 固件服务：关机与重启。
//!
//! 两套体系都靠「向更高特权级请求」完成，内核自己无权直接断电：
//!   - RISC-V：SBI SRST 扩展（回退旧式 shutdown EID、再回退 QEMU
//!     sifive-test 器件的 0x5555 魔数）；
//!   - aarch64：PSCI `SYSTEM_OFF` / `SYSTEM_RESET`，经 `hvc`（QEMU virt）
//!     或 `smc`（真机 EL3 固件）下达。
//!
//! 两个函数都**不返回**：所有回退路径都失败时停在 `wfi` 死循环，
//! 由看门狗或用户长按电源键兜底，绝不返回调用方（返回意味着
//! 「已关机但系统还在跑」，比挂死更难排查）。

#[cfg(target_arch = "riscv64")]
use crate::riscv64::firmware as imp;

#[cfg(target_arch = "aarch64")]
use crate::aarch64::firmware as imp;

#[cfg(not(any(target_arch = "riscv64", target_arch = "aarch64")))]
use crate::host::firmware as imp;

/// 关机。不返回。
pub fn shutdown() -> ! {
    imp::shutdown()
}

/// 冷重启。不返回。
pub fn reset() -> ! {
    imp::reset()
}

/// 固件调用是否可用（诊断用）。
///
/// 为 `false` 说明当前平台缺对应扩展，关机/重启只能走魔数回退路径，
/// 真机上通常表现为「关不掉」。启动日志会打一行。
pub fn available() -> bool {
    imp::available()
}
