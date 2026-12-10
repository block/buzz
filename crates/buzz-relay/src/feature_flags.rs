//! The relay's live settings and their flag provider, chosen once at startup.
//!
//! `BUZZ_FEATURE_FLAGS_PROVIDER` selects exactly one provider for the life of
//! the process (see `crates/buzz-feature-flags/README.md`):
//!
//! | Value | Provider |
//! |-------|----------|
//! | unset, `static` | none: every live setting uses its env value or default |
//! | `environment` | deprecated, same as `static` |
//! | `launchdarkly` | LaunchDarkly, keyed by `BUZZ_LAUNCHDARKLY_SDK_KEY`, optionally through the Relay Proxy at `BUZZ_LAUNCHDARKLY_RELAY_PROXY_URL` |
//!
//! Local configuration errors (an unknown provider, a missing SDK key, a
//! malformed proxy URL) fail startup. LaunchDarkly itself being unreachable
//! does not: the relay starts on env values and defaults, and the SDK keeps
//! connecting in the background, because no safety invariant may depend on
//! remote flag availability. After LaunchDarkly first delivers data, a lost
//! connection leaves its last-known values in force until it reconnects.

use std::sync::Arc;
use std::time::Duration;

use buzz_core::CommunityId;
use buzz_feature_flags::launchdarkly::{LaunchDarklyEvaluator, LaunchDarklyRuntimeConfig};
use buzz_feature_flags::{
    EnvSnapshot, EvaluationContext, FlagEvaluator, Live, LiveValue, Settings, Startup,
    StaticEvaluator,
};
#[cfg(test)]
use buzz_feature_flags::{FixedValues, Value};
use tracing::{info, warn};

use crate::settings::{self as declared, RELAY_SETTINGS};

/// How long startup waits for LaunchDarkly's first flag data before serving
/// on env values and defaults.
const LAUNCHDARKLY_START_WAIT: Duration = Duration::from_secs(3);

/// How long shutdown waits for LaunchDarkly's final analytics flush. The flush
/// has no deadline of its own, and an unreachable events endpoint must not
/// spend the pod's termination grace.
const LAUNCHDARKLY_CLOSE_WAIT: Duration = Duration::from_secs(2);

/// The provider selected by `BUZZ_FEATURE_FLAGS_PROVIDER`.
#[derive(Debug)]
enum Provider {
    Static,
    LaunchDarkly(LaunchDarklyRuntimeConfig),
}

fn provider_from(env: &EnvSnapshot) -> anyhow::Result<Provider> {
    let get = |setting| env.get(setting).map_err(anyhow::Error::msg);
    match get(&declared::FEATURE_FLAGS_PROVIDER)?.as_deref() {
        None | Some("static") => Ok(Provider::Static),
        Some("environment") => {
            warn!(
                "BUZZ_FEATURE_FLAGS_PROVIDER=environment is deprecated and now means static: \
                 live settings read their own env vars; remove it"
            );
            Ok(Provider::Static)
        }
        Some("launchdarkly") => {
            let sdk_key = get(&declared::LAUNCHDARKLY_SDK_KEY)?.ok_or_else(|| {
                anyhow::anyhow!(
                    "BUZZ_FEATURE_FLAGS_PROVIDER=launchdarkly requires BUZZ_LAUNCHDARKLY_SDK_KEY"
                )
            })?;
            let mut config = LaunchDarklyRuntimeConfig::new(sdk_key.into_owned());
            if let Some(endpoint) = get(&declared::LAUNCHDARKLY_RELAY_PROXY_URL)? {
                config = config.with_relay_proxy_endpoint(endpoint.into_owned());
            }
            Ok(Provider::LaunchDarkly(config))
        }
        Some(other) => anyhow::bail!(
            "BUZZ_FEATURE_FLAGS_PROVIDER={other:?} is not a feature flag provider; \
             use static or launchdarkly"
        ),
    }
}

