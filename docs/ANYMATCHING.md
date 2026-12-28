# AnyMatching 动态目标集合

本文说明 `kernel/src/targets.rs` 里动态 AnyMatching 的语义：集合成员如何在拿到资源时重新求值、成员身份规则、逻辑任务键、预留状态机、不确定回执的处置，以及账本上限。实现与测试见 `kernel/src/targets.rs`、`kernel/tests/anymatching.rs`。

## 1. 两种集合与入口

| 集合 | 构造 | 成员来源 | 去重 | 消费 |
|---|---|---|---|---|
| 已发布集合（旧） | `TargetSet::new(region, max_age_us)` | 宿主 `publish` 的快照 | 集合内一份账本 | 设备回执成功即消费 |
| 动态集合（新） | `TargetSet::with_source(region, max_age_us, source, limits)` | `CandidateSource` 的最新观测 | 按逻辑任务键 | 设备报告成功且宿主确认成功才消费 |

两种集合的入口互不通用：

- 旧入口 `Kernel::program_any_click` 只服务已发布集合，行为不变。
- 新入口 `Kernel::program_any_click_dynamic(turn, &grant, task, now, check) -> Result<Stream, Turn>` 只服务动态集合。前置条件、晚绑定和最终验证与旧入口相同：目标必须是 Program 或 Function，调用方需要 `VIEW | RUN | HID`，授权必须属于 `turn.source`。授权上没有任务键时两个入口都拒绝。
- `TargetSet::grant_where(owner, filter)` 在同一账本上签发带有每次选择过滤器的授权：`filter(Candidate, version)` 在预约时对当前观测的每个可见未阻塞成员求值，`version` 是该观测版本；提交前对最新观测再做一次。`AnyMatching::scoped(task)` 保留过滤器。`grant` 等价于不加限制。各授权仍按 `TaskKey` 共享同一账本，过滤器不会创建派生账本，也不会改写共享观测。
- 动态集合上的 `publish` 返回 `false`。`with_source` 在任一上限为 0 时返回 `None`。
- 多个内核共享同一集合时，宿主必须让它们使用同一个单调时钟、看到同一个场景，并且不把同一个 `TaskKey` 用于逻辑上不同的任务。

## 2. 集合语义

**来源。** `CandidateSource::observe(now) -> Option<Observation>` 给出当前成员及其身份、位置、可见性。闭包 `Fn(u64) -> Option<Observation> + Send + Sync` 可以直接作为来源。`Observation` 含 `scene`、`version`、`captured_us` 和按偏好顺序排列的 `members`。`observe` 在集合锁内被调用：必须短、不阻塞、不采集画面、不做推理，也不得回调集合本身。来源应当返回最近一次已经取到的观测，而不是在调用里现取。

**预留时重新求值。** 每次预留都重新调用来源，用当前成员替换最近一次快照，再从当前成员里选。因此排队时还在的成员可能在拿到指针时已经消失，排队时没有的成员可能被选中。`TargetSet::refresh(now)` 让宿主在两次预留之间主动求值；`TargetSet::snapshot()` 返回最近一次被接受的观测。

**校验。** 下列任一条不满足，本次不预留，上一份快照保持不变：

- 成员不超过 256 个，身份在一次观测内不重复；
- 每个成员都在授权区域内，且 `id.namespace` 等于 `scene.namespace`；
- `version` 不为 0 且不回退（跨场景也不回退），`captured_us` 不回退；
- 重复的 `version` 必须带来完全相同的观测。

**时效。** `now - captured_us > max_age_us`，或 `captured_us` 在 `now` 之后，都不预留。

**选择。** 取来源顺序里第一个可见且未被阻塞的成员。不可见（被遮挡等）的成员仍然算在场，保持身份连续，只是不参与选择。

**提交前最终验证。** 设备启动前再求值一次：成员仍存在、仍可见、位置未变、场景未变，否则本轮放弃，预留随之释放。宿主的 `check(candidate, version)` 在取锁之前调用，`version` 是预留时的观测版本。预留自建立起超过 `lease_ttl_us` 仍未启动的，不再启动。

## 3. 身份规则

成员身份是 `tracking::Identity`：命名空间（页面或应用实例）、对象号、代次。

