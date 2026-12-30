# 模型传输层（T-M1）

本文对应 `docs/ARCHITECTURE.md` 第 8 节。实现位置：`kernel/src/transport/`；测试：`kernel/tests/transport.rs`；夹具：`kernel/tests/fixtures/sse/`；离线回放示例：`kernel/examples/transport_replay.rs`。

传输层只做四件事：构造请求、解析 SSE、把 Responses 事件映射成 `TransportEvent`、按请求取消并在同一主机上复用连接。协议解析成意图（Functions / Compact / Symbols → 动作）在 `host/`，不在本层。测试不发起任何网络请求。

## 1. 类型

```rust
pub struct ModelRequest { model, provider, input: Vec<Value>, tools: Option<Vec<Value>>,
                          tool_choice: Option<String>, effort: Option<String>,
                          max_output: Option<u32>, stream: bool }
pub enum TransportEvent { TextDelta(String), ItemAdded(Value), ItemDone(Value),
                         FunctionArgsDelta { call_id, delta },
                         FunctionArgsDone { call_id, name, arguments },
                         ReasoningDelta(String), Completed { usage: Option<Value> },
                         Failed { error: String }, Cancelled, Other { event: String, data: Value } }
pub trait ModelTransport { fn stream(&self, req: ModelRequest, cancel: CancelToken) -> Receiver<TransportEvent>; }
pub struct CancelToken { /* 请求 + 确认 */ }
```

- `call_id`、`name`、`arguments` 都是 `String`（`arguments` 是协议里的 JSON 字符串）。
- `stream()` 立即返回；阻塞的 HTTP 读写发生在传输层自己的工作线程上。
- 流以恰好一个终止事件结束（`Completed`、`Failed` 或 `Cancelled`），随后通道关闭。
- 取消的终止事件是 `TransportEvent::Cancelled`，不是失败。上游自己返回的 `{"type":"error","message":"cancelled"}` 仍然是 `Failed { error: "cancelled" }`；两者用 `is_cancelled()` 区分。

模块划分：`sse.rs`（纯解析）、`events.rs`（映射）、`request.rs`（请求体与供应端配置）、`pump.rs`（读 → 解析 → 映射，含取消/中断/超时）、`http.rs`（backend trait、lane、工作线程）、`ureq_backend.rs`（feature `ureq`）、`testing.rs`（脚本化传输与归档回放）。

HTTP 和路由发送前还会检查工具策略。若 `send_tools=false`，请求含非空可调用菜单或 `tool_choice=required`，发送方会明确拒绝，避免模型看不到工具却仍消耗一次请求。无工具文本和 `tool_choice=none` 不受影响。`build_body` 仅生成按预设过滤的 JSON，不能代替 `ModelTransport::check_request` 判断可发送性。HTTP 配置 `model.send_tools` 可以显式覆盖预设，建议只在已验证支持函数调用的端点启用。

## 2. 请求形状

`build_body(provider, request)` 供需要独立 JSON 值的调用方使用。它和正式 HTTP 请求都从 `checked_body` 取得同一份借用视图。宿主和路由预检只校验供应端、流式模式、模型、推理强度和输出上限，无须遍历图片、工具或历史。工作线程仍独立校验，获取 lane 后直接序列化，在等待响应前释放原请求。预热使用同一编码路径。**Phase20 本地候选（Phase17 编码体缓存 rebase 到当前 main）**为完全相同的共享槽 dispatch 引入有界（1条）不可变编码体复用；无图像/普通/字面量/混合非认证槽及任何不一致请求仍每次 fresh 编码。见 §2 末尾。“跨轮”这里仅指同一 transport 上多次 dispatch 的编码体，不是历史/供应商缓存。

| 请求体字段 | 来源 | 说明 |
|---|---|---|
| `model` | `request.model` | 必填 |
| `stream` | 固定 `true` | `request.stream == false` 会被拒绝 |
| `input` | `request.input` | Responses 项数组，原样发送 |
| `reasoning.effort` | `request.effort` | 缺省不带 `reasoning` |
| `max_output_tokens` | `request.max_output` | 缺省不带 |
| `tools` | `request.tools` | 仅当 `provider.send_tools` |
| `tool_choice` | `request.tool_choice` | 仅当 `provider.send_tools` |
| `instructions` | `request.instructions` | 缺省不带；Compact / Symbols 协议指令随请求发送 |

请求头：`Authorization: Bearer <构造参数>`、`Content-Type: application/json`，`Accept: text/event-stream` 仅当 `provider.accept_event_stream`。不跟随重定向。密钥只来自构造参数，不读环境变量。

供应端差异全部在 `ProviderConfig` 里，两个预置对应现有两条路径：

| 配置 | `deepseek_official()` | `opendesign_amr()` |
|---|---|---|
| 端点 | `https://api.deepseek.com/responses` | `https://amr-link.open-design.ai/v1/responses` |
| 显式 `Accept` | 是 | 否（`amr.py` 用 requests 默认值） |
| `tools` / `tool_choice` | 发送 | 不发送（`amr.py` 从不挂工具） |
| 模型与 effort 白名单 | 无 | `minimax-m4`：low / medium / high / xhigh / max；`deepseek-v4.1-flash`：none / low / high / max |
| `max_output_tokens` 上限 | 不设 | 不设（文档里的 32000 没有实测，`amr.py` 原样透传） |
| 连接超时 | 8 s | 8 s |
| 响应头超时 | 30 s | 35 s |
| 流总超时 | 30 s | 90 s |
| 单次读空闲超时 | 不设 | 不设 |

超时映射到 ureq 的阶段预算：`connect_timeout` → `timeout_resolve` + `timeout_connect`；`response_timeout` → `timeout_recv_response`；`stream_timeout` → `timeout_recv_body`；`idle_timeout` → `timeout_per_read`；三者之和 → `timeout_global`。`idle_timeout` 也会作用在等待响应头阶段，所以默认不设。

被拒绝的请求不会发出：供应端名不符（`UnknownProvider`）、`stream=false`（`Unsupported`）、模型不在白名单（`ModelNotAllowed`）、effort 不在白名单（`EffortNotAllowed`）、超过 `max_output_tokens` 上限（`OutputLimit`）。

**多端点路由。** `ModelRouter` 持有若干 `ModelRoute { provider: ProviderConfig, capabilities: ModelCapabilities, transport }`，按 `(request.provider, request.model)` 选择端点；每个端点仍走上面的 provider 校验。`ModelTransport::route_ok` 与 `check_request` 供宿主在开流前预检（不打开连接、不发送请求），未知 provider/model、effort 或输出上限不符即拒绝；`capabilities` 声明该路由接受的文本/图像/视频/音频模态。`HttpTransport` 同样实现了这两项预检。单端点传输保持默认实现（接受任意路由），以便离线测试替身继续工作。

