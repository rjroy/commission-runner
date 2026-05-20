//! Reload diff: compare a freshly-loaded config against the prior valid one
//! and produce the [`ConfigDiff`] the runner applies. Phase 4 of plan 4.
//!
//! Per `.lore/work/plans/global-config-schema.md` step 10:
//! `state_db_path` immutability (REQ-CONFIG-22), add/remove/modify dir
//! semantics (REQ-CONFIG-21), single-reload atomicity (REQ-CONFIG-22a). The
//! runner (plan 5) owns the application loop; this module returns the diff
//! struct.
//!
//! Name-change semantics (REQ-CONFIG-21) fall out of the by-name match: a
//! rename appears as the old name in [`ConfigDiff::dirs_removed`] and the new
//! name in [`ConfigDiff::dirs_added`]. No `RebuildAfterRename` variant is
//! needed.
//!
//! [`ModKind`] currently carries a single variant ([`ModKind::Rebuild`])
//! because every modification we track today requires a rebuild. The enum is
//! `#[non_exhaustive]` so a future hot-applied field can introduce a second
//! variant without breaking external pattern matches; the existing
//! integration fixtures keep using the enum spelling.

use std::collections::HashMap;
use std::num::NonZeroU32;

use super::error::ConfigError;
use super::{LogFormat, LogLevel, ResolvedConfig, ResolvedIntentDir};

/// Difference between a prior [`ResolvedConfig`] and a reload candidate.
///
/// Produced by [`diff`]. The runner consumes this in the order documented on
/// each field; keeping the struct flat rather than wrapping it in an enum
/// makes the application code read top-to-bottom.
///
/// `#[non_exhaustive]` so a future diff category (e.g. metadata-only
/// changes) can be added without breaking external pattern matches.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConfigDiff {
    /// Per-field globals deltas. Each `Some(_)` is the new value; `None`
    /// means unchanged.
    pub globals_changed: GlobalsChange,
    /// Dirs present in the new config but not the prior. Application order
    /// is "after rebuilds" per REQ-CONFIG-22a.
    pub dirs_added: Vec<ResolvedIntentDir>,
    /// Dir names present in the prior config but not the new. Drained and
    /// dropped before added/modified dirs are rebuilt so resources are
    /// freed in time.
    pub dirs_removed: Vec<String>,
    /// Dirs whose name appears in both configs but at least one tracked
    /// field changed. [`DirModification::kind`] tells the runner whether to
    /// rebuild.
    pub dirs_modified: Vec<DirModification>,
}

/// One entry in [`ConfigDiff::dirs_modified`].
///
/// `#[non_exhaustive]` for forward compatibility: a future field (e.g.
/// "what changed" diff details) would otherwise break external matches.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DirModification {
    /// Dir name (the join key on which prior and new were matched).
    pub name: String,
    /// New, post-reload [`ResolvedIntentDir`] the runner should adopt.
    pub new: ResolvedIntentDir,
    /// What the runner needs to do to apply the change.
    pub kind: ModKind,
}

/// What the runner has to do for a modified dir.
///
/// Today the only variant is [`ModKind::Rebuild`]: at least one of
/// `intent_dir`, `response_dir`, `backend`, or `backend_config` changed and
/// the existing dir worker must be drained and a fresh backend constructed
/// (REQ-CONFIG-21). The enum is `#[non_exhaustive]` so a future
/// hot-applied field can introduce a second variant (e.g. `NonRebuild`)
/// without breaking external pattern matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModKind {
    /// Drain and rebuild this dir's backend.
    Rebuild,
}

/// Per-field globals deltas.
///
/// `state_db_path` is intentionally absent: any change is rejected at the
/// top of [`diff`] before this struct is built, so a value of "the new path"
/// would never be observed from inside `GlobalsChange`. (REQ-CONFIG-22.)
///
/// `#[non_exhaustive]` because [`ResolvedGlobals`] is `#[non_exhaustive]`:
/// adding a globals field also adds a delta entry here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct GlobalsChange {
    /// `Some(new)` when `log_level` changed.
    pub log_level: Option<LogLevel>,
    /// `Some(new)` when `log_format` changed.
    pub log_format: Option<LogFormat>,
    /// `Some(new)` when `cancellation_deadline_secs` changed.
    pub cancellation_deadline_secs: Option<NonZeroU32>,
}

