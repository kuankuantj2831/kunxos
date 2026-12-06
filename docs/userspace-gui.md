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
  合并时 store 的转发壳子被替换成了自递归（见下一节），已于 2026-12-05 修正。

## 迁移时踩过的坑：wrapper 变成「调用自己」

`5b37a50` 合并光标双实现时，store 里原本是「转发壳子」：

```rust
fn cursor_overlay_redraw() {
    cursor_overlay::overlay_redraw(/* FB_PTR, display_w(), CUR_X, CUR_Y */);
    fb_present_rects(&[cursor_overlay::under_rect(CUR_X, CUR_Y)]);
}
```

机械替换后壳子内部也变成了同名的 kunxui 函数：

```rust
fn cursor_overlay_redraw() { cursor_overlay_redraw(); }   // 无限递归
fn cursor_overlay_move()   { let rects = cursor_overlay_move(); }
```

本地定义遮蔽了 `use kunxui::*` 的导入，所有调用点都解析到这个壳子上去；
LLVM 把尾递归优化成 `j .`（一条跳回自身的指令），于是 **store 一启动就死在
第一次 `cursor_overlay_redraw()`**：日志停在 `[store] 回退本地软件目录`，
之后整机再无输出。它不是内核死锁——QEMU 寄存器采样显示系统仍在跑（定时器
中断、launcher 继续调度），只是 launcher 停在应用启动占位页等首帧，看起来
像整机卡死。定位方式：monitor `info registers` 反复采样 PC，拿到用户态 PC
后对二进制做带行表反汇编（`CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`），
`j .` 直接被标注为壳子的函数行。

修法：删掉壳子，改 `use kunxui::{cursor_overlay_move, cursor_overlay_redraw};`
——和 settings / calculator 一致。`debt_guard.py` 新增 `SELF_CALL` 检查：
函数体只有一句调用自己（且不带 `self`，排除 trait 方法调自由函数的正常写法）
即构建失败，防止这类静默死循环再出现。

## 显存所有权：谁在「前台」谁才能 flip

**症状**：点开快启动的应用时，偶发先看到应用首帧、约 0.7s 后整屏被紫色
占位页盖住（store 只需 28ms 就有首帧，所以这个窗口更容易被撞上）。

**根因不在合成器，而在 launcher 的 `flip()` 少了一层所有权守卫**。时间戳
证据（连拍 + 串口打点）：

```
[place] t=14394 fill_done
[flip]  t=14395 back=8207512        # 0x7D3C98 = 占位页底色
[place] t=14493 flipped
[sflip] t=15000 back=16119802       # 0xF5F7FA = store 首帧，已写画布
[store] 就绪 t=15101
[flip]  t=15934 back=8207512        # ★ 门闸放行返回后又一次整屏 flip
```

`render_frame()` 在纯前台态已经早退，但启动完成的那一帧里
`boot_fade_active()` 仍会置 `NEEDS_REDRAW`，主循环因此走「`render_frame()`
（空转）+ `flip()`」，而 `flip()` 把**停在占位页**的 BACK_BUF 整屏拷进 canvas。

修法（`apps/launcher/src/main.rs`）：

```rust
/// 应用进前台后 /dev/fb0 归应用独占：launcher 只允许在「非前台」或
/// 「恢复转场中」（应用仍 SIGSTOP，由 launcher 画放大动画帧）时写显存。
fn launcher_owns_fb() -> bool {
    !app_life::app_active() || app_life::in_resuming()
}
```

`flip()` / `draw_cursor_overlay()` / `move_cursor_fb()` 三处都加这层守卫。

**合成器侧的加固**（`kunxcore/src/compositor.rs`）：`fb_present` 原来在
`BUSY_TID`（像素搬运阶段，开中断）期间收到其他 tid 的呈现请求就直接
`return false` —— 被拒的那一帧脏矩形**丢了**，屏幕上留下一个永不重绘的
空洞。现在被拒时把脏矩形并回 `app_dirty` 并置 `DEFERRED_PRESENT`，由当前
owner 在搬运结束后补做一次呈现（`[present] 补呈现完成`）。

验证：`build/diag_cursor.py` 连跑 3 次，六个连拍点 (100,400) 恒为
`0xf5f7fa`；18 应用全量回归 + 截图 PASS。

## 亮度：唯一施加点在合成器

（早期版本曾把亮度烘焙进各客户端的内容里，见 `docs/perf-baseline.md` 8.5/8.6
的排查记录。那段已全部删除，**任何客户端代码都不该再出现亮度乘法**。）

