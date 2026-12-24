// Демо-мосты для разработки UI без демона и Tauri (`index.html?demo=1`
// в vite dev/build). Мост GuiApi (0.3): список из «БД», старт/стоп
// меняют in-memory состояние и присылают push-события, как живой демон.
// `?demo=down` — режим «демон не запущен» (кнопки погашены, панель
// предлагает запуск). В проде не используется: main.ts выбирает его
// только по query-параметру.

import {
  handleDaemonEvent,
  mountApp,
  setDaemonApi,
  setRevealInDir,
  switchScreen,
} from "./app";
import { dispatchBottlesChanged, setGuiApi } from "./backend";
import { mountEditor, setEditorHost } from "./editor";
import type {
  BottleEditorDataWire,
  ApplianceInspectionWire,
  ApplianceTarget,
  BottleListRowWire,
  CheckItem,
  DaemonStatsWire,
  SaveBottleArgsWire,
} from "./ipc";
import { setBottleInvoker } from "./ipc";
import type { BottleOutput } from "./ipc";

const reply = (stdout: object, code = 0): BottleOutput => ({
  stdout: JSON.stringify(stdout),
  code,
});

/** Мастер-пароль демо-хранилища (диалог настроек принимает только его). */
const DEMO_PASSWORD = "demo";

/** In-memory «meta» демо-хранилища (ui.* настройки окна). */
const DEMO_SETTINGS = new Map<string, string>();

/** Профили демо-«БД»: Linux-бутылки WireGuard и OpenVPN. */
const PROFILES: BottleListRowWire[] = [
  {
    id: "office-a",
    name: "Офис А (WireGuard)",
    kind: "env",
    protocol: "wireguard",
    has_credentials: false,
  },
  {
    id: "office-b",
    name: "Офис Б (OpenVPN)",
    kind: "env",
    protocol: "openvpn",
    has_credentials: true,
  },
  {
    id: "corp-test",
    name: "Тестовый контур",
    kind: "env",
    protocol: "openvpn",
    has_credentials: false,
  },
];

interface DemoRuntime {
  state: string;
  detail: string | null;
  socks5: number | null;
  forwards: { port: number; target: string }[];
}

/** Рантайм демо: office-a поднята, corp-test деградировала. */
const runtime = new Map<string, DemoRuntime>([
  [
    "office-a",
    {
      state: "up",
      detail: null,
      socks5: 55123,
      forwards: [{ port: 13389, target: "10.20.30.15:3389" }],
    },
  ],
  ["office-b", { state: "stopped", detail: null, socks5: null, forwards: [] }],
  [
    "corp-test",
    {
      state: "degraded",
      detail: "handshake не проходит 94 с",
      socks5: 55201,
      forwards: [],
    },
  ],
]);

/** Данные редактора для демо-бутылок (getBottle в overlay-режиме). */
const DEMO_EDITOR = new Map<string, BottleEditorDataWire>([
  [
    "office-a",
    {
      profile: {
        id: "office-a",
        name: "Офис А (WireGuard)",
        kind: "env",
        vpn: { protocol: "wireguard", config: "wg-office-a.conf" },
        expose: {
          socks5: 55123,
          forwards: [{ listen: 13389, target: "10.20.30.15:3389" }],
          dns: "10.20.30.1",
          launch: "mstsc /v:127.0.0.1:{forward}",
        },
      },
      has_credentials: false,
      vpn_username: null,
      has_config: true,
      has_rdp_credentials: true,
      rdp_username: "DEMO\\ivan.petrov",
      config_text: "[Interface]\nAddress = 10.20.30.2/32\nPrivateKey = AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\n\n[Peer]\nPublicKey = BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=\nEndpoint = vpn.example.com:51820\nAllowedIPs = 10.20.30.0/24\n",
    },
  ],
  [
    "office-b",
    {
      profile: {
        id: "office-b",
        name: "Офис Б (OpenVPN)",
        kind: "env",
        vpn: { protocol: "openvpn", config: "office-b.ovpn" },
        expose: { socks5: 0, forwards: [], dns: null, launch: null },
      },
      has_credentials: true,
      vpn_username: "demo-vpn-user",
      has_config: true,
      has_rdp_credentials: false,
      rdp_username: null,
      config_text: "client\ndev tun\nproto udp\nremote vpn-b.example.com 1194\nauth-user-pass\n",
    },
  ],
  [
    "corp-test",
    {
      profile: {
        id: "corp-test",
        name: "Тестовый контур",
        kind: "env",
        vpn: { protocol: "openvpn", config: "corp-test.ovpn" },
        expose: { socks5: 0, forwards: [], dns: null, launch: null },
      },
      has_credentials: false,
      vpn_username: null,
      has_config: true,
      has_rdp_credentials: false,
      rdp_username: null,
      config_text: "client\ndev tun\nproto udp\nremote vpn-test.example.com 1194\n",
    },
  ],
]);

