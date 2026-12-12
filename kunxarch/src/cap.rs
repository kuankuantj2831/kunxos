//! CPU 能力位图：同一 ISA 内「这块芯片到底支持什么」的运行期答案。
//!
//! 这是本层唯一**运行期**自适应的地方，也是把「只支持基线规范」的系统
//! 变成「跑在什么芯片上就用什么芯片」的抓手：
//!
//!   - RISC-V：ISA 字符串来自设备树 `/cpus/cpu@0/riscv,isa`（如
//!     `rv64imafdcv_zicbom_sstc`），M/A/F/D/C 之外的扩展一律按需探测；
//!   - aarch64：读 `ID_AA64ISAR0/1_EL1`、`ID_AA64PFR0_EL1` 译成同一套位。
//!
//! 用法一律是「问了再用」，不在编译期假设：
//!
//! ```ignore
//! if kunxarch::cap::has(cap::VECTOR) {
//!     // 走 RVV 向量化的 memcpy
//! } else {
//!     // 走 ld/sd 宽通道
//! }
//! ```
//!
//! **不要**用它做功能开关（缺了就拒绝启动）——缺能力只该降速，不该瘫痪。

use core::sync::atomic::{AtomicU64, Ordering};

#[cfg(target_arch = "riscv64")]
use crate::riscv64::cap as imp;

#[cfg(target_arch = "aarch64")]
use crate::aarch64::cap as imp;

#[cfg(not(any(target_arch = "riscv64", target_arch = "aarch64")))]
use crate::host::cap as imp;

// 位定义在门面层而不是后端：两个 ISA 的后端各自填写同一套语义位，
// 调用方永远只认这里的常量，不认 `riscv,isa` 的字母。
pub const FPU: u64 = 1 << 0;
pub const VECTOR: u64 = 1 << 1;
pub const ATOMIC: u64 = 1 << 2;
pub const FENCE_I: u64 = 1 << 3;
/// 非对齐访存不陷入（RISC-V 上由硬件或固件模拟，aarch64 恒真）。
pub const MISALIGNED: u64 = 1 << 4;
pub const AES: u64 = 1 << 5;
pub const SHA: u64 = 1 << 6;
pub const CRC32: u64 = 1 << 7;
/// 按缓存块操作（RISC-V Zicbom 的 cbo.*；aarch64 的 DC CVAC 恒可用）。
pub const CACHE_BLOCK: u64 = 1 << 8;
/// 用户态可直接读时间计数器（RISC-V Zicntr；aarch64 CNTVCT_EL0 恒可用）。
pub const USER_TIME: u64 = 1 << 9;
/// 自定时器（RISC-V Sstc；aarch64 恒有 CNTV）。
pub const SELF_TIMER: u64 = 1 << 10;

static FEATURES: AtomicU64 = AtomicU64::new(0);
static PROBED: AtomicU64 = AtomicU64::new(0);

/// 注入 RISC-V ISA 字符串（内核解析完设备树后调用一次）。
///
/// aarch64 上忽略——那边直接读 ID 寄存器，不需要注入。
pub fn set_isa_string(isa: &str) {
    FEATURES.store(imp::parse_isa(isa), Ordering::Release);
    PROBED.store(1, Ordering::Release);
}

/// 能力位图。首次调用时若尚未注入，按后端自行探测（aarch64 读寄存器，
/// RISC-V 在无 DTB 时退化为「基线 rv64gc」）。
pub fn features() -> u64 {
    if PROBED.load(Ordering::Acquire) == 0 {
        FEATURES.store(imp::probe(), Ordering::Release);
        PROBED.store(1, Ordering::Release);
    }
    FEATURES.load(Ordering::Acquire)
}

/// 是否具备某项能力。
#[inline]
pub fn has(feature: u64) -> bool {
    features() & feature != 0
}

/// 把能力位图写成可读串（`/proc/cpuinfo` 与启动日志用）。
///
/// 返回写入的字节数，不补 `\0`、不越界（缓冲区不足时截断）。
pub fn describe(buf: &mut [u8]) -> usize {
    const NAMES: [(u64, &str); 11] = [
        (FPU, "fpu"),
        (VECTOR, "vector"),
        (ATOMIC, "atomic"),
        (FENCE_I, "fence.i"),
        (MISALIGNED, "misaligned"),
        (AES, "aes"),
        (SHA, "sha"),
        (CRC32, "crc32"),
        (CACHE_BLOCK, "cbo"),
        (USER_TIME, "user-time"),
        (SELF_TIMER, "self-timer"),
    ];
    let bits = features();
    let mut n = 0;
    for (bit, name) in NAMES {
        if bits & bit == 0 {
            continue;
        }
        if n > 0 && n < buf.len() {
            buf[n] = b' ';
            n += 1;
        }
        for &b in name.as_bytes() {
            if n >= buf.len() {
                return n;
            }
            buf[n] = b;
            n += 1;
        }
    }
    n
}

/// 架构标识串（`uname -m` 用）。
pub const fn machine() -> &'static str {
    #[cfg(target_arch = "riscv64")]
    {
        "riscv64"
    }
    #[cfg(target_arch = "aarch64")]
    {
        "aarch64"
    }
    #[cfg(not(any(target_arch = "riscv64", target_arch = "aarch64")))]
    {
        "host"
    }
}
