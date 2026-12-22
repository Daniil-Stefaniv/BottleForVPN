import type { TunnelProtocol } from "./protocols";

/** Поля универсального конструктора; секреты остаются только в форме и БД. */
export interface VpnFormValues {
  gateway: string;
  port: string;
  openVpnProto: string;
  snxTunnel: string;
  authGroup: string;
  openConnectTls: string;
  loginType: string;
  trustedCert: string;
  wgAddress: string;
  wgPrivateKey: string;
  wgPublicKey: string;
  wgPresharedKey: string;
  wgAllowedIps: string;
  wgKeepalive: string;
  ngateCommonName: string;
  ngateSha1: string;
  ngatePin: string;
  /** Публичный сертификат сервера NGate: DER/PEM-файл в base64. */
  ngateTrustedRoot: string;
  /** Дополнительные remote OpenVPN: форма редактирует первый, остальные сохраняет как есть. */
  openVpnExtraRemotes: string;
  extra: string;
  /** Неизвестные директивы [Peer] при редактировании WireGuard. */
  wgPeerExtra: string;
  /** Сохранить голую auth-user-pass при редактировании OpenVPN. */
  openVpnAuth: boolean;
}

export class VpnConfigError extends Error {
  constructor(
    public readonly field: string,
    message: string,
  ) {
    super(message);
    this.name = "VpnConfigError";
  }
}

export function defaultVpnFormValues(protocol: TunnelProtocol): VpnFormValues {
  return {
    gateway: "",
    port:
      protocol === "openvpn"
        ? "1194"
        : protocol === "openfortivpn"
          ? "443"
          : protocol === "wireguard"
            ? "51820"
            : "",
    openVpnProto: "udp",
    snxTunnel: "ipsec",
    authGroup: "",
    openConnectTls: "auto",
    loginType: "vpn_Username_Password",
    trustedCert: "",
    wgAddress: "",
    wgPrivateKey: "",
    wgPublicKey: "",
    wgPresharedKey: "",
    wgAllowedIps: "0.0.0.0/0",
    wgKeepalive: "",
    ngateCommonName: "",
    ngateSha1: "",
    ngatePin: "",
    ngateTrustedRoot: "",
    openVpnExtraRemotes: "",
    extra: "",
    wgPeerExtra: "",
    openVpnAuth: false,
  };
}

function singleLine(value: string, field: string, label: string): string {
  if (/\0|\r|\n/.test(value)) {
    throw new VpnConfigError(field, `${label}: значение должно быть в одну строку.`);
  }
  return value.trim();
}

function required(value: string, field: string, label: string): string {
  const result = singleLine(value, field, label);
  if (result === "") {
    throw new VpnConfigError(field, `${label}: обязательное поле.`);
  }
  return result;
}

function port(value: string, field = "port", optional = false): string {
  const text = singleLine(value, field, "Порт");
  if (optional && text === "") {
    return "";
  }
  const parsed = Number(text);
  if (!/^\d+$/.test(text) || !Number.isInteger(parsed) || parsed < 1 || parsed > 65535) {
    throw new VpnConfigError(field, "Порт: целое число от 1 до 65535.");
  }
  return text;
}

function gateway(values: VpnFormValues, protocol: TunnelProtocol): string {
  const host = required(values.gateway, "gateway", "Адрес VPN-шлюза");
  if (/\s/.test(host)) {
    throw new VpnConfigError("gateway", "Адрес VPN-шлюза не должен содержать пробелы.");
  }
  if (protocol === "openconnect" || protocol === "ngate") {
    const url = /^[a-z][a-z0-9+.-]*:\/\//i.test(host) ? host : `https://${host}`;
    if (!url.toLowerCase().startsWith("https://")) {
      throw new VpnConfigError("gateway", "Адрес шлюза должен использовать HTTPS.");
    }
    return url;
  }
  if (host.includes("://") || host.includes("/")) {
    throw new VpnConfigError(
      "gateway",
      "Укажите только имя или IP шлюза, без протокола и пути.",
    );
  }
  return host;
}

function endpointHost(host: string): string {
  return host.includes(":") && !host.startsWith("[") ? `[${host}]` : host;
}

