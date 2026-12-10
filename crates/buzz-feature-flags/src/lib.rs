#![deny(unsafe_code)]
#![warn(missing_docs)]
//! Declared settings and the flag providers that can override them, for Buzz
//! server components.

// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

use buzz_core::{CommunityId, PublicKey};

pub mod settings;
pub use settings::{
    Choice, EnvSnapshot, Live, LiveValue, Parse, Registry, Retired, Scope, SettingEnum, Settings,
    Startup, StartupSetting,
};

#[cfg(feature = "launchdarkly")]
/// LaunchDarkly-backed evaluator adapter.
pub mod launchdarkly;

/// Stable targeting context: one Buzz community and an optional actor, or the
/// relay process itself.
///
/// Community contexts are the norm, because the same Nostr identity can
/// participate in multiple isolated Buzz communities. Community-only contexts
/// support background and system evaluations that have no actor. The process
/// context is for settings that belong to the relay process rather than to any
/// community, such as concurrency caps shared by every community it serves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvaluationContext {
    community: Option<CommunityId>,
    actor_pubkey: Option<PublicKey>,
}

impl EvaluationContext {
    /// Construct the context for process-wide settings: no community, no actor.
    pub const fn for_process() -> Self {
        Self {
            community: None,
            actor_pubkey: None,
        }
    }

    /// Construct a community-only evaluation context.
    pub const fn for_community(community: CommunityId) -> Self {
        Self {
            community: Some(community),
            actor_pubkey: None,
        }
    }

    /// Construct an evaluation context for an actor within one community.
    pub const fn for_actor(community: CommunityId, actor_pubkey: PublicKey) -> Self {
        Self {
            community: Some(community),
            actor_pubkey: Some(actor_pubkey),
        }
    }

    /// Community that owns this evaluation; `None` for the process context.
    pub const fn community(&self) -> Option<CommunityId> {
        self.community
    }

    /// Optional stable actor key for actor-targeted evaluation.
    pub const fn actor_pubkey(&self) -> Option<&PublicKey> {
        self.actor_pubkey.as_ref()
    }
}

/// Serves flag values from a provider.
///
/// Each method returns `None` when the provider has no value for `key`: the
/// flag is missing, has the wrong type, or the provider is not ready. The
/// caller then uses `fallback`, which is passed only so the provider can
/// report the value really served.
pub trait FlagEvaluator: Send + Sync {
    /// A boolean flag's value.
    fn bool_value(&self, key: &str, context: &EvaluationContext, fallback: bool) -> Option<bool>;

    /// An integer flag's value.
    fn int_value(&self, key: &str, context: &EvaluationContext, fallback: i64) -> Option<i64>;

    /// A string flag's value.
    fn str_value(&self, key: &str, context: &EvaluationContext, fallback: &str) -> Option<String>;

    /// Whether the provider has its flag values yet. A provider that fetches
    /// them remotely returns `false` until its first data arrives, and
    /// meanwhile answers nothing, so a consumer that must not act on a
    /// default before the operator's value is known can wait for `true`.
    /// Providers that hold their values from construction keep this default.
    fn initialized(&self) -> bool {
        true
    }
}

/// A provider value, for [`FixedValues`].
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// A boolean.
    Bool(bool),
    /// An integer.
    Int(i64),
    /// A string.
    Str(String),
}

/// A provider serving values set by key, changeable while in use (tests and
/// embedding). A key holding a value of another type serves nothing for the
/// asked type, like a mistyped LaunchDarkly flag.
#[derive(Debug, Default)]
pub struct FixedValues(std::sync::Mutex<std::collections::HashMap<String, Value>>);

impl FixedValues {
    /// Serve `value` for `key`, or nothing when `None`.
    pub fn set(&self, key: &str, value: Option<Value>) {
        let mut values = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match value {
            Some(value) => values.insert(key.to_string(), value),
            None => values.remove(key),
        };
    }

    /// A provider serving these values.
    pub fn of(pairs: impl IntoIterator<Item = (&'static str, Value)>) -> Self {
        let values = Self::default();
        for (key, value) in pairs {
            values.set(key, Some(value));
        }
        values
    }

    fn get(&self, key: &str) -> Option<Value> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned()
    }
}

impl FlagEvaluator for FixedValues {
    fn bool_value(&self, key: &str, _: &EvaluationContext, _: bool) -> Option<bool> {
        match self.get(key)? {
            Value::Bool(value) => Some(value),
            _ => None,
        }
    }

    fn int_value(&self, key: &str, _: &EvaluationContext, _: i64) -> Option<i64> {
        match self.get(key)? {
            Value::Int(value) => Some(value),
            _ => None,
        }
    }

    fn str_value(&self, key: &str, _: &EvaluationContext, _: &str) -> Option<String> {
        match self.get(key)? {
            Value::Str(value) => Some(value),
            _ => None,
        }
    }
}

/// Evaluator with no values, for relays without a flag provider.
#[derive(Debug, Default, Clone, Copy)]
pub struct StaticEvaluator;

impl FlagEvaluator for StaticEvaluator {
    fn bool_value(&self, _: &str, _: &EvaluationContext, _: bool) -> Option<bool> {
        None
    }

    fn int_value(&self, _: &str, _: &EvaluationContext, _: i64) -> Option<i64> {
        None
    }

    fn str_value(&self, _: &str, _: &EvaluationContext, _: &str) -> Option<String> {
        None
    }
}
