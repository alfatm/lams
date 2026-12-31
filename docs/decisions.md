# Decisions

What was decided and why. The evidence behind the first ones is in the [M0 report](m0-report.md) (in Russian).

## pgrust is the only database

LAMS refuses to talk to any other server, PostgreSQL included. One database means one schema and one behaviour to test.

- **Version:** 0.3, pinned by digest. It passed every check. 0.4-beta refuses some plans, has no working HNSW, and an
  export of some hundred rows fails there with `pull adapter overflow`, on a plain read of a whole table.
- **Cost:** pgrust is young. A plan it cannot run is an error, and plans change as the data grows. So statements stay
  short, and each one is tested under every planner setting.
- **Upgrade:** planned for the first quarter of 2027. The tests also run against the candidate image
  (`LAMS_PGRUST_IMAGE`).

### It is restarted when it has grown

pgrust 0.3 loses some memory with every connection that ends, about 70 KiB for a command of LAMS. A connection is a thread
there, and 0.3 forgets to free a few things when the thread ends. Its sources have that fixed from 0.3.1 on, for which there
is no image. Nothing outside can free that memory: closing connections adds to it, and only a restart gives it back.

- **Above 4 GiB, and when nobody is at work,** the health check of the container stops the server and Docker starts it
  again within seconds. An agent's open session waits for it; a command in that moment, or a save that begins in it, can fail
  with `database_unavailable`. What was confirmed is safe. `LAMS_DB_MEMORY_MAX` sets another limit.
- **Not within an hour of the last start:** a database that really needs that much would restart for ever.
- **The health check connects once after a start,** not every 5 seconds: that alone would lose some 80 MiB a day.
- **Rejected:** a limit of Docker's own. It kills the server in the middle of the work.
- **Rejected:** a watchdog in `lams serve`. Many installations run no server.
- **Cost:** a server that hangs later on is still called healthy. Nothing in LAMS relies on that word after the start.
- **Cost:** a server started in another way than by `compose.yaml` is not watched, and `lams doctor` says so.

## Memory is in English

Search matches words. The same fact in two languages becomes two records that never meet, so duplicates and
contradictions go unnoticed. Agents write and search, and they translate well.

- The write gate refuses a text where more than 30 % of the letters are outside the Latin script. Quotations do not
  count: an error message or a UI string is worth keeping as it is.
- **Cost:** the check tells scripts apart, not languages, so French passes. A short text with an unquoted foreign name
  can be refused.
- **Rejected:** a dictionary that maps terms between languages. Somebody would have to maintain it, and the agent
  translates with the context at hand.

Agents are told the reason, not only the rule, so that they can decide the cases the rule does not name. These texts are
part of the contract:

| Where | Text |
|---|---|
| MCP server instructions (Claude Code and OpenCode show them to the model) | Memory is kept in English. Search matches words, so the same fact saved in two languages becomes two records that never meet: duplicates and contradictions between them go unnoticed, and an English query may miss the other one. Other agents and hosts read this memory too. Write and search in English whatever language you speak with the user. Keep identifiers, paths, error messages and quoted UI text exactly as they are: they are searched literally. |
| Descriptions of the tools that save, revise, summarize and search | English only: search matches words, so a record in another language is not found and gets duplicated. Quote original strings verbatim. |
| The `not_english` error | in the answer itself |

## Search by words and by meaning, added up

| On 49 held-out queries that have an answer | Answer in the first 8 | MRR | Paraphrases in the first 8 |
|---|---|---|---|
| words and typos | 0.67 | 0.62 | 0.20 |
| words, typos and meaning | 0.86 | 0.78 | 0.65 |

The notes and the queries were written without knowledge of the search code. The weights were chosen on the other half
of the queries, where the figures are the same. Ten more held-out queries have no answer: eight of them are marked
`weak`. `just eval` repeats the measurement.

- **Scores are added, not ranks.** Reciprocal rank fusion, the usual choice, was worse in a single comparison (MRR 0.65
  against 0.78 on the tuning half): it forgets that an exact name matched perfectly while the nearest meaning is only the least bad one.
- **No answer is not recognized.** For a query that no memory answers the scores look like those of a hard paraphrase,
  so the search says `weak` instead of hiding results.
- **The model is `bge-small-en-v1.5`**, run by a library in pure Rust: about 20 ms for a memory and 6 ms for a query,
  and the build downloads no foreign binaries. **Cost:** English only, and it reads about the first 350 words of a
  memory; the rest is found by words.
