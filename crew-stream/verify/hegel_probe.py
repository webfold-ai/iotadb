"""Optional test driver. Install hegeltest==0.6.3, then run python hegel_probe.py."""
from pathlib import Path
import subprocess
import tempfile

import hegel
from hegel import generators as gs


def main():
    with tempfile.TemporaryDirectory() as tmp:
        binary = Path(tmp) / "route_probe"
        source = Path(__file__).resolve().with_name("route_probe.rs")
        subprocess.run(["rustc", "--edition=2021", "-Cpanic=unwind", source, "-o", binary], check=True)
        with subprocess.Popen([binary], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              text=True) as probe:
            calls = 0

            @hegel.test(test_cases=512)
            def routing(tc):
                nonlocal calls
                log = tc.draw(gs.integers(0, 12))
                migrate = tc.draw(gs.booleans())
                keys = tc.draw(gs.lists(gs.integers(0, 255), max_size=255))
                print(log, int(migrate), *keys, file=probe.stdin, flush=True)
                reply = probe.stdout.readline()
                if reply != "ok\n":
                    raise AssertionError((log, migrate, keys, reply))
                calls += 1

            try:
                routing()
            finally:
                probe.stdin.close()
            if probe.wait() or calls == 0:
                raise RuntimeError("Rust probe failed or received no cases")
            print(f"{calls} successful Rust checks")


if __name__ == "__main__":
    main()
