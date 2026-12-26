// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  PlayerChapterTimeline,
  PlayerIntroSkip,
  PlayerSkipCredits,
} from "../src/features/player/components/player-chapter-timeline";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("LuxPlayer chapter controls", () => {
  let container: HTMLDivElement | undefined;
  let root: Root | undefined;

  afterEach(() => {
    if (root) act(() => root?.unmount());
    container?.remove();
  });

  it("provides focusable titled segments that seek to the segment start", async () => {
    const onSeek = vi.fn();
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => root?.render(
      <PlayerChapterTimeline
        duration={100}
        segments={[{
          id: "chapter-1",
          start: 25,
          end: 75,
          title: "中段",
          markerType: "CHAPTER",
          chapterIndex: 0,
        }]}
        onSeek={onSeek}
      />,
    ));

    const segment = container.querySelector<HTMLButtonElement>("[aria-label='章节：中段']");
    expect(segment).not.toBeNull();
    expect(segment?.getAttribute("title")).toContain("00:25");
    expect(segment?.style.width).toBe("4px");
    await act(async () => segment?.click());
    expect(onSeek).toHaveBeenCalledWith(25);
  });

  it("formats chapter timestamps of one hour or longer as H:MM:SS", async () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => root?.render(
      <PlayerChapterTimeline
        duration={7_500}
        segments={[
          {
            id: "chapter-1",
            start: 3_900,
            end: 5_000,
            title: "终章",
            markerType: "CHAPTER",
            chapterIndex: 0,
          },
          {
            id: "chapter-2",
            start: 7_265,
            end: 7_500,
            title: "彩蛋",
            markerType: "CHAPTER",
            chapterIndex: 1,
          },
        ]}
        onSeek={() => undefined}
      />,
    ));

    const first = container.querySelector<HTMLButtonElement>("[aria-label='章节：终章']");
    const second = container.querySelector<HTMLButtonElement>("[aria-label='章节：彩蛋']");
    expect(first?.getAttribute("title")).toBe("终章 · 1:05:00");
    expect(second?.getAttribute("title")).toBe("彩蛋 · 2:01:05");
  });

  it("only shows skip intro while the current time is inside the explicit range", async () => {
    const onSkip = vi.fn();
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => root?.render(
      <PlayerIntroSkip currentTime={3} introSkip={{ start: 2, end: 6 }} onSkip={onSkip} />,
    ));
    const skip = container.querySelector<HTMLButtonElement>("[aria-label='跳过片头']");
    expect(skip).not.toBeNull();
    await act(async () => skip?.click());
    expect(onSkip).toHaveBeenCalledWith(6);

    await act(async () => root?.render(
      <PlayerIntroSkip currentTime={6} introSkip={{ start: 2, end: 6 }} onSkip={onSkip} />,
    ));
    expect(container.querySelector("[aria-label='跳过片头']")).toBeNull();
  });

  it("only offers skip credits once the credits chapter starts", async () => {
    const onSkip = vi.fn();
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => root?.render(
      <PlayerSkipCredits
        currentTime={89}
        duration={120}
        creditsStart={90}
        introRange={null}
        hasNextEpisode
        onSkip={onSkip}
      />,
    ));
    expect(container.querySelector("[aria-label='跳过片尾']")).toBeNull();

    await act(async () => root?.render(
      <PlayerSkipCredits
        currentTime={91}
        duration={120}
        creditsStart={90}
        introRange={null}
        hasNextEpisode
        onSkip={onSkip}
      />,
    ));
    const skip = container.querySelector<HTMLButtonElement>("[aria-label='跳过片尾']");
    expect(skip).not.toBeNull();
    expect(skip?.textContent).toBe("跳过片尾");
    await act(async () => skip?.click());
    expect(onSkip).toHaveBeenCalledTimes(1);
  });

  it("hides skip credits without a credits marker or after the media ended", async () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => root?.render(
      <PlayerSkipCredits
        currentTime={95}
        duration={120}
        creditsStart={null}
        introRange={null}
        hasNextEpisode={false}
        onSkip={() => undefined}
      />,
    ));
    expect(container.querySelector("[aria-label='跳过片尾']")).toBeNull();

    await act(async () => root?.render(
      <PlayerSkipCredits
        currentTime={120}
        duration={120}
        creditsStart={90}
        introRange={null}
        hasNextEpisode={false}
        onSkip={() => undefined}
      />,
    ));
    expect(container.querySelector("[aria-label='跳过片尾']")).toBeNull();
  });

  it("shows only the intro button when both skip actions apply", async () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => root?.render(
      <>
        <PlayerIntroSkip currentTime={4} introSkip={{ start: 2, end: 6 }} onSkip={() => undefined} />
        <PlayerSkipCredits
          currentTime={4}
          duration={120}
          creditsStart={2}
          introRange={{ start: 2, end: 6 }}
          hasNextEpisode
          onSkip={() => undefined}
        />
      </>,
    ));

    expect(container.querySelector("[aria-label='跳过片头']")).not.toBeNull();
    expect(container.querySelector("[aria-label='跳过片尾']")).toBeNull();
  });
});
