//! The date, spelled the universal way, in the operator's own timezone — for the system prompt.
//!
//! The harness deliberately keeps the system prompt static (see the crate docs: a stable prompt
//! preserves the provider's warm KV-cache). A date is the one fact that belongs there anyway:
//! "what day is it" changes once a day, not once a step, so putting it in the prompt costs one
//! prefix invalidation per day and saves the model from reasoning about a session that could be
//! months old.
//!
//! Two decisions, both deliberate:
//!
//! * the **timezone is the machine's local one** (`chrono::Local`, i.e. `TZ` / `/etc/localtime`),
//!   because "today" means the day the operator is living in, not the UTC day; and
//! * the **month is spelled in English** rather than taken from the locale. An all-numeric locale
//!   date is ambiguous to a reader that does not know the locale — `05/03/2026` is 5 March on a
//!   `pt_BR` machine and 3 May on a `en_US` one — and a locale month name ("março", "set") is only
//!   universal to speakers of that language. `September 13, 2026` cannot be read the wrong way
//!   round anywhere.
//!
//! The instant comes from the caller (the session's [`Clock`](crate::Clock)), so a test can pin
//! the date instead of racing midnight.

use chrono::{DateTime, Datelike, Local, NaiveDate, TimeZone, Utc};

/// The month names, in calendar order: the spelling a model is most likely to have seen most
/// often, and the one that is unambiguous in every locale.
const ENGLISH_MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// A calendar date spelled out: `September 13, 2026`.
///
/// Pure on purpose: the timezone is resolved by the caller, so the spelling itself is pinned by a
/// test instead of depending on the machine the test runs on.
pub fn english_date(date: NaiveDate) -> String {
    let month = ENGLISH_MONTHS[date.month0() as usize];
    format!("{month} {}, {}", date.day(), date.year())
}

/// The current date, spelled out, in the system's local timezone.
pub fn local_spelled_date(now: DateTime<Utc>) -> String {
    english_date(Local.from_utc_datetime(&now.naive_utc()).date_naive())
}

/// The sentence the system prompt carries: the local date, spelled out, and that it is local.
///
/// The wording says *system local time* on purpose: a model that assumes UTC (or its training
/// data's era) otherwise misreads "today", "yesterday" and any date arithmetic the user asks for.
pub fn today_sentence(now: DateTime<Utc>) -> String {
    format!("Today is {} (system local time).", local_spelled_date(now))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// A fixed instant, so these tests never race midnight.
    fn instant() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 13, 15, 30, 0).unwrap()
    }

    #[test]
    fn the_spelling_is_month_name_then_day_then_year() {
        // The whole point of the format: no two bare numbers next to each other, so there is no
        // day/month order to get wrong.
        assert_eq!(english_date(NaiveDate::from_ymd_opt(2026, 9, 13).unwrap()), "September 13, 2026");
        assert_eq!(english_date(NaiveDate::from_ymd_opt(2026, 3, 5).unwrap()), "March 5, 2026");
        assert_eq!(english_date(NaiveDate::from_ymd_opt(2026, 1, 1).unwrap()), "January 1, 2026");
        assert_eq!(english_date(NaiveDate::from_ymd_opt(2026, 12, 31).unwrap()), "December 31, 2026");
        // Every month has its own name, in calendar order.
        let names: Vec<String> = (1..=12)
            .map(|month| english_date(NaiveDate::from_ymd_opt(2026, month, 1).unwrap()))
            .collect();
        for (index, name) in names.iter().enumerate() {
            let expected = ENGLISH_MONTHS[index];
            assert!(name.starts_with(expected), "{name} should start with {expected}");
        }
        // No slashes, and no bare numeric month: this function cannot print an ambiguous date.
        for name in &names {
            assert!(!name.contains('/'), "{name}");
        }
    }

    #[test]
    fn the_date_is_the_machines_local_one() {
        // The spelling is English and universal; the *day* is the operator's. The comparison is
        // against `chrono::Local` for the same instant, so this holds in any machine timezone
        // (a UTC implementation fails it wherever the local date differs from the UTC date).
        let mut crossed = false;
        for hour in [2, 23] {
            let now = Utc.with_ymd_and_hms(2026, 9, 13, hour, 30, 0).unwrap();
            let local = Local.from_utc_datetime(&now.naive_utc());
            assert_eq!(
                local_spelled_date(now),
                english_date(local.date_naive()),
                "the printed date must be the machine's local date",
            );
            crossed |= local.day() != now.day();
        }
        // On any non-UTC machine one of the two instants above crossed midnight; on a UTC machine
        // neither does and the assertion is trivially true for both.
        let _ = crossed;
    }

    #[test]
    fn the_sentence_keeps_the_chosen_wording() {
        let now = instant();
        let sentence = today_sentence(now);
        assert!(sentence.starts_with("Today is "), "{sentence}");
        assert!(sentence.ends_with(" (system local time)."), "{sentence}");
        assert!(sentence.contains(&local_spelled_date(now)), "{sentence}");
        // One sentence, no newline: the prompt composes it as its own paragraph.
        assert!(!sentence.contains('\n'), "{sentence}");
        // And no ambiguous slash date can reach the prompt through it.
        assert!(!sentence.contains('/'), "{sentence}");
    }
}
