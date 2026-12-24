// Тесты каркаса приложения 0.3: список из БД работает без демона,
// статусы — push-события + watchdog,
// командная панель (запуск/остановка демона, консоль), диалог
// «Логин и пароль». Мост GuiApi подменяется заглушкой (setGuiApi);
// модули перезагружаются в каждом тесте — состояние каркаса чистое.

import { afterEach, describe, expect, it, vi } from "vitest";
import type { GuiApi } from "./backend";
import type {
  ApplianceInspectionWire,
  ApplianceTarget,
  ApplianceUpdateStatus,
  BottleEditorDataWire,
  BottleListRowWire,
  DaemonStatsWire,
} from "./ipc";

const ROWS: BottleListRowWire[] = [
  {
    id: "office-a",
    name: "Офис А",
    kind: "env",
    protocol: "wireguard",
    has_credentials: false,
  },
  {
    id: "office-b",
    name: "Офис Б",
    kind: "env",
    protocol: "openvpn",
    has_credentials: true,
  },
];

const STATS: DaemonStatsWire = {
  pid: 4242,
  version: "0.3.0-test",
  started_at: "2026-10-22T10:00:00Z",
  active_bottles: 0,
  total_profiles: ROWS.length,
  mem_bytes: 1024,
  cpu_pct: 0,
  wsl_state: "running",
  appliance_version: "0.3.0",
};

const DAEMON_DOWN = "не удалось подключиться к демону — запущен ли pogrebok-daemon?";

function applianceInspection(
  target: ApplianceTarget,
  status: ApplianceUpdateStatus,
  detail: string | null = null,
): ApplianceInspectionWire {
  return {
    target,
    status,
    current_version: status === "NotInstalled" || status === "Incompatible" ? null : "1.0.0",
    required_version: status === "NotInstalled" ? null : "1.0.1",
    detail,
  };
}

function compatibleAppliances(): ApplianceInspectionWire[] {
  return [
    applianceInspection("Main", "Compatible"),
    applianceInspection("Ngate", "Compatible"),
  ];
}

function outdatedMain(): ApplianceInspectionWire[] {
  return [
    applianceInspection("Main", "Incompatible"),
    applianceInspection("Ngate", "Compatible"),
  ];
}

const HTML = `
<main id="app">
  <header id="app-header">
    <nav id="tabs">
      <button class="tab active" data-screen="env">Бутылки · 0</button>
      <button class="tab" data-screen="doctor">Диагностика</button>
    </nav>
    <button id="create-open" type="button">+ Создать бутылку</button>
    <button id="import-bottle-open" type="button">Импорт бутылки</button>
    <button id="settings-open" type="button">Настройки</button>
  </header>
  <section id="screen-bottles" class="screen screen-grid">
    <div id="bottle-grid"></div>
    <p id="grid-empty" hidden></p>
  </section>
  <section id="screen-doctor" class="screen" hidden>
    <p id="doctor-summary"></p>
    <button id="doctor-refresh" type="button">Проверить снова</button>
    <button id="appliance-upgrade" type="button">Обновить аплаенс</button>
    <button id="appliance-reset" type="button">Сбросить аплаенс</button>
    <div id="stats-cards"></div>
    <div id="console">
      <div class="chips" id="chips-src"></div>
      <div class="chips" id="chips-level"></div>
      <div class="chips" id="chips-cat"></div>
      <input id="console-search" />
      <button id="console-pause" type="button">Пауза</button>
      <div id="console-list"></div>
      <button id="logs-export" type="button">Собрать логи (ZIP)</button>
      <button id="logs-open-dir" type="button">Открыть папку логов</button>
      <span id="console-count"></span>
    </div>
    <div id="doctor-list"></div>
    <p id="logs-path" hidden></p>
  </section>
  <footer id="cmdbar">
    <span id="cmd-status"></span>
    <button id="cmd-daemon-start" type="button" hidden>Запустить демона</button>
    <button id="cmd-daemon-stop" type="button" hidden>Остановить демона</button>
    <button id="cmd-console" type="button">Консоль</button>
    <span class="spacer"></span>
    <span id="cmd-updated"></span>
  </footer>
  <div id="toast" hidden></div>
  <dialog id="settings-dialog">
    <form id="settings-form">
      <button type="button" id="settings-password-toggle" aria-expanded="false">Сменить пароль от погребка</button>
      <div id="settings-password-fields" hidden>
        <input id="settings-old" type="password" />
        <input id="settings-new" type="password" />
        <input id="settings-new2" type="password" />
        <p id="settings-error" hidden></p>
        <button type="submit" id="settings-submit">Сохранить новый пароль</button>
        <button type="button" id="settings-password-cancel">Отмена</button>
      </div>
      <button type="button" id="settings-data-dir"></button>
      <button type="button" id="settings-profiles-export">Экспорт профиля погребка</button>
      <button type="button" id="settings-profiles-import">Импорт профиля погребка</button>
      <button type="button" id="settings-close">Закрыть</button>
    </form>
  </dialog>
  <dialog id="creds-dialog">
    <form id="creds-form">
      <span id="creds-bottle-id"></span>
      <section id="creds-vpn-section" class="creds-section">
        <input id="creds-username" />
        <input id="creds-password" type="password" />
        <p id="creds-vpn-password-hint" hidden></p>
      </section>
      <section class="creds-section">
        <input id="creds-rdp-save" type="checkbox" />
        <input id="creds-rdp-username" />
        <input id="creds-rdp-password" type="password" />
        <p id="creds-rdp-password-hint" hidden></p>
      </section>
      <p id="creds-error" hidden></p>
      <button type="submit" id="creds-submit">Сохранить</button>
      <button type="button" id="creds-cancel">Отмена</button>
    </form>
  </dialog>
  <dialog id="otp-dialog">
    <form id="otp-form">
      <span id="otp-bottle-id"></span>
      <p id="otp-prompt"></p>
      <input id="otp-code" type="password" />
      <p id="otp-error" hidden></p>
      <button type="submit" id="otp-submit">Передать код</button>
      <button type="button" id="otp-cancel">Отменить подключение</button>
    </form>
  </dialog>
  <dialog id="appliance-progress-dialog" aria-labelledby="appliance-progress-title">
    <h2 id="appliance-progress-title">Обновление апплайенсов</h2>
    <p id="appliance-progress-stage"></p>
    <strong id="appliance-progress-value">0%</strong>
    <progress id="appliance-progress-bar" max="100" value="0"></progress>
    <ol id="appliance-progress-targets"></ol>
    <p id="appliance-progress-note"></p>
    <p id="appliance-progress-error" hidden></p>
    <button id="appliance-progress-retry" type="button" hidden>Повторить</button>
    <button id="appliance-progress-close" type="button" hidden>Закрыть</button>
  </dialog>
</main>`;

function editorData(id: string): BottleEditorDataWire {
  const protocol = id === "office-a" ? "wireguard" as const : "openvpn" as const;
  return {
    profile: {
      id,
      name: id,
      kind: "env",
      vpn: { protocol, config: `${id}.conf` },
      expose: { socks5: 0, forwards: [], dns: null, launch: null },
    },
    has_credentials: protocol === "openvpn",
    vpn_username: protocol === "openvpn" ? "stored-vpn-user" : null,
    has_config: true,
    config_text: null,
    has_rdp_credentials: false,
    rdp_username: null,
  };
}

