// A blank page in an isolated headless session. No screen or input calls.
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const adapter = fileURLToPath(new URL("./adapter.mjs", import.meta.url));
const channel = process.env.HRT_TEST_CHANNEL || "chrome";

function run(...extra) {
  return spawnSync(process.execPath, [
    adapter, "--headless", "--url", "about:blank", "--channel", channel, "--viewport", "native", ...extra,
  ], {
    input: '{"id":1,"type":"hello","protocol":"hyperreactor-adapter/1"}\n{"id":2,"type":"bye"}\n',
    // Allow startup and the adapter's own 30 s shutdown deadline to finish.
    encoding: "utf8", timeout: 90_000, windowsHide: true,
  });
}

test("native viewport refuses an explicit scale before startup", () => {
  const result = run("--device-scale-factor", "1");
  assert.equal(result.status, 2, result.stderr);
  assert.match(result.stderr, /--viewport native.*--device-scale-factor/);
  assert.equal(result.stdout, "");
});

for (const persistent of [false, true]) {
  test(`native viewport reports the actual scene with a ${persistent ? "persistent" : "temporary"} profile`, (t) => {
    const args = [];
    if (persistent) {
      const dir = mkdtempSync(join(tmpdir(), "hr-native-"));
      t.after(() => rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 }));
      args.push("--user-data-dir", dir);
    }
    const result = run(...args);
    assert.ifError(result.error);
    assert.equal(result.status, 0, result.stderr);
    const replies = result.stdout.trim().split("\n").map(line => JSON.parse(line));
    assert.equal(replies.find(m => m.id === 1)?.caps?.engine?.channel, channel);
    const scene = replies.find(m => m.type === "event" && m.kind === "scene");
    assert.equal(scene.url, "about:blank");
    assert.ok(scene.viewport.w > 0 && scene.viewport.h > 0 && scene.viewport.dpr > 0);
    assert.equal(replies.find(m => m.id === 2)?.type, "bye");
  });
}
