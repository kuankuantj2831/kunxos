//! 虚拟文件系统（VFS）：文件描述符 → 打开文件表、挂载表、路径解析，
//! 以及 open/read/write/close/seek 系统调用分发。
//!
//! - 打开文件表把 fd（进程 fd 表中的 `index`）映射到 (设备, inode, 偏移, 标志)。
//! - 挂载表把路径前缀（如 "/"）映射到某个文件系统根 inode。
//! - 常规文件读写分发给 `fs_simple`；字符设备读写按 (major, minor) 分发给 `devfs`。

use crate::devfs;
use crate::fsops::{self, T_BLK, T_CHR, T_DIR, T_REG, T_SYM};
use crate::process::{self, FdKind};

/// 保存 DAIF 并屏蔽 IRQ（嵌套安全：恢复的是调用前的完整 DAIF 值）。
/// 供打开文件表引用计数/偏移等共享状态的短临界区使用。
unsafe fn irq_save() -> u64 {
    let d: u64;
    core::arch::asm!("csrr {}, sstatus", out(reg) d);
    core::arch::asm!("csrci sstatus, 2");
    d
}

unsafe fn irq_restore(saved: u64) {
    core::arch::asm!("csrw sstatus, {}", in(reg) saved);
}

// ==================== 打开标志 ====================

pub const O_RDONLY: u32 = 0;
pub const O_WRONLY: u32 = 1;
pub const O_RDWR: u32 = 2;
pub const O_CREAT: u32 = 0x40;
pub const O_EXCL: u32 = 0x80;
pub const O_TRUNC: u32 = 0x200;
pub const O_APPEND: u32 = 0x400;
pub const O_NONBLOCK: u32 = 0x800;

// ==================== seek 起点 ====================

pub const SEEK_SET: u32 = 0;
pub const SEEK_CUR: u32 = 1;
pub const SEEK_END: u32 = 2;

// ==================== 文件类型 ====================

/// 文件类型。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(dead_code)]
pub enum FileType {
    /// 普通文件
    Reg,
    /// 目录
    Dir,
    /// 字符设备
    Chr,
    /// 块设备
    Blk,
    /// 命名管道
    Fifo,
    /// 符号链接
    Sym,
}

impl FileType {
    /// 转为磁盘上的类型码。
    pub fn as_u16(self) -> u16 {
        match self {
            FileType::Reg => fsops::T_REG,
            FileType::Dir => fsops::T_DIR,
            FileType::Chr => fsops::T_CHR,
            FileType::Blk => fsops::T_BLK,
            FileType::Fifo => fsops::T_FIFO,
            FileType::Sym => fsops::T_SYM,
        }
    }

    /// 由磁盘类型码构造。
    #[allow(dead_code)]
    pub fn from_u16(v: u16) -> FileType {
        match v {
            fsops::T_DIR => FileType::Dir,
            fsops::T_CHR => FileType::Chr,
            fsops::T_BLK => FileType::Blk,
            fsops::T_FIFO => FileType::Fifo,
            fsops::T_SYM => FileType::Sym,
            _ => FileType::Reg,
        }
    }
}

// ==================== 打开文件表 ====================

/// 打开文件表容量。
///
/// 256 项 × 40 字节 ≈ 10KB BSS（可接受）：32 项时 GUI 系统服务（displayd/
/// audiod/rild 等各持 fd）+ 应用同时打开极易耗尽，表满后所有进程 open 全部
/// 失败（表现为「无法打开应用」类故障）。
/// 诊断开关：`/var/lib/pkg` 路径的解析/打开失败打印。
///
/// 系统内置应用没有 `/var/lib/pkg/installed/<key>` 记录，这条「失败」是
/// **正常路径**，每次启动都要走一遍并按行打串口。Ubuntu/TCG 下几十字符的
/// 反压就落在应用启动的 vfork 等待窗口里，纯属噪声，默认关闭。
const VFS_PKG_DIAG: bool = false;

const MAX_OPEN: usize = 256;

/// 一个已打开的文件。
#[derive(Clone, Copy)]
struct OpenFile {
    used: bool,
    /// 文件系统所在块设备 major
    dev: u32,
    /// inode 号
    ino: u32,
    /// 文件类型（去规范化，加速读写分发）
    typ: u16,
    /// 设备号（CHR/BLK 用，编码 (major<<16)|minor）
    rdev: u32,
    /// 文件位置
    offset: usize,
    /// 打开标志
    flags: u32,
    /// 引用计数：指向本表项的进程 fd 数量（fork 复制 +1，close/exit -1，
    /// 归零才释放槽位，防止 fork 后子进程 close 误清新文件槽位）。
    refs: u32,
}

const EMPTY_OPEN: OpenFile = OpenFile {
    used: false,
    dev: 0,
    ino: 0,
    typ: 0,
    rdev: 0,
    offset: 0,
    flags: 0,
    refs: 0,
};

static mut OPEN_FILES: [OpenFile; MAX_OPEN] = [EMPTY_OPEN; MAX_OPEN];

// ==================== 挂载表 ====================

/// 挂载表容量。
pub const MAX_MOUNT: usize = 8;

/// 一个挂载点。
#[derive(Clone, Copy)]
struct Mount {
    used: bool,
    /// 挂载点路径（如 "/"）
    mount_point: &'static str,
    /// 文件系统所在块设备 major
    dev: u32,
    /// 根 inode 号
    root_ino: u32,
}

const EMPTY_MOUNT: Mount = Mount { used: false, mount_point: "", dev: 0, root_ino: 0 };

static mut MOUNTS: [Mount; MAX_MOUNT] = [EMPTY_MOUNT; MAX_MOUNT];

// ==================== 设备号编解码 ====================

fn make_rdev(major: u32, minor: u32) -> u32 {
    (major << 16) | (minor & 0xFFFF)
}
fn rdev_major(rdev: u32) -> u32 {
    rdev >> 16
}
fn rdev_minor(rdev: u32) -> u32 {
    rdev & 0xFFFF
}

// ==================== 挂载 / 初始化 ====================

/// 把 `dev` 设备的文件系统挂载到 `mount_point`，返回 0；失败 -1。
///
/// 自动探测文件系统类型（SFS / FAT32），注册到分派层后挂载。
pub fn mount(dev: u32, mount_point: &'static str) -> i32 {
    let kind = match fsops::probe(dev) {
        Some(k) => k,
        None => return -1,
    };
    fsops::register(dev, kind);
    if fsops::mount(dev) != 0 {
        return -1;
    }
    let root_ino = fsops::root_ino(dev);
    unsafe {
        for i in 0..MAX_MOUNT {
            if !MOUNTS[i].used {
                MOUNTS[i] = Mount { used: true, mount_point, dev, root_ino };
                return 0;
            }
        }
    }
    -1
}

