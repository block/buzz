//! Declared settings: one registry of every env var a component reads, an
//! immutable snapshot of their values taken once at startup, and live
//! settings a flag provider may override per evaluation.
//!
//! Startup settings are declared for the registry and its reference doc; the
//! component parses their raw values from [`EnvSnapshot`] with its own
//! parsers. Live settings are typed: the snapshot parses and checks their env
//! value (or legacy alias) at load, and [`Settings::get`] layers the provider
//! on top.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::fmt;
use std::sync::{Arc, Mutex};

use crate::{EvaluationContext, FlagEvaluator};

/// Which evaluation context a live setting is read with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// One value for the whole process.
    Process,
    /// A value per community.
    Community,
}

/// A startup-only env var: read once, parsed by its owner.
#[derive(Clone, Copy, Debug)]
pub struct Var {
    /// Environment variable name.
    pub name: &'static str,
    /// Reference-doc group.
    pub group: &'static str,
    /// Accepted values, for the doc.
    pub kind: &'static str,
    /// Default, for the doc; empty when unset means "not set".
    pub default: &'static str,
    /// Whether the value is secret; the doc then shows no default.
    pub secret: bool,
    /// One-line description.
    pub doc: &'static str,
}

/// An env var that is no longer read; setting it logs a warning.
#[derive(Clone, Copy, Debug)]
pub struct Retired {
    /// Environment variable name.
    pub name: &'static str,
    /// What replaced it, for the warning and the doc.
    pub note: &'static str,
}

/// A value type a provider can serve.
pub trait LiveValue: Copy + PartialEq + fmt::Debug + Send + Sync + 'static {
    /// Type and accepted values, for the doc.
    const KIND: &'static str;
    /// Parse the primary env var; the error completes "`NAME` {error}".
    fn parse_env(raw: &str) -> Result<Self, String>;
    /// Parse the legacy `BUZZ_FEATURE_FLAG_*` alias.
    fn parse_alias(raw: &str) -> Result<Self, String>;
    /// Ask the provider: `None` when it has no value, `Err` with the served
    /// value when it is not a valid `Self`.
    fn query(
        provider: &dyn FlagEvaluator,
        key: &str,
        context: &EvaluationContext,
        fallback: Self,
    ) -> Option<Result<Self, String>>;
    /// Render a value for the doc.
    fn render(self) -> String;
}

/// A setting a provider may override at runtime.
pub struct Live<T: LiveValue> {
    /// Environment variable name.
    pub env: &'static str,
    /// Legacy `BUZZ_FEATURE_FLAG_*` name still accepted.
    pub alias: Option<&'static str>,
    /// Provider flag key.
    pub key: &'static str,
    /// Value when neither env var nor provider sets one.
    pub default: T,
    /// Evaluation context it is read with.
    pub scope: Scope,
    /// Values outside this check are rejected from every source.
    pub check: fn(T) -> bool,
    /// Reference-doc group.
    pub group: &'static str,
    /// One-line description.
    pub doc: &'static str,
}

/// Accepts every value.
pub fn any<T>(_: T) -> bool {
    true
}

/// Object-safe view of a [`Live`] setting, for the registry.
pub trait LiveSetting: Send + Sync {
    /// Environment variable name.
    fn env(&self) -> &'static str;
    /// Legacy alias, if any.
    fn alias(&self) -> Option<&'static str>;
    /// Provider flag key.
    fn key(&self) -> &'static str;
    /// Evaluation scope.
    fn scope(&self) -> Scope;
    /// Doc row: group, kind, default, description.
    fn doc_row(&self) -> (&'static str, &'static str, String, &'static str);
    /// Resolve the env fallback from raw values.
    fn resolve(
        &self,
        env: Option<&OsString>,
        alias: Option<&OsString>,
        warn: &mut Vec<String>,
    ) -> Result<Box<dyn Any + Send + Sync>, String>;
}

fn utf8<'a>(name: &str, raw: &'a OsString) -> Result<&'a str, String> {
    raw.to_str()
        .ok_or_else(|| format!("{name} must be valid Unicode"))
}

