import { describe, expect, it } from "vitest";
import { describeCronSchedule } from "../src/features/admin/plans/cron-schedule";

describe("describeCronSchedule hourly step semantics", () => {
  it("describes exact divisors of 24 hours as regular hourly intervals", () => {
    for (const step of [1, 2, 3, 4, 6, 8, 12]) {
      const desc = describeCronSchedule(`0 */${step} * * *`);
      expect(desc.valid).toBe(true);
      expect(desc.human).toBe(`每 ${step} 小时执行一次`);
      expect(desc.localShort).toBe(`每 ${step} 小时`);
    }
  });

  it("shows exact daily reset times instead of misleading uniform intervals when 24 % N !== 0", () => {
    const everyFive = describeCronSchedule("0 */5 * * *");
    expect(everyFive.valid).toBe(true);
    expect(everyFive.human).not.toContain("每 5 小时");
    expect(everyFive.human).toContain("UTC 00:00 重置");
    expect(everyFive.sub).toContain("UTC 00:00、05:00、10:00、15:00、20:00");
    expect(everyFive.localShort.split("、")).toHaveLength(5);

    const everyTen = describeCronSchedule("0 */10 * * *");
    expect(everyTen.valid).toBe(true);
    expect(everyTen.human).not.toContain("每 10 小时");
    expect(everyTen.sub).toContain("UTC 00:00、10:00、20:00");
    expect(everyTen.localShort.split("、")).toHaveLength(3);
  });

  it("explains that steps >= 24 only trigger once daily at UTC 00:00", () => {
    for (const step of [24, 36, 48]) {
      const desc = describeCronSchedule(`0 */${step} * * *`);
      expect(desc.valid).toBe(true);
      expect(desc.human).not.toContain(`每 ${step} 小时`);
      expect(desc.human).toContain("UTC 00:00 触发");
      expect(desc.sub).toContain(`UTC 00:00 · 0 */${step} * * *`);
    }
  });
});
