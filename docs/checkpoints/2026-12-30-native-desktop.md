# 2026-12-30 原生 Windows 桌面适配器（真实 Win32 输入）检查点

分支：`feat/native-win32-desktop`。当前重放/复核基线为 `f6800f3`（原工作树基 `24e3dfe`，后续已 rebase 到 `f6800f3`；本检查点第二轮在 `f71e52a` 之上修复）。
工作树：`public-native-desktop`。范围：仅 `desktop/native/**`、`desktop/native.protocol.test.mjs`、本检查点。
未修改 `desktop/adapter.mjs`、`desktop/README.md`、`package.json`、任何 Rust 文件或开放 PR 文件；未创建 PR。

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
| `desktop/native/adapter.mjs` | Node 协议层：`hyperreactor-adapter/1` NDJSON、排队、cancel/release/estop/TTL、三态回执、epoch/revision、DTO 映射、helper 子进程封装；第二轮修复在途 helper 输入命令的三态竞态。 |
| `desktop/native/helper.ps1` | 持久 Windows PowerShell 5.1 启动脚本；`Add-Type` 只编译一次 `helper.cs`。 |
| `desktop/native/helper.cs` | C# P/Invoke helper：per-monitor DPI awareness v2、窗口采样、`SendInput` 键鼠（点击/拖动起点合并为一次 move+down 批量）、GDI `CopyFromScreen` 截图、20 ms 监控线程、自有唯一标题 fixture 窗口、失焦/几何变化自动释放、退出清理与光标/前台恢复；状态事件带 `held`；move/wheel 再次检查目标矩形/指针位置。 |
| `desktop/native/native.test.mjs` | opt-in 原生测试（`HRT_TEST_NATIVE_DESKTOP=1`）；默认跳过，绝不创建窗口或注入输入；带独占桌面临时锁、requested 坐标优先的证据核对与受限重试。 |
| `desktop/native/README.md` | 启动参数、协议能力、安全语义、`device.kind=stdio` 配置示例（绝对本地路径占位）、独占桌面要求、已验证/未验证边界与残余风险。 |
| `desktop/native.protocol.test.mjs` | 默认离线协议测试；只用内存假 backend 与注入时钟，不启动 PowerShell、不建窗、不碰真实鼠标键盘；原 19 项保留并新增 4 项在途竞态回归。 |

## 实现要点与安全语义

* **目标固定**：启动参数三选一 `--title <唯一标题>`、`--process <唯一进程名>` 或
  `--owned-fixture`（只创建并驱动 helper 自己的唯一标题测试窗口）。目标 HWND/PID
  只在 helper 内部，不上 wire；wire 的窗口身份固定为 null/1，其它值 `wrong_window`。
  `--fixture-log`/`--fixture-trigger`/`--fixture-step-delay-ms` 仅允许搭配
  `--owned-fixture`，是测试私有通道。
* **真实输入**：`SendInput` 键盘虚拟键与鼠标绝对移动/按钮/滚轮；helper 进程与
  线程设置 per-monitor DPI awareness v2。所有注入步骤在 helper 输入锁内先重新采样
  目标：必须存在、可见、非最小化、前台是配置目标且 epoch 匹配；点击/拖动起点把
  移动与按下合并为一个 `SendInput` 两项批次。`hold_button`、move+down 与 wheel
  还检查请求点/指针在配置目标 client rect 内，否则拒绝 `out_of_viewport`，避免
  注入到别的窗口。
* **场景**：`scene` 报告真实标题、前台、可见性、client rect 与 `GetDpiForWindow`
  （`viewport = ceil(client/dpr)`，`dpr = dpi/96`）；标题/焦点/可见性/最小化/尺寸/
  原点/DPI/销毁任一变化都会递增 epoch/revision、发 `scene` 事件并使旧 epoch 失效。
  目标销毁先发无 viewport 的 scene 事件，再发 `estop{reason:"target destroyed"}`。
