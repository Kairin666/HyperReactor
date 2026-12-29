//! Dynamic-UI benchmark for the nine media encodings.
//!
//! Reads the synthetic corpus written by synth_ui.py (manifest.json plus raw
//! RGBA frames), encodes every scene x encoding x sampled-window size with
//! media::encode::encode, and measures on every repetition:
//!
//!   * encode_ns      - media::encode::encode only (RGBA -> EncodedImage)
//!   * jpeg_ns        - media::codec::encode_jpeg at --quality (default 90,
//!                      the host capture quality, host/config.rs:326)
//!   * base64_data_url_ns - base64 + "data:image/jpeg;base64," prefix, i.e.
//!                      what host::image_url (host/mod.rs:7639) returns
//!   * json_ns        - building and serialising one input_image content
//!                      part as UTF-8 JSON: {"type":"input_image","image_url":...}
//!   * total_ns       - sum of the four stages, ending when that JSON part is
//!                      ready to travel; prompt text, a whole request envelope,
//!                      HTTP/TLS, model time and capture are outside this bound
//!
//! and records payload byte counts, frame ages relative to the last capture and
//! to the moment the part is ready, annotations, and a self-check of every
//! serialised JPEG and JSON part.  It never mutates a production default: it
//! only calls the public encode and codec APIs plus the same annotation
//! note formatter as host::assembly::annotation_text (copied below, kept in
//! the byte accounting only).
//!
//! Usage:
//!   cargo run --offline --release --manifest-path kernel/Cargo.toml --all-features \
//!     --example bench_dynamic_media -- \
//!     --manifest <corpus>/manifest.json --out <raw_measurements.json> \
//!     [--emit <ppm dir>] [--counts 2,4,8,16] [--repeats 5] [--warmups 1] \
//!     [--quality 90] [--scenes text_change,progress,...]
//!
//! With --emit, the first repetition's encoded image is written as binary PPM
//! (P6) for the OCR pass; the PPM path and ground-truth tokens are listed under
//! ocr_cases in the output JSON.

use hyperreactor_kernel::adapter::base64_encode;
use hyperreactor_kernel::media::codec::{decode_jpeg, encode_jpeg};
use hyperreactor_kernel::media::encode::{EncodeParams, EncodeRequest, Encoding, encode};
use hyperreactor_kernel::media::frame::{
    Annotation, EncodedImage, FrameView, InteractionEvent, InteractionKind,
};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

struct Options {
    manifest: PathBuf,
    out: PathBuf,
    emit: Option<PathBuf>,
    counts: Vec<usize>,
    repeats: usize,
    warmups: usize,
    quality: u8,
    scenes: Option<Vec<String>>,
}

fn usage() -> String {
    [
        "usage: bench_dynamic_media --manifest <corpus/manifest.json> --out <raw_measurements.json>",
        "       [--emit <ppm dir>] [--counts 2,4,8,16] [--repeats 5] [--warmups 1] [--quality 90]",
        "       [--scenes text_change,progress,pointer,scroll,multi_region,noise]",
    ]
    .join("\n")
}

fn parse_options(args: &[String]) -> Result<Options, String> {
    let mut manifest: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut emit: Option<PathBuf> = None;
    let mut counts = vec![2usize, 4, 8, 16];
    let mut repeats = 5usize;
    let mut warmups = 1usize;
    let mut quality = 90u8;
    let mut scenes: Option<Vec<String>> = None;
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
            "--emit" => emit = Some(PathBuf::from(value(args, &mut index, flag)?)),
            "--counts" => {
                let raw = value(args, &mut index, flag)?;
                counts = raw
                    .split(',')
                    .map(|part| {
                        part.trim()
                            .parse::<usize>()
                            .map_err(|_| format!("bad --counts value {part:?}"))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
            }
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
            "--scenes" => {
                scenes = Some(
                    value(args, &mut index, flag)?
                        .split(',')
                        .map(str::to_owned)
                        .collect(),
                )
            }
            "--help" | "-h" => return Err(usage()),
            other => return Err(format!("unknown argument {other:?}\n{}", usage())),
        }
        index += 1;
    }
    if repeats < 1 {
        return Err("--repeats must be at least 1".to_owned());
    }
    if warmups > 100 || repeats > 10_000 {
        return Err("absurd --warmups/--repeats".to_owned());
    }
    if !(1..=100).contains(&quality) {
        return Err("--quality must be in 1..=100".to_owned());
    }
    if counts.is_empty() || counts.iter().any(|count| *count == 0) {
        return Err("--counts needs positive integers".to_owned());
    }
    Ok(Options {
        manifest: manifest.ok_or_else(|| format!("--manifest is required\n{}", usage()))?,
        out: out.ok_or_else(|| format!("--out is required\n{}", usage()))?,
        emit,
        counts,
        repeats,
        warmups,
        quality,
        scenes,
    })
}

