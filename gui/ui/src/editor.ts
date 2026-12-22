// Редактор бутылки (Task 16, спека §3.3): единая форма создания и
// редактирования. В Tauri живёт в дочернем окне ОС (editor.html,
// главное заблокировано), в демо — overlay поверх главного; разница —
// только в EditorHost. Новые бутылки создаются как Linux-окружения;
// существующие host-профили редактируются в отдельной Legacy-форме. Id
// генерируется из имени (редактируемо); чекбокс «сохранить логин и
// пароль» доступен всем env-протоколам кроме WireGuard. Ошибки БД
// (дубль id и пр.) маппятся на поля формы (Review Focus #5).

import { gui } from "./backend";
import {
  isTunnelProtocol,
  protocolConfigHint,
  protocolSupportsCredentials,
  protocolSupportsOtp,
} from "./protocols";
import type {
  BottleEditorDataWire,
  EditorContextWire,
  SaveBottleArgsWire,
} from "./ipc";
import {
  defaultVpnFormValues,
  generateVpnConfig,
  parseVpnConfig,
  VpnConfigError,
  type VpnFormValues,
} from "./vpn-config";

/** Окружение окна редактора: контекст, выбор файла, закрытие. */
export interface EditorHost {
  context(): Promise<EditorContextWire>;
  pickConfig(): Promise<string | null>;
  close(): void;
}

let editorHost: EditorHost | null = null;

export function setEditorHost(host: EditorHost): void {
  editorHost = host;
}

function host(): EditorHost {
  if (editorHost === null) {
    throw new Error("окружение редактора не инициализировано (setEditorHost)");
  }
  return editorHost;
}

/** Подтверждение удаления; подменяется в тестах. */
let confirmDelete: (message: string) => boolean = (message) =>
  window.confirm(message);

export function setEditorConfirm(fn: (message: string) => boolean): void {
  confirmDelete = fn;
}

/** Клиентская проверка идентификатора: DNS-label (как имя namespace). */
export function validateBottleId(id: string): string | null {
  if (id.trim() === "") {
    return "Идентификатор обязателен.";
  }
  if (!/^[a-z0-9][a-z0-9-]*$/.test(id.trim())) {
    return "Строчные латинские буквы, цифры и дефис; начинается с буквы или цифры.";
  }
  return null;
}

/** Транслитерация для автогенерации id из имени. */
const RU: Record<string, string> = {
  а: "a", б: "b", в: "v", г: "g", д: "d", е: "e", ё: "e", ж: "zh",
  з: "z", и: "i", й: "y", к: "k", л: "l", м: "m", н: "n", о: "o",
  п: "p", р: "r", с: "s", т: "t", у: "u", ф: "f", х: "h", ц: "c",
  ч: "ch", ш: "sh", щ: "sch", ъ: "", ы: "y", ь: "", э: "e", ю: "yu",
  я: "ya",
};

/**
 * Генерирует id из имени: транслит кириллицы, строчные, всё лишнее —
 * дефисы (схлопнутые, без краевых). «Офис Б» → «ofis-b».
 */
export function suggestId(name: string): string {
  const out: string[] = [];
  let dash = false;
  for (const ch of name.toLowerCase()) {
    const mapped = RU[ch] ?? (/[a-z0-9]/.test(ch) ? ch : "");
    if (mapped !== "") {
      if (dash && out.length > 0) {
        out.push("-");
      }
      dash = false;
      out.push(mapped);
    } else {
      dash = true;
    }
  }
  return out.join("");
}

/**
 * Маппинг ошибки сохранения на поле формы по ключевым словам.
 * Возвращает id поля (e-*) или null — покажем общей строкой.
 */
export function fieldForError(message: string): string | null {
  const lower = message.toLowerCase();
  if (lower.includes("уже существует") || lower.includes("идентификатор") || /\bid\b/.test(lower)) {
    return "e-id";
  }
  if (lower.includes("rdp") && lower.includes("логин")) {
    return "e-rdp-username";
  }
  if (lower.includes("rdp") && lower.includes("парол")) {
    return "e-rdp-password";
  }
  if (lower.includes("имя")) {
    return "e-name";
  }
  if (lower.includes("конфиг") || lower.includes("config")) {
    return "e-config";
  }
  if (lower.includes("vpn-клиент")) {
    return "e-vpn";
  }
  if (lower.includes("socks5") || lower.includes("порт")) {
    return "e-socks5";
  }
  if (lower.includes("dns")) {
    return "e-dns";
  }
  if (lower.includes("проброс") || lower.includes("forward")) {
    return "e-forwards";
  }
  return null;
}

/** Активные состояния: баннер «применится после перезапуска» + запрет удаления. */
const ACTIVE_STATES = new Set(["starting", "up", "degraded", "stopping"]);

/** Файловый режим не должен сохранять ранее введённые параметры и секреты в скрытой форме. */
const EMPTY_VPN_FORM_VALUES: VpnFormValues = {
  gateway: "",
  port: "",
  openVpnProto: "",
  snxTunnel: "",
  authGroup: "",
  openConnectTls: "",
  loginType: "",
  trustedCert: "",
  wgAddress: "",
  wgPrivateKey: "",
  wgPublicKey: "",
  wgPresharedKey: "",
  wgAllowedIps: "",
  wgKeepalive: "",
  ngateCommonName: "",
  ngateSha1: "",
  ngatePin: "",
  ngateTrustedRoot: "",
  extra: "",
  wgPeerExtra: "",
  openVpnExtraRemotes: "",
  openVpnAuth: false,
};

