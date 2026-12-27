//! The time zone of the Mac, in the terms of Windows.
//!
//! macOS ends each zone file with the rule in force, as a POSIX `TZ` string:
//! `CET-1CEST,M3.5.0,M10.5.0/3`. A `TIME_ZONE_INFORMATION` holds the same facts:
//! a bias, and the month, week, weekday and hour of two transitions. Like
//! Windows' own, it is applied to every year.

use std::sync::OnceLock;

use super::misc::{
    days_from_civil, days_in_month, filetime_to_system_time, system_time_to_filetime,
};

/// `FILETIME` ticks per minute.
const MINUTE: i64 = 600_000_000;

/// The eight `WORD`s of a `SYSTEMTIME`. In a transition, year 0 makes the day
/// the occurrence of the weekday in the month, 5 being the last one.
pub(crate) type SystemTime = [u16; 8];

/// A `TIME_ZONE_INFORMATION`. Biases are minutes, with UTC = local + bias.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TimeZone {
    pub(crate) bias: i32,
    pub(crate) standard_name: String,
    /// When standard time begins, by the daylight clock. Month 0: never.
    pub(crate) standard_date: SystemTime,
    pub(crate) standard_bias: i32,
    pub(crate) daylight_name: String,
    /// When daylight time begins, by the standard clock.
    pub(crate) daylight_date: SystemTime,
    pub(crate) daylight_bias: i32,
}

/// The zone of the Mac, read once.
pub(crate) fn host() -> &'static TimeZone {
    static ZONE: OnceLock<TimeZone> = OnceLock::new();
    ZONE.get_or_init(|| {
        rule_in_force()
            .and_then(|rule| TimeZone::parse(&rule))
            .unwrap_or_else(|| TimeZone::named("UTC", "UTC"))
    })
}

/// The unit tests count on one zone, whatever Mac they run on.
#[cfg(test)]
fn rule_in_force() -> Option<String> {
    None
}

/// The rule of the zone `TZ` names, or of the system's.
#[cfg(not(test))]
fn rule_in_force() -> Option<String> {
    let path = match std::env::var("TZ") {
        Ok(name) if !name.is_empty() => {
            std::path::Path::new("/usr/share/zoneinfo").join(name.trim_start_matches([':', '/']))
        }
        _ => "/etc/localtime".into(),
    };
    let bytes = std::fs::read(path).ok()?;
    let rule = bytes
        .trim_ascii_end()
        .rsplit(|&byte| byte == b'\n')
        .next()?;
    String::from_utf8(rule.to_vec()).ok()
}

impl TimeZone {
    fn named(standard: &str, daylight: &str) -> Self {
        Self {
            standard_name: standard.to_owned(),
            daylight_name: daylight.to_owned(),
            ..Self::default()
        }
    }

    /// Read a POSIX `TZ` string.
    fn parse(rule: &str) -> Option<Self> {
        let mut parts = rule.split(',');
        let offsets = parts.next()?;
        let (standard, rest) = split_name(offsets)?;
        let digits = rest
            .find(|c: char| !matches!(c, '+' | '-' | ':' | '0'..='9'))
            .unwrap_or(rest.len());
        let (offset, rest) = rest.split_at(digits);
        let bias = seconds(offset)? / 60;
        let key = KEYS.iter().find(|(known, _)| *known == rule);
        let mut zone = match key {
            Some((_, key)) => Self::named(key, &key.replace("Standard", "Daylight")),
            None => Self::named(standard, standard),
        };
        zone.bias = bias;
        let Some((daylight, offset)) = split_name(rest) else {
            return Some(zone);
        };
        if key.is_none() {
            daylight.clone_into(&mut zone.daylight_name);
        }
        let daylight_bias = if offset.is_empty() {
            bias - 60
        } else {
            seconds(offset)? / 60
        };
        zone.daylight_bias = daylight_bias - bias;
        zone.daylight_date = transition(parts.next()?)?;
        zone.standard_date = transition(parts.next()?)?;
        if zone.daylight_bias > 0 {
            // Ireland calls summer time the standard one.
            zone.bias = daylight_bias;
            zone.daylight_bias = -zone.daylight_bias;
            std::mem::swap(&mut zone.daylight_date, &mut zone.standard_date);
        }
        Some(zone)
    }

    /// `TimeZoneKeyName`. ICU and .NET look the zone up by it.
    pub(crate) fn key(&self) -> &str {
        &self.standard_name
    }

    /// Whether daylight time is in force at `utc`; `None` without such a time.
    pub(crate) fn is_daylight(&self, utc: u64) -> Option<bool> {
        let (standard, daylight) = self.biases();
        self.daylight_in(shifted(utc, -standard), |begin, end| {
            // Both by the standard clock.
            (begin, shifted(end, daylight - standard))
        })
    }