* **排队与抢占**：`act` 串行；`release`/`estop` 不排队等在途 sleep 或队列后面；
  `cancel` 只撤回未开始项；`ttl_ms` 过期在触碰设备前拒绝 `expired`；`estop`
  向 helper 发 `stop` 锁存并释放全部 held，锁存到进程退出，之后 act 一律
  `rejected/estop`，`hello/scene/capture/release` 仍工作。
* **三态（第二轮修复重点）**：所有校验/两次场景检查在第一个设备步骤之前；
  任何**设备类 helper 命令**（`move`、`move_down`、`button_down`/`button_up`、
  `key_down`/`key_up`、`wheel`、`focus`）在交给 helper **之前**就把 job 标记为
  可能已触碰设备。命令已发出但 success 回执未到时遇 `estop`/`bye`/EOF/helper 断流
  或退出/失焦/场景变化，回执一律 `uncertain`（保留 code 与 detail，detail 说明
  `helper <action> command was already issued and its outcome is uncertain`），
  `started_ns` 为首个设备步骤前、`finished_ns` 为回执时刻（真实时钟下 started<finished）；
  并立即用回执清理释放该命令预登记的按键/按钮（helper `stop`/`shutdown` 同时释放
  全部 held）。只有在尚未发出任何设备命令，或 helper 明确回执“注入前拒绝”且本 act
  之前没有成功步骤时，才回 `rejected`（`started_ns==finished_ns`）。`SendInput`
  失败、批量部分成功、helper 超时/退出、失焦、estop、并发 release 实际抬起在途
  键/按钮、拖动中 epoch 变化、已确认步骤后的注入前拒绝都返回 `uncertain`；只有全部
  步骤 helper 报成功才 `applied`。不自动重放。
* **拖动中断**：每步移动前、最终松开前重新采样并复核前台/epoch；失焦时 helper
  监控线程先实际抬起按钮并递增 generation，随后 adapter 回 `uncertain`，detail
  写明 `after N of M steps`、是否到达终点、按钮是 `released` 还是
  `not confirmed released`；后续步骤立即停止。
* **清理**：`bye`/EOF 退出前释放全部 held、关闭自有窗口、`SetCursorPos` 恢复启动
  时光标（带重试）并尽力恢复原先前台窗口（仅 `--owned-fixture` 模式），helper
  进程随 adapter 退出；未持有输入时 `release` 只回实际抬起项（空数组）。
* **验证中发现并修正的缺陷**：
  - 首轮真实探针发现 helper 鼠标按钮 down/up 布尔参数写反，已修正并在最终实跑中确认
    mousedown 先于 mouseup、退出后无残留按键；同时 click/drag 起点合并为原子 move+down。
  - 独立复核发现 S1：estop/bye 与“已发给 helper 的 input 命令尚未回执”竞态时，旧实现
    因 `job.touched` 仅在成功回执后置位而回 `rejected`，但 helper 已执行按下。第二轮
    修复见下节，复现脚本现输出 `uncertain` 且 held 为空。

## 独立复核、失败日志披露与第二轮修复

独立复核报告（仓库外复核记录，未入库）结论为 FAIL：阻塞项 S1（上述在途输入竞态），
中等项 M1（原生测试对并发桌面敏感、文档未明确要求独占、测试无互斥）；另列 L1（本
检查点基线号过时）、L2（原生测试 `dpi==systemDpi` 主机假设）、L3–L9 等轻微/文档项。
本轮逐项处理：

