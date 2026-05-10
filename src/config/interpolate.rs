//! Env-var interpolation with redaction tracking. Phase 2 of plan 4.
//!
//! Per `.lore/work/plans/global-config-schema.md` step 6: a hand-rolled
//! state machine over string values resolves `${VAR}`, honors the `$${VAR}`
//! escape, leaves lone `$` literal, and reports the byte ranges that came
//! from interpolation so REQ-CONFIG-19 redaction can trace which fields
//! sourced from env values.
//!
//! # State machine
//!
//! ```text
//! Literal -- '$' --> DollarSeen
//! Literal -- other --> Literal (emit byte)
//!
//! DollarSeen -- '{' --> InVar (begin interpolation)
//! DollarSeen -- '$' followed by '{' --> Literal (emit '$', then re-emit
//!     '{' and following bytes literally without interpolation; this is
//!     the $${VAR} escape, the most error-prone case in this module)
//! DollarSeen -- '$' followed by other (or EOF) --> emit first '$',
//!     restart DollarSeen on second '$'
//! DollarSeen -- other byte --> emit '$' and byte literally, back to
//!     Literal
//! DollarSeen -- EOF --> emit '$' literally
//!
//! InVar -- name byte --> accumulate
//! InVar -- '}' --> resolve via lookup, emit value, mark byte range
//! InVar -- invalid name byte --> EnvVarMalformed (invalid character)
//! InVar -- EOF --> EnvVarMalformed (unterminated)
//! ```
//!
//! Walking on bytes is sound: the only syntactically meaningful bytes
//! (`$`, `{`, `}`, `[A-Za-z0-9_]`) are all ASCII, and ASCII bytes never
//! appear as UTF-8 continuation bytes. Multibyte UTF-8 in literal text
//! and in resolved env values passes through byte-for-byte.

use std::ops::Range;

use super::error::ConfigError;

/// Result of interpolating one string field.
///
/// `value` is the fully-resolved string; `ranges` records the byte spans
/// within `value` that came from `${VAR}` substitutions. Each `Range<usize>`
/// is `[start, end)` into [`Interpolated::value`] in bytes, so callers can
/// slice with `&value[range.clone()]`. We use `std::ops::Range` directly
/// rather than a bespoke struct: it already implements the traits we need
/// (`Debug`, `Clone`, `PartialEq`, `Eq`) and integrates with the standard
/// `Index<Range<usize>>` impl on `str`. Tracking byte ranges (not char
/// ranges) keeps the redaction view trivial and avoids a UTF-8 bookkeeping
/// bug class.
///
/// A field with no substitutions has an empty `ranges` and is not
/// considered redacted, even if it contained `$${VAR}` escapes (those are
/// pure literal output, no env lookup happened).
#[derive(Debug, Clone)]
pub struct Interpolated {
    /// The fully resolved string.
    pub value: String,
    /// Byte ranges within [`Interpolated::value`] that came from env-var
    /// substitution. Empty when no `${VAR}` was resolved.
    pub ranges: Vec<Range<usize>>,
}

impl Interpolated {
    /// True when at least one byte range came from `${VAR}` interpolation.
    ///
    /// REQ-CONFIG-19: a field is "redacted" iff its value contains at least
    /// one substituted byte range, regardless of the resolved value's
    /// content. Pure literal strings (including `$${VAR}` escapes that
    /// never invoked the lookup closure) are NOT redacted.
    #[must_use]
    pub const fn is_redacted(&self) -> bool {
        !self.ranges.is_empty()
    }
}

/// Construct a literal-only result. Helper for the no-`$` fast path and for
/// callers that want to wrap a static string without invoking the parser.
const fn literal(value: String) -> Interpolated {
    Interpolated {
        value,
        ranges: Vec::new(),
    }
}

