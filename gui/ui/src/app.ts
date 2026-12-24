// Каркас приложения 0.4: общий список Linux-бутылок,
// вкладка «Диагностика», сетка бутылок из
// БД (работает без демона), статусы — push-событиями демона (замена
// поллинга; watchdog 30 с ловит тихий разрыв), командная панель демона
// (запуск/остановка/консоль). Список читает `list_bottles` из
// зашифрованного хранилища; старт/стоп идут через DaemonClient.

import { gui, isDaemonDown, setBottlesChangedListener } from "./backend";
import type {
  ApplianceInspectionWire,
  ApplianceTarget,
  DaemonEventWire,
  EventWire,
  RuntimeState,
} from "./ipc";
import {
  mountApplianceProgress,
  showApplianceProgress,
  type ApplianceProgressHandle,
} from "./appliance-progress";
import {
  mergeListStatus,
  renderBottleGrid,
  type BottleAction,
  type BottleRow,
} from "./list";
import { askCredentials } from "./creds";
import { mountAppContextMenu } from "./context-menu";
import { handleOtpEvent, mountOtpDialog, resetOtpDialog } from "./otp";
import { mountConsole, type ConsoleHandle } from "./console";
import { remediesForText, type Remedy } from "./remedies";
import { collectLogs, loadDoctor, renderDoctorChecks } from "./doctor";
import {
  installHotkeys,
  persistTab,
  restoreWindowState,
  showSettings,
} from "./settings";

export interface ProfileTransferHost {
  pickExport(): Promise<string | null>;
  /** Файл для экспорта одной выбранной бутылки. */
  pickBottleExport?(id: string): Promise<string | null>;
  pickImport(): Promise<string | null>;
  /** JSON одного профиля для создания новой бутылки. */
  pickNewBottleImport?(): Promise<string | null>;
  /** Файл для импорта в конкретную строку: VPN-конфиг или JSON профиля. */
  pickBottleImport?(): Promise<string | null>;
  /** Нативный диалог Tauri: WebView2 может молча отклонять window.confirm. */
  confirmImport?(message: string): Promise<boolean>;
  confirmBottleImport?(message: string): Promise<boolean>;
}

let profileTransferHost: ProfileTransferHost | null = null;

export function setProfileTransferHost(host: ProfileTransferHost): void {
  profileTransferHost = host;
}

/** API спавна демона (Rust-команда start_daemon), подменяется в тестах. */
export interface DaemonApi {
  start: () => Promise<void>;
  status: () => Promise<{ running: boolean; log_tail: string }>;
}

let daemonApi: DaemonApi | null = null;

export function setDaemonApi(api: DaemonApi): void {
  daemonApi = api;
}

/** Путь к папке логов последнего экспорта (для «Открыть папку»). */
let lastLogsPath: string | null = null;

/** Адаптер «Открыть папку» (Tauri opener; подменяется в тестах). */
let revealInDir: ((path: string) => Promise<void>) | null = null;

export function setRevealInDir(fn: (path: string) => Promise<void>): void {
  revealInDir = fn;
}

/** Интервал watchdog'а демона (замена поллинга статусов, спека §5). */
export const WATCHDOG_MS = 30_000;

export type ToastKind = "error" | "success";

/** Время жизни тоста: обычный — 8 с, с кнопками решений — дольше. */
const TOAST_MS = 8000;
const TOAST_REMEDY_MS = 20000;

let toastTimer = 0;

/**
 * Показывает тост (ошибки дословно от демона, успехи — кратко).
 * `remedies` — кнопки решения известной проблемы (remedies.ts):
 * клик скрывает тост и выполняет действие.
 */
function showToast(
  message: string,
  kind: ToastKind = "error",
  remedies: Remedy[] = [],
  persistent = false,
): void {
  const toast = document.querySelector<HTMLElement>("#toast");
  if (toast === null) {
    return;
  }
  window.clearTimeout(toastTimer);
  toast.innerHTML = "";
  const text = document.createElement("span");
  text.className = "toast-text";
  text.textContent = message;
  toast.append(text);
  if (remedies.length > 0) {
    const actions = document.createElement("span");
    actions.className = "toast-actions";
    for (const remedy of remedies) {
      const button = document.createElement("button");
      button.type = "button";
      button.className = "toast-action";
      button.textContent = remedy.label;
      button.title = remedy.hint;
      button.addEventListener("click", () => {
        toast.hidden = true;
        executeRemedy(remedy);
      });
      actions.append(button);
    }
    toast.append(actions);
  }
  toast.className = kind === "success" ? "toast-success" : "toast-error";
  toast.hidden = false;
  if (!persistent) {
    toastTimer = window.setTimeout(() => {
      toast.hidden = true;
    }, remedies.length > 0 ? TOAST_REMEDY_MS : TOAST_MS);
  }
}

/** Подписчик на обновления строк сетки (tray-меню). */
let rowsNotifier: ((rows: BottleRow[]) => void) | null = null;

export function setRowsNotifier(fn: ((rows: BottleRow[]) => void) | null): void {
  rowsNotifier = fn;
}

