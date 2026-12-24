import { useCallback, useContext, useEffect, useId, useMemo, useRef, useState } from 'react';
import { toolFiles } from '../../shared/local-files.js';
import type { StepToolTrace, StepTrace, TaskActiveRun, TaskTrace, ToolActivity, TurnTrace } from '../../shared/protocol.js';
import { api } from '../api';
import { CopyButton, ErrorLine, Icon, LocalFileContext, useClock } from '../components';
import { compactPath, errorText, formatDuration, formatJsonDisplay, formatTokens, localClockTime } from '../format';
import { isRecallTool, recallInfo, summarizeRecall } from './recall';

export const toolStatus = { running: '运行中', done: '完成', error: '出错', interrupted: '已中断' };
export const activityStatus: Record<string, string> = {
  running: '进行中',
  done: '完成',
  error: '出错',
  waiting_approval: '等待确认',
  denied: '已拒绝',
  interrupted: '已中断',
};

export function hasProgress(steps: StepTrace[]) {
  return steps.length > 1 || steps.some((step) => step.step > 1 || step.reasoning?.trim() || step.note?.trim() || step.tools.length ||
    step.compacted || step.error || step.status === 'error' || step.status === 'interrupted');
}

export function runningDuration(ms: number) {
  const seconds = Math.floor(ms / 1000);
  if (seconds < 1) return '';
  if (seconds < 60) return `${seconds}s`;
  return formatDuration(seconds * 1000);
}

function latestToolActivity(tool: StepToolTrace | undefined): ToolActivity | undefined {
  const activities = tool?.activities;
  return activities?.findLast((item) => item.status === 'waiting_approval' || item.status === 'running')
    ?? activities?.at(-1);
}

function activityLine(activity: ToolActivity | undefined): string | null {
  if (!activity) return null;
  if (activity.kind === 'note') return activity.summary ?? null;
  const target = activity.summary ? ` ${activity.summary}` : '';
  if (activity.status === 'waiting_approval') return `等待确认 ${activity.name}${target}`;
  if (activity.status === 'denied') return `已拒绝 ${activity.name}${target}`;
  if (activity.status === 'interrupted') return `已中断 ${activity.name}${target}`;
  return `${activity.name}${target}`;
}

export function turnLiveDetail(step: StepTrace | undefined, replying: boolean, delivering = false) {
  if (!step || delivering) return;
  const tool = step.tools.findLast((tool) => tool.status === 'running') ?? (replying ? undefined : step.tools.at(-1));
  if (tool) return { kind: 'tool' as const, tool };
  const reasoning = step.status === 'running' && !replying && step.reasoning?.trim();
  if (reasoning) {
    const characters = Array.from(reasoning);
    const preview = characters.length > 240 ? '…' + characters.slice(-240).join('') : reasoning;
    const latestLine = (reasoning.split(/\r\n?|\n/).at(-1) ?? '').trim().replace(/\s+/g, ' ');
    return { kind: 'reasoning' as const, preview, latestLine, count: characters.length };
  }
}

export function contextLabel(tokens: number) {
  return `上下文 ${tokens.toLocaleString('zh-CN')} token`;
}

export function recallBadgeLabel(recall: ReturnType<typeof summarizeRecall>) {
  if (!recall) return undefined;
  return recall.state === 'running' ? '回忆中'
    : recall.state === 'found' ? `已回忆${recall.procedural ? ' · 程序性记忆' : ''}`
    : recall.state === 'error' ? '回忆失败'
    : recall.state === 'empty' ? '未找到记忆'
    : recall.state === 'interrupted' ? '回忆中断' : '已回忆';
}

