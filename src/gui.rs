//! Win32 全屏框选窗口（windows crate）：
//! 底图在显示前一次性缓存成两张 DDB——原图 + 预暗化底图（选区外 43% 暗）。
//! 拖动时只重绘「旧选区 ∪ 新选区」整个矩形：暗化底图 BitBlt 恢复 → 选区区域
//! BitBlt 原图 → 画边框。全程无 AlphaBlend、无整屏重绘，拖拽不卡。

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::Mutex;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateBitmap, CreateCompatibleBitmap, CreateCompatibleDC, CreatePen, DeleteDC, DeleteObject,
    EndPaint, GetDC, GetStockObject, HGDIOBJ, InvalidateRect, Rectangle, ReleaseDC, SelectObject,
    HBRUSH, HDC, HBITMAP, NULL_BRUSH, PAINTSTRUCT, PS_SOLID, SRCCOPY,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetCursorPos, GetSystemMetrics, IDC_CROSS, LoadCursorW,
    PostMessageW, PostQuitMessage, RegisterClassW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_HIDE, SW_SHOWNOACTIVATE, ShowWindow, WNDCLASSW,
    WNDCLASS_STYLES, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WM_DESTROY,
    WM_ERASEBKGND, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT,
};

use crate::capture::{self, Shot};
use crate::fixed_box;
use crate::hooks;

// ---- 框选窗口全局状态（窗口过程访问） ----
struct Globals {
    shot: Shot, // (vx, vy, vw, vh, rgba)
    dc_orig: HDC, // 原图 DDB 所在内存 DC
    dc_dark: HDC, // 预暗化底图 DDB 所在内存 DC（选区外效果）
    hbm_orig: HBITMAP,
    hbm_dark: HBITMAP,
    old_orig: HGDIOBJ,
    old_dark: HGDIOBJ,
    dragging: bool,
    start: (i32, i32), // 客户区坐标（= 相对虚拟桌面原点的物理像素）
    cur: (i32, i32),
}

static G: Mutex<Option<Globals>> = Mutex::new(None);

// GDI 句柄不是 Send，但这里所有句柄只在窗口消息循环线程内使用，Mutex 只提供互斥。
// 按 Windows 惯例（句柄属创建线程）这是安全的。
unsafe impl Send for Globals {}

/// 后台线程准备好的纯数据（不含 GDI 句柄，可安全跨线程传递）。
struct Prepared {
    shot: Shot,
    bgra: Vec<u8>,
    bgra_dark: Vec<u8>,
}

/// 后台截屏+转换的成果，窗口线程在 MSG_READY 时取走。
static PREPARED: Mutex<Option<Prepared>> = Mutex::new(None);
/// 起点（相对虚拟桌面原点），MSG_START 时记录，MSG_READY 时使用。
static PREP_START: Mutex<Option<(i32, i32)>> = Mutex::new(None);
/// 是否仍处于本次拖动（未被取消/完成）：后台线程若在取消后才就绪，应丢弃结果。
static PREP_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 后台截屏数据是否已就绪（自检/外部用）。
pub fn is_ready() -> bool {
    G.lock().unwrap().is_some()
}

/// 创建隐藏的全屏框选窗口（覆盖整个虚拟桌面，置顶、不抢焦点）。
pub fn create_window() -> Result<HWND, String> {
    unsafe {
        let inst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)
            .map_err(|e| e.to_string())?;
        let class = PCWSTR::from_raw(w!("MinSnipDemoWnd").as_ptr());

        let wc = WNDCLASSW {
            style: WNDCLASS_STYLES(0),
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: inst.into(),
            hIcon: windows::Win32::UI::WindowsAndMessaging::HICON::default(),
            hCursor: LoadCursorW(None, IDC_CROSS).unwrap_or_default(),
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: class,
        };
        RegisterClassW(&wc);

        let (vx, vy, vw, vh) = virtual_screen();
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class,
            PCWSTR::from_raw(w!("MinSnipDemo").as_ptr()),
            WS_POPUP,
            vx,
            vy,
            vw,
            vh,
            None,
            None,
            inst,
            None,
        )
        .map_err(|e| e.to_string())?;
        Ok(hwnd)
    }
}

