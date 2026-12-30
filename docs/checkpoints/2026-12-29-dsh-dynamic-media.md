# 2026-12-29 · 九种视频转图编码的动态 UI 实测与推荐策略

[编码说明](../ENCODINGS.md) · [主动观察](../ACTIVE-VISION.md) · [复现脚本与原始数据](../../kernel/benchmarks/dynamic-media/README.md) · [基准代码](../../kernel/examples/bench_dynamic_media.rs)

**结论先行**：在 1280×720、16 Hz、六类合成动态 UI、9 种编码 × 采样窗口 {2,4,8,16} 帧 × 5 次重复的实测里，**最新帧保真的 raw / glyph / slit 的 EasyOCR 关键字段召回为 1.000**；**flow 0.972（近似 1.000）**；**rgb 0.685、trail 0.861、boxes 0.877、grid 0.901、rank 0.057**。但成本的最低点不是准确率的最优点：rank 字节最少而几乎不可读，grid 字节最多；raw / glyph 的端到端就绪耗时 P50 已约 8 ms，其中 **JPEG q90 占约九成**。此外，用真实 Host 对 raw/grid 的多图请求补测了 `capture.budget.max_images`（§2.6）：K=8、max_images=2 时实际请求体从 8 图裁成最后 2 图（raw 1,368,117→349,212 B，grid 2,342,664→593,154 B），真实 `degraded` 事件记明丢掉 6 张最老未 pinned 图。§2.7 又把预算边界扩到 `max_bytes`/`max_tokens`/pinned（K=8 raw/grid）：字节/视觉 token 阈值可精确裁到最后 m 张，但 pinned 会改变淘汰顺序——最老 pinned 图被保留（可排掉更新图），3 张 pinned 面对 `max_images=2` 时 Host 仍发出 3 张并报 “cannot be met: every remaining image is pinned”，是超发而不是拒绝。本报告据此给出 3 套推荐默认策略；**没有修改任何生产默认值，也没有调用 VLM 或付费 API**——识别准确率来自本机缓存 EasyOCR 对可见文字/状态的探针，不是模型任务成功率。

## 1. 测了什么、没有测什么

### 1.1 合成动态 UI 集（6 场景 × 16 帧，确定性、无隐私）

[`synth_ui.py`](../../kernel/benchmarks/dynamic-media/synth_ui.py) 用 Pillow（本机 Segoe UI / Segoe UI Bold）以固定种子渲染 1280×720 的六类界面，每场景 16 帧、相邻 62.5 ms（16 Hz，与 `slit.sample_rate_hz` 默认值一致）。这六类是合成界面而非真实用户截图；最终帧的 ground-truth token 在渲染前写入手工登记表，OCR 不能反改标注。

| 场景 | 动态内容 | 最终帧 OCR 计分 token（4–7 个，共 32 个） | token 数 |
|---|---|---|---:|
| `text_change`（文字变化） | 文档编辑器：状态徽标 IDLE→EDITING→SAVING→SAVED，句子逐帧键入，Revision 递增，最后 3 帧弹出 Draft saved | Design review notes; STATUS: SAVED; Owner: Maya Chen; Due: Friday 14:00; Revision 7 approved; Final review is complete; Draft saved | 7 |
| `progress`（进度） | 导出对话框：百分比 12→100、进度条、旋转指示器、按钮/文案切换 | EXPORT COMPLETE; All 128 files uploaded; PROGRESS 100%; ZIP archive 248 MB | 4 |
| `pointer`（移动指针） | 通知设置：指针移动、悬停行高亮、两次点击（Email alerts 的 OFF→ON、Apply）、toast；附 20 个本地交互事件供 glyph 读取 | Notification settings; Email alerts: ON; Desktop alerts: ON; Weekly digest: OFF; Settings applied | 5 |
| `scroll`（滚动） | 收件箱列表每帧下滚 12 px（总 180 px）、滚动条滑块移动；末帧完整可见 5 行主题 | INBOX 24 messages; Design review notes; Budget forecast; New team members; Release 3.2 status; Customer feedback | 6 |
| `multi_region`（多区域） | 四张卡片 CPU/MEMORY/BUILD/ALERTS 每帧各自变数值与 sparkline 柱 | SYSTEM DASHBOARD; CPU LOAD 64%; MEMORY 48%; BUILD PROGRESS 87%; ALERTS 12 | 5 |
| `noise`（噪声） | 网络监视器：左卡干净文字逐帧变化；右侧约 44% 面积是每帧全新 32×30 随机噪声块 + 扫描线 | NETWORK MONITOR; SIGNAL STATUS; SIGNAL UNSTABLE; PACKET LOSS 12%; Probe: edge-gateway-03 | 5 |

输入时间戳为首帧 10,000,000 µs、每帧 +62,500 µs。对帧数 N，取该场景**最后 N 帧**送入一次 `media::encode::encode`（N=2/4/8/16 → 窗口 62.5/187.5/437.5/937.5 ms）。所有编码使用 `EncodeParams::default()`；`pointer` 的 20 个事件（16 move、2 click、1 hover、1 key）按 manifest 的时间戳传给 `EncodeRequest.events`，只有 glyph 读取。N 指**同一张编码图的采样帧数**，不是一次请求并列 N 张图片（§2.6 的请求级补充里 K 才是并列张数；两者不要混淆）。

窗口更小不总能成功：[`Encoding::min_frames()`](../../kernel/src/media/encode.rs) 为 raw/glyph 1、flow/rank/slit/boxes 2、rgb/trail 3、grid 4。N=2 时 rgb（需 3）、trail（需 3）、grid（需 4）必须按 `TooFewFrames` 拒绝；benchmark 把拒绝原样记入（6 场景 × 3 编码 = 18 条 `rejected` 条件），**不用重复帧补齐**。

### 1.2 字节与耗时的边界

[`bench_dynamic_media.rs`](../../kernel/examples/bench_dynamic_media.rs) 每个条件先 warmup 1 次（丢弃），再测 5 次；每次重复按同一顺序执行四段并分别计时：

1. `encode_ns`：`media::encode::encode(&EncodeRequest)` 的完整调用（RGBA→`EncodedImage`＋annotations），纯编码函数。
2. `jpeg_ns`：`media::codec::encode_jpeg(pixels, width, height, quality=90)`——与 [`host::image_url`](../../kernel/src/host/mod.rs) 对编码图做 JPEG 时同一入口；quality 90 是 [`device.capture_quality` 默认值](../../kernel/src/host/config.rs)。默认 4:2:0 采样。
3. `base64_data_url_ns`：`adapter::base64_encode` + `"data:image/jpeg;base64,"` 前缀（即 `host::image_url` 返回的 URL）。
4. `json_ns`：构造一个 `input_image` 内容部件并 `serde_json::to_vec` 成 UTF-8 JSON：`{"type":"input_image","image_url":"data:image/jpeg;base64,..."}`。

**`total_ns` = 四段之和，边界是“这一张编码图的 `input_image` 部件已可发送”**。**不包含**：采集/调度、prompt 文本、annotations 的文本序列化、整个请求信封（role/messages）、HTTP/TLS、模型推理。annotations 只做字节记账：用与 [`host::assembly::annotation_text`](../../kernel/src/host/assembly.rs) 同格式的复刻函数（示例代码内注释），字节数记在 `annotation_note_bytes` / `annotation_note_json_bytes`，不计时。以上四段是**单图部件级**主基准：每次条件只产出并序列化一张图，不覆盖完整请求信封、annotations 文本序列化或 `capture.budget.max_images` 的裁剪。**请求级补充见 §2.6**：走真实 Host 组装 + 离线 `HttpBackend` Recorder 读取完整 `req.body`，对 raw/grid 的 2/4/8 张候选图与 Trigger/Host `max_images`=2/4/8（以及两级 min 对照）实测；其边界与数据与本节分开，不混用计时口径；`max_bytes`/`max_tokens`/pinned 的补测见 §2.7。

**载荷列**（`summary_conditions.csv` 每行都有）：`encoded_width/height`、`encoded_rgba_bytes`（JPEG 前像素）、`jpeg_bytes`、`base64_chars`、`data_url_bytes`（host 字节预算按 URL 长度计的口径）、`image_part_json_bytes`（**表中默认的“载荷”**：on-wire JSON 部件 UTF-8 字节）、`annotation_count`、`annotation_note_bytes`、`annotation_note_json_bytes`、`image_plus_annotation_json_bytes`。

**帧龄**（相对最终帧与“就绪”时刻）：`frame_offsets_from_final_us` 是所选 N 帧相对最后帧的采集偏移（负值，最老在前），窗口跨度 `window_span_us` = 首帧到末帧。设该次重复的总耗时为 T：`newest_age_us = T`（末帧采集→请求部件就绪）、`oldest_age_us = window_span_us + T`、`mean_age_us = T + window_span_us/2`。**不包含**采集调度、队列等待、网络或模型时间，也不把采集后的 warmup 算进去；这里的“请求时刻”是**部件就绪**时刻。

**仅每个 ok 条件的第 1 次实测重复（`repeat == 0`）**做自检（warmup 与 repeat 2–5 不验）：JPEG 必须能被 `zune-jpeg decode_jpeg` 解码回声明的宽高 RGBA 长度；JSON 必须能解析、type 为 `input_image`、URL 长度等于 data URL、前缀正确。自检失败即整次 benchmark 退出非零——198 个 ok 条件 × 1 次 = **198 次首测自检全部通过**；990 条是计时实测总数（含这 198 条首测和未自检的 792 条），**不是 990 次自检**。

### 1.3 识别准确率怎么算

[`ocr_eval.py`](../../kernel/benchmarks/dynamic-media/ocr_eval.py) 对每个成功条件在 `--emit` 目录写出的 PPM（`encode` 输出、JPEG q90 之前）做本机 OCR：`easyocr.Reader(["ch_sim","en"], gpu=True, download_enabled=False)`，`readtext(detail=1, paragraph=False, text_threshold=0.5, low_text=0.3)`，缓存模型仅 `craft_mlt_25k.pth`（83,152,330 B）和 `zh_sim_g2.pth`（21,951,421 B）；198 张全部成功、无异常，合计 100.8 s，reader 加载约 2.0 s，CUDA 可用（**未静默回退 CPU**）。这是文字/状态**可见性探针**，不是 VLM、不是任务成功率、不涉及任何远程模型或付费 API。