export function runningLabel(step: StepTrace | undefined, waiting: boolean, replying: boolean, delivering = false) {
  const activeStep = step?.status === 'running' ? step : undefined;
  const runningTools = activeStep?.tools.filter(({ status }) => status === 'running') ?? [];
  const recalling = runningTools.length > 0 && runningTools.every(isRecallTool);
  const label = waiting ? '等待确认'
    : recalling ? (runningTools.length > 1 ? `正在回忆（${runningTools.length} 项）` : '正在回忆')
    : runningTools.length > 1 ? `正在运行 ${runningTools[0].name} 等 ${runningTools.length} 项工具`
    : runningTools.length === 1 ? `正在运行 ${runningTools[0].name}`
    : delivering ? '正在投递结果'
    : replying ? '正在回复'
    : activeStep && !activeStep.tools.length ? '正在思考' : '正在处理';
  return activeStep ? `第 ${activeStep.step} 步 · ${label}` : label;
}

export interface TaskStatusParts {
  step?: number;
  action: string;
  tool?: string;
  tail?: string;
}

export function taskStatusParts(run: TaskActiveRun | undefined): TaskStatusParts {
  if (!run) return { action: '运行中' };
  const lastStep = run.steps.at(-1);
  if (run.waiting_approval) {
    return lastStep ? { step: lastStep.step, action: '等待确认' } : { action: '等待确认' };
  }
  const activeStep = lastStep?.status === 'running' ? lastStep : undefined;
  const step = activeStep?.step;
  const runningTools = activeStep?.tools.filter(({ status }) => status === 'running') ?? [];
  const recalling = runningTools.length > 0 && runningTools.every(isRecallTool);
  if (recalling) {
    return { step, action: runningTools.length > 1 ? `正在回忆（${runningTools.length} 项）` : '正在回忆' };
  }
  if (runningTools.length > 1) {
    return { step, action: '正在运行', tool: runningTools[0].name, tail: ` 等 ${runningTools.length} 项工具` };
  }
  if (runningTools.length === 1) {
    return { step, action: '正在运行', tool: runningTools[0].name };
  }
  if (run.delivering) return { step, action: '正在投递结果' };
  if (activeStep && !activeStep.tools.length) return { step, action: '正在思考' };
  return { step, action: '正在处理' };
}

export function taskStatusLabel(run: TaskActiveRun | undefined) {
  if (!run) return '运行中';
  const activeStep = run.steps.at(-1);
  if (run.waiting_approval) {
    return activeStep ? `第 ${activeStep.step} 步 · 等待确认` : '等待确认';
  }
  return runningLabel(activeStep, false, false, !!run.delivering);
}

export function latestTaskActivity(run: TaskActiveRun | undefined): ToolActivity | undefined {
  const tool = run?.steps.at(-1)?.tools.findLast((tool) => tool.status === 'running' && tool.activities?.length);
  return latestToolActivity(tool);
}

export function taskActivityLine(run: TaskActiveRun | undefined): string | null {
  return activityLine(latestTaskActivity(run));
}

export function stepLabel(step: StepTrace) {
  if (step.status === 'interrupted') return '已中断';
  if (step.tools.length && step.tools.every(isRecallTool)) return step.reasoning?.trim() ? '思考与回忆' : '回忆记忆';
  if (step.tools.length) return step.reasoning?.trim() ? '思考与工具调用' : '工具调用';
  if (step.status === 'error') return '执行失败';
  if (step.reasoning) return '思考与回复';
  return step.status === 'running' ? '处理中' : '回复';
}

