//! 固定截图框：把一次框选的内容固定成一个可拖动/缩放的置顶悬浮框。
//!
//! 特性：
//! - 每个框是一个独立的 `WS_POPUP | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE` 窗口，
//!   显示框选瞬间冻结的画面（窗口缩放时用 StretchBlt 重采样，不改变原图）。
//! - 拖动四角 / 边缘缩放（8 方向），框内按住拖动整体移动。
//! - 最多同时存在 `MAX_BOXES` 个固定框，超出后自动删除最早创建的那个。
//! - 不自动保存到本地；但提供导出接口供其他程序取回冻结的图片。
//!
//! # 公共接口（供其他程序直接调用）
//! - [`count`] / [`list`] / [`MAX_BOXES`]：查询当前固定框。
//! - [`create_box`]：由框选层调用，生成一个固定框。
//! - [`remove`] / [`clear`]：删除固定框。
//! - [`export_png`]：把指定框的冻结图导出为 PNG 文件。
//! - [`pixel_data`]：返回指定框冻结图的 RGBA 像素，供外部程序直接处理。
//!
//! 所有接口均通过稳定的自增 `BoxId`（`u64`）引用，不依赖 HWND 指针。

#![allow(non_snake_case)]
// 大部分公共接口为外部程序预留，当前二进制内未必全部直接调用，故统一关闭 dead_code 警告。
#![allow(dead_code)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateCompatibleDC, DeleteDC, DeleteObject, EndPaint, GetDC, GetDIBits,
    InvalidateRect, ReleaseDC, SelectObject, StretchBlt, BITMAPINFO, BITMAPINFOHEADER,
    DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, PAINTSTRUCT, RGBQUAD, SRCCOPY,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetCursorPos, GetWindowLongPtrW,
    GetWindowRect, LoadCursorW, MoveWindow, RegisterClassW, SetCursor,
    SetWindowLongPtrW, ShowWindow, SW_SHOWNOACTIVATE, WNDCLASSW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCHITTEST, WM_PAINT, WM_RBUTTONUP, WM_SETCURSOR,
    GWLP_USERDATA, HTCLIENT, IDC_ARROW, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE,
    WM_DESTROY, CS_HREDRAW, CS_VREDRAW,
};

use crate::capture::Shot;

/// 固定框数量上限，超出自动删最早的一个。
pub const MAX_BOXES: usize = 4;

/// 稳定、自增的固定框 ID（供外部程序引用）。
pub type BoxId = u64;

// 命中边缘的像素宽度（越小移动/内容区越大，四角越易命中）
const EDGE: i32 = 6;

/// 缩放方向（与 WM_NCHITTEST 返回值语义一致，用于统一光标与拖动）
#[derive(Clone, Copy, PartialEq)]
enum Edge {
    Move,
    N,
    S,
    E,
    W,
    NE,
    NW,
    SE,
    SW,
}

/// 固定框对外暴露的信息。
#[derive(Clone, Copy, Debug)]
pub struct BoxInfo {
    /// 稳定 ID
    pub id: BoxId,
    /// 窗口相对虚拟桌面原点的位置与尺寸（物理像素）
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    /// 冻结图原始分辨率
    pub img_w: i32,
    pub img_h: i32,
}

/// 每个固定框的状态（冻结图 + 窗口几何）。
struct BoxState {
    id: BoxId,
    hwnd: HWND,
    /// 冻结的选区原图（BGRA DDB，保持框选时的原始分辨率），用于缩放重采样/导出。
    hbm: HBITMAP,
    dc: HDC,
    old: HGDIOBJ,
    /// 冻结图原始宽高
    img_w: i32,
    img_h: i32,
    /// 上次拖动的边缘方向
    edge: Edge,
    /// 拖动起始时的窗口 RECT 与光标位置（用于移动/缩放计算）
    down_rect: RECT,
    down_pt: POINT,
}

/// 框状态含 GDI 句柄（裸指针），并非 Send。所有操作都只在窗口消息循环线程内发生，
/// Mutex 仅提供互斥，因此这里是安全的。
unsafe impl Send for BoxState {}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static CLASS_REGISTERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn boxes() -> &'static Mutex<HashMap<BoxId, BoxState>> {
    use std::sync::OnceLock;
    static MAP: OnceLock<Mutex<HashMap<BoxId, BoxState>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

