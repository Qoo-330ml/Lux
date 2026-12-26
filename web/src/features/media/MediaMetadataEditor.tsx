import { Lock, Save, Unlock, X } from "lucide-react";
import { FormEvent, useCallback, useEffect, useRef, useState } from "react";
import { api } from "../../lib/api/client";
import type { ItemMetadata, MediaItem, MetadataFieldName } from "../../lib/api/types";
import { mediaTitle } from "../../lib/media/display";
import { LuxButton, LuxTextField, LuxTextarea } from "../../components/ui";

type MediaMetadataEditorProps = {
  item: MediaItem;
  onClose: () => void;
  onSaved?: (metadata: ItemMetadata) => void;
};

type MetadataDraft = {
  title: string;
  originalTitle: string;
  overview: string;
  productionYear: string;
};

const fields: Array<{ key: MetadataFieldName; label: string }> = [
  { key: "title", label: "标题" },
  { key: "originalTitle", label: "原标题" },
  { key: "overview", label: "简介" },
  { key: "productionYear", label: "年份" },
];

export function MediaMetadataEditor({ item, onClose, onSaved }: MediaMetadataEditorProps) {
  const closeRef = useRef<HTMLButtonElement>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const [draft, setDraft] = useState<MetadataDraft>(() => draftFromItem(item));
  const [lockedFields, setLockedFields] = useState<MetadataFieldName[]>([]);
  const [loading, setLoading] = useState(true);
  const [loadFailed, setLoadFailed] = useState(false);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string>();
  const loadRequestIdRef = useRef(0);
  const busyRef = useRef(saving);
  busyRef.current = saving;

  const handleClose = useCallback(() => {
    if (!busyRef.current) onCloseRef.current();
  }, []);

  const loadMetadata = useCallback(() => {
    const requestId = ++loadRequestIdRef.current;
    setLoading(true);
    setLoadFailed(false);
    setError(undefined);
    void api.itemMetadata(item.id)
      .then((metadata) => {
        if (requestId !== loadRequestIdRef.current) return;
        setDraft(draftFromMetadata(metadata));
        setLockedFields(metadata.lockedFields ?? []);
      })
      .catch(() => {
        if (requestId !== loadRequestIdRef.current) return;
        setLoadFailed(true);
        setError("元数据读取失败，请重试读取后再保存，以免覆盖已有原标题或字段锁定状态。");
      })
      .finally(() => {
        if (requestId === loadRequestIdRef.current) setLoading(false);
      });
  }, [item.id]);

  useEffect(() => {
    const trigger = document.activeElement instanceof HTMLElement ? document.activeElement : undefined;
    closeRef.current?.focus();
    const previousOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !busyRef.current) onCloseRef.current();
    };
    document.addEventListener("keydown", closeOnEscape);
    loadMetadata();
    return () => {
      loadRequestIdRef.current += 1;
      document.removeEventListener("keydown", closeOnEscape);
      document.body.style.overflow = previousOverflow;
      if (trigger?.isConnected) trigger.focus({ preventScroll: true });
    };
  }, [loadMetadata]);

  function updateField(key: keyof MetadataDraft, value: string) {
    setDraft((current) => ({ ...current, [key]: value }));
  }

  function toggleLock(field: MetadataFieldName) {
    setLockedFields((current) => current.includes(field)
      ? current.filter((value) => value !== field)
      : [...current, field]);
  }

  async function save(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (loading || loadFailed || saving) return;
    let productionYear: number | undefined;
    const trimmedYear = draft.productionYear.trim();
    if (trimmedYear) {
      const parsedYear = Number(trimmedYear);
      if (!Number.isInteger(parsedYear) || parsedYear < 1800 || parsedYear > 2200) {
        setError("年份必须是 1800 到 2200 之间的整数。");
        return;
      }
      productionYear = parsedYear;
    }
    setSaving(true);
    setError(undefined);
    try {
      const metadata = await api.updateItemMetadata(item.id, {
        title: draft.title,
        originalTitle: draft.originalTitle || undefined,
        overview: draft.overview || undefined,
        productionYear,
        lockedFields,
      });
      onSaved?.(metadata);
      onCloseRef.current();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "元数据保存失败，请重试。");
    } finally {
      setSaving(false);
    }
  }

  return (
    <div
      className="lux-media-editor-backdrop"
      role="presentation"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) handleClose();
      }}
    >
      <section className="lux-media-editor lux-metadata-editor" role="dialog" aria-modal="true" aria-labelledby="lux-metadata-editor-title">
        <header className="lux-media-editor-header">
          <div>
            <h2 id="lux-metadata-editor-title">编辑元数据</h2>
            <p>{mediaTitle(item)}</p>
          </div>
          <button ref={closeRef} className="lux-media-editor-close" type="button" aria-label="关闭元数据编辑" disabled={saving} onClick={handleClose}><X size={18} /></button>
        </header>
        <form className="lux-metadata-editor-form" onSubmit={save}>
          {fields.map(({ key, label }) => {
            const locked = lockedFields.includes(key);
            const inputId = `metadata-${key}`;
            return (
              <div className={`lux-metadata-field${locked ? " is-locked" : ""}`} key={key}>
                <label htmlFor={inputId}>{label}</label>
                <div className="lux-metadata-field-control">
                  {key === "overview" ? (
                    <LuxTextarea id={inputId} value={draft.overview} disabled={locked || loadFailed} onChange={(event) => updateField(key, event.target.value)} rows={6} />
                  ) : (
                    <LuxTextField
                      id={inputId}
                      type={key === "productionYear" ? "number" : "text"}
                      min={key === "productionYear" ? 1800 : undefined}
                      max={key === "productionYear" ? 2200 : undefined}
                      step={key === "productionYear" ? 1 : undefined}
                      value={draft[key]}
                      disabled={locked || loadFailed}
                      onChange={(event) => updateField(key, event.target.value)}
                    />
                  )}
                  <button className="lux-metadata-lock" type="button" disabled={loadFailed} aria-label={`${locked ? "解锁" : "锁定"}${label}`} aria-pressed={locked} onClick={() => toggleLock(key)}>
                    {locked ? <Lock size={16} /> : <Unlock size={16} />}
                  </button>
                </div>
                <small>{locked ? "已锁定，自动元数据不会覆盖此字段。" : "未锁定"}</small>
              </div>
            );
          })}
          {error ? <p className="lux-editor-error" role="alert">{error}</p> : null}
          <footer className="lux-media-editor-footer">
            <span>{loading ? "正在读取已有元数据…" : loadFailed ? "读取失败，请重试" : "每个字段都可以单独锁定"}</span>
            <div>
              {loadFailed ? (
                <LuxButton tone="secondary" size="touch" type="button" onClick={loadMetadata}>重试读取</LuxButton>
              ) : null}
              <LuxButton tone="secondary" size="touch" type="button" disabled={saving} onClick={handleClose}>取消</LuxButton>
              <LuxButton tone="primary" size="touch" type="submit" disabled={saving || loading || loadFailed}><Save size={16} /> {saving ? "保存中…" : "保存"}</LuxButton>
            </div>
          </footer>
        </form>
      </section>
    </div>
  );
}

function draftFromItem(item: MediaItem): MetadataDraft {
  return {
    title: item.title || item.name || "",
    originalTitle: "",
    overview: item.overview || "",
    productionYear: item.productionYear ? String(item.productionYear) : "",
  };
}

function draftFromMetadata(metadata: ItemMetadata): MetadataDraft {
  return {
    title: metadata.title,
    originalTitle: metadata.originalTitle || "",
    overview: metadata.overview || "",
    productionYear: metadata.productionYear ? String(metadata.productionYear) : "",
  };
}
