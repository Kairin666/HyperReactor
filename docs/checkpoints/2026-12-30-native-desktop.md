# 2026-12-30 原生 Windows 桌面适配器（真实 Win32 输入）检查点

分支：`feat/native-win32-desktop`（基 `24e3dfe`）。工作树：`public-native-desktop`。
范围：仅 `desktop/native/**`、`desktop/native.protocol.test.mjs`、本检查点。
未修改 `desktop/adapter.mjs`、`desktop/README.md`、`package.json`、任何 Rust 文件或开放 PR 文件。

## 背景与目标

`docs/checkpoints/2026-12-29-trigger-directions.md` 指出：现有内存合成窗口
（`desktop/adapter.mjs`）和只读隐藏窗口观察器（`kernel/examples/desktop_window.rs`）
都不做真实 OS 输入，缺口是受控窗口下的目标、焦点、多屏缩放、键盘布局、
组合键以及拖动中切换窗口/急停后的按键与指针归属。本次交付一个可选的真实
Windows 桌面 stdio 适配器，补上受控自有窗口上的真实 `SendInput` 键鼠、
DPI/几何场景失效、GDI 截图、失焦/拖动中断与真实释放验证。

## 交付文件

| 文件 | 内容 |
| --- | --- |
| `desktop/native/adapter.mjs` | Node 协议层：`hyperreactor-adapter/1` NDJSON、排队、cancel/release/estop/TTL、三态回执、epoch/revision、DTO 映射、helper 子进程封装。 |
| `desktop/native/helper.ps1` | 持久 Windows PowerShell 5.1 启动脚本；`Add-Type` 只编译一次 `helper.cs`。 |
| `desktop/native/helper.cs` | C# P/Invoke helper：per-monitor DPI awareness v2、窗口采样、`SendInput` 键鼠（点击/拖动起点合并为一次 move+down 批量）、GDI `CopyFromScreen` 截图、20 ms 监控线程、自有唯一标题 fixture 窗口、失焦/几何变化自动释放、退出清理与光标/前台恢复。 |
| `desktop/native/native.test.mjs` | opt-in 原生测试（`HRT_TEST_NATIVE_DESKTOP=1`）；默认跳过，绝不创建窗口或注入输入。 |
| `desktop/native/README.md` | 启动参数、协议能力、安全语义、`device.kind=stdio` 配置示例（绝对本地路径占位）、已验证/未验证边界与残余风险。 |
| `desktop/native.protocol.test.mjs` | 默认离线协议测试；只用内存假 backend 与注入时钟，不启动 PowerShell、不建窗、不碰真实鼠标键盘。 |

## 实现要点与安全语义

* **目标固定**：启动参数三选一 `--title <唯一标题>`、`--process <唯一进程名>` 或
  `--owned-fixture`（只创建并驱动 helper 自己的唯一标题测试窗口）。目标 HWND/PID
  只在 helper 内部，不上 wire；wire 的窗口身份固定为 null/1，其它值 `wrong_window`。
  `--fixture-log`/`--fixture-trigger`/`--fixture-step-delay-ms` 仅允许搭配
  `--owned-fixture`，是测试私有通道。
* **真实输入**：`SendInput` 键盘虚拟键与鼠标绝对移动/按钮/滚轮；helper 进程与
  线程设置 per-monitor DPI awareness v2。所有注入步骤在 helper 输入锁内先重新采样
  目标：必须存在、可见、非最小化、前台是配置目标且 epoch 匹配；点击/拖动起点把
  移动与按下合并为一个 `SendInput` 两项批次。`hold_button` 与按下前还检查指针
  在配置目标 client rect 内，否则拒绝 `out_of_viewport`，避免按到别的窗口。
* **场景**：`scene` 报告真实标题、前台、可见性、client rect 与 `GetDpiForWindow`
  （`viewport = ceil(client/dpr)`，`dpr = dpi/96`）；标题/焦点/可见性/最小化/尺寸/
  原点/DPI/销毁任一变化都会递增 epoch/revision、发 `scene` 事件并使旧 epoch 失效。
  目标销毁先发无 viewport 的 scene 事件，再发 `estop{reason:"target destroyed"}`。