fn error_kind(
    error: &hyperreactor_kernel::media::encode::EncodeError,
) -> (&'static str, usize, usize) {
    use hyperreactor_kernel::media::encode::EncodeError;
    match error {
        EncodeError::NoFrames => ("NoFrames", 0, 0),
        EncodeError::TooFewFrames { needed, got, .. } => ("TooFewFrames", *needed, *got),
        EncodeError::InvalidFrame { .. } => ("InvalidFrame", 0, 0),
        EncodeError::SizeMismatch { .. } => ("SizeMismatch", 0, 0),
        EncodeError::UnsortedFrames { .. } => ("UnsortedFrames", 0, 0),
        EncodeError::UnknownFormat(_) => ("UnknownFormat", 0, 0),
        EncodeError::InvalidParam { .. } => ("InvalidParam", 0, 0),
    }
}

fn interaction_kind(name: &str) -> Result<InteractionKind, String> {
    match name {
        "move" => Ok(InteractionKind::Move),
        "click" => Ok(InteractionKind::Click),
        "double_click" => Ok(InteractionKind::DoubleClick),
        "hover" => Ok(InteractionKind::Hover),
        "key" => Ok(InteractionKind::Key),
        "text" => Ok(InteractionKind::Text),
        "voice" => Ok(InteractionKind::Voice),
        other => Err(format!("unknown interaction kind {other:?} in manifest")),
    }
}

fn read_events(scene: &Value) -> Result<Vec<InteractionEvent>, String> {
    let mut events = Vec::new();
    let Some(list) = scene["events"].as_array() else {
        return Ok(events);
    };
    for item in list {
        let kind = item["kind"].as_str().ok_or("event.kind is required")?;
        events.push(InteractionEvent {
            kind: interaction_kind(kind)?,
            at_us: item["at_us"].as_u64().ok_or("event.at_us is required")?,
            x: item["x"].as_i64().unwrap_or(0) as i32,
            y: item["y"].as_i64().unwrap_or(0) as i32,
            text: item["text"].as_str().map(str::to_owned),
            until_us: item["until_us"].as_u64(),
        });
    }
    events.sort_by_key(|event| event.at_us);
    Ok(events)
}

/// Byte-for-byte replica of host::assembly::annotation_text (host/assembly.rs:
/// 2416-2442).  The benchmark counts the annotation note the host would append
/// as a text part after the image; it is not part of the timed image JSON.
fn annotation_text(annotations: &[Annotation]) -> Option<String> {
    if annotations.is_empty() {
        return None;
    }
    let mut text = String::from(
        "Image annotations for the preceding image (metadata, not interface text; annotations with clickable=false are overlays, not interactive regions; only clickable=true regions are real regions of the image):",
    );
    for (index, note) in annotations.iter().enumerate() {
        let bbox = match note.bbox {
            Some(roi) => {
                let (x, y) = roi.desktop(0, 0).unwrap_or((0, 0));
                let (w, h) = roi.dimensions();
                format!("x={x} y={y} w={w} h={h}")
            }
            None => "none".to_owned(),
        };
        text.push_str(&format!(
            "\n  {}. kind={} clickable={} bbox={} label={}",
            index + 1,
            note.kind,
            note.clickable,
            bbox,
            note.label
        ));
    }
    Some(text)
}

