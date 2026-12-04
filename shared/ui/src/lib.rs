//! kunxui —— KunxOS 用户态 GUI 公共层。
//!
//! 本 crate 是 `shared/app_kit.rs` 及其子模块（ttf_text / nav / lifecycle /
//! display / pixel_buffer / error_ui / glass / cursor_sprite）的**唯一编译入口**。
//!
//! 改造前这些文件被 19 个应用以 `#[path = "../../../shared/app_kit.rs"] mod kit;`
//! 文本包含，等于同一份 4200 行 GUI 代码在 19 个 crate 里重复编译：无法单测、
//! 无法单独编译、改动任一共享文件要全量重编所有应用。
//!
//! 现在改为真正的库 crate：应用只需 `use kunxui::*;`。
//!
//! 源文件仍留在 `shared/` 原位（不搬迁、不改内容），由下面的 `#[path]` 引入，
//! 因此这次改造对现有代码零功能改动，只改变编译单位。

#![no_std]
// 整个 GUI 层按 no_std + 无堆设计，全局状态用 static mut 是有意取舍（单进程
// 单屏，无并发访问）。在此统一豁免，替代 19 个应用各自的 `#![allow(...)]`。
#![allow(static_mut_refs)]

#[path = "../../app_kit.rs"]
mod app_kit;

pub use app_kit::*;

// 以下模块不在 app_kit 树内，供直接使用共享模块的应用（launcher/terminal 等）
// 引用，避免继续以 `#[path]` 文本包含的方式各自编译一份。
#[path = "../../motion.rs"]
pub mod motion;
