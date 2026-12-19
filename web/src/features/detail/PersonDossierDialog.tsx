import { X } from "lucide-react";
import { Fragment, useEffect, type RefObject } from "react";
import type { PersonDetail } from "../../lib/api/types";

export function PersonDossierDialog({
  dialogRef,
  detail,
  locations,
  providerIds,
  genres,
  tags,
  taglines,
  biographyText,
}: {
  dialogRef: RefObject<HTMLDialogElement | null>;
  detail: PersonDetail;
  locations: string[];
  providerIds: Array<[string, string]>;
  genres: string[];
  tags: string[];
  taglines: string[];
  biographyText: string;
}) {
  useEffect(() => {
    const dialog = dialogRef.current;
    if (!dialog || "closedBy" in HTMLDialogElement.prototype) return;
    let pressedOutside = false;
    const outside = (event: PointerEvent) => {
      const rect = dialog.getBoundingClientRect();
      return (
        event.clientX < rect.left
        || event.clientX > rect.right
        || event.clientY < rect.top
        || event.clientY > rect.bottom
      );
    };
    const onDown = (event: PointerEvent) => {
      pressedOutside = outside(event);
    };
    const onUp = (event: PointerEvent) => {
      if (pressedOutside && outside(event)) dialog.close();
    };
    dialog.addEventListener("pointerdown", onDown);
    dialog.addEventListener("pointerup", onUp);
    return () => {
      dialog.removeEventListener("pointerdown", onDown);
      dialog.removeEventListener("pointerup", onUp);
    };
  }, [dialogRef, detail.id]);

  return (
    <dialog
      ref={dialogRef}
      className="lux-person-dossier-dialog"
      {...({ closedby: "any" } as Record<string, string>)}
      aria-labelledby="person-dossier-title"
    >
      <div className="lux-person-dossier-head">
        <div>
          <h2 id="person-dossier-title">{detail.name} · 完整档案</h2>
          <p className="lux-person-dossier-sub">资料来源与详细元数据</p>
        </div>
        <form method="dialog">
          <button type="submit" className="lux-person-dossier-close" aria-label="关闭弹窗" autoFocus>
            <X size={17} />
          </button>
        </form>
      </div>
      <div className="lux-person-dossier-body">
        <dl className="lux-person-facts">
          {detail.birthday ? <div><dt>出生日期</dt><dd>{detail.birthday}</dd></div> : null}
          {detail.deathday ? <div><dt>去世日期</dt><dd>{detail.deathday}</dd></div> : null}
          {detail.knownForDepartment ? <div><dt>职业领域</dt><dd>{detail.knownForDepartment}</dd></div> : null}
          {detail.placeOfBirth ? <div><dt>出生地</dt><dd>{detail.placeOfBirth}</dd></div> : null}
          {detail.premiereDate ? <div><dt>首次记录日期</dt><dd>{detail.premiereDate}</dd></div> : null}
          {detail.productionYear ? <div><dt>年份</dt><dd>{detail.productionYear}</dd></div> : null}
          {locations.length > 0 ? <div><dt>地区</dt><dd>{locations.join("、")}</dd></div> : null}
        </dl>
        {providerIds.length > 0 ? (
          <section className="lux-person-metadata-group" aria-labelledby="person-provider-heading">
            <h3 id="person-provider-heading">资料来源</h3>
            <dl className="lux-person-metadata-list">
              {providerIds.map(([provider, id]) => <div key={`${provider}-${id}`}><dt>{provider}</dt><dd>{id}</dd></div>)}
            </dl>
          </section>
        ) : null}
        {genres.length > 0 ? <MetadataGroup heading="类型" values={genres} /> : null}
        {tags.length > 0 ? <MetadataGroup heading="标签" values={tags} /> : null}
        {taglines.length > 0 ? <MetadataGroup heading="标语" values={taglines} /> : null}
        <section className="lux-person-dossier-bio" aria-label="完整简介">
          <h3>简介</h3>
          <RichText text={biographyText} />
        </section>
      </div>
    </dialog>
  );
}

export function PersonLoadingSkeleton() {
  return (
    <article className="lux-person-detail-page lux-person-skeleton" aria-busy="true" aria-label="正在加载人物详情">
      <div className="lux-detail-skel lux-detail-skel-pill" />
      <div className="lux-person-hero">
        <div className="lux-detail-skel lux-person-skel-portrait" />
        <div className="lux-detail-skel-copy">
          <div className="lux-detail-skel lux-detail-skel-title" />
          <div className="lux-detail-skel lux-detail-skel-meta" />
          <div className="lux-detail-skel lux-detail-skel-overview" />
        </div>
      </div>
      <div className="lux-person-works">
        <div className="lux-detail-skel lux-detail-skel-heading" />
        <PersonWorksSkeleton />
      </div>
    </article>
  );
}

export function PersonWorksSkeleton() {
  return (
    <div className="lux-poster-grid lux-person-works-grid lux-person-works-skeleton" aria-busy="true" aria-label="正在加载参演作品">
      {Array.from({ length: 6 }, (_, index) => (
        <div key={index} className="lux-detail-skel-card">
          <div className="lux-detail-skel lux-detail-skel-card-art" />
          <div className="lux-detail-skel lux-detail-skel-card-line" />
          <div className="lux-detail-skel lux-detail-skel-card-sub" />
        </div>
      ))}
    </div>
  );
}

function MetadataGroup({ heading, values }: { heading: string; values: string[] }) {
  return (
    <section className="lux-person-metadata-group" aria-label={heading}>
      <h3>{heading}</h3>
      <ul className="lux-person-metadata-values">
        {values.map((value, index) => <li key={`${value}-${index}`}>{value}</li>)}
      </ul>
    </section>
  );
}

export function RichText({ text, clamped = false }: { text: string; clamped?: boolean }) {
  const normalized = text.replace(/&lt;br\s*\/?&gt;/gi, "<br>");
  const lines = normalized.split(/<br\s*\/?>/gi);
  return (
    <p className={clamped ? "is-clamped" : undefined}>
      {lines.map((line, index) => <Fragment key={`${line}-${index}`}>{index > 0 ? <br /> : null}{line}</Fragment>)}
    </p>
  );
}
