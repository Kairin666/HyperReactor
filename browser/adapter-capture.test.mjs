// Exercise the adapter's actual clip selection without starting a browser.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { runInNewContext } from "node:vm";

const source = readFileSync(new URL("./adapter.mjs", import.meta.url), "utf8")
  .replace(/^import .*$/gm, "")
  .replace(/^main\(\)\.catch\([\s\S]*$/m, `
    syncScene = async () => {};
    scene.viewport = surface;
    scene.mapped = true;
    page = { screenshot };
    capture;
  `);

for (const [dpr, start, span, clipSize, pixels] of [
  [1.08, 40, 80, 81, 87],  // 86 pixels only reach CSS column 118.
  [1.33, 40, 80, 80, 106], // 108 would include the next CSS column.
  [2.33, 40, 80, 80, 186], // 189 would exceed the Host's far edge by two.
  [0.8, 3, 3, 4, 3],       // Keep subunit device-grid coverage.
]) {
  test(`device clip covers the last CSS column and row at DPR ${dpr}`, async () => {
    const capture = runInNewContext(source, {
      AbortController, process: { hrtime: { bigint: () => 0n } },
      parseArgs: () => ({ values: { url: "about:blank" } }),
      surface: { w: 640, h: 480, dpr },
      screenshot: async ({ clip }) => {
        assert.deepEqual([clip.width, clip.height], [clipSize, clipSize]);
        // Supply only the PNG header fields read by imageSize.
        const bytes = Buffer.alloc(25);
        bytes.set([0x89, 0x50]);
        bytes.writeUInt32BE(Math.round(clip.width * dpr), 16);
        bytes.writeUInt32BE(Math.round(clip.height * dpr), 20);
        return bytes;
      },
    });
    const roi = { x: start, y: start, width: span, height: span };
    const { geometry } = await capture({ roi, scale: "device", format: "png" });
    assert.deepEqual([geometry.width, geometry.height], [pixels, pixels]);
    const end = geometry.origin_dev.x + geometry.width;
    assert.ok(Math.abs(end - Math.round((start + span) * dpr)) <= 1);
    assert.equal(Math.floor((end - 0.5) / dpr), start + span - 1);
  });
}