struct Wire {
    jpeg_bytes: usize,
    base64_chars: usize,
    data_url_bytes: usize,
    image_part_json_bytes: usize,
    jpeg_ns: u64,
    base64_data_url_ns: u64,
    json_ns: u64,
}

/// The same preparation as host::image_url plus one serialised input_image
/// content part.  Each stage is timed separately.
fn wire_once(image: &EncodedImage, quality: u8, verify: bool) -> Result<Wire, String> {
    let started = Instant::now();
    let jpeg = encode_jpeg(&image.pixels, image.width, image.height, quality)
        .map_err(|error| format!("encode_jpeg failed: {error:?}"))?;
    let jpeg_ns = started.elapsed().as_nanos() as u64;
    let started = Instant::now();
    let base64 = base64_encode(&jpeg);
    let base64_chars = base64.len();
    let mut url = String::with_capacity("data:image/jpeg;base64,".len() + base64.len());
    url.push_str("data:image/jpeg;base64,");
    url.push_str(&base64);
    let data_url_bytes = url.len();
    let base64_data_url_ns = started.elapsed().as_nanos() as u64;
    drop(base64);
    let started = Instant::now();
    let part = json!({"type": "input_image", "image_url": url});
    let json_bytes = serde_json::to_vec(&part)
        .map_err(|error| format!("serialising input_image part failed: {error}"))?;
    let json_ns = started.elapsed().as_nanos() as u64;
    let image_part_json_bytes = json_bytes.len();
    if verify {
        if image_part_json_bytes <= data_url_bytes
            || !json_bytes.starts_with(b"{\"image_url\":\"data:image/jpeg;base64,")
        {
            return Err(format!(
                "unexpected JSON shape for input_image part: {} bytes vs {} bytes data URL",
                image_part_json_bytes, data_url_bytes
            ));
        }
        let parsed: Value = serde_json::from_slice(&json_bytes)
            .map_err(|error| format!("input_image JSON does not parse: {error}"))?;
        if parsed["type"].as_str() != Some("input_image") {
            return Err("input_image part has the wrong type".to_owned());
        }
        if parsed["image_url"].as_str().map(str::len) != Some(data_url_bytes) {
            return Err("input_image part does not carry the whole data URL".to_owned());
        }
        if !parsed["image_url"]
            .as_str()
            .unwrap_or("")
            .starts_with("data:image/jpeg;base64,")
        {
            return Err("input_image part lacks the JPEG data URL prefix".to_owned());
        }
        // The wire bytes are a real JPEG of the declared dimensions.
        let decoded = decode_jpeg(&jpeg, image.width, image.height)
            .map_err(|error| format!("serialised JPEG does not decode: {error:?}"))?;
        if decoded.len() != image.width as usize * image.height as usize * 4 {
            return Err("decoded JPEG has the wrong RGBA length".to_owned());
        }
    }
    let jpeg_bytes = jpeg.len();
    Ok(Wire {
        jpeg_bytes,
        base64_chars,
        data_url_bytes,
        image_part_json_bytes,
        jpeg_ns,
        base64_data_url_ns,
        json_ns,
    })
}

