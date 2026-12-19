//! Minimal YAML composition loader for `cordis.yml`.
//!
//! Reads the documented subset: a top-level `entries:` sequence whose items
//! carry `id`, `plugin`, `config`, `disabled` and optional `inject` metadata.
//! Scalars, block/flow sequences and maps, comments, quotes and the `!!js`
//! tag are understood; `!!js $name` resolves as a variable reference and
//! `!!js <literal>` is just the literal. There is deliberately no general
//! JavaScript expression evaluator.
//!
//! Wheel-reinvention note: a maintained YAML crate would be the normal
//! choice (`serde_yaml` is deprecated and forwards to `noyalib`; `yaml-rust2`
//! is another live option). This PoC freezes `Cargo.toml`, so adding any
//! dependency is out of scope. The indentation parser below is ~200 lines
//! and intentionally limited to the shipped format. If entries ever gain
//! anchors, multi-document files or real expressions, replace it with a
//! maintained crate instead of growing it further.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};

use crate::config::{FieldSpec, ValidationError, Value, validate_with_warnings};
use crate::context::Context;
use crate::error::Error;
use crate::events::BoxFuture;
use crate::plugin::{Fiber, FunctionPlugin};

/// Failures produced while parsing or resolving a composition.
#[derive(Debug, Clone, PartialEq)]
pub enum LoaderError {
    Syntax {
        line: usize,
        message: String,
    },
    Structure(String),
    MissingPlugin {
        entry: String,
    },
    UnknownPlugin {
        plugin: String,
        entry: String,
    },
    DuplicatePlugin {
        id: String,
    },
    InvalidDisabled {
        entry: String,
        got: &'static str,
    },
    UnresolvedReference {
        path: String,
        name: String,
    },
    InvalidExpression {
        path: String,
        expression: String,
        reason: String,
    },
    Validation(Vec<ValidationError>),
    Mount(String),
    TooDeep {
        depth: usize,
        max: usize,
    },
}

impl fmt::Display for LoaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax { line, message } => write!(f, "line {line}: {message}"),
            Self::Structure(message) => write!(f, "invalid composition: {message}"),
            Self::MissingPlugin { entry } => write!(f, "{entry} is missing `plugin`"),
            Self::UnknownPlugin { plugin, entry } => {
                write!(f, "{entry} references unregistered plugin `{plugin}`")
            }
            Self::DuplicatePlugin { id } => {
                write!(f, "plugin `{id}` is already registered")
            }
            Self::InvalidDisabled { entry, got } => {
                write!(f, "{entry}.disabled expected boolean but got {got}")
            }
            Self::UnresolvedReference { path, name } => {
                write!(f, "{path} has unresolved reference ${name}")
            }
            Self::InvalidExpression {
                path,
                expression,
                reason,
            } => write!(
                f,
                "{path} has invalid !!js expression `{expression}`: {reason}"
            ),
            Self::Validation(errors) => {
                f.write_str("invalid config: ")?;
                for (index, error) in errors.iter().enumerate() {
                    if index > 0 {
                        f.write_str("; ")?;
                    }
                    write!(f, "{error}")?;
                }
                Ok(())
            }
            Self::Mount(message) => write!(f, "failed to mount fiber: {message}"),
            Self::TooDeep { depth, max } => {
                write!(f, "composition nesting depth {depth} exceeds limit {max}")
            }
        }
    }
}

impl std::error::Error for LoaderError {}

impl From<LoaderError> for Error {
    fn from(error: LoaderError) -> Self {
        Self::Other(error.to_string())
    }
}

/// Values available to `$name` references in config and `disabled` fields.
#[derive(Debug, Clone, Default)]
pub struct VarTable {
    values: BTreeMap<String, Value>,
    /// Base directory used to resolve DSH's `dshHomePath('...')` helper.
    home_path: Option<std::path::PathBuf>,
    /// Environment variable names exposed to `!!js env.X` / `process.env.X`.
    /// Empty by default (fail-closed): compositions must never read arbitrary
    /// process secrets (swarm review R3-IV).
    env_allowlist: std::collections::BTreeSet<String>,
}

impl VarTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, name: impl Into<String>, value: Value) -> &mut Self {
        self.values.insert(name.into(), value);
        self
    }

    pub fn get(&self, name: &str) -> Option<&Value> {
        // Every `env.*` access funnels through here (`env.X`, `process.env.X`,
        // `process?.env.X`, and auto-evaluated quoted strings), so this single
        // check closes all four bypass paths (R3-IV review).
        // An empty allowlist means "not configured": explicit host injections
        // via insert()/with_env_value() are honoured. Once from_env_allowlisted
        // sets a list, only names on it are visible.
        if !self.env_allowlist.is_empty()
            && let Some(env_name) = name.strip_prefix("env.")
            && !self.env_allowlist.contains(env_name)
        {
            return None;
        }
        self.values.get(name)
    }

    /// Set the base directory for `dshHomePath('...')` expressions.
    pub fn with_home_path(mut self, path: impl AsRef<std::path::Path>) -> Self {
        self.home_path = Some(path.as_ref().to_path_buf());
        self
    }

    /// Insert an `env.NAME` value without mutating the process environment.
    pub fn with_env_value(mut self, name: &str, value: impl Into<String>) -> Self {
        self.values
            .insert(format!("env.{name}"), Value::String(value.into()));
        self
    }

    /// Populate the table with `process.env.*`-style entries from the real
    /// process environment, so `!!js process.env.FOO` resolves in DSH-style
    /// compositions without evaluating JavaScript.
    /// Import only the explicitly allow-listed environment variables.
    /// Credentials (e.g. `DEEPSEEK_API_KEY`) must never be included: they are
    /// resolved through the dedicated `BTreeMap` passed to plugin `mount()`.
    pub fn from_env_allowlisted(mut self, names: &[&str]) -> Self {
        for name in names {
            self.env_allowlist.insert((*name).to_string());
        }
        for (key, value) in std::env::vars() {
            if self.env_allowlist.contains(&key) {
                self.values
                    .entry(format!("env.{key}"))
                    .or_insert_with(|| Value::String(value));
            }
        }
        self
    }
}

/// One resolved `entries:` row.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub id: String,
    pub plugin: String,
    pub config: Value,
    pub disabled: bool,
    /// Dependency names from the entry, merged with `PluginFactory::inject`
    /// by [`Entry::to_plugin`] so they drive `Fiber` waiting too. Because the
    /// existing `Plugin::inject` returns `&[&'static str]`, runtime strings
    /// are interned once per process (see `intern_inject_name`).
    pub inject: Vec<String>,
}

/// Persisted enable/disable overrides for a composition's entries.
/// A host (for example a GPUI toggle UI) saves this so a restart restores
/// the user's choices instead of the YAML defaults.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompositionState {
    /// `true` = enabled, `false` = disabled. Absent entries keep YAML default.
    pub overrides: BTreeMap<String, bool>,
}

