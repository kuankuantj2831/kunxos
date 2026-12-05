# KunxOS 显示性能基线（脏区域合成器 + 240Hz 帧时钟）

> 目标：为应用直绘路径接入内核脏区域合成器后的 240 FPS 显示预算建立可量化
> 基线，提供帧率测试报告模板与超预算时的降级方案（`anim::perf_test` 的判定
> 输出引用本文档的降级计划）。

## 1. 测试接入点

- **内核启动期自动化**：`kunxcore/src/main.rs` 在调度器启动前调用
  `anim::perf_test()`（GIC/定时器就绪后、用户态 UI 接管显示前，单核无抢占，
  不与其他路径冲突），输出前缀 `[anim-perf]` 到串口。
- **场景（`kunxcore/src/anim.rs`）**：
  - 0 — 定时器看门狗：CNTP 120Hz → `frame_tick` → `composite` → `present`
    全管线持续推进；
  - A — 局部脏区（320×200 移动矩形，模拟时钟/通知/拖动）经
    `fb_damage` → 脏区拷贝 → `composite` → `present`；
  - B — 整屏脏区（最坏情况：页面切换/整帧重绘），540×960 实测后按像素比
    （×4）线性外推 1080p 预算（纯 CPU 行拷贝/混合是线性带宽瓶颈）；
  - C — 内核覆盖窗口 alpha 混合（Home-Indicator 式 overlay）的合成成本。
- **运行中观察**：shell `perf on|off|stats` 打开/关闭屏幕右上角
  `FPS / CPU% / MEM%` overlay（合成器每帧呈现前绘制，单帧 <1ms），
  `perf stats` 打印累计统计。

## 2. 帧时钟与判定阈值

| 项 | 值 | 说明 |
| --- | --- | --- |
| 帧时钟 | 动画逻辑通道（RISC-V 监督定时器复用），常态 **4.17ms = 240Hz** | 与调度 tick（10ms）解耦；热/低电降档 90/60Hz |
| 每帧预算 | 4.17ms | 240Hz 理论预算 |
| 单帧 render 判定 | p95-render < 4.17ms → “240Hz OK” | 合成+呈现耗时 |
| 验收阈值 | p95 < 12ms | 任务验收线（宽松上界） |
| 掉帧判定 | 帧间隔 > 12ms | 计入 drops 计数 |

无掉帧条件：帧间隔 p95 < 12ms 视为流畅（240Hz 预算内为 4.17ms）。

## 3. 帧率测试报告模板

每次基线测试按下表记录（分辨率取当前屏；`render` 为合成器 composite+present
耗时，`ival` 为呈现帧间隔，均取 min/avg/p95/max，µs）：

| 分辨率 | 场景 | FPS | 间隔 min | 间隔 avg | 间隔 p95 | 间隔 max | render avg | render p95 | render max | 掉帧(>12ms) | 判定 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 540×960 | 0. 定时器看门狗（120Hz 驱动） | 35 帧/300ms | — | — | — | — | — | — | — | — | 120Hz 帧时钟 OK |
| 540×960 | A. 局部脏区 320×200 | … | … | … | … | … | … | … | … | … | … |
| 540×960 | B. 整屏脏区（最坏） | … | … | … | … | … | … | … | … | … | … |
| 540×960 | C. 覆盖窗口 alpha 200×200 | … | … | … | … | … | … | … | … | … | … |
| 1080p（外推） | B′. 整屏脏区 ×4 像素 | … | … | … | … | … | … | … | … | … | … |

环境信息（逐次记录）：QEMU `-cpu cortex-a72 -m 512M -device ramfb`、TCG/KVM、
memcpy 实现（字节循环 / ldp-stp 宽通道）。

### 3.1 基线示例（2026-08-27，QEMU virt TCG，ramfb 540×960，ldp-stp memcpy）

| 场景 | FPS | ival min/avg/p95/max (µs) | render avg/p95/max (µs) | 掉帧(>12ms) | 判定 |
| --- | --- | --- | --- | --- | --- |
| 0. 定时器看门狗 | 35 帧/300ms（≈117FPS） | — | — | — | 120Hz 帧时钟 OK |
| A. 局部脏区 320×200 | 1066* | 463/938/1614/1887 | 734/1458/1704 | 0 | 120Hz OK |
| B. 整屏脏区 | 411* | 2322/2428/2679/2949 | 1590/1757/1874 | 0 | 120Hz OK |
| C. 覆盖窗口 alpha | 902* | 818/1108/1395/1646 | 1120/1439/2212 | 0 | 120Hz OK |
| 1080p 整屏（外推 ×4） | 164* | — | 6360/7028/7496 | 0 | 120Hz OK（8.33ms 内，余量 ~1.3ms） |