    /// What to add to a UTC `FILETIME` for the local one.
    fn offset_at(&self, utc: u64) -> i64 {
        let (standard, daylight) = self.biases();
        -if self.is_daylight(utc) == Some(true) {
            daylight
        } else {
            standard
        }
    }

    pub(crate) fn to_local(&self, utc: u64) -> u64 {
        shifted(utc, self.offset_at(utc))
    }

    /// The hour that comes twice in autumn is taken as daylight time.
    pub(crate) fn to_utc(&self, local: u64) -> u64 {
        let (standard, daylight) = self.biases();
        let in_daylight = self.daylight_in(local, |begin, end| (begin, end));
        shifted(
            local,
            if in_daylight == Some(true) {
                daylight
            } else {
                standard
            },
        )
    }

    /// `FileTimeToLocalFileTime` goes by the bias of today, not of its argument.
    pub(crate) fn offset_now(&self) -> i64 {
        self.offset_at(super::clock::system_time_filetime())
    }

    /// Standard and daylight bias, in ticks.
    fn biases(&self) -> (i64, i64) {
        let bias = i64::from(self.bias);
        (
            (bias + i64::from(self.standard_bias)) * MINUTE,
            (bias + i64::from(self.daylight_bias)) * MINUTE,
        )
    }

    /// Whether `time` is between the two transitions of its year, after `adjust`
    /// has put them on the same clock.
    fn daylight_in(&self, time: u64, adjust: impl Fn(u64, u64) -> (u64, u64)) -> Option<bool> {
        let [year, ..] = filetime_to_system_time(time)?;
        let (begin, end) = adjust(
            instant(self.daylight_date, year)?,
            instant(self.standard_date, year)?,
        );
        Some(if begin < end {
            (begin..end).contains(&time)
        } else {
            // South of the equator.
            !(end..begin).contains(&time)
        })
    }
}

/// `value` moved by `offset` ticks. Times next to the epoch stay in range.
pub(crate) fn shifted(value: u64, offset: i64) -> u64 {
    value.saturating_add_signed(offset)
}

/// The moment of a transition in `year`. `None` when there is none.
fn instant(date: SystemTime, year: u16) -> Option<u64> {
    let [
        own_year,
        month,
        weekday,
        nth,
        hour,
        minute,
        second,
        milliseconds,
    ] = date;
    if month == 0 {
        return None;
    }
    let day = if own_year == 0 {
        let (civil_year, civil_month) = (i64::from(year), i64::from(month));
        // 1970-01-01 was a Thursday.
        let first = (days_from_civil(civil_year, civil_month, 1) + 4).rem_euclid(7);
        let mut day =
            1 + (i64::from(weekday) - first).rem_euclid(7) + 7 * (i64::from(nth.clamp(1, 5)) - 1);
        while day > days_in_month(civil_year, civil_month) {
            day -= 7;
        }
        u16::try_from(day).ok()?
    } else {
        nth
    };
    system_time_to_filetime([year, month, 0, day, hour, minute, second, milliseconds])
}

/// The name at the front of `text`, bare or in angle brackets, and what follows.
fn split_name(text: &str) -> Option<(&str, &str)> {
    if let Some(quoted) = text.strip_prefix('<') {
        return quoted.split_once('>');
    }
    let end = text
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(text.len());
    (end > 0).then(|| text.split_at(end))
}

/// `[+-]h[:mm[:ss]]` in seconds.
fn seconds(text: &str) -> Option<i32> {
    let (sign, digits) = match text.strip_prefix('-') {
        Some(digits) => (-1, digits),
        None => (1, text.trim_start_matches('+')),
    };
    let mut total = 0;
    let mut unit = 3600;
    for part in digits.split(':') {
        total += part.parse::<u16>().ok().map(i32::from)? * unit;
        unit /= 60;
    }
    Some(sign * total)
}

/// `Mm.w.d[/time]`, the only kind macOS' zone files have.
///
/// shortcut: an hour outside the day moves the weekday and keeps the week, which
/// is a week off when that crosses the first of the month (Greenland, Israel).
fn transition(text: &str) -> Option<SystemTime> {
    let (date, time) = text.split_once('/').unwrap_or((text, "2"));
    let mut fields = date.strip_prefix('M')?.split('.').map(str::parse::<u16>);
    let month = fields.next()?.ok()?;
    let week = fields.next()?.ok()?;
    let weekday = fields.next()?.ok()?;
    let time = seconds(time)?;
    if time == 24 * 3600 {
        // Windows' way to say midnight at the end of a day.
        return Some([0, month, weekday, week, 23, 59, 59, 999]);
    }
    let days = time.div_euclid(86_400);
    let left = time.rem_euclid(86_400);
    let word = |value: i32| u16::try_from(value).ok();
    Some([
        0,
        month,
        word((i32::from(weekday) + days).rem_euclid(7))?,
        week,
        word(left / 3600)?,
        word(left / 60 % 60)?,
        word(left % 60)?,
        0,
    ])
}