impl CompositionState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&mut self, id: impl Into<String>, enabled: bool) {
        self.overrides.insert(id.into(), enabled);
    }

    pub fn is_enabled(&self, id: &str, default: bool) -> bool {
        self.overrides.get(id).copied().unwrap_or(default)
    }

    /// Persist atomically (sibling temp file + rename).
    pub fn save(&self, path: impl AsRef<std::path::Path>) -> Result<(), LoaderError> {
        let path = path.as_ref();
        let mut map = serde_json::Map::new();
        for (id, enabled) in &self.overrides {
            map.insert(id.clone(), serde_json::Value::Bool(*enabled));
        }
        // Unique sibling temp name: a fixed `.tmp` suffix collides when two
        // processes save the same state concurrently, and one rename could
        // persist the other's data (swarm review R2-BV03). No counter field is
        // added so CompositionState keeps its derived Clone/PartialEq.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let unique = format!(
            "{}.{}.{}.tmp",
            path.file_name().unwrap_or_default().to_string_lossy(),
            std::process::id(),
            nanos
        );
        let temp = path.with_file_name(unique);
        std::fs::write(&temp, serde_json::Value::Object(map).to_string())
            .map_err(|error| LoaderError::Structure(error.to_string()))?;
        std::fs::rename(&temp, path).map_err(|error| {
            let _ = std::fs::remove_file(&temp);
            LoaderError::Structure(error.to_string())
        })
    }

    /// Load overrides, surfacing corruption instead of silently falling back
    /// to YAML defaults (a saved `false` must not become enabled on restart).
    /// A missing file is a fresh start (`Ok` with empty overrides). Keys absent
    /// from the current YAML are kept as overrides (no schema allowlist); only
    /// non-boolean values are rejected (swarm review R20-DUAL5-05).
    /// Maximum number of bytes accepted when loading a persisted composition state file.
    pub const MAX_STATE_BYTES: u64 = 1024 * 1024;

    pub fn try_load(path: impl AsRef<std::path::Path>) -> std::result::Result<Self, LoaderError> {
        use std::io::Read as _;

        let path = path.as_ref();
        let meta = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(LoaderError::Structure(format!(
                    "cannot read composition state {}: {error}",
                    path.display()
                )));
            }
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(LoaderError::Structure(format!(
                "composition state {} must be a regular file (symlinks and special files are rejected)",
                path.display()
            )));
        }
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(LoaderError::Structure(format!(
                    "cannot read composition state {}: {error}",
                    path.display()
                )));
            }
        };
        let opened_meta = file.metadata().map_err(|error| {
            LoaderError::Structure(format!(
                "cannot stat composition state {}: {error}",
                path.display()
            ))
        })?;
        if !opened_meta.file_type().is_file() {
            return Err(LoaderError::Structure(format!(
                "composition state {} must be a regular file",
                path.display()
            )));
        }
        let mut bytes = Vec::new();
        file.take(Self::MAX_STATE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| {
                LoaderError::Structure(format!(
                    "cannot read composition state {}: {error}",
                    path.display()
                ))
            })?;
        if bytes.len() as u64 > Self::MAX_STATE_BYTES {
            return Err(LoaderError::Structure(format!(
                "composition state {} exceeds {}-byte limit",
                path.display(),
                Self::MAX_STATE_BYTES
            )));
        }
        let text = String::from_utf8(bytes).map_err(|error| {
            LoaderError::Structure(format!(
                "composition state {} is not valid UTF-8: {error}",
                path.display()
            ))
        })?;
        let value: serde_json::Value = serde_json::from_str(&text).map_err(|error| {
            LoaderError::Structure(format!(
                "invalid composition state JSON in {}: {error}",
                path.display()
            ))
        })?;
        let Some(map) = value.as_object() else {
            return Err(LoaderError::Structure(format!(
                "composition state in {} must be an object",
                path.display()
            )));
        };
        let mut overrides = BTreeMap::new();
        for (id, enabled) in map {
            let Some(flag) = enabled.as_bool() else {
                return Err(LoaderError::Structure(format!(
                    "composition state override for {id} must be a boolean"
                )));
            };
            overrides.insert(id.clone(), flag);
        }
        Ok(Self { overrides })
    }

    /// Backwards-compatible loader that falls back to defaults on corruption.
    /// Prefer `try_load` when a saved `false` must be preserved.
    pub fn load(path: impl AsRef<std::path::Path>) -> Self {
        Self::try_load(path).unwrap_or_default()
    }
}

/// A parsed `cordis.yml` composition.
/// A non-fatal parse warning (e.g. an unrecognised entry key).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompositionWarning {
    pub entry: String,
    pub key: String,
}

#[derive(Debug, Clone, Default)]
pub struct Composition {
    pub entries: Vec<Entry>,
    /// Unrecognised keys found while parsing; callers can surface these as
    /// diagnostics. Equality ignores warnings for backward compatibility.
    pub warnings: Vec<CompositionWarning>,
}

impl PartialEq for Composition {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}

impl Composition {
    /// Parse without variable substitutions.
    pub fn parse(yaml: &str) -> Result<Self, LoaderError> {
        Self::parse_with_vars(yaml, &VarTable::new())
    }

    /// Parse and resolve `$name` references against `vars`.
    pub fn parse_with_vars(yaml: &str, vars: &VarTable) -> Result<Self, LoaderError> {
        let limits = limits_for(yaml);
        let lines = tokenize(yaml)?;
        let root = if lines.is_empty() {
            Node::Map(Vec::new())
        } else {
            let mut index = 0;
            let indent = lines[0].indent;
            parse_node(&lines, &mut index, indent, limits, 1)?
        };

        let mut entries = Vec::new();
        let mut warnings = Vec::new();
        match root {
            // A bare top-level sequence is the patch form used by DSH's
            // `cordis.yml` snapshot fixtures.
            Node::Seq(items) => {
                let mut flat = Vec::new();
                for item in items {
                    flatten_entry_nodes(item, &mut flat)?;
                }
                for (index, item) in flat.into_iter().enumerate() {
                    entries.push(parse_entry(item, index, vars, limits, &mut warnings)?);
                }
            }
            Node::Map(pairs) => {
                for (key, node) in pairs {
                    if key != "entries" {
                        continue;
                    }
                    let mut flat = Vec::new();
                    for item in node.into_seq()? {
                        flatten_entry_nodes(item, &mut flat)?;
                    }
                    for (index, item) in flat.into_iter().enumerate() {
                        entries.push(parse_entry(item, index, vars, limits, &mut warnings)?);
                    }
                }
            }
            other => {
                return Err(LoaderError::Structure(format!(
                    "expected a mapping or sequence but got {}",
                    other.kind()
                )));
            }
        }
        Ok(Self { entries, warnings })
    }

    /// Entries that should actually be mounted (`disabled: true` is skipped).
    pub fn enabled(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(|entry| !entry.disabled)
    }

    /// Entries enabled after applying persisted overrides. An override can
    /// re-enable a row that YAML marked `disabled: true`.
    pub fn enabled_with(&self, state: &CompositionState) -> Vec<Entry> {
        self.entries
            .iter()
            .filter(|entry| state.is_enabled(&entry.id, !entry.disabled))
            .cloned()
            .collect()
    }

    /// Validate each enabled entry's config and mount it as a fiber.
    /// Mount with persisted enable/disable overrides applied.
    pub async fn mount(
        &self,
        ctx: &Context,
        registry: &PluginRegistry,
    ) -> Result<Vec<Fiber>, LoaderError> {
        self.mount_with(ctx, registry, &CompositionState::new())
            .await
    }

    /// Mount entries selected by `state` (YAML defaults overridden by saved
    /// host choices). Callers must unload any previous fibers before calling
    /// this again with a different state to avoid duplicate mounts.
    pub async fn mount_with(
        &self,
        ctx: &Context,
        registry: &PluginRegistry,
        state: &CompositionState,
    ) -> Result<Vec<Fiber>, LoaderError> {
        let mut fibers = Vec::new();
        for entry in self.enabled_with(state) {
            let plugin = entry.to_plugin(registry);
            let result = match plugin {
                Ok(plugin) => Fiber::mount(ctx, Box::new(plugin))
                    .await
                    .map_err(|error| LoaderError::Mount(format!("{}: {error}", entry.id))),
                Err(error) => Err(error),
            };
            match result {
                Ok(fiber) => fibers.push(fiber),
                Err(error) => {
                    // A partial mount must not leave earlier plugins running:
                    // unload in reverse order and surface the original error.
                    for fiber in fibers.drain(..).rev() {
                        let _ = fiber.unload().await;
                    }
                    return Err(error);
                }
            }
        }
        Ok(fibers)
    }

    /// Mount every entry whose plugin id is registered, skipping unknown ones.
    /// Useful for real DSH compositions that reference plugins a port has not
    /// implemented yet: partial support still boots the known subset.
    pub async fn mount_available(
        &self,
        ctx: &Context,
        registry: &PluginRegistry,
    ) -> Result<MountReport, LoaderError> {
        self.mount_available_with(ctx, registry, &CompositionState::new())
            .await
    }

    /// Partial mount with persisted overrides applied.
    pub async fn mount_available_with(
        &self,
        ctx: &Context,
        registry: &PluginRegistry,
        state: &CompositionState,
    ) -> Result<MountReport, LoaderError> {
        let mut report = MountReport::default();
        for entry in self.enabled_with(state) {
            match entry.to_plugin_with_warnings(registry) {
                Ok((plugin, warnings)) => {
                    for warning in warnings {
                        report.warnings.push(CompositionWarning {
                            entry: entry.id.clone(),
                            key: format!("config:{warning}"),
                        });
                    }
                    match Fiber::mount(ctx, Box::new(plugin)).await {
                        Ok(fiber) => report.mounted.push(fiber),
                        Err(error) => report
                            .failed
                            .push((entry.id.clone(), format!("mount: {error}"))),
                    }
                }
                Err(LoaderError::UnknownPlugin { plugin, .. }) => {
                    report.skipped_unknown.push((entry.id.clone(), plugin));
                }
                Err(error) => report.failed.push((entry.id.clone(), error.to_string())),
            }
        }
        Ok(report)
    }
}

/// Outcome of a partial composition mount.
#[derive(Default)]
pub struct MountReport {
    pub mounted: Vec<Fiber>,
    /// Entries whose plugin id is not in the registry.
    pub skipped_unknown: Vec<(String, String)>,
    /// Entries that had a factory but failed validation or mounting.
    pub failed: Vec<(String, String)>,
    /// Config-key warnings collected while mounting (swarm review R7-CF09).
    pub warnings: Vec<CompositionWarning>,
}

