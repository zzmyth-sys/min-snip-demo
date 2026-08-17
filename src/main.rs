//! 最小「Win + 鼠标拖动」截屏工具（Windows / Rust，windows crate）
//!
//! 交互模式（默认）：
//!   按住左 Win 键 → 按下鼠标左键拖动 → 全屏冻结画面 + 实时选区框
//!   → 松开生成一个可拖动/缩放的「固定截图框」并显示在屏幕上。
//!   最多同时存在 `fixed_box::MAX_BOXES` 个固定框，满了自动删最早的那个；
//!   不自动保存到本地，可通过导出接口按需导出。
//!   拖动中按 Esc 取消本次框选。
//!
//! 自检 / 工具：
//!   min-snip-demo --full               截全屏保存
//!   min-snip-demo --sel x y w h        截全屏后裁剪指定区域保存
//!   min-snip-demo --gui-sel x y w h    打开框选窗口并自动完成一次框选（验证 GUI 链路）
//!   min-snip-demo --fixed-demo         合成一帧并生成多个固定框（验证固定框接口）
//!   min-snip-demo --export <id> <path> 把固定框 #id 冻结图导出为 PNG（演示外部调用接口）
//!
//! 库接口见 `lib.rs`：其他 Rust 程序可用
//! `use min_snip_demo::fixed_box::{export_png, pixel_data, list, create_box, ...}` 直接调用。

use std::sync::atomic::Ordering;

use min_snip_demo::{capture, fixed_box, gui, hooks};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PeekMessageW, PostMessageW, TranslateMessage, MSG, PM_REMOVE,
    WM_MOUSEMOVE,
};

fn main() {
    let args: Vec<String> = std::env::args().collect();

    match args.get(1).map(String::as_str) {
        Some("--full") => {
            let shot = capture_or_synthetic();
            let (_, _, vw, vh, _) = &shot;
            let p = capture::save_full(&shot).expect("保存失败");
            println!("OK 全屏 {vw}x{vh} -> {}", p.display());
        }
        Some("--sel") => {
            let nums: Vec<i32> = args[2..6]
                .iter()
                .map(|s| s.parse().expect("参数应为整数: x y w h"))
                .collect();
            let shot = capture_or_synthetic();
            let p = capture::crop_and_save(&shot, nums[0], nums[1], nums[2], nums[3])
                .expect("保存失败");
            println!("OK 选区 -> {}", p.display());
        }
        Some("--gui-sel") => {
            let nums: Vec<i32> = args[2..6]
                .iter()
                .map(|s| s.parse().expect("参数应为整数: x y w h"))
                .collect();
            gui_selftest(nums[0], nums[1], nums[2], nums[3]);
        }
        Some("--fixed-demo") => {
            fixed_selftest();
        }
        Some("--export") => {
            let id: u64 = args
                .get(2)
                .map(|s| s.parse().expect("参数应为整数 id"))
                .unwrap_or(0);
            let path = args.get(3).map(String::as_str).unwrap_or("export.png");
            match fixed_box::export_png(id, std::path::Path::new(path)) {
                Some(p) => println!("OK 导出固定框 #{id} -> {}", p.display()),
                None => {
                    eprintln!("导出失败：固定框 #{id} 不存在或写入失败");
                    std::process::exit(1);
                }
            }
        }
        Some(other) => {
            eprintln!("未知参数: {other}");
            print_usage();
            std::process::exit(2);
        }
        _ => interactive(),
    }
}

fn print_usage() {
    println!(
        "用法:
  min-snip-demo                      交互：按住左 Win + 左键拖动框选，松开生成固定截图框（可拖动/缩放/右键关闭，最多 {} 个，不自动保存）
  min-snip-demo --full               自检：截全屏保存
  min-snip-demo --sel x y w h        自检：截全屏后裁剪区域保存
  min-snip-demo --gui-sel x y w h    自检：打开框选窗口并自动完成一次框选
  min-snip-demo --fixed-demo         自检：合成一帧并生成多个固定框（验证固定框接口）
  min-snip-demo --export <id> <path> 把固定框 #id 冻结图导出为 PNG（演示外部调用接口）",
        fixed_box::MAX_BOXES
    );
}

/// 真实截屏；当前会话无屏幕访问权（沙箱/服务/锁屏会话常见）时回退合成测试图，
/// 保证「截屏 → 裁剪 → 框选 → 保存」管线仍可自动验证。
fn capture_or_synthetic() -> capture::Shot {
    match capture::capture_virtual_screen() {
        Some(s) => s,
        None => {
            eprintln!(
                "警告: 当前会话无屏幕访问权限（BitBlt 被拒绝，常见于沙箱/服务/锁屏会话），\
                 改用合成测试图验证管线；真实截屏请在桌面会话运行"
            );
            capture::synthetic_shot(1600, 900)
        }
    }
}

