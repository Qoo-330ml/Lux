export const SCHEDULE_TASK_TYPE_OPTIONS: Array<[string, string]> = [
  ["RECONCILIATION_SCAN", "全量校验媒体库"],
  ["METADATA_PARSE", "元数据刮削"],
  ["CHAPTER_DETECTION", "片头片尾检测"],
  ["AUTO_LIBRARY_COVER", "自动生成媒体库封面"],
];

const WEEKDAY_LABELS = ["周日", "周一", "周二", "周三", "周四", "周五", "周六", "周日"];

export type CronDescription = {
  human: string;
  sub: string;
  localShort: string;
  valid: boolean;
};

/** Converts a local HH:MM (and optional weekday 0-6) to a 5-field UTC Cron string. */
export function localTimeToUtcCron(localHour: number, localMinute: number, localDow?: number): string {
  const offsetMinutes = new Date().getTimezoneOffset(); // e.g., -480 for UTC+8
  const totalUtcMinutes = localHour * 60 + localMinute + offsetMinutes;
  const dayShift = Math.floor(totalUtcMinutes / 1440);
  const normalizedMinutes = ((totalUtcMinutes % 1440) + 1440) % 1440;
  const utcHour = Math.floor(normalizedMinutes / 60);
  const utcMinute = normalizedMinutes % 60;
  if (localDow === undefined) {
    return `${utcMinute} ${utcHour} * * *`;
  }
  const utcDow = (((localDow + dayShift) % 7) + 7) % 7;
  return `${utcMinute} ${utcHour} * * ${utcDow}`;
}

export function buildCronPresets(allowEmpty: boolean): Array<{ label: string; cron: string }> {
  const presets = [
    { label: "每天 02:00 (本地)", cron: localTimeToUtcCron(2, 0) },
    { label: "每天 03:00 (本地)", cron: localTimeToUtcCron(3, 0) },
    { label: "每天 04:00 (本地)", cron: localTimeToUtcCron(4, 0) },
    { label: "每周日 04:00 (本地)", cron: localTimeToUtcCron(4, 0, 0) },
    { label: "每 6 小时", cron: "0 */6 * * *" },
  ];
  if (allowEmpty) {
    presets.push({ label: "仅手动触发", cron: "" });
  }
  return presets;
}

function parseCronInteger(text: string, minimum: number, maximum: number): number | null {
  if (!/^\d+$/.test(text)) return null;
  const value = Number(text);
  if (!Number.isInteger(value) || value < minimum || value > maximum) return null;
  return value;
}

function isValidCronField(field: string, minimum: number, maximum: number): boolean {
  if (!field) return false;
  for (const item of field.split(",")) {
    if (!item) return false;
    const slashIndex = item.indexOf("/");
    let range = item;
    let hasStep = false;
    if (slashIndex !== -1) {
      if (item.indexOf("/", slashIndex + 1) !== -1) return false;
      range = item.slice(0, slashIndex);
      const stepText = item.slice(slashIndex + 1);
      const step = parseCronInteger(stepText, 1, 255);
      if (step === null) return false;
      hasStep = true;
    }
    if (range === "*") continue;
    const dashIndex = range.indexOf("-");
    if (dashIndex !== -1) {
      if (range.indexOf("-", dashIndex + 1) !== -1) return false;
      const start = parseCronInteger(range.slice(0, dashIndex), minimum, maximum);
      const end = parseCronInteger(range.slice(dashIndex + 1), minimum, maximum);
      if (start === null || end === null || start > end) return false;
      continue;
    }
    if (hasStep) {
      if (parseCronInteger(range, minimum, maximum) === null) return false;
      continue;
    }
    if (parseCronInteger(range, minimum, maximum) === null) return false;
  }
  return true;
}

