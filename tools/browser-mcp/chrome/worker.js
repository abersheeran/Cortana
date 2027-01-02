// Only a creation receipt or an explicit popup grant can bind a tab.
// Neither a Chrome tab ID, an existing group nor a URL is a capability.
import { guardPage, inspect } from './dom.js';
import { protect } from './protect.js';

const HOST = 'local.cortana.browser';
const pages = new Map(),
  owned = new Map();
let connection,
  creating = Promise.resolve();
class ActionFailure extends Error {}
const deny = (code = 'UNVERIFIED') => {
  throw new ActionFailure(code);
};
function event(p, method, params = {}) {
  if (!p.closed && p.connection === connection && p.epoch === connection.epoch && p.epoch) {
    try {
      connection.port.postMessage({ tab: p.key, event: { method, params } });
    } catch {
      release(p.connection);
    }
  }
}
const target = p => ({ tabId: p.id });
const raw = (p, cmd, args = {}) => chrome.debugger.sendCommand(target(p), cmd, args);
function http(value) {
  if (typeof value !== 'string' || value.length > 16000) deny();
  const u = new URL(value);
  if (!['https:', 'http:'].includes(u.protocol) || u.username || u.password) deny();
  return u;
}
// Viewing a task tab never grants or revokes ownership.
const sameTab = (p, t) =>
  t &&
  p.id === t.id &&
  t.windowId === p.windowId &&
  !t.incognito &&
  !t.discarded &&
  !t.pinned &&
  (p.group === undefined || p.group === t.groupId);
// Never close a tab the owner is looking at, even on explicit tool cleanup.
const removable = (p, t) => !p.borrow && sameTab(p, t) && !t.active && !t.highlighted && !p.claimed;
function matches(p) {
  return (
    !p.closed &&
    pages.get(p.key) === p &&
    owned.get(p.id) === p &&
    (!p.borrow || p.connection.grants.get(p.id) === p.borrow.grant) &&
    p.connection === connection &&
    p.epoch === connection.epoch
  );
}
async function check(p) {
  if (!matches(p)) deny('PAGE_CHANGED');
  const tab = await chrome.tabs.get(p.id);
  if (!matches(p) || !sameTab(p, tab)) deny('PAGE_CHANGED');
  if (p.borrow && !atOrigin(p.borrow.grant, tab)) {
    surrender(p.id);
    deny('PAGE_CHANGED');
  }
  if (p.borrow && !p.nav && !p.committed && !unchanged(p.borrow, tab)) deny('PAGE_CHANGED');
  if (p.live && tab.pendingUrl) deny('PAGE_CHANGED');
}
async function command(p, cmd, args = {}) {
  await check(p);
  return raw(p, cmd, args);
}
function rules(p) {
  const id = p.rule,
    scope = { tabIds: [p.id] };
  // Independent, tab-scoped Chrome policy, including during debugger loss.
  return [
    {
      id,
      priority: 10,
      action: { type: 'block' },
      condition: { ...scope, excludedRequestMethods: ['get', 'head', 'options'], urlFilter: '|http' },
    },
    {
      id: id + 1,
      priority: 30,
      action: { type: 'block' },
      condition: { ...scope, resourceTypes: ['sub_frame', 'websocket', 'webtransport', 'ping', 'object'] },
    },
    {
      id: id + 2,
      priority: 40,
      action: {
        type: 'modifyHeaders',
        responseHeaders: [
          {
            header: 'Content-Security-Policy',
            operation: 'append',
            value:
              "sandbox allow-scripts allow-same-origin; frame-src 'none'; object-src 'none'; worker-src 'none'; form-action 'none'; base-uri 'self'; media-src 'none'",
          },
          {
            header: 'Permissions-Policy',
            operation: 'append',
            value:
              'camera=(),microphone=(),geolocation=(),display-capture=(),window-management=(),payment=(),clipboard-read=(),clipboard-write=(),fullscreen=(),autoplay=(),publickey-credentials-get=(),publickey-credentials-create=(),usb=()',
          },
          { header: 'Referrer-Policy', operation: 'set', value: 'no-referrer' },
        ],
      },
      condition: { ...scope, resourceTypes: ['main_frame'] },
    },
  ];
}
const dnr = change => chrome.declarativeNetRequest.updateSessionRules(change);
async function revoke(p) {
  clearTimeout(p.expiry);
  p.permit = undefined;
  await dnr({ removeRuleIds: [p.rule + 3] });
}
const clearRules = p => dnr({ removeRuleIds: [p.rule, p.rule + 1, p.rule + 2, p.rule + 3] });
async function dispose(p, keep = false) {
  if (p.closing) return p.closing;
  if (!p.explicit) event(p, 'Inspector.detached');
  p.closed = true;
  p.intent = undefined;
  if (pages.get(p.key) === p) pages.delete(p.key);
  // Don't let another handoff race a pending debugger detach for the same tab.
  if (!p.borrow && owned.get(p.id) === p) owned.delete(p.id);
  p.closing = (async () => {
    clearTimeout(p.expiry);
    clearTimeout(p.review?.timer);
    if (!p.id || (p.borrow && !p.attached && !p.rules)) return;
    if (p.rules) await revoke(p).catch(() => {});
    await Promise.allSettled(
      [...p.paused.keys()].map(requestId =>
        raw(p, 'Fetch.failRequest', { requestId, errorReason: 'BlockedByClient' })
      )
    );
    p.paused.clear();
    const tab = await chrome.tabs.get(p.id).catch(() => null);
    if (!keep && removable(p, tab)) await chrome.tabs.remove(p.id).catch(() => {});
    if (p.guard) await restoreLive(p);
    if (p.attached) await chrome.debugger.detach(target(p)).catch(() => {});
    if (p.rules) await clearRules(p).catch(() => {});
  })().finally(() => {
    if (owned.get(p.id) === p) owned.delete(p.id);
  });
  return p.closing;
}
function surrender(id) {
  connection?.grants.delete(id);
  const p = owned.get(id);
  if (!p || p.closed) return;
  p.claimed = true;
  void dispose(p, true);
}
chrome.tabs.onDetached.addListener(id => surrender(id));
chrome.tabs.onRemoved.addListener(id => surrender(id));
chrome.tabs.onReplaced.addListener((_, id) => surrender(id));
chrome.tabs.onUpdated.addListener((id, change, t) => {
  const grant = connection?.grants.get(id);
  if (grant && !atOrigin(grant, t, change.url)) {
    surrender(id);
    return;
  }
  const p = owned.get(id);
  if (!p) return;
  if (!sameTab(p, t)) return surrender(id);
  if (p.live && (change.url || change.status === 'loading')) p.intent = undefined;
  // A same-origin navigation can invalidate this particular request without
  // revoking the owner's grant. A later task obtains a fresh handle and URL.
  if (p.borrow && !p.nav && !p.committed && (change.status === 'loading' || !unchanged(p.borrow, t)))
    void dispose(p, true);
});
function onDebuggerDetach(src, reason) {
  const p = owned.get(src.tabId);
  if (!p || p.closed || !p.attached) return;
  // Chrome's native Cancel is an explicit stop for this authorization,
  // including sibling tabs and late requests from the same MCP process.
  if (reason === 'canceled_by_user') void cancel(p.connection).catch(storageError);
  else void dispose(p, true);
}
chrome.debugger.onDetach.addListener(onDebuggerDetach);
// A title is display text only. Grouping is scoped to the connection and
// originating run. Never look up, adopt or rename a group by its title.
const colors = ['purple', 'blue', 'green', 'orange', 'cyan', 'pink', 'yellow', 'red', 'grey'];
async function groupTaskTab(p) {
  const others = [...owned.values()].filter(
    o => o !== p && !o.borrow && o.epoch === p.epoch && o.group !== undefined && !o.closed
  );
  const sibling = others.find(o => o.groupKey === p.groupKey);
  if (sibling) {
    await check(sibling);
    await check(p);
    p.group = await chrome.tabs.group({ tabIds: [p.id], groupId: sibling.group });
    p.label = sibling.label;
    p.color = sibling.color;
    // Keep the owner's manual edits to the title and color.
    return;
  }
  const labels = new Set(others.map(o => o.label));
  const base = p.label || '网页任务';
  let label = base;
  for (let n = 2; labels.has(label); n++) label = base + ' · ' + n;
  p.label = label;
  p.color = colors.find(color => !others.some(o => o.color === color)) || colors[0];
  p.group = await chrome.tabs.group({ tabIds: [p.id], createProperties: { windowId: p.windowId } });
  await check(p);
  await chrome.tabGroups.update(p.group, { title: p.label, color: p.color });
}

