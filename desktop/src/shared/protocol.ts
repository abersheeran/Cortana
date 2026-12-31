export const protocolVersion = 4;
export const maxAttachments = 10;
export const maxInlineBytes = 20 * 1024 * 1024;
export const maxImageBytes = 10 * 1024 * 1024;
export const maxRequestBytes = maxAttachments * Math.ceil(maxInlineBytes / 3) * 4 + 1024 * 1024;

export const turnKey = (turn: string) => 'turn:' + turn;

export type CodeAgentId = 'claude_code' | 'codex' | 'dsh';
export interface CodeAgent {
  id: string;
  label: string;
  enabled: boolean;
}
export interface LayerfsStatus {
  enabled: boolean;
  available: boolean;
  platform_supported: boolean;
  version: string | null;
  reason: string | null;
}

export interface CodeAgentStatus {
  configured_default: string | null;
  default: string | null;
  agents: (CodeAgent & { approval: 'auto' | 'ask' | null })[];
  layerfs?: LayerfsStatus;
}

export interface Status {
  protocol: typeof protocolVersion;
  version: string;
  config_path: string;
  data_dir: string;
  timezone: string;
  model: string;
  tape: string;
  features: {
    reply_to?: boolean;
    bypass: boolean;
    claude_code: boolean;
    codex: boolean;
    dsh?: boolean;
    code_agent?: CodeAgentStatus;
    files: 'auto' | 'ask' | 'allow' | null;
    shell: 'auto' | 'ask' | 'allow' | null;
    mcp: boolean;
    peekaboo?: { server: string; command: '/opt/homebrew/bin/peekaboo' | '/usr/local/bin/peekaboo' };
    sleep_idle_minutes: number;
  };
}

export type ChannelState = 'disabled' | 'starting' | 'running' | 'retrying' | 'external' |
  'conflict' | 'failed' | 'stopping' | (string & {});
export type FieldKind = 'secret' | 'text' | 'url' | 'integer' | 'decimal' | 'integer_list' | 'string_list' | 'bool' | (string & {});
export type SettingValue = string | number | number[] | string[] | boolean | null;

export interface ChannelField {
  key: string;
  kind: FieldKind;
  label: string;
  required?: boolean;
  help?: string;
  advanced?: boolean;
  group?: string;
}

export interface Channel {
  name: string;
  label: string;
  configured: boolean;
  enabled: boolean;
  state: ChannelState;
  detail: string | null;
  since: number | null;
  holder: { pid: number; host: 'desktop' | 'cli' | 'legacy' | (string & {}); started_at: number | null } | null;
  identity: { username: string | null } | null;
  retry_at: number | null;
  pending_reload: boolean;
  settings: Record<string, SettingValue>;
  fields: ChannelField[];
  recent: { at: number; level: string; text: string }[];
}

type ChannelSummary = Pick<Channel, 'name' | 'label' | 'configured' | 'enabled' | 'state'>;

export interface Channels {
  revision: string | null;
  config_error: string | null;
  channels: Channel[];
}

interface ChannelUpdate {
  name: string;
  revision: string;
  enabled?: boolean;
  settings?: Record<string, SettingValue>;
  verify?: boolean;
}

interface SavedChannel {
  channel: Channel;
  revision: string;
}

export interface Activity {
  busy: boolean;
  queued: number;
  sleeping: boolean;
  tasks_running: number;
  turns: string[];
}

export type StopTarget = { turn?: string };

export interface TokenUsage {
  input_tokens: number;
  output_tokens: number;
}

type FinishedStep = 'done' | 'error' | 'interrupted';
interface TraceTiming {
  started_at?: number;
  finished_at?: number;
  duration_ms?: number;
}

export interface ToolActivity {
  id: string;
  kind: 'tool' | 'note' | 'approval' | (string & {});
  name: string;
  summary?: string;
  status: 'running' | 'done' | 'error' | 'waiting_approval' | 'denied' | 'interrupted' | (string & {});
  started_at: number;
  finished_at?: number;
  duration_ms?: number;
  is_error?: boolean;
}

export interface StepToolTrace extends TraceTiming {
  call_id: string;
  name: string;
  summary?: string;
  status: 'running' | FinishedStep;
  is_error?: boolean;
  arguments?: string;
  arguments_truncated?: boolean;
  output?: string;
  output_truncated?: boolean;
  session_id?: string;
  context_tokens?: number;
  activities?: ToolActivity[];
}

