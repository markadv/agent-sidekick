use serde_json::Value;

pub fn is_record(value: &Value) -> bool {
    matches!(value, Value::Object(_) | Value::Array(_))
}

pub fn is_object_not_array(value: &Value) -> bool {
    matches!(value, Value::Object(_))
}

pub trait NumValue {
    fn finite_number(&self) -> Option<f64>;
}

impl NumValue for f64 {
    fn finite_number(&self) -> Option<f64> {
        self.is_finite().then_some(*self)
    }
}

impl NumValue for str {
    fn finite_number(&self) -> Option<f64> {
        None
    }
}

impl NumValue for Value {
    fn finite_number(&self) -> Option<f64> {
        self.as_f64().filter(|number| number.is_finite())
    }
}

impl<T: NumValue + ?Sized> NumValue for &T {
    fn finite_number(&self) -> Option<f64> {
        <T as NumValue>::finite_number(*self)
    }
}

pub fn num<T: NumValue>(value: T) -> f64 {
    value.finite_number().unwrap_or(0.0)
}

pub fn error_message(err: impl std::fmt::Display) -> String {
    err.to_string()
}

/// JS `Date.prototype.toISOString`: `YYYY-MM-DDTHH:MM:SS.mmmZ` in UTC.
pub fn iso_timestamp(time: std::time::SystemTime) -> String {
    let since_epoch = time.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let seconds = since_epoch.as_secs() as i64;
    let day_seconds = seconds.rem_euclid(86_400);
    // Days to civil date: Howard Hinnant's days_from_civil inverse.
    let shifted = seconds.div_euclid(86_400) + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        day_seconds / 3_600,
        (day_seconds % 3_600) / 60,
        day_seconds % 60,
        since_epoch.subsec_millis()
    )
}

/// Resolves on SIGINT or SIGTERM (Ctrl-C on Windows); never resolves if no handler can be installed.
pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let (Ok(mut interrupt), Ok(mut terminate)) =
            (signal(SignalKind::interrupt()), signal(SignalKind::terminate()))
        else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn iso_timestamp_prints_utc_dates_as_js_to_iso_string() {
        use std::time::{Duration, UNIX_EPOCH};
        let at = |secs: u64, millis: u64| UNIX_EPOCH + Duration::from_millis(secs * 1000 + millis);
        assert_eq!(super::iso_timestamp(at(0, 0)), "1970-01-01T00:00:00.000Z");
        assert_eq!(super::iso_timestamp(at(1_767_258_000, 7)), "2026-01-01T09:00:00.007Z");
        assert_eq!(super::iso_timestamp(at(951_782_400, 0)), "2000-02-29T00:00:00.000Z");
        assert_eq!(super::iso_timestamp(at(1_798_761_599, 999)), "2026-12-31T23:59:59.999Z");
    }

    use super::{error_message, is_object_not_array, is_record, num};
    use serde_json::json;

    #[test]
    fn is_record_accepts_arrays_is_object_not_array_does_not() {
        assert!(is_record(&json!([])));
        assert!(!is_object_not_array(&json!([])));
        assert!(is_object_not_array(&json!({ "a": 1 })));
        assert!(!is_record(&serde_json::Value::Null));
    }

    #[test]
    fn num_keeps_finite_numbers_only() {
        assert_eq!(num(3.0), 3.0);
        assert_eq!(num(f64::NAN), 0.0);
        assert_eq!(num("3"), 0.0);
    }

    #[test]
    fn error_message_reads_error_message_else_string() {
        let error = std::io::Error::other("boom");
        assert_eq!(error_message(error), "boom");
        assert_eq!(error_message(42), "42");
    }
}