- 阅读顺序：按 OCR 框中心 y 排序，中心差在 max(12 px, 0.45×框高) 内归为同一行，行内按左 x 排序；原始框顺序与框坐标在 `raw_ocr.json` 保留。归一化只留大写 ASCII 字母和数字（标点/空格差异不扣分，例如 `Owner: Maya Chen` 被 OCR 拆成 Owner:/Maya/Chen 三个框仍可拼回）。
- **严格 token 召回**（主指标）= 最终帧登记的 token（归一化后）是阅读顺序 OCR 文本的子串的比例。各场景 token 数不等：text_change 7、progress 4、pointer 5、scroll 6、multi_region 5、noise 5（共 32 个）；单 token 命中贡献分别是 1/7、1/4、1/5、1/6、1/5、1/5。汇总的“6 场景均值”是**场景等权平均**（每个场景先算自己的 recall，再平均），不是按 32 个 token 总数加权。
- **宽松召回**（辅指标，阈值 0.85；只表示近似可见性，**不代表状态数值正确，也不保守**）= 严格未命中的 token 与单个 OCR 框或最多 4 个相邻框拼接串的 Levenshtein 相似度 ≥ 0.85 时算命中。198 例中 strict 未命中被 fuzzy“救回”共 31 次，其中 **16 次**改变或丢失了数字序列：如 `CPU LOAD 64%`→`CPULOAD66%`（64→66）、`BUILD PROGRESS 87%`→`BUILDPROGRESS82%`（87→82）、`ALERTS 12`→`ALERTS2`（12→2）、`PACKET LOSS 12%`→`PACKETLOSS10%`（12→10）、`Revision 7 approved`→`REVISIONAPPROVED`（丢 7）。对状态/数值来说，改一位或少一位就是读错。**strict 是唯一主指标；fuzzy 不加分、不作状态正确背书，不得用 0.842 等 fuzzy 值替 rgb 的数值正确性辩护。**
- 注意两个反例边界：**grid** 的 OCR 是四格整图，命中可能来自较早的格子而不证明最终格读对；**rgb / trail** 的命中也可能来自旧时刻的残留文字。OCR 只测“可见文字能否被读出”，不测箭头/切片/框的语义是否被理解，也不测操作正确性。

### 1.4 环境

| 项 | 值（详见 [`environment.json`](../../kernel/benchmarks/dynamic-media/results/environment.json) 与 [`raw_ocr.json`](../../kernel/benchmarks/dynamic-media/results/raw_ocr.json) 的 meta） |
|---|---|
| 基准 | 分支 `dsh/dynamic-encoding-bench`，基线 `main 3ec81e0d`；release 构建，`--all-features` |
| OS | Windows 11 专业版 26200 x64（`Windows-11-10.0.26200-SP0`） |
| CPU | AMD Ryzen 9 7940HX with Radeon Graphics，16 物理核 / 32 逻辑线程 |
| RAM / GPU | 16,412,348,416 B RAM；NVIDIA GeForce RTX 4060 Laptop GPU 8,585,216,000 B，驱动 610.62，CUDA 12.6，compute capability 8.9 |
| Rust | rustc 1.96.0 / cargo 1.96.0 |
| Python / OCR | Python 3.14.4；EasyOCR 1.7.2；torch 运行时 2.14.0.dev20260613+cu126（`importlib.metadata` 报 2.12.0+cu126）；Pillow 12.2.0；numpy 2.4.6；matplotlib 3.11.0 |
| 测量时间 | 主基准 2026-12-29 23:16:26–23:16:46 +08:00（20 s）；OCR 随后约 101 s＋2 s 加载；请求级补充 2026-12-30 00:22:51–00:23:31（40 s，同一机器/分支） |

**测量限制**：单机、单次会话，未隔离 CPU/GPU，未记录同时段其他工作负载，没有做 10,000 观测 / 5 轮 / 稳定运行的性能声明；P95/max 是 5 次重复上的样本统计（P95 为线性插值），只能作同机同时段比较，不宜当绝对性能保证。基准不测内存/CPU 利用率、并行任务干扰或 GPU 时间。

## 2. 结果

原始文件：[`raw_measurements.json`](../../kernel/benchmarks/dynamic-media/results/raw_measurements.json)（216 条件，198 ok / 18 rejected，990 次运行）、[`raw_ocr.json`](../../kernel/benchmarks/dynamic-media/results/raw_ocr.json)（198 例）、逐条件 [`summary_conditions.csv`](../../kernel/benchmarks/dynamic-media/results/summary_conditions.csv)、池化 [`summary_pooled.csv`](../../kernel/benchmarks/dynamic-media/results/summary_pooled.csv)、[`report_tables.md`](../../kernel/benchmarks/dynamic-media/results/report_tables.md)。阈值统计由 `analyze.py` 从两份原始 JSON 重算，非手抄。

### 2.1 覆盖：哪些帧数可行

| 编码 | N=2 | N=4 | N=8 | N=16 |
|---|---|---|---|---|
| raw | ok | ok | ok | ok |
| flow | ok | ok | ok | ok |
| rgb | **rejected: TooFewFrames（需 3）** | ok | ok | ok |
| rank | ok | ok | ok | ok |
| slit | ok | ok | ok | ok |
| boxes | ok | ok | ok | ok |
| glyph | ok | ok | ok | ok |
| trail | **rejected: TooFewFrames（需 3）** | ok | ok | ok |
| grid | **rejected: TooFewFrames（需 4）** | ok | ok | ok |

含义：2 帧窗口（62.5 ms）里能用的只有 raw/glyph/flow/rank/slit/boxes；rgb/trail/grid 若被策略选中就必须采到 ≥min_frames，否则整次失败而不是降级。要“至少 4 个时刻”的 grid 不可能用 2 帧省成本。

### 2.2 载荷：字节数（N=8，6 场景均值）

| 编码 | image_part_json KiB | jpeg KiB | 说明（同表 3 的场景范围） |
|---|---:|---:|---|
| raw | 130.5 | 97.8 | 场景 100.2–177.7 KiB；最新帧原样 |
| flow | 132.3 | 99.2 | 100.2–177.9；箭头/圆点很短，几乎不增加 JPEG |
| rgb | 143.4 | 107.5 | 94.8–205.2；三通道时间复用 |
| rank | **76.8** | **57.6** | 31.8–142.9；平均最小，但 scroll 场景 142.9 > raw 121.1；不可读（见 2.5） |
| slit | 134.4 | 100.7 | 103.5–182.7；多出 64 px 带宽（+64 px 宽），压缩后只多 ~4 KiB |
| boxes | 157.1 | 117.8 | 110.2–211.7；框/标签增加 |
| glyph | 131.0 | 98.2 | 100.2–177.7；事件图元约 +0.4 KiB 均值 |
| trail | 134.6 | 100.9 | 100.2–172.8 |
| grid | **212.5** | **159.3** | 156.2–311.1；2×2 拼图 + 黑边/角标，比 raw 多 63% |

完整 6 场景 × 9 编码的 KiB 矩阵见 [`report_tables.md` 表 3](../../kernel/benchmarks/dynamic-media/results/report_tables.md)；逐场景/逐条件的精确字节在 raw JSON 与 `summary_conditions.csv`。**载荷随 N 基本平稳**（raw/glyph 完全不变；flow/rgb/trail 只有小幅波动），**随场景内容变化很大**：raw 100→178 KiB，grid 156→311 KiB，是内容和压缩率共同决定，不是编码名单独决定。注意 `image_part_json_bytes` 比 `data_url_bytes` 多约几十字节的类型/JSON 开销；`encoded_rgba_bytes` 是 3.69 MB 上下（slit 3.87 MB、grid 约 3.70 MB），是内存中转量而不是线上载荷。

### 2.3 耗时：编码 + 序列化到部件就绪（N=8 汇总，5 次重复）

[图 1：N=8 由各阶段构成的平均耗时](../figures/dynamic-media/latency-components-n8.png)

| 编码 | encode P50 ms | jpeg P50 ms | base64+url P50 ms | json P50 ms | **total P50 / P95 / max ms** | 就绪时最新帧龄 P50 | 最老帧龄 P50 |
|---|---:|---:|---:|---:|---:|---:|---:|
| raw | 0.670 | 7.194 | 0.080 | 0.091 | **8.056 / 8.683 / 8.748** | 8.055 | 445.555 |
| flow | 3.722 | 7.155 | 0.089 | 0.085 | **10.958 / 19.176 / 19.436** | 10.957 | 448.457 |
| rgb | 4.047 | 7.217 | 0.100 | 0.096 | **11.456 / 12.337 / 12.620** | 11.456 | 448.956 |
| rank | 21.552 | 6.868 | 0.043 | 0.049 | **28.413 / 34.173 / 40.127** | 28.413 | 465.913 |
| slit | 12.973 | 7.574 | 0.098 | 0.087 | **20.612 / 22.958 / 23.459** | 20.611 | 458.111 |
| boxes | 10.915 | 7.194 | 0.116 | 0.122 | **18.469 / 21.719 / 21.742** | 18.468 | 455.969 |
| glyph | 0.722 | 6.938 | 0.071 | 0.080 | **7.980 / 8.817 / 9.666** | 7.979 | 445.479 |
| trail | 6.491 | 7.022 | 0.089 | 0.087 | **13.848 / 15.095 / 15.473** | 13.848 | 451.347 |
| grid | 3.526 | 7.800 | 0.137 | 0.157 | **11.633 / 13.540 / 14.293** | 11.633 | 449.132 |

