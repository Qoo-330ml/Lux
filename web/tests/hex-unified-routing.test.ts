import { describe, expect, it } from "vitest";
import { apiUrl, appPath, hexRoute, isEmbeddedBase, isUnifiedLuxSpa } from "@/lib/utils";

describe("unified Lux × Hexgate SPA routing & API mapping", () => {
  it("detects unified Lux SPA mode and rewrites Hexgate API paths to /api/hex/*", () => {
    expect(isUnifiedLuxSpa()).toBe(true);
    expect(isEmbeddedBase()).toBe(true);
    expect(apiUrl("/api/session")).toBe("/api/hex/session");
    expect(apiUrl("/api/my/me")).toBe("/api/hex/my/me");
    expect(apiUrl("/api/hex/config")).toBe("/api/hex/config");
  });

  it("maps legacy Hexgate routes onto unified Lux routes while preserving query params", () => {
    expect(hexRoute("/")).toBe("/admin");
    expect(hexRoute("/my")).toBe("/portal");
    expect(hexRoute("/discover")).toBe("/admin/discover");
    expect(hexRoute("/storage?tab=files")).toBe("/admin/cloud?tab=files");
    expect(hexRoute("/pipeline?tab=organizer")).toBe("/admin/cloud?tab=organizer");
    expect(hexRoute("/downloaders")).toBe("/admin/cloud?tab=downloaders");
    expect(hexRoute("/downloaders?tab=config")).toBe("/admin/cloud?tab=downloaders&dlTab=config");
    expect(hexRoute("/downloaders/qb-1")).toBe("/admin/cloud/downloaders/qb-1");
    expect(hexRoute("/emby?tab=segments")).toBe("/admin/playback?tab=segments");
    expect(hexRoute("/payments")).toBe("/admin/payments");
    expect(hexRoute("/logs")).toBe("/admin/jobs?tab=hex-logs");
    expect(hexRoute("/settings/general")).toBe("/admin/settings?tab=cloud");
    expect(hexRoute("/settings/notify")).toBe("/admin/notifications?tab=cloud");
    expect(hexRoute("/settings/extensions")).toBe("/admin/discover?tab=sources");
    expect(hexRoute("/settings/extensions?tab=packages")).toBe("/admin/plugins?tab=hex");
    expect(hexRoute("/settings/hexpool")).toBe("/admin/discover?tab=hexpool");
    expect(hexRoute("/pay")).toBe("/pay");
    expect(hexRoute("/invite/abc123")).toBe("/invite/abc123");
    expect(appPath("/my")).toBe("/portal");
    expect(appPath("/pay/order/ord-1")).toBe("/pay/order/ord-1");
  });
});
