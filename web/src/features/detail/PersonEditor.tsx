import type { FormEvent } from "react";
import type { PersonDetail } from "../../lib/api/types";
import { LuxTextField, LuxTextarea } from "../../components/ui";

export const PERSON_YEAR_MIN = 1800;
export const PERSON_YEAR_MAX = 2200;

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
  const field = (
    key: keyof PersonDraft,
    label: string,
    options: {
      multiline?: boolean;
      required?: boolean;
      inputMode?: "numeric";
      ariaLabel?: string;
    } = {},
  ) => (
    <label className="lux-person-editor-field" htmlFor={`person-${key}`}>
      <span>{label}</span>
      {options.multiline ? (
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
          required={options.required}
          inputMode={options.inputMode}
          aria-label={options.ariaLabel}
          onChange={(event) => setDraft({ ...draft, [key]: event.target.value })}
        />
      )}
    </label>
  );
  return (
    <form id="person-editor" className="lux-person-editor" onSubmit={onSubmit} noValidate>
      {field("name", "姓名", { required: true, ariaLabel: "人物姓名" })}
      {field("biography", "简介", { multiline: true })}
      <div className="lux-person-editor-grid">
        {field("birthday", "出生日期")}
        {field("deathday", "去世日期")}
        {field("knownForDepartment", "职业领域")}
        {field("placeOfBirth", "出生地")}
        {field("premiereDate", "首次记录日期")}
        {field("productionYear", "年份", { inputMode: "numeric" })}
      </div>
      <p className="lux-person-editor-help">列表字段每行填写一项；外部 ID 使用 provider=id 格式。</p>
      {field("providerIds", "外部 ID", { multiline: true })}
      {field("genres", "类型", { multiline: true })}
      {field("tags", "标签", { multiline: true })}
      {field("productionLocations", "地区", { multiline: true })}
      {field("taglines", "标语", { multiline: true })}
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

export function parseProviderIdsWithValidation(value: string): {
  providerIds: Record<string, string>;
  invalidLines: string[];
} {
  const providerIds: Record<string, string> = {};
  const invalidLines: string[] = [];
  for (const line of parseLines(value)) {
    const separator = line.indexOf("=");
    if (separator <= 0) {
      invalidLines.push(line);
      continue;
    }
    const provider = line.slice(0, separator).trim();
    const id = line.slice(separator + 1).trim();
    if (!provider || !id) {
      invalidLines.push(line);
      continue;
    }
    providerIds[provider] = id;
  }
  return { providerIds, invalidLines };
}

export function parseProviderIds(value: string): Record<string, string> {
  return parseProviderIdsWithValidation(value).providerIds;
}