export interface StepTrace extends TraceTiming {
  step: number;
  status: 'running' | FinishedStep;
  llm_duration_ms?: number;
  usage?: TokenUsage;
  compacted?: boolean;
  reasoning?: string;
  note?: string;
  tools: StepToolTrace[];
  error?: string;
}

export interface TurnTrace extends TraceTiming {
  status: 'running' | 'ok' | 'error' | 'interrupted';
  usage?: TokenUsage;
  steps: StepTrace[];
}

export interface TaskTrace extends TurnTrace {
  reply_id?: number;
  resumed?: boolean;
  ambiguous?: boolean;
  runs?: number;
}

export interface TaskActiveRun {
  run_id?: string | null;
  started_at: number;
  resumed?: boolean;
  delivering?: boolean;
  waiting_approval: boolean;
  pending_approvals: number;
  usage?: TokenUsage;
  steps: StepTrace[];
}

export interface ReplyReference {
  id: number;
  role: 'owner' | 'cortana';
  text: string;
}

export interface HistoryItem {
  id: number;
  at: number;
  role: 'owner' | 'cortana';
  text: string;
  interjected?: boolean;
  reply_to?: ReplyReference;
  in_reply_to?: ReplyReference;
  replyable?: boolean;
  attachments?: PublicAttachment[];
  tools?: { name: string; is_error: boolean }[];
  source?: 'reply' | 'task' | 'progress';
  task?: number | null;
  task_reply_id?: number | null;
  trace?: TurnTrace;
}

export interface PublicAttachment {
  name: string;
  kind: string;
  mime_type: string;
  size?: number;
  path?: string;
  is_image: boolean;
  note?: string;
}

export type AttachmentInput =
  | { path: string }
  | { name?: string; mime_type?: string; data_base64: string };

type Buttons = { label: string; data: string }[][];

export interface Prompt {
  prompt_id: string;
  html: string;
  buttons: Buttons;
  hint: string;
  source: { turn: string } | { task: number } | null;
}

export type Answer = { button: string; text?: never } | { text: string; button?: never };

export type OwnerMessage = {
  event: 'message';
  kind: 'reply' | 'task' | 'notice';
  at: number;
  text: string;
  history_id?: number;
  turn?: string;
  task?: number | null;
  task_reply_id?: number | null;
};

type PromptEvent = { event: 'prompt' } & Prompt;

export type TaskOutcome = 'completed' | 'failed' | 'retrying' | 'cancelled' | 'interrupted' | (string & {});

export interface TaskRetry {
  attempts: number;
  max_attempts: number;
  next_retry: number;
  status?: number | null;
  error: string;
}

export type TaskProtocolEvent =
  | {
      event: 'task_started';
      seq: number;
      task: number;
      run_id?: string | null;
      origin: string;
      prompt: string;
      start: 'at' | 'delay' | 'now';
      every_minutes: number | null;
      created: number;
      next: number | null;
      cancellable: boolean;
      resumed?: boolean;
      started_at: number;
      pending_approvals: number;
    }
  | { event: 'task_step_started'; seq: number; task: number; run_id?: string | null; step: number; at: number; compacted?: boolean }
  | {
      event: 'task_step_updated';
      seq: number;
      task: number;
      run_id?: string | null;
      step: number;
      llm_duration_ms?: number;
      usage?: TokenUsage;
      reasoning?: string;
      note?: string;
    }
  | {
      event: 'task_step_finished';
      seq: number;
      task: number;
      run_id?: string | null;
      step: number;
      at: number;
      duration_ms: number;
      llm_duration_ms?: number;
      status: FinishedStep;
      usage?: TokenUsage;
      error?: string;
    }
  | {
      event: 'task_tool_started';
      seq: number;
      task: number;
      run_id?: string | null;
      step: number;
      call_id: string;
      name: string;
      summary?: string;
      arguments?: string;
      arguments_truncated?: boolean;
      at: number;
    }
  | {
      event: 'task_tool_finished';
      seq: number;
      task: number;
      run_id?: string | null;
      step: number;
      call_id: string;
      name: string;
      is_error: boolean;
      summary?: string;
      output?: string;
      output_truncated?: boolean;
      activities?: ToolActivity[];
      at: number;
      duration_ms?: number;
    }
  | {
      event: 'task_tool_activity';
      seq: number;
      task: number;
      run_id?: string | null;
      step: number;
      call_id: string;
      waiting_approval: boolean;
      activities?: ToolActivity[];
      session_id?: string;
      context_tokens?: number;
    }
  | {
      event: 'task_phase';
      seq: number;
      task: number;
      run_id?: string | null;
      phase: 'delivering' | (string & {});
      at: number;
    }
  | {
      event: 'task_approval';
      seq: number;
      task: number;
      run_id?: string | null;
      waiting_approval: boolean;
      pending_approvals: number;
    }
  | {
      event: 'task_finished';
      seq: number;
      task: number;
      run_id?: string | null;
      at: number;
      outcome: TaskOutcome;
      error?: string;
      retry?: TaskRetry | null;
    };