function extraLines(extra: string): string[] {
  if (extra.includes("\0")) {
    throw new VpnConfigError("extra", "Дополнительные директивы не должны содержать NUL.");
  }
  const text = extra.replaceAll("\r\n", "\n").replaceAll("\r", "\n").trim();
  return text === "" ? [] : text.split("\n");
}

function wireGuardKey(value: string, field: string, label: string, optional = false): string {
  const key = singleLine(value, field, label);
  if (optional && key === "") {
    return "";
  }
  if (!/^[A-Za-z0-9+/]{43}=$/.test(key)) {
    throw new VpnConfigError(field, `${label}: ожидается ключ WireGuard в base64.`);
  }
  return key;
}

/** Формирует самодостаточный текст конфига из полей конструктора. */
export function generateVpnConfig(
  protocol: TunnelProtocol,
  values: VpnFormValues,
  withCredentials: boolean,
): string {
  const lines: string[] = [];
  const host = gateway(values, protocol);
  switch (protocol) {
    case "wireguard": {
      const address = required(values.wgAddress, "wgAddress", "Address интерфейса");
      const privateKey = wireGuardKey(values.wgPrivateKey, "wgPrivateKey", "PrivateKey");
      const publicKey = wireGuardKey(values.wgPublicKey, "wgPublicKey", "PublicKey пира");
      const presharedKey = wireGuardKey(
        values.wgPresharedKey,
        "wgPresharedKey",
        "PresharedKey",
        true,
      );
      const allowedIps = required(values.wgAllowedIps, "wgAllowedIps", "AllowedIPs");
      const keepalive = singleLine(values.wgKeepalive, "wgKeepalive", "PersistentKeepalive");
      if (keepalive !== "" && (!/^\d+$/.test(keepalive) || Number(keepalive) > 65535)) {
        throw new VpnConfigError(
          "wgKeepalive",
          "PersistentKeepalive: целое число от 0 до 65535.",
        );
      }
      lines.push(
        "[Interface]",
        `Address = ${address}`,
        `PrivateKey = ${privateKey}`,
        ...extraLines(values.extra),
        "",
        "[Peer]",
        `PublicKey = ${publicKey}`,
        `Endpoint = ${endpointHost(host)}:${port(values.port)}`,
        `AllowedIPs = ${allowedIps}`,
      );
      if (presharedKey !== "") {
        lines.push(`PresharedKey = ${presharedKey}`);
      }
      if (keepalive !== "") {
        lines.push(`PersistentKeepalive = ${keepalive}`);
      }
      lines.push(...extraLines(values.wgPeerExtra));
      break;
    }
    case "openvpn": {
      const proto = values.openVpnProto === "tcp-client" ? "tcp-client" : "udp";
      lines.push(
        "client",
        "dev tun",
        `proto ${proto}`,
        `remote ${host} ${port(values.port)}`,
        ...extraLines(values.openVpnExtraRemotes),
        "resolv-retry infinite",
        "nobind",
        "persist-key",
        "persist-tun",
        "remote-cert-tls server",
      );
      if (withCredentials || values.openVpnAuth) {
        lines.push("auth-user-pass");
      }
      lines.push(...extraLines(values.extra));
      break;
    }
    case "openconnect": {
      lines.push(`server = ${host}`);
      const authGroup = singleLine(values.authGroup, "authGroup", "Auth group");
      const serverCert = singleLine(values.trustedCert, "trustedCert", "servercert");
      if (authGroup !== "") {
        lines.push(`authgroup = ${authGroup}`);
      }
      if (serverCert !== "") {
        lines.push(`servercert = ${serverCert}`);
      }
      if (values.openConnectTls === "1.2") {
        lines.push("pogrebokTlsMax = TLSv1.2");
      }
      lines.push(...extraLines(values.extra));
      break;
    }
    case "openfortivpn": {
      lines.push(`host = ${host}`, `port = ${port(values.port)}`);
      const trustedCert = singleLine(values.trustedCert, "trustedCert", "trusted-cert");
      if (trustedCert !== "") {
        if (!/^[a-f\d]{64}$/i.test(trustedCert)) {
          throw new VpnConfigError(
            "trustedCert",
            "trusted-cert: ожидаются 64 шестнадцатеричных символа SHA-256.",
          );
        }
        lines.push(`trusted-cert = ${trustedCert}`);
      }
      lines.push(...extraLines(values.extra));
      break;
    }
    case "snx-rs": {
      const loginType = required(values.loginType, "loginType", "Login type");
      const serverPort = port(values.port, "port", true);
      lines.push(
        `server-name = ${serverPort === "" ? host : `${endpointHost(host)}:${serverPort}`}`,
        `login-type = ${loginType}`,
        `tunnel-type = ${values.snxTunnel === "ssl" ? "ssl" : "ipsec"}`,
        ...extraLines(values.extra),
      );
      break;
    }
    case "ngate": {
      lines.push(`url=${host}`);
      const commonName = singleLine(values.ngateCommonName, "ngateCommonName", "CN сертификата");
      const sha1 = singleLine(values.ngateSha1, "ngateSha1", "SHA1 сертификата");
      const pin = singleLine(values.ngatePin, "ngatePin", "PIN контейнера");
      const trustedRoot = singleLine(
        values.ngateTrustedRoot,
        "ngateTrustedRoot",
        "Сертификат сервера",
      );
      if (trustedRoot !== "" && !/^[A-Za-z0-9+/]+={0,2}$/.test(trustedRoot)) {
        throw new VpnConfigError(
          "ngateTrustedRoot",
          "Сертификат сервера: выберите файл DER или PEM ещё раз.",
        );
      }
      if (commonName.includes('"')) {
        throw new VpnConfigError("ngateCommonName", "CN сертификата не должен содержать кавычки.");
      }
      if (sha1 !== "" && !/^[a-f\d]{40}$/i.test(sha1)) {
        throw new VpnConfigError("ngateSha1", "SHA1: ожидаются 40 шестнадцатеричных символов.");
      }
      if (commonName !== "") {
        lines.push(`certificateCommonName="${commonName}"`);
      }
      if (sha1 !== "") {
        lines.push(`certificateSha1="${sha1}"`);
      }
      if (pin !== "") {
        lines.push(`certificateContainerPIN=${pin}`);
      }
      if (trustedRoot !== "") {
        lines.push(`pogrebokTrustedRootBase64=${trustedRoot}`);
      }
      lines.push("keepSession=true", ...extraLines(values.extra));
      break;
    }
  }
  return `${lines.join("\n").replaceAll("\n\n\n", "\n\n").trim()}\n`;
}

