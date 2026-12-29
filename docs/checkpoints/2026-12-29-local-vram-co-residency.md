# 2026-12-29 · 本地 OCR + 音频联合驻留显存与预算实测（含修复后验证）

**结论：在 RTX 4060 Laptop 8 GB 上，本地 EasyOCR CUDA worker 与 faster-whisper tiny GPU 音频 worker 同时驻留，修复前分支上以 additive driver 完成 50 对交替/并发请求（100 个实测请求、1 对 warm-up；100/100 成功）；整卡 `nvidia-smi memory.used` 的采样观测峰值 1891 MiB（1.847 GiB），低于 5.5 GB 目标；6/6 显存预算/CUDA 隐藏拒收均以 typed error + 非零 exit 拒绝，未观察到 CPU 回退或成功结果。测量后已合入 audio-impl 修复 `178e43d9`（merge `f37725f7`）：修复后的原样 `serve-jsonl` 在同一进程/同一驻留 backend 连续两次 `transcribe` 均成功，finals/acks 与 driver 相同；修复后 5+5 小规模探索性复跑峰值为 1866 MiB（20/20 成功），修复后拒收复跑 6/6。纯云端 VLM 只做了离线 token 规模估算，云端延迟/成功率/计费均 NOT TESTED。**

本文件是 task-11 的验收记录，并按 lead / reviewer-vram 初审意见更新为最终集成分支版本。工作树 `dsh/vram-co-residency`：原始测量基线合并 `cf70b536`（vision `d970f67d` + audio `617c1892`）；随后把 audio-impl 在 `dsh/local-audio-stream` 的修复 `178e43d9` 合入（merge commit `f37725f7`），同一分支现含该修复。本任务新增 [tools/local_combo/](../../tools/local_combo/README.md) 与本报告；未自行修改两个上游工具的语义或上游文件，合入的修复是上游已提交的变更。未调用任何付费或云端模型 API，未使用密钥。

## 1. 被测、环境与输入

| 项 | 实测环境 |
| --- | --- |
| 主机 | Windows 11 10.0.26200，AMD64，32 个逻辑 CPU；RTX 4060 Laptop GPU，`nvidia-smi` 总显存 8188 MiB（torch 报 8187.5 MiB），driver 610.62 |
| OCR worker | 系统 Python 3.14.4 + torch `2.14.0.dev20260613+cu126`（CUDA runtime 12.6）+ EasyOCR 1.7.2；缓存 `craft_mlt_25k.pth` / `zh_sim_g2.pth`（quantize=true），`model_dir=~/.EasyOCR/model`，下载禁用；预算 `--vram-budget-mib 1024` |
| ASR worker | 外部缓存 venv Python 3.14.4；faster-whisper 1.2.1 + CTranslate2 4.9.5 + numpy 2.6.0；模型 `tiny`，float16，`--device cuda --gpu-budget-mib 3072 --language en`；Silero VAD ONNX 在 CPU；`device_policy=explicit_selection_no_fallback`；CUDA 12 DLL 目录由 `--cuda-libs-dir`（`HR_AUDIO_CUDA_LIBS_DIR`）提供 |
| OCR 输入 | `tools/local_ocr/make_fixture.py` 内存渲染的 960×540 合成 UI，RGBA8 2,073,600 B，SHA-256 `ffd7892d…e036f`，base64 2,764,800 字符；真值 5 行：`Account Settings` / `Display name: Alice Example` / `Save Changes` / `Progress 87%` / `保存更改` |
| ASR 输入 | 合成 Windows SAPI 英文 WAV `<HR_LOCAL_AUDIO_CACHE>/audio/sapi-en-open-settings.wav`，113,166 B，SHA-256 `024d99d9…c8a6fcd`，3.535 s，16 kHz 单声道 PCM16；期望终稿 `Please open the settings and check the network status.` |

缓存、模型、WAV 路径只来自 env/参数；合成帧不落盘截图、WAV 不复制进仓库，证据只留哈希/元数据与合成输入的结构化识别结果。具体缓存与模型哈希见上游 [audio model-manifest](../../tools/local_audio/evidence/model-manifest.json) 与 [OCR 文档](../../docs/LOCAL-OCR.md)。

### 1.1 `serve-jsonl` 一次性限制、修复合入与修复后验证

**修复前（原始测量分支 `cf70b536` / audio `617c1892`）**：上游 `serve-jsonl` 只能成功 `transcribe` 一次。

- 原始反例：[upstream-serve-jsonl-two-transcribes-2026-12-29.json](../../tools/local_combo/evidence/upstream-serve-jsonl-two-transcribes-2026-12-29.json)。同一进程依次 `transcribe` 两次：第一次 `transcribe_result` 成功（560.505 ms，1 个 final），第二次 `{"event":"error","code":"PipelineClosedError"}`；`shutdown` 后进程 exit 0。
- 根因：原 `_cmd_serve_jsonl` 只构建一个 `LocalAudioWorker`；`run_wav()` 末尾 `worker.finish()` → `LocalAudioPipeline.flush()` 会 flush VAD 并置 `_closed=True`，下一次 `transcribe` 的 `ingest` 因而抛 `PipelineClosedError`。

按当时任务约束不改上游。**原始 50 对 canonical 实测使用新增的 [asr_resident_driver.py](../../tools/local_combo/asr_resident_driver.py)**：仍用上游 venv/类/模型，`FasterWhisperBackend`（CUDA 模型）只加载一次并驻留；每个 `transcribe` 请求构造新的上游 `LocalAudioWorker` + `SileroVad`（等价于每个请求一次独立 utterance 的 pipeline/VAD，共享同一 backend）。ready/transcribe/stats/shutdown 的 JSONL 字段与上游一致，`transcribe_result` 多一个 `driver` 标记；自报 backend 级 latency/vram/process 跨请求累计，host/bridge 统计来自本次 session。

