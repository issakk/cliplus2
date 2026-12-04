# 用 CPUI 重写 ClipPlus：会更快、更好看吗

评估对象：<https://github.com/DEEIX-AI/cpui>（crates.io `cpui` 0.1.3，Apache-2.0，Rust 1.89+/edition 2024）。
评估基于 cpui 源码（`crates/cpui` + `crates/cpui-render` 约 6.7 万行）、CHANGELOG、以及本仓库现有 15,146 行 `rust/src`。

## 结论

**性能：不会变好，但也不是现在就慢。** 现在的弹窗是原生 `ListBox` + GDI owner-draw，插 1 万行、按行自绘都走的是 Windows 自己的控件；换成 CPU 光栅的 immediate-mode 之后，每一帧是自己画出来的。cpui 的账（空闲不画、只重绘损坏区、10 万行虚拟列表 0.2 ms/帧、800×600 空闲 27 MB）只保证「掉得不多」。真正的成本在**热键弹窗的开合**上：cpui 没有 hide/show（见下），每次弹出都是 create/destroy 一个 winit 窗口。

**UI：会明显变好，而且这是这次重写唯一的真实收益。** 现在 `popup.rs` 里约 700–900 行是手写 GDI 绘制与命中测试（`draw_item` / `paint_hits` / `draw_thumbnail` / `dib_from_rgba` / `paint` / `tab_widths` / `repaint_*`，行号 2265–2937），加 `win.rs` 里 201 个手摆控件/字体/DPI 的小函数。这些在 cpui 里是 40+ 个现成 widget、主题、圆角、悬停/动画、富文本、焦点和 IME 全归框架。**顺带把 UI 变得可测**：`cpui::Offscreen` + `Context::frame` 能在内存里画一帧并断言像素 —— 现在 owner-draw 的行一条都测不了。

**真正的风险不在性能也不在 UI，而是四条必须先证的假设**（见「四个坑」）。

## 现状与 cpui 的逐条对照

| ClipPlus 需要 | 现在怎么做的 | cpui 里对应什么 |
| --- | --- | --- |
| 无边框、置顶、不进任务栏、记住的屏幕位置 | `win.rs` 手写 `CreateWindowEx` + `PopUpPosition` + `popup::placed()` 离屏 clamp | `Options{decorations:false, always_on_top, skip_taskbar, position}` + `Ui::window_position` / `set_window_position` / `set_window_size`（CHANGELOG #133）。无边框窗口**仍可按边缘缩放**（#133） |
| 热键唤起 + 常驻托盘 | 隐藏 message window 收 `WM_HOTKEY`，`ShowWindow` | `cpui::run_in_background`（#130）+ `AppControl::open_window/close_window`，后台线程用 `Waker` 唤醒 UI 线程 |
| 置顶分组、从旧到新、列表贴底 | `LB_SETTOPINDEX` 滚到底 | `ui.list(count)` 虚拟列表 + `.stick_to_end()`（#75）；滚动是像素级的（`Renderer::scroll_next_frame` 复制已有像素，#97），顺手解决「`LB_SETTOPINDEX` 只能整行跳、做不到平滑滚动」这条老账 |
| 搜索框在最下面 + 中文输入 | 真 `EDIT` 控件，系统 IME 全包 | `ui.text_input`；IME 由 winit 转发（`WindowEvent::Ime`）+ 自绘 preedit / `Ui::set_ime_caret` 放候选窗（#70） |
| 行内两行：内容 + 来源，命中高亮，`[N 行]` 标记，缩略图 | `paint_hits` 逐段量宽 + 画刷画背景；`draw_thumbnail` 从 `.bin` 转 DIB | `ui.rich_text`（一段多 run 的彩色文本，#76）、`line_clamp`（末行省略号，#131）、`ui.image(&Bitmap)`（`Bitmap::from_rgba/from_png/from_jpeg`）、或 `ui.custom_area` + `App::paint` 直画（`Painter::text`） |
| 多选、右键菜单、翻页、Ctrl+P/Del/Enter/Ctrl+Tab | `window_proc` 里手搓按键与菜单 | `Keymap` + `Action`、`ui.key_pressed`、context menu / dropdown menu widget、table 的多选语义 |
| 实例 tab 条、筛选 chip | 手画 + 手算 `tab_widths` / `filter_rects` | `ui.tabs`、`ui.popover` + `menu` |
| 设置 / 清理 / 编辑 三个次级窗口 | `create_child_id` 手摆控件 + 手算 `CHECKS_TOP` / `CLIENT_HEIGHT`（加一行忘改高度就裁掉按钮） | 同一 app 的其它 `Window::named` + 布局自动算高；`ui.checkbox/table/progress/dialog`；字号跟随系统字号（#134） |
| 深色 | DWM 属性 + 每个控件自己刷深色 | 主题（`Theme` 亮/暗两套）由框架统一 |