// 兼容旧的 BOXES 静态：直接用 boxes() 替代。为避免重复定义，这里移除原 BOXES。

/// 注册固定框窗口类（幂等）。
fn ensure_class() {
    if CLASS_REGISTERED.swap(true, Ordering::SeqCst) {
        return;
    }
    unsafe {
        let inst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).unwrap();
        let class = PCWSTR::from_raw(w!("MinSnipFixedBoxWnd").as_ptr());
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: inst.into(),
            hIcon: windows::Win32::UI::WindowsAndMessaging::HICON::default(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: class,
        };
        let _ = RegisterClassW(&wc);
    }
}

/// 当前固定框数量。
pub fn count() -> usize {
    boxes().lock().unwrap().len()
}

/// 列出所有固定框的信息。
pub fn list() -> Vec<BoxInfo> {
    boxes()
        .lock()
        .unwrap()
        .values()
        .map(|st| {
            let r = get_rect(st.hwnd);
            BoxInfo {
                id: st.id,
                x: r.left,
                y: r.top,
                w: r.right - r.left,
                h: r.bottom - r.top,
                img_w: st.img_w,
                img_h: st.img_h,
            }
        })
        .collect()
}

/// 生成一个新的固定框。`region` 为相对虚拟桌面原点的选区（物理像素），
/// `shot` 为该次框选时截取的全屏 RGBA。返回新框的 ID。
/// 若已有框数量达到上限，先自动删除最早创建的一个。
pub fn create_box(shot: &Shot, region: (i32, i32, i32, i32)) -> BoxId {
    ensure_class();
    let (vx, vy, vw, vh, rgba) = shot;
    let (x0, y0, x1, y1) = region;
    let w = x1 - x0;
    let h = y1 - y0;
    if w <= 0 || h <= 0 {
        return 0;
    }

    // 从全屏 RGBA 中抽出选区子图（BGRA 供 DDB 使用）。
    // region 的 x0,y0 是相对虚拟桌面原点的坐标；缓冲 rgba 的 [0,0] 恰好对应虚拟桌面原点，
    // 因此缓冲索引 = region 坐标（无需再减 vx/vy，否则在副屏原点为负时会产生偏移）。
    let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
    for yy in 0..h {
        let src_row = ((y0 + yy).max(0) as usize).min(*vh as usize - 1);
        let dst_off = (yy as usize) * (w as usize) * 4;
        for xx in 0..w {
            let sx = (x0 + xx).max(0) as usize;
            let sx = sx.min(*vw as usize - 1);
            let so = (src_row * (*vw as usize) + sx) * 4;
            let d = dst_off + (xx as usize) * 4;
            bgra[d] = rgba[so + 2];
            bgra[d + 1] = rgba[so + 1];
            bgra[d + 2] = rgba[so];
            bgra[d + 3] = 255;
        }
    }

    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);

    unsafe {
        let screen = GetDC(None);
        let dc = CreateCompatibleDC(screen);
        let hbm = windows::Win32::Graphics::Gdi::CreateBitmap(
            w,
            h,
            1,
            32,
            Some(bgra.as_ptr() as *const c_void),
        );
        let old = SelectObject(dc, hbm);
        let _ = ReleaseDC(None, screen);
        if dc.0.is_null() || hbm.0.is_null() {
            if !dc.0.is_null() {
                let _ = DeleteDC(dc);
            }
            if !hbm.0.is_null() {
                let _ = DeleteObject(hbm);
            }
            return 0;
        }

        let inst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).unwrap();
        let class = PCWSTR::from_raw(w!("MinSnipFixedBoxWnd").as_ptr());

        // 超出上限：删除最早创建的框（在锁外销毁，避免 WM_DESTROY 重入死锁）
        if boxes().lock().unwrap().len() >= MAX_BOXES {
            let oldest = *boxes().lock().unwrap().keys().next().unwrap();
            destroy_box_by_id(oldest);
        }

        let hwnd = match CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class,
            PCWSTR::from_raw(w!("FixedBox").as_ptr()),
            WS_POPUP,
            *vx + x0,
            *vy + y0,
            w,
            h,
            None,
            None,
            inst,
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("创建固定框失败: {e}");
                let _ = SelectObject(dc, old);
                let _ = DeleteObject(hbm);
                let _ = DeleteDC(dc);
                return 0;
            }
        };

        // 把 id 存进窗口，供窗口过程反查
        let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, id as isize);

        let n = {
            let mut map = boxes().lock().unwrap();
            map.insert(
                id,
                BoxState {
                    id,
                    hwnd,
                    hbm,
                    dc,
                    old,
                    img_w: w,
                    img_h: h,
                    edge: Edge::Move,
                    down_rect: RECT::default(),
                    down_pt: POINT::default(),
                },
            );
            map.len()
        };
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        println!(
            "固定框 #{} ({}/{}) @({}, {}) {}x{}",
            id, n, MAX_BOXES, *vx + x0, *vy + y0, w, h
        );
    }
    id
}