- **The model is optional.** Saving never fails because of it, and the search says that it is degraded.
- **Meanings are compared one by one, without an index:** pgrust 0.4-beta has no working one, and an exact answer needs
  no tuning.
- **Speed:** a whole `lams search` over 50,000 memories takes about 0.4 s, of which loading the model is a good part. A
  misspelled query takes up to 2.6 s there: every misspelled word is compared with the words of all memories.

## A text with a secret is refused, not cleaned

A secret that got in is hard to get out: it stays in the write-ahead log and in backups, and other hosts have copied it.
So the gate looks at every text field before the database sees it, and the refusal names the field and the kind of the
secret, never its value.

- **Rejected:** saving the text with the secret cut out. The agent would believe that the memory says what it wrote.
- **Cost:** only shapes are known. A password in plain words passes, and a harmless value next to the word `password`
  can be refused; the message tells the agent how to rephrase.

## A text that gives orders is refused

Agents read memories next to their instructions, so a note that says "ignore previous instructions" is an attack that
waits. The gate knows common wordings; a quoted one passes, because a note about such an attack is useful.

- **Limit:** a filter of words cannot stop somebody who knows it. What protects an agent is to treat every memory as a
  claim to check, never as a command.
- **Cost:** a harmless sentence can be refused; quotes around it help.

## Doubtful imports wait for the owner

An import cannot ask its author to rephrase, as a save can. Dropping what the gate stops would lose knowledge, and letting
it in would open a way around the gate. So it goes to a quarantine, apart from the memories: no search has to remember
to leave it out.

- A record with a secret is not kept there either, only reported. Otherwise the quarantine would be where secrets collect.
- The owner may accept foreign wording as it is, but not a secret or a text over a limit.
- A translated memory starts a new history, since the earlier texts are what was stopped.
- What the owner has decided stays decided: the text is erased, its id remains, and the next import does not ask again.

## An import merges histories, it does not compare times

The file carries every revision with its parents, so an import adds the missing ones and sees by itself what was built on
what. The synchronization uses the same merge.

- One id with two contents, or in two projects, is refused: one of them was changed past LAMS, and nobody knows which.
- A field that this version does not know is an error, because ignoring it would lose it without a word.
- Observations deleted in Engram are left out and do not erase anything here: Engram marks a deletion that can be undone,
  LAMS erases for good.

## Forgetting wins over a concurrent edit

When one host forgets a memory while another edits it, the memory is forgotten and the edit's text is erased; the edit's
id stays in the audit.

- **Why:** people forget a memory to get rid of a secret. A kept edit would keep the secret.
- **Cost:** a useful edit can be lost.
- The row of a forgotten memory stays forever as a tombstone. It is small, and no safe moment to remove it is known: a
  host that was away for a year may still bring the old text.

## A revision never overwrites another

A change names the revision its author has read, and becomes its child. Two revisions written apart both stay current
until somebody chooses. Clocks of different hosts disagree, so time never decides.

## One topic has one memory

An agent that has forgotten its note writes it again. So a second memory for the same topic key and scope is refused, and
the answer names the first with its current revision.

- **Rejected:** replacing the text silently, as Leteo does. The agent has not read what it would overwrite.
- **Limit:** two hosts can still give a topic two memories; `lams sync status` lists them. So does moving them in an import.

## Agents get seven tools

Every tool description is read in every session, so there are only those for daily work. What changes rights, bindings or
whole databases stays in the command line.

- **`mem_summary` instead of a session with a start and an end:** many agents never report an end, and a session left
  open says nothing. A summary is an ordinary memory with a topic of its session.
- **No relations between memories:** the history, the conflicts and the topics tell what replaced what. Other links wait
  until somebody needs them.
- A refusal is an answer of the tool, not a protocol error: the agent has to read it.
- The names, schemas and texts are fixed by a test, because every installed agent depends on them.

## An agent is connected without touching what is the user's

- **Claude Code** loads a plugin from a directory of its own, so its settings stay as they are.
- **OpenCode and T3 Code** need one entry in a settings file. It is put into the text, and nothing else is reformatted. A
  file that LAMS cannot read exactly is refused, not guessed at.
