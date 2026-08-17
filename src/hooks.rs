//! 低层全局钩子 + 状态机（参考 Snipaste 系工具的通用做法）：
//!
//! State::Idle → Win 按下 → WinPressed（拦截，等待判断）
//!   ├─ 按鼠标左键 → Dragging：进入截图框选（吞掉这次点击）
//!   ├─ 按其他键（Win+D/E 等）→ ShouldForward：补发 Win down 给系统并放行 → 组合键正常
//!   └─ 松开 Win → 补发 Win down+up（保持系统默认：单按弹开始菜单）
//!
//! 关键点：
//! - Win 组合键不被吞（只有「Win + 左键拖动」是截图手势）；
//! - 拖动期间移动/抬起全部放行，由全屏窗口原生接收（不卡）；
//! - SendInput 注入的事件带 LLKHF_INJECTED，一律放行避免钩子重入自锁。

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY,
    VK_ESCAPE, VK_LWIN, VK_RWIN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageExtraInfo, KBDLLHOOKSTRUCT, LLKHF_INJECTED, LLMHF_INJECTED,
    MSLLHOOKSTRUCT, PostMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL,
    WH_MOUSE_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_SYSKEYDOWN, WM_SYSKEYUP, HHOOK,
};

// ---- 状态机 ----
#[derive(Clone, Copy, PartialEq)]
pub enum State {
    Idle,          // 无操作
    WinPressed,    // Win 按下，等待判断（组合键 / 单按 / 截图）
    Dragging,      // 正在拖拽选区
    ShouldForward, // 已判定为 Win+组合键，放行
}

static STATE: Mutex<State> = Mutex::new(State::Idle);
static WIN_DOWN: AtomicBool = AtomicBool::new(false);
/// 本次 Win 按下已经用于截图 → 松开时静默（不模拟开始菜单）
static SUPPRESS_START_MENU: AtomicBool = AtomicBool::new(false);

// ---- 截图状态（窗口读取） ----
pub static START_X: AtomicI32 = AtomicI32::new(0);
pub static START_Y: AtomicI32 = AtomicI32::new(0);
/// 框选窗口句柄（由 main 在创建窗口后写入）
pub static WINDOW_HWND: AtomicIsize = AtomicIsize::new(0);

// ---- 自定义窗口消息 ----
pub const MSG_START: u32 = WM_APP + 1; // Win+左键按下：开始截屏并显示框选窗口
pub const MSG_READY: u32 = WM_APP + 2; // 后台截屏完成：数据就绪，可绘制
pub const MSG_FINISH: u32 = WM_APP + 3; // 自检用：完成一次框选
pub const MSG_CANCEL: u32 = WM_APP + 4; // Esc（拖动中）：取消本次框选
pub const MSG_EXIT: u32 = WM_APP + 5; // Esc（空闲）：退出程序

// ---- 钩子安装/卸载 ----
pub unsafe fn install() -> windows::core::Result<(HHOOK, HHOOK)> {
    let kbd = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), None, 0)?;
    let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), None, 0)?;
    Ok((kbd, mouse))
}

pub unsafe fn uninstall(kbd: HHOOK, mouse: HHOOK) {
    let _ = UnhookWindowsHookEx(kbd);
    let _ = UnhookWindowsHookEx(mouse);
}

/// 窗口侧在「保存完成 / 取消」后调用，把状态机复位：
/// Win 仍按住 → 回到 WinPressed（可立刻截下一张）；已松开 → Idle。
pub fn on_drag_ended() {
    let mut state = STATE.lock().unwrap();
    if *state == State::Dragging {
        *state = if WIN_DOWN.load(Ordering::SeqCst) {
            State::WinPressed
        } else {
            State::Idle
        };
    }
}

