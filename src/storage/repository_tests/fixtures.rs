use super::super::*;
use super::*;

#[derive(Debug)]
pub(in super::super) enum TestDbError {
    Io(std::io::Error),
    AddrParse(std::net::AddrParseError),
    Storage(StorageError),
}

impl_display_error! {
    TestDbError {
        Self::Io(error) => delegate(error);
        Self::AddrParse(error) => delegate(error);
        Self::Storage(error) => delegate(error);
    }
    from {
        std::io::Error => Io,
        std::net::AddrParseError => AddrParse,
        StorageError => Storage,
    }
}

pub(in super::super) struct TestDb {
    pub(in super::super) temp_dir: tempfile::TempDir,
    pub(in super::super) config: Config,
    pub(in super::super) database: Database,
}

impl TestDb {
    pub(in super::super) async fn open() -> Result<Self, TestDbError> {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        Ok(Self {
            temp_dir,
            config,
            database,
        })
    }

    pub(in super::super) async fn open_expect() -> Self {
        Self::open().await.expect("test database")
    }
}

pub(in super::super) async fn open_test_db() -> Result<(tempfile::TempDir, Database), TestDbError> {
    let fixture = TestDb::open().await?;
    Ok((fixture.temp_dir, fixture.database))
}

pub(in super::super) async fn open_test_db_expect() -> (tempfile::TempDir, Database) {
    let fixture = TestDb::open_expect().await;
    (fixture.temp_dir, fixture.database)
}

pub(in super::super) async fn seed_library(
    pool: &AnyPool,
    id: &str,
    name: &str,
    kind: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES (?, ?, ?)")
        .bind(id)
        .bind(name)
        .bind(kind)
        .execute(pool)
        .await?;
    Ok(())
}

pub(in super::super) async fn seed_user(
    pool: &AnyPool,
    id: &str,
    username: &str,
    display_name: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO users (id, username_normalized, display_name, password_hash)
         VALUES (?, ?, ?, 'test-hash')",
    )
    .bind(id)
    .bind(username)
    .bind(display_name)
    .execute(pool)
    .await?;
    Ok(())
}

pub(in super::super) async fn seed_fs_entry(
    pool: &AnyPool,
    id: &str,
    library_root_id: &str,
    relative_path: &str,
    size: i64,
    modified_at: i64,
    generation: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO filesystem_entries (
             id, library_root_id, relative_path, entry_kind, size, modified_at, last_seen_generation
         ) VALUES (?, ?, ?, 'FILE', ?, ?, ?)",
    )
    .bind(id)
    .bind(library_root_id)
    .bind(relative_path)
    .bind(size)
    .bind(modified_at)
    .bind(generation)
    .execute(pool)
    .await?;
    Ok(())
}

pub(in super::super) async fn seed_media_source(
    pool: &AnyPool,
    id: &str,
    item_id: &str,
    source_kind: &str,
    filesystem_entry_id: Option<&str>,
    is_default: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id, is_default)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(item_id)
    .bind(source_kind)
    .bind(filesystem_entry_id)
    .bind(i64::from(is_default))
    .execute(pool)
    .await?;
    Ok(())
}

pub(in super::super) struct ItemSeed<'a> {
    id: &'a str,
    library_id: &'a str,
    item_type: &'a str,
    title: &'a str,
    sort_title: Option<&'a str>,
    identification_status: &'a str,
    has_available_source: bool,
    added_at: Option<i64>,
    removed_at: Option<i64>,
    parent_id: Option<&'a str>,
    series_id: Option<&'a str>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    runtime_ticks: Option<i64>,
    rating: Option<f64>,
}

impl<'a> ItemSeed<'a> {
    pub(in super::super) fn new(
        id: &'a str,
        library_id: &'a str,
        item_type: &'a str,
        title: &'a str,
    ) -> Self {
        Self {
            id,
            library_id,
            item_type,
            title,
            sort_title: None,
            identification_status: "LOCAL_CONFIRMED",
            has_available_source: false,
            added_at: None,
            removed_at: None,
            parent_id: None,
            series_id: None,
            season_number: None,
            episode_number: None,
            runtime_ticks: None,
            rating: None,
        }
    }

    pub(in super::super) fn movie(id: &'a str, library_id: &'a str, title: &'a str) -> Self {
        Self::new(id, library_id, "MOVIE", title)
    }

    pub(in super::super) fn sort_title(mut self, sort_title: &'a str) -> Self {
        self.sort_title = Some(sort_title);
        self
    }

    pub(in super::super) fn status(mut self, identification_status: &'a str) -> Self {
        self.identification_status = identification_status;
        self
    }

    pub(in super::super) fn available(mut self) -> Self {
        self.has_available_source = true;
        self
    }

    pub(in super::super) fn added_at(mut self, added_at: i64) -> Self {
        self.added_at = Some(added_at);
        self
    }

    pub(in super::super) fn removed_at(mut self, removed_at: Option<i64>) -> Self {
        self.removed_at = removed_at;
        self
    }

    pub(in super::super) fn parent(mut self, parent_id: &'a str) -> Self {
        self.parent_id = Some(parent_id);
        self
    }

    pub(in super::super) fn series(mut self, series_id: &'a str) -> Self {
        self.series_id = Some(series_id);
        self
    }

    pub(in super::super) fn season(mut self, season: i64) -> Self {
        self.season_number = Some(season);
        self
    }

    pub(in super::super) fn episode_numbers(mut self, season: i64, episode: i64) -> Self {
        self.season_number = Some(season);
        self.episode_number = Some(episode);
        self
    }

    pub(in super::super) fn runtime_ticks(mut self, runtime_ticks: i64) -> Self {
        self.runtime_ticks = Some(runtime_ticks);
        self
    }

    pub(in super::super) fn rating(mut self, rating: f64) -> Self {
        self.rating = Some(rating);
        self
    }

    pub(in super::super) async fn insert(self, pool: &AnyPool) -> Result<(), sqlx::Error> {
        let fallback_sort = self.title.to_lowercase();
        let sort_title = self.sort_title.unwrap_or(&fallback_sort);
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, parent_id, series_id, season_number, episode_number,
                 title, sort_title, runtime_ticks, rating, identification_status,
                 has_available_source, added_at, removed_at
             ) VALUES (
                 ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
                 CASE WHEN ? = 1 THEN ? ELSE NULL END,
                 ?, ?, COALESCE(?, unixepoch()), ?
             )",
        )
        .bind(self.id)
        .bind(self.library_id)
        .bind(self.item_type)
        .bind(self.parent_id)
        .bind(self.series_id)
        .bind(self.season_number)
        .bind(self.episode_number)
        .bind(self.title)
        .bind(sort_title)
        .bind(self.runtime_ticks)
        .bind(i64::from(self.rating.is_some()))
        .bind(self.rating.unwrap_or_default())
        .bind(self.identification_status)
        .bind(i64::from(self.has_available_source))
        .bind(self.added_at)
        .bind(self.removed_at)
        .execute(pool)
        .await?;
        Ok(())
    }
}
