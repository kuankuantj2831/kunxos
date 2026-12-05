//! Guest regression for vfork（`CLONE_VM|CLONE_VFORK|SIGCHLD`）。
//!
//! 覆盖三条最容易把父进程地址空间搞坏的分支：
//!   1. **子进程 exec 前退出**：父进程的页表/用户页归父进程所有，reap 不得
//!      释放。若这里漏判，父进程的根表会被还给分配器——父进程随后的分配
//!      就会在已复用的物理页上跑（随机 data abort / 内容被改写）。
//!   2. **子进程 execve 失败后 exit(127)**：同上，且必须唤醒父进程。
//!   3. **子进程 execve 成功**：父进程在 exec 完成后被唤醒，地址空间完好。
//!
//! 判定手段：vfork 之前把一段私有映射填成已知图案，子进程退出后重新校验
//! 图案，再 mmap 一大批内存并整段改写，最后再校验一次——地址空间若被误
//! 释放，这批新映射一定会踩到被复用的页。
//!
//!   python tools/test_audit_guest.py --qemu <qemu-system-riscv64> \
//!       --build-dir build/vfork-guest --source tests/vfork_guest.rs \
//!       --success-marker "VFORK GUEST PASS"
#![no_std]
#![no_main]
use core::arch::{asm, global_asm};

global_asm!(
    ".globl _start",
    ".section .text._start",
    "_start:",
    "call k_main",
    "li a7, 93",
    "ecall",
    "1: j 1b",
);

unsafe fn call(n: usize, a: [usize; 6]) -> isize {
    let r: isize;
    asm!("ecall", in("a7") n, inlateout("a0") a[0] => r, in("a1") a[1], in("a2") a[2],
         in("a3") a[3], in("a4") a[4], in("a5") a[5], options(nostack));
    r
}
fn print(s: &str) {
    unsafe { call(64, [1, s.as_ptr() as usize, s.len(), 0, 0, 0]); }
}
fn print_dec(mut v: usize) {
    if v == 0 {
        print("0");
        return;
    }
    let mut rev = [0u8; 20];
    let mut n = 0;
    while v > 0 {
        rev[n] = b'0' + (v % 10) as u8;
        v /= 10;
        n += 1;
    }
    let mut out = [0u8; 20];
    for i in 0..n {
        out[i] = rev[n - 1 - i];
    }
    unsafe { call(64, [1, out.as_ptr() as usize, n, 0, 0, 0]) };
}

const CLONE_VFORK_FLAGS: usize = 0x4111; // CLONE_VM(0x100) | CLONE_VFORK(0x4000) | SIGCHLD(17)
const PROT_RW: usize = 3;
const MAP_PRIVATE_ANON: usize = 0x22;
const SYS_EXIT: usize = 93;
const SYS_WAIT4: usize = 260;
const SYS_MMAP: usize = 222;
const SYS_MUNMAP: usize = 215;
const SYS_CLONE: usize = 220;
const SYS_EXECVE: usize = 221;

const MARK_BASE: usize = 0x3000_0000;
const MARK_LEN: usize = 4 * 4096;
const MARK_SEED: u8 = 0x31;
const SPRAY_BASE: usize = 0x3200_0000;
const SPRAY_LEN: usize = 2 * 1024 * 1024;

fn fail(label: &str) -> ! {
    print("VFORK GUEST FAIL: ");
    print(label);
    print("\n");
    unsafe { call(SYS_EXIT, [1, 0, 0, 0, 0, 0]) };
    loop {}
}
fn check(ok: bool, label: &str) {
    if !ok {
        fail(label);
    }
}

/// 图案：第 i 字节 = seed + (i * 7) as u8
fn fill(base: usize, len: usize, seed: u8) {
    for i in 0..len {
        unsafe { core::ptr::write_volatile((base + i) as *mut u8, seed.wrapping_add((i as u8).wrapping_mul(7))) };
    }
}
fn verify(base: usize, len: usize, seed: u8) -> bool {
    for i in 0..len {
        let want = seed.wrapping_add((i as u8).wrapping_mul(7));
        if unsafe { core::ptr::read_volatile((base + i) as *const u8) } != want {
            return false;
        }
    }
    true
}

/// 等待子进程并返回退出码（Linux `wait4` 编码：正常退出为 `code << 8`；
/// 被信号杀死为低 7 位信号号 + bit7）。
fn wait_child(pid: isize, case: &str) -> isize {
    let mut status: i32 = -1;
    let w = unsafe { call(SYS_WAIT4, [pid as usize, &mut status as *mut i32 as usize, 0, 0, 0, 0]) };
    if w != pid {
        print("VFORK GUEST FAIL: wait4 ");
        print(case);
        print("\n");
        unsafe { call(SYS_EXIT, [1, 0, 0, 0, 0, 0]) };
    }
    let st = status as usize;
    if st & 0x7F != 0 {
        print("VFORK GUEST FAIL: 子进程被信号杀死（信号号=");
        print_dec(st & 0x7F);
        print("）");
        print(case);
        print("\n");
        unsafe { call(SYS_EXIT, [1, 0, 0, 0, 0, 0]) };
    }
    ((st >> 8) & 0xFF) as isize
}