/** Действие, выполняемое прямо сейчас: спиннер на кнопке строки. */
const pendingActions = new Map<string, BottleAction>();

/** Локальные запуски MSTSC: оранжевая заливка до остановки соответствующей бутылки. */
const rdpLaunchedIds = new Set<string>();

// До первого успешного daemonConnect демон считается недоступным: команды
// бутылкам нельзя отправлять со старым токеном, пока идёт автозапуск.
let daemonDown = true;

/** Один запуск демона на весь GUI: автозапуск, кнопка и remedy делят операцию. */
let daemonStart: Promise<void> | null = null;

/** Одно подтверждение и один Shutdown независимо от повторных кликов. */
let daemonStop: Promise<void> | null = null;

/** Одно обновление апплаенса на весь GUI: старт/диагностика/кнопка делят операцию. */
let applianceUpgrade: Promise<void> | null = null;

/** Последние строки (для перерисовки при событиях без запроса к БД). */
let rowsCache: BottleRow[] = [];

/** Последние профили из БД (merge с рантаймом при событиях). */
let profilesCache: Parameters<typeof mergeListStatus>[0] = [];

/** Снимок рантайма по id: наполняется push-событиями StateChanged. */
const runtimeCache = new Map<string, RuntimeState>();

/** Лента событий демона для консоли «Диагностики» (Task 17 читает). */
export const daemonLogFeed: EventWire[] = [];

/** Подписчик ленты журнала демона (консоль Диагностики, Task 17). */
let daemonLogListener: ((event: EventWire) => void) | null = null;

export function setDaemonLogListener(fn: ((event: EventWire) => void) | null): void {
  daemonLogListener = fn;
}

/**
 * Id активных бутылок (starting/up/degraded/stopping держат ресурсы) —
 * для текста подтверждения выхода из трея (0.3).
 */
export function activeBottleIds(): string[] {
  const ACTIVE = new Set(["starting", "up", "degraded", "stopping"]);
  return rowsCache.filter((row) => ACTIVE.has(row.state)).map((row) => row.id);
}

/** Демон недоступен? (для тестов и будущих экранов). */
export function isDaemonDownNow(): boolean {
  return daemonDown;
}

/** Перерисовка общей сетки, счётчика и командной панели. */
function renderAll(rows: BottleRow[]): void {
  for (const tab of document.querySelectorAll<HTMLButtonElement>(".tab")) {
    if (tab.dataset.screen === "env") {
      tab.textContent = `Бутылки · ${rows.length}`;
    }
  }
  renderBottleGrid(rows, daemonDown, pendingActions, {
    onAction: (id, action) => {
      void performBottleAction(id, action);
    },
    onRdp: (id, port) => {
      void performRdpLaunch(id, port);
    },
    onImport: (id) => {
      void performBottleImport(id);
    },
    onExport: (id) => {
      void performBottleExport(id);
    },
    onEdit: (id) => {
      const row = rowsCache.find((item) => item.id === id);
      gui()
        .openEditor(id, row?.state ?? null)
        .catch((error: unknown) => {
          showToast(error instanceof Error ? error.message : String(error));
        });
    },
    onCreds: (id) => {
      openCredsDialog(id);
    },
  });
  updateCmdBar(rows);
}

/**
 * Однократное обновление списка: `list_bottles` из БД + merge с
 * рантайм-кэшем событий. Ошибка «хранилище не разблокировано» —
 * тост; демон для списка не нужен (спека §3).
 */
export async function refreshBottles(): Promise<BottleRow[]> {
  try {
    profilesCache = await gui().listBottles();
  } catch (error) {
    showToast(error instanceof Error ? error.message : String(error));
    rowsCache = [];
    renderAll([]);
    return [];
  }
  return remerge();
}

/** Пересобирает строки из кэшей (профили БД + рантайм) и рисует. */
function remerge(): BottleRow[] {
  const rows = mergeListStatus(profilesCache, [...runtimeCache.values()]);
  const present = new Set(rows.map((row) => row.id));
  for (const id of rdpLaunchedIds) {
    if (!present.has(id)) {
      rdpLaunchedIds.delete(id);
    }
  }
  for (const row of rows) {
    const available = !daemonDown &&
      (row.state === "up" || row.state === "degraded") &&
      row.forwards.length > 0;
    if (!available) {
      rdpLaunchedIds.delete(row.id);
    }
    row.rdpLaunched = available && rdpLaunchedIds.has(row.id);
  }
  rowsCache = rows;
  renderAll(rows);
  rowsNotifier?.(rows);
  return rows;
}