/// 删除一个固定框（释放窗口与 GDI 资源）。
pub fn remove(id: BoxId) -> bool {
    destroy_box_by_id(id)
}

/// 清空所有固定框。
pub fn clear() {
    let ids: Vec<BoxId> = boxes().lock().unwrap().keys().copied().collect();
    for id in ids {
        destroy_box_by_id(id);
    }
}

/// 销毁指定 id 的固定框。锁内只移除条目，GDI 释放与窗口销毁在锁外进行，
/// 避免 DestroyWindow 触发的 WM_DESTROY 回调重入同一把锁造成死锁。
fn destroy_box_by_id(id: BoxId) -> bool {
    let st = {
        let mut map = boxes().lock().unwrap();
        map.remove(&id)
    };
    match st {
        Some(st) => {
            unsafe {
                let _ = SelectObject(st.dc, st.old);
                let _ = DeleteObject(st.hbm);
                let _ = DeleteDC(st.dc);
                let _ = DestroyWindow(st.hwnd);
            }
            true
        }
        None => false,
    }
}

/// 返回指定框冻结图的 RGBA 像素（原始分辨率），供其他程序直接处理。
/// 返回 (宽, 高, RGBA)。
pub fn pixel_data(id: BoxId) -> Option<(i32, i32, Vec<u8>)> {
    let map = boxes().lock().unwrap();
    let st = map.get(&id)?;
    let w = st.img_w;
    let h = st.img_h;
    let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
    let ok = unsafe {
        let mut bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: core::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [RGBQUAD::default()],
        };
        let n = GetDIBits(
            st.dc,
            st.hbm,
            0,
            h as u32,
            Some(buf.as_mut_ptr() as *mut c_void),
            &mut bi,
            DIB_RGB_COLORS,
        );
        n != 0
    };
    if !ok {
        return None;
    }
    // BGRX -> RGBA
    for px in buf.chunks_exact_mut(4) {
        px.swap(0, 2);
        px[3] = 255;
    }
    Some((w, h, buf))
}

/// 把指定框的冻结图导出为 PNG 文件。返回文件路径。
pub fn export_png(id: BoxId, path: &std::path::Path) -> Option<std::path::PathBuf> {
    let (w, h, rgba) = pixel_data(id)?;
    let img = image::RgbaImage::from_raw(w as u32, h as u32, rgba)?;
    img.save(path).ok()?;
    Some(path.to_path_buf())
}

