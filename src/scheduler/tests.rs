use super::*;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

fn temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "burnos-scheduler-test-{}-{label}-{n}",
        std::process::id()
    ))
}

fn utc(year: i32, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> u64 {
    DateTime::new(year, month, day, hour, minute, second)
        .expect("valid test datetime")
        .to_epoch_secs(0)
        .expect("non-negative epoch")
}

/// US Eastern DST offset model for 2026:
/// - Spring forward: 2026-03-08 07:00:00 UTC (02:00 EST -> 03:00 EDT)
/// - Fall back:      2026-11-01 06:00:00 UTC (02:00 EDT -> 01:00 EST)
fn us_eastern_2026(epoch_secs: u64) -> i32 {
    let spring = utc(2026, 3, 8, 7, 0, 0);
    let fall = utc(2026, 11, 1, 6, 0, 0);
    if epoch_secs >= spring && epoch_secs < fall {
        -4 * 3600 // EDT
    } else {
        -5 * 3600 // EST
    }
}

// ---------------------------------------------------------------------------
// 1. Gregorian calendar & DateTime tests
// ---------------------------------------------------------------------------

#[test]
fn datetime_leap_years_and_weekdays_are_exact() {
    assert!(!DateTime::is_leap_year(1900));
    assert!(DateTime::is_leap_year(2000));
    assert!(DateTime::is_leap_year(2024));
    assert!(!DateTime::is_leap_year(2025));
    assert!(!DateTime::is_leap_year(2100));
    assert!(DateTime::is_leap_year(2104));

    assert_eq!(DateTime::days_in_month(2024, 2), 29);
    assert_eq!(DateTime::days_in_month(2025, 2), 28);
    assert_eq!(DateTime::days_in_month(2100, 2), 28);
    assert!(DateTime::new(2025, 2, 29, 0, 0, 0).is_none());
    assert!(DateTime::new(2024, 2, 29, 0, 0, 0).is_some());

    // Known calendar weekdays: 0=Sun, 1=Mon, ..., 6=Sat
    assert_eq!(DateTime::new(1970, 1, 1, 0, 0, 0).unwrap().weekday(), 4); // Thu
    assert_eq!(DateTime::new(2000, 1, 1, 0, 0, 0).unwrap().weekday(), 6); // Sat
    assert_eq!(DateTime::new(2000, 2, 29, 12, 0, 0).unwrap().weekday(), 2); // Tue
    assert_eq!(DateTime::new(2024, 2, 29, 8, 0, 0).unwrap().weekday(), 4); // Thu
    assert_eq!(DateTime::new(2026, 12, 24, 15, 0, 0).unwrap().weekday(), 4); // Thu
    assert_eq!(DateTime::new(2100, 3, 1, 0, 0, 0).unwrap().weekday(), 1); // Mon

    // Roundtrip across multiple offsets
    let sample = utc(2026, 7, 4, 18, 45, 30);
    for off in [-8 * 3600, -5 * 3600, 0, 5 * 3600 + 1800, 9 * 3600] {
        let dt = DateTime::from_epoch_secs(sample, off);
        assert_eq!(dt.to_epoch_secs(off), Some(sample));
    }

    let dt = DateTime::new(2026, 3, 16, 8, 5, 0).unwrap();
    assert_eq!(dt.format_iso(), "2026-03-16 08:05:00");
    assert_eq!(dt.format_spoken(), "Mon Mar 16 at 8:05 AM");
}

// ---------------------------------------------------------------------------
// 2. Pure Rust 5-field cron parser & next-fire calculator tests
// ---------------------------------------------------------------------------

#[test]
fn cron_parses_wildcards_steps_ranges_lists_and_names() {
    let every_15 = CronExpr::parse("*/15 * * * *").unwrap();
    assert_eq!(
        every_15.minutes_mask(),
        (1u64 << 0) | (1u64 << 15) | (1u64 << 30) | (1u64 << 45)
    );

    let vixie_step = CronExpr::parse("5/20 9-17/2 1,15 JAN-MAR,DEC MON-FRI").unwrap();
    assert_eq!(
        vixie_step.minutes_mask(),
        (1u64 << 5) | (1u64 << 25) | (1u64 << 45)
    );
    assert_eq!(
        vixie_step.hours_mask(),
        (1u32 << 9) | (1u32 << 11) | (1u32 << 13) | (1u32 << 15) | (1u32 << 17)
    );
    assert_eq!(vixie_step.doms_mask(), (1u32 << 1) | (1u32 << 15));
    assert_eq!(
        vixie_step.months_mask(),
        (1u16 << 1) | (1u16 << 2) | (1u16 << 3) | (1u16 << 12)
    );
    assert_eq!(
        vixie_step.dows_mask(),
        (1u8 << 1) | (1u8 << 2) | (1u8 << 3) | (1u8 << 4) | (1u8 << 5)
    );

    // Sunday = 0 and 7, and FRI-SUN / 5-7 ranges
    let sun_a = CronExpr::parse("0 10 * * 0").unwrap();
    let sun_b = CronExpr::parse("0 10 * * 7").unwrap();
    let sun_c = CronExpr::parse("0 10 * * SUN").unwrap();
    assert_eq!(sun_a.dows_mask(), sun_b.dows_mask());
    assert_eq!(sun_a.dows_mask(), sun_c.dows_mask());

    let fri_sun_a = CronExpr::parse("0 18 * * 5-7").unwrap();
    let fri_sun_b = CronExpr::parse("0 18 * * FRI-SUN").unwrap();
    assert_eq!(fri_sun_a.dows_mask(), (1u8 << 5) | (1u8 << 6) | (1u8 << 0));
    assert_eq!(fri_sun_a.dows_mask(), fri_sun_b.dows_mask());

    // @-macros
    assert_eq!(CronExpr::parse("@daily").unwrap().as_str(), "0 0 * * *");
    assert_eq!(CronExpr::parse("@hourly").unwrap().as_str(), "0 * * * *");
    assert_eq!(CronExpr::parse("@weekly").unwrap().as_str(), "0 0 * * 0");
    assert_eq!(CronExpr::parse("@monthly").unwrap().as_str(), "0 0 1 * *");
    assert_eq!(CronExpr::parse("@yearly").unwrap().as_str(), "0 0 1 1 *");
}

#[test]
fn cron_rejects_invalid_and_impossible_expressions() {
    for bad in [
        "",
        "   ",
        "* * * *",
        "* * * * * *",
        "60 * * * *",
        "* 24 * * *",
        "* * 0 * *",
        "* * 32 * *",
        "* * * 0 *",
        "* * * 13 *",
        "* * * * 8",
        "*/0 * * * *",
        "5-2 * * * *",
        "1,,2 * * * *",
        ",1 * * * *",
        "1, * * * *",
        "1/2/3 * * * *",
        "1-2-3 * * * *",
        "* * * FOO *",
        "* * * * FUNDAY",
        "0 0 31 2 *",
        "0 0 30 2 *",
        "0 0 31 4,6,9,11 *",
    ] {
        assert!(CronExpr::parse(bad).is_err(), "expected `{bad}` to fail");
    }

    // Feb 29 IS valid (leap years!)
    assert!(CronExpr::parse("0 0 29 2 *").is_ok());
    // Feb 31 + restricted DOW IS valid under Vixie OR semantics (fires on Mondays in Feb)
    assert!(CronExpr::parse("0 0 31 2 MON").is_ok());
}

#[test]
fn cron_next_after_handles_leap_years_century_skip_and_month_lengths() {
    let leap = CronExpr::parse("0 0 29 2 *").unwrap();
    let t1 = leap.next_after(utc(2024, 2, 28, 23, 59, 59)).unwrap();
    assert_eq!(t1, utc(2024, 2, 29, 0, 0, 0));
    let t2 = leap.next_after(t1).unwrap();
    assert_eq!(t2, utc(2028, 2, 29, 0, 0, 0));

    // Century non-leap year 2100 must be skipped: 2096-02-29 -> 2104-02-29
    let t3 = leap.next_after(utc(2096, 2, 29, 0, 0, 0)).unwrap();
    assert_eq!(t3, utc(2104, 2, 29, 0, 0, 0));

    // 31st of the month skips 30-day and 28/29-day months
    let end_of_month = CronExpr::parse("0 9 31 * *").unwrap();
    let seq = end_of_month.next_n_after(utc(2026, 1, 1, 0, 0, 0), 4);
    assert_eq!(
        seq,
        vec![
            utc(2026, 1, 31, 9, 0, 0),
            utc(2026, 3, 31, 9, 0, 0),
            utc(2026, 5, 31, 9, 0, 0),
            utc(2026, 7, 31, 9, 0, 0),
        ]
    );

    // Year rollover
    let nye = CronExpr::parse("59 23 31 12 *").unwrap();
    assert_eq!(
        nye.next_after(utc(2026, 12, 31, 23, 59, 0)).unwrap(),
        utc(2027, 12, 31, 23, 59, 0)
    );
}

#[test]
fn cron_dom_and_dow_follow_vixie_or_semantics() {
    // 2026-06-15 is a Monday; 2026-06-08 is a Monday; 2026-06-01 is a Monday.
    // "0 9 10 * MON" matches Mondays OR the 10th of the month.
    let expr = CronExpr::parse("0 9 10 * MON").unwrap();
    let seq = expr.next_n_after(utc(2026, 6, 7, 0, 0, 0), 4);
    assert_eq!(
        seq,
        vec![
            utc(2026, 6, 8, 9, 0, 0),  // Monday
            utc(2026, 6, 10, 9, 0, 0), // 10th (Wednesday)
            utc(2026, 6, 15, 9, 0, 0), // Monday
            utc(2026, 6, 22, 9, 0, 0), // Monday
        ]
    );
}

#[test]
fn cron_dst_spring_forward_and_fall_back_prevent_duplicates() {
    // 1. Daily 08:00 local across US Eastern spring forward (2026-03-08 07:00 UTC)
    let daily8 = CronExpr::parse("0 8 * * *").unwrap();
    let mar7_8am_est = utc(2026, 3, 7, 13, 0, 0);
    let mar8_8am_edt = daily8
        .next_after_with_tz(mar7_8am_est, us_eastern_2026)
        .unwrap();
    assert_eq!(mar8_8am_edt, utc(2026, 3, 8, 12, 0, 0)); // 23 hours later
    assert_eq!(mar8_8am_edt - mar7_8am_est, 23 * 3600);

    // 2. Daily 02:30 local (inside spring-forward gap on 2026-03-08):
    // Fires once at the 03:00 EDT (07:00 UTC) transition boundary, then resumes 02:30 EDT next day.
    let gap_job = CronExpr::parse("30 2 * * *").unwrap();
    let mar7_230_est = utc(2026, 3, 7, 7, 30, 0);
    let mar8_fire = gap_job
        .next_after_with_tz(mar7_230_est, us_eastern_2026)
        .unwrap();
    assert_eq!(mar8_fire, utc(2026, 3, 8, 7, 0, 0)); // 03:00 EDT transition instant
    let mar9_fire = gap_job
        .next_after_with_tz(mar8_fire, us_eastern_2026)
        .unwrap();
    assert_eq!(mar9_fire, utc(2026, 3, 9, 6, 30, 0)); // 02:30 EDT

    // 3. Daily 08:00 local across US Eastern fall back (2026-11-01 06:00 UTC)
    let oct31_8am_edt = utc(2026, 10, 31, 12, 0, 0);
    let nov1_8am_est = daily8
        .next_after_with_tz(oct31_8am_edt, us_eastern_2026)
        .unwrap();
    assert_eq!(nov1_8am_est, utc(2026, 11, 1, 13, 0, 0)); // 25 hours later
    assert_eq!(nov1_8am_est - oct31_8am_edt, 25 * 3600);

    // 4. Daily 01:30 local (repeated hour on 2026-11-01):
    // Must fire ONCE at 01:30 EDT (05:30 UTC), never again at 01:30 EST (06:30 UTC)!
    let ambig = CronExpr::parse("30 1 * * *").unwrap();
    let oct31_130_edt = utc(2026, 10, 31, 5, 30, 0);
    let nov1_first = ambig
        .next_after_with_tz(oct31_130_edt, us_eastern_2026)
        .unwrap();
    assert_eq!(nov1_first, utc(2026, 11, 1, 5, 30, 0)); // First 01:30 (EDT)
    let after_first = ambig
        .next_after_with_tz(nov1_first, us_eastern_2026)
        .unwrap();
    assert_eq!(after_first, utc(2026, 11, 2, 6, 30, 0)); // Next day 01:30 EST (no duplicate!)
    // Even if queried mid-repeated-hour at 01:15 EST (06:15 UTC), still must NOT re-fire Nov 1!
    let queried_mid_fallback = ambig
        .next_after_with_tz(utc(2026, 11, 1, 6, 15, 0), us_eastern_2026)
        .unwrap();
    assert_eq!(queried_mid_fallback, utc(2026, 11, 2, 6, 30, 0));
}

#[test]
fn cron_serde_roundtrip_rejects_corrupt_expression() {
    let expr = CronExpr::parse("30 8 * * 1-5").unwrap();
    let json = serde_json::to_string(&expr).unwrap();
    assert_eq!(json, "\"30 8 * * 1-5\"");
    let decoded: CronExpr = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, expr);
    assert!(serde_json::from_str::<CronExpr>("\"99 * * * *\"").is_err());
}