impl Entry {
    /// Turn a resolved entry into a `FunctionPlugin`, which `Fiber::mount`
    /// accepts directly. Config is validated here, before `apply` can run.
    /// Dependency names from YAML and from the factory are merged (deduplicated).
    pub fn to_plugin(&self, registry: &PluginRegistry) -> Result<FunctionPlugin, LoaderError> {
        self.to_plugin_with_warnings(registry)
            .map(|(plugin, _)| plugin)
    }

    /// Like [`Entry::to_plugin`], additionally returning config-key warnings
    /// (swarm review R7-CF09).
    pub fn to_plugin_with_warnings(
        &self,
        registry: &PluginRegistry,
    ) -> Result<(FunctionPlugin, Vec<String>), LoaderError> {
        let factory = registry
            .get(&self.plugin)
            .ok_or_else(|| LoaderError::UnknownPlugin {
                plugin: self.plugin.clone(),
                entry: self.id.clone(),
            })?;
        // A plugin without a declared schema receives its config verbatim;
        // a plugin with one receives only validated/declared fields + defaults.
        let (config, warnings) = if factory.fields.is_empty() {
            (self.config.clone(), Vec::new())
        } else {
            validate_with_warnings(&factory.fields, &self.config)
                .map_err(LoaderError::Validation)?
        };
        let mut inject = factory.inject.clone();
        for name in &self.inject {
            let name = intern_inject_name(name)?;
            if !inject.contains(&name) {
                inject.push(name);
            }
        }

        let apply = factory.apply.clone();
        let plugin = FunctionPlugin::new(self.id.clone(), move |ctx| {
            let apply = apply.clone();
            let config = config.clone();
            apply(ctx, &config)
        });
        Ok((plugin.with_inject(inject), warnings))
    }
}

/// Give a runtime dependency name the `'static` lifetime required by
/// `Plugin::inject() -> &[&'static str]`, without `unsafe`. Each distinct name
/// is leaked at most once per process, so repeated mounts/HMR reloads with the
/// same names do not grow memory without bound.
/// Maximum distinct inject names kept in the intern pool.
const MAX_INTERNED_INJECT_NAMES: usize = 512;
/// Maximum length of a single inject name.
const MAX_INJECT_NAME_LEN: usize = 128;

/// Validate an inject name before it becomes a Context service key (R3-IV).
fn validate_inject_name(name: &str) -> std::result::Result<(), LoaderError> {
    if name.is_empty()
        || name.len() > MAX_INJECT_NAME_LEN
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err(LoaderError::Structure(format!(
            "invalid inject name: {name:?}"
        )));
    }
    Ok(())
}

fn intern_inject_name(name: &str) -> std::result::Result<&'static str, LoaderError> {
    validate_inject_name(name)?;
    static INTERNED: OnceLock<Mutex<BTreeSet<&'static str>>> = OnceLock::new();
    let names = INTERNED.get_or_init(|| Mutex::new(BTreeSet::new()));
    let mut names = names
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(interned) = names.get(name) {
        return Ok(interned);
    }
    if names.len() >= MAX_INTERNED_INJECT_NAMES {
        return Err(LoaderError::Structure(format!(
            "inject name intern pool exhausted ({MAX_INTERNED_INJECT_NAMES} names)"
        )));
    }
    let leaked: &'static str = Box::leak(name.to_string().into_boxed_str());
    names.insert(leaked);
    Ok(leaked)
}

/// The plugin body registered for a plugin id.
pub type ApplyFn = dyn Fn(&Context, &Value) -> BoxFuture<'static, crate::Result<()>> + Send + Sync;

/// A plugin id's schema, dependencies and apply body.
#[derive(Clone)]
pub struct PluginFactory {
    fields: Vec<FieldSpec>,
    inject: Vec<&'static str>,
    apply: Arc<ApplyFn>,
}

impl PluginFactory {
    pub fn new<F, Fut>(apply: F) -> Self
    where
        F: Fn(&Context, &Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = crate::Result<()>> + Send + 'static,
    {
        Self {
            fields: Vec::new(),
            inject: Vec::new(),
            apply: Arc::new(move |ctx, config| {
                Box::pin(apply(ctx, config)) as BoxFuture<'static, crate::Result<()>>
            }),
        }
    }

    /// Config schema applied before the plugin body runs.
    pub fn with_schema(mut self, fields: Vec<FieldSpec>) -> Self {
        self.fields = fields;
        self
    }

    /// Services that must exist before the plugin body runs.
    pub fn with_inject(mut self, inject: Vec<&'static str>) -> Self {
        self.inject = inject;
        self
    }

    pub fn fields(&self) -> &[FieldSpec] {
        &self.fields
    }

    pub fn inject(&self) -> &[&'static str] {
        &self.inject
    }
}

/// Maps the YAML `plugin:` string to a [`PluginFactory`].
#[derive(Default)]
pub struct PluginRegistry {
    factories: BTreeMap<String, PluginFactory>,
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, id: impl Into<String>, factory: PluginFactory) -> &mut Self {
        self.factories.insert(id.into(), factory);
        self
    }

    /// Register a factory, rejecting an existing id instead of silently
    /// overwriting it (swarm review R5-AP04). `register` remains as a
    /// backwards-compatible last-write-wins adapter.
    pub fn try_register(
        &mut self,
        id: impl Into<String>,
        factory: PluginFactory,
    ) -> Result<&mut Self, LoaderError> {
        let id = id.into();
        if self.factories.contains_key(&id) {
            return Err(LoaderError::DuplicatePlugin { id });
        }
        self.factories.insert(id, factory);
        Ok(self)
    }

    pub fn get(&self, id: &str) -> Option<&PluginFactory> {
        self.factories.get(id)
    }
}

// ---------------------------------------------------------------------------
// Lightweight YAML subset parser (internal).
// ---------------------------------------------------------------------------

/// Recursion budget derived from the input size. A larger document may nest
/// deeper, but the cap keeps pathological input from exhausting the stack.
#[derive(Debug, Clone, Copy)]
struct Limits {
    max_depth: usize,
}

/// Recursion budget for `!!js` expressions. The cap scales with input length
/// (`8..128`) as a simple approximation of nesting depth; exceeding it returns
/// `TooDeep` (fail-closed, never a stack overflow). A legitimate expression
/// that hits this cap should be reported with its exact input (swarm review
/// R17-PN07).
fn limits_for(input: &str) -> Limits {
    Limits {
        max_depth: (input.len() / 64 + 8).min(128),
    }
}

fn check_depth(limits: Limits, depth: usize) -> Result<(), LoaderError> {
    if depth > limits.max_depth {
        Err(LoaderError::TooDeep {
            depth,
            max: limits.max_depth,
        })
    } else {
        Ok(())
    }
}

#[derive(Debug)]
struct Line {
    indent: usize,
    text: String,
    /// Original line before comment stripping / indent trimming. Block scalar
    /// bodies use this so relative indentation and bare `#` survive (R3-IV).
    raw: String,
    number: usize,
}

#[derive(Debug, Clone)]
struct Scalar {
    raw: String,
    /// Quoted scalars keep `$name` as a literal string.
    quoted: bool,
    /// Set when the source used the `!!js` tag.
    tagged: bool,
}

#[derive(Debug, Clone)]
enum Node {
    Scalar(Scalar),
    Seq(Vec<Node>),
    Map(Vec<(String, Node)>),
}

impl Node {
    fn null() -> Self {
        Self::Scalar(Scalar {
            raw: String::new(),
            quoted: false,
            tagged: false,
        })
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Scalar(_) => "scalar",
            Self::Seq(_) => "sequence",
            Self::Map(_) => "mapping",
        }
    }

    fn into_map(self) -> Result<Vec<(String, Node)>, LoaderError> {
        match self {
            Self::Map(map) => Ok(map),
            other => Err(LoaderError::Structure(format!(
                "expected a mapping but got {}",
                other.kind()
            ))),
        }
    }

    fn into_seq(self) -> Result<Vec<Node>, LoaderError> {
        match self {
            Self::Seq(seq) => Ok(seq),
            other => Err(LoaderError::Structure(format!(
                "`entries` must be a sequence but got {}",
                other.kind()
            ))),
        }
    }
}

fn tokenize(input: &str) -> Result<Vec<Line>, LoaderError> {
    let mut lines = Vec::new();
    for (index, raw) in input.lines().enumerate() {
        let trimmed_end = strip_comment(raw).trim_end();
        if trimmed_end.trim().is_empty() {
            continue;
        }
        let indent = trimmed_end.len() - trimmed_end.trim_start().len();
        if trimmed_end[..indent].contains('\t') {
            return Err(LoaderError::Syntax {
                line: index + 1,
                message: "tabs are not valid indentation".to_string(),
            });
        }
        lines.push(Line {
            indent,
            text: trimmed_end.trim_start().to_string(),
            raw: raw.to_string(),
            number: index + 1,
        });
    }
    Ok(lines)
}

