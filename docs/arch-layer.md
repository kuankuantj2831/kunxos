# 架构自适应：改动清单（L1 + L2）

> 目标：换一块**同 ISA 但不同芯片/板子**的硬件，系统开机自己适配（L1）；
> 换一个 **ISA**，只换 `kunxarch` 一个 crate、`make ARCH=` 一次重编（L2）。
>
> 本文是施工清单，不是愿景文档。每一条都标注「已完成 / 待做 / 不适用」，
> 并给出可复现的验收命令。

---

## 0. 先说清物理边界

裸机内核的 ISA 在**编译期**钉死：rv64 镜像放到 x86 机器上，第一条指令就是
非法指令。因此「跑在任何架构上自动适配」只有两条路能真做到：

| 路径 | 代价 | 结论 |
| --- | --- | --- |
| 内嵌跨 ISA 解释器/JIT（Rosetta 模式） | 内核里塞一个 qemu-user，性能掉一个数量级，人月级工作量 | **不做**（L3，只在文档里留接口） |
| ISA 抽象层 + 多 target 重编 | 一次性抽层，之后每加架构是「写一个后端文件」 | **本清单的范围** |

L1 与 L2 是两个正交维度，缺一不可：

- **L1（运行期）**：同一 ISA 内，芯片有什么扩展、板子上有什么设备，开机问出来；
- **L2（编译期）**：ISA 差异（页表/陷入/中断控制器/定时器）收敛成 trait，换 ISA 只换后端。

---

## 1. 已完成（本轮已落地，可编译、可启动）

### 1.1 新增 crate `kunxarch`（1430 行）

| 文件 | 行数 | 内容 |
| --- | --- | --- |
| `kunxarch/src/lib.rs` | 56 | 层职责说明、后端选择表、与 `kunxhal` 的边界 |
| `kunxarch/src/cpu.rs` | 108 | 核号、wfi、本地中断屏蔽（save/restore 嵌套安全）、TLB 失效、内存屏障、从核启动 |
| `kunxarch/src/time.rs` | 53 | 单调计数器、频率注入、微秒换算（防截断公式） |
| `kunxarch/src/timer.rs` | 54 | 单通道绝对到期时刻 + `Mode::{Direct, Firmware}` |
| `kunxarch/src/irq.rs` | 78 | 外部中断控制器（claim→处理→complete 握手语义） |
| `kunxarch/src/firmware.rs` | 38 | 关机/重启（不回退到调用方） |
| `kunxarch/src/cap.rs` | 130 | 能力位图（11 项语义位）+ 可读串 + `machine()` |
| `kunxarch/src/riscv64.rs` | 411 | 由内核 `sbi.rs` / `plic.rs` / `timer.rs` / `smp.rs` 逐字搬入 |
| `kunxarch/src/aarch64.rs` | 378 | PSCI(SMC) / GICv2 / `CNTVCT`+`CNTV_CVAL` / `MPIDR` / ID 寄存器能力位 |
| `kunxarch/src/host.rs` | 124 | 宿主后端，仅为 `cargo check` 秒级迭代存在，裸机永不链接 |

设计取舍（重要）：

- 门面函数全部 `#[inline]`。release 开了 fat LTO，跨 crate 内联后与原先直接写
  CSR 的代码等长——**抽象层不买性能债**。
- `cpu::irq_save/irq_restore` 配对语义，替代散落的 `csrci/csrsi sstatus, 2`，
  消除嵌套临界区内层提前放行中断的重入隐患。
- `cap` 只在「缺能力降速」时使用，**不做功能开关**：缺 V 扩展不该拒绝启动。

### 1.2 内核删掉两个 ISA 模块

