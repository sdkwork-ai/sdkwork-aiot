#!/usr/bin/env node
// Canonical bin/ application packager. Only declared runtime/install entries
// are staged; repository source, env profiles, and build workspaces never ship.

import { createHash } from 'node:crypto';
import { spawnSync } from 'node:child_process';
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  statSync,
  writeFileSync,
} from 'node:fs';
import path from 'node:path';
import process from 'node:process';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

const repositoryRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const environments = new Set(['development', 'test', 'staging', 'demo', 'production']);
const profiles = new Set(['standalone', 'cloud']);
const binaries = [
  ['sdkwork-api-aiot-standalone-gateway', 'sdkwork-api-aiot-standalone-gateway.exe'],
  ['sdkwork-aiot-device-edge-runtime', 'sdkwork-aiot-device-edge-runtime.exe'],
];

function digest(file) {
  return createHash('sha256').update(readFileSync(file)).digest('hex');
}

function copyEntry(stage, source, archivePath, mode = 0o644) {
  const target = path.join(stage, archivePath);
  mkdirSync(path.dirname(target), { recursive: true });
  copyFileSync(source, target);
  chmodSync(target, mode);
  return { source, archivePath, mode };
}

function copyTree(stage, source, archivePath) {
  const entries = [];
  for (const item of readdirSync(source, { withFileTypes: true })) {
    const sourceItem = path.join(source, item.name);
    const archiveItem = `${archivePath}/${item.name}`;
    if (item.isDirectory()) {
      entries.push(...copyTree(stage, sourceItem, archiveItem));
    } else if (item.isFile()) {
      entries.push(copyEntry(stage, sourceItem, archiveItem));
    } else {
      throw new Error(`unsupported package input: ${sourceItem}`);
    }
  }
  return entries;
}

function writeEntry(stage, archivePath, content, mode = 0o644) {
  const target = path.join(stage, archivePath);
  mkdirSync(path.dirname(target), { recursive: true });
  writeFileSync(target, content);
  chmodSync(target, mode);
  return { archivePath, mode };
}

function manifestFiles(stage) {
  const files = [];
  function visit(directory, prefix = '') {
    for (const item of readdirSync(directory, { withFileTypes: true })) {
      const archivePath = `${prefix}${item.name}`;
      const absolute = path.join(directory, item.name);
      if (item.isDirectory()) {
        visit(absolute, `${archivePath}/`);
      } else if (item.isFile() && item.name !== 'install-manifest.json') {
        files.push({
          path: archivePath,
          size: statSync(absolute).size,
          sha256: digest(absolute),
          mode: (statSync(absolute).mode & 0o777).toString(8),
        });
      } else if (!item.isFile()) {
        throw new Error(`unsupported staged package entry: ${absolute}`);
      }
    }
  }
  visit(stage);
  return files.sort((left, right) => left.path.localeCompare(right.path));
}

function runArchive(command, args, cwd) {
  const result = spawnSync(command, args, { cwd, stdio: 'inherit', shell: false });
  if (result.error) throw result.error;
  if (result.status !== 0) {
    throw new Error(`${command} failed with exit code ${result.status ?? result.signal}`);
  }
}

function createArchive(stage, artifact, platform) {
  mkdirSync(path.dirname(artifact), { recursive: true });
  if (platform === 'linux') {
    // A relative output name prevents MSYS tar from treating `D:` as a remote host.
    runArchive('tar', ['-czf', path.relative(stage, artifact), '-C', '.', '.'], stage);
  } else if (process.platform === 'win32') {
    const escapedArtifact = artifact.replaceAll("'", "''");
    const escapedStage = path.join(stage, '*').replaceAll("'", "''");
    runArchive('powershell', [
      '-NoProfile',
      '-Command',
      `Compress-Archive -Path '${escapedStage}' -DestinationPath '${escapedArtifact}' -Force`,
    ], repositoryRoot);
  } else {
    runArchive('zip', ['-qr', artifact, '.'], stage);
  }
}

function serverPlan({ root, environment, profile, platform, binaryRoot }) {
  const windows = platform === 'windows';
  const plan = binaries.map(([unix, win]) => {
    const source = path.join(binaryRoot, windows ? win : unix);
    if (!existsSync(source)) {
      throw new Error(`missing release binary ${source}; run bin/apps-build.sh server ${environment}:${profile} first`);
    }
    return { source, archivePath: `bin/${windows ? win : unix}`, mode: 0o755 };
  });
  plan.push(
    { source: path.join(root, 'bin/packaging/config.toml.example'), archivePath: 'config/config.toml.example', mode: 0o644 },
    { source: path.join(root, 'bin/packaging/runtime.env.example'), archivePath: 'config/runtime.env.example', mode: 0o644 },
  );
  if (windows) {
    plan.push({ source: path.join(root, 'bin/packaging/install-windows.ps1'), archivePath: 'install/install-windows.ps1', mode: 0o644 });
  } else {
    plan.push(
      { source: path.join(root, 'bin/packaging/sdkwork-aiot-gateway.service'), archivePath: 'systemd/sdkwork-aiot-gateway.service', mode: 0o644 },
      { source: path.join(root, 'bin/packaging/sdkwork-aiot-edge.service'), archivePath: 'systemd/sdkwork-aiot-edge.service', mode: 0o644 },
      { source: path.join(root, 'bin/packaging/install-ubuntu.sh'), archivePath: 'install/install-ubuntu.sh', mode: 0o755 },
    );
  }
  return plan;
}

