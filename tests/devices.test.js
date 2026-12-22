import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { setImmediate } from 'node:timers/promises';
import { runInNewContext } from 'node:vm';

const source = readFileSync(new URL('../web/app.js', import.meta.url), 'utf8');
const mac = { origin: 'http://10.8.0.3:7444', name: 'Mac mini', source: 'WireGuard', state: 'online' };

async function launcher() {
  const storage = new Map();
  const localStorage = { getItem: key => storage.get(key), setItem: (key, value) => storage.set(key, value) };
  const elements = {};
  const $ = id => elements[id] ??= { add() {}, replaceChildren(...rows) { this.rows = rows; } };
  $('remember').checked = true;
  $('device').content = { firstElementChild: { cloneNode() {
    const fields = { '.state': { classList: { add() {} } } };
    return { querySelector: key => fields[key] ??= {} };
  } } };
  const sessions = [];
  const invoke = async (cmd, args) => {
    if (cmd === 'open_session') sessions.push(args);
    if (cmd === 'discover') {
      for (const origin of args.saved) args.onDevice.onmessage({ origin, source: '已保存', state: 'offline' });
      if (args.includeVpn) args.onDevice.onmessage(mac);
      return [];
    }
  };
  runInNewContext(source, {
    window: { __TAURI__: { core: { invoke, Channel: class {} } } }, document: { getElementById: $ },
    navigator: { platform: 'Win32' }, Option: class {}, setInterval() {}, localStorage, URL,
  });
  await setImmediate();
  return { $, sessions, storage, saved: () => JSON.parse(storage.get('hosts') ?? '[]') };
}

test('discovery and opening a viewer do not add a device; success moves it, forgetting allows rediscovery', async () => {
  const { $, sessions, saved } = await launcher();
  assert.equal($('count').textContent, 0);
  assert.equal($('discovered-count').textContent, 1);
  await $('discovered').rows[0].querySelector('.join').onclick();
  assert.deepEqual(saved(), []);
  assert.equal($('devices').rows.length, 0);
  sessions[0].onConnected.onmessage(mac.origin);
  await setImmediate();
  assert.deepEqual(saved(), [[mac.origin, mac.name]]);
  assert.equal($('count').textContent, 1);
  assert.equal($('discovered-count').textContent, 0);
  $('devices').rows[0].querySelector('.forget').onclick();
  await setImmediate();
  assert.deepEqual(saved(), []);
  assert.equal($('devices').rows.length, 0);
  assert.equal($('discovered').rows.length, 1);
});

test('quick links save only the connected origin, honoring the choice made when each session opened', async () => {
  const { $, sessions, saved } = await launcher();
  const link = 'http://mac.local:7444/t/ABCDEF';
  $('address').value = link;
  $('connect').onsubmit({ preventDefault() {} });
  $('remember').checked = false;
  await $('discovered').rows[0].querySelector('.join').onclick();
  assert.equal(sessions[0].address, link);
  assert.deepEqual(saved(), []);
  sessions[1].onConnected.onmessage(mac.origin);
  sessions[0].onConnected.onmessage(new URL(link).origin);
  await setImmediate();
  assert.deepEqual(saved(), [['http://mac.local:7444', 'mac.local']]);
  assert.equal($('devices').rows.length, 1);
  assert.equal($('discovered').rows.length, 1);
});

test('a storage failure keeps a connected device visible and reports that it is temporary', async () => {
  const { $, sessions, storage, saved } = await launcher();
  storage.set = () => { throw new Error('storage full'); };
  await $('discovered').rows[0].querySelector('.join').onclick();
  sessions[0].onConnected.onmessage(mac.origin);
  await setImmediate();
  assert.match($('error').textContent, /无法保存设备列表/);
  assert.equal($('devices').rows.length, 1);
  assert.equal($('discovered').rows.length, 0);
  assert.deepEqual(saved(), []);
});
