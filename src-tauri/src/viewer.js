// Loaded at document start, before TailRemote's own input.js handlers.
(() => {
  if (window !== window.top) return;

  let stage, connection, platform, settings;
  let loading = false;
  let locked = false;
  const requestLock = navigator.keyboard?.lock?.bind(navigator.keyboard);
  const modifiers = ['Meta', 'Alt', 'Control'];
  const held = new Set();
  const nativeKeys = new Set();
  const holding = (name, keys = held) => keys.has(`${name}Left`) || keys.has(`${name}Right`);
  const modifierCode = /^(Meta|Alt|Control|Shift)(Left|Right)$/;
  const flagsByKey = { Meta: 'metaKey', Alt: 'altKey', Control: 'ctrlKey', Shift: 'shiftKey' };
  let capsLock = false;
  let releaseKeyDown = false;
  let host;
  let winFocus = false;
  let focusId = 0;
  let winTimer, winStatus;

  function inSession() {
    return stage && connection?.hidden && !document.getElementById('panel')?.open;
  }

  // The viewer briefly focuses a hidden paste catcher inside the stage on Ctrl+V.
  function pasteCatcher(target) {
    return target?.isContentEditable && target.getAttribute('aria-hidden') === 'true' && stage.contains(target);
  }

  function ownsWin() {
    const target = document.activeElement;
    return host && inSession() && !document.hidden && document.hasFocus()
      && (target === stage || target === document.body || target === document.documentElement
        || pasteCatcher(target) || target?.matches?.('#toolbar button'));
  }

  function reportWin(status) {
    clearTimeout(winTimer);
    if (status === winStatus) return;
    winStatus = status;
    if (status) notify(`键盘未接管（${status}）`);
  }

  function syncWin(active = Boolean(ownsWin()), recheck = false) {
    if (active === winFocus && !(active && recheck)) return;
    clearTimeout(winTimer);
    if (active && !winFocus) focusId++;
    winFocus = active;
    if (!active) {
      nativeKeys.clear();
      winStatus = undefined;
    }
    const message = `tr:win:focus:${active ? focusId : 0}`;
    host.postMessage(message);
    if (!active) return;
    // A DOM focus event can precede Windows foreground activation or bridge setup.
    winTimer = setTimeout(() => {
      if (!ownsWin()) return syncWin(false);
      host.postMessage(message);
      winTimer = setTimeout(() => { if (ownsWin()) reportWin('未收到 Windows 确认'); }, 1200);
    }, 300);
  }

  function installWinKeys() {
    host = window.chrome?.webview;
    if (!host) return;
    const recheck = () => syncWin(undefined, true);
    host.addEventListener('message', event => {
      if (event.data === 'tr:win:ready') recheck();
    });
    window.addEventListener('tr:win-sync', recheck);
    window.addEventListener('tr:win-blur', () => {
      if (!winFocus) return;
      syncWin(false);
      releaseKeys();
    });
    window.addEventListener('tr:win-stopped', () => {
      winFocus = false;
      host = null;
      releaseKeys();
      reportWin('按键进程已退出，请重新连接');
    });
    window.addEventListener('tr:win-status', ({ detail: { id, error } }) => {
      if (id === focusId && winFocus && ownsWin()) reportWin(error ? `Windows 错误 ${error}` : 0);
    });
    window.addEventListener('tr:win-release', event => {
      if (event.detail === focusId && winFocus) releaseShortcut();
    });
    window.addEventListener('tr:win', ({ detail: { id, code, down, repeat = false } }) => {
      if (id !== focusId || !winFocus || !ownsWin()) return;
      if (down) {
        if (repeat !== nativeKeys.has(code)) return;
        nativeKeys.add(code);
        if (code === 'CapsLock' && !repeat) capsLock = !capsLock;
        if (document.activeElement !== stage && !pasteCatcher(document.activeElement)) {
          stage.focus({ preventScroll: true });
        }
      } else if (!nativeKeys.delete(code)) return;
      const mod = modifierCode.exec(code);
      // A modifier may have arrived through the WebView just before capture started.
      const active = name => ['Left', 'Right'].some(side => {
        const key = name + side;
        return key === code ? down : held.has(key);
      });
      stage.dispatchEvent(new KeyboardEvent(down ? 'keydown' : 'keyup', {
        code, key: mod?.[1] ?? code, repeat, bubbles: true, cancelable: true,
        location: mod ? (mod[2] === 'Left' ? 1 : 2) : code.startsWith('Numpad') ? 3 : 0,
        metaKey: active('Meta'), altKey: active('Alt'),
        ctrlKey: active('Control'), shiftKey: active('Shift'),
        modifierCapsLock: capsLock,
      }));
    });
    stage.addEventListener('pointerdown', recheck);
    document.addEventListener('focusin', () => syncWin());
    // Blurring a control back to the page body has no matching focusin.
    document.addEventListener('focusout', event => {
      if (!event.relatedTarget) queueMicrotask(() => syncWin());
    });
    stage.addEventListener('blur', event => {
      if (!pasteCatcher(event.relatedTarget)) syncWin(false);
    });
    syncWin();
  }

  function notify(message) {
    const tip = document.createElement('div');
    tip.textContent = message;
    tip.setAttribute('role', 'status');
    tip.style.cssText = 'position:fixed;inset:16px auto auto 50%;transform:translateX(-50%);padding:10px 16px;background:#182236;color:white;border-radius:8px;z-index:2147483647;pointer-events:none;font:14px system-ui';
    (document.fullscreenElement || document.body).append(tip);
    setTimeout(() => tip.remove(), 3000);
  }

  function installDownloadUi() {
    const listen = window.__TAURI__?.event?.listen;
    if (typeof listen !== 'function' || !document.body?.append) return;
    const panel = document.createElement('section');
    panel.setAttribute('aria-label', '下载');
    panel.style.cssText = 'position:fixed;right:16px;top:16px;width:min(360px,calc(100vw - 32px));padding:10px;background:#182236ee;color:white;border-radius:10px;z-index:2147483646;box-shadow:0 8px 30px #0005;font:13px system-ui;display:none;pointer-events:auto';
    const rows = new Map();
    document.body.append(panel);

    const stateText = {
      queued: '等待下载', probing: '准备下载', downloading: '下载中', retrying: '重试中',
      completed: '已完成', cancelled: '已取消', failed: '失败',
    };
    function formatBytes(bytes) {
      if (bytes < 1024) return `${Math.round(bytes)} B`;
      if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
      if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
      return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
    }
    function render(update) {
      if (!update || !Number.isInteger(update.id)) return;
      let row = rows.get(update.id);
      if (!row) {
        const wrap = document.createElement('div');
        wrap.style.cssText = 'padding:6px 0';
        const top = document.createElement('div');
        top.style.cssText = 'display:flex;align-items:center;gap:8px';
        const name = document.createElement('span');
        name.style.cssText = 'flex:1;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap';
        const cancel = document.createElement('button');
        cancel.type = 'button';
        cancel.textContent = '取消';
        cancel.style.cssText = 'border:0;border-radius:5px;padding:2px 7px;color:#182236;background:#fff;cursor:pointer';
        const track = document.createElement('div');
        track.style.cssText = 'height:4px;margin-top:5px;background:#ffffff33;border-radius:4px;overflow:hidden';
        const fill = document.createElement('div');
        fill.style.cssText = 'height:100%;width:0;background:#8db1ff;transition:width .2s';
        const meta = document.createElement('div');
        meta.style.cssText = 'margin-top:3px;color:#c8d2e5;font-size:11px';
        track.append(fill);
        top.append(name, cancel);
        wrap.append(top, track, meta);
        panel.append(wrap);
        row = { wrap, name, cancel, fill, meta };
        rows.set(update.id, row);
        cancel.onclick = () => window.__TAURI__.core.invoke('cancel_download', { id: update.id }).catch(() => {});
      }
      row.name.textContent = update.name || '下载';
      const total = Number(update.totalBytes) || 0;
      const completed = Number(update.completedBytes) || 0;
      row.fill.style.width = total
        ? `${Math.min(100, completed / total * 100)}%`
        : update.state === 'completed' ? '100%' : '35%';
      const pct = total ? ` · ${Math.round(completed / total * 100)}%` : '';
      const speed = Number(update.speedBytesPerSec) > 0
        ? ` · ${formatBytes(update.speedBytesPerSec)}/s` : '';
      row.meta.textContent = update.error || `${stateText[update.state] || update.state}${pct}${speed}`;
      row.cancel.hidden = !['queued', 'probing', 'downloading', 'retrying'].includes(update.state);
      panel.style.display = rows.size ? 'block' : 'none';
      if (['completed', 'cancelled', 'failed'].includes(update.state)) {
        setTimeout(() => {
          row.wrap.remove();
          rows.delete(update.id);
          if (!rows.size) panel.style.display = 'none';
        }, update.state === 'failed' ? 12000 : 4000);
      }
    }
    listen('tr:download', event => render(event.payload)).catch(() => {});
  }

  async function detectHost() {
    // On a direct connection /api/status requires the viewer's login cookie.
    if (!inSession() || platform || loading) return;
    loading = true;
    try {
      const response = await fetch('/api/status', { cache: 'no-store', redirect: 'error' });
      if (response.ok) platform = (await response.json()).platform;
      if (platform === 'macos' && settings?.enabled && viewerSwap()) {
        notify('网页的 Ctrl / Cmd 互换已开启，客户端按键映射暂停');
      }
    } catch {
      notify('未能识别远端系统，保留原始按键');
    } finally {
      loading = false;
    }
  }

  function viewerSwap() {
    return localStorage.getItem('tailremote.swapCtrlCmd') === '1';
  }

  function enableShareLinkPaste() {
    const field = document.getElementById('authToken');
    const submit = document.getElementById('authSubmit');
    const error = document.getElementById('authError');
    if (field?.form?.id !== 'authForm' || !submit || !error) return;

    const style = document.createElement('style');
    style.textContent = `
      #connection:has(#authForm:not([hidden])) { z-index: 100; overflow-y: auto; }
      @media (max-height: 440px) {
        #connection:has(#authForm:not([hidden])) { padding: 8px; }
        .connectionCard:has(#authForm:not([hidden])) { padding: 12px 22px; gap: 6px; }
        .connectionCard:has(#authForm:not([hidden])) :is(.connectionBadge, .connectionBrand) { display: none; }
      }`;
    document.head?.append(style);
    const steps = document.createElement('ol');
    steps.id = 'tr-share-steps';
    steps.style.cssText = 'margin:0 0 6px;padding-left:1.6em;text-align:left;font-size:13px;line-height:1.8;color:#d4d4d8;overflow-wrap:anywhere';
    for (const text of [
      '在被控电脑的 TailRemote 中打开「直连网络」。',
      `选择 ${location.hostname}，点击「复制链接」。`,
      '将完整链接粘贴到下方，即可自动连接。',
    ]) {
      const step = document.createElement('li');
      step.textContent = text;
      steps.append(step);
    }
    const tip = document.createElement('p');
    tip.id = 'tr-share-tip';
    tip.style.cssText = 'margin:2px 0 0;color:#a1a1aa;font-size:12px';
    tip.textContent = '也可手动输入链接中 /t/ 后的 6 位口令。';
    field.form.style.width = 'min(310px, 72vw)';
    field.before(steps);
    field.form.append(tip);
    field.setAttribute('aria-describedby', `${steps.id} ${tip.id}`);
    field.removeAttribute('data-i18n-placeholder');
    field.placeholder = '粘贴完整链接或输入访问口令';
    field.addEventListener('paste', event => {
      const text = event.clipboardData?.getData('text/plain').trim();
      if (!/^https?:\/\//i.test(text)) return;
      event.preventDefault();
      event.stopPropagation();
      if (connection.hidden || field.form.hidden || submit.disabled) return;

      // Never forward a pasted credential to a different host, scheme or port.
      let link;
      try { link = new URL(text); } catch { link = null; }
      if (!link || link.origin !== location.origin || link.username || link.password) {
        error.textContent = '链接与当前地址不匹配，请在「快速连接」中打开原链接。';
        error.hidden = false;
        return;
      }
      const token = link.pathname === '/'
        ? link.searchParams.get('token')
        : /^\/t\/([a-z0-9_-]+)\/?$/i.exec(link.pathname)?.[1];
      if (!token || /\s/.test(token)) {
        error.textContent = '链接没有访问口令，请从主机端重新复制分享链接。';
        error.hidden = false;
        return;
      }
      field.value = token;
      submit.click();
    });
  }

  function releaseKeys() {
    // The viewer clears its own wire keys, pointer buttons and pending paste on blur.
    if (stage) window.dispatchEvent(new Event('blur'));
  }

  function releaseShortcut() {
    releaseKeys();
    if (host || !document.fullscreenElement || !requestLock) {
      notify('已请求释放远端按键和鼠标');
    } else {
      locked = !locked;
      syncLock(true);
    }
  }

  function reconcileModifiers(event) {
    // A system shortcut may consume keyup without moving focus. Only repair a
    // missing release when the next physical chord actually contradicts it.
    if (!held.size || event.isComposing || !['keydown', 'mousedown', 'wheel'].includes(event.type)) return;
    for (const code of held) {
      const key = code.replace(/(Left|Right)$/, '');
      if (nativeKeys.has(code) || event[flagsByKey[key]] !== false) continue;
      // The keyup handler removes it; deleting here would trip duplicate suppression.
      stage.dispatchEvent(new KeyboardEvent('keyup', { key, code, bubbles: true, cancelable: true }));
    }
  }

  function remap(event) {
    if (!inSession()) return;
    const fallback = event.target === document.body || event.target === document.documentElement;
    if (!fallback && !stage.contains(event.target)) return;
    const match = modifierCode.exec(event.code);
    if (event.isTrusted && nativeKeys.has(event.code)) {
      event.preventDefault();
      event.stopImmediatePropagation();
      return;
    }
    if (match) {
      const down = event.type === 'keydown';
      if (winFocus && held.has(event.code) === down) {
        event.preventDefault();
        event.stopImmediatePropagation();
        return;
      }
      if (winFocus && match[1] === 'Meta' && down && !event.repeat && event.isTrusted) {
        reportWin('Win 键仍由本机响应，请重新连接');
      }
      if (down) held.add(event.code);
      else held.delete(event.code);
    } else {
      reconcileModifiers(event);
    }
    // Native capture suppresses OS modifier flags, including those on pointer events.
    if (winFocus && (nativeKeys.size || capsLock)) {
      for (const name in flagsByKey) {
        const prop = flagsByKey[name];
        if (holding(name, nativeKeys) && !event[prop]) {
          Object.defineProperty(event, prop, { value: true, configurable: true });
        }
      }
      const original = event.getModifierState.bind(event);
      Object.defineProperty(event, 'getModifierState', { configurable: true,
        value: name => name === 'CapsLock' ? capsLock : name in flagsByKey ? event[flagsByKey[name]] : original(name),
      });
    }
    // Fallback without native capture. Decide ownership on the initial press, not on keyup.
    if (event.code === 'KeyK') {
      const first = event.type === 'keydown' && !event.repeat;
      if (first) releaseKeyDown = event.ctrlKey && event.altKey && event.shiftKey && !event.metaKey;
      if (releaseKeyDown) {
        event.preventDefault();
        event.stopImmediatePropagation();
        if (first) releaseShortcut();
        if (event.type === 'keyup') releaseKeyDown = false;
        return;
      }
    }
    if (platform !== 'macos' || !settings?.enabled) return;
    if (!match && !event.metaKey && !event.ctrlKey && !event.altKey) return;
    if (viewerSwap()) return;
    const { mapping } = settings;
    const flags = [event.metaKey, event.altKey, event.ctrlKey];
    const getState = event.getModifierState.bind(event);
    const flag = name => flags[mapping.indexOf(name)];
    // TailRemote input.js treats either Ctrl or Cmd as a clipboard shortcut.
    // For terminal Ctrl+C/X/V the held wire key supplies Control on its own.
    if (/^Key[CXV]$/.test(event.code) && holding(modifiers[mapping.indexOf('Control')]) && !flag('Meta')) {
      flags[mapping.indexOf('Control')] = false;
    }
    // Mouse and wheel gestures must see the very same modifier state as keys.
    const props = {
      metaKey: { value: flag('Meta') },
      altKey: { value: flag('Alt') },
      ctrlKey: { value: flag('Control') },
      getModifierState: { value: name => modifiers.includes(name) ? flag(name) : getState(name) },
    };
    if (match && match[1] !== 'Shift') {
      const name = mapping[modifiers.indexOf(match[1])];
      props.key = { value: name };
      props.code = { value: name + match[2] };
    }
    Object.defineProperties(event, props);
  }

  async function syncLock(showStatus = false) {
    if (!requestLock || host) return;
    if (!locked || !document.fullscreenElement || !document.hasFocus() || !inSession()) {
      navigator.keyboard.unlock();
      if (showStatus) notify('已释放键盘');
      return;
    }
    try {
      await requestLock();
      if (showStatus) notify('已请求全屏键盘接管');
    } catch {
      locked = false;
      notify('系统未允许接管，普通改键仍可用');
    }
  }

  window.addEventListener('tr:keyboard', event => {
    if (settings) releaseKeys();
    settings = event.detail;
    locked = settings.lockFullscreen;
    syncWin();
    syncLock();
  });
  document.addEventListener('DOMContentLoaded', () => {
    installDownloadUi();
    stage = document.getElementById('stage');
    connection = document.getElementById('connection');
    const video = document.getElementById('screen');
    if (!stage || !connection || !video) return;
    // The viewer hides its overlay in onplaying. Either notification can arrive first.
    let connected = false;
    function reportConnection() {
      if (connected || !connection.hidden || !video.srcObject || video.paused || video.ended
          || !(video.videoWidth > 0 && video.readyState >= 2)) return;
      connected = true;
      window.__TAURI__.core.invoke('session_connected').catch(() => {
        connected = false;
        notify('未能将连接状态同步到主窗口');
      });
    }
    enableShareLinkPaste();
    installWinKeys();
    for (const type of ['keydown', 'keyup', 'mousedown', 'mouseup', 'mousemove', 'wheel']) {
      window.addEventListener(type, remap, true);
    }
    stage.addEventListener('blur', event => {
      if (!pasteCatcher(event.relatedTarget)) held.clear();
    });
    document.addEventListener('visibilitychange', () => {
      syncWin();
      if (document.hidden) {
        held.clear();
        navigator.keyboard?.unlock?.();
      }
    });
    window.addEventListener('pagehide', () => { syncWin(false); releaseKeys(); });
    document.addEventListener('fullscreenchange', releaseKeys);
    video.addEventListener('playing', detectHost);
    video.addEventListener('playing', reportConnection);
    const sessionState = new MutationObserver(() => {
      reportConnection();
      if (!inSession()) releaseKeys();
      detectHost();
      syncLock();
      syncWin();
    });
    sessionState.observe(connection, { attributes: true, attributeFilter: ['hidden'] });
    const panel = document.getElementById('panel');
    if (panel) sessionState.observe(panel, { attributes: true, attributeFilter: ['open'] });
    // TailRemote calls keyboard.lock() on fullscreenchange. Route that request
    // through the user's preference, rather than requesting permission twice.
    if (requestLock) navigator.keyboard.lock = () => syncLock();
    window.addEventListener('blur', event => {
      held.clear();
      nativeKeys.clear();
      // releaseKeys() also uses blur to flush the viewer without actually losing focus.
      if (event.isTrusted || !document.hasFocus()) {
        syncWin(false);
        navigator.keyboard?.unlock?.();
      }
    });
    window.addEventListener('focus', () => { syncLock(); syncWin(); });
    reportConnection();
    detectHost();
  }, { once: true });
})();
