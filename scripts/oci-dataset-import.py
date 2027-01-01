#!/usr/bin/env python3
"""Publish a pinned OCI manifest as a Lorelake dataset without copying layers."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import re
import urllib.parse
import urllib.request

spec=importlib.util.spec_from_file_location("exporter",Path(__file__).with_name("funes-export.py"))
export=importlib.util.module_from_spec(spec);spec.loader.exec_module(export)
DIGEST=re.compile(r"sha256:[0-9a-f]{64}")
ACCEPT=", ".join(("application/vnd.oci.image.manifest.v1+json","application/vnd.oci.image.index.v1+json",
                   "application/vnd.docker.distribution.manifest.v2+json","application/vnd.docker.distribution.manifest.list.v2+json"))


def import_manifest(registry, repository, digest, registry_token, store):
    url=urllib.parse.urlsplit(registry)
    if (url.scheme not in ("https","http") or not url.hostname or url.username or url.password
        or url.path not in ("","/") or url.fragment or url.query
        or (url.scheme=="http" and url.hostname not in ("127.0.0.1","localhost","::1"))):
        raise ValueError("registry must be trusted HTTPS origin or loopback")
    if not DIGEST.fullmatch(digest) or not re.fullmatch(r"[a-z0-9]+(?:[._-][a-z0-9]+)*(?:/[a-z0-9]+(?:[._-][a-z0-9]+)*)*",repository):
        raise ValueError("pinned sha256 OCI digest and repository required")
    headers={"Accept":ACCEPT}
    if registry_token:headers["Authorization"]="Bearer "+registry_token
    request=urllib.request.Request(registry.rstrip("/")+"/v2/"+repository+"/manifests/"+digest,headers=headers)
    with urllib.request.build_opener(export.NoRedirect()).open(request,timeout=60) as response:
        raw=response.read(export.LIMIT+1)
    if len(raw)>export.LIMIT or "sha256:"+export.sha(raw)!=digest:
        raise ValueError("OCI manifest integrity")
    manifest=json.loads(raw)
    if manifest.get("schemaVersion")!=2:
        raise ValueError("unsupported OCI manifest")
    media=manifest.get("mediaType")
    if media not in ACCEPT.split(", "):
        raise ValueError("unsupported OCI media type")
    descriptors=manifest.get("manifests",[]) if media.endswith("index.v1+json") or media.endswith("list.v2+json") else [manifest["config"],*manifest["layers"]]
    if len(descriptors)>10000 or any(not DIGEST.fullmatch(d["digest"]) or type(d["size"]) is not int or d["size"]<0
                                     or not isinstance(d["mediaType"],str) for d in descriptors):
        raise ValueError("invalid OCI descriptors")
    # The registry remains authoritative for layers. This is a pinned metadata
    # view, not a CAR closure, mirror, or assertion of layer availability.
    index=json.dumps({"version":1,"source":{"registry":registry.rstrip("/"),"repository":repository,"digest":digest},
                      "descriptors":[{"digest":d["digest"],"size":d["size"],"mediaType":d["mediaType"]} for d in descriptors]},
                     sort_keys=True,separators=(",",":")).encode()
    return export.publish_files(store,[("oci/manifest.json",raw),("oci/descriptors.json",index)],True,incremental=True)


def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--registry",required=True);p.add_argument("--repository",required=True)
    p.add_argument("--digest",required=True);p.add_argument("--endpoint",required=True)
    p.add_argument("--dataset",required=True);p.add_argument("--approved-import",action="store_true",required=True)
    a=p.parse_args()
    print(json.dumps(import_manifest(a.registry,a.repository,a.digest,os.environ.get("OCI_TOKEN"),
                                    export.Store(a.endpoint,os.environ.get("IOTADB_TOKEN"),a.dataset))))


if __name__=="__main__":main()