- 单看 `encode`：raw 0.67 ms、glyph 0.72 ms、grid 3.53 ms、flow 3.72 ms、rgb 4.05 ms、trail 6.49 ms、boxes 10.92 ms、slit 12.97 ms、rank 21.55 ms。**但到请求就绪时**，raw/glyph 约 8 ms，JPEG q90 分别占其平均总耗时（8.07/7.96 ms）的 **90% / 88%**；rank 的 encode 占其总均值 28.77 ms 的 75%；slit 63%；boxes 60%。**要降低默认路径延迟，先解决每张图 ~7 ms 的 JPEG q90 + 约 0.15 ms 的 base64/JSON，而不是只挑 encode 更快的编码**。所有 `*_mean_ms` 均值都由整数 ns 总和除以次数后按 `ROUND_HALF_UP` 四舍五入到 0.001 ms（payload 字节均值同样整数求和后 half-up 到 0.1 B），避免浮点累加把 0.0995 写成 0.099 的偏差。本基准没有改变 q90，也没有测降质/降分辨率/预编码缓存等替代方案。
- 耗时强依赖场景：flow 在 pointer（小范围移动）P50 9.706 ms、在 noise（大面积随机变化）19.128 ms、scroll 11.583 ms；rank 在 multi_region P50 32.451 ms（P95 39.218），text_change 29.555；boxes 在 scroll 21.718、pointer 16.950。**只用 pooled P50/P95 会掩盖这些差异**——table 2 给了全部 6×9 的 P50（括号 P95）。

随 N 的池化总耗时 P50 如下（逐场景×编码的 P50/P95 见 [`report_tables.md` 表 2](../../kernel/benchmarks/dynamic-media/results/report_tables.md)）:

| 编码 | N=2 | N=4 | N=8 | N=16 |
|---|---:|---:|---:|---:|
| raw | 8.021 | 8.109 | 8.056 | 8.114 |
| flow | 11.631 | 11.234 | 10.958 | 11.327 |
| rgb | rejected | 11.457 | 11.456 | 11.466 |
| rank | 22.590 | 23.761 | 28.413 | 36.086 |
| slit | 11.195 | 14.202 | 20.612 | 32.622 |
| boxes | 10.534 | 13.112 | 18.469 | 28.582 |
| glyph | 8.087 | 8.072 | 7.980 | 7.990 |
| trail | rejected | 13.891 | 13.848 | 14.170 |
| grid | rejected | 11.541 | 11.633 | 11.480 |

- raw/glyph 只用最新帧，flow 只用最后两帧，trail 只用最后三帧 → 它们的耗时基本不随 N 变（上表）。**slit 的耗时随 N 近似线性增长**（11.2→32.6 ms）、**boxes 随帧对数与变化量增长**（10.5→28.6 ms）、**rank 随窗口 T 增长**（22.6→36.1 ms；N=16 的 P95 40.588 ms、max 41.989 ms）。**要开 16 帧窗口，先接受这些增长**；若只要 flow，N>2 没有算法收益，只是更老的首帧（见 2.4）。
- 池化 [图 3：载荷与耗时随 N](../figures/dynamic-media/latency-by-frames.png)、[图 4：载荷随 N](../figures/dynamic-media/payload-by-frames.png)。

### 2.4 帧龄：窗口跨度通常比本地编码耗时大一个量级

16 Hz 下窗口跨度 = (N−1)×62.5 ms。由于 `newest_age_us = total_ns/1000`、`oldest_age_us = window_span_us + newest_age_us`，**“最老帧在就绪时有多旧”由窗口长度主导**：

| N | 窗口跨度 ms | 就绪时最新帧龄 P50 范围（跨 9 编码，有效者） | 就绪时最老帧龄 P50 范围 | 结论 |
|---:|---:|---:|---:|---|
| 2 | 62.5 | 8.0–22.6 ms | 70.5–85.1 ms | 最鲜；但 rgb/trail/grid 不可用 |
| 4 | 187.5 | 8.1–23.8 ms | 195.6–211.3 ms | 可接受“刚发生过”的短窗（≈0.2 s） |
| 8 | 437.5 | 8.0–28.4 ms | 445.5–465.9 ms | 默认 8 帧的“最老证据”已约 0.45 s 旧 |
| 16 | 937.5 | 8.0–36.1 ms | 945.5–973.6 ms | 约 1 s 的窗口，最老≈0.95–0.97 s；只适合允许旧证据的任务 |

每条件精确 P50/P95/max（含最新、最老、均值）在 `summary_conditions.csv` 的 `newest_age_* / oldest_age_* / mean_age_*` 列，原始逐次值在 `raw_measurements.json` 的 `runs[].*_age_us`。**这张表不含“等待模型/调度”的龄**；如果实际系统中请求排队或模型首 token 更慢，携带的最老帧会更旧，建议按具体 SLA 再留余量。

### 2.5 识别准确率：EasyOCR token 召回

[图 5：N=8 严格 token 召回热力图](../figures/dynamic-media/recall-heatmap-n8.png)

**N=8（437.5 ms 窗口）严格 token 召回（各场景 4–7 个 token 的命中比例，共 32 个；下表“6 场景等权均值”是每个场景 recall 的等权平均，不是按 token 总数加权；原始 OCR 文本在 `raw_ocr.json`，逐 token 命中/漏记在 `summary_tokens_n8.csv`）**

| 场景 | raw | flow | rgb | rank | slit | boxes | glyph | trail | grid |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| text_change | 1.000 | 1.000 | 0.857 | 0.143 | 1.000 | 0.714 | 1.000 | 1.000 | 0.857 |
| progress | 1.000 | 1.000 | 0.250 | 0.000 | 1.000 | 0.750 | 1.000 | 0.500 | 0.750 |
| pointer | 1.000 | 1.000 | 1.000 | 0.200 | 1.000 | 0.800 | 1.000 | 1.000 | 1.000 |
| scroll | 1.000 | 0.833 | 1.000 | 0.000 | 1.000 | 1.000 | 1.000 | 0.667 | 1.000 |
| multi_region | 1.000 | 1.000 | 0.200 | 0.000 | 1.000 | 1.000 | 1.000 | 1.000 | 1.000 |
| noise | 1.000 | 1.000 | 0.800 | 0.000 | 1.000 | 1.000 | 1.000 | 1.000 | 0.800 |
| **6 场景等权均值** | **1.000** | **0.972** | **0.685** | **0.057** | **1.000** | **0.877** | **1.000** | **0.861** | **0.901** |

**严格 / 宽松(≥0.85) 均值随窗口 N（各场景等权平均；括号内为有效场景数；rejected 表示该 N 下无有效条件）**

| 编码 | N=2 | N=4 | N=8 | N=16 |
|---|---:|---:|---:|---:|
| raw | 1.000 / 1.000 (6) | 1.000 / 1.000 (6) | 1.000 / 1.000 (6) | 1.000 / 1.000 (6) |
| flow | 0.972 / 1.000 (6) | 0.972 / 1.000 (6) | 0.972 / 1.000 (6) | 0.972 / 1.000 (6) |
| rgb | rejected | 0.758 / 0.819 (6) | 0.685 / 0.842 (6) | 0.542 / 0.723 (6) |
| rank | 0.000 / 0.000 (6) | 0.113 / 0.168 (6) | 0.057 / 0.090 (6) | 0.057 / 0.090 (6) |
| slit | 1.000 / 1.000 (6) | 1.000 / 1.000 (6) | 1.000 / 1.000 (6) | 1.000 / 1.000 (6) |
| boxes | 1.000 / 1.000 (6) | 0.958 / 0.958 (6) | 0.877 / 0.935 (6) | 0.887 / 0.935 (6) |
| glyph | 1.000 / 1.000 (6) | 1.000 / 1.000 (6) | 1.000 / 1.000 (6) | 1.000 / 1.000 (6) |
| trail | rejected | 0.861 / 0.889 (6) | 0.861 / 0.889 (6) | 0.861 / 0.889 (6) |
| grid | rejected | 0.901 / 0.925 (6) | 0.901 / 0.925 (6) | 0.901 / 0.925 (6) |

**fuzzy 列不是准确率备份、也不保守。** 全部 198 例中 strict 未命中→fuzzy 命中 31 次，其中 **16 次**改变或丢失数字序列：`CPU LOAD 64%`→`CPULOAD66%`、`BUILD PROGRESS 87%`→`BUILDPROGRESS82%`、`ALERTS 12`→`ALERTS2`、`PACKET LOSS 12%`→`PACKETLOSS10%`、`Revision 7 approved`→`REVISIONAPPROVED`（丢 7）等。它只说明字符串近似，**不表示可见状态/数值正确**；主结论只用严格 strict，不得用 0.842 等 fuzzy 值为 rgb 数值正确性背书。

[图 6：均值随 N 的召回曲线](../figures/dynamic-media/recall-by-frames.png) · [图 7：N=8、progress 场景九种 encode 输出对照（JPEG 前）](../figures/dynamic-media/contact-sheet-progress-n8.png)

**怎么读：**

- **raw / glyph / slit：1.000 贯穿所有可用 N。** raw 与 glyph 都以最新帧为底；glyph 画的事件图元没有遮住这些场景的关键文字。slit 的背景是新帧原图，右侧切带不压文字，所以 OCR 能 100% 读末帧——但这**不等价于** slit 的带被理解（见 1.3 边界）。
- **flow：0.972 严格、1.000 宽松。** 唯一严格漏项是 scroll 场景的 `Customer feedback` 被读成 `Customen feedback`（单字 OCR 误读；宽松阈值算命中）。在 noise 这种全屏随机变化下它仍然 0.972，但成本明显升高（2.3）。
- **rgb：0.685 严格 / 0.842 宽松，并且随 N 变大而变差（0.758→0.542）。** 原因是 R/G/B 三个通道各来自首/中/末帧的灰度；OCR 会把旧时刻的字当成当前状态。例（N=8）：progress 读出 `Exporting project archive / PROGRESS 86%`（未读最终的 EXPORT COMPLETE / 100%）；multi_region 读出 CPULOAD 66%、MEMORY 5%、BUILD 82%、ALERTS 2 等旧值（最终是 64/48/87/12）；noise 读 PACKET LOSS 10%（最终 12%）；text_change 把 `Revision 7 approved` 读成 `Revision | approved`。它的 0.842 宽松值把上述 `CPULOAD66%`、`BUILDPROGRESS82%`、`ALERTS2`、`PACKETLOSS10%` 等旧/错数字当作近似命中，不能据此认为 rgb 的数值部分正确。**不要用 rgb 读最终状态**。
- **trail：0.861 / 0.889，和 N 无关（只用最后 3 帧）。** progress 只 0.50（残影把新旧百分比混在一起，未读出 All 128 files uploaded / PROGRESS 100%），scroll 0.667（New team members、Release 3.2 status 被残影/重叠干扰）。text_change、pointer、multi_region、noise 保持 1.0。**适合短时、小幅运动；进度/滚动等大幅或留影文本不能单靠它**。
- **boxes：0.877 / 0.935；随 N 增大先升后略降（N=4 的 0.958 最好）。** 默认 overlay 的边框/编号标签盖到变化区文字：text_change 0.714（Revision 7 approved、Final review is complete 被读坏），progress 0.750（PROGRESS 100% 读成 PROGRESSIIOO% 等），pointer 0.800（Email alerts: ON 读成 OW:）；对应的 multi_region/noise/scroll 保持 1.0。**用于“哪里变了/因果次序”定位可以，关键文字请用 raw/glyph 另发**。ribbon 版式未测。
- **grid：0.901 / 0.925，N=4/8/16 几乎一样。** 漏项都是小字：progress 的 `ZIP archive 248 MB`（248 读成 245）、noise 的 `Probe: edge-gateway-03`（读成 Frooe...）、text_change 的 `Draft saved`（读成 Dratt saved 等）。2×2 半分辨率让 30 px 小字到 15 px 后 OCR 更容易错；另外整图 OCR 混合四格，**token 命中可能来自旧格而非最终格**，不能据此断言最终状态全对。
- **rank：0.057 / 0.090，24 个有效条件中 17 个严格召回为 0。** 静止背景被抵消成中性灰 128，整屏文字变成浮雕噪声，OCR 无字可读；少数命中是碰巧残片（如 pointer 的 Settings applied）。rank 的 76.8 KiB 最低均值**不是可读性替代**：可做运动/进度辅助信号，不能当状态证据。

