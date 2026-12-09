//! The `--until` expiry on a day with a clock change. The time zone is process-wide, so this is
//! the only test in its binary: it sets `TZ` before anything reads a local time.

use cort::handoff::until_expiry_ns;

const HOUR_NS: i128 = 3_600_000_000_000;

/// 2026-03-08 is the US spring-forward day: 23 hours long in America/New_York. The expiry of
/// `until = 2026-03-08` is the next local midnight, 2026-03-09 00:00 EDT = 04:00Z, which is 23 h
/// after the day's start (05:00Z), not 24 h.
#[test]
fn expiry_is_the_next_local_midnight_on_a_dst_day() {
    if !std::path::Path::new("/usr/share/zoneinfo/America/New_York").exists() {
        eprintln!("SKIP: no tz database on this machine");
        return;
    }
    std::env::set_var("TZ", "America/New_York");
    let start_utc: i128 = 1_772_946_000 * 1_000_000_000; // 2026-03-08T05:00:00Z, local midnight (EST)
    let expiry = until_expiry_ns("2026-03-08").unwrap();
    assert_eq!(expiry, start_utc + 23 * HOUR_NS);
    // The fall-back day is 25 hours: 2026-11-01 starts 04:00Z (EDT), ends 2026-11-02 00:00 EST = 05:00Z.
    let fall_start: i128 = 1_793_505_600 * 1_000_000_000; // 2026-11-01T04:00:00Z
    assert_eq!(
        until_expiry_ns("2026-11-01").unwrap(),
        fall_start + 25 * HOUR_NS
    );
    // Month and year rollover come from the calendar.
    assert!(until_expiry_ns("2026-12-31").unwrap() > until_expiry_ns("2026-12-30").unwrap());
    assert!(until_expiry_ns("2026-02-28").unwrap() > until_expiry_ns("2026-02-27").unwrap());
}
