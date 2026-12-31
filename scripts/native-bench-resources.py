"""Linux procfs resource sampler for a publication and its native iotaDB peer."""
import os
from pathlib import Path
import resource
import threading
import time


def cpu(pid):
    fields = (Path("/proc") / str(pid) / "stat").read_text().rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")


def children(pid):
    result = set()
    for thread in (Path("/proc") / str(pid) / "task").glob("*"):
        try:
            result.update(map(int, (thread / "children").read_text().split()))
        except FileNotFoundError:
            pass
    return result


def memory(pid):
    try:
        fields = (Path("/proc") / str(pid) / "smaps_rollup").read_text().splitlines()
        values = {line.split(":")[0]: int(line.split()[1]) for line in fields
                  if line.startswith(("Rss:", "Pss:"))}
        return values["Rss"], values["Pss"]
    except (ProcessLookupError, FileNotFoundError, PermissionError, KeyError):
        return None


def rusage_cpu():
    return sum(r.ru_utime + r.ru_stime for r in
               (resource.getrusage(resource.RUSAGE_SELF), resource.getrusage(resource.RUSAGE_CHILDREN)))


def measure(server, function):
    """Sample summed process-tree RSS/PSS, excluding server from the client."""
    if not Path("/proc/self/smaps_rollup").exists():
        raise RuntimeError("Linux smaps_rollup required for resource measurement")
    root = os.getpid()
    stop = threading.Event()
    samples = []

    def sample():
        seen = {root}
        todo = [root]
        while todo:
            for pid in children(todo.pop()):
                if pid != server and pid not in seen:
                    seen.add(pid)
                    todo.append(pid)
        mem = [memory(pid) for pid in seen]
        srv = memory(server)
        if mem and all(x is not None for x in mem) and srv is not None:
            samples.append((sum(x[0] for x in mem), sum(x[1] for x in mem), *srv))

    def loop():
        while not stop.wait(.025):
            sample()

    sample()
    before_client, before_server = rusage_cpu(), cpu(server)
    started = time.monotonic()
    thread = threading.Thread(target=loop, daemon=True)
    thread.start()
    try:
        receipt = function()
    finally:
        stop.set()
        thread.join()
        sample()
    elapsed = time.monotonic() - started
    if not samples:
        raise RuntimeError("resource sample unavailable")
    keys = ("client_rss_kib", "client_pss_kib", "server_rss_kib", "server_pss_kib")
    result = {"sample_count": len(samples), "sample_interval_ms": 25,
              "client_cpu_ms": round((rusage_cpu() - before_client) * 1000, 2),
              "server_cpu_ms": round((cpu(server) - before_server) * 1000, 2),
              "sampled_elapsed_ms": round(elapsed * 1000, 2)}
    for i, key in enumerate(keys):
        result[f"baseline_{key}"] = samples[0][i]
        result[f"peak_{key}"] = max(row[i] for row in samples)
    receipt["resources"] = result
    return receipt