function validateSelection(appType, environment, profile) {
  if (!['server', 'pc', 'h5'].includes(appType)) throw new Error(`unsupported app type: ${appType}`);
  if (!environments.has(environment)) throw new Error(`unsupported environment: ${environment}`);
  if (!profiles.has(profile)) throw new Error(`unsupported deployment profile: ${profile}`);
}

/** Build one declared package and its sha256 sidecar into out. */
export function packageApplication({
  appType,
  environment,
  profile,
  out,
  platform = process.platform === 'win32' ? 'windows' : 'linux',
  root = repositoryRoot,
  binaryRoot = path.join(root, 'target/release'),
}) {
  validateSelection(appType, environment, profile);
  if (!['linux', 'windows'].includes(platform)) throw new Error(`unsupported server platform: ${platform}`);
  if (platform === 'windows' && process.platform !== 'win32') {
    throw new Error('Windows server archives must be built on Windows with the x64 MSVC release binaries; run bin/apps-pkg-installer.sh server windows ... from Windows');
  }
  if (platform === 'windows' && !['server', 'pc', 'h5'].includes(appType)) throw new Error('unsupported Windows package');
  const stage = mkdtempSync(path.join(root, 'target', 'package-staging-'));
  const entries = [];
  if (appType === 'server') {
    entries.push(...serverPlan({ root, environment, profile, platform, binaryRoot }).map((entry) => copyEntry(stage, entry.source, entry.archivePath, entry.mode)));
  } else {
    const alias = environment === 'production' ? 'prod' : environment;
    const dist = path.join(root, 'apps', `sdkwork-aiot-${appType}`, 'dist', profile, alias);
    if (!existsSync(dist)) {
      throw new Error(`missing browser dist ${dist}; run bin/apps-build.sh ${appType} ${environment}:${profile} first`);
    }
    entries.push(...copyTree(stage, dist, 'web'));
    entries.push(copyEntry(stage, path.join(root, 'bin/packaging/config.toml.example'), 'config/config.toml.example'));
  }
  const extension = platform === 'windows' ? 'zip' : 'tar.gz';
  const artifact = path.join(out, `sdkwork-aiot-${appType}-${platform}-${environment}-${profile}.${extension}`);
  const files = manifestFiles(stage);
  const manifest = {
    schemaVersion: 1,
    packageId: `sdkwork-aiot-${appType}-${platform}-${environment}-${profile}`,
    version: JSON.parse(readFileSync(path.join(root, 'agent.app.config.json'), 'utf8')).release.currentVersion,
    appType,
    platform,
    architecture: 'x64',
    runtimeTarget: appType === 'server' ? 'server' : 'browser',
    environment,
    deploymentProfile: profile,
    format: extension,
    files,
  };
  writeEntry(stage, 'install-manifest.json', `${JSON.stringify(manifest, null, 2)}\n`);
  createArchive(stage, artifact, platform);
  mkdirSync(out, { recursive: true });
  writeFileSync(`${artifact}.sha256`, `${digest(artifact)}  ${path.basename(artifact)}\n`);
  return { artifact, manifest, entries };
}

function main() {
  const { values } = parseArgs({
    options: {
      'app-type': { type: 'string' },
      environment: { type: 'string' },
      profile: { type: 'string' },
      platform: { type: 'string' },
      out: { type: 'string' },
      help: { type: 'boolean', short: 'h' },
    },
  });
  if (values.help) {
    console.log('Usage: node bin/packaging/package-app.mjs --app-type server|pc|h5 --environment <env> --profile standalone|cloud --platform linux|windows --out <dir>');
    return;
  }
  for (const key of ['app-type', 'environment', 'profile', 'out']) {
    if (!values[key]) throw new Error(`--${key} is required`);
  }
  const { artifact } = packageApplication({
    appType: values['app-type'],
    environment: values.environment,
    profile: values.profile,
    platform: values.platform,
    out: path.resolve(values.out),
  });
  console.log(`[package] wrote ${artifact}`);
}

const isMain = path.resolve(fileURLToPath(import.meta.url)) === path.resolve(process.argv[1] ?? '');
if (isMain) {
  try {
    main();
  } catch (error) {
    console.error(`[package] ${error instanceof Error ? error.message : String(error)}`);
    process.exitCode = 1;
  }
}
