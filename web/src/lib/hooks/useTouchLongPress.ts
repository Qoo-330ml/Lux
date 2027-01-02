import { useCallback, useEffect, useMemo, useRef, useState, type DragEvent as ReactDragEvent, type MouseEvent as ReactMouseEvent, type PointerEvent as ReactPointerEvent } from "react";

export type TouchLongPressPoint = { x: number; y: number };

export type UseTouchLongPressOptions = {
  enabled: boolean;
  onLongPress: (point: TouchLongPressPoint) => void;
  delayMs?: number;
  pressFeedbackDelayMs?: number;
  moveTolerancePx?: number;
};

const DEFAULT_DELAY_MS = 450;
const DEFAULT_FEEDBACK_DELAY_MS = 90;
const DEFAULT_MOVE_TOLERANCE_PX = 10;
const SUPPRESS_AFTER_LONG_PRESS_MS = 650;

export function useTouchLongPress({
  enabled,
  onLongPress,
  delayMs = DEFAULT_DELAY_MS,
  pressFeedbackDelayMs = DEFAULT_FEEDBACK_DELAY_MS,
  moveTolerancePx = DEFAULT_MOVE_TOLERANCE_PX,
}: UseTouchLongPressOptions) {
  const [isPressing, setIsPressing] = useState(false);
  const onLongPressRef = useRef(onLongPress);
  onLongPressRef.current = onLongPress;

  const activePointerRef = useRef<{ pointerId: number; startX: number; startY: number } | null>(null);
  const feedbackTimerRef = useRef<number | undefined>(undefined);
  const longPressTimerRef = useRef<number | undefined>(undefined);
  const suppressUntilRef = useRef(0);
  const scrollCleanupRef = useRef<(() => void) | null>(null);

  const clearTimersAndListeners = useCallback(() => {
    if (feedbackTimerRef.current !== undefined) {
      window.clearTimeout(feedbackTimerRef.current);
      feedbackTimerRef.current = undefined;
    }
    if (longPressTimerRef.current !== undefined) {
      window.clearTimeout(longPressTimerRef.current);
      longPressTimerRef.current = undefined;
    }
    scrollCleanupRef.current?.();
    scrollCleanupRef.current = null;
  }, []);

  const cancel = useCallback(() => {
    clearTimersAndListeners();
    activePointerRef.current = null;
    setIsPressing(false);
  }, [clearTimersAndListeners]);

  useEffect(() => {
    if (!enabled) cancel();
  }, [cancel, enabled]);

  useEffect(() => () => {
    clearTimersAndListeners();
  }, [clearTimersAndListeners]);

  const shouldSuppressContextMenu = useCallback(
    () => Date.now() < suppressUntilRef.current,
    [],
  );

  const handlers = useMemo(() => ({
    onPointerDown(event: ReactPointerEvent<HTMLElement>) {
      if (!enabled || event.pointerType !== "touch" || !event.isPrimary) return;
      if (event.target instanceof Element && event.target.closest("button, input, label.lux-media-selection-control")) {
        return;
      }

      clearTimersAndListeners();
      const startX = event.clientX;
      const startY = event.clientY;
      activePointerRef.current = { pointerId: event.pointerId, startX, startY };

      const handleScroll = () => cancel();
      window.addEventListener("scroll", handleScroll, { capture: true, passive: true });
      scrollCleanupRef.current = () => {
        window.removeEventListener("scroll", handleScroll, { capture: true });
      };

      const feedbackDelay = Math.min(pressFeedbackDelayMs, delayMs);
      if (feedbackDelay <= 0) {
        setIsPressing(true);
      } else {
        feedbackTimerRef.current = window.setTimeout(() => {
          feedbackTimerRef.current = undefined;
          if (activePointerRef.current?.pointerId === event.pointerId) {
            setIsPressing(true);
          }
        }, feedbackDelay);
      }

      longPressTimerRef.current = window.setTimeout(() => {
        longPressTimerRef.current = undefined;
        const active = activePointerRef.current;
        if (!active || active.pointerId !== event.pointerId) return;
        clearTimersAndListeners();
        activePointerRef.current = null;
        setIsPressing(false);
        suppressUntilRef.current = Date.now() + SUPPRESS_AFTER_LONG_PRESS_MS;
        if (typeof navigator !== "undefined" && typeof navigator.vibrate === "function") {
          try {
            navigator.vibrate(10);
          } catch {
            // Ignore blocked vibration calls on browsers that disallow haptics.
          }
        }
        onLongPressRef.current({ x: active.startX, y: active.startY });
      }, delayMs);
    },

    onPointerMove(event: ReactPointerEvent<HTMLElement>) {
      const active = activePointerRef.current;
      if (!active || event.pointerId !== active.pointerId) return;
      const dx = event.clientX - active.startX;
      const dy = event.clientY - active.startY;
      if (Math.hypot(dx, dy) > moveTolerancePx) {
        cancel();
      }
    },

    onPointerUp(event: ReactPointerEvent<HTMLElement>) {
      if (activePointerRef.current?.pointerId === event.pointerId) {
        cancel();
      }
    },

    onPointerCancel(event: ReactPointerEvent<HTMLElement>) {
      if (activePointerRef.current?.pointerId === event.pointerId) {
        cancel();
      }
    },

    onClickCapture(event: ReactMouseEvent<HTMLElement>) {
      if (Date.now() < suppressUntilRef.current) {
        event.preventDefault();
        event.stopPropagation();
        suppressUntilRef.current = 0;
      }
    },

    onDragStart(event: ReactDragEvent<HTMLElement>) {
      if (enabled) {
        event.preventDefault();
      }
    },
  }), [cancel, clearTimersAndListeners, delayMs, enabled, moveTolerancePx, pressFeedbackDelayMs]);

  return { isPressing, handlers, shouldSuppressContextMenu };
}
