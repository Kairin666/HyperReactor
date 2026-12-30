# 2026-12-30 · 冷启动与超期可复现矩阵

[基准文档](../COLD-START-MATRIX.md) · [测试入口](../TESTING.md#cold-start-matrix) · [路线图](../../ROADMAP.md#portability-and-performance) · [贡献者入门](../../CONTRIBUTING.md#starter-tasks)

本次为 ROADMAP “Characterize cold start” 和贡献者 starter task 增加一个可离线实跑的统一矩阵。基线为 `24e3dfe`，分支 `bench/cold-start-matrix-20261230`，只新增四个文件，不修改既有测试、生产源码、Cargo 配置或任何开放 PR 文件。

## 交付内容

- [`kernel/examples/cold_start_matrix.rs`](../../kernel/examples/cold_start_matrix.rs)：11 个工况的统一运行器。每个样本新建真实 `Host`，注入 `ManualClock`，使用 `RecordingDevice`（薄包装只用于脚本化采集时间/暂存回执）与真实 `ScriptedTransport`；通过 `Host::step`、`Host::deliver`、`Host::poll_device`、`Host::next_wake_us` 驱动。参数为 `--samples N --warmup M --jsonl PATH --summary PATH`，拒绝 0、非法值、溢出、重复/未知参数。输出行 schema `cold-start-matrix-row-v1`，汇总 schema `cold-start-matrix-summary-v1`，分位为最近秩并记录每个指标的 `n` 与 `unit/denominator`。
- [`kernel/tests/cold_start_matrix.rs`](../../kernel/tests/cold_start_matrix.rs)：独立集成测试，直接断言 11 个工况的真实结果与边界，并回归参数解析（0/负数/溢出/重复/缺失）、最近秩分位（含 P99.9 与空集）以及行/汇总 JSON schema。
- [`docs/COLD-START-MATRIX.md`](../COLD-START-MATRIX.md)：命令、工况表、字段表、时钟源/负载/样本量、冷/热分位与失败数、测试诊断性质与未覆盖项。
- 本 checkpoint：实现、反例/边界与证据。

## 工况与验证到的真实边界

| 工况 | 真实 Host 结果（测试与 200 样本实跑均逐样本断言通过） |
| --- | --- |
| `cold_overdue_hold_snapshot` | `clock_start_us=6000000`，periodic 模型 Trigger `first_ms=100`，`due_at=100000`（已到期）；等待期间 `next_wake_us=7000000`，第 25 ms 前不触发；候选快照发布时刻 `candidate_published_us=6025000`，`trigger.fired` 同刻且 event seq 满足 `candidate.published < trigger.fired`；`effect.dispatched`/`round.committed=6025000`，一次点击 `(120,110)` 生效，无拒绝/中止。 |
| `cold_overdue_timeout_no_snapshot` | 同一到期 Trigger，`timeout_ms=200`，`next_wake_us=6200000`，精确在 `6200000` 释放；无快照发布；模型轮因没有快照在最终守卫被拒（`effect.rejected=6200000`，理由 `refused before dispatch: final guard did not hold...`），`candidate.rejected=1`，无 `round.aborted`。 |
| `capture_started_after_deadline` | due `11000000`；迟到采集 `started_us=11005000 > deadline`，产生 `FrameMissing`：第一次 `reason=capture started after the deadline` / `remedy=captured again for the deadline`，补采后第二次 `remedy=kept for the next round`；共 4 次采集、4 帧入库（2 帧有效 + 2 帧迟到保留），准备块含 2 帧与 1 个 `LateCapture` 缺失；due 轮先以 `NoObservation` 中止，之后块仍被准备；最新有效帧龄 `250000`。 |
| `capture_reply_late_same_tick` | 最后预卷回执报告 `started_us=11000001`，在 `11235042` 同刻被合入；该步直接 `RoundAborted`，理由 `input assembly failed: NoObservation { feed: Some(1) }`，无 `RoundAssembled`/`FrameSelected`、无 prepared image、`preroll.submitted()=0`、`image_url_calls()=0`；唯一轮在 `11235042` 中止。 |
| `late_capture_no_recapture_stopped` | `stop_firing` 后 `next_due_us` 为 `None`；迟到回执仍触发一次 `FrameMissing reason=capture started after the deadline`（初始 remedy 文案由槽位首次迟到决定），随后产生 `FrameMissing reason=the late instant was not captured again` / `remedy=kept for the next round`；没有再发采集，captures 保持 3；块含 2 帧与 1 个 `LateCapture`；due 轮中止一次。 |
| `dispatch_age_below` | 证据 `captured_us=t0=1200000`，块 `max_age_ms=400`，全局 validity `max_age_ms=500`；模型请求在 `t0` 交付，动作在 `1599999`（年龄 `399999`）到达并成功派发/应用/提交；`round.timeline` 中 `evidence_us=1200000`、`evidence_deadline_us=1600000`、`opportunity_us=1200000`，`stale_actions=0`。 |
| `dispatch_age_equal` | 动作在 `1600000`（年龄恰为 `400000`）到达；最终派发前被拒：`EffectRejected` 理由 `stale before dispatch: the effect missed its freshness window`，设备收不到动作；`stale_actions=1`；轮仍可提交但无效果。 |
| `dispatch_age_above` | 动作在 `1600001`（年龄 `400001`）到达；同样在最终派发前被拒，设备动作数为 0，`stale_actions=1`。 |
| `publish_age_below` | 视口采集 `started_us/finished_us=1000000`，`max_age_ms=500`；decode 入口 `1100000` 时时钟读到 `1499999`，发布年龄 `499999`，发布成功且 `vision.frame.age_us=499999`。 |
| `publish_age_equal` | 发布时时钟读到 `1500000`，年龄恰为 `500000`，仍发布成功并记录 `last_frame_age_us=500000`。 |
| `publish_age_above` | `max_age_ms=300`，发布时时钟读到 `1300001`，年龄 `300001`，被拒 `frame_expired`（`last_reject` 含 `300001 us old`），没有 `vision.frame`，`last_frame_age_us` 保持 `None`，没有创建/更新视图池。 |

边界差异是有意的：发布侧接受恰好等于 `max_age_ms` 的帧，最终派发侧把证据截止视为开区间，恰等即拒绝。

## 反例与实现要点

- **ScriptedTransport 线程与虚拟时钟竞争**：第一版在 `Host::deliver(t0)` 时直接使用 `ScriptedTransport`，脚本线程可能在 `deliver` 的同一次 `drive` 中被调度并送入动作事件，导致动作在 `t0` 以年龄 0 派发，根本到不了 `t+399999/400000/400001` 的最终门。不是修改生产代码，而是在示例中给真实 `ScriptedTransport` 套一层门控 `GatedTransport`：事件仍由 `ScriptedTransport` 产生并保留请求记录，但在动作虚拟时刻之前不转发；在 `action_at` 打开门再 `step`。这样消除了墙钟线程竞争，`round.timeline` 中的 `evidence_us=t0`、证据截止和最终派发事件都落在选定时刻。
- **无 sleep 驱动**：真实 `RecordingDevice` 在 `send` 时同步排队回执；示例在每次 `step(now)` 后调用同刻 `poll_device(now)`，利用 Host 已有的同刻重试路径把回执合入，并用 `yield_now` 让真实传输/编码线程推进，不使用睡眠等待。Host 自身既有的有界 readiness 等待不变。
- **同刻迟到回执不能补采**：`capture_reply_late_same_tick` 中迟到帧虽已入库（timeline 保留），但窗口在该时刻无法组成完整观测，所以必须 `RoundAborted(NoObservation)`；它没有伪造 `FrameSelected`，也没有生成 prepared image。`late_capture_no_recapture_stopped` 证明停止触发后 Host 不再发补救采集，只记录 `the late instant was not captured again` 并保留该 instant。
- **非零时钟的 hold 顺序**：`candidate.published` 与 `trigger.fired` 发生在同一 Host 微秒，但事件序列号先发布后触发；超时无快照路径则由 `next_wake_us` 给出 `clock_start + timeout_ms` 的边界唤醒，且在到期前没有任何 `trigger.fired`/`round.started`。
- **`completed` 与 `aborted` 并非互斥汇总**：`capture_started_after_deadline`/`late_capture_no_recapture_stopped` 的 due 轮以 `NoObservation` 中止，但迟到采集流程仍达成本工况目标（块带 `LateCapture` 缺失被准备），因此该行同时为 `completed=true, aborted=true`；`capture_reply_late_same_tick` 为 `completed=false, aborted=true`。文档已明确计数含义。

## 实跑证据

环境：Windows，`rustc 1.99.0` / `cargo 1.99.0`，worktree `public-cold-start`，`CARGO_TARGET_DIR` 指向 worktree 外专用构建目录，全部使用 `--locked --offline --all-features`。原始 JSONL/汇总只保存在本地构建目录，不纳入仓库。

1. `cargo test --locked --offline --all-features --manifest-path kernel/Cargo.toml --test cold_start_matrix`：`5 passed; 0 failed; 0 ignored`，耗时约 2.18 s。
2. `cargo run --locked --offline --all-features --manifest-path kernel/Cargo.toml --example cold_start_matrix -- --samples 200 --warmup 5 --jsonl ... --summary ...`：退出码 0；`rows=2255`（cold 55 / warm 2200），`failed=0`，`wall_elapsed_us=178238251`（178.5 s，外部秒表 178472 ms）；`completed=1435, aborted=615, rejected_runs=1435, rejected_events=3280`。逐工况计数、冷/热 P50/P95/P99/P99.9/max 与失败数见 [COLD-START-MATRIX.md](../COLD-START-MATRIX.md#recorded-200-sample-run)。
3. `cargo check --locked --offline --all-features --all-targets --manifest-path kernel/Cargo.toml`：退出码 0（34.02 s）。
4. `cargo check --locked --offline -p hyperreactor-kernel --no-default-features --manifest-path kernel/Cargo.toml`：退出码 0（13.89 s）。
5. `git diff --check`（含四个新增文件）：退出码 0，无空白/冲突标记问题。

## 未运行 / 未覆盖与残余风险

- 未运行每工况 10,000 样本：200 样本/工况的实跑已用约 178.5 s（平均约 79 ms/行，含每样本新建真实 Host、临时 SQLite 归档、设备泵与编码线程的启停）；11 工况 × 10,000 测量行约需 2.4 小时，不满足轻量前提，故未执行，也不给出在线 P99 结论。
- 未覆盖真实浏览器/Chrome 启动、真实网络和 Provider TTFT、真实模型账号、真实桌面输入、OS 进程启动、持久归档恢复、轻重混跑持续负载、长稳/内存/CPU、请求组装吞吐。这些在基准文档中逐项列出。
- `wall_us` 为墙钟诊断值，受机器负载与每样本临时归档/线程启停影响，偶有毫秒级离群；`steps` 是含同刻重试的操作计数，因真实工作线程调度会变化；Host 时钟量（`virtual_us`、`frame_age_us`）是固定边界常量，不是延迟分布。
- 测试通过 `#[path = "../examples/cold_start_matrix.rs"]` 复用示例模块，因此示例中的工况断言与集成测试共享实现；独立测试另行断言每个工况的具体事件值/原因，防止只依赖 `failed` 字段。Linux/macOS 未在本机实跑，跨平台只依赖 Rust/Windows 兼容 API；Windows 上 `cargo check` 只有仓库原有告警，无新增编译告警。

## 受益者与不变语义

受益者为需要在无浏览器、无网络、无模型账号条件下复现冷启动/超期边界的贡献者与维护者。生产源码、既有测试、Host 的触发/采集/发布/派发语义和配置默认值均未修改；所有样本来自真实 Host 事件与设备回执，没有用模拟结果替换或回退既有语义。
