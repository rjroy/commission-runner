//! Tempdir-based fixture builders for the Phase-9 integration tests.
//!
//! [`TestEnv`] lays out a tempdir with subdirs for each intent dir and
//! response dir, then writes a TOML config the runner can load. The fixture
//! intentionally writes the config TOML rather than synthesizing a
//! `ResolvedConfig` directly: hot-reload requires a real file on disk for
//! the watcher to observe, and routing the golden-path test through the same
//! load path catches breakage in the loader contract.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

/// One directory entry in the test config. `backend` selects which entry in
/// the test registry the worker dispatches to; for Phase 9 every scenario
/// uses a scripted backend and one selector per dir.
pub struct IntentDirSpec {
    pub name: String,
    pub backend: String,
    /// Inline TOML for the dir's `backend_config` value, e.g. `{}` or
    /// `{ model = "default" }`. The string is dropped verbatim into the
    /// generated TOML to the right of `backend_config = `.
    pub backend_config_toml: String,
}

impl IntentDirSpec {
    pub fn new(name: impl Into<String>, backend: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            backend: backend.into(),
            backend_config_toml: "{}".to_string(),
        }
    }

    /// Replace the inline `backend_config` TOML for this dir. Caller is
    /// responsible for producing valid inline-table TOML.
    #[must_use]
    pub fn with_backend_config_toml(mut self, toml: impl Into<String>) -> Self {
        self.backend_config_toml = toml.into();
        self
    }
}

/// Per-scenario tempdir layout. Holds the `TempDir` itself so files survive
/// for the whole test, and exposes resolved paths for assertions.
pub struct TestEnv {
    pub temp: TempDir,
    pub config_path: PathBuf,
    pub state_db_path: PathBuf,
    /// Per-dir paths in declaration order: (name, intent_dir, response_dir).
    pub dirs: Vec<(String, PathBuf, PathBuf)>,
}

impl TestEnv {
    /// Look up the `(intent_dir, response_dir)` pair by dir name.
    #[must_use]
    pub fn dir_paths(&self, name: &str) -> Option<(&Path, &Path)> {
        self.dirs.iter().find_map(|(n, i, r)| {
            if n == name {
                Some((i.as_path(), r.as_path()))
            } else {
                None
            }
        })
    }

    /// Drop a UTF-8 intent file with the given filename + body. The body is
    /// expected to include its own frontmatter fences. Uses `write` so the
    /// watcher sees a Create event; an editor-style temp+rename is unnecessary
    /// for `tests/` since we never simulate atomic replacement of an intent.
    ///
    /// # Panics
    ///
    /// Panics if the dir does not resolve (test bug) or the write fails.
    pub fn drop_intent(&self, dir_name: &str, filename: &str, body: &str) -> PathBuf {
        let (intent_dir, _) = self
            .dir_paths(dir_name)
            .unwrap_or_else(|| panic!("unknown dir name in fixture: {dir_name}"));
        let path = intent_dir.join(filename);
        std::fs::write(&path, body).expect("write intent file");
        path
    }
}

/// Builder for the per-scenario [`TestEnv`]. Append dirs in declaration order;
/// the resulting TOML keeps that order so log lines and arrival ordering are
/// predictable.
pub struct ConfigBuilder {
    dirs: Vec<IntentDirSpec>,
    cancellation_deadline_secs: u32,
}

impl Default for ConfigBuilder {
    fn default() -> Self {
        Self {
            dirs: Vec::new(),
            // Tests need a deadline that won't trip during a 200ms scripted
            // delay. 5 seconds is the production default; we keep parity.
            cancellation_deadline_secs: 5,
        }
    }
}

impl ConfigBuilder {
    /// Register a dir entry. Consumes and returns `Self` so chained calls
    /// can flow into the terminating [`Self::build`] without cloning.
    #[must_use]
    pub fn with_dir(mut self, dir: IntentDirSpec) -> Self {
        self.dirs.push(dir);
        self
    }

    /// Override the cancellation deadline.
    #[must_use]
    pub fn cancellation_deadline_secs(mut self, secs: u32) -> Self {
        self.cancellation_deadline_secs = secs;
        self
    }