impl GlobalsChange {
    /// True when no globals field changed. Useful for the runner's "skip
    /// applying globals" early return.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.log_level.is_none()
            && self.log_format.is_none()
            && self.cancellation_deadline_secs.is_none()
    }
}

/// Compute the diff from `prior` to `new`.
///
/// # Errors
///
/// Returns [`ConfigError::StateDbPathChanged`] when `prior.globals.state_db_path`
/// differs from `new.globals.state_db_path` (REQ-CONFIG-22). The runner
/// translates this into "keep the prior config" rather than constructing a
/// partial diff. Both paths are reported as their `Display` form, never
/// quoted from interpolation (`state_db_path` is never interpolated in v1).
pub fn diff(prior: &ResolvedConfig, new: &ResolvedConfig) -> Result<ConfigDiff, ConfigError> {
    if prior.globals.state_db_path != new.globals.state_db_path {
        return Err(ConfigError::StateDbPathChanged {
            from: prior.globals.state_db_path.display().to_string(),
            to: new.globals.state_db_path.display().to_string(),
        });
    }

    // Indexes by name. Linear pass; per spec, intent_dirs counts are small.
    let prior_by_name: HashMap<&str, &ResolvedIntentDir> = prior
        .intent_dirs
        .iter()
        .map(|d| (d.name.as_str(), d))
        .collect();
    let new_by_name: HashMap<&str, &ResolvedIntentDir> = new
        .intent_dirs
        .iter()
        .map(|d| (d.name.as_str(), d))
        .collect();

    let mut dirs_added = Vec::new();
    let mut dirs_removed = Vec::new();
    let mut dirs_modified = Vec::new();

    // Walk the new config's order so dirs_added preserves operator intent
    // (helpful for log readability and for tests that rely on stable order).
    for new_dir in &new.intent_dirs {
        match prior_by_name.get(new_dir.name.as_str()) {
            None => dirs_added.push(new_dir.clone()),
            Some(prior_dir) => {
                if needs_rebuild(prior_dir, new_dir) {
                    dirs_modified.push(DirModification {
                        name: new_dir.name.clone(),
                        new: new_dir.clone(),
                        kind: ModKind::Rebuild,
                    });
                }
                // Else: unchanged. Today there is no NonRebuild trigger, so
                // we drop the entry rather than emit a no-op modification.
            }
        }
    }
    // Removed dirs: walk prior order so the runner sees them in the order
    // the operator originally registered.
    for prior_dir in &prior.intent_dirs {
        if !new_by_name.contains_key(prior_dir.name.as_str()) {
            dirs_removed.push(prior_dir.name.clone());
        }
    }

    let globals_changed = GlobalsChange {
        log_level: (prior.globals.log_level != new.globals.log_level)
            .then_some(new.globals.log_level),
        log_format: (prior.globals.log_format != new.globals.log_format)
            .then_some(new.globals.log_format),
        cancellation_deadline_secs: (prior.globals.cancellation_deadline_secs
            != new.globals.cancellation_deadline_secs)
            .then_some(new.globals.cancellation_deadline_secs),
    };

    Ok(ConfigDiff {
        globals_changed,
        dirs_added,
        dirs_removed,
        dirs_modified,
    })
}

