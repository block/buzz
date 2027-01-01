// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

pub mod agent_management;
mod cached_assertion;
mod client;
mod commands;
mod credentials;
#[cfg(unix)]
mod desktop_provider;
mod error;
mod federated_identity;
pub mod git_carrier;
#[cfg(unix)]
mod git_ci;
#[cfg(unix)]
mod git_launcher;
mod help_tree;
mod links;
mod validate;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use client::BuzzClient;
use error::CliError;
use uuid::Uuid;

/// Run the Buzz CLI from raw arguments (including `argv[0]`).
///
/// Returns a process exit code (0 = success).
///
/// # Example
///
/// ```ignore
/// let code = buzz_cli::run_from_args(std::env::args()).await;
/// std::process::exit(code);
/// ```
pub async fn run_from_args<I, S>(args: I) -> i32
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString> + Clone,
{
    // Install ring as the process-level rustls CryptoProvider. Required because the
    // release workflow builds all binaries in one cargo invocation, which unifies
    // features across the workspace and enables *both* ring (from buzz-relay)
    // and aws-lc-rs (from reqwest's rustls feature via hyper-rustls). With both on,
    // rustls cannot auto-select a provider, and any code that reaches
    // ClientConfig::builder() — specifically the WSS path in publish_ephemeral_event
    // used by `users set-presence`
    // — panics at rustls crypto/mod.rs. The `let _ =` swallow is intentional: an
    // embedding caller may have installed ring already; the double-install
    // returns Err and is harmless.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let cli = match parse_args(args) {
        Ok(cli) => cli,
        Err(e) => {
            if e.use_stderr() {
                error::print_error(&CliError::Usage(e.to_string()));
                return 1;
            } else {
                // --help and --version: print normally (intentional human output)
                let _ = e.print();
                return 0;
            }
        }
    };
    match run(cli).await {
        Ok(()) => 0,
        Err(e) => {
            error::print_error(&e);
            error::exit_code(&e)
        }
    }
}

/// Root help layout. Identical to clap's default except that `{subcommands}`
/// is dropped and the command tree arrives through `{after-help}` instead, so
/// the group list is not printed twice. `{options}` and `{subcommands}` emit no
/// heading of their own — clap writes those from `write_all_args`, which this
/// template bypasses — so the headings are spelled out here.
const ROOT_HELP_TEMPLATE: &str = "\
{before-help}{about-with-newline}
{usage-heading} {usage}{after-help}

Options:
{options}";

/// The root command with the agent-friendly command tree installed.
///
/// clap picks `after_long_help` for `--help` and falls back to `after_help`
/// for `-h`, which is what gives the two depths: `-h` keeps the group-level
/// summary, `--help` shows every subcommand under every group.
fn build_command() -> clap::Command {
    let cmd = Cli::command();
    let groups = help_tree::render(&cmd, 1);
    let full = help_tree::render(&cmd, usize::MAX);
    cmd.help_template(ROOT_HELP_TEMPLATE)
        .after_help(format!("Commands:\n{groups}"))
        .after_long_help(format!("Commands:\n{full}"))
}

fn parse_args<I, S>(args: I) -> Result<Cli, clap::Error>
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString> + Clone,
{
    let matches = build_command().try_get_matches_from(args)?;
    let mut cli = Cli::from_arg_matches(&matches)?;
    if matches.value_source("format") == Some(clap::parser::ValueSource::DefaultValue) {
        cli.format = env_output_format(std::env::var_os("BUZZ_OUTPUT_FORMAT").as_deref());
    }
    Ok(cli)
}

/// `BUZZ_OUTPUT_FORMAT` only picks the default `--format`, so an empty or
/// unknown value (e.g. one a newer harness sets) falls back to `json` rather
/// than failing every command, writes included.
fn env_output_format(value: Option<&std::ffi::OsStr>) -> OutputFormat {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return OutputFormat::default();
    };
    value
        .to_str()
        .and_then(|value| OutputFormat::from_str(value, false).ok())
        .unwrap_or_else(|| {
            eprintln!("warning: ignoring unsupported BUZZ_OUTPUT_FORMAT={value:?}; using json");
            OutputFormat::default()
        })
}

#[derive(Parser)]
#[command(
    name = "buzz",
    about = "Buzz CLI — interact with a Buzz relay",
    long_about = "\
Buzz CLI — interact with a Buzz relay

Configuration (flags override env vars):
  BUZZ_RELAY_URL     Relay base URL        [default: the relay an agent's inherited
                     Buzz desktop credential acts on; else, with no private key,
                     the one relay a running Buzz desktop accepts this CLI's
                     pairing for (see `buzz auth desktop list`); else
                     http://localhost:3000. `auth desktop pair` given none
                     pairs for the desktop's active community. A bare host
                     means https://]
  BUZZ_PRIVATE_KEY   Nostr private key (hex or nsec)  [unless a Buzz desktop provides it]
  BUZZ_AUTH_TAG      NIP-OA auth tag JSON  [optional]
  BUZZ_FEDERATED_IDENTITY_TOKEN    Your NIP-FA sign-in session token  [optional]
  BUZZ_FEDERATED_IDENTITY_ADAPTER  NIP-FA adapter base URL  [optional]
    Set both for relays that enforce federated identity (NIP-FI). The token
    is a human session for your own key, not an agent grant. The CLI requests
    an assertion, the adapter mints it, and the CLI sends it on every request.
  BUZZ_OUTPUT_FORMAT Default --format; unknown values fall back to json  [optional]

The 'pack' subcommand runs locally and does not require a relay connection.

Exit codes: 0=ok  1=bad input  2=relay/network error  3=auth error  4=other  5=write conflict
Errors are JSON on stderr: {\"error\": \"<category>\", \"message\": \"<detail>\"}"
)]
struct Cli {
    /// Relay URL; a bare host means https://. Overrides BUZZ_RELAY_URL env
    /// var. Without either, the relay an agent's inherited Buzz desktop
    /// credential acts on; else, with no private key, the one relay a running
    /// Buzz desktop accepts this CLI's pairing for; otherwise
    /// http://localhost:3000. Pairing given none uses the desktop's active
    /// community.
    #[arg(long, global = true, env = "BUZZ_RELAY_URL")]
    relay: Option<String>,

    /// Nostr private key (hex or nsec). This is the CLI's identity.
    #[arg(long, env = "BUZZ_PRIVATE_KEY", hide_env_values = true)]
    private_key: Option<String>,

    /// NIP-OA auth tag JSON (owner attestation). Injected into every signed event.
    #[arg(long, env = "BUZZ_AUTH_TAG", hide_env_values = true)]
    auth_tag: Option<String>,

    /// Output format: 'json' (default, full fields), 'compact' (reduced fields),
    /// or 'agent' (event reads without signature material). Defaults to
    /// `BUZZ_OUTPUT_FORMAT` when that names a known format.
    #[arg(long, value_enum, default_value = "json")]
    format: OutputFormat,

    #[command(subcommand)]
    command: Cmd,
}

#[derive(Clone, clap::ValueEnum)]
pub enum ChannelType {
    #[value(name = "stream")]
    Stream,
    #[value(name = "forum")]
    Forum,
}

impl std::fmt::Display for ChannelType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stream => write!(f, "stream"),
            Self::Forum => write!(f, "forum"),
        }
    }
}

#[derive(Clone, clap::ValueEnum)]
pub enum ChannelVisibility {
    #[value(name = "open")]
    Open,
    #[value(name = "private")]
    Private,
}

impl std::fmt::Display for ChannelVisibility {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Open => write!(f, "open"),
            Self::Private => write!(f, "private"),
        }
    }
}

/// The role a new person gets in a channel (`join_role`).
#[derive(Clone, Copy, clap::ValueEnum)]
pub enum ChannelJoinRoleArg {
    /// New people become members (default).
    #[value(name = "member")]
    Member,
    /// New people become guests, who can read but not write. On an open
    /// channel this makes an announce channel.
    #[value(name = "guest")]
    Guest,
}

impl From<ChannelJoinRoleArg> for buzz_sdk::ChannelJoinRole {
    fn from(value: ChannelJoinRoleArg) -> Self {
        match value {
            ChannelJoinRoleArg::Member => Self::Member,
            ChannelJoinRoleArg::Guest => Self::Guest,
        }
    }
}

#[derive(Clone, clap::ValueEnum)]
pub enum PresenceStatus {
    #[value(name = "online")]
    Online,
    #[value(name = "away")]
    Away,
    #[value(name = "offline")]
    Offline,
}

#[derive(Clone, clap::ValueEnum)]
pub enum EmojiScope {
    #[value(name = "own")]
    Own,
    #[value(name = "workspace")]
    Workspace,
}

impl std::fmt::Display for PresenceStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Online => write!(f, "online"),
            Self::Away => write!(f, "away"),
            Self::Offline => write!(f, "offline"),
        }
    }
}

/// Output format for read commands.
#[derive(Clone, clap::ValueEnum, Default)]
pub enum OutputFormat {
    /// Full normalized JSON (default)
    #[default]
    #[value(name = "json")]
    Json,
    /// Reduced fields for agent scanning
    #[value(name = "compact")]
    Compact,
    /// Event reads drop signature material (`sig`, NIP-OA `auth` conditions and
    /// signature) and fold NIP-10 thread markers into `reply_to`/`thread_root`;
    /// other reads match `json`.
    /// Default for harness-managed agents.
    #[value(name = "agent")]
    Agent,
}

#[derive(Subcommand)]
enum Cmd {
    /// Archive, unarchive, and list archived agent identities, and delete your agent records
    #[command(subcommand)]
    Agents(AgentsCmd),
    /// Send, read, search, and manage messages
    #[command(subcommand)]
    Messages(MessagesCmd),
    /// Create, configure, and manage channels
    #[command(subcommand)]
    Channels(ChannelsCmd),
    /// Create and manage groups: named lists of people (people only, never
    /// agents) that by default only their owners and admins can add to
    #[command(subcommand)]
    Groups(GroupsCmd),
    /// Publish a channel's member list as its membership authority (NIP-MA),
    /// hand the channel on, or give a channel one
    #[command(subcommand)]
    Members(MembersCmd),
    /// List and decide the pending membership requests of a channel with a
    /// membership authority (NIP-MA)
    #[command(subcommand)]
    Requests(RequestsCmd),
    /// Get and set channel canvas documents
    #[command(subcommand)]
    Canvas(CanvasCmd),
    /// Organize your own sidebar: sections, sort modes, stars, mutes, and project pins
    #[command(subcommand)]
    Sidebar(SidebarCmd),
    /// Add, remove, and list emoji reactions
    #[command(subcommand)]
    Reactions(ReactionsCmd),
    /// Manage your custom emoji set (workspace palette is the union of all members' sets)
    #[command(subcommand)]
    Emoji(EmojiCmd),
    /// Search and share GIFs via the relay's KLIPY proxy
    #[command(subcommand)]
    Gifs(GifsCmd),
    /// List, open, and manage direct messages
    #[command(subcommand)]
    Dms(DmsCmd),
    /// List huddles and their participants (read-only)
    #[command(subcommand)]
    Huddles(HuddlesCmd),
    /// Look up users and manage profiles and presence
    #[command(subcommand)]
    Users(UsersCmd),
    /// Create, trigger, and manage workflows
    #[command(subcommand)]
    Workflows(WorkflowsCmd),
    /// Read the activity feed
    #[command(subcommand)]
    Feed(FeedCmd),
    /// Publish notes and manage the social graph (NIP-01/02)
    #[command(subcommand)]
    Social(SocialCmd),
    /// Publish and edit long-form NIP-23 notes — team knowledge base
    #[command(subcommand)]
    Notes(NotesCmd),
    /// Announce and discover git repositories (NIP-34)
    #[command(subcommand, visible_alias = "repo")]
    Repos(ReposCmd),
    /// Publish community Git governance
    #[command(subcommand)]
    Gov(GovCmd),
    /// Create and manage multi-repo projects (NIP-MP)
    #[command(subcommand)]
    Projects(ProjectsCmd),
    /// Send, get, list, and set status on git patches (NIP-34)
    #[command(subcommand)]
    Patches(PatchesCmd),
    /// Create, get, list, and set status on git issues (NIP-34)
    #[command(subcommand)]
    Issues(IssuesCmd),
    /// Open, update, list, and set status on git pull requests (NIP-34)
    #[command(subcommand)]
    Pr(PrCmd),
    /// Upload and download relay Blossom media
    #[command(subcommand)]
    Media(MediaCmd),
    /// Upload files to the relay's Blossom store
    #[command(subcommand)]
    Upload(UploadCmd),
    /// Agent engram management — persistent memory per NIP-AE
    #[command(subcommand)]
    Mem(MemCmd),
    /// Persona pack operations (local, no relay connection needed)
    #[command(subcommand)]
    Pack(PackCmd),
    /// Run stock Git with a credential limited to one Buzz repository and
    /// one operation (local; asks the Buzz desktop for the scoped handle)
    #[cfg(unix)]
    #[command(disable_help_flag = true)]
    Git {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Credentials: pair this CLI with the running Buzz desktop
    #[command(subcommand)]
    Auth(AuthCmd),
    /// Community moderation — reports queue, bans, timeouts, audit trail
    #[command(subcommand)]
    Moderation(ModerationCmd),
    /// Relay operator policy reads and data backfill controls. Signed with
    /// this CLI's key.
    Operator(commands::operator::OperatorCmd),
    /// Escape hatch: run any Nostr filter or publish any event with the CLI's own credentials
    #[command(subcommand)]
    Raw(RawCmd),
}

/// `buzz raw` subcommands: query or publish any Nostr event with the CLI's
/// own credentials, for reads and writes no purpose-built command covers.
#[derive(Subcommand)]
pub enum RawCmd {
    /// Query events with one Nostr filter or an array of filters (POST /query).
    ///
    /// Prints the relay's JSON response as-is: usually an array of events,
    /// signatures included, but some filters return an object. The relay
    /// bounds each response, so pass your own `limit`.
    #[command(
        after_help = "Examples:\n  buzz raw query '{\"kinds\":[39002],\"#p\":[\"<hex pubkey>\"]}'\n  buzz raw query '[{\"kinds\":[0],\"authors\":[\"<hex>\"]},{\"kinds\":[3],\"limit\":1}]'\n  echo '{\"ids\":[\"<hex>\"]}' | buzz raw query -"
    )]
    Query {
        /// Filter JSON: one object or an array of objects. Use `-` to read it from stdin.
        filter: String,
    },
    /// Build, sign, and publish any event.
    ///
    /// Give `--kind` with optional `--tag` and `--content`, or a full unsigned
    /// template with `--event-json` (fields: kind, content, tags, created_at).
    /// The CLI signs with its own identity and attaches its NIP-OA auth tag;
    /// an `auth` tag in the input is rejected, and so are gift wraps (kind 1059).
    /// Replaceable and addressable kinds replace the whole stored event; use the
    /// dedicated commands to change part of a profile or list.
    #[command(
        after_help = "Examples:\n  buzz raw publish --kind 1 --content 'hello'\n  buzz raw publish --kind 9 --tag '[\"h\",\"<channel uuid>\"]' --content 'hi'\n  buzz raw publish --event-json '{\"kind\":1,\"content\":\"hi\",\"tags\":[]}'"
    )]
    Publish {
        /// Event kind.
        #[arg(long, conflicts_with = "event_json")]
        kind: Option<u16>,
        /// Tag as a JSON array of strings, e.g. '["p","<hex>"]'. May be repeated.
        #[arg(long = "tag", conflicts_with = "event_json")]
        tag: Vec<String>,
        /// Event content. Use `-` to read it from stdin.
        #[arg(long, conflicts_with = "event_json")]
        content: Option<String>,
        /// Unsigned event template as JSON. Use `-` to read it from stdin.
        #[arg(long)]
        event_json: Option<String>,
    },
}

#[derive(Subcommand)]
enum AuthCmd {
    /// The Buzz desktop as a credential provider (macOS and Linux)
    #[command(subcommand)]
    Desktop(DesktopAuthCmd),
}

#[derive(Subcommand)]
enum DesktopAuthCmd {
    /// Ask the running Buzz desktop to let this CLI act as you on --relay,
    /// or, given none, on its active community. Approve in Buzz; the token
    /// is stored in the OS keychain.
    Pair {
        /// Name shown in the desktop's approval prompt
        #[arg(long, default_value = "buzz CLI")]
        name: String,
        /// Desktop instance, when more than one is running
        #[arg(long)]
        instance: Option<String>,
    },
    /// Forget paired tokens (all instances unless --instance). Local only.
    Unpair {
        #[arg(long)]
        instance: Option<String>,
    },
    /// List this CLI's pairings: instance, relays, pubkey, and whether a
    /// running Buzz desktop accepts each now. Never prints tokens; needs no
    /// relay.
    List,
}

/// The relay for a command given none: the one an agent's inherited Buzz
/// desktop credential acts on; else, without an explicit key, the one relay
/// a running Buzz desktop still accepts this CLI's pairing for; else `None`,
/// which [`connect`] reads as [`FALLBACK_RELAY`] and pairing as the
/// desktop's active community. Local-only unpairing never asks the desktop,
/// and pairing never asks for other pairings.
async fn default_relay(command: &Cmd, explicit_key: bool) -> Result<Option<String>, CliError> {
    #[cfg(unix)]
    let (inherited, paired) = (
        desktop_provider::inherited_relay(),
        desktop_provider::paired_relay(),
    );
    #[cfg(not(unix))]
    let (inherited, paired) = (async { Ok(None) }, async { Ok(None) });
    default_relay_with(command, explicit_key, inherited, paired).await
}

