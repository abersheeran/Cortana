import { useCallback } from 'react';
import type { BackendState, Preferences } from '../../shared/desktop.js';
import { api } from '../api';
import { Badge, CopyButton, ErrorLine, Fields, Icon, useResource, type Notify } from '../components';
import { errorText } from '../format';

const loadLogs = () => api.logs();
const loadTelegram = () => api.telegramPids();
export const phases = { starting: '正在启动', ready: '已连接', fatal: '启动失败', exited: '已断开 · 等待重连' };
const shellModes = { auto: '自动判断', ask: '每次询问', allow: '直接允许' };

export function SettingsScreen({ backend, prefs, save, restart, restarting, notify }: {
  backend: BackendState; prefs: Preferences; save: (preferences: Partial<Preferences>) => Promise<void>;
  restart: () => void; restarting: boolean; notify: Notify;
}) {
  const loadStatus = useCallback(() => api.request('status'), []);
  const reported = useResource(loadStatus, undefined, backend.phase === 'ready');
  const logs = useResource(loadLogs, 3500);
  const telegram = useResource(loadTelegram, 10_000);
  const status = backend.phase === 'ready' ? reported.data ?? backend.status : backend.status;
  const config = status?.config_path || backend.configPath;
  const action = (work: Promise<unknown>) => void work.catch((error) => notify(errorText(error), true));

  return <div className="pane-scroll"><div className="pane settings-pane">
    <section className="surface settings-group">
      <div className="row-heading wrap">
        <span className="item-icon"><Icon name="settings" /></span>
        <div className="grow"><h2>Cortana 后端</h2><p className="meta">{backend.pid ? `PID ${backend.pid}` : '后端进程未运行'}</p></div>
        <Badge tone={backend.phase === 'ready' ? 'accent' : backend.phase === 'fatal' ? 'danger' : ''}>{phases[backend.phase]}</Badge>
        <button className="button" disabled={restarting || backend.phase === 'starting'} onClick={restart}>
          <Icon name="refresh" /> {restarting ? '正在重启…' : '重启后端'}
        </button>
      </div>
      <ErrorLine>{backend.error || reported.error}</ErrorLine>
      {status && <Fields rows={[
        ['版本', status.version + ' · 协议 ' + status.protocol], ['模型', status.model], ['时区', 'UTC' + status.timezone],
        ['Claude Code', status.features.claude_code ? '已启用' : '未启用'],
        ['Shell', status.features.shell ? shellModes[status.features.shell] : '未启用'],
        ['MCP', status.features.mcp ? '已启用' : '未启用'],
        ['自动整理记忆', status.features.sleep_idle_minutes ? `空闲 ${status.features.sleep_idle_minutes} 分钟后` : '已关闭'],
      ]} />}
    </section>
    <div className="settings-grid">
      <section className="surface settings-group">
        <h2>配置与数据</h2>
        <div className="path-section"><h3>配置文件</h3><p className="path">{config}</p>
          <div className="actions">
            <button className="button" onClick={() => action(api.openConfig())}>打开配置文件</button>
            <button className="button quiet" onClick={() => action(api.reveal({ kind: 'config' }))}>在访达中显示</button>
          </div>
        </div>
        {status && <div className="path-section"><h3>数据目录</h3><p className="path">{status.data_dir}</p>
          <button className="button quiet" onClick={() => action(api.reveal({ kind: 'data' }))}>在访达中显示</button>
        </div>}
      </section>
      <section className="surface settings-group">
        <h2>偏好设置</h2>
        <label className="setting-row"><span>外观</span><select aria-label="外观" value={prefs.theme}
          onChange={(event) => action(save({ theme: event.target.value as Preferences['theme'] }))}>
          <option value="system">跟随系统</option><option value="light">浅色</option><option value="dark">深色</option>
        </select></label>
        <label className="setting-row"><span>桌面通知<small>窗口未聚焦时提醒</small></span>
          <input type="checkbox" role="switch" checked={prefs.notifications}
            onChange={(event) => action(save({ notifications: event.target.checked }))} /></label>
        <label className="setting-row"><span>全局快捷键<small>⌃ ⌥ 空格 · 显示或隐藏窗口</small></span>
          <input type="checkbox" role="switch" checked={prefs.globalShortcut}
            onChange={(event) => action(save({ globalShortcut: event.target.checked }))} /></label>
      </section>
    </div>
    <section className="surface settings-group">
      <div className="row-heading"><h2 className="grow">Telegram</h2>
        <Badge>{status ? status.features.telegram ? '已配置' : '未配置' : '配置状态未知'}</Badge></div>
      <p className="meta">桌面应用从不连接 Telegram，可与机器人同时运行。</p>
      <ErrorLine>{telegram.error}</ErrorLine>
      {telegram.data && <p>{telegram.data.length ? '正在运行 · PID ' + telegram.data.join('、') : '暂无机器人进程运行'}</p>}
    </section>
    <section className="surface settings-group">
      <div className="row-heading wrap"><h2 className="grow">后端日志</h2>
        {!!logs.data?.lines.length && <CopyButton text={logs.data.lines.join('\n')} label="复制日志" />}
        <button className="button quiet" onClick={() => void logs.refresh()} disabled={logs.loading}><Icon name="refresh" /> 刷新</button></div>
      {logs.data && <p className="path meta">{logs.data.path}</p>}
      <ErrorLine>{logs.error}</ErrorLine>
      <pre className="log-tail">{logs.data?.lines.join('\n') || '暂无日志'}</pre>
    </section>
  </div></div>;
}
