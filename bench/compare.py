#!/usr/bin/env python3
"""Measures one memory server through MCP, as an agent uses it. Prints one JSON object.

compare.py <lams|leteo|memhouse> <corpus directory> <container of the client> <other containers, comma-separated or -> \
    -- <command that speaks MCP on its standard input and output>
"""

import concurrent.futures
import json
import pathlib
import statistics
import subprocess
import sys
import time

LIMIT = 8
ROUNDS = 5
WRITERS, NOTES_EACH = 8, 40

# How each one takes a note and a query. Everything else stays as its authors have set it.
SAVE = {
    "lams": lambda note: ("mem_save", {
        "title": note["title"], "content": note["content"], "type": note["type"], "scope": "project",
        "topic_key": note["topic_key"], "file": note["file"], "symbol": note["symbol"]}),
    "leteo": lambda note: ("mem_save", {
        "title": note["title"], "content": body(note), "type": note["type"], "topic_key": note["topic_key"]}),
    "memhouse": lambda note: ("remember", {"subject": "repo:field", "content": note["title"] + "\n" + body(note)}),
}
SEARCH = {
    "lams": lambda query: ("mem_search", {"query": query, "limit": LIMIT}),
    "leteo": lambda query: ("mem_search", {"query": query, "limit": LIMIT}),
    "memhouse": lambda query: ("recall", {"subject": "repo:field", "query": query, "k": LIMIT}),
}


def body(note):
    """LAMS has fields for the file and the symbol. The others get the same words in the text."""
    return "\n".join(filter(None, [note["content"], note["file"], note["symbol"]]))


class Agent:
    def __init__(self, command):
        self.process = subprocess.Popen(
            command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        self.last = 0
        hello = {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "bench", "version": "0"}}
        self.request("initialize", hello)
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def send(self, message):
        self.process.stdin.write(json.dumps(message) + "\n")
        self.process.stdin.flush()

    def request(self, method, params):
        self.last += 1
        self.send({"jsonrpc": "2.0", "id": self.last, "method": method, "params": params})
        for line in self.process.stdout:
            answer = json.loads(line)
            if answer.get("id") == self.last:
                return answer
        raise RuntimeError("the server has ended")

    def call(self, tool, arguments):
        """The text that the agent reads, and the milliseconds it waited."""
        arguments = {name: value for name, value in arguments.items() if value is not None}
        start = time.perf_counter()
        answer = self.request("tools/call", {"name": tool, "arguments": arguments})
        took = (time.perf_counter() - start) * 1000
        result = answer.get("result") or {}
        text = "".join(part.get("text", "") for part in result.get("content", []))
        if "error" in answer or result.get("isError"):
            raise RuntimeError(f"{tool}: {answer.get('error') or text}"[:300])
        return text, took

    def close(self):
        self.process.stdin.close()
        self.process.wait(30)


def usage(containers):
    """CPU seconds so far, and MiB of memory of each that nobody else could use, from the control groups."""
    cpu, memory = 0, []
    for container in containers:
        name = subprocess.check_output(["docker", "inspect", "-f", "{{.Id}}", container], text=True).strip()
        group = next(pathlib.Path("/sys/fs/cgroup").glob(f"**/docker-{name}.scope"))
        cpu += int(dict(map(str.split, (group / "cpu.stat").read_text().splitlines()))["usage_usec"])
        memory_stat = dict(map(str.split, (group / "memory.stat").read_text().splitlines()))
        memory.append((int(memory_stat["anon"]) + int(memory_stat["shmem"])) / 2**20)
    return cpu / 1e6, memory


def spread(milliseconds):
    parts = statistics.quantiles(milliseconds, n=100)
    return {"p50": round(parts[49], 1), "p95": round(parts[94], 1)}