- **同一成员。** 身份出现在上一份快照里，就仍是同一成员，即使它移动过或暂时不可见。页面复用同一个 DOM 对象时，已消费的成员不会被再次操作。
- **新成员。** 身份不在上一份快照里，就是新成员：要么是新出现的对象，要么是间隔之后回来的对象号。
- **对象号复用必须换代。** 没有换代而在间隔之后回来的对象号，视为不同成员：所有任务键下该身份的已消费记录被清除，它可以再次被选中。隔离中和在途的身份不清除，继续阻塞，直到宿主处置。
- **场景。** `Scene { namespace, epoch }` 的任一部分变化即集合重置：快照和全部任务键账本（已消费与隔离）清空。跨场景不共享去重。旧场景的预留记录保留到回执或超时，但不阻塞新场景；它们的回执返回 `Disposition::Stale`，超时计入 `Swept.stale`，都不写入当前账本。

**恢复围栏例外。** 从 checkpoint 恢复的已消费/隔离围栏（以及被转换为隔离的未决预留）不属于当前场景账本：首次或新的 `Scene` 观测、`seal_scene`、对象号重现的空档、空闲 TTL 和任务键淘汰都不会清除它们，只有显式 operator 处置才改变（见第 9 节）。它们仍计入同一 `consumed_limit`、`quarantine_limit` 和 `task_limit`。

**边界。** 集合只能看到自己求值过的观测。成员在两次求值之间消失又回来、而宿主没有调用 `refresh`，集合看不到间隔，按同一成员处理。宿主应在每次场景或 DOM 变化时调用 `refresh`。同理，两次求值之间发生的对象替换（没有观察到间隔）无法识别，宿主必须按约定换代。

## 4. 逻辑任务键

`TaskKey { scope, id }` 由调用方给出。作用域是“同一集合、同一场景、同一 `scope`”：相同键的多个 Trigger、多轮、多个内核共享一份去重账本；`id` 相同但 `scope` 不同，或 `scope` 相同但 `id` 不同，互不影响。不同任务键可以同时持有同一成员，宿主不应让两个逻辑任务并发操作同一成员。

普通运行键的寿命有四种结束方式：

| 方式 | 接口 | 效果 |
|---|---|---|
| 成功确认 | `confirm_task(task, now)` | 释放键。清空已消费 |
| 显式释放 | `release_task(task, now)` | 清空已消费和隔离 |
| 空闲 TTL | `task_ttl_us` 内没有新的预留或消费，且没有在途和隔离成员 | 清空已消费 |
| 场景重置 | 来源报告新的 `Scene` | 清空全部任务键 |

从 checkpoint 恢复的围栏是上表的例外：`confirm`、`release`、`resolve_quarantine` 是唯一改变路径（`Consumed` 解析出的已消费仍保持 recovered 标记）；场景重置、空闲 TTL、对象号重现和任务键淘汰都不清除。只有全部为已消费的恢复键可以 `confirm`；含恢复隔离的键必须先逐个 `resolve_quarantine` 或整键 `release`。

**跨 Scene 的 operator `InFlight` 门（N1）。** 场景切换/封存后，旧 Scene 的 reservation 仍保留到回执或超时（按 `Stale` 结算，不入新 Scene 隔离）。`DynamicState::confirm`/`release_if_idle`（Host operator `confirm`/`release` 与 `TargetSet::confirm_task` 的门）在到期检查后统计该 TaskKey 在**所有 Scene** 的存活 reservation：旧 Scene 在途预留仍使 confirm/release 返回/表现为 `InFlight`，不会清除 sticky recovered consumed/quarantined。`LedgerStats.held` / `Host::any_task_stats(task).held` 仍只统计当前 active Scene（用于新 Scene 的 reserve/quarantine capacity，既有“旧 Scene 结算为 Stale 且当前 `held=0`”的语义不变）；`Host::any_task_in_flight(task)` 与 operator HTTP `stats.held` 是跨所有 Scene 的存活数。只有旧 Scene reservation 按回执或超时结算为 `Stale` 后，显式 operator `confirm`/`release` 才能清 recovered 围栏。

