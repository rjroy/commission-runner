//! Error classification + secret redaction for the `claude-sdk` backend.
//!
//! Two responsibilities:
//!
//! 1. Translate a [`claude_agent_sdk_rs::ClaudeError`] into the runner's
//!    [`BackendError`] (REQ-CLAUDE-15). The SDK's variant set does not align
//!    one-to-one with our closed [`BackendErrorCode`] set; this is the bridge.
//!    Auth detection is best-effort: the SDK has no `Auth` variant, so we
//!    substring-match a small set of well-known auth signals against the
//!    error text.
//! 2. Redact the v1 secret-pattern set from any string before it leaves the
//!    backend (REQ-CLAUDE-16). The patterns are compiled into the binary; they
//!    are not operator-configurable in v1 (REQ-CLAUDE-16a).
//!
//! The `redact_secrets` pass runs in two stages so that `Bearer <token>`
//! preserves the literal `Bearer ` prefix while everything else is replaced
//! whole.

use std::sync::LazyLock;
use std::time::Instant;

use claude_agent_sdk_rs::ClaudeError;
use regex::Regex;

use super::runner::elapsed_ms;
use crate::backend::{BackendError, BackendErrorCode};

/// Auth-signal substrings (case-insensitive lower-case) that, when present in
/// an SDK error message or stderr, escalate the classification to `Auth`.
const AUTH_SIGNALS: &[&str] = &["401", "unauthorized", "login", "api key", "authenticate"];

/// Pass 1 redaction: alternation of full-match patterns. Each pattern's whole
/// match is replaced with the literal `<redacted>` marker (REQ-CLAUDE-16).
///
/// - Anthropic-style API keys: `sk-ant-` + 20+ chars from `[A-Za-z0-9_-]`.
/// - AWS-style access key IDs: `AKIA` + exactly 16 chars from `[0-9A-Z]`.
static FULL_MATCH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(sk-ant-[A-Za-z0-9_-]{20,})|(AKIA[0-9A-Z]{16})").expect("static regex compiles")
});

/// Pass 2 redaction: prefix-preserving Bearer token pattern. Only the token
/// portion is replaced; the literal `Bearer ` prefix survives. Bearer is
/// case-sensitive per HTTP convention.
static BEARER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?P<prefix>Bearer\s+)[A-Za-z0-9._-]{20,}").expect("static regex compiles")
});

/// Replace v1 secret-pattern matches with `<redacted>`.
///
/// Two passes run in sequence. Adding a new full-match pattern (REQ-CLAUDE-16a)
/// means extending [`FULL_MATCH_RE`]; adding a new prefix-preserving pattern
/// means a new `Lazy<Regex>` and a third pass. Either change is additive within
/// the response-format `format_version`.
#[must_use]
pub fn redact_secrets(input: &str) -> String {
    let after_pass1 = FULL_MATCH_RE.replace_all(input, "<redacted>");
    BEARER_RE
        .replace_all(&after_pass1, "${prefix}<redacted>")
        .into_owned()
}

/// Classify a [`ClaudeError`] into a [`BackendError`] (REQ-CLAUDE-15).
///
/// `start` is the run-start instant; the duration is computed at the moment of
/// classification, not when the error was originally raised. The runner is the
/// authoritative source of `duration_ms` for response file frontmatter.
///
/// `retryable` is hard-coded to `false`: the runner's retry policy is the
/// final word, and this backend does not request retries (parent spec
/// REQ-BACKEND-9 leaves that to the runner).
#[must_use]
pub fn classify(err: &ClaudeError, start: Instant) -> BackendError {
    // Auth detection runs FIRST, against the full rendered error string, before
    // the variant-by-variant mapping. The SDK can surface auth-flavored
    // failures through `Transport("HTTP 401 ...")`, `Connection("login
    // required")`, `Io(PermissionDenied)`, and other variants that the
    // narrower `classify_process` substring check doesn't see. Treating any
    // auth signal as `Auth` regardless of variant gives operators a clear,
    // fixable diagnosis when the upstream rejects credentials.
    let code = if has_auth_signal(&err.to_string()) {
        BackendErrorCode::Auth
    } else {
        match err {
            ClaudeError::Connection(_) | ClaudeError::Transport(_) | ClaudeError::Io(_) => {
                BackendErrorCode::Transport
            }
            ClaudeError::Process(p) => classify_process(p),
            ClaudeError::JsonDecode(_)
            | ClaudeError::MessageParse(_)
            | ClaudeError::ControlProtocol(_) => BackendErrorCode::Protocol,
            ClaudeError::CliNotFound(_)
            | ClaudeError::InvalidConfig(_)
            | ClaudeError::ImageValidation(_)
            | ClaudeError::Other(_) => BackendErrorCode::Internal,
        }
    };

    BackendError::new(
        code,
        redact_secrets(&err.to_string()),
        elapsed_ms(start),
        false,
    )
}