// ---- 窗口过程 ----

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_NCHITTEST => {
            // 一律返回 HTCLIENT，让所有鼠标消息都进入客户区，由我们自己的
            // WM_LBUTTONDOWN/WM_MOUSEMOVE/WM_RBUTTONUP 统一处理移动/缩放/右键。
            // 若返回 HTCAPTION/HTLEFT 等非客户区代码，系统会接管这些区域，
            // 导致我们的消息收不到（移动、右键失效）。
            LRESULT(HTCLIENT as isize)
        }
        WM_SETCURSOR => {
            // 框内保持箭头；仅四角显示斜向缩放光标
            let (w, h) = client_size(hwnd);
            let rc = get_rect(hwnd);
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let cx = pt.x - rc.left;
            let cy = pt.y - rc.top;
            match hit_test((cx, cy), w, h) {
                Edge::Move => set_cursor(IDC_ARROW),
                Edge::N | Edge::S => set_cursor(IDC_SIZENS),
                Edge::E | Edge::W => set_cursor(IDC_SIZEWE),
                Edge::NE | Edge::SW => set_cursor(IDC_SIZENESW),
                Edge::NW | Edge::SE => set_cursor(IDC_SIZENWSE),
            }
        }
        WM_LBUTTONDOWN => {
            begin_drag(hwnd);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            drag_move(hwnd);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            end_drag();
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            // 滚轮缩放：以鼠标所在位置为锚点缩放固定框（内容跟随）
            let delta = ((wp.0 >> 16) as i16) as i32;
            if delta != 0 {
                wheel_zoom(hwnd, delta);
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            // 右键点击：关闭并销毁该固定框
            let id = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u64 };
            if id != 0 {
                println!("右键关闭固定框 #{id}");
                destroy_box_by_id(id);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // 窗口被销毁时从映射中移除。用 try_lock 避免在 destroy_box_by_id 的
            // DestroyWindow 调用栈内重入同一把锁导致死锁；拿不到锁说明资源已由
            // destroy_box_by_id 释放，这里只需确保映射条目被清掉。
            let id = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u64 };
            if id != 0 {
                if let Ok(mut map) = boxes().try_lock() {
                    if let Some(st) = map.remove(&id) {
                        let _ = SelectObject(st.dc, st.old);
                        let _ = DeleteObject(st.hbm);
                        let _ = DeleteDC(st.dc);
                    }
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn hit_test(pt: (i32, i32), w: i32, h: i32) -> Edge {
    let (x, y) = pt;
    let left = x < EDGE;
    let right = x >= w - EDGE;
    let top = y < EDGE;
    let bottom = y >= h - EDGE;
    // 只保留四角等比例缩放；边缘与其他区域一律视为移动
    if top && left {
        Edge::NW
    } else if top && right {
        Edge::NE
    } else if bottom && left {
        Edge::SW
    } else if bottom && right {
        Edge::SE
    } else {
        Edge::Move
    }
}

fn set_cursor(id: PCWSTR) -> LRESULT {
    unsafe {
        if let Ok(cursor) = LoadCursorW(None, id) {
            let _ = SetCursor(cursor);
        }
    }
    LRESULT(1)
}

fn client_size(hwnd: HWND) -> (i32, i32) {
    let mut r = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut r) };
    (r.right, r.bottom)
}

fn get_rect(hwnd: HWND) -> RECT {
    let mut r = RECT::default();
    let _ = unsafe { GetWindowRect(hwnd, &mut r) };
    r
}

fn begin_drag(hwnd: HWND) {
    let (w, h) = client_size(hwnd);
    // 用屏幕坐标换算客户区坐标，与 WM_SETCURSOR / drag_move 保持同一坐标系，
    // 避免 lparam 与 GetCursorPos 的潜在 DPI 差异导致命中区域错乱。
    let rc = get_rect(hwnd);
    let mut pt = POINT::default();
    let _ = unsafe { GetCursorPos(&mut pt) };
    let edge = hit_test((pt.x - rc.left, pt.y - rc.top), w, h);
    let id = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u64 };
    let mut map = boxes().lock().unwrap();
    if let Some(st) = map.get_mut(&id) {
        st.edge = edge;
        st.down_rect = get_rect(hwnd);
        let _ = unsafe { GetCursorPos(&mut pt) };
        st.down_pt = pt;
    }
    drop(map);
    unsafe {
        let _ = SetCapture(hwnd);
    }
}

