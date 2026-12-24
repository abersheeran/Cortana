// @vitest-environment jsdom

import { act, createElement } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { renderToStaticMarkup } from 'react-dom/server';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import type { DesktopUpdate, FilePreview } from '../src/shared/desktop';
import type { HistoryItem, ProtocolEvent } from '../src/shared/protocol';
import { maxInlineBytes } from '../src/shared/protocol';
import { conversationReducer, initialConversation, type Conversation } from '../src/renderer/conversation';
import { ChatScreen } from '../src/renderer/screens/chat';
import { FileViewer, useFileViewer } from '../src/renderer/file-viewer';
import { McpScreen } from '../src/renderer/screens/mcp';
import { FeatureMenu, Sidebar } from '../src/renderer/navigation';
import { TurnProgress } from '../src/renderer/screens/progress';
import { RecordsScreen } from '../src/renderer/screens/records';
import { TasksScreen } from '../src/renderer/screens/work';
import { useDesktop, useMessageDraft } from '../src/renderer/use-desktop';

const bridge = vi.hoisted(() => ({
  request: vi.fn(), subscribe: vi.fn(), snapshot: vi.fn(), copy: vi.fn(),
  pathForFile: vi.fn(), inspectFiles: vi.fn(), pickFiles: vi.fn(), attachmentPreview: vi.fn(), revealAttachment: vi.fn(),
  previewFile: vi.fn(), closeFilePreview: vi.fn(), openLocalFile: vi.fn(), revealLocalFile: vi.fn(),
}));
vi.mock('../src/renderer/api', () => ({ api: bridge }));

const prompt = {
  prompt_id: 'p-1', html: '<b>Shell 命令请求</b>',
  buttons: [[{ label: '允许', data: 'allow' }]], hint: '输入文字答复',
  source: { task: 4 },
};
const open = conversationReducer(initialConversation, { type: 'prompts', prompts: [prompt], at: 1700000000000 });

function render(chat: Conversation) {
  const html = renderToStaticMarkup(createElement(() => createElement(ChatScreen, {
    draft: useMessageDraft(), chat, timezone: '+00:00', history: { items: [], more: false }, historyError: '', restoreError: '',
    loadOlder: vi.fn(), loadHistory: vi.fn(), send: vi.fn(),
    answer: vi.fn(), answering: [], target: null, clearTarget: vi.fn(),
    menuButton: null, featureMenuOpen: false, sleepPending: false, canStop: false, stopping: false,
    onStopAll: vi.fn(), onStopTurn: vi.fn(), onTasks: vi.fn(), onMemory: vi.fn(),
  })));
  return new DOMParser().parseFromString(html, 'text/html');
}

it('keeps the activity rail and activity controls out of an idle conversation', () => {
  const document = render(initialConversation);
  expect(document.querySelector('.activity-rail')).toBeNull();
  expect(document.querySelector('.chat-surface')?.classList.contains('has-rail')).toBe(false);
  expect(document.querySelector('.chat-topbar-activity')).toBeNull();
});

it('renders a restored prompt with one answer form in the right rail and a marker in the conversation', () => {
  const document = render(open);
  expect(document.querySelector('button.inline-prompt')?.textContent).toBe('等待确认 · 查看请求');
  expect(document.querySelectorAll('.prompt-card')).toHaveLength(1);
  expect(document.querySelectorAll('.prompt-answer')).toHaveLength(1);
  const rail = document.querySelector('.activity-rail');
  expect(rail?.querySelector('.prompt-html')?.textContent).toBe('Shell 命令请求');
  expect(rail?.querySelector('.prompt-options button')?.textContent).toBe('允许');
  expect(rail?.querySelector('.prompt-answer input')?.getAttribute('aria-label')).toBe('文字答复');
  expect(rail?.querySelector('.prompt-card > .badge')?.textContent).toBe('任务 #4');
  expect(rail?.querySelector('.prompt-options button')?.className).toContain('primary');
});