/** Командная панель: статус демона, кнопки запуска/остановки, метка времени. */
function updateCmdBar(rows: BottleRow[]): void {
  const status = document.querySelector<HTMLElement>("#cmd-status");
  if (status !== null) {
    status.innerHTML = "";
    const dot = document.createElement("span");
    dot.className = daemonDown ? "dot dot-failed" : "dot dot-up";
    const active = rows.filter(
      (row) => row.state === "up" || row.state === "degraded",
    ).length;
    status.append(
      dot,
      document.createTextNode(
        daemonDown ? "демон остановлен" : `демон работает · активных: ${active}`,
      ),
    );
  }
  const start = document.querySelector<HTMLElement>("#cmd-daemon-start");
  if (start !== null) {
    start.hidden = !daemonDown;
  }
  const stop = document.querySelector<HTMLElement>("#cmd-daemon-stop");
  if (stop !== null) {
    stop.hidden = daemonDown;
  }
  const updated = document.querySelector<HTMLElement>("#cmd-updated");
  if (updated !== null) {
    updated.textContent = `обновлено ${new Date().toLocaleTimeString("ru-RU")}`;
  }
}

/** Push-событие демона: StateChanged обновляет строку, Log — ленту. */
export function handleDaemonEvent(event: DaemonEventWire): void {
  if ("StateChanged" in event) {
    const change = event.StateChanged;
    runtimeCache.set(change.id, {
      id: change.id,
      state: change.state,
      socks5: change.socks5,
      forwards: change.forwards,
    });
    // Причина failed/degraded лежит в detail — mergeListStatus ждёт
    // проводную форму; прямое присвоение точнее.
    if (change.detail !== null) {
      const live = runtimeCache.get(change.id);
      if (live !== undefined && typeof live.state === "string") {
        if (change.state === "failed") {
          live.state = { Failed: { reason: change.detail } };
        } else if (change.state === "degraded") {
          live.state = { Degraded: { reason: change.detail } };
        }
      }
    }
    remerge();
  } else if ("OtpRequested" in event || "OtpResolved" in event) {
    handleOtpEvent(event);
  } else {
    daemonLogFeed.push(event.Log);
    daemonLogListener?.(event.Log);
  }
}

/** Разрыв event-соединения: статусы неизвестны, watchdog поднимет. */
export function handleDaemonDisconnected(): void {
  resetOtpDialog();
  if (daemonDown) {
    return;
  }
  daemonDown = true;
  runtimeCache.clear();
  remerge();
}

/**
 * Watchdog (каждые WATCHDOG_MS): тихий разрыв без события ловится
 * отказом daemonStats; поднявшийся демон — переподключением и
 * полной синхронизацией профилей.
 */
export async function daemonWatchdog(): Promise<void> {
  try {
    await gui().daemonStats();
    if (daemonDown) {
      daemonDown = false;
      try {
        await gui().daemonConnect();
        await ensureApplianceCompatible();
      } catch (error) {
        daemonDown = true;
        showToast(error instanceof Error ? error.message : String(error));
      }
    }
    remerge();
  } catch {
    handleDaemonDisconnected();
  }
}

/**
 * Старт/стоп бутылки через DaemonClient; на время вызова — спиннер
 * на кнопке строки. Креды демон уже имеет из синхронизации (спека §5) —
 * диалог логина при старте больше не нужен.
 */
export async function performBottleAction(
  id: string,
  action: BottleAction,
): Promise<void> {
  pendingActions.set(id, action);
  renderAll(rowsCache);
  try {
    if (action === "start") {
      // Если автообновление уже идёт, не запускаем второй переимпорт.
      if (applianceUpgrade !== null) {
        await applianceUpgrade;
      }
      try {
        await gui().startBottle(id);
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        if (!isApplianceIncompatible(message)) {
          throw error;
        }
        const updated = await ensureApplianceCompatible();
        if (!updated) {
          return;
        }
        await gui().startBottle(id);
      }
    } else {
      await gui().stopBottle(id);
    }
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    showToast(message, "error", remediesForText(message, id));
  } finally {
    pendingActions.delete(id);
    renderAll(rowsCache);
  }
}

/** Открывает системный RDP-клиент на порту, полученном из живого StateChanged. */
export async function performRdpLaunch(id: string, port: number): Promise<void> {
  try {
    await gui().launchRdp(id, port);
    rdpLaunchedIds.add(id);
    remerge();
  } catch (error) {
    showToast(error instanceof Error ? error.message : String(error));
  }
}

/** Экспортирует одну строку в JSON, совместимый с кнопкой «Импорт бутылки». */
export async function performBottleExport(id: string): Promise<void> {
  const host = profileTransferHost;
  if (host?.pickBottleExport === undefined) {
    return;
  }
  if (!confirmAction(
    `Экспорт бутылки ${id} сохранит настройки, пробросы, сертификаты и встроенные криптографические ключи VPN. ` +
      "Логины, пароли и PIN не попадут в файл. Храните файл как конфиденциальный. Продолжить?",
  )) {
    return;
  }
  try {
    const path = await host.pickBottleExport(id);
    if (path === null) {
      return;
    }
    await gui().exportBottle(id, path);
    showToast(`Бутылка ${id} экспортирована. Файл: ${path}`, "success");
  } catch (error) {
    showToast(error instanceof Error ? error.message : String(error));
  }
}

