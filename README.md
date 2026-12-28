# LAMS

Local-first Agent Memory Server: what coding agents learn about a project, kept on your own machine.

Work in progress. Today it is a command line that saves, finds, revises and forgets memories. There is no MCP server
and no synchronization yet. **Do not store secrets in it**: the filter knows common shapes only.

## Install

Needs Docker with Compose, Git and a Rust toolchain. Memories live in [pgrust](https://github.com/malisper/pgrust), a
separate AGPL-3.0 program that its authors do not call production-ready yet: keep backups.

```sh
cp .env.example .env            # set LAMS_DB_PASSWORD
docker compose up -d --wait
cargo install --path . --locked
export LAMS_DATABASE_URL="postgres://lams:<password>@127.0.0.1:5442/lams"
lams init                       # once, on a new database
lams model install              # optional, about 130 MB: finds by meaning, not only by words
```

The model ([bge-small-en-v1.5](https://huggingface.co/BAAI/bge-small-en-v1.5), MIT) runs on the CPU and sends nothing
anywhere. Its files are pinned by checksum. On a host without network copy `model.onnx` and `tokenizer.json` there and run
`lams model install --from <directory>`. Memories saved before get their meanings from `lams reindex`.

If `lams` ever answers `not_initialized` on a machine that had memories, do not run `init`: the database is running on
another data volume.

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
[docs/decisions.md](docs/decisions.md) has the reasons behind the design.

## License

MIT OR Apache-2.0.
