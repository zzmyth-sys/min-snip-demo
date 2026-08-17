//! # min-snip-demo 库
//!
//! 最小「Win + 鼠标拖动」截屏工具的可复用库部分。
//! 拆分为 lib + bin：`main.rs` 是交互/自检入口，这里暴露模块供其他 Rust 程序直接调用。
//!
//! ## 外部程序常用接口
//!
//! ### `fixed_box` — 固定截图框管理
//! - [`fixed_box::create_box`]：把一次框选内容生成一个固定框，返回稳定 `BoxId`
//! - [`fixed_box::export_png`]：导出指定框的冻结图为 PNG
//! - [`fixed_box::pixel_data`]：直接取回指定框的 RGBA 像素
//! - [`fixed_box::list`] / [`fixed_box::count`]：查询当前固定框（位置/尺寸/原图尺寸）
//! - [`fixed_box::remove`] / [`fixed_box::clear`]：删除固定框
//! - [`fixed_box::MAX_BOXES`]：固定框数量上限（超出自动删最早）
//!
//! ### `capture` — 截屏
//! - [`capture::capture_virtual_screen`]：虚拟桌面全屏捕获（RGBA，支持副屏/负原点）
//! - [`capture::synthetic_shot`]：合成测试图（无屏幕访问权限时验证管线）
//! - [`capture::crop_and_save`] / [`capture::save_full`]：裁剪/全屏保存 PNG
//!
//! ### `hooks` / `gui`
//! Win 键手势状态机与全屏框选窗口（一般由 `main` 驱动，较少外部直接调用）。

pub mod capture;
pub mod fixed_box;
pub mod gui;
pub mod hooks;
