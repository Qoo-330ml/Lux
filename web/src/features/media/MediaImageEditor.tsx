import { Image as ImageIcon, LoaderCircle, Search, X } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import { LuxSelect } from "../../components/ui";
import { api } from "../../lib/api/client";
import type { ImageSearchResult, ItemImage, MediaItem } from "../../lib/api/types";
import { mediaTitle } from "../../lib/media/display";
import { LuxButton } from "../../components/ui";

type MediaImageEditorProps = {
  item: MediaItem;
  onClose: () => void;
  onSaved?: () => void;
};

const imageTypes = [
  { value: "POSTER", label: "海报" },
  { value: "FANART", label: "背景图" },
  { value: "LOGO", label: "徽标" },
  { value: "THUMB", label: "缩略图" },
  { value: "BANNER", label: "横幅图" },
  { value: "DISC", label: "光盘封面" },
  { value: "ART", label: "艺术图" },
  { value: "WALLPAPER", label: "壁纸" },
] as const;

const languageOptions = [
  { value: "zh-CN", label: "简体中文" },
  { value: "en-US", label: "English" },
  { value: "", label: "不限语言" },
];

const sourceOptions = [
  { value: "", label: "不限来源" },
];

function currentImageUrl(image: ItemImage): string {
  const tag = image.contentTag || image.id;
  const separator = image.url.includes("?") ? "&" : "?";
  return `${image.url}${separator}tag=${encodeURIComponent(tag)}`;
}