`ModelRouter` 不只通过 `HostDeps.model` 注入：正式 `HostConfig.model_routes` 已提供附加端点 JSON（每项的 `model` 与主模型同形的脚本或 HTTP 配置，可选 `capabilities.text` / `image` / `video` / `audio`，缺省 true/true/true/false），要求保留主 `model`，且 provider/model 组合唯一。主 HTTP `model` 还可选声明 `model.capabilities`（与 `model_routes[].capabilities` 同一 `ModelCapabilities` 语义、缺省 legacy；仅 `kind=http`；受信操作者声明，不探测供应商真实协议）；`model_routes[].model` 内不接受 `capabilities`（配置错误会指向 `model_routes[i].model.capabilities` 并提示改用 `model_routes[].capabilities`）。`HostConfig::resolve` 把主路由的有效声明放入 `Resolved.model_capabilities`，把附加路由各自声明放入 `Resolved.model_routes`。`hr-host::prepare_models` 在主声明省略或等价 legacy 且无附加路由时仍直接返回单端点传输（保持原路径与 legacy 回落）；主声明非 legacy 且无附加路由时改用单路由 `ModelRouter` 返回该声明（模型/effort 白名单固定为已注册对）；存在附加路由时把主路由（使用 `Resolved.model_capabilities`，缺省 legacy）与各附加路由自己的声明装配为 `ModelRouter`，每条路由的模型/effort 白名单固定为已注册对。`HttpTransport` 自身不声明能力；经 `ModelRouter` 配置时能力来自 `ModelRoute.capabilities`。无声明或单端点直连传输仍沿用 `ModelCapabilities::legacy()`：文本、图像、预卷视频帧接受，音频拒绝。配置声明只参与宿主的能力协商，不检查供应商真实协议；供应商原生音频/视频与此不是同一回事，hr-host 多端点的实测范围与边界见 `docs/HOST-LLM.md` 的“多供应商路由与能力协商”和“已知限制”。

### 已准备图像的传输与兼容路径

正式入口从 `host/llm.rs` 调用 `assembly::assemble_dispatch`。当轮权限和时间窗检查通过后，宿主持有已准备块的只读快照。内部提示构建器移动每张图独有的小字符串分配，组装器按分配身份取回来源。若移动关系丢失则拒绝该轮。这个临时标识不由模型指定，也不按文本内容匹配。图像预算按实际 URL 字节数和原图尺寸计算，裁剪后按最终消息及内容下标记录剩余图片。标注、普通文本、语音和临时提示仍在各自位置。

- 对内置 HTTP 传输和指向它的 `ModelRouter`，宿主只移交当前请求所需的快照引用。HTTP 工作线程取得 lane 后直接读取对应的 URL，生成完整且独立的请求体。取消在开始编码前或编码期间发生，仍由原有取消检查阻止打开后端。没有跨轮可修改缓冲池，保留一个图像引用可能使整个原始块存活到编码或提交完成。
- 仅共享 URL 使用私有的 `ImageFormatter`。先检查每个字节，无控制字符、引号、反斜杠的 ASCII 可直接写出。其他输入走 serde_json 的字符串转义。预分配上限 16 MiB 仅控制初始容量，超出仍按需增长。无共享图像继续使用普通编码。
- 公开的 `assemble` 和 `build_body` 仍可取得完整独立的值。是否使用共享槽由路由能力在组装前决定：`ModelTransport::supports_shared_dispatch(provider, model)` 默认 `false`；内置 `HttpTransport` 当 `provider.wire` 接受共享槽时返回 `true`（默认 `ResponsesWire` 仍为真；`ChatCompletionsWire` 与默认不接受槽的自定义 wire 为 `false`），`ModelRouter` 仅在其选中的路由返回 `true` 时透传该能力。默认/自定义传输（包括拥有完整请求的 `stream_into` 实现）因此从一开始就组装完整 owned URL 字符串，不创建占位槽，也不在 `check_request`/`stream_into` 前还原。
- 兼容路径仍保留在 `DispatchRequest` 的默认 `check_dispatch`/`stream_dispatch` 中：若调用方显式构造带槽的内部 dispatch 并交给未声明能力的传输，默认实现会先 materialize 再调用原有 `check_request`/`stream_into`，不会丢失内容。但宿主不会为这类传输创建槽。自定义透传层若要保留 HTTP 共享优化，必须显式覆写 `supports_shared_dispatch` 返回真，并同时正确转交 `check_dispatch`/`stream_dispatch`；未覆写的透传层只走完整 owned 兼容路径（正确但无共享收益）。检查内容/自定义策略应保持默认 `false`。
- 历史提交仍从本轮快照独立生成，临时视图的省略规则不变。历史前缀、图像采集、JPEG 编码、网络和供应商推理未因此免除开销。原 `bench_host` 的 M3 终点在自定义传输入口，不能用于推断 HTTP 序列化成本。

回归见 `transport::dispatch::tests` 与 `tests/http_image_delivery.rs`。后者在 HTTP 编码前替换现场图像，验证字节预算、同 URL 不同标注、下一轮历史和替换后的新图。

核对 DeepSeek 图片请求可在仓库根目录运行 `cargo test --offline --locked --manifest-path kernel/Cargo.toml --test http_image_delivery deepseek_preset`。默认构建包含 `browser-host` 的 JPEG 编码器。该用例保留 `deepseek-official` 的预设地址，通过正式配置解析、Trigger 派发和 HTTP 序列化，把合成的 JPEG 送入内存后端。断言覆盖 Responses 地址、`deepseek-flash`、流式开关、用户消息中的 `input_image`、完整图片数据和标注。用例不读取密钥或连接供应商，不能证明账号权限、在线响应或计费。纯文本端点的降级与拒绝路径见 `tests/w5_input.rs` 的 `w5_4_capabilities_accept_or_explain_each_media_modality`。

### 同请求不可变编码体复用（Phase20 本地候选，待审；Phase17 原型的 rebase）

- `HttpRequest.body` 从 `String` 改为公开的只读 `HttpBody`（内部 `Arc<String>`，无额外拷贝：fresh `String` 直接移入 Arc）。`HttpBody` 保留 `Clone`、`PartialEq`、`Eq`、`Debug`、`Deref<Target=str>`、`AsRef<str>`、`as_str()`、`len()`、`is_empty()`、`Display`；`HttpRequest` 其余字段（URL、Authorization、Accept）每次依旧从 transport 当前配置 fresh 构造，缓存只存 body，绝不存凭据/头。`HttpBackend::open(&HttpRequest)` 仍只读借用。调用方构造 `HttpRequest` 若有 `String` body 需 `.into()`；读取 body 的 `.len()/as_str()/解引用` 不变。
- **精确而非哈希的 key**：完整 `ModelRequest` 逐字段 `PartialEq`（model/provider/input/tools/tool_choice/instructions/effort/max_output/stream 及嵌套顺序/文本）＋每个共享槽的位置、`message/bytes`、以及 **immutable prepared origin identity**。只有 `ImageOrigin` 经 `PreparedImageUrl::prepared_origin()` 认证：`Weak<dyn Any + Send + Sync>` 指向原 `Arc<PreparedBlock>` + `image_index`；比较时双方 `Weak::upgrade()` 且 `Arc::ptr_eq`，要求同一活分配。缓存/键只存 Weak，不延长 prepared 图像块寿命；旧块释放后 Weak upgrade 失败，即使 allocator 在同址复用也不匹配。等 URL 的不同块/普通 `String` 槽、literal/empty/audio 槽、混合未认证槽都不缓存；无 `images` 的旧编码路径不变。
- **容量/并发**：`EncodedBodyCache` 每 `HttpTransport` 私有、`Arc` 克隆共享，容量 **1**（FIFO替换）；命中只锁内比较返回 `HttpBody` clone（Arc 计数），miss 在锁外跑原安全 typed encoder fresh owned String 后生成新 `HttpBody` 并替换；并发相同 miss 可各自 fresh 编码（无 singleflight），不共享可变缓冲。命中不重新扫描4.78MB URL；wire字节与 fresh ordinary `build_body + serde_json` 逐byte相同。
- **Phase20 验证/剩余风险：** 本候选是 Phase17 编码体缓存（原 fc71788 上的本地提交4542c97）在公共 stable 37c7299 的干净 rebase，保留当前main的PR54 archive背压deferral、external PR55–57 Managed ROI/framing与PR58新宿主32KiB页大小；缓存6个改动文件无冲突。Phase17早期在fc71788上曾因archive队列满abort而引出PR54；当前main已把满队列变为有界非阻塞defer/同轮一次重试，PR58又降低首个4.78MB历史payload的冷写入极尾。本轮重新测量见 `PHASE20-BODY-CACHE-REBASED`：最终候选与currentmain基线独立fresh二进制，零间隔N1000全部committed；不改变任何archive/Managed/framing/page-size代码。仍未解决/需审：公开`HttpRequest.body`类型改为`HttpBody`是breaking构造变更；容量1仅重用紧邻完全相等且全部共享槽certified的dispatch，miss可能付key/旧body替换成本；旧编码体存活至下一miss/transport drop（有界但不延长图像块）；合成awake不是生产SLA/全target证明，独立review与full-target/E1前不合入。

