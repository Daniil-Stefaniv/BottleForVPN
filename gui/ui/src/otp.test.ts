import { afterEach, describe, expect, it, vi } from "vitest";
import type { GuiApi } from "./backend";

const HTML = `
<dialog id="otp-dialog">
  <form id="otp-form">
    <span id="otp-bottle-id"></span>
    <p id="otp-prompt"></p>
    <input id="otp-code" type="password" autocomplete="one-time-code" />
    <p id="otp-error" hidden></p>
    <button type="submit" id="otp-submit">Передать код</button>
    <button type="button" id="otp-cancel">Отменить подключение</button>
  </form>
</dialog>`;

async function boot(overrides: Partial<GuiApi> = {}) {
  vi.resetModules();
  document.body.innerHTML = HTML;
  const otp = await import("./otp");
  const backend = await import("./backend");
  const api = {
    submitOtp: vi.fn(async () => {}),
    cancelOtp: vi.fn(async () => {}),
    ...overrides,
  } as unknown as GuiApi;
  backend.setGuiApi(api);
  otp.mountOtpDialog();
  return { otp, api };
}

function inputCode(value: string): void {
  document.querySelector<HTMLInputElement>("#otp-code")!.value = value;
}

function submit(): void {
  document.querySelector<HTMLFormElement>("#otp-form")!.dispatchEvent(
    new Event("submit", { cancelable: true }),
  );
}

async function until(check: () => void): Promise<void> {
  await vi.waitFor(check, { timeout: 1000, interval: 10 });
}

afterEach(() => {
  document.body.innerHTML = "";
  vi.restoreAllMocks();
});

describe("диалог одноразового кода", () => {
  it("открывается только по фактическому challenge и передаёт код с correlation id", async () => {
    const { otp, api } = await boot();
    const dialog = document.querySelector<HTMLDialogElement>("#otp-dialog")!;
    expect(dialog.open).toBe(false);
    expect(api.submitOtp).not.toHaveBeenCalled();

    otp.handleOtpEvent({
      OtpRequested: { id: "office", request_id: 7, prompt: "Введите 6 цифр" },
    });
    expect(dialog.open).toBe(true);
    expect(document.querySelector("#otp-bottle-id")?.textContent).toBe("office");
    expect(document.querySelector("#otp-prompt")?.textContent).toBe("Введите 6 цифр");

    inputCode("123456");
    submit();
    await until(() => expect(api.submitOtp).toHaveBeenCalledWith("office", 7, "123456"));
    await until(() => expect(dialog.open).toBe(false));
    expect(document.querySelector<HTMLInputElement>("#otp-code")?.value).toBe("");
  });

  it("не ограничивает ответ шестью цифрами и не отправляет пустой", async () => {
    const { otp, api } = await boot();
    otp.handleOtpEvent({
      OtpRequested: { id: "office", request_id: 1, prompt: "Response" },
    });
    submit();
    expect(api.submitOtp).not.toHaveBeenCalled();
    expect(document.querySelector<HTMLElement>("#otp-error")?.hidden).toBe(false);

    inputCode("response-with-text");
    submit();
    await until(() =>
      expect(api.submitOtp).toHaveBeenCalledWith("office", 1, "response-with-text"),
    );
  });

  it("ставит одновременные запросы разных бутылок в очередь", async () => {
    const { otp, api } = await boot();
    otp.handleOtpEvent({
      OtpRequested: { id: "office-a", request_id: 1, prompt: "Первый" },
    });
    otp.handleOtpEvent({
      OtpRequested: { id: "office-b", request_id: 2, prompt: "Второй" },
    });
    expect(document.querySelector("#otp-bottle-id")?.textContent).toBe("office-a");

    inputCode("111111");
    submit();
    await until(() =>
      expect(document.querySelector("#otp-bottle-id")?.textContent).toBe("office-b"),
    );
    expect(document.querySelector("#otp-prompt")?.textContent).toBe("Второй");
    expect(document.querySelector<HTMLInputElement>("#otp-code")?.value).toBe("");

    inputCode("222222");
    submit();
    await until(() => expect(api.submitOtp).toHaveBeenCalledWith("office-b", 2, "222222"));
  });

  it("повторный запрос получает новое окно, а дубликат события игнорируется", async () => {
    const { otp } = await boot();
    const request = {
      OtpRequested: { id: "office", request_id: 1, prompt: "Первый" },
    } as const;
    otp.handleOtpEvent(request);
    otp.handleOtpEvent(request);
    otp.handleOtpEvent({ OtpResolved: { id: "office", request_id: 1 } });
    expect(document.querySelector<HTMLDialogElement>("#otp-dialog")?.open).toBe(false);

    otp.handleOtpEvent({
      OtpRequested: { id: "office", request_id: 2, prompt: "Новый код" },
    });
    expect(document.querySelector<HTMLDialogElement>("#otp-dialog")?.open).toBe(true);
    expect(document.querySelector("#otp-prompt")?.textContent).toBe("Новый код");
  });

  it("Escape отменяет именно текущий запрос и очищает введённый код", async () => {
    const { otp, api } = await boot();
    otp.handleOtpEvent({
      OtpRequested: { id: "office", request_id: 9, prompt: "Код" },
    });
    inputCode("secret-response");
    document.querySelector<HTMLDialogElement>("#otp-dialog")!.dispatchEvent(
      new Event("cancel", { cancelable: true }),
    );
    await until(() => expect(api.cancelOtp).toHaveBeenCalledWith("office", 9));
    expect(api.submitOtp).not.toHaveBeenCalled();
    expect(document.querySelector<HTMLInputElement>("#otp-code")?.value).toBe("");
  });

  it("ошибка отмены не оставляет незакрываемое модальное окно", async () => {
    const cancelOtp = vi.fn(async () => {
      throw new Error("демон недоступен");
    });
    const { otp } = await boot({ cancelOtp });
    otp.handleOtpEvent({
      OtpRequested: { id: "office", request_id: 4, prompt: "Код" },
    });
    inputCode("secret-response");
    document.querySelector<HTMLButtonElement>("#otp-cancel")!.click();

    await until(() => {
      expect(document.querySelector<HTMLDialogElement>("#otp-dialog")?.open).toBe(false);
    });
    expect(cancelOtp).toHaveBeenCalledWith("office", 4);
    expect(document.querySelector<HTMLInputElement>("#otp-code")?.value).toBe("");
  });

  it("ошибку передачи показывает в том же окне и не теряет challenge", async () => {
    const submitOtp = vi.fn(async () => {
      throw new Error("запрос уже закрыт");
    });
    const { otp } = await boot({ submitOtp });
    otp.handleOtpEvent({
      OtpRequested: { id: "office", request_id: 3, prompt: "Код" },
    });
    inputCode("123456");
    submit();
    await until(() => {
      expect(document.querySelector("#otp-error")?.textContent).toBe("запрос уже закрыт");
    });
    expect(document.querySelector<HTMLDialogElement>("#otp-dialog")?.open).toBe(true);
    expect(document.querySelector<HTMLInputElement>("#otp-code")?.value).toBe("");
    expect(document.querySelector<HTMLButtonElement>("#otp-submit")?.disabled).toBe(false);
  });
});
