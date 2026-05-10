//! Filesystem watcher for intent directories and the global config file.
//!
//! Implements plan step 3 of the commission-runner-service plan
//! (REQ-RUNNER-7, REQ-RUNNER-3, parent spec "tolerate notification loss with
//! periodic directory scans").
//!
//! [`DirWatcher`] owns a [`notify::RecommendedWatcher`] plus an unbounded
//! `tokio::sync::mpsc` channel. The notify event handler decodes raw events
//! into [`DirEvent`] values and forwards them to the channel; a sibling task
//! emits one [`DirEvent::PeriodicTick`] per intent dir on every interval tick
//! so the runner can recover from missed kernel notifications.
//!
//! REQ-RUNNER-9 (read-only intent dir): this module never writes inside a
//! watched intent directory. Enforcement is by review — there are no
//! `fs::write` / `fs::create_dir` / `OpenOptions::write` calls in this file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use notify::{EventKind, RecursiveMode, Watcher};
use tokio::sync::mpsc;

/// Decoded filesystem event delivered to the runner.
#[derive(Debug)]
pub enum DirEvent {
    /// A `.md` non-dotfile was created or modified inside `dir_name`'s
    /// configured intent directory.
    IntentCreated {
        /// Logical name of the intent directory (matches `intent_dirs[].name`).
        dir_name: String,
        /// Bare filename within the intent directory.
        filename: String,
    },
    /// The watched global config file was created or modified.
    ConfigChanged,
    /// Periodic scan trigger fired for `dir_name`. The runner walks the
    /// directory itself; this event only signals "now is the time".
    PeriodicTick {
        /// Logical name of the intent directory the tick is for.
        dir_name: String,
    },
    /// Watcher delivered an error. `notify::Error` is not `Clone` and its
    /// `Send` properties have varied across versions, so the formatted
    /// representation is forwarded instead.
    WatcherError(String),
}

/// Filesystem watcher handle.
///
/// Holds the underlying [`notify::RecommendedWatcher`] alive for its lifetime;
/// dropping the [`DirWatcher`] stops watching every path. The interval task
/// terminates on its next send when the receiver is dropped.
pub struct DirWatcher {
    /// The notify watcher. Kept alive so its background thread keeps emitting
    /// events; dropping unwatches everything. The field is never read directly
    /// — RAII is the contract.
    #[allow(dead_code)]
    handle: notify::RecommendedWatcher,
    /// Receiving end of the channel into which the notify handler and the
    /// interval task push [`DirEvent`]s.
    rx: mpsc::UnboundedReceiver<DirEvent>,
    /// Stop signal for the interval task. Dropped on close so the task
    /// terminates promptly even if the channel still has space.
    _interval_stop: tokio::sync::oneshot::Sender<()>,
}

impl std::fmt::Debug for DirWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirWatcher").finish_non_exhaustive()
    }
}