function assignment(line: string): { key: string; value: string } | null {
  const match = /^([^=\s]+)\s*=\s*(.*)$/.exec(line.trim());
  return match === null ? null : { key: match[1].toLowerCase(), value: match[2].trim() };
}

function splitEndpoint(endpoint: string): { host: string; port: string } {
  const index = endpoint.lastIndexOf(":");
  if (index < 1) {
    return { host: endpoint, port: "" };
  }
  let host = endpoint.slice(0, index);
  if (host.startsWith("[") && host.endsWith("]")) {
    host = host.slice(1, -1);
  }
  return { host, port: endpoint.slice(index + 1) };
}

function cleanExtra(lines: string[]): string {
  return lines.join("\n").replaceAll(/\n{3,}/g, "\n\n").trim();
}

function normalizedOpenVpnProto(value: string | undefined): string | null {
  const proto = value?.toLowerCase();
  if (proto === undefined) {
    return null;
  }
  if (["tcp", "tcp-client", "tcp4", "tcp4-client", "tcp6", "tcp6-client"].includes(proto)) {
    return "tcp-client";
  }
  if (["udp", "udp4", "udp6"].includes(proto)) {
    return "udp";
  }
  return null;
}

function unquote(value: string): string {
  return value.startsWith('"') && value.endsWith('"') ? value.slice(1, -1) : value;
}

