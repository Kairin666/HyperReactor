# AnyMatching 本机 operator 控制面（W5-3）

`hr-host` 可以选择启用一个**显式、本机、仅回环**的 AnyMatching 处置端点。它补的是正式入口缺口：`Host` 已有 `authorize_any_task_operator` / `any_task_confirm` / `any_task_release` / `any_task_resolve_quarantine` 及统计查询，但此前 live 进程没有拿到该 capability 的命令行或本机通道。本模块不改变隔离判定、TTL、Click claim、并发上限、自动重放或恢复语义。

## 1. 默认完全关闭

- 不加任何 operator 选项时，`hr-host` **不创建 `OperatorRuntime`、不调用 `authorize_any_task_operator`、不绑定 operator socket、没有 operator 路由**；模型工具表也没有新增工具。原有面板 `/estop` 与该通道无关。
- 仅显式同时给出三个 live-run 选项才启用：

  ```text
  hr-host --config <host.json> --operator-port <N> --operator-token-file <path> --operator-actor <audit-name>
  ```

  - `--operator-port N`：在 IPv4 `127.0.0.1:N` 监听；`0` 让系统分配临时端口（本地 harness 用）。不接受非回环绑定地址。
  - `--operator-token-file PATH`：从本机普通文件读取高熵 token；文件最多 1024 bytes，去掉行尾 CR/LF 后必须为 32..=512 bytes 的可打印 ASCII 字母/数字/`-_.~+/=`。不从 argv、环境变量、配置字段、模型输出或事件读 token。
  - `--operator-actor NAME`：显式 actor 标签，必须通过 Host 既有有界 ASCII audit token 规则（非空、≤96 bytes）；它由 Host 写入 `tool.task_confirmed` / `tool.task_released` / `tool.quarantine_resolved` 事件。
  - 三个选项必须一起出现；重复、部分给出、与 `--recovery-check` / `--recovery-resume` 或只读 CLI 模式混用都是 typed config error。选项不完整、模式混用、token 文件/格式错误在任何设备或正常 Host 循环启动前拒绝（token 文件只在配置与模式检查通过后读取，错误不包含 token 内容）；actor 非法或回环端口绑定失败由 `OperatorRuntime::start` 在进入 live loop 之前返回，已启动的资源由 RAII 关闭，stdout 仍未宣布 run。
- 启用成功后 stdout 多一行 `hr-host: operator http://127.0.0.1:<实际端口>/operator/v1`（无 token），live 最终 JSON summary 多一个可选的 `"operator"` 字段；未启用时旧输出结构不变。关闭/退出时先停止接受请求并撤销 capability，再进入 drain；drain 不再处理 operator 请求。

## 2. Capability 与线程边界

- `OperatorRuntime::start(&mut Host, actor, token, port)` 在 **Host 控制线程** 调 `Host::authorize_any_task_operator(actor)` 铸造 `AnyTaskOperator`，并仅保存在 `OperatorRuntime` 的私有字段；网络 accept/连接线程只读写有界 HTTP bytes，经有界队列转交原始请求，不持有 Host、capability 或 token。
- `hr-host` 主循环在同一控制线程调用 `OperatorRuntime::poll(&mut Host, now)`；其内部校验 token / Host / Origin / 请求模式后才调用 `Host` 既有公开生命周期方法。不存在 HTTP worker 直接改账本的路径。请求会唤醒主循环；无请求时不轮询更多业务状态。
- `OperatorRuntime::shutdown` 关闭 listener、清空待处理请求、调用 `Host::revoke_any_task_operator` 并覆写内存中的 token 缓冲。Drop 再保证线程回收。capability 本来就不在 checkpoint 里；重启必须重新显式配置/授权。

## 3. 传输与鉴权（本机 native 客户端，不是浏览器 API）

