// Run the adapter against synthetic Playwright and CDP events, without a browser.
import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { parseArgs } from "node:util";
import { runInNewContext } from "node:vm";

const source = readFileSync(new URL("./adapter.mjs", import.meta.url), "utf8").replace(/^import .*$/gm, "");
const settle = () => new Promise(resolve => setImmediate(resolve));

test("direct launches distinguish missing browser options from blank arguments", () => {
  function launch(...args) {
    let selected, diagnostic;
    // Stop at the Playwright boundary. No profile is opened or created.
    const record = (profile, options) => {
      selected = [profile, options.channel];
      return new Promise(() => {});
    };
    runInNewContext(source, {
      AbortController,
      chromium: { launch: options => record(null, options), launchPersistentContext: record },
      parseArgs: spec => parseArgs({ ...spec, args: ["--url", "about:blank", ...args] }),
      process: {
        stderr: { write: message => { diagnostic = message; } },
        exit: code => { throw new Error(`${code}: ${diagnostic}`); },
      },
    });
    return selected;
  }
  assert.deepEqual(launch(), [null, "chrome"]);
  assert.deepEqual(launch("--channel", "msedge"), [null, "msedge"]);
  assert.deepEqual(launch("--channel", "msedge-beta", "--user-data-dir", " site A "), [" site A ", "msedge-beta"]);
  for (const flag of ["--channel", "--user-data-dir"]) {
    for (const value of ["", " \t", "\u0085"]) {
      assert.throws(() => launch(flag, value), new RegExp(`2: adapter: ${flag} must not be blank`));
    }
  }
});

async function fixture(t) {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const cdp = new EventEmitter();
  const page = new EventEmitter();
  const lines = new EventEmitter();
  const wire = [];
  let contextId = 0;
  const signal = (kind, payload, id = contextId, layout = 1) => cdp.emit("Runtime.bindingCalled", {
    name: "__hrIsolatedSignal", executionContextId: id, payload: JSON.stringify({ kind, payload, url: scene.url, layout }),
  });
  const click = (x, id) => signal("user_input", { input: "pointerdown", button: 0, x, y: 10 }, id);
  function reload() {
    page.emit("framenavigated", page);
    cdp.emit("Runtime.executionContextCreated", {
      context: { name: "hr-isolated", id: ++contextId, auxData: { frameId: "main" } },
    });
    signal("document");
  }
  const scene = { url: "about:blank", title: "test", w: 800, h: 600, dpr: 1, layout: 1, domEpoch: 0, visible: true, mapped: true };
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
      if (message.kind === "scene" || message.kind === "user_input") {
        notify?.(message.kind, message.payload, undefined, message.layout);
      }
    },
  };
  world.top = world;
  runInNewContext(cdp.init, world);
  return { world, listeners, messages };
}

async function fieldFixture(t) {
  const { cdp, page, reload, request, signal, wire } = await fixture(t);
  const { world, listeners } = isolatedWorld(cdp, signal);
  cdp.read = world.__hrReadScene;
  const field = new EventEmitter();
  field.addEventListener = field.on;
  field.removeEventListener = field.off;
  Object.assign(field, { value: "abc", selectionStart: 0, selectionEnd: 3 });
  let tick = 0;
  function key(key, target = field, extra = {}) {
    world.document.activeElement = target;
    const event = { isTrusted: true, target, key, timeStamp: ++tick, ...extra };
    listeners.keydown(event);
    target.emit("keydown", event);
  }
  const element = {
    evaluate: async () => ({ connected: true, visible: true, hit: true, fillable: true, px: 20, py: 20 }),
    evaluateHandle: async fn => {
      const result = runInNewContext("(" + fn + ")(field)", { document: world.document, field, setTimeout, clearTimeout });
      return { evaluate: async read => read(result), dispose: async () => {} };
    },
    dispose: async () => {},
  };
  page.evaluateHandle = async () => ({
    evaluate: async () => [{ object_id: 1, kind: "field", x: 0, y: 0, w: 40, h: 40 }],
    getProperties: async () => new Map([["0", { asElement: () => element }]]),
    dispose: async () => {},
  });
  const { epoch } = await request("scene");
  assert.equal((await request("candidates")).items[0].object_id, 1);
  const act = (text = "") => request("act", { op: "fill", object_id: 1, text, epoch });
  return { act, cdp, element, field, key, reload, request, wire };
}

