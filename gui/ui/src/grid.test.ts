// Тесты сетки бутылок: рендер без демона, меню действий строки,
// оранжевые состояния RDP, спиннер действия и точечное обновление узлов.

import { beforeEach, describe, expect, it, vi } from "vitest";
import { renderBottleGrid, type BottleRow, type GridHandlers } from "./list";

const row = (over: Partial<BottleRow>): BottleRow => ({
  id: "office-a",
  name: "Офис А",
  kind: "env",
  protocol: "wireguard",
  hasCredentials: false,
  state: "stopped",
  socks5: null,
  forwards: [],
  ...over,
});

function mount(): HTMLElement {
  document.body.innerHTML = `
    <div id="bottle-grid"></div>
    <p id="grid-empty" hidden></p>`;
  return document.querySelector<HTMLElement>("#bottle-grid")!;
}

function handlers(over: Partial<GridHandlers> = {}): GridHandlers {
  return {
    onAction: vi.fn(),
    onRdp: vi.fn(),
    onExport: vi.fn(),
    onImport: vi.fn(),
    onEdit: vi.fn(),
    onCreds: vi.fn(),
    ...over,
  };
}

const cell = (item: Element, role: string): HTMLButtonElement =>
  item.querySelector<HTMLButtonElement>(`[data-role=${role}]`)!;

beforeEach(() => {
  document.body.innerHTML = "";
});

