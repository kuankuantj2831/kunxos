#!/usr/bin/env python3
"""技术债闸门：阻止共享代码退回「每个应用各复制一份」的状态。

背景：改造前 19 个应用都用
    #[path = "../../../shared/app_kit.rs"]
    mod kit;
把自己和 4200 行 GUI 层文本包含在一起，同一份代码被编译 19 次。后果是
改一处要全量重编、无法单测、副本之间逐渐分叉（例如 cursor overlay 存在
两套并存实现）。现在统一走 `kunxui` crate，本脚本负责看住这条边界。

检查项：
  ERROR  应用源码重新以 #[path] 引入已被 crate 化的共享模块
  WARN   同一个函数名在多个应用的源码里重复定义（复制粘贴的迹象）

用法：python tools/debt_guard.py    （有 ERROR 时退出码 1）
"""
import re
import sys
from collections import defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
APPS = ROOT / "apps"

# 已由 kunxui 提供，禁止应用再自带副本
MUST_USE_CRATE = {
    "app_kit.rs", "ttf_text.rs", "nav.rs", "error_ui.rs",
    "display.rs", "pixel_buffer.rs", "motion.rs", "lifecycle.rs",
    # 2026-12-04 已删除：与 kunxui 内部 cursor_overlay_* 是逐行等价的两套实现
    "cursor_overlay.rs",
}

PATH_ATTR = re.compile(r'#\[path\s*=\s*"([^"]*shared/([^"/]+))"\]')
FN_DEF = re.compile(r"^(?:pub )?fn ([a-z_][a-z0-9_]*)", re.MULTILINE)

# 函数体「只有一句调用自己」的壳子：恒为无限递归。
#
# 真实事故（commit 5b37a50 合并光标双实现时）：把
#     fn cursor_overlay_redraw() { cursor_overlay::overlay_redraw(..); }
# 机械替换成
#     fn cursor_overlay_redraw() { cursor_overlay_redraw(); }
# 调用点全部解析到本地壳子 → 尾调用被 LLVM 优化成 `j .`，store 启动即死循环
# （系统其余部分仍在跑，表面看像整机卡死）。编译器不报错，只能静态闸门守。
SELF_CALL = re.compile(
    r"^[ \t]*(?:pub(?:\([^)]*\))?\s+)?fn\s+([a-z_][a-z0-9_]*)\s*\(([^)]*)\)[^{;]*\{\s*"
    r"(?://[^\n]*\n\s*)*"
    r"(?:let\s+[^=;=]+=\s*)?\1\s*\([^;]*\)\s*;\s*\}",
    re.MULTILINE,
)

# 这些函数名重复出现是合理的（不同应用各自的业务逻辑），不纳入告警
FN_ALLOWLIST = {
    "main", "k_main", "render", "layout", "handle_event", "on_event",
    "draw", "draw_ui", "update", "init", "setup", "run",
}


def gui_apps():
    """只统计依赖 kunxui 的应用：测试/探针小工具自带 print 不算债。"""
    names = set()
    for cargo in APPS.glob("*/Cargo.toml"):
        if "kunxui" in cargo.read_text(encoding="utf-8", errors="replace"):
            names.add(cargo.parent.name)
    return names


def scan():
    violations = []
    fn_locations = defaultdict(list)
    self_calls = []
    allowed_apps = gui_apps()

    sources = sorted(APPS.glob("*/src/**/*.rs")) + sorted((ROOT / "shared").glob("*.rs"))
    for src in sources:
        text = src.read_text(encoding="utf-8", errors="replace")
        rel = src.relative_to(ROOT).as_posix()
        is_app = rel.startswith("apps/")

        if is_app:
            for full, name in PATH_ATTR.findall(text):
                if name in MUST_USE_CRATE:
                    violations.append((rel, name, full))

        # 方法体里 `fn f(&mut self, ..) { f(..) }` 调的是自由函数 f，不是自己；
        # 只有不带 self 的壳子才是真自递归。
        for name, params in SELF_CALL.findall(text):
            if "self" in params:
                continue
            self_calls.append((rel, name))

        app = rel.split("/")[1]
        if is_app and "/shared/" not in rel and app in allowed_apps:
            for fn in FN_DEF.findall(text):
                if fn not in FN_ALLOWLIST:
                    fn_locations[fn].append(rel)

    duplicated = {
        fn: files for fn, files in fn_locations.items()
        if len({f.split("/")[1] for f in files}) >= 3
    }
    return violations, duplicated, self_calls


def main():
    violations, duplicated, self_calls = scan()

    print("=" * 68)
    print("KunxOS 技术债闸门")
    print("=" * 68)

    if violations:
        print(f"\n[ERROR] {len(violations)} 处应用重新引入了已 crate 化的共享模块：")
        for rel, name, full in violations:
            print(f"  {rel}: shared/{name}")
        print("\n  改为 `use kunxui::{模块};`（或在 Cargo.toml 加 kunxui 依赖）。")

    if self_calls:
        print(f"\n[ERROR] {len(self_calls)} 处函数体只有一句「调用自己」（无限递归）：")
        for rel, name in self_calls:
            print(f"  {rel}: fn {name}()")
        print("\n  迁移共享实现时，wrapper 体内也要指向 kunxui 的实现；"
              "可直接删掉 wrapper，改 `use kunxui::{name};`。")

    if duplicated:
        print(f"\n[WARN] {len(duplicated)} 个函数在 3 个以上应用中被重复定义：")
        for fn, files in sorted(duplicated.items(), key=lambda kv: -len(kv[1]))[:12]:
            print(f"  fn {fn:<26} {len(files)} 处")
        print("\n  若属通用绘制/几何/输入逻辑，应下沉到 shared/ 并由 kunxui 导出。")

    if not violations and not duplicated and not self_calls:
        print("\n通过：共享层边界完好，未发现跨应用重复实现。")

    print()
    return 1 if (violations or self_calls) else 0


if __name__ == "__main__":
    sys.exit(main())
