import type {
  StepToolTrace, StepTrace, Task, TaskActiveRun, TaskProtocolEvent, TokenUsage, ToolActivity,
} from '../shared/protocol.js';

const MAX_BUFFERED_EVENTS = 500;

export interface TasksState {
  loaded: boolean;
  liveTracked: boolean;
  seq: number;
  tasks: Task[];
  buffered: TaskProtocolEvent[];
}

export const initialTasksState: TasksState = {
  loaded: false,
  liveTracked: false,
  seq: 0,
  tasks: [],
  buffered: [],
};

export function runningTaskCount(tasksState: TasksState | undefined, fallback: number): number {
  if (!tasksState) return fallback;
  const live = tasksState.tasks.filter((task) => task.running).length;
  if (!tasksState.liveTracked) return fallback;
  return tasksState.loaded ? live : Math.max(fallback, live);
}

export type TasksAction =
  | { type: 'reset' }
  | { type: 'snapshot'; seq?: number; tasks: Task[] }
  | { type: 'event'; event: TaskProtocolEvent }
  | { type: 'disconnect' };

function elapsed(start: number | undefined, end: number) {
  return start !== undefined && end >= start ? end - start : undefined;
}

function closeRunningActivities(
  activities: ToolActivity[] | undefined,
  at: number,
  terminalStatus: 'done' | 'error' | 'interrupted',
  isError: boolean,
): ToolActivity[] | undefined {
  if (!activities?.length) return activities;
  let changed = false;
  const next = activities.map((item) => {
    if (item.status === 'running') {
      changed = true;
      return {
        ...item,
        status: terminalStatus,
        is_error: isError,
        finished_at: at,
        duration_ms: elapsed(item.started_at, at),
      };
    }
    if (item.status === 'waiting_approval') {
      changed = true;
      return {
        ...item,
        status: 'interrupted' as const,
        is_error: false,
        finished_at: at,
        duration_ms: elapsed(item.started_at, at),
      };
    }
    return item;
  });
  return changed ? next : activities;
}

function interruptTools(tools: StepToolTrace[], at: number): StepToolTrace[] {
  return tools.map((tool) => tool.status === 'running' ? {
    ...tool,
    status: 'interrupted',
    is_error: true,
    finished_at: at,
    duration_ms: elapsed(tool.started_at, at),
    activities: closeRunningActivities(tool.activities, at, 'interrupted', false),
  } : tool);
}

function totalUsage(steps: StepTrace[]): TokenUsage | undefined {
  let input = 0;
  let output = 0;
  let has = false;
  for (const step of steps) {
    if (!step.usage) continue;
    input += step.usage.input_tokens;
    output += step.usage.output_tokens;
    has = true;
  }
  return has ? { input_tokens: input, output_tokens: output } : undefined;
}

function withStep(
  run: TaskActiveRun,
  stepNumber: number,
  startedAt: number | undefined,
  update: (step: StepTrace) => StepTrace,
): TaskActiveRun {
  const index = run.steps.findIndex((entry) => entry.step === stepNumber);
  const steps = run.steps.slice();
  if (index >= 0) {
    steps[index] = update(steps[index]);
  } else {
    steps.push(update({ step: stepNumber, started_at: startedAt, status: 'running', tools: [] }));
    steps.sort((a, b) => a.step - b.step);
  }
  return { ...run, steps, usage: totalUsage(steps) ?? run.usage };
}

function updateActiveRun(
  state: TasksState,
  taskId: number,
  runId: string | null | undefined,
  update: (run: TaskActiveRun) => TaskActiveRun,
): TasksState {
  const index = state.tasks.findIndex((task) => task.id === taskId);
  if (index < 0) return state;
  const task = state.tasks[index];
  if (!task.active_run) return state;
  if (task.active_run.run_id && runId && task.active_run.run_id !== runId) return state;
  const baseRun = !task.active_run.run_id && runId
    ? { ...task.active_run, run_id: runId }
    : task.active_run;
  const tasks = state.tasks.slice();
  tasks[index] = { ...task, running: true, active_run: update(baseRun) };
  return { ...state, tasks };
}