**修复与合入（测量之后）**：audio-impl 在 `dsh/local-audio-stream` 提交 **`178e43d9`**（"Fix serve-jsonl to reuse resident ASR backend across requests"）：同一加载一次的 backend + 每请求新的 VAD/pipeline/queue/bridge/host mirror，`run-wav` 保持一次性，并加确定性与真实 CPU sherpa CLI 回归测试。lead 要求复跑后，该提交已合入本分支，merge commit **`f37725f7`**（“Merge fixed local-audio serve-jsonl (178e43d9) into vram integration”）；最终集成分支 HEAD 包含 `178e43d9`。`combo_bench.py` 默认 `--asr-transport upstream` 现在直接启动原样 `python -m local_audio serve-jsonl`；`--asr-transport driver` 仅用于复现修复前 canonical 证据。拒收用例始终使用**原样**上游 CLI。

**修复后实测（真实 CUDA，见 [serve-jsonl-fixed-verification-2026-12-29.json](../../tools/local_combo/evidence/serve-jsonl-fixed-verification-2026-12-29.json)，18/18 checks 通过）**：在同一 worker 子进程里连续发两次 `transcribe`（另发 `stats`、`shutdown`），并用同一脚本另起 driver 进程做对照。

| 会话 | 事件序列 | 两次 transcribe wall ms | stats 中 PID | `load_ms` | 每次 transcribe 后 `latency_ms.final.count` |
| --- | --- | --- | --- | --- | --- |
| 修复前 `617c1892`（已保存反例） | ready, transcribe_result, **error PipelineClosedError**, bye | [560.505] | — | — | — |
| **修复后原样 `serve-jsonl`** | ready, **transcribe_result, transcribe_result**, stats, bye | **1094.720 / 322.370** | `[33484]` | `[2284.768]` | `[1, 2]` |
| additive driver（新进程对照） | ready, transcribe_result, transcribe_result, stats, bye | 551.045 / 344.698 | `[44892]` | `[9192.762]` | `[1, 2]` |

修复后原样 CLI：两次 final 都是期望句，无 error，exit 0；ready、两次 transcribe 的 stats 与最后 stats 全为同一 PID `33484`、`load_ms` 只有一个值 `2284.768`、final decode 计数累计 1→2，且响应中没有 driver 标记（证明确实走产品 CLI，不是 workaround）。与 driver 相比：final payloads（text/utterance_id/revision）、event_counts 与 acks 完全一致；两者各自在会话内 PID/load_ms 不变。旧反例文件未被覆盖。未在修复后 CLI 上重跑完整 50 对，只做了 §2.4 的 5+5 探索性 smoke。

## 2. 联合驻留实测：50 对交替 + 并发请求（canonical，修复前分支 + additive driver）

命令（环境变量见 [README](../../tools/local_combo/README.md)；canonical 实测时还没有 `--asr-transport` 开关，等价于现在的 `--asr-transport driver`）：

```powershell
python tools/local_combo/combo_bench.py residency --asr-transport driver --alt-rounds 20 --conc-rounds 30 --warmup 1 --tag 2026-12-29
```

流程：先启动 OCR 并等到 ready（采样约 12 s 后），再启动 ASR 并等到 ready（两者同时驻留）；1 对 warm-up（不计入统计）后，做 20 对交替顺序请求（奇数轮 OCR→ASR，偶数轮 ASR→OCR），再做 30 对并发请求（两线程用 barrier 同时发往各自 worker；每个 worker 协议内一次仅一个 in-flight）。共 50 个实测 round，每 worker 50 个实测请求，加 2 个 warm-up；证据含 102 条请求记录（`requests`）和 297 条 ~200 ms 采样（`samples`）。两个 worker 均正常 exit 0（ASR 0、OCR 0），无 stderr 警告。canonical 证据的 `config` 没有 `asr_transport` 字段（当时脚本尚无此开关），其 `transcribe_result` 带 `driver` 标记，对应 driver 路径。

### 2.1 整卡 VRAM：基线 → 逐 worker 加载 → 负载采样峰值

整卡 `nvidia-smi --query-gpu=memory.used,memory.free,utilization.gpu`（MiB；采样线程约 200 ms 目标间隔；`stage_summary` 的 min/median/max 按采样开始前的阶段标签分组）。**采样对齐与边界**：297 行 `mono_ms` 起始间隔为 min 200.64 / p50 204.195 / p95 206.559 / max 221.686 ms。采样线程先取 `mono_ms` 与 `stage`，再调用 `gpu_query()`；`utc` 与 psutil 字段在 nvidia-smi 返回后才读取——由 `utc` 与基线 marker 复算，后者约晚 52.6–105.1 ms（median 56.1 ms；297 条样本均有 `utc`）。因此边界行可带上一阶段标签却已看到新进程：最后一条 `baseline` 行（`mono_ms` 1227.177）已有 OCR PID 16388、RSS 8.02 MiB，但 GPU used 仍为 1071；此前 6 条 `baseline` 行无 OCR pid，baseline 中位数仍为 1071（直接快照也是 1071）。下表 `baseline` 的 7 条含该边界行。

| 阶段 | 采样数 | used min / median / max MiB | free min MiB | util max % |
| --- | ---: | --- | ---: | ---: |
| baseline（仅系统/桌面 GPU 客户端，含1条边界行） | 7 | 1071 / 1071 / 1071 | 6886 | 0 |
| `ocr_loading` | 59 | 1071 / 1088 / 1267 | 6690 | 16 |
| `ocr_loaded_idle`（仅 OCR 驻留） | 6 | 1327 / 1327 / 1327 | 6630 | 16 |
| `asr_loading` | 36 | 1327 / 1327 / 1506 | 6451 | 0 |
| `asr_loaded_idle`（OCR+ASR 双驻留空闲） | 6 | 1506 / 1506 / 1506 | 6451 | 0 |
| `warmup`（首个 OCR + ASR 请求） | 6 | 1762 / 1804 / 1884 | 6073 | 29 |
| `alternating`（20 对顺序） | 70 | 1842 / 1842 / 1874 | 6083 | 56 |
| `concurrent`（30 对同时发） | 92 | 1842 / 1842 / **1891** | 6066 | 91 |
| `final_idle`（全部请求后空闲） | 6 | 1852 / 1864 / 1864 | 6092 | 50 |
| `shutdown` | 9 | 1081 / 1623 / 1859 | 6098 | 0 |

