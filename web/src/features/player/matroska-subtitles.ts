import type { LuxCaptionCue } from "./caption-parser";
import { clamp } from "../../lib/format/media";

export type MatroskaSubtitleTrack = {
  codecId: string;
  codecPrivate?: Uint8Array;
};

const MAX_TEXT = 64 * 1024;
const MAX_RUNS = 256;

export function parseMatroskaSubtitleSample(
  data: Uint8Array,
  track: MatroskaSubtitleTrack,
  startMs: number,
  durationMs: number,
): LuxCaptionCue | null {
  if (!Number.isFinite(startMs) || !Number.isFinite(durationMs) || durationMs <= 0) return null;
  let text: string;
  try {
    text = new TextDecoder("utf-8", { fatal: true }).decode(data);
  } catch {
    throw new Error("MKV 字幕编码无效");
  }
  if (text.length === 0 || text.length > MAX_TEXT || /[\u0000-\u0008\u000B\u000C\u000E-\u001F\u007F]/u.test(text)) {
    throw new Error("MKV 字幕文本无效");
  }
  const codec = track.codecId.trim().toUpperCase();
  if (codec === "S_TEXT/UTF8") {
    const value = text.trim();
    return value ? { id: "", start: startMs / 1000, end: (startMs + durationMs) / 1000, text: value } : null;
  }
  if (codec !== "S_TEXT/ASS" && codec !== "S_TEXT/SSA") return null;
  const header = parseAssHeader(track.codecPrivate);
  const dialogue = parseDialogue(text);
  if (!dialogue) return null;
  if (dialogue.drawing) return null;
  const styled = parseStyledText(dialogue.text, header, dialogue.style);
  if (!styled.text) return null;
  return {
    id: "",
    start: startMs / 1000,
    end: (startMs + durationMs) / 1000,
    text: styled.text,
    layer: dialogue.layer,
    alignment: styled.alignment,
    position: styled.position,
    style: styled.style,
    runs: styled.runs,
  };
}

type AssHeader = {
  playResX: number | null;
  playResY: number | null;
  styles: Map<string, { color?: string; bold?: boolean; italic?: boolean; alignment?: number; marginL?: number; marginR?: number; marginV?: number }>;
};

function parseAssHeader(codecPrivate?: Uint8Array): AssHeader {
  const header: AssHeader = { playResX: null, playResY: null, styles: new Map() };
  if (!codecPrivate || codecPrivate.byteLength === 0) return header;
  let text: string;
  try { text = new TextDecoder("utf-8", { fatal: true }).decode(codecPrivate); } catch { return header; }
  const section = { name: "", format: [] as string[] };
  for (const raw of text.replace(/\r/g, "").split("\n")) {
    const line = raw.trim();
    const sectionMatch = /^\[([^\]]+)\]$/u.exec(line);
    if (sectionMatch) { section.name = sectionMatch[1].toLowerCase(); section.format = []; continue; }
    const pair = /^([^:]+):\s*(.*)$/u.exec(line);
    if (!pair) continue;
    const key = pair[1].trim().toLowerCase();
    const value = pair[2].trim();
    if (section.name === "script info") {
      if (key === "playresx") header.playResX = positiveNumber(value);
      if (key === "playresy") header.playResY = positiveNumber(value);
    } else if (section.name.includes("styles") && key === "format") {
      section.format = value.split(",").map((part) => part.trim().toLowerCase());
    } else if (section.name.includes("styles") && key === "style") {
      const fields = value.split(",");
      const get = (name: string) => {
        const index = section.format.indexOf(name);
        return index >= 0 ? fields[index]?.trim() : undefined;
      };
      const styleName = get("name");
      if (styleName) header.styles.set(styleName.toLowerCase(), {
        color: assColor(get("primarycolour")),
        bold: assBoolean(get("bold")),
        italic: assBoolean(get("italic")),
        alignment: boundedInteger(get("alignment"), 1, 9),
        marginL: boundedInteger(get("marginl"), 0, 10_000),
        marginR: boundedInteger(get("marginr"), 0, 10_000),
        marginV: boundedInteger(get("marginv"), 0, 10_000),
      });
    }
  }
  return header;
}

function parseDialogue(value: string) {
  const trimmed = value.trimStart();
  const hasDialoguePrefix = /^Dialogue\s*:/iu.test(trimmed);
  const body = hasDialoguePrefix ? trimmed.slice(trimmed.indexOf(":") + 1).trimStart() : value;
  const fields = body.split(",");
  let layer = 0;
  let style = "Default";
  let text = "";
  const isAssTimestamp = (field: string | undefined) =>
    Boolean(field && /^\d+:\d{1,2}:\d{1,2}\.\d{2}$/u.test(field.trim()));

  if (hasDialoguePrefix || (fields.length >= 10 && isAssTimestamp(fields[1]))) {
    if (fields.length < 10) return null;
    layer = boundedInteger(fields[0]?.trim(), 0, 10_000) ?? 0;
    style = fields[3]?.trim() || "Default";
    text = fields.slice(9).join(",");
  } else {
    // Standard Matroska S_TEXT/ASS block: ReadOrder,Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text
    if (fields.length < 9) return null;
    layer = boundedInteger(fields[1]?.trim(), 0, 10_000) ?? 0;
    style = fields[2]?.trim() || "Default";
    text = fields.slice(8).join(",");
  }
  let drawing = false;
  for (const match of text.matchAll(/\{([^{}]{0,512})\}/gu)) {
    for (const pMatch of match[1].matchAll(/\\p(\d+)/gi)) drawing = Number(pMatch[1]) > 0;
  }
  return { layer, style, text, drawing };
}

