// Тесты редактора бутылки: валидация и автогенерация id,
// создание только Linux-окружения, редактирование и удаление старых host-профилей,
// креды для всех env-протоколов кроме WireGuard, дубль id — ошибкой в поле, баннер
// «после перезапуска» и запрет удаления у поднятой бутылки, удаление
// с подтверждением. Мост GuiApi и окружение окна — заглушки.

import { afterEach, describe, expect, it, vi } from "vitest";
import type { GuiApi } from "./backend";
import type {
  BottleEditorDataWire,
  EditorContextWire,
  SaveBottleArgsWire,
} from "./ipc";

function makeGuiApi(overrides: Partial<GuiApi> = {}): GuiApi {
  return {
    listBottles: vi.fn(async () => []),
    daemonConnect: vi.fn(async () => {}),
    startBottle: vi.fn(async () => {}),
    stopBottle: vi.fn(async () => {}),
    submitOtp: vi.fn(async () => {}),
    cancelOtp: vi.fn(async () => {}),
    launchRdp: vi.fn(async () => {}),
    stopDaemon: vi.fn(async () => {}),
    daemonStats: vi.fn(async () => {
      throw new Error("не нужен в тестах редактора");
    }),
    doctor: vi.fn(async () => []),
    inspectAppliances: vi.fn(async () => []),
    upgradeAppliance: vi.fn(async () => ({ previous: null, current: "5" })),
    guiLogRecent: vi.fn(async () => []),
    logsDir: vi.fn(async () => "/tmp/pogrebok-logs"),
    changePassword: vi.fn(async () => null),
    dataDir: vi.fn(async () => "/tmp/pogrebok-data"),
    getSetting: vi.fn(async () => null),
    setSetting: vi.fn(async () => {}),
    applyWindowSize: vi.fn(async () => {}),
    updateCredentials: vi.fn(async () => {}),
    updateBottleCredentials: vi.fn(async () => {}),
    logEvent: vi.fn(async () => {}),
    openEditor: vi.fn(async () => {}),
    getBottle: vi.fn(async () => null),
    saveBottle: vi.fn(async () => {}),
    exportProfiles: vi.fn(async () => 0),
    exportBottle: vi.fn(async () => {}),
    importProfiles: vi.fn(async () => ({ created: 0, updated: 0, requires_confirmation: false, conflicts: [] })),
    importNewBottle: vi.fn(async () => "office-c"),
    importBottle: vi.fn(async () => ({ kind: "config" as const, updated: 1, requires_confirmation: false, description: "текстовый VPN-конфиг" })),
    deleteBottle: vi.fn(async () => {}),
    ...overrides,
  };
}

function makeHost(context: EditorContextWire) {
  return {
    context: vi.fn(async () => context),
    pickConfig: vi.fn(async () => null as string | null),
    close: vi.fn(),
  };
}

/** Свежие модули + контейнер; module-level host/api не текут между тестами. */
async function boot(context: EditorContextWire, guiOverrides: Partial<GuiApi> = {}) {
  vi.resetModules();
  const editor = await import("./editor");
  const backend = await import("./backend");
  const api = makeGuiApi(guiOverrides);
  backend.setGuiApi(api);
  const host = makeHost(context);
  editor.setEditorHost(host);
  const root = document.createElement("div");
  document.body.append(root);
  await editor.mountEditor(root);
  return { editor, api, host, root };
}

function input(root: HTMLElement, selector: string, value: string): void {
  const field = root.querySelector<HTMLInputElement>(selector);
  if (field === null) {
    throw new Error(`нет поля ${selector}`);
  }
  field.value = value;
  field.dispatchEvent(new Event("input"));
}

function submit(root: HTMLElement): void {
  root
    .querySelector<HTMLFormElement>("#editor-form")
    ?.dispatchEvent(new Event("submit", { cancelable: true }));
}

async function until(check: () => void): Promise<void> {
  await vi.waitFor(check, { timeout: 1000, interval: 10 });
}

