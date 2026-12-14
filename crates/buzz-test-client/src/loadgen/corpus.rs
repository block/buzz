//! Deterministic, Zipf-weighted text corpus generator for search load testing.
//!
//! Generates realistic chat and agent messages without external dictionary files
//! so every loadgen shard and `seed` agree on the vocabulary and hit-rate
//! distribution. Vocabulary tiers mirror real message search characteristics:
//!
//! - **Hot words**: high document frequency (~15–30% of messages), stressing
//!   large posting lists and rescore windows.
//! - **Medium words**: everyday topic vocabulary (~1–5% of messages), including
//!   inflected forms (`deploy`/`deployed`/`deploying`) for stemmers.
//! - **Rare words**: selective needle terms (<0.5% of messages).
//! - **Entities**: URLs, dotted hostnames, Markdown file links, ticket IDs,
//!   `snake_case`/`camelCase` code identifiers, and accented words.

use std::fmt::Write;

/// Author profile controlling message length and phrasing style.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthorKind {
    /// Short conversational message (8–25 words).
    Human,
    /// Long structured update (150–350 words), scattering common terms.
    Agent,
}

/// High-frequency terms appearing across many messages.
pub const HOT_WORDS: &[&str] = &[
    "deploy", "staging", "error", "check", "update", "config", "service", "release", "review",
    "merge", "build", "queue", "status", "alert", "metric", "timeout", "retry", "cache", "index",
    "query", "latency", "cluster", "worker", "pipeline", "branch",
];

/// Common two-word phrases embedded in human and agent messages.
pub const COMMON_PHRASES: &[&str] = &[
    "deploy staging",
    "outbox lag",
    "ranking rules",
    "search backfill",
    "connection pool",
    "index refresh",
    "rolling restart",
    "cache invalidation",
];

/// Medium-frequency topic vocabulary, including morphological variants for
/// stemmer coverage.
pub const MEDIUM_WORDS: &[&str] = &[
    "deployed",
    "deploying",
    "deployment",
    "migration",
    "migrating",
    "migrated",
    "indexing",
    "indexed",
    "indexer",
    "backfill",
    "backfilled",
    "backfilling",
    "outbox",
    "webhook",
    "snapshot",
    "partition",
    "replica",
    "cursor",
    "compaction",
    "checkpoint",
    "throttle",
    "throttled",
    "ranking",
    "rules",
    "relevance",
    "prefix",
    "tokenizer",
    "analyzer",
    "schema",
    "rollback",
    "canary",
    "failover",
    "drain",
    "draining",
    "lease",
    "handoff",
    "heartbeat",
    "reconnect",
    "backpressure",
    "hydration",
    "pagination",
    "scope",
    "membership",
    "permission",
    "audit",
    "manifest",
    "artifact",
    "container",
    "endpoint",
    "gateway",
    "proxy",
    "certificate",
    "rotation",
    "secret",
    "token",
    "session",
    "presence",
    "thread",
    "unread",
    "sidebar",
    "roster",
    "profile",
    "reaction",
    "mention",
    "notification",
    "bookmark",
    "archive",
    "export",
    "import",
    "sync",
    "replay",
    "offset",
    "segment",
    "shard",
    "node",
    "heap",
    "memory",
    "disk",
    "network",
    "socket",
    "pool",
    "lock",
    "deadlock",
    "vacuum",
    "planner",
    "benchmark",
    "histogram",
    "percentile",
];

/// Low-frequency selective needle terms.
pub const RARE_WORDS: &[&str] = &[
    "quorum_fence",
    "pg_repack",
    "wal_sender",
    "bloom_filter",
    "skip_list",
    "merkle_root",
    "gossip_ring",
    "raft_term",
    "epoch_barrier",
    "tombstone_gc",
    "lsm_compactor",
    "mvcc_horizon",
    "btree_split",
    "gin_pending",
    "fst_automaton",
    "doc_values",
    "bm25_saturation",
    "rescore_window",
    "term_vector",
    "posting_cursor",
    "zero_copy_ring",
    "io_uring_sqe",
    "epoll_oneshot",
    "futex_requeue",
    "rcu_grace_period",
    "numa_interleave",
    "hugepage_thp",
    "jemalloc_arena",
    "slab_allocator",
    "write_amplification",
    "read_repair",
    "hinted_handoff",
    "anti_entropy",
    "vector_clock",
    "crdt_lww",
    "lamport_tick",
    "causal_barrier",
    "linearizable_read",
    "snapshot_isolation",
    "serializable_ssi",
];

