// One browser WebSocket per target. Chromium owns the lifetime of hidden
// targets, including the failure where createTarget ran but its reply was lost.
// Do not use extension:// here: its bootstrap opens a visible connect page.
import { randomUUID } from 'node:crypto';
import { guardPage, type Action, type View } from './dom.js';
import { protect } from './protect.js';
import { ChromeFailure, type Daily } from './daily.js';
import { externalAllowed, safeDestination, type NetworkGate } from './network.js';

type Params = Record<string, unknown>;
type Reply = Record<string, any>;
type Pending = { resolve: (result: Reply) => void; reject: (error: Error) => void };
const stopped = () => new Error('SharedBackgroundUnavailable: hidden target lost or unsafe.');
const denied = () => new Error('SharedBackgroundUnavailable: browser cannot guarantee a hidden target.');

export function endpoint(value?: string): URL {
  if (!value || !/^ws:\/\/127\.0\.0\.1:\d{1,5}\/devtools\/browser\/[a-f0-9-]{36}$/i.test(value))
    throw new Error('SharedBackgroundUnavailable: a pinned loopback browser WebSocket is required.');
  try {
    const url = new URL(value);
    if (Number(url.port) > 0) return url;
  } catch {
    /* Do not expose the endpoint in errors. */
  }
  throw denied();
}

export function webUrl(value: string): string {
  let url;
  try {
    url = new URL(value);
  } catch {
    throw new Error('Expected an absolute HTTP(S) URL.');
  }
  if (!['https:', 'http:'].includes(url.protocol) || url.href.split('/')[2]?.includes('@'))
    throw new Error('Only HTTP(S) navigation without credentials is supported.');
  return url.href;
}

async function preflight(url: URL, signal: AbortSignal) {
  // CDP implementations can silently ignore unknown parameters. Never probe
  // support by first opening a potentially foreground target.
  const response = await fetch('http://' + url.host + '/json/protocol', {
    signal,
    redirect: 'error',
    credentials: 'omit',
  });
  if (!response.ok) throw denied();
  type Schema = {
    domains: { domain: string; commands: { name: string; parameters?: { name: string; type: string }[] }[] }[];
  };
  const protocol = (await response.json()) as Schema;
  const flags = protocol.domains
    .find(d => d.domain === 'Target')
    ?.commands.find(c => c.name === 'createTarget')?.parameters;
  if (!['hidden', 'background', 'focus'].every(name => flags?.some(p => p.name === name && p.type === 'boolean')))
    throw denied();
}

function dynamicPolicy(origin: string, interactive: boolean) {
  const loopback = ['localhost', '127.0.0.1', '[::1]'].includes(new URL(origin).hostname);
  const extra = !interactive ? '' : ' https:' + (loopback ? ' http://127.0.0.1:* http://localhost:*' : '');
  return [
    'sandbox allow-scripts allow-same-origin',
    "default-src 'none'",
    "base-uri 'self'",
    "form-action 'none'",
    "object-src 'none'",
    "frame-src 'none'",
    "worker-src 'none'",
    "script-src 'self' 'unsafe-inline'" + extra,
    "style-src 'self' 'unsafe-inline'" + extra,
    "img-src 'self' data:" + extra,
    "font-src 'self' data:" + extra,
    "connect-src 'self'" + extra,
  ].join('; ');
}
const permissions = [
  'camera',
  'microphone',
  'geolocation',
  'display-capture',
  'clipboard-read',
  'clipboard-write',
  'fullscreen',
  'payment',
  'usb',
  'serial',
  'hid',
  'autoplay',
  'picture-in-picture',
  'window-management',
  'screen-wake-lock',
  'publickey-credentials-get',
  'publickey-credentials-create',
  'identity-credentials-get',
  'local-fonts',
  'midi',
]
  .map(name => name + '=()')
  .join(', ');

function documentUrl(url: string) {
  const parsed = new URL(url);
  parsed.hash = '';
  return parsed.href;
}

type Header = { name: string; value: string };
type Navigation = {
  url: string;
  request?: string;
  previous?: string;
  hops: number;
  accepted?: boolean;
};