    /// Materialize the config tempdir.
    ///
    /// Layout:
    /// - `<tmp>/state.sqlite` — state DB (created on `serve_with_shutdown`).
    /// - `<tmp>/config.toml` — the runner's config file.
    /// - `<tmp>/<name>/intents/` — watched intent dir for `<name>`.
    /// - `<tmp>/<name>/responses/` — response output dir for `<name>`.
    ///
    /// `validate::validate_cross_field` requires every `intent_dir` to exist
    /// and every `response_dir` to be writable; both are pre-created here.
    ///
    /// # Panics
    ///
    /// Panics if the tempdir, any subdir, or the config file cannot be
    /// created — all of which would fail the test anyway.
    #[must_use]
    pub fn build(self) -> TestEnv {
        let temp = TempDir::new().expect("create scenario tempdir");
        let state_db_path = temp.path().join("state.sqlite");
        let config_path = temp.path().join("config.toml");

        let mut dir_paths: Vec<(String, PathBuf, PathBuf, PathBuf)> =
            Vec::with_capacity(self.dirs.len());
        for spec in &self.dirs {
            let intent_dir = temp.path().join(&spec.name).join("intents");
            let response_dir = temp.path().join(&spec.name).join("responses");
            let workspace_dir = temp.path().join(&spec.name).join("workspace");
            std::fs::create_dir_all(&intent_dir).expect("create intent dir");
            std::fs::create_dir_all(&response_dir).expect("create response dir");
            std::fs::create_dir_all(&workspace_dir).expect("create workspace dir");
            dir_paths.push((spec.name.clone(), intent_dir, response_dir, workspace_dir));
        }
        let toml = render_config_toml(
            &state_db_path,
            self.cancellation_deadline_secs,
            dir_paths
                .iter()
                .map(|(name, intent_dir, response_dir, workspace_dir)| {
                    let spec = self
                        .dirs
                        .iter()
                        .find(|s| s.name == *name)
                        .expect("name matches");
                    RenderedDir {
                        name,
                        intent_dir,
                        response_dir,
                        workspace_dir,
                        backend: &spec.backend,
                        backend_config_toml: &spec.backend_config_toml,
                    }
                }),
        );
        write_config(&config_path, &toml);

        TestEnv {
            temp,
            config_path,
            state_db_path,
            dirs: dir_paths
                .into_iter()
                .map(|(n, i, r, _w)| (n, i, r))
                .collect(),
        }
    }
}

/// One rendered dir entry for [`render_config_toml`]. References borrowed; the
/// renderer itself does not allocate per-dir intermediate strings.
pub struct RenderedDir<'a> {
    pub name: &'a str,
    pub intent_dir: &'a Path,
    pub response_dir: &'a Path,
    pub workspace_dir: &'a Path,
    pub backend: &'a str,
    pub backend_config_toml: &'a str,
}

/// Render a runner config TOML body without creating any directories. Used by
/// [`ConfigBuilder::build`] (which creates the dirs first) and by hot-reload
/// scenarios that rewrite a pre-existing tempdir layout.
///
/// The output is the same shape `ConfigBuilder::build` writes; using a single
/// renderer keeps the two paths in sync if either side gains a field.
pub fn render_config_toml<'a>(
    state_db_path: &Path,
    cancellation_deadline_secs: u32,
    dirs: impl IntoIterator<Item = RenderedDir<'a>>,
) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    out.push_str("schema_version = 1\n\n");
    let _ = writeln!(
        out,
        "[globals]\nstate_db_path = {:?}\ncancellation_deadline_secs = {}\n",
        state_db_path.display().to_string(),
        cancellation_deadline_secs,
    );
    for d in dirs {
        let _ = writeln!(out, "[[intent_dirs]]");
        let _ = writeln!(out, "name = {:?}", d.name);
        let _ = writeln!(out, "intent_dir = {:?}", d.intent_dir.display().to_string());
        let _ = writeln!(
            out,
            "response_dir = {:?}",
            d.response_dir.display().to_string(),
        );
        let _ = writeln!(
            out,
            "workspace_dir = {:?}",
            d.workspace_dir.display().to_string(),
        );
        let _ = writeln!(out, "backend = {:?}", d.backend);
        let _ = writeln!(out, "backend_config = {}", d.backend_config_toml);
        out.push('\n');
    }
    out
}

/// Atomic-ish write: write to a sibling `.tmp` then rename. Mirrors how an
/// editor saves the config, so the runner's debounce logic exercises a
/// real-world event sequence rather than a single inline truncate.
pub fn write_config(path: &Path, body: &str) {
    let parent = path.parent().expect("config path has parent");
    let tmp = parent.join(format!(
        "{}.tmp",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("config"),
    ));
    let mut f = std::fs::File::create(&tmp).expect("create config tmp");
    f.write_all(body.as_bytes()).expect("write config tmp");
    f.sync_all().expect("sync config tmp");
    drop(f);
    std::fs::rename(&tmp, path).expect("rename config into place");
}

/// Read a response markdown file's leading frontmatter into the
/// `ResponseFrontmatter` type via the public `parse_frontmatter`.
///
/// # Panics
///
/// Panics if the response file is missing or unreadable. Tests already polled
/// for the file to exist before calling.
pub fn read_response_frontmatter(path: &Path) -> commission_runner::response::ResponseFrontmatter {
    commission_runner::response::parse_frontmatter(path)
        .expect("read response file")
        .expect("response file has frontmatter")
}

/// Build a well-formed minimal intent body: empty frontmatter + body line.
#[must_use]
pub fn minimal_intent_body(payload: &str) -> String {
    format!("---\n---\n{payload}\n")
}
