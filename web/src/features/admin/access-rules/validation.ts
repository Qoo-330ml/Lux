import { ApiError } from "../../../lib/api/client";
import type { AdminUserAccessBlacklistRuleType } from "../../../lib/api/types";

const CONTROL_CHARACTER_PATTERN = /[\u0000-\u001f\u007f-\u009f]/u;
const CANONICAL_DECIMAL_PATTERN = /^(?:0|[1-9]\d*)$/u;

export function isRetryableBlacklistMutationError(error: unknown): boolean {
  if (error instanceof ApiError) {
    return error.status === 408 || error.status === 429 || error.status >= 500;
  }
  return true;
}

export function accessBlacklistErrorMessage(
  error: unknown,
  fallback: string,
  options: { allowDuplicate?: boolean } = {},
): string {
  if (error instanceof ApiError && error.status === 409) {
    if (error.code === "VERSION_CONFLICT" || error.message.includes("阻断当前管理员")) {
      return "该规则会阻断当前管理员入口，或无法安全确认其影响，无法启用。";
    }
    if (options.allowDuplicate) {
      return "相同范围和匹配值的规则已存在，请检查列表。";
    }
  }
  if (error instanceof ApiError && error.status === 400) {
    const detail = error.message.trim();
    if (detail) return detail;
  }
  return fallback;
}

export function ruleTypeLabel(ruleType: AdminUserAccessBlacklistRuleType): string {
  switch (ruleType) {
    case "DEVICE":
      return "设备 ID";
    case "CLIENT":
      return "客户端名称";
    case "IP_CIDR":
      return "IP/CIDR";
  }
}

export function ruleEffectConfirmation(
  ruleType: AdminUserAccessBlacklistRuleType,
  scope: "user" | "global",
): string {
  const ipScope = ruleType === "IP_CIDR" ? "IP/CIDR 按连接 peer 或已配置的可信代理链匹配。" : "";
  if (scope === "user") {
    return `启用后，命中该规则会拒绝此账号登录、撤销或拒绝其已有会话，并阻止其播放授权。其他用户不受影响。${ipScope}确定继续吗？`;
  }
  return `启用后，命中该规则会阻止登录、撤销或拒绝已有会话，并阻止播放授权。${ipScope}确定继续吗？`;
}

export function validateRuleValue(
  ruleType: AdminUserAccessBlacklistRuleType,
  value: string,
  options: { emptyDeviceMessage?: string } = {},
): string | null {
  if (new TextEncoder().encode(value).byteLength > 256) return "匹配值不能超过 256 个 UTF-8 字节。";
  if (CONTROL_CHARACTER_PATTERN.test(value)) return "匹配值不能包含控制字符。";
  if (!value.trim()) {
    return ruleType === "DEVICE" && options.emptyDeviceMessage
      ? options.emptyDeviceMessage
      : "请输入匹配值。";
  }
  if (ruleType === "CLIENT" && new TextEncoder().encode(normalizeClientName(value)).byteLength > 256) {
    return "规范化后的客户端名称超过 256 个 UTF-8 字节。";
  }
  if (ruleType === "IP_CIDR" && !isValidIpCidr(value)) return "IP 地址或前缀长度无效。";
  return null;
}

export function normalizeClientName(value: string): string {
  return value.split(/\s+/u).filter(Boolean).join(" ").toLowerCase();
}

export function isValidIpCidr(value: string): boolean {
  const trimmed = value.trim();
  const parts = trimmed.split("/");
  if (parts.length > 2 || !parts[0]) return false;
  const address = parseIpAddress(parts[0]);
  if (!address) return false;
  if (parts.length === 1) return true;
  if (!CANONICAL_DECIMAL_PATTERN.test(parts[1])) return false;
  const prefix = Number(parts[1]);
  return Number.isSafeInteger(prefix) && prefix >= 0 && prefix <= address.bits;
}

function parseIpAddress(value: string): { bits: 32 | 128 } | null {
  if (value.includes(":")) return isValidIpv6(value) ? { bits: 128 } : null;
  const octets = value.split(".");
  if (octets.length !== 4 || octets.some((octet) => !CANONICAL_DECIMAL_PATTERN.test(octet))) return null;
  if (octets.some((octet) => Number(octet) > 255)) return null;
  return { bits: 32 };
}

function isValidIpv6(value: string): boolean {
  if (value.includes("%")) return false;
  let address = value;
  if (address.includes(".")) {
    const lastColon = address.lastIndexOf(":");
    if (lastColon < 0) return false;
    const octets = address.slice(lastColon + 1).split(".");
    if (octets.length !== 4 || octets.some((octet) => !CANONICAL_DECIMAL_PATTERN.test(octet) || Number(octet) > 255)) {
      return false;
    }
    const ipv4Value = octets.reduce((acc, octet) => (acc << 8n) | BigInt(Number(octet)), 0n);
    const high = Number((ipv4Value >> 16n) & 0xffffn).toString(16);
    const low = Number(ipv4Value & 0xffffn).toString(16);
    address = `${address.slice(0, lastColon)}:${high}:${low}`;
  }

  const compressedAt = address.indexOf("::");
  if (compressedAt !== address.lastIndexOf("::")) return false;
  const leftText = compressedAt < 0 ? address : address.slice(0, compressedAt);
  const rightText = compressedAt < 0 ? "" : address.slice(compressedAt + 2);
  const groups = [
    ...(leftText ? leftText.split(":") : []),
    ...(rightText ? rightText.split(":") : []),
  ];
  if (groups.some((group) => !/^[\da-f]{1,4}$/iu.test(group))) return false;
  return compressedAt < 0 ? groups.length === 8 : groups.length < 8;
}
