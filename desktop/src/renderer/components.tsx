import { useEffect, useId, useMemo, useRef, useState, type KeyboardEvent, type MouseEvent, type ReactNode } from 'react';
import { createPortal } from 'react-dom';
import { externalUrl } from '../shared/desktop.js';
import { api } from './api';
import { errorText } from './format';
import { renderMarkdown, sanitizePrompt } from './sanitize';

const iconPaths = {
  chat: <path d="M20 11.5a7.6 7.6 0 0 1-8 7.4 9 9 0 0 1-2.7-.4L5 20l1.1-3.7A7 7 0 0 1 4 11.5a7.6 7.6 0 0 1 8-7.4 7.6 7.6 0 0 1 8 7.4Z"/>,
  tasks: <><circle cx="12" cy="12" r="8"/><path d="M12 7.5v5h3.5"/></>,
  code: <><path d="M7.5 7 3 12l4.5 5M16.5 7l4.5 5-4.5 5M14 5.5l-4 13"/></>,
  memory: <><path d="M12 6.5c-2.7-1.8-5.7-2-8.3-.8v12c2.7-1.2 5.6-1 8.3.8 2.7-1.8 5.6-2 8.3-.8v-12c-2.6-1.2-5.6-1-8.3.8Zm0 0v12"/></>,
  records: <><rect x="5" y="4.5" width="14" height="15" rx="2"/><path d="M9 9h6m-6 3.5h6M9 16h4"/></>,
  mcp: <><path d="m9 8 3-3a3.5 3.5 0 0 1 5 5l-3 3m1 3-3 3a3.5 3.5 0 0 1-5-5l3-3m-1.5 4.5 7-7"/></>,
  channels: <><path d="M5.6 18.4a9 9 0 0 1 0-12.8m12.8 0a9 9 0 0 1 0 12.8M8.5 15.5a5 5 0 0 1 0-7m7 0a5 5 0 0 1 0 7"/><circle cx="12" cy="12" r="1.5"/></>,
  desktop: <><rect x="3.5" y="5" width="17" height="12" rx="2"/><path d="M9 20h6m-3-3v3"/></>,
  settings: <><path d="M4 7h16M4 17h16"/><circle cx="9" cy="7" r="2.2"/><circle cx="15" cy="17" r="2.2"/></>,
  menu: <path d="M4.5 6.5h15m-15 5.5h15m-15 5.5h15" />,
  back: <path d="M18 12H6m5-5-5 5 5 5" />,
  panelRight: <><rect x="3.5" y="5" width="17" height="14" rx="2"/><path d="M14.5 5v14"/></>,
  send: <path d="M12 19V5m-5 5 5-5 5 5"/>,
  stop: <rect x="7" y="7" width="10" height="10" rx="2"/>,
  slash: <path d="m8 19 8-14"/>,
  paperclip: <path d="m9 13 5.8-5.8a2 2 0 0 1 2.8 2.8l-7.1 7.1a3.5 3.5 0 1 1-5-5l7.8-7.8a4.5 4.5 0 0 1 6.4 6.4l-7.8 7.8"/>,
  close: <path d="m7 7 10 10M17 7 7 17"/>,
  copy: <><rect x="8.5" y="8.5" width="11" height="11" rx="2"/><path d="M15.5 5.5c0-.8-.5-1.5-1.5-1.5H6a2 2 0 0 0-2 2v8c0 1 .7 1.5 1.5 1.5"/></>,
  folder: <path d="M3.5 8v9.5a2 2 0 0 0 2 2h13a2 2 0 0 0 2-2V9a2 2 0 0 0-2-2H12l-2-2H5.5a2 2 0 0 0-2 2Z"/>,
  file: <path d="M7 3.5h6l4 4v11A2 2 0 0 1 15 20.5H7a2 2 0 0 1-2-2v-13a2 2 0 0 1 2-2Zm6 0v4h4M8.5 12h5m-5 3.5h5"/>,
  search: <><circle cx="10.5" cy="10.5" r="5.5"/><path d="m15 15 4.5 4.5"/></>,
  refresh: <><path d="M19.5 12a7.5 7.5 0 1 1-2-5.1L19.5 9m0-4v4h-4"/></>,
  arrow: <path d="M6 12h12m-5-5 5 5-5 5"/>,
  shield: <path d="M12 3.8 19 7v5c0 4.1-2.8 6.7-7 8.4-4.2-1.7-7-4.3-7-8.4V7l7-3.2Zm-2.7 8.4 1.7 1.7 3.7-3.8"/>,
  check: <path d="m6 12 4 4 8-8"/>,
  down: <path d="m6 9 6 6 6-6"/>,
} as const;