/// Rules and the registry name Windows has for their zone, after CLDR's
/// `windowsZones`. Zones that share a rule share the name of the largest.
const KEYS: &[(&str, &str)] = &[
    ("UTC0", "UTC"),
    ("GMT0BST,M3.5.0/1,M10.5.0", "GMT Standard Time"),
    ("GMT0", "Greenwich Standard Time"),
    ("CET-1CEST,M3.5.0,M10.5.0/3", "W. Europe Standard Time"),
    ("WAT-1", "W. Central Africa Standard Time"),
    ("<+00>0", "Morocco Standard Time"),
    ("EET-2EEST,M3.5.0/3,M10.5.0/4", "FLE Standard Time"),
    ("EET-2EEST,M4.5.5/0,M10.5.4/24", "Egypt Standard Time"),
    ("SAST-2", "South Africa Standard Time"),
    ("EET-2", "Kaliningrad Standard Time"),
    ("IST-2IDT,M3.4.4/26,M10.5.0", "Israel Standard Time"),
    ("EET-2EEST,M3.5.0/0,M10.5.0/0", "Middle East Standard Time"),
    ("EET-2EEST,M3.4.4/50,M10.4.4/50", "West Bank Standard Time"),
    ("MSK-3", "Russian Standard Time"),
    ("<+03>-3", "Turkey Standard Time"),
    ("EAT-3", "E. Africa Standard Time"),
    ("<+0330>-3:30", "Iran Standard Time"),
    ("<+04>-4", "Arabian Standard Time"),
    ("<+0430>-4:30", "Afghanistan Standard Time"),
    ("PKT-5", "Pakistan Standard Time"),
    ("<+05>-5", "West Asia Standard Time"),
    ("IST-5:30", "India Standard Time"),
    ("<+0545>-5:45", "Nepal Standard Time"),
    ("<+06>-6", "Bangladesh Standard Time"),
    ("<+0630>-6:30", "Myanmar Standard Time"),
    ("<+07>-7", "SE Asia Standard Time"),
    ("CST-8", "China Standard Time"),
    ("<+08>-8", "Singapore Standard Time"),
    ("AWST-8", "W. Australia Standard Time"),
    ("HKT-8", "China Standard Time"),
    ("PST-8", "Singapore Standard Time"),
    ("<+0845>-8:45", "Aus Central W. Standard Time"),
    ("JST-9", "Tokyo Standard Time"),
    ("KST-9", "Korea Standard Time"),
    ("WIT-9", "Tokyo Standard Time"),
    (
        "ACST-9:30ACDT,M10.1.0,M4.1.0/3",
        "Cen. Australia Standard Time",
    ),
    ("ACST-9:30", "AUS Central Standard Time"),
    ("AEST-10AEDT,M10.1.0,M4.1.0/3", "AUS Eastern Standard Time"),
    ("AEST-10", "E. Australia Standard Time"),
    ("<+10>-10", "West Pacific Standard Time"),
    (
        "<+1030>-10:30<+11>-11,M10.1.0,M4.1.0",
        "Lord Howe Standard Time",
    ),
    ("<+11>-11", "Central Pacific Standard Time"),
    ("<+11>-11<+12>,M10.1.0,M4.1.0/3", "Norfolk Standard Time"),
    ("NZST-12NZDT,M9.5.0,M4.1.0/3", "New Zealand Standard Time"),
    ("<+12>-12", "Fiji Standard Time"),
    (
        "<+1245>-12:45<+1345>,M9.5.0/2:45,M4.1.0/3:45",
        "Chatham Islands Standard Time",
    ),
    ("<+13>-13", "Tonga Standard Time"),
    ("<+14>-14", "Line Islands Standard Time"),
    ("<-01>1<+00>,M3.5.0/0,M10.5.0/1", "Azores Standard Time"),
    ("<-01>1", "Cape Verde Standard Time"),
    ("<-02>2<-01>,M3.5.0/-1,M10.5.0/0", "Greenland Standard Time"),
    ("<-02>2", "UTC-02"),
    ("<-03>3", "E. South America Standard Time"),
    ("NST3:30NDT,M3.2.0,M11.1.0", "Newfoundland Standard Time"),
    ("AST4ADT,M3.2.0,M11.1.0", "Atlantic Standard Time"),
    ("<-04>4", "SA Western Standard Time"),
    ("AST4", "SA Western Standard Time"),
    (
        "<-04>4<-03>,M9.1.6/24,M4.1.6/24",
        "Pacific SA Standard Time",
    ),
    ("EST5EDT,M3.2.0,M11.1.0", "Eastern Standard Time"),
    ("CST5CDT,M3.2.0/0,M11.1.0/1", "Cuba Standard Time"),
    ("<-05>5", "SA Pacific Standard Time"),
    ("EST5", "SA Pacific Standard Time"),
    ("CST6CDT,M3.2.0,M11.1.0", "Central Standard Time"),
    ("CST6", "Central America Standard Time"),
    (
        "<-06>6<-05>,M9.1.6/22,M4.1.6/22",
        "Easter Island Standard Time",
    ),
    ("MST7MDT,M3.2.0,M11.1.0", "Mountain Standard Time"),
    ("MST7", "US Mountain Standard Time"),
    ("PST8PDT,M3.2.0,M11.1.0", "Pacific Standard Time"),
    ("AKST9AKDT,M3.2.0,M11.1.0", "Alaskan Standard Time"),
    ("HST10HDT,M3.2.0,M11.1.0", "Aleutian Standard Time"),
    ("HST10", "Hawaiian Standard Time"),
    ("<-0930>9:30", "Marquesas Standard Time"),
    ("SST11", "UTC-11"),
    ("CAT-2", "South Africa Standard Time"),
    ("CET-1", "W. Central Africa Standard Time"),
    ("ChST-10", "West Pacific Standard Time"),
    ("GMT0IST,M3.5.0/1,M10.5.0", "GMT Standard Time"),
    ("WET0WEST,M3.5.0/1,M10.5.0", "GMT Standard Time"),
    ("WIB-7", "SE Asia Standard Time"),
    ("WITA-8", "Singapore Standard Time"),
    ("<+0530>-5:30", "Sri Lanka Standard Time"),
    ("<+09>-9", "Yakutsk Standard Time"),
    ("<-03>3<-02>,M3.2.0,M11.1.0", "Saint Pierre Standard Time"),
    ("<-06>6", "Central America Standard Time"),
    ("<-08>8", "UTC-08"),
    ("<-09>9", "UTC-09"),
    ("<-10>10", "Hawaiian Standard Time"),
    ("<-11>11", "UTC-11"),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn at(fields: [u16; 6]) -> u64 {
        let [year, month, day, hour, minute, second] = fields;
        system_time_to_filetime([year, month, 0, day, hour, minute, second, 0]).expect("a date")
    }

    #[test]
    fn paris_changes_its_clock_on_the_last_sundays_of_march_and_october() {
        let paris = TimeZone::parse("CET-1CEST,M3.5.0,M10.5.0/3").expect("a zone");
        assert_eq!((paris.bias, paris.daylight_bias), (-60, -60));
        assert_eq!(paris.key(), "W. Europe Standard Time");
        assert_eq!(paris.daylight_name, "W. Europe Daylight Time");
        for (utc, local) in [
            ([2026, 3, 29, 0, 59, 59], [2026, 3, 29, 1, 59, 59]),
            ([2026, 3, 29, 1, 0, 0], [2026, 3, 29, 3, 0, 0]),
            ([2026, 10, 25, 0, 59, 59], [2026, 10, 25, 2, 59, 59]),
            ([2026, 10, 25, 1, 0, 0], [2026, 10, 25, 2, 0, 0]),
            ([2026, 12, 31, 23, 30, 0], [2027, 1, 1, 0, 30, 0]),
        ] {
            assert_eq!(paris.to_local(at(utc)), at(local), "{utc:?}");
        }
        for utc in [[2026, 1, 5, 12, 0, 0], [2026, 7, 5, 12, 0, 0]] {
            assert_eq!(paris.to_utc(paris.to_local(at(utc))), at(utc));
        }
    }

    #[test]
    fn unusual_rules_are_read() {
        let sydney = TimeZone::parse("AEST-10AEDT,M10.1.0,M4.1.0/3").expect("Sydney");
        assert_eq!(sydney.is_daylight(at([2026, 1, 10, 0, 0, 0])), Some(true));
        assert_eq!(sydney.is_daylight(at([2026, 7, 10, 0, 0, 0])), Some(false));

        let nepal = TimeZone::parse("<+0545>-5:45").expect("Nepal");
        assert_eq!(nepal.bias, -345);
        assert_eq!(nepal.is_daylight(at([2026, 7, 10, 0, 0, 0])), None);

        let dublin = TimeZone::parse("IST-1GMT0,M10.5.0,M3.5.0/1").expect("Dublin");
        assert_eq!((dublin.bias, dublin.daylight_bias), (0, -60));
        assert_eq!(dublin.is_daylight(at([2026, 7, 10, 0, 0, 0])), Some(true));

        let cairo = TimeZone::parse("EET-2EEST,M4.5.5/0,M10.5.4/24").expect("Cairo");
        assert_eq!(cairo.standard_date, [0, 10, 4, 5, 23, 59, 59, 999]);
        assert_eq!(TimeZone::parse("nonsense"), None);
    }
}
