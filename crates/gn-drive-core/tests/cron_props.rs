//! The scheduler against a plain reference that walks the clock minute by
//! minute: the next run time, across both changes of summer time, and what a
//! runner fires when the clock jumps (sleep, a corrected clock).
//!
//! `GN_DRIVE_PROPTEST_CASES` sets the number of cases.

use chrono::{DateTime, Datelike, Duration, Local, TimeZone, Timelike, Utc};
use gn_drive_core::cron::{CronRunner, CronSchedule};
use proptest::prelude::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn cases(default: u32) -> ProptestConfig {
    let set = std::env::var("GN_DRIVE_PROPTEST_CASES").ok();
    ProptestConfig {
        cases: set.and_then(|v| v.parse().ok()).unwrap_or(default),
        ..ProptestConfig::default()
    }
}

/// The values a field allows, and how it is written.
#[derive(Debug, Clone)]
struct Set {
    text: String,
    values: Vec<u32>,
}

/// `*`, `*/n`, one value, a range or a list.
fn set(lo: u32, hi: u32) -> impl Strategy<Value = Set> {
    let all = move |step: u32| (lo..=hi).step_by(step as usize).collect::<Vec<_>>();
    prop_oneof![
        3 => Just(Set { text: "*".into(), values: all(1) }),
        1 => (2u32..20).prop_map(move |n| Set { text: format!("*/{n}"), values: all(n) }),
        2 => (lo..=hi).prop_map(|v| Set { text: v.to_string(), values: vec![v] }),
        1 => (lo..=hi, lo..=hi).prop_map(|(a, b)| {
            let (a, b) = (a.min(b), a.max(b));
            Set { text: format!("{a}-{b}"), values: (a..=b).collect() }
        }),
        1 => (lo..=hi, lo..=hi).prop_map(|(a, b)| Set {
            text: format!("{a},{b}"),
            values: vec![a, b],
        }),
    ]
}

#[derive(Debug, Clone)]
struct Expr {
    minute: Set,
    hour: Set,
    day: Set,
    weekday: Set,
}

impl Expr {
    fn text(&self) -> String {
        format!(
            "{} {} {} * {}",
            self.minute.text, self.hour.text, self.day.text, self.weekday.text
        )
    }

    fn matches(&self, t: &impl WallClock) -> bool {
        let day = self.day.values.contains(&t.day_of_month());
        let weekday = self.weekday.values.contains(&t.day_of_week());
        // Both chosen: either one is enough, as in every cron.
        let date = if self.day.text.starts_with('*') || self.weekday.text.starts_with('*') {
            day && weekday
        } else {
            day || weekday
        };
        date && self.hour.values.contains(&t.hours()) && self.minute.values.contains(&t.minutes())
    }
}

trait WallClock {
    fn day_of_month(&self) -> u32;
    fn day_of_week(&self) -> u32;
    fn hours(&self) -> u32;
    fn minutes(&self) -> u32;
}

impl<T: Datelike + Timelike> WallClock for T {
    fn day_of_month(&self) -> u32 {
        self.day()
    }
    fn day_of_week(&self) -> u32 {
        self.weekday().num_days_from_sunday()
    }
    fn hours(&self) -> u32 {
        self.hour()
    }
    fn minutes(&self) -> u32 {
        self.minute()
    }
}

fn expr() -> impl Strategy<Value = Expr> {
    (set(0, 59), set(0, 23), set(1, 31), set(0, 6)).prop_map(|(minute, hour, day, weekday)| Expr {
        minute,
        hour,
        day,
        weekday,
    })
}

/// The first whole minute after `from` at which a run is due. A schedule for
/// every hour follows real time, also through an hour the clock repeats; one
/// for chosen hours runs the first time only.
fn reference(e: &Expr, from: DateTime<Local>, limit: Duration) -> Option<DateTime<Local>> {
    let every_hour = e.hour.values.len() == 24;
    let mut t = from.with_timezone(&Utc).with_second(0)? + Duration::minutes(1);
    while t <= from.with_timezone(&Utc) + limit {
        let at = |t: DateTime<Utc>| t.with_timezone(&Local).naive_local();
        let local = t.with_timezone(&Local);
        // The clock read this before: half an hour or an hour ago.
        let again = [30, 60]
            .into_iter()
            .any(|m| at(t - Duration::minutes(m)) == at(t));
        // It has just jumped forward: the first time it left out is due now.
        let left_out = at(t - Duration::minutes(1)) + Duration::minutes(1);
        let jumped = left_out < at(t) && e.matches(&left_out);
        if (e.matches(&local) && (every_hour || !again)) || jumped {
            return Some(local);
        }
        t += Duration::minutes(1);
    }
    None
}

/// Run one test of this file again in a time zone that has summer time: the
/// zone of a process cannot be changed while it runs.
fn in_zones(test: &str, body: impl FnOnce()) {
    if std::env::var_os("GN_DRIVE_CRON_ZONE").is_some() {
        return body();
    }
    // Europe: the clock repeats 02:00–03:00. Lord Howe: it repeats half an hour.
    for zone in ["Europe/Berlin", "Australia/Lord_Howe"] {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env("GN_DRIVE_CRON_ZONE", zone)
            .env("TZ", zone)
            .status()
            .unwrap();
        assert!(status.success(), "{test} fails in {zone}");
    }
}

