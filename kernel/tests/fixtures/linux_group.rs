//! Keep fixture checks scoped to the host launched by this test. The group
//! survives a leader's exit as long as any other member is still running.
use std::os::unix::process::CommandExt;
use std::process::Command;

pub fn isolate(command: &mut Command) {
    command.process_group(0);
}

pub fn members(host_pid: u32) -> Vec<u32> {
    // Zero selects the caller's group. Only query the private fixture group.
    assert_ne!(host_pid, 0);
    let output = Command::new("pgrep")
        .args(["--pgroup", &host_pid.to_string()])
        .output()
        .expect("Linux process checks require pgrep (procps)");
    if output.status.code() == Some(1) && output.stderr.is_empty() && output.stdout.is_empty() {
        return Vec::new(); // pgrep found no members
    }
    assert!(
        output.status.success(),
        "pgrep failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    std::str::from_utf8(&output.stdout)
        .expect("pgrep output")
        .lines()
        .map(|line| line.parse().expect("numeric process id"))
        .collect()
}