### 2.6 请求级补充：多图采样与 `capture.budget.max_images` 的真实裁剪

**为什么补这一节。** §2.1–§2.5 的主基准每次只构建一张 `input_image` 部件（§1.2），不含 prompt/annotations/请求信封，也看不到 Host 的 `capture.budget.max_images` 在**发给模型的最终请求**里会不会裁图。本节不改 Host、不新增测试，只用公开 Host API 和离线 `HttpBackend` 走真实轮次，读取 HTTP 后端看到的完整 `req.body`：覆盖 **2/4/8 张候选图** × `max_images` **不限/2/4/8**，编码为 **raw** 和动态编码 **grid**。实现见 [`bench_dynamic_media_request.rs`](../../kernel/examples/bench_dynamic_media_request.rs)，原始数据 [`raw_request_budget.json`](../../kernel/benchmarks/dynamic-media/results/raw_request_budget.json)，汇总 [`summary_request_budget.csv`](../../kernel/benchmarks/dynamic-media/results/summary_request_budget.csv)、逐次 [`summary_request_budget_runs.csv`](../../kernel/benchmarks/dynamic-media/results/summary_request_budget_runs.csv)、生成表 [`report_tables_request.md`](../../kernel/benchmarks/dynamic-media/results/report_tables_request.md)。补充运行于 2026-12-30 00:22:51–00:23:31 +08:00（release，40 s，32 条件 × [1 预热 + 5 实测] = 160 条实测）。

**采样、Host 路径和计时边界**

- **同一动态序列按窗口采多张。** 场景取主集的 `multi_region`（四张卡片每帧都变数值与 sparkline）。K∈{2,4,8} 时取**最后 K 个采样窗**，结束帧依次为 16−K,…,15（旧→新）；每个 raw 候选只用其结束帧（1 帧），每个 grid 候选是截至该结束帧的 4 帧拼图（`EncodeParams::default()`、JPEG q90、带 `encode()` 的 annotations）。所有候选按最老→最新放入同一个 feed 的 `PreparedSample::Images`、全部 `pinned:false`，feed 的 `latest.count=K`。候选之间差 1 帧（62.5 ms），grid 相邻窗口重叠；不是把同一张图复制 K 份。
- **真实 Host、真实请求 JSON。** 每次运行新建 Host：`Probe` 微秒时钟、`TimedDevice::recording`、Functions 协议的 model Trigger、`HttpTransport::with_backend` 装只记录不联网的 `Recorder`。`Host::deliver(ExternalChannel)` 后驱动 `Host::step` 直到轮次落定；`Recorder::open(&HttpRequest)` 拿到 Host 真正序列化的完整 `req.body`。`body_bytes` = `req.body` 的 UTF-8 字节数；`image_count` 来自解析 body 的 `input[].content[].type=="input_image"` 数量；交付 URL 与候选精确相等匹配并核对顺序；降级文本取真实 `RoundAssembled` 事件的 `degraded[]`；`dropped_count` = 候选数 − 图片部件数。**没有直接调 `assemble_dispatch`/`apply_image_budget`（`pub(super)`/私有）；测的是它们经 Host 后的真实结果。**
- **预算矩阵。** 主矩阵 = 2 编码 × K∈{2,4,8} × Trigger `capture.budget.max_images`∈{不设（不限）,2,4,8} = 24 条件；K=8 另加 Host 级 / 两级确认（`HostConfig.budget.max_images`=2、8；Trigger=8+Host=2；Trigger=2+Host=8）8 条件。每条件 1 次预热（丢弃）+ 5 次实测，**每次实测都是新 Host**，共 160 条。
- **计时边界（5 次重复的 P50/P95，ms）。** `deliver_start_us` 为 `Host::deliver` 前、`deliver_return_us` 为它返回后、`body_seen_us` 为 `Recorder::open` 进入后（解析前）的 Probe 微秒值。`dispatch_us`=`body_seen_us−deliver_start_us`；`assembly_serialization_us`=`body_seen_us−deliver_return_us`（**黑盒**：Host 调度/step、组装、预算裁剪、整个请求体序列化和 worker 交接；不是内部纯函数计时）；`settle_us` 到轮次彻底结束。**排除**预先生成 K 张编码图/JPEG/base64（在 staging 之前）、`Host::new`、注册、预热和进程启动；**不包含** HTTP/TLS 或模型时间。
- **帧龄边界。** 用同一 Probe 时钟，`stage_now` 为构造 block 时；候选图 `captured_us = stage_now − (15−结束帧)×62.5 ms`；图龄 = `body_seen_us − captured_us`（锚在该窗口末帧）。`oldest_image_age_us` = 交付图锚龄的最大值；`oldest_underlying_frame_age_us` 另加 grid 窗口内 3 个更早帧（187.5 ms）；raw 的窗口就只有结束帧，两者相等。

**K=8 的结果：8 张候选被真正裁成 2/4 张，降级来自真实事件**

| 编码 | Trigger `max_images` | 交付/候选 | 丢图 | 实际请求体 B | dispatch P50 / P95 ms | assembly+serial. P50 / P95 ms | newest 图龄 P50 ms | 最老图锚龄 P50 ms | 最老采样帧龄 P50 ms |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| raw | 不限 | 8/8 | 0 | 1,368,117 | 0.794 / 0.993 | 0.321 / 0.333 | 1.401 | 438.901 | 438.901 |
| raw | 2 | 2/8 | 6 | 349,212 | 0.676 / 0.732 | 0.142 / 0.171 | 1.124 | 63.624 | 63.624 |
| raw | 4 | 4/8 | 4 | 691,374 | 0.683 / 0.785 | 0.209 / 0.262 | 1.166 | 188.666 | 188.666 |
| raw | 8 | 8/8 | 0 | 1,368,117 | 0.880 / 1.088 | 0.376 / 0.492 | 1.318 | 438.818 | 438.818 |
| grid | 不限 | 8/8 | 0 | 2,342,664 | 1.413 / 1.888 | 0.856 / 1.086 | 2.020 | 439.520 | 627.020 |
| grid | 2 | 2/8 | 6 | 593,154 | 0.947 / 1.055 | 0.206 / 0.220 | 1.761 | 64.261 | 251.761 |
| grid | 4 | 4/8 | 4 | 1,178,602 | 1.115 / 1.486 | 0.520 / 0.811 | 1.964 | 189.464 | 376.964 |
| grid | 8 | 8/8 | 0 | 2,342,664 | 1.710 / 1.741 | 1.024 / 1.180 | 2.341 | 439.841 | 627.341 |

**降级事件与裁剪顺序（逐条核对过 160 条实测）**：发生裁剪的 **60 条**实测（12 个裁剪条件 × 5 次）的 `RoundAssembled.data.degraded` 都恰有一条 `the capture budget dropped 2/4/6 oldest unpinned image(s)`，数字等于 `requested−delivered`；其余 **100 条** `degraded=[]`。全部 `missing_feeds=[]`、无 aborted，全部 `image_count+ dropped_count = requested`。交付 URL 按顺序恰为**最后 delivered 张候选**：例如 K=8、`max_images=2` 交付候选下标 6、7（结束帧 14、15），4 张时交付 4..7（结束帧 12..15）——与 [`host/assembly.rs` 的 `trim_images`](../../kernel/src/host/assembly.rs) 每次移除最前一个未 pinned 的 `SuffixPart::Image` 一致，即**丢最老未 pinned 图，保留最新图**。两条两级对照（Trigger=8+Host=2、Trigger=2+Host=8）都只交付 2/8（raw 349,212 B、grid 593,154 B）并报同样 `dropped 6`，表明有效上限取两级非空值的 **min**。

**2/4/8 张 × `max_images` 不限/2/4/8 全矩阵（每格：实际请求体 B；交付/候选）**

| 编码 | K | 不限 | max_images=2 | max_images=4 | max_images=8 |
|---|---:|---:|---:|---:|---:|
| raw | 2 | 349,211 (2/2) | 349,211 (2/2) | 349,211 (2/2) | 349,211 (2/2) |
| raw | 4 | 691,373 (4/4) | 349,211 (2/4) | 691,373 (4/4) | 691,373 (4/4) |
| raw | 8 | 1,368,117 (8/8) | 349,212 (2/8) | 691,374 (4/8) | 1,368,117 (8/8) |
| grid | 2 | 593,154 (2/2) | 593,154 (2/2) | 593,154 (2/2) | 593,154 (2/2) |
| grid | 4 | 1,178,602 (4/4) | 593,154 (2/4) | 1,178,602 (4/4) | 1,178,602 (4/4) |
| grid | 8 | 2,342,664 (8/8) | 593,154 (2/8) | 1,178,602 (4/8) | 2,342,664 (8/8) |

