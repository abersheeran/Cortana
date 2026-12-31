import { revealLabel } from '../platform';
import { useEffect, useMemo, useRef, useState } from 'react';
import type { CodeSession, Task } from '../../shared/protocol.js';
import { api } from '../api';
import { Badge, Confirm, CopyButton, Empty, ErrorLine, Fields, HeaderActions, Icon, Markdown, useResource, type Notify } from '../components';
import { codeAgentResumeCommand, dateTime, errorText, originLabel, relativeTime, repeatInterval } from '../format';
import type { TasksState } from '../tasks';
import { TaskTraceLoader, TurnProgress } from './progress';

export const taskKind = { at: '定时', delay: '延时', now: '后台' };
export const loadTasks = () => api.request('tasks');
const loadSessions = () => api.request('code_sessions');

const taskFilters = { all: '全部', attention: '需关注', active: '进行中', planned: '已安排' };
type Filter = keyof typeof taskFilters;
const pageSize = 40;

function taskGroup(task: Task, approvals?: ReadonlyMap<number, string>) {
  if (approvals?.has(task.id)) return 'attention';
  if (task.running) return task.active_run?.waiting_approval || task.active_run?.pending_approvals ? 'attention' : 'active';
  return task.retry || task.pending_delivery ? 'attention' : 'planned';
}

const rank = { attention: 0, active: 1, planned: 2 };

function due(task: Task) {
  if (task.running) return task.active_run?.started_at ?? task.created;
  return task.retry?.next_retry ?? task.next ?? Infinity;
}

function TaskPrompt({ text, focused }: { text: string; focused: boolean }) {
  const [open, setOpen] = useState(focused);
  return <details className="task-prompt" open={open} onToggle={(event) => setOpen(event.currentTarget.open)}>
    <summary><span className="task-preview">{text}</span><span className="task-expanded">任务说明</span><Icon name="down" /></summary>
    {open && <Markdown text={text} />}
  </details>;
}

/** Start an editable request. Only the owner can send it from the conversation. */
export function TaskStarters({ onChoose }: { onChoose: (text: string) => void }) {
  return <div className="task-starters">
    <button type="button" className="button" onClick={() => onChoose('明天上午 9 点提醒我')}><Icon name="clock" />定时提醒</button>
    <button type="button" className="button" onClick={() => onChoose('每天早上 9 点帮我')}><Icon name="repeat" />每日安排</button>
    <button type="button" className="button" onClick={() => onChoose('请在后台帮我')}><Icon name="tasks" />后台任务</button>
  </div>;
}