// ---- 键盘钩子 ----
unsafe extern "system" fn keyboard_hook(n_code: i32, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    if n_code < 0 {
        return CallNextHookEx(None, n_code, w_param, l_param);
    }
    let kb = &*(l_param.0 as *const KBDLLHOOKSTRUCT);
    let vk = kb.vkCode as u16;
    let msg = w_param.0 as u32;

    // 我们自己 SendInput 注入的事件：直接放行，避免重入自锁
    if kb.flags.0 & LLKHF_INJECTED.0 != 0 {
        return CallNextHookEx(None, n_code, w_param, l_param);
    }

    let is_win = vk == VK_LWIN.0 || vk == VK_RWIN.0;
    let mut state = STATE.lock().unwrap();

    if !is_win {
        if *state == State::WinPressed {
            // Win 按下后按了其他键 → Win+组合键：补发 Win down，放行当前键
            *state = State::ShouldForward;
            drop(state);
            send_key(VK_LWIN.0, KEYBD_EVENT_FLAGS(0));
            return CallNextHookEx(None, n_code, w_param, l_param);
        }
        // Esc：拖动中取消本次；空闲退出
        if vk == VK_ESCAPE.0 && msg == WM_KEYDOWN {
            match *state {
                State::Dragging => {
                    *state = State::Idle;
                    WIN_DOWN.store(false, Ordering::SeqCst);
                    post(MSG_CANCEL);
                    return LRESULT(1);
                }
                State::Idle | State::WinPressed => {
                    *state = State::Idle;
                    post(MSG_EXIT);
                    return LRESULT(1);
                }
                _ => {}
            }
        }
        return CallNextHookEx(None, n_code, w_param, l_param);
    }

    match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            if *state == State::Idle {
                *state = State::WinPressed;
                WIN_DOWN.store(true, Ordering::SeqCst);
                SUPPRESS_START_MENU.store(false, Ordering::SeqCst);
                return LRESULT(1); // 拦截 Win down，等 10ms 内判断用途
            }
            if WIN_DOWN.load(Ordering::SeqCst) {
                return LRESULT(1); // 长按重复触发，继续拦截
            }
        }
        WM_KEYUP | WM_SYSKEYUP => {
            WIN_DOWN.store(false, Ordering::SeqCst);
            match *state {
                State::Dragging => {
                    // 拖动中松开 Win：放行 keyup，等鼠标抬起完成截图
                    *state = State::Idle;
                    return CallNextHookEx(None, n_code, w_param, l_param);
                }
                State::WinPressed => {
                    *state = State::Idle;
                    drop(state);
                    if SUPPRESS_START_MENU.load(Ordering::SeqCst) {
                        // 这次 Win 用于截图：静默放行（keydown 已被吞，单独 keyup 无副作用）
                        return CallNextHookEx(None, n_code, w_param, l_param);
                    }
                    // 单按 Win：补发 down+up，保持系统默认（开始菜单）
                    send_key(vk, KEYBD_EVENT_FLAGS(0));
                    send_key(vk, KEYEVENTF_KEYUP);
                    return LRESULT(1);
                }
                State::ShouldForward => {
                    *state = State::Idle;
                    drop(state);
                    // 补发 Win up，完成组合键
                    send_key(vk, KEYEVENTF_KEYUP);
                    return LRESULT(1);
                }
                _ => {
                    *state = State::Idle;
                    return CallNextHookEx(None, n_code, w_param, l_param);
                }
            }
        }
        _ => {}
    }
    CallNextHookEx(None, n_code, w_param, l_param)
}

// ---- 鼠标钩子 ----
unsafe extern "system" fn mouse_hook(n_code: i32, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    if n_code < 0 {
        return CallNextHookEx(None, n_code, w_param, l_param);
    }
    let ms = &*(l_param.0 as *const MSLLHOOKSTRUCT);
    let msg = w_param.0 as u32;

    if ms.flags & LLMHF_INJECTED != 0 {
        return CallNextHookEx(None, n_code, w_param, l_param);
    }

    // 仅「Win 按住 + 左键按下」进入截图（吞掉该次点击，不点进其他程序）；
    // 之后的移动/抬起全部放行，由全屏窗口原生接收
    if msg == WM_LBUTTONDOWN {
        let mut state = STATE.lock().unwrap();
        if *state == State::WinPressed && WIN_DOWN.load(Ordering::SeqCst) {
            *state = State::Dragging;
            SUPPRESS_START_MENU.store(true, Ordering::SeqCst);
            START_X.store(ms.pt.x, Ordering::SeqCst);
            START_Y.store(ms.pt.y, Ordering::SeqCst);
            post(MSG_START);
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, n_code, w_param, l_param)
}

// ---- 辅助 ----

/// 补发一个键盘事件给系统（用于恢复 Win 键的默认行为）。
unsafe fn send_key(vk: u16, flags: KEYBD_EVENT_FLAGS) {
    let mut input: INPUT = std::mem::zeroed();
    input.r#type = INPUT_KEYBOARD;
    let mut ki: KEYBDINPUT = std::mem::zeroed();
    ki.wVk = VIRTUAL_KEY(vk);
    ki.dwFlags = flags;
    ki.dwExtraInfo = GetMessageExtraInfo().0 as usize;
    input.Anonymous.ki = ki;
    SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
}

/// 向框选窗口投递一条自定义消息（钩子回调内只做轻量工作）。
fn post(msg: u32) {
    let hwnd = WINDOW_HWND.load(Ordering::SeqCst);
    if hwnd != 0 {
        unsafe {
            let _ = PostMessageW(HWND(hwnd as *mut c_void), msg, WPARAM(0), LPARAM(0));
        }
    }
}

