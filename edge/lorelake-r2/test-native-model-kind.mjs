import assert from "node:assert/strict";
import {createHash} from "node:crypto";
import {gateway} from "./gateway.mjs";

const hash=createHash("sha256").update("test-token").digest("hex");
const pin="a".repeat(64);
const calls=[];
const registry=gateway("models",async (_env,entry,auth,_signal,write)=>
    auth==="Bearer test-token" && entry.id!=="org/denied" && (!write || entry.id!=="org/readonly"));
const dataset=gateway("datasets",async()=>true);
const env={
    PUBLICATIONS:JSON.stringify([
        {id:"org/new",native:true,nativeKind:"model"},
        {id:"org/legacy",native:true},
        {id:"org/denied",native:true,nativeKind:"model"},
        {id:"org/readonly",native:true,nativeKind:"model"}]),
    NATIVE_GRANTS:JSON.stringify(Object.fromEntries(["new","legacy","denied","readonly"].map(n=>[
        "org/"+n,{reader:"scoped-reader",writers:{[hash]:"scoped-writer"}}]))),
    XET_KEY:"x".repeat(32),XET_ORIGIN:"https://cas.example",
    XET_ISSUER:{fetch(){throw Error("new native model must not call legacy CAS");}},
    BLOB_ORIGIN:"https://blob.example",
    NATIVE_HUB:{async fetch(url,opts){
        const path=new URL(url).pathname;
        calls.push({path,headers:opts.headers,body:opts.body});
        if(path==="/api/repos/create")return Response.json({url:"https://native.internal/model"});
        if(path.endsWith("/info/lfs/objects/batch"))return Response.json({objects:[]});
        if(path.endsWith("/commit/main"))return Response.json({commitOid:pin});
        if(path.includes("/resolve/"))return new Response(null,{status:302,headers:{
            location:"https://blob.example/hub-lfs/"+pin+"/"+pin+"/1/2/"+pin,
            "x-linked-etag":pin,"x-repo-commit":pin}});
        return Response.json({sha:pin});
    }}
};
function request(path,method="GET",body,token="test-token"){
    const headers={authorization:"Bearer "+token};
    if(body!==undefined){body=typeof body==="string"?body:JSON.stringify(body);headers["content-length"]=String(Buffer.byteLength(body));headers["content-type"]="application/json";}
    return new Request("https://models.example"+path,{method,headers,body});
}
let response=await registry.fetch(request("/api/repos/create","POST",{type:"model",organization:"org",name:"new",private:true}),env);
assert.equal(response.status,200);assert.equal(JSON.parse(calls.at(-1).body).type,"model");
assert.equal(calls.at(-1).headers.get("authorization"),"Bearer scoped-writer");
response=await registry.fetch(request("/api/models/org/new/revision/"+pin),env);
assert.equal(response.status,200);assert.equal(calls.at(-1).path,"/api/models/org/new/revision/"+pin);
response=await registry.fetch(request("/api/models/org/new/refs"),env);
assert.equal((await response.json()).branches[0].targetCommit,pin);
response=await registry.fetch(request("/api/models/org/new/commit/main","POST","{}"),env);
assert.equal(response.status,200);assert.equal(calls.at(-1).path,"/api/models/org/new/commit/main");
response=await registry.fetch(request("/org/new.git/info/lfs/objects/batch","POST",{operation:"download",objects:[]}),env);
assert.equal(response.status,200);assert.equal(calls.at(-1).path,"/org/new.git/info/lfs/objects/batch");
assert.equal(calls.at(-1).headers.get("authorization"),"Bearer scoped-reader");
response=await registry.fetch(request("/org/new/resolve/main/weights.bin","HEAD"),env);
assert.equal(response.status,302);assert.equal(calls.at(-1).path,"/org/new/resolve/main/weights.bin");
assert.equal(response.headers.get("x-xet-hash"),null);
response=await registry.fetch(request("/api/models/org/new/xet-write-token/main"),env);assert.equal(response.status,404);
response=await registry.fetch(request("/org/new/resolve/main/weights.bin?xet=read"),env);assert.equal(response.status,404);
response=await registry.fetch(request("/api/models/org/legacy"),env);assert.equal(response.status,200);
assert.equal(calls.at(-1).path,"/api/datasets/org/legacy/revision/main");
response=await registry.fetch(request("/api/repos/create","POST",{type:"model",organization:"org",name:"legacy"}),env);
assert.equal(response.status,200);assert.equal(JSON.parse(calls.at(-1).body).type,"dataset");
const before=calls.length;
assert.equal((await registry.fetch(request("/api/models/org/denied"),env)).status,404);
assert.equal((await registry.fetch(request("/api/models/org/readonly/commit/main","POST","{}"),env)).status,404);
assert.equal(calls.length,before);
assert.equal((await dataset.fetch(request("/api/datasets/org/new"),env)).status,503);
console.log("PASS native model gateway routing/ACL, basic LFS, legacy compatibility and no legacy Xet");
