#!/usr/bin/env node
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
const families = [
  {
    authority: 'apis/app-api/iot/sdkwork-aiot-app-api.openapi.json',
    routeManifest: 'sdks/_route-manifests/app-api/sdkwork-aiot-app-api.route-manifest.json',
    derived: 'sdks/_generated-inputs/sdkwork-aiot-app-api.sdkgen.json',
    typescriptRoot: 'sdks/sdkwork-aiot-app-sdk/sdkwork-aiot-app-sdk-typescript',
  },
  {
    authority: 'apis/backend-api/iot/sdkwork-aiot-backend-api.openapi.json',
    routeManifest: 'sdks/_route-manifests/backend-api/sdkwork-aiot-admin-api.route-manifest.json',
    derived: 'sdks/_generated-inputs/sdkwork-aiot-backend-api.sdkgen.json',
    typescriptRoot: 'sdks/sdkwork-aiot-backend-sdk/sdkwork-aiot-backend-sdk-typescript',
  },
];
const methods = new Set(['get', 'post', 'put', 'patch', 'delete']);

function readJson(relativePath) {
  return JSON.parse(fs.readFileSync(path.join(repoRoot, relativePath), 'utf8'));
}

function hash(relativePath) {
  return createHash('sha256').update(fs.readFileSync(path.join(repoRoot, relativePath))).digest('hex');
}

function operations(openapi) {
  const result = new Map();
  for (const [route, pathItem] of Object.entries(openapi.paths ?? {})) {
    for (const [method, operation] of Object.entries(pathItem ?? {})) {
      if (methods.has(method) && operation?.operationId) {
        result.set(`${method.toUpperCase()} ${route}`, operation);
      }
    }
  }
  return result;
}

for (const family of families) {
  test(`${family.authority} idempotency matches its route manifest`, () => {
    const authorityOperations = operations(readJson(family.authority));
    const routes = readJson(family.routeManifest).routes;
    assert.equal(routes.length, authorityOperations.size, 'route inventory must match authority');
    for (const route of routes) {
      const key = `${route.method.toUpperCase()} ${route.path}`;
      const operation = authorityOperations.get(key);
      assert.ok(operation, `${key} is missing from authority OpenAPI`);
      assert.equal(operation.operationId, route.operationId, `${key} operationId drift`);
      assert.equal(
        route.idempotent === true,
        operation['x-sdkwork-idempotent'] === true,
        `${key} idempotency metadata drift`,
      );
    }
  });

  test(`${family.authority} generation leaves authority bytes unchanged`, () => {
    const packageJson = readJson(`${family.typescriptRoot}/package.json`);
    const generate = packageJson.scripts.generate;
    assert.match(generate, /strip-openapi-context-headers\.mjs --input /u);
    assert.match(generate, /--output .*sdkgen\.json/u);
    assert.doesNotMatch(generate, /run-sdkgen\.mjs generate -i \.\.\/\.\.\/\.\.\/apis\//u);

    const authorityHash = hash(family.authority);
    const generatedRoot = path.join(repoRoot, 'sdks/_generated-inputs');
    fs.mkdirSync(generatedRoot, { recursive: true });
    const outputPath = path.join(
      fs.mkdtempSync(path.join(generatedRoot, 'hash-stability-')),
      path.basename(family.derived),
    );
    const result = spawnSync(
      process.execPath,
      [
        path.join(repoRoot, 'scripts/strip-openapi-context-headers.mjs'),
        '--input',
        path.join(repoRoot, family.authority),
        '--output',
        outputPath,
      ],
      { cwd: repoRoot, encoding: 'utf8' },
    );
    assert.equal(result.status, 0, result.stderr);
    assert.equal(hash(family.authority), authorityHash, 'derivation mutated authority OpenAPI');
    assert.ok(fs.existsSync(outputPath), 'derived generator input was not written');
  });
}

test('authority OpenAPI excludes the unused legacy device envelopes and storage internals', () => {
  const app = readJson(families[0].authority);
  assert.equal(app.components.schemas.AiotDeviceListResponse, undefined);
  assert.equal(app.components.schemas.AiotDeviceResponse, undefined);
  assert.doesNotMatch(JSON.stringify(app), /AiotDevice(?:List)?Response/u);

  for (const family of families) {
    const media = readJson(family.authority).components.schemas.MediaResource;
    for (const field of ['bucketId', 'objectKey', 'objectVersion', 'objectBlobId']) {
      assert.equal(media.properties[field], undefined, `${family.authority} exposes ${field}`);
    }
  }
});
