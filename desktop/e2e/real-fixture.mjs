import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { modelName, startMockOpenAi } from './mock-openai.mjs';

export const releaseBinary = fileURLToPath(new URL('../../target/desktop/release/cortana', import.meta.url));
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

export async function createRealFixture() {
  const root = await mkdtemp(join(tmpdir(), 'cortana-real-e2e-'));
  const home = join(root, 'home');
  const data = join(root, 'data');
  const config = join(root, 'config.toml');
  let mock;
  const close = async () => {
    try {
      await mock?.close();
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  };
  try {
    mock = await startMockOpenAi();
    await mkdir(home);
    await mkdir(join(data, 'memory'), { recursive: true });
    const created = Date.now();
    const next = created + 24 * 60 * 60 * 1000;
    await Promise.all([
      writeFile(join(data, 'memory/MEMORY.md'), `# ${memoryTitle}\n\n这是本次离线测试预置的记忆。\n`),
      writeFile(join(data, 'tasks.json'), JSON.stringify({ next_id: taskId + 1, tasks: [{
        id: taskId, origin: 'cli', prompt: taskPrompt, created, start: { at: next }, next, every_minutes: 1440,
      }] })),
      writeFile(config, `data_dir = ${JSON.stringify(data)}
timezone = "+08:00"

[model]
name = "${modelName}"
base_url = "${mock.baseUrl}"
api_key = "placeholder"

[topic]
context_tokens = 40

[shell]
approval = "ask"

[sleep]
idle_minutes = 0
`),
    ]);
    return { root, data, config, mock, close, env: { HOME: home, TMPDIR: root, PATH: '/usr/bin:/bin', CORTANA_CONFIG: config } };
  } catch (error) {
    await close();
    throw error;
  }
}