function useExpandableText<T extends HTMLElement>(text: string, limit: number) {
  const ref = useRef<T>(null);
  const id = useId();
  const [expanded, setExpanded] = useState(false);
  const [long, setLong] = useState(false);
  const measure = useCallback(() => {
    if (ref.current) setLong(ref.current.scrollHeight > limit);
  }, [limit]);
  useEffect(measure, [measure, text]);
  useEffect(() => {
    if (!ref.current || typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver(measure);
    observer.observe(ref.current);
    return () => observer.disconnect();
  }, [measure]);
  const toggle = (long || expanded) && <button className="button quiet step-expand" type="button"
    aria-expanded={expanded} aria-controls={id} onClick={() => setExpanded((value) => !value)}>
    {expanded ? '收起' : '展开全文'}
  </button>;
  return { toggle, attrs: { ref, id, 'data-expanded': expanded } };
}

function StepText({ variant, text, thinking = false }: { variant: 'reasoning' | 'note'; text: string; thinking?: boolean }) {
  const label = variant === 'reasoning' ? '思考过程' : '阶段说明';
  const count = Array.from(text.trim()).length;
  const { attrs, toggle } = useExpandableText<HTMLParagraphElement>(text, 320);
  return <div className="step-section" data-variant={variant}>
    <header className="step-io-head"><span className="step-io-label">{label}</span>
      <span className="step-text-count">{count.toLocaleString('zh-CN')} 字</span>
      {thinking && <span className="progress-thinking">思考中…</span>}
      {toggle}<CopyButton text={text} label={`复制${label}`} iconOnly />
    </header>
    <p className="step-text" aria-label={label} tabIndex={0} {...attrs}>{text}</p>
  </div>;
}

function ToolIo({ label, text, truncated }: { label: string; text: string; truncated?: boolean }) {
  const display = useMemo(() => truncated ? text : formatJsonDisplay(text), [text, truncated]);
  const { attrs, toggle } = useExpandableText<HTMLPreElement>(display, 280);
  return <>
    <div className="step-io-head"><span className="step-io-label">{label}</span>
      {truncated && <span className="step-truncated">已截断</span>}
      {toggle}<CopyButton text={text} label={`复制${label}`} iconOnly />
    </div>
    <pre className="step-io" aria-label={label} tabIndex={0} {...attrs}>{display}</pre>
  </>;
}

function ToolActivities({ tool }: { tool: StepToolTrace }) {
  const activities = tool.activities ?? [];
  if (!activities.length && tool.context_tokens === undefined) return null;
  return <>
    <header className="step-io-head tool-activities" aria-label="子步骤进度">
      <span className="step-io-label">子步骤</span>
      {tool.context_tokens !== undefined && <span className="tool-activity-meta">
        {contextLabel(tool.context_tokens)}
      </span>}
    </header>
    {activities.map((item) => {
      const duration = item.duration_ms ? formatDuration(item.duration_ms) : '';
      const statusLabel = activityStatus[item.status] ?? item.status;
      return <p className="tool-activity-item" key={item.id} data-status={item.status} data-kind={item.kind}>
        {item.kind === 'note' ? <span className="tool-activity-note">{item.summary ?? item.name}</span> : <>
          <code className="tool-activity-name">{item.name}</code>
          {item.summary && <span className="tool-activity-summary" title={item.summary}>{item.summary}</span>}
          <span className="tool-activity-status">{statusLabel}</span>
          {duration && <span className="tool-activity-duration">{duration}</span>}
        </>}
      </p>;
    })}
  </>;
}

function StepTool({ tool }: { tool: StepToolTrace }) {
  const onLocalFile = useContext(LocalFileContext);
  const recall = recallInfo(tool);
  const { summary, argument } = toolFiles(tool);
  const file = summary ?? argument;
  const displaySummary = tool.summary ? compactPath(tool.summary) : undefined;
  const link = file && onLocalFile && <button type="button" className="step-tool-summary local-file-link"
    title={'在 Cortana 中打开：' + file.path} data-local-file={file.path}
    onClick={() => onLocalFile(file.path, file.fragment)}>{displaySummary || <code>{tool.name}</code>}</button>;
  const duration = formatDuration(tool.duration_ms);
  const hasActivities = (tool.activities?.length ?? 0) > 0 || tool.context_tokens !== undefined;
  return <article className="step-tool" data-status={tool.status} data-kind={recall ? 'memory' : 'tool'}
    data-recall-state={recall?.state}>
    <header className="step-tool-head">
      <span className="step-tool-dot" aria-hidden="true" />
      {recall && <><Icon name="memory" /><span className="step-tool-kind">回忆</span></>}
      {(!link || tool.summary) && <code title={tool.name}>{tool.name}</code>}
      {link || (displaySummary && <span className="step-tool-summary" title={tool.summary}>{displaySummary}</span>)}
      <span className="step-tool-status">{recall?.label ?? toolStatus[tool.status]}</span>
      {duration && <span className="step-tool-duration">{duration}</span>}
    </header>
    {hasActivities && <ToolActivities tool={tool} />}
    {tool.arguments !== undefined && <ToolIo label="参数" text={tool.arguments} truncated={tool.arguments_truncated} />}
    {tool.output !== undefined && <ToolIo label={tool.is_error ? '错误输出' : '输出'} text={tool.output} truncated={tool.output_truncated} />}
    {recall?.hint && <p className="step-tool-hint">{recall.hint}</p>}
    {!recall && tool.status === 'running' && tool.output === undefined && !hasActivities && <p className="step-tool-hint">等待工具返回结果…</p>}
    {!recall && tool.status !== 'running' && tool.summary === undefined && tool.arguments === undefined && tool.output === undefined && !hasActivities &&
      <p className="step-tool-hint">历史记录仅保存了调用状态，未包含参数与输出详情。</p>}
  </article>;
}

function StepDetails({ step, timezone, showUsage, thinking }: {
  step: StepTrace; timezone: string; showUsage: boolean; thinking: boolean;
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
    {step.reasoning && <StepText variant="reasoning" text={step.reasoning} thinking={thinking} />}
    {step.note && <StepText variant="note" text={step.note} />}
    {step.tools.map((tool, index) => <StepTool key={`${tool.call_id}:${index}`} tool={tool} />)}
    {step.error && <p className="step-error">{step.error}</p>}
  </>;
}

function LivePreview({ detail, completed, onOpen }: {
  detail: ReturnType<typeof turnLiveDetail>; completed: number; onOpen: () => void;
}) {
  if (!detail && !completed) return null;
  const recall = detail?.kind === 'tool' ? recallInfo(detail.tool) : undefined;
  const recallText = recall ? (recall.hint ?? recall.label) : undefined;
  return <button className="progress-live" type="button" onClick={onOpen} aria-expanded={false}>
    {detail?.kind === 'reasoning' && <>
      <span className="progress-live-caption"><span className="progress-thinking">思考中</span>
        <span>{detail.count.toLocaleString('zh-CN')} 字</span></span>
      <span className="progress-live-text"><span>{detail.preview}</span></span>
    </>}
    {detail?.kind === 'tool' &&
      <span className={`progress-live-tool${recall ? ' progress-live-recall' : ''}`}
        data-kind={recall ? 'memory' : 'tool'} data-status={detail.tool.status}
        data-recall-state={recall?.state}>
        {recall && <><Icon name="memory" /><span className="recall-badge">回忆</span></>}
        <code title={detail.tool.name}>{detail.tool.name}</code>
        {detail.tool.summary && <span className="progress-live-target" title={detail.tool.summary}>{compactPath(detail.tool.summary)}</span>}
        {recallText && <span className="progress-live-recall-state" title={recallText}>
          {recallText}
        </span>}
      </span>}
    {completed > 0 && <span className="progress-live-completed">已完成 {completed} 步</span>}
  </button>;
}

export function TurnProgress({
  trace, timezone, waiting = false, replying = false, delivering = false, stopped = false,
  defaultOpen = false, compact = false, ariaLabel = '回复进度', resumed = false, pendingApprovals = 0,
}: {
  trace: TurnTrace; timezone: string; waiting?: boolean; replying?: boolean; delivering?: boolean; stopped?: boolean;
  defaultOpen?: boolean; compact?: boolean; ariaLabel?: string; resumed?: boolean; pendingApprovals?: number;
}) {
  const { steps, status } = trace;
  const running = status === 'running';
  const [open, setOpen] = useState(defaultOpen);
  const [expanded, setExpanded] = useState<Set<number> | null>(null);
  const now = useClock(running);
  if (status === 'ok' && !hasProgress(steps) && !defaultOpen) return null;

  const activeStep = steps.at(-1);
  const awaiting = running && waiting;
  const autoStep = running
    ? steps.findLast((step) => step.status === 'running')?.step ?? activeStep?.step
    : steps.length === 1 ? steps[0].step : undefined;
  const autoExpanded = () => new Set(autoStep === undefined ? [] : [autoStep]);
  const toggleOpen = () => {
    if (!open && expanded === null) setExpanded(autoExpanded());
    setOpen(!open);
  };
  const isExpanded = (step: number) => expanded?.has(step) ?? step === autoStep;
  const allExpanded = steps.length > 0 && steps.every(({ step }) => isExpanded(step));
  const toolCount = steps.reduce((count, step) => count + step.tools.length, 0);
  const recall = summarizeRecall(steps.flatMap(({ tools }) => tools));
  const toolErrors = steps.reduce((count, step) => count + step.tools.filter((tool) => tool.status === 'error').length, 0);
  const errors = steps.reduce((count, step) => count + Number(step.status === 'error'), toolErrors);
  const badgeErrors = status === 'ok' ? errors : toolErrors;
  const duration = running
    ? (trace.started_at !== undefined ? runningDuration(Math.max(0, now - trace.started_at)) : '')
    : formatDuration(trace.duration_ms);
  const firstStep = steps[0]?.step ?? 1;
  const lastStep = steps.at(-1)?.step ?? firstStep;
  const rangeLabel = steps.length === 1 ? `第 ${firstStep} 步` : `第 ${firstStep}–${lastStep} 步`;
  const completeSummary = firstStep > 1
    ? (toolCount ? `${rangeLabel} · ${toolCount} 次工具调用`
      : steps.length === 1 && steps[0]?.reasoning ? `${rangeLabel} · 已思考`
      : steps.length === 1 && steps[0]?.compacted ? `${rangeLabel} · 已压缩上下文`
      : rangeLabel)
    : (toolCount || steps.length > 1 ? `${steps.length} 步${toolCount ? ` · ${toolCount} 次工具调用` : ''}`
      : steps[0]?.reasoning ? '已思考' : steps[0]?.compacted ? '已压缩上下文' : `${steps.length} 步`);
  const summary = running ? runningLabel(activeStep, awaiting, replying, delivering)
    : status === 'interrupted' ? stopped ? '已停止' : '已中断'
    : status === 'error' ? '执行失败' : completeSummary;
  const extraSummary = !running && (status === 'interrupted' || status === 'error') &&
    (toolCount > 0 || steps.length > 1 || firstStep > 1) ? completeSummary : '';
  const usage = open ? (trace.usage ?? steps.reduce<TurnTrace['usage']>((total, { usage }) => usage ? {
    input_tokens: (total?.input_tokens ?? 0) + usage.input_tokens,
    output_tokens: (total?.output_tokens ?? 0) + usage.output_tokens,
  } : total, undefined)) : undefined;

  const recallBadge = recallBadgeLabel(recall);
  const hasTrailing = Boolean(duration) || steps.length > 0;
  const showLiveTools = running && toolCount > 0;
  const showCompacted = steps.some(({ compacted }) => compacted) && !summary.endsWith('已压缩上下文');
  const hasToolbar = showLiveTools || Boolean(usage) || resumed || showCompacted || steps.length > 1;

  return <section className="progress" data-open={open} data-status={status}
    data-compact={compact ? 'true' : undefined}
    data-waiting={awaiting ? 'true' : undefined}
    data-has-errors={errors > 0 ? 'true' : undefined} aria-label={ariaLabel}>
    <button className="progress-toggle" type="button" aria-expanded={open} disabled={!steps.length} onClick={toggleOpen}>
      <span className="progress-mark" aria-hidden="true">{status === 'ok' && errors === 0 && <Icon name="check" />}</span>
      <span className="progress-main">
        <span className="progress-summary" aria-live={running ? 'polite' : undefined} title={summary}>{summary}</span>
        {recall && recallBadge && <span className="progress-recall-badge" data-recall-state={recall.state} title={recallBadge}>
          <Icon name="memory" /><span className="progress-recall-label">{recallBadge}</span>
        </span>}
        {extraSummary && <span className="progress-detail">· {extraSummary}</span>}
        {running && !awaiting && pendingApprovals > 0 && <span className="progress-detail">· {pendingApprovals} 项待确认</span>}
        {badgeErrors > 0 && <span className="progress-errors">· {badgeErrors} 项出错</span>}
      </span>
      {hasTrailing && <span className="progress-trailing">
        {duration && <span className="progress-duration">{duration}</span>}
        {steps.length > 0 && <Icon name="down" />}
      </span>}
    </button>
    {running && !open && !compact && <LivePreview onOpen={toggleOpen}
      detail={turnLiveDetail(activeStep, replying, delivering)}
      completed={steps.length > 1 ? steps.filter(({ status }) => status === 'done').length : 0} />}
    {open && <>
      {hasToolbar && <div className="progress-toolbar">
        {showLiveTools && <span>{toolCount} 次工具调用</span>}
        {usage && <span>{formatTokens(usage)}</span>}
        {resumed && <span className="progress-compact">中断后继续</span>}
        {showCompacted && <span className="progress-compact">已压缩上下文</span>}
        {steps.length > 1 && <button className="button quiet" type="button" aria-expanded={allExpanded} onClick={() =>
          setExpanded(new Set(allExpanded ? [] : steps.map(({ step }) => step)))}>
          {allExpanded ? '收起全部' : '展开全部'}
        </button>}
      </div>}
      {steps.map((step) => {
        const { tools } = step;
        const reasoningLength = Array.from(step.reasoning?.trim() ?? '').length;
        const hasError = step.status === 'error' || step.tools.some((tool) => tool.status === 'error');
        const selected = isExpanded(step.step);
        const time = formatDuration(step.duration_ms);
        return <div className="step" key={step.step} data-status={hasError ? 'error' : step.status}>
          <button className="step-toggle" type="button" aria-expanded={selected} onClick={() => {
            const next = new Set(expanded ?? autoExpanded());
            if (selected) next.delete(step.step);
            else next.add(step.step);
            setExpanded(next);
          }}>
            <span className="step-index" aria-label={`第 ${step.step} 步`}>{step.step}</span>
            <span className="step-main">
              <span className="step-title">{stepLabel(step)}</span>
              {reasoningLength > 0 && <span className="step-chip reasoning">思考 · {reasoningLength.toLocaleString('zh-CN')} 字</span>}
              {step.note?.trim() && <span className="step-chip">说明</span>}
              {step.compacted && <span className="step-chip compacted">已压缩</span>}
              {tools.slice(0, 3).map((tool, index) => {
                const { call_id, name, summary } = tool;
                const recall = recallInfo(tool);
                const target = summary ? `${name} · ${summary}` : name;
                return <code key={`${call_id}:${index}`} className={`step-chip step-target${recall ? ' recall' : ''}`}
                  data-kind={recall ? 'memory' : 'tool'} data-recall-state={recall?.state} title={target}>
                  {tools.length <= 2 ? target : name}
                </code>;
              })}
              {tools.length > 3 && <span className="step-chip">+{tools.length - 3}</span>}
            </span>
            <span className="step-trailing">
              {hasError && <span className="progress-errors">出错</span>}
              {time && <span className="step-duration">{time}</span>}
              <Icon name="down" />
            </span>
          </button>
          {selected && <StepDetails
            step={step}
            timezone={timezone}
            thinking={running && step.status === 'running' && !step.tools.length && !replying && !delivering && !awaiting}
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
        <span className="progress-main">
          <span className="progress-summary">{state.phase === 'loading' ? '载入执行步骤…' : label}</span>
        </span>
        <span className="progress-trailing"><Icon name="down" /></span>
      </button>
    </section>
    {state.phase === 'error' && <ErrorLine>{state.error}</ErrorLine>}
  </div>;
}