function unsafeHeaders(headers: Header[]) {
  const dispositions = headers.filter(h => h.name.toLowerCase() === 'content-disposition');
  return (
    headers.some(h => /^(?:refresh|clear-site-data|www-authenticate)$/i.test(h.name)) ||
    dispositions.length > 1 ||
    dispositions.some(h => !/^\s*inline\s*(?:;[^,\r\n]*)?$/i.test(h.value))
  );
}

export class HiddenTarget {
  gate?: NetworkGate;
  private grants = new Map<string, Promise<boolean>>();
  private paused = new Set<string>();
  private permitted = new Set<string>();
  private clock() {
    return this.gate?.time ?? Date.now();
  }
  private scripting = false;
  private readOnly = false;
  private direct = false;
  get live() {
    return this.direct;
  }
  private binding?: { name: string; answer: string; capability: string };
  private context?: number;
  private permit?: { gate: NetworkGate; location: string; url: string; method: string; expires: number };
  get existingReadOnly() {
    return this.readOnly;
  }
  get reportedUrl() {
    if (!this.daily?.group.origin) return this.url;
    const url = new URL(this.url);
    return url.origin + url.pathname;
  }
  private origin?: string;
  private pendingResources = new Set<string>();
  private lastActivity = 0;
  private blocked = 0;
  get blockedRequests() {
    return this.blocked;
  }
  get dynamic() {
    return this.scripting;
  }

  private socket?: WebSocket;
  private next = 0;
  private pending = new Map<number, Pending>();
  private session?: string;
  private target?: string;
  private frame?: string;
  private loading?: Navigation;
  private children = new Set<string>();
  private stopped = false;
  private lifetime = new AbortController();
  private abort?: () => void;
  private onStop: () => void;
  url = 'about:blank';

  constructor(
    onStop: () => void,
    readonly daily?: Daily
  ) {
    this.onStop = onStop;
  }

  stop() {
    if (this.stopped) return;
    this.gate?.close();
    // Explicitly fail paused requests before detaching the debugger.
    for (const requestId of this.paused)
      void this.send('Fetch.failRequest', { requestId, errorReason: 'BlockedByClient' }).catch(() => {});
    this.stopped = true;
    this.lifetime.abort();
    this.abort?.();
    for (const waiter of this.pending.values()) waiter.reject(stopped());
    this.pending.clear();
    this.socket?.close();
    this.daily?.bridge.release(this.daily.tab);
    this.onStop();
  }

  private send(method: string, params: Params = {}, sessionId = this.session): Promise<Reply> {
    if (this.daily && !this.stopped) return this.daily.bridge.call(this.daily.tab, method, params);
    const socket = this.socket;
    if (this.stopped || socket?.readyState !== WebSocket.OPEN) return Promise.reject(stopped());
    return new Promise((resolve, reject) => {
      const id = ++this.next;
      this.pending.set(id, { resolve, reject });
      socket.send(JSON.stringify({ id, method, params, ...(sessionId ? { sessionId } : {}) }));
    });
  }

