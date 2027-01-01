"""Run on one volume with an absolute or relative path to the crew-stream binary."""
import csv
import os
from pathlib import Path
import subprocess
import sys
import tempfile

PHASES = ["initial", "repeat", "single", "group", "retract", "unsubscribe", "restart"]
MODES = {
    "baseline": {"CREW_LEGACY": "1"},
    "direct": {},
    "retain512": {"CREW_RETAIN_WARM": "1"},
    "retain2048": {"CREW_DENSITY": "2048", "CREW_RETAIN_WARM": "1"},
    "stock2048": {"CREW_DENSITY": "2048", "CREW_REAL_FS": "1"},
}
MATRIX = [
    ["retain2048", "baseline", "retain512", "stock2048"],
    ["stock2048", "retain512", "baseline", "retain2048"],
    ["retain512", "retain2048", "stock2048", "baseline"],
]


def run(binary, mode):
    env = {key: value for key, value in os.environ.items() if not key.startswith("CREW_")}
    env.update(MODES[mode], CREW_SIZE="100000")
    with tempfile.TemporaryDirectory(dir=".") as work:
        rows = []
        for command in ("first", "restart"):
            output = subprocess.check_output([binary, command], cwd=work, text=True, env=env)
            rows.extend(line.split() for line in output.splitlines())
        disk = sum(p.stat().st_blocks * 512 for p in Path(work, "lake").rglob("*") if p.is_file())
        if [r[0] for r in rows] != PHASES or any(len(r) != 8 for r in rows):
            raise ValueError(rows)
        return [row + [disk] for row in rows]


def main():
    binary = Path(sys.argv[1]).resolve(strict=True)
    out = csv.writer(sys.stdout, lineterminator="\n")
    out.writerow("pair mode phase produced wall_ms compute_ms seal_ms chunks_written bytes_written head final_disk_bytes".split())
    pairs = [["baseline", "direct"], ["direct", "baseline"]] * 2
    histories = {}
    for pair, modes in enumerate(MATRIX if "--matrix" in sys.argv[2:] else pairs, 1):
        for mode in modes:
            rows = run(binary, mode)
            heads = [row[7] for row in rows]
            density = MODES[mode].get("CREW_DENSITY", "512")
            if histories.setdefault(density, heads) != heads:
                raise RuntimeError("different version histories at equal density")
            for row in rows:
                out.writerow([pair, mode, *row])
            sys.stdout.flush()


if __name__ == "__main__":
    main()
