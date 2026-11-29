import { useEffect, useRef, useState, type RefObject } from 'react';
import type { Answer } from '../../shared/protocol.js';
import { Badge, duringComposition, ErrorLine, Icon, PromptHtml, useClock, useResource } from '../components';
import { promptKey, turnStartedAt, type Owner, type PromptCard, type Turn } from '../conversation';
import { errorText, originLabel } from '../format';
import { runningDuration, runningLabel } from './progress';
import { loadTasks, taskKind } from './work';

function OpenPromptCard({ prompt, answer, disabled }: {
  prompt: PromptCard; answer: (id: string, choice: Answer) => Promise<void>; disabled: boolean;
}) {
  const [text, setText] = useState('');
  const [error, setError] = useState('');
  const composing = useRef(false);
  const submit = (value: Answer) => {
    setError('');
    void answer(prompt.prompt_id, value).then(() => {
      if ('text' in value) setText('');
    }).catch((reason) => setError(errorText(reason)));
  };
  return <article className="prompt-card" aria-label="待确认请求" aria-busy={disabled}>
    {prompt.source && 'task' in prompt.source && <Badge tone="warning">任务 #{prompt.source.task}</Badge>}
    <PromptHtml html={prompt.html} />
    {prompt.buttons.map((row, index) => <div className="actions prompt-options" key={index}>
      {row.map((button) => <button key={button.data} type="button"
        className={'button ' + (button.data === 'allow' ? 'primary' : button.data === 'deny' ? 'quiet deny' : '')}
        disabled={disabled} onClick={() => submit({ button: button.data })}>{button.label}</button>)}
    </div>)}
    <form className="prompt-answer" onSubmit={(event) => {
      event.preventDefault();
      if (text.trim() && !disabled && !composing.current) submit({ text });
    }}>
      <input aria-label="文字答复" title={prompt.hint} placeholder={prompt.hint || '输入文字答复'}
        value={text} disabled={disabled} onChange={(event) => setText(event.target.value)}
        onCompositionStart={() => { composing.current = true; }}
        onCompositionEnd={() => { composing.current = false; }}
        onKeyDown={(event) => { if (event.key === 'Enter' && duringComposition(event, composing.current)) event.preventDefault(); }} />
      <button className="button" type="submit" disabled={disabled || !text.trim()}>回复</button>
    </form>
    <ErrorLine>{error}</ErrorLine>
  </article>;
}

export function StopRepliesButton({ stopping, onStop, compact = false }: {
  stopping: boolean; onStop: () => void; compact?: boolean;
}) {
  return <button type="button" className="button stop-button" disabled={stopping} aria-label="停止"
    aria-keyshortcuts="Meta+." title="停止回复 · ⌘." onClick={onStop}>
    <Icon name="stop" />{stopping ? '正在停止…' : '停止'}{!compact && <kbd>⌘.</kbd>}
  </button>;
}

function ownerSummary(owner: Owner | undefined, fallback: string) {
  const line = owner?.text.trim().split(/\r?\n/, 1)[0];
  return line || owner?.attachments?.[0]?.name || fallback;
}

export function ActivityRail({ open, pending, promptsRef, answer, answering, replies, runningTasks, organizingMemory,
  canStop, stopping, onStopAll, onStopTurn, onJump, onTasks, onMemory, onCollapse }: {
  open: boolean; pending: PromptCard[]; promptsRef: RefObject<HTMLElement | null>;
  answer: (id: string, choice: Answer) => Promise<void>; answering: string[];
  replies: { runningTurns: Turn[]; queuedOwners: Owner[]; queuedCount: number;
    owners: ReadonlyMap<string, Owner>; waitingTurns: ReadonlySet<string> };
  runningTasks: number; organizingMemory: boolean; canStop: boolean; stopping: boolean;
  onStopAll: () => void; onStopTurn: (turn: string) => void; onJump: (id: string) => void;
  onTasks: () => void; onMemory: () => void; onCollapse: () => void;
}) {
  const { runningTurns, queuedOwners, queuedCount, owners, waitingTurns } = replies;
  const { data, error, refresh } = useResource(loadTasks, 10_000, runningTasks > 0);
  const previousRunningTasks = useRef(runningTasks);
  useEffect(() => {
    if (runningTasks > 0 && previousRunningTasks.current > 0 && runningTasks !== previousRunningTasks.current) {
      void refresh();
    }
    previousRunningTasks.current = runningTasks;
  }, [runningTasks, refresh]);
  const now = useClock(open && runningTurns.length > 0);
  if (!open) return null;
  const activeTasks = error ? [] : data?.tasks.filter((task) => task.running) ?? [];
  const hasReplies = runningTurns.length > 0 || queuedCount > 0;
  const replyCounts = [runningTurns.length > 0 && `${runningTurns.length} 条进行中`, queuedCount > 0 && `${queuedCount} 条排队`]
    .filter(Boolean).join(' · ');
  const hasOtherActivity = hasReplies || runningTasks > 0 || organizingMemory;

  return <aside className="activity-rail" aria-label="右侧活动栏">
    <header className="activity-header">
      <h2>{pending.length > 0 && !hasOtherActivity ? '等你确认' : '正在处理'}</h2>
      <button type="button" className="button quiet icon-button" aria-label="收起活动栏" title="收起活动栏"
        onClick={onCollapse}><Icon name="panelRight" /></button>
    </header>
    <div className="activity-body">
      {pending.length > 0 && <section className="activity-section activity-prompts" aria-label="待确认" ref={promptsRef} tabIndex={-1}>
        <h3><Icon name="shield" />等你确认<Badge tone="warning">{pending.length}</Badge></h3>
        {pending.map((prompt) => <OpenPromptCard key={promptKey(prompt.prompt_id)}
          prompt={prompt} answer={answer} disabled={answering.includes(prompt.prompt_id)} />)}
      </section>}
      {hasReplies && <section className="activity-section" aria-label="正在回复">
        <header className="activity-section-head">
          <div className="grow"><h3>正在回复</h3><p className="meta">{replyCounts}</p></div>
          {canStop && <StopRepliesButton stopping={stopping} onStop={onStopAll} />}
        </header>
        {runningTurns.map((turn) => {
          const summary = ownerSummary(owners.get(turn.id), '进行中的回复');
          const status = runningLabel(turn.steps.at(-1), waitingTurns.has(turn.id), !!turn.text);
          const duration = runningDuration(Math.max(0, now - turnStartedAt(turn))) || '0s';
          return <article className="activity-card activity-reply" key={turn.id}>
            <button type="button" className="activity-jump" onClick={() => onJump(turn.key)}>
              <span className="activity-summary" title={summary}>{summary}</span>
              <span className="activity-reply-status">
                <span className="activity-state" title={status}>{status}</span><span className="activity-duration">{duration}</span>
              </span>
            </button>
            <button type="button" className="button quiet icon-button" aria-label="停止此回复" title="停止此回复"
              disabled={stopping} onClick={() => onStopTurn(turn.id)}><Icon name="stop" /></button>
          </article>;
        })}
        {queuedOwners.map((owner) => {
          const summary = ownerSummary(owner, '排队中的消息');
          return <article className="activity-card activity-queued" key={owner.id}>
            <span className="activity-summary" title={summary}>{summary}</span><Badge>排队中</Badge>
            <button type="button" className="button quiet icon-button" aria-label="取消排队" title="取消排队"
              disabled={stopping} onClick={() => onStopTurn(owner.id)}><Icon name="close" /></button>
          </article>;
        })}
        {queuedCount > 0 && queuedOwners.length === 0 && <p className="meta">{queuedCount} 条消息排队中</p>}
      </section>}
      {runningTasks > 0 && <section className="activity-section" aria-label="后台任务">
        <header className="activity-section-head">
          <div className="grow"><h3>后台任务</h3>{activeTasks.length === 0 && <p className="meta">{runningTasks} 项任务运行中</p>}</div>
          <button type="button" className="button quiet activity-link" onClick={onTasks}>查看任务</button>
        </header>
        {activeTasks.map((task) => <article className="activity-card activity-task" key={task.id}>
          <h4>任务 #{task.id}</h4>
          <p className="meta">{originLabel(task.origin)} · {taskKind[task.start]}</p>
          <p className="task-preview">{task.prompt}</p>
        </article>)}
      </section>}
      {organizingMemory && <section className="activity-section activity-memory" aria-label="记忆整理">
        <header className="activity-section-head">
          <h3><span className="activity-pulse" aria-hidden="true" />正在整理记忆</h3>
          <button type="button" className="button quiet activity-link" onClick={onMemory}>查看记忆</button>
        </header>
        <p className="meta">核对近期记录并更新长期笔记</p>
      </section>}
    </div>
  </aside>;
}
