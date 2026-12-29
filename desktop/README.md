# Synthetic desktop window

This [stdio device](../docs/ADAPTER-PROTOCOL.md) owns one in-memory window.
It never reads the screen, calls an OS input API, opens a browser or connects
to a network. The scene URL is a synthetic identity on the reserved `.invalid`
domain. The adapter takes no target URL, process ID or native window handle.

Run `npm run test:desktop` from the repository root with Node.js 24.
The same check runs under `npm test`. To run each part separately with
locked dependencies already available locally, use the following commands.

```sh
node --test desktop/adapter.test.mjs
cargo run --offline --locked --all-features --manifest-path kernel/Cargo.toml --example scoped_desktop
```

The [example](../kernel/examples/scoped_desktop.rs) runs a one-shot program
Trigger twice, each time with a fresh device process. Host refuses an
unsupported click before dispatch. The same program then moves the pointer,
holds Shift and the left button, and moves again. The example checks the
four applied receipts and the originating round's release receipt.

| Device command | What releases the inputs | Subsequent Host cleanup receipt |
| --- | --- | --- |
| `node desktop/adapter.mjs` | The program round ends | `["key:Shift","button:left"]` |
| `node desktop/adapter.mjs --blur-on-drag` | The synthetic window loses focus during the second move | `[]` |

For a stdio launcher pass the Node executable and script path as separate
arguments. Only this fixed example disables the Host's `UnidentifiedTarget`
rule because `HoldButton` uses click policy and the synthetic surface has no
DOM elements. Keep normal policy for other targets.

## Boundaries

- The window has ID 1 and a 640 × 400 CSS viewport at 1.5 device pixels per CSS
  pixel. Its physical origin is (−1024, 80). Moves accept fractional viewport
  coordinates, reject out-of-bounds positions and report the destination in
  synthetic screen pixels. `restore` returns the pointer to its prior position.
- A held move is one step of a drag. The optional blur happens **after** this
  step succeeds. It releases the window's inputs, increments the epoch and
  sends a foreground-false scene event before the move receipt. Input never
  follows another window. Restart the demo to regain focus.
- The adapter advertises `move`, `hold_button`, `hold_key`, `key_down` and
  `key_up`. It accepts left, middle and right buttons and a small set of named
  keys. It has no layout translation, object targeting, timed actions, atomic
  drag, capture, candidate listing or evaluation.
- Actions are single synchronous transitions. There is no adapter work queue
  for `cancel` to withdraw from. `release` reports only inputs actually lifted.
  `estop` clears held state and blocks further actions until process exit.
  Repeating `hello` cannot unlock the device.
