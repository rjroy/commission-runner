//! Error classification + secret redaction for the `pi-rpc` backend.
//!
//! Two responsibilities:
//!
//! 1. Translate a [`PiErrorKind`] variant into the runner's [`BackendError`]
//!    (REQ-PI-RPC-15). The kind set mirrors the structural failure modes of the
//!    pi subprocess lifecycle. Auth detection is best-effort: we substring-match
//!    a small set of well-known auth signals against the error text.
//! 2. Redact the v1 secret-pattern set from any string before it leaves the
//!    backend (REQ-PI-RPC-16). The patterns are compiled into the binary; they
//!    are not operator-configurable in v1 (REQ-PI-RPC-16a).
//!
//! The `redact_secrets` pass runs in two stages so that `Bearer <token>`
//! preserves the literal `Bearer ` prefix while everything else is replaced
//! whole.

use std::sync::LazyLock;
use std::time::Instant;

use regex::Regex;

use crate::backend::{BackendError, BackendErrorCode};

/// Auth-signal substrings (case-insensitive) that, when present in error text,
/// escalate the classification to `Auth` regardless of `code_hint`.
///
/// Identical to REQ-CLAUDE-16's v1 set per REQ-PI-RPC-16.
// Consumed by classify (Phase 2) and re-exported to the factory/runner in
// Phase 4/5; allow dead_code until those modules exist.
#[allow(dead_code)]
pub(super) const AUTH_SIGNALS: &[&str] =
    &["401", "unauthorized", "login", "api key", "authenticate"];

/// Pass 1 redaction: alternation of full-match patterns. Each match is replaced
/// with the literal `<redacted>` marker (REQ-PI-RPC-16).
///
/// - Anthropic-style API keys: `sk-ant-` + 20+ chars from `[A-Za-z0-9_-]`.
/// - AWS-style access key IDs: `AKIA` + exactly 16 chars from `[0-9A-Z]`.
static FULL_MATCH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"sk-ant-[A-Za-z0-9_-]{20,}|AKIA[0-9A-Z]{16}").unwrap());

/// Pass 2 redaction: prefix-preserving Bearer token pattern. Only the token
/// portion is replaced; the literal `Bearer ` prefix survives. Bearer is
/// case-sensitive per HTTP convention.
static BEARER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?P<prefix>Bearer\s+)[A-Za-z0-9._-]{20,}").unwrap());

/// Replace v1 secret-pattern matches with `<redacted>`.
///
/// Two passes run in sequence. Adding a new full-match pattern means extending
/// [`FULL_MATCH_RE`]; adding a new prefix-preserving pattern means a new
/// `LazyLock<Regex>` and a third pass.
#[must_use]
pub fn redact_secrets(input: &str) -> String {
    let after_pass1 = FULL_MATCH_RE.replace_all(input, "<redacted>");
    BEARER_RE
        .replace_all(&after_pass1, "${prefix}<redacted>")
        .into_owned()
}

/// Structural failure modes of the pi subprocess lifecycle.
///
/// Each variant describes where the failure occurred, not the severity.
/// [`classify`] maps these to [`BackendErrorCode`] values, with auth-signal
/// detection overriding the variant-derived code when credentials appear in the
/// error text.
// Variants are constructed by the runner added in Phase 5; allow dead_code
// until that module exists.
#[allow(dead_code)]
#[derive(Clone, Copy)]
pub(super) enum PiErrorKind {
    /// The pi agent process exited with a non-zero status or reported an error.
    AgentError,
    /// All retry attempts were exhausted before the run succeeded.
    RetryExhausted,
    /// The stdout pipe from the pi process closed unexpectedly.
    StdoutClosed,
    /// The JSON received from the pi process could not be parsed.
    MalformedJson,
    /// The pi process could not be spawned.
    SpawnFailed,
    /// Writing to the pi process's stdin failed.
    StdinWriteFailed,
}

/// Classify an error into a [`BackendError`] (REQ-PI-RPC-15).
///
/// `error_text` is the raw failure message. `code_hint` indicates the
/// structural source of the failure. `start` is the run-start instant; the
/// duration is computed at the moment of classification.
///
/// Auth detection runs first against `error_text` (case-insensitive). Any
/// recognized auth signal overrides `code_hint` with `BackendErrorCode::Auth`,
/// giving operators a clear, fixable diagnosis regardless of which lifecycle
/// stage raised the error.
///
/// `retryable` is hard-coded per code: `false` for `Auth`, `Internal`, and
/// `Protocol`; `true` for `Transport`. The runner's retry policy is the final
/// word (REQ-BACKEND-9).
// Called by the runner added in Phase 5; allow dead_code until then.
#[allow(dead_code)]
#[must_use]
pub(super) fn classify(error_text: &str, code_hint: PiErrorKind, start: Instant) -> BackendError {
    let has_auth = AUTH_SIGNALS
        .iter()
        .any(|s| error_text.to_lowercase().contains(s));

    let (code, retryable) = if has_auth {
        (BackendErrorCode::Auth, false)
    } else {
        match code_hint {
            PiErrorKind::RetryExhausted
            | PiErrorKind::StdoutClosed
            | PiErrorKind::StdinWriteFailed => (BackendErrorCode::Transport, true),
            PiErrorKind::MalformedJson => (BackendErrorCode::Protocol, false),
            PiErrorKind::AgentError | PiErrorKind::SpawnFailed => {
                (BackendErrorCode::Internal, false)
            }
        }
    };

    BackendError::new(
        code,
        redact_secrets(error_text),
        elapsed_ms(start),
        retryable,
    )
}