\* A/B/C 的 FPS 为基准循环直接驱动 `fb_present` 的**合成吞吐**（不受 120Hz
帧时钟约束）；实际显示节奏由 CNTP 120Hz 或应用的 `FBIO_PRESENT` 决定。
帧时钟看门狗（场景 0）才是屏幕上真实帧率的度量。

## 4. 结论与风险

- 540×960 全部场景 p95-render 在 1.5~1.8ms，远低于 8.33ms 预算；整屏脏区
  拷贝约 2MB/1.6ms ≈ 1.26GB/s（内核 ldp-stp memcpy）。
- 1080p 整屏外推 p95 ≈ 7.0ms，恰好落在 8.33ms 预算内（余量狭窄）；这是纯
  拷贝带宽下限，任何额外混合/覆盖/日志开销都会突破预算。

## 5. 降级方案（1080p 纯 CPU 脏区合成超预算时）

按成本从低到高：

1. **脏区合并与钳制**：局部更新合并/相邻矩形归并为包围盒（MAX_DIRTY=32 已
   实现整屏回退）；时钟/文本类小矩形保证单矩形拷贝，CPU 成本与面积成正比。
2. **动态分辨率渲染**：应用按 60~75% 分辨率渲染到自身 back buffer，合成器
   放大到 1080p 扫描输出（最近邻/双线性由内核合成路径完成）。像素带宽
   降低到 ~1.1~2.1MB/帧，渲染成本随面积平方下降。
3. **部分合成器回退**：脏矩形数 > 阈值（如 8）且总脏面积 > 屏面积 50% 时
   退化为整屏单矩形拷贝（一次 memcpy 优于多次零散矩形）+ 脏区 clean；把
   最坏情况固定为有序的整屏拷贝，避免碎片化拷贝开销不可预测。
4. **帧率阶梯**：120Hz → 90Hz → 60Hz（CNTP 周期 11.1ms / 16.67ms），在
   1080p 上保持 p95 < 帧预算；60Hz 预算 16.67ms，纯 CPU 整屏有 2.4 倍余量。
5. **NEON 宽通道**：`ldp/stp`（16B/迭代）升级到 `ld4/st4` 或 `fmov`+NEON
   （128B/迭代）与 `dccvap` 直写（跳过 D-cache 写回），拷贝带宽可再提高
   2~4 倍；仅需修改内核 `memcpy` 的 hot path，所有调用方自动受益。
6. **区域级 HW 加速（未来）**：virtio-gpu/DRM scanout 由设备端 DMA，内核
   只提交脏区列表；当前 ramfb 每帧必须完整写回整屏扫描缓冲（缓存行 clean
   或整帧），此项不做（约束：不引入 GPU 驱动）。
7. **光标 overlay 保持小脏区**：光标移动只提交 26×26 脏矩形（恢复旧位 →
   备份新位 → 画光标 → `fb_damage_present`，贴图 24×24 + 1px 边距），是
   当前唯一有效的区域级优化，任何降级策略下都必须保留。

工程记录：每次基线运行把 §3 模板另存为
`docs/perf-baseline-<分辨率>-<日期>.md`，并与上次基线对比标记回归。
---

## 5. 「宣称 240Hz、实际两三帧」的成因（2026-12-04 排查）

本节是对现象的解释与已做修正，属于**代码路径分析**结论；具体毫秒数需在
QEMU 实测后回填 §3 模板。

### 5.1 两套口径不是一回事

§3.1 的 411 FPS / 164 FPS 度量的是**内核合成器**的 `composite + present`：
数据源是已经画好的像素，工作内容是「脏区矩形拷贝 + 扫描输出翻转」，是纯
带宽任务。它**不包含应用侧的绘制**。因此这个数字只说明「合成和上屏不构成
瓶颈」，不能当作应用帧率。

### 5.2 应用每帧真正做什么

以 540×960 为例，一帧全屏重绘要跑完：

| 阶段 | 每像素工作量 | 全屏(51.8 万像素)合计 |
| --- | --- | --- |
| `starlight::paint` 背景渐变 | 2 次 `blend`（各 3 次 `/255`）+ 3 次除法 | **约 470 万次整数除法** |
| 毛玻璃面板 `glass_rect_style` | f32 双线性（12 次浮点乘加）+ 1–3 次 `blend` | 数十万次 softfloat |
| 字形绘制 | 已走字形缓存，成本可忽略 | — |
| `flip()` 整屏提交 | `copy_nonoverlapping` 2MB | 一次 2MB memcpy |

关键在 `divu`：RISC-V 的整数除法在 QEMU TCG 里是辅助函数调用，单次远贵于
一次加法。按 470 万次/帧、单次数十 ns 估算，**仅背景渐变一项就是 100ms 量级**
（约 5–10 FPS 上限）；再叠加毛玻璃的 softfloat 与 2MB 拷贝，落到两三帧是
必然结果。这也解释了为什么「动画一起就卡、静止时还好」——静止时不重绘。