fn virtual_screen() -> (i32, i32, i32, i32) {
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

// ---- 窗口过程 ----
unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1), // 底图由 WM_PAINT 全量绘制，跳过系统擦背景防闪烁
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        // 拖动移动：重绘「旧选区 ∪ 新选区」整个矩形（保证完整框+遮罩正确）
        WM_MOUSEMOVE => {
            if G.lock().unwrap().as_ref().map(|g| g.dragging).unwrap_or(false) {
                let p = lparam_pos(lp);
                let mut guard = G.lock().unwrap();
                if let Some(g) = guard.as_mut() {
                    let old = g.cur;
                    g.cur = p;
                    let dirty = selection_dirty_rect(g.start, old, p);
                    let _ = InvalidateRect(hwnd, Some(&dirty), true);
                }
            }
            LRESULT(0)
        }
        // 松开左键：保存并回到待命（连续截图）
        WM_LBUTTONUP => {
            if G.lock().unwrap().as_ref().map(|g| g.dragging).unwrap_or(false) {
                let _ = ReleaseCapture();
                finish_and_save(hwnd);
            }
            LRESULT(0)
        }
        hooks::MSG_START => {
            start_drag(hwnd);
            LRESULT(0)
        }
        hooks::MSG_READY => {
            ready_drag(hwnd);
            LRESULT(0)
        }
        hooks::MSG_FINISH => {
            // 自检模式用：模拟一次完整框选
            finish_and_save(hwnd);
            LRESULT(0)
        }
        hooks::MSG_CANCEL => {
            cancel(hwnd);
            LRESULT(0)
        }
        hooks::MSG_EXIT => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// 钩子收到「Win+左键按下」：立即亮窗并捕获鼠标，把耗时的截屏+像素转换放到
/// 后台线程，避免开始拖动瞬间卡顿。后台完成后 PostMessage(MSG_READY)，
/// 由 ready_drag 在窗口线程创建 DDB 并绘制。
fn start_drag(hwnd: HWND) {
    PREP_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
    let (vx, vy, _, _) = virtual_screen();
    let start = (
        hooks::START_X.load(std::sync::atomic::Ordering::SeqCst) - vx,
        hooks::START_Y.load(std::sync::atomic::Ordering::SeqCst) - vy,
    );
    *PREP_START.lock().unwrap() = Some(start);

    unsafe {
        // 先亮窗、捕获鼠标，让用户立刻能拖动（画面由 MSG_READY 填充）
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetCapture(hwnd);
        let _ = InvalidateRect(hwnd, None, true); // 首帧先暗色/空白
    }

    // 后台线程：截屏 + 转换（CPU 密集，勿阻塞 UI 线程）
    // HWND 非 Send，转成 isize 传给闭包，线程内还原。
    let hwnd_post = hwnd.0 as isize;
    std::thread::spawn(move || {
        let shot = match capture::capture_virtual_screen() {
            Some(s) => s,
            None => {
                eprintln!("截屏失败（当前会话可能无屏幕访问权限），改用合成测试图");
                capture::synthetic_shot(1600, 900)
            }
        };
        let (_, _, vw, vh, rgba) = &shot;
        let mut bgra = vec![0u8; (vw * vh * 4) as usize];
        let mut bgra_dark = vec![0u8; (vw * vh * 4) as usize];
        for (i, px) in rgba.chunks_exact(4).enumerate() {
            let d = i * 4;
            bgra[d] = px[2];
            bgra[d + 1] = px[1];
            bgra[d + 2] = px[0];
            bgra[d + 3] = 255;
            bgra_dark[d] = (px[2] as u32 * 57 / 100) as u8;
            bgra_dark[d + 1] = (px[1] as u32 * 57 / 100) as u8;
            bgra_dark[d + 2] = (px[0] as u32 * 57 / 100) as u8;
            bgra_dark[d + 3] = 255;
        }
        *PREPARED.lock().unwrap() = Some(Prepared {
            shot,
            bgra,
            bgra_dark,
        });
        unsafe {
            let _ = PostMessageW(HWND(hwnd_post as *mut c_void), hooks::MSG_READY, WPARAM(0), LPARAM(0));
        }
    });
}

