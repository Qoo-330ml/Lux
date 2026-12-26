import { describe, expect, it } from "vitest";
import { ApiError } from "../src/lib/api/client";
import {
  accessBlacklistErrorMessage,
  isRetryableBlacklistMutationError,
  isValidIpCidr,
  normalizeClientName,
  ruleEffectConfirmation,
  ruleTypeLabel,
  validateRuleValue,
} from "../src/features/admin/access-rules/validation";

describe("access-rules validation", () => {
  it("formats labels and scope-specific confirmations", () => {
    expect(ruleTypeLabel("DEVICE")).toBe("设备 ID");
    expect(ruleTypeLabel("CLIENT")).toBe("客户端名称");
    expect(ruleTypeLabel("IP_CIDR")).toBe("IP/CIDR");
    expect(ruleEffectConfirmation("DEVICE", "user")).toContain("其他用户不受影响。");
    expect(ruleEffectConfirmation("IP_CIDR", "global")).toContain("可信代理链匹配");
  });

  it("normalizes client names by collapsing whitespace and lowercasing", () => {
    expect(normalizeClientName("  Infuse   Pro\t8 ")).toBe("infuse pro 8");
  });

  it("validates IPv4, IPv6, IPv4-mapped IPv6, and CIDR ranges", () => {
    expect(isValidIpCidr("192.0.2.1")).toBe(true);
    expect(isValidIpCidr("192.0.2.0/24")).toBe(true);
    expect(isValidIpCidr("0.0.0.0/0")).toBe(true);
    expect(isValidIpCidr("2001:db8::/32")).toBe(true);
    expect(isValidIpCidr("2001:0db8::/32")).toBe(true);
    expect(isValidIpCidr("::/0")).toBe(true);
    expect(isValidIpCidr("::ffff:192.0.2.10/128")).toBe(true);
    expect(isValidIpCidr("192.0.2.1/33")).toBe(false);
    expect(isValidIpCidr("2001:db8::1/129")).toBe(false);
    expect(isValidIpCidr("fe80::1%eth0")).toBe(false);
    expect(isValidIpCidr("256.0.0.1")).toBe(false);
    expect(isValidIpCidr("01.2.3.4")).toBe(false);
    expect(isValidIpCidr("10.00.0.1")).toBe(false);
    expect(isValidIpCidr("10.0.0.1/08")).toBe(false);
    expect(isValidIpCidr("10.0.0.1/00")).toBe(false);
    expect(isValidIpCidr("::ffff:01.2.3.4/128")).toBe(false);
    expect(isValidIpCidr("2001:db8::/032")).toBe(false);
  });

  it("surfaces 400 validation details and marks client errors as non-retryable", () => {
    const badRequest = new ApiError("IP/CIDR 格式无效", { status: 400 });
    const conflict = new ApiError("duplicate", { status: 409 });
    const serverError = new ApiError("internal db failure", { status: 500 });

    expect(accessBlacklistErrorMessage(badRequest, "fallback")).toBe("IP/CIDR 格式无效");
    expect(accessBlacklistErrorMessage(serverError, "fallback")).toBe("fallback");
    expect(isRetryableBlacklistMutationError(badRequest)).toBe(false);
    expect(isRetryableBlacklistMutationError(conflict)).toBe(false);
    expect(isRetryableBlacklistMutationError(serverError)).toBe(true);
    expect(isRetryableBlacklistMutationError(new Error("network down"))).toBe(true);
  });

  it("enforces UTF-8 byte limits, control character ban, and custom empty device copy", () => {
    expect(validateRuleValue("DEVICE", "", { emptyDeviceMessage: "请选择设备" })).toBe("请选择设备");
    expect(validateRuleValue("DEVICE", "")).toBe("请输入匹配值。");
    expect(validateRuleValue("CLIENT", "bad\u0007client")).toBe("匹配值不能包含控制字符。");
    expect(validateRuleValue("CLIENT", "a".repeat(257))).toBe("匹配值不能超过 256 个 UTF-8 字节。");
    expect(validateRuleValue("IP_CIDR", "not-an-ip")).toBe("IP 地址或前缀长度无效。");
    expect(validateRuleValue("IP_CIDR", "10.0.0.0/8")).toBeNull();
  });
});
