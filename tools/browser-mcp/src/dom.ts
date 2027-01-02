export type Action = {
  op: 'snapshot' | 'click' | 'type' | 'preview';
  intent?: 'click' | 'type';
  ref?: string;
  text?: string;
  waitForText?: string;
  textOffset?: number;
  refOffset?: number;
};
export type View = {
  title: string;
  url: string;
  rows: string[];
  follow?: string;
  pressStopped?: boolean;
  waiting?: boolean;
  preview?: { label: string; context: string };
};

// Only this fixed function runs in the isolated world. A late render cannot
// silently retarget an approved action to a changed button or a new URL.
export function inspect(
  action: Action,
  expected: string,
  prefix: string,
  dynamic: boolean,
  allowViewing = false,
  live = false
): View | null {
  type Saved = { el: HTMLElement; url: string; signature: string };
  type Pending = { saved: Saved; intent: 'click' | 'type'; text?: string };
  const scope = globalThis as typeof globalThis & {
    refs?: Map<string, Saved>;
    pending?: Pending;
    chat?: ReturnType<typeof chatState>;
  };
  // Consume on every attempt, including a stale or mismatched action.
  const pending = scope.pending;
  delete scope.pending;
  if (
    (!allowViewing && document.hasFocus()) ||
    (expected === 'about:blank' ? location.protocol !== 'about:' : location.href !== expected)
  )
    return null;
  const view: View = { title: document.title, url: expected, rows: [] };
  const editor = '[contenteditable=""],[contenteditable="true" i],[contenteditable="plaintext-only" i]';
  const chats = '[role="option"],.ListItem-button,.chatlist-chat';
  const send = '.btn-send,.send-message-button,.Button.send';
  const rich = (el: HTMLElement) =>
    el.matches(editor) &&
    el.isContentEditable &&
    !el.parentElement?.isContentEditable &&
    !el.matches('html,body,form,a,button,label') &&
    !el.querySelector(
      '[contenteditable],button,a[href],input,textarea,select,[role="button"],[role="textbox"],[aria-readonly="true"]'
    );
  const sensitive = (el: HTMLElement) =>
    !!el.closest(
      '[autocomplete*="password" i],[autocomplete="one-time-code" i],[autocomplete^="cc-" i],[data-sensitive]'
    ) ||
    /password|passcode|(?:verification|one.time|login|auth|pin).code|(?:^|[^a-z])(?:otp|cvv|cvc)(?:$|[^a-z])|密码|验证码/i.test(
      [
        el.id,
        ...['name', 'aria-label', 'title', 'placeholder', 'data-placeholder', 'aria-placeholder'].map(k =>
          el.getAttribute(k)
        ),
      ].join(' ')
    );
  const writable = (el: HTMLElement) =>
    !sensitive(el) &&
    !el.closest('[readonly],[aria-readonly="true"]') &&
    (el instanceof HTMLTextAreaElement ||
      (el instanceof HTMLInputElement && ['text', 'search', 'email', 'tel', 'url'].includes(el.type)) ||
      (dynamic && rich(el)));
  const dynamicButton = (el: HTMLElement) =>
    dynamic &&
    el.matches('button, input[type="button"], input[type="submit"], [role="button"],' + chats + ',' + send) &&
    !el.matches('input:not([type="button"],[type="submit"]),textarea,select,option,summary') &&
    !el.closest('a[href], label, [contenteditable]') &&
    !el.matches('button[type="reset"], [popovertarget], [commandfor], [formaction], [formtarget]') &&
    !(
      (el instanceof HTMLButtonElement || el instanceof HTMLInputElement) &&
      el.form &&
      el.type === 'submit' &&
      (el.form.target || el.form.querySelector('input[type="file"], input[type="password"]'))
    );
  const label = (el: HTMLElement) => {
    const name =
      el.getAttribute('aria-label') ||
      el.title ||
      el.getAttribute('placeholder') ||
      el.getAttribute('aria-placeholder') ||
      el.getAttribute('data-placeholder');
    if (name) return name;
    if (el.matches(editor) || el instanceof HTMLTextAreaElement) return el.id || 'Message';
    if (el instanceof HTMLInputElement)
      return (['button', 'submit'].includes(el.type) && el.value) || el.name || el.id || el.type;
    if (el.matches(chats))
      return (
        el.querySelector<HTMLElement>('.peer-title,.fullName,.chat-title')?.innerText ||
        (!el.childElementCount && el.innerText) ||
        'Chat'
      );
    return el.innerText || (el.matches(send) ? 'Send' : el.id);
  };
  const signature = (el: HTMLElement) =>
    JSON.stringify([
      el.tagName,
      el.id,
      label(el),
      el instanceof HTMLAnchorElement ? el.href : null,
      el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement ? el.value : null,
      el.matches(editor) ? el.innerText : null,
      el.matches(chats) ? el.querySelector<HTMLElement>('.peer-title,.fullName,.chat-title')?.innerText : null,
      ...[
        'contenteditable',
        'data-peer-id',
        'data-chat-id',
        'data-user-id',
        'aria-readonly',
        'type',
        'role',
        'href',
        'target',
        'name',
        'form',
        'formaction',
        'autocomplete',
        'aria-checked',
        'aria-expanded',
        'aria-pressed',
        'aria-disabled',
      ].map(k => el.getAttribute(k)),
      el.matches(':checked'),
      el.closest('form')?.action,
      el.closest('form')?.method,
    ]);
  const visible = (el: HTMLElement) =>
    el.isConnected &&
    el.ownerDocument === document &&
    !el.matches(':disabled') &&
    !el.closest(
      '[inert],[hidden],[disabled],[aria-hidden="true"],[aria-disabled="true"],[contenteditable="false"]'
    ) &&
    el.getClientRects().length > 0 &&
    el.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true });
  // Keep the peer and drafts in the isolated world. Only a short control
  // name and chat heading may leave it on a preview.
  function chatState() {
    const heading = Array.from(
      document.querySelectorAll<HTMLElement>(
        '#MiddleColumn .ChatInfo .fullName,.chat-info .peer-title,.chat-header .title,.chat-title,#chat-title,' +
          '[data-chat-title],header .peer-title,header .fullName,.chat-header h1,.chat-header h2,header h1,header h2,[role="heading"]'
      )
    ).find(el => !el.closest(chats + ',' + editor) && visible(el));
    const name = heading?.getAttribute('data-chat-title') || heading?.innerText || document.title;
    const drafts = Array.from(document.querySelectorAll<HTMLElement>('input,textarea,' + editor)).filter(
      el => visible(el) && writable(el)
    );
    const state = JSON.stringify([
      name,
      document.title,
      heading?.closest('[data-peer-id]')?.getAttribute('data-peer-id'),
      heading?.closest('[data-chat-id]')?.getAttribute('data-chat-id'),
      drafts.map(el =>
        el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement
          ? el.value
          : [el.innerText, el.textContent]
      ),
    ]);
    return { name, heading, drafts, state };
  }
  const sameChat = () => {
    const current = chatState(),
      original = scope.chat;
    return (
      !!original &&
      original.heading === current.heading &&
      current.state === original.state &&
      current.drafts.length === original.drafts.length &&
      current.drafts.every((el, i) => el === original.drafts[i])
    );
  };
  const brief = (value: string, fallback: string, limit: number) => {
    const clean = value
      .replace(/\s+/gu, ' ')
      .replace(/[\p{Cc}\p{Cf}]/gu, '')
      .trim();
    if (
      !clean ||
      /:\/\/|www\.|(?:mailto|tel|data|javascript):|(?:token|password|api[_-]?key|密钥|密码|验证码)\s*[:=：]|(?:gh[pousr]_|github_pat_|sk-)[a-z0-9_-]{8,}/i.test(
        clean
      )
    )
      return fallback;
    return Array.from(clean).slice(0, limit).join('');
  };
  if (action.op !== 'snapshot') {
    const saved = action.ref && scope.refs?.get(action.ref);
    if (
      !saved ||
      saved.url !== expected ||
      !visible(saved.el) ||
      sensitive(saved.el) ||
      saved.signature !== signature(saved.el)
    )
      return null;
    const el = saved.el;
    const intent = action.op === 'preview' ? action.intent : action.op;
    const link = el instanceof HTMLAnchorElement && el.hasAttribute('href');
    const clickable = () => {
      if (link) {
        if (
          (el.target && el.target !== '_self') ||
          document.querySelector('base[target]') ||
          el.hasAttribute('download') ||
          el.hasAttribute('ping') ||
          el.origin !== location.origin ||
          !['https:', 'http:'].includes(el.protocol) ||
          el.username ||
          el.password
        )
          return false;
      } else if (!el.matches('details > summary, input[type=checkbox], input[type=radio]') && !dynamicButton(el))
        return false;
      if (
        live &&
        (el.closest('label,[popovertarget],[commandfor]') ||
          ((el instanceof HTMLButtonElement || el instanceof HTMLInputElement) && el.form && el.type === 'submit'))
      )
        return false;
      return true;
    };
    if (intent === 'type') {
      if (!writable(el)) return null;
    } else if (intent === 'click') {
      if (!clickable()) return null;
    } else return null;
    if (live && !sameChat()) return null;
    if (action.op === 'preview') {
      if (!live || !scope.chat) return null;
      scope.pending = { saved, intent, text: action.text };
      const fallback = intent === 'type' ? 'Text field' : link ? 'Link' : 'Button';
      return {
        title: '',
        url: '',
        rows: [],
        preview: {
          label: brief(label(el), fallback, 120),
          context: brief(scope.chat.name, 'Current page', 200),
        },
      };
    }
    if (
      live &&
      (!pending ||
        pending.saved !== saved ||
        pending.intent !== action.op ||
        (pending.text !== undefined && pending.text !== action.text))
    )
      return null;
    if (action.op === 'type') {
      if (typeof action.text !== 'string') return null;
      const input = { bubbles: true, composed: true, inputType: 'insertReplacementText', data: action.text };
      if (!el.dispatchEvent(new InputEvent('beforeinput', { ...input, cancelable: true }))) return null;
      if (
        !visible(el) ||
        !writable(el) ||
        location.href !== expected ||
        saved.signature !== signature(el) ||
        (live && !sameChat())
      )
        return null;
      // Do not select, focus, paste or parse HTML, including for rich text editors.
      const native = el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement;
      if (native) el.value = action.text;
      else el.innerText = action.text;
      el.dispatchEvent(new InputEvent('input', input));
      if (native && el.isConnected) el.dispatchEvent(new Event('change', { bubbles: true }));
    } else if (!dynamic) {
      if (link) view.follow = el.href;
      else el.click();
    } else {
      // Use only DOM events on the approved element. No hit testing, scrolling,
      // focus, user gesture, pointer movement or native mouse input.
      const rect = el.getBoundingClientRect();
      const init: PointerEventInit = {
        view: window,
        bubbles: true,
        cancelable: true,
        composed: true,
        clientX: rect.left + rect.width / 2,
        clientY: rect.top + rect.height / 2,
        button: 0,
        pointerType: 'mouse',
        pointerId: 1,
        isPrimary: true,
      };
      // A press can itself select an item, submit a draft, replace the control,
      // or synthesize a click. Never follow it onto a changed target, even if
      // the same node was removed and inserted again synchronously.
      const path = new Set<Node>();
      const observer = new MutationObserver(() => {});
      for (let node: Node | null = el; node; node = node.parentNode) {
        path.add(node);
        if (node.parentNode) observer.observe(node.parentNode, { childList: true });
      }
      const nestedClick = (event: MouseEvent) => {
        view.pressStopped = true;
        if (event.composedPath().some(node => node instanceof HTMLAnchorElement)) event.preventDefault();
      };
      window.addEventListener('click', nestedClick, true);
      try {
        for (const name of ['pointerdown', 'mousedown', 'pointerup', 'mouseup']) {
          const down = name.endsWith('down');
          const options = { ...init, buttons: down ? 1 : 0 };
          const event = name.startsWith('pointer')
            ? new PointerEvent(name, { ...options, pressure: down ? 0.5 : 0 })
            : new MouseEvent(name, { ...options, detail: 1 });
          if (
            !el.dispatchEvent(event) ||
            view.pressStopped ||
            observer.takeRecords().some(record => Array.from(record.removedNodes).some(node => path.has(node))) ||
            location.href !== expected ||
            (!allowViewing && document.hasFocus()) ||
            !visible(el) ||
            sensitive(el) ||
            !clickable() ||
            saved.signature !== signature(el) ||
            (live && !sameChat())
          ) {
            view.pressStopped = true;
            break;
          }
        }
      } finally {
        window.removeEventListener('click', nestedClick, true);
        observer.disconnect();
      }
      if (!view.pressStopped) {
        const click = new PointerEvent('click', { ...init, detail: 1 });
        if (link && live) click.preventDefault(); // No native navigation in direct mode.
        if (!link || live || (el.hash && el.pathname === location.pathname && el.search === location.search)) {
          el.dispatchEvent(click);
        } else {
          // Let a client-side router consume the click. Otherwise authorize only
          // the originally inspected URL via CDP, never a rewritten destination.
          const href = el.href;
          const intercept = (event: MouseEvent) => {
            if (event === click && !event.defaultPrevented) {
              event.preventDefault();
              if (el.href === href && location.href === expected && clickable()) view.follow = href;
            }
          };
          window.addEventListener('click', intercept);
          try {
            el.dispatchEvent(click);
          } finally {
            window.removeEventListener('click', intercept);
          }
        }
      }
    }
    scope.refs?.clear();
    return !allowViewing && document.hasFocus() ? null : view;
  }
  delete scope.refs;
  delete scope.chat;
  const content = document.body?.innerText || '';
  if (
    (live ? document.readyState === 'loading' : document.readyState !== 'complete') ||
    (action.waitForText && !content.includes(action.waitForText))
  )
    return { ...view, waiting: true };
  scope.chat = live ? chatState() : undefined;
  const refs = (scope.refs = new Map<string, Saved>());
  const text = (s: string, limit = 250) => JSON.stringify(s.replace(/\s+/g, ' ').trim().slice(0, limit));
  const start =
    action.textOffset ?? (action.waitForText ? Math.max(0, content.indexOf(action.waitForText) - 600) : 0);
  view.rows.push('- text ' + text(content.slice(start, start + 6000), 6000));
  if (start + 6000 < content.length) view.rows.push('- next textOffset=' + (start + 6000));
  let skip = action.refOffset ?? 0;
  const controls = 'a[href],summary,input,textarea,button,[role="button"],' + editor + ',' + chats + ',' + send;
  for (const el of document.querySelectorAll<HTMLElement>(controls)) {
    if (!(el instanceof HTMLElement) || !visible(el)) continue;
    if (el.parentElement?.isContentEditable || sensitive(el)) continue;
    const button = dynamicButton(el);
    if (!button && !el.matches('a[href],summary,input[type="checkbox"],input[type="radio"]') && !writable(el))
      continue;
    if (
      el instanceof HTMLInputElement &&
      !button &&
      !['text', 'search', 'email', 'tel', 'url', 'checkbox', 'radio'].includes(el.type)
    )
      continue;
    if (skip > 0) {
      --skip;
      continue;
    }
    if (refs.size >= 120) {
      view.rows.push('- next refOffset=' + ((action.refOffset ?? 0) + refs.size));
      break;
    }
    const role =
      el instanceof HTMLAnchorElement
        ? 'link'
        : el.tagName === 'SUMMARY' || button
          ? 'button'
          : el instanceof HTMLInputElement && ['checkbox', 'radio'].includes(el.type)
            ? el.type
            : 'textbox';
    const ref = prefix + refs.size;
    refs.set(ref, { el, url: expected, signature: signature(el) });
    view.rows.push(
      '- ' + role + ' ' + text(label(el)) + ' [ref=' + ref + ']' + (el.matches(':checked') ? ' [checked]' : '')
    );
  }
  return view;
}

