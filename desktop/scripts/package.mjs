import { spawnSync } from 'node:child_process';
import { accessSync, constants, cpSync, existsSync, lstatSync, mkdtempSync, readFileSync, realpathSync, rmSync, statSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, relative, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { updateLocalApp } from './update.mjs';
import {
  BACKEND_IDENTIFIER, importSigningIdentity, inspectKeychainIdentities, requestedSigningIdentity, runSigningCommand,
  selectSigningPlan, verifySignedBundle, withTemporarySigningKeychain,
} from './signing.mjs';

const desktop = fileURLToPath(new URL('../', import.meta.url));
const binary = resolve(process.env.CORTANA_BIN || join(desktop, '../target/desktop/release/cortana'));
const outDir = resolve(process.env.CORTANA_PACKAGE_OUT || join(desktop, 'release'));

function requireBrowserMcpFile(path) {
  if (!lstatSync(path, { throwIfNoEntry: false })?.isFile()) {
    throw new Error('browser-mcp 缺少所需文件或路径不是普通文件 ' + path);
  }
}

export function verifyBrowserMcp(dir) {
  const cliPath = join(dir, 'dist/cli.js');
  requireBrowserMcpFile(cliPath);
  requireBrowserMcpFile(join(dir, 'node_modules/playwright-core/package.json'));
  const cliSrc = readFileSync(cliPath, 'utf8');
  if (!cliSrc.includes('isolated-profile')) {
    throw new Error('browser-mcp 构建产物缺少 --isolated-profile 能力：' + cliPath);
  }
  const toolsPath = join(dir, 'dist/tools.js');
  const hasContext = cliSrc.includes('isolatedContext')
    || (existsSync(toolsPath) && readFileSync(toolsPath, 'utf8').includes('isolatedContext'));
  if (!hasContext) {
    throw new Error('browser-mcp 构建产物缺少 isolatedContext 能力：' + join(dir, 'dist'));
  }
}

function runNpm(cwd, args) {
  const { status, signal, error } = spawnSync('npm', args, { cwd, stdio: 'inherit' });
  if (status !== 0) {
    throw new Error(`browser-mcp 在 ${cwd} 执行 npm ${args.join(' ')} 失败（${error?.message ?? signal ?? status}）`);
  }
}

/** Build the browser server and return a production-only directory for the caller to remove. */
export function stageBrowserMcp(sourceDir = resolve(desktop, '../tools/browser-mcp'), run = runNpm) {
  const manifests = ['package.json', 'package-lock.json'];
  for (const name of manifests) requireBrowserMcpFile(join(sourceDir, name));
  const flags = ['--no-audit', '--no-fund', '--prefer-offline'];
  if (!existsSync(join(sourceDir, 'node_modules'))) run(sourceDir, ['ci', ...flags]);
  run(sourceDir, ['run', 'build']);
  requireBrowserMcpFile(join(sourceDir, 'dist/cli.js'));

  const staged = mkdtempSync(join(tmpdir(), 'cortana-browser-mcp-'));
  try {
    for (const name of [...manifests, 'dist']) {
      cpSync(join(sourceDir, name), join(staged, name), { recursive: true });
    }
    run(staged, ['ci', '--omit=dev', '--ignore-scripts', ...flags]);
    // Keep npm metadata and executable symlinks out of the signed bundle.
    for (const name of ['package-lock.json', 'node_modules/.package-lock.json', 'node_modules/.bin']) {
      rmSync(join(staged, name), { recursive: true, force: true });
    }
    verifyBrowserMcp(staged);
    return staged;
  } catch (error) {
    rmSync(staged, { recursive: true, force: true });
    throw error;
  }
}

export async function packageApp(plan, keychainPath) {
  const identityLabel = plan.mode === 'adhoc' ? plan.label : plan.label + '（SHA-1 ' + plan.identityArg + '）';
  console.log('签名身份 ' + identityLabel + '，Hardened Runtime ' + (plan.hardenedRuntime ? '开启' : '关闭') + '。');
  const result = spawnSync('npm', ['run', 'build'], { cwd: desktop, stdio: 'inherit' });
  if (result.status !== 0) {
    process.exitCode = result.status ?? 1;
    if (result.error) throw result.error;
    return;
  }

  process.chdir(desktop);
  await import('electron');
  const { build } = await import('electron-builder');
  const { signAsync } = await import('@electron/osx-sign');
  process.env.CORTANA_PACKAGE_BIN = relative(desktop, binary);
  const buildOptions = {
    projectDir: desktop,
    mac: ['dir'],
    publish: 'never',
    config: {
      directories: { output: outDir },
      mac: {
        // When using an isolated temporary keychain (CSC_LINK), bypass electron-builder's default-keychain
        // lookup with "-" + hardenedRuntime: false so our custom sign hook is always invoked without warnings.
        identity: keychainPath ? '-' : plan.identityArg,
        // The 26.18.0 CLI leaves dot-notation overrides as strings.
        hardenedRuntime: keychainPath ? false : plan.hardenedRuntime,
        ...(plan.timestamp && { timestamp: plan.timestamp }),
        sign: (options) => {
          const backend = resolve(options.app, 'Contents/Resources/bin', BACKEND_IDENTIFIER);
          return signAsync({
            ...options,
            // Keep the selected hash all the way to codesign, even when names are duplicated.
            identity: plan.identityArg,
            keychain: keychainPath,
            optionsForFile: (file) => {
              const signing = options.optionsForFile(file);
              signing.hardenedRuntime = plan.hardenedRuntime;
              signing.timestamp = plan.timestamp ?? undefined;
              if (resolve(file) === backend) {
                // A bare Mach-O can otherwise get an identifier derived from its build UUID.
                signing.additionalArguments = [...(signing.additionalArguments ?? []), '--identifier', BACKEND_IDENTIFIER];
              }
              return signing;
            },
          });
        },
      },
    },
  };
  const previous = process.env.CORTANA_PACKAGE_BROWSER_MCP;
  const staged = stageBrowserMcp();
  try {
    // FileMatcher resolves from against projectDir before expanding environment macros.
    process.env.CORTANA_PACKAGE_BROWSER_MCP = relative(desktop, staged);
    await build(buildOptions);
  } finally {
    if (previous === undefined) delete process.env.CORTANA_PACKAGE_BROWSER_MCP;
    else process.env.CORTANA_PACKAGE_BROWSER_MCP = previous;
    rmSync(staged, { recursive: true, force: true });
  }

  const platformDir = process.arch === 'x64' ? 'mac' : 'mac-' + process.arch;
  const appPath = join(outDir, platformDir, 'Cortana.app');
  verifySignedBundle(appPath, { allowAdhoc: plan.mode === 'adhoc', expectedCertHash: plan.expectedCertHash });
  verifyBrowserMcp(join(appPath, 'Contents/Resources/mcp/browser-mcp'));
  if (plan.mode === 'adhoc') {
    console.log('临时 ad-hoc 签名校验通过（仅适用于临时测试，更新后 macOS 系统授权会失效）。');
  } else {
    console.log('签名验证通过。Cortana.app 和内置 bin/cortana 均已通过严格签名及持久 Designated Requirement 校验。');
  }
  console.log(appPath);
}

async function main() {
  if (process.platform !== 'darwin') throw new Error('Cortana 桌面应用需要在 macOS 上打包。');
  try {
    if (!statSync(binary).isFile()) throw new Error();
    accessSync(binary, constants.X_OK);
  } catch {
    throw new Error('找不到可执行的后端 ' + binary + '。请先构建后端，或通过 CORTANA_BIN 指定。');
  }

  const cscLink = process.env.CSC_LINK?.trim();
  const identities = requestedSigningIdentity(process.env) === '-' || cscLink
    ? { validIdentities: [], allIdentities: [] }
    : inspectKeychainIdentities();
  const plan = selectSigningPlan({ env: process.env, ...identities });
  const cscPassword = process.env.CSC_KEY_PASSWORD?.trim() ?? '';
  // electron-builder's CSC_LINK importer modifies the user's keychain search list.
  delete process.env.CSC_LINK;
  delete process.env.CSC_KEY_PASSWORD;
  if (plan.mode !== 'csc-link') {
    await packageApp(plan);
    return;
  }

  const { importCertificate } = await import('app-builder-lib/out/codeSign/codesign.js');
  await withTemporarySigningKeychain(async ({ tmpDir, keychainPath, password }) => {
    let p12Path;
    try {
      p12Path = await importCertificate(cscLink, { getTempFile: async () => join(tmpDir, 'identity.p12') }, desktop);
    } catch {
      throw new Error('无法读取 CSC_LINK 指定的 .p12 文件。请检查文件路径、下载地址或 Base64 内容。');
    }
    importSigningIdentity(p12Path, keychainPath, cscPassword);
    runSigningCommand('/usr/bin/security', [
      'set-key-partition-list', '-S', 'apple-tool:,apple:', '-s', '-k', password, keychainPath,
    ]);
    const imported = inspectKeychainIdentities(keychainPath);
    if (!imported.validIdentities.length) {
      const candidates = imported.allIdentities.map(({ name, hash, status }) => '  ' + hash + '  ' + name + '  ' + (status ?? ''));
      throw new Error(['CSC_LINK 中没有可用的代码签名身份。请检查证书、私钥和证书链。', ...candidates].join('\n'));
    }
    const explicit = plan.identityArg ?? (imported.validIdentities.length === 1 ? imported.validIdentities[0].hash : '');
    const resolvedPlan = selectSigningPlan({
      env: { ...process.env, CORTANA_SIGN_IDENTITY: explicit, CSC_NAME: '', CSC_LINK: '' },
      ...imported,
    });
    await packageApp(resolvedPlan, keychainPath);
  });
}

if (process.argv[1] && realpathSync(process.argv[1]) === realpathSync(fileURLToPath(import.meta.url))) {
  try {
    if (outDir === resolve(desktop, 'release')) await updateLocalApp(desktop);
    else await main();
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
