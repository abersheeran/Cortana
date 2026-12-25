import { turnKey } from '../shared/protocol.js';
import type { Activity, HistoryItem, OwnerMessage, Prompt, ProtocolEvent, PublicAttachment, ReplyReference, Result, StepTrace, StepToolTrace } from '../shared/protocol.js';

export type TurnEndState = Exclude<Turn['state'], 'running'>;

export type ChatItem =
  | { type: 'owner'; key: string; id: string; at: number; text: string; attachments?: PublicAttachment[];
    historyId?: number; replyTo?: ReplyReference; interjectedTurn?: string;
    state: 'queued' | 'started' | 'interjected' | 'cancelled' | 'failed'; error?: string }
  | { type: 'turn'; key: string; id: string; at: number; text: string; textStep?: number; steps: StepTrace[];
      historyId?: number; segment?: 'progress'; claimedUpToStep?: number;
      state: 'running' | 'done' | 'cancelled' | 'interrupted' | 'error'; finishedAt?: number; error?: string }
  | { type: 'message'; key: string; at: number; message: OwnerMessage;
      steps?: StepTrace[]; startedAt?: number; finishedAt?: number;
      state?: Turn['state']; error?: string; claimedUpToStep?: number }
  | { type: 'prompt'; key: string; id: string; at: number };

export type Turn = Extract<ChatItem, { type: 'turn' }>;
export type MessageEntry = Extract<ChatItem, { type: 'message' }>;
export type Owner = Extract<ChatItem, { type: 'owner' }>;
export type PromptCard = Prompt & { open: boolean; abandoned?: boolean };
export type HistoryPage = Result<'history'>;

export interface Conversation {
  history?: HistoryPage;
  items: ChatItem[];
  prompts: Record<string, PromptCard>;
  activity: Activity;
  lastActivity: number;
}

export const initialConversation: Conversation = {
  items: [], prompts: {},
  activity: { busy: false, queued: 0, sleeping: false, tasks_running: 0, turns: [] },
  lastActivity: 0,
};

/** Exclude persisted replies that have already arrived through the event stream. */
export function visibleHistory(history: HistoryPage | undefined, items: ChatItem[]) {
  const saved = history?.items ?? [];
  if (!items.length || !saved.length) return saved;
  const ids = new Set<number>();
  const legacy = new Set<string>();
  const segmentedTurns = new Set<string>();
  const ownerIds = new Map<string, number>();
  const turnEndIds = new Map<string, number>();
  for (const item of items) {
    if (item.type === 'prompt') continue;
    if (item.type === 'owner' && item.historyId != null && item.state !== 'interjected') {
      ownerIds.set(item.id, item.historyId);
    }
    if (item.type === 'turn') {
      if (item.segment === 'progress') segmentedTurns.add(item.id);
      else if (item.historyId != null) turnEndIds.set(item.id, item.historyId);
    }
    const id = item.type === 'message' ? item.message.history_id : item.historyId;
    if (id != null) {
      if (id >= saved[0].id && id <= saved[saved.length - 1].id) ids.add(id);
    }
    else if (item.type === 'message') legacy.add(JSON.stringify([item.at, item.message.kind, item.message.text]));
  }
  const progressRanges: [number, number][] = [];
  for (const turnId of segmentedTurns) {
    const start = ownerIds.get(turnId);
    if (start !== undefined) progressRanges.push([start, turnEndIds.get(turnId) ?? Infinity]);
  }
  if (!ids.size && !legacy.size && !progressRanges.length) return saved;
  const shown = saved.filter((item) => !ids.has(item.id) &&
    !(item.source === 'progress' && progressRanges.some(([start, end]) => item.id > start && item.id < end)) &&
    (!item.source || !legacy.size || !legacy.has(JSON.stringify([item.at, item.source, item.text]))));
  return shown.length === saved.length ? saved : shown;
}