/// Instants around both changes of 2026, and ordinary ones.
fn instant() -> impl Strategy<Value = DateTime<Utc>> {
    let near = |y, m, d| Utc.with_ymd_and_hms(y, m, d, 1, 0, 0).unwrap();
    let points = vec![
        near(2026, 3, 29),
        near(2026, 10, 25),
        near(2026, 4, 4) + Duration::hours(14),
        near(2026, 10, 3) + Duration::hours(14),
        near(2026, 6, 15),
    ];
    (prop::sample::select(points), -10_800i64..10_800).prop_map(|(p, s)| p + Duration::seconds(s))
}

#[test]
fn the_next_run_is_the_next_minute_that_matches_across_summer_time() {
    in_zones(
        "the_next_run_is_the_next_minute_that_matches_across_summer_time",
        || {
            let limit = Duration::days(3);
            proptest!(cases(600), |(e in expr(), from in instant())| {
                let schedule = CronSchedule::parse(&e.text()).unwrap();
                let from = from.with_timezone(&Local);
                let got = schedule.next_after(from);
                match reference(&e, from, limit) {
                    Some(want) => prop_assert_eq!(got, Some(want), "{} after {}", e.text(), from),
                    None => prop_assert!(got.is_none_or(|g| g > from + limit), "{} after {from}: {got:?}", e.text()),
                }
            });
        },
    );
}

/// One whole night of each change, every quarter hour: nothing is left out and
/// nothing comes twice.
#[test]
fn a_quarter_hourly_schedule_runs_every_quarter_hour_of_the_night_the_clock_changes() {
    in_zones(
        "a_quarter_hourly_schedule_runs_every_quarter_hour_of_the_night_the_clock_changes",
        || {
            let schedule = CronSchedule::parse("*/15 * * * *").unwrap();
            for day in [(2026, 3, 28), (2026, 4, 4), (2026, 10, 3), (2026, 10, 24)] {
                let start = Utc
                    .with_ymd_and_hms(day.0, day.1, day.2, 0, 0, 0)
                    .unwrap();
                let mut at = start.with_timezone(&Local);
                for _ in 0..192 {
                    let next = schedule.next_after(at).unwrap();
                    let gap = next - at;
                    assert!(
                        gap > Duration::zero() && gap <= Duration::minutes(15),
                        "{at} -> {next}"
                    );
                    at = next;
                }
            }
        },
    );
}

/// The computer sleeps, or its clock is set back or forward. A tick fires a
/// schedule once when it is due, however many times were missed, and never
/// again for a time it has already fired.
#[test]
fn a_jumping_clock_never_makes_a_schedule_run_twice_for_one_time() {
    proptest!(cases(64), |(
        e in expr(),
        jumps in prop::collection::vec(
            prop_oneof![5 => 1i64..90, 2 => 90i64..200_000, 1 => -200_000i64..-1],
            1..60,
        ),
    )| {
        let schedule = CronSchedule::parse(&e.text()).unwrap();
        let mut now = Local.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        let runner = CronRunner::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let count = runs.clone();
        let added = runner.add_at("s", schedule.clone(), move || { count.fetch_add(1, Ordering::SeqCst); }, now);
        prop_assume!(added);
        let mut fired: Vec<DateTime<Local>> = Vec::new();
        for jump in jumps {
            now += Duration::seconds(jump);
            let due = runner.next_fire("s").unwrap();
            let before = runs.load(Ordering::SeqCst);
            runner.tick_at(now);
            let ran = runs.load(Ordering::SeqCst) - before;
            prop_assert_eq!(ran, usize::from(due <= now), "due {} at {}", due, now);
            // A second look at the same moment finds nothing.
            prop_assert_eq!(runner.tick_at(now), 0);
            if ran == 1 {
                prop_assert!(fired.last().is_none_or(|last| *last < due), "{due} after {fired:?}");
                prop_assert_eq!(runner.next_fire("s"), schedule.next_after(now));
                fired.push(due);
            }
        }
    });
}

/// Saving a flow registers its schedule again. One that did not change keeps
/// its time: else `@every 1h` never comes while the flow is being edited.
#[test]
fn registering_the_same_schedule_again_does_not_move_its_time() {
    let runner = CronRunner::new();
    let start = Local.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
    let every = || CronSchedule::parse("@every 1h").unwrap();
    runner.add_at("s", every(), || {}, start);
    runner.add_at("s", every(), || {}, start + Duration::minutes(50));
    assert_eq!(runner.next_fire("s"), Some(start + Duration::hours(1)));
    let half = CronSchedule::parse("@every 30m").unwrap();
    runner.add_at("s", half, || {}, start + Duration::minutes(50));
    assert_eq!(runner.next_fire("s"), Some(start + Duration::minutes(80)));
}
