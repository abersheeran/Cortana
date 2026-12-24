// @vitest-environment jsdom

import { act, createElement } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import type { DesktopUpdate } from '../src/shared/desktop';
import type { HistoryItem, ProtocolEvent, Task, TaskProtocolEvent } from '../src/shared/protocol';
import { initialConversation } from '../src/renderer/conversation';
import { dateTime } from '../src/renderer/format';
import { ChatScreen } from '../src/renderer/screens/chat';
import { TasksScreen } from '../src/renderer/screens/work';
import { initialTasksState, tasksReducer } from '../src/renderer/tasks';
import { useDesktop } from '../src/renderer/use-desktop';

const bridge = vi.hoisted(() => ({
  request: vi.fn(), subscribe: vi.fn(), snapshot: vi.fn(), copy: vi.fn(),
  pathForFile: vi.fn(), inspectFiles: vi.fn(), pickFiles: vi.fn(), attachmentPreview: vi.fn(), revealAttachment: vi.fn(),
}));
vi.mock('../src/renderer/api', () => ({ api: bridge }));

const baseAt = 1_700_000_000_000;

function makeTask(id: number, overrides: Partial<Task> = {}): Task {
  return {
    id,
    origin: 'desktop',
    prompt: `执行任务 #${id}`,
    start: 'now',
    every_minutes: null,
    created: baseAt,
    next: baseAt,
    running: true,
    cancellable: true,
    pending_delivery: false,
    has_history: true,
    ...overrides,
  };
}

it('buffers events before first snapshot, deduplicates stale seqs, and rejects stale refresh regressions', () => {
  let state = initialTasksState;
  const startEvent: TaskProtocolEvent = {
    event: 'task_started', seq: 10, task: 1, run_id: 'r1', origin: 'desktop',
    prompt: '检查服务', start: 'now', every_minutes: null, created: baseAt, next: baseAt,
    cancellable: true, started_at: baseAt, pending_approvals: 0,
  };
  const step1: TaskProtocolEvent = {
    event: 'task_step_started', seq: 11, task: 1, run_id: 'r1', step: 1, at: baseAt + 100,
  };
  const tool1: TaskProtocolEvent = {
    event: 'task_tool_started', seq: 12, task: 1, run_id: 'r1', step: 1,
    call_id: 'c1', name: 'claude_code', arguments: '{"prompt":"fix"}', at: baseAt + 150,
  };

  // Arrive before snapshot loads: projected immediately AND buffered for snapshot reconciliation:
  state = tasksReducer(state, { type: 'event', event: startEvent });
  state = tasksReducer(state, { type: 'event', event: step1 });
  state = tasksReducer(state, { type: 'event', event: tool1 });
  expect(state.loaded).toBe(false);
  expect(state.liveTracked).toBe(true);
  expect(state.buffered).toHaveLength(3);
  expect(state.tasks).toHaveLength(1);
  expect(state.tasks[0].running).toBe(true);
  expect(state.tasks[0].active_run?.steps[0].tools[0].name).toBe('claude_code');

  // Snapshot captured at seq 11 already includes task_started & step 1, NOT tool1 (seq 12):
  state = tasksReducer(state, {
    type: 'snapshot',
    seq: 11,
    tasks: [makeTask(1, {
      active_run: {
        run_id: 'r1', started_at: baseAt, waiting_approval: false, pending_approvals: 0,
        steps: [{ step: 1, status: 'running', started_at: baseAt + 100, tools: [] }],
      },
    })],
  });
  expect(state.loaded).toBe(true);
  expect(state.seq).toBe(12);
  expect(state.buffered).toHaveLength(0);
  expect(state.tasks[0].active_run?.steps).toHaveLength(1);
  expect(state.tasks[0].active_run?.steps[0].tools).toHaveLength(1);
  expect(state.tasks[0].active_run?.steps[0].tools[0].name).toBe('claude_code');

  // Replaying duplicate seq <= 12 is ignored:
  const duplicate = tasksReducer(state, { type: 'event', event: tool1 });
  expect(duplicate).toBe(state);

  // Task finishes at seq 13:
  state = tasksReducer(state, {
    type: 'event',
    event: { event: 'task_finished', seq: 13, task: 1, run_id: 'r1', at: baseAt + 500, outcome: 'completed' },
  });
  expect(state.tasks[0].running).toBe(false);
  expect(state.tasks[0].active_run).toBeUndefined();

  // Stale refresh snapshot at seq 11 must NOT resurrect the already-finished task:
  const stale = tasksReducer(state, {
    type: 'snapshot',
    seq: 11,
    tasks: [makeTask(1, { running: true })],
  });
  expect(stale).toBe(state);
  expect(stale.tasks[0].running).toBe(false);
});