/// True iff at least one of the four rebuild-triggering fields differs.
///
/// Path canonicalization is NOT applied here: the validator already resolved
/// both paths against the same `config_dir`, so any literal-string change the
/// operator made is a config change worth restarting for.
fn needs_rebuild(prior: &ResolvedIntentDir, new: &ResolvedIntentDir) -> bool {
    prior.intent_dir != new.intent_dir
        || prior.response_dir != new.response_dir
        || prior.workspace_dir != new.workspace_dir
        || prior.backend != new.backend
        || prior.backend_config != new.backend_config
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ResolvedConfig, ResolvedGlobals};
    use serde_json::json;
    use std::collections::HashSet;
    use std::path::PathBuf;

    fn globals(log_level: LogLevel, deadline: u32, db: &str) -> ResolvedGlobals {
        ResolvedGlobals {
            state_db_path: PathBuf::from(db),
            log_level,
            log_format: LogFormat::Text,
            cancellation_deadline_secs: NonZeroU32::new(deadline)
                .expect("test fixture: deadline must be ≥ 1"),
        }
    }

    fn dir(name: &str, intent: &str, response: &str, backend: &str) -> ResolvedIntentDir {
        ResolvedIntentDir {
            name: name.to_owned(),
            intent_dir: PathBuf::from(intent),
            response_dir: PathBuf::from(response),
            workspace_dir: PathBuf::from("/workspace"),
            backend: backend.to_owned(),
            backend_config: json!({"model": "opus"}),
        }
    }

    fn cfg(g: ResolvedGlobals, dirs: Vec<ResolvedIntentDir>) -> ResolvedConfig {
        ResolvedConfig {
            schema_version: 1,
            globals: g,
            intent_dirs: dirs,
            redacted_fields: HashSet::new(),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn state_db_path_change_returns_error_before_diff() {
        let prior = cfg(globals(LogLevel::Info, 5, "/a.db"), vec![]);
        let new = cfg(globals(LogLevel::Info, 5, "/b.db"), vec![]);
        let err = diff(&prior, &new).expect_err("immutable path");
        match err {
            ConfigError::StateDbPathChanged { from, to } => {
                assert_eq!(from, "/a.db");
                assert_eq!(to, "/b.db");
            }
            other => panic!("expected StateDbPathChanged, got {other:?}"),
        }
    }

    #[test]
    fn dirs_added_picks_up_new_names() {
        let prior = cfg(globals(LogLevel::Info, 5, "/x.db"), vec![]);
        let new = cfg(
            globals(LogLevel::Info, 5, "/x.db"),
            vec![dir("alpha", "/i", "/r", "fake")],
        );
        let d = diff(&prior, &new).expect("diff");
        assert_eq!(d.dirs_added.len(), 1);
        assert_eq!(d.dirs_added[0].name, "alpha");
        assert!(d.dirs_removed.is_empty());
        assert!(d.dirs_modified.is_empty());
    }

    #[test]
    fn dirs_removed_picks_up_dropped_names() {
        let prior = cfg(
            globals(LogLevel::Info, 5, "/x.db"),
            vec![dir("alpha", "/i", "/r", "fake")],
        );
        let new = cfg(globals(LogLevel::Info, 5, "/x.db"), vec![]);
        let d = diff(&prior, &new).expect("diff");
        assert_eq!(d.dirs_removed, vec!["alpha".to_owned()]);
    }

    #[test]
    fn dir_modified_intent_dir_is_rebuild() {
        let prior = cfg(
            globals(LogLevel::Info, 5, "/x.db"),
            vec![dir("alpha", "/i1", "/r", "fake")],
        );
        let new = cfg(
            globals(LogLevel::Info, 5, "/x.db"),
            vec![dir("alpha", "/i2", "/r", "fake")],
        );
        let d = diff(&prior, &new).expect("diff");
        assert_eq!(d.dirs_modified.len(), 1);
        assert_eq!(d.dirs_modified[0].kind, ModKind::Rebuild);
    }

    #[test]
    fn dir_modified_response_dir_only_is_rebuild() {
        // Pin REQ-CONFIG-21: a response_dir change alone (intent_dir, backend,
        // and backend_config all unchanged) is a rebuild.
        let prior = cfg(
            globals(LogLevel::Info, 5, "/x.db"),
            vec![dir("alpha", "/i", "/r1", "fake")],
        );
        let new = cfg(
            globals(LogLevel::Info, 5, "/x.db"),
            vec![dir("alpha", "/i", "/r2", "fake")],
        );
        let d = diff(&prior, &new).expect("diff");
        assert_eq!(d.dirs_modified.len(), 1);
        assert_eq!(d.dirs_modified[0].kind, ModKind::Rebuild);
        assert_eq!(d.dirs_modified[0].name, "alpha");
        assert!(d.dirs_added.is_empty());
        assert!(d.dirs_removed.is_empty());
    }

    #[test]
    fn dir_modified_backend_selector_only_is_rebuild() {
        // Pin REQ-CONFIG-21: a backend selector change alone (intent_dir,
        // response_dir, backend_config all unchanged) is a rebuild.
        let prior = cfg(
            globals(LogLevel::Info, 5, "/x.db"),
            vec![dir("alpha", "/i", "/r", "fake-a")],
        );
        let new = cfg(
            globals(LogLevel::Info, 5, "/x.db"),
            vec![dir("alpha", "/i", "/r", "fake-b")],
        );
        let d = diff(&prior, &new).expect("diff");
        assert_eq!(d.dirs_modified.len(), 1);
        assert_eq!(d.dirs_modified[0].kind, ModKind::Rebuild);
        assert_eq!(d.dirs_modified[0].name, "alpha");
        assert!(d.dirs_added.is_empty());
        assert!(d.dirs_removed.is_empty());
    }

    #[test]
    fn dir_modified_backend_config_is_rebuild() {
        let prior = cfg(
            globals(LogLevel::Info, 5, "/x.db"),
            vec![dir("alpha", "/i", "/r", "fake")],
        );
        let mut new_dir = dir("alpha", "/i", "/r", "fake");
        new_dir.backend_config = json!({"model": "haiku"});
        let new = cfg(globals(LogLevel::Info, 5, "/x.db"), vec![new_dir]);
        let d = diff(&prior, &new).expect("diff");
        assert_eq!(d.dirs_modified.len(), 1);
        assert_eq!(d.dirs_modified[0].kind, ModKind::Rebuild);
    }

    #[test]
    fn unchanged_dir_does_not_appear_in_modified() {
        let prior = cfg(
            globals(LogLevel::Info, 5, "/x.db"),
            vec![dir("alpha", "/i", "/r", "fake")],
        );
        let new = cfg(
            globals(LogLevel::Info, 5, "/x.db"),
            vec![dir("alpha", "/i", "/r", "fake")],
        );
        let d = diff(&prior, &new).expect("diff");
        assert!(d.dirs_modified.is_empty());
        assert!(d.dirs_added.is_empty());
        assert!(d.dirs_removed.is_empty());
    }

    #[test]
    fn name_change_is_remove_plus_add() {
        let prior = cfg(
            globals(LogLevel::Info, 5, "/x.db"),
            vec![dir("alpha", "/i", "/r", "fake")],
        );
        let new = cfg(
            globals(LogLevel::Info, 5, "/x.db"),
            vec![dir("beta", "/i", "/r", "fake")],
        );
        let d = diff(&prior, &new).expect("diff");
        assert_eq!(d.dirs_removed, vec!["alpha".to_owned()]);
        assert_eq!(d.dirs_added.len(), 1);
        assert_eq!(d.dirs_added[0].name, "beta");
        assert!(d.dirs_modified.is_empty());
    }

    #[test]
    fn globals_only_change_emits_populated_globals_change() {
        let prior = cfg(globals(LogLevel::Info, 5, "/x.db"), vec![]);
        let new = cfg(globals(LogLevel::Debug, 10, "/x.db"), vec![]);
        let d = diff(&prior, &new).expect("diff");
        assert_eq!(d.globals_changed.log_level, Some(LogLevel::Debug));
        assert_eq!(
            d.globals_changed.cancellation_deadline_secs,
            Some(NonZeroU32::new(10).unwrap())
        );
        assert!(d.globals_changed.log_format.is_none());
        assert!(d.dirs_added.is_empty());
        assert!(d.dirs_removed.is_empty());
        assert!(d.dirs_modified.is_empty());
    }

    #[test]
    fn empty_globals_change_when_globals_unchanged() {
        let prior = cfg(globals(LogLevel::Info, 5, "/x.db"), vec![]);
        let new = cfg(globals(LogLevel::Info, 5, "/x.db"), vec![]);
        let d = diff(&prior, &new).expect("diff");
        assert!(d.globals_changed.is_empty());
    }
}