/// Remove a `#` comment that starts at line level or after whitespace,
/// ignoring `#` inside single or double quotes.
fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut previous_was_space = true;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\'' if !in_double => {
                if in_single && index + 1 < bytes.len() && bytes[index + 1] == b'\'' {
                    index += 2;
                    continue;
                }
                in_single = !in_single;
            }
            b'\\' if in_double && index + 1 < bytes.len() => {
                // Inside double quotes a backslash escapes the next byte;
                // skipping it prevents `\"` from closing the string and a
                // following `#` from being mistaken for a comment.
                index += 2;
                previous_was_space = false;
                continue;
            }
            b'"' if !in_single => in_double = !in_double,
            b'#' if !in_single && !in_double && previous_was_space => return &line[..index],
            _ => {}
        }
        previous_was_space = bytes[index].is_ascii_whitespace();
        index += 1;
    }
    line
}

/// Split `key: value` at the first colon outside quotes and flow brackets.
fn split_key_value(text: &str) -> Option<(String, &str)> {
    let bytes = text.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut depth = 0_i32;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\'' if !in_double => {
                if in_single && index + 1 < bytes.len() && bytes[index + 1] == b'\'' {
                    index += 2;
                    continue;
                }
                in_single = !in_single;
            }
            b'"' if !in_single => in_double = !in_double,
            b'[' | b'{' if !in_single && !in_double => depth = depth.saturating_add(1),
            // An unmatched closing bracket must not drive depth negative;
            // otherwise the depth==0 separator check never fires again and
            // malformed input silently becomes one token (R17-PN06).
            b']' | b'}' if !in_single && !in_double => depth = depth.saturating_sub(1),
            b':' if !in_single && !in_double && depth == 0 => {
                let rest = &bytes[index + 1..];
                if rest.is_empty() || rest[0].is_ascii_whitespace() {
                    let key = text[..index].trim();
                    if key.is_empty() {
                        return None;
                    }
                    return Some((unquote(key).0, text[index + 1..].trim()));
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// Split a flow collection on a separator, respecting quotes and nesting.
fn split_top_level(text: &str, separator: char) -> Vec<String> {
    let bytes = text.as_bytes();
    let separator = separator as u8;
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut depth = 0_i32;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\'' if !in_double => {
                if in_single && index + 1 < bytes.len() && bytes[index + 1] == b'\'' {
                    index += 2;
                    continue;
                }
                in_single = !in_single;
            }
            b'"' if !in_single => in_double = !in_double,
            b'[' | b'{' if !in_single && !in_double => depth = depth.saturating_add(1),
            // An unmatched closing bracket must not drive depth negative;
            // otherwise the depth==0 separator check never fires again and
            // malformed input silently becomes one token (R17-PN06).
            b']' | b'}' if !in_single && !in_double => depth = depth.saturating_sub(1),
            byte if byte == separator && !in_single && !in_double && depth == 0 => {
                parts.push(text[start..index].trim().to_string());
                start = index + 1;
            }
            _ => {}
        }
        index += 1;
    }
    parts.push(text[start..].trim().to_string());
    parts
}

/// Remove quotes and record whether the source was quoted.
fn unquote(text: &str) -> (String, bool) {
    let text = text.trim();
    if text.len() >= 2 && text.starts_with('\'') && text.ends_with('\'') {
        (text[1..text.len() - 1].replace("''", "'"), true)
    } else if text.len() >= 2 && text.starts_with('"') && text.ends_with('"') {
        (unescape_double(&text[1..text.len() - 1]), true)
    } else {
        (text.to_string(), false)
    }
}

fn unescape_double(inner: &str) -> String {
    let mut output = String::new();
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => output.push('\n'),
                Some('t') => output.push('\t'),
                Some('r') => output.push('\r'),
                Some('"') => output.push('"'),
                Some('\\') => output.push('\\'),
                Some(other) => {
                    output.push('\\');
                    output.push(other);
                }
                None => output.push('\\'),
            }
        } else {
            output.push(ch);
        }
    }
    output
}

fn scalar_from_text(text: &str) -> Scalar {
    let (raw, quoted) = unquote(text);
    Scalar {
        raw,
        quoted,
        tagged: false,
    }
}

fn parse_inline(raw: &str, limits: Limits, depth: usize) -> Result<Node, LoaderError> {
    check_depth(limits, depth)?;
    let mut text = raw.trim();
    let mut tagged = false;
    if let Some(rest) = text.strip_prefix("!!js") {
        tagged = true;
        text = rest.trim();
    }

    if text.starts_with('[') && text.ends_with(']') {
        let inner = &text[1..text.len() - 1];
        let mut items = Vec::new();
        for part in split_top_level(inner, ',') {
            if !part.is_empty() {
                items.push(parse_inline(&part, limits, depth + 1)?);
            }
        }
        Ok(Node::Seq(items))
    } else if text.starts_with('{') && text.ends_with('}') {
        let inner = &text[1..text.len() - 1];
        let mut map = Vec::new();
        for part in split_top_level(inner, ',') {
            if part.is_empty() {
                continue;
            }
            let (key, value) = split_key_value(&part).ok_or_else(|| {
                LoaderError::Structure(format!("invalid inline mapping entry `{part}`"))
            })?;
            map.push((key, parse_inline(value, limits, depth + 1)?));
        }
        Ok(Node::Map(map))
    } else {
        let mut scalar = scalar_from_text(text);
        scalar.tagged = tagged;
        Ok(Node::Scalar(scalar))
    }
}

fn parse_node(
    lines: &[Line],
    index: &mut usize,
    indent: usize,
    limits: Limits,
    depth: usize,
) -> Result<Node, LoaderError> {
    check_depth(limits, depth)?;
    if is_dash(&lines[*index].text) {
        parse_seq(lines, index, indent, limits, depth)
    } else {
        parse_map(lines, index, indent, limits, depth)
    }
}

fn is_dash(text: &str) -> bool {
    text == "-" || text.starts_with("- ")
}

fn parse_map(
    lines: &[Line],
    index: &mut usize,
    indent: usize,
    limits: Limits,
    depth: usize,
) -> Result<Node, LoaderError> {
    let mut map = Vec::new();
    while *index < lines.len() && lines[*index].indent == indent && !is_dash(&lines[*index].text) {
        let text = lines[*index].text.clone();
        let (key, raw_value) = split_key_value(&text).ok_or_else(|| LoaderError::Syntax {
            line: lines[*index].number,
            message: format!("expected `key: value` but got `{text}`"),
        })?;
        *index += 1;
        let value = parse_value_after_key(lines, index, indent, raw_value, limits, depth + 1)?;
        map.push((key, value));
    }
    Ok(Node::Map(map))
}

fn parse_seq(
    lines: &[Line],
    index: &mut usize,
    indent: usize,
    limits: Limits,
    depth: usize,
) -> Result<Node, LoaderError> {
    let mut items = Vec::new();
    while *index < lines.len() && lines[*index].indent == indent && is_dash(&lines[*index].text) {
        let text = lines[*index].text.clone();
        let rest = text[1..].trim_start();
        // The first mapping key starts after `- ` (the dash, its following
        // spaces), not at the dash column. Undercounting makes a nested
        // block look like a sibling and swallows `id` / `plugin` into config.
        let key_indent = indent + text.len() - rest.len();
        *index += 1;

        if rest.is_empty() {
            items.push(parse_nested_or_null(
                lines,
                index,
                indent,
                limits,
                depth + 1,
            )?);
        } else if let Some((key, raw_value)) = split_key_value(rest) {
            // A sequence item can start a mapping on the dash line itself:
            // `- id: greeter` followed by `  plugin: ...`.
            let value =
                parse_value_after_key(lines, index, key_indent, raw_value, limits, depth + 1)?;
            let mut map = vec![(key, value)];
            while *index < lines.len()
                && lines[*index].indent > indent
                && !is_dash(&lines[*index].text)
            {
                let sibling_indent = lines[*index].indent;
                let sibling = lines[*index].text.clone();
                let (key, raw_value) =
                    split_key_value(&sibling).ok_or_else(|| LoaderError::Syntax {
                        line: lines[*index].number,
                        message: format!("expected `key: value` but got `{sibling}`"),
                    })?;
                *index += 1;
                map.push((
                    key,
                    parse_value_after_key(
                        lines,
                        index,
                        sibling_indent,
                        raw_value,
                        limits,
                        depth + 1,
                    )?,
                ));
            }
            items.push(Node::Map(map));
        } else {
            items.push(parse_inline(rest, limits, depth + 1)?);
        }
    }
    Ok(Node::Seq(items))
}

fn parse_nested_or_null(
    lines: &[Line],
    index: &mut usize,
    indent: usize,
    limits: Limits,
    depth: usize,
) -> Result<Node, LoaderError> {
    if *index < lines.len() && lines[*index].indent > indent {
        let child_indent = lines[*index].indent;
        parse_node(lines, index, child_indent, limits, depth)
    } else {
        Ok(Node::null())
    }
}

