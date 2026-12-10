use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cortana_core::ModelError;
use reqwest::{Response, header};

pub(super) fn retryable_status(status: u16) -> bool {
    matches!(status, 408 | 409 | 425 | 429 | 500..=599)
}

pub(super) fn request_error(provider: &str, error: reqwest::Error) -> ModelError {
    let retryable = !error.is_builder()
        && !error.is_redirect()
        && !error.is_decode()
        && (error.is_connect() || error.is_timeout() || error.is_request() || error.is_body());
    transport_error(provider, error, retryable)
}

pub(super) fn transport_error(context: &str, error: reqwest::Error, retryable: bool) -> ModelError {
    let error = error.without_url();
    let detail = if error.is_timeout() {
        "request timed out".to_owned()
    } else {
        error.to_string()
    };
    ModelError::new(format!("{context}: {detail}"), retryable).with_source(Box::new(error))
}

pub(super) fn retry_after(response: &Response) -> Option<Duration> {
    let value = response.headers().get(header::RETRY_AFTER)?.to_str().ok()?;
    retry_after_at(value, SystemTime::now())
}

fn retry_after_at(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Some(Duration::from_secs(value.parse().unwrap_or(u64::MAX)));
    }

    // IMF-fixdate has a fixed ASCII layout, e.g. Sun, 06 Nov 1994 08:49:37 GMT.
    let bytes = value.as_bytes();
    if bytes.len() != 29
        || &bytes[3..5] != b", "
        || [bytes[7], bytes[11], bytes[16]] != *b"   "
        || [bytes[19], bytes[22]] != *b"::"
        || &bytes[25..] != b" GMT"
        || !matches!(
            &bytes[..3],
            b"Mon" | b"Tue" | b"Wed" | b"Thu" | b"Fri" | b"Sat" | b"Sun"
        )
    {
        return None;
    }
    let number = |part: &[u8]| -> Option<i64> {
        part.iter().try_fold(0, |value, &byte| {
            byte.is_ascii_digit()
                .then(|| value * 10 + i64::from(byte - b'0'))
        })
    };
    let day = number(&bytes[5..7])?;
    let month = [
        b"Jan", b"Feb", b"Mar", b"Apr", b"May", b"Jun", b"Jul", b"Aug", b"Sep", b"Oct", b"Nov",
        b"Dec",
    ]
    .iter()
    .position(|name| *name == &bytes[8..11])?;
    let year = number(&bytes[12..16])?;
    let hour = number(&bytes[17..19])?;
    let minute = number(&bytes[20..22])?;
    let second = number(&bytes[23..25])?;
    let leap_year = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let mut month_lengths = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    month_lengths[1] += i64::from(leap_year);
    if year == 0
        || !(1..=month_lengths[month]).contains(&day)
        || hour >= 24
        || minute >= 60
        || second >= 60
    {
        return None;
    }

    let leap_days = |year| year / 4 - year / 100 + year / 400;
    let days = (year - 1970) * 365 + leap_days(year - 1) - leap_days(1969)
        + month_lengths[..month].iter().sum::<i64>()
        + day
        - 1;
    let seconds = days * 86_400 + hour * 3_600 + minute * 60 + second;
    let distance = Duration::from_secs(seconds.unsigned_abs());
    let date = if seconds < 0 {
        UNIX_EPOCH.checked_sub(distance)?
    } else {
        UNIX_EPOCH.checked_add(distance)?
    };
    Some(date.duration_since(now).unwrap_or_default())
}

fn delay(attempt: usize, base: Duration, max: Duration, retry_after: Option<Duration>) -> Duration {
    let cap = max.max(base);
    let factor = 1u32.checked_shl(attempt.min(30) as u32).unwrap_or(u32::MAX);
    let exponential = base.saturating_mul(factor).min(cap);
    retry_after
        .map_or(exponential, |hint| exponential.max(hint))
        .min(cap)
}

pub(super) async fn wait_to_retry(
    attempt: usize,
    max_retries: usize,
    base: Duration,
    max: Duration,
    status: Option<u16>,
    retry_after: Option<Duration>,
) {
    let delay = delay(attempt, base, max, retry_after);
    tracing::warn!(
        attempt = attempt + 1,
        max_retries,
        status,
        delay_ms = %delay.as_millis(),
        "Retrying model request"
    );
    tokio::time::sleep(delay).await;
}

const ERROR_DETAIL_LIMIT: usize = 2048;

pub(super) fn secret(authorization: Option<&header::HeaderValue>) -> Option<&str> {
    std::str::from_utf8(authorization?.as_bytes())
        .ok()?
        .strip_prefix("Bearer ")
        .filter(|key| !key.is_empty())
}