/** Создаёт новую бутылку из переносимого JSON с одним профилем. */
export async function performNewBottleImport(): Promise<void> {
  const host = profileTransferHost;
  if (host?.pickNewBottleImport === undefined) {
    return;
  }
  try {
    const path = await host.pickNewBottleImport();
    if (path === null) {
      return;
    }
    const id = await gui().importNewBottle(path);
    showToast(
      `Бутылка ${id} импортирована. Введите учётные данные на этом ПК.`,
      "success",
    );
    await refreshBottles();
  } catch (error) {
    showToast(error instanceof Error ? error.message : String(error));
  }
}

/** Универсальный импорт в одну строку: текстовый VPN-конфиг или JSON профиля. */
export async function performBottleImport(id: string): Promise<void> {
  const host = profileTransferHost;
  if (host?.pickBottleImport === undefined) {
    return;
  }
  try {
    const path = await host.pickBottleImport();
    if (path === null) {
      return;
    }
    let outcome = await gui().importBottle(id, path, false);
    if (outcome.requires_confirmation) {
      const restartWarning = activeBottleIds().includes(id)
        ? "\nРаботающая бутылка применит изменения после перезапуска."
        : "";
      const confirmation =
        `Заменить данные бутылки «${id}»? Импорт: ${outcome.description}. ` +
        `Локальные логины, пароли и PIN сохранятся.${restartWarning}`;
      const confirmed = host.confirmBottleImport
        ? await host.confirmBottleImport(confirmation)
        : confirmAction(confirmation);
      if (!confirmed) {
        return;
      }
      outcome = await gui().importBottle(id, path, true);
    }
    showToast(
      `Импорт в бутылку ${id} завершён: ${outcome.description}.`,
      "success",
    );
    await refreshBottles();
  } catch (error) {
    showToast(error instanceof Error ? error.message : String(error));
  }
}

/**
 * «Логин и пароль» (пункт 9): модальный диалог обновления кредов
 * бутылки; сохранение — в зашифрованную БД с синхронизацией демону.
 * `thenStart` — после сохранения повторить запуск бутылки (кнопка
 * решения «нет сохранённого логина/пароля»).
 */
function openCredsDialog(id: string, opts?: { thenStart?: boolean }): void {
  void (async () => {
    try {
      const data = await gui().getBottle(id);
      if (data === null) {
        throw new Error(`бутылка не найдена: ${id}`);
      }
      const creds = await askCredentials(id, data);
      if (creds === null) {
        return;
      }
      await gui().updateBottleCredentials(id, creds);
      showToast(`Данные доступа бутылки ${id} сохранены`, "success");
      await refreshBottles();
      if (opts?.thenStart === true) {
        await performBottleAction(id, "start");
      }
    } catch (error) {
      showToast(error instanceof Error ? error.message : String(error));
    }
  })();
}

/**
 * Выполняет кнопку решения (remedies.ts): каждое действие — уже
 * существующий сценарий GUI (креды, upgrade аплаенса, запуск демона).
 */
export function executeRemedy(remedy: Remedy): void {
  switch (remedy.id) {
    case "creds":
      if (remedy.bottleId !== undefined) {
        openCredsDialog(remedy.bottleId, { thenStart: true });
      }
      break;
    case "appliance-reset":
      void onApplianceUpgrade(true);
      break;
    case "appliance-upgrade":
      void onApplianceUpgrade(false);
      break;
    case "daemon-start":
      void onStartDaemon();
      break;
  }
}

/** «Запустить демона»: повторные вызовы ждут уже идущий запуск. */
export function onStartDaemon(): Promise<void> {
  if (daemonStart === null) {
    daemonStart = startDaemon().finally(() => {
      daemonStart = null;
    });
  }
  return daemonStart;
}

/** Спавн pogrebok-daemon, затем подключение и sync с новым токеном. */
async function startDaemon(): Promise<void> {
  if (daemonApi === null) {
    return;
  }
  let connected = false;
  try {
    await daemonApi.start();
    await gui().daemonConnect();
    daemonDown = false;
    connected = true;
  } catch (error) {
    showToast(error instanceof Error ? error.message : String(error));
  }
  await refreshBottles();
  if (connected) {
    await ensureApplianceCompatible();
  }
}

/** «Остановить демона»: Shutdown — бутылки останавливаются, демон гаснет. */
export function onDaemonStop(): Promise<void> {
  if (daemonStop !== null) {
    return daemonStop;
  }
  daemonStop = (async () => {
    if (
      !confirmAction(
        "Остановить все бутылки и завершить демона? " +
          "Запустить его снова можно кнопкой «Запустить демона».",
      )
    ) {
      return;
    }
    try {
      await gui().stopDaemon();
      handleDaemonDisconnected();
      showToast("Демон остановлен; бутылки и пробросы остановлены", "success");
    } catch (error) {
      showToast(error instanceof Error ? error.message : String(error));
    }
  })().finally(() => {
    daemonStop = null;
  });
  return daemonStop;
}