  private receive(message: Reply) {
    if (message.id) {
      const pending = this.pending.get(message.id);
      if (!pending) return;
      this.pending.delete(message.id);
      if (message.error) {
        pending.reject(new Error(message.error.message));
      } else pending.resolve(message.result);
      return;
    }
    const { method, params, sessionId } = message;
    if (
      method === 'Target.detachedFromTarget' ||
      method === 'Target.targetCrashed' ||
      method === 'Inspector.detached' ||
      method === 'Inspector.targetCrashed'
    )
      return this.stop();
    if (!this.session || sessionId !== this.session || this.stopped) return;
    if (method === 'daily.write' && this.daily) {
      void this.reviewWrite(params).catch(() => this.stop());
      return;
    }
    if (method === 'Runtime.executionContextCreated' && this.binding) {
      const { id, auxData } = params.context;
      if (auxData?.isDefault && auxData.frameId === this.frame) this.context = id;
      return;
    }
    if (method === 'Runtime.bindingCalled' && this.binding) {
      if (
        params.executionContextId !== this.context ||
        params.name !== this.binding.name ||
        typeof params.payload !== 'string' ||
        params.payload.length > 33000
      )
        return this.stop();
      const intent = JSON.parse(params.payload);
      if (intent.capability !== this.binding.capability || !Number.isSafeInteger(intent.token) || intent.token <= 0)
        return this.stop();
      void this.reviewWrite(intent, params.executionContextId).catch(() => this.stop());
      return;
    }
    if (method === 'Fetch.requestPaused') {
      this.paused.add(params.requestId);
      void this.intercept(params)
        .catch(() => this.stop())
        .finally(() => this.paused.delete(params.requestId));
    } else if (method === 'Network.loadingFinished' || method === 'Network.loadingFailed') {
      if (this.pendingResources.delete(params.requestId)) this.lastActivity = Date.now();
    } else if (method === 'Page.frameAttached') {
      // A sandboxed placeholder belongs to the document, not to our tab list.
      // Keep blocking its requests and never inspect, click or type inside it.
      if (
        !this.scripting ||
        params.frameId === this.frame ||
        (params.parentFrameId !== this.frame && !this.children.has(params.parentFrameId))
      )
        return this.stop();
      this.children.add(params.frameId);
    } else if (method === 'Page.frameDetached') {
      this.children.delete(params.frameId);
    } else if (method === 'Page.frameRequestedNavigation') {
      if (this.children.has(params.frameId) && params.disposition === 'currentTab') return;
      // Detaching at this point can *resume* an intercepted HTTP request.
      // Wait for Fetch.requestPaused to explicitly fail it before teardown.
      if (params.disposition !== 'currentTab' || !/^https?:/.test(params.url)) this.stop();
    } else if (method === 'Page.frameNavigated') {
      if (params.frame.parentId && this.children.has(params.frame.id)) return;
      if (
        params.frame.id !== this.frame ||
        !this.loading ||
        documentUrl(params.frame.url) !== documentUrl(this.loading.url)
      )
        this.stop();
    } else if (method === 'Page.navigatedWithinDocument') {
      if (this.children.has(params.frameId)) return;
      if (!this.scripting || params.frameId !== this.frame || new URL(params.url).origin !== this.origin)
        return this.stop();
      this.url = webUrl(params.url);
      this.lastActivity = Date.now();
    } else if (
      [
        'Page.windowOpen',
        'Page.javascriptDialogOpening',
        'Page.fileChooserOpened',
        'Page.downloadWillBegin',
        'Fetch.authRequired',
      ].includes(method)
    )
      this.stop();
  }

