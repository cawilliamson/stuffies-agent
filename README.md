# sa

A daemon-first coding agent. A long-lived daemon owns session state; the terminal client,
one-shot CLI and web surface are disposable clients of it.

Behaviour is specified by the tests: every scenario is a `#[tokio::test]` whose doc comment
carries the requirement it checks, in `crates/stuffies-agent-daemon/tests/specs/`. A claim the
code does not meet is a red build rather than a document nobody re-reads. The public API is
documented in the source itself (`cargo doc --workspace --no-deps --open`), and the gate
refuses a public item without a doc comment.

Build with `cargo build`, test with `cargo test`, and run the full gate with `./ci/gate.sh`.

Configuration is daemon-local under `$XDG_CONFIG_HOME/stuffies-agent`; nothing is written into a
workspace. Everything is managed in `$XDG_CONFIG_HOME/stuffies-agent/config.json` (mode 0600);
no configuration is read from environment variables. The file holds:

- `paths`: optional `data_dir`, `state_dir`, `runtime_dir` and `socket_path` overrides. Defaults
  are `$XDG_DATA_HOME/stuffies-agent`, `$XDG_STATE_HOME/stuffies-agent` and
  `$XDG_RUNTIME_DIR/stuffies-agent/daemon.sock`.
- `daemon`: `listen`, `max_tokens`, `turn_timeout_secs`, `tool_timeout_secs`,
  `aux_budget_secs`, `http_timeout_secs`, `shell`, `gate_command` and `gate_ok`.
- `client`: `remote` (the other daemon's address), `daemon_key` (its pinned public key as hex)
  and `keylog`.
- `web`: `search_endpoint` and `allow_local_fetch`.
- `lsp`: `search_path` directories, in order.
- `providers`: `active` and the list of provider profiles.

Provider profiles cover every provider selection `rig-core` registers (`openai`, `anthropic`,
`gemini` and each vendor dialect) and their settings: `id`, `vendor`, `format`, `model`,
`models` (additional manual model ids), `base_url`, `api_key`, `context_limit` (default 32768
tokens when the endpoint or catalog reports none), `route` (`chat` or `responses`),
`api_version`, `account_id`, `anthropic_version` and `anthropic_betas`. The api key lives in the
profile in this config file (written mode 0600); no api key environment variables are read.
`provider.list` reports only whether a key is set and never returns the key. New provider forms
prefill the provider's rig defaults where they exist: base url, azure api version, anthropic
version, route `chat` and a 32768-token context limit.

## project handover

Local is the preferred worker. A project is either local-owned or handed over to the remote
daemon, never both at once. `/handover [group/name]` runs a local-to-remote handover for the
active project (or the named one); `/handback [group/name]` pulls it back to local. The
transfer is built into the daemon protocol: the local daemon connects to the remote daemon's
encrypted listener using the client connection settings and the device identity, stages an
exact archive and atomically swaps it into place. No SSH or other external transport is
involved.

Sync **respects `.gitignore` completely**: it walks the worktree with git's ignore rules
(nested `.gitignore` files, negation patterns, `.git/info/exclude` and the user's global
excludes), never transfers ignored files or directories, and says so in the handover progress
overlay and completion message. `.git` itself is always preserved, as are tracked and
untracked non-ignored files, hidden files, file modes (including executable and read-only
bits), symlinks and non-ignored empty directories. On handback, local ignored build output and
caches are left untouched locally rather than being deleted or replaced by the remote copy.

For non-ignored files the destination is mirrored exactly, so stale files are removed.
Local-to-remote streams the archive in chunks. Remote-to-local is **differential**: the remote
daemon serves a manifest with sha-256 hashes, the local daemon hashes its locked stale copy,
reuses unchanged files by hard link/copy, and fetches only changed or new entries before
atomically swapping the staging tree into place. Both directions show a progress overlay with
phase, percentage, bytes, entry counts, elapsed time as hours:minutes:seconds rounded up, and
an estimated time remaining.

Sessions travel with their project. A handover carries every live session working in the
project — its row, its model and effort pins and its whole event log, seq for seq — to the
remote daemon, and handback carries them back. The session id is kept, so the tab the
operator was on follows the session to the host that runs it now: after `/handover` the same
tab is a remote tab, and prompting it runs the turn on the server. Closing the client then
changes nothing — the turn is the daemon's, not the connection's, so it carries on and the
next attach picks up where the log is. `ctrl+h` from that tab hands the project back.

On the receiving host a session lands in `relocating` state with its working directory
re-rooted under the receiving daemon's own project root, so the sending and receiving paths
need not match. It takes no turns until its log has all arrived; only then does it go live.
A move that fails leaves nothing staged: the half-received sessions are dropped and the
source sessions are untouched. A session that has moved away is `relocated` where it came
from — read-only, refused for turns, and not scanned for open turns until it moves back.

While a project is handed over, local editing through sa is locked: turns, new sessions,
moving sessions into it, `/term` and git updates are refused with the lock reason, and the
project picker shows the lock. The remote side is unlocked only after the handover succeeds.
After a successful handback the remote copy is removed from the remote host and its remote
sessions are retired; local is unlocked. Temporary transfer locks are rolled back when a
transfer fails.

Remote daemons are handover targets only: their managed config sets `daemon.handover_only`
to `true`, which refuses direct project create/clone/delete and group create/delete over rpc.
Projects are created, cloned and deleted on the local daemon; a remote node only ever receives
a project by handover and loses it again on handback.

## managed keys

`/keys` opens the global managed key store. Keys are `ssh` (an unencrypted OpenSSH private key)
or `gpg` (an ASCII-armoured private key), and are selected for a group or project rather than
being owned by it: the form has a dropdown for the kind and a multiline key box that takes
either pasted key material or a path to the private key file on the client host. The daemon
reads and validates the material (`ssh-keygen`/`gpg`), rejects
passphrase-protected keys, stores the fingerprint, and keeps the key in
`$XDG_CONFIG_HOME/stuffies-agent/keys.json` with mode 0600. Private material is never returned
by `key.list`; `key.export` is only used for node sync.

In the group or project picker, `k` opens a selection list for that scope and `enter` toggles
the highlighted key on or off. Project selections take precedence over group selections; the
selected keys are unioned and materialised in project-then-group order, with a key selected at
both levels materialised once. Selections sync with the key snapshot to every attached daemon.

Applicable keys are materialised under the daemon's runtime key directory (mode 0700, private
files 0600) when a shell or terminal starts and are passed to git through the environment,
without writing anything into the workspace. SSH keys are offered to git push via
`GIT_SSH_COMMAND` (`IdentitiesOnly=yes`, agent disabled) and sign commits with SSH when no GPG
key applies. A GPG key takes precedence for commit signing (`GNUPGHOME` points at its private
imported keyring, `gpg.format=openpgp`, `user.signingKey` its fingerprint, `commit.gpgsign` and
`tag.gpgsign` enabled). The local daemon is the source of truth: its key snapshot is synced to
every other attached daemon over the encrypted connection when the window opens and after each
change, so remote hosts can sign and push while detached.