// ---------------------------------------------------------------------------
// 3. Natural-language schedule parser tests
// ---------------------------------------------------------------------------

#[test]
fn natural_schedule_parses_all_required_phrases() {
    let now = utc(2026, 6, 15, 10, 0, 0);

    assert_eq!(
        parse_natural_schedule("every morning at 8am", now).unwrap(),
        ScheduleSpec::Cron("0 8 * * *".into())
    );
    assert_eq!(
        parse_natural_schedule("every evening at 6:30pm", now).unwrap(),
        ScheduleSpec::Cron("30 18 * * *".into())
    );
    assert_eq!(
        parse_natural_schedule("every 30 minutes", now).unwrap(),
        ScheduleSpec::IntervalSecs(1800)
    );
    assert_eq!(
        parse_natural_schedule("every 2 hours", now).unwrap(),
        ScheduleSpec::IntervalSecs(7200)
    );
    assert_eq!(
        parse_natural_schedule("every weekday at 9am", now).unwrap(),
        ScheduleSpec::Cron("0 9 * * 1-5".into())
    );
    assert_eq!(
        parse_natural_schedule("every Monday at 10am", now).unwrap(),
        ScheduleSpec::Cron("0 10 * * 1".into())
    );
    assert_eq!(
        parse_natural_schedule("daily at noon", now).unwrap(),
        ScheduleSpec::Cron("0 12 * * *".into())
    );
    assert_eq!(
        parse_natural_schedule("in 15 minutes", now).unwrap(),
        ScheduleSpec::OneShotEpoch(now + 15 * 60)
    );
    assert_eq!(
        parse_natural_schedule("in 2 hours", now).unwrap(),
        ScheduleSpec::OneShotEpoch(now + 2 * 3600)
    );
}

