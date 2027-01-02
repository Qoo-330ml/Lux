//! Built-in 28 PT site catalog, domain/mirror matching, keepalive/check-in policies,
//! and YAML hot-override loader (aligned with Go `pkg/vfsplugin/ptcatalog/catalog.go`
//! and `sources/pt/site_config.go`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use hexgate_core::{HexError, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};

pub const AUTH_COOKIE: &str = "cookie";
pub const AUTH_API_KEY: &str = "apikey";

pub const DRIVER_NEXUSPHP: &str = "nexusphp";
pub const DRIVER_MTEAM_API: &str = "mteam_api";
pub const DRIVER_TORZNAB: &str = "torznab";
pub const DRIVER_CUSTOM_SCRIPT: &str = "custom_script";

pub const KEEPALIVE_MODE_WEB_VISIT: &str = "web_visit";
pub const KEEPALIVE_MODE_MANUAL_ONLY: &str = "manual_only";

fn re_valid_site_id() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9_-]*$").unwrap())
}

/// Optional daily attendance/check-in configuration for a PT site.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CheckinConfig {
    #[serde(default)]
    pub supported: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub method: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub body: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub risk_note: String,
}

/// HTML parsing heuristics for NexusPHP-family sites.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Selectors {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub table_class: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title_link_hint: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub download_hint: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub free_classes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub half_classes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hr_classes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hr_text_hints: Vec<String>,
}

/// Site-specific HTTP request to acknowledge mandatory announcements.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AnnouncementConfirm {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub method: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub body: BTreeMap<String, String>,
}

/// Declarative PT site preset (mirrors Go `ptcatalog.SitePreset`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SitePreset {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub driver: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub auth_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub timezone: String,
    #[serde(default)]
    pub min_interval_sec: f64,
    #[serde(default)]
    pub hr_seed_hours: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub search_path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub search_param: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub search_area_key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub imdb_area_val: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub douban_area_val: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title_area_val: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_query: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub download_path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rss_path: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rss_query: BTreeMap<String, String>,
    #[serde(default)]
    pub auto_rss_disabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub announcement_confirm: Option<AnnouncementConfirm>,
    #[serde(default)]
    pub inactivity_days: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub keepalive_mode: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub keepalive_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkin: Option<CheckinConfig>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub categories: BTreeMap<String, Vec<i32>>,
    #[serde(default)]
    pub selectors: Selectors,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auth_hints: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
    #[serde(skip_deserializing, default, skip_serializing_if = "String::is_empty")]
    pub source: String,
}

/// Default NexusPHP table heuristics.
pub fn default_nexusphp_selectors() -> Selectors {
    Selectors {
        table_class: "torrents".into(),
        title_link_hint: "details.php".into(),
        download_hint: "download.php".into(),
        free_classes: vec![
            "pro_free".into(),
            "pro_free2up".into(),
            "free".into(),
            "2xfree".into(),
        ],
        half_classes: vec![
            "pro_50pctdown".into(),
            "pro_50pctdown2up".into(),
            "50%".into(),
            "halfdown".into(),
        ],
        hr_classes: vec![
            "hitandrun".into(),
            "hit_run".into(),
            "hr".into(),
            "h_r".into(),
        ],
        hr_text_hints: vec!["h&r".into(), "hit and run".into(), "hit&run".into()],
    }
}

/// Common NexusPHP login redirect/page hints.
pub fn default_nexusphp_auth_hints() -> Vec<String> {
    vec![
        "login.php".into(),
        "takelogin.php".into(),
        "请先登录".into(),
        "not logged in".into(),
    ]
}

/// Build a standard NexusPHP site preset.
pub fn default_nexusphp_preset(id: &str) -> SitePreset {
    let norm = id.trim().to_ascii_lowercase();
    let id_final = if norm.is_empty() {
        DRIVER_NEXUSPHP.to_owned()
    } else {
        norm
    };
    SitePreset {
        id: id_final.clone(),
        name: id_final,
        driver: DRIVER_NEXUSPHP.into(),
        auth_type: AUTH_COOKIE.into(),
        timezone: "Asia/Shanghai".into(),
        min_interval_sec: 3.0,
        search_path: "/torrents.php".into(),
        search_param: "search".into(),
        search_area_key: "search_area".into(),
        title_area_val: "0".into(),
        imdb_area_val: "4".into(),
        douban_area_val: "5".into(),
        download_path: "/download.php?id=%s".into(),
        rss_path: "/torrentrss.php".into(),
        inactivity_days: 60,
        keepalive_mode: KEEPALIVE_MODE_WEB_VISIT.into(),
        keepalive_path: "/index.php".into(),
        checkin: Some(CheckinConfig {
            supported: true,
            method: "GET".into(),
            path: "/attendance.php".into(),
            body: BTreeMap::new(),
            risk_note:
                "标准 NexusPHP 签到默认关闭；开启后每日最多请求一次，遇验证码或风控立即中止不重试"
                    .into(),
        }),
        selectors: default_nexusphp_selectors(),
        auth_hints: default_nexusphp_auth_hints(),
        source: "custom".into(),
        ..Default::default()
    }
}