async function create(p) {
  const c = p.connection;
  const win = await chrome.windows.get(p.windowId);
  if (win.type !== 'normal' || win.incognito || p.closed || c !== connection || p.epoch !== c.epoch) deny();
  const tab = await chrome.tabs.create({ windowId: p.windowId, active: false, url: 'about:blank' });
  p.id = tab.id;
  // A foreground creation is never usable, even though the owner can
  // subsequently select an inactive tab to watch.
  if (!Number.isInteger(p.id) || !sameTab(p, tab) || tab.active || tab.highlighted) deny();
  if (p.closed || c !== connection || p.epoch !== c.epoch) {
    if (removable(p, await chrome.tabs.get(p.id).catch(() => null))) await chrome.tabs.remove(p.id);
    deny();
  }
  owned.set(tab.id, p);
  await check(p);
  await groupTaskTab(p);
  await check(p);
  return attach(p);
}

// Each grant is local to a live native connection. Only the popup can add
// one. Never find another tab by URL, persist full URLs or export Chrome IDs.
function atOrigin(grant, tab, changedUrl) {
  try {
    return (
      sameTab(grant, tab) &&
      http(tab.url).origin === grant.origin &&
      (!changedUrl || http(changedUrl).origin === grant.origin) &&
      (!tab.pendingUrl || http(tab.pendingUrl).origin === grant.origin)
    );
  } catch {
    return false;
  }
}
function selectedFor(c, origin) {
  return Array.from(c.grants.values()).find(grant => grant.origin === origin);
}
function unchanged(offer, tab) {
  return (
    sameTab(offer, tab) &&
    (offer.mode === 'live' || tab.status === 'complete') &&
    !tab.pendingUrl &&
    tab.url === offer.url
  );
}
async function grantTab(c, msg) {
  if (
    !c?.ready ||
    c.windowId !== msg.windowId ||
    !Number.isInteger(msg.id) ||
    !['read', 'control', 'live'].includes(msg.mode)
  )
    deny();
  const tab = await chrome.tabs.get(msg.id);
  const url = http(tab.url);
  const grant = {
    id: tab.id,
    windowId: c.windowId,
    group: tab.groupId,
    origin: url.origin,
    mode: msg.mode,
  };
  if (
    c !== connection ||
    !tab.active ||
    owned.has(tab.id) ||
    !sameTab(grant, tab) ||
    (msg.mode !== 'live' && tab.status !== 'complete') ||
    tab.pendingUrl ||
    msg.url !== tab.url ||
    c.grants.has(tab.id) ||
    selectedFor(c, url.origin)
  )
    deny();
  c.grants.set(tab.id, grant);
}
async function reserve(p, origin) {
  const c = p.connection;
  const grant = p.grant;
  if (!grant) deny('NO_GRANT');
  if (owned.has(grant.id)) deny('BUSY');
  if (c.grants.get(grant.id) !== grant || origin !== grant.origin || !/^[a-f0-9]{16}$/.test(p.groupKey)) deny();
  const tab = await chrome.tabs.get(grant.id);
  if (
    p.closed ||
    c !== connection ||
    p.epoch !== c.epoch ||
    c.grants.get(grant.id) !== grant ||
    !atOrigin(grant, tab) ||
    tab.pendingUrl ||
    (grant.mode !== 'live' && tab.status !== 'complete') ||
    owned.has(tab.id)
  )
    deny('PAGE_CHANGED');
  p.borrow = { ...grant, grant, url: tab.url };
  p.id = grant.id;
  p.group = grant.group;
  owned.set(p.id, p);
  await check(p);
  return { mode: grant.mode, standing: true };
}
async function attach(p) {
  await check(p);
  const liveRead = p.borrow?.mode === 'read';
  if (!liveRead && !p.live) {
    p.rule = 4 + 4 * (crypto.getRandomValues(new Uint32Array(1))[0] % 400000000);
    await dnr({ addRules: rules(p) });
    p.rules = true;
    if (p.closed) {
      await clearRules(p);
      deny();
    }
  }
  await check(p);
  await chrome.debugger.attach(target(p), '1.3').catch(() => deny('ATTACH_FAILED'));
  p.attached = true;
  if (p.closed) {
    await chrome.debugger.detach(target(p));
    deny();
  }
  const send = (cmd, args) => command(p, cmd, args);
  await send('Page.enable');
  // A narrow Chrome window can hide repository files. This override is
  // scoped to our new tab and ends with its debugger session.
  if (!p.borrow)
    await send('Emulation.setDeviceMetricsOverride', {
      width: 1280,
      height: 800,
      deviceScaleFactor: 1,
      mobile: false,
    });
  const { frameTree } = await send('Page.getFrameTree');
  const { frame } = frameTree;
  if (frame.url + (frame.urlFragment || '') !== (p.borrow?.url ?? 'about:blank')) deny('PAGE_CHANGED');
  p.frame = frame.id;
  if (liveRead) return { frame: p.frame, url: p.borrow.url };
  if (p.live) {
    // Keep the site's document and authenticated WebSocket/worker connections.
    // No network interception, profile changes, or script injection at attach.
    if (!frame.loaderId || http(frame.url).origin !== p.grant.origin) deny('PAGE_CHANGED');
    p.loader = frame.loaderId;
    p.origin = p.grant.origin;
    await send('Runtime.enable');
    await check(p);
    p.committed = true;
    return { frame: p.frame, url: p.borrow.url, live: true };
  }
  // Only resume the very same protected document. A user refresh or another
  // same-origin document always takes the pre-script installation path.
  const previous = p.grant?.document;
  const resume = !!previous && frame.loaderId === previous.loader && frame.id === previous.frame;
  if (p.borrow && !resume) {
    // Do not trigger an unsaved-work dialog or make an unguarded frame run
    // its unload handlers. A page that needs these can still be shared read-only.
    if (frameTree.childFrames?.length) deny('CHILD_FRAMES');
    const { result } = await send('Runtime.evaluate', {
      expression: 'window',
      silent: true,
      userGesture: false,
      throwOnSideEffect: true,
    });
    if (!result?.objectId) deny();
    const { listeners } = await send('DOMDebugger.getEventListeners', { objectId: result.objectId, depth: 0 });
    if (!listeners) deny('UNVERIFIED');
    if (listeners.some(listener => listener.type === 'beforeunload')) deny('BEFORE_UNLOAD');
  }
  await send('Runtime.enable');
  await send('Network.enable', { maxPostDataSize: 0 });
  await send('Network.setBypassServiceWorker', { bypass: true });
  await send('Page.setInterceptFileChooserDialog', { enabled: true, cancel: true });
  const name = 'ct' + crypto.randomUUID().replaceAll('-', '');
  p.bind = name + 'Ask';
  p.answer = resume ? previous.answer : name + 'Reply';
  p.capability = crypto.randomUUID();
  await send('Runtime.addBinding', { name: p.bind });
  await send('Page.addScriptToEvaluateOnNewDocument', {
    source:
      '(' +
      guardPage.toString() +
      ')();(' +
      protect.toString() +
      ')(' +
      JSON.stringify(p.bind) +
      ',' +
      JSON.stringify(p.answer) +
      ',' +
      JSON.stringify(p.capability) +
      ')',
  });
  await send('Fetch.enable', { patterns: [{ urlPattern: '*', requestStage: 'Request' }], handleAuthRequests: true });
  if (resume) {
    const current = (await send('Page.getFrameTree')).frameTree.frame;
    if (!p.context || current.loaderId !== previous.loader || current.id !== p.frame) deny();
    const rebound = await evaluate(
      p,
      p.context,
      (key, secret, binding, capability) => window[key](secret, 0, false, binding, capability),
      [previous.answer, previous.capability, p.bind, p.capability]
    );
    if (rebound !== true) deny();
    await check(p);
    p.committed = true;
    p.origin = p.grant.origin;
    p.loader = previous.loader;
    p.grant.document = { ...previous, capability: p.capability };
  }
  return { frame: p.frame, url: p.borrow?.url, resume };
}