/// Sub-classifier for `ClaudeError::Process`. By the time this runs, the
/// top-level `classify` has already checked auth signals against the rendered
/// error string (which covers `message` but NOT `stderr` — `ProcessError`'s
/// Display intentionally hides stderr to avoid leaking subprocess output into
/// log lines). We re-check stderr here so a CLI that wrote `401 Unauthorized`
/// to stderr without putting it in `message` still classifies as `Auth`.
fn classify_process(p: &claude_agent_sdk_rs::errors::ProcessError) -> BackendErrorCode {
    if let Some(stderr) = p.stderr.as_deref() {
        if has_auth_signal(stderr) {
            return BackendErrorCode::Auth;
        }
    }
    if matches!(p.exit_code, Some(0)) {
        // The CLI exiting zero while raising a Process error is contradictory;
        // treat it as a backend bug rather than a transport problem.
        BackendErrorCode::Internal
    } else {
        BackendErrorCode::Transport
    }
}

/// True when any [`AUTH_SIGNALS`] substring appears in the (already-lowercased
/// or naturally-cased) haystack. Substring search is intentionally lenient;
/// false positives bias toward auth, which is the safer side of an ambiguous
/// failure (operators get a clear, fixable error message rather than a
/// generic transport blame).
fn has_auth_signal(haystack: &str) -> bool {
    let lower = haystack.to_ascii_lowercase();
    AUTH_SIGNALS.iter().any(|sig| lower.contains(sig))
}

#[cfg(test)]
mod tests {
    use super::*;

    use claude_agent_sdk_rs::errors::{
        ConnectionError, JsonDecodeError, MessageParseError, ProcessError,
    };

    fn instant() -> Instant {
        Instant::now()
    }

    // --- Classification: each variant maps to the documented code. ----------

    #[test]
    fn cli_not_found_classifies_as_internal() {
        // CliNotFound surfacing here is a bug — the factory's probe should have
        // caught it. Treating it as Internal records that.
        let err = ClaudeError::from(claude_agent_sdk_rs::errors::CliNotFoundError::new(
            "missing", None,
        ));
        let backend_err = classify(&err, instant());
        assert_eq!(backend_err.code, BackendErrorCode::Internal);
    }

    #[test]
    fn connection_classifies_as_transport() {
        let err = ClaudeError::from(ConnectionError::new("dropped"));
        assert_eq!(classify(&err, instant()).code, BackendErrorCode::Transport);
    }

    #[test]
    fn process_with_auth_stderr_classifies_as_auth() {
        let err = ClaudeError::from(ProcessError::new(
            "subprocess failed",
            Some(1),
            Some("Error: 401 Unauthorized\n".into()),
        ));
        assert_eq!(classify(&err, instant()).code, BackendErrorCode::Auth);
    }

    #[test]
    fn process_with_auth_message_classifies_as_auth() {
        let err = ClaudeError::from(ProcessError::new(
            "Please run `claude login` to authenticate",
            Some(1),
            None,
        ));
        assert_eq!(classify(&err, instant()).code, BackendErrorCode::Auth);
    }