it.each([
  { html: '<b>已允许</b>', status: '已处理', body: '已允许' },
  { html: null, status: '请求已结束', body: 'Shell 命令请求' },
])('shows the closed prompt inline with status $status', ({ html, status, body }) => {
  const chat = conversationReducer(open, {
    type: 'event', event: { event: 'prompt_closed', prompt_id: prompt.prompt_id, html }, sequence: 1, at: 1700000000001,
  });
  const document = render(chat);
  expect(document.querySelector('.activity-rail')).toBeNull();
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

function DesktopChat({ sleepPending = false, onTasks = () => {}, onMemory = () => {}, onLocalFile, fileViewerDocked }: {
  sleepPending?: boolean; onTasks?: () => void; onMemory?: () => void;
  onLocalFile?: (target: string, fragment?: string) => void; fileViewerDocked?: boolean;
}) {
  const desktop = useDesktop();
  const { busy, queued } = desktop.chat.activity;
  return createElement(ChatScreen, { ...desktop, timezone: '+00:00', menuButton: null, featureMenuOpen: false,
    sleepPending, stopping: false, onLocalFile, fileViewerDocked,
    canStop: busy || queued > 0 || desktop.chat.items.some((item) => item.type === 'owner' && item.state === 'queued'),
    onStopAll: () => void desktop.stop(), onStopTurn: (turn) => void desktop.stop({ turn }), onTasks, onMemory,
  });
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
  vi.useRealTimers();
  vi.unstubAllGlobals();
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

it('retains the selected original and text on failed replies, transmits only its ID and respects IME Escape', async () => {
  bridge.snapshot.mockResolvedValue({
    preferences: null, backend: { phase: 'ready', generation: 1, status: { features: { reply_to: true } } },
  });
  await act(async () => root.render(createElement(DesktopChat)));
  const input = await draft('补充说明');
  const source = container.querySelector<HTMLButtonElement>('[id="history:9"] .reply-button')!;
  await act(async () => source.click());
  expect(document.activeElement).toBe(input);
  await key(input, 'Escape', { isComposing: true });
  const quote = () => container.querySelector('.reply-draft');
  expect(quote()?.textContent).toContain('先前的备份检查');
  bridge.request.mockRejectedValueOnce(new Error('原消息不可用'));
  await key(input, 'Enter');
  expect(bridge.request).toHaveBeenLastCalledWith('send', {
    message_id: expect.any(String), text: '补充说明', reply_to: 9,
  });
  expect(input.value).toBe('补充说明');
  expect(quote()?.textContent).toContain('先前的备份检查');
  expect(container.querySelector('.message.owner:last-of-type .reply-quote')?.textContent).toContain('先前的备份检查');
  expect(container.querySelector('.composer .error-line')?.textContent).toContain('草稿已保留');
  await key(input, 'Escape');
  expect(quote()).toBeNull();
  expect(input.value).toBe('补充说明');
  await key(input, 'Enter');
  expect(bridge.request).toHaveBeenLastCalledWith('send', { message_id: expect.any(String), text: '补充说明' });
});

it('does not offer replies with an older desktop backend', async () => {
  await act(async () => root.render(createElement(DesktopChat)));
  expect(container.querySelectorAll('.message')).toHaveLength(2);
  expect(container.querySelector('.reply-button')).toBeNull();
});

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
  expect(timeline.querySelectorAll('.progress[data-status="running"]')).toHaveLength(1);
  expect(timeline.querySelector('[id="turn:first"] .progress')).toBeNull();
  await submit('/stop');
  expect(bridge.request).toHaveBeenLastCalledWith('stop');
  expect(timeline.textContent).not.toMatch(/话题|〔/);
  expect(timeline.querySelectorAll('.day-divider')).toHaveLength(2);
});

it('links concurrent replies and queued messages to the timeline and to their individual or global stop calls', async () => {
  await act(async () => root.render(createElement(DesktopChat)));
  await submit('核对备份\n更多细节');
  const first = bridge.request.mock.lastCall![1].message_id;
  await emit(
    { event: 'turn_started', turn: first },
    { event: 'step_started', turn: first, step: 1, at: Date.now() - 2000 },
    { event: 'tool_started', turn: first, step: 1, call_id: 'lookup', name: 'memory_search', arguments: '{}' },
    { event: 'activity', ...initialConversation.activity, busy: true, turns: [first, 'restored'] },
    { event: 'text', turn: 'restored', delta: '正在核对。' },
  );
  await submit('排队摘要\n另一行');
  const queued = bridge.request.mock.lastCall![1].message_id;
  const rail = container.querySelector('.activity-rail')!;
  expect(rail.querySelector('[aria-label="正在回复"]')?.textContent).toContain('2 条进行中 · 1 条排队');
  expect([...rail.querySelectorAll('.activity-reply .activity-summary')].map((node) => node.textContent))
    .toEqual(['核对备份', '进行中的回复']);
  expect([...rail.querySelectorAll('.activity-state')].map((node) => node.textContent))
    .toEqual(['第 1 步 · 正在回忆', '正在回复']);
  expect(rail.querySelector('.activity-duration')?.textContent).toMatch(/\d+s$/);
  expect(rail.querySelector('.activity-queued')?.textContent).toBe('排队摘要排队中');
  const turn = document.getElementById(`turn:${first}`)!;
  turn.scrollIntoView = vi.fn();
  await act(async () => rail.querySelector<HTMLButtonElement>('.activity-jump')!.click());
  expect(turn.scrollIntoView).toHaveBeenCalledWith({ block: 'nearest', behavior: 'smooth' });
  await act(async () => rail.querySelector<HTMLButtonElement>('[aria-label="取消排队"]')!.click());
  expect(bridge.request).toHaveBeenLastCalledWith('stop', { turn: queued });
  await act(async () => rail.querySelector<HTMLButtonElement>('[aria-label="停止此回复"]')!.click());
  expect(bridge.request).toHaveBeenLastCalledWith('stop', { turn: first });
  expect(container.querySelectorAll('[aria-label="停止"]')).toHaveLength(1);
  await act(async () => rail.querySelector<HTMLButtonElement>('[aria-label="停止"]')!.click());
  expect(bridge.request).toHaveBeenLastCalledWith('stop');
});

it('reopens a narrow approval overlay for a new request and lets the composer consume Escape first', async () => {
  vi.stubGlobal('innerWidth', 760);
  await act(async () => root.render(createElement(DesktopChat)));
  await emit({ event: 'activity', ...initialConversation.activity, queued: 2 });
  const rail = () => container.querySelector('.activity-rail');
  const capsule = () => container.querySelector<HTMLButtonElement>('.activity-pill');
  const collapse = () => rail()!.querySelector<HTMLButtonElement>('[aria-label="收起活动栏"]')!;
  expect(rail()).toBeNull();
  expect(capsule()?.textContent).toBe('2 条排队');
  expect(container.querySelectorAll('[aria-label="停止"]')).toHaveLength(1);
  await act(async () => capsule()!.click());
  expect(rail()?.textContent).toContain('2 条消息排队中');
  expect(container.querySelectorAll('[aria-label="停止"]')).toHaveLength(1);
  await act(async () => collapse().click());
  await emit({ event: 'prompt', ...prompt });
  expect(rail()?.querySelectorAll('.prompt-card')).toHaveLength(1);
  expect(container.querySelector('.chat-surface.has-rail')).toBeNull();
  expect(container.querySelector('.chat-surface.has-overlay')).not.toBeNull();
  await act(async () => collapse().click());
  expect(container.querySelector('.chat-surface.has-overlay')).toBeNull();
  expect(capsule()?.classList.contains('warning')).toBe(true);
  expect(document.activeElement).toBe(capsule());
  await emit(
    { event: 'prompt_closed', prompt_id: prompt.prompt_id, html: '<b>已处理</b>' },
    { event: 'prompt', ...prompt, prompt_id: 'p-2' },
  );
  expect(rail()?.querySelectorAll('.prompt-card')).toHaveLength(1);

  const input = await draft('/');
  input.focus();
  await key(input, 'Escape');
  expect(container.querySelector('.command-menu')).toBeNull();
  expect(rail()).not.toBeNull();
  await key(input, 'Escape');
  expect(rail()).toBeNull();
  expect(document.activeElement).toBe(input);
  await act(async () => container.querySelector<HTMLButtonElement>('.inline-prompt.waiting')!.click());
  expect(document.activeElement).toBe(rail()?.querySelector('.activity-prompts'));
});

it('polls running tasks while the rail is collapsed, recovers from a failed request and shows memory work', async () => {
  vi.useFakeTimers();
  const request = bridge.request.getMockImplementation()!;
  let fails = true;
  bridge.request.mockImplementation(async (method: string) => {
    if (method !== 'tasks') return request(method);
    if (fails) throw new Error('任务列表暂时不可用');
    return { tasks: [task, { ...task, id: 7, running: false }] };
  });
  const onTasks = vi.fn();
  const onMemory = vi.fn();
  const rail = () => container.querySelector('.activity-rail');
  const taskRequests = () => bridge.request.mock.calls.filter(([method]) => method === 'tasks');
  await act(async () => root.render(createElement(DesktopChat, { sleepPending: true, onTasks, onMemory })));
  expect(rail()?.querySelector('[aria-label="记忆整理"]')?.textContent).toContain('正在整理记忆');
  expect(taskRequests()).toHaveLength(0);

  await emit({ event: 'activity', ...initialConversation.activity, sleeping: true, tasks_running: 1 });
  expect(rail()?.querySelector('[aria-label="后台任务"]')?.textContent).toContain('1 项任务运行中');
  expect(rail()?.querySelector('[role="alert"]')).toBeNull();
  expect(taskRequests()).toHaveLength(1);
  await act(async () => rail()!.querySelector<HTMLButtonElement>('[aria-label="收起活动栏"]')!.click());
  expect(rail()).toBeNull();
  fails = false;
  await act(async () => vi.advanceTimersByTimeAsync(10_000));
  expect(taskRequests()).toHaveLength(2);
  await act(async () => container.querySelector<HTMLButtonElement>('.activity-pill')!.click());
  const tasks = rail()!.querySelector('[aria-label="后台任务"]')!;
  expect(tasks.querySelectorAll('.activity-task')).toHaveLength(1);
  expect(tasks.querySelector('.activity-task-head')?.textContent).toContain('任务 #4桌面 · 后台');
  expect(tasks.querySelector('.activity-task-link')?.textContent).toBe('整理文件');
  const memory = rail()!.querySelector('[aria-label="记忆整理"]')!;
  expect(memory.textContent).toContain('核对近期记录并更新长期笔记');
  await act(async () => {
    tasks.querySelector('button')!.click();
    memory.querySelector('button')!.click();
  });
  expect(onTasks).toHaveBeenCalledOnce();
  expect(onMemory).toHaveBeenCalledOnce();

  await act(async () => root.render(createElement(DesktopChat, { onTasks, onMemory })));
  expect(rail()?.querySelector('.activity-memory')).not.toBeNull();
  await act(async () => rail()!.querySelector<HTMLButtonElement>('[aria-label="收起活动栏"]')!.click());
  await emit({ event: 'activity', ...initialConversation.activity });
  expect(rail()).toBeNull();
  await act(async () => vi.advanceTimersByTimeAsync(10_000));
  expect(taskRequests()).toHaveLength(2);
  await emit({ event: 'activity', ...initialConversation.activity, tasks_running: 1 });
  expect(rail()?.querySelector('.activity-task')).not.toBeNull();
  expect(taskRequests()).toHaveLength(3);
  await emit({ event: 'activity', ...initialConversation.activity, tasks_running: 2 });
  expect(taskRequests()).toHaveLength(4);
});

it('mounts live progress details only when opened and expands steps independently', async () => {
  await act(async () => root.render(createElement(DesktopChat)));
  await emit({ event: 'turn_started', turn: 'trace' });
  const progress = container.querySelector('[id="turn:trace"] .progress')!;
  expect(progress.textContent).toContain('正在处理');
  await emit(
    { event: 'step_started', turn: 'trace', step: 1, at },
    { event: 'reasoning', turn: 'trace', step: 1, delta: '先检查备份。' },
    { event: 'text', turn: 'trace', step: 1, delta: '我会查找备份记录。' },
    { event: 'tool_started', turn: 'trace', step: 1, call_id: 'a', name: 'lookup', arguments: '{"query":"备份"}', at: at + 380 },
  );
  expect(progress.textContent).toContain('第 1 步 · 正在运行 lookup');
  expect(container.textContent).not.toContain('我会查找备份记录。');
  await emit({ event: 'prompt', ...prompt, source: { turn: 'trace' } });
  expect(progress.textContent).toContain('第 1 步 · 等待确认');
  await emit(
    { event: 'prompt_closed', prompt_id: prompt.prompt_id, html: null },
    { event: 'tool_finished', turn: 'trace', step: 1, call_id: 'a', name: 'lookup', is_error: true,
      output: '读取失败…', output_truncated: true, at: at + 800, duration_ms: 420 },
    { event: 'step_finished', turn: 'trace', step: 1, at: at + 800, duration_ms: 800, llm_duration_ms: 380,
      status: 'done', usage: { input_tokens: 1000, output_tokens: 100 } },
    { event: 'step_started', turn: 'trace', step: 2, at: at + 900, compacted: true },
    { event: 'reasoning', turn: 'trace', step: 2, delta: '汇总已知结果。' },
    { event: 'step_finished', turn: 'trace', step: 2, at: at + 1400, duration_ms: 500,
      status: 'done', usage: { input_tokens: 240, output_tokens: 85 } },
    { event: 'turn_finished', turn: 'trace', text: '检查结束。', error: null, cancelled: false },
  );
  const toggle = progress.querySelector<HTMLButtonElement>('.progress-toggle')!;
  expect(toggle.getAttribute('aria-expanded')).toBe('false');
  expect(progress.getAttribute('data-has-errors')).toBe('true');
  expect(progress.querySelector('.progress-mark svg')).toBeNull();
  expect(toggle.textContent).toContain('2 步 · 1 次工具调用');
  expect(toggle.textContent).toContain('1 项出错');
  expect(progress.querySelector('.step')).toBeNull();
  expect(progress.textContent).not.toMatch(/思考过程|读取失败/);

  await act(async () => toggle.click());
  expect(toggle.getAttribute('aria-expanded')).toBe('true');
  expect(progress.querySelector('.progress-toolbar')?.textContent).toContain('输入 1,240 · 输出 185');
  const steps = [...progress.querySelectorAll('.step')];
  expect(steps).toHaveLength(2);
  expect(progress.querySelector('.step-tool')).toBeNull();
  const first = steps[0].querySelector<HTMLButtonElement>('.step-toggle')!;
  await act(async () => first.click());
  expect(steps[0].querySelector('.step-facts')?.textContent).toBe('开始 22:13:20 · 耗时 800ms · 模型 380ms · 输入 1,000 · 输出 100');
  expect(steps[0].querySelector('[aria-label="思考过程"]')?.textContent).toBe('先检查备份。');
  expect(steps[0].querySelector('[aria-label="阶段说明"]')?.textContent).toBe('我会查找备份记录。');
  expect(steps[0].querySelector('pre[aria-label="参数"]')?.textContent).toBe('{\n  "query": "备份"\n}');
  expect(steps[0].querySelector('.step-tool[data-status="error"]')?.textContent).toContain('420ms');
  expect(steps[0].querySelector('pre[aria-label="错误输出"]')?.textContent).toBe('读取失败…');
  expect(steps[0].querySelector('.step-truncated')?.textContent).toBe('已截断');
  expect(steps[1].textContent).not.toContain('汇总已知结果。');
  await act(async () => steps[0].querySelector<HTMLButtonElement>('button[aria-label="复制参数"]')!.click());
  expect(bridge.copy).toHaveBeenCalledWith('{"query":"备份"}');

  const all = progress.querySelector<HTMLButtonElement>('.progress-toolbar button')!;
  expect(all.textContent).toBe('展开全部');
  await act(async () => all.click());
  expect(all.textContent).toBe('收起全部');
  expect(steps[1].querySelector('.step-facts')?.textContent).toContain('已压缩上下文');
  expect(steps[1].textContent).toContain('汇总已知结果。');
  expect(progress.outerHTML).not.toMatch(/\btopic\b|话题|〔/i);
  await act(async () => all.click());
  expect(progress.querySelector('.step-section, .step-tool')).toBeNull();
  await act(async () => toggle.click());
  expect(progress.querySelector('.step')).toBeNull();
});

it('shows live reasoning and tool targets with immediate model metrics', async () => {
  await act(async () => root.render(createElement(DesktopChat)));
  const reasoning = '早期思考。\r\n' + '核'.repeat(240) + '仍在寻找。\r\n  检查\t  应用入口。  \r\n\t';
  await emit(
    { event: 'turn_started', turn: 'live-detail' },
    { event: 'step_started', turn: 'live-detail', step: 1, at },
    { event: 'reasoning', turn: 'live-detail', step: 1, delta: reasoning },
  );
  const progress = container.querySelector('[id="turn:live-detail"] .progress')!;
  const preview = () => progress.querySelector<HTMLButtonElement>('.progress-live');
  const railDetail = () => container.querySelector('.activity-reply .activity-live-detail');
  const toggle = progress.querySelector<HTMLButtonElement>('.progress-toggle')!;
  expect(preview()?.textContent).toContain('思考中');
  expect(preview()?.textContent).not.toContain('早期思考');
  expect(preview()?.textContent).toContain('仍在寻找。');
  expect(preview()?.textContent).toContain('检查\t  应用入口。');
  expect(railDetail()?.textContent).toBe('检查 应用入口。');
  expect(progress.querySelector('.step')).toBeNull();

  await emit(
    { event: 'text', turn: 'live-detail', step: 1, delta: '先核对本地文件。' },
    { event: 'step_updated', turn: 'live-detail', step: 1, llm_duration_ms: 380, usage: { input_tokens: 1000, output_tokens: 100 } },
    { event: 'tool_started', turn: 'live-detail', step: 1, call_id: 'main', name: 'file_read',
      arguments: '{"path":"src/main.rs"}', summary: 'src/main.rs' },
    { event: 'tool_started', turn: 'live-detail', step: 1, call_id: 'server', name: 'file_read',
      arguments: '{"path":"src/server.rs"}', summary: 'src/server.rs' },
  );
  expect(preview()?.textContent).toBe('file_readsrc/server.rs');
  expect(railDetail()?.textContent).toBe('src/server.rs');
  expect(container.textContent).not.toContain('先核对本地文件。');
  await act(async () => preview()!.click());
  expect(preview()).toBeNull();
  expect([...progress.querySelectorAll('.step-toggle .step-target')].map((node) => node.textContent)).toEqual([
    'file_read · src/main.rs', 'file_read · src/server.rs',
  ]);
  expect([...progress.querySelectorAll('.step-tool-summary')].map((node) => node.textContent))
    .toEqual(['src/main.rs', 'src/server.rs']);
  expect(progress.querySelector('.step-facts')?.textContent).toBe('开始 22:13:20 · 模型 380ms');
  expect(progress.querySelector('.progress-toolbar')?.textContent).toContain('输入 1,000 · 输出 100');
  await act(async () => toggle.click());

  await emit(
    { event: 'tool_finished', turn: 'live-detail', step: 1, call_id: 'main', name: 'file_read', is_error: false, output: '入口' },
    { event: 'tool_finished', turn: 'live-detail', step: 1, call_id: 'server', name: 'file_read', is_error: false, output: '配置' },
  );
  expect(preview()?.textContent).toBe('file_readsrc/server.rs');
  await emit({ event: 'turn_finished', turn: 'live-detail', text: '检查完成。', error: null, cancelled: false });
  expect(preview()).toBeNull();
  expect(railDetail()).toBeNull();
  expect(progress.querySelector('.step')).toBeNull();
  expect(toggle.getAttribute('aria-expanded')).toBe('false');
  expect(toggle.textContent).toContain('1 步 · 2 次工具调用');
});

it('opens the active second step from the preview and preserves the selection after completion', async () => {
  await act(async () => root.render(createElement(DesktopChat)));
  await emit(
    { event: 'turn_started', turn: 'active-step' },
    { event: 'step_started', turn: 'active-step', step: 1, at },
    { event: 'reasoning', turn: 'active-step', step: 1, delta: '检查索引。' },
    { event: 'step_finished', turn: 'active-step', step: 1, at: at + 500, duration_ms: 500, status: 'done' },
    { event: 'step_started', turn: 'active-step', step: 2, at: at + 510 },
    { event: 'reasoning', turn: 'active-step', step: 2, delta: '汇总核对结果。' },
  );
  const progress = container.querySelector('[id="turn:active-step"] .progress')!;
  const preview = progress.querySelector<HTMLButtonElement>('.progress-live')!;
  const selectedSteps = () => [...progress.querySelectorAll('.step-toggle')].map((node) => node.getAttribute('aria-expanded'));
  expect(preview.textContent).toContain('已完成 1 步');
  await act(async () => preview.click());
  expect(selectedSteps()).toEqual(['false', 'true']);
  expect(progress.querySelector('[aria-label="思考过程"]')?.textContent).toBe('汇总核对结果。');

  await emit({ event: 'turn_finished', turn: 'active-step', text: '检查完成。', error: null, cancelled: false });
  expect(progress.querySelector('.progress-live')).toBeNull();
  expect(progress.querySelector('.progress-toggle')?.getAttribute('aria-expanded')).toBe('true');
  expect(selectedSteps()).toEqual(['false', 'true']);
  expect(progress.querySelector('[aria-label="思考过程"]')?.textContent).toBe('汇总核对结果。');
});

it('expands and collapses long reasoning, notes and formatted output while keeping copied text intact', async () => {
  const reasoning = '检查第一份记录。\n'.repeat(90);
  const note = '正在核对归档记录的日期。\n'.repeat(90);
  const payload = JSON.stringify({ files: Array.from({ length: 40 }, (_, i) => `record-${i}.json`) });
  const scrollHeight = vi.spyOn(HTMLElement.prototype, 'scrollHeight', 'get')
    .mockImplementation(function (this: HTMLElement) { return (this.textContent?.length ?? 0) > 300 ? 900 : 0; });
  try {
    await act(async () => root.render(createElement(DesktopChat)));
    await emit(
      { event: 'step_started', turn: 'long', step: 1, at },
      { event: 'reasoning', turn: 'long', step: 1, delta: reasoning },
      { event: 'text', turn: 'long', step: 1, delta: note },
      { event: 'tool_started', turn: 'long', step: 1, call_id: 'lookup', name: 'lookup', arguments: '{}' },
      { event: 'tool_finished', turn: 'long', step: 1, call_id: 'lookup', name: 'lookup', is_error: false, output: payload },
      { event: 'turn_finished', turn: 'long', text: '完成', error: null, cancelled: false },
    );
    const progress = container.querySelector('[id="turn:long"] .progress')!;
    await act(async () => progress.querySelector<HTMLButtonElement>('.progress-toggle')!.click());
    for (const [label, text] of [['思考过程', reasoning], ['阶段说明', note], ['输出', JSON.stringify(JSON.parse(payload), null, 2)]]) {
      const content = progress.querySelector<HTMLElement>(`[aria-label="${label}"]`)!;
      const toggle = content.previousElementSibling!.querySelector<HTMLButtonElement>('.step-expand')!;
      expect(content.textContent).toBe(text);
      expect(content.tabIndex).toBe(0);
      expect(content.getAttribute('data-expanded')).toBe('false');
      expect(toggle.textContent).toBe('展开全文');
      await act(async () => toggle.click());
      expect(content.getAttribute('data-expanded')).toBe('true');
      expect(toggle.textContent).toBe('收起');
      await act(async () => toggle.click());
      expect(content.getAttribute('data-expanded')).toBe('false');
    }
    await act(async () => progress.querySelector<HTMLButtonElement>('[aria-label="复制输出"]')!.click());
    expect(bridge.copy).toHaveBeenCalledWith(payload);
  } finally {
    scrollHeight.mockRestore();
  }
});

it('uses the same progress controls for saved traces and legacy tool summaries', async () => {
  const saved: HistoryItem[] = [
    { id: 10, at, role: 'cortana', text: '保存的回复。', trace: { status: 'ok', duration_ms: 1810,
      usage: { input_tokens: 1240, output_tokens: 185 }, steps: [{ step: 1, status: 'done', reasoning: '已经核对。', tools: [] }] } },
    { id: 11, at, role: 'cortana', text: '旧版回复。', tools: [{ name: 'archive', is_error: true }] },
  ];
  bridge.request.mockImplementation(async (method: string) => method === 'history' ? { items: saved, more: false }
    : method === 'state' ? initialConversation.activity : method === 'prompts' ? { prompts: [] } : {});
  await act(async () => root.render(createElement(DesktopChat)));
  const archived = container.querySelector('[id="history:10"] .progress')!;
  const legacy = container.querySelector('[id="history:11"] .progress')!;
  expect(archived.textContent).toContain('已思考');
  expect(archived.textContent).toContain('1.8s');
  expect(legacy.textContent).toContain('1 次工具调用');
  expect(container.querySelector('.step')).toBeNull();
  await act(async () => {
    archived.querySelector<HTMLButtonElement>('.progress-toggle')!.click();
    legacy.querySelector<HTMLButtonElement>('.progress-toggle')!.click();
  });
  expect(archived.querySelector('.step-toggle')?.getAttribute('aria-expanded')).toBe('true');
  expect(archived.querySelector('[aria-label="思考过程"]')?.textContent).toBe('已经核对。');
  expect(archived.textContent).toContain('输入 1,240 · 输出 185');
  expect(legacy.querySelector('.step-tool[data-status="error"]')?.textContent).toContain('archive');
  expect(legacy.querySelector('.step-tool-hint')?.textContent).toContain('历史记录仅保存了调用状态');
  expect(legacy.querySelector('pre')).toBeNull();
  expect(container.innerHTML).not.toMatch(/\btopic\b|话题|〔/i);
});

it('omits progress controls for reply and task history items even when legacy tools are present', async () => {
  const saved: HistoryItem[] = [
    { id: 20, at, role: 'cortana', source: 'reply', text: '正在核对，请稍等。',
      tools: [{ name: 'reply', is_error: false }, { name: 'memory_search', is_error: false }] },
    { id: 21, at, role: 'cortana', source: 'task', text: '后台任务已完成。',
      tools: [{ name: 'memory_search', is_error: false }] },
    { id: 22, at, role: 'cortana', text: '全部核对完成。', trace: { status: 'ok', duration_ms: 920, steps: [
      { step: 1, status: 'done', tools: [{ call_id: 'r1', name: 'reply', status: 'done', arguments: '{"text":"正在核对，请稍等。"}', output: 'sent' }] },
      { step: 2, status: 'done', reasoning: '总结核对结果。', tools: [] },
    ] } },
  ];
  bridge.request.mockImplementation(async (method: string) => method === 'history' ? { items: saved, more: false }
    : method === 'state' ? initialConversation.activity : method === 'prompts' ? { prompts: [] } : {});
  await act(async () => root.render(createElement(DesktopChat)));
  expect(container.querySelector('[id="history:20"] .progress')).toBeNull();
  expect(container.querySelector('[id="history:21"] .progress')).toBeNull();
  expect(container.textContent).not.toContain('历史记录仅保存了调用状态');
  const finalProgress = container.querySelector('[id="history:22"] .progress')!;
  expect(finalProgress.textContent).toContain('2 步 · 1 次工具调用');
});

it('keeps step 1 expanded when step 2 arrives live and uses clear wording for single-step failures', async () => {
  await act(async () => root.render(createElement(DesktopChat)));
  await emit(
    { event: 'turn_started', turn: 'live-keep' },
    { event: 'step_started', turn: 'live-keep', step: 1, at },
    { event: 'reasoning', turn: 'live-keep', step: 1, delta: '先读索引。' },
  );
  const live = container.querySelector('[id="turn:live-keep"] .progress')!;
  await act(async () => live.querySelector<HTMLButtonElement>('.progress-toggle')!.click());
  expect(live.querySelectorAll('.step-toggle')[0].getAttribute('aria-expanded')).toBe('true');
  expect(live.textContent).toContain('先读索引。');

  // Step 1 finishes before Step 2 starts (e.g. during context compaction):
  // label must not falsely claim step 1 is still running, and step 1 stays open when step 2 arrives.
  await emit(
    { event: 'tool_started', turn: 'live-keep', step: 1, call_id: 'c1', name: 'lookup', arguments: '{}', at: at + 10 },
    { event: 'tool_finished', turn: 'live-keep', step: 1, call_id: 'c1', name: 'lookup', is_error: false, output: 'ok', at: at + 40, duration_ms: 30 },
    { event: 'step_finished', turn: 'live-keep', step: 1, at: at + 40, duration_ms: 40, status: 'done' },
  );
  expect(live.querySelector('.progress-summary')?.textContent).toBe('正在处理');
  await emit({ event: 'step_started', turn: 'live-keep', step: 2, at: at + 200, compacted: true });
  const toggles = live.querySelectorAll<HTMLButtonElement>('.step-toggle');
  expect(toggles).toHaveLength(2);
  expect(toggles[0].getAttribute('aria-expanded')).toBe('true');
  expect(toggles[1].getAttribute('aria-expanded')).toBe('false');
  expect(live.textContent).toContain('先读索引。');
  await act(async () => toggles[0].click());
  expect(toggles[0].getAttribute('aria-expanded')).toBe('false');

  // Single-step non-tool failure with reasoning/compacted must read naturally as 执行失败.
  await emit(
    { event: 'turn_started', turn: 'fail-one' },
    { event: 'step_started', turn: 'fail-one', step: 1, at: at + 300, compacted: true },
    { event: 'reasoning', turn: 'fail-one', step: 1, delta: '尝试直接回答。' },
    { event: 'step_finished', turn: 'fail-one', step: 1, at: at + 450, duration_ms: 150, status: 'error', error: '模型超时' },
    { event: 'turn_finished', turn: 'fail-one', text: null, error: '模型超时', cancelled: false },
  );
  const failed = container.querySelector('[id="turn:fail-one"] .progress-toggle')!;
  expect(failed.textContent).toContain('执行失败');
  expect(failed.textContent).not.toContain('已思考');
  expect(failed.textContent).not.toContain('项出错');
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

function fileEvent(type: 'paste' | 'dragenter' | 'drop', files: File[], plain = '') {
  const event = new Event(type, { bubbles: true, cancelable: true });
  const data = { files, items: [], types: ['Files'], getData: () => plain };
  Object.defineProperty(event, type === 'paste' ? 'clipboardData' : 'dataTransfer', { value: data });
  return event;
}

it('adds Finder files without pasting filenames and sends a slash caption as a normal attachment message', async () => {
  const info = { path: '/tmp/budget.txt', name: 'budget.txt', size: 3000, kind: 'file', is_image: false, mime_type: 'text/plain' };
  bridge.pathForFile.mockReturnValue(info.path);
  bridge.inspectFiles.mockResolvedValue({ files: [{ ...info, thumbnail: null }], errors: [] });
  bridge.revealAttachment.mockResolvedValue(undefined);
  const request = bridge.request.getMockImplementation()!;
  bridge.request.mockImplementation((method, params) => method === 'send' ? Promise.resolve({ attachments: [info] })
    : request(method, params));
  await act(async () => root.render(createElement(DesktopChat)));
  const input = await draft('/stop');
  const event = fileEvent('paste', [new File(['notes'], 'budget.txt')], 'budget.txt');
  await act(async () => { input.dispatchEvent(event); });
  expect(event.defaultPrevented).toBe(true);
  expect(input.value).toBe('/stop');
  expect(bridge.inspectFiles).toHaveBeenCalledWith([info.path]);
  expect(container.querySelector('.attachment-draft')?.textContent).toContain('2.9 KiB');
  await key(input, 'Enter');
  expect(bridge.request).toHaveBeenLastCalledWith('send', {
    message_id: expect.any(String), text: '/stop', attachments: [{ path: info.path }],
  });
  expect(bridge.request).not.toHaveBeenCalledWith('stop');
  expect(container.querySelector('.composer-attachments')).toBeNull();
  const live = container.querySelector<HTMLButtonElement>('.owner-attachments button')!;
  expect(live.getAttribute('aria-label')).toBe(process.platform === 'win32' ? '在文件夹中显示 budget.txt' : '在访达中显示 budget.txt');
  await act(async () => live.click());
  expect(bridge.revealAttachment).toHaveBeenCalledWith(info.path);
});

it('handles screenshot paste, object URL cleanup and the inline size limit', async () => {
  const createObjectURL = vi.fn(() => 'blob:fixture');
  const revokeObjectURL = vi.fn();
  vi.stubGlobal('URL', Object.assign(class extends URL {}, { createObjectURL, revokeObjectURL }));
  bridge.pathForFile.mockReturnValue('');
  bridge.attachmentPreview.mockResolvedValue('data:image/png;base64,AQID');
  const request = bridge.request.getMockImplementation()!;
  bridge.request.mockImplementation((method, params) => method === 'send' ? Promise.resolve({ attachments: [
    { path: '/tmp/clipboard.png', name: 'clipboard.png', kind: 'file', size: 3, is_image: true, mime_type: 'image/png' },
  ] }) : request(method, params));
  await act(async () => root.render(createElement(DesktopChat)));
  const input = container.querySelector('textarea')!;
  const image = new File([new Uint8Array([1, 2, 3])], 'clipboard.png', { type: 'image/png' });
  const plainPaste = fileEvent('paste', [image], 'real text');
  await act(async () => { input.dispatchEvent(plainPaste); });
  expect(plainPaste.defaultPrevented).toBe(false);
  expect(createObjectURL).not.toHaveBeenCalled();

  const oversized = new File(['large'], 'large.png', { type: 'image/png' });
  Object.defineProperty(oversized, 'size', { value: maxInlineBytes + 1 });
  await act(async () => { input.dispatchEvent(fileEvent('paste', [oversized])); });
  expect(container.querySelector('.composer .error-line')?.textContent).toContain('20 MiB');
  await act(async () => { input.dispatchEvent(fileEvent('paste', [image])); });
  expect(container.querySelector('.composer img')?.getAttribute('src')).toBe('blob:fixture');
  const remove = container.querySelector<HTMLButtonElement>('button[aria-label="移除附件 clipboard.png"]')!;
  await act(async () => remove.click());
  expect(revokeObjectURL).toHaveBeenCalledWith('blob:fixture');
  await act(async () => { input.dispatchEvent(fileEvent('paste', [image])); });
  await key(input, 'Enter');
  await act(async () => {
    await vi.waitFor(() => expect(bridge.request).toHaveBeenLastCalledWith('send', {
      message_id: expect.any(String), text: '', attachments: [
        { name: 'clipboard.png', mime_type: 'image/png', data_base64: 'AQID' },
      ],
    }));
  });
  expect(revokeObjectURL).toHaveBeenCalledTimes(2);
  expect(bridge.attachmentPreview).toHaveBeenCalledWith('/tmp/clipboard.png');
  expect(container.querySelector('.owner-attachments img')?.getAttribute('src')).toMatch(/^data:image\/png/);
});

it('shows the drop zone, caps a dropped batch, and renders caption-free history attachments', async () => {
  const file = { path: '/tmp/history.txt', name: 'history.txt', size: 56, kind: 'file', mime_type: 'text/plain', is_image: false };
  const saved: HistoryItem[] = [{ id: 123, at, role: 'owner', text: '', attachments: [file] }];
  bridge.request.mockImplementation(async (method) => method === 'history' ? { items: saved, more: false }
    : method === 'state' ? initialConversation.activity : method === 'prompts' ? { prompts: [] } : {});
  bridge.pathForFile.mockImplementation((file: File) => '/tmp/' + file.name);
  bridge.inspectFiles.mockImplementation(async (paths: string[]) => ({
    files: paths.map((path) => ({ ...file, path, name: path.slice(5), thumbnail: null })), errors: ['测试读取错误'],
  }));
  await act(async () => root.render(createElement(DesktopChat)));
  expect(container.querySelector('[id="history:123"] .owner-text')).toBeNull();
  expect(container.querySelector('[id="history:123"] .attachment-card')?.textContent).toContain('history.txt');
  const surface = container.querySelector('.chat-scroll')!;
  const dropped = Array.from({ length: 11 }, (_, index) => new File(['a'], `note-${index}.txt`));
  await act(async () => { surface.dispatchEvent(fileEvent('dragenter', dropped)); });
  expect(container.querySelector('.attachment-drop')).not.toBeNull();
  await act(async () => { surface.dispatchEvent(fileEvent('drop', dropped)); });
  expect(container.querySelector('.attachment-drop')).toBeNull();
  expect(container.querySelectorAll('.attachment-draft')).toHaveLength(10);
  expect(container.querySelector('.composer .error-line')?.textContent).toContain('最多可添加 10 个附件');
  expect(container.querySelector('.composer .error-line')?.textContent).toContain('测试读取错误');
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
  await act(async () => root.render(createElement(McpScreen, { command: vi.fn(), notify: vi.fn(), actions: null, configure: vi.fn() })));
  expect(bridge.request).toHaveBeenLastCalledWith('mcp_status');
  expect(container.textContent).toContain('当前对话已加载的工具');
  expect([...container.querySelectorAll('.chip')].map((node) => node.textContent)).toEqual(['notes__backup_status', 'notes__search']);
});

it('keeps bottom stickiness when shrinking or docking the approval rail and still shows jump-to-latest on upward scroll', async () => {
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
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="收起活动栏"]')!.click());

  // Shrink the scroll viewport and fire onScroll before any ResizeObserver callback runs.
  height = 180;
  await act(async () => { timeline.dispatchEvent(new Event('scroll')); });
  expect(container.querySelector('.jump-latest')).toBeNull();
  expect(scrollTop).toBe(820);

  // Docking the rail narrows the timeline and wraps more text without changing its height.
  width = 296;
  scrollHeight = 1060;
  await emit({ event: 'prompt', ...prompt });
  await act(async () => { timeline.dispatchEvent(new Event('scroll')); });
  expect(container.querySelector('.chat-surface.has-rail .activity-prompts')).not.toBeNull();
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
  scrollTop = 960;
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
      if (method === 'transcript_read' && (params?.around === 4 || params?.from === 4)) {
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

it('opens streaming, completed, task and tool targets, using an activity overlay when docked', async () => {
  vi.stubGlobal('innerWidth', 1280);
  const onLocalFile = vi.fn();
  await act(async () => root.render(createElement(DesktopChat, { onLocalFile, fileViewerDocked: true })));
  await emit(
    { event: 'turn_started', turn: 'a' },
    { event: 'text', turn: 'a', delta: '生成 `/tmp/报告.md`' },
  );
  await act(async () => container.querySelector<HTMLElement>('.local-file-chip')!.click());
  expect(onLocalFile).toHaveBeenLastCalledWith('/tmp/报告.md', undefined);
  expect(container.querySelector('.activity-rail')).toBeNull();
  await act(async () => container.querySelector<HTMLButtonElement>('.activity-pill')!.click());
  expect(container.querySelector('.chat-surface.has-overlay > .activity-rail')).not.toBeNull();
  expect(container.querySelector('.composer textarea')).not.toBeNull();
  await emit(
    { event: 'tool_started', turn: 'a', call_id: 'write', name: 'file_write', summary: 'out/report.html', arguments: '{}' },
    { event: 'tool_finished', turn: 'a', call_id: 'write', name: 'file_write', output: 'OK', is_error: false },
    { event: 'turn_finished', turn: 'a', text: '[演示](file:///tmp/report.html#part)', error: null, cancelled: false },
    { event: 'message', at, kind: 'task', text: '结果在 /tmp/file.txt。' },
  );
  const link = container.querySelector<HTMLElement>('a.local-file-link')!;
  for (const value of ['Enter', ' ']) {
    await key(link, value);
    expect(onLocalFile).toHaveBeenLastCalledWith('/tmp/report.html', 'part');
  }
  await act(async () => container.querySelector<HTMLButtonElement>('button.local-file-link')!.click());
  expect(onLocalFile).toHaveBeenLastCalledWith('/tmp/file.txt', undefined);
  await act(async () => container.querySelector<HTMLButtonElement>('.assistant .progress-toggle')!.click());
  const tool = container.querySelector<HTMLButtonElement>('.step-tool-summary.local-file-link')!;
  expect(tool.textContent).toBe('out/report.html');
  await act(async () => tool.click());
  expect(onLocalFile).toHaveBeenLastCalledWith('out/report.html', undefined);
});

function ViewerHarness() {
  const viewer = useFileViewer();
  return createElement('main', null,
    createElement('button', { id: 'open-md', onClick: () => viewer.open('/tmp/a.md') }),
    createElement('button', { id: 'open-html', onClick: () => viewer.open('/tmp/report.html') }),
    viewer.state && createElement(FileViewer, { viewer, canDock: viewer.wide, notify: vi.fn() }));
}

const documentPreview = {
  kind: 'markdown', path: '/tmp/a.md', displayPath: '/tmp/a.md', name: 'a.md', size: 65, token: 'md',
  text: '# ABC\n\n[跳转](#abc) [下篇](./report.html)', assetBaseUrl: 'cortana-preview://preview/md/',
} satisfies FilePreview;
const pagePreview = {
  kind: 'html', path: '/tmp/report.html', displayPath: '/tmp/report.html', name: 'report.html', size: 14,
  token: 'page', previewUrl: 'cortana-preview://preview/page/report.html', source: '<h1>Hello</h1>',
} satisfies FilePreview;

const viewerClick = (selector: string) => act(async () => container.querySelector<HTMLElement>(selector)!.click());

it('navigates previews, revokes replaced tokens, and keeps the iframe when the layout changes', async () => {
  vi.stubGlobal('innerWidth', 1280);
  bridge.closeFilePreview.mockResolvedValue(undefined);
  bridge.previewFile.mockResolvedValueOnce(documentPreview).mockResolvedValueOnce(pagePreview)
    .mockResolvedValueOnce({ ...documentPreview, token: 'back' });
  await act(async () => root.render(createElement(ViewerHarness)));
  await viewerClick('#open-md');
  await viewerClick('.file-markdown a[href="#abc"]');
  expect(container.querySelector('.heading-target')?.textContent).toBe('ABC');
  await viewerClick('.file-modes button:last-child');
  expect(container.querySelector('.file-source pre')?.textContent).toBe(documentPreview.text);
  await viewerClick('.file-modes button:first-child');
  await viewerClick('.file-markdown a:last-child');
  expect(bridge.previewFile).toHaveBeenLastCalledWith('report.html', '/tmp/a.md');
  expect(bridge.closeFilePreview).toHaveBeenCalledWith('md');
  const frame = container.querySelector('iframe')!;
  expect(frame.getAttribute('sandbox')).toBe('allow-scripts');
  expect(frame.getAttribute('referrerpolicy')).toBe('no-referrer');
  await viewerClick('[aria-label="全宽预览"]');
  expect(container.querySelector('.file-viewer.overlay iframe')).toBe(frame);
  await viewerClick('[aria-label="分栏预览"]');
  expect(container.querySelector('.file-viewer.docked iframe')).toBe(frame);
  vi.stubGlobal('innerWidth', 800);
  await act(async () => { window.dispatchEvent(new Event('resize')); });
  expect(container.querySelector('.file-viewer.overlay iframe')).toBe(frame);
  await viewerClick('.file-modes button:last-child');
  expect(container.querySelector('.file-source pre')?.textContent).toBe(pagePreview.source);
  await viewerClick('.file-back');
  expect(bridge.closeFilePreview).toHaveBeenCalledWith('page');
  expect(container.querySelector('.heading-target')?.textContent).toBe('ABC');
  await viewerClick('[aria-label="关闭预览"]');
  expect(bridge.closeFilePreview).toHaveBeenCalledWith('back');
  expect(container.querySelector('.file-viewer')).toBeNull();
});

it('discards stale reads, reloads a clicked file and retries a failed read', async () => {
  let resolveSlow!: (value: FilePreview) => void;
  const slow = new Promise<FilePreview>((resolve) => { resolveSlow = resolve; });
  bridge.closeFilePreview.mockResolvedValue(undefined);
  bridge.previewFile.mockReturnValueOnce(slow).mockResolvedValueOnce(pagePreview)
    .mockRejectedValueOnce(new Error('找不到此文件，可能已被移动或删除。')).mockResolvedValueOnce(documentPreview);
  await act(async () => root.render(createElement(ViewerHarness)));
  await viewerClick('#open-md');
  expect(container.querySelector('[role=status]')?.textContent).toContain('正在读取');
  await viewerClick('#open-html');
  await act(async () => resolveSlow(documentPreview));
  expect(bridge.closeFilePreview).toHaveBeenCalledWith('md');
  expect(container.querySelector('iframe')?.title).toBe('report.html');
  await viewerClick('#open-html');
  expect(bridge.closeFilePreview).toHaveBeenCalledWith('page');
  expect(container.querySelector('[role=alert]')?.textContent).toContain('找不到此文件');
  await viewerClick('[role=alert] button');
  expect(bridge.previewFile).toHaveBeenCalledTimes(4);
  expect(container.querySelector('.file-markdown')).not.toBeNull();
});

it('focuses the overlay viewer when opened in a narrow window', async () => {
  vi.stubGlobal('innerWidth', 800);
  bridge.closeFilePreview.mockResolvedValue(undefined);
  bridge.previewFile.mockResolvedValueOnce(documentPreview);
  await act(async () => root.render(createElement(ViewerHarness)));
  await viewerClick('#open-md');
  const viewer = container.querySelector<HTMLElement>('.file-viewer.overlay')!;
  expect(viewer).not.toBeNull();
  expect(document.activeElement).toBe(viewer);
});

it('opens images as img, toggles actual size and offers explicit actions for unsupported files', async () => {
  const info = { path: '/tmp/file.pdf', displayPath: '/tmp/file.pdf', name: 'file.pdf', size: 4096 };
  bridge.closeFilePreview.mockResolvedValue(undefined);
  bridge.copy.mockResolvedValue(undefined);
  bridge.openLocalFile.mockResolvedValue(undefined);
  bridge.revealLocalFile.mockResolvedValue(undefined);
  bridge.previewFile
    .mockResolvedValueOnce({ ...info, name: 'icon.svg', kind: 'image', token: 'image', previewUrl: 'cortana-preview://preview/image/icon.svg' })
    .mockResolvedValueOnce({ ...info, kind: 'unsupported', reason: 'binary' })
    .mockResolvedValueOnce({ ...info, kind: 'unsupported', reason: 'directory' })
    .mockResolvedValueOnce({ ...info, kind: 'text', text: '<script>hello()</script>' });
  await act(async () => root.render(createElement(ViewerHarness)));
  await viewerClick('#open-md');
  expect(container.querySelector('.file-image img')?.getAttribute('alt')).toBe('icon.svg');
  expect(container.querySelector('iframe')).toBeNull();
  await viewerClick('.file-image button');
  expect(container.querySelector('.file-image.actual')).not.toBeNull();
  await viewerClick('[aria-label="刷新"]');
  expect(bridge.closeFilePreview).toHaveBeenCalledWith('image');
  expect(container.querySelector('.file-status')?.textContent).toContain('暂不支持预览');
  await viewerClick('.file-status .actions button:first-child');
  await viewerClick('.file-status .actions button:nth-child(2)');
  await viewerClick('.file-path');
  expect(bridge.openLocalFile).toHaveBeenCalledWith(info.path);
  expect(bridge.revealLocalFile).toHaveBeenCalledWith(info.path);
  expect(bridge.copy).toHaveBeenCalledWith(info.path);
  await viewerClick('[aria-label="刷新"]');
  expect(container.querySelector('.file-status')?.textContent).toContain('这是一个文件夹');
  expect(container.textContent).not.toContain('用默认应用打开');
  expect(container.querySelector('[aria-label="用默认应用打开"]')).toBeNull();
  await viewerClick('[aria-label="刷新"]');
  expect(container.querySelector('.file-source pre')?.textContent).toBe('<script>hello()</script>');
  expect(container.querySelector('script')).toBeNull();
});

it('shows request attribution only on interleaved replies and omits non-chat topbar shortcuts', async () => {
  vi.stubGlobal('innerWidth', 1280);
  bridge.request.mockImplementation(async (method: string) => {
    switch (method) {
      case 'state': return initialConversation.activity;
      case 'prompts': return { prompts: [] };
      case 'tasks': return { tasks: [] };
      case 'mcp_status': return { enabled: false };
      case 'history':
        return {
          more: false,
          items: [
            { id: 1, at, role: 'owner', text: '并行核对部署配置' },
            { id: 2, at: at + 1, role: 'owner', text: '并行检查备份日志' },
            { id: 3, at: at + 2, role: 'cortana', text: '备份日志无异常。' },
            {
              id: 4, at: at + 3, role: 'cortana', text: '部署配置核对通过。',
              in_reply_to: { id: 1, role: 'owner', text: '并行核对部署配置' },
            },
            { id: 5, at: at + 4, role: 'cortana', source: 'task', task: 9, text: '后台巡检完成。' },
          ] satisfies HistoryItem[],
        };
      default: return {};
    }
  });
  await act(async () => root.render(createElement(DesktopChat)));
  expect(container.querySelector('.chat-tools')).toBeNull();
  expect(container.querySelector('.tasks-shortcut')).toBeNull();
  const origins = [...container.querySelectorAll<HTMLButtonElement>('.reply-origin')];
  expect(origins).toHaveLength(1);
  expect(origins[0].textContent).toContain('并行核对部署配置');
});

it('folds paired tool entries into trajectory step cards and renders the detail inspector', async () => {
  vi.stubGlobal('innerWidth', 1280);
  const onLocalFile = vi.fn();
  bridge.request.mockImplementation(async (method: string) => {
    if (method === 'tapes') return { tapes: [{ name: 'desktop', entries: 3, first_at: at, last_at: at }] };
    if (method === 'transcript_read') {
      return {
        more_before: false, more_after: false,
        entries: [
          { id: 10, at, kind: 'message', role: 'user', name: null, text: '[请检查] 备份摘要', is_error: false, interjected: true },
          {
            id: 11, at: at + 100, kind: 'message', role: 'assistant', name: null, text: '已生成 `/tmp/backup.md`。',
            is_error: false, result_ids: [12],
            calls: [{
              call_id: 'call-1', name: 'memory_search', summary: '备份',
              arguments: '{"query":"备份"}', output: '/memories/备份.md\n  1. 已核对',
              status: 'done', is_error: false, result_id: 12, duration_ms: 140,
            }],
          },
          { id: 12, at: at + 240, kind: 'message', role: 'tool', name: 'memory_search', text: '/memories/备份.md', is_error: false, paired_with: 11 },
        ],
      };
    }
    return {};
  });
  await act(async () => root.render(createElement(RecordsScreen, { timezone: '+00:00', actions: null, onLocalFile })));
  const cards = container.querySelectorAll('.record-entry');
  expect(cards).toHaveLength(2);
  expect(cards[0].textContent).toContain('[请检查] 备份摘要');
  expect(cards[0].textContent).toContain('插话');
  expect(cards[1].textContent).toContain('命中 1 条记忆');
  expect(cards[1].textContent).toContain('1 次工具调用');
  const inspector = container.querySelector('[aria-label="轨迹详情"]');
  expect(inspector).not.toBeNull();
  expect(inspector?.querySelector('pre[aria-label="参数"]')?.textContent).toBe('{\n  "query": "备份"\n}');
});

it('shows clean per-segment search hits, honest batch timing, de-duplicated progress toolbar, and shortcut hints', async () => {
  vi.stubGlobal('innerWidth', 1280);
  bridge.request.mockImplementation(async (method: string) => {
    if (method === 'tapes') return { tapes: [{ name: 'desktop', entries: 2, first_at: at, last_at: at }] };
    if (method === 'transcript_read') {
      return {
        more_before: false, more_after: false,
        entries: [{
          id: 21, at, kind: 'message', role: 'assistant', name: 'memory_search',
          text: '备份 **已完成**，全部文件均已同步。', is_error: false, duration_ms: 340,
          calls: [
            {
              call_id: 'call-mem', name: 'memory_search', summary: '备份 校验',
              arguments: '{"query":"备份 校验"}', output: '/memories/备份.md',
              status: 'done', is_error: false, duration_ms: 180,
            },
            {
              call_id: 'call-chk', name: 'backup_verify', summary: 'weekly-archive',
              arguments: '{"scope":"weekly-archive"}', output: '[12/12] sha256:9f84c2 · synced',
              status: 'done', is_error: false, duration_ms: 340,
            },
          ],
        }],
      };
    }
    if (method === 'transcript_search') {
      return {
        hits: [{
          tape: 'desktop', id: 21, at, role: 'tool', name: 'backup_verify',
          section: 'tool_result', call_id: 'call-chk',
          text: '[12/12] sha256:9f84c2 · synced',
        }],
      };
    }
    return {};
  });

  await act(async () => root.render(createElement(RecordsScreen, { timezone: '+00:00', actions: null })));
  const cardHead = container.querySelector('.record-entry-head')!;
  expect(cardHead.textContent).toContain('共 340ms');
  expect(cardHead.textContent).not.toContain('520ms');

  const searchInput = container.querySelector<HTMLInputElement>('input[aria-label="搜索记录"]')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(searchInput, 'sha256:9f84c2');
    searchInput.dispatchEvent(new Event('input', { bubbles: true }));
  });
  await act(async () => {
    searchInput.form!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));
  });
  const hit = container.querySelector<HTMLButtonElement>('.hit')!;
  expect(hit.querySelector('.hit-source')?.textContent).toBe('桌面');
  expect(hit.querySelector('.badge')?.textContent).toBe('工具结果');
  expect(hit.querySelector('code')?.textContent).toBe('backup_verify');
  expect(hit.querySelector('.hit-snippet')?.textContent).toBe('[12/12] sha256:9f84c2 · synced');
  expect(hit.textContent).not.toContain('memory_search');
  await act(async () => { hit.click(); });
  expect(container.querySelector('.inspector-call[data-focused-call="true"]')?.getAttribute('data-call-id')).toBe('call-chk');

  // TurnProgress toolbar de-duplicates step count, tool count, and total duration already in row 1.
  const multiStepHtml = renderToStaticMarkup(createElement(TurnProgress, {
    defaultOpen: true,
    timezone: '+00:00',
    trace: {
      status: 'ok', duration_ms: 1400, usage: { input_tokens: 1240, output_tokens: 185 },
      steps: [
        { step: 1, status: 'done', duration_ms: 800, tools: [{ call_id: 't1', name: 'shell', status: 'done' }] },
        { step: 2, status: 'done', duration_ms: 600, compacted: true, tools: [] },
      ],
    },
  }));
  expect(multiStepHtml).toContain('输入 1,240 · 输出 185');
  expect(multiStepHtml).toContain('已压缩上下文');
  expect(multiStepHtml).toContain('展开全部');
  expect(multiStepHtml).not.toContain('总耗时');

  const singleStepHtml = renderToStaticMarkup(createElement(TurnProgress, {
    defaultOpen: true,
    timezone: '+00:00',
    trace: {
      status: 'ok', duration_ms: 300,
      steps: [{ step: 1, status: 'done', duration_ms: 300, reasoning: '简短确认', tools: [] }],
    },
  }));
  expect(singleStepHtml).not.toContain('progress-toolbar');

  // FeatureMenu surfaces both ⌘F and ⌘5 on Records, and ⌘, and ⌘8 on Settings.
  const menuHtml = renderToStaticMarkup(createElement(FeatureMenu, {
    id: 'test-menu', presence: 'idle', trigger: { current: null }, onClose: vi.fn(),
    view: 'chat', pending: 0, runningTasks: 0, channelAlerts: 0, navigate: vi.fn(),
  }));
  expect(menuHtml).toMatch(/记录.*?(?:⌘F \/ ⌘5|Ctrl\+F \/ Ctrl\+5)/);
  expect(menuHtml).toMatch(/设置.*?(?:⌘, \/ ⌘8|Ctrl\+, \/ Ctrl\+8)/);
});

it('renders mid-step stage replies, late parallel tool completions, and interjections in chronological order (live and reloaded)', async () => {
  vi.stubGlobal('innerWidth', 1280);
  bridge.request.mockImplementation(async (method: string) => {
    switch (method) {
      case 'state': return initialConversation.activity;
      case 'history': return { items: [], more: false };
      case 'prompts': return { prompts: [] };
      default: return {};
    }
  });

  await act(async () => root.render(createElement(DesktopChat)));
  await emit(
    { event: 'turn_started', turn: 't1' },
    { event: 'step_started', turn: 't1', step: 1, at: at + 10 },
    { event: 'tool_started', turn: 't1', step: 1, call_id: 'c-reply', name: 'reply', arguments: '{}', summary: '先汇报阶段结果', at: at + 20 },
    { event: 'tool_started', turn: 't1', step: 1, call_id: 'c-shell', name: 'shell', arguments: '{}', summary: 'cargo test', at: at + 25 },
    { event: 'message', kind: 'reply', turn: 't1', text: '先汇报阶段结果', history_id: 21, at: at + 30 },
  );

  // While Step 1 sibling tool is still running, only the stage reply card renders (no empty ghost turn card above it):
  let articles = [...container.querySelectorAll('.chat-scroll > article.message')];
  expect(articles.map((el) => el.id)).toEqual(['event:5']);
  expect(articles[0].querySelector('.segment-kicker')?.textContent).toBe('阶段回复');
  expect(articles[0].querySelector('.progress-summary')?.textContent).toContain('第 1 步 · 正在运行 reply 等 2 项工具');

  // Late tool_finished for reply leaves sibling shell running on the claimed Step 1:
  await emit(
    { event: 'tool_finished', turn: 't1', step: 1, call_id: 'c-reply', name: 'reply', output: 'Sent.', is_error: false, at: at + 32, duration_ms: 12 },
  );
  expect(container.querySelector('#event\\:5 .progress-summary')?.textContent).toContain('第 1 步 · 正在运行 shell');

  // Late tool_finished + step_finished route to the stage reply's Step 1, then Step 2 renders below it:
  await emit(
    { event: 'tool_finished', turn: 't1', step: 1, call_id: 'c-shell', name: 'shell', output: 'ok', is_error: false, at: at + 60, duration_ms: 35 },
    { event: 'step_finished', turn: 't1', step: 1, status: 'done', at: at + 65, duration_ms: 55 },
    { event: 'step_started', turn: 't1', step: 2, at: at + 70 },
    { event: 'tool_started', turn: 't1', step: 2, call_id: 'c-read', name: 'file_read', arguments: '{}', summary: 'Cargo.toml', at: at + 75 },
    { event: 'tool_finished', turn: 't1', step: 2, call_id: 'c-read', name: 'file_read', output: '[package]', is_error: false, at: at + 85, duration_ms: 10 },
    { event: 'step_finished', turn: 't1', step: 2, status: 'done', at: at + 90, duration_ms: 20 },
  );

  // Owner interjects via composer before Step 3: Step 2 freezes in place above the interjection, Step 3 continues below it:
  let sentId = '';
  bridge.request.mockImplementation(async (method: string, params?: Record<string, unknown>) => {
    if (method === 'send') {
      sentId = String(params?.message_id ?? '');
      return {};
    }
    return {};
  });
  const textarea = container.querySelector<HTMLTextAreaElement>('.composer textarea')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!.call(textarea, '顺便看下配置');
    textarea.dispatchEvent(new Event('input', { bubbles: true }));
  });
  await act(async () => {
    textarea.form!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));
  });
  expect(sentId).toMatch(/^m-/);

  await emit(
    { event: 'interjected', message_id: sentId, turn: 't1' },
    { event: 'message_saved', role: 'owner', message_id: sentId, history_id: 22 },
    { event: 'step_started', turn: 't1', step: 3, at: at + 100 },
    { event: 'text', turn: 't1', delta: '综合回复完成' },
    { event: 'step_finished', turn: 't1', step: 3, status: 'done', at: at + 120, duration_ms: 20 },
    { event: 'message_saved', role: 'cortana', message_id: 't1', history_id: 23 },
    { event: 'turn_finished', turn: 't1', text: '综合回复完成', error: null, cancelled: false },
  );

  articles = [...container.querySelectorAll('.chat-scroll > article.message')];
  expect(articles.map((el) => el.id)).toEqual(['event:5', 'turn:t1:seg:2', `owner:${sentId}`, 'turn:t1']);
  expect(articles[1].classList.contains('progress-segment')).toBe(true);
  expect(articles[1].querySelector('.progress-summary')?.textContent).toContain('第 2 步 · 1 次工具调用');
  expect(articles[2].querySelector('.owner-status[data-interjected="true"]')?.textContent).toBe('已插话');
  expect(articles[3].textContent).toContain('综合回复完成');

  // Reloaded history preserves progress-segment, 已插话 badge, and stage reply trace:
  const reloaded: HistoryItem[] = [
    { id: 20, at, role: 'owner', text: '帮我跑测试' },
    {
      id: 21, at: at + 30, role: 'cortana', source: 'reply', text: '先汇报阶段结果',
      trace: { status: 'ok', steps: [{ step: 1, status: 'done', tools: [{ call_id: 'c-shell', name: 'shell', status: 'done' }] }] },
    },
    {
      id: 22, at: at + 90, role: 'cortana', source: 'progress', text: '', replyable: false,
      trace: { status: 'ok', steps: [{ step: 2, status: 'done', tools: [{ call_id: 'c-read', name: 'file_read', status: 'done' }] }] },
    },
    { id: 23, at: at + 95, role: 'owner', text: '顺便看下配置', interjected: true },
    { id: 24, at: at + 125, role: 'cortana', text: '综合回复完成' },
  ];
  const doc = new DOMParser().parseFromString(renderToStaticMarkup(createElement(() => createElement(ChatScreen, {
    draft: useMessageDraft(), chat: initialConversation, timezone: '+00:00',
    history: { items: reloaded, more: false }, historyError: '', restoreError: '',
    loadOlder: vi.fn(), loadHistory: vi.fn(), send: vi.fn(),
    answer: vi.fn(), answering: [], target: null, clearTarget: vi.fn(),
    menuButton: null, featureMenuOpen: false, sleepPending: false, canStop: false, stopping: false,
    onStopAll: vi.fn(), onStopTurn: vi.fn(), onTasks: vi.fn(), onMemory: vi.fn(),
  }))), 'text/html');
  const savedArticles = [...doc.querySelectorAll('.chat-scroll > article.message')];
  expect(savedArticles.map((el) => el.id)).toEqual(['history:20', 'history:21', 'history:22', 'history:23', 'history:24']);
  expect(savedArticles[1].querySelector('.segment-kicker')?.textContent).toBe('阶段回复');
  expect(savedArticles[2].classList.contains('progress-segment')).toBe(true);
  expect(savedArticles[2].getAttribute('data-history-id')).toBeNull();
  expect(savedArticles[3].querySelector('.owner-status[data-interjected="true"]')?.textContent).toBe('已插话');
});