`confirm_task` 在两种情况下返回 `false`：键有在途（**任意 Scene** 尚未结算的 reservation，包括旧 Scene 保留到回执/超时的）或隔离成员；键里没有可释放的内容（已消费和隔离都是空的，例如唯一一次预留以失败回执结束）。宿主无法从返回值区分这两种情况；需要时先调用 `ledger_stats(task)`（`held` 仅当前 Scene）或 `Host::any_task_in_flight(task)`（所有 Scene 的 operator 门口径）。

在途预留不受键释放影响：它们继续阻塞，直到回执或超时。隔离成员在宿主处置前一直保留，因此有隔离成员的键不会被空闲 TTL 回收，也不会被淘汰；泄漏的隔离会一直占住一个 `task_limit` 槽位，槽位占满后集合对任何新任务键都不再预留。

## 5. 预留状态机

预留按轮次的 `Stream` 记账，`TargetSet::reservation(stream)` 可查。

```
Reserved ──设备未启动即放弃──▶ 释放
Reserved ──设备接受启动──▶ Started
Started  ──内核 job_done──▶ Reported（记录设备报告的成功或失败）

Started / Reported ──receipt(Success) 且设备已报告成功──▶ 已消费
Started / Reported ──receipt(Success) 且设备未报告成功──▶ 隔离
Started / Reported ──receipt(Failure)──────────────────▶ 释放
Started / Reported ──receipt(Uncertain)────────────────▶ 隔离

超时：Reserved → 释放；Reported（设备报告失败）→ 释放
      Started → 隔离；Reported（设备报告成功）→ 隔离

隔离 ──resolve_quarantine(Consumed)──▶ 已消费
隔离 ──resolve_quarantine(Released)──▶ 释放
```

**确认后消费。** 内核的 `job_done(ticket, success, now)` 只是设备报告：动态账本把它记为 `Reported`，既不消费也不释放。消费、释放、隔离只由宿主的三向回执 `TargetSet::receipt(stream, Receipt::{Success, Failure, Uncertain}, now)` 决定。原因是内核的布尔回执无法表达“不确定”，先自动处置再补回执会让不确定的动作被重放。

`Receipt::Success` 只有在设备已经报告成功时才消费。设备报告失败或尚未报告时，`Success` 回执不能消费，成员进入隔离（原因 `SuccessWithoutDeviceSuccess`），由宿主随后用 `resolve_quarantine` 处置。正常顺序是先 `job_done` 再回执。

回执返回 `Disposition`：已处置或从未预留的得到 `Unknown`；属于旧场景的得到 `Stale`。宿主工具层按 `Stream` 记住签发租约的集合与任务，只向该实例传递一次回执；`Unknown`/`Stale` 或未知 stream 不会被报告为已结算。

**超时。** 预留自建立起 `lease_ttl_us` 内没有被回执处置即超时。效果不可能发生过的预留被释放；效果可能发生过的预留进入隔离。`lease_ttl_us` 必须覆盖设备动作加上宿主的业务确认窗口。设备已接受启动、但始终没有设备报告就被丢弃的预留同样进入隔离。回执到达时租约已经超时的，不再按回执处置，而是按超时规则处置。

**宿主调用顺序。**

```rust
fn run(
    kernel: &mut Kernel, turn: Turn, set: &TargetSet, owner: Handle, task: TaskKey, now: u64,
) -> Result<Stream, Turn> {
    let stream =
        kernel.program_any_click_dynamic(turn, &set.grant(owner), task, now, |_, _| true)?;
    // 拿到指针时才选成员。
    let (ticket, _) = kernel
        .dispatch_next(|| now, |_, _, _| Submission::InFlight)
        .unwrap()
        .unwrap();
    kernel.job_done(ticket, true, now).unwrap(); // 设备报告
    set.receipt(stream, Receipt::Success, now); // 宿主确认业务结果后三选一
    kernel.collect_program(stream, Decision::Renew).unwrap();
    Ok(stream)
}
```

**锁。** 设备路径一律用非阻塞锁：预留、提交、设备报告（`job_done` 触发的 `finish`）和租约丢弃都不等待账本。账本被别的内核占用时，预留和提交使本轮失败；设备报告或丢弃拿不到锁时，预留保持未确认并按超时规则处置，同时计入 `TargetSet::unconfirmed_leases()`。宿主侧的 `receipt`、`sweep`、`refresh` 等调用会等待账本。来源、`check`、适配器回调都不得回调集合。

