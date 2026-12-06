import { useState } from 'react';
import type { StepToolTrace, StepTrace, TaskActiveRun, TaskTrace, ToolActivity, TurnTrace } from '../../shared/protocol.js';
import { api } from '../api';
import { CopyButton, ErrorLine, Icon, useClock } from '../components';
import { errorText, formatDuration, formatJsonDisplay, formatTokens, localClockTime } from '../format';

const toolStatus = { running: '运行中', done: '完成', error: '出错', interrupted: '已中断' };
const activityStatus: Record<string, string> = {
  running: '进行中',
  done: '完成',
  error: '出错',
  waiting_approval: '等待确认',
  denied: '已拒绝',
  interrupted: '已中断',
};

export function hasProgress(steps: StepTrace[]) {
  return steps.length > 1 || steps.some((step) => step.reasoning?.trim() || step.note?.trim() || step.tools.length ||
    step.compacted || step.error || step.status === 'error' || step.status === 'interrupted');
}

export function runningDuration(ms: number) {
  const seconds = Math.floor(ms / 1000);
  if (seconds < 1) return '';
  if (seconds < 60) return `${seconds}s`;
  return formatDuration(seconds * 1000);
}

export function latestToolActivity(step: StepTrace | undefined): ToolActivity | undefined {
  if (!step) return undefined;
  const runningTools = step.tools.filter((tool) => tool.status === 'running' && tool.activities?.length);
  for (let i = runningTools.length - 1; i >= 0; i--) {
    const activities = runningTools[i].activities!;
    const active = activities.findLast((item) => item.status === 'waiting_approval' || item.status === 'running');
    if (active) return active;
    if (activities.length) return activities.at(-1);
  }
  return undefined;
}

export function runningLabel(step: StepTrace | undefined, waiting: boolean, replying: boolean, delivering = false) {
  const activeStep = step?.status === 'running' ? step : undefined;
  const runningTools = activeStep?.tools.filter(({ status }) => status === 'running') ?? [];
  const label = waiting ? '等待确认'
    : runningTools.length > 1 ? `正在运行 ${runningTools[0].name} 等 ${runningTools.length} 项工具`
    : runningTools.length === 1 ? `正在运行 ${runningTools[0].name}`
    : delivering ? '正在投递结果'
    : replying ? '正在回复'
    : activeStep && !activeStep.tools.length ? '正在思考' : '正在处理';
  return activeStep ? `第 ${activeStep.step} 步 · ${label}` : label;
}

export function taskStatusLabel(run: TaskActiveRun | undefined) {
  if (!run) return '运行中';
  const activeStep = run.steps.at(-1);
  if (run.waiting_approval) {
    return activeStep ? `第 ${activeStep.step} 步 · 等待确认` : '等待确认';
  }
  return runningLabel(activeStep, false, false, !!run.delivering);
}

export function taskActivityLine(run: TaskActiveRun | undefined): string | null {
  if (!run) return null;
  const activity = latestToolActivity(run.steps.at(-1));
  if (!activity) return null;
  if (activity.kind === 'note') return activity.summary ?? null;
  const target = activity.summary ? ` ${activity.summary}` : '';
  if (activity.status === 'waiting_approval') return `等待确认 ${activity.name}${target}`;
  if (activity.status === 'denied') return `已拒绝 ${activity.name}${target}`;
  if (activity.status === 'interrupted') return `已中断 ${activity.name}${target}`;
  return `${activity.name}${target}`;
}

function stepLabel(step: StepTrace) {
  if (step.status === 'interrupted') return '已中断';
  if (step.tools.length) return '工具调用';
  if (step.status === 'error') return '执行失败';
  if (step.reasoning) return '思考与回复';
  return step.status === 'running' ? '处理中' : '回复';
}

function StepText({ label, text }: { label: string; text: string }) {
  return <div className="step-section">
    <header className="step-io-head">{label}<CopyButton text={text} label={`复制${label}`} iconOnly /></header>
    <p className="step-text" aria-label={label} tabIndex={0}>{text}</p>
  </div>;
}