impl<T: LiveValue> LiveSetting for Live<T> {
    fn env(&self) -> &'static str {
        self.env
    }
    fn alias(&self) -> Option<&'static str> {
        self.alias
    }
    fn key(&self) -> &'static str {
        self.key
    }
    fn scope(&self) -> Scope {
        self.scope
    }
    fn doc_row(&self) -> (&'static str, &'static str, String, &'static str) {
        (self.group, T::KIND, self.default.render(), self.doc)
    }
    fn resolve(
        &self,
        env: Option<&OsString>,
        alias: Option<&OsString>,
        warn: &mut Vec<String>,
    ) -> Result<Box<dyn Any + Send + Sync>, String> {
        let checked = |name: &str, value: T| {
            if (self.check)(value) {
                Ok(value)
            } else {
                Err(format!("{name} is out of range: {}", value.render()))
            }
        };
        let primary = env
            .map(|raw| {
                let value = T::parse_env(utf8(self.env, raw)?)
                    .map_err(|e| format!("{} {e}", self.env))?;
                checked(self.env, value)
            })
            .transpose()?;
        let legacy = match (self.alias, alias) {
            (Some(name), Some(raw)) => {
                let value =
                    T::parse_alias(utf8(name, raw)?).map_err(|e| format!("{name} {e}"))?;
                Some((name, checked(name, value)?))
            }
            _ => None,
        };
        let value = match (primary, legacy) {
            (Some(a), Some((name, b))) if a != b => {
                return Err(format!(
                    "{} and {name} are both set and disagree; remove {name}",
                    self.env
                ))
            }
            (Some(a), Some((name, _))) => {
                warn.push(format!("{name} is deprecated and duplicates {}; remove it", self.env));
                a
            }
            (None, Some((name, b))) => {
                warn.push(format!("{name} is deprecated; rename it to {}", self.env));
                b
            }
            (Some(a), None) => a,
            (None, None) => self.default,
        };
        Ok(Box::new(value))
    }
}

/// Every setting a component declares.
pub struct Registry {
    /// Startup-only vars.
    pub startup: &'static [Var],
    /// Live settings.
    pub live: &'static [&'static dyn LiveSetting],
    /// Vars no longer read.
    pub retired: &'static [Retired],
}

impl Registry {
    /// Every env name the registry reads: startup vars, live vars and their
    /// aliases, and retired vars.
    pub fn env_names(&self) -> BTreeSet<&'static str> {
        self.startup
            .iter()
            .map(|v| v.name)
            .chain(
                self.live
                    .iter()
                    .flat_map(|s| std::iter::once(s.env()).chain(s.alias())),
            )
            .chain(self.retired.iter().map(|r| r.name))
            .collect()
    }

    /// Whether `name` is declared as a startup var or a live env var.
    pub fn declares(&self, name: &str) -> bool {
        self.startup.iter().any(|v| v.name == name) || self.live.iter().any(|s| s.env() == name)
    }

    /// The live setting with `env` name, if any.
    pub fn live_setting(&self, env: &str) -> Option<&'static dyn LiveSetting> {
        self.live.iter().copied().find(|s| s.env() == env)
    }
}

/// Immutable values of every declared env var, read once at startup.
pub struct EnvSnapshot {
    registry: &'static Registry,
    raw: BTreeMap<&'static str, OsString>,
    live: HashMap<&'static str, Box<dyn Any + Send + Sync>>,
    warnings: Vec<String>,
}

