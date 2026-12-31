//! Reversible 128-bit decimal Emby IDs for virtual (un-ingested) external catalog items (ADR-058).
//!
//! Layout (MSB -> LSB):
//! - Bits 127..80 (48 bits): fixed magic `0x4C55_5856_0001` (`"LUXV"` + v1)
//! - Bits  79..76 ( 4 bits): `0xF` (UUID version nibble; impossible in RFC 4122 UUIDv4/UUIDv7)
//! - Bits  75..72 ( 4 bits): `VirtualItemKind` (`1=Movie`, `2=Series`, `3=Season`, `4=Episode`)
//! - Bits  71..64 ( 8 bits): `VirtualProvider` (`1=Tmdb`, `2=Douban`)
//! - Bits  63..32 (32 bits): `provider_id` (`u32`, e.g. TMDB ID)
//! - Bits  31..16 (16 bits): `season` (`u16`, 0 for Movie/Series or Specials when `kind=Season|Episode`)
//! - Bits  15..0  (16 bits): `episode` (`u16`, 0 for Movie/Series/Season, >=1 for Episode)

const VIRTUAL_ID_MAGIC_PREFIX: u64 = 0x4C55_5856_0001; // "LUXV" + v1 (48 bits)
const VIRTUAL_ID_VERSION_NIBBLE: u8 = 0xF;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum VirtualItemKind {
    Movie = 1,
    Series = 2,
    Season = 3,
    Episode = 4,
}