function ToolIo({ label, text, display = text, truncated }: {
  label: string; text: string; display?: string; truncated?: boolean;
}) {
  return <>
    <div className="step-io-head">{label}{truncated && <span className="step-truncated">已截断</span>}
      <CopyButton text={text} label={`复制${label}`} iconOnly />
    </div>
    <pre className="step-io" aria-label={label} tabIndex={0}>{display}</pre>
  </>;
}

function ToolActivities({ tool }: { tool: StepToolTrace }) {
  const activities = tool.activities ?? [];
  if (!activities.length && tool.context_tokens === undefined) return null;
  return <div className="tool-activities" aria-label="子步骤进度">
    <header className="step-io-head">
      <span>子步骤</span>
      {tool.context_tokens !== undefined && <span className="tool-activity-meta">
        上下文 {tool.context_tokens.toLocaleString('zh-CN')} token
      </span>}
    </header>
    {activities.length > 0 && <ol className="tool-activity-list">
      {activities.map((item) => {
        const isNote = item.kind === 'note';
        const duration = !isNote && item.duration_ms !== undefined && item.duration_ms > 0
          ? formatDuration(item.duration_ms) : '';
        const statusLabel = activityStatus[item.status] ?? item.status;
        return <li className="tool-activity-item" key={item.id} data-status={item.status} data-kind={item.kind}>
          <span className="tool-activity-dot" aria-hidden="true" />
          {isNote ? <span className="tool-activity-note">{item.summary ?? item.name}</span> : <>
            <code className="tool-activity-name">{item.name}</code>
            {item.summary && <span className="tool-activity-summary" title={item.summary}>{item.summary}</span>}
            <span className="tool-activity-status">{statusLabel}</span>
            {duration && <span className="tool-activity-duration">{duration}</span>}
          </>}
        </li>;
      })}
    </ol>}
  </div>;
}

function StepTool({ tool }: { tool: StepToolTrace }) {
  const duration = formatDuration(tool.duration_ms);
  const hasActivities = (tool.activities?.length ?? 0) > 0 || tool.context_tokens !== undefined;
  return <article className="step-tool" data-status={tool.status}>
    <header className="step-tool-head">
      <span className="step-tool-dot" aria-hidden="true" /><code>{tool.name}</code>
      {tool.summary && <span className="step-tool-summary" title={tool.summary}>{tool.summary}</span>}
      <span className="step-tool-status">{toolStatus[tool.status]}</span>
      {duration && <span className="step-tool-duration">{duration}</span>}
    </header>
    {hasActivities && <ToolActivities tool={tool} />}
    {tool.arguments !== undefined && <ToolIo label="参数" text={tool.arguments}
      display={tool.arguments_truncated ? tool.arguments : formatJsonDisplay(tool.arguments)} truncated={tool.arguments_truncated} />}
    {tool.output !== undefined && <ToolIo label={tool.is_error ? '错误输出' : '输出'} text={tool.output} truncated={tool.output_truncated} />}
    {tool.status === 'running' && tool.output === undefined && !hasActivities && <p className="step-tool-hint">等待工具返回结果…</p>}
    {tool.status !== 'running' && tool.summary === undefined && tool.arguments === undefined && tool.output === undefined && !hasActivities &&
      <p className="step-tool-hint">历史记录仅保存了调用状态，未包含参数与输出详情。</p>}
  </article>;
}

function StepDetails({ step, timezone, showUsage = true }: {
  step: StepTrace; timezone: string; showUsage?: boolean;
}) {
  const duration = formatDuration(step.duration_ms);
  const modelDuration = formatDuration(step.llm_duration_ms);
  const facts = [
    step.started_at !== undefined && `开始 ${localClockTime(step.started_at, timezone)}`,
    duration && `耗时 ${duration}`, modelDuration && `模型 ${modelDuration}`,
    showUsage && step.usage && formatTokens(step.usage), step.compacted && '已压缩上下文',
  ].filter(Boolean).join(' · ');
  return <>
    {facts && <p className="step-facts">{facts}</p>}
    {step.reasoning && <StepText label="思考过程" text={step.reasoning} />}
    {step.note && <StepText label="阶段说明" text={step.note} />}
    {step.tools.map((tool, index) => <StepTool key={`${tool.call_id}:${index}`} tool={tool} />)}
    {step.error && <p className="step-error">{step.error}</p>}
  </>;
}