interface EditorRefs {
  form: HTMLFormElement;
  title: HTMLElement;
  banner: HTMLElement;
  name: HTMLInputElement;
  id: HTMLInputElement;
  protocol: HTMLSelectElement;
  envSection: HTMLFieldSetElement;
  hostSection: HTMLFieldSetElement;
  client: HTMLInputElement;
  args: HTMLInputElement;
  endpoints: HTMLInputElement;
  interface: HTMLInputElement;
  builder: HTMLElement;
  config: HTMLInputElement;
  configHint: HTMLElement;
  configFileHint: HTMLElement;
  configProtocolHint: HTMLElement;
  credsRow: HTMLElement;
  saveCreds: HTMLInputElement;
  otpRow: HTMLElement;
  otp: HTMLInputElement;
  socks5: HTMLInputElement;
  dns: HTMLInputElement;
  forwards: HTMLInputElement;
  launch: HTMLInputElement;
  saveRdpCreds: HTMLInputElement;
  rdpUsername: HTMLInputElement;
  rdpPassword: HTMLInputElement;
  rdpPasswordHint: HTMLElement;
  error: HTMLElement;
  deleteBtn: HTMLButtonElement;
  cancelBtn: HTMLButtonElement;
  submitBtn: HTMLButtonElement;
  stepCreds: HTMLElement;
  credsId: HTMLElement;
  username: HTMLInputElement;
  password: HTMLInputElement;
  credsError: HTMLElement;
  credsBack: HTMLButtonElement;
  credsSave: HTMLButtonElement;
}

function field(
  label: string,
  inputId: string,
  extra: string = "",
  span2 = false,
  protocols = "",
  requiredProtocols = "",
): string {
  const visibility = protocols === "" ? "" : ` data-protocols="${protocols}"`;
  const required = requiredProtocols === ""
    ? ""
    : ` data-required-protocols="${requiredProtocols}"`;
  return `<div class="field${span2 ? " span-2" : ""}"${visibility}${required}>
    <label for="${inputId}">${label}</label>${extra}
  </div>`;
}

function configField(
  label: string,
  inputId: string,
  input: string,
  protocols: string,
  span2 = false,
  requiredProtocols = "",
): string {
  return field(
    label,
    inputId,
    `${input}<p class="field-error" data-for="${inputId}" hidden></p>`,
    span2,
    protocols,
    requiredProtocols,
  );
}

