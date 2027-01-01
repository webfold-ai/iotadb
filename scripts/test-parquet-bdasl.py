#!/usr/bin/env python3
"""Real Arrow footer/row-group reads via Wirefold's bounded Bao proof profile."""
import argparse
import hashlib
import io
import json
from pathlib import Path
import random
import subprocess
import tempfile
import time

import pyarrow as pa
import pyarrow.parquet as pq


class VerifiedReader(io.RawIOBase):
    def __init__(self, binary, path, root, pinned):
        self.binary, self.path, self.root, self.pinned = binary, path, root, pinned
        self.pos = self.proof_bytes = self.calls = self.requested = 0
        self.total = path.stat().st_size

    def readable(self): return True
    def seekable(self): return True
    def tell(self): return self.pos

    def seek(self, offset, whence=0):
        pos = offset if whence == 0 else self.pos + offset if whence == 1 else self.total + offset
        if pos < 0:
            raise ValueError("negative seek")
        self.pos = pos
        return self.pos

    def read(self, n=-1):
        if n < 0:
            n = self.total - self.pos
        n = max(0, min(n, self.total - self.pos))
        data = bytearray()
        while n:
            length = min(n, 1024 * 1024)
            proof, out = self.root / "proof", self.root / "verified"
            receipt = json.loads(subprocess.check_output([self.binary, "prove-span", str(self.path),
                                                         str(self.pos), str(length), str(proof)]))
            assert receipt["cid"] == self.pinned and receipt["total"] == self.total
            subprocess.run([self.binary, "verify-span", self.pinned, str(self.total), str(self.pos),
                            str(length), str(proof), str(out)], check=True)
            buf = out.read_bytes()
            assert len(buf) == length
            data.extend(buf)
            self.proof_bytes += proof.stat().st_size
            self.requested += length
            self.calls += 1
            self.pos += length
            n -= length
        return bytes(data)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bao_cli", type=Path)
    args = parser.parse_args()
    binary = str(args.bao_cli.resolve())
    rng = random.Random(812)
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        path = root / "fixture.parquet"
        table = pa.table({"id": list(range(16384)),
                          "payload": [rng.randbytes(128) for _ in range(16384)]})
        pq.write_table(table, path, row_group_size=1024, compression="NONE")
        total = path.stat().st_size
        # Producer receipt independently passed to the verifier. The footer
        # length is not used until the authenticated trailer is decoded.
        proof = root / "trailer"
        receipt = json.loads(subprocess.check_output([binary, "prove-span", str(path),
                                      str(total - 8), "8", str(proof)]))
        pinned = receipt["cid"]
        reader = VerifiedReader(binary, path, root, pinned)
        reader.seek(-8, 2)
        trailer = reader.read(8)
        assert trailer[-4:] == b"PAR1"
        footer_length = int.from_bytes(trailer[:4], "little")
        reader.seek(-8 - footer_length, 2)
        footer = reader.read(footer_length)
        assert len(footer) == footer_length
        started = time.perf_counter()
        with pa.PythonFile(reader, mode="r") as file:
            parquet = pq.ParquetFile(file)
            assert parquet.metadata.num_row_groups == 16
            actual = parquet.read_row_group(10)
            assert actual.equals(table.slice(10 * 1024, 1024))
            result = {"cid": pinned, "object_bytes": total, "footer_bytes": footer_length,
                      "rows_verified": actual.num_rows, "proof_calls": reader.calls,
                      "proof_bytes": reader.proof_bytes, "requested_bytes": reader.requested,
                      "elapsed_ms": round((time.perf_counter()-started)*1000,2),
                      "correct": True}
        # A corrupted proof must not publish an output file.
        damaged = bytearray(proof.read_bytes()); damaged[-1] ^= 1
        proof.write_bytes(damaged)
        fail = root / "must-not-exist"
        bad = subprocess.run([binary,"verify-span",pinned,str(total),str(total-8),"8",str(proof),str(fail)],
                             stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
        assert bad.returncode and not fail.exists()
        print(json.dumps(result))


if __name__ == "__main__":
    main()
