//! Request-level follow-up to bench_dynamic_media_request: real Host budget modes
//! beyond max_images on the same K=8 raw/grid fixture.
//!
//! Two encodings (raw, grid) x one deterministic scene (multi_region). For each encoding the
//! eight candidates are the same as the existing request experiment: the last eight sampling
//! windows ending at frames 8..15, oldest first, JPEG q90 data URLs with encode() annotations;
//! raw candidates use only their endpoint frame, grid candidates use the four frames ending at
//! their endpoint. K=8 fixed; each run stages one PreparedSample::Images block of feed 0.
//!
//! Matrix (32 conditions):
//!   max_bytes  (Trigger): max_bytes = exact sum of the data-URL bytes of the last m candidates
//!                        for m in {4,2,1}; all images unpinned.
//!   max_tokens (Trigger): max_tokens = exact sum of Host default ModelLimits::deepseek image
//!                        tokens for those last m candidates (ImageShape default Detail::High);
//!                        m in {4,2,1}. These are Host visual-token estimates, not a provider bill.
//!   pinned     (Trigger max_images=2): none, pinned oldest #0, pinned oldest #0/#1, pinned
//!                        newest #7, pinned oldest #0/#1/#2 (three pinned > limit 2, deliberately
//!                        over budget). The pinned flag is set on PreparedImage.pinned.
//!   combo      : Trigger image+byte+token combinations with a known binding/tie, plus
//!                Trigger max_images=4 with Host max_bytes=last2 and with Host max_tokens=last2.
//!
//! Every measured run builds a fresh Host with a Probe clock, TimedDevice::recording and an
//! offline HttpTransport::with_backend Recorder (no network), delivers one ExternalChannel
//! event, lets Host assembly run apply_image_budget/trim_images, and reads the actual
//! serialized req.body from the Recorder at HttpBackend::open. RoundAssembled.data.degraded[]
//! is read from Host::bus().snapshot(0). Nothing here predicts a budget outcome: the row
//! records actual delivery order, image count, dropped_count, degraded messages, req.body
//! bytes, round input/total tokens and frame ages; expected_* fields are only expectations for
//! comparison. Mismatches are kept in the raw output and reported as counterexamples.
//!
//! Timing/age boundary is identical to bench_dynamic_media_request: stage_now at block
//! construction; captured_us = stage_now - (15-endpoint)*cadence; age at body_seen_us inside
//! Recorder::open. oldest_underlying_frame_age_us also adds grid's earlier window frames.
//!
//! Usage:
//!   cargo run --offline --locked --release --manifest-path kernel/Cargo.toml --all-features \
//!     --example bench_dynamic_media_budget -- --manifest <corpus>/manifest.json \
//!     --out <raw_budget_modes.json> [--scene multi_region] [--repeats 5] [--warmups 1]
//!     [--quality 90] [--encodings raw,grid]

use hyperreactor_kernel::{
    Rights, Ring,
    adapter::base64_encode,
    budget::{Detail, ImageShape, ModelLimits},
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

const K: usize = 8;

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
    url_bytes: usize,
    visual_tokens: u64,
    annotations: Vec<Annotation>,
}

#[derive(Clone, Default)]
struct Limits {
    max_images: Option<u32>,
    max_bytes: Option<u64>,
    max_tokens: Option<u32>,
}

fn min_opt<T: Ord + Copy>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

#[derive(Clone)]
struct ConditionDef {
    condition_id: String,
    family: &'static str,
    case: String,
    encoding: Encoding,
    trigger: Limits,
    host: Limits,
    pinned: Vec<usize>,
    expected: Vec<usize>,
    expected_over_budget: bool,
    basis: String,
}

struct Options {
    manifest: PathBuf,
    out: PathBuf,
    scene: String,
    repeats: usize,
    warmups: usize,
    quality: u8,
    encodings: Vec<String>,
}