/** Разметка редактора (одна на окно ОС и на overlay в демо). */
function buildDom(root: HTMLElement): EditorRefs {
  root.innerHTML = `
  <form id="editor-form" class="ed">
    <div class="ed-scroll">
      <h2 id="e-title">Новая бутылка</h2>
      <p id="e-banner" class="ed-banner" hidden>
        Бутылка запущена — изменения применятся после её перезапуска.
      </p>
      <fieldset class="form-section">
        <legend>Основное</legend>
        <div class="form-grid">
          ${field("Имя", "e-name", `<input id="e-name" placeholder="Офис Б" autocomplete="off" />`)}
          ${field(
            "Идентификатор",
            "e-id",
            `<input id="e-id" placeholder="office-b" autocomplete="off" />
             <p class="field-hint">Уникальный, станет именем namespace в Linux.</p>
             <p class="field-error" data-for="e-id" hidden></p>`,
          )}
        </div>
      </fieldset>
      <fieldset class="form-section" id="e-section-env">
        <legend>VPN</legend>
        <p class="section-hint">Туннель внутри изолированного окружения.</p>
        <div class="form-grid">
          ${field(
            "Протокол",
            "e-protocol",
            `<select id="e-protocol">
               <option value="wireguard">WireGuard</option>
               <option value="openvpn">OpenVPN</option>
               <option value="openconnect">OpenConnect (Cisco AnyConnect)</option>
               <option value="openfortivpn">openfortivpn (Fortinet SSL)</option>
               <option value="snx-rs">snx-rs (Check Point)</option>
               <option value="ngate">КриптоПро NGate</option>
             </select>`,
          )}
          <div class="span-2" id="e-config-builder">
            <p class="section-hint">Заполните параметры — конфиг будет создан автоматически.</p>
            <p class="config-group-title">Обязательные параметры</p>
            <div class="form-grid" id="e-config-required"></div>
            <details id="e-config-optional">
              <summary>Необязательные параметры</summary>
              <div class="form-grid" id="e-config-optional-fields"></div>
            </details>
            <div class="form-grid" id="e-config-source" hidden>
              ${configField("Адрес VPN-шлюза", "e-cfg-gateway", `<input id="e-cfg-gateway" autocomplete="off" placeholder="vpn.example.com" />`, "wireguard openvpn openconnect openfortivpn snx-rs ngate", false, "wireguard openvpn openconnect openfortivpn snx-rs ngate")}
              ${configField("Порт", "e-cfg-port", `<input id="e-cfg-port" type="number" min="1" max="65535" />`, "wireguard openvpn openfortivpn snx-rs", false, "wireguard openvpn openfortivpn")}
              ${configField("Транспорт", "e-cfg-openvpn-proto", `<select id="e-cfg-openvpn-proto"><option value="udp">UDP</option><option value="tcp-client">TCP</option></select>`, "openvpn", false, "openvpn")}
              ${configField("Тип туннеля", "e-cfg-snx-tunnel", `<select id="e-cfg-snx-tunnel"><option value="ipsec">IPsec</option><option value="ssl">SSL</option></select>`, "snx-rs", false, "snx-rs")}
              ${configField("Auth group", "e-cfg-auth-group", `<input id="e-cfg-auth-group" autocomplete="off" />`, "openconnect")}
              ${configField("Версия TLS", "e-cfg-open-connect-tls", `<select id="e-cfg-open-connect-tls"><option value="auto">Автоматически</option><option value="1.2">Только TLS 1.2 (старые Cisco)</option></select><p class="field-hint">Выберите TLS 1.2, если подключение зависает на SSL negotiation.</p>`, "openconnect")}
              ${configField("Login type", "e-cfg-login-type", `<input id="e-cfg-login-type" autocomplete="off" />`, "snx-rs", false, "snx-rs")}
              ${configField("Отпечаток сертификата", "e-cfg-trusted-cert", `<input id="e-cfg-trusted-cert" autocomplete="off" />`, "openconnect openfortivpn")}
              ${configField("Address интерфейса", "e-cfg-wg-address", `<input id="e-cfg-wg-address" autocomplete="off" placeholder="10.0.0.2/32" />`, "wireguard", false, "wireguard")}
              ${configField("PrivateKey", "e-cfg-wg-private-key", `<input id="e-cfg-wg-private-key" type="password" autocomplete="off" />`, "wireguard", false, "wireguard")}
              ${configField("PublicKey пира", "e-cfg-wg-public-key", `<input id="e-cfg-wg-public-key" type="password" autocomplete="off" />`, "wireguard", false, "wireguard")}
              ${configField("PresharedKey", "e-cfg-wg-preshared-key", `<input id="e-cfg-wg-preshared-key" type="password" autocomplete="off" />`, "wireguard")}
              ${configField("AllowedIPs", "e-cfg-wg-allowed-ips", `<input id="e-cfg-wg-allowed-ips" autocomplete="off" />`, "wireguard", false, "wireguard")}
              ${configField("PersistentKeepalive", "e-cfg-wg-keepalive", `<input id="e-cfg-wg-keepalive" type="number" min="0" max="65535" />`, "wireguard")}
              ${configField("CN сертификата", "e-cfg-ngate-common-name", `<input id="e-cfg-ngate-common-name" autocomplete="off" />`, "ngate")}
              ${configField("SHA-1 сертификата", "e-cfg-ngate-sha1", `<input id="e-cfg-ngate-sha1" autocomplete="off" />`, "ngate")}
              ${configField("PIN контейнера", "e-cfg-ngate-pin", `<input id="e-cfg-ngate-pin" type="password" autocomplete="off" />`, "ngate")}
              ${configField("Сертификат сервера NGate (.cer/.pem)", "e-cfg-ngate-trusted-root", `<div class="input-row"><input id="e-cfg-ngate-trusted-root" type="file" accept=".cer,.crt,.pem,application/x-x509-ca-cert" /><button type="button" id="e-cfg-ngate-root-clear" hidden>Убрать</button></div><p class="field-hint" id="e-cfg-ngate-root-name">Публичный сертификат шлюза или его УЦ; сохранится внутри этой бутылки. Это не клиентский закрытый ключ.</p>`, "ngate", true)}
              ${configField("Дополнительные директивы", "e-cfg-extra", `<textarea id="e-cfg-extra" rows="5"></textarea><p class="field-hint">Для OpenVPN вставьте сертификаты и ключи как inline-блоки &lt;ca&gt;, &lt;cert&gt;, &lt;key&gt; и т. п.</p>`, "wireguard openvpn openconnect openfortivpn snx-rs ngate", true)}
            </div>
          </div>
          ${field(
            "Готовый файл (вместо формы)",
            "e-config",
            `<div class="input-row">
               <input id="e-config" placeholder="C:\\vpn\\wg-office.conf" />
               <button type="button" id="e-config-pick">Выбрать…</button>
             </div>
             <p class="field-hint" id="e-config-protocol-hint"></p>
             <p class="field-hint" id="e-config-file-hint" hidden>
               Используется готовый файл. Параметры ручного конструктора не применяются.
             </p>
             <p class="field-hint" id="e-config-hint" hidden>
               Конфиг уже в хранилище — выберите файл, только чтобы заменить.
             </p>
             <p class="field-error" data-for="e-config" hidden></p>`,
          )}
          <div class="field span-2" id="e-creds-check-row" hidden>
            <label class="chk-row" for="e-save-creds">
              <input type="checkbox" id="e-save-creds" />
              сохранить логин и пароль в хранилище
            </label>
          </div>
          <div class="field span-2" id="e-otp-row" hidden>
            <label class="chk-row" for="e-otp">
              <input type="checkbox" id="e-otp" />
              VPN использует второй фактор (одноразовый код)
            </label>
            <p class="field-hint">
              Для OpenVPN/Pritunl и Cisco AnyConnect/OpenConnect. Погребок покажет окно
              только когда Linux-клиент действительно запросит код. Сам код не сохраняется.
            </p>
          </div>
        </div>
      </fieldset>
      <fieldset class="form-section" id="e-section-host" hidden>
        <legend>Windows VPN-клиент · Legacy</legend>
        <p class="section-hint">Существующий host-профиль. Создание новых host-бутылок недоступно.</p>
        <div class="form-grid">
          ${field(
            "Путь к VPN-клиенту",
            "e-client",
            `<input id="e-client" autocomplete="off" placeholder="C:\\Program Files\\Vendor\\vpn.exe" />
             <p class="field-error" data-for="e-client" hidden></p>`,
            true,
          )}
          ${field("Аргументы запуска", "e-client-args", `<input id="e-client-args" autocomplete="off" />`)}
          ${field("Интерфейс (необязательно)", "e-interface", `<input id="e-interface" autocomplete="off" />`)}
          ${field(
            "VPN-шлюзы (через пробел)",
            "e-endpoints",
            `<input id="e-endpoints" autocomplete="off" placeholder="vpn.example.com" />
             <p class="field-error" data-for="e-endpoints" hidden></p>`,
            true,
          )}
        </div>
      </fieldset>
      <fieldset class="form-section">
        <legend>Публикация</legend>
        <p class="section-hint">Что бутылка отдаёт наружу — только на 127.0.0.1.</p>
        <div class="form-grid">
          ${field(
            "Порт SOCKS5",
            "e-socks5",
            `<input id="e-socks5" type="number" value="0" min="0" max="65535" />
             <p class="field-hint">0 — автоподбор свободного порта.</p>
             <p class="field-error" data-for="e-socks5" hidden></p>`,
          )}
          ${field(
            "DNS внутри бутылки",
            "e-dns",
            `<input id="e-dns" placeholder="10.20.30.1" />
             <p class="field-error" data-for="e-dns" hidden></p>`,
          )}
          ${field(
            "TCP-пробросы (через пробел)",
            "e-forwards",
            `<input id="e-forwards" placeholder="10.20.30.15:3389" />
             <p class="field-hint">Формат host:port. Порт на 127.0.0.1 назначит демон.</p>
             <p class="field-error" data-for="e-forwards" hidden></p>`,
            true,
          )}
          ${field(
            "Команда после подъёма",
            "e-launch",
            `<input id="e-launch" placeholder="mstsc /v:127.0.0.1:{forward}" />
             <p class="field-hint">Запустится на хосте, когда туннель поднимется. Подстановки: {forward}, {forward:host:port}, {socks5}.</p>`,
            true,
          )}
        </div>
      </fieldset>
      <fieldset class="form-section">
        <legend>RDP</legend>
        <p class="section-hint">Автоматический вход в системный клиент «Подключение к удалённому рабочему столу».</p>
        <div class="form-grid">
          <div class="field span-2">
            <label class="chk-row" for="e-save-rdp-creds">
              <input type="checkbox" id="e-save-rdp-creds" />
              сохранять логин и пароль и подключаться автоматически
            </label>
            <p class="field-hint">Эти данные отделены от VPN-пароля и хранятся только в зашифрованной БД «Погребка».</p>
          </div>
          ${field(
            "Логин RDP",
            "e-rdp-username",
            `<input id="e-rdp-username" autocomplete="off" placeholder="DOMAIN\\user или user@domain" />
             <p class="field-error" data-for="e-rdp-username" hidden></p>`,
          )}
          ${field(
            "Пароль RDP",
            "e-rdp-password",
            `<input id="e-rdp-password" type="password" autocomplete="new-password" />
             <p class="field-hint" id="e-rdp-password-hint" hidden>Пароль сохранён. Оставьте поле пустым, чтобы не менять его.</p>
             <p class="field-error" data-for="e-rdp-password" hidden></p>`,
          )}
        </div>
      </fieldset>
      <p id="e-error" class="ed-error" hidden></p>
    </div>
    <div class="ed-foot">
      <button type="button" id="e-delete" class="danger" hidden>Удалить бутылку</button>
      <span class="spacer"></span>
      <button type="button" id="e-cancel">Отмена</button>
      <button type="submit" id="e-submit" class="primary">Создать</button>
    </div>
  </form>
  <div id="e-step-creds" class="ed" hidden>
    <div class="ed-scroll">
      <h2>Логин и пароль</h2>
      <p class="section-hint">
        Бутылка «<span id="e-creds-id"></span>» · сохранятся в зашифрованной
        БД, демон получит их только в память при старте.
      </p>
      ${field("Логин", "e-username", `<input id="e-username" autocomplete="username" />`)}
      ${field("Пароль", "e-password", `<input id="e-password" type="password" autocomplete="new-password" />`)}
      <p id="e-creds-error" class="ed-error" hidden></p>
    </div>
    <div class="ed-foot">
      <button type="button" id="e-creds-back">Назад</button>
      <span class="spacer"></span>
      <button type="button" id="e-creds-save" class="primary">Сохранить</button>
    </div>
  </div>`;

  const q = <T extends HTMLElement>(selector: string): T => {
    const element = root.querySelector<T>(selector);
    if (element === null) {
      throw new Error(`разметка редактора: нет ${selector}`);
    }
    return element;
  };
  return {
    form: q<HTMLFormElement>("#editor-form"),
    title: q("#e-title"),
    banner: q("#e-banner"),
    name: q<HTMLInputElement>("#e-name"),
    id: q<HTMLInputElement>("#e-id"),
    protocol: q<HTMLSelectElement>("#e-protocol"),
    envSection: q<HTMLFieldSetElement>("#e-section-env"),
    hostSection: q<HTMLFieldSetElement>("#e-section-host"),
    client: q<HTMLInputElement>("#e-client"),
    args: q<HTMLInputElement>("#e-client-args"),
    endpoints: q<HTMLInputElement>("#e-endpoints"),
    interface: q<HTMLInputElement>("#e-interface"),
    builder: q("#e-config-builder"),
    config: q<HTMLInputElement>("#e-config"),
    configHint: q("#e-config-hint"),
    configFileHint: q("#e-config-file-hint"),
    configProtocolHint: q("#e-config-protocol-hint"),
    credsRow: q("#e-creds-check-row"),
    saveCreds: q<HTMLInputElement>("#e-save-creds"),
    otpRow: q("#e-otp-row"),
    otp: q<HTMLInputElement>("#e-otp"),
    socks5: q<HTMLInputElement>("#e-socks5"),
    dns: q<HTMLInputElement>("#e-dns"),
    forwards: q<HTMLInputElement>("#e-forwards"),
    launch: q<HTMLInputElement>("#e-launch"),
    saveRdpCreds: q<HTMLInputElement>("#e-save-rdp-creds"),
    rdpUsername: q<HTMLInputElement>("#e-rdp-username"),
    rdpPassword: q<HTMLInputElement>("#e-rdp-password"),
    rdpPasswordHint: q("#e-rdp-password-hint"),
    error: q("#e-error"),
    deleteBtn: q<HTMLButtonElement>("#e-delete"),
    cancelBtn: q<HTMLButtonElement>("#e-cancel"),
    submitBtn: q<HTMLButtonElement>("#e-submit"),
    stepCreds: q("#e-step-creds"),
    credsId: q("#e-creds-id"),
    username: q<HTMLInputElement>("#e-username"),
    password: q<HTMLInputElement>("#e-password"),
    credsError: q("#e-creds-error"),
    credsBack: q<HTMLButtonElement>("#e-creds-back"),
    credsSave: q<HTMLButtonElement>("#e-creds-save"),
  };
}

