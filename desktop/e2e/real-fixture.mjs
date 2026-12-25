import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { modelName, startMockOpenAi } from './mock-openai.mjs';
import { ownerId, startMockTelegram, token } from './mock-telegram.mjs';

const binary = process.env.CORTANA_BACKEND_BIN || process.env.CORTANA_RELEASE_BIN;
export const releaseBinary = binary ? resolve(binary)
  : fileURLToPath(new URL('../../target/desktop/release/cortana' + (process.platform === 'win32' ? '.exe' : ''), import.meta.url));
export const releaseMissing = `Release backend missing at ${releaseBinary}. Run cargo build --release -p cortana with CARGO_TARGET_DIR=target/desktop from the repo root.`;
export const memoryTitle = '桌面端测试记忆';
export const taskPrompt = '在终端检查备份';
export const taskId = 7;

/** @param {number} pid */
export function running(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    if (error.code === 'ESRCH') return false;
    if (error.code === 'EPERM') return true;
    throw error;
  }
}

export async function createRealFixture({ telegram = false } = {}) {
  const root = await mkdtemp(join(tmpdir(), 'cortana-real-e2e-'));
  const home = join(root, 'home');
  const data = join(root, 'data');
  const config = join(root, 'config.toml');
  const cliConfig = join(root, 'telegram-cli.toml');
  let mock;
  let bot;
  const close = async () => {
    try {
      await Promise.all([mock?.close(), bot?.close()]);
    } finally {
      await rm(root, { recursive: true, force: true, maxRetries: 4 });
    }
  };
  try {
    mock = await startMockOpenAi();
    if (telegram) bot = await startMockTelegram();
    await mkdir(home);
    await mkdir(join(data, 'memory'), { recursive: true });
    const created = Date.now();
    const next = created + 24 * 60 * 60 * 1000;
    const baseConfig = `data_dir = ${JSON.stringify(data)}
timezone = "+08:00"

[model]
name = "${modelName}"
base_url = "${mock.baseUrl}"
api_key = "placeholder"

[topic]
# Fit the opening exchange and trigger compaction after the shell tool step.
context_tokens = 64

[shell]
approval = "ask"

[sleep]
idle_minutes = 0
`;
    const telegramConfig = bot ? `
[telegram]
token = "${token}"
allowed_users = [${ownerId}]
api_base = "${bot.baseUrl}"
` : '';
    await Promise.all([
      writeFile(join(data, 'memory/MEMORY.md'), `# ${memoryTitle}\n\n这是本次离线测试预置的记忆。\n`),
      writeFile(join(data, 'tasks.json'), JSON.stringify({ next_id: taskId + 1, tasks: [{
        id: taskId, origin: 'cli', prompt: taskPrompt, created, start: { at: next }, next, every_minutes: 1440,
      }] })),
      writeFile(config, baseConfig + telegramConfig + (bot ? 'enabled = false\n' : ''), { mode: 0o600 }),
      ...(bot ? [writeFile(cliConfig, baseConfig + telegramConfig, { mode: 0o600 })] : []),
    ]);
    /** @type {Record<string, string>} */
    const env = {
        ...(process.platform === 'win32' ? {
          SystemRoot: process.env.SystemRoot || 'C:\\Windows', USERPROFILE: home, TEMP: root, TMP: root,
          PATH: process.env.PATH || '', PATHEXT: process.env.PATHEXT || '.EXE;.CMD',
          ...(process.env.ProgramFiles && { ProgramFiles: process.env.ProgramFiles }),
          ...(process.env.PSModuleAnalysisCachePath && { PSModuleAnalysisCachePath: process.env.PSModuleAnalysisCachePath }),
          LOCALAPPDATA: home, APPDATA: home, WINDIR: process.env.WINDIR || 'C:\\Windows',
          COMSPEC: process.env.ComSpec || 'C:\\Windows\\System32\\cmd.exe',
        } : { PATH: '/usr/bin:/bin' }),
        HOME: home, TMPDIR: root, CORTANA_CONFIG: config,
    };
    return {root, data, config, cliConfig, mock, bot, close, env};
  } catch (error) {
    await close();
    throw error;
  }
}