`/providers` opens the provider manager for the active tab's daemon. `enter` edits the selected
profile, `a` activates it, `n` adds a new one and `d` deletes a non-active profile. The add/edit
form edits the profile fields above; on the provider field, `enter` opens a picker over every
provider rig supports. On an existing profile the api key field is blank: leaving it blank keeps
the stored key, typing a value replaces it. Saving or activating writes the config file and
swaps the live provider and model catalog without restarting. The daemon starts even when the active profile has no
credential, so the manager remains reachable and a turn reports the missing key.

Projects and their context live under the data directory, which defaults to
`$XDG_DATA_HOME/stuffies-agent`: `<data_dir>/projects/<group>/<name>` is the only tree a session
may work in, and `<data_dir>/context/_global/` (or the context root itself) holds global context,
`<data_dir>/context/<group>/` group context and `<data_dir>/context/<group>/<name>/` project
context, each with the same `skills/` layout. The file tools and the shell's working directory
are confined to the session's project; a command run in the shell is not sandboxed.

## the build goal: lean on the modules we already depend on

This is a defining goal of the project, not a style preference. The project is pre-release
and in early testing, so nothing is kept for compatibility, nothing is carried "for later",
and no shim exists to protect a decision that has not shipped.

- **lean into the dependencies.** `rig-core` and `rig-rmcp` are in the tree; the agent loop,
  message model, conversation history, tool plumbing and provider wire should use what they
  already implement rather than a hand-rolled equivalent beside it. The same holds for
  `ratatui`, `crossterm`, `edtui` and every other dependency: if it ships the behaviour, our
  version of that behaviour is a bug waiting to happen.
- **our code is the difference, not the plumbing.** Anything a dependency can do correctly
  is not our job. What stays ours is what nothing else knows: the event log, the daemon, the
  turn state machine, the UI.