## 3. 事件表

事件名取 JSON 的 `type` 字段；没有 `type` 时取 SSE 的 `event:` 行；都没有时是 `message`。映射器认识的事件必须带合法 JSON 负载；不认识的事件一律进 `Other` 且不中断，负载不是 JSON 时以字符串原样保留。

| 事件 | 映射 | 分类 | 依据 |
|---|---|---|---|
| `response.output_text.delta` | `TextDelta` | 已验证 | 归档记录 231 个 delta（正式 216 + 预试 15）；`symbol_compare.py` 只从该事件取 `deltas` |
| `response.completed` | `Completed` | 已验证 | 归档 53 次，全部带 `done_us` 与 `response.usage.input_tokens` / `output_tokens` |
| `response.output_item.added` | `ItemAdded` | 按文档推断 | `probe.py:51`、`resident.rs:70`、`order.py:24` 预期；记录里没有 |
| `response.output_item.done` | `ItemDone` + `FunctionArgsDone` | 按文档推断 | `resident.rs:77`、`probe.py:55`；只有项是 `function_call` 且此前没有报告过完成时才补 `FunctionArgsDone` |
| `response.function_call_arguments.delta` | `FunctionArgsDelta` | 按文档推断 | `probe.py:50` 只把任意 `*.delta` 当作计时 token，没有解析内容 |
| `response.function_call_arguments.done` | `FunctionArgsDone` | 按文档推断 | `probe.py:55`、`compare.py:58`、`order.py:27`；它与 `output_item.done` 哪个先到没有记录 |
| `response.reasoning_summary_text.delta` | `ReasoningDelta` | 按文档推断 | `test_stream.py:15` 的合成帧 |
| `response.reasoning_text.delta` | `ReasoningDelta` | 按文档推断 | `order.py:27` 监听该名字；与摘要归入同一变体，宿主分不出摘要和原文 |
| `response.failed` | `Failed` | 按文档推断 | `amr.py:32`、`resident.rs:90` |
| `response.incomplete` | `Failed` | 按文档推断 | 同上 |
| `error` | `Failed` | 按文档推断 | 同上 |
| `response.output_text.done` | `Other` | 按文档推断 | 只在 `test_stream.py:16` 的合成帧里出现 |
| `response.created` | `Other` | 未知 | 三条旧路径都不读 |
| `response.in_progress` | `Other` | 未知 | 同上 |
| `response.content_part.added` | `Other` | 未知 | 同上 |
| `response.content_part.done` | `Other` | 未知 | 同上 |
| `response.refusal.delta` | `Other` | 未知 | 同上 |
| `tool_search_call.created` | `Other` | 未知 | 单独的 created 事件不执行搜索。Host 只处理 `response.output_item.done` 内的 `tool_search_call` |
| `ping` | `Other` | 未知 | 非 `response.` 前缀事件的例子 |
| `custom` | `Other` | 未知 | 负载不是 JSON 的未知事件，原样保留 |
| `[DONE]` | 流结束，不是事件 | 未知 | 是否真的收到没有记录 |

“已验证”只指归档记录里确实出现过；“按文档推断”指旧代码预期或文档声称、记录里没有；“未知”指没有任何证据。三分类由 `documented_event_table_matches_the_mapper_and_the_archive` 测试核对：表里每个事件都按表中映射实际过一遍映射器，“已验证”的事件在归档回放里计数必须大于 0，其余两类必须等于 0。

规则：

- **工具调用完成恰好一次。** `FunctionArgsDone` 由先到的那个事件发出：`function_call_arguments.done` 或 `function_call` 项的 `output_item.done`。后到的重复完成被丢弃（`suppressed()` 计数），但 `output_item.done` 的原始项始终以 `ItemDone` 给出。宿主只在 `FunctionArgsDone` 上执行工具；`ItemDone` 仅供审计，同时监听两者会重复执行。
- **调用状态以 `call_id` 为主键。** `item_id` 和 `output_index` 只用来指向调用。`function_call_arguments.*` 事件先看自带的顶层 `call_id`，再看 `item_id`，最后看 `output_index`——且只有该 index 上恰好只有一个调用时才用。两个调用共用同一个 `output_index` 不会被合并，各自的完成各自报告；只带共用 index 的事件解析不到，进 `Other`（`unresolved()` 计数），不伪造 id。每个响应最多跟踪 256 个调用。
- **不能完成的调用显式失败。** `function_call_arguments.done` 缺 `call_id`、`name` 或 `arguments` 时进 `Other`，等 `output_item.done` 补全。`output_item.done` 的 `function_call` 项如果给不出完整字段（`arguments` 不是字符串、没有 `call_id`、没有 `name`），先发 `ItemDone`，再以 `Failed { error: "invalid event: …" }` 结束流，不让宿主等一个不会来的完成。
- **usage。** `Completed.usage` 取 `response.usage`；缺省或为 `null` 时是 `None`。`response.status` 存在且不是 `completed` 时改为 `Failed`。
- **终止之后。** 终止事件发出后，后面的字节只读不映射，再来一个 delta 或 `completed` 也不重发。
- **文本增量不去重。** 空 delta 也照发；本层不按 `sequence_number` 去重。

## 4. SSE 解析

`sse::SseParser` 是逐字节状态机，与传输实现无关，可以喂任何 reader，每次任意长度。

