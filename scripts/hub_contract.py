"""Common v1 contract for disposable native and Worker test repositories."""
import base64
import hashlib
import json
import httpx


def exercise(origin, repo, token=None):
    """Require an already-created empty test repo. Restore its empty head on success."""
    headers = {} if token is None else {"Authorization": "Bearer " + token}
    api = "/api/datasets/" + repo
    with httpx.Client(base_url=origin, headers=headers, trust_env=False, timeout=30) as client:
        def head():
            return client.get(api).raise_for_status().json()["sha"]

        def pin(files):
            rows = [{"path": key, "sha256": hashlib.sha256(data).hexdigest(), "size": len(data)}
                    for key, data in sorted(files.items())]
            manifest = json.dumps({"version": 1, "files": rows}, separators=(",", ":")).encode()
            return hashlib.sha256(manifest).hexdigest()

        def edit(parent, ops, status):
            before = head()
            rows = [{"key":"header","value":{"summary":"contract","parentCommit":parent}}] + ops
            result = client.post(api+"/commit/main",content="\n".join(map(json.dumps,rows))+"\n",
                                 headers={"Content-Type":"application/x-ndjson"})
            assert result.status_code == status, (status,result.status_code)
            assert head() == (before if status!=200 else result.json()["commitOid"])
            return head()

        def add(path, data):
            return {"key":"file","value":{"path":path,"encoding":"base64",
                    "content":base64.b64encode(data).decode()}}

        empty = head()
        assert empty == pin({})
        files = {"docs/z.txt":b"second","docs/a.txt":b"first"}
        first = edit(empty[:40],[add(k,v) for k,v in files.items()],200)
        assert first == pin(files)
        for action in ("deletedFile","deletedFolder"):
            edit(first,[add("uncommitted",b"x"),{"key":action,"value":{"path":"absent"}}],400)
        remove = [{"key":"deletedFolder","value":{"path":"docs"}}]
        edit(empty[:40],remove,409)
        assert edit(first,remove,200) == empty
        previous = client.get(api+"/revision/"+first).raise_for_status().json()
        assert [s["rfilename"] for s in previous["siblings"]] == sorted(files)
        print("PASS shared v1 contract", empty, first)
