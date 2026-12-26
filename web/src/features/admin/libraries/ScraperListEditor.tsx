import { useState, type DragEvent } from "react";
import { LuxSelect } from "../../../components/ui";
import type { AdminLibrary, AdminLibraryScraper, AdminPlugin, ChapterSource, LibraryKind } from "../../../lib/api/types";

export const libraryKindOptions: Array<{ value: LibraryKind; label: string }> = [
  { value: "MOVIE", label: "电影" },
  { value: "SERIES", label: "剧集" },
  { value: "MIXED", label: "混合" },
  { value: "HOMEVIDEOS", label: "其他视频" },
];

export function normalizeLibraryScrapers(library: AdminLibrary): AdminLibraryScraper[] {
  const configured = library.scrapers?.length
    ? library.scrapers
    : library.scraperId
      ? [{ scraperId: library.scraperId, position: 0, role: "PRIMARY" }]
      : [];
  return configured
    .slice()
    .sort((left, right) => left.position - right.position)
    .map((scraper, position) => ({
      scraperId: scraper.scraperId,
      position,
      role: position === 0 ? "PRIMARY" : scraper.role === "PRIMARY" ? "BACKUP" : scraper.role,
    }));
}

// A library scraper must declare metadata.search; the backend refuses selection otherwise (LUX-902).
// A SCRAPER-category plugin with only ratings.* (e.g. the Trakt ratings plugin) is not offered.
export function isLibraryScraperPlugin(plugin: AdminPlugin): boolean {
  return plugin.category.trim().toUpperCase() === "SCRAPER"
    && (plugin.capabilities ?? []).some((capability) => capability.trim().toLowerCase() === "metadata.search");
}

export function ScraperListEditor({ value, plugins, onChange }: { value: AdminLibraryScraper[]; plugins: AdminPlugin[]; onChange: (value: AdminLibraryScraper[]) => void }) {
  const [dragging, setDragging] = useState<number | null>(null);
  const selected = new Set(value.map((scraper) => scraper.scraperId));
  const availablePlugins = plugins.filter(isLibraryScraperPlugin);
  const options = availablePlugins
    .filter((plugin) => plugin.available && !selected.has(plugin.id))
    .map((plugin) => ({ value: plugin.id, label: plugin.name }));
  const reorder = (from: number, to: number) => {
    if (from === to || from < 0 || to < 0 || from >= value.length || to >= value.length) return;
    const next = value.slice();
    const [moved] = next.splice(from, 1);
    next.splice(to, 0, moved);
    onChange(next.map((scraper, position) => ({ ...scraper, position, role: position === 0 ? "PRIMARY" : scraper.role === "PRIMARY" ? "BACKUP" : scraper.role })));
  };
  const add = (scraperId: string) => {
    if (!scraperId || selected.has(scraperId)) return;
    onChange([...value, { scraperId, position: value.length, role: value.length === 0 ? "PRIMARY" : "BACKUP" }]);
  };
  const updateRole = (position: number, role: string) => {
    if (position === 0) return;
    onChange(value.map((scraper, index) => index === position ? { ...scraper, role } : scraper));
  };
  const pluginName = (scraperId: string) => {
    const plugin = plugins.find((item) => item.id === scraperId);
    return plugin ? `${plugin.name}${plugin.available ? "" : "（暂不可用）"}` : `${scraperId}（暂不可用）`;
  };
  return <div className="lux-admin-scraper-field lux-admin-scraper-list-field">
    <span>刮削器顺序</span>
    <small>首位负责主匹配；后续来源可作为补充、备用或两者兼具。</small>
    <LuxSelect id="library-scraper-add" value="" options={options} placeholder={value.length ? "添加刮削器" : "选择首个刮削器"} disabled={options.length === 0} onChange={add} aria-label="刮削器" />
    {value.length > 0 ? <div className="lux-admin-scraper-list" aria-label="已选刮削器列表">
      {value.map((scraper, index) => <div
        className={`lux-admin-scraper-row${dragging === index ? " is-dragging" : ""}`}
        key={scraper.scraperId}
        draggable
        onDragStart={(event: DragEvent<HTMLDivElement>) => {
          if (event.dataTransfer) {
            event.dataTransfer.effectAllowed = "move";
            event.dataTransfer.setData("text/plain", scraper.scraperId);
          }
          setDragging(index);
        }}
        onDragOver={(event: DragEvent<HTMLDivElement>) => {
          event.preventDefault();
          if (event.dataTransfer) event.dataTransfer.dropEffect = "move";
        }}
        onDrop={(event: DragEvent<HTMLDivElement>) => {
          event.preventDefault();
          if (dragging !== null) reorder(dragging, index);
          setDragging(null);
        }}
        onDragEnd={() => setDragging(null)}
      >
        <span className="lux-admin-scraper-position">{index + 1}</span>
        <span className="lux-admin-scraper-name" title={scraper.scraperId}>{pluginName(scraper.scraperId)}</span>
        {index === 0 ? <span className="lux-admin-scraper-role">主刮削器</span> : <LuxSelect id={`library-scraper-role-${index}`} value={scraper.role} options={[{ value: "SUPPLEMENT", label: "补充" }, { value: "BACKUP", label: "备用" }, { value: "BOTH", label: "补充 + 备用" }]} onChange={(role) => updateRole(index, role)} aria-label={`刮削器 ${pluginName(scraper.scraperId)} 角色`} />}
        <div className="lux-admin-scraper-actions" role="group" aria-label="刮削器操作">
          <button className="lux-library-dialog-icon" type="button" aria-label={`上移刮削器 ${pluginName(scraper.scraperId)}`} disabled={index === 0} onClick={() => reorder(index, index - 1)}>↑</button>
          <button className="lux-library-dialog-icon" type="button" aria-label={`下移刮削器 ${pluginName(scraper.scraperId)}`} disabled={index === value.length - 1} onClick={() => reorder(index, index + 1)}>↓</button>
          <button className="lux-library-dialog-icon" type="button" aria-label={`移除刮削器 ${pluginName(scraper.scraperId)}`} onClick={() => onChange(value.filter((_, itemIndex) => itemIndex !== index).map((item, position) => ({ ...item, position, role: position === 0 ? "PRIMARY" : item.role === "PRIMARY" ? "BACKUP" : item.role })))}>×</button>
        </div>
      </div>)}
    </div> : <p className="lux-admin-muted">未配置在线刮削器。</p>}
    {value.length > 0 ? <button className="lux-library-dialog-icon lux-admin-scraper-clear" type="button" aria-label="清除刮削器配置" onClick={() => onChange([])}>清除全部刮削器</button> : null}
  </div>;
}