it('isolates concurrent tasks and distinguishes blocking vs deferred approval states', () => {
  let state = tasksReducer(initialTasksState, { type: 'snapshot', seq: 1, tasks: [] });
  state = tasksReducer(state, {
    type: 'event',
    event: {
      event: 'task_started', seq: 2, task: 1, run_id: 'r-alpha', origin: 'desktop',
      prompt: 'Alpha', start: 'now', every_minutes: null, created: baseAt, next: baseAt,
      cancellable: true, started_at: baseAt, pending_approvals: 0,
    },
  });
  state = tasksReducer(state, {
    type: 'event',
    event: {
      event: 'task_started', seq: 3, task: 2, run_id: 'r-beta', origin: 'desktop',
      prompt: 'Beta', start: 'now', every_minutes: null, created: baseAt, next: baseAt,
      cancellable: true, started_at: baseAt + 10, pending_approvals: 0,
    },
  });
  state = tasksReducer(state, {
    type: 'event',
    event: { event: 'task_step_started', seq: 4, task: 1, run_id: 'r-alpha', step: 1, at: baseAt + 20 },
  });
  state = tasksReducer(state, {
    type: 'event',
    event: { event: 'task_step_started', seq: 5, task: 2, run_id: 'r-beta', step: 1, at: baseAt + 30 },
  });
  state = tasksReducer(state, {
    type: 'event',
    event: {
      event: 'task_tool_started', seq: 6, task: 1, run_id: 'r-alpha', step: 1,
      call_id: 'a1', name: 'claude_code', arguments: '{}', at: baseAt + 40,
    },
  });
  state = tasksReducer(state, {
    type: 'event',
    event: {
      event: 'task_tool_started', seq: 7, task: 2, run_id: 'r-beta', step: 1,
      call_id: 'b1', name: 'shell', arguments: '{"command":"ls"}', at: baseAt + 50,
    },
  });
  // Task 1 enters blocking Claude Code approval; Task 2 has a non-blocking deferred approval:
  state = tasksReducer(state, {
    type: 'event',
    event: {
      event: 'task_tool_activity', seq: 8, task: 1, run_id: 'r-alpha', step: 1, call_id: 'a1',
      waiting_approval: true,
      context_tokens: 5000,
      activities: [
        { id: 'tu-1', kind: 'tool', name: 'Edit', summary: 'src/server.py', status: 'running', started_at: baseAt + 45 },
        { id: 'ap-1', kind: 'approval', name: 'Bash', summary: 'cargo test', status: 'waiting_approval', started_at: baseAt + 48 },
      ],
    },
  });
  state = tasksReducer(state, {
    type: 'event',
    event: {
      event: 'task_approval', seq: 9, task: 2, run_id: 'r-beta', waiting_approval: false, pending_approvals: 1,
    },
  });
  // Stale run_id event for Task 1 must be ignored:
  state = tasksReducer(state, {
    type: 'event',
    event: { event: 'task_finished', seq: 10, task: 1, run_id: 'old-run', at: baseAt + 60, outcome: 'cancelled' },
  });

  const alpha = state.tasks.find((t) => t.id === 1)!;
  const beta = state.tasks.find((t) => t.id === 2)!;
  expect(alpha.running).toBe(true);
  expect(alpha.active_run?.waiting_approval).toBe(true);
  expect(alpha.active_run?.pending_approvals).toBe(0);
  expect(alpha.active_run?.steps[0].tools.map((t) => t.name)).toEqual(['claude_code']);
  expect(alpha.active_run?.steps[0].tools[0].activities).toHaveLength(2);
  expect(alpha.active_run?.steps[0].tools[0].context_tokens).toBe(5000);

  expect(beta.running).toBe(true);
  expect(beta.active_run?.waiting_approval).toBe(false);
  expect(beta.active_run?.pending_approvals).toBe(1);
  expect(beta.active_run?.steps[0].tools.map((t) => t.name)).toEqual(['shell']);
});

