import { spawnSync } from 'node:child_process';
import { accessSync, constants, realpathSync, statSync } from 'node:fs';
import { join, relative, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  BACKEND_IDENTIFIER, importSigningIdentity, inspectKeychainIdentities, requestedSigningIdentity, runSigningCommand,
  selectSigningPlan, verifySignedBundle, withTemporarySigningKeychain,
} from './signing.mjs';

const desktop = fileURLToPath(new URL('../', import.meta.url));
const binary = resolve(process.env.CORTANA_BIN || join(desktop, '../target/desktop/release/cortana'));
const outDir = resolve(process.env.CORTANA_PACKAGE_OUT || join(desktop, 'release'));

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
  await build({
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
  });

  const platformDir = process.arch === 'x64' ? 'mac' : 'mac-' + process.arch;
  const appPath = join(outDir, platformDir, 'Cortana.app');
  verifySignedBundle(appPath, { allowAdhoc: plan.mode === 'adhoc', expectedCertHash: plan.expectedCertHash });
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
    await main();
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