pub(super) fn error_detail(text: &str, secret: Option<&str>, truncated: bool) -> String {
    let mut text = match secret {
        Some(key) => text.replace(key, "[redacted]"),
        None => text.to_owned(),
    };
    let lower = text.to_ascii_lowercase();
    if let Some(index) = [
        "http://",
        "https://",
        r"http:\/\/",
        r"https:\/\/",
        "bearer ",
        "bearer\t",
        "bearer\r",
        "bearer\n",
        r"bearer\t",
        r"bearer\r",
        r"bearer\n",
    ]
    .into_iter()
    .filter_map(|marker| lower.find(marker))
    .min()
    {
        text.truncate(index);
        text.push_str("[redacted]");
    }
    if text.len() > ERROR_DETAIL_LIMIT || truncated {
        text.truncate(text.floor_char_boundary(ERROR_DETAIL_LIMIT - '…'.len_utf8()));
        text.push('…');
    }
    text
}

pub(super) async fn status_error(
    provider: &str,
    mut response: Response,
    secret: Option<&str>,
) -> ModelError {
    let status = response.status();
    let retryable = retryable_status(status.as_u16());
    let budget = ERROR_DETAIL_LIMIT + secret.map_or(0, str::len) + 1;
    let mut bytes = Vec::new();
    while bytes.len() < budget {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                bytes.extend_from_slice(&chunk[..chunk.len().min(budget - bytes.len())]);
            }
            Ok(None) => break,
            Err(error) if bytes.is_empty() => {
                let error = error.without_url();
                return ModelError::http(
                    status.as_u16(),
                    format!("{provider} HTTP {status} (reading error body: {error})"),
                    retryable,
                )
                .with_source(Box::new(error));
            }
            Err(_) => break,
        }
    }
    let body = error_detail(
        &String::from_utf8_lossy(&bytes),
        secret,
        bytes.len() == budget,
    );
    ModelError::http(
        status.as_u16(),
        format!("{provider} HTTP {status}: {body}"),
        retryable,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryability_is_limited_to_transient_http_statuses() {
        for status in [408, 409, 425, 429, 500, 502, 503, 529, 599] {
            assert!(retryable_status(status), "{status}");
        }
        for status in [302, 400, 401, 402, 403, 404, 413, 415, 422, 499, 600] {
            assert!(!retryable_status(status), "{status}");
        }
    }

    #[test]
    fn error_details_remove_echoed_secrets_and_endpoints() {
        for input in [
            "invalid key-example from https://example.test/private",
            r"invalid key-example from HTTPS:\/\/example.test/private",
            "invalid key-example from Bearer\ttoken-public",
        ] {
            let detail = error_detail(input, Some("key-example"), false);
            assert_eq!(detail, "invalid [redacted] from [redacted]");
        }
    }

    #[test]
    fn backoff_escalates_until_the_cap_even_with_zero_retry_after() {
        let base = Duration::from_secs(1);
        let cap = Duration::from_secs(10);
        for (attempt, seconds) in [1, 2, 4, 8, 10, 10].into_iter().enumerate() {
            assert_eq!(
                delay(attempt, base, cap, Some(Duration::ZERO)),
                Duration::from_secs(seconds)
            );
        }
        assert_eq!(delay(usize::MAX, base, Duration::ZERO, None), base);
    }

    #[test]
    fn retry_after_accepts_seconds_and_imf_fixdate() {
        let now = UNIX_EPOCH + Duration::from_secs(784_111_777);
        let base = Duration::from_secs(1);
        let cap = Duration::from_secs(10);
        for value in ["7", "Sun, 06 Nov 1994 08:49:44 GMT"] {
            let hint = retry_after_at(value, now);
            assert_eq!(hint, Some(Duration::from_secs(7)));
            assert_eq!(delay(0, base, cap, hint), Duration::from_secs(7));
            assert_eq!(
                delay(0, base, Duration::from_secs(5), hint),
                Duration::from_secs(5)
            );
        }
        assert_eq!(
            retry_after_at("Sun, 06 Nov 1994 08:49:36 GMT", now),
            Some(Duration::ZERO)
        );
        assert_eq!(
            retry_after_at("Tue, 29 Feb 2000 00:00:00 GMT", UNIX_EPOCH),
            Some(Duration::from_secs(951_782_400))
        );
        for value in [
            "",
            "-10",
            "Sun, 31 Feb 2026 00:00:00 GMT",
            "Sun, 06 Nov 1994 08:49:37 PST",
        ] {
            assert_eq!(retry_after_at(value, now), None, "{value}");
        }
    }
}