it('keeps retrying tasks in the list and clears the retry when a new attempt starts', () => {
  const retry = { attempts: 2, max_attempts: 9, next_retry: baseAt + 60_000, status: 503, error: '上游服务错误' };
  let state = tasksReducer(initialTasksState, { type: 'snapshot', seq: 2, tasks: [makeTask(1)] });
  state = tasksReducer(state, {
    type: 'event',
    event: { event: 'task_finished', seq: 3, task: 1, at: baseAt, outcome: 'retrying', retry },
  });
  expect(state.tasks[0]).toMatchObject({ running: false, retry, has_history: true });

  state = tasksReducer(state, {
    type: 'event',
    event: {
      event: 'task_started', seq: 4, task: 1, run_id: 'next', origin: 'desktop',
      prompt: '检查服务', start: 'now', every_minutes: null, created: baseAt, next: baseAt,
      cancellable: true, started_at: retry.next_retry, pending_approvals: 0, resumed: true,
    },
  });
  expect(state.tasks[0].running).toBe(true);
  expect(state.tasks[0].retry).toBeUndefined();
  expect(state.tasks[0].active_run?.resumed).toBe(true);
});

let root: Root;
let container: HTMLDivElement;
let receive: (update: DesktopUpdate) => void;
let sequence: number;

