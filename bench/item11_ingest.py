#!/usr/bin/env python3
"""Real multi-WET before/after runner; invokes iotaDB, never implements retrieval.
Run on the build box: item11_ingest.py BEFORE_CLI AFTER_CLI SERVER WET_DIR OUT_DIR.
OUT_DIR must be a new directory owned by this lane. Four unique files are required.
Includes cold server startup, snapshot load and a successful first search in visible_wall_s.
"""
import hashlib
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import time
import urllib.request


def digest(path):
    with path.open('rb') as f:
        return hashlib.file_digest(f, 'sha256').hexdigest()


def port():
    with socket.socket() as s:
        s.bind(('127.0.0.1', 0))
        return s.getsockname()[1]


def search_visible(server, lake, out):
    ports = [port() for _ in range(3)]
    env = dict(os.environ, IOTADB_EPHEMERAL='1', IOTADB_NODE_ROLE='query',
               IOTADB_LAKE_DIR=str(lake), IOTADB_DRAIN_SECS='1', IOTADB_BIND='127.0.0.1',
               IOTADB_ALLOW_UNAUTHENTICATED='i-understand-every-face-is-open')
    # Do not inherit deployment credentials/configuration in this loopback-only harness.
    env = {k: v for k, v in env.items() if not k.startswith('IOTADB_') or k in {
        'IOTADB_EPHEMERAL', 'IOTADB_NODE_ROLE', 'IOTADB_LAKE_DIR', 'IOTADB_DRAIN_SECS',
        'IOTADB_BIND', 'IOTADB_ALLOW_UNAUTHENTICATED'}}
    with out.open('wb') as log:
        process = subprocess.Popen([server, *map(str, ports)], env=env, stdout=log, stderr=log)
        try:
            deadline = time.perf_counter() + 20
            url = f'http://127.0.0.1:{ports[0]}/lake/crawl_shard/search?q=australia&limit=5'
            while True:
                if process.poll() is not None:
                    raise RuntimeError(f'server exited: {process.returncode}; see {out}')
                try:
                    with urllib.request.urlopen(url, timeout=2) as response:
                        value = json.load(response)
                    break
                except (OSError, TimeoutError):
                    if time.perf_counter() >= deadline:
                        raise
                    time.sleep(0.01)
            assert value['results'], value
            assert all(hit['canonical_url'].split('/')[2].endswith('.au') for hit in value['results'])
            visible = time.perf_counter()
            return visible, len(value['results'])
        finally:
            process.terminate()
            try:
                process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def fields(text):
    import re
    def number(pattern):
        return float(re.search(pattern, text).group(1))
    return dict(docs_seen=int(number(r'Docs seen:\s+(\d+)')),
                docs_indexed=int(number(r'Docs indexed:\s+(\d+)')),
                raw_records_s=number(r'Records/s \(WARC/WET accepted\+filtered\): ([\d.]+)'),
                au_docs_s=number(r'Throughput:\s+([\d.]+)'),
                seal_publish_ms=number(r'seal\+publish=([\d.]+)'),
                read_cpu_ms=number(r'parse\)=([\d.]+)'),
                chunks_written=int(number(r'Chunks written:\s+(\d+)')))


def main():
    before, after, server = [str(Path(p).resolve()) for p in sys.argv[1:4]]
    wet, out = [Path(p).resolve() for p in sys.argv[4:6]]
    files = sorted(wet.glob('CC-MAIN-*.warc.wet.gz'))
    assert len(files) >= 4, 'requires real multi-file Common Crawl input'
    assert len({digest(p) for p in files}) == len(files), 'duplicate WET content invalidates this benchmark'
    assert not out.exists(), 'never reuse or share benchmark output'
    out.mkdir(parents=True)
    receipt = {'inputs': {p.name: {'bytes': p.stat().st_size, 'sha256': digest(p)} for p in files},
               'binaries': {p: digest(Path(p)) for p in [before, after, server]}, 'runs': []}
    for name, binary, workers, resume in [
        ('before-first', before, 8, False), ('before-resume', before, 8, True),
        ('after-first', after, 8, False), ('after-resume', after, 8, True),
        ('after-serial', after, 1, False), ('after-sixteen', after, 16, False),
    ]:
        family = 'before' if name.startswith('before') else ('after' if name in ['after-first', 'after-resume'] else name)
        lake = out / (family + '-lake')
        args = [binary, '--input', *map(str, files), '--format', 'wet', '--workers', str(workers),
                '--tld', '.au', '--batch-docs', '200', '--out-dir', str(lake)]
        if resume:
            args.append('--resume')
        start = time.perf_counter()
        result = subprocess.run(args, capture_output=True, text=True, check=True)
        ingest_end = time.perf_counter()
        (out / (name + '.log')).write_text(result.stdout + result.stderr)
        visible, hits = search_visible(server, lake, out / (name + '-server.log'))
        row = dict(name=name, workers=workers, effective_readers=min(workers, len(files)), resume=resume,
                   cli_wall_s=ingest_end-start, visible_wall_s=visible-start, search_hits=hits, **fields(result.stdout))
        row['query_visible_pages_s'] = row['docs_indexed'] / row['visible_wall_s']
        receipt['runs'].append(row)
        (out / 'receipt.json').write_text(json.dumps(receipt, indent=2) + '\n')
        print(json.dumps(row), flush=True)
    # Compare all durable bytes, not just top-k rankings, for 1 vs 16 readers.
    def tree(lake):
        return {str(p.relative_to(lake)): digest(p) for p in lake.rglob('*') if p.is_file()}
    assert tree(out / 'after-serial-lake') == tree(out / 'after-sixteen-lake')
    receipt['serial_vs_sixteen_exact_durable_bytes'] = True
    (out / 'receipt.json').write_text(json.dumps(receipt, indent=2) + '\n')


if __name__ == '__main__':
    main()