const EDITOR_DATA: BottleEditorDataWire = {
  profile: {
    id: "office-a",
    name: "Офис А",
    kind: "env",
    vpn: { protocol: "wireguard", config: "wg-office-a.conf" },
    expose: {
      socks5: 55123,
      forwards: [{ listen: 13389, target: "10.20.30.15:3389" }],
      dns: "10.20.30.1",
      launch: "mstsc",
    },
  },
  has_credentials: false,
  vpn_username: null,
  has_config: true,
  has_rdp_credentials: false,
  rdp_username: null,
  config_text: "[Interface]\nAddress = 10.20.30.2/32\nPrivateKey = AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\nDNS = 10.20.30.1\n\n[Peer]\nPublicKey = BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=\nEndpoint = vpn.example.com:51820\nAllowedIPs = 10.20.30.0/24\nTable = 42\n",
};

const HOST_EDITOR_DATA: BottleEditorDataWire = {
  profile: {
    id: "legacy-ac",
    name: "Старый Windows-клиент",
    kind: "host",
    vpn: {
      client: "C:\\vpn\\client.exe",
      args: "connect",
      endpoints: ["vpn.example.com"],
    },
    expose: { socks5: 0, forwards: [], dns: null, launch: null },
  },
  has_credentials: false,
  vpn_username: null,
  has_config: false,
  has_rdp_credentials: false,
  rdp_username: null,
  config_text: null,
};

afterEach(() => {
  document.body.innerHTML = "";
  vi.restoreAllMocks();
});

describe("чистые функции редактора", () => {
  it("validateBottleId: пустой, заглавные и ведущий дефис — ошибки", async () => {
    const { editor } = await boot({ id: null, state: null });
    expect(editor.validateBottleId("")).not.toBeNull();
    expect(editor.validateBottleId("Office")).not.toBeNull();
    expect(editor.validateBottleId("-office")).not.toBeNull();
    expect(editor.validateBottleId("офис")).not.toBeNull();
    expect(editor.validateBottleId("office-a")).toBeNull();
    expect(editor.validateBottleId("a1")).toBeNull();
  });

  it("suggestId: транслит кириллицы, схлопывание дефисов", async () => {
    const { editor } = await boot({ id: null, state: null });
    expect(editor.suggestId("Офис Б")).toBe("ofis-b");
    expect(editor.suggestId("VPN-Corp 2")).toBe("vpn-corp-2");
    expect(editor.suggestId("Ёлка Щука")).toBe("elka-schuka");
    expect(editor.suggestId(" — пробелы — ")).toBe("probely");
    expect(editor.suggestId("")).toBe("");
  });

  it("fieldForError: дубль id — на поле идентификатора", async () => {
    const { editor } = await boot({ id: null, state: null });
    expect(
      editor.fieldForError("бутылка с id «office-a» уже существует — выберите другой id"),
    ).toBe("e-id");
    expect(editor.fieldForError("укажите файл конфигурации туннеля")).toBe("e-config");
    expect(editor.fieldForError("проброс «x»: ожидается формат host:port")).toBe(
      "e-forwards",
    );
    expect(editor.fieldForError("что-то незнакомое")).toBeNull();
  });
});