/** Old task replies carry the task number in a text prefix instead of a separate field. */
export function taskResultText(text: string, task?: number | null) {
  const prefix = /^\[Task #(\d+)\]\s*/.exec(text);
  return { body: prefix ? text.slice(prefix[0].length) : text, taskId: task ?? (prefix ? Number(prefix[1]) : null) };
}

/** Links refer only to task deliveries already visible on the desktop timeline. */
export function recentResults(chat: Conversation) {
  const results: { key: string; at: number; body: string; taskId: number | null }[] = [];
  const max = 5;
  for (let i = chat.items.length - 1; i >= 0 && results.length < max; i--) {
    const item = chat.items[i];
    if (item.type === 'message' && item.message.kind === 'task') {
      results.push({ key: item.key, at: item.at, ...taskResultText(item.message.text, item.message.task) });
    }
  }
  if (results.length === max) return results;
  const history = visibleHistory(chat.history, chat.items);
  for (let i = history.length - 1; i >= 0 && results.length < max; i--) {
    const item = history[i];
    if (item.source === 'task' && item.role === 'cortana') {
      results.push({ key: 'history:' + item.id, at: item.at, ...taskResultText(item.text, item.task) });
    }
  }
  return results;
}

export type ChatAction =
  | { type: 'reset' }
  | { type: 'enqueue'; id: string; text: string; at: number; attachments?: PublicAttachment[]; replyTo?: ReplyReference }
  | { type: 'attachments_saved'; id: string; attachments: PublicAttachment[] }
  | { type: 'rejected'; id: string; error: string }
  | { type: 'event'; event: ProtocolEvent; sequence: number; at: number }
  | { type: 'history'; items: HistoryItem[]; more: boolean }
  | { type: 'prompts'; prompts: Prompt[]; at: number }
  | { type: 'state'; activity: Activity; since: number; at: number }
  | { type: 'disconnect'; at: number };

export const ownerKey = (id: string) => 'owner:' + id;
export const promptKey = (id: string) => 'prompt:' + id;

export function turnStartedAt(turn: Turn) {
  return Math.min(turn.at, turn.steps[0]?.started_at ?? turn.at);
}

function withOwner(items: ChatItem[], id: string, patch: Partial<Owner>) {
  const key = ownerKey(id);
  return items.map((item) => item.type === 'owner' && item.key === key ? { ...item, ...patch } : item);
}

function newTurn(id: string, at: number): Turn {
  return { type: 'turn', key: turnKey(id), id, at, text: '', steps: [], state: 'running' };
}

function isEmptyClaimedTurn(turn: Turn): boolean {
  return turn.claimedUpToStep !== undefined && turn.steps.length === 0 && !turn.text && !turn.error;
}

function withActiveTurn(state: Conversation, id: string, at: number, update: (turn: Turn) => Turn): Conversation {
  const index = state.items.findIndex((item) => item.key === turnKey(id));
  const turn = state.items[index];
  if (!turn) return { ...state, items: [...state.items, update(newTurn(id, at))] };
  if (turn.type !== 'turn' || turn.state !== 'running') return state;
  const wasEmptyClaimed = isEmptyClaimedTurn(turn);
  const next = update(wasEmptyClaimed ? { ...turn, at: Math.max(turn.at, at) } : turn);
  const items = state.items.slice();
  if (wasEmptyClaimed && !isEmptyClaimedTurn(next) && index < items.length - 1) {
    items.splice(index, 1);
    items.push(next);
  } else {
    items[index] = next;
  }
  return { ...state, items };
}

function withActivity(state: Conversation, activity: Activity, sequence: number, at: number): Conversation {
  // A renderer reload can miss turn_started for turns that are still running.
  const missing = activity.turns.filter((turn) => !state.items.some((item) => item.key === turnKey(turn)));
  const items = missing.length ? [...state.items, ...missing.map((turn) => newTurn(turn, at))] : state.items;
  return { ...state, activity, lastActivity: sequence, items };
}

function withPrompt(state: Conversation, prompt: PromptCard, at: number) {
  const id = prompt.prompt_id;
  const items = Object.hasOwn(state.prompts, id) ? state.items
    : [...state.items, { type: 'prompt' as const, key: promptKey(id), id, at }];
  return { ...state, items, prompts: { ...state.prompts, [id]: prompt } };
}

function updateStepList(
  current: StepTrace[],
  number: number | undefined,
  startedAt: number | undefined,
  update: (step: StepTrace) => StepTrace,
): StepTrace[] {
  const step = number ?? current.at(-1)?.step ?? 1;
  const index = current.findIndex((entry) => entry.step === step);
  const steps = current.slice();
  if (index >= 0) steps[index] = update(steps[index]);
  else {
    steps.push(update({ step, started_at: startedAt, status: 'running', tools: [] }));
    steps.sort((a, b) => a.step - b.step);
  }
  return steps;
}

function withStep(turn: Turn, number: number | undefined, startedAt: number | undefined, update: (step: StepTrace) => StepTrace): Turn {
  return { ...turn, steps: updateStepList(turn.steps, number, startedAt, update) };
}

function elapsed(start: number | undefined, end: number) {
  return start !== undefined && end >= start ? end - start : undefined;
}

function interruptTools(tools: StepToolTrace[], at: number): StepToolTrace[] {
  return tools.map((tool) => tool.status === 'running' ? {
    ...tool, status: 'interrupted', is_error: true, finished_at: at, duration_ms: elapsed(tool.started_at, at),
  } : tool);
}

function segmentEndState(steps: StepTrace[]): TurnEndState {
  if (steps.some((step) => step.status === 'error')) return 'error';
  if (steps.some((step) => step.status === 'interrupted')) return 'interrupted';
  return 'done';
}

function isTurnSegment(item: ChatItem, turnId: string): item is (Turn | MessageEntry) & { steps: StepTrace[] } {
  return (item.type === 'message' && item.message.kind === 'reply' && item.message.turn === turnId && !!item.steps?.length)
    || (item.type === 'turn' && item.id === turnId && item.segment === 'progress');
}

function findSegmentIndex(items: ChatItem[], turnId: string, stepNumber?: number, callId?: string): number {
  for (let i = 0; i < items.length; i++) {
    const item = items[i];
    if (!isTurnSegment(item, turnId)) continue;
    if (stepNumber !== undefined) {
      if (item.steps.some((step) => step.step === stepNumber)) return i;
    } else if (callId !== undefined) {
      if (item.steps.some((step) => step.tools.some((tool) => tool.call_id === callId && tool.status === 'running'))) return i;
    }
  }
  return -1;
}

function syncSegment(item: (Turn | MessageEntry) & { steps: StepTrace[] }, steps: StepTrace[], error?: string): ChatItem {
  const stillRunning = steps.some((step) => step.status === 'running');
  if (stillRunning) return { ...item, steps, state: 'running' };
  const finishedAt = steps.reduce<number | undefined>((max, step) =>
    step.finished_at !== undefined ? Math.max(max ?? 0, step.finished_at) : max, item.finishedAt);
  const state = segmentEndState(steps);
  return { ...item, steps, state, finishedAt, ...(error ? { error } : {}) };
}

function freezeTurnBeforeInterjection(items: ChatItem[], turnId: string, at: number): ChatItem[] {
  const turnIndex = items.findIndex((item) => item.key === turnKey(turnId));
  const existing = turnIndex >= 0 ? items[turnIndex] : undefined;
  const lastInterjectedIndex = items.findLastIndex((item) =>
    item.type === 'owner' && item.interjectedTurn === turnId);
  if (!existing || existing.type !== 'turn' || existing.state !== 'running' ||
    lastInterjectedIndex <= turnIndex || existing.steps.length === 0 ||
    existing.steps.some((step) => step.status === 'running' || step.tools.some((tool) => tool.status === 'running'))) {
    return items;
  }
  const next = items.slice();
  const promote = existing.text.trim();
  const steps = promote
    ? existing.steps.map((step, idx) => idx === existing.steps.length - 1 ? { ...step, note: (step.note ?? '') + existing.text } : step)
    : existing.steps;
  const maxPreStep = steps.at(-1)!.step;
  const frozenState = segmentEndState(steps);
  const frozenEnd = steps.at(-1)?.finished_at ?? at;
  next[turnIndex] = {
    ...existing,
    key: `${turnKey(turnId)}:seg:${maxPreStep}`,
    text: '',
    textStep: undefined,
    steps,
    historyId: undefined,
    segment: 'progress',
    state: frozenState,
    finishedAt: frozenEnd,
  };
  next.splice(lastInterjectedIndex + 1, 0, {
    ...newTurn(turnId, at),
    historyId: existing.historyId,
    claimedUpToStep: maxPreStep,
  });
  return next;
}

function closeEarlierSteps(steps: StepTrace[], beforeStep: number, at: number): StepTrace[] {
  let changed = false;
  const next = steps.map((step) => {
    if (step.step >= beforeStep || step.status !== 'running') return step;
    changed = true;
    return {
      ...step, status: 'done' as const, finished_at: at, duration_ms: elapsed(step.started_at, at),
      tools: interruptTools(step.tools, at),
    };
  });
  return changed ? next : steps;
}

function finishSteps(steps: StepTrace[], at: number, state: TurnEndState, error?: string): StepTrace[] {
  return steps.map((step) => {
    const tools = interruptTools(step.tools, at);
    if (step.status !== 'running') return { ...step, tools };
    const status = state === 'error' ? 'error' : state !== 'done' || tools.some((tool) => tool.status === 'interrupted')
      ? 'interrupted' : 'done';
    return { ...step, status, tools, error: status === 'error' ? error : undefined,
      finished_at: at, duration_ms: elapsed(step.started_at, at) };
  });
}

function finishTurn(turn: Turn, at: number, state: TurnEndState, error?: string): Turn {
  return { ...turn, state, error, finishedAt: at, steps: finishSteps(turn.steps, at, state, error) };
}

function finishToolInStep(
  step: StepTrace,
  event: Extract<ProtocolEvent, { event: 'tool_finished' }>,
  finishedAt: number,
): StepTrace {
  const index = step.tools.findLastIndex((tool) => tool.call_id === event.call_id && tool.status === 'running');
  const tool = step.tools[index];
  const duration = event.duration_ms ?? elapsed(tool?.started_at, finishedAt);
  const finished: StepToolTrace = {
    ...tool, call_id: event.call_id, name: event.name,
    status: event.is_error ? 'error' : 'done', is_error: event.is_error,
    output: event.output, output_truncated: event.output_truncated,
    started_at: tool?.started_at ?? (duration === undefined ? undefined : finishedAt - duration),
    finished_at: finishedAt, duration_ms: duration,
  };
  const tools = step.tools.slice();
  if (index < 0) tools.push(finished);
  else tools[index] = finished;
  return { ...step, tools };
}

export function conversationReducer(state: Conversation, action: ChatAction): Conversation {
  switch (action.type) {
    case 'reset': return initialConversation;
    case 'enqueue': {
      const { id, text, at, attachments } = action;
      return { ...state, items: [...state.items, { type: 'owner', key: ownerKey(id), id, text, at, state: 'queued',
        ...(action.replyTo && { replyTo: action.replyTo }),
        ...(attachments?.length ? { attachments } : {}) }] };
    }
    case 'attachments_saved':
      return { ...state, items: withOwner(state.items, action.id, { attachments: action.attachments }) };
    case 'rejected':
      return { ...state, items: withOwner(state.items, action.id, { state: 'failed', error: action.error }) };
    case 'history': {
      const entries = new Map(state.history?.items.map((item) => [item.id, item]));
      for (const item of action.items) entries.set(item.id, item);
      const history = { items: [...entries.values()].sort((a, b) => a.id - b.id), more: action.more };
      return { ...state, history };
    }
    case 'prompts':
      return action.prompts.reduce((current, prompt) => {
        if (Object.hasOwn(current.prompts, prompt.prompt_id)) {
          const existing = current.prompts[prompt.prompt_id];
          return withPrompt(current, {
            ...existing, hint: existing.open ? prompt.hint : '', source: prompt.source,
          }, action.at);
        }
        return withPrompt(current, { ...prompt, open: true }, action.at);
      }, state);
    case 'state':
      return state.lastActivity > action.since ? state : withActivity(state, action.activity, action.since, action.at);
    case 'disconnect':
      return {
        ...state, activity: initialConversation.activity,
        prompts: Object.fromEntries(Object.entries(state.prompts).map(([id, prompt]) => [
          id, prompt.open ? { ...prompt, buttons: [], open: false, abandoned: true } : prompt,
        ])),
        items: state.items.map((item) => {
          if (item.type === 'turn' && item.state === 'running') {
            return finishTurn(item, action.at, 'interrupted', '已断开');
          }
          if (item.type === 'message' && item.state === 'running' && item.steps?.length) {
            return {
              ...item, state: 'interrupted', error: '已断开', finishedAt: action.at,
              steps: finishSteps(item.steps, action.at, 'interrupted', '已断开'),
            };
          }
          if (item.type === 'owner' && item.state === 'queued') return { ...item, state: 'failed', error: '已断开' };
          return item;
        }),
      };
    case 'event': return handleEvent(state, action.event, action.sequence, action.at);
  }
}

function handleEvent(state: Conversation, event: ProtocolEvent, sequence: number, at: number): Conversation {
  switch (event.event) {
    case 'activity':
      return withActivity(state, event, sequence, at);
    case 'message_saved': {
      return {
        ...state,
        items: state.items.map((item) => {
          if (event.role === 'owner' && item.type === 'owner' && item.id === event.message_id) {
            return { ...item, historyId: event.history_id };
          }
          if (event.role === 'cortana' && item.type === 'turn' && item.key === turnKey(event.message_id)) {
            return { ...item, historyId: event.history_id };
          }
          return item;
        }),
      };
    }
    case 'turn_started': {
      const turn = newTurn(event.turn, at);
      const items = withOwner(state.items, event.turn, { state: 'started' });
      if (!items.some((item) => item.key === turn.key)) items.push(turn);
      const turns = [...new Set([...state.activity.turns, event.turn])];
      return { ...state, items, activity: { ...state.activity, busy: true, turns }, lastActivity: sequence };
    }
    case 'interjected': {
      const annotated = withOwner(state.items, event.message_id, { state: 'interjected', interjectedTurn: event.turn });
      const items = freezeTurnBeforeInterjection(annotated, event.turn, at);
      return { ...state, items };
    }
    case 'step_started': {
      // Close any running steps in earlier segments of this turn if step_finished was omitted.
      let baseState = state;
      const updatedSegments = state.items.map((item) => {
        if (!isTurnSegment(item, event.turn)) return item;
        const closed = closeEarlierSteps(item.steps, event.step, event.at);
        return closed === item.steps ? item : syncSegment(item, closed);
      });
      if (updatedSegments.some((item, idx) => item !== state.items[idx])) {
        baseState = { ...state, items: updatedSegments };
      }

      const turnIndex = baseState.items.findIndex((item) => item.key === turnKey(event.turn));
      const existing = turnIndex >= 0 ? baseState.items[turnIndex] : undefined;
      if (existing && (existing.type !== 'turn' || existing.state !== 'running')) return baseState;

      const lastInterjectedIndex = baseState.items.findLastIndex((item) =>
        item.type === 'owner' && item.interjectedTurn === event.turn);

      if (existing && lastInterjectedIndex > turnIndex) {
        const closedSteps = closeEarlierSteps(existing.steps, event.step, event.at);
        const items = baseState.items.slice();
        if (closedSteps.length > 0 || existing.text.trim().length > 0) {
          const maxPreStep = closedSteps.at(-1)?.step ?? existing.claimedUpToStep ?? Math.max(1, event.step - 1);
          const frozenState = segmentEndState(closedSteps);
          const frozenEnd = closedSteps.at(-1)?.finished_at ?? event.at;
          items[turnIndex] = {
            ...existing,
            key: `${turnKey(event.turn)}:seg:${maxPreStep}`,
            steps: closedSteps,
            historyId: undefined,
            segment: 'progress',
            state: frozenState,
            finishedAt: frozenEnd,
          };
          const continuation = withStep(
            { ...newTurn(event.turn, event.at), historyId: existing.historyId, claimedUpToStep: maxPreStep },
            event.step,
            event.at,
            (step) => ({ ...step, started_at: event.at, compacted: event.compacted }),
          );
          items.push(continuation);
          return { ...baseState, items };
        }
        const moved = withStep(
          { ...existing, at: Math.max(existing.at, event.at) },
          event.step,
          event.at,
          (step) => ({ ...step, started_at: event.at, compacted: event.compacted }),
        );
        items.splice(turnIndex, 1);
        items.push(moved);
        return { ...baseState, items };
      }

      return withActiveTurn(baseState, event.turn, at, (turn) => {
        const closed: Turn = { ...turn, steps: closeEarlierSteps(turn.steps, event.step, event.at) };
        return withStep(closed, event.step, event.at, (step) =>
          ({ ...step, started_at: event.at, compacted: event.compacted }));
      });
    }
    case 'step_updated': {
      const segIndex = findSegmentIndex(state.items, event.turn, event.step);
      if (segIndex >= 0) {
        const seg = state.items[segIndex] as (Turn | MessageEntry) & { steps: StepTrace[] };
        const items = state.items.slice();
        items[segIndex] = syncSegment(seg, updateStepList(seg.steps, event.step, undefined, (step) => ({
          ...step, llm_duration_ms: event.llm_duration_ms ?? step.llm_duration_ms, usage: event.usage ?? step.usage,
        })));
        return { ...state, items };
      }
      return withActiveTurn(state, event.turn, at, (turn) => withStep(turn, event.step, undefined, (step) => ({
        ...step, llm_duration_ms: event.llm_duration_ms ?? step.llm_duration_ms, usage: event.usage ?? step.usage,
      })));
    }
    case 'step_finished': {
      const segIndex = findSegmentIndex(state.items, event.turn, event.step);
      if (segIndex >= 0) {
        const seg = state.items[segIndex] as (Turn | MessageEntry) & { steps: StepTrace[] };
        const items = state.items.slice();
        const steps = updateStepList(seg.steps, event.step, event.at - event.duration_ms, (step) => ({
          ...step, status: event.status, finished_at: event.at, duration_ms: event.duration_ms,
          llm_duration_ms: event.llm_duration_ms ?? step.llm_duration_ms, usage: event.usage ?? step.usage, error: event.error,
          tools: interruptTools(step.tools, event.at),
        }));
        items[segIndex] = syncSegment(seg, steps, event.error);
        const activeIdx = items.findIndex((item) => item.key === turnKey(event.turn) && item.type === 'turn' && item.state === 'running');
        if (activeIdx >= 0) {
          const active = items[activeIdx] as Turn;
          if (!active.steps.length) items[activeIdx] = { ...active, at: Math.max(active.at, event.at) };
        }
        return { ...state, items };
      }
      const updated = withActiveTurn(state, event.turn, at, (turn) => withStep(turn, event.step, event.at - event.duration_ms, (step) => ({
        ...step, status: event.status, finished_at: event.at, duration_ms: event.duration_ms,
        llm_duration_ms: event.llm_duration_ms ?? step.llm_duration_ms, usage: event.usage ?? step.usage, error: event.error,
        tools: interruptTools(step.tools, event.at),
      })));
      const items = freezeTurnBeforeInterjection(updated.items, event.turn, event.at);
      return items === updated.items ? updated : { ...updated, items };
    }
    case 'text':
      return withActiveTurn(state, event.turn, at, (turn) => {
        const latest = turn.steps.at(-1);
        // On older backends, text after a tool batch is the reply unless a new step is announced.
        const textStep = event.step ?? (latest?.tools.length ? undefined : latest?.step ?? 1);
        const next = event.step === undefined ? turn : withStep(turn, event.step, at, (step) => step);
        return { ...next, text: turn.text + event.delta, textStep };
      });
    case 'reasoning': {
      if (event.step !== undefined) {
        const segIndex = findSegmentIndex(state.items, event.turn, event.step);
        if (segIndex >= 0) {
          const seg = state.items[segIndex] as (Turn | MessageEntry) & { steps: StepTrace[] };
          const items = state.items.slice();
          items[segIndex] = syncSegment(seg, updateStepList(seg.steps, event.step, at, (step) =>
            ({ ...step, reasoning: (step.reasoning ?? '') + event.delta })));
          return { ...state, items };
        }
      }
      return withActiveTurn(state, event.turn, at, (turn) => withStep(turn, event.step, at, (step) =>
        ({ ...step, reasoning: (step.reasoning ?? '') + event.delta })));
    }
    case 'step_reset': {
      if (event.step !== undefined) {
        const segIndex = findSegmentIndex(state.items, event.turn, event.step);
        if (segIndex >= 0) {
          const seg = state.items[segIndex] as (Turn | MessageEntry) & { steps: StepTrace[] };
          const items = state.items.slice();
          items[segIndex] = syncSegment(seg, seg.steps.map((step) =>
            step.step === event.step ? { ...step, reasoning: undefined } : step));
          return { ...state, items };
        }
      }
      return withActiveTurn(state, event.turn, at, (turn) => {
        const latest = turn.steps.at(-1);
        if (event.step === undefined && latest?.tools.length) {
          return turn.textStep === undefined ? { ...turn, text: '' } : turn;
        }
        const stepNumber = event.step ?? latest?.step ?? 1;
        const steps = turn.steps.map((step) => step.step === stepNumber ? { ...step, reasoning: undefined } : step);
        const clearText = turn.textStep === stepNumber || (event.step === undefined && turn.textStep === undefined);
        return clearText ? { ...turn, steps, text: '', textStep: undefined } : { ...turn, steps };
      });
    }
    case 'tool_started': {
      const startedAt = event.at ?? at;
      const tool: StepToolTrace = { call_id: event.call_id, name: event.name, arguments: event.arguments,
        arguments_truncated: event.arguments_truncated, summary: event.summary, started_at: startedAt, status: 'running' };
      if (event.step !== undefined) {
        const segIndex = findSegmentIndex(state.items, event.turn, event.step);
        if (segIndex >= 0) {
          const seg = state.items[segIndex] as (Turn | MessageEntry) & { steps: StepTrace[] };
          const items = state.items.slice();
          items[segIndex] = syncSegment(seg, updateStepList(seg.steps, event.step, startedAt, (step) =>
            ({ ...step, tools: [...step.tools, tool] })));
          return { ...state, items };
        }
      }
      return withActiveTurn(state, event.turn, at, (turn) => {
        const number = event.step ?? turn.steps.at(-1)?.step ?? 1;
        const note = turn.textStep === number ? turn.text : '';
        const next = withStep(turn, number, startedAt, (step) => ({ ...step,
          tools: [...step.tools, tool], note: note.trim() ? (step.note ?? '') + note : step.note }));
        return turn.textStep === number ? { ...next, text: '', textStep: undefined } : next;
      });
    }
    case 'subagent_progress': {
      const index = state.items.findLastIndex(item =>
        ((item.type === 'turn' && item.id === event.turn) || isTurnSegment(item, event.turn))
        && item.state === 'running' && item.steps.some(step =>
          step.tools.some(t => t.name === 'subagent' && t.call_id === event.call_id && t.status === 'running')));
      if (index < 0) return state;
      const segment = state.items[index] as (Turn | MessageEntry) & { steps: StepTrace[] };
      const steps = segment.steps.map(step => ({ ...step, tools: step.tools.map(tool => {
        if (tool.call_id !== event.call_id || tool.name !== 'subagent' || tool.status !== 'running') return tool;
        const activities = tool.activities?.slice() ?? [];
        const pos = activities.findIndex(row => row.id === event.id);
        const previous = activities[pos];
        const done = event.phase === 'finished';
        const started = previous?.started_at ?? at;
        activities[pos < 0 ? activities.length : pos] = {
          id: event.id, kind: 'tool', name: done && previous ? previous.name : event.name,
          started_at: started, status: done ? (event.is_error ? 'error' : 'done') : 'running',
          ...(done ? { finished_at: at, duration_ms: elapsed(started, at), is_error: event.is_error } : {}),
        };
        return { ...tool, activities };
      }) }));
      const items = state.items.slice();
      items[index] = syncSegment(segment, steps);
      return { ...state, items };
    }
    case 'tool_finished': {
      const finishedAt = event.at ?? at;
      const segIndex = findSegmentIndex(state.items, event.turn, event.step, event.call_id);
      if (segIndex >= 0) {
        const seg = state.items[segIndex] as (Turn | MessageEntry) & { steps: StepTrace[] };
        const number = event.step ?? seg.steps.findLast((step) =>
          step.tools.some((tool) => tool.call_id === event.call_id && tool.status === 'running'))?.step;
        const items = state.items.slice();
        items[segIndex] = syncSegment(seg, updateStepList(seg.steps, number, undefined, (step) =>
          finishToolInStep(step, event, finishedAt)));
        return { ...state, items };
      }
      return withActiveTurn(state, event.turn, at, (turn) => {
        const number = event.step ?? turn.steps.findLast((step) =>
          step.tools.some((tool) => tool.call_id === event.call_id && tool.status === 'running'))?.step;
        return withStep(turn, number, undefined, (step) => finishToolInStep(step, event, finishedAt));
      });
    }
    case 'turn_finished': {
      const endState: TurnEndState = event.cancelled ? 'cancelled' : event.error ? 'error' : 'done';
      const owner = state.items.find((item) => item.key === ownerKey(event.turn));
      const base = event.cancelled && owner?.type === 'owner' && owner.state === 'queued'
        ? withOwner(state.items, event.turn, { state: 'cancelled' }) : state.items;
      const items = base.map((item) => {
        if (isTurnSegment(item, event.turn) && item.state === 'running') {
          const steps = finishSteps(item.steps, at, endState, event.error ?? undefined);
          return { ...item, steps, state: endState, finishedAt: at, ...(event.error ? { error: event.error } : {}) };
        }
        return item;
      });
      const index = items.findIndex((item) => item.key === turnKey(event.turn));
      if (index >= 0 || !event.cancelled || !owner) {
        const saved = items[index];
        const turn = saved?.type === 'turn' ? saved : newTurn(event.turn, at);
        const wasEmptyClaimed = saved?.type === 'turn' && isEmptyClaimedTurn(saved);
        const finished = finishTurn(
          { ...(wasEmptyClaimed ? { ...turn, at: Math.max(turn.at, at) } : turn), text: event.text ?? turn.text },
          at,
          endState,
          event.error ?? undefined,
        );
        const lastInterjectedIndex = items.findLastIndex((item) =>
          item.type === 'owner' && item.interjectedTurn === event.turn);
        if (index >= 0) {
          if (wasEmptyClaimed && index < items.length - 1) {
            items.splice(index, 1);
            items.push(finished);
          } else if (lastInterjectedIndex > index && finished.steps.length > 0 && !finished.text.trim()) {
            items[index] = {
              ...finished,
              key: `${turnKey(event.turn)}:seg:${finished.steps.at(-1)!.step}`,
              historyId: undefined,
              segment: 'progress',
            };
          } else {
            items[index] = finished;
          }
        } else items.push(finished);
      }
      const turns = state.activity.turns.filter((turn) => turn !== event.turn);
      return { ...state, items, activity: { ...state.activity, busy: turns.length > 0, turns }, lastActivity: sequence };
    }
    case 'message': {
      if (event.kind === 'reply' && event.turn) {
        const turnIndex = state.items.findIndex((item) => item.key === turnKey(event.turn!) && item.type === 'turn' && item.state === 'running');
        if (turnIndex >= 0) {
          const turn = state.items[turnIndex] as Turn;
          const items = state.items.slice();
          if (turn.steps.length > 0) {
            const last = turn.steps.at(-1)!;
            const promote = turn.text && (!turn.textStep || turn.textStep === last.step) ? turn.text : '';
            const claimedSteps = promote.trim()
              ? turn.steps.map((step, idx) => idx === turn.steps.length - 1 ? { ...step, note: (step.note ?? '') + promote } : step)
              : turn.steps;
            const maxStep = last.step;
            const running = claimedSteps.some((step) => step.status === 'running' || step.tools.some((tool) => tool.status === 'running'));
            const finishedAt = running ? undefined : (last.finished_at ?? event.at);
            const entry: MessageEntry = {
              type: 'message',
              key: 'event:' + sequence,
              at: event.at,
              message: event,
              steps: claimedSteps,
              startedAt: turnStartedAt(turn),
              finishedAt,
              state: running ? 'running' : segmentEndState(claimedSteps),
              claimedUpToStep: maxStep,
            };
            items[turnIndex] = {
              ...turn,
              at: Math.max(turn.at, finishedAt ?? event.at),
              text: promote ? '' : turn.text,
              textStep: promote ? undefined : turn.textStep,
              steps: [],
              claimedUpToStep: Math.max(turn.claimedUpToStep ?? 0, maxStep),
            };
            items.splice(turnIndex, 0, entry);
            return { ...state, items };
          }
          items.splice(turnIndex, 0, { type: 'message', key: 'event:' + sequence, at: event.at, message: event });
          return { ...state, items };
        }
      }
      return { ...state, items: [...state.items, { type: 'message', key: 'event:' + sequence, at: event.at, message: event }] };
    }
    case 'prompt':
      return withPrompt(state, { ...event, open: true }, at);
    case 'prompt_updated':
    case 'prompt_closed': {
      const existing = Object.hasOwn(state.prompts, event.prompt_id) ? state.prompts[event.prompt_id] : undefined;
      const context = existing ?? { source: null };
      return event.event === 'prompt_updated'
        ? (existing && !existing.open ? state : withPrompt(state, { ...context, ...event, hint: existing?.hint ?? '', open: true }, at))
        : withPrompt(state, {
          ...context, prompt_id: event.prompt_id, html: event.html ?? existing?.html ?? '',
          hint: '', buttons: [], open: false, abandoned: event.html === null,
        }, at);
    }
    default: return state;
  }
}
