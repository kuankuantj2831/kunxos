// KunxOS launcher：桌面启动器（EL0 用户态，裸 syscall、no_std、无堆）。
//
// 由内核 init 经 spawn_service("/bin/launcher") 拉起。职责：
//   1. 打开 /dev/fb0（openat）并 mmap 到用户空间，直接写入 RGBA8888 像素
//   2. 桌面：4x6 网格（可切换 5x6）+ 固定 Dock（电话/短信/浏览器/相机/设置）
//      + 小组件（时钟/天气/日历/相册/电池）+ 系统工具文件夹（3x3、可重命名）
//   3. 轮询 /dev/input/event0（触摸事件）；设备未就绪时回退为固定坐标模拟点击
//   4. 交互：点击启动应用；长按 1000ms（1秒）进入编辑模式（图标 2° 抖动、拖动换位、
//      点击移除、网格切换）；文件夹 350ms 弹簧缩放打开
//
// 说明：内核已实现用户态 fork（clone(SIGCHLD)）/ execve / wait4，因此点击
// 图标会真正拉起 /bin/calculator、/bin/settings 等独立进程；应用自己 open/mmap
// /dev/fb0 绘制全屏窗口，退出后由 launcher 重绘桌面。framebuffer 由内核在启动时
// 初始化（gpu_simple::fb_init），launcher 与各应用直接 open/mmap /dev/fb0，
// 无需 displayd 合成器与 FLUSH 命令。

#![no_std]
#![no_main]
#![allow(static_mut_refs)]
#![allow(dead_code)]

use kunxui::ttf_text;
// 共享系统导航（全面屏手势 / 三键虚拟按键）。
use kunxui::nav as sys_nav;
// 共享运动库（贝塞尔缓动 + 弹簧，docs/animations.md 应用侧实现）。
use kunxui::motion;
use kunxui::display;
static mut ANIMATION_QUALITY: display::AnimationQuality = display::AnimationQuality::new();
static mut FRAME_TARGET_MILLIHZ: u32 = 240_000;

// ===== 启动转场逐帧成本（常驻打点）=====
// 转场名义 300ms，实测 0.4~0.6s（lvl=100）或 1.4~1.7s（lvl<100）。
// 已查清的分工（2026-12-05，见 docs/perf-baseline.md 8.5）：render 11~21ms
// （全屏缩放 + 白闪 + 瓦片采样，**不是**瓶颈）、flip 5~9ms / 92~193ms、
// 其中 memcpy→FB 段（`lvl<100` 时即逐像素亮度 LUT）118~141ms、内核 present
// 3~9ms。门闸轮询的 syscall 只占 2~4%，与转场时长无关。
// 「工作」= frame_start..elapsed 的纯 CPU 段；「周期」= 相邻帧 frame_start
// 之差，周期 − 工作 = 睡眠/被抢占；两者接近说明是自己在烧 CPU。
static mut TR_FRAMES: u32 = 0;
static mut TR_WORK_SUM: u64 = 0;
static mut TR_WORK_MAX: u64 = 0;
static mut TR_PERIOD_SUM: u64 = 0;
static mut TR_PERIOD_MAX: u64 = 0;
static mut TR_RENDER_SUM: u64 = 0;
static mut TR_FLIP_SUM: u64 = 0;
// flip 内部两段：BACK_BUF→FB 的 memcpy 与 FBIO_PRESENT 内核呈现。
static mut FLIP_COPY_US: u64 = 0;
static mut FLIP_IOCTL_US: u64 = 0;
static mut TR_COPY_SUM: u64 = 0;
static mut TR_IOCTL_SUM: u64 = 0;
static mut TR_PREV_START: u64 = 0;
/// 本段 [perf] 转场帧统计的类型：1 启动 / 2 返回 / 3 翻页（桌面整屏动画）。
///
/// 翻页不在 `MOTION.phase` 状态机里（它走 PAGE_ANIM 自己的弹簧），
/// 旧打点因此完全看不见翻页帧 —— 而正是这一类「桌面整屏动画」在亮度
/// <100 时要整屏扫描亮度表，是 6~9fps 的现场。
static mut TR_KIND: u32 = 0;
/// `draw_page_at` 当前的整数水平偏移（小组件玻璃/整块贴图按「静止位置」做键用）。
static mut PAGE_DRAW_SHIFT: i32 = 0;
// 亮度扫描已整体搬到内核合成器（`canvas→back` 时施加），launcher 侧不再有
// 这条慢路径，`[perf] LUT扫描` 打点随之移除；内核侧要看亮度开销就读
// `compositor::last_stage_us()` 的阶段 1/2 分解。

/// 启动计时：`k_main` 入口记起点，首帧上屏时打印 `[boot] first_frame <ms>ms`。
///
/// launcher 有自带的 `fb_init`（不用 kunxui 那版），所以 kunxui 里的同名打点
/// 对桌面不生效——桌面这条线必须自己记，否则「打开慢」永远只能靠猜。
static mut BOOT_T0: u64 = 0;
static mut BOOT_FRAME_LOGGED: bool = false;

fn refresh_display_target() {
    unsafe {
        let mut data = [0u8; display::INFO_BYTES];
        if FB_FD >= 0 && syscall3(SYS_IOCTL, FB_FD as usize, display::INFO_IOCTL, data.as_mut_ptr() as usize) == 0 {
            if let Some(info) = display::DisplayMetrics::decode(&data) {
                if FRAME_TARGET_MILLIHZ != info.target_millihz {
                    print("[launcher] pacing mHz="); print_dec(info.target_millihz); print("\n");
                    print(if cursor_sprite::host_cursor() { "[cursor] host\n" } else { "[cursor] software\n" });
                }
                FRAME_TARGET_MILLIHZ = info.target_millihz;
            }
        }
    }
}

use sys_nav::*;

// 控制中心（右上角下拉；含与通知中心的手势区分）。
mod control_center;

// 共享对话框组件（VIVO OriginOS 风格；桌面编辑的壁纸/小组件/桌面设置选择卡用）。
#[path = "../../../shared/dialog.rs"]
mod dialog;

// 共享 CJK 16x16 点阵字库（GB2312 一级，由 tools/gen_cjk_font.py 生成）。
#[path = "../../../shared/cjk_font_launcher.rs"]
mod cjk_font;

// 系统鼠标指针贴图（tubiao/shubiao.png 生成，24x24 + 热点）。
#[path = "../../../shared/cursor_sprite.rs"]
mod cursor_sprite;

// 桌面应用图标贴图（tools/make_icons.py 生成，56x56 × 21，与 APPS 表同序；
// 随 rootfs 以 /share/app_icons.rgba 提供，启动时读入——内嵌会顶爆内核
// execve 缓冲上限 EXEC_BUF_CAP）。
#[path = "../../../shared/app_icons_sprite.rs"]
mod app_icons;

// 烘焙贴图边长必须等于图标瓦片边长（调整 ICON_SIZE 后需重跑 make_icons.py）。
const _: () = assert!(ICON_SIZE as usize == app_icons::ICON_PX);

// 应用启动动画与并行加载（点击反馈 / 启动动画 / 占位页 / 返回动画）。
mod app_launch;
use app_launch::{
    app_is_flying, cancel_press, launch_blit, motion_advance, placeholder_breathe,
    poll_cancel_reap, start_fly_away, start_launch, start_press, zoom_blit, Phase, Spring, MOTION,
};

// 生命周期：launcher × lifd 集成（非阻塞应用管理：后台化/恢复/回收）。
mod app_life;
use app_life::{poll_background_events, poll_foreground};

// ==================== 系统调用号（AArch64 asm-generic） ====================

const SYS_READ: usize = 63;
const SYS_WRITE: usize = 64;
const SYS_OPENAT: usize = 56;
const SYS_CLOSE: usize = 57;
const SYS_IOCTL: usize = 29;
const SYS_EXIT: usize = 93;
const SYS_NANOSLEEP: usize = 101;
const SYS_CLONE: usize = 220;
const SYS_EXECVE: usize = 221;
const SYS_GETTIMEOFDAY: usize = 169;
const SYS_CLOCK_GETTIME: usize = 113;
const CLOCK_MONOTONIC: i32 = 1;

/// 单调时钟（µs）：不受 RTC 就绪/墙钟跳变影响。动画/超时一律用它 ——
/// 墙钟在 RTC 就绪前后会跳变（GUI 实测：渐亮 T0 记跳变后墙钟、flip 的
/// now 仍是旧值 → progress 的 now<=t0 → α 永久 0 → 整屏黑）。
fn mono_us() -> u64 {
    now_us()
}
const SYS_MMAP: usize = 222;
const SYS_WAIT4: usize = 260;
const SYS_SETUID: usize = 146;
/// per-app UID 基址（Android 惯例：应用 UID 从 10000 起）。launcher 以 root
/// 运行，fork 出的应用子进程在 execve 前 setuid 到该值——应用进程从此
/// 受内核 kill 权限检查约束（非 root 不能向 launcher/init/系统服务或其它
/// 应用发信号），构成最小沙箱。
const APP_UID: usize = 10000;

// ==================== 常量 ====================

const AT_FDCWD: usize = 0xFFFF_FFFF_FFFF_FF9C; // -100
const O_RDONLY: usize = 0;
const O_WRONLY: usize = 1;
const O_RDWR: usize = 2;
const O_CREAT: usize = 0x40;
const O_TRUNC: usize = 0x200;
const O_NONBLOCK: usize = 0x800;

/// mmap 保护位与标志。
const PROT_READ: usize = 1;
const PROT_WRITE: usize = 2;
const MAP_SHARED: usize = 1;

/// FBIOGET_VSCREENINFO 请求码（与内核 devfs 约定一致）。
const FBIOGET_VSCREENINFO: usize = 0x4600;

/// FBIO_FADE_SPLASH 请求码：触发内核侧启动画面线性淡出（首帧渲染完成后调用）。
const FBIO_FADE_SPLASH: usize = 0x4601;

/// FBIO_PRESENT：提交变更矩形并请求页翻转（应用直绘 → 内核脏区域合成器）。
const FBIO_PRESENT: usize = 0x4603;

/// FBIO_SET_BRIGHTNESS：把屏幕亮度（u32，0..=100）交给内核合成器统一施加。
/// 应用只画原始像素，亮度是合成器持有的单一真值（见 compositor 亮度段）。
const FBIO_SET_BRIGHTNESS: usize = 0x4606;

/// 亮度下限（与 settings 的 `cfg::BRIGHTNESS_MIN` 一致）。
///
/// 低于 25% 时整屏乘出来基本不可读；而偏好文件若被写坏成 0，开机就是黑屏、
/// 用户没法操作恢复。控制中心的亮度滑块也按这个下限夹。
const BRIGHTNESS_MIN: u32 = 25;

/// 单帧脏矩形上限（与内核 MAX_DIRTY 一致；超限退化为整屏）。
const MAX_DIRTY: usize = 32;

/// clone 标志：SIGCHLD（标准 fork 语义）。
const SIGCHLD: usize = 17;

/// 帧缓冲设备与输入设备路径。
const FB_PATH: &str = "/dev/fb0";
const INPUT_PATH: &str = "/dev/input/event0";

/// 路径缓冲上限。
const PATH_CAP: usize = 96;

// ==================== 显示参数 ====================

/// 逻辑分辨率（与 displayd / ramfb 默认一致）。
use kunxui::pixel_buffer;
use pixel_buffer::PixelBuffer;
fn display_w() -> usize { unsafe { FB_W } }
fn display_h() -> usize { unsafe { FB_H } }
fn screen_pixels() -> usize { display_w() * display_h() }

// Cold start (including init's restart after a crash) must size the same buffers
// as a live modeset before any drawing or snapshot can index them.
fn resize_buffers() {
    unsafe {
        BACK_BUF.resize_len(screen_pixels());
        BG_BUF.resize_len(screen_pixels());
        FOLDER_DIM_BUF.resize_len(screen_pixels());
        REC_BG_BUF.resize_len(screen_pixels());
        GLASS_SB_BUF.resize_len(status_pixels());
        GLASS_DOCK_BUF.resize_len(dock_pixels());
        app_launch::resize_buffers();
        app_life::resize_buffers();
        sys_nav::set_viewport(FB_W as i32, FB_H as i32);
    }
}

fn refresh_geometry() {
    unsafe {
        if FB_FD < 0 { return; }
        if !app_life::app_active() && MOTION.phase == Phase::Idle {
            if syscall3(SYS_IOCTL, FB_FD as usize, display::RESIZE_IOCTL, 0) != 0 { return; }
        }
        let mut data = [0u8; display::INFO_BYTES];
        if syscall3(SYS_IOCTL, FB_FD as usize, display::INFO_IOCTL, data.as_mut_ptr() as usize) != 0 { return; }
        let Some(info) = display::DisplayMetrics::decode(&data) else { return; };
        if info.width as usize == FB_W && info.height as usize == FB_H { return; }
        if info.width as usize > display::MAX_WIDTH || info.height as usize > display::MAX_HEIGHT { return; }
        FB_W = info.width as usize;
        FB_H = info.height as usize;
        FB_STRIDE_PX = info.stride_bytes as usize / 4;
        resize_buffers();
        GRID_COLS = (((FB_W as i32 - 32) / CELL_W) - 2).clamp(4, 8);
        BG_KEY = (u32::MAX, u32::MAX, u32::MAX);
        GLASS_SB_KEY = (BG_KEY, false);
        GLASS_DOCK_KEY = (BG_KEY, false);
        FOLDER_DIM_OK = false;
        REC_BG_OK = false;
        for key in WGT_GLASS_KEY.iter_mut() { key.0 = BG_KEY; }
        control_center::invalidate_geometry();
        app_launch::desk_bake_reset();
        CUR_UNDER_X = -1;
        CUR_UNDER_Y = -1;
        CURSOR_X = CURSOR_X.clamp(0, FB_W as i32 - 1);
        CURSOR_Y = CURSOR_Y.clamp(0, FB_H as i32 - 1);
        layout_current();
        NEEDS_REDRAW = true;
        DIRTY_FULL = true;
        print("[launcher] resize "); print_dec(FB_W as u32); print("x");
        print_dec(FB_H as u32); print(" columns="); print_dec(GRID_COLS as u32); print("\n");
        dump_layout();
    }
}

/// 状态栏高度（顶部）。
const STATUS_H: i32 = 24;

/// 网格系统：默认 4 列 x 6 行，可切换 5 列 x 6 行。
fn grid_rows() -> i32 { ((dock_y() - STATUS_H - 24) / CELL_H).clamp(2, 6) }
const GRID_COLS_DEFAULT: i32 = 4;
/// 图标 56x56，圆角 14px（ColorOS 风格圆角矩形）。
const ICON_SIZE: i32 = 56;
/// 图标水平间距 24px / 垂直间距 20px。
const ICON_H_GAP: i32 = 24;
const ICON_V_GAP: i32 = 20;
const LABEL_H: i32 = 18;
const CELL_W: i32 = ICON_SIZE + ICON_H_GAP; // 80
const CELL_H: i32 = ICON_SIZE + LABEL_H + ICON_V_GAP; // 94

/// 底部固定 Dock（导航栏之上）。
const DOCK_H: i32 = 64;
fn dock_y() -> i32 { sys_nav::nav_y() - DOCK_H }
const DOCK_ICON: i32 = 52;
const DOCK_GAP: i32 = 22;

/// 网格顶边：状态栏与 Dock 之间垂直居中。
fn grid_y() -> i32 { STATUS_H + (dock_y() - STATUS_H - grid_rows() * CELL_H) / 2 }

fn grid_x(cols: i32) -> i32 {
    (display_w() as i32 - (cols * CELL_W - ICON_H_GAP)) / 2
}

/// 模拟点击延迟（微秒）：输入设备未就绪时的固定坐标模拟点击。
const SIM_CLICK_US: u64 = 3_000_000;

// ==================== 颜色（0x00RRGGBB，浅色主题：白色背景打底） ====================

/// 页面基底背景（纯白）。
const COLOR_BG: u32 = 0x00_FF_FF_FF;
/// 状态栏/面板浅灰底。
const COLOR_STATUS_BG: u32 = 0x00_F2_F4_F8;
/// 彩色表面（强调绿/危险红玻璃、深色压暗层）上的文字保持白色。
const COLOR_TEXT: u32 = 0x00_FF_FF_FF;
/// 主文字：白底/浅玻璃上的深色文字。
const COLOR_TEXT_MAIN: u32 = 0x00_1A_1C_22;
/// 次要/弱化文字。
const COLOR_TEXT_DIM: u32 = 0x00_6B_72_80;
/// 卡片/按钮描边。
const COLOR_BORDER: u32 = 0x00_D9_DE_E6;
/// 分割线。
const COLOR_DIVIDER: u32 = 0x00_E5_E9_F0;
const COLOR_ICON_BORDER: u32 = 0x00_FF_FF_FF;
const COLOR_PANEL: u32 = 0x00_FF_FF_FF;
const COLOR_PANEL_ROW: u32 = 0x00_F7_F8_FA;
const COLOR_ACCENT: u32 = 0x00_5B_63_D9;
const COLOR_WARN: u32 = 0x00_E7_4C_3C;
const COLOR_DIM: u32 = 0x00_6B_72_80;
const COLOR_FOLDER: u32 = 0x00_E8_A0_2D;

/// 浅色磨砂玻璃（launcher 本地自定义样式）：白色着色 + 浅灰描边，
/// 替代自绘深色玻璃（如"通话中"横幅）。
const GLASS_FROST: GlassStyle = GlassStyle {
    tint: 0x00_FF_FF_FF,
    alpha: 225,
    spec: 60,
    sheen: 18,
    border: 0x00_D9_DE_E6,
    border_a: 220,
};

const THEME_PATH: &str = "/data/oobe/theme";
const LANG_PATH: &str = "/data/oobe/lang";
const WIFI_PATH: &str = "/data/oobe/wifi_enabled";
const BRIGHTNESS_PATH: &str = "/data/oobe/brightness";

// ==================== 应用表 ====================

struct App {
    key: &'static str,
    name: &'static str,
    name_zh: &'static str,
    path: &'static str,
    color: u32,
    default_on: bool,
}

impl App {
    /// 按当前语言返回显示名（默认中文，`/data/oobe/lang` 含 "zh" 或为空时用中文）。
    fn display_name(&self) -> &'static str {
        if unsafe { LANG_ZH } {
            self.name_zh
        } else {
            self.name
        }
    }
}

static APPS: [App; 21] = [
    App {
        key: "phone",
        name: "Phone",
        name_zh: "电话",
        path: "/bin/phone",
        color: 0x00_2E_86_C1,
        default_on: true,
    },
    App {
        key: "sms",
        name: "SMS",
        name_zh: "短信",
        path: "/bin/sms",
        color: 0x00_00_B9_6B,
        default_on: true,
    },
    App {
        key: "contacts",
        name: "Contacts",
        name_zh: "通讯录",
        path: "/bin/contacts",
        color: 0x00_9B_59_B6,
        default_on: true,
    },
    App {
        key: "settings",
        name: "Settings",
        name_zh: "设置",
        path: "/bin/settings",
        color: 0x00_00_B9_6B,
        default_on: true,
    },
    App {
        key: "files",
        name: "Files",
        name_zh: "文件",
        path: "/bin/files",
        color: 0x00_F1_C4_0F,
        default_on: true,
    },
    App {
        key: "browser",
        name: "Browser",
        name_zh: "浏览器",
        path: "/bin/browser",
        color: 0x00_F9_73_16,
        default_on: true,
    },
    App {
        key: "calc",
        name: "Calculator",
        name_zh: "计算器",
        path: "/bin/calculator",
        color: 0x00_EA_B3_08,
        default_on: true,
    },
    App {
        key: "calendar",
        name: "Calendar",
        name_zh: "日历",
        path: "/bin/calendar",
        color: 0x00_E7_4C_3C,
        default_on: false,
    },
    App {
        key: "camera",
        name: "Camera",
        name_zh: "相机",
        path: "/bin/camera",
        color: 0x00_34_49_5E,
        default_on: false,
    },
    App {
        key: "clock",
        name: "Clock",
        name_zh: "时钟",
        path: "/bin/clock",
        color: 0x00_5D_6D_7E,
        default_on: true,
    },
    App {
        key: "gallery",
        name: "Gallery",
        name_zh: "图库",
        path: "/bin/gallery",
        color: 0x00_AF_7A_C5,
        default_on: false,
    },
    App {
        key: "music",
        name: "Music",
        name_zh: "音乐",
        path: "/bin/music",
        color: 0x00_E6_7E_22,
        default_on: false,
    },
    App {
        key: "mail",
        name: "Mail",
        name_zh: "邮件",
        path: "/bin/mail",
        color: 0x00_29_80_B9,
        default_on: false,
    },
    App {
        key: "map",
        name: "Maps",
        name_zh: "地图",
        path: "/bin/map",
        color: 0x00_27_AE_60,
        default_on: false,
    },
    App {
        key: "weather",
        name: "Weather",
        name_zh: "天气",
        path: "/bin/weather",
        color: 0x00_5D_6D_7E,
        default_on: false,
    },
    App {
        key: "store",
        name: "Store",
        name_zh: "应用商店",
        path: "/bin/store",
        color: 0x00_7D_3C_98,
        default_on: true,
    },
    App {
        key: "terminal",
        name: "Terminal",
        name_zh: "终端",
        path: "/bin/terminal",
        color: 0x00_22_22_22,
        default_on: false,
    },
    App {
        key: "cloud",
        name: "Cloud",
        name_zh: "云服务",
        path: "/bin/cloud",
        color: 0x00_38_9F_D6,
        default_on: true,
    },
    App {
        key: "video",
        name: "Video",
        name_zh: "视频",
        path: "/bin/video",
        color: 0x00_E7_4C_3C,
        default_on: false,
    },
    App {
        key: "notes",
        name: "Notes",
        name_zh: "备忘录",
        path: "/bin/notes",
        color: 0x00_F1_C4_0F,
        default_on: false,
    },
    App {
        key: "lcapp",
        name: "LCApp",
        name_zh: "LCApp",
        path: "/bin/lcapp",
        color: 0x00_2E_CC_71,
        default_on: true,
    },
];

/// 过滤后的可见应用（桌面只显示 modules 中的、且不在 modules_removed 中的应用）。
static mut VISIBLE: [usize; 24] = [0; 24];
static mut VISIBLE_COUNT: usize = 0;

const MODULES_PATH: &str = "/data/oobe/modules";
const REMOVED_PATH: &str = "/data/oobe/modules_removed";

// ==================== 桌面模型（页 / 项 / 文件夹 / 小组件） ====================

const PAGE_COUNT: usize = 2;
const MAX_PAGE_ITEMS: usize = 24;
const FOLDER_MAX: usize = 9;
const FOLDER_ICON: i32 = 48;
const FOLDER_NAME_PX: f32 = 17.0;
const FOLDER_PANEL_W: usize = 396;
const FOLDER_PANEL_H: usize = 500;
const FOLDER_RADIUS: i32 = 24;

/// Dock 固定应用：电话、短信、浏览器、相机、设置。
const DOCK_KEYS: [&str; 5] = ["phone", "sms", "browser", "camera", "settings"];
/// 系统工具文件夹内容。
const FOLDER_KEYS: [&str; 6] = ["calculator", "clock", "files", "terminal", "cloud", "mail"];
/// 第一屏常用应用；第二屏其他应用。
const PAGE0_APPS: [&str; 6] = [
    "contacts", "calendar", "gallery", "music", "weather", "lcapp",
];
const PAGE1_APPS: [&str; 4] = ["map", "store", "video", "notes"];

/// 小组件数据文件（缺失时使用默认值）。
const WEATHER_TEMP_PATH: &str = "/data/oobe/weather_temp";
const WEATHER_COND_PATH: &str = "/data/oobe/weather_cond";
const NEXT_EVENT_PATH: &str = "/data/oobe/next_event";
const BATTERY_PATH: &str = "/data/oobe/battery";
const CHARGING_PATH: &str = "/data/oobe/charging";
const GRID_PATH: &str = "/data/oobe/grid_cols";
const FOLDER_NAME_PATH: &str = "/data/oobe/folder_name";
/// 小组件显示位掩码（桌面编辑器「小组件」卡持久化；bit0 时钟 / 1 天气 /
/// 2 日历 / 3 相册 / 4 电池，缺省全显示）。
const WIDGETS_MASK_PATH: &str = "/data/oobe/widgets_mask";

#[derive(Clone, Copy, PartialEq)]
enum ItemKind {
    App(usize),
    Folder,
    Widget(WidgetKind),
}

#[derive(Clone, Copy, PartialEq)]
enum WidgetKind {
    Clock,
    Weather,
    Calendar,
    Gallery,
    Battery,
}

#[derive(Clone, Copy)]
struct Item {
    kind: ItemKind,
}

#[derive(Clone, Copy)]
struct PageItems {
    count: usize,
    items: [Item; MAX_PAGE_ITEMS],
}

static mut PAGES: [PageItems; PAGE_COUNT] = [PageItems {
    count: 0,
    items: [Item {
        kind: ItemKind::App(0),
    }; MAX_PAGE_ITEMS],
}; PAGE_COUNT];

/// 放置结果（自动布局：按项目顺序行优先填入第一个可容纳的空位）。
#[derive(Clone, Copy)]
struct PlacedItem {
    index: usize,
    col: i32,
    row: i32,
    w: i32,
    h: i32,
    kind: ItemKind,
}

impl PlacedItem {
    const fn zero() -> PlacedItem {
        PlacedItem {
            index: 0,
            col: 0,
            row: 0,
            w: 0,
            h: 0,
            kind: ItemKind::App(0),
        }
    }
}

static mut PLACED: [PlacedItem; MAX_PAGE_ITEMS] = [PlacedItem::zero(); MAX_PAGE_ITEMS];
static mut PLACED_COUNT: usize = 0;

/// Dock 固定应用（按 DOCK_KEYS 解析，尊重 modules_removed）。
static mut DOCK_APPS: [usize; 5] = [usize::MAX; 5];
static mut DOCK_COUNT: usize = 0;

/// 系统工具文件夹内容。
static mut FOLDER_APPS: [usize; FOLDER_MAX] = [usize::MAX; FOLDER_MAX];
static mut FOLDER_COUNT: usize = 0;

// ==================== 8x8 位图字体 ====================

static FONT_DIGITS: [[u8; 8]; 10] = [
    // 0
    [0x3C, 0x42, 0x46, 0x4A, 0x52, 0x62, 0x3C, 0x00],
    // 1
    [0x08, 0x18, 0x28, 0x08, 0x08, 0x08, 0x3E, 0x00],
    // 2
    [0x3C, 0x42, 0x02, 0x0C, 0x30, 0x40, 0x7E, 0x00],
    // 3
    [0x3C, 0x42, 0x02, 0x1C, 0x02, 0x42, 0x3C, 0x00],
    // 4
    [0x0C, 0x14, 0x24, 0x44, 0x7E, 0x04, 0x04, 0x00],
    // 5
    [0x7E, 0x40, 0x7C, 0x02, 0x02, 0x42, 0x3C, 0x00],
    // 6
    [0x3C, 0x40, 0x40, 0x7C, 0x42, 0x42, 0x3C, 0x00],
    // 7
    [0x7E, 0x02, 0x04, 0x08, 0x10, 0x10, 0x10, 0x00],
    // 8
    [0x3C, 0x42, 0x42, 0x3C, 0x42, 0x42, 0x3C, 0x00],
    // 9
    [0x3C, 0x42, 0x42, 0x3E, 0x02, 0x02, 0x3C, 0x00],
];

static FONT_COLON: [u8; 8] = [0x00, 0x18, 0x18, 0x00, 0x00, 0x18, 0x18, 0x00];

static FONT_DASH: [u8; 8] = [0x00, 0x00, 0x00, 0x00, 0x7E, 0x00, 0x00, 0x00];

static FONT_SPACE: [u8; 8] = [0x00; 8];

static FONT_UPPER: [[u8; 8]; 26] = [
    // A
    [0x18, 0x24, 0x42, 0x42, 0x7E, 0x42, 0x42, 0x00],
    // B
    [0x7C, 0x42, 0x42, 0x7C, 0x42, 0x42, 0x7C, 0x00],
    // C
    [0x3C, 0x42, 0x40, 0x40, 0x40, 0x42, 0x3C, 0x00],
    // D
    [0x78, 0x44, 0x42, 0x42, 0x42, 0x44, 0x78, 0x00],
    // E
    [0x7E, 0x40, 0x40, 0x7C, 0x40, 0x40, 0x7E, 0x00],
    // F
    [0x7E, 0x40, 0x40, 0x7C, 0x40, 0x40, 0x40, 0x00],
    // G
    [0x3C, 0x42, 0x40, 0x4E, 0x42, 0x42, 0x3C, 0x00],
    // H
    [0x42, 0x42, 0x42, 0x7E, 0x42, 0x42, 0x42, 0x00],
    // I
    [0x3E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x3E, 0x00],
    // J
    [0x1E, 0x04, 0x04, 0x04, 0x04, 0x44, 0x38, 0x00],
    // K
    [0x42, 0x44, 0x48, 0x70, 0x48, 0x44, 0x42, 0x00],
    // L
    [0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x7E, 0x00],
    // M
    [0x42, 0x66, 0x5A, 0x42, 0x42, 0x42, 0x42, 0x00],
    // N
    [0x42, 0x62, 0x52, 0x4A, 0x46, 0x42, 0x42, 0x00],
    // O
    [0x3C, 0x42, 0x42, 0x42, 0x42, 0x42, 0x3C, 0x00],
    // P
    [0x7C, 0x42, 0x42, 0x7C, 0x40, 0x40, 0x40, 0x00],
    // Q
    [0x3C, 0x42, 0x42, 0x42, 0x4A, 0x44, 0x3A, 0x00],
    // R
    [0x7C, 0x42, 0x42, 0x7C, 0x48, 0x44, 0x42, 0x00],
    // S
    [0x3C, 0x42, 0x40, 0x3C, 0x02, 0x42, 0x3C, 0x00],
    // T
    [0x7F, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x00],
    // U
    [0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x3C, 0x00],
    // V
    [0x42, 0x42, 0x42, 0x42, 0x42, 0x24, 0x18, 0x00],
    // W
    [0x42, 0x42, 0x42, 0x42, 0x5A, 0x66, 0x42, 0x00],
    // X
    [0x42, 0x42, 0x24, 0x18, 0x24, 0x42, 0x42, 0x00],
    // Y
    [0x41, 0x22, 0x14, 0x08, 0x08, 0x08, 0x08, 0x00],
    // Z
    [0x7E, 0x02, 0x04, 0x08, 0x10, 0x20, 0x7E, 0x00],
];

static FONT_LOWER: [[u8; 8]; 26] = [
    // a
    [0x00, 0x00, 0x3C, 0x02, 0x3E, 0x42, 0x3E, 0x00],
    // b
    [0x40, 0x40, 0x7C, 0x42, 0x42, 0x42, 0x7C, 0x00],
    // c
    [0x00, 0x00, 0x3C, 0x42, 0x40, 0x42, 0x3C, 0x00],
    // d
    [0x02, 0x02, 0x3E, 0x42, 0x42, 0x42, 0x3E, 0x00],
    // e
    [0x00, 0x00, 0x3C, 0x42, 0x7E, 0x40, 0x3C, 0x00],
    // f
    [0x0E, 0x10, 0x10, 0x3C, 0x10, 0x10, 0x10, 0x00],
    // g
    [0x00, 0x00, 0x3E, 0x42, 0x42, 0x3E, 0x02, 0x3C],
    // h
    [0x40, 0x40, 0x7C, 0x42, 0x42, 0x42, 0x42, 0x00],
    // i
    [0x08, 0x00, 0x18, 0x08, 0x08, 0x08, 0x3E, 0x00],
    // j
    [0x04, 0x00, 0x0C, 0x04, 0x04, 0x44, 0x38, 0x00],
    // k
    [0x40, 0x40, 0x44, 0x48, 0x70, 0x48, 0x44, 0x00],
    // l
    [0x18, 0x08, 0x08, 0x08, 0x08, 0x08, 0x3E, 0x00],
    // m
    [0x00, 0x00, 0x66, 0x5A, 0x5A, 0x42, 0x42, 0x00],
    // n
    [0x00, 0x00, 0x7C, 0x42, 0x42, 0x42, 0x42, 0x00],
    // o
    [0x00, 0x00, 0x3C, 0x42, 0x42, 0x42, 0x3C, 0x00],
    // p
    [0x00, 0x00, 0x7C, 0x42, 0x42, 0x7C, 0x40, 0x40],
    // q
    [0x00, 0x00, 0x3E, 0x42, 0x42, 0x3E, 0x02, 0x02],
    // r
    [0x00, 0x00, 0x5C, 0x62, 0x40, 0x40, 0x40, 0x00],
    // s
    [0x00, 0x00, 0x3E, 0x40, 0x3C, 0x02, 0x7C, 0x00],
    // t
    [0x10, 0x10, 0x7C, 0x10, 0x10, 0x10, 0x0E, 0x00],
    // u
    [0x00, 0x00, 0x42, 0x42, 0x42, 0x42, 0x3E, 0x00],
    // v
    [0x00, 0x00, 0x42, 0x42, 0x42, 0x24, 0x18, 0x00],
    // w
    [0x00, 0x00, 0x42, 0x42, 0x5A, 0x5A, 0x24, 0x00],
    // x
    [0x00, 0x00, 0x42, 0x24, 0x18, 0x24, 0x42, 0x00],
    // y
    [0x00, 0x00, 0x42, 0x42, 0x42, 0x3E, 0x02, 0x3C],
    // z
    [0x00, 0x00, 0x7E, 0x04, 0x18, 0x20, 0x7E, 0x00],
];

fn glyph(c: u8) -> &'static [u8; 8] {
    match c {
        b'0'..=b'9' => &FONT_DIGITS[(c - b'0') as usize],
        b':' => &FONT_COLON,
        b'-' => &FONT_DASH,
        b'A'..=b'Z' => &FONT_UPPER[(c - b'A') as usize],
        b'a'..=b'z' => &FONT_LOWER[(c - b'a') as usize],
        _ => &FONT_SPACE, // 未知字符渲染为空
    }
}

// ==================== 帧缓冲与状态 ====================

/// 映射到用户空间的帧缓冲指针（由 `fb_init` 经 open/mmap /dev/fb0 建立）。
static mut FB: *mut u32 = core::ptr::null_mut();
/// 实际分辨率（默认 540x960，可被 ioctl 结果覆盖）。
static mut FB_W: usize = 540;
static mut FB_H: usize = 960;
/// 每行像素数（stride / 4）。
static mut FB_STRIDE_PX: usize = 540;

// ---- 脏区域追踪（应用直绘 → 内核脏区域合成器） ----
/// 保持打开的 /dev/fb0 fd（FBIO_PRESENT 提交脏区用）。
static mut FB_FD: isize = -1;
/// 本帧累计的脏矩形（mark_dirty 合并；超限置 FULL）。
static mut DIRTY_FULL: bool = false;
static mut DIRTY_COUNT: usize = 0;
static mut DIRTY: [(i32, i32, u32, u32); MAX_DIRTY] = [(0, 0, 0, 0); MAX_DIRTY];
/// FBIO_PRESENT 用户缓冲区（count + rects，与内核 devfs 约定布局一致）。
static mut DAMAGE_BUF: [u8; 4 + MAX_DIRTY * 16] = [0u8; 4 + MAX_DIRTY * 16];

/// 标记一个变更矩形（合并重叠；超限退化为整屏）。重绘到 BACK_BUF 后、
/// `flip` 前对每个变更区域调用；`flip` 只把这些矩形拷到显存并提交内核。
fn mark_dirty(x: i32, y: i32, w: u32, h: u32) {
    unsafe {
        if w == 0 || h == 0 || DIRTY_FULL {
            return;
        }
        for i in 0..DIRTY_COUNT {
            let d = DIRTY[i];
            if x < d.0 + d.2 as i32
                && d.0 < x + w as i32
                && y < d.1 + d.3 as i32
                && d.1 < y + h as i32
            {
                let nx = d.0.min(x);
                let ny = d.1.min(y);
                let nr = (d.0 + d.2 as i32).max(x + w as i32);
                let nb = (d.1 + d.3 as i32).max(y + h as i32);
                DIRTY[i] = (nx, ny, (nr - nx) as u32, (nb - ny) as u32);
                return;
            }
        }
        if DIRTY_COUNT >= MAX_DIRTY {
            DIRTY_FULL = true;
            return;
        }
        DIRTY[DIRTY_COUNT] = (x, y, w, h);
        DIRTY_COUNT += 1;
    }
}

/// 提交脏区并请求呈现（FBIO_PRESENT）：dirty 列表编码进 DAMAGE_BUF 后 ioctl。
fn fb_submit_present() {
    unsafe {
        if FB_FD < 0 || FB.is_null() {
            DIRTY_FULL = false;
            DIRTY_COUNT = 0;
            return;
        }
        if DIRTY_FULL || DIRTY_COUNT == 0 {
            DAMAGE_BUF[0..4].copy_from_slice(&1u32.to_le_bytes());
            DAMAGE_BUF[4..8].copy_from_slice(&0i32.to_le_bytes());
            DAMAGE_BUF[8..12].copy_from_slice(&0i32.to_le_bytes());
            DAMAGE_BUF[12..16].copy_from_slice(&(FB_W as u32).to_le_bytes());
            DAMAGE_BUF[16..20].copy_from_slice(&(FB_H as u32).to_le_bytes());
        } else {
            DAMAGE_BUF[0..4].copy_from_slice(&(DIRTY_COUNT as u32).to_le_bytes());
            for i in 0..DIRTY_COUNT {
                let d = DIRTY[i];
                let off = 4 + i * 16;
                DAMAGE_BUF[off..off + 4].copy_from_slice(&d.0.to_le_bytes());
                DAMAGE_BUF[off + 4..off + 8].copy_from_slice(&d.1.to_le_bytes());
                DAMAGE_BUF[off + 8..off + 12].copy_from_slice(&d.2.to_le_bytes());
                DAMAGE_BUF[off + 12..off + 16].copy_from_slice(&d.3.to_le_bytes());
            }
        }
        syscall3(
            SYS_IOCTL,
            FB_FD as usize,
            FBIO_PRESENT,
            DAMAGE_BUF.as_ptr() as usize,
        );
        DIRTY_FULL = false;
        DIRTY_COUNT = 0;
    }
}

/// 双缓冲 back buffer：所有绘制先写入这里，`flip()` 一次性拷贝到显存，
/// 避免逐像素直写显存导致的撕裂与闪烁。
static mut BACK_BUF: PixelBuffer = PixelBuffer::new(display::MAX_PIXELS, 540 * 960);
/// 是否需要整屏重绘（初始为 true；输入 / 窗口变化 / 手势动画时置位）。
static mut NEEDS_REDRAW: bool = true;
/// 仅状态栏失效：分钟变化时只重绘 24px 状态栏行（局部脏矩形 + flip），
/// 避免每分钟整屏重绘（背景渐变波 + 24 图标 + TTF 标签 + 毛玻璃全部重做）。
static mut STATUS_DIRTY: bool = false;
/// 上次绘制到状态栏的分钟数（用于时钟变化时触发重绘）。
static mut LAST_MINUTE: u64 = u64::MAX;

/// 来电/通话横幅（来自 rild.state）：0 = 无，1 = 来电（可点击接听），2 = 通话中。
static mut CALL_BANNER: u8 = 0;
static mut CALL_BANNER_NUM: [u8; 24] = [0; 24];
static mut CALL_BANNER_LEN: usize = 0;
static mut CALL_BANNER_POLL: u64 = 0;
/// 横幅入场起始时刻（Fluid Cloud 式从状态栏后方弹入；0 = 已入场完毕）。
static mut BANNER_T0: u64 = 0;
/// 横幅退场起始时刻（上滑收回状态栏后方 + 淡出；0 = 无退场动画）。
static mut BANNER_EXIT_T0: u64 = 0;
/// 横幅入场 260ms FastOutSlowIn / 退场 220ms EaseIn。
const BANNER_IN_US: u64 = 260_000;
const BANNER_OUT_US: u64 = 220_000;
const BANNER_H: i32 = 42;
const BANNER_Y: i32 = 34;

/// 横幅入/退场动画是否进行中（主循环保持重绘判定）。
fn banner_anim_active() -> bool {
    unsafe {
        let now = now_us();
        (CALL_BANNER != 0 && BANNER_T0 != 0 && now.saturating_sub(BANNER_T0) < BANNER_IN_US)
            || (BANNER_EXIT_T0 != 0 && now.saturating_sub(BANNER_EXIT_T0) < BANNER_OUT_US)
    }
}

/// 横幅内容与宽度（draw 与 hit 共用，避免两处文本拼装漂移）。
fn call_banner_layout() -> ([u8; 44], usize, i32) {
    unsafe {
        let num = &CALL_BANNER_NUM[..CALL_BANNER_LEN];
        let mut s = [0u8; 44];
        let (prefix, plen) = if CALL_BANNER == 1 {
            ("来电 ".as_bytes(), 6usize)
        } else {
            ("通话中 ".as_bytes(), 7usize)
        };
        s[..plen].copy_from_slice(prefix);
        let nl = num.len().min(36);
        s[plen..plen + nl].copy_from_slice(&num[..nl]);
        let total = plen + nl;
        let w = text_width(&s[..total]) + 48;
        (s, total, w)
    }
}

/// 在指定高度以指定透明度绘制横幅玻璃药丸（Fluid Cloud 胶囊语义）。
fn draw_banner_at(y: i32, alpha: u32) {
    unsafe {
        let (s, total, w) = call_banner_layout();
        let x = (display_w() as i32 - w) / 2;
        // 来电 = 强调绿玻璃（白字）；"通话中" = 浅色磨砂玻璃（深字）。
        let style = if CALL_BANNER == 1 {
            &STYLE_ACCENT
        } else {
            &GLASS_FROST
        };
        let text_col = if CALL_BANNER == 1 {
            COLOR_TEXT
        } else {
            COLOR_TEXT_MAIN
        };
        // 临时降低全局像素透明度实现整体淡入淡出（Toast 同款机制）。
        let prev = PIX_ALPHA;
        PIX_ALPHA = alpha.min(255);
        draw_glass_style(x, y, w, BANNER_H, 16, style);
        draw_text(x + 20, y + 14, &s[..total], text_col);
        if CALL_BANNER == 1 {
            draw_text(x + w - 64, y + 14, "接听".as_bytes(), COLOR_TEXT);
        }
        PIX_ALPHA = prev;
    }
}

/// 通话横幅绘制（桌面态，状态栏下方）。
///
/// 动效（ColorOS 15 流体云胶囊）：出现时从状态栏后方弹入（260ms
/// FastOutSlowIn 下滑 + 淡入），通话结束时上滑收回状态栏后方并淡出
/// （220ms EaseIn）——替代原先的瞬现/瞬消。
fn draw_call_banner() {
    unsafe {
        let now = now_us();
        if BANNER_EXIT_T0 != 0 {
            let t = now.saturating_sub(BANNER_EXIT_T0) as f32 / BANNER_OUT_US as f32;
            if t >= 1.0 {
                BANNER_EXIT_T0 = 0;
                return;
            }
            let e = Easing::EaseIn.sample(t);
            let y = BANNER_Y - (((BANNER_Y + BANNER_H + 6) as f32) * e) as i32;
            draw_banner_at(y, (255.0 * (1.0 - e)) as u32);
            return;
        }
        if CALL_BANNER == 0 {
            return;
        }
        let tin = if BANNER_T0 == 0 {
            1.0
        } else {
            (now.saturating_sub(BANNER_T0) as f32 / BANNER_IN_US as f32).min(1.0)
        };
        let e = Easing::FastOutSlowIn.sample(tin);
        let y = BANNER_Y - ((BANNER_Y + 12) as f32 * (1.0 - e)) as i32;
        draw_banner_at(y, (255.0 * e) as u32);
    }
}

// ==================== 系统健康横幅（故障告知 + 修复指引） ====================
//
// 内核 health 模块把故障事件落盘 /var/run/health.log（格式：
// `<t>ms <sev> <subsys> | <msg> | 修复: <fix>`）。launcher 桌面首帧读取，
// 非空则在状态栏下方展示琥珀色横幅：第一行「系统检测到问题：<msg>」，
// 第二行「修复：<fix>」——重大系统问题必须告知用户并给出修复方法。
//
// 通话横幅优先（同视觉位）；展示 30 秒后 400ms 淡出；无文件/为空不展示。

/// 健康横幅：0=未读取，1=展示中，2=已退场（本次开机不再出现）。
static mut HEALTH_BANNER: u8 = 0;
/// 第一条事件的 msg（NUL 截断存储）。
static mut HEALTH_MSG: [u8; 72] = [0; 72];
static mut HEALTH_MSG_LEN: usize = 0;
/// 第一条事件的修复建议。
static mut HEALTH_FIX: [u8; 108] = [0; 108];
static mut HEALTH_FIX_LEN: usize = 0;
/// 展示起始时刻（µs）。
static mut HEALTH_T0: u64 = 0;
/// 展示时长与退场淡出时长。
const HEALTH_SHOW_US: u64 = 30_000_000;
const HEALTH_FADE_US: u64 = 400_000;
/// 健康横幅高度（两行文本）。
const HEALTH_BANNER_H: i32 = 56;

/// 懒加载：首次绘制时读取 /var/run/health.log 的第一条数据行。
/// 字节子串包含判定（health_load 事件行严重级挑选用）。
fn contains_sub(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || hay.len() < needle.len() {
        return false;
    }
    hay.windows(needle.len()).any(|w| w == needle)
}

fn health_load() {
    unsafe {
        let mut buf = [0u8; 2048];
        // 按 isize 判负（读失败 -1 经 as usize 变巨大正数会穿透 n==0 守卫
        // → 切片越界 panic + init 重启成 panic 循环；GUI 冒烟实测抓到）
        let rn = read_file("/var/run/health.log", &mut buf) as isize;
        if rn <= 0 {
            HEALTH_BANNER = 2; // 无事件/读失败：不再尝试
            return;
        }
        let n = rn as usize;
        // L-6：按严重级挑选事件行（原取首行=最旧事件，INFO 级自愈事件
        // 排最前时会掩盖后面的 CRITICAL）。行格式含 ` <严重|警告|提示> `。
        let mut best: (u8, usize, usize) = (0, 0, 0); // (优先级, 行起, 行止)
        let mut pos = 0usize;
        while pos < n {
            let eol = buf[pos..n].iter().position(|&c| c == b'\n').map_or(n, |i| pos + i);
            let line = &buf[pos..eol];
            let prio = if contains_sub(line, " 严重 ".as_bytes()) {
                2
            } else if contains_sub(line, " 警告 ".as_bytes()) {
                1
            } else {
                0
            };
            if prio > best.0 {
                best = (prio, pos, eol);
            }
            pos = eol + 1;
        }
        // 仅 INFO 级事件（自愈提示）不立「检测到问题」横幅（R3-LA：
        // 原实现此时展示空问题文本）
        if best.0 == 0 {
            HEALTH_BANNER = 2;
            return;
        }
        let line = &buf[best.1..best.2];
        // 行格式：`<t>ms <sev> <subsys> | <msg> | 修复: <fix>`
        // msg：第一个 "| " 之后；fix："| 修复: " 之后（可能缺席）
        let p1 = line.iter().position(|&c| c == b'|');
        let (msg_from, fix_from) = match p1 {
            Some(i) => {
                let m0 = (i + 2).min(line.len());
                let rest = &line[m0..];
                let p2 = rest.iter().position(|&c| c == b'|');
                match p2 {
                    Some(j) => (m0, m0 + j + 1),
                    None => (m0, line.len()),
                }
            }
            None => (0, line.len()),
        };
        // msg 到第二个 | 前
        let msg_to = if fix_from < line.len() { fix_from.saturating_sub(1) } else { line.len() };
        let mlen = msg_to.saturating_sub(msg_from).min(HEALTH_MSG.len());
        HEALTH_MSG[..mlen].copy_from_slice(&line[msg_from..msg_from + mlen]);
        HEALTH_MSG_LEN = mlen;
        // fix：跳过 "| 修复: " 前缀
        let f0 = (fix_from + " 修复: ".len()).min(line.len());
        let flen = line.len().saturating_sub(f0).min(HEALTH_FIX.len());
        if flen > 0 {
            HEALTH_FIX[..flen].copy_from_slice(&line[f0..f0 + flen]);
            HEALTH_FIX_LEN = flen;
        }
        HEALTH_BANNER = 1;
        HEALTH_T0 = now_us();
    }
}

/// 健康横幅绘制（桌面态，状态栏下方；通话横幅优先）。
fn draw_health_banner() {
    unsafe {
        if HEALTH_BANNER == 0 {
            health_load();
        }
        if HEALTH_BANNER != 1 || (CALL_BANNER != 0) {
            return;
        }
        let now = now_us();
        let t = now.saturating_sub(HEALTH_T0);
        // 300ms 淡入 → 停留 → 400ms 淡出退场
        let alpha: u32 = if t < 300_000 {
            (255 * t / 300_000) as u32
        } else if t <= HEALTH_SHOW_US {
            255
        } else if t < HEALTH_SHOW_US + HEALTH_FADE_US {
            let over = t - HEALTH_SHOW_US;
            (255 * (HEALTH_FADE_US - over) / HEALTH_FADE_US) as u32
        } else {
            HEALTH_BANNER = 2;
            return;
        };
        // 两行文本：问题 + 修复建议
        let mut l1 = [0u8; 88];
        let mut n1 = 0usize;
        for &c in "系统检测到问题：".as_bytes() {
            if n1 < l1.len() { l1[n1] = c; n1 += 1; }
        }
        let ml = HEALTH_MSG_LEN.min(l1.len() - n1);
        for i in 0..ml {
            l1[n1 + i] = HEALTH_MSG[i];
        }
        n1 += ml;
        let mut l2 = [0u8; 128];
        let mut n2 = 0usize;
        for &c in "修复：".as_bytes() {
            if n2 < l2.len() { l2[n2] = c; n2 += 1; }
        }
        let fl = HEALTH_FIX_LEN.min(l2.len() - n2);
        for i in 0..fl {
            l2[n2 + i] = HEALTH_FIX[i];
        }
        n2 += fl;
        if n2 == "修复：".len() {
            // 无修复建议字段：给通用指引
            for &c in "重启设备可恢复；详情见系统健康记录".as_bytes() {
                if n2 < l2.len() { l2[n2] = c; n2 += 1; }
            }
        }
        let w1 = text_width(&l1[..n1]);
        let w2 = text_width(&l2[..n2]);
        let w = w1.max(w2) + 40;
        let x = (display_w() as i32 - w) / 2;
        let y = BANNER_Y;
        // 琥珀玻璃药丸 + 双行文本（问题=白，修复=琥珀）
        let prev = PIX_ALPHA;
        PIX_ALPHA = alpha.min(255);
        draw_glass_style(x, y, w, HEALTH_BANNER_H, 16, &GLASS_FROST);
        draw_text(x + 20, y + 10, &l1[..n1], COLOR_TEXT);
        draw_text(x + 20, y + 31, &l2[..n2], 0xFFB3_00);
        PIX_ALPHA = prev;
    }
}

/// 桌面与系统面板状态。全部采用定长数据，保持 no_std/无堆。
static mut CURRENT_PAGE: usize = 0;

// ==================== 桌面翻页动画（对标 ColorOS 17 跟手翻页） ====================
//
// PAGE_OFFSET 为当前页相对原位的水平像素偏移（右滑为正，px）：
//   - 跟手段：手指横向拖动直接驱动 PAGE_OFFSET（页界外 0.35x 橡皮筋阻尼）；
//   - 吸附段（B5）：松手后 ColorOSStandard 定时 tween 减速滑入目标位
//     （起步斜率 ≈4.5 承接松手惯性、长尾缓停）。翻页目标为 ∓屏宽，动画
//     到位的瞬间才提交 CURRENT_PAGE 并把 PAGE_OFFSET 归零 —— 页帧位置
//     全程连续（无瞬移跳变），相邻页视差也随之平滑归零。
static mut PAGE_OFFSET: f32 = 0.0;
// 吸附 tween 状态（ColorOSStandard 曲线，docs/animations.md §3.7）。
static mut PAGE_TWEEN_T0: u64 = 0;
static mut PAGE_TWEEN_FROM: f32 = 0.0;
static mut PAGE_TWEEN_TARGET: f32 = 0.0;
static mut PAGE_TWEEN_DUR: u64 = 0;
/// 吸附到位后提交的翻页方向（1 下一页 / -1 上一页；0 = 回弹，不提交）。
static mut PAGE_TWEEN_DIR: i32 = 0;
/// 吸附弹簧动画进行中。
static mut PAGE_ANIM: bool = false;
/// 跟手翻页进行中（手指未抬起）。
static mut PAGE_DRAG: bool = false;
/// 本轮触摸已进入翻页追踪（越过阈值后整轮手势保持翻页语义）。
static mut PAGE_TRACK: bool = false;

// ==================== 启动/恢复转场锚点（最近任务卡片起点） ====================
//
// 从最近任务卡片点开应用时，启动/恢复放大转场以卡片中心为起点（ColorOS 15 /
// 鸿蒙：应用从所点卡片放大进入，而非桌面图标原位）。一次性消费：被
// start_launch / resume_app_at 取走后自动清空，其余路径不受影响。
static mut LAUNCH_ANCHOR: Option<(i32, i32)> = None;

/// 设置下一次启动/恢复转场的放大起点（屏幕像素坐标）。
pub fn set_launch_anchor(x: i32, y: i32) {
    unsafe { LAUNCH_ANCHOR = Some((x, y)) }
}

/// 取走锚点（一次性；None = 用图标原位）。
pub fn take_launch_anchor() -> Option<(i32, i32)> {
    unsafe {
        let a = LAUNCH_ANCHOR;
        LAUNCH_ANCHOR = None;
        a
    }
}

static mut THEME_DARK: bool = false;
static mut WALLPAPER: usize = 0;
/// 小组件显示位掩码（bit0 时钟 bit1 天气 bit2 日历 bit3 相册 bit4 电池）。
static mut WGT_MASK: u32 = 0x1F;
static mut LANG_ZH: bool = true;
static mut WIFI_ENABLED: bool = true;
static mut BRIGHTNESS: u32 = 100;
/// 已经同步给合成器的亮度级别（`u32::MAX` = 尚未同步过）。
///
/// **亮度不再由客户端施加**：屏幕亮度是内核合成器的单一真值，launcher 只负责
/// 把「用户亮度 × 渐亮 α」推给 `FBIO_SET_BRIGHTNESS`，像素始终按原始亮度绘制。
/// 这样占位页、应用首帧与桌面走同一条施加通道，不会再有「谁烘了谁没烘」的
/// 15% 跳变；`flip()` 也就不再需要逐像素 LUT（旧实现整屏 118~141ms/帧）。
static mut BRIGHTNESS_SENT: u32 = u32::MAX;
static mut SHADE_OPEN: bool = false;
static mut EDIT_MODE: bool = false;
static mut EDIT_APP: usize = usize::MAX;

/// 编辑模式抖动重绘节流：上一次抖动帧的绘制时刻（TCG 慢宿主下整帧渲染
/// 50~150ms，60fps 追不动反而掉帧卡顿；~30fps 抖动观感无损、负载减半）。
static mut EDIT_LAST_FRAME: u64 = 0;

/// HyperOS 3 桌面编辑器：长按桌面空白处进入编辑模式并弹出底部编辑条
/// （壁纸 / 小组件 / 桌面设置），点选后弹出 OriginOS 风格选择卡。
static mut EDIT_MENU: bool = false;
static mut EDIT_MENU_T0: u64 = 0;
/// 编辑器选择卡：0 = 关闭，1 = 壁纸，2 = 小组件，3 = 桌面设置。
static mut EDIT_SHEET: u8 = 0;
static mut EDIT_SHEET_T0: u64 = 0;
/// 选择卡临时状态：壁纸序号 / 小组件显示位掩码（确认时才提交）。
static mut SHEET_WALL: usize = 0;
/// 桌面设置卡（网格 4x6/5x6）的暂存值：与壁纸卡的 SHEET_WALL 分开存，
/// 否则「打开桌面设置直接点确定」会把壁纸序号误当网格选择。
static mut SHEET_GRID: i32 = 4;
static mut SHEET_WGT_MASK: u32 = 0;
static mut SHOW_BATTERY_PERCENT: bool = false;
static mut SOUND_ENABLED: bool = true;
static mut RECENT_APP: usize = usize::MAX;
/// 最近任务面板是否打开（应用以退出码 2 退出或点击导航按钮时置位）。
static mut RECENTS_OPEN: bool = false;
/// 最近任务卡片列表（打开时重建，最多 6 个）。
static mut RECENTS_LIST: [usize; 6] = [usize::MAX; 6];
static mut RECENTS_COUNT: usize = 0;

// ==================== 最近任务动效（对标 ColorOS 15 错峰入场 / 上滑清理） ====================
//
//   - 打开：卡片按槽位错峰 30ms 上滑入场（200ms EaseOut，位移 24px）；
//   - 关闭：整体 150ms 下滑 12px + 压暗层淡出；
//   - 单卡清理：按住卡片上拖跟手，松手越过阈值后 200ms 上飞出屏，
//     其余卡片 220ms EaseOut 补位到新格位（x/y 同时插值）。
static mut RECENTS_T0: u64 = 0;
/// 关闭动画进行中（完成后才真正置 RECENTS_OPEN = false）。
static mut RECENTS_CLOSING: bool = false;
static mut RECENTS_CLOSE_T0: u64 = 0;
/// 跟手清理中的卡槽（usize::MAX = 无）与当前跟手位移（px，通常 ≤ 0）。
static mut REC_DRAG_SLOT: usize = usize::MAX;
static mut REC_DRAG_Y: i32 = 0;
/// 上飞中的卡（已从列表移除）：应用索引、起飞位置与动画起点。
static mut REC_FLY_APP: usize = usize::MAX;
static mut REC_FLY_X: i32 = 0;
static mut REC_FLY_Y: i32 = 0;
static mut REC_FLY_T0: u64 = 0;
/// 未达阈值的回弹（从 REC_BACK_FROM 回到 0，200ms EaseOut）。
static mut REC_BACK: bool = false;
static mut REC_BACK_T0: u64 = 0;
static mut REC_BACK_FROM: i32 = 0;
static mut REC_BACK_SLOT: usize = usize::MAX;
/// 补位动画：移动前各卡位置（x, y）与动画起点；被移除的旧槽位
/// （新槽位 i 的旧位置 = REC_SHIFT_FROM[i]（i < 移除槽）或 [i+1]）。
static mut REC_SHIFT_T0: u64 = 0;
static mut REC_SHIFT_FROM: [(i32, i32); 6] = [(0, 0); 6];
static mut REC_REMOVED_SLOT: usize = usize::MAX;

/// Toast 与触摸涟漪均由主循环按时间自动失效。
static mut TOAST: &'static [u8] = b"";
static mut TOAST_UNTIL: u64 = 0;
/// Toast 出现时刻（入场动画 180ms：底部上滑 16px + 淡入）。
static mut TOAST_T0: u64 = 0;

// ==================== 音量 HUD（P0-4） ====================
// 音量键弹出玻璃药丸：缩放 0.9→1.0 + 淡入 200ms LinearOutSlowIn，
// 2s 后 150ms 淡出；进度条长度弹簧跟随（responsive ζ≈0.86，速度接续）。
static mut VOL_HUD_T0: u64 = 0;
static mut VOL_HUD_LAST: u64 = 0;
static mut VOL_HUD_SPRING: Spring = Spring::fixed();
/// 入场 200ms + 保持 2s + 淡出 150ms。
const VOL_HUD_TOTAL_US: u64 = 200_000 + 2_000_000 + 150_000;

fn vol_hud_active(now: u64) -> bool {
    unsafe { VOL_HUD_T0 != 0 && now.saturating_sub(VOL_HUD_T0) < VOL_HUD_TOTAL_US }
}

/// 音量键步进 ±10：更新并落盘，重启 HUD 计时，条目标接续弹簧。
unsafe fn volume_key_step(up: bool) {
    let v = control_center::volume_bump(if up { 10 } else { -10 });
    let now = now_us();
    // 首次（或上一轮已完全结束）显示：弹簧从当前音量值起跑；
    // 连按只改目标——条以当前速度追新值（鸿蒙 responsive 语义）。
    if VOL_HUD_T0 == 0 || now.saturating_sub(VOL_HUD_T0) > VOL_HUD_TOTAL_US {
        VOL_HUD_SPRING = Spring::ios(0.86, 0.0);
        VOL_HUD_SPRING.pos = v as f32;
        VOL_HUD_SPRING.vel = 0.0;
    }
    VOL_HUD_SPRING.target = v as f32;
    VOL_HUD_T0 = now;
    VOL_HUD_LAST = now;
}
static mut RIPPLE_X: i32 = 0;
static mut RIPPLE_Y: i32 = 0;
static mut RIPPLE_START: u64 = 0;
static mut RIPPLE_ACTIVE: bool = false;

/// 网格列数（默认 4，编辑模式可切换 5）。
static mut GRID_COLS: i32 = GRID_COLS_DEFAULT;
/// 时钟小组件秒级刷新 / 相册轮播。
static mut LAST_SECOND: u64 = u64::MAX;
static mut GALLERY_TICK: usize = 0;

/// 文件夹状态。
#[derive(Clone, Copy, PartialEq)]
enum FolderPhase {
    Closed,
    Opening,
    Open,
    Closing,
}
static mut FOLDER_PHASE: FolderPhase = FolderPhase::Closed;
static mut FOLDER_ANIM: Spring = Spring::fixed();
static mut FOLDER_LAST_T: u64 = 0;
static mut FOLDER_ANCHOR_X: i32 = 0;
static mut FOLDER_ANCHOR_Y: i32 = 0;
static mut FOLDER_TILE_DIRTY: bool = false;
/// 文件夹关闭动画结束后要启动的应用（从文件夹内点击时设置）。
static mut FOLDER_LAUNCH: usize = usize::MAX;

/// 文件夹重命名面板。
static mut RENAME_OPEN: bool = false;
static mut RENAME_BUF: [u8; 24] = [0; 24];
static mut RENAME_LEN: usize = 0;
static mut FOLDER_NAME: [u8; 24] = [0; 24];
static mut FOLDER_NAME_LEN: usize = 0;

/// 编辑模式拖拽。
static mut DRAG_ACTIVE: bool = false;
static mut DRAG_MOVED: bool = false;
static mut DRAG_ITEM: usize = usize::MAX;
static mut DRAG_APP: usize = usize::MAX;
static mut DRAG_X: i32 = 0;
static mut DRAG_Y: i32 = 0;

/// 鼠标长按（进入编辑模式）。
static mut MOUSE_PRESS_US: u64 = 0;
static mut MOUSE_LONG: bool = false;

// ==================== 锁屏 ====================
//
// OOBE 已保存安全配置（security_type / security_hash / duress_hash /
// duress_action，见 apps/oobe save_security），但此前没有任何模块消费它。
// 本模块实现系统锁屏：启动时按安全配置自动上锁、快捷面板「锁屏」按钮手动
// 上锁、云服务远程锁定（/data/oobe/locked=1）即时上锁；解锁支持滑动
// （无安全）、PIN、3x3 图案、密码四种方式，全部与 OOBE 的 FNV-1a 哈希比对。

const SECURITY_TYPE_PATH: &str = "/data/oobe/security_type";
const SECURITY_HASH_PATH: &str = "/data/oobe/security_hash";
const DURESS_HASH_PATH: &str = "/data/oobe/duress_hash";
const DURESS_ACTION_PATH: &str = "/data/oobe/duress_action";
const LOCKED_PATH: &str = "/data/oobe/locked";

/// 锁屏安全类型：0=无（滑动解锁），1=PIN，2=图案，3=密码。
static mut LOCK_SEC_TYPE: u8 = 0;
/// 系统是否处于锁屏状态。
static mut LOCKED: bool = false;

// ==================== 锁屏转场动画（对标 ColorOS 15 上滑解锁） ====================
//
// 锁屏整层（渐变底 + 内容）作为一个「层」平移：解锁时从当前位置上滑出屏
// （-屏高），露出下方桌面；锁定时反向下滑入位。滑动解锁支持跟手：
// 手指拖动直接驱动 LOCK_LAYER_OFF，松手按位移/速度结算。
#[derive(Clone, Copy, PartialEq)]
enum LockPhase {
    /// 静止（锁定态静态渲染 / 已解锁）。
    None,
    /// 解锁中：锁屏层上滑出屏，完成后 LOCKED = false。
    Unlocking,
    /// 锁定中：锁屏层从 -屏高 下滑入位，完成后接管渲染。
    Locking,
    /// 上滑跟手未达阈值的回弹（回 0）。
    Rebound,
}
static mut LOCK_PHASE: LockPhase = LockPhase::None;
static mut LOCK_T0: u64 = 0;
/// 锁屏层当前垂直偏移（px，≤ 0；0 = 完整覆盖屏幕）。
static mut LOCK_LAYER_OFF: f32 = 0.0;
/// 转场起点偏移（Unlocking 从跟手位置起滑 / Rebound 起点）。
static mut LOCK_FROM: f32 = 0.0;
/// 滑动解锁跟手进行中。
static mut LOCK_DRAG: bool = false;
/// 胁迫动作：0=fake_system（伪解锁），1=wipe（清除数据），2=alert（提示上报）。
static mut LOCK_DURESS_ACTION: u8 = 0;
/// 已保存的 security_hash / duress_hash（8 字节小写 ASCII hex）。
static mut SEC_HASH: [u8; 8] = [0; 8];
static mut DURESS_HASH: [u8; 8] = [0; 8];
/// 已输入的 PIN/密码（最多 16 位）。
static mut LOCK_INPUT: [u8; 16] = [0; 16];
static mut LOCK_INPUT_LEN: usize = 0;
/// 图案模式已选中的点序列（1..=9）。
static mut LOCK_PATTERN: [u8; 9] = [0; 9];
static mut LOCK_PATTERN_LEN: usize = 0;
/// 解锁失败提示剩余重绘帧数（>0 时锁屏界面显示红字提示）。
static mut LOCK_FAIL_TICKS: u32 = 0;
/// 锁屏时钟分钟（分钟变化时重绘）。
static mut LOCK_MINUTE: u64 = u64::MAX;
/// 分钟切换转场：上一时刻文本 / 已落位显示的文本 / 转场起点（MAX = 无转场）。
static mut LOCK_PREV_HHMM: [u8; 5] = *b"00:00";
static mut LOCK_SHOWN_HHMM: [u8; 5] = *b"00:00";
static mut LOCK_MIN_T0: u64 = u64::MAX;

// ==================== 系统调用封装 ====================

use kunxrt::syscall::syscall1;

use kunxrt::syscall::syscall2;

use kunxrt::syscall::syscall3;

use kunxrt::syscall::syscall4;

use kunxrt::syscall::syscall6;

// ==================== 基础 I/O ====================

unsafe fn write_fd(fd: usize, buf: &[u8]) -> usize {
    syscall3(SYS_WRITE, fd, buf.as_ptr() as usize, buf.len())
}

fn print(s: &str) {
    unsafe {
        write_fd(1, s.as_bytes());
    }
}

/// 单次 `write` 输出一整行的行缓冲。
///
/// 布局行（`tile` / `folder-app` / `dock`）会被宿主测试脚本按正则解析，
/// 而多段 `print` 之间是一个真实的抢占窗口：实测出现过
/// `[launcher] folder-app file` 被另一进程的 `[vfs] open 失败 …` 插空、
/// 尾部 `s cx=270 cy=314` 丢失，脚本解析不到坐标后**静默跳过**该应用，
/// 表现为「这个应用起不来」。行内不允许分段写。
struct LineBuf {
    buf: [u8; 96],
    len: usize,
}

impl LineBuf {
    fn new() -> Self {
        Self { buf: [0; 96], len: 0 }
    }

    fn push(&mut self, s: &str) {
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
    }

    fn push_dec(&mut self, mut v: u32) {
        if v == 0 {
            return self.push("0");
        }
        let mut tmp = [0u8; 10];
        let mut i = tmp.len();
        while v > 0 {
            i -= 1;
            tmp[i] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        // tmp[i..] 是 ASCII 数字，可安全视作 UTF-8
        let s = core::str::from_utf8(&tmp[i..]).unwrap_or("");
        self.push(s);
    }

    fn flush(&self) {
        unsafe {
            write_fd(1, &self.buf[..self.len]);
        }
    }
}

fn print_dec(mut v: u32) {
    if v == 0 {
        print("0");
        return;
    }
    let mut buf = [0u8; 12];
    let mut i = buf.len();
    while v > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    unsafe {
        write_fd(1, &buf[i..]);
    }
}

fn sleep_ms(ms: usize) {
    sleep_us(ms as u64 * 1_000);
}

/// 微秒级睡眠：内核精确睡眠（sleep_until 登记后重编程硬件定时器，
/// 2026-10-18）生效后帧循环节距不再被 10ms 调度 tick 量化。
fn sleep_us(us: u64) {
    let mut req = [0u8; 16];
    let sec = us / 1_000_000;
    let nsec = (us % 1_000_000) * 1_000;
    req[..8].copy_from_slice(&sec.to_le_bytes());
    req[8..].copy_from_slice(&nsec.to_le_bytes());
    unsafe {
        syscall2(SYS_NANOSLEEP, req.as_ptr() as usize, 0);
    }
}

unsafe fn exit(code: usize) -> ! {
    syscall1(SYS_EXIT, code);
    loop {}
}

/// 当前时间（微秒，自启动）。
/// 计时/动画时钟（µs）：**单调钟**。全 launcher 的动画 T0/超时/时长判定
/// 一律用它 —— 墙钟在 RTC 就绪前后会跳变（GUI 实测曾致渐亮把「时间倒流」
/// 判成永久 0 进度 → 整屏黑）。墙钟显示（时钟/日历）用 [`wall_us`]。
fn now_us() -> u64 {
    let mut tv = [0u8; 16];
    unsafe {
        syscall3(SYS_CLOCK_GETTIME, CLOCK_MONOTONIC as usize, tv.as_mut_ptr() as usize, 0);
    }
    let sec = u64::from_le_bytes([tv[0], tv[1], tv[2], tv[3], tv[4], tv[5], tv[6], tv[7]]);
    let nsec = u64::from_le_bytes([tv[8], tv[9], tv[10], tv[11], tv[12], tv[13], tv[14], tv[15]]);
    sec * 1_000_000 + nsec / 1_000
}

/// 墙钟（µs）：仅用于时钟/日历等真实时间**显示**，绝不做时间差判定。
fn wall_us() -> u64 {
    let mut tv = [0u8; 16];
    unsafe {
        syscall2(SYS_GETTIMEOFDAY, tv.as_mut_ptr() as usize, 0);
    }
    let sec = u64::from_le_bytes([tv[0], tv[1], tv[2], tv[3], tv[4], tv[5], tv[6], tv[7]]);
    let usec =
        u64::from_le_bytes([tv[8], tv[9], tv[10], tv[11], tv[12], tv[13], tv[14], tv[15]]);
    sec * 1_000_000 + usec
}

// ==================== 文件操作 ====================

static mut PATH_BUF: [u8; 128] = [0u8; 128];

unsafe fn open(path: &str, flags: usize) -> isize {
    let n = path.len().min(PATH_BUF.len() - 1);
    PATH_BUF[..n].copy_from_slice(&path.as_bytes()[..n]);
    PATH_BUF[n] = 0;
    syscall3(SYS_OPENAT, AT_FDCWD, PATH_BUF.as_ptr() as usize, flags) as isize
}

// ==================== 模块过滤 ====================

/// 读取整个文件到 buf，返回长度；失败返回 -1。
unsafe fn read_file(path: &str, buf: &mut [u8]) -> isize {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return -1;
    }
    let mut total = 0usize;
    while total < buf.len() {
        let n = syscall3(
            SYS_READ,
            fd as usize,
            buf.as_mut_ptr().add(total) as usize,
            buf.len() - total,
        ) as isize;
        if n <= 0 {
            break;
        }
        total += n as usize;
    }
    syscall1(SYS_CLOSE, fd as usize);
    total as isize
}

/// 轮询 rild.state 的来电/通话状态（每 200ms），变化时置重绘。
fn poll_rild_banner() {
    unsafe {
        if CALL_BANNER_POLL != 0 && now_us().saturating_sub(CALL_BANNER_POLL) < 200_000 {
            return;
        }
        CALL_BANNER_POLL = now_us();
    }
    let mut buf = [0u8; 384];
    let n = unsafe { read_file("/var/run/rild.state", &mut buf) };
    if n <= 0 {
        unsafe {
            // 横幅在屏 → 播放退场（上滑收回 + 淡出）而非瞬消。
            if CALL_BANNER != 0 {
                BANNER_EXIT_T0 = now_us();
            }
            CALL_BANNER = 0;
        }
        return;
    }
    let n = n as usize;
    let mut call: u8 = 0;
    let mut num = [0u8; 24];
    let mut num_len = 0usize;
    let mut start = 0usize;
    while start < n {
        let end = match buf[start..n].iter().position(|&b| b == b'\n') {
            Some(x) => start + x,
            None => n,
        };
        let line = &buf[start..end];
        if line.starts_with(b"CALL:") {
            let v = &line[5..];
            call = if v == b"RINGING" {
                1
            } else if v == b"ACTIVE" {
                2
            } else {
                0
            };
        } else if line.starts_with(b"NUM:") {
            num_len = (line.len() - 4).min(num.len());
            num[..num_len].copy_from_slice(&line[4..4 + num_len]);
        }
        start = end + 1;
    }
    unsafe {
        let changed = call != CALL_BANNER
            || (call != 0
                && (num_len != CALL_BANNER_LEN
                    || num[..num_len] != CALL_BANNER_NUM[..CALL_BANNER_LEN]));
        if changed {
            // 出现（含号码变化）→ 重播入场；消失 → 退场动画。
            if call != 0 {
                if CALL_BANNER == 0 {
                    BANNER_T0 = now_us();
                }
                BANNER_EXIT_T0 = 0;
            } else if CALL_BANNER != 0 {
                BANNER_EXIT_T0 = now_us();
            }
            CALL_BANNER = call;
            CALL_BANNER_NUM = num;
            CALL_BANNER_LEN = num_len;
            NEEDS_REDRAW = true;
        }
    }
}

/// 通话横幅点击区域（退场动画期间不可点击）。
fn call_banner_hit(x: i32, y: i32) -> bool {
    unsafe {
        if CALL_BANNER == 0 || BANNER_EXIT_T0 != 0 {
            return false;
        }
        let (_s, _total, w) = call_banner_layout();
        let bx = (display_w() as i32 - w) / 2;
        x >= bx && x < bx + w && y >= BANNER_Y && y < BANNER_Y + BANNER_H
    }
}

unsafe fn write_file(path: &str, data: &[u8]) -> bool {
    let fd = open(path, O_WRONLY | O_CREAT | O_TRUNC);
    if fd < 0 {
        return false;
    }
    let n = write_fd(fd as usize, data);
    syscall1(SYS_CLOSE, fd as usize);
    n == data.len()
}

fn bytes_contains(data: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || data.len() < needle.len() {
        return false;
    }
    for i in 0..=data.len() - needle.len() {
        if data[i..i + needle.len()]
            .iter()
            .zip(needle)
            .all(|(a, b)| a == b)
        {
            return true;
        }
    }
    false
}

/// 小组件数值的 1s TTL 缓存：第二页动画（翻页/最近任务/文件夹）与锁屏
/// 充电动效期间小组件每帧重绘，此前每帧 2-3 次 open/read/close。
static mut WGT_CACHE_VAL: [u32; 4] = [0; 4];
static mut WGT_CACHE_EXP: [u64; 4] = [0; 4];

fn read_number_cached(slot: usize, path: &str, fallback: u32) -> u32 {
    unsafe {
        let now = now_us();
        if now < WGT_CACHE_EXP[slot] {
            return WGT_CACHE_VAL[slot];
        }
        let v = read_number(path, fallback);
        WGT_CACHE_VAL[slot] = v;
        WGT_CACHE_EXP[slot] = now + 1_000_000;
        v
    }
}

fn read_number(path: &str, fallback: u32) -> u32 {
    let mut buf = [0u8; 8];
    let n = unsafe { read_file(path, &mut buf) };
    if n <= 0 {
        return fallback;
    }
    let mut value = 0u32;
    let mut seen = false;
    for &c in &buf[..n as usize] {
        if c.is_ascii_digit() {
            value = value.saturating_mul(10).saturating_add((c - b'0') as u32);
            seen = true;
        } else if seen {
            break;
        }
    }
    if seen {
        value
    } else {
        fallback
    }
}

fn save_number(path: &str, value: u32) {
    // 12 字节覆盖 u32 全量程（此前 [u8;4] 靠调用方值域约定，>=10000 即回绕越界）
    let mut buf = [0u8; 12];
    let mut pos = buf.len();
    let mut v = value;
    if v == 0 {
        pos -= 1;
        buf[pos] = b'0';
    }
    while v > 0 {
        pos -= 1;
        buf[pos] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    // 写失败时给出提示（此前静默假成功："无线已开启/亮度已更新"仍会弹出）。
    let ok = unsafe { write_file(path, &buf[pos..]) };
    if !ok {
        print("[launcher] 保存编号写入失败：");
        print(path);
        print("\n");
        show_toast(txt("Failed to save settings", "设置保存失败"));
    }
}

/// OOBE 完成时预写的一体化桌面配置（"dark,w:2,zh"）：launcher 首帧单次读取，
/// 避免逐个打开 theme/lang 文件；缺失时回退到逐文件读取。
const DESKTOP_META_PATH: &str = "/data/oobe/desktop_meta";

/// 读取 OOBE 与设置页保存的外观/快捷设置。
/// 桌面深浅色：全系统固定浅色（白色背景打底），不再读取主题字段。
fn load_preferences() {
    let mut buf = [0u8; 64];
    let n = unsafe { read_file(DESKTOP_META_PATH, &mut buf) };
    if n > 0 {
        let data = &buf[..n as usize];
        unsafe {
            THEME_DARK = false;
            for wallpaper in 0..4 {
                let marker = [b'w', b':', b'0' + wallpaper as u8];
                if bytes_contains(data, &marker) {
                    WALLPAPER = wallpaper;
                }
            }
            LANG_ZH = bytes_contains(data, b"zh");
        }
    } else {
        // 降级：desktop_meta 缺失（OOBE 未跑或旧版本），逐文件读取。
        let n = unsafe { read_file(THEME_PATH, &mut buf) };
        if n > 0 {
            let data = &buf[..n as usize];
            unsafe {
                THEME_DARK = false;
                for wallpaper in 0..4 {
                    let marker = [
                        b'w',
                        b'a',
                        b'l',
                        b'l',
                        b'p',
                        b'a',
                        b'p',
                        b'e',
                        b'r',
                        b':',
                        b'0' + wallpaper as u8,
                    ];
                    if bytes_contains(data, &marker) {
                        WALLPAPER = wallpaper;
                    }
                }
            }
        }
        let n = unsafe { read_file(LANG_PATH, &mut buf) };
        if n > 0 {
            unsafe {
                LANG_ZH = bytes_contains(&buf[..n as usize], b"zh");
            }
        }
    }
    unsafe {
        WIFI_ENABLED = read_number(WIFI_PATH, 1) != 0;
        // 默认 100（全亮度）：flip 走纯 memcpy 路径而非逐像素 LUT，
        // 整屏翻转从 ~150 万次查表降到一次 2MB 拷贝（TCG 下收益显著）。
        BRIGHTNESS = read_number(BRIGHTNESS_PATH, 100).clamp(BRIGHTNESS_MIN, 100);
        GRID_COLS = if read_number(GRID_PATH, 4) == 5 { 5 } else { 4 };
        WGT_MASK = read_number(WIDGETS_MASK_PATH, 0x1F) & 0x1F;
        let n = read_file(FOLDER_NAME_PATH, &mut FOLDER_NAME);
        if n > 0 {
            FOLDER_NAME_LEN = (n as usize).min(FOLDER_NAME.len());
        }
    }
    // 控制中心开关状态（飞行/WiFi/蓝牙/蜂窝 + 音量）。
    control_center::cc_load();
}

// ==================== 锁屏（安全配置加载与解锁逻辑） ====================

/// FNV-1a 32 位哈希 → 8 字节小写 hex（与 OOBE 保存的 security_hash 一致）。
fn fnv1a_hex(data: &[u8], out: &mut [u8; 8]) {
    let mut h: u32 = 0x811c9dc5;
    for &b in data {
        h ^= b as u32;
        h = h.wrapping_mul(0x01000193);
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for i in 0..8 {
        let nib = (h >> ((7 - i) * 4)) & 0xF;
        out[i] = HEX[nib as usize];
    }
}

/// 读取 OOBE 安全配置并决定是否在启动时上锁。
fn load_security() {
    unsafe {
        let mut buf = [0u8; 16];
        let n = read_file(SECURITY_TYPE_PATH, &mut buf);
        if n > 0 {
            if bytes_contains(&buf[..n as usize], b"pattern") {
                LOCK_SEC_TYPE = 2;
            } else if bytes_contains(&buf[..n as usize], b"password") {
                LOCK_SEC_TYPE = 3;
            } else if bytes_contains(&buf[..n as usize], b"pin") {
                LOCK_SEC_TYPE = 1;
            }
        }
        let n = read_file(SECURITY_HASH_PATH, &mut buf);
        if n >= 8 {
            SEC_HASH.copy_from_slice(&buf[..8]);
            // 空密码（fnv1a("") = 811c9dc5）视为未设置安全：避免锁死后无法解锁。
            if SEC_HASH == *b"811c9dc5" {
                LOCK_SEC_TYPE = 0;
            }
        }
        let n = read_file(DURESS_HASH_PATH, &mut buf);
        if n >= 8 {
            DURESS_HASH.copy_from_slice(&buf[..8]);
        }
        let n = read_file(DURESS_ACTION_PATH, &mut buf);
        if n > 0 {
            if bytes_contains(&buf[..n as usize], b"wipe") {
                LOCK_DURESS_ACTION = 1;
            } else if bytes_contains(&buf[..n as usize], b"alert") {
                LOCK_DURESS_ACTION = 2;
            }
        }
        let n = read_file(LOCKED_PATH, &mut buf);
        let remote_locked = n > 0 && buf[0] == b'1';
        // 设置了安全方式（PIN/图案/密码）或远程锁定 → 启动即进入锁屏。
        LOCKED = LOCK_SEC_TYPE != 0 || remote_locked;
        if LOCKED {
            print("[lock] 开机即锁屏（秒=");
            print_dec(LOCK_SEC_TYPE as u32);
            print(")\n");
        }
    }
}

/// 手动锁屏（快捷面板「锁屏」按钮）。
fn lock_now() {
    unsafe {
        LOCKED = true;
        LOCK_INPUT_LEN = 0;
        LOCK_PATTERN_LEN = 0;
        LOCK_FAIL_TICKS = 0;
        SHADE_OPEN = false;
        // 锁定转场（ColorOS 风格）：锁屏整层从屏幕上方下滑入位，
        // 完成后由 lock_advance 收尾（转场期间输入已被屏蔽）。
        LOCK_FROM = -(display_h() as f32);
        LOCK_LAYER_OFF = -(display_h() as f32);
        LOCK_PHASE = LockPhase::Locking;
        LOCK_T0 = now_us();
        NEEDS_REDRAW = true;
        print("[lock] 屏幕已锁定\n");
    }
}

/// 锁屏转场/回弹推进。返回 true 表示动画进行中（需要继续重绘）。
fn lock_advance(now: u64) -> bool {
    unsafe {
        match LOCK_PHASE {
            LockPhase::None => false,
            LockPhase::Unlocking => {
                // 锁屏层上滑出屏（300ms FastOutSlowIn）。
                let t = (now.saturating_sub(LOCK_T0)) as f32 / 300_000.0;
                let e = Easing::FastOutSlowIn.sample(t.min(1.0));
                LOCK_LAYER_OFF = LOCK_FROM + (-(display_h() as f32) - LOCK_FROM) * e;
                if t >= 1.0 {
                    LOCKED = false;
                    LOCK_PHASE = LockPhase::None;
                    LOCK_LAYER_OFF = 0.0;
                    // 渐亮（B8）始终由合成器的屏幕亮度施加，解锁完成不需要
                    // 任何模式交接 —— 旧实现这里要做 flip施加↔烘焙 的切换。
                    NEEDS_REDRAW = true;
                    return false;
                }
                true
            }
            LockPhase::Locking => {
                // 锁屏层从屏幕上方下滑入位（320ms）。
                let t = (now.saturating_sub(LOCK_T0)) as f32 / 320_000.0;
                let e = Easing::FastOutSlowIn.sample(t.min(1.0));
                LOCK_LAYER_OFF = LOCK_FROM + (0.0 - LOCK_FROM) * e;
                if t >= 1.0 {
                    LOCK_PHASE = LockPhase::None;
                    LOCK_LAYER_OFF = 0.0;
                    NEEDS_REDRAW = true;
                    return false;
                }
                true
            }
            LockPhase::Rebound => {
                // 上滑跟手未达阈值的回弹（250ms）。
                let t = (now.saturating_sub(LOCK_T0)) as f32 / 250_000.0;
                let e = Easing::ColorOSStandard.sample(t.min(1.0));
                LOCK_LAYER_OFF = LOCK_FROM * (1.0 - e);
                if t >= 1.0 {
                    LOCK_PHASE = LockPhase::None;
                    LOCK_LAYER_OFF = 0.0;
                    NEEDS_REDRAW = true;
                    return false;
                }
                true
            }
        }
    }
}

/// 滑动解锁松手结算：位移越过 18% 屏高或上滑速度足够 → 解锁转场，
/// 否则从当前位置回弹到 0。
fn lock_swipe_settle(dy: i32, dur_ms: u64) {
    unsafe {
        if LOCK_PHASE != LockPhase::None {
            return;
        }
        let h = display_h() as f32;
        if !LOCK_DRAG {
            // 未进入跟手（快速轻扫直接抬起）：与跟手结算同一阈值
            // （>18% 屏高或上滑速度 >600px/s 才解锁）—— 此前任何 dy<0 的
            // 轻扫（含从键盘区起手的 30px 误触）都会直接解锁。
            let vel = if dur_ms > 0 {
                dy as f32 / dur_ms as f32 * 1000.0
            } else {
                0.0
            };
            if dy < 0 && ((-dy) as f32 > h * 0.18 || vel < -600.0) {
                LOCK_FROM = 0.0;
                unlock_success();
            }
            return;
        }
        LOCK_DRAG = false;
        let off = LOCK_LAYER_OFF;
        let vel = if dur_ms > 0 {
            dy as f32 / dur_ms as f32 * 1000.0
        } else {
            0.0
        };
        if off < -h * 0.18 || vel < -600.0 {
            LOCK_FROM = off;
            unlock_success();
        } else {
            LOCK_FROM = off;
            LOCK_PHASE = LockPhase::Rebound;
            LOCK_T0 = now_us();
            NEEDS_REDRAW = true;
        }
    }
}

/// 当前锁屏已输入内容（PIN/密码取 LOCK_INPUT，图案取 1..9 序列）的哈希。
fn lock_input_hash(out: &mut [u8; 8]) {
    unsafe {
        let mut data = [0u8; 16];
        let mut n = 0usize;
        if LOCK_SEC_TYPE == 2 {
            for i in 0..LOCK_PATTERN_LEN {
                data[n] = b'0' + LOCK_PATTERN[i];
                n += 1;
            }
        } else {
            for i in 0..LOCK_INPUT_LEN {
                data[n] = LOCK_INPUT[i];
                n += 1;
            }
        }
        fnv1a_hex(&data[..n], out);
    }
}

fn lock_input_display_len() -> usize {
    unsafe {
        if LOCK_SEC_TYPE == 2 {
            LOCK_PATTERN_LEN
        } else {
            LOCK_INPUT_LEN
        }
    }
}

/// 解锁成功：清除锁定标志、清远程锁定、重绘桌面。
// ==================== 解锁粒子迸发（ColorOS 解锁点睛动效） ====================
//
// 解锁瞬间自锁图标位置迸发 24 颗光点（径向初速 + 轻重力 + 淡出），
// 随解锁上滑转场同帧推进；无独立动画循环——渲染时按真实时间积分。

#[derive(Clone, Copy)]
struct UnlockSpark {
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    /// 剩余寿命（µs），0 = 消亡。
    life: u64,
}

static mut SPARKS: [UnlockSpark; 24] = [UnlockSpark {
    x: 0.0,
    y: 0.0,
    vx: 0.0,
    vy: 0.0,
    life: 0,
}; 24];
static mut SPARK_T0: u64 = 0;

/// 迸发总时长（µs）——不超过解锁上滑转场 300ms（转场结束锁层不再绘制，
/// 更长的寿命会被硬切成集体瞬移消失，R6-L）。
const SPARK_LIFE_US: u64 = 290_000;

/// 触发一次迸发（unlock_success 调用）。中心取锁图标位置 (W/2, 308)。
unsafe fn unlock_sparks_burst() {
    let cx = display_w() as f32 / 2.0;
    let cy = 308.0;
    // 无 sin：按黄金角均匀铺开 24 个方向，速度 120..300 px/s 分档。
    let mut ang = 0.0f32;
    for i in 0..SPARKS.len() {
        let spd = 130.0 + (i % 4) as f32 * 55.0;
        SPARKS[i] = UnlockSpark {
            x: cx,
            y: cy,
            vx: fcos(ang) * spd,
            vy: fsin(ang) * spd,
            life: SPARK_LIFE_US,
        };
        // 黄金角步进（无 π 常量：137.5° ≈ 2.39996 弧度）
        ang += 2.4f32;
    }
    SPARK_T0 = now_us();
}

/// 解锁转场中逐帧绘制粒子（dt 按真实时间积分，重力 480 px/s²）。
unsafe fn unlock_sparks_draw(now: u64) {
    let dt = now.saturating_sub(SPARK_T0);
    if dt > SPARK_LIFE_US {
        return;
    }
    let t = dt as f32 / 1_000_000.0;
    let fade = 1.0 - dt as f32 / SPARK_LIFE_US as f32;
    let alpha = (255.0 * fade) as u32;
    let pa = PIX_ALPHA;
    PIX_ALPHA = alpha;
    for s in SPARKS.iter_mut() {
        if s.life == 0 {
            continue;
        }
        let px = s.x + s.vx * t;
        let py = s.y + s.vy * t + 240.0 * t * t; // g/2 = 240
        // 逐像素 put_pixel：fill_rect 不吃 PIX_ALPHA（R6-M，淡出原无效）
        for dy in -1..2i32 {
            for dx in -1..2i32 {
                put_pixel(px as i32 + dx, py as i32 + dy, COLOR_ACCENT);
            }
        }
    }
    PIX_ALPHA = pa;
}

fn unlock_success() {
    unsafe {
        LOCK_INPUT_LEN = 0;
        LOCK_PATTERN_LEN = 0;
        LOCK_FAIL_TICKS = 0;
        write_file(LOCKED_PATH, b"0");
        print("[lock] 已解锁\n");
        // 解锁转场（ColorOS 风格）：锁屏整层从当前位置上滑出屏，露出桌面；
        // 完成后由 lock_advance 释放 LOCKED（转场期间输入已被屏蔽）。
        // 解锁渐亮（B8）：上滑露出的桌面从 0→全亮烘焙点亮（锁屏层保持原
        // 亮度，无整屏突暗）；转场结束切回 flip 施加余量。
        boot_fade_start();
        LOCK_FROM = LOCK_LAYER_OFF;
        LOCK_DRAG = false;
        LOCK_PHASE = LockPhase::Unlocking;
        LOCK_T0 = now_us();
        unlock_sparks_burst();
        NEEDS_REDRAW = true;
    }
}

/// 解锁失败：进入错误提示（3 秒后清除），并清空已输入内容。
fn unlock_fail() {
    unsafe {
        LOCK_INPUT_LEN = 0;
        LOCK_PATTERN_LEN = 0;
        LOCK_FAIL_TICKS = 180; // 60fps × 3s
        print("[lock] 口令错误\n");
        NEEDS_REDRAW = true;
    }
}

/// 胁迫 PIN/图案被输入：按 duress_action 执行（fake_system 伪解锁 /
/// wipe 清除数据 / alert 提示）。
fn duress_triggered() {
    unsafe {
        match LOCK_DURESS_ACTION {
            1 => {
                // 清除数据：删除 OOBE 配置（重启后重新走 OOBE）。
                print("[lock] 胁迫：擦除数据\n");
                let _ = write_file(LOCKED_PATH, b"0");
                unlock_success();
                show_toast(txt("Data wiped", "数据已清除"));
            }
            2 => {
                print("[lock] 胁迫：已发送求助\n");
                unlock_fail();
                show_toast(txt("Alert sent to security", "警报已上报"));
            }
            _ => {
                // fake_system：假装解锁，但桌面保持锁定。
                print("[lock] 胁迫：伪装系统\n");
                LOCK_INPUT_LEN = 0;
                LOCK_PATTERN_LEN = 0;
                show_toast(txt("System is busy", "系统繁忙，请稍候"));
                NEEDS_REDRAW = true;
            }
        }
    }
}

/// 校验当前输入并解锁 / 触发胁迫动作。
///
/// `force=true`（确定键 / 图案松手 / 输入达上限）时不匹配立即失败；
/// 否则只做「哈希匹配即解锁」的增量校验，允许任意长度的 PIN/密码继续输入
/// —— 此前 PIN 输满 4 位即判失败，会把 OOBE 设置的 6 位及以上密码误判为
/// 错误（输到第 4 位就被清空重来，表现为「填进去提示密码错误」）。
fn lock_try_unlock(force: bool) {
    unsafe {
        if lock_input_display_len() == 0 {
            return;
        }
        let mut h = [0u8; 8];
        lock_input_hash(&mut h);
        // 胁迫 PIN（duress_hash）优先于正常密码。
        if DURESS_HASH != [0; 8] && h == DURESS_HASH {
            duress_triggered();
            return;
        }
        if h == SEC_HASH {
            unlock_success();
            return;
        }
        if force {
            unlock_fail();
        }
    }
}

fn page_count() -> usize {
    PAGE_COUNT
}

/// Toast 文本按 420px 最大宽度折行，返回各行字节区间与行数（最多 3 行，
/// 超出截断）。折行点取「加入本字符即超宽」的字符前，UTF-8 边界天然保持。
fn toast_wrap(text: &[u8]) -> ([(usize, usize); 3], usize) {
    let mut lines = [(0usize, 0usize); 3];
    let mut n = 0usize;
    let mut start = 0usize;
    let mut w = 0i32;
    let mut i = 0usize;
    while i < text.len() {
        let (cp, step) = ttf_text::font_render::utf8_next(text, i);
        let aw = if ttf_text::font_render::font_ready() {
            ttf_text::font_render::advance(cp, ttf_text::font_render::FONT_PX)
        } else {
            bitmap_advance(cp, ttf_text::font_render::FONT_PX as i32)
        };
        if w + aw > 420 && i > start {
            lines[n] = (start, i);
            n += 1;
            if n == 3 {
                return (lines, n);
            }
            start = i;
            w = 0;
        }
        w += aw;
        i += step;
    }
    lines[n] = (start, text.len());
    (lines, n + 1)
}

fn show_toast(text: &'static [u8]) {
    unsafe {
        TOAST = text;
        TOAST_T0 = now_us();
        // 保持期按折行数延长：单行 1.67s（与旧行为一致），每多一行 +0.6s；
        // 入场 180ms / 退场 150ms 动画窗口不变。
        let (_, lines) = toast_wrap(text);
        let hold = 1_670_000u64 + (lines as u64 - 1) * 600_000;
        TOAST_UNTIL = TOAST_T0 + 180_000 + hold + 150_000;
        NEEDS_REDRAW = true;
    }
}

/// Toast 是否处于入场（180ms）/退场（150ms）动画窗口。
///
/// 保持期画面静止（PIX_ALPHA=255 零混合），此前主循环把 `TOAST_UNTIL > now`
/// 整体当动画源 —— 一条 2s 的 Toast 触发 2s × 60fps 的整屏重绘
/// （TCG 下每帧 50~150ms，桌面全程卡顿）。只在动画窗口重绘。
fn toast_anim_active(now: u64) -> bool {
    unsafe {
        TOAST_UNTIL > now
            && (now.saturating_sub(TOAST_T0) < 180_000
                || TOAST_UNTIL.saturating_sub(now) < 150_000)
            // 过期后 16ms 内再补一帧：退场末帧 alpha 最低仍 ~13（8ms 轮询），
            // 不补帧则淡出残影在局部刷新路径下长驻，直到下次整屏重绘。
            || (TOAST_UNTIL > 0 && now >= TOAST_UNTIL && now - TOAST_UNTIL < 16_000)
    }
}

/// 锁屏分钟切换转场（320ms）是否进行中（主循环动画期保持重绘）。
fn lock_minute_anim_active(now: u64) -> bool {
    unsafe {
        LOCKED
            && LOCK_MIN_T0 != u64::MAX
            && now.saturating_sub(LOCK_MIN_T0) < 320_000
    }
}

/// 判断逗号分隔串 `data` 是否包含 token `key`。
fn token_present(data: &[u8], key: &[u8]) -> bool {
    let mut pos = 0usize;
    while pos < data.len() {
        while pos < data.len() && is_sep(data[pos]) {
            pos += 1;
        }
        let start = pos;
        while pos < data.len() && data[pos] != b',' && !is_sep(data[pos]) {
            pos += 1;
        }
        let mut end = pos;
        while end > start && is_sep(data[end - 1]) {
            end -= 1;
        }
        if end - start == key.len() && data[start..end].iter().zip(key).all(|(a, b)| a == b) {
            return true;
        }
        while pos < data.len() && data[pos] != b',' {
            pos += 1;
        }
        if pos < data.len() {
            pos += 1;
        }
    }
    false
}

fn is_sep(c: u8) -> bool {
    c == b' ' || c == b'\t' || c == b'\r' || c == b'\n'
}

/// 读取 /data/oobe/modules 与 modules_removed，构建可见应用列表与桌面布局。
static mut MOD_BUF: [u8; 512] = [0u8; 512];
static mut REM_BUF: [u8; 512] = [0u8; 512];
static mut MOD_LEN: isize = -1;
static mut REM_LEN: isize = -1;

fn app_index_by_key(key: &str) -> Option<usize> {
    APPS.iter().position(|a| a.key == key)
}

fn app_visible(idx: usize) -> bool {
    let key = APPS[idx].key.as_bytes();
    unsafe {
        let mods_ok = if MOD_LEN > 0 {
            token_present(&MOD_BUF[..MOD_LEN as usize], key)
        } else {
            true
        };
        let not_removed = !(REM_LEN > 0 && token_present(&REM_BUF[..REM_LEN as usize], key));
        mods_ok && not_removed
    }
}

fn in_dock(idx: usize) -> bool {
    unsafe {
        for i in 0..DOCK_COUNT {
            if DOCK_APPS[i] == idx {
                return true;
            }
        }
    }
    false
}

/// 重建桌面页与系统工具文件夹内容（模块过滤后调用）。
/// 小组件按 WGT_MASK 位掩码显隐（桌面编辑器「小组件」卡管理）。
fn rebuild_pages() {
    unsafe {
        // 第一屏：时钟小组件（顶部 4x2）+ 常用应用
        PAGES[0].count = 0;
        if WGT_MASK & 1 != 0 {
            PAGES[0].items[0] = Item {
                kind: ItemKind::Widget(WidgetKind::Clock),
            };
            PAGES[0].count = 1;
        }
        for &key in PAGE0_APPS.iter() {
            if let Some(idx) = app_index_by_key(key) {
                if app_visible(idx) && !in_dock(idx) && PAGES[0].count < MAX_PAGE_ITEMS {
                    PAGES[0].items[PAGES[0].count] = Item {
                        kind: ItemKind::App(idx),
                    };
                    PAGES[0].count += 1;
                }
            }
        }
        // 第二屏：系统工具文件夹 + 小组件 + 其他应用
        PAGES[1].count = 0;
        PAGES[1].items[PAGES[1].count] = Item {
            kind: ItemKind::Folder,
        };
        PAGES[1].count += 1;
        let widgets: [(u32, WidgetKind); 4] = [
            (16, WidgetKind::Battery),
            (2, WidgetKind::Weather),
            (4, WidgetKind::Calendar),
            (8, WidgetKind::Gallery),
        ];
        for (bit, kind) in widgets {
            if WGT_MASK & bit != 0 {
                PAGES[1].items[PAGES[1].count] = Item {
                    kind: ItemKind::Widget(kind),
                };
                PAGES[1].count += 1;
            }
        }
        for &key in PAGE1_APPS.iter() {
            if let Some(idx) = app_index_by_key(key) {
                if app_visible(idx) && !in_dock(idx) && PAGES[1].count < MAX_PAGE_ITEMS {
                    PAGES[1].items[PAGES[1].count] = Item {
                        kind: ItemKind::App(idx),
                    };
                    PAGES[1].count += 1;
                }
            }
        }
        // 系统工具文件夹内容
        FOLDER_COUNT = 0;
        for &key in FOLDER_KEYS.iter() {
            if let Some(idx) = app_index_by_key(key) {
                if app_visible(idx) && FOLDER_COUNT < FOLDER_MAX {
                    FOLDER_APPS[FOLDER_COUNT] = idx;
                    FOLDER_COUNT += 1;
                }
            }
        }
    }
}

/// 冷路径诊断：启动时打印网格与 Dock 布局（应用 key + 点击中心），供宿主
/// 回归脚本按真实坐标点击 —— 模块过滤 / 网格列数变化都会让固定坐标失效。
fn dump_layout() {
    unsafe {
        for p in 0..PAGE_COUNT {
            let n = layout_page(&PAGES[p], GRID_COLS, &mut PLACED);
            for i in 0..n {
                if let ItemKind::App(idx) = PLACED[i].kind {
                    let (x, y, w, _h) = item_rect(&PLACED[i], GRID_COLS);
                    let app = &APPS[idx];
                    let mut l = LineBuf::new();
                    l.push("[launcher] tile ");
                    l.push(app.key);
                    l.push(" page=");
                    l.push_dec(p as u32);
                    l.push(" cx=");
                    l.push_dec((x + w / 2) as u32);
                    l.push(" cy=");
                    l.push_dec((y + w / 2) as u32);
                    l.push("\n");
                    l.flush();
                } else if let ItemKind::Folder = PLACED[i].kind {
                    let (x, y, w, h) = item_rect(&PLACED[i], GRID_COLS);
                    // 和其它布局行一样整行一次写出（理由见 dump_layout 上方注释）。
                    let mut l = LineBuf::new();
                    l.push("[launcher] folder tools page=");
                    l.push_dec(p as u32);
                    l.push(" cx=");
                    l.push_dec((x + w / 2) as u32);
                    l.push(" cy=");
                    l.push_dec((y + h / 2) as u32);
                    l.push("\n");
                    l.flush();
                }
            }
        }
        layout_current();
        // Use the same geometry as folder_hit so host tests follow module filtering.
        let (px, py, pw, _) = folder_panel_rect();
        let cell = FOLDER_ICON + 16;
        let ox = px + (pw - (3 * cell - 16)) / 2;
        for i in 0..FOLDER_COUNT {
            let mut l = LineBuf::new();
            l.push("[launcher] folder-app ");
            l.push(APPS[FOLDER_APPS[i]].key);
            l.push(" cx=");
            l.push_dec((ox + (i % 3) as i32 * cell + FOLDER_ICON / 2) as u32);
            l.push(" cy=");
            l.push_dec((py + 88 + (i / 3) as i32 * cell + FOLDER_ICON / 2) as u32);
            l.push("\n");
            l.flush();
        }
        for i in 0..DOCK_COUNT {
            let (dx, dy) = dock_rect(i);
            let app = &APPS[DOCK_APPS[i]];
            let mut l = LineBuf::new();
            l.push("[launcher] dock ");
            l.push(app.key);
            l.push(" cx=");
            l.push_dec((dx + DOCK_ICON / 2) as u32);
            l.push(" cy=");
            l.push_dec((dy + DOCK_ICON / 2) as u32);
            l.push("\n");
            l.flush();
        }
    }
}

fn filter_modules() {
    unsafe {
        MOD_LEN = read_file(MODULES_PATH, &mut MOD_BUF);
        REM_LEN = read_file(REMOVED_PATH, &mut REM_BUF);
        VISIBLE_COUNT = 0;
        for i in 0..APPS.len() {
            if app_visible(i) {
                VISIBLE[VISIBLE_COUNT] = i;
                VISIBLE_COUNT += 1;
            }
        }
        // 固定 Dock：电话、短信、浏览器、相机、设置（尊重 modules_removed）。
        DOCK_COUNT = 0;
        for &key in DOCK_KEYS.iter() {
            if let Some(idx) = app_index_by_key(key) {
                let removed =
                    REM_LEN > 0 && token_present(&REM_BUF[..REM_LEN as usize], key.as_bytes());
                if !removed && DOCK_COUNT < DOCK_APPS.len() {
                    DOCK_APPS[DOCK_COUNT] = idx;
                    DOCK_COUNT += 1;
                }
            }
        }
        rebuild_pages();
        dump_layout();
        print("[launcher] 已加载 ");
        print_dec(VISIBLE_COUNT as u32);
        print(" 个模块\n");
    }
}

// ==================== 帧缓冲初始化 ====================

/// 打开 /dev/fb0、查询分辨率并 mmap 到用户空间；成功返回 true。
/// 失败分支分别打印原因（open 失败带返回码 / mmap 失败带返回值），便于区分
/// "全局打开文件表耗尽（open -EMFILE 等）"与 "ENOMEM（mmap）"。
fn fb_init() -> bool {
    unsafe {
        let fd = open(FB_PATH, O_RDWR);
        if fd < 0 {
            // 负返回码 = -errno：open 侧常见 -24（EMFILE，全局打开文件表耗尽）。
            print("[launcher] open /dev/fb0 失败，ret=-");
            print_dec(fd.unsigned_abs() as u32);
            print("\n");
            return false;
        }
        // 查询分辨率（24 字节：xres/yres/xres_virtual/yres_virtual/bpp/stride）
        let mut info = [0u8; 24];
        let r = syscall3(
            SYS_IOCTL,
            fd as usize,
            FBIOGET_VSCREENINFO,
            info.as_mut_ptr() as usize,
        );
        if r == 0 {
            let w = u32::from_le_bytes([info[0], info[1], info[2], info[3]]) as usize;
            let h = u32::from_le_bytes([info[4], info[5], info[6], info[7]]) as usize;
            let stride = u32::from_le_bytes([info[20], info[21], info[22], info[23]]) as usize;
            // 合法性钳制：异常分辨率（0 / 超大）会让下方 FB_W*FB_H*4 在
            // release 下回绕成 0 → mmap 收到 len=0 恒 EINVAL（此前观测到的
            // 偶发 EINVAL 的可疑路径）。非法值一律保留默认 540x960。
            let sane = w > 0 && h > 0 && w <= display::MAX_WIDTH && h <= display::MAX_HEIGHT;
            if sane {
                FB_W = w;
                FB_H = h;
                FB_STRIDE_PX = if stride >= w * 4 { stride / 4 } else { w };
            } else {
                print("[launcher] fb0 ioctl 分辨率异常 w=");
                print_dec(w as u32);
                print(" h=");
                print_dec(h as u32);
                print("，保留默认\n");
            }
        }
        let len = display::MAX_PIXELS * 4;
        let base = syscall6(
            SYS_MMAP,
            0,
            len,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            fd as usize,
            0,
        );
        if (base as isize) < 0 {
            syscall1(SYS_CLOSE, fd as usize);
            print("[launcher] mmap /dev/fb0 失败，ret=-");
            print_dec(((base as isize).unsigned_abs()) as u32);
            print("\n");
            return false;
        }
        FB = base as *mut u32;
        // 保留 fd：FBIO_PRESENT 提交脏区依赖它（映射建立后页表已指向画布，
        // 关闭 fd 不影响 mmap，但 ioctl 需要有效 fd）。
        FB_FD = fd as isize;
        resize_buffers();
        control_center::invalidate_geometry();
        true
    }
}

/// 触发内核侧启动画面淡出：桌面首帧渲染完成后调用一次；无启动画面时内核
/// 直接返回（open/ioctl 失败也静默跳过，不阻塞启动流程）。
fn splash_fade() {
    unsafe {
        let fd = open(FB_PATH, O_RDWR);
        if fd < 0 {
            return;
        }
        syscall3(SYS_IOCTL, fd as usize, FBIO_FADE_SPLASH, 0);
        syscall1(SYS_CLOSE, fd as usize);
    }
}

// ==================== 绘制原语 ====================

/// 图标瓦片渲染模式：为 true 时 put_pixel 写入 ICON_TILE（ICON_SIZE x ICON_SIZE），
/// 用于启动动画「图标方块放大覆盖屏幕」预渲染圆角图标与编辑模式抖动。
static mut TILE_MODE: bool = false;
static mut ICON_TILE: [u32; (ICON_SIZE as usize) * (ICON_SIZE as usize)] =
    [0u32; (ICON_SIZE as usize) * (ICON_SIZE as usize)];

// ==================== 图标缓存（渐进式启动预渲染） ====================
//
// 每个应用一个 ICON_SIZE x ICON_SIZE 瓦片缓存：启动时分批构建（每批 4 个），
// 此后网格/Dock 直接 blit 缓存而非逐像素重算圆角矩形，降低整屏重绘成本。

// 图标瓦片缓存按可见应用上限（VISIBLE [usize; 24]）扩容，避免模块列表超过
// 20 个可见应用时 ICON_CACHE_READY[idx] 越界（OOBE 完成后 21 个应用 → idx=20
// PANIC）。超过 24 时走 draw_icon_at 实时绘制回退。
static mut ICON_CACHE: [[u32; (ICON_SIZE as usize) * (ICON_SIZE as usize)]; 24] =
    [[0; (ICON_SIZE as usize) * (ICON_SIZE as usize)]; 24];
static mut ICON_CACHE_READY: [bool; 24] = [false; 24];

// ==================== 文件夹面板瓦片 / 小组件毛玻璃缓冲 ====================

static mut FOLDER_TILE: [u32; FOLDER_PANEL_W * FOLDER_PANEL_H] =
    [0; FOLDER_PANEL_W * FOLDER_PANEL_H];
static mut FOLDER_ORIG: [u32; FOLDER_PANEL_W * FOLDER_PANEL_H] =
    [0; FOLDER_PANEL_W * FOLDER_PANEL_H];
/// 文件夹瓦片渲染模式：为 true 时 put_pixel 写入 FOLDER_TILE（面板原点到屏幕映射）。
static mut FOLDER_TILE_ACTIVE: bool = false;
static mut FOLDER_TILE_X: i32 = 0;
static mut FOLDER_TILE_Y: i32 = 0;

const WIDGET_SCRATCH_W: usize = 320;
const WIDGET_SCRATCH_H: usize = 160;
static mut WIDGET_SCRATCH: [u32; WIDGET_SCRATCH_W * WIDGET_SCRATCH_H] =
    [0; WIDGET_SCRATCH_W * WIDGET_SCRATCH_H];

/// 文件夹打开时全屏压暗 LUT（blend(c, 0x00050A14, 150)）。
static mut DIM_LUT: [u32; 256] = [0; 256];
static mut DIM_LUT_READY: bool = false;
/// 已压暗桌面缓存（文件夹打开期间桌面静止，整块 memcpy 替代逐像素 LUT）。
static mut FOLDER_DIM_BUF: PixelBuffer = PixelBuffer::new(display::MAX_PIXELS, 540 * 960);
static mut FOLDER_DIM_OK: bool = false;

/// 星期「周X」组合缓冲。
static mut WEEK_BUF: [u8; 6] = [0; 6];
static mut WEEK_BUF_LEN: usize = 0;

/// 桌面应用图标贴图文件缓冲（/share/app_icons.rgba，启动时读入后零拷贝
/// 借给 app_icons 模块；不放 ELF 内嵌以免超过内核 execve 缓冲上限）。
static mut ICON_FILE_BUF: [u8; app_icons::ALL_BYTES] = [0; app_icons::ALL_BYTES];

// ==================== 渐进式启动状态 ====================
//
// BOOT_ACTIVE 期间 render_frame 按 BOOT_LIMIT 增量绘制图标并叠加加载指示器；
// 完成全部批次后 BOOT_ACTIVE=false，进入常规渲染路径。

static mut BOOT_ACTIVE: bool = false;
/// 已绘制的网格槽位数（0..=BOOT_TOTAL）。
static mut BOOT_LIMIT: usize = 0;
/// 本次启动需加载的槽位总数（<= 单页 12 个）。
static mut BOOT_TOTAL: usize = 0;
/// 已构建缓存瓦片的可见应用数。
static mut BOOT_BUILT: usize = 0;

// ==================== 开机/解锁亮度渐亮（B8，ColorOS 点屏手感） ====================
//
// 桌面首帧出现时 0→全亮 alpha 渐亮（ColorOSStandard：快点亮 + 长尾收满）。
//
// 渐亮现在是**屏幕亮度的一次变化序列**，不是内容烘焙：每帧把
// `BRIGHTNESS × α` 推给合成器（`FBIO_SET_BRIGHTNESS`），由它整屏重烘焙。
// 旧实现有两条路（flip 施加 / 烘焙进 BACK_BUF）是为了让「解锁上滑露出的
// 桌面单独从暗到亮、锁屏层保持原亮度」—— 那是把屏幕亮度当成了图层属性，
// 与「亮度是全局的」相矛盾，也正是「占位页烘了、应用首帧没烘」跳变的同源
// 问题。统一交给合成器后整屏（含锁屏层、含任何前台应用）一起从暗到亮，
// 语义与真实背光一致。

/// 渐亮起始时刻（0 = 未激活；读即推进，播完自动清 0）。
static mut BOOT_FADE_T0: u64 = 0;
/// 渐亮总时长（约 400~600ms 区间取 520ms）。
const BOOT_FADE_US: u64 = 520_000;

/// 启动一次渐亮（重新触发则重置计时）。
fn boot_fade_start() {
    unsafe {
        BOOT_FADE_T0 = mono_us();
    }
}

/// 渐亮是否仍在进行（主循环低开销重组合的唤醒条件）。
fn boot_fade_active() -> bool {
    unsafe { BOOT_FADE_T0 != 0 }
}

/// 当前渐亮 α ∈ (0,1]（ColorOSStandard）；播完自动清除（读即推进）。
fn boot_fade_alpha(now: u64) -> f32 {
    unsafe {
        let t0 = BOOT_FADE_T0;
        if t0 == 0 {
            return 1.0;
        }
        // 时钟异常防御（fail-bright）：now 落到 T0 之前（墙钟跳变残留）
        // 视为渐亮已完成，绝不返回 0 把整屏压成永久黑屏。
        if now <= t0 {
            BOOT_FADE_T0 = 0;
            return 1.0;
        }
        let p = motion::progress(t0, BOOT_FADE_US, now);
        if p >= 1.0 {
            BOOT_FADE_T0 = 0;
            return 1.0;
        }
        motion::Easing::ColorOSStandard.eval(p)
    }
}

/// 当前有效屏幕亮度（0..=100，含开机/解锁渐亮 α）。
fn boot_fade_level() -> u32 {
    unsafe {
        if BOOT_FADE_T0 == 0 {
            return BRIGHTNESS;
        }
        let lvl = (BRIGHTNESS as f32 * boot_fade_alpha(mono_us()) + 0.5) as u32;
        lvl.min(BRIGHTNESS)
    }
}

/// 应用退出回到桌面时重读亮度偏好并强制重发一次。
///
/// 应用可以在前台改亮度（设置里的显示页就是这么做的，它直接推
/// `FBIO_SET_BRIGHTNESS`），此时合成器的当前级与本进程记的 `BRIGHTNESS`
/// 不一致；而 `sync_brightness()` 只在「级变了」时才发，`BRIGHTNESS_SENT`
/// 还停在旧值上，于是桌面会一直用应用留下的那个亮度。
fn reload_brightness() {
    unsafe {
        BRIGHTNESS = read_number(BRIGHTNESS_PATH, 100).clamp(BRIGHTNESS_MIN, 100);
        BRIGHTNESS_SENT = u32::MAX;
        sync_brightness();
    }
}

/// 把有效亮度推给合成器（唯一施加点）。级别没变时是一次整数比较，零成本。
///
/// `set_brightness` 内部会让整屏失效，所以本函数必须在 `flip()` 之前调用 ——
/// 随后的 present 会把 canvas 整屏重烘焙上屏，渐亮因此每帧只多一遍
/// canvas→back 拷贝（旧路径同样要在 flip 里整屏扫 LUT）。
fn sync_brightness() {
    unsafe {
        let lvl = boot_fade_level();
        if lvl == BRIGHTNESS_SENT {
            return;
        }
        BRIGHTNESS_SENT = lvl;
        let mut buf = lvl.to_le_bytes();
        syscall3(
            SYS_IOCTL,
            FB_FD as usize,
            FBIO_SET_BRIGHTNESS,
            buf.as_mut_ptr() as usize,
        );
    }
}

/// 全局像素写入透明度（255 = 不透明）。Toast 等浮层淡入淡出期间临时降低，
/// put_pixel 写 BACK_BUF 时按它做 alpha 混合，绘制完毕即恢复 255。
/// 瓦片渲染路径（图标/文件夹预渲染）不受影响（浮层不会与瓦片模式并存）。
static mut PIX_ALPHA: u32 = 255;

fn put_pixel(x: i32, y: i32, color: u32) {
    // 最高位字节可携带逐像素 alpha（烘焙图标贴图的半透明边缘），0 保持既有
    // 约定的不透明色。TILE_MODE 原样写入（保留 alpha 供旋转/缩放二次合成），
    // 屏幕与文件夹瓦片按目标现值混合。
    let a = (color >> 24) & 0xFF;
    unsafe {
        if FOLDER_TILE_ACTIVE {
            let lx = x - FOLDER_TILE_X;
            let ly = y - FOLDER_TILE_Y;
            if lx >= 0 && ly >= 0 && lx < FOLDER_PANEL_W as i32 && ly < FOLDER_PANEL_H as i32 {
                let di = ly as usize * FOLDER_PANEL_W + lx as usize;
                FOLDER_TILE[di] = if a > 0 {
                    blend(FOLDER_TILE[di], color & 0x00_FF_FF_FF, a)
                } else {
                    color
                };
            }
            return;
        }
        if TILE_MODE {
            if x >= 0 && y >= 0 && x < ICON_SIZE && y < ICON_SIZE {
                // 旧约定（顶字节 0 = 不透明）在此归一化为贴图编码
                // （0xFF 顶字节）：预乘双线性采样器把顶字节当 alpha，
                // 几何回退图标（资产缺失时）原样写入会被当成全透明 ——
                // draw_icon_rot 采到即丢弃、launch_blit 直接画黑方块。
                ICON_TILE[y as usize * ICON_SIZE as usize + x as usize] =
                    if a > 0 { color } else { 0xFF00_0000 | color };
            }
            return;
        }
        if x < 0 || y < 0 || x >= display_w() as i32 || y >= display_h() as i32 {
            return;
        }
        let idx = y as usize * display_w() + x as usize;
        BACK_BUF[idx] = if a > 0 {
            let base = blend(BACK_BUF[idx], color & 0x00_FF_FF_FF, a);
            if PIX_ALPHA >= 255 {
                base
            } else {
                blend(BACK_BUF[idx], base, PIX_ALPHA)
            }
        } else if PIX_ALPHA >= 255 {
            color
        } else {
            blend(BACK_BUF[idx], color, PIX_ALPHA)
        };
    }
}

/// 读取当前渲染目标上的像素（屏幕 BACK_BUF 或文件夹瓦片）。
fn current_pixel(x: i32, y: i32) -> u32 {
    unsafe {
        if FOLDER_TILE_ACTIVE {
            let lx = x - FOLDER_TILE_X;
            let ly = y - FOLDER_TILE_Y;
            if lx >= 0 && ly >= 0 && lx < FOLDER_PANEL_W as i32 && ly < FOLDER_PANEL_H as i32 {
                return FOLDER_TILE[ly as usize * FOLDER_PANEL_W + lx as usize];
            }
            return 0;
        }
        if x >= 0 && y >= 0 && x < display_w() as i32 && y < display_h() as i32 {
            BACK_BUF[y as usize * display_w() + x as usize]
        } else {
            0
        }
    }
}

/// 把 back buffer 的变更矩形拷贝到显存并提交呈现（脏区域直绘路径）。
///
/// 未显式调用 `mark_dirty` 时退化为整屏拷贝 + 整屏脏区（与旧行为一致）；
/// 调用过则只拷贝/提交已标记的矩形 —— 时钟/光标/通知等局部更新从 2MB
/// 整屏 memcpy 降到矩形级拷贝。
///
/// **本函数不做任何亮度处理**：亮度是内核合成器的单一真值，施加发生在
/// canvas→back 的拷贝里（见 `kunxcore::compositor` 亮度段）。
/// 显存是否归 launcher 所有。
///
/// 应用进前台（启动转场完成 / 恢复完成）后 `/dev/fb0` 归应用独占：launcher
/// 只允许在「非前台」或「恢复转场中」（应用仍 SIGSTOP，由 launcher 画放大
/// 动画帧）时写显存。
///
/// `render_frame()` 在纯前台态已经早退，但 `flip()` 曾经没有这层守卫 ——
/// 启动完成帧里 `boot_fade_active()` 仍会置 `NEEDS_REDRAW`，主循环因此
/// 走到「render_frame()（空转）+ flip()」，flip 把**停在占位页**的 BACK_BUF
/// 整屏拷进 canvas。应用首帧已经上屏、且之后不再重绘（等输入），于是屏幕
/// 永久停在紫色占位页 —— 表象「点开快启动应用，先闪一下界面随后只剩启动页」。
fn launcher_owns_fb() -> bool {
    !app_life::app_active() || app_life::in_resuming()
}

fn flip() {
    unsafe {
        FLIP_COPY_US = 0;
        FLIP_IOCTL_US = 0;
        if FB.is_null() {
            return;
        }
        // 前台应用拥有显存：launcher 的 BACK_BUF 在此态是陈旧内容（占位页 /
        // 上一屏桌面），整屏拷贝会把应用画面盖掉且没有任何后续重绘兜底。
        if !launcher_owns_fb() {
            return;
        }
        // 亮度是内核合成器的单一真值：这里只把「用户亮度 × 渐亮 α」推过去。
        // 所有像素一律按**原始亮度**写 canvas，由合成器在 canvas→back 时统一
        // 施加 —— 于是下面每条拷贝路径都是纯 memcpy，没有逐像素调制（旧实现在
        // 亮度 <100 时整屏 518400 px × 3 次查表 ≈ 118~141ms/帧）。
        sync_brightness();
        if DIRTY_COUNT == 0 && !DIRTY_FULL {
            DIRTY_FULL = true;
        }
        // Erase the old overlay before a partial/full copy, then publish content and
        // pointer together. Never back up an already drawn pointer as its own background.
        if CURSOR_DRAWN {
            let (ox, oy) = (CUR_UNDER_X, CUR_UNDER_Y);
            restore_cursor_under();
            mark_dirty(ox, oy, CUR_UW as u32, CUR_UH as u32);
        }
        // [诊断] flip 两段耗时：memcpy(BACK_BUF→FB) 与 FBIO_PRESENT。
        let tr_c0 = now_us();
        if DIRTY_FULL {
            if FB_W == display_w() && FB_H == display_h() && FB_STRIDE_PX == display_w() {
                core::ptr::copy_nonoverlapping(BACK_BUF.as_ptr(), FB, display_w() * display_h());
            } else {
                let w = FB_W.min(display_w());
                let h = FB_H.min(display_h());
                for y in 0..h {
                    core::ptr::copy_nonoverlapping(
                        BACK_BUF.as_ptr().add(y * display_w()),
                        FB.add(y * FB_STRIDE_PX),
                        w,
                    );
                }
            }
        } else {
            // 只拷贝已标记的变更矩形（行内整行拷贝，越界裁剪）
            for i in 0..DIRTY_COUNT {
                let d = DIRTY[i];
                let x0 = d.0.max(0);
                let y0 = d.1.max(0);
                // ★ 两边都要钳制：只钳 FB_W/FB_H 不够 —— 内核帧缓冲可能大于
                // BACK_BUF（display_w()×display_h()），此时矩形越出 BACK_BUF 行尾/
                // 末行，copy_nonoverlapping 静默越界读（同 app_kit flip 的修法）
                let x1 = (d.0 + d.2 as i32).min(FB_W as i32).min(display_w() as i32);
                let y1 = (d.1 + d.3 as i32).min(FB_H as i32).min(display_h() as i32);
                if x1 <= x0 || y1 <= y0 {
                    continue;
                }
                let rw = (x1 - x0) as usize;
                for y in y0..y1 {
                    core::ptr::copy_nonoverlapping(
                        BACK_BUF.as_ptr().add(y as usize * display_w() + x0 as usize),
                        FB.add(y as usize * FB_STRIDE_PX + x0 as usize),
                        rw,
                    );
                }
            }
        }
        let tr_c1 = now_us();
        if MOUSE_SEEN && !cursor_sprite::host_cursor() {
            save_cursor_under(CURSOR_X, CURSOR_Y);
            draw_cursor_fb();
            mark_dirty(CUR_UNDER_X, CUR_UNDER_Y, CUR_UW as u32, CUR_UH as u32);
        }
        let tr_p0 = now_us();
        fb_submit_present();
        let tr_p1 = now_us();
        FLIP_COPY_US = tr_c1.saturating_sub(tr_c0);
        FLIP_IOCTL_US = tr_p1.saturating_sub(tr_p0);
        // 首帧上屏：把「打开慢」拆成 字体/图标加载 与 首帧渲染 两段。
        // 必须挂在这里——桌面首帧是进入主循环前直接 render+flip 的，
        // 挂在循环里量到的是「第一次输入触发的重绘」，读数虚假。
        if !BOOT_FRAME_LOGGED && BOOT_T0 != 0 {
            BOOT_FRAME_LOGGED = true;
            print("[boot] first_frame ");
            print_dec(((now_us() - BOOT_T0) / 1000) as u32);
            print("ms\n");
        }
    }
}

fn fill_rect(x: i32, y: i32, w: i32, h: i32, color: u32) {
    if w <= 0 || h <= 0 {
        return;
    }
    // 先整体裁剪再逐行 slice::fill（编译为宽通道 memset）：导航栏/分隔条/
    // 按钮底等每帧万级 put_pixel 的逐像素边界检查降为每行一次。
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(display_w() as i32);
    let y1 = (y + h).min(display_h() as i32);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    unsafe {
        for yy in y0..y1 {
            let base = yy as usize * display_w() + x0 as usize;
            BACK_BUF[base..base + (x1 - x0) as usize].fill(color);
        }
    }
}

fn draw_rect(x: i32, y: i32, w: i32, h: i32, color: u32) {
    for dx in 0..w {
        put_pixel(x + dx, y, color);
        put_pixel(x + dx, y + h - 1, color);
    }
    for dy in 0..h {
        put_pixel(x, y + dy, color);
        put_pixel(x + w - 1, y + dy, color);
    }
}

/// 壁纸调色板（顶部渐变色、底部渐变色、棋盘强调色），按 (深色, 壁纸序号)。
fn wallpaper_palette(dark: bool, idx: usize) -> (u32, u32, u32) {
    match (dark, idx) {
        (false, 0) => glass::starlight::LIGHT,
        (false, 1) => (0x00EDF8FF, 0x00BCDCE8, 0x008ABBDD),
        (false, 2) => (0x00F7F1FF, 0x00D5CAEB, 0x00ADA0DE),
        (false, _) => (0x00F2F7FF, 0x00C9DDEB, 0x0091B5D3),
        (true, _) => (0x000D142B, 0x00283152, 0x006B69B6),
    }
}

/// 壁纸切换交叉淡化（ColorOS 换壁纸过渡）：进行中时 draw_background 把
/// 旧调色板按缓动进度向新调色板混合（行级混合，逐像素零额外开销）。
static mut WP_FADE_ACTIVE: bool = false;
static mut WP_FADE_T0: u64 = 0;
static mut WP_FADE_FROM: (u32, u32, u32) = (0, 0, 0);

/// 壁纸淡化动画是否进行中（主循环唤醒条件）。
fn wallpaper_fade_active() -> bool {
    unsafe { WP_FADE_ACTIVE }
}

/// 应用返回前台时同步偏好；壁纸/主题调色板变化则启动 300ms 交叉淡化
/// （设置应用改动外观后回桌面即时生效，无需重启 launcher）。
fn wallpaper_sync_from_prefs() {
    unsafe {
        let old = wallpaper_palette(THEME_DARK, WALLPAPER);
        load_preferences();
        let new = wallpaper_palette(THEME_DARK, WALLPAPER);
        if old != new {
            WP_FADE_FROM = old;
            WP_FADE_T0 = now_us();
            WP_FADE_ACTIVE = true;
            NEEDS_REDRAW = true;
        }
    }
}

/// 当前壁纸调色板（含切换淡入淡出的行级混合），供整屏/局部背景绘制共用。
fn wallpaper_colors() -> (u32, u32, u32) {
    unsafe {
        let (t, b, a) = wallpaper_palette(THEME_DARK, WALLPAPER);
        if !WP_FADE_ACTIVE {
            (t, b, a)
        } else {
            let p = motion::progress(WP_FADE_T0, 300_000, now_us());
            if p >= 1.0 {
                WP_FADE_ACTIVE = false;
                (t, b, a)
            } else {
                // EaseOut：前段快后段缓的调色板过渡（行级混合，零逐像素开销）。
                let e = motion::Easing::EaseOut.eval(p);
                let k = (e * 255.0) as u32;
                let (ft, fb, fa) = WP_FADE_FROM;
                (blend(ft, t, k), blend(fb, b, k), blend(fa, a, k))
            }
        }
    }
}

/// 重绘矩形区域的壁纸背景（时钟小组件每秒局部刷新用，避免整屏 2MB 重绘）。
fn draw_background_rect(x0: i32, y0: i32, rw: u32, rh: u32) {
    let key = wallpaper_colors();
    let xa = x0.max(0);
    let ya = y0.max(0);
    let xb = (x0 + rw as i32).min(display_w() as i32);
    let yb = (y0 + rh as i32).min(display_h() as i32);
    unsafe {
        // 缓存命中：按行整行 memcpy（与整屏渲染逐位一致），免去逐像素渐变
        // +波形混合（时钟小组件每秒局部刷新从此走纯拷贝）。
        if BG_KEY == key {
            for y in ya..yb {
                let src = y as usize * display_w() + xa as usize;
                core::ptr::copy_nonoverlapping(
                    BG_BUF.as_ptr().add(src),
                    BACK_BUF.as_mut_ptr().add(src),
                    (xb - xa) as usize,
                );
            }
            return;
        }
        glass::starlight::paint(&mut BACK_BUF, display_w(), display_h(),
            (xa, ya, xb - xa, yb - ya), key);
    }
}

/// 渲染后的壁纸背景缓存（52 万像素的渐变+波形逐像素计算结果）。
///
/// 文件夹/翻页/控制中心/最近任务等动画每帧都经 `draw_desktop_full` 重画整屏
/// 背景，逐像素数学是动画帧率的最大单项开销（TCG 下 50~150ms/帧）。
/// 调色板键不变时（绝大多数动画帧）直接整块 memcpy，调色板变化（换壁纸
/// 交叉淡化期间每帧键都不同）才重新渲染并更新缓存。
static mut BG_BUF: PixelBuffer = PixelBuffer::new(display::MAX_PIXELS, 540 * 960);
/// 缓存对应的调色板键（初始值不可由 blend 产出，强制首帧全量渲染）。
static mut BG_KEY: (u32, u32, u32) = (u32::MAX, u32::MAX, u32::MAX);

fn draw_background() {
    let key = wallpaper_colors();
    unsafe {
        let n = display_w() * display_h();
        if BG_KEY == key {
            BACK_BUF[..n].copy_from_slice(&BG_BUF);
            return;
        }
        glass::starlight::paint(&mut BG_BUF, display_w(), display_h(),
            (0, 0, display_w() as i32, display_h() as i32), key);
        BG_KEY = key;
        BACK_BUF[..n].copy_from_slice(&BG_BUF);
    }
}

fn blend(a: u32, b: u32, alpha: u32) -> u32 {
    let alpha = alpha.min(255);
    let inv = 255 - alpha;
    let r = (((a >> 16) & 0xFF) * inv + ((b >> 16) & 0xFF) * alpha) / 255;
    let g = (((a >> 8) & 0xFF) * inv + ((b >> 8) & 0xFF) * alpha) / 255;
    let bl = ((a & 0xFF) * inv + (b & 0xFF) * alpha) / 255;
    (r << 16) | (g << 8) | bl
}

fn avg3(a: u32, b: u32, c: u32) -> u32 {
    let r = (((a >> 16) & 0xFF) + ((b >> 16) & 0xFF) + ((c >> 16) & 0xFF)) / 3;
    let g = (((a >> 8) & 0xFF) + ((b >> 8) & 0xFF) + ((c >> 8) & 0xFF)) / 3;
    let bl = ((a & 0xFF) + (b & 0xFF) + (c & 0xFF)) / 3;
    (r << 16) | (g << 8) | bl
}

// ==================== TTF 平滑字体（cn.ttf） ====================

/// 内置点阵回退的缩放系数（8x8 ASCII / 16x16 CJK → 目标字号 px）。
fn bitmap_scale(px: i32, native: i32) -> i32 {
    let s = (px + native - 1) / native;
    if s < 1 {
        1
    } else {
        s
    }
}

/// 内置点阵回退的推进宽度（与绘制一致）。
fn bitmap_advance(cp: u32, px: i32) -> i32 {
    if cp < 0x80 {
        8 * bitmap_scale(px, 8)
    } else if cp <= 0xFFFF && cjk_font::cjk_index(cp as u16).is_some() {
        16 * bitmap_scale(px, 16)
    } else {
        if px < 16 {
            8
        } else {
            16
        }
    }
}

/// 以内置点阵字库绘制单个码点（8x8 ASCII / 16x16 CJK，按字号缩放），
/// 覆盖到当前渲染目标；点阵中也没有的码点只推进宽度、不绘制任何方块。
/// 在 QEMU TCG 下 3MB cn.ttf 的 fontdue 解析会长时间占满 CPU（同步阻塞），
/// 与 OOBE 相同的策略：桌面文本管线在 font_ready()==false 时直接走点阵，
/// 字体可后续再加载。
fn draw_bitmap_scaled(x: i32, y: i32, cp: u32, px: i32, color: u32) -> i32 {
    if cp < 0x80 {
        let g = glyph(cp as u8);
        let s = bitmap_scale(px, 8);
        for row in 0..8 {
            for col in 0..8 {
                if g[row] & (0x80u8 >> col) != 0 {
                    for sy in 0..s {
                        for sx in 0..s {
                            put_pixel(
                                x + col as i32 * s + sx as i32,
                                y + row as i32 * s + sy as i32,
                                color,
                            );
                        }
                    }
                }
            }
        }
        return 8 * s;
    }
    let idx = if cp <= 0xFFFF { cjk_font::cjk_index(cp as u16) } else { None };
    if let Some(idx) = idx {
        let base = idx * 32;
        let s = bitmap_scale(px, 16);
        for row in 0..16 {
            let b0 = cjk_font::CJK_BITMAPS[base + row * 2];
            let b1 = cjk_font::CJK_BITMAPS[base + row * 2 + 1];
            for col in 0..16 {
                let bit = if col < 8 {
                    b0 & (0x80u8 >> col)
                } else {
                    b1 & (0x80u8 >> (col - 8))
                };
                if bit != 0 {
                    for sy in 0..s {
                        for sx in 0..s {
                            put_pixel(
                                x + col as i32 * s + sx as i32,
                                y + row as i32 * s + sy as i32,
                                color,
                            );
                        }
                    }
                }
            }
        }
        return 16 * s;
    }
    if cp >= 0x80 {
        16
    } else {
        8
    }
}

/// 把单个码点以 cn.ttf 平滑字形绘制到 (x, y)（y 为字形顶部），返回推进宽度。
fn ttf_glyph(x: i32, y: i32, cp: u32, color: u32) -> i32 {
    if !ttf_text::font_render::font_ready() {
        return draw_bitmap_scaled(x, y, cp, ttf_text::font_render::FONT_PX as i32, color);
    }
    let px = ttf_text::font_render::FONT_PX;
    let ch = core::char::from_u32(cp).unwrap_or(' ');
    if let Some(g) = ttf_text::font_render::rasterize_char(ch, px) {
        let gx = x + g.xmin;
        let gy = ttf_text::font_render::glyph_draw_top(y, g.ymin, g.height, px);
        for row in 0..g.height {
            for col in 0..g.width {
                let a = g.data[row * g.width + col];
                if a != 0 {
                    let px_ = gx + col as i32;
                    let py_ = gy + row as i32;
                    // 背景必须取自当前 back buffer（BACK_BUF）而不是显存 FB：
                    // FB 是上一帧 flip 的结果，用它做 alpha 混合会把上一帧的内容
                    // 混进本帧文字，产生「鬼画符」与错位。
                    let in_b =
                        px_ >= 0 && py_ >= 0 && px_ < display_w() as i32 && py_ < display_h() as i32;
                    if in_b {
                        let bg = unsafe { BACK_BUF[py_ as usize * display_w() + px_ as usize] };
                        put_pixel(px_, py_, ttf_text::font_render::blend(bg, color, a));
                    }
                }
            }
        }
        return g.advance;
    }
    0
}

fn draw_char(x: i32, y: i32, c: u8, color: u32) {
    ttf_glyph(x, y, c as u32, color);
}

/// 绘制单个 16x16 中文字形（`idx` 为 `cjk_font::cjk_index` 返回的索引）。
fn draw_cjk(x: i32, y: i32, cp: u16, color: u32) {
    ttf_glyph(x, y, cp as u32, color);
}

fn draw_text(x: i32, y: i32, s: &[u8], color: u32) {
    let mut cx = x;
    let mut i = 0;
    while i < s.len() {
        let (cp, n) = ttf_text::font_render::utf8_next(s, i);
        cx += ttf_glyph(cx, y, cp, color);
        i += n;
    }
}

fn text_width(s: &[u8]) -> i32 {
    if !ttf_text::font_render::font_ready() {
        return bitmap_text_width(s, ttf_text::font_render::FONT_PX as i32);
    }
    ttf_text::font_render::text_width(s, ttf_text::font_render::FONT_PX)
}

/// 内置点阵回退下的整行文本宽度（与 draw_bitmap_scaled 的推进一致）。
fn bitmap_text_width(s: &[u8], px: i32) -> i32 {
    let mut w = 0i32;
    let mut i = 0;
    while i < s.len() {
        let (cp, n) = ttf_text::font_render::utf8_next(s, i);
        w += bitmap_advance(cp, px);
        i += n;
    }
    w
}

/// 指定字号绘制单个码点（背景取当前渲染目标，支持文件夹瓦片内绘制）。
fn ttf_glyph_px(x: i32, y: i32, cp: u32, px: f32, color: u32) -> i32 {
    if !ttf_text::font_render::font_ready() {
        return draw_bitmap_scaled(x, y, cp, px as i32, color);
    }
    if let Some(ch) = core::char::from_u32(cp) {
        if let Some(g) = ttf_text::font_render::rasterize_char(ch, px) {
            let gx = x + g.xmin;
            let gy = ttf_text::font_render::glyph_draw_top(y, g.ymin, g.height, px);
            for row in 0..g.height {
                for col in 0..g.width {
                    let a = g.data[row * g.width + col];
                    if a != 0 {
                        let px_ = gx + col as i32;
                        let py_ = gy + row as i32;
                        if px_ >= 0 && py_ >= 0 && px_ < display_w() as i32 && py_ < display_h() as i32
                        {
                            let bg = current_pixel(px_, py_);
                            put_pixel(px_, py_, ttf_text::font_render::blend(bg, color, a));
                        }
                    }
                }
            }
            return g.advance;
        }
    }
    0
}

fn draw_text_px(x: i32, y: i32, s: &[u8], px: f32, color: u32) {
    let mut cx = x;
    let mut i = 0;
    while i < s.len() {
        let (cp, n) = ttf_text::font_render::utf8_next(s, i);
        cx += ttf_glyph_px(cx, y, cp, px, color);
        i += n;
    }
}

fn text_width_px(s: &[u8], px: f32) -> i32 {
    ttf_text::font_render::text_width(s, px)
}

/// 单行标签：超出 max_w 截断并追加省略号。
fn draw_label_trunc(x: i32, y: i32, s: &[u8], px: f32, max_w: i32, color: u32) {
    let mut w = 0i32;
    let mut i = 0;
    let mut truncated = false;
    while i < s.len() {
        let (cp, n) = ttf_text::font_render::utf8_next(s, i);
        let a = ttf_text::font_render::advance(cp, px).max(1);
        if w + a > max_w {
            truncated = true;
            break;
        }
        w += ttf_glyph_px(x + w, y, cp, px, color);
        i += n;
    }
    if truncated {
        let mut ex = x + w;
        for _ in 0..3 {
            ex += ttf_glyph_px(ex, y, b'.' as u32, px, color);
        }
    }
}

/// 按当前语言选择文本（默认中文）。
fn txt(en: &'static str, zh: &'static str) -> &'static [u8] {
    if unsafe { LANG_ZH } {
        zh.as_bytes()
    } else {
        en.as_bytes()
    }
}

fn isqrt(n: i32) -> i32 {
    if n <= 0 {
        return 0;
    }
    let mut x = n;
    let mut y = (x + 1) / 2;
    while y < x {
        x = y;
        y = (x + n / x) / 2;
    }
    x
}

fn draw_wifi(x: i32, y: i32, color: u32) {
    let cx = x + 7;
    let cy = y + 11;
    // 底部圆点
    put_pixel(cx, cy, color);
    put_pixel(cx + 1, cy, color);
    put_pixel(cx, cy + 1, color);
    put_pixel(cx + 1, cy + 1, color);
    // 三个同心圆弧（上半个圆）
    let mut r = 3;
    while r <= 7 {
        let mut dx = -r;
        while dx <= r {
            let dy = isqrt(r * r - dx * dx);
            put_pixel(cx + dx, cy - dy, color);
            dx += 1;
        }
        r += 2;
    }
}

/// 状态栏电池（B12）：真实电量填充；充电中绿色填充 + 白色闪电呼吸
///（三角波 1.2s）；百分比数字在充电或用户开启时显示，右对齐于电池
/// 图标左侧，插电瞬间随弹簧缩放弹跳入场（0.4→1.0，ζ=0.6 过冲回弹）。
fn draw_battery(x: i32, y: i32, color: u32) {
    unsafe {
        let chg = CHG_CACHED;
        // 电量仅在需要显示时读取（1s TTL 缓存，与锁屏/小组件共用槽位）。
        let level = if chg || SHOW_BATTERY_PERCENT {
            read_number_cached(3, BATTERY_PATH, 85).min(100)
        } else {
            85
        };
        draw_rect(x, y, 18, 10, color);
        fill_rect(x + 18, y + 3, 2, 4, color);
        // 电量填充：14px 内宽按电量比例（至少 2px 保持可见）；
        // 充电中换绿色填充（与 COLOR_ACCENT 一致的充电语义色）。
        let fw = ((14 * level as i32) / 100).max(2);
        let fill = if chg { COLOR_ACCENT } else { color };
        fill_rect(x + 2, y + 2, fw, 6, fill);
        if chg {
            // 白色闪电：PIX_ALPHA 三角波呼吸（90..255，周期 1.2s）。
            let br = motion::triangle(now_us(), 1_200_000);
            let prev = PIX_ALPHA;
            PIX_ALPHA = (90.0 + 165.0 * br) as u32;
            let w = 0x00_FF_FF_FF;
            draw_line(x + 11, y + 1, x + 8, y + 5, w);
            draw_line(x + 8, y + 5, x + 11, y + 5, w);
            draw_line(x + 11, y + 5, x + 7, y + 9, w);
            PIX_ALPHA = prev;
        }
        if chg || SHOW_BATTERY_PERCENT {
            // 百分比数字：8x8 字形按弹簧缩放（弹跳窗口内 0.4→1.0 过冲）。
            let mut buf = [0u8; 3];
            let mut n = 0usize;
            if level >= 100 {
                buf[0] = b'1';
                buf[1] = b'0';
                buf[2] = b'0';
                n = 3;
            } else {
                if level >= 10 {
                    buf[n] = b'0' + (level / 10) as u8;
                    n += 1;
                }
                buf[n] = b'0' + (level % 10) as u8;
                n += 1;
            }
            let mut scale = 1.0f32;
            if SB_BOUNCE_T0 != 0 {
                scale = SB_BOUNCE_SPRING.pos.clamp(0.4, 1.15);
            }
            let gw = ((8.0 * scale + 0.5) as i32).max(1);
            // draw_big_text_f 以 cx 为中心：右对齐到 WiFi 图标左侧
            //（WiFi 起点 486，留 6px 间距；右侧电池区仅 12px 放不下两位数字）。
            let cx = 480 - (n as i32 * gw) / 2;
            let ty = (STATUS_H - gw) / 2;
            draw_big_text_f(cx, ty, &buf[..n], scale, color);
        }
    }
}

fn draw_icon_at(x: i32, y: i32, size: i32, color: u32) {
    let r = icon_radius(size).max(1);
    // 圆角背景 + 圆角描边（ColorOS 15 连续曲率超椭圆，30% 圆角）
    fill_round_rect(x, y, size, size, r, color);
    draw_round_rect(x, y, size, size, r, COLOR_ICON_BORDER);
}

/// 圆角比例 0.30：56px 图标 → 17px（ColorOS 15 超椭圆圆角矩形）。
fn icon_radius(size: i32) -> i32 {
    (size * 30) / 100
}

/// 判断相对圆角矩形左上角的点 (dx, dy) 是否在圆角矩形内
/// （超椭圆连续曲率几何，与系统 glass 模块一致）。
fn in_round_rect(dx: i32, dy: i32, w: i32, h: i32, r: i32) -> bool {
    glass::in_round_rect(dx, dy, w, h, r)
}

/// BACK_BUF 抗锯齿绘制目标（launcher 自有帧缓冲）。
struct LauncherSmooth;

impl glass::SmoothTarget for LauncherSmooth {
    fn put_aa(&mut self, x: i32, y: i32, color: u32, alpha: u32) {
        if x < 0 || y < 0 || x >= display_w() as i32 || y >= display_h() as i32 {
            return;
        }
        unsafe {
            let idx = y as usize * display_w() + x as usize;
            // 与 put_pixel 一致地乘上全局 PIX_ALPHA：编辑选择卡等入场淡入
            // 期间白卡本体（smooth_fill_rr 经 put_aa 直写）才跟着渐显，
            // 否则第 1 帧全不透明「弹出」而遮罩/文字仍在渐显。
            let a = if PIX_ALPHA >= 255 {
                alpha
            } else {
                alpha * PIX_ALPHA / 255
            };
            BACK_BUF[idx] = blend(BACK_BUF[idx], color, a);
        }
    }
}

/// 填充圆角矩形（抗锯齿超椭圆连续曲率，ColorOS 15 观感）。
fn fill_round_rect(x: i32, y: i32, w: i32, h: i32, r: i32, color: u32) {
    glass::smooth_fill_rr(&mut LauncherSmooth, x, y, w, h, r, color);
}

/// 绘制圆角矩形 1px 描边（抗锯齿）。
fn draw_round_rect(x: i32, y: i32, w: i32, h: i32, r: i32, color: u32) {
    glass::smooth_stroke_rr(&mut LauncherSmooth, x, y, w, h, r, color, 255);
}

fn draw_line(mut x0: i32, mut y0: i32, x1: i32, y1: i32, color: u32) {
    let dx = (x1 - x0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let dy = -(y1 - y0).abs();
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    loop {
        put_pixel(x0, y0, color);
        if x0 == x1 && y0 == y1 {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            x0 += sx;
        }
        if e2 <= dx {
            err += dx;
            y0 += sy;
        }
    }
}

/// 空心圆（抗锯齿 1px 圆环，锁屏图案点用）。
fn draw_circle(cx: i32, cy: i32, r: i32, color: u32) {
    glass::smooth_stroke_circle(&mut LauncherSmooth, cx, cy, r, color);
}

/// 以简单几何符号替代纯色块，缩放时仍保持可辨识。
/// 应用在 APPS 表中的下标（调用方传入的 &App 均来自 &APPS[i]）。
fn app_index_of(app: &App) -> usize {
    for i in 0..APPS.len() {
        if core::ptr::eq(app, &APPS[i]) {
            return i;
        }
    }
    usize::MAX
}

/// 四邻域预乘双线性混合：输入为 0x00RRGGBB | a<<24 编码的 2x2 采样块与
/// 分数偏移 (tx, ty)。RGB 在预乘空间插值（透明邻域 rgb=0 不产生黑边），
/// alpha 直接插值；结果保留 alpha 顶字节。sample_icon_bilinear_stride 与
/// draw_icon_asset 共用。
#[inline]
fn bilinear_premul(c00: u32, c10: u32, c01: u32, c11: u32, tx: f32, ty: f32) -> u32 {
    let lerp = |a: f32, b: f32, t: f32| a + (b - a) * t;
    let rnd = |v: f32| (v + 0.5) as u32;
    let c = [c00, c10, c01, c11];
    let mut rgb = [0u32; 3];
    let mut a = 0u32;
    for k in 0..4 {
        // k=0..2 → R/G/B（预乘各自 alpha）；k=3 → alpha（直接插值）。
        let mut ch = [0u32; 4];
        for (i, &ci) in c.iter().enumerate() {
            let av = (ci >> 24) & 0xFF;
            let cv = if k < 3 {
                ((ci >> (16 - 8 * k)) & 0xFF) * av
            } else {
                av
            };
            ch[i] = cv;
        }
        let top = lerp(ch[0] as f32, ch[1] as f32, tx);
        let bot = lerp(ch[2] as f32, ch[3] as f32, tx);
        let v = rnd(lerp(top, bot, ty));
        if k < 3 {
            rgb[k] = v;
        } else {
            a = v;
        }
    }
    if a == 0 {
        return 0;
    }
    // 反除回非预乘 RGB（预乘值 = rgb × a，同一 0..255 尺度）。
    let r = (rgb[0] / a).min(255);
    let g = (rgb[1] / a).min(255);
    let b = (rgb[2] / a).min(255);
    (a << 24) | (r << 16) | (g << 8) | b
}

/// 方形贴图（行主序 u32：0x00RRGGBB，半透明像素 alpha 编码在最高位字节；
/// `stride` 为行距，`dim` 为内容边长）在连续坐标 (fx, fy) 处的预乘双线性
/// 采样。fx/fy ≥ -dim（拖拽放大路径最小约 -3），边缘钳制采样。
fn sample_icon_bilinear_stride(buf: &[u32], stride: usize, dim: usize, fx: f32, fy: f32) -> u32 {
    let d = dim as i32;
    let cl = |v: i32| -> usize { v.clamp(0, d - 1) as usize };
    // floor 对 ≥ -dim 的坐标借 +dim 平移后截断实现（as 为向零截断）。
    // 整数部分取未钳制的 floor 值，插值权重由未钳制值计算再钳到 [0,1]：
    // 若从钳制后的 x0 反推权重，左/上边缘（fx<0）会得到负 tx —— lerp 变
    // 线性外推，alpha 可超 255 溢出顶字节、暗色像素邻亮色产生黑边/镂空。
    let xf = (fx + dim as f32) as i32 - d;
    let x0 = cl(xf);
    let yf = (fy + dim as f32) as i32 - d;
    let y0 = cl(yf);
    let x1 = cl(x0 as i32 + 1);
    let y1 = cl(y0 as i32 + 1);
    let tx = (fx - xf as f32).clamp(0.0, 1.0);
    let ty = (fy - yf as f32).clamp(0.0, 1.0);
    let at = |x: usize, y: usize| -> u32 { buf[y * stride + x] };
    bilinear_premul(at(x0, y0), at(x1, y0), at(x0, y1), at(x1, y1), tx, ty)
}

/// 烘焙贴图双线性缩放绘制（Dock 52px / 按压反馈 / 占位页 96px 等非
/// ICON_SIZE 尺寸路径，以及瓦片缓存未预热时的 56px 直绘）。源坐标取目标
/// 像素中心做预乘双线性采样，非整数缩放无锯齿/马赛克；半透明边缘像素
/// 经 put_pixel 与目标混合；无贴图数据返回 false（走几何回退）。
fn draw_icon_asset(app: &App, x: i32, y: i32, size: i32) -> bool {
    let idx = app_index_of(app);
    let src = match app_icons::icon_rgba(idx) {
        Some(s) => s,
        None => return false,
    };
    let n = ICON_SIZE as usize;
    let sz = size.max(1) as usize;
    let step = n as f32 / sz as f32;
    // RGBA8888 字节 → u32（0x00RRGGBB | a<<24）。
    let px = |sx: usize, sy: usize| -> u32 {
        let o = (sy * n + sx) * 4;
        ((src[o] as u32) << 16) | ((src[o + 1] as u32) << 8) | (src[o + 2] as u32)
            | ((src[o + 3] as u32) << 24)
    };
    for dy in 0..sz {
        let fy = (dy as f32 + 0.5) * step - 0.5;
        let syf = (fy + n as f32) as i32 - n as i32;
        let sy0 = syf.clamp(0, n as i32 - 1);
        let sy1 = (sy0 + 1).min(n as i32 - 1);
        // 权重由未钳制的 floor 值计算再钳 [0,1]，防上/左边缘外推（见
        // sample_icon_bilinear_stride 注释）。
        let ty = (fy - syf as f32).clamp(0.0, 1.0);
        for dx in 0..sz {
            let fx = (dx as f32 + 0.5) * step - 0.5;
            let sxf = (fx + n as f32) as i32 - n as i32;
            let sx0 = sxf.clamp(0, n as i32 - 1);
            let sx1 = (sx0 + 1).min(n as i32 - 1);
            let tx = (fx - sxf as f32).clamp(0.0, 1.0);
            let c = bilinear_premul(
                px(sx0 as usize, sy0 as usize),
                px(sx1 as usize, sy0 as usize),
                px(sx0 as usize, sy1 as usize),
                px(sx1 as usize, sy1 as usize),
                tx,
                ty,
            );
            if c != 0 {
                put_pixel(x + dx as i32, y + dy as i32, c);
            }
        }
    }
    true
}

/// 预渲染第 idx 个应用的 ICON_SIZE x ICON_SIZE 图标瓦片到缓存：优先烘焙
/// 贴图（make_icons.py），无数据时回退 TILE_MODE 程序化绘制。
fn build_icon_cache_entry(idx: usize) {
    unsafe {
        if idx >= APPS.len() || ICON_CACHE_READY[idx] {
            return;
        }
        if !fill_icon_cache_from_asset(idx) {
            TILE_MODE = true;
            for px in ICON_TILE.iter_mut() {
                *px = 0;
            }
            draw_app_icon(&APPS[idx], 0, 0, ICON_SIZE);
            TILE_MODE = false;
            ICON_CACHE[idx].copy_from_slice(&ICON_TILE);
        }
        ICON_CACHE_READY[idx] = true;
    }
}

/// 烘焙贴图 → 图标瓦片缓存：不透明像素 0x00RRGGBB，半透明像素 alpha 编码
/// 进最高位字节（blit 时与背景混合），全透明 0（blit 跳过）。无该应用的
/// 贴图数据返回 false。
fn fill_icon_cache_from_asset(idx: usize) -> bool {
    let src = match app_icons::icon_rgba(idx) {
        Some(s) => s,
        None => return false,
    };
    unsafe {
        for px in 0..(ICON_SIZE as usize * ICON_SIZE as usize) {
            let o = px * 4;
            let a = src[o + 3] as u32;
            ICON_CACHE[idx][px] = if a == 0 {
                0
            } else {
                let rgb =
                    ((src[o] as u32) << 16) | ((src[o + 1] as u32) << 8) | (src[o + 2] as u32);
                if a >= 255 {
                    rgb
                } else {
                    (a << 24) | rgb
                }
            };
        }
    }
    true
}

/// 把缓存瓦片 blit 到 (x, y)（跳过透明像素）。
///
/// 性能：透明像素跳过不变；不透明段（无 alpha 字节）整段直写 BACK_BUF
/// 行切片（编译为宽通道拷贝），带 alpha 的边缘像素逐像素 put_pixel 混合。
/// 整屏重绘每帧 blit 全部图标（21 个 × 3136px），此前全量逐像素
/// put_pixel（边界检查 + alpha 分支）是重绘热点之一。
fn blit_icon(idx: usize, x: i32, y: i32) {
    unsafe {
        let n = ICON_SIZE as usize;
        for row in 0..ICON_SIZE {
            let py = y + row;
            if py < 0 || py >= display_h() as i32 {
                continue;
            }
            let src = &ICON_CACHE[idx][row as usize * n..row as usize * n + n];
            let base = py as usize * display_w();
            let mut col = 0usize;
            while col < n {
                let c = src[col];
                if c == 0 {
                    col += 1;
                    continue;
                }
                if c >> 24 == 0 {
                    // 连续不透明段：行内整段拷贝（越界时回退逐像素）。
                    let mut end = col + 1;
                    while end < n && src[end] != 0 && src[end] >> 24 == 0 {
                        end += 1;
                    }
                    let px0 = x + col as i32;
                    let px1 = x + end as i32;
                    if px0 >= 0 && px1 <= display_w() as i32 {
                        let dst = base + px0 as usize..base + px1 as usize;
                        BACK_BUF[dst].copy_from_slice(&src[col..end]);
                    } else {
                        for k in col..end {
                            put_pixel(x + k as i32, py, src[k]);
                        }
                    }
                    col = end;
                } else {
                    put_pixel(x + col as i32, py, c);
                    col += 1;
                }
            }
        }
    }
}

/// ColorOS 打断撕裂绘制：把缓存瓦片从中间撕成上下两半，各向对侧偏移
/// `split` 像素（半幅各 split/2），并按撕裂进度向白色淡出（飞得越远越淡）。
fn blit_icon_split(idx: usize, x: i32, y: i32, split: i32, fade: u32) {
    unsafe {
        let n = ICON_SIZE as usize;
        let mid = ICON_SIZE / 2;
        let dyu = split / 2;
        let dyd = (split + 1) / 2;
        for row in 0..mid {
            let py = y + row - dyu;
            if py < -4 || py >= display_h() as i32 + 4 {
                continue;
            }
            for col in 0..ICON_SIZE {
                let c = ICON_CACHE[idx][row as usize * n + col as usize];
                if c != 0 {
                    // 白色淡出时保留最高位字节的逐像素 alpha。
                    let out = if fade > 0 {
                        (c & 0xFF00_0000) | blend(c & 0x00_FF_FF_FF, 0x00_FF_FF_FF, fade)
                    } else {
                        c
                    };
                    put_pixel(x + col, py, out);
                }
            }
        }
        for row in mid..ICON_SIZE {
            let py = y + row + dyd;
            if py < -4 || py >= display_h() as i32 + 4 {
                continue;
            }
            for col in 0..ICON_SIZE {
                let c = ICON_CACHE[idx][row as usize * n + col as usize];
                if c != 0 {
                    // 白色淡出时保留最高位字节的逐像素 alpha。
                    let out = if fade > 0 {
                        (c & 0xFF00_0000) | blend(c & 0x00_FF_FF_FF, 0x00_FF_FF_FF, fade)
                    } else {
                        c
                    };
                    put_pixel(x + col, py, out);
                }
            }
        }
    }
}

fn draw_app_icon(app: &App, x: i32, y: i32, size: i32) {
    if size == ICON_SIZE && !unsafe { TILE_MODE } && !unsafe { FOLDER_TILE_ACTIVE } {
        let idx = app_index_of(app);
        if idx < APPS.len() {
            unsafe {
                // 缓存只给「启动时可见的那一页」建过（build_icon_cache_entry
                // 由 BOOT 分批驱动）。翻页/最近任务会画到别的页，未命中时
                // 旧实现直接落到矢量绘制 + 逐行 draw_line，实测 **7ms/个**，
                // 12 个图标就是 84ms —— 桌面整屏动画 6~9fps 的主因。
                // 这里补建缓存（一次 <1ms），此后走 blit_icon 的整段拷贝。
                if !ICON_CACHE_READY[idx] {
                    build_icon_cache_entry(idx);
                }
                if ICON_CACHE_READY[idx] {
                    blit_icon(idx, x, y);
                    return;
                }
            }
        }
    }
    if draw_icon_asset(app, x, y, size) {
        return;
    }
    draw_icon_at(x, y, size, app.color);
    let white = 0x00_FF_FF_FF;
    let q = (size / 4).max(1);
    let h = (size / 2).max(2);
    match app.key {
        "phone" => {
            draw_line(x + q, y + q, x + size - q, y + size - q, white);
            fill_rect(x + q - 2, y + q - 1, 5, 8, white);
            fill_rect(x + size - q - 2, y + size - q - 6, 5, 8, white);
        }
        "sms" | "mail" => {
            draw_rect(x + q / 2, y + q, size - q, h, white);
            draw_line(x + q / 2, y + q, x + size / 2, y + q + h / 2, white);
            draw_line(
                x + size - q / 2 - 1,
                y + q,
                x + size / 2,
                y + q + h / 2,
                white,
            );
        }
        "contacts" => {
            fill_rect(x + size / 2 - 3, y + q, 6, 6, white);
            fill_rect(x + q, y + h, size - 2 * q, q, white);
        }
        "settings" => {
            draw_rect(x + q, y + q, size - 2 * q, size - 2 * q, white);
            fill_rect(x + size / 2 - 2, y + size / 2 - 2, 4, 4, app.color);
        }
        "files" => {
            fill_rect(x + q / 2, y + q, size - q, size - q - 2, white);
            fill_rect(x + q, y + q - 3, h, 4, white);
        }
        "browser" | "map" => {
            draw_rect(x + q, y + q, size - 2 * q, size - 2 * q, white);
            draw_line(x + size / 2, y + q, x + size / 2, y + size - q, white);
            draw_line(x + q, y + size / 2, x + size - q, y + size / 2, white);
        }
        "calculator" | "calc" => {
            draw_rect(x + q, y + q / 2, size - 2 * q, size - q, white);
            fill_rect(x + q + 3, y + q + 2, size - 2 * q - 6, 3, white);
            fill_rect(x + q + 3, y + h + 3, 3, 3, white);
            fill_rect(x + size - q - 6, y + h + 3, 3, 3, white);
        }
        "calendar" => {
            draw_rect(x + q, y + q, size - 2 * q, size - 2 * q, white);
            draw_line(x + q, y + h, x + size - q, y + h, white);
        }
        "camera" | "gallery" => {
            draw_rect(x + q / 2, y + q, size - q, h, white);
            fill_rect(x + size / 2 - 3, y + size / 2 - 3, 6, 6, white);
        }
        "clock" => {
            draw_rect(x + q, y + q, size - 2 * q, size - 2 * q, white);
            draw_line(x + size / 2, y + size / 2, x + size / 2, y + q + 2, white);
            draw_line(
                x + size / 2,
                y + size / 2,
                x + size - q - 2,
                y + size / 2,
                white,
            );
        }
        "music" => {
            draw_line(x + h, y + q, x + h, y + size - q, white);
            draw_line(x + h, y + q, x + size - q, y + q - 2, white);
            fill_rect(x + q, y + size - q - 3, q, q, white);
        }
        "weather" => {
            fill_rect(x + q, y + h, size - 2 * q, q, white);
            fill_rect(x + h - 3, y + q, 7, 7, white);
        }
        "store" => {
            draw_rect(x + q, y + q, size - 2 * q, size - q - 2, white);
            draw_line(x + q, y + q, x + size / 2, y + q - 5, white);
            draw_line(x + size - q, y + q, x + size / 2, y + q - 5, white);
        }
        "terminal" => {
            draw_line(x + q, y + q, x + h, y + h, white);
            draw_line(x + h, y + h, x + q, y + size - q, white);
            draw_line(x + h, y + size - q, x + size - q, y + size - q, white);
        }
        _ => fill_rect(x + q, y + q, size - 2 * q, size - 2 * q, white),
    }
}

fn time_hhmm(buf: &mut [u8; 5]) {
    let us = wall_us();
    let secs = (us / 1_000_000) as u32;
    let total_min = secs / 60;
    let h = (total_min / 60) % 24;
    let m = total_min % 60;
    buf[0] = b'0' + (h / 10) as u8;
    buf[1] = b'0' + (h % 10) as u8;
    buf[2] = b':';
    buf[3] = b'0' + (m / 10) as u8;
    buf[4] = b'0' + (m % 10) as u8;
}

// ==================== 桌面渲染 ====================

/// 状态栏玻璃带缓存：玻璃源只是壁纸（网格内容不落入该带），键 =
/// (调色板, 主题)。玻璃渲染是逐像素降采样+模糊+着色（~1.3 万重像素），
/// 翻页/最近任务等动画每帧都经 draw_desktop_full 重画，命中时按行 memcpy。
fn status_pixels() -> usize { STATUS_H as usize * display_w() }
static mut GLASS_SB_BUF: PixelBuffer = PixelBuffer::new(STATUS_H as usize * display::MAX_WIDTH, STATUS_H as usize * 540);
static mut GLASS_SB_KEY: ((u32, u32, u32), bool) =
    ((u32::MAX, u32::MAX, u32::MAX), false);

/// 命中缓存时按行恢复状态栏玻璃带；未命中时实算并回填缓存。
fn draw_glass_status_band() {
    unsafe {
        let key = (wallpaper_colors(), THEME_DARK);
        let rows = STATUS_H as usize * display_w();
        if GLASS_SB_KEY == key {
            BACK_BUF[..rows].copy_from_slice(&GLASS_SB_BUF[..rows]);
            return;
        }
        draw_glass(0, 0, display_w() as i32, STATUS_H, 0);
        GLASS_SB_BUF[..rows].copy_from_slice(&BACK_BUF[..rows]);
        GLASS_SB_KEY = key;
    }
}

fn draw_status_bar() {
    // 液态玻璃状态栏：模糊壁纸 + 浅色着色 + 底部高光描边（深色文字/图标）。
    draw_glass_status_band();
    // 左侧：时间
    let mut hhmm = [0u8; 5];
    time_hhmm(&mut hhmm);
    draw_text(8, (STATUS_H - 8) / 2, &hhmm, COLOR_TEXT_MAIN);
    // 右侧：WiFi + 电量
    unsafe {
        if WIFI_ENABLED {
            draw_wifi(display_w() as i32 - 54, (STATUS_H - 14) / 2, COLOR_TEXT_MAIN);
        } else {
            draw_line(display_w() as i32 - 54, 5, display_w() as i32 - 40, 18, COLOR_WARN);
            draw_line(display_w() as i32 - 40, 5, display_w() as i32 - 54, 18, COLOR_WARN);
        }
    }
    // 电量（B12：真实电量 + 充电呼吸闪电 + 插电弹跳百分比，见 draw_battery）
    draw_battery(display_w() as i32 - 28, (STATUS_H - 10) / 2, COLOR_TEXT_MAIN);
}

/// 音量 HUD 绘制（P0-4）：顶部居中玻璃药丸 + 弹簧跟随的音量条。
/// 入场 200ms 缩放 0.9→1.0 + 淡入（LinearOutSlowIn）；保持 2s（条以
/// responsive 弹簧 ζ≈0.86 追目标，连按速度接续）；末 150ms 淡出。
unsafe fn draw_volume_hud(now: u64) {
    if VOL_HUD_T0 == 0 {
        return;
    }
    let el = now.saturating_sub(VOL_HUD_T0);
    if el >= VOL_HUD_TOTAL_US {
        VOL_HUD_T0 = 0;
        return;
    }
    // 弹簧推进（帧间隔 dt）
    let dt = now.saturating_sub(VOL_HUD_LAST).min(40_000) as f32 / 1000.0;
    VOL_HUD_LAST = now;
    let _ = VOL_HUD_SPRING.step_ms(dt);
    let e_in = Easing::LinearOutSlowIn.sample((el as f32 / 200_000.0).min(1.0));
    let out_left = (VOL_HUD_TOTAL_US - el) as f32 / 150_000.0;
    let alpha = ((255.0 * e_in) * out_left.min(1.0)).min(255.0) as u32;
    if alpha == 0 {
        return;
    }
    let scale = 0.9 + 0.1 * e_in;
    let pw = (232.0 * scale) as i32;
    let ph = (44.0 * scale) as i32;
    let px = (display_w() as i32 - pw) / 2;
    let py = 64 + ((44 - ph) / 2);
    let prev = PIX_ALPHA;
    PIX_ALPHA = alpha;
    draw_glass(px, py, pw, ph, (ph / 2).min(22));
    // 音量条：槽 + 弹簧填充 + 百分比
    let vol = VOL_HUD_SPRING.pos.clamp(0.0, 100.0);
    let bar_w = pw - 96;
    let bar_x = px + 40;
    let bar_y = py + ph / 2 - 3;
    fill_rect(bar_x, bar_y, bar_w, 6, 0x00_D9_DE_E6);
    let fill_w = (bar_w as f32 * vol / 100.0) as i32;
    if fill_w > 0 {
        fill_rect(bar_x, bar_y, fill_w, 6, COLOR_ACCENT);
    }
    let vi = vol as u32;
    let mut t = [0u8; 8];
    let mut n = 0usize;
    if vi >= 100 {
        t[n] = b'1';
        t[n + 1] = b'0';
        t[n + 2] = b'0';
        n += 3;
    } else {
        if vi >= 10 {
            t[n] = b'0' + (vi / 10) as u8;
            n += 1;
        }
        t[n] = b'0' + (vi % 10) as u8;
        n += 1;
    }
    t[n] = b'%';
    n += 1;
    draw_text(bar_x + bar_w + 8, py + (ph - 16) / 2, &t[..n], COLOR_TEXT_MAIN);
    // 「音量」标签
    draw_text(px + 12, py + (ph - 16) / 2, "音量".as_bytes(), COLOR_TEXT_MAIN);
    PIX_ALPHA = prev;
}

fn draw_overlay() {
    unsafe {
        let now = now_us();
        draw_volume_hud(now);
        if TOAST_UNTIL > now && !TOAST.is_empty() {
            let (ranges, lines) = toast_wrap(TOAST);
            let mut w = 0i32;
            for &(s, e) in ranges.iter().take(lines) {
                w = w.max(text_width(&TOAST[s..e]));
            }
            let w = w.min(420) + 24;
            let x = (display_w() as i32 - w) / 2;
            // Toast 显示在 Dock 与导航栏之上方，避免被遮挡。
            let base_ty = dock_y() - 96;
            // 入场 180ms：底部上滑 16px + 淡入（FastOutSlowIn）；
            // 结束前 150ms 淡出 + 上滑 8px（入场的反向完整性）。
            // 保持期 PIX_ALPHA = 255，零混合开销。
            let e_in = if now > TOAST_T0 {
                Easing::FastOutSlowIn.sample((((now - TOAST_T0) as f32) / 180_000.0).min(1.0))
            } else {
                0.0
            };
            let out_left = TOAST_UNTIL.saturating_sub(now) as f32 / 150_000.0;
            let alpha = ((255.0 * e_in * out_left.min(1.0)) as u32).min(255);
            if alpha == 0 {
                return;
            }
            let mut ty = base_ty + (16.0 * (1.0 - e_in)) as i32;
            if out_left < 1.0 {
                ty -= ((1.0 - out_left) * 8.0) as i32;
            }
            // 液态玻璃 Toast：圆角药丸 + 模糊背景（浅色玻璃 + 深字）。
            // 多行时药丸按行增高（每行 +24px），文字逐行绘制。
            let pill_h = 40 + 24 * (lines as i32 - 1);
            let prev = PIX_ALPHA;
            PIX_ALPHA = alpha;
            draw_glass(x, ty, w, pill_h, 20);
            for (idx, &(s, e)) in ranges.iter().take(lines).enumerate() {
                draw_text(x + 12, ty + 16 + 24 * idx as i32, &TOAST[s..e], COLOR_TEXT_MAIN);
            }
            PIX_ALPHA = prev;
        }
    }
}

fn draw_ripple() {
    unsafe {
        if !RIPPLE_ACTIVE {
            return;
        }
        let age = now_us().saturating_sub(RIPPLE_START);
        if age > 360_000 {
            RIPPLE_ACTIVE = false;
            return;
        }
        let p = (age as f32 / 360_000.0).min(1.0);
        // 半径 fast_out_slow_in（先快后慢扩散），透明度随 EaseIn 缓慢淡出，
        // 避免线性增长的生硬感（与 iOS/Android 水波动效对齐）
        let radius = 8 + (42.0 * Easing::FastOutSlowIn.sample(p) + 0.5) as i32;
        let alpha = (180.0 * (1.0 - Easing::EaseIn.sample(p)) + 0.5) as u32;
        for dy in -radius..=radius {
            for dx in -radius..=radius {
                let d = isqrt(dx * dx + dy * dy);
                if d >= radius - 2 && d <= radius {
                    let px = (RIPPLE_X + dx).clamp(0, display_w() as i32 - 1) as usize;
                    let py = (RIPPLE_Y + dy).clamp(0, display_h() as i32 - 1) as usize;
                    let idx = py * display_w() + px;
                    BACK_BUF[idx] = blend(BACK_BUF[idx], COLOR_TEXT_MAIN, alpha);
                }
            }
        }
    }
}

/// 行优先自动布局：把一页的项目填入网格（不越界、不重叠）。
fn layout_page(items: &PageItems, cols: i32, out: &mut [PlacedItem; MAX_PAGE_ITEMS]) -> usize {
    let mut grid = [0u8; 6 * 8];
    let mut n = 0usize;
    for idx in 0..items.count {
        let (w, h) = item_size(items.items[idx].kind);
        'scan: for row in 0..=grid_rows() - h {
            for col in 0..=cols - w {
                let mut ok = true;
                for dy in 0..h {
                    for dx in 0..w {
                        if grid[(row + dy) as usize * 8 + (col + dx) as usize] != 0 {
                            ok = false;
                        }
                    }
                }
                if ok {
                    for dy in 0..h {
                        for dx in 0..w {
                            grid[(row + dy) as usize * 8 + (col + dx) as usize] = 1;
                        }
                    }
                    out[n] = PlacedItem {
                        index: idx,
                        col,
                        row,
                        w,
                        h,
                        kind: items.items[idx].kind,
                    };
                    n += 1;
                    break 'scan;
                }
            }
        }
    }
    n
}

fn layout_current() {
    unsafe {
        PLACED_COUNT = layout_page(&PAGES[CURRENT_PAGE], GRID_COLS, &mut PLACED);
    }
}

/// 项目尺寸（网格单元）。
fn item_size(kind: ItemKind) -> (i32, i32) {
    match kind {
        ItemKind::App(_) | ItemKind::Folder => (1, 1),
        ItemKind::Widget(WidgetKind::Clock) => (4, 2),
        ItemKind::Widget(WidgetKind::Weather) => (2, 1),
        ItemKind::Widget(WidgetKind::Calendar) => (2, 1),
        ItemKind::Widget(WidgetKind::Gallery) => (2, 2),
        ItemKind::Widget(WidgetKind::Battery) => (1, 1),
    }
}

/// 小组件圆角：小 12 / 中 16 / 大与超大 20。
fn widget_radius(w: i32, h: i32) -> i32 {
    if w == 1 {
        12
    } else if h == 1 {
        16
    } else {
        20
    }
}

/// 项目在屏幕上的矩形（应用/文件夹为图标区，小组件为整块）。
fn item_rect(p: &PlacedItem, cols: i32) -> (i32, i32, i32, i32) {
    let x = grid_x(cols) + p.col * CELL_W;
    let y = grid_y() + p.row * CELL_H;
    match p.kind {
        ItemKind::App(_) | ItemKind::Folder => (x, y, ICON_SIZE, ICON_SIZE),
        ItemKind::Widget(_) => (
            x,
            y,
            p.w * CELL_W - ICON_H_GAP,
            p.h * CELL_H - LABEL_H - ICON_V_GAP,
        ),
    }
}

fn label_color() -> u32 {
    if unsafe { THEME_DARK } {
        COLOR_TEXT
    } else {
        // 浅色主题：白底/浅壁纸上深色标签。
        COLOR_TEXT_MAIN
    }
}

fn folder_name_bytes() -> &'static [u8] {
    unsafe {
        if FOLDER_NAME_LEN > 0 {
            core::slice::from_raw_parts(FOLDER_NAME.as_ptr(), FOLDER_NAME_LEN)
        } else if LANG_ZH {
            b"\xE7\xB3\xBB\xE7\xBB\x9F\xE5\xB7\xA5\xE5\x85\xB7"
        } else {
            b"System Tools"
        }
    }
}

/// 应用图标 + 单行标签（12px，超出截断）。
fn draw_app_item(app_idx: usize, item_idx: usize, x: i32, y: i32) {
    let app = &APPS[app_idx];
    unsafe {
        let (size, ox, oy) = pressed_icon_rect(app.key);
        if EDIT_MODE {
            let t = now_us() / 150_000;
            let phase = (item_idx as u64) * 5;
            let ang = SINE16[(t + phase) as usize % 16] as f32 / 100.0 * 2.0;
            draw_icon_rot(app, x + ICON_SIZE / 2, y + ICON_SIZE / 2, size, ang, 1.0);
            fill_round_rect(x + size - 10, y - 6, 18, 18, 9, 0x00_DC_26_26);
            draw_text_px(x + size - 5, y - 2, b"-", 13.0, COLOR_TEXT);
        } else {
            draw_app_icon(app, x + ox, y + oy, size);
        }
    }
    draw_app_label(x, y, app.display_name().as_bytes());
}

fn draw_folder_item(x: i32, y: i32, item_idx: usize) {
    unsafe {
        if EDIT_MODE {
            let t = now_us() / 150_000;
            let phase = (item_idx as u64) * 5;
            let ang = SINE16[(t + phase) as usize % 16] as f32 / 100.0 * 2.0;
            draw_icon_rot_folder(x + ICON_SIZE / 2, y + ICON_SIZE / 2, ang);
        } else {
            draw_folder_icon(x, y, ICON_SIZE);
        }
    }
    draw_app_label(x, y, folder_name_bytes());
}

fn draw_app_label(x: i32, y: i32, name: &[u8]) {
    let w = text_width_px(name, 12.0);
    if w > CELL_W {
        draw_label_trunc(
            x + (ICON_SIZE - CELL_W) / 2,
            y + ICON_SIZE + 2,
            name,
            12.0,
            CELL_W,
            label_color(),
        );
    } else {
        draw_text_px(
            x + (ICON_SIZE - w) / 2,
            y + ICON_SIZE + 2,
            name,
            12.0,
            label_color(),
        );
    }
}

/// 文件夹图标：圆角矩形 + 四个迷你图标（代表内容）。
fn draw_folder_icon(x: i32, y: i32, size: i32) {
    let r = icon_radius(size).max(1);
    fill_round_rect(x, y, size, size, r, COLOR_FOLDER);
    let m = (size / 5).max(4);
    let gap = m / 2;
    let ox = x + size / 2 - m - gap / 2;
    let oy = y + size / 2 - m - gap / 2;
    for i in 0..4 {
        let mx = ox + (i % 2) as i32 * (m + gap);
        let my = oy + (i / 2) as i32 * (m + gap);
        fill_round_rect(mx, my, m, m, m / 3, 0x00_FF_EF_C8);
    }
    draw_round_rect(x, y, size, size, r, COLOR_ICON_BORDER);
}

/// 把图标渲染到瓦片后按角度旋转绘制（编辑模式抖动，2°，150ms 周期）。
fn draw_icon_rot(app: &App, cx: i32, cy: i32, size: i32, ang_deg: f32, scale: f32) {
    unsafe {
        TILE_MODE = true;
        draw_app_icon(app, 0, 0, size);
        TILE_MODE = false;
    }
    let rad = ang_deg * PI / 180.0;
    let cos = fcos(rad);
    let sin = fsin(rad);
    let half = (size as f32 * scale * 0.5) as i32;
    let mid = size as f32 * 0.5;
    // 逆映射 + 预乘双线性采样：倾斜缩放中的图标边缘平滑，无最近邻锯齿。
    // （瓦片行距恒为 ICON_SIZE，内容边长为 size——此前按 size 行距索引，
    // size ≠ ICON_SIZE 时读串行，此处一并修正。）
    for py in -half..=half {
        for px in -half..=half {
            let sx = px as f32 * cos + py as f32 * sin + mid;
            let sy = -px as f32 * sin + py as f32 * cos + mid;
            let c = sample_icon_bilinear_stride(
                unsafe { &ICON_TILE },
                ICON_SIZE as usize,
                size as usize,
                sx,
                sy,
            );
            if c != 0 {
                put_pixel(cx + px, cy + py, c);
            }
        }
    }
}

fn draw_icon_rot_folder(cx: i32, cy: i32, ang_deg: f32) {
    unsafe {
        TILE_MODE = true;
        draw_folder_icon(0, 0, ICON_SIZE);
        TILE_MODE = false;
    }
    let rad = ang_deg * PI / 180.0;
    let cos = fcos(rad);
    let sin = fsin(rad);
    let half = ICON_SIZE / 2;
    for py in -half..=half {
        for px in -half..=half {
            let sx = px as f32 * cos + py as f32 * sin + ICON_SIZE as f32 * 0.5;
            let sy = -px as f32 * sin + py as f32 * cos + ICON_SIZE as f32 * 0.5;
            let c = sample_icon_bilinear_stride(
                unsafe { &ICON_TILE },
                ICON_SIZE as usize,
                ICON_SIZE as usize,
                sx,
                sy,
            );
            if c != 0 {
                put_pixel(cx + px, cy + py, c);
            }
        }
    }
}

/// 相邻页内容视差位移（px，B5）：非焦点页按抛物线包络向页外轻推。
/// `frame` 为该页相对屏原点的帧偏移，x = frame/屏宽：
///   shift = 0.15 · x · (1 - |x|) · 屏宽
/// 起步段内容位移率 ≈0.85（图标比页面帧慢半拍，位移系数 0.85），
/// 焦点处（frame=0）与满屏外（|frame|=屏宽）都精确归零 —— 相邻页滑到
/// 焦点时内容恰好对齐、翻页提交/回弹瞬间无跳变，也绝不与焦点页重叠。
fn page_parallax_shift(frame: f32) -> f32 {
    let w = display_w() as f32;
    let x = frame / w;
    let ax = if x < 0.0 { -x } else { x };
    if ax >= 1.0 {
        return 0.0;
    }
    0.15 * x * (1.0 - ax) * w
}

fn draw_page() {
    unsafe {
        if PAGE_ANIM || PAGE_DRAG {
            // 翻页动画：第 k 页帧绘制在 offset + k*屏宽（ColorOS 页面滑动）。
            // 窗口取 ±2 页：快速连续翻页时偏移可瞬时超过一屏，
            // 保证可视区域始终有页面覆盖；出屏的页由 draw_page_at 跳过。
            // 非焦点页（k≠0）叠加视差位移（图标滞后 + 到位对齐，B5），
            // 焦点页保持 1:1 跟手。
            let w = display_w() as f32;
            let cur = CURRENT_PAGE as i32;
            let mut k = -2i32;
            while k <= 2 {
                let p = cur + k;
                if p >= 0 && (p as usize) < page_count() {
                    let frame = PAGE_OFFSET + k as f32 * w;
                    let off = if k == 0 {
                        frame
                    } else {
                        frame + page_parallax_shift(frame)
                    };
                    draw_page_at(p as usize, off as i32);
                }
                k += 1;
            }
        } else {
            draw_page_at(CURRENT_PAGE, 0);
        }
        if DRAG_ACTIVE && DRAG_APP != usize::MAX {
            draw_dragged_icon();
        }
        if !BOOT_ACTIVE {
            draw_page_dots();
        }
    }
}

/// 翻页/拖动期间页内容占据的竖直条带 `[top, bottom)`。
///
/// 网格顶边到页码点底边：状态栏在其上、Dock 与导航栏在其下。`layout_page`
/// 保证所有图标/小组件落在 `grid_y() .. grid_y()+rows*CELL_H` 之内，
/// 页码点在 `dock_y()-24`，所以这条带子完整覆盖「会随翻页变化的一切像素」。
fn page_strip() -> (i32, i32) {
    let top = (grid_y() - 10).max(STATUS_H);
    let bottom = (dock_y() - 15).min(display_h() as i32);
    (top, bottom.max(top))
}

/// 翻页条带重绘是否可用（纯桌面上的翻页/拖动专用）。
///
/// 翻页动画里屏幕上下两端完全不变：状态栏、Dock、导航栏一个像素都不动。
/// 整屏重画却每帧都重画它们，其中导航栏要逐像素读底做毛玻璃，实测 27~29ms
/// ——占翻页帧 render 的六成。这里把翻页帧收窄成「只重画页所在条带」。
///
/// 任何覆盖层或跨条带的动态元素都退回整屏重画，保证这些场景的行为与改前
/// 逐像素一致：文件夹、最近任务、控制中心、编辑模式、通话/健康横幅、
/// 音量条、Toast、壁纸交叉淡化、涟漪（半径可能出界）、应用飞行转场。
fn page_strip_only_ok() -> bool {
    unsafe {
        let now = now_us();
        if MOTION.phase != Phase::Idle
            || BOOT_ACTIVE
            || DRAG_ACTIVE
            || FOLDER_PHASE != FolderPhase::Closed
            || RENAME_OPEN
            || RECENTS_OPEN
            || EDIT_MODE
            || EDIT_MENU
            || EDIT_SHEET != 0
            || CALL_BANNER != 0
            || HEALTH_BANNER == 1
            || banner_anim_active()
            || wallpaper_fade_active()
            || control_center::cc_visible()
            || vol_hud_active(now)
            || TOAST_UNTIL > now
        {
            return false;
        }
        if RIPPLE_ACTIVE {
            // 涟漪是叠在页上的临时元素：整圈都在条带内才能安全地随条带重绘，
            // 否则条带外的那半圈会残留。
            let (top, bottom) = page_strip();
            let r = 54;
            if RIPPLE_Y - r < top || RIPPLE_Y + r >= bottom {
                return false;
            }
        }
        true
    }
}

/// 翻页条带重绘：只重画页条带的壁纸底与页内容，条带外原样保留。
fn draw_page_strip() {
    let (top, bottom) = page_strip();
    // 冷瓦片预热：第一次滑向某页时，那页的小组件从没在静止位置画过，
    // 动画期又一直只露出半块（快照条件不成立），于是整段动画每帧重绘
    // （实测 4 个小组件 × ~25ms/帧）。这里在动画帧开头补拍一张：先铺回
    // 壁纸底（保证玻璃糊的是壁纸而不是上一帧滑动的像素）、在静止位置画
    // 一遍并顺手快照、再铺回壁纸把它擦掉 —— 屏幕上不会看到它，但之后
    // 整段动画都只贴图。每帧最多预热一个，避免首帧突然多出上百毫秒。
    prewarm_widget_tile();
    draw_background_rect(0, top, display_w() as u32, (bottom - top) as u32);
    draw_page();
    if unsafe { RIPPLE_ACTIVE } {
        draw_ripple();
    }
}

/// 给一个「还没有瓦片」的小组件补拍贴图（在静止位置画一次再擦掉）。
/// 返回是否做了预热。见 `draw_page_strip` 的说明。
fn prewarm_widget_tile() -> bool {
    unsafe {
        let cols = GRID_COLS;
        // 拍的是「静止位置」那张：这里的 x 就是静止 x，偏移必须归零，
        // 否则 capture 用 x - PAGE_DRAW_SHIFT（上一帧滑动后的偏移）当键，
        // 拍出来的瓦片键对不上静止位置，下一帧仍判定为冷 —— 实测每帧都
        // 在预热（18 帧 18 次），等于什么都没省。draw_page_at 随后会重设。
        PAGE_DRAW_SHIFT = 0;
        let mut placed = [PlacedItem::zero(); MAX_PAGE_ITEMS];
        for p in 0..page_count() {
            let n = layout_page(&PAGES[p], cols, &mut placed);
            for i in 0..n {
                let item = placed[i];
                let kind = match item.kind {
                    ItemKind::Widget(k) => k,
                    _ => continue,
                };
                let (px, py, pw, ph) = item_rect(&item, cols);
                if pw <= 0 || ph <= 0 || widget_tile_ready(kind, px, py, pw, ph) {
                    continue;
                }
                let (wc, hc) = item_size(item.kind);
                draw_background_rect(px, py, pw as u32, ph as u32);
                draw_widget(kind, px, py, pw, ph, wc, hc);
                draw_background_rect(px, py, pw as u32, ph as u32);
                return true;
            }
        }
        false
    }
}

/// 绘制某一页的内容（items 整体水平偏移 `offset` 像素）。
/// 翻页动画期间相邻页各按 ±屏宽 排布；整页出屏时直接跳过。
/// 逐像素绘制经 put_pixel 边界剪裁，部分可见的图标/小组件无需特殊处理。
fn draw_page_at(page: usize, offset: i32) {
    if offset <= -(display_w() as i32) || offset >= display_w() as i32 {
        return;
    }
    // 小组件玻璃/整块贴图的键要的是「静止位置」：记下本页当前的整数平移量，
    // 由 draw_widget_glass_cached / widget_tile_blit 减掉（见那里的注释）。
    unsafe { PAGE_DRAW_SHIFT = offset };
    unsafe {
        let cols = GRID_COLS;
        let mut placed = [PlacedItem::zero(); MAX_PAGE_ITEMS];
        let n = layout_page(&PAGES[page], cols, &mut placed);
        for i in 0..n {
            // 渐进式启动：应用/文件夹图标按 BOOT_LIMIT 分批出现，小组件立即绘制。
            if BOOT_ACTIVE && i >= BOOT_LIMIT {
                match placed[i].kind {
                    ItemKind::App(_) | ItemKind::Folder => continue,
                    _ => {}
                }
            }
            let p = placed[i];
            let (mut px, py, pw, ph) = item_rect(&p, cols);
            px += offset;
            if px + pw <= 0 || px >= display_w() as i32 {
                continue; // 整项出屏
            }
            match p.kind {
                ItemKind::App(app) => {
                    if app_is_flying(app) {
                        continue;
                    }
                    if DRAG_ACTIVE && DRAG_ITEM == p.index {
                        continue; // 拖拽中隐藏原位
                    }
                    draw_app_item(app, p.index, px, py);
                }
                ItemKind::Folder => {
                    draw_folder_item(px, py, p.index);
                }
                ItemKind::Widget(k) => {
                    let (wc, hc) = item_size(p.kind);
                    draw_widget(k, px, py, pw, ph, wc, hc);
                }
            }
        }
    }
}

fn draw_edit_hud() {
    unsafe {
        let hint = txt(
            "Edit: drag to move, tap to remove",
            "编辑模式：拖动移动，点击移除",
        );
        draw_text_px(16, 36, hint, 12.0, COLOR_TEXT_DIM);
        // 网格切换移入底部编辑条的「桌面设置」选择卡（HyperOS 3 语义）。
    }
}

fn grid_toggle_hit(x: i32, y: i32) -> bool {
    let bx = display_w() as i32 - 128;
    x >= bx && x < bx + 112 && y >= 32 && y < 66
}

fn toggle_grid() {
    unsafe {
        GRID_COLS = if GRID_COLS == 4 { 5 } else { 4 };
        save_number(GRID_PATH, GRID_COLS as u32);
        let label = if GRID_COLS == 5 {
            txt("Grid 5x6", "网格 5x6")
        } else {
            txt("Grid 4x6", "网格 4x6")
        };
        show_toast(label);
        NEEDS_REDRAW = true;
    }
}

/// 拖拽图标：跟随手指，钳制在网格区域内（不越界）。
fn draw_dragged_icon() {
    unsafe {
        let app = &APPS[DRAG_APP];
        let cols = GRID_COLS;
        let gx0 = grid_x(cols);
        let gy0 = grid_y();
        let gx1 = gx0 + cols * CELL_W - ICON_H_GAP;
        let gy1 = gy0 + grid_rows() * CELL_H;
        let half = (ICON_SIZE as f32 * 1.12 * 0.5) as i32;
        let cx = DRAG_X.clamp(gx0 + half, gx1 - half);
        let cy = DRAG_Y.clamp(gy0 + half, gy1 - half);
        draw_glass_solid(
            cx - half + 4,
            cy - half + 6,
            ICON_SIZE,
            ICON_SIZE,
            icon_radius(ICON_SIZE),
            0x00_00_00_00,
            70,
            0x00_00_00_00,
        );
        draw_icon_rot(app, cx, cy, ICON_SIZE, 0.0, 1.12);
    }
}

fn draw_page_dots() {
    let pages = page_count();
    if pages <= 1 {
        return;
    }
    unsafe {
        let gap = 16;
        let start = display_w() as i32 / 2 - ((pages as i32 - 1) * gap) / 2;
        // 翻页吸附段页码在到位瞬间才提交（B5）：吸附期间按「已提交」视点
        // 取显示页码/偏移（新页码 + 偏移±屏宽），页码点行为与到位后连续。
        let (disp_page, disp_off) = if PAGE_ANIM && PAGE_TWEEN_DIR != 0 {
            (
                (CURRENT_PAGE as i32 + PAGE_TWEEN_DIR).clamp(0, pages as i32 - 1) as usize,
                PAGE_OFFSET + display_w() as f32 * PAGE_TWEEN_DIR as f32,
            )
        } else {
            (CURRENT_PAGE, PAGE_OFFSET)
        };
        // 翻页进度（0..1）：页码点整体随偏移平移，当前页与目标页的颜色
        // 按进度交叉过渡（ColorOS 指示点跟随手感）。
        let t = (disp_off.abs() / display_w() as f32).min(1.0);
        let shift = (disp_off / display_w() as f32) * gap as f32;
        let dir = if disp_off > 0.0 { -1i32 } else { 1 };
        let other = disp_page as i32 + dir;
        let active = COLOR_TEXT_MAIN;
        let idle = 0x00_78_85_98;
        for i in 0..pages {
            let mut c = if i == disp_page { active } else { idle };
            if t > 0.0 && other >= 0 && (other as usize) < pages {
                let a = (t * 255.0) as u32;
                if i as i32 == other {
                    c = blend(idle, active, a);
                } else if i == disp_page {
                    c = blend(active, idle, a);
                }
            }
            fill_rect(
                start + i as i32 * gap - 3 + shift as i32,
                dock_y() - 24,
                7,
                7,
                c,
            );
        }
    }
}

// ==================== 翻页动画控制 ====================

/// 当前是否允许进入跟手翻页（空闲桌面上的横向拖动）。
fn page_drag_allowed() -> bool {
    unsafe {
        !LOCKED
            && !PAGE_DRAG
            && !PAGE_ANIM
            && !RECENTS_OPEN
            && !EDIT_MODE
            && !DRAG_ACTIVE
            && !RENAME_OPEN
            && FOLDER_PHASE == FolderPhase::Closed
            && !control_center::cc_visible()
            && !control_center::shade_drag_active()
            // 返回转场中途输入已放行（连续启动打断），但转场期桌面不走
            // draw_page 路径 —— 末行的 matches! 同时把 Return/Launch/Resume
            // 等转场相位挡在跟手翻页之外。
            && !BOOT_ACTIVE
            && page_count() > 0
            && matches!(MOTION.phase, Phase::Idle | Phase::PressIn)
    }
}

/// 跟手翻页：把本轮手势的水平位移映射为页面偏移（页界外 0.35x 橡皮筋）。
fn page_drag_update(dx: i32) {
    unsafe {
        let w = display_w() as f32;
        let o = dx as f32;
        PAGE_OFFSET = if o > w {
            w + (o - w) * 0.35
        } else if o < -w {
            -w + (o + w) * 0.35
        } else {
            o
        };
        NEEDS_REDRAW = true;
    }
}

/// 结算翻页：`dir` = 1 下一页 / -1 上一页 / 0 回弹；`vel` 为手势水平速度
/// （px/s，快扫轻拨也能翻页）。
///
/// 松手后按 ColorOSStandard 曲线减速滑入目标位（B5，ColorOS 17 翻页手感）：
/// 起步斜率陡（≈4.5，天然承接松手惯性）+ 长尾缓停。翻页时 tween 终点为
/// ∓屏宽，动画到位的瞬间才提交 CURRENT_PAGE 并归零偏移 —— 页帧位置全程
/// 连续（无瞬移），相邻页视差在焦点处恰好归零，提交无跳变。
fn page_settle(dir: i32, vel: f32) {
    unsafe {
        PAGE_DRAG = false;
        PAGE_TRACK = false;
        // 边界：越界方向无页可翻 → 回弹。
        let mut dir = dir;
        if dir != 0 {
            let np = CURRENT_PAGE as i32 + dir;
            if np < 0 || np >= page_count() as i32 {
                dir = 0;
            }
        }
        let w = display_w() as f32;
        let target = if dir > 0 {
            -w
        } else if dir < 0 {
            w
        } else {
            0.0
        };
        let dist = (target - PAGE_OFFSET).abs();
        // 时长：剩余距离为主（140ms + 0.45ms/px），快扫按松手速度折减 ——
        // 起步斜率越快档越短，衔接「轻拨快滑」；整体钳在 200~460ms。
        let vel_k = if vel.abs() > 1200.0 {
            0.78
        } else if vel.abs() > 600.0 {
            0.9
        } else {
            1.0
        };
        let dur = ((140_000.0 + 450.0 * dist) * vel_k).clamp(200_000.0, 460_000.0);
        PAGE_TWEEN_T0 = now_us();
        PAGE_TWEEN_FROM = PAGE_OFFSET;
        PAGE_TWEEN_TARGET = target;
        // 剩余距离近一个像素时一帧内到位（直接走提交路径）。
        PAGE_TWEEN_DUR = if dist < 0.5 { 1 } else { dur as u64 };
        PAGE_TWEEN_DIR = dir;
        PAGE_ANIM = true;
        NEEDS_REDRAW = true;
    }
}

/// 翻页吸附推进（ColorOSStandard 减速滑动）：返回 true 表示动画仍在进行
/// （需要继续重绘）。到位帧提交页码（页码日志供宿主回归脚本确认翻页）。
fn page_advance(now: u64) -> bool {
    unsafe {
        if !PAGE_ANIM {
            return false;
        }
        let p = motion::progress(PAGE_TWEEN_T0, PAGE_TWEEN_DUR, now);
        if p >= 1.0 {
            PAGE_ANIM = false;
            if PAGE_TWEEN_DIR != 0 {
                let np = CURRENT_PAGE as i32 + PAGE_TWEEN_DIR;
                PAGE_TWEEN_DIR = 0;
                if np >= 0 && (np as usize) < page_count() {
                    CURRENT_PAGE = np as usize;
                    // 页码结算日志：宿主回归脚本据此确认翻页是否生效
                    // （注入帧在风暴窗口可能丢字节 → 滑动丢失，脚本重试）。
                    print("[launcher] page=");
                    print_dec(CURRENT_PAGE as u32);
                    print("\n");
                }
            }
            PAGE_OFFSET = 0.0;
            NEEDS_REDRAW = true;
            return false;
        }
        let e = motion::Easing::ColorOSStandard.eval(p);
        PAGE_OFFSET = motion::lerp(PAGE_TWEEN_FROM, PAGE_TWEEN_TARGET, e);
        true
    }
}

/// 按压反馈几何：返回 (图标边长, x 偏移, y 偏移)；无按压返回原始尺寸。
fn pressed_icon_rect(key: &'static str) -> (i32, i32, i32) {
    let ps = pressed_scale_for_app(key);
    match ps {
        Some(scale) => {
            let size = ((ICON_SIZE as u32 * scale) / SCALE_1).max(1) as i32;
            let o = (ICON_SIZE - size) / 2;
            (size, o, o)
        }
        None => (ICON_SIZE, 0, 0),
    }
}

/// 指定应用（key）是否处于按压反馈态。
fn pressed_scale_for_app(key: &'static str) -> Option<u32> {
    unsafe {
        if MOTION.press_app == usize::MAX {
            return None;
        }
        if APPS[MOTION.press_app].key != key {
            return None;
        }
        match MOTION.phase {
            Phase::PressIn | Phase::PressOut => Some(MOTION.press_scale),
            _ => None,
        }
    }
}

fn dock_rect(i: usize) -> (i32, i32) {
    unsafe {
        let total_w = DOCK_COUNT as i32 * DOCK_ICON + (DOCK_COUNT as i32 - 1) * DOCK_GAP;
        let start_x = (display_w() as i32 - total_w) / 2;
        let dy = dock_y() + (DOCK_H - DOCK_ICON) / 2;
        (start_x + i as i32 * (DOCK_ICON + DOCK_GAP), dy)
    }
}

/// Dock 玻璃带缓存（同状态栏规则）：带区 = [12, 12+516) × [dock_y()+2,
/// dock_y()+2+56)，516×56 ≈ 2.9 万重像素/帧。
const DOCK_GX: i32 = 12;
fn dock_gw() -> usize { (display_w() as i32 - 24) as usize }
const DOCK_GH: usize = (DOCK_H - 4) as usize;
fn dock_pixels() -> usize { DOCK_GH * dock_gw() }
static mut GLASS_DOCK_BUF: PixelBuffer = PixelBuffer::new(DOCK_GH * display::MAX_WIDTH, DOCK_GH * 516);
static mut GLASS_DOCK_KEY: ((u32, u32, u32), bool) =
    ((u32::MAX, u32::MAX, u32::MAX), false);

/// 命中缓存时按行恢复 Dock 玻璃带；未命中时实算并回填缓存。
fn draw_glass_dock_band() {
    unsafe {
        let key = (wallpaper_colors(), THEME_DARK);
        let y0 = (dock_y() + 2) as usize;
        if GLASS_DOCK_KEY == key {
            for r in 0..DOCK_GH {
                let base = (y0 + r) * display_w() + DOCK_GX as usize;
                BACK_BUF[base..base + dock_gw()]
                    .copy_from_slice(&GLASS_DOCK_BUF[r * dock_gw()..(r + 1) * dock_gw()]);
            }
            return;
        }
        draw_glass(
            DOCK_GX,
            dock_y() + 2,
            dock_gw() as i32,
            DOCK_GH as i32,
            30,
        );
        for r in 0..DOCK_GH {
            let base = (y0 + r) * display_w() + DOCK_GX as usize;
            GLASS_DOCK_BUF[r * dock_gw()..(r + 1) * dock_gw()]
                .copy_from_slice(&BACK_BUF[base..base + dock_gw()]);
        }
        GLASS_DOCK_KEY = key;
    }
}

fn draw_dock() {
    // 悬浮液态玻璃 Dock：圆角药丸（模糊壁纸 + 浅色着色 + 顶部高光描边），
    // 图标仍绘制在原有 dock_rect 位置上，命中逻辑不变。
    draw_glass_dock_band();
    unsafe {
        let limit = if BOOT_ACTIVE { BOOT_LIMIT } else { usize::MAX };
        for i in 0..DOCK_COUNT {
            if i >= limit {
                break;
            }
            let app_idx = DOCK_APPS[i];
            // 打断动画中：该应用图标正在飞行，隐藏 Dock 原位。
            if app_is_flying(app_idx) {
                continue;
            }
            let app = &APPS[app_idx];
            let (dx, dy) = dock_rect(i);
            // B9 悬浮放大（鼠标光标位驱动，ColorOS Dock 手感）：光标落在
            // 图标热区内时放大 12%（锚点居中）。无独立动画循环——光标移动
            // 本就置 CURSOR_DIRTY 触发桌面重绘，位置驱动即视觉平滑；
            // 触摸设备无光标不误触：要求 MOUSE_SEEN；按压反馈优先。
            let (size, ox, oy) = if MOUSE_SEEN {
                let (hs, hx, hy) = dock_hover_rect(dx, dy);
                let (ps, px, py) = pressed_icon_rect(app.key);
                if ps != DOCK_ICON {
                    (ps, px, py) // 按压反馈优先于悬浮放大
                } else {
                    (hs, hx, hy)
                }
            } else {
                pressed_icon_rect(app.key)
            };
            draw_app_icon(app, dx + ox, dy + oy, size);
        }
    }
}

/// Dock 图标悬浮几何：光标在图标热区（外扩 6px）内 → 1.12x 居中放大，
/// 否则原尺寸。返回 (size, ox, oy) 与 pressed_icon_rect 同约定。
/// `DOCK_HOVER_IDX`（-1 = 无）由 move_cursor_fb 的进出检测维护。
static mut DOCK_HOVER_IDX: i32 = -1;
/// 本帧消费过输入事件（帧预算睡眠据此跳过——光标流畅优先）。
static mut FRAME_INPUT: bool = false;

/// 光标当前悬停的 dock 图标下标（-1 = 无）。与 dock_hover_rect 同热区。
unsafe fn dock_hover_index(cx: i32, cy: i32) -> i32 {
    for i in 0..DOCK_COUNT {
        let (dx, dy) = dock_rect(i);
        if cx >= dx - 6 && cx < dx + DOCK_ICON + 6 && cy >= dy - 6 && cy < dy + DOCK_ICON + 6 {
            return i as i32;
        }
    }
    -1
}

unsafe fn dock_hover_rect(dx: i32, dy: i32) -> (i32, i32, i32) {
    let (cx, cy) = (CURSOR_X, CURSOR_Y);
    if cx >= dx - 6 && cx < dx + DOCK_ICON + 6 && cy >= dy - 6 && cy < dy + DOCK_ICON + 6 {
        let size = (DOCK_ICON as f32 * 1.12) as i32;
        let off = (DOCK_ICON - size) / 2;
        (size, off, off - 2) // 轻微上浮 2px（悬浮感）
    } else {
        (DOCK_ICON, 0, 0)
    }
}

// ==================== 小组件毛玻璃缓存 ====================
//
// 小组件背景玻璃的模糊源只有壁纸（网格布局保证玻璃采样区无其他内容），
// 键 = (调色板, 主题, 静止几何)。五类小组件各占一个槽位（第二页 4 个小组件
// 同帧重绘，单槽会逐帧互相踢出缓存）。
//
// 几何键必须用「静止位置」（减 `PAGE_DRAW_SHIFT`）：翻页/拖动时整页按偏移
// 平移，直接拿 x 做键会让缓存永不命中 —— 实测那样每个小组件每帧要实算一次
// 模糊，时钟 36~51ms、相册 38~52ms。壁纸是整屏固定的，平移不改变采样结果，
// 所以静止位置的键在动画期同样成立。
const WG_CACHE_W: usize = 320;
const WG_CACHE_H: usize = 160;
static mut WGT_GLASS_BUF: [[u32; WG_CACHE_W * WG_CACHE_H]; 5] =
    [[0; WG_CACHE_W * WG_CACHE_H]; 5];
static mut WGT_GLASS_KEY: [((u32, u32, u32), bool, i32, i32, i32, i32); 5] =
    [((u32::MAX, u32::MAX, u32::MAX), false, 0, 0, 0, 0); 5];

fn widget_glass_slot(kind: WidgetKind) -> usize {
    match kind {
        WidgetKind::Clock => 0,
        WidgetKind::Weather => 1,
        WidgetKind::Calendar => 2,
        WidgetKind::Gallery => 3,
        WidgetKind::Battery => 4,
    }
}

// ==================== 小组件整块贴图（翻页/拖动期） ====================
//
// 翻页时整页按偏移逐帧重绘，小组件是最大的单项：实测时钟 36~51ms、
// 相册 38~52ms、天气 13~19ms、日历 7~16ms，五个加起来占一帧渲染的 70%。
// 玻璃背景缓存救不了它 —— 缓存只覆盖背景，表盘/大字号/相册图仍在逐帧画。
//
// 这里改成「整块快照」：动画期首次绘制时把画进 BACK_BUF 的小组件整块拷到
// 贴图槽，之后每帧只做一次 memcpy（几万像素 ≈ 0.2ms）。键里的几何用静止
// 位置（减 PAGE_DRAW_SHIFT），否则平移量一变键就变、缓存永不命中；键含
// 秒级时间戳，时钟秒针最多每秒重建一次。
//
// 不复用上面的玻璃缓存：玻璃缓存要留给静止态（若被整块贴图覆盖，翻页结束
// 那一帧五个小组件的玻璃全 Miss，会多出 150ms 的收尾卡顿）。
static mut WGT_TILE_BUF: [[u32; WG_CACHE_W * WG_CACHE_H]; 5] =
    [[0; WG_CACHE_W * WG_CACHE_H]; 5];
static mut WGT_TILE_KEY: [WgtTileKey; 5] =
    [((u32::MAX, u32::MAX, u32::MAX), false, 0, 0, 0, 0, 0); 5];

/// 小组件贴图的键：`(调色板, 深色主题, 静止位置 x, y, w, h, 秒)`。
///
/// x 用**静止位置**（翻页时整页被偏移，减掉偏移后键恒定）；秒进键是因为
/// 时钟小组件有秒针。类型别名只是为了在四处使用时不必重复写元组。
type WgtTileKey = ((u32, u32, u32), bool, i32, i32, i32, i32, u32);

fn wgt_tile_key(rest_x: i32, y: i32, w: i32, h: i32) -> WgtTileKey {
    (
        unsafe { wallpaper_colors() },
        unsafe { THEME_DARK },
        rest_x,
        y,
        w,
        h,
        (unsafe { wall_us() } / 1_000_000) as u32,
    )
}

/// 这个小组件在静止位置 `(x, y, w, h)` 上是否已有可用贴图。
fn widget_tile_ready(kind: WidgetKind, x: i32, y: i32, w: i32, h: i32) -> bool {
    unsafe {
        let slot = widget_glass_slot(kind);
        WGT_TILE_KEY[slot] == wgt_tile_key(x, y, w, h)
    }
}

/// 动画期尝试用整块贴图顶替重绘；命中并贴好返回 true。
fn widget_tile_blit(kind: WidgetKind, x: i32, y: i32, w: i32, h: i32) -> bool {
    unsafe {
        if !(PAGE_ANIM || PAGE_DRAG)
            || w <= 0
            || h <= 0
            || w as usize > WG_CACHE_W
            || h as usize > WG_CACHE_H
        {
            return false;
        }
        let slot = widget_glass_slot(kind);
        if WGT_TILE_KEY[slot] != wgt_tile_key(x - PAGE_DRAW_SHIFT, y, w, h) {
            return false;
        }
        let wu = w as usize;
        for row in 0..h as usize {
            let dy = y + row as i32;
            if dy < 0 || dy >= display_h() as i32 {
                continue;
            }
            // 水平裁剪：拖到半屏外时只贴可见那段。
            let c0 = if x < 0 { (-x) as usize } else { 0 };
            let c1 = if x + w as i32 > display_w() as i32 {
                (display_w() as i32 - x) as usize
            } else {
                wu
            };
            if c0 >= c1 {
                continue;
            }
            let src = row * wu + c0;
            let dst = dy as usize * display_w() + (x as usize + c0);
            BACK_BUF[dst..dst + (c1 - c0)]
                .copy_from_slice(&WGT_TILE_BUF[slot][src..src + (c1 - c0)]);
        }
        true
    }
}

/// 刚画完一帧小组件后把它的整块像素存进贴图槽。
///
/// **静止帧也存**：翻页/拖动可能在第一帧就把整页推离原位（快速甩动），
/// 那时小组件 X 已经出屏、快照条件不成立，瓦片永远建不起来 —— 整段动画
/// 退化成每帧重绘（实测拖动期 page=57ms，其中 26/12 帧次未命中）。
/// 静止帧小组件必然整块在屏内，顺手存一份（一次 ~0.1ms 的拷贝），
/// 之后任何一帧动画都直接有瓦片可贴。
fn widget_tile_capture(kind: WidgetKind, x: i32, y: i32, w: i32, h: i32) {
    unsafe {
        let slot = widget_glass_slot(kind);
        let rest_x = x - PAGE_DRAW_SHIFT;
        if w <= 0
            || h <= 0
            || w as usize > WG_CACHE_W
            || h as usize > WG_CACHE_H
        {
            return;
        }
        if x < 0 || y < 0 || x + w > display_w() as i32 || y + h > display_h() as i32 {
            // 出屏（翻页滑到一半）拍不全。若只是「秒」变了、几何没变，
            // 把秒记下来让瓦片继续可用 —— 否则这一秒过后整段动画都判定
            // 键不匹配，退化成每帧重绘。像素沿用上一次整块：动画期画面
            // 本就在滑动，秒针停在原处肉眼看不出来；动画结束的静止帧
            // 会重新拍一张（那时小组件必然整块在屏内）。
            let key = wgt_tile_key(rest_x, y, w, h);
            let mut stored = WGT_TILE_KEY[slot];
            if stored.0 == key.0
                && stored.1 == key.1
                && stored.2 == key.2
                && stored.3 == key.3
                && stored.4 == key.4
                && stored.5 == key.5
            {
                stored.6 = key.6;
                WGT_TILE_KEY[slot] = stored;
            }
            return;
        }
        let key = wgt_tile_key(rest_x, y, w, h);
        let wu = w as usize;
        for row in 0..h as usize {
            let src = (y as usize + row) * display_w() + x as usize;
            let dst = row * wu;
            WGT_TILE_BUF[slot][dst..dst + wu].copy_from_slice(&BACK_BUF[src..src + wu]);
        }
        WGT_TILE_KEY[slot] = key;
    }
}

/// 命中缓存时按行恢复小组件玻璃背景；未命中时实算并回填。
fn draw_widget_glass_cached(kind: WidgetKind, x: i32, y: i32, w: i32, h: i32, r: i32) {
    unsafe {
        let slot = widget_glass_slot(kind);
        let wu = w as usize;
        if wallpaper_fade_active()
            || wu > WG_CACHE_W
            || h as usize > WG_CACHE_H
            || x < 0
            || y < 0
            || x + w > display_w() as i32
            || y + h > display_h() as i32
        {
            draw_glass(x, y, w, h, r);
            return;
        }
        // 键含几何 (x,y,w,h)：小组件增删/网格切换改变布局后旧玻璃自动失效
        // （否则恢复的是旧位置模糊出的壁纸，内容错位）。
        //
        // **几何必须用「静止位置」**：翻页/拖动时 draw_page_at 把整页按 offset
        // 平移后调用，x 每帧都变；直接拿 x 做键会让缓存永远不命中（实测动画期
        // 退化为逐帧实时模糊 = 33ms/个，占翻页帧 145ms 里的 130ms）。减掉
        // 当前页的整数偏移后键恒定，恢复的是壁纸模糊 —— 正是静止时的样子。
        let key = (wallpaper_colors(), THEME_DARK, x - PAGE_DRAW_SHIFT, y, w, h);
        if WGT_GLASS_KEY[slot] == key {
            for row in 0..h as usize {
                let src = row * wu;
                let dst = (y as usize + row) * display_w() + x as usize;
                BACK_BUF[dst..dst + wu].copy_from_slice(&WGT_GLASS_BUF[slot][src..src + wu]);
            }
            return;
        }
        draw_glass(x, y, w, h, r);
        for row in 0..h as usize {
            let src = row * wu;
            let dst = (y as usize + row) * display_w() + x as usize;
            WGT_GLASS_BUF[slot][src..src + wu].copy_from_slice(&BACK_BUF[dst..dst + wu]);
        }
        WGT_GLASS_KEY[slot] = key;
    }
}

/// 渐进式启动的加载指示器（位于 Dock 上方）：进度条 + 百分比。
fn draw_boot_progress() {
    unsafe {
        if !BOOT_ACTIVE {
            return;
        }
        let total = BOOT_TOTAL.max(1);
        let pct = BOOT_LIMIT.min(total) * 100 / total;
        let bw = 240i32;
        let bx = (display_w() as i32 - bw) / 2;
        let by = dock_y() - 56;
        // 液态玻璃启动进度面板（浅色玻璃 + 深字，浅灰轨道 + 强调绿进度）。
        draw_glass(bx - 10, by, bw + 20, 52, 16);
        let label = txt("LOADING", "正在进入桌面");
        let lw = text_width(label);
        draw_text(bx + (bw - lw) / 2, by + 4, label, COLOR_TEXT_MAIN);
        fill_rect(bx, by + 26, bw, 10, COLOR_DIVIDER);
        fill_rect(bx, by + 26, (bw * pct as i32) / 100, 10, COLOR_ACCENT);
        let mut ps = [0u8; 4];
        let pn = push_dec(&mut ps, pct as u32);
        ps[pn] = b'%';
        let pw = text_width(&ps[..pn + 1]);
        draw_text(bx + bw - pw, by + 38, &ps[..pn + 1], COLOR_TEXT_MAIN);
    }
}

// ==================== 三角函数（泰勒级数） ====================

const PI: f32 = 3.14159265;
const TAU: f32 = 6.28318530;

fn fsin(mut x: f32) -> f32 {
    x = x % TAU;
    if x > PI {
        x -= TAU;
    }
    if x < -PI {
        x += TAU;
    }
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let a = x.abs();
    let q = (a / (PI / 2.0)) as i32 % 4;
    let t = a - q as f32 * (PI / 2.0);
    let s = t - t * t * t / 6.0 + t * t * t * t * t / 120.0 - t * t * t * t * t * t * t / 5040.0
        + t * t * t * t * t * t * t * t * t / 362880.0;
    let c = 1.0 - t * t / 2.0 + t * t * t * t / 24.0 - t * t * t * t * t * t / 720.0
        + t * t * t * t * t * t * t * t / 40320.0;
    match q {
        0 => sign * s,
        1 => sign * c,
        2 => -sign * s,
        _ => -sign * c,
    }
}

fn fcos(x: f32) -> f32 {
    fsin(x + PI / 2.0)
}

// ==================== 小组件 ====================

/// 3-tap 盒式模糊（水平 + 垂直两趟），就地操作。
fn blur_region(buf: &mut [u32], bw: usize, bh: usize, x: usize, y: usize, w: usize, h: usize) {
    for dy in y..y + h {
        for dx in x..x + w {
            let i = dy * bw + dx;
            let c0 = buf[dy * bw + dx.saturating_sub(1)];
            let c1 = buf[i];
            let c2 = buf[dy * bw + (dx + 1).min(bw - 1)];
            buf[i] = avg3(c0, c1, c2);
        }
    }
    for dx in x..x + w {
        for dy in y..y + h {
            let i = dy * bw + dx;
            let c0 = buf[dy.saturating_sub(1) * bw + dx];
            let c1 = buf[i];
            let c2 = buf[(dy + 1).min(bh - 1) * bw + dx];
            buf[i] = avg3(c0, c1, c2);
        }
    }
}

/// 半透明毛玻璃圆角背景：原图保存 → 模糊 → 玻璃合成（圆角外恢复原样）。
fn draw_frost_round_rect(x: i32, y: i32, w: i32, h: i32, r: i32) {
    let wu = w as usize;
    let hu = h as usize;
    for dy in 0..hu {
        for dx in 0..wu {
            let sx = x + dx as i32;
            let sy = y + dy as i32;
            let c = if sx >= 0 && sy >= 0 && sx < display_w() as i32 && sy < display_h() as i32 {
                unsafe { BACK_BUF[sy as usize * display_w() + sx as usize] }
            } else {
                0
            };
            unsafe {
                WIDGET_SCRATCH[dy * WIDGET_SCRATCH_W + dx] = c;
            }
        }
    }
    unsafe {
        blur_region(
            &mut BACK_BUF,
            display_w(),
            display_h(),
            x as usize,
            y as usize,
            wu,
            hu,
        );
    }
    for dy in 0..hu {
        for dx in 0..wu {
            let idx = (y + dy as i32) as usize * display_w() + (x + dx as i32) as usize;
            let orig = unsafe { WIDGET_SCRATCH[dy * WIDGET_SCRATCH_W + dx] };
            // 覆盖度：仅四个圆角盒超采样，内部恒为不透明（抗锯齿轮廓）。
            let cov = if (dx < r as usize || dx >= w as usize - r as usize)
                && (dy < r as usize || dy >= h as usize - r as usize)
            {
                glass::rr_coverage(dx as f32, dy as f32, w, h, r)
            } else {
                255
            };
            if cov > 0 {
                let blurred = unsafe { BACK_BUF[idx] };
                let t = blend(orig, blurred, 170);
                // 浅色磨砂：白色着色为主，轻微冷灰避免过曝。
                let d = blend(t, 0x00_FF_FF_FF, 200);
                let d = blend(d, COLOR_DIVIDER, 60);
                unsafe { BACK_BUF[idx] = blend(orig, d, cov) };
            } else {
                unsafe {
                    BACK_BUF[idx] = orig;
                }
            }
        }
    }
    draw_round_rect(x, y, w, h, r, COLOR_BORDER);
}

/// 编辑模式下的小组件背景（实心半透明，避免每帧模糊开销）。
/// `border` 为 1px 圆角描边色（浅色面板用 0xD9DEE6，投影用同色消隐）。
fn draw_glass_solid(x: i32, y: i32, w: i32, h: i32, r: i32, color: u32, alpha: u32, border: u32) {
    for dy in 0..h {
        for dx in 0..w {
            let cov = if (dx < r || dx >= w - r) && (dy < r || dy >= h - r) {
                glass::rr_coverage(dx as f32, dy as f32, w, h, r)
            } else {
                255
            };
            if cov > 0 {
                let sx = x + dx;
                let sy = y + dy;
                if sx >= 0 && sy >= 0 && sx < display_w() as i32 && sy < display_h() as i32 {
                    let idx = sy as usize * display_w() + sx as usize;
                    unsafe {
                        BACK_BUF[idx] = blend(BACK_BUF[idx], color, alpha * cov / 255);
                    }
                }
            }
        }
    }
    draw_round_rect(x, y, w, h, r, border);
}

/// 毛玻璃目标：背景取自 BACK_BUF（文件夹瓦片模式下即已压暗的桌面），
/// 像素经 put_pixel 写入（瓦片模式自动路由到 FOLDER_TILE）。
struct LauncherGlass;
impl GlassTarget for LauncherGlass {
    fn backdrop(&self, x: i32, y: i32) -> u32 {
        if x >= 0 && y >= 0 && x < display_w() as i32 && y < display_h() as i32 {
            unsafe { BACK_BUF[y as usize * display_w() + x as usize] }
        } else {
            0
        }
    }
    fn put(&mut self, x: i32, y: i32, color: u32) {
        put_pixel(x, y, color);
    }
}

/// 星光磨砂面板，共享背景模糊与柔和边缘高光。
fn draw_glass(x: i32, y: i32, w: i32, h: i32, r: i32) {
    glass_rect(
        &mut LauncherGlass,
        x,
        y,
        w,
        h,
        r,
        unsafe { THEME_DARK },
        true,
    );
}

/// 自定义样式液态玻璃面板。
fn draw_glass_style(x: i32, y: i32, w: i32, h: i32, r: i32, st: &GlassStyle) {
    glass_rect_style(&mut LauncherGlass, x, y, w, h, r, st, true);
}

/// 玻璃按键（圆角玻璃方块，锁屏/重命名键盘用）。
fn draw_glass_key(x: i32, y: i32, w: i32, h: i32) {
    let r = (h * 25 / 100).min(12);
    draw_glass(x, y, w, h, r);
}

fn fill_vgrad_masked(x: i32, y: i32, w: i32, h: i32, r: i32, top: u32, bottom: u32) {
    for dy in 0..h {
        let t = ((dy as u32 * 255) / h.max(1) as u32).min(255);
        let row = blend(top, bottom, t);
        for dx in 0..w {
            if in_round_rect(dx, dy, w, h, r) {
                put_pixel(x + dx, y + dy, row);
            }
        }
    }
}

/// 星期（0=周日），1970-01-01 为周四。
fn weekday(days: i64) -> usize {
    ((((days + 4) % 7) + 7) % 7) as usize
}

const WEEK_ZH: [&str; 7] = ["日", "一", "二", "三", "四", "五", "六"];
const WEEK_EN: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTH_EN: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn weekday_label(wd: usize) -> &'static [u8] {
    if unsafe { LANG_ZH } {
        unsafe {
            if WEEK_BUF_LEN != wd + 1 {
                WEEK_BUF[..3].copy_from_slice(b"\xE5\x91\xA8");
                WEEK_BUF[3..].copy_from_slice(WEEK_ZH[wd].as_bytes());
                WEEK_BUF_LEN = wd + 1;
            }
            &WEEK_BUF[..6]
        }
    } else {
        WEEK_EN[wd].as_bytes()
    }
}

/// 时钟小组件（4x2）：表盘 + 指针（秒针实时更新）+ 数字时钟 + 日期。
fn draw_widget_clock(x: i32, y: i32, _w: i32, h: i32) {
    let cx = x + 72;
    let cy = y + h / 2;
    let r = ((h / 2 - 10).min(62)).max(20);
    // 表盘双环：外圈浅灰描边 + 内圈深色主环（浅色玻璃上）。
    draw_circle(cx, cy, r, COLOR_BORDER);
    draw_circle(cx, cy, r - 1, COLOR_TEXT_MAIN);
    for i in 0..12 {
        let a = i as f32 * PI / 6.0;
        let s = fsin(a);
        let c = fcos(a);
        let x1 = cx + (s * (r - 9) as f32) as i32;
        let y1 = cy - (c * (r - 9) as f32) as i32;
        let x2 = cx + (s * r as f32) as i32;
        let y2 = cy - (c * r as f32) as i32;
        draw_line(x1, y1, x2, y2, COLOR_TEXT_DIM);
    }
    let us = wall_us();
    let secs = (us / 1_000_000) as u32;
    let total_min = secs / 60;
    let hh = (total_min / 60) % 24;
    let mm = total_min % 60;
    let ss = secs % 60;
    let ha = ((hh % 12) as f32 + mm as f32 / 60.0) * 30.0 * PI / 180.0;
    let ma = (mm as f32 + ss as f32 / 60.0) * 6.0 * PI / 180.0;
    let sa = ss as f32 * 6.0 * PI / 180.0;
    draw_hand(cx, cy, ha, r * 5 / 10, 3, COLOR_TEXT_MAIN);
    draw_hand(cx, cy, ma, r * 75 / 100, 2, COLOR_TEXT_MAIN);
    draw_hand(cx, cy, sa, r * 88 / 100, 1, 0x00_E7_4C_3C);
    fill_rect(cx - 2, cy - 2, 4, 4, COLOR_TEXT_MAIN);
    // 右侧：数字时钟（HH:MM，8x8 字形 2 倍）+ 日期 + 星期
    let dx0 = cx + r + 16;
    let mut hhmm = [0u8; 5];
    time_hhmm(&mut hhmm);
    draw_big_glyphs(dx0, y + 30, &hhmm, 2, COLOR_TEXT_MAIN);
    let days = secs as i64 / 86400;
    let (_, mo, dd) = civil_from_days(days);
    let wd = weekday(days);
    let mut ds = [0u8; 24];
    let mut n = 0;
    if unsafe { LANG_ZH } {
        n += push_dec(&mut ds[n..], mo);
        ds[n..n + 3].copy_from_slice(b"\xE6\x9C\x88");
        n += 3;
        n += push_dec(&mut ds[n..], dd);
        ds[n..n + 3].copy_from_slice(b"\xE6\x97\xA5");
        n += 3;
        ds[n..n + 6].copy_from_slice(weekday_label(wd));
        n += 6;
    } else {
        ds[n..n + 3].copy_from_slice(MONTH_EN[(mo - 1) as usize].as_bytes());
        n += 3;
        ds[n] = b' ';
        n += 1;
        n += push_dec(&mut ds[n..], dd);
        ds[n] = b' ';
        n += 1;
        ds[n..n + 3].copy_from_slice(WEEK_EN[wd].as_bytes());
        n += 3;
    }
    draw_text_px(dx0, y + 30 + 2 * 8 + 10, &ds[..n], 13.0, COLOR_TEXT_DIM);
}

fn draw_hand(cx: i32, cy: i32, ang: f32, len: i32, width: i32, color: u32) {
    let ex = cx + (fsin(ang) * len as f32) as i32;
    let ey = cy - (fcos(ang) * len as f32) as i32;
    for i in 0..width {
        let off = i as f32 - (width as f32 - 1.0) / 2.0;
        let ox = (fcos(ang) * off) as i32;
        let oy = (fsin(ang) * off) as i32;
        draw_line(cx + ox, cy + oy, ex + ox, ey + oy, color);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum CondIcon {
    Sunny,
    Cloudy,
    Rainy,
    Snowy,
}

fn cond_icon(cond: &[u8]) -> CondIcon {
    if bytes_contains(cond, b"rain") || bytes_contains(cond, b"\xE9\x9B\xA8") {
        CondIcon::Rainy
    } else if bytes_contains(cond, b"snow") || bytes_contains(cond, b"\xE9\x9B\xAA") {
        CondIcon::Snowy
    } else if bytes_contains(cond, b"cloud") || bytes_contains(cond, b"\xE4\xBA\x91") {
        CondIcon::Cloudy
    } else {
        CondIcon::Sunny
    }
}

fn cond_label(cond: &[u8]) -> &'static [u8] {
    match cond_icon(cond) {
        CondIcon::Rainy => {
            if unsafe { LANG_ZH } {
                b"\xE5\xB0\x8F\xE9\x9B\xA8"
            } else {
                b"Rain"
            }
        }
        CondIcon::Snowy => {
            if unsafe { LANG_ZH } {
                b"\xE5\xB0\x8F\xE9\x9B\xAA"
            } else {
                b"Snow"
            }
        }
        CondIcon::Cloudy => {
            if unsafe { LANG_ZH } {
                b"\xE5\xA4\x9A\xE4\xBA\x91"
            } else {
                b"Cloudy"
            }
        }
        CondIcon::Sunny => {
            if unsafe { LANG_ZH } {
                b"\xE6\x99\xB4"
            } else {
                b"Sunny"
            }
        }
    }
}

fn draw_cloud(cx: i32, cy: i32, color: u32) {
    draw_circle(cx - 9, cy, 8, color);
    draw_circle(cx + 2, cy - 4, 10, color);
    draw_circle(cx + 12, cy, 7, color);
    fill_rect(cx - 9, cy, 21, 7, color);
}

fn draw_cond_icon(cond: &[u8], x: i32, y: i32) {
    let cx = x + 20;
    let cy = y + 18;
    match cond_icon(cond) {
        CondIcon::Sunny => {
            draw_circle(cx, cy, 9, 0x00_FF_D0_4D);
            for i in 0..8 {
                let a = i as f32 * PI / 4.0;
                let s = fsin(a);
                let c = fcos(a);
                draw_line(
                    cx + (s * 13.0) as i32,
                    cy - (c * 13.0) as i32,
                    cx + (s * 18.0) as i32,
                    cy - (c * 18.0) as i32,
                    0x00_FF_D0_4D,
                );
            }
        }
        CondIcon::Cloudy => {
            draw_cloud(cx, cy, 0x00_B9_C4_D4);
        }
        CondIcon::Rainy => {
            draw_cloud(cx, cy - 4, 0x00_8F_A3_BF);
            draw_line(cx - 8, cy + 8, cx - 12, cy + 16, 0x00_8F_C8_F0);
            draw_line(cx + 2, cy + 8, cx - 2, cy + 16, 0x00_8F_C8_F0);
            draw_line(cx + 12, cy + 8, cx + 8, cy + 16, 0x00_8F_C8_F0);
        }
        CondIcon::Snowy => {
            draw_cloud(cx, cy - 4, 0x00_B9_C4_D4);
            for i in 0..3 {
                draw_circle(cx - 8 + i * 8, cy + 12, 1, 0x00_9A_A7_B5);
            }
        }
    }
}

/// 天气小组件（2x1）：当前温度 + 天气图标 + 天气文字。
static mut WGT_COND_BUF: [u8; 16] = [0; 16];
static mut WGT_COND_LEN: usize = 0;
static mut WGT_COND_EXP: u64 = 0;

fn draw_widget_weather(x: i32, y: i32, w: i32, h: i32) {
    // 温度/天气文字走 1s TTL 缓存（动画期每帧重绘不再读盘）。
    let temp = read_number_cached(0, WEATHER_TEMP_PATH, 24);
    unsafe {
        let now = now_us();
        if now >= WGT_COND_EXP {
            WGT_COND_EXP = now + 1_000_000;
            WGT_COND_LEN = 0;
            let mut cond = [0u8; 16];
            let cn = read_file(WEATHER_COND_PATH, &mut cond);
            if cn > 0 {
                let cn = (cn as usize).min(WGT_COND_BUF.len());
                WGT_COND_BUF[..cn].copy_from_slice(&cond[..cn]);
                WGT_COND_LEN = cn;
            }
        }
    }
    let cond_s: &[u8] = unsafe {
        if WGT_COND_LEN > 0 {
            &WGT_COND_BUF[..WGT_COND_LEN]
        } else {
            b"sunny"
        }
    };
    // ★ 钳制温度到 3 位数：tb[10] 之后还要放 2 字节「°」(0xC2 0xB0)。
    // temp 来自文件解析（上限 u32::MAX，10 位数字），无钳制时 tb[n]/tb[n+1]
    // 索引越界 panic（launcher 崩溃 = 桌面崩溃）。
    let temp = temp.min(999);
    let mut tb = [0u8; 10];
    let mut n = push_dec(&mut tb, temp);
    tb[n] = 0xC2;
    tb[n + 1] = 0xB0;
    n += 2;
    draw_text_px(x + 12, y + 10, &tb[..n], 26.0, COLOR_TEXT_MAIN);
    draw_text_px(x + 12, y + 40, cond_label(cond_s), 12.0, COLOR_TEXT_DIM);
    draw_cond_icon(cond_s, x + w - 46, y + (h - 44) / 2);
}

/// 日历小组件（2x1）：日期 + 下一个事件。
/// 事件文字走 1s TTL 缓存（第二页动画每帧重绘不再读盘，与天气/电池一致）。
static mut WGT_EVENT_BUF: [u8; 24] = [0; 24];
static mut WGT_EVENT_LEN: usize = 0;
static mut WGT_EVENT_EXP: u64 = 0;

fn draw_widget_calendar(x: i32, y: i32, w: i32, h: i32) {
    let us = wall_us();
    let secs = (us / 1_000_000) as i64;
    let days = secs / 86400;
    let (_, mo, dd) = civil_from_days(days);
    let wd = weekday(days);
    let mut db = [0u8; 4];
    let n = push_dec(&mut db, dd);
    draw_text_px(x + 10, y + 8, &db[..n], 28.0, COLOR_TEXT_MAIN);
    let mut mb = [0u8; 12];
    let mut m = 0;
    if unsafe { LANG_ZH } {
        m += push_dec(&mut mb[m..], mo);
        mb[m..m + 3].copy_from_slice(b"\xE6\x9C\x88");
        m += 3;
    } else {
        mb[m..m + 3].copy_from_slice(MONTH_EN[(mo - 1) as usize].as_bytes());
        m += 3;
    }
    draw_text_px(x + 52, y + 10, &mb[..m], 13.0, COLOR_TEXT_DIM);
    draw_text_px(x + 52, y + 26, weekday_label(wd), 13.0, COLOR_TEXT_DIM);
    unsafe {
        let now = now_us();
        if now >= WGT_EVENT_EXP {
            WGT_EVENT_EXP = now + 1_000_000;
            WGT_EVENT_LEN = 0;
            let mut ev = [0u8; 24];
            let en = read_file(NEXT_EVENT_PATH, &mut ev);
            if en > 0 {
                let en = (en as usize).min(WGT_EVENT_BUF.len());
                WGT_EVENT_BUF[..en].copy_from_slice(&ev[..en]);
                WGT_EVENT_LEN = en;
            }
        }
    }
    let ev_s: &[u8] = unsafe {
        if WGT_EVENT_LEN > 0 {
            &WGT_EVENT_BUF[..WGT_EVENT_LEN]
        } else {
            txt("No events today", "今日暂无安排")
        }
    };
    draw_label_trunc(x + 10, y + h - 20, ev_s, 11.0, w - 20, COLOR_TEXT_DIM);
}

/// 相册小组件（2x2）：轮播最近照片（每 3s 切换，简笔画 + 渐变底色）。
fn draw_widget_gallery(x: i32, y: i32, w: i32, h: i32) {
    let t = unsafe { GALLERY_TICK % 3 };
    let (top, bottom) = match t {
        0 => (0x00_2B_4B_7A, 0x00_0F_1B_33),
        1 => (0x00_4A_2B_6A, 0x00_1E_10_33),
        _ => (0x00_2B_6A_4A, 0x00_10_2B_1E),
    };
    let r = widget_radius(2, 2);
    fill_vgrad_masked(x, y, w, h, r, top, bottom);
    let white = 0x00_E8_EE_F8;
    match t {
        0 => {
            draw_circle(x + w / 2, y + h / 2 - 8, 9, white);
            draw_line(x + 6, y + h - 18, x + w / 2 - 4, y + h / 2 + 10, white);
            draw_line(x + w / 2 - 4, y + h / 2 + 10, x + w - 8, y + h - 18, white);
            draw_line(x + 12, y + h - 12, x + w - 12, y + h - 12, white);
        }
        1 => {
            draw_circle(x + w / 2, y + h / 2 - 6, 6, 0x00_FF_D0_4D);
            for i in 0..6 {
                put_pixel(x + 14 + (i % 3) * 18, y + 14 + (i / 3) * 16, white);
                put_pixel(x + 16 + (i % 3) * 18, y + 16 + (i / 3) * 16, white);
            }
            draw_line(x + 6, y + h - 16, x + w - 6, y + h - 16, white);
        }
        _ => {
            draw_line(x + 10, y + h - 22, x + w - 10, y + h - 22, 0x00_7F_C8_9F);
            draw_line(x + 8, y + h - 14, x + w - 8, y + h - 14, 0x00_7F_C8_9F);
            draw_line(x + 6, y + h - 8, x + w - 6, y + h - 8, 0x00_7F_C8_9F);
        }
    }
    draw_text_px(
        x + 10,
        y + h - 22,
        txt("Recent photos", "最近照片"),
        12.0,
        COLOR_TEXT,
    );
    for i in 0..3 {
        let c = if i as usize == t {
            COLOR_TEXT
        } else {
            0x00_78_85_98
        };
        fill_rect(x + w / 2 - 16 + i as i32 * 13, y + h - 8, 7, 7, c);
    }
}

/// 电池小组件（1x1）：电量 + 充电状态。
fn draw_widget_battery(x: i32, y: i32, w: i32, _h: i32) {
    let level = read_number_cached(1, BATTERY_PATH, 85).min(100);
    let charging = read_number_cached(2, CHARGING_PATH, 0) != 0;
    let bx = x + (w - 30) / 2;
    let by = y + 6;
    // 电池轮廓：浅色玻璃上用深色描边。
    draw_rect(bx, by, 30, 16, COLOR_TEXT_MAIN);
    fill_rect(bx + 30, by + 5, 3, 6, COLOR_TEXT_MAIN);
    let fw = (26 * level / 100).max(2) as i32;
    let fc = if level > 20 { COLOR_ACCENT } else { COLOR_WARN };
    fill_round_rect(bx + 2, by + 2, fw, 12, 3, fc);
    if charging {
        let c = 0x00_FF_D0_4D;
        draw_line(bx + 17, by - 6, bx + 12, by + 8, c);
        draw_line(bx + 12, by + 8, bx + 16, by + 8, c);
        draw_line(bx + 16, by + 8, bx + 13, by + 22, c);
    }
    let mut pb = [0u8; 5];
    let n = push_dec(&mut pb, level);
    pb[n] = b'%';
    let pw = text_width_px(&pb[..n + 1], 12.0);
    draw_text_px(x + (w - pw) / 2, y + 26, &pb[..n + 1], 12.0, COLOR_TEXT_MAIN);
}

fn draw_widget(kind: WidgetKind, x: i32, y: i32, w: i32, h: i32, wc: i32, hc: i32) {
    // 翻页/拖动期：命中整块贴图就只贴不画（见 widget_tile_blit 的说明）。
    if widget_tile_blit(kind, x, y, w, h) {
        return;
    }
    let r = widget_radius(wc, hc);
    if unsafe { EDIT_MODE } {
        // 编辑模式：浅色实心玻璃 + 浅灰描边（避免每帧模糊开销）。
        draw_glass_solid(x, y, w, h, r, COLOR_PANEL_ROW, 220, COLOR_BORDER);
    } else {
        draw_widget_glass_cached(kind, x, y, w, h, r);
    }
    match kind {
        WidgetKind::Clock => draw_widget_clock(x, y, w, h),
        WidgetKind::Weather => draw_widget_weather(x, y, w, h),
        WidgetKind::Calendar => draw_widget_calendar(x, y, w, h),
        WidgetKind::Gallery => draw_widget_gallery(x, y, w, h),
        WidgetKind::Battery => draw_widget_battery(x, y, w, h),
    }
    // 画完就快照：下一帧若仍在动画期且键不变，直接贴这块像素。
    widget_tile_capture(kind, x, y, w, h);
}

/// 小组件点击 → 启动对应应用。
fn widget_launch(kind: WidgetKind) {
    let key = match kind {
        WidgetKind::Clock => "clock",
        WidgetKind::Weather => "weather",
        WidgetKind::Calendar => "calendar",
        WidgetKind::Gallery => "gallery",
        WidgetKind::Battery => "settings",
    };
    if let Some(idx) = app_index_by_key(key) {
        start_launch(idx);
    }
}

// ==================== 桌面编辑器（HyperOS 3：长按空白处编辑桌面） ====================

const EDIT_BAR_W: i32 = 444;
const EDIT_BAR_H: i32 = 104;
fn edit_bar_x() -> i32 { (display_w() as i32 - EDIT_BAR_W) / 2 }
const EDIT_ITEM_NUM: usize = 3;
/// 编辑条入场 200ms（上滑 14px + 淡入）。
const EDIT_MENU_IN_US: u64 = 200_000;
/// 选择卡入场 180ms。
const EDIT_SHEET_IN_US: u64 = 180_000;

fn edit_bar_y() -> i32 {
    dock_y() - EDIT_BAR_H - 14
}

fn edit_item_center(i: usize) -> (i32, i32) {
    let seg = EDIT_BAR_W / EDIT_ITEM_NUM as i32;
    (
        edit_bar_x() + seg * i as i32 + seg / 2,
        edit_bar_y() + 36,
    )
}

fn edit_item_hit(x: i32, y: i32) -> Option<usize> {
    for i in 0..EDIT_ITEM_NUM {
        let (cx, cy) = edit_item_center(i);
        let dx = x - cx;
        let dy = y - cy;
        if dx * dx + dy * dy <= 32 * 32 {
            return Some(i);
        }
    }
    None
}

/// 进入编辑模式（HyperOS 语义）：图标抖动 + 底部编辑条入场。
fn enter_edit_mode() {
    unsafe {
        if EDIT_MODE {
            return;
        }
        EDIT_MODE = true;
        EDIT_MENU = true;
        EDIT_MENU_T0 = now_us();
        EDIT_SHEET = 0;
        NEEDS_REDRAW = true;
    }
}

/// 退出编辑模式（编辑条 / 选择卡一并收起）。
fn exit_edit_mode() {
    unsafe {
        if !EDIT_MODE && !EDIT_MENU && EDIT_SHEET == 0 {
            return;
        }
        EDIT_MODE = false;
        EDIT_MENU = false;
        EDIT_SHEET = 0;
        NEEDS_REDRAW = true;
    }
}

/// 编辑条 / 选择卡入场动画是否进行中（主循环保持重绘判定）。
fn edit_overlay_anim_active(now: u64) -> bool {
    unsafe {
        (EDIT_MENU && now.saturating_sub(EDIT_MENU_T0) < EDIT_MENU_IN_US)
            || (EDIT_SHEET != 0 && now.saturating_sub(EDIT_SHEET_T0) < EDIT_SHEET_IN_US)
    }
}

/// 编辑模式抖动重绘是否到期（~30fps 节流，TCG 慢宿主下整帧太贵）。
fn edit_anim_due(now: u64) -> bool {
    unsafe { EDIT_MODE && now.saturating_sub(EDIT_LAST_FRAME) >= 33_000 }
}

/// 把壁纸序号写回 desktop_meta（"w:N" 标记，与设置应用同格式；缺失时追加）。
fn save_wallpaper_meta(n: usize) {
    unsafe {
        let mut buf = [0u8; 128];
        let len = read_file(DESKTOP_META_PATH, &mut buf);
        if len > 0 {
            let len = len as usize;
            // 先取容量判定所需的信息，再进入可变借用作用域。
            let has_marker = buf[..len]
                .windows(2)
                .any(|w| w[0] == b'w' && w[1] == b':');
            if has_marker {
                let data = &mut buf[..len];
                let mut i = 0usize;
                while i + 2 < data.len() {
                    if data[i] == b'w' && data[i + 1] == b':' {
                        data[i + 2] = b'0' + n as u8;
                        break;
                    }
                    i += 1;
                }
                write_file(DESKTOP_META_PATH, data);
            } else if len + 4 <= buf.len() {
                // 无标记：追加 ",w:N"。
                buf[len] = b',';
                buf[len + 1] = b'w';
                buf[len + 2] = b':';
                buf[len + 3] = b'0' + n as u8;
                write_file(DESKTOP_META_PATH, &buf[..len + 4]);
            }
        } else {
            let m = [b'w', b':', b'0' + n as u8];
            write_file(DESKTOP_META_PATH, &m);
        }
    }
}

/// 应用壁纸选择（ColorOS 交叉淡化动效；玻璃/压暗缓存一并失效）。
fn apply_wallpaper(n: usize) {
    unsafe {
        let old = wallpaper_colors();
        WALLPAPER = n;
        save_wallpaper_meta(n);
        WP_FADE_FROM = old;
        WP_FADE_T0 = now_us();
        WP_FADE_ACTIVE = true;
        REC_BG_OK = false;
        FOLDER_DIM_OK = false;
        NEEDS_REDRAW = true;
    }
}

/// 编辑模式下点击小组件 → 从桌面移除（清位掩码并持久化）。
fn edit_remove_widget(kind: WidgetKind) {
    unsafe {
        let bit = match kind {
            WidgetKind::Clock => 1u32,
            WidgetKind::Weather => 2,
            WidgetKind::Calendar => 4,
            WidgetKind::Gallery => 8,
            WidgetKind::Battery => 16,
        };
        WGT_MASK &= !bit;
        save_number(WIDGETS_MASK_PATH, WGT_MASK);
        rebuild_pages();
        layout_current();
        show_toast(txt("Widget removed", "小组件已移除"));
        NEEDS_REDRAW = true;
    }
}

/// 打开编辑器选择卡（0=壁纸 1=小组件 2=桌面设置 → EDIT_SHEET 1..=3）。
fn edit_open_sheet(menu_idx: usize) {
    unsafe {
        EDIT_SHEET = menu_idx as u8 + 1;
        EDIT_SHEET_T0 = now_us();
        SHEET_WALL = WALLPAPER;
        SHEET_WGT_MASK = WGT_MASK;
        SHEET_GRID = GRID_COLS;
        NEEDS_REDRAW = true;
    }
}

fn close_edit_sheet() {
    unsafe {
        if EDIT_SHEET != 0 {
            EDIT_SHEET = 0;
            NEEDS_REDRAW = true;
        }
    }
}

/// 选择卡条目（标题, 选项, 多选）。
fn edit_sheet_spec() -> (&'static [u8], [&'static [u8]; 5], usize, bool) {
    unsafe {
        match EDIT_SHEET {
            1 => (
                txt("Wallpaper", "壁纸"),
                [
                    txt("Sky Blue", "晨曦蓝"),
                    txt("Mint Green", "薄荷绿"),
                    txt("Sunset Orange", "暖阳橙"),
                    txt("Nebula Purple", "星云紫"),
                    b"",
                ],
                4,
                false,
            ),
            2 => (
                txt("Widgets", "小组件"),
                [
                    txt("Clock", "时钟"),
                    txt("Weather", "天气"),
                    txt("Calendar", "日历"),
                    txt("Photos", "相册"),
                    txt("Battery", "电池"),
                ],
                5,
                true,
            ),
            _ => (
                txt("Home settings", "桌面设置"),
                [txt("Grid 4x6", "网格 4x6"), txt("Grid 5x6", "网格 5x6"), b"", b"", b""],
                2,
                false,
            ),
        }
    }
}

/// 选择卡选中态（壁纸 = 暂存值，小组件 = 位掩码，桌面设置 = 当前列数）。
fn edit_sheet_sel(n: usize) -> u32 {
    unsafe {
        match EDIT_SHEET {
            1 => (SHEET_WALL as u32).min((n.max(1) - 1) as u32),
            2 => SHEET_WGT_MASK,
            _ => {
                if GRID_COLS == 5 {
                    1
                } else {
                    0
                }
            }
        }
    }
}

/// 确认选择卡：提交临时状态并关闭。
fn edit_sheet_confirm() {
    unsafe {
        match EDIT_SHEET {
            1 => apply_wallpaper(SHEET_WALL),
            2 => {
                WGT_MASK = SHEET_WGT_MASK & 0x1F;
                save_number(WIDGETS_MASK_PATH, WGT_MASK);
                rebuild_pages();
                layout_current();
                NEEDS_REDRAW = true;
            }
            _ => {
                let cols = if SHEET_GRID == 5 { 5 } else { 4 };
                if GRID_COLS != cols {
                    GRID_COLS = cols;
                    save_number(GRID_PATH, GRID_COLS as u32);
                    layout_current();
                }
                NEEDS_REDRAW = true;
            }
        }
        EDIT_SHEET = 0;
    }
}

/// 选择卡点击（模态：吞掉全部点击）。
fn edit_sheet_tap(x: i32, y: i32) {
    unsafe {
        let (_, _items, n, _multi) = edit_sheet_spec();
        let w = dialog::DLG_W;
        let h =
            dialog::DLG_TITLE_H + n as i32 * dialog::DLG_OPT_H + dialog::DLG_BTN_H;
        let (px, py) = dialog::center_rect(display_w() as i32, display_h() as i32, w, h);
        let opts_top = py + dialog::DLG_TITLE_H;
        if let Some(idx) = dialog::hit_options(x, y, px, opts_top, w, n) {
            match EDIT_SHEET {
                1 => SHEET_WALL = idx,
                2 => SHEET_WGT_MASK ^= 1 << idx,
                _ => {
                    // 桌面设置：单选即应用并关闭（OriginOS 快捷语义）。
                    SHEET_GRID = if idx == 1 { 5 } else { 4 };
                    edit_sheet_confirm();
                    return;
                }
            }
            NEEDS_REDRAW = true;
            return;
        }
        match dialog::hit_buttons(px, py + h - dialog::DLG_BTN_H, w, x, y) {
            Some(false) => close_edit_sheet(),
            Some(true) => edit_sheet_confirm(),
            None => {
                if dialog::outside(x, y, px, py, w, h) {
                    close_edit_sheet();
                }
            }
        }
    }
}

/// 编辑条上的图标（壁纸 / 小组件 / 桌面设置，程序化几何绘制）。
fn draw_edit_icon(i: usize, cx: i32, cy: i32) {
    let main = COLOR_TEXT_MAIN;
    match i {
        0 => {
            // 壁纸：相框 + 太阳 + 山。
            draw_round_rect(cx - 17, cy - 13, 34, 26, 6, main);
            for dy in -4..=4 {
                for dx in -4..=4 {
                    if dx * dx + dy * dy <= 14 {
                        put_pixel(cx - 7 + dx, cy - 6 + dy, COLOR_ACCENT);
                    }
                }
            }
            draw_line(cx - 13, cy + 9, cx - 2, cy - 4, main);
            draw_line(cx - 2, cy - 4, cx + 13, cy + 9, main);
        }
        1 => {
            // 小组件：2x2 圆角方块。
            for (ox, oy) in [(-14i32, -14i32), (2, -14), (-14, 2), (2, 2)] {
                fill_round_rect(cx + ox, cy + oy, 12, 12, 4, main);
            }
        }
        _ => {
            // 桌面设置：齿轮（圆环 + 齿 + 中芯）。
            draw_circle(cx, cy, 11, main);
            for k in 0..8 {
                let a = k as f32 * PI / 4.0;
                let s = fsin(a);
                let c = fcos(a);
                draw_line(
                    cx + (s * 11.0) as i32,
                    cy - (c * 11.0) as i32,
                    cx + (s * 16.0) as i32,
                    cy - (c * 16.0) as i32,
                    main,
                );
            }
            for dy in -3..=3 {
                for dx in -3..=3 {
                    if dx * dx + dy * dy <= 8 {
                        put_pixel(cx + dx, cy + dy, main);
                    }
                }
            }
        }
    }
}

/// 底部编辑条（HyperOS 3 风格：磨砂圆角条 + 三个圆形功能按钮）。
fn draw_edit_menu() {
    unsafe {
        let now = now_us();
        let t = (now.saturating_sub(EDIT_MENU_T0) as f32 / EDIT_MENU_IN_US as f32).min(1.0);
        let e = Easing::FastOutSlowIn.sample(t);
        if e <= 0.01 {
            return;
        }
        let dy = (14.0 * (1.0 - e)) as i32;
        let prev = PIX_ALPHA;
        PIX_ALPHA = (255.0 * e) as u32;
        let by = edit_bar_y() + dy;
        draw_glass(edit_bar_x(), by, EDIT_BAR_W, EDIT_BAR_H, 26);
        let labels: [&[u8]; EDIT_ITEM_NUM] = [
            txt("Wallpaper", "壁纸"),
            txt("Widgets", "小组件"),
            txt("Home settings", "桌面设置"),
        ];
        for i in 0..EDIT_ITEM_NUM {
            let (cx0, cy0) = edit_item_center(i);
            let cx = cx0;
            let cy = cy0 + dy;
            draw_glass(cx - 28, cy - 28, 56, 56, 28);
            draw_edit_icon(i, cx, cy);
            let lw = text_width_px(labels[i], 11.0);
            draw_text_px(cx - lw / 2, cy + 34, labels[i], 11.0, COLOR_TEXT_MAIN);
        }
        PIX_ALPHA = prev;
    }
}

/// launcher 管线适配 shared/dialog（put_pixel 自带 PIX_ALPHA 全局淡入）。
struct DlgUi;

impl dialog::DialogUi for DlgUi {
    fn put(&mut self, x: i32, y: i32, color: u32) {
        put_pixel(x, y, color);
    }
    fn back(&self, x: i32, y: i32) -> u32 {
        if x >= 0 && y >= 0 && x < display_w() as i32 && y < display_h() as i32 {
            unsafe { BACK_BUF[y as usize * display_w() + x as usize] }
        } else {
            0
        }
    }
    fn text(&mut self, x: i32, y: i32, s: &[u8], px: f32, color: u32) {
        draw_text_px(x, y, s, px, color);
    }
    fn text_bold(&mut self, x: i32, y: i32, s: &[u8], px: f32, color: u32) {
        draw_text_px(x, y, s, px, color);
    }
    fn text_w(&self, s: &[u8], px: f32) -> i32 {
        text_width_px(s, px)
    }
    fn text_top(&self, px: f32, cy: i32) -> i32 {
        cy - (px as i32 + 1) / 2
    }
    fn fill_row(&mut self, y: i32, x0: i32, x1: i32, color: u32, alpha: u32) {
        if y < 0 || y >= display_h() as i32 || x1 <= x0 {
            return;
        }
        let xa = x0.max(0);
        let xb = x1.min(display_w() as i32);
        if xb <= xa {
            return;
        }
        // 选择卡入场期间跟随 PIX_ALPHA 整体淡入（与卡片/文字一致）。
        unsafe {
            let a = alpha.min(255) * PIX_ALPHA.min(255) / 255;
            if a == 0 {
                return;
            }
            let base = y as usize * display_w();
            for idx in base + xa as usize..base + xb as usize {
                BACK_BUF[idx] = blend(BACK_BUF[idx], color, a);
            }
        }
    }
}

fn dlg_fill(
    _ui: &mut dyn dialog::DialogUi,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    r: i32,
    c: u32,
    _a: u32,
) {
    fill_round_rect(x, y, w, h, r, c);
}

fn dlg_stroke(
    _ui: &mut dyn dialog::DialogUi,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    r: i32,
    c: u32,
    a: u32,
) {
    glass::smooth_stroke_rr(&mut LauncherSmooth, x, y, w, h, r, c, a);
}

/// OriginOS 风格选择卡（壁纸 / 小组件 / 桌面设置）。
fn draw_edit_sheet() {
    unsafe {
        let now = now_us();
        let t = (now.saturating_sub(EDIT_SHEET_T0) as f32 / EDIT_SHEET_IN_US as f32).min(1.0);
        let e = Easing::FastOutSlowIn.sample(t);
        if e <= 0.01 {
            return;
        }
        let (title, items, n, _multi) = edit_sheet_spec();
        let w = dialog::DLG_W;
        let h = dialog::DLG_TITLE_H + n as i32 * dialog::DLG_OPT_H + dialog::DLG_BTN_H;
        let (x, y) = dialog::center_rect(display_w() as i32, display_h() as i32, w, h);
        let prev = PIX_ALPHA;
        PIX_ALPHA = (255.0 * e) as u32;
        let mut ui = DlgUi;
        dialog::scrim(&mut ui, display_w() as i32, display_h() as i32, 115);
        dialog::draw_card(&mut ui, dlg_fill, dlg_stroke, x, y, w, h);
        dialog::draw_title(&mut ui, x, y, w, title);
        let sel = edit_sheet_sel(n);
        dialog::draw_options(&mut ui, x, y + dialog::DLG_TITLE_H, w, &items[..n], sel, EDIT_SHEET == 2);
        dialog::draw_buttons(
            &mut ui,
            x,
            y + h - dialog::DLG_BTN_H,
            w,
            txt("Cancel", "取消"),
            Some((txt("OK", "确定"), false)),
        );
        PIX_ALPHA = prev;
    }
}

// ==================== 文件夹 ====================

fn folder_panel_rect() -> (i32, i32, i32, i32) {
    (
        (display_w() as i32 - FOLDER_PANEL_W as i32) / 2,
        (sys_nav::nav_y() - FOLDER_PANEL_H as i32) / 2,
        FOLDER_PANEL_W as i32,
        FOLDER_PANEL_H as i32,
    )
}

fn folder_icon_center() -> (i32, i32) {
    unsafe {
        let cols = GRID_COLS;
        for page in 0..PAGE_COUNT {
            let mut placed = [PlacedItem::zero(); MAX_PAGE_ITEMS];
            let n = layout_page(&PAGES[page], cols, &mut placed);
            for i in 0..n {
                if let ItemKind::Folder = placed[i].kind {
                    let (x, y, w, h) = item_rect(&placed[i], cols);
                    return (x + w / 2, y + h / 2);
                }
            }
        }
    }
    (display_w() as i32 / 2, display_h() as i32 / 2)
}

/// 全屏压暗（blend(c, 0x00050A14, 150)），文件夹打开时使用。
fn dim_screen() {
    unsafe {
        if !DIM_LUT_READY {
            for v in 0..256u32 {
                DIM_LUT[v as usize] = ((v * 105 + 5 * 150) / 255) << 16
                    | ((v * 105 + 10 * 150) / 255) << 8
                    | ((v * 105 + 20 * 150) / 255);
            }
            DIM_LUT_READY = true;
        }
        for i in 0..display_w() * display_h() {
            let c = BACK_BUF[i];
            BACK_BUF[i] = (DIM_LUT[((c >> 16) & 0xFF) as usize] << 16)
                | (DIM_LUT[((c >> 8) & 0xFF) as usize] << 8)
                | DIM_LUT[(c & 0xFF) as usize];
        }
    }
}

/// 构建文件夹面板瓦片：捕获（已压暗的）桌面 → 模糊玻璃 → 内容（名称/3x3 图标）。
fn folder_build_tile() {
    unsafe {
        let (px, py, pw, ph) = folder_panel_rect();
        FOLDER_TILE_X = px;
        FOLDER_TILE_Y = py;
        // 1. 原图（已压暗的桌面）→ FOLDER_ORIG
        for dy in 0..ph {
            for dx in 0..pw {
                let sx = px + dx;
                let sy = py + dy;
                let c = if sx >= 0 && sy >= 0 && sx < display_w() as i32 && sy < display_h() as i32 {
                    BACK_BUF[sy as usize * display_w() + sx as usize]
                } else {
                    0
                };
                FOLDER_ORIG[dy as usize * FOLDER_PANEL_W + dx as usize] = c;
            }
        }
        // 2-3. 液态玻璃面板：先复制原图（圆角外保持原样），再以统一玻璃样式
        //      覆盖圆角内部（模糊源 = BACK_BUF 中已压暗的桌面）。
        FOLDER_TILE.copy_from_slice(&FOLDER_ORIG);
        FOLDER_TILE_ACTIVE = true;
        draw_glass(px, py, pw, ph, FOLDER_RADIUS);
        FOLDER_TILE_ACTIVE = false;
        // 4. 内容（名称 + 3x3 图标 + 提示）
        FOLDER_TILE_ACTIVE = true;
        let name = folder_name_bytes();
        let nw = text_width_px(name, FOLDER_NAME_PX);
        draw_text_px(
            px + (pw - nw) / 2,
            py + 26,
            name,
            FOLDER_NAME_PX,
            COLOR_TEXT_MAIN,
        );
        let hint = txt("Tap name to rename", "点击名称重命名");
        let hw = text_width_px(hint, 11.0);
        draw_text_px(px + (pw - hw) / 2, py + 52, hint, 11.0, COLOR_TEXT_DIM);
        let cell = FOLDER_ICON + 16;
        let ox = px + (pw - (3 * cell - 16)) / 2;
        let oy = py + 88;
        for i in 0..FOLDER_COUNT {
            let col = (i % 3) as i32;
            let row = (i / 3) as i32;
            let ix = ox + col * cell;
            let iy = oy + row * cell;
            let app = &APPS[FOLDER_APPS[i]];
            draw_app_icon(app, ix, iy, FOLDER_ICON);
            let name = app.display_name().as_bytes();
            let w = text_width_px(name, 11.0);
            let maxw = (cell - 4).min(CELL_W);
            if w > maxw {
                draw_label_trunc(
                    ix + (FOLDER_ICON - maxw) / 2,
                    iy + FOLDER_ICON + 2,
                    name,
                    11.0,
                    maxw,
                    COLOR_TEXT_DIM,
                );
            } else {
                draw_text_px(
                    ix + (FOLDER_ICON - w) / 2,
                    iy + FOLDER_ICON + 2,
                    name,
                    11.0,
                    COLOR_TEXT_DIM,
                );
            }
        }
        if FOLDER_COUNT == 0 {
            let empty = txt("Folder is empty", "文件夹为空");
            let ew = text_width_px(empty, 13.0);
            draw_text_px(px + (pw - ew) / 2, oy + 100, empty, 13.0, COLOR_TEXT_DIM);
        }
        let foot = txt("Tap outside to close", "点击外部关闭");
        let fw = text_width_px(foot, 12.0);
        draw_text_px(px + (pw - fw) / 2, py + ph - 38, foot, 12.0, COLOR_TEXT_DIM);
        FOLDER_TILE_ACTIVE = false;
        FOLDER_TILE_DIRTY = false;
    }
}

/// 把面板瓦片以 `s` 缩放、锚点 `(ax, ay)` 绘制（350ms 弹簧打开动画）。
fn folder_blit(s: f32, ax: i32, ay: i32) {
    if s <= 0.02 {
        return;
    }
    let pw = FOLDER_PANEL_W as i32;
    let ph = FOLDER_PANEL_H as i32;
    let half_w = (pw as f32 * s * 0.5) as i32;
    let half_h = (ph as f32 * s * 0.5) as i32;
    let x0 = ax - half_w;
    let y0 = ay - half_h;
    let x1 = ax + half_w;
    let y1 = ay + half_h;
    let step = if s > 0.9 { 1 } else { 2 };
    let mut oy = y0;
    while oy <= y1 {
        let mut ox = x0;
        while ox <= x1 {
            let lx = ((ox - ax) as f32 / s + pw as f32 * 0.5) as usize;
            let ly = ((oy - ay) as f32 / s + ph as f32 * 0.5) as usize;
            if lx < FOLDER_PANEL_W && ly < FOLDER_PANEL_H {
                let c = unsafe { FOLDER_TILE[ly * FOLDER_PANEL_W + lx] };
                put_pixel(ox, oy, c);
                if step == 2 {
                    if ox + 1 <= x1 {
                        put_pixel(ox + 1, oy, c);
                    }
                    if oy + 1 <= y1 {
                        put_pixel(ox, oy + 1, c);
                        if ox + 1 <= x1 {
                            put_pixel(ox + 1, oy + 1, c);
                        }
                    }
                }
            }
            ox += step;
        }
        oy += step;
    }
}

fn folder_start_open() {
    unsafe {
        if FOLDER_PHASE != FolderPhase::Closed || MOTION.phase != Phase::Idle {
            return;
        }
        FOLDER_PHASE = FolderPhase::Opening;
        FOLDER_ANIM = Spring::folder();
        FOLDER_ANIM.pos = 0.1;
        FOLDER_ANIM.target = 1.0;
        FOLDER_ANIM.vel = 0.0;
        FOLDER_LAST_T = now_us();
        let (ax, ay) = folder_icon_center();
        FOLDER_ANCHOR_X = ax;
        FOLDER_ANCHOR_Y = ay;
        FOLDER_TILE_DIRTY = true;
        FOLDER_DIM_OK = false;
        NEEDS_REDRAW = true;
        print("[launcher] 已打开文件夹\n");
    }
}

fn folder_start_close() {
    unsafe {
        if FOLDER_PHASE != FolderPhase::Open && FOLDER_PHASE != FolderPhase::Opening {
            return;
        }
        FOLDER_PHASE = FolderPhase::Closing;
        FOLDER_ANIM = Spring::folder();
        FOLDER_ANIM.pos = 1.0;
        FOLDER_ANIM.target = 0.1;
        FOLDER_ANIM.vel = 0.0;
        FOLDER_LAST_T = now_us();
        NEEDS_REDRAW = true;
    }
}

/// 文件夹内容命中测试（3x3 图标网格）。
fn folder_hit(x: i32, y: i32) -> Option<usize> {
    unsafe {
        let (px, py, pw, _) = folder_panel_rect();
        let cell = FOLDER_ICON + 16;
        let ox = px + (pw - (3 * cell - 16)) / 2;
        let oy = py + 88;
        for i in 0..FOLDER_COUNT {
            let col = (i % 3) as i32;
            let row = (i / 3) as i32;
            let ix = ox + col * cell;
            let iy = oy + row * cell;
            if x >= ix && x < ix + FOLDER_ICON && y >= iy && y < iy + FOLDER_ICON {
                return Some(FOLDER_APPS[i]);
            }
        }
    }
    None
}

// ==================== 文件夹重命名键盘 ====================

const KB_Y0: i32 = 704;
const KB: [[u8; 10]; 4] = [
    *b"QWERTYUIOP",
    [b'A', b'S', b'D', b'F', b'G', b'H', b'J', b'K', b'L', 0],
    [b'Z', b'X', b'C', b'V', b'B', b'N', b'M', b' ', 1, 0],
    *b"1234567890",
];

fn rename_open() {
    unsafe {
        RENAME_BUF.copy_from_slice(&FOLDER_NAME);
        RENAME_LEN = FOLDER_NAME_LEN;
        RENAME_OPEN = true;
        NEEDS_REDRAW = true;
    }
}

fn rename_key_hit(x: i32, y: i32) {
    unsafe {
        let row = ((y - KB_Y0) / 48) as usize;
        let col = (x / 54) as usize;
        if row >= 4 || col >= 10 {
            return;
        }
        let v = KB[row][col];
        match v {
            0 => {
                if RENAME_LEN > 0 {
                    RENAME_LEN -= 1;
                }
            }
            1 => {
                FOLDER_NAME[..RENAME_LEN].copy_from_slice(&RENAME_BUF[..RENAME_LEN]);
                FOLDER_NAME_LEN = RENAME_LEN;
                if !write_file(FOLDER_NAME_PATH, &FOLDER_NAME[..FOLDER_NAME_LEN]) {
                    show_toast(txt("Failed to save name", "保存失败"));
                }
                RENAME_OPEN = false;
                FOLDER_TILE_DIRTY = true;
            }
            _ => {
                if RENAME_LEN < RENAME_BUF.len() {
                    RENAME_BUF[RENAME_LEN] = v;
                    RENAME_LEN += 1;
                }
            }
        }
        NEEDS_REDRAW = true;
    }
}

fn draw_rename_panel() {
    // 液态玻璃重命名面板（模糊桌面 + 浅色着色，深字浅玻璃按键）。
    draw_glass(0, 640, display_w() as i32, 264, 0);
    let title = txt("Rename folder", "重命名文件夹");
    draw_text_px(16, 616, title, 13.0, COLOR_TEXT_MAIN);
    let name = unsafe { &RENAME_BUF[..RENAME_LEN] };
    let w = text_width_px(name, 20.0);
    let nx = (display_w() as i32 - w) / 2;
    draw_text_px(nx, 650, name, 20.0, COLOR_TEXT_MAIN);
    draw_line(nx + w + 2, 654, nx + w + 2, 672, COLOR_ACCENT);
    for row in 0..4 {
        for col in 0..10 {
            let kx = col * 54;
            let ky = KB_Y0 + row * 48;
            // 液态玻璃按键。
            draw_glass_key(kx + 1, ky + 1, 52, 46);
            let v = KB[row as usize][col as usize];
            let label: &[u8] = match v {
                0 => txt("DEL", "删"),
                1 => txt("OK", "确定"),
                b' ' => txt("SPACE", "空格"),
                _ => core::slice::from_ref(&v),
            };
            let lw = text_width_px(label, 14.0);
            draw_text_px(kx + (52 - lw) / 2, ky + 15, label, 14.0, COLOR_TEXT_MAIN);
        }
    }
}

// ==================== 编辑模式拖拽 ====================

fn on_press(x: i32, y: i32) {
    unsafe {
        if EDIT_MODE && FOLDER_PHASE == FolderPhase::Closed && !RENAME_OPEN {
            if let Some(p) = hit_item(x, y) {
                if let ItemKind::App(app) = p.kind {
                    DRAG_ACTIVE = true;
                    DRAG_ITEM = p.index;
                    DRAG_APP = app;
                    DRAG_MOVED = false;
                    DRAG_X = x;
                    DRAG_Y = y;
                    NEEDS_REDRAW = true;
                }
            }
        } else if FOLDER_PHASE == FolderPhase::Closed && !RENAME_OPEN {
            if let Some(app) = hit_launchable(x, y) {
                start_press(app);
            }
        }
    }
}

/// 文件夹弹簧动画推进（打开/关闭，350ms）；返回是否仍在动画中。
fn folder_advance(now: u64) -> bool {
    unsafe {
        match FOLDER_PHASE {
            FolderPhase::Opening | FolderPhase::Closing => {
                let dt_ms = now.saturating_sub(FOLDER_LAST_T).max(1) as f32 / 1000.0;
                FOLDER_LAST_T = now;
                if FOLDER_ANIM.step_ms(dt_ms) {
                    FOLDER_ANIM.pos = FOLDER_ANIM.target;
                    if FOLDER_PHASE == FolderPhase::Opening {
                        FOLDER_PHASE = FolderPhase::Open;
                    } else {
                        FOLDER_PHASE = FolderPhase::Closed;
                        if FOLDER_LAUNCH != usize::MAX {
                            let app = FOLDER_LAUNCH;
                            FOLDER_LAUNCH = usize::MAX;
                            start_launch(app);
                        }
                        NEEDS_REDRAW = true;
                    }
                }
                true
            }
            _ => false,
        }
    }
}

/// 编辑模式松手：移动则换位 / 移入文件夹，未移动则视为点击移除。
fn edit_drop(x: i32, y: i32) {
    unsafe {
        if DRAG_ITEM == usize::MAX {
            return;
        }
        let page = CURRENT_PAGE;
        let drag_app = DRAG_APP;
        let drag_item = DRAG_ITEM;
        if !DRAG_MOVED {
            DRAG_ACTIVE = false;
            DRAG_ITEM = usize::MAX;
            DRAG_APP = usize::MAX;
            if drag_app != usize::MAX {
                remove_app(drag_app);
            }
            return;
        }
        layout_current();
        let cols = GRID_COLS;
        let mut target: Option<(usize, ItemKind)> = None;
        for i in 0..PLACED_COUNT {
            let p = PLACED[i];
            if p.index == drag_item {
                continue;
            }
            let (ix, iy, iw, ih) = item_rect(&p, cols);
            if x >= ix && x < ix + iw && y >= iy && y < iy + ih {
                target = Some((p.index, p.kind));
                break;
            }
        }
        match target {
            Some((t_idx, ItemKind::App(_))) => {
                let a = core::ptr::addr_of_mut!(PAGES[page].items[drag_item]);
                let b = core::ptr::addr_of_mut!(PAGES[page].items[t_idx]);
                let tmp = core::ptr::read(a);
                core::ptr::write(a, core::ptr::read(b));
                core::ptr::write(b, tmp);
                show_toast(txt("App moved", "应用已移动"));
            }
            Some((_, ItemKind::Folder)) => {
                let mut dup = false;
                for i in 0..FOLDER_COUNT {
                    if FOLDER_APPS[i] == drag_app {
                        dup = true;
                    }
                }
                if dup {
                    show_toast(txt("Already in folder", "已在文件夹"));
                } else if FOLDER_COUNT < FOLDER_MAX && drag_app != usize::MAX {
                    FOLDER_APPS[FOLDER_COUNT] = drag_app;
                    FOLDER_COUNT += 1;
                    for i in 0..PAGES[page].count {
                        if PAGES[page].items[i].kind == ItemKind::App(drag_app) {
                            let a = core::ptr::addr_of_mut!(PAGES[page].items[i]);
                            core::ptr::write(
                                a,
                                core::ptr::read(core::ptr::addr_of!(
                                    PAGES[page].items[PAGES[page].count - 1]
                                )),
                            );
                            PAGES[page].count -= 1;
                            break;
                        }
                    }
                    show_toast(txt("Moved to folder", "已移入文件夹"));
                    FOLDER_TILE_DIRTY = true;
                } else {
                    show_toast(txt("Folder is full", "文件夹已满"));
                }
            }
            _ => {
                show_toast(txt("Snapped back", "已回到原位"));
            }
        }
        DRAG_ACTIVE = false;
        DRAG_MOVED = false;
        DRAG_ITEM = usize::MAX;
        DRAG_APP = usize::MAX;
        NEEDS_REDRAW = true;
    }
}

/// 鼠标长按 → 进入编辑模式（与触摸长按一致：图标或桌面空白处）。
fn mouse_long_press(x: i32, y: i32) {
    unsafe {
        if EDIT_MODE || FOLDER_PHASE != FolderPhase::Closed || RENAME_OPEN {
            return;
        }
        // 控制中心/通知中心展开时不进编辑模式（鼠标长按是主循环按
        // MOUSE_DOWN 计时触发的，不经过手势分类，需要显式判定；
        // 触摸路径在 on_blank 分支已有同款检查）。
        if control_center::cc_visible() {
            return;
        }
        let on_blank = match hit_item(x, y) {
            Some(p) => matches!(p.kind, ItemKind::App(_)),
            None => hit_dock(x, y).is_none() && y >= STATUS_H && y < dock_y(),
        };
        if on_blank {
            enter_edit_mode();
        }
    }
}

// ==================== 锁屏渲染 ====================

/// 以 `scale` 倍放大绘制单个 8x8 字形（锁屏大时钟用）。
fn draw_big_glyph(x: i32, y: i32, c: u8, scale: i32, color: u32) {
    let g = glyph(c);
    for (row, bits) in g.iter().enumerate() {
        for col in 0..8 {
            if bits & (0x80 >> col) != 0 {
                fill_rect(
                    x + col as i32 * scale,
                    y + row as i32 * scale,
                    scale,
                    scale,
                    color,
                );
            }
        }
    }
}

/// 居中绘制一行 8x8 字形文本（scale 放大）。
fn draw_big_text(cx: i32, y: i32, s: &[u8], scale: i32, color: u32) {
    let total_w = s.len() as i32 * 8 * scale;
    let mut x = cx - total_w / 2;
    for &c in s {
        draw_big_glyph(x, y, c, scale, color);
        x += 8 * scale;
    }
}

/// 8x8 字形文本按浮点倍率居中绘制（最近邻采样）。经 put_pixel 落笔，
/// 因此支持 PIX_ALPHA 整体透明度（fill_rect 快路径不吃 PIX_ALPHA）。
/// 供锁屏分钟切换（双时刻错位淡入淡出）与解锁时钟「先扩后散」使用。
fn draw_big_text_f(cx: i32, y: i32, s: &[u8], scale: f32, color: u32) {
    if !(scale > 0.0) {
        return;
    }
    let gw = ((8.0 * scale + 0.5) as i32).max(1);
    let total_w = s.len() as i32 * gw;
    let mut x = cx - total_w / 2;
    for &c in s {
        let g = glyph(c);
        for oy in 0..gw {
            let sy = (oy as f32 / scale) as usize;
            if sy >= 8 {
                break;
            }
            let bits = g[sy];
            if bits == 0 {
                continue;
            }
            for ox in 0..gw {
                let sx = (ox as f32 / scale) as usize;
                if sx < 8 && bits & (0x80 >> sx) != 0 {
                    put_pixel(x + ox, y + oy, color);
                }
            }
        }
        x += gw;
    }
}

/// 左对齐绘制一行 8x8 字形文本（scale 放大）。
fn draw_big_glyphs(mut x: i32, y: i32, s: &[u8], scale: i32, color: u32) {
    for &c in s {
        draw_big_glyph(x, y, c, scale, color);
        x += 8 * scale;
    }
}

/// 天数（自 1970-01-01）→ (年, 月, 日)（Howard Hinnant civil_from_days）。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 把 u32 写为十进制数字（不补零），返回字节数。
fn push_dec(buf: &mut [u8], mut v: u32) -> usize {
    let mut tmp = [0u8; 12];
    let mut i = tmp.len();
    if v == 0 {
        tmp[i - 1] = b'0';
        i -= 1;
    } else {
        while v > 0 {
            i -= 1;
            tmp[i] = b'0' + (v % 10) as u8;
            v /= 10;
        }
    }
    let n = tmp.len() - i;
    // 容量感知：放不下时截断到 buf.len()（此前 buf[..n] 直接 panic）。
    let k = n.min(buf.len());
    buf[..k].copy_from_slice(&tmp[tmp.len() - k..]);
    k
}

/// 锁屏界面布局常量。
const LOCK_KEY_W: i32 = 76;
const LOCK_KEY_H: i32 = 58;
const LOCK_KEY_GAP: i32 = 14;
fn lock_pad_x() -> i32 { (display_w() as i32 - (3 * LOCK_KEY_W + 2 * LOCK_KEY_GAP)) / 2 }
const LOCK_PAD_Y: i32 = 560;
/// 图案 3x3 点阵布局。
const LOCK_PAT_R: i32 = 20;
const LOCK_PAT_GAP: i32 = 84;
fn lock_pat_x0() -> i32 { (display_w() as i32 - 2 * LOCK_PAT_GAP) / 2 }
const LOCK_PAT_Y0: i32 = 430;

/// 图案点 (i:0..=8) 的屏幕坐标。
fn lock_pat_center(i: usize) -> (i32, i32) {
    let row = (i / 3) as i32;
    let col = (i % 3) as i32;
    (
        lock_pat_x0() + col * LOCK_PAT_GAP,
        LOCK_PAT_Y0 + row * LOCK_PAT_GAP,
    )
}

/// 渲染锁屏：深色壁纸 + 大时钟 + 日期 + 解锁区（静态锁定态）。
fn render_lock_screen() {
    draw_lock_background(0);
    draw_lock_content(0);
    // 状态栏时间（保持可见）。
    draw_status_bar();
}

/// 锁屏背景：垂直渐变整层绘制，整体垂直偏移 `off`（≤ 0，0 = 覆盖全屏）。
/// 深色主题 = 深蓝（顶层 #101527 → 底层 #1B2436）；浅色主题 = 浅灰蓝
/// （#F7FAFD → #E7EFF7），与 OOBE/桌面保持一致。
/// 不用 draw_background + 双重压暗（每帧 ~150 万次混合/查表），
/// 渐变按行预计算后整行直写，锁屏首帧显著更快。
/// 转场时仅绘制层覆盖的屏幕行（层上移出屏的部分露出下方桌面）。
fn draw_lock_background(off: i32) {
    let key = wallpaper_colors();
    unsafe {
        if BG_KEY != key {
            glass::starlight::paint(&mut BG_BUF, display_w(), display_h(),
                (0, 0, display_w() as i32, display_h() as i32), key);
            BG_KEY = key;
        }
        let start = off.max(0).min(display_h() as i32);
        let end = (display_h() as i32 + off).clamp(0, display_h() as i32);
        for y in start..end {
            let src = (y - off) as usize * display_w();
            let dst = y as usize * display_w();
            BACK_BUF[dst..dst + display_w()].copy_from_slice(&BG_BUF[src..src + display_w()]);
        }
    }
}

/// 锁屏内容层：时钟/日期/锁图标/提示/指示点/键盘或图案，整体偏移 `off`。
/// 供静态锁屏（off = 0）与解锁/锁定转场（off 随动画推进）复用。
fn draw_lock_content(off: i32) {
    unsafe {
        // 时钟/日期/提示文字与指示点颜色随主题（浅色 = 深字灰底）。
        let clock_col = if THEME_DARK {
            COLOR_TEXT
        } else {
            COLOR_TEXT_MAIN
        };
        let sub_col = if THEME_DARK {
            0x00_B8_C2_D2
        } else {
            COLOR_TEXT_DIM
        };
        let dot_empty = if THEME_DARK {
            0x00_45_55_6E
        } else {
            0x00_C7_CC_D3
        };
        // 按键上的文字/图案：深色主题白字，浅色主题深字（浅玻璃上看不见白字）。
        let key_col = if THEME_DARK {
            COLOR_TEXT
        } else {
            COLOR_TEXT_MAIN
        };
        // 大时钟 HH:MM（8x8 字形 5 倍放大）。分钟切换时旧时刻上移 12px
        // 淡出、新时刻自上方 12px 下移入场（320ms Emphasized，鸿蒙锁屏
        // 时钟规格）；解锁转场中时钟「先扩后散」（scale 1.0→1.12 + 淡出）。
        let mut hhmm = [0u8; 5];
        time_hhmm(&mut hhmm);
        let base_y = 150 + off;
        if LOCK_PHASE == LockPhase::Unlocking {
            let span = display_h() as f32 + LOCK_FROM;
            let e = if span > 0.0 {
                ((LOCK_FROM - off as f32) / span).clamp(0.0, 1.0)
            } else {
                1.0
            };
            let pa = PIX_ALPHA;
            PIX_ALPHA = ((255.0 * (1.0 - e)) as u32).min(255);
            draw_big_text_f(
                display_w() as i32 / 2,
                base_y,
                &hhmm,
                5.0 * (1.0 + 0.12 * e),
                clock_col,
            );
            PIX_ALPHA = pa;
            // 解锁粒子迸发：叠在正在上滑的锁屏层之上
            unlock_sparks_draw(now_us());
        } else if LOCK_MIN_T0 != u64::MAX
            && now_us().saturating_sub(LOCK_MIN_T0) < 320_000
        {
            let e = Easing::Emphasized
                .sample((now_us().saturating_sub(LOCK_MIN_T0)) as f32 / 320_000.0);
            let pa = PIX_ALPHA;
            PIX_ALPHA = ((255.0 * (1.0 - e)) as u32).min(255);
            draw_big_text_f(
                display_w() as i32 / 2,
                base_y - (12.0 * e) as i32,
                &LOCK_PREV_HHMM,
                5.0,
                clock_col,
            );
            PIX_ALPHA = ((255.0 * e) as u32).min(255);
            draw_big_text_f(
                display_w() as i32 / 2,
                base_y - (12.0 * (1.0 - e)) as i32,
                &hhmm,
                5.0,
                clock_col,
            );
            PIX_ALPHA = pa;
        } else {
            draw_big_text(display_w() as i32 / 2, base_y, &hhmm, 5, clock_col);
            LOCK_SHOWN_HHMM = hhmm;
        }
        // 日期行（YYYY-MM-DD，8x8 字形 1 倍）。
        let us = wall_us();
        let secs = (us / 1_000_000) as i64;
        let (y, mo, d) = civil_from_days(secs / 86400);
        let mut date = [0u8; 11];
        let mut n = push_dec(&mut date, y as u32);
        date[n] = b'-';
        n += 1;
        n += push_dec(&mut date[n..], mo);
        date[n] = b'-';
        n += 1;
        n += push_dec(&mut date[n..], d);
        draw_big_text(display_w() as i32 / 2, 240 + off, &date[..n], 1, sub_col);
        // 锁图标（液态玻璃圆角方块 + 锁梁）。
        let (lx, ly) = (display_w() as i32 / 2 - 10, 300 + off);
        draw_glass(lx, ly, 20, 16, 6);
        fill_rect(lx + 6, ly - 7, 8, 7, COLOR_ACCENT);
        fill_rect(lx, ly, 20, 16, COLOR_ACCENT);
        // 解锁提示 / 错误提示。
        if LOCK_FAIL_TICKS > 0 {
            draw_big_text(
                display_w() as i32 / 2,
                340 + off,
                txt("WRONG PASSCODE", "密码错误"),
                1,
                COLOR_WARN,
            );
        } else {
            match LOCK_SEC_TYPE {
                0 => draw_big_text(
                    display_w() as i32 / 2,
                    340 + off,
                    txt("Swipe up to unlock", "上滑解锁"),
                    1,
                    sub_col,
                ),
                1 => draw_big_text(
                    display_w() as i32 / 2,
                    340 + off,
                    txt("Enter PIN", "输入 PIN"),
                    1,
                    sub_col,
                ),
                2 => draw_big_text(
                    display_w() as i32 / 2,
                    340 + off,
                    txt("Draw pattern", "绘制图案"),
                    1,
                    sub_col,
                ),
                _ => draw_big_text(
                    display_w() as i32 / 2,
                    340 + off,
                    txt("Enter password", "输入密码"),
                    1,
                    sub_col,
                ),
            }
        }
        // 已输入长度指示点。
        let len = lock_input_display_len();
        let dots = match LOCK_SEC_TYPE {
            1 => 4,
            3 => 8,
            _ => 9,
        };
        let gap = 18;
        let total = dots as i32 * gap;
        let x0 = display_w() as i32 / 2 - total / 2 + gap / 2;
        for d in 0..dots {
            let filled = (d as usize) < len;
            let c = if filled { COLOR_ACCENT } else { dot_empty };
            fill_rect(x0 + d as i32 * gap - 4, 372 + off, 8, 8, c);
        }
        // 输入区：PIN/密码数字键盘 / 图案点阵。
        match LOCK_SEC_TYPE {
            0 => {
                // 滑动解锁：液态玻璃提示条（上滑手势由 handle_lock_input 处理）。
                draw_glass(display_w() as i32 / 2 - 60, 754 + off, 120, 16, 8);
            }
            1 | 3 => {
                // 3x4 键盘：1-9 * 0 #（* 为删除，# 为确认）—— 液态玻璃按键。
                let keys: [u8; 12] = [
                    b'1', b'2', b'3', b'4', b'5', b'6', b'7', b'8', b'9', b'*', b'0', b'#',
                ];
                for i in 0..12 {
                    let row = (i / 3) as i32;
                    let col = (i % 3) as i32;
                    let x = lock_pad_x() + col * (LOCK_KEY_W + LOCK_KEY_GAP);
                    let y = LOCK_PAD_Y + off + row * (LOCK_KEY_H + LOCK_KEY_GAP);
                    draw_glass_key(x, y, LOCK_KEY_W, LOCK_KEY_H);
                    let ch = keys[i];
                    let label: &[u8] = match ch {
                        b'*' => txt("DEL", "删"),
                        b'#' => txt("OK", "确定"),
                        _ => &[ch],
                    };
                    let lw = label.len() as i32 * 8;
                    draw_big_text(
                        x + LOCK_KEY_W / 2,
                        y + (LOCK_KEY_H - 8) / 2,
                        label,
                        1,
                        key_col,
                    );
                    let _ = lw;
                }
            }
            _ => {
                // 3x3 图案点阵。
                for i in 0..9 {
                    let (cx, cy0) = lock_pat_center(i);
                    let cy = cy0 + off;
                    let selected = LOCK_PATTERN[..LOCK_PATTERN_LEN].contains(&(i as u8 + 1));
                    let c = if selected { COLOR_ACCENT } else { dot_empty };
                    fill_rect(cx - 3, cy - 3, 6, 6, c);
                    draw_circle(cx, cy, LOCK_PAT_R, c);
                }
                // 已选点连线。
                for k in 1..LOCK_PATTERN_LEN {
                    let a = lock_pat_center((LOCK_PATTERN[k - 1] - 1) as usize);
                    let b = lock_pat_center((LOCK_PATTERN[k] - 1) as usize);
                    draw_line(a.0, a.1 + off, b.0, b.1 + off, COLOR_ACCENT);
                }
                // 下方删除键 —— 液态玻璃。
                draw_glass(display_w() as i32 / 2 - 40, 720 + off, 80, 44, 12);
                draw_big_text(
                    display_w() as i32 / 2,
                    736 + off,
                    txt("CLEAR", "清除"),
                    1,
                    key_col,
                );
            }
        }
        // 充电动效（ColorOS 幻光影流动风）：呼吸光晕药丸 + 双圈涟漪。
        draw_lock_charging(off);
    }
}

// ==================== 锁屏充电动效 ====================

/// 充电状态缓存（每 1s 重读 /data/oobe/charging，避免主循环逐帧读文件）。
static mut CHG_CACHED: bool = false;
static mut CHG_CHECK_T0: u64 = 0;

/// 锁屏充电呼吸/涟漪是否活动（主循环唤醒条件；转场期间由 LOCK_PHASE 抑制）。
fn lock_charging_anim() -> bool {
    unsafe {
        if !LOCKED || LOCK_PHASE != LockPhase::None {
            return false;
        }
        let now = now_us();
        if now.saturating_sub(CHG_CHECK_T0) > 1_000_000 {
            CHG_CHECK_T0 = now;
            CHG_CACHED = read_number(CHARGING_PATH, 0) != 0;
        }
        CHG_CACHED
    }
}

/// 在 BACK_BUF 上以 alpha 混合画 1px 圆环（整数中点圆，无 sin/cos）。
unsafe fn blend_ring(cx: i32, cy: i32, r: i32, color: u32, alpha: u32) {
    if r <= 0 || alpha == 0 {
        return;
    }
    let w = display_w() as i32;
    let h = display_h() as i32;
    let a = alpha.min(255);
    let mut px: i32 = 0;
    let mut py: i32 = r;
    let mut d: i32 = 1 - r;
    while px <= py {
        let pts = [
            (cx + px, cy + py),
            (cx - px, cy + py),
            (cx + px, cy - py),
            (cx - px, cy - py),
            (cx + py, cy + px),
            (cx - py, cy + px),
            (cx + py, cy - px),
            (cx - py, cy - px),
        ];
        for (x, y) in pts {
            if x >= 0 && x < w && y >= 0 && y < h {
                let idx = y as usize * display_w() + x as usize;
                BACK_BUF[idx] = blend(BACK_BUF[idx], color, a);
            }
        }
        if d < 0 {
            d += 2 * px + 3;
        } else {
            d += 2 * (px - py) + 5;
            py -= 1;
        }
        px += 1;
    }
}

/// 锁屏充电指示：电池药丸 + 呼吸光晕（三角波 1.2s）+ 双圈错峰涟漪
/// （周期 1.6s、圈间滞后 0.8s，半径 18→64、alpha 120→0），
/// 位于 PIN/图案输入区下方空档（cy=620），随锁屏层整体平移。
unsafe fn draw_lock_charging(off: i32) {
    if !CHG_CACHED {
        return;
    }
    let level = read_number_cached(3, BATTERY_PATH, 85).min(100);
    let cx = display_w() as i32 / 2;
    let cy = 620 + off;
    let now = now_us();
    for k in 0..2u64 {
        let t = ((now + 800_000 * k) % 1_600_000) as f32 / 1_600_000.0;
        let r = 18.0 + 46.0 * t;
        let a = (120.0 * (1.0 - t)) as u32;
        blend_ring(cx, cy, r as i32, COLOR_ACCENT, a);
    }
    let br = motion::triangle(now, 1_200_000);
    let glow = [70.0f32, 46.0, 24.0];
    for i in 0..3 {
        let a = (glow[i] * (0.55 + 0.45 * br)) as u32;
        blend_ring(cx, cy, 26 + i as i32 * 4, COLOR_ACCENT, a);
    }
    let pill_bg = if THEME_DARK {
        0x00_2A_36_48
    } else {
        0x00_EA_EF_F5
    };
    fill_round_rect(cx - 32, cy - 12, 64, 24, 12, pill_bg);
    let fw = (56 * level / 100) as i32;
    if fw > 0 {
        fill_round_rect(cx - 28, cy - 8, fw, 16, 8, COLOR_ACCENT);
    }
    let mut buf = [0u8; 5];
    let n = push_dec(&mut buf, level as u32);
    buf[n] = b'%';
    let col = if THEME_DARK {
        0x00_B8_C2_D2
    } else {
        COLOR_TEXT_DIM
    };
    draw_big_text(cx, cy - 34, &buf[..n + 1], 1, col);
}

// ==================== 状态栏充电动效（B12） ====================

/// 状态栏充电呼吸节拍基准（µs）与电量数字弹跳弹簧。
static mut SB_CHG_LAST: u64 = 0;
static mut SB_BOUNCE_T0: u64 = 0;
static mut SB_BOUNCE_LAST: u64 = 0;
static mut SB_BOUNCE_SPRING: Spring = Spring::fixed();
/// 插电电量数字弹跳窗口（µs）。
const SB_BOUNCE_US: u64 = 450_000;
/// 呼吸节拍（µs）：1.2s 三角波下 15fps 足够平滑（24px 带状快速重绘，
/// 玻璃缓存命中时仅为一次行 memcpy + 少量文本，TCG 亦无压力）。
const SB_CHG_TICK_US: u64 = 66_000;

/// 状态栏充电动效推进（B12）：充电中按节拍置 STATUS_DIRTY（带状快速
/// 重绘驱动充电闪电呼吸）；插电边沿电量数字弹簧弹跳入场（0.4→1.0，
/// ζ=0.6 过冲回弹，弹跳期提速至 ~30fps）。锁屏期间不驱动（锁屏充电动效
/// 走 lock_charging_anim 整屏路径）；面板覆盖状态栏区域时暂停节拍。
/// 由主循环桌面路径每帧调用 —— 刻意不进整屏重绘链，避免高频整屏渲染。
fn status_charging_anim(now: u64) {
    unsafe {
        if LOCKED {
            return; // 锁屏走 lock_charging_anim（整屏重绘已覆盖呼吸）
        }
        // 充电状态 1s 缓存轮询（与锁屏充电动效共用 CHG_* 缓存字段）。
        if now.saturating_sub(CHG_CHECK_T0) > 1_000_000 {
            CHG_CHECK_T0 = now;
            let chg = read_number(CHARGING_PATH, 0) != 0;
            if chg && !CHG_CACHED {
                // 插电边沿：电量数字弹跳入场。
                SB_BOUNCE_SPRING = Spring::ios(0.6, 0.0);
                SB_BOUNCE_SPRING.pos = 0.4;
                SB_BOUNCE_SPRING.target = 1.0;
                SB_BOUNCE_T0 = now;
                SB_BOUNCE_LAST = now;
            }
            CHG_CACHED = chg;
        }
        let bouncing = SB_BOUNCE_T0 != 0 && now.saturating_sub(SB_BOUNCE_T0) < SB_BOUNCE_US;
        if bouncing {
            // 真实 dt 推进弹簧（钳 40ms 防停顿后大步长）。
            let dt = now.saturating_sub(SB_BOUNCE_LAST).min(40_000) as f32 / 1000.0;
            SB_BOUNCE_LAST = now;
            let _ = SB_BOUNCE_SPRING.step_ms(dt);
        } else {
            SB_BOUNCE_T0 = 0;
        }
        if !CHG_CACHED && !bouncing {
            return; // 非充电且无弹跳：无动画
        }
        // 带状重绘仅在纯桌面态：文件夹/最近任务/控制中心/通知中心覆盖
        // 状态栏区域，带状重绘会把状态栏画到面板上方（呼吸暂停即可，
        // 面板关闭后的整屏重绘自然恢复）。
        let plain_desktop = FOLDER_PHASE == FolderPhase::Closed
            && !RENAME_OPEN
            && !RECENTS_OPEN
            && !control_center::cc_visible()
            && !control_center::notif_visible()
            && !EDIT_MODE
            && !app_life::app_active();
        if !plain_desktop {
            return;
        }
        let tick = if bouncing { 33_000 } else { SB_CHG_TICK_US };
        if now.saturating_sub(SB_CHG_LAST) >= tick {
            SB_CHG_LAST = now;
            STATUS_DIRTY = true; // 主循环走 redraw_status_bar_fast 带状路径
        }
    }
}

/// 锁屏整层（背景 + 内容）垂直平移绘制，供解锁/锁定转场使用：
/// 调用前先绘制桌面内容，层滑出/滑入即露出/覆盖桌面。
fn draw_lock_layer(off: i32) {
    if off <= -(display_h() as i32) {
        return;
    }
    draw_lock_background(off);
    draw_lock_content(off);
    draw_status_bar();
}

/// 锁屏点击命中：数字键盘 / 图案点 / 清除键。返回 true 表示已消费。
fn lock_key_hit(x: i32, y: i32) -> bool {
    unsafe {
        match LOCK_SEC_TYPE {
            0 => {
                // 无安全：点提示条区域也解锁。
                if x >= display_w() as i32 / 2 - 60
                    && x < display_w() as i32 / 2 + 60
                    && y >= 750
                    && y < 780
                {
                    unlock_success();
                    return true;
                }
                false
            }
            1 | 3 => {
                for i in 0..12 {
                    let row = (i / 3) as i32;
                    let col = (i % 3) as i32;
                    let kx = lock_pad_x() + col * (LOCK_KEY_W + LOCK_KEY_GAP);
                    let ky = LOCK_PAD_Y + row * (LOCK_KEY_H + LOCK_KEY_GAP);
                    if x >= kx && x < kx + LOCK_KEY_W && y >= ky && y < ky + LOCK_KEY_H {
                        match i {
                            9 => {
                                // 删除
                                if LOCK_INPUT_LEN > 0 {
                                    LOCK_INPUT_LEN -= 1;
                                }
                            }
                            11 => lock_try_unlock(true),
                            _ => {
                                let ch = if i == 10 { b'0' } else { b'0' + i as u8 + 1 };
                                if LOCK_INPUT_LEN < LOCK_INPUT.len() {
                                    LOCK_INPUT[LOCK_INPUT_LEN] = ch;
                                    LOCK_INPUT_LEN += 1;
                                }
                                // 每次输入后校验：哈希匹配即解锁（支持任意长度
                                // PIN/密码）；输入满 16 位仍未匹配则判失败。
                                if LOCK_INPUT_LEN >= LOCK_INPUT.len() {
                                    lock_try_unlock(true);
                                } else {
                                    lock_try_unlock(false);
                                }
                            }
                        }
                        NEEDS_REDRAW = true;
                        return true;
                    }
                }
                false
            }
            _ => {
                // 图案点：命中 3x3 点。
                for i in 0..9 {
                    let (cx, cy) = lock_pat_center(i);
                    if (x - cx) * (x - cx) + (y - cy) * (y - cy)
                        <= (LOCK_PAT_R + 12) * (LOCK_PAT_R + 12)
                    {
                        let v = i as u8 + 1;
                        if LOCK_PATTERN_LEN == 0 || LOCK_PATTERN[LOCK_PATTERN_LEN - 1] != v {
                            if LOCK_PATTERN_LEN < LOCK_PATTERN.len() {
                                LOCK_PATTERN[LOCK_PATTERN_LEN] = v;
                                LOCK_PATTERN_LEN += 1;
                            }
                        }
                        NEEDS_REDRAW = true;
                        return true;
                    }
                }
                // 清除键
                if x >= display_w() as i32 / 2 - 40
                    && x < display_w() as i32 / 2 + 40
                    && y >= 720
                    && y < 764
                {
                    LOCK_PATTERN_LEN = 0;
                    NEEDS_REDRAW = true;
                    return true;
                }
                // 图案连满 4 点后自动校验（松开判定，见 handle_lock_input）。
                false
            }
        }
    }
}

/// 锁屏输入处理：点击解锁控件、上滑解锁（无安全模式）。
/// 返回 true 表示事件已被锁屏消费（不再进入桌面逻辑）。
fn handle_lock_input(g: Gesture) -> bool {
    unsafe {
        // 转场/回弹期间锁屏输入全部屏蔽（解锁上滑、PIN、图案一致）。
        if LOCK_PHASE != LockPhase::None {
            return true;
        }
        // 锁屏消费掉的手势不会走桌面路径：兜底取消可能残留的图标按压态
        // （否则 PressIn 弹簧永不收敛，每帧触发全屏重绘）。
        app_launch::cancel_press();
        match g {
            Gesture::Tap { x, y } => {
                // 状态栏区域（时间/图标）不响应，其余交给锁屏控件。
                if y >= STATUS_H {
                    lock_key_hit(x, y);
                }
                true
            }
            Gesture::Swipe { dy, dur_ms, .. } => {
                if LOCK_SEC_TYPE == 0 {
                    // 滑动解锁：跟手结算（越过阈值解锁，否则回弹）。
                    lock_swipe_settle(dy, dur_ms);
                } else if LOCK_SEC_TYPE == 2 && LOCK_PATTERN_LEN >= 4 {
                    lock_try_unlock(true);
                }
                true
            }
            _ => true,
        }
    }
}

fn render_frame() {
    unsafe {
        // 锁屏态：静态锁定整屏渲染锁屏；跟手/解锁/锁定转场期间先画桌面，
        // 再把锁屏整层按 LOCK_LAYER_OFF 平移（滑出露出桌面 / 滑入覆盖）。
        if LOCKED {
            if LOCK_PHASE == LockPhase::None && LOCK_LAYER_OFF == 0.0 {
                render_lock_screen();
            } else {
                draw_desktop_full();
                draw_lock_layer(LOCK_LAYER_OFF as i32);
            }
            return;
        }
        match MOTION.phase {
            // 转场期间：从快照缩放合成，避免重绘桌面内容
            Phase::Launch => {
                launch_blit(
                    MOTION.cur_scale,
                    MOTION.cx,
                    MOTION.cy,
                    MOTION.cur_fade,
                    MOTION.cur_stretch,
                );
            }
            Phase::Return => {
                if app_launch::desk_prerendered() {
                    // 桌面预渲染模式：缩回的应用帧叠加在预渲染桌面上，
                    // ColorOS 式「缩回图标、桌面在四周浮现」，无白闪。
                    app_launch::return_blit_over_desktop(
                        MOTION.cur_scale,
                        MOTION.cx,
                        MOTION.cy,
                    );
                } else {
                    zoom_blit(MOTION.cur_scale, MOTION.cx, MOTION.cy, MOTION.cur_fade);
                }
            }
            // 恢复转场：应用末帧快照（FRAME_BUF）从图标原位放大到全屏。
            Phase::Resume => {
                zoom_blit(MOTION.cur_scale, MOTION.cx, MOTION.cy, 0);
            }
            _ => {
                // 应用已进前台态（启动转场刚完成/恢复完成）：显存归应用所有，
                // launcher 不得再画桌面覆盖占位页/应用首帧。本帧可能因同帧内
                // 其它路径置位 NEEDS_REDRAW 走到这里（启动完成帧 motion_advance
                // 已改为返回 false，但输入/时钟路径仍可能置位），必须跳过。
                if app_life::app_active() {
                    return;
                }
                // 翻页/拖动：页内容只影响网格那一条竖直带，状态栏/Dock/导航栏
                // 整段跳过（导航栏毛玻璃每帧 ~28ms，是翻页帧最大的固定开销）。
                if (PAGE_ANIM || PAGE_DRAG) && page_strip_only_ok() {
                    draw_page_strip();
                } else {
                    draw_desktop_full();
                }
            }
        }
        // 注意：光标不画进 BACK_BUF —— 以 overlay 直接绘制在显存 FB 上
        // （Android 无线鼠标式：移动光标只更新光标所在小区域，不触发整屏重绘）。
    }
}

/// 桌面完整绘制：背景/状态栏/页面/Dock/面板/浮层/导航栏。
/// 正常帧与锁屏解锁/锁定转场（桌面作为锁屏层下方内容）共用。
fn draw_desktop_full() {
    unsafe {
        // 渐进式启动：基底帧（壁纸+状态栏）只画一次，后续批次增量绘制图标。
        if !(BOOT_ACTIVE && BOOT_LIMIT > 0) {
            draw_background();
        }
        draw_status_bar();
        draw_call_banner();
        draw_health_banner();
        draw_page();
        draw_dock();
        // 文件夹（含打开/关闭 350ms 弹簧缩放动画）
        if FOLDER_PHASE != FolderPhase::Closed {
            // 压暗桌面缓存：文件夹打开期间桌面静止，首帧 LUT 压暗一次存档，
            // 后续帧整块 memcpy（52 万像素 ×3 通道查表 → 2MB 拷贝）。
            // 失效：横幅入退场（桌面内容变化）/ 壁纸淡化 / 重新打开。
            if FOLDER_DIM_OK && !banner_anim_active() && !wallpaper_fade_active() {
                BACK_BUF.copy_from_slice(&FOLDER_DIM_BUF);
            } else {
                dim_screen();
                FOLDER_DIM_BUF.copy_from_slice(&BACK_BUF);
                FOLDER_DIM_OK = true;
            }
            if FOLDER_TILE_DIRTY {
                folder_build_tile();
            }
            let s = FOLDER_ANIM.pos;
            folder_blit(s, FOLDER_ANCHOR_X, FOLDER_ANCHOR_Y);
        }
        if RENAME_OPEN {
            draw_rename_panel();
        }
        draw_overlay();
        draw_ripple();
        // 最近任务面板（覆盖桌面，导航栏仍在其上）
        if RECENTS_OPEN {
            draw_recents();
        }
        // 控制中心 / 通知中心（覆盖桌面与最近任务，导航栏之上）。
        control_center::cc_draw();
        // 桌面编辑器（HyperOS 3）：底部编辑条 + OriginOS 选择卡（导航栏之下）。
        if unsafe { EDIT_MODE } {
            draw_edit_hud();
        }
        if unsafe { EDIT_MENU } {
            draw_edit_menu();
        }
        if unsafe { EDIT_SHEET != 0 } {
            draw_edit_sheet();
        }
        draw_nav_bar();
        // 打断动画（ColorOS 撕裂 + 17 连续性）：应用图标（桌面原位已被隐藏）
        // 在飞行位置撕成上下两半绘制；撕裂进度越大，向白色淡出越明显。
        if MOTION.phase == Phase::FlyAway || MOTION.phase == Phase::FlyBack {
            // 背景回亮（打断连续性）：启动背景是 165/255 压暗的桌面快照，
            // 飞出前 150ms 从压暗渐回全亮（advance 维护 fly_bg_dim），
            // 避免「暗底 → 全亮桌面」一帧跳变。LUT 一次构建，整屏三查表。
            let dim = MOTION.fly_bg_dim;
            if dim > 0 {
                let mut lut = [0u32; 256];
                let k = dim.min(255) as u32;
                let inv = 255 - k;
                for v in 0..256u32 {
                    lut[v as usize] = (v * inv) / 255;
                }
                let total = display_w() * display_h();
                for i in 0..total {
                    let v = BACK_BUF[i];
                    BACK_BUF[i] = (lut[((v >> 16) & 0xFF) as usize] << 16)
                        | (lut[((v >> 8) & 0xFF) as usize] << 8)
                        | lut[(v & 0xFF) as usize];
                }
            }
            let app = &APPS[MOTION.app];
            let split = MOTION.fly_split;
            let idx = app_index_of(app);
            // 尺寸连续（ColorOS 17 可重定向打断）：打断瞬间瓦片处于启动
            // 放大途中（可能近全屏），飞出段从当前尺寸连续收缩到图标原位
            // ——绝不跳回小图标。收缩到 256（原位尺寸）后无缝交接小图标
            // 撕裂路径。
            if MOTION.fly_cur_scale > SCALE_1 {
                let smax = MOTION.fly_split_max.max(1);
                let fade = ((split * 255) / smax).min(150) as u32;
                app_launch::blit_tile_fly_split(
                    MOTION.fly_x,
                    MOTION.fly_y,
                    MOTION.fly_cur_scale,
                    split,
                    fade,
                );
            } else {
                let ix = MOTION.fly_x - ICON_SIZE / 2;
                let iy = MOTION.fly_y - ICON_SIZE / 2;
                if split > 1 && idx < APPS.len() && ICON_CACHE_READY[idx] {
                    let smax = MOTION.fly_split_max.max(1);
                    let fade = ((split * 255) / smax).min(150) as u32;
                    blit_icon_split(idx, ix, iy, split, fade);
                } else {
                    draw_app_icon(app, ix, iy, ICON_SIZE);
                }
            }
        }
        // 渐进式启动的加载指示器（最上层）。
        if BOOT_ACTIVE {
            draw_boot_progress();
        }
    }
}

/// 鼠标指针：把 tubiao/shubiao.png 贴图 alpha 混合写显存 FB（不经
/// BACK_BUF/flip）。**不再预压亮度**：光标是画进 canvas 的原始像素，和屏幕上
/// 其它内容一样由合成器在 canvas→back 时统一烘焙 —— 客户端自己再乘一遍就是
/// 双重压暗（旧实现正是靠这颗 `apply_lut` 手工对齐，见 docs/userspace-gui.md）。
fn draw_cursor_fb() {
    unsafe {
        if cursor_sprite::host_cursor() { return; }
        cursor_sprite::draw_at(
            FB,
            FB_STRIDE_PX,
            FB_W as i32,
            FB_H as i32,
            CURSOR_X,
            CURSOR_Y,
            None,
        );
        CURSOR_DRAWN = true;
    }
}

const CUR_UW: usize = cursor_sprite::CUR_UW as usize;
const CUR_UH: usize = cursor_sprite::CUR_UH as usize;

/// 光标下 26x26 区域的备份（贴图 24x24 + 1px 边距），用于 overlay 移动时擦除旧光标。
static mut CURSOR_UNDER: [u32; CUR_UW * CUR_UH] = [0u32; CUR_UW * CUR_UH];
static mut CURSOR_DRAWN: bool = false;
static mut CUR_UNDER_X: i32 = -1;
static mut CUR_UNDER_Y: i32 = -1;

/// 把 FB 上贴图外扩 1px 的区域保存到 CURSOR_UNDER。
fn save_cursor_under(x: i32, y: i32) {
    unsafe {
        let sx = cursor_sprite::under_x(x);
        let sy = cursor_sprite::under_y(y);
        CUR_UNDER_X = sx;
        CUR_UNDER_Y = sy;
        for dy in 0..CUR_UH as i32 {
            for dx in 0..CUR_UW as i32 {
                let fx = sx + dx;
                let fy = sy + dy;
                let v = if fx >= 0 && fy >= 0 && fx < FB_W as i32 && fy < FB_H as i32 {
                    *FB.add(fy as usize * FB_STRIDE_PX + fx as usize)
                } else {
                    0
                };
                CURSOR_UNDER[(dy * CUR_UW as i32 + dx) as usize] = v;
            }
        }
    }
}

/// 把 CURSOR_UNDER 写回 FB（擦除旧光标，恢复桌面像素）。
fn restore_cursor_under() {
    unsafe {
        if !CURSOR_DRAWN { return; }
        CURSOR_DRAWN = false;
        let x = CUR_UNDER_X;
        let y = CUR_UNDER_Y;
        for dy in 0..CUR_UH as i32 {
            for dx in 0..CUR_UW as i32 {
                let fx = x + dx;
                let fy = y + dy;
                if fx >= 0 && fy >= 0 && fx < FB_W as i32 && fy < FB_H as i32 {
                    *FB.add(fy as usize * FB_STRIDE_PX + fx as usize) =
                        CURSOR_UNDER[(dy * CUR_UW as i32 + dx) as usize];
                }
            }
        }
    }
}

/// 光标移动快速路径：只更新 FB 上光标所在小区域，不重绘整屏
/// （参考 Android 无线鼠标：光标作为独立 overlay 移动）。
///
/// 脏区域合成器下：恢复旧位置桌面像素 → 画新位置 → 提交 26×26 小脏区
/// present（不拷贝 BACK_BUF，光标像素直接在画布上，内核按脏区拷贝上屏）。
fn move_cursor_fb() {
    unsafe {
        if !MOUSE_SEEN || FB.is_null() {
            CURSOR_DIRTY = false;
            return;
        }
        // 前台应用拥有显存（输入也归应用）：launcher 不得移动/重画自己的光标。
        if !launcher_owns_fb() {
            CURSOR_DIRTY = false;
            return;
        }
        // Hover changes redraw only the Dock band on an unobstructed, idle desktop.
        // Repainting wallpaper, widgets and text here stalls input at wide resolutions.
        let hover_idx = dock_hover_index(CURSOR_X, CURSOR_Y);
        let dock_changed = hover_idx != DOCK_HOVER_IDX;
        DOCK_HOVER_IDX = hover_idx;
        if dock_changed && !LOCKED && MOTION.phase == Phase::Idle
            && !BOOT_ACTIVE && !PAGE_ANIM && !PAGE_DRAG && !DRAG_ACTIVE
            && !EDIT_MODE && !EDIT_MENU && EDIT_SHEET == 0
            && FOLDER_PHASE == FolderPhase::Closed && !RENAME_OPEN && !RECENTS_OPEN
            && !SHADE_OPEN && !control_center::cc_visible() && !control_center::notif_visible()
            && !wallpaper_fade_active() && !boot_fade_active()
        {
            let (ox, oy) = (CUR_UNDER_X, CUR_UNDER_Y);
            restore_cursor_under();
            if ox >= 0 {
                mark_dirty(ox, oy, cursor_sprite::CUR_UW as u32, cursor_sprite::CUR_UH as u32);
            }
            draw_background_rect(0, dock_y(), display_w() as u32, DOCK_H as u32);
            draw_dock();
            mark_dirty(0, dock_y(), display_w() as u32, DOCK_H as u32);
            flip();
            draw_cursor_overlay();
            CURSOR_DIRTY = false;
            return;
        }
        if cursor_sprite::host_cursor() { CURSOR_DIRTY = false; return; }
        let (ox, oy) = (CUR_UNDER_X, CUR_UNDER_Y);
        if ox >= 0 {
            mark_dirty(
                ox,
                oy,
                cursor_sprite::CUR_UW as u32,
                cursor_sprite::CUR_UH as u32,
            );
        }
        restore_cursor_under();
        save_cursor_under(CURSOR_X, CURSOR_Y);
        draw_cursor_fb();
        mark_dirty(
            cursor_sprite::under_x(CURSOR_X),
            cursor_sprite::under_y(CURSOR_Y),
            cursor_sprite::CUR_UW as u32,
            cursor_sprite::CUR_UH as u32,
        );
        fb_submit_present();
        CURSOR_DIRTY = false;
    }
}

/// 状态栏局部快速重绘（分钟变化路径）：只重绘顶部 STATUS_H 行并标记脏矩形。
///
/// 与整屏 render_frame() 的分支差别：不重画背景波形 / 网格 / Dock / 毛玻璃
/// 面板，不整屏 flip —— flip 只拷贝 (0,0,W,STATUS_H) 矩形，节省每帧 2MB
/// 整屏拷贝。光标若在顶部区域内，重绘后由 draw_cursor_overlay() 重新叠画，
/// 避免脏区覆盖吃掉光标。
fn redraw_status_bar_fast() {
    unsafe {
        draw_status_bar();
        mark_dirty(0, 0, display_w() as u32, STATUS_H as u32);
        flip();
        let uy = cursor_sprite::under_y(CURSOR_Y);
        if uy < STATUS_H && uy + cursor_sprite::CUR_UH > 0 {
            draw_cursor_overlay();
        }
        STATUS_DIRTY = false;
    }
}

/// 首页时钟小组件局部重绘（每秒秒针更新走这里，不再触发整屏 render_frame）。
///
/// 此前该 tick 置 NEEDS_REDRAW → 每秒一次整屏重绘（壁纸 + 毛玻璃 + 图标 +
/// TTF 全量渲染，TCG 下 50~150ms），期间主循环被占死，鼠标每秒顿一下 ——
/// 这是「桌面鼠标非常卡」的主因。现在只重绘小组件矩形：壁纸背景（矩形内，
/// 供玻璃取样）→ 玻璃卡片 + 表盘 → 脏矩形 flip 呈现，成本 ~5ms。
fn redraw_clock_widget_fast() -> bool {
    unsafe {
        if FB.is_null() {
            return false;
        }
        let cols = GRID_COLS;
        let mut placed = [PlacedItem::zero(); MAX_PAGE_ITEMS];
        let n = layout_page(&PAGES[CURRENT_PAGE], cols, &mut placed);
        for i in 0..n {
            let p = placed[i];
            if let ItemKind::Widget(WidgetKind::Clock) = p.kind {
                let (wx, wy, ww, wh) = item_rect(&p, cols);
                let (wc, hc) = item_size(p.kind);
                draw_background_rect(wx, wy, ww as u32, wh as u32);
                draw_widget(WidgetKind::Clock, wx, wy, ww, wh, wc, hc);
                mark_dirty(wx, wy, ww as u32, wh as u32);
                flip();
                // flip 的脏矩形拷贝会覆盖画布上的光标 overlay：光标落在
                // 小组件矩形内时必须补画（外部时画布光标仍在，不能重画 ——
                // 否则 save_under 会把光标自身像素存成背景，留下拖影）。
                let ux = cursor_sprite::under_x(CURSOR_X);
                let uy = cursor_sprite::under_y(CURSOR_Y);
                if MOUSE_SEEN
                    && ux < wx + ww
                    && ux + cursor_sprite::CUR_UW > wx
                    && uy < wy + wh
                    && uy + cursor_sprite::CUR_UH > wy
                {
                    draw_cursor_overlay();
                }
                return true;
            }
        }
        false
    }
}

fn draw_cursor_overlay() {
    unsafe {
        if CURSOR_DRAWN || cursor_sprite::host_cursor() { return; }
        if !MOUSE_SEEN || FB.is_null() {
            return;
        }
        // 前台应用拥有显存：launcher 往 FB 写光标会直接覆盖应用画面。
        if !launcher_owns_fb() {
            return;
        }
        save_cursor_under(CURSOR_X, CURSOR_Y);
        draw_cursor_fb();
        mark_dirty(
            cursor_sprite::under_x(CURSOR_X),
            cursor_sprite::under_y(CURSOR_Y),
            cursor_sprite::CUR_UW as u32,
            cursor_sprite::CUR_UH as u32,
        );
        fb_submit_present();
    }
}

/// 统计 back buffer 中非零像素数（校验渲染结果被真实写入）。
fn count_pixels() -> usize {
    let mut n = 0usize;
    unsafe {
        for i in 0..(display_w() * display_h()) {
            if BACK_BUF[i] != 0 {
                n += 1;
            }
        }
    }
    n
}

// ==================== 进程原语 ====================

/// fork：经 clone(SIGCHLD) 实现；成功父进程返回子 pid，子进程返回 0，失败返回负 errno。
/// vfork：启动子进程只做 setuid + execve，不碰堆 —— 正好符合 vfork 的约束，
/// 省掉一整份地址空间复制（3700 页 COW 建表）。
unsafe fn fork() -> isize {
    kunxrt::process::vfork() as isize
}

/// execve：替换当前进程映像；失败返回负 errno。
unsafe fn execve(path: &[u8], argv: *const usize, envp: *const usize) -> isize {
    syscall3(
        SYS_EXECVE,
        path.as_ptr() as usize,
        argv as usize,
        envp as usize,
    ) as isize
}

/// waitpid：wait4 阻塞等待指定子进程退出，返回回收的 pid；失败返回负 errno。
unsafe fn waitpid(pid: isize, status: &mut i32) -> isize {
    syscall4(SYS_WAIT4, pid as usize, status as *mut i32 as usize, 0, 0) as isize
}

// ==================== 输入处理 ====================

/// 命中测试：返回被点击的桌面项（当前页）。
fn hit_item(x: i32, y: i32) -> Option<PlacedItem> {
    unsafe {
        layout_current();
        let cols = GRID_COLS;
        for i in 0..PLACED_COUNT {
            let p = PLACED[i];
            if DRAG_ACTIVE && DRAG_ITEM == p.index {
                continue;
            }
            let (ix, iy, iw, ih) = item_rect(&p, cols);
            if x >= ix && x < ix + iw && y >= iy && y < iy + ih {
                return Some(p);
            }
        }
    }
    None
}

/// Dock 命中测试：返回应用索引。
fn hit_dock(x: i32, y: i32) -> Option<usize> {
    unsafe {
        for i in 0..DOCK_COUNT {
            let (dx, dy) = dock_rect(i);
            if x >= dx && x < dx + DOCK_ICON && y >= dy && y < dy + DOCK_ICON {
                return Some(DOCK_APPS[i]);
            }
        }
    }
    None
}

fn hit_launchable(x: i32, y: i32) -> Option<usize> {
    if let Some(p) = hit_item(x, y) {
        if let ItemKind::App(app) = p.kind {
            return Some(app);
        }
    }
    hit_dock(x, y)
}

// ==================== 最近任务 ====================

const RECENTS_CARD_W: i32 = 140;
const RECENTS_CARD_H: i32 = 150;
const RECENTS_TOP: i32 = 150;
const RECENTS_GAP_Y: i32 = 20;

/// 重建最近任务列表：最近打开的应用优先，随后按可见应用顺序补足（去重，最多 6 个）。
fn rebuild_recents() {
    unsafe {
        let mut n = 0usize;
        if RECENT_APP != usize::MAX && RECENT_APP < APPS.len() {
            RECENTS_LIST[0] = RECENT_APP;
            n = 1;
        }
        for vi in 0..VISIBLE_COUNT {
            if n >= RECENTS_LIST.len() {
                break;
            }
            let app = VISIBLE[vi];
            let mut dup = false;
            for i in 0..n {
                if RECENTS_LIST[i] == app {
                    dup = true;
                    break;
                }
            }
            if !dup {
                RECENTS_LIST[n] = app;
                n += 1;
            }
        }
        RECENTS_COUNT = n;
    }
}

/// 最近任务卡片布局（与 draw_recents 一致）。
fn recents_card_rect(i: usize) -> (i32, i32) {
    const RECENTS_COLS: i32 = 3;
    const RECENTS_GAP_X: i32 = 24;
    let col = (i as i32) % RECENTS_COLS;
    let row = (i as i32) / RECENTS_COLS;
    let x = (display_w() as i32
        - (RECENTS_COLS * RECENTS_CARD_W + (RECENTS_COLS - 1) * RECENTS_GAP_X))
        / 2
        + col * (RECENTS_CARD_W + RECENTS_GAP_X);
    let y = RECENTS_TOP + row * (RECENTS_CARD_H + RECENTS_GAP_Y);
    (x, y)
}

/// 最近任务卡片命中测试。
fn recents_hit(x: i32, y: i32) -> Option<usize> {
    unsafe {
        for i in 0..RECENTS_COUNT {
            let (cx, cy) = recents_card_rect(i);
            if x >= cx && x < cx + RECENTS_CARD_W && y >= cy && y < cy + RECENTS_CARD_H {
                return Some(RECENTS_LIST[i]);
            }
        }
    }
    None
}

/// 绘制最近任务面板：全屏压暗 + 液态玻璃卡片网格（图标 + 名称）。
/// 动效（对标 ColorOS 15）：打开时卡片按槽位错峰上滑入场；关闭时整体下滑
/// + 压暗淡出；卡片可按住上拖清理（跟手 → 上飞出屏 → 其余卡片补位）。
/// 最近任务压暗底图缓存：面板打开期间桌面背景静止（仅卡片运动），打开后
/// 首帧把「已绘桌面 + 全屏压暗」存入 REC_BG_BUF，动画帧整块 memcpy 替代
/// 52 万像素的逐像素 blend。失效：壁纸交叉淡化期间（背景逐帧变化）。
static mut REC_BG_BUF: PixelBuffer = PixelBuffer::new(display::MAX_PIXELS, 540 * 960);
static mut REC_BG_OK: bool = false;

fn draw_recents() {
    unsafe {
        let now = now_us();
        // 关闭进度：压暗与内容随进度回落（150ms EaseOut）。
        let close_e = if RECENTS_CLOSING {
            Easing::ColorOSStandard.sample((now.saturating_sub(RECENTS_CLOSE_T0)) as f32 / 150_000.0)
        } else {
            0.0
        };
        let dim = (170.0 * (1.0 - close_e)) as u32;
        if wallpaper_fade_active() {
            REC_BG_OK = false;
        }
        if dim > 0 {
            if REC_BG_OK && !RECENTS_CLOSING && close_e == 0.0 {
                // 缓存命中：整块恢复「桌面 + 压暗」底图。
                BACK_BUF[..display_w() * display_h()].copy_from_slice(&REC_BG_BUF);
            } else {
                // 全屏压暗（在已绘制的桌面上混合，随关闭淡出），并存入缓存
                // （关闭动画期间进度变化，不缓存）。
                for i in 0..display_w() * display_h() {
                    let c = blend(BACK_BUF[i], 0x00_05_0A_14, dim);
                    BACK_BUF[i] = c;
                    REC_BG_BUF[i] = c;
                }
                if !RECENTS_CLOSING {
                    REC_BG_OK = true;
                }
            }
        } else {
            REC_BG_OK = false;
        }
        let drop = (12.0 * close_e) as i32;
        let title = txt("RECENT APPS", "最近任务");
        draw_text(24, 96 + drop, title, COLOR_TEXT);
        // 补位进度（0..1，220ms EaseOut）。
        let shift_e = if REC_SHIFT_T0 > 0 {
            Easing::ColorOSStandard.sample((now.saturating_sub(REC_SHIFT_T0)) as f32 / 220_000.0)
        } else {
            1.0
        };
        // 回弹中的卡位移（200ms EaseOut 回 0）。
        let back_off = if REC_BACK {
            let p = (now.saturating_sub(REC_BACK_T0)) as f32 / 200_000.0;
            (REC_BACK_FROM as f32 * (1.0 - Easing::ColorOSStandard.sample(p.min(1.0)))) as i32
        } else {
            0
        };
        for i in 0..RECENTS_COUNT {
            let app_idx = RECENTS_LIST[i];
            let app = &APPS[app_idx];
            let (bx, by) = recents_card_rect(i);
            let mut cx = bx;
            let mut cy = by;
            // 入场：按槽位错峰（每卡延迟 30ms），上滑 24px + 200ms EaseOut。
            let enter_t = (now.saturating_sub(RECENTS_T0)) as f32 / 200_000.0 - i as f32 * 0.15;
            let enter_e = if enter_t <= 0.0 {
                0.0
            } else {
                Easing::ColorOSStandard.sample(enter_t.min(1.0))
            };
            cy += (24.0 * (1.0 - enter_e)) as i32;
            // 补位：从移除前的旧格位插值到新格位（x/y 同步）。
            if shift_e < 1.0 && REC_REMOVED_SLOT != usize::MAX {
                let old = if i < REC_REMOVED_SLOT { i } else { i + 1 };
                let (fx, fy) = REC_SHIFT_FROM[old];
                cx = fx + (((bx - fx) as f32) * shift_e) as i32;
                cy += (((by - fy) as f32) * shift_e) as i32;
            }
            // 跟手清理 / 回弹位移。
            if REC_DRAG_SLOT == i {
                cy += REC_DRAG_Y;
            } else if REC_BACK && REC_BACK_SLOT == i {
                cy += back_off;
            }
            cy += drop;
            // 伪 3D 纵深（鸿蒙多任务透视，纯缩放近似）：距首位（最近应用）
            // 第 i 槽的卡 scale = 1-0.055i、y 下移 9i px、整体 alpha = 1-0.08i，
            // 围绕卡片中心缩放。跟手清理的卡随上拖抬升回全尺寸（60px 内）。
            let di = i as f32;
            let mut s = 1.0f32 - 0.055 * di;
            if REC_DRAG_SLOT == i {
                let lift = ((REC_DRAG_Y.min(0).abs()) as f32 / 60.0).min(1.0);
                s += (1.0 - s) * lift;
            }
            let cw = (RECENTS_CARD_W as f32 * s) as i32;
            let ch = (RECENTS_CARD_H as f32 * s) as i32;
            let gx = cx + (RECENTS_CARD_W - cw) / 2;
            let gy = cy + (9 * i as i32) + (RECENTS_CARD_H - ch) / 2;
            let depth_alpha =
                (((1.0f32 - 0.08 * di) * 255.0).max(0.0) as u32).min(255);
            let prev_alpha = PIX_ALPHA;
            PIX_ALPHA = (prev_alpha * depth_alpha / 255).min(255);
            // 液态玻璃卡片（模糊压暗的桌面 + 圆角 + 高光描边）。
            draw_glass(gx, gy, cw, ch, (18.0 * s) as i32);
            let isize = (ICON_SIZE as f32 * s) as i32;
            let ix = gx + (cw - isize) / 2;
            let iy = gy + (24.0 * s) as i32;
            draw_app_icon(app, ix, iy, isize);
            let name = app.display_name().as_bytes();
            let tx = gx + (cw - text_width(name)) / 2;
            draw_text(tx, iy + isize + (10.0 * s) as i32, name, COLOR_TEXT_MAIN);
            PIX_ALPHA = prev_alpha;
        }
        // 上飞中的卡最后绘制（位于最上层，200ms FastOutLinearIn 上飞出屏）。
        if REC_FLY_APP != usize::MAX {
            let p = (now.saturating_sub(REC_FLY_T0)) as f32 / 200_000.0;
            let e = Easing::FastOutLinearIn.sample(p.min(1.0));
            let cy = REC_FLY_Y - (360.0 * e) as i32;
            if cy + RECENTS_CARD_H > 0 {
                let app = &APPS[REC_FLY_APP];
                draw_glass(REC_FLY_X, cy, RECENTS_CARD_W, RECENTS_CARD_H, 18);
                let ix = REC_FLY_X + (RECENTS_CARD_W - ICON_SIZE) / 2;
                let iy = cy + 24;
                draw_app_icon(app, ix, iy, ICON_SIZE);
                let name = app.display_name().as_bytes();
                let tx = REC_FLY_X + (RECENTS_CARD_W - text_width(name)) / 2;
                draw_text(tx, iy + ICON_SIZE + 10, name, COLOR_TEXT_MAIN);
            }
        }
        draw_text(
            24,
            132 + ((RECENTS_COUNT + 2) / 3) as i32 * (RECENTS_CARD_H + RECENTS_GAP_Y) + drop,
            txt("Tap a card to open", "点击卡片打开应用"),
            0x00_78_85_98,
        );
    }
}

// ==================== 最近任务动效控制 ====================

/// 打开最近任务面板（带卡片错峰入场动画）。
fn recents_open() {
    unsafe {
        RECENTS_OPEN = true;
        RECENTS_CLOSING = false;
        rebuild_recents();
        RECENTS_T0 = now_us();
        REC_DRAG_SLOT = usize::MAX;
        REC_FLY_APP = usize::MAX;
        REC_BACK = false;
        REC_BACK_SLOT = usize::MAX;
        REC_SHIFT_T0 = 0;
        REC_REMOVED_SLOT = usize::MAX;
        NEEDS_REDRAW = true;
    }
}

/// 关闭最近任务面板（150ms 下滑 + 压暗淡出，完成后才置 RECENTS_OPEN=false）。
fn recents_close() {
    unsafe {
        if !RECENTS_OPEN || RECENTS_CLOSING {
            return;
        }
        REC_DRAG_SLOT = usize::MAX;
        RECENTS_CLOSING = true;
        RECENTS_CLOSE_T0 = now_us();
        NEEDS_REDRAW = true;
    }
}

/// 最近任务卡槽命中测试（返回槽位索引）。
fn recents_slot_at(x: i32, y: i32) -> Option<usize> {
    unsafe {
        for i in 0..RECENTS_COUNT {
            let (cx, cy) = recents_card_rect(i);
            if x >= cx && x < cx + RECENTS_CARD_W && y >= cy && y < cy + RECENTS_CARD_H {
                return Some(i);
            }
        }
    }
    None
}

/// 卡片清理上飞：记录起飞位置 → 从列表移除 → 启动其余卡片补位动画。
fn begin_rec_fly(slot: usize, drag_y: i32) {
    unsafe {
        let (cx, cy) = recents_card_rect(slot);
        REC_FLY_APP = RECENTS_LIST[slot];
        REC_FLY_X = cx;
        REC_FLY_Y = cy + drag_y;
        REC_FLY_T0 = now_us();
        REC_REMOVED_SLOT = slot;
        let mut i = 0usize;
        while i < RECENTS_COUNT {
            REC_SHIFT_FROM[i] = recents_card_rect(i);
            i += 1;
        }
        let mut j = slot;
        while j + 1 < RECENTS_COUNT {
            RECENTS_LIST[j] = RECENTS_LIST[j + 1];
            j += 1;
        }
        RECENTS_COUNT -= 1;
        REC_SHIFT_T0 = now_us();
        NEEDS_REDRAW = true;
    }
}

/// 跟手清理松手结算：越过阈值（-80px）上飞，否则回弹。
fn recents_drag_settle() {
    unsafe {
        if REC_DRAG_SLOT == usize::MAX {
            return;
        }
        let (slot, y) = (REC_DRAG_SLOT, REC_DRAG_Y);
        REC_DRAG_SLOT = usize::MAX;
        if y < -80 {
            begin_rec_fly(slot, y);
        } else {
            REC_BACK = true;
            REC_BACK_SLOT = slot;
            REC_BACK_FROM = y;
            REC_BACK_T0 = now_us();
            NEEDS_REDRAW = true;
        }
    }
}

/// 最近任务动效推进。返回 true 表示动画进行中（需要继续重绘）。
fn recents_advance(now: u64) -> bool {
    unsafe {
        if !RECENTS_OPEN {
            return false;
        }
        let mut anim = false;
        if RECENTS_CLOSING {
            if now.saturating_sub(RECENTS_CLOSE_T0) >= 150_000 {
                RECENTS_OPEN = false;
                REC_BG_OK = false;
                RECENTS_CLOSING = false;
                NEEDS_REDRAW = true;
            } else {
                anim = true;
            }
        }
        if REC_FLY_APP != usize::MAX {
            if now.saturating_sub(REC_FLY_T0) >= 200_000 {
                REC_FLY_APP = usize::MAX;
                NEEDS_REDRAW = true;
            } else {
                anim = true;
            }
        }
        if REC_BACK {
            if now.saturating_sub(REC_BACK_T0) >= 200_000 {
                REC_BACK = false;
                REC_BACK_SLOT = usize::MAX;
                NEEDS_REDRAW = true;
            } else {
                anim = true;
            }
        }
        if REC_SHIFT_T0 > 0 {
            if now.saturating_sub(REC_SHIFT_T0) >= 220_000 {
                REC_SHIFT_T0 = 0;
                REC_REMOVED_SLOT = usize::MAX;
                NEEDS_REDRAW = true;
            } else {
                anim = true;
            }
        }
        // 入场错峰窗口（每卡延迟 30ms + 200ms）。
        if !RECENTS_CLOSING
            && now.saturating_sub(RECENTS_T0) < RECENTS_COUNT as u64 * 30_000 + 200_000
        {
            anim = true;
        }
        anim
    }
}

/// 系统导航栏绘制（三键 / 手势指示条，始终位于最上层，液态玻璃底）。
fn draw_nav_bar() {
    struct LauncherCanvas;
    impl NavCanvas for LauncherCanvas {
        fn put(&mut self, x: i32, y: i32, color: u32) {
            put_pixel(x, y, color);
        }
        fn backdrop(&self, x: i32, y: i32) -> u32 {
            if x >= 0 && y >= 0 && x < display_w() as i32 && y < display_h() as i32 {
                unsafe { BACK_BUF[y as usize * display_w() + x as usize] }
            } else {
                0
            }
        }
    }
    let mut cv = LauncherCanvas;
    sys_nav::draw_nav_bar(&mut cv, nav_mode());
}

fn remove_app(app_idx: usize) {
    if app_idx >= APPS.len() || !APPS[app_idx].default_on {
        show_toast(txt("Built-in app cannot be removed", "内置应用不可移除"));
        return;
    }
    unsafe {
        let mut buf = [0u8; 512];
        let n = read_file(REMOVED_PATH, &mut buf);
        let mut used = if n > 0 { n as usize } else { 0 };
        if used > 0 && used < buf.len() - 1 && buf[used - 1] != b',' {
            buf[used] = b',';
            used += 1;
        }
        let key = APPS[app_idx].key.as_bytes();
        if used + key.len() < buf.len() {
            buf[used..used + key.len()].copy_from_slice(key);
            used += key.len();
            if !write_file(REMOVED_PATH, &buf[..used]) {
                show_toast(txt(
                    "Failed to save, app not removed",
                    "保存失败，应用未移除",
                ));
                return;
            }
            filter_modules();
            CURRENT_PAGE = CURRENT_PAGE.min(page_count() - 1);
            exit_edit_mode();
            EDIT_APP = usize::MAX;
            show_toast(txt("App removed", "应用已移除"));
        }
    }
}

/// 轮询 /dev/input/event0 所需的输入事件常量与状态。
///
/// 触摸面板物理分辨率（与 HAL 的 QEMU 配置一致，用于物理→屏幕坐标映射）。
const TOUCH_MAX_X: i32 = 540;
const TOUCH_MAX_Y: i32 = 960;

/// 手势分类阈值。
const TAP_MAX_DIST: i32 = 10; // 点击最大位移（px）
const TAP_MAX_MS: u64 = 1000; // 点击最大持续时间（ms）
const SWIPE_MIN_DIST: i32 = 30; // 滑动最小位移（px）
const LONG_PRESS_MS: u64 = 1000; // 长按最小持续时间（ms，进入编辑模式）

/// linux input_event 事件类型 / 码。
const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const BTN_TOUCH: u16 = 0x14a; // 330
const BTN_LEFT: u16 = 0x110; // 272
const KEY_VOLUMEUP: u16 = 115;
const KEY_VOLUMEDOWN: u16 = 116;

/// 鼠标指针状态：位置（屏幕像素，相对移动累积）、是否按下、是否已移动进入系统。
static mut CURSOR_X: i32 = 270;
static mut CURSOR_Y: i32 = 480;
static mut MOUSE_DOWN: bool = false;
static mut MOUSE_SEEN: bool = true; // 默认显示指针，鼠标移动后跟随
static mut CURSOR_DIRTY: bool = false;

/// 触摸手势状态机。
struct Touch {
    pressed: bool,
    press_x: i32,
    press_y: i32,
    cur_x: i32,
    cur_y: i32,
    press_us: u64,
    max_dist: i32,
    /// 抬起事件的内核时间戳（µs），用于精确计算手势时长。
    up_us: u64,
}

static mut TOUCH: Touch = Touch {
    pressed: false,
    press_x: 0,
    press_y: 0,
    cur_x: 0,
    cur_y: 0,
    press_us: 0,
    max_dist: 0,
    up_us: 0,
};

/// 最近一次绝对坐标（ABS_X / ABS_Y 分属两个事件）。
static mut LAST_ABS_X: i32 = 0;
static mut LAST_ABS_Y: i32 = 0;

/// 识别出的手势。
#[derive(Clone, Copy)]
enum Gesture {
    None,
    Tap {
        x: i32,
        y: i32,
    },
    /// 滑动：位移 (dx, dy) 与持续时间（ms，用于打断动画的速度估算）。
    Swipe {
        dx: i32,
        dy: i32,
        dur_ms: u64,
    },
    LongPress {
        x: i32,
        y: i32,
    },
    /// 系统导航动作（导航栏点击或全面屏手势）。
    Nav(NavAction),
}

/// 触摸面板物理坐标 → 屏幕像素坐标（540x960）。
fn map_screen(dev_x: i32, dev_y: i32) -> (i32, i32) {
    (dev_x.clamp(0, display_w() as i32 - 1), dev_y.clamp(0, display_h() as i32 - 1))
}

/// 非阻塞读取：返回读到的字节数（isize，负值为 errno）。
unsafe fn read_fd(fd: usize, buf: usize, len: usize) -> isize {
    syscall3(SYS_READ, fd, buf, len) as isize
}

/// 解析 input_event 的内核时间戳（tv_sec + tv_usec，µs）。
fn ev_timestamp_us(buf: &[u8]) -> u64 {
    let sec = i64::from_le_bytes([
        buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
    ]);
    let usec = i64::from_le_bytes([
        buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
    ]);
    (sec.max(0) as u64)
        .saturating_mul(1_000_000)
        .saturating_add(usec.max(0) as u64)
}

/// 处理一段 `input_event` 字节流。
///
/// 返回 `(手势, 指针是否移动)`：本段中至多一个完成的手势；鼠标指针移动时
/// 第二项为 true（需要重绘以更新指针位置）。
fn process_events(buf: &[u8]) -> (Option<Gesture>, bool) {
    let mut result = None;
    let mut moved = false;
    let mut i = 0usize;
    while i + 24 <= buf.len() {
        let etype = u16::from_le_bytes([buf[i + 16], buf[i + 17]]);
        let code = u16::from_le_bytes([buf[i + 18], buf[i + 19]]);
        let value = i32::from_le_bytes([buf[i + 20], buf[i + 21], buf[i + 22], buf[i + 23]]);

        match etype {
            EV_REL => {
                // 鼠标相对移动：累积到指针位置并钳制在屏幕内。
                if code == REL_X {
                    unsafe {
                        CURSOR_X = (CURSOR_X + value).clamp(0, display_w() as i32 - 1);
                        MOUSE_SEEN = true;
                        CURSOR_DIRTY = true;
                    }
                    moved = true;
                } else if code == REL_Y {
                    unsafe {
                        CURSOR_Y = (CURSOR_Y + value).clamp(0, display_h() as i32 - 1);
                        MOUSE_SEEN = true;
                        CURSOR_DIRTY = true;
                    }
                    moved = true;
                }
                // 鼠标按住拖动：控制中心滑块跟手。
                if unsafe { MOUSE_DOWN } {
                    let (mx, my) = unsafe { (CURSOR_X, CURSOR_Y) };
                    control_center::cc_drag_move(mx, my);
                }
                // 鼠标拖动同样推进手势轨迹（QEMU virtio-mouse / PS2 相对鼠标场景）：
                // 与触摸路径一致地累计位移，抬起时才能分类出滑动/全面屏手势。
                if unsafe { TOUCH.pressed } {
                    let (cx, cy) = unsafe { (CURSOR_X, CURSOR_Y) };
                    unsafe {
                        TOUCH.cur_x = cx;
                        TOUCH.cur_y = cy;
                        let dx = cx - TOUCH.press_x;
                        let dy = cy - TOUCH.press_y;
                        let d = isqrt(dx * dx + dy * dy);
                        if d > TOUCH.max_dist {
                            TOUCH.max_dist = d;
                        }
                    }
                }
            }
            EV_ABS => unsafe {
                // 单点触摸：ABS_X / ABS_Y；多点（ABS_MT_*）为骨架。
                if code == ABS_X {
                    LAST_ABS_X = value;
                    // 绝对定位指针（virtio-tablet）：光标跟随到该位置
                    CURSOR_X = value.clamp(0, display_w() as i32 - 1);
                    MOUSE_SEEN = true;
                    CURSOR_DIRTY = true;
                    moved = true;
                } else if code == ABS_Y {
                    LAST_ABS_Y = value;
                    CURSOR_Y = value.clamp(0, display_h() as i32 - 1);
                    MOUSE_SEEN = true;
                    CURSOR_DIRTY = true;
                    moved = true;
                }
                if TOUCH.pressed {
                    let (sx, sy) = map_screen(LAST_ABS_X, LAST_ABS_Y);
                    TOUCH.cur_x = sx;
                    TOUCH.cur_y = sy;
                    let dx = sx - TOUCH.press_x;
                    let dy = sy - TOUCH.press_y;
                    let d = isqrt(dx * dx + dy * dy);
                    if d > TOUCH.max_dist {
                        TOUCH.max_dist = d;
                    }
                    // 控制中心滑块拖动跟手。
                    control_center::cc_drag_move(sx, sy);
                }
            },
            EV_KEY => {
                if code == KEY_VOLUMEUP && value == 1 {
                    unsafe { volume_key_step(true) };
                } else if code == KEY_VOLUMEDOWN && value == 1 {
                    unsafe { volume_key_step(false) };
                } else if code == BTN_LEFT {
                    // 鼠标左键（QEMU GUI 的 virtio-tablet 点击也以 BTN_LEFT 上报）：
                    // 与 BTN_TOUCH 共用同一套完整手势识别 —— 点击 / 滑动 /
                    // 底部上滑 / 边缘返回 / 长按，使 QEMU 下全面屏手势同样可用。
                    if value == 1 {
                        unsafe {
                            MOUSE_DOWN = true;
                            MOUSE_PRESS_US = now_us();
                            MOUSE_LONG = false;
                            TOUCH.pressed = true;
                            TOUCH.press_x = CURSOR_X;
                            TOUCH.press_y = CURSOR_Y;
                            TOUCH.cur_x = CURSOR_X;
                            TOUCH.cur_y = CURSOR_Y;
                            TOUCH.press_us = ev_timestamp_us(&buf[i..]);
                            TOUCH.max_dist = 0;
                            // 锁屏时图标按压反馈死状态防护：PressIn 抬起路径
                            // 被 handle_lock_input 消费，无 cancel_press 机会 →
                            // 每帧全屏重绘 + 图标卡在按压态。
                            if !control_center::cc_visible() && !LOCKED {
                                on_press(CURSOR_X, CURSOR_Y);
                            }
                            // 控制中心交互（开关按压反馈 / 滑块拖动）。
                            control_center::cc_touch_down(CURSOR_X, CURSOR_Y);
                        }
                    } else if value == 0 && unsafe { MOUSE_DOWN } {
                        unsafe {
                            MOUSE_DOWN = false;
                        }
                        // 鼠标长按抬起：吞掉本次点击（避免长按后误触移除）。
                        if unsafe { MOUSE_LONG } {
                            unsafe {
                                MOUSE_LONG = false;
                            }
                        } else {
                            unsafe {
                                TOUCH.up_us = ev_timestamp_us(&buf[i..]);
                            }
                            // 控制中心滑块拖动结束时吞掉本次手势（不触发点击/滑动）。
                            let dragged = control_center::cc_touch_up();
                            if !dragged {
                                if let Some(g) = finish_touch() {
                                    result = Some(g);
                                }
                            }
                        }
                    }
                } else if code == BTN_TOUCH {
                    if value == 1 {
                        unsafe {
                            let (sx, sy) = map_screen(LAST_ABS_X, LAST_ABS_Y);
                            TOUCH.pressed = true;
                            TOUCH.press_x = sx;
                            TOUCH.press_y = sy;
                            TOUCH.cur_x = sx;
                            TOUCH.cur_y = sy;
                            TOUCH.press_us = ev_timestamp_us(&buf[i..]);
                            TOUCH.max_dist = 0;
                            // 按压反馈 / 编辑模式拖拽开始（锁屏时不进入按压态）
                            if !control_center::cc_visible() && !LOCKED {
                                on_press(sx, sy);
                            }
                            // 控制中心交互（开关按压反馈 / 滑块拖动）。
                            control_center::cc_touch_down(sx, sy);
                        }
                        print("[input] 按下（");
                        print_dec(unsafe { TOUCH.press_x } as u32);
                        print(",");
                        print_dec(unsafe { TOUCH.press_y } as u32);
                        print(")\n");
                    } else if value == 0 {
                        unsafe {
                            TOUCH.up_us = ev_timestamp_us(&buf[i..]);
                        }
                        // 控制中心滑块拖动结束时吞掉本次手势（不触发点击/滑动）。
                        let dragged = control_center::cc_touch_up();
                        if !dragged {
                            result = finish_touch();
                        }
                    }
                }
            }
            // EV_SYN 为帧边界：手势在 BTN_TOUCH / BTN_LEFT 抬起时完成（同一识别路径）。
            _ => {}
        }
        i += 24;
    }
    (result, moved)
}

/// 抬起时分类手势：系统导航（按钮/手势）优先，其次点击 / 滑动 / 长按。
fn finish_touch() -> Option<Gesture> {
    unsafe {
        if !TOUCH.pressed {
            return None;
        }
        TOUCH.pressed = false;
        // 用内核事件时间戳计算手势时长（事件可能成批处理，now_us 会低估）
        let dur_ms = TOUCH.up_us.saturating_sub(TOUCH.press_us) / 1000;
        let dist = TOUCH.max_dist;
        let (x, y) = (TOUCH.cur_x, TOUCH.cur_y);
        // 系统导航优先：三键点击 / 全面屏手势（底部上滑、边缘返回）
        let mode = nav_mode();
        let a = nav_hit(x, y, mode);
        if a != NavAction::None {
            return Some(Gesture::Nav(a));
        }
        let g = classify_swipe(TOUCH.press_x, TOUCH.press_y, x, y, dur_ms, mode);
        if g != NavAction::None {
            return Some(Gesture::Nav(g));
        }
        let g = if dist <= TAP_MAX_DIST {
            if dur_ms >= LONG_PRESS_MS {
                Gesture::LongPress { x, y }
            } else if dur_ms <= TAP_MAX_MS {
                Gesture::Tap { x, y }
            } else {
                Gesture::None
            }
        } else if dist > SWIPE_MIN_DIST {
            Gesture::Swipe {
                dx: TOUCH.cur_x - TOUCH.press_x,
                dy: TOUCH.cur_y - TOUCH.press_y,
                dur_ms,
            }
        } else {
            Gesture::None
        };
        Some(g)
    }
}

/// 处理一个完成的手势：点击启动应用、滑动切页、长按提示。
/// 返回是否发生了需要重绘的界面变化（本次实现中为点击命中图标并拉起应用）。
fn handle_gesture(g: Gesture) -> bool {
    // 锁屏态：所有手势先交给锁屏处理，桌面逻辑完全旁路。
    if unsafe { LOCKED } {
        return handle_lock_input(g);
    }
    // 控制中心 / 通知中心：优先消费手势（角部下拉打开、上滑/点空白关闭）。
    if control_center::cc_handle(g) {
        return true;
    }
    match g {
        Gesture::Tap { x, y } => {
            print("[input] 抬起（");
            print_dec(x as u32);
            print(",");
            print_dec(y as u32);
            print("）→ 检测到点击\n");
            unsafe {
                RIPPLE_X = x;
                RIPPLE_Y = y;
                RIPPLE_START = now_us();
                RIPPLE_ACTIVE = true;
            }
            // 来电/通话横幅：点击打开电话应用（接听或查看通话）。
            if call_banner_hit(x, y) {
                if let Some(i) = app_index_by_key("phone") {
                    print("[banner] 通话 → 打开电话\n");
                    start_launch(i);
                }
                return true;
            }
            // 最近任务面板打开时：点击卡片启动应用，点击空白关闭面板。
            if unsafe { RECENTS_OPEN } {
                if unsafe { RECENTS_CLOSING } {
                    return true;
                }
                if let Some(i) = recents_hit(x, y) {
                    // 启动/恢复转场从所点卡片放大进入（ColorOS/鸿蒙卡片起点语义）。
                    unsafe {
                        for slot in 0..RECENTS_COUNT {
                            if RECENTS_LIST[slot] == i {
                                let (rx, ry) = recents_card_rect(slot);
                                set_launch_anchor(
                                    rx + RECENTS_CARD_W / 2,
                                    ry + RECENTS_CARD_H / 2,
                                );
                                break;
                            }
                        }
                    }
                    // 不走 150ms 关闭动画：启动转场立即从卡片放大覆盖全屏，
                    // 动画期快照桌面时不再绘制面板（否则快照带面板残影）。
                    // 直接复位面板状态（recents_open 打开时全部重建，无残留）。
                    unsafe {
                        RECENTS_OPEN = false;
                        RECENTS_CLOSING = false;
                        REC_DRAG_SLOT = usize::MAX;
                        REC_FLY_APP = usize::MAX;
                        REC_BACK = false;
                        REC_BACK_SLOT = usize::MAX;
                        REC_SHIFT_T0 = 0;
                        REC_REMOVED_SLOT = usize::MAX;
                    }
                    start_launch(i);
                } else {
                    print("[input] 点击关闭最近任务\n");
                    recents_close();
                }
                return true;
            }
            if y < STATUS_H && x < 120 {
                unsafe {
                    SHOW_BATTERY_PERCENT = !SHOW_BATTERY_PERCENT;
                }
                show_toast(txt(
                    if unsafe { SHOW_BATTERY_PERCENT } {
                        "Battery percentage ON"
                    } else {
                        "Battery percentage OFF"
                    },
                    if unsafe { SHOW_BATTERY_PERCENT } {
                        "电量百分比已开启"
                    } else {
                        "电量百分比已关闭"
                    },
                ));
                return true;
            }
            // 文件夹重命名键盘
            if unsafe { RENAME_OPEN } {
                if y >= KB_Y0 {
                    rename_key_hit(x, y);
                } else {
                    unsafe {
                        RENAME_OPEN = false;
                        FOLDER_TILE_DIRTY = true;
                    }
                }
                return true;
            }
            // 文件夹打开态：面板外点击关闭；点名称重命名；点图标启动应用。
            if unsafe { FOLDER_PHASE != FolderPhase::Closed } {
                let (px, py, pw, ph) = folder_panel_rect();
                if x < px || x >= px + pw || y < py || y >= py + ph {
                    unsafe {
                        FOLDER_LAUNCH = usize::MAX;
                    }
                    folder_start_close();
                    return true;
                }
                if y >= py + 14 && y < py + 62 {
                    rename_open();
                    return true;
                }
                if let Some(app) = folder_hit(x, y) {
                    unsafe {
                        FOLDER_LAUNCH = app;
                    }
                    folder_start_close();
                    return true;
                }
                return true;
            }
            if unsafe { EDIT_MODE } {
                if unsafe { DRAG_ACTIVE } {
                    edit_drop(x, y);
                    return true;
                }
                // 编辑选择卡打开：模态，吞掉全部点击。
                if unsafe { EDIT_SHEET != 0 } {
                    edit_sheet_tap(x, y);
                    return true;
                }
                // 底部编辑条：壁纸 / 小组件 / 桌面设置（HyperOS 3）。
                if unsafe { EDIT_MENU } {
                    if let Some(i) = edit_item_hit(x, y) {
                        edit_open_sheet(i);
                        return true;
                    }
                    let by = edit_bar_y();
                    if x >= edit_bar_x() && x < edit_bar_x() + EDIT_BAR_W && y >= by && y < by + EDIT_BAR_H {
                        // 点编辑条空白（非按钮）不退出编辑。
                        return true;
                    }
                }
                if let Some(p) = hit_item(x, y) {
                    match p.kind {
                        ItemKind::App(app) => remove_app(app),
                        ItemKind::Folder => {
                            exit_edit_mode();
                            folder_start_open();
                        }
                        ItemKind::Widget(k) => edit_remove_widget(k),
                    }
                } else {
                    exit_edit_mode();
                }
                return true;
            }
            match hit_item(x, y) {
                Some(p) => match p.kind {
                    ItemKind::App(app) => {
                        start_launch(app);
                    }
                    ItemKind::Folder => folder_start_open(),
                    ItemKind::Widget(k) => widget_launch(k),
                },
                None => {
                    if let Some(app) = hit_dock(x, y) {
                        start_launch(app);
                    } else {
                        cancel_press();
                    }
                }
            }
            true
        }
        Gesture::Swipe { dx, dy, dur_ms } => {
            print("[input] 抬起 → 检测到滑动（");
            print_dec(dx as u32);
            print(",");
            print_dec(dy as u32);
            print(")\n");
            // 打断启动动画：应用启动转场未播完时上划 → 图标飞出、1s 后弹回原位
            if unsafe { MOTION.phase == Phase::Launch } && dy < 0 {
                let app = unsafe { MOTION.app };
                start_fly_away(app, dx, dy, dur_ms);
                return true;
            }
            // 跟手翻页结算：本轮触摸已进入翻页语义，按位移/速度弹簧吸附。
            if unsafe { PAGE_DRAG } {
                let vel = if dur_ms > 0 {
                    dx as f32 / dur_ms as f32 * 1000.0
                } else {
                    0.0
                };
                let (off, w) = unsafe { (PAGE_OFFSET, display_w() as f32) };
                let dir = if off < -w * 0.25 || vel < -600.0 {
                    1
                } else if off > w * 0.25 || vel > 600.0 {
                    -1
                } else {
                    0
                };
                page_settle(dir, vel);
                return true;
            }
            // 最近任务面板打开时：上滑清理结算 / 忽略其它滑动（不翻页）。
            if unsafe { RECENTS_OPEN } {
                recents_drag_settle();
                return true;
            }
            if unsafe { EDIT_MODE } {
                if unsafe { DRAG_ACTIVE } {
                    let (ex, ey) = unsafe { (TOUCH.cur_x, TOUCH.cur_y) };
                    edit_drop(ex, ey);
                }
                return true;
            }
            if unsafe { FOLDER_PHASE != FolderPhase::Closed || RENAME_OPEN } {
                // 文件夹/重命名打开时禁止切页
                cancel_press();
                return true;
            }
            if dx.abs() > SWIPE_MIN_DIST && unsafe { MOTION.phase != Phase::Return } {
                if unsafe { BOOT_ACTIVE } {
                    // 渐进式启动期间保持瞬切（相邻页图标缓存尚未按需构建）。
                    unsafe {
                        if dx < 0 {
                            CURRENT_PAGE = (CURRENT_PAGE + 1).min(page_count() - 1);
                        } else {
                            CURRENT_PAGE = CURRENT_PAGE.saturating_sub(1);
                        }
                        NEEDS_REDRAW = true;
                    }
                } else {
                    // 翻页动画（ColorOS 15 页面滑动吸附）。
                    page_settle(if dx < 0 { 1 } else { -1 }, 0.0);
                    return true;
                }
            }
            cancel_press();
            true
        }
        Gesture::LongPress { x, y } => {
            print("[input] 长按（");
            print_dec(x as u32);
            print(",");
            print_dec(y as u32);
            print(")\n");
            unsafe {
                if EDIT_MODE {
                    if DRAG_ACTIVE {
                        let (ex, ey) = (TOUCH.cur_x, TOUCH.cur_y);
                        edit_drop(ex, ey);
                    }
                } else if FOLDER_PHASE == FolderPhase::Closed && !RENAME_OPEN {
                    // 长按应用图标 / 桌面空白处（HyperOS 3）→ 编辑模式 + 底部编辑条。
                    let on_blank = match hit_item(x, y) {
                        Some(p) => matches!(p.kind, ItemKind::App(_)),
                        None => hit_dock(x, y).is_none()
                            && y >= STATUS_H
                            && y < dock_y()
                            && !control_center::cc_visible(),
                    };
                    if on_blank {
                        enter_edit_mode();
                    }
                }
            }
            cancel_press();
            true
        }
        Gesture::Nav(a) => {
            print("[input] 导航操作\n");
            // 启动转场未播完时上划（手势模式底部上滑=桌面）同样打断启动：
            // 以等效的上滑手势让图标飞出。
            if unsafe { MOTION.phase == Phase::Launch }
                && (a == NavAction::Home || a == NavAction::Recents)
            {
                let app = unsafe { MOTION.app };
                start_fly_away(app, 0, -160, 180);
                return true;
            }
            // 跟手翻页/清理拖动被导航手势打断：直接结算，避免状态残留。
            if unsafe { PAGE_DRAG } {
                page_settle(0, 0.0);
            }
            if unsafe { REC_DRAG_SLOT != usize::MAX } {
                recents_drag_settle();
            }
            unsafe {
                match a {
                    NavAction::Back => {
                        if FOLDER_PHASE != FolderPhase::Closed {
                            FOLDER_LAUNCH = usize::MAX;
                            folder_start_close();
                        } else if RENAME_OPEN {
                            RENAME_OPEN = false;
                            FOLDER_TILE_DIRTY = true;
                        } else {
                            // 桌面无上级页面：提示已在桌面。
                            show_toast(txt("Already on home screen", "已在桌面"));
                        }
                    }
                    NavAction::Home => {
                        CURRENT_PAGE = 0;
                        SHADE_OPEN = false;
                        recents_close();
                        exit_edit_mode();
                        RENAME_OPEN = false;
                        FOLDER_PHASE = FolderPhase::Closed;
                        FOLDER_LAUNCH = usize::MAX;
                    }
                    NavAction::Recents => {
                        FOLDER_PHASE = FolderPhase::Closed;
                        FOLDER_LAUNCH = usize::MAX;
                        RENAME_OPEN = false;
                        if RECENTS_OPEN {
                            recents_close();
                        } else {
                            recents_open();
                        }
                        SHADE_OPEN = false;
                    }
                    NavAction::None => {}
                }
            }
            cancel_press();
            true
        }
        Gesture::None => false,
    }
}

/// 排空 /dev/input/event0 的非阻塞事件流，逐段解析并处理手势。
/// 返回本批事件中是否产生了需要重绘的变化。
///
/// 注意：鼠标移动不再触发整屏重绘 —— process_events 只置 CURSOR_DIRTY，
/// 主循环走 `move_cursor_fb`（overlay 快速路径），只有手势/状态变化才整屏重绘。
/// 最近一次输入事件到达时刻（丢抬起看门狗用）。
static mut LAST_EV_US: u64 = 0;
/// 主循环帧计数（低频轮询分频用）。
static mut POLL_DIV: u32 = 0;

fn handle_input(input_fd: isize) -> bool {
    let mut redraw = false;
    loop {
        // 256B（10 个 input_event）：快速滑动时每帧多次 2 事件的小读改为
        // 一批，evdev 保证整事件返回，无半包风险。
        let mut buf = [0u8; 256];
        let n = unsafe { read_fd(input_fd as usize, buf.as_mut_ptr() as usize, buf.len()) };
        if n <= 0 {
            break; // EAGAIN（无事件）或读取错误
        }
        unsafe {
            LAST_EV_US = now_us();
            FRAME_INPUT = true; // 本帧有输入：帧预算睡眠据此跳过（光标流畅优先）
        }
        let (g, _moved) = process_events(&buf[..n as usize]);
        if let Some(g) = g {
            if handle_gesture(g) {
                redraw = true;
            }
        }
    }
    redraw
}

/// Settings 图标中心（供固定坐标模拟点击）。
fn settings_icon_center() -> (i32, i32) {
    unsafe {
        for i in 0..DOCK_COUNT {
            if APPS[DOCK_APPS[i]].key == "settings" {
                let (dx, dy) = dock_rect(i);
                return (dx + DOCK_ICON / 2, dy + DOCK_ICON / 2);
            }
        }
    }
    (display_w() as i32 / 2, display_h() as i32 / 2)
}

// ==================== 运动 / 动画（对标 iOS + Android） ====================
//
// 与内核 kunxcore/src/anim.rs 遵循同一运动规范（数值见 docs/animations.md）：
//   - 缓动曲线：iOS Core Animation（EaseIn/EaseOut/EaseInEaseOut）
//     + Android Material（FastOutSlowIn/LinearOutSlowIn/FastOutLinearIn/Emphasized）
//   - 弹簧：阻尼谐振子（半隐式欧拉积分，无 exp 依赖）
//   - 交互：图标按压反馈（0.85 缩放）+ 应用启动缩放转场（iOS app-open 风格）
//     + 返回缩放转场（iOS app-dismiss 风格）

/// 定点缩放：1.0 = 256。
const SCALE_1: u32 = 256;
/// 编辑模式图标晃动正弦表（16 项，±100 = ±1.0）：平滑摆动替代方波跳变，
/// 每图标相位错开，观感为连续的"轻颤"而非"闪烁"。
const SINE16: [i32; 16] = [
    0, 38, 71, 92, 100, 92, 71, 38, 0, -38, -71, -92, -100, -92, -71, -38,
];

/// 缓动曲线（与内核 anim.rs 同规范）。
#[derive(Clone, Copy, PartialEq)]
enum Easing {
    Linear,
    EaseIn,
    EaseOut,
    EaseInEaseOut,
    FastOutSlowIn,
    LinearOutSlowIn,
    FastOutLinearIn,
    Emphasized,
    /// ColorOS 17 标准曲线（与 shared/motion.rs 同值）。
    ColorOSStandard,
    /// ColorOS 强调入场曲线。
    ColorOSEmphasized,
}

impl Easing {
    fn cp(self) -> (f32, f32, f32, f32) {
        match self {
            Easing::Linear => (0.0, 0.0, 1.0, 1.0),
            Easing::EaseIn => (0.42, 0.0, 1.0, 1.0),
            Easing::EaseOut => (0.0, 0.0, 0.58, 1.0),
            Easing::EaseInEaseOut => (0.42, 0.0, 0.58, 1.0),
            Easing::FastOutSlowIn => (0.4, 0.0, 0.2, 1.0),
            Easing::LinearOutSlowIn => (0.0, 0.0, 0.2, 1.0),
            Easing::FastOutLinearIn => (0.4, 0.0, 1.0, 1.0),
            Easing::Emphasized => (0.2, 0.0, 0.0, 1.0),
            Easing::ColorOSStandard => (0.22, 1.0, 0.36, 1.0),
            Easing::ColorOSEmphasized => (0.3, 0.0, 0.1, 1.0),
        }
    }
    fn sample(self, t: f32) -> f32 {
        let (x1, y1, x2, y2) = self.cp();
        solve_bezier(x1, y1, x2, y2, t)
    }
}

#[inline]
fn bezier_sample(a: f32, b: f32, c: f32, d: f32, t: f32) -> f32 {
    let mt = 1.0 - t;
    let mt2 = mt * mt;
    let mt3 = mt2 * mt;
    let t2 = t * t;
    let t3 = t2 * t;
    a * mt3 + 3.0 * b * mt2 * t + 3.0 * c * mt * t2 + d * t3
}

#[inline]
fn bezier_deriv(a: f32, b: f32, c: f32, d: f32, t: f32) -> f32 {
    let mt = 1.0 - t;
    3.0 * mt * mt * (b - a) + 6.0 * mt * t * (c - b) + 3.0 * t * t * (d - c)
}

/// 求贝塞尔 x 曲线在给定 x 处的参数 t（牛顿 + 二分）。
fn solve_x(x1: f32, x2: f32, x: f32) -> f32 {
    let mut t = x;
    let mut converged = false;
    for _ in 0..8 {
        let err = bezier_sample(0.0, x1, x2, 1.0, t) - x;
        if err.abs() < 1e-4 {
            converged = true;
            break;
        }
        let d = bezier_deriv(0.0, x1, x2, 1.0, t);
        if d.abs() < 1e-6 {
            break;
        }
        t -= err / d;
    }
    if converged {
        return t.clamp(0.0, 1.0);
    }
    // 二分细化；用牛顿结果收窄区间（每 tween 每帧省 ~8 次 bezier 求值）。
    let (mut lo, mut hi) = if t > x {
        (0.0f32, t.clamp(0.0, 1.0))
    } else {
        (t.clamp(0.0, 1.0), 1.0f32)
    };
    for _ in 0..12 {
        let m = (lo + hi) * 0.5;
        if bezier_sample(0.0, x1, x2, 1.0, m) < x {
            lo = m;
        } else {
            hi = m;
        }
    }
    ((lo + hi) * 0.5).clamp(0.0, 1.0)
}

fn solve_bezier(x1: f32, y1: f32, x2: f32, y2: f32, x: f32) -> f32 {
    bezier_sample(0.0, y1, y2, 1.0, solve_x(x1, x2, x))
}

fn fsqrt(x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    let mut r = x * 0.5;
    for _ in 0..8 {
        r = 0.5 * (r + x / r);
    }
    r
}

/// 应用图标中心（桌面页优先，其次 Dock；文件夹内应用返回文件夹锚点）。
fn icon_center(app_idx: usize) -> (i32, i32) {
    unsafe {
        let cols = GRID_COLS;
        for page in 0..PAGE_COUNT {
            let mut placed = [PlacedItem::zero(); MAX_PAGE_ITEMS];
            let n = layout_page(&PAGES[page], cols, &mut placed);
            for i in 0..n {
                if let ItemKind::App(a) = placed[i].kind {
                    if a == app_idx {
                        let (x, y, w, h) = item_rect(&placed[i], cols);
                        return (x + w / 2, y + h / 2);
                    }
                }
            }
        }
        for i in 0..DOCK_COUNT {
            if DOCK_APPS[i] == app_idx {
                let (dx, dy) = dock_rect(i);
                return (dx + DOCK_ICON / 2, dy + DOCK_ICON / 2);
            }
        }
        // 文件夹内应用：以文件夹图标中心为启动锚点。
        for i in 0..FOLDER_COUNT {
            if FOLDER_APPS[i] == app_idx {
                let (ax, ay) = folder_icon_center();
                return (ax, ay);
            }
        }
    }
    (display_w() as i32 / 2, display_h() as i32 / 2)
}

// ==================== 渐进式启动 ====================

/// 启动第 0 帧：壁纸 + 状态栏 + Dock 底条 + 加载指示器（无图标）。
/// 锁屏态直接渲染锁屏首帧，不做渐进加载。
fn boot_begin() {
    unsafe {
        BOOT_ACTIVE = true;
        BOOT_LIMIT = 0;
        BOOT_TOTAL = PAGES[0].count + DOCK_COUNT;
        BOOT_BUILT = 0;
    }
    // 开机渐亮（B8）：首帧以 α≈0 上屏（首个 flip 走 LUT 通道），桌面在
    // ~520ms 内点亮；与内核启动画面 150ms 淡出自然交叠。
    // 锁屏启动（OOBE 设了 PIN/图案/密码）不得开启：锁屏是静态页，主循环
    // 无逐帧 flip 驱动，渐亮 α 永远停在 ≈0 → 整屏黑（GUI 冒烟实拍确认）。
    // 锁屏亮度语义由锁屏自身渲染承担。
    if !unsafe { LOCKED } {
        boot_fade_start();
    }
    render_frame();
    flip();
    // 桌面首帧已渲染：触发内核侧启动画面 150ms 线性淡出（无启动画面时无操作）。
    splash_fade();
    unsafe {
        draw_cursor_overlay();
        if LOCKED {
            BOOT_ACTIVE = false;
        }
    }
}

/// 渐进式图标加载：每批 4 个（先预渲染缓存瓦片再绘制），单帧 < 100ms。
/// 每批完成后翻转一次，图标逐批出现在网格与 Dock 上。
fn boot_run() {
    unsafe {
        if !BOOT_ACTIVE || LOCKED {
            return;
        }
        while BOOT_LIMIT < BOOT_TOTAL {
            BOOT_LIMIT = (BOOT_LIMIT + 4).min(BOOT_TOTAL);
            while BOOT_BUILT < BOOT_LIMIT && BOOT_BUILT < VISIBLE_COUNT {
                build_icon_cache_entry(VISIBLE[BOOT_BUILT]);
                BOOT_BUILT += 1;
            }
            render_frame();
            flip();
            draw_cursor_overlay();
        }
        BOOT_ACTIVE = false;
    }
}

// ==================== 主流程 ====================

#[no_mangle]
pub extern "C" fn k_main(_argc: usize, _argv: *const usize) -> usize {
    unsafe {
        BOOT_T0 = now_us();
    }
    // 门控文件复位为放行态：launcher 是门控创建者，自身 font_init 不应等待；
    // 也避免上次异常退出残留 "0" 导致死等。
    app_launch::gate_reset();
    print("[launcher] KunxOS 桌面启动器启动中\n");

    // 打开 /dev/fb0 并 mmap 到用户空间，直接绘制像素。
    // 首次启动时 OOBE 已在显存预绘桌面基底帧，进程切换期间屏幕保持该帧。
    // 失败原因（open 返回码 / mmap 返回值）已在 fb_init 内分别打印。
    if !fb_init() {
        print("[launcher] 帧缓冲初始化失败，无帧缓冲\n");
        unsafe {
            exit(1);
        }
    }
    print("[launcher] 帧缓冲 ");
    print_dec(unsafe { FB_W } as u32);
    print("x");
    print_dec(unsafe { FB_H } as u32);
    print(" 已映射\n");

    // 加载平滑字体（/fonts/cn.ttf 常规 + /fonts/bold.ttf 标题，整系统文字走 TTF）。
    // 注意：shared/ttf_text.rs 的 brk 分配器已改为「大块缓冲 bump」——单次 brk 拉入
    // 4MB，fontdue 解析期间 ~3 万次逐页 syscall 降为几十次，TCG 宿主下两个字体在
    // 秒级完成（此前逐页版本实测单字体 ~30s，启动看起来「永久卡住」）。
    // 若字体未就绪，文本管线自动回退内置点阵字库（ttf_glyph / ttf_glyph_px →
    // draw_bitmap_scaled），桌面仍可靠渲染。
    // 注：内核侧启动画面 logo 由内核绘制，淡出由本应用首帧后的 splash_fade() 触发。
    let font_t0 = now_us();
    ttf_text::font_init_launcher();
    print("[launcher] font_init done (launcher-cn + launcher-bold)\n");
    print("[boot] font_init ");
    print_dec(((now_us() - font_t0) / 1000) as u32);
    print("ms\n");
    // 读取桌面应用图标贴图（tools/make_icons.py 生成，随 rootfs 以
    // /share/app_icons.rgba 提供）。缺失/长度不符时 install 返回 false，
    // 图标回退程序化几何绘制，桌面仍可靠渲染。
    let icon_n = unsafe { read_file("/share/app_icons.rgba", &mut ICON_FILE_BUF) };
    if icon_n == app_icons::ALL_BYTES as isize && app_icons::install(unsafe { &ICON_FILE_BUF }) {
        print("[launcher] 图标贴图已加载 (21 apps)\n");
    } else {
        print("[launcher] 图标贴图缺失/损坏，回退程序化图标\n");
    }
    // 读取 /data/oobe/modules 与 modules_removed，构建可见应用列表。
    filter_modules();
    load_preferences();
    // 读取 OOBE 安全配置（PIN/图案/密码哈希 + 远程锁定标志），决定是否锁屏。
    load_security();

    // 渐进式启动：第 0 帧 = 壁纸 + 状态栏 + 加载指示器，随后图标逐批出现。
    boot_begin();
    boot_run();

    // 首帧完整桌面（全部图标 + 小组件），随后进入主循环。
    unsafe {
        NEEDS_REDRAW = true;
    }
    render_frame();
    flip();
    // 首帧后同样以 overlay 形式画上光标。
    draw_cursor_overlay();
    unsafe {
        NEEDS_REDRAW = false;
        LAST_MINUTE = now_us() / 60_000_000;
    }
    print("[launcher] 桌面就绪，");
    print_dec(unsafe { VISIBLE_COUNT } as u32);
    print(" 个应用\n");
    let lit = count_pixels();
    print("[launcher] 已渲染 ");
    print_dec(lit as u32);
    print(" px\n");

    let start = now_us();
    let mut sim_clicked = false;
    let mut frame_clock = display::FrameClock::new();
    let mut display_query_at = 0u64;
    let mut geometry_query_at = 0u64;

    // 打开真实输入设备（非阻塞）；失败则回退为固定坐标模拟点击。
    let input_fd = unsafe { open(INPUT_PATH, O_RDONLY | O_NONBLOCK) };
    if input_fd < 0 {
        print("[input] /dev/input/event0 未就绪，回退到模拟点击\n");
    } else {
        print("[input] /dev/input/event0 就绪\n");
    }

    loop {
        // 帧开始时刻（µs）：既是本帧时间戳，也是帧预算的起点
        let frame_start = now_us();
        let now = frame_start;
        if now >= geometry_query_at {
            refresh_geometry();
            geometry_query_at = now.saturating_add(33_000);
        }
        if now >= display_query_at {
            refresh_display_target();
            display_query_at = now.saturating_add(1_000_000);
        }

        // 0. 生命周期：应用前台/恢复期间，launcher 不渲染桌面、不读输入
        //    （应用独占 fb0 与输入设备）；只轮询 wait4(WNOHANG) 与 lifd 事件。
        if app_life::app_active() {
            let changed = poll_foreground();
            if changed {
                unsafe {
                    NEEDS_REDRAW = true;
                }
            }
            // 恢复转场：应用末帧快照从图标放大到全屏（应用仍 SIGSTOP）。
            if app_life::in_resuming() {
                if motion_advance(now) {
                    unsafe {
                        NEEDS_REDRAW = true;
                    }
                }
                if unsafe { NEEDS_REDRAW } {
                    render_frame();
                    flip();
                    unsafe {
                        NEEDS_REDRAW = false;
                    }
                }
            }
            // B10 占位页骨架屏呼吸：应用首帧未就绪的等待期内保持加载反馈
            //（内部 4ms 节流 + 骨架区脏矩形 flip，开销极小；应用首帧写入
            // 显存后基线偏离自动停止）。
            placeholder_breathe(now);
            // 返回转场桌面预烘焙（2026-10-18 上滑退出卡顿修复）：应用首帧
            // 已上屏（占位页停）且无动画进行时，趁空闲把整幅桌面渲染进
            // DESK_BUF（不 flip 不触显存，完全隐形）——上滑返回手势路径
            // 零整屏渲染，免掉「卡一下」。
            if !app_life::in_resuming() && !app_launch::placeholder_on() {
                app_launch::desk_bake_for_return();
            }
            // 前台等待帧距 4ms（≈250fps 采样；内核精确睡眠后为真实 4ms，
            // 此前 sleep_ms(8) 被 10ms tick 量化成 ~100fps 上限）。
            sleep_us(4_000);
            continue;
        }
        // 0.5 桌面期间：处理 lifd 事件（LMK 击杀后台应用 → 回收清理）。
        // 每 4 帧轮询一次（lifd 事件低频；此前每帧一次 open(ENOENT) 的
        // 空 syscall 占掉主循环预算）。
        let poll_div = unsafe { POLL_DIV.wrapping_add(1) };
        unsafe { POLL_DIV = poll_div };
        if poll_div & 3 == 0 && poll_background_events() {
            unsafe {
                NEEDS_REDRAW = true;
            }
        }
        // 0.6 非阻塞回收被取消启动的应用子进程（上划打断：应用退出时机不可控，
        //     同步 waitpid 会冻结主循环，见 app_launch::start_fly_away）。
        if poll_cancel_reap() {
            unsafe {
                NEEDS_REDRAW = true;
            }
        }

        // 1. 状态栏时钟：分钟变化时只重绘状态栏行（局部脏矩形）。
        //    第一屏的时钟小组件每秒已整屏重绘、天然刷新状态栏；其余页面
        //    状态栏时间变化只影响顶部 24px，走 redraw_status_bar_fast()
        //    局部路径，不做全屏重绘（背景渐变 + 波形 + 图标 + TTF 全部省掉）。
        let minute = now / 60_000_000;
        if unsafe { minute != LAST_MINUTE } {
            unsafe {
                LAST_MINUTE = minute;
                if LOCKED || FOLDER_PHASE != FolderPhase::Closed || RENAME_OPEN {
                    // 覆盖层（锁屏/文件夹/重命名）按原整屏路径。文件夹打开
                    // 期间压暗缓存会把重绘的新帧 memcpy 抹回旧帧（状态栏
                    // 时间停走）——重绘前先失效缓存。
                    if FOLDER_PHASE != FolderPhase::Closed {
                        FOLDER_DIM_OK = false;
                    }
                    NEEDS_REDRAW = true;
                } else if CURRENT_PAGE != 0 {
                    // 其余页面：状态栏行局部重绘
                    STATUS_DIRTY = true;
                } else if RECENTS_OPEN {
                    NEEDS_REDRAW = true;
                } else {
                    // 首页：状态栏 + 时钟小组件都走局部重绘（数字时间/日期
                    // 在小组件内随本次刷新更新）
                    redraw_status_bar_fast();
                    if !redraw_clock_widget_fast() {
                        NEEDS_REDRAW = true;
                    }
                }
            }
        }
        // 1.2 时钟小组件（第一屏，含秒针）每秒刷新；相册小组件每 3s 轮播。
        let sec = now / 1_000_000;
        if unsafe { sec != LAST_SECOND } {
            unsafe {
                LAST_SECOND = sec;
                // 页 0 时钟小组件被编辑器移除（WGT_MASK bit0=0）且最近任务
                // 未开时，秒级无内容可更新：跳过 —— 否则局部重绘恒返回
                // false，退化为每秒一次整屏 render_frame（TCG 50~150ms 常驻
                // 卡顿）。
                if CURRENT_PAGE == 0
                    && !LOCKED
                    && FOLDER_PHASE == FolderPhase::Closed
                    && !RENAME_OPEN
                    && (WGT_MASK & 1 != 0 || RECENTS_OPEN)
                {
                    // 秒针更新走小组件局部重绘（~5ms），不再整屏 render_frame
                    //（整屏路径 TCG 下 50~150ms，每秒卡顿一次即「鼠标非常卡」）。
                    if RECENTS_OPEN || !redraw_clock_widget_fast() {
                        NEEDS_REDRAW = true;
                    }
                }
            }
        }
        let tick = (now / 3_000_000) as usize;
        if unsafe { tick != GALLERY_TICK } {
            unsafe {
                GALLERY_TICK = tick;
                if CURRENT_PAGE == 1
                    && !LOCKED
                    && FOLDER_PHASE == FolderPhase::Closed
                    && !RENAME_OPEN
                {
                    NEEDS_REDRAW = true;
                }
            }
        }
        // 1.4 鼠标长按（1000ms / 1秒）进入编辑模式。
        if unsafe { MOUSE_DOWN && !MOUSE_LONG && now > MOUSE_PRESS_US + LONG_PRESS_MS * 1000 } {
            unsafe {
                MOUSE_LONG = true;
                mouse_long_press(CURSOR_X, CURSOR_Y);
            }
        }

        // 1.5 锁屏时钟分钟刷新 + 远程锁定轮询（云服务下发 lock 命令后，
        // cloud 应用写 /data/oobe/locked=1；launcher 每秒检查一次即时上锁）。
        if unsafe { LOCKED && minute != LOCK_MINUTE } {
            unsafe {
                if LOCK_MINUTE != u64::MAX && LOCK_MIN_T0 != u64::MAX {
                    // 分钟切换转场：记录上一时刻，320ms 双时刻错位入场。
                    LOCK_PREV_HHMM = LOCK_SHOWN_HHMM;
                    LOCK_MIN_T0 = now;
                } else {
                    // 首次上屏无旧值，直接落位并解锁转场标记。
                    time_hhmm(&mut LOCK_SHOWN_HHMM);
                    LOCK_MIN_T0 = u64::MAX;
                }
                LOCK_MINUTE = minute;
                NEEDS_REDRAW = true;
            }
        }
        if !unsafe { LOCKED } && now % 1_000_000 < 16_000 {
            let mut buf = [0u8; 4];
            let n = unsafe { read_file(LOCKED_PATH, &mut buf) };
            if n > 0 && buf[0] == b'1' {
                print("[lock] 收到远程锁定请求\n");
                lock_now();
            }
        }

        // 1.6 来电/通话横幅轮询（rild 状态 → 桌面提示，点击打开电话应用）。
        poll_rild_banner();

        // 2. 输入处理：真实输入或固定坐标模拟点击。
        if input_fd >= 0 {
            if handle_input(input_fd) {
                unsafe {
                    NEEDS_REDRAW = true;
                }
            }
        } else if !sim_clicked && now.saturating_sub(start) >= SIM_CLICK_US {
            sim_clicked = true;
            let (sx, sy) = settings_icon_center();
            print("[launcher] 模拟点击（");
            print_dec(sx as u32);
            print(",");
            print_dec(sy as u32);
            print(")\n");
            if let Some(i) = hit_launchable(sx, sy) {
                start_launch(i);
            }
        }

        // 2.4 编辑模式拖拽跟随手指（触控/鼠标按住时实时更新图标位置）。
        if unsafe { DRAG_ACTIVE && (TOUCH.pressed || MOUSE_DOWN) } {
            let (x, y) = unsafe {
                if TOUCH.pressed {
                    (TOUCH.cur_x, TOUCH.cur_y)
                } else {
                    (CURSOR_X, CURSOR_Y)
                }
            };
            unsafe {
                if !DRAG_MOVED {
                    let dx = x - DRAG_X;
                    let dy = y - DRAG_Y;
                    if dx * dx + dy * dy > TAP_MAX_DIST * TAP_MAX_DIST {
                        DRAG_MOVED = true;
                    }
                }
                DRAG_X = x;
                DRAG_Y = y;
                NEEDS_REDRAW = true;
            }
        }

        // 2.44 丢抬起事件看门狗：任一跟手拖拽态激活但按压态持续 2 秒无
        // 任何输入事件 → BTN_TOUCH up 已丢失（注入帧被风暴窗口吞掉/设备
        // 异常）—— 清除按压态，让下方「抬手兜底」收敛全部跟手状态。否则
        // 翻页/控制中心/锁屏/最近任务跟手永久停摆，120Hz 预算重绘不退。
        // 仅在拖拽态激活时触发：正常长按（无拖拽）不受影响。
        if unsafe { TOUCH.pressed } && now.saturating_sub(unsafe { LAST_EV_US }) > 2_000_000 {
            unsafe {
                let drag_stuck = PAGE_DRAG
                    || LOCK_DRAG
                    || REC_DRAG_SLOT != usize::MAX
                    || control_center::shade_drag_active()
                    || DRAG_ACTIVE;
                if drag_stuck {
                    print("[input] 抬起事件丢失（2s 无输入），自动结算跟手状态\n");
                    TOUCH.pressed = false;
                }
            }
        }

        // 2.45 跟手动效（触控/鼠标按住期间实时跟随）：
        //   桌面横向拖动 → 跟手翻页；最近任务卡片上拖 → 清理跟手；
        //   锁屏（滑动解锁）上拖 → 锁屏层跟手位移。
        if unsafe { TOUCH.pressed } {
            // 跟手翻页：越过阈值（36px 且横向占优）进入本轮翻页语义。
            let (dx, dy) = unsafe { (TOUCH.cur_x - TOUCH.press_x, TOUCH.cur_y - TOUCH.press_y) };
            if unsafe { PAGE_DRAG } {
                page_drag_update(dx);
            } else if page_drag_allowed() && dx.abs() > 36 && dx.abs() > dy.abs() * 2 {
                unsafe {
                    PAGE_DRAG = true;
                    cancel_press();
                }
                page_drag_update(dx);
            }
            // 控制中心/通知中心跟手下拉：顶部区域纵向拖动 → 面板 1:1 跟手
            // （ColorOS/鸿蒙 语义；跟手中优先于翻页，翻页互斥见 page_drag_allowed）。
            // 区域与 flick 打开路径一致：左上（x<120）= 通知中心，
            // 右上（x≥W-50）= 控制中心。
            if unsafe { control_center::shade_drag_active() } {
                control_center::shade_drag_update(dy);
            } else if dy > 16
                && dy > dx.abs()
                && unsafe { TOUCH.press_y <= 50 }
                && unsafe { control_center::shade_drag_allowed() }
            {
                let px = unsafe { TOUCH.press_x };
                let w = display_w() as i32;
                if px < 120 || px >= w - 50 {
                    if control_center::shade_drag_start(px < 120) {
                        control_center::shade_drag_update(dy);
                    }
                }
            }
            // 最近任务卡片清理跟手。
            if unsafe {
                RECENTS_OPEN
                    && !RECENTS_CLOSING
                    && REC_DRAG_SLOT == usize::MAX
                    && REC_FLY_APP == usize::MAX
                    && !REC_BACK
            } {
                if let Some(slot) =
                    recents_slot_at(unsafe { TOUCH.press_x }, unsafe { TOUCH.press_y })
                {
                    let (rdx, rdy) =
                        unsafe { (TOUCH.cur_x - TOUCH.press_x, TOUCH.cur_y - TOUCH.press_y) };
                    if rdy < -16 && rdy.abs() > rdx.abs() {
                        unsafe {
                            REC_DRAG_SLOT = slot;
                            REC_DRAG_Y = rdy;
                            NEEDS_REDRAW = true;
                        }
                    }
                }
            } else if unsafe { REC_DRAG_SLOT != usize::MAX } {
                unsafe {
                    REC_DRAG_Y = TOUCH.cur_y - TOUCH.press_y;
                    NEEDS_REDRAW = true;
                }
            }
            // 锁屏（滑动解锁）上滑跟手。
            if unsafe {
                LOCKED && LOCK_PHASE == LockPhase::None && LOCK_SEC_TYPE == 0 && !LOCK_DRAG
            } {
                if dy < -16 && dy.abs() > dx.abs() {
                    unsafe {
                        LOCK_DRAG = true;
                    }
                }
            }
            if unsafe { LOCK_DRAG && LOCK_PHASE == LockPhase::None } {
                unsafe {
                    // 下拖给轻微阻尼（0.15x），上拖跟手。
                    LOCK_LAYER_OFF = if dy > 0 { dy as f32 * 0.15 } else { dy as f32 };
                    NEEDS_REDRAW = true;
                }
            }
        } else {
            // 抬手兜底：导航手势等路径未结算的拖动状态在此收敛。
            if unsafe { PAGE_DRAG } {
                let off = unsafe { PAGE_OFFSET };
                let w = display_w() as f32;
                let dir = if off < -w * 0.25 {
                    1
                } else if off > w * 0.25 {
                    -1
                } else {
                    0
                };
                page_settle(dir, 0.0);
            }
            recents_drag_settle();
            // 控制中心/通知中心跟手下拉抬手结算（位移/速度决策开或回）。
            if control_center::shade_drag_active() {
                control_center::shade_drag_release();
            }
            if unsafe { LOCK_DRAG } {
                let dy = unsafe { TOUCH.cur_y - TOUCH.press_y };
                lock_swipe_settle(dy, 0);
            }
        }

        // 2.5 运动推进：活动动画期间每帧重绘（按压反馈 / 启动转场 / 返回转场
        //     / 文件夹打开关闭 / 控制中心展开收起与按压回弹 / 通知中心 /
        //     编辑模式图标抖动（~30fps 节流）/ 桌面翻页吸附 / 最近任务动效 /
        //     锁屏转场 / Toast 入退场动画窗口 / 编辑条与选择卡入场）。
        if boot_fade_active()
            || motion_advance(now)
            || folder_advance(now)
            || control_center::cc_advance(now)
            || page_advance(now)
            || recents_advance(now)
            || lock_advance(now)
            || wallpaper_fade_active()
            || lock_charging_anim()
            || lock_minute_anim_active(now)
            || banner_anim_active()
            || unsafe { RIPPLE_ACTIVE }
            || toast_anim_active(now)
            || vol_hud_active(now)
            || edit_anim_due(now)
            || edit_overlay_anim_active(now)
        {
            unsafe {
                NEEDS_REDRAW = true;
            }
        }

        // 2.52 状态栏充电动效（B12）：充电闪电呼吸节拍（STATUS_DIRTY 带状
        //     快速重绘）+ 插电电量数字弹跳推进。独立于上方整屏链，避免
        //     TCG 慢宿主下 15fps 整屏重绘。
        status_charging_anim(now);

        // 3. 仅在需要时重绘：整屏（内容/动画变化）或状态栏局部（分钟变化）。
        //    鼠标移动走 overlay 快速路径（move_cursor_fb），不触发整屏重绘。
        if unsafe { NEEDS_REDRAW } {
            // [诊断] 本帧 render / flip 两段耗时（只在启动转场期间累计）
            let tr_t0 = now_us();
            render_frame();
            let tr_t1 = now_us();
            flip();
            let tr_t2 = now_us();
            unsafe {
                // 翻页与转场同样是「整屏重绘 + 整屏上屏」，一并分解
                // （否则翻页帧的 render/flip 恒为 0，看不出瓶颈在哪一段）。
                if MOTION.phase == Phase::Launch
                    || MOTION.phase == Phase::Return
                    || PAGE_ANIM
                    || PAGE_DRAG
                {
                    TR_RENDER_SUM += tr_t1.saturating_sub(tr_t0);
                    TR_FLIP_SUM += tr_t2.saturating_sub(tr_t1);
                    TR_COPY_SUM += FLIP_COPY_US;
                    TR_IOCTL_SUM += FLIP_IOCTL_US;
                }
            }
            // 首帧上屏的计时已移到 flip() 内部（此处只重绘，不一定首次上屏：
            // 桌面首帧在进入主循环前就 flip 过了，挂在这里会把"第一次输入触发的
            // 重绘"当成首帧，读数虚假）。
            // 整屏重绘后，把光标以 overlay 形式画回显存 FB（小脏区 present）。
            draw_cursor_overlay();
            unsafe {
                // 编辑模式抖动帧节流基准（edit_anim_due 据此保持 ~30fps）。
                if EDIT_MODE {
                    EDIT_LAST_FRAME = now;
                }
                NEEDS_REDRAW = false;
            }
            unsafe {
                STATUS_DIRTY = false;
            }
            unsafe {
                CURSOR_DIRTY = false;
            }
        } else if boot_fade_active() {
            // 3.1 开机/解锁渐亮（B8）：BACK_BUF 内容未变，只把新的有效亮度
            //     推给合成器（`sync_brightness` → 整屏重烘焙）再上屏 ——
            //     渐亮期开销 = 一次 canvas→back 整屏拷贝，不重渲染。
            flip();
            draw_cursor_overlay();
        } else if unsafe { STATUS_DIRTY } {
            // 分钟刻度：只重绘顶部 24px 状态栏（脏矩形路径，非整屏）。
            redraw_status_bar_fast();
        } else if unsafe { CURSOR_DIRTY } {
            move_cursor_fb();
        }

        let elapsed = now_us().saturating_sub(frame_start);
        // [诊断] 启动转场逐帧统计：工作/周期/两段耗时，转场结束时汇总一行。
        unsafe {
            // 翻页（PAGE_ANIM/PAGE_DRAG）与启动/返回一样是整屏动画帧，
            // 一并计入；它是亮度 <100 时最容易掉到个位数帧的路径。
            if MOTION.phase == Phase::Launch
                || MOTION.phase == Phase::Return
                || PAGE_ANIM
                || PAGE_DRAG
            {
                if TR_FRAMES == 0 {
                    TR_KIND = if PAGE_ANIM || PAGE_DRAG { 3 } else { app_launch::trans_kind() };
                }
                if TR_FRAMES > 0 {
                    let period = frame_start.saturating_sub(TR_PREV_START);
                    TR_PERIOD_SUM += period;
                    if period > TR_PERIOD_MAX {
                        TR_PERIOD_MAX = period;
                    }
                }
                TR_PREV_START = frame_start;
                TR_FRAMES += 1;
                TR_WORK_SUM += elapsed;
                if elapsed > TR_WORK_MAX {
                    TR_WORK_MAX = elapsed;
                }
            } else if TR_FRAMES > 0 {
                let n = TR_FRAMES as u64;
                print("[perf] 转场帧 kind=");
                print_dec(TR_KIND);
                print(" n=");
                print_dec(TR_FRAMES);
                print(" 工作avg=");
                print_dec((TR_WORK_SUM / n / 1000) as u32);
                print("ms max=");
                print_dec((TR_WORK_MAX / 1000) as u32);
                print("ms | 周期avg=");
                print_dec((TR_PERIOD_SUM / n / 1000) as u32);
                print("ms max=");
                print_dec((TR_PERIOD_MAX / 1000) as u32);
                print("ms | 其中render=");
                print_dec((TR_RENDER_SUM / n / 1000) as u32);
                print("ms flip=");
                print_dec((TR_FLIP_SUM / n / 1000) as u32);
                print("ms（memcpy=");
                print_dec((TR_COPY_SUM / n / 1000) as u32);
                print("ms present=");
                print_dec((TR_IOCTL_SUM / n / 1000) as u32);
                print("ms）\n");
                TR_FRAMES = 0;
                TR_WORK_SUM = 0;
                TR_WORK_MAX = 0;
                TR_PERIOD_SUM = 0;
                TR_PERIOD_MAX = 0;
                TR_RENDER_SUM = 0;
                TR_COPY_SUM = 0;
                TR_IOCTL_SUM = 0;
                TR_FLIP_SUM = 0;
                TR_PREV_START = 0;
            }
        }
        // 4.5 转场停滞压缩：宿主机高负载 / TCG 卡顿下单帧可能耗时数百毫秒，
        //    启动/返回转场会看起来"卡死"。单帧耗时 >250ms 时把转场时钟提前
        //    相应时间，使转场在 1-2 帧内收敛到完成（应用立即出现），
        //    把可感知的卡顿上界压到 ~250ms。
        if elapsed > 250_000 {
            unsafe {
                match MOTION.phase {
                    Phase::Launch | Phase::Return | Phase::Resume => {
                        MOTION.t0 = MOTION.t0.saturating_add(elapsed - 250_000);
                    }
                    _ => {}
                }
            }
        }
        // 跟手/吸附中的翻页也走高刷新率（拖动流畅度优先）；启动/返回/恢复
        // 转场与按压反馈（MOTION 状态机非空闲）同样走高刷（2026-10-18
        // 帧率上限拉满轮：转场此前只吃 16ms 预算 ≈62fps）。
        let high_refresh = unsafe {
            control_center::cc_high_refresh() || PAGE_ANIM || PAGE_DRAG || MOTION.phase != Phase::Idle
        };
        let target = unsafe { FRAME_TARGET_MILLIHZ };
        let rate = if high_refresh { target } else { target.min(60_000) };
        if high_refresh {
            unsafe { ANIMATION_QUALITY.observe(elapsed, 1_000_000_000 / rate as u64); }
        }
        // Input's poller wake interrupts this sleep; FrameClock retains the
        // original deadline across an early wake instead of adding another slot.
        unsafe { FRAME_INPUT = false };
        let wait = frame_clock.wait_us(frame_start, now_us(), rate);
        if wait > 0 { sleep_us(wait); }
    }
}

// ==================== 入口 ====================

kunxrt::entry!();

kunxrt::panic_handler!("launcher");
