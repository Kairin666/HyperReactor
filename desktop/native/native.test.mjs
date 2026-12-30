// Opt-in native Windows desktop test. It creates ONLY a helper-owned, uniquely
// titled fixture window and never injects input into any other window. Run:
//   $env:HRT_TEST_NATIVE_DESKTOP='1'; node --test desktop/native/native.test.mjs
// Without HRT_TEST_NATIVE_DESKTOP=1 every test is skipped, so the default
// offline suite never creates a window, moves the pointer or presses a key.
import test from "node:test";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createInterface } from "node:readline";
import { mkdtempSync, readFileSync, writeFileSync, rmSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ADAPTER = path.join(path.dirname(fileURLToPath(import.meta.url)), "adapter.mjs");
const PROTOCOL = "hyperreactor-adapter/1";
const OPT_IN = process.env.HRT_TEST_NATIVE_DESKTOP === "1";
const SKIP = !OPT_IN
  ? "opt-in native test: set HRT_TEST_NATIVE_DESKTOP=1 to drive the helper-owned fixture window"
  : (process.platform !== "win32" ? "native desktop test requires Windows" : false);
const TITLE_PATTERN = /^HyperReact native fixture [0-9a-f]{32}$/;

function delay(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function processAlive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return error && error.code === "EPERM";
  }
}

class NativeSession {
  constructor({ stepDelayMs = 0 } = {}) {
    this.stepDelayMs = stepDelayMs;
    this.tempDir = mkdtempSync(path.join(os.tmpdir(), "hrt-native-desktop-"));
    this.logPath = path.join(this.tempDir, "fixture.jsonl");
    this.triggerPath = path.join(this.tempDir, "trigger.txt");
    this.messages = [];
    this.pending = new Map();
    this.nextId = 1;
    this.stderr = "";
    this.exit = null;
    this.cleanedUp = false;
  }

  async start() {
    const args = [ADAPTER, "--owned-fixture", "--fixture-log", this.logPath, "--fixture-trigger", this.triggerPath];
    if (this.stepDelayMs > 0) args.push("--fixture-step-delay-ms", String(this.stepDelayMs));
    this.child = spawn(process.execPath, args, { stdio: ["pipe", "pipe", "pipe"], windowsHide: true });
    this.child.stderr.on("data", (chunk) => {
      this.stderr += chunk.toString("utf8");
      if (this.stderr.length > 16384) this.stderr = this.stderr.slice(-16384);
    });
    this.exitPromise = new Promise((resolve) => {
      this.child.once("exit", (code, signal) => {
        this.exit = { code, signal };
        for (const [, entry] of this.pending) entry.reject(new Error("adapter exited before reply (code " + String(code) + ")"));
        this.pending.clear();
        resolve(this.exit);
      });
    });
    this.rl = createInterface({ input: this.child.stdout, crlfDelay: Infinity });
    this.rl.on("line", (line) => {
      let message;
      try { message = JSON.parse(line); } catch (error) { return; }
      this.messages.push(message);
      if (message && message.id !== undefined && this.pending.has(message.id)) {
        const entry = this.pending.get(message.id);
        this.pending.delete(message.id);
        entry.resolve(message);
      }
    });
  }

