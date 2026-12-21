//! Proleptic Gregorian dates of days counted from 1970-01-01, and the
//! RFC 3339 UTC form of a Unix time. Every crate that writes or reads a
//! timestamp uses these, so the hook binary, which links the standard
//! library only, shares one calendar with the rest.
//!
//! The arithmetic is Howard Hinnant's: it counts from 0000-03-01, so a
//! leap day ends its 400-year era and needs no table.

/// Days from 0000-03-01 to 1970-01-01.
const DAYS_FROM_MARCH_0000: i64 = 719_468;
/// Days in one 400-year era.
const ERA_DAYS: i64 = 146_097;
/// Seconds in one day.
const DAY: u64 = 86_400;

/// Returns the proleptic Gregorian `(year, month, day)` of the day `days`
/// after 1970-01-01.
///
/// # Arguments
///
/// * `days` - whole days after 1970-01-01; 0 is that day.
///
/// # Returns
///
/// The year, the month from 1 to 12 and the day of the month from 1.
const fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + DAYS_FROM_MARCH_0000.cast_unsigned();
    let era = z / ERA_DAYS.cast_unsigned();
    let day_of_era = z - era * ERA_DAYS.cast_unsigned();
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + if month <= 2 { 1 } else { 0 };
    (year, month, day)
}

/// Returns the days from 1970-01-01 to the proleptic Gregorian date
/// `year-month-day`.
///
/// # Arguments
///
/// * `year` - the year, 0 and negative years included.
/// * `month` - the month from 1 to 12; another value gives a count with
///   no calendar meaning.
/// * `day` - the day of the month from 1; past the month's end it counts
///   on into the next month.
///
/// # Returns
///
/// The day count, negative before 1970-01-01.
#[must_use]
pub const fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let shifted_month = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * ERA_DAYS + day_of_era - DAYS_FROM_MARCH_0000
}

/// Returns the time `seconds` after 1970-01-01T00:00:00Z as RFC 3339 in
/// UTC to the second, `YYYY-MM-DDTHH:MM:SSZ`.
///
/// # Arguments
///
/// * `seconds` - whole seconds after 1970-01-01T00:00:00Z.
///
/// # Returns
///
/// The timestamp text; its year has five digits past 9999, which a caller
/// holding a four-digit form refuses.
#[must_use]
pub fn rfc3339_seconds(seconds: u64) -> String {
    let (year, month, day) = civil_from_days(seconds / DAY);
    let of_day = seconds % DAY;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        of_day / 3_600,
        of_day % 3_600 / 60,
        of_day % 60
    )
}

/// Returns the time `seconds` and `millis` after 1970-01-01T00:00:00Z as
/// RFC 3339 in UTC with milliseconds, `YYYY-MM-DDTHH:MM:SS.mmmZ`.
///
/// # Arguments
///
/// * `seconds` - whole seconds after 1970-01-01T00:00:00Z.
/// * `millis` - the milliseconds past `seconds`, below 1000.
///
/// # Returns
///
/// The timestamp text; its year has five digits past 9999, which a caller
/// holding a four-digit form refuses.
#[must_use]
pub fn rfc3339_millis(seconds: u64, millis: u32) -> String {
    let (year, month, day) = civil_from_days(seconds / DAY);
    let of_day = seconds % DAY;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        of_day / 3_600,
        of_day % 3_600 / 60,
        of_day % 60
    )
}

#[cfg(test)]
mod tests {
    use super::{civil_from_days, days_from_civil, rfc3339_millis, rfc3339_seconds};

    /// Days from 1970-01-01 to 9999-12-31, the last day a four-digit year
    /// holds.
    const LAST_DAY: u64 = 2_932_896;

    #[test]
    fn civil_from_days_spells_1970_01_01_leap_days_year_ends_and_9999() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(789), (1972, 2, 29));
        assert_eq!(civil_from_days(790), (1972, 3, 1));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        assert_eq!(civil_from_days(47_540), (2100, 2, 28));
        assert_eq!(civil_from_days(47_541), (2100, 3, 1));
        assert_eq!(civil_from_days(20_818), (2026, 12, 31));
        assert_eq!(civil_from_days(20_819), (2027, 1, 1));
        assert_eq!(civil_from_days(LAST_DAY), (9999, 12, 31));
        assert_eq!(civil_from_days(LAST_DAY + 1), (10_000, 1, 1));
    }

    #[test]
    fn days_from_civil_counts_back_to_year_1_and_forward_to_9999() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(1969, 12, 31), -1);
        assert_eq!(days_from_civil(2000, 2, 29), 11_016);
        assert_eq!(days_from_civil(2026, 12, 31), 20_818);
        assert_eq!(days_from_civil(1600, 2, 29), -135_081);
        assert_eq!(days_from_civil(1, 1, 1), -719_162);
        assert_eq!(days_from_civil(0, 3, 1), -719_468);
        assert_eq!(days_from_civil(9999, 12, 31), 2_932_896);
    }

    #[test]
    fn days_from_civil_inverts_civil_from_days_over_every_day_to_9999() {
        for days in 0..=LAST_DAY {
            let (year, month, day) = civil_from_days(days);
            let back = days_from_civil(year.cast_signed(), month.cast_signed(), day.cast_signed());
            assert_eq!(back.cast_unsigned(), days, "{year}-{month}-{day}");
        }
    }

    #[test]
    fn rfc3339_seconds_spells_1970_01_01_a_leap_day_and_a_year_end() {
        assert_eq!(rfc3339_seconds(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339_seconds(951_782_399), "2000-02-28T23:59:59Z");
        assert_eq!(rfc3339_seconds(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(rfc3339_seconds(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339_seconds(1_798_761_599), "2026-12-31T23:59:59Z");
        assert_eq!(rfc3339_seconds(1_798_761_600), "2027-01-01T00:00:00Z");
        assert_eq!(rfc3339_seconds(253_402_300_799), "9999-12-31T23:59:59Z");
        assert_eq!(rfc3339_seconds(253_402_300_800), "10000-01-01T00:00:00Z");
    }

    #[test]
    fn rfc3339_millis_pads_milliseconds_to_three_digits() {
        assert_eq!(rfc3339_millis(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339_millis(951_782_400, 7), "2000-02-29T00:00:00.007Z");
        assert_eq!(
            rfc3339_millis(1_798_761_599, 999),
            "2026-12-31T23:59:59.999Z"
        );
        assert_eq!(rfc3339_millis(1_798_761_600, 0), "2027-01-01T00:00:00.000Z");
    }
}