impl VirtualItemKind {
    fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Movie),
            2 => Some(Self::Series),
            3 => Some(Self::Season),
            4 => Some(Self::Episode),
            _ => None,
        }
    }

    pub const fn hexgate_kind(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Series | Self::Season | Self::Episode => "tv",
        }
    }

    pub const fn emby_type(self) -> &'static str {
        match self {
            Self::Movie => "Movie",
            Self::Series => "Series",
            Self::Season => "Season",
            Self::Episode => "Episode",
        }
    }

    pub const fn lux_item_type(self) -> &'static str {
        match self {
            Self::Movie => "MOVIE",
            Self::Series => "SERIES",
            Self::Season => "SEASON",
            Self::Episode => "EPISODE",
        }
    }

    pub const fn is_folder(self) -> bool {
        matches!(self, Self::Series | Self::Season)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum VirtualProvider {
    Tmdb = 1,
    Douban = 2,
}

impl VirtualProvider {
    fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Tmdb),
            2 => Some(Self::Douban),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VirtualItemId {
    pub kind: VirtualItemKind,
    pub provider: VirtualProvider,
    pub provider_id: u32,
    pub season: u16,
    pub episode: u16,
}

impl VirtualItemId {
    pub fn tmdb_movie(tmdb_id: i64) -> Option<Self> {
        let provider_id = u32::try_from(tmdb_id).ok().filter(|&v| v > 0)?;
        Some(Self {
            kind: VirtualItemKind::Movie,
            provider: VirtualProvider::Tmdb,
            provider_id,
            season: 0,
            episode: 0,
        })
    }

    pub fn tmdb_series(tmdb_id: i64) -> Option<Self> {
        let provider_id = u32::try_from(tmdb_id).ok().filter(|&v| v > 0)?;
        Some(Self {
            kind: VirtualItemKind::Series,
            provider: VirtualProvider::Tmdb,
            provider_id,
            season: 0,
            episode: 0,
        })
    }

    pub fn tmdb_season(tmdb_id: i64, season: i32) -> Option<Self> {
        let provider_id = u32::try_from(tmdb_id).ok().filter(|&v| v > 0)?;
        let season = u16::try_from(season).ok()?;
        Some(Self {
            kind: VirtualItemKind::Season,
            provider: VirtualProvider::Tmdb,
            provider_id,
            season,
            episode: 0,
        })
    }

    pub fn tmdb_episode(tmdb_id: i64, season: i32, episode: i32) -> Option<Self> {
        let provider_id = u32::try_from(tmdb_id).ok().filter(|&v| v > 0)?;
        let season = u16::try_from(season).ok()?;
        let episode = u16::try_from(episode).ok().filter(|&v| v > 0)?;
        Some(Self {
            kind: VirtualItemKind::Episode,
            provider: VirtualProvider::Tmdb,
            provider_id,
            season,
            episode,
        })
    }

    pub const fn tmdb_id(self) -> Option<i64> {
        match self.provider {
            VirtualProvider::Tmdb => Some(self.provider_id as i64),
            VirtualProvider::Douban => None,
        }
    }

    pub const fn series_parent(self) -> Option<Self> {
        match self.kind {
            VirtualItemKind::Season | VirtualItemKind::Episode => Some(Self {
                kind: VirtualItemKind::Series,
                provider: self.provider,
                provider_id: self.provider_id,
                season: 0,
                episode: 0,
            }),
            VirtualItemKind::Movie | VirtualItemKind::Series => None,
        }
    }

    pub const fn season_parent(self) -> Option<Self> {
        match self.kind {
            VirtualItemKind::Episode => Some(Self {
                kind: VirtualItemKind::Season,
                provider: self.provider,
                provider_id: self.provider_id,
                season: self.season,
                episode: 0,
            }),
            VirtualItemKind::Movie | VirtualItemKind::Series | VirtualItemKind::Season => None,
        }
    }

    pub const fn to_u128(self) -> u128 {
        ((VIRTUAL_ID_MAGIC_PREFIX as u128) << 80)
            | ((VIRTUAL_ID_VERSION_NIBBLE as u128) << 76)
            | ((self.kind as u8 as u128) << 72)
            | ((self.provider as u8 as u128) << 64)
            | ((self.provider_id as u128) << 32)
            | ((self.season as u128) << 16)
            | (self.episode as u128)
    }

    /// Serializes as a pure ASCII decimal `u128` matching Lux's Emby public ID shape.
    pub fn to_emby_id(self) -> String {
        self.to_u128().to_string()
    }

    pub fn from_u128(value: u128) -> Option<Self> {
        let prefix = (value >> 80) as u64;
        if prefix != VIRTUAL_ID_MAGIC_PREFIX {
            return None;
        }
        let version = ((value >> 76) & 0xF) as u8;
        if version != VIRTUAL_ID_VERSION_NIBBLE {
            return None;
        }
        let kind = VirtualItemKind::from_u8(((value >> 72) & 0xF) as u8)?;
        let provider = VirtualProvider::from_u8(((value >> 64) & 0xFF) as u8)?;
        let provider_id = ((value >> 32) & 0xFFFF_FFFF) as u32;
        if provider_id == 0 {
            return None;
        }
        let season = ((value >> 16) & 0xFFFF) as u16;
        let episode = (value & 0xFFFF) as u16;
        match kind {
            VirtualItemKind::Movie | VirtualItemKind::Series if season != 0 || episode != 0 => {
                return None;
            }
            VirtualItemKind::Season if episode != 0 => return None,
            VirtualItemKind::Episode if episode == 0 => return None,
            _ => {}
        }
        Some(Self {
            kind,
            provider,
            provider_id,
            season,
            episode,
        })
    }

    /// Parses an Emby wire identifier (decimal `u128` string) into a [`VirtualItemId`].
    /// Real Lux UUIDs and non-virtual numeric IDs cleanly return `None`.
    pub fn parse_emby_id(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let value = trimmed.parse::<u128>().ok()?;
        Self::from_u128(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn roundtrip_all_virtual_kinds_including_specials() {
        let cases = [
            VirtualItemId::tmdb_movie(550).unwrap(),
            VirtualItemId::tmdb_series(89275).unwrap(),
            VirtualItemId::tmdb_season(89275, 0).unwrap(),
            VirtualItemId::tmdb_season(89275, 2).unwrap(),
            VirtualItemId::tmdb_episode(89275, 0, 1).unwrap(),
            VirtualItemId::tmdb_episode(89275, 2, 36).unwrap(),
        ];
        for id in cases {
            let wire = id.to_emby_id();
            assert!(wire.bytes().all(|b| b.is_ascii_digit()));
            let decoded = VirtualItemId::parse_emby_id(&wire).unwrap();
            assert_eq!(decoded, id);
        }
        assert_eq!(
            VirtualItemId::tmdb_episode(89275, 2, 5)
                .unwrap()
                .season_parent(),
            VirtualItemId::tmdb_season(89275, 2)
        );
        assert_eq!(
            VirtualItemId::tmdb_episode(89275, 2, 5)
                .unwrap()
                .series_parent(),
            VirtualItemId::tmdb_series(89275)
        );
    }

    #[test]
    fn never_collides_with_real_lux_uuids() {
        for _ in 0..5_000 {
            let v4 = Uuid::new_v4().as_u128().to_string();
            let v7 = Uuid::now_v7().as_u128().to_string();
            assert!(VirtualItemId::parse_emby_id(&v4).is_none());
            assert!(VirtualItemId::parse_emby_id(&v7).is_none());
        }
        assert!(VirtualItemId::parse_emby_id("12345").is_none());
        assert!(VirtualItemId::parse_emby_id("not-a-number").is_none());
    }
}
