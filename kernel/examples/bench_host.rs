//! T-PERF2: the host hot-path baseline.
//!
//! `cargo run --offline --release --all-features --example bench_host`
//!
//! Every number comes from one run of `host::testing::perf`, which lives in
//! `kernel/src/host/testing.rs` so the smoke test and the optimisation tasks
//! that follow can reuse the same scaffold. Nothing here opens a network
//! socket; the cross-process section starts a real `node browser/adapter.mjs`
//! against headless Chrome and says so when it cannot.
//!
//! Switches: `--samples N` (light metrics), `--long N` (M1, M2, M3, M4 and the
//! host-asleep arm), `--heavy N`, `--repeats N`, `--stress N`,
//! `--stage-repeats N`, `--saturate`, `--no-cross`, `--no-load`, `--only PREFIX`,
//! `--smoke`, `--out PATH` (the complete output, also on disk),
//! `--raw PATH` (one JSON line per measured row). For stage rows, split
//! `samples_us` by `group_sizes` and omit empty groups from quantiles.
//! Counts must be positive except `--long 0`, which uses `--samples` instead.
use hyperreactor_kernel::host::testing::perf::{self, Options, Section};
use std::fmt::Write as _;
use std::time::Instant;

fn render_section(name: &str, section: &Section, out: &mut String) {
    let _ = writeln!(out, "\n== {name} ==");
    if !section.rows.is_empty() {
        let _ = writeln!(
            out,
            "| 指标 | 边界 | 样本 | P50 µs | P95 µs | P99 µs | 最大 µs | 定义 | 备注 |"
        );
        for row in &section.rows {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                row.metric,
                row.boundary,
                row.stats.count,
                row.stats.p50_us,
                row.stats.p95_us,
                row.stats.p99_us,
                row.stats.max_us,
                row.definition,
                row.note
            );
        }
    }
    if !section.stages.is_empty() {
        let _ = writeln!(
            out,
            "| 阶段 | 负载 | 组数 | 样本合计 | P50 中位（各组范围）µs | P99 中位 µs | 备注 |"
        );
        for stage in &section.stages {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {}（{}–{}） | {} | {} |",
                stage.stage,
                stage.workload,
                stage.repeats,
                stage.stats.count,
                stage.p50_median_us,
                stage.p50_min_us,
                stage.p50_max_us,
                stage.p99_median_us,
                stage.note
            );
        }
    }
    if !section.completions.is_empty() {
        let _ = writeln!(
            out,
            "| 场景 | 计划 | 开始 | 请求 | 封口 | 派发 | 应用 | 正常结束 | 中止 | 停止时在途 | 跳期 | 合并 | 未完成原因 |"
        );
        for completion in &section.completions {
            let reasons = completion
                .reasons
                .iter()
                .map(|(reason, count)| format!("{reason}×{count}"))
                .collect::<Vec<_>>()
                .join("、");
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                completion.scenario,
                completion.planned,
                completion.started,
                completion.requests,
                completion.sealed,
                completion.dispatched,
                completion.applied,
                completion.finished,
                completion.aborted,
                completion.in_flight_at_stop,
                completion.skipped_periods,
                completion.coalesced,
                if reasons.is_empty() { "-".to_owned() } else { reasons }
            );
        }
    }
    for line in &section.slowest {
        let _ = writeln!(out, "最慢: {line}");
    }
    for note in &section.notes {
        let _ = writeln!(out, "注: {note}");
    }
    for (item, reason) in &section.untested {
        let _ = writeln!(out, "未测: {item} —— {reason}");
    }
    for load in &section.load {
        match load.cpu_percent {
            Some(value) => {
                let _ = writeln!(
                    out,
                    "负载: {} {} 整机 CPU {:.1}%（{}，自旋线程 {}）",
                    load.scenario, load.when, value, load.tier, load.spinners
                );
            }
            None => {
                let _ = writeln!(out, "负载: {} {} 未取到读数（{}）", load.scenario, load.when, load.tier);
            }
        }
    }
}

// Serialize after measurement, in the same order as the tables.
fn render_raw(name: &str, section: &Section, out: &mut String) {
    for row in &section.rows {
        let line = serde_json::json!({
            "section": name,
            "metric": row.metric,
            "boundary": row.boundary,
            "definition": row.definition,
            "note": row.note,
            "samples_us": row.samples,
        });
        writeln!(out, "{line}").expect("a raw sample row serializes");
    }
    for stage in &section.stages {
        let line = serde_json::json!({
            "section": name,
            "metric": stage.stage,
            "boundary": "stage",
            "definition": stage.workload,
            "note": stage.note,
            "samples_us": stage.samples,
            "group_sizes": stage.group_sizes,
        });
        writeln!(out, "{line}").expect("a raw stage row serializes");
    }
}

