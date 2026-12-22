import { describe, expect, it } from "vitest";
import {
  isTunnelProtocol,
  protocolConfigHint,
  protocolLabel,
  protocolSupportsCredentials,
  protocolSupportsOtp,
  TUNNEL_PROTOCOLS,
} from "./protocols";

describe("метаданные env-протоколов", () => {
  it("проводной список содержит все шесть реализаций", () => {
    expect(TUNNEL_PROTOCOLS).toEqual([
      "wireguard",
      "openvpn",
      "openconnect",
      "openfortivpn",
      "snx-rs",
      "ngate",
    ]);
    for (const protocol of TUNNEL_PROTOCOLS) {
      expect(isTunnelProtocol(protocol)).toBe(true);
      expect(protocolConfigHint(protocol).length).toBeGreaterThan(10);
    }
    expect(isTunnelProtocol("unknown-vpn")).toBe(false);
  });

  it("labels не сводят новые протоколы к OpenVPN или WireGuard", () => {
    expect(protocolLabel("wireguard")).toBe("WireGuard");
    expect(protocolLabel("openvpn")).toBe("OpenVPN");
    expect(protocolLabel("openconnect")).toContain("Cisco");
    expect(protocolLabel("openfortivpn")).toContain("Fortinet");
    expect(protocolLabel("snx-rs")).toContain("Check Point");
    expect(protocolLabel("ngate")).toContain("КриптоПро");
    expect(protocolLabel("custom")).toBe("custom");
  });

  it("креды разрешены всем протоколам с аутентификацией, кроме WireGuard", () => {
    for (const protocol of TUNNEL_PROTOCOLS) {
      expect(protocolSupportsCredentials(protocol)).toBe(protocol !== "wireguard");
    }
    expect(protocolSupportsCredentials(null)).toBe(false);
    expect(protocolSupportsCredentials("unknown-vpn")).toBe(false);
  });

  it("интерактивный OTP поддерживают OpenVPN и OpenConnect", () => {
    for (const protocol of TUNNEL_PROTOCOLS) {
      expect(protocolSupportsOtp(protocol)).toBe(protocol === "openvpn" || protocol === "openconnect");
    }
    expect(protocolSupportsOtp(null)).toBe(false);
  });
});