  request(msg, timeoutMs = 6000) {
    const id = msg.id === undefined ? this.nextId++ : msg.id;
    const message = { ...msg, id };
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error("timed out waiting for " + msg.type + " reply; stderr=" + this.stderr.slice(-600)));
      }, timeoutMs);
      this.pending.set(id, {
        resolve: (value) => { clearTimeout(timer); resolve(value); },
        reject: (error) => { clearTimeout(timer); reject(error); },
      });
      try { this.child.stdin.write(JSON.stringify(message) + "\n"); }
      catch (error) { this.pending.delete(id); clearTimeout(timer); reject(error); }
    });
  }

  raw(msg) {
    try { this.child.stdin.write(JSON.stringify(msg) + "\n"); } catch (error) { /* ignored */ }
  }

  async waitMessage(predicate, timeoutMs = 5000) {
    const deadline = Date.now() + timeoutMs;
    for (;;) {
      const found = this.messages.find(predicate);
      if (found) return found;
      if (Date.now() > deadline) throw new Error("timed out waiting for adapter message; recent=" + JSON.stringify(this.messages.slice(-5)));
      await delay(5);
    }
  }

  async waitExit(timeoutMs = 6000) {
    return Promise.race([
      this.exitPromise,
      delay(timeoutMs).then(() => { throw new Error("timed out waiting for adapter exit; stderr=" + this.stderr.slice(-600)); }),
    ]);
  }

  readLog() {
    let text;
    try { text = readFileSync(this.logPath, "utf8"); } catch (error) { return []; }
    const entries = [];
    for (const line of text.split("\n")) {
      if (!line.trim()) continue;
      try { entries.push(JSON.parse(line)); } catch (error) { /* a line being appended */ }
    }
    return entries;
  }

  async waitLogEntry(predicate, timeoutMs = 6000) {
    const deadline = Date.now() + timeoutMs;
    for (;;) {
      const entries = this.readLog();
      for (let i = 0; i < entries.length; i += 1) {
        if (predicate(entries[i], i, entries)) return { entry: entries[i], index: i, entries };
      }
      if (Date.now() > deadline) {
        const kinds = entries.map((e) => e.kind + (e.event ? ":" + e.event : "")).join(",");
        throw new Error("timed out waiting for fixture log entry; kinds=" + kinds);
      }
      await delay(5);
    }
  }

  async waitHelperGone(pid, timeoutMs = 4000) {
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline && pid && processAlive(pid)) await delay(25);
    return pid ? !processAlive(pid) : true;
  }

  async initInfo() {
    const init = await this.waitLogEntry((e) => e.kind === "init");
    return init.entry;
  }

  async hello() {
    const reply = await this.request({ type: "hello", protocol: PROTOCOL, clock_ns: 0 }, 25000);
    assert.equal(reply.type, "hello");
    assert.ok(reply.caps, "hello reply has caps: " + JSON.stringify(reply));
    return reply;
  }

  async ownWindow(scene) {
    const current = scene || await this.request({ type: "scene" });
    assert.equal(current.type, "scene", "scene reply: " + JSON.stringify(current));
    assert.equal(current.url, "native://window/1");
    assert.equal(current.visible, true, "owned fixture must be visible");
    assert.equal(current.foreground, true, "foreground must be the owned fixture, not another window");
    assert.match(current.title, TITLE_PATTERN);
    return current;
  }

  triggerBlur() {
    writeFileSync(this.triggerPath, "blur");
  }

  clearTrigger() {
    try { rmSync(this.triggerPath, { force: true }); } catch (error) { /* ignored */ }
  }

  async cleanup() {
    if (this.cleanedUp) return;
    this.cleanedUp = true;
    if (this.child && !this.exit) {
      this.raw({ type: "estop", reason: "native test cleanup" });
      try { await this.request({ type: "bye" }, 4500); } catch (error) { /* ignored */ }
      await Promise.race([this.exitPromise, delay(3500)]);
    }
    if (this.child && !this.exit) {
      try { this.child.kill(); } catch (error) { /* ignored */ }
      await Promise.race([this.exitPromise, delay(2000)]);
    }
    try { if (this.rl) this.rl.close(); } catch (error) { /* ignored */ }
    try {
      const init = this.readLog().find((e) => e.kind === "init");
      if (init && init.pid) await this.waitHelperGone(init.pid);
    } catch (error) { /* best effort */ }
    if (process.env.HRT_KEEP_NATIVE_LOGS !== "1") {
      try { rmSync(this.tempDir, { recursive: true, force: true }); } catch (error) { /* ignored */ }
    }
  }
}

async function openSession(t, options = {}) {
  const session = new NativeSession(options);
  await session.start();
  t.after(() => session.cleanup());
  const hello = await session.hello();
  assert.equal(hello.caps.device, "native-win32-desktop");
  assert.deepEqual(hello.caps.formats, ["jpeg", "png"]);
  assert.deepEqual(hello.caps.scales, ["css", "device"]);
  return session;
}

async function finishCleanly(session) {
  const bye = await session.request({ type: "bye" }, 6000);
  assert.equal(bye.type, "bye");
  const exit = await session.waitExit(6000);
  assert.equal(exit.code, 0, "adapter exit code; stderr=" + session.stderr.slice(-600));
  const init = await session.initInfo();
  assert.equal(await session.waitHelperGone(init.pid), true, "helper process must exit with the adapter");
  const exitLog = await session.waitLogEntry((e) => e.kind === "exit");
  return { init, exitLog: exitLog.entry };
}

function pngSize(buffer) {
  assert.ok(buffer.length > 24, "PNG payload is present");
  assert.deepEqual([...buffer.subarray(0, 8)], [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a], "PNG signature");
  return { width: buffer.readUInt32BE(16), height: buffer.readUInt32BE(20) };
}