/// Structured entities embedded in messages (URLs, dotted hosts, Markdown file
/// links, ticket IDs, code identifiers, and accented words).
pub const ENTITIES: &[&str] = &[
    "https://github.com/example-org/relay/pull/3267",
    "https://docs.example.org/runbooks/search-backfill",
    "https://status.example.org/incidents/4092",
    "api.example.org",
    "search-01.internal.example.org",
    "metrics.edge.example.org",
    "[report-q3.pdf](https://files.example.org/report-q3.pdf)",
    "[trace-2026-11.json](https://files.example.org/trace-2026-11.json)",
    "[migration-plan.md](https://files.example.org/migration-plan.md)",
    "PROJ-758",
    "ENG-4092",
    "OPS-3267",
    "INC-1904",
    "search_outbox_depth",
    "SearchService",
    "word_delimiter_graph",
    "BackfillCoordinator",
    "IndexLeaseManager",
    "channel_members_cache",
    "café",
    "résumé",
    "naïve",
    "façade",
];

/// Query tokens targeting the embedded [`ENTITIES`] (URL path segments,
/// filenames, ticket IDs, hostnames, code identifiers, and ASCII-folded forms).
pub const ENTITY_QUERY_TOKENS: &[&str] = &[
    "3267",
    "4092",
    "report-q3",
    "trace-2026-11",
    "migration-plan",
    "PROJ-758",
    "ENG-4092",
    "OPS-3267",
    "INC-1904",
    "api.example.org",
    "search_outbox_depth",
    "SearchService",
    "BackfillCoordinator",
    "IndexLeaseManager",
    "cafe",
    "resume",
];

/// Tokens guaranteed never to appear in any generated message, for zero-hit
/// search queries.
pub const ZERO_HIT_TOKENS: &[&str] = &[
    "zxqnomatchtoken",
    "qvvxunmatched99",
    "kzzneverindexed42",
    "mxxabsentterm07",
];

/// Neutral connector words so generated messages have realistic token counts
/// without inflating hot-word document frequency to 100%.
const FILLER_WORDS: &[&str] = &[
    "the", "after", "before", "under", "while", "during", "across", "around", "through", "between",
    "with", "from", "into", "onto", "over", "about", "looks", "seems", "needs", "keeps", "runs",
    "holds", "waits", "shows", "notes", "flags", "tracks", "logs", "saw", "got", "found", "fixed",
    "added", "moved", "ran", "hit", "left", "next", "last", "first", "same", "fresh", "clean",
    "steady", "local", "remote", "recent", "older", "still", "again", "today", "soon", "here",
    "there", "above", "below", "then", "also", "just", "only", "more", "less", "most", "some",
    "each", "both", "many", "few", "all", "new", "old", "high", "low", "fast", "slow", "good",
    "fine", "ready", "done", "open", "closed",
];

/// Deterministic SplitMix64 PRNG for repeatable corpus generation.
#[derive(Clone, Copy, Debug)]
struct Rng(u64);

