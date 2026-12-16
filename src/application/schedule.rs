pub use lux_plugin_protocol::cron::{CronParseError, validate_cron};
use time::OffsetDateTime;

pub const DEFAULT_RECONCILIATION_SCHEDULE: &str = "0 3 * * 0";
pub const DEFAULT_METADATA_SCHEDULE: &str = "0 4 * * 0";
pub const DEFAULT_STRM_MEDIA_INFO_SCHEDULE: &str = "0 3 * * *";
pub const STRM_MEDIA_INFO_TASK_TYPE: &str = "STRM_MEDIA_INFO";
pub const DEFAULT_DANMAKU_MATCH_SCHEDULE: &str = "0 6 * * *";
pub const DANMAKU_MATCH_TASK_TYPE: &str = "DANMAKU_MATCH";
pub const DEFAULT_CHAPTER_DETECTION_SCHEDULE: &str = "0 4 * * 0";
pub const DEFAULT_ONLINE_CHAPTER_DETECTION_SCHEDULE: &str = "0 5 * * *";
pub const CHAPTER_DETECTION_TASK_TYPE: &str = "CHAPTER_DETECTION";
/// Weekly by default: a run re-reads every item, because nothing records when an item was last
/// synced yet, so a daily schedule would re-query the whole library every day.
pub const DEFAULT_RATINGS_SYNC_SCHEDULE: &str = "0 4 * * 0";
pub const RATINGS_SYNC_TASK_TYPE: &str = "RATINGS_SYNC";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CronSchedule(lux_plugin_protocol::cron::CronSchedule);

pub fn parse_cron(value: &str) -> Result<CronSchedule, CronParseError> {
    lux_plugin_protocol::cron::parse_cron(value).map(CronSchedule)
}

impl CronSchedule {
    pub fn matches(&self, now: OffsetDateTime) -> bool {
        self.0.matches_parts(
            now.minute(),
            now.hour(),
            now.day(),
            now.month() as u8,
            now.weekday().number_days_from_sunday(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{CronParseError, parse_cron, validate_cron};
    use time::{Date, Month, OffsetDateTime, Time};

    fn utc_datetime(hour: u8, day: u8) -> OffsetDateTime {
        Date::from_calendar_date(2026, Month::August, day)
            .expect("valid test date")
            .with_time(Time::from_hms(hour, 0, 0).expect("valid test time"))
            .assume_utc()
    }

    #[test]
    fn parses_five_field_cron_and_matches_utc_time() {
        let schedule = parse_cron("0 3 * * *").expect("valid cron");
        assert!(schedule.matches(utc_datetime(3, 10)));
        assert!(!schedule.matches(utc_datetime(4, 10)));
    }

    #[test]
    fn supports_lists_ranges_steps_and_sunday_seven() {
        let schedule = parse_cron("*/15 2,4 1-10 1,8 0,7").expect("valid cron");
        assert!(schedule.matches(utc_datetime(2, 2)));
        assert!(schedule.matches(utc_datetime(4, 9)));
        assert!(!schedule.matches(utc_datetime(3, 2)));
    }

    #[test]
    fn restricted_day_of_month_and_week_use_cron_or_semantics() {
        let schedule = parse_cron("0 3 10 * 1").expect("valid cron");
        assert!(schedule.matches(utc_datetime(3, 10)));
        assert!(schedule.matches(utc_datetime(3, 17)));
    }

    #[test]
    fn rejects_non_cron_values() {
        for value in ["", "0 3 * *", "60 3 * * *", "0 3 * * 8", "*/0 * * * *"] {
            assert!(validate_cron(value).is_err(), "{value}");
        }
        assert_eq!(
            validate_cron("interval:5m"),
            Err(CronParseError::FieldCount)
        );
    }

    #[test]
    fn accepts_seven_in_non_weekday_fields() {
        assert!(validate_cron("0 7 7 7 *").is_ok());
    }
}