/// 后台截屏完成：在窗口线程创建两张 DDB（原图 + 暗化底图），写入全局状态并重绘。
fn ready_drag(hwnd: HWND) {
    // 若本次拖动已被取消/完成，丢弃迟到的截屏结果
    if !PREP_ACTIVE.load(std::sync::atomic::Ordering::SeqCst) {
        *PREPARED.lock().unwrap() = None;
        return;
    }
    let prepared = PREPARED.lock().unwrap().take();
    let Some(Prepared {
        shot,
        bgra,
        bgra_dark,
    }) = prepared
    else {
        return;
    };
    let (vx, vy, vw, vh, _) = &shot;
    unsafe {
        let screen = GetDC(None);
        let dc_orig = CreateCompatibleDC(screen);
        let dc_dark = CreateCompatibleDC(screen);
        let hbm_orig = CreateBitmap(*vw, *vh, 1, 32, Some(bgra.as_ptr() as *const c_void));
        let hbm_dark = CreateBitmap(
            *vw,
            *vh,
            1,
            32,
            Some(bgra_dark.as_ptr() as *const c_void),
        );
        let old_orig = SelectObject(dc_orig, hbm_orig);
        let old_dark = SelectObject(dc_dark, hbm_dark);
        let _ = ReleaseDC(None, screen);
        if dc_orig.0.is_null()
            || dc_dark.0.is_null()
            || hbm_orig.0.is_null()
            || hbm_dark.0.is_null()
        {
            eprintln!("创建底图缓存失败");
            if !dc_orig.0.is_null() {
                let _ = DeleteDC(dc_orig);
            }
            if !dc_dark.0.is_null() {
                let _ = DeleteDC(dc_dark);
            }
            return;
        }

        let start = PREP_START.lock().unwrap().take().unwrap_or((0, 0));
        let cur = cursor_pos()
            .map(|(x, y)| (x - *vx, y - *vy))
            .unwrap_or(start);
        *G.lock().unwrap() = Some(Globals {
            shot,
            dc_orig,
            dc_dark,
            hbm_orig,
            hbm_dark,
            old_orig,
            old_dark,
            dragging: true,
            start,
            cur,
        });
        let _ = InvalidateRect(hwnd, None, true); // 全屏刷新，异步 WM_PAINT
    }
}

/// 松开左键：归一化选区，交给固定框模块生成一个可拖动/缩放的悬浮框，
/// 然后隐藏框选窗口回到待命（不自动保存到本地）。
fn finish_and_save(hwnd: HWND) {
    let (x0, y0, x1, y1, shot) = {
        let mut guard = G.lock().unwrap();
        // 后台截屏尚未就绪（READY 未到）就松手：本次放弃
        let Some(g) = guard.as_mut() else {
            cleanup_and_hide(hwnd);
            return;
        };
        g.dragging = false;
        (
            g.start.0.min(g.cur.0),
            g.start.1.min(g.cur.1),
            g.start.0.max(g.cur.0) + 1,
            g.start.1.max(g.cur.1) + 1,
            g.shot.clone(),
        )
    };
    let w = x1 - x0;
    let h = y1 - y0;
    if w > 0 && h > 0 {
        fixed_box::create_box(&shot, (x0, y0, x1, y1));
    } else {
        eprintln!("选区为空，未生成固定框");
    }
    cleanup_and_hide(hwnd);
}

/// Esc 取消：隐藏窗口并清空状态，回到待命。
fn cancel(hwnd: HWND) {
    cleanup_and_hide(hwnd);
}