只有 `max_images < K` 的格发生裁剪（raw/grid：K=4 且 M=2；K=8 且 M=2、4），`max_images ≥ K` 或不设时没有降级、字节与同 K 不限相同。Host 级单独设置（`HostConfig.budget.max_images`）在 K=8 复现同样边界：Host=2 → raw 2/8、349,212 B，grid 2/8、593,154 B；Host=8 → raw 8/8、1,368,117 B，grid 8/8、2,342,664 B。裁剪把请求体降到约 1/4（raw 8→2 −74.5%，grid −74.7%）或约 1/2（4 图：raw −49.5%、grid −49.7%）；Host 自己的 token 估算亦降（`RoundAssembled`：raw K=8 `input_tokens` 6,339→2,362，grid 8,530→2,910；完整值在 raw JSON 与汇总 CSV）。**`body_bytes` 在本次提交的 `raw_request_budget.json` 里每个 condition 的 5 次实测完全相同（min=max）；唯一的 1 B 差出现在不同 raw 配置之间，是系统性的，不是 run-to-run 噪声**：2 图交付（结束帧 14,15）时 K=2 的 4 个预算条件及 K=4/M=2 为 349,211 B，而 K=8/M=2、K=8 Host=2、K=8 两级两种顺序为 349,212 B；4 图交付时 K=4 不限/4/8 为 691,373 B，K=8/M=4 为 691,374 B；grid 同样交付集分别稳定 593,154 / 1,178,602 / 2,342,664 B，raw/grid 8 图分别稳定 1,368,117 / 2,342,664 B。1 B 差的根因未定位/未隔离，不应把它当噪声或据此反推公式；预算以 raw JSON 逐次值为准并留 1–2 B 余量。计时受共享机器负载影响明显（grid K=8 不限的 dispatch 单次 1.37–1.93 ms），只看量级：本次 P50 点估计在裁剪后较小，但 5 次重复、顺序未随机化，且同交付像素的 max_images=8 与不限之间也有差异（raw dispatch 0.880 vs 0.794 ms、grid 1.710 vs 1.413 ms），因此只能当方向/量级线索，不是因果常数或已验证优化。**1 B 差的新交叉证据：** §2.7 在更新后的 HEAD（8bda240e）上重测，同交付 raw/grid 的 2/4 图 `body_bytes` 均比本节 canonical raw 少 1 B（raw 349,211 vs 349,212、691,373 vs 691,374；grid 593,153 vs 593,154、1,178,601 vs 1,178,602）。原 raw 未改，两节各以自己 raw 为准，根因仍未定位。

**帧龄：裁剪保住最新图，并不让保留下来的图更“新”；它丢掉旧证据。**

- K=8 不限时，raw 交付结束帧 8..15，图龄 P50 从 438.90 ms（最老）到 1.40 ms（最新）；grid 的端点锚龄 439.52→2.02 ms，但其最老窗口从帧 5 开始，**最老实际采样帧龄 627.02 ms**（比锚龄多 187.5 ms）。
- `max_images=2`：只剩最后 2 张。raw 候选 6、7 的图龄 P50 = 63.62、1.12 ms（最老 63.62 ms）；grid 候选 6、7 的端点锚龄是 64.26、1.76 ms，但窗口从帧 11、12 开始，**最老实际采样帧龄 251.76 ms**。`max_images=4`：raw 候选 4..7，最老锚龄 188.67 ms，四张图龄约 188.67/126.17/63.67/1.17 ms；grid 候选 4..7，端点锚龄 189.46→1.96 ms，最老实际采样帧龄 376.96 ms。
- 因而 `max_images` 只按**图张数**削减：最新图龄始终约 1–2 ms，不因裁剪变新；变小的“最老图龄”只是因为最老的几张被删掉。每张交付图的 P50（及单次 max）逐项在 `summary_request_budget.csv` 的 `image_age_ms_p50_list` / `image_age_ms_max_list` 和 `report_tables_request.md` R3，逐次原始值在 `summary_request_budget_runs.csv` 的 `image_age_ms_list` 与 `raw_request_budget.json` 的 `runs[].image_ages_us`。

**对三套推荐策略的直接影响**

- **策略 A（保真锚点）**：多图请求里把 raw/glyph 主图放**最新/最后**（或 `pinned=true`；§2.7 已测；源码的 `trim_images` 只删 `!pinned`，但 pinned 总是保留并可能保留旧图/超发）；不要把锚点放在序列最老端。若预算 `max_images` 小于候选数，Host 确实会按上面的顺序删图——§2.6 只测同编码多图且全 unpinned；§2.7 补了 K=8 raw/grid 的 pinned 反例，但 mixed 编码/其他 K/场景/分辨率仍待补测，但从裁剪顺序可推出锚点排序的硬要求。若只需最终状态，策略 A 的单图请求不受本节裁剪影响。
- **策略 B（过程/因果）**：`max_images` 会直接削掉过程证据。本补充用 grid 4 帧窗 × K=8：不限时最老实际采样帧龄 627.0 ms，`max_images=4` 时 377.0 ms，`max_images=2` 时只剩 251.8 ms——要保留更长的过程，不能一面只给 2 张预算一面指望它覆盖原来的约 0.63 s。预算紧时应少采但拉开窗口，或提高预算；pin 行为见 §2.7——会优先保留 pinned 旧图且可能超发，不是无损保留过程；并且过程图仍必须配最新 raw/glyph 锚点。
- **策略 C（低延迟/带宽）**：裁剪减少的是**最终请求体**与 Host 组装/序列化的量级（本次 P50：raw 8→2 图 `dispatch` 0.794→0.676 ms、`assembly_serialization` 0.321→0.142 ms；grid 1.413→0.947 ms、0.856→0.206 ms），不改编码成本。**本补充在 staging 前已经生成全部 K 张候选，预算裁剪发生在 Host 组装阶段，丢弃的图不回收 encode/JPEG/base64 成本**；因此 `max_images` 对本地延迟的帮助远小于对模型输入 token/带宽的帮助，它不能替代策略 C 的“只编码 1 张 raw/glyph”。

**本节边界**：单场景 `multi_region`、两种编码 raw/grid、q90、K≤8、默认 grid 参数、全 `pinned:false`、只测 `max_images`；`max_bytes`/`max_tokens`/pinned 已由 §2.7 在 K=8 raw/grid 补测；每次新 Host、没有长历史前缀或跨轮重复；Recorder 不联网且返回固定 completed，只验证请求体和 Host 状态，不测模型质量/OCR；计时是 5 次重复的共享开发机黑盒墙钟，不隔离负载、不拆分内部纯函数时间。原始 `raw_request_budget.json` 的 `meta` 保存了完整定义/边界文本，`conditions` 32 条、`runs` 160 条；以上数值都可由 `analyze_request.py` 重算。

### 2.7 预算边界补充：`max_bytes`、`max_tokens` 与 `pinned` 图片（K=8，raw/grid）

**为什么补这一节。** §2.6 只测 `max_images`，且全部 `pinned:false`、K=2/4/8；§5 当时把 `max_bytes`、`max_tokens`、pinned 列为未测。本节在**同一 `multi_region` 语料、同一 K=8 raw/grid 候选**上补测这三项及组合预算：仍是真实 Host + 离线 `HttpBackend` Recorder 读实际 `req.body`，不改 Host/默认，也不重跑或修改原 canonical raw。实现 [`bench_dynamic_media_budget.rs`](../../kernel/examples/bench_dynamic_media_budget.rs)，原始 [`raw_budget_modes.json`](../../kernel/benchmarks/dynamic-media/results/raw_budget_modes.json)（32 条件 × 5 = 160 条实测，另每条件 1 次预热；2026-12-30 10:45:25–10:45:34 +08:00，9 s），汇总 [`summary_budget_modes.csv`](../../kernel/benchmarks/dynamic-media/results/summary_budget_modes.csv)、逐次 [`summary_budget_modes_runs.csv`](../../kernel/benchmarks/dynamic-media/results/summary_budget_modes_runs.csv)、生成表 [`report_tables_budget_modes.md`](../../kernel/benchmarks/dynamic-media/results/report_tables_budget_modes.md)；分析 [`analyze_budget_modes.py`](../../kernel/benchmarks/dynamic-media/analyze_budget_modes.py)，一键复现 [`run_budget_modes.py`](../../kernel/benchmarks/dynamic-media/run_budget_modes.py)。

**候选成本与冻结的阈值。** 同一 K=8 候选（结束帧 8..15，旧→新；raw 用结束帧 1 帧、grid 用截至结束帧的 4 帧；JPEG q90；候选 0..7）：

| 编码 | 输出 w×h | 8 张候选 data URL bytes（0..7，旧→新） | 合计 | Host 视觉 token/图 |
|---|---:|---|---:|---:|
| raw | 1280×720 | 168,543 / 168,163 / 168,595 / 169,707 / 170,123 / 171,171 / 172,347 / 172,295 | 1,360,944 | 559 |
| grid | 1282×722 | 289,075 / 289,555 / 289,179 / 290,683 / 291,095 / 291,563 / 293,279 / 293,383 | 2,327,812 | 561 |

- **`max_bytes`** 阈值 = **最后 m 张候选的 data URL 长度精确和**（Host `apply_image_budget` 的 `image_bytes` 按 image URL string length 计，不是整个 `req.body` 的字节）。raw：m=4→685,936；m=2→344,642；m=1→172,295。grid：m=4→1,169,320；m=2→586,662；m=1→293,383。
- **`max_tokens`** 阈值 = **最后 m 张候选的 Host 视觉 token 估算和**（`ModelLimits::default()` 即 deepseek 预设，`image_tokens` 对 `ImageShape(w,h,Detail::High)`：raw 559/图、grid 561/图）。raw：m=4→2,236；m=2→1,118；m=1→559。grid：m=4→2,244；m=2→1,122；m=1→561。这是 **Host 的视觉 token 估算**，不是 provider 账单；它只计图像视觉 token，`RoundAssembled` 的 `round_input_tokens` 还含文本/工具（例如 raw 4 图时 3,688）。
- 阈值均在运行前从候选成本冻结、写入每条 condition；分析器核对所有非空阈值是否恰为候选后缀和（**56 项检查，bad 0**），32 个 condition 的候选成本与 raw meta 一致；**160/160 次实测的 `expected_matches` 为 true**（含 pinned 反例的预测）。每次运行仍重建新 Host；实际交付顺序/图数/degraded 以 `req.body` + `RoundAssembled` 为准，预测只作对照。