test("opt-in native: scene, actual DPI mapping, GDI capture and helper cleanup", { skip: SKIP }, async (t) => {
  const session = await openSession(t);
  const scene = await session.ownWindow();
  const init = await session.initInfo();
  const dpr = scene.viewport.dpr;
  assert.equal(dpr, init.state.dpi / 96, "DPR comes from GetDpiForWindow of the fixture");
  assert.equal(init.state.dpi, init.systemDpi, "single-monitor sample: window DPI equals system DPI");
  assert.equal(init.state.foreground, true, "startup foreground was the owned fixture");
  assert.equal(init.state.title, scene.title);
  assert.equal(init.state.width, 880);
  assert.equal(init.state.height, 520);
  assert.equal(scene.viewport.w, Math.ceil(init.state.width / dpr));
  assert.equal(scene.viewport.h, Math.ceil(init.state.height / dpr));
  assert.ok(init.monitorCount >= 1);
  assert.ok(init.osVersion.includes("Windows"));
  console.log("[native] scene title=" + scene.title + " dpi=" + init.state.dpi + " dpr=" + dpr
    + " client=" + init.state.width + "x" + init.state.height
    + " viewport=" + scene.viewport.w + "x" + scene.viewport.h
    + " origin=" + init.state.originX + "," + init.state.originY
    + " monitors=" + init.monitorCount + " systemDpi=" + init.systemDpi);

  const roi = { x: 10, y: 10, width: 100, height: 60 };
  const devOriginX = Math.round(roi.x * dpr);
  const devOriginY = Math.round(roi.y * dpr);
  const devWidth = Math.round((roi.x + roi.width) * dpr) - devOriginX;
  const devHeight = Math.round((roi.y + roi.height) * dpr) - devOriginY;
  const pngReply = await session.request({ type: "capture", roi, scale: "device", format: "png", quality: 90, caret: "initial" });
  assert.ok(pngReply.frame, "capture reply: " + JSON.stringify({ ...pngReply, frame: pngReply.frame && { ...pngReply.frame, bytes: "<omitted>" } }));
  assert.equal(pngReply.frame.format, "png");
  assert.equal(pngReply.frame.w, devWidth);
  assert.equal(pngReply.frame.h, devHeight);
  const pngBytes = Buffer.from(pngReply.frame.bytes, "base64");
  assert.deepEqual(pngSize(pngBytes), { width: devWidth, height: devHeight });
  assert.deepEqual(pngReply.geometry, {
    roi, origin_dev: { x: devOriginX, y: devOriginY }, scale: "device", dpr, width: devWidth, height: devHeight,
    viewport: { w: scene.viewport.w, h: scene.viewport.h },
  });
  assert.ok(pngReply.started_ns <= pngReply.finished_ns);
  const captureLog = await session.waitLogEntry((e) => e.kind === "capture" && e.format === "png" && e.scale === "device");
  assert.equal(captureLog.entry.nonUniform, true, "GDI captured actual window pixels, not a uniform block");
  assert.equal(captureLog.entry.width, devWidth);
  assert.equal(captureLog.entry.height, devHeight);
  assert.equal(captureLog.entry.originDevX, devOriginX);
  assert.equal(captureLog.entry.originDevY, devOriginY);
  assert.ok(captureLog.entry.bytes > 100, "PNG has real payload");
  console.log("[native] capture device png roi=" + JSON.stringify(roi) + " frame=" + devWidth + "x" + devHeight
    + " origin_dev=" + devOriginX + "," + devOriginY + " dpr=" + dpr + " nonUniform=true bytes=" + captureLog.entry.bytes);

  const cssReply = await session.request({ type: "capture", roi, scale: "css", format: "jpeg", quality: 60, caret: "hide" });
  assert.ok(cssReply.frame, "css capture reply: " + JSON.stringify(cssReply));
  assert.equal(cssReply.frame.format, "jpeg");
  assert.equal(cssReply.frame.w, roi.width);
  assert.equal(cssReply.frame.h, roi.height);
  assert.equal(cssReply.geometry.scale, "css");
  assert.deepEqual(cssReply.geometry.origin_dev, { x: roi.x, y: roi.y });
  const jpegBytes = Buffer.from(cssReply.frame.bytes, "base64");
  assert.deepEqual([...jpegBytes.subarray(0, 3)], [0xff, 0xd8, 0xff], "JPEG signature");
  const cssLog = await session.waitLogEntry((e) => e.kind === "capture" && e.format === "jpeg" && e.scale === "css");
  assert.equal(cssLog.entry.nonUniform, true);
  assert.equal(cssLog.entry.width, roi.width);
  assert.equal(cssLog.entry.height, roi.height);

  const fullReply = await session.request({ type: "capture", roi: null, scale: "device", format: "jpeg", quality: 75, caret: "initial" });
  assert.ok(fullReply.frame, "full capture reply: " + JSON.stringify(fullReply));
  assert.equal(fullReply.frame.w, init.state.width);
  assert.equal(fullReply.frame.h, init.state.height);
  assert.deepEqual(fullReply.geometry.roi, { x: 0, y: 0, width: scene.viewport.w, height: scene.viewport.h });
  assert.deepEqual(fullReply.geometry.origin_dev, { x: 0, y: 0 });
  assert.ok(Buffer.from(fullReply.frame.bytes, "base64").length > 500, "full JPEG carries real content");
  console.log("[native] capture css jpeg=" + roi.width + "x" + roi.height + " origin_dev=" + roi.x + "," + roi.y
    + "; full device jpeg=" + fullReply.frame.w + "x" + fullReply.frame.h);
  assert.equal(session.readLog().filter((e) => e.kind === "input").length, 0, "capture test sent no input");

  const { init: initAgain, exitLog } = await finishCleanly(session);
  assert.equal(exitLog.pid, initAgain.pid);
  assert.equal(exitLog.cursorRestored, true, "cursor restored on adapter exit");
  if (exitLog.foregroundRestoreApplicable) {
    assert.equal(exitLog.foregroundRestored, true, "previous foreground window restored after the fixture closed");
  } else {
    console.log("[native] previous foreground was no longer a usable window; restore not applicable");
  }
  assert.deepEqual(exitLog.released, []);
  assert.equal(exitLog.failures, 0);
  console.log("[native] cleanup helper pid=" + initAgain.pid + " exited; cursorRestored=" + exitLog.cursorRestored
    + " foregroundRestoreApplicable=" + exitLog.foregroundRestoreApplicable + " foregroundRestored=" + exitLog.foregroundRestored + " released=" + JSON.stringify(exitLog.released));
});

