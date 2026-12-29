// A private, synthetic window. No OS input, screen reads or browser APIs.
import { createInterface } from "node:readline";

const protocol = "hyperreactor-adapter/1";
const ops = ["move", "hold_button", "hold_key", "key_down", "key_up"];
const buttons = ["left", "middle", "right"];
const keys = new Set([
  ..."ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789", "Shift", "Control", "Alt", "Meta",
  "Enter", "Escape", "Space", "Tab", "Backspace", "ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown",
]);
const origin = process.hrtime.bigint();
const now = () => Number(process.hrtime.bigint() - origin);

// The window owns its input state. Changing focus never retargets the session.
export class SyntheticWindow {
  id = 1;
  viewport = { w: 640, h: 400, dpr: 1.5 };
  origin = { x: -1024, y: 80 };
  pointer = { ...this.origin };
  keys = new Set();
  buttons = new Set();

  move(at, restore) {
    const { w, h, dpr } = this.viewport;
    if (!Number.isFinite(at?.x) || !Number.isFinite(at?.y)) return { code: "invalid_request" };
    if (at.x < 0 || at.y < 0 || at.x >= w || at.y >= h) return { code: "out_of_viewport" };
    // Match the Host's whole-pixel viewport. When a dimension rounds down,
    // the first outside device pixel can still lie inside the CSS rectangle.
    const width = Math.round(w * dpr);
    const height = Math.round(h * dpr);
    if (at.x >= width / dpr || at.y >= height / dpr) return { code: "out_of_viewport" };
    const x = this.origin.x + Math.min(Math.round(at.x * dpr), width - 1);
    const y = this.origin.y + Math.min(Math.round(at.y * dpr), height - 1);
    const previous = this.pointer;
    this.pointer = { x, y };
    if (restore) this.pointer = previous;
    return { detail: `pointer=${x},${y}` };
  }

  apply({ op, at, text, restore }) {
    if (op === "move") return this.move(at, restore);
    const button = op === "hold_button";
    if (button ? !buttons.includes(text) : !keys.has(text)) return { code: "invalid_request" };
    const held = button ? this.buttons : this.keys;
    if (op === "key_up") return held.delete(text) ? {} : { code: "not_pressed" };
    if (held.has(text)) return { code: "already_pressed" };
    held.add(text);
    return {};
  }

  release({ keys, buttons } = {}) {
    const released = [];
    for (const [kind, held, selected] of [["key", this.keys, keys], ["button", this.buttons, buttons]]) {
      for (const name of selected ?? held) {
        if (held.delete(name)) released.push(`${kind}:${name}`);
      }
    }
    return released;
  }
}

export function adapter(target, write, { blurOnDrag = false } = {}) {
  let ready = false;
  let stopped = false;
  let foreground = true;
  let epoch = 1;
  const scene = () => ({
    epoch, revision: epoch, foreground, visible: true, viewport: target.viewport,
    url: "https://synthetic.invalid/window/1", title: "Synthetic desktop",
  });
  function focus(active) {
    if (active === foreground) return;
    if (!active) target.release();
    foreground = active;
    epoch++;
    write({ type: "event", kind: "scene", ...scene() });
  }

  // These operations are synchronous and single-step. There is no queued work
  // or timer that could re-press an input after release, focus loss or stop.
  function act(msg) {
    if (stopped) return { code: "estop" };
    if (!ready) return { code: "protocol" };
    if (!ops.includes(msg.op)) return { code: "unsupported_op" };
    if (msg.window != null && msg.window !== target.id) return { code: "wrong_window" };
    if (msg.epoch !== epoch) return { code: "epoch_mismatch" };
    if (msg.revision != null && msg.revision !== epoch) return { code: "revision_mismatch" };
    if (!foreground) return { code: "not_foreground" };
    if (msg.ttl_ms != null && (!Number.isSafeInteger(msg.ttl_ms) || msg.ttl_ms <= 0)) {
      return { code: "expired" };
    }
    if (msg.object_id != null || (msg.restore != null && typeof msg.restore !== "boolean")) {
      return { code: "invalid_request" };
    }
    const result = target.apply(msg);
    if (!result.code && blurOnDrag && msg.op === "move" && target.buttons.size) focus(false);
    return result;
  }

  function receive(msg) {
    if (msg?.type === "estop") {
      stopped = true;
      const released = target.release();
      write({ type: "log", level: "warn", msg: `estop: released ${released.length} inputs` });
      return;
    }
    if (!Number.isSafeInteger(msg?.id) || msg.id < 1) {
      write({ type: "log", level: "warn", msg: "invalid request id" });
      return;
    }
    const reply = data => write({ type: msg.type, id: msg.id, ...data });
    const fail = code => reply({ error: { code, message: code } });
    switch (msg.type) {
      case "hello":
        ready = msg.protocol === protocol;
        if (!ready) return fail("protocol");
        return reply({ clock_ns: now(), caps: {
          protocol, device: "synthetic-desktop", version: "1", ops, formats: [], scales: [], events: ["scene"],
        } });
      case "scene": return reply(scene());
      case "act": {
        const started_ns = now();
        const { code, detail } = act(msg);
        return reply({
          status: code ? "rejected" : "applied", code, detail: detail ?? code ?? msg.op,
          started_ns, finished_ns: code ? started_ns : now(),
        });
      }
      case "release":
        for (const items of [msg.keys, msg.buttons]) {
          if (items != null && (!Array.isArray(items) || items.some(s => typeof s !== "string"))) {
            return fail("invalid_request");
          }
        }
        return reply({ released: target.release(msg) });
      case "cancel": return reply({ cancelled: [] });
      case "bye":
        target.release();
        return reply({});
      case "capture": case "candidates": case "eval": return fail("unsupported_op");
      default: write({ type: "log", level: "warn", msg: "unknown request type" });
    }
  }
  return { receive, focus };
}

if (import.meta.main) {
  const args = process.argv.slice(2);
  if (args.length && (args.length !== 1 || args[0] !== "--blur-on-drag")) {
    throw new Error("usage: node desktop/adapter.mjs [--blur-on-drag]");
  }
  const target = new SyntheticWindow();
  const write = value => process.stdout.write(JSON.stringify(value) + "\n");
  const device = adapter(target, write, { blurOnDrag: args.length === 1 });
  const input = createInterface({ input: process.stdin, crlfDelay: Infinity });
  try {
    for await (const line of input) {
      let message;
      try { message = JSON.parse(line); }
      catch {
        write({ type: "log", level: "warn", msg: "malformed JSON" });
        continue;
      }
      device.receive(message);
      if (message?.type === "bye") break;
    }
  } finally {
    target.release();
  }
}
