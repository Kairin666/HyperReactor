// Run the adapter against synthetic Playwright and CDP events, without a browser.
import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { runInNewContext } from "node:vm";

const source = readFileSync(new URL("./adapter.mjs", import.meta.url), "utf8").replace(/^import .*$/gm, "");
const settle = () => new Promise(resolve => setImmediate(resolve));

async function fixture(t) {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const cdp = new EventEmitter();
  const page = new EventEmitter();
  const lines = new EventEmitter();
  const wire = [];
  let contextId = 0;
  const signal = (kind, payload, id = contextId) => cdp.emit("Runtime.bindingCalled", {
    name: "__hrIsolatedSignal", executionContextId: id, payload: JSON.stringify({ kind, payload, url: scene.url }),
  });
  const click = (x, id) => signal("user_input", { input: "pointerdown", button: 0, x, y: 10 }, id);
  function reload() {
    page.emit("framenavigated", page);
    cdp.emit("Runtime.executionContextCreated", {
      context: { name: "hr-isolated", id: ++contextId, auxData: { frameId: "main" } },
    });
    signal("document");
  }
  const scene = { url: "about:blank", title: "test", w: 800, h: 600, dpr: 1, domEpoch: 0, visible: true, mapped: true };
  cdp.read = () => scene;
  cdp.send = async (op, args) => {
    if (op === "Page.getFrameTree") return { frameTree: { frame: { id: "main" } } };
    if (op === "Page.addScriptToEvaluateOnNewDocument") cdp.init = args.source;
    if (op === "Runtime.evaluate") return { result: { value: await cdp.read() } };
  };
  page.url = () => "about:blank";
  page.mainFrame = () => page;
  page.goto = reload;
  const browser = new EventEmitter();
  browser.newContext = async () => ({ newPage: async () => page, newCDPSession: async () => cdp });
  browser.version = () => "test";
  browser.newBrowserCDPSession = async () => ({ send: async () => ({}), detach: async () => {} });
  const process = new EventEmitter();
  process.hrtime = { bigint: () => BigInt(cdp.now ?? 0) };
  process.stdout = { write: line => wire.push(JSON.parse(line)) };
  runInNewContext(source, {
    chromium: { launch: async () => browser }, process, AbortController,
    parseArgs: () => ({ values: { url: page.url() } }), createInterface: () => lines,
    setTimeout, clearTimeout, setInterval: () => ({ unref() {} }),
  });
  await settle();
  const trace = () => wire.filter(m => m.type === "event").map(m => [m.kind, m.epoch, m.revision, m.x]);
  assert.deepEqual(trace(), [["scene", 1, 1, undefined], ["navigation", 1, 1, undefined]]);
  wire.length = 0;
  let id = 0;
  async function request(type, body = {}) {
    lines.emit("line", JSON.stringify({ id: ++id, type, ...body }));
    await settle();
    return wire.find(message => message.id === id);
  }
  return { cdp, click, page, reload, request, scene, signal, trace, wire };
}

test("input waits for the reloaded scene and navigation, then stays synchronous", async t => {
  const { click, reload, trace } = await fixture(t);
  reload();
  click(1);
  click(2);
  assert.deepEqual(trace(), []);
  await settle();
  click(3);
  assert.deepEqual(trace(), [
    ["scene", 2, 2, undefined], ["navigation", 2, 2, undefined],
    ["user_input", 2, 2, 1], ["user_input", 2, 2, 2], ["user_input", 2, 2, 3],
  ]);
});

test("a superseded read and a late binding cannot move clicks between documents", async t => {
  const { cdp, click, reload, scene, trace } = await fixture(t);
  const delayed = Promise.withResolvers();
  cdp.read = () => delayed.promise;
  reload();
  click(1);
  await settle();
  reload();
  click(2, 2); // Previous context has not yet emitted its destroyed notification.
  click(3);
  cdp.read = () => scene;
  delayed.resolve({ ...scene, title: "superseded" });
  await settle();
  assert.deepEqual(trace(), [
    ["scene", 2, 2, undefined], ["navigation", 2, 2, undefined], ["user_input", 2, 2, 3],
  ]);
});

test("a document arriving ahead of its frame URL cannot post input under the preceding URL", async t => {
  const { cdp, click, page, reload, scene, signal, trace, wire } = await fixture(t);
  page.url = () => "about:blank#previous";
  reload();
  cdp.emit("Runtime.executionContextCreated", {
    context: { name: "hr-isolated", id: 3, auxData: { frameId: "main" } },
  });
  scene.url = "about:blank#newest";
  signal("document", null, 3);
  click(77, 3);
  await settle();
  assert.deepEqual(trace(), []);
  page.url = () => scene.url;
  page.emit("framenavigated", page);
  click(78, 3);
  await settle();
  assert.deepEqual(trace(), [
    ["scene", 2, 2, undefined], ["navigation", 2, 2, undefined], ["user_input", 2, 2, 78],
  ]);
  assert.deepEqual(wire.filter(m => m.type === "event").map(m => m.url), [scene.url, scene.url, undefined]);
});