/// 复位 VFS 打开文件表与挂载表（幂等）。
pub fn init() {
    unsafe {
        for i in 0..MAX_OPEN {
            OPEN_FILES[i] = EMPTY_OPEN;
        }
        for i in 0..MAX_MOUNT {
            MOUNTS[i] = EMPTY_MOUNT;
        }
    }
}

/// 遍历挂载表，对每个挂载点调用 `f(mount_point, dev)`。
pub fn for_each_mount(f: &mut dyn FnMut(&str, u32)) {
    unsafe {
        for i in 0..MAX_MOUNT {
            let m = MOUNTS[i];
            if m.used {
                f(m.mount_point, m.dev);
            }
        }
    }
}

/// 打印挂载表（调试用）。
pub fn print_mounts() {
    unsafe {
        for i in 0..MAX_MOUNT {
            let m = MOUNTS[i];
            if m.used {
                crate::uart_send_str("[vfs] 已挂载 ");
                crate::uart_send_str(m.mount_point);
                crate::uart_send_str(" -> major=");
                crate::print_dec(m.dev as u64);
                crate::uart_send_str(" root_ino=");
                crate::print_dec(m.root_ino as u64);
                crate::uart_send_str("\n");
            }
        }
    }
}

// ==================== 路径解析 ====================

/// 找到最长匹配的挂载点，返回 (dev, root_ino, 跳过的字节数)。
fn find_mount(path: &str) -> Option<(u32, u32, usize)> {
    let mut best: Option<(u32, u32, usize)> = None;
    unsafe {
        for i in 0..MAX_MOUNT {
            let m = MOUNTS[i];
            if !m.used {
                continue;
            }
            if path.starts_with(m.mount_point) {
                let rest = &path[m.mount_point.len()..];
                // 根挂载点 "/" 匹配一切路径；其余挂载点需以 "/" 或结束作为边界
                let boundary =
                    m.mount_point == "/" || rest.is_empty() || rest.starts_with('/');
                if boundary && best.map_or(true, |(_, _, l)| m.mount_point.len() > l) {
                    best = Some((m.dev, m.root_ino, m.mount_point.len()));
                }
            }
        }
    }
    best
}

/// 符号链接展开总次数上限（防环路：`a -> b -> a` 等）。
const MAX_SYMLINK_HOPS: u32 = 8;

/// 解析完整路径到 (dev, ino)，全程跟随符号链接（含最后分量，即 `stat` 语义）；
/// 返回 0；失败 -1。
pub fn resolve(path: &str, dev: &mut u32, ino: &mut u32) -> i32 {
    let mut hops = 0u32;
    match resolve_path(path, true, &mut hops) {
        Some((d, i, _t)) => {
            *dev = d;
            *ino = i;
            0
        }
        None => -1,
    }
}

/// 顶层解析：定位挂载点后在根 inode 上逐分量行走。
fn resolve_path(path: &str, follow_final: bool, hops: &mut u32) -> Option<(u32, u32, u16)> {
    let (d, root, skip) = find_mount(path)?;
    walk_from(d, root, &path[skip..], follow_final, hops)
}

/// 从 (dev, dir) 出发按分量走 `path`，遇到符号链接按需展开。
///
/// - `follow_final`：最后分量是符号链接时是否跟随（open/stat 跟随；
///   readlink/创建类路径不跟随）。
/// - `hops`：累计展开次数，超限返回 None（防环路死循环）。
/// - 绝对符号链接目标重新走挂载点解析；相对目标从当前目录继续。
/// - 目录中的 "." / ".." 是真实目录项，天然支持相对目标中的相对行走。
// ==================== dentry 缓存（优化轮 036） ====================
// 深路径逐组件查找实测 ~17µs/组件（目录块读+线性扫描，r35 bench 实证）。
// (dev, 父 inode, 名字) → 子 inode 正向缓存，环形 64 槽 + 全局代际：
// fsops 四个目录变更分发点（create/mkdir/unlink/rename）统一 bump——
// 陈旧风险仅在「漏 bump」，分发点全集四处在 fsops.rs，sfsrace/mailbox
// 回归门兜底并发变更正确性。
const DCACHE_SLOTS: usize = 64;
const DCACHE_NAME_MAX: usize = 28; // 超长名不走缓存（bypass）

struct DCacheEntry {
    gen: u64,
    dev: u32,
    dir: u32,
    name: [u8; DCACHE_NAME_MAX],
    name_len: usize,
    ino: u32,
    /// 子 inode 类型（fs_type 值；walk 免每组件两次 inode 读，r37/r41）。
    typ: u16,
}

const DC_EMPTY: DCacheEntry =
    DCacheEntry { gen: 0, dev: 0, dir: 0, name: [0; DCACHE_NAME_MAX], name_len: 0, ino: 0, typ: 0 };
static mut DCACHE: [DCacheEntry; DCACHE_SLOTS] = [DC_EMPTY; DCACHE_SLOTS];
static mut DCACHE_GEN: u64 = 1;
static mut DCACHE_NEXT: usize = 0;

/// 目录变更失效（fsops 变更分发点调用）：全表代际失效。
pub fn dcache_invalidate() {
    unsafe {
        DCACHE_GEN += 1;
    }
}

fn dcache_lookup(dev: u32, dir: u32, name: &str) -> Option<(u32, u16)> {
    let nb = name.as_bytes();
    if nb.is_empty() || nb.len() > DCACHE_NAME_MAX {
        return None;
    }
    unsafe {
        let gen = DCACHE_GEN;
        for i in 0..DCACHE_SLOTS {
            let e = &DCACHE[i];
            if e.gen == gen
                && e.dev == dev
                && e.dir == dir
                && e.name_len == nb.len()
                && &e.name[..nb.len()] == nb
            {
                return Some((e.ino, e.typ));
            }
        }
    }
    None
}

fn dcache_insert(dev: u32, dir: u32, name: &str, ino: u32, typ: u16) {
    let nb = name.as_bytes();
    if nb.is_empty() || nb.len() > DCACHE_NAME_MAX {
        return;
    }
    unsafe {
        let slot = DCACHE_NEXT % DCACHE_SLOTS;
        DCACHE_NEXT += 1;
        let e = &mut DCACHE[slot];
        e.gen = DCACHE_GEN;
        e.dev = dev;
        e.dir = dir;
        e.name_len = nb.len();
        e.name[..nb.len()].copy_from_slice(nb);
        e.ino = ino;
        e.typ = typ;
    }
}