直接快照（不经过采样线程，raw nvidia-smi `memory.used / memory.free`）：baseline `1071 / 6886` → OCR 加载后空闲 `1327 / 6630`（+256）→ ASR 加载后空闲 `1506 / 6451`（较 baseline +435；较 OCR 驻留 +179）→ 全部请求后 `1859 / 6098` → 两 worker 退出后 `1081 / 6876`（约回到 baseline，剩余 +10 为同机桌面 GPU 客户端波动）。这里的 free 是 **nvidia-smi 原始 `memory.free` 字段**；它不是 `total - used`：raw used+free = 7957 MiB，而 total=8188 MiB，差 231–232 MiB（reserved/unreported）。ASR 自报的 `free_mib` 是上游用 `total_mib - system_used_mib` 推算的另一个数（见本节末尾），不要与 raw free 或采样器的 “free 最低” 并列。

**判据（基于采样观测）**：全运行整卡 used 的采样最大值 **1891 MiB = 1.847 GiB**，raw nvidia-smi free 最低 **6066 MiB**；相对 baseline 中位数 1071 MiB 的增量为 **+820 MiB**。

- 5.5 GiB = 5632 MiB：1891 ≤ 5632，余量 3741 MiB → **观测通过（PASS）**。
- 5.5 GB（十进制）= 5245.2 MiB：1891 ≤ 5245.2 → **观测通过（PASS）**。
- 这是含非 benchmark 桌面 GPU 客户端（baseline 已约 1.05 GiB）的**整卡**采样峰值，不是仅两个 worker 的增量。
- **峰值是约 200 ms 网格上的观测，不是精确瞬时最大值**：1891 只在 `concurrent` 的一条样本出现（`mono_ms` 55351.623，raw free 6066）；紧邻前后样本均为 1859（free 6098）；`warmup` 最大已到 1884，`alternating` 最大 1874。网格之间更短的尖峰不能被排除，因此这里称“采样观测峰值”，不称精确瞬时峰值。

**各 worker 自报（不同口径，不能简单相加）**：

| Worker | 预算 | 自报峰值/关键值 | 口径 |
| --- | ---: | --- | --- |
| OCR | 1024 MiB | ready 时 allocated 102.84 / reserved 148.0 MiB；51 个结果中 `peak_allocated_mib` 最大 **400.99**、`reserved_mib` 最大 **436.0**、`allocated_mib` 最大 110.96（最后 allocated 110.96 / reserved 436.0） | torch caching allocator，逐结果 `.memory`，per-process |
| ASR | 3072 MiB（保守最低需求 512） | 自有 before-load baseline 1327 → load 后 1506，`delta_load_mib` **179**；`delta_peak_observed_mib` 最大 **532**（≈1327+532=1859）；最终 `system_used_mib` 1859 | 整个 GPU 的 `nvidia-smi used` 相对其加载前 baseline 的 delta；**不是** per-process 独占显存 |

**ASR 自报 `vram.free_mib` 的口径**：上游用它自己查询的 `total_mib - system_used_mib` 推算：ready 时 6682 = 8188−1506；final 时 6329 = 8188−1859。它不是 nvidia-smi 的 `memory.free` 原始字段；同阶段整卡采样器 raw free 为 `asr_loaded_idle` 6451（阶段最小值）、final 直采快照 6098；raw used+free 合计 7957，比 total 8188 少 231–232 MiB（reserved/unreported）。因此本节上文的 “free 最低 6066” 是采样器的 raw nvidia-smi free，而 ASR 自报的 6329 只是 worker 推算值，两者不可混用或直接相减。OCR 的 torch 峰值 400.99 MiB、ASR 的整卡 delta 峰值 532 MiB 与整卡 used 1891 MiB 的关系受桌面客户端与采样时刻影响；target 判定以整卡 used 观测峰值为准。**自报字段滞后注记**：`stats().vram.delta_peak_observed_mib` 在各快照中最大 532；另有一条 `asr-conc-030` 的 `stats().vram` 为 `system_used_mib 1864 / delta_now_mib 537 / delta_peak_observed_mib 532`（`stats()` 先取 `_sample_vram` 更新 peak，再进行第二次查询得到 used，因而同快照字段可滞后）。该自报字段不用于 target 判定；target 用采样器的整卡 used 观测峰值 1891。

### 2.2 延迟、成功率与识别结果

`client_latency_ms` 为从写请求行前到解析响应行的墙钟（含管道/JSON；canonical 的 ASR 还含 driver 每请求构造新的上游 VAD/pipeline）；OCR 的 worker 内部 latency 为 EasyOCR 推理；ASR 的 `worker_wall_ms` 为 `run_wav` 墙钟（不含 VAD 构造），`final_decode_ms` 为最后一次 final 解码。统计不含 warm-up；P99 用最近秩 `ceil(q*n)-1`。

| Worker | 阶段 | n | 成功 | client P50 | P95 | P99 | max | mean | worker 内部 P50 / P95 / P99 |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| OCR | 全部 | 50 | 50/50 | **225.067** | 250.855 | 264.282 | 264.282 | 216.56 | 推理 198.960 / 211.029 / 217.057 |
| OCR | alternating | 20 | 20/20 | 190.633 | 217.826 | 233.700 | 233.700 | 192.051 | 推理 160.565 / 172.765 / 175.981 |
| OCR | concurrent | 30 | 30/30 | 230.566 | 257.216 | 264.282 | 264.282 | 232.898 | 推理 203.718 / 214.561 / 217.057 |
| ASR | 全部 | 50 | 50/50 | **604.304** | 664.162 | 692.286 | 692.286 | 586.801 | `worker_wall` 482.929 / 507.458 / 522.129；final decode 39.086 / 44.061 / 45.008 |
| ASR | alternating | 20 | 20/20 | 527.901 | 566.051 | 569.416 | 569.416 | 527.484 | `worker_wall` 392.451 / 422.434 / 439.319；final decode 39.104 / 43.688 / 43.732 |
| ASR | concurrent | 30 | 30/30 | 616.908 | 680.882 | 692.286 | 692.286 | 626.346 | `worker_wall` 491.227 / 521.906 / 522.129；final decode 38.791 / 44.572 / 45.008 |

