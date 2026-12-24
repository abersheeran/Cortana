import { isWindows, revealLabel } from '../platform';
import { useCallback, useState } from 'react';
import type { BackendState, Preferences } from '../../shared/desktop.js';
import { api } from '../api';
import { Badge, CopyButton, ErrorLine, Fields, Icon, PresenceMark, useResource, type Notify } from '../components';
import { errorText, secondsUntil } from '../format';

const loadLogs = () => api.logs();
const phases = { starting: '正在启动', ready: '已连接', fatal: '启动失败', exited: '已断开', stopping: '正在停止' };
const fileModes = { auto: '普通读取直接允许', ask: '每次询问', allow: '直接允许' };
const shellModes = { auto: '自动判断', ask: '每次询问', allow: '直接允许' };

export function GeneralSettings({ backend, prefs, save, notify, loginItemAvailable, now, editDirectory }: {
  backend: BackendState; prefs: Preferences; loginItemAvailable: boolean; now: number;
  save: (preferences: Partial<Preferences>) => Promise<void>;
  editDirectory: () => void; notify: Notify;
}) {
  const loadStatus = useCallback(() => api.request('status'), []);
  const reported = useResource(loadStatus, undefined, backend.phase === 'ready');
  const [showLogs, setShowLogs] = useState(false);
  const logs = useResource(loadLogs, 3500, showLogs);
  const status = backend.phase === 'ready' ? reported.data ?? backend.status : backend.status;
  const config = status?.config_path || backend.configPath;
  const action = (work: Promise<unknown>) => void work.catch((error) => notify(errorText(error), true));
  const phase = backend.retryAt === null ? phases[backend.phase]
    : `已断开 · ${secondsUntil(backend.retryAt, now)} 秒后重试`;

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
        ['Claude Code', status.features.claude_code ? '已启用' : '未启用'],
        ['Codex', status.features.codex ? '已启用' : '未启用'],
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
