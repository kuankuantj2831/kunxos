#!/usr/bin/env python3
"""阶段1 迁移（第二类）：把「逐个 shared/*.rs 文本包含」的应用改为 kunxui 模块引用。

适用于 launcher / settings / store / oobe / terminal / calculator 这类不使用
app_kit 整体、而是逐文件 `#[path]` 引入共享模块的应用。

关键约束：ttf_text.rs 内含 `kunxrt::allocator!()`（注册 #[global_allocator]），
同一程序里出现两份就会编译失败。所以只要应用依赖 kunxui，就必须移除自己的
ttf_text 副本 —— 这是本脚本的强制项，也是必须先做这一步的原因。

用法：python tools/migrate_shared_mods.py [--apply]
"""
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
APPS = ROOT / "apps"

# (共享源文件, 应用里的模块名, 替换成的 use 语句)
MAPPINGS = [
    ("ttf_text.rs", "ttf_text", "use kunxui::ttf_text;"),
    ("pixel_buffer.rs", "pixel_buffer", "use kunxui::pixel_buffer;"),
    ("display.rs", "display", "use kunxui::display;"),
    ("motion.rs", "motion", "use kunxui::motion;"),
]

# nav / error_ui 在各应用里别名不同，单独处理
ALIASED = [
    ("nav.rs", "sys_nav"),
    ("error_ui.rs", "err_ui"),
]

DEP_LINE = 'kunxui = { path = "../../shared/ui" }\n'


def block_re(src_name: str, mod_name: str):
    return re.compile(
        r'#\[path\s*=\s*"\.\./\.\./\.\./shared/' + re.escape(src_name) + r'"\]\s*\n'
        r'mod ' + re.escape(mod_name) + r';\s*\n'
    )


def migrate(path: Path, apply: bool) -> bool:
    text = path.read_text(encoding="utf-8")
    new = text
    for src, mod, use_line in MAPPINGS:
        new = block_re(src, mod).sub(use_line + "\n", new)
    for src, mod in ALIASED:
        new = block_re(src, mod).sub(f"use kunxui::{Path(src).stem} as {mod};\n", new)
    if new == text:
        return False
    if apply:
        path.write_text(new, encoding="utf-8")
    return True


def add_dep(cargo: Path, apply: bool) -> bool:
    text = cargo.read_text(encoding="utf-8")
    if "kunxui" in text or "[dependencies]" not in text:
        return False
    if apply:
        cargo.write_text(
            text.replace("[dependencies]\n", "[dependencies]\n" + DEP_LINE, 1),
            encoding="utf-8",
        )
    return True


def main():
    apply = "--apply" in sys.argv
    changed = []
    for main_rs in sorted(APPS.glob("*/src/main.rs")):
        if migrate(main_rs, apply):
            add_dep(main_rs.parent.parent / "Cargo.toml", apply)
            changed.append(main_rs.parent.parent.name)
    verb = "已迁移" if apply else "待迁移"
    print(f"{verb} {len(changed)} 个应用：{', '.join(changed) if changed else '无'}")
    if not apply and changed:
        print("这是预演，加 --apply 才会写入。")


if __name__ == "__main__":
    main()