struct Args {
    opts: Options,
    out_path: Option<String>,
    raw_path: Option<String>,
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut opts = Options::default();
    let mut out_path: Option<String> = None;
    let mut raw_path: Option<String> = None;
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .filter(|s| !s.is_empty() && !s.starts_with("--"))
                .ok_or_else(|| format!("{arg} needs a value"))
        };
        match arg.as_str() {
            "--saturate" => opts.saturate = true,
            "--no-cross" => opts.cross_process = false,
            "--no-load" => opts.load = false,
            "--only" => opts.only = Some(value()?),
            "--out" => out_path = Some(value()?),
            "--raw" => raw_path = Some(value()?),
            "--smoke" => opts = Options::smoke(),
            flag => {
                let target = match flag {
                    "--samples" => &mut opts.samples,
                    "--long" => &mut opts.long_samples,
                    "--heavy" => &mut opts.heavy_samples,
                    "--repeats" => &mut opts.repeats,
                    "--stress" => &mut opts.stress_count,
                    "--stage-repeats" => &mut opts.stage_repeats,
                    _ => return Err(format!("unknown switch {flag}")),
                };
                let count = value()?
                    .parse::<usize>()
                    .map_err(|_| format!("invalid count for {flag}"))?;
                if count == 0 && flag != "--long" {
                    return Err(format!("{flag} must be positive"));
                }
                if count > isize::MAX as usize / size_of::<u64>() {
                    return Err(format!("{flag} is too large for the sample buffer"));
                }
                *target = count;
            }
        }
    }
    // The stress Trigger stores max_fires as u32. M2 reserves 16 extra fires.
    if u32::try_from(opts.stress_count).is_err() {
        return Err("--stress exceeds the Trigger fire limit".into());
    }
    let long = if opts.long_samples == 0 { opts.samples } else { opts.long_samples };
    if long > (u32::MAX - 16) as usize {
        return Err("the M2 workload exceeds the Trigger fire limit".into());
    }
    if out_path.is_some() && out_path == raw_path {
        return Err("--out and --raw need different paths".into());
    }
    Ok(Args { opts, out_path, raw_path })
}

fn usage_error(error: String) -> ! {
    eprintln!("bench_host: {error}");
    std::process::exit(2)
}

fn main() {
    let Args { opts, out_path, raw_path } = parse_args(std::env::args().skip(1))
        .unwrap_or_else(|error| usage_error(error));
    let started = Instant::now();
    let sections = perf::run_all(&opts);
    if sections.is_empty() {
        usage_error(format!("--only {:?} matched no section", opts.only.as_deref().unwrap_or("")));
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "参数: samples={} long={} heavy={} repeats={} stress={} stage_repeats={} saturate={} cross_process={} load={} only={:?}",
        opts.samples,
        opts.long_samples,
        opts.heavy_samples,
        opts.repeats,
        opts.stress_count,
        opts.stage_repeats,
        opts.saturate,
        opts.cross_process,
        opts.load,
        opts.only
    );
    for (name, section) in &sections {
        render_section(name, section, &mut out);
    }
    let _ = writeln!(out, "\n总用时 {:.1} s；{} 个 section", started.elapsed().as_secs_f64(), sections.len());
    print!("{out}");
    if let Some(path) = out_path {
        std::fs::write(&path, &out).unwrap_or_else(|error| panic!("cannot write {path}: {error}"));
        println!("输出已写入 {path}");
    }
    if let Some(path) = raw_path {
        let mut raw = String::new();
        for (name, section) in &sections {
            render_raw(name, section, &mut raw);
        }
        std::fs::write(&path, &raw).unwrap_or_else(|error| panic!("cannot write {path}: {error}"));
        println!("原始样本已写入 {path}");
    }
}

#[test]
fn counts_require_real_work_and_preserve_the_long_run_fallback() {
    let parse = |s: &str| parse_args(s.split_whitespace().map(String::from));
    for flag in ["--samples", "--long", "--heavy", "--repeats", "--stress", "--stage-repeats"] {
        assert!(parse(flag).is_err());
        for invalid in ["-1", "x", &usize::MAX.to_string()] {
            assert!(parse(&format!("{flag} {invalid}")).is_err());
        }
        assert_eq!(parse(&format!("{flag} 0")).is_ok(), flag == "--long");
    }
    for invalid in [
        "--only", "--out", "--raw", "--other", "--out same --raw same",
        "--out --raw", "--raw --only", "--only --no-cross",
        "--stress 4294967296", "--long 4294967280", "--samples 4294967280 --long 0",
    ] {
        assert!(parse(invalid).is_err(), "{invalid}");
    }
    let args = parse("--smoke --only stages --samples 129 --long 0 --stage-repeats 2").unwrap();
    assert_eq!(args.opts.only.as_deref(), Some("stages"));
    assert_eq!(args.opts.samples, 129);
    assert_eq!(args.opts.long_samples, 0);
    assert_eq!(args.opts.stage_repeats, 2);
}

#[test]
fn raw_rows_preserve_sample_order_and_stage_group_boundaries() {
    let mut section = Section::default();
    section.rows.push(perf::Row::new("metric", "host", "step", &[9, 3]).unwrap());
    section.stages.push(perf::StageRow {
        stage: "idle".into(),
        workload: "eight slots".into(),
        stats: perf::stats(&[5, 1, 2]).unwrap(),
        samples: vec![5, 1, 2],
        group_sizes: vec![2, 0, 1],
        repeats: 2,
        p50_median_us: 1,
        p50_min_us: 1,
        p50_max_us: 2,
        p99_median_us: 2,
        note: String::new(),
    });
    let mut out = String::new();
    render_raw("test", &section, &mut out);
    let rows: Vec<serde_json::Value> = out.lines().map(|s| serde_json::from_str(s).unwrap()).collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["samples_us"], serde_json::json!([9, 3]));
    assert!(rows[0].get("group_sizes").is_none());
    assert_eq!(rows[1]["metric"], "idle");
    assert_eq!(rows[1]["definition"], "eight slots");
    assert_eq!(rows[1]["samples_us"], serde_json::json!([5, 1, 2]));
    assert_eq!(rows[1]["group_sizes"], serde_json::json!([2, 0, 1]));
}