| 项 | 处理 |
| --- | --- |
| S1 在途命令三态竞态 | 修复：`backendStep` 在命令交给 helper 前置 `job.touched=true`；`confirmedEffect` 唯在 helper `ok:true` 后为真；`refuseOrFail` 仅在 helper 明确注入前拒绝且无先前成功步骤时清除 touched 回 `rejected`；按下类命令 `claimedStep` 在发出前登记待清理资源，属性/中断清理时立即 `release` 并确认实际 held；`ActAbort` 记录 `abortedPending` 并在回执 detail 标明命令已发出、结果未知。覆盖 move/click/drag/press/key_down/key_up/hold_key/hold_button/scroll/focus 与原子 move_down。复现脚本（仓库外）修复后：estop 时 click 回 `uncertain/estop`、detail 含 `helper move_down command was already issued...`、`after 0 of 1 clicks`、`the button left was released`、helper held=[]；bye 时 press 回 `uncertain/estop`、detail `interrupted by adapter shutdown; helper key_down command was already issued...; the key A was released`、held=[]、bye reply 存在。 |
| M1 并发/独占与 cursor 断言 | `native.test.mjs` 增加临时锁文件（`os.tmpdir()/hyperreactor-native-desktop-test.lock`），重叠运行本测试时 fail-fast 并提示独占空闲桌面；README/本检查点明确要求不得与另一个 native 测试/桌面自动化/活跃用户并发（锁只能检测本测试重叠，检测不到其它自动化）。原生测试改为先匹配 helper input 日志 `requested` 屏幕坐标与 fixture `WM_MOUSEMOVE`/mousedown/mouseup/key 事件，再核对 cursor；仅当回执 `applied`（非产品失败）且重新 `scene` 确认自有 fixture 仍在前台时，对受并发指针干扰的证据尝试重试（最多 3 次）；`rejected`/`uncertain` 永不重试，前台丢失直接失败，不向其它窗口注入。 |
| L1 基线过时 | 本检查点已更新为 rebase 后 `f6800f3`（原基 `24e3dfe`）。 |
| L2 混合 DPI 假设 | 原生测试删除 `dpi==systemDpi` 强断言，只断言 `dpr == GetDpiForWindow/96` 与 viewport 推导；本机仍打印 monitors=1/window dpi=192/systemDpi=192。 |
| L4 state 事件缺 held | helper 的 state 事件与 fixture 日志增加 `held` 快照；adapter `onEvent` 转发并同步内部 held（失焦自动释放后不再短暂过期）。 |
| L6 helper 就绪无超时/崩溃清理 | adapter 启动等待 helper ready 增加 30 秒超时（超时 kill helper、退出 2）；helper 崩溃/被 Job 强杀时无进程可抬键/恢复光标的残余风险在 README 明确写出。 |
| L8 move/wheel 目标检查 | helper `HandleMove` 检查请求点在目标矩形内，`HandleWheel` 在注入前检查指针在目标矩形内，否则回 `out_of_viewport`（adapter 视为注入前拒绝：无先前成功步骤则 rejected，已有成功步骤则 uncertain）。 |
| L3/L5/L7/L9 | README 补充：退出前台恢复仅 owned 模式；原生未实跑项（scroll/wheel、右键/中键、focus restore:true、动态 DPI/几何/标题/隐藏/销毁）；helper 同步 capture 会延迟其后的 stop/release 实际抬键；Add-Type 是否闪控制台未实测。 |

### 失败日志披露（不掩盖）

* 独立复核首次原生运行与 lead focused 门禁并发：**2 pass / 2 fail**（test1 `foreground false`；test2 等 click mousedown 超时）；日志保留在复核记录中。
* 独立复核第二次原生运行（其启动前无 native helper/adapter，但同机另有 `npm test`/cargo 门禁与桌面自动化进程）：**3 pass / 1 fail**（test4 在旧 `native.test.mjs:516` 等 `input move_down` cursor ±2 超时；fixture 日志显示拖动实际执行了 mousedown/多步 mousemove/mouseup）。日志保留在复核记录中。
* 本实现首轮开发中的非独占运行也曾 **3 pass / 1 fail**（并发指针移动导致 click mouseup 坐标断言失败）；本轮修复后独占运行的 3 次（开发中两次 + 最终一次）均为 **4/4 pass**，且最终运行的 mapping 证据均 `attempts=1`、失败日志/重试记录见 stdout。
* lead 门禁与复核并发时出现的 2/4 失败已由 lead 指认；修复后独占重跑结果见下节。

### 新增确定性离线回归（保留原 19 项，共 23 项）