test("input after a same-document URL change never uses the previous scene", async t => {
  const { click, page, scene, trace } = await fixture(t);
  scene.url += "#next";
  click(1);
  page.url = () => scene.url;
  page.emit("framenavigated", page);
  click(2);
  await settle();
  assert.deepEqual(trace(), [
    ["scene", 2, 2, undefined], ["navigation", 2, 2, undefined], ["user_input", 2, 2, 2],
  ]);
});

function isolatedWorld(cdp, notify) {
  const listeners = {};
  const messages = [];
  const world = {
    document: { URL: "about:blank", title: "test", hasFocus: () => false, visibilityState: "visible", addEventListener() {} },
    innerWidth: 800, innerHeight: 600, devicePixelRatio: 1, setTimeout,
    visualViewport: {
      width: 784, height: 584, scale: 1, offsetLeft: 0, offsetTop: 0, pageTop: 100,
      addEventListener: (name, fn) => { listeners[name] = fn; },
    },
    MutationObserver: class { observe() {} },
    addEventListener: (name, fn) => { listeners[name] = fn; },
    __hrIsolatedSignal: line => {
      const message = JSON.parse(line);
      messages.push(message);
      if (message.kind === "scene") notify?.(message.kind, message.payload);
    },
  };
  world.top = world;
  runInNewContext(cdp.init, world);
  return { world, listeners, messages };
}

test("the isolated script samples the URL at both input and scene observation", async t => {
  const { cdp } = await fixture(t);
  const { world, listeners, messages } = isolatedWorld(cdp);
  world.document.URL = "about:blank#first";
  listeners.pointerdown({ isTrusted: true });
  world.document.URL = "about:blank#second";
  assert.equal(messages.at(-1).url, "about:blank#first");
  assert.equal(world.__hrReadScene().url, "about:blank#second");
});

test("pinch, visual offsets and empty viewports invalidate geometry without blocking release", async t => {
  const { cdp, page, request } = await fixture(t);
  const { world } = isolatedWorld(cdp);
  cdp.read = world.__hrReadScene;
  const visual = world.visualViewport;
  const actions = [];
  page.mouse = { move: () => actions.push("move"), down: () => actions.push("down"), up: () => actions.push("up") };
  page.screenshot = page.evaluateHandle = () => actions.push("read");
  const move = epoch => request("act", { op: "move", epoch, at: { x: 750, y: 550 } });
  assert.equal((await move(1)).status, "applied"); // scrollbars and ordinary scrolling
  assert.equal((await request("act", { op: "hold_button", epoch: 1, text: "left" })).status, "applied");
  Object.assign(visual, { scale: 2, width: 400, height: 300 });
  assert.equal((await move(1)).code, "epoch_mismatch");
  const invalid = await request("scene");
  assert.equal(invalid.visible, false);
  assert.equal((await move(invalid.epoch)).code, "out_of_viewport");
  assert.equal((await request("act", { op: "click", object_id: 1, epoch: invalid.epoch })).code, "out_of_viewport");
  assert.equal((await request("act", { op: "hold_button", text: "left", epoch: invalid.epoch })).code, "out_of_viewport");
  for (const type of ["capture", "candidates"]) {
    assert.equal((await request(type)).error.code, "roi_outside_viewport");
  }
  assert.deepEqual((await request("release")).released, ["button:left"]);
  Object.assign(visual, { scale: 1, offsetLeft: 10 });
  assert.equal((await request("scene")).visible, false);
  Object.assign(visual, { offsetLeft: 0, height: 0 });
  assert.equal((await request("scene")).visible, false);
  visual.height = 300;
  world.innerWidth = 0;
  assert.equal((await request("scene")).visible, false);
  Object.assign(world, { innerWidth: 400, innerHeight: 300, devicePixelRatio: 2 });
  const restored = await request("scene");
  assert.equal(restored.visible, true);
  assert.deepEqual(restored.viewport, { w: 400, h: 300, dpr: 2 });
  assert.equal((await move(invalid.epoch)).code, "epoch_mismatch");
  assert.equal((await request("act", { op: "move", epoch: restored.epoch, at: { x: 399, y: 299 } })).status, "applied");
  assert.deepEqual(actions, ["move", "down", "up", "move"]);
});

