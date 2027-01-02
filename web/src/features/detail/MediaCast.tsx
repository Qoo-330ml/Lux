import type { MediaActor } from "../../lib/api/types";
import { HorizontalScrollRail } from "../../components/layout/HorizontalScrollRail";
import { Link } from "react-router-dom";

const CAST_AVATAR_MAX_WIDTH = 240;

function castAvatarUrl(url: string) {
  if (!url || /[?&]maxWidth=/i.test(url)) return url;
  return `${url}${url.includes("?") ? "&" : "?"}maxWidth=${CAST_AVATAR_MAX_WIDTH}`;
}

function actorInitials(name: string) {
  const trimmed = name.trim();
  if (!trimmed) return "?";
  if (/[\u4e00-\u9fff]/.test(trimmed)) return trimmed.slice(0, 1);
  const parts = trimmed.split(/\s+/).filter(Boolean);
  return parts.length >= 2 ? `${parts[0][0]}${parts[1][0]}`.toUpperCase() : trimmed.slice(0, 2).toUpperCase();
}

export function MediaCast({ actors }: { actors: MediaActor[] }) {
  if (actors.length === 0) return null;

  return (
    <section className="lux-media-cast" aria-labelledby="media-cast-heading">
      <div className="lux-media-cast-heading">
        <div className="lux-heading-lead">
          <h2 id="media-cast-heading">演职人员</h2>
        </div>
        <span>{actors.length} 位</span>
      </div>
      <HorizontalScrollRail className="lux-media-cast-rail" ariaLabel="演员列表">
        <ul className="lux-media-cast-list" role="list">
          {actors.map((actor, index) => (
            <li className="lux-media-cast-card" key={actor.id}>
              <Link className="lux-media-cast-link" to={`/people/${encodeURIComponent(actor.id)}`} aria-label={`查看${actor.name}的人物详情`}>
                <div className="lux-media-cast-avatar" data-tone={index % 6}>
                  {actor.imageUrl ? (
                    <img src={castAvatarUrl(actor.imageUrl)} alt={`${actor.name} 头像`} loading="lazy" decoding="async" />
                  ) : (
                    <span className="lux-media-cast-initials" aria-hidden="true">{actorInitials(actor.name)}</span>
                  )}
                </div>
                <strong title={actor.name}>{actor.name}</strong>
                {actor.character ? <span title={actor.character}>饰 {actor.character}</span> : null}
              </Link>
            </li>
          ))}
        </ul>
      </HorizontalScrollRail>
    </section>
  );
}
