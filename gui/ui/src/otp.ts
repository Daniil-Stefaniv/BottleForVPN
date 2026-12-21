// Интерактивный второй фактор Linux VPN-клиентов.
//
// Окно открывается только по фактическому событию демона. Ответ передаётся
// по control-каналу с correlation id, не пишется в профиль/экспорт/журнал.
// Очередь не даёт одновременным запросам разных бутылок перетирать друг друга.

import { gui } from "./backend";
import type { DaemonEventWire } from "./ipc";

interface OtpChallenge {
  id: string;
  requestId: number;
  prompt: string;
}

interface OtpRefs {
  dialog: HTMLDialogElement;
  form: HTMLFormElement;
  bottleId: HTMLElement;
  prompt: HTMLElement;
  code: HTMLInputElement;
  error: HTMLElement;
  submit: HTMLButtonElement;
  cancel: HTMLButtonElement;
}

let refs: OtpRefs | null = null;
let active: OtpChallenge | null = null;
let queue: OtpChallenge[] = [];
let busy = false;

function same(a: OtpChallenge, id: string, requestId: number): boolean {
  return a.id === id && a.requestId === requestId;
}

function setBusy(value: boolean): void {
  busy = value;
  if (refs !== null) {
    refs.submit.disabled = value;
    refs.cancel.disabled = value;
    refs.code.disabled = value;
  }
}

function closeActive(): void {
  active = null;
  setBusy(false);
  if (refs !== null) {
    refs.code.value = "";
    refs.error.textContent = "";
    refs.error.hidden = true;
    if (refs.dialog.open) {
      refs.dialog.close();
    }
  }
}

function showNext(): void {
  if (active !== null || refs === null) {
    return;
  }
  const next = queue.shift();
  if (next === undefined) {
    closeActive();
    return;
  }
  active = next;
  refs.bottleId.textContent = next.id;
  refs.prompt.textContent = next.prompt.trim() || "Linux VPN-клиент запросил одноразовый код.";
  refs.code.value = "";
  refs.error.textContent = "";
  refs.error.hidden = true;
  setBusy(false);
  if (!refs.dialog.open) {
    refs.dialog.showModal();
  }
  refs.code.focus();
}

function resolve(id: string, requestId: number): void {
  queue = queue.filter((item) => !same(item, id, requestId));
  if (active !== null && same(active, id, requestId)) {
    closeActive();
    showNext();
  }
}

/** Подключает существующий диалог из index.html. В сокращённых тестовых DOM — no-op. */
export function mountOtpDialog(root: ParentNode = document): void {
  if (refs !== null) {
    return;
  }
  const dialog = root.querySelector<HTMLDialogElement>("#otp-dialog");
  if (dialog === null) {
    return;
  }
  const query = <T extends HTMLElement>(selector: string): T => {
    const element = dialog.querySelector<T>(selector);
    if (element === null) {
      throw new Error(`разметка OTP-диалога: нет ${selector}`);
    }
    return element;
  };
  refs = {
    dialog,
    form: query<HTMLFormElement>("#otp-form"),
    bottleId: query("#otp-bottle-id"),
    prompt: query("#otp-prompt"),
    code: query<HTMLInputElement>("#otp-code"),
    error: query("#otp-error"),
    submit: query<HTMLButtonElement>("#otp-submit"),
    cancel: query<HTMLButtonElement>("#otp-cancel"),
  };
  refs.form.addEventListener("submit", (event) => {
    event.preventDefault();
    void submitActive();
  });
  refs.cancel.addEventListener("click", () => {
    void cancelActive();
  });
  dialog.addEventListener("cancel", (event) => {
    event.preventDefault();
    void cancelActive();
  });
  showNext();
}

/** Сбрасывает устаревшие challenge при разрыве event-соединения. */
export function resetOtpDialog(): void {
  queue = [];
  closeActive();
}

/** Принимает только OTP-варианты; остальные события обрабатывает app.ts. */
export function handleOtpEvent(event: DaemonEventWire): void {
  if ("OtpRequested" in event) {
    const request = event.OtpRequested;
    if (
      (active !== null && same(active, request.id, request.request_id)) ||
      queue.some((item) => same(item, request.id, request.request_id))
    ) {
      return;
    }
    queue.push({
      id: request.id,
      requestId: request.request_id,
      prompt: request.prompt,
    });
    showNext();
  } else if ("OtpResolved" in event) {
    resolve(event.OtpResolved.id, event.OtpResolved.request_id);
  }
}

async function submitActive(): Promise<void> {
  const request = active;
  if (request === null || refs === null || busy) {
    return;
  }
  const code = refs.code.value;
  if (code.trim() === "") {
    refs.error.textContent = "Введите одноразовый код.";
    refs.error.hidden = false;
    refs.code.focus();
    return;
  }
  refs.error.hidden = true;
  setBusy(true);
  try {
    await gui().submitOtp(request.id, request.requestId, code);
    if (active !== null && same(active, request.id, request.requestId)) {
      resolve(request.id, request.requestId);
    }
  } catch (error) {
    if (active !== null && same(active, request.id, request.requestId)) {
      setBusy(false);
      refs.code.value = "";
      refs.error.textContent = error instanceof Error ? error.message : String(error);
      refs.error.hidden = false;
      refs.code.focus();
    }
  }
}

async function cancelActive(): Promise<void> {
  const request = active;
  if (request === null || refs === null || busy) {
    return;
  }
  setBusy(true);
  refs.error.hidden = true;
  try {
    await gui().cancelOtp(request.id, request.requestId);
    if (active !== null && same(active, request.id, request.requestId)) {
      resolve(request.id, request.requestId);
    }
  } catch {
    // Отмена должна оставлять выход из модального окна даже при потере
    // демона. Недоставленный ответ завершится штатным таймаутом демона.
    if (active !== null && same(active, request.id, request.requestId)) {
      resolve(request.id, request.requestId);
    }
  }
}