规则只有一句：**`canvas` 存原始像素，`back` / `front` 存已烘焙亮度域。**

- `canvas` 是 `/dev/fb0` mmap 的目标，所有应用（含 launcher）都直接画在这里；
  它永远是原始像素，不带亮度。
- 亮度只在 `canvas → back` 的拷贝里施加**一次**（`kunxcore/src/compositor.rs`
  的 `copy_rect_pixels`，`level >= 100` 走整行 memcpy，否则查 256 项 LUT；
  大矩形按**容差游程**复用查表结果——与锚点逐通道差 ≤ 2 才复用，遇到笔画/边缘
  立刻重算。任何"整组覆盖成组首颜色"的近似都会把 1~2px 笔画抹掉，禁止回退）。
- `back → front` 是纯搬运（`copy_rect_raw`）。`front` 已含亮度，再查一次表就
  是 ×level²。

控制接口：`ioctl(FB_FD, FBIO_SET_BRIGHTNESS = 0x4606, &u32)`，值 0..=100；
`FBIO_GET_BRIGHTNESS = 0x4607` 从返回值读。launcher 的 `sync_brightness()`
把「用户偏好 × 开机渐亮 α」合成一个数，变一次发一次 —— 渐亮因此是**一串亮度
级**，不是逐帧重绘。

这样做的三个理由：

1. 客户端不需要知道自己是不是「已烘焙」。原先那套 `BACK_LVL` /
   `DESK_BAKED_LVL` / `bake_level_for` 的标记必须跟着内容走而不能跟着
   `MOTION.phase` 走，判错一次整个桌面就永久暗 15%；
2. 应用前台期间的画面也受亮度调节（客户端 flip 只是 memcpy），占位页到应用
   首帧之间不再有 15% 的亮度跳变；
3. 真机 DSI 有面板 gamma 时，这一层可以整体下沉到 gamma 表，合成器改直通。

**改亮度必须走代际**：`set_brightness` 只 `BAKE_GEN += 1` + `invalidate_all()`
是不够的 —— IRQ 侧 `composite()` 会抢先消费整屏脏区，应用 present 时脏区已空，
屏幕上只有一小块变暗。`fb_present_once` 用 `rebuild_all = BACK_GEN != BAKE_GEN`
强制整屏 canvas→back，`present()` 在代际不一致时把全屏当唯一脏区送扫描输出。
两个地方都要改，少一个就是「亮度调了但没反应」。

### 谁发这个 ioctl：launcher 与设置

只有一个施加点，但发信号的进程有两个，两者都必须走同一个 ioctl：

- `launcher::sync_brightness()`：把「用户偏好（`/data/oobe/brightness`）×
  开机渐亮 α」合成一个级，变一次发一次。级没变时是一次整数比较。
- `settings`：改亮度滑块要**当场可见**，所以 `cfg.rs` 的 `apply` 除写盘外直接
  `ioctl(FB_FD, FBIO_SET_BRIGHTNESS, v)`；进应用时也按当前偏好推一次。

**设置自己的 flip 不许再乘亮度。** 早期版本把亮度合进设置的 `FLIP_LUT`
（`v * level / 100`）来省查询，合成器改革后这就成了 ×level²：85% 偏好下
设置内画面只有 72% 亮度、比桌面暗一截，且拖动滑块看不出跨级。删掉后
`FLIP_LUT` 只剩反色/高对比度，两个都关时退回 identity → flip 走整屏 memcpy，
顺带把设置打开与页面转场的最大单项开销（逐像素查表）也去掉了。

**应用退出后要重对齐。** 应用可能在前台改过亮度（设置就是），此时合成器
当前级与 launcher 记的 `BRIGHTNESS` 不一致；而 `sync_brightness()` 只在
「级变了」时才发，`BRIGHTNESS_SENT` 还停在旧值上，桌面会一直用应用留下的
亮度。`handle_app_exit` 里调 `reload_brightness()`（重读文件 + 把
`BRIGHTNESS_SENT` 置 `u32::MAX` + 再 sync）解决。

**亮度下限 25%，三处必须同一个数。** launcher 读偏好时 clamp 到
`BRIGHTNESS_MIN`（防止文件被写坏成 0 → 开机黑屏、无法操作恢复），设置与控制
中心的滑块也按同一个下限夹。下限不一致就会出现「设置里拖到 10%，退出瞬间
跳回 25%」—— 施加点和写入端必须共用一条规则。