fn walk_from(
    dev: u32,
    dir: u32,
    path: &str,
    follow_final: bool,
    hops: &mut u32,
) -> Option<(u32, u32, u16)> {
    let mut d = dev;
    let mut cur = dir;
    // cur 类型线程传递（r41，v2）：免每组件两次 fs_type inode 读。挂载根
    // 恒为目录；symlink 跳转后置 UNKNOWN（下一轮顶实测一次）。
    const T_UNKNOWN: u16 = u16::MAX;
    let mut cur_type: u16 = T_DIR;
    let bytes = path.as_bytes();
    let n = bytes.len();
    let mut pos = 0usize;
    while pos < n {
        while pos < n && bytes[pos] == b'/' {
            pos += 1;
        }
        if pos >= n {
            break;
        }
        let start = pos;
        while pos < n && bytes[pos] != b'/' {
            pos += 1;
        }
        let comp = &path[start..pos];
        if cur_type == T_UNKNOWN {
            cur_type = fsops::fs_type(d, cur);
        }
        if cur_type != T_DIR {
            return None;
        }
        let (next, nt) = match dcache_lookup(d, cur, comp) {
            Some((cached_ino, cached_typ)) => (cached_ino as i32, cached_typ),
            None => {
                let r = fsops::fs_lookup(d, cur, comp);
                if r >= 0 {
                    let t = fsops::fs_type(d, r as u32);
                    dcache_insert(d, cur, comp, r as u32, t);
                    (r, t)
                } else {
                    (r, 0)
                }
            }
        };
        if next < 0 {
            // 临时诊断：定位失败的分量
            if comp.starts_with("Packages") {
                crate::uart_send_str("[lookup-dbg] 失败 comp=");
                crate::uart_send_str(comp);
                crate::uart_send_str(" dir_ino=");
                crate::print_dec(cur as u64);
                crate::uart_send_str(" dev=");
                crate::print_dec(d as u64);
                crate::uart_send_str("\n");
            }
            return None;
        }
        // 判断本分量是否为最后一段（其后只剩分隔符）
        let mut q = pos;
        while q < n && bytes[q] == b'/' {
            q += 1;
        }
        let is_final = q >= n;
        if nt == T_SYM && (follow_final || !is_final) {
            if *hops >= MAX_SYMLINK_HOPS {
                return None;
            }
            *hops += 1;
            let mut tbuf = [0u8; 256];
            let tn = fsops::fs_read(d, next as u32, 0, &mut tbuf);
            if tn <= 0 {
                return None;
            }
            let target = core::str::from_utf8(&tbuf[..tn as usize]).ok()?;
            if target.starts_with('/') {
                // 绝对目标：重新走挂载点（可能跨 FS），再继续原路径剩余分量
                let (td, ti, _tt) = resolve_path(target, false, hops)?;
                d = td;
                cur = ti;
            } else {
                // 相对目标：从当前目录继续走 target，再继续原路径剩余分量
                let (td, ti, _tt) = walk_from(d, cur, target, true, hops)?;
                d = td;
                cur = ti;
            }
            cur_type = T_UNKNOWN;
            pos = q;
            continue;
        }
        cur = next as u32;
        cur_type = nt;
        pos = q;
    }
    // 出口带出最终类型（r42）：UNKNOWN（终分量经 symlink 跳转）时实测
    // 一次——resolve 的调用方（open/stat）不再重复 fs_type inode 读。
    let final_typ = if cur_type == T_UNKNOWN {
        fsops::fs_type(d, cur)
    } else {
        cur_type
    };
    Some((d, cur, final_typ))
}

/// 解析路径的父目录，返回 (dev, 父目录 ino, 最后一段名字)；失败 None。
///
/// 目录部分经 `resolve` 解析（跟随符号链接），因此可在符号链接指向的
/// 目录下创建/删除/改名文件。最后一段本身不跟随（创建/删除语义）。
fn resolve_parent(path: &str) -> Option<(u32, u32, &str)> {
    let bytes = path.as_bytes();
    let n = bytes.len();
    // 去掉末尾的 '/'（"/a/b/" 与 "/a/b" 等价；纯 "/" 无父目录）
    let mut end = n;
    while end > 0 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    if end == 0 {
        return None;
    }
    // 找最后一个 '/'（slash 停在最后一个 '/' 之后的位置）
    let mut slash = end;
    while slash > 0 && bytes[slash - 1] != b'/' {
        slash -= 1;
    }
    let name = &path[slash..end];
    let dir = if slash == 0 { "/" } else { &path[..slash] };
    let mut d = 0u32;
    let mut i = 0u32;
    if resolve(dir, &mut d, &mut i) != 0 {
        return None;
    }
    Some((d, i, name))
}

// ==================== 打开文件表 ====================

fn alloc_openfile() -> usize {
    unsafe {
        for i in 0..MAX_OPEN {
            if !OPEN_FILES[i].used {
                OPEN_FILES[i].used = true;
                return i;
            }
        }
    }
    MAX_OPEN // 表满：返回哨兵（调用方据此返回错误，避免 panic DoS）
}

fn open_file(dev: u32, ino: u32, typ: u16, rdev: u32, flags: u32) -> i32 {
    let slot = alloc_openfile();
    if slot >= MAX_OPEN {
        // 冷路径：表满诊断（含调用方无 path 的场景，如 O_CREAT 分支）。
        // 表满 = 有 fd 未释放（泄漏）或容量确实不足，必须能在串口上看见。
        crate::uart_send_str("[vfs] 打开文件表已满 used=");
        crate::print_dec(MAX_OPEN as u64);
        crate::uart_send_str("/");
        crate::print_dec(MAX_OPEN as u64);
        crate::uart_send_str("\n");
        return -1;
    }
    unsafe {
        OPEN_FILES[slot] =
            OpenFile { used: true, dev, ino, typ, rdev, offset: 0, flags, refs: 1 };
    }
    let fd = process::alloc_fd(FdKind::File, slot, flags);
    if fd < 0 {
        // fd 表满：回滚已占用的打开文件表槽位，避免每次失败 open 永久泄漏槽位
        // （槽位耗尽后所有进程 open 全部失败）
        close_ref(slot);
        return -1;
    }
    fd
}

/// 增加打开文件表项的引用计数（fork 复制 fd 时调用）。
pub fn open_ref(index: usize) {
    if index < MAX_OPEN {
        // 引用计数 RMW 期间屏蔽 IRQ：syscall 上下文 IRQ 是放开的，定时器
        // 抢占可在读-改-写中间切换任务，父子并发 close 同一槽位会丢一次
        // 递减 → 槽位永不释放（256 槽耗尽后全系统 open 失败）。
        let saved = unsafe { irq_save() };
        unsafe {
            let of = &mut OPEN_FILES[index];
            if of.used {
                of.refs = of.refs.saturating_add(1);
            }
        }
        unsafe { irq_restore(saved) };
    }
}

/// 释放一个打开文件表项的引用（进程退出清理 fd 时调用），归零才释放槽位。
pub fn close_ref(index: usize) {
    if index >= MAX_OPEN {
        return;
    }
    // 同 open_ref：RMW 屏蔽 IRQ，防并发丢减
    let saved = unsafe { irq_save() };
    unsafe {
        let of = &mut OPEN_FILES[index];
        if !of.used {
            irq_restore(saved);
            return;
        }
        if of.refs > 0 {
            of.refs -= 1;
        }
        if of.refs == 0 {
            *of = EMPTY_OPEN;
        }
    }
    unsafe { irq_restore(saved) };
}