test("clearing suppresses only the selected field's own Delete during a successful fill", async t => {
  const { act, element, field, key, reload, wire } = await fieldFixture(t);
  async function fill(action, text = "", expected = "applied") {
    element.fill = async value => { assert.equal(value, text); action(); };
    assert.equal((await act(text)).status, expected);
    assert.equal(field.listenerCount("keydown"), 0);
    key("Delete");
    const inputs = wire.splice(0).filter(m => m.kind === "user_input");
    assert.ok(inputs.every(m => !("clearStamp" in m)));
    return inputs.map(m => m.key);
  }
  // Playwright selects the text and uses keyboard.press("Delete") for empty text.
  assert.deepEqual(await fill(() => key("Delete")), ["Delete"]);
  assert.deepEqual(await fill(() => {}), ["Delete"]);
  assert.deepEqual(await fill(() => key("Delete"), "abc"), ["Delete", "Delete"]);
  const other = Object.assign(new EventEmitter(), { value: "abc", selectionStart: 0, selectionEnd: 3 });
  assert.deepEqual(await fill(() => key("Delete", other)), ["Delete", "Delete"]);
  assert.deepEqual(await fill(() => key("Delete", field, { ctrlKey: true })), ["Delete", "Delete"]);
  field.selectionEnd = 1;
  assert.deepEqual(await fill(() => key("Delete")), ["Delete", "Delete"]);
  field.selectionEnd = 3;
  assert.deepEqual(await fill(() => { key("a"); key("Delete"); }), ["a", "Delete"]);
  assert.deepEqual(await fill(() => { key("Delete"); key("Delete"); }), ["Delete", "Delete", "Delete"]);
  assert.deepEqual(await fill(() => { throw new Error("field detached"); }, "", "uncertain"), ["Delete"]);
  assert.deepEqual(await fill(() => { key("Delete"); throw new Error("timeout"); }, "", "uncertain"), ["Delete", "Delete"]);
  const watch = element.evaluateHandle;
  element.evaluateHandle = async () => { throw new Error("observer unavailable"); };
  assert.deepEqual(await fill(() => key("Delete")), ["Delete", "Delete"]);
  element.evaluateHandle = watch;
  assert.deepEqual(await fill(() => { reload(); key("Delete"); }), ["Delete", "Delete"]);
});

test("late or unanswered clear checks cannot stall acts or take the next clear's input", async t => {
  const { act, element, field, key, request, wire } = await fieldFixture(t);
  const install = Promise.withResolvers();
  const confirm = Promise.withResolvers();
  const late = Promise.withResolvers();
  const base = element.evaluateHandle;
  const never = new Promise(() => {});
  let watches = 0, disposed = 0;
  element.evaluateHandle = async fn => {
    const watch = await base(fn);
    const index = ++watches;
    if (index === 1) await install.promise;
    return {
      evaluate: async read => {
        if (index === 2) await confirm.promise;
        if (index === 3) await late.promise;
        if (index > 3) return never;
        return watch.evaluate(read);
      },
      dispose: async () => { disposed++; return never; },
    };
  };
  element.fill = async value => { if (!value) key("Delete"); };
  const reports = () => wire.filter(m => m.kind === "user_input" || m.type === "act").map(m => m.key ?? m.status);
  assert.equal(await act(), undefined);
  t.mock.timers.tick(100);
  await settle();
  assert.deepEqual(reports(), ["Delete", "applied"]);
  assert.equal(await act(), undefined);
  install.resolve();
  await settle();
  assert.equal(disposed, 1);
  assert.deepEqual(reports(), ["Delete", "applied"]);
  confirm.resolve();
  await settle();
  assert.deepEqual(reports(), ["Delete", "applied", "applied"]);
  wire.length = 0;
  assert.equal(await act(), undefined);
  assert.equal(await act("next"), undefined);
  assert.equal((await request("release")).type, "release");
  t.mock.timers.tick(100);
  await settle();
  assert.deepEqual(reports(), ["Delete", "applied", "applied"]);
  assert.equal(disposed, 3);
  assert.equal(field.listenerCount("keydown"), 0);
  wire.length = 0;
  assert.equal(await act(), undefined);
  late.resolve();
  await settle();
  assert.deepEqual(reports(), []);
  await request("estop");
  assert.deepEqual(reports(), ["Delete", "applied"]);
});

test("a lost cleanup cannot keep a field listener alive, even with no key", async t => {
  const { act, element, field, key } = await fieldFixture(t);
  const base = element.evaluateHandle;
  element.evaluateHandle = async fn => ({
    ...await base(fn), evaluate: async () => { throw new Error("cleanup failed"); },
  });
  element.fill = async () => key("Delete");
  assert.equal((await act()).status, "applied");
  assert.equal(field.listenerCount("keydown"), 0);
  element.fill = async () => {};
  assert.equal((await act()).status, "applied");
  assert.equal(field.listenerCount("keydown"), 1);
  t.mock.timers.tick(1500);
  assert.equal(field.listenerCount("keydown"), 0);
});

