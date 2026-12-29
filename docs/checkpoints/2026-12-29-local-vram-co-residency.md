# 2026-12-29 · 本地 OCR + 音频联合驻留显存与预算实测

**结论：在 RTX 4060 Laptop 8 GB 上，本地 EasyOCR CUDA worker 与 faster-whisper tiny GPU 音频 worker 同时驻留，完成 50 对交替/并发请求（100 个实测请求、1 对 warm-up；100/100 成功）；整卡 `nvidia-smi memory.used` 峰值 1891 MiB（1.847 GiB），低于 5.5 GB 目标；6/6 显存预算/CUDA 隐藏拒收均 exit typed 拒绝，未观察到 CPU 回退或成功结果。纯云端 VLM 只做了离线 token 规模估算，云端延迟/成功率/计费均 NOT TESTED。**

本文件是独立任务 task-11 的验收记录；工作树 `dsh/vram-co-residency`，基线合并 `cf70b536`（已合入 vision `d970f67d`、audio `617c1892`）。只新增 [tools/local_combo/](../../tools/local_combo/README.md) 与本报告，未改两个上游工具的语义，未调用任何付费或云端模型 API，未使用密钥。

## 1. 被测、环境与输入

| 项 | 实测环境 |
| --- | --- |
| 主机 | Windows 11 10.0.26200，AMD64，32 个逻辑 CPU；RTX 4060 Laptop GPU，`nvidia-smi` 总显存 8188 MiB（torch 报 8187.5 MiB），driver 610.62 |
| OCR worker | 系统 Python 3.14.4 + torch `2.14.0.dev20260613+cu126`（CUDA runtime 12.6）+ EasyOCR 1.7.2；缓存 `craft_mlt_25k.pth` / `zh_sim_g2.pth`（quantize=true），`model_dir=~/.EasyOCR/model`，下载禁用；预算 `--vram-budget-mib 1024` |
| ASR worker | 外部缓存 venv Python 3.14.4；faster-whisper 1.2.1 + CTranslate2 4.9.5 + numpy 2.6.0；模型 `tiny`，float16，`--device cuda --gpu-budget-mib 3072 --language en`；Silero VAD ONNX 在 CPU；`device_policy=explicit_selection_no_fallback`；CUDA 12 DLL 目录由 `--cuda-libs-dir`（`HR_AUDIO_CUDA_LIBS_DIR`）提供 |
| OCR 输入 | `tools/local_ocr/make_fixture.py` 内存渲染的 960×540 合成 UI，RGBA8 2,073,600 B，SHA-256 `ffd7892d…e036f`，base64 2,764,800 字符；真值 5 行：`Account Settings` / `Display name: Alice Example` / `Save Changes` / `Progress 87%` / `保存更改` |
| ASR 输入 | 合成 Windows SAPI 英文 WAV `<HR_LOCAL_AUDIO_CACHE>/audio/sapi-en-open-settings.wav`，113,166 B，SHA-256 `024d99d9…c8a6fcd`，3.535 s，16 kHz 单声道 PCM16；期望终稿 `Please open the settings and check the network status.` |

缓存、模型、WAV 路径只来自 env/参数；合成帧不落盘截图、WAV 不复制进仓库，证据只留哈希/元数据与合成输入的结构化识别结果。具体缓存与模型哈希见上游 [audio model-manifest](../../tools/local_audio/evidence/model-manifest.json) 与 [OCR 文档](../../docs/LOCAL-OCR.md)。

### 1.1 关于 ASR 的 `serve-jsonl` 一次性限制（本次重要发现）

测量时本分支内的上游 `serve-jsonl` 只能成功 `transcribe` 一次：

- 原始反例：[upstream-serve-jsonl-two-transcribes-2026-12-29.json](../../tools/local_combo/evidence/upstream-serve-jsonl-two-transcribes-2026-12-29.json)。同一进程依次 `transcribe` 两次：第一次 `transcribe_result` 成功（560.505 ms，1 个 final），第二次 `{"event":"error","code":"PipelineClosedError"}`；`shutdown` 后进程 exit 0。
- 根因：原 `_cmd_serve_jsonl` 只构建一个 `LocalAudioWorker`；`run_wav()` 末尾 `worker.finish()` → `LocalAudioPipeline.flush()`（`pipeline.py`）会 flush VAD 并置 `_closed=True`，下一次 `transcribe` 的 `ingest` 因而抛 `PipelineClosedError`。