## 6. 不确定回执的处置

`Receipt::Uncertain` 把成员放入该任务键的隔离区：

- 不自动重试：隔离中的成员在同一任务键下不再被预留；
- 不自动释放：超时、空闲 TTL、对象号复用都不会清除它；
- 记为待处置：`ledger_stats(task).quarantined` 计数，`quarantined(task)` 列出每个隔离成员的进入时间和原因，`resolve_quarantine` 之前一直保留。

`TargetSet::quarantined(task) -> Vec<QuarantinedMember>` 是只读枚举，按进入时间、再按身份排序，供面板和宿主处置使用。`QuarantinedMember` 含 `id`、`since_us` 和 `reason`：

| `QuarantineReason` | 进入隔离的原因 |
|---|---|
| `Uncertain` | 宿主回执 `Uncertain` |
| `SuccessWithoutDeviceSuccess` | 宿主回执 `Success`，但设备未报告成功 |
| `NoDeviceReport` | 设备已接受启动但始终没有报告（超时或租约被丢弃） |
| `Unconfirmed` | 设备报告成功，宿主在租约 TTL 内没有回执 |

宿主显式处置只有两条路：`resolve_quarantine(task, member, Resolution::Consumed | Released, now)`，或 `release_task`。前者表示宿主查明效果确实发生（消费）或确实没发生（释放）；后者表示整个任务键作废。普通运行隔离也会被场景重置清空，因为那是另一个场景的成员；从 checkpoint 恢复的隔离围栏是例外：重开后的首个 `Scene`、场景切换、对象号重现、空闲 TTL 与任务淘汰都不会清除它，必须经新 Host 重新授权的 operator 显式 `resolve_quarantine(Consumed|Released)`、`confirm`（仅无隔离时）或 `release`。恢复不自动 confirm/release，也不重放。

## 7. 账本上限与回收

`LedgerLimits` 的每一项都必须大于 0。

| 上限 | 默认 | 范围 | 到达上限时 |
|---|---|---|---|
| `consumed_limit` | 4096 | 每任务键 | 再消费时忘掉最早的一条；被忘掉的成员可以再次被选中。恢复围栏优先保留：先回收普通已消费项；全部为恢复围栏且已满时不再预留新租约（fail-closed），直到 operator 确认/释放，或显式 `resolve_quarantine(Consumed)` 才允许回收最早恢复项腾位；容量上限不因恢复提高 |
| `quarantine_limit` | 64 | 每任务键 | 隔离数加在途预留数达到上限后不再预留，直到宿主处置。恢复隔离与由未决租约转换的隔离同样计数 |
| `task_limit` | 64 | 每集合 | 淘汰没有隔离、没有恢复围栏和在途成员的键，按（最后活动时间，进入时间，`scope`，`id`）从小到大取第一个；没有可淘汰的键则不预留。恢复围栏键不会被淘汰，满限时继续占槽 |
| `lease_ttl_us` | 由宿主给出 | 每预留 | 见第 5 节 |
| `task_ttl_us` | 由宿主给出 | 每任务键 | 见第 4 节 |

预留记录在回执或超时后移除；空的任务键账本在没有在途预留后被回收。`TargetSet::sweep(now)` 主动执行一次超时与回收，返回本次释放、隔离、丢弃的旧场景预留和回收的任务键数量（`Swept { released, quarantined, stale, tasks }`）；每次预留、回执和上述宿主调用也会先执行一次。恢复围栏账本不会因空闲而回收；只有恢复已消费项（没有恢复隔离）会参与空闲 TTL 唤醒，且 TTL 只回收同键的普通已消费项。

## 8. 限制

