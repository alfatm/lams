# Changelog

## Unreleased

- The database restarts by itself when pgrust 0.3 has grown above 4 GiB and nobody is at work. `LAMS_DB_MEMORY_MAX`, in
  bytes, sets another limit.
- It grows more slowly: its health check no longer connects every 5 seconds, which lost some 80 MiB a day even without any
  agent, and a command makes one connection instead of two.

Run `lams up` once after the update: it makes the container anew, on the same data.

## 0.1.0

The first release. Linux on x86_64 and aarch64.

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
- pgrust 0.3 keeps some memory of every connection. `lams doctor` says when its container needs a restart.
- Every open agent takes about 300 MiB with the model installed.
- Not tried yet: the exchange between two machines over a real network, more than two hosts, Podman, and weeks of work
  without a restart.