- 只监听 `127.0.0.1`，accept 后再次检查 peer IP 为 loopback；仅一个 `POST /operator/v1`，JSON 请求体 ≤2048 bytes。请求行 ≤2048 bytes、≤32 headers/4096 bytes、读取总 deadline 3 秒。活动连接 ≤16、待处理队列 ≤32；超限/超时的错误 JSON 不触达 Host。
- 必须同时满足：恰好一个 `Host: 127.0.0.1:<实际端口>`（或 `localhost:<实际端口>`，80 端口可省略）、**没有任何 `Origin` header**、恰好一个 `X-HRT-Operator: 1`、恰好一个 `Authorization: Bearer <token>`。token 用长度与逐 byte 异或常量时间比较；不读 query/cookie/URL 凭据。
- 拒绝任何带 `Origin` 的请求（包括同回环 origin）：这是给本机 CLI/受信嵌入者的 native 通道，不暴露 CORS/preflight、HTML 或脚本 UI；浏览器页面不能借用户已有会话调用它。Authorization 不是简单请求头，且没有任何 `Access-Control-Allow-*`。
- `POST /estop`、`GET /operator/v1` 等未支持 method/path 在此 listener 上只会得 `405 MethodNotAllowed` / `404 NotFound` JSON；operator 运行时不接管也不调用 `Signals::estop`，不能借它直接做 `Released` 或改变账本。
- Worker 层的坏 framing、超长行/体、content-length 问题直接 4xx，不进入 Host 也不产生 operator 审计事件；正常 framing 进入控制线程后的拒绝都走同一套固定错误码与审计。

## 4. 封闭的请求模式（无自由文本/模型 payload）

所有字段名、长度与类型封闭；多余字段、缺失字段、非整数 u64（负数/浮点/字符串）、未知 `op`/`resolution` 一律 `400 InvalidRequest`。请求不携带自然语言指令、坐标、脚本或权限。

| `op` | 必需字段（除 `op` 外） | Host 调用/语义 |
| --- | --- | --- |
| `list` | 无 | `Host::any_quarantined()`，按账本既有顺序列出全部当前隔离项，数量受 64×64 上限约束 |
| `stats` | `task_scope`, `task_id` | `Host::any_task_stats(TaskKey)` 只读；全零且 `last_active_us=null` 的统一零值视为 `404 UnknownTask` |
| `confirm` | `task_scope`, `task_id` | `Host::any_task_confirm(capability, task, now)`；成功发既有 `tool.task_confirmed`，有 quarantine/held/无 consumed 时按核心枚举拒绝 |
| `release` | `task_scope`, `task_id` | `Host::any_task_release(capability, task, now)`；成功发既有 `tool.task_released`；有 held 时 `InFlight` 且不动账本 |
| `resolve` | `task_scope`, `task_id`, `member_namespace`, `member_object`, `member_generation`, `resolution: "released" \| "consumed"` | `Host::any_task_resolve_quarantine(capability, task, identity, Resolution, now)`；只处理指定 task 下 quarantined 的该 identity，成功发既有 `tool.quarantine_resolved` |

所有 ID 为 JSON 整数且必须由 `Value::as_u64()` 精确落入 `u64`；task 身份是 `TaskKey{scope,id}`（id 为既有 task hash），member 身份是 `Identity{namespace,object,generation}`。wire 层不接收原始 task 文本，调用者自行按 `host::program::tools::task_hash` 计算 task id。

### 响应

- 成功统一 HTTP 200 `{"ok":true,"operation":"...",...}`：
  - `stats`: `task_scope`,`task_id`,`stats:{consumed,quarantined,held,last_active_us}`。
  - `list`: `count`,`entries:[{task_scope,task_id,member_namespace,member_object,member_generation,quarantine_reason,since_us}]`；`quarantine_reason` 是既有事件同形闭集 `uncertain` / `success_without_device_success` / `no_device_report` / `unconfirmed`。
  - `confirm`: `decision:"Confirmed"`,`consumed`。
  - `release`: `decision:"Released"`,`consumed`,`quarantined`。
  - `resolve`: `decision:"QuarantineResolved"`,`resolution:"released"|"consumed"` 及该 member 的数值 ID。