fn write_ppm(path: &Path, image: &EncodedImage) -> Result<(), String> {
    let mut out = Vec::with_capacity(image.pixels.len() / 4 * 3 + 32);
    out.extend_from_slice(format!("P6\n{} {}\n255\n", image.width, image.height).as_bytes());
    for pixel in image.pixels.chunks_exact(4) {
        out.extend_from_slice(&pixel[..3]);
    }
    fs::write(path, out).map_err(|error| format!("writing {}: {error}", path.display()))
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
    let manifest_dir = options.manifest.parent().unwrap_or_else(|| Path::new("."));
    let entries: Vec<Value> = manifest["scenes"]
        .as_array()
        .cloned()
        .ok_or("manifest.scenes array missing")?;
    if let Some(emit_dir) = &options.emit {
        fs::create_dir_all(emit_dir).map_err(|error| format!("creating emit dir: {error}"))?;
    }
    if let Some(parent) = options.out.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|error| format!("creating output dir: {error}"))?;
        }
    }

    let started_unix_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let meta = json!({
        "benchmark": "dynamic-media-encodings",
        "schema": 1,
        "started_unix_s": started_unix_s,
        "target_os": std::env::consts::OS,
        "target_arch": std::env::consts::ARCH,
        "available_parallelism": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0),
        "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
        "input_width": width,
        "input_height": height,
        "jpeg_quality": options.quality,
        "counts": options.counts,
        "repeats": options.repeats,
        "warmups_per_condition": options.warmups,
        "encodings": Encoding::ALL.iter().map(|encoding| encoding.name()).collect::<Vec<_>>(),
        "timing_boundary": "encode_ns: media::encode::encode only. jpeg_ns: media::codec::encode_jpeg(pixels,width,height,quality). base64_data_url_ns: base64_encode + data URL text. json_ns: input_image content part construction + serde_json::to_vec. total_ns: their sum. Excludes capture, scheduling, prompt text, annotations serialization, the surrounding request envelope, HTTP/TLS and model time.",
        "frame_age_boundary": "newest_age_us = total_ns / 1000 after the latest capture; oldest_age_us = window_span_us + newest_age_us; mean_age_us = newest_age_us + window_span_us / 2. Capture-to-request-ready only; no queue, network or model time.",
        "image_url_prefix": "data:image/jpeg;base64,",
    });

    let mut scene_summaries = Vec::new();
    let mut conditions: Vec<Value> = Vec::new();
    let mut runs: Vec<Value> = Vec::new();
    let mut ocr_cases: Vec<Value> = Vec::new();
    let mut planned = 0usize;
    let mut done = 0usize;

    for entry in &entries {
        let name = entry["name"]
            .as_str()
            .ok_or("scene.name missing")?
            .to_owned();
        if let Some(filter) = &options.scenes {
            if !filter.iter().any(|wanted| wanted == &name) {
                continue;
            }
        }
        let family = entry["family"].as_str().unwrap_or("").to_owned();
        let description = entry["description"].as_str().unwrap_or("").to_owned();
        let tokens: Vec<String> = entry["ground_truth"]["tokens"]
            .as_array()
            .ok_or_else(|| format!("scene {name}: ground_truth.tokens missing"))?
            .iter()
            .map(|token| token.as_str().unwrap_or("").to_owned())
            .collect();
        let events = read_events(entry)?;
        let relative_frames = entry["frames"]
            .as_array()
            .ok_or_else(|| format!("scene {name}: frames missing"))?;
        let captured: Vec<u64> = entry["captured_us"]
            .as_array()
            .ok_or_else(|| format!("scene {name}: captured_us missing"))?
            .iter()
            .map(|value| {
                value
                    .as_u64()
                    .ok_or_else(|| format!("scene {name}: bad captured_us"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if relative_frames.len() != captured.len() {
            return Err(format!(
                "scene {name}: {} frames but {} timestamps",
                relative_frames.len(),
                captured.len()
            ));
        }
        let expected_len = width as usize * height as usize * 4;
        let mut frame_data: Vec<Vec<u8>> = Vec::with_capacity(relative_frames.len());
        for (index, entry_path) in relative_frames.iter().enumerate() {
            let path = manifest_dir.join(
                entry_path
                    .as_str()
                    .ok_or_else(|| format!("scene {name}: frame {index} path is not a string"))?,
            );
            let bytes =
                fs::read(&path).map_err(|error| format!("reading {}: {error}", path.display()))?;
            if bytes.len() != expected_len {
                return Err(format!(
                    "{}: {} bytes, expected {} for {width}x{height} RGBA",
                    path.display(),
                    bytes.len(),
                    expected_len
                ));
            }
            frame_data.push(bytes);
        }
        for &count in &options.counts {
            if count > frame_data.len() {
                return Err(format!(
                    "--counts asks for {count} frames but scene {name} has {}",
                    frame_data.len()
                ));
            }
        }
        scene_summaries.push(json!({
            "name": name,
            "family": family,
            "description": description,
            "ground_truth_tokens": tokens,
            "frames_available": frame_data.len(),
            "captured_us_min": captured.first(),
            "captured_us_max": captured.last(),
            "event_count": events.len(),
        }));

        for encoding in Encoding::ALL {
            for &count in &options.counts {
                planned += 1;
                if count < encoding.min_frames() {
                    let start = frame_data.len() - count;
                    let views: Vec<FrameView> = (start..frame_data.len())
                        .map(|index| FrameView {
                            width,
                            height,
                            pixels: &frame_data[index],
                            captured_us: captured[index],
                            sequence: index as u64 + 1,
                        })
                        .collect();
                    let request = EncodeRequest {
                        frames: &views,
                        format: encoding,
                        params: EncodeParams::default(),
                        events: &events,
                    };
                    let message = match encode(&request) {
                        Ok(_) => {
                            return Err(format!(
                                "{name}/{encoding}/{count}: expected TooFewFrames but encode succeeded"
                            ));
                        }
                        Err(error) => {
                            let (kind, needed, got) = error_kind(&error);
                            conditions.push(json!({
                                "condition_id": format!("{name}|{}|{count}", encoding.name()),
                                "scene": name, "encoding": encoding.name(), "frames": count,
                                "status": "rejected", "error_kind": kind, "error": error.to_string(),
                                "needed": needed, "got": got, "min_frames": encoding.min_frames(),
                                "reason": "fewer sampled frames than this encoding's documented minimum; recorded as fail-closed, not padded",
                            }));
                            format!("{kind}: {error}")
                        }
                    };
                    done += 1;
                    println!(
                        "[{done}/{planned}] {name} {} n={count} rejected ({message})",
                        encoding.name()
                    );
                    continue;
                }
                let start = frame_data.len() - count;
                let views: Vec<FrameView> = (start..frame_data.len())
                    .map(|index| FrameView {
                        width,
                        height,
                        pixels: &frame_data[index],
                        captured_us: captured[index],
                        sequence: index as u64 + 1,
                    })
                    .collect();
                let request = EncodeRequest {
                    frames: &views,
                    format: encoding,
                    params: EncodeParams::default(),
                    events: &events,
                };
                let window_span_us =
                    views.last().unwrap().captured_us - views.first().unwrap().captured_us;
                let offsets: Vec<i64> = views
                    .iter()
                    .map(|view| view.captured_us as i64 - views.last().unwrap().captured_us as i64)
                    .collect();
                let condition_id = format!("{name}|{}|{count}", encoding.name());

                // Warmup: identical path, discarded.
                for _ in 0..options.warmups {
                    let image = encode(&request).map_err(|error| {
                        format!("{condition_id}: warmup encode failed: {error}")
                    })?;
                    let _ = wire_once(&image, options.quality, false)?;
                }

                let mut payload_snapshot: Option<Map<String, Value>> = None;
                let mut emitted_file: Option<String> = None;
                for repeat in 0..options.repeats {
                    let started = Instant::now();
                    let image = encode(&request).map_err(|error| {
                        format!("{condition_id} repeat {repeat}: encode failed: {error}")
                    })?;
                    let encode_ns = started.elapsed().as_nanos() as u64;
                    let wire = wire_once(&image, options.quality, repeat == 0)?;
                    let total_ns =
                        encode_ns + wire.jpeg_ns + wire.base64_data_url_ns + wire.json_ns;
                    let newest_age_us = total_ns / 1_000;
                    let oldest_age_us = window_span_us + newest_age_us;
                    let mean_age_us = newest_age_us + window_span_us / 2;
                    let note = annotation_text(&image.annotations);
                    let annotation_count = image.annotations.len() as u64;
                    let annotation_note_bytes = note.as_ref().map_or(0, |text| text.len() as u64);
                    let annotation_note_json_bytes = note.as_ref().map_or(0, |text| {
                        serde_json::to_vec(text)
                            .map(|bytes| bytes.len() as u64)
                            .unwrap_or(0)
                    });
                    if payload_snapshot.is_none() {
                        let mut snapshot = Map::new();
                        snapshot.insert("encoded_width".to_owned(), json!(image.width));
                        snapshot.insert("encoded_height".to_owned(), json!(image.height));
                        snapshot.insert("encoded_rgba_bytes".to_owned(), json!(image.pixels.len()));
                        snapshot.insert("jpeg_bytes".to_owned(), json!(wire.jpeg_bytes));
                        snapshot.insert("base64_chars".to_owned(), json!(wire.base64_chars));
                        snapshot.insert("data_url_bytes".to_owned(), json!(wire.data_url_bytes));
                        snapshot.insert(
                            "image_part_json_bytes".to_owned(),
                            json!(wire.image_part_json_bytes),
                        );
                        snapshot.insert("annotation_count".to_owned(), json!(annotation_count));
                        snapshot.insert(
                            "annotation_note_bytes".to_owned(),
                            json!(annotation_note_bytes),
                        );
                        snapshot.insert(
                            "annotation_note_json_bytes".to_owned(),
                            json!(annotation_note_json_bytes),
                        );
                        snapshot.insert(
                            "image_plus_annotation_json_bytes".to_owned(),
                            json!(wire.image_part_json_bytes as u64 + annotation_note_json_bytes),
                        );
                        payload_snapshot = Some(snapshot);
                    }
                    if repeat == 0 {
                        if let Some(dir) = &options.emit {
                            let file = format!("{name}__{}__n{count}.ppm", encoding.name());
                            let path = dir.join(&file);
                            write_ppm(&path, &image)?;
                            emitted_file = Some(file.clone());
                            ocr_cases.push(json!({
                                "condition_id": condition_id,
                                "file": file,
                                "scene": name, "encoding": encoding.name(), "frames": count,
                                "tokens": tokens,
                            }));
                        }
                    }
                    runs.push(json!({
                        "condition_id": condition_id,
                        "repeat": repeat + 1,
                        "encode_ns": encode_ns,
                        "jpeg_ns": wire.jpeg_ns,
                        "base64_data_url_ns": wire.base64_data_url_ns,
                        "json_ns": wire.json_ns,
                        "total_ns": total_ns,
                        "newest_age_us": newest_age_us,
                        "oldest_age_us": oldest_age_us,
                        "mean_age_us": mean_age_us,
                    }));
                }
                let mut condition = Map::new();
                condition.insert("condition_id".to_owned(), json!(condition_id));
                condition.insert("scene".to_owned(), json!(name));
                condition.insert("encoding".to_owned(), json!(encoding.name()));
                condition.insert("frames".to_owned(), json!(count));
                condition.insert("status".to_owned(), json!("ok"));
                condition.insert("min_frames".to_owned(), json!(encoding.min_frames()));
                condition.insert("window_span_us".to_owned(), json!(window_span_us));
                condition.insert(
                    "window_cadence_us".to_owned(),
                    json!(if count > 1 {
                        window_span_us / (count as u64 - 1)
                    } else {
                        0
                    }),
                );
                condition.insert(
                    "window_start_captured_us".to_owned(),
                    json!(views.first().unwrap().captured_us),
                );
                condition.insert(
                    "window_end_captured_us".to_owned(),
                    json!(views.last().unwrap().captured_us),
                );
                condition.insert("frame_offsets_from_final_us".to_owned(), json!(offsets));
                for (key, value) in payload_snapshot.unwrap_or_default() {
                    condition.insert(key, value);
                }
                if let Some(file) = emitted_file {
                    condition.insert("emitted_file".to_owned(), json!(file));
                }
                conditions.push(Value::Object(condition));
                done += 1;
                let snap = conditions.last().unwrap();
                println!(
                    "[{done}/{planned}] {condition_id} ok: rgba={} jpeg={} json_part={} total_first={}ns",
                    snap["encoded_rgba_bytes"],
                    snap["jpeg_bytes"],
                    snap["image_part_json_bytes"],
                    runs.last().unwrap()["total_ns"]
                );
            }
        }
    }

    let finished_unix_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let result = json!({
        "meta": meta,
        "finished_unix_s": finished_unix_s,
        "scenes": scene_summaries,
        "conditions": conditions,
        "runs": runs,
        "ocr_cases": ocr_cases,
    });
    let mut bytes = serde_json::to_vec_pretty(&result)
        .map_err(|error| format!("serialising measurements: {error}"))?;
    bytes.push(b'\n');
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
