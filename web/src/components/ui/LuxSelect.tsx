import { Check, ChevronDown } from "lucide-react";
import { createPortal } from "react-dom";
import { useCallback, useEffect, useId, useLayoutEffect, useRef, useState, type CSSProperties, type KeyboardEvent, type ReactNode } from "react";

export type LuxSelectOption = {
  value: string;
  label: ReactNode;
  disabled?: boolean;
};

type LuxSelectCommonProps = {
  id?: string;
  options: readonly LuxSelectOption[];
  className?: string;
  menuClassName?: string;
  placeholder?: string;
  disabled?: boolean;
  required?: boolean;
  title?: string;
  /** 表单字段名，仅作为 data-name 暴露给测试与埋点。 */
  name?: string;
  "aria-label"?: string;
  "aria-labelledby"?: string;
};

export type LuxSelectProps = LuxSelectCommonProps & (
  | {
      multiple?: false;
      value: string;
      onChange: (value: string) => void;
    }
  | {
      multiple: true;
      value: readonly string[];
      onChange: (value: string[]) => void;
    }
);

export function LuxSelect(props: LuxSelectProps) {
  const {
    id,
    options,
    className,
    menuClassName,
    placeholder = "请选择",
    disabled = false,
    required = false,
    title,
    name,
    "aria-label": ariaLabel,
    "aria-labelledby": ariaLabelledBy,
  } = props;
  const multiple = props.multiple === true;
  const selectedValues = multiple ? props.value : [props.value];
  const serializedValue = multiple ? selectedValues.join(",") : props.value;
  const hasValue = multiple ? selectedValues.some((entry) => entry.length > 0) : props.value.length > 0;
  const isMissingRequired = required && !disabled && !hasValue;
  const generatedId = useId();
  const triggerId = id ?? `lux-select-${generatedId}`;
  const listboxId = `${triggerId}-listbox`;
  const selectedIndex = multiple ? -1 : options.findIndex((option) => option.value === props.value);
  const firstEnabledIndex = findEnabledIndex(options, 0, 1);
  const initialActiveIndex = selectedIndex >= 0 && !options[selectedIndex]?.disabled ? selectedIndex : firstEnabledIndex;
  const [open, setOpen] = useState(false);
  const [activeIndex, setActiveIndex] = useState(initialActiveIndex);
  const [touchedInvalid, setTouchedInvalid] = useState(false);
  const [menuPosition, setMenuPosition] = useState<CSSProperties>();
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const resolvedActiveIndex = open ? resolveActiveIndex(options, activeIndex, initialActiveIndex) : -1;

  const updateMenuPosition = useCallback(() => {
    const trigger = triggerRef.current;
    if (!trigger) return;
    const rect = trigger.getBoundingClientRect();
    const visualViewport = window.visualViewport;
    const viewportWidth = visualViewport?.width ?? window.innerWidth;
    const viewportHeight = visualViewport?.height ?? window.innerHeight;
    const viewportOffsetLeft = visualViewport?.offsetLeft ?? 0;
    const viewportOffsetTop = visualViewport?.offsetTop ?? 0;
    const maxAllowedHeight = Math.min(260, Math.max(42, viewportHeight - 16));
    const estimatedHeight = Math.min(maxAllowedHeight, Math.max(46, options.length * 36 + 14));
    const menuEl = menuRef.current;
    let measuredHeight = 0;
    if (menuEl) {
      const rectHeight = menuEl.getBoundingClientRect().height;
      const borderY = menuEl.offsetHeight > 0 ? Math.max(0, menuEl.offsetHeight - menuEl.clientHeight) : 2;
      const naturalHeight = menuEl.scrollHeight > 0 ? menuEl.scrollHeight + borderY : rectHeight;
      measuredHeight = Math.ceil(naturalHeight);
    }
    const desiredHeight = Math.min(maxAllowedHeight, measuredHeight > 0 ? measuredHeight : estimatedHeight);
    const visibleTop = viewportOffsetTop + 8;
    const visibleBottom = viewportOffsetTop + viewportHeight - 8;
    const spaceBelow = Math.max(0, visibleBottom - rect.bottom - 6);
    const spaceAbove = Math.max(0, rect.top - visibleTop - 6);
    const openUpwards = spaceBelow < desiredHeight && spaceAbove > spaceBelow;
    const availableHeight = openUpwards ? spaceAbove : spaceBelow;
    const maxHeight = Math.max(42, Math.min(maxAllowedHeight, availableHeight));
    const effectiveHeight = Math.min(desiredHeight, maxHeight);
    const width = Math.min(Math.max(rect.width, 160), Math.max(160, viewportWidth - 16));
    const minLeft = viewportOffsetLeft + 8;
    const maxLeft = viewportOffsetLeft + Math.max(8, viewportWidth - width - 8);
    const left = Math.min(Math.max(minLeft, rect.left), maxLeft);
    const top = openUpwards
      ? Math.max(visibleTop, rect.top - effectiveHeight - 6)
      : Math.min(rect.bottom + 6, Math.max(visibleTop, visibleBottom - effectiveHeight));
    setMenuPosition((prev) => (
      prev
      && prev.top === top
      && prev.left === left
      && prev.width === width
      && prev.maxHeight === maxHeight
        ? prev
        : {
            top,
            left,
            width,
            maxHeight,
          }
    ));
  }, [options.length]);

  useLayoutEffect(() => {
    if (!open) return;
    updateMenuPosition();
    const handleViewportChange = () => updateMenuPosition();
    window.addEventListener("resize", handleViewportChange);
    document.addEventListener("scroll", handleViewportChange, true);
    const visualViewport = window.visualViewport;
    visualViewport?.addEventListener("resize", handleViewportChange);
    visualViewport?.addEventListener("scroll", handleViewportChange);
    return () => {
      window.removeEventListener("resize", handleViewportChange);
      document.removeEventListener("scroll", handleViewportChange, true);
      visualViewport?.removeEventListener("resize", handleViewportChange);
      visualViewport?.removeEventListener("scroll", handleViewportChange);
    };
  }, [open, options, updateMenuPosition]);

  useEffect(() => {
    if (!open) return;
    const handlePointerDown = (event: PointerEvent) => {
      const target = event.target as Node | null;
      if (target && (triggerRef.current?.contains(target) || menuRef.current?.contains(target))) return;
      if (target instanceof Element && target.closest("label")?.control === triggerRef.current) return;
      setOpen(false);
    };
    document.addEventListener("pointerdown", handlePointerDown);
    return () => document.removeEventListener("pointerdown", handlePointerDown);
  }, [open]);

  useEffect(() => {
    if (disabled && open) {
      setOpen(false);
    }
  }, [disabled, open]);

  useEffect(() => {
    if (!isMissingRequired && touchedInvalid) {
      setTouchedInvalid(false);
    }
  }, [isMissingRequired, touchedInvalid]);

  useEffect(() => {
    if (!open) return;
    if (resolvedActiveIndex !== activeIndex) {
      setActiveIndex(resolvedActiveIndex);
    }
  }, [activeIndex, open, resolvedActiveIndex]);

  useEffect(() => {
    if (!open || resolvedActiveIndex < 0) return;
    const option = menuRef.current?.children[resolvedActiveIndex] as HTMLElement | undefined;
    option?.scrollIntoView?.({ block: "nearest" });
  }, [open, resolvedActiveIndex]);

  const openMenu = () => {
    if (disabled) return;
    setActiveIndex(initialActiveIndex);
    setOpen(true);
  };

  const selectOption = (index: number) => {
    const option = options[index];
    if (disabled || !option || option.disabled) return;
    if (multiple) {
      const nextValues = selectedValues.includes(option.value)
        ? selectedValues.filter((selectedValue) => selectedValue !== option.value)
        : [...selectedValues, option.value];
      props.onChange(nextValues);
      setActiveIndex(index);
      return;
    }
    props.onChange(option.value);
    setOpen(false);
    triggerRef.current?.focus();
  };

  const handleKeyDown = (event: KeyboardEvent<HTMLButtonElement>) => {
    if (!open && ["ArrowDown", "ArrowUp", "Enter", " "].includes(event.key)) {
      event.preventDefault();
      openMenu();
      return;
    }
    if (!open) return;

    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      setOpen(false);
      return;
    }
    if (event.key === "Tab") {
      setOpen(false);
      return;
    }
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      const direction = event.key === "ArrowDown" ? 1 : -1;
      const start = resolvedActiveIndex < 0
        ? (direction === 1 ? 0 : options.length - 1)
        : resolvedActiveIndex + direction;
      setActiveIndex(findEnabledIndex(options, start, direction));
      return;
    }
    if (event.key === "Home" || event.key === "End") {
      event.preventDefault();
      setActiveIndex(findEnabledIndex(options, event.key === "Home" ? 0 : options.length - 1, event.key === "Home" ? 1 : -1));
      return;
    }
    if (event.key === "Enter" || event.key === " ") {
      event.preventDefault();
      selectOption(resolvedActiveIndex);
    }
  };

  const selectedOptions = options.filter((option) => selectedValues.includes(option.value));
  const selectedOption = selectedIndex >= 0 ? options[selectedIndex] : undefined;
  const selectedLabel = multiple
    ? selectedOptions.length === 0
      ? placeholder
      : selectedOptions.length === 1
        ? selectedOptions[0]?.label
        : `${selectedOptions.length} 项已选择`
    : selectedOption?.label ?? placeholder;
  const rootClassName = ["lux-select", className].filter(Boolean).join(" ");
  const menu = open ? (
    <div
      ref={menuRef}
      className={["lux-select-menu", menuClassName].filter(Boolean).join(" ")}
      id={listboxId}
      role="listbox"
      aria-multiselectable={multiple || undefined}
      aria-label={ariaLabelledBy ? undefined : ariaLabel}
      aria-labelledby={ariaLabelledBy}
      style={menuPosition}
    >
      {options.map((option, index) => {
        const selected = selectedValues.includes(option.value);
        const active = index === resolvedActiveIndex;
        return (
          <button
            className={active ? "lux-select-option is-active" : "lux-select-option"}
            key={`${index}-${option.value}`}
            id={`${listboxId}-option-${index}`}
            type="button"
            role="option"
            tabIndex={-1}
            aria-selected={selected}
            aria-disabled={option.disabled || undefined}
            data-value={option.value}
            onMouseDown={(event) => event.preventDefault()}
            onClick={() => selectOption(index)}
            disabled={option.disabled}
          >
            <span className="lux-select-option-label">{option.label}</span>
            {selected ? <Check className="lux-select-option-check" size={15} aria-hidden="true" /> : null}
          </button>
        );
      })}
    </div>
  ) : null;

  const showInvalid = touchedInvalid && isMissingRequired;

  return (
    <div className={rootClassName} data-lux-select>
      <button
        ref={triggerRef}
        className={showInvalid ? "lux-select-trigger is-invalid" : "lux-select-trigger"}
        id={triggerId}
        type="button"
        role="combobox"
        aria-haspopup="listbox"
        aria-expanded={open}
        aria-controls={open ? listboxId : undefined}
        aria-activedescendant={open && resolvedActiveIndex >= 0 ? `${listboxId}-option-${resolvedActiveIndex}` : undefined}
        aria-required={required || undefined}
        aria-invalid={showInvalid ? "true" : undefined}
        aria-label={ariaLabel}
        aria-labelledby={ariaLabelledBy}
        title={title}
        data-name={name}
        data-value={serializedValue}
        disabled={disabled}
        onClick={() => (open ? setOpen(false) : openMenu())}
        onKeyDown={handleKeyDown}
      >
        <span className="lux-select-value">{selectedLabel}</span>
        <ChevronDown className={open ? "lux-select-chevron is-open" : "lux-select-chevron"} size={16} aria-hidden="true" />
      </button>
      {required && !disabled ? (
        <input
          className="lux-select-validity-proxy"
          type="text"
          tabIndex={-1}
          aria-hidden="true"
          required
          value={serializedValue}
          onChange={() => {}}
          onInvalid={() => {
            setTouchedInvalid(true);
            triggerRef.current?.focus();
          }}
        />
      ) : null}
      {typeof document === "undefined" || !menu ? null : createPortal(menu, document.body)}
    </div>
  );
}

function resolveActiveIndex(
  options: readonly LuxSelectOption[],
  activeIndex: number,
  fallbackIndex: number,
) {
  if (!options.length) return -1;
  if (activeIndex >= 0 && activeIndex < options.length && !options[activeIndex]?.disabled) {
    return activeIndex;
  }
  if (activeIndex >= options.length) {
    return findEnabledIndex(options, options.length - 1, -1);
  }
  if (activeIndex >= 0) {
    return findEnabledIndex(options, activeIndex, 1);
  }
  return fallbackIndex;
}

function findEnabledIndex(options: readonly LuxSelectOption[], start: number, direction: 1 | -1) {
  if (!options.length) return -1;
  let index = start;
  for (let step = 0; step < options.length; step += 1) {
    if (index >= options.length) index = 0;
    if (index < 0) index = options.length - 1;
    if (!options[index]?.disabled) return index;
    index += direction;
  }
  return -1;
}