function evaluate(p, contextId, fn, args) {
  // Functions are packaged with the extension. No script or protocol
  // method supplied by the caller is ever evaluated.
  const expression = '(' + fn.toString() + ')(' + args.map(x => JSON.stringify(x)).join(',') + ')';
  return command(p, 'Runtime.evaluate', { expression, contextId, returnByValue: true, userGesture: false }).then(
    ({ result, exceptionDetails }) => {
      if (exceptionDetails) deny('UNVERIFIED');
      if (result?.value == null) deny(p.live ? 'STALE_TARGET' : 'UNVERIFIED');
      return result.value;
    }
  );
}
async function inspectPage(p, a) {
  if (p.borrow && (p.borrow.mode === 'read' ? a.action?.op !== 'snapshot' : !p.committed)) deny();
  if (
    typeof a.expected !== 'string' ||
    !/^e\d+$/.test(a.prefix) ||
    !['click', 'type', 'snapshot', ...(p.live ? ['preview'] : [])].includes(a.action?.op)
  )
    deny();
  const { executionContextId } = await command(p, 'Page.createIsolatedWorld', {
    frameId: p.frame,
    worldName: p.borrow ? 'cortana-safe-dom-' + p.key : 'cortana-safe-dom',
  });
  // Only this verified extension path enables viewing. The MCP tool input
  // cannot supply this flag or choose the tab in the browser.
  const view = await evaluate(p, executionContextId, inspect, [
    a.action,
    a.expected,
    a.prefix,
    p.borrow?.mode !== 'read',
    true,
    !!p.live,
  ]);
  await check(p);
  if (!p.live && p.grant && p.committed && p.loader && p.grant.document?.loader !== p.loader) {
    p.grant.document = { frame: p.frame, loader: p.loader, answer: p.answer, capability: p.capability };
  }
  return { view };
}

