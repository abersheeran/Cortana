import { X509Certificate } from 'node:crypto';
import { copyFileSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
  APP_BUNDLE_ID, BACKEND_IDENTIFIER, DEFAULT_LOCAL_IDENTITY,
  createSelfSignedCertFiles, extractCertificateBySha1, getDefaultUserKeychain, importSigningIdentity,
  inspectKeychainIdentities, readDesignatedRequirement, runSigningCommand, validateDesignatedRequirement,
} from './signing.mjs';

const security = '/usr/bin/security';
const codesign = '/usr/bin/codesign';
const localIdentities = (identities) => identities.filter(({ name }) => name === DEFAULT_LOCAL_IDENTITY);

function checkForDuplicates(identities) {
  if (identities.length <= 1) return;
  const candidates = identities.map(({ hash, status }) => '  ' + hash + (status ? ' (' + status + ')' : ''));
  throw new Error(['存在多个 Cortana Local Signing 证书。', ...candidates,
    '请在「钥匙串访问」中移除多余证书，或通过 CORTANA_SIGN_IDENTITY=<SHA-1> 固定打包身份。'].join('\n'));
}

function exportLocalCertificates(keychainPath) {
  return runSigningCommand(security, ['find-certificate', '-a', '-Z', '-c', DEFAULT_LOCAL_IDENTITY, '-p', keychainPath]);
}

function configureIdentity(keychainPath, existing) {
  if (existing && existing.status !== 'CSSMERR_TP_NOT_TRUSTED') {
    throw new Error(existing.name + '（' + existing.hash + '）的状态为 '
      + (existing.status ?? '不可用') + '。请在「钥匙串访问」中检查该证书，移除已过期或损坏的证书后重试。');
  }

  const tmpDir = mkdtempSync(join(tmpdir(), 'cortana-setup-signing-'));
  try {
    const certificates = exportLocalCertificates(keychainPath);
    let hash;
    let certPath;
    if (existing) {
      hash = existing.hash;
      const pem = extractCertificateBySha1(certificates, hash);
      if (!pem) throw new Error('无法从钥匙串导出证书 ' + hash + '。');
      const certificate = new X509Certificate(pem);
      if (certificate.validToDate.getTime() <= Date.now()) {
        throw new Error('证书 ' + hash + ' 已过期。请在「钥匙串访问」中移除它后重试。');
      }
      certPath = join(tmpDir, 'cert.pem');
      writeFileSync(certPath, pem, { mode: 0o600 });
    } else {
      // A certificate can be present without a usable private key.
      for (const [, candidate] of certificates.matchAll(/^SHA-1 hash:\s*([0-9a-f]{40})$/gim)) {
        const pem = extractCertificateBySha1(certificates, candidate);
        if (pem && new X509Certificate(pem).subject.split('\n').includes('CN=' + DEFAULT_LOCAL_IDENTITY)) {
          throw new Error('已存在 Cortana Local Signing 证书 ' + candidate
            + '，但缺少可用的私钥。请在「钥匙串访问」中恢复私钥或移除该证书后重试。');
        }
      }
      const files = createSelfSignedCertFiles({ tmpDir, commonName: DEFAULT_LOCAL_IDENTITY });
      certPath = files.certPath;
      hash = new X509Certificate(readFileSync(certPath)).fingerprint.replaceAll(':', '');
      importSigningIdentity(files.p12Path, keychainPath, files.password);
    }

    console.log('macOS 将要求使用触控 ID 或密码来信任此证书，信任范围仅限代码签名。');
    let trustError;
    try {
      // Certificate is already present in keychainPath; omit -k to avoid duplicate-item errors.
      runSigningCommand(security, ['add-trusted-cert', '-r', 'trustRoot', '-p', 'codeSign', certPath]);
    } catch (error) {
      trustError = error;
    }
    const valid = localIdentities(inspectKeychainIdentities(keychainPath).validIdentities);
    checkForDuplicates(valid);
    if (valid[0]?.hash !== hash) {
      throw new Error('证书 ' + hash + ' 的信任尚未生效。请重新运行 npm run setup-signing 继续信任已有证书。'
        + (trustError ? '\n' + trustError.message : ''));
    }
    return valid[0];
  } finally {
    rmSync(tmpDir, { recursive: true, force: true });
  }
}

function selfCheck(keychainPath, hash) {
  const tmpDir = mkdtempSync(join(tmpdir(), 'cortana-signing-check-'));
  try {
    const probe = join(tmpDir, BACKEND_IDENTIFIER);
    copyFileSync('/usr/bin/true', probe);
    console.log('正在验证签名。若出现钥匙串私钥访问窗口，请点击「始终允许」。');
    runSigningCommand(codesign, [
      '--force', '--sign', hash, '--keychain', keychainPath, '--timestamp=none', '--identifier', BACKEND_IDENTIFIER, probe,
    ]);
    runSigningCommand(codesign, ['--verify', '--strict', probe]);
    validateDesignatedRequirement(readDesignatedRequirement(probe), {
      expectedIdentifier: BACKEND_IDENTIFIER, allowAdhoc: false, expectedCertHash: hash,
    });
  } finally {
    rmSync(tmpDir, { recursive: true, force: true });
  }
}

function main() {
  if (process.platform !== 'darwin') throw new Error('setup-signing 需要在 macOS 上运行。');
  const keychainPath = getDefaultUserKeychain();
  const { validIdentities, allIdentities } = inspectKeychainIdentities(keychainPath);
  const valid = localIdentities(validIdentities);
  checkForDuplicates(valid);
  let identity = valid[0];
  if (!identity) {
    const existing = localIdentities(allIdentities);
    checkForDuplicates(existing);
    identity = configureIdentity(keychainPath, existing[0]);
  }

  console.log(identity.name + '  SHA-1 ' + identity.hash);
  selfCheck(keychainPath, identity.hash);
  console.log('签名自检通过。运行 npm run package 生成打包版。');
  console.log('首次从旧版 ad-hoc 切换时，请在「系统设置」重新授权一次，或先运行 tccutil reset All '
    + APP_BUNDLE_ID + ' 清除旧记录再授权。后续使用同一签名身份更新，可沿用按代码签名识别的授权。');
}

try {
  main();
} catch (error) {
  console.error(error.message);
  process.exitCode = 1;
}
