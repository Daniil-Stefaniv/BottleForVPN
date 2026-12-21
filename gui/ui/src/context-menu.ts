// Контекстное меню главного окна: основные действия приложения по ПКМ.
// Поля ввода и открытые диалоги сохраняют штатное поведение WebView.

export interface AppContextMenuHandlers {
  onCreate: () => void;
  onImport: () => void;
  onRefresh: () => void;
  onDoctor: () => void;
  onSettings: () => void;
  onLogs: () => void;
  onDaemonStart: () => void;
  onDaemonStop: () => void;
}

type ContextAction = keyof AppContextMenuHandlers;

interface ContextItem {
  action: ContextAction;
  label: string;
  danger?: boolean;
}

const COMMON_ITEMS: Array<ContextItem | "separator"> = [
  { action: "onCreate", label: "Создать бутылку" },
  { action: "onImport", label: "Импорт бутылки" },
  { action: "onRefresh", label: "Обновить список" },
  "separator",
  { action: "onDoctor", label: "Диагностика" },
  { action: "onSettings", label: "Настройки" },
  { action: "onLogs", label: "Открыть папку логов" },
  "separator",
];

export function mountAppContextMenu(
  root: HTMLElement,
  handlers: AppContextMenuHandlers,
  isDaemonDown: () => boolean,
): () => void {
  const menu = document.createElement("div");
  menu.className = "app-context-menu";
  menu.setAttribute("role", "menu");
  menu.setAttribute("aria-label", "Действия Погребка");
  menu.hidden = true;
  root.append(menu);

  const close = (): void => {
    menu.hidden = true;
  };

  const open = (event: MouseEvent): void => {
    const target = event.target;
    if (!(target instanceof Element)) {
      return;
    }
    if (target.closest("input, textarea, [contenteditable=true], dialog[open], #lock-root:not([hidden])")) {
      return;
    }
    event.preventDefault();
    for (const details of document.querySelectorAll<HTMLDetailsElement>("details.row-settings[open]")) {
      details.open = false;
    }

    const daemonItem: ContextItem = isDaemonDown()
      ? { action: "onDaemonStart", label: "Запустить демона" }
      : { action: "onDaemonStop", label: "Остановить демона", danger: true };
    menu.replaceChildren();
    for (const item of [...COMMON_ITEMS, daemonItem]) {
      if (item === "separator") {
        const separator = document.createElement("div");
        separator.className = "app-context-separator";
        separator.setAttribute("role", "separator");
        menu.append(separator);
        continue;
      }
      const button = document.createElement("button");
      button.type = "button";
      button.className = "app-context-item";
      button.dataset.contextAction = item.action;
      button.setAttribute("role", "menuitem");
      button.textContent = item.label;
      if (item.danger === true) {
        button.classList.add("danger");
      }
      button.addEventListener("click", () => {
        close();
        handlers[item.action]();
      });
      menu.append(button);
    }

    menu.hidden = false;
    const width = menu.offsetWidth || 220;
    const height = menu.offsetHeight || menu.children.length * 34;
    menu.style.left = `${Math.max(8, Math.min(event.clientX, window.innerWidth - width - 8))}px`;
    menu.style.top = `${Math.max(8, Math.min(event.clientY, window.innerHeight - height - 8))}px`;
    menu.querySelector<HTMLButtonElement>("button")?.focus();
  };

  root.addEventListener("contextmenu", open);
  root.addEventListener("click", (event) => {
    if (event.target instanceof Node && !menu.contains(event.target)) {
      close();
    }
  });
  root.addEventListener("keydown", (event) => {
    if (event.key === "Escape") {
      close();
    }
  });
  root.addEventListener("scroll", close, true);
  return close;
}