- **delete before adding.** A second message type, a conversion layer between two shapes we
  control, a helper that exists because a dependency's type was inconvenient: remove it
  rather than maintain it.
- **no legacy accommodation.** No dual code paths, no deprecated aliases, no migration
  shims. Change the thing and fix the call sites.

## the workflow this exists for

1. The work happens on the machine that runs the daemon: the repository, the code and the
   toolchain are all there.
2. The laptop attaches to that daemon over the encrypted transport. It is a view of the
   session, not the place the session lives.
3. Shut the laptop down and the daemon carries on with the turn already running.
4. In the morning, attach again and read what happened. Nothing was moved to do it.

A client is only ever a view of the log: closing one changes nothing, and opening another
picks up exactly where the log is. A session is never moved to do that — it is handed over
only when the operator explicitly moves the project it works in to the other daemon. The
daemon is the same program whether it is reached over
the unix socket on the same machine or over the encrypted tcp listener from the laptop, so
"local" is just the daemon on your own box — and the laptop needs no copy of the
repository, no toolchain and no session state to be a client of one.

There are two workloads and they are served by different surfaces. Coding is the
high-bandwidth loop: the turn edits on the daemon's host and the client draws the transcript,
with a terminal on that same host beside it for the commands the operator runs themselves.
Knowledge is the low-bandwidth, asynchronous loop. They share one daemon because both need
the same things: a durable event log, tool execution, and the ability to keep working after
the client goes away.

## remote connectivity

Setting `daemon.listen` to an address in the daemon's managed config gives it a second listener
beside the unix socket.
There is no plaintext path: every connection is tls 1.3 with the hybrid post-quantum key
exchange and the peer's identity is its ed25519 key (rfc 7250 raw public keys). The daemon's
own key is created at `$XDG_STATE_HOME/stuffies-agent/identity.key` on the first start and its
public half is logged there to copy out; a client is admitted only when its public key is a line
in `$XDG_CONFIG_HOME/stuffies-agent/authorized_devices`, which is re-read on every handshake.

The client half is `client.remote` (the address) and `client.daemon_key` (the daemon's public
key as hex, pinned in the handshake) in the client's managed config; without `client.daemon_key`
it refuses to connect rather than trust whatever answers. A one-shot command (`sa run`,
`sa sessions`, …) uses that connection alone.

The terminal window holds both daemons at once. The local one is always attached, and the
remote one joins it when `client.remote` is set and the handshake succeeds; a host that does not
answer leaves the window working locally and says so once. Every session either daemon knows
about is a tab in the same strip, tagged with the host it is on (`1L` / `1R`, and the status
bar names it), because that is what decides whose files the turn edits.

`ctrl+p` (or `/project`) shows a single project list backed by the local daemon: all
projects live locally, with no local/remote host split. Selecting a group shows that group's
local projects; choosing a project opens it in the current tab when it is empty, or a new tab
when the tab already has a conversation. Checking into a project starts a background fetch
and fast-forward in a timed `git` tool call; the project opens immediately while pending local
changes, a diverged branch or an unavailable remote leave the worktree untouched and the
result appears under the tool call when it finishes. Working on another node is explicit
handover: `/handover` copies the local project and its sessions there and locks the local
copy, leaving the tab on the session that is now the remote host's; `/handback` brings them
back; `ctrl+h` toggles between handover and handback for the active tab.

`/goal <text>` sets the goal for the active tab's session and starts the first turn;
`/goal status` reports the goal loop and `/goal stop` closes it. The daemon owns the loop, so
closing the window or handing over leaves it running on the host that has the project.