impl SitePreset {
    pub fn effective_auth_type(&self) -> &'static str {
        match self.auth_type.trim().to_ascii_lowercase().as_str() {
            AUTH_API_KEY => AUTH_API_KEY,
            AUTH_COOKIE => AUTH_COOKIE,
            _ => {
                if self.driver.trim().eq_ignore_ascii_case(DRIVER_MTEAM_API) {
                    AUTH_API_KEY
                } else {
                    AUTH_COOKIE
                }
            }
        }
    }

    pub fn supports_cookie(&self) -> bool {
        self.effective_auth_type() == AUTH_COOKIE
    }

    /// API-Key / M-Team sites are strictly forced to `manual_only` to prevent anti-bot bans.
    pub fn effective_keepalive_mode(&self) -> &'static str {
        if !self.supports_cookie() || self.driver.trim().eq_ignore_ascii_case(DRIVER_MTEAM_API) {
            return KEEPALIVE_MODE_MANUAL_ONLY;
        }
        match self.keepalive_mode.trim().to_ascii_lowercase().as_str() {
            KEEPALIVE_MODE_MANUAL_ONLY => KEEPALIVE_MODE_MANUAL_ONLY,
            _ => KEEPALIVE_MODE_WEB_VISIT,
        }
    }

    pub fn effective_keepalive_path(&self) -> String {
        let p = self.keepalive_path.trim();
        if p.is_empty() {
            "/index.php".into()
        } else if p.starts_with('/') {
            p.to_owned()
        } else {
            format!("/{p}")
        }
    }

    pub fn effective_inactivity_days(&self) -> i32 {
        if self.inactivity_days > 0 {
            return self.inactivity_days;
        }
        if self.driver.trim().eq_ignore_ascii_case(DRIVER_MTEAM_API)
            || self.id.trim().eq_ignore_ascii_case("mteam")
        {
            40
        } else {
            60
        }
    }

    pub fn supports_checkin(&self) -> bool {
        if self.effective_keepalive_mode() == KEEPALIVE_MODE_MANUAL_ONLY {
            return false;
        }
        self.checkin.as_ref().is_some_and(|c| c.supported)
    }

    pub fn effective_domains(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut add = |raw: &str| {
            let h = normalize_host(raw);
            if !h.is_empty() && seen.insert(h.clone()) {
                out.push(h);
            }
        };
        add(&self.base_url);
        for d in &self.domains {
            add(d);
        }
        out
    }

    /// Fill default NexusPHP / M-Team fields when omitted and enforce `manual_only` guardrails.
    pub fn normalize(&mut self) {
        self.id = self.id.trim().to_ascii_lowercase();
        self.driver = self.driver.trim().to_ascii_lowercase();
        if self.driver.is_empty() {
            if self.id == "mteam" || self.id == "m-team" {
                self.driver = DRIVER_MTEAM_API.into();
            } else {
                self.driver = DRIVER_NEXUSPHP.into();
            }
        }
        if self.name.is_empty() {
            self.name = self.id.clone();
        }
        if self.auth_type.is_empty() {
            self.auth_type = self.effective_auth_type().into();
        }
        if self.timezone.is_empty() {
            self.timezone = "Asia/Shanghai".into();
        }
        if self.min_interval_sec <= 0.0 {
            self.min_interval_sec = if self.driver == DRIVER_MTEAM_API {
                1.5
            } else {
                3.0
            };
        }
        self.base_url = self.base_url.trim().trim_end_matches('/').to_owned();
        self.api_url = self.api_url.trim().trim_end_matches('/').to_owned();
        self.domains = self.effective_domains();
        self.keepalive_mode = self.effective_keepalive_mode().into();
        if self.inactivity_days <= 0 {
            self.inactivity_days = self.effective_inactivity_days();
        }
        if self.keepalive_mode == KEEPALIVE_MODE_WEB_VISIT {
            self.keepalive_path = self.effective_keepalive_path();
        }
        if let Some(ck) = &mut self.checkin {
            if self.keepalive_mode == KEEPALIVE_MODE_MANUAL_ONLY {
                ck.supported = false;
            }
            if ck.supported {
                if ck.method.trim().is_empty() {
                    ck.method = "GET".into();
                } else {
                    ck.method = ck.method.trim().to_ascii_uppercase();
                }
                let p = ck.path.trim();
                if p.is_empty() {
                    ck.path = "/attendance.php".into();
                } else if !p.starts_with('/') {
                    ck.path = format!("/{p}");
                } else {
                    ck.path = p.to_owned();
                }
            }
        }

        if self.driver == DRIVER_NEXUSPHP {
            let def = default_nexusphp_preset(&self.id);
            if self.search_path.is_empty() {
                self.search_path = def.search_path;
            }
            if self.search_param.is_empty() {
                self.search_param = def.search_param;
            }
            if self.search_area_key.is_empty() {
                self.search_area_key = def.search_area_key;
            }
            if self.title_area_val.is_empty() {
                self.title_area_val = def.title_area_val;
            }
            if self.imdb_area_val.is_empty() {
                self.imdb_area_val = def.imdb_area_val;
            }
            if self.douban_area_val.is_empty() {
                self.douban_area_val = def.douban_area_val;
            }
            if self.download_path.is_empty() {
                self.download_path = def.download_path;
            }
            if self.rss_path.is_empty() {
                self.rss_path = def.rss_path;
            }
            if self.selectors.table_class.is_empty() {
                self.selectors.table_class = def.selectors.table_class;
            }
            if self.selectors.title_link_hint.is_empty() {
                self.selectors.title_link_hint = def.selectors.title_link_hint;
            }
            if self.selectors.download_hint.is_empty() {
                self.selectors.download_hint = def.selectors.download_hint;
            }
            if self.selectors.free_classes.is_empty() {
                self.selectors.free_classes = def.selectors.free_classes;
            }
            if self.selectors.half_classes.is_empty() {
                self.selectors.half_classes = def.selectors.half_classes;
            }
            if self.selectors.hr_classes.is_empty() {
                self.selectors.hr_classes = def.selectors.hr_classes;
            }
            if self.selectors.hr_text_hints.is_empty() {
                self.selectors.hr_text_hints = def.selectors.hr_text_hints;
            }
            if self.auth_hints.is_empty() {
                self.auth_hints = def.auth_hints;
            }
        }
    }
}

