// Сетка бутылок главного окна (0.4): бутылка · статус · RDP · старт/стоп ·
// меню настроек строки (экспорт/импорт, изменение, логин и пароль).
// Merge профилей БД с
// рантайм-событиями демона по id; точечное обновление DOM по data-bottle-id
// (узлы живут между событиями — фокус и hover не сбрасываются).

import { protocolLabel, protocolSupportsCredentials } from "./protocols";
import type {
  BottleListRowWire,
  BottleStateWire,
  RuntimeState,
} from "./ipc";

/** Строка сетки: профиль БД + рантайм, слитые по id. */
export interface BottleRow {
  id: string;
  name: string;
  kind: "env" | "host";
  /** Проводное имя протокола env-бутылки; у host — null. */
  protocol: string | null;
  /** Сохранены ли логин/пароль в хранилище. */
  hasCredentials: boolean;
  /** Каноническое состояние: up/starting/…/degraded/failed/stopped. */
  state: string;
  /** Причина для degraded/failed (из рантайма), иначе — нет. */
  reason?: string;
  socks5: number | null;
  forwards: { port: number; target: string }[];
  /** MSTSC успешно запущен из Погребка; сбрасывается при остановке бутылки. */
  rdpLaunched?: boolean;
}

/** Каноническое имя состояния из проводной формы BottleState. */
export function canonicalState(state: BottleStateWire): string {
  if (typeof state === "string") {
    return state.toLowerCase();
  }
  if ("Degraded" in state) {
    return "degraded";
  }
  return "failed";
}

/** Причина деградации/отказа из проводной формы, если есть. */
export function stateReason(state: BottleStateWire): string | undefined {
  if (typeof state === "string") {
    return undefined;
  }
  return "Degraded" in state ? state.Degraded.reason : state.Failed.reason;
}

/** Русская подпись состояния; для degraded/failed — с причиной. */
export function stateLabel(state: string, reason?: string): string {
  const labels: Record<string, string> = {
    up: "работает",
    starting: "поднимается",
    stopping: "останавливается",
    stopped: "остановлена",
    degraded: "деградация",
    failed: "ошибка",
  };
  const base = labels[state] ?? state;
  return reason === undefined ? base : `${base}: ${reason}`;
}

/** Переходные состояния блокируют кнопки старт/стоп. */
export function bottleActionsLocked(state: string): boolean {
  return state === "starting" || state === "stopping";
}

/**
 * Сливает профили БД и рантайм-снимок демона по id: рантайм важнее —
 * из него состояние, SOCKS5-порт и пробросы. Бутылка в рантайме без
 * профиля (сирота) тоже показывается.
 */
export function mergeListStatus(
  bottles: BottleListRowWire[],
  runtime: RuntimeState[],
): BottleRow[] {
  const byId = new Map(runtime.map((state) => [state.id, state]));
  const rows: BottleRow[] = bottles.map((bottle) => {
    const live = byId.get(bottle.id);
    byId.delete(bottle.id);
    return {
      id: bottle.id,
      name: bottle.name,
      kind: bottle.kind,
      protocol: bottle.protocol,
      hasCredentials: bottle.has_credentials,
      state: live
        ? canonicalState(live.state)
        : (bottle.state?.toLowerCase() ?? "stopped"),
      reason: live === undefined ? undefined : stateReason(live.state),
      socks5: live?.socks5 ?? null,
      forwards: live?.forwards ?? [],
    };
  });
  // Сироты: рантайм есть, профиля нет.
  for (const live of byId.values()) {
    rows.push({
      id: live.id,
      name: "",
      kind: "env",
      protocol: null,
      hasCredentials: false,
      state: canonicalState(live.state),
      reason: stateReason(live.state),
      socks5: live.socks5,
      forwards: live.forwards,
    });
  }
  return rows;
}

/** Действие кнопки в строке бутылки. */
export type BottleAction = "start" | "stop";

export interface GridHandlers {
  onAction: (id: string, action: BottleAction) => void;
  /** Порт берётся из data-атрибута кнопки при клике, а не из старого DOM-узла. */
  onRdp: (id: string, port: number) => void;
  /** Экспорт одной бутылки в переносимый JSON без секретов. */
  onExport: (id: string) => void;
  /** Импорт VPN-конфига или JSON-профиля в эту строку. */
  onImport: (id: string) => void;
  onEdit: (id: string) => void;
  /** «Логин и пароль» (пункт 9): окно обновления кредов. */
  onCreds: (id: string) => void;
}

