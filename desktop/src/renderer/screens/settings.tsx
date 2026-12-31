import { isWindows, revealLabel } from '../platform';
import { useCallback, useState } from 'react';
import type { BackendState, Preferences } from '../../shared/desktop.js';
import type { LayerfsStatus } from '../../shared/protocol.js';
import { api } from '../api';
import { Badge, CopyButton, ErrorLine, Fields, Icon, PresenceMark, useResource, type Notify } from '../components';
import { codeAgentSummary } from '../configuration';
import { errorText, secondsUntil } from '../format';

const loadLogs = () => api.logs();
const phases = { starting: '正在启动', ready: '已连接', fatal: '启动失败', exited: '已断开', stopping: '正在停止' };
const fileModes = { auto: '普通读取直接允许', ask: '每次询问', allow: '直接允许' };
const shellModes = { auto: '自动判断', ask: '每次询问', allow: '直接允许' };

function layerfsSummary(layerfs?: LayerfsStatus): string {
  if (!layerfs) return '已关闭（默认）';
  if (layerfs.enabled) {
    return layerfs.available
      ? '已开启' + (layerfs.version ? ' · v' + layerfs.version : '')
      : '已开启 · 依赖不可用';
  }
  return layerfs.available
    ? '已关闭（依赖可用' + (layerfs.version ? ' v' + layerfs.version : '') + '）'
    : '已关闭（默认）';
}

export interface BypassControl {
  enabled: boolean;
  saved: boolean;
  active: boolean;
  loading: boolean;
  saving: boolean;
  dirty: boolean;
  onChange: (enabled: boolean) => void;
}