- 拒绝统一 `{"ok":false,"operation":"...","error":"<固定码>"}`，不 echo 请求字段/原文/token。HTTP/error 映射：
  - `401 Unauthorized`（缺/坏/重复 token，或已撤销 capability）；`403 ForbiddenHost` / `InvalidHost`(400) / `OriginNotAllowed` / `ForbiddenOperatorHeader`；`404 NotFound` / `MethodNotAllowed`(405) / `400 InvalidRequest`。
  - `stats` 不存在 task：`404 UnknownTask`。
  - 核心 `AnyTaskRefusal` 的 wire 码保留 Rust 变体拼写：`InFlight`, `Quarantined`, `NotQuarantined`, `NothingToConfirm`, `NothingToRelease`, `NoActiveSet` 等；除 `Unauthorized`(401)、`InvalidActor`(400)、`NoActiveSet`(404) 外为 `409 Conflict`。

## 5. 处置语义（严格复用 #161）

- `confirm` 只在无 quarantine、无 in-flight 且有 consumed 时成功；有隔离时返回 `Quarantined` 且账本不变。成功只是把该逻辑 task 的 consumed key 释放，之后新的显式调用可以重新使用同一 TaskKey；不会发设备动作。
- `resolve Released` 只解除该 member 的隔离。**不会自动重试/重放**：必须下一次显式 `any` 调用才可重新选同一 member。`resolve Consumed` 把该次不确定结果记作已发生并继续去重：下一次显式调用跳过该 member，选下一个。
- `release` 在有 live reservation 时始终 `InFlight` 且不修改账本、不发事件；ledger 到期/回执先按既有规则处理。成功清除该 task 的 consumed/quarantine，发既有 `tool.task_released`，不重放。
- 所有成功/拒绝均走现有 bus（没有第二账本）：成功读/处置追加 `operator.access`（`actor`,`operation`,`result:"ok"`,可有 task/decision）；所有控制线程拒绝追加 `operator.refused`（`operation`,`reason`,`authenticated`，已认证时带 `actor` 与 task 数值）。事件不含 token、Authorization、请求体原文或自由文本。生命周期成功另外保留原 `tool.task_confirmed` / `tool.task_released` / `tool.quarantine_resolved` / `tool.quarantined` 事件；durable audit/journal 对 `Other` kind 的脱敏规则照旧。

## 6. 验证入口与边界

- Headless 合成集成测试：`cargo test --manifest-path kernel/Cargo.toml --test any_operator_control`（recording device + 合成候选/External caller；无 Provider/Chrome）。覆盖真实 loopback TCP 的：未启用时无 operator 审计/控制效果且正常 quarantine 保持；真实 `hr-host` 二进制拒绝不完整 opt-in 且 stdout 为空；授权 stats/list 的 reason/since；有 quarantine 的 confirm 得 `Quarantined`；resolve Released 不自动重放、下一次显式调用才重选；resolve Consumed 保持去重；release held 得 `InFlight`、成功发 `tool.task_released`；坏 token/缺 header/坏 Host/Origin/坏 schema/未知 task/超长 body 拒绝且 stats/quarantine/acts 不变；审计事件不含秘密。
- 该套测试是控制面黑盒（raw TCP bytes）加真实 Host/RecordingDevice 的 headless harness，并由真实 `hr-host` 二进制覆盖 opt-in 参数门；完整 live 流程仍由同一 `OperatorRuntime::poll(&mut Host, now)` 接线（独立验证应同时跑二进制参数 smoke 与整套集成测试）。它没有运行 Chrome、真实 Provider 或真实 OS 输入，也不替代独立安全审查/CI/最终树验证。
- 剩余边界：这是 async 的既有 bus 审计，不是独立 durable operator 账本；启用前的拒绝（进程未监听）不产生事件。token 文件的操作系统 ACL/轮换由部署者负责，本模块只做有界读取与内存比较/覆写。本切片不实现 Any ledger 的 checkpoint 恢复（另属 W5-4），不改变 quarantine/reason/TTL/Claim 规则。