/// [`default_relay`], with the agent and paired-person selectors (each
/// awaited only when needed) parameters so a test can run it against a fake
/// desktop.
pub(crate) async fn default_relay_with(
    command: &Cmd,
    explicit_key: bool,
    inherited: impl std::future::Future<Output = Result<Option<String>, CliError>>,
    paired: impl std::future::Future<Output = Result<Option<String>, CliError>>,
) -> Result<Option<String>, CliError> {
    #[cfg(unix)]
    if !matches!(
        command,
        Cmd::Auth(AuthCmd::Desktop(DesktopAuthCmd::Unpair { .. }))
    ) {
        if let Some(relay) = inherited.await? {
            return Ok(Some(relay));
        }
        // Pairing asks its own desktop; another desktop's answer is moot.
        let pairing = matches!(
            command,
            Cmd::Auth(AuthCmd::Desktop(DesktopAuthCmd::Pair { .. }))
        );
        if !explicit_key && !pairing {
            if let Some(relay) = paired.await? {
                return Ok(Some(relay));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (command, explicit_key, inherited, paired);
    Ok(None)
}

/// The relay a command given none, and found none, acts on.
const FALLBACK_RELAY: &str = "http://localhost:3000";

/// `raw` as a relay URL: a bare host means `https://`; any scheme stays.
fn relay_url(raw: &str) -> String {
    if raw.contains("://") {
        raw.to_owned()
    } else {
        format!("https://{raw}")
    }
}

#[cfg(unix)]
async fn run_auth(cmd: AuthCmd, relay_url: Option<&str>) -> Result<(), CliError> {
    let AuthCmd::Desktop(cmd) = cmd;
    let out = match cmd {
        DesktopAuthCmd::Pair { name, instance } => {
            desktop_provider::pair(relay_url, &name, instance.as_deref()).await?
        }
        DesktopAuthCmd::Unpair { instance } => desktop_provider::unpair(instance.as_deref())?,
        DesktopAuthCmd::List => unreachable!("listing runs before any relay is chosen"),
    };
    println!("{out}");
    Ok(())
}

/// `auth desktop list`, in `format`: `compact` drops the pubkey.
#[cfg(unix)]
async fn list_pairings(format: &OutputFormat) -> Result<(), CliError> {
    let mut listed = desktop_provider::list().await?;
    if matches!(format, OutputFormat::Compact) {
        for pairing in &mut listed {
            if let Some(fields) = pairing.as_object_mut() {
                fields.remove("pubkey");
            }
        }
    }
    println!("{}", serde_json::Value::Array(listed));
    Ok(())
}

#[cfg(not(unix))]
async fn list_pairings(_: &OutputFormat) -> Result<(), CliError> {
    Err(CliError::Usage(
        "the Buzz desktop credential provider is not available on Windows yet".into(),
    ))
}

#[cfg(not(unix))]
async fn run_auth(_: AuthCmd, _: Option<&str>) -> Result<(), CliError> {
    Err(CliError::Usage(
        "the Buzz desktop credential provider is not available on Windows yet".into(),
    ))
}

#[derive(Subcommand)]
pub enum AgentsCmd {
    /// Removed: Buzz Desktop no longer accepts agent drafts from the CLI
    #[command(hide = true, disable_help_flag = true)]
    DraftCreate {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        _args: Vec<String>,
    },
    /// Removed: Buzz Desktop no longer accepts agent drafts from the CLI
    #[command(hide = true, disable_help_flag = true)]
    DraftUpdate {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        _args: Vec<String>,
    },
    /// Submit a NIP-IA archive request for an identity (kind 9035)
    #[command(
        after_help = "Auth flow: when target != signer, the CLI fetches the target's kind:0 and \
attaches its owner-auth tag. On extraction failure it retries once (common cause: profile \
republish in progress). If the retry also fails, the command exits with an error — use \
--admin to bypass this guard when your key is a relay admin.\n\n\
Suggested --reason codes (unknown values are allowed): rotated, retired, \
bot-rebuilt, left-organization, spam\n\n\
Archiving a third-party identity is a human owner/admin action: an agent \
running under BUZZ_AUTH_TAG signs as itself, so it can only ever satisfy \
the self path (target == signer) — not the owner-of-agent path for another \
identity.\n\n\
Examples:\n  \
buzz agents archive <PUBKEY> --reason retired\n  \
buzz agents archive <PUBKEY> --reason bot-rebuilt --replaced-by <NEW_PUBKEY>"
    )]
    Archive {
        /// Target identity pubkey (hex)
        target_pubkey: String,
        /// Machine-readable reason code, max 64 UTF-8 bytes
        #[arg(long)]
        reason: Option<String>,
        /// Rotation pointer pubkey (hex); must differ from the target
        #[arg(long)]
        replaced_by: Option<String>,
        /// Optional human-readable note (not parsed for authorization)
        #[arg(long, default_value = "")]
        content: String,
        /// Allow sending without owner-auth attestation after extraction fails
        /// (relay-admin path). Use only when your key is a relay admin; ordinary
        /// owners do not need this flag. Without it, auth-extraction failure after
        /// one automatic retry is a hard error rather than a silent bare send.
        #[arg(long, default_value_t = false)]
        admin: bool,
    },
    /// Submit a NIP-IA unarchive request for an identity (kind 9036)
    #[command(
        after_help = "Auth flow: same as `archive` — retries kind:0 fetch once on \
extraction failure, then exits with an error if still unresolvable. Use --admin to bypass \
for relay-admin callers.\n\n\
Examples:\n  \
buzz agents unarchive <PUBKEY> --reason returned"
    )]
    Unarchive {
        /// Target identity pubkey (hex)
        target_pubkey: String,
        /// Machine-readable reason code, max 64 UTF-8 bytes
        #[arg(long)]
        reason: Option<String>,
        /// Optional human-readable note (not parsed for authorization)
        #[arg(long, default_value = "")]
        content: String,
        /// Allow sending without owner-auth attestation after extraction fails
        /// (relay-admin path). Use only when your key is a relay admin; ordinary
        /// owners do not need this flag. Without it, auth-extraction failure after
        /// one automatic retry is a hard error rather than a silent bare send.
        #[arg(long, default_value_t = false)]
        admin: bool,
    },
    /// Read the relay's current NIP-IA archive snapshot (kind 13535)
    #[command(
        after_help = "Verifies the snapshot's NIP-11 `self` authorship, event id, signature, \
and NIP-70 `-` protection tag before trusting it. Any trust failure is a \
nonzero-exit error, never a false-empty success — this command's whole \
purpose is verification.\n\n\
Examples:\n  \
buzz agents archived"
    )]
    Archived,
    /// Delete your record for an agent (kind 30177) from the relay, so it
    /// drops off your Agents list
    #[command(
        after_help = "Publishes a NIP-09 deletion (kind 5) for the coordinate \
30177:<your pubkey>:<agent pubkey>, as Buzz Desktop's Delete does. Use it for an \
agent whose device is gone, where Desktop only shows the row read-only. It does \
not archive the agent or remove it from channels: run `agents archive` and \
`channels remove-member` for those. Succeeds only once a read confirms the \
record is gone. An open Buzz Desktop keeps showing its cached row until its \
session changes (for example, a restart). A Desktop that still runs the agent \
publishes the record again; delete the agent there instead.\n\n\
Examples:\n  \
buzz agents delete-record <AGENT_PUBKEY>"
    )]
    DeleteRecord {
        /// Agent identity pubkey (hex)
        agent_pubkey: String,
    },
}

#[derive(Subcommand)]
pub enum MessagesCmd {
    /// Send a message to a channel
    #[command(
        after_help = "Examples:\n  buzz messages send --channel <UUID> --content \"hello\"\n  buzz messages send --channel <UUID> --content \"@alice check this\"\n  echo \"hello from stdin\" | buzz messages send --channel <UUID> --content -\n  buzz messages send --channel <UUID> --content \"decision: ship it\" --from-thread <ROOT_EVENT_ID>"
    )]
    Send {
        /// Channel UUID (from 'buzz channels list')
        #[arg(long)]
        channel: String,
        /// Message text — supports @mentions and markdown. Use '-' to read from stdin.
        #[arg(long)]
        content: String,
        /// Nostr event kind (default: channel default)
        #[arg(long)]
        kind: Option<u16>,
        /// Event ID to reply to (creates a thread)
        #[arg(long)]
        reply_to: Option<String>,
        /// Thread root event ID: send this as a new top-level message tagged as sent from that thread (like desktop's "Send to channel")
        #[arg(long, conflicts_with_all = ["reply_to", "broadcast"])]
        from_thread: Option<String>,
        /// Also publish to the Nostr network
        #[arg(long, default_value_t = false)]
        broadcast: bool,
        /// Attach file(s) — uploads and includes as imeta tags
        #[arg(long = "file")]
        files: Vec<String>,
        /// Pubkey to mention (hex or npub; repeatable). Write each recipient's tag in the text as `@username` (or the name `users get` shows): send refuses an @name that wouldn't show as their tag, and an untagged recipient beside an @name that matches no one or several members.
        #[arg(long = "mention")]
        mentions: Vec<String>,
        /// Handle of a mentionable group to mention, notifying its members
        /// (repeatable). The text gets `@handle` if it lacks it. Refused if
        /// the relay does not advertise `buzz-mentionable-groups`.
        #[arg(long = "mention-group", value_name = "HANDLE")]
        mention_groups: Vec<String>,
    },
    /// Send a code diff / patch to a channel
    SendDiff {
        /// Channel UUID
        #[arg(long)]
        channel: String,
        /// Diff/patch content (use '-' to read from stdin)
        #[arg(long)]
        diff: String,
        /// Repository URL (e.g. https://github.com/org/repo)
        #[arg(long)]
        repo: String,
        /// Commit SHA
        #[arg(long)]
        commit: String,
        /// Single file path within the repo
        #[arg(long)]
        file: Option<String>,
        /// Parent commit SHA for three-way diff context
        #[arg(long)]
        parent_commit: Option<String>,
        /// Source branch name
        #[arg(long)]
        source_branch: Option<String>,
        /// Target branch name
        #[arg(long)]
        target_branch: Option<String>,
        /// Pull request number
        #[arg(long)]
        pr: Option<u32>,
        /// Language hint (auto-detected from file extension if omitted)
        #[arg(long)]
        lang: Option<String>,
        /// Human-readable description of the change
        #[arg(long)]
        description: Option<String>,
        /// Event ID to reply to (creates a thread)
        #[arg(long)]
        reply_to: Option<String>,
    },
    /// Edit a previously sent message, retaining its current attachments
    Edit {
        /// Event ID of the message to edit (64-char hex)
        #[arg(long)]
        event: String,
        /// New message content
        #[arg(long)]
        content: String,
        /// Remove all attachments on kinds 9/40002/40008/45001/45003 (later edits keep them removed)
        #[arg(long)]
        clear_attachments: bool,
    },
    /// Delete a message by event ID
    Delete {
        /// Event ID to delete (64-char hex)
        #[arg(long)]
        event: String,
        /// Optional moderation audit action UUID for the public tombstone
        #[arg(long)]
        action_id: Option<Uuid>,
        /// Optional machine-readable public reason code for the tombstone
        #[arg(long)]
        reason_code: Option<String>,
        /// Optional human-readable public reason for the tombstone
        #[arg(long)]
        public_reason: Option<String>,
    },
    /// Report a message or user to the community moderators (NIP-56)
    #[command(
        group = clap::ArgGroup::new("target").required(true).args(["event", "pubkey"]),
        after_help = "Examples:\n  buzz messages report --event <EVENT_ID> --reason spam\n  buzz messages report --channel <UUID> --event <EVENT_ID> --reason other --note \"off-topic ads\"\n  buzz messages report --pubkey <PUBKEY> --reason impersonation\n\nReasons: illegal, nudity, malware, spam, impersonation, profanity, other.\nA report goes to the moderation queue only; it is never shown in the channel."
    )]
    Report {
        /// Channel UUID the message is in; checked against the message when given
        #[arg(long, conflicts_with = "pubkey")]
        channel: Option<String>,
        /// Event ID of the message to report (64-char hex)
        #[arg(long)]
        event: Option<String>,
        /// Pubkey of a user to report without a message (64-char hex)
        #[arg(long)]
        pubkey: Option<String>,
        /// Why you are reporting
        #[arg(
            long,
            value_parser = clap::builder::PossibleValuesParser::new(buzz_sdk::REPORT_TYPES)
        )]
        reason: String,
        /// Optional note for the moderators
        #[arg(long)]
        note: Option<String>,
    },
    /// Retrieve messages from a channel
    #[command(
        after_help = "Examples:\n  buzz messages get --channel <UUID>\n  buzz messages get --channel <UUID> --limit 50 --kinds 1,1984"
    )]
    Get {
        /// Channel UUID
        #[arg(long)]
        channel: String,
        /// Maximum number of results to return
        #[arg(long)]
        limit: Option<u32>,
        /// Unix timestamp — return messages before this time
        #[arg(long)]
        before: Option<i64>,
        /// Unix timestamp — return messages after this time
        #[arg(long)]
        since: Option<i64>,
        /// Comma-separated event kinds to filter (e.g. 1,1984)
        #[arg(long)]
        kinds: Option<String>,
    },
    /// Get the containing thread for a message or Buzz message link
    #[command(
        after_help = "Examples:\n  buzz messages thread --channel <UUID> --event <EVENT_ID>\n  buzz messages thread --link 'buzz://message?channel=<UUID>&id=<EVENT_ID>&thread=<ROOT_ID>'"
    )]
    Thread {
        /// Channel UUID; required unless --link is supplied
        #[arg(long, required_unless_present = "link", conflicts_with = "link")]
        channel: Option<String>,
        /// Message event ID (64-char hex); required unless --link is supplied
        #[arg(long, required_unless_present = "link", conflicts_with = "link")]
        event: Option<String>,
        /// Canonical buzz://message deep link; uses the configured relay and identity
        #[arg(long, conflicts_with_all = ["channel", "event"])]
        link: Option<String>,
        /// Maximum number of results to return
        #[arg(long)]
        limit: Option<u32>,
        /// Maximum reply nesting depth to include
        #[arg(long)]
        depth_limit: Option<u32>,
    },
    /// Full-text search across messages
    #[command(
        after_help = "Examples:\n  buzz messages search --query checkout\n  buzz messages search --author npub1... --since 1783497600\n  buzz messages search --author Aaron --query checkout --limit 20\n  buzz messages search --author npub1... --before 1783584000 --before-id <last result id> --limit 100"
    )]
    Search {
        /// Search query string (optional when --author is given)
        #[arg(long)]
        query: Option<String>,
        /// Filter by author: 64-char hex pubkey, npub, or display name
        #[arg(long)]
        author: Option<String>,
        /// Unix timestamp — return messages after this time
        #[arg(long)]
        since: Option<i64>,
        /// Unix timestamp cursor — return messages created at or before this time.
        /// To page back, pass the last result's `created_at` here and its `id` as --before-id.
        #[arg(long)]
        before: Option<i64>,
        /// Event ID cursor — with --before, resume after this event, so events from the
        /// same second are neither repeated nor skipped. Not allowed with --query.
        #[arg(long, requires = "before")]
        before_id: Option<String>,
        /// Maximum number of results to return
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Upvote or downvote a forum post
    Vote {
        /// Event ID of the post to vote on (64-char hex)
        #[arg(long)]
        event: String,
        /// Vote direction: "up" or "down"
        #[arg(long)]
        direction: String,
    },
}

