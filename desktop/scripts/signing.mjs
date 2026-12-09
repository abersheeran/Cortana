import { spawnSync } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { chmodSync, existsSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, isAbsolute, join } from 'node:path';

export const DEFAULT_LOCAL_IDENTITY = 'Cortana Local Signing';
export const APP_BUNDLE_ID = 'dev.abersheeran.cortana';
export const BACKEND_IDENTIFIER = 'cortana';

const developerIdPrefix = 'Developer ID Application:';
const builderRejectedPrefix = /^(?:Developer ID|3rd Party Mac Developer) (?:Application|Installer):/;

/** @typedef {{ hash: string, name: string, status: string | null }} SigningIdentity */

/** Parse both identity lists, including the trust errors in Matching identities. */
export function parseFindIdentityOutput(output) {
  /** @type {SigningIdentity[]} */
  const allIdentities = [];
  /** @type {SigningIdentity[]} */
  const validIdentities = [];
  let section;
  for (const rawLine of output.split('\n')) {
    const line = rawLine.trim();
    if (line === 'Matching identities' || line === 'Valid identities only') {
      section = line === 'Matching identities' ? allIdentities : validIdentities;
      continue;
    }
    const match = line.match(/^\d+\)\s+([0-9a-f]{40})\s+"(.*)"(?:\s+\(([^)]+)\))?$/i);
    if (section && match) {
      section.push({ hash: match[1].toUpperCase(), name: match[2], status: match[3] ?? null });
    }
  }
  return { validIdentities, allIdentities };
}

export function isDeveloperIdApplication(name) {
  return name.startsWith(developerIdPrefix);
}

export function stripAppleCertificatePrefix(value) {
  return value.replace(builderRejectedPrefix, '').trim();
}

export function requestedSigningIdentity(env) {
  return (env.CORTANA_SIGN_IDENTITY ?? env.CSC_NAME ?? '').trim();
}

/** @param {SigningIdentity[]} identities */
function matchIdentity(identities, explicit) {
  const hash = explicit.toUpperCase();
  const byHash = identities.filter((identity) => identity.hash === hash);
  if (byHash.length) return byHash;
  const byName = identities.filter((identity) => identity.name === explicit);
  if (byName.length) return byName;
  const byDeveloperId = identities.filter((identity) => identity.name === developerIdPrefix + ' ' + explicit);
  return byDeveloperId.length ? byDeveloperId : identities.filter((identity) => identity.name.includes(explicit));
}

/** @param {SigningIdentity[]} identities */
function describeIdentities(identities) {
  return identities.map(({ name, hash, status }) => '  ' + hash + '  ' + name + (status ? ' (' + status + ')' : '')).join('\n');
}

/** @param {SigningIdentity[]} identities */
function ambiguousIdentity(description, identities) {
  return new Error(description + '\n' + describeIdentities(identities)
    + '\n请通过 CORTANA_SIGN_IDENTITY=<SHA-1> 指定证书。');
}

/** @param {SigningIdentity[]} identities */
function unusableIdentities(identities) {
  const statuses = identities.map(({ status }) => {
    if (status === 'CSSMERR_TP_NOT_TRUSTED') return '证书尚未受信任，请在「钥匙串访问」中检查证书链与信任设置';
    if (status === 'CSSMERR_TP_CERT_EXPIRED') return '证书已过期，请在「钥匙串访问」中清理过期证书';
    return '证书当前不可用';
  });
  const local = identities.some(({ name }) => name === DEFAULT_LOCAL_IDENTITY);
  return new Error([...new Set(statuses)].join('。') + '。\n' + describeIdentities(identities)
    + (local ? '\n请运行 npm run setup-signing 检查本机签名证书。' : ''));
}

/**
 * Select a persistent identity unless ad-hoc signing was explicitly requested.
 * @param {{ env: NodeJS.ProcessEnv, validIdentities: SigningIdentity[], allIdentities: SigningIdentity[] }} options
 */