// Direct mode never navigates or adopts frames. The native tab, loader,
// top-level URL and execution context must still describe the reviewed page.
async function liveDocument(p, expected) {
  const { frame } = (await command(p, 'Page.getFrameTree')).frameTree;
  if (
    !p.context ||
    frame.id !== p.frame ||
    frame.loaderId !== p.loader ||
    frame.url + (frame.urlFragment || '') !== expected ||
    http(frame.url).origin !== p.origin
  )
    deny('PAGE_CHANGED');
}
async function previewLive(p, { action, expected, prefix }) {
  if (
    p.intent ||
    p.guard ||
    !['click', 'type'].includes(action?.op) ||
    !/^e\d+$/.test(action.ref) ||
    (action.op === 'type' && typeof action.text !== 'string')
  )
    deny('UNSAFE_ACTION');
  await liveDocument(p, expected);
  const { view } = await inspectPage(p, {
    action: { ...action, op: 'preview', intent: action.op },
    expected,
    prefix,
  });
  if (!view.preview) deny('STALE_TARGET');
  await liveDocument(p, expected);
  const ticket = crypto.randomUUID();
  p.intent = { action, expected, prefix, ticket, context: p.context, expires: Date.now() + 95000 };
  return { preview: view.preview, ticket };
}

// This fixed function runs in the original main world only during an
// approved DOM action. Keep the site's networking and other frames intact.
// Return a remote cleanup function, never a page-accessible global.
function holdPageFocus() {
  if (navigator.userActivation?.isActive) return 'USER_ACTIVE';
  const undo = [];
  const noop = () => undefined;
  const prevent = e => e.preventDefault();
  const restore = () => {
    for (const fn of undo.splice(0).reverse()) {
      try {
        fn();
      } catch {}
    }
  };
  const hold = (obj, key, value = noop) => {
    if (!(key in obj)) return;
    const original = Object.getOwnPropertyDescriptor(obj, key);
    Object.defineProperty(obj, key, { value, configurable: true });
    undo.push(() => {
      if (Object.getOwnPropertyDescriptor(obj, key)?.value !== value) return;
      if (original) Object.defineProperty(obj, key, original);
      else delete obj[key];
    });
  };
  try {
    for (const key of [
      'focus',
      'blur',
      'close',
      'alert',
      'print',
      'moveBy',
      'moveTo',
      'resizeBy',
      'resizeTo',
      'showModalDialog',
    ])
      hold(window, key);
    hold(window, 'confirm', () => false);
    for (const key of ['open', 'prompt']) hold(window, key, () => null);
    for (const proto of [HTMLElement.prototype, SVGElement.prototype]) {
      hold(proto, 'focus');
      hold(proto, 'blur');
    }
    for (const key of [
      'requestFullscreen',
      'webkitRequestFullscreen',
      'requestPointerLock',
      'setPointerCapture',
      'releasePointerCapture',
    ])
      hold(Element.prototype, key);
    for (const proto of [HTMLInputElement.prototype, HTMLSelectElement.prototype]) hold(proto, 'showPicker');
    for (const key of ['submit', 'requestSubmit']) hold(HTMLFormElement.prototype, key);
    window.addEventListener('submit', prevent, true);
    undo.push(() => window.removeEventListener('submit', prevent, true));
    // Fail-safe cleanup on debugger loss. Do not keep overriding APIs after
    // a failed or cancelled action.
    const timer = setTimeout(restore, 3000);
    return () => {
      clearTimeout(timer);
      restore();
    };
  } catch {
    restore();
    return 'UNSAFE_ACTION';
  }
}
async function restoreLive(p) {
  const objectId = p.guard;
  if (!objectId) return;
  p.guard = undefined;
  await raw(p, 'Runtime.callFunctionOn', {
    objectId,
    functionDeclaration: 'function(){this()}',
    silent: true,
    userGesture: false,
  }).catch(() => {});
  await raw(p, 'Runtime.releaseObject', { objectId }).catch(() => {});
  await raw(p, 'Page.setInterceptFileChooserDialog', { enabled: false }).catch(() => {});
}
async function applyLive(p, { ticket, allow }) {
  const item = p.intent;
  p.intent = undefined;
  if (!item || ticket !== item.ticket || p.context !== item.context || Date.now() >= item.expires)
    deny('STALE_TARGET');
  if (allow !== true) return { applied: false };
  await liveDocument(p, item.expected);
  const started = Date.now();
  const { result, exceptionDetails } = await command(p, 'Runtime.evaluate', {
    expression: '(' + holdPageFocus.toString() + ')()',
    contextId: p.context,
    silent: true,
    userGesture: false,
  });
  if (result?.value === 'USER_ACTIVE') deny('USER_ACTIVE');
  if (exceptionDetails || result?.type !== 'function' || !result.objectId) deny('UNSAFE_ACTION');
  p.guard = result.objectId;
  try {
    await command(p, 'Page.setInterceptFileChooserDialog', { enabled: true, cancel: true });
    await liveDocument(p, item.expected);
    if (Date.now() - started > 1500 || Date.now() >= item.expires) deny('STALE_TARGET');
    const { view } = await inspectPage(p, item);
    // Allow the immediate render and its queued focus callbacks to finish.
    await new Promise(resolve => setTimeout(resolve, 180));
    await check(p);
    return { applied: true, pressStopped: view.pressStopped };
  } finally {
    await restoreLive(p);
  }
}
async function decision(p, { token, allow }) {
  const item = p.review;
  if (!item || item.token !== token || p.permit) deny();
  p.review = undefined;
  clearTimeout(item.timer);
  const frame = (await command(p, 'Page.getFrameTree')).frameTree.frame;
  const href = frame.url + (frame.urlFragment || '');
  if (p.context !== item.context || frame.id !== p.frame || href !== item.page) deny();
  if (allow === true) {
    const escaped = item.url.replace(/[.*+?^$(){}|[\]\\]/g, '\\$&');
    const grant = {
      id: p.rule + 3,
      priority: 20,
      action: { type: 'allow' },
      condition: {
        tabIds: [p.id],
        requestMethods: [item.method.toLowerCase()],
        resourceTypes: ['xmlhttprequest'],
        isUrlFilterCaseSensitive: true,
        regexFilter: '^' + escaped + '$',
      },
    };
    await dnr({ addRules: [grant] });
    if (!matches(p) || p.context !== item.context) {
      await revoke(p);
      deny();
    }
    p.permit = item;
    p.expiry = setTimeout(() => void revoke(p).catch(() => dispose(p)), 1800);
  }
  const fired = await evaluate(p, item.context, (key, secret, n, ok) => window[key](secret, n, ok), [
    p.answer,
    p.capability,
    item.serial,
    allow === true,
  ]);
  if (!fired) await revoke(p);
  return {};
}
async function intent(p, params) {
  if (typeof params.payload !== 'string' || params.payload.length > 33000) deny();
  const item = JSON.parse(params.payload);
  if (
    params.executionContextId !== p.context ||
    params.name !== p.bind ||
    item.capability !== p.capability ||
    !Number.isSafeInteger(item.token) ||
    item.token <= 0
  )
    deny();
  const url = http(item.url);
  const page = http(item.page);
  if (
    url.hash ||
    url.href.length > 1500 ||
    !['POST', 'PUT', 'PATCH', 'DELETE'].includes(item.method) ||
    p.review ||
    p.permit ||
    page.origin !== p.origin
  ) {
    await evaluate(p, p.context, (key, secret, n) => window[key](secret, n, false), [
      p.answer,
      p.capability,
      item.token,
    ]);
    return;
  }
  const token = crypto.randomUUID();
  p.review = {
    token,
    method: item.method,
    url: url.href,
    serial: item.token,
    page: page.href,
    context: p.context,
    timer: setTimeout(() => void dispose(p), 95000),
  };
  event(p, 'daily.write', { token, page: page.href, method: item.method, url: url.href });
}
async function paused(p, a) {
  const { requestId, request, resourceType, frameId } = a;
  const response = a.responseStatusCode !== undefined || a.responseErrorReason;
  p.paused.set(requestId, { response: !!response });
  const fail = async () => {
    await raw(p, 'Fetch.failRequest', { requestId, errorReason: 'BlockedByClient' });
    p.paused.delete(requestId);
  };
  if (frameId !== p.frame) return fail();
  if (resourceType === 'Document' && (!p.nav || request.method !== 'GET' || http(request.url).origin !== p.nav)) {
    await fail();
    return dispose(p);
  }
  let approved = false;
  if (!response && !['GET', 'HEAD', 'OPTIONS'].includes(request.method)) {
    const item = p.permit;
    if (
      !item ||
      item.url !== request.url ||
      item.method !== request.method ||
      item.context !== p.context ||
      !['Fetch', 'XHR'].includes(resourceType) ||
      a.redirectedRequestId
    )
      return fail();
    // Close the narrow exception before releasing this one paused request.
    await revoke(p);
    approved = true;
  }
  await check(p);
  const headers = Object.fromEntries(
    Object.entries(request.headers).filter(([k]) =>
      /^(?:origin|sec-fetch-mode|access-control-request-method|access-control-request-private-network|x-(?:http-)?method(?:-override)?)$/i.test(
        k
      )
    )
  );
  const responseHeaders = a.responseHeaders?.filter(h =>
    /^(?:content-type|location|refresh|content-disposition|clear-site-data|www-authenticate)$/i.test(h.name)
  );
  event(p, 'Fetch.requestPaused', {
    requestId,
    frameId,
    resourceType,
    networkId: a.networkId,
    redirectedRequestId: a.redirectedRequestId,
    approved,
    responseStatusCode: a.responseStatusCode,
    responseErrorReason: a.responseErrorReason,
    responseHeaders,
    request: { url: request.url, method: request.method, headers },
  });
}
chrome.debugger.onEvent.addListener((src, m, a) => {
  const p = owned.get(src.tabId);
  if (!p || p.closed || src.sessionId) return;
  if (p.live) {
    if (
      m === 'Runtime.executionContextCreated' &&
      a.context.auxData?.isDefault &&
      a.context.auxData.frameId === p.frame
    ) {
      p.context = a.context.id;
    } else if (m === 'Page.navigatedWithinDocument' && a.frameId === p.frame) {
      p.intent = undefined;
      if (!a.url || !URL.canParse(a.url) || new URL(a.url).origin !== p.origin) return surrender(p.id);
      event(p, m, { frameId: p.frame, url: a.url });
    } else if (
      (m === 'Page.frameNavigated' && !a.frame.parentId) ||
      (m === 'Runtime.executionContextDestroyed' && a.executionContextId === p.context) ||
      m === 'Inspector.targetCrashed' ||
      m === 'Page.windowOpen' ||
      m === 'Page.fileChooserOpened'
    ) {
      void dispose(p, true);
    }
    return;
  }
  if (p.borrow?.mode === 'read') {
    if (
      (m === 'Page.frameNavigated' && !a.frame.parentId) ||
      (m === 'Page.navigatedWithinDocument' && a.frameId === p.frame)
    )
      void dispose(p, true);
    return;
  }
  if (m === 'Runtime.executionContextCreated') {
    const aux = a.context.auxData;
    if (aux?.isDefault && aux.frameId === p.frame) p.context = a.context.id;
  } else if (m === 'Runtime.bindingCalled') void intent(p, a).catch(() => dispose(p));
  else if (m === 'Fetch.requestPaused') void paused(p, a).catch(() => dispose(p));
  else if (m === 'Page.frameNavigated') {
    const f = a.frame;
    if (f.id === p.frame) {
      if (!p.nav || !/^https?:/.test(f.url) || new URL(f.url).origin !== p.nav) {
        void dispose(p);
        return;
      }
      p.origin = p.nav;
      p.committed = true;
      p.loader = f.loaderId;
      p.nav = undefined;
    }
    event(p, m, { frame: { id: f.id, url: f.url, parentId: f.parentId } });
  } else if (
    [
      'Page.frameRequestedNavigation',
      'Page.navigatedWithinDocument',
      'Page.frameAttached',
      'Page.frameDetached',
    ].includes(m)
  ) {
    event(p, m, { frameId: a.frameId, parentFrameId: a.parentFrameId, url: a.url, disposition: a.disposition });
  } else if (m === 'Network.loadingFinished' || m === 'Network.loadingFailed') {
    event(p, m, { requestId: a.requestId });
  } else if (
    [
      'Fetch.authRequired',
      'Page.windowOpen',
      'Page.javascriptDialogOpening',
      'Page.fileChooserOpened',
      'Page.downloadWillBegin',
      'Inspector.targetCrashed',
    ].includes(m)
  )
    void dispose(p);
});

