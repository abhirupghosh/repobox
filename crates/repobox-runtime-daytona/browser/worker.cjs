'use strict';

const fs = require('node:fs/promises');
const path = require('node:path');
const net = require('node:net');
const crypto = require('node:crypto');
const { spawn, execFile } = require('node:child_process');
const { promisify } = require('node:util');
const exec = promisify(execFile);

const PRESETS = Object.freeze({
  phone: { width: 390, height: 844, device_scale_factor: 3 },
  laptop: { width: 1440, height: 900, device_scale_factor: 2 },
});
const UUID = '[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}';
const MAX_REQUEST = 512 * 1024;
const MAX_INPUT = 64 * 1024;
const MAX_TEXT = 24000;
const MAX_RUN_BYTES = 512 * 1024 * 1024;

class WorkerError extends Error {
  constructor(code, message) { super(message); this.code = code; }
}
function requireThat(ok, message, code = 'invalid_request') {
  if (!ok) throw new WorkerError(code, message);
}
function identifier(value, prefix) {
  requireThat(typeof value === 'string' && new RegExp(`^${prefix}_${UUID}$`).test(value), `Invalid ${prefix} identifier`);
  return value;
}
function string(value, name, max = 4096) {
  requireThat(typeof value === 'string' && value.length > 0 && Buffer.byteLength(value) <= max && !value.includes('\0'), `Invalid ${name}`);
  return value;
}
function bounded(value, max = MAX_TEXT) {
  return { text: value.slice(0, max), truncated: value.length > max };
}
function parseArgs(args) {
  requireThat(args.length === 6, 'Expected --root ROOT --session bs_UUID --preset phone|laptop');
  const values = {};
  for (let i = 0; i < args.length; i += 2) {
    requireThat(['--root', '--session', '--preset'].includes(args[i]) && !values[args[i]], 'Unknown or duplicate worker option');
    values[args[i]] = args[i + 1];
  }
  const root = string(values['--root'], 'root');
  requireThat(path.isAbsolute(root) && path.resolve(root) === root && root !== '/', 'Root must be an absolute normalized session directory');
  requireThat(Buffer.byteLength(path.join(root, 'control.sock')) < 104, 'Session socket path is too long');
  identifier(values['--session'], 'bs');
  requireThat(Object.hasOwn(PRESETS, values['--preset']), 'Unknown viewport preset');
  return { root, session: values['--session'], preset: values['--preset'] };
}
function locator(page, selector) {
  string(selector, 'locator', 2048);
  const role = /^role=([a-z]+)(?:\[name=("(?:[^"\\]|\\.)*"|[^\[\]"]+)\])?$/.exec(selector);
  if (role) return page.getByRole(role[1], role[2] ? { name: role[2].startsWith('"') ? JSON.parse(role[2]) : role[2], exact: true } : {});
  for (const [prefix, method] of [['label=', 'getByLabel'], ['text=', 'getByText'], ['placeholder=', 'getByPlaceholder'], ['testid=', 'getByTestId']]) {
    if (selector.startsWith(prefix)) {
      const value = string(selector.slice(prefix.length), 'locator value', 2048);
      return method === 'getByTestId' ? page[method](value) : page[method](value, { exact: true });
    }
  }
  requireThat(!selector.startsWith('role='), 'Role locator must use role=button[name="Name"]');
  return page.locator(selector);
}
function validateAction(request) {
  requireThat(Array.isArray(request.args) && request.args.length > 0 && request.args.length <= 5 && request.args.every(v => typeof v === 'string' && Buffer.byteLength(v) <= MAX_INPUT && !v.includes('\0')), 'Invalid action arguments');
  requireThat(request.args.reduce((size, value) => size + Buffer.byteLength(value), 0) <= MAX_INPUT, 'Action arguments exceed 64 KiB');
  const [command, ...args] = request.args;
  const counts = { goto: [1], snapshot: [0], click: [1], dblclick: [1], fill: [1, 2], type: [1, 2], press: [1, 2], hover: [1], select: [2], check: [1], uncheck: [1], scroll: [2, 3], wait: [1], get: [1, 2] };
  requireThat(Object.hasOwn(counts, command) && counts[command].includes(args.length), 'Unsupported action or argument count');
  if (request.stdin !== undefined) requireThat(['fill', 'type'].includes(command) && args.length === 1 && typeof request.stdin === 'string' && Buffer.byteLength(request.stdin) <= MAX_INPUT && !request.stdin.includes('\0'), 'stdin is only accepted as the value for fill/type');
  if (['fill', 'type'].includes(command)) requireThat(args.length === 2 || typeof request.stdin === 'string', 'Provide a value or stdin for fill/type');
  if (command === 'goto') {
    let url;
    try { url = new URL(args[0]); } catch { throw new WorkerError('invalid_request', 'Invalid navigation URL'); }
    requireThat(['http:', 'https:'].includes(url.protocol) && !url.username && !url.password, 'Navigation requires an HTTP(S) URL without credentials');
  }
  return { command, args };
}

