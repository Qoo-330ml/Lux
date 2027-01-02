import { Check, ChevronDown, Copy, ExternalLink, Loader2, Play, RefreshCw } from "lucide-react";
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

type SignedExternalPlayState = {
  key: string;
  url: string;
  expiresAt: number;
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
  const [signedState, setSignedState] = useState<SignedExternalPlayState | null>(null);
  const [signing, setSigning] = useState(false);
  const [signError, setSignError] = useState<string | null>(null);
  const [signRetryTick, setSignRetryTick] = useState(0);
  const signedStateRef = useRef<SignedExternalPlayState | null>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);

  const sourceKey = `${itemId ?? ""}:${source?.id ?? ""}:${source?.externalUrl ?? ""}`;
  const needsSignedUrl = useMemo(() => requiresSignedExternalPlayUrl(source), [source]);

  useEffect(() => {
    if (!open || !itemId || !needsSignedUrl) {
      setSigning(false);
      setSignError(null);
      return;
    }
    const nowSecs = Math.floor(Date.now() / 1000);
    const cached = signedStateRef.current;
    if (cached && cached.key === sourceKey && cached.expiresAt - nowSecs > 120) {
      setSigning(false);
      setSignError(null);
      return;
    }
    let cancelled = false;
    setSigning(true);
    setSignError(null);
    api
      .createExternalPlayUrl(itemId, source?.id)
      .then((res) => {
        if (cancelled) return;
        const nextState: SignedExternalPlayState = {
          key: sourceKey,
          url: toAbsoluteExternalPlayUrl(res.url),
          expiresAt: res.expiresAt,
        };
        signedStateRef.current = nextState;
        setSignedState(nextState);
        setSigning(false);
      })
      .catch(() => {
        if (cancelled) return;
        setSignError("签名直链获取失败");
        setSigning(false);
      });
    return () => {
      cancelled = true;
    };
  }, [open, itemId, needsSignedUrl, source?.id, sourceKey, signRetryTick]);

  const fallbackStreamUrl = useMemo(
    () => (itemId ? resolveExternalStreamUrl(itemId, source) : undefined),
    [itemId, source],
  );
  const canOpenMenu = Boolean(fallbackStreamUrl);
  const hasSignedUrlForSource = Boolean(needsSignedUrl && signedState?.key === sourceKey);
  const isAwaitingSignature = needsSignedUrl && open && !hasSignedUrlForSource && !signError;
  const effectiveSigning = signing || isAwaitingSignature;
  const streamUrl = needsSignedUrl
    ? hasSignedUrlForSource
      ? signedState?.url
      : signError
        ? fallbackStreamUrl
        : undefined
    : fallbackStreamUrl;
  const readyToLaunch = !effectiveSigning && Boolean(streamUrl);
  const targets = useMemo(
    () => (streamUrl ? buildExternalPlayerTargets(streamUrl) : []),
    [streamUrl],
  );
  const placeholderTargets = useMemo(
    () => (fallbackStreamUrl ? buildExternalPlayerTargets(fallbackStreamUrl) : []),
    [fallbackStreamUrl],
  );

  const closeMenu = useCallback((restoreFocus = false) => {
    setOpen(false);
    if (restoreFocus && triggerRef.current?.isConnected) {
      triggerRef.current.focus();
    }
  }, []);

  const { menuRef, position } = usePopoverPosition({
    open: open && canOpenMenu,
    repositionKey: `${streamUrl ?? "pending"}:${effectiveSigning ? "signing" : "idle"}:${signError ?? ""}`,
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
    if (!readyToLaunch || !streamUrl) return;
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
        aria-haspopup={canOpenMenu ? "menu" : undefined}
        aria-expanded={canOpenMenu ? open : undefined}
        disabled={disabled}
        onClick={() => {
          if (!canOpenMenu) {
            onUnavailable?.();
            return;
          }
          setOpen((current) => !current);
        }}
      >
        <Play size={17} fill="currentColor" aria-hidden="true" />
        <span>{label}</span>
        {canOpenMenu ? <ChevronDown size={15} aria-hidden="true" /> : null}
      </LuxButton>
      {open && canOpenMenu ? createPortal(
        <div
          ref={menuRef}
          className="lux-media-action-menu lux-external-player-menu"
          role="menu"
          aria-label="选择外部播放器或复制直链"
          style={{ left: position.left, top: position.top, position: "fixed" }}
        >
          <div className="lux-media-action-menu-heading">
            <span aria-hidden="true">
              {effectiveSigning ? (
                <Loader2 size={16} className="lux-spin" />
              ) : (
                <ExternalLink size={16} />
              )}
            </span>
            <div>
              <strong>外部播放器</strong>
              <small>
                {effectiveSigning
                  ? "正在生成签名直链…"
                  : signError && !hasSignedUrlForSource
                    ? `${signError}，已回退默认直链`
                    : "直连 / 302 播放"}
              </small>
            </div>
          </div>
          {effectiveSigning ? (
            <div
              className="lux-media-action"
              data-status="signing-external-play-url"
              role="status"
              aria-live="polite"
              style={{ opacity: 0.85, cursor: "default" }}
            >
              <Loader2 size={16} aria-hidden="true" />
              <span>正在签发直链…</span>
            </div>
          ) : null}
          {!effectiveSigning && signError && !hasSignedUrlForSource ? (
            <button
              className="lux-media-action"
              data-action="retry-sign-stream-url"
              type="button"
              role="menuitem"
              onClick={() => setSignRetryTick((n) => n + 1)}
            >
              <RefreshCw size={16} aria-hidden="true" />
              <span>重试获取签名直链</span>
            </button>
          ) : null}
          {readyToLaunch
            ? targets.map((player) => (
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
              ))
            : placeholderTargets.map((player) => (
                <button
                  key={player.id}
                  className="lux-media-action"
                  data-external-player={player.id}
                  type="button"
                  role="menuitem"
                  disabled
                  aria-disabled="true"
                  style={{ opacity: 0.5, cursor: "not-allowed" }}
                >
                  <ExternalLink size={16} aria-hidden="true" />
                  <span>{player.label}</span>
                </button>
              ))}
          <button
            className="lux-media-action"
            data-action="copy-stream-url"
            type="button"
            role="menuitem"
            disabled={!readyToLaunch}
            aria-disabled={!readyToLaunch || undefined}
            style={!readyToLaunch ? { opacity: 0.5, cursor: "not-allowed" } : undefined}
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
