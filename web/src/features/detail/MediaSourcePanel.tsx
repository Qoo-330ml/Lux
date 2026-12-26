import { createContext, memo, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import type { MediaItem, MediaSource, MediaStream } from "../../lib/api/types";
import { LuxSelect } from "../../components/ui";
import {
  defaultStreamIndex,
  selectedVersionSourceId,
  streamsOfType,
  supportsAudioTrackSelection,
  versionSelectableSources,
  sourceLabel,
  streamLabel,
} from "./media-source";

type SourceSelection = {
  sources: MediaSource[];
  source?: MediaSource;
  selectedAudioStreamIndex?: string;
  selectedSubtitleStreamIndex?: string;
  onSelect: (id: string) => void;
  onAudioSelect: (index: string) => void;
  onSubtitleSelect: (index: string) => void;
};
const SourceContext = createContext<SourceSelection | undefined>(undefined);
const emptySources: MediaSource[] = [];

export function MediaSourceProvider({ item, requestedSourceId, children }: { item: MediaItem; requestedSourceId?: string; children: ReactNode }) {
  const [selectedSourceId, setSelectedSourceId] = useState(requestedSourceId);
  const sources = item.mediaSources ?? emptySources;
  const source = sources.find((entry) => entry.id === selectedSourceId)
    ?? sources.find((entry) => entry.id === requestedSourceId)
    ?? sources.find((entry) => entry.isDefault)
    ?? sources[0];
  const [selectedAudioStreamIndex, setSelectedAudioStreamIndex] = useState(() => defaultStreamIndex(source, "AUDIO"));
  const [selectedSubtitleStreamIndex, setSelectedSubtitleStreamIndex] = useState(() => defaultStreamIndex(source, "SUBTITLE"));
  const prevSourceIdRef = useRef(source?.id);
  useEffect(() => { setSelectedSourceId(requestedSourceId); }, [requestedSourceId]);
  useEffect(() => {
    const sourceChanged = prevSourceIdRef.current !== source?.id;
    prevSourceIdRef.current = source?.id;
    const audioStreams = streamsOfType(source, "AUDIO");
    const subtitleStreams = streamsOfType(source, "SUBTITLE");
    setSelectedAudioStreamIndex((current) => {
      if (sourceChanged || !current || !audioStreams.some((stream) => String(stream.index) === current)) {
        return defaultStreamIndex(source, "AUDIO");
      }
      return current;
    });
    setSelectedSubtitleStreamIndex((current) => {
      if (sourceChanged || !current || !subtitleStreams.some((stream) => String(stream.index) === current)) {
        return defaultStreamIndex(source, "SUBTITLE");
      }
      return current;
    });
  }, [source?.id, source?.streams]);
  const value = useMemo(() => ({
    sources, source, selectedAudioStreamIndex, selectedSubtitleStreamIndex,
    onSelect: setSelectedSourceId, onAudioSelect: setSelectedAudioStreamIndex, onSubtitleSelect: setSelectedSubtitleStreamIndex,
  }), [sources, source, selectedAudioStreamIndex, selectedSubtitleStreamIndex]);
  return <SourceContext value={value}>{children}</SourceContext>;
}

export function useOptionalMediaSource() {
  return useContext(SourceContext);
}

export function useMediaSource() {
  const value = useContext(SourceContext);
  if (!value) throw new Error("Media source selection requires MediaSourceProvider");
  return value;
}

export const MediaSourcePanel = memo(function MediaSourcePanel() {
  const selection = useMediaSource();
  const { sources, source } = selection;
  const versionSources = versionSelectableSources(sources);
  const hasAudioSelector = supportsAudioTrackSelection(source) && streamsOfType(source, "AUDIO").length > 0;
  if (versionSources.length <= 1 && !hasAudioSelector && !streamsOfType(source, "SUBTITLE").length) return null;
  return <MediaSourceSelector {...selection} selectedSourceId={source?.id} />;
});

function MediaSourceSelector({
  sources,
  selectedSourceId,
  selectedAudioStreamIndex,
  selectedSubtitleStreamIndex,
  onSelect,
  onAudioSelect,
  onSubtitleSelect,
}: {
  sources: MediaSource[];
  selectedSourceId?: string;
  selectedAudioStreamIndex?: string;
  selectedSubtitleStreamIndex?: string;
  onSelect: (sourceId: string) => void;
  onAudioSelect: (streamIndex: string) => void;
  onSubtitleSelect: (streamIndex: string) => void;
}) {
  const selectedSource = sources.find((source) => source.id === selectedSourceId) ?? sources[0];
  const audioStreams = supportsAudioTrackSelection(selectedSource) ? streamsOfType(selectedSource, "AUDIO") : [];
  const subtitleStreams = streamsOfType(selectedSource, "SUBTITLE");
  const versionSources = versionSelectableSources(sources);
  if (versionSources.length <= 1 && !audioStreams.length && !subtitleStreams.length) return null;
  const activeVersionId = selectedVersionSourceId(sources, selectedSource, versionSources);
  const options = versionSources.map((source, index) => ({
    value: source.id,
    label: (
      <span className="lux-source-option-content">
        <span className="lux-source-option-label">{sourceLabel(source, index)}</span>
        <span className="lux-source-option-detail">{source.editionName || source.container || "DIRECT PLAY"}</span>
      </span>
    ),
  }));

  return (
    <section
      className="lux-source-selector"
      aria-labelledby={versionSources.length > 1 ? "media-source-heading" : undefined}
      aria-label={versionSources.length > 1 ? undefined : "播放轨道选择"}
    >
      <div className="lux-source-controls">
        {versionSources.length > 1 ? <div className="lux-track-selector lux-source-control">
          <div className="lux-section-heading">
            <h2 id="media-source-heading">选择版本</h2>
            <span>{versionSources.length} 个版本</span>
          </div>
          <div className="lux-source-select lux-track-select">
            <LuxSelect
              value={activeVersionId}
              options={options}
              menuClassName="lux-track-select-menu"
              onChange={onSelect}
              aria-labelledby="media-source-heading"
            />
          </div>
        </div> : null}
        {audioStreams.length ? (
          <MediaTrackSelector
            type="AUDIO"
            streams={audioStreams}
            selectedStreamIndex={selectedAudioStreamIndex}
            onSelect={onAudioSelect}
          />
        ) : null}
        {subtitleStreams.length ? (
          <MediaTrackSelector
            type="SUBTITLE"
            streams={subtitleStreams}
            selectedStreamIndex={selectedSubtitleStreamIndex}
            onSelect={onSubtitleSelect}
          />
        ) : null}
      </div>
    </section>
  );
}

function MediaTrackSelector({
  type,
  streams,
  selectedStreamIndex,
  onSelect,
}: {
  type: "AUDIO" | "SUBTITLE";
  streams: MediaStream[];
  selectedStreamIndex?: string;
  onSelect: (streamIndex: string) => void;
}) {
  const label = type === "AUDIO" ? "音频" : "字幕";
  const headingId = `media-${type.toLowerCase()}-heading`;
  const options = streams.map((stream, index) => ({
    value: String(stream.index),
    label: streamLabel(stream, label, index),
  }));
  return (
    <div className="lux-track-selector lux-source-control" data-track-selector={type.toLowerCase()}>
      <div className="lux-section-heading">
        <h2 id={headingId}>选择{label}</h2>
        <span>{streams.length} 条{label}轨</span>
      </div>
      <div className="lux-track-select">
        <LuxSelect
          id={`media-${type.toLowerCase()}-select`}
          value={selectedStreamIndex ?? String(streams[0]?.index ?? "")}
          options={options}
          menuClassName="lux-track-select-menu"
          disabled={streams.length <= 1}
          onChange={onSelect}
          aria-labelledby={headingId}
        />
      </div>
    </div>
  );
}
