// Общий диалог доступа к бутылке: VPN (для протоколов с логином/паролем)
// и независимый RDP. Сохранённые пароли никогда не возвращаются в WebView:
// пустое поле означает «оставить прежний пароль» на Rust-стороне.

import type { BottleEditorDataWire, UpdateBottleCredentialsWire } from "./ipc";
import { protocolSupportsCredentials } from "./protocols";

export type CredsAnswer = UpdateBottleCredentialsWire;

/**
 * Показывает модальный диалог VPN/RDP-доступа и ждёт ввода.
 * `null` — пользователь отменил. Логины подставляются из профиля, пароли — нет.
 */
export function askCredentials(
  id: string,
  data: BottleEditorDataWire,
): Promise<CredsAnswer | null> {
  const dialog = document.querySelector<HTMLDialogElement>("#creds-dialog");
  const form = document.querySelector<HTMLFormElement>("#creds-form");
  const vpnSection = document.querySelector<HTMLElement>("#creds-vpn-section");
  const usernameInput = document.querySelector<HTMLInputElement>("#creds-username");
  const passwordInput = document.querySelector<HTMLInputElement>("#creds-password");
  const vpnPasswordHint = document.querySelector<HTMLElement>("#creds-vpn-password-hint");
  const rdpSave = document.querySelector<HTMLInputElement>("#creds-rdp-save");
  const rdpUsername = document.querySelector<HTMLInputElement>("#creds-rdp-username");
  const rdpPassword = document.querySelector<HTMLInputElement>("#creds-rdp-password");
  const rdpPasswordHint = document.querySelector<HTMLElement>("#creds-rdp-password-hint");
  const errorElement = document.querySelector<HTMLElement>("#creds-error");
  const idElement = document.querySelector<HTMLElement>("#creds-bottle-id");
  if (
    dialog === null ||
    form === null ||
    vpnSection === null ||
    usernameInput === null ||
    passwordInput === null ||
    vpnPasswordHint === null ||
    rdpSave === null ||
    rdpUsername === null ||
    rdpPassword === null ||
    rdpPasswordHint === null ||
    errorElement === null
  ) {
    return Promise.resolve(null);
  }

  const supportsVpn =
    data.profile.kind === "env" &&
    "protocol" in data.profile.vpn &&
    protocolSupportsCredentials(data.profile.vpn.protocol);
  if (idElement !== null) {
    idElement.textContent = id;
  }
  vpnSection.hidden = !supportsVpn;
  usernameInput.value = data.vpn_username ?? "";
  passwordInput.value = "";
  vpnPasswordHint.hidden = !data.has_credentials;
  rdpSave.checked = data.has_rdp_credentials;
  rdpUsername.value = data.rdp_username ?? "";
  rdpPassword.value = "";
  rdpPasswordHint.hidden = !data.has_rdp_credentials;
  errorElement.hidden = true;
  errorElement.textContent = "";

  const syncRdp = (): void => {
    rdpUsername.disabled = !rdpSave.checked;
    rdpPassword.disabled = !rdpSave.checked;
    rdpPasswordHint.hidden = !rdpSave.checked || !data.has_rdp_credentials;
  };
  syncRdp();

  return new Promise((resolve) => {
    const cancelButton = document.querySelector<HTMLButtonElement>("#creds-cancel");

    const cleanup = (): void => {
      form.removeEventListener("submit", onSubmit);
      cancelButton?.removeEventListener("click", onCancel);
      rdpSave.removeEventListener("change", syncRdp);
      dialog.removeEventListener("cancel", onCancel);
      dialog.close();
      form.reset();
    };
    const onCancel = (event?: Event): void => {
      event?.preventDefault();
      cleanup();
      resolve(null);
    };
    const showError = (message: string, input: HTMLInputElement): void => {
      errorElement.textContent = message;
      errorElement.hidden = false;
      input.focus();
    };
    const onSubmit = (event: Event): void => {
      event.preventDefault();
      const vpnUsername = usernameInput.value.trim();
      const rdpLogin = rdpUsername.value.trim();
      if (supportsVpn && vpnUsername === "") {
        showError("Укажите логин VPN.", usernameInput);
        return;
      }
      if (rdpSave.checked && rdpLogin === "") {
        showError("Укажите логин RDP.", rdpUsername);
        return;
      }
      if (rdpSave.checked && rdpPassword.value === "" && !data.has_rdp_credentials) {
        showError("Укажите пароль RDP.", rdpPassword);
        return;
      }
      const answer = {
        save_vpn_credentials: supportsVpn,
        vpn_username: vpnUsername,
        vpn_password: passwordInput.value,
        save_rdp_credentials: rdpSave.checked,
        rdp_username: rdpLogin,
        rdp_password: rdpPassword.value,
      };
      cleanup();
      resolve(answer);
    };

    form.addEventListener("submit", onSubmit);
    cancelButton?.addEventListener("click", onCancel);
    rdpSave.addEventListener("change", syncRdp);
    dialog.addEventListener("cancel", onCancel);
    dialog.showModal();
    (supportsVpn ? usernameInput : rdpSave).focus();
  });
}
