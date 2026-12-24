// Модальный прогресс обновления appliance. Процент приходит из фактических
// этапов app.ts; модуль не запускает таймеров и не имитирует активность.

import type { ApplianceInspectionWire, ApplianceTarget } from "./ipc";

export type ApplianceTargetVisualState =
  | "waiting"
  | "active"
  | "done"
  | "error"
  | "manual"
  | "skipped";

export interface ApplianceProgressHandle {
  setInspections(inspections: ApplianceInspectionWire[]): void;
  stage(percent: number, message: string): void;
  target(
    target: ApplianceTarget,
    state: ApplianceTargetVisualState,
    detail?: string,
  ): void;
  finish(options?: {
    message?: string;
    error?: string;
    retry?: () => void;
  }): void;
  dismiss(): void;
}

let mounted = false;
let running = false;
let retryCallback: (() => void) | null = null;

function element<T extends HTMLElement>(id: string): T {
  const node = document.getElementById(id);
  if (node === null) {
    throw new Error(`нет элемента #${id}`);
  }
  return node as T;
}

export function mountApplianceProgress(): void {
  if (mounted) {
    return;
  }
  mounted = true;
  const dialog = element<HTMLDialogElement>("appliance-progress-dialog");
  element("appliance-progress-close").addEventListener("click", () => {
    if (!running) {
      dialog.close();
    }
  });
  element("appliance-progress-retry").addEventListener("click", () => {
    if (running || retryCallback === null) {
      return;
    }
    const retry = retryCallback;
    retryCallback = null;
    dialog.close();
    retry();
  });
  dialog.addEventListener("cancel", (event) => {
    if (running) {
      event.preventDefault();
    }
  });
}

export function showApplianceProgress(
  inspections: ApplianceInspectionWire[] | null = null,
): ApplianceProgressHandle {
  mountApplianceProgress();
  const dialog = element<HTMLDialogElement>("appliance-progress-dialog");
  const list = element("appliance-progress-targets");
  const renderInspections = (items: ApplianceInspectionWire[]): void => {
    list.replaceChildren();
    for (const inspection of items) {
      const item = document.createElement("li");
      item.dataset.target = inspection.target;
      item.dataset.state = inspection.status === "ProbeFailed" ? "error" : "waiting";
      const marker = document.createElement("span");
      marker.className = "appliance-target-marker";
      marker.setAttribute("aria-hidden", "true");
      const copy = document.createElement("div");
      const title = document.createElement("strong");
      title.textContent = inspection.target === "Main" ? "Основной апплайенс" : "NGate";
      const detail = document.createElement("span");
      detail.className = "appliance-target-detail";
      detail.textContent = initialDetail(inspection);
      copy.append(title, detail);
      item.append(marker, copy);
      list.append(item);
    }
  };
  if (inspections === null) {
    list.replaceChildren();
    for (const target of ["Main", "Ngate"] as const) {
      const item = document.createElement("li");
      item.dataset.target = target;
      item.dataset.state = "active";
      const marker = document.createElement("span");
      marker.className = "appliance-target-marker";
      marker.setAttribute("aria-hidden", "true");
      const copy = document.createElement("div");
      const title = document.createElement("strong");
      title.textContent = target === "Main" ? "Основной апплайенс" : "NGate";
      const detail = document.createElement("span");
      detail.className = "appliance-target-detail";
      detail.textContent = "Проверяется";
      copy.append(title, detail);
      item.append(marker, copy);
      list.append(item);
    }
  } else {
    renderInspections(inspections);
  }

  running = true;
  retryCallback = null;
  element("appliance-progress-close").hidden = true;
  element("appliance-progress-retry").hidden = true;
  element("appliance-progress-error").hidden = true;
  element("appliance-progress-note").textContent =
    "Не закрывайте приложение во время обновления. Это может занять несколько минут.";
  setBar(0);
  element("appliance-progress-stage").textContent = "Проверяю установленные версии…";
  if (!dialog.open) {
    dialog.showModal();
  }

  return {
    setInspections(items) {
      renderInspections(items);
    },
    stage(percent, message) {
      setBar(percent);
      element("appliance-progress-stage").textContent = message;
    },
    target(target, state, detail) {
      const item = list.querySelector<HTMLLIElement>(`li[data-target="${target}"]`);
      if (item === null) {
        return;
      }
      item.dataset.state = state;
      const text = item.querySelector<HTMLElement>(".appliance-target-detail");
      if (text !== null) {
        text.textContent = detail ?? stateDetail(state);
      }
    },
    finish(options = {}) {
      running = false;
      const failed = options.error !== undefined;
      if (!failed) {
        setBar(100);
      }
      element("appliance-progress-stage").textContent = options.message ??
        (failed ? "Обновление завершилось с ошибкой" : "Обновление завершено");
      element("appliance-progress-note").textContent = failed
        ? "Бутылки затронутого апплайенса оставлены остановленными. Остальные цели не затронуты."
        : "Теперь можно продолжить работу с бутылками.";
      const error = element("appliance-progress-error");
      error.textContent = options.error ?? "";
      error.hidden = !failed;
      retryCallback = options.retry ?? null;
      element("appliance-progress-retry").hidden = retryCallback === null;
      element("appliance-progress-close").hidden = false;
      element<HTMLButtonElement>("appliance-progress-close").focus();
    },
    dismiss() {
      running = false;
      retryCallback = null;
      dialog.close();
    },
  };
}

function setBar(value: number): void {
  const normalized = Math.max(0, Math.min(100, Math.round(value)));
  element<HTMLProgressElement>("appliance-progress-bar").value = normalized;
  element("appliance-progress-value").textContent = `${normalized}%`;
}

function initialDetail(inspection: ApplianceInspectionWire): string {
  switch (inspection.status) {
    case "Compatible":
      return "Уже актуален";
    case "NotInstalled":
      return "Будет установлен при первом запуске";
    case "Outdated":
      return `Требуется обновление: ${inspection.current_version ?? "?"} → ${inspection.required_version ?? "?"}`;
    case "Incompatible":
      return "Несовместимая версия протокола";
    case "ProbeFailed":
      return inspection.detail ?? "Проверка не удалась";
  }
}

function stateDetail(state: ApplianceTargetVisualState): string {
  switch (state) {
    case "waiting":
      return "Ожидает";
    case "active":
      return "Выполняется";
    case "done":
      return "Обновлён и проверен";
    case "manual":
      return "Обновлён; запуск бутылки требует OTP";
    case "error":
      return "Ошибка обновления";
    case "skipped":
      return "Обновление не требуется";
  }
}
