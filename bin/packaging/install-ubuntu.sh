#!/usr/bin/env bash
# Packaged Linux host installer. Executed only on the Linux target.
set -euo pipefail

# PORTABILITY:target-linux — this script is shipped exclusively for Ubuntu/systemd hosts.
usage() {
  printf 'Usage: install-ubuntu.sh --archive <server.tar.gz> [--environment <env>] [--profile standalone|cloud] [--config-file <path>] [--dry-run]\n'
}
archive=""
environment="production"
profile="standalone"
config_file="/etc/sdkwork/aiot/config.toml"
dry_run=0
while (($#)); do
  case "$1" in
    --archive) archive="${2:?--archive requires a path}"; shift 2 ;;
    --environment) environment="${2:?--environment requires a value}"; shift 2 ;;
    --profile) profile="${2:?--profile requires a value}"; shift 2 ;;
    --config-file) config_file="${2:?--config-file requires a path}"; shift 2 ;;
    --dry-run) dry_run=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; exit 64 ;;
  esac
done
case "${environment}" in development|test|staging|demo|production) ;; *) printf 'Invalid environment: %s\n' "${environment}" >&2; exit 64 ;; esac
case "${profile}" in standalone|cloud) ;; *) printf 'Invalid profile: %s\n' "${profile}" >&2; exit 64 ;; esac
[[ -n "${archive}" && -f "${archive}" ]] || { printf 'Missing archive: %s\n' "${archive}" >&2; exit 66; }
[[ "$(id -u)" == "0" ]] || { printf 'Run as root on the Ubuntu target.\n' >&2; exit 77; }
command -v systemctl >/dev/null 2>&1 || { printf 'systemd is required.\n' >&2; exit 69; }
# PORTABILITY:target-linux
checksum="$(sha256sum "${archive}" | awk '{print $1}')"
release_dir="/opt/sdkwork/aiot/releases/${checksum}"
run() {
  if [[ "${dry_run}" == "1" ]]; then printf 'dry-run:'; printf ' %q' "$@"; printf '\n'; else "$@"; fi
}
run install -d -m 0755 "${release_dir}" /usr/lib/sdkwork/aiot/bin /etc/sdkwork/aiot/secrets /var/lib/sdkwork/aiot /var/log/sdkwork/aiot
# PORTABILITY:target-linux
run tar -xzf "${archive}" -C "${release_dir}" --no-same-owner
run install -m 0755 "${release_dir}/bin/sdkwork-api-aiot-standalone-gateway" /usr/lib/sdkwork/aiot/bin/sdkwork-api-aiot-standalone-gateway
run install -m 0755 "${release_dir}/bin/sdkwork-aiot-device-edge-runtime" /usr/lib/sdkwork/aiot/bin/sdkwork-aiot-device-edge-runtime
# PACKAGING_SPEC §5.2: prove the primary binary runs before service registration.
run /usr/lib/sdkwork/aiot/bin/sdkwork-api-aiot-standalone-gateway --version
run /usr/lib/sdkwork/aiot/bin/sdkwork-aiot-device-edge-runtime --version
if [[ ! -f "${config_file}" ]]; then
  run install -m 0640 "${release_dir}/config/config.toml.example" "${config_file}"
fi
runtime_env="/etc/sdkwork/aiot/runtime.env"
if [[ ! -f "${runtime_env}" ]]; then
  run install -m 0640 "${release_dir}/config/runtime.env.example" "${runtime_env}"
fi
if grep -q 'CHANGE_ME' "${config_file}" "${runtime_env}"; then
  printf 'Configuration %s or %s still contains CHANGE_ME placeholders. Set database, listener, Redis, and secret-file values, then re-run install.\n' "${config_file}" "${runtime_env}" >&2
  exit 78
fi
run install -m 0644 "${release_dir}/systemd/sdkwork-aiot-gateway.service" /usr/lib/systemd/system/sdkwork-aiot-gateway.service
run install -m 0644 "${release_dir}/systemd/sdkwork-aiot-edge.service" /usr/lib/systemd/system/sdkwork-aiot-edge.service
if ! getent group sdkwork >/dev/null 2>&1; then run groupadd --system sdkwork; fi # PORTABILITY:target-linux
if ! id sdkwork >/dev/null 2>&1; then run useradd --system --gid sdkwork --home-dir /var/lib/sdkwork/aiot --shell /usr/sbin/nologin sdkwork; fi # PORTABILITY:target-linux
run chown -R root:sdkwork /etc/sdkwork/aiot
run chown -R sdkwork:sdkwork /var/lib/sdkwork/aiot /var/log/sdkwork/aiot
run chmod 0750 /etc/sdkwork/aiot
run chmod 0640 "${config_file}"
managed_env="/etc/sdkwork/aiot/environment.env"
if [[ "${dry_run}" == "1" ]]; then
  printf 'dry-run: write %s (environment=%s profile=%s)\n' "${managed_env}" "${environment}" "${profile}"
else
  printf 'SDKWORK_AIOT_ENVIRONMENT=%s\nSDKWORK_ENVIRONMENT=%s\nSDKWORK_AIOT_DEPLOYMENT_PROFILE=%s\nSDKWORK_AIOT_PROFILE_ID=%s.%s\nSDKWORK_AIOT_CONFIG_FILE=%s\nSDKWORK_AIOT_APPLICATION_PUBLIC_INGRESS_BIND=127.0.0.1:3900\n' \
    "${environment}" "${environment}" "${profile}" "${profile}" "${environment}" "${config_file}" > "${managed_env}.tmp"
  chmod 0640 "${managed_env}.tmp"
  mv "${managed_env}.tmp" "${managed_env}"
fi
run systemctl daemon-reload
run systemctl enable sdkwork-aiot-gateway.service sdkwork-aiot-edge.service
run systemctl restart sdkwork-aiot-gateway.service sdkwork-aiot-edge.service
run systemctl is-active sdkwork-aiot-gateway.service
run systemctl is-active sdkwork-aiot-edge.service
printf 'Installed SDKWork AIoT %s.%s from %s\n' "${profile}" "${environment}" "${checksum}"