/** Переключение экранов: активный таб + видимость секций. */
export function switchScreen(screen: string): void {
  const activeScreen = screen;
  for (const tab of document.querySelectorAll<HTMLButtonElement>(".tab")) {
    tab.classList.toggle("active", tab.dataset.screen === activeScreen);
  }
  const sectionId = activeScreen === "env" ? "screen-bottles" : `screen-${activeScreen}`;
  for (const section of document.querySelectorAll<HTMLElement>(".screen")) {
    section.hidden = section.id !== sectionId;
  }
  if (activeScreen === "doctor") {
    mountDoctorConsole();
    loadDoctor().catch((error: unknown) => {
      showToast(error instanceof Error ? error.message : String(error));
    });
  } else {
    destroyDoctorConsole();
  }
  if (activeScreen === "env") {
    renderAll(rowsCache);
  }
  // Вкладка — часть состояния окна (ui.tab), восстанавливается при запуске.
  try {
    persistTab(gui(), activeScreen);
  } catch {
    // Мост ещё не привязан (монтирование до разблокировки) — не страшно.
  }
}

/** Диалог настроек (Task 18): смена мастер-пароля + папка данных. */
function openSettingsDialog(): void {
  showSettings({
    changePassword: (oldPassword, newPassword) =>
      gui().changePassword(oldPassword, newPassword),
    dataDir: () => gui().dataDir(),
    openDataDir: async (path) => {
      if (revealInDir !== null) {
        await revealInDir(path);
      }
    },
    onInfo: (message) => showToast(message, "success"),
    onError: (message) => showToast(message),
  });
}

/** Консоль Диагностики (Task 17): живёт, только пока вкладка открыта. */
let doctorConsole: ConsoleHandle | null = null;

function mountDoctorConsole(): void {
  if (doctorConsole !== null) {
    return;
  }
  const rootEl = document.querySelector<HTMLElement>("#screen-doctor");
  if (rootEl === null) {
    return;
  }
  doctorConsole = mountConsole(rootEl, {
    daemonFeed: () => [...daemonLogFeed],
    guiRecent: () => gui().guiLogRecent(),
    onDaemonEvent: (fn) => {
      setDaemonLogListener(fn);
      return () => setDaemonLogListener(null);
    },
    stats: () => gui().daemonStats(),
    onRemedy: (remedy) => {
      executeRemedy(remedy);
    },
  });
}

function destroyDoctorConsole(): void {
  doctorConsole?.destroy();
  doctorConsole = null;
}

/** «Собрать логи (ZIP)»: путь — тостом; папка открывается соседней кнопкой. */
async function onCollectLogs(): Promise<void> {
  try {
    lastLogsPath = await collectLogs();
    showToast(`Логи собраны: ${lastLogsPath}`, "success");
  } catch (error) {
    showToast(error instanceof Error ? error.message : String(error));
  }
}

/** Открывает папку журналов из командной панели или контекстного меню. */
export async function openLogsDirectory(): Promise<void> {
  try {
    const dir = await gui().logsDir();
    if (revealInDir !== null) {
      await revealInDir(dir);
    }
  } catch (error) {
    showToast(error instanceof Error ? error.message : String(error));
  }
}

/** Подтверждение разрушительных действий; подменяется в тестах. */
let confirmAction: (message: string) => boolean = (message) =>
  window.confirm(message);

export function setConfirmAction(fn: (message: string) => boolean): void {
  confirmAction = fn;
}

/**
 * «Обновить аплаенс» / «Сбросить аплаенс»: служебные команды демона.
 * Текстовая проверка остаётся только резервным триггером при ручном старте.
 */
function isApplianceIncompatible(message: string): boolean {
  return message.toLowerCase().includes("апплайенс несовместим");
}

function applianceTitle(target: ApplianceTarget): string {
  return target === "Main" ? "основной апплайенс" : "апплайенс NGate";
}

function targetForBottle(id: string): ApplianceTarget {
  const profile = profilesCache.find((row) => row.id === id);
  return profile?.protocol === "ngate" ? "Ngate" : "Main";
}

function activeForTarget(target: ApplianceTarget, all = false): string[] {
  return activeBottleIds().filter((id) => all || targetForBottle(id) === target);
}

function requiresManualStart(id: string): boolean {
  return profilesCache.find((row) => row.id === id)?.otp === true;
}

/** Общий single-flight GUI; демон дополнительно сериализует WSL-операции. */
async function runApplianceOperation(operation: () => Promise<void>): Promise<boolean> {
  if (applianceUpgrade !== null) {
    try {
      await applianceUpgrade;
      return true;
    } catch {
      return false;
    }
  }
  const task = operation();
  applianceUpgrade = task;
  try {
    await task;
    return true;
  } catch (error) {
    showToast(error instanceof Error ? error.message : String(error));
    return false;
  } finally {
    if (applianceUpgrade === task) {
      applianceUpgrade = null;
    }
  }
}

/**
 * Независимое обновление целей: остановка → переимпорт → handshake/Status →
 * восстановление. Процент меняется только после фактических переходов этапов.
 */