/// `buzz groups`. A group is a named list of people: always open, so anyone
/// in the community can read its name, description and members; only its
/// owners and admins remove others, and by default (`admin_adds` on) only
/// they add people; and agents can never be members.
/// Refused if the relay does not advertise `buzz-groups`.
#[derive(Subcommand)]
pub enum GroupsCmd {
    /// Create a group. You become its owner.
    Create {
        /// Group name
        #[arg(long)]
        name: String,
        /// Group description
        #[arg(long)]
        description: Option<String>,
        /// Person to add as a member (64-char hex pubkey); repeat for several,
        /// at most 32
        #[arg(long)]
        member: Vec<String>,
        /// Only owners and admins add people (default). With `false`, people
        /// join and add others under the channel rules (`join_role`).
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        admin_adds: bool,
        /// What people write after `@` to mention the group: lowercase
        /// letters, digits and `-`, at most 64. Defaults to the group's name.
        /// Refused if the relay does not advertise `buzz-mentionable-groups`.
        #[arg(long)]
        handle: Option<String>,
        /// Let anyone mention the group, notifying its members. Refused if
        /// the relay does not advertise `buzz-mentionable-groups`.
        #[arg(long)]
        mentionable: bool,
    },
    /// List groups in the community
    List {
        /// Only groups you belong to
        #[arg(long)]
        member: bool,
        /// Include archived groups
        #[arg(long)]
        include_archived: bool,
        /// Maximum number of groups to return
        #[arg(long, default_value_t = 500)]
        limit: u32,
    },
    /// Get a group with its members and their roles
    Get {
        /// Group UUID
        #[arg(long)]
        group: String,
    },
    /// Change a group's name, description, handle or whether people can
    /// mention it (owners and admins)
    Update {
        /// Group UUID
        #[arg(long)]
        group: String,
        /// New name
        #[arg(long)]
        name: Option<String>,
        /// New description
        #[arg(long)]
        description: Option<String>,
        /// New handle, what people write after `@` to mention the group:
        /// lowercase letters, digits and `-`, at most 64. Refused if the
        /// relay does not advertise `buzz-mentionable-groups`.
        #[arg(long)]
        handle: Option<String>,
        /// `true` lets anyone mention the group, notifying its members;
        /// `false` stops it. Refused if the relay does not advertise
        /// `buzz-mentionable-groups`.
        #[arg(long, value_name = "BOOL", action = clap::ArgAction::Set)]
        mentionable: Option<bool>,
    },
    /// Add people to a group (owners and admins by default)
    Add {
        /// Group UUID
        #[arg(long)]
        group: String,
        /// Person's pubkey (64-char hex); repeat to add several people
        #[arg(long, required_unless_present = "pubkeys_file")]
        pubkey: Vec<String>,
        /// File with one pubkey per line (`-` reads stdin)
        #[arg(long)]
        pubkeys_file: Option<String>,
        /// Role to give them: `member`, `admin` (can also add and remove
        /// people) or `owner`. Also changes the role of people already in
        /// the group. Without it, new people join with the group's join
        /// role (member unless changed) and people already in the group keep
        /// their role.
        #[arg(long, value_enum)]
        role: Option<GroupRoleArg>,
    },
    /// Remove a person from a group (owners and admins)
    Remove {
        /// Group UUID
        #[arg(long)]
        group: String,
        /// Person's pubkey (64-char hex)
        #[arg(long)]
        pubkey: String,
    },
}

/// A role `buzz groups add --role` gives. Groups hold people only, so the
/// channel roles `guest` and `bot` are not offered.
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum GroupRoleArg {
    Member,
    Admin,
    Owner,
}

impl GroupRoleArg {
    /// The role as `channels add-member --role` names it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Member => "member",
            Self::Admin => "admin",
            Self::Owner => "owner",
        }
    }
}

/// `buzz members`: the member list (kind:39002) of a channel with a
/// membership authority (NIP-MA). Only the authority signs it; the relay
/// applies the newest one it accepts.
#[derive(Subcommand)]
pub enum MembersCmd {
    /// Sign and publish a channel's whole member list as its membership authority
    ///
    /// Every list is the whole list: people left off are removed. Name the
    /// members with the role flags, or start from the channel's current list
    /// with --from-current and change it with role flags and --remove. The
    /// channel type, creator and community come from the channel's kind:39000,
    /// which the authority reads even in a private channel it isn't a member
    /// of (the community from the relay's NIP-11 when an older relay leaves
    /// the tag off); --type, --creator and --community override them. When
    /// this identity created the channel, the list names its own key as the
    /// authority, as NIP-MA requires.
    ///
    /// --hand-off gives the channel to another key, or back to the relay with
    /// `none`. --upgrade, signed by an owner of a channel without an authority,
    /// gives it one. Prints {event_id, accepted, message}.
    #[command(
        after_help = "Examples:\n  buzz members publish --channel <uuid> --owner <hex> --member <hex> --valid-until 7d\n  buzz members publish --channel <uuid> --from-current --member <hex> --remove <hex> --valid-until 7d\n  buzz members publish --channel <uuid> --from-current --valid-until 7d --hand-off <hex>\n  buzz members publish --channel <uuid> --from-current --valid-until 7d --hand-off none\n  buzz members publish --channel <uuid> --from-current --valid-until 7d --upgrade <hex>  # an owner gives the channel an authority"
    )]
    Publish {
        /// Channel UUID
        #[arg(long)]
        channel: String,
        /// Owner pubkey (64-char hex); repeatable. Every list names at least one owner.
        #[arg(long)]
        owner: Vec<String>,
        /// Admin pubkey; repeatable
        #[arg(long)]
        admin: Vec<String>,
        /// Member pubkey; repeatable
        #[arg(long)]
        member: Vec<String>,
        /// Guest pubkey (reads, can't write); repeatable
        #[arg(long)]
        guest: Vec<String>,
        /// Bot pubkey; repeatable
        #[arg(long)]
        bot: Vec<String>,
        /// Writer pubkey (writes, can't read); repeatable
        #[arg(long)]
        writer: Vec<String>,
        /// Start from the channel's newest member list; role flags then set
        /// roles and --remove drops people
        #[arg(long)]
        from_current: bool,
        /// Pubkey to drop from the current list; repeatable
        #[arg(long, requires = "from_current")]
        remove: Vec<String>,
        /// How long a reader outside the relay may rely on this list: a unix
        /// timestamp or a duration like 12h, 7d. Republish before then.
        #[arg(long, value_name = "UNIX|DURATION")]
        valid_until: String,
        /// Hand the channel to this key (64-char hex), or back to the relay
        /// with `none`
        #[arg(long, value_name = "KEY|none", conflicts_with = "upgrade")]
        hand_off: Option<String>,
        /// As an owner of a channel without a membership authority, give it
        /// this one (64-char hex; may be your own key)
        #[arg(long, value_name = "KEY")]
        upgrade: Option<String>,
        /// Override the channel's community UUID instead of taking it from
        /// the relay (with --type and --creator, publish without reading the
        /// channel's kind:39000)
        #[arg(long, value_name = "UUID")]
        community: Option<String>,
        /// Override the channel type from its kind:39000
        #[arg(long = "type", value_parser = ["stream", "forum", "group"])]
        channel_type: Option<String>,
        /// Override the channel's creator (64-char hex) from its kind:39000
        #[arg(long, value_name = "KEY")]
        creator: Option<String>,
    },
}

/// `buzz requests`: in a channel with a membership authority, joins (9021),
/// adds (9000), removals (9001) and leaves (9022) are stored as requests,
/// and the relay answers them `pending:`. The authority decides them.
#[derive(Subcommand)]
pub enum RequestsCmd {
    /// List a channel's pending membership requests
    ///
    /// Prints {complete, events_read, message?, pages_read, reason?, requests:
    /// [{action, content, created_at, kind, pending_confirmed, pubkey,
    /// request_id, role, target_roles, targets}]}, the requests oldest first. Refused for a channel
    /// that names no membership authority.
    ///
    /// The authority of a private channel that its list doesn't name reads
    /// the relay's pending set itself (`pending_confirmed: true`). Anyone who
    /// reads the channel (a member, or anyone in an open channel) reads its
    /// events as they are, so the list is a best effort
    /// (`pending_confirmed: false`, with a note on stderr): requests newer
    /// than the channel's most recent upgrade list that no decision names.
    /// Events the relay applied before an upgrade aren't requests, and the
    /// relay refuses a decision on anything that isn't pending.
    ///
    /// Reads the channel's authority and then its requests, newest first, from
    /// the writer, paging back (up to 20 pages of 500) past requests that are
    /// already settled until it has `--limit` pending ones or the channel has
    /// no more. A read that stops short of the channel's oldest request (the
    /// page cap, or a page of requests all in one second) has complete: false
    /// and a reason ("page_cap" or "same_second") and message in the same
    /// object, with a requests_incomplete warning on stderr as well: older
    /// pending requests may exist.
    #[command(after_help = "Examples:\n  buzz requests list --channel <uuid>")]
    List {
        /// Channel UUID
        #[arg(long)]
        channel: String,
        /// Most pending requests to return [default: 500, max: 500]
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Decide a pending request as the channel's membership authority (kind 9023)
    ///
    /// Give every person the request names one verdict: the requester for a
    /// join or leave, every named person for an add or removal. An approval
    /// cites the list that carries the change: by default your newest list
    /// for the channel, so publish it first with `members publish`. Refused
    /// unless the channel's kind:39000 names this identity as its authority.
    /// Prints {event_id, accepted, message}.
    #[command(
        after_help = "Examples:\n  buzz requests decide --request <id> --approve-all\n  buzz requests decide --request <id> --approve <hex> --decline <hex> --reason \"welcome\"\n  buzz requests decide --request <id> --decline-all\n  buzz requests decide --request <id> --approve <hex> --list <list event id>"
    )]
    Decide {
        /// The request's event id
        #[arg(long)]
        request: String,
        /// Approve this person (64-char hex); repeatable
        #[arg(long, conflicts_with_all = ["approve_all", "decline_all"])]
        approve: Vec<String>,
        /// Decline this person (64-char hex); repeatable
        #[arg(long, conflicts_with_all = ["approve_all", "decline_all"])]
        decline: Vec<String>,
        /// Approve everyone the request names
        #[arg(long, conflicts_with = "decline_all")]
        approve_all: bool,
        /// Decline everyone the request names
        #[arg(long)]
        decline_all: bool,
        /// The event id of your list that carries the approved changes
        /// [default: your newest list for the channel]
        #[arg(long)]
        list: Option<String>,
        /// Reason, sent as the decision's content
        #[arg(long)]
        reason: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum ChannelsCmd {
    /// List channels visible to the current identity
    #[command(
        after_help = "Examples:\n  buzz channels list\n  buzz channels list --visibility open\n  buzz channels list --member --include-archived"
    )]
    List {
        /// Filter by visibility
        #[arg(long, value_enum)]
        visibility: Option<ChannelVisibility>,
        /// Only show channels where the current identity is a member
        #[arg(long, default_value_t = false)]
        member: bool,
        /// Include archived channels in results
        #[arg(long, default_value_t = false)]
        include_archived: bool,
        /// Maximum number of channels to return [default: 500]
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Unread message counts from your synced read state (read-only)
    #[command(
        after_help = "Examples:\n  buzz channels unread\n  buzz channels unread --channel <uuid> --channel <uuid>\n  buzz channels unread --limit 20\n\nOutput: [{channel_id, name, last_read_at, unread_count, capped}]. `capped: true` means unread_count is a lower bound. When more channels exist than --limit (at most 200), the rest are listed in a stderr warning count and not counted. Fails if a read-state slot cannot be decrypted or decoded."
    )]
    Unread {
        /// Count only these channels (repeatable, at most 200). Default: every
        /// non-archived channel you are a member of
        #[arg(long)]
        channel: Vec<String>,
        /// Most channels to count [default: 200, max: 200]
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Get details for a single channel
    Get {
        /// Channel UUID
        #[arg(long)]
        channel: String,
    },
    /// Search channels by human-readable name
    #[command(
        after_help = "Examples:\n  buzz channels search --query composer\n  buzz channels search --query buzz-chat-composer --exact\n  buzz channels search --query design --include-archived"
    )]
    Search {
        /// Search query (case-insensitive substring of channel name)
        #[arg(long)]
        query: String,
        /// Require an exact case-insensitive match instead of substring
        #[arg(long, default_value_t = false)]
        exact: bool,
        /// Include archived channels in results
        #[arg(long, default_value_t = false)]
        include_archived: bool,
        /// Maximum number of channel-metadata events to fetch from the relay
        #[arg(long, default_value_t = 1000)]
        limit: u32,
    },
    /// Create a new channel
    #[command(
        after_help = "Examples:\n  buzz channels create --name general --type stream --visibility open\n  buzz channels create --name design --type forum --visibility open --description \"Design discussions\"\n  buzz channels create --name standup --type stream --visibility open --ttl 3600  # ephemeral, archived after 1h idle\n  buzz channels create --name project-x --template \"Buzz Team\"  # type/visibility/canvas/roster from the template; explicit flags override\n  buzz channels create --name notes --type stream --visibility private --unlisted  # never listed, even after it is made open\n  buzz channels create --name leads --type stream --visibility open --admin-adds  # only owners and admins add people\n  buzz channels create --name ops --type stream --visibility private --membership-authority <hex>  # members set by that key's signed list"
    )]
    Create {
        /// Channel name
        #[arg(long)]
        name: String,
        /// Channel type. Required unless --template supplies one.
        #[arg(long = "type", value_enum, required_unless_present = "template")]
        channel_type: Option<ChannelType>,
        /// Channel visibility. Required unless --template supplies one.
        #[arg(long, value_enum, required_unless_present = "template")]
        visibility: Option<ChannelVisibility>,
        /// Channel description
        #[arg(long)]
        description: Option<String>,
        /// Make the channel temporary/ephemeral: idle lifetime in seconds. If
        /// omitted, the channel is permanent. The relay archives it once this
        /// many seconds pass without a new message.
        #[arg(long, value_name = "SECONDS")]
        ttl: Option<i64>,
        /// Create the channel unlisted: left out of channel lists for people
        /// who are not members. Anyone can still read and join an unlisted
        /// open channel by its id. Change it later with `channels update
        /// --unlisted`. Refused if the relay does not advertise
        /// `buzz-unlisted-channels`.
        #[arg(long)]
        unlisted: bool,
        /// Let only owners and admins add people: nobody else can add
        /// anyone, and nobody can join on their own. Change it later with
        /// `channels update --admin-adds`. Refused if the relay does not
        /// advertise `buzz-admin-adds`.
        #[arg(long)]
        admin_adds: bool,
        /// Apply a desktop-local channel template by name (case-insensitive):
        /// supplies default type/visibility/description/canvas, and resolves
        /// its agent roster against the relay to add as members.
        #[arg(long)]
        template: Option<String>,
        /// Override the channel-templates.json path (default: the desktop
        /// app's prod app-data dir). Mainly for the dev store or testing.
        #[arg(long, value_name = "PATH")]
        templates_file: Option<String>,
        /// Give the channel a membership authority (NIP-MA): this key
        /// (64-char hex; your own to be the authority yourself) signs its
        /// member list, and joins and adds become requests it decides. The
        /// channel starts with no members, you included, until the authority
        /// publishes a list (`members publish`). Refused if the relay does
        /// not advertise `buzz-membership-authority`.
        #[arg(long, value_name = "KEY", conflicts_with_all = ["template", "admin_adds"])]
        membership_authority: Option<String>,
    },
    /// Update channel name, description, visibility, join role, unlisted, admin-only adds, auto-join, or ephemeral TTL
    #[command(
        after_help = "Examples:\n  buzz channels update --channel <uuid> --name general\n  buzz channels update --channel <uuid> --visibility open\n  buzz channels update --channel <uuid> --visibility private\n  buzz channels update --channel <uuid> --join-role guest\n  buzz channels update --channel <uuid> --visibility open --unlisted true\n  buzz channels update --channel <uuid> --admin-adds true\n  buzz channels update --channel <uuid> --auto-join true"
    )]
    Update {
        /// Channel UUID
        #[arg(long)]
        channel: String,
        /// New channel name
        #[arg(long)]
        name: Option<String>,
        /// New channel description
        #[arg(long)]
        description: Option<String>,
        /// New channel visibility
        #[arg(long, value_enum)]
        visibility: Option<ChannelVisibility>,
        /// Make the channel ephemeral (or change its lifetime): seconds until
        /// the relay archives it after the last message. Conflicts with --no-ttl.
        #[arg(long, value_name = "SECONDS", conflicts_with = "no_ttl")]
        ttl: Option<i64>,
        /// Clear an existing TTL, making the channel permanent.
        #[arg(long)]
        no_ttl: bool,
        /// The role a new person gets when nobody picks one. `guest` on an
        /// open channel makes an announce channel: people who join can read
        /// but not write. Does not change existing members. Owner/admin only.
        #[arg(long, value_enum)]
        join_role: Option<ChannelJoinRoleArg>,
        /// Leave the channel out of channel lists for people who are not
        /// members (`true`), or list it again (`false`). Anyone can still read
        /// and join an unlisted open channel by its id. Matters only while the
        /// channel is open. Owner/admin only. `true` is refused if the relay
        /// does not advertise `buzz-unlisted-channels`.
        #[arg(long, value_name = "BOOL", action = clap::ArgAction::Set)]
        unlisted: Option<bool>,
        /// Let only owners and admins add people (`true`): nobody else can
        /// add anyone or change a role, and nobody can join on their own.
        /// `false` restores the usual rules. Owner/admin only. `true` is
        /// refused if the relay does not advertise `buzz-admin-adds`.
        #[arg(long, value_name = "BOOL", action = clap::ArgAction::Set)]
        admin_adds: Option<bool>,
        /// Whether the relay joins every new community member into this
        /// channel (a default channel). Relay owner/admin only; accepted only
        /// on an open, unarchived stream channel.
        #[arg(long, value_name = "true|false")]
        auto_join: Option<bool>,
    },
    /// Set the channel topic
    Topic {
        /// Channel UUID
        #[arg(long)]
        channel: String,
        /// New topic text
        #[arg(long)]
        topic: String,
    },
    /// Set the channel purpose
    Purpose {
        /// Channel UUID
        #[arg(long)]
        channel: String,
        /// New purpose text
        #[arg(long)]
        purpose: String,
    },
    /// Join a channel
    Join {
        /// Channel UUID
        #[arg(long)]
        channel: String,
    },
    /// Leave a channel
    Leave {
        /// Channel UUID
        #[arg(long)]
        channel: String,
    },
    /// Archive a channel
    Archive {
        /// Channel UUID
        #[arg(long)]
        channel: String,
    },
    /// Unarchive a channel
    Unarchive {
        /// Channel UUID
        #[arg(long)]
        channel: String,
    },
    /// Delete a channel permanently
    Delete {
        /// Channel UUID
        #[arg(long)]
        channel: String,
    },
    /// List members of a channel
    Members {
        /// Channel UUID
        #[arg(long)]
        channel: String,
    },
    /// Add members to a channel
    ///
    /// People are sent in events of up to 100 each, in order. People who are
    /// already members are not skipped: `--role` also changes their role.
    /// Unless exactly one `--pubkey` is given, it prints a report; `unknown`
    /// lists people whose outcome is uncertain (no per-person result, or a
    /// lost receipt), so check them before retrying.
    #[command(name = "add-member")]
    AddMember {
        /// Channel UUID
        #[arg(long)]
        channel: String,
        /// Member pubkey (64-char hex); repeat to add several people
        #[arg(long, required_unless_present = "pubkeys_file")]
        pubkey: Vec<String>,
        /// File with one member pubkey per line (`-` reads stdin)
        #[arg(long)]
        pubkeys_file: Option<String>,
        /// Role for everyone added (owner, admin, member, guest, bot, writer);
        /// also changes the role of people who are already members. `writer`
        /// can post, reply and react in the channel but cannot read it; only
        /// owners and admins grant it. A writer's key reads nothing, so in a
        /// private channel every command that reads first fails for it:
        /// `messages send` with an `@` in the text, `--mention` or
        /// `--reply-to` (each reads the member list or the parent event),
        /// `messages edit`, `messages delete` and `reactions remove`
        /// (each looks up an event), and `reactions add` sends no `p` tag for
        /// the target's author. A plain `messages send` works. See the
        /// Writer role section of NOSTR.md.
        #[arg(long)]
        role: Option<String>,
    },
    /// Remove a member from a channel
    #[command(name = "remove-member")]
    RemoveMember {
        /// Channel UUID
        #[arg(long)]
        channel: String,
        /// Member pubkey (64-char hex)
        #[arg(long)]
        pubkey: String,
    },
    /// Set your channel addition policy
    #[command(name = "set-add-policy")]
    SetAddPolicy {
        /// Policy: anyone | owner_only | nobody
        #[arg(long)]
        policy: String,
    },
}