按任务约束不改上游。**联合驻留实测使用新增的 [asr_resident_driver.py](../../tools/local_combo/asr_resident_driver.py)**：仍用上游 venv/类/模型，`FasterWhisperBackend`（CUDA 模型）只加载一次并驻留；每个 `transcribe` 请求构造新的上游 `LocalAudioWorker` + `SileroVad`（等价于每个请求一次独立 utterance 的 pipeline/VAD，共享同一 backend）。ready/transcribe/stats/shutdown 的 JSONL 字段与上游一致，`transcribe_result` 多一个 `driver` 标记；自报 backend 级 latency/vram/process 跨请求累计，host/bridge 统计来自本次 session。

**修复状态（测量后）**：audio-impl 已在 `dsh/local-audio-stream` 提交 **`178e43d9`**（"Fix serve-jsonl to reuse resident ASR backend across requests"）：一个 backend + 每请求新的 VAD/pipeline/queue/bridge/host mirror，`run-wav` 保持一次性，并加确定性与真实 CPU sherpa CLI 回归测试。测量时该提交**尚未合入**本分支；由 lead 合入后再复跑验证。拒收用例使用的是**原样** `python -m local_audio serve-jsonl` CLI（启动即拒收，未进入 transcribe 循环）。

## 2. 联合驻留实测：50 对交替 + 并发请求

命令（环境变量见 [README](../../tools/local_combo/README.md)）：

```powershell
python tools/local_combo/combo_bench.py residency --alt-rounds 20 --conc-rounds 30 --warmup 1 --tag 2026-12-29
```

流程：先启动 OCR 并等到 ready（采样约 12 s 后），再启动 ASR 并等到 ready（两者同时驻留）；1 对 warm-up（不计入统计）后，做 20 对交替顺序请求（奇数轮 OCR→ASR，偶数轮 ASR→OCR），再做 30 对并发请求（两线程用 barrier 同时发往各自 worker；每个 worker 协议内一次仅一个 in-flight）。共 50 个实测 round，每 worker 50 个实测请求，加 2 个 warm-up；证据含 102 条请求记录（`requests`）和 297 条 ~200 ms 采样（`samples`）。两个 worker 均正常 exit 0（ASR 0、OCR 0），无 stderr 警告。

### 2.1 整卡 VRAM：基线 → 逐 worker 加载 → 负载峰值

整卡 `nvidia-smi --query-gpu=memory.used,memory.free,utilization.gpu`（MiB；采样线程约 200 ms 目标间隔；`stage_summary` 的 min/median/max 按阶段）：

| 阶段 | 采样数 | used min / median / max MiB | free min MiB | util max % |
| --- | ---: | --- | ---: | ---: |
| baseline（仅系统/桌面 GPU 客户端） | 7 | 1071 / 1071 / 1071 | 6886 | 0 |
| `ocr_loading` | 59 | 1071 / 1088 / 1267 | 6690 | 16 |
| `ocr_loaded_idle`（仅 OCR 驻留） | 6 | 1327 / 1327 / 1327 | 6630 | 16 |
| `asr_loading` | 36 | 1327 / 1327 / 1506 | 6451 | 0 |
| `asr_loaded_idle`（OCR+ASR 双驻留空闲） | 6 | 1506 / 1506 / 1506 | 6451 | 0 |
| `warmup`（首个 OCR + ASR 请求） | 6 | 1762 / 1804 / 1884 | 6073 | 29 |
| `alternating`（20 对顺序） | 70 | 1842 / 1842 / 1874 | 6083 | 56 |
| `concurrent`（30 对同时发） | 92 | 1842 / 1842 / **1891** | 6066 | 91 |
| `final_idle`（全部请求后空闲） | 6 | 1852 / 1864 / 1864 | 6092 | 50 |
| `shutdown` | 9 | 1081 / 1623 / 1859 | 6098 | 0 |