| 文件 | 变化 |
| --- | --- |
| `kunxcore/src/sbi.rs` | **删除**（116 行）。SBI ecall / SRST / HSM 全部搬进 `kunxarch` |
| `kunxcore/src/plic.rs` | **删除**（156 行）。PLIC 寄存器布局搬进 `kunxarch::irq` |
| `kunxcore/src/main.rs` | 删除 `mod sbi; mod plic;`；`plic_init(x)` → `kunxarch::irq::init(x)` 等 9 类调用点改写；新增能力自述日志 |
| `kunxcore/src/smp.rs` | `cpu_id()` 改为转发 `kunxarch::cpu::id()`，删掉唯一一处 `asm!` |
| `kunxcore/src/timer.rs` | `program_deadline` / `read_time` / `system_reset` 改为转发；Sstc 探测结论注入 `kunxarch::timer::Mode` |
| `kunxcore/src/{interrupt,net_virtio,virtio_input,virtio_snd}.rs` | 删除失效的 `use crate::plic;` |
| `kunxcore/src/{linux_compat,shell}.rs` | 关机/复位调用点改写 |
| `kunxcore/src/procfs.rs` | `/proc/version` 架构串取自 `kunxarch::cap::machine()`，不再硬编码 |
| `kunxcore/src/linux_compat.rs` | `uname.machine` 取自 `kunxarch::cap::machine()` |

### 1.3 L1 种子：能力探测已接通

`main.rs` 解析 DTB 时读取 `/cpus/cpu@0/riscv,isa`，注入 `kunxarch::cap`：

```
[arch] riscv64 caps: fpu vector atomic fence.i cbo user-time self-timer
[timer] sstc stimecmp 直编程已启用（绕过 SBI ecall）
```

从此「有没有 Sstc / Zicbom / V 扩展」是运行期问一次，而不是编译期假设。

### 1.4 本轮验收（已实测）

```sh
# 1) 三目标编译
cargo check  --manifest-path kunxarch/Cargo.toml                      # 宿主
cargo build  --release --target riscv64gc-unknown-none-elf --manifest-path kunxarch/Cargo.toml
cargo build  --release --target aarch64-unknown-none      --manifest-path kunxarch/Cargo.toml

# 2) 内核回归（行为与改动前逐行一致）
cargo build --release --target riscv64gc-unknown-none-elf --manifest-path kunxcore/Cargo.toml
# 起 QEMU 后应看到与基线相同的两行：
#   [timer] sstc stimecmp 直编程已启用（绕过 SBI ecall）
#   [gpu] /dev/fb0 就绪 …  → OOBE → 桌面，帧间隔 ~6.6ms
```

结论：启动链、PLIC 取号、Sstc 直编程、关机复位、`uname`/`procfs` 全部走新层，
行为与迁移前一致（`[timer]` 行仍在同一位置出现）。

第一档（§3.1）替换完成后的对照验证：

| 项目 | 改动前 | 改动后 |
| --- | --- | --- |
| 启动日志 / OOBE / 桌面 | 正常 | 正常（`[arch]`、`[timer]` 行位置不变） |
| 帧间隔（`[perf]` 122 帧窗口） | avg 6.58 ms | avg 6.59 ms |
| `run /bin/hello` 退出码 | 0 | 0 |
| `run /bin/probe` 退出码 | 1 | 1 |
| 崩溃 / 看门狗重启 | 无 | 无 |

> 关于 `run /bin/probe` 退出码 1、以及 `smoke_test.py` 卡在
> `HELLO-FROM-APP`：用 git worktree 编译改动前的内核跑同一脚本，**结论完全相同**，
> 属既有测试环境问题（子进程 stdout 与守护进程日志交织 + ramdisk 版本），
> 与本次重构无关。单独开一张工单修测试，不在本清单范围。

### 1.5 落库拆分（3 个提交，每段独立可回归）

