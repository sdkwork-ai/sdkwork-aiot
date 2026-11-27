/**
 * WeChat mini program transport adapter for the @sdkwork/aiot-app-sdk contract.
 * Business modules must consume this client instead of assembling raw wx.request calls.
 */

const STORAGE_KEYS = {
  appApiBaseUrl: 'SDKWORK_AIOT_APP_API_BASE_URL',
  authToken: 'SDKWORK_AUTH_TOKEN',
  accessToken: 'SDKWORK_ACCESS_TOKEN',
};

const { resolveAiotAppSdkBaseUrl } = require('../config/resolveAppSdkBaseUrl');

const DEFAULT_LIST_PAGE_SIZE = 20;
const COMMAND_POLL_INTERVAL_MS = 400;
const COMMAND_POLL_MAX_ATTEMPTS = 12;
const COMMAND_POLL_TIMEOUT_MS = 12_000;
const COMMAND_REQUEST_TIMEOUT_MS = 5_000;

let cachedClient = null;

function readStorage(key) {
  const value = wx.getStorageSync(key);
  return typeof value === 'string' && value.trim() ? value.trim() : undefined;
}

function createAiotAppSdkClientConfig() {
  return {
    baseUrl: readStorage(STORAGE_KEYS.appApiBaseUrl) || resolveAiotAppSdkBaseUrl(),
    authToken: readStorage(STORAGE_KEYS.authToken),
    accessToken: readStorage(STORAGE_KEYS.accessToken),
    platform: 'mini-program',
  };
}

function createAbortError() {
  return Object.assign(new Error('aborted'), { name: 'AbortError' });
}

function throwIfAborted(signal) {
  if (signal?.aborted) {
    throw createAbortError();
  }
}

function sleep(ms, signal) {
  throwIfAborted(signal);
  return new Promise((resolve, reject) => {
    const finish = () => {
      clearTimeout(timer);
      signal?.removeEventListener('abort', onAbort);
      resolve();
    };
    const onAbort = () => {
      clearTimeout(timer);
      signal?.removeEventListener('abort', onAbort);
      reject(createAbortError());
    };
    const timer = setTimeout(finish, ms);
    signal?.addEventListener('abort', onAbort, { once: true });
  });
}

function readRecord(value) {
  return value && typeof value === 'object' ? value : {};
}

function readString(value, fallback = '') {
  return typeof value === 'string' && value.trim() ? value.trim() : fallback;
}

function unwrapListPayload(data) {
  const record = readRecord(data);
  const items = Array.isArray(record.items)
    ? record.items
    : Array.isArray(data)
      ? data
      : [];
  const pageInfo = readRecord(record.pageInfo);
  return {
    items,
    pageInfo: {
      hasMore: Boolean(pageInfo.hasMore),
      page: typeof pageInfo.page === 'number' ? pageInfo.page : 1,
      pageSize: typeof pageInfo.pageSize === 'number' ? pageInfo.pageSize : DEFAULT_LIST_PAGE_SIZE,
      total: typeof pageInfo.total === 'number' ? pageInfo.total : undefined,
    },
  };
}

function unwrapCommandAcceptance(data) {
  const record = readRecord(data);
  return {
    commandId: readString(record.resourceId, readString(record.commandId)),
    status: readString(record.status, 'accepted'),
    resultPayload: record.resultPayload,
  };
}

