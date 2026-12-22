import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { runInNewContext } from 'node:vm';
import { setImmediate } from 'node:timers/promises';

const source = readFileSync(new URL('../src-tauri/src/viewer.js', import.meta.url), 'utf8');
const defaults = { enabled: true, mapping: ['Alt', 'Meta', 'Control'], lockFullscreen: true };

async function viewer(platform = 'macos', keyboard, auth = {}, webview) {
  const window = new EventTarget();
  window.top = window;
  window.chrome = { webview };
  const document = new EventTarget();
  document.hasFocus = () => true;
  const notices = [];
  document.body = { append: tip => notices.push(tip.textContent) };
  const timers = new Map();
  const stage = new EventTarget();
  stage.contains = () => true;
  stage.focus = () => { document.activeElement = stage; document.dispatchEvent(new Event('focusin')); };
  document.activeElement = stage;
  class KeyboardEvent extends Event {
    constructor(type, { code, key, metaKey = false, ctrlKey = false, altKey = false, shiftKey = false }) {
      super(type, { cancelable: true });
      Object.assign(this, { code, key, metaKey, ctrlKey, altKey, shiftKey });
    }
    getModifierState() { return false; }
  }
  const dom = { stage, connection: { hidden: true, style: {} }, panel: { open: false }, screen: new EventTarget(), ...auth };
  const signals = [];
  window.__TAURI__ = { core: { invoke: async (...args) => signals.push(args) } };
  let changed;
  document.getElementById = id => dom[id];
  document.createElement = () => ({ style: {}, append() {}, setAttribute() {}, remove() {} });
  const localStorage = { getItem: () => null };
  const set = detail => window.dispatchEvent(new CustomEvent('tr:keyboard', { detail }));
  runInNewContext(source, {
    window, document, navigator: { keyboard }, localStorage, Event, KeyboardEvent, URL, location: new URL('http://10.8.0.3:7444/'),
    queueMicrotask, setTimeout(fn, ms) { timers.set(ms, fn); return ms; }, clearTimeout(ms) { timers.delete(ms); },
    fetch: async () => ({ ok: true, json: async () => ({ platform }) }),
    MutationObserver: class { constructor(callback) { changed = callback; } observe() {} },
  });
  document.dispatchEvent(new Event('DOMContentLoaded'));
  set(defaults);
  await setImmediate();
  function send(type, code, flags = {}) {
    const e = Object.assign(new Event(type), {
      code, metaKey: false, altKey: false, ctrlKey: false, getModifierState: () => false, ...flags,
    });
    window.dispatchEvent(e);
    return e;
  }
  return { send, set, dom, localStorage, window, document, notices, timers, signals, changed };
}

test('only a playing remote picture with the connection overlay gone reports success, once', async () => {
  for (const overlayFirst of [true, false]) {
    const { dom, signals, changed } = await viewer('macos', null, { connection: { hidden: false } });
    const playing = () => dom.screen.dispatchEvent(new Event('playing'));
    assert.deepEqual(signals, []);
    dom.connection.hidden = overlayFirst;
    changed();
    Object.assign(dom.screen, { srcObject: {}, readyState: 1, videoWidth: 0 });
    playing();
    assert.deepEqual(signals, []);
    Object.assign(dom.screen, { readyState: 2, videoWidth: 1920 });
    playing();
    assert.equal(signals.length, overlayFirst ? 1 : 0);
    dom.connection.hidden = true;
    changed();
    playing();
    assert.deepEqual(signals, [['session_connected']]);
  }
});

