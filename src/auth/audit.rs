//! Security audit trail: one structured event per authentication decision, on the tracing target
//! `astrea::audit`. Callers pass identifiers and fixed reasons, never credentials or tokens.

pub(crate) const SUCCESS: &str = "success";
pub(crate) const FAILURE: &str = "failure";

/// Longest subject written to the log; it can be an unverified value from the request.
const MAX_SUBJECT_CHARS: usize = 254;

pub(crate) fn record(
    event: &str,
    outcome: &str,
    subject: &str,
    role: &str,
    reason: &str,
    client: &str,
) {
    let subject: String = subject.chars().take(MAX_SUBJECT_CHARS).collect();
    let subject = subject.as_str();
    let client: String = client.chars().take(MAX_SUBJECT_CHARS).collect();
    let client = client.as_str();
    // String fields are written with their Debug form, so control characters are escaped.
    if outcome == SUCCESS {
        tracing::info!(target: "astrea::audit", event, outcome, subject, role, reason, client);
    } else {
        tracing::warn!(target: "astrea::audit", event, outcome, subject, role, reason, client);
    }
}