function applyTaskEvent(state: TasksState, event: TaskProtocolEvent): TasksState {
  switch (event.event) {
    case 'task_started': {
      const existing = state.tasks.find((task) => task.id === event.task);
      const nextTask: Task = {
        id: event.task,
        origin: event.origin,
        prompt: event.prompt,
        start: event.start,
        every_minutes: event.every_minutes,
        created: event.created,
        next: event.next,
        running: true,
        cancellable: event.cancellable,
        pending_delivery: existing?.pending_delivery ?? false,
        has_history: true,
        active_run: {
          run_id: event.run_id ?? null,
          started_at: event.started_at,
          resumed: event.resumed,
          waiting_approval: false,
          pending_approvals: event.pending_approvals,
          steps: [],
        },
      };
      const tasks = existing
        ? state.tasks.map((task) => task.id === event.task ? nextTask : task)
        : [...state.tasks, nextTask];
      return { ...state, tasks };
    }
    case 'task_step_started':
      return updateActiveRun(state, event.task, event.run_id, (run) => {
        const closed: TaskActiveRun = {
          ...run,
          delivering: false,
          steps: run.steps.map((step) => step.step < event.step && step.status === 'running'
            ? {
              ...step,
              status: 'done',
              finished_at: event.at,
              duration_ms: elapsed(step.started_at, event.at),
              tools: interruptTools(step.tools, event.at),
            }
            : step),
        };
        return withStep(closed, event.step, event.at, (step) => ({
          ...step,
          status: 'running',
          started_at: event.at,
          compacted: event.compacted || step.compacted,
        }));
      });
    case 'task_step_updated':
      return updateActiveRun(state, event.task, event.run_id, (run) =>
        withStep(run, event.step, undefined, (step) => ({
          ...step,
          llm_duration_ms: event.llm_duration_ms ?? step.llm_duration_ms,
          usage: event.usage ?? step.usage,
          reasoning: event.reasoning ?? step.reasoning,
          note: event.note ?? step.note,
        })));
    case 'task_step_finished':
      return updateActiveRun(state, event.task, event.run_id, (run) =>
        withStep(run, event.step, event.at - event.duration_ms, (step) => ({
          ...step,
          status: event.status,
          finished_at: event.at,
          duration_ms: event.duration_ms,
          llm_duration_ms: event.llm_duration_ms ?? step.llm_duration_ms,
          usage: event.usage ?? step.usage,
          error: event.error ?? step.error,
          tools: interruptTools(step.tools, event.at),
        })));
    case 'task_tool_started':
      return updateActiveRun(state, event.task, event.run_id, (run) =>
        withStep(run, event.step, event.at, (step) => {
          const tool: StepToolTrace = {
            call_id: event.call_id,
            name: event.name,
            summary: event.summary,
            status: 'running',
            started_at: event.at,
            arguments: event.arguments,
            arguments_truncated: event.arguments_truncated,
          };
          const index = step.tools.findIndex((item) => item.call_id === event.call_id);
          const tools = step.tools.slice();
          if (index >= 0) tools[index] = { ...tools[index], ...tool };
          else tools.push(tool);
          return { ...step, tools };
        }));
    case 'task_tool_finished':
      return updateActiveRun(state, event.task, event.run_id, (run) => {
        const targetStep = event.step
          ?? run.steps.findLast((step) => step.tools.some((tool) => tool.call_id === event.call_id))?.step
          ?? run.steps.at(-1)?.step
          ?? 1;
        return withStep(run, targetStep, undefined, (step) => {
          const index = step.tools.findLastIndex((tool) => tool.call_id === event.call_id);
          const existing = index >= 0 ? step.tools[index] : undefined;
          const duration = event.duration_ms ?? elapsed(existing?.started_at, event.at);
          const finished: StepToolTrace = {
            ...existing,
            call_id: event.call_id,
            name: event.name,
            summary: event.summary ?? existing?.summary,
            status: event.is_error ? 'error' : 'done',
            is_error: event.is_error,
            output: event.output,
            output_truncated: event.output_truncated,
            activities: event.activities ?? closeRunningActivities(
              existing?.activities,
              event.at,
              event.is_error ? 'error' : 'done',
              event.is_error,
            ),
            started_at: existing?.started_at ?? (duration === undefined ? undefined : event.at - duration),
            finished_at: event.at,
            duration_ms: duration,
          };
          const tools = step.tools.slice();
          if (index >= 0) tools[index] = finished;
          else tools.push(finished);
          return { ...step, tools };
        });
      });
    case 'task_tool_activity':
      return updateActiveRun(state, event.task, event.run_id, (run) => {
        const updated = withStep(run, event.step, undefined, (step) => {
          const index = step.tools.findLastIndex((tool) => tool.call_id === event.call_id);
          if (index < 0) return step;
          const tools = step.tools.slice();
          tools[index] = {
            ...tools[index],
            activities: event.activities ?? tools[index].activities,
            session_id: event.session_id ?? tools[index].session_id,
            context_tokens: event.context_tokens ?? tools[index].context_tokens,
          };
          return { ...step, tools };
        });
        return { ...updated, waiting_approval: event.waiting_approval };
      });
    case 'task_phase':
      return updateActiveRun(state, event.task, event.run_id, (run) => ({
        ...run,
        delivering: event.phase === 'delivering',
      }));
    case 'task_approval':
      return updateActiveRun(state, event.task, event.run_id, (run) => ({
        ...run,
        waiting_approval: event.waiting_approval,
        pending_approvals: event.pending_approvals,
      }));
    case 'task_finished': {
      const index = state.tasks.findIndex((task) => task.id === event.task);
      if (index < 0) return state;
      const task = state.tasks[index];
      if (task.active_run?.run_id && event.run_id && task.active_run.run_id !== event.run_id) {
        return state;
      }
      const tasks = state.tasks.slice();
      tasks[index] = {
        ...task, running: false, has_history: true, active_run: undefined, retry: event.retry ?? undefined,
      };
      return { ...state, tasks };
    }
  }
}

