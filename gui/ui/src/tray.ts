// Tray-мост: левый клик показывает окно в Rust, правый открывает системное
// меню. Здесь формируются пункты бутылок и маршрутизируются действия меню.

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { BottleRow } from "./list";
import { stateLabel } from "./list";
import type { BottleAction } from "./list";

/** Запись для tray-меню (контракт Rust-команды update_tray). */
export interface TrayEntry {
  id: string;
  label: string;
  running: boolean;
  /** Актуальный loopback-порт RDP; null, если подключение недоступно. */
  rdp_port: number | null;
}

/** Формирует подписи: «id — имя (состояние)»; running = up. */
export function buildTrayEntries(rows: BottleRow[]): TrayEntry[] {
  return rows.map((row) => {
    const forward = row.forwards[0];
    const running = row.state === "up" || row.state === "degraded";
    return {
      id: row.id,
      label: `${row.id} — ${row.name === "" ? "(без имени)" : row.name} (${stateLabel(row.state, row.reason)})`,
      running: row.state === "up",
      rdp_port: running && forward !== undefined ? forward.port : null,
    };
  });
}

/** Ивент от Rust-меню (serde tag=kind, snake_case). */
export type TrayEvent =
  | { kind: "show" }
  | { kind: "start"; id: string }
  | { kind: "stop"; id: string }
  | { kind: "rdp"; id: string; port: number }
  | { kind: "refresh" }
  | { kind: "doctor" }
  | { kind: "daemon_start" }
  | { kind: "daemon_stop" }
  | { kind: "open_logs" }
  | { kind: "more" }
  | { kind: "exit" };

export interface TrayHandlers {
  onBottleAction: (id: string, action: BottleAction) => void;
  onRdp?: (id: string, port: number) => void;
  onRefresh?: () => void;
  onDoctor?: () => void;
  onDaemonStart?: () => void;
  onDaemonStop?: () => void;
  onOpenLogs?: () => void;
}

/** Маршрутизация ивента меню в те же действия, что использует главное окно. */
export function handleTrayEvent(event: TrayEvent, handlers: TrayHandlers): void {
  switch (event.kind) {
    case "start":
    case "stop":
      handlers.onBottleAction(event.id, event.kind);
      break;
    case "rdp":
      handlers.onRdp?.(event.id, event.port);
      break;
    case "refresh":
      handlers.onRefresh?.();
      break;
    case "doctor":
      handlers.onDoctor?.();
      break;
    case "daemon_start":
      handlers.onDaemonStart?.();
      break;
    case "daemon_stop":
      handlers.onDaemonStop?.();
      break;
    case "open_logs":
      handlers.onOpenLogs?.();
      break;
    default:
      // show/more/exit обрабатываются Rust или отдельной подпиской выхода.
      break;
  }
}

/** Подключает обновление меню после каждого refresh и подписку на действия. */
export function attachTray(deps: TrayHandlers & {
  update: (entries: TrayEntry[]) => Promise<void>;
  subscribe: (handler: (event: TrayEvent) => void) => Promise<() => void>;
}): (rows: BottleRow[]) => void {
  const notify = (rows: BottleRow[]): void => {
    void deps.update(buildTrayEntries(rows));
  };
  void deps.subscribe((event) => {
    handleTrayEvent(event, deps);
  });
  return notify;
}

/** Продакшн-подключение (main-tauri.ts): invoke + listen. */
export function initTray(handlers: TrayHandlers): (rows: BottleRow[]) => void {
  return attachTray({
    ...handlers,
    update: async (entries) => {
      await invoke("update_tray", { entries });
    },
    subscribe: async (handler) => {
      const unlisten = await listen<TrayEvent>("tray-action", (event) => {
        handler(event.payload);
      });
      return unlisten;
    },
  });
}
