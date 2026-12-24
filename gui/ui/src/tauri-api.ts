// Фабрика привязок GuiApi → Tauri invoke (Task 16): общая для главного
// окна (main-tauri.ts) и окна редактора (editor-main.ts) — оба webview
// одного приложения, команды и состояние (Vault, журнал) общие.

import { invoke } from "@tauri-apps/api/core";
import type { GuiApi } from "./backend";
import type {
  ApplianceUpgradeWire,
  ApplianceInspectionWire,
  ApplianceTarget,
  BottleEditorDataWire,
  BottleImportOutcomeWire,
  BottleListRowWire,
  CheckItem,
  DaemonStatsWire,
  EventWire,
  ProfileImportOutcomeWire,
  SaveBottleArgsWire,
} from "./ipc";

/** GuiApi поверх Tauri-команд (camelCase аргументы → snake_case параметры). */
export function makeTauriGuiApi(): GuiApi {
  return {
    listBottles: () => invoke<BottleListRowWire[]>("list_bottles"),
    daemonConnect: () => invoke<void>("daemon_connect"),
    startBottle: (id) => invoke<void>("start_bottle", { id }),
    stopBottle: (id) => invoke<void>("stop_bottle", { id }),
    submitOtp: (id, requestId, code) =>
      invoke<void>("submit_otp", { id, requestId, code }),
    cancelOtp: (id, requestId) => invoke<void>("cancel_otp", { id, requestId }),
    launchRdp: (id, port) => invoke<void>("launch_rdp", { id, port }),
    stopDaemon: () => invoke<void>("stop_daemon"),
    daemonStats: () => invoke<DaemonStatsWire>("daemon_stats"),
    doctor: () => invoke<CheckItem[]>("doctor"),
    inspectAppliances: () =>
      invoke<ApplianceInspectionWire[]>("inspect_appliances"),
    upgradeAppliance: (force, target: ApplianceTarget = "Main") =>
      invoke<ApplianceUpgradeWire>("upgrade_appliance", { force, target }),
    updateCredentials: (id, username, password) =>
      invoke<void>("update_credentials", { id, username, password }),
    updateBottleCredentials: (id, args) =>
      invoke<void>("update_bottle_credentials", { id, args }),
    logEvent: (code, ctx) => invoke<void>("log_event", { code, ctx }),
    guiLogRecent: () => invoke<EventWire[]>("gui_log_recent"),
    logsDir: () => invoke<string>("logs_dir"),
    changePassword: (oldPassword, newPassword) =>
      invoke<string | null>("change_password", { oldPassword, newPassword }),
    dataDir: () => invoke<string>("data_dir"),
    getSetting: (key) => invoke<string | null>("get_setting", { key }),
    setSetting: (key, value) => invoke<void>("set_setting", { key, value }),
    applyWindowSize: (width, height) =>
      invoke<void>("apply_window_size", { width, height }),
    openEditor: (id, state) =>
      invoke<void>("open_editor", { id, bottleState: state }),
    getBottle: (id) => invoke<BottleEditorDataWire | null>("get_bottle", { id }),
    saveBottle: (args: SaveBottleArgsWire) =>
      invoke<void>("save_bottle", { args }),
    exportProfiles: (path) => invoke<number>("export_profiles", { path }),
    exportBottle: (id, path) => invoke<void>("export_bottle", { id, path }),
    importProfiles: (path, overwrite) =>
      invoke<ProfileImportOutcomeWire>("import_profiles", { path, overwrite }),
    importNewBottle: (path) => invoke<string>("import_new_bottle", { path }),
    importBottle: (id, path, overwrite) =>
      invoke<BottleImportOutcomeWire>("import_bottle", { id, path, overwrite }),
    deleteBottle: (id) => invoke<void>("delete_bottle", { id }),
  };
}