在 `desktop/native.protocol.test.mjs` 新增 `DelayedBackend`（在 helper 侧先执行输入效果、再延迟/拒绝回执）与 4 个测试：
1. `estop while a helper input reply is pending returns uncertain and lifts the claimed input on every op path`：逐一覆盖 move、click、drag、press、key_down、hold_key、hold_button、scroll(wheel)、focus、key_up(先 hold_key) 共 10 条路径；断言 `uncertain/estop`、detail 含 estop 原因 + `helper <action> command was already issued and its outcome is uncertain` + 进度/释放说明、`started_ns<finished_ns`、held 清空、随后 `release` 返回 `[]`、延迟回执到达后不重放。
2. `bye and stdin EOF while a helper input reply is pending return uncertain, release the input and exit`：click、press、drag、hold_key 在途时 `bye` 回 `uncertain/estop`+`interrupted by adapter shutdown`、释放并退出 0、`bye` 仍回复；另测 stdin EOF 同样 uncertain、无 bye 回复、退出 0。
3. `disconnect or unexpected helper exit while an input reply is pending returns uncertain, never rejected`：延迟回执被 reject（断流）→ uncertain/internal、cleanup 释放成功、无残留、无重放；helper 在执行 move_down 后退出（自身清理抬键、adapter 无法再确认）→ uncertain/internal、detail `not confirmed released` 且 estop/closed=1，held 为空、无重放。
4. `tri-state boundary: explicit pre-injection refusal is rejected, but unknown outcomes and post-effect refusals are uncertain`：延迟的明确注入前拒绝 → rejected（started==finished）；同一拒绝回执尚未到达时 estop → uncertain；drag 首步已确认按下后下一步注入前拒绝 → uncertain + 真实抬键。

## 实跑命令与结果（修复后，2026-12-30）

环境：Windows 11 专业版 10.0.26300，宿主 ARM64（Snapdragon X Elite），单显示器；
Node.js 24.20.0（win32 arm64），Windows PowerShell 5.1（5.1.26100.10248）用
`Add-Type` 加载 C#；cargo/rustc 1.99.0。helper 自报 `monitorCount=1`、
`systemDpi=192`、物理屏幕 2944×1840；fixture 窗口 DPI=192（200%，dpr=2），
物理 client 880×520 → CSS viewport 440×260。

```powershell
node --test desktop/native.protocol.test.mjs
# 结果：tests 23, pass 23, fail 0（约 5.5 s；纯内存 backend，无真实输入）

node --test desktop/native/native.test.mjs
# 结果：tests 4, skipped 4, fail 0（未设 HRT_TEST_NATIVE_DESKTOP 时默认跳过）

$env:HRT_TEST_NATIVE_DESKTOP = '1'; node --test desktop/native/native.test.mjs
# 结果（独占空闲桌面，修复后最终实跑）：tests 4, pass 4, fail 0（约 14.4 s）；mapping attempts 均为 1

node 'D:\\...\\reviews\\repro-native-estop-race.mjs'  # 复核脚本（仓库外）
node 'D:\\...\\reviews\\repro-native-bye-race.mjs'   # 复核脚本（仓库外）
# 修复后：两条 act 回执均为 uncertain（code estop），helper held 最终为空，分别释放 button:left / key:A

cargo check --locked --all-features --all-targets --manifest-path kernel/Cargo.toml
# 结果：exit 0（本轮只改 JS/C#/文档，未改 Rust；既有警告不变）

git diff --check
# 结果：无输出（clean）
```

### 独占原生测试关键 stdout（修复后 4/4 通过，attempts=1）