### 5.3 已实施的修正

1. `shared/glass.rs` 与 `shared/starlight.rs` 的 `/255` 改为
   `(v + (v >> 8) + 1) >> 8`：**对 0..=65025 穷举验证与整数除法逐位一致**
   （65535 处差 1，但 blend 的通道权重上界是 65025，触及不到）。
2. `starlight::paint` 去掉每像素三次除法：归一化坐标改为倒数步进
   （乘法 + 移位），光域强度改为定点乘数（`52/18000 ≈ 190/65536`、
   `112/14000 ≈ 525/65536`，峰值差 ≤1/255），行方向常量提到行外。
3. 毛玻璃双线性放大由 f32 改 8 位定点（`lerp2`），采样坐标由
   `dx/DOWN - 0.5` 的 f32 除法改为 `dx*64 - 128` 的整数形式
   （`DOWN = 4` 为 2 的幂），整条放大路径不再有浮点。
4. `poll_input` 里的几何查询（2 次 ioctl）由每帧一次节流到 200ms 一次；
   首次调用仍会执行，启动时尺寸获取不受影响。

### 5.4 还没做、且收益明确的

- 背景渐变**缓存**：`draw_gradient_bg()` 的结果只依赖 (宽, 高, 调色板)，
  完全可以在首次绘制后缓存，之后每帧退化为一次整屏拷贝。代价是每个应用多
  2MB 静态 BSS，会让 ELF 装载与 BSS 清零略微变慢——需要实测权衡。
  **（修正）`launcher` 已经这么做了**：`BG_BUF` + `BG_KEY`，调色板不变时
  `draw_background` 直接 `copy_from_slice` 整屏拷贝。所以桌面背景不是每帧
  跑 `starlight::paint`；本项只对 `settings` / `oobe` / 其他直接调
  `draw_gradient_bg` 的应用成立。
- 全屏应用在**无动画的帧**不应整屏重绘；当前 `mark_dirty` 脏区能力已有，
  但不少应用在交互帧仍走整屏路径。

## 6. 应用启动耗时构成（2026-12-04 代码路径分析）

### 6.1 启动路径

`launcher` 点击图标后：

1. 启动动画开始（`LAUNCH_DUR_US = 300_000`），**同时** `fork + execve` 子进程；
2. 写门控文件 `/data/oobe/.launch_gate = '0'`；
3. 子进程：内核 `execve` 从 SFS 读 ELF → 按需分页 → `_start` → `k_main`；
4. 子进程 `fb_init()`：`open("/dev/fb0")` + `mmap`，然后 `font_init()`；
5. `font_init()` 读并解析 **3 个 TTF**：`cn.ttf`(228KB) + `icon-fill`(63KB)
   + `icon-line`(75KB)；
6. `wait_launch_gate()` 每 5ms 轮询门控文件，直到 launcher 动画结束写 `'1'`；
7. 首帧渲染 → `flip()` → 首次 `FBIO_PRESENT`。

### 6.2 两个可解释的部分

- **300ms 下限是设计造成的**：门控在动画结束才放行，应用首帧不可能早于
  300ms 出现。若实测总时长明显小于 300ms + 一次轮询，说明"慢"主要来自
  动画本身而非加载。
- **首帧缺页**：back buffer 是 `mmap` 按需分页（`sys_mmap` 只预留地址空间），
  540×960 整屏首绘会触发约 **512 次缺页**（每次分配+清零 4KB 并刷 TLB）。
  TCG 下这是首帧延迟的固定成本，稳态帧不受影响。

### 6.3 已加的诊断打点

| 打点 | 位置 | 含义 |
| --- | --- | --- |
| `[perf] font_init <ms>ms` | `shared/ttf_text.rs` | 字体读取 + 解析耗时（已有） |
| `[boot] first_frame <ms>ms` | `shared/app_kit.rs` | `fb_init` 到首帧上屏（新增） |

两行相加≈子进程侧总耗时。与 300ms 门控对比即可判断瓶颈在"加载"还是"动画"。

### 6.4 需要实测后再动的优化（未实施）

1. **图标字体惰性化**：`font_init` 无条件解析 icon-fill/icon-line 两个 TTF，
   只有真正画 emoji/图标的应用需要。改成首次使用时加载，可省 2 次解析。
2. **`PixelBuffer` 容量按实际屏幕分配**：当前容量固定为
   `MAX_PIXELS = 1920×1200 = 9.2MB`，而 540×960 只需 2MB。按需分页让它不
   立即付出代价，但地址空间与后续缺页统计仍按 9.2MB 记账。
3. **首帧缺页批量化**：若内核支持"一次 mmap 预置匿名零页"，首帧可去掉
   数百次缺页；属 ABI 级改动，需单独评估。