async function updateAppliancesAndRestore(
  force: boolean,
  inspections: ApplianceInspectionWire[],
  progress: ApplianceProgressHandle,
): Promise<void> {
  progress.setInspections(inspections);
  const targets = force
    ? (["Main"] as ApplianceTarget[])
    : inspections
        .filter((item) => item.status === "Outdated" || item.status === "Incompatible")
        .map((item) => item.target);
  const failures = inspections
    .filter((item) => item.status === "ProbeFailed")
    .map((item) => item.detail ?? `не удалось проверить ${applianceTitle(item.target)}`);
  let manualStarts = 0;
  const segment = 90 / Math.max(1, targets.length);

  for (const [index, target] of targets.entries()) {
    const base = 5 + index * segment;
    const ids = activeForTarget(target, force);
    const stopped: string[] = [];
    let importStarted = false;
    progress.target(target, "active", "Останавливаю зависимые бутылки");
    progress.stage(base, `Подготавливаю ${applianceTitle(target)}…`);
    try {
      for (const id of ids) {
        pendingActions.set(id, "stop");
        renderAll(rowsCache);
        try {
          await gui().stopBottle(id);
          stopped.push(id);
        } catch (error) {
          const message = error instanceof Error ? error.message : String(error);
          throw new Error(`не удалось остановить бутылку ${id}: ${message}`);
        } finally {
          pendingActions.delete(id);
          renderAll(rowsCache);
        }
      }

      progress.target(target, "active", "Импортирую новый rootfs");
      progress.stage(
        base + segment * 0.2,
        `Обновляю ${applianceTitle(target)}. Это может занять несколько минут…`,
      );
      importStarted = true;
      await gui().upgradeAppliance(force, target);

      progress.target(target, "active", "Проверяю версию и соединение");
      progress.stage(base + segment * 0.7, `Проверяю ${applianceTitle(target)}…`);
      const checks = await gui().inspectAppliances();
      const verified = checks.find((item) => item.target === target);
      if (verified?.status !== "Compatible") {
        throw new Error(
          verified?.detail ?? `после обновления ${applianceTitle(target)} всё ещё несовместим`,
        );
      }

      progress.target(target, "active", "Восстанавливаю бутылки");
      progress.stage(base + segment * 0.85, "Восстанавливаю бутылки, работавшие до обновления…");
      await refreshBottles();
      let targetNeedsManual = false;
      for (const id of ids) {
        if (requiresManualStart(id)) {
          targetNeedsManual = true;
          manualStarts += 1;
          continue;
        }
        pendingActions.set(id, "start");
        renderAll(rowsCache);
        try {
          await gui().startBottle(id);
        } catch (error) {
          targetNeedsManual = true;
          manualStarts += 1;
          const message = error instanceof Error ? error.message : String(error);
          showToast(
            `Апплайенс обновлён, но бутылка ${id} не запустилась: ${message}`,
            "error",
            remediesForText(message, id),
          );
        } finally {
          pendingActions.delete(id);
          renderAll(rowsCache);
        }
      }
      progress.target(
        target,
        targetNeedsManual ? "manual" : "done",
        targetNeedsManual
          ? "Обновлён; часть бутылок нужно запустить вручную"
          : "Обновлён и проверен",
      );
      progress.stage(base + segment, `${applianceTitle(target)} обновлён`);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      failures.push(`${applianceTitle(target)}: ${message}`);
      progress.target(target, "error", message);
      // Если unregister ещё не начинался, старый appliance остался на месте:
      // возвращаем уже остановленные бутылки в исходное состояние.
      if (!importStarted) {
        for (const id of stopped) {
          if (requiresManualStart(id)) {
            continue;
          }
          try {
            await gui().startBottle(id);
          } catch (restoreError) {
            const detail = restoreError instanceof Error
              ? restoreError.message
              : String(restoreError);
            showToast(`Не удалось восстановить бутылку ${id}: ${detail}`);
          }
        }
      }
    } finally {
      for (const id of ids) {
        pendingActions.delete(id);
      }
      renderAll(rowsCache);
    }
  }

  await gui().doctor().then(renderDoctorChecks).catch(() => undefined);
  if (failures.length > 0) {
    const message = failures.join("\n");
    progress.finish({
      error: message,
      retry: () => {
        void ensureApplianceCompatible(true);
      },
    });
    throw new Error(message);
  }

  progress.finish({
    message: manualStarts > 0
      ? "Апплайенсы обновлены; часть бутылок ждёт ручного запуска"
      : "Все апплайенсы обновлены и проверены",
  });
  showToast(
    manualStarts > 0
      ? `Апплайенсы обновлены. Запустите вручную бутылок: ${manualStarts}`
      : "Апплайенсы обновлены и проверены",
    "success",
  );
}

