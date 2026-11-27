# bin/ — standardized entrypoints (`sdkwork-specs/MODULE_BIN_SPEC.md`)

`sdkwork-aiot` ships the standard nine `bin/` entrypoints. Shared behavior
lives in `sdkwork-specs/bin/lib/sdkwork-common.sh`; this directory carries
identity/delegation (`bin/lib/module.sh`), the canonical packager
(`bin/packaging/package-app.mjs`), and target-side installer/service assets.

| Script | Purpose |
| --- | --- |
| `docker-image.sh` | build / push / save / load / update / inspect `registry.sdkwork.com/apps/sdkwork-aiot-standalone:<version>` |
| `docker-deploy.sh` | Docker bundle lifecycle on `wsl` or `ssh://[user@]host` |
| `apps-build.sh` | `server` → release Cargo binaries; `pc`/`h5` → canonical `build-browser-client.mjs` with environment/profile |
| `apps-package.sh` | declared server/browser artifacts into `--out` (default `target/bin-packages/`), each with `.sha256` and internal `install-manifest.json` |
| `apps-deploy.sh` | server host-native install/upgrade/status on WSL/remote Ubuntu; browser delivery fails until a publisher is configured |
| `apps-pkg-installer.sh` | real server archive builders: Linux `tar.gz` + `install-ubuntu.sh`; Windows `zip` + `install-windows.ps1` |
| `config.sh` / `doctor.sh` / `backup.sh` | operations lifecycle (`OPERATIONS_SPEC.md` §3–§5) |

Declared app types: `server,h5,pc`. Default image tag comes from
`agent.app.config.json` → `release.currentVersion`.

Flags: `--environment development|test|staging|demo|production` ·
`--profile standalone|cloud` · `--host wsl|ssh://[user@]host[:port]` ·
`--yes` · `--dry-run`. Each run appends its command, flags, and exit status
to `target/bin-evidence/evidence.log`. Run `bin/<script>.sh doctor` for the
environment self-check.

## Build and package

```bash
bin/apps-build.sh server production:standalone
bin/apps-package.sh server production:standalone --out target/bin-packages
bin/apps-build.sh pc production:cloud
bin/apps-package.sh pc production:cloud --out target/bin-packages
bin/apps-pkg-installer.sh server linux production:standalone --format tar.gz
```

Server archives contain both release binaries, secret-free config/runtime
templates, systemd units (Linux), the target installer, and a per-file SHA-256
manifest. Browser archives contain only built `dist/<profile>/<env>/` assets,
a config template, and the manifest. No topology env files or source tree ship.
The release inventory entrypoint `scripts/release-package.mjs` delegates to the
same packager before adding SBOM/release evidence.

## Host-native server install

```bash
bin/apps-package.sh server production:standalone
bin/apps-deploy.sh server install production:standalone --host ssh://root@ubuntu-host --dry-run
bin/apps-deploy.sh server status production:standalone --host ssh://root@ubuntu-host
```

Install/upgrade requires root on an Ubuntu/systemd target. It syncs the package
through shared primitives, runs the packaged installer, enables both
`sdkwork-aiot-gateway` and `sdkwork-aiot-edge`, and probes
`http://127.0.0.1:3900/healthz`. The standalone listener must match that address.
The installer copies `config.toml.example` on first install and stops with
exit 78 until all `CHANGE_ME` values and `secrets/database.secret` are supplied;
re-run install afterwards. Existing config is preserved on upgrade. No
credentials are generated or embedded.

Native rollback is deliberately unsupported: package and install the previous
version explicitly. Cloud server deployment uses `docker-deploy.sh`, not the
host-native channel. PC/H5 deployment always fails with static-root/CDN guidance
because this repository has no configured publisher; packaging is not reported
as deployment.

The Windows archive installer is a real payload installer for the console
binaries: it validates `--version`, installs under
`%ProgramFiles%\sdkwork\aiot`, preserves configured state, and starts owned
foreground processes with PID files. It does not pretend they are Windows SCM
services. No MSI/NSIS, `.deb`/`.rpm`, macOS, Android, or iOS builder is wired;
those requests fail with platform/format guidance.
