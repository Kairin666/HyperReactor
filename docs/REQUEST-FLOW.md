# 一次请求：从事件到回执

本文按实际发生顺序列出一次本地浏览器模型轮的事件名，包括一次被拒绝的点击。事件名与字段取自 `kernel/tests/fixtures/chrome.rs` 的两个用例（本地页面、已安装 Chrome、本地脚本化 HTTP 模型，不访问外部供应商）：

- `receipt_and_next_frame_agree`：模型点击蓝色按钮，设备回执成功，下一帧变绿。
- `unidentified_click_is_denied_and_pixels_stay_blue`：点击没有元素标识，被 `S23 unidentified_target` 拒绝，设备没有收到动作，页面保持蓝色。

字段语义见 [OBSERVABILITY.md](OBSERVABILITY.md)；事件发点在 `kernel/src/host/mod.rs`、`kernel/src/host/llm.rs` 与 `kernel/src/host/device_bridge.rs`。JSONL 与面板读取同一份事件。

## 成功：点击进入下一帧

```mermaid
sequenceDiagram
    participant P as 本地页面 + 适配器
    participant H as Host / DeviceBridge
    participant K as 内核轮次
    participant M as 本地脚本模型

    Note over P,H: 轮次前的预卷采集
    P->>H: 采集回执 → frame.captured → frame.selected
    K->>K: trigger.fired → round.started → trigger.tick
    K->>K: round.assembled（blocks、media、input_tokens）
    K->>M: HTTP 请求（真实序列化载荷）
    M-->>K: 流式响应 → round.first_token
    M-->>K: tool_call click{x:96, y:80}
    K->>K: effect.queued{effect_id:1, op:"click", seq:1, resources:["hid"]}
    K->>H: effect.dispatched{effect_id:1, ticket:6}
    K->>K: round.first_action
    H->>P: act click（视口 CSS 像素）
    P-->>H: applied 回执
    H-->>K: effect.applied{effect_id:1, ticket:6}
    K->>K: round.committed{effects:1, effect_ledger{queued:1,dispatched:1,applied:1,rejected:0,uncertain:0}}
    K->>K: round.timeline → round.finished{outcome:"Continued"}
```

事件流中的顺序（省略启动的 `grant.changed` 与第二次周期触发后的重复轮）：

1. `host.started` → `trigger.created`
2. `frame.captured`（预卷两帧）→ `frame.selected`
3. `trigger.fired` → `round.started` → `trigger.tick`
4. `round.assembled`：请求已组装，带 `input_tokens`、`media`（`planned`、`filled`、`complete`、`frame_times_us`、`ready_hits` 等）
5. 模型流开始：`round.first_token`
6. 模型调用 `click`：`effect.queued` → `effect.dispatched` → `round.first_action` → `effect.applied`（设备回执）
7. `round.committed`（`effects:1`，`effect_ledger` 中 `applied:1`）→ `round.timeline` → `round.finished{outcome:"Continued"}`
8. 同一周期触发器的下一轮重新预卷、请求新画面；退出时 `trigger.state_changed` → `trigger.finished` → `host.stopped{drained:true, exit_code:0}`

`effect.applied` 里的 `ticket` 与适配器回执对应；下一轮 `round.assembled.media` 的 `frame_ids` 与 `frame_times_us` 是新画面确实送达下一请求的证据。

## 拒绝：没有元素标识的点击

```mermaid
sequenceDiagram
    participant P as 本地页面 + 适配器
    participant H as Host / DeviceBridge
    participant K as 内核轮次
    participant M as 本地脚本模型

    K->>K: round.assembled → round.first_token
    M-->>K: tool_call click{x:96, y:80}（无 element）
    K->>K: effect.queued{effect_id:1, op:"click", seq:1, resources:["hid"]}
    K->>K: effect.rejected{effect_id:1, op:"click", rule:"S23", rule_name:"unidentified_target", reason:"effect names no element"}
    Note over H,P: 没有 effect.dispatched / effect.applied，设备没有收到 act，页面保持蓝色
    K->>K: round.committed{effects:1, effect_ledger{queued:1,dispatched:1,applied:0,rejected:1,uncertain:0}}
    K->>K: round.timeline → round.finished{outcome:"Continued"}
```

与成功路径的差异：

- `effect.rejected` 代替 `effect.dispatched` / `round.first_action` / `effect.applied`，没有设备动作。
- `round.committed.effect_ledger` 为 `{queued:1, dispatched:1, applied:0, rejected:1, uncertain:0}`，`applied` 为 0；`round.finished` 重复同一快照。
- 用例随后读取下一帧像素，确认仍是蓝色；拒绝不是仅靠事件声明，而是由页面结果复核。

## 复核命令

```sh
cargo test --offline --locked --release --all-features --manifest-path kernel/Cargo.toml \
  --test acceptance_strict receipt_and_next_frame_agree -- --ignored --nocapture --test-threads=1
cargo test --offline --locked --release --all-features --manifest-path kernel/Cargo.toml \
  --test acceptance_strict unidentified_click_is_denied_and_pixels_stay_blue -- --ignored --nocapture --test-threads=1
```

两个用例都需要已安装 Chrome 与仓库根的 `npm ci` 依赖；证据写入 `kernel/target/w9-acceptance/`，其中 `config.json` 记录实际配置，`events.pretty.json` 与 `summary.json` 记录事件与退出结果。