function request(method, path, options = {}) {
  if (options.signal?.aborted) {
    return Promise.reject(createAbortError());
  }
  const config = createAiotAppSdkClientConfig();
  const headers = {
    'Content-Type': 'application/json',
  };

  if (config.authToken) {
    headers.Authorization = `Bearer ${config.authToken}`;
  }
  if (config.accessToken) {
    headers['Access-Token'] = config.accessToken;
  }
  if (options.idempotencyKey) {
    headers['Idempotency-Key'] = options.idempotencyKey;
  }

  return new Promise((resolve, reject) => {
    let requestTask;
    const cleanup = () => options.signal?.removeEventListener('abort', onAbort);
    const onAbort = () => {
      cleanup();
      requestTask?.abort();
      reject(createAbortError());
    };
    options.signal?.addEventListener('abort', onAbort, { once: true });
    requestTask = wx.request({
      url: `${config.baseUrl}/app/v3/api${path}`,
      method,
      data: options.data,
      header: headers,
      timeout: options.timeoutMs,
      success(response) {
        cleanup();
        if (response.statusCode >= 200 && response.statusCode < 300) {
          const body = readRecord(response.data);
          if (typeof body.code === 'number' && body.code !== 0) {
            reject(new Error(`api.business.${body.code}`));
            return;
          }
          resolve({
            code: typeof body.code === 'number' ? body.code : 0,
            data: body.data ?? body,
          });
          return;
        }

        reject(new Error(`api.http.${response.statusCode}`));
      },
      fail(error) {
        cleanup();
        reject(error instanceof Error ? error : new Error(String(error?.errMsg || 'request failed')));
      },
    });
  });
}

function unwrapCommandResult(data) {
  const record = readRecord(data);
  const command = readRecord(record.item ?? record);
  const result = readRecord(command.result);
  return {
    commandId: readString(command.commandId),
    resultPayload: result.resultPayload ?? command.result,
    status: readString(command.status, 'accepted'),
  };
}

async function pollCommandResult(deviceId, commandId, options = {}) {
  const deadline = Date.now() + COMMAND_POLL_TIMEOUT_MS;
  for (let attempt = 0; attempt < COMMAND_POLL_MAX_ATTEMPTS; attempt += 1) {
    options.signal?.throwIfAborted?.();
    const remainingMs = deadline - Date.now();
    if (remainingMs <= 0) {
      break;
    }
    try {
      const response = await request(
        'GET',
        `/iot/devices/${encodeURIComponent(deviceId)}/commands/${encodeURIComponent(commandId)}`,
        {
          signal: options.signal,
          timeoutMs: Math.min(COMMAND_REQUEST_TIMEOUT_MS, remainingMs),
        },
      );
      const result = unwrapCommandResult(response.data);
      if (['completed', 'failed', 'cancelled', 'timeout'].includes(result.status)) {
        return { ...result, commandId: result.commandId || commandId };
      }
    } catch (error) {
      if (error?.name === 'AbortError' || error?.message !== 'api.http.404') {
        throw error;
      }
    }
    const delayMs = Math.min(COMMAND_POLL_INTERVAL_MS, deadline - Date.now());
    if (delayMs <= 0) {
      break;
    }
    await sleep(delayMs, options.signal);
  }
  return null;
}

function createAiotAppSdkClient() {
  return {
    iot: {
      devicesList(params = {}) {
        return request('GET', '/iot/devices', {
          data: {
            page: params.page ?? 1,
            page_size: params.pageSize ?? DEFAULT_LIST_PAGE_SIZE,
          },
        }).then((response) => ({
          code: response.code,
          data: unwrapListPayload(response.data),
        }));
      },
      devicesCommandsCreate(deviceId, body, idempotencyKey, options = {}) {
        return request('POST', `/iot/devices/${encodeURIComponent(deviceId)}/commands`, {
          data: body,
          idempotencyKey,
          signal: options.signal,
        }).then((response) => ({
          code: response.code,
          data: unwrapCommandAcceptance(response.data),
        }));
      },
      pollCommandResult(deviceId, commandId, options = {}) {
        return pollCommandResult(deviceId, commandId, options);
      },
    },
  };
}

function getAiotAppSdkClient() {
  if (!cachedClient) {
    cachedClient = createAiotAppSdkClient();
  }
  return cachedClient;
}

function resetAiotAppSdkClient() {
  cachedClient = null;
}

module.exports = {
  createAiotAppSdkClient,
  createAiotAppSdkClientConfig,
  getAiotAppSdkClient,
  resetAiotAppSdkClient,
};