/// Extract a clean lowercase hostname (without port or leading/trailing dots) from a URL or host.
pub fn normalize_host(raw: &str) -> String {
    let mut s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return String::new();
    }
    if s.contains("://") {
        if let Ok(u) = reqwest::Url::parse(&s)
            && let Some(h) = u.host_str()
        {
            s = h.trim().to_ascii_lowercase();
        }
    } else {
        if let Some((before_slash, _)) = s.split_once('/') {
            s = before_slash.to_owned();
        }
        if let Some((before_colon, _)) = s.rsplit_once(':') {
            s = before_colon.to_owned();
        }
    }
    s.trim_matches('.').to_owned()
}

/// Check whether `candidate_host` (cookie domain or tab host) matches `site_host`.
pub fn host_matches(site_host: &str, candidate_host: &str) -> bool {
    let sh = normalize_host(site_host);
    let ch = normalize_host(candidate_host);
    if sh.is_empty() || ch.is_empty() {
        return false;
    }
    if sh == ch {
        return true;
    }
    if sh.ends_with(&format!(".{ch}")) {
        return true;
    }
    sh.strip_prefix("www.").unwrap_or(&sh) == ch.strip_prefix("www.").unwrap_or(&ch)
}

pub fn cookie_domain_matches_site(site_host: &str, cookie_domain: &str) -> bool {
    host_matches(site_host, cookie_domain)
}

fn nexus_site(
    id: &str,
    name: &str,
    base_url: &str,
    domains: &[&str],
    hr_hours: i32,
    notes: &str,
) -> SitePreset {
    let mut p = default_nexusphp_preset(id);
    p.name = name.into();
    p.base_url = base_url.into();
    p.domains = domains.iter().map(|s| (*s).to_owned()).collect();
    p.hr_seed_hours = hr_hours;
    p.notes = notes.into();
    p.source = "builtin".into();
    let mut cats = BTreeMap::new();
    cats.insert("movie".into(), vec![401]);
    cats.insert("tv".into(), vec![402, 403]);
    cats.insert("documentary".into(), vec![404]);
    cats.insert("anime".into(), vec![405]);
    p.categories = cats;
    p.normalize();
    p
}