/// Validate a single byte against the POSIX env-var name charset.
///
/// First-byte and continuation-byte rules are split because POSIX disallows
/// names that begin with a digit even though digits are valid afterward.
const fn is_name_first_byte(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

const fn is_name_continue_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Resolve `${VAR}` patterns in `input`, taking env values from `lookup`.
///
/// `field_path` is included in the returned errors so the diagnostic
/// identifies WHERE the missing or malformed env reference lives
/// (REQ-CONFIG-16).
///
/// `lookup` is a closure so tests can drive interpolation deterministically
/// without mutating the real process environment. Production callers use
/// `|name| std::env::var(name).ok()`.
///
/// # Errors
///
/// - [`ConfigError::EnvVarMissing`] when `${VAR}` references a name that
///   `lookup` returns `None` for.
/// - [`ConfigError::EnvVarMalformed`] when a `${...}` expression has an
///   empty name, an unterminated body, or an invalid name character.
///
/// # Panics
///
/// Does not panic on any input. The `expect` calls inside the body are
/// statically unreachable: name slices contain only ASCII bytes (validated
/// before slicing), and the final `String::from_utf8` runs over a buffer
/// composed exclusively of valid-UTF-8 sub-slices.
#[allow(clippy::too_many_lines)]
pub fn interpolate<F>(input: &str, field_path: &str, lookup: F) -> Result<Interpolated, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    // Fast path: no `$` anywhere means a pure literal copy. This is the
    // overwhelming majority of config strings in practice (paths, log
    // levels, backend selectors), so the early return is worth the byte
    // scan it costs.
    if !input.contains('$') {
        return Ok(literal(input.to_owned()));
    }

    let bytes = input.as_bytes();
    // Accumulate bytes, not chars. The input is a valid `&str`, so its
    // bytes are valid UTF-8; resolved env values come from `String`, also
    // valid UTF-8. Concatenating valid-UTF-8 byte ranges yields valid
    // UTF-8. We materialize a `String` via `String::from_utf8` once at
    // the end. Pushing through `String::push(b as char)` would corrupt
    // multibyte sequences (a continuation byte cast to `char` is a
    // codepoint in U+0080..U+00FF, which re-encodes as 2 bytes), so we
    // intentionally avoid that path.
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut ranges: Vec<Range<usize>> = Vec::new();
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if b != b'$' {
            out.push(b);
            i += 1;
            continue;
        }

        // We saw `$`. Decide what kind of `$` this is by peeking ahead.
        let next = bytes.get(i + 1).copied();
        match next {
            Some(b'{') => {
                // `${...}` — interpolation.
                let body_start = i + 2;
                let mut j = body_start;
                // Validate the first byte of the name (if any) before
                // scanning further so we can report "empty" vs "invalid"
                // separately.
                if let Some(&first) = bytes.get(j) {
                    if first == b'}' {
                        return Err(ConfigError::EnvVarMalformed {
                            field_path: field_path.to_owned(),
                            reason: "empty variable name",
                        });
                    }
                    if !is_name_first_byte(first) {
                        return Err(ConfigError::EnvVarMalformed {
                            field_path: field_path.to_owned(),
                            reason: "invalid character in variable name",
                        });
                    }
                } else {
                    // EOF immediately after `${`.
                    return Err(ConfigError::EnvVarMalformed {
                        field_path: field_path.to_owned(),
                        reason: "unterminated ${...} expression",
                    });
                }
                j += 1;
                // Continuation bytes.
                while let Some(&c) = bytes.get(j) {
                    if c == b'}' {
                        break;
                    }
                    if !is_name_continue_byte(c) {
                        return Err(ConfigError::EnvVarMalformed {
                            field_path: field_path.to_owned(),
                            reason: "invalid character in variable name",
                        });
                    }
                    j += 1;
                }
                // Did we hit `}` or EOF?
                if bytes.get(j) != Some(&b'}') {
                    return Err(ConfigError::EnvVarMalformed {
                        field_path: field_path.to_owned(),
                        reason: "unterminated ${...} expression",
                    });
                }
                // SAFETY of `from_utf8`: we accepted only ASCII bytes for
                // the name, so the slice is valid UTF-8.
                let name = std::str::from_utf8(&bytes[body_start..j]).expect("ASCII-only name");
                let Some(value) = lookup(name) else {
                    return Err(ConfigError::EnvVarMissing {
                        name: name.to_owned(),
                        field_path: field_path.to_owned(),
                    });
                };
                let range_start = out.len();
                out.extend_from_slice(value.as_bytes());
                let range_end = out.len();
                // A zero-length resolved value still produces a valid
                // (empty) range. Recording it preserves the contract that
                // any successful `${VAR}` resolution flips `is_redacted`,
                // even when the env var is set to the empty string —
                // operators may legitimately use `""` to suppress a
                // feature, and we should still treat the source as
                // sensitive.
                ranges.push(range_start..range_end);
                i = j + 1;
            }
            Some(b'$') => {
                // `$$` sequence. Both sub-cases emit one literal `$` for
                // the FIRST dollar; what differs is what we do with the
                // second dollar (and anything after it).
                out.push(b'$');
                let third = bytes.get(i + 2).copied();
                if third == Some(b'{') {
                    // `$${...}` escape. The plan flags this as the most
                    // error-prone case: we MUST NOT re-enter the `${...}`
                    // interpolation branch. We've already emitted the
                    // first `$`; now consume `$` + `{...}` and emit
                    // `{...}` byte-for-byte. Doing the body copy by hand
                    // (rather than falling back into the literal branch)
                    // also means a `$` inside the escaped body is copied
                    // literally instead of restarting DollarSeen. Input
                    // *after* the closing `}` becomes independent again.
                    i += 2; // skip the second `$`; `i` now points at `{`
                    let escape_start = i;
                    let mut k = escape_start + 1;
                    while let Some(&c) = bytes.get(k) {
                        if c == b'}' {
                            break;
                        }
                        k += 1;
                    }
                    // `[escape_start, k]` inclusive when we found a `}`,
                    // or `[escape_start, k)` if we ran off the end.
                    let escape_end = if bytes.get(k) == Some(&b'}') {
                        k + 1
                    } else {
                        k
                    };
                    out.extend_from_slice(&bytes[escape_start..escape_end]);
                    i = escape_end;
                } else {
                    // `$$<non-{>` (or `$$<EOF>`): per the plan, the first
                    // `$` is literal-with-no-special-meaning (already
                    // emitted above); the second `$` becomes a fresh
                    // `DollarSeen`. We model that by advancing past only
                    // the first `$`; the next loop iteration sees the
                    // second `$` and runs this same match again.
                    i += 1;
                }
            }
            Some(_other) => {
                // `$<anything-else>`: emit `$` literally, then advance
                // one byte and let the literal branch on the next
                // iteration handle whatever followed (ASCII byte or the
                // leading byte of a multi-byte UTF-8 sequence). This
                // unifies the ASCII and multi-byte cases without an
                // explicit `is_ascii` branch.
                out.push(b'$');
                i += 1;
            }
            None => {
                // `$` at end of input. Emit literal.
                out.push(b'$');
                i += 1;
            }
        }
    }

    // SAFETY: every byte in `out` came from either (a) the original
    // `&str` input (valid UTF-8), (b) a resolved env value `String`
    // (valid UTF-8), or (c) the literal ASCII byte `$`. Concatenations
    // of valid UTF-8 byte sequences are valid UTF-8, so `from_utf8`
    // cannot fail; the `expect` is therefore unreachable in practice.
    let value = String::from_utf8(out).expect("interpolation preserves UTF-8");
    Ok(Interpolated { value, ranges })
}

