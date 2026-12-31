// @vitest-environment jsdom

import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import QRCode from "qrcode";
import QRCodeModal from "@/components/QRCodeModal";
import PluginAuthModal from "@/components/PluginAuthModal";
import { pickAuthQrRawValue, renderQrToDataUrl } from "@/lib/qrcodeImage";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

async function flushUi() {
  await act(async () => {
    await Promise.resolve();
    await new Promise(resolve => setTimeout(resolve, 20));
  });
}

describe("115 QR code local rendering", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(() => {
    act(() => {
      root.unmount();
    });
    container.remove();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("prefers raw QR content over external qrcodeapi.115.com image URLs", async () => {
    const toDataUrlSpy = vi.spyOn(QRCode, "toDataURL").mockResolvedValue("data:image/png;base64,MOCK_QR");

    const raw = pickAuthQrRawValue({
      session_id: "uid_123",
      qrcode_url: "https://qrcodeapi.115.com/api/1.0/mac/1.0/qrcode?uid=uid_123",
      qrcode_content: "https://115.com/scan/dg-uid_123",
      scan_url: "https://115.com/scan/dg-uid_123",
      result: { uid: "uid_123", qrcode: "https://115.com/scan/dg-uid_123" },
    });
    expect(raw).toBe("https://115.com/scan/dg-uid_123");

    const dataUrl = await renderQrToDataUrl(raw, 300);
    expect(dataUrl).toBe("data:image/png;base64,MOCK_QR");
    expect(toDataUrlSpy).toHaveBeenCalledWith("https://115.com/scan/dg-uid_123", {
      width: 300,
      margin: 2,
    });
  });

  it("converts legacy qrcodeapi.115.com image URLs to local data URLs instead of loading external images", async () => {
    const toDataUrlSpy = vi.spyOn(QRCode, "toDataURL").mockResolvedValue("data:image/png;base64,MOCK_LEGACY");

    const dataUrl = await renderQrToDataUrl(
      "https://qrcodeapi.115.com/api/1.0/mac/1.0/qrcode?uid=legacy_uid_99",
      280,
    );
    expect(dataUrl).toBe("data:image/png;base64,MOCK_LEGACY");
    expect(toDataUrlSpy).toHaveBeenCalledWith("https://115.com/scan/dg-legacy_uid_99", {
      width: 280,
      margin: 2,
    });
  });

  it("does not fabricate a 115 scan URL for non-QR auth payloads with only session_id", () => {
    expect(pickAuthQrRawValue({ session_id: "oauth_sess_1" })).toBe("");
  });

  it("renders a data:image/png QR code in QRCodeModal without requesting qrcodeapi.115.com", async () => {
    const toDataUrlSpy = vi
      .spyOn(QRCode, "toDataURL")
      .mockResolvedValue("data:image/png;base64,LOCAL_115_QR");

    const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.includes("/plugins/115/auth/cookie_qrcode/start")) {
        return new Response(
          JSON.stringify({
            session_id: "uid_abc",
            status: "pending",
            qrcode_url: "https://qrcodeapi.115.com/api/1.0/mac/1.0/qrcode?uid=uid_abc",
            qrcode_content: "https://115.com/scan/dg-uid_abc",
            scan_url: "https://115.com/scan/dg-uid_abc",
            result: {
              uid: "uid_abc",
              time: 1700000000,
              sign: "sig",
              qrcode: "https://115.com/scan/dg-uid_abc",
            },
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }
      return new Response(JSON.stringify({ status: "pending" }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });
    vi.stubGlobal("fetch", fetchMock);

    await act(async () => {
      root.render(
        createElement(QRCodeModal, {
          open: true,
          title: "为管理员主账号新增终端 Cookie",
          onClose: () => {},
          onCookieReady: () => {},
        }),
      );
    });
    await flushUi();

    const img = document.body.querySelector('img[alt="QR Code"]') as HTMLImageElement | null;
    expect(img).not.toBeNull();
    expect(img?.getAttribute("src")).toBe("data:image/png;base64,LOCAL_115_QR");
    expect(img?.getAttribute("src")).not.toContain("qrcodeapi.115.com");
    expect(toDataUrlSpy).toHaveBeenCalledWith("https://115.com/scan/dg-uid_abc", {
      width: 300,
      margin: 2,
    });
  });

  it("renders a data:image/png QR code in PluginAuthModal for 115 cookie_qrcode flow", async () => {
    const toDataUrlSpy = vi
      .spyOn(QRCode, "toDataURL")
      .mockResolvedValue("data:image/png;base64,PLUGIN_AUTH_115_QR");

    const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.includes("/plugins/115/auth/cookie_qrcode/start")) {
        return new Response(
          JSON.stringify({
            session_id: "uid_xyz",
            status: "pending",
            qrcode_url: "https://qrcodeapi.115.com/api/1.0/mac/1.0/qrcode?uid=uid_xyz",
            qrcode_content: "https://115.com/scan/dg-uid_xyz",
            scan_url: "https://115.com/scan/dg-uid_xyz",
            result: {
              uid: "uid_xyz",
              qrcode: "https://115.com/scan/dg-uid_xyz",
            },
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }
      return new Response(JSON.stringify({ status: "pending" }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });
    vi.stubGlobal("fetch", fetchMock);

    await act(async () => {
      root.render(
        createElement(PluginAuthModal, {
          open: true,
          pluginId: "115",
          flow: { id: "cookie_qrcode", title: "115 App 扫码登录", kind: "qrcode" },
          onClose: () => {},
          onCompleted: () => {},
        }),
      );
    });
    await flushUi();

    const img = document.body.querySelector('img[alt="Auth QR"]') as HTMLImageElement | null;
    expect(img).not.toBeNull();
    expect(img?.getAttribute("src")).toBe("data:image/png;base64,PLUGIN_AUTH_115_QR");
    expect(img?.getAttribute("src")).not.toContain("qrcodeapi.115.com");
    expect(toDataUrlSpy).toHaveBeenCalledWith("https://115.com/scan/dg-uid_xyz", {
      width: 280,
      margin: 2,
    });
  });
});
