// Тесты tray-модуля (M4 Task 5): подписи пунктов из строк таблицы,
// dispatch действий меню (старт/стоп/show/more).

import { describe, expect, it } from "vitest";
import { buildTrayEntries, handleTrayEvent } from "./tray";
import type { BottleRow } from "./list";

const row = (over: Partial<BottleRow>): BottleRow => ({
  id: "office-a",
  name: "Офис А",
  kind: "env",
  protocol: "wireguard",
  hasCredentials: false,
  state: "up",
  socks5: null,
  forwards: [],
  ...over,
});

describe("buildTrayEntries", () => {
  it("подпись: id — имя (состояние); running только для up", () => {
    const entries = buildTrayEntries([
      row({ id: "a", name: "Офис А", state: "up" }),
      row({ id: "b", name: "Корп", state: "stopped" }),
      row({ id: "c", name: "", state: "degraded" }),
    ]);
    expect(entries[0]).toEqual({
      id: "a",
      label: "a — Офис А (работает)",
      running: true,
      rdp_port: null,
    });
    expect(entries[1]?.running).toBe(false);
    expect(entries[1]?.label).toBe("b — Корп (остановлена)");
    expect(entries[2]?.label).toBe("c — (без имени) (деградация)");
  });

  it("RDP попадает в меню только при работающей бутылке с пробросом", () => {
    const entries = buildTrayEntries([
      row({ id: "a", state: "up", forwards: [{ port: 13389, target: "10.0.0.2:3389" }] }),
      row({ id: "b", state: "stopped", forwards: [{ port: 23389, target: "10.0.0.3:3389" }] }),
      row({ id: "c", state: "degraded", forwards: [{ port: 33389, target: "10.0.0.4:3389" }] }),
    ]);
    expect(entries.map((entry) => entry.rdp_port)).toEqual([13389, null, 33389]);
  });

  it("пустой список — пустой набор записей", () => {
    expect(buildTrayEntries([])).toEqual([]);
  });
});

describe("handleTrayEvent", () => {
  it("старт/стоп маршрутизируются в действие бутылки", () => {
    const actions: { id: string; action: string }[] = [];
    handleTrayEvent({ kind: "start", id: "a" }, {
      onBottleAction: (id, action) => actions.push({ id, action }),
    });
    handleTrayEvent({ kind: "stop", id: "b" }, {
      onBottleAction: (id, action) => actions.push({ id, action }),
    });
    expect(actions).toEqual([
      { id: "a", action: "start" },
      { id: "b", action: "stop" },
    ]);
  });

  it("RDP и общие действия маршрутизируются в свои обработчики", () => {
    const calls: string[] = [];
    const handlers = {
      onBottleAction: () => undefined,
      onRdp: (id: string, port: number) => calls.push(`rdp:${id}:${port}`),
      onRefresh: () => calls.push("refresh"),
      onDoctor: () => calls.push("doctor"),
      onDaemonStart: () => calls.push("daemon-start"),
      onDaemonStop: () => calls.push("daemon-stop"),
      onOpenLogs: () => calls.push("logs"),
    };
    handleTrayEvent({ kind: "rdp", id: "a", port: 13389 }, handlers);
    handleTrayEvent({ kind: "refresh" }, handlers);
    handleTrayEvent({ kind: "doctor" }, handlers);
    handleTrayEvent({ kind: "daemon_start" }, handlers);
    handleTrayEvent({ kind: "daemon_stop" }, handlers);
    handleTrayEvent({ kind: "open_logs" }, handlers);
    expect(calls).toEqual([
      "rdp:a:13389",
      "refresh",
      "doctor",
      "daemon-start",
      "daemon-stop",
      "logs",
    ]);
  });

  it("more/прочее не трогают бутылки", () => {
    const calls: unknown[] = [];
    handleTrayEvent({ kind: "more" }, {
      onBottleAction: () => calls.push("called"),
    });
    expect(calls).toEqual([]);
  });
});
