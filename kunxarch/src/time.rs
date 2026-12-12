//! 单调时间计数器与定时器编程。
//!
//! 两层分开是因为它们的**失效模式**不同：
//!   - [`time`] 只读，永不失败，可在任意上下文调用；
//!   - [`timer`] 有状态（单硬件通道被内核多路复用），只在调度路径调用。

#[cfg(target_arch = "riscv64")]
use crate::riscv64::time as imp;

#[cfg(target_arch = "aarch64")]
use crate::aarch64::time as imp;

#[cfg(not(any(target_arch = "riscv64", target_arch = "aarch64")))]
use crate::host::time as imp;

/// 读取单调递增的时间计数器当前值（单位：计数器 tick）。
///
/// RISC-V `time` CSR，aarch64 `CNTVCT_EL0`。频率见 [`frequency`]。
/// 该计数器不因睡眠停止，跨核一致，可安全用于超时与计费，
/// 但**不能**用于测量短暂的 CPU 周期级开销（受频率精度限制）。
#[inline]
pub fn now() -> u64 {
    imp::now()
}

/// 时间计数器频率（Hz）。
///
/// RISC-V 由设备树 `/cpus/timebase-frequency` 给出，内核在启动早期
/// 通过 [`set_frequency`] 注入；aarch64 读 `CNTFRQ_EL0`。
#[inline]
pub fn frequency() -> u64 {
    imp::frequency()
}

/// 注入计数器频率（RISC-V 专用；aarch64 忽略，硬件自带）。
///
/// 必须在第一次调用 [`now`]/换算之前完成，否则早期读到的频率为 0，
/// 微秒换算会退化为全 0 超时。内核在解析完 DTB 后立即调用。
pub fn set_frequency(hz: u64) {
    imp::set_frequency(hz)
}

/// 当前时刻（微秒）。计数器频率未知时返回 0 而不是 panic：
/// 早期启动阶段的日志打点不应因时间基未就绪而崩溃。
pub fn micros() -> u64 {
    let f = frequency();
    if f == 0 {
        return 0;
    }
    // 先除后乘会丢精度、先乘后除会溢出：按 1e6/f 的商与余数分两段算。
    let t = now();
    (t / f) * 1_000_000 + ((t % f) * 1_000_000) / f
}