/** Formats a 5-field UTC Cron expression into local-time readable copy and validates field ranges. */
export function describeCronSchedule(cron?: string | null): CronDescription {
  const trimmed = cron?.trim() ?? "";
  if (!trimmed) {
    return {
      human: "仅手动触发",
      sub: "尚未配置定时 Cron",
      localShort: "仅手动",
      valid: true,
    };
  }
  const parts = trimmed.split(/\s+/);
  if (parts.length !== 5) {
    return {
      human: "Cron 格式需为五段式（分 时 日 月 周）",
      sub: `当前输入：${trimmed}`,
      localShort: trimmed,
      valid: false,
    };
  }
  const [minute, hour, dayOfMonth, month, dayOfWeek] = parts;
  if (
    !isValidCronField(minute, 0, 59)
    || !isValidCronField(hour, 0, 23)
    || !isValidCronField(dayOfMonth, 1, 31)
    || !isValidCronField(month, 1, 12)
    || !isValidCronField(dayOfWeek, 0, 7)
  ) {
    return {
      human: "Cron 字段格式或数值超出范围（分 0-59、时 0-23、日 1-31、月 1-12、周 0-7）",
      sub: `当前输入：${trimmed}`,
      localShort: trimmed,
      valid: false,
    };
  }
  if (minute === "0" && /^\*\/([1-9]\d*)$/.test(hour) && dayOfMonth === "*" && month === "*" && dayOfWeek === "*") {
    const interval = Number(hour.match(/^\*\/(\d+)$/)?.[1] ?? "0");
    if (interval > 0 && interval < 24 && 24 % interval === 0) {
      return {
        human: `每 ${interval} 小时执行一次`,
        sub: `UTC Cron：${trimmed}`,
        localShort: `每 ${interval} 小时`,
        valid: true,
      };
    }
    const utcHours: number[] = [];
    for (let h = 0; h < 24; h += interval) {
      utcHours.push(h);
    }
    const offsetMinutes = new Date().getTimezoneOffset();
    const sameOffset = offsetMinutes === 0;
    const utcTimes = utcHours.map((h) => `${String(h).padStart(2, "0")}:00`);
    const localMinutesList = utcHours
      .map((h) => (((h * 60 - offsetMinutes) % 1440) + 1440) % 1440)
      .sort((a, b) => a - b);
    const localTimes = localMinutesList.map((total) => {
      const h = Math.floor(total / 60);
      const m = total % 60;
      return `${String(h).padStart(2, "0")}:${String(m).padStart(2, "0")}`;
    });
    if (interval >= 24) {
      const localTime = localTimes[0] ?? "00:00";
      return {
        human: sameOffset
          ? "每天 00:00 (UTC)（步长 ≥ 24 仅在 UTC 00:00 触发）"
          : `每天 ${localTime} (本地)（步长 ≥ 24 仅在 UTC 00:00 触发）`,
        sub: `UTC 00:00 · ${trimmed}`,
        localShort: `每天 ${localTime}`,
        valid: true,
      };
    }
    return {
      human: sameOffset
        ? `每天 ${utcTimes.join("、")} (UTC)（每天 UTC 00:00 重置）`
        : `每天 ${localTimes.join("、")} (本地)（每天 UTC 00:00 重置）`,
      sub: `UTC ${utcTimes.join("、")} · ${trimmed}`,
      localShort: `每天 ${localTimes.join("、")}`,
      valid: true,
    };
  }
  if (/^\d{1,2}$/.test(minute) && /^\d{1,2}$/.test(hour) && dayOfMonth === "*" && month === "*") {
    const utcMinute = Number(minute);
    const utcHour = Number(hour);
    const offsetMinutes = new Date().getTimezoneOffset(); // UTC - local in minutes
    const localTotal = utcHour * 60 + utcMinute - offsetMinutes;
    const dayShift = Math.floor(localTotal / 1440);
    const normalizedLocal = ((localTotal % 1440) + 1440) % 1440;
    const localHour = Math.floor(normalizedLocal / 60);
    const localMinute = normalizedLocal % 60;
    const localTime = `${String(localHour).padStart(2, "0")}:${String(localMinute).padStart(2, "0")}`;
    const utcTime = `${String(utcHour).padStart(2, "0")}:${String(utcMinute).padStart(2, "0")}`;
    const sameOffset = offsetMinutes === 0;
    if (dayOfWeek === "*") {
      return {
        human: sameOffset ? `每天 ${localTime} (UTC)` : `每天 ${localTime} (本地)`,
        sub: sameOffset ? trimmed : `UTC ${utcTime} · ${trimmed}`,
        localShort: `每天 ${localTime}`,
        valid: true,
      };
    }
    if (/^[0-7]$/.test(dayOfWeek)) {
      const utcDow = Number(dayOfWeek) === 7 ? 0 : Number(dayOfWeek);
      const localDow = (((utcDow + dayShift) % 7) + 7) % 7;
      return {
        human: sameOffset ? `每${WEEKDAY_LABELS[localDow]} ${localTime} (UTC)` : `每${WEEKDAY_LABELS[localDow]} ${localTime} (本地)`,
        sub: sameOffset ? trimmed : `UTC 每${WEEKDAY_LABELS[utcDow]} ${utcTime} · ${trimmed}`,
        localShort: `每${WEEKDAY_LABELS[localDow]} ${localTime}`,
        valid: true,
      };
    }
  }
  return {
    human: `自定义定时（${trimmed}）`,
    sub: "按 UTC 时区执行",
    localShort: trimmed,
    valid: true,
  };
}

export function taskGroupLabel(taskType: string, fallback: (taskType: string) => string) {
  return SCHEDULE_TASK_TYPE_OPTIONS.find(([value]) => value === taskType)?.[1] ?? fallback(taskType);
}
