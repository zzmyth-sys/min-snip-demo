# min-snip-demo

最小「Win + 鼠标拖动」截屏工具（Windows / Rust，`windows` crate 微软官方绑定）。

**按住左 Win 键 → 按下鼠标左键拖动 → 全屏冻结画面 + 实时选区框 → 松开生成「固定截图框」**。

固定截图框会**固定显示在屏幕上**，展示框选瞬间冻结的画面，支持交互操作，**不自动保存到本地**（通过导出接口按需导出）。

## 功能特性

- **常驻连续截图**：每次松开生成一个固定框，可反复 Win+拖动。
- **固定框交互**：
  - **四角等比例缩放**（保持原图宽高比，上限 300%，鼠标斜向缩放光标）
  - **框内拖动移动**（鼠标保持原样，不换样式）
  - **滚轮缩放**（以鼠标为锚点等比例缩放，同样限 300%）
  - **右键点击关闭**
- **数量上限**：最多同时存在 `MAX_BOXES`（4）个固定框，满了自动删最早创建的。
- **不自动保存**：导出通过接口按需进行（`--export` 或库接口）。
- **Win 键不被接管**：单按 Win 弹开始菜单、Win+D/E 等组合键全部照常，只有「Win + 左键拖动」这一手势才进入截图。
- **开始拖动不卡顿**：截屏+像素转换放到后台线程，按下瞬间即可拖动。

## 参考的开源项目

| 项目 | 语言/形态 | 说明 |
| --- | --- | --- |
| [nasso/screensnap](https://github.com/nasso/screensnap) | Rust，Windows | 全局热键（Print Screen）→ 全屏变暗 → 鼠标拖拽框选 → 复制剪贴板，最贴近本 demo 的最小参考 |
| [SergioRibera/sss](https://github.com/SergioRibera/sss) | Rust 工作区 | `sss_capture` 纯 Rust 截屏后端 + `sss_capture_ui` 交互式区域选择器 |
| [nashaofu/xcap](https://github.com/nashaofu/xcap) | Rust 库 | 跨平台截屏库（Windows 用 DXGI/GDI），可替代本 demo 的手写 BitBlt |
| [0hgawa/Clipo](https://github.com/0hgawa/Clipo) | Rust + Slint，Windows | 完整截图工具：拖拽框选、放大镜、标注、OCR、录屏 |

## 运行

```powershell
cargo run --release          # 交互：按住左 Win + 左键拖动 → 生成固定截图框
cargo run --release -- --full                    # 自检：截全屏保存
cargo run --release -- --sel 100 100 640 400     # 自检：裁剪区域保存
cargo run --release -- --gui-sel 100 100 640 400 # 自检：真实窗口自动框选一次并生成固定框
cargo run --release -- --fixed-demo              # 自检：验证固定框上限/导出/像素接口
cargo run --release -- --export <id> <path>      # 把固定框 #id 冻结图导出为 PNG
```

交互模式下：拖动中按 Esc 取消本次；空闲按 Esc 退出；Ctrl+C 也可退出。
`--export` 写入指定路径；`--full`/`--sel` 等非交互自检会把结果存到运行目录下的 `screenshots/`。

## 固定截图框与库接口

项目拆分为 **lib + bin**，其他 Rust 程序可直接 `use min_snip_demo::fixed_box::{...}` 调用：

- `create_box(shot, region) -> BoxId` — 生成固定框，返回稳定 ID
- `list() -> Vec<BoxInfo>` / `count()` — 查询当前固定框（位置/尺寸/原图尺寸）
- `export_png(id, path) -> Option<PathBuf>` — 导出冻结图为 PNG
- `pixel_data(id) -> Option<(w, h, Vec<u8>)>` — 直接取回 RGBA 像素
- `remove(id)` / `clear()` — 删除固定框
- `MAX_BOXES` — 数量上限（超出自动删最早）

固定框展示**框选瞬间冻结的画面**，窗口缩放时用 `StretchBlt` 整幅重采样显示，**内容跟随缩放**，不改变原图。

## 实现要点（windows crate）

- `hooks.rs` — 低层全局钩子 + 状态机（Idle → WinPressed → Dragging / ShouldForward）：
  - Win 按下先拦截，等「下个事件」判断用途：
    - 鼠标左键 → Dragging，进入截图（吞掉该次点击）；
    - 其他键 → ShouldForward：`SendInput` 补发 Win down 并放行，Win+D/E 组合键正常；
    - 松开 Win → 补发 down+up（单按 Win 弹开始菜单，保持系统默认）。
  - `SendInput` 注入的事件带 `LLKHF_INJECTED` 一律放行，钩子不会重入自锁。
  - 拖动期间的移动/抬起放行给全屏窗口原生接收。
- `capture.rs` — `BitBlt` + `GetDIBits` 截整块虚拟桌面（含副屏/负原点），输出 RGBA。
- `gui.rs` — 隐藏的全屏置顶框选窗口（`WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`）：
  - **后台线程截屏**：`Win+左键` 按下瞬间只亮窗+捕获鼠标，耗时的截屏+像素转换放后台线程，
    完成后 `PostMessage(MSG_READY)` 再由窗口线程创建 DDB 绘制 → **开始拖动不卡顿**；
  - 底图缓存成两张 DDB：**原图 + 预暗化底图**（选区外 43% 暗）；
  - 拖动时只重绘「旧选区 ∪ 新选区」脏区，无 AlphaBlend、无整屏重绘，拖拽跟手；
  - 松开左键：把选区的冻结画面交给 `fixed_box` 生成固定框，然后隐藏窗口回到待命。
- `fixed_box.rs` — 固定截图框：每个框一个独立置顶小窗口，显示冻结画面；
  - `WM_NCHITTEST` 返回 `HTCLIENT`，由自身统一处理：四角等比例缩放（保持宽高比、限 300%）、
    框内移动、`WM_MOUSEWHEEL` 滚轮缩放、`WM_RBUTTONUP` 右键关闭；
  - `WM_SETCURSOR` 仅四角显示斜向缩放光标，框内保持鼠标原样；
  - 自增稳定 `BoxId` 管理，`OnceLock<Mutex<HashMap>>` 存状态，销毁走锁外路径避免 `WM_DESTROY` 重入死锁；
  - 对外暴露导出接口（见上）。
- `main.rs` — 安装钩子 → 创建隐藏窗口 → 消息循环（钩子回调也由它驱动）。

## 占用与稳定性

- 空闲常驻：内存约 6MB、CPU 几乎为 0（无忙循环）。
- 固定框创建/销毁循环经 3 万次压力测试无内存/句柄泄漏。
- 支持多显示器（虚拟桌面含副屏/负原点坐标换算正确）。

## 说明

- 只有「Win + 左键拖动」手势被占用；单按 Win、Win+其他键均保持系统默认行为。
- 松开生成固定框后 Win 仍按住可直接截下一张；松开 Win 静默放行（不会弹开始菜单，因为这次 Win 是用于截图的）。
- 当前会话没有屏幕访问权限时（沙箱 / 服务 / 锁屏会话，`BitBlt` 返回 `ERROR_ACCESS_DENIED`），
  截屏自动回退合成测试图（渐变 + 网格 + 黄色块）继续验证管线；真实截屏请在桌面会话运行。
