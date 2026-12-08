//! Graph timestamps as milliseconds since the Unix epoch.
//!
//! Graph varies the fractional-second precision even within one message
//! (`…18:19:52Z` next to `…18:19:52.105Z`), so timestamps are never compared
//! as strings.

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use time::macros::format_description;

use crate::{Error, Result};

/// Parse an RFC 3339 timestamp from Graph. Sub-millisecond digits are
/// truncated, which can only make a "modified since" query fetch a message
/// twice, never miss one.
pub fn parse_ms(s: &str) -> Result<i64> {
    let parsed = OffsetDateTime::parse(s, &Rfc3339).or_else(|_| {
        // A few Graph properties omit the offset; they are UTC.
        OffsetDateTime::parse(&format!("{s}Z"), &Rfc3339)
    });
    let dt = parsed.map_err(|_| Error::Timestamp(s.to_owned()))?;
    i64::try_from(dt.unix_timestamp_nanos().div_euclid(1_000_000))
        .map_err(|_| Error::Timestamp(s.to_owned()))
}

pub fn parse_opt_ms(s: Option<&str>) -> Result<Option<i64>> {
    s.map(parse_ms).transpose()
}

/// Format for an OData `$filter`, e.g. `2026-12-08T09:30:00.123Z`.
pub fn format_ms(ms: i64) -> String {
    let dt = OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .unwrap_or(OffsetDateTime::UNIX_EPOCH);
    dt.format(format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    ))
    .expect("formatting a UTC timestamp")
}

/// Milliseconds since the epoch, now.
pub fn now_ms() -> i64 {
    i64::try_from(OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precision_varies() {
        assert_eq!(parse_ms("2021-03-01T18:19:52Z").unwrap(), 1_614_622_792_000);
        assert_eq!(
            parse_ms("2021-03-01T18:19:52.105Z").unwrap(),
            1_614_622_792_105
        );
        assert_eq!(
            parse_ms("2021-03-01T18:19:52.1Z").unwrap(),
            1_614_622_792_100
        );
        // Seven digits, as some Graph properties use: truncated, not rounded.
        assert_eq!(
            parse_ms("2021-03-01T18:19:52.1059999Z").unwrap(),
            1_614_622_792_105
        );
        // The string order of these two is the opposite of the time order.
        assert!("2021-03-01T18:19:52.105Z" < "2021-03-01T18:19:52Z");
        assert!(
            parse_ms("2021-03-01T18:19:52.105Z").unwrap()
                > parse_ms("2021-03-01T18:19:52Z").unwrap()
        );
    }

    #[test]
    fn offsets_and_missing_zone() {
        assert_eq!(
            parse_ms("2021-03-01T19:19:52+01:00").unwrap(),
            1_614_622_792_000
        );
        assert_eq!(parse_ms("2021-03-01T18:19:52").unwrap(), 1_614_622_792_000);
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_ms("yesterday").is_err());
        assert!(parse_ms("").is_err());
    }

    #[test]
    fn formats_for_filters() {
        assert_eq!(format_ms(1_614_622_792_105), "2021-03-01T18:19:52.105Z");
        assert_eq!(format_ms(1_614_622_792_000), "2021-03-01T18:19:52.000Z");
        assert_eq!(
            parse_ms(&format_ms(1_614_622_792_105)).unwrap(),
            1_614_622_792_105
        );
    }

    #[test]
    fn graph_minimum_date() {
        // Graph uses 0001-01-01 for "never" in some properties.
        assert!(parse_ms("0001-01-01T00:00:00Z").unwrap() < 0);
    }
}
