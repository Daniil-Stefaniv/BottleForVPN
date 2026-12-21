import { beforeEach, describe, expect, it, vi } from "vitest";
import { mountAppContextMenu, type AppContextMenuHandlers } from "./context-menu";

function handlers(): AppContextMenuHandlers {
  return {
    onCreate: vi.fn(),
    onImport: vi.fn(),
    onRefresh: vi.fn(),
    onDoctor: vi.fn(),
    onSettings: vi.fn(),
    onLogs: vi.fn(),
    onDaemonStart: vi.fn(),
    onDaemonStop: vi.fn(),
  };
}

function mount(daemonDown = false) {
  const root = document.createElement("main");
  root.id = "app";
  root.innerHTML = '<div id="content">Содержимое</div><input id="editor" />';
  document.body.append(root);
  const callbacks = handlers();
  mountAppContextMenu(root, callbacks, () => daemonDown);
  return { root, callbacks };
}

function rightClick(target: Element): MouseEvent {
  const event = new MouseEvent("contextmenu", {
    bubbles: true,
    cancelable: true,
    clientX: 120,
    clientY: 90,
  });
  target.dispatchEvent(event);
  return event;
}

const menu = () => document.querySelector<HTMLElement>(".app-context-menu")!;

beforeEach(() => {
  document.body.innerHTML = "";
});

describe("контекстное меню приложения", () => {
  it("ПКМ открывает основные действия, выбор выполняет действие и закрывает меню", () => {
    const { root, callbacks } = mount(true);
    rightClick(root.querySelector("#content")!);
    expect(menu().hidden).toBe(false);
    expect(menu().textContent).toContain("Создать бутылку");
    expect(menu().textContent).toContain("Диагностика");
    expect(menu().textContent).toContain("Запустить демона");
    expect(menu().textContent).not.toContain("Остановить демона");

    menu().querySelector<HTMLButtonElement>('[data-context-action="onCreate"]')!.click();
    expect(callbacks.onCreate).toHaveBeenCalledTimes(1);
    expect(menu().hidden).toBe(true);
  });

  it("при работающем демоне предлагает остановку", () => {
    const { root, callbacks } = mount(false);
    rightClick(root);
    const stop = menu().querySelector<HTMLButtonElement>('[data-context-action="onDaemonStop"]')!;
    expect(stop.textContent).toBe("Остановить демона");
    expect(menu().querySelector('[data-context-action="onDaemonStart"]')).toBeNull();
    stop.click();
    expect(callbacks.onDaemonStop).toHaveBeenCalledTimes(1);
  });

  it("Escape закрывает меню, а ПКМ в поле ввода не перехватывается", () => {
    const { root } = mount();
    rightClick(root);
    expect(menu().hidden).toBe(false);
    root.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    expect(menu().hidden).toBe(true);

    const event = rightClick(root.querySelector("#editor")!);
    expect(event.defaultPrevented).toBe(false);
    expect(menu().hidden).toBe(true);
  });
});