* **排队与抢占**：`act` 串行；`release`/`estop` 不排队等在途 sleep 或队列后面；
  `cancel` 只撤回未开始项；`ttl_ms` 过期在触碰设备前拒绝 `expired`；`estop`
  向 helper 发 `stop` 锁存并释放全部 held，锁存到进程退出，之后 act 一律
  `rejected/estop`，`hello/scene/capture/release` 仍工作。
* **三态**：所有校验/两次场景检查在第一个设备步骤之前；拒绝项不产生输入；
  `SendInput` 失败、批量部分成功、helper 超时/退出、拖动中 epoch 变化、失焦、
  estop、并发 release 实际抬起在途键/按钮之后都返回 `uncertain`；只有全部步骤
  helper 报成功才 `applied`。不自动重放。
* **拖动中断**：每步移动前、最终松开前重新采样并复核前台/epoch；失焦时 helper
  监控线程先实际抬起按钮并递增 generation，随后 adapter 回 `uncertain`，detail
  写明 `after N of M steps`、是否到达终点、按钮是 `released` 还是
  `not confirmed released`；后续步骤立即停止。
* **清理**：`bye`/EOF 退出前释放全部 held、关闭自有窗口、`SetCursorPos` 恢复启动
  时光标（带重试）并尽力恢复原先前台窗口（仅 `--owned-fixture` 模式），helper
  进程随 adapter 退出；未持有输入时 `release` 只回实际抬起项（空数组）。
* **验证中修正的实现缺陷**：首轮真实探针发现 helper 鼠标按钮 down/up 布尔参数
  写反，已修正并在最终实跑中确认 mousedown 先于 mouseup、退出后无残留按键；
  同时把 click/drag 起点的 move+down 合并为原子批次以缩小并发指针干扰窗口。

## 实跑命令与结果（2026-12-30，本机）

环境：Windows 11 专业版 10.0.26300，宿主 ARM64（Snapdragon X Elite），单显示器；
Node.js 24.20.0（win32 arm64），Windows PowerShell 5.1（5.1.26100.10248）用
`Add-Type` 加载 C#；cargo/rustc 1.99.0。helper 自报 `monitorCount=1`、
`systemDpi=192`、物理屏幕 2944×1840；fixture 窗口 DPI=192（200%，dpr=2），
物理 client 880×520 → CSS viewport 440×260。

在仓库根目录（工作树）逐个运行：

```powershell
node --test desktop/native.protocol.test.mjs
# 结果：tests 19, pass 19, fail 0（约 3.0 s；纯内存 backend，无真实输入）

node --test desktop/native/native.test.mjs
# 结果：tests 4, skipped 4, fail 0（未设 HRT_TEST_NATIVE_DESKTOP 时默认跳过）

$env:HRT_TEST_NATIVE_DESKTOP = '1'
node --test desktop/native/native.test.mjs
# 结果：tests 4, pass 4, fail 0（约 11.0 s）

$env:CARGO_TARGET_DIR = '<共享 target 目录占位>'
cargo check --locked --all-features --all-targets --manifest-path kernel/Cargo.toml
# 结果：exit 0（1m 05s；仅有既有未使用导入/变量/死代码警告；本次未改 Rust）

git diff --check
# 结果：无输出（clean）
```

### 原生测试关键 stdout（4/4 通过的那次运行）