export function TurnProgress({
  trace, timezone, waiting = false, replying = false, delivering = false, stopped = false,
  defaultOpen = false, compact = false, ariaLabel = '回复进度', resumed = false, pendingApprovals = 0,
}: {
  trace: TurnTrace; timezone: string; waiting?: boolean; replying?: boolean; delivering?: boolean; stopped?: boolean;
  defaultOpen?: boolean; compact?: boolean; ariaLabel?: string; resumed?: boolean; pendingApprovals?: number;
}) {
  const [open, setOpen] = useState(defaultOpen);
  const [expanded, setExpanded] = useState<Set<number> | null>(null);
  const { steps, status } = trace;
  const running = status === 'running';
  const now = useClock(running);
  if (status === 'ok' && !hasProgress(steps) && !defaultOpen) return null;

  const autoStep = running ? steps.findLast((step) => step.status === 'running')?.step ?? steps.at(-1)?.step
    : steps.length === 1 ? steps[0].step : undefined;
  const toggleOpen = () => {
    if (!open && expanded === null) {
      setExpanded(new Set(autoStep !== undefined ? [autoStep] : []));
    }
    setOpen(!open);
  };
  const isExpanded = (step: number) => expanded ? expanded.has(step) : (open && defaultOpen && step === autoStep);
  const allExpanded = steps.length > 0 && steps.every(({ step }) => isExpanded(step));
  const toolCount = steps.reduce((count, step) => count + step.tools.length, 0);
  const toolErrors = steps.reduce((count, step) => count + step.tools.filter((tool) => tool.status === 'error').length, 0);
  const errors = steps.reduce((count, step) => count + Number(step.status === 'error'), toolErrors);
  const badgeErrors = status === 'ok' ? errors : toolErrors;
  const duration = running
    ? (trace.started_at !== undefined ? runningDuration(Math.max(0, now - trace.started_at)) : '')
    : formatDuration(trace.duration_ms);
  const completeSummary = toolCount || steps.length > 1 ? `${steps.length} 步${toolCount ? ` · ${toolCount} 次工具调用` : ''}`
    : steps[0]?.reasoning ? '已思考' : steps[0]?.compacted ? '已压缩上下文' : `${steps.length} 步`;
  const summary = running ? runningLabel(steps.at(-1), waiting, replying, delivering)
    : status === 'interrupted' ? stopped ? '已停止' : '已中断'
    : status === 'error' ? '执行失败' : completeSummary;
  const extraSummary = !running && (status === 'interrupted' || status === 'error') &&
    (toolCount > 0 || steps.length > 1) ? completeSummary : '';
  const usage = open ? (trace.usage ?? steps.reduce<TurnTrace['usage']>((total, { usage }) => usage ? {
    input_tokens: (total?.input_tokens ?? 0) + usage.input_tokens,
    output_tokens: (total?.output_tokens ?? 0) + usage.output_tokens,
  } : total, undefined)) : undefined;

  return <section className="progress" data-open={open} data-status={status}
    data-compact={compact ? 'true' : undefined}
    data-waiting={waiting ? 'true' : undefined}
    data-has-errors={errors > 0 ? 'true' : undefined} aria-label={ariaLabel}>
    <button className="progress-toggle" type="button" aria-expanded={open} disabled={!steps.length} onClick={toggleOpen}>
      <span className="progress-mark" aria-hidden="true">{status === 'ok' && errors === 0 && <Icon name="check" />}</span>
      <span className="progress-summary" aria-live={running ? 'polite' : undefined}>{summary}</span>
      {extraSummary && <span className="progress-detail">· {extraSummary}</span>}
      {running && !waiting && pendingApprovals > 0 && <span className="progress-detail">· {pendingApprovals} 项待确认</span>}
      {badgeErrors > 0 && <span className="progress-errors">· {badgeErrors} 项出错</span>}
      {duration && <span className="progress-duration">{duration}</span>}
    </button>
    {open && <>
      <div className="progress-toolbar">
        <span>{steps.length} 步</span>
        {duration && <span>总耗时 {duration}</span>}
        {usage && <span>{formatTokens(usage)}</span>}
        {resumed && <span className="progress-compact">中断后继续</span>}
        {steps.some(({ compacted }) => compacted) && <span className="progress-compact">已压缩上下文</span>}
        {steps.length > 1 && <button className="button quiet" type="button" onClick={() =>
          setExpanded(new Set(allExpanded ? [] : steps.map(({ step }) => step)))}>
          {allExpanded ? '收起全部' : '展开全部'}
        </button>}
      </div>
      {steps.map((step) => {
        const names = [...new Set(step.tools.map(({ name }) => name))];
        const hasError = step.status === 'error' || step.tools.some((tool) => tool.status === 'error');
        const selected = isExpanded(step.step);
        const time = formatDuration(step.duration_ms);
        return <div className="step" key={step.step} data-status={hasError ? 'error' : step.status}>
          <button className="step-toggle" type="button" aria-expanded={selected} onClick={() => {
            const current = expanded ?? new Set(defaultOpen && autoStep !== undefined ? [autoStep] : []);
            const next = new Set(current);
            if (selected) next.delete(step.step);
            else next.add(step.step);
            setExpanded(next);
          }}>
            <span className="step-index" aria-label={`第 ${step.step} 步`}>{step.step}</span>
            <span>{stepLabel(step)}</span>
            {step.compacted && <span className="step-chip compacted">已压缩</span>}
            {names.slice(0, 3).map((name) => <code key={name} className="step-chip" title={name}>{name}</code>)}
            {names.length > 3 && <span className="step-chip">+{names.length - 3}</span>}
            {hasError && <span className="progress-errors">出错</span>}
            {time && <span className="step-duration">{time}</span>}
          </button>
          {selected && <StepDetails
            step={step}
            timezone={timezone}
            showUsage={!(steps.length === 1 && usage && step.usage
              && usage.input_tokens === step.usage.input_tokens
              && usage.output_tokens === step.usage.output_tokens)}
          />}
        </div>;
      })}
    </>}
  </section>;
}