// Code in this world runs before site scripts. CDP, the response sandbox and
// the dedicated headless process enforce containment independently of it.
export function guardPage() {
  const freeze = (obj: object, name: string, value: unknown) => {
    if (!(name in obj)) return;
    try {
      Object.defineProperty(obj, name, { value, configurable: false, writable: false });
    } catch {
      /* The browser policy remains authoritative for native APIs. */
    }
  };
  const noop = () => undefined;
  for (const name of [
    'focus',
    'blur',
    'close',
    'print',
    'alert',
    'moveTo',
    'moveBy',
    'resizeTo',
    'resizeBy',
    'showModalDialog',
  ])
    freeze(window, name, noop);
  freeze(window, 'open', () => null);
  freeze(window, 'confirm', () => false);
  freeze(window, 'prompt', () => null);
  freeze(window, 'find', () => false);
  for (const name of [
    'Notification',
    'PaymentRequest',
    'RTCPeerConnection',
    'webkitRTCPeerConnection',
    'WebSocket',
    'WebTransport',
    'BroadcastChannel',
    'SharedWorker',
    'speechSynthesis',
    'showOpenFilePicker',
    'showSaveFilePicker',
    'showDirectoryPicker',
    'openDocumentPictureInPicture',
  ])
    freeze(window, name, undefined);
  // Some bundles construct a worker during initialization. Fail like a
  // blocked script load, asynchronously, without starting a native worker
  // or fetching its URL. The CSP alone is not enough for blob workers.
  freeze(
    window,
    'Worker',
    class BlockedWorker extends EventTarget {
      onerror: ((event: ErrorEvent) => void) | null = null;
      private closed = false;
      constructor() {
        super();
        setTimeout(() => {
          if (this.closed) return;
          const error = new ErrorEvent('error', { message: 'Worker blocked in shared background mode' });
          this.dispatchEvent(error);
          this.onerror?.(error);
        }, 0);
      }
      postMessage() {
        /* No recipient. */
      }
      terminate() {
        this.closed = true;
      }
    }
  );
  freeze(Navigator.prototype, 'sendBeacon', () => false);
  for (const name of ['clipboard', 'serviceWorker', 'serial', 'usb', 'hid', 'bluetooth', 'presentation', 'share'])
    freeze(Navigator.prototype, name, undefined);
  for (const proto of [HTMLElement.prototype, SVGElement.prototype]) {
    freeze(proto, 'focus', noop);
    freeze(proto, 'blur', noop);
  }
  for (const proto of [HTMLInputElement.prototype, HTMLSelectElement.prototype]) freeze(proto, 'showPicker', noop);
  for (const name of ['setPointerCapture', 'releasePointerCapture']) freeze(Element.prototype, name, noop);
  for (const name of ['requestFullscreen', 'webkitRequestFullscreen', 'requestPointerLock'])
    freeze(Element.prototype, name, undefined);
  freeze(Document.prototype, 'execCommand', () => false);
  // No browser prompts or external protocol handling from page-initiated
  // navigations. The trusted CDP caller is the only document navigator.
  window.addEventListener('submit', event => event.preventDefault(), true);
  window.addEventListener('beforeunload', event => event.stopImmediatePropagation(), true);
}