（单位均为 ms。OCR 逐项极值：min 171.685、max 264.282；ASR client min 496.759、max 692.286。）

- **并发确实重叠**：30/30 个 concurrent round 的两请求区间重叠 >0；overlap min 216.847 / P50 230.576 / max 264.292 ms；pair wall P50 616.917 / P95 680.891 ms。ASR 在并发负载下 client P50 比交替时高约 89 ms（616.9 vs 527.9），OCR 高约 40 ms（230.6 vs 190.6）。
- **warm-up（不计入上表）**：OCR 479.088 ms、ASR 781.46 ms，均成功；比稳态慢，说明首请求有冷启动/预热成本。
- **启动**：OCR spawn→ready 12071.2 ms，worker 自报 load_ms 2162.79；ASR spawn→ready 7240.9 ms，自报 load_ms 6563.709（共享主机加模型加载；非请求延迟）。
- **识别正确性**：OCR 50/50 成功，每响应 5 个 region、5/5 行严格匹配，合计 250/250 行、`char_accuracy` 全为 1.0，request/generation/expires 回显 50/50，50 次识别文本完全一致（同一 5 行文本；payload 的 token 计数也全同，但 chars/bytes 有 1 位波动，见 §4.1）。ASR 50/50 成功，50 次 final 文本均为 `Please open the settings and check the network status.`（normalized exact 50/50、每次 1 个 final、7 个 partial）；无失败请求。
- 注：ASR `client_latency_ms` 比 `worker_wall_ms` 高约 120 ms，主要来自 driver（以及修复后上游同上结构的每请求 session）的每请求 `SileroVad` 构造、WAV 解码、响应 JSON 序列化与管道；两者都不把 session 构造计入 `worker_wall_ms`。

### 2.3 进程 RSS / CPU（psutil）与 worker 自报进程

外部 psutil 采样器对两个 worker 的 Python 进程树求和（Windows venv launcher 是真实解释器的父进程；排除 nvidia-smi/conhost 临时子进程）；包含启动、模型加载、warm-up、全部实测请求与退出前阶段。RSS 含解释器与模型。CPU 口径必须区分：**末样本累计**是进程创建至最后样本的 user+system 秒；**窗口增量**是末样本累计减首样本累计；全窗平均 % 用窗口增量除以首末样本窗时长（单核=100%，多线程可超过 100%）。canonical 中 OCR 首样本累计为 0.000，故其窗口增量恰等于末样本累计 171.0 s；ASR 首样本已有累计 0.125 s（user 0.047 + sys 0.078），末样本累计 26.079 s，窗口增量 25.954 s；58.5% 由 25.954/44.375 得出，**不是** 20.188+5.891 的算术和（那是 26.079）。

| Worker | RSS 峰值 MiB | 双驻留空闲中位 RSS MiB | 最后采样 RSS MiB | 末样本累计 CPU user+sys s | 窗口增量 s（首样本累计） | 采样窗 s | 全窗平均 %（单核） | 最大线程数 | worker 自报最后 process |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| OCR | **1281.49** | 849.83 | 1079.57 | 125.828 + 45.172 = **171.0** | **171.0**（首样本 0.000） | 58.644 | **291.6 %** | 103 | 无自报 process（worker 无 stats op） |
| ASR | **1045.17** | 250.59（仅首次推理前；final_idle 992.91） | 593.32（退出阶段采样） | 20.188 + 5.891 = **26.079** | **25.954**（首样本 0.125） | 44.375 | **58.5 %** | 39 | 最终 `stats().process`：RSS 989.05 MiB、CPU 20.047+5.844=25.891 s、36 线程 |

分阶段 CPU 均值（单核 %）：OCR warm-up 329.2%（3.36 s / 1.021 s）、alternating 419.8%（59.344 / 14.135）、concurrent 523.7%（97.39 / 18.597）；ASR warm-up 72.0%（0.735 / 1.021）、alternating 61.4%（8.673 / 14.135）、concurrent 82.8%（15.391 / 18.597）。OCR 的 torch 推理用大量线程，CPU 明显高于 ASR。关于 RSS 阶段：ASR 在首次推理前（`asr_loaded_idle`）的 6 条样本均为 250.59 MiB（≈0.245 GiB）；warm-up 开始推理后 RSS 上升（阶段样本 250.59 → 503.92 → 762.42 → 764.63 → 791.86 MiB），全部请求后的 `final_idle` 6 条全为 992.91 MiB（≈0.970 GiB）；全程峰值 1045.17 MiB（≈1.02 GiB）。因此不要把首次推理前的 0.25 GiB 当作推理后的空闲 RSS。OCR 全程 RSS 峰值约 1.25 GiB。

（证据字段：canonical `summary.process.psutil_sampler` 的 `cpu_total_s_over_sample_window` 即窗口增量；末样本累计需由原始 samples 的 user+sys 相加，或由首/末累计重算。此次同时更新脚本，后续运行会在 summary 额外记录 `cpu_total_s_first_sample_cumulative` / `cpu_total_s_last_sample_cumulative` 与 `cpu_total_definition`；canonical 证据是旧脚本生成的，仍以原始行复算为准。ASR 自报的 `stats().process` CPU 同样是 psutil 自 worker 进程创建起累计的 `cpu_times`（最终 25.891 s），不是本表的窗口增量；它与外部采样器时刻不同，数值接近但口径不同（外部窗口增量 25.954 s、末样本累计 26.079 s），不可混为同一量。）

### 2.4 修复后小规模复跑（最终集成分支，原样 `serve-jsonl`；探索性 smoke，不并入 canonical）

命令：`python tools/local_combo/combo_bench.py residency --asr-transport upstream --alt-rounds 5 --conc-rounds 5 --warmup 1 --tag post-fix-2026-12-29`。证据：[co-residency-post-fix-2026-12-29.json](../../tools/local_combo/evidence/co-residency-post-fix-2026-12-29.json)、[requests-post-fix](../../tools/local_combo/evidence/requests-post-fix-2026-12-29.csv)、[samples-post-fix](../../tools/local_combo/evidence/samples-post-fix-2026-12-29.csv)。**统计边界：每 worker 仅 n=10 个实测请求（5 对交替 + 5 对并发，另 1 对 warm-up）；P95/P99 常与最大值重合，只是探索性描述，不与 canonical n=50 合并，也不作为独立 SLA。** 该 run 的 config 记录 `asr_transport: upstream`，ASR argv 为 `<venv python> -m local_audio serve-jsonl … --gpu-budget-mib 3072`。