#[test]
fn natural_schedule_parses_extended_spoken_variants_and_rejects_invalid() {
    let now = utc(2026, 6, 15, 10, 0, 0);

    // Day-part implied meridiem & defaults
    assert_eq!(
        parse_natural_schedule("every morning", now).unwrap(),
        ScheduleSpec::Cron("0 8 * * *".into())
    );
    assert_eq!(
        parse_natural_schedule("every evening at 7", now).unwrap(),
        ScheduleSpec::Cron("0 19 * * *".into())
    );
    assert_eq!(
        parse_natural_schedule("every afternoon at 2:30", now).unwrap(),
        ScheduleSpec::Cron("30 14 * * *".into())
    );
    assert_eq!(
        parse_natural_schedule("every night at 10", now).unwrap(),
        ScheduleSpec::Cron("0 22 * * *".into())
    );
    assert_eq!(
        parse_natural_schedule("daily at midnight", now).unwrap(),
        ScheduleSpec::Cron("0 0 * * *".into())
    );
    assert_eq!(
        parse_natural_schedule("daily at 12:30am", now).unwrap(),
        ScheduleSpec::Cron("30 0 * * *".into())
    );
    assert_eq!(
        parse_natural_schedule("daily at 12:30pm", now).unwrap(),
        ScheduleSpec::Cron("30 12 * * *".into())
    );

    // Spoken number words & idiomatic clock phrases
    assert_eq!(
        parse_natural_schedule("in fifteen minutes", now).unwrap(),
        ScheduleSpec::OneShotEpoch(now + 900)
    );
    assert_eq!(
        parse_natural_schedule("in an hour", now).unwrap(),
        ScheduleSpec::OneShotEpoch(now + 3600)
    );
    assert_eq!(
        parse_natural_schedule("in 1 hour and 30 minutes", now).unwrap(),
        ScheduleSpec::OneShotEpoch(now + 5400)
    );
    assert_eq!(
        parse_natural_schedule("every two hours", now).unwrap(),
        ScheduleSpec::IntervalSecs(7200)
    );
    assert_eq!(
        parse_natural_schedule("every half hour", now).unwrap(),
        ScheduleSpec::IntervalSecs(1800)
    );
    assert_eq!(
        parse_natural_schedule("every quarter hour", now).unwrap(),
        ScheduleSpec::IntervalSecs(900)
    );
    assert_eq!(
        parse_natural_schedule("every morning at half past eight", now).unwrap(),
        ScheduleSpec::Cron("30 8 * * *".into())
    );
    assert_eq!(
        parse_natural_schedule("daily at quarter to 5pm", now).unwrap(),
        ScheduleSpec::Cron("45 16 * * *".into())
    );

    // Multi-day, ranges, weekends, monthly
    assert_eq!(
        parse_natural_schedule("every Mon, Wed, and Fri at 9am", now).unwrap(),
        ScheduleSpec::Cron("0 9 * * 1,3,5".into())
    );
    assert_eq!(
        parse_natural_schedule("every Monday through Friday at 8:30am", now).unwrap(),
        ScheduleSpec::Cron("30 8 * * 1-5".into())
    );
    assert_eq!(
        parse_natural_schedule("every weekend at 10am", now).unwrap(),
        ScheduleSpec::Cron("0 10 * * 0,6".into())
    );
    assert_eq!(
        parse_natural_schedule("Mondays at 10:15 a.m.", now).unwrap(),
        ScheduleSpec::Cron("15 10 * * 1".into())
    );
    assert_eq!(
        parse_natural_schedule("every month on the 15th at 10am", now).unwrap(),
        ScheduleSpec::Cron("0 10 15 * *".into())
    );
    assert_eq!(
        parse_natural_schedule("on the 1st of every month at 8am", now).unwrap(),
        ScheduleSpec::Cron("0 8 1 * *".into())
    );
    assert_eq!(
        parse_natural_schedule("every hour at :15", now).unwrap(),
        ScheduleSpec::Cron("15 * * * *".into())
    );

    // Relative calendar one-shots with UTC offset (-5h EST: 10:00 UTC == 05:00 local)
    assert_eq!(
        parse_natural_schedule_with_offset("tomorrow at 9am", now, -5 * 3600).unwrap(),
        ScheduleSpec::OneShotEpoch(utc(2026, 6, 16, 14, 0, 0))
    );
    assert_eq!(
        parse_natural_schedule_with_offset("today at 5pm", now, -5 * 3600).unwrap(),
        ScheduleSpec::OneShotEpoch(utc(2026, 6, 15, 22, 0, 0))
    );
    assert_eq!(
        parse_natural_schedule_with_offset("today at 4am", now, -5 * 3600),
        Err(ParseError::TimeAlreadyPassed)
    );
    // "at 4am" rolls forward to tomorrow when 4am today already passed
    assert_eq!(
        parse_natural_schedule_with_offset("at 4am", now, -5 * 3600).unwrap(),
        ScheduleSpec::OneShotEpoch(utc(2026, 6, 16, 9, 0, 0))
    );

    // Direct raw cron passthrough
    assert_eq!(
        parse_natural_schedule("*/10 * * * *", now).unwrap(),
        ScheduleSpec::Cron("*/10 * * * *".into())
    );

    // Rejections
    for bad in [
        "",
        "every 0 minutes",
        "in 0 seconds",
        "daily at 25:00",
        "daily at 13pm",
        "daily at 0am",
        "daily at 8:60am",
        "banana pancakes",
    ] {
        assert!(
            parse_natural_schedule(bad, now).is_err(),
            "expected `{bad}` to fail"
        );
    }
}

