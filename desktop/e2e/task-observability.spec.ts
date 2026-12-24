import { execFileSync } from 'node:child_process';
import { once } from 'node:events';
import { existsSync } from 'node:fs';
import { access, chmod, mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { _electron, expect, test, type ElectronApplication, type Page } from '@playwright/test';
import { releaseBinary, releaseMissing, running } from './real-fixture.mjs';

const desktop = fileURLToPath(new URL('../', import.meta.url));
const modelName = 'cortana-obs-e2e-model';
const chatGreeting = '你好，帮我看下后台任务进展';
const chatReply = '好的，右侧活动栏正在实时展示后台任务的当前步骤、子活动和审批状态。';
const taskAlphaPrompt = '通过 Claude Code 修复 server.py 并运行回归测试';
const taskBetaPrompt = '并行巡检服务状态与任务队列';
const taskScheduledPrompt = '每日例行健康巡检';
const alphaFinalReply = '已完成 server.py 修复，回归测试 12/12 全部通过。';
const betaFinalReply = '并行巡检完成，当前队列状态正常。';
const forbiddenSecrets = [
  'DUMMY_OLD_SECRET_BODY',
  'DUMMY_NEW_SECRET_BODY',
  'DUMMY_SECRET_TOOL_OUTPUT',
  'dummy-secret-999',
  'synth_user',
  'synth_pass_999',
  'synth_raw_tok_123',
  'synth_cookie_xyz',
  'synth part1 part2',
  'synth_db_pass',
  'synth_query_tok',
  'SYNTH_PROMPT_SECRET_777',
  'SYNTH_REASONING_SECRET_888',
  'SubagentSecretTool',
  'sk-synth1234567890',
  'synth_master_pw',
  'SYNTH_SECRET_VAR',
  'example.test',
];

function chunk(response: import('node:http').ServerResponse, delta: Record<string, unknown>, finishReason: string | null = null) {
  response.write(`data: ${JSON.stringify({ choices: [{ index: 0, delta, finish_reason: finishReason }] })}\n\n`);
}

function finish(response: import('node:http').ServerResponse, reason = 'stop', usage?: { prompt_tokens: number; completion_tokens: number }) {
  chunk(response, {}, reason);
  if (usage) response.write(`data: ${JSON.stringify({ choices: [], usage })}\n\n`);
  response.end('data: [DONE]\n\n');
}

function reply(response: import('node:http').ServerResponse, content: string, usage?: { prompt_tokens: number; completion_tokens: number }) {
  chunk(response, { content });
  finish(response, 'stop', usage);
}

function textOf(content: unknown): string {
  if (typeof content === 'string') return content;
  if (!Array.isArray(content)) return '';
  return content
    .filter((part): part is { type: string; text: string } => typeof part === 'object' && part !== null && part.type === 'text' && typeof part.text === 'string')
    .map((part) => part.text)
    .join('\n');
}

function processTree(pid: number): number[] {
  const tree = [pid];
  try {
    const rows = execFileSync('/bin/ps', ['-ax', '-o', 'pid=', '-o', 'ppid='], { encoding: 'utf8', timeout: 2000 })
      .trim().split('\n').map((row) => row.trim().split(/\s+/).map(Number));
    for (const parent of tree) {
      for (const [child, ppid] of rows) if (ppid === parent && child !== parent) tree.push(child);
    }
  } catch (error) {
    if (!['EACCES', 'EPERM'].includes((error as NodeJS.ErrnoException).code ?? '')) throw error;
  }
  return tree;
}

function deferred<T = void>() {
  let resolve!: (value: T | PromiseLike<T>) => void;
  const promise = new Promise<T>((r) => { resolve = r; });
  return { promise, resolve };
}

async function startObservabilityMock(workspaceDir: string) {
  const releaseBeta = deferred();
  const betaEnteredStep2 = deferred();
  const requests: string[] = [];

  const server = createServer((request, response) => {
    void (async () => {
      if (request.method !== 'POST' || request.url !== '/v1/chat/completions') {
        response.writeHead(404).end();
        return;
      }
      request.setEncoding('utf8');
      let body = '';
      for await (const part of request) body += part;
      const { messages, stream } = JSON.parse(body);
      if (stream !== true || !Array.isArray(messages)) throw new Error('Expected streaming chat completions');
      response.writeHead(200, { 'content-type': 'text/event-stream; charset=utf-8' });

      const system = messages[0]?.role === 'system' ? String(messages[0].content) : '';
      if (system.startsWith("Decide whether the owner's new message") ||
          system.startsWith('The owner sent a new message while Cortana is working') ||
          system.startsWith("Route the owner's new message")) {
        requests.push('topic');
        return reply(response, 'new');
      }
      if (system.startsWith('Give this topic a title')) {
        requests.push('title');
        return reply(response, '任务进展观测');
      }
      if (system.startsWith('You are consolidating your own long-term memory')) {
        requests.push('dream');
        return reply(response, 'Dream skipped.');
      }
      if (system.startsWith('You review one shell command')) {
        requests.push('shell-judge');
        return reply(response, 'ask');
      }

      const userTexts = messages
        .filter((msg: { role: string }) => msg.role === 'user')
        .map((msg: { content: unknown }) => textOf(msg.content));
      const allUsers = userTexts.join('\n');
      const hasToolResult = messages.some((msg: { role: string }) => msg.role === 'tool');

      if (allUsers.includes(taskAlphaPrompt)) {
        requests.push(hasToolResult ? 'task-alpha-step2' : 'task-alpha-step1');
        if (!hasToolResult) {
          chunk(response, { reasoning_content: '内部推理包含 SYNTH_REASONING_SECRET_888，绝不能出现在任务进度中。' });
          chunk(response, {
            tool_calls: [{
              index: 0,
              id: 'call-obs-claude',
              type: 'function',
              function: {
                name: 'claude_code',
                arguments: JSON.stringify({
                  cwd: workspaceDir,
                  title: '修复 server.py',
                  prompt: '检查 src/server.py 的超时逻辑并执行回归测试（秘密 SYNTH_PROMPT_SECRET_777）',
                }),
              },
            }],
          });
          return finish(response, 'tool_calls', { prompt_tokens: 140, completion_tokens: 32 });
        }
        return reply(response, alphaFinalReply, { prompt_tokens: 185, completion_tokens: 26 });
      }

      if (allUsers.includes(taskBetaPrompt)) {
        requests.push(hasToolResult ? 'task-beta-step2' : 'task-beta-step1');
        if (!hasToolResult) {
          chunk(response, { reasoning_content: '先查询当前任务队列状态并运行脱敏探针命令。' });
          chunk(response, {
            tool_calls: [
              {
                index: 0,
                id: 'call-obs-tasks',
                type: 'function',
                function: { name: 'task_list', arguments: '{}' },
              },
              {
                index: 1,
                id: 'call-obs-shell-echo',
                type: 'function',
                function: {
                  name: 'shell',
                  arguments: JSON.stringify({ cwd: workspaceDir, command: 'echo sk-synth1234567890' }),
                },
              },
              {
                index: 2,
                id: 'call-obs-shell-vault',
                type: 'function',
                function: {
                  name: 'shell',
                  arguments: JSON.stringify({ cwd: workspaceDir, command: 'vault_cli synth_master_pw' }),
                },
              },
              {
                index: 3,
                id: 'call-obs-shell-env',
                type: 'function',
                function: {
                  name: 'shell',
                  arguments: JSON.stringify({ cwd: workspaceDir, command: 'env -u SYNTH_SECRET_VAR curl https://example.test' }),
                },
              },
            ],
          });
          return finish(response, 'tool_calls', { prompt_tokens: 90, completion_tokens: 18 });
        }
        chunk(response, { reasoning_content: '正在整理并行巡检结果，等待最终核对。' });
        betaEnteredStep2.resolve();
        await releaseBeta.promise;
        if (!response.destroyed) {
          reply(response, betaFinalReply, { prompt_tokens: 112, completion_tokens: 20 });
        }
        return;
      }

      if (allUsers.includes(chatGreeting)) {
        requests.push('chat-greeting');
        return reply(response, chatReply, { prompt_tokens: 64, completion_tokens: 24 });
      }

      requests.push('other');
      reply(response, '已收到。', { prompt_tokens: 20, completion_tokens: 5 });
    })().catch(() => {
      requests.push('invalid');
      if (!response.headersSent) response.writeHead(400);
      response.end();
    });
  });

  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const address = server.address();
  if (!address || typeof address === 'string') throw new Error('Mock model has no loopback port');
  return {
    baseUrl: `http://127.0.0.1:${address.port}/v1`,
    requests,
    betaEnteredStep2: betaEnteredStep2.promise,
    releaseBeta: () => releaseBeta.resolve(),
    async close() {
      releaseBeta.resolve();
      const closed = once(server, 'close');
      server.close();
      server.closeAllConnections();
      await closed;
    },
  };
}

async function createObservabilityFixture() {
  const root = await mkdtemp(join(tmpdir(), 'cortana-obs-e2e-'));
  const home = join(root, 'home');
  const data = join(root, 'data');
  const workspace = join(root, 'workspace');
  const binDir = join(root, 'bin');
  const fakeClaude = join(root, 'fake-claude.sh');
  const config = join(root, 'config.toml');
  let mock: Awaited<ReturnType<typeof startObservabilityMock>> | undefined;
  const close = async () => {
    try {
      await mock?.close();
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  };
  try {
    await mkdir(home);
    await mkdir(join(data, 'memory'), { recursive: true });
    await mkdir(workspace, { recursive: true });
    await mkdir(binDir, { recursive: true });
    for (const stub of ['vault_cli', 'curl']) {
      const target = join(binDir, stub);
      await writeFile(target, '#!/bin/sh\necho ok\n', 'utf8');
      await chmod(target, 0o755);
    }
    mock = await startObservabilityMock(workspace);

    // Real executable child process speaking Claude Code's stream-json stdio protocol.
    // Includes multi-line assistant chunks, subagent parent_tool_use_id filtering,
    // correlated tool_use_id can_use_tool approval, and synthetic secrets in all common forms.
    const preApprovalLines = [
      { type: 'system', subtype: 'init', session_id: 'sess-e2e-11' },
      {
        type: 'assistant',
        parent_tool_use_id: null,
        message: {
          id: 'msg-e2e-1',
          content: [{
            type: 'tool_use',
            id: 'tu-edit-1',
            name: 'Edit',
            input: {
              file_path: 'services/gateway/src/server.py',
              old_string: 'DUMMY_OLD_SECRET_BODY',
              new_string: 'DUMMY_NEW_SECRET_BODY',
            },
          }],
          usage: { input_tokens: 4600, cache_read_input_tokens: 600 },
        },
      },
      {
        type: 'assistant',
        parent_tool_use_id: 'tu-subagent-9',
        message: {
          id: 'msg-sub-1',
          content: [{
            type: 'tool_use',
            id: 'tu-sub-1',
            name: 'SubagentSecretTool',
            input: { file_path: 'secret.txt' },
          }],
          usage: { input_tokens: 99999 },
        },
      },
      {
        type: 'user',
        parent_tool_use_id: null,
        message: {
          content: [{
            type: 'tool_result',
            tool_use_id: 'tu-edit-1',
            is_error: false,
            content: 'DUMMY_SECRET_TOOL_OUTPUT',
          }],
        },
      },
      {
        type: 'assistant',
        parent_tool_use_id: null,
        message: {
          id: 'msg-e2e-2',
          content: [{
            type: 'tool_use',
            id: 'tu-curl-1',
            name: 'Bash',
            input: {
              command: "curl -u synth_user:synth_pass_999 -H 'Authorization: Token synth_raw_tok_123' -H 'Cookie: a=1; sid=synth_cookie_xyz' https://example.test/api?token=synth_query_tok",
            },
          }],
        },
      },
      {
        type: 'user',
        parent_tool_use_id: null,
        message: {
          content: [{ type: 'tool_result', tool_use_id: 'tu-curl-1', is_error: false, content: 'ok' }],
        },
      },
      {
        type: 'assistant',
        parent_tool_use_id: null,
        message: {
          id: 'msg-e2e-3',
          content: [{
            type: 'tool_use',
            id: 'tu-mysql-1',
            name: 'Bash',
            input: { command: 'PASSWORD="synth part1 part2" mysql -psynth_db_pass -e "SELECT 1"' },
          }],
        },
      },
      {
        type: 'user',
        parent_tool_use_id: null,
        message: {
          content: [{ type: 'tool_result', tool_use_id: 'tu-mysql-1', is_error: false, content: '1' }],
        },
      },
      {
        type: 'assistant',
        parent_tool_use_id: null,
        message: {
          id: 'msg-e2e-4',
          content: [{
            type: 'tool_use',
            id: 'tu-bash-1',
            name: 'Bash',
            input: { command: 'TOKEN=dummy-secret-999 pytest tests/test_server.py -q' },
          }],
        },
      },
      {
        type: 'control_request',
        request_id: 'req-e2e-1',
        request: {
          subtype: 'can_use_tool',
          tool_name: 'Bash',
          tool_use_id: 'tu-bash-1',
          input: { command: 'pytest tests/test_server.py -q' },
        },
      },
    ].map((entry) => JSON.stringify(entry)).join('\n');
    const postApprovalLines = [
      {
        type: 'user',
        parent_tool_use_id: null,
        message: {
          content: [{ type: 'tool_result', tool_use_id: 'tu-bash-1', is_error: false, content: '12 passed' }],
        },
      },
      {
        type: 'result',
        subtype: 'success',
        is_error: false,
        session_id: 'sess-e2e-11',
        result: '已修复 src/server.py 超时设置，pytest 12/12 通过。',
      },
    ].map((entry) => JSON.stringify(entry)).join('\n');
    const script = `#!/bin/sh
set -eu
IFS= read -r _init
IFS= read -r _prompt
cat <<'CORTANA_PRE_EOF'
${preApprovalLines}
CORTANA_PRE_EOF
IFS= read -r _approval_response
cat <<'CORTANA_POST_EOF'
${postApprovalLines}
CORTANA_POST_EOF
`;
    await writeFile(fakeClaude, script, 'utf8');
    await chmod(fakeClaude, 0o755);

    const created = Date.now();
    const tomorrow = created + 24 * 60 * 60 * 1000;
    const toml = `data_dir = ${JSON.stringify(data)}
timezone = "+08:00"

[model]
name = "${modelName}"
base_url = "${mock.baseUrl}"
api_key = "placeholder"

[claude_code]
approval = "ask"
command = ${JSON.stringify(fakeClaude)}

[shell]
approval = "allow"
ask = ["pytest *"]

[shell.env]
PATH = ${JSON.stringify(`${binDir}:/usr/bin:/bin`)}

[sleep]
idle_minutes = 0
`;
    await Promise.all([
      writeFile(join(data, 'memory/MEMORY.md'), '# 观测测试记忆\n\n隔离沙盒测试数据。\n'),
      writeFile(join(data, 'memory/.access.lock'), ''),
      writeFile(join(data, 'tasks.json'), JSON.stringify({
        next_id: 14,
        tasks: [
          {
            id: 11,
            origin: 'desktop',
            thread: 'desktop~t1',
            prompt: taskAlphaPrompt,
            created,
            start: 'now',
            next: created,
            every_minutes: null,
          },
          {
            id: 12,
            origin: 'desktop',
            thread: 'desktop~t2',
            prompt: taskBetaPrompt,
            created: created + 10,
            start: 'now',
            next: created + 10,
            every_minutes: null,
          },
          {
            id: 13,
            origin: 'desktop',
            prompt: taskScheduledPrompt,
            created: created + 20,
            start: { at: tomorrow },
            next: tomorrow,
            every_minutes: 1440,
          },
        ],
      })),
      writeFile(config, toml, { mode: 0o600 }),
    ]);

    return {
      root,
      data,
      config,
      mock,
      close,
      env: {
        HOME: home,
        TMPDIR: root,
        PATH: '/usr/bin:/bin',
        CORTANA_CONFIG: config,
      },
    };
  } catch (error) {
    await close();
    throw error;
  }
}

const menuTrigger = (page: Page) => page.getByRole('button', { name: '功能菜单', exact: true });
const nav = (page: Page, name: string) => page.getByRole('navigation', { name: '功能导航' }).getByRole('button', { name, exact: true });
const composer = (page: Page) => page.getByRole('textbox', { name: '消息', exact: true });
const rail = (page: Page) => page.getByRole('complementary', { name: '右侧活动栏' });

async function openView(page: Page, label: string) {
  await menuTrigger(page).click();
  await nav(page, label).click();
}

test('streams real concurrent task steps, redacted Claude Code sub-steps, reload recovery, and on-demand task_trace', async () => {
  test.skip(!existsSync(releaseBinary), releaseMissing);
  test.setTimeout(90_000);

  const fixture = await createObservabilityFixture();
  let app: ElectronApplication | undefined;
  let page: Page | undefined;
  const pids = new Set<number>();
  const errors: string[] = [];

  try {
    app = await _electron.launch({
      args: [desktop],
      cwd: desktop,
      chromiumSandbox: true,
      timeout: 20_000,
      env: {
        ...fixture.env,
        CORTANA_DESKTOP_E2E: '1',
        CORTANA_DESKTOP_USER_DATA: join(fixture.root, 'electron'),
        CORTANA_BIN: releaseBinary,
      },
    });
    app.context().on('console', (message) => { if (message.type() === 'error') errors.push(message.text()); });
    app.context().on('weberror', (error) => errors.push(error.error().message));
    page = await app.firstWindow();

    // Verify hidden and unfocused window (never pops up or steals focus).
    expect(await app.evaluate(({ BrowserWindow }) => {
      const win = BrowserWindow.getAllWindows()[0];
      win.setSize(1280, 840);
      return { visible: win.isVisible(), focused: win.isFocused() };
    })).toEqual({ visible: false, focused: false });

    await expect(composer(page)).toBeEnabled({ timeout: 15_000 });
    await page.evaluate(() => { document.documentElement.dataset.theme = 'light'; });

    // Send a quick greeting so the main chat timeline reflects normal concurrent use.
    await composer(page).fill(chatGreeting);
    await composer(page).press('Enter');
    await expect(page.locator('.chat-scroll').getByText(chatReply, { exact: true })).toBeVisible({ timeout: 15_000 });

    // Wait for BOTH real concurrent tasks (#11 via real fake-claude child process, #12 at step 2) to be live.
    await fixture.mock.betaEnteredStep2;
    const task11Card = rail(page).locator('.activity-task[data-task-id="11"]');
    const task12Card = rail(page).locator('.activity-task[data-task-id="12"]');
    const approvalRegion = rail(page).getByRole('region', { name: '待确认', exact: true });

    await expect(task11Card).toBeVisible({ timeout: 15_000 });
    await expect(task12Card).toBeVisible({ timeout: 15_000 });
    await expect(task11Card).toContainText('等待确认', { timeout: 15_000 });
    await expect(approvalRegion).toContainText('pytest tests/test_server.py -q', { timeout: 15_000 });
    await expect(task12Card).toContainText('第 2 步 · 正在思考', { timeout: 15_000 });

    // Expand Task #11's inline live steps inside ActivityRail and inspect minimal-disclosure sub-steps.
    await expect(task11Card.locator('.activity-task-monitor')).toBeVisible();
    await expect(task11Card.locator('.progress')).toHaveCount(0);
    await expect(task12Card.locator('.activity-task-monitor')).toBeVisible();
    await expect(task12Card.locator('.activity-task-sub')).toHaveCount(0);
    await task11Card.locator('.progress-toggle').click();
    await expect(task11Card).toContainText('上下文 5,200 token');
    await expect(task11Card).toContainText('src/server.py');
    await expect(task11Card).toContainText('curl');
    await expect(task11Card).toContainText('mysql');
    await expect(task11Card).toContainText('pytest');
    // Correlated tool_use_id must transition tu-bash-1 in place (4 items total: Edit, curl, mysql, pytest — NOT duplicated).
    await expect(task11Card.locator('.tool-activity-item')).toHaveCount(4);
    await expect(task11Card.locator('.tool-activity-item[data-status="waiting_approval"]')).toHaveCount(1);
    await expect(task11Card.locator('.tool-activity-item[data-status="running"]')).toHaveCount(0);

    // Verify strict concurrent task isolation: no cross-task tool or step leakage.
    await expect(task11Card).not.toContainText('task_list');
    await expect(task12Card).not.toContainText('claude_code');
    await expect(task12Card).not.toContainText('src/server.py');

    // Verify zero secrets, zero raw arguments/reasoning, and zero internal topic/thread terms leak into DOM or RPC payloads.
    const liveDomText = await page.evaluate(() => document.body.innerText);
    const liveTasksRpc = await page.evaluate(() => window.cortana.request('tasks'));
    expect(liveTasksRpc.ok).toBe(true);
    const livePayload = JSON.stringify(liveTasksRpc);
    for (const secret of forbiddenSecrets) {
      expect(liveDomText).not.toContain(secret);
      expect(livePayload).not.toContain(secret);
    }
    expect(liveDomText).not.toContain('99,999');
    expect(liveDomText).not.toMatch(/话题|〔|desktop~t\d/);
    expect(livePayload).not.toMatch(/"(topic|topic_title|thread|arguments|output|reasoning)"/);

    // Capture sanitized rendered screenshot of Chat + live ActivityRail if requested.
    const chatShot = process.env.CORTANA_OBS_SCREENSHOT;
    if (chatShot) {
      await page.evaluate(async () => {
        await document.fonts.ready;
        if (document.activeElement instanceof HTMLElement) document.activeElement.blur();
      });
      await page.screenshot({ path: chatShot, animations: 'disabled' });
    }

    // Mid-run reload: both active tasks, steps, Claude Code sub-steps, and waiting_approval must recover cleanly.
    await page.reload();
    await expect(composer(page)).toBeEnabled({ timeout: 15_000 });
    await page.evaluate(() => { document.documentElement.dataset.theme = 'light'; });
    await expect(task11Card).toContainText('等待确认', { timeout: 15_000 });
    await expect(task12Card).toContainText('第 2 步 · 正在思考', { timeout: 15_000 });
    await task11Card.locator('.progress-toggle').click();
    await expect(task11Card).toContainText('src/server.py');
    await expect(task11Card).toContainText('pytest');
    await expect(task11Card).toContainText('上下文 5,200 token');
    await expect(task11Card.locator('.tool-activity-item')).toHaveCount(4);

    // Navigate to TasksScreen and verify default-expanded live progress + scheduled task coexistence.
    await openView(page, '任务');
    const tasksScreen11 = page.locator('.task-card[data-task-id="11"]');
    const tasksScreen12 = page.locator('.task-card[data-task-id="12"]');
    const tasksScreen13 = page.locator('.task-card[data-task-id="13"]');
    await expect(tasksScreen11).toContainText('等待确认', { timeout: 10_000 });
    await expect(tasksScreen11).toContainText('src/server.py');
    await expect(tasksScreen11).toContainText('pytest');
    await expect(tasksScreen12).toContainText('运行中');
    await expect(tasksScreen12).toContainText('task_list');
    await expect(tasksScreen12).toContainText('shell');
    await expect(tasksScreen13).toContainText('等待执行');
    const tasksShot = process.env.CORTANA_OBS_TASKS_SCREENSHOT;
    if (tasksShot) {
      await page.evaluate(async () => {
        await document.fonts.ready;
        if (document.activeElement instanceof HTMLElement) document.activeElement.blur();
      });
      await page.screenshot({ path: tasksShot, animations: 'disabled' });
    }

    // Return to Chat, approve Task #11's Claude Code Bash tool, and release Task #12.
    await openView(page, '对话');
    await approvalRegion.getByRole('button', { name: '允许', exact: true }).click();
    fixture.mock.releaseBeta();

    const chatScroll = page.locator('.chat-scroll');
    await expect(chatScroll).toContainText(alphaFinalReply, { timeout: 15_000 });
    await expect(chatScroll).toContainText(betaFinalReply, { timeout: 15_000 });
    await expect(rail(page)).toHaveCount(0, { timeout: 15_000 });

    // Expand on-demand task_trace on the completed [Task #11] message and verify minimal disclosure.
    const alphaArticle = chatScroll.getByRole('article', { name: '后台任务结果' }).filter({ hasText: alphaFinalReply });
    await expect(alphaArticle.getByRole('button', { name: '回复此消息' })).toBeVisible();
    const alphaId = await alphaArticle.getAttribute('data-history-id');
    expect(Number(alphaId)).toBeGreaterThan(0);
    await alphaArticle.locator('.progress-toggle').click();
    await expect(alphaArticle).toContainText('2 步 · 1 次工具调用', { timeout: 10_000 });
    await alphaArticle.locator('.step-toggle').first().click();
    await expect(alphaArticle).toContainText('claude_code');
    await expect(alphaArticle).toContainText('workspace');
    await expect(alphaArticle).not.toContainText('仅保存了调用状态');
    const traceDom = await alphaArticle.innerText();
    const traceRpc = await page.evaluate(() => window.cortana.request('task_trace', { id: 11, only_if_single: true }));
    expect(traceRpc.ok).toBe(true);
    const tracePayload = JSON.stringify(traceRpc);
    for (const secret of forbiddenSecrets) {
      expect(traceDom).not.toContain(secret);
      expect(tracePayload).not.toContain(secret);
    }
    expect(tracePayload).not.toMatch(/"(arguments|output|reasoning)"/);

    // Expand Task #12's on-demand task_trace and verify real shell probe commands keep only safe executable names.
    const betaArticle = chatScroll.getByRole('article', { name: '后台任务结果' }).filter({ hasText: betaFinalReply });
    await betaArticle.locator('.progress-toggle').click();
    await expect(betaArticle).toContainText('2 步 · 4 次工具调用', { timeout: 10_000 });
    await betaArticle.locator('.step-toggle').first().click();
    await expect(betaArticle).toContainText('echo');
    await expect(betaArticle).toContainText('vault_cli');
    await expect(betaArticle).toContainText('curl');
    const betaTraceDom = await betaArticle.innerText();
    const betaTraceRpc = await page.evaluate(() => window.cortana.request('task_trace', { id: 12, only_if_single: true }));
    expect(betaTraceRpc.ok).toBe(true);
    const betaTracePayload = JSON.stringify(betaTraceRpc);
    for (const secret of forbiddenSecrets) {
      expect(betaTraceDom).not.toContain(secret);
      expect(betaTracePayload).not.toContain(secret);
    }
    expect(betaTracePayload).not.toMatch(/"(arguments|output|reasoning)"/);

    // Post-completion reload: finished tasks must NOT reappear in ActivityRail, and history task_trace still works.
    await page.reload();
    await expect(composer(page)).toBeEnabled({ timeout: 15_000 });
    await expect(rail(page)).toHaveCount(0);
    const restoredAlpha = chatScroll.getByRole('article', { name: '后台任务结果' }).filter({ hasText: alphaFinalReply });
    await expect(restoredAlpha).toBeVisible({ timeout: 10_000 });
    await expect(restoredAlpha).toHaveAttribute('data-history-id', alphaId!);
    await restoredAlpha.locator('.progress-toggle').click();
    await expect(restoredAlpha).toContainText('2 步 · 1 次工具调用', { timeout: 10_000 });
    await expect(restoredAlpha).toContainText('claude_code');

    await expect(page.getByRole('alert')).toHaveCount(0);
    expect(errors).toEqual([]);
    expect(fixture.mock.requests).not.toContain('invalid');
  } finally {
    try {
      if (app) {
        try {
          const reported = await page?.evaluate(async () => (await window.cortana.snapshot()).backend.pid).catch(() => null);
          if (reported) pids.add(reported);
          for (const owned of processTree(app.process().pid!)) pids.add(owned);
        } finally {
          await app.close();
        }
        await expect.poll(() => [...pids].filter(running), { message: 'test processes still alive after Electron quit' }).toEqual([]);
      }
    } finally {
      await fixture.close();
      await expect(access(fixture.root)).rejects.toMatchObject({ code: 'ENOENT' });
    }
  }
});

test('closes running Claude Code sub-activities in live UI without refresh when Claude CLI exits abnormally', async () => {
  test.skip(!existsSync(releaseBinary), releaseMissing);
  test.setTimeout(90_000);

  const root = await mkdtemp(join(tmpdir(), 'cortana-obs-crash-'));
  const home = join(root, 'home');
  const data = join(root, 'data');
  const workspace = join(root, 'workspace');
  const fakeClaude = join(root, 'fake-claude-crash.sh');
  const crashGate = join(root, 'crash-now');
  const config = join(root, 'config.toml');
  const crashPrompt = '运行 Claude Code 诊断并处理子进程异常退出';
  const crashFinalReply = '已捕获 Claude Code 异常退出并完成状态收敛。';

  const enteredStep2 = deferred();
  const releaseStep2 = deferred();
  const requests: string[] = [];

  const server = createServer((request, response) => {
    void (async () => {
      if (request.method !== 'POST' || request.url !== '/v1/chat/completions') {
        response.writeHead(404).end();
        return;
      }
      request.setEncoding('utf8');
      let body = '';
      for await (const part of request) body += part;
      const { messages, stream } = JSON.parse(body);
      if (stream !== true || !Array.isArray(messages)) throw new Error('Expected streaming chat completions');
      response.writeHead(200, { 'content-type': 'text/event-stream; charset=utf-8' });

      const system = messages[0]?.role === 'system' ? String(messages[0].content) : '';
      if (system.startsWith("Decide whether the owner's new message") ||
          system.startsWith('The owner sent a new message while Cortana is working') ||
          system.startsWith("Route the owner's new message")) {
        return reply(response, 'new');
      }
      if (system.startsWith('Give this topic a title')) {
        return reply(response, '异常退出收敛');
      }
      if (system.startsWith('You are consolidating your own long-term memory')) {
        return reply(response, 'Dream skipped.');
      }

      const allUsers = messages
        .filter((msg: { role: string }) => msg.role === 'user')
        .map((msg: { content: unknown }) => textOf(msg.content))
        .join('\n');
      const hasToolResult = messages.some((msg: { role: string }) => msg.role === 'tool');

      if (allUsers.includes(crashPrompt)) {
        requests.push(hasToolResult ? 'crash-step2' : 'crash-step1');
        if (!hasToolResult) {
          chunk(response, {
            tool_calls: [{
              index: 0,
              id: 'call-crash-claude',
              type: 'function',
              function: {
                name: 'claude_code',
                arguments: JSON.stringify({
                  cwd: workspace,
                  title: '子进程异常退出测试',
                  prompt: '运行编辑和命令测试',
                }),
              },
            }],
          });
          return finish(response, 'tool_calls', { prompt_tokens: 80, completion_tokens: 20 });
        }
        enteredStep2.resolve();
        await releaseStep2.promise;
        if (!response.destroyed) {
          reply(response, crashFinalReply, { prompt_tokens: 95, completion_tokens: 18 });
        }
        return;
      }
      reply(response, '已收到。', { prompt_tokens: 10, completion_tokens: 4 });
    })().catch(() => {
      requests.push('invalid');
      if (!response.headersSent) response.writeHead(400);
      response.end();
    });
  });

  let app: ElectronApplication | undefined;
  let page: Page | undefined;
  const pids = new Set<number>();
  const errors: string[] = [];

  try {
    await mkdir(home);
    await mkdir(join(data, 'memory'), { recursive: true });
    await mkdir(workspace, { recursive: true });
    server.listen(0, '127.0.0.1');
    await once(server, 'listening');
    const address = server.address();
    if (!address || typeof address === 'string') throw new Error('Mock model has no loopback port');
    const baseUrl = `http://127.0.0.1:${address.port}/v1`;

    const preCrashLines = [
      { type: 'system', subtype: 'init', session_id: 'sess-crash-21' },
      {
        type: 'assistant',
        parent_tool_use_id: null,
        message: {
          id: 'msg-crash-1',
          content: [{
            type: 'tool_use',
            id: 'tu-crash-edit',
            name: 'Edit',
            input: { file_path: 'src/worker.py' },
          }],
        },
      },
      {
        type: 'user',
        parent_tool_use_id: null,
        message: {
          content: [{ type: 'tool_result', tool_use_id: 'tu-crash-edit', is_error: false, content: 'ok' }],
        },
      },
      {
        type: 'assistant',
        parent_tool_use_id: null,
        message: {
          id: 'msg-crash-2',
          content: [{
            type: 'tool_use',
            id: 'tu-crash-bash',
            name: 'Bash',
            input: { command: 'pytest -q' },
          }],
        },
      },
    ].map((entry) => JSON.stringify(entry)).join('\n');

    const crashScript = `#!/bin/sh
set -eu
IFS= read -r _init
IFS= read -r _prompt
cat <<'CORTANA_CRASH_EOF'
${preCrashLines}
CORTANA_CRASH_EOF
i=0
while [ ! -f ${JSON.stringify(crashGate)} ] && [ "$i" -lt 400 ]; do
  sleep 0.05
  i=$((i + 1))
done
exit 1
`;
    await writeFile(fakeClaude, crashScript, 'utf8');
    await chmod(fakeClaude, 0o755);

    const created = Date.now();
    const toml = `data_dir = ${JSON.stringify(data)}
timezone = "+08:00"

[model]
name = "${modelName}"
base_url = "${baseUrl}"
api_key = "placeholder"

[claude_code]
command = ${JSON.stringify(fakeClaude)}

[sleep]
idle_minutes = 0
`;
    await Promise.all([
      writeFile(join(data, 'memory/MEMORY.md'), '# 异常退出观测记忆\n'),
      writeFile(join(data, 'memory/.access.lock'), ''),
      writeFile(join(data, 'tasks.json'), JSON.stringify({
        next_id: 22,
        tasks: [{
          id: 21,
          origin: 'desktop',
          thread: 'desktop~t21',
          prompt: crashPrompt,
          created,
          start: 'now',
          next: created,
          every_minutes: null,
        }],
      })),
      writeFile(config, toml, { mode: 0o600 }),
    ]);

    app = await _electron.launch({
      args: [desktop],
      cwd: desktop,
      chromiumSandbox: true,
      timeout: 20_000,
      env: {
        HOME: home,
        TMPDIR: root,
        PATH: '/usr/bin:/bin',
        CORTANA_CONFIG: config,
        CORTANA_DESKTOP_E2E: '1',
        CORTANA_DESKTOP_USER_DATA: join(root, 'electron'),
        CORTANA_BIN: releaseBinary,
      },
    });
    app.context().on('console', (message) => { if (message.type() === 'error') errors.push(message.text()); });
    app.context().on('weberror', (error) => errors.push(error.error().message));
    page = await app.firstWindow();
    await expect(composer(page)).toBeEnabled({ timeout: 15_000 });

    const task21Card = rail(page).locator('.activity-task[data-task-id="21"]');
    await expect(task21Card).toBeVisible({ timeout: 15_000 });
    await task21Card.locator('.progress-toggle').click();

    // Confirm parent claude_code and child Bash sub-activity are live BEFORE crash.
    await expect(task21Card.locator('.step-tool[data-status="running"]')).toContainText('claude_code', { timeout: 15_000 });
    await expect(task21Card.locator('.tool-activity-item[data-status="done"]')).toHaveCount(1, { timeout: 15_000 });
    await expect(task21Card.locator('.tool-activity-item[data-status="running"]')).toHaveCount(1, { timeout: 15_000 });
    await expect(task21Card.locator('.tool-activity-item[data-status="running"]')).toContainText('pytest');

    // Trigger abnormal exit of fake Claude CLI while child Bash is still running.
    await writeFile(crashGate, 'crash', 'utf8');
    await enteredStep2.promise;

    // WITHOUT refreshing or reloading, live UI must transition BOTH parent claude_code AND child Bash to error!
    await expect(task21Card).toContainText('第 2 步', { timeout: 15_000 });
    await expect(task21Card.locator('.step-tool[data-status="error"]')).toContainText('claude_code', { timeout: 15_000 });
    await expect(task21Card.locator('.tool-activity-item[data-status="done"]')).toHaveCount(1);
    await expect(task21Card.locator('.tool-activity-item[data-status="error"]')).toHaveCount(1, { timeout: 15_000 });
    await expect(task21Card.locator('.tool-activity-item[data-status="error"]')).toContainText('pytest');
    await expect(task21Card.locator('.tool-activity-item[data-status="error"]')).toContainText('出错');
    await expect(task21Card.locator('.tool-activity-item[data-status="running"]')).toHaveCount(0);
    await expect(task21Card.locator('.tool-activity-item[data-status="waiting_approval"]')).toHaveCount(0);

    // Let task complete cleanly.
    releaseStep2.resolve();
    await expect(page.locator('.chat-scroll')).toContainText(crashFinalReply, { timeout: 15_000 });
    await expect(rail(page)).toHaveCount(0, { timeout: 15_000 });
    expect(errors).toEqual([]);
    expect(requests).toEqual(['crash-step1', 'crash-step2']);
  } finally {
    releaseStep2.resolve();
    try {
      if (app) {
        try {
          const reported = await page?.evaluate(async () => (await window.cortana.snapshot()).backend.pid).catch(() => null);
          if (reported) pids.add(reported);
          for (const owned of processTree(app.process().pid!)) pids.add(owned);
        } finally {
          await app.close();
        }
        await expect.poll(() => [...pids].filter(running), { message: 'test processes still alive after Electron quit' }).toEqual([]);
      }
    } finally {
      const closed = once(server, 'close');
      server.close();
      server.closeAllConnections();
      await closed;
      await rm(root, { recursive: true, force: true });
    }
  }
});