fn build_builtin_catalog() -> Vec<SitePreset> {
    let mut mteam = SitePreset {
        id: "mteam".into(),
        name: "M-Team (馒头)".into(),
        driver: DRIVER_MTEAM_API.into(),
        auth_type: AUTH_API_KEY.into(),
        base_url: "https://kp.m-team.cc".into(),
        api_url: "https://api.m-team.cc".into(),
        domains: vec![
            "kp.m-team.cc".into(),
            "tp.m-team.cc".into(),
            "zp.m-team.cc".into(),
            "xp.m-team.cc".into(),
            "m-team.cc".into(),
        ],
        timezone: "Asia/Shanghai".into(),
        min_interval_sec: 1.5,
        inactivity_days: 40,
        keepalive_mode: KEEPALIVE_MODE_MANUAL_ONLY.into(),
        checkin: Some(CheckinConfig {
            supported: false,
            risk_note: "M-Team 使用官方 x-api-key 且严禁第三方脚本调用保活/签到接口（未封存连续 40 天不登录删号），请按倒计时提醒定期使用浏览器手动登录网页".into(),
            ..Default::default()
        }),
        notes: "使用官方 API，请在站点控制台 → 实验室申请 x-api-key".into(),
        source: "builtin".into(),
        categories: BTreeMap::from([
            ("movie".into(), vec![401, 419, 420, 421, 439]),
            ("tv".into(), vec![402, 403, 435, 438, 407]),
            ("documentary".into(), vec![404]),
            ("anime".into(), vec![405]),
        ]),
        ..Default::default()
    };
    mteam.normalize();

    let mut hdsky = nexus_site(
        "hdsky",
        "HDSky (天空)",
        "https://hdsky.me",
        &["hdsky.me"],
        0,
        "NexusPHP 标准站，支持 Cookie / Passkey",
    );
    hdsky.inactivity_days = 45;
    hdsky.checkin = Some(CheckinConfig {
        supported: false,
        risk_note:
            "HDSky 签到含图形验证码且对自动签到脚本严格管控，建议仅开启低频网页保活并定期手动登录"
                .into(),
        ..Default::default()
    });
    hdsky.categories = BTreeMap::from([
        ("movie".into(), vec![401, 410]),
        (
            "tv".into(),
            vec![402, 403, 407, 411, 412, 413, 414, 415, 416],
        ),
        ("documentary".into(), vec![404]),
        ("anime".into(), vec![405]),
    ]);

    let mut chdbits = nexus_site(
        "chdbits",
        "CHDBits (彩虹岛)",
        "https://ptchdbits.co",
        &["ptchdbits.co", "chdbits.co", "chdbits.xyz"],
        0,
        "NexusPHP 站，支持常见备用域名匹配",
    );
    chdbits.checkin = Some(CheckinConfig {
        supported: false,
        risk_note:
            "CHDBits 无标准免验证码 attendance.php 签到，建议仅开启低频网页保活与定期人工浏览"
                .into(),
        ..Default::default()
    });

    let mut audiences = nexus_site(
        "audiences",
        "Audiences (观众)",
        "https://audiences.me",
        &["audiences.me"],
        72,
        "NexusPHP 站，含 H&R 考核规则",
    );
    audiences.checkin = Some(CheckinConfig {
        supported: false,
        risk_note:
            "Audiences 官方已取消签到功能且强调真实网页活跃，建议仅开启低频网页保活并定期手动登录"
                .into(),
        ..Default::default()
    });

    let ourbits = nexus_site(
        "ourbits",
        "OurBits (我堡)",
        "https://ourbits.club",
        &["ourbits.club"],
        0,
        "NexusPHP 站",
    );
    let hdhome = nexus_site(
        "hdhome",
        "HDHome (家园)",
        "https://hdhome.org",
        &["hdhome.org", "www.hdhome.org"],
        0,
        "NexusPHP 站",
    );

    let mut ssd = nexus_site(
        "ssd",
        "SpringSunday (不可说)",
        "https://springsunday.net",
        &["springsunday.net"],
        0,
        "CMCT / SpringSunday，NexusPHP 架构",
    );
    ssd.checkin = Some(CheckinConfig {
        supported: false,
        risk_note: "SpringSunday 为答题式签到，不支持标准自动签到，建议仅开启低频网页保活".into(),
        ..Default::default()
    });

    let mut pter = nexus_site(
        "pter",
        "PTerClub (猫站)",
        "https://pterclub.net",
        &["pterclub.net", "pterclub.com"],
        0,
        "NexusPHP 站",
    );
    pter.announcement_confirm = Some(AnnouncementConfirm {
        method: "POST".into(),
        path: "/index.php".into(),
        body: BTreeMap::from([("do".into(), "confirm-news".into())]),
    });
    pter.checkin = Some(CheckinConfig {
        supported: true,
        method: "GET".into(),
        path: "/attendance-ajax.php".into(),
        body: BTreeMap::new(),
        risk_note: "猫站支持 AJAX 签到（默认关闭）；若遇验证码或风控拦截将自动中止并提醒".into(),
    });

    let mut keepfrds = nexus_site(
        "keepfrds",
        "KEEPFRDS (朋友)",
        "https://pt.keepfrds.com",
        &["pt.keepfrds.com"],
        0,
        "NexusPHP 站",
    );
    keepfrds.checkin = Some(CheckinConfig {
        supported: false,
        risk_note: "KEEPFRDS 无标准 attendance.php 签到，建议仅开启低频网页保活与定期人工登录"
            .into(),
        ..Default::default()
    });

    let hhanclub = nexus_site(
        "hhanclub",
        "HHanClub (憨憨)",
        "https://hhanclub.net",
        &["hhanclub.net", "hhanclub.top"],
        72,
        "NexusPHP 站，部分种子含 H&R",
    );
    let ubits = nexus_site(
        "ubits",
        "UBits (你堡)",
        "https://ubits.club",
        &["ubits.club"],
        0,
        "NexusPHP 站",
    );
    let hddolby = nexus_site(
        "hddolby",
        "HDDolby (杜比)",
        "https://www.hddolby.com",
        &["www.hddolby.com", "hddolby.com"],
        0,
        "NexusPHP 站",
    );
    let hdfans = nexus_site(
        "hdfans",
        "HDFans (红豆饭)",
        "https://hdfans.org",
        &["hdfans.org"],
        0,
        "NexusPHP 站",
    );
    let hdtime = nexus_site(
        "hdtime",
        "HDTime",
        "https://hdtime.org",
        &["hdtime.org"],
        0,
        "NexusPHP 站",
    );
    let hdarea = nexus_site(
        "hdarea",
        "HDArea (好大)",
        "https://hdarea.club",
        &["hdarea.club", "www.hdarea.co"],
        0,
        "NexusPHP 站",
    );
    let hdvideo = nexus_site(
        "hdvideo",
        "HDVideo",
        "https://hdvideo.one",
        &["hdvideo.one"],
        0,
        "NexusPHP 站",
    );
    let pthome = nexus_site(
        "pthome",
        "PTHome (铂金家)",
        "https://pthome.net",
        &["pthome.net", "www.pthome.net"],
        0,
        "NexusPHP 站",
    );
    let pttime = nexus_site(
        "pttime",
        "PTTime (时间)",
        "https://www.pttime.org",
        &["www.pttime.org", "pttime.org"],
        0,
        "NexusPHP 站",
    );
    let piggo = nexus_site(
        "piggo",
        "PigGo (猪猪)",
        "https://piggo.me",
        &["piggo.me"],
        0,
        "NexusPHP 站",
    );
    let agsvpt = nexus_site(
        "agsvpt",
        "AGSVPT (末日)",
        "https://www.agsvpt.com",
        &["www.agsvpt.com", "agsvpt.com", "pt.agsvpt.cn"],
        0,
        "NexusPHP 站",
    );
    let soulvoice = nexus_site(
        "soulvoice",
        "SoulVoice (聆音)",
        "https://pt.soulvoice.club",
        &["pt.soulvoice.club"],
        0,
        "NexusPHP 站",
    );
    let nicept = nexus_site(
        "nicept",
        "NicePT (老师)",
        "https://www.nicept.net",
        &["www.nicept.net", "nicept.net"],
        0,
        "NexusPHP 站",
    );
    let tjupt = nexus_site(
        "tjupt",
        "TJUPT (北洋园)",
        "https://tjupt.org",
        &["tjupt.org", "www.tjupt.org"],
        0,
        "高校 NexusPHP 站",
    );
    let hares = nexus_site(
        "hares",
        "HaresClub (白兔)",
        "https://club.hares.top",
        &["club.hares.top"],
        0,
        "NexusPHP 站",
    );
    let zmpt = nexus_site(
        "zmpt",
        "ZMPt (织梦)",
        "https://zmpt.cc",
        &["zmpt.cc"],
        0,
        "NexusPHP 站",
    );
    let carpt = nexus_site(
        "carpt",
        "CarPT (车库)",
        "https://carpt.net",
        &["carpt.net"],
        0,
        "NexusPHP 站",
    );
    let redleaves = nexus_site(
        "redleaves",
        "RedLeaves (红叶)",
        "https://leaves.red",
        &["leaves.red"],
        0,
        "NexusPHP 站",
    );

    let mut ttg = nexus_site(
        "ttg",
        "TTG (听听歌)",
        "https://totheglory.im",
        &["totheglory.im"],
        72,
        "类 NexusPHP 站，使用 browse.php",
    );
    ttg.search_path = "/browse.php".into();
    ttg.search_param = "search_field".into();
    ttg.search_area_key = String::new();
    ttg.selectors.table_class = "torrent_table".into();
    ttg.selectors.title_link_hint = "/t/".into();
    ttg.selectors.download_hint = "/dl/".into();
    ttg.auto_rss_disabled = true;
    ttg.keepalive_path = "/my.php".into();
    ttg.checkin = Some(CheckinConfig {
        supported: false,
        risk_note: "TTG 采用动态令牌签名签到，不支持标准 attendance.php，建议仅开启低频网页保活与定期人工登录".into(),
        ..Default::default()
    });

    vec![
        mteam, hdsky, chdbits, audiences, ourbits, hdhome, ssd, pter, keepfrds, hhanclub, ubits,
        hddolby, hdfans, hdtime, hdarea, hdvideo, pthome, pttime, piggo, agsvpt, soulvoice, nicept,
        tjupt, hares, zmpt, carpt, redleaves, ttg,
    ]
}