---

## 7. fork 成本实测拆解与两项修正（2026-12-05）

### 7.1 度量口径

`[perf] fork pid=N 页数(total=…,预留=…,拷贝=0) 耗时=…us`：`total` 是父进程
记录表条数，`预留` 是其中「已 mmap/brk 但从未访问」的 `LAZY_PAGE` 条数。
`copy_address_space` 已把这些页面的复制数计为 0（COW），真正的成本在于
**逐页建页表映射 + 父页降级 + 引用计数**。

### 7.2 修正一：像素缓冲按「真实长度」映射（`shared/pixel_buffer.rs`）

原实现按 `capacity`（调用方声明的布局上界）`mmap`，而 `capacity` 恒为
`MAX_PIXELS = 1920×1200`。内核 `mmap_anon_with_flags` 会为映射范围内**每一页**
登记一条 `LAZY_PAGE` 预留记录（见 `bionic_shim.rs` 的 `for i in 0..pages`），
因此一个 9.2MB 的缓冲即使只用 2MB，也会留下 2250 条记录供 fork 逐条处理。

改为按 `len`（当前可见长度）映射，`capacity` 退化为纯上界断言；映射保持惰性
（`resize_len` 不再立即建立映射，否则冷启动会把六七个从未用到的缓冲一起映射，
反而更糟——第一版就踩了这个坑，实测只省下 796 页）。

效果（540×960，launcher → settings）：

| 项 | 改前 | 改后 |
| --- | --- | --- |
| fork 页数 | 6286 | **2685**（-57%） |
| fork 耗时 | 39.6ms | 36.6ms（-8%） |
| `[boot] first_frame` | 874ms | **755ms**（-14%） |
| 桌面 + 设置截图 | — | **逐字节一致** |

结论要如实说：**这一项主要省的是记录与内存，不是 fork 时间**——因为
`预留=0` 的观测显示 LAZY 记录本身几乎不耗时（3600 条约 3ms），而剩下的
2685 条真实页平均每页 13.6µs。时间在真实页那一侧。

### 7.3 修正二：fork 批量建映射、末尾统一刷 TLB（`vm.rs` + `process.rs`）

`map_page_in` 每建一页都执行 `fence rw,rw` + `sfence.vma <va>`。fork 要给
上千页改 PTE，于是每页两次屏障；TCG 下 `sfence.vma` 会真的刷软 TLB。

新增 `map_page_in_raw`（不刷）与 `flush_tlb_all`（`sfence.vma zero,zero`），
`ProcPageTable::add_page_with_pte_flush(..., flush=false)`，fork 全部建完后
统一刷一次。

| 项 | 改前 | 改后 |
| --- | --- | --- |
| fork（3699 页） | 44.4ms | **5.7–6.1ms** |
| 单页成本 | 12.0µs | **1.56µs** |
| fork（515 页，系统服务） | 7.1–8.3ms | **3.0–3.4ms** |

**安全前提**（代码注释里已写明）：批量期间不得通过用户地址翻译访问内存；
父页降级为只读后必须在下一次 EL0 执行前完成刷新，否则父进程可能用旧的可写
TLB 项直接写入共享页，COW 失效且极难复现。当前 `copy_address_space` 只写
页表与内核记录，不碰用户内存，刷新紧跟在循环之后。

### 7.4 顺带修掉的一个测试可靠性问题

`[launcher] tile/folder-app/dock` 的坐标行原本由六七次 `print` 拼成，段与段
之间是可被抢占的窗口。实测出现过 `[launcher] folder-app file` 被另一进程的
`[vfs] open 失败 …` 插空、尾部 `s cx=270 cy=314` 丢失，宿主脚本解析不到坐标
后**静默跳过**该应用——表现成「files 起不来」，实际应用正常。改为 `LineBuf`
一次 `write` 输出整行。

### 7.5 还没做

- vfork（已在 8 节实现）：把 fork 的 5.7ms 再降到约 1ms，并消除父进程 2685 页
  的 COW 降级（父进程下次整屏渲染会逐页 `cow_break`，而 `cow_break` 还要线性
  扫描整个记录表）。
- 记录表按需增长：每个子进程都 `alloc_zeroed` 一张 1.5MB、容量
  `MAX_USER_PAGES=65536` 的记录表，而实际只用 2–4 千条。

## 8. vfork：不复制地址空间的 fork（2026-12-05）

### 8.1 做了什么

`apps/*` 里「fork 之后子进程只做 execve」的路径全部改用 vfork
（`kunxrt::process::vfork()`，`clone(CLONE_VM|CLONE_VFORK|SIGCHLD) = 0x4111`）：