/// 交互模式：安装全局钩子 → 创建隐藏全屏窗口 → 消息循环（钩子回调也由它驱动）。
fn interactive() {
    println!(
        "按住 左Win + 鼠标左键拖动 框选，松开生成固定截图框（四角等比例缩放、框内移动、滚轮缩放、右键关闭，最多 {} 个，满了自动删最早）；\n\
         不自动保存到本地；拖动中按 Esc 取消本次；空闲按 Esc 退出；Ctrl+C 也可退出。",
        fixed_box::MAX_BOXES
    );
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );

        let hwnd = gui::create_window().expect("创建框选窗口失败");
        hooks::WINDOW_HWND.store(hwnd.0 as isize, Ordering::SeqCst);

        let (kbd, mouse) = hooks::install().expect("安装全局钩子失败");
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 != 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        hooks::uninstall(kbd, mouse);
    }
}

/// GUI 自检：创建窗口并投递一次「开始/完成」消息，模拟完整一次框选。
/// 参数为相对虚拟桌面原点的矩形（物理像素）。松手后会生成一个固定框。
fn gui_selftest(x: i32, y: i32, w: i32, h: i32) {
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );

        // 先探测虚拟桌面原点，让自检坐标按“相对虚拟桌面”语义工作
        let origin = capture::capture_virtual_screen()
            .map(|s| (s.0, s.1))
            .unwrap_or((0, 0));
        println!(
            "GUI 自检：自动框选 ({x},{y}) {w}x{h}（虚拟桌面原点 {}）",
            format!("{:?}", origin)
        );

        let hwnd = gui::create_window().expect("创建框选窗口失败");
        hooks::WINDOW_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
        hooks::START_X.store(origin.0 + x, Ordering::SeqCst);
        hooks::START_Y.store(origin.1 + y, Ordering::SeqCst);
        // 起点即当前点：窗口显示后选区从 1px 开始，下面模拟 WM_MOUSEMOVE 逐步拖到终点
        let _ = PostMessageW(hwnd, hooks::MSG_START, WPARAM(0), LPARAM(0));

        // 等待后台截屏就绪（MSG_READY → ready_drag 填充画面），最多 3 秒
        let mut waited = 0;
        while !gui::is_ready() && waited < 300 {
            pump_messages();
            std::thread::sleep(std::time::Duration::from_millis(10));
            waited += 1;
        }

        // 分 8 步投递 WM_MOUSEMOVE（客户区坐标），模拟拖动
        let l0 = LPARAM((((y & 0xffff) as i64) << 16 | (x & 0xffff) as i64) as isize);
        let _ = PostMessageW(hwnd, WM_MOUSEMOVE, WPARAM(0), l0);
        for step in 1..=8 {
            let px = x + w * step / 8;
            let py = y + h * step / 8;
            let lparam = LPARAM((((py & 0xffff) as i64) << 16 | (px & 0xffff) as i64) as isize);
            let _ = PostMessageW(hwnd, WM_MOUSEMOVE, WPARAM(0), lparam);
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        println!("模拟拖动完成，生成固定框…");
        let _ = PostMessageW(hwnd, hooks::MSG_FINISH, WPARAM(0), LPARAM(0));

        // 让固定框窗口完成显示/绘制，再清理退出
        for _ in 0..30 {
            pump_messages();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        fixed_box::clear();
    }
}

/// 泵一次消息队列（自检用）。
fn pump_messages() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// 固定框接口自检：合成一帧并生成 5 个固定框，验证上限/导出/像素接口。
fn fixed_selftest() {
    let shot = capture::synthetic_shot(1600, 900);
    for i in 0..5 {
        fixed_box::create_box(
            &shot,
            (100 + i * 250, 100 + i * 60, 400 + i * 250, 200 + i * 60),
        );
    }
    let ids: Vec<u64> = fixed_box::list().iter().map(|i| i.id).collect();
    println!("当前框 id: {:?}", ids);
    println!("当前数量: {} (上限 {})", fixed_box::count(), fixed_box::MAX_BOXES);

    // 演示导出接口：导出第一个现存框
    if let Some(&first) = ids.first() {
        let out = std::path::Path::new("screenshots").join("fixed-export-demo.png");
        if let Some(p) = fixed_box::export_png(first, &out) {
            println!("导出演示: 固定框 #{first} -> {}", p.display());
        }
    }
    println!("固定框信息:");
    for info in fixed_box::list() {
        println!(
            "  #{} 位置({},{}) 窗口{}x{} 原图{}x{}",
            info.id, info.x, info.y, info.w, info.h, info.img_w, info.img_h
        );
    }

    // 演示 pixel_data 接口
    if let Some(&id) = ids.first() {
        if let Some((w, h, _rgba)) = fixed_box::pixel_data(id) {
            println!("pixel_data 演示: 固定框 #{id} 原图 {w}x{h} 像素可用");
        }
    }

    fixed_box::clear();
    println!("已清理，剩余数量: {}", fixed_box::count());
}