fn parse_value_after_key(
    lines: &[Line],
    index: &mut usize,
    indent: usize,
    raw_value: &str,
    limits: Limits,
    depth: usize,
) -> Result<Node, LoaderError> {
    if raw_value.is_empty() {
        return parse_nested_or_null(lines, index, indent, limits, depth);
    }

    // Tagged block scalars: `!!js >-` / `!!js |-` fold the following, more
    // deeply indented lines into a single expression string.
    let (tagged, remaining) = match raw_value.strip_prefix("!!js") {
        Some(rest) => (true, rest.trim()),
        None => (false, raw_value),
    };
    if let Some(indicator) = remaining
        .strip_prefix('>')
        .or_else(|| remaining.strip_prefix('|'))
    {
        let literal = remaining.starts_with('|');
        let chomp = indicator.ends_with('-');
        let mut parts: Vec<String> = Vec::new();
        let mut next = *index + 1;
        let mut base_indent: Option<usize> = None;
        while next < lines.len() && lines[next].indent > indent {
            let line = &lines[next];
            let base = *base_indent.get_or_insert(line.indent);
            let content = line.raw.get(base..).unwrap_or("");
            parts.push(content.to_string());
            next += 1;
        }
        if parts.is_empty() {
            return Err(LoaderError::InvalidExpression {
                path: format!("line {}", lines[*index].number),
                expression: raw_value.to_string(),
                reason: "block scalar has no content lines".to_string(),
            });
        }
        *index = next;
        let text = if literal {
            parts.join("\n")
        } else {
            parts.join(" ")
        };
        let text = if chomp { text } else { format!("{text}\n") };
        return Ok(Node::Scalar(Scalar {
            raw: text,
            quoted: false,
            tagged,
        }));
    }

    parse_inline(raw_value, limits, depth)
}

/// Evaluate known DSH helper calls. Returns `Ok(None)` for other forms.
/// Numeric arithmetic helper used by `!!js`. Returns `None` for non-numeric
/// operands so a `+` in a string context can still fall through to a literal.
fn arithmetic(left: &Value, operator: &str, right: &Value) -> Option<Value> {
    let number = |value: &Value| -> Option<f64> {
        match value {
            Value::Integer(value) => Some(*value as f64),
            Value::Number(value) => Some(*value),
            _ => None,
        }
    };
    let a = number(left)?;
    let b = number(right)?;
    let result = match operator {
        "+" => a + b,
        "-" => a - b,
        "*" => a * b,
        "/" => {
            if b == 0.0 {
                return None;
            }
            a / b
        }
        _ => return None,
    };
    // Keep integer results as integers for stable comparisons.
    if result.fract() == 0.0 && result >= i64::MIN as f64 && result <= i64::MAX as f64 {
        Some(Value::Integer(result as i64))
    } else {
        Some(Value::Number(result))
    }
}

fn canonicalize_existing_ancestor(
    path: &std::path::Path,
) -> std::result::Result<std::path::PathBuf, String> {
    match std::fs::canonicalize(path) {
        Ok(resolved) => Ok(resolved),
        Err(_) => {
            let mut ancestor = path;
            let mut tail: Vec<std::ffi::OsString> = Vec::new();
            loop {
                if ancestor.exists() {
                    break;
                }
                let name = ancestor
                    .file_name()
                    .ok_or_else(|| "path has no resolvable existing ancestor".to_string())?;
                tail.push(name.to_os_string());
                ancestor = ancestor
                    .parent()
                    .ok_or_else(|| "path has no resolvable existing ancestor".to_string())?;
            }
            let mut resolved = std::fs::canonicalize(ancestor)
                .map_err(|error| format!("cannot resolve existing ancestor: {error}"))?;
            for component in tail.into_iter().rev() {
                resolved.push(component);
            }
            Ok(resolved)
        }
    }
}

fn evaluate_helper_call(
    expression: &str,
    vars: &VarTable,
    path: &str,
) -> Result<Option<Value>, LoaderError> {
    let Some(open) = expression.find('(') else {
        return Ok(None);
    };
    if !expression.ends_with(')') {
        return Ok(None);
    }
    let function = expression[..open].trim();
    let argument = expression[open + 1..expression.len() - 1].trim();
    let argument = argument
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .or_else(|| {
            argument
                .strip_prefix('\'')
                .and_then(|v| v.strip_suffix('\''))
        })
        .unwrap_or(argument);

    match function {
        "dshHomePath" => {
            let Some(home) = &vars.home_path else {
                return Err(LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: "dshHomePath requires VarTable::with_home_path".to_string(),
                });
            };
            let candidate = std::path::Path::new(argument);
            if candidate.as_os_str().is_empty()
                || candidate.is_absolute()
                || candidate.components().any(|component| {
                    matches!(
                        component,
                        std::path::Component::ParentDir
                            | std::path::Component::RootDir
                            | std::path::Component::Prefix(_)
                    )
                })
            {
                return Err(LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: "dshHomePath rejects empty, absolute, prefixed, or `..` paths"
                        .to_string(),
                });
            }
            let joined = home.join(candidate);
            let canonical_home = canonicalize_existing_ancestor(home).map_err(|reason| {
                LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: format!("dshHomePath cannot resolve configured home: {reason}"),
                }
            })?;
            let canonical_joined = canonicalize_existing_ancestor(&joined).map_err(|reason| {
                LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: format!("dshHomePath cannot resolve path: {reason}"),
                }
            })?;
            if !canonical_joined.starts_with(&canonical_home) {
                return Err(LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: "dshHomePath resolves outside the configured home".to_string(),
                });
            }
            Ok(Some(Value::String(
                canonical_joined.to_string_lossy().to_string(),
            )))
        }
        "process.cwd" => {
            let home = vars
                .home_path
                .as_ref()
                .ok_or_else(|| LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: "process.cwd requires VarTable::with_home_path".to_string(),
                })?;
            Ok(Some(Value::String(home.to_string_lossy().to_string())))
        }
        "process.execPath" => Ok(Some(Value::String("dsh".to_string()))),
        "String" => Ok(Some(Value::String(argument.to_string()))),
        "Number" => argument
            .parse::<i64>()
            .map(|value| Some(Value::Integer(value)))
            .map_err(|_| LoaderError::InvalidExpression {
                path: path.to_string(),
                expression: expression.to_string(),
                reason: format!("Number({argument:?}) is not an integer"),
            }),
        _ => Ok(None),
    }
}

/// Flatten upstream's nested `insert:` rows into a single entry list.
fn flatten_entry_nodes(node: Node, output: &mut Vec<Node>) -> Result<(), LoaderError> {
    match node {
        Node::Seq(items) => {
            for item in items {
                flatten_entry_nodes(item, output)?;
            }
            Ok(())
        }
        Node::Map(entries) => {
            let mut inserted = Vec::new();
            let mut normal = Vec::new();
            for (key, child) in entries {
                if key == "insert" {
                    inserted.push(child);
                } else {
                    normal.push((key, child));
                }
            }
            for child in inserted {
                flatten_entry_nodes(child, output)?;
            }
            if !normal.is_empty() {
                output.push(Node::Map(normal));
            }
            Ok(())
        }
        other => {
            output.push(other);
            Ok(())
        }
    }
}