/// 检查 `(dev, ino)` 是否仍被任何打开文件表项引用。
///
/// 供 `unlink` 使用：被打开的文件不可删除（否则 inode 号释放后会被新文件
/// 复用，旧 fd 与新文件形成逻辑别名，读写互相污染）。
pub fn is_open(dev: u32, ino: u32) -> bool {
    unsafe {
        for i in 0..MAX_OPEN {
            let of = OPEN_FILES[i];
            if of.used && of.dev == dev && of.ino == ino {
                return true;
            }
        }
    }
    false
}

/// 统计当前已占用的打开文件表槽位数。
///
/// 诊断用：`open` 失败时配合打印，区分「表满」（used == MAX_OPEN，fd 泄漏
/// 或容量不足）与「文件不存在 / 设备错误」。
pub fn open_files_used() -> usize {
    let mut n = 0;
    unsafe {
        for i in 0..MAX_OPEN {
            if OPEN_FILES[i].used {
                n += 1;
            }
        }
    }
    n
}

// ==================== 系统调用 ====================

/// KOS POSIX 桥接的 i64 返回值 → i32（errno 负值钳制，防 as 截断）。
fn kos64_as_i32(v: i64) -> i32 {
    v.clamp(i32::MIN as i64, i32::MAX as i64) as i32
}

/// 打开文件，返回 fd；失败 -1。
///
/// 不存在且带 `O_CREAT` 时创建普通文件；带 `O_TRUNC` 时先截断。
///
/// 失败时在冷路径打印一行 `[vfs] open 失败 path=... err=... used=n/max`
/// （成功路径零输出）：此前失败静默透传，无法区分「打开文件表满」
/// 「文件不存在」「设备错误」，用户侧只能看到「无法打开应用」。
///
/// 限流：服务主循环会以 2ms 级轮询彼此尚未创建的 ctl 文件（每次失败一行
/// 会把串口刷满 1 万+ 行，反而淹没有效信息），故前 24 次全量打印，之后
/// 每 4096 次失败采样打印一行。
pub fn open(path: &str, flags: u32) -> i32 {
    let fd = open_impl(path, flags);
    if fd < 0 {
        static mut OPEN_FAILS: u64 = 0;
        let n = unsafe { OPEN_FAILS };
        unsafe { OPEN_FAILS = n.wrapping_add(1) };
        if n < 24 || n % 4096 == 0 {
            crate::uart_send_str("[vfs] open 失败 path=");
            crate::uart_send_str(path);
            crate::uart_send_str(" err=-");
            crate::print_dec((-(fd as i64)) as u64);
            crate::uart_send_str(" used=");
            crate::print_dec(open_files_used() as u64);
            crate::uart_send_str("/");
            crate::print_dec(MAX_OPEN as u64);
            crate::uart_send_str("\n");
        }
    }
    fd
}

/// `open` 的实现体（失败由 [`open`] 统一记日志）。
fn open_impl(path: &str, flags: u32) -> i32 {
    // /kos/ 前缀路由到 KOS 对象存储（POSIX 桥接）：内核侧调用方
    //（shell cp/cat、内核服务等）零改造即可读写对象卷。
    if crate::kos_vfs::is_kos_path(path) {
        let rel = &path[crate::kos_vfs::KOS_PREFIX.len()..];
        return kos64_as_i32(crate::kos_vfs::posix_open(rel, flags, process::current_uid()));
    }
    let mut hops = 0u32;
    if flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL
        && resolve_path(path, false, &mut hops).is_some()
    {
        return -17; // EEXIST, including a dangling final symlink
    }
    hops = 0;
    if let Some((dev, ino, typ)) = resolve_path(path, true, &mut hops) {
        if typ == T_DIR && (flags & (O_WRONLY | O_RDWR)) != 0 {
            return -1; // 目录不可写
        }
        if !acl_allows(dev, ino, acl_want_for_open(flags, typ)) {
            return EACCES;
        }
        // ★ 先占打开文件表/进程 fd 槽位、再执行 O_TRUNC：若 fd 表或打开
        // 文件表已满，open 会返回 -1，此时不得先截断——否则文件内容已被
        // 销毁而调用方拿到的是失败返回值。
        // rdev 仅字符/块设备有意义（r42）：普通文件/目录免一次 inode 读。
        let rdev = if typ == T_CHR || typ == T_BLK {
            fsops::fs_rdev(dev, ino)
        } else {
            0
        };
        let fd = open_file(dev, ino, typ, rdev, flags);
        if fd < 0 {
            // 诊断：区分 resolve 成功但 open_file 失败
            if VFS_PKG_DIAG && path.starts_with("/var/lib/pkg") {
                crate::uart_send_str("[vfs-dbg] open_file 失败 path=");
                crate::uart_send_str(path);
                crate::uart_send_str(" typ=");
                crate::print_dec(typ as u64);
                crate::uart_send_str("\n");
            }
            return -1;
        }
        if typ == T_REG && (flags & O_TRUNC) != 0 {
            fsops::fs_truncate(dev, ino);
        }
        return fd;
    }
    // 诊断：resolve 阶段失败（系统内置应用没有 installed 记录，属正常路径）
    if VFS_PKG_DIAG && path.starts_with("/var/lib/pkg") {
        crate::uart_send_str("[vfs-dbg] resolve 失败 path=");
        crate::uart_send_str(path);
        crate::uart_send_str("\n");
    }
    if flags & O_CREAT != 0 {
        match resolve_parent(path) {
            Some((d, pino, name)) => {
                if !acl_dir_write(d, pino) {
                    return EACCES;
                }
                let new_ino = fsops::fs_create(d, pino, name, T_REG, 0);
                if new_ino >= 0 {
                    return open_file(d, new_ino as u32, T_REG, 0, flags);
                }
                // [mbx-diag]（r62 诊断包）：O_CREAT 下 fs_create 失败——
                // mailbox 悬案的写者 open 失败点（实测 used=8/256 已排除
                // 打开表满）。打印卷剩余 inode 与父目录 inode，区分
                // 「卷 inode 耗尽」与「目录项/journal 失败」。
                crate::kinfo! {
                    crate::uart_send_str("[mbx-diag] create 失败 path=");
                    crate::uart_send_str(path);
                    crate::uart_send_str(" free_ino=");
                    if let Some(f) = fsops::fs_free_inodes(d) {
                        crate::print_dec(f as u64)
                    } else {
                        crate::uart_send_str("?")
                    }
                    crate::uart_send_str(" dir=");
                    crate::print_dec(pino as u64);
                    crate::uart_send_str("\n");
                }
            }
            None => {
                // [mbx-diag] resolve_parent 失败（路径中间组件消失——
                // mailbox 读者 rename 竞争的候选形态）
                crate::kinfo! {
                    crate::uart_send_str("[mbx-diag] resolve_parent 失败 path=");
                    crate::uart_send_str(path);
                    crate::uart_send_str("\n");
                }
            }
        }
    }
    -1
}