export function TasksScreen({
  timezone, notify, actions, onCompose, taskFocus, approvals, onReview,
  tasksState, tasksError = '', tasksLoading = false, refreshTasks, ready = true,
}: {
  timezone: string; notify: Notify; actions: HTMLElement | null; onCompose?: (text: string) => void;
  taskFocus?: number; approvals?: ReadonlyMap<number, string>; onReview?: (id: string) => void;
  tasksState?: TasksState; tasksError?: string; tasksLoading?: boolean; refreshTasks?: () => Promise<unknown>; ready?: boolean;
}) {
  const managed = tasksState !== undefined && refreshTasks !== undefined;
  const resource = useResource(loadTasks, 10_000, !managed);
  useEffect(() => {
    if (!managed || !ready) return;
    void refreshTasks();
    const timer = window.setInterval(() => void refreshTasks(), 10_000);
    return () => window.clearInterval(timer);
  }, [managed, ready, refreshTasks]);
  const loaded = managed ? tasksState.loaded : resource.data !== null;
  const tasks = managed ? tasksState.tasks : resource.data?.tasks ?? [];
  const error = managed ? tasksError : resource.error;
  const loading = managed ? tasksLoading : resource.loading;
  const refresh = managed ? refreshTasks : resource.refresh;
  const [confirm, setConfirm] = useState<Task | null>(null);
  const [cancelling, setCancelling] = useState<number | null>(null);

  const [creating, setCreating] = useState(false);
  const [filter, setFilter] = useState<Filter>('all');
  const [query, setQuery] = useState(taskFocus == null ? '' : '#' + taskFocus);
  const [limit, setLimit] = useState(pageSize);
  const scroller = useRef<HTMLElement>(null);
  const { counts, matches } = useMemo(() => {
    const counts = { all: tasks.length, attention: 0, active: 0, planned: 0 };
    const term = query.trim().toLocaleLowerCase();
    const exactId = /^#\d+$/.test(term);
    const matches = tasks.filter((task) => {
      const group = taskGroup(task, approvals);
      counts[group]++;
      if (filter !== 'all' && group !== filter) return false;
      if (exactId) return term === '#' + task.id;
      return !term || [`任务 #${task.id}`, task.prompt, originLabel(task.origin), taskKind[task.start]]
        .some((field) => field.toLocaleLowerCase().includes(term));
    }).sort((a, b) => rank[taskGroup(a, approvals)] - rank[taskGroup(b, approvals)]
      || due(a) - due(b) || a.id - b.id);
    return { counts, matches };
  }, [filter, tasks, query, approvals]);

  function resetList() {
    setLimit(pageSize);
    if (scroller.current) scroller.current.scrollTop = 0;
  }

  async function cancel(task: Task) {
    if (!task.cancellable) return;
    setConfirm(null);
    setCancelling(task.id);
    try {
      const result = await api.request('task_cancel', { id: task.id });
      notify(result.cancelled ? `任务 #${task.id} 已取消` : '该任务已结束');
      await refresh();
    } catch (reason) {
      notify(errorText(reason), true);
    } finally {
      setCancelling(null);
    }
  }

  return <section className="pane-scroll work-list" aria-label="任务列表" ref={scroller}>
    <HeaderActions target={actions}>
      <button className="button" onClick={() => void refresh()} disabled={loading}><Icon name="refresh" />刷新</button>
      {onCompose && <button type="button" className="button primary" aria-expanded={creating}
        onClick={() => { setCreating(!creating); resetList(); }}><Icon name="plus" />新任务</button>}
    </HeaderActions>
    {onCompose && creating && <section className="surface task-start">
      <h2>想让我做什么？</h2>
      <p>选择一个开头，在对话里补充细节后发送。</p>
      <TaskStarters onChoose={onCompose} />
    </section>}
    {tasks.length > 0 && <div className="work-toolbar">
      <div className="task-filters" role="group" aria-label="按状态筛选">
        {(Object.keys(taskFilters) as Filter[]).map((key) => <button key={key} type="button"
          aria-pressed={filter === key} onClick={() => { setFilter(key); resetList(); }}>
          {taskFilters[key]}<span>{counts[key]}</span>
        </button>)}
      </div>
      <label className="search-input"><Icon name="search" /><input type="search" aria-label="搜索任务"
        placeholder="搜索任务、编号或来源" value={query} onChange={(event) => { setQuery(event.target.value); resetList(); }} /></label>
    </div>}
    <ErrorLine>{error}</ErrorLine>
    {!loaded && loading && <Empty loading>载入任务…</Empty>}
    {loaded && !tasks.length && !creating && <div className="surface work-empty">
      <Icon name="tasks" /><h2>目前没有待执行的任务。</h2>
      {onCompose && <><p>可以在对话中告诉我什么时候做什么。</p><TaskStarters onChoose={onCompose} /></>}
    </div>}
    {tasks.length > 0 && !matches.length && <div className="surface work-empty">
      <Icon name="search" /><h2>{query.trim() ? '没有匹配的任务' : '这里暂时没有任务'}</h2>
      <button className="button quiet" onClick={() => { setQuery(''); setFilter('all'); resetList(); }}>查看全部任务</button>
    </div>}
    {matches.slice(0, limit).map((task) => {
      const run = task.active_run;
      const retry = !task.running && !task.pending_delivery ? task.retry : undefined;
      const next = retry?.next_retry ?? task.next;
      const badgeText = task.running
        ? (run?.waiting_approval ? '等待确认' : run?.delivering ? '投递中' : '运行中')
        : task.pending_delivery ? '待投递' : retry ? '等待重试' : '等待执行';
      const approval = approvals?.get(task.id);
      const group = taskGroup(task, approvals);
      const attention = group === 'attention';
      const time = task.running ? run?.started_at : task.pending_delivery ? null : next;
      return <article className="surface task-card" key={task.id} data-task-id={task.id}>
        <span className="item-icon" data-group={group}><Icon name={attention ? 'attention'
          : task.running ? 'active' : task.every_minutes ? 'repeat' : 'clock'} /></span>
        <TaskPrompt text={task.prompt} focused={taskFocus === task.id} />
        <div className="task-metadata">
          <h2>任务 #{task.id}</h2>
          <p className="card-subtitle">{originLabel(task.origin)} · {taskKind[task.start]}
            {task.every_minutes != null && ' · ' + repeatInterval(task.every_minutes)}
          </p>
        </div>
        <div className="task-status">
          <Badge tone={run?.waiting_approval || task.pending_delivery || retry ? 'warning' : task.running ? 'accent' : ''}>{badgeText}</Badge>
          {time != null && <div className="task-time">
            <span>{retry ? '下次重试' : task.running ? '开始于' : '下次执行'}</span>
            <time dateTime={new Date(time).toISOString()}>{dateTime(time, timezone)}</time>
          </div>}
        </div>
        {retry && <div className="task-callout" data-tone="warning">
          <Icon name="attention" />
          <div className="grow"><strong>第 {retry.attempts}/{retry.max_attempts} 次失败，等待重试：</strong><p>{retry.error}</p></div>
        </div>}
        {task.running && run && (run.waiting_approval || run.pending_approvals > 0) && <div className="task-callout task-approval-note">
          <Icon name="shield" />
          <span className="grow">{run.waiting_approval ? '任务正在等待你的答复。'
            : <>有 <strong>{run.pending_approvals} 项待确认审批</strong>，任务仍在后台继续执行。</>}</span>
        </div>}
        {task.running && run && <div className="task-live-progress">
          <TurnProgress
            trace={{ status: 'running', started_at: run.started_at, usage: run.usage, steps: run.steps }}
            timezone={timezone}
            waiting={run.waiting_approval}
            delivering={!!run.delivering}
            pendingApprovals={run.pending_approvals}
            resumed={run.resumed}
            defaultOpen={taskFocus === task.id || counts.active + counts.attention <= 3}
            ariaLabel={`任务 #${task.id} 执行进度`}
          />
        </div>}
        {!task.running && task.has_history && <div className="task-history-trace">
          <TaskTraceLoader taskId={task.id} timezone={timezone} label="查看最近执行步骤" showOutcome />
        </div>}
        {(task.cancellable || (approval && onReview)) && <div className="actions end">
          {approval && onReview && <button className="button primary" onClick={() => onReview(approval)}>
            <Icon name="shield" />查看待确认请求</button>}
          {task.cancellable && <button className="button quiet danger-text" onClick={() => setConfirm(task)} disabled={cancelling === task.id}>取消任务</button>}
        </div>}
      </article>;
    })}
    {limit < matches.length && <button type="button" className="button more-rows" onClick={() => setLimit(limit + pageSize)}>
      显示更多任务（还有 {matches.length - limit} 项）</button>}
    {confirm && <Confirm title={`取消任务 #${confirm.id}？`} action="取消任务" onCancel={() => setConfirm(null)}
      onConfirm={() => void cancel(confirm)}>如果任务正在运行，会同时停止本次执行。</Confirm>}
  </section>;
}

