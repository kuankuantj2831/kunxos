use crate::syscall;
use core::fmt::Write;

/// Write a complete buffer, including short writes and interrupted syscalls.
pub fn write_all(fd: usize, mut data: &[u8]) -> Result<(), syscall::Errno> {
    while !data.is_empty() {
        match syscall::result(unsafe { syscall::syscall3(64, fd, data.as_ptr() as usize, data.len()) }) {
            Ok(0) => return Err(syscall::Errno(5)),
            Ok(n) if n <= data.len() => data = &data[n..],
            Ok(_) => return Err(syscall::Errno(5)),
            Err(syscall::Errno(4)) => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub fn exit(status: usize) -> ! {
    unsafe { syscall::syscall1(94, status); syscall::syscall1(93, status); }
    loop { core::hint::spin_loop(); }
}

/// Fork while serializing the runtime heap, so its lock is released in both
/// process copies. Multithreaded callers must exec/exit in the child before
/// using other application-owned locks, as with normal fork semantics.
pub unsafe fn fork() -> usize {
    crate::heap::fork_with_heap_lock()
}

/// vfork：子进程**共享**父进程地址空间，父进程阻塞到子进程 execve 或退出。
///
/// 与 [`fork`] 的区别：不复制页表（省掉一整份 COW 建表），但父子在同一批
/// 可写页上跑。因此对调用方有硬约束：
///   1. 子进程在 execve 之前**不得分配堆内存**（`Vec`/`String`/`Box`/
///      `format!` 等一律禁止）—— 那会改到父进程的堆，而父进程稍后继续用；
///   2. 不得调用会加锁/分配的应用函数，只允许「填栈上缓冲 + syscall + exec」；
///   3. 父进程在子进程 exec/exit 前不返回 —— 这不是"可以绕过"的性能细节，
///      是 vfork 的定义。
///
/// 刻意**不走** `fork_with_heap_lock`：那把锁只保护「复制地址空间时不撕裂
/// 堆」，vfork 不复制；而子进程从 clone 返回后会 drop 掉那把锁（两进程共享
/// 同一内存），既保护不了什么，还会让真正越界的子进程静默污染父堆。
pub unsafe fn vfork() -> usize {
    // CLONE_VM(0x100) | CLONE_VFORK(0x4000) | SIGCHLD(17)
    crate::syscall::syscall5(220, 0x4111, 0, 0, 0, 0)
}

pub fn report_panic(label: &str, info: &core::panic::PanicInfo<'_>) {
    struct Buffer { bytes: [u8; 384], len: usize }
    impl Write for Buffer {
        fn write_str(&mut self, text: &str) -> core::fmt::Result {
            let n = text.len().min(self.bytes.len() - self.len);
            self.bytes[self.len..self.len + n].copy_from_slice(&text.as_bytes()[..n]);
            self.len += n; Ok(())
        }
    }
    let mut b = Buffer { bytes: [0; 384], len: 0 };
    let _ = writeln!(b, "PANIC: {label}");
    let _ = writeln!(b, "{info}");
    let _ = write_all(2, &b.bytes[..b.len]);
}
