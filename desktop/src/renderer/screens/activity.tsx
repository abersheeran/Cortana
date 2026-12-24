import { shortcut, ariaShortcut } from '../platform';
import { Fragment, useEffect, useRef, useState, type RefObject } from 'react';
import { activityRailBounds } from '../../shared/desktop.js';
import type { Answer, StepTrace, Task, TokenUsage } from '../../shared/protocol.js';
import { Badge, duringComposition, ErrorLine, Icon, PromptHtml, useClock, useResource } from '../components';
import { promptKey, turnStartedAt, type Owner, type PromptCard, type Turn } from '../conversation';
import { compactPath, errorText, formatDuration, formatTokens, originLabel } from '../format';
import { ResizeHandle } from '../navigation';
import type { TasksState } from '../tasks';
import {
  activityStatus, contextLabel, latestTaskActivity, recallBadgeLabel, runningDuration, runningLabel,
  stepLabel, taskActivityLine, taskStatusLabel, taskStatusParts, toolStatus, turnLiveDetail,
} from './progress';
import { recallInfo, summarizeRecall } from './recall';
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
  return <article className="prompt-card" id={'approval:' + prompt.prompt_id} tabIndex={-1} aria-label="待确认请求" aria-busy={disabled}>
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
    aria-keyshortcuts={ariaShortcut('.')} title={'停止回复 · ' + shortcut('.')} onClick={onStop}>
    <Icon name="stop" />{stopping ? '正在停止…' : '停止'}{!compact && <kbd>{shortcut('.')}</kbd>}
  </button>;
}

function ownerSummary(owner: Owner | undefined, fallback: string) {
  const line = owner?.text.trim().split(/\r?\n/, 1)[0];
  return line || owner?.attachments?.[0]?.name || fallback;
}