`win.rs` 里**不会消失的部分**：热键、`AddClipboardFormatListener`、粘贴回贴（`send_paste_keystroke` / UIPI / 终端 Shift+Insert）、前台窗口与进程名、托盘、单实例、DPI、`.bin` 缩略图解码。这些是平台管线，cpui 一概不管 —— 重写只替换「画」那半边，约等于 `popup.rs` 的绘制/命中测试块 + 三个窗口的手摆控件。

## 四个坑（按严重度）

1. **弹窗没有 hide/show。** `cpui::Window` 的公开 API 里没有可见性（`open_window` / `close_window` / `is_window_open` / `set_window_position` / `focus_window` …，`Options` 里也没有 `visible`），runner 是 create/destroy。所以「按热键 → 弹出」= 新建一个 winit 窗口 + softbuffer surface + 首帧全量光栅。
   - 减轻因素：字体系统跨窗口共享（`app/runner.rs` 用 `Renderer::with_font_system(other.font_system().clone())`），字形缓存不会因为开窗丢；实测前不要预判。
   - 兜底：常驻窗口 + 只移位置（离屏停靠），代价是任务栏/DWM 上的一个隐形窗口。
2. **失去焦点自动收起没有回调。** `WindowEvent::Focused` 被 `app/view.rs` 内部消费（给 attention / file dialog / IME 用），`App` trait 只有 `ui` / `paint` / `close_requested` / `update`。现在的「点别处就收起」要靠 `WM_ACTIVATE`，迁过去得自己在后台线程 `SetWinEventHook(EVENT_SYSTEM_FOREGROUND)` 盯前台窗口，再经 `Waker` 关窗。能做，但是新写的一条线程。
3. **中文输入走 winit，不再是系统 EDIT 控件。** `crates/cpui/src/platform/windows.rs` 没有 `sync_text_field`（那是 apple 才有的），Windows 上 IME 全靠 winit 0.30 的 `set_ime_allowed` / `set_ime_cursor_area` / `Ime::Preedit`，候选窗位置和组字行为是**读代码定不了论的**。README 说「输入法用操作系统自己的接口」，但这一条必须真机敲一遍才认。
4. **依赖与迭代成本。** cpui 2026-11-28 建仓、4 个版本、0.1.x，61 个 open issue；API 还会动。而本机不能编译（见 `AGENTS.md`），每一轮试错 = 一次 CI 往返（5–10 分钟）。`origin/gpui` 上那 7 个 commit 全是「二轮编译修 / 三轮编译修 / 补参数 / 改类型」，那就是没有本地编译时的真实节奏。

## 历史教训与这次的区别

- egui 那次（`origin/egui`，已并进 main 又被 `1bdb205` 迁回）：能跑，但 eframe/wgpu 把内存顶到目标的 ~200 MB，于是整层删掉。
- gpui 那次（`origin/gpui`，7 个 commit，未并）：卡在编译，`gpui 0.2.2` 的依赖面和 API 变动把迭代成本放大到不可接受。

cpui 恰好落在两者之间：有框架的 widget 层，却是 CPU 光栅、无 GPU/wgpu、空闲 27 MB、hello 二进制 2 MB —— egui 失败的那条（内存）它不占。**但要小心把 gpui 的失败模式（编译迭代）重复一遍。**

## 建议：先只做一个 spike，不动现有代码

在一个独立目录（例如 `spike/cpui-popup/`，独立 crate、独立 workflow 或手动 `workflow_dispatch`）里用 cpui 复刻弹窗的**壳**，目标是把上面四个坑逐个证伪：

1. 无边框 + 置顶 + `skip_taskbar` + 记住位置的窗口，`decorations(false)` 下按边缘缩放是否真的可用；
2. 托盘线程 → `Waker` → `open_window`，从「收到热键」到「首帧可见」打日志量耗时（冷、热各 20 次，取 p50/p95）；
3. 一个 `text_input` 真机敲中文：组字、候选窗位置、`Esc` 取消组字、粘贴、`Ctrl+A`；
4. 1 万行虚拟列表 + 每次按键全量重过滤，量按键到出帧的耗时，记一次 RSS 与 exe 体积。

量化门槛（达不到就不迁，留在 Win32，那只是手绘维护成本而不是性能问题）：

- 热开合 p95 < 60 ms（含首帧，屏幕上看不出白闪/空框）；
- 中文组字与候选窗正常（人眼验，这条只能人验）；
- exe < 6 MB，空闲 RSS 增量 < 30 MB，按键到出帧 p95 < 16 ms；
- 无 GPU 机器上同样表现（办公室/远程桌面场景）。

只有四条都过，才谈把 `popup.rs` 的绘制块 + 三个次级窗口迁过去；存储、索引、同步、托盘、热键、回贴一行都不用动。