// Chromium 148 prefs: components/password_manager/core/common/password_manager_pref_names.h
// and components/autofill/core/common/autofill_prefs.h. Kiosk hides the toolbar,
// but native save-password bubbles still render unless the profile opts out.
async function prepareProfile(root) {
  const profile = path.join(root, 'profile');
  await fs.mkdir(profile, { mode: 0o700 });
  const directory = path.join(profile, 'Default');
  await fs.mkdir(directory, { mode: 0o700 });
  await fs.writeFile(path.join(directory, 'Preferences'), JSON.stringify({
    credentials_enable_service: false,
    profile: { password_manager_leak_detection: false },
    autofill: { profile_enabled: false, credit_card_enabled: false },
  }) + '\n', { flag: 'wx', mode: 0o600 });
  return profile;
}

function childExit(child) {
  const result = new Promise(resolve => {
    child.once('error', () => resolve({ code: null, failed: true }));
    child.once('close', (code, signal) => resolve({ code, signal }));
  });
  return result;
}
async function terminate(child, done, signal = 'SIGTERM') {
  if (!child || child.exitCode !== null || child.signalCode !== null) return;
  child.kill(signal);
  let timer;
  await Promise.race([done, new Promise(resolve => { timer = setTimeout(resolve, 5000); })]);
  clearTimeout(timer);
  if (child.exitCode === null && child.signalCode === null) { child.kill('SIGKILL'); await done; }
}

// This overlay is fixed code: caller text is assigned through textContent only.
function installOverlay() {
  if (window.top !== window || document.getElementById('__repobox_capture')) return;
  const attach = () => {
    if (!document.documentElement || document.getElementById('__repobox_capture')) return;
    const host = document.createElement('div');
    host.id = '__repobox_capture';
    host.style.cssText = 'all:initial;position:fixed;left:0;top:0;width:0;height:0;z-index:2147483647;pointer-events:none';
    const shadow = host.attachShadow({ mode: 'open' });
    const cursor = document.createElement('div');
    cursor.style.cssText = 'position:fixed;left:20px;top:20px;width:12px;height:18px;clip-path:polygon(0 0,0 100%,35% 72%,65% 100%,85% 88%,55% 62%,100% 62%);background:#111;filter:drop-shadow(1px 1px 1px white);pointer-events:none';
    shadow.append(cursor);
    document.documentElement.append(host);
    document.addEventListener('mousemove', e => { cursor.style.left = `${e.clientX}px`; cursor.style.top = `${e.clientY}px`; }, true);
  };
  attach();
  document.addEventListener('DOMContentLoaded', attach, { once: true });
}

