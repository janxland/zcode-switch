//! 周末福利「定时领取」节拍器：按北京时间（UTC+8，与系统时区无关）在官方发福利
//! 批次时刻（21:00 / 00:00）向主窗口发 `claim-schedule` 事件，由前端执行刷新 + 领取。
//!
//! 放在 Rust 线程而不是前端 `setTimeout`：窗口隐藏/最小化到托盘时 WKWebView 会节流定时器，
//! 整点齐射容易错过「先到先得」的窗口。这里每秒检查一次，成本可忽略。

use chrono::{DateTime, FixedOffset, Timelike, Utc};
use serde_json::json;
use std::time::Duration;
use tauri::{AppHandle, Emitter};

/// 官方批次时刻（北京时间，当日分钟数）：UTC 13:00 → 北京 21:00；UTC 16:00 → 北京次日 00:00。
const SLOT_MINUTES: [u32; 2] = [21 * 60, 0];

/// 批次后的重试窗口时长（秒）。
const WINDOW_SECS: i64 = 12 * 60;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SlotTick {
    /// 批次唯一标识，如 `2026-12-31T21:00`（北京时间），前端按它做幂等去重
    pub slot: String,
    pub offset_secs: i64,
}

fn beijing_tz() -> FixedOffset {
    FixedOffset::east_opt(8 * 3600).expect("valid utf+8 offset")
}

/// 给定北京时间，落在某个批次后的重试窗口内则返回该批次 tick。
///
/// 节拍：窗口前 12 秒每秒一次（不错过开抢瞬间），之后每 15 秒一次（等待服务端放量）。
pub(crate) fn tick_for(beijing: DateTime<FixedOffset>) -> Option<SlotTick> {
    let minute_of_day = beijing.hour() * 60 + beijing.minute();
    let date = beijing.date_naive();
    let mut best: Option<SlotTick> = None;
    for slot_min in SLOT_MINUTES {
        if minute_of_day < slot_min {
            continue;
        }
        let offset_secs = i64::from(minute_of_day - slot_min) * 60 + i64::from(beijing.second());
        if offset_secs >= WINDOW_SECS {
            continue;
        }
        if offset_secs > 12 && offset_secs % 15 != 0 {
            continue;
        }
        let slot = format!(
            "{}T{:02}:{:02}",
            date.format("%Y-%m-%d"),
            slot_min / 60,
            slot_min % 60
        );
        let tick = SlotTick { slot, offset_secs };
        if best.as_ref().map_or(true, |cur| tick.offset_secs < cur.offset_secs) {
            best = Some(tick);
        }
    }
    best
}

pub(crate) fn start(app: AppHandle) {
    std::thread::spawn(move || {
        let tz = beijing_tz();
        loop {
            let now = Utc::now().with_timezone(&tz);
            if let Some(tick) = tick_for(now) {
                if tick.offset_secs == 0 {
                    crate::flowlog::log("claim", "schedule-tick", &format!("slot={}", tick.slot));
                }
                let _ = app.emit_to(
                    "main",
                    "claim-schedule",
                    json!({
                        "slot": tick.slot,
                        "offsetSecs": tick.offset_secs,
                        "beijingTime": now.format("%Y-%m-%d %H:%M:%S").to_string(),
                    }),
                );
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn bj(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<FixedOffset> {
        beijing_tz()
            .with_ymd_and_hms(y, mo, d, h, mi, s)
            .single()
            .unwrap()
    }

    #[test]
    fn fires_every_second_right_after_slot_then_every_15s() {
        let t0 = tick_for(bj(2026, 12, 31, 21, 0, 0)).unwrap();
        assert_eq!(t0.slot, "2026-12-31T21:00");
        assert_eq!(t0.offset_secs, 0);
        assert!(tick_for(bj(2026, 12, 31, 21, 0, 7)).is_some());
        assert!(tick_for(bj(2026, 12, 31, 21, 0, 20)).is_none());
        let t15 = tick_for(bj(2026, 12, 31, 21, 0, 15)).unwrap();
        assert_eq!(t15.offset_secs, 15);
        let later = tick_for(bj(2026, 12, 31, 21, 5, 0)).unwrap();
        assert_eq!(later.offset_secs, 300);
    }

    #[test]
    fn midnight_slot_uses_next_day_key() {
        let t = tick_for(bj(2027, 1, 1, 0, 0, 0)).unwrap();
        assert_eq!(t.slot, "2027-01-01T00:00");
        let t = tick_for(bj(2027, 1, 1, 0, 0, 30)).unwrap();
        assert_eq!(t.offset_secs, 30);
    }

    #[test]
    fn quiet_outside_window() {
        assert!(tick_for(bj(2026, 12, 31, 20, 59, 59)).is_none());
        assert!(tick_for(bj(2026, 12, 31, 12, 0, 0)).is_none());
        assert!(tick_for(bj(2026, 12, 31, 21, 12, 1)).is_none());
    }
}
