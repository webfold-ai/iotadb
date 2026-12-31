#!/usr/bin/env python3
"""Real upstream ZipNN and Safetensors; native fixture and corruption control."""
import hashlib,importlib.util,json,pathlib,resource,tempfile,time
import torch,zstandard
from safetensors.torch import save_file,load_file
spec=importlib.util.spec_from_file_location('archive',pathlib.Path(__file__).with_name('tensor-archive.py'))
a=importlib.util.module_from_spec(spec);spec.loader.exec_module(a)
with tempfile.TemporaryDirectory() as tmp:
    root=pathlib.Path(tmp); src=root/'model.safetensors';packed=root/'packed';dst=root/'same.safetensors'
    torch.manual_seed(42);torch.set_num_threads(1)
    weights=torch.randn(4*1024*1024,dtype=torch.float32).to(torch.bfloat16)
    save_file({'weight':weights},src)
    raw=src.read_bytes();t=time.perf_counter(); z=zstandard.ZstdCompressor(level=3).compress(raw); zms=(time.perf_counter()-t)*1000
    t=time.perf_counter();digest=a.pack(src,packed);enc=(time.perf_counter()-t)*1000
    t=time.perf_counter();a.restore(packed,dst,digest);dec=(time.perf_counter()-t)*1000
    assert hashlib.sha256(raw).digest()==hashlib.sha256(dst.read_bytes()).digest()
    assert torch.equal(weights,load_file(dst)['weight'])
    payload=packed/'payload.znn';size=payload.stat().st_size+(packed/'manifest.json').stat().st_size
    with payload.open('r+b') as f: first=f.read(1);f.seek(0);f.write(bytes([first[0]^1]))
    try:a.restore(packed,root/'bad',digest)
    except ValueError:pass
    else:raise AssertionError('corruption accepted')
    assert not (root/'bad').exists()
    print(json.dumps(dict(raw_bytes=len(raw),zstd_bytes=len(z),zstd_ms=zms,zipnn_bytes=size,zipnn_pack_ms=enc,zipnn_restore_ms=dec,peak_process_rss_kib=resource.getrusage(resource.RUSAGE_SELF).ru_maxrss,exact_weights=True,corruption_rejected=True)))