test("opt-in native: real pointer, click, drag and keyboard input reach the owned window", { skip: SKIP }, async (t) => {
  const session = await openSession(t);
  const scene = await session.ownWindow();
  const init = await session.initInfo();
  const dpr = scene.viewport.dpr;
  assert.equal(dpr, init.state.dpi / 96);
  const epoch = scene.epoch;
  const devX = (css) => Math.max(0, Math.min(Math.round(css * dpr), init.state.width - 1));
  const devY = (css) => Math.max(0, Math.min(Math.round(css * dpr), init.state.height - 1));
  const screenX = (dev) => init.state.originX + dev;
  const screenY = (dev) => init.state.originY + dev;
  const near = (a, b, tolerance = 2) => Math.abs(a - b) <= tolerance;

  // 1) Pointer move: helper cursor and the owned window both see mapped pixels.
  const movePoint = { x: 120.5, y: 90.25 };
  const moveDev = { x: devX(movePoint.x), y: devY(movePoint.y) };
  const moveScreen = { x: screenX(moveDev.x), y: screenY(moveDev.y) };
  const move = await session.request({ type: "act", op: "move", epoch, at: movePoint });
  assert.equal(move.status, "applied", "move receipt: " + JSON.stringify(move));
  assert.match(move.detail, new RegExp("pointer=" + moveDev.x + "," + moveDev.y));
  const moveLog = await session.waitLogEntry((e) => e.kind === "input" && e.action === "move" && e.requested.x === moveScreen.x && e.requested.y === moveScreen.y);
  assert.ok(near(moveLog.entry.cursor.x, moveScreen.x, 2), "actual cursor X " + moveLog.entry.cursor.x + " vs " + moveScreen.x);
  assert.ok(near(moveLog.entry.cursor.y, moveScreen.y, 2), "actual cursor Y " + moveLog.entry.cursor.y + " vs " + moveScreen.y);
  const moveEvent = await session.waitLogEntry((e, i, entries) => i >= moveLog.index && e.kind === "fixture" && e.event === "mousemove" && near(e.x, moveDev.x, 2) && near(e.y, moveDev.y, 2));
  assert.ok(moveEvent.entry.t >= 0);
  console.log("[native] move css=(" + movePoint.x + "," + movePoint.y + ") device=(" + moveDev.x + "," + moveDev.y + ") screen=(" + moveScreen.x + "," + moveScreen.y + ") cursor=(" + moveLog.entry.cursor.x + "," + moveLog.entry.cursor.y + ") fixture=(" + moveEvent.entry.x + "," + moveEvent.entry.y + ")");

  // 2) Click: down and up arrive at the mapped client pixel with the real button.
  const clickPoint = { x: 160, y: 110 };
  const clickDev = { x: devX(clickPoint.x), y: devY(clickPoint.y) };
  const clickStartIndex = session.readLog().length;
  const click = await session.request({ type: "act", op: "click", epoch, at: clickPoint, button: "left", hold_ms: 25, count: 1 });
  assert.equal(click.status, "applied", "click receipt: " + JSON.stringify(click));
  const clickDown = await session.waitLogEntry((e, i, entries) => i >= clickStartIndex && e.kind === "fixture" && e.event === "mousedown" && e.button === "left" && near(e.x, clickDev.x, 2) && near(e.y, clickDev.y, 2));
  // A concurrent user can move the pointer during the 25 ms hold; mouse capture still delivers mouseup to the fixture with coordinates that may be outside its client area.
  const clickUp = await session.waitLogEntry((e, i) => i > clickDown.index && e.kind === "fixture" && e.event === "mouseup" && e.button === "left");
  assert.ok(clickUp.entry.t >= clickDown.entry.t, "mouseup follows mousedown");
  console.log("[native] click css=(" + clickPoint.x + "," + clickPoint.y + ") device=(" + clickDev.x + "," + clickDev.y + ") fixture mousedown=(" + clickDown.entry.x + "," + clickDown.entry.y + ") mouseup=(" + clickUp.entry.x + "," + clickUp.entry.y + ")");

  // 3) Keyboard: press, key_down/key_up and hold_key arrive as the named keys.
  const keyMark = session.readLog().length;
  const press = await session.request({ type: "act", op: "press", epoch, text: "A", hold_ms: 25 });
  assert.equal(press.status, "applied", "press receipt: " + JSON.stringify(press));
  const keyDownA = await session.waitLogEntry((e, i) => i >= keyMark && e.kind === "fixture" && e.event === "keydown" && e.keyCode === "A");
  await session.waitLogEntry((e, i) => i > keyDownA.index && e.kind === "fixture" && e.event === "keyup" && e.keyValue === 65);
  const keyDownCall = await session.request({ type: "act", op: "key_down", epoch, text: "B" });
  assert.equal(keyDownCall.status, "applied");
  const keyDownB = await session.waitLogEntry((e, i) => i >= keyMark && e.kind === "fixture" && e.event === "keydown" && e.keyCode === "B");
  const keyUpCall = await session.request({ type: "act", op: "key_up", epoch, text: "B" });
  assert.equal(keyUpCall.status, "applied");
  await session.waitLogEntry((e, i) => i > keyDownB.index && e.kind === "fixture" && e.event === "keyup" && e.keyValue === 66);
  const holdShift = await session.request({ type: "act", op: "hold_key", epoch, text: "Shift" });
  assert.equal(holdShift.status, "applied");
  const shiftDown = await session.waitLogEntry((e, i) => i >= keyMark && e.kind === "fixture" && e.event === "keydown" && e.keyValue === 16 && e.shift === true);
  const releaseShift = await session.request({ type: "act", op: "key_up", epoch, text: "Shift" });
  assert.equal(releaseShift.status, "applied");
  await session.waitLogEntry((e, i) => i > shiftDown.index && e.kind === "fixture" && e.event === "keyup" && e.keyValue === 16 && e.shift === false);
  const releaseAfterKeys = await session.request({ type: "release", keys: null, buttons: null });
  assert.deepEqual(releaseAfterKeys.released, [], "nothing remains held after explicit key ups");
  console.log("[native] keys press A hold_ms=25; key_down/up B; hold_key/key_up Shift; fixture received keydown/keyup for A,B,Shift");

  // 4) Drag: down at the start, real moves, up near the destination.
  const dragStartCss = { x: 40, y: 140 };
  const dragEndCss = { x: 120, y: 140 };
  const dragStartDev = { x: devX(dragStartCss.x), y: devY(dragStartCss.y) };
  const dragEndDev = { x: devX(dragEndCss.x), y: devY(dragEndCss.y) };
  const dragMark = session.readLog().length;
  const drag = await session.request({ type: "act", op: "drag", epoch, from: dragStartCss, at: dragEndCss, button: "left", hold_ms: 10 });
  assert.equal(drag.status, "applied", "drag receipt: " + JSON.stringify(drag));
  assert.match(drag.detail, /steps=5/);
  const dragDown = await session.waitLogEntry((e, i) => i >= dragMark && e.kind === "fixture" && e.event === "mousedown" && e.button === "left" && near(e.x, dragStartDev.x, 2) && near(e.y, dragStartDev.y, 2));
  const dragUp = await session.waitLogEntry((e, i) => i > dragDown.index && e.kind === "fixture" && e.event === "mouseup" && e.button === "left");
  const dragLogEntries = session.readLog();
  const endScreen = { x: screenX(dragEndDev.x), y: screenY(dragEndDev.y) };
  const dragStepLog = await session.waitLogEntry((e) => e.kind === "input" && e.action === "move" && near(e.cursor.x, endScreen.x, 2) && near(e.cursor.y, endScreen.y, 2));
  assert.ok(dragStepLog.index > dragDown.index && dragStepLog.index < dragUp.index, "the last drag step reached the destination before mouseup");
  const dragMoves = dragLogEntries.slice(dragDown.index, dragUp.index).filter((e) => e.kind === "fixture" && e.event === "mousemove" && e.button === "left" && e.x > dragStartDev.x + 5 && e.x < dragEndDev.x);
  assert.ok(dragMoves.length >= 2, "intermediate drag moves were delivered with the button down (count " + dragMoves.length + ")");
  const releaseAfterDrag = await session.request({ type: "release", keys: null, buttons: null });
  assert.deepEqual(releaseAfterDrag.released, []);
  console.log("[native] drag start=(" + dragStartDev.x + "," + dragStartDev.y + ") end=(" + dragEndDev.x + "," + dragEndDev.y + ") steps=5 mousedown->mouseup fixture events; intermediate moves=" + dragMoves.length);

  const finalScene = await session.ownWindow();
  assert.equal(finalScene.epoch, epoch, "normal input did not change the scene");
  const { init: initAgain, exitLog } = await finishCleanly(session);
  assert.equal(exitLog.pid, initAgain.pid);
  assert.equal(exitLog.cursorRestored, true, "cursor restored after real pointer movement");
  if (exitLog.foregroundRestoreApplicable) {
    assert.equal(exitLog.foregroundRestored, true, "previous foreground restored");
  } else {
    console.log("[native] previous foreground was no longer a usable window; restore not applicable");
  }
  assert.deepEqual(exitLog.released, []);
  assert.equal(exitLog.failures, 0);
  console.log("[native] input cleanup helper exited; cursorBefore=(" + exitLog.cursorBefore.x + "," + exitLog.cursorBefore.y + ") cursorAfter=(" + exitLog.cursorAfter.x + "," + exitLog.cursorAfter.y + ") cursorRestored=" + exitLog.cursorRestored + " foregroundRestored=" + exitLog.foregroundRestored);
});