/// 读取文件，返回字节数；失败 -1。
pub fn read(fd: i32, buf: &mut [u8]) -> i32 {
    if crate::kos_vfs::is_posix_fd(fd) {
        return kos64_as_i32(crate::kos_vfs::posix_read(fd as u32, buf));
    }
    let entry = match process::get_fd(fd) {
        Some(e) if e.kind == FdKind::File => e,
        _ => return -1,
    };
    let of = unsafe { OPEN_FILES[entry.index] };
    if !of.used {
        return -1;
    }
    if (of.flags & 0x3) == O_WRONLY {
        return -1; // 只写不可读
    }
    let n = match of.typ {
        T_CHR => devfs::chr_read(rdev_major(of.rdev), rdev_minor(of.rdev), of.flags, of.offset, buf),
        T_REG => fsops::fs_read(of.dev, of.ino, of.offset, buf),
        _ => -1,
    };
    if n > 0 {
        unsafe {
            // 长操作（fs_read 在 fs_lock 退避中可睡眠）期间本槽位可能被
            // close 释放并被新 open 复用：身份不符时不得把偏移加到别人的
            // 文件上（fd 别名/偏移污染）。
            let cur = &mut OPEN_FILES[entry.index];
            if cur.used && cur.dev == of.dev && cur.ino == of.ino && cur.typ == of.typ {
                cur.offset += n as usize;
            }
        }
    }
    n
}

/// 写入文件，返回字节数；失败 -1。
pub fn write(fd: i32, buf: &[u8]) -> i32 {
    if crate::kos_vfs::is_posix_fd(fd) {
        return kos64_as_i32(crate::kos_vfs::posix_write(fd as u32, buf, process::current_uid()));
    }
    let entry = match process::get_fd(fd) {
        Some(e) if e.kind == FdKind::File => e,
        _ => return -1,
    };
    let of = unsafe { OPEN_FILES[entry.index] };
    if !of.used {
        return -1;
    }
    if (of.flags & 0x3) == O_RDONLY {
        return -1; // 只读不可写
    }
    // O_APPEND 写时追加（Linux 语义）：open 时 seek 到尾只能保证独占写者，
    // 多写者各自持有「打开时刻」的尾偏移并发写会互相覆盖——文件信箱
    //（audiod.ctl / rild.cmd 等多写者管道）将丢消息。fs_write_append 在
    // 同一 FS 临界区内完成「取尾 + 写入」，对并发追加原子。
    let append = of.flags & 0x400 != 0;
    let n = match of.typ {
        T_CHR => devfs::chr_write(rdev_major(of.rdev), rdev_minor(of.rdev), buf),
        T_REG => {
            if append {
                fsops::fs_write_append(of.dev, of.ino, buf)
            } else {
                fsops::fs_write(of.dev, of.ino, of.offset, buf)
            }
        }
        _ => -1,
    };
    if n > 0 {
        unsafe {
            // 同 read：写回偏移前重验槽位身份（防 close/复用竞态）。
            // 追加路径下 offset 仅作进度记录：下次写仍以文件实际尾为准
            //（O_WRONLY fd 不消费 offset，lseek 返回值不影响信箱语义）。
            let cur = &mut OPEN_FILES[entry.index];
            if cur.used && cur.dev == of.dev && cur.ino == of.ino && cur.typ == of.typ {
                if append && of.typ == T_REG {
                    // Linux 语义：O_APPEND 写完后偏移位于文件末尾（而非旧偏移 + n），
                    // 这样随后的 lseek(SEEK_CUR) / 读取看到的是真实尾部。
                    cur.offset = fsops::fs_size(of.dev, of.ino) as usize;
                } else {
                    cur.offset = cur.offset.wrapping_add(n as usize);
                }
            }
        }
    }
    n
}

/// 关闭文件，返回 0；失败 -1。
pub fn close(fd: i32) -> i32 {
    if crate::kos_vfs::is_posix_fd(fd) {
        return kos64_as_i32(crate::kos_vfs::posix_close(fd as u32));
    }
    let entry = match process::get_fd(fd) {
        Some(e) if e.kind == FdKind::File => e,
        _ => return -1,
    };
    close_ref(entry.index);
    process::close_fd(fd);
    0
}

/// 向已打开的设备文件下发 ioctl，返回输出字节数；非设备或未处理返回 -25（ENOTTY）。
pub fn ioctl(fd: i32, request: u32, out: &mut [u8]) -> i32 {
    let entry = match process::get_fd(fd) {
        Some(e) if e.kind == FdKind::File => e,
        _ => return -25,
    };
    let of = unsafe { OPEN_FILES[entry.index] };
    if !of.used || of.typ != T_CHR {
        return -25;
    }
    devfs::chr_ioctl(rdev_major(of.rdev), rdev_minor(of.rdev), request, out)
}

/// 把已打开文件截断为 0（释放全部数据块），返回 0；失败 -1。
///
/// 供 `ftruncate` 使用（displayd/networkd 用其清空命令管道文件）。
pub fn truncate(fd: i32) -> i32 {
    let entry = match process::get_fd(fd) {
        Some(e) if e.kind == FdKind::File => e,
        _ => return -1,
    };
    let of = unsafe { OPEN_FILES[entry.index] };
    if !of.used || of.typ != T_REG {
        return -1;
    }
    if of.flags & 3 == O_RDONLY { return -9; } // EBADF: no write access
    fsops::fs_truncate(of.dev, of.ino)
}

/// File status flags belong to the shared open-file description, not the fd.
pub fn status_flags(fd: i32) -> Option<u32> {
    let e = process::get_fd(fd)?;
    if e.kind != FdKind::File { return None; }
    let saved = unsafe { irq_save() };
    let of = unsafe { OPEN_FILES[e.index] };
    unsafe { irq_restore(saved) };
    if of.used { Some(of.flags & (3 | O_APPEND | O_NONBLOCK)) } else { None }
}

pub fn set_status_flags(fd: i32, flags: u32) -> i32 {
    let Some(e) = process::get_fd(fd) else { return -9 };
    if e.kind != FdKind::File { return -9; }
    if flags & !(3 | O_APPEND | O_NONBLOCK) != 0 { return -38; }
    let saved = unsafe { irq_save() };
    let of = unsafe { &mut OPEN_FILES[e.index] };
    let result = if of.used {
        of.flags = (of.flags & !(O_APPEND | O_NONBLOCK)) | (flags & (O_APPEND | O_NONBLOCK));
        0
    } else { -9 };
    unsafe { irq_restore(saved) };
    result
}