fn parse_entry(
    node: Node,
    position: usize,
    vars: &VarTable,
    limits: Limits,
    warnings: &mut Vec<CompositionWarning>,
) -> Result<Entry, LoaderError> {
    let label = format!("entries[{position}]");
    let mut id = None;
    let mut plugin = None;
    let mut config = Value::object();
    let mut disabled = false;
    let mut inject = Vec::new();
    let mut seen_keys = std::collections::BTreeSet::new();

    for (key, node) in node.into_map()? {
        // Warn on repeated entry keys while keeping the established last-wins
        // behaviour (swarm review R3-IV). `plugin`/`name` are distinct keys
        // (aliases), so each is tracked independently.
        if !seen_keys.insert(key.clone()) {
            warnings.push(CompositionWarning {
                entry: label.clone(),
                key: format!("duplicate:{}", key.escape_debug()),
            });
        }
        let path = format!("{label}.{key}");
        match key.as_str() {
            "id" => id = Some(expect_scalar(&node, &path)?),
            // Upstream compositions use `name:` for the plugin package id;
            // `plugin:` is accepted as a compatible alias.
            "plugin" | "name" => plugin = Some(expect_scalar(&node, &path)?),
            "config" => {
                let value = node_to_value(&node);
                let value = if value == Value::Null {
                    Value::object()
                } else {
                    value
                };
                config = resolve_value(value, vars, &path, limits, 1)?;
            }
            "disabled" => {
                let value = resolve_value(node_to_value(&node), vars, &path, limits, 1)?;
                disabled = match value {
                    Value::Bool(flag) => flag,
                    other => {
                        return Err(LoaderError::InvalidDisabled {
                            entry: label.clone(),
                            got: other.type_name(),
                        });
                    }
                };
            }
            "inject" => {
                let Value::Array(items) = node_to_value(&node) else {
                    return Err(LoaderError::Structure(format!(
                        "{path} must be a sequence of strings"
                    )));
                };
                for item in items {
                    let Value::String(name) = item else {
                        return Err(LoaderError::Structure(format!(
                            "{path} must be a sequence of strings"
                        )));
                    };
                    // Reject invalid names at parse time, before they can be
                    // interned into the process-wide pool (R3-IV).
                    validate_inject_name(&name)?;
                    inject.push(name);
                }
            }
            other => {
                // Unknown keys are warnings, not errors: compositions may use
                // forward-compatible fields from newer DSH versions (R1-CF).
                warnings.push(CompositionWarning {
                    entry: label.clone(),
                    key: other.escape_debug().to_string(),
                });
            }
        }
    }

    if !matches!(config, Value::Object(_)) {
        return Err(LoaderError::Structure(format!(
            "{label}.config must be a mapping"
        )));
    }
    let plugin = plugin.ok_or(LoaderError::MissingPlugin { entry: label })?;
    Ok(Entry {
        id: id.unwrap_or_else(|| plugin.clone()),
        plugin,
        config,
        disabled,
        inject,
    })
}

fn expect_scalar(node: &Node, path: &str) -> Result<String, LoaderError> {
    match node {
        Node::Scalar(scalar) => Ok(scalar.raw.clone()),
        other => Err(LoaderError::Structure(format!(
            "{path} must be a scalar but got {}",
            other.kind()
        ))),
    }
}

fn node_to_value(node: &Node) -> Value {
    match node {
        Node::Scalar(scalar) => scalar_to_value(scalar),
        Node::Seq(items) => Value::Array(items.iter().map(node_to_value).collect()),
        Node::Map(entries) => Value::Object(
            entries
                .iter()
                .map(|(key, value)| (key.clone(), node_to_value(value)))
                .collect(),
        ),
    }
}

fn scalar_to_value(scalar: &Scalar) -> Value {
    if scalar.tagged {
        // `!!js` marks an expression. `$name` stays a direct reference;
        // `${name}` inside a larger string is interpolated at resolve time.
        return Value::Reference(format!("expr:{}", scalar.raw));
    }
    if let Some(name) = (!scalar.quoted)
        .then(|| reference_name(&scalar.raw))
        .flatten()
    {
        return Value::Reference(name.to_string());
    }
    match scalar.raw.as_str() {
        "true" | "True" | "TRUE" => Value::Bool(true),
        "false" | "False" | "FALSE" => Value::Bool(false),
        "null" | "Null" | "NULL" | "~" | "" => Value::Null,
        raw => {
            if let Ok(number) = raw.parse::<i64>() {
                Value::Integer(number)
            } else if let Ok(number) = raw.parse::<f64>() {
                Value::Number(number)
            } else {
                Value::String(raw.to_string())
            }
        }
    }
}

/// Evaluate a `!!js` expression. Supported forms mirror the subset of
/// `cordis-plugin-include` that composition files use: a bare `$name`,
/// `${name}` interpolation inside a larger string, JSON-like literals
/// (`true` / `false` / `null` / numbers / quoted strings), and a flow array
/// of those. Anything else stays a literal string.
fn evaluate_expression(
    expression: &str,
    vars: &VarTable,
    path: &str,
    limits: Limits,
    depth: usize,
) -> Result<Value, LoaderError> {
    check_depth(limits, depth)?;
    let expression = expression.trim();

    // Nullish coalescing `??` has lower precedence than `||` but must be
    // consumed before the single-`?` ternary check below. Only null/undefined
    // (both represented by Value::Null here) take the right-hand side.
    if let Some((left, right)) = split_once_top_level(expression, "??") {
        let left_value = evaluate_expression(left.trim(), vars, path, limits, depth + 1)?;
        if left_value == Value::Null {
            return evaluate_expression(right.trim(), vars, path, limits, depth + 1);
        }
        return Ok(left_value);
    }

    // Ternary: `condition ? when_true : when_false`. The condition is
    // evaluated first, so references and comparisons work on both sides.
    if let Some((condition, rest)) = split_top_level_once(expression, '?') {
        // `?.` is optional member access, not a ternary: let it fall through
        // to evaluate_member_access.
        if rest.starts_with('.') {
            return evaluate_member_access(expression, vars, path)
                .map(|value| value.unwrap_or(Value::Null));
        }
        let (when_true, when_false) =
            split_top_level_once(rest, ':').ok_or_else(|| LoaderError::InvalidExpression {
                path: path.to_string(),
                expression: expression.to_string(),
                reason: "ternary needs `:`".to_string(),
            })?;
        let truthy = expression_truthy(&evaluate_expression(
            condition,
            vars,
            path,
            limits,
            depth + 1,
        )?);
        let selected = if truthy { when_true } else { when_false };
        return evaluate_expression(selected.trim(), vars, path, limits, depth + 1);
    }

    // Logical OR: lowest precedence among the logical operators.
    if let Some((left, right)) = split_once_top_level(expression, "||") {
        let left_truthy = expression_truthy(&evaluate_expression(
            left.trim(),
            vars,
            path,
            limits,
            depth + 1,
        )?);
        let right_truthy = expression_truthy(&evaluate_expression(
            right.trim(),
            vars,
            path,
            limits,
            depth + 1,
        )?);
        return Ok(Value::Bool(left_truthy || right_truthy));
    }

    // Logical AND.
    if let Some((left, right)) = split_once_top_level(expression, "&&") {
        let left_truthy = expression_truthy(&evaluate_expression(
            left.trim(),
            vars,
            path,
            limits,
            depth + 1,
        )?);
        let right_truthy = expression_truthy(&evaluate_expression(
            right.trim(),
            vars,
            path,
            limits,
            depth + 1,
        )?);
        return Ok(Value::Bool(left_truthy && right_truthy));
    }

    // Arithmetic on numeric operands. Require surrounding whitespace so
    // identifiers such as `working-directory` are never split on `-`.
    for operator in ["+", "-", "*", "/"] {
        if let Some((left, right)) = split_once_top_level(expression, operator) {
            let spaced =
                left.ends_with(char::is_whitespace) && right.starts_with(char::is_whitespace);
            if !spaced {
                continue;
            }
            let left_value = evaluate_expression(left.trim(), vars, path, limits, depth + 1)?;
            let right_value = evaluate_expression(right.trim(), vars, path, limits, depth + 1)?;
            if let Some(result) = arithmetic(&left_value, operator, &right_value) {
                return Ok(result);
            }
            // JS `+` concatenates when either side is a string.
            if operator == "+"
                && (matches!(left_value, Value::String(_))
                    || matches!(right_value, Value::String(_)))
            {
                return Ok(Value::String(format!(
                    "{}{}",
                    value_to_text(&left_value),
                    value_to_text(&right_value)
                )));
            }
        }
    }

    // Comparisons: `==`, `!=`, `>=`, `<=`, `>`, `<`. Operands are evaluated
    // as expressions and compared structurally; the result is a Bool.
    for operator in ["===", "!==", "==", "!=", ">=", "<=", ">", "<"] {
        if let Some((left, right)) = split_once_top_level(expression, operator) {
            let left_value = evaluate_expression(left.trim(), vars, path, limits, depth + 1)?;
            let right_value = evaluate_expression(right.trim(), vars, path, limits, depth + 1)?;
            return Ok(Value::Bool(compare_values(
                &left_value,
                operator,
                &right_value,
            )?));
        }
    }

    // Logical NOT (prefix). Placed after comparisons so `!=` is consumed first.
    if let Some(inner) = expression.strip_prefix('!') {
        let truthy = expression_truthy(&evaluate_expression(
            inner.trim(),
            vars,
            path,
            limits,
            depth + 1,
        )?);
        return Ok(Value::Bool(!truthy));
    }

    // DSH helper calls: `dshHomePath('sessions')` resolves against the
    // VarTable's configured home path. Other helpers are left as literals.
    if let Some(result) = evaluate_helper_call(expression, vars, path)? {
        return Ok(result);
    }

    // Member access: `$name[0]` (array index) or `$name.length` / `[0].length`.
    // Applied left-to-right so chains such as `$items[1].length` work.
    if let Some(result) = evaluate_member_access(expression, vars, path)? {
        return Ok(result);
    }

    // `undefined` is a JS literal, not a variable reference.
    if expression == "undefined" {
        return Ok(Value::Null);
    }

    // Bare reference: `$name` or a plain identifier inside `!!js`.
    let bare_name = reference_name(expression).or_else(|| {
        (!expression.is_empty()
            && expression
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
            && expression
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphabetic()))
        .then_some(expression)
    });
    if let Some(name) = bare_name {
        if let Some(value) = vars.get(name) {
            return Ok(value.clone());
        }
        // `$name` must resolve; a plain identifier that is not a variable is
        // kept as a literal string (e.g. `fast`).
        if name.starts_with('$') || name.chars().all(|ch| ch.is_ascii_uppercase() || ch == '_') {
            return Err(LoaderError::UnresolvedReference {
                path: path.to_string(),
                name: name.to_string(),
            });
        }
    }

    // `${name}` interpolation: replace every occurrence with a textual form.
    // Backtick template literals: strip the ticks and interpolate ${name}.
    if expression.starts_with('`') && expression.ends_with('`') && expression.len() >= 2 {
        let inner = &expression[1..expression.len() - 1];
        return evaluate_expression(inner, vars, path, limits, depth + 1);
    }

    if expression.contains("${") {
        let mut rendered = String::new();
        let mut rest = expression;
        while let Some(start) = rest.find("${") {
            rendered.push_str(&rest[..start]);
            let after = &rest[start + 2..];
            let end = after
                .find('}')
                .ok_or_else(|| LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: "unterminated ${...}".to_string(),
                })?;
            let name = &after[..end];
            if name.contains("${") {
                return Err(LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: "nested interpolation is not supported".to_string(),
                });
            }
            let value = vars
                .get(name)
                .ok_or_else(|| LoaderError::UnresolvedReference {
                    path: path.to_string(),
                    name: name.to_string(),
                })?;
            rendered.push_str(&value_to_text(value));
            rest = &after[end + 1..];
        }
        rendered.push_str(rest);
        return Ok(Value::String(rendered));
    }

    // Literal forms.
    match expression {
        "true" => return Ok(Value::Bool(true)),
        "false" => return Ok(Value::Bool(false)),
        "null" | "" => return Ok(Value::Null),
        _ => {}
    }
    if let Ok(number) = expression.parse::<i64>() {
        return Ok(Value::Integer(number));
    }
    if let Ok(number) = expression.parse::<f64>() {
        return Ok(Value::Number(number));
    }
    // Upstream wraps JS expressions in quotes in YAML, e.g.
    // `!!js "process.env.FLAG !== '1'"`. When the quoted body contains a
    // recognizable operator or env reference, evaluate the inner expression.
    if expression.starts_with('"') && expression.ends_with('"') && expression.len() >= 2 {
        let inner = &expression[1..expression.len() - 1];
        let looks_like_expression = inner.contains("process.env")
            || inner.contains("$")
            || inner.contains("==")
            || inner.contains("!=")
            || inner.contains("&&")
            || inner.contains("||");
        if looks_like_expression {
            return evaluate_expression(inner, vars, path, limits, depth + 1);
        }
    }
    if expression.starts_with('"') && expression.ends_with('"') && expression.len() >= 2 {
        return Ok(Value::String(
            expression[1..expression.len() - 1].to_string(),
        ));
    }
    if expression.starts_with('\'') && expression.ends_with('\'') && expression.len() >= 2 {
        return Ok(Value::String(
            expression[1..expression.len() - 1].to_string(),
        ));
    }
    if expression.starts_with('[') && expression.ends_with(']') {
        let inner = &expression[1..expression.len() - 1];
        let mut items = Vec::new();
        for part in split_flow(inner) {
            items.push(evaluate_expression(
                part.trim(),
                vars,
                path,
                limits,
                depth + 1,
            )?);
        }
        return Ok(Value::Array(items));
    }
    if expression.starts_with('{') && expression.ends_with('}') {
        let inner = &expression[1..expression.len() - 1];
        let mut map = std::collections::BTreeMap::new();
        for part in split_flow(inner) {
            let (raw_key, raw_value) = split_top_level_once(part.trim(), ':').ok_or_else(|| {
                LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: format!("invalid object entry {part:?}"),
                }
            })?;
            let key = raw_key
                .trim()
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
                .or_else(|| {
                    raw_key
                        .trim()
                        .strip_prefix('\'')
                        .and_then(|v| v.strip_suffix('\''))
                })
                .unwrap_or_else(|| raw_key.trim())
                .to_string();
            map.insert(
                key,
                evaluate_expression(raw_value.trim(), vars, path, limits, depth + 1)?,
            );
        }
        return Ok(Value::Object(map));
    }
    Ok(Value::String(expression.to_string()))
}

