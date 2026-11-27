#!/usr/bin/env node
// Release entrypoint. Artifact construction is owned by the same canonical
// packager as bin/apps-package.sh; this adds the release inventory and SBOMs.

import { createHash } from 'node:crypto';
import { copyFileSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import process from 'node:process';
import { fileURLToPath } from 'node:url';
import { packageApplication } from '../bin/packaging/package-app.mjs';
import { generateReleaseSboms } from './sbom-generate.mjs';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const releaseDir = path.join(root, 'artifacts/release');
const manifestPath = path.join(releaseDir, 'release-packages.manifest.json');

export const SERVER_BINARIES = [
  { crate: 'sdkwork-api-aiot-standalone-gateway', unix: 'sdkwork-api-aiot-standalone-gateway', windows: 'sdkwork-api-aiot-standalone-gateway.exe' },
  { crate: 'sdkwork-aiot-device-edge-runtime', unix: 'sdkwork-aiot-device-edge-runtime', windows: 'sdkwork-aiot-device-edge-runtime.exe' },
];

export const RELEASE_PACKAGE_TARGETS = [
  { id: 'linux-x64-standalone-server-tar-gz', platform: 'linux', archiveRelativePath: 'linux/x64/server.tar.gz' },
  { id: 'windows-x64-standalone-server-zip', platform: 'windows', archiveRelativePath: 'windows/x64/server.zip' },
];

export function resolveReleaseBinaryPath(binary, platform = process.platform) {
  return path.join(root, 'target/release', platform === 'win32' ? binary.windows : binary.unix);
}

export async function packageReleaseTargets({ environment = 'production', profile = 'standalone', platform = process.platform } = {}) {
  const target = RELEASE_PACKAGE_TARGETS.find((entry) => entry.platform === (platform === 'win32' ? 'windows' : 'linux'));
  if (!target) throw new Error(`unsupported release host platform: ${platform}`);
  const { artifact } = packageApplication({
    appType: 'server',
    environment,
    profile,
    platform: target.platform,
    out: releaseDir,
  });
  const inventoryPath = path.join(releaseDir, target.archiveRelativePath);
  mkdirSync(path.dirname(inventoryPath), { recursive: true });
  copyFileSync(artifact, inventoryPath);
  copyFileSync(`${artifact}.sha256`, `${inventoryPath}.sha256`);
  return [{
    id: target.id,
    path: path.relative(root, inventoryPath).replaceAll('\\', '/'),
    checksumAlgorithm: 'SHA-256',
    checksum: createHash('sha256').update(readFileSync(inventoryPath)).digest('hex'),
    enabled: true,
  }];
}

export async function main() {
  const packages = await packageReleaseTargets();
  const manifest = { schemaVersion: 1, kind: 'sdkwork.release.packages', generatedAt: new Date().toISOString(), packages };
  writeFileSync(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`);
  for (const sbomPath of generateReleaseSboms()) console.log(`[release:package] wrote ${path.relative(root, sbomPath)}`);
  console.log('[release:package] server archive includes binary, config templates, systemd units, and installer');
}

const isMain = path.resolve(fileURLToPath(import.meta.url)) === path.resolve(process.argv[1] ?? '');
if (isMain) {
  try {
    await main();
  } catch (error) {
    console.error(`[release:package] ${error instanceof Error ? error.message : String(error)}`);
    process.exitCode = 1;
  }
}
