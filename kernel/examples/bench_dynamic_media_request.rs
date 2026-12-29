//! Request-level follow-up to bench_dynamic_media: real multi-image requests through Host
//! assembly with capture.budget.max_images, measured at the HTTP backend.
//!
//! For the chosen synthetic scene (default multi_region) and encodings raw + grid, this builds
//! K in {2,4,8} real encoded images from the last K sampling windows ending at consecutive
//! frames 16-K..15.  raw candidates use their one endpoint frame; grid candidates use the four
//! frames ending at that endpoint (the default EncodeParams).  All candidates are JPEG q90 data
//! URLs with their annotations, oldest first, and are staged as one prepared block of feed 0.
//!
//! Every run creates a fresh Host (Probe clock, offline HTTP Recorder backend, no network),
//! registers one Functions model Trigger whose capture feed is latest_feed(0), sets
//! TriggerConfig.capture.budget.max_images (matrix 1), and delivers one external event.  The
//! Host assembles the next request, applies apply_image_budget (min of trigger and host
//! limits), drops the oldest unpinned image parts first, serialises the whole request body,
//! and the Recorder sees the exact req.body bytes.  We parse that body for input_image parts,
//! match each delivered URL to its candidate window/frame, and read the RoundAssembled
//! event's degraded reasons + budget/token fields from the real Host bus.
//!
//! Matrix:
//!   primary: encoding in {raw, grid} x K in {2,4,8} x Trigger max_images in {unlimited,2,4,8}
//!   host confirmation (K=8): HostConfig.budget.max_images in {2,8}; both levels set at
//!     (trigger=8,host=2) and (trigger=2,host=8) to show effective = min(non-null values)
//! Each configuration: 1 warmup host run (discarded) + 5 measured repetitions, each a fresh Host.
//! Times are read from the Host Probe microsecond clock (same clock Host uses):
//!   deliver_start_us  = now before h.deliver(event)
//!   deliver_return_us = now immediately after h.deliver returned
//!   body_seen_us      = probe now inside HttpBackend::open, before parsing the body
//!   dispatch_us       = body_seen_us - deliver_start_us
//!   assembly_serialization_us = body_seen_us - deliver_return_us
//!     (black-box: host step(s) incl. scheduling + assembly + image budgeting + request/body
//!      serialisation + worker handoff; NOT a separate internal function timing)
//!   settle_us         = settled_us - deliver_start_us
//! Frame age: each candidate picture has captured_us = stage_now - (last_frame - endpoint)*cadence.
//! At body_seen_us, image age = body_seen_us - captured_us.  oldest_underlying_frame_age_us
//! also counts the earlier frames inside a grid window: body_seen_us - capture(window_start).
//!
//! Usage:
//!   cargo run --offline --locked --release --manifest-path kernel/Cargo.toml --all-features \
//!     --example bench_dynamic_media_request -- --manifest <corpus>/manifest.json \
//!     --out <raw_request_budget.json> [--scene multi_region] [--repeats 5] [--warmups 1] \
//!     [--quality 90] [--requested 2,4,8] [--encodings raw,grid]