describe("форма создания", () => {
  it("id генерируется из имени, пока пользователь не тронул поле", async () => {
    const { root } = await boot({ id: null, state: null });
    input(root, "#e-name", "Офис Б");
    expect(root.querySelector<HTMLInputElement>("#e-id")?.value).toBe("ofis-b");
    input(root, "#e-id", "custom-id");
    input(root, "#e-name", "Другой офис");
    expect(root.querySelector<HTMLInputElement>("#e-id")?.value).toBe("custom-id");
  });

  it("создание предлагает только Linux-окружение, без переключателя на host", async () => {
    const { root } = await boot({ id: null, state: null });
    expect(root.querySelector<HTMLElement>("#e-section-env")?.hidden).toBe(false);
    expect(root.querySelector<HTMLElement>("#e-section-host")?.hidden).toBe(true);
    expect(root.querySelector('[data-kind="host"]')).toBeNull();
    expect(root.querySelector("#e-kind")).toBeNull();
  });

  it("обязательные параметры зависят от протокола, остальные свёрнуты", async () => {
    const { root } = await boot({ id: null, state: null });
    const protocol = root.querySelector<HTMLSelectElement>("#e-protocol")!;
    const optional = root.querySelector<HTMLDetailsElement>("#e-config-optional")!;
    const expected: Record<string, string[]> = {
      wireguard: ["e-cfg-gateway", "e-cfg-port", "e-cfg-wg-address", "e-cfg-wg-private-key", "e-cfg-wg-public-key", "e-cfg-wg-allowed-ips"],
      openvpn: ["e-cfg-gateway", "e-cfg-port", "e-cfg-openvpn-proto"],
      openconnect: ["e-cfg-gateway"],
      openfortivpn: ["e-cfg-gateway", "e-cfg-port"],
      "snx-rs": ["e-cfg-gateway", "e-cfg-snx-tunnel", "e-cfg-login-type"],
      ngate: ["e-cfg-gateway"],
    };
    for (const [value, requiredIds] of Object.entries(expected)) {
      protocol.value = value;
      protocol.dispatchEvent(new Event("change"));
      const actual = Array.from(
        root.querySelectorAll<HTMLElement>("#e-config-required > [data-protocols]"),
      ).map((field) => field.querySelector("input, select, textarea")?.id ?? "");
      expect(actual.sort(), value).toEqual([...requiredIds].sort());
      expect(optional.open, value).toBe(false);
      const optionalVisible = Array.from(
        root.querySelectorAll<HTMLElement>("#e-config-optional-fields > [data-protocols]"),
      ).filter((field) => !field.hidden);
      expect(optionalVisible.length, value).toBeGreaterThan(0);
    }
    protocol.value = "snx-rs";
    protocol.dispatchEvent(new Event("change"));
    expect(
      root.querySelector("#e-cfg-port")?.closest("#e-config-optional-fields"),
    ).not.toBeNull();
  });

  it("ошибка в необязательной группе раскрывает её", async () => {
    const { root, api } = await boot({ id: null, state: null });
    input(root, "#e-name", "Офис Б");
    const protocol = root.querySelector<HTMLSelectElement>("#e-protocol")!;
    protocol.value = "openfortivpn";
    protocol.dispatchEvent(new Event("change"));
    input(root, "#e-cfg-gateway", "vpn.example.com");
    input(root, "#e-cfg-trusted-cert", "not-a-sha256");
    const optional = root.querySelector<HTMLDetailsElement>("#e-config-optional")!;
    expect(optional.open).toBe(false);
    submit(root);
    expect(optional.open).toBe(true);
    expect(root.querySelector<HTMLElement>('.field-error[data-for="e-cfg-trusted-cert"]')?.hidden).toBe(false);
    expect(api.saveBottle).not.toHaveBeenCalled();
  });

  it("2FA доступна только OpenVPN и сохраняется как настройка профиля", async () => {
    const { root, api } = await boot({ id: null, state: null });
    input(root, "#e-name", "Офис Б");
    const protocol = root.querySelector<HTMLSelectElement>("#e-protocol")!;
    const row = root.querySelector<HTMLElement>("#e-otp-row")!;
    expect(row.hidden).toBe(true);

    protocol.value = "openvpn";
    protocol.dispatchEvent(new Event("change"));
    expect(row.hidden).toBe(false);
    root.querySelector<HTMLInputElement>("#e-otp")!.click();
    input(root, "#e-config", "C:\\vpn\\office-b.ovpn");
    submit(root);
    await until(() => expect(api.saveBottle).toHaveBeenCalledTimes(1));
    const args = (api.saveBottle as ReturnType<typeof vi.fn>).mock.calls[0]?.[0] as SaveBottleArgsWire;
    expect(args).toMatchObject({ protocol: "openvpn", otp: true });
  });

  it("при смене OpenVPN на неподдерживаемый протокол флаг 2FA не отправляется включённым", async () => {
    const { root, api } = await boot({ id: null, state: null });
    input(root, "#e-name", "Офис Б");
    const protocol = root.querySelector<HTMLSelectElement>("#e-protocol")!;
    protocol.value = "openvpn";
    protocol.dispatchEvent(new Event("change"));
    root.querySelector<HTMLInputElement>("#e-otp")!.click();
    protocol.value = "openfortivpn";
    protocol.dispatchEvent(new Event("change"));
    expect(root.querySelector<HTMLElement>("#e-otp-row")?.hidden).toBe(true);
    input(root, "#e-config", "C:\\vpn\\office-b.conf");
    submit(root);
    await until(() => expect(api.saveBottle).toHaveBeenCalledTimes(1));
    const args = (api.saveBottle as ReturnType<typeof vi.fn>).mock.calls[0]?.[0] as SaveBottleArgsWire;
    expect(args).toMatchObject({ protocol: "openfortivpn", otp: false });
  });

  it("Cisco AnyConnect поддерживает 2FA и сохраняет режим TLS 1.2", async () => {
    const { root, api } = await boot({ id: null, state: null });
    input(root, "#e-name", "Велесстрой");
    const protocol = root.querySelector<HTMLSelectElement>("#e-protocol")!;
    protocol.value = "openconnect";
    protocol.dispatchEvent(new Event("change"));
    expect(root.querySelector<HTMLElement>("#e-otp-row")?.hidden).toBe(false);
    root.querySelector<HTMLInputElement>("#e-otp")!.click();
    input(root, "#e-cfg-gateway", "vpn.example.com");
    input(root, "#e-cfg-open-connect-tls", "1.2");
    submit(root);
    await until(() => expect(api.saveBottle).toHaveBeenCalledTimes(1));
    const args = (api.saveBottle as ReturnType<typeof vi.fn>).mock.calls[0]?.[0] as SaveBottleArgsWire;
    expect(args).toMatchObject({ protocol: "openconnect", otp: true });
    expect(args.config_text).toContain("pogrebokTlsMax = TLSv1.2");
  });

  it("чекбокс кредов доступен всем env-протоколам кроме WireGuard", async () => {
    const { root } = await boot({ id: null, state: null });
    const row = root.querySelector<HTMLElement>("#e-creds-check-row");
    const protocol = root.querySelector<HTMLSelectElement>("#e-protocol");
    expect(row?.hidden).toBe(true); // wireguard по умолчанию
    for (const value of ["openvpn", "openconnect", "openfortivpn", "snx-rs", "ngate"]) {
      if (protocol !== null) {
        protocol.value = value;
        protocol.dispatchEvent(new Event("change"));
      }
      expect(row?.hidden, value).toBe(false);
    }
    if (protocol !== null) {
      protocol.value = "wireguard";
      protocol.dispatchEvent(new Event("change"));
    }
    expect(row?.hidden).toBe(true);
  });

  it.each(["wireguard", "openvpn", "openconnect", "openfortivpn", "snx-rs", "ngate"])(
    "протокол %s сохраняется без подмены",
    async (value) => {
      const { root, api } = await boot({ id: null, state: null });
      input(root, "#e-name", "Офис Б");
      const protocol = root.querySelector<HTMLSelectElement>("#e-protocol");
      if (protocol !== null) {
        protocol.value = value;
        protocol.dispatchEvent(new Event("change"));
      }
      input(root, "#e-config", "C:\\vpn\\office-b.conf");
      submit(root);
      await until(() => {
        expect(api.saveBottle).toHaveBeenCalledTimes(1);
      });
      const args = (api.saveBottle as ReturnType<typeof vi.fn>).mock.calls[0]?.[0] as SaveBottleArgsWire;
      expect(args.protocol).toBe(value);
    },
  );

  it.each([
    ["openconnect", "server = https://vpn.example.com"],
    ["openfortivpn", "host = vpn.example.com\nport = 443"],
  ])("форма %s создаёт конфиг без файла", async (value, expected) => {
    const { root, api } = await boot({ id: null, state: null });
    input(root, "#e-name", "Офис Б");
    const protocol = root.querySelector<HTMLSelectElement>("#e-protocol");
    if (protocol !== null) {
      protocol.value = value;
      protocol.dispatchEvent(new Event("change"));
    }
    input(root, "#e-cfg-gateway", "vpn.example.com");
    submit(root);
    await until(() => expect(api.saveBottle).toHaveBeenCalledTimes(1));
    const args = (api.saveBottle as ReturnType<typeof vi.fn>).mock.calls[0]?.[0] as SaveBottleArgsWire;
    expect(args.config_path).toBeUndefined();
    expect(args.config_text).toContain(expected);
  });

  it("готовый файл имеет приоритет над заполненной формой", async () => {
    const { root, api } = await boot({ id: null, state: null });
    input(root, "#e-name", "Офис Б");
    input(root, "#e-cfg-gateway", "vpn.example.com");
    input(root, "#e-config", "C:\\vpn\\wg-office-b.conf");
    submit(root);
    await until(() => expect(api.saveBottle).toHaveBeenCalledTimes(1));
    const args = (api.saveBottle as ReturnType<typeof vi.fn>).mock.calls[0]?.[0] as SaveBottleArgsWire;
    expect(args.config_path).toBe("C:\\vpn\\wg-office-b.conf");
    expect(args.config_text).toBeUndefined();
  });

  it("выбор готового файла скрывает конструктор и очищает параметры и секреты", async () => {
    const { root, host } = await boot({ id: null, state: null });
    host.pickConfig.mockResolvedValue("C:\\vpn\\office-b.ovpn");
    const protocol = root.querySelector<HTMLSelectElement>("#e-protocol")!;
    protocol.value = "openvpn";
    protocol.dispatchEvent(new Event("change"));
    input(root, "#e-cfg-gateway", "vpn.example.com");
    input(root, "#e-cfg-extra", "auth-user-pass");
    const builder = root.querySelector<HTMLElement>("#e-config-builder")!;
    builder.dataset.wgPeerExtra = "Table = 42";
    builder.dataset.ngateTrustedRoot = "certificate";

    root.querySelector<HTMLButtonElement>("#e-config-pick")!.click();
    await until(() => expect(builder.hidden).toBe(true));

    expect(root.querySelector<HTMLInputElement>("#e-config")?.value).toBe("C:\\vpn\\office-b.ovpn");
    expect(root.querySelector<HTMLInputElement>("#e-cfg-gateway")?.value).toBe("");
    expect(root.querySelector<HTMLTextAreaElement>("#e-cfg-extra")?.value).toBe("");
    expect(builder.dataset.wgPeerExtra).toBe("");
    expect(builder.dataset.ngateTrustedRoot).toBe("");
    expect(root.querySelector<HTMLElement>("#e-config-file-hint")?.hidden).toBe(false);

    protocol.value = "wireguard";
    protocol.dispatchEvent(new Event("change"));
    expect(builder.hidden).toBe(true);
    expect(root.querySelector<HTMLInputElement>("#e-cfg-wg-private-key")?.value).toBe("");
  });

  it("ручной ввод пути очищает форму, а удаление пути возвращает чистые значения по умолчанию", async () => {
    const { root } = await boot({ id: null, state: null });
    const builder = root.querySelector<HTMLElement>("#e-config-builder")!;
    input(root, "#e-cfg-wg-private-key", "temporary-private-key");
    builder.dataset.openVpnExtraRemotes = "remote backup.example.com 1194";

    input(root, "#e-config", "C:\\vpn\\wg-office-b.conf");
    expect(builder.hidden).toBe(true);
    expect(root.querySelector<HTMLInputElement>("#e-cfg-wg-private-key")?.value).toBe("");
    expect(builder.dataset.openVpnExtraRemotes).toBe("");

    input(root, "#e-config", "");
    expect(builder.hidden).toBe(false);
    expect(root.querySelector<HTMLElement>("#e-config-file-hint")?.hidden).toBe(true);
    expect(root.querySelector<HTMLInputElement>("#e-cfg-wg-private-key")?.value).toBe("");
    expect(builder.dataset.openVpnExtraRemotes).toBe("");
    expect(root.querySelector<HTMLInputElement>("#e-cfg-port")?.value).toBe("51820");
    expect(root.querySelector<HTMLInputElement>("#e-cfg-wg-allowed-ips")?.value).toBe("0.0.0.0/0");
  });

  it("без файла и параметров формы — ошибка у шлюза, сохранения нет", async () => {
    const { root, api } = await boot({ id: null, state: null });
    input(root, "#e-name", "Офис Б");
    submit(root);
    const error = root.querySelector<HTMLElement>('.field-error[data-for="e-cfg-gateway"]');
    expect(error?.hidden).toBe(false);
    expect(error?.textContent).toContain("обязательное");
    expect(api.saveBottle).not.toHaveBeenCalled();
  });

  it("валидная wireguard-бутылка сохраняется и закрывает окно", async () => {
    const { root, api, host } = await boot({ id: null, state: null });
    input(root, "#e-name", "Офис Б");
    input(root, "#e-config", "C:\\vpn\\wg-office-b.conf");
    input(root, "#e-forwards", "10.20.30.15:3389");
    submit(root);
    await until(() => {
      expect(api.saveBottle).toHaveBeenCalledTimes(1);
    });
    const args = (api.saveBottle as ReturnType<typeof vi.fn>).mock
      .calls[0]?.[0] as SaveBottleArgsWire;
    expect(args).toMatchObject({
      id: "ofis-b",
      name: "Офис Б",
      kind: "env",
      is_edit: false,
      protocol: "wireguard",
      config_path: "C:\\vpn\\wg-office-b.conf",
      forwards: ["10.20.30.15:3389"],
      save_credentials: false,
    });
    await until(() => {
      expect(host.close).toHaveBeenCalledTimes(1);
    });
  });

  it("дубль id — ошибка из БД рендерится в поле идентификатора", async () => {
    const { root, host } = await boot({ id: null, state: null }, {
      saveBottle: vi.fn(async () => {
        throw new Error("бутылка с id «ofis-b» уже существует — выберите другой id");
      }),
    });
    input(root, "#e-name", "Офис Б");
    input(root, "#e-config", "C:\\vpn\\wg.conf");
    submit(root);
    await until(() => {
      const error = root.querySelector<HTMLElement>('.field-error[data-for="e-id"]');
      expect(error?.hidden).toBe(false);
    });
    expect(
      root.querySelector<HTMLElement>('.field-error[data-for="e-id"]')?.textContent,
    ).toContain("уже существует");
    expect(host.close).not.toHaveBeenCalled();
  });

  it("RDP: логин и пароль сохраняются отдельно от VPN-кредов", async () => {
    const { root, api } = await boot({ id: null, state: null });
    input(root, "#e-name", "Офис Б");
    input(root, "#e-config", "C:\\vpn\\wg-office-b.conf");
    root.querySelector<HTMLInputElement>("#e-save-rdp-creds")?.click();
    submit(root);
    expect(root.querySelector<HTMLElement>('.field-error[data-for="e-rdp-username"]')?.hidden).toBe(false);
    expect(api.saveBottle).not.toHaveBeenCalled();

    input(root, "#e-rdp-username", "DOMAIN\\ivan.petrov");
    submit(root);
    expect(root.querySelector<HTMLElement>('.field-error[data-for="e-rdp-password"]')?.hidden).toBe(false);
    input(root, "#e-rdp-password", "rdp-test-password");
    submit(root);
    await until(() => expect(api.saveBottle).toHaveBeenCalledTimes(1));
    const args = (api.saveBottle as ReturnType<typeof vi.fn>).mock.calls[0]?.[0] as SaveBottleArgsWire;
    expect(args).toMatchObject({
      save_credentials: false,
      save_rdp_credentials: true,
      rdp_username: "DOMAIN\\ivan.petrov",
      rdp_password: "rdp-test-password",
    });
    expect(args.username).toBeUndefined();
    expect(args.password).toBeUndefined();
  });

  it("OpenVPN + чекбокс: второй шаг спрашивает логин/пароль", async () => {
    const { root, api, host } = await boot({ id: null, state: null });
    input(root, "#e-name", "Офис Б");
    const protocol = root.querySelector<HTMLSelectElement>("#e-protocol");
    if (protocol !== null) {
      protocol.value = "openvpn";
      protocol.dispatchEvent(new Event("change"));
    }
    input(root, "#e-config", "C:\\vpn\\office-b.ovpn");
    root.querySelector<HTMLInputElement>("#e-save-creds")?.click();
    submit(root);
    // Первый шаг ушёл, второй — на экране; сохранения ещё не было.
    expect(root.querySelector<HTMLElement>("#editor-form")?.hidden).toBe(true);
    expect(root.querySelector<HTMLElement>("#e-step-creds")?.hidden).toBe(false);
    expect(api.saveBottle).not.toHaveBeenCalled();

    // Пустой логин не принимается.
    root.querySelector<HTMLButtonElement>("#e-creds-save")?.click();
    expect(root.querySelector<HTMLElement>("#e-creds-error")?.textContent).toContain(
      "логин",
    );
    expect(api.saveBottle).not.toHaveBeenCalled();

    input(root, "#e-username", "ivan.petrov");
    input(root, "#e-password", "s3cret");
    root.querySelector<HTMLButtonElement>("#e-creds-save")?.click();
    await until(() => {
      expect(api.saveBottle).toHaveBeenCalledTimes(1);
    });
    const args = (api.saveBottle as ReturnType<typeof vi.fn>).mock
      .calls[0]?.[0] as SaveBottleArgsWire;
    expect(args).toMatchObject({
      id: "ofis-b",
      protocol: "openvpn",
      save_credentials: true,
      username: "ivan.petrov",
      password: "s3cret",
    });
    await until(() => {
      expect(host.close).toHaveBeenCalledTimes(1);
    });
  });
});