/// The process's live settings, plus the concrete handle their provider
/// needs for diagnostics and shutdown.
pub struct FeatureFlags {
    settings: Settings,
    provider: &'static str,
    launchdarkly: Option<Arc<LaunchDarklyEvaluator>>,
}

impl FeatureFlags {
    /// Build the provider the snapshot selects. Fails only on local
    /// configuration errors; see the module docs.
    pub async fn from_snapshot(env: Arc<EnvSnapshot>) -> anyhow::Result<Self> {
        let provider = provider_from(&env)?;
        let flags = Self::build(env, provider, LAUNCHDARKLY_START_WAIT).await?;
        info!(provider = flags.provider, "feature flag provider selected");
        Ok(flags)
    }

    async fn build(
        env: Arc<EnvSnapshot>,
        provider: Provider,
        start_wait: Duration,
    ) -> anyhow::Result<Self> {
        Ok(match provider {
            Provider::Static => Self::new(env, "static", Arc::new(StaticEvaluator)),
            Provider::LaunchDarkly(config) => {
                let owner = Arc::new(
                    LaunchDarklyEvaluator::from_runtime_config(config)
                        .map_err(|e| anyhow::anyhow!("LaunchDarkly configuration: {e}"))?,
                );
                if let Err(error) = owner.start_with_default_executor_and_wait(start_wait).await {
                    warn!(
                        %error,
                        "LaunchDarkly has not delivered flags; serving env values and defaults until it does"
                    );
                }
                Self {
                    settings: Settings::new(env, owner.clone()),
                    provider: "launchdarkly",
                    launchdarkly: Some(owner),
                }
            }
        })
    }

    fn new(
        env: Arc<EnvSnapshot>,
        provider: &'static str,
        evaluator: Arc<dyn FlagEvaluator>,
    ) -> Self {
        Self {
            settings: Settings::new(env, evaluator),
            provider,
            launchdarkly: None,
        }
    }

    /// Settings backed by `evaluator` over an empty environment (tests,
    /// embedding).
    pub fn from_evaluator(provider: &'static str, evaluator: Arc<dyn FlagEvaluator>) -> Self {
        Self::with_env(provider, evaluator, [])
    }

    /// Settings backed by `evaluator` over these env pairs (tests).
    pub fn with_env<'a>(
        provider: &'static str,
        evaluator: Arc<dyn FlagEvaluator>,
        pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Self {
        let env = EnvSnapshot::from_pairs(&RELAY_SETTINGS, pairs).expect("test env must load");
        Self::new(Arc::new(env), provider, evaluator)
    }

    /// The live settings every consumer shares.
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// A startup setting whose parser never fails, such as a process setting.
    pub fn startup<T: Clone>(&self, setting: &Startup<T>) -> T {
        self.settings
            .snapshot()
            .get(setting)
            .unwrap_or_else(|error| unreachable!("{} always parses: {error}", setting.name))
    }

    /// A community-scoped live setting's value for `community`.
    pub fn for_community<T: LiveValue>(&self, setting: &Live<T>, community: CommunityId) -> T {
        self.settings
            .get(setting, &EvaluationContext::for_community(community))
    }

    /// A live setting's deployment-wide value: its env value or default,
    /// before any per-community provider value.
    pub fn deployment_default<T: LiveValue>(&self, setting: &Live<T>) -> T {
        self.settings.snapshot().fallback(setting)
    }