it('resizes Sidebar via keyboard and double-click and avoids duplicate recent-results when Sidebar is open', async () => {
  const onCommit = vi.fn();
  const chatWithTask = conversationReducer(initialConversation, {
    type: 'history',
    items: [{ id: 10, at, role: 'cortana', source: 'task', task: 7, text: '# 巡检完成\n一切正常' }],
    more: false,
  });
  const trigger = { current: null };
  await act(async () => root.render(createElement('div', null,
    createElement(Sidebar, {
      view: 'chat', pending: 0, runningTasks: 1, channelAlerts: 0, navigate: vi.fn(),
      controls: null, chat: chatWithTask, timezone: '+00:00', onJump: vi.fn(),
      width: 240, maxWidth: 320, onDragWidth: vi.fn(), onCommitWidth: onCommit,
    }),
    createElement(FeatureMenu, {
      id: 'menu', view: 'chat', pending: 0, runningTasks: 1, channelAlerts: 0, navigate: vi.fn(),
      presence: 'idle', trigger, onClose: vi.fn(), chat: chatWithTask, timezone: '+00:00',
      showRecentResults: false, onJump: vi.fn(),
    }),
  )));

  expect(container.querySelectorAll('[aria-label="最近任务结果"]')).toHaveLength(1);
  const handle = container.querySelector<HTMLElement>('.sidebar-resizer[role="separator"]')!;
  await key(handle, 'ArrowRight');
  expect(onCommit).toHaveBeenLastCalledWith(256);
  await act(async () => { handle.dispatchEvent(new MouseEvent('dblclick', { bubbles: true })); });
  expect(onCommit).toHaveBeenLastCalledWith(220);
});