test("opt-in native: focus loss lifts held keys and buttons and background acts do not inject", { skip: SKIP }, async (t) => {
  const session = await openSession(t);
  const scene = await session.ownWindow();
  const init = await session.initInfo();
  const dpr = scene.viewport.dpr;
  const epoch = scene.epoch;
  const devX = (css) => Math.max(0, Math.min(Math.round(css * dpr), init.state.width - 1));
  const devY = (css) => Math.max(0, Math.min(Math.round(css * dpr), init.state.height - 1));
  const near = (a, b, tolerance = 2) => Math.abs(a - b) <= tolerance;

  // Put the pointer over the target so hold_button is allowed.
  const move = await session.request({ type: "act", op: "move", epoch, at: { x: 100, y: 100 } });
  assert.equal(move.status, "applied", "move receipt: " + JSON.stringify(move));
  const holdKey = await session.request({ type: "act", op: "hold_key", epoch, text: "Shift" });
  assert.equal(holdKey.status, "applied", "hold_key receipt: " + JSON.stringify(holdKey));
  const holdButton = await session.request({ type: "act", op: "hold_button", epoch, text: "left" });
  assert.equal(holdButton.status, "applied", "hold_button receipt: " + JSON.stringify(holdButton));
  const downKey = await session.waitLogEntry((e) => e.kind === "fixture" && e.event === "keydown" && e.keyValue === 16 && e.shift === true);
  const downButton = await session.waitLogEntry((e) => e.kind === "fixture" && e.event === "mousedown" && e.button === "left");
  const heldInputs = session.readLog().filter((e) => e.kind === "input");
  assert.ok(heldInputs.some((e) => e.action === "key_down" && e.key === "Shift"));
  assert.ok(heldInputs.some((e) => e.action === "button_down" && e.button === "left"));
  console.log("[native] held inputs before focus loss: key Shift + button left (fixture saw keydown Shift and mousedown left)");

  // The helper owns a second (distractor) window. Writing "blur" to the
  // private trigger file gives that window the foreground; no other window is
  // touched and no input is sent to it.
  session.triggerBlur();
  const distractor = await session.waitLogEntry((e) => e.kind === "distractor" && e.foreground === true, 4000);
  assert.equal(distractor.entry.foreground, true);
  const focusEvent = await session.waitMessage((m) => m.type === "event" && m.kind === "scene" && m.foreground === false && m.epoch >= epoch + 1, 5000);
  assert.ok(focusEvent.epoch > epoch);
  // The helper lifts held input before it reports the state change. The
  // keyup may reach the new foreground (the helper-owned distractor) and the
  // mouseup goes to the capture window, so the helper release log is the
  // authoritative record of what SendInput lifted.
  const releasedState = await session.waitLogEntry((e) => e.kind === "state" && Array.isArray(e.released) && e.released.includes("button:left") && e.released.includes("key:Shift"));
  assert.ok(releasedState.entry.released.includes("key:Shift"));
  assert.ok(releasedState.entry.released.includes("button:left"));
  const releaseNothing = await session.request({ type: "release", keys: null, buttons: null });
  assert.deepEqual(releaseNothing.released, [], "focus loss already lifted both held inputs");
  const eventsAfterBlur = session.readLog().slice(releasedState.index).filter((e) => e.kind === "fixture" && (e.event === "keyup" || e.event === "mouseup"));
  console.log("[native] fixture events observed right after focus change: " + JSON.stringify(eventsAfterBlur.map((e) => e.event + (e.keyCode ? ":" + e.keyCode : e.button ? ":" + e.button : ""))));
  const backgroundScene = await session.request({ type: "scene" });
  assert.equal(backgroundScene.foreground, false);
  assert.equal(backgroundScene.visible, true);
  assert.ok(backgroundScene.epoch >= focusEvent.epoch);
  console.log("[native] focus loss: distractor foreground=true; scene epoch=" + backgroundScene.epoch + " foreground=false; helper released " + JSON.stringify(releasedState.entry.released) + "; follow-up release returned " + JSON.stringify(releaseNothing.released));

  // While the target is background, acts are rejected and no input is sent.
  const inputCountBefore = session.readLog().filter((e) => e.kind === "input").length;
  const rejected = await session.request({ type: "act", op: "move", epoch: backgroundScene.epoch, at: { x: 50, y: 50 } });
  assert.equal(rejected.status, "rejected", "background act receipt: " + JSON.stringify(rejected));
  assert.equal(rejected.code, "not_foreground");
  await delay(150);
  assert.equal(session.readLog().filter((e) => e.kind === "input").length, inputCountBefore, "no input was injected while background");

  // Bring the configured target back with focus, then continue with a new epoch.
  session.clearTrigger();
  await delay(120);
  const focus = await session.request({ type: "act", op: "focus", epoch: backgroundScene.epoch });
  assert.equal(focus.status, "applied", "focus receipt: " + JSON.stringify(focus));
  const restoredEvent = await session.waitMessage((m) => m.type === "event" && m.kind === "scene" && m.foreground === true && m.epoch > backgroundScene.epoch, 5000);
  const restoredScene = await session.ownWindow();
  assert.equal(restoredScene.foreground, true);
  const moveBack = await session.request({ type: "act", op: "move", epoch: restoredScene.epoch, at: { x: 60, y: 70 } });
  assert.equal(moveBack.status, "applied", "move after focus: " + JSON.stringify(moveBack));
  const backDev = { x: devX(60), y: devY(70) };
  const backEvent = await session.waitLogEntry((e) => e.kind === "fixture" && e.event === "mousemove" && near(e.x, backDev.x, 2) && near(e.y, backDev.y, 2), 4000);
  assert.ok(backEvent.entry.t >= 0);
  console.log("[native] focus restored: scene epoch=" + restoredScene.epoch + " foreground=true; move applied and fixture saw (" + backEvent.entry.x + "," + backEvent.entry.y + ")");

  const { init: initAgain, exitLog } = await finishCleanly(session);
  assert.equal(exitLog.pid, initAgain.pid);
  assert.equal(exitLog.cursorRestored, true, "cursor restored on exit");
  if (exitLog.foregroundRestoreApplicable) {
    assert.equal(exitLog.foregroundRestored, true, "previous foreground restored on exit");
  } else {
    console.log("[native] previous foreground was no longer a usable window; restore not applicable");
  }
  assert.deepEqual(exitLog.released, []);
  console.log("[native] focus-loss cleanup helper exited; cursorRestored=" + exitLog.cursorRestored + " foregroundRestoreApplicable=" + exitLog.foregroundRestoreApplicable + " foregroundRestored=" + exitLog.foregroundRestored);
});