test('Win capture only forwards inside a focused remote stage and clears on blur', async () => {
  const focus = [];
  const webview = Object.assign(new EventTarget(), { postMessage: msg => focus.push(msg) });
  const { send, set, window, dom, document } = await viewer('macos', null, {}, webview);
  // Model the capture phase before the viewer handles the stage event.
  dom.stage.dispatchEvent = event => window.dispatchEvent(event);
  const native = down => window.dispatchEvent(new CustomEvent('tr:win', { detail: { id: 1, code: 'MetaRight', down } }));
  const codes = [];
  for (const type of ['keydown', 'keyup']) window.addEventListener(type, e => codes.push(e.code));
  // Legacy preferences cannot turn off native viewer input.
  set({ ...defaults, captureWin: false });
  window.dispatchEvent(new CustomEvent('tr:win-status', { detail: { id: 1, error: 0 } }));
  native(true);
  native(true);
  send('keydown', 'MetaRight', { metaKey: true });
  assert.equal(send('wheel').altKey, true);
  assert.equal(send('keydown', 'ArrowLeft').altKey, true);
  native(false);
  assert.deepEqual(codes, ['AltRight', 'ArrowLeft', 'AltRight']);
  assert.equal(send('wheel').altKey, false);
  native(true);
  document.hasFocus = () => false;
  window.dispatchEvent(new Event('blur'));
  native(false);
  assert.deepEqual(focus, ['tr:win:focus:1', 'tr:win:focus:0']);
  assert.equal(send('keydown', 'KeyS').altKey, false);
  assert.deepEqual(codes, ['AltRight', 'ArrowLeft', 'AltRight', 'AltRight', 'KeyS']);
  document.hasFocus = () => true;
  dom.connection.hidden = false;
  window.dispatchEvent(new Event('focus'));
  assert.equal(focus.length, 2);
  dom.connection.hidden = true;
  window.dispatchEvent(new Event('focus'));
  const before = codes.slice();
  native(true); // A late event from the previous focus must not replay.
  assert.deepEqual(codes, before);
  window.dispatchEvent(new Event('pagehide'));
  assert.deepEqual(focus, ['tr:win:focus:1', 'tr:win:focus:0', 'tr:win:focus:2', 'tr:win:focus:0']);
});

test('unclaimed viewer focus retries until Windows confirms, never claims a form or a panel', async () => {
  const requests = [];
  const webview = Object.assign(new EventTarget(), { postMessage: msg => requests.push(msg) });
  const { set, window, document, dom, notices, timers } = await viewer('macos', null, {}, webview);
  const status = (id, error) => window.dispatchEvent(new CustomEvent('tr:win-status', { detail: { id, error } }));
  document.activeElement = document.body;
  set(defaults);
  assert.deepEqual(requests, ['tr:win:focus:1']);
  assert.deepEqual(notices, []);
  timers.get(300)();
  assert.equal(requests[1], 'tr:win:focus:1');
  timers.get(1200)();
  assert.match(notices.at(-1), /未收到 Windows 确认/);
  dom.stage.dispatchEvent(new Event('pointerdown'));
  assert.equal(requests[2], 'tr:win:focus:1');
  status(1, 1428);
  assert.match(notices.at(-1), /未接管.*1428/);
  window.dispatchEvent(new Event('tr:win-sync'));
  assert.equal(requests[3], 'tr:win:focus:1');
  status(1, 0);
  assert.equal(timers.has(300), false);
  assert.equal(notices.length, 2); // Acknowledgements are silent.
  document.activeElement = {};
  document.dispatchEvent(new Event('focusin'));
  assert.equal(requests[4], 'tr:win:focus:0');
  status(1, 50);
  dom.panel.open = true;
  dom.stage.focus();
  assert.equal(requests.length, 5);
  assert.equal(notices.length, 2);
  dom.panel.open = false;
  document.activeElement = document.body;
  document.dispatchEvent(new Event('focusout'));
  await setImmediate();
  assert.equal(requests[5], 'tr:win:focus:2');
  status(1, 0); // A previous registration must not acknowledge the new focus.
  assert.equal(timers.has(300), true);
});

test('worker exit releases a held Win and ignores late native input', async () => {
  const webview = Object.assign(new EventTarget(), { postMessage() {} });
  const { send, window, dom, notices } = await viewer('macos', null, {}, webview);
  dom.stage.dispatchEvent = event => window.dispatchEvent(event);
  const press = () => window.dispatchEvent(new CustomEvent('tr:win', { detail: { id: 1, code: 'MetaLeft', down: true } }));
  let releases = 0;
  window.addEventListener('blur', () => releases++);
  press();
  assert.equal(send('mousemove').altKey, true);
  window.dispatchEvent(new Event('tr:win-stopped'));
  assert.equal(releases, 1);
  assert.match(notices.at(-1), /按键进程已退出/);
  window.dispatchEvent(new Event('focus'));
  press();
  assert.equal(send('mousemove').altKey, false);
});