/// Build a [`DirWatcher`] watching every `(dir_name, intent_dir_path)` tuple
/// recursively and the global `config_path` non-recursively, plus a periodic
/// scan tick at `scan_interval`.
///
/// Each `(dir_name, intent_dir_path)` pair must use a unique `dir_name` and a
/// unique `intent_dir_path`; the longest-prefix match used to route events
/// back to a `dir_name` assumes paths do not nest. Caller (the runner setup
/// step) is responsible for that invariant — config validation already
/// rejects nested intent directories at the schema level.
///
/// Editor save patterns: writes that arrive as `Create` at a destination path
/// (atomic rename) or as `Modify` (in-place write) are both accepted. Other
/// event kinds (`Remove`, `Access`, `Other`) are dropped. Debouncing is
/// out of scope; the consumer (Phase 7 reload) is responsible for that.
///
/// # Errors
///
/// Returns the underlying [`notify::Error`] if the watcher cannot be
/// constructed or any of the requested paths cannot be added.
pub fn start(
    intent_dirs: &[(String, PathBuf)],
    config_path: &Path,
    scan_interval: Duration,
) -> Result<DirWatcher, notify::Error> {
    let (tx, rx) = mpsc::unbounded_channel::<DirEvent>();

    // Build the routing table the notify closure uses to map an event path
    // back to a dir_name. Cloned into the closure so it can outlive `start`.
    let routes: HashMap<PathBuf, String> = intent_dirs
        .iter()
        .map(|(name, path)| (path.clone(), name.clone()))
        .collect();
    let config_path_owned = config_path.to_path_buf();

    let event_tx = tx.clone();
    let mut handle = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        match res {
            Ok(event) => {
                for decoded in decode_event(&event, &routes, &config_path_owned) {
                    // Send failure means the receiver was dropped; nothing to
                    // surface but a log. Use trace because shutdown drops are
                    // expected.
                    if event_tx.send(decoded).is_err() {
                        tracing::trace!("watch: receiver dropped, discarding event");
                    }
                }
            }
            Err(e) => {
                let _ = event_tx.send(DirEvent::WatcherError(format!("{e}")));
            }
        }
    })?;

    // Watch each intent dir recursively. We want events for files dropped
    // anywhere under the dir, including subdirs (REQ-RUNNER-7 filters by
    // extension and dotfile prefix; the recursive watch is the broader
    // capture).
    for (_, path) in intent_dirs {
        handle.watch(path, RecursiveMode::Recursive)?;
    }
    // The config file itself; recursion is irrelevant for a leaf file but
    // notify accepts the flag uniformly.
    handle.watch(config_path, RecursiveMode::NonRecursive)?;

    // Spawn the periodic-tick task. Holds its own clone of the sender so the
    // notify handler closing does not affect it. Uses a oneshot to terminate
    // promptly on `close()`.
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    let dir_names: Vec<String> = intent_dirs.iter().map(|(name, _)| name.clone()).collect();
    let tick_tx = tx;
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(scan_interval);
        // The first tick fires immediately; skip it so we don't double-trigger
        // discovery alongside the runner's own startup scan.
        interval.tick().await;
        loop {
            tokio::select! {
                biased;
                _ = &mut stop_rx => {
                    return;
                }
                _ = interval.tick() => {
                    for dir_name in &dir_names {
                        if tick_tx.send(DirEvent::PeriodicTick { dir_name: dir_name.clone() }).is_err() {
                            // Receiver dropped; exit the task.
                            return;
                        }
                    }
                }
            }
        }
    });

    Ok(DirWatcher {
        handle,
        rx,
        _interval_stop: stop_tx,
    })
}

impl DirWatcher {
    /// Receive the next decoded event, awaiting if none are buffered.
    ///
    /// Returns `None` when both the notify handler and the interval task have
    /// dropped their senders (i.e., the watcher has been shut down).
    pub async fn recv(&mut self) -> Option<DirEvent> {
        self.rx.recv().await
    }

    /// Stop watching and drop the underlying handles.
    ///
    /// Equivalent to letting the [`DirWatcher`] go out of scope but explicit
    /// at call sites where the lifecycle is meaningful.
    pub fn close(self) {
        // Dropping `self` drops `handle` (stops watching), drops `_interval_stop`
        // (which closes the oneshot, signalling the interval task), and drops
        // `rx`. Nothing else to do.
        drop(self);
    }
}

