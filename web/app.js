const $ = id => document.getElementById(id);
const { invoke, Channel } = window.__TAURI__.core;
const isMac = navigator.platform.startsWith('Mac');
const isWindows = navigator.platform.startsWith('Win');
const defaults = isMac ? ['Meta', 'Alt', 'Control'] : ['Alt', 'Meta', 'Control'];
const selects = ['meta', 'alt', 'control'].map($);
const states = { online: '在线', offline: '不可达', unknown: '未识别' };
const devices = new Map();
let refreshing = false;
let refreshAgain = false;

function load(key, fallback) {
  try { return JSON.parse(localStorage.getItem(key)) ?? fallback; }
  catch { return fallback; }
}

const saved = new Map(load('hosts', []));
let keyboard = load('keyboard', { mapping: defaults, enabled: true, lockFullscreen: true });
$('vpn').checked = load('vpn', true);
$('native-keys').hidden = !isWindows;
$('fullscreen-keys').hidden = isWindows;

function message(id, text) {
  $(id).textContent = text;
  $(id).hidden = !text;
}

function saveHosts() {
  try { localStorage.setItem('hosts', JSON.stringify([...saved])); }
  catch { message('error', '无法保存设备列表，本次更改仅在当前窗口有效。'); }
  refresh();
}

function deviceRow({ origin, name, state, source, latency }) {
  const row = $('device').content.firstElementChild.cloneNode(true);
  const info = [source, origin, latency == null ? null : `${latency} ms`].filter(Boolean).join(' · ');
  row.querySelector('h3').textContent = name;
  row.querySelector('p').textContent = info;
  row.querySelector('p').title = info;
  const badge = row.querySelector('.state');
  if (states[state]) {
    badge.textContent = states[state];
    badge.classList.add(state);
  } else {
    badge.hidden = true;
  }
  row.querySelector('.join').onclick = () => connect(origin);
  const forget = row.querySelector('.forget');
  forget.hidden = !saved.has(origin);
  forget.onclick = () => {
    saved.delete(origin);
    devices.delete(origin);
    saveHosts();
  };
  return row;
}

function render() {
  const mine = [];
  const found = [];
  for (const [origin, name] of saved) {
    mine.push(deviceRow(devices.get(origin) ?? { origin, name, source: '已保存' }));
  }
  for (const device of devices.values()) {
    if (!saved.has(device.origin)) found.push(deviceRow(device));
  }
  $('count').textContent = mine.length;
  $('empty').hidden = mine.length > 0;
  $('devices').replaceChildren(...mine);
  $('discovered-count').textContent = found.length;
  $('discovered-empty').hidden = found.length > 0;
  $('discovered').replaceChildren(...found);
}

async function refresh() {
  render();
  if (refreshing) { refreshAgain = true; return; }
  refreshing = true;
  const seen = new Set();
  const onDevice = new Channel();
  onDevice.onmessage = device => {
    const { origin } = device;
    if (device.source === '已保存' && !saved.has(origin)) return;
    seen.add(origin);
    if (device.state !== 'online' && saved.has(origin)) device.name = saved.get(origin);
    devices.set(origin, device);
    render();
  };
  try {
    const warnings = await invoke('discover', { saved: [...saved.keys()], includeVpn: $('vpn').checked, onDevice });
    for (const origin of devices.keys()) {
      if (!saved.has(origin) && !seen.has(origin)) devices.delete(origin);
    }
    message('warnings', warnings.join(' · '));
  } catch (err) {
    message('warnings', String(err));
  } finally {
    refreshing = false;
    render();
    if (refreshAgain) { refreshAgain = false; refresh(); }
  }
}

async function connect(address) {
  message('error', '');
  const remember = $('remember').checked;
  const onConnected = new Channel();
  onConnected.onmessage = origin => {
    if (!remember || saved.has(origin)) return;
    const name = devices.get(origin)?.name || new URL(origin).hostname;
    saved.set(origin, name);
    saveHosts();
  };
  try {
    await invoke('open_session', { address, onConnected });
    $('address').value = '';
  } catch (err) { message('error', String(err)); }
}

$('connect').onsubmit = event => {
  event.preventDefault();
  connect($('address').value);
};
$('cancel-settings').onclick = () => $('settings').close();
$('refresh-button').onclick = refresh;
$('vpn').onchange = () => {
  localStorage.setItem('vpn', JSON.stringify($('vpn').checked));
  refresh();
};

if (isMac) {
  $('meta-label').textContent = '⌘ Command 键';
  $('alt-label').textContent = '⌥ Option 键';
}
function showMapping(mapping) {
  selects.forEach((field, i) => {
    field.value = mapping[i];
    field.dataset.previous = field.value;
    field.disabled = !$('enabled').checked;
  });
}
for (const field of selects) {
  field.add(new Option('⌥ Option', 'Alt'));
  field.add(new Option('⌘ Command', 'Meta'));
  field.add(new Option('⌃ Control', 'Control'));
  field.onchange = () => {
    const other = selects.find(x => x !== field && x.value === field.value);
    if (other) other.value = field.dataset.previous;
    showMapping(selects.map(x => x.value));
  };
}
$('settings-button').onclick = () => {
  $('enabled').checked = keyboard.enabled;
  $('lock').checked = keyboard.lockFullscreen;
  showMapping(keyboard.mapping);
  $('settings').showModal();
};
$('enabled').onchange = () => showMapping(selects.map(x => x.value));
$('reset').onclick = () => { $('enabled').checked = true; showMapping(defaults); };
$('settings-form').onsubmit = async event => {
  event.preventDefault();
  const settings = {
    enabled: $('enabled').checked,
    mapping: selects.map(x => x.value),
    lockFullscreen: $('lock').checked,
  };
  $('settings').close();
  try {
    await invoke('set_keyboard', { settings });
    keyboard = settings;
    localStorage.setItem('keyboard', JSON.stringify(settings));
    message('error', '');
  } catch (err) { message('error', String(err)); }
};

invoke('set_keyboard', { settings: keyboard }).catch(err => message('error', String(err)));
refresh();
setInterval(() => { if (document.hasFocus() && !refreshing) refresh(); }, 30000);