for (const [read, stop] of [[1, false], [2, false], [2, true]]) {
  test(`field check ${read} rejects before input on ${stop ? "stop" : "timeout"}`, async t => {
    const { act, cdp, element, field, key, request, wire } = await fieldFixture(t);
    const gate = Promise.withResolvers();
    const current = cdp.read;
    let reads = 0, fills = 0;
    cdp.read = () => ++reads === read ? gate.promise : current();
    element.fill = async () => { fills++; };
    assert.equal(await act(), undefined);
    assert.equal(field.listenerCount("keydown"), read - 1);
    if (stop) await request("estop");
    else t.mock.timers.tick(2500);
    await settle();
    const receipts = () => wire.filter(m => m.type === "act").map(m => [m.status, m.code]);
    const rejected = [["rejected", stop ? "estop" : "internal"]];
    assert.deepEqual(receipts(), rejected);
    assert.equal(field.listenerCount("keydown"), 0);
    key("Delete");
    assert.deepEqual(wire.filter(m => m.kind === "user_input").map(m => m.key), ["Delete"]);
    gate.resolve(current());
    await settle();
    assert.deepEqual(receipts(), rejected);
    assert.equal(fills, 0);
    if (!stop) {
      assert.equal((await act("fresh")).status, "applied");
      assert.equal(fills, 1);
    }
  });
}

