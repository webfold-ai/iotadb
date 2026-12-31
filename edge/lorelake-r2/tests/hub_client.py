"""Run against a synthetic loopback instance. No ambient HF credentials."""
import os
import sys
from pathlib import Path
from tempfile import TemporaryDirectory
from huggingface_hub import HfApi, hf_hub_download, snapshot_download, __version__

endpoint, revision = sys.argv[1:]
assert endpoint.startswith('http://127.0.0.1:')
token = os.environ['FIXTURE_HUB_TOKEN']
api = HfApi(endpoint=endpoint, token=token)
assert api.model_info('team/tiny').sha == revision
assert api.dataset_info('team/tiny').siblings[0].rfilename == 'weights/data.bin'
expected = b'a' * 65536 + b'b' * 65536
with TemporaryDirectory() as cache:
    for kind in ['model', 'dataset']:
        opts = dict(repo_id='team/tiny', repo_type=kind, token=token, endpoint=endpoint, cache_dir=cache)
        name = 'weights/data.bin'
        assert Path(hf_hub_download(filename=name, **opts)).read_bytes() == expected
        opts["cache_dir"]=str(Path(cache) / "independent-snapshot")
        assert (Path(snapshot_download(**opts)) / name).read_bytes() == expected
print('HF client', __version__, 'model + dataset info, file and snapshot verified')