直接快照（不经过采样线程）：baseline `1071 used / 6886 free` → OCR 加载后空闲 `1327 / 6630`（+256）→ ASR 加载后空闲 `1506 / 6451`（较 baseline +435；较 OCR 驻留 +179）→ 全部请求后 `1859 / 6098` → 两 worker 退出后 `1081 / 6876`（约回到 baseline，剩余 +10 为同机桌面 GPU 客户端波动）。

**判据**：全运行整卡 used 峰值 **1891 MiB = 1.847 GiB**，整卡 free 最低 **6066 MiB**；相对 baseline 中位数 1071 MiB 的增量为 **+820 MiB**。

- 5.5 GiB = 5632 MiB：1891 ≤ 5632，余量 3741 MiB → **PASS**。
- 5.5 GB（十进制）= 5245.2 MiB：1891 ≤ 5245.2 → **PASS**。
- 这是含非 benchmark 桌面 GPU 客户端（baseline 已约 1.05 GiB）的**整卡**峰值，不是仅两个 worker 的增量；即使如此也远低于 5.5 GB。

**各 worker 自报（不同口径，不能简单相加）**：

| Worker | 预算 | 自报峰值/关键值 | 口径 |
| --- | ---: | --- | --- |
| OCR | 1024 MiB | ready 时 allocated 102.84 / reserved 148.0 MiB；51 个结果中 `peak_allocated_mib` 最大 **400.99**、`reserved_mib` 最大 **436.0**、`allocated_mib` 最大 110.96（最后 allocated 110.96 / reserved 436.0） | torch caching allocator，逐结果 `.memory`，per-process |
| ASR | 3072 MiB（保守最低需求 512） | 自有 before-load baseline 1327 → load 后 1506，`delta_load_mib` **179**；`delta_peak_observed_mib` 最大 **532**（≈1327+532=1859）；最终 `system_used_mib` 1859，free 6329 | 整个 GPU 的 `nvidia-smi used` 相对其加载前 baseline 的 delta；**不是** per-process 独占显存 |

OCR 的 torch 峰值 400.99 MiB、ASR 的整卡 delta 峰值 532 MiB 与整卡 used 1891 MiB 的关系受桌面客户端与采样时刻影响；以整卡 used 峰值为准。

### 2.2 延迟、成功率与识别结果

`client_latency_ms` 为从写请求行前到解析响应行的墙钟（含管道/JSON；ASR 还含 driver 每请求构造新的上游 VAD/pipeline）；OCR 的 worker 内部 latency 为 EasyOCR 推理；ASR 的 `worker_wall_ms` 为 `run_wav` 墙钟（不含 VAD 构造），`final_decode_ms` 为最后一次 final 解码。统计不含 warm-up；P99 用最近秩 `ceil(q*n)-1`。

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
- **识别正确性**：OCR 50/50 成功，每响应 5 个 region、5/5 行严格匹配，合计 250/250 行、`char_accuracy` 全为 1.0，request/generation/expires 回显 50/50，50 次识别文本完全一致。ASR 50/50 成功，50 次 final 文本均为 `Please open the settings and check the network status.`（normalized exact 50/50、每次 1 个 final、7 个 partial）；无失败请求。
- 注：ASR `client_latency_ms` 比 `worker_wall_ms` 高约 120 ms，主要来自 driver 的每请求 `SileroVad` 构造、WAV 解码、响应 JSON 序列化与管道；这与修复后的上游 serve-jsonl 的每请求新 session 结构一致（其 `worker_wall` 也不含 session 构造）。

### 2.3 进程 RSS / CPU（psutil）与 worker 自报进程

外部 psutil 采样器对两个 worker 的 Python 进程树求和（Windows venv launcher 是真实解释器的父进程；排除 nvidia-smi/conhost 临时子进程）；包含启动、模型加载、warm-up、全部实测请求与退出前阶段。CPU 为 user+system 秒；% 以单个逻辑核为 100%，多线程可超过 100%。