```text
[native] scene title=HyperReact native fixture bd69fe968d0544609e804a6f58ffa27c dpi=192 dpr=2 client=880x520 viewport=440x260 origin=1032,532 monitors=1 systemDpi=192
[native] capture device png roi={"x":10,"y":10,"width":100,"height":60} frame=200x120 origin_dev=20,20 dpr=2 nonUniform=true bytes=439
[native] capture css jpeg=100x60 origin_dev=10,10; full device jpeg=880x520
[native] cleanup helper pid=6932 exited; cursorRestored=true foregroundRestoreApplicable=true foregroundRestored=true released=[]
[native] move css=(120.5,90.25) device=(241,181) screen=(1273,713) requested=(1273,713) cursor=(1273,713) fixture=(241,181) attempts=1
[native] click css=(160,110) device=(320,220) requested=(1352,752) cursor=(1352,752) fixture mousedown=(320,220) mouseup=(320,220) attempts=1
[native] keys press A hold_ms=25; key_down/up B; hold_key/key_up Shift; fixture received keydown/keyup for A,B,Shift
[native] drag start=(80,280) end=(240,280) steps=5; helper requested steps=5; fixture mousedown+step mousemoves+mouseup; attempts=1
[native] input cleanup helper exited; cursorBefore=(2038,942) cursorAfter=(2038,942) cursorRestored=true foregroundRestored=true
[native] held inputs before focus loss: key Shift + button left (fixture saw keydown Shift and mousedown left)
[native] fixture events observed right after focus change: ["mouseup:left"]
[native] focus loss: distractor foreground=true; scene epoch=2 foreground=false; helper released ["key:Shift","button:left"]; follow-up release returned []
[native] focus restored: scene epoch=3 foreground=true; move applied and fixture saw (120,140)
[native] focus-loss cleanup helper exited; cursorRestored=true foregroundRestoreApplicable=true foregroundRestored=true
[native] drag focus loss: receipt=uncertain/epoch_mismatch; detail=the scene epoch is 2; after 1 of 19 steps; the destination was not reached; the button left was released; fixture mouseup at t=110; last requested x=1124 < destination x=1692; start cursor matched
[native] drag estop: receipt=uncertain/estop in 2 ms; detail=interrupted by estop: native test estop; after 1 of 19 steps; the destination was not reached; the button left was released; fixture mouseup at t=318; start cursor matched; log=estop (native test estop): released button:left
[native] drag cleanup helper exited; cursorRestored=true foregroundRestoreApplicable=true foregroundRestored=true
✔ opt-in native: scene, actual DPI mapping, GDI capture and helper cleanup (1979.3433ms)
✔ opt-in native: real pointer, click, drag and keyboard input reach the owned window (1602.8773ms)
✔ opt-in native: focus loss lifts held keys and buttons and background acts do not inject (1780.5302ms)
✔ opt-in native: drag focus loss and estop return uncertain, report steps and really release the button (2807.3271ms)
ℹ tests 4 / pass 4 / fail 0 / skipped 0 / duration_ms 14420.5866
```

（临时 fixture 日志位于系统临时目录，未提交；上述仅保留测试 stdout 与 helper 自报摘要。
焦点丢失后 Shift keyup 到达新的前台（helper 自己的 distractor 窗口），因此释放以 helper 的
`state.released` 日志、adapter 后续 `release` 返回空数组与 fixture `mouseup` 为准；鼠标捕获使
mouseup 仍到 fixture。测试运行期间要求桌面独占；本轮独占运行无重试、attempts=1。）

## 本机实际验证了

* 自有唯一标题窗口为前台时才注入；后台 act 被拒 `not_foreground` 且无新输入日志。
* 真实指针移动：CSS (120.5, 90.25) → device (241,181) → screen (1273,713)；helper
  input 日志 requested 与 fixture `WM_MOUSEMOVE` 都匹配映射后坐标，游标读数二次核对一致。
* 真实左键点击：fixture 收到 mapped `mousedown`/`mouseup`；真实键盘 `A/B/Shift` 的
  keydown/keyup 到达 fixture（`keyValue` 65/66/16）。
* 真实五步拖动：move_down（start）→ 5 个 requested 步进坐标均写入 helper input 日志并
  被 fixture 以带左键的 mousemove 观察到 → mouseup，receipt applied。
* 实际 DPI 映射：窗口 DPI 192、dpr 2、viewport 440×260；device PNG ROI 200×120
  origin_dev (20,20)，CSS JPEG 100×60，全屏 device JPEG 880×520，PNG/JPEG 头尺寸
  与 geometry 一致，GDI 截图像素非纯色。
* 失焦释放：helper 的 `state.released` 含 `key:Shift` 与 `button:left`（state 事件同时
  携带 held 快照），随后 `release` 返回 `[]`；失焦后再 `focus` 成功恢复前台并继续输入。
