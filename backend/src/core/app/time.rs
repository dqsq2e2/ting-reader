//! Time-zone preference helpers.
//!
//! The backend always generates and stores timestamps in UTC. This module only
//! validates a display preference and, for the first FPK installation, reads a
//! fnOS-provided IANA time-zone name. It does not change the process clock,
//! SQLite functions, or log timestamp generation.

use super::error::{InputErrorKind, Result, TingError};
use chrono_tz::Tz;

pub const DEFAULT_TIME_ZONE: &str = "UTC";

pub fn parse_time_zone(value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty() {
        return Err(TingError::validation(
            InputErrorKind::MissingField,
            "parse_time_zone",
            "Time zone cannot be empty".into(),
        ));
    }

    value
        .parse::<Tz>()
        .map(|time_zone| time_zone.name().to_string())
        .map_err(|error| {
            TingError::validation(
                InputErrorKind::UnsupportedValue,
                "parse_time_zone",
                format!("Unsupported IANA time zone: {value}"),
            )
            .with_source(anyhow::Error::new(error))
        })
}

/// Read the system time zone provided by fnOS 1.2.1200 and later.
/// If unavailable or invalid, keep the application's default display time zone.
pub fn initial_time_zone_from_env() -> Option<String> {
    std::env::var("TRIM_SYS_TIMEZONE")
        .ok()
        .and_then(|value| parse_time_zone(&value).ok())
}