| 调用点 | 说明 |
| --- | --- |
| `apps/launcher/src/app_launch.rs` | 启动应用（最热路径） |
| `apps/store/src/main.rs` | 安装/打开 pkg（两处） |
| `apps/files/src/main.rs` | 打开文件的外部程序（`fork_child(f: fn())` 仍是普通 fork——闭包可能分配） |
| `apps/audiomix/src/main.rs` | `spawn_tone` |

内核侧（`kunxcore/src/process.rs`）：

1. `sys_clone` 识别 `CLONE_VFORK`（`linux_compat.rs`），不再落到「完整 fork」分支；
2. 子进程**借用**父进程页表（`ProcPageTable::borrow_boxed`：只写 `ttbr0`，
   记录表为 `Pages::NONE`），完全跳过 `copy_address_space`；
3. `Process` 新增 `pt_borrowed` / `vfork_parent` / `vfork_child`——「借用态」是
   归还所有权的唯一凭据（0 是合法 pid，不能用零值当默认）；
4. `execve` 换页表时 `release_address_space(pid, img.pt, /*owns_old=*/false)`，
   随后 `vfork_notify_exec` 清借用态并唤醒父进程；
5. 借用态进程退出时 `reap` / `reap_forced` **跳过**全部释放；`exit()` 只唤醒
   父进程，**不清** `pt_borrowed`（清了就等于把父进程的根表交给分配器）。

### 8.2 实测（540×960，launcher → 应用，18 应用全量回归）

`[perf] vfork pid=N 阻塞=K次 等待=Uus 通知@=Vus fork_parent总耗时=Wus`

- `通知@` = 子进程 exec 通知落在父进程开始等待之后多久（≈ 子进程 exec 耗时）；
- `等待 - 通知@` = 父进程被唤醒后没有拿到 CPU 的调度延迟（见 8.3）。

| 应用 | 等待 | 通知@（exec） | 唤醒后调度延迟 | fork_parent 总耗时 |
| --- | --- | --- | --- | --- |
| Phone | 32.9ms | 28.7ms | **4.2ms** | 34.2ms |
| Settings | 35.7ms | 33.1ms | **2.7ms** | 37.7ms |
| Files | 32.6ms | 28.9ms | **3.8ms** | 33.7ms |
| Camera | 56.6ms | 52.1ms | **4.4ms** | 57.7ms |
| 19 次启动（18 应用） | 28.5–56.6ms | 25.0–52.1ms | **2.5–4.9ms** | 33.7–57.7ms |

创建期本身（此前带分段打点实测）vfork **2.3–3.0ms**，同场景 fork
**6.2ms（4206 页）/ 19–20ms（store）**——省掉的就是 `copy_address_space` 那一段
建表，以及父进程那几千页被 COW 降级的副作用（下次整屏渲染要逐页 `cow_break`）。

注意 `fork_parent 总耗时` 不再等于「创建成本」：vfork 的父进程要在系统调用里
阻塞到子进程 exec，所以这 33–58ms 里主体是**子进程 exec 的时间**（ELF 加载 +
`[diag]` 串口打印），不是父进程在烧 CPU。个别应用 总耗时 − 等待 ≈ 19ms，是
`fork_parent` 尾部 `csrsi` 放开中断后父进程被定时器切走、直到子进程 exec 完
才回来进等待段（无害，但会计入总耗时）。

### 8.3 顺带修掉的两个问题

**（1）父进程唤醒后被饿 40–200ms（`sched_cfs`）**

vfork 之后 launcher 第一次出现「阻塞再唤醒」的形态，立刻暴露了调度器的一个
长期偏斜：新任务的 vruntime 起点取自全局 `min_vruntime()`，而这个「全局最小」
包含长期阻塞的任务（休眠期间 vruntime 不涨），于是新任务的起点永远远低于正在
跑的前台任务 —— 两者落差随前台任务运行时长无限拉大，新任务一旦被选中就会
**连续跑掉整段落差**，前台任务一次都拿不到 CPU。

实测：launcher 被饿 44ms（settings）/ 197ms（files），启动动画停住，应用等启动
门闸等到 `[perf] font_init 1957ms`。修法是新增 `initial_vruntime()`：新任务从
**当前运行任务**的 vruntime 起步、再让出 `TIME_SLICE` 的领先量。

| 项 | 改前 | 改后 |
| --- | --- | --- |
| settings 唤醒后调度延迟 | 44.6ms | **3.9ms** |
| files 唤醒后调度延迟 | 197.4ms | **4.4ms** |
| files `[perf] font_init` | 1957ms | **1477ms** |
| 全量回归（18 应用）耗时 | >900s（超时中断） | **162–205s 全 PASS** |

**（2）vfork 父进程在创建期被定时器切走**

