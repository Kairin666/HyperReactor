import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { runInNewContext } from "node:vm";

const page = readFileSync(new URL("./panel.html", import.meta.url), "utf8");
const script = page.match(/<script id="hrt-core">([\s\S]*?)<\/script>/)[1];
const panel = runInNewContext(script + "\napi", {});

test("trigger filters use current metadata only in raw mode and escape it", () => {
  const trigger = { kernel: 1, slot: 3, generation: 2 };
  const state = panel.project([{
    kind: "trigger.created", seq: 1, at_us: 1, trigger,
    data: { group: "Patrol", labels: ["<vision>"] },
  }]);
  const render = (filter, raw) =>
    panel.renderTriggers(panel.summary(state, 0), { filter, raw });
  assert.match(render("t4.2", false), /T4\.2/);
  assert.doesNotMatch(render("", false), /Patrol|vision/);
  assert.doesNotMatch(render("patrol", false), /T4\.2/);
  assert.match(render("patrol", true), /T4\.2/);
  assert.match(render("vision", true), /&lt;vision&gt;/);
  assert.doesNotMatch(render("", true), /<vision>/);
  panel.applyEvent(state, {
    kind: "trigger.config_changed", seq: 2, at_us: 2, trigger,
    data: { changes: [
      { path: "identity.group", after: null },
      { path: "identity.labels", after: ["new"] },
    ] },
  });
  assert.doesNotMatch(render("vision", true), /T4\.2/);
  assert.doesNotMatch(render("patrol", true), /T4\.2/);
  assert.match(render("new", true), /T4\.2/);
});

test("frame rates use each feed's capture span and sum across feeds", () => {
  // Capture events from kernel/tests/obs.rs::fixture, in microseconds.
  const events = [
    [1_100_000, "screen"],
    [1_150_000, "cursor"],
    [1_200_000, "screen"],
    [1_300_000, "screen"],
    [1_350_000, "cursor"],
    [1_400_000, "screen"],
    [1_500_000, "screen"],
    [1_550_000, "cursor"],
  ].map(([at_us, feed], index) => ({
    kind: "frame.captured", seq: index + 1, at_us, data: { feed },
  }));
  const { frames } = panel.summary(panel.project(events), 0);
  const rates = Object.fromEntries(frames.feeds.map(f => [f.feed, f.actual_fps]));
  assert.deepEqual(rates, { screen: 10, cursor: 5 });
  assert.equal(frames.actual_fps, 15);
});

test("a single capture or coincident captures contribute zero fps", () => {
  const events = ["screen", "cursor", "cursor"].map((feed, index) => ({
    kind: "frame.captured", seq: index + 1, at_us: 1_000_000, data: { feed },
  }));
  const { frames } = panel.summary(panel.project(events), 0);
  assert.equal(frames.feeds.length, 2);
  for (const feed of frames.feeds) assert.equal(feed.actual_fps, 0);
  assert.equal(frames.actual_fps, 0);
});
