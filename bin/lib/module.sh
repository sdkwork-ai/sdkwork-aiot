#!/usr/bin/env bash
# module.sh — sdkwork-aiot canonical bin/ delegation (MODULE_BIN_SPEC.md §3).
# Every shared primitive comes from sdkwork-specs/bin/lib/sdkwork-common.sh.

SDKWORK_MODULE_ID="sdkwork-aiot"
SDKWORK_IMAGE_NAME="sdkwork-aiot-standalone"
SDKWORK_APP_TYPES="server,h5,pc"

# Operations wiring (OPERATIONS_SPEC.md): compose service carrying the health
# probe and its path; adjust to the module's compose file when it lands.
SDKWORK_PRIMARY_SERVICE="app"
SDKWORK_HEALTH_PATH="/healthz"
SDKWORK_CONFIG_ENV_SUBDIR="env"

# ----------------------------------------------------------------------------
# Container image (docker-image.sh build)
# ----------------------------------------------------------------------------
sdkwork_image_build() {
  local ref="$1" tag="$2"
  # Canonical container build: self-contained multi-stage Dockerfile at deployments/docker/Dockerfile
  # (build context = repository root). Wires MODULE_BIN_SPEC.md §4.1; the
  # shared entrypoint asserts the ${ref} image exists after this returns.
  sdkwork_local_run docker build -f "deployments/docker/Dockerfile" -t "${ref}" .
}

# ----------------------------------------------------------------------------
# Application build (apps-build.sh)
# ----------------------------------------------------------------------------
sdkwork_build_app() {
  local app_type="$1" environment="$2" profile="$3"
  case "${app_type}" in
    server)
      sdkwork_local_run cargo build --release --package sdkwork-api-aiot-standalone-gateway --package sdkwork-aiot-device-edge-runtime ;;
    pc|h5)
      sdkwork_local_run node "${SDKWORK_SPECS_ROOT}/tools/build-browser-client.mjs" \
        --root . --architecture "${app_type}" --environment "${environment}" --deployment-profile "${profile}" ;;
    *)
      sdkwork_die "${SDKWORK_BIN_E_ENV}" \
        "app type '${app_type}' is not declared (declared: ${SDKWORK_APP_TYPES})" ;;
  esac
}

# ----------------------------------------------------------------------------
# Application packaging (apps-package.sh)
# ----------------------------------------------------------------------------
sdkwork_package_app() {
  local app_type="$1" environment="$2" profile="$3" out="$4"
  sdkwork_local_run node bin/packaging/package-app.mjs \
    --app-type "${app_type}" --environment "${environment}" --profile "${profile}" --out "${out}"
}

# ----------------------------------------------------------------------------
# Native installer packaging (apps-pkg-installer.sh, MODULE_BIN_SPEC.md §4.9)
# ----------------------------------------------------------------------------
sdkwork_installer_app() {
  local app_type="$1" platform="$2" environment="$3" profile="$4" out="$5" arch="$6" format="$7"
  [[ "${app_type}" == "server" ]] || sdkwork_die "${SDKWORK_BIN_E_USAGE}" \
    "native installers are only wired for server; ${app_type} uses its browser delivery channel"
  [[ "${arch}" == "x64" ]] || sdkwork_die "${SDKWORK_BIN_E_USAGE}" \
    "server installer arch '${arch}' is not built; only x64 is declared"
  case "${platform}" in
    linux)
      [[ -z "${format}" || "${format}" == "tar.gz" ]] || sdkwork_die "${SDKWORK_BIN_E_USAGE}" \
        "Linux installer format '${format}' is not built; use --format tar.gz with install/install-ubuntu.sh (no deb/rpm builder is wired)"
      sdkwork_package_app server "${environment}" "${profile}" "${out}" ;;
    windows)
      [[ -z "${format}" || "${format}" == "zip" ]] || sdkwork_die "${SDKWORK_BIN_E_USAGE}" \
        "Windows installer format '${format}' is not built; use --format zip with install/install-windows.ps1 (no MSI/NSIS builder is wired)"
      sdkwork_local_run node bin/packaging/package-app.mjs \
        --app-type server --environment "${environment}" --profile "${profile}" --platform windows --out "${out}" ;;
    macos|android|ios)
      sdkwork_die "${SDKWORK_BIN_E_ENV}" \
        "${platform} server installers are not declared for sdkwork-aiot; build Linux/Windows x64 archives instead" ;;
    *)
      sdkwork_die "${SDKWORK_BIN_E_USAGE}" "unsupported installer platform '${platform}'" ;;
  esac
}

# ----------------------------------------------------------------------------
# Application deployment (apps-deploy.sh)
# ----------------------------------------------------------------------------
sdkwork_deploy_app() {
  local app_type="$1" action="$2" environment="$3" profile="$4" host="$5"
  case "${app_type}" in
    pc|h5)
      sdkwork_die "${SDKWORK_BIN_E_STATE}" \
        "${app_type} deployment has no configured publisher; package the browser artifact and publish it through the approved webserver static-root/CDN channel (no host-native publisher is wired)" ;;
    server) ;;
    *) sdkwork_die "${SDKWORK_BIN_E_USAGE}" "unsupported app type '${app_type}'" ;;
  esac
  [[ "${action}" != "rollback" ]] || sdkwork_die "${SDKWORK_BIN_E_STATE}" \
    "host-native rollback is not tracked; package and install the previous server version explicitly"
  if [[ "${action}" == "status" ]]; then
    sdkwork_service_status "${host}" sdkwork-aiot-gateway.service
    sdkwork_service_status "${host}" sdkwork-aiot-edge.service
    return
  fi
  [[ "${profile}" == "standalone" ]] || sdkwork_die "${SDKWORK_BIN_E_ENV}" \
    "cloud server deployment uses the container channel: bin/docker-deploy.sh install --environment ${environment} --profile cloud"
  local artifact stage remote_dir
  artifact="$(sdkwork_require_artifact "${SDKWORK_MODULE_ROOT}/target/bin-packages" \
    "sdkwork-aiot-server-linux-${environment}-${profile}.tar.gz" \
    "run bin/apps-package.sh server ${environment}:${profile} first")"
  stage="${SDKWORK_MODULE_ROOT}/target/bin-deploy-staging/$(sdkwork_utc_stamp)-$$"
  remote_dir="/opt/deploy/sdkwork-aiot/packages"
  sdkwork_local_run mkdir -p "${stage}/install"
  sdkwork_local_run cp "${artifact}" "${stage}/"
  sdkwork_local_run cp bin/packaging/install-ubuntu.sh "${stage}/install/"
  sdkwork_push_dir "${host}" "${stage}" "${remote_dir}"
  sdkwork_remote_in_dir "${host}" "${remote_dir}" \
    bash install/install-ubuntu.sh --archive "$(basename "${artifact}")" --environment "${environment}" --profile "${profile}"
  sdkwork_service_enable_now "${host}" sdkwork-aiot-gateway.service
  sdkwork_service_enable_now "${host}" sdkwork-aiot-edge.service
  sdkwork_health_probe "${host}" "http://127.0.0.1:3900${SDKWORK_HEALTH_PATH}"
}