it('shows a single stopped marker whether cancellation hits a running stage reply or follows a completed pre-interjection segment', async () => {
  vi.stubGlobal('innerWidth', 1280);
  bridge.request.mockImplementation(async (method: string) => {
    switch (method) {
      case 'state': return initialConversation.activity;
      case 'history': return { items: [], more: false };
      case 'prompts': return { prompts: [] };
      default: return {};
    }
  });
  await act(async () => root.render(createElement(DesktopChat)));

  // Case A: Cancelled while a stage reply's sibling tool is still running -> stage reply shows 已停止 once, no extra empty card.
  await emit(
    { event: 'turn_started', turn: 'stop-mid' },
    { event: 'step_started', turn: 'stop-mid', step: 1, at: at + 5 },
    { event: 'tool_started', turn: 'stop-mid', step: 1, call_id: 'r1', name: 'reply', arguments: '{}', at: at + 10 },
    { event: 'tool_started', turn: 'stop-mid', step: 1, call_id: 's1', name: 'shell', arguments: '{}', summary: 'sleep 10', at: at + 12 },
    { event: 'message', kind: 'reply', turn: 'stop-mid', text: '中途阶段说明', history_id: 31, at: at + 15 },
    { event: 'tool_finished', turn: 'stop-mid', step: 1, call_id: 'r1', name: 'reply', output: 'Sent.', is_error: false, at: at + 16 },
    { event: 'turn_finished', turn: 'stop-mid', text: '', error: null, cancelled: true },
  );
  let articles = [...container.querySelectorAll('.chat-scroll > article.message')];
  expect(articles.map((el) => el.id)).toEqual(['event:5']);
  expect(articles[0].querySelector('.progress-summary')?.textContent).toBe('已停止');

  // Case B: Step 1 completed, owner interjected, then cancelled before Step 2 started -> 已停止 renders right below the interjection.
  let interjectId = '';
  bridge.request.mockImplementation(async (method: string, params?: Record<string, unknown>) => {
    if (method === 'send') interjectId = String(params?.message_id ?? '');
    return {};
  });
  await emit(
    { event: 'turn_started', turn: 'stop-after' },
    { event: 'step_started', turn: 'stop-after', step: 1, at: at + 105 },
    { event: 'tool_started', turn: 'stop-after', step: 1, call_id: 'm1', name: 'memory_search', arguments: '{}', summary: '索引', at: at + 110 },
    { event: 'tool_finished', turn: 'stop-after', step: 1, call_id: 'm1', name: 'memory_search', output: '1 hit', is_error: false, at: at + 115 },
    { event: 'step_finished', turn: 'stop-after', step: 1, status: 'done', at: at + 116, duration_ms: 11 },
  );
  const textarea = container.querySelector<HTMLTextAreaElement>('.composer textarea')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!.call(textarea, '先停一下');
    textarea.dispatchEvent(new Event('input', { bubbles: true }));
  });
  await act(async () => {
    textarea.form!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));
  });
  await emit(
    { event: 'interjected', message_id: interjectId, turn: 'stop-after' },
    { event: 'turn_finished', turn: 'stop-after', text: '', error: null, cancelled: true },
  );
  articles = [...container.querySelectorAll('.chat-scroll > article.message')];
  expect(articles.map((el) => el.id)).toEqual(['event:5', 'turn:stop-after:seg:1', `owner:${interjectId}`, 'turn:stop-after']);
  expect(articles[1].querySelector('.progress-summary')?.textContent).toContain('1 步 · 1 次工具调用');
  expect(articles[2].querySelector('.owner-status[data-interjected="true"]')?.textContent).toBe('已插话');
  expect(articles[3].querySelector('.progress-summary')?.textContent).toBe('已停止');
});

