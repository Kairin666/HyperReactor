# 2026-12-29 · 本地 OCR 算子接入 Trigger 共享验收场景

[设计、协议、证据与限制](../LOCAL-OCR.md) · 任务：task-3 / local-vision / 分支 dsh/local-vision-operator

**结论：** 新增独立 CUDA-only 本地 OCR worker（Python 3.14 + EasyOCR 1.7.2 + 已缓存 CRAFT / zh_sim_g2）和 Rust 子进程桥接。通过现有公共 API 的 in-process Program（ProgramCtx::change_frame / signal）接入真实 Host 的 change_watch 变化帧与语义门禁；未改 `host/mod.rs`、`triggers.rs`、契约或授权代码，未新增调度路径。这是可运行原型与验证夹具，不是已默认启用的生产路由。

## 交付

- `tools/local_ocr/ocr_worker.py`：stdin/stdout 换行 JSON、CUDA-only、显式显存预算、过期拒收、结构化结果与自测证据。
- `tools/local_ocr/fake_ocr_worker.py`：同协议无 GPU 的确定性替身，只用于 Rust 语义测试。
- `tools/local_ocr/make_fixture.py`：合成 960x540 UI 图（5 行已知文本，含“保存更改”）；无用户截图。
- `kernel/src/local_ocr.rs`：Rust 桥接（spawn / handshake / 严格字段校验 / 过期与预算复核 / 取消时杀子进程 / typed error），仅在 `lib.rs` 增量声明 `pub mod local_ocr;`。
- `kernel/tests/local_ocr_operator.rs`：8 个无 GPU 确定性测试 + 2 个 `#[ignore]` 真 GPU 测试。
- `tools/local_ocr/evidence/gpu-easyocr-2026-12-29.json` 与 `gpu-refusals-2026-12-29.json`：原始实测数据。

## 权限与数据边界

变化帧 → `ctx.change_frame()`（Host 已检查 RUN/VIEW/CAPTURE、已声明 feed/ROI、scene 与帧龄）→ 桥接把该帧 RGBA8(960x540 或 64x48) 放入本地子进程 stdin → worker 只返回结构化行 → 桥接校验 → `ctx.signal("ocr.result", ...)`（Host 在提交时再查时效、scene generation、SIGNAL 授权与取消）→ 下游 Signal Trigger。

下游 payload 恰好 7 个键：`kind, operator, generation, expires_at_ms, width, height, regions`；`regions[*]` 只有 `text, bbox, confidence`。不含像素/base64/路径/request_id/内存指标/凭据。worker 禁下载、不开 socket；预算由 `torch.cuda.set_per_process_memory_fraction` 硬限，且加载前后复核 allocated/reserved/peak；失败显式返回 `cuda_oom / vram_budget_exceeded / vram_insufficient / cuda_unavailable`，不会退 CPU。结果中的 `generation` 是变化的帧序号回显（不是 Host 私有 scene generation）；Host 自己的时效/代次门禁独立生效。

## 真实推理证据（本机，RTX 4060 Laptop GPU 8 GiB，Windows 11 x86_64）

- 环境实际值：Python 3.14.4，torch 2.14.0.dev20260613+cu126，CUDA runtime 12.6，EasyOCR 1.7.2（本机安装串如此）；缓存 `craft_mlt_25k.pth` + `zh_sim_g2.pth`（`~/.EasyOCR/model`）。
- 模型加载（不含 Python/torch import）`load_ms = 1478.49`；加载后 allocated 102.84 MiB、reserved 148.0 MiB；`mem_get_info` 总 8187.5 MiB、加载前可用 7106.0 MiB。
- 6 次合成 UI 推理：首跑 368.29 ms；热跑 wall = 147.58 / 154.303 / 152.847 / 158.52 / 155.441 ms（热 P50 154.303 ms，max 158.52 ms）。inference_ms 与 wall 相差约 1 ms 内。这些数字不含 Python 启动和 torch/EasyOCR import。
- 每次推理峰值：allocated peak max 400.99 MiB，reserved 436.0 MiB，torch 报告 free 6646.0 MiB（相对加载前 7106.0 下降约 460 MiB，含 CUDA context/cache）。
- 准确率：6/6 次恰好识别全部 5 行 ground truth（4 英 + 1 中文）；min per-run char accuracy = 1.0；逐行 confidence 0.7285 / 0.7767 / 0.7956 / 0.9292 / 0.9705。仅小型合成高对比 UI 的健全性检查，不是通用 OCR 精度声明。
- 显式拒收实测（同样真实 worker）：预算 64 MiB → 模型加载期 OOM，exit 6，`cuda_oom`（含进程启动约 11.7 s）；256 MiB → 模型已加载、推理期 OOM，exit 6，`cuda_oom`（约 7.1 s）；100000 MiB → 加载前拒收，exit 3，`vram_insufficient`（free 7106.0 MiB < budget，约 11.4 s）；`CUDA_VISIBLE_DEVICES=-1` → exit 2，`cuda_unavailable`（“CPU OCR fallback is not permitted”，约 2.3 s）。