impl Rng {
    fn seeded(run_id: &str, salt: u64, seq: u64) -> Self {
        let mut h: u64 = 0xCBF2_9CE4_8422_2325;
        for b in run_id.as_bytes() {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0000_0100_0000_01B3);
        }
        let seed = h
            .wrapping_add(salt.wrapping_mul(0x9E37_79B9_7F4A_7C15))
            .wrapping_add(seq.wrapping_mul(0xD1B5_4A32_D192_ED03));
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        debug_assert!(bound > 0);
        (self.next_u64() % (bound as u64)) as usize
    }

    fn range_usize(&mut self, min: usize, max_inclusive: usize) -> usize {
        min + self.next_usize(max_inclusive - min + 1)
    }

    /// Pick an index from `0..len` with a Zipf-like skew toward lower indices.
    fn pick_zipf<'a>(&mut self, items: &'a [&'a str]) -> &'a str {
        // Squaring a uniform draw in [0, 1) concentrates picks on earlier items
        // while keeping the full tail reachable.
        let u = (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64;
        let idx = ((u * u) * items.len() as f64) as usize;
        items[idx.min(items.len() - 1)]
    }
}

/// Generate a deterministic message body for `(run_id, salt, seq, author)`
/// using the default human (8–25 words) and agent (150–350 words) ranges.
pub fn generate_message(run_id: &str, salt: u64, seq: u64, author: AuthorKind) -> String {
    generate_message_sized(run_id, salt, seq, author, 0, 0.70)
}

/// Approximate average bytes per generated token (including separating space)
/// across the weighted filler/hot/medium/entity/rare vocabulary mix.
const BYTES_PER_TOKEN: f64 = 8.24;

/// Generate a deterministic message body, optionally scaling word counts so a
/// corpus with `agent_share` agent messages averages `avg_bytes` bytes.
///
/// When `avg_bytes == 0`, uses the default human (8–25 words) and agent
/// (150–350 words) word ranges.
pub fn generate_message_sized(
    run_id: &str,
    salt: u64,
    seq: u64,
    author: AuthorKind,
    avg_bytes: usize,
    agent_share: f64,
) -> String {
    let mut rng = Rng::seeded(run_id, salt, seq);
    let (min_words, max_words) = word_range(author, avg_bytes, agent_share);
    let target_words = rng.range_usize(min_words, max_words);

    let mut out = String::with_capacity(target_words * 8);
    let mut words = 0usize;

    // Humans frequently include a crisp two-word phrase; agents scatter one in
    // alongside longer body text.
    let phrase_roll = rng.next_usize(100);
    if (author == AuthorKind::Human && phrase_roll < 30)
        || (author == AuthorKind::Agent && phrase_roll < 20)
    {
        let phrase = COMMON_PHRASES[rng.next_usize(COMMON_PHRASES.len())];
        out.push_str(phrase);
        words += 2;
    }

    while words < target_words {
        if !out.is_empty() {
            out.push(' ');
        }
        let roll = rng.next_usize(1000);
        let token = if roll < 520 {
            FILLER_WORDS[rng.next_usize(FILLER_WORDS.len())]
        } else if roll < 700 {
            rng.pick_zipf(HOT_WORDS)
        } else if roll < 920 {
            rng.pick_zipf(MEDIUM_WORDS)
        } else if roll < 985 {
            ENTITIES[rng.next_usize(ENTITIES.len())]
        } else {
            RARE_WORDS[rng.next_usize(RARE_WORDS.len())]
        };
        out.push_str(token);
        words += 1;

        // Break long agent messages into readable sentences so position-based
        // phrase/proximity scoring sees realistic sentence boundaries.
        if author == AuthorKind::Agent && words.is_multiple_of(22) && words < target_words {
            out.push('.');
        }
    }

    // Tag occasional messages with a deterministic sequence marker so deep
    // pagination / unique-token checks never collide with ZERO_HIT_TOKENS.
    if rng.next_usize(100) < 5 {
        let _ = write!(out, " rev-{}", seq % 10_000);
    }

    out
}

fn word_range(author: AuthorKind, avg_bytes: usize, agent_share: f64) -> (usize, usize) {
    if avg_bytes == 0 {
        return match author {
            AuthorKind::Human => (8, 25),
            AuthorKind::Agent => (150, 350),
        };
    }
    let total_mean = (avg_bytes as f64 / BYTES_PER_TOKEN).max(8.0);
    let share = agent_share.clamp(0.0, 1.0);
    if share <= 0.0 {
        let lo = (total_mean * 0.6).round().max(4.0) as usize;
        let hi = (total_mean * 1.4).round().max(lo as f64) as usize;
        return (lo, hi);
    }
    let human_mean = total_mean.min(24.0);
    match author {
        AuthorKind::Human => {
            let lo = (human_mean * 0.5).round().max(4.0) as usize;
            let hi = (human_mean * 1.5).round().max(lo as f64) as usize;
            (lo, hi)
        }
        AuthorKind::Agent => {
            let agent_mean = ((total_mean - (1.0 - share) * human_mean) / share).max(human_mean);
            let lo = (agent_mean * 0.6).round().max(8.0) as usize;
            let hi = (agent_mean * 1.4).round().max(lo as f64) as usize;
            (lo, hi)
        }
    }
}

/// Deterministic `created_at` (Unix seconds) spread across
/// `[now_secs - span_secs, now_secs]`.
///
/// Returns `now_secs` unchanged when `span_secs == 0`.
pub fn seeded_timestamp(
    now_secs: u64,
    span_secs: u32,
    run_id: &str,
    community: usize,
    channel: usize,
    seq: usize,
) -> u64 {
    seeded_timestamp_u64(
        now_secs,
        u64::from(span_secs),
        run_id,
        community,
        channel,
        seq,
    )
}

/// Deterministic `created_at` (Unix seconds) spread across
/// `[now_secs - span_secs, now_secs]` with a 64-bit span for multi-month
/// historical bulk seeding.
pub fn seeded_timestamp_u64(
    now_secs: u64,
    span_secs: u64,
    run_id: &str,
    community: usize,
    channel: usize,
    seq: usize,
) -> u64 {
    if span_secs == 0 {
        return now_secs;
    }
    let salt = ((community as u64) << 32) ^ (channel as u64);
    let mut rng = Rng::seeded(run_id, salt.wrapping_add(0x5EED_71AE), seq as u64);
    let offset = rng.next_u64() % (span_secs + 1);
    now_secs.saturating_sub(offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_for_same_inputs() {
        let a = generate_message("run-1", 7, 42, AuthorKind::Human);
        let b = generate_message("run-1", 7, 42, AuthorKind::Human);
        let c = generate_message("run-1", 7, 43, AuthorKind::Human);
        let d = generate_message("run-2", 7, 42, AuthorKind::Human);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
    }

    #[test]
    fn human_vs_agent_length_skew() {
        let human_avg: f64 = (0..200)
            .map(|i| {
                generate_message("len-test", 1, i, AuthorKind::Human)
                    .split_whitespace()
                    .count() as f64
            })
            .sum::<f64>()
            / 200.0;
        let agent_avg: f64 = (0..200)
            .map(|i| {
                generate_message("len-test", 2, i, AuthorKind::Agent)
                    .split_whitespace()
                    .count() as f64
            })
            .sum::<f64>()
            / 200.0;

        assert!(
            (8.0..=26.0).contains(&human_avg),
            "human avg words {human_avg}"
        );
        assert!(
            (150.0..=360.0).contains(&agent_avg),
            "agent avg words {agent_avg}"
        );
        assert!(agent_avg > human_avg * 10.0);
    }

    #[test]
    fn tier_frequency_ordering_and_zero_hit_disjoint() {
        let n = 1_000u64;
        let mut hot_docs = 0usize;
        let mut rare_docs = 0usize;
        let mut entity_docs = 0usize;

        for i in 0..n {
            let msg = generate_message("freq-test", 3, i, AuthorKind::Human);
            if msg.contains(HOT_WORDS[0]) {
                hot_docs += 1;
            }
            if msg.contains(RARE_WORDS[0]) {
                rare_docs += 1;
            }
            if ENTITIES.iter().any(|e| msg.contains(e)) {
                entity_docs += 1;
            }
            for z in ZERO_HIT_TOKENS {
                assert!(!msg.contains(z), "zero-hit token {z} appeared in corpus");
            }
        }

        assert!(
            hot_docs > 50,
            "expected hot word in >5% of docs, got {hot_docs}"
        );
        assert!(
            hot_docs > rare_docs * 5,
            "expected hot ({hot_docs}) >> rare ({rare_docs})"
        );
        assert!(
            entity_docs > 100,
            "expected entities in >10% of docs, got {entity_docs}"
        );
    }

    #[test]
    fn seeded_timestamp_respects_span() {
        let now = 1_800_000_000u64;
        assert_eq!(seeded_timestamp(now, 0, "r", 0, 0, 1), now);

        let span_secs = 600u32;
        let min_expected = now - u64::from(span_secs);
        let mut min_seen = u64::MAX;
        let mut max_seen = 0u64;
        for seq in 0..500 {
            let ts = seeded_timestamp(now, span_secs, "r", 0, 1, seq);
            assert!((min_expected..=now).contains(&ts));
            min_seen = min_seen.min(ts);
            max_seen = max_seen.max(ts);
        }
        // Should cover at least 80% of the window across 500 messages.
        assert!(max_seen - min_seen > u64::from(span_secs) * 8 / 10);
    }

    #[test]
    fn sized_corpus_matches_target_average_bytes() {
        let agent_share = 0.58;
        let target = 1_580usize;
        let n = 1_000usize;
        let total_bytes: usize = (0..n)
            .map(|i| {
                let author = if ((i * 100) / n) < (agent_share * 100.0) as usize {
                    AuthorKind::Agent
                } else {
                    AuthorKind::Human
                };
                generate_message_sized("size-test", 9, i as u64, author, target, agent_share).len()
            })
            .sum();
        let avg = total_bytes as f64 / n as f64;
        assert!(
            (1_400.0..=1_750.0).contains(&avg),
            "expected ~1.5–1.6 KiB avg, got {avg:.1} bytes"
        );
    }
}