#[cfg(test)]
mod tests {
    use super::{interpolate, ConfigError};
    use std::collections::HashMap;

    /// Build a deterministic `lookup` closure from a static map. Tests use
    /// this in preference to `std::env::var` so they cannot pollute the
    /// process environment or race with each other.
    fn map_lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn plain_literal_passes_through() {
        let out = interpolate("hello world", "f", |_| panic!("lookup must not run")).unwrap();
        assert_eq!(out.value, "hello world");
        assert!(out.ranges.is_empty());
        assert!(!out.is_redacted());
    }

    #[test]
    fn empty_input_returns_empty() {
        let out = interpolate("", "f", |_| panic!("lookup must not run")).unwrap();
        assert_eq!(out.value, "");
        assert!(!out.is_redacted());
    }

    #[test]
    fn resolves_set_var_and_marks_redacted() {
        let out = interpolate("${SET_VAR}", "f", map_lookup(&[("SET_VAR", "value")])).unwrap();
        assert_eq!(out.value, "value");
        assert_eq!(out.ranges, vec![0..5]);
        assert!(out.is_redacted());
    }

    #[test]
    fn missing_var_returns_env_var_missing() {
        let err = interpolate("${MISSING}", "intent_dirs[0].api_key", |_| None).unwrap_err();
        match err {
            ConfigError::EnvVarMissing { name, field_path } => {
                assert_eq!(name, "MISSING");
                assert_eq!(field_path, "intent_dirs[0].api_key");
            }
            other => panic!("expected EnvVarMissing, got {other:?}"),
        }
    }

