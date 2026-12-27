import { Check, ChevronDown, Copy, ExternalLink, Play } from "lucide-react";
import { createPortal } from "react-dom";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { api } from "../../lib/api/client";
import type { MediaSource } from "../../lib/api/types";
import { LuxButton } from "../../components/ui";
import { usePopoverPosition } from "../media/usePopoverPosition";
import { positionMediaActionMenu } from "../media/MediaActionMenu";
import {
  buildExternalPlayerTargets,
  requiresSignedExternalPlayUrl,
  resolveExternalStreamUrl,
  toAbsoluteExternalPlayUrl,
} from "./external-player";

type ExternalPlayerButtonProps = {
  itemId?: string;
  source?: Pick<MediaSource, "id" | "externalUrl">;
  label?: string;
  disabled?: boolean;
  onUnavailable?: () => void;
  onNotice?: (message: string) => void;
};

export function ExternalPlayerButton({
  itemId,
  source,
  label = "外部播放",
  disabled = false,
  onUnavailable,
  onNotice,
}: ExternalPlayerButtonProps) {
  const [open, setOpen] = useState(false);
  const [copied, setCopied] = useState(false);
  const [signedState, setSignedState] = useState<{
    key: string;
    url: string;
    expiresAt: number;
  } | null>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);

  const sourceKey = `${itemId ?? ""}:${source?.id ?? ""}:${source?.externalUrl ?? ""}`;
  const needsSignedUrl = useMemo(() => requiresSignedExternalPlayUrl(source), [source]);

  useEffect(() => {
    if (!open || !itemId || !needsSignedUrl) return;
    const nowSecs = Math.floor(Date.now() / 1000);
    if (signedState && signedState.key === sourceKey && signedState.expiresAt - nowSecs > 120) {
      return;
    }
    let cancelled = false;
    api
      .createExternalPlayUrl(itemId, source?.id)
      .then((res) => {
        if (cancelled) return;
        setSignedState({
          key: sourceKey,
          url: toAbsoluteExternalPlayUrl(res.url),
          expiresAt: res.expiresAt,
        });
      })
      .catch(() => {
        // Gracefully fall back to the default stream URL if signing is unavailable.
      });
    return () => {
      cancelled = true;
    };
  }, [open, itemId, needsSignedUrl, source?.id, sourceKey, signedState]);

  const fallbackStreamUrl = useMemo(
    () => (itemId ? resolveExternalStreamUrl(itemId, source) : undefined),
    [itemId, source],
  );
  const streamUrl =
    needsSignedUrl && signedState?.key === sourceKey
      ? signedState.url
      : fallbackStreamUrl;
  const targets = useMemo(
    () => (streamUrl ? buildExternalPlayerTargets(streamUrl) : []),
    [streamUrl],
  );

  const closeMenu = useCallback((restoreFocus = false) => {
    setOpen(false);
    if (restoreFocus && triggerRef.current?.isConnected) {
      triggerRef.current.focus();
    }
  }, []);

  const { menuRef, position } = usePopoverPosition({
    open: open && Boolean(streamUrl),
    repositionKey: streamUrl ?? "closed",
    onClose: (reason) => closeMenu(reason === "escape"),
    isInside: (target) => Boolean(triggerRef.current?.contains(target)),
    fallbackMenuSize: { width: 248, height: 320 },
    getPosition: (menu, viewport) => {
      const trigger = triggerRef.current?.getBoundingClientRect();
      return trigger
        ? positionMediaActionMenu(trigger, menu, viewport)
        : { left: 16, top: 16 };
    },
  });

  async function handleCopyUrl() {
    if (!streamUrl) return;
    try {
      if (navigator.clipboard?.writeText) {
        await navigator.clipboard.writeText(streamUrl);
      } else {
        throw new Error("clipboard unavailable");
      }
      setCopied(true);
      onNotice?.("已复制播放直链。");
      window.setTimeout(() => setCopied(false), 1800);
    } catch {
      onNotice?.(`直链地址：${streamUrl}`);
    }
    closeMenu(true);
  }

  return (
    <>
      <LuxButton
        ref={triggerRef}
        tone="primary"
        size="large"
        type="button"
        data-action="external-play"
        aria-haspopup={streamUrl ? "menu" : undefined}
        aria-expanded={streamUrl ? open : undefined}
        disabled={disabled}
        onClick={() => {
          if (!streamUrl) {
            onUnavailable?.();
            return;
          }
          setOpen((current) => !current);
        }}
      >
        <Play size={17} fill="currentColor" aria-hidden="true" />
        <span>{label}</span>
        {streamUrl ? <ChevronDown size={15} aria-hidden="true" /> : null}
      </LuxButton>
      {open && streamUrl ? createPortal(
        <div
          ref={menuRef}
          className="lux-media-action-menu lux-external-player-menu"
          role="menu"
          aria-label="选择外部播放器或复制直链"
          style={{ left: position.left, top: position.top, position: "fixed" }}
        >
          <div className="lux-media-action-menu-heading">
            <span aria-hidden="true"><ExternalLink size={16} /></span>
            <div>
              <strong>外部播放器</strong>
              <small>直连 / 302 播放</small>
            </div>
          </div>
          {targets.map((player) => (
            <a
              key={player.id}
              className="lux-media-action"
              data-external-player={player.id}
              role="menuitem"
              href={player.href}
              onClick={() => closeMenu(false)}
            >
              <ExternalLink size={16} aria-hidden="true" />
              <span>{player.label}</span>
            </a>
          ))}
          <button
            className="lux-media-action"
            data-action="copy-stream-url"
            type="button"
            role="menuitem"
            onClick={() => void handleCopyUrl()}
          >
            {copied ? <Check size={16} aria-hidden="true" /> : <Copy size={16} aria-hidden="true" />}
            <span>{copied ? "已复制直链" : "复制直链"}</span>
          </button>
        </div>,
        document.body,
      ) : null}
    </>
  );
}