async function handle(c, msg) {
  const { op, args: a, tab: key } = msg;
  if (!/^t[0-9a-f]{32}$/.test(key) || !c.epoch || c !== connection) deny();
  if (op === 'create' || op === 'reserveSelected') {
    if (pages.has(key) || pages.size >= 20) deny();
    const groupKey = a.groupKey ?? key;
    if (typeof groupKey !== 'string' || (groupKey !== key && !/^[a-f0-9]{16}$/.test(groupKey))) deny();
    if (
      a.groupTitle !== undefined &&
      (typeof a.groupTitle !== 'string' ||
        Array.from(a.groupTitle).length > 32 ||
        /[\p{Cc}\p{Cf}]/u.test(a.groupTitle))
    )
      deny();
    const p = {
      connection: c,
      epoch: c.epoch,
      key,
      windowId: c.windowId,
      grant: op === 'reserveSelected' ? selectedFor(c, a.origin) : undefined,
      paused: new Map(),
      groupKey,
      label: a.groupTitle?.trim(),
    };
    pages.set(key, p);
    const job = creating.then(() => {
      if (p.closed || c !== connection || p.epoch !== c.epoch) deny();
      return op === 'reserveSelected' ? reserve(p, a.origin) : create(p);
    });
    creating = job.catch(() => {});
    try {
      return await job;
    } catch (e) {
      // The caller needs the specific reason, not a premature detach event.
      p.explicit = true;
      await dispose(p);
      throw e;
    }
  }
  const p = pages.get(key);
  if (!p && op === 'dispose') return { success: true };
  if (!p || p.connection !== c || p.epoch !== c.epoch) deny();
  if (op === 'dispose') {
    p.explicit = true;
    await dispose(p);
    return { success: true };
  }
  await check(p);
  if (op === 'accept') {
    if (!p.borrow || p.accepted || a.mode !== p.borrow.mode) deny();
    p.live = p.borrow.mode === 'live';
    if (p.live && a.liveActions !== true) deny('LEGACY_CLIENT');
    p.accepted = true;
    return attach(p);
  }
  if (p.borrow && (!p.attached || (p.borrow.mode === 'read' && !['identity', 'inspect'].includes(op)))) deny();
  if (p.live) {
    if (op === 'identity') return {};
    if (op === 'preview') return previewLive(p, a);
    if (op === 'apply') return applyLive(p, a);
    if (op !== 'inspect' || a.action?.op !== 'snapshot') deny('UNSAFE_ACTION');
    p.intent = undefined;
    await liveDocument(p, a.expected);
  }
  switch (op) {
    case 'identity':
      return {};
    case 'inspect':
      return inspectPage(p, a);
    case 'decide':
      return decision(p, a);
    case 'Page.navigate': {
      const url = http(a.url);
      if (p.borrow && (p.borrow.origin !== url.origin || (!p.committed && url.href !== p.borrow.url))) deny();
      if (p.nav || a.frameId !== p.frame || p.review || p.permit) deny();
      await check(p);
      p.nav = url.origin;
      const result = await raw(p, 'Page.navigate', { url: url.href, frameId: p.frame });
      if (!result.loaderId) p.nav = undefined;
      return result;
    }
    case 'Page.getFrameTree': {
      const f = (await command(p, op)).frameTree.frame;
      return { frameTree: { frame: { id: f.id, url: f.url, loaderId: f.loaderId } } };
    }
    case 'Fetch.failRequest':
    case 'Fetch.continueRequest':
    case 'Fetch.continueResponse': {
      const slot = p.paused.get(a.requestId);
      if (!slot || (op !== 'Fetch.failRequest' && slot.response !== (op === 'Fetch.continueResponse'))) deny();
      const params = { requestId: a.requestId };
      if (op === 'Fetch.failRequest') params.errorReason = 'BlockedByClient';
      if (op === 'Fetch.continueRequest') params.interceptResponse = true;
      const result = await command(p, op, params);
      if (p.paused.get(a.requestId) === slot) p.paused.delete(a.requestId);
      return result;
    }
    default:
      deny();
  }
}
function release(c) {
  c.epoch = null;
  for (const p of pages.values()) if (p.connection === c) void dispose(p);
}
// Restore only a per-profile preference. Window and tab identities, native
// ports, task state and approval tickets never survive a browser session.
let generation = 0,
  cancelled = false,
  awaitingWindow = false;
