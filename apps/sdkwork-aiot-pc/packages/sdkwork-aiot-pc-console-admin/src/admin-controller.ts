import { useMemo, useSyncExternalStore } from "react";

import {
  countOverrides,
  parseHardwareToolArguments,
  summarizeBulkResult,
  validateSettingsDraft,
  type SdkworkAdminBulkResult,
  type SdkworkAdminDevice,
  type SdkworkAdminDeviceHealth,
  type SdkworkAdminDeviceSettings,
  type SdkworkAdminHardwareToolInvocation,
  type SdkworkAdminHardwareTools,
  type SdkworkAdminSettingsHistoryEntry,
} from "./admin";
import {
  createSdkworkAdminService,
  describeAdminServiceError,
  isSettingsRevisionConflict,
  DEFAULT_ADMIN_DEVICE_PAGE_SIZE,
  type GetSdkworkAdminDevicesInput,
  type SdkworkAdminService,
} from "./admin-service";

export interface SdkworkAdminControllerState {
  bulkResult?: SdkworkAdminBulkResult;
  bulkSelection: string[];
  devices: SdkworkAdminDevice[];
  devicesPage: number;
  draftErrors: Record<string, string>;
  draftOverrides: Record<string, unknown>;
  healthFilter: SdkworkAdminDeviceHealth | "all";
  hardwareToolError?: string;
  hardwareToolInvocation: SdkworkAdminHardwareToolInvocation | null;
  hardwareToolNotice?: string;
  hardwareTools: SdkworkAdminHardwareTools | null;
  hardwareToolsError?: string;
  hasMoreDevices: boolean;
  hasMoreHistory: boolean;
  historyPage: number;
  invokingHardwareTool?: string;
  history: SdkworkAdminSettingsHistoryEntry[];
  isApplyingBulk: boolean;
  isBootstrapped: boolean;
  isLoadingDevices: boolean;
  isLoadingHardwareTools: boolean;
  isLoadingHistory: boolean;
  isLoadingSettings: boolean;
  isSaving: boolean;
  lastError?: string;
  notice?: string;
  revisionConflict: boolean;
  search: string;
  selectedDeviceId: string | null;
  settings: SdkworkAdminDeviceSettings | null;
  visibleDevices: SdkworkAdminDevice[];
}

export interface SdkworkAdminController {
  applyBulkToSelection(): Promise<boolean>;
  bootstrap(input?: GetSdkworkAdminDevicesInput): Promise<SdkworkAdminControllerState>;
  clearBulkSelection(): void;
  clearOverride(settingKey: string): void;
  discardDraft(): void;
  getState(): SdkworkAdminControllerState;
  loadMoreDevices(): Promise<void>;
  loadMoreSettingsHistory(): Promise<void>;
  loadSettingsHistory(): Promise<void>;
  refreshDevices(input?: GetSdkworkAdminDevicesInput): Promise<SdkworkAdminControllerState>;
  refreshHardwareTools(): Promise<void>;
  invokeHardwareTool(toolName: string, argumentsText: string): Promise<boolean>;
  resetToDefaults(): Promise<boolean>;
  rollbackSettings(targetRevision: string): Promise<boolean>;
  save(): Promise<boolean>;
  selectDevice(deviceId: string): Promise<void>;
  service: SdkworkAdminService;
  setHealthFilter(healthFilter: SdkworkAdminDeviceHealth | "all"): void;
  setOverride(settingKey: string, value: unknown): void;
  setSearch(search: string): void;
  subscribe(listener: () => void): () => void;
  toggleBulkSelection(deviceId: string): void;
}

export interface CreateSdkworkAdminControllerOptions {
  initialState?: Partial<SdkworkAdminControllerState>;
  service?: Partial<SdkworkAdminService>;
}

const HISTORY_PAGE_SIZE = 20;