export type ProtocolEvent =
  | ({ event: 'ready'; channels: Channels } & Status)
  | { event: 'fatal'; error: string }
  | ({ event: 'channel' } & Channel)
  | ({ event: 'activity' } & Activity)
  | { event: 'turn_started'; turn: string }
  | { event: 'message_saved'; message_id: string; role: 'owner' | 'cortana'; history_id: number }
  | { event: 'interjected'; turn: string; message_id: string }
  | { event: 'step_started'; turn: string; step: number; at: number; compacted?: boolean }
  | { event: 'step_updated'; turn: string; step: number; llm_duration_ms?: number; usage?: TokenUsage }
  | { event: 'step_finished'; turn: string; step: number; at: number; duration_ms: number;
        llm_duration_ms?: number; status: FinishedStep; usage?: TokenUsage; error?: string }
  | { event: 'text' | 'reasoning'; turn: string; delta: string; step?: number }
  | { event: 'step_reset'; turn: string; step?: number }
  | { event: 'tool_started'; turn: string; call_id: string; name: string; arguments: string;
        step?: number; at?: number; summary?: string; arguments_truncated?: boolean }
  | { event: 'subagent_progress'; turn: string; call_id: string; id: string; name: string;
        phase: 'started' | 'tool' | 'finished'; is_error: boolean }
  | { event: 'tool_finished'; turn: string; call_id: string; name: string; is_error: boolean; output: string;
        step?: number; at?: number; duration_ms?: number; output_truncated?: boolean }
  | { event: 'turn_finished'; turn: string; text: string | null; error: string | null; cancelled: boolean }
  | TaskProtocolEvent
  | OwnerMessage
  | PromptEvent
  | { event: 'prompt_updated'; prompt_id: string; html: string; buttons: Buttons }
  | { event: 'prompt_closed'; prompt_id: string; html: string | null };

export const taskEventNames = new Set<string>([
  'task_started', 'task_step_started', 'task_step_updated', 'task_step_finished',
  'task_tool_started', 'task_tool_finished', 'task_tool_activity', 'task_phase', 'task_approval', 'task_finished',
] satisfies TaskProtocolEvent['event'][]);

export function isTaskEvent(event: ProtocolEvent): event is TaskProtocolEvent {
  return taskEventNames.has(event.event);
}

export const eventNames = new Set<string>([
  'ready', 'fatal', 'channel', 'activity', 'turn_started', 'message_saved', 'interjected', 'text', 'reasoning',
  'step_started', 'step_updated', 'step_reset', 'step_finished', 'tool_started', 'subagent_progress', 'tool_finished', 'turn_finished',
  'task_started', 'task_step_started', 'task_step_updated', 'task_step_finished',
  'task_tool_started', 'task_tool_finished', 'task_tool_activity', 'task_phase', 'task_approval', 'task_finished',
  'message', 'prompt', 'prompt_updated', 'prompt_closed',
] satisfies ProtocolEvent['event'][]);

export interface Task {
  id: number;
  origin: string;
  prompt: string;
  start: 'at' | 'delay' | 'now';
  every_minutes: number | null;
  created: number;
  next: number | null;
  running: boolean;
  cancellable: boolean;
  pending_delivery: boolean;
  retry?: TaskRetry | null;
  has_history?: boolean;
  active_run?: TaskActiveRun;
}

export interface ClaudeSession {
  id: string;
  title: string;
  cwd: string;
  last_used: number;
  turns: number;
  context_tokens: number | null;
  last_request: string | null;
  last_reply: string | null;
  running: boolean;
}

export interface CodeSession extends ClaudeSession {
  agent: string;
  agent_label: string;
}

export interface McpServer {
  name: string;
  description: string | null;
  transport: string;
  state: string;
  logged_in: boolean | null;
  protocol: string | null;
  tools: number;
  tools_total: number;
  dropped: number;
  prompts: number;
  has_resources: boolean;
  always_loaded: number;
  cached_at: number | null;
  changed: boolean;
  expired: boolean;
  last_error: string | null;
  denied: boolean;
  retry_in_ms: number | null;
  idle_ms: number | null;
}