/** Мета-строка карточки: протокол/клиент, адреса, причина, креды. */
export function rowMeta(row: BottleRow, daemonDown: boolean): string {
  if (daemonDown) {
    return "демон выкл.";
  }
  const parts: string[] = [];
  if (row.kind === "env") {
    parts.push(protocolLabel(row.protocol));
  } else {
    parts.push("Legacy");
  }
  if (row.socks5 !== null) {
    parts.push(`socks5 :${row.socks5}`);
  }
  for (const forward of row.forwards) {
    parts.push(`:${forward.port}→${forward.target}`);
  }
  if (row.reason !== undefined) {
    parts.push(row.reason);
  }
  if (protocolSupportsCredentials(row.protocol) && row.hasCredentials) {
    parts.push("сохранён логин/пароль");
  }
  return parts.join(" · ");
}

/** CSS-класс пилюли состояния. */
export function statePillClass(state: string): string {
  const map: Record<string, string> = {
    up: "pill pill-up",
    starting: "pill pill-transit",
    stopping: "pill pill-transit",
    degraded: "pill pill-deg",
    failed: "pill pill-deg",
    stopped: "pill pill-down",
  };
  return map[state] ?? "pill pill-down";
}

/**
 * Точечно обновляет сетку в `#bottle-grid`: узлы строк живут между
 * обновлениями (ключ — data-bottle-id), порядок выравнивается append'ом.
 * `daemonDown` гасит старт/стоп у всех строк; `pending` — спиннер
 * действия по id.
 */
export function renderBottleGrid(
  rows: BottleRow[],
  daemonDown: boolean,
  pending: ReadonlyMap<string, BottleAction>,
  handlers: GridHandlers,
): void {
  const grid = document.querySelector<HTMLElement>("#bottle-grid");
  if (grid === null) {
    return;
  }
  installRowMenuOutsideClick();
  const empty = document.querySelector<HTMLElement>("#grid-empty");
  if (empty !== null) {
    empty.hidden = rows.length !== 0;
  }
  const existing = new Map<string, HTMLElement>();
  for (const child of grid.querySelectorAll<HTMLElement>(".grid-row")) {
    if (child.dataset.bottleId !== undefined) {
      existing.set(child.dataset.bottleId, child);
    }
  }
  for (const row of rows) {
    let item = existing.get(row.id);
    if (item === undefined) {
      item = buildGridRow(row, handlers);
    } else {
      existing.delete(row.id);
    }
    updateGridRow(item, row, daemonDown, pending.get(row.id) ?? null);
    grid.append(item);
  }
  for (const stale of existing.values()) {
    stale.remove();
  }
}

type GridIcon = "settings" | "export" | "import" | "edit" | "credentials" | "start" | "stop" | "rdp" | "wait";

/** Маленькие SVG-иконки рисуются локально, без внешнего icon-font. */
function gridIcon(name: GridIcon): SVGSVGElement {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.8");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("aria-hidden", "true");
  svg.classList.add("row-menu-icon");
  const paths: Record<GridIcon, string> = {
    settings: '<circle cx="12" cy="12" r="3"/><path d="M12 2v3m0 14v3M2 12h3m14 0h3M4.9 4.9 7 7m10 10 2.1 2.1M19.1 4.9 17 7M7 17l-2.1 2.1"/><circle cx="12" cy="12" r="7"/>',
    export: '<path d="M12 15V3m-5 5 5-5 5 5M5 15v5h14v-5"/>',
    import: '<path d="M12 3v12m-5-5 5 5 5-5M5 15v5h14v-5"/>',
    edit: '<path d="M12 20h9M16.5 3.5a2.1 2.1 0 0 1 3 3L8 18l-4 1 1-4Z"/>',
    credentials: '<circle cx="8" cy="15" r="4"/><path d="m11 12 9-9m-4 4 3 3m-6 0 3 3"/>',
    start: '<path d="m8 5 11 7-11 7Z" fill="currentColor" stroke="none"/>',
    stop: '<rect x="6" y="6" width="12" height="12" rx="2" fill="currentColor" stroke="none"/>',
    rdp: '<rect x="3" y="4" width="18" height="13" rx="2"/><path d="M8 21h8m-4-4v4"/>',
    wait: '<circle cx="12" cy="12" r="9"/><path d="M12 7v5l3 2"/>',
  };
  svg.innerHTML = paths[name];
  return svg;
}