/** Заглушка GuiApi: каждый метод — vi.fn с рабочим дефолтом. */
function makeGuiApi(overrides: Partial<GuiApi> = {}): GuiApi {
  return {
    listBottles: vi.fn(async () => ROWS.map((row) => ({ ...row }))),
    daemonConnect: vi.fn(async () => {}),
    startBottle: vi.fn(async () => {}),
    stopBottle: vi.fn(async () => {}),
    submitOtp: vi.fn(async () => {}),
    cancelOtp: vi.fn(async () => {}),
    launchRdp: vi.fn(async () => {}),
    stopDaemon: vi.fn(async () => {}),
    daemonStats: vi.fn(async () => ({ ...STATS })),
    doctor: vi.fn(async () => []),
    inspectAppliances: vi.fn(async () => [
      applianceInspection("Main", "Compatible"),
      applianceInspection("Ngate", "NotInstalled"),
    ]),
    upgradeAppliance: vi.fn(async () => ({ previous: "4", current: "5" })),
    guiLogRecent: vi.fn(async () => []),
    logsDir: vi.fn(async () => "/tmp/pogrebok-logs"),
    changePassword: vi.fn(async () => null),
    dataDir: vi.fn(async () => "/tmp/pogrebok-data"),
    getSetting: vi.fn(async () => null),
    setSetting: vi.fn(async () => {}),
    applyWindowSize: vi.fn(async () => {}),
    updateCredentials: vi.fn(async () => {}),
    updateBottleCredentials: vi.fn(async () => {}),
    logEvent: vi.fn(async () => {}),
    openEditor: vi.fn(async () => {}),
    getBottle: vi.fn(async (id: string) => editorData(id)),
    saveBottle: vi.fn(async () => {}),
    exportProfiles: vi.fn(async () => 0),
    exportBottle: vi.fn(async () => {}),
    importProfiles: vi.fn(async () => ({ created: 0, updated: 0, requires_confirmation: false, conflicts: [] })),
    importNewBottle: vi.fn(async () => "office-c"),
    importBottle: vi.fn(async () => ({ kind: "config" as const, updated: 1, requires_confirmation: false, description: "текстовый VPN-конфиг" })),
    deleteBottle: vi.fn(async () => {}),
    ...overrides,
  };
}

/** Свежие модули + чистый DOM: module-level состояние каркаса не течёт
 * между тестами. */
async function boot() {
  vi.resetModules();
  document.body.innerHTML = HTML;
  const app = await import("./app");
  const backend = await import("./backend");
  const ipc = await import("./ipc");
  return { app, backend, ipc };
}

/** Ждёт, пока условие не станет истиной (асинхронные цепочки mountApp). */
async function until(check: () => void): Promise<void> {
  await vi.waitFor(check, { timeout: 1000, interval: 10 });
}

function gridRow(id: string): HTMLElement | null {
  return document.querySelector<HTMLElement>(`[data-bottle-id="${id}"]`);
}

