# buzz-feature-flags

Typed settings for Buzz services: every environment variable a service reads is declared once, read once at startup, and served from that snapshot.

## Startup and live settings

- `Startup<T>` declares a value read only at startup: its env name, group, parser (`Parse::Lenient`, `Parse::Strict` or `Parse::Custom`), whether it is secret, and a doc line.
- `Live<T>` declares a value that can change while the service runs: its env name, an optional legacy alias, a provider key, a default, a scope (`Process` or `Community`) and a check. A value resolves from the flag provider first, then the env var, then the default. A provider value that fails the check is counted in `buzz_setting_rejected_total{key}` and falls through.
- A `Registry` lists a service's startup, live and retired settings. `Registry::render_reference` renders it as a Markdown reference.

## Reading settings

`EnvSnapshot::load(&REGISTRY)` is the one place a service reads the process environment. Reading a variable the registry does not declare panics, and setting a retired one logs a warning. `EnvSnapshot::get(&STARTUP_SETTING)` parses a startup value.

`Settings::new(snapshot, evaluator)` serves live values with `Settings::get(&LIVE_SETTING, &context)`. The evaluator is any `FlagEvaluator`: `StaticEvaluator` answers nothing, so env values and defaults apply; LaunchDarkly answers per context. Tests use `FixedValues` to pin provider answers.

## Choosing a provider

`BUZZ_FEATURE_FLAGS_PROVIDER` selects `static` (the default) or `launchdarkly`. The old value `environment` is accepted as `static`.

The relay's settings live in `crates/buzz-relay/src/settings.rs`, and `docs/relay-settings.md` is generated from them with `just relay-settings-doc`.

## LaunchDarkly

Startup fails on a local configuration error: an unknown provider, `launchdarkly` without `BUZZ_LAUNCHDARKLY_SDK_KEY`, or a malformed `BUZZ_LAUNCHDARKLY_RELAY_PROXY_URL`. It does not fail when LaunchDarkly is unreachable: the relay waits briefly for flag data, then serves env values and defaults while the SDK keeps connecting, and `buzz_feature_flags_ready{provider}` reports whether the provider has initialized. A consumer that must not act on a default before the operator's value is known (the search indexer's pause) checks `FlagEvaluator::initialized`, which only LaunchDarkly reports as `false`, before its first data.

A community evaluation always includes kind `community` plus optional global kind `pubkey`; a process evaluation is a single kind `relay` context keyed `relay`. Percentage rollouts must set `contextKind` to a kind present in evaluation; a rollout that omits it buckets on `user`, which Buzz never sends, so it picks the first positive-weight variation. LaunchDarkly numbers are `f64`; an integer setting accepts only values that convert to `i64` exactly.

Call `close()` at shutdown. It blocks while it flushes analytics and has no deadline, so the relay runs it on a detached thread and waits at most 2 s.

## Guardrails

- Evaluation context inputs are authoritative server-resolved values (`community`, optional `actor`), not client-supplied targeting attributes.
- Flags may choose between **equivalent** implementations only, with two exceptions. First, an operational limit (a concurrency cap) may be set by a flag when the flag can only *tighten* it. The consumer clamps the value to a ceiling fixed at startup, and a missing, non-positive or unavailable value means the ceiling. Shedding under such a limit must be retryable. Second, a flag may pause background work whose queue is durable (the search indexer) when pausing loses nothing, the default runs the work, and nothing that must complete (such as deletion or purge) waits on it.
- Flags must not weaken authorization, tenant isolation, ordering guarantees, transaction/consistency behavior, or schema invariants. Access-control settings stay startup-only.
- Declared defaults choose the established safe path, and each live setting's check validates a provider value before it affects behavior.
- Safety invariants must never rely on remote-flag availability.
