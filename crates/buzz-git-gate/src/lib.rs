//! The governed Git decision as one pure function that Cargo runs and Verus
//! checks.
//!
//! `decide` is the relay's evaluator for one push: the role it credits each
//! key with, the rules in force for each ref, the approvals it counts and the
//! current run of each trusted check. Its `ensures` clause states that it allows a push
//! exactly when `lands_ok` holds, and `lands_ok` restates
//! `LandsUnderCurrentAuthority` from `docs/spec/GitGovernance.tla` directly,
//! without the evaluator's structure. Both directions are proved, so the
//! evaluator can neither allow a push the property forbids nor deny one it
//! permits.
//!
//! Cargo compiles the executable bodies inside `verus!` with the proof and
//! specification code erased; `scripts/verify-git-gate.sh` checks the same
//! bodies with it present. There is no second executable model.
//!
//! The caller resolves every input from the state in force at the decision:
//! roles from the repo's bound channel only, the owner's current standing,
//! the level of a live grant, the floor's ceiling on delegated authority in
//! the repo, the floor for the repo's protected labels, the repo's rules,
//! approvals and check results, and code owners from the ref being changed.
//! A fact the input has no field for cannot affect the verdict; that is how
//! announcing a repo or owning its announcer is kept from granting anything.
use vstd::prelude::*;

