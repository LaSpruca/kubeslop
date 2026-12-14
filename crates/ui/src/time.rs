use web_time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

pub fn now() -> i64 {
    now_ms() / 1000
}

/// How long ago, in the largest unit that still says something.
pub fn age(since: i64) -> String {
    duration((now() - since).max(0))
}

pub fn duration(seconds: i64) -> String {
    match seconds {
        0..120 => format!("{seconds}s"),
        120..7200 => format!("{}m", seconds / 60),
        7200..172_800 => format!("{}h", seconds / 3600),
        172_800..63_072_000 => format!("{}d", seconds / 86_400),
        _ => format!("{}y", seconds / 31_536_000),
    }
}

/// Local wall-clock time.
pub fn format(seconds: i64, pattern: &str) -> String {
    jiff::Timestamp::from_second(seconds)
        .map(|time| {
            time.to_zoned(jiff::tz::TimeZone::system())
                .strftime(pattern)
                .to_string()
        })
        .unwrap_or_default()
}

pub fn utc_offset(seconds: i64) -> i64 {
    jiff::Timestamp::from_second(seconds)
        .map(|time| i64::from(jiff::tz::TimeZone::system().to_offset(time).seconds()))
        .unwrap_or_default()
}