    #[test]
    fn process_without_auth_signal_classifies_as_transport() {
        let err = ClaudeError::from(ProcessError::new(
            "subprocess SIGKILL",
            Some(137),
            Some("OOM".into()),
        ));
        assert_eq!(classify(&err, instant()).code, BackendErrorCode::Transport);
    }

    #[test]
    fn process_with_zero_exit_classifies_as_internal_paradox() {
        let err = ClaudeError::from(ProcessError::new("paradox", Some(0), None));
        assert_eq!(classify(&err, instant()).code, BackendErrorCode::Internal);
    }

    #[test]
    fn transport_classifies_as_transport() {
        let err = ClaudeError::Transport("pipe broken".into());
        assert_eq!(classify(&err, instant()).code, BackendErrorCode::Transport);
    }

    #[test]
    fn json_decode_classifies_as_protocol() {
        let err = ClaudeError::from(JsonDecodeError::new("bad", "{ broken"));
        assert_eq!(classify(&err, instant()).code, BackendErrorCode::Protocol);
    }

    #[test]
    fn message_parse_classifies_as_protocol() {
        let err = ClaudeError::from(MessageParseError::new("missing field", None));
        assert_eq!(classify(&err, instant()).code, BackendErrorCode::Protocol);
    }

    #[test]
    fn control_protocol_classifies_as_protocol() {
        let err = ClaudeError::ControlProtocol("unexpected frame".into());
        assert_eq!(classify(&err, instant()).code, BackendErrorCode::Protocol);
    }

    #[test]
    fn invalid_config_classifies_as_internal() {
        let err = ClaudeError::InvalidConfig("bad option".into());
        assert_eq!(classify(&err, instant()).code, BackendErrorCode::Internal);
    }

    #[test]
    fn io_classifies_as_transport() {
        let err = ClaudeError::Io(std::io::Error::other("boom"));
        assert_eq!(classify(&err, instant()).code, BackendErrorCode::Transport);
    }

    #[test]
    fn other_with_auth_signal_classifies_as_auth() {
        let err = ClaudeError::Other(anyhow::anyhow!("login required to continue"));
        assert_eq!(classify(&err, instant()).code, BackendErrorCode::Auth);
    }

    #[test]
    fn other_without_auth_signal_classifies_as_internal() {
        let err = ClaudeError::Other(anyhow::anyhow!("unknown failure"));
        assert_eq!(classify(&err, instant()).code, BackendErrorCode::Internal);
    }

    // --- Auth signal applies across all variants, not only Process/Other. --

    #[test]
    fn transport_with_401_classifies_as_auth() {
        let err = ClaudeError::Transport("HTTP 401 Unauthorized: api key invalid".into());
        assert_eq!(classify(&err, instant()).code, BackendErrorCode::Auth);
    }

    #[test]
    fn connection_with_login_required_classifies_as_auth() {
        let err = ClaudeError::from(ConnectionError::new("login required"));
        assert_eq!(classify(&err, instant()).code, BackendErrorCode::Auth);
    }