- 行终止符：LF、CR、CRLF；CR 之后的 LF 不算新行。
- 空行派发事件；没有 `data:` 的空行不派发。
- `:` 开头的行是注释（心跳），忽略并计数。
- `event:` 取最后一个值；没有时事件名是 `message`。
- 多行 `data:` 用一个 LF 连接。
- `id:` 记录最近值（不含 NUL 时），`retry:` 与未知字段忽略。
- 流开头的 BOM 忽略。
- UTF-8 多字节字符跨块正确：行以字节累积，完整行才解码。
- 行超 1 MiB、单个事件数据超 4 MiB 是致命错误。
- `event:`、`data:`、`id:` 的值不是合法 UTF-8 是致命错误。注释和未知字段不解码，其中的非法字节被忽略。
- 源结束时仍没有空行结尾的半截事件不派发（`has_pending()` 报告）。

## 5. 错误处理

| 情况 | 终止事件 |
|---|---|
| `response.failed` / `response.incomplete` / `error` | `Failed { error: 消息 }`（依次取 `response.error.message`、顶层 `message`、`code`、`incomplete_details.reason`、`status`，截到 300 字符） |
| `response.completed` 的 `response.status` 不是 `completed` | `Failed` |
| `function_call` 项的 `output_item.done` 字段不全 | 先 `ItemDone`，再 `Failed { error: "invalid event: …" }` |
| 终止事件前连接关闭（事件之间） | `Failed { error: "incomplete stream: connection closed before completion" }` |
| 连接在事件中间关闭 | `Failed { error: "incomplete stream: connection closed inside an event" }` |
| `[DONE]` 先于终止事件 | `Failed { error: "incomplete stream: [DONE] before a completion event" }` |
| 读错误 | `Failed { error: "connection interrupted (<io::ErrorKind>)" }` |
| 读超时（`TimedOut` / `WouldBlock`） | `Failed { error: "read timeout" }` |
| 已知事件负载不合法（非 JSON、缺 `delta` / `item`） | `Failed { error: "invalid event: …" }` |
| 行超长、数据超限、字段值非法 UTF-8 | `Failed { error: "invalid event: …" }` |
| 流超过 4 MiB | `Failed { error: "stream too large" }` |
| HTTP 非 200 | `Failed { error: "HTTP <code>: <片段>" }`，片段最多 200 字符 |
| 连接失败 | `Failed { error: "connection failed: …" }` |
| 请求被供应端规则拒绝 | `Failed { error: "unknown provider …" }` 等，不发请求 |
| 所有 lane 都在忙且等待超时 | `Failed { error: "transport busy: <n> lanes in flight, waited <ms> ms" }` |
| 取消 | `Cancelled` |

- 没有重试和退避。
- 被 `Interrupted` 打断的读会重试，不算错误。
- 终止事件之后继续读并丢弃最多 64 KiB，目的是把连接读到 EOF 归还给连接池；超过就停，连接随之关闭。
- **密钥不出现在 Debug、日志和错误里。** `HttpTransport` 与 `HttpRequest` 的 `Debug` 只打印 `<redacted>`；HTTP 错误片段里的密钥会被替换成 `[redacted]`；传输层再对所有失败文本做一次同样的替换。

## 6. 取消语义

`CancelToken` 把“请求”和“确认”分开：

1. `cancel()` 只登记请求，并立刻在调用线程上执行已登记的 interrupt（不阻塞），幂等。
2. 传输层停止读取：
   - 请求还在等 lane 时，取消信号只唤醒该请求。只有遇到容量不足且仍有等待预算时才登记信号。取消方无需取得连接池锁，工作线程不再每隔 5 ms 检查一次。请求重新取得池锁时先核对原有截止时间和取消状态，过期后扩容也不会发出这次请求。
   - `pump` 在两次读之间检查标志；它不会伸进一个已经阻塞的读，阻塞的读只能由 backend 的 interrupt 释放，读返回后 pump 再看标志。
   - ureq：每条 lane 一个 `ureq::Agent`，interrupt 调用 `Agent::shutdown()`，只关这条 lane 的连接，阻塞在 socket 上的读立刻返回。
3. 发出终止事件 `Cancelled`。如果终止事件已经发出（已完成或已失败），不再补发。
4. 停止读取后调用 `acknowledge()`，通道随后关闭。宿主用 `wait_acknowledged(timeout)` 等这个确认；确认之后不会再有事件。

其它约定：

- 取消的请求不归还连接（响应体没有读到 EOF），下一次请求新建连接。
- 连接建立阶段（DNS、TCP、TLS）不受 interrupt 影响，由 `connect_timeout` 约束；请求发出前和响应头到达后都先看标志。
- 连接尝试因 interrupt 而失败时，终止事件是 `Cancelled` 而不是失败（`cancel_during_connect_reports_cancelled`）。
- 接收端被丢弃等于取消：工作线程发不出事件就停，lane 丢弃。
- 迟到的 `cancel()` 不会打断下一个请求：每次租用 lane 都有代号，interrupt 在 lane 锁内复查这条 lane 是否仍由那次租用持有；工作线程先收回 interrupt，再归还 lane。
- 脚本化传输（`testing::ScriptedTransport`）的 `Block` 步骤同样在取消后 100 ms 内给出终止事件。

测试结果：取消相关的测试都用信号而不是墙钟排序，上限（2 s）只防挂起，不卡时延；紧上限会把调度抖动变成失败。`cancel_ends_a_blocked_in_memory_stream` 等读线程进入阻塞读之后才取消，再等读被释放，然后断言终止事件是 `Cancelled`、通道关闭，并且泵线程自己写的日志顺序是 TextDelta → blocked → released → Cancelled。`cancel_unblocks_a_stalled_transport_request` 等假后端报告读已阻塞后才取消，再等 interrupt 释放它。`cancel_during_connect_reports_cancelled` 等连接尝试开始后才取消。`a_waiting_request_can_be_cancelled` 等第二个工作线程启动、且唯一的 lane 仍被占用时才取消。`cancel_ends_a_blocked_script` 用脚本里阻塞步骤前面的那个事件作为信号。全部用内存流，不碰网络。

模块测试还会等到取消回调确实登记后再取消，并检查超时和正常取得 lane 都会撤销回调。宿主测试 `cancelling_a_contending_image_round_only_aborts_that_trigger` 让两个图像 Trigger 共享一个名额。第二轮须在第一轮结束工厂调用前收到传输取消确认，最终只有第一个 Trigger 发出图像并提交，第二个 Trigger 只产生一次中止记录。

## 7. 连接复用与预热

复用按 lane 组织：一条 lane 持有一个 backend（ureq 实现里是一个 `ureq::Agent`），同一时刻只跑一个请求。