export function tasksReducer(state: TasksState, action: TasksAction): TasksState {
  switch (action.type) {
    case 'reset':
      return initialTasksState;
    case 'snapshot': {
      const seq = action.seq ?? 0;
      const liveTracked = state.liveTracked || action.seq !== undefined;
      if (state.loaded && seq < state.seq) return state;
      let next: TasksState = {
        loaded: true,
        liveTracked,
        seq,
        tasks: action.tasks,
        buffered: [],
      };
      if (!state.loaded && state.buffered.length > 0) {
        for (const event of state.buffered) {
          if (event.seq > next.seq) {
            next = { ...applyTaskEvent(next, event), seq: event.seq };
          }
        }
      }
      return next;
    }
    case 'event': {
      if (!state.loaded) {
        const buffered = state.buffered.length >= MAX_BUFFERED_EVENTS
          ? [...state.buffered.slice(-(MAX_BUFFERED_EVENTS - 1)), action.event]
          : [...state.buffered, action.event];
        if (action.event.seq <= state.seq) return { ...state, liveTracked: true, buffered };
        return { ...applyTaskEvent(state, action.event), liveTracked: true, seq: action.event.seq, buffered };
      }
      if (action.event.seq <= state.seq) return state;
      return { ...applyTaskEvent(state, action.event), liveTracked: true, seq: action.event.seq };
    }
    case 'disconnect':
      return {
        ...state,
        tasks: state.tasks.map((task) => task.running ? { ...task, running: false, active_run: undefined } : task),
      };
  }
}
