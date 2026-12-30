# Benchmarks

Measured on 2026-12-29 on one machine (48 threads, NVMe, Linux 7.4), everything in containers. The figures were the same
in three runs within a few percent.

## LAMS, Leteo and MemHouse on the same notes

150 notes and 120 queries of [tests/search](../tests/search), each server with the settings its authors have chosen, asked
through MCP over a pipe as an agent does it. Leteo is `14434a2`, MemHouse `3a2397a` (2.0.0-rc.3 on PostgreSQL 18, coding
template), both built from source.

**Read this first.**

- The notes were written for this project. LAMS chose its weights on one half of the queries. Only the other half counts
  below, but the kind of notes is still the one LAMS was made for.
- 49 queries are few. One of them is 0.02, so the lead of 0.08 over Leteo is four queries: a hint, not a proof.
- Leteo and MemHouse do things that are not measured here, and so does LAMS.

| | LAMS | Leteo | MemHouse |
|---|---|---|---|
| Answer in the first 8, all 49 queries | **0.86** | 0.78 | 0.73 |
| MRR | **0.78** | 0.65 | 0.62 |
| ... paraphrases (20): in the first 8 / MRR | **0.65 / 0.47** | 0.55 / 0.25 | 0.50 / 0.35 |
| ... identifiers (12) | 1.00 / 1.00 | 1.00 / 1.00 | 0.83 / 0.79 |
| ... key words (10) | 1.00 / 1.00 | 1.00 / 1.00 | 0.90 / 0.85 |
| ... typos (7) | **1.00 / 0.93** | 0.71 / 0.71 | 1.00 / 0.78 |
| No result for the 10 queries that nothing answers | 0 | 0 | 0 |
| Notes found by their own title | 150 of 150 | 150 of 150 | 128 of 150 |
| Search, ms: p50 / p95 | 21 / 38 | **1.8 / 3.5** | 7 / 8 |
| Save, ms: p50 / p95 | 28 / 34 | **1.2 / 1.8** | 1.0 / 2.4, answers before it is done |
| CPU for one search, ms | 22 | **1.7** | 20 |
| Memory: server of one agent, MiB | 301 | **32** | 614 |
| Memory: database, MiB | 380 | none | 160 |
| Answer to a search, bytes | 2,700 | **1,700** | 3,400 |
| 8 agents at once, 320 notes | all saved in 1.2 s | all saved in **0.9 s** | 0 to 3 of 8 agents did not start |

- **LAMS finds the most and costs the most time.** Its search is about ten times slower than that of Leteo. An agent that
  thinks for seconds does not notice 20 ms; 300 MiB for every open agent it may.
- **Leteo is far lighter:** SQLite in the process, and a model of 12 MB where the others have one of 130 MB.
- **MemHouse left 22 of the 150 notes out.** It took 18 for newer versions of others and held 7 back as candidates.
  That explains a part of its lower figures. Agents that start at the same moment block each other in its database
  (`deadlock detected`), and some of them end.
- **Nobody says "nothing fits".** LAMS marks 8 of these 10 answers `weak`, Leteo adds a hint to check each result.

## The exchange between two hosts

| | Bytes, both directions, with TLS |
|---|---|
| Nothing new | 5,900 |
| One new note | 9,100 |
| 150 new notes with 46,500 bytes of text | 230,000 |

Once a minute without news this is 8.5 MB a day.

## Holding out

25 minutes on two hosts that exchange every 5 seconds. On each, one agent saved, corrected, forgot and searched without a
pause through the command line, with 1,240 saves.

| | |
|---|---|
| Afterwards | both hosts hold the same 2,632 memories and tombstones, and both logs verify |
| Memory of `lams serve` | about 300 MiB from the beginning to the end |
| Memory of the database | **grew from 380 to 690 MiB**, evenly |

The growth is in pgrust 0.3, which loses memory with every connection that ends. Measured with `lams search`, one after
another:

| | |
|---|---|
| 0.3, 4,500 commands of LAMS 0.1.0 | from 367 to 777 MiB, evenly: 90 KiB for each |
| 0.3, 1,500 commands since a command makes one connection and not two | 71 KiB for each |
| 0.3, 3,000 searches over one connection | 11 MiB in all |
| 0.4-beta, 5,000 commands | levels off near 600 MiB |

Above 4 GiB the database restarts by itself: [decisions.md](decisions.md#it-is-restarted-when-it-has-grown). Longer runs than
25 minutes were not made.

A power cut and a full disk: `scripts/check-failures.sh`, results in [m0-report.md](m0-report.md).

## Again

```sh
bench/run.sh <directory with lams, leteo and memhouse> <model of LAMS> <model of Leteo> <directory for the results>
bench/two-hosts.sh <lams> <model of LAMS> [minutes]
just eval                                        # the search alone, with every query that it misses
```
