use std::fmt;

/// A calendar date and wall-clock time. It goes into the BWF `bext` chunk, the folder name
/// and the journal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CivilTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

impl CivilTime {
    /// UTC calendar time from Unix seconds (proleptic Gregorian, civil-from-days algorithm).
    pub fn from_unix_utc(secs: i64) -> Self {
        let days = secs.div_euclid(86_400);
        let rem = secs.rem_euclid(86_400);
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
        let year = (yoe + era * 400 + i64::from(month <= 2)).clamp(0, 9999) as u16;
        CivilTime {
            year,
            month,
            day,
            hour: (rem / 3600) as u8,
            minute: (rem % 3600 / 60) as u8,
            second: (rem % 60) as u8,
        }
    }

    fn from_chrono<Tz: chrono::TimeZone>(dt: &chrono::DateTime<Tz>) -> Self {
        use chrono::{Datelike, Timelike};
        CivilTime {
            year: dt.year().clamp(0, 9999) as u16,
            month: dt.month() as u8,
            day: dt.day() as u8,
            hour: dt.hour() as u8,
            minute: dt.minute() as u8,
            second: dt.second().min(60) as u8,
        }
    }

    /// Local calendar time from Unix seconds, using the machine's time zone (`TZ` /
    /// `/etc/localtime`). Falls back to UTC if the timestamp cannot be represented locally.
    pub fn from_unix_local(secs: i64) -> Self {
        use chrono::{Local, TimeZone};
        match Local.timestamp_opt(secs, 0).earliest() {
            Some(dt) => Self::from_chrono(&dt),
            None => Self::from_unix_utc(secs),
        }
    }

    /// Current local wall-clock time.
    pub fn now_local() -> Self {
        Self::from_chrono(&chrono::Local::now())
    }

    /// Seconds since 1970-01-01 00:00:00 if this time is read as UTC. Only used to measure the
    /// length of a pause in one consistent frame.
    pub fn to_unix_secs(&self) -> i64 {
        let y = i64::from(self.year) - i64::from(self.month <= 2);
        let era = y.div_euclid(400);
        let yoe = y.rem_euclid(400);
        let m = i64::from(self.month);
        let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(self.day) - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        let days = era * 146_097 + doe - 719_468;
        days * 86_400
            + i64::from(self.hour) * 3600
            + i64::from(self.minute) * 60
            + i64::from(self.second)
    }

    /// `2026-12-12`
    pub fn date(&self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    /// `19:30:05`
    pub fn time(&self) -> String {
        format!("{:02}:{:02}:{:02}", self.hour, self.minute, self.second)
    }

    /// `1930`, safe in file names.
    pub fn time_hm(&self) -> String {
        format!("{:02}{:02}", self.hour, self.minute)
    }

    /// `2026-12-12T19:30:05`, the journal form.
    pub fn to_iso(&self) -> String {
        format!("{}T{}", self.date(), self.time())
    }

    /// Parses the journal form.
    pub fn parse_iso(s: &str) -> Option<Self> {
        let (d, t) = s.split_once('T')?;
        let mut d = d.split('-');
        let mut t = t.split(':');
        let c = CivilTime {
            year: d.next()?.parse().ok()?,
            month: d.next()?.parse().ok()?,
            day: d.next()?.parse().ok()?,
            hour: t.next()?.parse().ok()?,
            minute: t.next()?.parse().ok()?,
            second: t.next()?.parse().ok()?,
        };
        let ok = (1..=12).contains(&c.month)
            && (1..=31).contains(&c.day)
            && c.hour < 24
            && c.minute < 60
            && c.second < 61;
        ok.then_some(c)
    }
}

impl fmt::Display for CivilTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_iso())
    }
}

/// `0:42`, `12:31` or `1:02:03`: a length in seconds for labels.
pub(crate) fn clock_text(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs % 3600 / 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}