function DesktopApp({ view }: { view: 'chat' | 'tasks' }) {
  const desktop = useDesktop();
  if (view === 'tasks') {
    return createElement(TasksScreen, {
      timezone: '+08:00',
      notify: vi.fn(),
      actions: null,
      tasksState: desktop.tasksState,
      tasksError: desktop.tasksError,
      tasksLoading: desktop.tasksLoading,
      refreshTasks: desktop.refreshTasks,
      ready: desktop.backend?.phase === 'ready',
    });
  }
  return createElement(ChatScreen, {
    ...desktop,
    timezone: '+08:00',
    menuButton: null,
    featureMenuOpen: false,
    sleepPending: false,
    canStop: false,
    stopping: false,
    onStopAll: vi.fn(),
    onStopTurn: vi.fn(),
    onTasks: vi.fn(),
    onMemory: vi.fn(),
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

it('streams live task steps and Claude Code sub-steps into ActivityRail and supports on-demand task_trace on chat task messages', async () => {
  const historyItems: HistoryItem[] = [
    { id: 10, at: baseAt, role: 'cortana', source: 'task', task: 3, task_reply_id: 99, text: '[Task #3] 巡检完成。' },
    { id: 11, at: baseAt + 1000, role: 'cortana', source: 'task', task: 4, text: '[Task #4] 旧重复任务结果。' },
  ];
  bridge.request.mockImplementation(async (method: string, params?: Record<string, unknown>) => {
    switch (method) {
      case 'state': return { ...initialConversation.activity, tasks_running: 1 };
      case 'history': return { items: historyItems, more: false };
      case 'prompts': return { prompts: [] };
      case 'tasks': return {
        seq: 5,
        tasks: [makeTask(7, {
          prompt: '修复服务配置',
          active_run: {
            run_id: 'run-7',
            started_at: baseAt,
            waiting_approval: false,
            pending_approvals: 0,
            steps: [{
              step: 1, status: 'running', started_at: baseAt + 10,
              tools: [{
                call_id: 'cc-1', name: 'claude_code', status: 'running', started_at: baseAt + 20,
                arguments: '{"title":"Fix server"}',
                context_tokens: 4800,
                activities: [
                  { id: 'tu-1', kind: 'tool', name: 'Edit', summary: 'src/server.py', status: 'running', started_at: baseAt + 30 },
                ],
              }],
            }],
          },
        })],
      };
      case 'task_trace':
        if (params?.id === 3 && params?.reply_id === 99) {
          return {
            trace: {
              status: 'ok',
              reply_id: 99,
              resumed: true,
              duration_ms: 1400,
              steps: [{
                step: 1, status: 'done', duration_ms: 1400,
                tools: [{ call_id: 'sh-1', name: 'shell', status: 'done', arguments: '{"command":"uptime"}', output: 'ok' }],
              }],
            },
          };
        }
        return { trace: { status: 'ok', ambiguous: true, runs: 2, steps: [] } };
      default: return {};
    }
  });

  await act(async () => root.render(createElement(DesktopApp, { view: 'chat' })));
  const railCard = container.querySelector('.activity-task[data-task-id="7"]')!;
  expect(railCard.textContent).toContain('任务 #7');
  expect(railCard.textContent).toContain('Edit src/server.py');
  expect(railCard.textContent).toContain('第 1 步 · 正在运行 claude_code');

  // Expand live steps inside ActivityRail and inspect Claude Code sub-step:
  await act(async () => railCard.querySelector<HTMLButtonElement>('.progress-toggle')!.click());
  expect(railCard.textContent).toContain('上下文 4,800 token');
  expect(railCard.textContent).toContain('src/server.py');

  // Live approval event flips ActivityRail card to 等待确认 immediately:
  await emit({
    event: 'task_tool_activity', seq: 6, task: 7, run_id: 'run-7', step: 1, call_id: 'cc-1',
    waiting_approval: true,
    activities: [
      { id: 'tu-1', kind: 'tool', name: 'Edit', summary: 'src/server.py', status: 'done', started_at: baseAt + 30, finished_at: baseAt + 50, duration_ms: 20 },
      { id: 'ap-1', kind: 'approval', name: 'Bash', summary: 'pytest', status: 'waiting_approval', started_at: baseAt + 60 },
    ],
  });
  expect(railCard.textContent).toContain('等待确认');
  expect(railCard.textContent).toContain('pytest');

  // Completed task #3 message loads exact trace by reply_id:
  const msg3 = container.querySelector('[id="history:10"]')!;
  await act(async () => msg3.querySelector<HTMLButtonElement>('.progress-toggle')!.click());
  expect(bridge.request).toHaveBeenCalledWith('task_trace', { id: 3, reply_id: 99 });
  expect(msg3.textContent).toContain('中断后继续');
  expect(msg3.textContent).toContain('shell');

  // Legacy repeating task #4 message without reply_id reports ambiguity honestly:
  const msg4 = container.querySelector('[id="history:11"]')!;
  await act(async () => msg4.querySelector<HTMLButtonElement>('.progress-toggle')!.click());
  expect(bridge.request).toHaveBeenCalledWith('task_trace', { id: 4, only_if_single: true });
  expect(msg4.textContent).toContain('无法唯一对应本次步骤');
});

it('renders expanded task substeps within the progress depth budget and shows deferred approvals', async () => {
  bridge.request.mockImplementation(async (method: string) => {
    switch (method) {
      case 'state': return { ...initialConversation.activity, tasks_running: 1 };
      case 'history': return { items: [], more: false };
      case 'prompts': return { prompts: [] };
      case 'tasks': return {
        seq: 3,
        tasks: [makeTask(9, {
          prompt: '后台批处理',
          active_run: {
            run_id: 'run-9',
            started_at: baseAt,
            waiting_approval: false,
            pending_approvals: 2,
            steps: [{
              step: 1, status: 'running', started_at: baseAt + 5,
              tools: [
                { call_id: 's1', name: 'shell', status: 'running', started_at: baseAt + 10, arguments: '{"command":"make"}' },
                { call_id: 'cc-1', name: 'claude_code', status: 'running', started_at: baseAt + 10, context_tokens: 5000,
                  activities: [{ id: 'edit', kind: 'tool', name: 'Edit', summary: 'src/server.py', status: 'running', started_at: baseAt + 20 }] },
              ],
            }],
          },
        })],
      };
      default: return {};
    }
  });

  await act(async () => root.render(createElement('main', { className: 'workspace' }, createElement(DesktopApp, { view: 'tasks' }))));
  const card = container.querySelector('.task-card[data-task-id="9"]')!;
  expect(card.querySelector('.badge')?.textContent).toBe('运行中');
  expect(card.textContent).toContain('有 2 项待确认审批，任务仍在后台继续执行');
  expect(card.textContent).toContain('第 1 步 · 正在运行 shell');
  expect(card.textContent).toContain('make');
  const progress = card.querySelector('.progress')!;
  const toggle = progress.querySelector<HTMLButtonElement>('.step-toggle')!;
  await act(async () => toggle.click());
  expect(progress.querySelector('.tool-activity-item')).toBeNull();
  await act(async () => toggle.click());
  expect(progress.querySelector('.tool-activity-summary')?.textContent).toBe('src/server.py');
  expect(progress.querySelector('.tool-activity-meta')?.textContent).toBe('上下文 5,000 token');
  const depth = (node: Element) => {
    let count = 1;
    for (let parent = node.parentElement; parent && parent !== container; parent = parent.parentElement) count++;
    return count;
  };
  expect(Math.max(...[...progress.querySelectorAll('*')].filter((node) => !node.closest('svg')).map(depth))).toBeLessThanOrEqual(9);
});

it('shows retry timing and the failure summary for a waiting task', async () => {
  const retry = { attempts: 2, max_attempts: 9, next_retry: baseAt + 60_000, status: 503, error: '上游服务错误' };
  bridge.request.mockImplementation(async (method: string) => method === 'tasks' ? {
    tasks: [
      makeTask(1, { running: false, retry }),
      makeTask(2, { running: false, pending_delivery: true, retry }),
      makeTask(3, { running: true, retry }),
    ],
  } : {});
  await act(async () => root.render(createElement(TasksScreen, { timezone: '+08:00', notify: vi.fn(), actions: null })));
  const retrying = container.querySelector('.task-card[data-task-id="1"]')!;
  expect(retrying.querySelector('.badge')?.textContent).toBe('等待重试');
  expect(retrying.querySelector('.task-time')?.textContent).toContain('下次重试');
  expect(retrying.querySelector('time')?.textContent).toBe(dateTime(retry.next_retry, '+08:00'));
  expect(retrying.textContent).toContain('第 2/9 次失败，等待重试：上游服务错误');
  const delivering = container.querySelector('.task-card[data-task-id="2"]')!;
  expect(delivering.querySelector('.badge')?.textContent).toBe('待投递');
  expect(delivering.textContent).not.toContain('下次重试');
  const running = container.querySelector('.task-card[data-task-id="3"]')!;
  expect(running.querySelector('.badge')?.textContent).toBe('运行中');
  expect(running.textContent).not.toContain('下次重试');
});

it('opens and closes ActivityRail from live task events without lagging on activity ticks or wiping cards on transient refresh errors', async () => {
  vi.useFakeTimers();
  let failTasks = false;
  bridge.request.mockImplementation(async (method: string) => {
    switch (method) {
      case 'state': return { ...initialConversation.activity, tasks_running: 0 };
      case 'history': return { items: [], more: false };
      case 'prompts': return { prompts: [] };
      case 'tasks':
        if (failTasks) throw new Error('temporary rpc failure');
        return { seq: 1, tasks: [] };
      default: return {};
    }
  });
  const taskRequests = () => bridge.request.mock.calls.filter(([method]) => method === 'tasks');

  await act(async () => root.render(createElement(DesktopApp, { view: 'chat' })));
  expect(container.querySelector('.activity-rail')).toBeNull();
  expect(taskRequests()).toHaveLength(0);

  // Fast task starts while chat.activity.tasks_running is STILL 0:
  failTasks = true;
  await emit(
    {
      event: 'task_started', seq: 2, task: 12, run_id: 'r12', origin: 'desktop',
      prompt: '检查状态', start: 'now', every_minutes: null, created: baseAt, next: baseAt,
      cancellable: true, started_at: baseAt, pending_approvals: 0,
    },
    { event: 'task_step_started', seq: 3, task: 12, run_id: 'r12', step: 1, at: baseAt + 10 },
    {
      event: 'task_tool_started', seq: 4, task: 12, run_id: 'r12', step: 1,
      call_id: 't1', name: 'claude_code', summary: 'session-a', at: baseAt + 20,
    },
    {
      event: 'task_tool_activity', seq: 5, task: 12, run_id: 'r12', step: 1, call_id: 't1',
      waiting_approval: false,
      activities: [
        { id: 'note-1', kind: 'note', name: 'Claude Code', summary: 'Claude Code 正在继续处理', status: 'done', started_at: baseAt + 25, finished_at: baseAt + 25, duration_ms: 0 },
        { id: 'tu-denied', kind: 'tool', name: 'Bash', summary: 'curl', status: 'denied', started_at: baseAt + 30, finished_at: baseAt + 35, duration_ms: 5, is_error: true },
      ],
    },
    // Context-tokens-only update omits `activities`, must preserve existing sub-activities:
    {
      event: 'task_tool_activity', seq: 6, task: 12, run_id: 'r12', step: 1, call_id: 't1',
      waiting_approval: false, context_tokens: 3200,
    },
  );

  // Even though `tasks` RPC failed, the live card MUST remain visible (not cleared by transient error):
  const railCard = container.querySelector('.activity-task[data-task-id="12"]')!;
  expect(railCard).not.toBeNull();
  expect(railCard.querySelector('.activity-task-monitor')).not.toBeNull();
  expect(railCard.querySelector('.progress')).toBeNull();
  expect(railCard.querySelectorAll('.activity-duration')).toHaveLength(1);

  // Expand to check note (no "完成 0ms"), denied status ("已拒绝"), summary, and preserved context_tokens:
  await act(async () => railCard.querySelector<HTMLButtonElement>('.progress-toggle')!.click());
  const noteItem = railCard.querySelector('.tool-activity-item[data-kind="note"]')!;
  expect(noteItem.textContent).toBe('Claude Code 正在继续处理');
  expect(noteItem.textContent).not.toContain('完成');
  expect(noteItem.textContent).not.toContain('0ms');
  const deniedItem = railCard.querySelector('.tool-activity-item[data-status="denied"]')!;
  expect(deniedItem.textContent).toContain('已拒绝');
  expect(railCard.textContent).toContain('上下文 3,200 token');
  expect(railCard.textContent).toContain('session-a');

  // Recover `tasks` RPC at seq 6 -> stops 10s polling once loaded && !tasksError:
  failTasks = false;
  bridge.request.mockImplementation(async (method: string) => {
    if (method === 'tasks') {
      return {
        seq: 6,
        tasks: [makeTask(12, {
          active_run: {
            run_id: 'r12', started_at: baseAt, waiting_approval: false, pending_approvals: 0,
            steps: [{
              step: 1, status: 'running', started_at: baseAt + 10,
              tools: [{ call_id: 't1', name: 'claude_code', summary: 'session-a', status: 'running', started_at: baseAt + 20 }],
            }],
          },
        })],
      };
    }
    return {};
  });
  await act(async () => vi.advanceTimersByTimeAsync(10_000));
  const countAfterRecovery = taskRequests().length;
  await act(async () => vi.advanceTimersByTimeAsync(30_000));
  expect(taskRequests()).toHaveLength(countAfterRecovery);

  // Model step finishes and delivery starts -> shows 正在投递结果 / 投递中 instead of 正在思考:
  await emit(
    { event: 'task_tool_finished', seq: 7, task: 12, run_id: 'r12', step: 1, call_id: 't1', name: 'claude_code', is_error: false, at: baseAt + 50, duration_ms: 30 },
    { event: 'task_step_finished', seq: 8, task: 12, run_id: 'r12', step: 1, at: baseAt + 60, duration_ms: 50, status: 'done' },
    { event: 'task_phase', seq: 9, task: 12, run_id: 'r12', phase: 'delivering', at: baseAt + 65 },
  );
  expect(container.querySelector('.activity-task[data-task-id="12"]')?.textContent).toContain('投递中');
  expect(container.querySelector('.activity-task[data-task-id="12"]')?.textContent).toContain('正在投递结果');

  // Even if stale `activity` still reports tasks_running: 1, task_finished immediately closes ActivityRail (no empty flash):
  await emit(
    { event: 'activity', ...initialConversation.activity, tasks_running: 1 },
    { event: 'task_finished', seq: 10, task: 12, run_id: 'r12', at: baseAt + 80, outcome: 'completed' },
  );
  expect(container.querySelector('.activity-rail')).toBeNull();
  vi.useRealTimers();
});

it('closes still-running sub-activities on task_tool_finished (both explicit and fallback) and deduplicates 1-step usage', async () => {
  let state = tasksReducer(initialTasksState, {
    type: 'snapshot',
    seq: 1,
    tasks: [makeTask(15, {
      active_run: {
        run_id: 'r15',
        started_at: baseAt,
        waiting_approval: false,
        pending_approvals: 0,
        steps: [{
          step: 1,
          status: 'running',
          started_at: baseAt + 5,
          tools: [{
            call_id: 'cc-crash',
            name: 'claude_code',
            status: 'running',
            started_at: baseAt + 10,
            activities: [
              { id: 'tu-1', kind: 'tool', name: 'Bash', summary: 'pytest', status: 'running', started_at: baseAt + 15 },
              { id: 'tu-2', kind: 'approval', name: 'Write', summary: '/tmp/x', status: 'waiting_approval', started_at: baseAt + 20 },
            ],
          }],
        }],
      },
    })],
  });

  // Explicit closed activities pushed from backend on task_tool_finished:
  const withBackendActivities = tasksReducer(state, {
    type: 'event',
    event: {
      event: 'task_tool_finished',
      seq: 2,
      task: 15,
      run_id: 'r15',
      step: 1,
      call_id: 'cc-crash',
      name: 'claude_code',
      is_error: true,
      at: baseAt + 100,
      duration_ms: 90,
      activities: [
        { id: 'tu-1', kind: 'tool', name: 'Bash', summary: 'pytest', status: 'error', is_error: true, started_at: baseAt + 15, finished_at: baseAt + 100, duration_ms: 85 },
        { id: 'tu-2', kind: 'approval', name: 'Write', summary: '/tmp/x', status: 'interrupted', started_at: baseAt + 20, finished_at: baseAt + 100, duration_ms: 80 },
      ],
    },
  });
  expect(withBackendActivities.tasks[0].active_run?.steps[0].tools[0].activities?.map((a) => a.status))
    .toEqual(['error', 'interrupted']);

  // Defensive fallback when task_tool_finished omits activities:
  const withFallback = tasksReducer(state, {
    type: 'event',
    event: {
      event: 'task_tool_finished',
      seq: 2,
      task: 15,
      run_id: 'r15',
      step: 1,
      call_id: 'cc-crash',
      name: 'claude_code',
      is_error: true,
      at: baseAt + 100,
      duration_ms: 90,
    },
  });
  expect(withFallback.tasks[0].active_run?.steps[0].tools[0].activities?.map((a) => a.status))
    .toEqual(['error', 'interrupted']);

  // Single-step trace shows usage once in toolbar and does not repeat identical usage in step-facts:
  bridge.request.mockImplementation(async (method: string) => {
    switch (method) {
      case 'state': return { ...initialConversation.activity, tasks_running: 1 };
      case 'history': return { items: [], more: false };
      case 'prompts': return { prompts: [] };
      case 'tasks': return {
        seq: 2,
        tasks: [makeTask(16, {
          prompt: '单步统计检查',
          active_run: {
            run_id: 'r16',
            started_at: baseAt,
            waiting_approval: false,
            pending_approvals: 0,
            usage: { input_tokens: 140, output_tokens: 32 },
            steps: [{
              step: 1,
              status: 'running',
              started_at: baseAt + 10,
              llm_duration_ms: 12,
              usage: { input_tokens: 140, output_tokens: 32 },
              tools: [{ call_id: 't1', name: 'shell', summary: 'cargo test', status: 'running', started_at: baseAt + 20 }],
            }],
          },
        })],
      };
      default: return {};
    }
  });
  await act(async () => root.render(createElement(DesktopApp, { view: 'tasks' })));
  const card = container.querySelector('.task-card[data-task-id="16"]')!;
  expect(card.querySelector('.progress-toolbar')?.textContent).toContain('输入 140 · 输出 32');
  expect(card.querySelector('.step-facts')?.textContent).not.toContain('输入 140');
});

it('renders dedicated ActivityTaskCard for crowded recall+sub-activity tasks and summaryless tasks without nested progress', async () => {
  const ultraLongFile = '/workspace/synthetic/cortana-ui/packages/desktop/src/renderer/components/deep/nested/activity_task_monitor_card.tsx';
  bridge.request.mockImplementation(async (method: string) => {
    switch (method) {
      case 'state': return { ...initialConversation.activity, tasks_running: 3 };
      case 'history': return { items: [], more: false };
      case 'prompts': return { prompts: [] };
      case 'tasks': return {
        seq: 4,
        tasks: [
          makeTask(87, {
            origin: 'desktop',
            start: 'now',
            prompt: '复核桌面后台监控长路径卡片布局，保持单总计时与完整文件名可读性',
            active_run: {
              run_id: 'r87',
              started_at: baseAt - 411_000,
              resumed: true,
              waiting_approval: false,
              pending_approvals: 0,
              steps: [
                {
                  step: 1,
                  status: 'done',
                  started_at: baseAt - 410_000,
                  finished_at: baseAt - 405_000,
                  duration_ms: 5000,
                  tools: [{
                    call_id: 'mem-87',
                    name: 'memory_search',
                    summary: '任务卡片层次',
                    output: '/memories/ui/task-card.md\n  保持单总计时与完整文件名',
                    status: 'done',
                  }],
                },
                {
                  step: 4,
                  status: 'running',
                  started_at: baseAt - 60_000,
                  tools: [{
                    call_id: 'cc-4',
                    name: 'claude_code',
                    summary: '/workspace/synthetic/cortana-ui/packages/desktop',
                    context_tokens: 24_600,
                    status: 'running',
                    activities: [{
                      id: 'act-edit-87',
                      kind: 'tool',
                      name: 'Edit',
                      summary: ultraLongFile,
                      status: 'running',
                      started_at: baseAt - 12_000,
                    }],
                  }],
                },
              ],
            },
          }),
          makeTask(88, {
            start: 'at',
            prompt: '检查线上构建告警并生成修复补丁草稿，完成后在桌面回报关键变更与验证输出',
            active_run: {
              run_id: 'r88',
              started_at: baseAt,
              waiting_approval: false,
              pending_approvals: 2,
              steps: [
                {
                  step: 1,
                  status: 'done',
                  started_at: baseAt + 5,
                  finished_at: baseAt + 25,
                  duration_ms: 20,
                  tools: [{
                    call_id: 'mem-1',
                    name: 'memory_search',
                    summary: '构建告警',
                    output: '/memories/ops/build.md\n  1. 检查构建缓存',
                    status: 'done',
                  }],
                },
                {
                  step: 14,
                  status: 'running',
                  started_at: baseAt + 40,
                  tools: [{
                    call_id: 'cc-14',
                    name: 'claude_code',
                    summary: '/Users/demo/workspace/packages/backend/services/api',
                    status: 'running',
                    activities: [{
                      id: 'act-bash',
                      kind: 'approval',
                      name: 'Bash',
                      summary: 'npm test -- tests/tasks.test.ts',
                      status: 'waiting_approval',
                      started_at: baseAt + 50,
                    }],
                  }],
                },
              ],
            },
          }),
          makeTask(89, {
            prompt: '无摘要后台检查',
            active_run: {
              run_id: 'r89',
              started_at: baseAt + 10,
              waiting_approval: false,
              pending_approvals: 0,
              steps: [{
                step: 1,
                status: 'running',
                started_at: baseAt + 15,
                tools: [{ call_id: 'sh-1', name: 'shell', status: 'running', started_at: baseAt + 20 }],
              }],
            },
          }),
        ],
      };
      default: return {};
    }
  });

  await act(async () => root.render(createElement(DesktopApp, { view: 'chat' })));

  // Task #87: task.png-style card (桌面 · 后台, single timer, 中断后继续 + 已回忆, 第 4 步 claude_code, Edit ultra-long path preserving full filename):
  const refCard = container.querySelector('.activity-task[data-task-id="87"]')!;
  expect(refCard).not.toBeNull();
  expect(refCard.querySelector('.activity-task-head .meta')?.textContent).toBe('桌面 · 后台');
  expect(refCard.querySelectorAll('.activity-duration')).toHaveLength(1);
  const badgeTexts = [...refCard.querySelectorAll('.activity-task-badges > *')].map((el) => el.textContent);
  expect(badgeTexts).toEqual(['中断后继续', '已回忆']);
  expect(refCard.querySelector('.activity-task-state')?.textContent).toBe('第 4 步 · 正在运行 claude_code');
  expect(refCard.querySelector('.activity-state-tool')?.textContent).toBe('claude_code');
  const refSub = refCard.querySelector('.activity-task-sub')!;
  expect(refSub.getAttribute('title')).toBe(`Edit ${ultraLongFile}`);
  expect(refSub.querySelector('.activity-sub-tool')?.textContent).toBe('Edit');
  expect(refSub.querySelector('.activity-sub-target')?.textContent).toContain('activity_task_monitor_card.tsx');

  await act(async () => refCard.querySelector<HTMLButtonElement>('.activity-task-toggle')!.click());
  expect(refCard.querySelector('.activity-task-sub')).toBeNull();
  expect(refCard.querySelectorAll('.activity-duration')).toHaveLength(1);
  expect(refCard.querySelector('.tool-activity-summary')?.textContent).toContain('activity_task_monitor_card.tsx');

  // Task #88: Step 14 claude_code + waiting_approval Bash sub-activity structured onto separate tool/status and command target rows:
  const crowded = container.querySelector('.activity-task[data-task-id="88"]')!;
  expect(crowded).not.toBeNull();
  expect(crowded.querySelector('.progress')).toBeNull();
  expect(crowded.querySelectorAll('.activity-duration')).toHaveLength(1);
  expect(crowded.querySelector('.activity-task-state')?.textContent).toBe('第 14 步 · 正在运行 claude_code');
  const sub = crowded.querySelector('.activity-task-sub')!;
  expect(sub.getAttribute('title')).toBe('等待确认 Bash npm test -- tests/tasks.test.ts');
  expect(sub.querySelector('.activity-sub-tool')?.textContent).toBe('Bash');
  expect(sub.querySelector('.activity-sub-state')?.textContent).toBe('等待确认');
  expect(sub.querySelector('.activity-sub-target')?.textContent).toBe('npm test -- tests/tasks.test.ts');

  await act(async () => crowded.querySelector<HTMLButtonElement>('.activity-task-toggle')!.click());
  expect(crowded.querySelector('.activity-task-sub')).toBeNull();
  expect(crowded.querySelectorAll('.activity-step-head')).toHaveLength(2);
  expect(crowded.querySelector('.tool-activity-summary')?.textContent).toBe('npm test -- tests/tasks.test.ts');

  // Summaryless real task card: no empty badges row and no orphan sub line:
  const plain = container.querySelector('.activity-task[data-task-id="89"]')!;
  expect(plain.querySelector('.activity-task-badges')).toBeNull();
  expect(plain.querySelector('.activity-task-sub')).toBeNull();
  expect(plain.querySelector('.activity-task-state')?.textContent).toBe('第 1 步 · 正在运行 shell');
});