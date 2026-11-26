import { useState } from 'react';
import type { Task } from '../../shared/protocol.js';
import { api } from '../api';
import { Badge, Confirm, CopyButton, Empty, ErrorLine, Fields, Icon, Markdown, TopicTag, useResource, type Notify } from '../components';
import { dateTime, errorText, originLabel, relativeTime, repeatInterval, shellQuote } from '../format';

const taskKind = { at: '定时', delay: '延时', now: '后台' };
const loadTasks = () => api.request('tasks');
const loadSessions = () => api.request('claude_sessions');

export function TasksScreen({ timezone, notify }: { timezone: string; notify: Notify }) {
  const { data, error, loading, refresh } = useResource(loadTasks, 10_000);
  const [confirm, setConfirm] = useState<Task | null>(null);
  const [cancelling, setCancelling] = useState<number | null>(null);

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

  return <div className="pane-scroll"><div className="pane">
    <div className="list-toolbar">
      <span>{data ? `${data.tasks.length} 项任务 · UTC${timezone}` : '计划与后台任务'}</span>
      <button className="button" onClick={() => void refresh()} disabled={loading}><Icon name="refresh" /> 刷新</button>
    </div>
    <ErrorLine>{error}</ErrorLine>
    {!data && loading && <Empty>载入任务…</Empty>}
    {data && !data.tasks.length && <Empty>目前没有待执行的任务。</Empty>}
    {data?.tasks.map((task) => <article className="surface task-card" key={task.id}>
      <div className="row-heading">
        <span className="item-icon"><Icon name="tasks" /></span>
        <div className="grow">
          <h2>任务 #{task.id}</h2>
          <div className="tags"><Badge tone="accent">{taskKind[task.start]}</Badge><Badge>{originLabel(task.origin)}</Badge>
            <TopicTag topic={task.topic} title={task.topic_title} />
            {task.every_minutes != null && <span>{repeatInterval(task.every_minutes)}</span>}
            {task.running && <Badge tone="accent">运行中</Badge>}</div>
        </div>
        <div className="task-time"><span>下次运行</span><strong>{task.next == null && task.start === 'now' ? '立即' : dateTime(task.next, timezone)}</strong></div>
      </div>
      <details className="task-prompt">
        <summary><span className="task-preview">{task.prompt}</span><span className="task-expanded">任务说明</span></summary>
        <Markdown text={task.prompt} />
      </details>
      {task.cancellable && <div className="actions end">
        <button className="button quiet danger-text" onClick={() => setConfirm(task)} disabled={cancelling === task.id}>取消任务</button>
      </div>}
    </article>)}
    {confirm && <Confirm title={`取消任务 #${confirm.id}？`} action="取消任务" onCancel={() => setConfirm(null)}
      onConfirm={() => void cancel(confirm)}>如果任务正在运行，会同时停止本次执行。</Confirm>}
  </div></div>;
}

export function ClaudeScreen({ notify }: { notify: Notify }) {
  const { data, error, loading, refresh } = useResource(loadSessions, 10_000);
  return <div className="pane-scroll"><div className="pane">
    <div className="list-toolbar"><span>{data?.enabled ? `${data.sessions.length} 个会话` : '本机 Claude Code 会话'}</span>
      <button className="button" disabled={loading} onClick={() => void refresh()}><Icon name="refresh" /> 刷新</button>
    </div>
    <ErrorLine>{error}</ErrorLine>
    {!data && loading && <Empty>载入会话…</Empty>}
    {data && !data.enabled && <Empty>Claude Code 尚未启用。在配置文件中添加 [claude_code] 后重启后端即可使用。</Empty>}
    {data?.enabled && !data.sessions.length && <Empty>还没有 Claude Code 会话。</Empty>}
    {data?.sessions.map((session) => <article className="surface session-card" key={session.id}>
      <div className="row-heading">
        <span className="item-icon"><Icon name="code" /></span>
        <div className="grow"><h2>{session.title || '未命名会话'}</h2><p className="meta path">{session.cwd}</p></div>
        {session.running && <Badge tone="accent">运行中</Badge>}
      </div>
      <Fields rows={[
        ['最近使用', relativeTime(session.last_used)], ['轮数', String(session.turns)],
        ['上下文', session.context_tokens == null ? '—' : session.context_tokens.toLocaleString('zh-CN') + ' token'],
      ]} />
      {(session.last_request != null || session.last_reply != null) && <dl className="session-summaries">
        {session.last_request != null && <div><dt>最近请求</dt><dd>{session.last_request}</dd></div>}
        {session.last_reply != null && <div><dt>最近回复</dt><dd>{session.last_reply}</dd></div>}
      </dl>}
      <div className="actions">
        <CopyButton label="复制会话 ID" text={session.id} />
        <CopyButton label="复制继续命令" text={`cd ${shellQuote(session.cwd)} && claude --resume ${shellQuote(session.id)}`} />
        <button className="button quiet" onClick={() => void api.reveal({ kind: 'session', id: session.id })
          .catch((reason) => notify(errorText(reason), true))}><Icon name="folder" /> 在访达中显示</button>
      </div>
    </article>)}
  </div></div>;
}
