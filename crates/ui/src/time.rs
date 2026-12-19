use std::time::Duration;

use gpui::{App, Context, Task};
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

/// Redraws a view while it shows ages, so they keep counting: every second while the newest
/// thing shown is under two minutes old, as those ages count seconds, and otherwise every 15
/// seconds. `newest` gives when the newest thing the view shows was created. Keep the task.
pub fn keep_ages_current<V: 'static>(
    cx: &mut Context<V>,
    newest: impl Fn(&V, &App) -> Option<i64> + 'static,
) -> Task<()> {
    cx.spawn(async move |this, cx| {
        loop {
            let Ok(newest) = this.read_with(cx, |view, cx| newest(view, cx)) else {
                return;
            };
            let wait = match newest {
                Some(created) if now() - created < 120 => Duration::from_secs(1),
                _ => Duration::from_secs(15),
            };
            cx.background_executor().timer(wait).await;
            if this.update(cx, |_, cx| cx.notify()).is_err() {
                return;
            }
        }
    })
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