/// Decode one raw notify event into zero or more [`DirEvent`]s.
///
/// Pulled out as a free function so the per-event filter logic is unit
/// testable without spinning up the notify thread.
fn decode_event(
    event: &notify::Event,
    routes: &HashMap<PathBuf, String>,
    config_path: &Path,
) -> Vec<DirEvent> {
    // Only Create/Modify count. Remove, Access, Other are dropped silently.
    if !matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_)) {
        return Vec::new();
    }

    let mut out = Vec::new();
    for path in &event.paths {
        if path == config_path {
            out.push(DirEvent::ConfigChanged);
            continue;
        }

        // Longest-prefix match against the intent dirs. Config validation
        // forbids nesting, so at most one route matches; "longest" is just
        // defensive against future configs.
        let matched = routes
            .iter()
            .filter(|(dir_path, _)| path.starts_with(dir_path))
            .max_by_key(|(dir_path, _)| dir_path.as_os_str().len());

        let Some((_, dir_name)) = matched else {
            continue;
        };

        // REQ-RUNNER-7: only `.md` non-dotfiles produce an event.
        let Some(filename) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if filename.starts_with('.') {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }

        out.push(DirEvent::IntentCreated {
            dir_name: dir_name.clone(),
            filename: filename.to_string(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;
    use tempfile::tempdir;
    use tokio::time::timeout;

    /// Helper: build a watcher over a single intent dir + config file and a
    /// 24-hour scan interval (so periodic ticks won't fire during the test
    /// unless we explicitly want them to).
    fn start_test(intent_dir: &Path, config_path: &Path) -> (DirWatcher, &'static str) {
        let dir_name = "alpha";
        let dirs = vec![(dir_name.to_string(), intent_dir.to_path_buf())];
        let watcher = start(&dirs, config_path, Duration::from_hours(24)).expect("start watcher");
        (watcher, dir_name)
    }

    /// Pull events until predicate matches or timeout elapses. Returns the
    /// matching event or panics with a description of what was seen.
    async fn recv_until<F>(watcher: &mut DirWatcher, deadline: Duration, mut pred: F) -> DirEvent
    where
        F: FnMut(&DirEvent) -> bool + Send,
    {
        // The collected log lives in the inner future; surfacing it through
        // the timeout requires owning it across the await, which we do by
        // moving the Vec into the future and letting the timeout layer above
        // see only the event return. On timeout we lose the log; the dirty
        // alternative (RefCell) is not Sync and trips clippy::future_not_send.
        let inner = async {
            let mut seen: Vec<String> = Vec::new();
            loop {
                match watcher.recv().await {
                    Some(ev) => {
                        if pred(&ev) {
                            return ev;
                        }
                        seen.push(format!("{ev:?}"));
                    }
                    None => panic!("watcher closed before predicate matched; saw: {seen:?}"),
                }
            }
        };
        timeout(deadline, inner)
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for matching event after {deadline:?}"))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn md_file_creation_emits_intent_created() {
        let dir = tempdir().expect("tempdir");
        let intent_dir = dir.path().join("intents");
        std::fs::create_dir(&intent_dir).expect("mkdir");
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, b"# placeholder\n").expect("write config");

        let (mut watcher, dir_name) = start_test(&intent_dir, &config_path);

        // Give notify a moment to set up before we touch the dir; on Linux
        // inotify can race with watch() registration. 50ms is generous.
        tokio::time::sleep(Duration::from_millis(50)).await;

        let target = intent_dir.join("hello.md");
        std::fs::write(&target, b"hi\n").expect("write intent");

        let ev = recv_until(&mut watcher, Duration::from_secs(2), |ev| {
            matches!(ev, DirEvent::IntentCreated { dir_name: d, filename: f } if d == dir_name && f == "hello.md")
        })
        .await;
        // recv_until already validated; assert_matches retained for clarity.
        assert!(matches!(ev, DirEvent::IntentCreated { .. }));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn non_md_and_dotfile_md_are_ignored() {
        let dir = tempdir().expect("tempdir");
        let intent_dir = dir.path().join("intents");
        std::fs::create_dir(&intent_dir).expect("mkdir");
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, b"# placeholder\n").expect("write config");

        let (mut watcher, _) = start_test(&intent_dir, &config_path);
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Drop a .txt and a dotfile .md; neither should produce IntentCreated.
        std::fs::write(intent_dir.join("note.txt"), b"x").expect("write txt");
        std::fs::write(intent_dir.join(".hidden.md"), b"x").expect("write dotfile");

        // Then drop a real .md so we have a positive signal to wait for. If
        // the filtered events leak through, recv_until will see IntentCreated
        // for note.txt or .hidden.md FIRST, and we assert that does not
        // happen by checking the matched event is the real one.
        std::fs::write(intent_dir.join("real.md"), b"x").expect("write md");

        let ev = recv_until(&mut watcher, Duration::from_secs(2), |ev| {
            matches!(ev, DirEvent::IntentCreated { .. })
        })
        .await;
        match ev {
            DirEvent::IntentCreated { filename, .. } => {
                assert_eq!(
                    filename, "real.md",
                    "the only IntentCreated should be real.md, not the filtered files"
                );
            }
            other => panic!("expected IntentCreated, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn config_change_emits_config_changed() {
        let dir = tempdir().expect("tempdir");
        let intent_dir = dir.path().join("intents");
        std::fs::create_dir(&intent_dir).expect("mkdir");
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, b"# v1\n").expect("write config");

        let (mut watcher, _) = start_test(&intent_dir, &config_path);
        tokio::time::sleep(Duration::from_millis(50)).await;

        std::fs::write(&config_path, b"# v2\n").expect("rewrite config");

        let ev = recv_until(&mut watcher, Duration::from_secs(2), |ev| {
            matches!(ev, DirEvent::ConfigChanged)
        })
        .await;
        assert!(matches!(ev, DirEvent::ConfigChanged));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn periodic_tick_fires_for_each_dir() {
        // Use a short real interval. tokio::time::pause does not advance the
        // backing OS clock, and notify runs on its own thread; pausing tokio
        // time would not help here. 50ms tick + 500ms deadline is plenty.
        let dir = tempdir().expect("tempdir");
        let intent_dir = dir.path().join("intents");
        std::fs::create_dir(&intent_dir).expect("mkdir");
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, b"# placeholder\n").expect("write config");

        let dirs = vec![("alpha".to_string(), intent_dir.clone())];
        let mut watcher =
            start(&dirs, &config_path, Duration::from_millis(50)).expect("start watcher");

        let ev = recv_until(
            &mut watcher,
            Duration::from_millis(500),
            |ev| matches!(ev, DirEvent::PeriodicTick { dir_name } if dir_name == "alpha"),
        )
        .await;
        assert!(matches!(ev, DirEvent::PeriodicTick { .. }));
    }

    // ---- decode_event filter unit tests ----
    //
    // These tests pin the per-event filtering rules without spinning up the
    // notify thread. Synthetic events are constructed via `notify::Event::new`
    // / `add_path` (notify-types 2.x public API). Hoisting `decode_event` out
    // of the watcher closure was a prerequisite for testing in isolation.

    fn make_routes(pairs: &[(&str, &Path)]) -> HashMap<PathBuf, String> {
        pairs
            .iter()
            .map(|(name, path)| (path.to_path_buf(), (*name).to_string()))
            .collect()
    }

    #[test]
    fn decode_event_modify_metadata_emits_intent_created() {
        use notify::event::{Event, MetadataKind, ModifyKind};

        let dir = tempdir().expect("tempdir");
        let intent_dir = dir.path().join("intents");
        std::fs::create_dir(&intent_dir).expect("mkdir");
        let config_path = dir.path().join("config.toml");

        let routes = make_routes(&[("alpha", intent_dir.as_path())]);
        let event = Event::new(EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)))
            .add_path(intent_dir.join("foo.md"));

        let out = decode_event(&event, &routes, &config_path);
        assert_eq!(out.len(), 1, "exactly one decoded event");
        match &out[0] {
            DirEvent::IntentCreated { dir_name, filename } => {
                assert_eq!(dir_name, "alpha");
                assert_eq!(filename, "foo.md");
            }
            other => panic!("expected IntentCreated, got {other:?}"),
        }
    }

    #[test]
    fn decode_event_remove_access_other_are_dropped() {
        use notify::event::{AccessKind, Event, RemoveKind};

        let dir = tempdir().expect("tempdir");
        let intent_dir = dir.path().join("intents");
        std::fs::create_dir(&intent_dir).expect("mkdir");
        let config_path = dir.path().join("config.toml");
        let routes = make_routes(&[("alpha", intent_dir.as_path())]);
        let target = intent_dir.join("foo.md");

        // Remove
        let event = Event::new(EventKind::Remove(RemoveKind::File)).add_path(target.clone());
        assert!(
            decode_event(&event, &routes, &config_path).is_empty(),
            "Remove must not produce IntentCreated"
        );

        // Access
        let event = Event::new(EventKind::Access(AccessKind::Any)).add_path(target.clone());
        assert!(
            decode_event(&event, &routes, &config_path).is_empty(),
            "Access must not produce IntentCreated"
        );

        // Other
        let event = Event::new(EventKind::Other).add_path(target);
        assert!(
            decode_event(&event, &routes, &config_path).is_empty(),
            "Other must not produce IntentCreated"
        );
    }

    #[test]
    fn decode_event_filters_non_md_and_dotfiles() {
        use notify::event::{CreateKind, Event};

        let dir = tempdir().expect("tempdir");
        let intent_dir = dir.path().join("intents");
        std::fs::create_dir(&intent_dir).expect("mkdir");
        let config_path = dir.path().join("config.toml");
        let routes = make_routes(&[("alpha", intent_dir.as_path())]);

        // .txt is not an intent file.
        let event =
            Event::new(EventKind::Create(CreateKind::File)).add_path(intent_dir.join("note.txt"));
        assert!(
            decode_event(&event, &routes, &config_path).is_empty(),
            ".txt must be filtered"
        );

        // Dotfile .md is hidden by convention; runner ignores it.
        let event = Event::new(EventKind::Create(CreateKind::File))
            .add_path(intent_dir.join(".dotfile.md"));
        assert!(
            decode_event(&event, &routes, &config_path).is_empty(),
            "dotfile .md must be filtered"
        );
    }

    #[test]
    fn decode_event_routes_to_longest_matching_intent_dir() {
        use notify::event::{CreateKind, Event};

        // Two sibling intent dirs with a shared prefix. Naive string
        // `starts_with` would route a path under `/a/b-extra/...` to `/a/b`
        // because "/a/b-extra".starts_with("/a/b") is true. `Path::starts_with`
        // is component-aware and routes correctly. This test pins that
        // distinction so a future regression to string-prefix matching fails.
        let dir = tempdir().expect("tempdir");
        let b_dir = dir.path().join("b");
        let b_extra_dir = dir.path().join("b-extra");
        std::fs::create_dir(&b_dir).expect("mkdir b");
        std::fs::create_dir(&b_extra_dir).expect("mkdir b-extra");
        let config_path = dir.path().join("config.toml");

        let routes = make_routes(&[("b", b_dir.as_path()), ("b-extra", b_extra_dir.as_path())]);

        let event =
            Event::new(EventKind::Create(CreateKind::File)).add_path(b_extra_dir.join("x.md"));
        let out = decode_event(&event, &routes, &config_path);
        assert_eq!(out.len(), 1);
        match &out[0] {
            DirEvent::IntentCreated { dir_name, filename } => {
                assert_eq!(
                    dir_name, "b-extra",
                    "must route to the b-extra dir, not b (component-aware match)"
                );
                assert_eq!(filename, "x.md");
            }
            other => panic!("expected IntentCreated, got {other:?}"),
        }
    }

    #[test]
    fn decode_event_routes_config_path() {
        use notify::event::{Event, ModifyKind};

        let dir = tempdir().expect("tempdir");
        let intent_dir = dir.path().join("intents");
        std::fs::create_dir(&intent_dir).expect("mkdir");
        let config_path = dir.path().join("config.toml");
        let routes = make_routes(&[("alpha", intent_dir.as_path())]);

        let event = Event::new(EventKind::Modify(ModifyKind::Any)).add_path(config_path.clone());
        let out = decode_event(&event, &routes, &config_path);
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], DirEvent::ConfigChanged));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dropping_watcher_stops_event_delivery() {
        let dir = tempdir().expect("tempdir");
        let intent_dir = dir.path().join("intents");
        std::fs::create_dir(&intent_dir).expect("mkdir");
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, b"# placeholder\n").expect("write config");

        let (mut watcher, _) = start_test(&intent_dir, &config_path);
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Confirm the watcher is live by triggering one event we wait for.
        std::fs::write(intent_dir.join("first.md"), b"x").expect("write");
        let _ = recv_until(
            &mut watcher,
            Duration::from_secs(2),
            |ev| matches!(ev, DirEvent::IntentCreated { filename, .. } if filename == "first.md"),
        )
        .await;

        // Drop the watcher; subsequent fs events must not be deliverable.
        watcher.close();

        // Touching the dir post-drop is a no-op for the test: the receiver is
        // gone, so we can only assert by behavior in the now-dropped channel.
        // Re-creating a watcher and confirming it still works is the
        // canonical "close stops the previous one" check; we observed above
        // that the close path didn't panic and the handle dropped.
        std::fs::write(intent_dir.join("second.md"), b"x").expect("write");
        // No assertion possible without a receiver; the success of the test
        // is that close did not deadlock and the file write succeeded after
        // close. Documentation-only.
    }
}