/** Демон «жив» в демо (режим down переводит в false). */
let daemonAlive = true;

function pushState(id: string): void {
  const live = runtime.get(id);
  if (live === undefined) {
    return;
  }
  handleDaemonEvent({
    StateChanged: {
      id,
      state: live.state,
      detail: live.detail,
      socks5: live.socks5,
      forwards: live.forwards,
    },
  });
}

function pushLog(event: string, desc: string): void {
  handleDaemonEvent({
    Log: {
      ts: new Date().toISOString(),
      level: "info",
      src: "daemon",
      event,
      desc,
      ctx: {},
    },
  });
}

const STATS: DaemonStatsWire = {
  pid: 4242,
  version: "0.3.0-demo",
  started_at: new Date(Date.now() - 3_600_000).toISOString(),
  active_bottles: 2,
  total_profiles: PROFILES.length,
  mem_bytes: 48 * 1024 * 1024,
  cpu_pct: 1.7,
  wsl_state: "running",
  appliance_version: "0.3.0",
};

const DOCTOR_ITEMS: CheckItem[] = [
  { code: "daemon.alive", status: "Ok", detail: "демон pogrebok-daemon отвечает (v0.3.0-demo)" },
  { code: "wsl.appliance", status: "Ok", detail: "апплайенс Погребка импортирован, rootfs актуален" },
  { code: "wsl.running", status: "Ok", detail: "виртуальная машина запущена" },
  { code: "agent.ping", status: "Ok", detail: "bottle-agent внутри VM отвечает за 12 мс" },
  { code: "ports.conflict", status: "Warn", detail: "порт 13389 занят двумя профилями — при старте обоих будет конфликт" },
  { code: "store.profiles", status: "Ok", detail: "3 профиля в БД, битых записей нет" },
];

let demoUpgradeMode = false;
const demoCompatibleTargets = new Set<ApplianceTarget>();

function demoInspections(): ApplianceInspectionWire[] {
  return (["Main", "Ngate"] as ApplianceTarget[]).map((target) => {
    const compatible = !demoUpgradeMode || demoCompatibleTargets.has(target);
    return {
      target,
      status: compatible ? "Compatible" : "Outdated",
      current_version: compatible ? "1.0.2-demo" : "1.0.0-demo",
      required_version: "1.0.2-demo",
      detail: null,
    };
  });
}