export type McpStatus = { enabled: false } | {
  enabled: true;
  configured: number;
  enabled_servers: number;
  servers: McpServer[];
  mounted: string[];
  approvals: string[];
  sites: string[];
};

export interface McpPrompt {
  server: string;
  name: string;
  title: string | null;
  description: string | null;
  arguments: { name: string; description: string | null; required: boolean }[];
}

export interface Tape {
  name: string;
  entries: number;
  first_at: number;
  last_at: number;
}

export type TranscriptHitSection = 'user' | 'reply' | 'tool_call' | 'tool_result' | 'anchor' | 'event';

export interface TranscriptHit {
  tape: string;
  id: number;
  at: number;
  role: string | null;
  name: string | null;
  text: string;
  section?: TranscriptHitSection;
  call_id?: string;
  is_error?: boolean;
}

export interface RecordToolCall {
  call_id: string;
  name: string;
  summary?: string;
  arguments?: string;
  output?: string;
  status: 'done' | 'error' | 'pending';
  is_error: boolean;
  result_id?: number;
  finished_at?: number;
  duration_ms?: number;
}

export interface TranscriptEntry {
  id: number;
  at: number;
  kind: 'message' | 'anchor' | 'event';
  role: 'user' | 'assistant' | 'tool' | null;
  name: string | null;
  text: string;
  is_error: boolean;
  call_id?: string;
  paired_with?: number;
  result_ids?: number[];
  duration_ms?: number;
  calls?: RecordToolCall[];
  interjected?: boolean;
  source?: 'approval' | 'resume' | 'task';
  task?: number;
  attachments?: PublicAttachment[];
  reply_to?: ReplyReference;
}

export interface TranscriptPage {
  entries: TranscriptEntry[];
  more_before: boolean;
  more_after: boolean;
}

type Methods = {
  send: [{ message_id: string; text?: string; attachments?: AttachmentInput[]; reply_to?: number }, { attachments?: PublicAttachment[] }];
  stop: [StopTarget | undefined, { stopped: string[] }];
  history: [{ before?: number; limit?: number } | undefined, { items: HistoryItem[]; more: boolean }];
  answer: [{ prompt_id: string } & Answer, Record<string, never>];
  prompts: [undefined, { prompts: PromptEvent[] }];
  state: [undefined, Activity];
  status: [undefined, Status & { channels: ChannelSummary[] }];
  channels: [undefined, Channels];
  channel_update: [ChannelUpdate, SavedChannel];
  channel_restart: [{ name: string }, SavedChannel | null];
  sleep: [undefined, { summary: string }];
  tasks: [undefined, { seq?: number; tasks: Task[] }];
  task_cancel: [{ id: number }, { cancelled: boolean }];
  task_trace: [{ id: number; reply_id?: number; only_if_single?: boolean }, { trace: TaskTrace | null }];
  code_sessions: [undefined, { enabled: boolean; default_agent: string | null; agents: CodeAgent[]; sessions: CodeSession[] }];
  claude_sessions: [undefined, { enabled: boolean; sessions: ClaudeSession[] }];
  mcp_status: [undefined, McpStatus];
  mcp_revoke: [{ key: string; all?: never } | { all: true; key?: never }, { removed: string[] }];
  mcp_prompts: [{ server?: string }, { prompts: McpPrompt[] }];
  tapes: [undefined, { tapes: Tape[] }];
  transcript_search: [{ query: string; tape?: string; limit?: number }, { hits: TranscriptHit[] }];
  transcript_read: [{ tape: string; from?: number; before?: number; around?: number; limit?: number }, TranscriptPage];
};

export type Method = keyof Methods;
export type Params<M extends Method> = Methods[M][0];
export type Result<M extends Method> = Methods[M][1];
export type RequestArgs<M extends Method> = Params<M> extends undefined ? []
  : undefined extends Params<M> ? [params?: Params<M>] : [params: Params<M>];

export const methods = {
  send: true, stop: true, history: true, answer: true, prompts: true, state: true,
  status: true, channels: true, channel_update: true, channel_restart: true,
  sleep: true, tasks: true, task_cancel: true, task_trace: true, claude_sessions: true, code_sessions: true,
  mcp_status: true, mcp_revoke: true, mcp_prompts: true, tapes: true,
  transcript_search: true, transcript_read: true,
} satisfies Record<Method, true>;

