// @vitest-environment jsdom

import { act, createElement } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { renderToStaticMarkup } from 'react-dom/server';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import type { DesktopUpdate } from '../src/shared/desktop';
import type { ProtocolEvent } from '../src/shared/protocol';
import { conversationReducer, initialConversation, type Conversation } from '../src/renderer/conversation';
import { ChatScreen } from '../src/renderer/screens/chat';
import { McpScreen } from '../src/renderer/screens/mcp';
import { RecordsScreen } from '../src/renderer/screens/records';
import { TasksScreen } from '../src/renderer/screens/work';
import { useDesktop } from '../src/renderer/use-desktop';

const bridge = vi.hoisted(() => ({ request: vi.fn(), subscribe: vi.fn(), snapshot: vi.fn() }));
vi.mock('../src/renderer/api', () => ({ api: bridge }));

const prompt = {
  prompt_id: 'p-1', html: '<b>Shell 命令请求</b>',
  buttons: [[{ label: '允许', data: 'allow' }]], hint: '输入文字答复',
  source: { task: 4 },
};
const open = conversationReducer(initialConversation, { type: 'prompts', prompts: [prompt], at: 1700000000000 });

function render(chat: Conversation) {
  const html = renderToStaticMarkup(createElement(ChatScreen, {
    chat, timezone: '+00:00', history: { items: [], more: false }, historyError: '', restoreError: '',
    loadOlder: vi.fn(), loadHistory: vi.fn(), send: vi.fn(), stop: vi.fn(),
    answer: vi.fn(), answering: [], target: null, clearTarget: vi.fn(),
  }));
  return new DOMParser().parseFromString(html, 'text/html');
}

it('renders a restored prompt with one answer form in the tray and a marker in the conversation', () => {
  const document = render(open);
  expect(document.querySelector('.inline-prompt')?.textContent).toBe('等待确认 · 见下方');
  expect(document.querySelectorAll('.prompt-card')).toHaveLength(1);
  expect(document.querySelectorAll('.prompt-answer')).toHaveLength(1);
  const tray = document.querySelector('.prompt-tray');
  expect(tray?.querySelector('.prompt-html')?.textContent).toBe('Shell 命令请求');
  expect(tray?.querySelector('.prompt-options button')?.textContent).toBe('允许');
  expect(tray?.querySelector('.prompt-answer input')?.getAttribute('aria-label')).toBe('文字答复');
  expect(tray?.querySelector('.prompt-card > .badge')?.textContent).toBe('任务 #4');
  expect(tray?.querySelector('.prompt-options button')?.className).toContain('primary');
});

it.each([
  { html: '<b>已允许</b>', status: '已处理', body: '已允许' },
  { html: null, status: '请求已结束', body: 'Shell 命令请求' },
])('shows the closed prompt inline with status $status', ({ html, status, body }) => {
  const chat = conversationReducer(open, {
    type: 'event', event: { event: 'prompt_closed', prompt_id: prompt.prompt_id, html }, sequence: 1, at: 1700000000001,
  });
  const document = render(chat);
  expect(document.querySelector('.prompt-tray')).toBeNull();
  expect(document.querySelector('.inline-prompt summary')?.textContent).toBe(status);
  expect(document.querySelector('.inline-prompt .prompt-html')?.textContent).toBe(body);
  expect(document.querySelector('.prompt-answer')).toBeNull();
});

const at = 1_700_000_000_000;
const history = [
  { id: 6, at, text: '先前的日常记录', role: 'owner' },
  { id: 9, at, text: '先前的备份检查', role: 'cortana' },
];
const task = {
  id: 4, origin: 'desktop',
  prompt: '整理文件', start: 'now', created: at, next: at,
  every_minutes: null, running: true, cancellable: false, pending_delivery: false,
};

let root: Root;
let container: HTMLDivElement;
let receive: (update: DesktopUpdate) => void;
let sequence: number;

function DesktopChat() {
  const desktop = useDesktop();
  return createElement(ChatScreen, { ...desktop, stop: () => void desktop.stop(), timezone: '+00:00' });
}

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  vi.resetAllMocks();
  sequence = 0;
  bridge.subscribe.mockImplementation((callback) => { receive = callback; return () => {}; });
  bridge.snapshot.mockResolvedValue({
    preferences: null, loginItemAvailable: false, navigation: null, backend: { phase: 'ready', generation: 1 },
  });
  bridge.request.mockImplementation(async (method: string) => {
    switch (method) {
      case 'state': return initialConversation.activity;
      case 'history': return { items: history, more: false };
      case 'prompts': return { prompts: [] };
      case 'tasks': return { tasks: [task] };
      case 'mcp_status': return { enabled: false };
      default: return {};
    }
  });
  container = document.body.appendChild(document.createElement('div'));
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
});