test("visual scrolling announces loss and recovery without a poll or ordinary scroll noise", async t => {
  const { cdp, click, request, signal, wire } = await fixture(t);
  const { world, listeners, messages } = isolatedWorld(cdp, signal);
  cdp.read = world.__hrReadScene;
  await request("scene");
  for (const offset of [0, 10, 20, 0]) {
    world.visualViewport.pageTop += 30;
    world.visualViewport.offsetTop = offset;
    listeners.scroll();
    listeners.pointerdown({ isTrusted: true, clientY: offset });
    await settle();
    click(offset);
  }
  const events = wire.filter(m => m.kind === "scene").map(m => [m.epoch, m.visible]);
  assert.deepEqual(events, [[2, false], [3, true]]);
  assert.deepEqual(messages.filter(m => m.kind === "user_input").map(m => m.payload.y), [0, 0]);
  assert.deepEqual(wire.filter(m => m.kind === "user_input").map(m => m.epoch), [1, 3]);
});

test("a frozen scene read cannot hide a brief loss or relabel a pointer after recovery", async t => {
  const { cdp, click, page, request, signal, wire } = await fixture(t);
  const { world, listeners } = isolatedWorld(cdp, signal);
  cdp.read = world.__hrReadScene;
  const initial = await request("scene");
  const frozen = cdp.read();
  const blocked = Promise.withResolvers();
  cdp.read = () => blocked.promise;
  signal("scene", "focus");
  await settle();
  world.visualViewport.offsetTop = 18;
  listeners.scroll();
  await settle();
  world.visualViewport.offsetTop = 0;
  listeners.scroll();
  click(90);
  await settle();
  const scenes = () => wire.filter(m => m.kind === "scene").map(m => [m.epoch, m.visible]);
  assert.deepEqual(scenes(), [[2, false]]);
  const fresh = Promise.withResolvers();
  cdp.read = () => fresh.promise;
  blocked.resolve(frozen);
  await settle();
  assert.deepEqual(scenes(), [[2, false]], "a read started before loss cannot restore the mapping");
  cdp.read = world.__hrReadScene;
  fresh.resolve(cdp.read());
  await settle();
  assert.deepEqual(scenes(), [[2, false], [3, true]]);
  page.mouse = { move: () => {} };
  const move = epoch => request("act", { op: "move", epoch, at: { x: 20, y: 20 } });
  assert.equal((await move(initial.epoch)).code, "epoch_mismatch");
  assert.equal((await move(3)).status, "applied");
  click(91);
  assert.deepEqual(wire.filter(m => m.kind === "user_input").map(m => [m.epoch, m.x]), [[3, 91]]);
});

test("loss during capture discards the result and leaves emergency release available", async t => {
  const { cdp, page, request } = await fixture(t);
  const { world } = isolatedWorld(cdp);
  cdp.read = world.__hrReadScene;
  const buttons = [];
  page.mouse = { down: () => buttons.push("down"), up: () => buttons.push("up") };
  assert.equal((await request("act", { op: "hold_button", epoch: 1, text: "left" })).status, "applied");
  const header = Buffer.alloc(25);
  header.writeUInt16BE(0x8950);
  header.writeUInt32BE(800, 16);
  header.writeUInt32BE(600, 20);
  page.screenshot = () => header;
  assert.equal((await request("capture", { format: "png" })).frame.w, 800);
  page.screenshot = () => { world.visualViewport.offsetTop = 5; return header; };
  assert.equal((await request("capture", { format: "png" })).error?.code, "scene_changed");
  await request("estop");
  assert.deepEqual(buttons, ["down", "up"]);
});

test("failed and timed-out reads discard input even when a later refresh succeeds", async t => {
  const { cdp, click, reload, scene, signal, trace } = await fixture(t);
  cdp.read = () => null;
  reload();
  click(1);
  await settle();
  cdp.read = () => scene;
  signal("scene");
  await settle();
  reload();
  click(2);
  t.mock.timers.tick(2500);
  await settle();
  click(3);
  assert.deepEqual(trace().filter(([kind]) => kind === "user_input"), [["user_input", 3, 3, 3]]);
});

test("pending input is bounded by count and elapsed time even before the timer fires", async t => {
  const { cdp, click, reload, trace } = await fixture(t);
  reload();
  click(0);
  cdp.now = 2_500_000_000;
  await settle();
  reload();
  for (let x = 1; x <= 65; x++) click(x);
  cdp.now += 2_499_999_999;
  await settle();
  const inputs = trace().filter(([kind]) => kind === "user_input");
  assert.deepEqual(inputs, Array.from({ length: 64 }, (_, i) => ["user_input", 3, 3, i + 1]));
});