/// Clamp elapsed time to `u64::MAX` milliseconds.
///
/// Lives here (alongside `classify`) because this module is the primary error
/// attribution site for the pi-rpc backend. Runners that need wall-clock
/// attribution outside of error paths call this directly.
// Called by the runner added in Phase 5; allow dead_code until then.
#[allow(dead_code)]
pub(super) fn elapsed_ms(start: Instant) -> u64 {
    let elapsed = start.elapsed().as_millis();
    u64::try_from(elapsed.min(u128::from(u64::MAX))).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> Instant {
        Instant::now()
    }

    // --- Redaction -----------------------------------------------------------

    #[test]
    fn redact_api_key() {
        let input = "error: sk-ant-abcdefghijklmnopqrstu123";
        let out = redact_secrets(input);
        assert!(out.contains("<redacted>"), "marker absent: {out}");
        assert!(!out.contains("sk-ant-"), "key leaked: {out}");
    }

    #[test]
    fn redact_aws_key() {
        let input = "AKIA1234567890ABCDEF";
        let out = redact_secrets(input);
        assert_eq!(out, "<redacted>");
    }

    #[test]
    fn redact_bearer_token() {
        let input = "Authorization: Bearer eyJhbGciOiJSUzI1NiIsInR5cCI6Ikp";
        let out = redact_secrets(input);
        assert!(out.contains("Bearer <redacted>"), "prefix missing: {out}");
        assert!(
            !out.contains("eyJhbGciOiJSUzI1NiIsInR5cCI6Ikp"),
            "token leaked: {out}"
        );
    }

    #[test]
    fn redact_multi_match() {
        let input =
            "key=sk-ant-AAAAAAAAAAAAAAAAAAAAAAAAAA auth=Bearer eyJhbGciOiJSUzI1NiIsInR5cCI6Ikp";
        let out = redact_secrets(input);
        assert!(!out.contains("sk-ant-"), "api key leaked: {out}");
        assert!(
            !out.contains("eyJhbGciOiJSUzI1NiIsInR5cCI6Ikp"),
            "bearer token leaked: {out}"
        );
        // Both markers present
        assert_eq!(
            out.matches("<redacted>").count(),
            2,
            "expected two redactions: {out}"
        );
    }

    #[test]
    fn redact_passthrough() {
        let input = "connection refused: no secrets here";
        assert_eq!(redact_secrets(input), input);
    }

    #[test]
    fn short_token_not_redacted() {
        // Under the 20-char minimum; must pass through unchanged.
        let input = "Bearer short";
        assert_eq!(redact_secrets(input), input);
    }

    // --- Classification ------------------------------------------------------

    #[test]
    fn classify_agent_error_no_auth() {
        let err = classify(
            "subprocess exited with code 1",
            PiErrorKind::AgentError,
            now(),
        );
        assert_eq!(err.code, BackendErrorCode::Internal);
        assert!(!err.retryable);
    }

    #[test]
    fn classify_agent_error_with_auth() {
        let err = classify(
            "401 unauthorized response from pi",
            PiErrorKind::AgentError,
            now(),
        );
        assert_eq!(err.code, BackendErrorCode::Auth);
        assert!(!err.retryable);
    }

    #[test]
    fn classify_retry_exhausted() {
        let err = classify("all retries exhausted", PiErrorKind::RetryExhausted, now());
        assert_eq!(err.code, BackendErrorCode::Transport);
        assert!(err.retryable);
    }

    #[test]
    fn classify_retry_exhausted_with_auth() {
        let err = classify(
            "api key rejected after retries",
            PiErrorKind::RetryExhausted,
            now(),
        );
        assert_eq!(err.code, BackendErrorCode::Auth);
        assert!(!err.retryable);
    }

    #[test]
    fn classify_stdout_closed() {
        let err = classify(
            "stdout pipe closed unexpectedly",
            PiErrorKind::StdoutClosed,
            now(),
        );
        assert_eq!(err.code, BackendErrorCode::Transport);
        assert!(err.retryable);
    }

    #[test]
    fn classify_malformed_json() {
        let err = classify(
            "unexpected token at line 1",
            PiErrorKind::MalformedJson,
            now(),
        );
        assert_eq!(err.code, BackendErrorCode::Protocol);
        assert!(!err.retryable);
    }

    #[test]
    fn classify_spawn_failed() {
        let err = classify("no such file or directory", PiErrorKind::SpawnFailed, now());
        assert_eq!(err.code, BackendErrorCode::Internal);
        assert!(!err.retryable);
    }

    #[test]
    fn classify_stdin_write_failed() {
        let err = classify("broken pipe", PiErrorKind::StdinWriteFailed, now());
        assert_eq!(err.code, BackendErrorCode::Transport);
        assert!(err.retryable);
    }

    #[test]
    fn duration_ms_in_error() {
        let start = Instant::now();
        let err = classify("some failure", PiErrorKind::AgentError, start);
        // duration_ms is u64; it is always >= 0. Verify the field is populated
        // (non-fabricated) by checking it doesn't exceed a generous upper bound
        // for a test that runs in milliseconds.
        let _ = err.duration_ms; // field is accessible
        assert!(
            err.duration_ms < 5_000,
            "duration_ms suspiciously large: {}",
            err.duration_ms
        );
    }
}
