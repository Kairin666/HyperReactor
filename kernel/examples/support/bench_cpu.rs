//! CPU counters shared by the pool and wait benchmarks.

pub use hyperreactor_kernel::host::testing::machine_cpu::Counters;
use hyperreactor_kernel::host::testing::machine_cpu::busy_percent;
#[cfg(target_os = "linux")]
pub use hyperreactor_kernel::host::testing::machine_cpu::system_busy;
#[cfg(target_os = "linux")]
use rustix::time::{ClockId, clock_gettime};
#[cfg(target_os = "linux")]
use std::time::Duration;

#[cfg(target_os = "linux")]
pub fn process_cpu() -> Duration {
    clock_gettime(ClockId::ProcessCPUTime)
        .try_into()
        .expect("valid process CPU time")
}

pub fn report_busy(before: Counters, after: Counters) {
    match busy_percent(before, after) {
        Some(percent) => println!(
            "machine busy {percent:.1} % over the measurement (whole system, other processes included)"
        ),
        None => println!("machine busy unavailable"),
    }
}