| Worker | RSS 峰值 MiB | 双驻留空闲中位 RSS MiB | 最后采样 RSS MiB | CPU user+sys s | 采样窗 s | 全窗平均 %（单核） | 最大线程数 | worker 自报最后 process |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| OCR | **1281.49** | 849.83 | 1079.57 | 125.828 + 45.172 = **171.0** | 58.644 | **291.6 %** | 103 | 无自报 process（worker 无 stats op） |
| ASR | **1045.17** | 250.59 | 593.32（退出阶段采样） | 20.188 + 5.891 = **25.954** | 44.375 | **58.5 %** | 39 | 最终 `stats().process`：RSS 989.05 MiB、CPU 20.047+5.844=25.891 s、36 线程 |

分阶段 CPU 均值（单核 %）：OCR warm-up 329.2%（3.36 s / 1.021 s）、alternating 419.8%（59.344 / 14.135）、concurrent 523.7%（97.39 / 18.597）；ASR warm-up 72.0%（0.735 / 1.021）、alternating 61.4%（8.673 / 14.135）、concurrent 82.8%（15.391 / 18.597）。OCR 的 torch 推理用大量线程，CPU 明显高于 ASR；共驻留期间 ASR 的 RSS 约 0.25 GiB 空闲、峰值约 1.02 GiB，OCR 峰值约 1.25 GiB。

## 3. 预算拒收与无 CPU 回退（真实进程）

命令 `python tools/local_combo/combo_bench.py refusals --tag 2026-12-29`。ASR 用例用**原样** `python -m local_audio serve-jsonl`；OCR 用原样 `tools/local_ocr/ocr_worker.py`。每个用例 stdin 启动后即关闭，记录 stdout JSON、exit code、耗时、GPU before/after。

| 用例 | 预算/场景 | exit | 观察到的 typed code | 耗时 ms | GPU before→after used MiB |
| --- | --- | ---: | --- | ---: | --- |
| `asr_gpu_budget_64mib` | ASR tiny，`--gpu-budget-mib 64` | 4 | `budget_below_required`（details: device cuda, model tiny, required_min_mib 512, gpu_budget_mib 64, refused true, reason budget_below_required） | 286.4 | 1063→1063 |
| `asr_gpu_budget_omitted` | ASR cuda，未给预算 | 4 | `gpu_budget_required`（details: device cuda, model tiny, required_min_mib 512, gpu_budget_mib null） | 205.1 | 1063→1063 |
| `asr_hidden_cuda` | ASR，`CUDA_VISIBLE_DEVICES=-1`，预算 3072 | 4 | `cuda_unavailable`（details: device cuda） | 352.6 | 1063→1063 |
| `ocr_vram_budget_64mib` | OCR，`--vram-budget-mib 64` | 6 | `cuda_oom`（details: budget_mib 64, phase model_load；message: `CUDA out of memory. Tried to allocate 18.00 MiB … 64.00 MiB allowed …`） | 9831.4 | 1063→1063 |
| `ocr_vram_budget_100000mib` | OCR，`--vram-budget-mib 100000`（高于可用） | 3 | `vram_insufficient`（message: `free VRAM 7106.0 MiB is below the declared budget 100000 MiB`；details budget 100000 / free 7106.0 / total 8187.5） | 6128.0 | 1063→1063 |
| `ocr_hidden_cuda` | OCR，`CUDA_VISIBLE_DEVICES=-1`，预算 1024 | 2 | `cuda_unavailable`（message: `torch.cuda.is_available() is false; CPU OCR fallback is not permitted`） | 8060.0 | 1063→1063 |

6/6 用例通过：每次仅 1 条 typed error JSON（无 ready、无成功结果），exit 非零且匹配预期；`cpu_fallback_observed_in_any_case=false`，`any_ready_emitted=false`，`any_success_result_emitted=false`；GPU used 前后相同 1063 MiB（OCR 64 MiB 的 OOM 分配在进程退出后释放）。ASR 上游错误对象形状为 `{"event":"error","error":"asr_error","code":...,"details":...}`（其 `to_dict` 不含 message 字段），以上代码和 details 均原样记录在 [refusals-2026-12-29.json](../../tools/local_combo/evidence/refusals-2026-12-29.json)。