use hyperreactor_kernel::{
    Rights, Ring,
    adapter::base64_encode,
    contract::config::Protocol,
    host::{
        Clock, Host, HostDeps,
        assembly::{PreparedBlock, PreparedImage, PreparedSample, capture_feed_key},
        config::HostConfig,
        testing::perf::{self, Probe, TimedDevice},
    },
    media::{
        codec::encode_jpeg,
        encode::{EncodeParams, EncodeRequest, Encoding, encode},
        frame::Annotation,
    },
    obs::EventKind,
    transport::{
        HttpBackend, HttpFailure, HttpRequest, HttpTransport, ModelTransport, ProviderConfig,
    },
    triggers::Event,
};
use serde_json::{Map, Value, json};
use std::{
    fs,
    io::{Cursor, Read},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Timer(Arc<Probe>);
impl Clock for Timer {
    fn now_us(&self) -> u64 {
        self.0.now_us()
    }
}

#[derive(Default)]
struct Seen {
    open_us: AtomicU64,
    body_bytes: AtomicU64,
    content_parts: AtomicU64,
    image_urls: Mutex<Vec<String>>,
}

struct Recorder {
    probe: Arc<Probe>,
    seen: Arc<Seen>,
}

impl HttpBackend for Recorder {
    fn open(&self, req: &HttpRequest) -> Result<Box<dyn Read + 'static>, HttpFailure> {
        let now = self.probe.now_us();
        self.seen.open_us.store(now, Ordering::SeqCst);
        let body = req.body.as_str();
        self.seen
            .body_bytes
            .store(body.len() as u64, Ordering::SeqCst);
        let parsed: Value = serde_json::from_str(body)
            .map_err(|error| HttpFailure::other(format!("request body is not JSON: {error}")))?;
        let mut urls = Vec::new();
        let mut parts = 0u64;
        if let Some(input) = parsed["input"].as_array() {
            for item in input {
                if let Some(content) = item["content"].as_array() {
                    for part in content {
                        parts += 1;
                        if part["type"].as_str() == Some("input_image") {
                            let url = part["image_url"].as_str().ok_or_else(|| {
                                HttpFailure::other("input_image part has no image_url")
                            })?;
                            urls.push(url.to_owned());
                        }
                    }
                }
            }
        }
        self.seen.content_parts.store(parts, Ordering::SeqCst);
        *self
            .seen
            .image_urls
            .lock()
            .map_err(|_| HttpFailure::other("image URL lock poisoned"))? = urls;
        let done = b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n";
        Ok(Box::new(Cursor::new(&done[..])))
    }

    fn interrupt(&self) {}
}

struct Candidate {
    endpoint_frame: usize,
    window_start_frame: usize,
    captured_offset_us: u64,
    width: u32,
    height: u32,
    url: String,
    annotations: Vec<Annotation>,
}

#[derive(Clone)]
struct BudgetSpec {
    source: &'static str,
    trigger: Option<u32>,
    host: Option<u32>,
    label: String,
}

impl BudgetSpec {
    fn effective(&self) -> Option<u32> {
        match (self.trigger, self.host) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }
    fn json(&self) -> Value {
        json!({"budget_source": self.source, "trigger_max_images": self.trigger, "host_max_images": self.host,
               "effective_max_images": self.effective()})
    }
    fn label(&self) -> String {
        self.label.clone()
    }
}

struct Options {
    manifest: PathBuf,
    out: PathBuf,
    scene: String,
    repeats: usize,
    warmups: usize,
    quality: u8,
    requested: Vec<usize>,
    encodings: Vec<String>,
}

fn usage() -> String {
    [
        "usage: bench_dynamic_media_request --manifest <corpus/manifest.json> --out <raw_request_budget.json>",
        "       [--scene multi_region] [--repeats 5] [--warmups 1] [--quality 90]",
        "       [--requested 2,4,8] [--encodings raw,grid]",
    ]
    .join("\n")
}

