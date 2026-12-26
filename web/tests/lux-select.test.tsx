// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { LuxSelect } from "../src/components/ui";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("LuxSelect", () => {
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

  it("renders a styled listbox trigger instead of a native select", async () => {
    await act(async () => {
      root.render(
        <LuxSelect
          id="metadata-language"
          value="zh-CN"
          options={[{ value: "zh-CN", label: "简体中文" }, { value: "en-US", label: "English" }]}
          onChange={vi.fn()}
          aria-label="元数据语言"
        />,
      );
    });

    const trigger = container.querySelector<HTMLButtonElement>("[role='combobox']");
    expect(container.querySelector("select")).toBeNull();
    expect(trigger?.id).toBe("metadata-language");
    expect(trigger?.textContent).toContain("简体中文");
    expect(trigger?.getAttribute("aria-expanded")).toBe("false");
  });

  it("opens, selects an option, and closes when clicking outside", async () => {
    const onChange = vi.fn();

    await act(async () => {
      root.render(
        <LuxSelect
          value="zh-CN"
          options={[{ value: "zh-CN", label: "简体中文" }, { value: "en-US", label: "English" }]}
          onChange={onChange}
          aria-label="元数据语言"
        />,
      );
    });

    const trigger = container.querySelector<HTMLButtonElement>("[role='combobox']");
    await act(async () => trigger?.click());

    expect(trigger?.getAttribute("aria-expanded")).toBe("true");
    expect(document.querySelector("[role='listbox']")).toBeTruthy();
    expect(document.querySelector("[role='option'][aria-selected='true']")?.textContent).toContain("简体中文");

    const english = [...document.querySelectorAll<HTMLElement>("[role='option']")].find((option) => option.textContent?.includes("English"));
    await act(async () => english?.click());
    expect(onChange).toHaveBeenCalledWith("en-US");

    await act(async () => document.dispatchEvent(new Event("pointerdown")));
    expect(trigger?.getAttribute("aria-expanded")).toBe("false");
    expect(document.querySelector("[role='listbox']")).toBeNull();
  });

  it("supports keyboard selection and skips disabled options", async () => {
    const onChange = vi.fn();

    await act(async () => {
      root.render(
        <LuxSelect
          value="first"
          options={[
            { value: "first", label: "第一项" },
            { value: "disabled", label: "不可用", disabled: true },
            { value: "last", label: "最后一项" },
          ]}
          onChange={onChange}
          aria-label="选项"
        />,
      );
    });

    const trigger = container.querySelector<HTMLButtonElement>("[role='combobox']");
    await act(async () => trigger?.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true })));
    await act(async () => trigger?.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true })));
    expect(document.querySelector("[role='option'][aria-disabled='true']")).toBeTruthy();
    await act(async () => trigger?.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })));

    expect(onChange).toHaveBeenCalledWith("last");
  });

  it("supports multiple selection without rendering a native select", async () => {
    const onChange = vi.fn();

    await act(async () => {
      root.render(
        <LuxSelect
          multiple
          value={["first"]}
          options={[{ value: "first", label: "第一项" }, { value: "second", label: "第二项" }]}
          onChange={onChange}
          aria-label="多选项"
        />,
      );
    });

    const trigger = container.querySelector<HTMLButtonElement>("[role='combobox']");
    expect(container.querySelector("select")).toBeNull();

    await act(async () => trigger?.click());

    const listbox = document.querySelector<HTMLElement>("[role='listbox']");
    expect(listbox?.getAttribute("aria-multiselectable")).toBe("true");

    const second = [...document.querySelectorAll<HTMLElement>("[role='option']")].find((option) => option.textContent?.includes("第二项"));
    await act(async () => second?.click());

    expect(onChange).toHaveBeenCalledWith(["first", "second"]);
    expect(trigger?.getAttribute("aria-expanded")).toBe("true");
  });

  it("stops Escape propagation, closes when disabled, and toggles cleanly from a wrapping label", async () => {
    const parentKeyDown = vi.fn();
    const renderSelect = (disabled = false) => root.render(
      <div onKeyDown={parentKeyDown}>
        <label>
          <span>语言</span>
          <LuxSelect
            disabled={disabled}
            value="zh-CN"
            options={[{ value: "zh-CN", label: "简体中文" }, { value: "en-US", label: "English" }]}
            onChange={vi.fn()}
            aria-label="语言"
          />
        </label>
      </div>,
    );

    await act(async () => renderSelect(false));
    const trigger = container.querySelector<HTMLButtonElement>("[role='combobox']")!;
    await act(async () => trigger.click());
    expect(trigger.getAttribute("aria-expanded")).toBe("true");

    await act(async () => trigger.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true })));
    expect(trigger.getAttribute("aria-expanded")).toBe("false");
    expect(parentKeyDown).not.toHaveBeenCalled();

    await act(async () => trigger.click());
    expect(trigger.getAttribute("aria-expanded")).toBe("true");
    await act(async () => renderSelect(true));
    expect(trigger.getAttribute("aria-expanded")).toBe("false");
  });

  it("clamps activeIndex when dynamic options shrink and scrolls active option into view", async () => {
    const onChange = vi.fn();
    const scrollIntoView = vi.fn();
    Object.defineProperty(HTMLElement.prototype, "scrollIntoView", {
      configurable: true,
      value: scrollIntoView,
    });

    const fullOptions = [
      { value: "a", label: "选项 A" },
      { value: "b", label: "选项 B" },
      { value: "c", label: "选项 C" },
      { value: "d", label: "选项 D" },
    ];
    const renderWith = (options: typeof fullOptions) => root.render(
      <LuxSelect
        id="dynamic-select"
        value="a"
        options={options}
        onChange={onChange}
        aria-label="动态选项"
      />,
    );

    await act(async () => renderWith(fullOptions));
    const trigger = container.querySelector<HTMLButtonElement>("[role='combobox']")!;
    expect(trigger.getAttribute("aria-controls")).toBeNull();
    expect(trigger.getAttribute("aria-activedescendant")).toBeNull();

    await act(async () => trigger.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true })));
    await act(async () => trigger.dispatchEvent(new KeyboardEvent("keydown", { key: "End", bubbles: true })));
    expect(trigger.getAttribute("aria-controls")).toBe("dynamic-select-listbox");
    expect(trigger.getAttribute("aria-activedescendant")).toBe("dynamic-select-listbox-option-3");
    expect(scrollIntoView).toHaveBeenCalledWith({ block: "nearest" });

    // Shrink options while open; active index must clamp inside bounds instead of staying at 3.
    await act(async () => renderWith(fullOptions.slice(0, 2)));
    expect(trigger.getAttribute("aria-activedescendant")).toBe("dynamic-select-listbox-option-1");
    await act(async () => trigger.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
    expect(onChange).toHaveBeenCalledWith("b");

    // Empty options must omit aria-activedescendant cleanly.
    await act(async () => renderWith([]));
    await act(async () => trigger.click());
    expect(trigger.getAttribute("aria-activedescendant")).toBeNull();
  });

  it("closes on Tab without preventing focus movement and aligns upward popovers using measured height", async () => {
    Object.defineProperty(window, "innerHeight", { configurable: true, value: 400 });
    Object.defineProperty(window, "innerWidth", { configurable: true, value: 800 });

    await act(async () => {
      root.render(
        <LuxSelect
          id="flip-select"
          value="one"
          options={[
            { value: "one", label: "第一项" },
            { value: "two", label: "第二项" },
            { value: "three", label: "第三项" },
          ]}
          onChange={vi.fn()}
          aria-label="上弹下拉"
        />,
      );
    });

    const trigger = container.querySelector<HTMLButtonElement>("[role='combobox']")!;
    vi.spyOn(trigger, "getBoundingClientRect").mockReturnValue({
      top: 340,
      bottom: 378,
      left: 100,
      right: 280,
      width: 180,
      height: 38,
      x: 100,
      y: 340,
      toJSON: () => ({}),
    } as DOMRect);

    // Mock actual rendered menu height of 120px so upward flip places bottom at 340 - 6 = 334 (top = 214).
    const origGetRect = HTMLElement.prototype.getBoundingClientRect;
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
      if (this.getAttribute("role") === "listbox") {
        return {
          top: 0, bottom: 120, left: 0, right: 180, width: 180, height: 120, x: 0, y: 0, toJSON: () => ({}),
        } as DOMRect;
      }
      return origGetRect.call(this);
    });

    await act(async () => trigger.click());
    const listbox = document.querySelector<HTMLElement>("[role='listbox']")!;
    expect(listbox.style.top).toBe("214px");

    // Pressing Tab closes the listbox without calling preventDefault().
    const tabEvent = new KeyboardEvent("keydown", { key: "Tab", bubbles: true, cancelable: true });
    await act(async () => { trigger.dispatchEvent(tabEvent); });
    expect(tabEvent.defaultPrevented).toBe(false);
    expect(trigger.getAttribute("aria-expanded")).toBe("false");
    expect(trigger.getAttribute("aria-controls")).toBeNull();
  });
});
