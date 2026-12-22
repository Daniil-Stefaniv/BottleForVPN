// Единые метаданные env-протоколов: проводное имя должно совпадать с
// serde TunnelProtocol в crates/core/src/profile.rs.

export const TUNNEL_PROTOCOLS = [
  "wireguard",
  "openvpn",
  "openconnect",
  "openfortivpn",
  "snx-rs",
  "ngate",
] as const;

export type TunnelProtocol = (typeof TUNNEL_PROTOCOLS)[number];

const LABELS: Record<TunnelProtocol, string> = {
  wireguard: "WireGuard",
  openvpn: "OpenVPN",
  openconnect: "OpenConnect (Cisco AnyConnect)",
  openfortivpn: "openfortivpn (Fortinet SSL)",
  "snx-rs": "snx-rs (Check Point)",
  ngate: "КриптоПро NGate",
};

export function isTunnelProtocol(value: string): value is TunnelProtocol {
  return (TUNNEL_PROTOCOLS as readonly string[]).includes(value);
}

export function protocolLabel(protocol: string | null): string {
  if (protocol === null) {
    return "WireGuard";
  }
  return isTunnelProtocol(protocol) ? LABELS[protocol] : protocol;
}

export function protocolSupportsCredentials(protocol: string | null): boolean {
  return protocol !== null && isTunnelProtocol(protocol) && protocol !== "wireguard";
}

export function protocolSupportsOtp(protocol: string | null): boolean {
  return protocol === "openvpn" || protocol === "openconnect";
}

export function protocolConfigHint(protocol: TunnelProtocol): string {
  switch (protocol) {
    case "wireguard":
      return "Заполните форму или выберите готовый .conf; файл имеет приоритет.";
    case "openvpn":
      return "Заполните форму или выберите .ovpn; внешние ключи из файла будут встроены в копию.";
    case "openconnect":
      return "Форма создаст конфиг Cisco/OpenConnect; логин/пароль можно сохранить отдельно.";
    case "openfortivpn":
      return "Форма создаст конфиг Forti/openfortivpn; готовый файл имеет приоритет.";
    case "snx-rs":
      return "Форма создаст конфиг Check Point/snx-rs; готовый файл имеет приоритет.";
    case "ngate":
      return "Форма создаст console_client.ini; требуется отдельный appliance КриптоПро.";
  }
}