def quality(asked, answers, titles):
    """Only the held-out half: the weights of LAMS were chosen on the other one."""
    groups, sizes, counts, empty = {}, [], [], 0
    for query in asked:
        text = answers[query["query"]]
        sizes.append(len(text.encode()))
        # A result is known by its title, wherever the server puts it.
        places = {key: place for key, title in titles.items() if (place := text.find(title)) >= 0}
        found = sorted(places, key=places.get)[:LIMIT]
        counts.append(len(found))
        relevant = [key for key, grade in query["relevant"].items() if grade == 2]
        if query["split"] != "test":
            continue
        if not relevant:
            empty += not found
            continue
        first = next((place for place, key in enumerate(found, 1) if key in relevant), None)
        figures = (sum(key in found for key in relevant) / len(relevant), 1 / first if first else 0)
        for group in ("all", query["kind"]):
            groups.setdefault(group, []).append(figures)
    table = {
        group: {"queries": len(rows), "recall": round(statistics.mean(row[0] for row in rows), 2),
                "mrr": round(statistics.mean(row[1] for row in rows), 2)}
        for group, rows in groups.items()}
    return {"quality": table, "said_nothing_when_nothing_fits": empty, "answer_bytes": round(statistics.mean(sizes)),
            "answer_results": round(statistics.mean(counts), 1)}


def writer(command, save, number):
    """Different words in every note, or some servers would take them for one."""
    waited, failed = [], []
    try:
        agent = Agent(command)
    except (RuntimeError, BrokenPipeError):
        return waited, ["the server has ended at the start"] * NOTES_EACH
    words = "amber basalt cedar delta ember fjord granite harbor indigo juniper kelp lagoon marble nectar onyx pebble".split()
    for turn in range(NOTES_EACH):
        one, other = words[number], words[turn % len(words)]
        note = {"title": f"The {one} {other} worker {number * 1000 + turn} keeps its own queue",
                "content": f"Queue {one}-{turn} drains into {other} at {turn * 7 + number} requests a second, or it falls behind.",
                "type": "decision", "topic_key": f"queue/{one}-{turn}", "file": None, "symbol": None}
        try:
            waited.append(agent.call(*save(note))[1])
        except RuntimeError as error:
            failed.append(str(error))
    agent.close()
    return waited, failed


def main():
    system, corpus, client, others = sys.argv[1:5]
    command = sys.argv[sys.argv.index("--") + 1:]
    containers = [client] + ([] if others == "-" else others.split(","))
    notes = json.loads(pathlib.Path(corpus, "memories.json").read_text())
    asked = json.loads(pathlib.Path(corpus, "queries.json").read_text())
    save, search = SAVE[system], SEARCH[system]

    start = time.perf_counter()
    agent = Agent(command)
    agent.call(*search("warm up"))
    first_answer = time.perf_counter() - start
    saves = [agent.call(*save(note))[1] for note in notes]
    # Some do a part of the work after they have answered.
    time.sleep(10)
    answers, searches = {}, []
    before = usage(containers)[0]
    for _ in range(ROUNDS):
        for query in asked:
            text, took = agent.call(*search(query["query"]))
            answers[query["query"]] = text
            searches.append(took)
    after, memory = usage(containers)
    # What a server has refused, changed or merged cannot be found by any query.
    findable = sum(note["title"] in agent.call(*search(note["title"]))[0] for note in notes)
    agent.close()

    start = time.perf_counter()
    with concurrent.futures.ThreadPoolExecutor(WRITERS) as pool:
        written = list(pool.map(lambda number: writer(command, save, number), range(WRITERS)))
    elapsed = time.perf_counter() - start
    failed = [error for _, errors in written for error in errors]
    waited = [took for times, _ in written for took in times]
    print(json.dumps({
        "system": system,
        "first_answer_s": round(first_answer, 2),
        "save_ms": spread(saves),
        "search_ms": spread(searches),
        "cpu_ms_per_search": round((after - before) * 1000 / len(searches), 1),
        "memory_mib": {"server_of_one_agent": round(memory[0]), "database": round(sum(memory[1:]))},
        "notes_found_by_their_title": f"{findable} of {len(notes)}",
        **quality(asked, answers, {note["key"]: note["title"] for note in notes}),
        "writers": {"agents": WRITERS, "saved": len(waited), "failed": len(failed), "why": sorted(set(failed))[:3],
                    "seconds": round(elapsed, 1), **spread(waited)},
    }, indent=1))


main()