    #[test]
    fn io_with_auth_signal_classifies_as_auth() {
        let err = ClaudeError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "401",
        ));
        assert_eq!(classify(&err, instant()).code, BackendErrorCode::Auth);
    }

    #[test]
    fn transport_without_auth_signal_classifies_as_transport_unchanged() {
        // Regression: pure transport errors (no auth substring) must keep the
        // Transport classification — auth-first detection cannot regress this.
        let err = ClaudeError::Transport("pipe broken".into());
        assert_eq!(classify(&err, instant()).code, BackendErrorCode::Transport);
    }

    // --- Redaction: each pattern, no-match passthrough, multi-match. -------

    #[test]
    fn redacts_anthropic_api_key() {
        // Realistic ~95-char body of `[A-Za-z0-9_-]` — long enough to clear the
        // 20-char minimum and resemble the wire format.
        let secret = "sk-ant-A1B2C3D4E5F6G7H8I9J0_k-l-m-n-o-p-q-r-s-t-u-v-w-x-y-z0aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789ABCDEF";
        let s = format!("token: {secret}");
        let redacted = redact_secrets(&s);
        // No substring of the secret survives (any 8+ char window of the
        // body should be gone). We assert on a few sliding windows that would
        // never appear in normal prose.
        assert!(!redacted.contains("sk-ant-"));
        assert!(!redacted.contains("A1B2C3D4E5F6G7H8I9J0"));
        assert!(!redacted.contains("aBcDeFgHiJkLmNoPqRsT"));
        assert!(redacted.contains("<redacted>"));
    }

    #[test]
    fn redacts_aws_access_key_canonical_example() {
        // The canonical AWS example string used throughout AWS docs.
        let s = "AKIAIOSFODNN7EXAMPLE and trailing";
        let redacted = redact_secrets(s);
        assert!(!redacted.contains("AKIAIOSFODNN7EXAMPLE"));
        assert_eq!(redacted, "<redacted> and trailing");
    }

    #[test]
    fn redacts_aws_access_key_arbitrary_value() {
        let s = "AKIAABCDEFGHIJKLMNOP and trailing";
        let redacted = redact_secrets(s);
        assert!(!redacted.contains("AKIAABCDEFGHIJKLMNOP"));
        assert!(redacted.contains("<redacted>"));
    }

    #[test]
    fn redacts_bearer_token_preserving_prefix() {
        let s = "Authorization: Bearer abcdefghijklmnopqrstuvwxyz0123";
        let redacted = redact_secrets(s);
        assert!(redacted.contains("Bearer <redacted>"));
        assert!(!redacted.contains("abcdefghijklmnopqrstuvwxyz0123"));
    }

    #[test]
    fn redacts_bearer_token_with_tab_separator() {
        // `Bearer\t<token>` — the SDK could emit either a space or a tab; the
        // regex's `\s+` covers both. The test guarantees the tab variant
        // doesn't slip through and that the literal `Bearer\t` prefix is
        // preserved on output (only the token portion is replaced).
        let s = "Authorization: Bearer\tabcdefghijklmnopqrstuvwxyz0123";
        let redacted = redact_secrets(s);
        assert!(redacted.contains("Bearer\t<redacted>"));
        assert!(!redacted.contains("abcdefghijklmnopqrstuvwxyz0123"));
    }

    #[test]
    fn bearer_short_token_passes_through_unchanged() {
        // Negative test: Bearer followed by a token shorter than 20 chars
        // (the regex floor) is NOT redacted. This guards against an
        // over-aggressive future regex revision swallowing real prose like
        // `Bearer auth required` or short fixture tokens in tests.
        let s = "Bearer short";
        let redacted = redact_secrets(s);
        assert_eq!(redacted, s);
    }

    #[test]
    fn passthrough_when_no_pattern_matches() {
        let s = "this string has no secrets at all";
        assert_eq!(redact_secrets(s), s);
    }

    #[test]
    fn redacts_multiple_patterns_in_one_string_full_match() {
        // Tighter than substring checks: assert the entire output equals the
        // expected redacted form. Any pattern that fails to redact, redacts
        // too aggressively, or shifts whitespace will fail this.
        let input = "key1=sk-ant-AAAAAAAAAAAAAAAAAAAAAAAAAA and key2=AKIAIOSFODNN7EXAMPLE and Authorization: Bearer abcdefghijklmnopqrstuvwxyz";
        let expected = "key1=<redacted> and key2=<redacted> and Authorization: Bearer <redacted>";
        assert_eq!(redact_secrets(input), expected);
    }

    // --- Property-style: a classified error never leaks the secret. -------

    #[test]
    fn classified_error_message_never_contains_secret_substring() {
        let secret = "sk-ant-AAAAAAAAAAAAAAAAAAAAAAA";
        let err = ClaudeError::Transport(format!("token: {secret}"));
        let backend_err = classify(&err, instant());
        assert!(
            !backend_err.message.contains(secret),
            "secret leaked through classify(): {}",
            backend_err.message
        );
    }
}
