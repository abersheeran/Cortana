import { shortcut, ariaShortcut } from './platform';
import { useEffect, useLayoutEffect, useMemo, useRef, type KeyboardEvent as ReactKeyboardEvent, type RefObject } from 'react';
import { Icon, PresenceMark, type IconName } from './components';
import { recentResults, type Conversation } from './conversation';
import { localTime } from './format';

export const views = [
  { key: 'chat', label: '对话', icon: 'chat' },
  { key: 'tasks', label: '任务', icon: 'tasks' },
  { key: 'claude', label: 'Claude Code', icon: 'code' },
  { key: 'memory', label: '记忆', icon: 'memory' },
  { key: 'records', label: '记录', icon: 'records' },
  { key: 'mcp', label: 'MCP', icon: 'mcp' },
  { key: 'channels', label: '通道', icon: 'channels' },
  { key: 'settings', label: '设置', icon: 'settings' },
] as const satisfies readonly { key: string; label: string; icon: IconName }[];

export type View = typeof views[number]['key'];
export const presenceLabels = {
  idle: '在线', busy: '正在思考…', prompt: '等你确认', sleeping: '正在整理记忆…',
  starting: '正在启动…', working: '正在执行任务…', stopping: '正在停止…', offline: '已断开',
};
export type Presence = keyof typeof presenceLabels;

interface Navigation {
  view: View;
  pending: number;
  runningTasks: number;
  channelAlerts: number;
  navigate: (view: View) => void;
}

function ViewLink({ page, links, shortcuts = false }: { page: View; links: Navigation; shortcuts?: boolean }) {
  const { view, navigate, pending, runningTasks, channelAlerts } = links;
  const index = views.findIndex(({ key }) => key === page);
  const { label, icon } = views[index];
  const badge = page === 'chat' ? { count: pending, tone: 'warning', label: '项待确认' }
    : page === 'tasks' ? { count: runningTasks, tone: 'accent', label: '项任务运行中' }
    : page === 'channels' ? { count: channelAlerts, tone: 'danger', label: '个通道异常' } : null;
  const baseKey = String(index + 1);
  const keys = page === 'settings' ? shortcut(',') + ' / ' + shortcut('8')
    : page === 'records' ? shortcut('F') + ' / ' + shortcut(baseKey)
    : shortcut(baseKey);
  const ariaKeys = ariaShortcut(baseKey)
    + (page === 'settings' ? ' ' + ariaShortcut(',') : page === 'records' ? ' ' + ariaShortcut('F') : '');
  return <button type="button" className="menu-item" aria-current={view === page ? 'page' : undefined}
    aria-label={label} aria-description={badge?.count ? `${badge.count} ${badge.label}` : undefined}
    aria-keyshortcuts={ariaKeys}
    title={`${label} · ${keys}`} onClick={() => navigate(page)}>
    <Icon name={icon} /><span>{label}</span>
    {!!badge?.count && <span className={`nav-badge ${badge.tone}`} aria-hidden="true">{badge.count}</span>}
    {shortcuts && <kbd>{keys}</kbd>}
  </button>;
}

export function FeatureMenu({ id, presence, trigger, onClose, chat, timezone = '+00:00', onJump, ...links }: Navigation & {
  id: string; presence: Presence; trigger: RefObject<HTMLButtonElement | null>; onClose: () => void;
  chat?: Conversation; timezone?: string; onJump?: (key: string) => void;
}) {
  const menu = useRef<HTMLDivElement>(null);
  const results = useMemo(() => chat ? recentResults(chat) : [], [chat]);
  const select = (page: View) => {
    if (page === links.view) trigger.current?.focus();
    links.navigate(page);
  };
  useLayoutEffect(() => {
    const active = menu.current?.querySelector<HTMLButtonElement>('.menu-item[aria-current="page"]');
    (active ?? menu.current?.querySelector<HTMLButtonElement>('.menu-item'))?.focus();
  }, []);
  useEffect(() => {
    const outside = (event: PointerEvent) => {
      const target = event.target;
      if (target instanceof Node && !menu.current?.contains(target) && !trigger.current?.contains(target)) onClose();
    };
    const blur = () => onClose();
    document.addEventListener('pointerdown', outside);
    window.addEventListener('blur', blur);
    return () => {
      document.removeEventListener('pointerdown', outside);
      window.removeEventListener('blur', blur);
    };
  }, [trigger, onClose]);

  const moveGroupFocus = (selector: string) => (event: ReactKeyboardEvent<HTMLElement>) => {
    if (!['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(event.key)) return;
    const buttons = Array.from(event.currentTarget.querySelectorAll<HTMLButtonElement>(selector));
    if (buttons.length === 0) return;
    const current = buttons.indexOf(document.activeElement as HTMLButtonElement);
    const last = buttons.length - 1;
    const next = event.key === 'Home' ? 0 : event.key === 'End' ? last
      : event.key === 'ArrowDown' ? (current + 1) % buttons.length : current <= 0 ? last : current - 1;
    event.preventDefault();
    buttons[next]?.focus();
  };

  return <div className="feature-menu" id={id} ref={menu} onBlur={(event) => {
    const next = event.relatedTarget;
    if (next instanceof Node && !event.currentTarget.contains(next) && !trigger.current?.contains(next)) onClose();
  }}>
    <header className="menu-identity">
      <PresenceMark small state={presence} /><strong>Cortana</strong>
      <span className="presence-status" role="status" data-presence={presence}>{presenceLabels[presence]}</span>
    </header>
    <nav className="menu-nav" aria-label="功能导航" onKeyDown={moveGroupFocus('.menu-item')}>
      {views.map(({ key }) => <ViewLink key={key} page={key} links={{ ...links, navigate: select }} shortcuts />)}
    </nav>
    {results.length > 0 && onJump && <section className="recent-results" aria-label="最近任务结果" onKeyDown={moveGroupFocus('.result-link')}>
      <h2 className="nav-group-label">最近任务结果</h2>
      {results.map(({ key, at, body, taskId }) => {
        const { day, time } = localTime(at, timezone);
        const shortDay = day.split('年').at(-1)?.replace('月', '/').replace('日', '');
        const title = body.trim().split(/\r?\n/, 1)[0].replace(/^#+\s*/, '').replace(/\*\*|`/g, '').slice(0, 120) || '任务结果';
        return <button key={key} type="button" className="result-link" onClick={() => {
          onClose();
          onJump(key);
        }} title={`${day} ${time} · ${title}`}>
          <Icon name="result" />
          <span className="result-title">{title}</span>
          <span className="result-meta">{taskId != null && `#${taskId} · `}{shortDay} {time}</span>
        </button>;
      })}
    </section>}
  </div>;
}