describe("форма редактирования", () => {
  it("поднятая бутылка: баннер, удаление запрещено, конфиг сохранён", async () => {
    const { root, api, host } = await boot(
      { id: "office-a", state: "up" },
      { getBottle: vi.fn(async () => EDITOR_DATA) },
    );
    expect(root.querySelector<HTMLElement>("#e-title")?.textContent).toBe(
      "Изменить «Офис А»",
    );
    expect(root.querySelector<HTMLInputElement>("#e-id")?.readOnly).toBe(true);
    expect(root.querySelector<HTMLDetailsElement>("#e-config-optional")?.open).toBe(false);
    expect(root.querySelector<HTMLElement>("#e-banner")?.hidden).toBe(false);
    const deleteBtn = root.querySelector<HTMLButtonElement>("#e-delete");
    expect(deleteBtn?.hidden).toBe(false);
    expect(deleteBtn?.disabled).toBe(true);
    expect(deleteBtn?.title).toBe("Сначала остановите бутылку");
    // Подсказка о сохранённом конфиге; поле файла пустое.
    expect(root.querySelector<HTMLElement>("#e-config-hint")?.hidden).toBe(false);
    expect(root.querySelector<HTMLInputElement>("#e-config")?.value).toBe("");
    expect(root.querySelector<HTMLElement>("#e-config-builder")?.hidden).toBe(false);
    expect(root.querySelector<HTMLInputElement>("#e-cfg-gateway")?.value).toBe("vpn.example.com");
    expect(root.querySelector<HTMLInputElement>("#e-cfg-wg-private-key")?.value).not.toBe("");

    // Сохранение без перевыбора файла: config_path не уходит.
    input(root, "#e-name", "Офис А (переименован)");
    submit(root);
    await until(() => {
      expect(api.saveBottle).toHaveBeenCalledTimes(1);
    });
    const args = (api.saveBottle as ReturnType<typeof vi.fn>).mock
      .calls[0]?.[0] as SaveBottleArgsWire;
    expect(args.is_edit).toBe(true);
    expect(args.config_path).toBeUndefined();
    expect(args.socks5).toBe(55123);
    await until(() => {
      expect(host.close).toHaveBeenCalledTimes(1);
    });
  });

  it("остановленная: удаление с подтверждением уходит в мост", async () => {
    const { editor, root, api, host } = await boot(
      { id: "office-a", state: "stopped" },
      { getBottle: vi.fn(async () => EDITOR_DATA) },
    );
    editor.setEditorConfirm(() => true);
    const deleteBtn = root.querySelector<HTMLButtonElement>("#e-delete");
    expect(deleteBtn?.disabled).toBe(false);
    expect(root.querySelector<HTMLElement>("#e-banner")?.hidden).toBe(true);
    deleteBtn?.click();
    await until(() => {
      expect(api.deleteBottle).toHaveBeenCalledWith("office-a");
    });
    await until(() => {
      expect(host.close).toHaveBeenCalledTimes(1);
    });
  });

  it("отмена подтверждения — удаления нет", async () => {
    const { editor, root, api, host } = await boot(
      { id: "office-a", state: "stopped" },
      { getBottle: vi.fn(async () => EDITOR_DATA) },
    );
    editor.setEditorConfirm(() => false);
    root.querySelector<HTMLButtonElement>("#e-delete")?.click();
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(api.deleteBottle).not.toHaveBeenCalled();
    expect(host.close).not.toHaveBeenCalled();
  });

  it("RDP: редактирование не возвращает пароль и пустое поле сохраняет прежний", async () => {
    const data: BottleEditorDataWire = {
      ...EDITOR_DATA,
      has_rdp_credentials: true,
      rdp_username: "DOMAIN\\ivan.petrov",
    };
    const { root, api } = await boot(
      { id: "office-a", state: "stopped" },
      { getBottle: vi.fn(async () => data) },
    );
    expect(root.querySelector<HTMLInputElement>("#e-save-rdp-creds")?.checked).toBe(true);
    expect(root.querySelector<HTMLInputElement>("#e-rdp-username")?.value).toBe("DOMAIN\\ivan.petrov");
    expect(root.querySelector<HTMLInputElement>("#e-rdp-password")?.value).toBe("");
    expect(root.querySelector<HTMLElement>("#e-rdp-password-hint")?.hidden).toBe(false);
    expect(JSON.stringify(data)).not.toContain("rdp_password");

    submit(root);
    await until(() => expect(api.saveBottle).toHaveBeenCalledTimes(1));
    const args = (api.saveBottle as ReturnType<typeof vi.fn>).mock.calls[0]?.[0] as SaveBottleArgsWire;
    expect(args.save_rdp_credentials).toBe(true);
    expect(args.rdp_password).toBe("");
  });

  it("RDP: снятый флажок запрашивает удаление сохранённых данных", async () => {
    const data: BottleEditorDataWire = {
      ...EDITOR_DATA,
      has_rdp_credentials: true,
      rdp_username: "DOMAIN\\ivan.petrov",
    };
    const { root, api } = await boot(
      { id: "office-a", state: "stopped" },
      { getBottle: vi.fn(async () => data) },
    );
    root.querySelector<HTMLInputElement>("#e-save-rdp-creds")?.click();
    submit(root);
    await until(() => expect(api.saveBottle).toHaveBeenCalledTimes(1));
    const args = (api.saveBottle as ReturnType<typeof vi.fn>).mock.calls[0]?.[0] as SaveBottleArgsWire;
    expect(args.save_rdp_credentials).toBe(false);
    expect(args.rdp_username).toBeUndefined();
    expect(args.rdp_password).toBeUndefined();
  });

  it("старый host-профиль открывается и сохраняется как host", async () => {
    const { root, api } = await boot(
      { id: "legacy-ac", state: "stopped" },
      { getBottle: vi.fn(async () => HOST_EDITOR_DATA) },
    );
    expect(root.querySelector<HTMLElement>("#e-section-host")?.hidden).toBe(false);
    expect(root.querySelector<HTMLElement>("#e-section-env")?.hidden).toBe(true);
    expect(root.querySelector<HTMLInputElement>("#e-client")?.value).toBe("C:\\vpn\\client.exe");

    input(root, "#e-client-args", "connect updated");
    input(root, "#e-endpoints", "vpn.example.com vpn2.example.com");
    submit(root);

    await until(() => expect(api.saveBottle).toHaveBeenCalledTimes(1));
    const args = (api.saveBottle as ReturnType<typeof vi.fn>).mock.calls[0]?.[0] as SaveBottleArgsWire;
    expect(args.kind).toBe("host");
    expect(args.client).toBe("C:\\vpn\\client.exe");
    expect(args.args).toBe("connect updated");
    expect(args.endpoints).toEqual(["vpn.example.com", "vpn2.example.com"]);
    expect(args.protocol).toBeUndefined();
    expect(args.config_text).toBeUndefined();
  });

  it("старый host-профиль можно удалить из редактора", async () => {
    const { editor, root, api, host } = await boot(
      { id: "legacy-ac", state: "stopped" },
      { getBottle: vi.fn(async () => HOST_EDITOR_DATA) },
    );
    editor.setEditorConfirm(() => true);
    const deleteButton = root.querySelector<HTMLButtonElement>("#e-delete")!;
    expect(deleteButton.hidden).toBe(false);

    deleteButton.click();

    await until(() => expect(api.deleteBottle).toHaveBeenCalledWith("legacy-ac"));
    expect(host.close).toHaveBeenCalled();
  });
});