    #[test]
    fn dollar_dollar_brace_escape_does_not_invoke_lookup() {
        // The escape MUST NOT call the lookup closure; assert by panicking
        // if it ever runs.
        let out = interpolate("$${KEY}", "f", |_| panic!("lookup must not run")).unwrap();
        assert_eq!(out.value, "${KEY}");
        assert!(out.ranges.is_empty());
        assert!(!out.is_redacted());
    }

    #[test]
    fn dollar_dollar_brace_escape_with_nested_pattern_emits_verbatim() {
        // Inside the escaped body, even a nested-looking `${INNER}` must
        // be emitted verbatim. This is the strict guard against the
        // "re-interpolate after escape" bug class.
        let out = interpolate("$${OUTER${INNER}}", "f", |_| {
            panic!("lookup must not run inside escape")
        })
        .unwrap();
        // After the escape, control returns to top-level Literal at the
        // byte AFTER the matching `}`. There is no further input, so the
        // value is the escaped body verbatim.
        assert_eq!(out.value, "${OUTER${INNER}}");
        assert!(out.ranges.is_empty());
    }

    #[test]
    fn lone_dollar_then_letter_emits_literally() {
        let out = interpolate("$VAR", "f", |_| panic!("lookup must not run")).unwrap();
        assert_eq!(out.value, "$VAR");
        assert!(!out.is_redacted());
    }

    #[test]
    fn lone_dollar_then_digit_emits_literally() {
        let out = interpolate("$5", "f", |_| panic!("lookup must not run")).unwrap();
        assert_eq!(out.value, "$5");
    }

    #[test]
    fn lone_dollar_at_end_of_input_emits_literally() {
        let out = interpolate("trailing$", "f", |_| panic!("lookup must not run")).unwrap();
        assert_eq!(out.value, "trailing$");
    }

    #[test]
    fn dollar_dollar_then_non_brace_emits_two_dollars_then_char() {
        // Per the plan: `$$X` → first `$` literal, second `$` is a fresh
        // start; second `$` followed by `X` (non-`{`, non-`$`) emits
        // `$X`. Total output: `$$X`.
        let out = interpolate("$$X", "f", |_| panic!("lookup must not run")).unwrap();
        assert_eq!(out.value, "$$X");
    }

    #[test]
    fn three_dollars_then_brace_is_single_escape_then_resolve() {
        // `$$${VAR}` — first two `$$` are NOT an escape because the
        // third byte is `$`, not `{`. So: first `$` literal; second `$`
        // restarts; second `$` followed by `${...}` IS the escape. So
        // the output is `$` + literal `${VAR}` = `$${VAR}`. The lookup
        // must not be called.
        let out = interpolate("$$${VAR}", "f", |_| panic!("lookup must not run")).unwrap();
        assert_eq!(out.value, "$${VAR}");
        assert!(!out.is_redacted());
    }

    #[test]
    fn two_adjacent_resolutions_produce_two_ranges() {
        let out = interpolate(
            "${A}${B}",
            "f",
            map_lookup(&[("A", "alpha"), ("B", "beta")]),
        )
        .unwrap();
        assert_eq!(out.value, "alphabeta");
        assert_eq!(out.ranges, vec![0..5, 5..9]);
        assert!(out.is_redacted());
    }