export type IconName = keyof typeof iconPaths;

export function Icon({ name }: { name: IconName }) {
  return <svg className="icon" viewBox="0 0 24 24" fill="none" stroke="currentColor"
    strokeWidth="1.65" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">{iconPaths[name]}</svg>;
}

export function PresenceMark({ state = 'idle', small = false }: { state?: string; small?: boolean }) {
  return <span className={`presence-mark${small ? ' small' : ''}`} data-state={state} aria-hidden="true">
    <svg viewBox="0 0 32 32" fill="none" aria-hidden="true">
      <path d="M23.7 8.3a10.9 10.9 0 1 0 0 15.4" stroke="currentColor" strokeWidth="1.9" strokeLinecap="round" />
      <path d="M20.4 11.3a6.4 6.4 0 1 0 0 9.4" stroke="currentColor" strokeOpacity=".44" strokeWidth="1.25" strokeLinecap="round" />
      <circle cx="25" cy="16" r="1.9" fill="currentColor" />
    </svg>
  </span>;
}

export function HeaderActions({ target, children }: { target: HTMLElement | null; children: ReactNode }) {
  return target && createPortal(children, target);
}

export function Badge({ children, tone = '' }: { children: ReactNode; tone?: 'accent' | 'warning' | 'danger' | '' }) {
  return <span className={`badge ${tone}`}>{children}</span>;
}

export function Empty({ children }: { children: ReactNode }) {
  return <p className="empty-state">{children}</p>;
}

export function ErrorLine({ children }: { children: ReactNode }) {
  return children ? <p className="error-line" role="alert">{children}</p> : null;
}

export function duringComposition(event: KeyboardEvent, composing: boolean) {
  return composing || event.nativeEvent.isComposing || event.keyCode === 229;
}

export function Fields({ rows }: { rows: readonly (readonly [string, ReactNode])[] }) {
  return <dl className="fields">{rows.map(([label, value]) =>
    <div key={label}><dt>{label}</dt><dd>{value}</dd></div>)}</dl>;
}

export type Notify = (message: string, error?: boolean) => void;

export function CopyButton({ text, label = '复制', iconOnly = false }: { text: string; label?: string; iconOnly?: boolean }) {
  const [copied, setCopied] = useState(false);
  const [failed, setFailed] = useState(false);
  const timer = useRef<number>(0);
  useEffect(() => () => window.clearTimeout(timer.current), []);
  const copy = async () => {
    window.clearTimeout(timer.current);
    try {
      await api.copy(text);
      setFailed(false);
      setCopied(true);
    } catch {
      setFailed(true);
    }
    timer.current = window.setTimeout(() => { setCopied(false); setFailed(false); }, 1700);
  };
  const status = failed ? '复制失败' : copied ? '已复制' : label;
  return <button className={`button quiet ${iconOnly ? 'icon-button' : ''}`} title={status} aria-label={status}
    onClick={() => void copy()}><Icon name={copied ? 'check' : 'copy'} />{!iconOnly && status}</button>;
}

function openLink(event: MouseEvent<HTMLDivElement>, onRelative?: (url: string) => void) {
  const link = (event.target as Element).closest('a[href]');
  if (!link) return false;
  event.preventDefault();
  const href = link.getAttribute('href')!;
  const external = externalUrl(href);
  if (external) void api.openExternal(external).catch(() => {});
  else onRelative?.(href);
  return true;
}