/** Заполняет конструктор сохранённым конфигом, сохраняя прочие директивы. */
export function parseVpnConfig(
  protocol: TunnelProtocol,
  text: string,
): VpnFormValues {
  const values = defaultVpnFormValues(protocol);
  const extra: string[] = [];
  const peerExtra: string[] = [];
  const openVpnExtraRemotes: string[] = [];
  let openVpnRemoteSeen = false;
  let openVpnRemoteProto: string | null = null;
  let section = "";
  for (const original of text.replaceAll("\r\n", "\n").replaceAll("\r", "\n").split("\n")) {
    const line = original.trim();
    if (protocol === "wireguard") {
      if (/^\[.*\]$/.test(line)) {
        section = line.toLowerCase();
        continue;
      }
      const item = assignment(original);
      const target = section === "[peer]" ? peerExtra : extra;
      if (item === null) {
        target.push(original);
        continue;
      }
      const known =
        section === "[interface]"
          ? ["address", "privatekey"]
          : section === "[peer]"
            ? ["publickey", "presharedkey", "endpoint", "allowedips", "persistentkeepalive"]
            : [];
      if (!known.includes(item.key)) {
        target.push(original);
        continue;
      }
      switch (item.key) {
        case "address": values.wgAddress = item.value; break;
        case "privatekey": values.wgPrivateKey = item.value; break;
        case "publickey": values.wgPublicKey = item.value; break;
        case "presharedkey": values.wgPresharedKey = item.value; break;
        case "allowedips": values.wgAllowedIps = item.value; break;
        case "persistentkeepalive": values.wgKeepalive = item.value; break;
        case "endpoint": {
          const endpoint = splitEndpoint(item.value);
          values.gateway = endpoint.host;
          values.port = endpoint.port;
          break;
        }
      }
      continue;
    }
    if (protocol === "openvpn") {
      const tokens = line.split(/\s+/);
      switch (tokens[0]) {
        case "remote":
          if (openVpnRemoteSeen) {
            openVpnExtraRemotes.push(original);
            continue;
          }
          openVpnRemoteSeen = true;
          values.gateway = tokens[1] ?? "";
          values.port = tokens[2] ?? "1194";
          openVpnRemoteProto = normalizedOpenVpnProto(tokens[3]);
          if (openVpnRemoteProto !== null) {
            values.openVpnProto = openVpnRemoteProto;
          }
          continue;
        case "proto":
          if (openVpnRemoteProto === null) {
            values.openVpnProto = normalizedOpenVpnProto(tokens[1]) ?? "udp";
          }
          continue;
        case "auth-user-pass":
          values.openVpnAuth = true;
          continue;
        case "client":
        case "nobind":
        case "persist-key":
        case "persist-tun":
        case "remote-cert-tls":
          continue;
        case "dev":
          if (tokens[1] === "tun") {
            continue;
          }
          break;
        case "resolv-retry":
          if (tokens[1] === "infinite") {
            continue;
          }
          break;
      }
      extra.push(original);
      continue;
    }
    const item = assignment(original);
    if (item === null) {
      extra.push(original);
      continue;
    }
    let known = true;
    switch (item.key) {
      case "server": values.gateway = item.value; break;
      case "authgroup": values.authGroup = item.value; break;
      case "pogreboktlsmax":
        values.openConnectTls = /^(?:1\.2|tlsv1\.2)$/i.test(item.value) ? "1.2" : "auto";
        break;
      case "servercert":
      case "trusted-cert": values.trustedCert = item.value; break;
      case "host": values.gateway = item.value; break;
      case "port": values.port = item.value; break;
      case "server-name": {
        const endpoint = splitEndpoint(item.value);
        values.gateway = endpoint.host;
        values.port = endpoint.port;
        break;
      }
      case "login-type": values.loginType = item.value; break;
      case "tunnel-type": values.snxTunnel = item.value === "ssl" ? "ssl" : "ipsec"; break;
      case "url": values.gateway = item.value; break;
      case "certificatecommonname": values.ngateCommonName = unquote(item.value); break;
      case "certificatesha1": values.ngateSha1 = unquote(item.value); break;
      case "certificatecontainerpin": values.ngatePin = unquote(item.value); break;
      case "pogreboktrustedrootbase64": values.ngateTrustedRoot = item.value; break;
      case "keepsession": break;
      default:
        known = false;
    }
    if (!known) {
      extra.push(original);
    }
  }
  values.extra = cleanExtra(extra);
  values.wgPeerExtra = cleanExtra(peerExtra);
  values.openVpnExtraRemotes = cleanExtra(openVpnExtraRemotes);
  return values;
}