function setGridButtonContent(
  button: HTMLButtonElement,
  icon: GridIcon,
  label: string,
): void {
  const view = `${icon}:${label}`;
  if (button.dataset.view === view) {
    return;
  }
  button.dataset.view = view;
  const text = document.createElement("span");
  text.className = "grid-btn-label";
  text.textContent = label;
  button.replaceChildren(gridIcon(icon), text);
}

function rowMenuAction(
  role: "export" | "import" | "edit" | "creds",
  label: string,
  icon: GridIcon,
  title: string,
  action: () => void,
): HTMLButtonElement {
  const button = document.createElement("button");
  button.type = "button";
  button.className = "row-menu-item";
  button.dataset.role = role;
  button.title = title;
  const text = document.createElement("span");
  text.textContent = label;
  button.append(gridIcon(icon), text);
  button.addEventListener("click", () => {
    const details = button.closest<HTMLDetailsElement>("details.row-settings");
    if (details !== null) {
      details.open = false;
    }
    action();
  });
  return button;
}

function buildRowSettings(row: BottleRow, handlers: GridHandlers): HTMLDetailsElement {
  const details = document.createElement("details");
  details.className = "row-settings";
  details.dataset.role = "settings";
  const summary = document.createElement("summary");
  summary.className = "grid-btn row-settings-toggle";
  summary.dataset.role = "settings-toggle";
  summary.title = "Настройки бутылки";
  summary.setAttribute("aria-label", `Настройки бутылки ${row.name || row.id}`);
  summary.append(gridIcon("settings"));
  const menu = document.createElement("div");
  menu.className = "row-settings-menu";
  menu.setAttribute("aria-label", "Действия с бутылкой");
  menu.append(
    rowMenuAction("export", "Экспорт", "export", "Экспортировать бутылку в JSON без логинов, паролей и PIN", () => handlers.onExport(row.id)),
    rowMenuAction("import", "Импорт", "import", "Импортировать VPN-конфиг или JSON-профиль в эту бутылку", () => handlers.onImport(row.id)),
    rowMenuAction("edit", "Изменить", "edit", "Изменить настройки бутылки", () => handlers.onEdit(row.id)),
    rowMenuAction("creds", "Логин и пароль", "credentials", "Настроить логины и пароли VPN и RDP", () => handlers.onCreds(row.id)),
  );
  details.append(summary, menu);
  details.addEventListener("toggle", () => {
    if (!details.open) {
      return;
    }
    for (const other of document.querySelectorAll<HTMLDetailsElement>("details.row-settings[open]")) {
      if (other !== details) {
        other.open = false;
      }
    }
  });
  details.addEventListener("keydown", (event) => {
    if (event.key === "Escape" && details.open) {
      details.open = false;
      summary.focus();
    }
  });
  return details;
}

let rowMenuOutsideClickInstalled = false;
function installRowMenuOutsideClick(): void {
  if (rowMenuOutsideClickInstalled) {
    return;
  }
  rowMenuOutsideClickInstalled = true;
  document.addEventListener("click", (event) => {
    const target = event.target;
    if (!(target instanceof Node)) {
      return;
    }
    for (const details of document.querySelectorAll<HTMLDetailsElement>("details.row-settings[open]")) {
      if (!details.contains(target)) {
        details.open = false;
      }
    }
  });
}

function buildGridRow(row: BottleRow, handlers: GridHandlers): HTMLElement {
  const item = document.createElement("div");
  item.className = "grid-row";
  item.dataset.bottleId = row.id;

  const main = document.createElement("span");
  main.className = "grid-main";
  const indicator = document.createElement("span");
  indicator.className = "grid-bottle-dot";
  indicator.dataset.role = "bottle-indicator";
  indicator.setAttribute("aria-hidden", "true");
  const mainText = document.createElement("span");
  mainText.className = "grid-main-text";
  const name = document.createElement("span");
  name.className = "grid-name";
  const meta = document.createElement("span");
  meta.className = "grid-meta";
  mainText.append(name, meta);
  main.append(indicator, mainText);

  const pill = document.createElement("span");
  pill.className = "pill pill-down";
  pill.dataset.role = "state";

  const rdp = document.createElement("button");
  rdp.type = "button";
  rdp.className = "grid-btn";
  rdp.dataset.role = "rdp";
  setGridButtonContent(rdp, "rdp", "RDP");
  rdp.addEventListener("click", () => {
    const port = Number(rdp.dataset.port);
    if (Number.isInteger(port) && port > 0) {
      handlers.onRdp(row.id, port);
    }
  });

  const action = document.createElement("button");
  action.type = "button";
  action.dataset.role = "action";
  action.addEventListener("click", () => {
    const kind = action.dataset.action === "stop" ? "stop" : "start";
    handlers.onAction(row.id, kind);
  });

  const settings = buildRowSettings(row, handlers);

  item.append(main, pill, rdp, action, settings);
  return item;
}