describe("renderBottleGrid", () => {
  it("без демона: мета «демон выкл.», Старт погашен (.off + disabled)", () => {
    mount();
    renderBottleGrid([row({})], true, new Map(), handlers());

    const item = document.querySelector<HTMLElement>(".grid-row")!;
    expect(item.querySelector(".grid-meta")!.textContent).toBe("демон выкл.");
    const action = cell(item, "action");
    expect(action.classList.contains("off")).toBe(true);
    expect(action.disabled).toBe(true);
    expect(action.title).toBe("демон не запущен");
    // Пилюля без ложного состояния.
    expect(item.querySelector("[data-role=state]")!.textContent).toBe("—");
  });

  it("«Логин и пароль» доступна у WireGuard для настройки RDP", () => {
    mount();
    const onCreds = vi.fn();
    renderBottleGrid(
      [row({ protocol: "wireguard" })],
      false,
      new Map(),
      handlers({ onCreds }),
    );
    const creds = cell(document.querySelector(".grid-row")!, "creds");
    expect(creds.disabled).toBe(false);
    creds.click();
    expect(onCreds).toHaveBeenCalledWith("office-a");
  });

  it("«Логин и пароль» доступна у OpenVPN", () => {
    mount();
    const onCreds = vi.fn();
    renderBottleGrid(
      [row({ id: "o", protocol: "openvpn" })],
      false,
      new Map(),
      handlers({ onCreds }),
    );
    const creds = cell(document.querySelector(".grid-row")!, "creds");
    expect(creds.disabled).toBe(false);
    creds.click();
    expect(onCreds).toHaveBeenCalledWith("o");
  });

  it("работающая бутылка: кнопка «Стоп» (halt), stopped — «Старт» (go)", () => {
    mount();
    renderBottleGrid(
      [row({ id: "up-b", state: "up", socks5: 1080 }), row({ id: "down-b" })],
      false,
      new Map(),
      handlers(),
    );
    const [up, down] = Array.from(
      document.querySelectorAll<HTMLElement>(".grid-row"),
    );
    const upAction = cell(up, "action");
    expect(upAction.textContent).toBe("Стоп");
    expect(upAction.classList.contains("halt")).toBe(true);
    const downAction = cell(down, "action");
    expect(downAction.textContent).toBe("Старт");
    expect(downAction.classList.contains("go")).toBe(true);
  });

  it("Старт/RDP имеют SVG-иконки, а кружок зеленеет только при up", () => {
    const grid = mount();
    renderBottleGrid([row({ state: "stopped" })], false, new Map(), handlers());
    const item = grid.querySelector<HTMLElement>(".grid-row")!;
    const action = cell(item, "action");
    const rdp = cell(item, "rdp");
    const indicator = item.querySelector<HTMLElement>("[data-role=bottle-indicator]")!;
    expect(action.querySelector("svg path")?.getAttribute("d")).toContain("m8 5");
    expect(rdp.querySelector("svg rect")).not.toBeNull();
    expect(indicator.classList.contains("grid-bottle-dot-up")).toBe(false);

    renderBottleGrid(
      [row({ state: "up", forwards: [{ port: 13389, target: "10.0.0.2:3389" }] })],
      false,
      new Map(),
      handlers(),
    );
    expect(indicator.classList.contains("grid-bottle-dot-up")).toBe(true);
    expect(indicator.title).toBe("работает");
    expect(action.querySelector("svg rect")).not.toBeNull();
    expect(action.textContent).toBe("Стоп");
  });

  it("клик по Старт/Стоп вызывает onAction с правильным действием", () => {
    mount();
    const onAction = vi.fn();
    renderBottleGrid([row({ state: "up" })], false, new Map(), handlers({ onAction }));
    cell(document.querySelector(".grid-row")!, "action").click();
    expect(onAction).toHaveBeenCalledWith("office-a", "stop");
  });

  it("построчный экспорт находится в меню ⚙ и имеет SVG-стрелку вверх", () => {
    mount();
    const onExport = vi.fn();
    renderBottleGrid(
      [row({ id: "a" }), row({ id: "b" })],
      false,
      new Map(),
      handlers({ onExport }),
    );
    const second = document.querySelector<HTMLElement>("[data-bottle-id=b]")!;
    const settings = second.querySelector<HTMLDetailsElement>("[data-role=settings]")!;
    const button = cell(second, "export");
    expect(settings.contains(button)).toBe(true);
    expect(button.textContent).toBe("Экспорт");
    expect(button.title).toContain("без логинов, паролей и PIN");
    expect(button.querySelector("svg path")?.getAttribute("d")).toContain("M12 15V3");
    settings.open = true;
    button.click();
    expect(settings.open).toBe(false);
    expect(onExport).toHaveBeenCalledTimes(1);
    expect(onExport).toHaveBeenCalledWith("b");
  });

  it("построчный импорт находится в меню ⚙ и имеет SVG-стрелку вниз", () => {
    mount();
    const onImport = vi.fn();
    renderBottleGrid(
      [row({ id: "a" }), row({ id: "b" })],
      false,
      new Map(),
      handlers({ onImport }),
    );
    const second = document.querySelector<HTMLElement>("[data-bottle-id=b]")!;
    const settings = second.querySelector<HTMLDetailsElement>("[data-role=settings]")!;
    const button = cell(second, "import");
    expect(settings.contains(button)).toBe(true);
    expect(button.textContent).toBe("Импорт");
    expect(button.title).toContain("VPN-конфиг или JSON-профиль");
    expect(button.querySelector("svg path")?.getAttribute("d")).toContain("M12 3v12");
    settings.open = true;
    button.click();
    expect(settings.open).toBe(false);
    expect(onImport).toHaveBeenCalledTimes(1);
    expect(onImport).toHaveBeenCalledWith("b");
  });

  it("RDP отключён без работающей бутылки и TCP-проброса", () => {
    mount();
    renderBottleGrid([row({})], false, new Map(), handlers());
    const rdp = cell(document.querySelector(".grid-row")!, "rdp");
    expect(rdp.disabled).toBe(true);
    expect(rdp.title).toContain("TCP-пробросом");
  });

  it("RDP использует актуальный порт даже после обновления существующей строки", () => {
    mount();
    const onRdp = vi.fn();
    const grid = mount();
    renderBottleGrid(
      [row({ state: "up", forwards: [{ port: 59132, target: "10.10.20.3:54321" }] })],
      false,
      new Map(),
      handlers({ onRdp }),
    );
    const item = grid.querySelector<HTMLElement>(".grid-row")!;
    const rdp = cell(item, "rdp");
    expect(rdp.disabled).toBe(false);
    expect(rdp.title).toContain("127.0.0.1:59132");

    renderBottleGrid(
      [row({ state: "up", forwards: [{ port: 61234, target: "10.10.20.3:54321" }] })],
      false,
      new Map(),
      handlers({ onRdp }),
    );
    cell(item, "rdp").click();
    expect(onRdp).toHaveBeenCalledWith("office-a", 61234);
  });

  it("pending: кнопка со спиннером «ждите…», клики заблокированы", () => {
    mount();
    const pending = new Map([["office-a", "start" as const]]);
    renderBottleGrid([row({})], false, pending, handlers());
    const action = cell(document.querySelector(".grid-row")!, "action");
    expect(action.textContent).toBe("ждите…");
    expect(action.disabled).toBe(true);
  });

  it("переходные состояния блокируют кнопку", () => {
    mount();
    renderBottleGrid([row({ state: "starting" })], false, new Map(), handlers());
    expect(cell(document.querySelector(".grid-row")!, "action").disabled).toBe(true);
  });

  it("узлы строк живут между рендерами (точечное обновление)", () => {
    mount();
    renderBottleGrid([row({ id: "a" }), row({ id: "b" })], false, new Map(), handlers());
    const firstA = document.querySelector<HTMLElement>("[data-bottle-id=a]")!;
    renderBottleGrid(
      [row({ id: "b", state: "up" }), row({ id: "a", state: "up" })],
      false,
      new Map(),
      handlers(),
    );
    const afterA = document.querySelector<HTMLElement>("[data-bottle-id=a]")!;
    expect(afterA).toBe(firstA); // узел тот же — фокус/hover не сброшены
    // Порядок следует за rows.
    const order = Array.from(document.querySelectorAll(".grid-row")).map(
      (n) => (n as HTMLElement).dataset.bottleId,
    );
    expect(order).toEqual(["b", "a"]);
  });

  it("удалённые бутылки исчезают из сетки, пустая вкладка — заглушка", () => {
    mount();
    renderBottleGrid([row({})], false, new Map(), handlers());
    expect(document.querySelectorAll(".grid-row")).toHaveLength(1);
    renderBottleGrid([], false, new Map(), handlers());
    expect(document.querySelectorAll(".grid-row")).toHaveLength(0);
    expect(document.querySelector<HTMLElement>("#grid-empty")!.hidden).toBe(false);
  });

  it("причина failed уходит в title пилюли", () => {
    mount();
    renderBottleGrid(
      [row({ state: "failed", reason: "handshake timeout" })],
      false,
      new Map(),
      handlers(),
    );
    const pill = document.querySelector<HTMLElement>("[data-role=state]")!;
    expect(pill.textContent).toBe("failed");
    expect(pill.title).toBe("handshake timeout");
  });
});
