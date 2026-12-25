import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, utimesSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { expect, it, onTestFinished, vi } from 'vitest';
import desktop from '../package.json';
import { browserMcpNeedsBuild } from '../scripts/launch.mjs';
import { stageBrowserMcp } from '../scripts/package.mjs';

const CAPABLE_CLI = 'export const flags = ["--isolated-profile"];\n';
const CAPABLE_TOOLS = 'export const schema = { isolatedContext: true };\n';

function write(root: string, path: string, contents = '{}') {
  mkdirSync(dirname(join(root, path)), { recursive: true });
  writeFileSync(join(root, path), contents);
}

function fixture() {
  const source = mkdtempSync(join(tmpdir(), 'browser-mcp-source-'));
  onTestFinished(() => rmSync(source, { recursive: true, force: true }));
  for (const file of ['package.json', 'package-lock.json', 'src/cli.ts', 'test/cli.test.mjs']) {
    write(source, file);
  }
  write(source, 'dist/cli.js', CAPABLE_CLI);
  write(source, 'dist/tools.js', CAPABLE_TOOLS);
  return source;
}

it('stages only the rebuilt browser MCP and production dependencies for macOS', () => {
  expect(desktop.build.mac.extraResources).toContainEqual({
    from: '${env.CORTANA_PACKAGE_BROWSER_MCP}', to: 'mcp/browser-mcp',
  });
  expect(desktop.build.mac.extraResources).toContainEqual({
    from: '${env.CORTANA_PACKAGE_BROWSER_MCP}/node_modules', to: 'mcp/browser-mcp/node_modules',
  });
  const source = fixture();
  const run = vi.fn((cwd: string, args: string[]) => {
    if (args[0] === 'run') {
      write(cwd, 'dist/cli.js', 'rebuilt --isolated-profile');
      write(cwd, 'dist/tools.js', CAPABLE_TOOLS);
      return;
    }
    if (cwd === source) return write(cwd, 'node_modules/typescript/package.json');
    expect(existsSync(join(cwd, 'package-lock.json'))).toBe(true);
    write(cwd, 'node_modules/playwright-core/package.json');
    write(cwd, 'node_modules/.package-lock.json');
    write(cwd, 'node_modules/.bin/playwright-core');
  });
  const staged = stageBrowserMcp(source, run);
  onTestFinished(() => rmSync(staged, { recursive: true, force: true }));
  const flags = ['--no-audit', '--no-fund', '--prefer-offline'];
  expect(run.mock.calls).toEqual([
    [source, ['ci', ...flags]], [source, ['run', 'build']],
    [staged, ['ci', '--omit=dev', '--ignore-scripts', ...flags]],
  ]);
  expect(readdirSync(staged).sort()).toEqual(['dist', 'node_modules', 'package.json']);
  expect(readFileSync(join(staged, 'dist/cli.js'), 'utf8')).toBe('rebuilt --isolated-profile');
  expect(readdirSync(join(staged, 'node_modules'))).toEqual(['playwright-core']);
});

it('rebuilds with existing dependencies and removes incomplete staging directories', () => {
  const source = fixture();
  mkdirSync(join(source, 'node_modules'));
  let staged = '';
  const run = vi.fn((cwd: string) => { if (cwd !== source) staged = cwd; });
  expect(() => stageBrowserMcp(source, run)).toThrow('playwright-core');
  expect(run).toHaveBeenCalledTimes(2);
  expect(run).toHaveBeenCalledWith(source, ['run', 'build']);
  expect(staged).toBeTruthy();
  expect(existsSync(staged)).toBe(false);
});

it('rejects stale browser-mcp builds lacking isolated-profile or isolatedContext', () => {
  const source = fixture();
  mkdirSync(join(source, 'node_modules'));
  write(source, 'dist/cli.js', 'stale --extension only');
  const run = vi.fn((cwd: string, args: string[]) => {
    if (args[0] === 'ci') write(cwd, 'node_modules/playwright-core/package.json');
  });
  expect(() => stageBrowserMcp(source, run)).toThrow('isolated-profile');
});

it('detects when launch needs to rebuild stale or outdated browser-mcp dist', () => {
  const source = fixture();
  const older = new Date(Date.now() - 5000);
  const newer = new Date(Date.now() + 5000);
  utimesSync(join(source, 'src/cli.ts'), older, older);
  utimesSync(join(source, 'dist/cli.js'), newer, newer);
  expect(browserMcpNeedsBuild(source)).toBe(false);

  // Newer source file invalidates dist.
  const evenNewer = new Date(Date.now() + 10000);
  utimesSync(join(source, 'src/cli.ts'), evenNewer, evenNewer);
  expect(browserMcpNeedsBuild(source)).toBe(true);

  // Stale dist lacking isolatedContext also triggers rebuild.
  utimesSync(join(source, 'src/cli.ts'), older, older);
  write(source, 'dist/tools.js', 'export const schema = {};\n');
  expect(browserMcpNeedsBuild(source)).toBe(true);
});
