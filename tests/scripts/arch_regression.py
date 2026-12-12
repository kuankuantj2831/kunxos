#!/usr/bin/env python3
"""架构层（kunxarch / sbi-plic 下沉 / L2 第一档）的回归判据。

三段提交的正确性靠「行为与改动前一致」来保证，而理想预期（例如
`run /bin/hello` 应当打印 HELLO-FROM-APP）在改动前就已经不成立，
不能当判据。因此这里改成**基线比对**：

  python tests/scripts/arch_regression.py --record    # 采一次基线
  python tests/scripts/arch_regression.py             # 与基线比对

判据分两条路径各自采样，因为它们验证的东西不同：

  内核/GUI 路径  项目自带 ramdisk，进桌面 → 能力自述、sstc 直编程、
                 帧缓冲、帧间隔、SMP、panic
  用户态路径     隔离镜像（含 hello/probe，不启动桌面）→ 加载、退出码、
                 syscall 自检

数值项按容差比（TCG 抖动真实存在），布尔与字符串项要求严格一致。
"""
import argparse
import json
import re
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from qemu_test import Guest, build_kernel, qemu_command  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
BASELINE = ROOT / "tests/arch-regression-baseline.json"

# 帧间隔与启动耗时按比例容差；整数退出码严格相等。
# boot_s 受主机负载影响最大（TCG + 同时跑别的编译），给 100% 余量；
# 它只用来抓「启动明显变慢/半途卡住」，精确值没有意义。
TOLERANCE = {"frame_avg_us": 0.20, "boot_s": 1.00}

DESKTOP_DEVICES = [
    "-device", "ramfb",
    "-netdev", "user,id=n0", "-device", "virtio-net-device,netdev=n0",
    "-device", "virtio-keyboard-device", "-device", "virtio-tablet-device",
    "-device", "virtio-rng-device",
    "-audiodev", "none,id=aud0", "-device", "virtio-sound-device,audiodev=aud0",
]


def _text(log):
    return bytes(log).decode("utf-8", "replace")


def _last(pattern, text, cast=str, default=None):
    found = re.findall(pattern, text, re.M)
    return cast(found[-1]) if found else default


def run_desktop(work, seconds=45):
    """项目 ramdisk：验证内核路径（能力自述 / 定时器 / 帧缓冲 / 帧率 / SMP）。"""
    log = Path(work) / "desktop-serial.log"
    # 用发布用的那一个 ramdisk（随内核 include_bytes），不重建镜像：
    # 这条路径要验证的正是「仓库里的东西烧进去能不能起」。
    subprocess_run(["cargo", "build", "--release", "--target",
                    "riscv64gc-unknown-none-elf",
                    "--manifest-path", str(ROOT / "kunxcore/Cargo.toml")])
    kernel = Path(work) / "kernel-gui.img"
    subprocess_run([_objcopy(), "-O", "binary",
                    str(ROOT / "kunxcore/target/riscv64gc-unknown-none-elf/release/rust-kernel"),
                    str(kernel)])

    # 单核启动：与 Makefile / 实际发布方式一致。多核（`-smp 4`）当前起不来
    # ——OpenSBI 会选 hart 2 当 boot hart，而内核启动流程假定 boot hart 为 0，
    # 于是所有 hart 都落 park、串口一行不出。该缺陷在本次重构**之前**就存在
    # （基线内核同样零输出），不属本回归判据；见 docs/arch-layer.md §7。
    cmd = qemu_command() + ["-kernel", str(kernel), "-append", "verbose",
                            "-serial", "stdio", "-display", "none", "-no-reboot"] + DESKTOP_DEVICES
    guest = Guest(cmd, log)
    started = time.monotonic()
    try:
        # 桌面镜像直接进桌面，不会出现 shell 提示符；以帧缓冲就绪作为「内核起完」。
        booted = guest.wait_for("[gpu] /dev/fb0 就绪", 180)
        boot_s = round(time.monotonic() - started, 1) if booted else None
        # 让它跑够帧统计窗口
        time.sleep(seconds)
    finally:
        guest.close()
    text = _text(guest.log)

    arch = re.search(r"\[arch\] (\S+) caps: (.+)$", text, re.M)
    return {
        "arch_machine": arch[1] if arch else None,
        "caps": sorted(arch[2].split()) if arch else None,
        "sstc_direct": "[timer] sstc stimecmp 直编程已启用" in text,
        "fb_ready": "[gpu] /dev/fb0 就绪" in text,
        "desktop_ready": ("[launcher] 桌面就绪" in text) or ("[oobe] 欢迎" in text),
        "boot_s": boot_s,
        "frame_avg_us": _last(r"\[perf\] 帧\(n=\d+ 间隔\(min=\d+,avg=(\d+)", text, int),
        "smp_harts": len(re.findall(r"\[smp\] hart_start \d+ → park r=0", text)),
        "panic_count": len(re.findall(r"PANIC:|\[crash\]", text)),
    }


