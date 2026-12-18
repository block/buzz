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

use super::flags::{EvaluationContext, FlagEvaluator};

/// Which evaluation context a live setting is read with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// One value for the whole process.
    Process,
    /// A value per community.
    Community,
}

/// How a startup setting turns its raw value into `T`.
pub enum Parse<T: 'static> {
    /// The default when unset; an unparseable value also falls back to it.
    Lenient(T, fn(&str) -> Option<T>),
    /// The default when unset; an unparseable value is a startup error with
    /// the parser's message.
    Strict(T, fn(&str) -> Result<T, String>),
    /// A format the generic parsers can't express: today's own function,
    /// given exactly what `std::env::var` would return.
    Custom(fn(Result<String, std::env::VarError>) -> Result<T, String>),
}

/// A setting read once at startup.
pub struct Startup<T: 'static> {
    /// Environment variable name.
    pub name: &'static str,
    /// Reference-doc group.
    pub group: &'static str,
    /// Parser.
    pub parse: Parse<T>,
    /// Whether the value is secret; the doc then shows no default.
    pub secret: bool,
    /// One-line description.
    pub doc: &'static str,
}

/// Object-safe view of a [`Startup`] setting, for the registry and doc.
pub trait StartupSetting: Send + Sync {
    /// Environment variable name.
    fn name(&self) -> &'static str;
    /// Doc row: group, default, secret, description.
    fn doc_row(&self) -> (&'static str, String, bool, &'static str);
}

impl<T: fmt::Debug + Send + Sync + 'static> StartupSetting for Startup<T> {
    fn name(&self) -> &'static str {
        self.name
    }
    fn doc_row(&self) -> (&'static str, String, bool, &'static str) {
        let default = match &self.parse {
            Parse::Lenient(default, _) | Parse::Strict(default, _) => render_debug(default),
            Parse::Custom(parse) => {
                parse(Err(std::env::VarError::NotPresent)).map_or_else(|e| e, |v| render_debug(&v))
            }
        };
        (self.group, default, self.secret, self.doc)
    }
}

fn render_debug<T: fmt::Debug>(value: &T) -> String {
    let text = format!("{value:?}");
    match text.as_str() {
        "None" | "\"\"" | "[]" | "{}" | "Err(NotPresent)" => "not set".to_string(),
        // A unit enum variant shows as the value an operator writes.
        _ if text.starts_with(|c: char| c.is_ascii_uppercase())
            && text.bytes().all(|b| b.is_ascii_alphabetic()) =>
        {
            text.to_ascii_lowercase()
        }
        _ => text
            .strip_prefix("Some(")
            .and_then(|t| t.strip_suffix(')'))
            .unwrap_or(&text)
            .trim_matches('"')
            .to_string(),
    }
}

/// Generic parsers for [`Parse::Lenient`] and [`Parse::Strict`].
pub mod parse {
    use std::str::FromStr;

    /// `FromStr` on the raw value.
    pub fn exact<T: FromStr>(raw: &str) -> Option<T> {
        raw.parse().ok()
    }
    /// `FromStr` on the trimmed value.
    pub fn trimmed<T: FromStr>(raw: &str) -> Option<T> {
        raw.trim().parse().ok()
    }
    /// A raw value above zero.
    pub fn positive<T: FromStr + PartialOrd + Default>(raw: &str) -> Option<T> {
        exact(raw).filter(|v| *v > T::default())
    }
    /// A trimmed value above zero.
    pub fn positive_trimmed<T: FromStr + PartialOrd + Default>(raw: &str) -> Option<T> {
        trimmed(raw).filter(|v| *v > T::default())
    }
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

impl<T: LiveValue> fmt::Debug for Live<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Live").field(&self.key).finish()
    }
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
                let value =
                    T::parse_env(utf8(self.env, raw)?).map_err(|e| format!("{} {e}", self.env))?;
                checked(self.env, value)
            })
            .transpose()?;
        // A legacy alias is a fallback that never fails startup: it is
        // ignored when the new name is set, and an unusable value is ignored.
        let value = match (primary, self.alias.zip(alias)) {
            (Some(a), Some((name, _))) => {
                warn.push(format!(
                    "{name} is deprecated and ignored because {} is set; remove {name}",
                    self.env
                ));
                a
            }
            (None, Some((name, raw))) => match utf8(name, raw)
                .and_then(|raw| T::parse_alias(raw).map_err(|e| format!("{name} {e}")))
                .and_then(|value| checked(name, value))
            {
                Ok(value) => {
                    warn.push(format!("{name} is deprecated; rename it to {}", self.env));
                    value
                }
                Err(error) => {
                    warn.push(format!("{error}; ignoring it"));
                    self.default
                }
            },
            (Some(a), None) => a,
            (None, None) => self.default,
        };
        Ok(Box::new(value))
    }
}