/// 移动文件位置，返回新位置；失败 -1。
///
/// `offset` 为 64 位有符号（Linux 语义）：不再截断为 i32，支持大文件定位。
pub fn seek(fd: i32, offset: i64, whence: u32) -> i64 {
    if crate::kos_vfs::is_posix_fd(fd) {
        return crate::kos_vfs::posix_lseek(fd as u32, offset, whence);
    }
    let entry = match process::get_fd(fd) {
        Some(e) if e.kind == FdKind::File => e,
        _ => return -1,
    };
    let of = unsafe { OPEN_FILES[entry.index] };
    if !of.used {
        return -1;
    }
    let base = match whence {
        SEEK_SET => 0i64,
        SEEK_CUR => of.offset as i64,
        SEEK_END => fsops::fs_size(of.dev, of.ino) as i64,
        _ => return -1,
    };
    // checked 加法防回绕（offset 可为任意 i64）
    let Some(new) = base.checked_add(offset) else { return -1 };
    if new < 0 {
        return -1;
    }
    unsafe {
        OPEN_FILES[entry.index].offset = new as usize;
    }
    new
}

/// 删除文件，返回 0；失败 -1。
pub fn unlink(path: &str) -> i32 {
    let Some((d, pino, name)) = resolve_parent(path) else { return -1 };
    // 访问控制：目录须可写+搜索；带归属的目标只有所有者/root 可删除。
    if !acl_dir_write(d, pino) {
        return EACCES;
    }
    // 仍被打开的文件不可删除：inode 号被释放后会被 fs_create 复用，旧 fd 将与
    // 新文件别名（H-6 修复的延伸）。拒绝删除（EBUSY 语义）。
    let ino = fsops::fs_lookup(d, pino, name);
    if ino >= 0 && !acl_owner_or_root(d, ino as u32) {
        return EACCES;
    }
    if ino >= 0 {
        let ino = ino as u32;
        if fsops::fs_type(d, ino) != fsops::T_DIR && is_open(d, ino) {
            return -1;
        }
    }
    fsops::fs_unlink(d, pino, name)
}

/// 重命名（移动）文件：`old_path` → `new_path`，可跨目录（SFS 迁移同一 inode）。
/// POSIX 语义：目标已存在（普通文件/符号链接）时在同一事务内原子替换。
/// 源为目录、目标为目录或目标 inode 仍被打开时失败。
/// 返回 0；失败 -1（目标被打开 -16/EBUSY）；跨文件系统 -EXDEV(-18)。
pub fn rename(old_path: &str, new_path: &str) -> i32 {
    let Some((od, oi, on)) = resolve_parent(old_path) else { return -1 };
    let Some((nd, ni, nn)) = resolve_parent(new_path) else { return -1 };
    // ★ 跨文件系统拒绝：fs_rename 只按源目录的 FS 类型分派，目标 inode 号会
    // 被当作源卷 inode 使用（如 `mv /data/a /tmp/a` 把目录项移进源卷上恰好
    // 同号的无关目录）——同 inode 号跨卷没有迁移语义，必须返回 EXDEV。
    if od != nd {
        return -18;
    }
    // 访问控制：两个目录都须可写+搜索；带归属的源文件只有所有者/root 可改名。
    if !acl_dir_write(od, oi) || !acl_dir_write(nd, ni) {
        return EACCES;
    }
    let src = fsops::fs_lookup(od, oi, on);
    if src >= 0 && !acl_owner_or_root(od, src as u32) {
        return EACCES;
    }
    // 目标仍被打开时拒绝替换（EBUSY 语义，与 unlink 的守护同源）：替换会
    // 回收目标 inode，而打开中的 fd 仍指向该 inode 号——之后 fs_create
    // 复用该号即与新文件别名（H-6 同类缺陷）。
    // ★ 检查与 fs_rename 封进同一 FS 临界区（TID 令牌可重入）：锁外检查
    // 存在 TOCTOU——检查通过到 fs_rename 取锁之间目标被打开，守护即失效。
    crate::fs_simple::fs_lock();
    let mut r = 0;
    let tgt = fsops::fs_lookup(nd, ni, nn);
    if tgt >= 0 {
        let t = tgt as u32;
        if fsops::fs_type(nd, t) == fsops::T_DIR {
            r = -1;
        } else if is_open(nd, t) {
            r = -16;
        } else if !acl_owner_or_root(nd, t) {
            r = EACCES; // 不得替换他人带归属的文件
        }
    }
    if r == 0 {
        r = fsops::fs_rename(od, oi, on, ni, nn);
    }
    crate::fs_simple::fs_unlock();
    r
}

/// 创建设备文件（或 FIFO），返回 0；失败 -1。
pub fn mknod(path: &str, typ: FileType, major: u32, minor: u32) -> i32 {
    let Some((d, pino, name)) = resolve_parent(path) else { return -1 };
    if !acl_dir_write(d, pino) {
        return EACCES;
    }
    let ino = fsops::fs_create(d, pino, name, typ.as_u16(), make_rdev(major, minor));
    if ino < 0 {
        -1
    } else {
        0
    }
}

/// 创建符号链接：`target` 指向 `path`，返回 0；失败 -1。
///
/// 目录部分跟随符号链接（可在链接指向的目录下创建）；最后一段已存在则失败。
pub fn symlink(target: &str, path: &str) -> i32 {
    let Some((d, pino, name)) = resolve_parent(path) else { return -1 };
    if !acl_dir_write(d, pino) {
        return EACCES;
    }
    let ino = fsops::fs_symlink(d, pino, name, target);
    if ino < 0 {
        -1
    } else {
        0
    }
}

/// 读取符号链接 `path` 的目标字符串（不跟随），写入 `buf`，返回字节数；失败 -1。
///
/// 目标非符号链接返回 -1（EINVAL 语义）；`buf` 不足时截断（Linux 语义）。
pub fn readlink(path: &str, buf: &mut [u8]) -> i32 {
    // Linux 语义：路径不存在 → ENOENT；存在但非符号链接 → EINVAL。
    // musl realpath 逐组件调 readlink 并容忍 EINVAL——返回其他错误码
    // （如 -EPERM）会导致 realpath 对一切路径失败。
    let Some((d, pino, name)) = resolve_parent(path) else { return -2 };
    let ino = fsops::fs_lookup(d, pino, name);
    if ino < 0 {
        return -2;
    }
    let ino = ino as u32;
    if fsops::fs_type(d, ino) != fsops::T_SYM {
        return -22;
    }
    fsops::fs_readlink(d, ino, buf)
}