verus! {

/// A key's role in the repo's bound channel.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role { None, Guest, Member, Admin }

pub open spec fn rank(r: Role) -> nat {
    match r { Role::None => 0, Role::Guest => 1, Role::Member => 2, Role::Admin => 3 }
}

fn rank_of(r: Role) -> (out: u8)
    ensures out as nat == rank(r),
{
    match r { Role::None => 0, Role::Guest => 1, Role::Member => 2, Role::Admin => 3 }
}

/// An agent's first recorded owner, with that owner's standing now.
#[derive(Clone, Copy, Debug)]
pub struct Owner { pub key: u64, pub admitted: bool, pub role: Role }

/// Whether a key has a recorded owner, and whose.
#[derive(Clone, Copy, Debug)]
pub enum Who { Person, Agent(Owner) }

/// What the relay knows about a key now.
#[derive(Clone, Copy, Debug)]
pub struct KeyFacts {
    pub key: u64,
    /// Admitted to the community and not banned.
    pub admitted: bool,
    /// Role in the repo's bound channel.
    pub role: Role,
    pub who: Who,
    /// For an agent: the role named by the level of a live grant from its
    /// owner for this repo (read: guest, push: member, manage: admin), or
    /// none.
    pub grant: Role,
    /// The highest role the floor lets a grant credit in this repo; `Admin`
    /// where it sets no ceiling. It bounds the grant route only, never the
    /// key's own role.
    pub ceiling: Role,
    /// The key is trusted to report some check.
    pub check_key: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Req { AdminPush, NoForce, NoDelete, Review, FreshTarget, Check, CodeOwners, SignedCommits, Unknown }

#[derive(Clone, Copy, Debug)]
pub enum Scope { All, Label(u64) }

/// What a check result binds: the commit; the commit at this ref and
/// target tip; or the published merge at this ref and target tip.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Context { Commit, Target, Merge }

/// A run's status as its producer signed it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status { Pending, Passed, Failed }

/// The `pin` of a check rule that names no producer.
pub const NO_PIN: u64 = 0;

/// A rule naming a ref. `n` is the approvals a review needs. A check rule
/// needs `check` in `context`, from `pin` alone unless it is `NO_PIN`.
/// `Unknown` is any requirement this relay does not implement.
#[derive(Clone, Copy, Debug)]
pub struct Rule {
    pub req: Req, pub git_ref: u64, pub scope: Scope, pub n: u64,
    pub check: u64, pub context: Context, pub pin: u64,
}

/// A review: the repo, ref and commit it approves, and the ref's tip when
/// it was given.
#[derive(Clone, Copy, Debug)]
pub struct Approval { pub by: KeyFacts, pub repo: u64, pub git_ref: u64, pub head: u64, pub base: u64 }

/// A statement about one run of a check, with the subject it signed.
/// Runs are ordered by `(signed, run)`: any signed run is newer than any
/// legacy one, whose `run` is its audit sequence. `merge` is `NO_COMMIT`
/// outside merge context.
#[derive(Clone, Copy, Debug)]
pub struct Post {
    pub by: u64, pub check: u64, pub context: Context,
    pub git_ref: u64, pub head: u64, pub base: u64, pub merge: u64,
    pub signed: bool, pub run: u64, pub status: Status,
}

#[derive(Clone, Copy, Debug)]
pub struct Reporter { pub check: u64, pub key: u64 }

/// Whether the push's quarantined commits were scanned and found clean.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scan { Clean, Dirty, Unknown }

/// What the relay read of the signatures on the commits a ref change brings.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Signatures {
    /// Every commit was read and carries a verified NIP-GS signature.
    AllSigned,
    /// Every commit was read; some carries no verified signature.
    SomeUnsigned,
    /// The walk or a read stopped short: `signers` may miss someone.
    Incomplete,
}

/// The commit id that means "no commit": a ref being created or deleted.
pub const NO_COMMIT: u64 = 0;

/// One ref change of a push.
#[derive(Clone, Debug)]
pub struct Cmd {
    pub git_ref: u64,
    pub is_branch: bool,
    /// The tip the push expects to replace, and the tip the ref names now.
    pub old: u64,
    pub current: u64,
    pub new: u64,
    /// `old` is an ancestor of `new`.
    pub fast_forward: bool,
    /// The change brings commits to the ref: some commit reachable from
    /// `new` is not reachable from `old`, whether or not the repo has shown
    /// it before. Bringing one makes the pusher an author of the change.
    pub brings: bool,
    /// The people who ever brought to any ref of the repo a commit this
    /// change brings (an agent's work is its owner's).
    pub authors: Vec<u64>,
    /// Without a complete read no approval counts, since `signers` may
    /// miss someone, and no signed-commits rule is met.
    pub signatures: Signatures,
    /// The people whose NIP-GS signature on a commit this change brings
    /// verifies (an agent's is its owner's). Only a verified signature
    /// names a signer, so a forged name disqualifies no one.
    pub signers: Vec<u64>,
    /// Code owners named by the owners file at `old`.
    pub owners: Vec<u64>,
}

pub struct Input {
    pub repo: u64,
    pub pusher: KeyFacts,
    pub scan: Scan,
    pub cmds: Vec<Cmd>,
    /// The community floor, and the repo's protected labels.
    pub floor: Vec<Rule>,
    pub labels: Vec<u64>,
    /// The rules the repo's admins add. Their scope is ignored.
    pub repo_rules: Vec<Rule>,
    pub trusted: Vec<Reporter>,
    pub approvals: Vec<Approval>,
    pub posts: Vec<Post>,
}

// ---------------------------------------------------------------------------
// The property, stated without the evaluator.
// ---------------------------------------------------------------------------

/// k may act at level n now: through its own role in the bound channel, or,
/// for an agent, through a live grant at level n from an owner who may act
/// at level n himself, within the floor's ceiling. An agent whose owner is
/// not admitted may do nothing.
pub open spec fn may_act(k: KeyFacts, n: Role) -> bool {
    k.admitted && match k.who {
        Who::Person => rank(k.role) >= rank(n),
        Who::Agent(o) => o.admitted && (rank(k.role) >= rank(n)
            || (rank(k.grant) >= rank(n) && rank(o.role) >= rank(n) && rank(k.ceiling) >= rank(n))),
    }
}

pub open spec fn person(k: KeyFacts) -> u64 {
    match k.who { Who::Agent(o) => o.key, _ => k.key }
}

pub open spec fn has_label(i: Input, l: u64) -> bool {
    exists|j: int| 0 <= j < i.labels.len() && i.labels[j] == l
}

pub open spec fn floor_governs(i: Input, c: Cmd, x: Rule) -> bool {
    x.git_ref == c.git_ref && match x.scope { Scope::All => true, Scope::Label(l) => has_label(i, l) }
}

pub open spec fn has_requirement(i: Input, c: Cmd, req: Req) -> bool {
    (exists|j: int| 0 <= j < i.floor.len() && floor_governs(i, c, i.floor[j]) && i.floor[j].req == req)
    || (exists|j: int| 0 <= j < i.repo_rules.len() && i.repo_rules[j].git_ref == c.git_ref
           && i.repo_rules[j].req == req)
}

pub open spec fn fresh_target(i: Input, c: Cmd) -> bool {
    has_requirement(i, c, Req::FreshTarget)
}

pub open spec fn work_of(i: Input, c: Cmd, h: u64) -> bool {
    (exists|j: int| 0 <= j < c.authors.len() && c.authors[j] == h)
    || (exists|j: int| 0 <= j < c.signers.len() && c.signers[j] == h)
    || (c.brings && person(i.pusher) == h)
}

/// The approval names exactly this change and fills a human slot now.
pub open spec fn reviews(i: Input, c: Cmd, a: Approval) -> bool {
    a.repo == i.repo && a.git_ref == c.git_ref && a.head == c.new
    && (fresh_target(i, c) ==> a.base == c.old)
    && c.signatures != Signatures::Incomplete
    && a.by.who is Person && !a.by.check_key
    && may_act(a.by, Role::Member)
    && !work_of(i, c, a.by.key)
}

/// Approval j is the first one by its key that reviews this change.
pub open spec fn first_review(i: Input, c: Cmd, j: int) -> bool {
    reviews(i, c, i.approvals[j])
    && !exists|k: int| 0 <= k < j && reviews(i, c, i.approvals[k])
                       && i.approvals[k].by.key == i.approvals[j].by.key
}

/// Distinct keys among the first n approvals that review this change.
pub open spec fn reviewers(i: Input, c: Cmd, n: int) -> nat
    decreases n,
{
    if n <= 0 { 0 } else { reviewers(i, c, n - 1) + if first_review(i, c, n - 1) { 1nat } else { 0nat } }
}

pub open spec fn trusted_for(i: Input, check: u64, key: u64) -> bool {
    exists|j: int| 0 <= j < i.trusted.len() && i.trusted[j].check == check && i.trusted[j].key == key
}

/// q may report for x: a key the trusted document lists for the check,
/// and the rule's pinned key if it names one.
pub open spec fn producer_for(i: Input, x: Rule, k: u64) -> bool {
    trusted_for(i, x.check, k) && (x.pin == NO_PIN || x.pin == k)
}

/// q is a result for x about exactly this change, in the fields its
/// context binds.
pub open spec fn bears_on(i: Input, x: Rule, c: Cmd, q: Post) -> bool {
    q.check == x.check && q.context == x.context && producer_for(i, x, q.by)
    && match x.context {
        Context::Commit => q.head == c.new,
        Context::Target => q.head == c.new && q.git_ref == c.git_ref && q.base == c.old,
        Context::Merge => q.merge == c.new && q.git_ref == c.git_ref && q.base == c.old,
    }
}

pub open spec fn later_run(a: Post, b: Post) -> bool {
    (a.signed && !b.signed) || (a.signed == b.signed && a.run > b.run)
}

/// q belongs to its producer's current run for x: no result from the same
/// producer about the same change names a later run.
pub open spec fn current(i: Input, x: Rule, c: Cmd, q: Post) -> bool {
    bears_on(i, x, c, q)
    && forall|k: int| 0 <= k < i.posts.len() && bears_on(i, x, c, i.posts[k]) && i.posts[k].by == q.by
           ==> !later_run(i.posts[k], q)
}

/// Producer k's current run for x has a statement with status s.
pub open spec fn run_says(i: Input, x: Rule, c: Cmd, k: u64, s: Status) -> bool {
    exists|j: int| 0 <= j < i.posts.len() && current(i, x, c, i.posts[j])
                   && i.posts[j].by == k && i.posts[j].status == s
}

/// Some producer's current run passed, every producer with a current run
/// passed it, and none failed it.
pub open spec fn check_met(i: Input, x: Rule, c: Cmd) -> bool {
    (exists|j: int| 0 <= j < i.posts.len() && current(i, x, c, i.posts[j])
                    && i.posts[j].status == Status::Passed)
    && forall|j: int| 0 <= j < i.posts.len() && current(i, x, c, i.posts[j])
           ==> i.posts[j].status != Status::Failed && run_says(i, x, c, i.posts[j].by, Status::Passed)
}

/// q is a passed statement of a current run for x that did not also fail.
pub open spec fn result_credited(i: Input, x: Rule, c: Cmd, q: Post) -> bool {
    current(i, x, c, q) && q.status == Status::Passed && !run_says(i, x, c, q.by, Status::Failed)
}

/// Post j is a passed current result some check rule in force for the ref
/// relies on, whether or not the rule is met as a whole.
pub open spec fn relied_on(i: Input, c: Cmd, j: int) -> bool {
    (exists|r: int| 0 <= r < i.floor.len() && floor_governs(i, c, i.floor[r])
        && i.floor[r].req == Req::Check && result_credited(i, i.floor[r], c, i.posts[j]))
    || (exists|r: int| 0 <= r < i.repo_rules.len() && i.repo_rules[r].git_ref == c.git_ref
           && i.repo_rules[r].req == Req::Check && result_credited(i, i.repo_rules[r], c, i.posts[j]))
}

pub open spec fn is_create(c: Cmd) -> bool { c.old == NO_COMMIT }
pub open spec fn is_delete(c: Cmd) -> bool { c.old != NO_COMMIT && c.new == NO_COMMIT }
pub open spec fn is_nonff(c: Cmd) -> bool { !is_create(c) && !is_delete(c) && !c.fast_forward }

/// Without rules: members create refs and fast-forward branches.
pub open spec fn baseline(c: Cmd) -> Role {
    if is_create(c) || (!is_delete(c) && c.fast_forward && c.is_branch) { Role::Member } else { Role::Admin }
}

pub open spec fn satisfied(i: Input, c: Cmd, x: Rule) -> bool {
    match x.req {
        Req::AdminPush => may_act(i.pusher, Role::Admin),
        Req::NoForce => !is_nonff(c),
        Req::NoDelete => !is_delete(c),
        Req::Review => reviewers(i, c, i.approvals.len() as int) >= x.n,
        Req::FreshTarget => true,
        Req::Check => check_met(i, x, c),
        Req::CodeOwners => c.owners.len() == 0
            || exists|j: int| 0 <= j < i.approvals.len() && reviews(i, c, i.approvals[j])
                   && (exists|k: int| 0 <= k < c.owners.len() && c.owners[k] == i.approvals[j].by.key),
        Req::SignedCommits => c.signatures == Signatures::AllSigned,
        Req::Unknown => false,
    }
}

pub open spec fn ref_change_ok(i: Input, c: Cmd) -> bool {
    c.old == c.current
    && may_act(i.pusher, baseline(c))
    && (forall|j: int| 0 <= j < i.floor.len() && floor_governs(i, c, i.floor[j]) ==> satisfied(i, c, i.floor[j]))
    && (forall|j: int| 0 <= j < i.repo_rules.len() && i.repo_rules[j].git_ref == c.git_ref
           ==> satisfied(i, c, i.repo_rules[j]))
}

/// A push lands whole or not at all, and only clean.
pub open spec fn lands_ok(i: Input) -> bool {
    i.scan == Scan::Clean && i.cmds.len() > 0
    && forall|j: int| 0 <= j < i.cmds.len() ==> ref_change_ok(i, i.cmds[j])
}

// ---------------------------------------------------------------------------
// The evaluator.
// ---------------------------------------------------------------------------

fn lesser(a: Role, b: Role) -> (out: Role)
    ensures rank(out) == if rank(a) <= rank(b) { rank(a) } else { rank(b) },
{
    if rank_of(a) <= rank_of(b) { a } else { b }
}

fn greater(a: Role, b: Role) -> (out: Role)
    ensures rank(out) == if rank(a) >= rank(b) { rank(a) } else { rank(b) },
{
    if rank_of(a) >= rank_of(b) { a } else { b }
}

/// The role the relay credits k with: the greater of its own channel role
/// and, for an agent, its grant's level capped by its owner's role and the
/// floor's ceiling.
fn credited(k: KeyFacts) -> (out: Role)
    ensures forall|n: Role| n != Role::None ==> (rank(out) >= rank(n) <==> may_act(k, n)),
{
    if !k.admitted { return Role::None; }
    match k.who {
        Who::Person => k.role,
        Who::Agent(o) => {
            if !o.admitted { Role::None } else { greater(k.role, lesser(lesser(k.grant, o.role), k.ceiling)) }
        }
    }
}

/// Callers only ask for a real level; every key trivially reaches `None`.
fn holds(k: KeyFacts, n: Role) -> (out: bool)
    requires n != Role::None,
    ensures out == may_act(k, n),
{
    rank_of(credited(k)) >= rank_of(n)
}

fn principal(k: KeyFacts) -> (out: u64)
    ensures out == person(k),
{
    match k.who { Who::Agent(o) => o.key, _ => k.key }
}

fn contains(v: &[u64], x: u64) -> (out: bool)
    ensures out == exists|j: int| 0 <= j < v.len() && v[j] == x,
{
    let mut j: usize = 0;
    while j < v.len()
        invariant j <= v.len(), forall|k: int| 0 <= k < j ==> v[k] != x,
        decreases v.len() - j,
    {
        if v[j] == x { return true; }
        j += 1;
    }
    false
}

fn floor_on(i: &Input, c: &Cmd, x: Rule) -> (out: bool)
    ensures out == floor_governs(*i, *c, x),
{
    x.git_ref == c.git_ref && match x.scope { Scope::All => true, Scope::Label(l) => contains(&i.labels, l) }
}

/// Executable equality with a proof-visible result for rule lookup.
fn same_requirement(a: Req, b: Req) -> (out: bool)
    ensures out == (a == b),
{
    match a {
        Req::AdminPush => matches!(b, Req::AdminPush),
        Req::NoForce => matches!(b, Req::NoForce),
        Req::NoDelete => matches!(b, Req::NoDelete),
        Req::Review => matches!(b, Req::Review),
        Req::FreshTarget => matches!(b, Req::FreshTarget),
        Req::Check => matches!(b, Req::Check),
        Req::CodeOwners => matches!(b, Req::CodeOwners),
        Req::SignedCommits => matches!(b, Req::SignedCommits),
        Req::Unknown => matches!(b, Req::Unknown),
    }
}

pub fn has_rule(i: &Input, c: &Cmd, req: Req) -> (out: bool)
    ensures out == has_requirement(*i, *c, req),
{
    let mut j: usize = 0;
    while j < i.floor.len()
        invariant j <= i.floor.len(),
            forall|k: int| 0 <= k < j ==> !(floor_governs(*i, *c, i.floor[k]) && i.floor[k].req == req),
        decreases i.floor.len() - j,
    {
        if floor_on(i, c, i.floor[j]) && same_requirement(i.floor[j].req, req) { return true; }
        j += 1;
    }
    let mut j: usize = 0;
    while j < i.repo_rules.len()
        invariant j <= i.repo_rules.len(),
            forall|k: int| 0 <= k < i.floor.len() ==> !(floor_governs(*i, *c, i.floor[k]) && i.floor[k].req == req),
            forall|k: int| 0 <= k < j ==> !(i.repo_rules[k].git_ref == c.git_ref && i.repo_rules[k].req == req),
        decreases i.repo_rules.len() - j,
    {
        if i.repo_rules[j].git_ref == c.git_ref && same_requirement(i.repo_rules[j].req, req) { return true; }
        j += 1;
    }
    false
}

fn wants_fresh(i: &Input, c: &Cmd) -> (out: bool)
    ensures out == fresh_target(*i, *c),
{
    has_rule(i, c, Req::FreshTarget)
}

/// Whether approval a fills a human slot for this change.
fn counts(i: &Input, c: &Cmd, a: Approval, fresh: bool) -> (out: bool)
    requires fresh == fresh_target(*i, *c),
    ensures out == reviews(*i, *c, a),
{
    if a.repo != i.repo || a.git_ref != c.git_ref || a.head != c.new { return false; }
    if fresh && a.base != c.old { return false; }
    if matches!(c.signatures, Signatures::Incomplete) { return false; }
    let is_person = matches!(a.by.who, Who::Person);
    if !is_person || a.by.check_key { return false; }
    if !holds(a.by, Role::Member) { return false; }
    let own_work = contains(&c.authors, a.by.key)
        || contains(&c.signers, a.by.key)
        || (c.brings && principal(i.pusher) == a.by.key);
    !own_work
}

fn counted_before(i: &Input, c: &Cmd, fresh: bool, j: usize) -> (out: bool)
    requires fresh == fresh_target(*i, *c), j < i.approvals.len(),
    ensures out == exists|k: int| 0 <= k < j && reviews(*i, *c, i.approvals[k])
                                  && i.approvals[k].by.key == i.approvals[j as int].by.key,
{
    let mut k: usize = 0;
    while k < j
        invariant k <= j, j < i.approvals.len(), fresh == fresh_target(*i, *c),
            forall|m: int| 0 <= m < k ==> !(reviews(*i, *c, i.approvals[m])
                                           && i.approvals[m].by.key == i.approvals[j as int].by.key),
        decreases j - k,
    {
        if i.approvals[k].by.key == i.approvals[j].by.key && counts(i, c, i.approvals[k], fresh) { return true; }
        k += 1;
    }
    false
}

/// Distinct keys whose approvals fill a human slot for this change.
fn count_reviewers(i: &Input, c: &Cmd, fresh: bool) -> (n: u64)
    requires fresh == fresh_target(*i, *c), i.approvals.len() < u64::MAX,
    ensures n as nat == reviewers(*i, *c, i.approvals.len() as int),
{
    let mut n: u64 = 0;
    let mut j: usize = 0;
    while j < i.approvals.len()
        invariant j <= i.approvals.len(), i.approvals.len() < u64::MAX, fresh == fresh_target(*i, *c),
            n as nat == reviewers(*i, *c, j as int), n <= j,
        decreases i.approvals.len() - j,
    {
        if counts(i, c, i.approvals[j], fresh) && !counted_before(i, c, fresh, j) { n += 1; }
        j += 1;
    }
    n
}

fn owner_reviewed(i: &Input, c: &Cmd, fresh: bool) -> (out: bool)
    requires fresh == fresh_target(*i, *c),
    ensures out == exists|j: int| 0 <= j < i.approvals.len() && reviews(*i, *c, i.approvals[j])
                       && (exists|k: int| 0 <= k < c.owners.len() && c.owners[k] == i.approvals[j].by.key),
{
    let mut j: usize = 0;
    while j < i.approvals.len()
        invariant j <= i.approvals.len(), fresh == fresh_target(*i, *c),
            forall|m: int| 0 <= m < j ==> !(reviews(*i, *c, i.approvals[m])
                && (exists|k: int| 0 <= k < c.owners.len() && c.owners[k] == i.approvals[m].by.key)),
        decreases i.approvals.len() - j,
    {
        if counts(i, c, i.approvals[j], fresh) && contains(&c.owners, i.approvals[j].by.key) { return true; }
        j += 1;
    }
    false
}

fn is_trusted(i: &Input, check: u64, key: u64) -> (out: bool)
    ensures out == trusted_for(*i, check, key),
{
    let mut j: usize = 0;
    while j < i.trusted.len()
        invariant j <= i.trusted.len(),
            forall|k: int| 0 <= k < j ==> !(i.trusted[k].check == check && i.trusted[k].key == key),
        decreases i.trusted.len() - j,
    {
        if i.trusted[j].check == check && i.trusted[j].key == key { return true; }
        j += 1;
    }
    false
}

fn is_status(a: Status, b: Status) -> (out: bool)
    ensures out == (a == b),
{
    match a {
        Status::Pending => matches!(b, Status::Pending),
        Status::Passed => matches!(b, Status::Passed),
        Status::Failed => matches!(b, Status::Failed),
    }
}

fn is_context(a: Context, b: Context) -> (out: bool)
    ensures out == (a == b),
{
    match a {
        Context::Commit => matches!(b, Context::Commit),
        Context::Target => matches!(b, Context::Target),
        Context::Merge => matches!(b, Context::Merge),
    }
}

fn bears(i: &Input, x: Rule, c: &Cmd, q: Post) -> (out: bool)
    ensures out == bears_on(*i, x, *c, q),
{
    q.check == x.check && is_context(q.context, x.context)
    && is_trusted(i, x.check, q.by) && (x.pin == NO_PIN || x.pin == q.by)
    && match x.context {
        Context::Commit => q.head == c.new,
        Context::Target => q.head == c.new && q.git_ref == c.git_ref && q.base == c.old,
        Context::Merge => q.merge == c.new && q.git_ref == c.git_ref && q.base == c.old,
    }
}

fn is_current(i: &Input, x: Rule, c: &Cmd, q: Post) -> (out: bool)
    ensures out == current(*i, x, *c, q),
{
    if !bears(i, x, c, q) { return false; }
    let mut k: usize = 0;
    while k < i.posts.len()
        invariant k <= i.posts.len(), bears_on(*i, x, *c, q),
            forall|m: int| 0 <= m < k && bears_on(*i, x, *c, i.posts[m]) && i.posts[m].by == q.by
                ==> !later_run(i.posts[m], q),
        decreases i.posts.len() - k,
    {
        let p = i.posts[k];
        if p.by == q.by && bears(i, x, c, p)
            && ((p.signed && !q.signed) || (p.signed == q.signed && p.run > q.run)) {
            return false;
        }
        k += 1;
    }
    true
}

fn says(i: &Input, x: Rule, c: &Cmd, k: u64, s: Status) -> (out: bool)
    ensures out == run_says(*i, x, *c, k, s),
{
    let mut j: usize = 0;
    while j < i.posts.len()
        invariant j <= i.posts.len(),
            forall|m: int| 0 <= m < j ==> !(current(*i, x, *c, i.posts[m])
                && i.posts[m].by == k && i.posts[m].status == s),
        decreases i.posts.len() - j,
    {
        let q = i.posts[j];
        if q.by == k && is_status(q.status, s) && is_current(i, x, c, q) { return true; }
        j += 1;
    }
    false
}

fn check_holds(i: &Input, x: Rule, c: &Cmd) -> (out: bool)
    ensures out == check_met(*i, x, *c),
{
    let mut passed = false;
    let mut j: usize = 0;
    while j < i.posts.len()
        invariant j <= i.posts.len(),
            passed == exists|m: int| 0 <= m < j && current(*i, x, *c, i.posts[m])
                                     && i.posts[m].status == Status::Passed,
            forall|m: int| 0 <= m < j && current(*i, x, *c, i.posts[m])
                ==> i.posts[m].status != Status::Failed
                    && run_says(*i, x, *c, i.posts[m].by, Status::Passed),
        decreases i.posts.len() - j,
    {
        let q = i.posts[j];
        if is_current(i, x, c, q) {
            if is_status(q.status, Status::Failed) || !says(i, x, c, q.by, Status::Passed) {
                return false;
            }
            if is_status(q.status, Status::Passed) { passed = true; }
        }
        j += 1;
    }
    passed
}

fn credits(i: &Input, x: Rule, c: &Cmd, q: Post) -> (out: bool)
    ensures out == result_credited(*i, x, *c, q),
{
    is_status(q.status, Status::Passed) && is_current(i, x, c, q) && !says(i, x, c, q.by, Status::Failed)
}

fn meets(i: &Input, c: &Cmd, x: Rule, fresh: bool) -> (out: bool)
    requires fresh == fresh_target(*i, *c), i.approvals.len() < u64::MAX,
    ensures out == satisfied(*i, *c, x),
{
    let create = c.old == NO_COMMIT;
    let delete = !create && c.new == NO_COMMIT;
    match x.req {
        Req::AdminPush => holds(i.pusher, Role::Admin),
        Req::NoForce => create || delete || c.fast_forward,
        Req::NoDelete => !delete,
        Req::Review => count_reviewers(i, c, fresh) >= x.n,
        Req::FreshTarget => true,
        Req::Check => check_holds(i, x, c),
        Req::CodeOwners => c.owners.is_empty() || owner_reviewed(i, c, fresh),
        Req::SignedCommits => matches!(c.signatures, Signatures::AllSigned),
        Req::Unknown => false,
    }
}

/// Every rule in force for the ref: the floor's for every repo and for the
/// repo's protected labels, and the repo's own. None replaces another.
fn rules_hold(i: &Input, c: &Cmd) -> (out: bool)
    requires i.approvals.len() < u64::MAX,
    ensures out == ((forall|j: int| 0 <= j < i.floor.len() && floor_governs(*i, *c, i.floor[j])
                         ==> satisfied(*i, *c, i.floor[j]))
                    && (forall|j: int| 0 <= j < i.repo_rules.len() && i.repo_rules[j].git_ref == c.git_ref
                         ==> satisfied(*i, *c, i.repo_rules[j]))),
{
    let fresh = wants_fresh(i, c);
    let mut j: usize = 0;
    while j < i.floor.len()
        invariant j <= i.floor.len(), fresh == fresh_target(*i, *c), i.approvals.len() < u64::MAX,
            forall|k: int| 0 <= k < j && floor_governs(*i, *c, i.floor[k]) ==> satisfied(*i, *c, i.floor[k]),
        decreases i.floor.len() - j,
    {
        if floor_on(i, c, i.floor[j]) && !meets(i, c, i.floor[j], fresh) { return false; }
        j += 1;
    }
    let mut j: usize = 0;
    while j < i.repo_rules.len()
        invariant j <= i.repo_rules.len(), fresh == fresh_target(*i, *c), i.approvals.len() < u64::MAX,
            forall|k: int| 0 <= k < i.floor.len() && floor_governs(*i, *c, i.floor[k]) ==> satisfied(*i, *c, i.floor[k]),
            forall|k: int| 0 <= k < j && i.repo_rules[k].git_ref == c.git_ref ==> satisfied(*i, *c, i.repo_rules[k]),
        decreases i.repo_rules.len() - j,
    {
        if i.repo_rules[j].git_ref == c.git_ref && !meets(i, c, i.repo_rules[j], fresh) { return false; }
        j += 1;
    }
    true
}

/// One ref change: the ref still names what the push replaces, the pusher
/// may make this kind of change, and every rule in force for the ref holds.
pub fn ref_ok(i: &Input, c: &Cmd) -> (out: bool)
    requires i.approvals.len() < u64::MAX,
    ensures out == ref_change_ok(*i, *c),
{
    let need = if c.old == NO_COMMIT || (c.new != NO_COMMIT && c.fast_forward && c.is_branch) {
        Role::Member
    } else {
        Role::Admin
    };
    c.old == c.current && holds(i.pusher, need) && rules_hold(i, c)
}

/// Whether approval j fills a human slot for the change: what its receipt
/// records as counted.
pub fn credits_approval(i: &Input, c: &Cmd, j: usize) -> (out: bool)
    requires j < i.approvals.len(),
    ensures out == reviews(*i, *c, i.approvals[j as int]),
{
    counts(i, c, i.approvals[j], wants_fresh(i, c))
}

/// Whether post j is a check result the change's rules rely on: what its
/// receipt records as checks.
pub fn credits_post(i: &Input, c: &Cmd, j: usize) -> (out: bool)
    requires j < i.posts.len(),
    ensures out == relied_on(*i, *c, j as int),
{
    let q = i.posts[j];
    let mut r: usize = 0;
    while r < i.floor.len()
        invariant r <= i.floor.len(), j < i.posts.len(), q == i.posts[j as int],
            forall|m: int| 0 <= m < r ==> !(floor_governs(*i, *c, i.floor[m])
                && i.floor[m].req == Req::Check && result_credited(*i, i.floor[m], *c, q)),
        decreases i.floor.len() - r,
    {
        let x = i.floor[r];
        if floor_on(i, c, x) && matches!(x.req, Req::Check) && credits(i, x, c, q) { return true; }
        r += 1;
    }
    let mut r: usize = 0;
    while r < i.repo_rules.len()
        invariant r <= i.repo_rules.len(), j < i.posts.len(), q == i.posts[j as int],
            forall|m: int| 0 <= m < i.floor.len() ==> !(floor_governs(*i, *c, i.floor[m])
                && i.floor[m].req == Req::Check && result_credited(*i, i.floor[m], *c, q)),
            forall|m: int| 0 <= m < r ==> !(i.repo_rules[m].git_ref == c.git_ref
                && i.repo_rules[m].req == Req::Check && result_credited(*i, i.repo_rules[m], *c, q)),
        decreases i.repo_rules.len() - r,
    {
        let x = i.repo_rules[r];
        if x.git_ref == c.git_ref && matches!(x.req, Req::Check) && credits(i, x, c, q) { return true; }
        r += 1;
    }
    false
}

/// The decision for a whole push: every ref change, or none.
pub fn decide(i: &Input) -> (allow: bool)
    requires i.approvals.len() < u64::MAX,
    ensures allow == lands_ok(*i),
{
    match i.scan { Scan::Clean => {}, _ => return false }
    if i.cmds.is_empty() { return false; }
    let mut j: usize = 0;
    while j < i.cmds.len()
        invariant j <= i.cmds.len(), i.approvals.len() < u64::MAX,
            forall|k: int| 0 <= k < j ==> ref_change_ok(*i, i.cmds[k]),
        decreases i.cmds.len() - j,
    {
        if !ref_ok(i, &i.cmds[j]) { return false; }
        j += 1;
    }
    true
}

} // verus!

#[cfg(test)]
mod tests;