export function ScraperSelect({ id, value, plugins, onChange }: { id: string; value: string; plugins: AdminPlugin[]; onChange: (value: string) => void }) {
  const capablePlugins = plugins.filter(isLibraryScraperPlugin);
  const savedPlugin = plugins.find((plugin) => plugin.id === value);
  // A scraper saved before the metadata.search rule can still be on disk. Keep it in the list and
  // disable it instead of silently hiding the value the administrator already has.
  const savedOption = value && !capablePlugins.some((plugin) => plugin.id === value)
    ? [{ value, label: savedPlugin ? "已配置（不受支持）" : "已配置（暂不可用）", disabled: true }]
    : [];
  const options = [
    ...capablePlugins
      .filter((plugin) => plugin.available || plugin.id === value)
      .map((plugin) => ({
        value: plugin.id,
        label: `${plugin.name}${plugin.available ? "" : "（暂不可用）"}`,
        disabled: !plugin.available,
      })),
    ...savedOption,
  ];
  return <label className="lux-admin-scraper-field" htmlFor={id}>
    刮削器
    <LuxSelect id={id} value={value} options={options} placeholder="未配置刮削器" disabled={options.length === 0} onChange={onChange} aria-label="刮削器" />
    {value ? <button className="lux-library-dialog-icon" type="button" aria-label="清除刮削器配置" onClick={() => onChange("")}>清除配置</button> : null}
  </label>;
}

export function ChapterSourceSelect({ id, kind, value, sources, onChange }: { id: string; kind: string; value: string; sources: ChapterSource[]; onChange: (value: string) => void }) {
  const supported = supportsChapterSource(kind);
  const options = [
    ...sources.map((source) => ({ value: source.id, label: `${source.name}${chapterSourceKindLabel(source.supportedMediaSourceKinds)}` })),
    ...(value && !sources.some((source) => source.id === value)
      ? [{ value, label: "已配置来源（暂不可用）", disabled: true }]
      : []),
  ];
  return <label className="lux-admin-scraper-field" htmlFor={id}>
    片头片尾数据源
    <LuxSelect id={id} value={supported ? value : ""} options={options} placeholder={supported ? "不使用片头片尾数据源" : "仅剧集或混合媒体库可用"} disabled={!supported || options.length === 0} onChange={onChange} aria-label="片头片尾数据源" />
    {supported && value ? <button className="lux-library-dialog-icon" type="button" aria-label="清除片头片尾数据源配置" onClick={() => onChange("")}>清除配置</button> : null}
    <small>{supported ? "选择后，该媒体库的检测任务和章节输出只使用此来源。" : "电影库不支持片头片尾数据源。"}</small>
  </label>;
}

function chapterSourceKindLabel(kinds: string[] | undefined) {
  const labels = (kinds ?? []).map((kind) => {
    if (kind === "LOCAL_FILE") return "本地文件";
    if (kind === "STRM_URL") return ".strm";
    return kind;
  }).filter(Boolean);
  return labels.length > 0 ? `（${labels.join("、")}）` : "（未声明媒体类型）";
}

export function supportsChapterSource(kind: string) {
  return kind === "SERIES" || kind === "MIXED";
}

export function libraryKindLabel(kind: string) {
  if (kind === "MOVIE") return "影片";
  if (kind === "SERIES") return "电视剧";
  if (kind === "HOMEVIDEOS") return "其他视频";
  return "混合内容";
}