**A/B. `max_bytes` 与 `max_tokens`：均精确裁到最后 m 张**

| 阈值字段 | 编码 | m | 阈值 | 实际交付候选 | 图数 | 丢图 | 实际 req.body B | round_input_tokens |
|---|---|---:|---:|---|---:|---:|---:|---:|
| max_bytes | raw | 4 | 685,936 | 4,5,6,7 | 4/8 | 4 | 691,373 | 3,688 |
| max_bytes | raw | 2 | 344,642 | 6,7 | 2/8 | 6 | 349,211 | 2,362 |
| max_bytes | raw | 1 | 172,295 | 7 | 1/8 | 7 | 176,430 | 1,699 |
| max_bytes | grid | 4 | 1,169,320 | 4,5,6,7 | 4/8 | 4 | 1,178,601 | 4,784 |
| max_bytes | grid | 2 | 586,662 | 6,7 | 2/8 | 6 | 593,153 | 2,910 |
| max_bytes | grid | 1 | 293,383 | 7 | 1/8 | 7 | 298,479 | 1,973 |
| max_tokens | raw | 4 | 2,236 | 4,5,6,7 | 4/8 | 4 | 691,373 | 3,688 |
| max_tokens | raw | 2 | 1,118 | 6,7 | 2/8 | 6 | 349,211 | 2,362 |
| max_tokens | raw | 1 | 559 | 7 | 1/8 | 7 | 176,430 | 1,699 |
| max_tokens | grid | 4 | 2,244 | 4,5,6,7 | 4/8 | 4 | 1,178,601 | 4,784 |
| max_tokens | grid | 2 | 1,122 | 6,7 | 2/8 | 6 | 593,153 | 2,910 |
| max_tokens | grid | 1 | 561 | 7 | 1/8 | 7 | 298,479 | 1,973 |

12/12 行都**恰留最后 m 张**（顺序不变，最老→最新）；每条都只有一条真实 degraded：`the capture budget dropped {4,6,7} oldest unpinned image(s)`，等于 requested−delivered。这些行的 `image_url_bytes` 恰等于阈值（如 raw m=4：685,936；grid m=1：293,383），但 body 更大（691,373 / 298,479）——**max_bytes 限制的是图像 URL 字节和，不是请求体字节**，不要拿它当整包上限。

**C. `pinned=true`：pinned 优先保留，且可超预算并改变“最新”证据**

K=8，Trigger `max_images=2`；除列出的 pinned 候选外全部未 pinned；pinned 只设在 `PreparedImage.pinned`：

| 编码 | case | pinned | 实际交付 | 图数 | 丢图 | req.body B | 最新图龄 P50 ms | 最老锚龄 P50 ms | 最老采样帧龄 P50 ms | degraded（简） |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| raw | unpinned_control | – | 6,7 | 2 | 6 | 349,211 | 1.08 | 63.58 | 63.58 | dropped 6 |
| raw | pin_oldest1 | 0 | 0,7 | 2 | 6 | 345,406 | 1.35 | 438.85 | 438.85 | dropped 6 |
| raw | pin_oldest2 | 0,1 | 0,1 | 2 | 6 | 341,274 | 376.29 | 438.79 | 438.79 | dropped 6 |
| raw | pin_newest1 | 7 | 6,7 | 2 | 6 | 349,211 | 1.44 | 63.94 | 63.94 | dropped 6 |
| raw | pin_oldest3_over | 0,1,2 | **0,1,2** | **3** | 5 | 510,303 | 313.78 | 438.78 | 438.78 | unmet + dropped 5 |
| grid | unpinned_control | – | 6,7 | 2 | 6 | 593,153 | 1.32 | 63.82 | 251.32 | dropped 6 |
| grid | pin_oldest1 | 0 | 0,7 | 2 | 6 | 588,945 | 1.30 | 438.80 | 626.30 | dropped 6 |
| grid | pin_oldest2 | 0,1 | 0,1 | 2 | 6 | 585,114 | 376.29 | 438.79 | 626.29 | dropped 6 |
| grid | pin_newest1 | 7 | 6,7 | 2 | 6 | 593,153 | 1.24 | 63.74 | 251.24 | dropped 6 |
| grid | pin_oldest3_over | 0,1,2 | **0,1,2** | **3** | 5 | 875,686 | 313.86 | 438.86 | 626.36 | unmet + dropped 5 |

10 个 pinned case 的 `pinned_outside_delivered` 全为空：**pinned 图从未被丢**；`trim_images` 只从最前/最老未 pinned 图删。结果：

- **最老 pinned（pin_oldest1，max_images=2）** 交付 **[0,7]**，而不是无 pin 的 [6,7]：候选 0 是最老的 pinned 图被保留，候选 6 被挤掉（body 345,406 B；最老锚龄 438.85 ms，最新 1.35 ms）。**pin_oldest2** 更交付 **[0,1]**（两张最老 pinned 图，最新帧 15/候选 7 被丢）：最新交付图龄 376.29 ms，最老锚龄 438.79 ms；grid 对应最老实际采样帧龄 626.29 ms。
- **pin_newest1** 与 unpinned control 完全相同（raw [6,7]/349,211 B，grid [6,7]/593,153 B）：最新图原本就是最后被删的，pin 最新不改变结果、不增加收益。
- **pinned 超额不是拒绝、也不是自动丢 pinned，而是超发 + 两条 degraded**：pin_oldest3_over 有 3 张 pinned、`max_images=2`；Host 最终 **仍发出 3 张 [0,1,2]**（image_count=3 > 2，多 1 张），只丢未 pinned 的 3..7 共 5 张，`dropped_count=5`，没有 abort/missing。`RoundAssembled.data.degraded` 两条依次为 `the capture budget of 2 images cannot be met: every remaining image is pinned`、`the capture budget dropped 5 oldest unpinned image(s)`。请求最新交付图龄 313.78 ms（grid 313.86 ms；最新三张被丢光），最老锚龄 438.78 ms；body 510,303 B（grid 875,686 B）。**max_images 是尽力裁剪，不是硬上限；超额时以 degraded 和实际 body 为准。**
- 其帧龄明细（每张交付图的 P50 与 max）在 [`report_tables_budget_modes.md`](../../kernel/benchmarks/dynamic-media/results/report_tables_budget_modes.md) B5 与 `summary_budget_modes.csv` 的 `image_age_ms_p50_list` / `image_age_ms_max_list`；逐次原始值在 `raw_budget_modes.json` 的 `runs[].image_ages_us`。

**D. 多预算同时设置：约束取交集，裁剪按 images→bytes→tokens；跨 Trigger/Host 取 min。** 以下全未 pinned，K=8：

| 编码 | case | Trigger img / bytes / tokens | Host bytes / tokens | 实际交付 | 图数 | 丢图 | req.body B | round_input_tokens |
|---|---|---|---|---:|---:|---:|---:|---:|
| raw | img4_bytes2_tokens4 | 4 / 344,642 / 2,236 | – | 6,7 | 2/8 | 6 | 349,211 | 2,362 |
| raw | img6_bytes4_tokens4 | 6 / 685,936 / 2,236 | – | 4,5,6,7 | 4/8 | 4 | 691,373 | 3,688 |
| raw | img1_bytes4_tokens4 | 1 / 685,936 / 2,236 | – | 7 | 1/8 | 7 | 176,430 | 1,699 |
| raw | trigger_img4_host_bytes2 | 4 / – / – | 344,642 / – | 6,7 | 2/8 | 6 | 349,211 | 2,362 |
| raw | trigger_img4_host_tokens2 | 4 / – / – | – / 1,118 | 6,7 | 2/8 | 6 | 349,211 | 2,362 |
| grid | img4_bytes2_tokens4 | 4 / 586,662 / 2,244 | – | 6,7 | 2/8 | 6 | 593,153 | 2,910 |
| grid | img6_bytes4_tokens4 | 6 / 1,169,320 / 2,244 | – | 4,5,6,7 | 4/8 | 4 | 1,178,601 | 4,784 |
| grid | img1_bytes4_tokens4 | 1 / 1,169,320 / 2,244 | – | 7 | 1/8 | 7 | 298,479 | 1,973 |
| grid | trigger_img4_host_bytes2 | 4 / – / – | 586,662 / – | 6,7 | 2/8 | 6 | 593,153 | 2,910 |
| grid | trigger_img4_host_tokens2 | 4 / – / – | – / 1,122 | 6,7 | 2/8 | 6 | 593,153 | 2,910 |

（Host 仅设 bytes/tokens 的 4 行，其 Host bytes/tokens 列分别给出阈值，其余以 “–” 表示未设。）逐行读法：`img4_bytes2_tokens4` 中 images=4 先留最后 4 张，bytes=last2 再裁到 **2 张 [6,7]**，tokens=last4 不更紧（**bytes 主导**）；`img6_bytes4_tokens4` 先 images=6 再被 bytes/tokens 的 last4 卡到 **4 张 [4..7]**（bytes 与 tokens 同界）；`img1_bytes4_tokens4` 由 images=1 主导，剩 **[7]**；Trigger img=4 + **Host** bytes=last2 或 Host tokens=last2 都得到 **[6,7]**，两级同时约束取较紧者的 **min**。全部 10 行各只有一条 `dropped 6/4/7 oldest unpinned image(s)` 降级、无 abort；实际交付与预测一致（160/160）。本 fixture 每图 token 数相等（559 或 561），所以 max_tokens 阈值在数值上等价于按张数裁；其他分辨率/混合编码未必如此，见边界。

**与 §2.6 canonical raw 的 1 B 差交叉检查。** 本补充在更新后的 HEAD（8bda240e）上重测：同样交付 raw [4..7] 的 `req.body`=691,373 B（§2.6 canonical 的 max_images=4 是 691,374），同样交付 raw [6,7] 为 349,211 B（canonical max_images=2 是 349,212）；grid [4..7] 是 1,178,601 vs canonical 1,178,602，grid [6,7] 是 593,153 vs canonical 593,154。**原 canonical raw 与 §2.6 数字未改**；两节各自以本节的 raw JSON 为准。这说明 1 B 差**并非只在旧 raw 的“raw 配置”里可见，也不能仅归因于 K 或交付集**；根因仍未定位，字节预算请留 1–2 B 余量，不要跨实验混用绝对 body 字节。