impl fmt::Debug for EnvSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnvSnapshot")
            .field("set", &self.raw.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl EnvSnapshot {
    /// Read every declared var from the process environment.
    pub fn load(registry: &'static Registry) -> Result<Self, String> {
        #[allow(clippy::disallowed_methods)] // the one place settings read the environment
        Self::from_lookup(registry, |name| std::env::var_os(name))
    }

    /// Build from explicit pairs; undeclared names are ignored.
    pub fn from_pairs<'a>(
        registry: &'static Registry,
        pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<Self, String> {
        let pairs: HashMap<&str, &str> = pairs.into_iter().collect();
        Self::from_lookup(registry, |name| pairs.get(name).map(OsString::from))
    }

    fn from_lookup(
        registry: &'static Registry,
        lookup: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Self, String> {
        let raw: BTreeMap<_, _> = registry
            .env_names()
            .into_iter()
            .filter_map(|name| lookup(name).map(|value| (name, value)))
            .collect();
        let mut warnings: Vec<String> = registry
            .retired
            .iter()
            .filter(|r| raw.contains_key(r.name))
            .map(|r| format!("{} is no longer read and will be ignored; {}", r.name, r.note))
            .collect();
        let mut live = HashMap::new();
        for setting in registry.live {
            let alias = setting.alias().and_then(|name| raw.get(name));
            let value = setting.resolve(raw.get(setting.env()), alias, &mut warnings)?;
            live.insert(setting.env(), value);
        }
        Ok(Self {
            registry,
            raw,
            live,
            warnings,
        })
    }

    /// Deprecation and retirement warnings found at load, to log once.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// A startup var's value, with `std::env::var`'s contract.
    ///
    /// # Panics
    /// When `name` is not a declared startup var: every read goes through the
    /// registry.
    pub fn var(&self, name: &str) -> Result<String, std::env::VarError> {
        match self.var_os(name) {
            None => Err(std::env::VarError::NotPresent),
            Some(value) => value.into_string().map_err(std::env::VarError::NotUnicode),
        }
    }

    /// A startup var's raw value, with `std::env::var_os`'s contract.
    ///
    /// # Panics
    /// When `name` is not declared.
    pub fn var_os(&self, name: &str) -> Option<OsString> {
        assert!(
            self.registry.startup.iter().any(|v| v.name == name),
            "{name} is read but not declared as a startup setting"
        );
        self.raw.get(name).cloned()
    }

    fn fallback<T: LiveValue>(&self, setting: &Live<T>) -> T {
        *self
            .live
            .get(setting.env)
            .and_then(|value| value.downcast_ref::<T>())
            .unwrap_or_else(|| panic!("{} is not a declared live setting", setting.env))
    }
}

/// Live values: the provider's when valid, else the env value or default.
pub struct Settings {
    snapshot: Arc<EnvSnapshot>,
    provider: Arc<dyn FlagEvaluator>,
    rejected: Mutex<BTreeSet<&'static str>>,
}

impl fmt::Debug for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Settings").finish_non_exhaustive()
    }
}

impl Settings {
    /// Layer `provider` over the snapshot's env values.
    pub fn new(snapshot: Arc<EnvSnapshot>, provider: Arc<dyn FlagEvaluator>) -> Self {
        Self {
            snapshot,
            provider,
            rejected: Mutex::new(BTreeSet::new()),
        }
    }

    /// The snapshot these settings fall back to.
    pub fn snapshot(&self) -> &EnvSnapshot {
        &self.snapshot
    }

    /// The setting's value for `context`.
    pub fn get<T: LiveValue>(&self, setting: &Live<T>, context: &EvaluationContext) -> T {
        debug_assert_eq!(
            setting.scope == Scope::Process,
            context.community().is_none(),
            "{} read with the wrong scope",
            setting.key
        );
        let fallback = self.snapshot.fallback(setting);
        let served = match T::query(&*self.provider, setting.key, context, fallback) {
            None => return fallback,
            Some(Ok(value)) if (setting.check)(value) => return value,
            Some(Ok(value)) => value.render(),
            Some(Err(raw)) => raw,
        };
        metrics::counter!("buzz_setting_rejected_total", "key" => setting.key).increment(1);
        let first = self
            .rejected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(setting.key);
        if first {
            tracing::warn!(
                key = setting.key,
                value = %served,
                "provider value rejected; using the env value or default"
            );
        }
        fallback
    }
}

const BOOL_ERROR: &str = "must be true or false";