    /// Flags serving exactly `values`, over an empty environment.
    #[cfg(test)]
    pub fn fixed(values: impl IntoIterator<Item = (&'static str, Value)>) -> Self {
        Self::from_evaluator("test", Arc::new(FixedValues::of(values)))
    }

    /// Publish whether the provider has initialized
    /// (`buzz_feature_flags_ready`). It does not track the connection
    /// afterwards: an initialized LaunchDarkly client keeps serving its
    /// last-known values through an outage.
    pub fn report(&self) {
        let ready = self
            .launchdarkly
            .as_ref()
            .is_none_or(|launchdarkly| launchdarkly.initialized());
        metrics::gauge!("buzz_feature_flags_ready", "provider" => self.provider).set(if ready {
            1.0
        } else {
            0.0
        });
    }

    /// Stop the provider's background work, waiting at most
    /// [`LAUNCHDARKLY_CLOSE_WAIT`].
    pub async fn close(&self) {
        self.close_within(LAUNCHDARKLY_CLOSE_WAIT).await;
    }

    /// LaunchDarkly's close blocks while it flushes analytics, so it runs on
    /// its own detached thread: past `wait`, shutdown moves on and process
    /// exit ends the flush. (The blocking pool would not do: the runtime
    /// waits for its tasks when it drops.)
    async fn close_within(&self, wait: Duration) {
        let Some(launchdarkly) = self.launchdarkly.clone() else {
            return;
        };
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        let spawned = std::thread::Builder::new()
            .name("launchdarkly-close".into())
            .spawn(move || {
                launchdarkly.close();
                let _ = closed_tx.send(());
            });
        if let Err(error) = spawned {
            warn!(%error, "LaunchDarkly shutdown failed");
            return;
        }
        match tokio::time::timeout(wait, closed_rx).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => warn!("LaunchDarkly shutdown failed"),
            Err(_) => warn!(
                ?wait,
                "LaunchDarkly did not finish its final flush; shutting down without it"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROVIDER_ENV: &str = "BUZZ_FEATURE_FLAGS_PROVIDER";
    const SDK_KEY_ENV: &str = "BUZZ_LAUNCHDARKLY_SDK_KEY";
    const RELAY_PROXY_ENV: &str = "BUZZ_LAUNCHDARKLY_RELAY_PROXY_URL";

    fn snapshot(pairs: &[(&str, &str)]) -> Arc<EnvSnapshot> {
        Arc::new(EnvSnapshot::from_pairs(&RELAY_SETTINGS, pairs.iter().copied()).expect("loads"))
    }

    fn parse(pairs: &[(&str, &str)]) -> anyhow::Result<Provider> {
        provider_from(&snapshot(pairs))
    }

    /// Prod bb-block today: the retired environment provider plus the
    /// legacy Send Later vars. It must keep Send Later on and report static.
    #[tokio::test]
    async fn prod_environment_provider_setup_still_serves_send_later() {
        let flags = FeatureFlags::from_snapshot(snapshot(&[
            (PROVIDER_ENV, "environment"),
            (
                "BUZZ_FEATURE_FLAG_BUZZ_RELAY_SCHEDULED_SENDS_ENABLED",
                "true",
            ),
            (
                "BUZZ_FEATURE_FLAG_BUZZ_RELAY_SCHEDULED_SENDS_ACCEPTING",
                "true",
            ),
        ]))
        .await
        .expect("starts");
        assert_eq!(flags.provider, "static");
        let community = CommunityId::from_uuid(uuid::Uuid::nil());
        assert!(flags.for_community(&declared::SCHEDULED_SENDS_ENABLED, community));
        assert!(flags.for_community(&declared::SCHEDULED_SENDS_ACCEPTING, community));
    }

    #[test]
    fn provider_selection_is_one_explicit_choice() {
        assert!(matches!(parse(&[]), Ok(Provider::Static)));
        assert!(matches!(
            parse(&[(PROVIDER_ENV, "static")]),
            Ok(Provider::Static)
        ));
        // The retired environment provider is accepted and means static.
        assert!(matches!(
            parse(&[(PROVIDER_ENV, " environment ")]),
            Ok(Provider::Static)
        ));
        // An SDK key alone never selects LaunchDarkly.
        assert!(matches!(
            parse(&[(SDK_KEY_ENV, "sdk-key")]),
            Ok(Provider::Static)
        ));

        let Ok(Provider::LaunchDarkly(config)) = parse(&[
            (PROVIDER_ENV, "launchdarkly"),
            (SDK_KEY_ENV, "sdk-key"),
            (RELAY_PROXY_ENV, "http://ld-proxy.example.org:8030"),
        ]) else {
            panic!("launchdarkly with a key selects LaunchDarkly");
        };
        assert_eq!(config.sdk_key, "sdk-key");
        assert_eq!(
            config.relay_proxy_endpoint.as_deref(),
            Some("http://ld-proxy.example.org:8030")
        );
        let Ok(Provider::LaunchDarkly(config)) = parse(&[
            (PROVIDER_ENV, "launchdarkly"),
            (SDK_KEY_ENV, "sdk-key"),
            (RELAY_PROXY_ENV, ""),
        ]) else {
            panic!("an empty proxy URL means no proxy");
        };
        assert_eq!(config.relay_proxy_endpoint, None);
    }

    #[test]
    fn provider_misconfiguration_fails_startup() {
        for (pairs, needle) in [
            (&[(PROVIDER_ENV, "launchdarkly")][..], SDK_KEY_ENV),
            (
                &[(PROVIDER_ENV, "launchdarkly"), (SDK_KEY_ENV, " ")][..],
                SDK_KEY_ENV,
            ),
            (
                &[(PROVIDER_ENV, "LaunchDarkly")][..],
                "not a feature flag provider",
            ),
            (
                &[(PROVIDER_ENV, "flagsmith")][..],
                "not a feature flag provider",
            ),
        ] {
            let error = parse(pairs)
                .expect_err("misconfiguration must fail")
                .to_string();
            assert!(error.contains(needle), "{pairs:?}: {error}");
        }
    }

    #[tokio::test]
    async fn an_unreachable_launchdarkly_starts_on_defaults() {
        // The relay installs its rustls provider before building flags; the
        // SDK's HTTP client needs one, and several are compiled in.
        let _already_installed = rustls::crypto::ring::default_provider().install_default();
        // Nothing listens on the discard port, so the SDK never initializes.
        let provider = parse(&[
            (PROVIDER_ENV, "launchdarkly"),
            (SDK_KEY_ENV, "sdk-key"),
            (RELAY_PROXY_ENV, "http://127.0.0.1:9"),
        ])
        .expect("valid configuration");
        let flags = FeatureFlags::build(snapshot(&[]), provider, Duration::from_millis(50))
            .await
            .expect("an unreachable provider must not fail startup");
        assert_eq!(
            flags.settings().get(
                &declared::AUTH_CAP,
                &buzz_feature_flags::EvaluationContext::for_process()
            ),
            0,
            "an uninitialized provider serves the default"
        );
        flags.close().await;
    }

    #[tokio::test]
    async fn close_is_bounded_when_launchdarkly_hangs() {
        let _already_installed = rustls::crypto::ring::default_provider().install_default();
        // A proxy that accepts connections and never answers: every SDK
        // request, the final analytics flush included, hangs.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming().flatten() {
                held.push(stream);
            }
        });
        let provider = parse(&[
            (PROVIDER_ENV, "launchdarkly"),
            (SDK_KEY_ENV, "sdk-key"),
            (RELAY_PROXY_ENV, &format!("http://{address}")),
        ])
        .expect("valid configuration");
        let flags = FeatureFlags::build(snapshot(&[]), provider, Duration::from_millis(50))
            .await
            .expect("a hanging provider must not fail startup");
        // An evaluation queues an analytics event for the final flush.
        flags.settings().get(
            &declared::AUTH_CAP,
            &buzz_feature_flags::EvaluationContext::for_process(),
        );

        let started = std::time::Instant::now();
        flags.close_within(Duration::from_millis(200)).await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "close returns at its deadline, not when the flush gives up: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn a_malformed_proxy_url_fails_startup() {
        let provider = parse(&[
            (PROVIDER_ENV, "launchdarkly"),
            (SDK_KEY_ENV, "sdk-key"),
            (RELAY_PROXY_ENV, "ld-proxy.example.org"),
        ])
        .expect("parses");
        let Err(error) =
            FeatureFlags::build(snapshot(&[]), provider, Duration::from_millis(50)).await
        else {
            panic!("a relative proxy URL must fail startup");
        };
        assert!(
            error.to_string().contains("LaunchDarkly configuration"),
            "{error}"
        );
    }
}