**本节边界。** 单场景 `multi_region`、raw/grid、K=8、JPEG q90、默认 grid 参数；pinned 只测 K=8 + Trigger `max_images=2` 的 5 种模式（10 个条件），未测 pinned 与 max_bytes/max_tokens 的组合、其他 K、mixed 编码、多场景、其他分辨率/帧率或历史前缀复用；combo 为全 unpinned。`max_tokens` 是 Host 视觉 token 估算（非账单，且只覆盖图像）；`max_bytes` 只按图像 URL 长度，不是整包字节上限。测试在 5 次重复（每次新 Host）上给出，未隔离共享机负载；本补充不测 OCR/VLM 质量、时延或编码成本（裁剪发生在编码之后，丢图不回收 encode/JPEG）。所有结果来自真实 Host + 离线 Recorder，不改生产默认/Host 代码；可由 `analyze_budget_modes.py` 仅从 `raw_budget_modes.json` 复算。

## 3. 推荐默认策略（2–3 套，含适用边界）

以下都是**建议**，没有改任何生产默认、配置或协议；`capture.budget.max_images`、`Encoding` 默认、`EncodeParams` 默认保持原样（`max_images` 的实测边界见 §2.6；`max_bytes`/`max_tokens`/pinned/组合见 §2.7）。

**证据等级：** 策略 A/C 的新鲜度、字节、耗时与 OCR 文字可见性有本次数据支持；**策略 B 的“过程 / 因果分析”收益是从编码设计推出的待验证假设**——本次只测 OCR 文字可见性/字节/耗时，没有测箭头、切带、变化框、轨迹的语义理解或任务成功率，也未验证 B 的推荐默认。

### 策略 A：保真锚点（建议作为默认起步）

- **默认主图 = `glyph` 当宿主有可靠交互事件，否则 `raw`。** 两者只读最新帧（N=1 的输入就够；本基准也测了 N=2..16，结果相同），都保留 1:1 坐标与可点击 `base`。本次 N=8：raw 130.5 KiB / encode P50 0.67 ms / total P50 8.06 ms / OCR 1.000；glyph 131.0 KiB / 0.72 ms / 7.98 ms / 1.000。glyph 用真实事件才能画出指针轨迹、点击环、文本角标；没有事件时与 raw 等效，不要凭空造事件。
- **若需要“刚刚在动”再追加 1 张动态图，绝不替换主图。** 小范围、需要方向：`flow` + N=2（只用最后两帧、窗口 62.5 ms、11.6 ms P50、132.3 KiB、OCR 0.972/宽松 1.0）；连续进度/等待/滚动且预算允许：`slit` + N ≤ 8（20.6 ms P50、134.4 KiB、OCR 1.000）；预算很紧时 N=4（14.2 ms）仍保真。
- **边界**：最终状态必须能在最新帧看到（raw/glyph 1.000 的前提）。glyph 依赖事件源的坐标/时间质量；raw/glyph 不回答“之前发生了什么”。slit 的时带只能反映一条线（默认 active_center），且默认 `band_px=64` 对 937.5 ms@16 Hz 只填前 16 列，其余是洋红空列（建议宿主把 band_px 设为采样帧数；本次未调参、未评带语义）。若任务要“因果/轨迹”而非仅最新状态，转策略 B 并仍保留锚点。
- **多图预算的硬边界（§2.6 实测）**：Trigger/Host 的 `capture.budget.max_images` 小于候选张数时，Host 在组装阶段从最老未 pinned 图开始丢并记 `degraded`。K=8 同编码序列、`max_images=2` 只保留最后 2 张：raw 请求体 1,368,117→349,212 B、最老锚龄 438.90→63.62 ms；grid 2,342,664→593,154 B、端点锚 64.26 ms，但窗口最老实际采样帧 251.76 ms。若一次请求有多张图，raw/glyph 锚点要放**最新/最后**；§2.7 显示 pin 最老图会挤掉更新图并可能让请求超发，不应把锚点放最老或依赖 pin 绕过预算。

### 策略 B：过程 / 因果分析（多重证据；待验证假设）

- **短窗口优先，4–8 帧就够，多数任务不要 16 帧。** 多时刻总览：`grid` N=4（11.54 ms P50、214.5 KiB、0.901；N 增大不提高 OCR，耗时也基本不变（pooled P50 N=4 11.541→N=16 11.480 ms，差 0.061 ms 在噪声内，不是有意义的改善），却让最老帧从 199→949 ms）；只把它当四格概览，最终状态用 raw/glyph 核实（grid 四格 OCR 限制见 1.3）。多区域因果/变化定位：`boxes` overlay N=4（13.11 ms、0.958；N=8 18.47 ms/0.877，N=16 28.58 ms/0.887）——**要精确文字别靠它**，给了 raw 还不行就不要用 boxes 作文字证据。短时拖动/回弹/滑入：`trail` N=4（13.89 ms、0.861；只用最后 3 帧，N 增大只增加最老帧，不提高准确率），避免在进度/滚动等残影处读字。
- **`rank` 只做辅助运动/热区信号；`rgb` 不作为状态读出。** 如果非用 rgb 不可：用短窗 N=4（0.758）而不是 N=16（0.542），并且永远配 raw；本数据没有显示 rgb 的严格召回能超过同窗的 raw。rank 的 0.057 召回意味着它不能独立承担“告诉模型现在是什么状态”的职责。
- **边界**：B 的所有图都可能引入旧状态、残影、框或标签；boundary 是必须配一张 raw/glyph 最新帧作为“当前状态”证据，并在 prompt 里区分“当前帧”与“历史/动态图”。若请求预算只允许 1 张图，不要用 B；走策略 A 的 raw/glyph。16 帧只用于允许约 1 s 旧证据的长过程（slit 32.6 ms / boxes 28.6 ms / rank 36.1 ms 的 P50，最老帧约 0.95–0.97 s）。
- **多图预算会削掉过程覆盖（§2.6）**：grid 4 帧窗 × K=8 的最老实际采样帧龄，不限时 627.0 ms（max_images=8 为 627.3 ms）、max_images=4 时 377.0 ms、max_images=2 时只剩 251.8 ms。要保留超过约 0.25/0.38 s 的过程证据，`max_images` 不能是 2/4；预算紧时少采并拉开窗；§2.7 显示 pin 旧图会让最新交付图龄升到 376 ms、pin 超额还会超发，不能把 pin 当作免费扩容。仍配最新 raw/glyph 锚点。
- **注意最小帧数**：N=2 不能调用 rgb/trail/grid（fail-closed），不要把 N=2 的请求路由到它们；需要在 2 帧内完成动态观测时，只能用 flow/rank/slit/boxes/raw/glyph。

### 策略 C：低延迟 / 带宽优先（只保真最新状态时）

- **只用 raw（或有事件时 glyph），不加 rgb/rank/slit/boxes/grid。** 总 P50 约 **8.0 ms**（1280×720、q90、含 base64+JSON 部件），其中 encode 仅 ~0.7 ms；不要把“<1 ms 的编码”当“<1 ms 的请求就绪”——本机 q90 JPEG 约 7 ms 是固定大头。字节约 130–134 KiB/图（N=8 均值），raw 的字节与 N 无关。
- **不要用“更小字节”的 rank 或“更少帧”的 grid/boxes 去换带宽**：rank 76.8 KiB 但 OCR 几乎为 0；grid 212.5 KiB 反而最大；boxes 157.1 KiB 且 N=8 0.877。若带宽/延迟预算确实必须低于 raw+JPEG，本次**未测** JPEG 质量/分辨率/预编码缓存/服务器端复用等方案，不能据本数据推荐下调 q90——只能把“先测量 q90 固定成本”作为下一步。
- **裁剪不回收编码成本（§2.6）**：`max_images` 的确定收益是最终请求体更小；本次 5 次 P50 点估计也同向（raw K=8→2 图：dispatch 0.794→0.676 ms、assembly+serial. 0.321→0.142 ms；grid 1.413→0.947 ms、0.856→0.206 ms），但共享机、顺序未随机化，且同交付像素的 max_images=8 与不限也有差异（见 §2.6），只作量级、不是因果常数。本补充在 staging 前已编码全部 K 张，丢掉的图不省 encode/JPEG/base64。本地延迟仍由编码/JPEG 主导，`max_images` 主要省模型输入 token/带宽。
- **边界**：只有“最新帧就够回答”的任务适用。需要区分静止/移动或定位变化时，至少加策略 A 的 flow/slit 之一，否则模型看不到动态。窗口 ≤4 帧（最老 196–211 ms）比 8 帧（最老 446–466 ms）更适合动作类/有时效性的默认。

## 4. 分编码一句话结论

| 编码 | 本次最大优势 | 本次最大代价 / 反例 | 推荐定位 |
|---|---|---|---|
| raw | 1.000 召回；encode 0.67 ms；130.5 KiB | 无时间信息；每帧 JPEG 使总耗时 ~8 ms | 默认保真锚点 |
| glyph | 1.000；0.72 ms；有事件时带轨迹/点击/角标 | 依赖事件质量；无事件等同 raw | 有交互事件时的默认保真图 |
| flow | 0.972/1.0 召回；N=2 只需 62.5 ms 窗 | noise 场景 P50 19.1 ms（pointer 9.7）；只有方向箭头、不表示完成了什么 | 小范围运动的短窗补充 |
| rgb | 快（11.5 ms）、OCR 在 pointer/scroll 可用 | 均值 0.685；progress 0.25、multi 0.20；N 越大越差 | 不推荐读最终状态；仅实验 |
| rank | 字节最少（76.8 KiB 均值） | OCR 0.057；17/24 条件为 0；耗时随 N 最大（P50 36.1 ms@16） | 只做运动/变化辅助信号 |
| slit | 1.000 全 N；只多 ~4 KiB | 耗时随 N 线性（11.2→32.6 ms）；带状语义未测，默认有洋红空列 | 长过程/滚动时序补充，N≤8 优先 |
| boxes | 多区域定位和“哪里变了”直观；N=4 0.958 | 耗时随 N 增长；N=8 文字 0.877（text_change 0.714/progress 0.75） | 因果/变化定位；文字靠 raw |
| trail | 短时残影方向；text/pointer/multi/noise 1.0 | 均值 0.861；progress 0.50、scroll 0.667 被旧影干扰 | 短时拖动/过渡，N=4 |
| grid | 4 时刻总览；0.901 还可用 | 212.5 KiB 最大；小字读错；四格 OCR 不能证明最终格 | 概览，用 raw 核实最终态 |