/** Автосверка при daemonConnect; ручной вызов дополнительно сообщает о no-op. */
async function ensureApplianceCompatible(manual = false): Promise<boolean> {
  return runApplianceOperation(async () => {
    // Фоновая проверка невидима, пока не доказана необходимость обновления.
    // Ручная проверка показывает этапы сразу, включая ошибку и no-op.
    let progress = manual ? showApplianceProgress() : null;
    let inspections: ApplianceInspectionWire[];
    try {
      inspections = await gui().inspectAppliances();
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      progress?.finish({
        error: message,
        retry: () => {
          void ensureApplianceCompatible(true);
        },
      });
      throw error;
    }
    const needsUpdate = inspections.some(
      (item) => item.status === "Outdated" || item.status === "Incompatible",
    );
    if (!needsUpdate) {
      const failed = inspections.find((item) => item.status === "ProbeFailed");
      if (failed !== undefined) {
        const message = failed.detail ?? `не удалось проверить ${applianceTitle(failed.target)}`;
        progress?.setInspections(inspections);
        progress?.finish({
          error: message,
          retry: () => {
            void ensureApplianceCompatible(true);
          },
        });
        throw new Error(message);
      }
      progress?.dismiss();
      if (manual) {
        showToast("Оба апплайенса актуальны", "success");
      }
      return;
    }
    progress ??= showApplianceProgress();
    await updateAppliancesAndRestore(false, inspections, progress);
  });
}

async function onApplianceUpgrade(force: boolean): Promise<void> {
  if (
    force &&
    !confirmAction(
      "Сброс аплаенса остановит все бутылки, перезапустит WSL " +
        "(все его дистрибутивы) и переустановит основной апплайенс с нуля. Продолжить?",
    )
  ) {
    return;
  }
  if (!force) {
    await ensureApplianceCompatible(true);
    await loadDoctor().catch(() => undefined);
    return;
  }
  await runApplianceOperation(async () => {
    const inspections: ApplianceInspectionWire[] = [{
      target: "Main",
      status: "Incompatible",
      current_version: null,
      required_version: null,
      detail: null,
    }];
    const progress = showApplianceProgress(inspections);
    await updateAppliancesAndRestore(true, inspections, progress);
  });
  await loadDoctor().catch(() => undefined);
}

/** Экспорт переносимого файла: предупреждаем, что встроенные ключи сохраняются. */
async function onProfilesExport(): Promise<void> {
  if (profileTransferHost === null) {
    return;
  }
  if (!confirmAction(
    "Экспорт сохранит настройки, пробросы, сертификаты и встроенные криптографические ключи VPN. " +
      "Логины, пароли и PIN не попадут в файл. Храните файл как конфиденциальный. Продолжить?",
  )) {
    return;
  }
  try {
    const path = await profileTransferHost.pickExport();
    if (path === null) {
      return;
    }
    const count = await gui().exportProfiles(path);
    showToast(`Экспортировано профилей: ${count}. Файл: ${path}`, "success");
  } catch (error) {
    showToast(error instanceof Error ? error.message : String(error));
  }
}

/** Импорт: конфликты сначала показываются, обновление — только после подтверждения. */
async function onProfilesImport(): Promise<void> {
  if (profileTransferHost === null) {
    return;
  }
  try {
    const path = await profileTransferHost.pickImport();
    if (path === null) {
      return;
    }
    let outcome = await gui().importProfiles(path, false);
    if (outcome.requires_confirmation) {
      const active = activeBottleIds();
      const activeConflicts = outcome.conflicts.filter((id) => active.includes(id));
      const restartWarning = activeConflicts.length > 0
        ? `\nАктивные бутылки (${activeConflicts.join(", ")}) применят изменения после перезапуска.`
        : "";
      const confirmation =
        `Обновить существующие профили: ${outcome.conflicts.join(", ")}? ` +
        `Их локальные логины, пароли и PIN сохранятся.${restartWarning}`;
      const confirmed = profileTransferHost.confirmImport
        ? await profileTransferHost.confirmImport(confirmation)
        : confirmAction(confirmation);
      if (!confirmed) {
        return;
      }
      outcome = await gui().importProfiles(path, true);
    }
    showToast(
      `Импорт завершён: создано ${outcome.created}, обновлено ${outcome.updated}. ` +
        "Введите учётные данные на этом ПК.",
      "success",
    );
  } catch (error) {
    showToast(error instanceof Error ? error.message : String(error));
  }
}

/** Открыть редактор бутылки (окно ОС в Tauri, overlay в демо). */
function openEditorWindow(id: string | null, state: string | null): void {
  gui()
    .openEditor(id, state)
    .catch((error: unknown) => {
      showToast(error instanceof Error ? error.message : String(error));
    });
}

/**
 * Монтирует обработчики, делает первое подключение к демону и запускает
 * watchdog. `once: true` — только обработчики (тесты), без интервала.
 */