  // Read access is bounded by the document, including its scheme and port.
  // A write never consults the read grant. Only Chromium sends the request.
  private async resource(p: Reply) {
    const { requestId, request, resourceType } = p;
    const reject = async () => {
      ++this.blocked;
      await this.send('Fetch.failRequest', { requestId, errorReason: 'BlockedByClient' });
    };
    if (p.responseStatusCode !== undefined || p.responseErrorReason) {
      const unsafe =
        !this.permitted.delete(requestId) ||
        p.responseErrorReason ||
        (p.responseStatusCode >= 300 && p.responseStatusCode !== 304 && p.responseStatusCode < 400) ||
        unsafeHeaders(p.responseHeaders ?? []);
      if (unsafe) await reject();
      else await this.send('Fetch.continueResponse', { requestId });
      return;
    }
    const url = new URL(request.url);
    const page = this.origin,
      gate = this.gate,
      grants = this.grants;
    const location = this.url;
    const method = request.method;
    const write = ['POST', 'PUT', 'PATCH', 'DELETE'].includes(method);
    // Chromium versions report a browser preflight as XHR or Preflight.
    // Require the browser-controlled headers. Never permit arbitrary OPTIONS.
    const header = (key: string) =>
      Object.entries(request.headers as Record<string, string>).find(([name]) => name.toLowerCase() === key)?.[1] ??
      '';
    const cors =
      method === 'OPTIONS' &&
      ['XHR', 'Preflight', 'Fetch'].includes(resourceType) &&
      url.origin !== page &&
      header('origin') === page &&
      header('sec-fetch-mode') === 'cors' &&
      ['GET', 'HEAD', 'POST', 'PUT', 'PATCH', 'DELETE'].includes(header('access-control-request-method')) &&
      !header('access-control-request-private-network');
    const api = ['XHR', 'Fetch'].includes(resourceType);
    if (
      !this.scripting ||
      !page ||
      url.href.split('/')[2]?.includes('@') ||
      !['http:', 'https:'].includes(url.protocol) ||
      p.frameId !== this.frame ||
      p.redirectedRequestId ||
      (!cors &&
        !(write && api) &&
        !(
          ['GET', 'HEAD'].includes(method) &&
          (api || ['Script', 'Stylesheet', 'Font', 'Image'].includes(resourceType))
        )) ||
      Object.keys(request.headers).some(name => /^x-(?:http-)?method(?:-override)?$/i.test(name))
    )
      return reject();

    if (p.networkId && (api || resourceType === 'Script')) {
      this.pendingResources.add(p.networkId);
      this.lastActivity = Date.now();
    }
    if (url.origin !== page) {
      const kind = api || cors ? 'api' : resourceType;
      const key = kind + ':' + url.origin;
      if (!grants.has(key)) {
        if (!gate || grants.size >= 48) return reject();
        grants.set(
          key,
          externalAllowed(page, url).then(eligible =>
            eligible && gate === this.gate && grants === this.grants
              ? gate.ask(page, 'READ', url.origin, kind)
              : false
          )
        );
      }
      if (!(await grants.get(key))) return reject();
    }
    if (write) {
      // No stale authorization after a route change, an aborted request
      // or a different operation taking the same tab.
      const current = () =>
        !!p.networkId &&
        this.pendingResources.has(p.networkId) &&
        gate === this.gate &&
        this.url === location &&
        grants === this.grants;
      if (!gate || !current()) return reject();
      if (this.daily) {
        if (p.approved !== true) return reject();
      } else {
        const permit = this.permit;
        this.permit = undefined;
        if (
          !permit ||
          permit.gate !== gate ||
          permit.location !== location ||
          permit.url !== url.href ||
          permit.method !== method ||
          Date.now() >= permit.expires
        )
          return reject();
      }
      await this.identity();
      if (!current()) return reject();
    }
    if (this.stopped || grants !== this.grants || (write && this.gate !== gate)) return reject();
    this.permitted.add(requestId);
    this.lastActivity = Date.now();
    await this.send('Fetch.continueRequest', { requestId, interceptResponse: true });
  }

  // Permit precisely one top-level document per explicit navigation. The
  // second interception happens before the response reaches the renderer.
  private async intercept(p: Reply) {
    const load = this.loading;
    const { requestId } = p;
    if (p.resourceType !== 'Document') return this.resource(p);
    if (this.children.has(p.frameId)) {
      ++this.blocked;
      await this.send('Fetch.failRequest', { requestId, errorReason: 'BlockedByClient' });
      return;
    }
    if (
      !load ||
      p.frameId !== this.frame ||
      p.request.method !== 'GET' ||
      p.request.url !== documentUrl(load.url) ||
      (!load.request && p.redirectedRequestId !== load.previous)
    ) {
      await this.send('Fetch.failRequest', { requestId, errorReason: 'BlockedByClient' });
      throw stopped();
    }
    if (p.responseStatusCode === undefined && !p.responseErrorReason && !load.request) {
      load.request = requestId;
      await this.send('Fetch.continueRequest', { requestId, interceptResponse: true });
      return;
    }
    const headers: Header[] = p.responseHeaders ?? [];
    // Never forward a mutation, change scheme/host/port, switch tabs or
    // grant a redirect to a subresource. Require the exact preceding CDP ID.
    if (
      this.scripting &&
      load.request === requestId &&
      !load.accepted &&
      [301, 302, 303, 307, 308].includes(p.responseStatusCode) &&
      !unsafeHeaders(headers) &&
      load.hops < 5
    ) {
      const locations = headers.filter(h => h.name.toLowerCase() === 'location');
      let next: string | undefined;
      if (locations.length === 1 && locations[0]?.value.trim()) {
        try {
          next = webUrl(new URL(locations[0].value, load.url).href);
        } catch {
          /* deny below */
        }
      }
      if (next && new URL(next).origin === new URL(load.url).origin) {
        load.previous = requestId;
        load.request = undefined;
        load.hops++;
        this.url = load.url = next;
        await this.send('Fetch.continueResponse', { requestId });
        return;
      }
    }
    const mime = headers?.find(h => h.name.toLowerCase() === 'content-type')?.value;
    if (
      load.request !== requestId ||
      load.accepted ||
      p.responseStatusCode !== 200 ||
      !mime ||
      !/^text\/(?:html|plain)(?:\s*;|$)/i.test(mime) ||
      unsafeHeaders(headers)
    ) {
      await this.send('Fetch.failRequest', { requestId, errorReason: 'BlockedByClient' });
      throw stopped();
    }
    load.accepted = true;
    this.origin = new URL(load.url).origin;
    const guarded = [
      ...headers,
      {
        name: 'Content-Security-Policy',
        value: this.scripting
          ? dynamicPolicy(this.origin, !!this.gate)
          : "sandbox allow-same-origin; default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'",
      },
      { name: 'Permissions-Policy', value: permissions },
      { name: 'Referrer-Policy', value: 'no-referrer' },
    ];
    // Keep Chromium's original network context, origin and response body.
    await this.send('Fetch.continueResponse', { requestId, responseCode: 200, responseHeaders: guarded });
  }