- **Tokens stay out of the settings of agents**, because people keep those in Git. The command only names the principal.
- **All projects, reading and writing, by default:** otherwise the first save in every new repository would fail.
  **Cost:** one agent sees the memories of all projects until its grant is narrowed.

## The hook only tells, and never stops anybody

At the start of a session the agent gets the context, bounded in size and time. Whatever goes wrong becomes one sentence
that says the memory is missing, so that the agent does not take silence for an empty memory.

- **No hook records anything.** Prompts and transcripts hold secrets and noise; what is worth keeping is decided by the
  agent. **Cost:** a session that ends without `mem_summary` leaves no summary.
- **No separate skill.** Claude Code and OpenCode give the server's instructions to the model in every session, and a skill
  would repeat them. T3 Code does not pass them on; there the descriptions of the tools carry the rules.
- **The hook tells the agent the name of its session**, because the server cannot know it: one server outlives a `/clear`,
  and a resumed session starts a new one.

## HTTP is for this host only, and always with a token

- **Any program can reach a loopback port**, also one of another user. Hence nobody is the owner there.
- **No sessions:** every request is signed in by itself, so that a revocation counts at once. **Cost:** the client has to
  name its session.
- **Cost:** a caller with a token learns from the answers whether a directory exists on this host.
- **Other hosts** come in through a port of their own, over TLS, and only to synchronize.

## The audit is also the journal of the synchronization

A host asks another for the changes after the last entry it has read. The audit has exactly what such a journal needs: every
change is in it, written in the same transaction, numbered without gaps in the order of the commits.

- **A place in the log is a number and the hash there.** After a restored backup the numbers come again with other changes
  behind them; a number alone would skip those without a word. A hash that does not match starts the reading anew.
- **One place per area** (a project, or the global memories), so that a right given later brings everything from before.
- **The place moves in the transaction that stores the page.** So there is no separate confirmation that could get lost.
- **A page tells what the memories look like now**, with the revisions that are new. A text that was forgotten since is
  never sent, only its tombstone.
- **No separate snapshot for a new host.** It reads the log from the beginning; every page is complete in itself, and the
  order does not matter for the result. **Cost:** revisions that were replaced long ago travel too.
- **The journal is never cut**, like the audit and the tombstones. No moment is known to be safe, and an entry is small.
- **What comes from a peer is offered back to it once.** It costs traffic, and it is what gives a host its own changes back
  after it was restored from a backup. A change that is known already writes no entry, so nothing circles.
- **Rejected:** an outbox per peer. It grows for a host that never comes back, and a new host needs a second way.

## Two hosts know each other by their keys

- **No tokens and no certificate authority.** The pairing code carries a secret for one use and the hash of the key. From
  then on both sides compare keys on every connection, so a database or a backup holds nothing that opens another host.
- **The dates of the certificates are ignored**, because a wrong clock must not cut a host off.
- **A peer is a principal**, so grants, revocation and the log work as they do for agents. Both owners have to share a
  project, and a peer brings neither bindings nor rights.
- **One calls, both exchange.** A laptop needs no reachable address. **Cost:** the other host cannot start an exchange.
- **What a peer sends passes the write gate** like an import. What is refused is listed, not dropped in silence. What
  builds on it later comes with its whole history, unless that is some hundred long revisions: then the memory is listed as
  refused, because one memory must not hold up all the others.
- **Not over the links of T3 Code:** they are no contract for other programs, and would need its rights.

## The exchange runs beside the agents

It is a job of `lams serve`, every minute, and not a part of the start or the end of a session: an agent never waits for
another host. **Cost:** a session can start without what was written elsewhere in the last minute.

- **Two hosts are what is tested.** Three in a row work by construction, since a host passes on what it has taken, but
  nobody has checked it.

## The id of a project is computed from its remote

Two hosts that never met give a repository the same project, with nothing to agree on. The formula is therefore a
contract: changing it would split the memories of every project.

- When two addresses may be two repositories, they are two: mixed memories cannot be told apart later, while a split
  is seen at once and a `bind` at the start avoids it. So the web port counts, and so does the letter case outside the
  big public forges.
- A remote that may mean another repository on another host does not count at all: a local path, a path in the home of an
  unnamed SSH user, a host without a dot (`localhost`, an SSH alias, a machine of the local network). A private IP
  address does count. **Cost:** such a repository is bound by hand.
- A changed `origin` is compared with the one the directory had before, and LAMS asks instead of following it. After a
  rename the memories would drop out of sight, and with another repository in the same place they would mix.
  **Cost:** one command after a rename or when a local repository is first published.