function deriveVisibleDevices(
  devices: readonly SdkworkAdminDevice[],
  healthFilter: SdkworkAdminDeviceHealth | "all",
  search: string,
): SdkworkAdminDevice[] {
  const query = search.trim().toLowerCase();
  return devices.filter((device) => {
    if (healthFilter !== "all" && device.health !== healthFilter) {
      return false;
    }
    if (!query) {
      return true;
    }
    return [device.deviceId, device.displayName, device.productId]
      .some((value) => value.toLowerCase().includes(query));
  });
}

function resolveSelectedDeviceId(
  visibleDevices: readonly SdkworkAdminDevice[],
  selectedDeviceId: string | null,
): string | null {
  if (selectedDeviceId && visibleDevices.some((device) => device.deviceId === selectedDeviceId)) {
    return selectedDeviceId;
  }
  return visibleDevices[0]?.deviceId ?? null;
}

function normalizeState(state: SdkworkAdminControllerState): SdkworkAdminControllerState {
  const visibleDevices = deriveVisibleDevices(state.devices, state.healthFilter, state.search);
  const selectedDeviceId = resolveSelectedDeviceId(visibleDevices, state.selectedDeviceId);
  return {
    ...state,
    selectedDeviceId,
    visibleDevices,
  };
}

function emptyState(): SdkworkAdminControllerState {
  return {
    bulkSelection: [],
    devices: [],
    devicesPage: 0,
    draftErrors: {},
    draftOverrides: {},
    healthFilter: "all",
    hardwareToolInvocation: null,
    hardwareTools: null,
    hasMoreDevices: false,
    hasMoreHistory: false,
    history: [],
    historyPage: 0,
    isApplyingBulk: false,
    isBootstrapped: false,
    isLoadingDevices: false,
    isLoadingHardwareTools: false,
    isLoadingHistory: false,
    isLoadingSettings: false,
    isSaving: false,
    revisionConflict: false,
    search: "",
    selectedDeviceId: null,
    settings: null,
    visibleDevices: [],
  };
}

function resetSelectionState(deviceId: string | null): Partial<SdkworkAdminControllerState> {
  return {
    bulkResult: undefined,
    draftErrors: {},
    draftOverrides: {},
    hardwareToolError: undefined,
    hardwareToolInvocation: null,
    hardwareToolNotice: undefined,
    hardwareTools: null,
    hardwareToolsError: undefined,
    hasMoreHistory: false,
    history: [],
    historyPage: 0,
    isApplyingBulk: false,
    isLoadingHardwareTools: false,
    isLoadingHistory: false,
    isLoadingSettings: deviceId !== null,
    isSaving: false,
    invokingHardwareTool: undefined,
    lastError: undefined,
    notice: undefined,
    revisionConflict: false,
    selectedDeviceId: deviceId,
    settings: null,
  };
}

