const toggle = document.querySelector('#toggle');
const badge = document.querySelector('#badge');
const title = document.querySelector('#title');
const note = document.querySelector('#note');
const hint = document.querySelector('#hint');
const forget = document.querySelector('#forget');
const share = document.querySelector('#share');
const site = document.querySelector('#site');
const shareNote = document.querySelector('#shareNote');
const read = document.querySelector('#read');
const live = document.querySelector('#live');
const control = document.querySelector('#control');
const release = document.querySelector('#release');
let selected;
let windowId,
  connected = false;
const status = (op, mode) =>
  chrome.runtime.sendMessage({
    op,
    windowId,
    id: selected?.id,
    origin: selected?.origin,
    ...(mode ? { mode, url: selected.url } : {}),
  });
function renderShare(s) {
  share.hidden = !s.connected || !s.here || !selected || s.taskTab;
  if (share.hidden) return;
  const mode = s.borrowed || s.selection;
  site.textContent = selected.origin;
  live.hidden = read.hidden = control.hidden = !!mode || s.reservedElsewhere;
  release.hidden = !mode;
  shareNote.textContent = mode
    ? (s.borrowed ? '正在使用此页' : '此页已持续授权') +
      { read: '（只读）', live: '（原页操作）', control: '（受保护操作）' }[mode] +
      (mode === 'live'
        ? '。保留现有连接。每次点击和输入均需确认，网页自身的通信照常运行。'
        : '。后续任务可直接使用，写入仍需确认。') +
      '撤销、关闭此页或离开此网站后失效。'
    : s.reservedElsewhere
      ? '此网站已有另一个标签页获授权。如需切换，请先撤销原页授权。'
      : '仅共享此标签页，后续任务可复用。原页操作保留聊天连接，点击和输入逐次确认，网页自身的通信不受拦截。受保护刷新可能丢失未保存内容。';
}
async function selectPage(mode) {
  live.disabled = read.disabled = control.disabled = release.disabled = true;
  try {
    render(await status(mode ? 'grant' : 'withdraw', mode));
  } catch {
    shareNote.textContent = '此页目前无法共享。请确认页面已加载，重新打开扩展再试。';
  } finally {
    live.disabled = read.disabled = control.disabled = release.disabled = false;
  }
}
read.onclick = () => selectPage('read');
live.onclick = () => selectPage('live');
control.onclick = () => selectPage('control');
release.onclick = () => selectPage();
function render(s) {
  if (!s || s.error) throw Error();
  connected = s.busy;
  badge.classList.toggle('on', !!s.connected);
  badge.textContent = s.connected ? '已连接' : s.busy ? '连接中' : '未连接';
  title.textContent = s.connected ? (s.here ? '此窗口已授权' : '其他窗口已授权') : '共享日常 Chrome';
  note.textContent = s.connected
    ? s.count
      ? '正在操作 ' + s.count + ' 个任务页。切换标签不会中断，写入前仍需确认。'
      : '自动连接已开启。默认新建后台页，也可以单独授权当前页。'
    : s.autoConnect
      ? '已开启自动连接，当前尚未连接。可在此窗口重新连接或关闭自动连接。'
      : '允许后，重启 Chrome 会自动连接此资料的普通窗口。已有页需单独授权，写入前仍需确认。';
  renderShare(s);
  toggle.classList.toggle('secondary', s.busy);
  toggle.textContent = s.busy ? (s.count ? '取消操作并断开' : '断开连接') : '允许此窗口';
  forget.hidden = s.busy || !s.autoConnect;
  hint.textContent =
    s.borrowed || s.selection
      ? '断开连接或重启 Chrome 后，需要重新授权此页。撤销不会关页。'
      : s.busy
        ? '点调试栏的「取消」或在这里断开，会关闭自动连接。移出分组可单独接管任务页。'
        : '手动取消或断开后，重启也不会重连。再次允许此窗口即可恢复。';
  toggle.disabled = false;
}
function failed() {
  share.hidden = true;
  badge.textContent = '未连接';
  note.textContent = '连接失败。请确认已安装本机连接程序，且其他 Chrome 资料没有占用连接。';
  toggle.disabled = false;
  connected = false;
  toggle.textContent = '重试连接';
}
forget.onclick = async () => {
  forget.disabled = true;
  try {
    render(await status('disable'));
  } catch {
    failed();
  } finally {
    forget.disabled = false;
  }
};
toggle.onclick = async () => {
  toggle.disabled = true;
  const opening = !connected;
  try {
    let state = await status(opening ? 'enable' : 'disable');
    for (let i = 0; opening && state.busy && !state.connected && i < 24; i++) {
      await new Promise(r => setTimeout(r, 120));
      state = await status('status');
    }
    if (opening && !state.connected) throw Error();
    render(state);
  } catch {
    failed();
  }
};
chrome.windows
  .getCurrent()
  .then(async w => {
    windowId = w.id;
    // Capture only the page the owner was viewing when opening the toolbar.
    const [tab] = await chrome.tabs.query({ windowId, active: true });
    if (
      tab &&
      !tab.incognito &&
      !tab.pinned &&
      !tab.discarded &&
      !tab.pendingUrl &&
      (tab.status === 'complete' || tab.status === 'loading') &&
      /^https?:\/\//.test(tab.url)
    ) {
      selected = { id: tab.id, url: tab.url, origin: new URL(tab.url).origin };
    }
    return status('status');
  })
  .then(render, failed);
