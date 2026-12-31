# LAMS

Local-first Agent Memory Server: what coding agents learn about a project, kept on your own machine.

Agents reach it over MCP, programs over HTTP, and you by the command line. Hosts exchange their
memories directly, without a server in the middle. **Do not store secrets in it**: the filter knows common shapes only.

## Install

Needs Linux, Docker with Compose, and Git. Memories live in [pgrust](https://github.com/malisper/pgrust), a separate
AGPL-3.0 program that its authors do not call production-ready yet: keep backups.

With Rust 1.99 or newer and a C compiler:

```sh
cargo install lams --locked
lams up                         # starts the database and prepares it
lams model install              # optional, about 130 MB: finds by meaning, not only by words
lams doctor                     # what is missing, and what to do about it
```

For a new version run `cargo install` and `lams up` again.

`lams up` makes a password, keeps it in `~/.config/lams/config.json`, and starts pgrust on `127.0.0.1:5442` (`--port`).
The memories are in the volume `lams_data`. It is safe to repeat, also after a first start that did not get through, and
never fills an empty database in the place of a known one.

The model ([bge-small-en-v1.5](https://huggingface.co/BAAI/bge-small-en-v1.5), MIT) runs on the CPU and sends nothing
anywhere. Its files are pinned by checksum. Memories saved before get their meanings from `lams reindex`.

If `lams` ever answers `not_initialized` on a machine that had memories, do not run `init`: the database is running on
another data volume, or the volume is lost. In the second case `lams restore <file>` brings the last backup back.

<details><summary>On a host without network</summary>

On a host with network, with `<image>` from `compose.yaml` and its digest `sha256:…`:

```sh
docker pull <image> && docker save <image> -o pgrust.tar
```

Carry over `pgrust.tar`, `model.onnx` with `tokenizer.json`, and the `lams` program, built on a system whose glibc is no newer.
Then on the other one:

```sh
docker load -i pgrust.tar
docker tag sha256:… malisper/pgrust:v0.3      # a loaded image has no name, and `lams up` looks for this one
lams up
lams model install --from <directory>
```

Docker has to use its containerd image store there, the default of new installations since version 29. The older store does
not keep the digest that `lams up` looks for.

</details>

<details><summary>With a database of your own making</summary>

`compose.yaml` and `.env.example` start the same container by hand, and any pgrust elsewhere works too. Set
`LAMS_DATABASE_URL="postgres://<user>:<password>@<host>:<port>/<database>"` and run `lams init` once, on the empty database.
`backup` and `restore` need the container of `lams up`; elsewhere use `pg_dump` and `pg_restore`.

</details>

pgrust 0.3 loses some memory with every connection. Above 4 GiB, and when nobody is at work, the database restarts by itself
within seconds; a command in that moment can fail with `database_unavailable`, so repeat it. For another limit run `lams up` with `LAMS_DB_MEMORY_MAX=<bytes>`, every time.

To keep `lams serve` running, for HTTP or for the exchange with other hosts, `~/.config/systemd/user/lams.service`:

```ini
[Service]
ExecStart=%h/.local/bin/lams serve
Restart=always
RestartSec=5

[Install]
WantedBy=default.target
```

`systemctl --user enable --now lams`, and `loginctl enable-linger` to have it without a login.

### Backups

```sh
lams backup                     # to ~/.local/share/lams/backups, or to a file you name
lams restore <file>
```

| | |
|---|---|
| Is it good? | `backup` restores every new file into a database of its own and checks the audit there, before the file gets its name |
| In the file | everything in the database, in plain form: memories with their history, principals, peers, the audit |
| Not in the file | `~/.config/lams`: the password, the tokens, and the key of this host. Copy it too, or make new ones and pair again |
| Restoring | agents are cut off for a moment. A file that is damaged or does not fit changes nothing |
| Forgotten since the backup | stays forgotten |
| Tokens, rights, other hosts | stay as they are now. Nobody gets back in with an old token, key or right |
| `not_repeated` | what of these two the present database could not tell, because it is damaged, gone, or older than the backup. As much as the backup knew is back then: look at `lams principal list` |
| The database from before | stays beside as `replaced`, with every text in it, until you drop it: `docker exec lams-pgrust-1 dropdb -U lams <name>` |
| Cut short in the middle | every command answers `database_missing` and names the database that has everything, and how to bring it back. Nothing is lost |
| Old files | nothing deletes them, and a memory that you forget stays in the older ones |

For one every day: `0 13 * * * $HOME/.local/bin/lams backup` in `crontab -e`. `lams doctor` warns when the newest is older than a week.

### Upgrades

Install the new `lams`, stop what runs the old one, then `lams up`. When the image of pgrust or the schema is another one, it makes a
backup first and names the file. If you have removed the container before, it cannot see that the image is another one: run
`lams backup` yourself then. To go back, install the old `lams`, run `lams restore <file>`, then `lams up`. What was
written in between is then in the `replaced` database only; look at `not_repeated` too.

## Use

```sh
lams save --type decision --title "Tokens live in the keyring" --content "Files leaked twice through backups"
lams search "where do we keep tokens"
lams get <id>
lams revise <id> --expected-revision <revision> --content -    # reads the text from the standard input
lams forget <id> --expected-revision <revision>
```

Every answer is one JSON object, `{"ok": true, "data": …}` or `{"ok": false, "error": {"code", "message", …}}`, and the
exit code is 1 on an error. Only `--help` and `--version` print plain text.

| Rule | Value |
|---|---|
| Language | English; other languages only inside double quotes or backticks |
| Secrets | refused: known token formats, private keys, passwords in URLs, `password = …`; placeholders like `<token>` pass |
| Orders to the reader | refused: "ignore previous instructions", marks of a chat template and the like; quoted ones pass |
| Title | one line, up to 200 characters |
| Content | up to 32 KiB |
| Other fields | up to 512 bytes |
| Changing a memory | names the revision you have read; if it is no longer current, nothing is saved. In a conflict it names every current one, the base first |
| Forgetting | erases the text of every revision for good; the id stays, so the text cannot come back |

`forget` removes the text from the database's answers at once. Its bytes can stay in the data files until pgrust reuses
the space, and in the write-ahead log and in backups made earlier.

A topic (`--topic-key auth/token-storage`) stands for one lasting question and has one memory in its scope. Saving a
second one is refused with `topic_taken` and the id of the first: revise that.

### Agents

```sh
lams connect claude-code --dry-run    # shows every file and the rights, writes nothing
lams connect claude-code
```

| Agent | Gets | Written to |
|---|---|---|
| `claude-code` | the tools, and what to know at the start of a session and after a compaction | a plugin of its own, `~/.claude/skills/lams` |
| `opencode` | the tools, and what to know at the start of a session | a plugin of its own, and one entry in `opencode.json` |
| `t3code` | the tools, for every agent that T3 Code starts | one entry in the `settings.json` of T3 Code |

- The agent becomes a principal of its own, with a token in the settings of LAMS and the right to read and write every
  project. Narrow it with `lams principal ungrant` and `grant`; `lams principal revoke` shuts it out.
- In the files of others LAMS adds its entry and leaves the rest as it is. It refuses a file with comments, and one that
  has a `lams` of somebody else.
- Running it again is safe, and needed after `lams` has moved to another place. Hooks and scripts of the plugins are written
  anew then.
- Claude Code and OpenCode bring their own connection into T3 Code. Connect `t3code` only for agents that have none,
  or the others see the tools twice.
- Without the database an agent is told so within three seconds and works on.

Any other agent with MCP takes the command `lams --as <name> mcp`, in the directory of the project. Make the principal
first and put its token into `tokens/<name>` (see Settings).

| Tool | Does |
|---|---|
| `mem_context` | what to know at the start: pinned memories, conflicts, constraints, preferences, conventions, the last three summaries, decisions and what is due for a check, within `max_bytes` of memories |
| `mem_search`, `mem_get` | find snippets, read a memory whole or with its history |
| `mem_save`, `mem_revise` | write a new fact, change one on the revision that was read |
| `mem_summary` | hand the session over to the next one; calling it again replaces the summary |
| `mem_forget` | erase for good |

In a directory that belongs to no project the search and the context show the global memories and say so.

Everything else stays with you and the command line. An agent starts without the database too: its calls answer
`database_unavailable` until the database is back. After `lams model install` restart what is running.

A session is one run of `lams mcp`, or what `LAMS_SESSION` says. A summary goes under the name that the agent was told at
the start instead, so that a resumed session goes on with its own.

### HTTP

`lams serve` listens on `127.0.0.1:5443` for the programs of this host. It accepts loopback addresses only, because
tokens are sent in the clear.

| Request | Does |
|---|---|
| `POST /v1/<tool>` | calls a tool above with a JSON object of its arguments |
| `GET /v1/tools` | lists the tools with the schemas of their arguments |
| `POST /mcp` | MCP (streamable HTTP, without sessions) |
| `GET /health` | says whether the database answers; needs no token |

- Every request needs `Authorization: Bearer <token>`. Nobody is the owner here.
- `directory` is required where a tool takes it, as an absolute path on this host.
- The header `Lams-Session` names the session. Without it there are no summaries and no memories of a session.
- Under `/v1` and `/health` the tools answer with the same JSON envelope as the command line. The status follows its error: 400 for what to correct,
  401, 403, 404, 409 for conflicts and unclear projects, 410 for a forgotten memory, 503 without the database.

### Several hosts

Each host has its own complete database and works alone. Two hosts that can reach each other, over NetBird for example, make
their memories equal in the background. Only one of them has to be reachable: the other calls, and both get what they lack.

```sh
# On the host that can be reached. 100.64.0.2 stands for its address in the private network.
lams serve --peers 100.64.0.2:5444
lams peer pair laptop --all                    # prints a code for one host, valid for ten minutes
# On the other one
lams peer add https://100.64.0.2:5444 --name nas --all --code -    # reads the code from the standard input
lams sync now                                  # the first exchange, at once
lams serve                                     # goes on by itself, every 60 seconds
```

| What | How |
|---|---|
| What is shared | what **both** sides name: `--project <id>`, `--global` or `--all`. More with `lams principal grant <peer>`, less with `ungrant`. The project of a repository has the same id on every host, `lams project show` prints it |
| One way only | `--level read` gives the other host ours and takes nothing from it |
| What stays at home | memories of a single session, the quarantine, principals, tokens, the audit, bindings made by hand |
| Without the network | nothing changes for the agents, also when `--peers` names an address that is not up yet. The next exchange goes on where the last one stopped |
| Interval | `lams serve --sync-every <seconds>`. A host that does not answer is tried less often, at the latest every five minutes |
| Shutting a host out | `lams principal revoke <peer>`, at once. What it has already got stays there |
| A new key, or a revoked host back again | `lams peer pair` with the same name, then `peer add`. The old key and the old rights end with the first of them |
| Versions | both need a `lams` that speaks the same version of the exchange; otherwise it stops with `protocol_mismatch` and loses nothing |

The search by meaning finds what came over after `lams serve` has read it in the background, some texts a second, or after
`lams reindex`. The search by words finds it at once.

A project that was bound by hand has to be bound on the other host too: `lams project bind --project <id>`.

`lams sync status` shows for each peer how many changes are still to get and to give, the last error, and what needs you:

| In the answer | Means |
|---|---|
| `conflicts` | written on both hosts at once: `lams revise` with every current revision |
| `topics_with_several_memories` | both hosts have answered one question: revise one memory, forget the others |
| `refused` | kept on the other host only, with the reason. `lams sync now --full` on the host that calls tries again. A secret in an old revision stays refused: save the memory anew there and forget the old one |
| `quarantined` | wait in `lams quarantine list` |
| `projects_without_directory` | nobody here has opened such a repository yet. One with a remote is found by itself, others need `project bind` |

Forgetting reaches the other host with the next exchange, and a restored backup does not bring a text back once it has
exchanged with a host that knows better. A host that is switched off or shut out keeps its copy: nobody can erase that
from here.

The key of a host is in `node.pem`. Do not copy it to another one.

### Settings

| File in `~/.config/lams` | Holds |
|---|---|
| `config.json` | `{"database_url": "postgres://…"}`, used without `--database-url` and `LAMS_DATABASE_URL` |
| `tokens/<name>` | the token of the principal that `--as <name>` stands for |
| `node.pem` | the key by which other hosts know this one, made when it is first needed |

Files that other users can read are refused (`chmod 600`).

| Variable | Does |
|---|---|
| `LAMS_CONFIG_DIR`, `LAMS_BACKUP_DIR`, `LAMS_MODEL_DIR` | move these directories |
| `LAMS_INSTANCE` | the name of the container and the volume, for a second installation on one host; `lams` without it. It needs a `LAMS_CONFIG_DIR` and a port of its own |

### Search

`lams search` takes a question, words or an identifier in any spelling: `refreshToken` finds `refresh_token`. It looks at
global memories, at those of the project and of the branch that is checked out, and with `--session` at those of a
session. The answer has short snippets; `lams get` shows the whole text.

| In the answer | Means |
|---|---|
| `weak` | the words of the query hardly occur: judge whether the results are about it at all |
| `degraded` | why something may be missing, and what to run |
| `conflict` | the memory has another current revision that says something else |
| `review_due` | its author wanted it checked by now |

### Projects

A project is the `origin` remote of the repository, however it is spelled, so clones and worktrees share it on every
host. Bind by hand:

- a repository without a remote, or with one that other hosts may read differently: a local path, `host:path` without a
  user, or a host without a dot (`localhost`, a machine of your network, an alias from `~/.ssh/config`);
- a clone from a self-hosted server under another address: the web port and the letter case of the path count;
- a fork that belongs to its upstream.

```sh
lams project show
lams project bind --new "My project"
lams project bind --project <id>
lams project bind --remote      # back to the project of its own remote
```

When the `origin` of a directory changes and its project has memories, LAMS answers `project_ambiguous` until you bind it
again: the repository may have been renamed, or another one may have taken its place. An `origin` you have already
answered for is not asked about again. Memories stay in the project they were saved in, also when a repository is bound
elsewhere later.

### Moving memories

```sh
lams export memories.jsonl                    # on one host
lams import memories.jsonl --dry-run          # on another: what would happen
lams import memories.jsonl
engram export engram.json --all               # from Engram
lams import engram.json --engram --project api=<id>
lams reindex                                  # gives the new memories their meanings
```

An import only adds: all of the file or, after an error, nothing. Repeating it changes nothing. The file holds the texts in
plain form with their whole history, but no local paths, principals, audit or quarantine. It is no backup of the database.

| In the answer | Means |
|---|---|
| `forgotten` | forgotten on the other host, and therefore erased here too |
| `quarantined` | the write gate would refuse them: not in English, orders to the reader, over a limit |
| `refused` | kept nowhere: a secret, or a record that contradicts what is here |
| `elsewhere` | the remote leads to another project here; `lams project bind` changes that |
| `unbound` | no directory leads to the project yet: run `lams project bind --project <id>` in its repository |

A memory edited on both hosts gets two current revisions and is marked `conflict`. `lams revise` with both as
`--expected-revision` settles it.

Memories in quarantine are never searched or shown to agents. The owner decides:

```sh
lams quarantine list
lams quarantine show <id>
lams quarantine accept <id> --title "…" --content "…"    # translated; without a text it is saved as it is
lams quarantine drop <id>
```

From Engram come the living observations with their last text; its export has no earlier ones. `--project` puts those of
an Engram project into one of LAMS, the others become projects of their own. Prompts, relations and sessions stay behind
and are counted in `left_out`. Import once, when you move over: an observation saved again in Engram since then comes in
as a `conflict`, because the export does not tell what it was made from. A superseded observation can be read, but the search does not show it.

### Access

Whoever has the address of the database is the owner and may do everything. Agents that go through LAMS get a token
instead, and see only what it was granted:

```sh
lams principal add claude                                  # prints the token, once
lams principal grant claude --project <id> --level write   # or --global, or --all
lams principal revoke claude                               # at once and for good
LAMS_TOKEN=<token> lams search "retries"
```

Binding projects, principals, the audit, `reindex`, export, import and the quarantine stay with the owner. A refusal names the project it is about, so
that the owner knows what to grant.

### Audit

Every change of a memory, a binding or a principal is in a log with its author, and so are refused accesses and secrets
refused in a memory. The log never holds a text of a memory. Reading is not logged. `lams audit log` shows it.

`lams audit verify` finds entries, memories and tombstones that were changed, added or removed past LAMS. It prints the
`head` of the log. Keep that somewhere else: `lams audit verify --head <head>` later proves that nothing up to there
was rewritten or cut off. Without it, somebody with full access to the database can rewrite the log as a whole.

Not checked: principals, grants, bindings and the quarantine themselves, and what the search derives from the texts. The log only tells
which of them went through LAMS.

## Development

`just check` before every commit, `just test` for the tests against a throwaway pgrust, `just eval` for the quality of the
search.
`just deny` checks the dependencies.
`scripts/check-install.sh <lams>` installs, damages and restores it as on a new host. `scripts/check-failures.sh <lams>`
cuts the power and fills the disk. `scripts/check-hosts.sh` lets two hosts, containers with clean Debian, exchange over a slow line
that loses packets and breaks.

A release is `publish-plz update`, the version in `CHANGELOG.md`, a commit, then `publish-plz publish -- --locked`. Nothing runs
these checks by itself: run all of them before it. The two that take `<lams>` want the program that `cargo install --path . --locked` made.

[docs/decisions.md](docs/decisions.md) has the reasons behind the design, [docs/benchmarks.md](docs/benchmarks.md) the
figures, also beside Leteo and MemHouse.

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), as you like.
pgrust is a program of its own under AGPL-3.0: `lams up` gets its unchanged image from its authors.