#[derive(Subcommand)]
pub enum CanvasCmd {
    /// Get the canvas document for a channel
    Get {
        /// Channel UUID
        #[arg(long)]
        channel: String,
        /// Fetch a specific historical revision by event ID (64-char hex);
        /// defaults to the current head
        #[arg(long)]
        revision: Option<String>,
    },
    /// Set (replace) the canvas document for a channel
    Set {
        /// Channel UUID
        #[arg(long)]
        channel: String,
        /// Canvas content (markdown; use '-' to read from stdin)
        #[arg(long)]
        content: String,
        /// Replace only if this revision (64-char hex event ID) is still the
        /// head, or `none` to create only when no canvas exists. Take it from
        /// `canvas history --limit 1` and read that revision with
        /// `canvas get --revision`. A moved head exits 5 (conflict). Without
        /// it, set replaces whatever is current.
        #[arg(long)]
        expected: Option<String>,
    },
    /// List canvas revision history for a channel, newest first
    History {
        /// Channel UUID
        #[arg(long)]
        channel: String,
        /// Maximum number of revisions to return (1–10000)
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=10_000))]
        limit: u32,
    },
    /// Restore the canvas to a previous revision by re-publishing its content
    Restore {
        /// Channel UUID
        #[arg(long)]
        channel: String,
        /// Revision event ID to restore (64-char hex)
        #[arg(long)]
        revision: String,
    },
}

#[derive(Subcommand)]
pub enum ReactionsCmd {
    /// Add an emoji reaction to a message
    Add {
        /// Event ID (64-char hex)
        #[arg(long)]
        event: String,
        /// Emoji character (e.g. '👍') or custom emoji shortcode
        #[arg(long)]
        emoji: String,
        /// Image URL for a custom emoji reaction; when set, content becomes `:shortcode:`
        #[arg(long = "emoji-url")]
        emoji_url: Option<String>,
    },
    /// Remove an emoji reaction from a message
    Remove {
        /// Event ID (64-char hex)
        #[arg(long)]
        event: String,
        /// Emoji character to remove
        #[arg(long)]
        emoji: String,
    },
    /// List reactions on a message
    Get {
        /// Event ID (64-char hex)
        #[arg(long)]
        event: String,
    },
}

#[derive(Subcommand)]
pub enum SidebarCmd {
    /// List, create, and arrange your channel sections (synced with Buzz desktop)
    ///
    /// Each edit reads your current sections and publishes the full result.
    /// Concurrent edits from another CLI run or another client can overwrite
    /// each other, and the last publish wins.
    #[command(subcommand)]
    Sections(SidebarSectionsCmd),
    /// List and set how each sidebar group is sorted (synced with Buzz desktop)
    #[command(subcommand)]
    Sort(SidebarSortCmd),
    /// List, star, and unstar your channels (synced with Buzz desktop)
    #[command(subcommand)]
    Stars(SidebarChannelFlagCmd),
    /// List, mute, and unmute your channels (synced with Buzz desktop)
    #[command(subcommand)]
    Mutes(SidebarChannelFlagCmd),
    /// List, pin, and unpin your sidebar projects (synced with Buzz desktop)
    #[command(subcommand)]
    Projects(SidebarProjectsCmd),
}

/// How a sidebar group orders its channels.
#[derive(Clone, Copy, clap::ValueEnum)]
pub enum SidebarSortMode {
    /// By name, A to Z
    Alpha,
    /// By last message, newest first
    Recent,
}

/// `--group` takes `starred`, `channels`, `forums`, `dms`, `section:<id>`, or
/// the name of a section.
#[derive(Subcommand)]
pub enum SidebarSortCmd {
    /// List the groups that have a sort mode set
    List,
    /// Sort a group by name or by recent activity
    Set {
        /// Group to sort
        #[arg(long)]
        group: String,
        /// Sort mode
        #[arg(long, value_enum)]
        mode: SidebarSortMode,
    },
    /// Return a group to the default sort (alpha)
    Reset {
        /// Group to reset
        #[arg(long)]
        group: String,
    },
}

