//! Submit-to-start latency of a warm resident pool against one thread per
//! task, on the same machine and in the same process.
//!
//! ```text
//! cargo run --offline --release --all-features --example bench_pool
//! cargo run --offline --release --all-features --example bench_pool -- --samples 40000 --workers 8 --load 4
//! ```
//!
//! Both methods run the same empty task, one at a time, and measure the time
//! from just before the submit call to the first instruction of the task body.
//! The two methods alternate in blocks, so neither of them owns the machine
//! state for the whole run.
//!
//! Three costs are reported per method: the latency distribution, the number
//! of threads created, and the CPU spent per task. The CPU comes in two
//! columns: what the submitting thread burns to get the task started (the
//! enqueue and wake of the pool, the thread creation of the other method), and
//! what the whole process burns per task, worker side included. The CPU of a
//! single fresh thread is not reported: the scheduler accounts it in quanta,
//! so a thread that lives for 100 µs reads either zero or a whole quantum.
use hyperreactor_kernel::pool::{CancelToken, Pool, PoolConfig, Ticket};
use std::{
    hint::black_box,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// How many samples one block of one method takes before the other method
/// runs.
const BLOCK: usize = 2_000;
/// Submits that are thrown away before the first measured block.
const WARMUP: usize = 4_000;
/// A hang bound for one sample.
const LONG: Duration = Duration::from_secs(30);

struct Args {
    samples: usize,
    workers: usize,
    load: usize,
}

fn parse_args(mut it: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut args = Args {
        samples: 20_000,
        workers: 4,
        load: 0,
    };
    while let Some(arg) = it.next() {
        let target = match arg.as_str() {
            "--samples" => &mut args.samples,
            "--workers" => &mut args.workers,
            "--load" => &mut args.load,
            other => return Err(format!("unknown argument {other}")),
        };
        *target = it
            .next()
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| format!("{arg} requires a non-negative integer"))?;
    }
    if args.samples == 0 || args.samples > isize::MAX as usize / size_of::<u64>() {
        return Err("--samples must be positive and fit in the latency vector".into());
    }
    if args.workers == 0 {
        return Err("--workers must be positive".into());
    }
    Ok(args)
}

#[test]
fn only_omitted_options_get_the_default_workload() {
    let parse = |args: &str| parse_args(args.split_whitespace().map(String::from));
    let defaults = parse("").unwrap();
    assert_eq!(
        (defaults.samples, defaults.workers, defaults.load),
        (20_000, 4, 0)
    );
    let custom = parse("--workers 1 --samples 2500 --load 0").unwrap();
    assert_eq!((custom.samples, custom.workers, custom.load), (2500, 1, 0));
    for input in [
        "--samples",
        "--samples 0",
        "--samples invalid",
        "--workers 0",
        "--workers --samples 1",
        "--load -1",
    ] {
        assert!(parse(input).is_err(), "{input}");
    }
    assert!(parse(&format!("--samples {}", usize::MAX)).is_err());
}

/// Interleave both methods on the same blocks, including the partial last one.
fn sample_blocks(samples: usize) -> impl Iterator<Item = usize> {
    (0..samples).step_by(BLOCK).map(move |start| (samples - start).min(BLOCK))
}

#[test]
fn sample_budget_includes_only_the_requested_tail() {
    for (requested, expected) in [
        (0, vec![]),
        (1, vec![1]),
        (BLOCK - 1, vec![BLOCK - 1]),
        (BLOCK, vec![BLOCK]),
        (BLOCK + 1, vec![BLOCK, 1]),
        (2 * BLOCK + 7, vec![BLOCK, BLOCK, 7]),
    ] {
        assert_eq!(sample_blocks(requested).collect::<Vec<_>>(), expected);
    }
}

/// What one task reports back.
struct Sample {
    at_start: Instant,
}

/// The task body of both methods: stamp the first instruction.
fn body(tx: mpsc::Sender<Sample>) {
    tx.send(Sample {
        at_start: Instant::now(),
    })
    .expect("the sample was dropped");
}

#[derive(Default)]
struct Accum {
    latency: Vec<u64>,
    caller_cpu_ns: u64,
    process_cpu_ns: u64,
    threads: u64,
}

impl Accum {
    fn push(&mut self, submitted: Instant, sample: Sample, caller_cpu_ns: u64) {
        self.latency
            .push(sample.at_start.saturating_duration_since(submitted).as_nanos() as u64);
        self.caller_cpu_ns += caller_cpu_ns;
    }

