// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ScheduleDaySection } from "@/pages/subscriptions/ScheduleShowCard";
import { ScheduleWeekView } from "@/pages/subscriptions/ScheduleWeekView";
import { buildWeekDates } from "@/pages/subscriptions/scheduleUtils";
import type { ScheduleEntry } from "@/pages/subscriptions/types";

globalThis.IS_REACT_ACT_ENVIRONMENT = true;

function makeEntry(overrides: Partial<ScheduleEntry>): ScheduleEntry {
  return {
    wanted_id: 1,
    subscription_id: 101,
    title: "凡人修仙传",
    kind: "tv",
    subscription_status: "active",
    season_number: 1,
    episode_number: 207,
    episode_name: "慕兰之战31",
    air_date: "2027-01-02",
    status: "missing",
    in_scope: true,
    ...overrides,
  };
}

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
});

describe("ScheduleWeekView & ScheduleDaySection Scheme A interactions", () => {
  it("supports 7-day strip selection and full-week expansion in ScheduleWeekView", () => {
    const today = "2027-01-02";
    const weekDates = buildWeekDates(today, 0);
    const onOpen = vi.fn();
    const itemsByDate = new Map<string, ScheduleEntry[]>([
      [
        "2026-12-28",
        [makeEntry({ wanted_id: 11, subscription_id: 201, title: "信号", season_number: 2, episode_number: 8, air_date: "2026-12-28", status: "fulfilled" })],
      ],
      [
        "2027-01-02",
        [
          makeEntry({ wanted_id: 12, subscription_id: 202, title: "凡人修仙传", air_date: "2027-01-02" }),
          makeEntry({ wanted_id: 13, subscription_id: 203, title: "天赋", episode_number: 9, episode_name: "", air_date: "2027-01-02" }),
        ],
      ],
    ]);

    act(() => {
      root.render(
        <ScheduleWeekView
          weekDates={weekDates}
          weekOffset={0}
          todayStr={today}
          itemsByDate={itemsByDate}
          onShiftWeek={() => undefined}
          onResetWeek={() => undefined}
          onOpenSubscription={onOpen}
        />,
      );
    });

    const tabs = [...container.querySelectorAll<HTMLButtonElement>('[role="tablist"][aria-label="选择本周日期"] [role="tab"]')];
    expect(tabs).toHaveLength(7);
    // Saturday (2027-01-02) is index 5 and selected by default
    expect(tabs[5].getAttribute("aria-selected")).toBe("true");

    // Click Monday (index 0) -> focuses 2026-12-28
    act(() => {
      tabs[0].click();
    });
    expect(tabs[0].getAttribute("aria-selected")).toBe("true");
    expect(container.textContent).toContain("信号");

    // Toggle full week expansion
    const expandBtn = [...container.querySelectorAll<HTMLButtonElement>("button")].find((b) =>
      b.textContent?.includes("展开全周"),
    );
    expect(expandBtn).toBeDefined();
    act(() => {
      expandBtn!.click();
    });
    expect(expandBtn!.getAttribute("aria-pressed")).toBe("true");
    expect(expandBtn!.textContent).toContain("按日聚焦");
  });

  it("renders grouped ScheduleDaySection rows without card borders and opens subscription on click", () => {
    const onOpen = vi.fn();
    const entries = [
      makeEntry({ wanted_id: 1, subscription_id: 301, title: "凡人修仙传", episode_number: 207 }),
      makeEntry({ wanted_id: 2, subscription_id: 302, title: "美顺与长生", episode_number: 13 }),
      makeEntry({ wanted_id: 3, subscription_id: 302, title: "美顺与长生", episode_number: 14 }),
    ];

    act(() => {
      root.render(
        <ScheduleDaySection
          dateStr="2027-01-02"
          dayItems={entries}
          todayStr="2027-01-02"
          isToday
          onOpenSubscription={onOpen}
        />,
      );
    });

    const buttons = [...container.querySelectorAll<HTMLButtonElement>("button")];
    expect(buttons).toHaveLength(2);
    expect(container.textContent).toContain("今天");
    expect(container.textContent).toContain("S01E13–14");
    expect(container.textContent).toContain("E13");
    expect(container.textContent).toContain("E14");

    act(() => {
      buttons[1].click();
    });
    expect(onOpen).toHaveBeenCalledWith(302);
  });
});
