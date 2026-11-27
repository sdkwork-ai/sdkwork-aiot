#!/usr/bin/env node
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseEnvFile, validateProductionProfile } from './validate-production-topology.mjs';

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
const validator = path.join(repoRoot, 'scripts/dev/validate-production-topology.mjs');

const result = spawnSync(process.execPath, [validator], {
  cwd: repoRoot,
  encoding: 'utf8',
});

assert.equal(result.status, 0, result.stderr || result.stdout);
assert.match(result.stdout, /validate-production-topology\] ok/u);

function profile(name) {
  return parseEnvFile(fs.readFileSync(path.join(repoRoot, 'etc', 'topology', name), 'utf8'));
}

for (const name of ['standalone.production.env', 'cloud.production.env']) {
  assert.doesNotThrow(() => validateProductionProfile(name, profile(name)));
}

const inlineDatabasePassword = profile('standalone.production.env');
inlineDatabasePassword.set('SDKWORK_DATABASE_PASSWORD', 'DEPLOY_INJECT:database-password-min-32-characters');
assert.throws(
  () => validateProductionProfile('standalone.production.env', inlineDatabasePassword),
  /must not be set inline/u,
);

const relativeDatabaseSecret = profile('cloud.production.env');
relativeDatabaseSecret.set('SDKWORK_DATABASE_PASSWORD_FILE', 'etc/database.secret');
assert.throws(
  () => validateProductionProfile('cloud.production.env', relativeDatabaseSecret),
  /absolute secret-file path/u,
);

const missingRedisSecret = profile('standalone.production.env');
missingRedisSecret.delete('SDKWORK_WEB_FRAMEWORK_REDIS_PASSWORD_FILE');
assert.throws(
  () => validateProductionProfile('standalone.production.env', missingRedisSecret),
  /absolute secret-file path/u,
);
