import { spawnSync } from 'node:child_process';
import { accessSync, constants, statSync } from 'node:fs';
import { join, relative, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const desktop = fileURLToPath(new URL('../', import.meta.url));
const binary = resolve(process.env.CORTANA_BIN || join(desktop, '../target/desktop/release/cortana'));
const output = process.env.CORTANA_PACKAGE_OUT;

try {
  if (!statSync(binary).isFile()) throw new Error();
  accessSync(binary, constants.X_OK);
} catch {
  console.error(`找不到可执行的后端：${binary}。请先构建后端，或通过 CORTANA_BIN 指定。`);
  process.exit(1);
}

const build = spawnSync('npm', ['run', 'build'], { cwd: desktop, stdio: 'inherit' });
if (build.status !== 0) process.exit(build.status ?? 1);
await import('electron');
const args = ['--mac', '--dir'];
if (output) args.push(`--config.directories.output=${resolve(output)}`);
const result = spawnSync(join(desktop, 'node_modules/.bin/electron-builder'), args, {
  cwd: desktop, stdio: 'inherit', env: { ...process.env, CORTANA_PACKAGE_BIN: relative(desktop, binary) },
});
process.exitCode = result.status ?? 1;