/// Shared by `sidebar stars` and `sidebar mutes`.
#[derive(Subcommand)]
pub enum SidebarChannelFlagCmd {
    /// List the channels that are set
    List,
    /// Set one or more channels
    Add {
        /// Channel UUID (repeatable)
        #[arg(long = "channel", required = true)]
        channels: Vec<String>,
    },
    /// Clear one or more channels
    Remove {
        /// Channel UUID (repeatable)
        #[arg(long = "channel", required = true)]
        channels: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum SidebarProjectsCmd {
    /// List the projects pinned to your sidebar
    List,
    /// Pin one or more projects
    Add {
        /// Project address `30621:<owner-pubkey>:<d-tag>` (repeatable)
        #[arg(long = "project", required = true)]
        projects: Vec<String>,
    },
    /// Unpin one or more projects
    Remove {
        /// Project address `30621:<owner-pubkey>:<d-tag>` (repeatable)
        #[arg(long = "project", required = true)]
        projects: Vec<String>,
    },
}

/// `--section` takes a section id, or a section name that is unique.
#[derive(Subcommand)]
pub enum SidebarSectionsCmd {
    /// List your sections and the channels assigned to each one
    List,
    /// Create a section at the end of your sidebar
    Create {
        /// Section name
        #[arg(long)]
        name: String,
        /// Emoji shown next to the section name
        #[arg(long)]
        icon: Option<String>,
    },
    /// Rename a section or change its icon
    Update {
        /// Section id or unique name
        #[arg(long)]
        section: String,
        /// New section name
        #[arg(long)]
        name: Option<String>,
        /// New emoji icon
        #[arg(long, conflicts_with = "clear_icon")]
        icon: Option<String>,
        /// Remove the section icon
        #[arg(long, default_value_t = false)]
        clear_icon: bool,
    },
    /// Delete a section; its channels return to the default channel list
    Delete {
        /// Section id or unique name
        #[arg(long)]
        section: String,
    },
    /// Put sections in order; unlisted sections keep their order after them
    Reorder {
        /// Section id or unique name, in the new order (repeatable)
        #[arg(long = "section", required = true)]
        sections: Vec<String>,
    },
    /// Move one or more channels into a section
    Move {
        /// Channel UUID (repeatable)
        #[arg(long = "channel", required = true)]
        channels: Vec<String>,
        /// Section id or unique name
        #[arg(long)]
        section: String,
    },
    /// Return one or more channels to the default channel list
    Unassign {
        /// Channel UUID (repeatable)
        #[arg(long = "channel", required = true)]
        channels: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum EmojiCmd {
    /// List the workspace custom emoji palette (union of every member's set)
    List,
    /// Add or update a custom emoji in your own set
    Set {
        /// Emoji shortcode, without surrounding colons
        #[arg(long)]
        shortcode: String,
        /// Image URL for the emoji
        #[arg(long)]
        url: String,
    },
    /// Remove a custom emoji from your own set
    Rm {
        /// Emoji shortcode, without surrounding colons
        #[arg(long)]
        shortcode: String,
    },
    /// Export custom emojis to stdout or a file
    Export {
        /// Write JSON to this file path instead of stdout
        #[arg(long)]
        file: Option<String>,
        /// Export your own set (default) or the full workspace palette
        #[arg(long, value_enum, default_value = "own")]
        scope: EmojiScope,
    },
    /// Import custom emojis from stdin or a file into your own set
    Import {
        /// Read JSON from this file path instead of stdin
        #[arg(long)]
        file: Option<String>,
        /// Replace your entire set instead of merging
        #[arg(long, default_value_t = false)]
        replace: bool,
        /// Print what would be published without writing
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
pub enum GifsCmd {
    /// Search or browse trending GIFs via the relay's KLIPY proxy.
    ///
    /// Omitting --query returns trending GIFs. The output is a JSON array of
    /// GIF objects; paste the `cdn_url` field directly into
    /// `buzz messages send --content` to share a GIF.
    Search {
        /// Search text; omit or leave empty for trending
        #[arg(long)]
        query: Option<String>,
        /// BCP 47 locale for provider results (default: $LANG or en_US)
        #[arg(long)]
        locale: Option<String>,
    },
    /// Report a selected GIF to the provider so it enters your Recents.
    ///
    /// The slug is the provider identifier in the search result objects.
    Share {
        /// Provider GIF slug from a search result
        #[arg(long)]
        slug: String,
    },
}

#[derive(Subcommand)]
pub enum DmsCmd {
    /// List direct message conversations
    List {
        /// Maximum number of results to return
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Open a new direct message with one or more users
    Open {
        /// User pubkey(s) to DM (64-char hex). A DM holds at most 9 people,
        /// you included; agents do not count.
        #[arg(long = "pubkey")]
        pubkeys: Vec<String>,
    },
    /// Add a member to an existing DM conversation
    AddMember {
        /// DM conversation UUID
        #[arg(long)]
        channel: String,
        /// User pubkey to add (64-char hex)
        #[arg(long)]
        pubkey: String,
        /// Add them to this DM with its history, instead of starting a new DM
        /// of its people and them (agents stay behind). A person added to a DM of one person and their agents
        /// always starts a new DM. Agents cannot use this.
        #[arg(long)]
        include_history: bool,
    },
    /// Hide a DM conversation from your DM list
    Hide {
        /// DM conversation UUID
        #[arg(long)]
        channel: String,
    },
}

#[derive(Subcommand)]
pub enum UsersCmd {
    /// Look up user profiles by pubkey or name. Where the community
    /// advertises verified profiles, a person's relay-verified username, full
    /// name and issuer appear in a `verified` object
    Get {
        /// User pubkey(s) to look up (64-char hex). Omit for your own profile
        #[arg(long = "pubkey")]
        pubkeys: Vec<String>,
        /// Search by display name (case-insensitive substring match). Where
        /// verified profiles are advertised: profile or verified name, by word prefix
        #[arg(long = "name")]
        name: Option<String>,
        /// Scope an exact-name agent lookup to its owner (`me`, hex, or npub)
        #[arg(long = "owner", requires = "name")]
        owner: Option<String>,
        /// Keep archived identities in `--name` results (marked `"archived": true`).
        /// `--pubkey` lookups always return and mark them
        #[arg(long = "include-archived", requires = "name")]
        include_archived: bool,
    },
    /// Update the current identity's profile
    #[command(name = "set-profile")]
    SetProfile {
        /// Display name
        #[arg(long)]
        name: Option<String>,
        /// Avatar URL
        #[arg(long)]
        avatar: Option<String>,
        /// Bio / about text
        #[arg(long)]
        about: Option<String>,
        /// NIP-05 identifier (e.g. user@example.com)
        #[arg(long)]
        nip05: Option<String>,
    },
    /// Get presence status for users
    Presence {
        /// Comma-separated pubkeys (64-char hex)
        #[arg(long)]
        pubkeys: String,
    },
    /// Set your presence status (online/away/offline)
    #[command(name = "set-presence")]
    SetPresence {
        /// Presence status
        #[arg(long, value_enum)]
        status: PresenceStatus,
    },
    /// Set your user status (NIP-38 kind:30315 — the "status" line on your profile)
    #[command(name = "set-status")]
    SetStatus {
        /// Status text (required unless --clear)
        #[arg(long, required_unless_present = "clear")]
        text: Option<String>,
        /// Optional emoji shown before the status text
        #[arg(long)]
        emoji: Option<String>,
        /// Remove your status entirely
        #[arg(long, conflicts_with_all = ["text", "emoji", "expires"])]
        clear: bool,
        /// Clear the status automatically: a future unix timestamp or a
        /// duration such as 30m, 2h, 1d, 1w
        #[arg(long)]
        expires: Option<String>,
    },
    /// Read user statuses (NIP-38 kind:30315); expired or cleared statuses are omitted
    Status {
        /// Pubkey (hex or npub) or exact display name (repeatable, max 100; default: you)
        #[arg(long = "pubkey")]
        pubkeys: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum WorkflowsCmd {
    /// List workflows in a channel
    List {
        /// Channel UUID
        #[arg(long)]
        channel: String,
    },
    /// Get details for a single workflow
    Get {
        /// Workflow UUID
        #[arg(long)]
        workflow: String,
    },
    /// Create a workflow from a YAML definition
    Create {
        /// Channel UUID
        #[arg(long)]
        channel: String,
        /// Workflow YAML definition
        #[arg(long)]
        yaml: String,
    },
    /// Update a workflow's YAML definition
    Update {
        /// Channel UUID the workflow belongs to
        #[arg(long)]
        channel: String,
        /// Workflow UUID
        #[arg(long)]
        workflow: String,
        /// Updated workflow YAML definition
        #[arg(long)]
        yaml: String,
    },
    /// Delete a workflow
    Delete {
        /// Workflow UUID
        #[arg(long)]
        workflow: String,
    },
    /// Trigger a workflow run
    #[command(
        after_help = "Examples:\n  buzz workflows trigger --workflow <UUID>\n  buzz workflows trigger --workflow <UUID> --inputs '{\"key\":\"value\"}'"
    )]
    Trigger {
        /// Workflow UUID
        #[arg(long)]
        workflow: String,
        /// JSON object of input variables passed to the workflow as event content
        #[arg(long)]
        inputs: Option<String>,
    },
    /// List runs for a workflow
    Runs {
        /// Workflow UUID
        #[arg(long)]
        workflow: String,
        /// Maximum number of results to return
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Approve or deny a workflow step
    #[command(
        after_help = "Examples:\n  buzz workflows approve --token <UUID>\n  buzz workflows approve --token <UUID> --approved false --note \"needs revision\""
    )]
    Approve {
        /// The approval token UUID (from the approval request)
        #[arg(long)]
        token: String,
        /// Approve (true) or deny (false) the step
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        approved: bool,
        /// Optional note to include with the approval/denial
        #[arg(long)]
        note: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum HuddlesCmd {
    /// List a channel's huddles with their state and start/end times
    List {
        /// Channel UUID the huddles were started in
        #[arg(long)]
        channel: String,
        /// Only huddles that are still active
        #[arg(long)]
        active: bool,
        /// Maximum number of huddles to return, newest first
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=200))]
        limit: u32,
    },
    /// Show who is currently in a huddle
    Participants {
        /// Channel UUID the huddle was started in
        #[arg(long)]
        channel: String,
        /// Huddle ID (the `huddle` field of `huddles list`)
        #[arg(long)]
        huddle: String,
    },
}

#[derive(Subcommand)]
pub enum FeedCmd {
    /// Get recent activity feed entries
    Get {
        /// Unix timestamp — return entries after this time
        #[arg(long)]
        since: Option<i64>,
        /// Maximum number of results to return
        #[arg(long)]
        limit: Option<u32>,
        /// Comma-separated feed types to include: mentions, needs_action, activity, agent_activity
        #[arg(long)]
        types: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum SocialCmd {
    /// Publish a text note (NIP-01 kind:1)
    #[command(name = "publish")]
    PublishNote {
        /// Text content of the note.
        #[arg(long)]
        content: String,
        /// 64-char hex event ID to reply to.
        #[arg(long)]
        reply_to: Option<String>,
    },
    /// Set your contact list (NIP-02 kind:3)
    #[command(name = "set-contacts")]
    SetContactList {
        /// JSON array of contacts: [{"pubkey":"hex","relay_url":"...","petname":"..."}]
        #[arg(long)]
        contacts: String,
    },
    /// Get a single event by ID
    #[command(name = "event")]
    GetEvent {
        /// 64-char hex event ID.
        #[arg(long)]
        event: String,
    },
    /// Get recent notes published by a user
    #[command(name = "notes")]
    GetUserNotes {
        /// 64-char hex pubkey of the author.
        #[arg(long)]
        pubkey: String,
        /// Maximum number of notes to return (default 50, max 100).
        #[arg(long)]
        limit: Option<u32>,
        /// Unix timestamp cursor — return notes created before this time.
        #[arg(long)]
        before: Option<i64>,
        /// Event ID cursor — return notes created before this event (composite pagination with --before).
        #[arg(long)]
        before_id: Option<String>,
    },
    /// Get a user's contact list
    #[command(name = "contacts")]
    GetContactList {
        /// 64-char hex pubkey.
        #[arg(long)]
        pubkey: String,
    },
    /// Publish a NIP-51/NIP-65 social list or set.
    #[command(name = "set-list")]
    SetList {
        /// Supported kind: 10000, 10001, 10002, 10003, 30000, or 30003.
        #[arg(long)]
        kind: u16,
        /// JSON array of Nostr tags, e.g. [["p","<hex>"],["d","friends"]].
        #[arg(long)]
        tags: String,
        /// Event content.
        #[arg(long, default_value = "")]
        content: String,
    },
    /// Get NIP-51/NIP-65 social lists or sets by author and kind.
    #[command(name = "list")]
    GetList {
        /// 64-char hex pubkey of the author.
        #[arg(long)]
        pubkey: String,
        /// Supported kind: 10000, 10001, 10002, 10003, 30000, or 30003.
        #[arg(long)]
        kind: u32,
        /// Optional d-tag for parameterized replaceable sets.
        #[arg(long)]
        d_tag: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum NotesCmd {
    /// Create or update a note. Idempotent upsert keyed by `(me, --name)`.
    ///
    /// `published_at` is preserved on edits (only set on first create).
    /// `--title` is required on first create; on subsequent edits the existing
    /// title is carried forward when `--title` is omitted, and `--title ""`
    /// explicitly clears it.
    #[command(
        after_help = "Examples:\n  echo '# Hello' | buzz notes set --name hello --title 'Hello' --content -\n  buzz notes set --name hello --tag onboarding --content - < draft.md"
    )]
    Set {
        /// Slug — becomes the `d` tag. `[a-z0-9._-]{1,80}`.
        #[arg(long)]
        name: String,
        /// Note title (NIP-23 `title` tag). Required on first create; omit to carry; `""` to clear.
        #[arg(long)]
        title: Option<String>,
        /// Short summary (NIP-23 `summary` tag). Omit to carry; `""` to clear.
        #[arg(long)]
        summary: Option<String>,
        /// Topic tag (NIP-23 `t` tag). May be repeated. Replaces (not merges) existing tags on edit; omit to carry forward.
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// Clear all `t` tags on update. Mutually exclusive with `--tag`.
        /// Without this and without `--tag`, existing tags are carried forward.
        #[arg(long, default_value_t = false)]
        clear_tags: bool,
        /// Markdown body. Use `-` to read from stdin.
        #[arg(long)]
        content: String,
        /// Allow committing an empty body (refused by default to catch upstream pipeline failures).
        #[arg(long, default_value_t = false)]
        allow_empty: bool,
    },
    /// Read a note by `--naddr` (exact) or `--name <slug>` (cross-author lookup).
    Get {
        /// NIP-19 `naddr1…` or `30023:<pubkey>:<slug>` coordinate. Mutually exclusive with `--name`.
        #[arg(long)]
        naddr: Option<String>,
        /// Slug to look up across authors. Mutually exclusive with `--naddr`.
        #[arg(long)]
        name: Option<String>,
        /// Disambiguate `--name` to a specific author (hex pubkey, display name, or `me`).
        #[arg(long)]
        author: Option<String>,
        /// On an ambiguous `--name` (multiple authors), pick the most recently updated note
        /// instead of erroring. Mutually exclusive with `--author` and `--naddr`.
        #[arg(long, default_value_t = false)]
        latest: bool,
        /// Print only the markdown body, not the full event JSON.
        #[arg(long, default_value_t = false)]
        content_only: bool,
    },
    /// List notes. Defaults to your own.
    Ls {
        /// Hex pubkey, display name, `me`, or `all`.
        #[arg(long, default_value = "me")]
        author: Option<String>,
        /// Filter by NIP-23 `t` tag.
        #[arg(long)]
        tag: Option<String>,
        /// Max results (default 50, hard cap 200).
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Delete one of your own notes via NIP-09 (kind:5).
    ///
    /// Emits an a-tag-only deletion targeting the addressable coordinate
    /// `30023:<pubkey>:<slug>` (no `e` tag — an `e` tag would route around the
    /// relay's coordinate soft-delete and leave the note alive). Read-before-
    /// write gives a clean NotFound when there's nothing to delete.
    Rm {
        /// Slug of the note to delete. Only your own notes can be removed.
        #[arg(long)]
        name: String,
    },
}

#[derive(Subcommand)]
pub enum GovCmd {
    /// Read or publish the community floor
    #[command(subcommand)]
    Floor(GovernanceDocumentCmd),
    /// Read or publish trusted check identities
    #[command(subcommand)]
    Trusted(GovernanceDocumentCmd),
}

#[derive(Subcommand)]
pub enum GovernanceDocumentCmd {
    /// Read the signed current head (or authenticated absence)
    Get,
    /// Replace the whole document at an exact head
    Set {
        /// JSON document file
        #[arg(long)]
        file: std::path::PathBuf,
        /// Current event ID, or 'absent' for first publication
        #[arg(long)]
        expected: String,
    },
}

#[derive(clap::Args)]
pub struct RepoGovernanceArgs {
    /// Exact 30617:<owner-pubkey>:<repository-id> coordinate
    #[arg(long)]
    repo: String,
    #[command(subcommand)]
    command: GovernanceDocumentCmd,
}

#[derive(clap::Args)]
pub struct RepoGrantArgs {
    /// Exact 30617:<owner-pubkey>:<repository-id> coordinate
    #[arg(long, required_unless_present = "all", conflicts_with = "all")]
    repo: Option<String>,
    /// Every repository in this community you can act in
    #[arg(long)]
    all: bool,
    /// Agent's lowercase hexadecimal public key (you must be its recorded owner)
    #[arg(long)]
    agent: String,
    /// Maximum Git authority (each level includes the levels below it)
    #[arg(long, value_parser = ["read", "push", "manage"])]
    git: String,
    /// Duration such as 30m, 2h, or 7d; omit for no expiry (a floor
    /// max_grant_seconds requires one within it)
    #[arg(long = "for")]
    duration: Option<String>,
}

#[derive(clap::Args)]
pub struct RepoRevokeArgs {
    /// The coordinate the grant covers
    #[arg(long, required_unless_present = "all", conflicts_with = "all")]
    repo: Option<String>,
    /// The grant covers every repository in this community
    #[arg(long)]
    all: bool,
    /// The grant's ID: its granting event ID, as listed
    #[arg(long)]
    grant: String,
}

#[derive(Subcommand)]
pub enum ReposCmd {
    /// Read current governance and legacy protection policy with source heads
    Effective {
        /// Original repository coordinate (30617:author:name)
        #[arg(long)]
        repo: String,
    },
    /// Read recorded Git successes and refusals under current repository access
    Receipts {
        /// Original repository coordinate (30617:author:name)
        #[arg(long)]
        repo: String,
        /// Exclusive audit sequence cursor from the previous page
        #[arg(long)]
        before: Option<i64>,
        /// Maximum receipts per page (1..200)
        #[arg(long, default_value_t = 30)]
        limit: u32,
    },
    /// Read or replace additional repository rules
    Rules(RepoGovernanceArgs),
    /// Read or replace protected labels (community admin required)
    Labels(RepoGovernanceArgs),
    /// Grant your agent Git access to one repository, or every one here
    Grant(RepoGrantArgs),
    /// Revoke a grant (its issuer, a repository admin, or for --all a community admin)
    Revoke(RepoRevokeArgs),
    /// List live grants that reach a repository
    Grants {
        /// Original repository coordinate (30617:author:name)
        #[arg(long)]
        repo: String,
    },
    /// Announce a git repository (NIP-34)
    Create {
        /// Repository identifier: [a-zA-Z0-9._-]{1,64}
        #[arg(long)]
        id: String,
        /// Human-readable display name
        #[arg(long)]
        name: Option<String>,
        /// Repository description
        #[arg(long)]
        description: Option<String>,
        /// Clone URL(s) — can be specified multiple times
        #[arg(long = "clone")]
        clone_urls: Vec<String>,
        /// Web browsing URL
        #[arg(long)]
        web: Option<String>,
        /// Preferred Nostr relay(s) for repo discovery — can be specified multiple times
        #[arg(long = "nostr-relay")]
        relays: Vec<String>,
        /// Channel UUID to bind the repo to. The `buzz-channel` tag is the
        /// git ACL: without it the relay 404s every clone/fetch/push until
        /// the author runs `buzz repos bind` (issue #3527).
        #[arg(long)]
        channel: Option<String>,
    },
    /// Get a repository announcement
    Get {
        /// Repository identifier (d-tag)
        #[arg(long)]
        id: String,
        /// Owner pubkey (64-char hex). Omit to match any owner.
        #[arg(long)]
        owner: Option<String>,
    },
    /// List repository announcements
    List {
        /// Owner pubkey (64-char hex). Omit for your repos.
        #[arg(long)]
        owner: Option<String>,
        /// Maximum number of results
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Bind (or rebind) one of your repositories to a channel.
    ///
    /// The relay authorizes clone/fetch/push by membership in the bound
    /// channel. A repo announced without a `buzz-channel` tag (e.g. by a
    /// vanilla NIP-34 client) returns 404 for everyone until its author binds
    /// it here. Moving a bound repo is a governed bind: you must be an admin
    /// of both its channel and the new one.
    Bind {
        /// Repository identifier (d-tag).
        #[arg(long)]
        id: String,
        /// Channel UUID to bind.
        #[arg(long)]
        channel: String,
    },
    /// Manage branch and tag protection rules on one of your repositories.
    #[command(subcommand)]
    Protect(ReposProtectCmd),
    /// Inspect or change the relay-hosted repository's default branch.
    #[command(subcommand)]
    DefaultBranch(ReposDefaultBranchCmd),
}

/// Commands for the authoritative Git default branch, not announcement metadata.
#[derive(Subcommand)]
pub enum ReposDefaultBranchCmd {
    /// Read the default branch and observed manifest version.
    Get {
        /// Repository identifier.
        #[arg(long)]
        id: String,
        /// Repository owner (64-char hex). Defaults to your signing identity.
        #[arg(long)]
        owner: Option<String>,
    },
    /// Select an existing branch without moving or deleting any refs.
    Set {
        /// Repository identifier.
        #[arg(long)]
        id: String,
        /// Repository owner (64-char hex). Defaults to your signing identity.
        #[arg(long)]
        owner: Option<String>,
        /// Short branch name, e.g. main or release/v1 (not refs/heads/main).
        #[arg(long)]
        branch: String,
        /// Manifest digest returned by get. Omit to read it before updating.
        #[arg(long)]
        expected_manifest: Option<String>,
    },
}

/// Commands for inspecting and changing repository protection rules.
#[derive(Subcommand)]
pub enum ReposProtectCmd {
    /// List the repository's protection rules.
    List {
        /// Repository identifier (d-tag).
        #[arg(long)]
        id: String,
    },
    /// Create or replace the rule for an exact ref pattern.
    Set {
        /// Repository identifier (d-tag).
        #[arg(long)]
        id: String,
        /// Full ref pattern, such as refs/heads/main or refs/heads/*.
        #[arg(long = "ref")]
        ref_pattern: String,
        /// Minimum role allowed to push.
        #[arg(long)]
        push: Option<RepoPushRole>,
        /// Reject non-fast-forward updates.
        #[arg(long, default_value_t = false)]
        no_force_push: bool,
        /// Reject deletion of matching refs.
        #[arg(long, default_value_t = false)]
        no_delete: bool,
        /// Require the NIP-34 patch workflow instead of direct pushes.
        #[arg(long, default_value_t = false)]
        require_patch: bool,
    },
    /// Remove every protection rule for an exact ref pattern.
    Remove {
        /// Repository identifier (d-tag).
        #[arg(long)]
        id: String,
        /// Full ref pattern to remove.
        #[arg(long = "ref")]
        ref_pattern: String,
    },
}

/// Minimum channel role accepted by a repository push rule.
#[derive(Clone, Copy, clap::ValueEnum)]
pub enum RepoPushRole {
    /// Repository owner only.
    Owner,
    /// Repository owner or channel admin.
    Admin,
    /// Any channel member.
    Member,
}

/// Visibility of a multi-repo project listing.
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum ProjectVisibility {
    /// Project appears in public listings (default).
    Listed,
    /// Project is hidden from public listings.
    Unlisted,
}

impl ProjectVisibility {
    pub fn as_str(self) -> &'static str {
        match self {
            ProjectVisibility::Listed => "listed",
            ProjectVisibility::Unlisted => "unlisted",
        }
    }
}

#[derive(Subcommand)]
pub enum ProjectsCmd {
    /// Create a new multi-repo project (NIP-MP kind:30621)
    ///
    /// With no `--repo`, creates a default repository bound to `--channel`.
    /// Fails with Conflict if the project already exists.
    Create {
        /// Project identifier (slug), up to 1024 bytes
        slug: String,
        /// Member repository coordinate: bare Buzz repo id (e.g. `buzz`) or full
        /// `30617:<owner-hex>:<repo-d>` for cross-owner or colon-bearing repo ids.
        /// Omit to create a default repository named after the slug (requires `--channel`).
        #[arg(long = "repo")]
        repo: Vec<String>,
        /// Display name (≤256 bytes)
        #[arg(long)]
        name: Option<String>,
        /// Description (≤2048 bytes)
        #[arg(long)]
        description: Option<String>,
        /// Associated Buzz channel UUID
        #[arg(long)]
        channel: Option<String>,
        /// Visibility: `listed` (default) or `unlisted`
        #[arg(long)]
        visibility: Option<ProjectVisibility>,
    },
    /// Get a project by slug
    Get {
        /// Project slug
        slug: String,
        /// Owner pubkey (64-char hex). Defaults to the current identity.
        #[arg(long)]
        owner: Option<String>,
    },
    /// List projects
    List {
        /// Owner pubkey (64-char hex). Defaults to the current identity.
        #[arg(long)]
        owner: Option<String>,
        /// Maximum number of results
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Add one or more member repositories to a project
    #[command(name = "add-repo")]
    AddRepo {
        /// Project slug
        slug: String,
        /// Member repository coordinate (bare id or full `30617:<owner-hex>:<repo-d>`)
        #[arg(long = "repo", required = true)]
        repo: Vec<String>,
    },
    /// Draft a project-linked channel for owner review in Buzz Desktop
    #[command(name = "add-channel")]
    AddChannel {
        /// Project home channel UUID from the current ACP [Context]
        #[arg(long)]
        home_channel: String,
        /// New channel name
        #[arg(long)]
        name: String,
        /// Optional channel description
        #[arg(long)]
        description: Option<String>,
        /// Channel visibility
        #[arg(long, value_enum, default_value = "open")]
        visibility: ChannelVisibility,
        /// Optional temporary-channel lifetime in seconds
        #[arg(long)]
        ttl: Option<u64>,
        /// Optional Desktop channel-template name
        #[arg(long)]
        template: Option<String>,
    },
    /// Remove one or more member repositories from a project
    #[command(name = "remove-repo")]
    RemoveRepo {
        /// Project slug
        slug: String,
        /// Member repository coordinate to remove (bare id or full `30617:<owner-hex>:<repo-d>`)
        #[arg(long = "repo", required = true)]
        repo: Vec<String>,
    },
    /// Update project metadata (at least one setter or clearer required)
    #[command(group = clap::ArgGroup::new("mutation").required(true).multiple(true))]
    Update {
        /// Project slug
        slug: String,
        /// Set the display name
        #[arg(long, group = "mutation")]
        name: Option<String>,
        /// Remove the display name
        #[arg(long, group = "mutation", conflicts_with = "name")]
        clear_name: bool,
        /// Set the description
        #[arg(long, group = "mutation")]
        description: Option<String>,
        /// Remove the description
        #[arg(long, group = "mutation", conflicts_with = "description")]
        clear_description: bool,
        /// Set the associated Buzz channel UUID
        #[arg(long, group = "mutation")]
        channel: Option<String>,
        /// Remove the associated channel
        #[arg(long, group = "mutation", conflicts_with = "channel")]
        clear_channel: bool,
        /// Set visibility: `listed` or `unlisted`
        #[arg(long, group = "mutation")]
        visibility: Option<ProjectVisibility>,
        /// Remove the visibility tag (absence defaults to `listed`)
        #[arg(long, group = "mutation", conflicts_with = "visibility")]
        clear_visibility: bool,
    },
    /// Delete a project (head-based tombstone; verified after submit)
    Delete {
        /// Project slug
        slug: String,
    },
}

#[derive(Subcommand)]
pub enum PatchesCmd {
    /// Send a git patch (NIP-34 kind:1617)
    #[command(
        after_help = "Examples:\n  git format-patch -1 HEAD --stdout | buzz patches send --repo-owner <hex> --repo-id myrepo --patch-file - --root\n  buzz patches send --repo-owner <hex> --repo-id myrepo --patch-file 0001-fix.patch --reply-to <prev-patch-id>"
    )]
    Send {
        /// Repo owner pubkey (64-char hex)
        #[arg(long)]
        repo_owner: String,
        /// Repo identifier (d-tag)
        #[arg(long)]
        repo_id: String,
        /// Path to a `git format-patch` file, or '-' to read from stdin
        #[arg(long)]
        patch_file: String,
        /// Earliest-unique-commit of the repo
        #[arg(long)]
        euc: Option<String>,
        /// Additional recipient pubkey(s) — can be specified multiple times
        #[arg(long = "to")]
        to: Vec<String>,
        /// Previous patch event id (series) or original root (revision)
        #[arg(long)]
        reply_to: Option<String>,
        /// Mark as the first patch of a new series
        #[arg(long, default_value_t = false)]
        root: bool,
        /// Mark as the first patch of a new revision of an existing series
        #[arg(long, default_value_t = false)]
        root_revision: bool,
        /// Commit ID this patch produces when applied
        #[arg(long)]
        commit: Option<String>,
        /// Parent commit ID
        #[arg(long)]
        parent_commit: Option<String>,
        /// PGP signature of the commit
        #[arg(long)]
        commit_pgp_sig: Option<String>,
        /// Committer identity: 'name|email|timestamp|tz-offset-minutes'
        #[arg(long)]
        committer: Option<String>,
    },
    /// Get a patch by event id
    Get {
        /// Patch event id (64-char hex)
        #[arg(long)]
        event: String,
    },
    /// List patches for a repo
    List {
        /// Repo owner pubkey (64-char hex)
        #[arg(long)]
        repo_owner: String,
        /// Repo identifier (d-tag)
        #[arg(long)]
        repo_id: String,
        /// Filter by patch author pubkey
        #[arg(long)]
        author: Option<String>,
        /// Maximum number of results
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Set status on a patch (open/merged/closed/draft — NIP-34 kind:1630-1633)
    Status {
        /// Root patch event id (first patch of the series/revision)
        #[arg(long)]
        root: String,
        /// New status
        #[arg(long, value_parser = ["open", "merged", "closed", "draft"])]
        status: String,
        /// Markdown context for the status change ('-' to read from stdin)
        #[arg(long)]
        content: Option<String>,
        /// Repo owner pubkey — requires --repo-id
        #[arg(long, requires = "repo_id")]
        repo_owner: Option<String>,
        /// Repo identifier (d-tag) — requires --repo-owner
        #[arg(long, requires = "repo_owner")]
        repo_id: Option<String>,
        /// Earliest-unique-commit of the repo
        #[arg(long)]
        euc: Option<String>,
        /// Root id of the revision that was accepted (status=merged only)
        #[arg(long)]
        revision: Option<String>,
        /// Additional recipient pubkey(s) for the status event (besides the
        /// repo owner, which is tagged automatically when --repo-owner is
        /// given) — e.g. root/revision author. Can be specified multiple times.
        #[arg(long = "to")]
        to: Vec<String>,
        /// Applied patch event id — can be specified multiple times (status=merged only).
        /// Accepts `<id>`, `<id>:<relay-url>`, or `<id>:<relay-url>:<pubkey>`.
        #[arg(long = "q")]
        q: Vec<String>,
        /// Merge commit id (status=merged only)
        #[arg(long)]
        merge_commit: Option<String>,
        /// Commit id applied to the target branch — can be specified multiple times (status=merged only)
        #[arg(long = "applied-as-commit")]
        applied_as_commit: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum PrCmd {
    /// Open a git pull request (NIP-34 kind:1618)
    #[command(
        after_help = "Examples:\n  buzz pr open --repo-owner <hex> --repo-id myrepo --subject 'Fix bug' --body-file - --commit $(git rev-parse HEAD) --clone https://relay/git/owner/myrepo --branch-name fix-bug\n  buzz pr update --repo-owner <hex> --repo-id myrepo --pr <event> --pr-author <hex> --commit $(git rev-parse HEAD) --clone https://relay/git/owner/myrepo"
    )]
    Open {
        /// Repo owner pubkey (64-char hex)
        #[arg(long)]
        repo_owner: String,
        /// Repo identifier (d-tag)
        #[arg(long)]
        repo_id: String,
        /// Pull request subject/header
        #[arg(long, alias = "title")]
        subject: String,
        /// Pull request body markdown. Use '-' to read from stdin.
        #[arg(long, conflicts_with = "body_file")]
        body: Option<String>,
        /// Path to pull request body markdown, or '-' to read from stdin.
        #[arg(long, conflicts_with = "body")]
        body_file: Option<String>,
        /// Tip commit of the PR branch
        #[arg(long)]
        commit: String,
        /// Clone URL where the tip commit can be fetched — can be specified multiple times
        #[arg(long = "clone", required = true)]
        clone: Vec<String>,
        /// Recommended branch name
        #[arg(long)]
        branch_name: Option<String>,
        /// Most recent common ancestor with the target branch
        #[arg(long)]
        merge_base: Option<String>,
        /// Earliest-unique-commit of the repo
        #[arg(long)]
        euc: Option<String>,
        /// Label — can be specified multiple times
        #[arg(long = "label")]
        label: Vec<String>,
        /// Additional recipient pubkey(s) — can be specified multiple times
        #[arg(long = "to")]
        to: Vec<String>,
        /// Channel where this pull request originated (NIP-29 h-tag)
        #[arg(long)]
        channel: Option<String>,
        /// Root patch event id this PR revises
        #[arg(long)]
        revision_of: Option<String>,
    },
    /// Update a git pull request tip (NIP-34 kind:1619)
    Update {
        /// Repo owner pubkey (64-char hex)
        #[arg(long)]
        repo_owner: String,
        /// Repo identifier (d-tag)
        #[arg(long)]
        repo_id: String,
        /// Pull request event id being updated
        #[arg(long)]
        pr: String,
        /// Pull request author's pubkey
        #[arg(long)]
        pr_author: String,
        /// Updated tip commit of the PR branch
        #[arg(long)]
        commit: String,
        /// Clone URL where the updated tip commit can be fetched — can be specified multiple times
        #[arg(long = "clone", required = true)]
        clone: Vec<String>,
        /// Markdown context for the update. Use '-' to read from stdin.
        #[arg(long, conflicts_with = "body_file")]
        body: Option<String>,
        /// Path to markdown context for the update, or '-' to read from stdin.
        #[arg(long, conflicts_with = "body")]
        body_file: Option<String>,
        /// Most recent common ancestor with the target branch
        #[arg(long)]
        merge_base: Option<String>,
        /// Earliest-unique-commit of the repo
        #[arg(long)]
        euc: Option<String>,
        /// Additional recipient pubkey(s) — can be specified multiple times
        #[arg(long = "to")]
        to: Vec<String>,
    },
    /// Get a PR by event id
    Get {
        /// PR event id (64-char hex)
        #[arg(long)]
        event: String,
    },
    /// List PRs for a repo
    List {
        /// Repo owner pubkey (64-char hex)
        #[arg(long)]
        repo_owner: String,
        /// Repo identifier (d-tag)
        #[arg(long)]
        repo_id: String,
        /// Filter by PR author pubkey
        #[arg(long)]
        author: Option<String>,
        /// Filter by label
        #[arg(long)]
        label: Option<String>,
        /// Maximum number of results
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Set status on a PR (open/merged/closed/draft — NIP-34 kind:1630-1633)
    Status {
        /// Pull request event id
        #[arg(long)]
        pr: String,
        /// New status
        #[arg(long, value_parser = ["open", "merged", "closed", "draft"])]
        status: String,
        /// Markdown context for the status change. Use '-' to read from stdin.
        #[arg(long, conflicts_with = "body_file")]
        body: Option<String>,
        /// Path to markdown context for the status change, or '-' to read from stdin.
        #[arg(long, conflicts_with = "body")]
        body_file: Option<String>,
        /// Repo owner pubkey — requires --repo-id
        #[arg(long, requires = "repo_id")]
        repo_owner: Option<String>,
        /// Repo identifier (d-tag) — requires --repo-owner
        #[arg(long, requires = "repo_owner")]
        repo_id: Option<String>,
        /// Earliest-unique-commit of the repo
        #[arg(long)]
        euc: Option<String>,
        /// Additional recipient pubkey(s) for the status event (besides the
        /// repo owner, which is tagged automatically when --repo-owner is
        /// given) — e.g. PR author/reviewers. Can be specified multiple times.
        #[arg(long = "to")]
        to: Vec<String>,
        /// Merge commit id (status=merged only)
        #[arg(long)]
        merge_commit: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum IssuesCmd {
    /// Create a git issue (NIP-34 kind:1621)
    Create {
        /// Repo owner pubkey (64-char hex). Optional when `--channel` (or
        /// `BUZZ_GIT_ORIGIN_CHANNEL_ID`) names a project home.
        #[arg(long)]
        repo_owner: Option<String>,
        /// Repo identifier (d-tag). Optional when `--channel` (or
        /// `BUZZ_GIT_ORIGIN_CHANNEL_ID`) names a project home.
        #[arg(long)]
        repo_id: Option<String>,
        /// Project home channel. Infers the repository, creating one bound to
        /// this project when none exists. Defaults to `BUZZ_GIT_ORIGIN_CHANNEL_ID`.
        #[arg(long)]
        channel: Option<String>,
        /// Issue title
        #[arg(long, alias = "subject")]
        title: String,
        /// Issue body, markdown. Use '-' to read from stdin.
        #[arg(long)]
        content: String,
        /// Label — can be specified multiple times
        #[arg(long = "label")]
        label: Vec<String>,
        /// Additional recipient pubkey(s) — can be specified multiple times
        #[arg(long = "to")]
        to: Vec<String>,
    },
    /// Get an issue by event id
    Get {
        /// Issue event id (64-char hex)
        #[arg(long)]
        event: String,
    },
    /// List issues for a repo
    List {
        /// Repo owner pubkey (64-char hex)
        #[arg(long)]
        repo_owner: String,
        /// Repo identifier (d-tag)
        #[arg(long)]
        repo_id: String,
        /// Filter by issue author pubkey
        #[arg(long)]
        author: Option<String>,
        /// Filter by label
        #[arg(long)]
        label: Option<String>,
        /// Maximum number of results
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Set status on an issue (open/resolved/closed/draft — NIP-34 kind:1630-1633)
    Status {
        /// Issue event id
        #[arg(long)]
        issue: String,
        /// New status
        #[arg(long, value_parser = ["open", "resolved", "closed", "draft"])]
        status: String,
        /// Markdown context for the status change ('-' to read from stdin)
        #[arg(long)]
        content: Option<String>,
        /// Repo owner pubkey — requires --repo-id
        #[arg(long, requires = "repo_id")]
        repo_owner: Option<String>,
        /// Repo identifier (d-tag) — requires --repo-owner
        #[arg(long, requires = "repo_owner")]
        repo_id: Option<String>,
        /// Earliest-unique-commit of the repo
        #[arg(long)]
        euc: Option<String>,
        /// Additional recipient pubkey(s) for the status event (besides the
        /// repo owner, which is tagged automatically when --repo-owner is
        /// given) — e.g. the issue author. Can be specified multiple times.
        #[arg(long = "to")]
        to: Vec<String>,
    },
    /// Assign an issue to one or more people or agents. Only assignments
    /// signed by the issue author or repo owner are trusted by clients;
    /// anyone may assign themselves (sole assignee = your own pubkey).
    Assign {
        /// Issue event id (64-char hex)
        #[arg(long)]
        issue: String,
        /// Repo owner pubkey (64-char hex)
        #[arg(long)]
        repo_owner: String,
        /// Repo identifier (d-tag)
        #[arg(long)]
        repo_id: String,
        /// Assignee pubkey (64-char hex) — can be specified multiple times
        #[arg(long = "assignee", required = true)]
        assignee: Vec<String>,
        /// Human-readable assignee name(s) for the note body, e.g. "Thomas".
        /// Defaults to the truncated assignee pubkeys.
        #[arg(long)]
        label: Option<String>,
    },
    /// Remove one or more assignees from an issue. Issue authors and repo
    /// owners may remove anyone; other users may remove only themselves.
    Unassign {
        /// Issue event id (64-char hex)
        #[arg(long)]
        issue: String,
        /// Repo owner pubkey (64-char hex)
        #[arg(long)]
        repo_owner: String,
        /// Repo identifier (d-tag)
        #[arg(long)]
        repo_id: String,
        /// Assignee pubkey to remove — can be specified multiple times
        #[arg(long = "assignee", required = true)]
        assignee: Vec<String>,
        /// Human-readable assignee name(s) for the note body.
        /// Defaults to the truncated assignee pubkeys.
        #[arg(long)]
        label: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum UploadCmd {
    /// Upload a file to the relay's Blossom store
    File {
        /// Path to the file to upload
        #[arg(long)]
        file: String,
    },
}

#[derive(Subcommand)]
pub enum MediaCmd {
    /// Download relay media with Blossom get auth
    Get {
        /// Relay media URL or sha256[.ext] path segment
        input: String,
        /// Output path. Omit or use '-' to write raw bytes to stdout.
        #[arg(short, long)]
        output: Option<String>,
    },
}

/// Subcommands for `buzz mem`.
#[derive(Subcommand)]
pub enum MemCmd {
    /// List non-tombstoned memory entries
    Ls {
        /// Owner pubkey (hex). Overrides BUZZ_AUTH_TAG.
        #[arg(long)]
        owner: Option<String>,
        /// Agent pubkey (hex) to read as this key's owner.
        #[arg(long)]
        agent: Option<String>,
        /// Emit JSON instead of tab-delimited lines.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Print the value of a slug to stdout (no trailing newline)
    Get {
        slug: String,
        #[arg(long)]
        owner: Option<String>,
        /// Agent pubkey (hex) to read as this key's owner.
        #[arg(long)]
        agent: Option<String>,
    },
    /// Print sha256(value) in hex (use as `--base-hash` for `mem patch`).
    Hash {
        slug: String,
        #[arg(long)]
        owner: Option<String>,
        /// Agent pubkey (hex) to read as this key's owner.
        #[arg(long)]
        agent: Option<String>,
    },
    /// Set a slug's value. Pass `-` to read the value from stdin.
    Set {
        slug: String,
        value: String,
        #[arg(long)]
        owner: Option<String>,
        /// Allow committing an empty value. Without this, a zero-byte stdin
        /// read is rejected to prevent silent data loss from upstream
        /// pipeline failures.
        #[arg(long, default_value_t = false)]
        allow_empty: bool,
    },
    /// Apply a unified diff to a slug's current value (safer than set).
    ///
    /// Reads the diff from stdin or `--patch-file`. Refuses to apply if the
    /// slug has changed since `--base-hash` was captured, and refuses
    /// hunks whose context doesn't match the current value verbatim.
    Patch {
        slug: String,
        /// Read the patch from a file instead of stdin.
        #[arg(long)]
        patch_file: Option<String>,
        /// sha256 hex digest (lowercase) of the value the patch was generated
        /// against. Hashes the exact UTF-8 bytes returned by `buzz mem get`,
        /// not normalized lines. Run `buzz mem hash <slug>` to capture this
        /// before editing.
        #[arg(long)]
        base_hash: Option<String>,
        /// Skip the base-hash check. Unsafe if concurrent edits are possible —
        /// the patch will be applied against whatever the current value is,
        /// even if another agent rewrote it after the patch was generated.
        #[arg(long, default_value_t = false)]
        no_base_hash: bool,
        /// Echo the input patch + resulting sha256 and exit without writing.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Allow committing an empty result.
        #[arg(long, default_value_t = false)]
        allow_empty: bool,
        #[arg(long)]
        owner: Option<String>,
    },
    /// Publish a tombstone for a slug (cannot be used on `core`).
    Rm {
        slug: String,
        #[arg(long)]
        owner: Option<String>,
    },
}

/// Subcommands for `buzz pack`.
#[derive(Subcommand)]
pub enum PackCmd {
    /// Validate a persona pack directory
    Validate {
        /// Path to the pack directory
        path: String,
    },
    /// Inspect a persona pack — show metadata and effective config
    Inspect {
        /// Path to the pack directory
        path: String,
    },
}

/// Community moderation commands.
///
/// The community (tenant) is selected by the relay host in `--relay` /
/// `BUZZ_RELAY_URL` — moderation commands are community-global and carry no
/// channel scope. The signing key must be a community owner/admin; the relay
/// authorizes every command.
#[derive(Subcommand)]
pub enum ModerationCmd {
    /// List reports in the moderation queue (newest first)
    #[command(
        after_help = "Examples:\n  buzz moderation reports\n  buzz moderation reports --status open --limit 20"
    )]
    Reports {
        /// Filter by status: open | resolved | dismissed | escalated (default: all)
        #[arg(long)]
        status: Option<String>,
        /// Maximum number of reports to return
        #[arg(long, default_value_t = 50)]
        limit: i64,
    },
    /// Resolve or dismiss a report (kind 9044)
    #[command(
        after_help = "Examples:\n  buzz moderation resolve --report <REPORT_EVENT_ID> --status dismissed --action dismiss\n  buzz moderation resolve --report <REPORT_EVENT_ID> --status resolved --action ban --reason \"rule 3\""
    )]
    Resolve {
        /// Hex event id of the kind:1984 report being resolved
        #[arg(long)]
        report: String,
        /// Resolution status: resolved | dismissed
        #[arg(long)]
        status: String,
        /// Action taken: delete | kick | ban | timeout | dismiss | escalate
        #[arg(long)]
        action: String,
        /// Optional reason — relayed to the reporter, so keep it tombstone-safe
        #[arg(long)]
        reason: Option<String>,
    },
    /// Ban a member from the community (kind 9040)
    #[command(
        after_help = "Examples:\n  buzz moderation ban --pubkey <HEX>\n  buzz moderation ban --pubkey <HEX> --expires-in 604800 --reason \"repeated spam\""
    )]
    Ban {
        /// Target member pubkey (hex)
        #[arg(long)]
        pubkey: String,
        /// Ban duration in seconds from now (omit for a permanent ban)
        #[arg(long, conflicts_with = "expires_at")]
        expires_in: Option<u64>,
        /// Absolute ban expiry as a unix timestamp (seconds)
        #[arg(long)]
        expires_at: Option<u64>,
        /// Optional private ban reason (audit only)
        #[arg(long)]
        reason: Option<String>,
    },
    /// Lift a member's ban (kind 9041)
    Unban {
        /// Target member pubkey (hex)
        #[arg(long)]
        pubkey: String,
    },
    /// Time out a member — a write-block, not a disconnect (kind 9042)
    #[command(
        after_help = "Examples:\n  buzz moderation timeout --pubkey <HEX> --expires-in 3600\n  buzz moderation timeout --pubkey <HEX> --expires-at 1783500000 --reason \"cool off\""
    )]
    Timeout {
        /// Target member pubkey (hex)
        #[arg(long)]
        pubkey: String,
        /// Timeout duration in seconds from now
        #[arg(long, conflicts_with = "expires_at")]
        expires_in: Option<u64>,
        /// Absolute timeout expiry as a unix timestamp (seconds)
        #[arg(long)]
        expires_at: Option<u64>,
        /// Optional private timeout reason (audit only)
        #[arg(long)]
        reason: Option<String>,
    },
    /// Clear a member's timeout early (kind 9043)
    Untimeout {
        /// Target member pubkey (hex)
        #[arg(long)]
        pubkey: String,
    },
    /// List currently-restricted members (active ban or timeout)
    Restricted,
    /// Read the moderation audit trail (newest first)
    Audit {
        /// Maximum number of audit rows to return
        #[arg(long, default_value_t = 50)]
        limit: i64,
    },
}

/// Normalize hand-authored `BUZZ_AUTH_TAG` input to strict JSON.
///
/// `.env` files and shell exports sometimes carry the tag in the unquoted
/// shorthand `[auth,<hex>,<conditions>,<hex>]` (quotes dropped by hand).
/// When the input is not valid JSON but is bracket-delimited, rewrite it as
/// a JSON array of the comma-separated fields (an empty field `,,` becomes
/// `""`, matching the canonical form `["auth","hex","","hex"]`).
///
/// This is presentation-layer leniency at the configuration edge only: the
/// output is always fed through the SDK's strict `parse_auth_tag` /
/// `verify_auth_tag`, which enforce structure, hex, the conditions grammar,
/// and the BIP-340 signature. Inputs that are already valid JSON — or not
/// recognizable as the shorthand — are returned unchanged so the strict
/// parser reports the error on the original bytes.
pub(crate) fn normalize_auth_tag_input(input: &str) -> String {
    let trimmed = input.trim();
    if serde_json::from_str::<serde_json::Value>(trimmed).is_ok() {
        return trimmed.to_owned();
    }
    if trimmed.starts_with('[') && trimmed.ends_with(']') {
        let fields: Vec<&str> = trimmed[1..trimmed.len() - 1]
            .split(',')
            .map(str::trim)
            .collect();
        // Only a plausible 4-field auth tag is rewritten; anything else is
        // passed through untouched for the strict parser to reject with an
        // error that references the caller's original input.
        if fields.len() == 4 && !fields.iter().any(|f| f.contains('"')) {
            // serde_json cannot fail serializing a Vec<&str>.
            return serde_json::to_string(&fields).expect("string array serializes");
        }
    }
    trimmed.to_owned()
}

/// Binds the configured community: `auth` pairs it (`None`: the desktop's
/// active one), anything else builds the client ([`FALLBACK_RELAY`] for
/// `None`). A desktop binds the whole community URL, trailing slash
/// included, so pairing and the credential chain take it as configured; only
/// requests use the trimmed base, which the client derives. The two steps are parameters so a test can
/// run them against a fake desktop.
pub(crate) async fn connect(
    configured: Option<&str>,
    command: Cmd,
    pair: impl AsyncFnOnce(AuthCmd, Option<&str>) -> Result<(), CliError>,
    credentials: impl AsyncFnOnce(&str) -> Result<credentials::Credentials, CliError>,
) -> Result<Option<(Cmd, BuzzClient)>, CliError> {
    // Pairing runs before any credential exists.
    if let Cmd::Auth(sub) = command {
        pair(sub, configured).await?;
        return Ok(None);
    }
    let configured = configured.unwrap_or(FALLBACK_RELAY);
    let credentials = credentials(configured).await?;
    let client = BuzzClient::new(configured.to_owned(), credentials)?;
    Ok(Some((command, client)))
}

async fn run(cli: Cli) -> Result<(), CliError> {
    if let Cmd::Agents(AgentsCmd::DraftCreate { .. } | AgentsCmd::DraftUpdate { .. }) = cli.command
    {
        return Err(commands::agents::retired_draft());
    }
    // Pack commands are local-only — no relay connection needed.
    #[cfg(unix)]
    if let Cmd::Git { args } = cli.command {
        let code = git_launcher::run(args).await?;
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }
    if let Cmd::Pack(ref sub) = cli.command {
        return match sub {
            PackCmd::Validate { path } => commands::pack::cmd_validate(path),
            PackCmd::Inspect { path } => commands::pack::cmd_inspect(path),
        };
    }

    // Credential chain: the first link that applies to this relay is the
    // identity (see `credentials`).
    let settings = credentials::Settings {
        private_key: cli.private_key,
        auth_tag: cli.auth_tag,
        ..Default::default()
    }
    .with_env_evidence();
    // Listing pairings is local: it needs no relay and runs no discovery.
    if let Cmd::Auth(AuthCmd::Desktop(DesktopAuthCmd::List)) = cli.command {
        return list_pairings(&cli.format).await;
    }
    let explicit_key = settings.private_key.is_some();
    let relay = match cli.relay {
        Some(relay) => Some(relay_url(&relay)),
        None => default_relay(&cli.command, explicit_key).await?,
    };
    let Some((command, client)) = connect(relay.as_deref(), cli.command, run_auth, async |relay| {
        credentials::resolve(settings, relay).await
    })
    .await?
    else {
        return Ok(());
    };

    match command {
        Cmd::Agents(sub) => commands::agents::dispatch(sub, &client).await,
        Cmd::Messages(sub) => commands::messages::dispatch(sub, &client, &cli.format).await,
        Cmd::Channels(sub) => commands::channels::dispatch(sub, &client, &cli.format).await,
        Cmd::Groups(sub) => commands::groups::dispatch(sub, &client, &cli.format).await,
        Cmd::Members(sub) => commands::membership_authority::dispatch_members(sub, &client).await,
        Cmd::Requests(sub) => commands::membership_authority::dispatch_requests(sub, &client).await,
        Cmd::Canvas(sub) => commands::channels::dispatch_canvas(sub, &client).await,
        Cmd::Sidebar(sub) => commands::sidebar::dispatch(sub, &client).await,
        Cmd::Reactions(sub) => commands::reactions::dispatch(sub, &client).await,
        Cmd::Emoji(sub) => commands::emoji::dispatch(sub, &client).await,
        Cmd::Gifs(sub) => commands::gifs::dispatch(sub, &client).await,
        Cmd::Dms(sub) => commands::dms::dispatch(sub, &client).await,
        Cmd::Huddles(sub) => commands::huddles::dispatch(sub, &client).await,
        Cmd::Users(sub) => commands::users::dispatch(sub, &client, &cli.format).await,
        Cmd::Workflows(sub) => commands::workflows::dispatch(sub, &client).await,
        Cmd::Feed(sub) => commands::feed::dispatch(sub, &client, &cli.format).await,
        Cmd::Social(sub) => commands::social::dispatch(sub, &client).await,
        Cmd::Notes(sub) => commands::notes::dispatch(sub, &client).await,
        Cmd::Repos(sub) => commands::repos::dispatch(sub, &client).await,
        Cmd::Gov(sub) => commands::governance::dispatch(sub, &client).await,
        Cmd::Projects(sub) => commands::projects::dispatch(sub, &client).await,
        Cmd::Patches(sub) => commands::patches::dispatch(sub, &client).await,
        Cmd::Issues(sub) => commands::issues::dispatch(sub, &client).await,
        Cmd::Pr(sub) => commands::pr::dispatch(sub, &client).await,
        Cmd::Media(sub) => commands::upload::dispatch_media(sub, &client).await,
        Cmd::Upload(sub) => commands::upload::dispatch(sub, &client).await,
        Cmd::Mem(sub) => commands::mem::dispatch(sub, &client).await,
        Cmd::Moderation(sub) => commands::moderation::dispatch(sub, &client, &cli.format).await,
        Cmd::Raw(sub) => commands::raw::dispatch(sub, &client).await,
        Cmd::Operator(sub) => commands::operator::dispatch(sub, client.credentials()).await,
        Cmd::Pack(_) | Cmd::Auth(_) => unreachable!("handled above"),
        #[cfg(unix)]
        Cmd::Git { .. } => unreachable!("handled above"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    /// Raw shorthand `[auth,hex,,hex]` normalizes to strict JSON; the empty
    /// conditions field becomes `""`.
    #[test]
    fn normalize_auth_tag_raw_shorthand() {
        let owner = "a".repeat(64);
        let sig = "b".repeat(128);

        let raw = format!("[auth,{owner},,{sig}]");
        let json = normalize_auth_tag_input(&raw);
        let parsed: Vec<String> = serde_json::from_str(&json).expect("output must be JSON");
        assert_eq!(parsed, vec!["auth", &owner, "", &sig]);

        // With conditions and surrounding whitespace (shell/.env artifacts).
        let raw = format!("  [auth, {owner} , kind=9, {sig}]  \n");
        let json = normalize_auth_tag_input(&raw);
        let parsed: Vec<String> = serde_json::from_str(&json).expect("output must be JSON");
        assert_eq!(parsed, vec!["auth", &owner, "kind=9", &sig]);
    }

    /// Valid JSON input passes through byte-identical (modulo outer trim) —
    /// the normalizer must never rewrite well-formed input.
    #[test]
    fn normalize_auth_tag_json_passthrough() {
        let owner = "a".repeat(64);
        let sig = "b".repeat(128);
        let json_in = serde_json::json!(["auth", owner, "kind=9", sig]).to_string();
        assert_eq!(normalize_auth_tag_input(&json_in), json_in);
    }

    /// Inputs that are neither JSON nor a plausible 4-field shorthand pass
    /// through unchanged, so the strict parser rejects the original bytes.
    #[test]
    fn normalize_auth_tag_leaves_garbage_untouched() {
        for garbage in [
            "not a tag",
            "[auth,too,few]",
            "[a,b,c,d,e]",
            r#"[auth,"quoted",x,y]"#, // quote chars => not the shorthand
            "[]",
            "{\"auth\":1}",
        ] {
            assert_eq!(normalize_auth_tag_input(garbage), garbage.trim());
        }
    }

    /// Smoke test: CLI definition is valid and parseable.
    #[test]
    fn output_format_env_is_a_lenient_default_but_the_flag_stays_strict() {
        use std::ffi::OsStr;
        assert!(matches!(env_output_format(None), OutputFormat::Json));
        for ignored in ["", "agent-v2"] {
            assert!(matches!(
                env_output_format(Some(OsStr::new(ignored))),
                OutputFormat::Json
            ));
        }
        assert!(matches!(
            env_output_format(Some(OsStr::new("agent"))),
            OutputFormat::Agent
        ));
        assert!(parse_args(["buzz", "--format", "agent", "pack", "validate", "x"]).is_ok());
        assert!(parse_args(["buzz", "--format", "agent-v2", "pack", "validate", "x"]).is_err());
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    /// NIP-MA commands: the flags that can't go together, the ones that are
    /// required, and their place in `buzz --help`.
    #[test]
    fn membership_authority_commands_parse() {
        let channel = "326d56bc-c96c-4af0-86a1-5e804cd1b467";
        let key = "ab".repeat(32);
        let parses = |args: &[&str]| {
            Cli::try_parse_from(std::iter::once("buzz").chain(args.iter().copied())).is_ok()
        };
        let publish = ["members", "publish", "--channel", channel, "--owner", &key];
        assert!(parses(&[&publish[..], &["--valid-until", "7d"]].concat()));
        assert!(!parses(&publish), "--valid-until is required");
        assert!(parses(
            &[&publish[..], &["--valid-until", "7d", "--hand-off", "none"]].concat()
        ));
        assert!(!parses(
            &[
                &publish[..],
                &[
                    "--valid-until",
                    "7d",
                    "--hand-off",
                    "none",
                    "--upgrade",
                    &key
                ]
            ]
            .concat()
        ));
        assert!(!parses(
            &[&publish[..], &["--valid-until", "7d", "--remove", &key]].concat()
        ));
        assert!(parses(
            &[
                &publish[..],
                &["--valid-until", "7d", "--from-current", "--remove", &key]
            ]
            .concat()
        ));

        assert!(parses(&["requests", "list", "--channel", channel]));
        let decide = ["requests", "decide", "--request", &key];
        assert!(parses(&[&decide[..], &["--approve-all"]].concat()));
        assert!(parses(
            &[
                &decide[..],
                &["--approve", &key, "--decline", &key, "--list", &key]
            ]
            .concat()
        ));
        assert!(!parses(
            &[&decide[..], &["--approve-all", "--decline-all"]].concat()
        ));
        assert!(!parses(
            &[&decide[..], &["--approve-all", "--approve", &key]].concat()
        ));

        let create = [
            "channels",
            "create",
            "--name",
            "ops",
            "--type",
            "stream",
            "--visibility",
            "open",
        ];
        assert!(parses(
            &[&create[..], &["--membership-authority", &key]].concat()
        ));
        assert!(!parses(
            &[
                &create[..],
                &["--membership-authority", &key, "--admin-adds"]
            ]
            .concat()
        ));
        assert!(!parses(
            &[
                &create[..],
                &["--membership-authority", &key, "--template", "x"]
            ]
            .concat()
        ));

        let tree = help_tree::render(&Cli::command(), usize::MAX);
        for line in [
            "  members",
            "    publish",
            "  requests",
            "    list",
            "    decide",
        ] {
            assert!(
                tree.lines().any(|l| l.starts_with(line)),
                "{line} in\n{tree}"
            );
        }
    }

    /// Relay selection asks only what a command needs: an explicit key never
    /// asks for a pairing, unpairing asks nothing, pairing asks for no other
    /// pairing, and an agent's inherited relay comes first. `None` for
    /// `inherited` means it must not be asked; the paired lookup never is.
    #[cfg(unix)]
    #[tokio::test]
    async fn relay_selection_asks_only_what_a_command_needs() {
        use clap::Parser;
        const INHERITED: &str = "wss://inherited.example/";
        let cases = [
            ("users get", true, Some(None), None),
            ("auth desktop unpair", false, None, None),
            ("auth desktop pair", false, Some(None), None),
            (
                "auth desktop pair",
                false,
                Some(Some(INHERITED)),
                Some(INHERITED),
            ),
            ("users get", false, Some(Some(INHERITED)), Some(INHERITED)),
        ];
        for (args, explicit_key, inherited, want) in cases {
            let argv = std::iter::once("buzz").chain(args.split(' '));
            let cli = Cli::try_parse_from(argv).unwrap();
            let inherited = async move {
                Ok(inherited
                    .unwrap_or_else(|| panic!("`{args}` asked for an inherited relay"))
                    .map(str::to_owned))
            };
            let paired = async { panic!("`{args}` asked for a paired relay") };
            let relay = default_relay_with(&cli.command, explicit_key, inherited, paired)
                .await
                .unwrap();
            assert_eq!(relay.as_deref(), want, "`{args}`");
        }
    }

    /// `--relay` is accepted after the subcommand, and a bare host means
    /// `https://` while an explicit scheme stays as typed.
    #[test]
    fn relay_flag_is_global_and_a_bare_host_means_https() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["buzz", "auth", "desktop", "pair", "--relay", "h.example"])
            .unwrap();
        assert_eq!(cli.relay.as_deref(), Some("h.example"));
        assert_eq!(relay_url("h.example"), "https://h.example");
        assert_eq!(relay_url("h.example/team"), "https://h.example/team");
        for kept in [
            "http://localhost:3000",
            "ws://h.example",
            "wss://h.example/",
        ] {
            assert_eq!(relay_url(kept), kept);
        }
    }

    #[test]
    fn messages_send_from_thread_conflicts_with_reply_and_broadcast() {
        let base = [
            "buzz",
            "messages",
            "send",
            "--channel",
            "123e4567-e89b-12d3-a456-426614174000",
            "--content",
            "x",
            "--from-thread",
        ];
        let with = |extra: &[&'static str]| {
            let mut args = base.to_vec();
            args.push("a");
            args.extend(extra);
            Cli::try_parse_from(args)
        };
        assert!(with(&[]).is_ok());
        assert!(with(&["--reply-to", "b"]).is_err());
        assert!(with(&["--broadcast"]).is_err());
    }

    #[test]
    fn messages_thread_accepts_link_or_explicit_identifiers() {
        let channel = "123e4567-e89b-12d3-a456-426614174000";
        let event = "a".repeat(64);
        let link = format!("buzz://message?channel={channel}&id={event}");

        assert!(
            Cli::try_parse_from(["buzz", "messages", "thread", "--link", link.as_str(),]).is_ok()
        );
        assert!(Cli::try_parse_from([
            "buzz",
            "messages",
            "thread",
            "--channel",
            channel,
            "--event",
            event.as_str(),
        ])
        .is_ok());
    }

    #[test]
    fn messages_search_parses_cursor_and_requires_before_for_before_id() {
        let search = |extra: &[&str]| {
            let mut argv = vec!["buzz", "messages", "search", "--author", "x"];
            argv.extend_from_slice(extra);
            Cli::try_parse_from(argv)
        };
        let id = "a".repeat(64);
        match search(&["--before", "200", "--before-id", &id]).map(|c| c.command) {
            Ok(Cmd::Messages(MessagesCmd::Search {
                before, before_id, ..
            })) => {
                assert_eq!(before, Some(200));
                assert_eq!(before_id.as_deref(), Some(id.as_str()));
            }
            _ => panic!("messages search should parse --before and --before-id"),
        }
        assert!(search(&["--before-id", &id]).is_err());
    }

    #[test]
    fn messages_thread_rejects_partial_or_mixed_targets() {
        let channel = "123e4567-e89b-12d3-a456-426614174000";
        let event = "a".repeat(64);
        let link = format!("buzz://message?channel={channel}&id={event}");

        assert!(Cli::try_parse_from(["buzz", "messages", "thread"]).is_err());
        assert!(Cli::try_parse_from(["buzz", "messages", "thread", "--channel", channel]).is_err());
        assert!(Cli::try_parse_from([
            "buzz",
            "messages",
            "thread",
            "--link",
            link.as_str(),
            "--event",
            event.as_str(),
        ])
        .is_err());
    }

    /// `canvas history --limit` is bounded 1–10000 at parse time: zero and
    /// max+1 reject, the maximum is accepted, and the max stays above one
    /// 1,000-row relay page so the >1,000 pagination path remains reachable.
    #[test]
    fn canvas_history_limit_is_bounded() {
        let channel = "123e4567-e89b-12d3-a456-426614174000";
        let parse = |limit: &str| {
            Cli::try_parse_from([
                "buzz",
                "canvas",
                "history",
                "--channel",
                channel,
                "--limit",
                limit,
            ])
        };
        assert!(parse("0").is_err(), "zero must reject");
        assert!(parse("10001").is_err(), "max+1 must reject");
        assert!(parse("10000").is_ok(), "maximum must be accepted");
        assert!(parse("1000").is_ok(), "one relay page must be reachable");
    }

    #[test]
    fn set_status_clear_rejects_text_and_emoji() {
        for extra in [["--text", "busy"], ["--emoji", "🎶"]] {
            let args = ["buzz", "users", "set-status", "--clear"]
                .into_iter()
                .chain(extra);
            assert!(
                Cli::try_parse_from(args).is_err(),
                "--clear must conflict with {}",
                extra[0]
            );
        }
    }

    #[test]
    fn set_status_requires_text_or_clear() {
        assert!(Cli::try_parse_from(["buzz", "users", "set-status"]).is_err());
        assert!(
            Cli::try_parse_from(["buzz", "users", "set-status", "--emoji", "🎶"]).is_err(),
            "--emoji alone must not imply a status"
        );
        assert!(Cli::try_parse_from(["buzz", "users", "set-status", "--clear"]).is_ok());
    }

    #[test]
    fn governance_set_requires_explicit_expected_and_repo_alias_works() {
        assert!(
            Cli::try_parse_from(["buzz", "gov", "floor", "set", "--file", "floor.json"]).is_err()
        );
        assert!(Cli::try_parse_from([
            "buzz",
            "gov",
            "floor",
            "set",
            "--file",
            "floor.json",
            "--expected",
            "absent"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "buzz",
            "repo",
            "rules",
            "--repo",
            "30617:owner:repo",
            "get"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "buzz",
            "repo",
            "grant",
            "--repo",
            "30617:owner:repo",
            "--agent",
            "key",
            "set",
            "--file",
            "grant.json"
        ])
        .is_err());
    }

    #[test]
    fn command_inventory_is_stable() {
        let mut expected_groups: Vec<&str> = vec![
            "agents",
            "auth",
            "canvas",
            "channels",
            "dms",
            "emoji",
            "feed",
            "gifs",
            "gov",
            "groups",
            "huddles",
            "issues",
            "media",
            "mem",
            "members",
            "messages",
            "moderation",
            "notes",
            "operator",
            "pack",
            "patches",
            "pr",
            "projects",
            "raw",
            "reactions",
            "repos",
            "requests",
            "sidebar",
            "social",
            "upload",
            "users",
            "workflows",
        ];
        // `buzz git` runs the Unix remote helper, so it exists only there.
        if cfg!(unix) {
            expected_groups.push("git");
            expected_groups.sort();
        }

        let cmd = Cli::command();
        let mut actual: Vec<String> = cmd
            .get_subcommands()
            .map(|s| s.get_name().to_string())
            .filter(|n| n != "help")
            .collect();
        actual.sort();

        assert_eq!(
            actual.len(),
            expected_groups.len(),
            "Expected {} groups, got {}. Actual: {:?}",
            expected_groups.len(),
            actual.len(),
            actual
        );
        assert_eq!(
            actual, expected_groups,
            "Command group inventory drift detected"
        );
    }

    #[test]
    fn subcommand_names_are_stable() {
        fn names(cmd: &clap::Command, group: &str) -> Vec<String> {
            let group_cmd = cmd
                .get_subcommands()
                .find(|s| s.get_name() == group)
                .unwrap_or_else(|| panic!("group '{}' not found", group));
            let mut names: Vec<String> = group_cmd
                .get_subcommands()
                .map(|s| s.get_name().to_string())
                .filter(|n| n != "help")
                .collect();
            names.sort();
            names
        }

        let cmd = Cli::command();
        assert_eq!(
            names(&cmd, "agents"),
            vec![
                "archive",
                "archived",
                "delete-record",
                "draft-create",
                "draft-update",
                "unarchive"
            ]
        );
        assert_eq!(
            names(&cmd, "messages"),
            vec![
                "delete",
                "edit",
                "get",
                "report",
                "search",
                "send",
                "send-diff",
                "thread",
                "vote"
            ]
        );
        assert_eq!(names(&cmd, "members"), vec!["publish"]);
        assert_eq!(names(&cmd, "requests"), vec!["decide", "list"]);
        assert_eq!(
            names(&cmd, "channels"),
            vec![
                "add-member",
                "archive",
                "create",
                "delete",
                "get",
                "join",
                "leave",
                "list",
                "members",
                "purpose",
                "remove-member",
                "search",
                "set-add-policy",
                "topic",
                "unarchive",
                "unread",
                "update"
            ]
        );
        assert_eq!(
            names(&cmd, "groups"),
            vec!["add", "create", "get", "list", "remove", "update"]
        );
        assert_eq!(
            names(&cmd, "canvas"),
            vec!["get", "history", "restore", "set"]
        );
        assert_eq!(names(&cmd, "reactions"), vec!["add", "get", "remove"]);
        assert_eq!(
            names(&cmd, "emoji"),
            vec!["export", "import", "list", "rm", "set"]
        );
        assert_eq!(
            names(&cmd, "dms"),
            vec!["add-member", "hide", "list", "open"]
        );
        assert_eq!(
            names(&cmd, "users"),
            vec![
                "get",
                "presence",
                "set-presence",
                "set-profile",
                "set-status",
                "status"
            ]
        );
        assert_eq!(
            names(&cmd, "workflows"),
            vec!["approve", "create", "delete", "get", "list", "runs", "trigger", "update"]
        );
        assert_eq!(names(&cmd, "feed"), vec!["get"]);
        assert_eq!(
            names(&cmd, "social"),
            vec![
                "contacts",
                "event",
                "list",
                "notes",
                "publish",
                "set-contacts",
                "set-list"
            ]
        );
        assert_eq!(
            names(&cmd, "repos"),
            vec![
                "bind",
                "create",
                "default-branch",
                "effective",
                "get",
                "grant",
                "grants",
                "labels",
                "list",
                "protect",
                "receipts",
                "revoke",
                "rules"
            ]
        );
        let repos = cmd
            .get_subcommands()
            .find(|subcommand| subcommand.get_name() == "repos")
            .expect("repos command");
        assert_eq!(names(repos, "default-branch"), vec!["get", "set"]);
        let protect = repos
            .get_subcommands()
            .find(|subcommand| subcommand.get_name() == "protect")
            .expect("repos protect command");
        let mut protect_names: Vec<String> = protect
            .get_subcommands()
            .map(|subcommand| subcommand.get_name().to_string())
            .filter(|name| name != "help")
            .collect();
        protect_names.sort();
        assert_eq!(protect_names, vec!["list", "remove", "set"]);
        assert_eq!(
            names(&cmd, "pr"),
            vec!["get", "list", "open", "status", "update"]
        );
        assert_eq!(
            names(&cmd, "patches"),
            vec!["get", "list", "send", "status"]
        );
        assert_eq!(
            names(&cmd, "projects"),
            vec![
                "add-channel",
                "add-repo",
                "create",
                "delete",
                "get",
                "list",
                "remove-repo",
                "update"
            ]
        );
        assert_eq!(
            names(&cmd, "issues"),
            vec!["assign", "create", "get", "list", "status", "unassign"]
        );
        assert_eq!(names(&cmd, "media"), vec!["get"]);
        assert_eq!(names(&cmd, "upload"), vec!["file"]);
        assert_eq!(names(&cmd, "pack"), vec!["inspect", "validate"]);
        assert_eq!(names(&cmd, "raw"), vec!["publish", "query"]);
        assert_eq!(
            names(&cmd, "moderation"),
            vec![
                "audit",
                "ban",
                "reports",
                "resolve",
                "restricted",
                "timeout",
                "unban",
                "untimeout"
            ]
        );
    }

    #[test]
    fn subcommand_counts_are_stable() {
        let expected: Vec<(&str, usize)> = vec![
            ("agents", 6),
            ("canvas", 4),
            ("channels", 17),
            ("dms", 4),
            ("emoji", 5),
            ("feed", 1),
            ("huddles", 2),
            ("issues", 6),
            ("media", 1),
            ("messages", 9),
            ("pack", 2),
            ("patches", 4),
            ("pr", 5),
            ("projects", 8),
            ("raw", 2),
            ("reactions", 3),
            ("repos", 13),
            ("gov", 2),
            ("social", 7),
            ("upload", 1),
            ("users", 6),
            ("workflows", 8),
        ];

        let cmd = Cli::command();
        for (group_name, expected_count) in &expected {
            let group = cmd
                .get_subcommands()
                .find(|s| s.get_name() == *group_name)
                .unwrap_or_else(|| panic!("group '{}' not found", group_name));
            let actual_count = group
                .get_subcommands()
                .filter(|s| s.get_name() != "help")
                .count();
            assert_eq!(
                actual_count, *expected_count,
                "Group '{}': expected {} subcommands, got {}",
                group_name, expected_count, actual_count
            );
        }
    }

    /// Collect all args (recursing into subcommands) whose env var name looks
    /// like a credential but does NOT have `hide_env_values` set.
    fn collect_unhidden_secret_args(cmd: &clap::Command) -> Vec<(String, String)> {
        const SECRET_PATTERNS: &[&str] = &["KEY", "SECRET", "TOKEN", "PASSWORD", "CRED", "AUTH"];

        let mut violations: Vec<(String, String)> = Vec::new();

        for arg in cmd.get_arguments() {
            if let Some(env_key) = arg.get_env() {
                let env_name = env_key.to_string_lossy().to_uppercase();
                let is_secret = SECRET_PATTERNS.iter().any(|pat| env_name.contains(pat));
                if is_secret && !arg.is_hide_env_values_set() {
                    violations.push((cmd.get_name().to_string(), env_name));
                }
            }
        }

        for sub in cmd.get_subcommands() {
            violations.extend(collect_unhidden_secret_args(sub));
        }

        violations
    }

    /// Every arg whose env var name contains KEY/SECRET/TOKEN/PASSWORD/CRED/AUTH
    /// must set `hide_env_values = true` to prevent credential leakage in --help.
    #[test]
    fn secret_env_args_hide_their_values_in_help() {
        let cmd = Cli::command();
        let violations = collect_unhidden_secret_args(&cmd);
        assert!(
            violations.is_empty(),
            "Found secret-bearing env args without hide_env_values=true. \
             Add `hide_env_values = true` to each:\n{}",
            violations
                .iter()
                .map(|(cmd, env)| format!("  command={cmd:?} env={env:?}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    // ── projects update mutation group ────────────────────────────────────────

    /// Project-channel requests accept the owner-review metadata.
    #[test]
    fn projects_add_channel_accepts_owner_review_fields() {
        assert!(Cli::try_parse_from([
            "buzz",
            "projects",
            "add-channel",
            "--home-channel",
            "11111111-1111-4111-8111-111111111111",
            "--name",
            "release-planning",
            "--visibility",
            "private",
            "--template",
            "Release team",
        ])
        .is_ok());
    }

    /// Multiple independent fields must be accepted in the same invocation.
    #[test]
    fn projects_update_multi_field_is_accepted() {
        assert!(
            Cli::try_parse_from([
                "buzz",
                "projects",
                "update",
                "my-slug",
                "--name",
                "X",
                "--description",
                "Y",
            ])
            .is_ok(),
            "--name and --description together must be accepted"
        );
    }

    /// A setter for one field and a clearer for a different field must be accepted.
    #[test]
    fn projects_update_setter_with_other_clearer_is_accepted() {
        assert!(
            Cli::try_parse_from([
                "buzz",
                "projects",
                "update",
                "my-slug",
                "--name",
                "X",
                "--clear-description",
            ])
            .is_ok(),
            "--name with --clear-description must be accepted"
        );
    }

    /// A setter and its own clearer are mutually exclusive — clap must reject this.
    #[test]
    fn projects_update_setter_with_own_clearer_is_rejected() {
        assert!(
            Cli::try_parse_from([
                "buzz",
                "projects",
                "update",
                "my-slug",
                "--name",
                "X",
                "--clear-name",
            ])
            .is_err(),
            "--name and --clear-name together must be rejected by clap"
        );
    }

    /// Providing no mutation options at all must be rejected by clap (required group).
    #[test]
    fn projects_update_no_mutation_is_rejected_by_clap() {
        // Without credentials, a valid parse would reach authentication and fail
        // with auth_error — but a clap-level rejection happens before any I/O.
        // We verify it's a clap error (not just any error) by checking the error
        // kind is not a runtime/auth failure — Cli::try_parse_from returns Err
        // immediately for argument violations.
        assert!(
            Cli::try_parse_from(["buzz", "projects", "update", "my-slug"]).is_err(),
            "update with no setters or clearers must be rejected at parse time"
        );
    }

    /// An unrecognised visibility token must be rejected by clap before any I/O.
    #[test]
    fn projects_create_invalid_visibility_is_rejected_by_clap() {
        assert!(
            Cli::try_parse_from([
                "buzz",
                "projects",
                "create",
                "my-slug",
                "--repo",
                "buzz",
                "--visibility",
                "chartreuse",
            ])
            .is_err(),
            "--visibility chartreuse must be rejected at parse time"
        );
    }

    /// An unrecognised visibility token on update must be rejected by clap before any I/O.
    #[test]
    fn projects_update_invalid_visibility_is_rejected_by_clap() {
        assert!(
            Cli::try_parse_from([
                "buzz",
                "projects",
                "update",
                "my-slug",
                "--visibility",
                "chartreuse",
            ])
            .is_err(),
            "--visibility chartreuse on update must be rejected at parse time"
        );
    }
}
