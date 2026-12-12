//! 宿主后端：仅为 `cargo check` / 单元测试能在 x86_64 宿主上编译而存在。
//!
//! 行为一律是「什么都不做」，**不保证语义正确**，裸机二进制永远不会
//! 链接到它（`#[cfg]` 保证）。它的价值只有一个：改完门面层能在
//! 宿主上秒级 `cargo check`，不必每次都交叉编译 + 起 QEMU。

pub mod cpu {
    pub fn id() -> u32 {
        0
    }

    pub fn wait_for_interrupt() {}

    pub fn spin_hint() {}

    pub fn irq_disable() {}

    pub fn irq_enable() {}

    pub fn irq_save() -> u64 {
        0
    }

    pub fn irq_restore(_state: u64) {}

    pub fn irq_enabled() -> bool {
        true
    }

    pub fn irq_state() -> u64 {
        0
    }

    pub fn flush_tlb_all() {}

    pub fn flush_tlb_addr(_va: usize) {}

    pub fn fence() {}

    pub fn fence_io() {}

    pub fn start_secondary(_hart: u64, _entry: u64, _opaque: u64) -> i64 {
        -1
    }
}

pub mod firmware {
    pub fn available() -> bool {
        false
    }

    pub fn shutdown() -> ! {
        panic!("kunxarch::firmware::shutdown 在宿主后端不可用")
    }

    pub fn reset() -> ! {
        panic!("kunxarch::firmware::reset 在宿主后端不可用")
    }
}

pub mod time {
    use core::sync::atomic::{AtomicU64, Ordering};

    static FREQ: AtomicU64 = AtomicU64::new(0);

    pub fn now() -> u64 {
        0
    }

    pub fn frequency() -> u64 {
        FREQ.load(Ordering::Relaxed)
    }

    pub fn set_frequency(hz: u64) {
        FREQ.store(hz, Ordering::Relaxed)
    }
}

pub mod timer {
    use crate::timer::Mode;

    pub fn set_mode(_mode: Mode) {}

    pub fn mode() -> Mode {
        Mode::Direct
    }

    pub fn set_deadline(_deadline: u64) {}

    pub fn disable() {}
}

pub mod irq {
    pub const DEFAULT_BASE: usize = 0;

    pub fn init(_base: usize) {}

    pub fn init_secondary() {}

    pub fn enable(_irq: u32) {}

    pub fn disable(_irq: u32) {}

    pub fn set_priority(_irq: u32, _gic_style: u8) {}

    pub fn set_target(_irq: u32, _cpu: u8) {}

    pub fn claim() -> u32 {
        0
    }

    pub fn complete(_irq: u32) {}

    pub fn enable_state(_word: usize) -> u32 {
        0
    }
}

pub mod cap {
    use crate::cap::{ATOMIC, CACHE_BLOCK, FPU, MISALIGNED, USER_TIME};

    /// 宿主只做编译校验，能力位取基线集合。
    pub fn parse_isa(_isa: &str) -> u64 {
        probe()
    }

    pub fn probe() -> u64 {
        FPU | ATOMIC | MISALIGNED | CACHE_BLOCK | USER_TIME
    }
}