fn drag_move(hwnd: HWND) {
    if unsafe { GetCapture() } != hwnd {
        return;
    }
    let id = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u64 };
    let map = boxes().lock().unwrap();
    let Some(st) = map.get(&id) else {
        return;
    };
    let edge = st.edge;
    let dr = st.down_rect;
    let orig_w = st.img_w as f32;
    let orig_h = st.img_h as f32;
    let mut pt = POINT::default();
    let _ = unsafe { GetCursorPos(&mut pt) };
    let dx = (pt.x - st.down_pt.x) as f32;
    let dy = (pt.y - st.down_pt.y) as f32;

    let (nl, nt, nr, nb) = if edge == Edge::Move {
        // 框内：整体移动
        (
            dr.left + dx as i32,
            dr.top + dy as i32,
            dr.right + dx as i32,
            dr.bottom + dy as i32,
        )
    } else {
        // 四角：以对角为锚点等比例缩放，保持原图宽高比，上限 300%（相对原图）
        let down_w = (dr.right - dr.left) as f32;
        let down_h = (dr.bottom - dr.top) as f32;
        let down_scale = down_w / orig_w.max(1.0);
        // 本次尺度增量（dx/dy 中取主导方向，让鼠标跟手）
        let sw = (down_w + dx) / down_w.max(1.0);
        let sh = (down_h + dy) / down_h.max(1.0);
        let s = sw.max(sh);
        // 累计尺度限制在 10% ~ 300%
        let total = (down_scale * s).clamp(0.1, 3.0);
        let nw = (orig_w * total).round() as i32;
        let nh = (orig_h * total).round() as i32;
        match edge {
            Edge::NW => (dr.right - nw, dr.bottom - nh, dr.right, dr.bottom),
            Edge::NE => (dr.left, dr.bottom - nh, dr.left + nw, dr.bottom),
            Edge::SW => (dr.right - nw, dr.top, dr.right, dr.top + nh),
            Edge::SE => (dr.left, dr.top, dr.left + nw, dr.top + nh),
            _ => (dr.left, dr.top, dr.left + nw, dr.top + nh),
        }
    };
    unsafe {
        // repaint=FALSE + 异步 InvalidateRect，避免每次移动同步重绘造成拖动顿挫
        let _ = MoveWindow(hwnd, nl, nt, nr - nl, nb - nt, false);
        let _ = InvalidateRect(hwnd, None, true);
    }
}

fn end_drag() {
    unsafe {
        let _ = ReleaseCapture();
    }
}

/// 滚轮缩放：以鼠标屏幕位置为锚点，等比例缩放固定框（保持原图宽高比），
/// 上限 300%（相对原图），内容跟随（paint 整幅拉伸）。
fn wheel_zoom(hwnd: HWND, delta: i32) {
    let id = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u64 };
    let orig = {
        let map = boxes().lock().unwrap();
        map.get(&id).map(|st| (st.img_w as f32, st.img_h as f32))
    };
    let Some((orig_w, orig_h)) = orig else {
        return;
    };
    let rc = get_rect(hwnd);
    let w = (rc.right - rc.left) as f32;
    let factor: f32 = if delta > 0 { 1.15 } else { 1.0 / 1.15 };
    let mut pt = POINT::default();
    let _ = unsafe { GetCursorPos(&mut pt) };
    let mx = pt.x as f32;
    let my = pt.y as f32;

    // 锚点：鼠标在窗口内的相对位置（指向的内容点保持不变）
    let relx = if w > 0.0 { (mx - rc.left as f32) / w } else { 0.5 };
    let rely = if w > 0.0 {
        (my - rc.top as f32) / (rc.bottom - rc.top) as f32
    } else {
        0.5
    };

    // 当前相对原图的尺度，乘以本次因子后限制在 10% ~ 300%
    let cur_scale = w / orig_w.max(1.0);
    let total = (cur_scale * factor).clamp(0.1, 3.0);
    let nw = (orig_w * total).round();
    let nh = (orig_h * total).round();
    let nl = (mx - nw * relx).round() as i32;
    let nt = (my - nh * rely).round() as i32;
    unsafe {
        let _ = MoveWindow(hwnd, nl, nt, nw as i32, nh as i32, false);
        let _ = InvalidateRect(hwnd, None, true);
    }
}

fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
    let id = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u64 };
    let map = boxes().lock().unwrap();
    if let Some(st) = map.get(&id) {
        let cw = ps.rcPaint.right;
        let ch = ps.rcPaint.bottom;
        if cw > 0 && ch > 0 && st.img_w > 0 && st.img_h > 0 {
            // 冻结原图整幅拉伸到当前客户区（源取原图完整尺寸，目标取客户区）。
            // 这样窗口缩放时内容跟随缩放（框带内容一起缩放）。
            let _ = unsafe {
                StretchBlt(hdc, 0, 0, cw, ch, st.dc, 0, 0, st.img_w, st.img_h, SRCCOPY)
            };
        }
    }
    drop(map);
    unsafe {
        let _ = EndPaint(hwnd, &ps);
    }
}