const emit = (...events: ProtocolEvent[]) => act(async () => {
  for (const event of events) receive({ type: 'event', event, generation: 1, sequence: ++sequence });
});

async function draft(text: string) {
  const input = container.querySelector('textarea')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!.call(input, text);
    input.dispatchEvent(new Event('input', { bubbles: true }));
  });
  return input;
}

async function submit(text: string) {
  const input = await draft(text);
  await act(async () => { input.form!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true })); });
}

const key = (input: HTMLElement, key: string, extra: KeyboardEventInit = {}) =>
  act(async () => { input.dispatchEvent(new KeyboardEvent('keydown', { key, bubbles: true, cancelable: true, ...extra })); });

it('loads the unified history and displays concurrent streams in their original positions', async () => {
  await act(async () => root.render(createElement(DesktopChat)));
  const timeline = container.querySelector('.chat-scroll')!;
  expect(bridge.request).toHaveBeenCalledWith('history', { before: undefined, limit: 50 });
  expect(timeline.textContent).toContain('先前的日常记录');
  expect(timeline.textContent).toContain('先前的备份检查');
  await emit(
    { event: 'turn_started', turn: 'first' },
    { event: 'text', turn: 'first', delta: '第一条回复' },
    { event: 'turn_started', turn: 'second' },
    { event: 'text', turn: 'second', delta: '第二条回复' },
    { event: 'turn_finished', turn: 'first', text: '第一条最终回复', error: null, cancelled: false },
  );
  expect([...timeline.querySelectorAll('.assistant .markdown')].map((node) => node.textContent?.trim()))
    .toEqual(['先前的备份检查', '第一条最终回复', '第二条回复']);
  expect(timeline.querySelectorAll('.stream-cursor')).toHaveLength(1);
  await submit('/stop');
  expect(bridge.request).toHaveBeenLastCalledWith('stop');
  expect(timeline.textContent).not.toMatch(/话题|〔/);
  expect(timeline.querySelectorAll('.day-divider')).toHaveLength(2);
});

it('submits ordinary messages unchanged and keeps the command menu keyboard and IME safe', async () => {
  await act(async () => root.render(createElement(DesktopChat)));
  const input = await draft('/');
  const menu = () => container.querySelector('.command-menu');
  expect([...menu()!.querySelectorAll('code')].map((node) => node.textContent))
    .toEqual(['/dream', '/mcp', '/mcp prompts', '/skill', '/stop']);
  await key(input, 'ArrowUp');
  await key(input, 'Enter');
  expect(input.value).toBe('/stop');
  expect(menu()).toBeNull();
  await key(input, 'Enter', { isComposing: true });
  expect(bridge.request).not.toHaveBeenCalledWith('stop');
  await key(input, 'Enter');
  expect(bridge.request).toHaveBeenLastCalledWith('stop');
  await draft('/mcp ');
  await key(input, 'Tab');
  expect(input.value).toBe('/mcp prompts');
  await draft('/');
  await key(input, 'Escape');
  expect(menu()).toBeNull();
  for (const text of ['/new 保留完整输入', '/topics', '/move', '  多行\n消息  ']) {
    await submit(text);
    expect(bridge.request).toHaveBeenLastCalledWith('send', { message_id: expect.any(String), text });
  }
});

it('shows task origin, repeat interval, and running status', async () => {
  bridge.request.mockResolvedValue({ tasks: [{ ...task, every_minutes: 120 }] });
  await act(async () => root.render(createElement(TasksScreen, { timezone: '+00:00', notify: vi.fn(), actions: null })));
  const card = container.querySelector('.task-card')!;
  expect(card.querySelector('.card-subtitle')?.textContent).toContain('桌面 · 后台 · 每 2 小时');
  expect(card.querySelector('.badge')?.textContent).toBe('运行中');
});

it('shows the loaded tools returned by a parameterless MCP status request', async () => {
  bridge.request.mockResolvedValue({
    enabled: true, enabled_servers: 0, configured: 0, servers: [],
    mounted: ['notes__backup_status', 'notes__search'], approvals: [], sites: [],
  });
  await act(async () => root.render(createElement(McpScreen, { command: vi.fn(), notify: vi.fn(), actions: null })));
  expect(bridge.request).toHaveBeenLastCalledWith('mcp_status');
  expect(container.textContent).toContain('当前对话已加载的工具');
  expect([...container.querySelectorAll('.chip')].map((node) => node.textContent)).toEqual(['notes__backup_status', 'notes__search']);
});