/// Every setting a component declares.
pub struct Registry {
    /// Startup-only settings.
    pub startup: &'static [&'static dyn StartupSetting],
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
            .map(|v| v.name())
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
        self.startup.iter().any(|v| v.name() == name) || self.live.iter().any(|s| s.env() == name)
    }

    /// A Markdown reference of every setting, grouped as declared.
    pub fn render_reference(&self, title: &str, intro: &str) -> String {
        self.render_reference_excluding(title, intro, &[])
    }

    /// Omit startup options specific to a nonstandard build from the operator reference.
    pub(super) fn render_reference_excluding(
        &self,
        title: &str,
        intro: &str,
        excluded: &[&str],
    ) -> String {
        let cell = |text: &str| text.replace('|', "\\|");
        let mut out = format!("# {title}\n\n{intro}\n\n## Live settings\n\n");
        out.push_str(
            "A provider value wins when it passes the setting's check, then the env \
             var, then the default.\n\n\
             | Env var | Provider key | Scope | Type | Default | Description |\n\
             | --- | --- | --- | --- | --- | --- |\n",
        );
        for setting in self.live {
            let (_, kind, default, doc) = setting.doc_row();
            let alias = setting
                .alias()
                .map(|alias| format!(" (legacy alias `{alias}`)"))
                .unwrap_or_default();
            out.push_str(&format!(
                "| `{}`{alias} | `{}` | {:?} | {kind} | `{}` | {} |\n",
                setting.env(),
                setting.key(),
                setting.scope(),
                cell(&default),
                cell(doc),
            ));
        }
        out.push_str("\n## Startup settings\n\nRead once at startup.\n");
        let mut groups: Vec<(&str, String)> = Vec::new();
        for setting in self.startup {
            if excluded.contains(&setting.name()) {
                continue;
            }
            let (group, default, secret, doc) = setting.doc_row();
            let default = if secret {
                "secret".to_string()
            } else {
                format!("`{}`", cell(&default))
            };
            let row = format!("| `{}` | {default} | {} |\n", setting.name(), cell(doc));
            match groups.iter_mut().find(|(name, _)| *name == group) {
                Some((_, rows)) => rows.push_str(&row),
                None => groups.push((group, row)),
            }
        }
        for (group, rows) in groups {
            out.push_str(&format!(
                "\n### {group}\n\n| Env var | Default | Description |\n| --- | --- | --- |\n{rows}"
            ));
        }
        if !self.retired.is_empty() {
            out.push_str("\n## Retired\n\nSetting one logs a warning.\n\n");
            for retired in self.retired {
                out.push_str(&format!("- `{}`: {}\n", retired.name, retired.note));
            }
        }
        out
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
        #[expect(
            clippy::disallowed_methods,
            reason = "the one place settings read the environment"
        )]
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
            .map(|r| {
                format!(
                    "{} is no longer read and will be ignored; {}",
                    r.name, r.note
                )
            })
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
            self.registry.declares(name),
            "{name} is read but not declared as a startup setting"
        );
        self.raw.get(name).cloned()
    }

    /// A startup setting's value; the error is a full startup message.
    ///
    /// # Panics
    /// When the setting is not in the registry.
    pub fn get<T: Clone>(&self, setting: &Startup<T>) -> Result<T, String> {
        let raw = self.var(setting.name);
        // Like `std::env::var(..).ok()`: a non-Unicode value reads as unset.
        match &setting.parse {
            Parse::Custom(parse) => parse(raw),
            Parse::Lenient(default, parse) => Ok(raw
                .ok()
                .and_then(|raw| parse(&raw))
                .unwrap_or_else(|| default.clone())),
            Parse::Strict(default, parse) => raw
                .ok()
                .map_or_else(|| Ok(default.clone()), |raw| parse(&raw)),
        }
    }

    /// Whether a declared var is set at all.
    pub fn is_set(&self, name: &str) -> bool {
        self.var_os(name).is_some()
    }

    /// A live setting's env value or default, before any provider value.
    pub fn fallback<T: LiveValue>(&self, setting: &Live<T>) -> T {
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

    /// Whether the provider has its values yet (see [`FlagEvaluator::initialized`]).
    pub fn provider_initialized(&self) -> bool {
        self.provider.initialized()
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

/// A closed set of named values. The provider serves a variant's index in
/// [`SettingEnum::VARIANTS`]; the env var takes its name.
pub trait SettingEnum: Copy + PartialEq + fmt::Debug + Send + Sync + 'static {
    /// Every variant with its name.
    const VARIANTS: &'static [(&'static str, Self)];
    /// Parse a non-name value the env var also accepts (for example an old
    /// integer encoding).
    fn parse_number(raw: &str) -> Option<Self>;
    /// Parse the legacy alias's value, which has no invalid values.
    fn parse_legacy(raw: &str) -> Self;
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
            .or_else(|| E::parse_number(raw))
            .map(Choice)
            .ok_or_else(variant_error::<E>)
    }
    fn parse_alias(raw: &str) -> Result<Self, String> {
        Ok(Choice(E::parse_legacy(raw.trim())))
    }
    fn query(
        provider: &dyn FlagEvaluator,
        key: &str,
        context: &EvaluationContext,
        fallback: Self,
    ) -> Option<Result<Self, String>> {
        let index = E::VARIANTS
            .iter()
            .position(|(_, value)| *value == fallback.0)
            .unwrap_or_default();
        let served = provider.int_value(key, context, i64::try_from(index).unwrap_or_default())?;
        Some(
            usize::try_from(served)
                .ok()
                .and_then(|index| E::VARIANTS.get(index))
                .map(|(_, value)| Choice(*value))
                .ok_or_else(|| served.to_string()),
        )
    }
    fn render(self) -> String {
        E::VARIANTS
            .iter()
            .find(|(_, value)| *value == self.0)
            .map_or_else(String::new, |(name, _)| (*name).to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::flags::{FixedValues, Value};

    static LIMIT: Live<u64> = Live {
        env: "TEST_LIMIT",
        alias: Some("TEST_LEGACY_LIMIT"),
        key: "test.limit",
        default: 60,
        scope: Scope::Process,
        check: |value| value > 0,
        group: "Test",
        doc: "A limit.",
    };
    static PORT: Startup<u16> = Startup {
        name: "TEST_PORT",
        group: "Test",
        parse: Parse::Lenient(8080, parse::trimmed),
        secret: false,
        doc: "A port.",
    };
    static REGISTRY: Registry = Registry {
        startup: &[&PORT],
        live: &[&LIMIT],
        retired: &[Retired {
            name: "TEST_OLD",
            note: "use TEST_LIMIT",
        }],
    };

    fn snapshot(pairs: &[(&str, &str)]) -> Result<EnvSnapshot, String> {
        EnvSnapshot::from_pairs(&REGISTRY, pairs.iter().copied())
    }

    fn limit(pairs: &[(&str, &str)], provider: Option<Value>) -> u64 {
        let values = FixedValues::default();
        values.set(LIMIT.key, provider);
        let settings = Settings::new(Arc::new(snapshot(pairs).unwrap()), Arc::new(values));
        settings.get(&LIMIT, &EvaluationContext::for_process())
    }

    #[test]
    fn test_resolution_order_provider_then_env_then_default() {
        assert_eq!(limit(&[], None), 60);
        assert_eq!(limit(&[("TEST_LIMIT", "5")], None), 5);
        assert_eq!(limit(&[("TEST_LIMIT", "5")], Some(Value::Int(7))), 7);
    }

    #[test]
    fn test_rejected_provider_value_falls_through_to_env() {
        assert_eq!(limit(&[("TEST_LIMIT", "5")], Some(Value::Int(0))), 5);
        assert_eq!(limit(&[("TEST_LIMIT", "5")], Some(Value::Bool(true))), 5);
    }

    #[test]
    fn test_alias_is_a_fallback_that_never_fails_startup() {
        let warnings = |pairs: &[(&str, &str)]| snapshot(pairs).unwrap().warnings().to_vec();
        assert_eq!(limit(&[("TEST_LEGACY_LIMIT", "9")], None), 9);
        assert_eq!(warnings(&[("TEST_LEGACY_LIMIT", "9")]).len(), 1);
        assert_eq!(
            warnings(&[("TEST_LIMIT", "9"), ("TEST_LEGACY_LIMIT", "9")]).len(),
            1
        );
        let conflict = [("TEST_LIMIT", "9"), ("TEST_LEGACY_LIMIT", "8")];
        assert_eq!(limit(&conflict, None), 9);
        assert!(warnings(&conflict)[0].contains("ignored because TEST_LIMIT is set"));
        assert_eq!(
            warnings(&[("TEST_LIMIT", "9"), ("TEST_LEGACY_LIMIT", "")]).len(),
            1
        );
        for bad in ["lots", "", "0"] {
            assert_eq!(limit(&[("TEST_LEGACY_LIMIT", bad)], None), 60, "{bad:?}");
            assert!(warnings(&[("TEST_LEGACY_LIMIT", bad)])[0].contains("ignoring"));
        }
        assert!(snapshot(&[("TEST_LIMIT", "0")]).is_err());
    }

    #[test]
    fn test_startup_values_never_ask_the_provider() {
        let env = snapshot(&[("TEST_PORT", " 9000 ")]).unwrap();
        assert_eq!(env.get(&PORT), Ok(9000));
        assert_eq!(
            snapshot(&[("TEST_PORT", "junk")]).unwrap().get(&PORT),
            Ok(8080)
        );
        // A startup read never reaches the provider, even through Settings.
        struct Panics;
        impl FlagEvaluator for Panics {
            fn bool_value(&self, _: &str, _: &EvaluationContext, _: bool) -> Option<bool> {
                panic!("startup read asked the provider")
            }
            fn int_value(&self, _: &str, _: &EvaluationContext, _: i64) -> Option<i64> {
                panic!("startup read asked the provider")
            }
            fn str_value(&self, _: &str, _: &EvaluationContext, _: &str) -> Option<String> {
                panic!("startup read asked the provider")
            }
        }
        let settings = Settings::new(Arc::new(env), Arc::new(Panics));
        assert_eq!(settings.snapshot().get(&PORT), Ok(9000));
    }

    #[test]
    fn test_retired_var_warns() {
        let env = snapshot(&[("TEST_OLD", "1")]).unwrap();
        assert!(env.warnings().iter().any(|w| w.contains("TEST_OLD")));
    }

    #[test]
    #[should_panic(expected = "not declared")]
    fn test_undeclared_read_panics() {
        let _ = snapshot(&[]).unwrap().var("TEST_UNDECLARED");
    }

    #[test]
    fn test_reference_lists_every_setting() {
        let doc = REGISTRY.render_reference("Test", "Intro.");
        for name in [
            "TEST_LIMIT",
            "TEST_LEGACY_LIMIT",
            "TEST_PORT",
            "TEST_OLD",
            "`8080`",
            "`60`",
        ] {
            assert!(doc.contains(name), "{name}: {doc}");
        }
    }

    #[test]
    fn test_env_bool_accepts_words_digits_and_blank() {
        for raw in ["true", "1", "on", "TRUE", " on "] {
            assert_eq!(bool::parse_env(raw), Ok(true), "{raw:?}");
        }
        for raw in ["false", "0", "off", ""] {
            assert_eq!(bool::parse_env(raw), Ok(false), "{raw:?}");
        }
        assert!(bool::parse_env("yes").is_err());
    }

    #[test]
    fn test_legacy_bool_alias_accepts_only_true_or_false() {
        assert_eq!(bool::parse_alias(" TRUE "), Ok(true));
        assert!(bool::parse_alias("1").is_err());
    }

    #[test]
    fn test_env_integer_is_trimmed_and_may_be_negative() {
        assert_eq!(i64::parse_env(" -5 "), Ok(-5));
    }

    #[test]
    fn test_search_backend_reads_names_or_numbers_from_env_and_only_numbers_from_the_provider() {
        use crate::settings::SEARCH_BACKEND_MODE;
        use buzz_search::BackendSetting;
        static BACKEND: Registry = Registry {
            startup: &[],
            live: &[&SEARCH_BACKEND_MODE],
            retired: &[],
        };
        let mode = |pairs: &[(&str, &str)], provider: Option<Value>| {
            let values = FixedValues::default();
            values.set(SEARCH_BACKEND_MODE.key, provider);
            let snapshot = EnvSnapshot::from_pairs(&BACKEND, pairs.iter().copied()).unwrap();
            Settings::new(Arc::new(snapshot), Arc::new(values))
                .get(&SEARCH_BACKEND_MODE, &EvaluationContext::for_process())
                .0
        };
        assert_eq!(
            mode(&[("BUZZ_SEARCH_BACKEND", "1")], None),
            BackendSetting::Shadow
        );
        assert_eq!(
            mode(
                &[("BUZZ_FEATURE_FLAG_BUZZ_RELAY_SEARCH_BACKEND", "7")],
                None
            ),
            BackendSetting::Postgres
        );
        assert_eq!(
            mode(&[("BUZZ_SEARCH_BACKEND", "postgres")], Some(Value::Int(1))),
            BackendSetting::Shadow
        );
        assert_eq!(
            mode(&[("BUZZ_SEARCH_BACKEND", "shadow")], Some(Value::Int(7))),
            BackendSetting::Shadow
        );
        assert_eq!(
            mode(
                &[("BUZZ_SEARCH_BACKEND", "shadow")],
                Some(Value::Str("opensearch".into()))
            ),
            BackendSetting::Shadow
        );
    }
}
