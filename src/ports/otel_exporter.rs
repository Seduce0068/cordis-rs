//! OTLP exporter seam for telemetry (phase 1).
//!
//! Source: `packages/telemetry/` in deepseek-ai/deepseek-harness (MIT), read as
//! untrusted reference data. Adds a redacting exporter boundary and a fake
//! collector for local verification, without changing `EventLogReporter`.

use std::sync::{Arc, RwLock};

use crate::services::telemetry::{EventRecord, TelemetryError};

/// Attribute keys that may carry real values to an exporter. Everything else
/// is replaced with `[redacted]` before leaving this module.
pub const ALLOWED_ATTRIBUTE_KEYS: [&str; 4] = ["session_id", "tool", "status", "duration_ms"];

/// Maximum characters retained for event names / attribute values in an OTLP
/// payload (swarm review R4-OB02). Values beyond this are truncated with a
/// marker so external input cannot inflate the payload.
pub const MAX_NAME_LEN: usize = 256;
pub const MAX_VALUE_LEN: usize = 1024;
pub const MAX_SESSION_ID_LEN: usize = 256;
const TRUNCATION_MARKER: &str = "…[truncated]";

/// Character-based truncation (UTF-8 safe) that strictly enforces `max_chars`.
/// Already-truncated values satisfy `chars.len() <= max_chars` and return
/// unchanged, so re-running `redact_record` stays idempotent without allowing
/// untrusted input to bypass the cap by appending `TRUNCATION_MARKER`.
fn truncate_chars(value: &str, max_chars: usize) -> String {
    let mut chars: Vec<char> = value.chars().collect();
    if chars.len() <= max_chars {
        return value.to_string();
    }
    let marker_len = TRUNCATION_MARKER.chars().count();
    if max_chars < marker_len {
        chars.truncate(max_chars);
        return chars.into_iter().collect();
    }
    let budget = max_chars - marker_len;
    chars.truncate(budget);
    let mut result: String = chars.into_iter().collect();
    result.push_str(TRUNCATION_MARKER);
    result
}

/// Export one batch of (already redacted) records.
pub trait OTelExporter: Send + Sync + 'static {
    fn export(&self, records: &[EventRecord]) -> Result<(), TelemetryError>;
}

/// Replace untrusted attribute values with `[redacted]` unless the key is on
/// the allowlist. Event names are sanitized (control characters removed).
pub fn redact_record(record: &EventRecord) -> EventRecord {
    let sanitized_name: String = record.name.chars().filter(|ch| !ch.is_control()).collect();
    let name = truncate_chars(&sanitized_name, MAX_NAME_LEN);
    let attributes = record
        .attributes
        .iter()
        .map(|(key, value)| {
            // Classify by the original key: sanitizing before this check
            // could turn "too\nl" into an allowlisted "tool" (fail-open).
            let safe = ALLOWED_ATTRIBUTE_KEYS.contains(&key.as_str());
            let safe_key: String = key.chars().filter(|ch| !ch.is_control()).collect();
            let safe_key = truncate_chars(&safe_key, MAX_NAME_LEN);
            (
                safe_key,
                if safe {
                    // Allowlisted keys still carry untrusted values (e.g. a
                    // model-supplied tool name): strip control chars so they
                    // cannot forge log lines (R4-OB02).
                    let sanitized: String = value.chars().filter(|ch| !ch.is_control()).collect();
                    let cap = if key == "session_id" {
                        MAX_SESSION_ID_LEN
                    } else {
                        MAX_VALUE_LEN
                    };
                    truncate_chars(&sanitized, cap)
                } else {
                    "[redacted]".to_string()
                },
            )
        })
        .collect();
    EventRecord {
        name,
        attributes,
        seq: record.seq,
    }
}

/// Wrap an exporter so redaction happens exactly once, at the seam, regardless
/// of the concrete exporter implementation.
pub struct RedactingExporter {
    inner: Arc<dyn OTelExporter>,
    /// Count of inner export failures (swarm review R4-OB04). Kept on the
    /// exporter, not the reporter: export ownership lives here. Atomic so a
    /// clone shared across threads accumulates one total.
    failures: Arc<std::sync::atomic::AtomicU64>,
}

impl Clone for RedactingExporter {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            failures: self.failures.clone(),
        }
    }
}