  async connectDaily() {
    if (!this.daily || this.stopped) throw denied();
    this.session = 'daily';
    const { bridge, tab, group } = this.daily;
    let data = await bridge.attach(tab, group, msg => this.receive({ ...msg, sessionId: 'daily' }));
    if (group.origin) {
      const mode = data.mode;
      if (data.standing !== true || !['read', 'control', 'live'].includes(mode) || !this.gate || this.stopped)
        throw denied();
      this.readOnly = mode === 'read';
      this.direct = mode === 'live';
      if (this.direct && !this.gate.liveActions) throw new ChromeFailure('LEGACY_CLIENT');
      const method = this.direct ? 'SELECTED_LIVE' : this.readOnly ? 'SELECTED_READ' : 'SELECTED_CONTROL';
      if (!(await this.gate.ask(group.origin, method, group.origin)) || this.stopped) throw denied();
      data = await this.send('accept', { mode, liveActions: this.direct });
      if (typeof data.url !== 'string' || new URL(webUrl(data.url)).origin !== group.origin) throw denied();
    }
    if (this.stopped || !data.frame) {
      bridge.release(tab);
      throw stopped();
    }
    this.frame = data.frame;
    this.scripting = !this.readOnly;
    await this.identity();
    if (group.origin) {
      // A loaded page may already have retained native write APIs. Read it
      // in place, or re-enter the same URL under pre-document protections.
      if (this.readOnly) this.url = data.url;
      else if (data.resume === true || this.direct) {
        this.url = data.url;
        this.origin = group.origin;
      } else await this.navigate(data.url);
    }
  }

  async readDaily(action: Action, prefix: string): Promise<View> {
    if (!this.daily || ((this.readOnly || this.direct) && action.op !== 'snapshot')) throw denied();
    const { view } = await this.send('inspect', { action, expected: this.url, prefix });
    if (!view) throw stopped();
    return view;
  }

  // Existing apps can send writes over an already-open WebSocket or a worker.
  // Review the exact user-visible action before any DOM mutation or event.
  async performLive(action: Action, prefix: string) {
    const gate = this.gate;
    const expected = this.url;
    const origin = this.origin;
    if (
      !this.daily ||
      !this.direct ||
      !gate?.liveActions ||
      !origin ||
      !action.ref ||
      !['type', 'click'].includes(action.op)
    )
      throw denied();
    const { preview, ticket } = await this.send('preview', { action, expected, prefix });
    if (!preview || typeof ticket !== 'string' || !ticket || !preview.label || !preview.context) throw denied();
    const method = action.op === 'click' ? 'LIVE_CLICK' : 'LIVE_TYPE';
    const allow = await gate.ask(origin, method, origin, method, [preview.label, preview.context]);
    if (this.stopped || gate !== this.gate || expected !== this.url) throw new ChromeFailure('PAGE_CHANGED');
    const result = await this.send('apply', { ticket, allow });
    if (result.applied !== allow) throw denied();
    return { applied: allow, pressStopped: result.pressStopped === true };
  }

