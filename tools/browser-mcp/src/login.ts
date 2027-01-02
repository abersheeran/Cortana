// Manual Windows entry point. This file is never imported by the MCP server.
import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { mkdir, readFile, unlink, writeFile } from 'node:fs/promises';
import { isAbsolute, join } from 'node:path';
import { dedicatedArgs, dedicatedData, profileMarker } from './dedicated.js';

const usage =
  'Use node dist/login.js --init <new directory> or --login <directory> <chrome.exe> on Windows. Use absolute paths.';

export async function manualLogin(args: string[], launch = spawn) {
  const [action, dir, chrome] = args;
  if (process.platform !== 'win32' || !dir || !isAbsolute(dir)) throw new Error(usage);
  if (action === '--init' && args.length === 2) {
    // Never add a marker to an existing directory, even an empty one.
    await mkdir(dir);
    await mkdir(join(dir, 'User Data'));
    await writeFile(join(dir, 'dedicated.flag'), profileMarker, { flag: 'wx' });
    return;
  }
  if (action !== '--login' || args.length !== 3 || !chrome || !isAbsolute(chrome)) throw new Error(usage);
  const data = await dedicatedData(dir);
  const lock = join(dir, 'session.json');
  const id = randomUUID();
  const lease = JSON.stringify({ id, pid: process.pid, mode: 'login' });
  await writeFile(lock, lease, { flag: 'wx' });
  try {
    const child = launch(chrome, dedicatedArgs(data, id), { stdio: 'ignore' });
    const [code] = await once(child, 'exit');
    if (code !== 0) throw new Error('The dedicated sign-in browser exited unexpectedly.');
  } finally {
    if ((await readFile(lock, 'utf8')) === lease) await unlink(lock);
  }
}

if (import.meta.main) {
  await manualLogin(process.argv.slice(2)).catch(error => {
    console.error(
      error.code === 'EEXIST' ? 'Directory already exists or the dedicated profile is busy.' : error.message
    );
    process.exitCode = 1;
  });
}
