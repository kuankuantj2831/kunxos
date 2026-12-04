#!/usr/bin/env python3
"""阶段2 迁移：把 cursor_overlay 的重复实现合并到 kunxui。

背景：系统里存在两套光标 overlay 实现——
  A. `shared/cursor_overlay.rs`（store / settings / calculator 以 #[path] 引入）
  B. `kunxui` 内部的 `cursor_overlay_redraw/move`（其余 19 个应用在用）
两者逻辑逐行等价（都校验 host_cursor、都 restore→save→draw），唯一差别是
B 内部多做一次小脏矩形呈现。三个应用传入的 FB_PTR/FB_W/CUR_X 本来就是
kunxui 的静态量，所以调用 A 等价于调用 B。

本脚本把 A 的调用点改写为 B，并删除 A 的 #[path] 引入，使系统只剩一套实现。

用法：python tools/unify_cursor_overlay.py [--apply]
"""
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
APPS = ROOT / "apps"

INCLUDE = re.compile(
    r'#\[path\s*=\s*"\.\./\.\./\.\./shared/cursor_overlay\.rs"\]\s*\nmod cursor_overlay;\s*\n'
)


def find_stmt_end(text: str, start: int) -> int:
    """从 start 起找到该语句的右括号位置（返回包含 ';' 的下标）。"""
    depth = 0
    i = start
    while i < len(text):
        c = text[i]
        if c == "(":
            depth += 1
        elif c == ")":
            depth -= 1
            if depth == 0:
                j = i + 1
                while j < len(text) and text[j] in " ;\n":
                    if text[j] == ";":
                        return j
                    j += 1
                return i
        i += 1
    return -1


def skip_blank_and_comments(text: str, pos: int) -> int:
    """跳过整行的空行与 // 注释（含缩进），返回下一条代码行的起始下标。"""
    while pos < len(text):
        nl = text.find("\n", pos)
        line = text[pos:] if nl < 0 else text[pos:nl]
        s = line.strip()
        if s == "" or s.startswith("//"):
            if nl < 0:
                return len(text)
            pos = nl + 1
            continue
        break
    return pos


def replace_stmt(text: str, marker: str, replacement: str):
    """把含 marker 的整条语句替换为 replacement，并删掉紧随其后的补呈现语句。"""
    idx = text.find(marker)
    if idx < 0:
        return text, False
    # 回退到行首，保证缩进一起替换
    line_start = text.rfind("\n", 0, idx) + 1
    indent = text[line_start:idx]
    open_paren = text.find("(", idx)
    end = find_stmt_end(text, open_paren)
    if end < 0:
        return text, False
    head_end = line_start + len(indent) + len(replacement)
    new = text[:line_start] + indent + replacement + text[end + 1 :]

    # 删掉紧随其后的 “补呈现” 语句：kunxui 版内部已提交同一小块矩形。
    tail_start = skip_blank_and_comments(new, head_end + 1)
    tail = new[tail_start:].lstrip()
    if tail.startswith("fb_present_rects("):
        t_open = new.find("(", new.find("fb_present_rects", tail_start))
        t_end = find_stmt_end(new, t_open)
        if t_end > 0:
            new = new[:head_end] + "\n" + new[t_end + 1 :].lstrip("\n")
    return new, True


def migrate(path: Path, apply: bool) -> bool:
    text = path.read_text(encoding="utf-8")
    if "cursor_overlay::" not in text:
        return False
    new = text
    for marker, repl in (
        ("cursor_overlay::overlay_redraw(", "cursor_overlay_redraw();"),
        ("cursor_overlay::overlay_move_rects(", "cursor_overlay_move();"),
    ):
        while True:
            new2, ok = replace_stmt(new, marker, repl)
            if not ok:
                break
            new = new2
    # 其余零散调用（under_rect 等）已被上面的补呈现清理覆盖
    new = INCLUDE.sub(
        "// 光标 overlay 统一走 kunxui 的单一实现（原 shared/cursor_overlay.rs 副本已删除）\n",
        new,
    )
    if new == text:
        return False
    if apply:
        path.write_text(new, encoding="utf-8")
    return True


def main():
    apply = "--apply" in sys.argv
    changed = []
    for main_rs in sorted(APPS.glob("*/src/main.rs")):
        if migrate(main_rs, apply):
            changed.append(main_rs.parent.parent.name)
    verb = "已改写" if apply else "待改写"
    print(f"{verb} {len(changed)} 个应用：{', '.join(changed) if changed else '无'}")
    if not apply and changed:
        print("这是预演，加 --apply 才会写入。")


if __name__ == "__main__":
    main()