```text
[native] scene title=HyperReact native fixture 0b022fa4e69e48809d11e8aa4b8ae31b dpi=192 dpr=2 client=880x520 viewport=440x260 origin=1032,532 monitors=1 systemDpi=192
[native] capture device png roi={"x":10,"y":10,"width":100,"height":60} frame=200x120 origin_dev=20,20 dpr=2 nonUniform=true bytes=439
[native] capture css jpeg=100x60 origin_dev=10,10; full device jpeg=880x520
[native] cleanup helper pid=19496 exited; cursorRestored=true foregroundRestoreApplicable=true foregroundRestored=true released=[]
✔ opt-in native: scene, actual DPI mapping, GDI capture and helper cleanup (1023.1031ms)
[native] move css=(120.5,90.25) device=(241,181) screen=(1273,713) cursor=(1273,713) fixture=(241,181)
[native] click css=(160,110) device=(320,220) fixture mousedown=(320,220) mouseup=(320,220)
[native] keys press A hold_ms=25; key_down/up B; hold_key/key_up Shift; fixture received keydown/keyup for A,B,Shift
[native] drag start=(80,280) end=(240,280) steps=5 mousedown->mouseup fixture events; intermediate moves=4
[native] input cleanup helper exited; cursorBefore=(1321,1110) cursorAfter=(1321,1110) cursorRestored=true foregroundRestored=true
✔ opt-in native: real pointer, click, drag and keyboard input reach the owned window (1068.0356ms)
[native] held inputs before focus loss: key Shift + button left (fixture saw keydown Shift and mousedown left)
[native] fixture events observed right after focus change: ["mouseup:left"]
[native] focus loss: distractor foreground=true; scene epoch=2 foreground=false; helper released ["key:Shift","button:left"]; follow-up release returned []
[native] focus restored: scene epoch=3 foreground=true; move applied and fixture saw (120,140)
[native] focus-loss cleanup helper exited; cursorRestored=true foregroundRestoreApplicable=true foregroundRestored=true
✔ opt-in native: focus loss lifts held keys and buttons and background acts do not inject (1322.8024ms)
[native] drag focus loss: receipt=uncertain/epoch_mismatch; detail=the scene epoch is 2; after 1 of 19 steps; the destination was not reached; the button left was released; fixture mouseup at t=98; last move x=1124 < destination x=1692
[native] drag estop: receipt=uncertain/estop in 1 ms; detail=interrupted by estop: native test estop; after 1 of 19 steps; the destination was not reached; the button left was released; fixture mouseup at t=277; log=estop (native test estop): released button:left
[native] drag cleanup helper exited; cursorRestored=true foregroundRestoreApplicable=true foregroundRestored=true
✔ opt-in native: drag focus loss and estop return uncertain, report steps and really release the button (1431.3505ms)
ℹ tests 4
ℹ pass 4
ℹ fail 0
```

（临时 fixture 日志位于系统临时目录，未提交；上面仅保留测试 stdout 与 helper 自报摘要。
测试期间本机桌面存在无关的指针移动，测试按事件搜索/±2 px 容差核对自有窗口事件；
helper 始终只在自己的 fixture 为前台时注入，未向其他窗口注入。焦点丢失后 Shift keyup
到达新的前台（helper 自己的 distractor 窗口），因此释放以 helper 的 `state.released` 日志、
adapter 后续 `release` 返回空数组与 fixture `mouseup` 为准；鼠标捕获使 mouseup 仍到 fixture。）

## 本机实际验证了

* 自有唯一标题窗口为前台时才注入；后台 act 被拒 `not_foreground` 且无新输入日志。
* 真实指针移动：CSS (120.5, 90.25) → device (241,181) → screen (1273,713)；helper
  `GetCursorPos` 与 fixture `WM_MOUSEMOVE` 都观察到映射后坐标。
* 真实左键点击：fixture 收到 mapped `mousedown`/`mouseup`；真实键盘 `A/B/Shift` 的
  keydown/keyup 到达 fixture（`keyValue` 65/66/16）。
* 真实五步拖动：mousedown → 中间 4 次带 button 的 mousemove → mouseup，receipt applied。
* 实际 DPI 映射：窗口 DPI 192、dpr 2、viewport 440×260；device PNG ROI 200×120
  origin_dev (20,20)，CSS JPEG 100×60，全屏 device JPEG 880×520，PNG/JPEG 头尺寸
  与 geometry 一致，GDI 截图像素非纯色。
* 失焦释放：helper 的 `state.released` 含 `key:Shift` 与 `button:left`，随后 `release`
  返回 `[]`；失焦后再 `focus` 成功恢复前台并继续输入。