const ordinary = w => w?.type === 'normal' && !w.incognito && Number.isInteger(w.id) && w.id >= 0;
const remembered = async () => !cancelled && (await chrome.storage.local.get('autoConnect')).autoConnect === true;
const storageError = () => chrome.action.setBadgeText({ text: '!' });

// Revoke in memory before asynchronous window queries or a pending native
// handshake can finish. Clear the persistent opt-in even if no port is open.
function cancel(c) {
  if (c && c !== connection) return Promise.resolve();
  cancelled = true;
  awaitingWindow = false;
  generation++;
  const cleared = chrome.storage.local.remove('autoConnect');
  disconnect(c);
  return cleared;
}

async function restore(created) {
  const attempt = generation;
  if (connection || cancelled || !(await remembered())) return;
  // Query window metadata only. Never populate tabs, bring a window to the
  // front, or create one. A profile can start before a normal window exists.
  const windows = (await chrome.windows.getAll({ windowTypes: ['normal'], populate: false })).filter(ordinary);
  if (!windows.length) return;
  // Several restored windows can arrive together after an empty startup.
  // Once connected, opening a second window cannot move the connection.
  if (created && !awaitingWindow && (windows.length !== 1 || windows[0].id !== created.id)) return;
  const candidate = windows.find(w => w.focused) ?? windows[0];
  const current = await chrome.windows.get(candidate.id, { populate: false });
  if (attempt !== generation || cancelled || connection || !ordinary(current)) return;
  enable(current.id, false);
}
// Unpacked builds can be initialized after the window was created and
// receive onInstalled instead of onStartup. Neither event grants consent.
function restoreProfile() {
  if (connection || cancelled) return;
  awaitingWindow = true;
  void restore().catch(() => {});
}
chrome.runtime.onStartup.addListener(restoreProfile);
chrome.runtime.onInstalled.addListener(restoreProfile);
chrome.windows.onCreated.addListener(w => {
  if (ordinary(w)) void restore(w).catch(() => {});
});