export function GeneralSettings({ backend, prefs, save, notify, loginItemAvailable, now, editDirectory, bypass }: {
  backend: BackendState; prefs: Preferences; loginItemAvailable: boolean; now: number;
  save: (preferences: Partial<Preferences>) => Promise<void>;
  editDirectory: () => void; notify: Notify; bypass?: BypassControl;
}) {
  const loadStatus = useCallback(() => api.request('status'), [backend.generation]);
  const reported = useResource(loadStatus, undefined, backend.phase === 'ready');
  const [showLogs, setShowLogs] = useState(false);
  const logs = useResource(loadLogs, 3500, showLogs);
  const status = backend.phase === 'ready' ? reported.data ?? backend.status : backend.status;
  const config = status?.config_path || backend.configPath;
  const action = (work: Promise<unknown>) => void work.catch((error) => notify(errorText(error), true));
  const phase = backend.retryAt === null ? phases[backend.phase]
    : `已断开 · ${secondsUntil(backend.retryAt, now)} 秒后重试`;
  const activeBypass = status ? status.features.bypass : bypass?.active === true;
  const bypassPendingRestart = !!bypass && !bypass.loading && bypass.saved !== activeBypass;
  const bypassWarning = activeBypass || bypass?.enabled || bypass?.saved;
  const bypassBadge = bypass?.dirty && !bypass.loading ? (bypass.enabled ? '待保存开启' : '待保存关闭')
    : bypassPendingRestart ? (bypass.saved ? '已保存开启 · 重启后端后生效' : '已保存关闭 · 重启后端后生效')
    : activeBypass ? '当前后端已开启' : '已关闭（默认）';

  return <>
    <section className="surface settings-group">
      <h2>偏好设置</h2>
      <label className="setting-row"><span>外观</span><select aria-label="外观" value={prefs.theme}
        onChange={(event) => action(save({ theme: event.target.value as Preferences['theme'] }))}>
        <option value="system">跟随系统</option><option value="light">浅色</option><option value="dark">深色</option>
      </select></label>
      <label className="setting-row"><span>桌面通知<small>窗口未聚焦时提醒</small></span>
        <input type="checkbox" role="switch" checked={prefs.notifications}
          onChange={(event) => action(save({ notifications: event.target.checked }))} /></label>
      <label className="setting-row"><span>全局快捷键<small>{isWindows ? 'Ctrl + Alt + 空格' : '⌃ ⌥ 空格'} · 显示或隐藏窗口</small></span>
        <input type="checkbox" role="switch" checked={prefs.globalShortcut}
          onChange={(event) => action(save({ globalShortcut: event.target.checked }))} /></label>
      {!isWindows && <label className="setting-row"><span>登录时启动（在后台）{!loginItemAvailable && <small>仅打包版可用</small>}</span>
        <input type="checkbox" role="switch" aria-label="登录时启动（在后台）"
          disabled={!loginItemAvailable} checked={loginItemAvailable && prefs.openAtLogin}
          onChange={(event) => action(save({ openAtLogin: event.target.checked }))} /></label>}
      <label className="setting-row"><span>退出时确认</span>
        <input type="checkbox" role="switch" checked={prefs.confirmQuit}
          onChange={(event) => action(save({ confirmQuit: event.target.checked }))} /></label>
    </section>
    {bypass && <section className="surface settings-group bypass-settings" aria-label="全局 Bypass" data-warning={bypassWarning || undefined}>
      <header className="row-heading card-header">
        <span className="item-icon"><Icon name="shield" /></span>
        <div className="grow"><h2>全局 Bypass</h2><p className="meta">修改保存并重启后端后生效 · 保留各项原策略</p></div>
        <Badge tone={bypassWarning ? 'warning' : ''}>{bypassBadge}</Badge>
      </header>
      <label className="setting-row" data-field="bypass">
        <span>开启全局 Bypass<small>开启后，Cortana 会自动批准它能决定的所有授权，包括工具、文件、Shell、MCP、浏览器、飞书回复、后台窗口、Claude Code、Codex 和 DeepSeek Harness。审计记录会标记为 bypass。关闭并重启后端后，各模块恢复原有策略。</small></span>
        <input type="checkbox" role="switch" aria-label="开启全局 Bypass"
          disabled={bypass.loading || bypass.saving} checked={bypass.enabled}
          onChange={(event) => bypass.onChange(event.target.checked)} />
      </label>
      <p className="bypass-boundaries">
        <strong>仍保留的边界</strong>
        已停用的模块、工具过滤和你已拒绝的操作仍受限制。子代理、通道和受管存储的访问范围、业务与页面校验、{isWindows ? 'Windows' : 'macOS'} 系统权限及 OAuth 登录要求保持不变。涉及真实信息、密钥、登录或提问时，仍需你本人处理。
      </p>
    </section>}
    <section className="surface settings-group">
      <h2>配置与数据</h2>
      <div className="path-section"><h3>配置文件</h3><p className="path">{config}</p>
        <div className="actions">
          <button className="button" onClick={() => action(api.openConfig())}>打开配置文件</button>
          <button className="button quiet" onClick={() => action(api.reveal({ kind: 'config' }))}>{revealLabel}</button>
        </div>
      </div>
      {status && <div className="path-section"><h3>数据目录</h3><p className="path">{status.data_dir}</p>
        <div className="actions">
          <button className="button" onClick={editDirectory}>更改目录</button>
          <button className="button quiet" onClick={() => action(api.reveal({ kind: 'data' }))}>{revealLabel}</button>
        </div>
      </div>}
    </section>
    <section className={'surface settings-group backend-details' + (backend.phase !== 'ready' || backend.error ? ' unavailable' : '')}>
      <header className="row-heading card-header">
        <PresenceMark state={backend.phase === 'ready' ? 'idle' : 'offline'} />
        <div className="grow"><h2>Cortana 后端</h2><p className="meta">{backend.pid ? `PID ${backend.pid}` : '后端进程未运行'}</p></div>
        <Badge tone={backend.phase === 'ready' ? 'accent' : backend.phase === 'fatal' ? 'danger' : ''}>{phase}</Badge>
      </header>
      <ErrorLine>{backend.error || reported.error}</ErrorLine>
      {status && <Fields rows={[
        ['版本', status.version + ' · 协议 ' + status.protocol], ['模型', status.model], ['时区', 'UTC' + status.timezone],
        ['全局 Bypass', status.features.bypass ? '已开启' : '已关闭'],
        ['Code Agent', codeAgentSummary(status.features)],
        ['LayerFS', layerfsSummary(status.features.code_agent?.layerfs)],
        ['文件读写', status.features.files ? fileModes[status.features.files] : '未启用'],
        ['Shell', status.features.shell ? shellModes[status.features.shell] : '未启用'],
        ['MCP', status.features.mcp ? '已启用' : '未启用'],
        ['自动整理记忆', status.features.sleep_idle_minutes ? `空闲 ${status.features.sleep_idle_minutes} 分钟后` : '已关闭'],
      ]} />}
    </section>
    <details className="surface settings-group backend-log" onToggle={(event) => setShowLogs(event.currentTarget.open)}>
      <summary className="row-heading"><h2 className="grow">后端日志</h2><Icon name="down" /></summary>
      <div className="actions">
        {logs.data && <p className="grow path meta">{logs.data.path}</p>}
        {!!logs.data?.lines.length && <CopyButton text={logs.data.lines.join('\n')} label="复制日志" />}
        <button className="button quiet" onClick={() => void logs.refresh()} disabled={logs.loading}><Icon name="refresh" /> 刷新</button></div>
      <ErrorLine>{logs.error}</ErrorLine>
      <pre className="log-tail">{logs.data?.lines.join('\n') || (logs.loading ? '正在读取…' : '暂无日志')}</pre>
    </details>
  </>;
}