fn builtin_catalog_ref() -> &'static [SitePreset] {
    static CAT: OnceLock<Vec<SitePreset>> = OnceLock::new();
    CAT.get_or_init(build_builtin_catalog)
}

/// Return deep copies of all 28 built-in PT site presets.
pub fn builtin_presets() -> Vec<SitePreset> {
    builtin_catalog_ref().to_vec()
}

/// Look up a built-in site preset by ID (case-insensitive, supports `"m-team"` alias).
pub fn find_builtin_by_id(id: &str) -> Option<SitePreset> {
    let mut norm = id.trim().to_ascii_lowercase();
    if norm == "m-team" {
        norm = "mteam".into();
    }
    builtin_catalog_ref().iter().find(|p| p.id == norm).cloned()
}

/// Find the first preset whose `base_url` or `domains` matches `host_or_url`.
pub fn match_preset_by_host(list: &[SitePreset], host_or_url: &str) -> Option<SitePreset> {
    let target = normalize_host(host_or_url);
    if target.is_empty() {
        return None;
    }
    for p in list {
        for dom in p.effective_domains() {
            if host_matches(&dom, &target) {
                return Some(p.clone());
            }
        }
    }
    None
}

/// Sort presets with built-in popular sites first and custom sites alphabetically.
pub fn sort_presets(list: &mut [SitePreset]) {
    let rank: HashMap<&str, usize> = builtin_catalog_ref()
        .iter()
        .enumerate()
        .map(|(i, p)| (p.id.as_str(), i))
        .collect();
    list.sort_by(
        |a, b| match (rank.get(a.id.as_str()), rank.get(b.id.as_str())) {
            (Some(ra), Some(rb)) => ra.cmp(rb),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.id.cmp(&b.id),
        },
    );
}