`create_child_process` 内部的 ipc/vfs 引用计数助手（`pipe_add_ref` 等）按
「调用方未持关中断」的旧假设无条件 `csrsi sstatus, 2`，把 `fork_parent` 入口的
屏蔽态打开了。父进程于是被切走，而刚插入队列的子进程带 3s 启动 deadline，会把
父进程饿到它第一次 I/O 阻塞为止（实测 60–90ms）。修法：`create_child_process`
返回后重新 `csrci sstatus, 2`，屏蔽态里插队列 + 立刻 `block_current()`。

### 8.4 回归

- `tests/scripts/apps_regression.py`：18/18 PASS（162s）；
- `tests/scripts/smoke_test.py`：probe 的全部 syscall 用例（含 fork/COW 自检）PASS；
- 新增 `tests/vfork_guest.rs`（`tools/test_audit_guest.py --source tests/vfork_guest.rs`）：
  覆盖「exec 前直接退出」「execve 失败 exit(127)」「execve 成功」三条分支，
  每条之后都校验父进程的 16KB 已知图案 + 2MB 大块分配改写再复查——
  用来钉死「借用态页表被误释放」这一类致命错误。

### 8.5 查清：转场耗在 flip 的亮度 LUT（2026-12-05）
> 排查过程记录。结论与解法已被 8.6 / 8.7 取代，`flip()` 现在没有任何亮度分支。

- **启动门闸不是瓶颈，转场里 `flip()` 的亮度 LUT 才是**（2026-12-05 查清，
  此前「openat 轮询抢 CPU」的猜测是错的）。
  - `[perf] 门闸放行 0–12ms`：`gate_release()` 本身很快。
  - `[perf] 门闸轮询 62 次 等待=430ms syscall=11ms 占比=2%`：子进程每 5ms
    一次的 `openat+read+close` 只占轮询时间的 2–4%，12 次/秒的 syscall
    不足以抢走 launcher 的 CPU。
  - `[perf] 转场帧` 把每帧拆成 render / flip / memcpy / present：
    render 11–21ms（全屏缩放+白闪+瓦片采样都在这里，**不是**瓶颈），
    flip 5–9ms（lvl=100）或 **92–193ms（lvl=85）**，其中 memcpy→FB 段
    （=（`lvl<100` 时）亮度 LUT 扫描）单独就有 **118–141ms/帧**，
    内核 `present` 只有 3–9ms。
  - 结果：转场 13–30 帧 × 13–41ms = 0.4–0.6s（lvl=100）；
    亮度 <100 时 6–8 帧 × ~190ms = **1.4–1.7s**。
  - 根因链：`flip()` 在 `lvl<100` 走逐像素 LUT（518400 px × 3 次查表），
    TCG 下约 20–50 倍于同尺寸 memcpy；而 lvl 会**中途掉到 85** ——
    settings 的默认亮度就是 85，`wallpaper_sync_from_prefs()` 在应用返回
    桌面时重读 `/data/oobe/brightness`，于是「访问过设置页之后」的每次
    启动都落在 LUT 路径。实测 18 次启动：Settings 之前 5 次 flip=4–9ms，
    Settings 之后 13 次 flip=92–193ms，断点正好在 Settings。
- **亮度 LUT 的微优化没有出路**：改成「单表 5-6-5 索引、每像素只查 1 次」
  实测反而更慢（146ms vs 108ms/帧）——瓶颈是指令数，不是查表次数。
  同理，「搬到内核 present 里做」也不会变快（同样的像素循环、同样的 TCG）。
  唯一的出路是**别每帧扫全屏**，见下面「已做」。

### 8.6 已做：亮度烘焙进转场缓存层（2026-12-05 晚）
> 已被 8.7 取代：客户端烘焙整套拆掉，`BACK_LVL` / `bake_level_for` /
> `DESK_BAKED_LVL` 均已删除。保留作为中间状态记录。

思路：转场各帧的 `BACK_BUF` 都由**固定的几个源**合成（桌面快照、应用末帧、
图标瓦片），所以把 `level/100` 并进这些源，转场期间 `flip()` 只做 memcpy。

- 启动转场：`darken_frame_buf(level)` 把「压暗 165/255」与亮度合并进一张
  256 项 LUT，快照扫描一次即最终像素；`prepare_launch_tile(level)` 让 112×112
  瓦片同处一个亮度域；`build_white_lut(fade, white)` 的白闪终点从 255 改为
  `255×level/100`，与旧路径逐像素等价（离线比对 256×8 组合最大差 1/255）。
- 返回转场：`desk_bake_for_return()` 在应用前台空闲期就把亮度烘焙进
  `DESK_BUF`（并记 `DESK_BAKED_LVL`，亮度变了走兜底重绘），`start_return`
  把应用末帧一起烘焙。