export function TaskTraceLoader({
  taskId, replyId, onlyIfSingle = false, timezone, label = '查看执行步骤',
}: {
  taskId: number; replyId?: number | null; onlyIfSingle?: boolean; timezone: string; label?: string;
}) {
  const [state, setState] = useState<
    | { phase: 'idle' }
    | { phase: 'loading' }
    | { phase: 'error'; error: string }
    | { phase: 'loaded'; trace: TaskTrace | null }
  >({ phase: 'idle' });

  const load = async () => {
    setState({ phase: 'loading' });
    try {
      const params = replyId != null
        ? { id: taskId, reply_id: replyId }
        : onlyIfSingle ? { id: taskId, only_if_single: true } : { id: taskId };
      const result = await api.request('task_trace', params);
      setState({ phase: 'loaded', trace: result.trace });
    } catch (reason) {
      setState({ phase: 'error', error: errorText(reason) });
    }
  };

  if (state.phase === 'loaded') {
    if (!state.trace) {
      return <p className="meta task-trace-note">未找到此次执行的详细步骤记录。</p>;
    }
    if (state.trace.ambiguous) {
      return <p className="meta task-trace-note">该重复任务的历史消息未记录执行次序，无法唯一对应本次步骤。</p>;
    }
    return <TurnProgress
      trace={state.trace}
      timezone={timezone}
      defaultOpen={true}
      resumed={state.trace.resumed}
      ariaLabel={`任务 #${taskId} 执行步骤`}
    />;
  }

  return <div className="task-trace-loader">
    <section className="progress" data-open="false" data-status="ok" aria-label={`任务 #${taskId} 执行步骤`}>
      <button className="progress-toggle" type="button" disabled={state.phase === 'loading'} onClick={() => void load()}>
        <span className="progress-mark" aria-hidden="true"><Icon name="records" /></span>
        <span className="progress-summary">{state.phase === 'loading' ? '载入执行步骤…' : label}</span>
      </button>
    </section>
    {state.phase === 'error' && <ErrorLine>{state.error}</ErrorLine>}
  </div>;
}