test('Alt+Tab follows the active mapping, including reverse switching and releasing Alt first', async () => {
  const webview = Object.assign(new EventTarget(), { postMessage() {} });
  const { send, set, window, dom } = await viewer('macos', null, {}, webview);
  dom.stage.dispatchEvent = event => window.dispatchEvent(event);
  set(defaults);
  const keys = [];
  for (const type of ['keydown', 'keyup']) window.addEventListener(type, e => keys.push([type, e.code, e.metaKey, e.shiftKey]));
  const tab = down => window.dispatchEvent(new CustomEvent('tr:win', { detail: { id: 1, code: 'Tab', down } }));
  send('keydown', 'AltLeft', { altKey: true, shiftKey: false });
  send('keydown', 'ShiftLeft', { altKey: true, shiftKey: true });
  tab(true);
  send('keyup', 'AltLeft', { shiftKey: true });
  tab(false);
  send('keyup', 'ShiftLeft', { shiftKey: false });
  assert.deepEqual(keys, [
    ['keydown', 'MetaLeft', true, false], ['keydown', 'ShiftLeft', true, true],
    ['keydown', 'Tab', true, true], ['keyup', 'MetaLeft', false, true],
    ['keyup', 'Tab', false, true], ['keyup', 'ShiftLeft', false, false],
  ]);
  window.dispatchEvent(new Event('pagehide'));
  tab(true);
  assert.equal(keys.length, 6);
});

test('a missed modifier release is repaired before the next chord, not during a long press', async () => {
  const { send, dom, window } = await viewer();
  dom.stage.dispatchEvent = event => window.dispatchEvent(event);
  const ups = [];
  window.addEventListener('keyup', event => ups.push(event.code));
  send('keydown', 'ControlLeft', { ctrlKey: true });
  send('keydown', 'AltRight', { ctrlKey: true, altKey: true });
  send('keydown', 'KeyS', { ctrlKey: true, altKey: true, repeat: true });
  send('wheel', undefined, { ctrlKey: true, altKey: true });
  assert.deepEqual(ups, []);
  send('mousedown', undefined, { ctrlKey: true });
  assert.deepEqual(ups, ['MetaRight']);
  send('keydown', 'KeyA');
  send('keydown', 'KeyB');
  assert.deepEqual(ups, ['MetaRight', 'ControlLeft']);
});

async function login() {
  const submitted = [];
  const authToken = Object.assign(new EventTarget(), {
    form: { id: 'authForm', hidden: false, style: {}, append() {} },
    before() {}, setAttribute() {}, removeAttribute() {}, value: '',
  });
  const authSubmit = { click: () => submitted.push(authToken.value) };
  const { dom } = await viewer('macos', null, { authToken, authSubmit, authError: { hidden: true } });
  dom.connection.hidden = false;
  function paste(text) {
    const event = new Event('paste', { cancelable: true });
    event.clipboardData = { getData: () => text };
    authToken.dispatchEvent(event);
    return event.defaultPrevented;
  }
  return { paste, submitted, dom };
}

test('login accepts same-origin share links but leaves normal passcode entry alone', async () => {
  const { paste, submitted } = await login();
  assert.equal(paste('ABC123'), false);
  assert.equal(paste(' http://10.8.0.3:7444/t/ABC123 '), true);
  paste('HTTP://10.8.0.3:7444/T/456XYZ');
  paste('http://10.8.0.3:7444/?token=older%2Btoken');
  assert.deepEqual(submitted, ['ABC123', '456XYZ', 'older+token']);
});