- `flip()` 用主循环的 `BACK_LVL` 判断「BACK_BUF 是否已是最终像素」，
  该标记由 `render_frame()` 每次整屏合成后声明（转场写各自亮度，其余写
  MAX）。**必须按内容而不是按 phase 判断**：转场结束那一帧 phase 已回
  Idle 而 BACK_BUF 还是烘焙末帧，按 phase 判会让整个桌面永久再暗 15%。

实测（18 应用全量回归，540×960 TCG）：

| 项 | 改前 | 改后 |
| --- | --- | --- |
| 启动转场单次 | 390–1952ms | **390–504ms** |
| 启动转场帧工作 avg | 13–244ms | **13–42ms** |
| 启动转场 flip | 4–193ms（memcpy 1–186ms） | **4–14ms（memcpy 1–6ms）** |
| 返回转场帧工作 avg | 103–118ms（flip 84–98ms） | **6–8ms（flip 4ms）** |
| `font_init` 中位 | 1363ms（max 1820） | **934ms（max 1148）** |
| 回归总时长 | 168–205s | **133s** |

视觉验证（临时把亮度钉 85，抓帧比对四角壁纸像素）：启动转场背景 =
原始桌面 ×0.55（= 165/255 × 85%），白闪峰值 216 = 255×0.85，100% 亮度下
×0.647；返回后桌面 197.9 ≈ 桌面帧 198.8。均与改动前逐像素一致。

### 8.7 已做：亮度收归合成器统一施加（2026-12-05 深夜）

8.6 的做法（每个客户端把亮度乘进自己的缓存源）解决了转场，但留下两条：
「谁烘、谁没烘」的标记容易出错，「应用前台期间不受亮度调节」无法修。
所以把施加点整体挪进合成器，客户端只画原始像素。

分工（`kunxcore/src/compositor.rs`）：

- `canvas`（`/dev/fb0` mmap 目标，应用直绘）**永远存原始像素**；
  `back` / `front` **恒为已烘焙亮度域**。亮度只在 `canvas → back` 的拷贝里
  施加一次，`back → front` 用 `copy_rect_raw` 纯搬运（否则 ×level²）。
- `fb_present_once` 的 `copy_rect_pixels` 承担烘焙：`level >= 100` 直接整行
  memcpy；否则查 256 项 `v*level/100` 的 LUT。大矩形
  （`row_w >= 128 && area >= 20000`）走 `BAKE_SAMPLE_STRIDE = 8` 的水平降采样
  ——每 8 px 算一次复制给同组。这是唯一有效的减负手段：瓶颈是指令数不是
  查表次数，5-6-5 单表索引反而更慢（见 8.5）。
- 新 ioctl：`FBIO_SET_BRIGHTNESS = 0x4606`（写 u32，0..=100）、
  `FBIO_GET_BRIGHTNESS = 0x4607`（读走返回值）。这是亮度的唯一控制点。
- launcher 侧只剩 `sync_brightness()`：把「偏好 × 渐亮 α」合成一个数，变一次
  发一次。渐亮不再是逐帧烘焙，而是一串亮度级变化。`flip()` 三路（整屏 /
  stride 回退 / 脏矩形）全部退回纯 memcpy，没有任何亮度分支。

**两个必踩的坑**（都是「改了但不生效」，各花一轮才定位）：

1. `set_brightness` 里光 `invalidate_all()` 不管用。IRQ 侧的 `composite()`
   会抢先消费整屏脏区（它只混内核窗口、不从 canvas 回填），应用 present 时
   脏区已空 → 屏幕上只有一小块变暗。修法：`BAKE_GEN` / `BACK_GEN` 代际，
   `fb_present_once` 里 `rebake_all` 强制整屏 canvas→back。
2. 整屏重烘焙之后，`present()` 仍只把 `C.last_dirty` 推给扫描输出 → 屏幕上
   还是只有一小块。修法：代际不一致时把全屏当唯一脏区送一遍。

实测（540×960，18 应用全量回归；100% 与 85% 各一整轮，均为**真实 launcher**
而不是 rootfs 里那份预置二进制）：

| 项 | 100% | 85% |
| --- | --- | --- |
| 回归 | 18/18 PASS | 18/18 PASS |
| 桌面壁纸区域均值（80×80） | 232.1 / 236.9 / 251.3 | **197.1 / 200.8 / 213.3** |
| 比值 | — | **0.849 / 0.848 / 0.849** |
| 启动转场帧 工作 avg | 32–45ms | 18–60ms |
| 启动转场 flip | 7–9ms（memcpy 3 / present 4–6） | 6–13ms（memcpy 1–3 / present 4–9） |
| 返回转场帧 工作 avg | 7ms | 9ms |
| `font_init`（应用侧） | 13–25ms | — |

改前 85% 亮度下 `flip` 是 92–193ms —— 现在它不随亮度变化了，这是这轮最直接的
证明：亮度已经不在客户端、也不在 flip 里。