/**
 * Монтирует редактор в `root` (body окна ОС или overlay-контейнер демо):
 * разметка, обработчики, загрузка контекста и профиля для edit.
 */
export async function mountEditor(root: HTMLElement): Promise<void> {
  const refs = buildDom(root);
  const context = await host().context();
  const isEdit = context.id !== null;
  const isActive = context.state !== null && ACTIVE_STATES.has(context.state);

  let idTouched = isEdit; // в edit id readonly — автогенерации нет
  let hasStoredRdpCredentials = false;
  let editorKind: "env" | "host" = "env";

  const syncRdpFields = (): void => {
    refs.rdpUsername.disabled = !refs.saveRdpCreds.checked;
    refs.rdpPassword.disabled = !refs.saveRdpCreds.checked;
    refs.rdpPasswordHint.hidden =
      !refs.saveRdpCreds.checked || !hasStoredRdpCredentials;
  };
  refs.saveRdpCreds.addEventListener("change", syncRdpFields);
  syncRdpFields();

  const configInput = (name: keyof VpnFormValues): HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement => {
    const id = name === "openVpnProto"
      ? "e-cfg-openvpn-proto"
      : `e-cfg-${name.replace(/[A-Z]/g, (letter) => `-${letter.toLowerCase()}`)}`;
    const element = refs.builder.querySelector<HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement>(`#${id}`);
    if (element === null) {
      throw new Error(`разметка конструктора: нет ${id}`);
    }
    return element;
  };

  const ngateRootInput = refs.builder.querySelector<HTMLInputElement>("#e-cfg-ngate-trusted-root");
  const ngateRootClear = refs.builder.querySelector<HTMLButtonElement>("#e-cfg-ngate-root-clear");
  const ngateRootName = refs.builder.querySelector<HTMLElement>("#e-cfg-ngate-root-name");
  if (ngateRootInput === null || ngateRootClear === null || ngateRootName === null) {
    throw new Error("разметка конструктора: нет выбора сертификата NGate");
  }
  const syncNgateRoot = (label: string): void => {
    ngateRootName.textContent = label || "Публичный сертификат шлюза или его УЦ; сохранится внутри этой бутылки.";
    ngateRootClear.hidden = (refs.builder.dataset.ngateTrustedRoot ?? "") === "";
  };
  ngateRootInput.addEventListener("change", () => {
    const file = ngateRootInput.files?.[0];
    if (file === undefined) {
      return;
    }
    void file.arrayBuffer().then((buffer) => {
      if (buffer.byteLength === 0 || buffer.byteLength > 2 * 1024 * 1024) {
        throw new Error("Сертификат пуст или превышает 2 МиБ.");
      }
      const bytes = new Uint8Array(buffer);
      let binary = "";
      for (let offset = 0; offset < bytes.length; offset += 32768) {
        binary += String.fromCharCode(...bytes.subarray(offset, offset + 32768));
      }
      refs.builder.dataset.ngateTrustedRoot = btoa(binary);
      syncNgateRoot(file.name);
      const error = refs.builder.querySelector<HTMLElement>('.field-error[data-for="e-cfg-ngate-trusted-root"]');
      if (error !== null) {
        error.hidden = true;
        error.textContent = "";
      }
    }).catch((error: unknown) => {
      delete refs.builder.dataset.ngateTrustedRoot;
      syncNgateRoot("");
      showFieldError("e-cfg-ngate-trusted-root", error instanceof Error ? error.message : String(error));
    });
  });
  ngateRootClear.addEventListener("click", () => {
    ngateRootInput.value = "";
    delete refs.builder.dataset.ngateTrustedRoot;
    syncNgateRoot("");
  });

  const readVpnValues = (): VpnFormValues => ({
    gateway: configInput("gateway").value,
    port: configInput("port").value,
    openVpnProto: configInput("openVpnProto").value,
    snxTunnel: configInput("snxTunnel").value,
    authGroup: configInput("authGroup").value,
    openConnectTls: configInput("openConnectTls").value,
    loginType: configInput("loginType").value,
    trustedCert: configInput("trustedCert").value,
    wgAddress: configInput("wgAddress").value,
    wgPrivateKey: configInput("wgPrivateKey").value,
    wgPublicKey: configInput("wgPublicKey").value,
    wgPresharedKey: configInput("wgPresharedKey").value,
    wgAllowedIps: configInput("wgAllowedIps").value,
    wgKeepalive: configInput("wgKeepalive").value,
    ngateCommonName: configInput("ngateCommonName").value,
    ngateSha1: configInput("ngateSha1").value,
    ngatePin: configInput("ngatePin").value,
    ngateTrustedRoot: refs.builder.dataset.ngateTrustedRoot ?? "",
    extra: configInput("extra").value,
    wgPeerExtra: refs.builder.dataset.wgPeerExtra ?? "",
    openVpnExtraRemotes: refs.builder.dataset.openVpnExtraRemotes ?? "",
    openVpnAuth: refs.builder.dataset.openVpnAuth === "true",
  });

  const fillVpnValues = (values: VpnFormValues): void => {
    for (const [name, value] of Object.entries(values)) {
      if (name === "wgPeerExtra" || name === "openVpnExtraRemotes" || name === "openVpnAuth" || name === "ngateTrustedRoot") {
        continue;
      }
      configInput(name as keyof VpnFormValues).value = String(value);
    }
    refs.builder.dataset.ngateTrustedRoot = values.ngateTrustedRoot;
    if (values.ngateTrustedRoot === "") {
      ngateRootInput.value = "";
    }
    syncNgateRoot(values.ngateTrustedRoot === "" ? "" : "Сертификат сохранён в профиле бутылки");
    refs.builder.dataset.wgPeerExtra = values.wgPeerExtra;
    refs.builder.dataset.openVpnExtraRemotes = values.openVpnExtraRemotes;
    refs.builder.dataset.openVpnAuth = String(values.openVpnAuth);
  };

  let configFileSelected = false;
  const syncConfigFileMode = (clearValues: boolean): void => {
    const useFile = refs.config.value.trim() !== "";
    if (clearValues && useFile !== configFileSelected) {
      fillVpnValues(
        useFile
          ? EMPTY_VPN_FORM_VALUES
          : isTunnelProtocol(refs.protocol.value)
            ? defaultVpnFormValues(refs.protocol.value)
            : EMPTY_VPN_FORM_VALUES,
      );
      for (const error of refs.builder.querySelectorAll<HTMLElement>(".field-error")) {
        error.hidden = true;
        error.textContent = "";
      }
      for (const fieldEl of refs.builder.querySelectorAll<HTMLElement>("[aria-invalid]")) {
        fieldEl.removeAttribute("aria-invalid");
      }
    }
    configFileSelected = useFile;
    refs.builder.hidden = useFile;
    refs.configFileHint.hidden = !useFile;
  };
  refs.config.addEventListener("input", () => syncConfigFileMode(true));

  const syncCredsRow = (): void => {
    refs.credsRow.hidden = !protocolSupportsCredentials(refs.protocol.value);
    refs.otpRow.hidden = !protocolSupportsOtp(refs.protocol.value);
    if (isTunnelProtocol(refs.protocol.value)) {
      refs.configProtocolHint.textContent = protocolConfigHint(refs.protocol.value);
    }
  };

  const syncProtocol = (): void => {
    const protocol = refs.protocol.value;
    const required = refs.builder.querySelector<HTMLElement>("#e-config-required");
    const optionalFields = refs.builder.querySelector<HTMLElement>("#e-config-optional-fields");
    const optional = refs.builder.querySelector<HTMLDetailsElement>("#e-config-optional");
    const source = refs.builder.querySelector<HTMLElement>("#e-config-source");
    if (required === null || optionalFields === null || optional === null || source === null) {
      throw new Error("разметка конструктора: нет групп обязательных параметров");
    }
    optional.open = false;
    for (const element of refs.builder.querySelectorAll<HTMLElement>("[data-protocols]")) {
      const visible = (element.dataset.protocols ?? "").split(" ").includes(protocol);
      element.hidden = !visible;
      if (!visible) {
        source.append(element);
        continue;
      }
      const isRequired = (element.dataset.requiredProtocols ?? "")
        .split(" ")
        .includes(protocol);
      (isRequired ? required : optionalFields).append(element);
    }
    const gatewayLabel = refs.builder.querySelector<HTMLLabelElement>('label[for="e-cfg-gateway"]');
    if (gatewayLabel !== null) {
      gatewayLabel.textContent = protocol === "openconnect" || protocol === "ngate"
        ? "URL VPN-шлюза"
        : "Адрес VPN-шлюза";
    }
    const trustedLabel = refs.builder.querySelector<HTMLLabelElement>('label[for="e-cfg-trusted-cert"]');
    if (trustedLabel !== null) {
      trustedLabel.textContent = protocol === "openfortivpn"
        ? "trusted-cert SHA-256"
        : "servercert";
    }
    syncCredsRow();
  };
  refs.protocol.addEventListener("change", () => {
    if (isTunnelProtocol(refs.protocol.value) && refs.config.value.trim() === "") {
      fillVpnValues(defaultVpnFormValues(refs.protocol.value));
    }
    syncProtocol();
  });
  refs.name.addEventListener("input", () => {
    if (!idTouched) {
      refs.id.value = suggestId(refs.name.value);
    }
  });
  refs.id.addEventListener("input", () => {
    idTouched = true;
  });
  root
    .querySelector<HTMLButtonElement>("#e-config-pick")
    ?.addEventListener("click", () => {
      void host()
        .pickConfig()
        .then((path) => {
          if (path !== null) {
            refs.config.value = path;
            syncConfigFileMode(true);
          }
        });
    });

  const clearErrors = (): void => {
    for (const error of root.querySelectorAll<HTMLElement>(".field-error")) {
      error.hidden = true;
      error.textContent = "";
    }
    for (const fieldEl of root.querySelectorAll<HTMLElement>("[aria-invalid]")) {
      fieldEl.removeAttribute("aria-invalid");
    }
    refs.error.hidden = true;
    refs.error.textContent = "";
    refs.credsError.hidden = true;
    refs.credsError.textContent = "";
  };

  const showFieldError = (fieldId: string, message: string): boolean => {
    const error = root.querySelector<HTMLElement>(`.field-error[data-for="${fieldId}"]`);
    const fieldEl = root.querySelector<HTMLElement>(`#${fieldId}`);
    if (error === null || fieldEl === null) {
      return false;
    }
    error.textContent = message;
    error.hidden = false;
    fieldEl.setAttribute("aria-invalid", "true");
    const optionalGroup = fieldEl.closest<HTMLDetailsElement>("details");
    if (optionalGroup !== null) {
      optionalGroup.open = true;
    }
    fieldEl.focus();
    return true;
  };

  const readForm = (): SaveBottleArgsWire => {
    const args: SaveBottleArgsWire = {
      id: refs.id.value.trim(),
      name: refs.name.value.trim(),
      kind: editorKind,
      is_edit: isEdit,
      socks5: Number.parseInt(refs.socks5.value, 10) || 0,
      forwards: refs.forwards.value.split(/[\s,]+/).filter((v) => v !== ""),
      save_credentials: editorKind === "env" &&
        protocolSupportsCredentials(refs.protocol.value) &&
        refs.saveCreds.checked,
      save_rdp_credentials: refs.saveRdpCreds.checked,
    };
    if (args.save_rdp_credentials) {
      args.rdp_username = refs.rdpUsername.value.trim();
      args.rdp_password = refs.rdpPassword.value;
    }
    if (editorKind === "host") {
      args.client = refs.client.value.trim();
      args.endpoints = refs.endpoints.value.split(/[\s,]+/).filter((v) => v !== "");
      if (refs.args.value.trim() !== "") {
        args.args = refs.args.value.trim();
      }
      if (refs.interface.value.trim() !== "") {
        args.interface = refs.interface.value.trim();
      }
    } else {
      args.protocol = isTunnelProtocol(refs.protocol.value)
        ? refs.protocol.value
        : "wireguard";
      args.otp = protocolSupportsOtp(args.protocol) && refs.otp.checked;
      const config = refs.config.value.trim();
      if (config !== "") {
        args.config_path = config;
      } else {
        args.config_text = generateVpnConfig(
          args.protocol,
          readVpnValues(),
          args.save_credentials === true,
        );
      }
    }
    if (refs.dns.value.trim() !== "") {
      args.dns = refs.dns.value.trim();
    }
    if (refs.launch.value.trim() !== "") {
      args.launch = refs.launch.value.trim();
    }
    return args;
  };

  const validateRdpCredentials = (args: SaveBottleArgsWire, onCredsStep: boolean): boolean => {
    if (!args.save_rdp_credentials) {
      return true;
    }
    let fieldId: string | null = null;
    let message = "";
    if (args.rdp_username === "") {
      fieldId = "e-rdp-username";
      message = "Укажите логин RDP.";
    } else if (args.rdp_password === "" && !hasStoredRdpCredentials) {
      fieldId = "e-rdp-password";
      message = "Укажите пароль RDP.";
    }
    if (fieldId !== null) {
      showFieldError(fieldId, message);
      if (onCredsStep) {
        refs.stepCreds.hidden = true;
        refs.form.hidden = false;
      }
      return false;
    }
    return true;
  };

  const showSaveError = (message: string, onCredsStep: boolean): void => {
    const fieldId = fieldForError(message);
    if (fieldId !== null && showFieldError(fieldId, message)) {
      if (onCredsStep) {
        // Поле на первом шаге — вернуться к нему.
        refs.stepCreds.hidden = true;
        refs.form.hidden = false;
      }
      return;
    }
    const target = onCredsStep ? refs.credsError : refs.error;
    target.textContent = message;
    target.hidden = false;
  };

  const doSave = async (args: SaveBottleArgsWire, onCredsStep: boolean): Promise<void> => {
    try {
      await gui().saveBottle(args);
      host().close();
    } catch (error) {
      showSaveError(error instanceof Error ? error.message : String(error), onCredsStep);
    }
  };

  const showVpnConfigError = (error: unknown, onCredsStep: boolean): boolean => {
    if (!(error instanceof VpnConfigError)) {
      return false;
    }
    showFieldError(`e-cfg-${error.field.replace(/[A-Z]/g, (letter) => `-${letter.toLowerCase()}`)}`, error.message);
    if (onCredsStep) {
      refs.stepCreds.hidden = true;
      refs.form.hidden = false;
    }
    return true;
  };

  refs.form.addEventListener("submit", (event) => {
    event.preventDefault();
    clearErrors();
    let args: SaveBottleArgsWire;
    try {
      args = readForm();
    } catch (error) {
      if (!showVpnConfigError(error, false)) {
        throw error;
      }
      return;
    }
    if (!isEdit) {
      const idError = validateBottleId(args.id);
      if (idError !== null) {
        showFieldError("e-id", idError);
        return;
      }
    }
    if (args.name === "") {
      showFieldError("e-id", "");
      refs.error.textContent = "Укажите имя бутылки.";
      refs.error.hidden = false;
      return;
    }
    if (!validateRdpCredentials(args, false)) {
      return;
    }
    if (args.save_credentials === true) {
      // Второй шаг: логин/пароль для хранилища.
      refs.credsId.textContent = args.id;
      refs.form.hidden = true;
      refs.stepCreds.hidden = false;
      refs.username.focus();
      return;
    }
    void doSave(args, false);
  });

  refs.credsBack.addEventListener("click", () => {
    refs.stepCreds.hidden = true;
    refs.form.hidden = false;
  });
  refs.credsSave.addEventListener("click", () => {
    refs.credsError.hidden = true;
    const username = refs.username.value.trim();
    if (username === "") {
      refs.credsError.textContent = "Укажите логин.";
      refs.credsError.hidden = false;
      refs.username.focus();
      return;
    }
    let args: SaveBottleArgsWire;
    try {
      args = readForm();
    } catch (error) {
      if (!showVpnConfigError(error, true)) {
        throw error;
      }
      return;
    }
    if (!validateRdpCredentials(args, true)) {
      return;
    }
    args.username = username;
    args.password = refs.password.value;
    void doSave(args, true);
  });

  refs.cancelBtn.addEventListener("click", () => {
    host().close();
  });
  refs.deleteBtn.addEventListener("click", () => {
    const id = context.id;
    if (id === null) {
      return;
    }
    if (
      !confirmDelete(
        `Удалить бутылку «${id}»? Профиль, конфиг и сохранённые ` +
          "логин/пароль будут стёрты из хранилища без возможности восстановления.",
      )
    ) {
      return;
    }
    void gui()
      .deleteBottle(id)
      .then(() => {
        host().close();
      })
      .catch((error: unknown) => {
        refs.error.textContent =
          error instanceof Error ? error.message : String(error);
        refs.error.hidden = false;
      });
  });

  // Режим edit: профиль в форму, id readonly, удаление и баннер.
  if (isEdit && context.id !== null) {
    const data = await gui().getBottle(context.id);
    if (data === null) {
      refs.error.textContent = `Профиль бутылки не найден: ${context.id}`;
      refs.error.hidden = false;
      refs.submitBtn.disabled = true;
      return;
    }
    if (data.profile.kind === "host") {
      editorKind = "host";
      refs.envSection.hidden = true;
      refs.hostSection.hidden = false;
    }
    hasStoredRdpCredentials = data.has_rdp_credentials;
    fillForm(refs, data);
    refs.configHint.hidden = !data.has_config;
    if (data.has_config && "protocol" in data.profile.vpn) {
      refs.config.placeholder = data.profile.vpn.config;
      if (data.config_text !== null) {
        fillVpnValues(parseVpnConfig(data.profile.vpn.protocol, data.config_text));
      }
    }
    refs.id.readOnly = true;
    refs.title.textContent = `Изменить «${data.profile.name}»`;
    refs.submitBtn.textContent = "Сохранить";
    refs.deleteBtn.hidden = false;
    if (isActive) {
      refs.banner.hidden = false;
      refs.deleteBtn.disabled = true;
      refs.deleteBtn.title = "Сначала остановите бутылку";
    }
  }
  if (!isEdit && isTunnelProtocol(refs.protocol.value)) {
    fillVpnValues(defaultVpnFormValues(refs.protocol.value));
  }
  syncProtocol();
  // При открытии edit сохранённый конфиг уже разобран в форму: только синхронизируем видимость.
  syncConfigFileMode(false);
}