## 5. 局限、反例与未测

- **合成数据、单一环境**：6 个 1280×720 合成界面、英文 UI、唯一主题/字体/尺度（1440/1080p/缩放/深色模式/中文文本/复杂图标未测）；不是实拍或真实用户会话，不能直接外推到任意 UI。
- **不是 VLM**：没有调用任何模型、没有 token 级费用或任务成功率；EasyOCR 对 `ch_sim+en` 的识别只是可见文字能否读出的代理。OCR 对箭头、切片带、变化框的语义理解没有测量；对 `rank` 的“无字可读”及 `rgb/trail` 的旧状态误读是确定证据，但不代表 VLM 不能利用这些图形。
- **OCR 口径**：**strict 是唯一主指标**（归一化后的子串命中）；strict 对单字 OCR 误读是严格/保守的，但 fuzzy 不是。0.85 宽松值只是近似可见性：198 例中 31 次 strict→fuzzy 救回有 **16 次**改变或丢失数字序列（64→66、87→82、12→2、12→10、7→丢等）；**不能把 fuzzy 当作数值正确或“部分可读”的证据，它也不保守**。阅读顺序是启发式（y 中心聚类）；`grid` 四格整图命中不证明最终格，`rgb/trail` 的命中也可能来自旧/残影字。OCR 只是可见文字探针，不是“模型相信了这个状态”的度量。
- **计时/边界**：主基准只到单张 on-wire JSON 部件；§2.6 的请求级补充才走真实 Host 组装、预算裁剪、annotations/prompt 文本和完整请求体序列化，但两者都不含 HTTP/TLS、模型首 token、排队或模型时间。请求级补充是 5 次重复的黑盒墙钟（含 Host 调度和 worker 交接），只对 1 个场景、raw/grid；§2.6 未 pinned，§2.7 只补 K=8 的 `max_bytes`/`max_tokens`/pinned/组合，mixed、其他 K、其他场景/分辨率仍未测；时间只作量级。JPEG 只测 q90 4:2:0、1280×720；没有降质/缓存/多线程/批处理/GPU 编码。CPU 未隔离，未做多轮稳定运行、10,000 观测或内存/CPU 利用率剖析；P95/max 只基于 5 次重复。**不要拿本表与不同机器/不同负载的绝对值直接比较**。
- **采样/参数**：只测了 16 Hz、最后 N 帧、N∈{2,4,8,16}、`EncodeParams::default()`。没有测其他帧率、非均匀采样、动态区域 ROI、`slit` 的 band_px/sample_rate_hz 调参、`boxes` ribbon 版式、`slit` XT 方向、`flow` 参数、`grid` cell_scale/label_scale、`rank` custom weights、`trail` 参数；预算交互见 §2.6（`max_images` 2/4/8、K=2/4/8、raw/grid、全 unpinned）与 §2.7（仅 K=8、单场景 `multi_region`、raw/grid：`max_bytes`/`max_tokens`/pinned/组合）；未测 mixed 编码、其他 K/场景/分辨率、历史前缀复用等。任何这些都可能改变字节/时延/OCR，结论只在默认参数下成立。
- **反例保留**：`flow` 的 scroll 单字错（0.833 严格）；`rgb` 在 more frames（N=16）更差（0.542）并在 progress/multi 读旧值；`boxes` 在 text_change/progress 压字（0.714/0.750）；`trail` progress 0.500；`grid` 小字与四格限制；`rank` 17/24 全零；`slit`/`boxes`/`rank` 成本随 N 增大；`flow` 在 noise 变慢近 2 倍。**策略推荐已把这些反例作为边界，而不是只看均值。**

## 6. 复现与产物

在仓库根目录：

```sh
python kernel/benchmarks/dynamic-media/run_dynamic_media.py --device cuda
```

依次运行 synth_ui.py → cargo run --release --offline --locked --all-features --example bench_dynamic_media -j 4 → ocr_eval.py → analyze.py → environment.json。**§2.6 的请求级补充单独一条命令**：

```sh
python kernel/benchmarks/dynamic-media/run_request_budget.py
```

它复用同一 corpus，真实 Host + 离线 Recorder，无需 OCR/网络/API key（或 `--skip-synth --skip-build` 只重算分析/环境）；约 40 s，写 `results/raw_request_budget.json` → `analyze_request.py` → `summary_request_budget*.csv` / `report_tables_request.md`，并更新 `environment.json`。等价的手工分步命令、各文件字段与数据字典见 [`kernel/benchmarks/dynamic-media/README.md`](../../kernel/benchmarks/dynamic-media/README.md)。在当前机器实测：主 benchmark 20 s（990 次运行）、OCR 约 103 s（198 例）、请求级补充 40 s（160 条实测）。不需要 API key、网络或付费调用；`--device cpu` 必须显式给出，默认 cuda 缺 CUDA 即退出。

**§2.7 的预算边界补充单独一条命令**：

```sh
python kernel/benchmarks/dynamic-media/run_budget_modes.py
```

它复用同一 corpus、真实 Host + 离线 Recorder，无 OCR/网络/API key（`--skip-synth --skip-build` 可复用已编译产物）；约 9 s，写 `results/raw_budget_modes.json` → `analyze_budget_modes.py` → `summary_budget_modes*.csv` / `report_tables_budget_modes.md`（不覆盖 canonical raw）。

本次仅新增文件（不改生产默认/共享接口/已有文档）：

- [`kernel/examples/bench_dynamic_media.rs`](../../kernel/examples/bench_dynamic_media.rs)：单图编码主基准；只调用公开 `media::encode::encode`、`media::codec::encode_jpeg/decode_jpeg`、`adapter::base64_encode`；`annotation_text` 仅用于字节记账（注释标明是 host 格式复刻）。
- [`kernel/examples/bench_dynamic_media_request.rs`](../../kernel/examples/bench_dynamic_media_request.rs)：请求级补充（§2.6）；同样只调用公开 Host/transport/media API，不修改 Host 或默认；用离线 `HttpBackend` Recorder 读真实 `req.body`。
- [`kernel/examples/bench_dynamic_media_budget.rs`](../../kernel/examples/bench_dynamic_media_budget.rs)：预算边界补充（§2.7：max_bytes/max_tokens/pinned/组合）；同一 Host/Recorder 路径，含 pinned 反例与同时预算；不改生产默认。
- [`kernel/benchmarks/dynamic-media/synth_ui.py`](../../kernel/benchmarks/dynamic-media/synth_ui.py)、[`ocr_eval.py`](../../kernel/benchmarks/dynamic-media/ocr_eval.py)、[`analyze.py`](../../kernel/benchmarks/dynamic-media/analyze.py)、[`analyze_request.py`](../../kernel/benchmarks/dynamic-media/analyze_request.py)、[`analyze_budget_modes.py`](../../kernel/benchmarks/dynamic-media/analyze_budget_modes.py)、[`run_dynamic_media.py`](../../kernel/benchmarks/dynamic-media/run_dynamic_media.py)、[`run_request_budget.py`](../../kernel/benchmarks/dynamic-media/run_request_budget.py)、[`run_budget_modes.py`](../../kernel/benchmarks/dynamic-media/run_budget_modes.py)、[`README.md`](../../kernel/benchmarks/dynamic-media/README.md)。
- [`kernel/benchmarks/dynamic-media/results/`](../../kernel/benchmarks/dynamic-media/results)：`raw_measurements.json`、`raw_ocr.json`、`summary_conditions.csv`、`summary_pooled.csv`、`summary_tokens_n8.csv`、`report_tables.md`、`environment.json`；请求级补充 `raw_request_budget.json`、`summary_request_budget.csv`、`summary_request_budget_runs.csv`、`report_tables_request.md`；预算边界补充 `raw_budget_modes.json`、`summary_budget_modes.csv`、`summary_budget_modes_runs.csv`、`report_tables_budget_modes.md`。
- [`docs/figures/dynamic-media/`](../figures/dynamic-media)：6 张 PNG 图（载荷、耗时、阶段耗时、召回热图、召回曲线、progress 九编码对照）。

验证口径：`raw_measurements.json` 的 198 个 ok 条件只在第 1 次实测 repeat 1 各做一次 JPEG 解码 + JSON 往返自检（198 次通过）；warmup 与 repeat 2–5（另 792 条实测）未做自检。216 条件 = 198 ok×5 + 18 rejected；`raw_ocr.json` 198 例零错误。请求级补充 §2.6 32 条件 × 5 = 160 条实测（每次新 Host）；60 条裁剪的实测都有与 `requested−delivered` 数值一致的 `degraded` 文本、100 条未裁剪 `degraded=[]`、`missing_feeds=[]`、无 aborted，且交付 URL 全部精确匹配并按最后 delivered 张顺序。预算边界补充 §2.7 32 条件 × 5 = 160 条实测（每次新 Host）：160/160 `expected_matches` 为 true；56 项阈值后缀和校验 bad 0；独立纯模拟按 Host 的 `apply_image_budget`/`trim_images` 规则从候选成本/预算/pinned 重算 160/160 次的交付顺序、dropped 与 degraded 全匹配；仅 pinned 超额的两条件（raw、grid `pin_oldest3_over`）实际超出 `max_images=2`（发出 3 张、成对 degraded），其余全部在有效预算内。复算时：请求级 `analyze_request.py` 的 2 个 CSV + `report_tables_request.md`、预算边界 `analyze_budget_modes.py` 的 2 个 CSV + `report_tables_budget_modes.md`、主 `analyze.py` 的 3 个 CSV + `report_tables.md` 只依赖提交的 raw JSON；主 6 张图中 5 张只依赖 raw JSON，第 6 张 `contact-sheet-progress-n8.png` 还需同次 `bench_dynamic_media --emit` 的 PPM 目录（运行时产物，未提交）。不需要 OCR 或 Host 再推理。基线 `main 3ec81e0d`（#286 已合并 main 到 8bda240e），工作分支 `dsh/dynamic-encoding-bench`；未 push、未建 PR。
