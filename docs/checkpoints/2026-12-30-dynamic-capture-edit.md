# 运行中采集配置热编辑验证（2026-12-30）

## 结论

本任务针对 `capture.feeds[*].roi.*`、`window.{latest,preroll_ms,range_ms,fps}`、`formats`、`capture.budget.{max_images,max_bytes,max_tokens}` 经真实 Host 管理入口的 `tg set` 热编辑做了端到端验证。没有确认实现缺陷，未修改任何产品源码；仅新增 `kernel/tests/dynamic_capture_edit.rs` 与本检查点文档。

契约依据：`docs/CONTRACT.md` 与 `kernel/src/contract` 注册表把这些字段全部登记为 `drain`（无预算重新准入），每轮发射时捕获 `Arc<TriggerConfig>` 快照；在途轮保留旧快照，编辑在排空后（或没有在途轮时立即）对新轮生效。`target.kind` 等 `drain` 字段同样如此；`capture.feeds[*].id` 的保留值和 ROI/window 校验由配置校验拒绝。

## 测试与覆盖差异

新增 `kernel/tests/dynamic_capture_edit.rs`，每个用例都使用：

- 正式 `HostConfig::from_json_str` + `HostConfig::resolve` + `Host::register_planned` 注册三个真实 Trigger（T1 管理 Trigger、T2 采集目标、T3 无 `write:capture` 授权）；T1/T3 是 `Ring::System`，`tg` 工具调用由 `ScriptedTransport` 的真实 `ModelRequest` 流触发。
- 编辑路径是真实模型轮的工具调用：`ScriptedTransport` 发送 `FunctionArgsDone { name: "tg", arguments: {cmd: "set T2 {...}"} }`，由 `host/intents.rs::manage` 进入 `Harness::tg` / contract manage / `Host::allow_root` 授权；不直接改配置。
- 真实 `RecordingDevice` 经 `GeometryDevice` 报告捕获几何并返回合成 RGBA 像素；真实预卷、编码池、ReadyStore 失效、请求组装和 `ScriptedTransport` 记录请求全部走生产路径。
- 断言只看请求与事件/统计证据：`ScriptedTransport` 收到的 `ModelRequest` 输入（图像数量、JPEG SOF 尺寸、URL）、`round.assembled.degraded`、`intent.refused`、`frame.dropped`、ReadyStore `Stats`、kernel 状态/版本/配置以及设备 `CaptureRequest.roi`。

四个用例：

1. `combined_capture_edit_changes_the_next_request_and_invalidates_ready_blocks`：空载时一次 `set T2` 同时把 ROI 从全视口 64x48 改为 8,4,32x24、窗口从 `preroll_ms=200,fps=10` 改为 `preroll_ms=100,fps=10`、格式从 `["raw"]` 改为 `["raw","flow"]`、预算 `max_images=2`。下一份真实请求从 1 张 64x48 变为 2 张 32x24；设备收到新 ROI 的捕获请求；版本从 1 升到 2；ReadyStore 旧版本块被失效（`invalidated` 增长）且新版本存有 raw/flow 两个块；`round.assembled.degraded` 为空（预算被满足）。
2. `in_flight_round_keeps_the_old_snapshot_and_the_next_round_uses_the_edit`：T2 第 1 轮用 500ms 的 `ScriptedTransport` `Wait` 保持在途，期间经 T1 的 `tg set` 修改 ROI/窗口。编辑被接受但 kernel 状态为 `Draining`、有效配置仍为版本 1 且 ROI 仍为全视口；旧请求内容不变、期间没有启动新轮；旧轮结束后版本变为 2、状态回到 `Running`；下一份真实请求为 48x32 的新 ROI，设备收到对应捕获请求。排空等待期间旧版本 ReadyBlock 随编辑失效（`blocks==0`），但已进入旧轮的请求不受影响。
3. `illegal_reserved_unauthorized_and_stale_edits_are_refused_atomically`：依次验证 (a) 非法 ROI（`w=0`）被校验拒绝；(b) 保留 Feed id `4294967294` 被拒绝；(c) T3 缺少 `write:capture` 时合法 ROI 编辑被拒（仍产生 T3 自己的模型请求）；(d) 合法 ROI 编辑成功到版本 2；(e) 携带过期 `v:1` 的编辑被拒。每个拒绝后 `kernel.config(T2)` 序列化结果与版本不变，拒绝事件在总线上；之后第 2 轮请求只反映被接受的 ROI 编辑（32x24、1 张 raw），非法/越权/过期补丁均未生效。
4. `budget_tightening_truncates_and_the_zero_lower_bound_is_refused`：初始 `raw+flow` 无预算上限时第 1 轮请求 2 张 64x48；把 `max_images` 收紧为 1 后第 2 轮请求 1 张，`round.assembled.degraded` 报告 `the capture budget dropped 1 oldest unpinned image(s)`；再把 `max_bytes` 收紧为 1 后第 3 轮请求 0 张（保留文本观测），`degraded` 报告 `the capture budget dropped 2 oldest unpinned image(s)`；`max_images=0` 违反契约下界 `>= 1`，整条编辑被拒且版本、预算配置与后续第 4 轮请求（0 张、同样的 2 张丢弃原因）不变。

