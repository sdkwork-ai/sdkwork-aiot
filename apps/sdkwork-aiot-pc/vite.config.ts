import { resolveViteEnvironment, resolveLucideReactEntry } from '../../../sdkwork-specs/tools/vite-runtime-profile.mjs';
import { resolveBrowserDistOutDir } from '../../../sdkwork-specs/tools/browser-dist-layout.mjs';

import { defineConfig, loadEnv } from 'vite';
import { createSdkworkCredentialEntryBootstrapVitePlugin } from '@sdkwork/iam-credential-entry/vite';
import react from '@vitejs/plugin-react';
import path from 'node:path';

export default defineConfig(({ mode }) => {
  const env = loadEnv(mode, __dirname, '');
  const bootstrapAccessToken = env.SDKWORK_ACCESS_TOKEN ?? process.env.SDKWORK_ACCESS_TOKEN;
  return {
    build: {
      outDir: resolveBrowserDistOutDir(resolveViteEnvironment(mode, process.env)),
      emptyOutDir: true,
    },
          plugins: [
            // The bootstrap credential reaches the renderer only through the shared IAM
            // plugin (dev-server HTML injection as
            // `globalThis.__SDKWORK_CREDENTIAL_ENTRY_BOOTSTRAP_ACCESS_TOKEN__`).
            // `define['process.env.SDKWORK_ACCESS_TOKEN']` is NOT a valid handoff
            // (IAM_CREDENTIAL_ENTRY_SPEC.md section 4/5).
            createSdkworkCredentialEntryBootstrapVitePlugin({
              accessToken: bootstrapAccessToken,
              environment: resolveViteEnvironment(mode, process.env),
            }),
            react(),
          ],
  resolve: {
    // React must resolve to one instance: a second copy makes every hook in it read a null dispatcher.
    dedupe: ['react', 'react-dom'],
    alias: {
    },
  },
  server: {
    port: 5175,
  },
  };
});
