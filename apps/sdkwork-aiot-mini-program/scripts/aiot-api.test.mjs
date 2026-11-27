import assert from 'node:assert/strict';
import fs from 'node:fs';
import { createRequire } from 'node:module';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';

const nodeRequire = createRequire(import.meta.url);
const baseUrlModule = await import('../src/config/resolveAppSdkBaseUrl.mjs');
const baseUrlFilename = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../src/config/resolveAppSdkBaseUrl.mjs');
const moduleCache = new Map();

// Authored mini-program sources are CommonJS consumed by WeChat, while the
// tooling package is ESM. Evaluate that source in its actual CommonJS shape.
function loadCommonJs(relativePath) {
  const filename = path.resolve(path.dirname(fileURLToPath(import.meta.url)), relativePath);
  if (moduleCache.has(filename)) {
    return moduleCache.get(filename).exports;
  }
  const module = { exports: {} };
  moduleCache.set(filename, module);
  const localRequire = (specifier) => {
    if (!specifier.startsWith('.')) {
      return nodeRequire(specifier);
    }
    const base = path.resolve(path.dirname(filename), specifier);
    const resolved = fs.existsSync(`${base}.js`) ? `${base}.js` : `${base}.mjs`;
    return resolved === baseUrlFilename
      ? baseUrlModule
      : loadCommonJs(resolved);
  };
  const wrapper = vm.runInThisContext(
    `(function (require, module, exports) {\n${fs.readFileSync(filename, 'utf8')}\n})`,
    { filename },
  );
  wrapper(localRequire, module, module.exports);
  return module.exports;
}

const clientModule = loadCommonJs('../src/sdk/aiot-app-sdk-client.js');
const api = loadCommonJs('../src/services/aiot-api.js');

function withWxResponses(responses, run) {
  const previousWx = globalThis.wx;
  const requests = [];
  globalThis.wx = {
    getStorageSync: () => '',
    request(options) {
      requests.push(options);
      const response = responses.shift();
      if (response instanceof Error) {
        options.fail(response);
      } else {
        options.success(response);
      }
      return { abort() {} };
    },
  };
  return Promise.resolve()
    .then(() => run(requests))
    .finally(() => {
      globalThis.wx = previousWx;
      clientModule.resetAiotAppSdkClient();
    });
}

test('speak and chat commands send distinct idempotency keys', async () => {
  await withWxResponses([
    { statusCode: 200, data: { code: 0, data: { resourceId: 'cmd-1', status: 'accepted' } } },
    { statusCode: 200, data: { code: 0, data: { resourceId: 'cmd-2', status: 'accepted' } } },
  ], async (requests) => {
    await api.sendSpeakCommand('device-1', 'hello');
    await api.sendAgentChat('device-1', 'hello');
    assert.match(requests[0].header['Idempotency-Key'], /^aiot-cmd-/);
    assert.match(requests[1].header['Idempotency-Key'], /^aiot-cmd-/);
    assert.notEqual(requests[0].header['Idempotency-Key'], requests[1].header['Idempotency-Key']);
  });
});

test('command polling retrieves the command and never requests event pages', async () => {
  await withWxResponses([
    { statusCode: 200, data: { code: 0, data: { commandId: 'cmd-1', status: 'accepted' } } },
    {
      statusCode: 200,
      data: {
        code: 0,
        data: {
          commandId: 'cmd-1',
          status: 'completed',
          result: { resultPayload: { spoken: true } },
        },
      },
    },
  ], async (requests) => {
    const result = await api.pollCommandResult('device-1', 'cmd-1');
    assert.deepEqual(result, {
      commandId: 'cmd-1',
      status: 'completed',
      resultPayload: { spoken: true },
    });
    assert.equal(requests.length, 2);
    for (const request of requests) {
      assert.match(request.url, /\/app\/v3\/api\/iot\/devices\/device-1\/commands\/cmd-1$/);
      assert.equal(request.data, undefined);
    }
  });
});

test('command polling aborts the in-flight retrieve when cancelled', async () => {
  const previousWx = globalThis.wx;
  let aborted = false;
  globalThis.wx = {
    getStorageSync: () => '',
    request() {
      return { abort() { aborted = true; } };
    },
  };
  try {
    const controller = new AbortController();
    const pending = api.pollCommandResult('device-1', 'cmd-1', { signal: controller.signal });
    controller.abort();
    await assert.rejects(pending, { name: 'AbortError' });
    assert.equal(aborted, true);
  } finally {
    globalThis.wx = previousWx;
    clientModule.resetAiotAppSdkClient();
  }
});

function deferred() {
  let resolve;
  const promise = new Promise((accept) => { resolve = accept; });
  return { promise, resolve };
}

function createAgentPage(service) {
  const filename = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../src/pages/agent/index.js');
  let definition;
  const previousPage = globalThis.Page;
  globalThis.Page = (value) => { definition = value; };
  try {
    const wrapper = vm.runInThisContext(
      `(function (require, module, exports) {\n${fs.readFileSync(filename, 'utf8')}\n})`,
      { filename },
    );
    wrapper(() => service, { exports: {} }, {});
  } finally {
    globalThis.Page = previousPage;
  }
  const page = {
    ...definition,
    data: { ...definition.data, devices: [{ deviceId: 'device-a' }, { deviceId: 'device-b' }] },
    setData(patch) { Object.assign(this.data, patch); },
  };
  page.data.selectedDeviceId = 'device-a';
  page.data.sessionId = 'agent-device-a';
  return page;
}

async function flushPromises() {
  await new Promise((resolve) => setImmediate(resolve));
}

test('agent page abandons an accepted command after the device changes', async () => {
  const accepted = deferred();
  const polls = [];
  const page = createAgentPage({
    sendAgentChat() { return accepted.promise; },
    pollCommandResult(...args) { polls.push(args); },
  });
  page.data.draft = 'hello';
  page.onSend();
  page.onDeviceChange({ detail: { value: 1 } });
  assert.equal(page.pollController, undefined);
  accepted.resolve({ data: { commandId: 'cmd-old' } });
  await flushPromises();
  assert.equal(polls.length, 0);
  assert.deepEqual(page.data.messages, []);
  assert.equal(page.data.isSending, false);
});

test('agent page ignores a poll result from the previously selected device', async () => {
  const completed = deferred();
  const polls = [];
  const page = createAgentPage({
    sendAgentChat() { return Promise.resolve({ data: { commandId: 'cmd-old' } }); },
    pollCommandResult(...args) {
      polls.push(args);
      return completed.promise;
    },
  });
  page.data.draft = 'hello';
  page.onSend();
  await flushPromises();
  assert.equal(polls.length, 1);
  assert.equal(polls[0][0], 'device-a');
  page.onDeviceChange({ detail: { value: 1 } });
  completed.resolve({ status: 'completed', resultPayload: { text: 'old reply' } });
  await flushPromises();
  assert.deepEqual(page.data.messages, []);
  assert.equal(page.data.selectedDeviceId, 'device-b');
});