| 项 | 修复后 smoke 观测（n=10） |
| --- | --- |
| 成功率与文本 | OCR 10/10（每请求 5/5 行严格匹配，总 50/50 行）、ASR 10/10（final 均为期望句）；100% 成功；两 worker exit 0 |
| 整卡 VRAM（采样观测） | baseline 1063 → OCR 空闲 1310 → ASR 空闲 1488 → **采样峰值 1866 MiB**（1.822 GiB；相对 baseline +803；raw free 最低 6090）；warm-up、alternating、concurrent 三阶段各自最大均为 1866（峰值首次出现在 warm-up；最终空闲 1834，退出后 1063）。5.5 GiB 与 5.5 GB 十进制两阈值均 PASS（基于采样观测，123 条样本） |
| 自报 | OCR：peak allocated 400.99 / reserved 436.0 MiB（预算 1024）；ASR：delta load 178、delta peak 524、最终 system_used 1834（预算 3072）。ASR 自报 free 是 total−used：ready 6700、final 6354；raw nvidia-smi free 在 asr_loaded_idle 6468 / final 阶段最小 6122，不要混用 |
| 延迟 client（ms） | OCR P50 195.888 / P95 227.939 / P99 227.939 / max 227.939（min 159.853，mean 200.357）；ASR P50 499.704 / P95 609.611 / P99 609.611 / max 609.611（min 454.071，mean 526.789）；ASR `worker_wall` P50 354.267，final decode P50 34.832 |
| 交替 vs 并发 P50（ms） | OCR 177.209 vs 222.725；ASR 463.012 vs 573.102；并发重叠 5/5 >0，overlap P50 222.733（min 219.089 / max 227.953）；pair wall P50 573.109 / P95 609.622；warm-up OCR 419.753 / ASR 710.307 |
| 后端复用直接证据 | ready 与全部 10 个实测 ASR 请求的 stats 中 PID 均为 `40320`；这 10 个实测请求的 `load_ms` 都是 `4864.804`；final decode 计数从 warm-up 的 1 起累计到实测的 2..11；这一 run 首次请求至最后全部复用同一 backend。§1.1 的新进程验证则精确看到 [1,2] |
| RSS/CPU（短窗） | OCR：峰值 RSS 1285.65 MiB，RSS 双驻留空闲中位 851.32；窗口增量 40.563 s（首样本累计0.016 → 末40.579） / 23.05 s = 176.0% 单核，max 105 线程；ASR：峰值 RSS 884.16 MiB，空闲中位 250.35，窗口增量 5.843 s（首0.063 → 末5.906） / 15.304 s = 38.2%，max 39 线程；ASR 自报 final RSS 880.3 MiB、CPU 4.062+1.781=5.843 s、36 线程（自报 `cpu_times` 从 worker 创建起累计，数值恰与外部窗口增量 5.843 s 相同；外部末样本累计为 4.109+1.797=5.906 s，首样本 0.063 s，窗口增量=5.906−0.063=5.843 s） |

结论：在最终集成分支上，原样 `serve-jsonl` 能连续复用同一驻留 backend，VRAM 行为与修复前 canonical（driver）结论一致（本次观测峰值 1866 vs canonical 1891 MiB，均远低于 5.5 GB 阈值）。此复跑样本小、host 负载不同，不与 canonical 的延迟分布直接比较，也不替代完整 50 对统计。

## 3. 预算拒收与无 CPU 回退（真实进程）

canonical 命令 `python tools/local_combo/combo_bench.py refusals --tag 2026-12-29`。ASR 用例用**原样** `python -m local_audio serve-jsonl`；OCR 用原样 `tools/local_ocr/ocr_worker.py`。每个用例 stdin 启动后即关闭，记录 stdout JSON、exit code、耗时、GPU before/after。

| 用例 | 预算/场景 | exit | 观察到的 typed code | 耗时 ms | GPU before→after used MiB |
| --- | --- | ---: | --- | ---: | --- |
| `asr_gpu_budget_64mib` | ASR tiny，`--gpu-budget-mib 64` | 4 | `budget_below_required`（details: device cuda, model tiny, required_min_mib 512, gpu_budget_mib 64, refused true, reason budget_below_required） | 286.4 | 1063→1063 |
| `asr_gpu_budget_omitted` | ASR cuda，未给预算 | 4 | `gpu_budget_required`（details: device cuda, model tiny, required_min_mib 512, gpu_budget_mib null） | 205.1 | 1063→1063 |
| `asr_hidden_cuda` | ASR，`CUDA_VISIBLE_DEVICES=-1`，预算 3072 | 4 | `cuda_unavailable`（details: device cuda） | 352.6 | 1063→1063 |
| `ocr_vram_budget_64mib` | OCR，`--vram-budget-mib 64` | 6 | `cuda_oom`（details: budget_mib 64, phase model_load；message: `CUDA out of memory. Tried to allocate 18.00 MiB … 64.00 MiB allowed …`） | 9831.4 | 1063→1063 |
| `ocr_vram_budget_100000mib` | OCR，`--vram-budget-mib 100000`（高于可用） | 3 | `vram_insufficient`（message: `free VRAM 7106.0 MiB is below the declared budget 100000 MiB`；details budget 100000 / free 7106.0 / total 8187.5） | 6128.0 | 1063→1063 |
| `ocr_hidden_cuda` | OCR，`CUDA_VISIBLE_DEVICES=-1`，预算 1024 | 2 | `cuda_unavailable`（message: `torch.cuda.is_available() is false; CPU OCR fallback is not permitted`） | 8060.0 | 1063→1063 |