这证明协议层的失败关闭：预算不足/缺失、预算高于可用显存、CUDA 被隐藏时，均不进入 ready/推理成功分支。未做指令级跟踪来证明不存在任何 CPU 路径；证据是真实 worker 的 typed 输出、退出码、无 ready/无成功结果，以及源码文档中明示的 `cpu_fallback:false` / 无 CPU 重试设计。

## 4. 纯云端 VLM 对照：只有 token 估算，云端未测试

**没有调用任何云端 API、付费 API 或模型；没有使用密钥/账号/网络额度。下表中的云端列全部是 ESTIMATE ONLY；云端延迟、成功率、准确率和计费均 NOT TESTED。** 这里只比较“每次请求输入 token 规模”：本地路径 = 本地算子返回的结构化 OCR JSON / ASR final 文本（若交给下游模型）；纯云端 VLM 路径 = 直接把同一视觉上下文图像（或视频转图）+ prompt 发给远端。不是延迟、吞吐、准确率或价格对比。

方法（复现脚本 [token_estimate.py](../../tools/local_combo/token_estimate.py)，5 个公式自检全部通过，见 [token-estimate JSON](../../tools/local_combo/evidence/token-estimate-2026-12-29.json) 的 `formula_checks`）：

- 文本（[docs/BUDGET.md](../../docs/BUDGET.md) §2.1）：`text_tokens = ceil(ascii_bytes/3.5 + wide_chars/1.0)`；结构开销 §2.3：`per_request 4 + per_item 4 + per_block 2`。
- 图片（§2.2，deepseek-flash 预设 §3）：`image_tokens = min(1024, ceil(effective_area × 1024 / 1690000))`；low 时 effective_area=512²=262144 → 159 tokens；high 时 clamp(w×h, 295936, 1690000)。960×540 → 315；1280×720 → 559。
- 信封口径：单条 user item 含 1 个 prompt 文本块 + 1 张图 = 4+4+2×2 = 12 tokens；本地单文本 item = 4+4+2 = 10 tokens。两类开销分别计入下表。
- 粗估交叉校验 `chars/4 = ceil(len(s)/4)` 也给出；它按 Unicode 码点计，对中文比仓库公式更宽松/更低。

### 4.1 本地实测输出（50 次 median；50 次完全相同）

| 本地输出 | 序列化字符数 | UTF-8 字节 | 仓库公式 tokens | chars/4 | 说明 |
| --- | ---: | ---: | ---: | ---: | --- |
| OCR 结构化信号 payload（完整，含 5 个 region 的 text/bbox/confidence） | 679 | 687 | **197** | 170 | docs/LOCAL-OCR 的 `ocr.result` 7 字段紧凑 JSON，含中文宽字符 |
| OCR 仅 `regions` JSON（无信封） | — | — | 159 | 137 | 去掉 kind/operator/generation/expires/width/height |
| OCR 纯可读文本（5 行，换行拼接） | — | — | 25 | 19 | 不含 bbox/置信度/JSON 结构；展示结构开销 |
| ASR final 文本（54 字符） | 54 | 54 | **16** | 14 | `Please open the settings and check the network status.` |
| ASR 结构化 `finals` JSON 数组 | — | — | 29 | 25 | 含 utterance_id/revision/text；事件信封未计 |

OCR 结构化 payload 中文字符正确保存（`保存更改`，码点 U+4FDD U+5B58 U+66F4 U+6539，与真值一致）；上表数字来自真实 50 次输出，不是手算示例。

### 4.2 纯云端 VLM 的图像 + prompt 输入估算（**NOT TESTED**）

上游 media-bench 的两份编码输出快照（raw / glyph，N=8，1280×720 JPEG q90，一轮只产出 **1 张** 编码图而不是 8 张；`summary_pooled.csv` 快照 SHA-256 `91fbffaf…36cbb`，[快照文件](../../tools/local_combo/evidence/upstream-encoding-raw-glyph-n8.json)）作为动态画面云端视觉输入尺寸依据；本地 960×540 合成帧作为静态用例。