/// 创建目录，返回 0；失败返回负 errno（此前一律 -1=EPERM，
/// EEXIST/ENOENT 等无法区分）。
pub fn mkdir(path: &str) -> i32 {
    let Some((d, pino, name)) = resolve_parent(path) else { return -2 }; // -ENOENT
    // 已存在：先查目录项，避免把 EEXIST 折叠成通用 -1（OOBE 据此判断
    // "/data" 已存在是否正常）。
    if fsops::fs_lookup(d, pino, name) >= 0 {
        return -17; // -EEXIST
    }
    if !acl_dir_write(d, pino) {
        return EACCES;
    }
    let ino = fsops::fs_mkdir(d, pino, name);
    if ino < 0 {
        -1
    } else {
        0
    }
}


// ==================== 文件归属与访问检查 ====================
//
// 策略（"只拦截有归属的文件"）：
//   - root（uid 0）不受限；
//   - 没有归属元数据的 inode（旧镜像文件、root/系统创建的文件、FAT32）按旧行为放行；
//   - 由非 root 身份创建、或被 chmod/chown 过的 SFS inode 带有 (uid, gid, mode)：
//     所有者按 owner 位、同组按 group 位、其余按 other 位判断；
//   - 删除/重命名带归属的文件，调用者须是所有者或 root（类似 sticky 目录）；
//   - 在带归属的目录里创建/删除/重命名条目，须对该目录有 写+搜索(w+x) 权限。
// 已知限制：路径遍历不逐级检查目录的 x 位（只在目标文件与直接父目录上执法）；
// execve 不检查 x 位；FAT32 / tmpfs 不保存归属。

pub const ACL_R: u32 = 4;
pub const ACL_W: u32 = 2;
pub const ACL_X: u32 = 1;
const EACCES: i32 = -13;
const EPERM: i32 = -1;

/// 当前进程对 (dev, ino) 是否具备 `want`（ACL_R/W/X 位或组合）权限。
pub fn acl_allows(dev: u32, ino: u32, want: u32) -> bool {
    let uid = process::current_uid();
    if uid == 0 {
        return true;
    }
    match fsops::fs_owner(dev, ino) {
        None => true,
        Some((ouid, ogid, mode)) => {
            let m = mode as u32;
            let class = if uid == ouid {
                (m >> 6) & 7
            } else if process::current_gid() == ogid {
                (m >> 3) & 7
            } else {
                m & 7
            };
            class & want == want
        }
    }
}

/// 目录条目修改（创建 / 删除 / 重命名）所需权限：对目录 写 + 搜索。
fn acl_dir_write(dev: u32, dir_ino: u32) -> bool {
    acl_allows(dev, dir_ino, ACL_W | ACL_X)
}

/// 无归属文件任何人可处理；带归属文件只有所有者或 root 可删除 / 改名 / chmod。
fn acl_owner_or_root(dev: u32, ino: u32) -> bool {
    let uid = process::current_uid();
    if uid == 0 {
        return true;
    }
    match fsops::fs_owner(dev, ino) {
        None => true,
        Some((ouid, _, _)) => ouid == uid,
    }
}

/// open 所需权限：读 / 写 / 读写，O_TRUNC 额外需要写。
fn acl_want_for_open(flags: u32, typ: u16) -> u32 {
    let acc = flags & 3;
    let mut w = if acc == O_RDONLY {
        ACL_R
    } else if acc == O_WRONLY {
        ACL_W
    } else {
        ACL_R | ACL_W
    };
    if typ == T_REG && flags & O_TRUNC != 0 {
        w |= ACL_W;
    }
    w
}

/// (uid, gid, mode)：路径对应 inode 的归属；无归属返回 None（供 stat）。
pub fn owner_of_path(path: &str) -> Option<(u32, u32, u16)> {
    let mut d = 0u32;
    let mut i = 0u32;
    if resolve(path, &mut d, &mut i) != 0 {
        return None;
    }
    fsops::fs_owner(d, i)
}

/// 已打开文件的归属（供 fstat）。
pub fn owner_of_fd(fd: i32) -> Option<(u32, u32, u16)> {
    let entry = process::get_fd(fd)?;
    if entry.kind != FdKind::File {
        return None;
    }
    let of = unsafe { OPEN_FILES[entry.index] };
    if !of.used {
        return None;
    }
    fsops::fs_owner(of.dev, of.ino)
}

/// chmod / chown 的公共实现。
/// - root：任意修改；
/// - 非 root：只能 chmod 自己拥有的、带归属的文件，且不能改变所有者；
///   chown 到自己当前的 uid/gid（空操作）允许。
fn set_owner_checked(dev: u32, ino: u32, uid: Option<u32>, gid: Option<u32>, mode: Option<u16>) -> i32 {
    let cur = process::current_uid();
    if cur != 0 {
        let Some((ouid, _, _)) = fsops::fs_owner(dev, ino) else { return EPERM };
        if ouid != cur {
            return EPERM;
        }
        if let Some(u) = uid {
            if u != cur {
                return EPERM;
            }
        }
        if let Some(g) = gid {
            if g != process::current_gid() {
                return EPERM;
            }
        }
    }
    fsops::fs_set_owner(dev, ino, uid, gid, mode)
}

/// 按路径 chmod（跟随符号链接）。成功 0，失败负 errno。
pub fn chmod_path(path: &str, mode: u16) -> i32 {
    let mut d = 0u32;
    let mut i = 0u32;
    if resolve(path, &mut d, &mut i) != 0 {
        return -2;
    }
    set_owner_checked(d, i, None, None, Some(mode))
}

/// 按路径 chown（跟随符号链接）；`None` 表示不改（Linux 的 -1）。
pub fn chown_path(path: &str, uid: Option<u32>, gid: Option<u32>) -> i32 {
    let mut d = 0u32;
    let mut i = 0u32;
    if resolve(path, &mut d, &mut i) != 0 {
        return -2;
    }
    set_owner_checked(d, i, uid, gid, None)
}

/// 按 fd chmod。
pub fn chmod_fd(fd: i32, mode: u16) -> i32 {
    let Some(entry) = process::get_fd(fd) else { return -9 };
    if entry.kind != FdKind::File {
        return -9;
    }
    let of = unsafe { OPEN_FILES[entry.index] };
    if !of.used {
        return -9;
    }
    set_owner_checked(of.dev, of.ino, None, None, Some(mode))
}

/// 按 fd chown。
pub fn chown_fd(fd: i32, uid: Option<u32>, gid: Option<u32>) -> i32 {
    let Some(entry) = process::get_fd(fd) else { return -9 };
    if entry.kind != FdKind::File {
        return -9;
    }
    let of = unsafe { OPEN_FILES[entry.index] };
    if !of.used {
        return -9;
    }
    set_owner_checked(of.dev, of.ino, uid, gid, None)
}

/// 读取已打开文件的大小（字节），失败返回 -1。
#[allow(dead_code)]
pub fn file_size(fd: i32) -> i64 {
    let entry = match process::get_fd(fd) {
        Some(e) if e.kind == FdKind::File => e,
        _ => return -1,
    };
    let of = unsafe { OPEN_FILES[entry.index] };
    if !of.used {
        return -1;
    }
    fsops::fs_size(of.dev, of.ino) as i64
}

