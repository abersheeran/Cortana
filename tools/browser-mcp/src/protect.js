// Run before site scripts in both managed browser modes. Ask before creating
// a native write so debugger teardown cannot resume an unapproved request.
// Chrome's network layer independently checks each one-shot permit.
export function protect(binding, answer, capability) {
  const deny = () => new DOMException('Cortana requires approval for this write.', 'NotAllowedError');
  const freeze = (obj, key, value) =>
    Object.defineProperty(obj, key, {
      configurable: false,
      writable: false,
      value,
    });
  let ask = window[binding];
  const stringify = JSON.stringify;
  const send = window.fetch.bind(window);
  const RequestClass = window.Request;
  const urlOf = window.URL;
  const nativeOpen = XMLHttpRequest.prototype.open;
  const nativeSend = XMLHttpRequest.prototype.send;
  const nativeAbort = XMLHttpRequest.prototype.abort;
  const setHeader = XMLHttpRequest.prototype.setRequestHeader;
  const records = new WeakMap();
  const pending = new Map();
  let serial = 0;
  const id = () => ++serial;
  const write = method => ['POST', 'PATCH', 'PUT', 'DELETE'].includes(method);
  const read = method => ['GET', 'HEAD'].includes(method);
  function schedule(method, url, run, cancel) {
    if (!write(method) || pending.size >= 8) return cancel();
    const token = id();
    const timer = setTimeout(() => finish(token, false), 100000);
    pending.set(token, { run, cancel, timer });
    try {
      ask(stringify({ token, method, url, page: location.href, capability }));
    } catch {
      finish(token, false);
    }
  }
  function finish(token, ok) {
    const item = pending.get(token);
    if (!item) return false;
    pending.delete(token);
    clearTimeout(item.timer);
    if (ok) item.run();
    else item.cancel();
    return true;
  }
  freeze(window, answer, (secret, token, ok, nextBinding, nextCapability) => {
    if (secret !== capability) return false;
    if (token !== 0) return finish(token, ok);
    // Token zero is reserved for the extension. Never carry a prior task's
    // pending request or reply capability into a new debugger session.
    if (typeof window[nextBinding] !== 'function' || typeof nextCapability !== 'string') return false;
    ask = window[nextBinding];
    capability = nextCapability;
    for (const id of [...pending.keys()]) finish(id, false);
    return true;
  });
  freeze(window, 'fetch', async (input, init) => {
    if (init?.body instanceof ReadableStream) throw deny();
    const req = new RequestClass(input, init);
    if (read(req.method)) return send(req);
    if (req.signal.aborted) throw deny();
    const url = new urlOf(req.url);
    url.hash = '';
    return new Promise((resolve, reject) => {
      const cancel = () => reject(deny());
      schedule(
        req.method,
        url.href,
        () => {
          if (req.signal.aborted) return cancel();
          resolve(send(req, { redirect: 'error' }));
        },
        cancel
      );
    });
  });
  freeze(XMLHttpRequest.prototype, 'open', function (method, url, async = true, ...more) {
    const u = new urlOf(String(url), document.baseURI);
    u.hash = '';
    const verb = String(method).toUpperCase();
    if (!read(verb) && (!async || !write(verb) || more.length)) throw deny();
    const result = nativeOpen.call(this, verb, u.href, async, ...more);
    records.set(this, { method: verb, url: u.href, sent: false });
    return result;
  });
  freeze(XMLHttpRequest.prototype, 'setRequestHeader', function (...args) {
    if (records.get(this)?.sent) throw deny();
    return setHeader.apply(this, args);
  });
  freeze(XMLHttpRequest.prototype, 'abort', function () {
    records.delete(this);
    return nativeAbort.call(this);
  });
  freeze(XMLHttpRequest.prototype, 'send', function (body = null) {
    const xhr = this;
    const state = records.get(xhr);
    if (!state || state.sent) throw deny();
    if (read(state.method)) return nativeSend.call(xhr, body);
    // Do not send mutable input that could be changed during owner review.
    if (body instanceof URLSearchParams) body = new URLSearchParams(body);
    else if (body instanceof ArrayBuffer) body = body.slice(0);
    else if (ArrayBuffer.isView(body))
      body = new Uint8Array(new Uint8Array(body.buffer, body.byteOffset, body.byteLength));
    else if (body !== null && typeof body !== 'string' && !(body instanceof Blob)) throw deny();
    state.sent = true;
    const cancel = () => {
      if (records.get(xhr) !== state) return;
      records.delete(xhr);
      nativeAbort.call(xhr);
      xhr.dispatchEvent(new ProgressEvent('error'));
      xhr.dispatchEvent(new ProgressEvent('loadend'));
    };
    schedule(
      state.method,
      state.url,
      () => {
        if (records.get(xhr) !== state || xhr.readyState !== 1) return;
        try {
          nativeSend.call(xhr, body);
        } catch {
          cancel();
        }
      },
      cancel
    );
  });
}