def run_usermode(work):
    """隔离镜像：验证用户态加载与 syscall 自检（不启动桌面）。"""
    log = Path(work) / "usermode-serial.log"
    kernel = build_kernel(work / "iso", ("probe",))
    guest = Guest(qemu_command() + ["-kernel", kernel, "-append", "shell verbose",
                                    "-serial", "stdio", "-display", "none",
                                    "-no-reboot", "-device", "ramfb"], log)
    try:
        booted = guest.wait_for("kunxos$", 180)
        hello = guest.shell("run /bin/hello", 60) if booted else b""
        probe = guest.shell("run /bin/probe", 120) if booted else b""
    finally:
        guest.close()
    hello_t, probe_t = _text(hello), _text(probe)
    return {
        "booted": booted,
        "hello_exit": _last(r"\[run\] 进程号 \d+ 退出码=(-?\d+)", hello_t, int),
        "hello_output": "HELLO-FROM-APP" in hello_t,
        "probe_exit": _last(r"\[run\] 进程号 \d+ 退出码=(-?\d+)", probe_t, int),
        "probe_syscall_pass": "[syscall-test] 通过" in probe_t,
        "probe_fail": ("FAIL" in probe_t) or ("PANIC" in probe_t),
    }


def _objcopy():
    import shutil
    for name in ("llvm-objcopy", "rust-objcopy", "objcopy"):
        found = shutil.which(name)
        if found:
            return found
    # rustup 工具链自带的 llvm-objcopy（Windows 上通常不在 PATH）
    base = Path.home() / ".rustup/toolchains"
    hits = list(base.glob("*/lib/rustlib/*/bin/llvm-objcopy*"))
    if hits:
        return str(hits[0])
    raise RuntimeError("找不到 objcopy，无法生成内核镜像")


def subprocess_run(cmd):
    import subprocess
    subprocess.run(cmd, check=True, cwd=ROOT)


def compare(observed, baseline):
    """返回 (通过项, 失败项)。数值按容差，其余严格相等。"""
    ok, bad = [], []
    for key, want in baseline.items():
        got = observed.get(key)
        if got is None and want is None:
            ok.append(key)
            continue
        ratio = TOLERANCE.get(key)
        if ratio is not None and isinstance(want, (int, float)) and isinstance(got, (int, float)):
            if abs(got - want) <= abs(want) * ratio:
                ok.append(f"{key}={got}（基线 {want}，容差 ±{int(ratio * 100)}%）")
            else:
                bad.append(f"{key}={got}，基线 {want}，超容差 ±{int(ratio * 100)}%")
        elif got == want:
            ok.append(key)
        else:
            bad.append(f"{key}={got!r}，基线 {want!r}")
    return ok, bad


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--record", action="store_true", help="采集并写入基线")
    ap.add_argument("--build-dir", type=Path, default=ROOT / "build/regression")
    ap.add_argument("--desktop-seconds", type=int, default=45)
    args = ap.parse_args()

    work = args.build_dir.resolve()
    work.mkdir(parents=True, exist_ok=True)

    print("[1/2] 内核/GUI 路径（桌面 ramdisk）…")
    observed = run_desktop(work, args.desktop_seconds)
    print("[2/2] 用户态路径（隔离镜像）…")
    observed.update(run_usermode(work))

    if args.record:
        BASELINE.parent.mkdir(parents=True, exist_ok=True)
        BASELINE.write_text(json.dumps(observed, ensure_ascii=False, indent=2) + "\n",
                            encoding="utf-8", newline="\n")
        print(f"\n基线已写入 {BASELINE}")
        for key, value in observed.items():
            print(f"  {key}: {value}")
        return 0

    if not BASELINE.is_file():
        print(f"缺少基线 {BASELINE}；先跑一次 --record", file=sys.stderr)
        return 2
    baseline = json.loads(BASELINE.read_text(encoding="utf-8"))
    ok, bad = compare(observed, baseline)

    print(f"\n通过 {len(ok)} 项，失败 {len(bad)} 项")
    for line in bad:
        print(f"  FAIL  {line}")
    if bad:
        print(f"\n原始日志：{work}")
        return 1
    print("ARCH REGRESSION PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
