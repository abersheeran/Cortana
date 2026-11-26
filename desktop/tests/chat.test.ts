// @vitest-environment jsdom

import { act, createElement } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { renderToStaticMarkup } from 'react-dom/server';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import type { DesktopUpdate } from '../src/shared/desktop';
import type { ProtocolEvent, TopicStatus } from '../src/shared/protocol';
import { conversationReducer, initialConversation, type Conversation } from '../src/renderer/conversation';
import { ChatScreen } from '../src/renderer/screens/chat';
import { McpScreen } from '../src/renderer/screens/mcp';
import { TasksScreen } from '../src/renderer/screens/work';
import { useDesktop } from '../src/renderer/use-desktop';

const bridge = vi.hoisted(() => ({ request: vi.fn(), subscribe: vi.fn(), snapshot: vi.fn() }));
vi.mock('../src/renderer/api', () => ({ api: bridge }));

const prompt = {
  prompt_id: 'p-1', html: '<b>Shell 命令请求</b>',
  buttons: [[{ label: '允许', data: 'allow' }]], hint: '输入文字答复',
  topic: 2, topic_title: '备份检查', source: { task: 4 },
};
const open = conversationReducer(initialConversation, { type: 'prompts', prompts: [prompt], at: 1700000000000 });

function render(chat: Conversation) {
  const html = renderToStaticMarkup(createElement(ChatScreen, {
    chat, timezone: '+00:00', history: { items: [], more: false }, historyError: '', restoreError: '',
    topics: [], topicError: '', activeTopic: null, selectTopic: vi.fn(), composerTarget: 'auto', setComposerTarget: vi.fn(),
    loadOlder: vi.fn(), loadHistory: vi.fn(), send: vi.fn(), stop: vi.fn(), retopic: vi.fn(), refreshTopics: vi.fn(),
    answer: vi.fn(), answering: [], target: null, clearTarget: vi.fn(),
  }));
  return new DOMParser().parseFromString(html, 'text/html');
}

it('renders a restored prompt with one answer form in the tray and a marker in the conversation', () => {
  const document = render(open);
  expect(document.querySelector('.inline-prompt .prompt-caption span')?.textContent).toBe('等待确认 · 见下方');
  expect(document.querySelectorAll('.prompt-card')).toHaveLength(1);
  expect(document.querySelectorAll('.prompt-answer')).toHaveLength(1);
  const tray = document.querySelector('.prompt-tray');
  expect(tray?.querySelector('.prompt-html')?.textContent).toBe('Shell 命令请求');
  expect(tray?.querySelector('.prompt-options button')?.textContent).toBe('允许');
  expect(tray?.querySelector('.prompt-answer input')?.getAttribute('aria-label')).toBe(prompt.hint);
  expect(tray?.querySelector('.topic-tag')?.textContent).toBe(prompt.topic_title);
  expect(tray?.querySelector('.topic-tag')?.className).toContain('topic-color-2');
  expect(tray?.querySelector('.prompt-tags')?.textContent).toContain('任务 #4');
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
  expect(document.querySelector('.inline-prompt .prompt-caption span')?.textContent).toBe(status);
  expect(document.querySelector('.inline-prompt .prompt-html')?.textContent).toBe(body);
  expect(document.querySelector('.prompt-answer')).toBeNull();
});

const at = 1_700_000_000_000;
const topics: TopicStatus[] = [
  { id: 1, title: '日常记录', state: 'idle', last_at: at, queued: 0, turn: null },
  { id: 2, title: '备份检查', state: 'idle', last_at: at - 1, queued: 0, turn: null },
];
const history = [
  { id: 6, at, text: '先前的日常记录', topic: 1, role: 'owner' },
  { id: 9, at, text: '先前的备份检查', topic: 2, role: 'cortana' },
];
const task = {
  id: 4, origin: 'desktop', thread: 'desktop~t2', topic: 2, topic_title: '备份检查',
  prompt: '整理文件', start: 'now', created: at, next: at,
  every_minutes: null, running: true, cancellable: false, pending_delivery: false,
};

let root: Root;
let container: HTMLDivElement;
let receive: (update: DesktopUpdate) => void;
let sequence: number;

function DesktopChat() {
  return createElement(ChatScreen, { ...useDesktop(), timezone: '+00:00' });
}

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  vi.resetAllMocks();
  sequence = 0;
  bridge.subscribe.mockImplementation((callback) => { receive = callback; return () => {}; });
  bridge.snapshot.mockResolvedValue({
    preferences: null, loginItemAvailable: false, navigation: null, backend: { phase: 'ready', generation: 1 },
  });
  bridge.request.mockImplementation(async (method: string, params?: { topic?: number }) => {
    switch (method) {
      case 'topics': return { topics };
      case 'state': return initialConversation.activity;
      case 'history': return { items: history.filter((item) => params?.topic == null || params.topic === item.topic), more: false };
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

function button(label: string, within = container as HTMLElement) {
  const target = [...within.querySelectorAll('button')].find((node) => (node.getAttribute('aria-label') ?? node.textContent?.trim()) === label);
  expect(target, label).toBeDefined();
  return target!;
}

async function submit(text: string) {
  const input = container.querySelector('textarea')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!.call(input, text);
    input.dispatchEvent(new Event('input', { bubbles: true }));
  });
  await act(async () => { input.form!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true })); });
}