fn site_config_dirs(state_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(sd) = state_dir
        && !sd.as_os_str().is_empty()
    {
        dirs.push(sd.join("site-configs"));
    }
    dirs.push(PathBuf::from("data").join("site-configs"));
    dirs
}

/// Seed `_template.yaml` into the primary writable `site-configs` directory if absent.
pub fn ensure_site_config_template(state_dir: Option<&Path>) {
    let dirs = site_config_dirs(state_dir);
    let Some(target) = dirs.first() else {
        return;
    };
    if std::fs::create_dir_all(target).is_err() {
        return;
    }
    let tpl = target.join("_template.yaml");
    if !tpl.exists() {
        let _ = std::fs::write(&tpl, template_yaml());
    }
}

/// Merge YAML overlay onto a base `SitePreset` (preserving unspecified defaults from `base`).
fn merge_yaml_into_preset(base: &SitePreset, raw_yaml: &str) -> Result<SitePreset> {
    let mut base_val = serde_yaml_ng::to_value(base)
        .map_err(|e| HexError::Parse(format!("serialize base preset: {e}")))?;
    let overlay: serde_yaml_ng::Value = serde_yaml_ng::from_str(raw_yaml)
        .map_err(|e| HexError::Parse(format!("parse site config yaml: {e}")))?;
    merge_yaml_values(&mut base_val, overlay);
    let mut merged: SitePreset = serde_yaml_ng::from_value(base_val)
        .map_err(|e| HexError::Parse(format!("decode merged site config: {e}")))?;
    merged.source = "custom".into();
    Ok(merged)
}