  // A paused request may resume when CDP detaches. Hold the write in the
  // renderer until the owner approves, then check it again at interception.
  private async reviewWrite(p: Reply, contextId?: number) {
    const gate = this.gate,
      page = this.origin,
      grants = this.grants;
    const expected = this.url;
    const url = new URL(webUrl(p.url));
    const current = () => !this.stopped && this.gate === gate && grants === this.grants && expected === this.url;
    let allow = false;
    if (gate && page && expected === p.page && ['POST', 'PATCH', 'DELETE', 'PUT'].includes(p.method)) {
      const key = 'api:' + url.origin;
      if (url.origin !== page && !grants.has(key) && grants.size < 48) {
        grants.set(
          key,
          externalAllowed(page, url).then(ok => (ok && current() ? gate.ask(page, 'READ', url.origin, 'api') : false))
        );
      }
      if ((url.origin === page || (await grants.get(key))) && current()) {
        allow = await gate.ask(page, p.method, safeDestination(url));
      }
    }
    if (this.stopped) return;
    if (this.daily) {
      await this.send('decide', { token: p.token, allow: allow && current() });
    } else {
      const binding = this.binding;
      if (!binding || !contextId || contextId !== this.context) throw stopped();
      await this.identity();
      const approved = !!(
        gate &&
        allow &&
        current() &&
        contextId === this.context &&
        (!this.permit || this.permit.gate !== gate || Date.now() >= this.permit.expires)
      );
      if (approved && gate)
        this.permit = { gate, location: expected, url: url.href, method: p.method, expires: Date.now() + 1800 };
      const args = [binding.capability, p.token, approved].map(v => JSON.stringify(v)).join(',');
      const { result, exceptionDetails } = await this.send('Runtime.evaluate', {
        expression: 'window[' + JSON.stringify(binding.answer) + '](' + args + ')',
        contextId,
        returnByValue: true,
        userGesture: false,
      });
      if (exceptionDetails || !result?.value) {
        this.permit = undefined;
        throw stopped();
      }
    }
    this.lastActivity = Date.now();
  }

  async connect(url: URL, ownedHeadless = false) {
    await preflight(url, this.lifetime.signal).catch(() => {
      throw denied();
    });
    if (this.stopped) throw stopped();
    const socket = (this.socket = new WebSocket(url));
    socket.onclose = socket.onerror = () => this.stop();
    socket.onmessage = event => {
      try {
        this.receive(JSON.parse(String(event.data)));
      } catch {
        this.stop();
      }
    };
    await new Promise<void>((resolve, reject) => {
      this.abort = () => reject(stopped());
      socket.onopen = () => {
        this.abort = undefined;
        resolve();
      };
    });
    const blank = 'about:blank#' + randomUUID();
    const { targetId } = await this.send('Target.createTarget', {
      url: blank,
      hidden: true,
      background: true,
      focus: false,
    });
    if (!targetId) throw denied();
    const { targetInfo } = await this.send('Target.getTargetInfo', { targetId });
    if (
      targetInfo?.targetId !== targetId ||
      targetInfo.type !== 'other' ||
      targetInfo.url !== blank ||
      targetInfo.openerId ||
      targetInfo.attached
    )
      throw denied();
    this.target = targetId;
    this.session = (await this.send('Target.attachToTarget', { targetId, flatten: true })).sessionId;
    if (!this.session) throw denied();
    await this.identity();
    await this.send('Page.enable');
    this.frame = (await this.send('Page.getFrameTree')).frameTree.frame.id;
    if (!this.frame) throw denied();
    if (ownedHeadless) {
      const { arguments: flags } = await this.send('Browser.getBrowserCommandLine', {}, '');
      if (!flags?.includes('--headless=new') || !flags.includes('--disable-extensions')) throw denied();
      // Hidden targets have no host window and can otherwise lay out at 0 × 0.
      await this.send('Emulation.setDeviceMetricsOverride', {
        width: 1280,
        height: 800,
        deviceScaleFactor: 1,
        mobile: false,
      });
      const name = 'ct' + randomUUID().replaceAll('-', '');
      this.binding = { name: name + 'Ask', answer: name + 'Reply', capability: randomUUID() };
      const keys = [this.binding.name, this.binding.answer, this.binding.capability].map(v => JSON.stringify(v));
      await this.send('Runtime.enable');
      await this.send('Runtime.addBinding', { name: this.binding.name });
      await this.send('Page.addScriptToEvaluateOnNewDocument', {
        source: '(' + guardPage.toString() + ')();(' + protect.toString() + ')(' + keys.join(',') + ')',
      });
      await this.send('Network.enable');
      this.scripting = true;
    } else {
      await this.send('Emulation.setScriptExecutionDisabled', { value: true });
    }
    await this.send('Page.setInterceptFileChooserDialog', { enabled: true, cancel: true });
    await this.send('Network.setBypassServiceWorker', { bypass: true });
    await this.send('Network.setCacheDisabled', { cacheDisabled: true });
    await this.send('Fetch.enable', {
      patterns: [{ urlPattern: '*', requestStage: 'Request' }],
      handleAuthRequests: true,
    });
  }