test("the isolated script samples the URL at both input and scene observation", async t => {
  const { cdp } = await fixture(t);
  const { world, listeners, messages } = isolatedWorld(cdp);
  world.document.URL = "about:blank#first";
  listeners.pointerdown({ isTrusted: true, clientX: 1, clientY: 2 });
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

test("input sampled during a zoom never uses the old geometry or delays steady input", async t => {
  const { cdp, request, signal, wire } = await fixture(t);
  const { world, listeners } = isolatedWorld(cdp, signal);
  const click = x => listeners.pointerdown({ isTrusted: true, button: 0, clientX: x, clientY: 10 });
  const inputs = () => wire.filter(m => m.kind === "user_input").map(m => [m.x, m.epoch]);
  cdp.read = world.__hrReadScene;
  await request("scene");
  const blocked = Promise.withResolvers();
  cdp.read = () => blocked.promise;
  Object.assign(world, { innerWidth: 600, innerHeight: 450, devicePixelRatio: 1.33 });
  listeners.resize();
  await settle();
  click(390);
  assert.deepEqual(inputs(), []);
  let reads = 0;
  cdp.read = () => { reads++; return world.__hrReadScene(); };
  blocked.resolve(cdp.read());
  await settle();
  const before = reads;
  click(599);
  for (const outside of [600, -1, null, NaN]) click(outside);
  listeners.pointerdown({ isTrusted: true, clientX: 10, clientY: 450 });
  assert.deepEqual(inputs(), [[599, 2]]);
  for (let x = 0; x < 64; x++) click(x);
  assert.equal(inputs().length, 65);
  await settle();
  assert.equal(reads, before);
  assert.ok(wire.every(m => !("layout" in m)));
  wire.length = 0;
  // A DPR change alone can precede the resize notification.
  world.devicePixelRatio = 1.5;
  click(42);
  await settle();
  click(43);
  assert.deepEqual(inputs(), [[43, 3]]);
});

test("a pending document cannot replay input across an intervening resize", async t => {
  const { cdp, reload, signal, wire } = await fixture(t);
  const { world, listeners } = isolatedWorld(cdp, signal);
  const blocked = Promise.withResolvers();
  cdp.read = () => blocked.promise;
  reload();
  const click = x => listeners.pointerdown({ isTrusted: true, button: 0, clientX: x, clientY: 10 });
  click(40);
  await settle();
  const frozen = world.__hrReadScene();
  world.innerWidth = 500;
  listeners.resize();
  world.innerWidth = 800;
  listeners.resize();
  click(41);
  cdp.read = world.__hrReadScene;
  blocked.resolve(frozen);
  await settle();
  assert.deepEqual(wire.filter(m => m.kind === "user_input").map(m => [m.x, m.epoch]), [[41, 2]]);
});

test("visual scrolling announces loss and recovery without a poll or ordinary scroll noise", async t => {
  const { cdp, request, signal, wire } = await fixture(t);
  const { world, listeners, messages } = isolatedWorld(cdp, signal);
  cdp.read = world.__hrReadScene;
  await request("scene");
  for (const offset of [0, 10, 20, 0]) {
    world.visualViewport.pageTop += 30;
    world.visualViewport.offsetTop = offset;
    listeners.scroll();
    await settle();
    listeners.pointerdown({ isTrusted: true, clientX: 10, clientY: offset });
  }
  const events = wire.filter(m => m.kind === "scene").map(m => [m.epoch, m.visible]);
  assert.deepEqual(events, [[2, false], [3, true]]);
  assert.deepEqual(messages.filter(m => m.kind === "user_input").map(m => m.payload.y), [0, 0]);
  assert.deepEqual(wire.filter(m => m.kind === "user_input").map(m => m.epoch), [1, 3]);
});

test("a frozen scene read cannot hide a brief loss or relabel a pointer after recovery", async t => {
  const { cdp, page, request, signal, wire } = await fixture(t);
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
  listeners.pointerdown({ isTrusted: true, clientX: 90, clientY: 10 });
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
  listeners.pointerdown({ isTrusted: true, clientX: 91, clientY: 10 });
  assert.deepEqual(wire.filter(m => m.kind === "user_input").map(m => [m.epoch, m.x]), [[3, 91]]);
});

test("move restores only a pointer observed in the current viewport mapping", async t => {
  const { page, request, scene } = await fixture(t);
  const moves = [];
  page.mouse = { move: (x, y) => moves.push([x, y]) };
  const move = (epoch, x, y) => request("act", { op: "move", epoch, at: { x, y }, restore: true });
  assert.equal((await move(1, 750, 550)).status, "applied");
  Object.assign(scene, { w: 600, h: 450, dpr: 1.33 });
  const resized = await move(2, 20, 20);
  assert.equal(resized.status, "applied");
  assert.match(resized.detail, /no known pointer position/);
  scene.title = "same geometry";
  assert.match((await move(3, 40, 40)).detail, /pointer restored to 20,20/);
  scene.dpr = 1.5;
  assert.match((await move(4, 50, 50)).detail, /no known pointer position/);
  assert.deepEqual(moves, [[750, 550], [20, 20], [40, 40], [20, 20], [50, 50]]);
});

test("a completed move stays applied when restoration can no longer be verified", async t => {
  const { cdp, page, request, scene } = await fixture(t);
  const moves = [];
  page.mouse = { move(x) {
    moves.push(x);
    if (x === 20) scene.w = 600;
    if (x === 40) cdp.read = () => null;
  } };
  const move = (epoch, x) => request("act", { op: "move", epoch, at: { x, y: 10 }, restore: true });
  await move(1, 750);
  const resized = await move(1, 20);
  assert.equal(resized.status, "applied");
  assert.match(resized.detail, /restore skipped: viewport changed/);
  await move(2, 30);
  const failed = await move(2, 40);
  assert.equal(failed.status, "applied");
  assert.match(failed.detail, /restore skipped: viewport unavailable/);
  cdp.read = () => scene;
  assert.match((await move(2, 50)).detail, /no known pointer position/);
  assert.deepEqual(moves, [750, 20, 30, 40, 50]);
});

test("a same-URL reload or a history navigation retires the previous restore point", async t => {
  const { page, reload, request, scene } = await fixture(t);
  const moves = [];
  page.mouse = { move(x) {
    moves.push(x);
    if (x === 20) reload();
  } };
  const move = (epoch, x) => request("act", { op: "move", epoch, at: { x, y: 10 }, restore: true });
  await move(1, 10);
  const reloaded = await move(1, 20);
  assert.equal(reloaded.status, "applied");
  assert.match(reloaded.detail, /restore skipped/);
  assert.match((await move(2, 30)).detail, /no known pointer position/);
  scene.url += "#section";
  page.url = () => scene.url;
  page.emit("framenavigated", page);
  assert.match((await move(3, 40)).detail, /no known pointer position/);
  assert.deepEqual(moves, [10, 20, 30, 40]);
});

test("a late move completion cannot seed a new viewport's restore point", async t => {
  const { page, request, scene, wire } = await fixture(t);
  const held = Promise.withResolvers();
  const moves = [];
  page.mouse = { move(x) { moves.push(x); if (x === 750) return held.promise; } };
  await request("act", { op: "move", epoch: 1, at: { x: 750, y: 10 } });
  scene.w = 600;
  assert.equal((await request("scene")).epoch, 2);
  held.resolve();
  await settle();
  assert.equal(wire.find(m => m.type === "act").status, "applied");
  const next = await request("act", { op: "move", epoch: 2, at: { x: 20, y: 10 }, restore: true });
  assert.match(next.detail, /no known pointer position/);
  assert.deepEqual(moves, [750, 20]);
});

test("an unanswered restore check cannot lose the move receipt or return late", async t => {
  const { cdp, page, request, scene, wire } = await fixture(t);
  const blocked = Promise.withResolvers();
  const moves = [];
  page.mouse = { move(x) {
    moves.push(x);
    if (x === 20) cdp.read = () => blocked.promise;
  } };
  await request("act", { op: "move", epoch: 1, at: { x: 10, y: 10 } });
  await request("act", { op: "move", epoch: 1, at: { x: 20, y: 10 }, restore: true });
  const replies = () => wire.filter(m => m.type === "act" && m.id === 2);
  assert.equal(replies().length, 0);
  t.mock.timers.tick(2500);
  await settle();
  assert.equal(replies()[0]?.status, "applied");
  assert.match(replies()[0].detail, /restore skipped: viewport unavailable/);
  blocked.resolve(scene);
  await settle();
  assert.equal(replies().length, 1);
  assert.deepEqual(moves, [10, 20]);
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

async function dragFixture(t, readWhileHeld) {
  const { cdp, page, request, scene, wire } = await fixture(t);
  const actions = [];
  let held = false, reads = 0;
  page.mouse = {
    move: async x => actions.push(x),
    down: async () => { held = true; actions.push("down"); },
    up: async () => { held = false; actions.push("up"); },
  };
  cdp.read = () => held ? readWhileHeld(++reads, scene) : scene;
  const drag = epoch => request("act", { op: "drag", from: { x: 10, y: 10 }, at: { x: 42, y: 10 }, epoch });
  const receipts = () => wire.filter(m => m.type === "act").map(m => [m.status, m.code]);
  return { actions, drag, receipts, request, scene };
}

for (const [step, moves] of [[1, []], [2, [26]], [3, [26, 42]]]) {
  test(`estop interrupts a frozen drag check after ${moves.length} of 2 steps`, async t => {
    const gate = Promise.withResolvers();
    const { actions, drag, receipts, request, scene } = await dragFixture(t,
      (read, current) => read === step ? gate.promise : current);
    assert.equal(await drag(1), undefined);
    const expected = [10, "down", ...moves];
    assert.deepEqual(actions, expected);
    await request("estop");
    assert.deepEqual(actions, [...expected, "up"]);
    assert.deepEqual(receipts(), [["uncertain", "estop"]]);
    gate.resolve(scene);
    await settle();
    assert.deepEqual((await request("release")).released, []);
    assert.deepEqual(receipts(), [["uncertain", "estop"]]);
    assert.deepEqual(actions, [...expected, "up"]);
  });
}

test("estop rejects the next drag even while the previous scene read is stuck", async t => {
  const gate = Promise.withResolvers();
  const { actions, drag, receipts, request, scene } = await dragFixture(t, () => gate.promise);
  await drag(1);
  await drag(1);
  t.mock.timers.tick(2500);
  await settle();
  assert.deepEqual(receipts(), [["uncertain", "internal"]]);
  await request("estop");
  const expected = [["uncertain", "internal"], ["rejected", "estop"]];
  assert.deepEqual(receipts(), expected);
  gate.resolve(scene);
  await settle();
  assert.deepEqual(receipts(), expected);
  assert.deepEqual(actions, [10, "down", "up"]);
});

test("failed drag checks release once and a new drag can use the recovered scene", async t => {
  const gate = Promise.withResolvers();
  const { actions, drag, receipts, scene } = await dragFixture(t, (read, current) => {
    if (read === 1) return Object.assign(current, { title: "next" });
    if (read === 2) return null;
    if (read === 3) return gate.promise;
    return current;
  });
  const changed = await drag(1);
  assert.equal(changed.code, "epoch_mismatch");
  assert.match(changed.detail, /after 0 of 2 steps/);
  assert.equal((await drag(2)).code, "internal");
  assert.equal(await drag(2), undefined);
  t.mock.timers.tick(2500);
  await settle();
  assert.deepEqual(receipts(), [["uncertain", "epoch_mismatch"], ["uncertain", "internal"], ["uncertain", "internal"]]);
  gate.resolve(scene);
  await settle();
  assert.deepEqual(actions.splice(0), Array(3).fill([10, "down", "up"]).flat());
  assert.equal((await drag(2)).status, "applied");
  assert.deepEqual(actions, [10, "down", 26, 42, "up"]);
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