- 新请求优先拿最近用过的空闲 lane（它的连接最可能还热）；没有空闲 lane 且没到上限就新建一条。
- 新建时先占用一个名额，再释放连接池锁调用工厂。不同 lane 的工厂可以并发运行。构建期间其他请求仍可取消、归还或等待 lane。工厂异常会释放名额并唤醒等待者。同步预热也占名额，构建期间 `quiescent()` 返回 false。`lanes_busy` 只统计已经建好且正在使用的 lane。
- 动态调低 `max_lanes` 会保留已授权的构建和在途请求。只有在两者之和低于当前上限时才能新建或复用连接。调整上限会唤醒等待者重新检查容量，已开始的等待沿用原截止时间。
- 一条 lane 只有在上一个请求的响应体读到 EOF、且没有取消和中断时才保留；否则关闭并丢弃。空闲 lane 超过 `max_idle_lanes` 时关掉最久没用的。
- lane 数量有上限（`LaneLimits`）：默认 16 条并发、保留 4 条空闲、等待 2 s，可用 `with_lane_limits` 改。到达上限时请求最多等 `acquire_timeout`，等不到就以 `transport busy` 失败；等待期间可以取消，终止事件是 `Cancelled`。
- ureq 侧空闲连接保留 `idle_connection_age`（预置 90 s）。
- 在允许栈展开的构建中，HTTP 后端创建、打开或读取时发生 panic，已取得的 lane 会被丢弃。保留已送达的终止事件。缺少终态时，已取消的请求返回取消，其余请求返回失败。接收端拒收的补发事件不计入终态统计。预热返回错误。中断回调发生 panic 时，取消方可返回，只有工作线程实际结束本次读写后才确认取消。
- 这里假设使用可信的进程内后端。后端仍须能中断阻塞读。事件流不会转发 panic 内容，进程自己的 panic hook 仍可能输出诊断。进程中止或重复 panic 导致的终止不在恢复范围内。
- 复用是否真的发生只能由 `TransportStats`（`lanes_created` / `lanes_reused` / `lanes_discarded`）观察；本实现没有真实网络测试，真实 socket 的复用没有实测。归档里的 `same_socket` 53/53 是旧 Python 路径的记录，不证明本实现。

`prewarm(model, effort)`：发一条最小请求（`max_output_tokens: 1`、无 tools、输入一条 `{"role":"user","content":"ping"}`），把响应体读到 EOF 后让这条 lane 留热。它是阻塞调用，失败时返回 `TransportError`（包括 `transport busy`）。这个输入形状在官方端点上有旁证（`history_probe.py` 用过字符串 `content` 的 user 项），在网关上没有验证。

## 8. 与现有两条路径的差异

| 项 | `resident.rs` | `amr.py` + `stream.mjs` | 本层 |
|---|---|---|---|
| 事件名 | 只读 `data:` 行的 JSON `type` | 同左 | `type` 优先，同时解析 `event:` 行 |
| 多行 `data:` | 每行单独解析 | 每行单独解析 | 按规范用 LF 连接 |
| 未知事件 | 忽略 | 忽略 | `Other`，不中断 |
| 单请求取消 | 无 | 无（`stop()` 杀整个子进程） | `CancelToken`，只关本请求的 lane，终止事件 `Cancelled` |
| 工具调用完成 | 只认 `output_item.done` | 不挂工具 | 两个完成事件都认，恰好报告一次 |
| 思考内容 | 推理项进历史 | `amr.py` 过滤掉 | 独立的 `ReasoningDelta`，不进文本 |
| 失败事件 | 折叠成 `provider failure` | 折叠成 `response failure` | `Failed` 带消息 |
| 断流 | `incomplete stream` | `truncated` | `Failed`，区分事件之间与事件中间 |
| 连接复用 | 共享 Agent，但读到 `[DONE]` 就丢响应体 | 每线程一个 Session | lane；读到 EOF 才归还连接 |
| 并发上限 | `workers` 个线程 | 1..20，超出抛 `Transport unavailable` | 默认 16 条 lane，超出等待 2 s 后 `transport busy` |
| 预热 | 无 | 无 | `prewarm()` |
| 密钥 | 构造参数 | stdin 传给子进程 | 构造参数 |

## 9. 测试与夹具

`kernel/tests/transport.rs` 共 83 个测试（默认启用 `ureq`，关闭 `ureq` 后 82 个），全部离线。分类计数由 `documented_test_counts_match_the_test_file` 核对。

| 分类 | 数量 |
|---|---:|
| SSE 解析与映射 | 28 |
| 逐字节切分 | 4 |
| 请求体 | 4 |
| lane 与复用 | 35 |
| 取消 | 5 |
| 脚本化传输 | 2 |
| 归档回放 | 3 |
| 文档一致性 | 2 |

- **SSE 解析与映射**：文本流、工具调用流、仅 `output_item.done` 的工具调用、思考流、`response.failed`、`error`、`response.incomplete`、事件中间断流、事件之间断流、多行 `data:`、未知事件、注释与心跳与三种行终止符、UTF-8 多字节、两种 `[DONE]`、`event:` 行命名、BOM、解析上限与非法 UTF-8、非法负载、解析不到 `call_id`、重复完成、共用 `output_index` 的两个调用、不能完成的调用显式失败、取消不是上游失败、终止后的事件、状态不符的 `completed`、大小上限、读错误与超时。
- **逐字节切分**：每个夹具按 1 字节、7 字节、固定种子随机块（1–64 字节）解析，结果与整块一致；UTF-8 夹具在每个切分点各解析一次。
- **归档回放**：`kernel/benchmarks/*.jsonl` 每行是一条试验摘要（`deltas` 的文本与到达时间、`done_us`、token 用量），不是原始 SSE。`testing::archive_record_to_sse` 只用记录里有的字段重建流：按顺序的 `response.output_text.delta` 和一个带 `response.usage` 的 `response.completed`，不补 `[DONE]`，不补任何记录里没有的事件。正式 36 条解析出 216 个 `response.output_text.delta` 和 36 个 `response.completed`；预试 17 条解析出 15 个 delta 和 17 个 `response.completed`，其中 13 条没有文本。两条文件全部 53 条都能解析；解析不了的记录会写明原因，测试断言没有。
- **lane 与复用**：顺序复用、并发各占一条、空闲 lane 上限、迟到取消不打断下一条请求、取消与完成竞争、连接阶段的取消、失败丢弃 lane、接收端丢弃、请求被拒、预热、lane 上限与忙时失败、等待中的请求拿到释放的 lane、等待中的请求可取消、密钥不出现在 Debug 与错误里（含 feature `ureq` 下的 1 例）。
- **取消**、**请求体**、**脚本化传输**、**文档一致性**：内存流取消、传输层取消、请求前取消、阻塞脚本取消与令牌语义；请求体字段、供应端差异、契约外的请求、`ModelTransport::sends_tools` 的默认/HTTP/Scripted/Router 策略声明与未知策略；脚本按请求播放与重复；事件表与测试计数同文档一致。

夹具清单（`kernel/tests/fixtures/sse/`）：`text`、`tool_call`、`tool_item_done`、`reasoning`、`failed`、`error`、`incomplete`、`truncated`、`cut`、`multiline`、`unknown`、`utf8`、`cancel`、`done_only`、`event_line`。

## 10. 已知限制

- ureq 路径只做了编译检查和单元测试（配置构建、错误分类、脱敏），没有跑过真实请求。
- AMR 网关的事件全集、`function_call_arguments.done` 与 `output_item.done` 的实际到达顺序、`tool_search` 往返、图片输入在网关上的行为都没有实测。
- `reasoning_text.delta` 与 `reasoning_summary_text.delta` 合并为同一个变体。
- 取消依赖 ureq 的 `Agent::shutdown()`；连接建立阶段不能立刻取消。
- 没有重试和退避。lane 上限只约束本传输的并发，请求之间不排队重试。


### 客户端延迟加载动作定义

