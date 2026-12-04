#!/usr/bin/env python3
"""阶段1 迁移脚本：把应用对 shared/app_kit.rs 的 #[path] 文本包含改为 kunxui crate 依赖。

做三件事（幂等）：
  1. 删除 `#[path = "../../../shared/app_kit.rs"]` + `mod kit;` 两行
  2. kit:: 调用改写 kunxui::
  3. 在原地插入 `pub use kunxui as kit;`，使共享文件里的 `crate::kit::*` 继续可用

用法：python tools/migrate_to_kunxui.py [--apply]
"""
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
APPS = ROOT / "apps"

PATH_BLOCK = re.compile(
    r'#\[path\s*=\s*"\.\./\.\./\.\./shared/app_kit\.rs"\]\s*\nmod kit;\s*\n'
)

REPLACEMENT = (
    "// 共享 GUI 层：kunxui 库 crate（原为 #[path] 文本包含，每个应用各编一遍）\n"
    "pub use kunxui as kit;\n"
)

DEP_LINE = 'kunxui = { path = "../../shared/ui" }\n'


def migrate_source(path: Path, apply: bool):
    text = path.read_text(encoding="utf-8")
    if not PATH_BLOCK.search(text):
        return None
    new = PATH_BLOCK.sub(REPLACEMENT, text, count=1)
    new = new.replace("use kit::*;", "use kunxui::*;")
    new = new.replace("use kit::{", "use kunxui::{")
    # 其余 kit:: 调用改走 crate 别名之外的直接路径
    new = re.sub(r"(?<![\w:])kit::", "kunxui::", new)
    if apply:
        path.write_text(new, encoding="utf-8")
    return new != text


def add_dep(cargo: Path, apply: bool):
    text = cargo.read_text(encoding="utf-8")
    if "kunxui" in text:
        return False
    if "[dependencies]" not in text:
        return False
    new = text.replace("[dependencies]\n", "[dependencies]\n" + DEP_LINE, 1)
    if apply:
        cargo.write_text(new, encoding="utf-8")
    return True


def main():
    apply = "--apply" in sys.argv
    changed = []
    for main_rs in sorted(APPS.glob("*/src/main.rs")):
        if migrate_source(main_rs, apply):
            changed.append(main_rs.parent.parent.name)
            add_dep(main_rs.parent.parent / "Cargo.toml", apply)
    verb = "已迁移" if apply else "待迁移"
    print(f"{verb} {len(changed)} 个应用：")
    for name in changed:
        print(f"  - {name}")
    if not apply:
        print("\n这是预演，加 --apply 才会写入。")


if __name__ == "__main__":
    main()