fn parse_options(args: &[String]) -> Result<Options, String> {
    let mut manifest = None;
    let mut out = None;
    let mut scene = "multi_region".to_owned();
    let mut repeats = 5usize;
    let mut warmups = 1usize;
    let mut quality = 90u8;
    let mut requested = vec![2usize, 4, 8];
    let mut encodings = vec!["raw".to_owned(), "grid".to_owned()];
    let mut index = 0usize;
    let value = |args: &[String], i: &mut usize, flag: &str| -> Result<String, String> {
        *i += 1;
        args.get(*i)
            .cloned()
            .ok_or_else(|| format!("{flag} needs a value"))
    };
    while index < args.len() {
        let flag = args[index].as_str();
        match flag {
            "--manifest" => manifest = Some(PathBuf::from(value(args, &mut index, flag)?)),
            "--out" => out = Some(PathBuf::from(value(args, &mut index, flag)?)),
            "--scene" => scene = value(args, &mut index, flag)?,
            "--repeats" => {
                repeats = value(args, &mut index, flag)?
                    .parse()
                    .map_err(|_| "--repeats must be an integer".to_owned())?
            }
            "--warmups" => {
                warmups = value(args, &mut index, flag)?
                    .parse()
                    .map_err(|_| "--warmups must be an integer".to_owned())?
            }
            "--quality" => {
                quality = value(args, &mut index, flag)?
                    .parse()
                    .map_err(|_| "--quality must be an integer".to_owned())?
            }
            "--requested" => {
                requested = value(args, &mut index, flag)?
                    .split(',')
                    .map(|p| {
                        p.trim()
                            .parse::<usize>()
                            .map_err(|_| format!("bad --requested {p:?}"))
                    })
                    .collect::<Result<Vec<_>, _>>()?
            }
            "--encodings" => {
                encodings = value(args, &mut index, flag)?
                    .split(',')
                    .map(str::to_owned)
                    .collect()
            }
            "--help" | "-h" => return Err(usage()),
            other => return Err(format!("unknown argument {other:?}\n{}", usage())),
        }
        index += 1;
    }
    if repeats < 1 || warmups > 20 {
        return Err("bad --repeats/--warmups".to_owned());
    }
    if !(1..=100).contains(&quality) {
        return Err("--quality must be in 1..=100".to_owned());
    }
    if requested.iter().any(|k| !(2..=12).contains(k)) {
        return Err(
            "--requested values must be in 2..=12 (grid needs four frames plus later endpoints)"
                .to_owned(),
        );
    }
    for name in &encodings {
        match name.as_str() {
            "raw" | "grid" => {}
            other => {
                return Err(format!(
                    "unsupported encoding {other:?}: this request benchmark supports raw and grid"
                ));
            }
        }
    }
    Ok(Options {
        manifest: manifest.ok_or_else(|| format!("--manifest is required\n{}", usage()))?,
        out: out.ok_or_else(|| format!("--out is required\n{}", usage()))?,
        scene,
        repeats,
        warmups,
        quality,
        requested,
        encodings,
    })
}

fn settle(h: &mut Host, p: &Arc<Probe>, done: impl Fn(&Host) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let stop = h.stop_handle();
    loop {
        let seen = stop.generation();
        h.step(p.now_us());
        if done(h) {
            return;
        }
        assert!(Instant::now() < deadline, "round did not settle");
        stop.wait(Some(Duration::from_millis(1)), seen);
    }
}

fn build_candidates(
    frames: &[Vec<u8>],
    width: u32,
    height: u32,
    captured: &[u64],
    encoding: Encoding,
    requested: usize,
    quality: u8,
) -> Result<Vec<Candidate>, String> {
    let total = frames.len();
    if requested > total {
        return Err(format!(
            "requested {requested} images but only {total} frames"
        ));
    }
    let last = total - 1;
    let cadence = if captured.len() > 1 {
        captured[1] - captured[0]
    } else {
        0
    };
    let mut candidates = Vec::with_capacity(requested);
    for k in 0..requested {
        let end = total - requested + k; // oldest window first: 16-K .. 15
        let window_frames = match encoding {
            Encoding::Raw => 1usize,
            Encoding::Grid => 4usize,
            other => return Err(format!("no window definition for {other}")),
        };
        if end + 1 < window_frames {
            return Err(format!(
                "endpoint frame {end} cannot supply {window_frames} frames"
            ));
        }
        let start = end + 1 - window_frames;
        let views: Vec<hyperreactor_kernel::media::frame::FrameView> = (start..=end)
            .map(|index| hyperreactor_kernel::media::frame::FrameView {
                width,
                height,
                pixels: &frames[index],
                captured_us: captured[index],
                sequence: index as u64 + 1,
            })
            .collect();
        let request = EncodeRequest {
            frames: &views,
            format: encoding,
            params: EncodeParams::default(),
            events: &[],
        };
        let image = encode(&request)
            .map_err(|error| format!("encode {encoding} ending at {end}: {error}"))?;
        let jpeg = encode_jpeg(&image.pixels, image.width, image.height, quality)
            .map_err(|error| format!("encode_jpeg: {error:?}"))?;
        let url = format!("data:image/jpeg;base64,{}", base64_encode(&jpeg));
        candidates.push(Candidate {
            endpoint_frame: end,
            window_start_frame: start,
            captured_offset_us: (last - end) as u64 * cadence,
            width: image.width,
            height: image.height,
            url,
            annotations: image.annotations.clone(),
        });
    }
    Ok(candidates)
}

