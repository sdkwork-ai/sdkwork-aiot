import { afterEach, describe, expect, it, vi } from 'vitest';

import { readH5RuntimeSession } from '../src/sdk/h5RuntimeSession';

afterEach(() => {
  vi.unstubAllGlobals();
  vi.unstubAllEnvs();
});

describe('readH5RuntimeSession', () => {
  it('reads and trims tokens from centralized IAM browser storage', () => {
    const values = new Map([
      ['sdkwork.core.pc-react.auth-token', '  auth-token  '],
      ['core.pc-react.access-token', '  access-token  '],
    ]);
    vi.stubGlobal('window', {
      localStorage: {
        getItem: (key: string) => values.get(key) ?? null,
      },
    });

    expect(readH5RuntimeSession()).toEqual({
      authToken: 'auth-token',
      accessToken: 'access-token',
    });
  });

  it('falls back to canonical server environment tokens', () => {
    vi.stubGlobal('window', undefined);
    vi.stubEnv('SDKWORK_AUTH_TOKEN', ' env-auth-token ');
    vi.stubEnv('SDKWORK_ACCESS_TOKEN', ' env-access-token ');

    expect(readH5RuntimeSession()).toEqual({
      authToken: 'env-auth-token',
      accessToken: 'env-access-token',
    });
  });

  it('does not accept VITE-prefixed credentials', () => {
    vi.stubGlobal('window', undefined);
    vi.stubEnv('SDKWORK_AUTH_TOKEN', undefined);
    vi.stubEnv('SDKWORK_ACCESS_TOKEN', undefined);
    vi.stubEnv('VITE_SDKWORK_AUTH_TOKEN', 'vite-auth-token');
    vi.stubEnv('VITE_SDKWORK_ACCESS_TOKEN', 'vite-access-token');

    expect(readH5RuntimeSession()).toEqual({
      authToken: undefined,
      accessToken: undefined,
    });
  });

  it('uses server tokens when browser storage is unavailable', () => {
    vi.stubGlobal('window', {
      localStorage: {
        getItem: () => {
          throw new Error('storage denied');
        },
      },
    });
    vi.stubEnv('SDKWORK_AUTH_TOKEN', 'fallback-auth-token');
    vi.stubEnv('SDKWORK_ACCESS_TOKEN', undefined);

    expect(readH5RuntimeSession()).toEqual({
      authToken: 'fallback-auth-token',
      accessToken: undefined,
    });
  });
});