function ActivityTaskCard({ task, now, onTasks }: {
  task: Task; now: number; onTasks: (task?: number) => void;
}) {
  const [open, setOpen] = useState(false);
  const run = task.active_run;
  const duration = run ? runningDuration(Math.max(0, now - run.started_at)) || '0s' : '';
  const steps = run?.steps ?? [];
  const hasSteps = steps.length > 0;
  const activeStep = steps.at(-1);
  const statusText = taskStatusLabel(run);
  const statusParts = taskStatusParts(run);
  const subActivity = taskActivityLine(run);
  const activeActivity = latestTaskActivity(run);
  const activeSubTool = activeActivity && activeActivity.kind !== 'note' ? activeActivity : undefined;
  const activeSubState = activeSubTool && activeSubTool.status !== 'running' && activeSubTool.status !== 'done'
    ? (activityStatus[activeSubTool.status] ?? activeSubTool.status)
    : undefined;
  const activeSubTarget = activeSubTool?.summary ? compactPath(activeSubTool.summary, 42) : '';
  const detail = run ? turnLiveDetail(activeStep, false, !!run.delivering) : undefined;
  const liveRaw = subActivity ?? (detail?.kind === 'tool' ? detail.tool.summary : detail?.latestLine) ?? '';
  const liveDisplay = liveRaw ? compactPath(liveRaw, 42) : '';
  const recall = run ? summarizeRecall(steps.flatMap((step) => step.tools)) : undefined;
  const recallBadge = recallBadgeLabel(recall);
  const toolErrors = steps.reduce((count, step) => count + step.tools.filter((tool) => tool.status === 'error').length, 0);
  const errors = steps.reduce((count, step) => count + Number(step.status === 'error'), toolErrors);
  const hasBadges = Boolean(
    run?.waiting_approval
    || (run && !run.waiting_approval && run.delivering)
    || (run && !run.waiting_approval && run.pending_approvals > 0)
    || run?.resumed
    || recallBadge
    || errors > 0,
  );
  const usage = open && run ? (run.usage ?? steps.reduce<TokenUsage | undefined>((total, step) => step.usage ? {
    input_tokens: (total?.input_tokens ?? 0) + step.usage.input_tokens,
    output_tokens: (total?.output_tokens ?? 0) + step.usage.output_tokens,
  } : total, undefined)) : undefined;

  return <article className="activity-card activity-task" data-task-id={task.id}>
    <div className="activity-task-head">
      <h4>任务 #{task.id}</h4>
      <span className="meta">{originLabel(task.origin)} · {taskKind[task.start]}</span>
      {duration && <span className="activity-duration">{duration}</span>}
    </div>
    <button className="activity-task-link" type="button" title={task.prompt}
      aria-label={`查看任务 #${task.id} 详情`} onClick={() => onTasks(task.id)}>
      <span className="task-preview">{task.prompt}</span><Icon name="arrow" />
    </button>
    {hasBadges && <div className="activity-task-badges">
      {run?.waiting_approval && <Badge tone="warning">等待确认</Badge>}
      {run && !run.waiting_approval && run.delivering && <Badge tone="warning">投递中</Badge>}
      {run && !run.waiting_approval && run.pending_approvals > 0 &&
        <Badge tone="warning">{run.pending_approvals} 项待确认</Badge>}
      {run?.resumed && <Badge>中断后继续</Badge>}
      {recall && recallBadge && <span className="progress-recall-badge" data-recall-state={recall.state} title={recallBadge}>
        <Icon name="memory" />{recallBadge}
      </span>}
      {errors > 0 && <Badge tone="danger">{errors} 项出错</Badge>}
    </div>}
    {(Boolean(run) || task.running) && <section className="activity-task-monitor" data-open={open}
      data-waiting={run?.waiting_approval ? 'true' : undefined}
      data-has-errors={errors > 0 ? 'true' : undefined}
      aria-label={`任务 #${task.id} 执行进度`}>
      <button className="activity-task-toggle progress-toggle" type="button"
        aria-expanded={open} disabled={!hasSteps} onClick={() => setOpen((value) => !value)}>
        <span className="activity-task-dot" aria-hidden="true" />
        <span className="activity-task-state" title={statusText}>
          {statusParts.step !== undefined && <span className="activity-state-step">{`第 ${statusParts.step} 步 · `}</span>}
          <span className="activity-state-action">{statusParts.action}</span>
          {statusParts.tool && <>{' '}<code className="activity-state-tool">{statusParts.tool}</code></>}
          {statusParts.tail && <span className="activity-state-action">{statusParts.tail}</span>}
        </span>
        {hasSteps && <Icon name="down" />}
      </button>
      {!open && activeSubTool && <div className="activity-task-sub" data-status={activeSubTool.status} title={subActivity ?? undefined}>
        <div className="activity-sub-head">
          <code className="activity-sub-tool">{activeSubTool.name}</code>
          {activeSubState && <>{' '}<span className="activity-sub-state">{activeSubState}</span></>}
        </div>
        {activeSubTarget && <>{' '}<p className="activity-sub-target">{activeSubTarget}</p></>}
      </div>}
      {!open && !activeSubTool && liveDisplay && <div className="activity-task-sub" title={liveRaw}>
        <p className="activity-sub-target">{liveDisplay}</p>
      </div>}
      {open && hasSteps && <>
        {usage && <p className="activity-task-usage">{formatTokens(usage)}</p>}
        {steps.map((step) => {
          const stepTime = formatDuration(step.duration_ms);
          const showStepHead = steps.length > 1 || !step.tools.length || step.compacted;
          return <Fragment key={step.step}>
            {showStepHead && <p className="activity-step-head" data-status={step.status}>
              {`第 ${step.step} 步 · ${stepLabel(step)}${stepTime ? ' · ' + stepTime : ''}${step.compacted ? ' · 已压缩' : ''}`}
            </p>}
            {step.tools.map((tool, index) => {
              const toolRecall = recallInfo(tool);
              const toolTime = formatDuration(tool.duration_ms);
              return <div className="step-tool activity-step-tool" key={`${tool.call_id}:${index}`}
                data-status={tool.status} data-kind={toolRecall ? 'memory' : 'tool'}
                data-recall-state={toolRecall?.state}>
                <div className="activity-tool-row">
                  <code title={tool.name}>{tool.name}</code>
                  {tool.summary && <span className="step-tool-summary" title={tool.summary}>{compactPath(tool.summary, 31)}</span>}
                  <span className="activity-tool-state">
                    {toolRecall?.label ?? toolStatus[tool.status]}{toolTime ? ` · ${toolTime}` : ''}
                  </span>
                </div>
                {tool.context_tokens !== undefined && <p className="activity-tool-tokens">{contextLabel(tool.context_tokens)}</p>}
                {(tool.activities ?? []).map((item) => {
                  const actDuration = item.duration_ms ? formatDuration(item.duration_ms) : '';
                  const statusLabel = activityStatus[item.status] ?? item.status;
                  return <p className="tool-activity-item" key={item.id} data-status={item.status} data-kind={item.kind}>
                    {item.kind === 'note' ? <span className="tool-activity-note">{item.summary ?? item.name}</span> : <>
                      <code className="tool-activity-name">{item.name}</code>
                      {item.summary && <span className="tool-activity-summary" title={item.summary}>{compactPath(item.summary, 31)}</span>}
                      <span className="tool-activity-status">{statusLabel}</span>
                      {actDuration && <span className="tool-activity-duration">{actDuration}</span>}
                    </>}
                  </p>;
                })}
              </div>;
            })}
            {step.error && <p className="activity-step-error">{step.error}</p>}
          </Fragment>;
        })}
      </>}
    </section>}
  </article>;
}

