-- Normalize person_credits into compact integer-keyed tables so repeated item UUIDs,
-- provider/person identity strings, and 12 mostly-empty per-person profile columns are stored
-- once per distinct actor instead of duplicated across every episode/movie credit row.

CREATE TABLE IF NOT EXISTS person_credit_items (
    item_seq INTEGER PRIMARY KEY AUTOINCREMENT,
    item_id TEXT NOT NULL UNIQUE REFERENCES media_items(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS person_credit_actors (
    actor_seq INTEGER PRIMARY KEY AUTOINCREMENT,
    person_type TEXT NOT NULL,
    provider TEXT NOT NULL DEFAULT '',
    person_id TEXT NOT NULL,
    lux_person_id TEXT,
    person_name TEXT NOT NULL,
    biography TEXT,
    birthday TEXT,
    deathday TEXT,
    known_for_department TEXT,
    place_of_birth TEXT,
    provider_ids_json TEXT,
    genres_json TEXT,
    tags_json TEXT,
    production_locations_json TEXT,
    premiere_date TEXT,
    production_year INTEGER,
    taglines_json TEXT,
    UNIQUE (person_type, provider, person_id)
);

CREATE INDEX IF NOT EXISTS idx_person_credit_actors_lux_person
    ON person_credit_actors(lux_person_id, person_type)
    WHERE lux_person_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_person_credit_actors_person_id
    ON person_credit_actors(person_type, person_id);

CREATE INDEX IF NOT EXISTS idx_person_credit_actors_provider_person
    ON person_credit_actors(provider, person_id);

CREATE INDEX IF NOT EXISTS idx_person_credit_actors_name
    ON person_credit_actors(person_type, person_name);

CREATE TABLE IF NOT EXISTS person_credit_links (
    item_seq INTEGER NOT NULL REFERENCES person_credit_items(item_seq) ON DELETE CASCADE,
    actor_seq INTEGER NOT NULL REFERENCES person_credit_actors(actor_seq) ON DELETE CASCADE,
    role TEXT NOT NULL DEFAULT '',
    sort_order INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (item_seq, actor_seq, role)
);

CREATE INDEX IF NOT EXISTS idx_person_credit_links_actor
    ON person_credit_links(actor_seq, item_seq);