impl RedactingExporter {
    pub fn new(inner: Arc<dyn OTelExporter>) -> Self {
        Self {
            inner,
            failures: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    /// Number of inner export failures observed. The export API itself keeps
    /// returning Ok so telemetry never fails the host operation (R4-OB04).
    pub fn failures(&self) -> u64 {
        self.failures.load(std::sync::atomic::Ordering::Acquire)
    }
}

impl OTelExporter for RedactingExporter {
    fn export(&self, records: &[EventRecord]) -> Result<(), TelemetryError> {
        let redacted: Vec<EventRecord> = records.iter().map(redact_record).collect();
        // Telemetry failures must never fail the host operation, but they are
        // counted so an operator can detect a dead exporter via failures().
        if self.inner.export(&redacted).is_err() {
            self.failures
                .fetch_add(1, std::sync::atomic::Ordering::Release);
        }
        Ok(())
    }
}

/// In-memory collector for local verification: records every exported batch.
///
/// TEST ONLY: this collector never sends telemetry anywhere. Use a real
/// `OTelExporter` implementation in deployed hosts (swarm review R13-OW07).
#[derive(Clone, Default)]
pub struct FakeCollector {
    batches: Arc<RwLock<Vec<Vec<EventRecord>>>>,
}

impl FakeCollector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn batches(&self) -> Vec<Vec<EventRecord>> {
        self.batches
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl OTelExporter for FakeCollector {
    fn export(&self, records: &[EventRecord]) -> Result<(), TelemetryError> {
        self.batches
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(records.to_vec());
        Ok(())
    }
}

/// Build an OTLP/HTTP JSON log payload from records (no network I/O here).
pub fn otlp_payload(records: &[EventRecord]) -> serde_json::Value {
    // Legacy adapter: every record gets the export timestamp. Use
    // `otlp_payload_with_timestamps` for per-event times (swarm review R9-ST02).
    // Pass milliseconds (not nanos) to avoid u64 overflow in the per-event
    // conversion; the export time is rendered unchanged by the adapter path.
    let export_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    let timestamps: Vec<u64> = records.iter().map(|_| export_ms).collect();
    otlp_payload_with_timestamps(records, &timestamps)
}

/// Build an OTLP payload with a per-event Unix timestamp (milliseconds).
/// `timestamps` must have the same length as `records`; mismatches fall back
/// to the export time for the missing entries (swarm review R9-ST02).
pub fn otlp_payload_with_timestamps(
    records: &[EventRecord],
    timestamps_ms: &[u64],
) -> serde_json::Value {
    // Always redact at the payload boundary: callers must not be able to leak
    // raw secrets by passing `EventLogReporter::events()` directly (R4-OB01).
    // redact_record is idempotent, so pre-redacted records stay unchanged.
    let safe: Vec<EventRecord> = records.iter().map(redact_record).collect();
    let now_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos().to_string())
        .unwrap_or_else(|_| "0".to_string());
    serde_json::json!({
        "resourceLogs": [{
            "scopeLogs": [{
                "logRecords": safe.iter().enumerate().map(|(index, record)| serde_json::json!({
                    "timeUnixNano": timestamps_ms.get(index)
                        .map(|ms| ms.saturating_mul(1_000_000).to_string())
                        .unwrap_or_else(|| now_ns.clone()),
                    "severityNumber": 9,
                    "name": record.name,
                    "body": { "stringValue": record.name },
                    "attributes": record.attributes.iter().map(|(key, value)| {
                        serde_json::json!({ "key": key, "value": { "stringValue": value } })
                    }).collect::<Vec<_>>(),
                })).collect::<Vec<_>>()
            }]
        }]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_chars_strictly_enforces_small_limits() {
        let marker_len = TRUNCATION_MARKER.chars().count();
        for limit in 0..marker_len {
            let out = truncate_chars("あいうえおかきくけこさしすせそ", limit);
            assert_eq!(out.chars().count(), limit);
        }
    }

    #[test]
    fn truncate_chars_blocks_forged_marker_cap_bypass_and_is_idempotent() {
        let forged = format!("{}{}", "x".repeat(500), TRUNCATION_MARKER);
        let once = truncate_chars(&forged, 32);
        assert_eq!(once.chars().count(), 32);
        assert!(once.ends_with(TRUNCATION_MARKER));

        let twice = truncate_chars(&once, 32);
        assert_eq!(twice, once);
    }

    #[test]
    fn redact_record_caps_forged_oversized_session_id_idempotently() {
        let forged = format!(
            "{}{}",
            "s".repeat(MAX_SESSION_ID_LEN + 100),
            TRUNCATION_MARKER
        );
        let rec = EventRecord {
            name: "test.event".to_string(),
            attributes: std::collections::HashMap::from([("session_id".to_string(), forged)]),
            seq: 1,
        };
        let once = redact_record(&rec);
        let sid = once.attributes.get("session_id").expect("session_id");
        assert_eq!(sid.chars().count(), MAX_SESSION_ID_LEN);
        assert!(sid.ends_with(TRUNCATION_MARKER));
        let twice = redact_record(&once);
        assert_eq!(twice, once);
    }
}
