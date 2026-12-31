# Changelog

## 0.1.1

The first published release. Linux on x86_64 and aarch64.

- Memories of coding agents in a local [pgrust](https://github.com/malisper/pgrust) database, with their whole history.
  Two edits at once stay side by side until somebody settles them.
- Search by words, typos and meaning. The model runs on the CPU and sends nothing anywhere.
- MCP, HTTP and a command line. `lams connect` sets up Claude Code, OpenCode and T3 Code.
- Hosts exchange their memories directly and encrypted, without a server in the middle.
- `lams up`, `backup`, `restore` and `doctor`. A backup counts only after it was restored once.

What to know before you use it:

- Its authors do not call pgrust production-ready yet. Make backups.
- Memories are kept in English only.
- The filter for secrets knows common shapes only. Do not store secrets.
- pgrust 0.3 loses some memory with every connection. Above 4 GiB, and when nobody is at work, the database restarts by
  itself within seconds; a command in that moment can fail with `database_unavailable`. `LAMS_DB_MEMORY_MAX`, in bytes, sets
  another limit.
- Every open agent takes about 300 MiB with the model installed.
- The exchange was tried between containers over a bad line, not yet between two machines. Not tried either: more than two
  hosts, Podman, and weeks of work
  without a restart.

## 0.1.0

Tagged, but never published. If you have built it, run `lams up` once with 0.1.1: it makes the container anew, on the same
data. In 0.1.0 the database never restarts by itself, and its health check alone loses some 80 MiB of memory a day.