兼容 [DeepSeek Responses 客户端搜索格式](https://api-docs.deepseek.com/guides/tool_calls/) 的端点可显式启用 `inference.tool_search=on`。需要 Functions、`input.tools.core=true` 和允许发送工具的端点。默认关闭，纯宏档不会暴露此功能。请先确认端点支持此协议。

开启时保留管理工具，把 `input.tools.tail` 明列的动作定义从本轮顶层工具中移出。模型可用 `arguments.query` 指定一个或多个动作名，空格分隔，忽略大小写。只返回本轮菜单与仍然有效的 Tail、动作权限交集内的函数定义。找不到时返回空列表。加载定义不授予权限，动作提交仍需实时授权。

普通 Functions 请求在组装时、客户端搜索在回答时，都按当前 Trigger 的权利和入口撤权状态过滤动作。撤销 `hold_key` 同时移除 `key_down` 和 `hold_key`。重新授权只影响后续组装和搜索，已经提交的调用与结果保持原样。

`fill` 和 `scroll` 按各自可用的入口声明目标参数。仅提供 `fill_at` 或 `scroll_at` 时，工具要求 `x`、`y` 和 `text`。仅提供 `type` 或 `scroll` 时，工具要求 `id` 和 `text`。两种目标都可用时选择一种，混用会被解析器拒绝。旧前缀缺少坐标字段时不会自动补入，需绑定带有这些字段的新前缀。

Host 仅在提交前配对完成的搜索调用和结果，保留原 call_id，舍弃供应端附加的定义。每轮最多 16 次搜索，编号至多 512 字节，查询至多 1024 字节。重复编号、未开启时的调用或非法参数导致该轮不提交。已执行的副作用不会回滚。需要后续轮次读取时应使用跟随分支并安排下一次触发。固定锚点不会自动前移，搜索也不会绕过 Trigger 自行发起推理。脚本与协议夹具覆盖此行为，尚未实测在线供应端。

## 11. Provider wire 适配器（WireAdapter）与 Chat Completions 有界子集

`ProviderConfig.wire: Wire` 选择请求/响应线协议，缺省 `Wire::responses()`（`id="responses"`）。`WireAdapter` trait（新文件 `kernel/src/transport/wire.rs`，`Send + Sync`）提供 `id()`、`validate(provider, request)`、`encode(&WireRequest, Option<PreparedImages>)`、`accepts_prepared_images()` 与 `sends_tools(provider)`。`Wire::custom(Arc<dyn WireAdapter>)` 可插入自定义适配器；`Wire::from_id` 识别 `"responses"` / `"chat-completions"`，对应配置 `model.wire`。`ModelRequest`、`ModelTransport`、`DispatchRequest` 与宿主组装格式不变。

- **Responses 保持原字节与快路径。** `ResponsesWire` 仍走原有类型化 `Body` 编码器：`dispatch::encode` 对 `"responses"` 直接调用原函数（无槽 `serde_json::to_string(body)`、有槽的共享 URL 写入器与 16 MiB 预分配完全不变，编码体缓存键、命中/淘汰计数与单条容量也不变）。`build_body` 对 Responses 仍使用原 `serde_json::to_value(checked_body)`；只有非 Responses wire 才经 `WireRequest` 和编码后文本回读为 `Value`。
- **共享槽判定按 wire。** `HttpTransport::supports_shared_dispatch` 现在返回 `provider.wire.adapter().accepts_prepared_images()`：`ResponsesWire` 为 `true`（既有行为），`ChatCompletionsWire` 与默认自定义 wire 为 `false`；`ModelRouter` 原样透传。宿主因此给 Chat 路由完整 owned URL，不创建占位槽。`HttpTransport::sends_tools` 也由 `wire.adapter().sends_tools(provider)` 决定：Responses 与 Chat 都沿用 `provider.send_tools`（Chat 现可携带函数工具，声明随配置；`send_tools:false` 时为 `false`）。若调用方绕过宿主把带槽 dispatch 交给 Chat，`encode` 以 `Unsupported` 拒绝，而不是写出空 URL 占位。
- **Chat Completions 请求映射（`ChatCompletionsWire`）。** 配置 `"wire":"chat-completions"`（自定义 provider + `base_url`，例如回环 `http://127.0.0.1:PORT/v1/chat/completions`）把同一份 Responses 形状 `ModelRequest.input` 转成 Chat `messages`：
  - `role` 仅 `system` / `developer` / `user` / `assistant`；`instructions` 成为最前一条 `system` 消息。单文本 part 或字符串 content 压成字符串；多模态保持 part 数组且按原顺序。
  - **函数工具目录与选择：** `provider.send_tools` 为 true 且有实际工具时，把 Responses 形状的 `{"type":"function","name","description"?,"parameters"?,"strict"?}` 逐字段无损映射为 Chat `tools: [{"type":"function","function":{name,description?,parameters?,strict?}}]`；未知字段或错类型 typed `Unsupported`。`tool_choice` 接受 `auto`/`required`（原样发送且要求非空函数目录）；`none` 继续作惰性目录：整份 `tools` 与 `tool_choice` 都省略。非 `function` 的工具（`custom`、`tool_search`、`web_search`、`computer` 等）与未知值一律预检拒绝。`provider.send_tools=false` 沿用既有共享规则（活跃工具菜单由 `dispatch_body` 拒绝并提示 `model.send_tools`，wire 的 `validate` 不先行覆盖该错误）。
  - **函数调用历史：** `function_call`（`call_id`/`name`/字符串 `arguments`，可带 Responses 元数据 `id` 与 `status:"completed"`）按连续序列聚合为 Chat assistant 消息的 `tool_calls`（`id`=call_id，`type:"function"`，`function.name`，`function.arguments` 原字符串不改写）；**仅相邻同组文本合并**：紧邻其前的 assistant 文本合并进同一消息的 `content`；同一组调用尚未出现任何 `function_call_output` 前，穿插其间的 assistant 文本也并入该消息。`function_call_output`（`call_id` + 字符串 `output`）映射为 `role:"tool","tool_call_id":call_id,"content":output`，保持输出顺序与配对：call_id 必须唯一、每个输出必须回答一个之前的开放调用、结尾不得有未回答的调用。**Chat 工具分组不可表示的顺序一律 typed `Unsupported`**：本组一旦已输出任一 `role:"tool"` 结果，再出现新的 `function_call` 或 assistant 文本（open_calls 非空且最后一条已不是该组 AssistantToolCalls），或出现任何非 assistant 消息，都会被拒绝；必须等本组全部结果回完，才能开始下一个 assistant 消息/新调用组。连续多个调用后跟任意顺序的全部结果合法；完整的 `c1,o1,c2,o2` 分组也合法。`custom_tool_call*` / `tool_search_*` / `reasoning` 仍拒绝；`output` 目前仅字符串（Responses 的 part 数组输出不支持，fail-closed）。
  - `input_text` / `output_text` / `text` → `{"type":"text","text":…}`（单 part 时直接字符串）。`output_text` 历史额外容忍空的 `annotations` 数组（或 `null`），它是 Responses 元数据并被忽略；**非空 `annotations`**（携带引用/注释）与其他额外字段仍 `Unsupported`（不静默丢引用，见 `wire.rs::text_part`）。空 `content` 数组与空消息列表也在 `build_body`/预检被拒（`requires non-empty message content` / `requires at least one message`）；仅有 `instructions` 时仍可产生一条 system 消息。
  - `input_image`：`image_url` 必须非空字符串，可选 `detail` 仅 `auto` / `low` / `high` → `{"type":"image_url","image_url":{"url":…,"detail"?}}`；仅允许 user 消息。
  - `input_audio`：宿主 Responses 形状 `audio_url: "data:audio/(wav|x-wav|wave|mpeg|mp3);base64,<标准base64>"` 转成 `{"type":"input_audio","input_audio":{"data":"<base64 原文>","format":"wav"|"mp3"}}`；也接受已是 Chat 形状的 `{"type":"input_audio","input_audio":{"data","format":"wav"|"mp3"}}`。仅允许 user 消息；base64 仅做语法校验，不改写、不解码。远程 URL、其他 mime、非法 base64、额外字段一律拒绝。
  - 顶层字段：`model`、`messages`、`stream:true`、`stream_options:{"include_usage":true}`；`max_output` → `max_tokens`；`effort` → `reasoning_effort`（原样传递，不模拟或裁剪供应商语义）。字段按字母序声明，因此 `serde_json::to_string(&build_body(..))` 与 HTTP 体字节一致（测试锁定）。
  - **主路由与附加路由的能力声明决定媒体是否真能到达 Chat 线。** `HttpTransport` 自身不声明能力；`hr-host::prepare_models` 在主 HTTP `model.capabilities` 省略或等价 legacy 且无附加路由时仍直接返回单端点传输，宿主回落 `ModelCapabilities::legacy()`（text/image/video=true、**audio=false**）。因此只写 `model.wire:"chat-completions"` 时默认与旧行为一致：文本/图像可发，**音频 feed 会在宿主组装阶段被省略/拒绝**（wire 编码器支持 `input_audio` 只是必要条件）。要启用主路由音频：在主 HTTP `model` 显式声明 `"capabilities": {"audio": true}`（与 `model_routes[].capabilities` 同一 `ModelCapabilities` 语义、缺省 legacy；未写字段取默认），`prepare_models` 在无附加路由时返回单路由 `ModelRouter`（能力即声明；`ModelRoute.capabilities` 生效且 `declared_modalities` 兜底放行 audio），有附加路由时主路由使用该声明而非硬编码 legacy；附加路由仍用各自的 `model_routes[].capabilities`（audio 缺省 false，不继承主声明）；`model_routes[].model` 内写 `capabilities` 会被校验拒绝。声明是受信操作者输入，**不探测、不验证真实供应商是否支持**；真实端点可能仍拒绝该音频格式。`text/image/video=false` 等其它模态声明同理按声明限制。宿主侧对文本-only 路由的媒体 feed 省略/拒绝仍由现有 assembly 处理（`w5_input` 的 `w5_4_*` 覆盖）；路由器 `declared_modalities` 兜底保证已列载体不能绕过声明进入未声明模态。
  - **明确 fail-closed 的剩余边界：** `custom_tool_call*` / `tool_search_*` / `reasoning` 历史、未知 content part、非法字段或形态（含非函数工具、错类型或空 name、未知 `tool_choice`、active choice 无工具、未配对或冲突的 call_id 历史、部分结果后开启新调用或新 assistant 文本等不可表示的 Chat 交织顺序）→ 在 `build_body` / `check_request` / `check_dispatch` / `stream_dispatch` 预检即返回 typed `TransportError::Unsupported`（HTTP 体由 worker 再校验），不获取 lane、不打开后端。`tools:[]` 与 `tool_choice:"none"` 的惰性目录按旧语义省略。Functions 协议现可直接配 Chat 线（自定义 provider 缺省 `send_tools:true`）；若端点只支持无工具文本，保持 `send_tools:false` 或改用 `compact`/`symbols`。
  - **尚未覆盖：** Chat 原生 reasoning 历史（`reasoning_content`/`reasoning` 增量只透传，不进入历史）、`custom`/内置工具（`tool_search`、`web_search`、`computer` 等）、`function_call_output.output` 的 content-part 数组形态、旧式 `delta.function_call` 与非 `"completed"` 的 `status`、`max_completion_tokens` / `max_tokens` 的供应商差异、`reasoning_effort` 的供应商支持差异、`stream_options` 不被兼容端点接受时的降级开关、真实在线 OpenAI-compatible 端点互操作实测。assistant 消息的 `tool_calls` 在无文本时 `content` 序列化为 JSON `null`。
- **Chat SSE 解码（`ChatStreamMapper`）。** HTTP 泵用 `StreamMapper` 在每个响应的首个数据帧嗅探方言：JSON 含 `choices` 数组或 `chat.completion*` 的 `object` 且没有 Responses `type` 字段 → Chat；其他（含先到 `[DONE]`）仍走原 `ResponseMapper`。Responses 事件总带字符串 `type`，不会被改道；未知 Responses 事件的 `Other` 语义、`[DONE]` 在完成前出现即失败等既有行为不变。Chat 子集：`choices[0].delta.content` 非空字符串 → `TextDelta`；`delta.reasoning_content` / `delta.reasoning` 字符串 → `ReasoningDelta`；角色块、空 content 与空 choices 的 usage 块不产生文本事件。`delta.tool_calls` 按非负整数 `index` 聚合：`id` 可晚于参数到达（到此前参数增量先缓冲，id 到达后以该稳定 `call_id` 一次性发出 `FunctionArgsDelta`）；`function.name` 的首个非空值即定稿，后续 chunk 若再带非空 name 必须与已有值完全相同（重复可容忍），任何不同值（无论前缀、后缀或累计）→ `Failed`；不支持把名称拆成多个 chunk（官方 Chat 流通常首块即含完整 name）。参数分片逐段 `FunctionArgsDelta`；同一 `index` 的 `id` 冲突或不同 `index` 复用同一 `id` → `Failed`。`finish_reason:"stop"` 与 `"tool_calls"` 均不立即结束（后面可能还有 usage-only 块）；到达时校验每个调用都有 `id`、非空 `name`、非空且为 JSON object 的 `arguments`（否则 Invalid→`Failed`，且此前不预发 `FunctionArgsDone`）；在 `[DONE]` 或 EOF 时先按 index 顺序各发恰好一次 `FunctionArgsDone {call_id,name,arguments}`，再发恰好一个 `Completed {usage}`，并把 `prompt_tokens` / `completion_tokens` 同时补成 `input_tokens` / `output_tokens` 以兼容宿主计量（原始字段保留）。`finish_reason:"tool_calls"` 没有任何 tool call → 失败。`finish_reason` 为 `length` / `content_filter` / `function_call`（旧式单调用）/ 未知值、`finish_reason` 后出现非空 content/reasoning/tool_calls 增量、`delta.function_call` 或 `refusal`/`audio` 非空、非 assistant role、非 0 choice index、重复 finish_reason、非法 JSON、缺 `finish_reason` 的 `[DONE]`、未到受支持 finish_reason 的 EOF、非 null 未知 delta 字段、`tool_calls` 非数组/条目非对象/缺 index 或 index 非整数、未知 type 或 `type≠"function"`、空或错类型 `id`/`name`/`arguments`、未知 tool call/function 字段、`arguments` 非字符串或最终不是 JSON object → `Failed`，绝不当作 Completed，也不把不完整参数当完成。`stop`/`tool_calls` 之后任何非空 `content` 或 `reasoning` 增量 → `Failed`（同一 chunk 内先应用 delta 再记录 finish_reason，因此正常末块不受影响）。`stop` 后 EOF 时若还有截断的半帧（`parser.has_pending()`），同样 → `Failed: incomplete stream: connection closed inside an event`，不会用已收正文 + 空 usage 冒充 Completed。终态后解码器拒绝后续帧（不再重复 `FunctionArgsDone`）；`[DONE]` 是显式终止符，无 `finish_reason` 的 `[DONE]` 仍失败（既有测试）。
- **路由声明能力的内容兜底（嵌套扫描）。** `ModelRouter` 在 `checked_route`（`check_request` / `check_dispatch`）和 `stream_dispatch` 中共用 `declared_modalities`：用**显式栈迭代**扫描每个输入项的所有嵌套 JSON 对象与数组（不递归，深度不随不可信输入增长）——`content` 数组或单对象、`function_call_output` / `custom_tool_call_output` / `computer_call_output` 等的 `output` 数组或对象，以及任意更深嵌套 part。不解析字符串：JSON 编码的文本回执（如 tool output 字符串里出现 `"input_image"` 字样）按文本处理，不当作媒体。只有对象自身的 `type` 精确属于覆盖列表才计数：**图像载体**为 `input_image`、Chat 形 `image_url`、Responses `computer_screenshot`（ComputerScreenshotImage，例如嵌套在 `computer_call_output.output` / 工具回执中，字段 `image_url`）与代码解释器输出 `image`（CodeInterpreterOutputImage，例如 `code_interpreter_call.outputs[].type == "image"`，字段 `url`）；**音频载体**为 `input_audio`。普通 `type` 字段（`message` / `output_text` / `function` / `object` / `string` / `array` / `number` / `boolean` 等 JSON-schema type）不误伤。**兜底覆盖范围仅限上述按对象 `type` 识别的载体**：`input_file`（`file_data` / `file_url` / `file_id`）、生成图像结果载荷（如 `image_generation_call` 的 result）、或藏在普通字符串 / URL 文本里的媒体不作为自动分类对象（见下方限制）。`capabilities.image=false` 遇到图像 part 返回 `Unsupported("route declares no image input; refusing image content")`，`audio=false` 遇到音频 part 同理；`stream_dispatch` 以 `Failed` 终止且不调用内层 transport（测试断言零 lane/open/backend 请求）。宿主侧对文本-only 路由的媒体 feed 省略/拒绝（`UnsupportedModality` / `degraded` 说明）仍由现有 assembly 处理（`w5_input` 的 `w5_4_capabilities_accept_or_explain_each_media_modality` 覆盖）；路由器这层兜底覆盖上述列出的媒体载体，保证含这些载体的历史或直接构造请求（包括嵌套在工具回执 `output` 里或 `content` 为单对象的媒体）不能把未声明模态送到端点；未列出的载体不在本兜底承诺内。
- **测试。** `kernel/tests/provider_media_wire.rs`（29 例，全部离线、内存 HTTP 记录后端）：Chat 正文字节与 `build_body` 一致、text/image/audio 全映射、instructions/history（含 `output_text` 空 annotations）、函数工具目录与 `tool_choice` auto/required/none 的无损映射及未知工具类型/错字段/active choice 无工具的 typed 拒绝、连续/乱序并行 function_call/function_call_output 历史、完整顺序分组、同组相邻 assistant 文本合并、部分结果后新调用/新文本等交织顺序与未配对/冲突/未知历史形态拒绝、HTTP recorder 上 SSE 文本/推理/usage 与既有失败形态、`ChatStreamMapper` 直测（单/并行/跨 chunk 分片 arguments、晚到 id 缓冲、完整 name 重复一致、冲突 name 拒绝、文本混用、usage、`finish_reason:"tool_calls"`、EOF 完成、恰好一次 `FunctionArgsDone`，以及缺 id/name/args、非法 JSON、非 JSON object 的 arguments、未知 type/字段、冲突 index/id、终态后 tool 内容、`function_call` 旧式形状等 Invalid 形态）、`text_only` 与逐模态能力拒收（含嵌套在 tool `output` / 对象 `content` / `image_url` / `computer_screenshot` / 代码解释器 `outputs[].type=="image"` / 512 层嵌套的绕过，以及对纯文本/字符串回执/`output_text` 回执/普通 object/string/array/number/boolean/function schema type 不误拒）、声明 image+audio 能力时嵌套媒体接受、自定义 `WireAdapter` 插拔与拒绝、preflight 与 `sends_tools`（Chat 随 `provider.send_tools`，`false` 时活跃菜单走共享 `model.send_tools` 拒绝、惰性目录仍省略）/共享槽声明、`HostConfig` 的 `model.wire` 解析与错误、真实 Trigger → Host 组装 → 离线 HTTP Chat 图像请求（Compact），以及真实 Host Functions 轮次 → Chat 函数工具目录请求 → Chat tool_call SSE（含文本、分片参数、`finish_reason:"tool_calls"`、usage）→ click 真正到达录制设备 → 第二次 Chat 请求携带 assistant.tool_calls + `role:"tool"`（call_id/name/arguments/回执一致，2 个离线请求、精确 2 次 RoundCommitted）。`transport`、`http_image_delivery`、`docs_model_routes` 等既有回归保持通过。
**自定义 wire 与方言嗅探的限制（仅记录，不在本 PR 扩大改动）：** SSE 解码器按每个响应的首个数据帧内容嗅探，而不是由 `provider.wire` 强制；配置为 Responses 的端点若实际返回 Chat 形流会被按 Chat 子集解析（反之亦然；`[DONE]` 作首帧或非 JSON 首帧仍走原 Responses 语义），自定义 `WireAdapter` 不能提供第三种解码器。`id == "responses"` 是保留名：`dispatch::encode` 与 `build_body` 依该字符串走原类型化编码器，自定义 adapter 若重名会被绕过其 `encode`，`Wire` 的相等性也按 id。自定义 adapter 若覆写 `accepts_prepared_images() == true`，会进入 `HttpTransport` 的编码体缓存（凡 `request.images.cache_key()` 有值即查/插）；缓存命中会跳过 `adapter.encode`，因此该 adapter 必须对相同请求/槽输入给出确定性的相同编码，只有内置 `ResponsesWire` 是经过验证的缓存与共享槽路径。`model.wire:"chat-completions"` 应把 `base_url` 指向 `/v1/chat/completions`；若绑定预置 provider 却不改 `base_url`，配置不会自动改写端点（仍发往预置的 `/responses`）。`declared_modalities` 只按上文列出的对象 `type` 列表识别媒体（图像：`input_image` / `image_url` / `computer_screenshot` / `image`；音频：`input_audio`）；`input_file`、`image_generation_call` 的 result 等未列载体有意不自动分类，调用方不得依赖本兜底拒绝它们。