与既有覆盖的差异：`kernel/tests/kernel_contract.rs` 在 kernel 层验证 hot/drain 快照与版本；`host_preroll.rs`/`media_ready.rs` 验证真实预卷与 ReadyStore 失效；`host_llm.rs`/`request_cache.rs`/`verify_stream.rs`/`verify_video.rs` 在组装层验证预算丢弃；`change_watch.rs`/`trigger_wiring.rs` 覆盖其它 `tg` 生命周期路径。上述测试都没有把真实的 `tg set` 管理入口、真实预卷/编码/ReadyStore、真实设备 ROI 上报和 `ScriptedTransport` 收到的下一份真实 `ModelRequest` 串成一个采集配置热编辑回归。本文件补上了这条端到端链，并保留在途轮 drain 与批量拒绝原子性的对照。

## 行为观察与残余风险

- 在途轮已有请求后做 `drain` 编辑，编辑先被挂起（`pending`），Host 仍在接受时排空配置队列并对旧版本做 ReadyStore 版本失效；已取块的旧轮继续使用自己的 `PreparedBlock`/请求，且不会用新配置再发请求。测试用状态、版本、配置和请求内容固定了这一顺序，但它是实现细节，契约只要求“在途轮保留快照、排空后生效”。
- 预算拒绝语义沿用既有实现：`max_bytes` 比较的是图像 URL 字节而非解码像素；当所有图像被丢弃后 `max_bytes` 下界不会被报告为“无法满足”，只有 pinned 图像无法压缩时才会出现 `cannot be met ... pinned` 文本。本测试只覆盖真实采集图（未 pin）的丢弃与 `max_images=0` 的契约下界拒绝，没有在真实采集路径构造 pinned view 图像。
- 未单独热编辑 `capture.budget.max_tokens`/`capture.feeds[*].max_bytes`/`max_frames`/quality/detail；这些字段的校验与组装语义由现有 `contract_delta.rs`/`host_llm.rs`/`request_cache.rs` 覆盖。本次重点为任务指定的 ROI、帧窗/fps、formats 与图像数/字节预算。
- 测试使用注入的 `ManualClock` 和小尺寸合成帧（64x48、32x24、48x32），不启动 Chrome/adapter；真实浏览器像素与设备时钟边界不在本检查点范围。设备泵与编码池依赖短 `thread::sleep` 等待，但所有断言基于请求/事件/统计而非墙钟阈值，既有夹具采用同一模式。
- 未覆盖多个在途轮并存、两次连续挂起的 drain 编辑、在 `frame_change`/view 模式下编辑采集字段。这些场景仍由 kernel 的 `Plan::Park`/版本替换与 `request_cache`/`active_vision` 等既有测试约束；如后续发现 `host/mod.rs` 或热点文件需要改动，应先以本回归作为行为基线。

## 实跑命令与结果

环境：Windows，worktree `HyperReactor-aux/worktrees/public-dynamic-edit`，基提交 `24e3dfe`；`CARGO_TARGET_DIR=D:\DSHD\workspace\HyperReact\HyperReactor-aux\targets\public-dynamic-edit`。

- `cargo test --locked --offline --all-features --manifest-path kernel/Cargo.toml --test dynamic_capture_edit -- --test-threads=1`：`4 passed; 0 failed`。
- `cargo check --locked --all-features --all-targets`（在 `kernel` 目录运行）：退出码 0（`Finished dev profile`；仅有既有未使用导入/可变警告，无错误）。
- `cargo check -p hyperreactor-kernel --no-default-features`（在 `kernel` 目录运行）：退出码 0（`Finished dev profile`，1 个既有 `unused_mut` 警告）。
- `git diff --check`：无输出，退出码 0。

## 未跑项与原因

- 未运行 `npm test`/`npm run test:browser`：本变更没有修改 Node/browser 代码，且任务要求的 Rust 全套检查在离线环境完成；浏览器真实链路不在本检查点范围。
- 未运行 `--release` 全套测试：本次只新增集成测试，未改运行时路径，聚焦回归与全量编译检查已覆盖。

## 文件与回退

新增：
- `kernel/tests/dynamic_capture_edit.rs`
- `docs/checkpoints/2026-12-30-dynamic-capture-edit.md`

无产品源码修改，无规范/契约文档修改；回退只需删除上述两个新增文件（或 revert 本次提交）。