  private async identity() {
    if (this.daily && !this.stopped) {
      await this.send('identity');
      return;
    }
    if (!this.target || !this.session || this.stopped) throw stopped();
    const { targetInfo } = await this.send('Target.getTargetInfo');
    if (
      targetInfo?.targetId !== this.target ||
      targetInfo.type !== 'other' ||
      !targetInfo.attached ||
      targetInfo.openerId
    )
      throw stopped();
    try {
      await this.send('Browser.getWindowForTarget', { targetId: this.target }, '');
    } catch (error) {
      if (error instanceof Error && error.message === 'Browser window not found') return;
      throw stopped();
    }
    throw stopped();
  }

  async navigate(value: string) {
    if (this.direct) throw denied();
    await this.identity();
    const url = webUrl(value);
    if (this.readOnly || (this.daily?.group.origin && new URL(url).origin !== this.daily.group.origin))
      throw denied();
    // An explicit hash change stays in the same document. It has no
    // network response to intercept or loader ID to attest.
    if (this.scripting && this.origin && url !== this.url && documentUrl(this.url) === documentUrl(url)) {
      const result = await this.send('Page.navigate', { url, frameId: this.frame });
      if (result.errorText || result.isDownload || result.loaderId || result.frameId !== this.frame) throw stopped();
      this.url = url;
      return;
    }
    this.grants = new Map();
    this.permitted.clear();
    this.pendingResources.clear();
    this.blocked = 0;
    this.origin = undefined;
    this.url = url;
    const load: Navigation = { url, hops: 0 };
    this.loading = load;
    const result = await this.send('Page.navigate', { url, frameId: this.frame });
    if (result.errorText || result.isDownload || !result.loaderId || result.frameId !== this.frame || !load.accepted)
      throw stopped();
    for (;;) {
      const {
        frameTree: { frame },
      } = await this.send('Page.getFrameTree');
      if (frame.loaderId === result.loaderId && new URL(frame.url).origin === this.origin) break;
      await new Promise(resolve => setTimeout(resolve, 20));
    }
    this.loading = undefined;
  }

  async settle(initial: boolean) {
    if (!this.scripting || !this.origin) return;
    const start = this.clock();
    do {
      await new Promise(resolve => setTimeout(resolve, 50));
      if (this.stopped) throw stopped();
      if (!this.gate?.waiting && this.clock() - start > 3500) break;
    } while (
      this.gate?.waiting ||
      this.pendingResources.size ||
      Date.now() - this.lastActivity < 170 ||
      this.clock() - start < (initial ? 520 : 240)
    );
  }

  async read(expression: string) {
    await this.identity();
    const { executionContextId } = await this.send('Page.createIsolatedWorld', {
      frameId: this.frame,
      worldName: 'cortana-safe-dom',
    });
    if (!executionContextId) throw stopped();
    const { result, exceptionDetails } = await this.send('Runtime.evaluate', {
      contextId: executionContextId,
      expression,
      awaitPromise: this.scripting,
      returnByValue: true,
      userGesture: false,
    });
    if (exceptionDetails || !result?.value) throw stopped();
    await this.identity();
    return result.value;
  }

  async close() {
    try {
      await this.identity();
      const result = this.daily
        ? await this.send('dispose')
        : await this.send('Target.closeTarget', { targetId: this.target }, '');
      if (result.success !== true) throw stopped();
      if (this.daily) this.daily.bridge.release(this.daily.tab, false);
    } finally {
      this.stop();
    }
  }
}