export function MediaImageEditor({ item, onClose, onSaved }: MediaImageEditorProps) {
  const closeRef = useRef<HTMLButtonElement>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const [imageType, setImageType] = useState("POSTER");
  const [language, setLanguage] = useState("zh-CN");
  const [source, setSource] = useState("");
  const [images, setImages] = useState<ItemImage[]>([]);
  const [results, setResults] = useState<ImageSearchResult[]>([]);
  const [searched, setSearched] = useState<{ imageType: string; language: string; source: string }>();
  const [availableLanguages, setAvailableLanguages] = useState<string[]>([]);
  const [availableImageTypes, setAvailableImageTypes] = useState<string[]>([]);
  const [searchedSource, setSearchedSource] = useState<string>();
  const [filteredByLanguage, setFilteredByLanguage] = useState(0);
  const [loading, setLoading] = useState(true);
  const [searching, setSearching] = useState(false);
  const [selecting, setSelecting] = useState<string>();
  const [error, setError] = useState<string>();
  const searchGeneration = useRef(0);
  const imagesRequestIdRef = useRef(0);
  const isBusy = Boolean(selecting);
  const busyRef = useRef(isBusy);
  busyRef.current = isBusy;

  const handleClose = useCallback(() => {
    if (!busyRef.current) onCloseRef.current();
  }, []);

  useEffect(() => {
    const trigger = document.activeElement instanceof HTMLElement ? document.activeElement : undefined;
    closeRef.current?.focus();
    const previousOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !busyRef.current) onCloseRef.current();
    };
    document.addEventListener("keydown", closeOnEscape);
    return () => {
      document.removeEventListener("keydown", closeOnEscape);
      document.body.style.overflow = previousOverflow;
      if (trigger?.isConnected) trigger.focus({ preventScroll: true });
    };
  }, []);

  useEffect(() => {
    const requestId = ++imagesRequestIdRef.current;
    searchGeneration.current += 1;
    setLoading(true);
    setSearching(false);
    setResults([]);
    setSearched(undefined);
    setAvailableLanguages([]);
    setAvailableImageTypes([]);
    setSearchedSource(undefined);
    setFilteredByLanguage(0);
    setError(undefined);
    void api.itemImages(item.id)
      .then((response) => {
        if (requestId !== imagesRequestIdRef.current) return;
        setImages(response.images ?? []);
      })
      .catch(() => {
        if (requestId !== imagesRequestIdRef.current) return;
        setError("现有图片读取失败。");
      })
      .finally(() => {
        if (requestId === imagesRequestIdRef.current) setLoading(false);
      });
    return () => {
      imagesRequestIdRef.current += 1;
      searchGeneration.current += 1;
    };
  }, [item.id]);

  async function search() {
    await searchWithFilters(language, source);
  }

  async function searchWithFilters(nextLanguage: string, nextSource: string) {
    if (busyRef.current) return;
    const generation = ++searchGeneration.current;
    const requestedImageType = imageType;
    setSearching(true);
    setError(undefined);
    try {
      const response = await api.searchItemImages(item.id, { imageType: requestedImageType, language: nextLanguage, source: nextSource });
      if (generation === searchGeneration.current) {
        setResults(response.images ?? []);
        setAvailableLanguages(response.availableLanguages ?? []);
        setAvailableImageTypes(response.availableImageTypes ?? []);
        setSearchedSource(response.source ?? undefined);
        setFilteredByLanguage(response.filteredByLanguage ?? 0);
        setSearched({ imageType: requestedImageType, language: nextLanguage, source: nextSource });
      }
    } catch (cause) {
      if (generation === searchGeneration.current) {
        setSearched(undefined);
        setError(cause instanceof Error ? cause.message : "图片搜索失败，请重试。");
      }
    } finally {
      if (generation === searchGeneration.current) setSearching(false);
    }
  }

  async function select(result: ImageSearchResult) {
    if (selecting) return;
    const selectedImageType = imageType;
    setSelecting(result.id);
    setError(undefined);
    try {
      const response = await api.selectItemImage(item.id, { imageType: selectedImageType, url: result.url, language: result.language });
      setImages((current) => [
        ...current.filter((image) => image.imageType !== selectedImageType || image.imageIndex !== 0),
        response.image,
      ]);
      onSaved?.();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "图片保存失败，请重试。");
    } finally {
      setSelecting(undefined);
    }
  }

  const currentImage = images.find((image) => image.imageType === imageType && image.imageIndex === 0);
  const selectedLabel = imageTypes.find((entry) => entry.value === imageType)?.label ?? "图片";

  return (
    <div className="lux-media-editor-backdrop" role="presentation" onMouseDown={(event) => { if (event.target === event.currentTarget) handleClose(); }}>
      <section className="lux-media-editor lux-image-editor" role="dialog" aria-modal="true" aria-labelledby="lux-image-editor-title">
        <header className="lux-media-editor-header">
          <div>
            <h2 id="lux-image-editor-title">编辑图像</h2>
            <p>{mediaTitle(item)} · {selectedLabel}</p>
          </div>
          <button ref={closeRef} className="lux-media-editor-close" type="button" aria-label="关闭图像编辑" disabled={isBusy} onClick={handleClose}><X size={18} /></button>
        </header>
        <div className="lux-image-editor-body">
          <div className="lux-image-type-tabs" role="tablist" aria-label="图像类型">
            {imageTypes.map((entry) => (
              <button key={entry.value} className={entry.value === imageType ? "is-active" : ""} type="button" role="tab" aria-selected={entry.value === imageType} disabled={isBusy} onClick={() => { if (isBusy) return; searchGeneration.current += 1; setImageType(entry.value); setResults([]); setSearched(undefined); setAvailableLanguages([]); setAvailableImageTypes([]); setSearchedSource(undefined); setFilteredByLanguage(0); setSearching(false); }}>
                <ImageIcon size={15} /> {entry.label}
              </button>
            ))}
          </div>
          <div className="lux-image-editor-toolbar">
            <label><span>语言</span><LuxSelect value={language} options={languageOptions} disabled={isBusy} onChange={(value) => { setLanguage(value); if (searched?.imageType === imageType) { void searchWithFilters(value, source); } else { searchGeneration.current += 1; setSearching(false); } }} aria-label="图片语言" /></label>
            {sourceOptions.length > 1 ? (
              <label><span>来源</span><LuxSelect value={source} options={sourceOptions} disabled={isBusy} onChange={(value) => { setSource(value); if (searched?.imageType === imageType) { void searchWithFilters(language, value); } else { searchGeneration.current += 1; setSearching(false); } }} aria-label="图片来源" /></label>
            ) : null}
            <LuxButton tone="primary" type="button" disabled={searching || isBusy} onClick={() => void search()}><Search size={16} /> {searching ? "搜索中…" : "搜索"}</LuxButton>
          </div>
          {error ? <p className="lux-editor-error" role="alert">{error}</p> : null}
          <div className="lux-image-editor-current">
            <span className="lux-editor-section-label">当前{selectedLabel}</span>
            <div className="lux-image-current-card" data-image-type={imageType}>
              {currentImage ? <img src={currentImageUrl(currentImage)} alt={`${selectedLabel} 当前图片`} /> : <div><ImageIcon size={26} /><span>尚未设置</span></div>}
            </div>
          </div>
          <div className="lux-image-results" aria-busy={searching}>
            <span className="lux-editor-section-label">搜索结果</span>
            {searching ? <div className="lux-image-result-state"><LoaderCircle className="lux-spin" size={21} /> 正在搜索图片…</div> : null}
            {!searching && !results.length ? (
              searched?.imageType === imageType
                ? <div className="lux-image-result-state" role="status">{emptySearchMessage({ imageType, label: selectedLabel, language: searched.language, availableLanguages, filteredByLanguage, availableImageTypes, source: searchedSource })}</div>
                : <div className="lux-image-result-state">{sourceOptions.length > 1 ? `选择语言和来源后搜索${selectedLabel}。` : `选择语言后搜索${selectedLabel}。`}</div>
            ) : null}
            <div className="lux-image-result-grid">
              {results.map((result) => (
                <button className="lux-image-result" type="button" key={result.id} data-image-type={imageType} disabled={Boolean(selecting)} onClick={() => void select(result)}>
                  <img src={result.url} alt={`${selectedLabel} 搜索结果`} />
                  <span>{selecting === result.id ? "保存中…" : `${result.source}${result.language ? ` · ${result.language}` : ""}`}</span>
                </button>
              ))}
            </div>
          </div>
        </div>
        {loading ? <div className="lux-image-editor-loading">正在读取本地图片…</div> : null}
      </section>
    </div>
  );
}