fn run_once(
    probe: &Arc<Probe>,
    candidates: &[Candidate],
    requested: usize,
    spec: &BudgetSpec,
    encoding: Encoding,
    quality: u8,
) -> Result<Map<String, Value>, String> {
    let seen = Arc::new(Seen::default());
    let provider = ProviderConfig {
        name: "probe".to_owned(),
        endpoint: "record-only".to_owned(),
        ..ProviderConfig::deepseek_official()
    };
    let seen_for_backend = seen.clone();
    let probe_for_backend = probe.clone();
    let http = HttpTransport::with_backend(
        provider,
        "offline",
        Arc::new(move || {
            Box::new(Recorder {
                probe: probe_for_backend.clone(),
                seen: seen_for_backend.clone(),
            })
        }),
    );
    let mut host_cfg = HostConfig::default();
    host_cfg.concurrency.slots = 4;
    host_cfg.tools.enabled = false;
    host_cfg.budget.max_images = spec.host;
    let mut deps = HostDeps::new(Arc::new(TimedDevice::recording(probe.clone())));
    deps.clock = Arc::new(Timer(probe.clone()));
    let http: Arc<dyn ModelTransport + Send + Sync> = Arc::new(http);
    deps.model = Some(http);
    let mut host = Host::new(host_cfg, deps);
    settle(&mut host, probe, |h| h.scene().observed);

    let mut feed = perf::latest_feed(0);
    if let Some(latest) = feed.window.latest.as_mut() {
        latest.count = requested as u32;
    }
    let mut trigger = perf::model_trigger(
        None,
        "bench",
        Protocol::Functions,
        "bench-model",
        vec![feed],
        1,
        "look at the screen and report the current state",
    );
    trigger.inference.provider = Some("probe".into());
    trigger.capture.budget.max_images = spec.trigger;
    host.register(
        0,
        Ring::Reactor,
        Rights::ALL,
        Arc::new(trigger),
        probe.now_us(),
    )
    .map_err(|error| format!("register failed: {error:?}"))?;

    let stage_now = probe.now_us();
    let images: Vec<PreparedImage> = candidates
        .iter()
        .map(|candidate| PreparedImage {
            url: candidate.url.clone(),
            width: candidate.width,
            height: candidate.height,
            pinned: false,
            captured_us: stage_now.saturating_sub(candidate.captured_offset_us),
            annotations: candidate.annotations.clone(),
        })
        .collect();
    let block = PreparedBlock {
        feed: capture_feed_key(0),
        sample: PreparedSample::Images(images),
        prepared_us: stage_now,
        generation: 1,
    };
    let staged_handles = host.stage_for_live(block);
    let start = probe.now_us();
    let delivered = host.deliver(
        Event::ExternalChannel {
            channel: "bench".to_owned(),
        },
        start,
    );
    let after_deliver = probe.now_us();
    if delivered != 1 {
        return Err(format!(
            "image delivery refused (deliver returned {delivered})"
        ));
    }
    settle(&mut host, probe, |h| {
        h.rounds().is_empty() && h.llm_rounds().is_empty()
    });
    let end = probe.now_us();
    let open_us = seen.open_us.load(Ordering::SeqCst);
    let body_bytes = seen.body_bytes.load(Ordering::SeqCst) as usize;
    let content_parts = seen.content_parts.load(Ordering::SeqCst) as usize;
    let body_urls = seen
        .image_urls
        .lock()
        .map_err(|_| "image URL lock poisoned".to_owned())?
        .clone();
    let events = host.bus().snapshot(0);
    let assembled = events
        .iter()
        .find(|event| event.kind == EventKind::RoundAssembled)
        .ok_or_else(|| "no RoundAssembled event".to_owned())?;
    if events
        .iter()
        .any(|event| event.kind == EventKind::RoundAborted)
    {
        let aborted = events
            .iter()
            .find(|event| event.kind == EventKind::RoundAborted)
            .unwrap();
        return Err(format!("round aborted: {}", aborted.data));
    }
    let data = assembled.data.clone();
    let degraded: Vec<String> = data["degraded"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|v| v.as_str().unwrap_or("").to_owned())
                .collect()
        })
        .unwrap_or_default();
    let missing_feeds = data["missing_feeds"].clone();

    // Match the delivery to candidate windows, in the order they appear in the request body.
    let mut delivered_indices = Vec::new();
    let mut delivered_end_frames = Vec::new();
    let mut delivered_window_starts = Vec::new();
    let mut image_ages_us = Vec::new();
    let mut newest_age_us: Option<u64> = None;
    let mut oldest_image_age_us: Option<u64> = None;
    let mut oldest_underlying_age_us: Option<u64> = None;
    for url in &body_urls {
        let index = candidates
            .iter()
            .position(|candidate| candidate.url == *url)
            .ok_or_else(|| "request body carries an image URL that was not staged".to_owned())?;
        let candidate = &candidates[index];
        let captured_us = stage_now.saturating_sub(candidate.captured_offset_us);
        let age_us = open_us.saturating_sub(captured_us);
        // Cadence from candidate offsets (consecutive endpoints are one frame apart).
        let derived_cadence = if candidates.len() > 1 {
            candidates[0]
                .captured_offset_us
                .saturating_sub(candidates[1].captured_offset_us)
        } else {
            0
        };
        // A grid window also carries the frames before its endpoint; raw has window_start == endpoint.
        let window_extra_us =
            (candidate.endpoint_frame - candidate.window_start_frame) as u64 * derived_cadence;
        delivered_indices.push(index);
        delivered_end_frames.push(candidate.endpoint_frame);
        delivered_window_starts.push(candidate.window_start_frame);
        image_ages_us.push(age_us);
        newest_age_us = Some(newest_age_us.map_or(age_us, |current| current.min(age_us)));
        oldest_image_age_us =
            Some(oldest_image_age_us.map_or(age_us, |current| current.max(age_us)));
        let underlying_age = age_us + window_extra_us;
        oldest_underlying_age_us = Some(
            oldest_underlying_age_us.map_or(underlying_age, |current| current.max(underlying_age)),
        );
    }
    let image_count = body_urls.len();
    let image_url_bytes: usize = body_urls.iter().map(String::len).sum();
    let dropped_count = candidates.len().saturating_sub(image_count);

    host.shutdown();

    let mut row = Map::new();
    row.insert("body_bytes".to_owned(), json!(body_bytes));
    row.insert("image_count".to_owned(), json!(image_count));
    row.insert("image_url_bytes".to_owned(), json!(image_url_bytes));
    row.insert("content_parts".to_owned(), json!(content_parts));
    row.insert("degraded".to_owned(), json!(degraded));
    row.insert("dropped_count".to_owned(), json!(dropped_count));
    row.insert("delivered_candidates".to_owned(), json!(delivered_indices));
    row.insert(
        "delivered_end_frames".to_owned(),
        json!(delivered_end_frames),
    );
    row.insert(
        "delivered_window_start_frames".to_owned(),
        json!(delivered_window_starts),
    );
    row.insert("image_ages_us".to_owned(), json!(image_ages_us));
    row.insert("newest_age_us".to_owned(), json!(newest_age_us));
    row.insert("oldest_image_age_us".to_owned(), json!(oldest_image_age_us));
    row.insert(
        "oldest_underlying_frame_age_us".to_owned(),
        json!(oldest_underlying_age_us),
    );
    row.insert("stage_now_us".to_owned(), json!(stage_now));
    row.insert("deliver_start_us".to_owned(), json!(start));
    row.insert("deliver_return_us".to_owned(), json!(after_deliver));
    row.insert("body_seen_us".to_owned(), json!(open_us));
    row.insert("settled_us".to_owned(), json!(end));
    row.insert(
        "dispatch_us".to_owned(),
        json!(open_us.saturating_sub(start)),
    );
    row.insert(
        "assembly_serialization_us".to_owned(),
        json!(open_us.saturating_sub(after_deliver)),
    );
    row.insert("settle_us".to_owned(), json!(end.saturating_sub(start)));
    row.insert("staged_handles".to_owned(), json!(staged_handles));
    row.insert("round_assembled_at_us".to_owned(), json!(assembled.at_us));
    row.insert("round_blocks".to_owned(), data["blocks"].clone());
    row.insert(
        "round_input_tokens".to_owned(),
        data["input_tokens"].clone(),
    );
    row.insert(
        "round_total_tokens".to_owned(),
        data["total_tokens"].clone(),
    );
    row.insert("round_missing_feeds".to_owned(), missing_feeds);
    row.insert("round_media".to_owned(), data["media"].clone());
    let _ = encoding;
    let _ = quality;
    Ok(row)
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let options = parse_options(&args)?;
    let manifest_text = fs::read_to_string(&options.manifest)
        .map_err(|error| format!("reading manifest: {error}"))?;
    let manifest: Value = serde_json::from_str(&manifest_text)
        .map_err(|error| format!("parsing manifest: {error}"))?;
    let width = manifest["width"].as_u64().ok_or("manifest.width missing")? as u32;
    let height = manifest["height"]
        .as_u64()
        .ok_or("manifest.height missing")? as u32;
    let manifest_dir = options
        .manifest
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let scene_entry = manifest["scenes"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["name"].as_str() == Some(options.scene.as_str()))
        })
        .ok_or_else(|| format!("scene {:?} not in manifest", options.scene))?
        .clone();
    let relative_frames = scene_entry["frames"]
        .as_array()
        .ok_or("scene.frames missing")?;
    let captured: Vec<u64> = scene_entry["captured_us"]
        .as_array()
        .ok_or("captured_us missing")?
        .iter()
        .map(|v| v.as_u64().unwrap_or(0))
        .collect();
    if relative_frames.len() != captured.len() || captured.len() < 8 {
        return Err("manifest scene needs at least 8 frames and matching captured_us".to_owned());
    }
    let expected_len = width as usize * height as usize * 4;
    let mut frames = Vec::with_capacity(relative_frames.len());
    for path_value in relative_frames {
        let path = manifest_dir.join(path_value.as_str().ok_or("frame path not a string")?);
        let bytes =
            fs::read(&path).map_err(|error| format!("reading {}: {error}", path.display()))?;
        if bytes.len() != expected_len {
            return Err(format!(
                "{}: unexpected byte length {}",
                path.display(),
                bytes.len()
            ));
        }
        frames.push(bytes);
    }
    let cadence_us = captured[1].saturating_sub(captured[0]);
    let started_unix_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let probe = Probe::new(true);
    // Let the Probe clock pass the largest synthetic capture age (625 ms here) so every
    // captured_us = stage_now - offset stays a positive host monotonic instant.
    let oldest_offset_us = (captured.len() as u64 - 1) * cadence_us;
    while probe.now_us() < oldest_offset_us + 2_000_000 {
        std::thread::sleep(Duration::from_millis(5));
    }

    let mut conditions = Vec::new();
    let mut runs = Vec::new();
    let mut configs: Vec<(Encoding, usize, BudgetSpec)> = Vec::new();
    for name in &options.encodings {
        let encoding = match name.as_str() {
            "raw" => Encoding::Raw,
            "grid" => Encoding::Grid,
            _ => unreachable!(),
        };
        for &requested in &options.requested {
            let mut budgets = vec![BudgetSpec {
                source: "trigger",
                trigger: None,
                host: None,
                label: "trigger=unlimited".to_owned(),
            }];
            for limit in [2u32, 4, 8] {
                budgets.push(BudgetSpec {
                    source: "trigger",
                    trigger: Some(limit),
                    host: None,
                    label: format!("trigger={limit}"),
                });
            }
            for budget in budgets {
                configs.push((encoding, requested, budget));
            }
        }
    }
    // Host-level confirmation and min(trigger, host) cases, at K=8 only.
    for name in &options.encodings {
        let encoding = match name.as_str() {
            "raw" => Encoding::Raw,
            "grid" => Encoding::Grid,
            _ => unreachable!(),
        };
        let requested = 8usize;
        if !options.requested.contains(&requested) {
            continue;
        }
        for budget in [
            BudgetSpec {
                source: "host",
                trigger: None,
                host: Some(2),
                label: "host=2".to_owned(),
            },
            BudgetSpec {
                source: "host",
                trigger: None,
                host: Some(8),
                label: "host=8".to_owned(),
            },
            BudgetSpec {
                source: "both",
                trigger: Some(8),
                host: Some(2),
                label: "trigger=8,host=2".to_owned(),
            },
            BudgetSpec {
                source: "both",
                trigger: Some(2),
                host: Some(8),
                label: "trigger=2,host=8".to_owned(),
            },
        ] {
            configs.push((encoding, requested, budget));
        }
    }

    println!(
        "request-budget configs: {}; each {} warmup + {} measured fresh-Host runs",
        configs.len(),
        options.warmups,
        options.repeats
    );
    for (config_index, (encoding, requested, spec)) in configs.iter().enumerate() {
        let condition_id = format!(
            "request|{}|{}|k{}|{}",
            options.scene,
            encoding.name(),
            requested,
            spec.label()
        );
        let candidates = build_candidates(
            &frames,
            width,
            height,
            &captured,
            *encoding,
            *requested,
            options.quality,
        )?;
        let expected_delivered = spec
            .effective()
            .map_or(*requested, |limit| (*requested).min(limit as usize));
        let mut condition = Map::new();
        condition.insert("condition_id".to_owned(), json!(condition_id));
        condition.insert("scene".to_owned(), json!(options.scene));
        condition.insert("encoding".to_owned(), json!(encoding.name()));
        condition.insert("requested_images".to_owned(), json!(requested));
        condition.insert(
            "expected_delivered_images".to_owned(),
            json!(expected_delivered),
        );
        if let Value::Object(fields) = spec.json() {
            for (key, value) in fields {
                condition.insert(key, value);
            }
        }
        condition.insert("status".to_owned(), json!("ok"));
        condition.insert(
            "candidate_end_frames".to_owned(),
            json!(
                candidates
                    .iter()
                    .map(|c| c.endpoint_frame)
                    .collect::<Vec<_>>()
            ),
        );
        condition.insert(
            "candidate_window_start_frames".to_owned(),
            json!(
                candidates
                    .iter()
                    .map(|c| c.window_start_frame)
                    .collect::<Vec<_>>()
            ),
        );
        condition.insert(
            "image_width".to_owned(),
            json!(candidates.first().map(|c| c.width)),
        );
        condition.insert(
            "image_height".to_owned(),
            json!(candidates.first().map(|c| c.height)),
        );
        condition.insert("jpeg_quality".to_owned(), json!(options.quality));

        for _ in 0..options.warmups {
            let _ = run_once(
                &probe,
                &candidates,
                *requested,
                spec,
                *encoding,
                options.quality,
            )?;
        }
        for repeat in 0..options.repeats {
            let mut row = run_once(
                &probe,
                &candidates,
                *requested,
                spec,
                *encoding,
                options.quality,
            )?;
            let image_count = row["image_count"].as_u64().unwrap_or(999) as usize;
            if image_count != expected_delivered {
                return Err(format!(
                    "{condition_id} repeat {repeat}: delivered {image_count}, expected {expected_delivered}; row={:?}",
                    Value::Object(row)
                ));
            }
            let delivered = row["delivered_candidates"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let expected_indices: Vec<Value> = ((candidates.len() - expected_delivered)
                ..candidates.len())
                .map(|i| json!(i))
                .collect();
            if delivered != expected_indices {
                return Err(format!(
                    "{condition_id} repeat {repeat}: delivered candidate indices {delivered:?}, expected newest {expected_indices:?}"
                ));
            }
            let dropped = row["dropped_count"].as_u64().unwrap_or(999) as usize;
            if dropped != candidates.len() - expected_delivered {
                return Err(format!(
                    "{condition_id} repeat {repeat}: dropped_count {dropped} does not equal requested-delivered"
                ));
            }
            row.insert("condition_id".to_owned(), json!(condition_id));
            row.insert("repeat".to_owned(), json!(repeat + 1));
            runs.push(Value::Object(row));
        }
        conditions.push(Value::Object(condition));
        let last = runs.last().unwrap();
        println!(
            "[{}/{}] {condition_id}: images={} body_bytes={} dropped={} degraded={:?}",
            config_index + 1,
            configs.len(),
            last["image_count"],
            last["body_bytes"],
            last["dropped_count"],
            last["degraded"]
        );
    }

    let finished_unix_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let meta = json!({
        "benchmark": "dynamic-media-request-budget",
        "schema": 1,
        "started_unix_s": started_unix_s,
        "finished_unix_s": finished_unix_s,
        "target_os": std::env::consts::OS,
        "target_arch": std::env::consts::ARCH,
        "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
        "scene": options.scene,
        "scene_description": scene_entry["description"],
        "encodings": options.encodings,
        "requested_images": options.requested,
        "budgets_primary_trigger": ["unlimited", 2, 4, 8],
        "budgets_host_confirmation": ["host=2", "host=8", "trigger=8,host=2", "trigger=2,host=8"],
        "repeats": options.repeats,
        "warmups_per_config": options.warmups,
        "jpeg_quality": options.quality,
        "input_width": width,
        "input_height": height,
        "cadence_us": cadence_us,
        "input_frame_captured_us": captured,
        "candidate_definition": "Last K sampling windows ending at consecutive frames 16-K..15, oldest first. raw candidate = its endpoint frame only (1 frame). grid candidate = the 4 frames ending at the endpoint (Encoding::Grid min_frames=4, EncodeParams::default()). All candidates are JPEG q90 data URLs with encode() annotations, unpinned. staged in one PreparedSample::Images block of feed 0; feed.window.latest.count=K; one Functions model Trigger.",
        "host_path": "Fresh Host per run (Probe clock, TimedDevice::recording, offline HttpTransport::with_backend Recorder, no network). Host::deliver(ExternalChannel bench) -> Host::step/settle -> HttpBackend::open observes the exact serialized request req.body. RoundAssembled event is read from Host::bus().snapshot(0).",
        "budget_semantics": "HostConfig.budget.max_images and TriggerConfig.capture.budget.max_images; effective max = min(non-null). host/assembly.rs apply_image_budget -> trim_images removes the first unpinned SuffixPart::Image in suffix order, which in this fixture are the oldest staged candidates. Degraded reason text is the real RoundAssembled event degraded[] entry.",
        "timing_boundary": "Probe microsecond clock: deliver_start_us before Host::deliver; deliver_return_us right after it returns; body_seen_us inside HttpBackend::open before parsing; dispatch_us = body_seen_us - deliver_start_us; assembly_serialization_us = body_seen_us - deliver_return_us (black-box host step(s): scheduling + assembly + budgeting + request/body serialization + worker handoff); settle_us = settled_us - deliver_start_us. Excludes Host::new, Trigger registration, image build/encode/JPEG, warmups and OS process startup.",
        "age_boundary": "stage_now = probe.now_us() at block construction. Candidate captured_us = stage_now - (last_frame - endpoint)*cadence; last_frame=15. At body_seen_us an image age = body_seen_us - captured_us. oldest_image_age_us = max over delivered images. oldest_underlying_frame_age_us also adds (endpoint - window_start)*cadence for grid's inner frames. Ages are capture-to-request-body-ready; no model or queue time.",
        "body_bytes": "req.body.as_str().len(): UTF-8 bytes of the complete real HTTP JSON request body (model, input, tools, instructions, all images/annotations as encoded by Host), exactly as the backend received it.",
    });
    let result = json!({"meta": meta, "conditions": conditions, "runs": runs});
    let mut bytes = serde_json::to_vec_pretty(&result)
        .map_err(|error| format!("serialising request results: {error}"))?;
    bytes.push(b'\n');
    if let Some(parent) = options.out.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|error| format!("creating out dir: {error}"))?;
        }
    }
    fs::write(&options.out, bytes)
        .map_err(|error| format!("writing {}: {error}", options.out.display()))?;
    println!(
        "wrote {} conditions and {} runs to {}",
        conditions.len(),
        runs.len(),
        options.out.display()
    );
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}
