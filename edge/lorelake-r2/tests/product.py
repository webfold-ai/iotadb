"""No endpoint or token argument. The test runner isolates the SDK cache."""
import os
import sys
from pathlib import Path
from huggingface_hub import HfApi, hf_hub_download, snapshot_download, __version__

kind, pin = sys.argv[1:]
api = HfApi()
assert api.endpoint == os.environ["HF_ENDPOINT"]
repo = "team/tiny"
assert [x.id for x in getattr(api, "list_"+kind+"s")(search="tiny")] == [repo]
opts = dict(repo_id=repo, repo_type=kind)
assert api.repo_info(**opts).sha == pin
assert api.list_repo_refs(**opts).branches[0].target_commit == pin
name = "weights/data.bin"
assert name in api.list_repo_files(**opts)
expected = b"a"*65536 + b"b"*65536
assert Path(hf_hub_download(**opts, filename=name)).read_bytes() == expected
cache = Path(os.environ["HF_HOME"]) / "independent"
assert (Path(snapshot_download(**opts, revision=pin, cache_dir=cache)) / name).read_bytes() == expected
print(__version__, kind, "search/info/refs/tree/download/snapshot OK")
if kind == "model" and os.environ.get("TEST_TRANSFORMERS"):
    from transformers import AutoConfig, __version__ as version
    config = AutoConfig.from_pretrained(repo, cache_dir=str(cache.parent / "config"))
    assert config.model_type == "bert" and config.hidden_size == 128
    print("transformers", version, "AutoConfig OK")