    #[test]
    fn ranges_point_at_resolved_value_within_surrounding_literals() {
        let out = interpolate(
            "prefix-${VAR}-suffix",
            "f",
            map_lookup(&[("VAR", "MIDDLE")]),
        )
        .unwrap();
        assert_eq!(out.value, "prefix-MIDDLE-suffix");
        assert_eq!(out.ranges.len(), 1);
        let r = out.ranges[0].clone();
        assert_eq!(&out.value[r], "MIDDLE");
    }

    #[test]
    fn empty_var_name_is_malformed() {
        let err = interpolate("${}", "f", |_| panic!("lookup must not run")).unwrap_err();
        match err {
            ConfigError::EnvVarMalformed { field_path, reason } => {
                assert_eq!(field_path, "f");
                assert_eq!(reason, "empty variable name");
            }
            other => panic!("expected EnvVarMalformed, got {other:?}"),
        }
    }

    #[test]
    fn unterminated_dollar_brace_is_malformed() {
        let err = interpolate("${UNCLOSED", "f", |_| panic!("lookup must not run")).unwrap_err();
        match err {
            ConfigError::EnvVarMalformed { field_path, reason } => {
                assert_eq!(field_path, "f");
                assert_eq!(reason, "unterminated ${...} expression");
            }
            other => panic!("expected EnvVarMalformed, got {other:?}"),
        }
    }

    #[test]
    fn unterminated_immediately_after_open_brace_is_malformed() {
        let err = interpolate("${", "f", |_| panic!("lookup must not run")).unwrap_err();
        match err {
            ConfigError::EnvVarMalformed { field_path, reason } => {
                assert_eq!(field_path, "f");
                assert_eq!(reason, "unterminated ${...} expression");
            }
            other => panic!("expected EnvVarMalformed, got {other:?}"),
        }
    }

    #[test]
    fn invalid_first_char_is_malformed() {
        let err = interpolate("${1VAR}", "f", |_| panic!("lookup must not run")).unwrap_err();
        match err {
            ConfigError::EnvVarMalformed { field_path, reason } => {
                assert_eq!(field_path, "f");
                assert_eq!(reason, "invalid character in variable name");
            }
            other => panic!("expected EnvVarMalformed, got {other:?}"),
        }
    }

    #[test]
    fn invalid_continuation_char_is_malformed() {
        let err = interpolate("${VA-R}", "f", |_| panic!("lookup must not run")).unwrap_err();
        match err {
            ConfigError::EnvVarMalformed { field_path, reason } => {
                assert_eq!(field_path, "f");
                assert_eq!(reason, "invalid character in variable name");
            }
            other => panic!("expected EnvVarMalformed, got {other:?}"),
        }
    }

    #[test]
    fn underscore_only_name_is_valid() {
        let out = interpolate("${_}", "f", map_lookup(&[("_", "ok")])).unwrap();
        assert_eq!(out.value, "ok");
    }

    #[test]
    fn underscore_followed_by_digits_is_valid() {
        let out = interpolate("${_X9}", "f", map_lookup(&[("_X9", "ok")])).unwrap();
        assert_eq!(out.value, "ok");
    }

    #[test]
    fn utf8_env_value_byte_range_is_byte_length_not_char_length() {
        // "héllo" is 6 bytes (h=1, é=2, l=1, l=1, o=1).
        let out = interpolate("${V}", "f", map_lookup(&[("V", "héllo")])).unwrap();
        assert_eq!(out.value, "héllo");
        assert_eq!(out.ranges.len(), 1);
        let r = out.ranges[0].clone();
        assert_eq!(r.end - r.start, 6, "byte range covers UTF-8 byte length");
        assert_eq!(&out.value[r], "héllo");
    }

    #[test]
    fn utf8_literal_passes_through_untouched() {
        let out = interpolate("héllo $WORLD", "f", |_| panic!("lookup must not run")).unwrap();
        assert_eq!(out.value, "héllo $WORLD");
    }

