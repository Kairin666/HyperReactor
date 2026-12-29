#!/usr/bin/env bash
# HyperReactor Linux portability verification.
#
# One command from the repository root (or anywhere):
#     bash scripts/verify-linux-portability.sh
#
# Needs: Linux x86_64, stable Rust, a C toolchain, pkg-config, libssl-dev
# (bundled SQLite / native-tls), Node.js and npm, procps (pgrep) and a mounted
# procfs. Debian/Ubuntu: sudo apt-get install -y build-essential pkg-config
# libssl-dev procps git
#
# No model key, account or paid endpoint is used. The first run needs access
# to the Cargo and npm registries.
#
# Optional browser leg: if /usr/bin/chromium is executable, the script also
# runs the system-Chromium adapter suite and seven host-process checks. If it
# is absent those checks are reported as skipped, never as passing.
#
# The branch's evidence was gathered on WSL2 Ubuntu 22.04.5 (Node 22.23.1).
# This script is the handoff for a clean Debian run; read its SKIPPED lines.

set -euo pipefail

# rustup installs cargo and rustc in ~/.cargo/bin, which non-login shells may not see.
if [[ -d "$HOME/.cargo/bin" ]]; then
  export PATH="$HOME/.cargo/bin:$PATH"
fi

cd "$(dirname "${BASH_SOURCE[0]}")/.."
ROOT=$PWD

say() { printf '\n== %s ==\n' "$*"; }

if [[ $(uname -s) != Linux ]]; then
  echo "This script checks Linux behavior and must run on Linux (uname -s=$(uname -s))." >&2
  exit 2
fi

say "step 0: environment and prerequisites"
git rev-parse --short=12 HEAD 2>/dev/null || true
uname -sr
if [[ -r /etc/os-release ]]; then
  # shellcheck disable=SC1091
  . /etc/os-release
  echo "${PRETTY_NAME:-unknown distribution}"
fi

missing=()
for tool in rustc cargo gcc node npm pgrep git; do
  command -v "$tool" >/dev/null 2>&1 || missing+=("$tool")
done
if (( ${#missing[@]} )); then
  echo "Missing required tools: ${missing[*]}" >&2
  echo "Debian/Ubuntu: sudo apt-get install -y build-essential pkg-config libssl-dev procps git" >&2
  echo "Install stable Rust and Node.js 24 (the documented runtime)." >&2
  exit 2
fi
[[ -r /proc/self/status ]] || { echo "procfs (/proc) is required by the W0 process checks." >&2; exit 2; }

rustc -V
cargo -V
node -v
npm -v
pgrep --version | head -n 1

if [[ $(node -e 'console.log(Number(process.versions.node.split(".")[0]))') -lt 24 ]]; then
  echo "WARN: Node.js 24 is the documented runtime; this host has $(node -v)." >&2
fi

say "step 1: cargo check, all features and all targets"
cargo check --locked --manifest-path kernel/Cargo.toml --all-features --all-targets

say "step 2: program routing and cutover on Linux (contract_slots)"
cargo test --locked --manifest-path kernel/Cargo.toml --all-features --test contract_slots

say "step 3: portable artifact hashing; managed worker tests stay Windows-gated (managed_lifecycle)"
cargo test --locked --manifest-path kernel/Cargo.toml --all-features --test managed_lifecycle

say "step 4: W7 program frames after the device scene is observed (w7_program_frames)"
cargo test --locked --manifest-path kernel/Cargo.toml --all-features --test w7_program_frames

say "step 5: change_watch admission checks synchronised with scripted frame replies"
cargo test --locked --manifest-path kernel/Cargo.toml --all-features --test change_watch saturated_shared_watcher_keeps_the_waiting_peer_ahead_of_newer_changes
cargo test --locked --manifest-path kernel/Cargo.toml --all-features --test change_watch a_waiting_change_coalesces_without_recharging_and_rechecks_burst_or_revoke

say "step 6: Unix local-page URL encoding and the adapter boundary"
cargo test --locked --manifest-path kernel/Cargo.toml --all-features --lib file_url
cargo test --locked --manifest-path kernel/Cargo.toml --all-features --test host_process local_page_url_preserves_unix_file_names_at_the_adapter_boundary

say "step 7: W0 host/adapter shutdown in private Linux process groups"
cargo test --locked --manifest-path kernel/Cargo.toml --all-features --test w0_process -- --test-threads=1

say "step 8: locked JavaScript dependencies and the default npm test suite"
npm ci --ignore-scripts --no-audit --no-fund
npm test

if [[ -x /usr/bin/chromium ]]; then
  say "step 9: system Chromium browser fixtures"
  HRT_TEST_SYSTEM_CHROMIUM=1 node --test browser/adapter-launch.test.mjs
  npm run test:adapter:linux
  npm run test:host-process:linux
else
  say "SKIPPED: /usr/bin/chromium is not executable"
  echo "The browser adapter and the seven Chromium host-process checks did not run."
  echo "Install system Chromium at /usr/bin/chromium and rerun to verify them."
fi

say "done"
echo "All non-skipped checks finished. SKIPPED lines, if any, are not passes."
