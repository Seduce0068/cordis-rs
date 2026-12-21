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

mod expression;
mod parser;

use parser::parse_composition;
#[cfg(test)]
mod loader_hardening_tests;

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
        let (entries, warnings) = parse_composition(yaml, vars)?;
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
