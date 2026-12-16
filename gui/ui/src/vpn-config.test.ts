import { describe, expect, it } from "vitest";
import {
  defaultVpnFormValues,
  generateVpnConfig,
  parseVpnConfig,
  VpnConfigError,
  type VpnFormValues,
} from "./vpn-config";
import type { TunnelProtocol } from "./protocols";

const PRIVATE_KEY = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
const PUBLIC_KEY = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=";

function values(protocol: TunnelProtocol): VpnFormValues {
  return {
    ...defaultVpnFormValues(protocol),
    gateway: "vpn.example.com",
    wgAddress: "10.20.30.2/32",
    wgPrivateKey: PRIVATE_KEY,
    wgPublicKey: PUBLIC_KEY,
  };
}

describe("генерация конфигов", () => {
  it("WireGuard: интерфейс, пир и дополнительные директивы", () => {
    const input = {
      ...values("wireguard"),
      wgPresharedKey: PUBLIC_KEY,
      wgAllowedIps: "10.20.30.0/24",
      wgKeepalive: "25",
      extra: "DNS = 10.20.30.1",
      wgPeerExtra: "Table = 42",
    };
    const text = generateVpnConfig("wireguard", input, false);
    expect(text).toContain("PrivateKey = " + PRIVATE_KEY);
    expect(text).toContain("Endpoint = vpn.example.com:51820");
    expect(text).toContain("DNS = 10.20.30.1");
    expect(text).toContain("Table = 42");
    expect(parseVpnConfig("wireguard", text)).toMatchObject(input);
  });

  it("OpenVPN: auth-user-pass и inline-блоки переживают редактирование", () => {
    const input = {
      ...values("openvpn"),
      openVpnProto: "tcp-client",
      extra: "<ca>\nTEST-CERTIFICATE\n</ca>\ncipher AES-256-GCM",
    };
    const text = generateVpnConfig("openvpn", input, true);
    expect(text).toContain("proto tcp-client");
    expect(text).toContain("remote vpn.example.com 1194");
    expect(text).toContain("auth-user-pass");
    expect(text).toContain("<ca>\nTEST-CERTIFICATE\n</ca>");
    const parsed = parseVpnConfig("openvpn", text);
    expect(parsed.openVpnAuth).toBe(true);
    expect(parsed.extra).toBe(input.extra);
    expect(generateVpnConfig("openvpn", parsed, false)).toContain("auth-user-pass");
  });

  it("OpenConnect: HTTPS, authgroup и servercert", () => {
    const text = generateVpnConfig("openconnect", {
      ...values("openconnect"),
      authGroup: "Employees",
      trustedCert: "sha256:test",
      extra: "no-dtls = true",
    }, false);
    expect(text).toBe("server = https://vpn.example.com\nauthgroup = Employees\nservercert = sha256:test\nno-dtls = true\n");
  });

  it("Forti: trusted-cert и произвольные директивы", () => {
    const sha256 = "a".repeat(64);
    const text = generateVpnConfig("openfortivpn", {
      ...values("openfortivpn"),
      trustedCert: sha256,
      extra: "set-routes = 0",
    }, false);
    expect(text).toContain("host = vpn.example.com\nport = 443");
    expect(text).toContain(`trusted-cert = ${sha256}`);
    expect(parseVpnConfig("openfortivpn", text).extra).toBe("set-routes = 0");
  });

  it("Check Point: server-name, login-type и tunnel-type", () => {
    const text = generateVpnConfig("snx-rs", {
      ...values("snx-rs"),
      port: "443",
      snxTunnel: "ssl",
      extra: "no-routing = true",
    }, false);
    expect(text).toContain("server-name = vpn.example.com:443");
    expect(text).toContain("login-type = vpn_Username_Password");
    expect(text).toContain("tunnel-type = ssl");
    expect(parseVpnConfig("snx-rs", text).extra).toBe("no-routing = true");
  });

  it("nGate: сертификат, PIN и keepSession", () => {
    const sha1 = "b".repeat(40);
    const text = generateVpnConfig("ngate", {
      ...values("ngate"),
      ngateCommonName: "Test User",
      ngateSha1: sha1,
      ngatePin: "123456",
    }, false);
    expect(text).toContain("url=https://vpn.example.com");
    expect(text).toContain('certificateCommonName="Test User"');
    expect(text).toContain(`certificateSha1="${sha1}"`);
    expect(text).toContain("certificateContainerPIN=123456");
    expect(text).toContain("keepSession=true");
  });
});

describe("валидация", () => {
  it.each(["0", "65536", "abc", ""])("отклоняет неверный порт %s", (port) => {
    expect(() => generateVpnConfig("openfortivpn", { ...values("openfortivpn"), port }, false))
      .toThrowError(expect.objectContaining({ field: "port" }));
  });

  it("отклоняет неверный ключ WireGuard", () => {
    expect(() => generateVpnConfig("wireguard", { ...values("wireguard"), wgPrivateKey: "short" }, false))
      .toThrowError(expect.objectContaining({ field: "wgPrivateKey" }));
  });

  it("отклоняет перевод строки в адресе", () => {
    expect(() => generateVpnConfig("openconnect", { ...values("openconnect"), gateway: "vpn.example.com\nserver = evil" }, false))
      .toThrowError(VpnConfigError);
  });

  it("проверяет SHA-256 Forti и SHA-1 nGate", () => {
    expect(() => generateVpnConfig("openfortivpn", { ...values("openfortivpn"), trustedCert: "bad" }, false))
      .toThrowError(expect.objectContaining({ field: "trustedCert" }));
    expect(() => generateVpnConfig("ngate", { ...values("ngate"), ngateSha1: "bad" }, false))
      .toThrowError(expect.objectContaining({ field: "ngateSha1" }));
  });
});