* 拖动中失焦：receipt `uncertain/epoch_mismatch`，`after 1 of 19 steps`，目的地未到达，
  按钮实际释放（fixture mouseup + helper state released + 无后续 move）；旧 epoch 失效。
* 拖动中 estop：receipt `uncertain/estop`，1 ms 内返回（不等 100 ms 步间隔），
  `after 1 of 19 steps`，按钮实际释放，后续 act `rejected/estop`，无自动重放。
* 退出清理：`bye` 后 adapter exit 0，helper 进程消失；exit 日志
  `cursorRestored=true`、`foregroundRestoreApplicable=true`、`foregroundRestored=true`、
  `released=[]`、`failures=0`。
* 离线性：协议/epoch/revision/DTO/三态/release/estop/cancel/TTL/drag/超时/desktop 销毁/
  helper 退出/配置校验，共 19 例全过；默认原生测试 4 例 skipped。

## 本机未验证 / 边界

* 多显示器与混合 DPI：本机仅单显示器、单 DPI（192）。代码按虚拟桌面归一化绝对指针并
  声明 per-monitor DPI v2，但多屏缩放、跨屏拖动和跨屏 DPI 变化未实测。
* 键盘布局/IME：仅实测 A/B/Shift 的虚拟键投递；非美式布局、死键、IME 组合、
  Unicode 文本、AltGr 与长按自动重复未验证/不支持（`hold_key` 只发一次 keydown）。
* UIPI/提权窗口：未向管理员提权窗口注入（不测试）；高完整性前台可能阻止 `SendInput`，
  锁屏/安全桌面/部分 RDP 会话不可用，GDI 截图可能失败并报 `capture_failed`。
* `--title`/`--process` 外部目标模式已实现但未在真实第三方窗口实跑；原生测试只驱动
  helper 自有唯一标题窗口，未触碰任何用户窗口。
* 截图不隐藏 caret（协议兼容接受 `initial`/`hide` 但不操作 OS caret）；CSS 缩放为双三次
  重采样而非像素精确；顶层遮挡窗口可能进入屏幕拷贝像素；滚轮按 40 CSS px 量化。
* 不支持 `dblclick`、`fill`、`hover`、`virtual_click`、`candidates`、`eval`，未声明这些能力。

## 残余风险

* helper 最后一次前台检查与 `SendInput` 之间仍有极小的不可消除竞态；点击/拖动按下把
  move+down 合并为一批并缩小窗口，但若用户恰在此瞬间切换前台，OS 可能把已插入事件
  送到新前台。helper 绝不重定向目标；下一步检查会拒绝并使 epoch 失效。
* 并发用户移动鼠标/切换窗口会扰动原生测试；本次实跑期间桌面存在无关指针活动，测试
  通过搜索预期事件、容差核对和只对自有前台窗口注入来保持安全与稳定。
* Windows 可能在 UIPI 等场景静默丢弃 `SendInput`；`applied` 只表示 OS 接受了所有步骤
  且前台/epoch 门禁通过，不证明目标应用实际处理了事件。
* 失焦空闲监听依赖 20 ms 轮询 + 注入前采样，空闲按住时失焦释放延迟约 20–40 ms。
* 光标/前台恢复是尽力而为；用户恰在清理瞬间继续移动指针时可能立刻再次偏移。
* helper 需要交互式未锁屏桌面与 Windows PowerShell 5.1（`Add-Type`、WinForms、
  System.Drawing）；非 Windows 或缺少 PowerShell 5.1 时 adapter 启动失败退出 2。

## 配置示例与回退

`device.kind="stdio"` 的完整示例（绝对本地路径占位、`--title`/`--process`/`--owned-fixture`）
见 [`desktop/native/README.md`](../../desktop/native/README.md)。测试私有参数
（`--fixture-log`、`--fixture-trigger`、`--fixture-step-delay-ms`）只用于自有 fixture，
不要写入生产配置。

回退：本交付不改既有行为；移除 `desktop/native/**`、`desktop/native.protocol.test.mjs`
与本检查点即可回到基线，原合成桌面与隐藏窗口观察器不受影响。