> 踩坑提醒：`rootfs/bin/` 里有一份**预置的旧 launcher**。回归镜像如果不把
> `launcher` 放进 `build_kernel(..., apps)` 的应用列表，跑的就是那份旧二进制
> —— 会得到「18 个应用里 4 个 SKIP、folder 布局行消失」这类完全误导的结果。
> 这一轮就误跑过两次。

顺带解决的遗留：占位页（已烘）→ 应用首帧（未烘）之间 15% 的亮度跳变消失
（所有客户端走同一通道）；打断返回转场不再需要「源是否已烘」判断；光标不再
手工对齐亮度；白闪终点恒 255。

### 8.8 已做：翻页从 ~9fps 到 ~24fps（小组件整块贴图，2026-12-06）

亮度这条线做完后翻页仍慢，`[perf] 转场帧` 新增 `kind=3`（`PAGE_ANIM ||
PAGE_DRAG`）覆盖翻页后实测（85% 亮度）：

```
kind=3 n=3 工作avg=160ms  render=153ms  flip=6ms（memcpy=1ms present=4ms）
分项  bg=1ms status=0ms page=144ms dock=1ms
```

`flip` 已经掉到 6ms，`render` 吃掉 153ms，其中 `page=144ms`。逐层细分：

1. `icon=7ms/个 × 12 = 84ms`：`ICON_CACHE_READY` 未命中，回退到矢量
   `draw_app_icon` 用 `draw_line` 现画。**修法**：尺寸匹配且非 `TILE_MODE` /
   `FOLDER_TILE_ACTIVE` 时未命中就地 `build_icon_cache_entry` 懒建。
   → `icon=0ms/个`，`page` 143 → 108ms。
2. `widget=19~35ms/个`：小组件每帧重绘。按种类实测 时钟 36~51ms、相册
   38~52ms、天气 13~19ms、日历 7~16ms、电池 0~13ms —— 玻璃缓存在动画期
   根本没命中，因为它的键含 `x`，而翻页时整页按偏移平移，`x` 每帧都变。
   **修法**：(a) 键改用「静止位置」（减 `PAGE_DRAW_SHIFT`），壁纸整屏固定、
      平移不改变采样结果，静止键在动画期同样成立；
   (b) 在此基础上再做**整块快照**：动画期首次绘制后把画进 `BACK_BUF` 的
      小组件整块拷进贴图槽，之后每帧只 memcpy。键含秒级时间戳，时钟秒针
      最多每秒重建一次；贴图槽独立于玻璃缓存槽（否则翻页结束那一帧玻璃
      全 Miss，多出 150ms 收尾卡顿）。

实测（同一探针，85% 亮度，真实 launcher）：

| 项 | 改前 | 改后 |
| --- | --- | --- |
| 翻页帧 工作 avg | 124–192ms | **44ms**（首趟 77–101ms） |
| 翻页帧 周期 avg | 109–118ms（≈9fps） | **42ms（≈24fps）** |
| 其中 render | 116–183ms | **36–44ms** |
| page 分项 | 148ms | **6ms** |
| widget | 19–35ms/个 | **0ms/个**（blit） |
| flip | 6–7ms | 6–8ms |

首趟仍偏慢，是贴图槽填充 + 秒针重建那一帧的一次性成本，不进稳态。

### 8.9 其它遗留

- **翻页帧的剩余 44ms**：`page` 只占 6ms，其余是整屏壁纸重画（518400 px
  的 memcpy ≈ 25ms）、状态栏、Dock。下一步要更快就得按 `PAGE_OFFSET` 只
  重画可见条带，而不是整屏铺壁纸。
- 桌面整屏重绘、占位页呼吸、按压帧现在都走合成器烘焙，但**降采样只在
  大矩形生效**，小矩形逐像素查表依然存在；这几条路径需要重新打点确认。
- 亮度是纯数值乘法，真机 DSI 有面板 gamma、ramfb / virtio-gpu 没有；
  将来接真屏时这一层可以下沉到 gamma 表，合成器只做直通。
- vfork 期间 launcher 是**冻结**的（这是 vfork 的定义）：占位页在应用 exec 的
  20–48ms 里不呼吸。要恢复动画得把「启动窗口」从 launcher 主循环里拆出去
  （独立 surface / 让子进程自己先画占位页），成本远大于收益，先记录。
- execve 路径的串口诊断（`[diag] 加载/data ptr/pt boxa`、`[execve-diag]`、
  `[vfs-dbg] resolve 失败`）已全部收进 `ELF_DIAG` / `VFS_PKG_DIAG` 常量，
  默认关闭：每次 exec 约 250 字符，TCG 下 baud 反压正好落在 vfork 父进程
  阻塞等待的窗口里。实测省 3–8ms（ELF 加载 14–27ms 是大头）。