function gridIds(): string[] {
  return [...document.querySelectorAll<HTMLElement>("[data-bottle-id]")].map(
    (row) => row.dataset.bottleId ?? "",
  );
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("главное окно 0.3", () => {
  it("рендер без демона: список из БД, кнопки погашены, панель предлагает запуск", async () => {
    const { app, backend } = await boot();
    const api = makeGuiApi({
      daemonConnect: vi.fn(async () => {
        throw new Error(DAEMON_DOWN);
      }),
    });
    backend.setGuiApi(api);
    app.mountApp({ once: true });

    await until(() => {
      expect(gridIds().sort()).toEqual(["office-a", "office-b"]);
    });
    // Мета-строка честно сообщает, что демон выключен (пункт 6: список
    // показывается и без демона).
    expect(gridRow("office-a")?.querySelector(".grid-meta")?.textContent).toBe(
      "демон выкл.",
    );
    const action = gridRow("office-a")?.querySelector<HTMLButtonElement>(
      "[data-role=action]",
    );
    expect(action?.disabled).toBe(true);
    expect(action?.classList.contains("off")).toBe(true);
    expect(action?.title).toBe("демон не запущен");
    // Пилюля без состояния.
    expect(
      gridRow("office-a")?.querySelector("[data-role=state]")?.textContent,
    ).toBe("—");
    // Командная панель: демон остановлен, видна кнопка запуска.
    expect(document.querySelector("#cmd-status")?.textContent).toContain(
      "демон остановлен",
    );
    expect(
      document.querySelector<HTMLElement>("#cmd-daemon-start")?.hidden,
    ).toBe(false);
    expect(
      document.querySelector<HTMLElement>("#cmd-daemon-stop")?.hidden,
    ).toBe(true);
  });

  it("единая вкладка показывает все бутылки, вкладки Host нет", async () => {
    const { app, backend } = await boot();
    backend.setGuiApi(makeGuiApi());
    app.mountApp({ once: true });

    await until(() => {
      expect(
        document.querySelector<HTMLButtonElement>('[data-screen="env"]')
          ?.textContent,
      ).toBe("Бутылки · 2");
    });
    expect(document.querySelector('[data-screen="host"]')).toBeNull();
    expect(gridIds().sort()).toEqual(["office-a", "office-b"]);
  });

  it("StateChanged обновляет строку и счётчик активных в панели", async () => {
    const { app, backend } = await boot();
    backend.setGuiApi(makeGuiApi());
    app.mountApp({ once: true });
    await until(() => {
      expect(gridIds()).toHaveLength(2);
    });

    app.handleDaemonEvent({
      StateChanged: {
        id: "office-a",
        state: "up",
        detail: null,
        socks5: 55123,
        forwards: [{ port: 13389, target: "10.20.30.15:3389" }],
      },
    });
    const pill = gridRow("office-a")?.querySelector("[data-role=state]");
    expect(pill?.textContent).toBe("up");
    expect(pill?.className).toBe("pill pill-up");
    expect(gridRow("office-a")?.querySelector(".grid-meta")?.textContent)
      .toContain("socks5 :55123");
    expect(document.querySelector("#cmd-status")?.textContent).toContain(
      "активных: 1",
    );

    // degraded с причиной: текст причины — в title пилюли.
    app.handleDaemonEvent({
      StateChanged: {
        id: "office-b",
        state: "degraded",
        detail: "handshake не проходит 94 с",
        socks5: null,
        forwards: [],
      },
    });
    const degradedPill = gridRow("office-b")?.querySelector(
      "[data-role=state]",
    );
    expect(degradedPill?.textContent).toBe("degraded");
    expect(degradedPill?.getAttribute("title")).toBe(
      "handshake не проходит 94 с",
    );
  });

  it("RDP после запуска остаётся активной до остановки бутылки", async () => {
    const { app, backend } = await boot();
    const api = makeGuiApi();
    backend.setGuiApi(api);
    app.mountApp({ once: true });
    await until(() => {
      expect(gridIds()).toHaveLength(2);
    });

    app.handleDaemonEvent({
      StateChanged: {
        id: "office-a",
        state: "up",
        detail: null,
        socks5: 55123,
        forwards: [{ port: 59132, target: "10.10.20.3:54321" }],
      },
    });
    const rdp = () => gridRow("office-a")?.querySelector<HTMLButtonElement>("[data-role=rdp]");
    expect(rdp()?.classList.contains("rdp-active")).toBe(false);
    rdp()?.click();
    await until(() => {
      expect(api.launchRdp).toHaveBeenCalledWith("office-a", 59132);
      expect(rdp()?.classList.contains("rdp-active")).toBe(true);
      expect(rdp()?.getAttribute("aria-pressed")).toBe("true");
    });

    app.handleDaemonEvent({
      StateChanged: {
        id: "office-a",
        state: "stopped",
        detail: null,
        socks5: null,
        forwards: [],
      },
    });
    expect(rdp()?.classList.contains("rdp-active")).toBe(false);
    expect(rdp()?.getAttribute("aria-pressed")).toBe("false");
  });

  it("разрыв event-соединения гасит сетку до переподключения", async () => {
    const { app, backend } = await boot();
    backend.setGuiApi(makeGuiApi());
    app.mountApp({ once: true });
    await until(() => {
      expect(gridIds()).toHaveLength(2);
    });
    app.handleDaemonEvent({
      StateChanged: {
        id: "office-a",
        state: "up",
        detail: null,
        socks5: 55123,
        forwards: [],
      },
    });
    expect(app.isDaemonDownNow()).toBe(false);

    app.handleDaemonDisconnected();
    expect(app.isDaemonDownNow()).toBe(true);
    expect(gridRow("office-a")?.querySelector(".grid-meta")?.textContent).toBe(
      "демон выкл.",
    );
    expect(document.querySelector("#cmd-status")?.textContent).toContain(
      "демон остановлен",
    );
  });

  it("разрыв event-соединения закрывает устаревший OTP-диалог", async () => {
    const { app, backend } = await boot();
    backend.setGuiApi(makeGuiApi());
    app.mountApp({ once: true });
    app.handleDaemonEvent({
      OtpRequested: { id: "office-a", request_id: 7, prompt: "Код" },
    });
    expect(document.querySelector<HTMLDialogElement>("#otp-dialog")?.open).toBe(true);

    app.handleDaemonDisconnected();

    expect(document.querySelector<HTMLDialogElement>("#otp-dialog")?.open).toBe(false);
    expect(document.querySelector<HTMLInputElement>("#otp-code")?.value).toBe("");
  });

  it("watchdog: отказ stats → down; восстановление → повторный connect", async () => {
    const { app, backend } = await boot();
    const api = makeGuiApi({
      daemonStats: vi
        .fn(async () => ({ ...STATS }))
        .mockRejectedValueOnce(new Error(DAEMON_DOWN)),
    });
    backend.setGuiApi(api);
    app.mountApp({ once: true });
    await until(() => {
      expect(gridIds()).toHaveLength(2);
    });

    await app.daemonWatchdog();
    expect(app.isDaemonDownNow()).toBe(true);

    await app.daemonWatchdog();
    expect(app.isDaemonDownNow()).toBe(false);
    // 1 раз при монтировании + 1 раз при восстановлении watchdog'ом.
    expect(api.daemonConnect).toHaveBeenCalledTimes(2);
  });

  it("совместимый апплаенс не переустанавливается при запуске GUI", async () => {
    const { app, backend } = await boot();
    const showModal = vi.spyOn(HTMLDialogElement.prototype, "showModal");
    const api = makeGuiApi();
    backend.setGuiApi(api);
    app.mountApp({ once: true });

    await until(() => {
      expect(api.inspectAppliances).toHaveBeenCalledTimes(1);
    });
    expect(api.upgradeAppliance).not.toHaveBeenCalled();
    expect(api.stopBottle).not.toHaveBeenCalled();
    expect(showModal).not.toHaveBeenCalled();
    expect(document.querySelector<HTMLDialogElement>("#appliance-progress-dialog")?.open).toBe(false);
  });

  it("фоновая ошибка проверки appliance показывает toast без модального окна", async () => {
    const { app, backend } = await boot();
    const showModal = vi.spyOn(HTMLDialogElement.prototype, "showModal");
    const api = makeGuiApi({
      inspectAppliances: vi.fn(async () => {
        throw new Error("проверка версии недоступна");
      }),
    });
    backend.setGuiApi(api);
    app.mountApp({ once: true });

    await until(() => {
      expect(document.querySelector("#toast")?.textContent).toContain("проверка версии недоступна");
    });
    expect(showModal).not.toHaveBeenCalled();
  });

  it("фоновый ProbeFailed показывает toast без модального окна", async () => {
    const { app, backend } = await boot();
    const showModal = vi.spyOn(HTMLDialogElement.prototype, "showModal");
    const api = makeGuiApi({
      inspectAppliances: vi.fn(async () => [
        applianceInspection("Main", "ProbeFailed", "агент не отвечает"),
        applianceInspection("Ngate", "Compatible"),
      ]),
    });
    backend.setGuiApi(api);
    app.mountApp({ once: true });

    await until(() => {
      expect(document.querySelector("#toast")?.textContent).toContain("агент не отвечает");
    });
    expect(showModal).not.toHaveBeenCalled();
  });

  it("ручная проверка актуальных appliance показывает прогресс и сообщает о no-op", async () => {
    const { app, backend } = await boot();
    const showModal = vi.spyOn(HTMLDialogElement.prototype, "showModal");
    const api = makeGuiApi({ inspectAppliances: vi.fn(async () => compatibleAppliances()) });
    backend.setGuiApi(api);
    app.mountApp({ once: true });
    await until(() => expect(api.inspectAppliances).toHaveBeenCalledTimes(1));
    expect(showModal).not.toHaveBeenCalled();

    document.querySelector<HTMLButtonElement>("#appliance-upgrade")?.click();
    await until(() => {
      expect(document.querySelector("#toast")?.textContent).toContain("Оба апплайенса актуальны");
    });
    expect(api.inspectAppliances).toHaveBeenCalledTimes(2);
    expect(showModal).toHaveBeenCalledTimes(1);
    expect(document.querySelector<HTMLDialogElement>("#appliance-progress-dialog")?.open).toBe(false);
  });

  it("несовместимость при подключении: активная бутылка останавливается, апплаенс обновляется, бутылка восстанавливается", async () => {
    const { app, backend } = await boot();
    const events: string[] = [];
    const api = makeGuiApi({
      daemonConnect: vi.fn(async () => {
        // Event-снимок демона должен попасть в кэш до решения об upgrade.
        app.handleDaemonEvent({
          StateChanged: {
            id: "office-a",
            state: "up",
            detail: null,
            socks5: 55123,
            forwards: [],
          },
        });
      }),
      inspectAppliances: vi.fn()
        .mockResolvedValueOnce(outdatedMain())
        .mockResolvedValue(compatibleAppliances()),
      stopBottle: vi.fn(async (id: string) => {
        events.push(`stop:${id}`);
      }),
      upgradeAppliance: vi.fn(async (force: boolean, target?: ApplianceTarget) => {
        events.push(`upgrade:${force}:${target}`);
        return { previous: "4", current: "5" };
      }),
      startBottle: vi.fn(async (id: string) => {
        events.push(`start:${id}`);
      }),
    });
    backend.setGuiApi(api);
    app.mountApp({ once: true });

    await until(() => {
      expect(api.startBottle).toHaveBeenCalledWith("office-a");
    });
    expect(api.upgradeAppliance).toHaveBeenCalledWith(false, "Main");
    expect(events).toEqual([
      "stop:office-a",
      "upgrade:false:Main",
      "start:office-a",
    ]);
    await until(() => {
      expect(document.querySelector("#appliance-progress-value")?.textContent).toBe("100%");
      expect(document.querySelector('[data-target="Main"]')?.getAttribute("data-state")).toBe("done");
    });
  });

  it("несовместимость при ручном старте: обновление без force, восстановление активных и повтор исходного старта", async () => {
    const { app, backend } = await boot();
    const events: string[] = [];
    let targetAttempts = 0;
    const api = makeGuiApi({
      startBottle: vi.fn(async (id: string) => {
        events.push(`start:${id}`);
        if (id === "office-b") {
          targetAttempts += 1;
          if (targetAttempts === 1) {
            throw new Error("Апплайенс несовместим — выполните обновление");
          }
        }
      }),
      inspectAppliances: vi.fn()
        .mockResolvedValueOnce(compatibleAppliances())
        .mockResolvedValueOnce(outdatedMain())
        .mockResolvedValue(compatibleAppliances()),
      stopBottle: vi.fn(async (id: string) => {
        events.push(`stop:${id}`);
      }),
      upgradeAppliance: vi.fn(async (force: boolean, target?: ApplianceTarget) => {
        events.push(`upgrade:${force}:${target}`);
        return { previous: "4", current: "5" };
      }),
    });
    backend.setGuiApi(api);
    app.mountApp({ once: true });
    await until(() => expect(gridIds()).toHaveLength(2));
    await until(() => expect(api.inspectAppliances).toHaveBeenCalledTimes(1));
    app.handleDaemonEvent({
      StateChanged: {
        id: "office-a",
        state: "up",
        detail: null,
        socks5: 55123,
        forwards: [],
      },
    });

    await app.performBottleAction("office-b", "start");

    expect(events).toEqual([
      "start:office-b",
      "stop:office-a",
      "upgrade:false:Main",
      "start:office-a",
      "start:office-b",
    ]);
    expect(targetAttempts).toBe(2);
  });

  it("ошибка остановки прерывает автообновление до переимпорта", async () => {
    const { app, backend } = await boot();
    const api = makeGuiApi({
      daemonConnect: vi.fn(async () => {
        app.handleDaemonEvent({
          StateChanged: {
            id: "office-a",
            state: "up",
            detail: null,
            socks5: 55123,
            forwards: [],
          },
        });
      }),
      inspectAppliances: vi.fn(async () => outdatedMain()),
      stopBottle: vi.fn(async () => {
        throw new Error("слушатель не освобождён");
      }),
    });
    backend.setGuiApi(api);
    app.mountApp({ once: true });

    await until(() => {
      expect(document.querySelector("#toast")?.textContent).toContain(
        "не удалось остановить бутылку office-a",
      );
    });
    expect(api.upgradeAppliance).not.toHaveBeenCalled();
    expect(api.startBottle).not.toHaveBeenCalled();
  });

  it("повторная несовместимость после обновления даёт ошибку без бесконечного цикла", async () => {
    const { app, backend } = await boot();
    const api = makeGuiApi({
      inspectAppliances: vi.fn(async () => outdatedMain()),
    });
    backend.setGuiApi(api);
    app.mountApp({ once: true });

    await until(() => {
      expect(document.querySelector("#toast")?.textContent).toContain(
        "после обновления основной апплайенс всё ещё несовместим",
      );
    });
    expect(api.upgradeAppliance).toHaveBeenCalledTimes(1);
    expect(api.upgradeAppliance).toHaveBeenCalledWith(false, "Main");
    expect(api.startBottle).not.toHaveBeenCalled();
  });

  it("обновляется только NGate: основная бутылка продолжает работать", async () => {
    const { app, backend } = await boot();
    const rows: BottleListRowWire[] = [
      ...ROWS,
      {
        id: "arena",
        name: "ВТБ Арена",
        kind: "env",
        protocol: "ngate",
        has_credentials: true,
      },
    ];
    const api = makeGuiApi({
      listBottles: vi.fn(async () => rows.map((row) => ({ ...row }))),
      daemonConnect: vi.fn(async () => {
        for (const id of ["office-a", "arena"]) {
          app.handleDaemonEvent({
            StateChanged: { id, state: "up", detail: null, socks5: null, forwards: [] },
          });
        }
      }),
      inspectAppliances: vi.fn()
        .mockResolvedValueOnce([
          applianceInspection("Main", "Compatible"),
          applianceInspection("Ngate", "Outdated"),
        ])
        .mockResolvedValue(compatibleAppliances()),
    });
    backend.setGuiApi(api);
    app.mountApp({ once: true });

    await until(() => expect(api.startBottle).toHaveBeenCalledWith("arena"));
    expect(api.stopBottle).toHaveBeenCalledTimes(1);
    expect(api.stopBottle).toHaveBeenCalledWith("arena");
    expect(api.startBottle).toHaveBeenCalledTimes(1);
    expect(api.upgradeAppliance).toHaveBeenCalledWith(false, "Ngate");
    expect(api.upgradeAppliance).not.toHaveBeenCalledWith(false, "Main");
    expect(document.querySelector('[data-target="Ngate"]')?.getAttribute("data-state")).toBe("done");
  });

  it("OTP-бутылка после обновления остаётся остановленной до ручного запуска", async () => {
    const { app, backend } = await boot();
    const rows = ROWS.map((row) => row.id === "office-b" ? { ...row, otp: true } : { ...row });
    const api = makeGuiApi({
      listBottles: vi.fn(async () => rows),
      daemonConnect: vi.fn(async () => {
        app.handleDaemonEvent({
          StateChanged: {
            id: "office-b",
            state: "up",
            detail: null,
            socks5: 55124,
            forwards: [],
          },
        });
      }),
      inspectAppliances: vi.fn()
        .mockResolvedValueOnce(outdatedMain())
        .mockResolvedValue(compatibleAppliances()),
    });
    backend.setGuiApi(api);
    app.mountApp({ once: true });

    await until(() => {
      expect(document.querySelector('[data-target="Main"]')?.getAttribute("data-state")).toBe("manual");
    });
    expect(api.stopBottle).toHaveBeenCalledWith("office-b");
    expect(api.upgradeAppliance).toHaveBeenCalledWith(false, "Main");
    expect(api.startBottle).not.toHaveBeenCalled();
    expect(document.querySelector("#toast")?.textContent).toContain("Запустите вручную бутылок: 1");
  });

  it("ошибка NGate не откатывает обновлённый Main и предлагает повторить проверку", async () => {
    const { app, backend } = await boot();
    const api = makeGuiApi({
      inspectAppliances: vi.fn()
        .mockResolvedValueOnce([
          applianceInspection("Main", "Outdated"),
          applianceInspection("Ngate", "Outdated"),
        ])
        .mockResolvedValue(compatibleAppliances()),
      upgradeAppliance: vi.fn(async (_force: boolean, target?: ApplianceTarget) => {
        if (target === "Ngate") {
          throw new Error("не удалось импортировать rootfs NGate");
        }
        return { previous: "1.0.0", current: "1.0.1" };
      }),
    });
    backend.setGuiApi(api);
    app.mountApp({ once: true });

    await until(() => {
      expect(document.querySelector<HTMLElement>("#appliance-progress-error")?.hidden).toBe(false);
    });
    expect(api.upgradeAppliance).toHaveBeenCalledTimes(2);
    expect(api.upgradeAppliance).toHaveBeenNthCalledWith(1, false, "Main");
    expect(api.upgradeAppliance).toHaveBeenNthCalledWith(2, false, "Ngate");
    expect(document.querySelector('[data-target="Main"]')?.getAttribute("data-state")).toBe("done");
    expect(document.querySelector('[data-target="Ngate"]')?.getAttribute("data-state")).toBe("error");
    expect(document.querySelector<HTMLButtonElement>("#appliance-progress-retry")?.hidden).toBe(false);
    expect(document.querySelector<HTMLButtonElement>("#appliance-progress-close")?.hidden).toBe(false);

    document.querySelector<HTMLButtonElement>("#appliance-progress-retry")?.click();
    await until(() => expect(api.inspectAppliances).toHaveBeenCalledTimes(3));
    await until(() => {
      expect(document.querySelector<HTMLDialogElement>("#appliance-progress-dialog")?.open).toBe(false);
    });
  });

  it("старт/стоп идут через мост; ошибка демона — тостом дословно", async () => {
    const { app, backend } = await boot();
    const api = makeGuiApi({
      stopBottle: vi.fn(async () => {
        throw new Error("бутылка занята: идёт проброс портов");
      }),
    });
    backend.setGuiApi(api);
    app.mountApp({ once: true });
    await until(() => {
      expect(gridIds()).toHaveLength(2);
    });

    await app.performBottleAction("office-a", "start");
    expect(api.startBottle).toHaveBeenCalledWith("office-a");

    await app.performBottleAction("office-a", "stop");
    const toast = document.querySelector<HTMLElement>("#toast");
    expect(toast?.hidden).toBe(false);
    expect(toast?.textContent).toBe("бутылка занята: идёт проброс портов");
    // Неизвестная ошибка — без кнопок решения.
    expect(document.querySelectorAll("#toast .toast-action")).toHaveLength(0);
  });

  it("«токен утерян»: тост с кнопкой «Сбросить аплаенс», клик — подтверждённый force через GUI", async () => {
    const { app, backend } = await boot();
    const api = makeGuiApi({
      startBottle: vi.fn(async () => {
        throw new Error(
          "аплаенс недоступен: токен утерян — удалите дистрибуцию pogrebok (wsl --unregister) и повторите",
        );
      }),
    });
    backend.setGuiApi(api);
    app.setConfirmAction(() => true);
    app.mountApp({ once: true });
    await until(() => {
      expect(gridIds()).toHaveLength(2);
    });

    await app.performBottleAction("office-a", "start");
    const fix = document.querySelector<HTMLButtonElement>(
      "#toast .toast-action",
    );
    expect(fix?.textContent).toBe("Сбросить аплаенс");

    fix?.click();
    await until(() => {
      expect(api.upgradeAppliance).toHaveBeenCalledWith(true, "Main");
    });
    // Тост ошибки скрыт кликом, результат — успешным тостом.
    await until(() => {
      expect(document.querySelector("#toast")?.textContent).toContain(
        "Апплайенсы обновлены",
      );
    });
  });

  it("«нет сохранённого логина/пароля»: кнопка открывает диалог кредов и повторяет старт", async () => {
    const { app, backend } = await boot();
    const api = makeGuiApi({
      startBottle: vi.fn(async () => {
        throw new Error(
          "бутылка «office-b»: нет сохранённого логина/пароля — обновите их кнопкой «Логин и пароль»",
        );
      }),
    });
    backend.setGuiApi(api);
    app.mountApp({ once: true });
    await until(() => {
      expect(gridIds()).toHaveLength(2);
    });

    await app.performBottleAction("office-b", "start");
    const fix = document.querySelector<HTMLButtonElement>(
      "#toast .toast-action",
    );
    expect(fix?.textContent).toBe("Логин и пароль…");

    fix?.click();
    const dialog = document.querySelector<HTMLDialogElement>("#creds-dialog");
    await until(() => {
      expect(dialog?.open).toBe(true);
    });
    expect(document.querySelector("#creds-bottle-id")?.textContent).toBe(
      "office-b",
    );
    expect(document.querySelector<HTMLInputElement>("#creds-username")?.value).toBe(
      "stored-vpn-user",
    );
    expect(document.querySelector<HTMLInputElement>("#creds-password")?.value).toBe("");
    document.querySelector<HTMLInputElement>("#creds-username")!.value =
      "vpn-user";
    document.querySelector<HTMLInputElement>("#creds-password")!.value =
      "s3cret";
    document
      .querySelector<HTMLFormElement>("#creds-form")
      ?.dispatchEvent(new Event("submit", { cancelable: true }));

    await until(() => {
      expect(api.updateBottleCredentials).toHaveBeenCalledWith(
        "office-b",
        {
          save_vpn_credentials: true,
          vpn_username: "vpn-user",
          vpn_password: "s3cret",
          save_rdp_credentials: false,
          rdp_username: "",
          rdp_password: "",
        },
      );
    });
    // Креды сохранены — старт повторяется автоматически.
    await until(() => {
      expect(api.startBottle).toHaveBeenCalledTimes(2);
    });
  });

  it("«Логин и пароль»: модальный диалог сохраняет креды через мост", async () => {
    const { app, backend } = await boot();
    const api = makeGuiApi();
    backend.setGuiApi(api);
    app.mountApp({ once: true });
    await until(() => {
      expect(gridIds()).toHaveLength(2);
    });

    // Кнопка активна только у openvpn-бутылки.
    const credsButton = gridRow("office-b")?.querySelector<HTMLButtonElement>(
      "[data-role=creds]",
    );
    expect(credsButton?.disabled).toBe(false);
    credsButton?.click();

    const dialog = document.querySelector<HTMLDialogElement>("#creds-dialog");
    await until(() => {
      expect(dialog?.open).toBe(true);
    });
    expect(document.querySelector("#creds-bottle-id")?.textContent).toBe(
      "office-b",
    );
    expect(document.querySelector<HTMLInputElement>("#creds-username")?.value).toBe(
      "stored-vpn-user",
    );
    expect(document.querySelector<HTMLInputElement>("#creds-password")?.value).toBe("");
    document.querySelector<HTMLInputElement>("#creds-username")!.value =
      "vpn-user";
    document.querySelector<HTMLInputElement>("#creds-password")!.value =
      "s3cret";
    document
      .querySelector<HTMLFormElement>("#creds-form")
      ?.dispatchEvent(new Event("submit", { cancelable: true }));

    await until(() => {
      expect(api.updateBottleCredentials).toHaveBeenCalledWith(
        "office-b",
        {
          save_vpn_credentials: true,
          vpn_username: "vpn-user",
          vpn_password: "s3cret",
          save_rdp_credentials: false,
          rdp_username: "",
          rdp_password: "",
        },
      );
    });
    expect(dialog?.open).toBe(false);
  });

  it("WireGuard: VPN-секция скрыта, но RDP-доступ сохраняется", async () => {
    const { app, backend } = await boot();
    const api = makeGuiApi();
    backend.setGuiApi(api);
    app.mountApp({ once: true });
    await until(() => expect(gridIds()).toHaveLength(2));

    const button = gridRow("office-a")?.querySelector<HTMLButtonElement>("[data-role=creds]");
    expect(button?.disabled).toBe(false);
    button?.click();
    const dialog = document.querySelector<HTMLDialogElement>("#creds-dialog");
    await until(() => expect(dialog?.open).toBe(true));
    expect(document.querySelector<HTMLElement>("#creds-vpn-section")?.hidden).toBe(true);
    document.querySelector<HTMLInputElement>("#creds-rdp-save")!.click();
    document.querySelector<HTMLInputElement>("#creds-rdp-username")!.value = "DOMAIN\\user";
    document.querySelector<HTMLInputElement>("#creds-rdp-password")!.value = "rdp-test-secret";
    document.querySelector<HTMLFormElement>("#creds-form")!
      .dispatchEvent(new Event("submit", { cancelable: true }));

    await until(() => {
      expect(api.updateBottleCredentials).toHaveBeenCalledWith("office-a", {
        save_vpn_credentials: false,
        vpn_username: "",
        vpn_password: "",
        save_rdp_credentials: true,
        rdp_username: "DOMAIN\\user",
        rdp_password: "rdp-test-secret",
      });
    });
  });

  it("во время автозапуска кнопка бутылки не отправляет команду со старым токеном", async () => {
    const { app, backend } = await boot();
    const api = makeGuiApi({
      daemonConnect: vi.fn(async () => {}).mockRejectedValueOnce(new Error(DAEMON_DOWN)),
    });
    backend.setGuiApi(api);
    let releaseStart: (() => void) | undefined;
    const start = vi.fn(() => new Promise<void>((resolve) => {
      releaseStart = resolve;
    }));
    app.setDaemonApi({ start, status: vi.fn(async () => ({ running: false, log_tail: "" })) });

    expect(app.isDaemonDownNow()).toBe(true);
    app.mountApp({ once: true });
    await until(() => {
      expect(start).toHaveBeenCalledTimes(1);
      expect(gridRow("office-a")?.querySelector<HTMLButtonElement>("[data-role=action]")?.disabled).toBe(true);
    });

    gridRow("office-a")?.querySelector<HTMLButtonElement>("[data-role=action]")?.click();
    expect(api.startBottle).not.toHaveBeenCalled();

    releaseStart?.();
    await until(() => {
      expect(app.isDaemonDownNow()).toBe(false);
      expect(api.daemonConnect).toHaveBeenCalledTimes(2);
    });
  });

  it("демон автоматически запускается при первичном отказе подключения", async () => {
    const { app, backend } = await boot();
    const api = makeGuiApi({
      daemonConnect: vi.fn(async () => {}).mockRejectedValueOnce(new Error(DAEMON_DOWN)),
    });
    backend.setGuiApi(api);
    const start = vi.fn(async () => {});
    app.setDaemonApi({ start, status: vi.fn(async () => ({ running: false, log_tail: "" })) });
    app.mountApp({ once: true });

    await until(() => {
      expect(start).toHaveBeenCalledTimes(1);
      expect(api.daemonConnect).toHaveBeenCalledTimes(2);
      expect(document.querySelector("#cmd-status")?.textContent).toContain("демон работает");
    });
  });

  it("повторный запуск демона использует уже идущую операцию", async () => {
    const { app, backend } = await boot();
    const api = makeGuiApi();
    backend.setGuiApi(api);
    let releaseStart: (() => void) | undefined;
    const start = vi.fn(() => new Promise<void>((resolve) => {
      releaseStart = resolve;
    }));
    app.setDaemonApi({ start, status: vi.fn(async () => ({ running: false, log_tail: "" })) });

    const first = app.onStartDaemon();
    const second = app.onStartDaemon();
    expect(start).toHaveBeenCalledTimes(1);

    releaseStart?.();
    await Promise.all([first, second]);
    expect(start).toHaveBeenCalledTimes(1);
    expect(api.daemonConnect).toHaveBeenCalledTimes(1);
  });

  it("«Запустить демона»: спавн pogrebok-daemon, затем подключение и sync", async () => {
    const { app, backend } = await boot();
    const api = makeGuiApi({
      daemonConnect: vi
        .fn(async () => {})
        .mockRejectedValueOnce(new Error(DAEMON_DOWN)),
    });
    backend.setGuiApi(api);
    const start = vi.fn(async () => {});
    app.mountApp({ once: true });
    await until(() => {
      expect(
        document.querySelector<HTMLElement>("#cmd-daemon-start")?.hidden,
      ).toBe(false);
    });
    // Ручная кнопка остаётся для явно остановленного демона; первичный
    // автозапуск здесь не активен, потому что API подключаем после mount.
    app.setDaemonApi({
      start,
      status: vi.fn(async () => ({ running: false, log_tail: "" })),
    });

    document.querySelector<HTMLButtonElement>("#cmd-daemon-start")?.click();
    await until(() => {
      expect(start).toHaveBeenCalledTimes(1);
      expect(api.daemonConnect).toHaveBeenCalledTimes(2);
    });
    await until(() => {
      expect(document.querySelector("#cmd-status")?.textContent).toContain(
        "демон работает",
      );
    });
  });

  it("«Остановить демона»: один Shutdown, подтверждённый результат и защита от повторных кликов", async () => {
    const { app, backend } = await boot();
    let finishStop: (() => void) | undefined;
    const confirm = vi.fn(() => true);
    const api = makeGuiApi({
      stopDaemon: vi.fn(() => new Promise<void>((resolve) => {
        finishStop = resolve;
      })),
    });
    backend.setGuiApi(api);
    app.setConfirmAction(confirm);
    app.mountApp({ once: true });
    await until(() => {
      expect(gridIds()).toHaveLength(2);
    });

    const first = app.onDaemonStop();
    const second = app.onDaemonStop();
    expect(second).toBe(first);
    expect(confirm).toHaveBeenCalledTimes(1);
    expect(api.stopDaemon).toHaveBeenCalledTimes(1);
    finishStop?.();
    await Promise.all([first, second]);
    expect(app.isDaemonDownNow()).toBe(true);
    expect(document.querySelector("#toast")?.textContent).toContain(
      "Демон остановлен; бутылки и пробросы остановлены",
    );

    // Отмена следующего подтверждения — Shutdown не уходит.
    app.setConfirmAction(() => false);
    await app.onDaemonStop();
    expect(api.stopDaemon).toHaveBeenCalledTimes(1);
  });

  it("«Консоль» открывает вкладку Диагностики", async () => {
    const { app, backend, ipc } = await boot();
    backend.setGuiApi(makeGuiApi());
    ipc.setBottleInvoker(async () => ({
      stdout: JSON.stringify({ DoctorReport: { items: [] } }),
      code: 0,
    }));
    app.mountApp({ once: true });
    await until(() => {
      expect(gridIds()).toHaveLength(2);
    });

    document.querySelector<HTMLButtonElement>("#cmd-console")?.click();
    expect(
      document
        .querySelector<HTMLButtonElement>('[data-screen="doctor"]')
        ?.classList.contains("active"),
    ).toBe(true);
    expect(
      document.querySelector<HTMLElement>("#screen-doctor")?.hidden,
    ).toBe(false);
    expect(
      document.querySelector<HTMLElement>("#screen-bottles")?.hidden,
    ).toBe(true);
  });

  it("вкладка Диагностики: консоль монтируется и гаснет при уходе", async () => {
    const { app, backend, ipc } = await boot();
    const api = makeGuiApi();
    backend.setGuiApi(api);
    ipc.setBottleInvoker(async () => ({
      stdout: JSON.stringify({ DoctorReport: { items: [] } }),
      code: 0,
    }));
    app.mountApp({ once: true });
    await until(() => {
      expect(gridIds()).toHaveLength(2);
    });

    document
      .querySelector<HTMLButtonElement>('[data-screen="doctor"]')
      ?.click();
    await until(() => {
      expect(
        document.querySelectorAll("#stats-cards .stat-card").length,
      ).toBeGreaterThan(0);
    });
    expect(api.daemonStats).toHaveBeenCalled();
    expect(api.guiLogRecent).toHaveBeenCalled();

    // Уход на Env — консоль уничтожена, stats больше не опрашивается.
    const calls = (api.daemonStats as ReturnType<typeof vi.fn>).mock.calls
      .length;
    document.querySelector<HTMLButtonElement>('[data-screen="env"]')?.click();
    await new Promise((resolve) => setTimeout(resolve, 30));
    expect(
      (api.daemonStats as ReturnType<typeof vi.fn>).mock.calls.length,
    ).toBe(calls);
  });

  it("Ctrl+, открывает настройки; F5 обновляет список и статусы", async () => {
    const { app, backend } = await boot();
    const api = makeGuiApi();
    backend.setGuiApi(api);
    app.mountApp({ once: true });
    await until(() => {
      expect(gridIds()).toHaveLength(2);
    });

    document.dispatchEvent(
      new KeyboardEvent("keydown", { key: ",", code: "Comma", ctrlKey: true }),
    );
    expect(
      document.querySelector<HTMLDialogElement>("#settings-dialog")?.open,
    ).toBe(true);

    const listCalls = (api.listBottles as ReturnType<typeof vi.fn>).mock.calls
      .length;
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "F5" }));
    await until(() => {
      expect(
        (api.listBottles as ReturnType<typeof vi.fn>).mock.calls.length,
      ).toBeGreaterThan(listCalls);
    });
    expect(api.daemonStats).toHaveBeenCalled();
  });

  it("вкладка восстанавливается из ui.tab и сохраняется при переключении", async () => {
    const { app, backend } = await boot();
    const store: Record<string, string> = { "ui.tab": "doctor" };
    const api = makeGuiApi({
      getSetting: vi.fn(async (key: string) => store[key] ?? null),
      setSetting: vi.fn(async (key: string, value: string) => {
        store[key] = value;
      }),
    });
    backend.setGuiApi(api);
    app.mountApp({ once: true });

    await until(() => {
      expect(gridIds()).toHaveLength(2);
      expect(
        document
          .querySelector<HTMLButtonElement>('[data-screen="doctor"]')
          ?.classList.contains("active"),
      ).toBe(true);
    });
    expect(store["ui.tab"]).toBe("doctor");
    document.querySelector<HTMLButtonElement>('[data-screen="env"]')?.click();
    expect(store["ui.tab"]).toBe("env");
  });

  it("ошибка БД при list — тостом, сетка пустая", async () => {
    const { app, backend } = await boot();
    backend.setGuiApi(
      makeGuiApi({
        listBottles: vi.fn(async () => {
          throw new Error("хранилище не разблокировано");
        }),
      }),
    );
    app.mountApp({ once: true });
    await until(() => {
      expect(document.querySelector("#toast")?.textContent).toBe(
        "хранилище не разблокировано",
      );
    });
    expect(gridIds()).toHaveLength(0);
    expect(
      document.querySelector<HTMLElement>("#grid-empty")?.hidden,
    ).toBe(false);
  });

  it("«+ Создать бутылку» и «Изменить» открывают редактор через мост", async () => {
    const { app, backend } = await boot();
    const api = makeGuiApi();
    backend.setGuiApi(api);
    app.mountApp({ once: true });
    await until(() => {
      expect(gridIds()).toHaveLength(2);
    });

    document.querySelector<HTMLButtonElement>("#create-open")?.click();
    await until(() => {
      expect(api.openEditor).toHaveBeenCalledWith(null, null);
    });

    gridRow("office-a")
      ?.querySelector<HTMLButtonElement>("[data-role=edit]")
      ?.click();
    await until(() => {
      expect(api.openEditor).toHaveBeenCalledWith("office-a", "stopped");
    });

    // Поднятая бутылка передаёт состояние (баннер/запрет удаления в окне).
    app.handleDaemonEvent({
      StateChanged: {
        id: "office-a",
        state: "up",
        detail: null,
        socks5: null,
        forwards: [],
      },
    });
    gridRow("office-a")
      ?.querySelector<HTMLButtonElement>("[data-role=edit]")
      ?.click();
    await until(() => {
      expect(api.openEditor).toHaveBeenCalledWith("office-a", "up");
    });
  });

  it("bottles-changed из окна редактора: тост и обновление сетки", async () => {
    const { app, backend } = await boot();
    const api = makeGuiApi();
    backend.setGuiApi(api);
    app.mountApp({ once: true });
    await until(() => {
      expect(gridIds()).toHaveLength(2);
    });
    const callsBefore = (api.listBottles as ReturnType<typeof vi.fn>).mock
      .calls.length;

    backend.dispatchBottlesChanged({ action: "created", id: "office-c" });
    await until(() => {
      expect(document.querySelector("#toast")?.textContent).toBe(
        "Бутылка office-c создана",
      );
    });
    await until(() => {
      expect(
        (api.listBottles as ReturnType<typeof vi.fn>).mock.calls.length,
      ).toBeGreaterThan(callsBefore);
    });
  });

  it("импорт с конфликтом использует нативное подтверждение и не перезаписывает при отмене", async () => {
    const { app, backend } = await boot();
    const importProfiles = vi.fn(async (_path: string, overwrite: boolean) => ({
      created: 0,
      updated: overwrite ? 1 : 0,
      requires_confirmation: !overwrite,
      conflicts: overwrite ? [] : ["office-a"],
    }));
    backend.setGuiApi(makeGuiApi({ importProfiles }));
    const confirmImport = vi.fn(async () => false);
    app.setProfileTransferHost({
      pickExport: async () => null,
      pickImport: async () => "C:\\transfer\\profiles.json",
      confirmImport,
    });
    app.mountApp({ once: true });
    await until(() => {
      expect(gridIds()).toHaveLength(2);
    });

    document.querySelector<HTMLButtonElement>("#settings-profiles-import")?.click();
    await until(() => {
      expect(confirmImport).toHaveBeenCalledWith(
        "Обновить существующие профили: office-a? " +
          "Их локальные логины, пароли и PIN сохранятся.",
      );
    });
    expect(importProfiles).toHaveBeenCalledTimes(1);
    expect(importProfiles).toHaveBeenCalledWith("C:\\transfer\\profiles.json", false);
  });

  it("после подтверждения импорт повторяется с overwrite и показывает результат", async () => {
    const { app, backend } = await boot();
    const importProfiles = vi.fn(async (_path: string, overwrite: boolean) => ({
      created: 0,
      updated: overwrite ? 1 : 0,
      requires_confirmation: !overwrite,
      conflicts: overwrite ? [] : ["office-a"],
    }));
    backend.setGuiApi(makeGuiApi({ importProfiles }));
    app.setProfileTransferHost({
      pickExport: async () => null,
      pickImport: async () => "C:\\transfer\\profiles.json",
      confirmImport: async () => true,
    });
    app.mountApp({ once: true });
    await until(() => {
      expect(gridIds()).toHaveLength(2);
    });

    document.querySelector<HTMLButtonElement>("#settings-profiles-import")?.click();
    await until(() => {
      expect(document.querySelector("#toast")?.textContent).toContain(
        "Импорт завершён: создано 0, обновлено 1",
      );
    });
    expect(importProfiles).toHaveBeenNthCalledWith(2, "C:\\transfer\\profiles.json", true);
  });

  it("кнопка «Экспорт» в строке сохраняет выбранную бутылку в отдельный JSON", async () => {
    const { app, backend } = await boot();
    const exportBottle = vi.fn(async () => {});
    backend.setGuiApi(makeGuiApi({ exportBottle }));
    app.setConfirmAction(() => true);
    app.setProfileTransferHost({
      pickExport: async () => null,
      pickBottleExport: async (id) => `C:\\transfer\\${id}.json`,
      pickImport: async () => null,
    });
    app.mountApp({ once: true });
    await until(() => {
      expect(gridIds()).toHaveLength(2);
    });

    document
      .querySelector<HTMLButtonElement>("[data-bottle-id=office-a] [data-role=export]")
      ?.click();
    await until(() => {
      expect(document.querySelector("#toast")?.textContent).toContain(
        "Бутылка office-a экспортирована",
      );
    });
    expect(exportBottle).toHaveBeenCalledWith(
      "office-a",
      "C:\\transfer\\office-a.json",
    );
  });

  it("кнопка «Импорт бутылки» создаёт новый профиль из выбранного JSON", async () => {
    const { app, backend } = await boot();
    const importNewBottle = vi.fn(async () => "office-c");
    backend.setGuiApi(makeGuiApi({ importNewBottle }));
    app.setProfileTransferHost({
      pickExport: async () => null,
      pickImport: async () => null,
      pickNewBottleImport: async () => "C:\\transfer\\office-c.json",
    });
    app.mountApp({ once: true });
    await until(() => {
      expect(gridIds()).toHaveLength(2);
    });

    document.querySelector<HTMLButtonElement>("#import-bottle-open")?.click();
    await until(() => {
      expect(document.querySelector("#toast")?.textContent).toContain(
        "Бутылка office-c импортирована",
      );
    });
    expect(importNewBottle).toHaveBeenCalledWith("C:\\transfer\\office-c.json");
  });

  it("импорт новой бутылки не вызывает команду при отмене выбора файла", async () => {
    const { app, backend } = await boot();
    const importNewBottle = vi.fn(async () => "office-c");
    backend.setGuiApi(makeGuiApi({ importNewBottle }));
    app.setProfileTransferHost({
      pickExport: async () => null,
      pickImport: async () => null,
      pickNewBottleImport: async () => null,
    });
    app.mountApp({ once: true });
    await until(() => {
      expect(gridIds()).toHaveLength(2);
    });

    document.querySelector<HTMLButtonElement>("#import-bottle-open")?.click();
    await app.performNewBottleImport();
    expect(importNewBottle).not.toHaveBeenCalled();
  });

  it("построчный импорт не записывает файл при отмене предпросмотра", async () => {
    const { app, backend } = await boot();
    const importBottle = vi.fn(async () => ({
      kind: "config" as const,
      updated: 0,
      requires_confirmation: true,
      description: "текстовый VPN-конфиг",
    }));
    backend.setGuiApi(makeGuiApi({ importBottle }));
    const confirmBottleImport = vi.fn(async () => false);
    app.setProfileTransferHost({
      pickExport: async () => null,
      pickImport: async () => null,
      pickBottleImport: async () => "C:\\transfer\\console_client.ini",
      confirmBottleImport,
    });

    await app.performBottleImport("office-a");
    expect(confirmBottleImport).toHaveBeenCalledWith(
      "Заменить данные бутылки «office-a»? Импорт: текстовый VPN-конфиг. " +
        "Локальные логины, пароли и PIN сохранятся.",
    );
    expect(importBottle).toHaveBeenCalledTimes(1);
    expect(importBottle).toHaveBeenCalledWith(
      "office-a",
      "C:\\transfer\\console_client.ini",
      false,
    );
  });

  it("построчный JSON-импорт подтверждается и обновляет только выбранную бутылку", async () => {
    const { app, backend } = await boot();
    const importBottle = vi.fn(async (_id: string, _path: string, overwrite: boolean) => ({
      kind: "profile" as const,
      updated: overwrite ? 1 : 0,
      requires_confirmation: !overwrite,
      description: "профиль «Офис»: конфиг, сертификаты, DNS и пробросы",
    }));
    backend.setGuiApi(makeGuiApi({ importBottle }));
    app.setProfileTransferHost({
      pickExport: async () => null,
      pickImport: async () => null,
      pickBottleImport: async () => "C:\\transfer\\office.json",
      confirmBottleImport: async () => true,
    });

    await app.performBottleImport("office-a");
    expect(importBottle).toHaveBeenNthCalledWith(
      2,
      "office-a",
      "C:\\transfer\\office.json",
      true,
    );
    expect(document.querySelector("#toast")?.textContent).toContain(
      "Импорт в бутылку office-a завершён",
    );
    expect(document.querySelector("#toast")?.textContent).toContain(
      "сертификаты, DNS и пробросы",
    );
  });
});
