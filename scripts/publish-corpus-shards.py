#!/usr/bin/env python3
"""Publish verified Corpusforge tokshards to a dedicated private SHA-256 Hub dataset."""
import argparse,hashlib,importlib.util,json,os,re,subprocess,tempfile
from pathlib import Path
from huggingface_hub import HfApi,CommitOperationAdd,CommitOperationDelete,hf_hub_download
from huggingface_hub.errors import HfHubHTTPError
from huggingface_hub.hf_api import RepoFile
spec=importlib.util.spec_from_file_location("memory",Path(__file__).with_name("publish-memory.py"))
p=importlib.util.module_from_spec(spec);spec.loader.exec_module(p)
MAX_FILES=4096
MAX_SHARD=64*1024*1024
INLINE_LIMIT=4_000_000
MARKER="_iotadb/corpusforge-source.json"
# Exact existing shard filenames, no new shard representation.
NAME=re.compile(r"shard-[0-9]+\.(bin|idx)")
def sha(b):return hashlib.sha256(b).hexdigest()
def allowed(name):return name in (MARKER,"manifest.json",".gitattributes") or bool(NAME.fullmatch(name))
def publish(hub,token,repo,source_id,directory,verifier,reviewed,inventory_dir=None,wirefold_inventory=None,reuse_inventory=None):
    if not p.valid_id(source_id) or not all(p.valid_id(x) for x in repo.split("/")) or len(repo.split("/"))!=2 or not p.HEX.fullmatch(reviewed) or not token:raise ValueError("invalid binding")
    hub=p.origin(hub);root=directory.resolve(strict=True)
    manifest=root/"manifest.json"
    if manifest.is_symlink() or manifest.stat().st_size>1_000_000:raise ValueError("manifest bound")
    original=manifest.read_bytes()
    if sha(original)!=reviewed:raise ValueError("reviewed manifest mismatch")
    subprocess.run([str(verifier.resolve()),"verify",str(root)],check=True,stdout=subprocess.DEVNULL)
    if manifest.read_bytes()!=original:raise ValueError("manifest changed during verification")
    m=json.loads(original)
    if m["format"]!="corpusforge-tokshard-v1" or len(m["shards"])*2>MAX_FILES:raise ValueError("manifest format or bound")
    entries={"manifest.json":(None,original,sha(original),len(original))}
    for s in m["shards"]:
        for name,digest in [(s["file"],s["sha256"]),(s["index_file"],s["index_sha256"])]:
            if not NAME.fullmatch(name) or name in entries or not p.HEX.fullmatch(digest):raise ValueError("invalid shard")
            f=root/name
            if f.is_symlink() or not f.is_file() or f.stat().st_size>MAX_SHARD:raise ValueError("shard bound")
            entries[name]=(f,None,digest,f.stat().st_size)
    marker=p.canonical({"format":"corpusforge-tokshard-v1","source_id":source_id})
    entries[MARKER]=(None,marker,sha(marker),len(marker))
    api=HfApi(endpoint=hub,token=token)
    try:info=api.dataset_info(repo)
    except HfHubHTTPError as exc:
        if exc.response is None or exc.response.status_code!=404:raise
        api.create_repo(repo,repo_type="dataset",private=True,exist_ok=True);info=api.dataset_info(repo)
    if info.private is not True or not info.sha:raise ValueError("private dataset required")
    tree={}
    for i in api.list_repo_tree(repo,repo_type="dataset",revision=info.sha,recursive=True):
        if not isinstance(i,RepoFile):continue
        if not allowed(i.path):raise ValueError("destination not dedicated")
        digest=i.lfs.sha256 if i.lfs else i.blob_id
        # Do not confuse a Git SHA-1 OID with iotaDB's SHA-256 raw content identity.
        if i.path!=".gitattributes" and not p.HEX.fullmatch(digest):raise ValueError("SHA-256 Hub tree required")
        tree[i.path]=(digest,i.size)
    if MARKER in tree and tree[MARKER]!=(sha(marker),len(marker)):raise ValueError("source binding mismatch")
    if MARKER not in tree and set(tree)-{".gitattributes"}:raise ValueError("unbound destination")
    changed=[name for name,(_,_,digest,size) in entries.items() if tree.get(name)!=(digest,size)]
    removed=sorted(set(tree)-set(entries)-{".gitattributes"})
    if len(changed)+len(removed)>256:raise ValueError("atomic edit bound")
    inline=sum((entries[n][3]+2)//3*4+256 for n in changed if entries[n][3]<=INLINE_LIMIT)
    if inline>5_800_000:raise ValueError("atomic inline body bound")
    # The path/size mapping and parent-commit CAS remain authoritative. The
    # content inventory is a separately pinned reconciliation hint for peers.
    pin={}
    if reuse_inventory is not None and inventory_dir is None:raise ValueError("inventory arguments required for reuse")
    if (inventory_dir is None)!=(wirefold_inventory is None):raise ValueError("both inventory arguments required")
    if inventory_dir is not None:
        if inventory_dir.resolve().is_relative_to(root):raise ValueError("inventory must be outside source")
        if reuse_inventory is not None:
            old_source,old_pin=reuse_inventory
            if old_source!=reviewed or not p.HEX.fullmatch(old_pin):raise ValueError("inventory reuse requires trusted receipt for this source")
            result=subprocess.run([str(wirefold_inventory.resolve()),"check",str(inventory_dir),old_pin],check=True,capture_output=True,text=True)
        else:
            # The reviewed manifest and source bytes were already verified
            # above. Reuse those identities rather than re-reading all shards
            # through another Corpusforge verification subprocess.
            ids="".join(d+"\n" for d in sorted({row[2] for name,row in entries.items() if NAME.fullmatch(name)}))
            result=subprocess.run([str(wirefold_inventory.resolve()),"build",str(inventory_dir)],input=ids,check=True,capture_output=True,text=True)
        digest=result.stdout.strip()
        if not p.HEX.fullmatch(digest) or manifest.read_bytes()!=original:raise ValueError("inventory binding changed")
        # Prepare the same authenticated packed bytes for R2/RASL consumers.
        # An existing pack is checked against the trusted root, not rebuilt.
        packed=inventory_dir/"inventory.pack"
        if packed.is_symlink():raise ValueError("unsafe inventory pack")
        op="pack-check" if packed.exists() else "pack"
        packed_result=subprocess.check_output([str(wirefold_inventory.resolve()),op,str(inventory_dir),digest,str(packed)],text=True).split()
        if len(packed_result)!=2 or not p.HEX.fullmatch(packed_result[0]) or int(packed_result[1])!=packed.stat().st_size:
            raise ValueError("inventory pack receipt mismatch")
        # Bind the authenticated pack to this reviewed shard set even on reuse.
        with packed.open("rb") as stream:
            if not all(stream.read(32)==bytes.fromhex(d) for d in sorted({row[2] for name,row in entries.items() if NAME.fullmatch(name)})) or stream.read(1):
                raise ValueError("inventory does not match verified shard set")
        pin={"inventory_sha256":digest,"source_manifest_sha256":reviewed,"inventory_reused":reuse_inventory is not None,
             "inventory_pack_sha256":packed_result[0],"inventory_pack_bytes":int(packed_result[1])}
    if not changed and not removed:return dict(revision=info.sha,changed=False,payload_bytes=0,files_written=0,files_removed=0,**pin)
    with tempfile.TemporaryDirectory() as tmp:
        ops=[];count=0
        for name in changed:
            f,data,digest,size=entries[name]
            stage=Path(tmp)/str(count);count+=1
            if f is not None:
                import shutil
                with f.open("rb") as src,stage.open("xb") as dst:shutil.copyfileobj(src,dst,1024*1024)
            else:stage.write_bytes(data)
            if stage.stat().st_size!=size or p.sha_file(stage)!=digest:raise ValueError("source changed during staging")
            ops.append(CommitOperationAdd(name,stage))
        ops.extend(CommitOperationDelete(n) for n in removed)
        receipt=api.create_commit(repo,repo_type="dataset",parent_commit=info.sha[:40],operations=ops,commit_message="Publish verified Corpusforge shards")
    return dict(revision=receipt.oid,changed=True,payload_bytes=sum(entries[n][3] for n in changed),files_written=len(changed),files_removed=len(removed),**pin)

if __name__=="__main__":
    cli=argparse.ArgumentParser(description=__doc__)
    for arg in ("hub-origin","dataset","source-id","reviewed-manifest-sha256"):cli.add_argument("--"+arg,required=True)
    cli.add_argument("--directory",type=Path,required=True);cli.add_argument("--verifier",type=Path,required=True);cli.add_argument("--approved-export",action="store_true",required=True)
    cli.add_argument("--inventory-dir",type=Path);cli.add_argument("--wirefold-inventory",type=Path);cli.add_argument("--reuse-inventory",nargs=2,metavar=("SOURCE_MANIFEST_SHA256","INVENTORY_SHA256"))
    a=cli.parse_args()
    print(json.dumps(publish(a.hub_origin,os.environ["HUB_TOKEN"],a.dataset,a.source_id,a.directory,a.verifier,a.reviewed_manifest_sha256,a.inventory_dir,a.wirefold_inventory,a.reuse_inventory)))

