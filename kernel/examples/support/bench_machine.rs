//! Processor context for the assembly and stream drain reports.

#[cfg(target_os = "linux")]
fn cpu_description(info: &str, parallelism: Option<usize>) -> String {
    let mut model = None;
    let mut processors = 0;
    for (key, value) in info.lines().filter_map(|line| line.split_once(':')) {
        let value = value.trim();
        match key.trim() {
            "model name" if !value.is_empty() && model.is_none() => model = Some(value),
            "processor" if value.parse::<usize>().is_ok() => processors += 1,
            _ => {}
        }
    }
    // A container can see processors that its CPU quota does not let it use.
    let count = |n: Option<usize>| n.map_or_else(|| "?".to_owned(), |n| n.to_string());
    format!(
        "{}; {} logical processors in /proc/cpuinfo; available parallelism {}",
        model.unwrap_or("unknown cpu"),
        count((processors > 0).then_some(processors)),
        count(parallelism)
    )
}

pub fn machine() -> String {
    #[cfg(target_os = "linux")]
    let description = cpu_description(
        &std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default(),
        std::thread::available_parallelism().ok().map(|n| n.get()),
    );
    #[cfg(not(target_os = "linux"))]
    let description = {
        let cpu =
            std::env::var("PROCESSOR_IDENTIFIER").unwrap_or_else(|_| "unknown cpu".to_owned());
        let cores = std::env::var("NUMBER_OF_PROCESSORS").unwrap_or_else(|_| "?".to_owned());
        format!("{cpu}; {cores} logical processors")
    };
    format!(
        "{description}; {}-{}",
        std::env::consts::ARCH,
        std::env::consts::OS
    )
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::cpu_description;

    #[test]
    fn cpuinfo_and_container_parallelism_are_distinct() {
        let info =
            "processor\t: 0\nmodel name : Example CPU\n\nprocessor: 2\nmodel name: Example CPU\n";
        assert_eq!(
            cpu_description(info, Some(1)),
            "Example CPU; 2 logical processors in /proc/cpuinfo; available parallelism 1"
        );
    }

    #[test]
    fn incomplete_cpuinfo_does_not_invent_a_model_or_a_count() {
        assert_eq!(
            cpu_description("processor: n/a\nmodel name:\n", None),
            "unknown cpu; ? logical processors in /proc/cpuinfo; available parallelism ?"
        );
        assert!(cpu_description("", Some(3)).ends_with("available parallelism 3"));
    }
}