/// Split at the first top-level occurrence of `separator`, ignoring quoted
/// strings and nested brackets. Used for ternaries and comparisons.
fn split_once_top_level<'a>(input: &'a str, separator: &str) -> Option<(&'a str, &'a str)> {
    if separator.is_empty() {
        return None;
    }
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    for (index, ch) in input.char_indices() {
        match ch {
            '"' | '\'' => {
                if quote == Some(ch) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(ch);
                }
            }
            '[' | '{' | '(' if quote.is_none() => depth += 1,
            ']' | '}' | ')' if quote.is_none() => depth = depth.saturating_sub(1),
            _ => {}
        }
        if quote.is_none() && depth == 0 && input[index..].starts_with(separator) {
            return Some((&input[..index], &input[index + separator.len()..]));
        }
    }
    None
}

fn split_top_level_once(input: &str, separator: char) -> Option<(&str, &str)> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    for (index, ch) in input.char_indices() {
        match ch {
            '"' | '\'' => {
                if quote == Some(ch) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(ch);
                }
            }
            '[' | '{' | '(' if quote.is_none() => depth += 1,
            ']' | '}' | ')' if quote.is_none() => depth = depth.saturating_sub(1),
            c if c == separator && quote.is_none() && depth == 0 => {
                return Some((&input[..index], &input[index + c.len_utf8()..]));
            }
            _ => {}
        }
    }
    None
}

fn expression_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Integer(value) => *value != 0,
        Value::Number(value) => *value != 0.0,
        Value::String(value) => !value.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::Reference(name) => !name.is_empty(),
    }
}

fn compare_values(left: &Value, operator: &str, right: &Value) -> Result<bool, LoaderError> {
    let equal = left == right;
    match operator {
        "===" | "==" => Ok(equal),
        "!==" | "!=" => Ok(!equal),
        ">" | "<" | ">=" | "<=" => {
            let ordering = match (left, right) {
                (Value::Integer(a), Value::Integer(b)) => a.cmp(b),
                (Value::Number(a), Value::Number(b)) => a
                    .partial_cmp(b)
                    .ok_or_else(|| LoaderError::Structure("non-comparable numbers".to_string()))?,
                (Value::String(a), Value::String(b)) => a.cmp(b),
                _ => {
                    return Err(LoaderError::Structure(format!(
                        "cannot compare {left:?} and {right:?}"
                    )));
                }
            };
            Ok(match operator {
                ">" => ordering.is_gt(),
                "<" => ordering.is_lt(),
                ">=" => ordering.is_ge(),
                _ => ordering.is_le(),
            })
        }
        _ => Err(LoaderError::Structure(format!(
            "unknown operator {operator}"
        ))),
    }
}

