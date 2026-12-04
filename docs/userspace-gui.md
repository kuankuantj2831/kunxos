# 用户态 GUI 层边界（kunxui）

本文记录 2026-12-04 对用户态 GUI 层做的结构性改造，以及仍然存在的欠债。
后续改动请遵守这里的边界约定，`tools/debt_guard.py` 会在 CI 上检查。

## 改造前的问题

`shared/app_kit.rs`（1663 行）连同子模块 `ttf_text` / `nav` / `lifecycle` /
`display` / `pixel_buffer` / `error_ui` / `glass` / `cursor_sprite`，共约 4200 行，
被 19 个应用用同一种方式引入：

```rust
#[path = "../../../shared/app_kit.rs"]
mod kit;
```

这等于同一份 GUI 层在 19 个 crate 里**各自编译一遍**：

- 无法作为独立单元编译或测试；
- 改一个共享文件要重编所有应用（Makefile 里为此专门写了
  `SHARED_SRC := $(shell find shared -type f)` 的全局依赖）；
- 副本之间会缓慢分叉——`cursor_overlay` 最终确实演变成了两套并存实现
  （`shared/cursor_overlay.rs` 与 `app_kit.rs` 内部的 `cursor_overlay_*`）。

## 改造后的结构

```
shared/ui/            # crate: kunxui（唯一编译入口）
  Cargo.toml
  src/lib.rs          # #[path = "../../app_kit.rs"] mod app_kit;  pub use app_kit::*;
                      # #[path = "../../motion.rs"] pub mod motion;
shared/*.rs           # 源文件留在原位，内容未改，由 #[path] 引入
apps/<app>/Cargo.toml # 依赖 kunxui
```

源文件不搬迁，是为了让这次改造**零功能改动**——只改变编译单位。
应用的接入方式变成两行：

```rust
use kunxui::*;              // 或按需 use kunxui::{print, now_us, ...};
pub use kunxui as kit;      // 兼容 shared/ 内 `crate::kit::*` 的旧写法
```

逐文件引入共享模块的应用（launcher / settings / store / oobe / terminal /
calculator）改为模块别名，避免各自再编一份：

```rust
use kunxui::ttf_text;
use kunxui::display;
use kunxui::nav as sys_nav;
use kunxui::error_ui as err_ui;
```

### 一条硬约束

`shared/ttf_text.rs` 内含 `kunxrt::allocator!()`，会注册 `#[global_allocator]`。
**同一程序里出现两份 `ttf_text` 就编译不过**。所以应用一旦依赖 `kunxui`，
就必须删掉自己的 `#[path] mod ttf_text;`——这也是当初必须先做这一步的原因。

## 当前状态

- 27 个应用已迁移到 `kunxui`，全部 `cargo check --release --target riscv64gc-unknown-none-elf` 通过。
- `tools/debt_guard.py` 纳入 CI：任何应用重新以 `#[path]` 引入上述模块即失败。
- **`cursor_overlay` 双实现已合并**（2026-12-04）：`shared/cursor_overlay.rs`
  已删除，store / settings / calculator 改用 kunxui 的 `cursor_overlay_redraw()`
  / `cursor_overlay_move()`。两者逻辑本就逐行等价（都校验 `host_cursor`、
  都 restore→save→draw），且这些应用传入的 `FB_PTR/FB_W/CUR_X` 本来就是
  kunxui 的静态量，所以是纯等价替换。`debt_guard` 已把该文件名加入禁止列表。

## 仍然存在的欠债（下一步）

按收益排序。前两项需要 QEMU 实跑验证后再动：

1. **`refresh_geometry` / `display_w` / `display_h` 每应用一份本地副本**
   （各 6 处）：各自更新本应用的 `VIEW_W/VIEW_H`，与 kunxui 版本不同名不同义，
   删除前必须先把布局代码改用 `kunxui` 的尺寸查询，逐应用实测尺寸变化。
2. **`read_file` / `write_file` 各 8–9 份**：属通用工具，可下沉到 `kunxui`，
   但各应用的缓冲上限与错误语义有差异，需逐个比对。
3. **没有窗口管理器**：23 个应用直接 `open("/dev/fb0")` 全屏直写，内核
   `compositor` 也写同一块缓冲。这是 `DEBUG_NOTES.md` 里「用户态缓冲区溢出
   覆盖栈上 LR → PC=0」那族崩溃的结构性原因，也是唯一需要 ABI 级改动的项。