export class RpcError extends Error {
  constructor(message: string, readonly code?: string) {
    super(message);
  }
}

export type RpcReply<T> =
  | { ok: true; result: T }
  | { ok: false; error: string; code?: string };

export function rpcFailure(error: unknown): Extract<RpcReply<never>, { ok: false }> {
  return {
    ok: false,
    error: error instanceof Error ? error.message : '后端请求失败',
    code: error instanceof RpcError ? error.code : undefined,
  };
}

export function unwrapReply<T>(reply: RpcReply<T>): T {
  if (!reply.ok) throw new RpcError(reply.error, reply.code);
  return reply.result;
}

function record(value: unknown): Record<string, unknown> | undefined {
  return value && typeof value === 'object' && !Array.isArray(value) ? value as Record<string, unknown> : undefined;
}

function asText(value: unknown) {
  return typeof value === 'string' ? value : null;
}

function timestamp(value: unknown) {
  return typeof value === 'number' && Number.isFinite(value) ? value : null;
}

function approvalMode(value: unknown) {
  return value === 'auto' || value === 'ask' || value === 'allow' ? value : null;
}

function readLayerfs(value: unknown): LayerfsStatus | undefined {
  const data = record(value);
  if (!data) return;
  return {
    enabled: data.enabled === true,
    available: data.available === true,
    platform_supported: data.platform_supported !== false,
    version: asText(data.version),
    reason: asText(data.reason),
  };
}

function readCodeAgents(value: unknown): CodeAgentStatus | undefined {
  const data = record(value);
  if (!Array.isArray(data?.agents)) return;
  const id = (value: unknown) => typeof value === 'string' && value ? value : null;
  const agents: CodeAgentStatus['agents'] = [];
  for (const item of data.agents) {
    const agent = record(item);
    const key = asText(agent?.id);
    const label = asText(agent?.label);
    if (!agent || !key || !label || agents.some((a) => a.id === key)) continue;
    const enabled = agent.enabled === true;
    const approval = enabled && (agent.approval === 'ask' || agent.approval === 'auto') ? agent.approval : null;
    agents.push({ id: key, label, enabled, approval });
  }
  const layerfs = readLayerfs(data.layerfs);
  return {
    configured_default: id(data.configured_default),
    default: id(data.default),
    agents,
    ...(layerfs && { layerfs }),
  };
}

export function readStatus(value: unknown): Status {
  const data = record(value);
  if (data?.protocol !== protocolVersion) {
    throw new RpcError(`后端协议版本不兼容，需要版本 ${protocolVersion}。`);
  }
  const features = record(data.features);
  const codeAgent = readCodeAgents(features?.code_agent);
  const peekaboo = record(features?.peekaboo);
  const server = asText(peekaboo?.server);
  const command = peekaboo?.command;
  return {
    protocol: protocolVersion,
    version: asText(data.version) ?? '',
    config_path: asText(data.config_path) ?? '',
    data_dir: asText(data.data_dir) ?? '',
    timezone: asText(data.timezone) ?? '+00:00',
    model: asText(data.model) ?? '',
    tape: asText(data.tape) ?? '',
    features: {
      ...(features?.reply_to === true ? { reply_to: true } : {}),
      bypass: features?.bypass === true,
      claude_code: features?.claude_code === true,
      codex: features?.codex === true,
      ...(typeof features?.dsh === 'boolean' && { dsh: features.dsh }),
      ...(codeAgent && { code_agent: codeAgent }),
      files: approvalMode(features?.files),
      shell: approvalMode(features?.shell),
      mcp: features?.mcp === true,
      ...(features?.mcp === true && server && (command === '/opt/homebrew/bin/peekaboo' || command === '/usr/local/bin/peekaboo')
        ? { peekaboo: { server, command } } : {}),
      sleep_idle_minutes: timestamp(features?.sleep_idle_minutes) ?? 0,
    },
  };
}

type Redact = (text: string) => string;