/** Подключает демо-мосты и монтирует приложение (точка входа ?demo=1). */
export function mountDemo(down: boolean, view?: string | null): void {
  daemonAlive = !down;
  demoUpgradeMode = view === "upgrade";
  demoCompatibleTargets.clear();

  setGuiApi({
    listBottles: async () => PROFILES.map((row) => ({ ...row })),
    daemonConnect: async () => {
      if (!daemonAlive) {
        throw new Error("не удалось подключиться к демону — запущен ли pogrebok-daemon?");
      }
      // Как живой демон после SyncProfiles: полная картина состояний.
      for (const id of runtime.keys()) {
        pushState(id);
      }
      pushLog("profiles.synced", "профили синхронизированы: 4 шт");
    },
    startBottle: async (id) => {
      const live = runtime.get(id);
      if (live === undefined) {
        throw new Error(`бутылка не найдена: ${id}`);
      }
      live.state = "starting";
      live.detail = null;
      pushState(id);
      pushLog("bottle.starting", `бутылка ${id} поднимается`);
      window.setTimeout(() => {
        live.state = "up";
        live.socks5 = live.socks5 ?? 55000 + Math.floor(Math.random() * 900);
        pushState(id);
        pushLog("bottle.up", `бутылка ${id} работает`);
      }, 900);
    },
    submitOtp: async (id, requestId) => {
      handleDaemonEvent({ OtpResolved: { id, request_id: requestId } });
    },
    cancelOtp: async (id, requestId) => {
      handleDaemonEvent({ OtpResolved: { id, request_id: requestId } });
    },
    stopBottle: async (id) => {
      const live = runtime.get(id);
      if (live === undefined) {
        throw new Error(`бутылка не найдена: ${id}`);
      }
      live.state = "stopping";
      pushState(id);
      window.setTimeout(() => {
        live.state = "stopped";
        live.detail = null;
        live.socks5 = null;
        live.forwards = [];
        pushState(id);
        pushLog("bottle.stopped", `бутылка ${id} остановлена`);
      }, 700);
    },
    launchRdp: async (id, port) => {
      pushLog("rdp.launch", `демо: RDP ${id} на 127.0.0.1:${port}`);
    },
    stopDaemon: async () => {
      daemonAlive = false;
      for (const live of runtime.values()) {
        live.state = "stopped";
        live.socks5 = null;
        live.forwards = [];
      }
      pushLog("daemon.shutdown", "демон завершил работу по команде GUI");
    },
    daemonStats: async () => {
      if (!daemonAlive) {
        throw new Error("не удалось подключиться к демону — запущен ли pogrebok-daemon?");
      }
      return { ...STATS };
    },
    doctor: async () => DOCTOR_ITEMS.map((item) => ({ ...item })),
    inspectAppliances: async () => demoInspections(),
    upgradeAppliance: async (_force, target = "Main") => {
      await new Promise((resolve) => window.setTimeout(resolve, 1400));
      demoCompatibleTargets.add(target);
      return { previous: "1.0.0-demo", current: "1.0.2-demo" };
    },
    updateCredentials: async (id) => {
      const profile = PROFILES.find((row) => row.id === id);
      if (profile === undefined) {
        throw new Error(`бутылка не найдена: ${id}`);
      }
      profile.has_credentials = true;
      const data = DEMO_EDITOR.get(id);
      if (data !== undefined) {
        data.has_credentials = true;
      }
    },
    updateBottleCredentials: async (id, args) => {
      const profile = PROFILES.find((row) => row.id === id);
      const data = DEMO_EDITOR.get(id);
      if (profile === undefined || data === undefined) {
        throw new Error(`бутылка не найдена: ${id}`);
      }
      profile.has_credentials = args.save_vpn_credentials;
      data.has_credentials = args.save_vpn_credentials;
      data.vpn_username = args.save_vpn_credentials ? args.vpn_username : null;
      data.has_rdp_credentials = args.save_rdp_credentials;
      data.rdp_username = args.save_rdp_credentials ? args.rdp_username : null;
    },
    logEvent: async () => {},
    guiLogRecent: async () => [
      {
        ts: new Date(Date.now() - 50_000).toISOString(),
        level: "info",
        src: "gui",
        event: "db.unlocked",
        desc: "Хранилище разблокировано",
        ctx: {},
      },
      {
        ts: new Date(Date.now() - 40_000).toISOString(),
        level: "info",
        src: "gui",
        event: "bottle.start.requested",
        desc: "Пользователь запустил бутылку office-a",
        ctx: { id: "office-a" },
      },
      {
        ts: new Date(Date.now() - 30_000).toISOString(),
        level: "warn",
        src: "gui",
        event: "daemon.disconnected",
        desc: "Потеряно соединение с демоном, переподключение…",
        ctx: {},
      },
    ],
    logsDir: async () => "/tmp/pogrebok-logs-demo",
    // Настройки в демо: пароль «demo», хранилище ui.* — в памяти.
    changePassword: async (oldPassword) =>
      oldPassword === DEMO_PASSWORD ? null : "wrong_password",
    dataDir: async () => "/tmp/pogrebok-data-demo",
    getSetting: async (key) => DEMO_SETTINGS.get(key) ?? null,
    setSetting: async (key, value) => {
      DEMO_SETTINGS.set(key, value);
    },
    applyWindowSize: async () => {},
    // Редактор в демо — overlay поверх главного (нет Tauri): та же
    // форма editor.ts, но окно ОС заменяет затемнённая подложка.
    openEditor: async (id, state) => {
      const overlay = document.createElement("div");
      overlay.className = "editor-overlay";
      const panel = document.createElement("div");
      panel.className = "editor-panel";
      overlay.append(panel);
      document.body.append(overlay);
      setEditorHost({
        context: async () => ({ id, state }),
        pickConfig: async () => "C:\\vpn\\demo-config.conf",
        close: () => {
          overlay.remove();
        },
      });
      await mountEditor(panel);
    },
    getBottle: async (id) => DEMO_EDITOR.get(id) ?? null,
    saveBottle: async (args: SaveBottleArgsWire) => {
      const existing = PROFILES.find((row) => row.id === args.id);
      if (!args.is_edit && existing !== undefined) {
        throw new Error(
          `бутылка с id «${args.id}» уже существует — выберите другой id`,
        );
      }
      if (args.is_edit && existing === undefined) {
        throw new Error(`бутылка не найдена: ${args.id}`);
      }
      const hasCreds =
        (existing?.has_credentials ?? false) || args.save_credentials;
      const row: BottleListRowWire = {
        id: args.id,
        name: args.name,
        kind: args.kind,
        protocol: args.kind === "env" ? (args.protocol ?? "wireguard") : null,
        has_credentials: hasCreds,
      };
      if (existing === undefined) {
        PROFILES.push(row);
        runtime.set(args.id, {
          state: "stopped",
          detail: null,
          socks5: null,
          forwards: [],
        });
      } else {
        Object.assign(existing, row);
      }
      DEMO_EDITOR.set(args.id, {
        profile: {
          id: args.id,
          name: args.name,
          kind: args.kind,
          vpn:
            args.kind === "env"
              ? {
                  protocol: args.protocol ?? "wireguard",
                  config: args.config_path ?? `${args.id}.conf`,
                  otp: args.otp === true,
                }
              : {
                  client: args.client ?? "",
                  args: args.args,
                  endpoints: args.endpoints ?? [],
                  interface: args.interface,
                },
          expose: {
            socks5: args.socks5,
            forwards: args.forwards.map((target) => ({ listen: 0, target })),
            dns: args.dns ?? null,
            launch: args.launch ?? null,
          },
        },
        has_credentials: hasCreds,
        vpn_username: args.save_credentials
          ? (args.username ?? null)
          : (DEMO_EDITOR.get(args.id)?.vpn_username ?? null),
        has_config: args.kind === "env",
        has_rdp_credentials: args.save_rdp_credentials,
        rdp_username: args.save_rdp_credentials ? (args.rdp_username ?? null) : null,
        config_text: args.kind === "env" ? (args.config_text ?? null) : null,
      });
      dispatchBottlesChanged({
        action: args.is_edit ? "updated" : "created",
        id: args.id,
      });
    },
    exportProfiles: async () => PROFILES.length,
    exportBottle: async () => {},
    importProfiles: async () => ({
      created: 0,
      updated: 0,
      requires_confirmation: false,
      conflicts: [],
    }),
    importNewBottle: async () => "demo-imported",
    importBottle: async () => ({
      kind: "config",
      updated: 1,
      requires_confirmation: false,
      description: "текстовый VPN-конфиг",
    }),
    deleteBottle: async (id) => {
      const index = PROFILES.findIndex((row) => row.id === id);
      if (index === -1) {
        throw new Error(`бутылка не найдена: ${id}`);
      }
      PROFILES.splice(index, 1);
      DEMO_EDITOR.delete(id);
      runtime.delete(id);
      dispatchBottlesChanged({ action: "deleted", id });
    },
  });

  // CLI-мост нужен только экспорту журналов; doctor/upgrade идут через GuiApi.
  setBottleInvoker(async (args) => {
    const [cmd] = args[0] === "--json" ? args.slice(1) : args;
    if (cmd === "doctor") {
      return reply({ DoctorReport: { items: DOCTOR_ITEMS } });
    }
    if (cmd === "logs") {
      return reply({ Path: "/tmp/pogrebok-logs-demo.zip" });
    }
    if (cmd === "upgrade") {
      return reply({ Upgraded: { previous: "0.2.0", current: "0.3.0-demo" } });
    }
    return reply({ Done: { warning: null } });
  });

  setDaemonApi({
    start: async () => {
      daemonAlive = true;
    },
    status: async () => ({
      running: daemonAlive,
      log_tail:
        "2026-10-22T16:02:14Z INFO  pogrebok-daemon: слушаю named pipe \\\\.\\pipe\\bottle\n" +
        "2026-10-22T16:02:15Z INFO  pogrebok-daemon: апплайенс Погребка найден, версия 0.3.0\n" +
        "2026-10-22T16:02:15Z INFO  pogrebok-daemon: GUI подключился, профили синхронизированы: 4",
    }),
  });
  setRevealInDir(async () => {});
  // tray в демо не подключён (нет Tauri); действия идут через окно.
  mountApp();
  // ?view=create|doctor — сразу открыть нужный экран (скриншоты, Manual QA).
  if (view === "create" || view === "doctor") {
    switchScreen(view);
  }
}