**canonical（修复前分支）6/6 通过**：每次仅 1 条 typed error JSON（无 ready、无成功结果），exit 非零且匹配预期；`cpu_fallback_observed_in_any_case=false`，`any_ready_emitted=false`，`any_success_result_emitted=false`；canonical 的 6 例 GPU used 前后均 1063 MiB（OCR 64 MiB 的 OOM 分配在进程退出后释放）。ASR 上游错误对象形状为 `{"event":"error","error":"asr_error","code":...,"details":...}`（其 `to_dict` 不含 message 字段），以上代码和 details 均原样记录在 [refusals-2026-12-29.json](../../tools/local_combo/evidence/refusals-2026-12-29.json)。

**修复后复跑**（`refusals --tag post-fix-2026-12-29`，[refusals-post-fix-2026-12-29.json](../../tools/local_combo/evidence/refusals-post-fix-2026-12-29.json)）：仍 **6/6 pass**，typed code 和非零 exit 与上表相同、无 ready/无成功结果、`cpu_fallback_observed=false`。耗时随宿主负载变为 264.5 / 209.9 / 368.2 / 12779.8 / 7773.3 / 9601.1 ms。**GPU before→after 并非全部不变**：`asr_gpu_budget_omitted` 1063→1071（+8 MiB）、`asr_hidden_cuda` 1071→1063（−8 MiB），其余 4 例 1063→1063；这是共享 GPU 桌面客户端 ±8 MiB 波动，不是 worker 残留占用。只有 canonical 的 6 例全部为 1063→1063。

这证明协议层的失败关闭：预算不足/缺失、预算高于可用显存、CUDA 被隐藏时，均不进入 ready/推理成功分支。未做指令级跟踪来证明不存在任何 CPU 路径；证据是真实 worker 的 typed 输出、退出码、无 ready/无成功结果，以及源码文档中明示的 `cpu_fallback:false` / 无 CPU 重试设计。

## 4. 纯云端 VLM 对照：只有 token 估算，云端未测试

**没有调用任何云端 API、付费 API 或模型；没有使用密钥/账号/网络额度。下表中的云端列全部是 ESTIMATE ONLY；云端延迟、成功率、准确率和计费均 NOT TESTED。** 这里只比较“每次请求输入 token 规模”：本地路径 = 本地算子返回的结构化 OCR JSON / ASR final 文本（若交给下游模型）；纯云端 VLM 路径 = 直接把同一视觉上下文图像（或视频转图）+ prompt 发给远端。不是延迟、吞吐、准确率或价格对比。

方法（复现脚本 [token_estimate.py](../../tools/local_combo/token_estimate.py)，5 个公式自检全部通过，见 [token-estimate JSON](../../tools/local_combo/evidence/token-estimate-2026-12-29.json) 的 `formula_checks`）：

- 文本（[docs/BUDGET.md](../../docs/BUDGET.md) §2.1）：`text_tokens = ceil(ascii_bytes/3.5 + wide_chars/1.0)`；结构开销 §2.3：`per_request 4 + per_item 4 + per_block 2`。
- 图片（§2.2，deepseek-flash 预设 §3）：`image_tokens = min(1024, ceil(effective_area × 1024 / 1690000))`；low 时 effective_area=512²=262144 → 159 tokens；high 时 clamp(w×h, 295936, 1690000)。960×540 → 315；1280×720 → 559。
- 信封口径：单条 user item 含 1 个 prompt 文本块 + 1 张图 = 4+4+2×2 = 12 tokens；本地单文本 item = 4+4+2 = 10 tokens。两类开销分别计入下表。
- 粗估交叉校验 `chars/4 = ceil(len(s)/4)` 也给出；它按 Unicode 码点计，对中文比仓库公式更宽松/更低。

### 4.1 本地实测输出（50 次；token 计数全同，chars/bytes 取 median）

| 本地输出 | 序列化字符数（median） | UTF-8 字节（median） | 仓库公式 tokens | chars/4 | 说明 |
| --- | ---: | ---: | ---: | ---: | --- |
| OCR 结构化信号 payload（完整，含 5 个 region 的 text/bbox/confidence） | 679 | 687 | **197** | 170 | docs/LOCAL-OCR 的 `ocr.result` 7 字段紧凑 JSON，含中文宽字符 |
| OCR 仅 `regions` JSON（无信封） | — | — | 159 | 137 | 去掉 kind/operator/generation/expires/width/height |
| OCR 纯可读文本（5 行，换行拼接） | — | — | 25 | 19 | 不含 bbox/置信度/JSON 结构；展示结构开销 |
| ASR final 文本（54 字符） | 54 | 54 | **16** | 14 | `Please open the settings and check the network status.` |
| ASR 结构化 `finals` JSON 数组 | — | — | 29 | 25 | 含 utterance_id/revision/text；事件信封未计 |

**不要写成“50 次完全相同”**：OCR 结构化 payload 的仓库公式 token 计数 50 次全部是 **197**（chars/4 也全为 170）；但序列化 chars 有 42 次 679、8 次 678；UTF-8 bytes 有 42 次 687、8 次 686（差 1 位来自 `generation`/`expires_at_ms` 数字位数）。表中 chars=679、bytes=687 是 median；逐值频次见 token-estimate JSON 的 `local_measured.ocr_structured_payload.value_counts`。识别出的 5 行文本 50 次完全一致。OCR 的结构化 payload 中文字符正确保存（`保存更改`，码点 U+4FDD U+5B58 U+66F4 U+6539，与真值一致）；上表数字来自真实 50 次输出，不是手算示例。

### 4.2 纯云端 VLM 的图像 + prompt 输入估算（**NOT TESTED**）

上游 media-bench 的两份编码输出快照（raw / glyph，N=8，1280×720 JPEG q90，一轮只产出 **1 张** 编码图而不是 8 张；`summary_pooled.csv` 快照 SHA-256 `91fbffaf…36cbb`，[快照文件](../../tools/local_combo/evidence/upstream-encoding-raw-glyph-n8.json)）作为动态画面云端视觉输入尺寸依据；本地 960×540 合成帧作为静态用例。