function disconnect(c) {
  if (!c) return;
  c.grants.clear();
  release(c);
  c.port.disconnect();
  if (connection === c) connection = undefined;
  chrome.action.setBadgeText({ text: '' });
}
function enable(windowId, manual) {
  generation++;
  awaitingWindow = false;
  const port = chrome.runtime.connectNative(HOST);
  const c = { windowId, port, ready: false, grants: new Map() };
  connection = c;
  port.onDisconnect.addListener(() => {
    void chrome.runtime.lastError;
    c.grants.clear();
    release(c);
    if (connection === c) {
      connection = undefined;
      chrome.action.setBadgeText({ text: '' });
    }
  });
  port.onMessage.addListener(msg => {
    if (connection !== c) return;
    if (msg.bridge === 'ready') {
      // Only a confirmed manual connection may enable future auto-connect.
      // A restored connection can never write a cancelled opt-in back.
      const save = manual ? chrome.storage.local.set({ autoConnect: true }) : Promise.resolve();
      save.then(
        () => {
          if (connection !== c) return;
          cancelled = false;
          c.ready = true;
          chrome.action.setBadgeText({ text: 'ON' });
          chrome.action.setBadgeBackgroundColor({ color: '#5637A3' });
        },
        () => {
          if (connection === c) {
            disconnect(c);
            storageError();
          }
        }
      );
      return;
    }
    if (msg.bridge === 'open') {
      release(c);
      c.epoch = crypto.randomUUID();
      return;
    }
    if (msg.bridge === 'end') {
      release(c);
      return;
    }
    const epoch = c.epoch;
    const answer = (ok, result, code) => {
      if (c === connection && epoch === c.epoch) c.port.postMessage({ id: msg.id, tab: msg.tab, ok, result, code });
    };
    handle(c, msg).then(
      r => answer(true, r),
      e => answer(false, undefined, e instanceof ActionFailure ? e.message : 'UNVERIFIED')
    );
  });
}
chrome.windows.onRemoved.addListener(id => {
  if (connection?.windowId === id) disconnect(connection);
});
chrome.runtime.onMessage.addListener((msg, sender, send) => {
  if (sender.id !== chrome.runtime.id || sender.url !== chrome.runtime.getURL('popup.html')) return;
  (async () => {
    if (msg.op === 'enable') {
      if (connection) deny();
      const attempt = ++generation;
      const w = await chrome.windows.get(msg.windowId, { populate: false });
      if (attempt !== generation || !ordinary(w) || connection) deny();
      enable(w.id, true);
    } else if (msg.op === 'disable') await cancel(connection);
    else if (msg.op === 'grant') await grantTab(connection, msg);
    else if (msg.op === 'withdraw') {
      const c = connection;
      if (!c || c.windowId !== msg.windowId || !Number.isInteger(msg.id)) deny();
      c.grants.delete(msg.id);
      const p = owned.get(msg.id);
      if (p?.borrow && p.connection === c) await dispose(p, true);
    }
    const autoConnect = await remembered();
    const here = connection?.windowId === msg.windowId;
    const grant = here && connection?.grants.get(msg.id);
    const page = here && owned.get(msg.id);
    return {
      connected: !!connection?.ready,
      busy: !!connection,
      here,
      selection: grant?.mode,
      reservedElsewhere: !!(here && !grant && msg.origin && selectedFor(connection, msg.origin)),
      taskTab: !!page && !page.borrow,
      borrowed: page?.borrow?.mode,
      count: pages.size,
      autoConnect,
    };
  })().then(send, () => send({ error: true }));
  return true;
});
