import type { FormEvent } from "react";
import type { PersonDetail } from "../../lib/api/types";
import { LuxTextField, LuxTextarea } from "../../components/ui";

export type PersonDraft = {
  name: string;
  biography: string;
  birthday: string;
  deathday: string;
  knownForDepartment: string;
  placeOfBirth: string;
  providerIds: string;
  genres: string;
  tags: string;
  productionLocations: string;
  premiereDate: string;
  productionYear: string;
  taglines: string;
};

export function PersonEditor({
  draft,
  setDraft,
  onSubmit,
  error,
}: {
  draft: PersonDraft;
  setDraft: (draft: PersonDraft) => void;
  onSubmit: (event: FormEvent<HTMLFormElement>) => void;
  error?: string;
}) {
  const field = (key: keyof PersonDraft, label: string, multiline = false) => (
    <label className="lux-person-editor-field" htmlFor={`person-${key}`}>
      <span>{label}</span>
      {multiline ? (
        <LuxTextarea
          id={`person-${key}`}
          value={draft[key]}
          rows={3}
          onChange={(event) => setDraft({ ...draft, [key]: event.target.value })}
        />
      ) : (
        <LuxTextField
          id={`person-${key}`}
          value={draft[key]}
          onChange={(event) => setDraft({ ...draft, [key]: event.target.value })}
        />
      )}
    </label>
  );
  return (
    <form id="person-editor" className="lux-person-editor" onSubmit={onSubmit}>
      {field("biography", "简介", true)}
      <div className="lux-person-editor-grid">
        {field("birthday", "出生日期")}
        {field("deathday", "去世日期")}
        {field("knownForDepartment", "职业领域")}
        {field("placeOfBirth", "出生地")}
        {field("premiereDate", "首次记录日期")}
        {field("productionYear", "年份")}
      </div>
      <p className="lux-person-editor-help">列表字段每行填写一项；外部 ID 使用 provider=id 格式。</p>
      {field("providerIds", "外部 ID", true)}
      {field("genres", "类型", true)}
      {field("tags", "标签", true)}
      {field("productionLocations", "地区", true)}
      {field("taglines", "标语", true)}
      {error ? <p className="lux-error-copy" role="alert">{error}</p> : null}
    </form>
  );
}

export function draftFromPerson(person: PersonDetail): PersonDraft {
  return {
    name: person.name,
    biography: person.biography ?? "",
    birthday: person.birthday ?? "",
    deathday: person.deathday ?? "",
    knownForDepartment: person.knownForDepartment ?? "",
    placeOfBirth: person.placeOfBirth ?? "",
    providerIds: Object.entries(person.providerIds ?? {}).map(([provider, id]) => `${provider}=${id}`).join("\n"),
    genres: (person.genres ?? []).join("\n"),
    tags: (person.tags ?? []).join("\n"),
    productionLocations: (person.productionLocations ?? []).join("\n"),
    premiereDate: person.premiereDate ?? "",
    productionYear: person.productionYear ? String(person.productionYear) : "",
    taglines: (person.taglines ?? []).join("\n"),
  };
}

export function parseLines(value: string): string[] {
  return value.split(/\r?\n/).map((item) => item.trim()).filter(Boolean);
}

export function parseProviderIds(value: string): Record<string, string> {
  return Object.fromEntries(parseLines(value).flatMap((line) => {
    const separator = line.indexOf("=");
    if (separator <= 0) return [];
    const provider = line.slice(0, separator).trim();
    const id = line.slice(separator + 1).trim();
    return provider && id ? [[provider, id]] : [];
  }));
}