## 验证矩阵（真实 Host + 真实子进程桥接 + 同协议 worker）

命令（确定性，无 GPU）：`cargo test --offline --locked --manifest-path kernel/Cargo.toml --all-features --test local_ocr_operator -- --test-threads=1` → **8 passed, 0 failed, 2 ignored**。

| 场景 | 测试 | 结果 |
| --- | --- | --- |
| 正常结构化交付 | local_ocr_result_reaches_signal_listener_with_structured_scope | 真实变化检测 → change_frame → worker → signal delivered 1；listener 收到恰好 7 键安全 payload；generation=emitted frame_seq；无像素/路径；cloud 请求 0 |
| 慢回（证据过期） | slow_ocr_reply_is_refused_when_change_evidence_expires | worker 250 ms 后回文本；Host 时钟已过 300 ms 帧龄 → delivered 0；intent.refused op=signal reason=stale_frame_evidence；listener fires 0；无重试 |
| 代次过期（scene 变化） | ocr_result_from_a_superseded_scene_generation_is_refused | OCR 在途时 device push Scene(epoch+1, generation+)；旧结果计算完成但提交被 Host 拒绝（delivered 0, stale_frame_evidence） |
| 中途撤权 | revoking_signal_mid_flight_blocks_the_ocr_result_at_commit | change_frame 之后撤销 SIGNAL，RUN 尚在；结果 signal delivered 0；listener fires 0 |
| 高优先取消 + 另一有序任务推进 | high_priority_management_cancels_the_slow_ocr_worker_while_an_ordered_peer_commits | priority 250 System manager 先于 ordered peer 触发并执行 `revoke T1 run`；peer click 41 提交 Success；OCR round 得 ProgramCancelled + RoundAborted；5 s sleeping worker 在 <2 s 内被杀；无结果信号 |
| 显式云端回退 | local_ocr_failure_escalates_explicitly_to_a_cloud_fallback_only_when_configured | cuda_oom 后 `ocr.failed` delivered 1 → 仅一个 ScriptedTransport 请求，含失败码、`cpu_fallback:false`、`explicit_cloud_only`，无 image/base64；未注册 fallback 时 delivered 0 且 0 请求 |
| 派发前过期 | bridge_pre_rejects_expired_requests_before_touching_the_worker | Expired(expired_before_dispatch)，未推理 |
| 启动拒收映射 | bridge_maps_explicit_startup_refusals_without_silent_cpu_retry | 5 种 code 各自映射为 typed error；资源类拒收分类正确；无 CPU 重试 |

真 GPU 测试（`--ignored --test-threads=1`）：**2 passed**，连续两次均通过（一次约 19 s）：真实 EasyOCR CUDA 推理经真实 ProgramCtx 投递 5/5 行、预算/代次/expiry 回显正确、0 云端调用；64 MiB 与 1,000,000 MiB 预算分别经桥接收到 `cuda_oom` 与 `vram_insufficient`，子进程被回收。

## 已知限制与注意事项

- **冷启动**：8 s 有效期在忙时出现过 `expired_before_dispatch`（worker 自报 load_ms 约 1.6 s，但 Python+torch import+load 总耗时超过 8 s）。这是正确拒收，不是数据错误；真 GPU 正常路径测试因此用 60 s 有效期/帧龄。生产应预热或复用持久 worker；当前测试程序每轮 spawn 一个。
- **不是 Managed/沙箱隔离**：Python 子进程与用户同权限，由受信 Program 代码启动；未用 Managed Runner。未审阅 worker 不应运行。
- **非全链集成**：不改调度、契约、授权；in-process Program 是测试夹具，未做成默认配置。worker 单请求串行、无批处理/池。
- **VRAM 预算仅本进程 torch 分配器**；不是 OS GPU 分区，不预留其他进程；预检 free ≥ budget 是保守近似，硬件/版本变动需重测。
- **Host 信号门禁**覆盖帧龄、scene generation、授权和取消；同一 scene 内的更新帧不自动使旧 round 的 signal 过期；本夹具用 `max_inflight=1` 有序调度，下游仍需检查 `generation/expires_at`。未加跨 round 单调消费者守卫。
- **云端回退**是显式注册的 `ocr.failed` → LLM Trigger 文本升级，使用离线 ScriptedTransport；未调用真实供应商、未计量 token、未把帧发到云端视觉路由。
- 仅在本机 Windows 11 x86_64 + 上述 Python/torch/EasyOCR 版本与缓存模型上验证；未测试 Linux/macOS、其他模型、真实界面字体/DPI、小字、暗色、私密窗口或对抗图像；合成 fixture 依赖 Windows 字体，其他 OS 需字体回退。
- 未使用付费 API、真实账号、私有截图或凭据；提交证据不包含本机用户目录。

## 回退

纯增量改动；`git revert` 该 commit 即可移除 `tools/local_ocr`、`kernel/src/local_ocr.rs`、`lib.rs` 一行模块声明、新测试和两份文档。既有 `change_watch` 共享场景基线用例仍通过。
