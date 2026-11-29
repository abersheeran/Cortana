import { useState } from 'react';
import type { StepToolTrace, StepTrace, TurnTrace } from '../../shared/protocol.js';
import { CopyButton, Icon, useClock } from '../components';
import { formatDuration, formatJsonDisplay, formatTokens, localClockTime } from '../format';

const toolStatus = { running: '运行中', done: '完成', error: '出错', interrupted: '已中断' };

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

export function runningLabel(step: StepTrace | undefined, waiting: boolean, replying: boolean) {
  const activeStep = step?.status === 'running' ? step : undefined;
  const runningTools = activeStep?.tools.filter(({ status }) => status === 'running') ?? [];
  const label = waiting ? '等待确认'
    : runningTools.length > 1 ? `正在运行 ${runningTools[0].name} 等 ${runningTools.length} 项工具`
    : runningTools.length === 1 ? `正在运行 ${runningTools[0].name}`
    : replying ? '正在回复'
    : activeStep && !activeStep.tools.length ? '正在思考' : '正在处理';
  return activeStep ? `第 ${activeStep.step} 步 · ${label}` : label;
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

function StepTool({ tool }: { tool: StepToolTrace }) {
  const duration = formatDuration(tool.duration_ms);
  return <article className="step-tool" data-status={tool.status}>
    <header className="step-tool-head">
      <span className="step-tool-dot" aria-hidden="true" /><code>{tool.name}</code>
      <span className="step-tool-status">{toolStatus[tool.status]}</span>
      {duration && <span className="step-tool-duration">{duration}</span>}
    </header>
    {tool.arguments !== undefined && <ToolIo label="参数" text={tool.arguments}
      display={tool.arguments_truncated ? tool.arguments : formatJsonDisplay(tool.arguments)} truncated={tool.arguments_truncated} />}
    {tool.output !== undefined && <ToolIo label={tool.is_error ? '错误输出' : '输出'} text={tool.output} truncated={tool.output_truncated} />}
    {tool.status === 'running' && tool.output === undefined && <p className="step-tool-hint">等待工具返回结果…</p>}
    {tool.status !== 'running' && tool.arguments === undefined && tool.output === undefined &&
      <p className="step-tool-hint">历史记录仅保存了调用状态，未包含参数与输出详情。</p>}
  </article>;
}

function StepDetails({ step, timezone }: { step: StepTrace; timezone: string }) {
  const duration = formatDuration(step.duration_ms);
  const modelDuration = formatDuration(step.llm_duration_ms);
  const facts = [
    step.started_at !== undefined && `开始 ${localClockTime(step.started_at, timezone)}`,
    duration && `耗时 ${duration}`, modelDuration && `模型 ${modelDuration}`,
    step.usage && formatTokens(step.usage), step.compacted && '已压缩上下文',
  ].filter(Boolean).join(' · ');
  return <>
    {facts && <p className="step-facts">{facts}</p>}
    {step.reasoning && <StepText label="思考过程" text={step.reasoning} />}
    {step.note && <StepText label="阶段说明" text={step.note} />}
    {step.tools.map((tool, index) => <StepTool key={`${tool.call_id}:${index}`} tool={tool} />)}
    {step.error && <p className="step-error">{step.error}</p>}
  </>;
}

export function TurnProgress({ trace, timezone, waiting = false, replying = false, stopped = false }: {
  trace: TurnTrace; timezone: string; waiting?: boolean; replying?: boolean; stopped?: boolean;
}) {
  const [open, setOpen] = useState(false);
  const [expanded, setExpanded] = useState<Set<number> | null>(null);
  const { steps, status } = trace;
  const running = status === 'running';
  const now = useClock(running);
  if (status === 'ok' && !hasProgress(steps)) return null;

  const toggleOpen = () => {
    if (!open && expanded === null) {
      setExpanded(new Set(steps.length === 1 ? [steps[0].step] : []));
    }
    setOpen(!open);
  };
  const isExpanded = (step: number) => expanded?.has(step) ?? false;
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
  const summary = running ? runningLabel(steps.at(-1), waiting, replying)
    : status === 'interrupted' ? stopped ? '已停止' : '已中断'
    : status === 'error' ? '执行失败' : completeSummary;
  const extraSummary = !running && (status === 'interrupted' || status === 'error') &&
    (toolCount > 0 || steps.length > 1) ? completeSummary : '';
  const usage = open ? (trace.usage ?? steps.reduce<TurnTrace['usage']>((total, { usage }) => usage ? {
    input_tokens: (total?.input_tokens ?? 0) + usage.input_tokens,
    output_tokens: (total?.output_tokens ?? 0) + usage.output_tokens,
  } : total, undefined)) : undefined;

  return <section className="progress" data-open={open} data-status={status}
    data-has-errors={errors > 0 ? 'true' : undefined} aria-label="回复进度">
    <button className="progress-toggle" type="button" aria-expanded={open} disabled={!steps.length} onClick={toggleOpen}>
      <span className="progress-mark" aria-hidden="true">{status === 'ok' && errors === 0 && <Icon name="check" />}</span>
      <span className="progress-summary" aria-live={running ? 'polite' : undefined}>{summary}</span>
      {extraSummary && <span className="progress-detail">· {extraSummary}</span>}
      {badgeErrors > 0 && <span className="progress-errors">· {badgeErrors} 项出错</span>}
      {duration && <span className="progress-duration">{duration}</span>}
    </button>
    {open && <>
      <div className="progress-toolbar">
        <span>{steps.length} 步</span>
        {duration && <span>总耗时 {duration}</span>}
        {usage && <span>{formatTokens(usage)}</span>}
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
            const next = new Set(expanded ?? []);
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
          {selected && <StepDetails step={step} timezone={timezone} />}
        </div>;
      })}
    </>}
  </section>;
}