fn merge_yaml_values(dst: &mut serde_yaml_ng::Value, src: serde_yaml_ng::Value) {
    match (dst, src) {
        (serde_yaml_ng::Value::Mapping(dm), serde_yaml_ng::Value::Mapping(sm)) => {
            for (k, v) in sm {
                if let Some(existing) = dm.get_mut(&k) {
                    merge_yaml_values(existing, v);
                } else {
                    dm.insert(k, v);
                }
            }
        }
        (dst_slot, src_val) => {
            if !src_val.is_null() {
                *dst_slot = src_val;
            }
        }
    }
}

/// Load a PT site preset by ID with optional YAML hot-override from `<state_dir>/site-configs/<id>.yaml`,
/// `data/site-configs/<id>.yaml`, and inline YAML.
pub fn load_site_config(
    site_id: &str,
    driver_override: Option<&str>,
    state_dir: Option<&Path>,
    inline_yaml: Option<&str>,
) -> Result<SitePreset> {
    let id = site_id.trim().to_ascii_lowercase();
    let drv = driver_override.unwrap_or("").trim().to_ascii_lowercase();
    if !id.is_empty() && !re_valid_site_id().is_match(&id) {
        return Err(HexError::InvalidInput(format!(
            "无效的站点标识 {site_id:?}（仅允许字母、数字、下划线和短横线）"
        )));
    }

    let mut cfg = if let Some(preset) = find_builtin_by_id(&id) {
        preset
    } else if drv == DRIVER_MTEAM_API || (drv.is_empty() && (id == "mteam" || id == "m-team")) {
        let mut p = find_builtin_by_id("mteam").unwrap_or_default();
        if !id.is_empty() {
            p.id = id.clone();
        }
        p
    } else {
        default_nexusphp_preset(&id)
    };

    if !id.is_empty() {
        'outer: for dir in site_config_dirs(state_dir) {
            for ext in ["yaml", "yml"] {
                let path = dir.join(format!("{id}.{ext}"));
                if let Ok(raw) = std::fs::read_to_string(&path) {
                    cfg = merge_yaml_into_preset(&cfg, &raw)?;
                    break 'outer;
                }
            }
        }
    }

    if let Some(inline) = inline_yaml
        && !inline.trim().is_empty()
    {
        cfg = merge_yaml_into_preset(&cfg, inline)?;
    }

    if !drv.is_empty() {
        cfg.driver = drv;
    }
    if cfg.id.is_empty() {
        cfg.id = if !id.is_empty() {
            id
        } else {
            cfg.driver.clone()
        };
    }
    cfg.normalize();
    Ok(cfg)
}