顺带一条配置坑：`settings_init()` 的 display 段原来硬 seed `brightness=85`，
会让「打开一次设置」把桌面从 100 悄悄改成 85（launcher 默认 100，OOBE 也写
这个文件）。现在先读 `/data/oobe/brightness`，读不到才用 85。

### 文字基线：应用侧只有一种落位写法

`y` 一律是**行顶**（`text_top(px, cy)` 的返回值），字形要自己换算到基线：

```rust
let gy = font_render::glyph_draw_top(y, g.ymin, g.height, px);        // 常规
let gy = font_render::glyph_draw_top_bold(y, g.ymin, g.height, px);   // 标题
// 手写等价式：gy = y + ascent - ymin - height + 1
```

**不要**直接 `y + row` 画位图：那是「按位图顶对齐」，高度不同的字（CJK 16px、
拉丁 10~12px、带下伸部的标点）会各自贴行顶，混排行内差 2~4px。`ymin` 是
**位图底边相对基线**的偏移、y 轴向上，所以式子里是 `− ymin` 而不是 `+ ymin`
（browser 曾在自己的基线公式里写反，中文比拉丁高 4px）。

原因：不同字号/字体的 ascent 不同，但**基线**必须相同。同一行的 16px 标题
与 14px 数值，各自的 `text_top` 会让基线重合（75+15 = 76+14 = 90），所以按
基线落位后左右两列天然对齐。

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

## 毛玻璃为什么「看不见」：不是没实现，是没有可模糊的内容

现象：桌面上完全看不出磨砂/玻璃质感，容易判断成「玻璃没写」或「玻璃没生效」。
实测代码路径是通的——`launcher` 最常画的三处都在调 `glass_rect[_style]`：

| 位置 | 调用 | 覆盖内容 |
| --- | --- | --- |
| 顶部状态栏带 | `draw_glass_status_band` → `draw_glass(0,0,W,STATUS_H,0)` | **只有壁纸** |
| 底部 dock 带 | `draw_glass_dock_band` → `draw_glass(...)` | 壁纸 + 图标 |
| 控制中心 / 通知横幅 / 编辑卡 | `draw_glass` / `draw_glass_style` | 图标、文字 |

玻璃的模糊输入是 `GlassTarget::backdrop`，launcher 的实现直接读
`BACK_BUF[y*W+x]`，也就是**面板下已经画好的像素**。于是：

1. **平滑渐变没有可糊的东西**。壁纸是 `starlight::paint` 生成的三色渐变
   （浅色主题 `0xF2F5FF → 0xCCD6F2 → 0x9EA8EB`），相邻像素差值只有 1–2。
   4×4 降采样再双线性放大之后，结果和原图逐位接近，模糊在数学上等于没做。
2. **浅色玻璃的着色和壁纸几乎同色**。壁纸中段 `(222,229,248)`；旧
   `STYLE_LIGHT` 用 `tint=0xF6F7FF @ alpha=156`，叠出来 `(236,240,252)`，
   每通道只差 4~14（约 5%），而且是「更白」方向——在浅底上几乎不可见，
   只剩一条 1px 描边。
3. **真正能看见模糊的场景**：面板压在**高频内容**上时，例如控制中心盖住
   图标、通知横幅盖住应用内容、编辑卡盖住壁纸上的图标。这时候背后被糊掉的
   才是「毛玻璃」。

已做修正：`STYLE_LIGHT` 改为冷灰蓝着色 `0xC4CEEA`（比壁纸中段暗
约 8%）并把高光 `spec 38→52`、光泽 `sheen 12→22`、描边 `border_a 180→208`，
让面板即使压在同一张平滑渐变上也有厚度。**这条只改常量，没有逐像素开销**；
回退只需恢复那 6 个数字。

想在桌面上也看到「模糊」，唯一有效的办法是让壁纸具备高频细节（真实位图壁纸、
更密的星点或颗粒纹理）。仅靠调玻璃参数做不到——没有内容可糊。

> 顺带纠正一处文档错误：`docs/perf-baseline.md` 曾把「壁纸渐变缓存」列为
> 未做项。`launcher` 其实早已有 `BG_BUF` + `BG_KEY` 缓存（调色板不变时直接
> 整块 memcpy），该优化只对 `settings` / `oobe` / 直接调 `draw_gradient_bg`
> 的应用才是未做的。