// ---------------------------------------------------------------------------
// 4. Voice command parser tests
// ---------------------------------------------------------------------------

#[test]
fn voice_command_parses_creates_and_management_without_false_positives() {
    let now = utc(2026, 6, 15, 10, 0, 0);

    // Schedule-first creates (preserving original prompt casing)
    assert_eq!(
        parse_voice_command("every morning at 8am summarize Jake's calendar", now),
        Some(VoiceCommand::Create {
            name: None,
            prompt: "summarize Jake's calendar".into(),
            schedule: ScheduleSpec::Cron("0 8 * * *".into()),
            missed_policy: None,
        })
    );
    assert_eq!(
        parse_voice_command("in 15 minutes check the BurnOS build", now),
        Some(VoiceCommand::Create {
            name: None,
            prompt: "check the BurnOS build".into(),
            schedule: ScheduleSpec::OneShotEpoch(now + 900),
            missed_policy: None,
        })
    );
    assert_eq!(
        parse_voice_command("Remind me in 2 hours to call Sarah.", now),
        Some(VoiceCommand::Create {
            name: None,
            prompt: "call Sarah".into(),
            schedule: ScheduleSpec::OneShotEpoch(now + 7200),
            missed_policy: None,
        })
    );

    // Prompt-first creates
    assert_eq!(
        parse_voice_command("schedule check the build every 30 minutes", now),
        Some(VoiceCommand::Create {
            name: None,
            prompt: "check the build".into(),
            schedule: ScheduleSpec::IntervalSecs(1800),
            missed_policy: None,
        })
    );
    assert_eq!(
        parse_voice_command("run cargo test every weekday at 9am", now),
        Some(VoiceCommand::Create {
            name: None,
            prompt: "run cargo test".into(),
            schedule: ScheduleSpec::Cron("0 9 * * 1-5".into()),
            missed_policy: None,
        })
    );
    assert_eq!(
        parse_voice_command("remind me to stretch every 2 hours", now),
        Some(VoiceCommand::Create {
            name: None,
            prompt: "stretch".into(),
            schedule: ScheduleSpec::IntervalSecs(7200),
            missed_policy: None,
        })
    );
    assert_eq!(
        parse_voice_command("cron 0 8 * * 1-5 standup report", now),
        Some(VoiceCommand::Create {
            name: None,
            prompt: "standup report".into(),
            schedule: ScheduleSpec::Cron("0 8 * * 1-5".into()),
            missed_policy: None,
        })
    );

    // List, inspect, pause, resume, delete, run-now, skip, reschedule, missed-policy
    assert_eq!(parse_voice_command("Hey BurnOS, what's scheduled?", now), Some(VoiceCommand::List));
    assert_eq!(parse_voice_command("could you show repeating work please", now), Some(VoiceCommand::List));
    assert_eq!(
        parse_voice_command("pause job 3", now),
        Some(VoiceCommand::Pause { target: JobRef::Id(3) })
    );
    assert_eq!(
        parse_voice_command("pause the morning briefing schedule", now),
        Some(VoiceCommand::Pause {
            target: JobRef::Name("morning briefing".into())
        })
    );
    assert_eq!(
        parse_voice_command("pause scheduled work", now),
        Some(VoiceCommand::Pause { target: JobRef::All })
    );
    assert_eq!(
        parse_voice_command("resume scheduled job 3", now),
        Some(VoiceCommand::Resume { target: JobRef::Id(3) })
    );
    assert_eq!(
        parse_voice_command("delete job 2", now),
        Some(VoiceCommand::Delete { target: JobRef::Id(2) })
    );
    assert_eq!(
        parse_voice_command("cancel the morning briefing reminder", now),
        Some(VoiceCommand::Delete {
            target: JobRef::Name("morning briefing".into())
        })
    );
    assert_eq!(
        parse_voice_command("run job 4 now", now),
        Some(VoiceCommand::RunNow { target: JobRef::Id(4) })
    );
    assert_eq!(
        parse_voice_command("skip the next run for job 2", now),
        Some(VoiceCommand::SkipNext { target: JobRef::Id(2) })
    );
    assert_eq!(
        parse_voice_command("read the next three times for job 2", now),
        Some(VoiceCommand::Inspect {
            target: JobRef::Id(2),
            next_count: 3,
        })
    );
    assert_eq!(
        parse_voice_command("reschedule job 2 to daily at noon", now),
        Some(VoiceCommand::Reschedule {
            target: JobRef::Id(2),
            schedule: ScheduleSpec::Cron("0 12 * * *".into()),
        })
    );
    assert_eq!(
        parse_voice_command("set job 2 missed policy to catch up", now),
        Some(VoiceCommand::SetMissedPolicy {
            target: JobRef::Id(2),
            policy: MissedPolicy::CatchUpOnce,
        })
    );

    // Contextual deictic forms
    assert_eq!(parse_voice_command("pause that one", now), None);
    assert_eq!(
        parse_contextual_voice_command("pause that one", now),
        Some(VoiceCommand::Pause {
            target: JobRef::LastReferenced
        })
    );
    assert_eq!(
        parse_contextual_voice_command("read the next three times", now),
        Some(VoiceCommand::Inspect {
            target: JobRef::LastReferenced,
            next_count: 3,
        })
    );

    // Non-scheduler utterances must NOT falsely match
    for ordinary in [
        "hello burnos",
        "what is the weather today?",
        "why does it rain every day?",
        "I go to the gym every morning",
        "pause the music",
        "delete report.txt",
        "run cargo test",
        "the train arrives in 15 minutes",
    ] {
        assert_eq!(
            parse_voice_command(ordinary, now),
            None,
            "unexpected match for `{ordinary}`"
        );
    }
}