function languageLabel(value: string) {
  return languageOptions.find((option) => option.value === value)?.label ?? (value || "不限语言");
}

const imageTypeBuckets: Record<string, string> = {
  POSTER: "POSTER",
  DISC: "POSTER",
  LOGO: "LOGO",
  THUMB: "BACKDROP",
  BANNER: "BACKDROP",
  FANART: "BACKDROP",
  ART: "BACKDROP",
  WALLPAPER: "BACKDROP",
};

const imageTypeBucketLabels: Record<string, string> = {
  POSTER: "海报",
  LOGO: "徽标",
  BACKDROP: "背景图",
};

/**
 * Explains an empty image search instead of showing the pre-search placeholder again.
 *
 * The backend reports which scraper answered and which image types it returned, so both common
 * reasons — the language filter dropped everything, or the source has no logos at all (the Douban
 * plugin only returns posters) — become visible and actionable.
 */
function emptySearchMessage(input: {
  imageType: string;
  label: string;
  language: string;
  availableLanguages: string[];
  filteredByLanguage: number;
  availableImageTypes: string[];
  source?: string;
}) {
  const { imageType, label, language, availableLanguages, filteredByLanguage, availableImageTypes, source } = input;
  const requested = languageLabel(language);
  const sourceLabel = source ? `「${source}」` : "刮削器";
  if (filteredByLanguage > 0) {
    if (availableLanguages.length) {
      return `${sourceLabel}返回的${label}是 ${availableLanguages.join(" / ")}，没有「${requested}」的${label}；可以换成「不限语言」或其他语言再搜索。`;
    }
    return `${sourceLabel}返回的${label}没有标注语言，被语言筛选排除了；换成「不限语言」再搜索。`;
  }
  const wanted = imageTypeBuckets[imageType];
  const returned = availableImageTypes.map((type) => imageTypeBucketLabels[type]).filter(Boolean);
  if (returned.length && wanted && !availableImageTypes.includes(wanted)) {
    return `${sourceLabel}没有返回这个条目的${label}（它返回了${returned.join("、")}）。换一个提供${label}的刮削器再试。`;
  }
  if (!returned.length) {
    return `${sourceLabel}没有返回这个条目的任何在线图片。`;
  }
  return `${sourceLabel}没有返回这个条目的${label}。`;
}