it('loads topic history, isolates live turns by filter, and scopes stop commands', async () => {
  await act(async () => root.render(createElement(DesktopChat)));
  const bar = container.querySelector<HTMLElement>('.topic-bar')!;
  const timeline = container.querySelector('.chat-scroll')!;
  expect(bridge.request).toHaveBeenCalledWith('topics', { include_dormant: false });
  expect(button('全部', bar).getAttribute('aria-pressed')).toBe('true');
  await emit(
    { event: 'turn_started', turn: 'first', topic: 1 },
    { event: 'topic', ...topics[0], state: 'running', turn: 'first' },
    { event: 'text', turn: 'first', delta: '第一条回复' },
    { event: 'turn_started', turn: 'second', topic: 2 },
    { event: 'topic', ...topics[1], state: 'running', turn: 'second' },
    { event: 'text', turn: 'second', delta: '第二条回复' },
  );
  expect(timeline.textContent).toContain('第一条回复');
  expect(timeline.textContent).toContain('第二条回复');
  await act(async () => button('备份检查', bar).click());
  expect(bridge.request).toHaveBeenCalledWith('history', { topic: 2, before: 10, limit: 50 });
  expect(button('备份检查', bar).getAttribute('aria-pressed')).toBe('true');
  expect(timeline.textContent).toContain('先前的备份检查');
  expect(timeline.textContent).not.toContain('先前的日常记录');
  expect(timeline.textContent).not.toContain('第一条回复');
  expect(timeline.textContent).toContain('第二条回复');
  expect(container.querySelector<HTMLSelectElement>('[aria-label="目标话题"]')?.value).toBe('2');
  await act(async () => button('停止 日常记录', bar).click());
  expect(bridge.request).toHaveBeenLastCalledWith('stop', { topic: 1 });
  await submit('/stop');
  expect(bridge.request).toHaveBeenLastCalledWith('stop', { topic: 2 });
  await act(async () => button('备份检查', bar).click());
  await submit('/stop');
  expect(bridge.request).toHaveBeenLastCalledWith('stop', undefined);
  expect(timeline.textContent).toContain('第一条回复');
  await submit('/topics');
  expect(bridge.request).toHaveBeenLastCalledWith('topics', { include_dormant: false });
});

it('changes composer targets, handles /new, and moves a routed owner bubble', async () => {
  await act(async () => root.render(createElement(DesktopChat)));
  const select = container.querySelector<HTMLSelectElement>('[aria-label="目标话题"]')!;
  const choose = (value: string) => act(async () => {
    select.value = value;
    select.dispatchEvent(new Event('change', { bubbles: true }));
  });
  expect(select.value).toBe('auto');
  await submit('自动处理');
  expect(bridge.request).toHaveBeenLastCalledWith('send', expect.objectContaining({ topic: 'auto', text: '自动处理' }));
  await choose('2');
  await submit('指定话题');
  expect(bridge.request).toHaveBeenLastCalledWith('send', expect.objectContaining({ topic: 2, text: '指定话题' }));
  const id = bridge.request.mock.lastCall![1].message_id;
  await emit({ event: 'routed', message_id: id, topic: 2, title: '备份检查', how: 'explicit' });
  const owner = document.getElementById('owner:' + id)!;
  await act(async () => button('移到话题', owner).click());
  await act(async () => button('日常记录', owner).click());
  expect(bridge.request).toHaveBeenLastCalledWith('retopic', { message_id: id, topic: 1 });
  await emit({ event: 'routed', message_id: id, topic: 1, title: '日常记录', how: 'moved' });
  expect([...container.querySelectorAll('.owner-text')].filter((node) => node.textContent === '指定话题')).toHaveLength(1);
  expect(owner.querySelector('.topic-tag')?.textContent).toBe('日常记录');
  await choose('new');
  await submit('从菜单新建');
  expect(bridge.request).toHaveBeenLastCalledWith('send', expect.objectContaining({ topic: 'new', text: '从菜单新建' }));
  expect(select.value).toBe('auto');
  await submit('/new');
  expect(select.value).toBe('new');
  await submit('/new 开始新话题\n详情');
  expect(bridge.request).toHaveBeenLastCalledWith('send', expect.objectContaining({ topic: 'new', text: '开始新话题\n详情' }));
  expect(select.value).toBe('auto');
});

it('shows the saved topic title alongside the task origin', async () => {
  const untitled = { ...task, id: 5, topic: 3, topic_title: null };
  bridge.request.mockImplementation(async (method: string) => method === 'tasks' ? { tasks: [task, untitled] } : {});
  await act(async () => root.render(createElement(TasksScreen, { timezone: '+00:00', notify: vi.fn() })));
  const cards = [...container.querySelectorAll('.task-card')];
  expect(cards[0]?.querySelector('.tags')?.textContent).toContain('桌面');
  expect(cards[0]?.querySelector('.topic-tag')?.textContent).toBe('备份检查');
  expect(cards[1]?.querySelector('.topic-tag')?.textContent).toBe('话题 3');
});

it('loads MCP mounts for the filtered topic or the newly selected topic', async () => {
  await act(async () => root.render(createElement(McpScreen, { activeTopic: 2, topics, command: vi.fn(), notify: vi.fn() })));
  expect(bridge.request).toHaveBeenLastCalledWith('mcp_status', { topic: 2 });
  const select = container.querySelector<HTMLSelectElement>('[aria-label="MCP 话题"]')!;
  await act(async () => {
    select.value = '1';
    select.dispatchEvent(new Event('change', { bubbles: true }));
  });
  expect(bridge.request).toHaveBeenLastCalledWith('mcp_status', { topic: 1 });
  await act(async () => {
    select.value = '';
    select.dispatchEvent(new Event('change', { bubbles: true }));
  });
  expect(bridge.request).toHaveBeenLastCalledWith('mcp_status');
});