function ResumeCommand({ session }: { session: CodeSession }) {
  if (session.agent === 'dsh') {
    return <CopyButton label="复制续接提示" text={`请用 DeepSeek Harness 继续会话 ${session.id}。`} />;
  }
  const text = codeAgentResumeCommand(session.agent, session.cwd, session.id);
  return text ? <CopyButton label="复制继续命令" text={text} /> : null;
}

export function ClaudeScreen({ notify, actions, configure }: { notify: Notify; actions: HTMLElement | null; configure: () => void }) {
  const { data, error, loading, refresh } = useResource(loadSessions, 10_000);
  const [query, setQuery] = useState('');
  const [limit, setLimit] = useState(pageSize);
  const [filter, setFilter] = useState('');
  const term = query.trim().toLocaleLowerCase();
  const agents = data?.agents.filter((a) => a.enabled) ?? [];
  const active = agents.some((a) => a.id === filter) ? filter : '';
  const sessions = data?.sessions.filter(({ title, cwd, id, agent, agent_label }) => (!active || agent === active)
    && (!term || [title, cwd, id, agent_label, agent].some((field) => field.toLocaleLowerCase().includes(term)))) ?? [];
  return <section className="pane-scroll session-list" aria-label="Code Agent 会话">
    <HeaderActions target={actions}>
      <button className="button quiet icon-button" title="配置 Code Agent" aria-label="配置 Code Agent" onClick={configure}><Icon name="settings" /></button>
      <button className="button" disabled={loading} onClick={() => void refresh()}><Icon name="refresh" />刷新</button>
    </HeaderActions>
    <ErrorLine>{error}</ErrorLine>
    {!data && loading && <Empty loading>载入会话…</Empty>}
    {data && !data.enabled && <div className="surface work-empty"><Icon name="code" /><h2>Code Agent 尚未启用</h2>
      <button className="button primary" onClick={configure}>前往设置</button></div>}
    {data?.enabled && !data.sessions.length && <Empty>还没有 Code Agent 会话。</Empty>}
    {!!data?.sessions.length && <div className="work-toolbar">
      {agents.length > 1 && <div className="task-filters" role="group" aria-label="按代理筛选">
        {[{ id: '', label: '全部' }, ...agents].map(({ id, label }) => <button key={id} type="button"
          aria-pressed={active === id} onClick={() => { setFilter(id); setLimit(pageSize); }}>{label}</button>)}
      </div>}
      <span className="meta session-count" role="status">{sessions.length} 个会话 · {sessions.filter((session) => session.running).length} 个运行中</span>
      <label className="search-input"><Icon name="search" /><input type="search" aria-label="搜索会话"
        placeholder="搜索标题、目录、代理或会话 ID" value={query} onChange={(event) => { setQuery(event.target.value); setLimit(pageSize); }} /></label>
    </div>}
    {!!data?.sessions.length && !sessions.length && <Empty>没有匹配的会话。</Empty>}
    {sessions.slice(0, limit).map((session) => <details className="surface session-card" key={session.agent + ':' + session.id} open={(data?.sessions.length ?? 0) <= 2}>
      <summary className="row-heading card-header">
        <span className="item-icon"><Icon name="code" /></span>
        <div className="grow"><h2>{session.title || '未命名会话'}</h2>
          <p className="meta path" title={session.cwd}>{session.cwd.split(/[\\/]/).filter(Boolean).at(-1) || session.cwd}</p>
        </div>
        <Badge>{session.agent_label}</Badge>
        <Badge tone={session.running ? 'accent' : ''}>{session.running ? '运行中' : '空闲'}</Badge>
        <Icon name="down" />
      </summary>
      <Fields rows={[
        ['最近使用', relativeTime(session.last_used)], ['轮数', String(session.turns)],
        ['上下文', session.context_tokens == null ? '—' : session.context_tokens.toLocaleString('zh-CN') + ' token'],
      ]} />
      <dl className="session-summaries">
        <div><dt>工作目录</dt><dd><code>{session.cwd}</code></dd></div>
        {session.last_request != null && <div><dt>最近请求</dt><dd>{session.last_request}</dd></div>}
        {session.last_reply != null && <div><dt>最近回复</dt><dd>{session.last_reply}</dd></div>}
      </dl>
      <div className="actions">
        <CopyButton label="复制会话 ID" text={session.id} />
        <ResumeCommand session={session} />
        <button className="button quiet" onClick={() => void api.reveal({ kind: 'session', id: session.id, agent: session.agent })
          .catch((reason) => notify(errorText(reason), true))}><Icon name="folder" /> {revealLabel}</button>
      </div>
    </details>)}
    {limit < sessions.length && <button type="button" className="button more-rows" onClick={() => setLimit(limit + pageSize)}>
      显示更多会话（还有 {sessions.length - limit} 个）</button>}
  </section>;
}