| 对照场景 | 本地结构化输入 tokens（仓库公式 + 10 信封） | 云端图片低/高 tokens | prompt tokens | 云端信封 | 云端总输入低 / 高 | 本地/云端(高) | 相对高细节估算降幅 |
| --- | ---: | --- | ---: | ---: | --- | ---: | ---: |
| 静态 OCR：同一张 960×540 UI 帧 + prompt | 197 + 10 = **207** | 159 / 315 | 31 | 12 | 202 / **358** | 0.578 | **−42.2 %**（低细节：本地反而高 2.5 %） |
| 动态画面 raw N=8，1280×720 一张编码图 + prompt（本地 token 以 OCR 输出中位数代用） | 197 + 10 = **207** | 159 / 559 | 34 | 12 | 205 / **605** | 0.342 | **−65.8 %**（低细节：本地高 1.0 %） |
| 动态画面 glyph N=8，1280×720 一张编码图 + prompt（同上代用） | 197 + 10 = **207** | 159 / 559 | 34 | 12 | 205 / **605** | 0.342 | **−65.8 %**（低细节：本地高 1.0 %） |
| ASR：3.535 s WAV 的本地 final 文本 | 16 + 10 = **26** | 不适用 | — | — | 无有效估算 | — | 纯图像 VLM 不能转写音频；云端音频模型 token 未估算、未测试 |

prompt 假设（固定示例文本，实际措辞会小幅改变文本项）：OCR 31 tokens 的 `"Read all visible text in this screenshot and return each line with its bounding box and confidence as JSON."`；动态 34 tokens 的 `"These images show recent frames from a changing UI. Report the current visible state and the observed changes as JSON."`。

**必须保留的反例与边界**：

- 只有 **high detail** 估算显著低于本地结构化 payload；**low detail** 下云图 159 tokens + prompt 后与本地 197–207 tokens 相当甚至略高（本地/云端低 = 1.025 静态、1.010 动态）。“云端省 token”不是无条件成立。
- 本地 payload 主要是结构化 JSON（bbox+confidence），不是纯可读文本；若只传可读文本 token 更少（25），但会丢结构化字段。
- 上游 media-bench 的 raw/glyph 行：`mean_image_part_json_bytes` 分别 133,599.3 / 134,132.7 B，`total_p50_ms`（本地编码+JPEG/base64/JSON 部件就绪，**不是云端延迟**）8.056 / 7.980 ms，OCR 严格召回均值 1.0/1.0。动态场景的本地侧 token 使用我们 960×540 OCR 输出作 proxy，并未对 media-bench 1280×720 帧另跑 OCR。
- 云端估算按仓库规划公式（deepseek-flash 预设的 3.5 ascii/宽字符 1、图像低/高细节）；真实供应商分词、图片缩放、缓存折扣会不同，应以实际 usage 校准。ASR 无法用纯图像 VLM 替代；音频模型的 token 规则不在本仓库预算公式中，未估算也未测试。
- 比较只含单请求输入：不含输出 token、工具定义、对话历史、annotation 文本、重试。云端延迟/成功率/计费为 **NOT TESTED**。

## 5. 证据、复跑与限制

### 原始证据（新增于 `tools/local_combo/evidence/`，均已脱敏）