- 间隔可见性依赖宿主及时 `refresh`（第 3 节）。
- 已消费按成员实例记账：间隔之后回来的同一身份是不同成员。
- 空闲 TTL 到期后，同一任务键可以再次操作此前已消费的成员；宿主应把 TTL 设得比预期轮次间隔长，并让确认窗口短于 TTL。
- 设备适配器、真实页面和 `tools.rs` 的回执模型没有改动：内核仍然只有布尔回执，不确定状态由宿主通过 `receipt` 表达。
- 恢复围栏只覆盖 Host 唯一的动态账本（`HostCheckpoint.host.any_fences`）；已发布集合（`TargetSet::new`）不持久化。恢复已消费/隔离项占用与普通项相同的上限；满 `consumed_limit` 且全部已消费项都是恢复围栏时，同一任务键的新预留会被拒绝直到 operator 确认/释放（普通项仍按容量规则回收，不挤掉恢复项）；显式 `resolve_quarantine(Consumed)` 需要容量时可回收最早恢复项。容量上限不因恢复提高。

## 9. 生产 Host 接线

生产 `Host` 只用 `ToolState` 持有的同一个动态 `TargetSet`，由 `kernel/src/host/any_lifecycle.rs` 接线：

- **刷新与真实场景封存。** 每个 `Host::step` 开始先对账本 `refresh(now)`；正式候选回复被 `ingest_candidates` 接受并发布后立即刷新（这样两次发布之间的消失/重现会被当作 gap）。真实 `BridgeEvent::Scene/Event` 使 epoch 改变时，`on_scene_changed` 先撤回候选，再通过 `TargetSet::seal_scene(now)` 在同一账本锁内清空 snapshot/tasks 并把 active scene 置空：旧在途预留仍保留到回执或超时，却按 `Stale`（`Swept::stale`）结算，不写 quarantine、不发隔离事件；source 为 `None` 的新候选空窗因此不会把旧场景到期误报成隔离，旧任务/隔离也不占新场景槽位。同 epoch 的 viewport/DPR 变化不封存，仍保留任务账本。下一次新 `Scene` 观测到达后再按库的正常场景规则重置；封存或新 `Scene` 观察清空旧任务时一并作废旧任务账本已入队的隔离通知，因此直接注入/兼容路径即使在同一 `refresh` 先到期入队、再被新 Scene 清 tasks，也不会广播账本中已不存在的隔离项。正常释放/解析所需通知不受影响。
- **到点清扫与到期优先。** 每个 `Host::step` 在刷新后 `sweep(now)`；`Host::next_wake_us` 通过 `TargetSet::next_deadline_us(now)` 合并最早的租约到期和空闲已消费任务的 TTL 截止时刻，因此没有新的工具调用或设备回执时，宿主也会在租约到期醒来并执行隔离。隔离项不参与到期唤醒，直到显式处置或场景重置。回执、刷新与所有 operator 请求都先在同一账本锁内应用 `expire(now)` 再决定：到期先于 operator，`release` 吸收本次到期隔离项时仍先发 `tool.quarantined`，`resolve` 返回同锁捕获的原隔离项原因/时间；`Released` 移除最后未决项后立即重跑 TTL/reap，已到期的 consumed 不会留下滞后统计或唤醒。
- **确认与释放由显式操作者驱动。** 宿主不会在成功回执后自动调用 `confirm_task`：成功只消费成员；同任务键继续保持去重。可信嵌入方先 `Host::authorize_any_task_operator(actor)` 获取只属于该 `Host` 的 `AnyTaskOperator`（可用 `revoke_any_task_operator` 撤销），再调用 `Host::any_task_confirm` / `Host::any_task_release` / `Host::any_task_resolve_quarantine`。这些能力只在本 Host 有效，不是模型工具；live `hr-host` 需要显式三选项 opt-in 才启动受鉴权的本机 operator 端点（`docs/OPERATOR-CONTROL.md`），默认不监听、不授权、不新增路由，且不能经面板 `/estop` 触达。`confirm` 需无在途/隔离项（在途指该键在任意 Scene 的未结算 reservation；旧 Scene 在途仍优先返回 `InFlight`），成功后清空已消费（之后同键的新调用是新逻辑任务）；`release` 在同一锁内检查所有 Scene 均无活预留（有则 `InFlight`，不执行整键释放；到期项仍照常先入隔离并由事件报告），然后清空已消费与隔离；`resolve_quarantine` 把某隔离成员记为 `Consumed`（继续去重）或 `Released`（下一次显式调用可重选，解析本身不重放）。库的原始 `release_task` 仍保留原语义；Host 的更强门禁使用宿主内部原子方法。
- **增量观察与审计。** `Host::any_task_stats`、`Host::any_task_quarantined`、`Host::any_quarantined` 提供有界统计/只读枚举；`Host::any_task_in_flight(task)` 提供该键跨所有 Scene 的已登记未结算 reservation 数，operator `confirm`/`release` 的 `InFlight` 门与 operator HTTP `stats.held` 使用它，而 `LedgerStats.held` 保持当前 active Scene 口径。隔离转移在同一锁内进入有界 FIFO，Host 只取新增通知，成本与新增数 K 成正比，不随常驻隔离 Q 做快照差集或重复扫描。新隔离项通过 `tool.quarantined` 观察；原因使用专用闭集字段 `quarantine_reason`，缺省 `reason` 自由文本通道；投影时即按四值闭集归一（合法值保留，非法/非字符串省略不落盘），`AuditIndex`/durable journal 因而保留四种合法原因精确值并把 `tool.quarantined` 计入 failure。这里只声明 O(K) 的通知结构，不外推墙钟性能证明。显式动作成功分别发 `tool.task_confirmed`、`tool.task_released`、`tool.quarantine_resolved`，包含 actor、任务/成员结构化标识、原因/处置和进入时间；拒绝不伪造成功事件。字段与拒绝枚举见 `docs/HOST.md` 第 7 节。
- **跨重启恢复围栏（checkpoint）。** `HostCheckpoint` 增加可选字段 `any_fences`（格式 `version=1`；旧 checkpoint 无字段等价空围栏，字段为空时省略以保持旧形态）。快照只保存有界数值数据：`TaskKey` 的 `[scope,id]` 哈希、`Identity` 的 `[namespace,object,generation]`、有序已消费身份、隔离项 `member/reason/since_us`、任务 `last_active_us`、未决租约 `task/member/expires_us` 与 `captured_us`；不保存任务原文、候选标签/坐标、帧或像素。`consumed` 保持 consumed，`quarantine` 保持原 reason/since；checkpoint 时仍 in-flight/pending（`Reserved/Started/Reported`，即使设备报告成功）而没有已证实 applied 宿主回执的租约，恢复时一律成为 reason=`Uncertain`、since=`captured_us` 的隔离围栏：不重建 lease、不重选、不重放，也不当作 Released。恢复条目是 sticky recovered fence：首次/新的 Scene 观测、`seal_scene`、对象号重现、空闲 TTL、任务淘汰以及再次 checkpoint 都不清除；无新授权 operator 时持续 fail-closed（含隔离时 `confirm` 返回 `Quarantined`，整键 `release` 仅显式调用清空，`resolve_quarantine(Consumed)` 的结果仍是 recovered consumed）。operator 能力不随 checkpoint 持久化，旧 `AnyTaskOperator` 在新 Host 返回 `Unauthorized`。operator `confirm`/`release` 的 `InFlight` 门覆盖所有 Scene 的存活 reservation，所以恢复围栏在旧 Scene 在途预留未结算时不会被提前清除，直到其回执/超时按 `Stale` 结算。恢复不重发 `tool.quarantined`；通过 `any_task_stats`/`any_task_quarantined`/`any_quarantined` 与 `RecoveryReport.restored_any_{tasks,consumed,quarantined,pending}` 查看。格式在 `decode_envelope` 与 `restore_on_start` 两处校验，live 上限在 `TargetSet::checkpoint_restore` 再校验：未知 `version`、重复 task/member/pending、空任务条目、任务数>64、每任务 consumed>4096、每任务 quarantine+pending 去重后>64、pending>4096、快照序列化>20MiB 或超过 live `LedgerLimits` 都使 `Host::try_new` 与只读 `--recovery-check` 安全拒绝、不改写旧 checkpoint；绝不截断或静默丢 guard；导出时若运行时状态超过这些格式边界（例如大量跨场景未决租约），`build_payload` 返回错误并使本次 checkpoint 失败（Host fail-stop），不会写出截断快照。整个 checkpoint 仍受全局 32MiB 上限约束；快照存在时旧版读取器会因 `deny_unknown_fields` 拒绝新 checkpoint。`TargetSet::checkpoint_export(captured_us)` / `checkpoint_restore(&AnyFenceCheckpoint)` 是同一纯数据边界的库内入口。