// ---------------------------------------------------------------------------
// 5. Scheduler persistence, deterministic fake clock, policies & edge cases
// ---------------------------------------------------------------------------

#[test]
fn scheduler_persists_atomically_and_refuses_corrupt_store() {
    let dir = temp_dir("persist");
    let now = utc(2026, 6, 15, 7, 0, 0);

    {
        let mut sched = Scheduler::open(&dir).unwrap();
        // Polling empty store performs zero disk writes.
        assert!(sched.poll_due(now).is_empty());
        assert!(!sched.store_path().exists());

        let job = sched
            .create_job(
                NewJob::new("summarize inbox", ScheduleSpec::cron("0 8 * * *").unwrap())
                    .with_name("morning briefing")
                    .with_destination("voice")
                    .with_missed_policy(MissedPolicy::CatchUpOnce),
                now,
            )
            .unwrap();
        assert_eq!(job.id, 1);
        assert_eq!(job.next_run_epoch, Some(utc(2026, 6, 15, 8, 0, 0)));
        assert!(sched.store_path().exists());
    }

    // Reopen fresh instance and verify every field survived
    {
        let sched = Scheduler::open(&dir).unwrap();
        assert_eq!(sched.list_jobs().len(), 1);
        let job = sched.get_job(1).unwrap();
        assert_eq!(job.name, "morning briefing");
        assert_eq!(job.prompt, "summarize inbox");
        assert_eq!(job.destination.as_deref(), Some("voice"));
        assert_eq!(job.missed_policy, MissedPolicy::CatchUpOnce);
        assert_eq!(job.next_run_epoch, Some(utc(2026, 6, 15, 8, 0, 0)));
    }

    // Corrupt JSON must fail open without clobbering the file on disk
    let path = dir.join("schedules.json");
    fs::write(&path, "{corrupt json").unwrap();
    assert!(Scheduler::open(&dir).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "{corrupt json");

    // Unsupported version must fail open
    fs::write(&path, r#"{"version":99,"next_id":1,"manual_seq":1,"jobs":[]}"#).unwrap();
    assert!(Scheduler::open(&dir).is_err());

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn deterministic_clock_cron_interval_and_oneshot_no_duplicates_across_restart() {
    let dir = temp_dir("clock");
    let start = utc(2026, 6, 15, 7, 50, 0);

    let mut sched = Scheduler::open(&dir).unwrap();
    let cron_job = sched
        .create_job(
            NewJob::new("morning brief", ScheduleSpec::cron("0 8 * * *").unwrap()),
            start,
        )
        .unwrap();
    let interval_job = sched
        .create_job(
            NewJob::new("check build", ScheduleSpec::IntervalSecs(300)),
            start,
        )
        .unwrap();
    let oneshot_job = sched
        .create_job(
            NewJob::new("check oven", ScheduleSpec::OneShotEpoch(start + 120)),
            start,
        )
        .unwrap();

    // T = 07:51:59 -> nothing due yet
    assert!(sched.poll_due(start + 119).is_empty());

    // T = 07:52:00 -> one-shot fires once and completes
    let runs = sched.poll_due(start + 120);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].job_id, oneshot_job.id);
    assert_eq!(runs[0].trigger, TriggerKind::Scheduled);
    assert_eq!(sched.get_job(oneshot_job.id).unwrap().state, JobState::Completed);
    assert_eq!(sched.get_job(oneshot_job.id).unwrap().next_run_epoch, None);
    // Polling again at same second never duplicates
    assert!(sched.poll_due(start + 120).is_empty());

    // T = 07:55:00 -> interval job fires (start + 300)
    let runs = sched.poll_due(start + 300);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].job_id, interval_job.id);
    assert_eq!(
        sched.get_job(interval_job.id).unwrap().next_run_epoch,
        Some(start + 600)
    );

    // T = 08:00:00 -> BOTH cron job AND interval job fire together
    let t_8am = utc(2026, 6, 15, 8, 0, 0);
    let runs = sched.poll_due(t_8am);
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].job_id, cron_job.id);
    assert_eq!(runs[1].job_id, interval_job.id);
    assert_eq!(
        sched.get_job(cron_job.id).unwrap().next_run_epoch,
        Some(utc(2026, 6, 16, 8, 0, 0))
    );

    // Simulate process restart and clock rollback right after 08:00:00 -> zero duplicates!
    drop(sched);
    let mut reopened = Scheduler::open(&dir).unwrap();
    assert!(reopened.poll_due(t_8am).is_empty());
    assert!(reopened.poll_due(t_8am - 10).is_empty());
    assert!(reopened.poll_due(t_8am + 30).is_empty());

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn missed_policy_skip_vs_catch_up_once_and_long_outage_bound() {
    let dir = temp_dir("missed");
    let start = utc(2026, 6, 15, 7, 0, 0);
    let mut sched = Scheduler::open(&dir).unwrap();

    let skip_cron = sched
        .create_job(
            NewJob::new("daily skip", ScheduleSpec::cron("0 8 * * *").unwrap())
                .with_missed_policy(MissedPolicy::Skip),
            start,
        )
        .unwrap();
    let catchup_cron = sched
        .create_job(
            NewJob::new("daily catchup", ScheduleSpec::cron("0 8 * * *").unwrap())
                .with_missed_policy(MissedPolicy::CatchUpOnce),
            start,
        )
        .unwrap();
    let skip_interval = sched
        .create_job(
            NewJob::new("interval skip", ScheduleSpec::IntervalSecs(1800))
                .with_missed_policy(MissedPolicy::Skip),
            start,
        )
        .unwrap();
    let catchup_interval = sched
        .create_job(
            NewJob::new("interval catchup", ScheduleSpec::IntervalSecs(1800))
                .with_missed_policy(MissedPolicy::CatchUpOnce),
            start,
        )
        .unwrap();
    let skip_oneshot = sched
        .create_job(
            NewJob::new("oneshot skip", ScheduleSpec::OneShotEpoch(start + 600))
                .with_missed_policy(MissedPolicy::Skip),
            start,
        )
        .unwrap();
    let catchup_oneshot = sched
        .create_job(
            NewJob::new("oneshot catchup", ScheduleSpec::OneShotEpoch(start + 600))
                .with_missed_policy(MissedPolicy::CatchUpOnce),
            start,
        )
        .unwrap();

    // Simulate laptop asleep for 3 days + 2.5 hours -> wakes up 2026-06-18 10:15:00 UTC
    // Missed daily 8am slots: Jun 15, Jun 16, Jun 17, Jun 18 (4 occurrences).
    let wake = utc(2026, 6, 18, 10, 15, 0);
    let runs = sched.poll_due(wake);

    // Only the three CatchUpOnce jobs fire, each EXACTLY ONCE.
    assert_eq!(runs.len(), 3);
    let ids: Vec<u64> = runs.iter().map(|r| r.job_id).collect();
    assert_eq!(ids, vec![catchup_cron.id, catchup_interval.id, catchup_oneshot.id]);
    assert!(runs.iter().all(|r| r.trigger == TriggerKind::CatchUp));
    assert_eq!(runs[0].missed_occurrences, 4);
    assert_eq!(runs[2].missed_occurrences, 1);

    // Skip jobs did NOT fire, incremented missed_count, and advanced next_run_epoch past wake.
    let sj = sched.get_job(skip_cron.id).unwrap();
    assert_eq!(sj.run_count, 0);
    assert_eq!(sj.missed_count, 4);
    assert_eq!(sj.last_outcome, Some(RunOutcome::SkippedMissed));
    assert_eq!(sj.next_run_epoch, Some(utc(2026, 6, 19, 8, 0, 0)));

    let si = sched.get_job(skip_interval.id).unwrap();
    assert_eq!(si.run_count, 0);
    assert!(si.next_run_epoch.unwrap() > wake);

    let so = sched.get_job(skip_oneshot.id).unwrap();
    assert_eq!(so.run_count, 0);
    assert_eq!(so.state, JobState::Completed);

    let co = sched.get_job(catchup_oneshot.id).unwrap();
    assert_eq!(co.run_count, 1);
    assert_eq!(co.state, JobState::Completed);

    // Immediate next tick emits nothing (no duplicate catch-up).
    assert!(sched.poll_due(wake + 1).is_empty());

    // Long outage (30 days = 43,200 minutes) on `* * * * *` must resolve in O(1) without hanging.
    let fast_cron = sched
        .create_job(
            NewJob::new("every minute", ScheduleSpec::cron("* * * * *").unwrap())
                .with_missed_policy(MissedPolicy::CatchUpOnce),
            wake,
        )
        .unwrap();
    let quarter_skip = sched
        .create_job(
            NewJob::new("every 15m skip", ScheduleSpec::cron("*/15 * * * *").unwrap())
                .with_missed_policy(MissedPolicy::Skip),
            wake,
        )
        .unwrap();
    // 30 days later at 10:22:30 UTC: 7.5 min after 10:15 (outside 60s grace for */15),
    // 30s after 10:22 (inside 60s grace for `* * * * *`).
    let month_later = wake + 30 * 86_400 + 7 * 60 + 30;
    let runs = sched.poll_due(month_later);
    let fired_ids: Vec<u64> = runs.iter().map(|r| r.job_id).collect();
    assert_eq!(
        fired_ids,
        vec![catchup_cron.id, catchup_interval.id, fast_cron.id]
    );
    let fast_run = runs.iter().find(|r| r.job_id == fast_cron.id).unwrap();
    assert_eq!(fast_run.trigger, TriggerKind::Scheduled);
    assert!(sched.get_job(fast_cron.id).unwrap().next_run_epoch.unwrap() > month_later);
    // `quarter_skip` missed its 10:15 slot by 7.5 min so it skipped and advanced to 10:30.
    let qs = sched.get_job(quarter_skip.id).unwrap();
    assert_eq!(qs.run_count, 0);
    assert_eq!(qs.last_outcome, Some(RunOutcome::SkippedMissed));
    assert!(qs.next_run_epoch.unwrap() > month_later);

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn poll_due_rolls_back_state_if_atomic_persistence_fails() {
    let dir = temp_dir("rollback");
    let t0 = utc(2026, 6, 15, 10, 0, 0);
    let mut sched = Scheduler::open(&dir).unwrap();
    let job = sched
        .create_job(
            NewJob::new("critical task", ScheduleSpec::IntervalSecs(60)),
            t0,
        )
        .unwrap();

    // Block atomic_write by pre-creating its exact `.partial` temp file (create_new fails).
    let partial = sched
        .store_path()
        .with_extension(format!("{}.partial", std::process::id()));
    fs::write(&partial, "preexisting").unwrap();

    // poll_due must NOT dispatch an unpersisted run and must roll back in-memory state.
    assert!(sched.poll_due(t0 + 60).is_empty());
    assert!(sched.last_error().is_some());
    assert_eq!(sched.get_job(job.id).unwrap().run_count, 0);
    assert_eq!(sched.get_job(job.id).unwrap().next_run_epoch, Some(t0 + 60));

    // Once the obstruction clears, the next poll succeeds and clears last_error.
    fs::remove_file(&partial).unwrap();
    let runs = sched.poll_due(t0 + 60);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].job_id, job.id);
    assert!(sched.last_error().is_none());
    assert_eq!(sched.get_job(job.id).unwrap().run_count, 1);

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cron_matches_and_reschedule_revives_completed_oneshot() {
    let expr = CronExpr::parse("30 8 * * 1-5").unwrap();
    // 2026-06-15 is Monday, 2026-06-14 is Sunday
    assert!(expr.matches(DateTime::new(2026, 6, 15, 8, 30, 0).unwrap()));
    assert!(!expr.matches(DateTime::new(2026, 6, 14, 8, 30, 0).unwrap()));
    assert!(!expr.matches(DateTime::new(2026, 6, 15, 8, 31, 0).unwrap()));

    let dir = temp_dir("revive");
    let t0 = utc(2026, 6, 15, 10, 0, 0);
    let mut sched = Scheduler::open(&dir).unwrap();
    let job = sched
        .create_job(
            NewJob::new("one-off reminder", ScheduleSpec::OneShotEpoch(t0 + 60)),
            t0,
        )
        .unwrap();
    assert_eq!(sched.poll_due(t0 + 60).len(), 1);
    assert_eq!(sched.get_job(job.id).unwrap().state, JobState::Completed);

    // Rescheduling a completed one-shot revives it as Active.
    let revived = sched
        .update_schedule(job.id, ScheduleSpec::IntervalSecs(300), t0 + 120)
        .unwrap();
    assert_eq!(revived.state, JobState::Active);
    assert_eq!(revived.next_run_epoch, Some(t0 + 420));

    // Rescheduling a cancelled job is rejected.
    sched.cancel_job(job.id, t0 + 130).unwrap();
    assert!(
        sched
            .update_schedule(job.id, ScheduleSpec::IntervalSecs(60), t0 + 140)
            .is_err()
    );

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn pause_resume_delete_cancel_skip_and_run_now_lifecycle() {
    let dir = temp_dir("lifecycle");
    let t0 = utc(2026, 6, 15, 7, 0, 0);
    let mut sched = Scheduler::open(&dir).unwrap();

    let job = sched
        .create_job(
            NewJob::new("check metrics", ScheduleSpec::cron("0 8 * * *").unwrap())
                .with_missed_policy(MissedPolicy::CatchUpOnce),
            t0,
        )
        .unwrap();

    // Pause before 8am -> 8am and next day 8am pass with zero triggers
    let paused = sched.pause_job(job.id, t0 + 60).unwrap();
    assert_eq!(paused.state, JobState::Paused);
    assert!(sched.poll_due(utc(2026, 6, 15, 8, 0, 0)).is_empty());
    assert!(sched.poll_due(utc(2026, 6, 16, 10, 0, 0)).is_empty());

    // Manual run_now works even while paused without disturbing paused state
    let manual = sched.run_now(job.id, utc(2026, 6, 16, 10, 5, 0)).unwrap();
    assert_eq!(manual.trigger, TriggerKind::Manual);
    assert_eq!(sched.get_job(job.id).unwrap().state, JobState::Paused);
    assert_eq!(sched.get_job(job.id).unwrap().run_count, 1);

    // Resume at Jun 16 10:10 -> recomputes next_run to Jun 17 08:00 (NO catch-up burst!)
    let resumed = sched.resume_job(job.id, utc(2026, 6, 16, 10, 10, 0)).unwrap();
    assert_eq!(resumed.state, JobState::Active);
    assert_eq!(resumed.next_run_epoch, Some(utc(2026, 6, 17, 8, 0, 0)));
    assert!(sched.poll_due(utc(2026, 6, 16, 10, 10, 1)).is_empty());

    // Skip next run (Jun 17 08:00) -> jumps straight to Jun 18 08:00
    let skipped = sched.skip_next_run(job.id, utc(2026, 6, 16, 12, 0, 0)).unwrap();
    assert_eq!(skipped.next_run_epoch, Some(utc(2026, 6, 18, 8, 0, 0)));
    assert_eq!(skipped.last_outcome, Some(RunOutcome::SkippedByUser));
    assert!(sched.poll_due(utc(2026, 6, 17, 8, 0, 0)).is_empty());

    // Fires on Jun 18 08:00
    let runs = sched.poll_due(utc(2026, 6, 18, 8, 0, 0));
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].scheduled_epoch, utc(2026, 6, 18, 8, 0, 0));

    // Cancel keeps record, blocks manual run_now
    let cancelled = sched.cancel_job(job.id, utc(2026, 6, 18, 9, 0, 0)).unwrap();
    assert_eq!(cancelled.state, JobState::Cancelled);
    assert_eq!(cancelled.next_run_epoch, None);
    assert!(sched.run_now(job.id, utc(2026, 6, 18, 9, 1, 0)).is_err());

    // Delete permanently removes job
    let deleted = sched.delete_job(job.id).unwrap();
    assert_eq!(deleted.id, job.id);
    assert!(sched.list_jobs().is_empty());
    assert!(sched.delete_job(job.id).is_err());

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn overlap_prevention_and_outcome_recording_and_restart_clears_running() {
    let dir = temp_dir("overlap");
    let t0 = utc(2026, 6, 15, 10, 0, 0);

    let mut sched = Scheduler::open(&dir).unwrap();
    let job = sched
        .create_job(
            NewJob::new("heavy sync", ScheduleSpec::IntervalSecs(60)).with_skip_if_running(true),
            t0,
        )
        .unwrap();

    // First run fires at t0 + 60
    let runs = sched.poll_due(t0 + 60);
    assert_eq!(runs.len(), 1);
    let key1 = runs[0].run_key.clone();
    sched.mark_running(job.id, &key1, t0 + 60).unwrap();

    // Still running at t0 + 120 -> skipped as overlap!
    assert!(sched.poll_due(t0 + 120).is_empty());
    assert_eq!(
        sched.get_job(job.id).unwrap().last_outcome,
        Some(RunOutcome::SkippedOverlap)
    );

    // Complete first run -> t0 + 180 fires normally!
    sched
        .record_outcome(
            job.id,
            &key1,
            RunOutcome::Succeeded {
                summary: "synced 12 files".into(),
            },
            t0 + 150,
        )
        .unwrap();
    let runs = sched.poll_due(t0 + 180);
    assert_eq!(runs.len(), 1);
    sched.mark_running(job.id, &runs[0].run_key, t0 + 180).unwrap();

    // Crash/reopen clears transient `running` flag so t0 + 240 is not stuck forever
    drop(sched);
    let mut reopened = Scheduler::open(&dir).unwrap();
    assert!(!reopened.get_job(job.id).unwrap().running);
    let runs = reopened.poll_due(t0 + 240);
    assert_eq!(runs.len(), 1);

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn scheduler_poll_due_with_tz_handles_dst_transitions() {
    let dir = temp_dir("dst");
    let mut sched = Scheduler::open(&dir).unwrap();

    // Create 1:30 AM local job on Oct 31, 2026 (before fall-back on Nov 1)
    let created_at = utc(2026, 10, 31, 4, 0, 0); // 00:00 EDT
    let job = sched
        .create_job_with_tz(
            NewJob::new("nightly backup", ScheduleSpec::cron("30 1 * * *").unwrap()),
            created_at,
            us_eastern_2026,
        )
        .unwrap();
    assert_eq!(job.next_run_epoch, Some(utc(2026, 10, 31, 5, 30, 0)));

    // Fire Oct 31 01:30 EDT
    let r1 = sched.poll_due_with_tz(utc(2026, 10, 31, 5, 30, 0), us_eastern_2026);
    assert_eq!(r1.len(), 1);
    assert_eq!(
        sched.get_job(job.id).unwrap().next_run_epoch,
        Some(utc(2026, 11, 1, 5, 30, 0))
    );

    // Fire Nov 1 01:30 EDT (first 01:30 on fall-back night)
    let r2 = sched.poll_due_with_tz(utc(2026, 11, 1, 5, 30, 0), us_eastern_2026);
    assert_eq!(r2.len(), 1);

    // Must NOT fire again at Nov 1 01:30 EST (06:30 UTC)!
    assert!(
        sched
            .poll_due_with_tz(utc(2026, 11, 1, 6, 30, 0), us_eastern_2026)
            .is_empty()
    );
    assert_eq!(
        sched.get_job(job.id).unwrap().next_run_epoch,
        Some(utc(2026, 11, 2, 6, 30, 0))
    );

    // Fires cleanly Nov 2 01:30 EST (06:30 UTC)
    let r3 = sched.poll_due_with_tz(utc(2026, 11, 2, 6, 30, 0), us_eastern_2026);
    assert_eq!(r3.len(), 1);

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn voice_end_to_end_workflow_and_privacy_and_limits() {
    let dir = temp_dir("voice-e2e");
    let t0 = utc(2026, 6, 15, 7, 0, 0);
    let mut sched = Scheduler::open_with_config(
        &dir,
        SchedulerConfig {
            max_jobs: 3,
            max_history_per_job: 2,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();

    // Privacy guard: reject credentials in scheduled prompt or name
    assert!(
        sched
            .create_job(
                NewJob::new(
                    "curl with Bearer sk-live-secret-token-12345",
                    ScheduleSpec::IntervalSecs(60)
                ),
                t0
            )
            .is_err()
    );

    // 1. Create two jobs via voice
    let c1 = parse_voice_command("every morning at 8am summarize my calendar", t0).unwrap();
    let res1 = sched.execute_voice_command(c1, t0).unwrap();
    assert_eq!(res1.affected_jobs[0].id, 1);
    assert!(res1.spoken.contains("Scheduled job #1"));

    let c2 = parse_voice_command("every 30 minutes check the calendar sync", t0).unwrap();
    let res2 = sched.execute_voice_command(c2, t0).unwrap();
    assert_eq!(res2.affected_jobs[0].id, 2);

    // 2. Ambiguous spoken name error when both contain "calendar"
    let ambig = parse_voice_command("pause the calendar schedule", t0).unwrap();
    assert!(sched.execute_voice_command(ambig, t0).is_err());

    // 3. Unique spoken name works
    let pause_cmd = parse_voice_command("pause the sync schedule", t0).unwrap();
    let pause_res = sched.execute_voice_command(pause_cmd, t0).unwrap();
    assert_eq!(pause_res.affected_jobs[0].id, 2);
    assert_eq!(pause_res.affected_jobs[0].state, JobState::Paused);

    // 4. Inspect next 3 occurrences of job 1
    let inspect_cmd = parse_voice_command("read the next three times for job 1", t0).unwrap();
    let inspect_res = sched.execute_voice_command(inspect_cmd, t0).unwrap();
    assert_eq!(inspect_res.upcoming_epochs.len(), 3);
    assert_eq!(inspect_res.upcoming_epochs[0], utc(2026, 6, 15, 8, 0, 0));

    // 5. Contextual deictic "pause that one" targets job 1 (last referenced by inspect!)
    let deictic_pause = parse_contextual_voice_command("pause that one", t0).unwrap();
    let dp_res = sched.execute_voice_command(deictic_pause, t0).unwrap();
    assert_eq!(dp_res.affected_jobs[0].id, 1);
    assert_eq!(dp_res.affected_jobs[0].state, JobState::Paused);

    // 6. Resume all scheduled jobs
    let resume_all = parse_voice_command("resume all scheduled jobs", t0).unwrap();
    let ra_res = sched.execute_voice_command(resume_all, t0).unwrap();
    assert_eq!(ra_res.affected_jobs.len(), 2);

    // 7. Run now via voice returns DueRun
    let run_now = parse_voice_command("run job 1 now", t0 + 10).unwrap();
    let rn_res = sched.execute_voice_command(run_now, t0 + 10).unwrap();
    assert_eq!(rn_res.triggered_runs.len(), 1);
    assert_eq!(rn_res.triggered_runs[0].trigger, TriggerKind::Manual);

    // Bounded history check (max_history_per_job = 2)
    sched.run_now(1, t0 + 20).unwrap();
    sched.run_now(1, t0 + 30).unwrap();
    assert_eq!(sched.get_job(1).unwrap().history.len(), 2);

    // Store capacity check (max_jobs = 3)
    sched
        .create_job(NewJob::new("third job", ScheduleSpec::IntervalSecs(60)), t0)
        .unwrap();
    assert!(
        sched
            .create_job(NewJob::new("fourth job", ScheduleSpec::IntervalSecs(60)), t0)
            .is_err()
    );

    // List and delete via voice
    let list_res = sched
        .execute_voice_command(parse_voice_command("what's scheduled?", t0).unwrap(), t0)
        .unwrap();
    assert_eq!(list_res.affected_jobs.len(), 3);
    assert!(list_res.spoken.contains("Job #1"));

    let del_res = sched
        .execute_voice_command(parse_voice_command("delete job 3", t0).unwrap(), t0)
        .unwrap();
    assert_eq!(del_res.affected_jobs[0].id, 3);
    assert_eq!(sched.list_jobs().len(), 2);

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn voice_fillers_stripped_cleanly_from_scheduled_prompts_and_local_utc_offset_sane() {
    let t0 = utc(2026, 6, 15, 7, 0, 0);

    // "hey can you schedule check my builds every morning at 8am" must NOT name the job "hey can you schedule..."
    let cmd = parse_voice_command(
        "hey can you schedule check my builds every morning at 8am",
        t0,
    )
    .expect("schedule with hey filler");
    match cmd {
        VoiceCommand::Create {
            prompt, schedule, ..
        } => {
            assert_eq!(prompt, "check my builds");
            assert_eq!(schedule, ScheduleSpec::Cron("0 8 * * *".into()));
        }
        other => panic!("expected Create, got {other:?}"),
    }

    let cmd2 = parse_voice_command(
        "okay, um, uh, ok, remind me to check the build in 15 minutes",
        t0,
    )
    .expect("reminder with stacked fillers");
    match cmd2 {
        VoiceCommand::Create {
            prompt, schedule, ..
        } => {
            assert_eq!(prompt, "check the build");
            assert_eq!(schedule, ScheduleSpec::OneShotEpoch(t0 + 900));
        }
        other => panic!("expected Create, got {other:?}"),
    }

    // Local UTC offset must be within real-world timezone bounds [-12h, +14h].
    let offset = local_utc_offset_secs();
    assert!(
        (-12 * 3600..=14 * 3600).contains(&offset),
        "unexpected local_utc_offset_secs: {offset}"
    );
}