| 序 | 提交 | 规模 | 该段独立验证 |
| --- | --- | --- | --- |
| 1/3 | `feat(arch): 新增 kunxarch 抽象层…` | +1511（新增 12 文件） | `kunxarch` 宿主 + rv64 + aarch64 三目标编译；内核尚未接入，行为不变 |
| 2/3 | `refactor(arch): 内核接入 kunxarch，sbi/plic 下沉…` | +97 / −327 | 编译 + QEMU 启动至 OOBE 桌面，`[arch]` 能力行出现 |
| 3/3 | `refactor(arch): L2 第一档——中断屏蔽与内存屏障…` | +448 / −306 | 编译 + 启动，帧间隔与基线对齐（见 §1.4 对照表） |

拆分方式：按 **hunk** 而非文件切分——同一文件里「接入层」与「第一档」的改动
落在不同 hunk，按文件整体归类会让某一段编不过（例如 2/3 段删掉
`use core::arch::asm;`，但该文件的 `asm!` 要到 3/3 段才被替换）。
拆完用 `diff -r --strip-trailing-cr` 与拆分前的完整工作区逐文件比对，
确认既无遗漏也无夹带。

---

## 2. 待做：L1 剩余（运行期自适应，约 1 天）

| # | 事项 | 落点 | 说明 |
| --- | --- | --- | --- |
| L1-a | 平台后端按 DTB `compatible` 选，而不是编译期 feature | `kunxhal/src/lib.rs:60` | 现在 `current_platform()` 是 `#[cfg(feature="qemu"/"pi4")]`，换板子必须重编。改为启动时解析 root `compatible` → 查后端注册表 → 命中 `qemu`/`pi4`，**未命中落 `generic`**（只要求串口 + DTB 设备发现），陌生板子至少能起 |
| L1-b | 能力位用于路径分派 | `main.rs` 的 `memcpy`、`virtio` 拷贝、`cbo` 缓存操作 | 有 V 扩展走 RVV，无则回退 `ld/sd` 宽通道；`cbo.clean/inval` 由 `cbo` 位决定，缺则退 `fence`。**不在编译期假设** |
| L1-c | `/proc/cpuinfo` 输出 isa 串与能力位 | `kunxcore/src/procfs.rs` | 现场诊断「这块板子到底认出了什么」的唯一入口 |
| L1-d | HAL 的 `Platform` trait 去掉 ARM 词表 | `kunxhal/src/plat.rs` | 现在 trait 里有 `gicd_base`/`gicc_base`（aarch64 残留），RISC-V 却在 `main.rs:868` 自己找 PLIC，两套并存。收成 `irq_ctrl_base()` |

> L1 全部完成后，「换一块同 ISA 的开发板」= 换 DTB，不改代码、不重编。

---

## 3. 待做：L2 剩余（编译期多架构）

### 3.1 第一档：机械替换（已完成）

`asm!` 站点 **299 → 55**，涉及文件 **34 → 13**。实测启动无异常、帧间隔无退化。

| 类型 | 替换前 | 替换后 | 落点 |
| --- | --- | --- | --- |
| 中断屏蔽 `csrci/csrsi sstatus, 2` | 160 | 4（均在 `global_asm!` 内，属第二档） | `kunxarch::cpu::{irq_disable, irq_enable}` |
| 保存/恢复 `csrr sstatus` + `csrw sstatus` | 36 | 0 | `kunxarch::cpu::{irq_save, irq_restore}` |
| 只读状态（诊断/崩溃转储） | 3 | 0 | `kunxarch::cpu::irq_state` |
| 内存屏障 `fence rw,rw` / `fence iorw,iorw` | 44 | 0 | `kunxarch::cpu::{fence, fence_io}` |
| **合计替换** | — | **约 240 处，30 个文件** | — |

顺带修掉一个真实隐患：`virtio_gpu::IrqGuard` 原实现按 `saved & 2` 判断后 `csrsi`
重新开中断，**嵌套 guard 内层 drop 会把外层仍需保持的屏蔽态放掉**；现改为
`irq_save`/`irq_restore` 配对。

剩余分布（第二/三档的输入）：

