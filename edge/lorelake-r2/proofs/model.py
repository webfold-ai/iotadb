"""Require independent exhaustive results and specific mutant counterexamples."""
import os
from pathlib import Path
import re
import subprocess
import tempfile

root = Path(__file__).resolve().parent
tools = {"Everystate": [os.environ.get("EVERYSTATE","everystate")],
         "TLC": ["java","-Xmx512m","-cp",str(Path(os.environ["TLA2TOOLS"]).resolve()),
                 "tlc2.TLC","-workers","1"]}
with tempfile.TemporaryDirectory() as tmp:
    work = Path(tmp)
    (work/"XetHub.tla").write_bytes((root/"XetHub.tla").read_bytes())
    template = (root/"XetHub.cfg").read_text()
    for mode, violation in [("safe",None),("early","Readable"),("volatile","Readable"),("pin","NoStale")]:
        (work/"XetHub.cfg").write_text(template.replace('"safe"',f'"{mode}"'))
        counts = []
        for name, cmd in tools.items():
            p = subprocess.run([*cmd,"XetHub"],cwd=work,stdout=subprocess.PIPE,
                               stderr=subprocess.STDOUT,text=True,timeout=120)
            if violation:
                if p.returncode == 0 or f"Invariant {violation} is violated" not in p.stdout:
                    raise SystemExit(p.stdout)
                print(name,mode,"caught",violation)
            else:
                m = re.search(r"(\d+) distinct states found, 0 states left on queue",p.stdout)
                if p.returncode or not m or int(m[1]) < 100:
                    raise SystemExit(p.stdout)
                counts.append(int(m[1]))
                print(name,mode,m[1],"reachable states")
        if counts and len(set(counts)) != 1:
            raise SystemExit(f"state counts disagree: {counts}")
