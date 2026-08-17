//! 虚拟桌面全屏捕获（windows crate 封装 Win32 GDI BitBlt）。
//! 返回 `(原点x, 原点y, 宽, 高, RGBA)`，原点可负（副屏在主屏左上）。

#![allow(non_snake_case)]

use std::ffi::c_void;

use image::imageops::crop_imm;
use windows::Win32::Graphics::Gdi::{HDC, HBITMAP};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, CAPTUREBLT, DIB_RGB_COLORS, RGBQUAD,
    SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

pub type Shot = (i32, i32, i32, i32, Vec<u8>);

/// 截取整个虚拟桌面（所有显示器合并），返回 (vx, vy, vw, vh, RGBA 像素)。
/// GDI BitBlt 瞬时完成、不惊动合成器；失败（如沙箱/锁屏会话）返回 None。
pub fn capture_virtual_screen() -> Option<Shot> {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        if vw <= 0 || vh <= 0 {
            return None;
        }

        let screen: HDC = GetDC(None);
        if screen.0.is_null() {
            return None;
        }
        let mem = CreateCompatibleDC(screen);
        if mem.0.is_null() {
            ReleaseDC(None, screen);
            return None;
        }
        let bmp: HBITMAP = CreateCompatibleBitmap(screen, vw, vh);
        if bmp.0.is_null() {
            let _ = DeleteDC(mem);
            ReleaseDC(None, screen);
            return None;
        }
        let old = SelectObject(mem, bmp);
        let blit_ok = BitBlt(mem, 0, 0, vw, vh, screen, vx, vy, SRCCOPY | CAPTUREBLT).is_ok();

        let mut buf = vec![0u8; (vw as usize) * (vh as usize) * 4];
        let mut bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: core::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: vw,
                biHeight: -vh, // 负 = 自上而下，行序与内存一致
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0, // BI_RGB
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [RGBQUAD::default()],
        };
        let lines = GetDIBits(
            mem,
            bmp,
            0,
            vh as u32,
            Some(buf.as_mut_ptr() as *mut c_void),
            &mut bi,
            DIB_RGB_COLORS,
        );

        SelectObject(mem, old);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);

        if !blit_ok || lines == 0 {
            return None;
        }
        // GDI 输出 BGRX → 统一转 RGBA，方便 image 库直接使用
        for px in buf.chunks_exact_mut(4) {
            px.swap(0, 2);
            px[3] = 255;
        }
        Some((vx, vy, vw, vh, buf))
    }
}

/// 生成一张合成测试图（无屏幕访问权限时用于验证裁剪/框选/保存管线）。
/// 内容：渐变背景 + 白色网格 + 一块黄色目标色块。
pub fn synthetic_shot(w: i32, h: i32) -> Shot {
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for (i, px) in rgba.chunks_exact_mut(4).enumerate() {
        let x = (i as i32) % w;
        let y = (i as i32) / w;
        let r = (x * 255 / w.max(1)) as u8;
        let g = (y * 255 / h.max(1)) as u8;
        let in_block = x > w / 4 && x < w * 3 / 4 && y > h / 4 && y < h * 3 / 4;
        let is_grid = x % 64 == 0 || y % 64 == 0;
        let c = if in_block {
            [255u8, 220u8, 0u8]
        } else if is_grid {
            [255u8, 255u8, 255u8]
        } else {
            [r, g, 128u8]
        };
        px.copy_from_slice(&[c[0], c[1], c[2], 255]);
    }
    (0, 0, w, h, rgba)
}

/// 从全屏 RGBA 中裁剪一个矩形并保存 PNG。
/// rect 为相对整张全屏截图的坐标（物理像素，原点在虚拟桌面左上）。
pub fn crop_and_save(shot: &Shot, x: i32, y: i32, w: i32, h: i32) -> Option<std::path::PathBuf> {
    let (_, _, vw, vh, rgba) = shot;
    let x = x.max(0).min(vw - 1);
    let y = y.max(0).min(vh - 1);
    let w = w.max(1).min(vw - x);
    let h = h.max(1).min(vh - y);

    let full = image::RgbaImage::from_raw(*vw as u32, *vh as u32, rgba.clone())?;
    let cropped = crop_imm(&full, x as u32, y as u32, w as u32, h as u32).to_image();

    let dir = std::path::Path::new("screenshots");
    std::fs::create_dir_all(dir).ok()?;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = dir.join(format!("snip-{ts}-{x}_{y}-{w}x{h}.png"));
    cropped.save(&path).ok()?;
    Some(path)
}

/// 全屏保存（自检用）。
pub fn save_full(shot: &Shot) -> Option<std::path::PathBuf> {
    let (_, _, vw, vh, rgba) = shot;
    let img = image::RgbaImage::from_raw(*vw as u32, *vh as u32, rgba.clone())?;
    let dir = std::path::Path::new("screenshots");
    std::fs::create_dir_all(dir).ok()?;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = dir.join(format!("snip-full-{ts}-{vw}x{vh}.png"));
    img.save(&path).ok()?;
    Some(path)
}