it('keeps bottom stickiness when shrinking or opening a prompt tray and still shows jump-to-latest on upward scroll', async () => {
  await act(async () => root.render(createElement(DesktopChat)));
  const timeline = container.querySelector('.chat-scroll') as HTMLElement;
  let width = 600;
  let height = 400;
  let scrollHeight = 1000;
  let scrollTop = 600;
  Object.defineProperties(timeline, {
    clientWidth: { get: () => width, configurable: true },
    clientHeight: { get: () => height, configurable: true },
    scrollHeight: { get: () => scrollHeight, configurable: true },
    scrollTop: {
      get: () => scrollTop,
      set: (value: number) => { scrollTop = Math.max(0, Math.min(value, Math.max(0, scrollHeight - height))); },
      configurable: true,
    },
  });

  // Sync baseline pinned metrics after a fresh event.
  await emit({ event: 'turn_started', turn: 't-1' }, { event: 'text', turn: 't-1', delta: '收到' });
  expect(scrollTop).toBe(600);
  expect(container.querySelector('.jump-latest')).toBeNull();

  // Shrink the scroll viewport and fire onScroll before any ResizeObserver callback runs.
  height = 180;
  await act(async () => { timeline.dispatchEvent(new Event('scroll')); });
  expect(container.querySelector('.jump-latest')).toBeNull();
  expect(scrollTop).toBe(820);

  // Opening a tall prompt tray that shrinks the viewport further keeps bottom stickiness.
  height = 120;
  await emit({ event: 'prompt', ...prompt });
  await act(async () => { timeline.dispatchEvent(new Event('scroll')); });
  expect(container.querySelector('.prompt-tray')).not.toBeNull();
  expect(container.querySelector('.jump-latest')).toBeNull();
  expect(scrollTop).toBe(880);

  // Genuine upward scroll by the user shows the jump-to-latest button.
  scrollTop = 200;
  await act(async () => { timeline.dispatchEvent(new Event('scroll')); });
  expect(container.querySelector('.jump-latest')?.textContent).toContain('回到底部');

  // Subsequent viewport shrink while unpinned must not yank the user back to bottom.
  height = 100;
  await act(async () => { timeline.dispatchEvent(new Event('scroll')); });
  expect(scrollTop).toBe(200);
  expect(container.querySelector('.jump-latest')).not.toBeNull();

  // Scrolling back down to bottom hides the button again.
  scrollTop = 900;
  await act(async () => { timeline.dispatchEvent(new Event('scroll')); });
  expect(container.querySelector('.jump-latest')).toBeNull();
});

it('waits for the target transcript page before scrolling a search hit into view', async () => {
  let resolveJump!: (value: unknown) => void;
  const scrolled: Element[] = [];
  const originalScrollIntoView = HTMLElement.prototype.scrollIntoView;
  HTMLElement.prototype.scrollIntoView = function (this: HTMLElement) { scrolled.push(this); };
  try {
    bridge.request.mockImplementation(async (method: string, params?: Record<string, unknown>) => {
      if (method === 'tapes') return { tapes: [{ name: 'desktop', entries: 4, first_at: at, last_at: at }] };
      if (method === 'transcript_read' && params?.from === 4) {
        return new Promise((resolve) => { resolveJump = resolve; });
      }
      if (method === 'transcript_read') {
        return {
          entries: [
            { id: 1, at, kind: 'message', role: 'user', name: null, text: '记录 1', is_error: false },
            { id: 4, at, kind: 'message', role: 'user', name: null, text: '命中 备份 目标', is_error: false },
          ],
          more_before: false, more_after: false,
        };
      }
      if (method === 'transcript_search') {
        return { hits: [{ tape: 'desktop', id: 4, at, role: 'user', name: null, text: '命中 备份 目标' }] };
      }
      return {};
    });

    await act(async () => root.render(createElement(RecordsScreen, { timezone: '+00:00', actions: null })));
    const searchInput = container.querySelector<HTMLInputElement>('input[aria-label="搜索记录"]')!;
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(searchInput, '备份');
      searchInput.dispatchEvent(new Event('input', { bubbles: true }));
    });
    await act(async () => {
      searchInput.form!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));
    });
    const hitButton = container.querySelector<HTMLButtonElement>('.hit')!;
    await act(async () => { hitButton.click(); });

    // During the pending transition frame, stale entries must not be scrolled or highlighted.
    expect(scrolled).toEqual([]);
    expect(container.querySelector('.highlight-entry')).toBeNull();

    await act(async () => {
      resolveJump({
        entries: [
          { id: 4, at, kind: 'message', role: 'user', name: null, text: '命中 备份 目标', is_error: false },
        ],
        more_before: true, more_after: false,
      });
    });
    expect(scrolled).toHaveLength(1);
    expect(scrolled[0].getAttribute('data-entry')).toBe('4');
    expect(container.querySelector('.highlight-entry')?.getAttribute('data-entry')).toBe('4');
  } finally {
    HTMLElement.prototype.scrollIntoView = originalScrollIntoView;
  }
});