test('a mismatched, missing or malformed link never submits credentials', async () => {
  const { paste, submitted, dom } = await login();
  for (const link of ['http://other:7444/t/SECRET', 'https://10.8.0.3:7444/t/SECRET',
    'http://10.8.0.3:7777/?token=SECRET', 'http://10.8.0.3:7444/', 'http://[invalid']) {
    assert.equal(paste(link), true);
    assert.equal(dom.authError.hidden, false);
    assert.doesNotMatch(dom.authError.textContent, /SECRET/);
  }
  dom.authSubmit.disabled = true;
  paste('http://10.8.0.3:7444/t/SECRET');
  assert.deepEqual(submitted, []);
  assert.equal(dom.authToken.value, '');
});

test('maps both edges, modifier flags and mouse actions without replacing the event', async () => {
  const { send } = await viewer();
  const down = send('keydown', 'AltRight', { altKey: true });
  assert.equal(down.code, 'MetaRight');
  assert.equal(down.getModifierState('Meta'), true);
  for (const type of ['keydown', 'keyup', 'mousedown', 'wheel']) {
    const event = send(type, 'KeyS', { altKey: true, shiftKey: true });
    assert.equal(event.metaKey, true);
    assert.equal(event.altKey, false);
    assert.equal(event.shiftKey, true);
  }
  assert.equal(send('keyup', 'AltRight').code, 'MetaRight');
  assert.equal(send('keydown', 'MetaLeft', { metaKey: true }).code, 'AltLeft');
});

test('login, settings, non-Mac hosts and the viewer’s own swap are left alone', async () => {
  const { send, dom, localStorage, set } = await viewer();
  dom.connection.hidden = false;
  assert.equal(send('keydown', 'AltLeft').code, 'AltLeft');
  dom.connection.hidden = true;
  dom.panel.open = true;
  assert.equal(send('keydown', 'AltLeft').code, 'AltLeft');
  dom.panel.open = false;
  localStorage.getItem = () => '1';
  assert.equal(send('keydown', 'AltLeft').code, 'AltLeft');
  localStorage.getItem = () => null;
  set({ ...defaults, enabled: false });
  assert.equal(send('keydown', 'AltLeft').code, 'AltLeft');
  const other = await viewer('windows');
  assert.equal(other.send('keydown', 'AltLeft').code, 'AltLeft');
});

test('only Command chords activate the viewer clipboard while Control is held', async () => {
  const { send, window } = await viewer();
  assert.equal(send('keydown', 'ControlLeft', { ctrlKey: true }).code, 'ControlLeft');
  for (const code of ['KeyC', 'KeyX', 'KeyV']) {
    assert.equal(send('keydown', code, { ctrlKey: true }).ctrlKey, false);
  }
  window.dispatchEvent(new Event('blur'));
  assert.equal(send('keydown', 'KeyC', { ctrlKey: true }).ctrlKey, true);
  assert.equal(send('keydown', 'KeyV', { altKey: true }).metaKey, true);
});

test('configuration changes release held keys before applying the next mapping', async () => {
  const { send, window, set } = await viewer();
  let releases = 0;
  window.addEventListener('blur', () => releases++);
  send('keydown', 'AltLeft', { altKey: true });
  set({ ...defaults, mapping: ['Meta', 'Control', 'Alt'] });
  assert.equal(releases, 1);
  assert.equal(send('keydown', 'AltLeft', { altKey: true }).code, 'ControlLeft');
});

test('the viewer cannot request a lock outside fullscreen or after opt-out', async () => {
  let requests = 0, active = false;
  const keyboard = {
    lock: async () => { requests++; active = true; },
    unlock: () => { active = false; },
  };
  const { set, document, window } = await viewer('macos', keyboard);
  await keyboard.lock();
  assert.equal(requests, 0);
  document.fullscreenElement = {};
  await keyboard.lock();
  assert.equal(active, true);
  document.hasFocus = () => false;
  window.dispatchEvent(new Event('blur'));
  assert.equal(active, false);
  document.hasFocus = () => true;
  set({ ...defaults, lockFullscreen: false });
  await keyboard.lock();
  assert.equal(requests, 1);
});