/// 读取目录第 `index` 个条目的名字，返回 inode 号；结束返回 -1。
pub fn readdir(path: &str, index: usize, name: &mut [u8]) -> i32 {
    let mut dev = 0u32;
    let mut ino = 0u32;
    if resolve(path, &mut dev, &mut ino) != 0 {
        return -1;
    }
    fsops::fs_readdir(dev, ino, index, name)
}

/// 读取已打开目录的下一个条目（以打开文件的 `offset` 记录目录流位置），
/// 返回 (inode 号, 条目类型码)；结束或非目录返回 (-1, 0)。
///
/// 与 Linux 的「目录即流」语义一致：`getdents64` 连续调用会自动前进位置。
pub fn readdir_next(fd: i32, name: &mut [u8]) -> (i32, u16) {
    let entry = match process::get_fd(fd) {
        Some(e) if e.kind == FdKind::File => e,
        _ => return (-1, 0),
    };
    let of = unsafe { OPEN_FILES[entry.index] };
    if !of.used || of.typ != T_DIR {
        return (-1, 0);
    }
    let idx = of.offset;
    let ino = fsops::fs_readdir(of.dev, of.ino, idx, name);
    if ino < 0 {
        return (-1, 0);
    }
    // fs_readdir 在 fs_lock 退避中可睡眠：期间本槽位可能被 close 并复用。
    // 此前把整个旧 OpenFile 结构写回（含 dev/ino/typ），可把 fd 别名到
    // 错误文件 —— 身份不符时只放弃本次偏移推进。
    let cur = unsafe { &mut OPEN_FILES[entry.index] };
    if cur.used && cur.dev == of.dev && cur.ino == of.ino && cur.typ == of.typ {
        cur.offset = idx + 1;
    }
    (ino, fsops::fs_type(of.dev, ino as u32))
}

/// 把目录流位置回退一个条目（getdents64 缓冲装不下「刚被消费」的条目时
/// 调用）：readdir_next 是消费式读取，不回退的话该条目被静默跳过，
/// 目录枚举从此丢项。
pub fn readdir_back(fd: i32) {
    let entry = match process::get_fd(fd) {
        Some(e) if e.kind == FdKind::File => e,
        _ => return,
    };
    unsafe {
        let of = &mut OPEN_FILES[entry.index];
        if of.used && of.typ == T_DIR && of.offset > 0 {
            of.offset -= 1;
        }
    }
}

/// 返回已打开文件的 (类型码, 大小)，失败返回 None。
///
/// 类型码为 `fs_simple` 的 T_REG/T_DIR/T_CHR/T_BLK/T_FIFO，供 `fstat` 翻译。
pub fn fstat(fd: i32) -> Option<(u16, u64)> {
    let entry = process::get_fd(fd)?;
    if entry.kind != FdKind::File {
        return None;
    }
    let of = unsafe { OPEN_FILES[entry.index] };
    if !of.used {
        return None;
    }
    Some((of.typ, fsops::fs_size(of.dev, of.ino)))
}

/// 由路径直接获取 (类型码, 大小)，不建立打开文件表项，失败返回 None。
///
/// 供 `newfstatat` 翻译使用（无需真正 open/close）。
pub fn stat_path(path: &str) -> Option<(u16, u64)> {
    // /kos/ 前缀路由到 KOS（类型映射见 kos_vfs::sys_stat_path）：
    // cp/mv 的「目标是目录则拼 basename」等语义对对象卷同样生效。
    // 注意剥前缀 + 去尾斜杠：引擎解析的是命名空间路径（"data"）。
    if crate::kos_vfs::is_kos_path(path) {
        let rel = path[crate::kos_vfs::KOS_PREFIX.len()..].trim_end_matches('/');
        return crate::kos_vfs::sys_stat_path(rel);
    }
    let mut dev = 0u32;
    let mut ino = 0u32;
    if resolve(path, &mut dev, &mut ino) != 0 {
        return None;
    }
    Some((fsops::fs_type(dev, ino), fsops::fs_size(dev, ino)))
}

/// 由路径直接获取 (类型码, 大小)，**不跟随最后分量**（`lstat` 语义）。
///
/// 供 `ls -l` 显示符号链接自身及其目标。
pub fn lstat_path(path: &str) -> Option<(u16, u64)> {
    // /kos/ 前缀同走 KOS（与 stat_path 一致；KOS 无 inode 概念，
    // lstat 与 stat 等价——符号链接条目类型由 sys_stat_path 映射）。
    if crate::kos_vfs::is_kos_path(path) {
        let rel = path[crate::kos_vfs::KOS_PREFIX.len()..].trim_end_matches('/');
        return crate::kos_vfs::sys_stat_path(rel);
    }
    let Some((d, pino, name)) = resolve_parent(path) else {
        // 纯 "/"（或全斜杠路径）没有"父目录 + 名字"拆分：直接解析到挂载
        // 根 inode —— 此前返回 None，shell `ls /` 报"无法访问"。
        let mut d = 0u32;
        let mut ino = 0u32;
        if resolve(path, &mut d, &mut ino) != 0 {
            return None;
        }
        return Some((fsops::fs_type(d, ino), fsops::fs_size(d, ino)));
    };
    let ino = fsops::fs_lookup(d, pino, name);
    if ino < 0 {
        return None;
    }
    let ino = ino as u32;
    Some((fsops::fs_type(d, ino), fsops::fs_size(d, ino)))
}

/// fsync：把已打开文件所在文件系统（SFS）的未落盘元数据刷盘并冲刷设备。
/// 返回 0；失败 -1。
pub fn fsync(fd: i32) -> i32 {
    let entry = match process::get_fd(fd) {
        Some(e) if e.kind == FdKind::File => e,
        _ => return -1,
    };
    let of = unsafe { OPEN_FILES[entry.index] };
    if !of.used {
        return -1;
    }
    fsops::fs_fsync(of.dev)
}

/// sync：对所有已挂载文件系统执行 fsync。
pub fn sync_all() -> i32 {
    let mut rc = 0;
    for_each_mount(&mut |_mp, dev| {
        if fsops::fs_fsync(dev) != 0 {
            rc = -1;
        }
    });
    rc
}

/// 返回已打开文件的设备号 `rdev`（编码 `(major<<16)|minor`）；非设备返回 None。
///
/// 供 `mmap` 判断 fd 是否为帧缓冲设备（`devfs::FB_MAJOR`）。
pub fn open_rdev(fd: i32) -> Option<u32> {
    let entry = process::get_fd(fd)?;
    if entry.kind != FdKind::File {
        return None;
    }
    let of = unsafe { OPEN_FILES[entry.index] };
    if !of.used {
        return None;
    }
    Some(of.rdev)
}