- [co-residency-2026-12-29.json](../../tools/local_combo/evidence/co-residency-2026-12-29.json)：完整配置、输入哈希、ready/自报统计、markers、warm-up、102 条请求（含完整原始响应）、297 条采样、final stats、summary。
- [requests-2026-12-29.csv](../../tools/local_combo/evidence/requests-2026-12-29.csv)、[samples-2026-12-29.csv](../../tools/local_combo/evidence/samples-2026-12-29.csv)：扁平逐请求/逐采样易读版。
- [refusals-2026-12-29.json](../../tools/local_combo/evidence/refusals-2026-12-29.json)：6 个拒收用例原始响应/退出码/耗时/GPU 前后。
- [token-estimate-2026-12-29.json](../../tools/local_combo/evidence/token-estimate-2026-12-29.json)、[token-estimate-2026-12-29.csv](../../tools/local_combo/evidence/token-estimate-2026-12-29.csv)：公式、检查、逐请求本地 token、聚合与云端估算。
- [upstream-serve-jsonl-two-transcribes-2026-12-29.json](../../tools/local_combo/evidence/upstream-serve-jsonl-two-transcribes-2026-12-29.json)：原样上游两次 transcribe 的反例。
- [upstream-encoding-raw-glyph-n8.json](../../tools/local_combo/evidence/upstream-encoding-raw-glyph-n8.json)：media-bench raw/glyph N=8 两行只读快照（带源 CSV SHA-256）。

复跑（POSIX 路径用 `$env:` 等价变量，详见 [tools/local_combo/README.md](../../tools/local_combo/README.md)）：

```powershell
$env:HR_LOCAL_AUDIO_CACHE = '<external cache>'
$env:HR_AUDIO_CUDA_LIBS_DIR = '<CUDA 12 DLL dir>'
python tools/local_combo/combo_bench.py residency --alt-rounds 20 --conc-rounds 30 --warmup 1 --tag 2026-12-29
python tools/local_combo/upstream_serve_jsonl_probe.py --tag 2026-12-29
python tools/local_combo/combo_bench.py refusals --tag 2026-12-29
python tools/local_combo/token_estimate.py --tag 2026-12-29
# 或 .\tools\local_combo\run_all.ps1
```

证据脱敏：路径只存占位符（`<HR_LOCAL_AUDIO_CACHE>`、`<HR_AUDIO_CUDA_LIBS_DIR>`、`~/.EasyOCR/model`、`<WAV_INPUT>`）；脚本断言输出不含 home 目录或 `X:\Users\…` 路径；无截图/音频/密钥/账号。

### 限制与未测

1. **共享 GPU**：`nvidia-smi used` 包含非 benchmark 桌面客户端（本机 baseline 已约 1.07 GiB），是整卡粗粒度信号，不是 per-process 分区或独占；ASR 的 delta 峰值受其他客户端和采样时刻影响。target 以整卡 used 峰值判定已通过。
2. **单次 canonical run 与波动**：同机其他任务会明显改变启动时延、P50/P99 和 baseline。本报告与提交证据是最终一次完整落盘运行；未把它刻画为稳定 SLA。复跑得到不同的绝对数字属正常，结构性结论（两 worker 可驻留、远低于 5.5 GB、无失败、拒收 typed）不依赖单个百分位。
3. **上游修复待合并**：本次实测使用旧 `617c1892` 分支上的 additive driver；`178e43d9` 已修复 `serve-jsonl`（同 backend + 每请求新 VAD/pipeline）但未合入本分支，尚未用修复后的 CLI 重跑联合测量（lead 计划合并后复跑）。驱动层每请求新建 VAD/session 的 CPU 成本已计入 ASR client latency。
4. **范围**：两个真实 worker 是直接通过各自 JSONL 协议驱动，未经过 Rust Host/Trigger 的准入、撤权、过期、取消或云端 fallback 语义；无真实屏幕/麦克风、无 paced 回放、无 barge-in、无长时 soak/泄漏、无批处理/多并发请求队列压力、无 Linux 结果。一次 960×540 帧与一个 3.535 s 合成英文 WAV，结果不可外推为任意尺寸/模型/持续负荷。
5. **拒收证明的范围**：typed error + 非零 exit + 无 ready/无成功结果 + 脚本审计无 CPU fallback 路径；未做 CPU 指令或内核网络级证明，未测试所有可能的内部异常路径（本次仅低/高/缺失预算与隐藏 CUDA）。ASR `to_dict` 不含 message，仅 code/details。
6. **云对照**：全部云端延迟/成功率/计费 NOT TESTED；token 为仓库预算公式 + 占位 prompt 的离线估算，不等于供应商实际 token 或价格；动态场景本地 token 是 960×540 OCR 输出中位数 proxy。