    fn report(&mut self, label: &str) {
        self.latency.sort_unstable();
        let samples = self.latency.len().max(1);
        println!(
            "{label:>18}  {:>8}  {:>8.3}  {:>8.3}  {:>8.3}  {:>9.3}  {:>8.3}",
            self.latency.len(),
            micros(percentile(&self.latency, 0.50)),
            micros(percentile(&self.latency, 0.95)),
            micros(percentile(&self.latency, 0.99)),
            micros(percentile(&self.latency, 1.0)),
            micros(self.latency.iter().sum::<u64>() / samples as u64),
        );
    }

    fn report_costs(&mut self, label: &str) {
        let samples = self.latency.len().max(1) as f64;
        println!(
            "{label:>18}  {:>16}  {:>20.0}  {:>20.0}",
            self.threads,
            self.caller_cpu_ns as f64 / samples,
            self.process_cpu_ns as f64 / samples,
        );
    }
}

/// Nearest-rank percentile of sorted nanosecond samples.
fn percentile(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let last = sorted.len() - 1;
    let index = ((last as f64) * p).round() as usize;
    sorted[index.min(last)]
}

fn micros(nanos: u64) -> f64 {
    nanos as f64 / 1e3
}

/// One pool sample: the submit-to-start latency, what the caller burned to
/// get the task started, and what a fresh thread burned to come up.
fn pool_sample(pool: &Pool) -> (Instant, Sample, u64) {
    let (tx, rx) = mpsc::channel();
    let caller_before = sys::thread_cpu();
    let submitted = Instant::now();
    let ticket: Ticket = pool
        .submit_short(move |_| body(tx), CancelToken::new())
        .expect("the warm pool refused a task");
    let sample = rx.recv_timeout(LONG).expect("the task never started");
    let caller_cpu_ns = sys::thread_cpu().saturating_sub(caller_before);
    pool.wait(ticket, LONG).expect("the pool lost the ticket");
    (submitted, sample, caller_cpu_ns)
}

fn thread_sample() -> (Instant, Sample, u64) {
    let (tx, rx) = mpsc::channel();
    let caller_before = sys::thread_cpu();
    let submitted = Instant::now();
    let handle = thread::Builder::new()
        .name("hr-bench-task".to_owned())
        .spawn(move || body(tx))
        .expect("the task thread could not be started");
    let sample = rx.recv_timeout(LONG).expect("the task never started");
    let caller_cpu_ns = sys::thread_cpu().saturating_sub(caller_before);
    handle.join().expect("the task panicked");
    (submitted, sample, caller_cpu_ns)
}

#[path = "support/bench_cpu.rs"]
mod bench_cpu;

#[cfg(target_os = "linux")]
mod sys {
    pub use super::bench_cpu::{process_cpu, system_busy};
    use rustix::time::{ClockId, clock_gettime};
    use std::time::Duration;

    pub fn thread_cpu() -> u64 {
        let time: Duration = clock_gettime(ClockId::ThreadCPUTime)
            .try_into()
            .expect("valid thread CPU time");
        time.as_nanos().try_into().expect("thread CPU time fits in u64")
    }

    #[test]
    fn linux_benchmark_reads_both_cpu_clocks() {
        let process_before = process_cpu();
        let thread_before = thread_cpu();
        for i in 0..100_000 {
            std::hint::black_box(i);
        }
        assert!(thread_cpu() > thread_before);
        assert!(process_cpu() > process_before);
    }
}

#[cfg(windows)]
mod sys {
    use std::{ffi::c_void, time::Duration};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThread() -> *mut c_void;
        fn GetCurrentProcess() -> *mut c_void;
        fn GetThreadTimes(
            thread: *mut c_void,
            creation: *mut u64,
            exit: *mut u64,
            kernel: *mut u64,
            user: *mut u64,
        ) -> i32;
        fn GetProcessTimes(
            process: *mut c_void,
            creation: *mut u64,
            exit: *mut u64,
            kernel: *mut u64,
            user: *mut u64,
        ) -> i32;
        fn GetSystemTimes(idle: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
    }

    /// FILETIME values are 100 nanosecond units.
    fn ticks(value: u64) -> Duration {
        Duration::from_nanos(value.saturating_mul(100))
    }

