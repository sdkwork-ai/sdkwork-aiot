#!/usr/bin/env node
// WORKSPACE-PATH:allow-fixture — temporary package roots are deliberate test inputs.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const { packageApplication } = await import(pathToFileURL(path.join(repoRoot, 'bin/packaging/package-app.mjs')).href);

function fixtureRoot() {
  const root = mkdtempSync(path.join(repoRoot, 'target', 'module-bin-test-'));
  mkdirSync(path.join(root, 'target/release'), { recursive: true });
  mkdirSync(path.join(root, 'bin/packaging'), { recursive: true });
  copyFileSync(path.join(repoRoot, 'agent.app.config.json'), path.join(root, 'agent.app.config.json'));
  for (const name of ['config.toml.example', 'runtime.env.example', 'sdkwork-aiot-gateway.service', 'sdkwork-aiot-edge.service', 'install-ubuntu.sh', 'install-windows.ps1']) {
    copyFileSync(path.join(repoRoot, 'bin/packaging', name), path.join(root, 'bin/packaging', name));
  }
  for (const name of ['sdkwork-api-aiot-standalone-gateway', 'sdkwork-aiot-device-edge-runtime']) {
    writeFileSync(path.join(root, 'target/release', name), '#!/usr/bin/env bash\nprintf "test-version\\n"\n', { mode: 0o755 });
  }
  return root;
}

function archiveEntries(artifact) {
  const result = spawnSync('tar', ['-tzf', path.basename(artifact)], { cwd: path.dirname(artifact), encoding: 'utf8' });
  assert.equal(result.status, 0, result.stderr);
  return result.stdout.trim().split('\n');
}

test('server package contains only declared installable content and a matching manifest/checksum', () => {
  const root = fixtureRoot();
  const out = path.join(root, 'out');
  const { artifact, manifest } = packageApplication({ appType: 'server', environment: 'production', profile: 'standalone', platform: 'linux', root, out });
  const entries = archiveEntries(artifact);
  for (const required of [
    './bin/sdkwork-api-aiot-standalone-gateway',
    './bin/sdkwork-aiot-device-edge-runtime',
    './config/config.toml.example',
    './config/runtime.env.example',
    './systemd/sdkwork-aiot-gateway.service',
    './systemd/sdkwork-aiot-edge.service',
    './install/install-ubuntu.sh',
    './install-manifest.json',
  ]) assert.ok(entries.includes(required), `missing ${required}`);
  assert.ok(entries.every((entry) => !/(^|\/)(target|node_modules|\.git|tests|docs)(\/|$)/u.test(entry)));
  assert.equal(manifest.files.length, 7);
  assert.ok(manifest.files.every((file) => /^[a-f0-9]{64}$/u.test(file.sha256) && file.size > 0));
  const checksum = readFileSync(`${artifact}.sha256`, 'utf8').trim();
  assert.match(checksum, /^[a-f0-9]{64}  sdkwork-aiot-server-linux-production-standalone\.tar\.gz$/u);
  const template = spawnSync('tar', ['-xOzf', path.basename(artifact), './config/config.toml.example'], { cwd: path.dirname(artifact), encoding: 'utf8' });
  assert.match(template.stdout, /CHANGE_ME/u);
  assert.doesNotMatch(template.stdout, /127\.0\.0\.1/u);
  const runtime = spawnSync('tar', ['-xOzf', path.basename(artifact), './config/runtime.env.example'], { cwd: path.dirname(artifact), encoding: 'utf8' });
  assert.match(runtime.stdout, /^SDKWORK_ENVIRONMENT=/mu);
  assert.match(runtime.stdout, /^SDKWORK_AIOT_APPLICATION_PUBLIC_INGRESS_BIND=127\.0\.0\.1:3900$/mu);
  assert.match(runtime.stdout, /^SDKWORK_WEB_FRAMEWORK_REDIS_PASSWORD_FILE=/mu);
  for (const unit of ['gateway', 'edge']) {
    const service = spawnSync('tar', ['-xOzf', path.basename(artifact), `./systemd/sdkwork-aiot-${unit}.service`], { cwd: path.dirname(artifact), encoding: 'utf8' });
    assert.match(service.stdout, /EnvironmentFile=-\/etc\/sdkwork\/aiot\/environment\.env/u);
    assert.match(service.stdout, /EnvironmentFile=-\/etc\/sdkwork\/aiot\/runtime\.env/u);
  }
});

test('browser package uses the canonical environment/profile dist and excludes source', () => {
  const root = fixtureRoot();
  const dist = path.join(root, 'apps/sdkwork-aiot-pc/dist/cloud/test');
  mkdirSync(path.join(dist, 'assets'), { recursive: true });
  writeFileSync(path.join(dist, 'index.html'), '<html>test</html>');
  writeFileSync(path.join(dist, 'assets/app.js'), 'export const ready = true;');
  writeFileSync(path.join(root, 'apps/sdkwork-aiot-pc/package.json'), '{}');
  const out = path.join(root, 'out');
  const { artifact, manifest } = packageApplication({ appType: 'pc', environment: 'test', profile: 'cloud', platform: 'linux', root, out });
  const entries = archiveEntries(artifact);
  assert.ok(entries.includes('./web/index.html'));
  assert.ok(entries.includes('./web/assets/app.js'));
  assert.ok(!entries.some((entry) => entry.includes('package.json')));
  assert.equal(manifest.runtimeTarget, 'browser');
  assert.ok(existsSync(`${artifact}.sha256`));
});