function readChannel(value: unknown, redact: Redact): Channel | null {
  const data = record(value);
  const name = asText(data?.name);
  if (!data || !name) return null;
  const fields: ChannelField[] = [];
  if (Array.isArray(data.fields)) {
    for (const value of data.fields) {
      const field = record(value);
      const key = asText(field?.key);
      if (!field || !key || fields.some((field) => field.key === key)) continue;
      fields.push({
        key, kind: asText(field.kind) ?? 'unknown', label: redact(asText(field.label) ?? key),
        required: field.required === true, advanced: field.advanced === true,
        group: typeof field.group === 'string' ? redact(field.group) : undefined,
        help: typeof field.help === 'string' ? redact(field.help) : undefined,
      });
    }
  }
  const settings = record(data.settings);
  const visible: [string, SettingValue][] = [];
  for (const { key, kind } of fields) {
    const value = settings?.[key];
    if (kind === 'secret') visible.push([key + '_set', settings?.[key + '_set'] === true]);
    if (kind === 'bool' && typeof value === 'boolean') visible.push([key, value]);
    if ((kind === 'text' || kind === 'url') && (typeof value === 'string' || value === null)) visible.push([key, value]);
    if (kind === 'integer' && typeof value === 'number' && Number.isSafeInteger(value)) visible.push([key, value]);
    if (kind === 'decimal' && typeof value === 'number' && Number.isFinite(value)) visible.push([key, value]);
    if (kind === 'integer_list' && Array.isArray(value)) visible.push([key, value.filter(Number.isSafeInteger)]);
    if (kind === 'string_list' && Array.isArray(value)) visible.push([key, value.filter((item) => typeof item === 'string')]);
  }
  const holder = record(data.holder);
  const pid = timestamp(holder?.pid);
  const identity = record(data.identity);
  const username = asText(identity?.username ?? data.identity);
  return {
    name,
    label: redact(asText(data.label) ?? name),
    configured: data.configured === true,
    enabled: data.enabled === true,
    state: asText(data.state) ?? 'unknown',
    detail: typeof data.detail === 'string' ? redact(data.detail) : null,
    since: timestamp(data.since),
    holder: pid !== null && Number.isSafeInteger(pid) && pid > 0
      ? { pid, host: asText(holder?.host) ?? 'unknown', started_at: timestamp(holder?.started_at) } : null,
    identity: identity || username !== null ? { username: username === null ? null : redact(username) } : null,
    retry_at: timestamp(data.retry_at),
    pending_reload: data.pending_reload === true,
    settings: Object.fromEntries(visible),
    fields,
    recent: Array.isArray(data.recent) ? data.recent.flatMap((item) => {
      const entry = record(item);
      const at = timestamp(entry?.at);
      return at !== null && typeof entry?.text === 'string'
        ? [{ at, level: redact(asText(entry.level) ?? 'info'), text: redact(entry.text) }] : [];
    }) : [],
  };
}

export function readChannels(value: unknown, redact: Redact): Channels {
  const data = record(value);
  const items = Array.isArray(value) ? value : data?.channels;
  if (!Array.isArray(items)) throw new RpcError('后端返回了无效的通道列表');
  return {
    revision: asText(data?.revision),
    config_error: typeof data?.config_error === 'string' ? redact(data.config_error).replace(/\s+/g, ' ').trim() : null,
    channels: items.map((item) => readChannel(item, redact)).filter((channel) => channel !== null),
  };
}

export function readSavedChannel(value: unknown, redact: Redact): SavedChannel {
  const data = record(value);
  const channel = readChannel(data?.channel, redact);
  const revision = asText(data?.revision);
  if (!channel || !revision) throw new RpcError('后端返回了无效的通道保存结果');
  return { channel, revision };
}

export function readRestartedChannel(value: unknown, redact: Redact): SavedChannel | null {
  const data = record(value);
  return data && Object.hasOwn(data, 'channel') ? readSavedChannel(data, redact) : null;
}

export function readEvent(value: Record<string, unknown>, redact: Redact): ProtocolEvent | null {
  if (typeof value.event !== 'string' || !eventNames.has(value.event)) return null;
  switch (value.event) {
    case 'ready': return { event: 'ready', ...readStatus(value), channels: readChannels(value.channels, redact) };
    case 'channel': {
      const channel = readChannel(value.channel ?? value, redact);
      return channel ? { event: 'channel', ...channel } : null;
    }
    case 'fatal': return { event: 'fatal', error: redact(asText(value.error) ?? '后端启动失败') };
    default: return value as ProtocolEvent;
  }
}

export function withChannel(current: Channels | null, channel: Channel): Channels {
  const { channels, ...metadata } = current ?? { revision: null, config_error: null, channels: [] };
  return {
    ...metadata,
    channels: channels.some((item) => item.name === channel.name)
      ? channels.map((item) => item.name === channel.name ? channel : item)
      : [...channels, channel],
  };
}