export function mountApp(options?: { once?: boolean }): { noop: boolean } {
  mountOtpDialog();
  mountApplianceProgress();
  for (const tab of document.querySelectorAll<HTMLButtonElement>(".tab")) {
    tab.addEventListener("click", () => {
      switchScreen(tab.dataset.screen ?? "env");
    });
  }
  document
    .querySelector<HTMLButtonElement>("#create-open")
    ?.addEventListener("click", () => {
      openEditorWindow(null, null);
    });
  document
    .querySelector<HTMLButtonElement>("#import-bottle-open")
    ?.addEventListener("click", () => {
      void performNewBottleImport();
    });
  document
    .querySelector<HTMLButtonElement>("#settings-profiles-export")
    ?.addEventListener("click", () => {
      if (document.querySelector<HTMLDialogElement>("#settings-dialog")?.open) {
        document.querySelector<HTMLButtonElement>("#settings-close")?.click();
      }
      void onProfilesExport();
    });
  document
    .querySelector<HTMLButtonElement>("#settings-profiles-import")
    ?.addEventListener("click", () => {
      if (document.querySelector<HTMLDialogElement>("#settings-dialog")?.open) {
        document.querySelector<HTMLButtonElement>("#settings-close")?.click();
      }
      void onProfilesImport();
    });
  document
    .querySelector<HTMLButtonElement>("#settings-open")
    ?.addEventListener("click", () => {
      openSettingsDialog();
    });
  // Горячие клавиши (спека §9): Ctrl+, настройки, Ctrl+L Диагностика,
  // F5 обновить список и статусы.
  installHotkeys({
    openSettings: openSettingsDialog,
    openDoctor: () => switchScreen("doctor"),
    refresh: () => {
      void refreshBottles();
      void daemonWatchdog();
    },
  });
  // Восстанавливаем только активную вкладку. Размер и положение окна после
  // разблокировки не меняем: автоматический resize мог увести его за экран.
  void restoreWindowState(gui())
    .then((savedTab) => {
      if (savedTab === "env" || savedTab === "doctor") {
        switchScreen(savedTab);
      }
    })
    .catch(() => undefined);
  // Мутации БД из окна редактора: тост + обновление сетки (Task 16).
  setBottlesChangedListener((payload) => {
    const messages = {
      created: `Бутылка ${payload.id} создана`,
      updated: `Профиль ${payload.id} обновлён`,
      deleted: `Бутылка ${payload.id} удалена`,
      imported: "Профили импортированы",
    } as const;
    showToast(messages[payload.action], "success");
    void refreshBottles();
  });
  document
    .querySelector<HTMLButtonElement>("#doctor-refresh")
    ?.addEventListener("click", () => {
      loadDoctor().catch((error: unknown) => {
        showToast(error instanceof Error ? error.message : String(error));
      });
    });
  document
    .querySelector<HTMLButtonElement>("#logs-export")
    ?.addEventListener("click", () => {
      void onCollectLogs();
    });
  document
    .querySelector<HTMLButtonElement>("#logs-open-dir")
    ?.addEventListener("click", () => {
      // «Открыть папку логов» — всегда доступна (спека §3.4).
      void openLogsDirectory();
    });
  document
    .querySelector<HTMLButtonElement>("#appliance-upgrade")
    ?.addEventListener("click", () => {
      void onApplianceUpgrade(false);
    });
  document
    .querySelector<HTMLButtonElement>("#appliance-reset")
    ?.addEventListener("click", () => {
      void onApplianceUpgrade(true);
    });
  document
    .querySelector<HTMLButtonElement>("#cmd-daemon-start")
    ?.addEventListener("click", () => {
      void onStartDaemon();
    });
  document
    .querySelector<HTMLButtonElement>("#cmd-daemon-stop")
    ?.addEventListener("click", () => {
      void onDaemonStop();
    });
  document
    .querySelector<HTMLButtonElement>("#cmd-console")
    ?.addEventListener("click", () => {
      switchScreen("doctor");
    });

  const appRoot = document.querySelector<HTMLElement>("#app");
  if (appRoot !== null) {
    mountAppContextMenu(appRoot, {
      onCreate: () => openEditorWindow(null, null),
      onImport: () => {
        void performNewBottleImport();
      },
      onRefresh: () => {
        void refreshBottles();
        void daemonWatchdog();
      },
      onDoctor: () => switchScreen("doctor"),
      onSettings: openSettingsDialog,
      onLogs: () => {
        void openLogsDirectory();
      },
      onDaemonStart: () => {
        void onStartDaemon();
      },
      onDaemonStop: () => {
        void onDaemonStop();
      },
    }, () => daemonDown);
  }

  // Первичное наполнение: список из БД (демон не нужен), затем попытка
  // подключения к демону (упавший — не блокирует список).
  void refreshBottles().then(async () => {
    try {
      await gui().daemonConnect();
      daemonDown = false;
      remerge();
      await ensureApplianceCompatible();
    } catch (error) {
      if (isDaemonDown(error)) {
        daemonDown = true;
        runtimeCache.clear();
        remerge();
        // Демон — часть приложения: после открытия GUI поднимаем его сами.
        // Если он уже работал, daemonConnect выше просто подключился к нему.
        if (daemonApi !== null) {
          await onStartDaemon();
        }
      } else {
        showToast(error instanceof Error ? error.message : String(error));
      }
    }
  });
  if (options?.once !== true) {
    window.setInterval(() => {
      void daemonWatchdog();
    }, WATCHDOG_MS);
  }
  return { noop: true };
}