impl LiveValue for bool {
    const KIND: &'static str = "bool";
    fn parse_env(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "on" => Ok(true),
            "false" | "0" | "off" | "" => Ok(false),
            _ => Err(BOOL_ERROR.into()),
        }
    }
    fn parse_alias(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        if raw.eq_ignore_ascii_case("true") {
            Ok(true)
        } else if raw.eq_ignore_ascii_case("false") {
            Ok(false)
        } else {
            Err(BOOL_ERROR.into())
        }
    }
    fn query(
        provider: &dyn FlagEvaluator,
        key: &str,
        context: &EvaluationContext,
        fallback: Self,
    ) -> Option<Result<Self, String>> {
        provider.bool_value(key, context, fallback).map(Ok)
    }
    fn render(self) -> String {
        self.to_string()
    }
}

impl LiveValue for i64 {
    const KIND: &'static str = "integer";
    fn parse_env(raw: &str) -> Result<Self, String> {
        raw.trim()
            .parse()
            .map_err(|_| "must be an integer".to_string())
    }
    fn parse_alias(raw: &str) -> Result<Self, String> {
        Self::parse_env(raw)
    }
    fn query(
        provider: &dyn FlagEvaluator,
        key: &str,
        context: &EvaluationContext,
        fallback: Self,
    ) -> Option<Result<Self, String>> {
        provider.int_value(key, context, fallback).map(Ok)
    }
    fn render(self) -> String {
        self.to_string()
    }
}

impl LiveValue for u64 {
    const KIND: &'static str = "positive integer";
    fn parse_env(raw: &str) -> Result<Self, String> {
        raw.parse::<u64>()
            .ok()
            .filter(|value| *value > 0)
            .ok_or_else(|| "must be a positive integer".to_string())
    }
    fn parse_alias(raw: &str) -> Result<Self, String> {
        Self::parse_env(raw.trim())
    }
    fn query(
        provider: &dyn FlagEvaluator,
        key: &str,
        context: &EvaluationContext,
        fallback: Self,
    ) -> Option<Result<Self, String>> {
        let fallback = i64::try_from(fallback).unwrap_or(i64::MAX);
        provider
            .int_value(key, context, fallback)
            .map(|value| u64::try_from(value).map_err(|_| value.to_string()))
    }
    fn render(self) -> String {
        self.to_string()
    }
}

/// A closed set of named values, served by the provider as strings.
pub trait SettingEnum: Copy + PartialEq + fmt::Debug + Send + Sync + 'static {
    /// Every variant with its name.
    const VARIANTS: &'static [(&'static str, Self)];
    /// Parse a legacy value that is not a variant name (for example an old
    /// integer encoding).
    fn parse_legacy(raw: &str) -> Option<Self>;
}

fn variant<E: SettingEnum>(raw: &str) -> Option<E> {
    E::VARIANTS
        .iter()
        .find(|(name, _)| *name == raw)
        .map(|(_, value)| *value)
}

fn variant_error<E: SettingEnum>() -> String {
    let names: Vec<_> = E::VARIANTS.iter().map(|(name, _)| *name).collect();
    format!("must be one of {}", names.join(", "))
}

/// Wraps a [`SettingEnum`] so it can be live.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Choice<E>(pub E);

impl<E: SettingEnum> LiveValue for Choice<E> {
    const KIND: &'static str = "enum";
    fn parse_env(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        variant(raw)
            .or_else(|| E::parse_legacy(raw))
            .map(Choice)
            .ok_or_else(variant_error::<E>)
    }
    fn parse_alias(raw: &str) -> Result<Self, String> {
        E::parse_legacy(raw.trim())
            .map(Choice)
            .ok_or_else(variant_error::<E>)
    }
    fn query(
        provider: &dyn FlagEvaluator,
        key: &str,
        context: &EvaluationContext,
        fallback: Self,
    ) -> Option<Result<Self, String>> {
        let value = provider.str_value(key, context, &fallback.render())?;
        Some(variant(&value).map(Choice).ok_or(value))
    }
    fn render(self) -> String {
        E::VARIANTS
            .iter()
            .find(|(_, value)| *value == self.0)
            .map_or_else(String::new, |(name, _)| (*name).to_string())
    }
}