export function selectSigningPlan({ env, validIdentities, allIdentities }) {
  const explicit = requestedSigningIdentity(env);
  if (explicit === '-') {
    return {
      mode: 'adhoc', identityArg: '-', hardenedRuntime: false, timestamp: 'none',
      label: 'ad-hoc (-)', expectedCertHash: null,
    };
  }
  if (env.CSC_LINK?.trim()) {
    return {
      mode: 'csc-link', identityArg: explicit ? stripAppleCertificatePrefix(explicit) : null,
      hardenedRuntime: env.CORTANA_HARDENED_RUNTIME !== '0', timestamp: null,
      label: explicit || 'CSC_LINK', expectedCertHash: null,
    };
  }

  let matches;
  if (explicit) {
    matches = matchIdentity(validIdentities, explicit);
    if (!matches.length) {
      const unusable = matchIdentity(allIdentities, explicit);
      if (unusable.length) throw unusableIdentities(unusable);
      throw new Error('找不到有效的代码签名证书「' + explicit + '」。可用证书：\n'
        + (describeIdentities(validIdentities) || '  无'));
    }
    if (matches.length > 1) throw ambiguousIdentity('指定的名称匹配了多个签名证书。', matches);
  } else {
    const local = validIdentities.filter(({ name }) => name === DEFAULT_LOCAL_IDENTITY);
    if (local.length > 1) {
      throw ambiguousIdentity('存在多个有效的 Cortana Local Signing 证书。请在「钥匙串访问」中清理重复证书。', local);
    }
    matches = local.length ? local : validIdentities.filter(({ name }) => isDeveloperIdApplication(name));
    if (matches.length > 1) throw ambiguousIdentity('存在多个 Developer ID Application 签名证书。', matches);
    if (!matches.length) {
      const unusable = allIdentities.filter(({ name }) => name === DEFAULT_LOCAL_IDENTITY);
      if (unusable.length) throw unusableIdentities(unusable);
      throw new Error([
        '找不到持久的 macOS 代码签名证书。ad-hoc 签名会导致每次更新后重新授予 macOS 系统权限。',
        '1. 运行 npm run setup-signing（推荐，在登录钥匙串创建并信任 10 年期本机签名证书）。',
        '2. 运行 CORTANA_SIGN_IDENTITY="<证书名或 SHA-1>" npm run package，使用已有证书。',
        '3. 运行 CORTANA_SIGN_IDENTITY=- npm run package，仅用于临时测试或 CI。',
      ].join('\n'));
    }
  }

  const [identity] = matches;
  const developerId = isDeveloperIdApplication(identity.name);
  return {
    mode: 'keychain', identityArg: identity.hash,
    hardenedRuntime: developerId ? env.CORTANA_HARDENED_RUNTIME !== '0' : env.CORTANA_HARDENED_RUNTIME === '1',
    timestamp: developerId ? null : 'none', label: identity.name,
    expectedCertHash: identity.name === DEFAULT_LOCAL_IDENTITY ? identity.hash : null,
  };
}