test('missing build outputs fail instead of producing an empty package', () => {
  const root = fixtureRoot();
  assert.throws(() => packageApplication({ appType: 'h5', environment: 'test', profile: 'standalone', platform: 'linux', root, out: path.join(root, 'out') }), /missing browser dist/u);
});

function runHook(hook, args = '') {
  const script = `
    set -euo pipefail
    SDKWORK_MODULE_ROOT='${repoRoot.replaceAll('\\', '/')}'
    SDKWORK_SPECS_ROOT='${path.resolve(repoRoot, '../sdkwork-specs').replaceAll('\\', '/')}'
    SDKWORK_BIN_DRY_RUN=1
    SDKWORK_BIN_E_ENV=65; SDKWORK_BIN_E_STATE=74; SDKWORK_BIN_E_USAGE=64
    sdkwork_log() { printf '%s\\n' "$*"; }
    sdkwork_warn() { printf '%s\\n' "$*" >&2; }
    sdkwork_die() { local code="$1"; shift; printf '%s\\n' "$*" >&2; exit "$code"; }
    sdkwork_local_run() { printf 'local'; printf ' %q' "$@"; printf '\\n'; }
    sdkwork_utc_stamp() { printf '20260101T000000Z'; }
    sdkwork_require_artifact() { printf '%s/<dry-run-artifact>' "$1"; }
    sdkwork_push_dir() { printf 'push'; printf ' %q' "$@"; printf '\\n'; }
    sdkwork_remote_in_dir() { printf 'remote'; printf ' %q' "$@"; printf '\\n'; }
    sdkwork_service_enable_now() { printf 'enable %s %s\\n' "$1" "$2"; }
    sdkwork_service_status() { printf 'status %s %s\\n' "$1" "$2"; }
    sdkwork_health_probe() { printf 'health %s %s\\n' "$1" "$2"; }
    source '${repoRoot.replaceAll('\\', '/')}/bin/lib/module.sh'
    ${hook} ${args}
  `;
  return spawnSync('bash', ['-c', script], { encoding: 'utf8' });
}

test('build and package hook dry-run plans use canonical commands', () => {
  const browser = runHook('sdkwork_build_app', 'pc production cloud');
  assert.equal(browser.status, 0, browser.stderr);
  assert.match(browser.stdout, /build-browser-client\.mjs .*--architecture pc .*--environment production .*--deployment-profile cloud/u);
  const server = runHook('sdkwork_build_app', 'server test standalone');
  assert.match(server.stdout, /cargo build --release --package sdkwork-api-aiot-standalone-gateway --package sdkwork-aiot-device-edge-runtime/u);
  const packaged = runHook('sdkwork_package_app', 'server test standalone /out');
  assert.match(packaged.stdout, /bin\/packaging\/package-app\.mjs .*--app-type server .*--environment test .*--profile standalone .*--out \/out/u);
});

test('server deploy dry-run uses packaged installer and shared service/health primitives', () => {
  const result = runHook('sdkwork_deploy_app', 'server install production standalone ssh://root@example.test');
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /install-ubuntu\.sh .*--archive .*--environment production .*--profile standalone/u);
  assert.match(result.stdout, /enable .* sdkwork-aiot-gateway\.service/u);
  assert.match(result.stdout, /health .*3900\/healthz/u);
  const status = runHook('sdkwork_deploy_app', 'server status production standalone wsl');
  assert.match(status.stdout, /status wsl sdkwork-aiot-gateway\.service/u);
});

test('browser deployment and host-native rollback fail with channel guidance', () => {
  for (const appType of ['pc', 'h5']) {
    const result = runHook('sdkwork_deploy_app', `${appType} install production cloud wsl`);
    assert.notEqual(result.status, 0);
    assert.match(result.stderr, /no configured publisher.*static-root\/CDN/u);
  }
  const rollback = runHook('sdkwork_deploy_app', 'server rollback production standalone wsl');
  assert.notEqual(rollback.status, 0);
  assert.match(rollback.stderr, /package and install the previous server version/u);
});

test('Windows installer preserves runtime settings and refuses unrelated process takeover', () => {
  const installer = readFileSync(path.join(repoRoot, 'bin/packaging/install-windows.ps1'), 'utf8');
  assert.match(installer, /SDKWORK_ENVIRONMENT = \$Environment/u);
  assert.match(installer, /SDKWORK_AIOT_APPLICATION_PUBLIC_INGRESS_BIND = '127\.0\.0\.1:3900'/u);
  assert.match(installer, /Refusing to stop unrelated process/u);
  assert.doesNotMatch(installer, /Copy-Item -LiteralPath \(Join-Path \$stage 'bin\\\*'\)/u);
  assert.doesNotMatch(installer, /systemd\\\*/u);
});

test('native installer hook delegates real archive builders and rejects fake formats/platforms', () => {
  const linux = runHook('sdkwork_installer_app', 'server linux test standalone /out x64 tar.gz');
  assert.equal(linux.status, 0, linux.stderr);
  assert.match(linux.stdout, /package-app\.mjs/u);
  const windows = runHook('sdkwork_installer_app', 'server windows test standalone /out x64 zip');
  assert.match(windows.stdout, /--platform windows/u);
  const unsupported = runHook('sdkwork_installer_app', 'server linux test standalone /out x64 deb');
  assert.notEqual(unsupported.status, 0);
  assert.match(unsupported.stderr, /no deb\/rpm builder is wired/u);
  const macos = runHook('sdkwork_installer_app', 'server macos test standalone /out x64 pkg');
  assert.notEqual(macos.status, 0);
  assert.match(macos.stderr, /not declared/u);
});