/// Evaluate `$name[0]`, `$name.length`, `$name.0` and chains thereof.
/// Returns `Ok(None)` when the expression has no member access at all.
fn evaluate_member_access(
    expression: &str,
    vars: &VarTable,
    path: &str,
) -> Result<Option<Value>, LoaderError> {
    // Split the leading identifier from the rest of the chain.
    let bytes = expression.as_bytes();
    let mut end = 0usize;
    while end < bytes.len() {
        let ch = bytes[end] as char;
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || (ch == '$' && end == 0) {
            end += 1;
        } else {
            break;
        }
    }
    if end == 0 || end == expression.len() {
        return Ok(None);
    }
    let head = &expression[..end];
    let tail = &expression[end..];
    if !tail.starts_with('[') && !tail.starts_with('.') {
        return Ok(None);
    }

    let name = head.strip_prefix('$').unwrap_or(head);
    let mut value = vars
        .get(name)
        .cloned()
        .unwrap_or(Value::String(head.to_string()));

    // DSH-style `process.env.FOO` / `env.FOO` lookups resolve against the
    // VarTable's `env.FOO` entries (populated by `VarTable::from_env`).
    if (head == "process" && (tail.starts_with(".env.") || tail.starts_with("?.env.")))
        || head == "env"
    {
        let env_name = if head == "process" {
            let marker = if tail.starts_with("?.") {
                "?.env."
            } else {
                ".env."
            };
            let rest = &tail[marker.len()..];
            // Strip a trailing `?.trim()` etc. — only the env name is needed.
            rest.split("?.").next().unwrap_or(rest)
        } else {
            &tail[1..]
        };
        let key = format!("env.{env_name}");
        let value = vars.get(&key).cloned().unwrap_or(Value::Null);
        // `process.env.X?.trim()` – apply optional trim after the env lookup.
        if value != Value::Null
            && tail.contains("?.trim()")
            && let Value::String(text) = value
        {
            return Ok(Some(Value::String(text.trim().to_string())));
        }
        return Ok(Some(value));
    }

    // Allowlisted process properties without a call (e.g. `process.execPath`).
    // Return a stable alias, not the host executable path.
    if head == "process" && tail.starts_with('.') {
        let property = &tail[1..];
        if property == "execPath" {
            return Ok(Some(Value::String("dsh".to_string())));
        }
    }

    let mut rest = tail;
    while !rest.is_empty() {
        if let Some(after_open) = rest.strip_prefix('[') {
            let close = after_open
                .find(']')
                .ok_or_else(|| LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: "unterminated [".to_string(),
                })?;
            let index_text = after_open[..close].trim();
            let index: usize = index_text
                .parse()
                .map_err(|_| LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: format!("invalid array index {index_text:?}"),
                })?;
            value = match value {
                Value::Array(items) => items.get(index).cloned().unwrap_or(Value::Null),
                Value::Object(map) => map.get(index_text).cloned().unwrap_or(Value::Null),
                _ => Value::Null,
            };
            rest = &after_open[close + 1..];
        } else if let Some(after_dot) = rest.strip_prefix("?.") {
            // Optional member access: short-circuit the whole chain on null.
            if value == Value::Null {
                return Ok(Some(Value::Null));
            }
            let mut prop_end = 0usize;
            for ch in after_dot.chars() {
                if ch.is_ascii_alphanumeric() || ch == '_' {
                    prop_end += ch.len_utf8();
                } else {
                    break;
                }
            }
            if prop_end == 0 {
                return Ok(Some(Value::Null));
            }
            let property = &after_dot[..prop_end];
            let after_prop = &after_dot[prop_end..];
            if after_prop.starts_with('(') {
                // Optional method call, e.g. `process.env.X?.trim()`.
                let close = after_prop
                    .find(')')
                    .ok_or_else(|| LoaderError::InvalidExpression {
                        path: path.to_string(),
                        expression: expression.to_string(),
                        reason: format!("unterminated {property}("),
                    })?;
                value = match (&value, property) {
                    (Value::String(text), "trim") => Value::String(text.trim().to_string()),
                    _ => Value::Null,
                };
                rest = &after_prop[close + 1..];
            } else {
                value = match (&value, property) {
                    (Value::String(text), "length") => Value::Integer(text.chars().count() as i64),
                    (Value::Array(items), "length") => Value::Integer(items.len() as i64),
                    (Value::Object(map), _) => map.get(property).cloned().unwrap_or(Value::Null),
                    _ => Value::Null,
                };
                rest = after_prop;
            }
        } else if let Some(after_dot) = rest.strip_prefix('.') {
            let mut prop_end = 0usize;
            for ch in after_dot.chars() {
                if ch.is_ascii_alphanumeric() || ch == '_' {
                    prop_end += ch.len_utf8();
                } else {
                    break;
                }
            }
            if prop_end == 0 {
                return Err(LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: "expected property after '.'".to_string(),
                });
            }
            let property = &after_dot[..prop_end];
            let after_prop = &after_dot[prop_end..];
            if after_prop.starts_with('(') {
                // A method call on the current value: .includes(x) / .startsWith(x)
                let close = after_prop
                    .find(')')
                    .ok_or_else(|| LoaderError::InvalidExpression {
                        path: path.to_string(),
                        expression: expression.to_string(),
                        reason: format!("unterminated {property}("),
                    })?;
                let arg_text = after_prop[1..close].trim();
                let arg = arg_text
                    .strip_prefix('"')
                    .and_then(|value| value.strip_suffix('"'))
                    .or_else(|| {
                        arg_text
                            .strip_prefix('\'')
                            .and_then(|v| v.strip_suffix('\''))
                    })
                    .unwrap_or(arg_text);
                value = match (&value, property) {
                    (Value::String(text), "trim") => Value::String(text.trim().to_string()),
                    (Value::String(text), "includes") => Value::Bool(text.contains(arg)),
                    (Value::String(text), "startsWith") => Value::Bool(text.starts_with(arg)),
                    (Value::String(text), "endsWith") => Value::Bool(text.ends_with(arg)),
                    (Value::Array(items), "includes") => {
                        Value::Bool(items.iter().any(|item| match item {
                            Value::String(text) => text == arg,
                            _ => false,
                        }))
                    }
                    _ => Value::Null,
                };
                rest = &after_prop[close + 1..];
            } else {
                value = match (&value, property) {
                    (Value::String(text), "length") => Value::Integer(text.chars().count() as i64),
                    (Value::Array(items), "length") => Value::Integer(items.len() as i64),
                    (Value::Object(map), _) => map.get(property).cloned().unwrap_or(Value::Null),
                    _ => Value::Null,
                };
                rest = after_prop;
            }
        } else {
            break;
        }
    }
    Ok(Some(value))
}

fn split_flow(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut quote: Option<char> = None;
    for (index, ch) in input.char_indices() {
        match ch {
            '"' | '\'' => {
                if quote == Some(ch) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(ch);
                }
            }
            '[' | '{' if quote.is_none() => depth += 1,
            ']' | '}' if quote.is_none() => depth = depth.saturating_sub(1),
            ',' if quote.is_none() && depth == 0 => {
                parts.push(&input[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    if !input[start..].trim().is_empty() {
        parts.push(&input[start..]);
    }
    parts
}

fn value_to_text(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Integer(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => value.clone(),
        Value::Reference(name) => format!("${name}"),
        Value::Array(_) | Value::Object(_) => "".to_string(),
    }
}

/// `$name` in unquoted or `!!js`-tagged scalars is a variable reference.
fn reference_name(raw: &str) -> Option<&str> {
    let name = raw.strip_prefix('$')?;
    if !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        Some(name)
    } else {
        None
    }
}

fn resolve_value(
    value: Value,
    vars: &VarTable,
    path: &str,
    limits: Limits,
    depth: usize,
) -> Result<Value, LoaderError> {
    check_depth(limits, depth)?;
    match value {
        Value::Reference(name) => {
            if let Some(expression) = name.strip_prefix("expr:") {
                return evaluate_expression(expression, vars, path, limits, depth);
            }
            vars.get(&name)
                .cloned()
                .ok_or_else(|| LoaderError::UnresolvedReference {
                    path: path.to_string(),
                    name,
                })
        }
        Value::Array(items) => {
            let mut resolved = Vec::with_capacity(items.len());
            for (index, item) in items.into_iter().enumerate() {
                resolved.push(resolve_value(
                    item,
                    vars,
                    &format!("{path}[{index}]"),
                    limits,
                    depth + 1,
                )?);
            }
            Ok(Value::Array(resolved))
        }
        Value::Object(map) => {
            let mut resolved = BTreeMap::new();
            for (key, item) in map {
                let child_path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                resolved.insert(
                    key,
                    resolve_value(item, vars, &child_path, limits, depth + 1)?,
                );
            }
            Ok(Value::Object(resolved))
        }
        other => Ok(other),
    }
}

#[cfg(test)]
mod loader_hardening_tests {
    use super::*;

    #[test]
    fn composition_state_try_load_rejects_oversized_file() {
        let dir =
            std::env::temp_dir().join(format!("cordis-loader-oversized-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("state.json");
        let oversized = " ".repeat((CompositionState::MAX_STATE_BYTES + 1) as usize);
        std::fs::write(&path, oversized).unwrap();

        let err = CompositionState::try_load(&path).unwrap_err();
        assert!(
            err.to_string().contains("limit"),
            "expected size limit error, got: {err}"
        );
        // Non-regular targets (directories and symlinks) must fail closed.
        let dir_err = CompositionState::try_load(&dir).unwrap_err();
        assert!(
            dir_err.to_string().contains("regular file"),
            "expected regular file error for directory, got: {dir_err}"
        );
        #[cfg(unix)]
        {
            let target = dir.join("real.json");
            let link = dir.join("link.json");
            std::fs::write(&target, "{}").unwrap();
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let sym_err = CompositionState::try_load(&link).unwrap_err();
            assert!(
                sym_err.to_string().contains("regular file"),
                "expected regular file error for symlink, got: {sym_err}"
            );
            let _ = std::fs::remove_file(&link);
            let _ = std::fs::remove_file(&target);
        }

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn split_once_top_level_handles_multibyte_and_empty_separator() {
        assert_eq!(
            split_once_top_level("あいう==えお", "=="),
            Some(("あいう", "えお"))
        );
        assert_eq!(split_once_top_level("あいう", "い"), Some(("あ", "う")));
        assert_eq!(split_once_top_level("abc", ""), None);
    }
}