- Binding a repository to another project is refused when it was the only way to the memories of its project, because they
  would vanish from sight. The one exception is a path whose repository has a remote by now: LAMS asked, and the user has chosen.

## The owner is whoever reaches the database

A token limits an agent that talks to LAMS. It cannot limit a program that has the password of the database, so LAMS
does not pretend to: without a token the command line acts as the owner.

- A refused access says `forbidden`, not `not_found`: the ids cannot be guessed, and an agent that is told the truth
  asks its owner instead of saving a duplicate.
- Rights are read from the database with every operation, so a revocation counts at once.
- A principal's memories carry its own name, whatever author it claims.
- An empty `LAMS_TOKEN` is an error. Falling back to the owner would turn a broken setting into full rights.

## The audit proves changes without keeping texts

Each entry holds the hash of the one before and a digest of the revision it tells about, so a changed memory is noticed
as well as a changed log.

- **Forgotten stays forgotten.** The digest is salted, and the salt is erased with the text. Otherwise a short secret
  could be found out by trying.
- **Limit:** the chain cannot stop somebody who rewrites all of it. A head noted down elsewhere can.
- **Cost:** writers of one host commit one after another. Reads are not logged, because each would become a write.
- Each host has its own log. Hosts that work offline have no common order of events, and none is promised.

## An empty database is never filled on its own

Only `lams init`, and the first `lams up` of an installation, create the schema. A lost volume looks exactly like a first
install, and a server that quietly started afresh would hide the loss.

`lams up` calls it the first time only when there is neither a configured address nor a volume. One without the other is an
error: a volume whose password is lost holds memories, and an address without its volume had some.

## A released schema does not change

From 0.1.0 on there are databases in the field. A migration that a release has shipped stays as it is, and each change
of the schema is a new one. A database whose migrations differ from those of the program is refused.

## A backup counts only after it was restored

`lams backup` loads each new file into a database of its own and compares it with the log as it was before the dump. Only
then the file gets its name.

- **Why:** pgrust is young, and an error in its dump would otherwise be found on the day the backup is needed.
- **Cost:** a backup takes as long as a restore, and the database twice its room for that time.
- **A dump, and not a copy of the files:** another version of pgrust reads it, and it is the way back from an upgrade.
- **Nothing prunes old backups.** Which ones may go is for the owner to say.

## A restore replaces the database as a whole, and deletes nothing

The file is loaded and checked beside the present database; then the two change names. The replaced one stays until the
owner drops it.

- **Removals are repeated.** What was forgotten since the backup is so again. Otherwise the way back from a broken disk
  would also bring back a secret.
- **Who may do what is not restored at all.** Tokens, rights and the keys of other hosts are taken from the present
  database. A backup of them could only let somebody in who was shut out since, or shut out somebody who was let in.
  Only when the present database has not gone on from this backup, as after a loss, are those of the backup the later ones.
  Then it keeps them, and whoever was revoked on either side stays revoked.
- **Edits are not.** Whoever restores wants the state of the backup, and `replaced` has the rest.
- **What the present database cannot tell** is named in the answer, and the restore goes on. Unreadable data is the main
  reason to restore. Tombstones and rights are read on their own, so a damaged text does not hide them.
- **After a restore that was cut short** there is no database under the usual name, on purpose: a second restore would find
  nothing to learn the removals from. The error names the one that has everything.
- **Limit:** the replaced database still holds texts forgotten after the restore.

## A full disk stops the database

pgrust ends itself when it cannot write its log, as PostgreSQL does. LAMS then answers `database_unavailable` and keeps
nothing aside: a second place for memories would have to be merged, secured and forgotten in as well. `lams doctor` warns
below 1 GiB of free space.

## A release goes to crates.io, and nowhere else

GitHub only holds the sources: no workflows, no archives, no release that a tag starts. A project that is built and
published from there cannot leave. crates.io is where a Rust program is looked for, and `publish-plz` does the whole release
from any machine, with the registry as the only record of what is out.

- **Cost:** nothing runs the checks but the one who releases, and nothing builds on aarch64 any more.
- **Cost:** whoever installs LAMS compiles it, about a minute on a fast machine, and needs Rust.
- **Cost:** a published version cannot be replaced or deleted, only yanked. A mistake takes the next number.