| 对照场景 | 本地结构化输入 tokens（仓库公式 + 10 信封） | 云端图片低/高 tokens | prompt tokens | 云端信封 | 云端总输入低 / 高 | 本地/云端(高) | 相对高细节估算降幅 |
| --- | ---: | --- | ---: | ---: | --- | ---: | ---: |
| 静态 OCR：同一张 960×540 UI 帧 + prompt | 197 + 10 = **207** | 159 / 315 | 31 | 12 | 202 / **358** | 0.578 | **−42.2 %**（低细节：本地反而高 2.5 %） |
| 动态画面 raw N=8，1280×720 一张编码图 + prompt（本地 token 以 OCR 输出中位数代用） | 197 + 10 = **207** | 159 / 559 | 34 | 12 | 205 / **605** | 0.342 | **−65.8 %**（低细节：本地高 1.0 %） |
| 动态画面 glyph N=8，1280×720 一张编码图 + prompt（同上代用） | 197 + 10 = **207** | 159 / 559 | 34 | 12 | 205 / **605** | 0.342 | **−65.8 %**（低细节：本地高 1.0 %） |
| ASR：3.535 s WAV 的本地 final 文本 | 16 + 10 = **26** | 不适用 | — | — | 无有效估算 | — | 纯图像 VLM 不能转写音频；云端音频模型 token 未估算、未测试 |

**本地侧 prompt 口径补充**：上表的本地结构化输入只计 payload + 10 tokens 文本信封，并未把云端那条指令 prompt 也加到本地侧。若为同等比较给本地也加同一条 prompt（静态 31 / 动态 34 tokens），则本地输入为静态 197+10+31=238 tokens、动态 197+10+34=241 tokens：静态高细节降幅由 42.2% 缩小为 33.5%（238 vs 358），低细节下本地比云端 202 更高 17.8%；动态高细节降幅由 65.8% 缩小为 60.2%（241 vs 605），低细节本地比云端 205 更高 17.6%。无论哪种口径，低细节云图都不比本地省 token。

prompt 假设（固定示例文本，实际措辞会小幅改变文本项）：OCR 31 tokens 的 `"Read all visible text in this screenshot and return each line with its bounding box and confidence as JSON."`；动态 34 tokens 的 `"These images show recent frames from a changing UI. Report the current visible state and the observed changes as JSON."`。

**必须保留的反例与边界**：

- 只有 **high detail** 估算显著低于本地结构化 payload；**low detail** 下云图 159 tokens + prompt 后与本地 197–207 tokens 相当甚至略高（本地/云端低 = 1.025 静态、1.010 动态）。“云端省 token”不是无条件成立。
- 本地 payload 主要是结构化 JSON（bbox+confidence），不是纯可读文本；若只传可读文本 token 更少（25），但会丢结构化字段。
- 上游 media-bench 的 raw/glyph 行：`mean_image_part_json_bytes` 分别 133,599.3 / 134,132.7 B，`total_p50_ms`（本地编码+JPEG/base64/JSON 部件就绪，**不是云端延迟**）8.056 / 7.980 ms，OCR 严格召回均值 1.0/1.0。动态场景的本地侧 token 使用我们 960×540 OCR 输出作 proxy，并未对 media-bench 1280×720 帧另跑 OCR。
- 云端估算按仓库规划公式（deepseek-flash 预设的 3.5 ascii/宽字符 1、图像低/高细节）；真实供应商分词、图片缩放、缓存折扣会不同，应以实际 usage 校准。ASR 无法用纯图像 VLM 替代；音频模型的 token 规则不在本仓库预算公式中，未估算也未测试。
- 比较只含单请求输入：不含输出 token、工具定义、对话历史、annotation 文本、重试。云端延迟/成功率/计费为 **NOT TESTED**。

## 5. 证据、复跑与限制

### 原始证据（均位于 `tools/local_combo/evidence/`，已脱敏）

**canonical（修复前分支 617c1892 + driver）**

- [co-residency-2026-12-29.json](../../tools/local_combo/evidence/co-residency-2026-12-29.json)：完整配置、输入哈希、ready/自报统计、markers、warm-up、102 条请求（含完整原始响应）、297 条采样、final stats、summary。
- [requests-2026-12-29.csv](../../tools/local_combo/evidence/requests-2026-12-29.csv)、[samples-2026-12-29.csv](../../tools/local_combo/evidence/samples-2026-12-29.csv)：扁平逐请求/逐采样易读版。
- [refusals-2026-12-29.json](../../tools/local_combo/evidence/refusals-2026-12-29.json)：6 个 canonical 拒收用例原始响应/退出码/耗时/GPU 前后。
- [token-estimate-2026-12-29.json](../../tools/local_combo/evidence/token-estimate-2026-12-29.json)、[token-estimate-2026-12-29.csv](../../tools/local_combo/evidence/token-estimate-2026-12-29.csv)：公式、检查、逐请求本地 token、聚合、逐值频次与云端估算（按本轮审阅重生成，新增 `value_counts` 与说明；token 数字未变）。
- [upstream-serve-jsonl-two-transcribes-2026-12-29.json](../../tools/local_combo/evidence/upstream-serve-jsonl-two-transcribes-2026-12-29.json)：**修复前**原样上游两次 transcribe 的原始反例（保留不改）。
- [upstream-encoding-raw-glyph-n8.json](../../tools/local_combo/evidence/upstream-encoding-raw-glyph-n8.json)：media-bench raw/glyph N=8 两行只读快照（带源 CSV SHA-256）。

**修复后（最终集成分支，含 178e43d9）**

- [serve-jsonl-fixed-verification-2026-12-29.json](../../tools/local_combo/evidence/serve-jsonl-fixed-verification-2026-12-29.json)：原样 fixed CLI、driver、旧反例的原始响应与分析，18 项 checks。
- [co-residency-post-fix-2026-12-29.json](../../tools/local_combo/evidence/co-residency-post-fix-2026-12-29.json)：5+5（n=10/worker）探索性 smoke 原始数据与 summary；[requests-post-fix CSV](../../tools/local_combo/evidence/requests-post-fix-2026-12-29.csv)、[samples-post-fix CSV](../../tools/local_combo/evidence/samples-post-fix-2026-12-29.csv)。
- [refusals-post-fix-2026-12-29.json](../../tools/local_combo/evidence/refusals-post-fix-2026-12-29.json)：修复后拒收复跑 6/6；含两例 ±8 MiB 的 GPU before→after 波动。