    #[test]
    fn empty_resolved_value_still_marks_redacted() {
        // Operators may set ENV="" deliberately to suppress a feature; we
        // still treat the field as redaction-tainted because the source
        // is sensitive.
        let out = interpolate("${EMPTY}", "f", map_lookup(&[("EMPTY", "")])).unwrap();
        assert_eq!(out.value, "");
        assert_eq!(out.ranges, vec![0..0]);
        assert!(out.is_redacted());
    }

    // -------- property tests (REQ-CONFIG-17) --------
    //
    // proptest is in dev-dependencies; the spec calls these out as the AI
    // Validation requirement for the interpolator. Two properties:
    //
    //   1. Idempotence: a string with no `${...}` left after one resolve
    //      produces the same string when re-interpolated.
    //   2. `$${VAR}` escape: any `$${VAR}` in the input survives as
    //      literal `${VAR}` in the output; the lookup is never called for
    //      the escaped name.

    use proptest::prelude::*;

    /// Generate a "safe" name byte (POSIX-valid first character).
    fn name_first_char() -> impl Strategy<Value = char> {
        prop_oneof![
            (b'A'..=b'Z').prop_map(char::from),
            (b'a'..=b'z').prop_map(char::from),
            Just('_'),
        ]
    }

    fn name_continue_char() -> impl Strategy<Value = char> {
        prop_oneof![name_first_char(), (b'0'..=b'9').prop_map(char::from),]
    }

    /// Generate a syntactically valid env-var name, length 1-8.
    fn var_name() -> impl Strategy<Value = String> {
        (
            name_first_char(),
            prop::collection::vec(name_continue_char(), 0..8),
        )
            .prop_map(|(first, rest)| {
                let mut s = String::with_capacity(1 + rest.len());
                s.push(first);
                for c in rest {
                    s.push(c);
                }
                s
            })
    }

    /// Generate a string fragment that does not contain `$`, `{`, or `}`
    /// so it cannot accidentally form a `${...}` pattern when concatenated.
    fn safe_literal_fragment() -> impl Strategy<Value = String> {
        prop::collection::vec(
            prop_oneof![
                (b'a'..=b'z').prop_map(char::from),
                (b'A'..=b'Z').prop_map(char::from),
                (b'0'..=b'9').prop_map(char::from),
                Just(' '),
                Just('-'),
                Just('.'),
                Just('/'),
            ],
            0..16,
        )
        .prop_map(|chars| chars.into_iter().collect())
    }

    /// One pattern in the assembled input.
    ///
    /// Property tests in this module focus on inputs that should NOT
    /// invoke the lookup closure (escapes and lone-dollar patterns), so
    /// `Pattern` does not include a "naked `${VAR}`" variant. The unit
    /// tests above cover the resolution path explicitly.
    #[derive(Debug, Clone)]
    enum Pattern {
        Literal(String),
        Escape(String),     // emits `$${name}`
        DollarLetter(char), // emits `$X`
    }

    fn assemble(patterns: &[Pattern]) -> String {
        let mut s = String::new();
        for p in patterns {
            match p {
                Pattern::Literal(t) => s.push_str(t),
                Pattern::Escape(name) => {
                    s.push_str("$${");
                    s.push_str(name);
                    s.push('}');
                }
                Pattern::DollarLetter(c) => {
                    s.push('$');
                    s.push(*c);
                }
            }
        }
        s
    }