function updateGridRow(
  item: HTMLElement,
  row: BottleRow,
  daemonDown: boolean,
  pending: BottleAction | null,
): void {
  const name = item.querySelector<HTMLElement>(".grid-name");
  if (name !== null) {
    name.textContent = row.name === "" ? row.id : row.name;
    name.title = row.id;
  }
  const meta = item.querySelector<HTMLElement>(".grid-meta");
  if (meta !== null) {
    meta.textContent = rowMeta(row, daemonDown);
  }
  const indicator = item.querySelector<HTMLElement>("[data-role=bottle-indicator]");
  if (indicator !== null) {
    const indicatorState = daemonDown ? "muted" : row.state;
    indicator.className = `grid-bottle-dot grid-bottle-dot-${indicatorState}`;
    indicator.title = daemonDown ? "Демон остановлен" : stateLabel(row.state, row.reason);
  }
  const pill = item.querySelector<HTMLElement>("[data-role=state]");
  if (pill !== null) {
    pill.className = statePillClass(row.state);
    pill.textContent = daemonDown ? "—" : row.state;
    if (!daemonDown && row.reason !== undefined) {
      pill.title = row.reason;
    } else {
      pill.removeAttribute("title");
    }
  }

  const rdp = item.querySelector<HTMLButtonElement>("[data-role=rdp]");
  if (rdp !== null) {
    const running = row.state === "up" || row.state === "degraded";
    const forward = row.forwards[0];
    const available = !daemonDown && running && forward !== undefined;
    rdp.disabled = !available;
    rdp.classList.toggle("off", !available);
    const launched = available && row.rdpLaunched === true;
    rdp.classList.toggle("rdp-active", launched);
    rdp.setAttribute("aria-pressed", String(launched));
    if (available) {
      rdp.dataset.port = String(forward.port);
      rdp.title = launched
        ? `RDP запущен · 127.0.0.1:${forward.port} → ${forward.target}`
        : `127.0.0.1:${forward.port} → ${forward.target}`;
    } else {
      delete rdp.dataset.port;
      rdp.title =
        row.forwards.length === 0
          ? "Сначала поднимите бутылку с TCP-пробросом"
          : "RDP доступен только для работающей бутылки";
    }
  }

  const action = item.querySelector<HTMLButtonElement>("[data-role=action]");
  if (action !== null) {
    const running = row.state === "up" || row.state === "degraded";
    const locked = bottleActionsLocked(row.state) || pending !== null;
    action.dataset.action = running ? "stop" : "start";
    action.classList.remove("go", "halt", "off");
    if (daemonDown) {
      setGridButtonContent(action, "start", "Старт");
      action.classList.add("off");
      action.title = "демон не запущен";
      action.disabled = true;
    } else if (pending !== null) {
      setGridButtonContent(action, "wait", "ждите…");
      action.classList.add("off");
      action.title = "";
      action.disabled = true;
    } else if (locked) {
      setGridButtonContent(action, running ? "stop" : "start", running ? "Стоп" : "Старт");
      action.classList.add("off");
      action.title = "идёт переход состояния";
      action.disabled = true;
    } else if (running) {
      setGridButtonContent(action, "stop", "Стоп");
      action.classList.add("halt");
      action.title = "";
      action.disabled = false;
    } else {
      setGridButtonContent(action, "start", "Старт");
      action.classList.add("go");
      action.title = "";
      action.disabled = false;
    }
  }

  const creds = item.querySelector<HTMLButtonElement>("[data-role=creds]");
  if (creds !== null) {
    creds.disabled = false;
    creds.classList.remove("off");
    creds.title = row.kind === "env" && row.protocol === "wireguard"
      ? "Настроить сохранённые данные RDP"
      : "Настроить логины и пароли VPN и RDP";
  }
}
