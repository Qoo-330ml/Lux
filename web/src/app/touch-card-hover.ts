export type TouchHoverFrameScheduler = Pick<Window, "requestAnimationFrame" | "cancelAnimationFrame">;

export function attachTouchCardHoverTracking(
  documentRef: Document,
  scheduler: TouchHoverFrameScheduler,
): () => void {
  let activeCardRef: WeakRef<HTMLElement> | null = null;
  let pendingPointer: { x: number; y: number } | null = null;
  let pendingFrame: number | undefined;

  const cardAt = (x: number, y: number) => documentRef.elementFromPoint(x, y)
    ?.closest<HTMLElement>(".lux-media-art-shell, .lux-library-card-cover-shell") ?? null;

  const getActiveCard = () => {
    const current = activeCardRef?.deref() ?? null;
    if (!current || !current.isConnected) {
      current?.classList.remove("is-touch-hovered");
      activeCardRef = null;
      return null;
    }
    return current;
  };

  const setActiveCard = (nextCard: HTMLElement | null) => {
    const current = getActiveCard();
    const connectedNext = nextCard?.isConnected ? nextCard : null;
    if (current === connectedNext) return;
    current?.classList.remove("is-touch-hovered");
    activeCardRef = connectedNext ? new WeakRef(connectedNext) : null;
    connectedNext?.classList.add("is-touch-hovered");
  };

  const cancelPendingFrame = () => {
    if (pendingFrame === undefined) return;
    scheduler.cancelAnimationFrame(pendingFrame);
    pendingFrame = undefined;
    pendingPointer = null;
  };

  const revealCardAtPointer = (event: PointerEvent) => {
    if (event.pointerType !== "touch" || !event.isPrimary) return;
    pendingPointer = { x: event.clientX, y: event.clientY };
    if (pendingFrame !== undefined) return;

    pendingFrame = scheduler.requestAnimationFrame(() => {
      pendingFrame = undefined;
      const pointer = pendingPointer;
      pendingPointer = null;
      if (pointer) setActiveCard(cardAt(pointer.x, pointer.y));
    });
  };

  const clearCardWhenTouchingElsewhere = (event: PointerEvent) => {
    if (event.pointerType !== "touch" || !event.isPrimary) return;
    cancelPendingFrame();
    const current = getActiveCard();
    if (!current || cardAt(event.clientX, event.clientY) !== current) setActiveCard(null);
  };

  const clearCardOnPointerCancel = (event: PointerEvent) => {
    if (event.pointerType !== "touch" || !event.isPrimary) return;
    cancelPendingFrame();
    setActiveCard(null);
  };

  documentRef.addEventListener("pointermove", revealCardAtPointer, { passive: true });
  documentRef.addEventListener("pointerdown", clearCardWhenTouchingElsewhere, { passive: true });
  documentRef.addEventListener("pointercancel", clearCardOnPointerCancel, { passive: true });

  return () => {
    documentRef.removeEventListener("pointermove", revealCardAtPointer);
    documentRef.removeEventListener("pointerdown", clearCardWhenTouchingElsewhere);
    documentRef.removeEventListener("pointercancel", clearCardOnPointerCancel);
    cancelPendingFrame();
    setActiveCard(null);
  };
}