    proptest! {
        // The escape property: any `$${VAR}` in the input survives as
        // literal `${VAR}` in the output, AND the lookup is never asked
        // for the escaped name.
        //
        // We test this by assembling an input from ONLY Escape patterns
        // interleaved with safe literals. The lookup panics if invoked,
        // proving structurally that the escape never resolves.
        #[test]
        fn prop_dollar_dollar_brace_never_invokes_lookup(
            parts in prop::collection::vec(
                prop_oneof![
                    safe_literal_fragment().prop_map(Pattern::Literal),
                    var_name().prop_map(Pattern::Escape),
                ],
                0..6,
            )
        ) {
            let input = assemble(&parts);
            let out = interpolate(&input, "f", |_| {
                panic!("lookup must not be invoked when only escapes are present");
            }).unwrap();
            // `$${name}` becomes `${name}`; literals pass through. So the
            // expected output is the input with each `$${` replaced by
            // `${`, exactly once per occurrence and only at top level.
            // Because the assembled patterns are well-formed and the
            // safe literal fragment contains no `$`, we can build the
            // expected output by re-rendering the patterns.
            let mut expected = String::new();
            for p in &parts {
                match p {
                    Pattern::Literal(t) => expected.push_str(t),
                    Pattern::Escape(name) => {
                        expected.push_str("${");
                        expected.push_str(name);
                        expected.push('}');
                    }
                    Pattern::DollarLetter(_) => {
                        // The strategy for this property only generates
                        // Literal and Escape patterns; reaching this arm
                        // would mean the test setup drifted out of sync.
                        unreachable!("strategy excludes DollarLetter")
                    }
                }
            }
            prop_assert!(!out.is_redacted());
            prop_assert_eq!(out.value, expected);
        }

        // Idempotence: if a string contains no `${...}` AND no `$$` AND
        // no `$<letter>` patterns, interpolating it returns it unchanged.
        // (We restrict to strings with no `$` at all to keep the
        // property unambiguous; the more general "after one pass, the
        // result has no `${...}` and re-running yields the same string"
        // would require modeling the state machine in the test.)
        #[test]
        fn prop_dollar_free_string_is_idempotent(
            input in safe_literal_fragment(),
        ) {
            let out1 = interpolate(&input, "f", |_| {
                panic!("lookup must not be invoked on dollar-free input");
            }).unwrap();
            prop_assert_eq!(&out1.value, &input);
            prop_assert!(out1.ranges.is_empty());
            let out2 = interpolate(&out1.value, "f", |_| {
                panic!("lookup must not be invoked on dollar-free input");
            }).unwrap();
            prop_assert!(out2.ranges.is_empty());
            prop_assert_eq!(out1.value, out2.value);
        }

        // Mixed-pattern assembly: any successful interpolation produces
        // an output that, when fed back through with the same lookup,
        // is byte-identical (idempotent across one round-trip).
        // The escaped `${VAR}` is now a literal in the output and would
        // resolve on the second pass — so this property only holds when
        // the second pass uses a lookup that returns None (and the
        // input has no naked `${VAR}` left). We model this by asserting
        // that re-running with a panicking lookup produces the same
        // value when the assembled input contained no Resolve patterns.
        #[test]
        fn prop_no_resolve_inputs_are_round_trip_stable(
            parts in prop::collection::vec(
                prop_oneof![
                    safe_literal_fragment().prop_map(Pattern::Literal),
                    var_name().prop_map(Pattern::Escape),
                    (b'A'..=b'Z').prop_map(|b| Pattern::DollarLetter(char::from(b))),
                ],
                0..6,
            )
        ) {
            let input = assemble(&parts);
            let out1 = interpolate(&input, "f", |_| {
                panic!("lookup must not be invoked");
            }).unwrap();
            // After one pass, the output is pure literal: escapes became
            // `${VAR}` (which would resolve, but we never run it again
            // through a resolving lookup), and `$X` stayed as `$X`.
            // Re-running through a panicking lookup proves no `${...}`
            // remains that would trigger a lookup... EXCEPT that
            // escapes now look like raw `${VAR}` patterns. So this
            // round-trip is NOT idempotent under a panicking lookup
            // when escapes are present.
            //
            // The defensible property: re-running through a lookup that
            // returns None for everything yields EnvVarMissing iff the
            // first-pass output contains a `${VAR}` pattern (i.e. iff
            // the original had escapes). We assert the contrapositive:
            // when the original had no escapes and no resolves, the
            // output is byte-identical and a second pass with a
            // panicking lookup also succeeds.
            let had_escape = parts.iter().any(|p| matches!(p, Pattern::Escape(_)));
            if !had_escape {
                let out2 = interpolate(&out1.value, "f", |_| {
                    panic!("lookup must not be invoked");
                }).unwrap();
                prop_assert_eq!(out1.value, out2.value);
            }
        }
    }
}