it('routes in-flight pre-interjection tool results back above interjection and avoids duplicate reply-origin pills', async () => {
  vi.stubGlobal('innerWidth', 1280);
  let sentCount = 0;
  let turn1Id = '';
  let turn2Id = '';
  let interjectId = '';
  bridge.request.mockImplementation(async (method: string, params?: Record<string, unknown>) => {
    switch (method) {
      case 'state': return initialConversation.activity;
      case 'history': return { items: [], more: false };
      case 'prompts': return { prompts: [] };
      case 'send': {
        sentCount += 1;
        const id = String(params?.message_id ?? '');
        if (sentCount === 1) turn1Id = id;
        else if (sentCount === 2) turn2Id = id;
        else interjectId = id;
        return {};
      }
      default: return {};
    }
  });
  await act(async () => root.render(createElement(DesktopChat)));

  const sendOwner = async (text: string) => {
    const textarea = container.querySelector<HTMLTextAreaElement>('.composer textarea')!;
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!.call(textarea, text);
      textarea.dispatchEvent(new Event('input', { bubbles: true }));
    });
    await act(async () => {
      textarea.form!.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));
    });
  };

  // Owner sends turn1 and turn2; turn2 completes in between.
  await sendOwner('核对主流程');
  await emit(
    { event: 'message_saved', message_id: turn1Id, role: 'owner', history_id: 1 },
    { event: 'turn_started', turn: turn1Id },
    { event: 'step_started', turn: turn1Id, step: 1, at: at + 5 },
    { event: 'tool_started', turn: turn1Id, step: 1, call_id: 'r1', name: 'reply', arguments: '{}', at: at + 6 },
    { event: 'message', kind: 'reply', turn: turn1Id, text: '阶段说明一', history_id: 2, at: at + 7 },
    { event: 'tool_finished', turn: turn1Id, step: 1, call_id: 'r1', name: 'reply', output: 'Sent.', is_error: false, at: at + 8 },
    { event: 'step_finished', turn: turn1Id, step: 1, status: 'done', at: at + 9, duration_ms: 4 },
  );
  await sendOwner('独立插队任务');
  await emit(
    { event: 'message_saved', message_id: turn2Id, role: 'owner', history_id: 3 },
    { event: 'turn_started', turn: turn2Id },
    { event: 'text', turn: turn2Id, delta: '独立回复完成' },
    { event: 'turn_finished', turn: turn2Id, text: '独立回复完成', error: null, cancelled: false },
    // Step 2 of turn1 starts with an in-flight shell tool AFTER turn2:
    { event: 'step_started', turn: turn1Id, step: 2, at: at + 20 },
    { event: 'tool_started', turn: turn1Id, step: 2, call_id: 'pre-sh', name: 'shell', arguments: '{"command":"echo pre-ok"}', summary: 'echo pre-ok', at: at + 21 },
  );

  // Owner interjects WHILE Step 2's shell tool is still in-flight!
  await sendOwner('补充核对第三步');
  await emit(
    { event: 'message_saved', message_id: interjectId, role: 'owner', history_id: 4 },
    { event: 'interjected', message_id: interjectId, turn: turn1Id },
    // Now the pre-interjection in-flight tool finishes AFTER interjected:
    { event: 'tool_finished', turn: turn1Id, step: 2, call_id: 'pre-sh', name: 'shell', output: 'pre-interject-output', is_error: false, at: at + 30 },
    { event: 'step_finished', turn: turn1Id, step: 2, status: 'done', at: at + 31, duration_ms: 11 },
    // Step 3 runs after the interjection:
    { event: 'step_started', turn: turn1Id, step: 3, at: at + 40 },
    { event: 'text', turn: turn1Id, step: 3, delta: '第三步最终结论' },
    { event: 'step_finished', turn: turn1Id, step: 3, status: 'done', at: at + 45, duration_ms: 5 },
    { event: 'turn_finished', turn: turn1Id, text: '第三步最终结论', error: null, cancelled: false },
  );

  const articles = [...container.querySelectorAll('.chat-scroll > article.message')];
  expect(articles.map((el) => el.id)).toEqual([
    `owner:${turn1Id}`,
    'event:5',
    `owner:${turn2Id}`,
    `turn:${turn2Id}`,
    `turn:${turn1Id}:seg:2`,
    `owner:${interjectId}`,
    `turn:${turn1Id}`,
  ]);

  // Pre-interjection segment sits ABOVE 已插话, carries 回应 (after turn2), has no orphan .message-meta, and holds pre-sh's output!
  const preSeg = articles[4];
  expect(preSeg.classList.contains('progress-segment')).toBe(true);
  expect(preSeg.querySelector('.message-meta')).toBeNull();
  expect(preSeg.querySelector('.reply-origin')?.textContent).toContain('核对主流程');
  await act(async () => preSeg.querySelector<HTMLButtonElement>('.progress-toggle')!.click());
  expect(preSeg.querySelector('.step-io[aria-label="输出"]')?.textContent).toContain('pre-interject-output');

  // Post-interjection final reply sits directly below 已插话 (same owner turn), so it does not repeat a redundant 回应 pill:
  expect(articles[5].querySelector('.owner-status[data-interjected="true"]')?.textContent).toBe('已插话');
  expect(articles[6].querySelector('.reply-origin')).toBeNull();
  expect(articles[6].querySelector('.progress-summary')?.textContent).toBe('第 3 步');
});