export function parseDesignatedRequirement(output) {
  return output.match(/^[ \t]*(?:#[ \t]*)?designated[ \t]*=>[ \t]*([^\r\n]+)/m)?.[1].trim() || null;
}

/**
 * @param {string | null} dr
 * @param {{ expectedIdentifier: string, allowAdhoc: boolean, expectedCertHash?: string | null }} options
 */
export function validateDesignatedRequirement(dr, { expectedIdentifier, allowAdhoc, expectedCertHash }) {
  if (!dr?.trim()) throw new Error(expectedIdentifier + ' 缺少 Designated Requirement。');
  if (allowAdhoc) return;
  if (/\bcdhash\b/i.test(dr)) {
    throw new Error(expectedIdentifier + ' 的 Designated Requirement 绑定了 cdhash，更新后会需要重新授权。');
  }
  const identifiers = dr.matchAll(/(?:^|[\s(])identifier\s+(?:"([^"]+)"|([\w.-]+))(?=$|[\s)])/g);
  if (![...identifiers].some((match) => (match[1] ?? match[2]) === expectedIdentifier)) {
    throw new Error('Designated Requirement 缺少签名标识符 ' + expectedIdentifier + '。');
  }
  if (!/\b(?:certificate\s+leaf\s*=\s*H"[0-9a-f]{40}"|certificate\s+root\b|anchor\s+apple\b|subject\.OU\b)/i.test(dr)) {
    throw new Error(expectedIdentifier + ' 的 Designated Requirement 缺少证书锚点。');
  }
  if (expectedCertHash && !dr.toLowerCase().includes('h"' + expectedCertHash.toLowerCase() + '"')) {
    throw new Error(expectedIdentifier + ' 的 Designated Requirement 与所选证书的 SHA-1 指纹不匹配。');
  }
}

export function extractCertificateBySha1(findCertOutput, targetHash) {
  const entries = findCertOutput.split(/^[ \t]*SHA-1 hash:[ \t]*([0-9a-f]{40})[ \t]*\r?$/gim);
  for (let i = 1; i < entries.length; i += 2) {
    if (entries[i].toUpperCase() !== targetHash.toUpperCase()) continue;
    const pem = entries[i + 1].match(/^\s*(-----BEGIN CERTIFICATE-----\r?\n[^-]+-----END CERTIFICATE-----)/);
    if (pem) return pem[1] + '\n';
  }
  return null;
}

/**
 * Run the signing tools without exposing command arguments that may contain passwords.
 * @param {string} command
 * @param {string[]} args
 * @param {{ env?: NodeJS.ProcessEnv, timeout?: number }} [options]
 */
export function runSigningCommand(command, args, options) {
  const result = spawnSync(command, args, { encoding: 'utf8', maxBuffer: 8 * 1024 * 1024, ...options });
  if (result.status !== 0) {
    const reason = result.error?.code ?? result.signal ?? result.status;
    const detail = result.stderr?.trim();
    throw new Error(basename(command) + ' ' + args[0] + ' 执行失败（' + reason + '）'
      + (detail ? '\n' + detail : ''));
  }
  return result.stdout + '\n' + result.stderr;
}

/** Create a code signing certificate and private key in a caller-owned 0700 directory. */
export function createSelfSignedCertFiles({ tmpDir, commonName, days = 3650, opensslPath = '/usr/bin/openssl' }) {
  const configPath = join(tmpDir, 'openssl.cnf');
  const keyPath = join(tmpDir, 'key.pem');
  const certPath = join(tmpDir, 'cert.pem');
  const p12Path = join(tmpDir, 'identity.p12');
  const password = randomBytes(32).toString('hex');
  writeFileSync(configPath, '[req]\ndistinguished_name = dn\n[dn]\n[code_signing]\n'
    + 'basicConstraints = critical,CA:false\n'
    + 'keyUsage = critical,digitalSignature\n'
    + 'extendedKeyUsage = critical,codeSigning\n'
    + 'subjectKeyIdentifier = hash\n', { mode: 0o600 });
  const subject = '/CN=' + commonName.replace(/[\\/+=]/g, '\\$&');
  runSigningCommand(opensslPath, [
    'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-sha256', '-days', String(days),
    '-config', configPath, '-extensions', 'code_signing', '-subj', subject, '-keyout', keyPath, '-out', certPath,
  ]);
  chmodSync(keyPath, 0o600);
  runSigningCommand(opensslPath, [
    'pkcs12', '-export', '-inkey', keyPath, '-in', certPath, '-out', p12Path,
    '-passout', 'env:CORTANA_SIGNING_P12_PASSWORD',
  ], { env: { ...process.env, CORTANA_SIGNING_P12_PASSWORD: password } });
  chmodSync(p12Path, 0o600);
  return { certPath, keyPath, p12Path, password };
}

/** @param {string} [keychainPath] */
export function inspectKeychainIdentities(keychainPath) {
  const args = ['find-identity', '-p', 'codesigning'];
  if (keychainPath) args.push(keychainPath);
  return parseFindIdentityOutput(runSigningCommand('/usr/bin/security', args));
}

export function importSigningIdentity(p12Path, keychainPath, password) {
  runSigningCommand('/usr/bin/security', [
    'import', p12Path, '-k', keychainPath, '-f', 'pkcs12', '-P', password, '-T', '/usr/bin/codesign',
  ]);
}

/**
 * Use an explicit keychain outside Library/Keychains so it is absent from the user's search list.
 * @template T
 * @param {(paths: { tmpDir: string, keychainPath: string, password: string }) => T | Promise<T>} use
 */
export async function withTemporarySigningKeychain(use) {
  const tmpDir = mkdtempSync(join(tmpdir(), 'cortana-signing-'));
  const keychainPath = join(tmpDir, 'signing.keychain');
  const password = randomBytes(32).toString('hex');
  let created = false;
  try {
    runSigningCommand('/usr/bin/security', ['create-keychain', '-p', password, keychainPath]);
    created = true;
    runSigningCommand('/usr/bin/security', ['unlock-keychain', '-p', password, keychainPath]);
    return await use({ tmpDir, keychainPath, password });
  } finally {
    try {
      if (created || existsSync(keychainPath) || existsSync(keychainPath + '-db')) {
        spawnSync('/usr/bin/security', ['delete-keychain', keychainPath], { encoding: 'utf8' });
      }
    } finally {
      rmSync(tmpDir, { recursive: true, force: true });
    }
  }
}

export function getDefaultUserKeychain() {
  const output = runSigningCommand('/usr/bin/security', ['default-keychain', '-d', 'user']);
  const path = output.match(/^[ \t]*"([^"\r\n]+)"[ \t]*$/m)?.[1];
  if (!path || !isAbsolute(path) || path.startsWith('/Library/Keychains/')) {
    throw new Error('无法识别默认的用户钥匙串。请在「钥匙串访问」中检查登录钥匙串。');
  }
  return path;
}

export function readDesignatedRequirement(path) {
  return parseDesignatedRequirement(runSigningCommand('/usr/bin/codesign', ['-d', '-r', '-', path]));
}

/** @param {{ allowAdhoc: boolean, expectedCertHash?: string | null }} options */
export function verifySignedBundle(appPath, { allowAdhoc, expectedCertHash }) {
  const backend = join(appPath, 'Contents/Resources/bin', BACKEND_IDENTIFIER);
  runSigningCommand('/usr/bin/codesign', ['--verify', '--deep', '--strict', appPath]);
  runSigningCommand('/usr/bin/codesign', ['--verify', '--strict', backend]);
  validateDesignatedRequirement(readDesignatedRequirement(appPath), {
    expectedIdentifier: APP_BUNDLE_ID, allowAdhoc, expectedCertHash,
  });
  validateDesignatedRequirement(readDesignatedRequirement(backend), {
    expectedIdentifier: BACKEND_IDENTIFIER, allowAdhoc, expectedCertHash,
  });
}