/// List all PT site presets merging the 28 built-in presets with custom YAML hot-overrides.
pub fn list_all_site_configs(state_dir: Option<&Path>) -> Vec<SitePreset> {
    let mut by_id: HashMap<String, SitePreset> = builtin_presets()
        .into_iter()
        .map(|p| (p.id.clone(), p))
        .collect();

    let dirs = site_config_dirs(state_dir);
    for dir in dirs.iter().rev() {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for ent in entries.flatten() {
            let path = ent.path();
            if path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if name.starts_with('_') {
                continue;
            }
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if ext != "yaml" && ext != "yml" {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let base_id = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let base = by_id
                .get(&base_id)
                .cloned()
                .unwrap_or_else(|| default_nexusphp_preset(&base_id));
            let Ok(mut cfg) = merge_yaml_into_preset(&base, &raw) else {
                continue;
            };
            if cfg.id.is_empty() {
                cfg.id = base_id;
            }
            cfg.id = cfg.id.trim().to_ascii_lowercase();
            if !re_valid_site_id().is_match(&cfg.id) {
                continue;
            }
            cfg.source = "custom".into();
            cfg.normalize();
            by_id.insert(cfg.id.clone(), cfg);
        }
    }

    let mut out: Vec<SitePreset> = by_id.into_values().collect();
    sort_presets(&mut out);
    out
}

/// Starter YAML template seeded into `data/site-configs/_template.yaml`.
pub fn template_yaml() -> &'static str {
    r#"# Hexgate 自定义 PT 站点配置模板
# 复制本文件并重命名为 <site_id>.yaml 放在 data/site-configs/ 目录下即可生效。
# 若 site_id 与内置预设相同，则会热覆盖内置配置；若为新 site_id，会自动出现在前端站点目录中。

id: example_pt
name: Example PT
driver: nexusphp              # 可选: nexusphp | mteam_api | torznab
auth_type: cookie             # 可选: cookie | apikey
base_url: https://example-pt.org
domains:
  - example-pt.org
  - www.example-pt.org
timezone: Asia/Shanghai
min_interval_sec: 3.0
hr_seed_hours: 0
inactivity_days: 60
keepalive_mode: web_visit     # 可选: web_visit | manual_only
keepalive_path: /index.php
search_path: /torrents.php
search_param: search
search_area_key: search_area
title_area_val: "0"
imdb_area_val: "4"
douban_area_val: "5"
download_path: /download.php?id=%s
rss_path: /torrentrss.php
"#
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contains_all_28_builtin_presets_with_safety_guardrails() {
        let presets = builtin_presets();
        assert_eq!(presets.len(), 28);

        let mteam = find_builtin_by_id("m-team").expect("m-team alias");
        assert_eq!(mteam.id, "mteam");
        assert_eq!(mteam.driver, DRIVER_MTEAM_API);
        assert_eq!(mteam.effective_keepalive_mode(), KEEPALIVE_MODE_MANUAL_ONLY);
        assert!(!mteam.supports_checkin());
        assert_eq!(mteam.effective_inactivity_days(), 40);

        let pter = find_builtin_by_id("pter").unwrap();
        assert!(pter.supports_checkin());
        assert_eq!(pter.checkin.as_ref().unwrap().path, "/attendance-ajax.php");
        assert!(pter.announcement_confirm.is_some());

        let ttg = find_builtin_by_id("ttg").unwrap();
        assert_eq!(ttg.search_path, "/browse.php");
        assert!(ttg.auto_rss_disabled);
        assert!(!ttg.supports_checkin());
    }

    #[test]
    fn matches_mirror_domains_and_cookie_subdomains() {
        let presets = builtin_presets();
        let m1 = match_preset_by_host(&presets, "https://tp.m-team.cc/detail/1").unwrap();
        assert_eq!(m1.id, "mteam");
        let m2 = match_preset_by_host(&presets, "chdbits.xyz").unwrap();
        assert_eq!(m2.id, "chdbits");
        let m3 = match_preset_by_host(&presets, "pt.agsvpt.cn").unwrap();
        assert_eq!(m3.id, "agsvpt");
        assert!(cookie_domain_matches_site("www.hdhome.org", ".hdhome.org"));
        assert!(cookie_domain_matches_site("hdhome.org", "www.hdhome.org"));
        assert!(!cookie_domain_matches_site("hdsky.me", "evilhdsky.me"));
    }

    #[test]
    fn supports_yaml_hot_override_on_disk() {
        let base =
            std::env::temp_dir().join(format!("hexgate_ptcatalog_test_{}", std::process::id()));
        let cfg_dir = base.join("site-configs");
        let _ = std::fs::create_dir_all(&cfg_dir);
        std::fs::write(
            cfg_dir.join("hdsky.yaml"),
            "base_url: https://mirror.hdsky.me\nmin_interval_sec: 5.0\n",
        )
        .unwrap();
        std::fs::write(
            cfg_dir.join("mycustom.yaml"),
            "name: My Custom PT\nbase_url: https://custom.pt.example\n",
        )
        .unwrap();

        let overridden = load_site_config("hdsky", None, Some(&base), None).unwrap();
        assert_eq!(overridden.base_url, "https://mirror.hdsky.me");
        assert_eq!(overridden.min_interval_sec, 5.0);
        assert_eq!(overridden.source, "custom");
        assert_eq!(overridden.inactivity_days, 45); // preserved from builtin

        let all = list_all_site_configs(Some(&base));
        assert_eq!(all.len(), 29);
        assert!(
            all.iter()
                .any(|s| s.id == "mycustom" && s.name == "My Custom PT")
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