export function createSdkworkAdminController(
  options: CreateSdkworkAdminControllerOptions = {},
): SdkworkAdminController {
  const service: SdkworkAdminService = options.service
    ? { ...createSdkworkAdminService(), ...options.service }
    : createSdkworkAdminService();
  const listeners = new Set<() => void>();
  let state = normalizeState({ ...emptyState(), ...options.initialState });
  const deviceRevisions = new Map<string, string>();
  let deviceRequestGeneration = 0;
  let selectionRequestGeneration = 0;
  let mutationRequestGeneration = 0;

  function emit(): void {
    listeners.forEach((listener) => listener());
  }

  function setState(
    next:
      | Partial<SdkworkAdminControllerState>
      | ((current: SdkworkAdminControllerState) => Partial<SdkworkAdminControllerState>),
  ): void {
    const partial = typeof next === "function" ? next(state) : next;
    state = normalizeState({ ...state, ...partial });
    emit();
  }

  function updateDeviceFilter(next: Partial<SdkworkAdminControllerState>): void {
    const normalized = normalizeState({ ...state, ...next });
    if (normalized.selectedDeviceId !== state.selectedDeviceId) {
      selectionRequestGeneration += 1;
      mutationRequestGeneration += 1;
      setState({ ...next, ...resetSelectionState(normalized.selectedDeviceId) });
      if (normalized.selectedDeviceId) {
        void loadSettings(normalized.selectedDeviceId);
        void loadHardwareTools(normalized.selectedDeviceId);
      }
      return;
    }
    setState(next);
  }

  function applySettings(settings: SdkworkAdminDeviceSettings): void {
    deviceRevisions.set(settings.deviceId, settings.revision);
    setState({
      draftErrors: {},
      draftOverrides: { ...settings.overrides },
      isLoadingSettings: false,
      revisionConflict: false,
      settings,
    });
  }

  async function loadHistory(deviceId: string | null, append = false): Promise<void> {
    const generation = selectionRequestGeneration;
    if (!deviceId) {
      setState({ hasMoreHistory: false, history: [], historyPage: 0, isLoadingHistory: false });
      return;
    }
    const pageNumber = append ? state.historyPage + 1 : 1;
    setState({ isLoadingHistory: true });
    try {
      const page = await service.listSettingsHistory(deviceId, {
        page: pageNumber,
        pageSize: HISTORY_PAGE_SIZE,
      });
      if (generation !== selectionRequestGeneration) {
        return;
      }
      setState({
        hasMoreHistory: page.hasMore,
        history: append ? [...state.history, ...page.items] : page.items,
        historyPage: page.page,
        isLoadingHistory: false,
      });
    } catch (error) {
      if (generation !== selectionRequestGeneration) {
        return;
      }
      setState({
        history: append ? state.history : [],
        hasMoreHistory: append ? state.hasMoreHistory : false,
        historyPage: append ? state.historyPage : 0,
        isLoadingHistory: false,
        lastError: describeAdminServiceError(error),
      });
    }
  }

  async function loadHardwareTools(deviceId: string): Promise<void> {
    const generation = selectionRequestGeneration;
    setState({
      hardwareToolError: undefined,
      hardwareToolInvocation: null,
      hardwareToolNotice: undefined,
      hardwareTools: null,
      hardwareToolsError: undefined,
      isLoadingHardwareTools: true,
    });
    try {
      const tools = await service.listHardwareTools(deviceId);
      if (generation !== selectionRequestGeneration) {
        return;
      }
      setState({ hardwareTools: tools, isLoadingHardwareTools: false });
    } catch (error) {
      if (generation !== selectionRequestGeneration) {
        return;
      }
      setState({
        hardwareTools: null,
        hardwareToolsError: describeAdminServiceError(error),
        isLoadingHardwareTools: false,
      });
    }
  }

  async function loadSettings(deviceId: string): Promise<void> {
    const generation = selectionRequestGeneration;
    const isCurrent = () => generation === selectionRequestGeneration;
    setState({ isLoadingSettings: true, lastError: undefined });
    try {
      const settings = await service.getDeviceSettings(deviceId);
      if (!isCurrent()) {
        return;
      }
      if (settings.deviceId !== deviceId) {
        setState({
          isLoadingSettings: false,
          lastError: "The loaded settings do not belong to the selected device.",
          settings: null,
        });
        return;
      }
      applySettings(settings);
      await loadHistory(deviceId);
    } catch (error) {
      if (!isCurrent()) {
        return;
      }
      setState({
        isLoadingSettings: false,
        lastError: describeAdminServiceError(error),
        settings: null,
      });
    }
  }

  return {
    async applyBulkToSelection() {
      const settings = state.settings;
      const deviceIds = [...state.bulkSelection];
      if (!settings || settings.deviceId !== state.selectedDeviceId || deviceIds.length === 0) {
        return false;
      }
      const overrides = { ...state.draftOverrides };
      const generation = ++mutationRequestGeneration;
      const isCurrent = () =>
        generation === mutationRequestGeneration
        && state.selectedDeviceId === settings.deviceId
        && state.settings?.deviceId === settings.deviceId;
      setState({
        bulkResult: undefined,
        isApplyingBulk: true,
        lastError: undefined,
        notice: undefined,
      });
      try {
        const items = [];
        for (const deviceId of deviceIds) {
          if (!isCurrent()) {
            return false;
          }
          let expectedRevision = deviceRevisions.get(deviceId);
          if (!expectedRevision) {
            const current = await service.getDeviceSettings(deviceId);
            expectedRevision = current.revision;
            deviceRevisions.set(deviceId, expectedRevision);
          }
          items.push({ deviceId, expectedRevision, overrides: { ...overrides } });
        }
        const result = await service.bulkApplySettings({ items });
        if (!isCurrent()) {
          return false;
        }
        result.items.forEach((item) => {
          if (item.revision) {
            deviceRevisions.set(item.deviceId, item.revision);
          }
        });
        setState({
          bulkResult: result,
          isApplyingBulk: false,
          notice: `批量应用完成：${summarizeBulkResult(result)}`,
        });
        if (deviceIds.includes(settings.deviceId)) {
          const refreshed = await service.getDeviceSettings(settings.deviceId);
          if (!isCurrent()) {
            return false;
          }
          applySettings(refreshed);
          await loadHistory(settings.deviceId);
        }
        return isCurrent();
      } catch (error) {
        if (!isCurrent()) {
          return false;
        }
        setState({
          isApplyingBulk: false,
          lastError: describeAdminServiceError(error),
        });
        return false;
      }
    },

    async bootstrap(input) {
      const generation = ++deviceRequestGeneration;
      setState({ isLoadingDevices: true, lastError: undefined });
      try {
        const page = await service.listDevices(input);
        if (generation !== deviceRequestGeneration) {
          return state;
        }
        const visibleDevices = deriveVisibleDevices(page.items, state.healthFilter, state.search);
        const selectedDeviceId = resolveSelectedDeviceId(visibleDevices, state.selectedDeviceId);
        const selectionChanged = selectedDeviceId !== state.selectedDeviceId;
        if (selectionChanged) {
          selectionRequestGeneration += 1;
          mutationRequestGeneration += 1;
        }
        setState({
          devices: page.items,
          devicesPage: page.page,
          hasMoreDevices: page.hasMore,
          isBootstrapped: true,
          isLoadingDevices: false,
          selectedDeviceId,
          ...(selectionChanged ? resetSelectionState(selectedDeviceId) : {}),
        });
        if (selectedDeviceId) {
          await loadSettings(selectedDeviceId);
          if (
            generation !== deviceRequestGeneration
            || state.selectedDeviceId !== selectedDeviceId
          ) {
            return state;
          }
          await loadHardwareTools(selectedDeviceId);
        }
        return state;
      } catch (error) {
        if (generation !== deviceRequestGeneration) {
          return state;
        }
        setState({
          isLoadingDevices: false,
          lastError: describeAdminServiceError(error),
        });
        throw error;
      }
    },

    clearBulkSelection() {
      setState({ bulkResult: undefined, bulkSelection: [] });
    },

    clearOverride(settingKey) {
      setState((current) => {
        const draftOverrides = { ...current.draftOverrides };
        delete draftOverrides[settingKey];
        return {
          draftErrors: current.settings
            ? validateSettingsDraft(current.settings.definitions, draftOverrides)
            : {},
          draftOverrides,
        };
      });
    },

    discardDraft() {
      setState((current) => ({
        draftErrors: {},
        draftOverrides: current.settings ? { ...current.settings.overrides } : {},
        notice: undefined,
        revisionConflict: false,
      }));
    },

    getState() {
      return state;
    },

    async loadMoreDevices() {
      if (state.isLoadingDevices || !state.hasMoreDevices) {
        return;
      }
      const generation = ++deviceRequestGeneration;
      const nextPage = state.devicesPage + 1;
      setState({ isLoadingDevices: true, lastError: undefined });
      try {
        const page = await service.listDevices({
          page: nextPage,
          pageSize: DEFAULT_ADMIN_DEVICE_PAGE_SIZE,
        });
        if (generation !== deviceRequestGeneration) {
          return;
        }
        setState((current) => ({
          devices: [...current.devices, ...page.items.filter((item) =>
            !current.devices.some((device) => device.deviceId === item.deviceId),
          )],
          devicesPage: page.page,
          hasMoreDevices: page.hasMore,
          isLoadingDevices: false,
        }));
      } catch (error) {
        if (generation === deviceRequestGeneration) {
          setState({
            isLoadingDevices: false,
            lastError: describeAdminServiceError(error),
          });
        }
      }
    },

    async loadMoreSettingsHistory() {
      if (state.isLoadingHistory || !state.hasMoreHistory) {
        return;
      }
      await loadHistory(state.selectedDeviceId, true);
    },

    async loadSettingsHistory() {
      await loadHistory(state.selectedDeviceId);
    },

    async refreshDevices(input) {
      return this.bootstrap(input);
    },

    async invokeHardwareTool(toolName, argumentsText) {
      const deviceId = state.selectedDeviceId;
      if (!deviceId) {
        return false;
      }
      const generation = selectionRequestGeneration;
      const isCurrent = () =>
        generation === selectionRequestGeneration && state.selectedDeviceId === deviceId;
      const parsed = parseHardwareToolArguments(argumentsText);
      if (!parsed.ok) {
        setState({
          hardwareToolError: parsed.error,
          hardwareToolNotice: undefined,
        });
        return false;
      }
      setState({
        hardwareToolError: undefined,
        hardwareToolNotice: undefined,
        invokingHardwareTool: toolName,
      });
      try {
        const invocation = await service.invokeHardwareTool(
          deviceId,
          toolName,
          parsed.value,
        );
        if (!isCurrent()) {
          return false;
        }
        setState({
          hardwareToolInvocation: invocation,
          hardwareToolNotice: `${toolName} 调用完成`,
          invokingHardwareTool: undefined,
        });
        return true;
      } catch (error) {
        if (!isCurrent()) {
          return false;
        }
        setState({
          hardwareToolError: describeAdminServiceError(error),
          invokingHardwareTool: undefined,
        });
        return false;
      }
    },

    async refreshHardwareTools() {
      if (state.selectedDeviceId) {
        await loadHardwareTools(state.selectedDeviceId);
      }
    },

    async resetToDefaults() {
      const deviceId = state.selectedDeviceId;
      if (!deviceId || !state.settings || state.settings.deviceId !== deviceId) {
        return false;
      }
      const generation = ++mutationRequestGeneration;
      const isCurrent = () =>
        generation === mutationRequestGeneration && state.selectedDeviceId === deviceId;
      setState({ isSaving: true, lastError: undefined, notice: undefined });
      try {
        await service.resetDeviceSettings(deviceId);
        const settings = await service.getDeviceSettings(deviceId);
        if (!isCurrent()) {
          return false;
        }
        applySettings(settings);
        await loadHistory(deviceId);
        if (!isCurrent()) {
          return false;
        }
        setState({
          isSaving: false,
          notice: `已恢复继承默认值（revision ${settings.revision}）`,
        });
        return true;
      } catch (error) {
        if (!isCurrent()) {
          return false;
        }
        setState({
          isSaving: false,
          lastError: describeAdminServiceError(error),
        });
        return false;
      }
    },

    async rollbackSettings(targetRevision) {
      const deviceId = state.selectedDeviceId;
      const settings = state.settings;
      if (!deviceId || !settings || settings.deviceId !== deviceId) {
        return false;
      }
      const generation = ++mutationRequestGeneration;
      const isCurrent = () =>
        generation === mutationRequestGeneration && state.selectedDeviceId === deviceId;
      setState({ isSaving: true, lastError: undefined, notice: undefined });
      try {
        const updated = await service.rollbackDeviceSettings(deviceId, {
          expectedRevision: settings.revision,
          targetRevision,
        });
        if (!isCurrent()) {
          return false;
        }
        applySettings(updated);
        await loadHistory(deviceId);
        if (!isCurrent()) {
          return false;
        }
        setState({
          isSaving: false,
          notice: `已回滚到 revision ${targetRevision}，并生成新 revision ${updated.revision}`,
        });
        return true;
      } catch (error) {
        if (!isCurrent()) {
          return false;
        }
        if (isSettingsRevisionConflict(error)) {
          setState({
            isSaving: false,
            lastError: "另一位管理员已保存该设备的设置，已重新载入最新 revision，请确认后再次回滚。",
            revisionConflict: true,
          });
          try {
            const latest = await service.getDeviceSettings(deviceId);
            if (!isCurrent()) {
              return false;
            }
            deviceRevisions.set(deviceId, latest.revision);
            setState({ draftErrors: {}, settings: latest });
            await loadHistory(deviceId);
          } catch {
            // Keep the conflict message; the operator can refresh manually.
          }
          return false;
        }
        setState({
          isSaving: false,
          lastError: describeAdminServiceError(error),
        });
        return false;
      }
    },

    async save() {
      const deviceId = state.selectedDeviceId;
      const settings = state.settings;
      if (!deviceId || !settings || settings.deviceId !== deviceId) {
        return false;
      }
      const draftErrors = validateSettingsDraft(settings.definitions, state.draftOverrides);
      if (Object.keys(draftErrors).length > 0) {
        setState({ draftErrors });
        return false;
      }
      const overrides = { ...state.draftOverrides };
      const generation = ++mutationRequestGeneration;
      const isCurrent = () =>
        generation === mutationRequestGeneration && state.selectedDeviceId === deviceId;
      setState({ draftErrors: {}, isSaving: true, lastError: undefined, notice: undefined });
      try {
        const updated = await service.saveDeviceSettings(
          deviceId,
          { overrides },
          settings.revision,
        );
        if (!isCurrent()) {
          return false;
        }
        applySettings(updated);
        await loadHistory(deviceId);
        if (!isCurrent()) {
          return false;
        }
        setState({
          isSaving: false,
          notice: `设置已保存并下发到设备（revision ${updated.revision}，覆盖 ${countOverrides(updated.overrides)} 项）`,
        });
        return true;
      } catch (error) {
        if (!isCurrent()) {
          return false;
        }
        if (isSettingsRevisionConflict(error)) {
          setState({
            isSaving: false,
            lastError: "另一位管理员已保存该设备的设置，已重新载入最新 revision，请确认后再次提交。",
            revisionConflict: true,
          });
          try {
            const latest = await service.getDeviceSettings(deviceId);
            if (!isCurrent()) {
              return false;
            }
            deviceRevisions.set(deviceId, latest.revision);
            setState({ draftErrors: {}, settings: latest });
            await loadHistory(deviceId);
          } catch {
            // Keep the conflict message; the operator can refresh manually.
          }
          return false;
        }
        setState({
          isSaving: false,
          lastError: describeAdminServiceError(error),
        });
        return false;
      }
    },

    async selectDevice(deviceId) {
      const generation = ++selectionRequestGeneration;
      mutationRequestGeneration += 1;
      setState(resetSelectionState(deviceId));
      await loadSettings(deviceId);
      if (generation === selectionRequestGeneration) {
        await loadHardwareTools(deviceId);
      }
    },

    service,

    setHealthFilter(healthFilter) {
      updateDeviceFilter({ healthFilter });
    },

    setOverride(settingKey, value) {
      setState((current) => {
        const draftOverrides = { ...current.draftOverrides, [settingKey]: value };
        return {
          draftErrors: current.settings
            ? validateSettingsDraft(current.settings.definitions, draftOverrides)
            : {},
          draftOverrides,
          notice: undefined,
        };
      });
    },

    setSearch(search) {
      updateDeviceFilter({ search });
    },

    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },

    toggleBulkSelection(deviceId) {
      setState((current) => ({
        bulkSelection: current.bulkSelection.includes(deviceId)
          ? current.bulkSelection.filter((id) => id !== deviceId)
          : [...current.bulkSelection, deviceId],
      }));
    },
  };
}

export function useSdkworkAdminController(
  controller?: SdkworkAdminController,
  service?: Partial<SdkworkAdminService>,
): SdkworkAdminController {
  return useMemo(
    () => controller ?? createSdkworkAdminController(service ? { service } : undefined),
    [controller, service],
  );
}

export function useSdkworkAdminControllerState(
  controller: SdkworkAdminController,
): SdkworkAdminControllerState {
  return useSyncExternalStore(
    controller.subscribe,
    controller.getState,
    controller.getState,
  );
}