fn usage() -> String {
    [
        "usage: bench_dynamic_media_budget --manifest <corpus/manifest.json> --out <raw_budget_modes.json>",
        "       [--scene multi_region] [--repeats 5] [--warmups 1] [--quality 90]",
        "       [--encodings raw,grid]",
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
    for name in &encodings {
        if !matches!(name.as_str(), "raw" | "grid") {
            return Err(format!(
                "unsupported encoding {name:?}: this suite supports raw and grid only"
            ));
        }
    }
    Ok(Options {
        manifest: manifest.ok_or_else(|| format!("--manifest is required\n{}", usage()))?,
        out: out.ok_or_else(|| format!("--out is required\n{}", usage()))?,
        scene,
        repeats,
        warmups,
        quality,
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
    quality: u8,
) -> Result<Vec<Candidate>, String> {
    let total = frames.len();
    if total < K {
        return Err(format!("need at least {K} frames, got {total}"));
    }
    let last = total - 1;
    let cadence = if captured.len() > 1 {
        captured[1] - captured[0]
    } else {
        0
    };
    let limits = ModelLimits::default();
    let mut candidates = Vec::with_capacity(K);
    for k in 0..K {
        let end = total - K + k; // oldest window first: 16-K .. 15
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
        let url_bytes = url.len();
        // Host's default capture budget uses ModelLimits::default() (deepseek) and a staged
        // PreparedImage with no detail override is budgeted as Detail::High.
        let visual_tokens =
            limits.image_tokens(&ImageShape::new(image.width, image.height, Detail::High));
        candidates.push(Candidate {
            endpoint_frame: end,
            window_start_frame: start,
            captured_offset_us: (last - end) as u64 * cadence,
            width: image.width,
            height: image.height,
            url,
            url_bytes,
            visual_tokens,
            annotations: image.annotations.clone(),
        });
    }
    Ok(candidates)
}

fn make_def(
    scene: &str,
    encoding: Encoding,
    family: &'static str,
    case: &str,
    trigger: Limits,
    host: Limits,
    pinned: Vec<usize>,
    expected: Vec<usize>,
    expected_over_budget: bool,
    basis: String,
) -> ConditionDef {
    ConditionDef {
        condition_id: format!("budget_modes|{scene}|{}|{family}|{case}", encoding.name()),
        family,
        case: case.to_owned(),
        encoding,
        trigger,
        host,
        pinned,
        expected,
        expected_over_budget,
        basis,
    }
}

fn build_configs(scene: &str, encoding: Encoding, candidates: &[Candidate]) -> Vec<ConditionDef> {
    let n = candidates.len();
    let tail_indices = |m: usize| -> Vec<usize> { (n - m..n).collect() };
    let tail_bytes =
        |m: usize| -> u64 { candidates[n - m..].iter().map(|c| c.url_bytes as u64).sum() };
    let tail_tokens =
        |m: usize| -> u64 { candidates[n - m..].iter().map(|c| c.visual_tokens).sum() };
    let mut defs = Vec::new();
    // A. max_bytes thresholds that exactly fit the last m candidates.
    for m in [4usize, 2, 1] {
        let limit = tail_bytes(m);
        defs.push(make_def(
            scene,
            encoding,
            "max_bytes",
            &format!("m{m}"),
            Limits {
                max_bytes: Some(limit),
                ..Default::default()
            },
            Limits::default(),
            vec![],
            tail_indices(m),
            false,
            format!("data URL bytes of last {m} candidates = {limit}"),
        ));
    }
    // B. max_tokens thresholds in the Host image-token estimator's unit.
    for m in [4usize, 2, 1] {
        let limit = tail_tokens(m);
        if limit > u64::from(u32::MAX) {
            panic!("visual token threshold exceeds u32: {limit}");
        }
        defs.push(make_def(
            scene,
            encoding,
            "max_tokens",
            &format!("m{m}"),
            Limits {
                max_tokens: Some(limit as u32),
                ..Default::default()
            },
            Limits::default(),
            vec![],
            tail_indices(m),
            false,
            format!("Host deepseek visual tokens of last {m} candidates = {limit}"),
        ));
    }
    // C. pinned=true cases at max_images=2. Expected lists are predictions only; the raw row
    // records what Host actually delivered (mismatches are kept, not fatal).
    let pinned_cases: [(&str, Vec<usize>, Vec<usize>, bool); 5] = [
        ("unpinned_control", vec![], vec![6, 7], false),
        ("pin_oldest1", vec![0], vec![0, 7], false),
        ("pin_oldest2", vec![0, 1], vec![0, 1], false),
        ("pin_newest1", vec![7], vec![6, 7], false),
        ("pin_oldest3_over", vec![0, 1, 2], vec![0, 1, 2], true),
    ];
    for (case, pinned, expected, over) in pinned_cases {
        defs.push(make_def(
            scene,
            encoding,
            "pinned",
            case,
            Limits {
                max_images: Some(2),
                ..Default::default()
            },
            Limits::default(),
            pinned.clone(),
            expected,
            over,
            format!("max_images=2; pinned candidates {pinned:?}; all other candidates unpinned"),
        ));
    }
    // D. simultaneous budgets and cross-level min().
    defs.push(make_def(
        scene,
        encoding,
        "combo",
        "img4_bytes2_tokens4",
        Limits {
            max_images: Some(4),
            max_bytes: Some(tail_bytes(2)),
            max_tokens: Some(tail_tokens(4) as u32),
        },
        Limits::default(),
        vec![],
        tail_indices(2),
        false,
        format!(
            "max_images=4; max_bytes=last2({}); max_tokens=last4({})",
            tail_bytes(2),
            tail_tokens(4)
        ),
    ));
    defs.push(make_def(
        scene,
        encoding,
        "combo",
        "img6_bytes4_tokens4",
        Limits {
            max_images: Some(6),
            max_bytes: Some(tail_bytes(4)),
            max_tokens: Some(tail_tokens(4) as u32),
        },
        Limits::default(),
        vec![],
        tail_indices(4),
        false,
        format!(
            "max_images=6; max_bytes=last4({}); max_tokens=last4({})",
            tail_bytes(4),
            tail_tokens(4)
        ),
    ));
    defs.push(make_def(
        scene,
        encoding,
        "combo",
        "img1_bytes4_tokens4",
        Limits {
            max_images: Some(1),
            max_bytes: Some(tail_bytes(4)),
            max_tokens: Some(tail_tokens(4) as u32),
        },
        Limits::default(),
        vec![],
        tail_indices(1),
        false,
        format!(
            "max_images=1; max_bytes=last4({}); max_tokens=last4({})",
            tail_bytes(4),
            tail_tokens(4)
        ),
    ));
    defs.push(make_def(
        scene,
        encoding,
        "combo",
        "trigger_img4_host_bytes2",
        Limits {
            max_images: Some(4),
            ..Default::default()
        },
        Limits {
            max_bytes: Some(tail_bytes(2)),
            ..Default::default()
        },
        vec![],
        tail_indices(2),
        false,
        format!(
            "Trigger max_images=4; Host max_bytes=last2({})",
            tail_bytes(2)
        ),
    ));
    defs.push(make_def(
        scene,
        encoding,
        "combo",
        "trigger_img4_host_tokens2",
        Limits {
            max_images: Some(4),
            ..Default::default()
        },
        Limits {
            max_tokens: Some(tail_tokens(2) as u32),
            ..Default::default()
        },
        vec![],
        tail_indices(2),
        false,
        format!(
            "Trigger max_images=4; Host max_tokens=last2({})",
            tail_tokens(2)
        ),
    ));
    defs
}

fn run_once(
    probe: &Arc<Probe>,
    candidates: &[Candidate],
    def: &ConditionDef,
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
    host_cfg.budget.max_images = def.host.max_images;
    host_cfg.budget.max_bytes = def.host.max_bytes;
    host_cfg.budget.max_tokens = def.host.max_tokens;
    let mut deps = HostDeps::new(Arc::new(TimedDevice::recording(probe.clone())));
    deps.clock = Arc::new(Timer(probe.clone()));
    let http: Arc<dyn ModelTransport + Send + Sync> = Arc::new(http);
    deps.model = Some(http);
    let mut host = Host::new(host_cfg, deps);
    settle(&mut host, probe, |h| h.scene().observed);

    let mut feed = perf::latest_feed(0);
    if let Some(latest) = feed.window.latest.as_mut() {
        latest.count = K as u32;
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
    trigger.capture.budget.max_images = def.trigger.max_images;
    trigger.capture.budget.max_bytes = def.trigger.max_bytes;
    trigger.capture.budget.max_tokens = def.trigger.max_tokens;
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
        .enumerate()
        .map(|(index, candidate)| PreparedImage {
            url: candidate.url.clone(),
            width: candidate.width,
            height: candidate.height,
            pinned: def.pinned.contains(&index),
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
        let derived_cadence = if candidates.len() > 1 {
            candidates[0]
                .captured_offset_us
                .saturating_sub(candidates[1].captured_offset_us)
        } else {
            0
        };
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
    let expected_matches = delivered_indices == def.expected;
    let pinned_delivered: Vec<usize> = def
        .pinned
        .iter()
        .copied()
        .filter(|index| delivered_indices.contains(index))
        .collect();
    let pinned_outside_delivered: Vec<usize> = def
        .pinned
        .iter()
        .copied()
        .filter(|index| !delivered_indices.contains(index))
        .collect();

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
    row.insert("expected_matches".to_owned(), json!(expected_matches));
    row.insert("pinned_delivered".to_owned(), json!(pinned_delivered));
    row.insert(
        "pinned_outside_delivered".to_owned(),
        json!(pinned_outside_delivered),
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
    if relative_frames.len() != captured.len() || captured.len() < K {
        return Err(format!(
            "manifest scene needs at least {K} frames and matching captured_us"
        ));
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
    let oldest_offset_us = (captured.len() as u64 - 1) * cadence_us;
    while probe.now_us() < oldest_offset_us + 2_000_000 {
        std::thread::sleep(Duration::from_millis(5));
    }

    // Build both encodings once; thresholds depend only on the frozen candidates.
    let mut all_candidates: Vec<(Encoding, Vec<Candidate>)> = Vec::new();
    let mut candidate_meta = Vec::new();
    for name in &options.encodings {
        let encoding = match name.as_str() {
            "raw" => Encoding::Raw,
            "grid" => Encoding::Grid,
            _ => unreachable!(),
        };
        let candidates =
            build_candidates(&frames, width, height, &captured, encoding, options.quality)?;
        let sum_url: usize = candidates.iter().map(|c| c.url_bytes).sum();
        let sum_tokens: u64 = candidates.iter().map(|c| c.visual_tokens).sum();
        candidate_meta.push(json!({
            "encoding": encoding.name(),
            "image_width": candidates.first().map(|c| c.width),
            "image_height": candidates.first().map(|c| c.height),
            "candidate_end_frames": candidates.iter().map(|c| c.endpoint_frame).collect::<Vec<_>>(),
            "candidate_window_start_frames": candidates.iter().map(|c| c.window_start_frame).collect::<Vec<_>>(),
            "data_url_bytes": candidates.iter().map(|c| c.url_bytes).collect::<Vec<_>>(),
            "visual_tokens": candidates.iter().map(|c| c.visual_tokens).collect::<Vec<_>>(),
            "total_data_url_bytes": sum_url,
            "total_visual_tokens": sum_tokens,
        }));
        all_candidates.push((encoding, candidates));
    }
    let mut configs: Vec<ConditionDef> = Vec::new();
    for (encoding, candidates) in &all_candidates {
        configs.extend(build_configs(&options.scene, *encoding, candidates));
    }
    let limits = ModelLimits::default();
    println!(
        "budget-modes configs: {}; each {} warmup + {} measured fresh-Host runs",
        configs.len(),
        options.warmups,
        options.repeats
    );
    let mut conditions = Vec::new();
    let mut runs = Vec::new();
    for (config_index, def) in configs.iter().enumerate() {
        let candidates = &all_candidates
            .iter()
            .find(|(encoding, _)| *encoding == def.encoding)
            .ok_or("candidate set missing")?
            .1;
        let mut condition = Map::new();
        condition.insert("condition_id".to_owned(), json!(def.condition_id));
        condition.insert("family".to_owned(), json!(def.family));
        condition.insert("case".to_owned(), json!(def.case));
        condition.insert("scene".to_owned(), json!(options.scene));
        condition.insert("encoding".to_owned(), json!(def.encoding.name()));
        condition.insert("requested_images".to_owned(), json!(K));
        condition.insert(
            "trigger_max_images".to_owned(),
            json!(def.trigger.max_images),
        );
        condition.insert("trigger_max_bytes".to_owned(), json!(def.trigger.max_bytes));
        condition.insert(
            "trigger_max_tokens".to_owned(),
            json!(def.trigger.max_tokens),
        );
        condition.insert("host_max_images".to_owned(), json!(def.host.max_images));
        condition.insert("host_max_bytes".to_owned(), json!(def.host.max_bytes));
        condition.insert("host_max_tokens".to_owned(), json!(def.host.max_tokens));
        condition.insert(
            "effective_max_images".to_owned(),
            json!(min_opt(def.trigger.max_images, def.host.max_images)),
        );
        condition.insert(
            "effective_max_bytes".to_owned(),
            json!(min_opt(def.trigger.max_bytes, def.host.max_bytes)),
        );
        condition.insert(
            "effective_max_tokens".to_owned(),
            json!(min_opt(def.trigger.max_tokens, def.host.max_tokens)),
        );
        condition.insert("pinned_candidates".to_owned(), json!(def.pinned));
        condition.insert(
            "expected_delivered_candidates".to_owned(),
            json!(def.expected),
        );
        condition.insert("expected_image_count".to_owned(), json!(def.expected.len()));
        condition.insert(
            "expected_over_budget".to_owned(),
            json!(def.expected_over_budget),
        );
        condition.insert("threshold_basis".to_owned(), json!(def.basis));
        condition.insert("status".to_owned(), json!("ok"));

        for _ in 0..options.warmups {
            let _ = run_once(&probe, candidates, def)?;
        }
        for repeat in 0..options.repeats {
            let mut row = run_once(&probe, candidates, def)?;
            row.insert("condition_id".to_owned(), json!(def.condition_id));
            row.insert("repeat".to_owned(), json!(repeat + 1));
            runs.push(Value::Object(row));
        }
        conditions.push(Value::Object(condition));
        let last = runs.last().unwrap();
        println!(
            "[{}/{}] {}: images={} delivered={:?} exp_match={} dropped={} bytes={} degraded={:?}",
            config_index + 1,
            configs.len(),
            def.condition_id,
            last["image_count"],
            last["delivered_candidates"],
            last["expected_matches"],
            last["dropped_count"],
            last["body_bytes"],
            last["degraded"]
        );
    }

    let finished_unix_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let meta = json!({
        "benchmark": "dynamic-media-budget-modes",
        "schema": 1,
        "started_unix_s": started_unix_s,
        "finished_unix_s": finished_unix_s,
        "target_os": std::env::consts::OS,
        "target_arch": std::env::consts::ARCH,
        "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
        "scene": options.scene,
        "scene_description": scene_entry["description"],
        "encodings": options.encodings,
        "requested_images": K,
        "repeats": options.repeats,
        "warmups_per_config": options.warmups,
        "jpeg_quality": options.quality,
        "input_width": width,
        "input_height": height,
        "cadence_us": cadence_us,
        "input_frame_captured_us": captured,
        "candidate_costs": candidate_meta,
        "model_limits": limits,
        "candidate_definition": "Same K=8 raw/grid candidates as bench_dynamic_media_request: last 8 sampling windows ending at frames 8..15, oldest first. raw = endpoint frame only; grid = four frames ending at endpoint; EncodeParams::default(); JPEG q90 data URLs with annotations; PreparedSample::Images feed 0, feed.window.latest.count=8. pinned_candidates are set on PreparedImage.pinned for that condition only.",
        "threshold_rule": "max_bytes threshold = exact sum of data URL string lengths (url_bytes) of the newest m candidates (m in {4,2,1}). max_tokens threshold = exact sum of Host visual-token estimates for those newest m candidates using ModelLimits::default() (deepseek) image_tokens with Detail::High (the default for a PreparedImage without a detail override). Thresholds are frozen per encoding before runs and stored on each condition; no threshold depends on run output.",
        "budget_semantics": "HostConfig.budget and TriggerConfig.capture.budget each carry max_images/max_bytes/max_tokens; Host assembly apply_image_budget takes min(non-null) for each independently and applies them in order: max_images, max_bytes, max_tokens via trim_images. trim_images removes the first/oldest UNPINNED SuffixPart::Image in suffix order until the measure <= limit or no unpinned image remains. If no unpinned image remains and the measure is still over, Host pushes an unmet reason and keeps the pinned images. Degraded reasons in rows are the real RoundAssembled.data.degraded[] entries.",
        "host_path": "Fresh Host per run (Probe clock, TimedDevice::recording, offline HttpTransport::with_backend Recorder, no network). Host::deliver(ExternalChannel bench) -> Host::step/settle -> HttpBackend::open observes exact serialized req.body; RoundAssembled read from Host::bus().snapshot(0).",
        "age_boundary": "stage_now = probe.now_us() at block construction. Candidate captured_us = stage_now - (15-endpoint)*62500us. At body_seen_us inside Recorder::open an image age = body_seen_us - captured_us; newest_age_us = min over delivered, oldest_image_age_us = max over delivered anchors, oldest_underlying_frame_age_us adds (endpoint-window_start)*62500us for grid inner frames. Capture-to-request-ready only; no model or queue time.",
        "token_boundary": "round_input_tokens/round_total_tokens/round_blocks are the Host RoundAssembled fields (Host estimate, not provider usage). max_tokens limits its visual token estimate only (image_tokens), not total text tokens.",
        "expected_fields": "expected_delivered_candidates/expected_image_count/expected_over_budget on conditions are predictions, not assertions; each run records actual delivered_candidates, image_count, dropped_count, degraded[] and expected_matches. Mismatches are counterexamples kept in raw output.",
    });
    let result = json!({"meta": meta, "conditions": conditions, "runs": runs});
    let mut bytes = serde_json::to_vec_pretty(&result)
        .map_err(|error| format!("serialising budget results: {error}"))?;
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
