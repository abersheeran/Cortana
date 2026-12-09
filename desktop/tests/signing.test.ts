import { createPrivateKey, X509Certificate } from 'node:crypto';
import { copyFileSync, readFileSync, statSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { describe, expect, it } from 'vitest';
import {
  APP_BUNDLE_ID, BACKEND_IDENTIFIER, DEFAULT_LOCAL_IDENTITY, createSelfSignedCertFiles,
  extractCertificateBySha1, importSigningIdentity, inspectKeychainIdentities, isDeveloperIdApplication,
  parseDesignatedRequirement, parseFindIdentityOutput, readDesignatedRequirement, runSigningCommand,
  selectSigningPlan, stripAppleCertificatePrefix, validateDesignatedRequirement, withTemporarySigningKeychain,
} from '../scripts/signing.mjs';

type Identity = ReturnType<typeof parseFindIdentityOutput>['allIdentities'][number];
const local: Identity = { name: DEFAULT_LOCAL_IDENTITY, hash: 'AB'.repeat(20), status: null };
const developerId: Identity = { name: 'Developer ID Application: Example Team (TEAM123456)', hash: 'CD'.repeat(20), status: null };
const appleDevelopment: Identity = { name: 'Apple Development: Example Team (DEV1234567)', hash: 'EF'.repeat(20), status: null };
const secondDeveloperId: Identity = { name: 'Developer ID Application: Example Team Two (TEAM654321)', hash: '23'.repeat(20), status: null };
const untrusted = { ...local, status: 'CSSMERR_TP_NOT_TRUSTED' };
const expired = { ...local, status: 'CSSMERR_TP_CERT_EXPIRED' };

function plan(env: NodeJS.ProcessEnv = {}, validIdentities: Identity[] = [], allIdentities = validIdentities) {
  return selectSigningPlan({ env, validIdentities, allIdentities });
}

describe('security find-identity', () => {
  it('keeps matching and valid identities separate and normalizes SHA-1', () => {
    const output = `Policy: Code Signing\r
  Matching identities\r
  1) ${local.hash.toLowerCase()} "${local.name}" (CSSMERR_TP_NOT_TRUSTED)\r
  2) ${developerId.hash} "${developerId.name}"\r
  3) ${appleDevelopment.hash} "${appleDevelopment.name}" (CSSMERR_TP_CERT_EXPIRED)\r
     3 identities found\r
  Valid identities only\r
  1) ${developerId.hash} "${developerId.name}"\r
     1 valid identities found\r
`;
    expect(parseFindIdentityOutput(output)).toEqual({
      allIdentities: [untrusted, developerId, { ...appleDevelopment, status: expired.status }],
      validIdentities: [developerId],
    });
  });

  it('ignores malformed hashes and entries outside either list', () => {
    expect(parseFindIdentityOutput(`1) ${local.hash} "outside"\nMatching identities\n1) 1234 "short"\nValid identities only\n`))
      .toEqual({ allIdentities: [], validIdentities: [] });
  });
});

describe('signing identity selection', () => {
  it('uses explicit ad-hoc signing even when CSC_LINK and other mode settings are present', () => {
    expect(plan({
      CORTANA_SIGN_IDENTITY: ' - ', CSC_NAME: local.name, CSC_LINK: 'identity.p12', CORTANA_HARDENED_RUNTIME: '1',
    }, [local])).toEqual({
      mode: 'adhoc', identityArg: '-', hardenedRuntime: false, timestamp: 'none',
      label: 'ad-hoc (-)', expectedCertHash: null,
    });
  });

  it('accepts a lowercase SHA-1 and prefers CORTANA_SIGN_IDENTITY over CSC_NAME', () => {
    const hashNamedIdentity = { ...local, name: developerId.hash.toLowerCase() };
    expect(plan({ CORTANA_SIGN_IDENTITY: developerId.hash.toLowerCase(), CSC_NAME: local.name },
      [hashNamedIdentity, developerId])).toEqual({
      mode: 'keychain', identityArg: developerId.hash, hardenedRuntime: true, timestamp: null,
      label: developerId.name, expectedCertHash: null,
    });
  });

  it('chooses an exact name ahead of a matched Developer ID suffix or substring', () => {
    const shortName = { ...local, name: 'Example Team (TEAM123456)' };
    expect(plan({ CORTANA_SIGN_IDENTITY: shortName.name }, [developerId, shortName, secondDeveloperId])).toEqual({
      mode: 'keychain', identityArg: shortName.hash, hardenedRuntime: false, timestamp: 'none',
      label: shortName.name, expectedCertHash: null,
    });
  });

  it('uses the exact Developer ID name without its prefix ahead of a substring match', () => {
    const prefixedSubstring = { ...local, name: 'Prefix Example Team (TEAM123456)' };
    expect(plan({ CSC_NAME: 'Example Team (TEAM123456)' }, [prefixedSubstring, developerId]).identityArg)
      .toBe(developerId.hash);
  });

  it('passes the selected hash for a full Developer ID name and honors the runtime override', () => {
    expect(plan({ CORTANA_SIGN_IDENTITY: developerId.name, CORTANA_HARDENED_RUNTIME: '0' }, [developerId]))
      .toMatchObject({ identityArg: developerId.hash, hardenedRuntime: false, timestamp: null, expectedCertHash: null });
  });

  it('accepts a unique substring and can enable Hardened Runtime for a local certificate', () => {
    expect(plan({ CORTANA_SIGN_IDENTITY: 'Local Sign', CORTANA_HARDENED_RUNTIME: '1' }, [developerId, local]))
      .toMatchObject({ identityArg: local.hash, hardenedRuntime: true, timestamp: 'none', expectedCertHash: local.hash });
  });

  it('accepts Apple Development with an explicit name and without a certificate fingerprint constraint', () => {
    expect(plan({ CORTANA_SIGN_IDENTITY: appleDevelopment.name }, [appleDevelopment])).toMatchObject({
      identityArg: appleDevelopment.hash, hardenedRuntime: false, timestamp: 'none', expectedCertHash: null,
    });
  });

  it('reports an ambiguous explicit substring or an exact name with different hashes', () => {
    const duplicate = { ...developerId, hash: secondDeveloperId.hash };
    for (const [explicit, identities] of [
      ['Example Team', [developerId, secondDeveloperId]],
      [developerId.name, [developerId, duplicate]],
    ] as const) {
      expect(() => plan({ CORTANA_SIGN_IDENTITY: explicit }, [...identities]))
        .toThrow(new RegExp(developerId.hash + '[\\s\\S]*' + secondDeveloperId.hash + '[\\s\\S]*CORTANA_SIGN_IDENTITY=<SHA-1>'));
    }
  });

  it.each([
    [untrusted, '尚未受信任'],
    [expired, '已过期'],
  ])('reports an explicitly requested identity with status $status', (identity, hint) => {
    expect(() => plan({ CORTANA_SIGN_IDENTITY: identity.hash }, [], [identity]))
      .toThrow(new RegExp(hint + '[\\s\\S]*' + identity.hash + '[\\s\\S]*' + identity.status));
  });

  it('lists available certificates when an explicit name cannot be found', () => {
    expect(() => plan({ CORTANA_SIGN_IDENTITY: 'A Missing Certificate' }, [developerId]))
      .toThrow(new RegExp('A Missing Certificate[\\s\\S]*可用证书[\\s\\S]*' + developerId.hash));
  });

  it.each([
    [local, [developerId, secondDeveloperId, local], {}],
    [local, [developerId, local], { CORTANA_SIGN_IDENTITY: '', CSC_NAME: developerId.name }],
  ] as const)('prioritizes the exact local name despite other certificates', (selected, identities, env) => {
    expect(plan(env, [...identities])).toMatchObject({
      identityArg: selected.hash, hardenedRuntime: false, timestamp: 'none', expectedCertHash: selected.hash,
    });
  });

  it('reports duplicate local certificates before considering a Developer ID', () => {
    const duplicate = { ...local, hash: secondDeveloperId.hash };
    expect(() => plan({}, [developerId, local, duplicate]))
      .toThrow(new RegExp('多个有效的 Cortana Local Signing[\\s\\S]*' + local.hash + '[\\s\\S]*' + duplicate.hash));
  });

  it('automatically uses the unique Developer ID when the local certificate is unusable', () => {
    expect(plan({}, [developerId, appleDevelopment], [developerId, appleDevelopment, untrusted])).toMatchObject({
      identityArg: developerId.hash, hardenedRuntime: true, timestamp: null, expectedCertHash: null,
    });
  });

  it('requires an explicit choice between multiple Developer ID certificates', () => {
    expect(() => plan({}, [developerId, secondDeveloperId]))
      .toThrow(new RegExp(developerId.hash + '[\\s\\S]*' + secondDeveloperId.hash + '[\\s\\S]*CORTANA_SIGN_IDENTITY'));
  });

  it.each([
    [untrusted, '尚未受信任'],
    [expired, '已过期'],
    [{ ...local, status: 'CSSMERR_TP_INVALID_ANCHOR' }, '当前不可用'],
  ])('reports the unusable local identity status $status', (identity, hint) => {
    expect(() => plan({}, [], [identity])).toThrow(new RegExp(hint + '[\\s\\S]*npm run setup-signing'));
  });

  it('fails with three actionable options when there is no eligible default', () => {
    expect(() => plan({ CSC_LINK: '   ' }, [appleDevelopment])).toThrow(
      /ad-hoc 签名会导致每次更新[\s\S]*npm run setup-signing[\s\S]*CORTANA_SIGN_IDENTITY="<证书名或 SHA-1>"[\s\S]*CORTANA_SIGN_IDENTITY=-/,
    );
  });

  it('leaves certificate discovery to the imported CSC_LINK identity', () => {
    expect(plan({ CSC_LINK: 'identity.p12' }, [local])).toEqual({
      mode: 'csc-link', identityArg: null, hardenedRuntime: true, timestamp: null,
      label: 'CSC_LINK', expectedCertHash: null,
    });
    expect(plan({ CSC_LINK: 'identity.p12', CSC_NAME: developerId.name, CORTANA_HARDENED_RUNTIME: '0' }))
      .toMatchObject({ identityArg: 'Example Team (TEAM123456)', label: developerId.name, hardenedRuntime: false });
    expect(plan({ CSC_LINK: 'identity.p12', CORTANA_SIGN_IDENTITY: local.hash }).identityArg).toBe(local.hash);
  });

  it.each(['Developer ID Application', 'Developer ID Installer', '3rd Party Mac Developer Application', '3rd Party Mac Developer Installer'])
    ('strips the electron-builder prefix %s', (prefix) => {
      expect(stripAppleCertificatePrefix(prefix + ':  Example Team ')).toBe('Example Team');
    });

  it('distinguishes Developer ID Application from Apple Development and preserves the latter prefix', () => {
    expect(isDeveloperIdApplication(developerId.name)).toBe(true);
    expect(isDeveloperIdApplication(appleDevelopment.name)).toBe(false);
    expect(stripAppleCertificatePrefix(appleDevelopment.name)).toBe(appleDevelopment.name);
  });
});

describe('codesign designated requirements', () => {
  const hash = local.hash.toLowerCase();
  const leaf = `certificate leaf = H"${hash}"`;
  const backendOptions = { expectedIdentifier: BACKEND_IDENTIFIER, allowAdhoc: false, expectedCertHash: local.hash };

  it('parses both explicit and implicit requirements from codesign output', () => {
    const dr = 'identifier cortana and ' + leaf;
    expect(parseDesignatedRequirement('Executable=/tmp/cortana\nother => anchor apple\n designated => ' + dr + '\n'))
      .toBe(dr);
    expect(parseDesignatedRequirement('Executable=/tmp/cortana\r\n# designated => ' + dr + '\r\n')).toBe(dr);
    expect(parseDesignatedRequirement('Executable=/tmp/cortana\nno requirements')).toBeNull();
  });

  it('validates both quoted dotted and unquoted bare identifiers', () => {
    expect(() => validateDesignatedRequirement('identifier cortana and ' + leaf, backendOptions)).not.toThrow();
    expect(() => validateDesignatedRequirement(
      `identifier "${APP_BUNDLE_ID}" and anchor apple generic and certificate leaf[subject.OU] = TEAM123456`,
      { expectedIdentifier: APP_BUNDLE_ID, allowAdhoc: false },
    )).not.toThrow();
  });

  it('accepts a root fingerprint, case-insensitive leaf fingerprint, and rejects a different leaf fingerprint', () => {
    expect(() => validateDesignatedRequirement(`identifier cortana and certificate root = H"${hash}"`, backendOptions))
      .not.toThrow();
    expect(() => validateDesignatedRequirement(`identifier cortana and certificate leaf = H"${local.hash}"`, backendOptions))
      .not.toThrow();
    expect(() => validateDesignatedRequirement(
      `identifier cortana and certificate leaf = H"${developerId.hash.toLowerCase()}"`, backendOptions,
    )).toThrow(/SHA-1/);
  });

  it('rejects an empty requirement even in ad-hoc mode', () => {
    expect(() => validateDesignatedRequirement(null, { ...backendOptions, allowAdhoc: true }))
      .toThrow(/缺少 Designated Requirement/);
  });

  it('rejects cdhash unless ad-hoc signing was explicitly allowed', () => {
    const dr = `identifier cortana and ${leaf} and cdhash H"${hash}"`;
    expect(() => validateDesignatedRequirement(dr, backendOptions)).toThrow(/cdhash/);
    expect(() => validateDesignatedRequirement(dr, { ...backendOptions, allowAdhoc: true })).not.toThrow();
  });

  it('checks the exact identifier and requires a certificate anchor', () => {
    expect(() => validateDesignatedRequirement('identifier cortana.extra and ' + leaf, backendOptions))
      .toThrow(/缺少签名标识符 cortana/);
    expect(() => validateDesignatedRequirement('identifier "dev.abersheeran.cortana.extra" and anchor apple', {
      expectedIdentifier: APP_BUNDLE_ID, allowAdhoc: false,
    })).toThrow(/缺少签名标识符 dev\.abersheeran\.cortana/);
    expect(() => validateDesignatedRequirement('identifier cortana', backendOptions)).toThrow(/缺少证书锚点/);
  });
});

describe('security find-certificate', () => {
  const firstPem = '-----BEGIN CERTIFICATE-----\nZmlyc3Q=\n-----END CERTIFICATE-----\n';
  const secondPem = '-----BEGIN CERTIFICATE-----\nc2Vjb25k\n-----END CERTIFICATE-----\n';
  const secondEntry = `SHA-256 hash: ${'ff'.repeat(32)}\nSHA-1 hash: ${developerId.hash}\n${secondPem}`;

  it('extracts exactly the PEM matching the requested SHA-1', () => {
    const output = `SHA-256 hash: ${'ee'.repeat(32)}\nSHA-1 hash: ${local.hash}\n${firstPem}${secondEntry}`;
    expect(extractCertificateBySha1(output, developerId.hash.toLowerCase())).toBe(secondPem);
    expect(extractCertificateBySha1(output, local.hash)).toBe(firstPem);
    expect(extractCertificateBySha1(output, appleDevelopment.hash)).toBeNull();
  });

  it('does not take the next certificate PEM when the requested entry is incomplete', () => {
    expect(extractCertificateBySha1(`SHA-1 hash: ${local.hash}\n${secondEntry}`, local.hash)).toBeNull();
  });
});

it.skipIf(process.platform !== 'darwin')('matches the same certificate requirement across two macOS builds', async () => {
  const security = '/usr/bin/security';
  const codesign = '/usr/bin/codesign';
  const commonName = 'Cortana Isolated Signing Test';
  const entitlements = fileURLToPath(new URL('../build/entitlements.mac.plist', import.meta.url));
  await withTemporarySigningKeychain(({ tmpDir, keychainPath, password }) => {
    const files = createSelfSignedCertFiles({ tmpDir, commonName });
    const certificate = new X509Certificate(readFileSync(files.certPath));
    const certHash = certificate.fingerprint.replaceAll(':', '');
    expect(statSync(files.keyPath).mode & 0o777).toBe(0o600);
    expect(statSync(files.p12Path).mode & 0o777).toBe(0o600);
    expect(createPrivateKey(readFileSync(files.keyPath)).asymmetricKeyDetails?.modulusLength).toBe(2048);
    runSigningCommand(security, ['verify-cert', '-c', files.certPath, '-r', files.certPath, '-N', '-L', '-p', 'codeSign']);
    importSigningIdentity(files.p12Path, keychainPath, files.password);
    runSigningCommand(security, ['set-key-partition-list', '-S', 'apple-tool:,apple:', '-s', '-k', password, keychainPath]);
    expect(inspectKeychainIdentities(keychainPath).allIdentities)
      .toContainEqual(expect.objectContaining({ name: commonName, hash: certHash }));

    const output = runSigningCommand(security, ['find-certificate', '-a', '-Z', '-p', keychainPath]);
    const pem = extractCertificateBySha1(output, certHash);
    expect(new X509Certificate(pem ?? '').fingerprint).toBe(certificate.fingerprint);

    const plain = join(tmpDir, 'plain');
    const runtime = join(tmpDir, 'runtime');
    copyFileSync('/usr/bin/true', plain);
    copyFileSync('/usr/bin/false', runtime);
    const signArgs = [
      '--force', '--sign', certHash, '--keychain', keychainPath, '--timestamp=none',
      '--identifier', BACKEND_IDENTIFIER, '--entitlements', entitlements,
    ];
    runSigningCommand(codesign, [...signArgs, plain], { timeout: 10_000 });
    runSigningCommand(codesign, [...signArgs, '--options', 'runtime', runtime], { timeout: 10_000 });
    const plainDisplay = runSigningCommand(codesign, ['-d', '--verbose=4', plain]);
    const runtimeDisplay = runSigningCommand(codesign, ['-d', '--verbose=4', runtime]);
    expect(plainDisplay).not.toMatch(/flags=0x[0-9a-f]+\(runtime\)/);
    expect(runtimeDisplay).toMatch(/flags=0x[0-9a-f]+\(runtime\)/);
    expect(plainDisplay.match(/^CDHash=([0-9a-f]+)/m)?.[1]).toBeTruthy();
    expect(runtimeDisplay.match(/^CDHash=([0-9a-f]+)/m)?.[1])
      .not.toBe(plainDisplay.match(/^CDHash=([0-9a-f]+)/m)?.[1]);

    const dr1 = readDesignatedRequirement(plain);
    const dr2 = readDesignatedRequirement(runtime);
    const expected = { expectedIdentifier: BACKEND_IDENTIFIER, allowAdhoc: false, expectedCertHash: certHash };
    validateDesignatedRequirement(dr1, expected);
    validateDesignatedRequirement(dr2, expected);
    expect(dr2).toBe(dr1);
    runSigningCommand(codesign, ['--verify', '--strict', plain]);
    runSigningCommand(codesign, ['--verify', '--strict', '-R=' + dr1, runtime]);
  });
}, 30_000);