function parseStyledText(text: string, header: AssHeader, styleName: string) {
  const base = header.styles.get(styleName.toLowerCase()) ?? {};
  let current = { color: base.color, bold: base.bold, italic: base.italic, marginL: base.marginL, marginR: base.marginR, marginV: base.marginV };
  let alignment = base.alignment;
  let position: { x: number; y: number } | undefined;
  const runs: Array<{ text: string; color?: string; bold?: boolean; italic?: boolean }> = [];
  let plain = "";
  const append = (rawValue: string) => {
    if (!rawValue) return;
    const value = rawValue.replace(/\\N|\\n/gu, "\n").replace(/\\h/gu, " ");
    if (!value) return;
    plain += value;
    const previous = runs[runs.length - 1];
    if (previous && previous.color === current.color && previous.bold === current.bold && previous.italic === current.italic) previous.text += value;
    else if (runs.length < MAX_RUNS) runs.push({ text: value, color: current.color, bold: current.bold, italic: current.italic });
  };
  const tagPattern = /\{([^{}]{0,512})\}/gu;
  let cursor = 0;
  for (const match of text.matchAll(tagPattern)) {
    append(text.slice(cursor, match.index));
    for (const tag of match[1].matchAll(/\\([^\\]+)/gu)) {
      const value = tag[1].trim();
      const boldMatch = /^b(\d+)$/iu.exec(value);
      if (boldMatch) {
        current = { ...current, bold: Number(boldMatch[1]) > 0 };
        continue;
      }
      const italicMatch = /^i(\d+)$/iu.exec(value);
      if (italicMatch) {
        current = { ...current, italic: Number(italicMatch[1]) > 0 };
        continue;
      }
      const colorMatch = /^1?c(&H[0-9a-f]{6,8}&?)$/iu.exec(value);
      if (colorMatch) {
        const parsedColor = assColor(colorMatch[1]);
        if (parsedColor) current = { ...current, color: parsedColor };
        continue;
      }
      if (/^1?c$/iu.test(value)) {
        current = { ...current, color: base.color };
        continue;
      }
      const alphaMatch = /^(?:alpha|1a)(&H[0-9a-f]{1,2}&?)$/iu.exec(value);
      if (alphaMatch) {
        current = { ...current, color: applyAlpha(current.color, alphaMatch[1]) };
        continue;
      }
      const alignmentMatch = /^an([1-9])$/iu.exec(value);
      if (alignmentMatch) {
        alignment = Number(alignmentMatch[1]);
        continue;
      }
      const posMatch = /^pos\(\s*([+-]?\d+(?:\.\d+)?)\s*,\s*([+-]?\d+(?:\.\d+)?)\s*\)$/iu.exec(value);
      if (posMatch && header.playResX && header.playResY) {
        const x = Number(posMatch[1]);
        const y = Number(posMatch[2]);
        if (Number.isFinite(x) && Number.isFinite(y)) {
          position = { x: clamp(x / header.playResX * 100, 0, 100), y: clamp(y / header.playResY * 100, 0, 100) };
        }
        continue;
      }
      if (/^r$/iu.test(value)) {
        current = { color: base.color, bold: base.bold, italic: base.italic, marginL: base.marginL, marginR: base.marginR, marginV: base.marginV };
        continue;
      }
      if (/^r\s+.+$/iu.test(value) || (/^r.+$/iu.test(value) && header.styles.has(value.slice(1).trim().toLowerCase()))) {
        const targetStyle = header.styles.get(value.slice(1).trim().toLowerCase()) ?? base;
        current = { color: targetStyle.color, bold: targetStyle.bold, italic: targetStyle.italic, marginL: targetStyle.marginL, marginR: targetStyle.marginR, marginV: targetStyle.marginV };
      }
    }
    cursor = (match.index ?? cursor) + match[0].length;
  }
  append(text.slice(cursor));
  plain = plain.trim();
  if (!plain) return { text: "", runs: [] as typeof runs };
  while (runs.length > 0) {
    runs[0].text = runs[0].text.replace(/^\s+/u, "");
    if (runs[0].text.length === 0) runs.shift();
    else break;
  }
  while (runs.length > 0) {
    const last = runs[runs.length - 1];
    last.text = last.text.replace(/\s+$/u, "");
    if (last.text.length === 0) runs.pop();
    else break;
  }
  return { text: plain, runs, style: current, alignment, position };
}

function assColor(value?: string) {
  const match = value?.match(/&H([0-9a-f]{6,8})/iu);
  if (!match) return undefined;
  const digits = match[1].padStart(8, "0");
  const alpha = 255 - parseInt(digits.slice(0, 2), 16);
  const blue = parseInt(digits.slice(-6, -4), 16);
  const green = parseInt(digits.slice(-4, -2), 16);
  const red = parseInt(digits.slice(-2), 16);
  return `rgba(${red}, ${green}, ${blue}, ${(alpha / 255).toFixed(3)})`;
}
function applyAlpha(color: string | undefined, value: string) {
  const hex = value.match(/&H([0-9a-f]{1,2})/iu)?.[1];
  if (!hex) return color;
  const parsed = parseInt(hex, 16);
  if (Number.isNaN(parsed)) return color;
  const alpha = ((255 - parsed) / 255).toFixed(3);
  return color
    ? color.replace(/,\s*[^,)]+\)$/u, `, ${alpha})`)
    : `rgba(255, 255, 255, ${alpha})`;
}
function assBoolean(value?: string) { return value === "1" ? true : value === "0" ? false : undefined; }
function positiveNumber(value: string) { const number = Number(value); return Number.isFinite(number) && number > 0 ? number : null; }
function boundedInteger(value: string | undefined, min: number, max: number) { const number = Number(value); return Number.isInteger(number) && number >= min && number <= max ? number : undefined; }
