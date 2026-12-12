//! KunxOS 架构抽象层（Architecture Abstraction Layer, AAL）。
//!
//! 与 `kunxhal` 的分工：
//!   - `kunxhal`（平台层）回答「这块板子上有什么设备、地址是多少」，
//!     靠设备树在**运行期**发现，换一块同 ISA 的板子它自己会适配；
//!   - `kunxarch`（本 crate）回答「这条 CPU 上的特权指令怎么写」，
//!     靠 `target_arch` 在**编译期**定后端，换一个 ISA 只换这一个 crate。
//!
//! 之所以要这两层分开：ISA 差异（页表格式、陷入入口、中断控制器、
//! 定时器、原子与内存序）与板级差异（外设基地址、GPIO、屏、网卡）是
//! 两个正交的维度。混在一层里的后果就是本项目此前那次 aarch64→riscv64
//! 全量移植——每个文件都要改，且改完无法再回滚到双架构共存。
//!
//! # 用法
//!
//! 内核只调用门面函数，不写 `asm!`：
//!
//! ```ignore
//! let cpu = kunxarch::cpu::id();
//! let now = kunxarch::time::now();
//! kunxarch::timer::set_deadline(now + 10_000);
//! ```
//!
//! # 后端选择
//!
//! | 目标 | 后端 | 用途 |
//! | --- | --- | --- |
//! | `riscv64*` | [`riscv64`] | QEMU virt / 真机 rv64 |
//! | `aarch64*` | [`aarch64`] | QEMU virt ARM / Pi4 / 真机 arm64 |
//! | 其它（宿主） | [`host`] | 仅用于 `cargo check` 与宿主单元测试 |
//!
//! 宿主后端只保证编译通过、不保证行为，裸机二进制永远不会用到它。
//!
//! # 尚未迁入的部分
//!
//! 页表格式与陷入入口（`kunxcore/src/vm.rs`、`interrupt.rs`、`mmu.rs`）体量大
//! 且与进程模型强耦合，按 `docs/arch-layer.md` 的第二阶段迁入
//! [`paging`] / [`trap`] 两个门面。

#![no_std]

pub mod cap;
pub mod cpu;
pub mod firmware;
pub mod irq;
pub mod time;
pub mod timer;

#[cfg(target_arch = "riscv64")]
mod riscv64;

#[cfg(target_arch = "aarch64")]
mod aarch64;

#[cfg(not(any(target_arch = "riscv64", target_arch = "aarch64")))]
mod host;