test("opt-in native: drag focus loss and estop return uncertain, report steps and really release the button", { skip: SKIP }, async (t) => {
  const session = await openSession(t, { stepDelayMs: 100 });
  const scene = await session.ownWindow();
  const init = await session.initInfo();
  const dpr = scene.viewport.dpr;
  const epoch = scene.epoch;
  const devX = (css) => Math.max(0, Math.min(Math.round(css * dpr), init.state.width - 1));
  const devY = (css) => Math.max(0, Math.min(Math.round(css * dpr), init.state.height - 1));
  const near = (a, b, tolerance = 2) => Math.abs(a - b) <= tolerance;

  // ---- Focus loss in the middle of a drag --------------------------------
  const fromCss = { x: 30, y: 60 };
  const toCss = { x: 330, y: 60 }; // distance 300 CSS px -> 19 steps
  const fromDev = { x: devX(fromCss.x), y: devY(fromCss.y) };
  const toDev = { x: devX(toCss.x), y: devY(toCss.y) };
  const fromScreenX = init.state.originX + fromDev.x;
  const toScreenX = init.state.originX + toDev.x;
  const drag = session.request({ type: "act", op: "drag", epoch, from: fromCss, at: toCss, button: "left", hold_ms: 0 }, 9000);
  const startEntry = await session.waitLogEntry((e) => e.kind === "input" && e.action === "move_down" && e.button === "left" && near(e.cursor.x, fromScreenX, 2), 4000);
  await session.waitLogEntry((e, i) => i > startEntry.index && e.kind === "input" && e.action === "move" && e.cursor.x > fromScreenX + 8 && e.cursor.x < toScreenX, 4000);
  session.triggerBlur();
  const focusReceipt = await drag;
  assert.equal(focusReceipt.status, "uncertain", "drag focus-loss receipt: " + JSON.stringify(focusReceipt));
  assert.equal(focusReceipt.code, "epoch_mismatch");
  const focusSteps = focusReceipt.detail.match(/after (\d+) of 19 steps/);
  assert.ok(focusSteps, "detail reports completed steps: " + focusReceipt.detail);
  assert.ok(Number(focusSteps[1]) >= 1 && Number(focusSteps[1]) < 19, "drag stopped before reaching the destination: " + focusReceipt.detail);
  assert.match(focusReceipt.detail, /the destination was not reached/);
  assert.match(focusReceipt.detail, /the button left was released/);
  const releasedDrag = await session.waitLogEntry((e) => e.kind === "state" && Array.isArray(e.released) && e.released.includes("button:left"), 4000);
  const upAfterBlur = await session.waitLogEntry((e, i) => i >= releasedDrag.index && e.kind === "fixture" && e.event === "mouseup" && e.button === "left", 4000);
  assert.ok(upAfterBlur.entry.t >= releasedDrag.entry.t);
  const inputAfterFocusLoss = session.readLog().filter((e) => e.kind === "input" && e.t > releasedDrag.entry.t);
  assert.equal(inputAfterFocusLoss.filter((e) => e.action === "move").length, 0, "no further drag moves after focus loss");
  const lastMove = session.readLog().filter((e) => e.kind === "input" && e.action === "move").at(-1);
  assert.ok(lastMove.cursor.x < toScreenX - 5, "the drag did not reach the destination before stopping");
  console.log("[native] drag focus loss: receipt=uncertain/epoch_mismatch; detail=" + focusReceipt.detail + "; fixture mouseup at t=" + upAfterBlur.entry.t + "; last move x=" + lastMove.cursor.x + " < destination x=" + toScreenX);

  // Clear the trigger, bring the target back, continue.
  session.clearTrigger();
  await delay(120);
  const backgroundScene = await session.request({ type: "scene" });
  const focus = await session.request({ type: "act", op: "focus", epoch: backgroundScene.epoch });
  assert.equal(focus.status, "applied", "focus after drag focus loss: " + JSON.stringify(focus));
  await session.waitMessage((m) => m.type === "event" && m.kind === "scene" && m.foreground === true, 5000);
  const refocused = await session.ownWindow();
  assert.equal(refocused.foreground, true);
  const nothingHeld = await session.request({ type: "release", keys: null, buttons: null });
  assert.deepEqual(nothingHeld.released, [], "the drag button was lifted by the focus-loss cleanup");

  // ---- estop in the middle of a drag -------------------------------------
  const from2 = { x: 40, y: 120 };
  const to2 = { x: 340, y: 120 }; // distance 300 CSS px -> 19 steps
  const from2Dev = { x: devX(from2.x), y: devY(from2.y) };
  const to2Dev = { x: devX(to2.x), y: devY(to2.y) };
  const from2ScreenX = init.state.originX + from2Dev.x;
  const to2ScreenX = init.state.originX + to2Dev.x;
  const drag2 = session.request({ type: "act", op: "drag", epoch: refocused.epoch, from: from2, at: to2, button: "left", hold_ms: 0 }, 9000);
  const start2 = await session.waitLogEntry((e) => e.kind === "input" && e.action === "move_down" && e.button === "left" && near(e.cursor.x, from2ScreenX, 2) && e.t > (lastMove ? lastMove.t : 0), 5000);
  await session.waitLogEntry((e, i) => i > start2.index && e.kind === "input" && e.action === "move" && e.cursor.x > from2ScreenX + 8 && e.cursor.x < to2ScreenX, 4000);
  const stopStart = Date.now();
  session.raw({ type: "estop", reason: "native test estop" });
  const stopReceipt = await drag2;
  const stopElapsed = Date.now() - stopStart;
  assert.ok(stopElapsed < 600, "estop is immediate and does not wait through drag steps (elapsed " + stopElapsed + " ms)");
  assert.equal(stopReceipt.status, "uncertain", "drag estop receipt: " + JSON.stringify(stopReceipt));
  assert.equal(stopReceipt.code, "estop");
  assert.match(stopReceipt.detail, /interrupted by estop: native test estop/);
  const stopSteps = stopReceipt.detail.match(/after (\d+) of 19 steps/);
  assert.ok(stopSteps, "detail reports completed steps: " + stopReceipt.detail);
  assert.ok(Number(stopSteps[1]) >= 1 && Number(stopSteps[1]) < 19);
  assert.match(stopReceipt.detail, /the destination was not reached/);
  assert.match(stopReceipt.detail, /the button left was released/);
  const releasedStop = await session.waitLogEntry((e) => (e.kind === "stop" || e.kind === "release") && Array.isArray(e.released) && e.released.includes("button:left"), 4000);
  const upAfterStop = await session.waitLogEntry((e, i) => i >= releasedStop.index && e.kind === "fixture" && e.event === "mouseup" && e.button === "left", 4000);
  assert.ok(upAfterStop.entry.t >= releasedStop.entry.t);
  const inputsAfterStop = session.readLog().filter((e) => e.kind === "input" && e.t > releasedStop.entry.t);
  assert.equal(inputsAfterStop.filter((e) => e.action === "move").length, 0, "no further drag moves after estop");
  const releasePostEstop = await session.request({ type: "release", keys: null, buttons: null });
  assert.deepEqual(releasePostEstop.released, [], "estop already lifted the button");
  const later = await session.request({ type: "act", op: "move", epoch: refocused.epoch, at: { x: 5, y: 5 } });
  assert.equal(later.status, "rejected");
  assert.equal(later.code, "estop");
  const logWarn = await session.waitMessage((m) => m.type === "log" && /^estop \(native test estop\): released/.test(m.msg), 4000);
  assert.match(logWarn.msg, /button:left/);
  await delay(250);
  assert.equal(session.readLog().filter((e) => e.kind === "input" && e.t > releasedStop.entry.t && e.action === "move").length, 0, "estop latches; no automatic replay after estop");
  const helloAgain = await session.hello();
  assert.ok(helloAgain.caps, "hello still answers after estop");
  console.log("[native] drag estop: receipt=uncertain/estop in " + stopElapsed + " ms; detail=" + stopReceipt.detail + "; fixture mouseup at t=" + upAfterStop.entry.t + "; log=" + logWarn.msg);

  const { init: initAgain, exitLog } = await finishCleanly(session);
  assert.equal(exitLog.pid, initAgain.pid);
  assert.equal(exitLog.cursorRestored, true, "cursor restored after drag cleanup");
  if (exitLog.foregroundRestoreApplicable) {
    assert.equal(exitLog.foregroundRestored, true, "previous foreground restored");
  } else {
    console.log("[native] previous foreground was no longer a usable window; restore not applicable");
  }
  assert.deepEqual(exitLog.released, []);
  console.log("[native] drag cleanup helper exited; cursorRestored=" + exitLog.cursorRestored + " foregroundRestoreApplicable=" + exitLog.foregroundRestoreApplicable + " foregroundRestored=" + exitLog.foregroundRestored);
});
