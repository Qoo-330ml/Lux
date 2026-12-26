// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  LuxButton,
  LuxCheckbox,
  LuxConfirmProvider,
  LuxDialog,
  LuxDisclosure,
  LuxIconButton,
  LuxProgress,
  LuxRadio,
  LuxSwitch,
  LuxSelectField,
  LuxTextarea,
  LuxTextField,
  useLuxConfirm,
} from "../src/components/ui";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("Lux UI controls", () => {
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
    document.body.innerHTML = "";
    vi.restoreAllMocks();
  });

  it("renders Lux actions with tone and size modifiers instead of ad-hoc class strings", () => {
    act(() => {
      root.render(
        <div>
          <LuxButton tone="primary" size="large">保存</LuxButton>
          <LuxButton tone="secondary" size="compact">取消</LuxButton>
          <LuxIconButton size="small" danger aria-label="删除" />
        </div>,
      );
    });

    const buttons = [...container.querySelectorAll("button")];
    expect(buttons[0]?.className).toContain("lux-button");
    expect(buttons[0]?.className).toContain("lux-button-primary");
    expect(buttons[0]?.className).toContain("lux-button-large");
    expect(buttons[1]?.className).toContain("lux-button-compact");
    expect(buttons[1]?.className).toContain("lux-button-secondary");
    expect(buttons[2]?.className).toContain("lux-icon-button");
    expect(buttons[2]?.className).toContain("lux-icon-button-small");
    expect(buttons[2]?.className).toContain("lux-danger-icon");
  });

  it("keeps native button semantics for disabled state and clicks", () => {
    const onClick = vi.fn();
    act(() => {
      root.render(
        <div>
          <LuxButton onClick={onClick}>执行</LuxButton>
          <LuxButton disabled>禁用</LuxButton>
        </div>,
      );
    });

    const [enabled, disabled] = [...container.querySelectorAll<HTMLButtonElement>("button")];
    expect(disabled?.disabled).toBe(true);
    act(() => enabled?.click());
    expect(onClick).toHaveBeenCalledTimes(1);
  });

  it("renders text controls with the Lux field skin", () => {
    act(() => {
      root.render(
        <div>
          <LuxTextField aria-label="用户名" defaultValue="lux" />
          <LuxTextField aria-label="错误字段" invalid defaultValue="bad" />
          <LuxTextarea aria-label="备注" rows={3} />
        </div>,
      );
    });

    const [input, invalid, textarea] = [...container.querySelectorAll<HTMLInputElement | HTMLTextAreaElement>("input, textarea")];
    expect(input?.className).toContain("lux-input");
    expect(invalid?.className).toContain("is-invalid");
    expect(textarea?.className).toContain("lux-input");
    expect(textarea?.tagName).toBe("TEXTAREA");
  });

  it("renders choices as native inputs wrapped by Lux visuals", () => {
    act(() => {
      root.render(
        <div>
          <LuxCheckbox defaultChecked label="启用通知" />
          <LuxRadio name="mode" value="a" defaultChecked label="模式 A" />
          <LuxSwitch label="自动续播" />
        </div>,
      );
    });

    const checkbox = container.querySelector<HTMLInputElement>("input[type='checkbox']");
    expect(checkbox?.className).toContain("lux-check-input");
    expect(checkbox?.checked).toBe(true);
    expect(container.querySelector("input[type='radio']")?.getAttribute("name")).toBe("mode");
    expect(container.querySelector("[role='switch']")).toBeTruthy();
    expect(container.textContent).toContain("启用通知");
  });

  it("renders progress with accessible values", () => {
    act(() => {
      root.render(<LuxProgress value={45} max={100} label="扫描进度" />);
    });

    const bar = container.querySelector("[role='progressbar']");
    expect(bar?.getAttribute("aria-valuenow")).toBe("45");
    expect(bar?.getAttribute("aria-valuemax")).toBe("100");
    expect(bar?.getAttribute("aria-label")).toBe("扫描进度");
    expect(container.querySelector<HTMLElement>(".lux-progress-fill")?.style.width).toBe("45%");
  });

  it("clamps NaN, negative, and infinite values cleanly on LuxProgress", () => {
    act(() => {
      root.render(
        <div>
          <LuxProgress value={Number.NaN} max={100} label="nan" />
          <LuxProgress value={-25} max={100} label="neg" />
          <LuxProgress value={Number.POSITIVE_INFINITY} max={100} label="inf" />
          <LuxProgress value={Number.NEGATIVE_INFINITY} max={100} label="neg-inf" />
          <LuxProgress value={50} max={Number.POSITIVE_INFINITY} label="inf-max" />
          <LuxProgress value={50} max={Number.NaN} label="nan-max" />
          <LuxProgress value={50} max={-10} label="neg-max" />
        </div>,
      );
    });

    const bars = [...container.querySelectorAll<HTMLElement>("[role='progressbar']")];
    expect(bars.map((bar) => ({
      label: bar.getAttribute("aria-label"),
      now: bar.getAttribute("aria-valuenow"),
      max: bar.getAttribute("aria-valuemax"),
      text: bar.getAttribute("aria-valuetext"),
      width: bar.querySelector<HTMLElement>(".lux-progress-fill")?.style.width,
    }))).toEqual([
      { label: "nan", now: "0", max: "100", text: "0%", width: "0%" },
      { label: "neg", now: "0", max: "100", text: "0%", width: "0%" },
      { label: "inf", now: "0", max: "100", text: "0%", width: "0%" },
      { label: "neg-inf", now: "0", max: "100", text: "0%", width: "0%" },
      { label: "inf-max", now: "50", max: "100", text: "50%", width: "50%" },
      { label: "nan-max", now: "50", max: "100", text: "50%", width: "50%" },
      { label: "neg-max", now: "50", max: "100", text: "50%", width: "50%" },
    ]);
  });

  it("renders disclosure sections with Lux summary chrome", () => {
    act(() => {
      root.render(<LuxDisclosure summary="高级选项"><p>内容</p></LuxDisclosure>);
    });

    const details = container.querySelector("details");
    expect(details?.className).toContain("lux-disclosure");
    expect(details?.querySelector("summary")?.textContent).toContain("高级选项");
    expect(details?.textContent).toContain("内容");
  });

  it("lifts declared options into the Lux combobox", async () => {
    const onChange = vi.fn();
    act(() => {
      root.render(
        <LuxSelectField aria-label="编码器" value="auto" onChange={onChange}>
          <option value="auto">自动</option>
          <option value="nvenc">NVENC</option>
        </LuxSelectField>,
      );
    });

    expect(container.querySelector("select")).toBeNull();
    const trigger = container.querySelector<HTMLButtonElement>("[role='combobox']");
    expect(trigger?.textContent).toContain("自动");

    await act(async () => trigger?.click());
    const option = [...document.querySelectorAll<HTMLElement>("[role='option']")].find((item) => item.textContent?.includes("NVENC"));
    await act(async () => option?.click());
    expect(onChange.mock.calls[0]?.[1]).toBe("nvenc");
    expect((onChange.mock.calls[0]?.[0] as unknown as { target: { value: string } }).target.value).toBe("nvenc");
  });

  it("resolves confirm dialogs through Lux chrome", async () => {
    let accept: (() => Promise<boolean>) | undefined;
    act(() => {
      root.render(
        <LuxConfirmProvider>
          <ConfirmProbe onReady={(confirm) => { accept = () => confirm({ title: "删除账号", description: "无法恢复", confirmLabel: "删除", tone: "danger" }); }} />
        </LuxConfirmProvider>,
      );
    });

    let pending: Promise<boolean> | undefined;
    await act(async () => {
      pending = accept?.();
      await Promise.resolve();
    });

    const dialog = document.querySelector("[role='alertdialog']");
    expect(dialog).toBeTruthy();
    expect(dialog?.textContent).toContain("删除账号");
    expect(dialog?.textContent).toContain("无法恢复");

    await act(async () => {
      const button = [...(dialog?.querySelectorAll<HTMLButtonElement>("button") ?? [])].find((item) => item.textContent?.trim() === "删除");
      button?.click();
      await pending;
    });

    await expect(pending).resolves.toBe(true);
    expect(document.querySelector("[role='alertdialog']")).toBeNull();
  });

  it("resolves confirm dialogs as declined from the cancel action", async () => {
    let accept: (() => Promise<boolean>) | undefined;
    act(() => {
      root.render(
        <LuxConfirmProvider>
          <ConfirmProbe onReady={(confirm) => { accept = () => confirm("确定要禁用账户吗？"); }} />
        </LuxConfirmProvider>,
      );
    });

    let pending: Promise<boolean> | undefined;
    await act(async () => {
      pending = accept?.();
      await Promise.resolve();
    });

    const dialog = document.querySelector("[role='alertdialog']");
    expect(dialog?.textContent).toContain("确定要禁用账户吗？");

    await act(async () => {
      const button = [...(dialog?.querySelectorAll<HTMLButtonElement>("button") ?? [])].find((item) => item.textContent?.trim() === "取消");
      button?.click();
      await pending;
    });

    await expect(pending).resolves.toBe(false);
  });

  it("closes LuxDialog from the escape key", () => {
    const onClose = vi.fn();
    act(() => {
      root.render(<LuxDialog title="设置" onClose={onClose}><p>正文</p></LuxDialog>);
    });

    const dialog = document.querySelector("[role='dialog']");
    expect(dialog?.textContent).toContain("设置");
    act(() => {
      dialog?.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    expect(onClose).toHaveBeenCalled();
  });

  it("traps Tab and Escape at document level across lost focus, nested dialogs, and hidden controls", () => {
    const closeOuter = vi.fn();
    const closeInner = vi.fn();
    const renderDialogs = (showInner: boolean) => {
      act(() => {
        root.render(
          <>
            <LuxDialog
              title="外层弹窗"
              onClose={closeOuter}
              footer={
                <>
                  <button type="button" data-testid="first-visible">第一个</button>
                  <button type="button" hidden data-testid="hidden-attr">隐藏</button>
                  <button type="button" style={{ visibility: "hidden" }} data-testid="visibility-hidden">不可见</button>
                  <button type="button" style={{ display: "none" }} data-testid="display-none">不显示</button>
                  <div aria-hidden="true">
                    <button type="button" data-testid="aria-hidden-child">辅助隐藏</button>
                  </div>
                  <div inert>
                    <button type="button" data-testid="inert-child">惰性</button>
                  </div>
                  <button type="button" data-testid="last-visible">最后一个</button>
                </>
              }
            >
              <p>外层内容</p>
            </LuxDialog>
            {showInner ? (
              <LuxDialog title="内层弹窗" onClose={closeInner}>
                <button type="button" data-testid="inner-btn">内层按钮</button>
              </LuxDialog>
            ) : null}
          </>,
        );
      });
    };

    renderDialogs(true);
    // Focus escapes to document.body; Escape must close ONLY the topmost inner dialog.
    (document.activeElement as HTMLElement | null)?.blur?.();
    act(() => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    });
    expect(closeInner).toHaveBeenCalledTimes(1);
    expect(closeOuter).not.toHaveBeenCalled();

    renderDialogs(false);
    // Focus escapes to document.body while outer dialog is open; Tab pulls focus back to first focusable.
    (document.activeElement as HTMLElement | null)?.blur?.();
    const firstCloseBtn = document.body.querySelector<HTMLButtonElement>(".lux-dialog-close")!;
    const lastVisible = document.body.querySelector<HTMLButtonElement>('[data-testid="last-visible"]')!;

    act(() => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Tab", bubbles: true, cancelable: true }));
    });
    expect(document.activeElement).toBe(firstCloseBtn);

    // Shift+Tab from first visible wraps to last visible (skipping hidden/inert/aria-hidden/visibility:hidden).
    act(() => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Tab", shiftKey: true, bubbles: true, cancelable: true }));
    });
    expect(document.activeElement).toBe(lastVisible);

    // Tab from last visible wraps back to first visible.
    act(() => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Tab", bubbles: true, cancelable: true }));
    });
    expect(document.activeElement).toBe(firstCloseBtn);

    // Escape still closes outer dialog even when document.body has focus.
    firstCloseBtn.blur();
    act(() => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    });
    expect(closeOuter).toHaveBeenCalledTimes(1);
  });

  it("focuses Cancel by default for danger confirmations and resets focus on concurrent replacement", async () => {
    let triggerConfirm: ((options: { title: string; confirmLabel?: string; cancelLabel?: string; tone?: "primary" | "danger" }) => Promise<boolean>) | undefined;
    act(() => {
      root.render(
        <LuxConfirmProvider>
          <button type="button" data-testid="opener">打开确认</button>
          <ConfirmProbe onReady={(confirm) => { triggerConfirm = confirm; }} />
        </LuxConfirmProvider>,
      );
    });

    const opener = container.querySelector<HTMLButtonElement>('[data-testid="opener"]')!;
    opener.focus();

    let firstPending: Promise<boolean> | undefined;
    await act(async () => {
      firstPending = triggerConfirm?.({ title: "确认操作", confirmLabel: "继续", cancelLabel: "取消", tone: "primary" });
      await Promise.resolve();
    });
    expect(document.activeElement?.textContent?.trim()).toBe("继续");

    // Concurrently replace active primary confirmation with a danger confirmation.
    let secondPending: Promise<boolean> | undefined;
    await act(async () => {
      secondPending = triggerConfirm?.({ title: "删除媒体库", confirmLabel: "彻底删除", cancelLabel: "保留", tone: "danger" });
      await Promise.resolve();
    });

    await expect(firstPending).resolves.toBe(false);
    expect(document.activeElement?.textContent?.trim()).toBe("保留");

    await act(async () => {
      (document.activeElement as HTMLButtonElement)?.click();
      await secondPending;
    });
    await expect(secondPending).resolves.toBe(false);
    expect(document.activeElement).toBe(opener);
  });

  it("preserves caller aria-invalid on LuxTextField and unique dialog IDs plus autoFocus in LuxDialog", () => {
    act(() => {
      root.render(
        <div>
          <LuxTextField aria-label="受检字段" aria-invalid="true" />
          <LuxDialog title="弹窗一" description="说明一" closeOnBackdrop={false} footer={<LuxButton tone="primary" autoFocus>确认</LuxButton>} />
          <LuxDialog title="弹窗二" description="说明二" />
        </div>,
      );
    });

    const input = container.querySelector<HTMLInputElement>("input[aria-label='受检字段']");
    expect(input?.getAttribute("aria-invalid")).toBe("true");
    expect(input?.className).toContain("is-invalid");

    const titles = [...document.body.querySelectorAll(".lux-dialog-title")];
    expect(container.querySelector(".lux-dialog")).toBeNull();
    expect(titles).toHaveLength(2);
    expect(titles[0]?.id).toBeTruthy();
    expect(titles[0]?.id).not.toBe(titles[1]?.id);
  });

  it("portals LuxDialog to document.body and restores body scroll after out-of-order nested unmounts", () => {
    document.body.style.overflow = "auto";
    const renderDialogs = (showFirst: boolean, showSecond: boolean) => {
      act(() => {
        root.render(
          <div style={{ isolation: "isolate" }}>
            {showFirst ? <LuxDialog title="外层弹窗"><p>A</p></LuxDialog> : null}
            {showSecond ? <LuxDialog title="内层弹窗" role="alertdialog"><p>B</p></LuxDialog> : null}
          </div>,
        );
      });
    };

    renderDialogs(true, false);
    expect(container.querySelector(".lux-dialog")).toBeNull();
    expect(document.body.querySelectorAll(".lux-dialog")).toHaveLength(1);
    expect(document.body.style.overflow).toBe("hidden");

    renderDialogs(true, true);
    expect(document.body.querySelectorAll(".lux-dialog")).toHaveLength(2);
    expect(document.body.style.overflow).toBe("hidden");

    // Unmount the outer dialog first while the inner dialog remains mounted.
    renderDialogs(false, true);
    expect(document.body.querySelectorAll(".lux-dialog")).toHaveLength(1);
    expect(document.body.style.overflow).toBe("hidden");

    // Unmounting the remaining dialog must restore the original overflow value.
    renderDialogs(false, false);
    expect(document.body.querySelectorAll(".lux-dialog")).toHaveLength(0);
    expect(document.body.style.overflow).toBe("auto");
    document.body.style.overflow = "";
  });

  it("forwards required validation on LuxSelectField and falls back to option text when value is omitted", async () => {
    const onChange = vi.fn();
    const onSubmit = vi.fn((event: { preventDefault: () => void }) => event.preventDefault());
    const renderForm = (value: string) => {
      act(() => {
        root.render(
          <form onSubmit={onSubmit}>
            <LuxSelectField aria-label="角色预设" required value={value} onChange={onChange}>
              <option value="">请选择</option>
              <option>管理员</option>
              <option>成员</option>
            </LuxSelectField>
            <button type="submit">提交</button>
          </form>,
        );
      });
    };

    renderForm("");
    const trigger = container.querySelector<HTMLButtonElement>("[role='combobox']")!;
    expect(trigger.getAttribute("aria-required")).toBe("true");
    expect(trigger.getAttribute("aria-invalid")).toBeNull();

    const form = container.querySelector("form")!;
    act(() => {
      expect(form.checkValidity()).toBe(false);
    });
    expect(trigger.getAttribute("aria-invalid")).toBe("true");
    expect(trigger.className).toContain("is-invalid");

    await act(async () => trigger.click());
    const memberOption = [...document.querySelectorAll<HTMLElement>("[role='option']")].find((item) => item.textContent?.includes("成员"));
    expect(memberOption?.dataset.value).toBe("成员");
    await act(async () => memberOption?.click());
    expect(onChange.mock.calls[0]?.[1]).toBe("成员");

    renderForm("成员");
    expect(form.checkValidity()).toBe(true);
    expect(trigger.getAttribute("aria-invalid")).toBeNull();
  });
});

function ConfirmProbe({ onReady }: { onReady: (confirm: (options: { title: string; description?: string; confirmLabel?: string; tone?: "primary" | "danger" }) => Promise<boolean>) => void }) {
  const confirm = useLuxConfirm();
  onReady(confirm);
  return null;
}
