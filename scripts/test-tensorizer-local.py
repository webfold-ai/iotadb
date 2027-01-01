"""Opt-in round trip using CoreWeave Tensorizer and a pinned model descriptor."""
from pathlib import Path
from tempfile import TemporaryDirectory
import importlib.util
import torch
from tensorizer import TensorSerializer

spec = importlib.util.spec_from_file_location("model", Path(__file__).with_name("tensor-model.py"))
model = importlib.util.module_from_spec(spec)
spec.loader.exec_module(model)


def test_tensorizer_local():
    with TemporaryDirectory() as tmp:
        root = Path(tmp)
        src, dest = root / "src", root / "packed"
        src.mkdir()
        layer = torch.nn.Sequential(torch.nn.Linear(8, 8))
        writer = TensorSerializer(str(src / "model.tensors"))
        writer.write_module(layer)
        writer.close()
        pin = model.pack_model(src, dest)
        restored = torch.nn.Sequential(torch.nn.Linear(8, 8))
        model.tensorizer_load(restored, lambda path: dest / path, pin, "model.tensors", "cpu")
        for a, b in zip(layer.parameters(), restored.parameters(), strict=True):
            assert torch.equal(a, b)
        (dest / "raw-0").write_bytes(b"changed")
        try:
            model.tensorizer_load(restored, lambda path: dest / path, pin, "model.tensors", "cpu")
        except ValueError as error:
            assert "file digest" in str(error)
        else:
            raise AssertionError("accepted modified file")


if __name__ == "__main__":
    test_tensorizer_local()