* 拖动中失焦：receipt `uncertain/epoch_mismatch`，`after 1 of 19 steps`，目的地未到达，
  按钮实际释放（fixture mouseup + helper state released + 无后续 move）；旧 epoch 失效。
* 拖动中 estop：receipt `uncertain/estop`，3 ms 内返回（不等 100 ms 步间隔），
  `after 1 of 19 steps`，按钮实际释放，后续 act `rejected/estop`，无自动重放。
* 退出清理：`bye` 后 adapter exit 0，helper 进程消失；exit 日志
  `cursorRestored=true`、`foregroundRestoreApplicable=true`、`foregroundRestored=true`、
  `released=[]`、`failures=0`。
* 离线性：原 19 项 + 新增 4 项竞态回归 = 23 例全过；默认原生测试 4 例 skipped；
  仓库外复核脚本两条均输出 `uncertain`、held 最终为空。

## 本机未验证 / 边界

* 多显示器与混合 DPI：本机仅单显示器、单 DPI（192）。代码按虚拟桌面归一化绝对指针并
  声明 per-monitor DPI v2，但多屏缩放、跨屏拖动和跨屏 DPI 变化未实测。
* 键盘布局/IME：仅实测 A/B/Shift 的虚拟键投递；非美式布局、死键、IME 组合、
  Unicode 文本、AltGr 与长按自动重复未验证/不支持（`hold_key` 只发一次 keydown）。
* UIPI/提权窗口：未向管理员提权窗口注入（不测试）；高完整性前台可能阻止 `SendInput`，
  锁屏/安全桌面/部分 RDP 会话不可用，GDI 截图可能失败并报 `capture_failed`。
* 原生未实跑项：`scroll`/wheel、右键/中键、`focus restore:true`、动态 DPI/几何/标题/
  隐藏/销毁失效（这些由内存协议测试覆盖，未在真实 OS 上执行）；Add-Type 是否闪控制台
  未实测。
* `--title`/`--process` 外部目标模式已实现但未在真实第三方窗口实跑；原生测试只驱动
  helper 自有唯一标题窗口，未触碰任何用户窗口；退出时前台恢复仅 `--owned-fixture` 模式。
* 截图不隐藏 caret（协议兼容接受 `initial`/`hide` 但不操作 OS caret）；CSS 缩放为双三次
  重采样而非像素精确；顶层遮挡窗口可能进入屏幕拷贝像素；滚轮按 40 CSS px 量化。
* 不支持 `dblclick`、`fill`、`hover`、`virtual_click`、`candidates`、`eval`，未声明这些能力。

## 残余风险

* helper 最后一次前台检查与 `SendInput` 之间仍有极小的不可消除竞态；点击/拖动按下把
  move+down 合并为一批并缩小窗口，但若用户恰在此瞬间切换前台，OS 可能把已插入事件
  送到新前台。helper 绝不重定向目标；下一步检查会拒绝并使 epoch 失效。
* 原生测试必须独占空闲交互桌面；不得与另一个 native 测试/桌面自动化/活跃用户并发。
  并发指针/焦点活动仍可使证据采集抖动（锁只能检测本测试重叠）；helper 只在自有前台
  且目标内注入，前台丢失会失败/中断而非重定向。
* Windows 可能在 UIPI 等场景静默丢弃 `SendInput`；`applied` 只表示 OS 接受了所有步骤
  且前台/epoch 门禁通过，不证明目标应用实际处理了事件。
* helper 主循环同步处理命令：大窗口 `capture` 的 GDI/PNG/JPEG 编码期间，后续 `stop`/
  `release` 的 helper 侧实际抬键会被延迟（adapter 已立即 abort 并排队 stop）；原生测试
  未组合长 capture + 按住输入 + estop。
* helper 崩溃或被 Host Job 强杀时没有进程再发送按键 up 或恢复光标；adapter 只能发
  `estop` 并把回执标为 `uncertain`；helper 正常 stdin EOF 会自行清理。helper 启动等待
  已限 30 秒，超时 kill 并退出 2。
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
