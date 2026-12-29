//! Whole-system CPU counters for the host, pool and wait benchmarks.

/// Only ratios of differences are used. Linux reports USER_HZ ticks and
/// Windows reports 100 ns units. Do not mix samples across platforms.
pub type Counters = Option<(u64, u64)>;

/// Aggregate busy and total CPU ticks from the Linux kernel.
#[cfg(target_os = "linux")]
pub fn system_busy() -> Counters {
    parse_stat(&std::fs::read_to_string("/proc/stat").ok()?)
}

#[cfg(target_os = "linux")]
fn parse_stat(stat: &str) -> Counters {
    let mut fields = stat.lines().next()?.split_ascii_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    // user, nice, system, idle, iowait, irq, softirq, steal. Guest time
    // already contributes to user and nice. Steal is not time executing.
    let mut ticks = [0u64; 8];
    for tick in &mut ticks {
        *tick = fields.next()?.parse().ok()?;
    }
    let total = ticks.iter().try_fold(0u64, |a, &b| a.checked_add(b))?;
    let [user, nice, system, _, _, irq, softirq, _] = ticks;
    Some((user + nice + system + irq + softirq, total))
}

/// Utilization across two readings from the same machine.
pub fn busy_percent(before: Counters, after: Counters) -> Option<f64> {
    let (busy0, total0) = before?;
    let (busy1, total1) = after?;
    let busy = busy1.checked_sub(busy0)?;
    let total = total1.checked_sub(total0)?;
    (total > 0 && busy <= total).then(|| busy as f64 * 100.0 / total as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn aggregate_excludes_wait_and_steal_from_work_and_counts_guest_once() {
        let stat = "cpu  40 10 20 100 15 3 2 10 7 4\ncpu0  1 2 3 4 5 6 7 8\n";
        assert_eq!(parse_stat(stat), Some((75, 200)));
        assert_eq!(parse_stat("cpu0 1 2 3 4 5 6 7 8"), None);
        assert_eq!(parse_stat("cpu 1 2 3"), None);
        assert_eq!(parse_stat("cpu 1 2 3 x 5 6 7 8"), None);
        assert_eq!(parse_stat("cpu 18446744073709551615 1 0 0 0 0 0 0"), None);
    }

    #[test]
    fn utilization_requires_a_valid_interval_and_preserves_real_idle_time() {
        let start = Some((10, 20));
        assert_eq!(busy_percent(start, Some((15, 40))), Some(25.0));
        assert_eq!(busy_percent(start, Some((10, 40))), Some(0.0));
        assert_eq!(busy_percent(None, start), None);
        assert_eq!(busy_percent(start, None), None);
        assert_eq!(busy_percent(start, start), None);
        assert_eq!(busy_percent(start, Some((9, 30))), None);
        assert_eq!(busy_percent(start, Some((16, 25))), None);
    }
}
