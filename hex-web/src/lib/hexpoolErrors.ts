const GATEWAY_STATUS_TEXT: Record<number, string> = {
  401: "HexPool 节点认证失败，请检查节点凭证（HTTP 401）",
  403: "无权访问 HexPool 网关，请检查节点审批状态（HTTP 403）",
  404: "HexPool 网关接口不存在，请检查网关地址配置（HTTP 404）",
  429: "HexPool 网关请求过于频繁，稍后会自动重试（HTTP 429）",
  500: "HexPool 网关服务内部异常，稍后会自动重试（HTTP 500）",
  502: "HexPool 网关上游无响应，请检查网关或反向代理（HTTP 502）",
  503: "HexPool 网关服务暂不可用，稍后会自动重试（HTTP 503）",
  504: "HexPool 网关响应超时，稍后会自动重试（HTTP 504）",
}

function formatGatewayStatus(status: number): string {
  return GATEWAY_STATUS_TEXT[status] || `HexPool 网关返回异常（HTTP ${status}）`
}

/**
 * 将 HexPool 历史或实时产生的底层英文报错 / HTML 错误页转换为简洁易懂的中文说明。
 */
export function formatFriendlyHexPoolReason(raw: string, direction: "receive" | "assist" = "receive"): string {
  const trimmed = (raw || "").trim()
  if (!trimmed) return ""

  // 解析形如 "hexpool receive failed (CODE): detail" 的历史拼接格式
  let code = ""
  let detail = trimmed
  const legacyMatch = trimmed.match(/^hexpool\s+receive\s+failed\s*\(([^)]*)\)\s*:\s*([\s\S]*)$/i)
  if (legacyMatch) {
    code = legacyMatch[1].trim().toUpperCase()
    detail = legacyMatch[2].trim()
  }

  const lower = detail.toLowerCase()
  const isAssist = direction === "assist"

  // 1. 限流与配额类
  if (code === "RATE_LIMITED" || lower.includes("hourly assist quota") || lower.includes("daily assist quota") || lower.includes("assist qps limit") || lower.includes("concurrency limit reached")) {
    if (lower.includes("hourly")) {
      return isAssist
        ? "本机本小时协助额度已用完"
        : "对方协助节点本小时分享额度已用完，稍后配额恢复会自动重试"
    }
    if (lower.includes("daily")) {
      return isAssist
        ? "本机今日协助额度已用完"
        : "对方协助节点今日分享额度已用完，需等待次日重置或其他节点补充"
    }
    if (lower.includes("qps")) {
      return isAssist
        ? "本机协助频率触发保护限流"
        : "对方协助节点请求较频繁，稍后会自动重试"
    }
    if (lower.includes("concurrency")) {
      return isAssist
        ? "本机协助并发数已达上限"
        : "对方协助节点当前并发已满，稍后会自动重试"
    }
    return isAssist
      ? "本机协助触发限流保护"
      : "对方协助节点暂时限流，稍后会自动重试"
  }

  // 2. 其它协议错误码
  switch (code) {
    case "NO_ONLINE_HOLDER":
      return "当前没有在线的共享节点持有该文件，稍后会自动重试"
    case "CHALLENGE_TIMEOUT":
      return "对方协助节点响应超时，未能完成秒传校验"
    case "DEADLINE_EXCEEDED":
      return "秒传校验请求超时，稍后会自动重试"
    case "ASSIST_DISABLED":
      return isAssist ? "本机未开启协助秒传功能" : "对方节点未开启协助秒传功能"
    case "NOT_SHARED":
      return isAssist ? "该文件不在本机共享白名单中" : "对方节点已取消共享该文件"
    case "HOLDER_FILE_MISSING":
      return isAssist ? "本机网盘中该源文件已不存在，已自动下架" : "对方节点网盘中该文件已被删除或失效"
    case "INVALID_RANGE":
      return "文件校验范围异常，无法完成秒传"
    case "DUPLICATE_REQUEST":
      return "重复的秒传校验请求，已自动忽略"
  }

  // 3. 网关 HTTP 错误与反向代理 HTML 页（如 Lucky / Nginx 502/504）
  const statusMatch = detail.match(/returned\s+(\d{3})\b/i)
  if (statusMatch) {
    return formatGatewayStatus(Number(statusMatch[1]))
  }
  if (lower.includes("<!doctype html") || lower.includes("<html") || lower.includes("<body")) {
    for (const st of [504, 502, 503, 500, 429, 403, 401, 404]) {
      if (lower.includes(String(st))) {
        return formatGatewayStatus(st)
      }
    }
    return "HexPool 网关返回异常页面，请检查网关或反向代理状态"
  }

  // 4. 常见英文原因文本（无错误码前缀的历史记录）
  if (lower.includes("node assist is disabled")) {
    return isAssist ? "本机未开启协助秒传功能" : "对方节点未开启协助秒传功能"
  }
  if (lower.includes("file is not in local shared allowlist")) {
    return isAssist ? "该文件不在本机共享白名单中" : "对方节点已取消共享该文件"
  }
  if (lower.includes("source file no longer exists")) {
    return isAssist ? "本机网盘中该源文件已不存在，已自动下架" : "对方节点网盘中该文件已被删除或失效"
  }
  if (lower.includes("driver provider unavailable")) {
    return isAssist ? "本机网盘驱动暂不可用" : "接收网盘驱动暂不可用"
  }
  if (lower.includes("file_name and file_size are required")) {
    return "文件信息不完整，无法发起秒传"
  }
  if (lower.includes("connection refused") || lower.includes("no such host")) {
    return "无法连接到 HexPool 网关，请检查网络或网关服务状态"
  }
  if (lower.includes("context deadline exceeded") || lower.includes("i/o timeout") || lower.includes("client.timeout")) {
    return "连接 HexPool 网关超时，稍后会自动重试"
  }
  if (lower.includes("invalid encrypted response")) {
    return "115 网盘秒传接口响应异常，稍后会自动重试"
  }
  if (lower.startsWith("rapid upload sha1:")) {
    const rest = detail.slice("rapid upload sha1:".length).trim()
    return rest ? `网盘秒传失败：${rest}` : "网盘秒传失败，稍后会自动重试"
  }

  return detail
}

/**
 * 美化订阅活动摘要中的历史 HexPool 失败记录，去掉英文错误码与 HTML 源码噪音。
 */
export function formatFriendlyActivitySummary(summary: string, eventType?: string): string {
  const trimmed = (summary || "").trim()
  if (!trimmed) return ""

  // 匹配历史格式: "HexPool 协作秒传失败（<文件名>），将自动回落后续通道: <原始错误>"
  const legacyActivity = trimmed.match(/^HexPool\s*协作秒传失败[（(]([^）)]+)[）)]，将自动回落后续通道[:：]\s*([\s\S]+)$/)
  if (legacyActivity) {
    const fileName = legacyActivity[1].trim()
    const friendly = formatFriendlyHexPoolReason(legacyActivity[2].trim(), "receive")
    return `《${fileName}》秒传未成功：${friendly}，将自动尝试后续通道`
  }

  if (eventType === "hexpool_rapid_failed") {
    // 若摘要内仍残留原始 hexpool receive failed 或 HTML，做一次兜底替换
    const idx = trimmed.search(/hexpool\s+receive\s+failed\s*\(/i)
    if (idx >= 0) {
      const prefix = trimmed.slice(0, idx).replace(/[:：\s]+$/, "")
      const friendly = formatFriendlyHexPoolReason(trimmed.slice(idx), "receive")
      return prefix ? `${prefix}：${friendly}` : friendly
    }
  }

  return trimmed
}