/** Заполняет форму профилем из БД (edit). */
function fillForm(
  refs: EditorRefs,
  data: BottleEditorDataWire,
): void {
  const profile = data.profile;
  refs.id.value = profile.id;
  refs.name.value = profile.name;
  refs.socks5.value = String(profile.expose.socks5);
  refs.forwards.value = profile.expose.forwards.map((f) => f.target).join(" ");
  refs.dns.value = profile.expose.dns ?? "";
  refs.launch.value = profile.expose.launch ?? "";
  refs.saveRdpCreds.checked = data.has_rdp_credentials;
  refs.rdpUsername.value = data.rdp_username ?? "";
  refs.rdpPassword.value = "";
  refs.rdpUsername.disabled = !data.has_rdp_credentials;
  refs.rdpPassword.disabled = !data.has_rdp_credentials;
  refs.rdpPasswordHint.hidden = !data.has_rdp_credentials;
  if (profile.kind === "env" && "protocol" in profile.vpn) {
    refs.protocol.value = profile.vpn.protocol;
    refs.otp.checked = profile.vpn.otp === true;
    // Сам конфиг — в БД; поле файла пустое (подстановка — placeholder).
  } else if (profile.kind === "host" && "client" in profile.vpn) {
    refs.client.value = profile.vpn.client;
    refs.args.value = profile.vpn.args ?? "";
    refs.endpoints.value = profile.vpn.endpoints.join(" ");
    refs.interface.value = profile.vpn.interface ?? "";
  }
}