| 文件 | 剩余 `asm!` | 性质 |
| --- | --- | --- |
| `main.rs` | 25 | 陷入入口 `global_asm!`、启动汇编 → L2-b / L2-d |
| `vm.rs` / `mmu.rs` | 7 / 4 | Sv39 页表与 `satp` → L2-a |
| `gdbstub.rs` | 5 | 寄存器包（文件头注释仍写 aarch64）→ L2-c |
| `process.rs` / `interrupt.rs` | 3 / 3 | 陷阱帧、`scause` 分发 → L2-b |
| `crash.rs` / `elf.rs` / `bionic_shim.rs` | 2 / 1 / 1 | 转储与段加载的零散指令 |
| `timer.rs` / `sched_cfs.rs` / `linux_compat.rs` / `allocator.rs` | 各 1 | 探针、`global_asm!` 停车场、系统调用入口 |

### 3.2 第二档：门面化（约 50 处）

| # | 事项 | 落点 | 说明 |
| --- | --- | --- | --- |
| L2-a | `paging` 门面 | `vm.rs`(12)、`mmu.rs`(5)、`process.rs`(20)、`sched_cfs.rs`(29) | Sv39 PTE 位域 ↔ TTBR/页表项。先抽 `Pte` 与 `PageTableOps`，`vm::build_identity_map` 保留在 `kunxarch::riscv64::paging`，内核只认「映射/解除/切换」动词 |
| L2-b | `trap` 门面 | `main.rs`(35)、`interrupt.rs` | 陷入入口 `global_asm!`、现场保存/恢复布局、`stvec` ↔ `VBAR_EL1`。内核提供 `TrapFrame` 结构，架构层负责填 |
| L2-c | `gdbstub` 寄存器包 | `gdbstub.rs`(8) | `g` 包布局 aarch64(788B) ↔ rv64；现在文件头还写着「（aarch64）」 |

### 3.3 第三档：启动链（约 30 处）

| # | 事项 | 落点 | 说明 |
| --- | --- | --- | --- |
| L2-d | `_start` / 引导栈 / 从核停车场 | `main.rs` `global_asm!`、`linker_qemu.ld`、`linker_pi4.ld` | 逐架构一份：RISC-V 经 OpenSBI 从 0x80200000 起、栈在镜像尾（PMP 保护区）；aarch64 栈在内核下方 0x40000000 |
| L2-e | Makefile `ARCH` 变量 | 顶层 `Makefile:71` | `TARGET := $(ARCH)-unknown-none-elf`，`ARCH ?= riscv64gc`；新增 `make arch-check` 跑三目标编译矩阵 |

### 3.4 第四档：不做

| 事项 | 理由 |
| --- | --- |
| 把 `bionic_shim` / `linux_compat` 的 syscall 编号抽象化 | 它们是 **Linux ABI 语义**，不是 ISA。编号按 aarch64 通用表定，rv64 用同一表（已验证），不需要按架构分叉 |
| 跨 ISA 二进制兼容（L3） | 见 §0。若要，正确做法是**用户态** `archd` + ELF 解释器，不进内核 |

---

## 4. 验收标准

L1 + L2 完成的判定，按可执行性排序：

1. `make arch-check` 绿：`kunxarch` 三目标 + 内核 riscv64 全绿；
2. `grep -rc 'asm!' kunxcore/src` **总数 < 30**，且集中在 `kunxarch` 之外为零；
3. QEMU rv64 回归：启动日志、OOBE、桌面帧间隔与本次基线一致（±5%）；
4. 断网/无 DTB 的降级路径：缺 `compatible` 时落 `generic` 后端仍能出串口；
5. 第二个 target 至少到「能编出 aarch64 内核镜像」（不要求本轮能启动）。

**明确不在本轮验收**：aarch64 真机启动。那需要 EL2→EL1 降权、`VBAR_EL1` 向量表、
TTBR0 页表、GICv2 中断路由、PSCI 通道选择一整套，属独立里程碑。

---

## 5. 风险与回滚

