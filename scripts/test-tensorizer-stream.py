"""Opt-in CPU integration. Pass the path to the built iotadb-tensor-read."""
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile

import torch
from tensorizer import TensorSerializer


def digest(data):
    return hashlib.sha256(data).hexdigest()


def check(reader):
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "model.tensors"
        weights = {"a": torch.arange(256, dtype=torch.float32),
                   "b": torch.arange(128, dtype=torch.float32)}
        writer = TensorSerializer(str(path))
        writer.write_state_dict(weights)
        writer.close()
        data = path.read_bytes()
        index_end = 73 + int.from_bytes(data[65:73], "little")
        args = [reader, digest(data), digest(data[:index_end])]
        chunks = []
        for name, tensor in weights.items():
            raw = tensor.numpy().tobytes()
            chunks.append(raw)
            args += [name, "F32", str(tensor.numel()), digest(raw)]

        for stream in (False, True):
            env = dict(os.environ, IOTADB_TENSOR_STREAM=str(int(stream)))
            for bad in (None, 1, 2, 6, 10):
                command = args.copy()
                if bad is not None:
                    command[bad] = "0" * 64
                with path.open("rb") as f:
                    run = subprocess.run(command, stdin=f, env=env, capture_output=True, timeout=20)
                if bad is None:
                    assert run.returncode == 0 and run.stdout == b"".join(chunks)
                else:
                    assert run.returncode != 0
                    assert run.stdout == (chunks[0] if stream and bad == 10 else b"")


if __name__ == "__main__":
    check(sys.argv[1])