复跑（POSIX 路径用 `$env:` 等价变量，详见 [tools/local_combo/README.md](../../tools/local_combo/README.md)）：

```powershell
$env:HR_LOCAL_AUDIO_CACHE = '<external cache>'
$env:HR_AUDIO_CUDA_LIBS_DIR = '<CUDA 12 DLL dir>'
# 当前集成分支默认 --asr-transport upstream（修复后的原样 serve-jsonl）。改 tag 可避免覆盖已提交证据：
python tools/local_combo/combo_bench.py residency --asr-transport upstream --alt-rounds 20 --conc-rounds 30 --warmup 1 --tag repro-2026-12-29
python tools/local_combo/post_fix_verify.py --tag 2026-12-29
python tools/local_combo/combo_bench.py refusals --tag 2026-12-29
python tools/local_combo/token_estimate.py --tag 2026-12-29
# 复现 canonical（修复前 617c1892 + additive driver）：
python tools/local_combo/combo_bench.py residency --asr-transport driver --alt-rounds 20 --conc-rounds 30 --warmup 1 --tag prefix-repro-2026-12-29
# 或 tools/local_combo/run_all.ps1（默认 upstream，-AsrTransport driver 可切回 driver）
```

修复前 `upstream_serve_jsonl_probe.py` 的旧反例文件不会被默认重跑覆盖：旧脚本文件名仅用于已保存的修复前反例；当前脚本默认输出 `upstream-serve-jsonl-two-transcribes-repro-<tag>.json`，修复后运行会得到两次成功。

证据脱敏：路径只存占位符（`<HR_LOCAL_AUDIO_CACHE>`、`<HR_AUDIO_CUDA_LIBS_DIR>`、`~/.EasyOCR/model`、`<WAV_INPUT>`）；脚本断言输出不含 home 目录或 `X:\Users\…` 路径；无截图/音频/密钥/账号。

### 限制与未测

1. **共享 GPU 与采样峰值**：`nvidia-smi used` 包含非 benchmark 桌面客户端（本机 baseline 已约 1.05–1.07 GiB），是整卡粗粒度信号，不是 per-process 分区或独占；target 以整卡 used 采样峰值判定。峰值是 ~200 ms 网格上的单点观测（canonical 1891 仅 concurrent 一条，邻样本 1859；修复后 1866 为 123 条短窗样本），不能排除网格间更短的尖峰，不是精确瞬时最大值。free 也有两口径：采样器 raw nvidia-smi free（6066 min）与 ASR 自报 total−used（6329），raw used+free 可少于 total 231–232 MiB；报告已分别标注，不能混用。
2. **单次 canonical run 与波动**：同机其他任务会明显改变启动时延、P50/P99 和 baseline。本报告与提交的 canonical 证据是最终一次完整落盘运行；未把它刻画为稳定 SLA。复跑得到不同的绝对数字属正常，结构性结论（两 worker 可驻留、远低于 5.5 GB、无失败、拒收 typed）不依赖单个百分位。
3. **采样边界/lag**：canonical 的 297 条采样起始间隔 200.64–221.686 ms；`mono_ms`/stage 在 gpu_query 前取，utc 与 psutil 在 nvidia-smi 返回约 53–105 ms 后取（由 utc 与 marker 复算）。最后一个 `baseline` 标签样本已含新 OCR PID 与 8.02 MiB RSS（GPU 仍 1071）；6 条纯 baseline 与中位数不受影响。峰值判定基于 pre-query 阶段标签和采样网格。新脚本已额外记录 `stage_at_query_end`/`gpu_query_latency_ms`/`utc_capture_lag_ms` 以便复核；canonical 原始行无这些额外字段，仍可由其现有 `utc`/`mono_ms` 复算。
4. **上游修复已合入，但修复后只做小规模复跑**：原始 canonical 50 对使用旧 `617c1892` 上的 additive driver；`178e43d9` 已合入（merge `f37725f7`）。修复后直接实测原样 `serve-jsonl` 连续两次 transcribe 成功，PID/load_ms/final.count 证明单 backend 复用，finals/acks 与 driver 一致；另跑 5+5 探索性 smoke（n=10/worker）与拒收复跑 6/6。**未在修复后 CLI 上重跑完整 50 对**；smoke 的 P50/P95/P99 不与 canonical 合并、不作 SLA，且主机负载不同不可逐毫秒直接相比。VRAM 结论在小样本保持一致。canonical 驱动层与修复后上游均每请求新 VAD/session，其 CPU 成本计入 ASR client latency。
5. **修复后拒收的 GPU 波动**：修复后 6/6 typed/exit/无 ready/无 success/false 不变，但 GPU before→after 有 2 例差 ±8 MiB（1063→1071、1071→1063；桌面客户端波动），其余 4 例 1063→1063；canonical 的 6 例才全为 1063→1063。
6. **范围**：两个真实 worker 是直接通过各自 JSONL 协议驱动，未经过 Rust Host/Trigger 的准入、撤权、过期、取消或云端 fallback 语义；无真实屏幕/麦克风、无 paced 回放、无 barge-in、无长时 soak/泄漏、无批处理/多并发请求队列压力、无 Linux 结果。一次 960×540 帧与一个 3.535 s 合成英文 WAV，结果不可外推为任意尺寸/模型/持续负荷。
7. **拒收证明的范围**：typed error + 非零 exit + 无 ready/无成功结果 + 脚本审计无 CPU fallback 路径；未做 CPU 指令或内核网络级证明，未测试所有可能的内部异常路径（本次仅低/高/缺失预算与隐藏 CUDA）。ASR `to_dict` 不含 message，仅 code/details。
8. **云对照**：全部云端延迟/成功率/计费 NOT TESTED；token 为仓库预算公式 + 占位 prompt 的离线估算，不等于供应商实际 token 或价格；动态场景本地 token 是 960×540 OCR 输出中位数 proxy。OCR payload token 计数 50 次全同（197），但 chars/bytes 有 1 位分布差异，已报告 median 与频次。