    /// Kernel plus user time of the calling thread, in nanoseconds.
    pub fn thread_cpu() -> u64 {
        let (mut creation, mut exit, mut kernel, mut user) = (0u64, 0u64, 0u64, 0u64);
        // SAFETY: the pseudo-handle of the current thread needs no closing and
        // every out parameter is valid for the duration of the call.
        let ok = unsafe {
            GetThreadTimes(
                GetCurrentThread(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        };
        assert_ne!(ok, 0, "bench_pool: GetThreadTimes failed");
        (ticks(kernel) + ticks(user)).as_nanos() as u64
    }

    /// Kernel plus user time of this process.
    pub fn process_cpu() -> Duration {
        let (mut creation, mut exit, mut kernel, mut user) = (0u64, 0u64, 0u64, 0u64);
        // SAFETY: the pseudo-handle of this process needs no closing and every
        // out parameter is valid for the duration of the call.
        let ok = unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        };
        assert_ne!(ok, 0, "bench_pool: GetProcessTimes failed");
        ticks(kernel) + ticks(user)
    }

    /// Busy and total time of the whole machine.
    pub fn system_busy() -> super::bench_cpu::Counters {
        let (mut idle, mut kernel, mut user) = (0u64, 0u64, 0u64);
        // SAFETY: every out parameter is valid for the duration of the call.
        let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
        assert_ne!(ok, 0, "bench_pool: GetSystemTimes failed");
        Some((kernel.saturating_sub(idle) + user, kernel + user))
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod sys {
    use std::time::Duration;

    /// No CPU clock implementation for this platform.
    pub fn thread_cpu() -> u64 {
        0
    }

    pub fn process_cpu() -> Duration {
        Duration::ZERO
    }

    pub fn system_busy() -> super::bench_cpu::Counters {
        None
    }
}

fn main() {
    let args = parse_args(std::env::args().skip(1)).unwrap_or_else(|error| {
        eprintln!("bench_pool: {error}");
        std::process::exit(2);
    });
    let processors = thread::available_parallelism().map_or(0, |n| n.get());
    println!(
        "bench_pool: {processors} available processors, {} short workers, {} busy load threads",
        args.workers, args.load
    );

    let stop = Arc::new(AtomicBool::new(false));
    let load: Vec<_> = (0..args.load)
        .map(|_| {
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let mut x = 1u64;
                while !stop.load(Ordering::Relaxed) {
                    x = x
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1_442_695_040_888_963_407);
                    black_box(x);
                }
            })
        })
        .collect();

    let pool = Pool::new(PoolConfig {
        short_workers: args.workers,
        short_queue: 1_024,
        long_workers: 1,
        shutdown_grace: Duration::from_secs(2),
    })
    .expect("pool");
    for _ in 0..WARMUP {
        pool_sample(&pool);
    }

    let before = sys::system_busy();
    let wall_before = Instant::now();
    let mut pool_acc = Accum::default();
    let mut thread_acc = Accum::default();
    for count in sample_blocks(args.samples) {
        let cpu = sys::process_cpu();
        for _ in 0..count {
            let (submitted, sample, caller_cpu_ns) = pool_sample(&pool);
            pool_acc.push(submitted, sample, caller_cpu_ns);
        }
        pool_acc.process_cpu_ns += sys::process_cpu().saturating_sub(cpu).as_nanos() as u64;

        let cpu = sys::process_cpu();
        for _ in 0..count {
            let (submitted, sample, caller_cpu_ns) = thread_sample();
            thread_acc.push(submitted, sample, caller_cpu_ns);
        }
        thread_acc.process_cpu_ns += sys::process_cpu().saturating_sub(cpu).as_nanos() as u64;
        thread_acc.threads += count as u64;
    }
    let wall = wall_before.elapsed();
    let after = sys::system_busy();

    let metrics = pool.metrics();
    pool_acc.threads = metrics.threads_created;
    stop.store(true, Ordering::Relaxed);
    for thread in load {
        thread.join().expect("a load thread panicked");
    }
    pool.shutdown();

    println!("\nsubmit to the first instruction of the task, µs");
    println!(
        "             method    samples       p50       p95       p99       max      mean"
    );
    pool_acc.report("resident pool");
    thread_acc.report("thread per task");

    println!("\nthreads and CPU per task, ns");
    println!(
        "             method  threads created   caller CPU / task   process CPU / task"
    );
    pool_acc.report_costs("resident pool");
    thread_acc.report_costs("thread per task");

    println!(
        "\npool metrics: {} threads created, {} submitted, {} started, {} finished, queue high water {}, queue wait max {:.3} µs",
        metrics.threads_created,
        metrics.submitted,
        metrics.started,
        metrics.finished,
        metrics.queue_high_water,
        micros(metrics.queue_wait_max_ns),
    );
    println!("wall {:.2} s", wall.as_secs_f64());
    bench_cpu::report_busy(before, after);
}
