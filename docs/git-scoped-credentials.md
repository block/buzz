# Stock Git with a repository-scoped credential

`buzz git` runs unmodified Git against a Buzz relay. The Git process tree
gets a credential limited to one repository and one operation, and every
HTTP request it sends carries a fresh NIP-98 proof and federated-identity
assertion. Your key never enters Git.

```text
buzz git push
  │ resolve the one repo + service ─► git_scope (Buzz desktop) ─► BUZZ_GIT_HANDLE
  ▼
git (stock) ─► git-remote-buzz ─► git remote-http ─► 127.0.0.1 proxy ─► relay
                                                       │
                                     git_http_auth(method, exact URL) per request
```

## Use

```sh
buzz git clone https://relay.example/git/<owner>/<repo>
cd <repo>
buzz git pull
buzz git push
```

The remote stays a plain HTTPS URL in `.git/config`. `buzz git` adds the
routing for that one invocation only. Nothing is written to Git config.

`buzz git` needs a running Buzz desktop that acts on the relay, either
inherited by an agent or paired with `buzz auth desktop pair`.

For agent shells, use `buzz git --agent-only clone <url>` and put
`--agent-only` before each subsequent Git subcommand. If a shell filter drops
`BUZZ_CREDENTIAL_PROVIDER`, the launcher refuses before starting Git or
consulting a human pairing. The flag leaves CI signer precedence unchanged.
It cannot protect a command that omits the flag.

## Which repository

Each command reaches exactly one repository:

1. An `https://` URL on the command line, like `clone`, or `fetch <url>`.
2. A named remote, like `fetch upstream` or `push fork main`.
3. Git's own default. For `push`, that is `branch.<b>.pushRemote`, then
   `remote.pushDefault`, then `branch.<b>.remote`. Other commands use
   `branch.<b>.remote`. These settings may name a URL directly. With no
   configured choice, Git selects the sole remote or falls back to `origin`.

A push to a named remote gets a `git-receive-pack` credential for the URL from
`git remote get-url --push`, so `pushurl` and `pushInsteadOf` decide the
repository. Every other command gets a `git-upload-pack` credential for the
fetch URL. That includes local commands such as `checkout`, `log -p` or
`blame` run inside a clone with an HTTPS remote, so a partial clone can fetch
missing objects, and so the Buzz desktop must act on that remote's relay.
When the launcher resolves no HTTP remote, it runs plain Git without a Buzz
credential. For fetch and pull, an explicit local path, SSH URL or `file://`
URL can still cause the launcher to request a read handle for the default
HTTPS remote. That handle is scoped to the default remote.

`buzz git` refuses these, so that it never routes a different repository
from the one Git contacts:

- Git options before the subcommand (`buzz git -c … push`). Put them after
  the subcommand, or `cd` first. The only launcher flag accepted before
  the subcommand is `--agent-only`.
- Inherited Git options (non-empty `GIT_CONFIG_PARAMETERS`), including those
  passed through an outer `git -c`, alias or hook. They can override the
  launcher's credential and submodule settings.
- Aliases.
- A remote with several push or fetch URLs.
- Fetches and pulls using `--all`, a configured remote group, or more than
  one configured remote name or HTTP(S) URL in total (including with
  `--multiple`). A bare local path does not count toward that total.
  The launcher also refuses a fetch naming no repository under `fetch.all`,
  `remote update`, and a `remote` command naming several remotes.
- `push --repo` and `push --receive-pack`. Name the repository as an argument
  and use the default remote program.
- `git submodule`, and `--recurse-submodules` or `--recursive` on `clone`,
  `fetch`, `pull` or `push`.
  A submodule is its own repository, so run `buzz git` inside it. The
  launcher also sets `fetch.recurseSubmodules=false`,
  `push.recurseSubmodules=no` and `submodule.recurse=false` for Git, so
  on-demand recursion never reaches a submodule's remote.
- A URL that a user `insteadOf`/`pushInsteadOf` rule rewrites in a way the
  per-invocation route cannot take over.
- A push to an explicit URL matching a `pushInsteadOf` prefix. Use a named
  remote so Git can report its effective push destination before signing.
- Clone configuration that sets URL rewrite rules or includes another file.

## Limits

- **Lifetime.** With the Buzz desktop, the handle lasts 10 minutes from
  when `buzz git` starts. In CI there is no fixed deadline: the launcher's
  proxy signs for as long as Git runs, and it stops when Git exits. Each
  request carries the agent's FI assertion, reused until 30 seconds before
  its `exp` (or half its life, if sooner) and then minted again from the
  enrollment grant. Either way, each request gets a fresh proof, and a
  single smart-HTTP request is bounded at 60 minutes.
- **Scope.** The credential bounds the Git process tree, which includes
  hooks Git runs. It does not bound a shell that already holds
  `BUZZ_CREDENTIAL_PROVIDER` (see `docs/local-credential-provider.md`).
  The launcher clears `credential.helper` for Git and the hooks it runs, so
  a helper in the user's config never answers for an unrouted remote.
- **Redirects.** These are never followed. A relay that answers with a 3xx
  fails the command, so signed headers never leave the relay's origin.
- **Partial clones.** In a `--filter` clone, later commands that need
  missing objects (`checkout`, `log -p`, `blame`) fetch them lazily. Run
  those commands as `buzz git …` too. A plain `git checkout` in such a
  clone contacts the HTTPS remote directly, with no Buzz credential, and
  fails against an enforcing relay. Running `buzz git` for those commands
  is tracked separately.

## Literal `git-remote-buzz`

`git-remote-buzz` is the `buzz` executable under that name. Git runs it for
`buzz::https://…` remotes. On its own it reads only `BUZZ_GIT_HANDLE`. When
that variable is unset, it exits with
``BUZZ_GIT_HANDLE is not set; run this through `buzz git` ``. It
never falls back to a broader credential.
