//! Demand-paged pixel storage.
//!
//! 映射按**当前可见长度**申请，而不是按 `capacity`（调用方声明的布局上界）。
//!
//! 这样做的原因是内核侧的记账成本：`sys_mmap` 会按映射范围逐页登记
//! `LAZY_PAGE` 预留记录，而 `fork` 要把每一条记录都处理一遍。此前所有缓冲
//! 都按 `MAX_PIXELS = 1920x1200`（9.2MB / 2250 条记录）申请，实际屏幕
//! 540x960 只用到 2MB（506 条）——每开一个应用，fork 都在为 3/4 用不上的
//! 记录付时间。`capacity` 改为纯上界断言：超出仍然是 panic，不会静默越界。
use core::{
    cell::UnsafeCell,
    ops::{Deref, DerefMut},
};

pub struct PixelBuffer {
    /// (基址, 已映射的 u32 个数)；基址为空表示尚未映射。
    map: UnsafeCell<(*mut u32, usize)>,
    len: usize,
    capacity: usize,
}

impl PixelBuffer {
    pub const fn new(capacity: usize, len: usize) -> Self {
        Self { map: UnsafeCell::new((core::ptr::null_mut(), 0)), len, capacity }
    }

    /// 设定可见长度；**已映射**时若不够则扩容（屏幕变大），否则保持惰性。
    ///
    /// 不能在 `resize_len` 里直接建立映射：调用方会在冷启动时把六七个缓冲
    /// 一次性 resize，而其中多数根本不会被这一屏用到。惰性建立是原本的
    /// 省内存特性（一个 9.2MB 的缓冲只按真实用量占页），这里必须保留。
    pub fn resize_len(&mut self, len: usize) {
        assert!(len <= self.capacity);
        self.len = len;
        unsafe {
            let slot = &mut *self.map.get();
            if !slot.0.is_null() && len > slot.1 {
                self.remap(len);
            }
        }
    }

    /// 保证映射至少 `need` 个 u32，返回基址（首次调用时建立映射）。
    unsafe fn ensure(&self, need: usize) -> *mut u32 {
        let slot = &mut *self.map.get();
        if slot.0.is_null() {
            let need = need.max(1); // 空缓冲也映射一页，避免 mmap(0) 被 EINVAL
            slot.0 = map_pixels(need);
            slot.1 = need;
        } else if need > slot.1 {
            self.remap(need);
        }
        slot.0
    }

    /// 扩大映射：先建新映射 → 拷贝旧内容 → 归还旧映射。
    ///
    /// 旧内容必须保留：`resize_len` 之后可能立刻读回（桌面快照在模式切换
    /// 后要整块复用），丢了就是花屏。
    unsafe fn remap(&self, need: usize) {
        let slot = &mut *self.map.get();
        let new = map_pixels(need);
        core::ptr::copy_nonoverlapping(slot.0, new, slot.1);
        unmap_pixels(slot.0, slot.1);
        slot.0 = new;
        slot.1 = need;
    }

    #[inline(always)]
    fn pointer(&self) -> *mut u32 {
        unsafe { self.ensure(self.len) }
    }
}

/// 匿名映射 `pixels` 个 u32，返回基址（失败即 panic：绘制缓冲不可缺）。
fn map_pixels(pixels: usize) -> *mut u32 {
    let address: usize;
    unsafe {
        core::arch::asm!("ecall", in("a7") 222usize,
            inlateout("a0") 0usize => address, in("a1") pixels * 4,
            in("a2") 3usize, in("a3") 0x22usize,
            in("a4") usize::MAX, in("a5") 0usize, options(nostack));
    }
    assert!((address as isize) > 0, "pixel buffer mmap failed");
    address as *mut u32
}

/// 归还映射（失败不致命：地址空间随进程退出回收）。
fn unmap_pixels(base: *mut u32, pixels: usize) {
    unsafe {
        core::arch::asm!("ecall", in("a7") 215usize,
            inlateout("a0") base as usize => _, in("a1") pixels * 4,
            options(nostack));
    }
}

impl Deref for PixelBuffer {
    type Target = [u32];
    #[inline(always)]
    fn deref(&self) -> &[u32] {
        let len = self.len;
        assert!(len <= self.capacity);
        unsafe { core::slice::from_raw_parts(self.pointer(), len) }
    }
}

impl DerefMut for PixelBuffer {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut [u32] {
        let len = self.len;
        assert!(len <= self.capacity);
        unsafe { core::slice::from_raw_parts_mut(self.pointer(), len) }
    }
}