export function PromptHtml({ html }: { html: string }) {
  const safe = useMemo(() => sanitizePrompt(html), [html]);
  return <div className="prompt-html prose" onClick={openLinkClick} onAuxClick={openLinkClick}
    dangerouslySetInnerHTML={{ __html: safe }} />;
}

function openLinkClick(event: MouseEvent<HTMLDivElement>) {
  openLink(event);
}

export function Markdown({ text, onRelative, fragment, highlight }: {
  text: string; onRelative?: (href: string) => void; fragment?: string; highlight?: string;
}) {
  const relative = !!onRelative;
  const safe = useMemo(() => renderMarkdown(text, relative, highlight), [text, relative, highlight]);
  const node = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!fragment) return;
    const heading = [...(node.current?.querySelectorAll<HTMLElement>('[data-heading]') ?? [])]
      .find((heading) => heading.dataset.heading === fragment);
    if (!heading) return;
    heading.classList.add('heading-target');
    heading.scrollIntoView({ block: 'start' });
    return () => heading.classList.remove('heading-target');
  }, [fragment, safe]);
  const copyTimers = useRef<number[]>([]);
  useEffect(() => () => {
    for (const timer of copyTimers.current) window.clearTimeout(timer);
    copyTimers.current = [];
  }, []);
  const click = (event: MouseEvent<HTMLDivElement>) => {
    if (!openLink(event, onRelative)) {
      const button = (event.target as Element).closest<HTMLButtonElement>('[data-copy-code]');
      if (!button || event.button !== 0) return;
      const value = button.parentElement?.querySelector('code')?.textContent ?? '';
      const reset = (label: string) => {
        button.textContent = label;
        const timer = window.setTimeout(() => {
          button.textContent = '复制代码';
          copyTimers.current = copyTimers.current.filter((id) => id !== timer);
        }, 1700);
        copyTimers.current.push(timer);
      };
      void api.copy(value).then(() => reset('已复制')).catch(() => reset('复制失败'));
    }
  };
  return <div className="prose markdown" ref={node} onClick={click} onAuxClick={click}
    dangerouslySetInnerHTML={{ __html: safe }} />;
}

export function Confirm({ title, children, action, cancelLabel = '返回', onCancel, onConfirm }: {
  title: string; children: ReactNode; action: string; cancelLabel?: string; onCancel: () => void; onConfirm: () => void;
}) {
  const ref = useRef<HTMLDialogElement>(null);
  const heading = useId();
  useEffect(() => { ref.current?.showModal(); }, []);
  return <dialog className="confirm" ref={ref} aria-labelledby={heading} onCancel={(event) => {
    event.preventDefault();
    onCancel();
  }}>
    <h2 id={heading}>{title}</h2>
    <p>{children}</p>
    <div className="actions end">
      <button className="button" autoFocus onClick={onCancel}>{cancelLabel}</button>
      <button className="button danger" onClick={onConfirm}>{action}</button>
    </div>
  </dialog>;
}

export function useClock(active: boolean) {
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    if (!active) return;
    setNow(Date.now());
    const timer = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(timer);
  }, [active]);
  return now;
}

export function useResource<T>(load: () => Promise<T>, interval?: number, auto = true) {
  const [data, setData] = useState<T | null>(null);
  const [error, setError] = useState('');
  const [loading, setLoading] = useState(auto);
  const sequence = useRef(0);

  const refresh = useMemo(() => async () => {
    const request = ++sequence.current;
    setLoading(true);
    try {
      const value = await load();
      if (sequence.current === request) {
        setData(value);
        setError('');
      }
    } catch (error) {
      if (sequence.current === request) setError(errorText(error));
    } finally {
      if (sequence.current === request) setLoading(false);
    }
  }, [load]);

  useEffect(() => {
    setData(null);
    setError('');
    setLoading(auto);
    if (auto) void refresh();
    const id = auto && interval ? window.setInterval(() => void refresh(), interval) : 0;
    return () => { sequence.current++; window.clearInterval(id); };
  }, [refresh, interval, auto]);

  return { data, error, loading, refresh };
}