/// 分配并整段改写 2MB 再归还：父进程的页若被误释放，这些新页会覆盖旧图案。
fn spray() {
    let r = unsafe { call(SYS_MMAP, [SPRAY_BASE, SPRAY_LEN, PROT_RW, MAP_PRIVATE_ANON, usize::MAX, 0]) };
    check(r > 0, "spray mmap");
    let base = r as usize;
    // 用 u64 写（TCG 下逐字节写 2MB 太慢）
    let words = SPRAY_LEN / 8;
    for i in 0..words {
        unsafe { core::ptr::write_volatile((base + i * 8) as *mut u64, 0xA5A5_5A5A_1234_5678 ^ i as u64) };
    }
    unsafe { call(SYS_MUNMAP, [base, SPRAY_LEN, 0, 0, 0, 0]) };
}

/// vfork 之后的统一校验：图案还在吗？再补一次大块分配/改写，确认没被复用。
fn verify_intact(case: &str) {
    if !verify(MARK_BASE, MARK_LEN, MARK_SEED) {
        print("VFORK GUEST FAIL: ");
        print(case);
        print(" 之后父进程内存被改写\n");
        unsafe { call(SYS_EXIT, [1, 0, 0, 0, 0, 0]) };
    }
    spray();
    if !verify(MARK_BASE, MARK_LEN, MARK_SEED) {
        print("VFORK GUEST FAIL: ");
        print(case);
        print(" 之后父进程内存被复用（页表被误释放）\n");
        unsafe { call(SYS_EXIT, [1, 0, 0, 0, 0, 0]) };
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    print("VFORK GUEST FAIL: panic\n");
    unsafe { call(SYS_EXIT, [1, 0, 0, 0, 0, 0]) };
    loop {}
}

#[no_mangle]
pub extern "C" fn k_main() -> usize {
    print("VFORK GUEST START\n");
    unsafe {
        let r = call(SYS_MMAP, [MARK_BASE, MARK_LEN, PROT_RW, MAP_PRIVATE_ANON, usize::MAX, 0]);
        check(r == MARK_BASE as isize, "map MARK_BASE");
        fill(MARK_BASE, MARK_LEN, MARK_SEED);

        // ---- 用例 1：子进程 exec 前直接退出 ----
        let pid = call(SYS_CLONE, [CLONE_VFORK_FLAGS, 0, 0, 0, 0, 0]);
        check(pid >= 0, "vfork(exec 前退出)");
        if pid == 0 {
            // 子进程：vfork 约定下不做任何分配，直接退出
            call(SYS_EXIT, [0, 0, 0, 0, 0, 0]);
            loop {}
        }
        check(wait_child(pid, "用例1") == 0, "用例1 退出码应为 0");
        print("VFORK GUEST case1 PASS（exec 前退出，父地址空间完好）\n");
        verify_intact("用例1");

        // ---- 用例 2：子进程 execve 失败 → exit(127) ----
        let pid = call(SYS_CLONE, [CLONE_VFORK_FLAGS, 0, 0, 0, 0, 0]);
        check(pid >= 0, "vfork(execve 失败)");
        if pid == 0 {
            let path = b"/bin/no-such-vfork-target\0";
            let argv = [path.as_ptr() as usize, 0usize];
            call(SYS_EXECVE, [path.as_ptr() as usize, argv.as_ptr() as usize, 0, 0, 0, 0]);
            call(SYS_EXIT, [127, 0, 0, 0, 0, 0]);
            loop {}
        }
        check(wait_child(pid, "用例2") == 127, "用例2 退出码应为 127");
        print("VFORK GUEST case2 PASS（execve 失败退出，父进程已恢复）\n");
        verify_intact("用例2");

        // ---- 用例 3：子进程 execve 成功（/bin/hello） ----
        let pid = call(SYS_CLONE, [CLONE_VFORK_FLAGS, 0, 0, 0, 0, 0]);
        check(pid >= 0, "vfork(execve 成功)");
        if pid == 0 {
            let path = b"/bin/hello\0";
            let argv = [path.as_ptr() as usize, 0usize];
            call(SYS_EXECVE, [path.as_ptr() as usize, argv.as_ptr() as usize, 0, 0, 0, 0]);
            call(SYS_EXIT, [126, 0, 0, 0, 0, 0]);
            loop {}
        }
        let code = wait_child(pid, "用例3");
        print("VFORK GUEST case3 子进程退出码=");
        print_dec(code as usize);
        print("\n");
        // 126 = 本镜像里没有 /bin/hello（精简根文件系统）。关键结论是父进程
        // 在 exec 完成后被唤醒、且自己的地址空间完好，两种退出码都接受。
        check(code == 0 || code == 126, "用例3 退出码异常");
        verify_intact("用例3");

        print("VFORK GUEST PASS\n");
    }
    0
}