/// 清理 GDI 缓存、复位状态机、隐藏窗口（连续截图待命）。
fn cleanup_and_hide(hwnd: HWND) {
    {
        let mut guard = G.lock().unwrap();
        if let Some(g) = guard.as_mut() {
            unsafe {
                let _ = SelectObject(g.dc_orig, g.old_orig);
                let _ = SelectObject(g.dc_dark, g.old_dark);
                let _ = DeleteObject(g.hbm_orig);
                let _ = DeleteObject(g.hbm_dark);
                let _ = DeleteDC(g.dc_orig);
                let _ = DeleteDC(g.dc_dark);
            }
        }
        *guard = None;
    }
    // 清理后台准备数据与起点，避免残留
    PREP_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
    *PREPARED.lock().unwrap() = None;
    *PREP_START.lock().unwrap() = None;
    hooks::on_drag_ended();
    unsafe {
        let _ = ReleaseCapture();
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

fn cursor_pos() -> Option<(i32, i32)> {
    unsafe {
        let mut pt = POINT::default();
        GetCursorPos(&mut pt).ok()?;
        Some((pt.x, pt.y))
    }
}

fn lparam_pos(lp: LPARAM) -> (i32, i32) {
    let l = lp.0 as u32;
    let x = (l & 0xffff) as u16 as i16 as i32;
    let y = ((l >> 16) & 0xffff) as u16 as i16 as i32;
    (x, y)
}

/// 旧选区矩形 ∪ 新选区矩形 的外接脏区（含边框 2px 余量）。
fn selection_dirty_rect(start: (i32, i32), old: (i32, i32), new: (i32, i32)) -> RECT {
    let ox0 = start.0.min(old.0);
    let oy0 = start.1.min(old.1);
    let ox1 = start.0.max(old.0) + 1;
    let oy1 = start.1.max(old.1) + 1;
    let nx0 = start.0.min(new.0);
    let ny0 = start.1.min(new.1);
    let nx1 = start.0.max(new.0) + 1;
    let ny1 = start.1.max(new.1) + 1;
    RECT {
        left: ox0.min(nx0) - 2,
        top: oy0.min(ny0) - 2,
        right: ox1.max(nx1) + 2,
        bottom: oy1.max(ny1) + 2,
    }
}

fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
    let g = G.lock().unwrap();
    if let Some(g) = g.as_ref() {
        draw_region(hdc, g, ps.rcPaint);
    }
    unsafe {
        let _ = EndPaint(hwnd, &ps);
    }
}

/// 双缓冲绘制脏区：先在内存 DC 画完一整帧（暗化底图 → 恢复选区 → 边框），
/// 再一次 BitBlt 到屏幕，避免多步绘制的中间态露在屏幕上造成闪烁。
fn draw_region(hdc: HDC, g: &Globals, dirty: RECT) {
    unsafe {
        let w = dirty.right - dirty.left;
        let h = dirty.bottom - dirty.top;
        if w <= 0 || h <= 0 {
            return;
        }
        let ox = dirty.left;
        let oy = dirty.top;

        let mem = CreateCompatibleDC(hdc);
        let bmp = CreateCompatibleBitmap(hdc, w, h);
        let old = SelectObject(mem, bmp);

        // 1) 选区外：预暗化底图（源取全屏坐标，目标相对脏区原点）
        let _ = BitBlt(mem, 0, 0, w, h, g.dc_dark, ox, oy, SRCCOPY);

        if g.dragging {
            let (sx0, sy0, sx1, sy1) = normalized_sel(g);
            // 2) 选区内：恢复原图（脏区 ∩ 选区，目标转相对坐标）
            if let Some((rx, ry, rw, rh)) = intersect(dirty, sx0, sy0, sx1 - sx0, sy1 - sy0) {
                let _ = BitBlt(mem, rx - ox, ry - oy, rw, rh, g.dc_orig, rx, ry, SRCCOPY);
            }
            // 3) 选区边框（相对坐标）
            let pen = CreatePen(PS_SOLID, 2, COLORREF(0u32 | (120 << 8) | (215 << 16)));
            let old_pen = SelectObject(mem, pen);
            let old_brush = SelectObject(mem, GetStockObject(NULL_BRUSH));
            let _ = Rectangle(mem, sx0 - ox, sy0 - oy, sx1 - ox, sy1 - oy);
            SelectObject(mem, old_brush);
            SelectObject(mem, old_pen);
            let _ = DeleteObject(pen);
        }

        // 4) 完整一帧一次性呈现到屏幕
        let _ = BitBlt(hdc, ox, oy, w, h, mem, 0, 0, SRCCOPY);

        SelectObject(mem, old);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(mem);
    }
}

fn intersect(d: RECT, x: i32, y: i32, w: i32, h: i32) -> Option<(i32, i32, i32, i32)> {
    let x0 = d.left.max(x);
    let y0 = d.top.max(y);
    let x1 = d.right.min(x + w);
    let y1 = d.bottom.min(y + h);
    if x1 > x0 && y1 > y0 {
        Some((x0, y0, x1 - x0, y1 - y0))
    } else {
        None
    }
}

fn normalized_sel(g: &Globals) -> (i32, i32, i32, i32) {
    let x0 = g.start.0.min(g.cur.0);
    let y0 = g.start.1.min(g.cur.1);
    let x1 = g.start.0.max(g.cur.0) + 1;
    let y1 = g.start.1.max(g.cur.1) + 1;
    (x0, y0, x1, y1)
}