class Worker {
  constructor(options) {
    Object.assign(this, options);
    this.viewport = PRESETS[this.preset];
    this.queue = Promise.resolve();
    this.active = null;
    this.closing = false;
    this.sockets = new Set();
    this.typedValues = new Set();
  }
  enqueue(fn) {
    const result = this.queue.then(fn);
    this.queue = result.catch(() => {});
    return result;
  }
  async init() {
    process.umask(0o077);
    await fs.mkdir(this.root, { recursive: true, mode: 0o700 });
    const stat = await fs.lstat(this.root);
    requireThat(stat.isDirectory() && !stat.isSymbolicLink() && stat.uid === process.getuid() && await fs.realpath(this.root) === this.root, 'Unsafe session directory');
    await fs.chmod(this.root, 0o700);
    this.lock = await fs.open(path.join(this.root, 'worker.lock'), 'wx', 0o600).catch(() => { throw new WorkerError('session_exists', 'Session directory already has a worker lock'); });
    await this.lock.writeFile(String(process.pid));
    await fs.mkdir(path.join(this.root, 'runs'), { mode: 0o700 });
    const { width, height, device_scale_factor: dpr } = this.viewport;
    this.raster = { width: width * dpr, height: height * dpr };
    this.xvfb = spawn('Xvfb', ['-displayfd', '3', '-screen', '0', `${this.raster.width}x${this.raster.height}x24`, '-nolisten', 'tcp', '-noreset'], { stdio: ['ignore', 'ignore', 'ignore', 'pipe'] });
    this.xvfbDone = childExit(this.xvfb);
    this.display = await new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new WorkerError('display_failed', 'Display did not become ready')), 15000);
      this.xvfb.stdio[3].once('data', data => { clearTimeout(timer); const number = data.toString().trim(); /^\d+$/.test(number) ? resolve(`:${number}`) : reject(new WorkerError('display_failed', 'Invalid display allocation')); });
      this.xvfbDone.then(() => { clearTimeout(timer); reject(new WorkerError('display_failed', 'Display stopped')); });
    });
    const profile = await prepareProfile(this.root);
    const { chromium } = require('playwright');
    this.context = await chromium.launchPersistentContext(profile, {
      headless: false, viewport: null,
      env: { ...process.env, DISPLAY: this.display },
      args: [`--force-device-scale-factor=${dpr}`, `--window-size=${width},${height}`, '--window-position=0,0', '--kiosk', '--hide-scrollbars'],
      ignoreDefaultArgs: ['--enable-automation'],
    });
    this.context.setDefaultTimeout(10000);
    this.context.setDefaultNavigationTimeout(30000);
    await this.context.addInitScript(installOverlay);
    this.page = this.context.pages()[0] || await this.context.newPage();
    this.context.on('page', page => { if (page !== this.page) page.close().catch(() => {}); });
    this.page.on('dialog', dialog => dialog.dismiss().catch(() => {}));
    for (const event of ['crash', 'close']) this.page.on(event, () => { if (this.active) this.active.captureFault = event; if (!this.closing) this.enqueue(() => this.close(event === 'crash' ? 'page_crashed' : 'page_closed')).catch(() => {}); });
    const cdp = await this.context.newCDPSession(this.page);
    await cdp.send('Emulation.setDeviceMetricsOverride', { width, height, deviceScaleFactor: dpr, mobile: this.preset === 'phone', screenWidth: width, screenHeight: height });
    await cdp.send('Emulation.setTouchEmulationEnabled', { enabled: this.preset === 'phone', maxTouchPoints: 1 });
    await this.page.evaluate(installOverlay);
    this.context.on('close', () => { if (this.active) this.active.captureFault = 'browser_closed'; if (!this.closing) this.enqueue(() => this.close('browser_closed')).catch(() => {}); });
    this.xvfbDone.then(() => { if (this.active) this.active.captureFault = 'display_closed'; if (!this.closing) this.enqueue(() => this.close('display_closed')).catch(() => {}); });
    this.server = net.createServer(socket => this.accept(socket));
    this.socketPath = path.join(this.root, 'control.sock');
    await new Promise((resolve, reject) => { this.server.once('error', reject); this.server.listen(this.socketPath, resolve); });
    await fs.chmod(this.socketPath, 0o600);
  }
  accept(socket) {
    this.sockets.add(socket);
    socket.on('close', () => this.sockets.delete(socket));
    socket.on('error', () => {});
    socket.setTimeout(60000, () => socket.destroy());
    let input = Buffer.alloc(0), received = false;
    socket.on('data', chunk => {
      if (received) return socket.destroy();
      input = Buffer.concat([input, chunk]);
      if (input.length > MAX_REQUEST) { received = true; socket.end(JSON.stringify({ ok: false, error: { code: 'invalid_request', message: 'Request exceeds byte limit' } }) + '\n'); return; }
      const newline = input.indexOf(10);
      if (newline < 0) return;
      received = true;
      let request;
      try { requireThat(newline === input.length - 1, 'One request per connection'); request = JSON.parse(input.subarray(0, newline).toString('utf8')); }
      catch { socket.end(JSON.stringify({ ok: false, error: { code: 'invalid_request', message: 'Invalid JSON request' } }) + '\n'); return; }
      this.enqueue(async () => {
        let response;
        try {
          requireThat(request && typeof request === 'object' && !Array.isArray(request), 'Expected request object');
          string(request.request_id, 'request_id', 128);
          requireThat(!this.closing, 'Session is closing', 'session_closed');
          response = { ok: true, data: await this.handle(request) };
        } catch (error) {
          // Playwright errors contain locator values and typed text. Never return them.
          response = { ok: false, error: { code: error instanceof WorkerError ? error.code : 'operation_failed', message: error instanceof WorkerError ? error.message : 'Browser operation failed; inspect the current page before retrying' } };
        }
        socket.end(JSON.stringify(response) + '\n');
        if (request.method === 'close' && response.ok) await this.close('session_closed');
      }).catch(() => socket.destroy());
    });
  }
  async handle(request) {
    switch (request.method) {
      case 'status': return { session_id: this.session, preset: this.preset, status: 'ready', viewport: this.viewport, active_run_id: this.active?.manifest.id || null, recording: Boolean(this.active), render_metrics: await this.page.evaluate(() => ({ inner_width: innerWidth, inner_height: innerHeight, device_scale_factor: devicePixelRatio, screen_width: screen.width, screen_height: screen.height })) };
      case 'action': return { ...await this.action(request), recording: Boolean(this.active), active_run_id: this.active?.manifest.id || null };
      case 'record.start': return this.startRecord(request);
      case 'record.stop': {
        identifier(request.run_id, 'ev');
        if (this.active?.manifest.id === request.run_id) return this.finishRecord(this.active, 'stopped');
        const manifest = await this.viewRecord(request.run_id);
        requireThat(manifest.status !== 'recording', 'Run is no longer owned by a live recorder', 'not_recording');
        return manifest;
      }
      case 'record.screenshot': return this.screenshot(request);
      case 'record.annotate': return this.annotate(request);
      case 'record.view': identifier(request.run_id, 'ev'); return this.viewRecord(request.run_id);
      case 'close': requireThat(!this.active, 'Stop and retrieve the active evidence run before closing', 'already_recording'); return { session_id: this.session, status: 'closed' };
      default: throw new WorkerError('invalid_request', 'Unknown worker method');
    }
  }
  outputText(text) {
    for (const value of [...this.typedValues].sort((a, b) => b.length - a.length)) text = text.split(value).join('[redacted]');
    return { ...bounded(text), recording: Boolean(this.active), active_run_id: this.active?.manifest.id || null };
  }
  recordingLive(id) {
    const run = this.active;
    return run?.manifest.id === id && run.manifest.status === 'recording' && !run.stopping && !run.stopReason && !run.captureFault && run.child?.exitCode === null && run.child?.signalCode === null;
  }
  async action(request) {
    const required = request.recording_run_id;
    if (required !== undefined) {
      identifier(required, 'ev');
      requireThat(this.recordingLive(required), 'The required evidence run is not actively recording; no action was performed', 'recording_required');
    }
    let result;
    try { result = await this.executeAction(request); }
    catch (error) {
      if (required !== undefined && !this.recordingLive(required)) throw new WorkerError('recording_interrupted', 'Recording stopped during the action; the action may have completed. Observe the page before retrying');
      throw error;
    }
    if (required !== undefined) requireThat(this.recordingLive(required), 'Recording stopped during the action; the action may have completed. Observe the page before retrying', 'recording_interrupted');
    return result;
  }
  async executeAction(request) {
    const { command, args } = validateAction(request);
    const target = () => locator(this.page, args[0]);
    if (['fill', 'type'].includes(command) && (request.stdin ?? args[1])) {
      const value = request.stdin ?? args[1];
      requireThat(this.typedValues.has(value) || this.typedValues.size < 256, 'Session text input budget exceeded');
      this.typedValues.add(value);
    }
    switch (command) {
      case 'goto': await this.page.goto(args[0], { waitUntil: 'domcontentloaded' }); break;
      case 'snapshot': return { ...this.outputText(await this.page.locator('body').ariaSnapshot()), format: 'aria', locator_syntax: ['role=button[name="Save"]', 'label=Email', 'text=Continue', 'placeholder=Search', 'testid=submit', 'CSS selector'] };
      case 'click': await target().click(); break;
      case 'dblclick': await target().dblclick(); break;
      case 'fill': await target().fill(request.stdin ?? args[1]); break;
      case 'type': await target().focus(); await this.page.keyboard.insertText(request.stdin ?? args[1]); break;
      case 'press': args.length === 1 ? await this.page.keyboard.press(args[0]) : await target().press(args[1]); break;
      case 'hover': await target().hover(); break;
      case 'select': await target().selectOption(args[1]); break;
      case 'check': await target().check(); break;
      case 'uncheck': await target().uncheck(); break;
      case 'scroll': {
        const [x, y] = args.slice(0, 2).map(Number);
        requireThat(args.slice(0, 2).every(value => /^-?\d+$/.test(value)) && Number.isSafeInteger(x) && Number.isSafeInteger(y) && Math.abs(x) <= 10000 && Math.abs(y) <= 10000, 'Scroll requires integer X Y deltas between -10000 and 10000');
        if (args[2]) await locator(this.page, args[2]).hover();
        else await this.page.mouse.move(this.viewport.width / 2, this.viewport.height / 2);
        await this.page.mouse.wheel(x, y);
        break;
      }
      case 'wait': {
        if (/^\d+$/.test(args[0])) { const ms = Number(args[0]); requireThat(ms <= 10000, 'Wait duration must be at most 10000ms'); await new Promise(resolve => setTimeout(resolve, ms)); }
        else await target().waitFor({ state: 'visible' });
        break;
      }
      case 'get': {
        requireThat(['url', 'title', 'text', 'value', 'count', 'visible', 'enabled', 'checked'].includes(args[0]), 'Unsupported get property');
        if (args[0] === 'url') { const url = new URL(this.page.url()); url.search = ''; url.hash = ''; return this.outputText(url.toString()); }
        if (args[0] === 'title') return this.outputText(await this.page.title());
        requireThat(args.length === 2, 'Get property needs a locator');
        const item = locator(this.page, args[1]);
        if (args[0] === 'text') return this.outputText(await item.innerText());
        if (args[0] === 'value') return { redacted: true };
        return { value: await item[{ count: 'count', visible: 'isVisible', enabled: 'isEnabled', checked: 'isChecked' }[args[0]]]() };
      }
    }
    return { action: command, completed: true, recording: Boolean(this.active), active_run_id: this.active?.manifest.id || null, inverse: 'Browser interactions cannot be automatically undone' };
  }
  async viewRecord(id) {
    const file = path.join(this.root, 'runs', id, 'manifest.json');
    const stat = await fs.lstat(file);
    requireThat(stat.isFile() && !stat.isSymbolicLink() && stat.size <= 131072, 'Invalid manifest file');
    return JSON.parse(await fs.readFile(file, 'utf8'));
  }
  async saveManifest(run) {
    const temp = path.join(run.dir, 'manifest.json.tmp');
    await fs.writeFile(temp, JSON.stringify(run.manifest, null, 2) + '\n', { mode: 0o600 });
    await fs.rename(temp, path.join(run.dir, 'manifest.json'));
  }
  async startRecord(request) {
    identifier(request.run_id, 'ev');
    requireThat(!this.active, 'A recording is already active', 'already_recording');
    const seconds = request.max_seconds ?? 180;
    requireThat(Number.isInteger(seconds) && seconds >= 1 && seconds <= 600, 'max_seconds must be 1–600');
    const dir = path.join(this.root, 'runs', request.run_id);
    await fs.mkdir(dir, { mode: 0o700 }).catch(() => { throw new WorkerError('run_exists', 'Run directory already exists'); });
    const run = { dir, manifest: { schema_version: 1, id: request.run_id, session_id: this.session, preset: this.preset, status: 'recording', created_at: new Date().toISOString(), viewport: this.viewport, artifacts: [] }, stopping: false };
    this.active = run;
    await this.saveManifest(run);
    run.child = spawn('ffmpeg', ['-y', '-hide_banner', '-loglevel', 'error', '-f', 'x11grab', '-draw_mouse', '0', '-framerate', '30', '-video_size', `${this.raster.width}x${this.raster.height}`, '-i', `${this.display}.0`, '-t', String(seconds), '-fs', String(MAX_RUN_BYTES), '-c:v', 'libx264', '-preset', 'veryfast', '-crf', '18', '-pix_fmt', 'yuv420p', '-threads', '2', '-movflags', '+faststart', '-stats_period', '0.1', '-progress', 'pipe:3', path.join(dir, 'video.mp4')], { stdio: ['pipe', 'ignore', 'ignore', 'pipe'] });
    run.child.stdin.on('error', () => {});
    run.done = childExit(run.child);
    try {
      await new Promise((resolve, reject) => {
        let progress = '';
        const timer = setTimeout(() => reject(new WorkerError('capture_failed', 'Capture did not produce its first frame')), 15000);
        run.child.stdio[3].on('data', data => {
          progress = (progress + data.toString()).slice(-4096);
          if (/frame=\s*[1-9]\d*\s/.test(progress)) { clearTimeout(timer); resolve(); }
        });
        run.done.then(result => { clearTimeout(timer); reject(new WorkerError('capture_failed', result.code === 0 ? 'Capture ended before becoming ready' : 'Capture process failed')); });
      });
    } catch (error) {
      await terminate(run.child, run.done);
      run.manifest.status = 'incomplete'; run.manifest.stop_reason = 'capture_start_failed'; run.manifest.ended_at = new Date().toISOString();
      await this.saveManifest(run); this.active = null; throw error;
    }
    run.timer = setTimeout(() => { if (!run.stopping) { run.stopReason = 'max_duration'; run.child.stdin.end('q\n'); } }, seconds * 1000);
    run.sizeTimer = setInterval(async () => {
      if (run.stopping || run.checkingSize) return;
      run.checkingSize = true;
      try {
        const stat = await fs.stat(path.join(run.dir, 'video.mp4'));
        if (stat.size + run.manifest.artifacts.reduce((sum, artifact) => sum + artifact.bytes, 0) >= MAX_RUN_BYTES - 1024 * 1024) {
          run.stopReason = 'size_limit'; run.child.stdin.end('q\n');
        }
      } catch {} finally { run.checkingSize = false; }
    }, 250);
    run.done.then(result => {
      if (!run.stopping) this.enqueue(async () => {
        const stat = await fs.stat(path.join(run.dir, 'video.mp4')).catch(() => ({ size: 0 }));
        const reason = result.code !== 0 ? 'capture_failed' : run.stopReason || (stat.size >= MAX_RUN_BYTES - 1024 * 1024 ? 'size_limit' : 'max_duration');
        return this.finishRecord(run, reason, false);
      }).catch(() => {});
    });
    return run.manifest;
  }
  async artifact(run, filename, kind) {
    const file = path.join(run.dir, filename);
    const stat = await fs.lstat(file);
    requireThat(stat.isFile() && !stat.isSymbolicLink() && stat.size > 0, 'Capture output is missing', 'capture_failed');
    const { stdout } = await exec('ffprobe', ['-v', 'error', '-select_streams', 'v:0', '-show_entries', 'stream=codec_name,width,height:format=duration', '-of', 'json', file], { timeout: 15000, maxBuffer: 65536 });
    const info = JSON.parse(stdout), stream = info.streams?.[0];
    requireThat(stream?.width === this.raster.width && stream?.height === this.raster.height && (kind !== 'video' || (stream.codec_name === 'h264' && Number(info.format?.duration) > 0)), 'Capture dimensions or encoding are invalid', 'capture_failed');
    const hash = crypto.createHash('sha256');
    const handle = await fs.open(file);
    try { for await (const chunk of handle.createReadStream()) hash.update(chunk); } finally { await handle.close(); }
    return { id: `${kind}_${crypto.randomUUID()}`, kind, filename, sha256: hash.digest('hex'), bytes: stat.size, width: stream.width, height: stream.height };
  }
  async finishRecord(run, reason, stop = true) {
    if (run.stopping) return run.manifest;
    run.stopping = true;
    clearTimeout(run.timer);
    clearInterval(run.sizeTimer);
    if (['stopped', 'max_duration'].includes(reason)) reason = run.stopReason || reason;
    let result;
    if (stop && run.child.exitCode === null && run.child.signalCode === null) {
      run.child.stdin.end('q\n');
      let timer;
      result = await Promise.race([run.done, new Promise(resolve => { timer = setTimeout(() => resolve(null), 15000); })]);
      clearTimeout(timer);
      if (!result) { await terminate(run.child, run.done); reason = 'capture_stop_timeout'; }
    } else result = await run.done;
    try {
      requireThat(result?.code === 0, 'Capture process did not finish successfully', 'capture_failed');
      run.manifest.artifacts.push(await this.artifact(run, 'video.mp4', 'video'));
      run.manifest.status = ['stopped', 'max_duration', 'size_limit', 'session_closed'].includes(reason) ? 'complete' : 'incomplete';
    } catch { run.manifest.status = 'incomplete'; if (reason === 'stopped') reason = 'capture_validation_failed'; }
    run.manifest.stop_reason = reason;
    run.manifest.ended_at = new Date().toISOString();
    await this.saveManifest(run);
    if (this.active === run) this.active = null;
    return run.manifest;
  }
  currentRun(request) {
    identifier(request.run_id, 'ev');
    requireThat(this.active?.manifest.id === request.run_id && !this.active.stopping, 'Run is not recording', 'not_recording');
    return this.active;
  }
  async screenshot(request) {
    const run = this.currentRun(request);
    requireThat(run.manifest.artifacts.length < 49, 'Run screenshot limit reached');
    const video = await fs.stat(path.join(run.dir, 'video.mp4'));
    const used = video.size + run.manifest.artifacts.reduce((sum, artifact) => sum + artifact.bytes, 0);
    requireThat(used + this.raster.width * this.raster.height * 4 + 65536 < MAX_RUN_BYTES, 'Run output size limit reached', 'output_limit');
    if (request.label != null) string(request.label, 'label', 500);
    const filename = `screenshot-${crypto.randomUUID()}.png`;
    await exec('ffmpeg', ['-y', '-v', 'error', '-f', 'x11grab', '-draw_mouse', '0', '-video_size', `${this.raster.width}x${this.raster.height}`, '-i', `${this.display}.0`, '-frames:v', '1', '-threads', '1', path.join(run.dir, filename)], { timeout: 15000, maxBuffer: 65536 });
    const artifact = await this.artifact(run, filename, 'image');
    if (request.label != null) artifact.label = request.label;
    run.manifest.artifacts.push(artifact);
    await this.saveManifest(run);
    return run.manifest;
  }
  async annotate(request) {
    this.currentRun(request);
    string(request.text, 'annotation', 500);
    const duration = request.duration_ms ?? 2500;
    requireThat(Number.isInteger(duration) && duration >= 100 && duration <= 30000, 'Annotation duration must be 100–30000ms');
    await this.page.evaluate(({ text, duration }) => {
      const root = document.getElementById('__repobox_capture')?.shadowRoot;
      if (!root) throw new Error('Overlay unavailable');
      root.querySelector('[data-annotation]')?.remove();
      const note = document.createElement('div'); note.dataset.annotation = 'true';
      note.style.cssText = 'position:fixed;left:16px;right:16px;bottom:24px;padding:12px 16px;border-radius:8px;background:rgba(20,20,20,.92);color:white;font:16px/1.4 system-ui;white-space:pre-wrap;overflow-wrap:anywhere;pointer-events:none';
      note.textContent = text; root.append(note); setTimeout(() => note.remove(), duration);
    }, { text: request.text, duration });
    return { annotated: true, duration_ms: duration };
  }
  async close(reason = 'session_closed') {
    if (this.closing) return;
    this.closing = true;
    if (this.active) await this.finishRecord(this.active, reason).catch(() => {});
    if (this.server) this.server.close();
    for (const socket of this.sockets) socket.end();
    if (this.context) await this.context.close().catch(() => {});
    await terminate(this.xvfb, this.xvfbDone);
    if (this.lock) { await this.lock.close(); await fs.unlink(path.join(this.root, 'worker.lock')).catch(() => {}); }
    if (this.socketPath) await fs.unlink(this.socketPath).catch(() => {});
  }
}

async function main() {
  const worker = new Worker(parseArgs(process.argv.slice(2)));
  for (const signal of ['SIGTERM', 'SIGINT']) process.once(signal, () => worker.enqueue(() => worker.close('worker_interrupted')).catch(() => {}));
  try { await worker.init(); }
  catch (error) { await worker.close('startup_failed'); throw error; }
}
if (require.main === module) main().catch(error => { process.stderr.write(JSON.stringify({ ok: false, error: { code: error instanceof WorkerError ? error.code : 'startup_failed', message: error instanceof WorkerError ? error.message : 'Browser worker startup failed' } }) + '\n'); process.exitCode = 1; });

module.exports = { MAX_REQUEST, MAX_INPUT, MAX_RUN_BYTES, Worker, WorkerError, PRESETS, prepareProfile, parseArgs, identifier, locator, validateAction, bounded };