| 风险 | 影响 | 兜底 |
| --- | --- | --- |
| 机械替换漏改嵌套临界区 | 中断在内层被提前放行 → 偶发重入 | 一律用 `irq_save/irq_restore` 配对，不混用 `disable/enable`；改完跑 `tests/scripts` 回归 |
| `fence` 语义被弱化 | 跨核握手偶发丢数据（TCG 上难复现） | `cpu::fence()` 在 rv64 映射为 `fence rw,rw` 原文，aarch64 为 `dsb sy`，不做合并优化 |
| paging 抽层引入 PTE 位域错误 | 用户态段权限错 → 崩溃/越权 | 抽层前后对比 `vm.rs` 单测 + `/map-diag` 日志（现有诊断输出）逐字段一致 |
| 改动面大难回滚 | — | 全部改动在单一分支；接入层与第一档已拆为 3 个可独立编译的提交（§1.5），后续各档继续按档位提交 |

---

## 6. 需要你点头的两个取舍

1. **L1-a 的兜底后端 `generic`**：默认只保证「串口 + DTB 设备发现 + 帧缓冲探测」，
   不做任何板级假设。可以接受吗？还是希望陌生板子直接拒绝启动（fail-fast）？
2. **L2-d 启动链**要不要本轮一起做？它决定「第二个 target 能编」还是「能启」。
   建议本轮只到「能编」，启动链放进独立里程碑——因为它会动 `_start` 和链接脚本，
   风险与 L1/L2 其余部分不在一个量级。

---

## 7. 回归期发现（既有缺陷，非本次改动引入）

两条都是写回归脚本时撞出来的，都用改动前的基线内核（`8db45a3`）复核过，
**基线表现相同**，因此不计入本次改动的回归判据。

### 7.1 `-smp ≥ 2` 整机静默：启动核假定为 hart 0

`kunxcore/src/main.rs` 的 `_start` 里：

```asm
_start:
    csrw sscratch, zero
    bnez a0, park        # ← 假定 boot hart 的 hartid 恒为 0
```

而 QEMU `-smp 4` 时 OpenSBI 给的 `a0`（hartid）是 **2**（可从串口
`Boot HART ID : 2` 直接看到）。于是所有 hart 都跳进 `park`，等一个永远不会
置位的 `SCHED_READY`，串口一行内核输出都没有——看起来像内核根本没加载。

- 对照：基线内核 `-smp 4` 同样零输出，`-smp 1` 正常。
- 影响：目前只以单核启动（Makefile 与回归均不传 `-smp`），所以没有暴露。
- 修法（属 §3.3 启动链，不在本轮）：不按 `a0 == 0` 判启动核，改为
  「第一个抢到原子票据的 hart 跑主流程，其余 park」，或读 DTB
  `/chosen` 的启动核；同时 `park` 的唤醒条件要能处理「启动核不是 hart 0」。

### 7.2 `smoke_test.py` 的失败是镜像问题，不是内核问题

`--kernel` 指向仓库内 `kunxcore/ramdisk.img` 时，`run /bin/hello` 无输出；
但用脚本自带的 `build_kernel()` 构建隔离镜像时，hello 打印 `HELLO-FROM-APP`、
`probe` 的 `[syscall-test] 通过` 与 `退出码=0` **全部正常**。

结论：内核用户态路径没问题，是仓库里那个 ramdisk 停留在 11-14、缺后加应用。
建议 `smoke_test.py` 缺省走 `build_kernel()`，或把 ramdisk 生成纳入 `make` 的
前置依赖，避免「加载失败」被误读成内核回归。

### 7.3 回归判据本身

`tests/scripts/arch_regression.py`（基线 `tests/arch-regression-baseline.json`）
覆盖两条路径共 15 项，是这几天的守门人：

```sh
python tests/scripts/arch_regression.py            # 与基线比对
python tests/scripts/arch_regression.py --record   # 重采基线（确认变更是预期的）
```
