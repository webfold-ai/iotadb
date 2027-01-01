#!/usr/bin/env python3
"""Train one tiny LoRA step and use real Transformers/PEFT Hub push/load APIs.

Requires torch CPU, transformers, peft and a stock compatible huggingface_hub.
No downloads from public Hub, no user data, and no patching client APIs.
"""
import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time

def port():
    with socket.socket() as s:
        s.bind(("127.0.0.1",0));return s.getsockname()[1]

def main(binary, tmp):
    ports=[port() for _ in range(4)]
    origin=f"http://127.0.0.1:{ports[0]}"
    env=dict(os.environ,IOTADB_BIND="127.0.0.1",IOTADB_DATA_DIR=str(tmp/"data"),
        IOTADB_LAKE_DIR=str(tmp/"lake"),IOTADB_KLEIS_DIR=str(tmp/"keys"),IOTADB_AUTH_TENANT="tenant",
        IOTADB_BLOB_PORT=str(ports[3]),IOTADB_HUB_ORIGIN=origin,
        IOTADB_HUB_BLOB_ORIGIN=f"http://127.0.0.1:{ports[3]}")
    env.pop("IOTADB_ALLOW_UNAUTHENTICATED",None);env.pop("IOTADB_EPHEMERAL",None)
    def mint(name,scope,repo):
        path=tmp/name
        subprocess.run([str(binary.with_name("iotadb-mint-key")),str(tmp/"keys"),"tenant",name,str(path),scope,repo],check=True,stdout=subprocess.DEVNULL)
        return path.read_text().strip()
    base_writer=mint("base-writer","--model-write","demo/base")
    adapter_writer=mint("adapter-writer","--model-write","demo/adapter")
    # PEFT load here uses pinned local base separately, preserving per-repo read scopes.
    base_reader=mint("base-reader","--model-read","demo/base")
    adapter_reader=mint("adapter-reader","--model-read","demo/adapter")
    child=subprocess.Popen([str(binary),*map(str,ports[:3])],env=env,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
    try:
        for _ in range(200):
            try:
                with socket.create_connection(("127.0.0.1",ports[3]),timeout=.1): break
            except OSError:
                if child.poll() is not None: raise RuntimeError("server exited")
                time.sleep(.05)
        else: raise RuntimeError("server not ready")
        # HF_ENDPOINT must be set before importing stock clients.
        os.environ.update(HF_ENDPOINT=origin,HF_HOME=str(tmp/"hf"),HF_HUB_DISABLE_XET="1",
                          HF_HUB_DISABLE_TELEMETRY="1",HF_HUB_DISABLE_IMPLICIT_TOKEN="1")
        for key in list(os.environ):
            if key.lower().endswith("_proxy"):os.environ.pop(key)
        import torch, transformers, peft, huggingface_hub
        from transformers import BertConfig, BertForSequenceClassification
        from peft import LoraConfig, get_peft_model, PeftModel
        from huggingface_hub import HfApi
        torch.manual_seed(7);torch.set_num_threads(1)
        spec=importlib.util.spec_from_file_location("tensor_model",Path(__file__).with_name("tensor-model.py"))
        tensor_model=importlib.util.module_from_spec(spec);spec.loader.exec_module(tensor_model)
        cfg=BertConfig(vocab_size=4096,hidden_size=128,num_hidden_layers=1,num_attention_heads=4,
                       intermediate_size=256,num_labels=2,max_position_embeddings=32)
        model=BertForSequenceClassification(cfg).eval()
        ids=torch.tensor([[1,2,3,4],[5,6,7,8]])
        expected=model(ids).logits.detach()
        def publish(obj,repo,writer,reader,label):
            src=tmp/(label+"-raw");packed=tmp/(label+"-packed")
            obj.save_pretrained(src,safe_serialization=True)
            t=time.monotonic();digest=tensor_model.pack_model(src,packed);pack_ms=(time.monotonic()-t)*1000
            manifest=json.loads((packed/"model-archive.json").read_text())
            sizes=dict(raw_bytes=sum(p.stat().st_size for p in src.iterdir()),archive_bytes=sum(p.stat().st_size for p in packed.rglob("*") if p.is_file()),compressed_files=sum("archive" in e for e in manifest["files"]))
            api=HfApi(endpoint=origin,token=writer);api.create_repo(repo,repo_type="model",private=True)
            t=time.monotonic();revision=api.upload_folder(repo_id=repo,folder_path=packed,repo_type="model").oid;upload_ms=(time.monotonic()-t)*1000
            fetch=tensor_model.hub_fetch(repo,revision,origin,reader,tmp/(label+"-cache"))
            print(json.dumps(dict(label=label,revision=revision,pack_ms=pack_ms,upload_ms=upload_ms,**sizes)),flush=True)
            return fetch,digest,sizes,revision
        f,d,m,base_revision=publish(model,"demo/base",base_writer,base_reader,"base")
        assert m["compressed_files"]>0
        t=time.monotonic();loaded=tensor_model.transformers_load(BertForSequenceClassification,f,d).eval();base_load=(time.monotonic()-t)*1000
        torch.testing.assert_close(loaded(ids).logits.detach(),expected,rtol=0,atol=0)
        lora=get_peft_model(loaded,LoraConfig(task_type="SEQ_CLS",r=16,lora_alpha=32,target_modules=["query","value"],lora_dropout=0))
        lora.train();opt=torch.optim.SGD((p for p in lora.parameters() if p.requires_grad),lr=0.1)
        loss=lora(ids,labels=torch.tensor([0,1])).loss;loss.backward();opt.step();opt.zero_grad();lora.eval()
        expected=lora(ids).logits.detach()
        af,ad,am,adapter_revision=publish(lora,"demo/adapter",adapter_writer,adapter_reader,"adapter")
        assert am["compressed_files"]>0
        fresh=tensor_model.transformers_load(BertForSequenceClassification,f,d)
        t=time.monotonic();restored=tensor_model.peft_load(fresh,af,ad).eval();adapter_load=(time.monotonic()-t)*1000
        torch.testing.assert_close(restored(ids).logits.detach(),expected,rtol=0,atol=0)
        # New process imports stock client with the loopback endpoint. No API
        # monkeypatch or loader wrapper. Compare output tensors byte-for-byte.
        import secrets,sys
        local_token=secrets.token_hex(32)
        with tensor_model.canonical_endpoint({("demo/base",base_revision):(f,d),("demo/adapter",adapter_revision):(af,ad)},local_token) as endpoint:
            script="""import os,torch
from transformers import BertForSequenceClassification
from peft import PeftModel
torch.set_num_threads(1)
base=BertForSequenceClassification.from_pretrained('demo/base',revision=os.environ['BASE_REV'],token=os.environ['LOCAL_TOKEN']).eval()
model=PeftModel.from_pretrained(base,'demo/adapter',revision=os.environ['ADAPTER_REV'],token=os.environ['LOCAL_TOKEN']).eval()
torch.save(model(torch.tensor([[1,2,3,4],[5,6,7,8]])).logits.detach(),os.environ['OUTPUT'])
"""
            output=tmp/"stock.logits"
            env=dict(os.environ,HF_ENDPOINT=endpoint,HF_HOME=str(tmp/"stock-cache"),BASE_REV=base_revision,ADAPTER_REV=adapter_revision,LOCAL_TOKEN=local_token,OUTPUT=str(output))
            start=time.monotonic()
            subprocess.run([sys.executable,"-c",script],env=env,check=True)
            stock_ms=(time.monotonic()-start)*1000
            torch.testing.assert_close(torch.load(output,weights_only=True),expected,rtol=0,atol=0)
            import urllib.request,urllib.error
            url=f"{endpoint}/demo/base/resolve/{base_revision}/config.json"
            try:urllib.request.urlopen(url,timeout=3)
            except urllib.error.HTTPError as exc:assert exc.code==401
            else:raise AssertionError("unauthenticated resolution accepted")
            with urllib.request.urlopen(urllib.request.Request(url,headers={"Authorization":"Bearer "+local_token,"Range":"bytes=0-3"}),timeout=3) as response:
                assert response.status==206 and len(response.read())==4
            print(json.dumps(dict(stock_remote_exact_logits=True,stock_client_process_ms=stock_ms,range_and_auth=True)),flush=True)
        try:
            with tensor_model.materialized(af,"0"*64): pass
        except ValueError: pass
        else: raise AssertionError("wrong descriptor accepted")
        print(json.dumps(dict(base_load_ms=base_load,adapter_load_ms=adapter_load,exact_logits=True,train_loss=float(loss.detach()),torch=torch.__version__,transformers=transformers.__version__,peft=peft.__version__)),flush=True)
    finally:
        child.kill();child.wait()
if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__);parser.add_argument("binary",type=Path)
    args=parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp: main(args.binary.resolve(),Path(tmp))
