"""CPU-only, single codec thread. Invoke in an isolated benchmark environment."""
import time,statistics,tempfile,pathlib,json,torch,blosc2,icechunk,zarr,numpy as np,zipnn
from time import perf_counter as clock
torch.set_num_threads(1)
torch.manual_seed(71)
def raw(t):return t.view(torch.uint8).numpy().tobytes()
def bench(name,encode,decode,size):
    rows=[]
    for i in range(6):
        start=clock();obj=encode();mid=clock();out=decode(obj);end=clock()
        assert out==data,name
        if i:rows.append([size(obj),round(1000*(mid-start),3),round(1000*(end-mid),3)])
    print(name,*map(statistics.median,zip(*rows)),flush=True)
def ice(data):
    with tempfile.TemporaryDirectory() as tmp:
        size=lambda:sum(f.stat().st_size for f in pathlib.Path(tmp).rglob('*') if f.is_file())
        repo=icechunk.Repository.create(icechunk.local_filesystem_storage(tmp))
        w=repo.writable_session('main')
        x=zarr.create_array(store=w.store,shape=(len(data),),dtype='u1',chunks=(262144,),compressors=None)
        x[:]=np.frombuffer(data,'u1');ver=w.commit('base');base=size()
        w=repo.writable_session('main');x=zarr.open_array(w.store,mode='r+')
        x[0]=int(data[0]^1);w.commit('one byte');extra=size()-base
        ts=[]
        for branch in [dict(snapshot_id=ver),dict(branch='main')]*4:
            a=zarr.open_array(repo.readonly_session(**branch).store,mode='r')
            start=clock();piece=a[:4096].tobytes();mid=clock();full=a[:].tobytes();end=clock()
            assert piece==full[:4096] and full==(data if 'snapshot_id' in branch else bytes([data[0]^1])+data[1:])
            ts.append([(mid-start)*1000,(end-mid)*1000])
        print('Icechunk',base,extra,*map(statistics.median,zip(*ts)))
for dtype in ['bfloat16','float16','float32']:
    import os
    if os.getenv('MINILM'):
        from safetensors import safe_open
        with safe_open(os.environ['MINILM'],framework='pt') as model:
            donor,t=[model.get_tensor(f'encoder.layer.{i}.intermediate.dense.weight').to(getattr(torch,dtype)) for i in (0,1)]
    else:
        t=torch.randn(512,512).to(getattr(torch,dtype));donor=t
    data=raw(t)
    print(dtype,len(data),flush=True)
    for codec in [blosc2.Codec.LZ4,blosc2.Codec.ZSTD]:
        for f in [blosc2.Filter.SHUFFLE,blosc2.Filter.BITSHUFFLE]:
            bench(codec.name+'-'+f.name,lambda:blosc2.compress2(data,typesize=t.element_size(),codec=codec,clevel=3,filters=[blosc2.Filter.NOFILTER]*5+[f],nthreads=1),lambda b:blosc2.decompress2(b,nthreads=1),len)
    z=zipnn.ZipNN(input_format='torch',threads=1)
    probe=t.clone();z.compress(probe);print('input_changed',raw(probe)!=data)
    bench('ZipNN',lambda:z.compress(t.clone()),lambda b:raw(z.decompress(b)),len)
    ice(data)
    if __import__('os').getenv('NEURALZIP'):
        import sys,importlib.util,types
        if "neuralzip" not in sys.modules:
            path=importlib.util.find_spec("neuralzip").submodule_search_locations
            sys.modules["neuralzip"]=types.ModuleType("neuralzip")
            sys.modules["neuralzip"].__path__=path
        from neuralzip.compressor import NeuralZipCompressor,NeuralZipSetup
        start=clock();setup=NeuralZipSetup().build({'layer.weight':donor});print('setup_ms',1000*(clock()-start))
        c=NeuralZipCompressor(setup,threads=1)
        bench('NeuralZip',lambda:c.encode([('layer.weight',t)]),lambda v:raw(c.decode(*v[:2])['layer.weight']),lambda v:v[0].numel()+len(json.dumps(v[1],separators=(',',':')).encode()))