export function ActivityRail({ open, docked = false, width = activityRailBounds.defaultWidth, maxWidth = activityRailBounds.max,
  onDragWidth, onCommitWidth, pending, promptsRef, answer, answering, replies, runningTasks, organizingMemory,
  canStop, stopping, onStopAll, onStopTurn, onJump, onTasks, onMemory, onCollapse,
  tasksState, tasksError = '', refreshTasks }: {
  open: boolean; docked?: boolean; width?: number; maxWidth?: number;
  onDragWidth?: (width: number) => void; onCommitWidth?: (width: number) => void;
  pending: PromptCard[]; promptsRef: RefObject<HTMLElement | null>;
  answer: (id: string, choice: Answer) => Promise<void>; answering: string[];
  replies: { runningTurns: Turn[]; queuedOwners: Owner[]; queuedCount: number;
    owners: ReadonlyMap<string, Owner>; waitingTurns: ReadonlySet<string>;
    segmentSteps?: ReadonlyMap<string, StepTrace>; segmentStarts?: ReadonlyMap<string, number> };
  runningTasks: number; organizingMemory: boolean; canStop: boolean; stopping: boolean;
  onStopAll: () => void; onStopTurn: (turn: string) => void; onJump: (id: string) => void;
  onTasks: (task?: number) => void; onMemory: () => void; onCollapse: () => void;
  timezone?: string; tasksState?: TasksState; tasksError?: string; refreshTasks?: () => Promise<unknown>;
}) {
  const { runningTurns, queuedOwners, queuedCount, owners, waitingTurns, segmentSteps, segmentStarts } = replies;
  const managed = tasksState !== undefined && refreshTasks !== undefined;
  const { data, refresh } = useResource(loadTasks, 10_000, !managed && runningTasks > 0);
  const previousRunningTasks = useRef(runningTasks);
  useEffect(() => {
    const previous = previousRunningTasks.current;
    previousRunningTasks.current = runningTasks;
    if (managed) {
      if (runningTasks <= 0) return;
      const needsInitial = !tasksState.loaded && !tasksError;
      const legacyChanged = !tasksState.liveTracked && runningTasks !== previous;
      if (needsInitial || legacyChanged) void refreshTasks();
      if (tasksState.loaded && !tasksError) return;
      const timer = window.setInterval(() => void refreshTasks(), 10_000);
      return () => window.clearInterval(timer);
    }
    if (runningTasks > 0 && previous > 0 && runningTasks !== previous) {
      void refresh();
    }
  }, [managed, runningTasks, tasksState?.loaded, tasksState?.liveTracked, tasksError, refreshTasks, refresh]);
  const taskList = managed ? tasksState.tasks : data?.tasks ?? [];
  const activeTasks = taskList.filter((task) => task.running);
  const now = useClock(open && (runningTurns.length > 0 || activeTasks.some((task) => task.active_run !== undefined)));
  if (!open) return null;
  const hasReplies = runningTurns.length > 0 || queuedCount > 0;
  const replyCounts = [runningTurns.length > 0 && `${runningTurns.length} 条进行中`, queuedCount > 0 && `${queuedCount} 条排队`]
    .filter(Boolean).join(' · ');
  const hasOtherActivity = hasReplies || runningTasks > 0 || organizingMemory;

  return <aside className="activity-rail" aria-label="右侧活动栏">
    {docked && onDragWidth && onCommitWidth && <ResizeHandle
      side="right"
      label="调整右侧活动栏宽度"
      value={width}
      min={activityRailBounds.min}
      max={maxWidth}
      defaultWidth={activityRailBounds.defaultWidth}
      onDrag={onDragWidth}
      onCommit={onCommitWidth}
    />}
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
          const step = turn.steps.at(-1) ?? segmentSteps?.get(turn.id);
          const status = runningLabel(step, waitingTurns.has(turn.id), !!turn.text);
          const startAt = segmentStarts?.get(turn.id) ?? turnStartedAt(turn);
          const duration = runningDuration(Math.max(0, now - startAt)) || '0s';
          const detail = turnLiveDetail(step, !!turn.text);
          const liveRaw = detail?.kind === 'tool' ? detail.tool.summary : detail?.latestLine;
          const live = liveRaw ? compactPath(liveRaw, 38) : undefined;
          return <article className="activity-card activity-reply" key={turn.id}>
            <button type="button" className="activity-jump" onClick={() => onJump(turn.key)}>
              <span className="activity-summary" title={summary}>{summary}</span>
              <span className="activity-reply-status">
                <span className="activity-state" title={status}>{status}</span><span className="activity-duration">{duration}</span>
              </span>
              {live && <span className="activity-live-detail" data-kind={detail?.kind} title={liveRaw}>{live}</span>}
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
          <div className="grow"><h3>后台任务{activeTasks.length > 0 && <span> {activeTasks.length}</span>}</h3>{activeTasks.length === 0 && <p className="meta">{runningTasks} 项任务运行中</p>}</div>
          <button type="button" className="button quiet activity-link" onClick={() => onTasks()}>查看任务</button>
        </header>
        {activeTasks.map((task) => <ActivityTaskCard key={task.id} task={task} now={now} onTasks={onTasks} />)}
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