`/project` opens the local group list, with a `+ create group` row even when the list is empty
(pressing `c` does the same). Picking a group shows that group's projects with an `+ add new
project` row that takes a project name and an optional repository url (a clone runs as a daemon
job with a progress screen showing its stage and elapsed time); `d` deletes the selected
project after the operator types its directory name to confirm. Deleting a project retires
its sessions; a tab working in it closes, and when it was the last tab a fresh session opens
on the first remaining project while the picker returns to the project list. If no projects
remain, the window keeps an empty landing tab with the create-group picker open rather than
inventing a placeholder project. Handed-over projects remain selectable from the picker;
selecting one opens a locked tab where only `/handback` (or `ctrl+h`) is allowed — the
session itself is the other host's tab now, so it is a remote tab rather than a local one. Closing the
last open tab retires its session and opens the project picker on an empty landing tab instead
of silently reusing the last project. In the group picker `d` deletes an empty group after typing
its name; non-empty groups must have their projects deleted first. Groups show how many
projects they contain, projects show how many folders and files they hold, and `/projects`
prints the grouped local list with those counts. `/project <group>/<name>` switches directly
and tab-completes like a directory would.

This is the ordinary way to use `sa` across machines, not an escape hatch, because the work
stays on the daemon's host: the client attaches, shows the transcript and sends the prompt.
`/term` opens a shell on that same host from the same client, so reaching for a second ssh
is never needed. That is what makes attaching the only thing a client ever does.

## the daemon's terminal

`/term` opens a shell on the host the daemon runs on and takes the screen. The daemon owns
the pty and the process; the client owns the screen. What crosses the wire is the raw byte
stream the shell writes and the bytes the operator types back, so the client draws the same
thing a local terminal would: the pty is `portable-pty` and the client parses the stream
with `vt100`, which is the one place an escape sequence becomes cells. Nothing on the daemon
renders anything, and nothing about the terminal is persisted: it is the operator's shell,
not part of the session's log.

`term.open` answers with a terminal id, `term.input` sends keystrokes, `term.resize` tells
the pty its size and `term.close` stops the shell. Output is pushed as `term.output` to the
connection that opened it and nowhere else; a connection that goes away takes its terminals
with it. `ctrl+d` leaves the terminal in the client, which is the one key the client keeps
for itself.

## what is deliberately not built

- A plugin host. `sa` is native code and there is no third-party extension API.
- Writing anything into the workspace. See the trace boundary below; this is absolute.
- Compatibility with another agent's config layout. `sa` keeps its own root, though it
  deploys per-project context with the same directory-naming scheme so one dotfiles module
  serves both.
- Multi-tenant processes. One daemon serves one unix user; several people are isolated by
  knowledge namespace, not by container.
- A permission system.

## the trace boundary

A turn leaves no trace in the directory it works on. Everything the agent writes for its own
bookkeeping lives under `$XDG_STATE_HOME/stuffies-agent` and `$XDG_RUNTIME_DIR`. The only
things that appear in a workspace are the changes the turn was asked to make.

The line is between what the agent writes and what the user's own commands write. Build
output from a command a turn runs belongs to the toolchain that produced it, and a project's
ignore file already covers it. What the agent must never do is add a cache, a marker or a
directory of its own.

This is why there is no permission system and why the one guard that remains is a checkpoint:
the user's defence against a bad turn is that their directory is exactly as they left it,
plus the edits they wanted. A recovery point that lives in their `.git` is not that.

### why not the workspace's `.git`

A ref and its objects there are a trace in the user's repository: they survive pruning until
a `git gc`, they grow the object store on every detached turn, and they make `git fsck` and
`git log --all` say things about `sa`. A shadow store is one directory, removed with `rm -rf`.

### why not `git stash`

`git stash push` cleans the worktree, which is the opposite of what a checkpoint wants, and
it mutates a shared list. `git stash create` avoids the list but silently ignores untracked
files, which is exactly what an agent writes. A commit over a tree built from the worktree
captures tracked and untracked files, changes nothing in place, and is removed by deleting a
ref.

### why gix's object and reference crates, and not the `gix` facade

This was the git binary, for one reason: git decides what a worktree holds — ignore rules,
file modes, symlinks — and a checkpoint's only job is to record exactly that, so a second
implementation of those rules risks a checkpoint that does not restore what the user had.

Two things changed the answer. The binary is a runtime dependency the daemon is not supposed
to have, and it costs a process per snapshot. And the risk that motivated it is now covered by
the tests rather than by the choice of implementation: the scenarios read every checkpoint back
with real git (`git log`, `git ls-tree`, `git rev-list`), so a store we write and git cannot
read is a red build rather than a surprise at restore time.

The rules are not re-derived. The walk uses the `ignore` crate, which is git's ignore
semantics as a library, and the tree is written in git's own object format and sorted the way
git sorts it. What stays ours is the snapshot walk, the commit, the refs and the store's
bookkeeping — nothing collects here, so unreachable objects are pruned by walking `objects/`,
which is safe because the store is ours and is never packed.

What is used is `gix-object` for the object format, `gix-hash` for the ids, `gix-discover` for
finding a repository and `gix-ref` for the references. What is *not* used is the `gix` facade,
which is the same project's everything-crate: it carries the network protocol, the transport,
revspec parsing, the diff engine and the index. A store of loose objects we wrote ourselves
never reaches any of it, and the four crates above are the part of it that a checkpoint does.
The loose object store itself is `crates/sa-core/src/odb.rs`: a zlib-compressed file named for
its own sha-1, with no packs, deltas or alternates to read.

## why no permission system

No autonomy levels, no allowlist, no policy file, no approval prompts. A tool runs, or it
fails because the path escaped the workspace. The earlier design had an autonomy field, an
allowlist and an interactive approval step; all three were removed because each was a second
place to state what the checkpoint already protects.

## why one dispatcher

One `Dispatcher` implements every protocol method. Transports are carriers around it and
contain no protocol logic. Adding a transport must not add a code path in the dispatcher;
adding a method must not require touching a transport. That is what keeps a unix socket, a
stdio proxy, an in-process pair and an HTTP carrier from drifting apart.

## why sqlite at rest

A daemon with several sessions writing concurrently needs atomic commit and crash safety. An
append-only text file needs hand-rolled locking and torn-tail repair, and a `kill -9`
mid-tool-call must not require a repair pass. There is one store and no bundle: a session
stays on the host that runs it, so nothing needs a transit format.

## why the epoch and not a clock

Fencing uses an integer counter, never wall-clock time. Clock skew between a laptop and a
server must not be load-bearing, and a lease that expires is a lease that can expire early.

## rejected alternatives, by decision

| decision | alternative considered | why rejected |
| --- | --- | --- |
| the work runs on the daemon's host | handing a session to a remote daemon and back | a bundle to write, a stale-owner epoch to fence and two copies of the log to keep in step, for a session that never needed to move |
| checkpoint in a shadow store | private refs in the workspace's `.git` | a trace in the user's repository |
| checkpoint by tree snapshot | `git stash push` / `git stash create` | cleans the worktree; ignores untracked files |
| checkpoints written by `git` | `gix`'s object and reference crates writing the format ourselves | a second implementation of what a worktree holds |
| epoch counter for fencing | lease timestamps | clock skew must not be load-bearing |
| tcp with tls 1.3 and raw public keys | SSH stdio for remote | one carrier for every surface; identity is a pinned key, not a host |
| HTTP served by the daemon | a separate gateway process | HTTP is a passive carrier; a gateway widens the failure domain |
| SSE with `Last-Event-ID` | websockets | would duplicate a reconnect protocol the daemon has |
| knowledge as markdown files | rows in a database | an opaque store nobody can diff or prune |
| FTS5 only | embeddings | no model call, adequate until it demonstrably is not |
| namespace ACL in the dispatcher | a container per tenant | one process to supervise instead of three |
| background review opt-in and bounded | on by default, unbounded | an unbounded review parked a session behind a decode |
| single-line composer plus `$EDITOR` | an in-terminal editor | an editor is a project of its own |
| sequential tool calls | parallel calls | revisited only if a measured turn is latency-bound |
| no theming layer | a pluggable theme registry | layout is code until there is a reason for it not to be |

## settled questions

- **Remote toolchain.** A pre-provisioned host is the contract. `nix develop` integration is
  deferred past v5.0. The daemon is not a build orchestrator.
- **Checkpoint retention.** Ten per session, pruned automatically, and anything older than
  seven days deleted with its objects. A checkpoint nothing will restore is a leak.
- **Web surface.** Served by the daemon over loopback HTTP with token plus header
  authentication, TLS terminated by a reverse proxy.
- **Knowledge isolation.** A namespace ACL enforced in the dispatcher.
- **Where a session lives.** On the host that runs its daemon, for its whole life. Handing
  one to another daemon is dropped rather than built: no bundle, no `handoff.*` method, and
  nothing left in the dispatcher that answers "not yet".

## still open

- Whether a terminal survives its connection, and whether a client should be able to attach
  to one another client opened. Today a shell belongs to the connection that opened it and
  ends with it, which is the simplest rule that leaves nothing running on the daemon's host.

## release order

The tests describe behaviour; the order the surfaces are wanted is history rather than a
requirement. v1.0 through v1.3 are built: the daemon, the event log, the model client, the
tools, the checkpoint store, goal mode, the line client, the terminal front end, the
encrypted tcp transport that lets a client attach to a daemon on another machine, and the
daemon-side terminal `/term` opens. v2.0 (web surface) and v3.0 (knowledge) are designed but
not built. v5.0 is packaging: the systemd unit, a Nix module, auto-spawn under a bind lock,
blob garbage collection and an optional `session.purge`.
