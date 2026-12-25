import { spawnSync } from 'node:child_process';
import { existsSync, readdirSync, readFileSync, realpathSync, statSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const desktop = fileURLToPath(new URL('../', import.meta.url));
const repo = fileURLToPath(new URL('../../', import.meta.url));

function run(command, args, options) {
  const result = spawnSync(command, args, { stdio: 'inherit', ...options });
  if (result.error) {
    console.error(result.error.message);
    process.exit(1);
  }
  if (result.status !== 0) process.exit(result.status ?? 1);
}

function runNpm(args, cwd) {
  if (process.platform === 'win32') {
    if (process.env.npm_execpath) run(process.execPath, [process.env.npm_execpath, ...args], { cwd });
    else run('npm.cmd', args, { cwd, shell: true });
  } else {
    run('npm', args, { cwd });
  }
}

function newestMtimeMs(dir) {
  let newest = 0;
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = join(dir, entry.name);
    const mtime = entry.isDirectory() ? newestMtimeMs(full) : statSync(full).mtimeMs;
    if (mtime > newest) newest = mtime;
  }
  return newest;
}

export function browserMcpNeedsBuild(mcpDir) {
  const cliPath = join(mcpDir, 'dist/cli.js');
  if (!existsSync(cliPath)) return true;
  const cliSrc = readFileSync(cliPath, 'utf8');
  if (!cliSrc.includes('isolated-profile')) return true;
  const toolsPath = join(mcpDir, 'dist/tools.js');
  const hasContext = cliSrc.includes('isolatedContext')
    || (existsSync(toolsPath) && readFileSync(toolsPath, 'utf8').includes('isolatedContext'));
  if (!hasContext) return true;
  const srcDir = join(mcpDir, 'src');
  if (existsSync(srcDir) && newestMtimeMs(srcDir) > statSync(cliPath).mtimeMs) return true;
  return false;
}

function ensureBrowserMcpBuilt() {
  const mcpDir = join(repo, 'tools/browser-mcp');
  if (!existsSync(join(mcpDir, 'package.json'))) return;
  if (!browserMcpNeedsBuild(mcpDir)) return;
  const flags = ['--no-audit', '--no-fund', '--prefer-offline'];
  if (!existsSync(join(mcpDir, 'node_modules'))) runNpm(['ci', ...flags], mcpDir);
  runNpm(['run', 'build'], mcpDir);
}

export async function launch() {
  ensureBrowserMcpBuilt();
  run('cargo', ['build', '--release', '-p', 'cortana'], {
    cwd: repo, env: { ...process.env, CARGO_TARGET_DIR: join(repo, 'target/desktop') },
  });
  runNpm(['run', 'build'], desktop);
  const { default: electron } = await import('electron');
  run(electron, [desktop], { cwd: desktop });
}

if (process.argv[1] && realpathSync(process.argv[1]) === realpathSync(fileURLToPath(import.meta.url))) {
  await launch();
}
