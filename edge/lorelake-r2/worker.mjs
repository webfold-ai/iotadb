import { DurableObject } from "cloudflare:workers";
import kernel from "./build/iotadb_lorelake_edge.wasm";

const wasm = new WebAssembly.Instance(kernel, {}).exports;
const enc = new TextEncoder(), dec = new TextDecoder("utf-8", {fatal:true});
const HASH = /^[a-f0-9]{64}$/, REF = /^[A-Za-z0-9._-]+(?:\/[A-Za-z0-9._-]+)*$/;
const MAX_CHUNK=4*1024*1024, MAX_MANIFEST=256*1024;
const noStore = {"cache-control":"no-store"};
const res=(status,body=null,headers={})=>new Response(body,{status,headers:{...noStore,...headers}});
const bad=(status=400)=>res(status);
function run(bytes, fn) {
  const p=wasm.input_buffer(bytes.byteLength);
  if(!p && bytes.byteLength) throw new Error("buffer limit");
  new Uint8Array(wasm.memory.buffer,p,bytes.byteLength).set(bytes);
  const v=wasm[fn]();
  return fn==="chunk_digest" ? dec.decode(new Uint8Array(wasm.memory.buffer,v,64)) : v===1;
}
function readHash(bytes) { try {const h=dec.decode(bytes);return HASH.test(h)?h:null;}catch{return null;} }
function validRef(name){return name.length>0 && name.length<=256 && REF.test(name) && !name.split("/").some(x=>x==="."||x==="..");}
function manifest(bytes,hash) {
  if(bytes.byteLength>MAX_MANIFEST||!run(bytes,"valid_manifest")) return null;
  const f=dec.decode(bytes).slice(0,-1).split("\t");
  if(f[0]!==hash)return null;
  const total=Number(f[2]);
  if(!Number.isSafeInteger(total)||total<0)return null;
  const parents=f[1]?f[1].split(","):[];
  const chunks=f[3]?f[3].split(","):[];
  const toc=f[4]?f[4].split(",").map(x=>x.split(":")):[];
  const segments=toc.map(x=>({hash:x[1],size:Number(x[3])}));
  if(segments.some(x=>!Number.isSafeInteger(x.size)||x.size<0)) return null;
  return {parents,chunks,total,segments};
}
async function limited(request,max) {
  const declared=request.headers.get("content-length");
  if(declared!==null&&(!/^\d+$/.test(declared)||Number(declared)>max))return null;
  if(!request.body)return new Uint8Array(0);
  const reader=request.body.getReader(), parts=[];let n=0;
  try {
    for(;;){const {done,value}=await reader.read();if(done)break;n+=value.byteLength;if(n>max){await reader.cancel();return null;}parts.push(value);}
  }finally{reader.releaseLock();}
  if(declared!==null&&Number(declared)!==n)return null;
  const out=new Uint8Array(n);let at=0;for(const part of parts){out.set(part,at);at+=part.length;}return out;
}
async function authorized(request,env,token=env.IOTADB_OPERATOR_TOKEN) {
  if(env.IOTADB_MODE!=="single-bucket-v1"||typeof token!=="string"||token.length<32||token.length>256)return false;
  const supplied=request.headers.get("authorization");
  if(!supplied?.startsWith("Bearer ")||supplied.length>263)return false;
  // Fixed-length comparison via Web Crypto. No credential or private content is logged.
  const key=await crypto.subtle.importKey("raw",enc.encode(token),{name:"HMAC",hash:"SHA-256"},false,["sign","verify"]);
  const tag=await crypto.subtle.sign("HMAC",key,enc.encode(token));
  return crypto.subtle.verify("HMAC",key,tag,enc.encode(supplied.slice(7)));
}
function headHeaders(object){return {"etag":object.httpEtag,"content-length":String(object.size),"content-type":"application/octet-stream","accept-ranges":"bytes"};}
function exactBytes(a,b){if(a.byteLength!==b.byteLength)return false;for(let i=0;i<a.length;i++)if(a[i]!==b[i])return false;return true;}
function conditional(header,value){return new Headers({[header]:value});}
function xml(s){return String(s).replaceAll("&","&amp;").replaceAll("<","&lt;").replaceAll(">","&gt;").replaceAll('"',"&quot;").replaceAll("'","&apos;");}
function splitPath(path,bucket){
  const base="/"+bucket;
  if(path===base||path===base+"/")return "";
  if(!path.startsWith(base+"/"))return null;
  const raw=path.slice(base.length+1);
  if(raw.includes("%")||raw.includes("\\")||raw.includes("//"))return null;
  return raw;
}
function keyKind(key){
  if(key.startsWith("chunks/")&&HASH.test(key.slice(7)))return "chunk";
  if(key.startsWith("manifests/")&&HASH.test(key.slice(10)))return "manifest";
  if(key.startsWith("refs/")&&validRef(key.slice(5)))return "ref";
  if(/^_probe_[0-9]+_[0-9]+$/.test(key))return "probe";
  return null;
}
function guardCondition(request,kind) {
  const none=request.headers.get("if-none-match"), match=request.headers.get("if-match");
  if(kind==="chunk"||kind==="manifest")return none==="*"&&match===null;
  return (none==="*"&&match===null)||(none===null&&/^"[^"\x00-\x20]{1,128}"$/.test(match||""));
}
async function readObject(request,bucket,key,kind){
  if(request.method==="HEAD"){const obj=await bucket.head(key);return obj?res(200,null,headHeaders(obj)):bad(404);}
  const range=request.headers.get("range");
  if(range!==null){
    if(kind!=="chunk")return bad(400);
    const m=/^bytes=(\d*)-(\d*)$/.exec(range);
    if(!m||(!m[1]&&!m[2]))return bad(400);
    const h=await bucket.head(key);if(!h)return bad(404);
    const n=h.size;let start,end;
    if(!m[1]){const count=Number(m[2]);if(!Number.isSafeInteger(count)||count<1||!n)return res(416,null,{"content-range":"bytes */"+n});start=Math.max(0,n-count);end=n-1;}
    else {start=Number(m[1]);end=m[2]?Math.min(Number(m[2]),n-1):n-1;if(!Number.isSafeInteger(start)||!Number.isSafeInteger(end)||start>=n||end<start)return res(416,null,{"content-range":"bytes */"+n});}
    const o=await bucket.get(key,{range:{offset:start,length:end-start+1}});if(!o||!o.body)return bad(404);
    return res(206,o.body,{...headHeaders(o),"content-length":String(end-start+1),"content-range":"bytes "+start+"-"+end+"/"+n});
  }
  const o=await bucket.get(key);return o&&o.body?res(200,o.body,headHeaders(o)):bad(404);
}
async function list(request,env){
  const p=new URL(request.url).searchParams;
  if(p.get("list-type")!=="2"||[...p.keys()].some(k=>!["list-type","prefix","continuation-token","max-keys"].includes(k))||new Set(p.keys()).size!==[...p.keys()].length)return bad(400);
  const prefix=p.get("prefix")||"";
  if(!["chunks/","manifests/","refs/"].some(k=>prefix.startsWith(k))||prefix.length>300)return bad(400);
  const limit=Number(p.get("max-keys")||1000), cursor=p.get("continuation-token")||undefined;
  if(!Number.isSafeInteger(limit)||limit<1||limit>1000||(cursor&&cursor.length>4096))return bad(400);
  const r=await env.CONTENT.list({prefix,limit,cursor});
  const b=r.objects.map(o=>"<Contents><Key>"+xml(o.key)+"</Key><Size>"+o.size+"</Size><ETag>"+xml(o.httpEtag)+"</ETag></Contents>").join("");
  if(r.truncated&&!r.cursor)return bad(503);
  const result="<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>"+xml(env.IOTADB_BUCKET)+"</Name><Prefix>"+xml(prefix)+"</Prefix><KeyCount>"+r.objects.length+"</KeyCount><MaxKeys>"+limit+"</MaxKeys><IsTruncated>"+r.truncated+"</IsTruncated>"+b+(r.truncated?"<NextContinuationToken>"+xml(r.cursor)+"</NextContinuationToken>":"")+"</ListBucketResult>";
  return res(200,result,{"content-type":"application/xml","content-length":String(enc.encode(result).length)});
}

/**
 * R2 remains the one portable object authority. The per-bucket SQLite DO holds
 * only verified immutable-content receipts, never blob copies or a separate ref
 * head. It checks manifests using indexed receipts rather than O(chunks) remote
 * HEADs. R2 conditional PUT is the linearization point for ref publication.
 */
export class LoreCoordinator extends DurableObject {
  constructor(ctx,env){
    super(ctx,env);
    this.sql=ctx.storage.sql;
    if(env.IOTADB_HUB==="artifact-v1"){
      this.sql.exec("CREATE TABLE IF NOT EXISTS hub_xet(oid TEXT PRIMARY KEY,plan TEXT NOT NULL)");
      this.sql.exec("CREATE TABLE IF NOT EXISTS hub_artifact(oid TEXT PRIMARY KEY,version TEXT NOT NULL,size INTEGER NOT NULL)");
      this.sql.exec("CREATE TABLE IF NOT EXISTS hub_revision(pin TEXT PRIMARY KEY,version TEXT NOT NULL)");
      this.sql.exec("CREATE TABLE IF NOT EXISTS hub_head(id INTEGER PRIMARY KEY,pin TEXT NOT NULL,generation INTEGER NOT NULL)");
    }
    this.sql.exec("CREATE TABLE IF NOT EXISTS chunks(hash TEXT PRIMARY KEY,size INTEGER NOT NULL)");
    this.sql.exec("CREATE TABLE IF NOT EXISTS manifests(hash TEXT PRIMARY KEY,parents TEXT NOT NULL,etag TEXT NOT NULL)");
  }
  // One coordinator per dedicated repository. Register only after verifying
  // both the complete SHA-256 and the Wirefold chunk manifest.
  artifact(oid) {
    return this.sql.exec("SELECT version,size FROM hub_artifact WHERE oid=?",oid).toArray()[0]??null;
  }
  xetPlan(oid) {
    const row=this.sql.exec("SELECT plan FROM hub_xet WHERE oid=?",oid).toArray()[0];
    return row?JSON.parse(row.plan):null;
  }
  recordArtifact(oid,version,size,layout) {
    this.sql.exec("INSERT OR IGNORE INTO hub_artifact VALUES(?,?,?)",oid,version,size);
    const prior=this.artifact(oid);
    if(prior.version!==version || prior.size!==size)return false;
    if(layout)this.sql.exec("INSERT OR IGNORE INTO hub_xet VALUES(?,?)",oid,JSON.stringify(layout));
    return true;
  }
  revision(rev) {
    return rev==="main"
      ? this.sql.exec("SELECT h.pin,h.generation,r.version FROM hub_head h JOIN hub_revision r ON h.pin=r.pin WHERE h.id=1").toArray()[0]??null
      : this.sql.exec("SELECT pin,version FROM hub_revision WHERE pin=?",rev).toArray()[0]??null;
  }
  publishArtifact(expected,pin,version) {
    return this.ctx.storage.transactionSync(()=>{
      const head=this.revision("main");
      if ((head?.generation??0)!==expected) return false;
      if (this.artifact(pin)?.version!==version) throw Error("missing catalog receipt");
      this.sql.exec("INSERT OR IGNORE INTO hub_revision VALUES(?,?)",pin,version);
      this.sql.exec("INSERT OR REPLACE INTO hub_head VALUES(1,?,?)",pin,expected+1);
      return true;
    });
  }
  // Cache only derived immutable metadata. A branch pointer is always read from R2.
  async hubLayout(hash) {
    if (!HASH.test(hash)) throw Error("invalid version");
    const cached = this.layouts?.get(hash);
    if (cached) return cached;
    const row = this.sql.exec("SELECT etag FROM manifests WHERE hash=?",hash).toArray()[0];
    if (!row) throw Error("unregistered version");
    const obj = await this.env.CONTENT.get("manifests/"+hash);
    if (!obj || obj.httpEtag !== row.etag || obj.size > MAX_MANIFEST) throw Error("manifest drift");
    const info = manifest(new Uint8Array(await obj.arrayBuffer()),hash);
    if (!info) throw Error("invalid manifest");
    const sizes = this.chunkSizes(info.chunks);
    let end = 0;
    const parts = info.chunks.map(h => {
      const size = sizes.get(h);
      if (size === undefined) throw Error("missing receipt");
      return {hash:h, size, end:end+=size};
    });
    if (end !== info.total) throw Error("size mismatch");
    const layout = {parts, total:end};
    // Retain at most 16 small layouts. Large artifacts still use the indexed receipt path.
    if (parts.length <= 128) {
      this.layouts ??= new Map();
      if (this.layouts.size >= 16) this.layouts.delete(this.layouts.keys().next().value);
      this.layouts.set(hash,layout);
    }
    return layout;
  }
  async hubPlan(root,kind,id,path,tree) {
    let index = this.catalogs?.get(root);
    if (!index) {
      const {parts,total} = await this.hubLayout(root);
      if (total > 65536 || parts.length !== 1) throw Error("expected one small catalog chunk");
      index = JSON.parse(dec.decode(await hubChunk(this.env,parts[0],false)));
      if (!Array.isArray(index.files) || index.files.length > 512) throw Error("catalog size");
      const seen = new Set();
      for (const file of index.files) {
        if (typeof file.path !== "string" || !validRef(file.path) || seen.has(file.path) ||
            typeof file.version !== "string" || !HASH.test(file.version)) throw Error("catalog entry");
        seen.add(file.path);
      }
      this.catalogs ??= new Map();
      if (this.catalogs.size >= 4) this.catalogs.delete(this.catalogs.keys().next().value);
      this.catalogs.set(root,index);
    }
    if (index.kind !== kind || index.id !== id) return null;
    if (tree) {
      const entries = [];
      for (const f of index.files) {
        const layout = await this.hubLayout(f.version);
        entries.push({type:"file",path:f.path,oid:"lore-"+f.version,size:layout.total});
      }
      return {entries};
    }
    if (!path) return {siblings:index.files.map(f=>({rfilename:f.path}))};
    const file = index.files.find(f=>f.path===path);
    if (!file) return null;
    return {version:file.version,...await this.hubLayout(file.version)};
  }
  noteChunk(hash,size){
    if(!HASH.test(hash)||!Number.isSafeInteger(size)||size<0||size>MAX_CHUNK)return false;
    this.sql.exec("INSERT OR IGNORE INTO chunks(hash,size) VALUES (?,?)",hash,size);
    return this.sql.exec("SELECT size FROM chunks WHERE hash=?",hash).one().size===size;
  }
  chunkSizes(hashes){
    const unique=[...new Set(hashes)], result=new Map();
    // One indexed batch per 64 addresses, not one query or network hop per chunk.
    for(let at=0;at<unique.length;at+=64){
      const batch=unique.slice(at,at+64);
      const sql="SELECT hash,size FROM chunks WHERE hash IN ("+batch.map(()=>"?").join(",")+")";
      for(const row of this.sql.exec(sql,...batch))result.set(row.hash,row.size);
    }
    return result;
  }
  async putManifest(hash,bytes,registerOnly=false){
    const data=new Uint8Array(bytes);
    const info=manifest(data,hash);if(!info)return {status:422};
    let sum=0;
    const sizes=this.chunkSizes([...info.chunks,...info.segments.map(x=>x.hash)]);
    for(const h of info.chunks){const size=sizes.get(h);if(size===undefined)return {status:422};sum+=size;if(!Number.isSafeInteger(sum))return {status:422};}
    if(sum!==info.total||info.segments.some(x=>sizes.get(x.hash)!==x.size))return {status:422};
    // A genuinely published lineage has each direct parent previously registered.
    if(info.parents.some(p=>p===hash||!this.sql.exec("SELECT 1 FROM manifests WHERE hash=?",p).toArray().length))return {status:422};
    const key="manifests/"+hash;
    let o=registerOnly?null:await this.env.CONTENT.put(key,data,{onlyIf:conditional("if-none-match","*")});
    let status=200;
    if(!o){ // Duplicate is only acknowledged when exact bytes match.
      const existing=await this.env.CONTENT.get(key);
      if(!existing||!existing.body||existing.size!==data.length||!exactBytes(new Uint8Array(await existing.arrayBuffer()),data))return {status:422};
      o=existing;status=412;
    }
    this.sql.exec("INSERT OR IGNORE INTO manifests(hash,parents,etag) VALUES (?,?,?)",hash,info.parents.join(","),o.httpEtag);
    const recorded=this.sql.exec("SELECT parents,etag FROM manifests WHERE hash=?",hash).one();
    if(recorded.parents!==info.parents.join(",")||recorded.etag!==o.httpEtag)return {status:422};
    return {status,etag:o.httpEtag};
  }
  isAncestor(old,value,parents){
    // Registered manifests are immutable and admitted parent-first. Traverse only
    // until the observed ref is found; batches are local indexed SQLite reads.
    // No mutable secondary head, no network call or await between these reads.
    const seen=new Set([value]), todo=parents?parents.split(","):[];
    while(todo.length){
      const batch=[];
      while(todo.length&&batch.length<64){
        const h=todo.pop();
        if(h===old)return true;
        if(!seen.has(h)){seen.add(h);batch.push(h);}
      }
      if(!batch.length)continue;
      const query="SELECT hash,parents FROM manifests WHERE hash IN ("+batch.map(()=>"?").join(",")+")";
      const rows=this.sql.exec(query,...batch).toArray();
      if(rows.length!==batch.length)return false;
      for(const row of rows)if(row.parents)todo.push(...row.parents.split(","));
    }
    return false;
  }
  async putRef(name,value,none,match){
    if(!validRef(name)||!HASH.test(value))return {status:422};
    const manifestRow=this.sql.exec("SELECT parents FROM manifests WHERE hash=?",value).toArray()[0];
    if(!manifestRow)return {status:422};
    const bucket=this.env.CONTENT,key="refs/"+name;
    const current=await bucket.get(key);
    if(none==="*"){
      if(current)return {status:412};
    }else{
      if(!current||!current.body||current.httpEtag!==match)return {status:412};
      if(current.size!==64)return {status:422};
      const old=readHash(new Uint8Array(await current.arrayBuffer()));
      if(!old)return {status:422};
      if(old===value)return {status:200,etag:current.httpEtag}; // exact retry
      if(!this.isAncestor(old,value,manifestRow.parents))return {status:422}; // no lost branch/ABA
    }
    const o=await bucket.put(key,value,{onlyIf:none==="*"?conditional("if-none-match","*"):conditional("if-match",match)});
    return o?{status:200,etag:o.httpEtag}:{status:412};
  }
}

// Optional private service binding for an S3 mirror. Only a verified chunk address
// crosses the boundary. No public URL, query parameter, bearer or Range is relayed.
async function readVerified(env,part,mirror,prefix="chunks/",bucket=env.CONTENT) {
  let data;
  if (mirror && env.S3_CHUNKS) {
    const r = await env.S3_CHUNKS.fetch("https://chunks.invalid/chunks/"+part.hash,{redirect:"manual"});
    if (r.status !== 200) throw Error("mirror unavailable");
    data = await limited(r,part.size);
  } else {
    const obj = await bucket.get(prefix+part.hash);
    if (!obj || obj.size !== part.size) throw Error("missing chunk");
    data = new Uint8Array(await obj.arrayBuffer());
  }
  if (!data || data.length !== part.size || run(data,"chunk_digest") !== part.hash)
    throw Error("unverified chunk");
  return data;
}

// Opt-in per-isolate cache of verified immutable bytes. Never cache mutable refs,
// credentials or responses. No sharing between different buckets.
const hotChunks = new Map();
let hotBytes = 0;
async function hubChunk(env,part,mirror) {
  if (env.IOTADB_HUB_CACHE !== "verified-v1" || part.size > 262144)
    return readVerified(env,part,mirror);
  const key = env.IOTADB_BUCKET + (mirror && env.S3_CHUNKS ? ":s3:" : ":r2:") + part.hash;
  const cached = hotChunks.get(key);
  if (cached) {
    if (cached.length !== part.size) throw Error("receipt mismatch");
    return cached;
  }
  const data = await readVerified(env,part,mirror);
  if (!hotChunks.has(key)) {
    while (hotBytes + data.length > 524288 || hotChunks.size >= 16) {
      const oldest = hotChunks.keys().next().value;
      hotBytes -= hotChunks.get(oldest).length;
      hotChunks.delete(oldest);
    }
    hotChunks.set(key,data);
    hotBytes += data.length;
  }
  return data;
}

function hubRange(value,size) {
  if (value === null) return [0,size];
  const m = /^bytes=(\d*)-(\d*)$/.exec(value);
  if (!m || !(m[1] || m[2])) return null;
  const a = Number(m[1]), b = Number(m[2]);
  if (!Number.isSafeInteger(a) || !Number.isSafeInteger(b)) return null;
  const from = m[1] ? a : Math.max(0,size-b);
  const to = m[1] && m[2] ? Math.min(b+1,size) : size;
  return from < to ? [from,to] : null;
}

// Match the native dataset snapshot format in iotaDB #71. These refs contain
// ordinary Lorelake versions. The alias content is a SHA-256, not a version ID.
async function hfRef(env, key) {
  const obj = await env.CONTENT.get("refs/"+key);
  if (!obj) return null;
  const hash = obj.size === 64 && readHash(new Uint8Array(await obj.arrayBuffer()));
  if (!hash) throw Error("invalid ref");
  return hash;
}

async function hfBytes(env,layout,limit,expected,mirror=false) {
  if (layout.total > limit || layout.parts.length > 512) throw Error("snapshot limit");
  const bytes = new Uint8Array(layout.total);
  for (const part of layout.parts)
    bytes.set(await hubChunk(env,part,mirror),part.end-part.size);
  if (expected) {
    const digest = new Uint8Array(await crypto.subtle.digest("SHA-256",bytes));
    if (Array.from(digest,b=>b.toString(16).padStart(2,"0")).join("") !== expected)
      throw Error("snapshot SHA-256 mismatch");
  }
  return bytes;
}

async function datasetPlan(env,stub,id,revision,path,tree) {
  if (id.split("/").some(p=>p.length>96)) return {error:400};
  const prefix = "hf/"+id+"/";
  let commit = revision;
  if (revision==="main") {
    const alias = await hfRef(env,prefix+"main");
    if (!alias) return {error:404};
    commit = readHash(await hfBytes(env,await stub.hubLayout(alias),64));
    if (!commit) return {error:503};
  }
  if (!HASH.test(commit)) return {error:400};
  const root = await hfRef(env,prefix+"revisions/"+commit);
  if (!root) return {error:404};
  const raw = await hfBytes(env,await stub.hubLayout(root),4000000,commit);
  const index = JSON.parse(dec.decode(raw));
  const seen = new Set();
  if (index.version!==1 || !Array.isArray(index.files) || index.files.length>10000)
    return {error:503};
  for (const f of index.files) {
    if (typeof f.path!=="string" || !f.path.split("/").every(p=>p.length<=96 && validRef(p)) ||
        seen.has(f.path) || typeof f.sha256!=="string" || !HASH.test(f.sha256) ||
        !Number.isSafeInteger(f.size) || f.size<0 || f.size>4000000) return {error:503};
    seen.add(f.path);
  }
  if (tree) return {commit,entries:index.files.map(f=>({type:"file",path:f.path,oid:f.sha256,size:f.size}))};
  if (!path) return {commit,siblings:index.files.map(f=>({rfilename:f.path,size:f.size}))};
  const file = index.files.find(f=>f.path===path);
  if (!file) return {error:404};
  const object = await hfRef(env,prefix+"objects/"+file.sha256);
  if (!object) return {error:503};
  const layout = await stub.hubLayout(object);
  if (layout.total!==file.size) return {error:503};
  return {commit,version:file.sha256,...layout};
}

async function hubRead(request,env,url) {
  const tree = /^\/api\/(models|datasets)\/([^/]+\/[^/]+)\/tree\/([^/]+)$/.exec(url.pathname);
  if (tree && url.searchParams.get("recursive")!=="true") return bad(400);
  const info = tree || /^\/api\/(models|datasets)\/([^/]+\/[^/]+)(?:\/revision\/([^/]+))?$/.exec(url.pathname);
  const file = /^\/(?:(datasets)\/)?([^/]+\/[^/]+)\/resolve\/([^/]+)\/(.+)$/.exec(url.pathname);
  if (!info && !file) return bad(404);
  if (!["GET","HEAD"].includes(request.method)) return bad(405);
  const [,type,id,revision="main",path] = info || file;
  const kind = type || "models";
  if (!validRef(id) || !validRef(revision) || (file && !validRef(path))) return bad(400);
  const stub = env.COORDINATOR.getByName(env.IOTADB_BUCKET);
  let root = revision, plan;
  if (kind==="datasets") {
    plan = await datasetPlan(env,stub,id,revision,path,!!tree);
    if (plan.error) return bad(plan.error);
    root = plan.commit;
  } else {
    // Pin by a published, repository-scoped ref, never by a guessed staged digest.
    const pinned = HASH.test(revision);
    const key = "hub/"+kind+"/"+id+"/"+(pinned?"revisions/":"")+revision;
    if (!validRef(key)) return bad(400);
    root = await hfRef(env,key);
    if (!root) return bad(404);
    if (pinned && root !== revision) return bad(503);
    plan = await stub.hubPlan(root,kind,id,path || "",!!tree);
    if (!plan) return bad(404);
  }
  const headers = {"x-repo-commit":root, "cache-control":"private, no-store"};
  if (info) {
    headers["content-type"]="application/json";
    return res(200,request.method==="HEAD"?null:JSON.stringify(tree ? plan.entries : {id,sha:root,private:true,siblings:plan.siblings}),headers);
  }
  headers.etag = '"'+(kind==="models"?"lore-":"")+plan.version+'"';
  headers["accept-ranges"]="bytes";
  headers["content-type"]="application/octet-stream";
  if (request.headers.get("if-none-match")===headers.etag) return res(304,null,headers);
  const ifRange = request.headers.get("if-range");
  const range = ifRange && ifRange !== headers.etag ? null : request.headers.get("range");
  const span = hubRange(range,plan.total);
  if (!span) return res(416,null,{"content-range":"bytes */"+plan.total});
  const [from,to] = span;
  headers["content-length"]=String(to-from);
  if (range) headers["content-range"]="bytes "+from+"-"+(to-1)+"/"+plan.total;
  const status = range ? 206 : 200;
  if (request.method==="HEAD") return res(status,null,headers);
  if (kind==="datasets") {
    const bytes = await hfBytes(env,plan,4000000,plan.version,true);
    return res(status,bytes.subarray(from,to),headers);
  }
  if (!plan.total) return res(status,null,headers);
  const needed = plan.parts.filter(p=>p.end>from && p.end-p.size<to && p.size);
  async function read(part) {
    const bytes = await hubChunk(env,part,true);
    const start = part.end-part.size;
    return bytes.slice(Math.max(0,from-start),Math.min(part.size,to-start));
  }
  const first = await read(needed[0]);
  if (needed.length===1) return res(status,first,headers);
  let i=0;
  return res(status,new ReadableStream({
    async pull(controller) {
      controller.enqueue(i===0?first:await read(needed[i]));
      if (++i===needed.length) controller.close();
    }
  }),headers);
}

// Optional single-repository backend for gateway.mjs. Immutable bytes stay
// in Lorelake. The coordinator owns the only mutable publication pointer.
const MAX_ARTIFACT=768*1024*1024;
const hexBytes=buf=>Array.from(new Uint8Array(buf),b=>b.toString(16).padStart(2,"0")).join("");
const sha=async bytes=>hexBytes(await crypto.subtle.digest("SHA-256",bytes));
const hubJSON=(body,status=200)=>Response.json(body,{status,headers:noStore});
function filePath(path) {
  return typeof path==="string" && path.length<=1024 &&
    path.split("/").every(s=>s.length<=96 && validRef(s));
}
// Xet v1 upload and v2 reconstruction. Wasm scratch is copied before any await.
function xop(bytes,op,arg=0){
  if(bytes.length>MAX_CHUNK)throw Error("codec input bound");
  const p=wasm.input_buffer(bytes.length);
  new Uint8Array(wasm.memory.buffer,p,bytes.length).set(bytes);
  const len=wasm.xet_op(op,arg);
  return new Uint8Array(wasm.memory.buffer,wasm.xet_output(),len).slice();
}
function joinBytes(parts){
  const out=new Uint8Array(parts.reduce((n,b)=>n+b.length,0));
  let offset=0;
  for(const b of parts){out.set(b,offset);offset+=b.length;}
  return out;
}
function recipe(){
  let carry=new Uint8Array(),offset=0;
  const groups=[],nodes=[];
  function append(block,last){
    for(let i=0;i<block.length;i+=MAX_CHUNK/2){
      const data=joinBytes([carry,block.subarray(i,i+MAX_CHUNK/2)]);
      const batch=xop(data,0,Number(last&&i+MAX_CHUNK/2>=block.length));
      const view=new DataView(batch.buffer),sizes=[];
      let size=0;
      for(let j=0;j<batch.length;j+=36){
        const n=view.getUint32(j+32,true);
        sizes.push(n);size+=n;
      }
      if(size){
        groups.push({offset,size,sizes,hash:dec.decode(xop(batch,1))});
        nodes.push(batch);offset+=size;
      }
      carry=data.slice(size);
    }
  }
  return {append,finish(size){
    if(carry.length || offset!==size)throw Error("incomplete layout");
    return {hash:dec.decode(xop(joinBytes(nodes),1,1)),groups};
  }};
}

const u24=(bytes,i)=>bytes[i]+256*bytes[i+1]+65536*bytes[i+2];
function xhash(raw){
  const v=new DataView(raw.buffer,raw.byteOffset,32);
  return [0,8,16,24].map(i=>v.getBigUint64(i,true).toString(16).padStart(16,"0")).join("");
}
async function xsign(env,text){
  const key=await crypto.subtle.importKey("raw",enc.encode(env.IOTADB_XET_KEY),{name:"HMAC",hash:"SHA-256"},false,["sign"]);
  return hexBytes(await crypto.subtle.sign("HMAC",key,enc.encode((env.IOTADB_HUB_KIND==="models"?"model:":"")+env.IOTADB_HUB_REPO+"\n"+text)));
}
async function xgrant(env,oid,hash){
  const exp=Math.floor(Date.now()/1000)+900;
  const payload=[oid||"write",crypto.randomUUID(),exp].join(".");
  return hubJSON({exp,hash,accessToken:payload+"."+await xsign(env,payload),casUrl:env.IOTADB_HUB_ORIGIN});
}
async function xscope(env,request){
  const auth=request.headers.get("authorization")||"";
  const match=/^Bearer ((write|[a-f0-9]{64})\.([a-f0-9-]{36})\.(\d+))\.([a-f0-9]{64})$/.exec(auth);
  if(!match || Number(match[4])<=Date.now()/1000 || await xsign(env,match[1])!==match[5])return null;
  return {scope:match[2],session:match[3],exp:Number(match[4])};
}

// Decode bounded frames to immutable Wirefold blocks. Staging indices are
// private to the upload session and can expire independently of shared data.
async function stageXorb(req,env,session,hash){
  if(!req.body)return bad(400);
  const stream=req.body.getReader(), pages=[],offsets=[0],leaves=[];
  let pending=new Uint8Array(),block=new Uint8Array(MAX_CHUNK),used=0,total=0;
  async function flush(){
    const bytes=block.subarray(0,used),address=run(bytes,"chunk_digest");
    await pool(env).put(pagesPrefix(env,session)+address,bytes,{onlyIf:conditional("if-none-match","*")});
    pages.push({hash:address,size:used,end:total});
    used=0;
  }
  for(;;){
    const {done,value}=await stream.read();
    if(done)break;
    const data=joinBytes([pending,value]);
    let pos=0;
    while(pos+8<=data.length){
      const n=u24(data,pos+1),codec=data[pos+4],size=u24(data,pos+5);
      if(data[pos]!==0||codec>2||!n||n>132096||!size||size>131072)return bad(422);
      if(pos+8+n>data.length)break;
      const raw=xop(data.subarray(pos+8,pos+8+n),2+codec,size);
      if(raw.length!==size || total+size>72*1024*1024 || leaves.length>=65536)return bad(422);
      if(used+size>block.length)await flush();
      leaves.push(xop(raw,5));block.set(raw,used);
      used+=size;total+=size;offsets.push(total);pos+=8+n;
    }
    pending=data.slice(pos);
  }
  if(pending.length||!used||dec.decode(xop(joinBytes(leaves),1))!==hash)return bad(422);
  await flush();
  await env.CONTENT.put("xet-staging/"+session+"/"+hash+".index",xorbIndex(hash,leaves,total));
  await env.CONTENT.put("xet-staging/"+session+"/"+hash,JSON.stringify({offsets,pages}));
  return hubJSON({result:1,was_inserted:true});
}

async function* unpack(env,session,terms){
  for(const {key,start,end,len} of terms){
    const obj=await env.CONTENT.get("xet-staging/"+session+"/"+key);
    if(!obj || obj.size>1048576)throw Error("missing xorb");
    const {offsets,pages}=await obj.json();
    const lo=offsets[start],hi=offsets[end];
    if(!(start<end && hi-lo===len))throw Error("invalid segment");
    for(const page of pages){
      const base=page.end-page.size;
      if(base>=hi || page.end<=lo)continue;
      const bytes=await readVerified(env,page,false,pagesPrefix(env,session),pool(env));
      yield bytes.subarray(Math.max(0,lo-base),Math.min(page.size,hi-base));
    }
  }
}
// Validate both upstream streaming and indexed MDB layouts. Resolve every
// truncated hash through its physical record, including equal-key collisions.
function validTables(v,pos,xorbAt,files,records){
  const size=v.byteLength,u64=p=>v.getBigUint64(p,true),u32=p=>v.getUint32(p,true);
  if(u64(40)===0n)return pos===size;
  const footer=size-200;
  if(u64(40)!==200n||pos>footer)return false;
  let stored=0,disk=0,chunks=0;
  for(const bytes of records.values()){
    const h=new DataView(bytes.buffer,bytes.byteOffset);
    stored+=h.getUint32(40,true);disk+=h.getUint32(44,true);chunks+=bytes.length/48-1;
  }
  const indexed=footer!==pos;
  const nf=indexed?files.length:0,nx=indexed?records.size:0,nc=indexed?chunks:0;
  const xo=pos+12*nf,co=xo+12*nx;
  if(co+16*nc!==footer)return false;
  const expiry=u64(footer+112);
  if(expiry!==0n&&expiry!==0xffffffffffffffffn)return false;
  const expected=[1,48,xorbAt,pos,nf,xo,nx,co,nc,0,0,0,0,0,expiry,
    0,0,0,0,0,0,disk,files.reduce((n,f)=>n+f.size,0),stored,footer];
  if(!expected.every((n,i)=>u64(footer+8*i)===BigInt(n)))return false;
  if(!indexed)return true;
  // Indices are relative to each section in 48-byte units.
  const fileRows=new Set(files.map(f=>f.row)),xorbRows=new Map();
  let row=0;
  for(const index of records.values()){
    xorbRows.set(row,index.length/48-1);row+=index.length/48;
  }
  const seen=new Uint8Array(row);
  for(const [offset,count,width,base] of [[pos,nf,12,48],[xo,nx,12,xorbAt],[co,nc,16,xorbAt]]){
    let prev=-1n;
    for(let i=0;i<count;i++){
      const p=offset+i*width,key=u64(p),id=u32(p+8);
      if(key<prev)return false;
      prev=key;
      let target=id;
      if(width===16){
        const j=u32(p+12);
        if(!xorbRows.has(id)||j>=xorbRows.get(id))return false;
        target+=1+j;
      }else if(base===48){
        if(!fileRows.delete(id))return false;
      }else if(!xorbRows.has(id))return false;
      if(base!==48&&seen[target]++)return false;
      if(u64(base+48*target)!==key)return false;
    }
  }
  return true;
}
const endMarker=new Uint8Array(48).fill(255,0,32);
const zero=(data,pos,n)=>data.subarray(pos,pos+n).every(x=>x===0);
// A dedicated shared binding is an explicit read-equivalent trust boundary.
// Never share staging grants or the per-repository Hub CONTENT binding.
const shared=env=>env.IOTADB_XET_DEDUP==="shared"&&!!env.XET_POOL;
const enabled=env=>env.IOTADB_XET_DEDUP==="repository"||shared(env);
const pool=env=>shared(env)?env.XET_POOL:env.CONTENT;
const domain=env=>shared(env)?"xet-pool/v1/":"xet-dedup/"+env.IOTADB_HUB_KIND+"/"+env.IOTADB_HUB_REPO+"/";
const pagesPrefix=(env,session)=>enabled(env)
  ? domain(env)+"pages/" : "xet-staging/"+session+"/pages/";
function xorbIndex(hash,leaves,total){
  const bytes=new Uint8Array(48*(1+leaves.length)),v=new DataView(bytes.buffer);
  for(let i=0;i<4;i++)v.setBigUint64(i*8,BigInt("0x"+hash.slice(16*i,16*i+16)),true);
  v.setUint32(36,leaves.length,true);
  v.setUint32(40,total,true);
  let offset=0;
  for(let i=0;i<leaves.length;i++){
    const pos=48*(1+i),leaf=leaves[i],n=new DataView(leaf.buffer,leaf.byteOffset).getUint32(32,true);
    bytes.set(leaf.subarray(0,32),pos);
    v.setUint32(pos+32,offset,true);v.setUint32(pos+36,n,true);offset+=n;
  }
  return bytes;
}
async function admitShard(env,session,data,pos,files){
  const xorbAt=pos;
  const base="xet-staging/"+session+"/",declared=new Set(),records=new Map();
  const view=new DataView(data.buffer,data.byteOffset,data.length);
  const keyAt=i=>xhash(data.subarray(i,i+32));
  for(;;){
    if(pos+48>data.length)return null;
    if(exactBytes(data.subarray(pos,pos+48),endMarker)){pos+=48;break;}
    const key=keyAt(pos),count=view.getUint32(pos+36,true);
    const next=pos+48*(count+1);
    if(!count||count>65536||next>data.length||declared.has(key)||declared.size>=256)return null;
    declared.add(key);
    const obj=await env.CONTENT.get(base+key+".index");
    if(!obj||obj.size!==next-pos)return null;
    const index=new Uint8Array(await obj.arrayBuffer());
    // Streaming exports may mark a file-start chunk as globally eligible.
    if(view.getBigUint64(40,true)===200n){
      for(let j=0;j<count;j++){
        const flag=pos+48*(1+j)+43;
        if(data[flag]===128&&files.some(f=>f.terms[0].key===key&&f.terms[0].start===j))data[flag]=0;
      }
    }
    if(!exactBytes(index,data.subarray(pos,next)))return null;
    records.set(key,index);pos=next;
  }
  if(!validTables(view,pos,xorbAt,files,records))return null;
  const starts=new Map();
  let work=0;
  for(const f of files){
    for(const t of f.terms){
      if(!records.has(t.key)){
        // An omitted index requires a successful scoped global lookup.
        if(!enabled(env)||records.size>=256)return null;
        const obj=await env.CONTENT.get(base+t.key+".reuse");
        if(!obj||obj.size>48*65537)return null;
        records.set(t.key,new Uint8Array(await obj.arrayBuffer()));
      }
      const index=records.get(t.key);
      if(t.end*48+48>index.length || (work+=t.end-t.start)>262144)return null;
      const hashes=new Uint8Array((t.end-t.start)*32);
      let len=0;
      const v=new DataView(index.buffer,index.byteOffset,index.length);
      for(let k=t.start;k<t.end;k++){
        const at=(k+1)*48;
        hashes.set(index.subarray(at,at+32),(k-t.start)*32);
        len+=v.getUint32(at+36,true);
      }
      if(len!==t.len||!exactBytes(xop(hashes,6),t.verification))return null;
      if(!starts.has(t.key))starts.set(t.key,new Set());
      if(t===f.terms[0])starts.get(t.key).add(t.start);
    }
  }
  if([...declared].some(key=>!starts.has(key)))return null;
  return {declared,records,starts};
}

// Discovery is global across sessions of a dedicated repository, never across
// authorization domains. A chunk lookup reveals only the containing xorb.
async function promote(env,session,validated,header){
  if(!enabled(env))return;
  const base=domain(env);
  for(const key of validated.declared){
    const index=validated.records.get(key);
    const obj=await env.CONTENT.get("xet-staging/"+session+"/"+key);
    if(!obj)throw Error("expired xorb");
    await pool(env).put(base+key,await obj.arrayBuffer());
    const footerAt=144+index.length,bytes=new Uint8Array(footerAt+200);
    bytes.set(header);bytes.set(endMarker,48);bytes.set(index,96);bytes.set(endMarker,footerAt-48);
    const v=new DataView(bytes.buffer);
    v.setBigUint64(40,200n,true);
    const fields=[1,48,96,footerAt,0,footerAt,0,footerAt,0,0,0,0,0,0,0xffffffffffffffffn,0,0,0,0,0,0,0,0,v.getUint32(136,true),footerAt];
    fields.forEach((n,i)=>v.setBigUint64(footerAt+i*8,BigInt(n),true));
    await pool(env).put(base+key+".shard",bytes);
    const selected=validated.starts.get(key);
    for(let pos=48;pos<index.length;pos+=48){
      if(selected.has(pos/48-1)||(index[pos+24]===0&&(index[pos+25]&3)===0)){
        const h=xhash(index.subarray(pos,pos+32));
        await pool(env).put(base+"lookup/"+h,key,{onlyIf:conditional("if-none-match","*")});
      }
    }
  }
}
async function lookupChunk(env,session,hash){
  if(!enabled(env))return bad(404);
  const base=domain(env),lookup=await pool(env).get(base+"lookup/"+hash);
  if(!lookup)return bad(404);
  const key=await lookup.text();
  if(!HASH.test(key))return bad(503);
  const meta=await pool(env).get(base+key),obj=await pool(env).get(base+key+".shard");
  if(!meta||!obj||obj.size>4*1024*1024)return bad(404);
  const bytes=new Uint8Array(await obj.arrayBuffer());
  const target="xet-staging/"+session+"/"+key;
  await env.CONTENT.put(target,await meta.arrayBuffer());
  await env.CONTENT.put(target+".reuse",bytes.subarray(96,bytes.length-248));
  return res(200,bytes,{"content-type":"application/octet-stream"});
}

async function stageShard(req,env,stub,session){
  const data=await limited(req,8*1024*1024);
  if(!data || data.length<144 ||
    hexBytes(data.subarray(0,32))!=="48465265706f4d6574614461746100556967456a7b815783a5bdd95ccdd14aa9")return bad(400);
  const view=new DataView(data.buffer,data.byteOffset,data.length);
  if(view.getBigUint64(32,true)!==2n||![0n,200n].includes(view.getBigUint64(40,true)))return bad(400);
  const word=at=>view.getUint32(at,true);
  let pos=48,total=0;
  const files=[];
  for(;;){
    if(pos+48>data.length)return bad(400);
    const hash=xhash(data.subarray(pos,pos+32));
    if(hash==="f".repeat(64)){if(!zero(data,pos+32,16))return bad(422);pos+=48;break;}
    const row=(pos-48)/48,count=word(pos+36);
    if(files.some(f=>f.hash===hash))return bad(422);
    if(files.length>=256 || !count || count>4096 || word(pos+32)!==0xc0000000 ||!zero(data,pos+40,8)||
       pos+96+96*count>data.length)return bad(400);
    pos+=48;
    const terms=[];
    let size=0;
    for(let j=0;j<count;j++,pos+=48){
      const key=xhash(data.subarray(pos,pos+32)),len=word(pos+36),start=word(pos+40),end=word(pos+44);
      if(word(pos+32)!==0||!len || start>=end || end>65536)return bad(400);
      terms.push({key,len,start,end});size+=len;
    }
    total+=size;
    if(total>MAX_ARTIFACT)return bad(413);
    for(const term of terms){
      if(!zero(data,pos+32,16))return bad(422);
      term.verification=data.subarray(pos,pos+32);pos+=48;
    }
    if(!zero(data,pos+32,16))return bad(422);
    files.push({row,hash,size,terms,oid:xhash(data.subarray(pos,pos+32))});
    pos+=48;
  }
  if(!files.length)return bad(400);
  const validated=await admitShard(env,session,data,pos,files);
  if(!validated)return bad(422);
  for(const f of files){
    const parts=unpack(env,session,f.terms);
    const stream=new ReadableStream({async pull(c){
      const {done,value}=await parts.next();
      if(done)c.close();else c.enqueue(value);
    }});
    if(!await ingest(env,stub,stream,f.size,f.oid,f.hash))return bad(422);
  }
  await promote(env,session,validated,data.subarray(0,48));
  return hubJSON({result:1,was_inserted:true});
}

async function reconstruct(env,oid,layout,exp,requested){
  const last=layout.groups.at(-1);
  if(!last)return bad(404);
  const selection=hubRange(requested,last.offset+last.size);
  if(!selection)return bad(416);
  const [from,to]=selection;
  let offset=0;
  const terms=[],xorbs={};
  for(const [i,g] of layout.groups.entries()){
    const range={start:0,end:g.sizes.length};
    if(g.offset>=to || g.offset+g.size<=from)continue;
    // Client ranges are file bytes, terms are half-open chunk intervals.
    // The signed URL still fetches the whole verified physical xorb.
    let start=0,lo=g.offset;
    while(lo+g.sizes[start]<=from)lo+=g.sizes[start++];
    let end=start,hi=lo;
    while(hi<to && end<g.sizes.length)hi+=g.sizes[end++];
    if(!terms.length)offset=from-lo;
    terms.push({hash:g.hash,unpacked_length:hi-lo,range:{start,end}});
    if(xorbs[g.hash])continue;
    const path="/xet-parts/"+oid+"/"+i+"/"+exp;
    xorbs[g.hash]=[{url:env.IOTADB_HUB_ORIGIN+path+"/"+await xsign(env,path),
      ranges:[{chunks:range,bytes:{start:0,end:g.size+8*g.sizes.length-1}}]}];
  }
  return hubJSON({offset_into_first_range:offset,terms,xorbs});
}
async function encodedPart(env,stub,req,match){
  const [,oid,index,expiry,mac]=match,path=match[0].slice(0,-65);
  if(Number(expiry)<=Date.now()/1000 || await xsign(env,path)!==mac)return bad(403);
  const g=(await stub.xetPlan(oid))?.groups[Number(index)];
  if(!g)return bad(404);
  const length=g.size+8*g.sizes.length;
  if(req.headers.get("range")!=="bytes=0-"+(length-1))return bad(416);
  const plan=await stub.hubLayout((await stub.artifact(oid)).version);
  const data=new Uint8Array(g.size);
  for(const p of plan.parts){
    const base=p.end-p.size;
    if(p.end<=g.offset||base>=g.offset+g.size)continue;
    const bytes=await hubChunk(env,p,false);
    data.set(bytes.subarray(Math.max(0,g.offset-base),Math.min(p.size,g.offset+g.size-base)),Math.max(0,base-g.offset));
  }
  const encoded=new Uint8Array(length);
  let src=0,dst=0;
  for(const n of g.sizes){
    for(const j of [1,5]){
      encoded[dst+j]=n;encoded[dst+j+1]=n>>>8;encoded[dst+j+2]=n>>>16;
    }
    encoded.set(data.subarray(src,src+n),dst+8);src+=n;dst+=n+8;
  }
  if(src!==data.length || dst!==length)return bad(503);
  return res(206,encoded,{"content-length":String(length),"content-range":"bytes 0-"+(length-1)+"/"+length});
}

async function xetRoute(req,env,stub,url){
  const path=url.pathname;
  if(!env.IOTADB_XET_KEY || env.IOTADB_XET_KEY.length<32 || url.search)return bad(404);
  const prefix="/"+env.IOTADB_XET_KIND+"/"+env.IOTADB_HUB_REPO;
  if(req.method==="POST" && (path.startsWith("/token/")||path.startsWith("/read/"))){
    if(!await authorized(req,env,env.IOTADB_XET_KEY))return bad(403);
    if(path==="/token"+prefix)return xgrant(env);
    if(!path.startsWith("/read"+prefix+"/"))return bad(404);
    const oid=path.slice(("/read"+prefix+"/").length);
    const plan=HASH.test(oid)&&await stub.xetPlan(oid);
    return plan?xgrant(env,oid,plan.hash):bad(404);
  }
  const part=/^\/xet-parts\/([a-f0-9]{64})\/(\d+)\/(\d+)\/([a-f0-9]{64})$/.exec(path);
  if(part && req.method==="GET")return encodedPart(env,stub,req,part);
  if(path.startsWith("/v1/xorb-grants/"))return bad(404);
  const grant=await xscope(env,req);
  if(!grant)return bad(403);
  const lookup=/^\/v1\/chunks\/default\/([a-f0-9]{64})$/.exec(path);
  if(lookup&&grant.scope==="write"&&req.method==="GET")return lookupChunk(env,grant.session,lookup[1]);
  if(grant.scope==="write"&&req.method==="POST"){
    const x=/^\/v1\/xorbs\/default\/([a-f0-9]{64})$/.exec(path);
    if(x)return stageXorb(req,env,grant.session,x[1]);
    if(path==="/v1/shards"||path==="/v2/shards"){
      const reply=await stageShard(req,env,stub,grant.session);
      if(!reply.ok||path==="/v1/shards")return reply;
      return res(200,'{"type":"result"}\n',{"content-type":"application/x-ndjson"});
    }
  }
  if(req.method==="GET" && grant.scope!=="write"){
    const plan=await stub.xetPlan(grant.scope);
    if(plan && path==="/v2/reconstructions/"+plan.hash)return reconstruct(env,grant.scope,plan,grant.exp,req.headers.get("range"));
  }
  return bad(404);
}

async function ingest(env,stub,stream,size,oid,expectedXet) {
  const xet=env.IOTADB_XET_KEY && size?recipe():null;
  const hashes=[];
  let total=0, used=0;
  const digest=new crypto.DigestStream("SHA-256");
  const writer=digest.getWriter();
  let block=new Uint8Array(Math.min(size,MAX_CHUNK));
  async function flush() {
    xet?.append(block,total===size);
    const hash=run(block,"chunk_digest");
    const obj=await env.CONTENT.put("chunks/"+hash,block,{onlyIf:conditional("if-none-match","*")});
    if (!obj) await readVerified(env,{hash,size:block.length},false);
    if (!await stub.noteChunk(hash,block.length)) throw Error("receipt mismatch");
    hashes.push(hash);
    used=0;
    block=new Uint8Array(Math.min(size-total,MAX_CHUNK));
  }
  if (stream) {
    const reader=stream.getReader();
    try {
      for (;;) {
        const {value,done}=await reader.read();
        if(done) break;
        if(value.length>size-total) {await reader.cancel();return false;}
        await writer.write(value);
        for(let at=0;at<value.length;){
          const n=Math.min(block.length-used,value.length-at);
          block.set(value.subarray(at,at+n),used);
          at+=n;used+=n;total+=n;
          if(used===block.length) await flush();
        }
      }
    } finally {reader.releaseLock();}
  }
  await writer.close();
  if(total!==size || used!==0 || hexBytes(await digest.digest)!==oid) return false;
  const layout=xet?.finish(size);
  if(expectedXet && expectedXet!==layout?.hash)return false;
  const version=run(enc.encode(hashes.map(h=>h+"\n").join("")),"chunk_digest");
  const line=enc.encode([version,"",size,hashes.join(","),""].join("\t")+"\n");
  const result=await stub.putManifest(version,line.buffer);
  if(![200,412].includes(result.status)) throw Error("manifest mismatch");
  return stub.recordArtifact(oid,version,size,layout);
}
async function saveBytes(env,stub,bytes) {
  const oid=await sha(bytes);
  if(!await ingest(env,stub,new Response(bytes).body,bytes.length,oid)) throw Error("identity mismatch");
  return oid;
}
async function transferURL(env,method,oid,size,expires=Math.floor(Date.now()/1000)+900) {
  const scope=await sha(enc.encode((env.IOTADB_HUB_KIND==="models"?"model:":"")+env.IOTADB_HUB_REPO));
  const path="/hub-lfs/"+scope+"/"+oid+"/"+size+"/"+expires;
  const key=await crypto.subtle.importKey("raw",enc.encode(env.IOTADB_LFS_KEY),{name:"HMAC",hash:"SHA-256"},false,["sign"]);
  return env.IOTADB_HUB_ORIGIN+path+"/"+hexBytes(await crypto.subtle.sign("HMAC",key,enc.encode(method+path)));
}
async function deliver(env,stub,request,file,headers) {
  const receipt=await stub.artifact(file.sha256);
  if(!receipt || receipt.size!==file.size) return bad(503);
  const plan=await stub.hubLayout(receipt.version);
  if(plan.total!==file.size) return bad(503);
  headers.etag='"'+file.sha256+'"';
  headers["accept-ranges"]="bytes";
  headers["content-type"]="application/octet-stream";
  if(request.headers.get("if-none-match")===headers.etag)return res(304,null,headers);
  const guard=request.headers.get("if-range");
  const range=guard && guard!==headers.etag?null:request.headers.get("range");
  const span=hubRange(range,file.size);
  if(!span)return res(416,null,{"content-range":"bytes */"+file.size});
  const [from,to]=span;
  headers["content-length"]=String(to-from);
  if(range)headers["content-range"]="bytes "+from+"-"+(to-1)+"/"+file.size;
  const status=range?206:200;
  if(request.method==="HEAD"||from===to)return res(status,null,headers);
  const parts=plan.parts.filter(p=>p.end>from && p.end-p.size<to);
  let i=0;
  return res(status,new ReadableStream({async pull(controller){
    const p=parts[i++],start=p.end-p.size;
    const bytes=await hubChunk(env,p,false);
    controller.enqueue(bytes.subarray(Math.max(0,from-start),Math.min(p.size,to-start)));
    if(i===parts.length)controller.close();
  }}),headers);
}
async function artifactHub(req,env,url) {
  const id=env.IOTADB_HUB_REPO,origin=env.IOTADB_HUB_ORIGIN;
  const secrets=[env.IOTADB_HUB_TOKEN,env.IOTADB_HUB_WRITER,env.IOTADB_LFS_KEY];
  if(typeof id!=="string" || id.split("/").length!==2 || !filePath(id) ||
     secrets.some(s=>typeof s!=="string"||s.length<32||s.length>256||s===env.IOTADB_OPERATOR_TOKEN) ||
     new Set(secrets).size!==3 || !/^https:\/\/[a-zA-Z0-9.-]+(:\d+)?$|^http:\/\/127\.0\.0\.1:\d+$/.test(origin))return bad(503);
  const kind=env.IOTADB_HUB_KIND??"datasets";
  if(!["models","datasets"].includes(kind))return bad(503);
  const stub=env.COORDINATOR.getByName((kind==="models"?"hub-models/":"hub/")+env.IOTADB_BUCKET+"/"+id);
  const path=url.pathname,method=req.method;
  if(env.IOTADB_XET_KEY){
    if(env.IOTADB_XET_KEY.length<32 || env.IOTADB_XET_KEY.length>256 ||
       secrets.includes(env.IOTADB_XET_KEY)||env.IOTADB_XET_KEY===env.IOTADB_OPERATOR_TOKEN ||
       !["models","datasets"].includes(env.IOTADB_XET_KIND))return bad(503);
    if(/^\/(token|read|v1|v2|xet-parts)\//.test(path))return xetRoute(req,env,stub,url);
  }
  const ticket=/^\/hub-lfs\/[a-f0-9]{64}\/([a-f0-9]{64})\/(\d+)\/(\d+)\/[a-f0-9]{64}$/.exec(path);
  if(ticket){
    const [,oid,n,t]=ticket,size=Number(n),expires=Number(t);
    if(url.search || size>MAX_ARTIFACT || expires<=Date.now()/1000 || !["PUT","GET"].includes(method) ||
        origin+path!==await transferURL(env,method,oid,size,expires)) return bad(403);
    if(method==="GET")return deliver(env,stub,req,{sha256:oid,size},{});
    return await ingest(env,stub,req.body,size,oid)?res(200):bad(422);
  }
  const writer=await authorized(req,env,env.IOTADB_HUB_WRITER);
  if(!writer && !await authorized(req,env,env.IOTADB_HUB_TOKEN))return bad(401);
  const api="/api/"+kind+"/"+id,base=(kind==="models"?"/":"/datasets/")+id;
  const batch=path===base+".git/info/lfs/objects/batch";
  const create=path==="/api/repos/create", commit=path===api+"/commit/main";
  let body;
  if(method==="POST"){
    if(!writer&&!batch)return bad(403);
    if(url.search)return bad(400);
    const raw=await limited(req,6000000);
    if(!raw)return bad(413);
    try {
      const text=dec.decode(raw);
      body=commit?text.split("\n").filter(Boolean).map(line=>JSON.parse(line)):JSON.parse(text);
    }catch{return bad(400);}
    if(create && (body?.type!==kind.slice(0,-1) || body.organization+"/"+body.name!==id ||
      body.private===false || body.visibility && body.visibility!=="private"))return bad(400);
  }else if(method!=="GET"&&method!=="HEAD")return bad(405);
  const file=path.startsWith(base+"/resolve/")?path.slice(base.length+9).split("/"):null;
  const tree=path.startsWith(api+"/tree/");
  const rev=file?file.shift():tree?path.slice(api.length+6):path.startsWith(api+"/revision/")?path.slice(api.length+10):"main";
  if(rev!=="main"&&!HASH.test(rev))return bad(404);
  const head=await stub.revision(rev);
  if(method==="POST"&&create&&head)return hubJSON({url:origin+base,error:"already exists"},409);
  if(!head&&!(method==="POST"&&create))return bad(404);
  const files=head?JSON.parse(dec.decode(await hfBytes(env,await stub.hubLayout(head.version),4000000,head.pin))).files:[];
  if(method==="POST"){
    if(batch){
      const upload=body?.operation==="upload";
      if(upload&&!writer)return bad(403);
      if((!upload&&body?.operation!=="download")||!Array.isArray(body.objects)||body.objects.length>256 ||
         body.ref && body.ref.name!=="main" || body.hash_algo && body.hash_algo!=="sha256" ||
         body.transfers && !body.transfers.includes("basic"))return bad(400);
      const objects=[];
      for(const item of body.objects){
        const {oid,size}=item??{};
        if(typeof oid!=="string"||!HASH.test(oid)||!Number.isSafeInteger(size)||size<0||size>MAX_ARTIFACT)return bad(400);
        const result={oid,size};
        if(!upload&&!files.some(f=>f.lfs&&f.sha256===oid&&f.size===size))result.error={code:404,message:"missing"};
        else if(!upload || (await stub.artifact(oid))?.size!==size)
          result.actions={[body.operation]:{href:await transferURL(env,upload?"PUT":"GET",oid,size),expires_in:900}};
        objects.push(result);
      }
      return hubJSON({transfer:"basic",objects});
    }
    if(path===api+"/preupload/main"){
      if(!Array.isArray(body?.files)||body.files.length>256||body.files.some(f=>!filePath(f?.path)||
         !Number.isSafeInteger(f.size)||f.size<0||f.size>MAX_ARTIFACT))return bad(400);
      return hubJSON({files:body.files.map(f=>({path:f.path,uploadMode:f.size>4000000?"lfs":"regular",shouldIgnore:false}))});
    }
    if(!create&&!commit)return bad(404);
    const next=new Map(files.map(f=>[f.path,f]));
    if(commit){
      const header=body.shift();
      if(header?.key!=="header" || typeof header.value?.summary!=="string" || body.length>256)return bad(400);
      const parent=header.value.parentCommit;
      if(parent!==undefined){
        if(typeof parent!=="string"||!/^([a-f0-9]{40}|[a-f0-9]{64})$/.test(parent))return bad(400);
        if(!head.pin.startsWith(parent))return bad(409);
      }
      for(const op of body){
        const v=op?.value,p=v?.path;
        if(!filePath(p))return bad(400);
        if(op.key==="file" && v.encoding==="base64" && typeof v.content==="string"){
          let data;
          try{data=Uint8Array.from(atob(v.content),c=>c.charCodeAt(0));}catch{return bad(400);}
          if(data.length>4000000)return bad(413);
          next.set(p,{path:p,sha256:await saveBytes(env,stub,data),size:data.length});
        }else if(op.key==="lfsFile"&&v.algo==="sha256"&&typeof v.oid==="string"&&HASH.test(v.oid)&&
          Number.isSafeInteger(v.size)&&(await stub.artifact(v.oid))?.size===v.size){
          next.set(p,{path:p,sha256:v.oid,size:v.size,lfs:true});
        }else if(op.key==="deletedFile"){
          if(!next.delete(p))return bad(400);
        }else if(op.key==="deletedFolder"){
          const before=next.size;
          for(const key of next.keys())if(key.startsWith(p+"/"))next.delete(key);
          if(next.size===before)return bad(400);
        }else return bad(400);
      }
    }
    const ordered=[...next.values()].sort((a,b)=>a.path<b.path?-1:a.path>b.path?1:0);
    const raw=enc.encode(JSON.stringify({version:1,files:ordered}));
    if(raw.length>4000000||ordered.length>10000)return bad(413);
    const pin=await saveBytes(env,stub,raw);
    if(!await stub.publishArtifact(head?.generation??0,pin,(await stub.artifact(pin)).version))return bad(409);
    return hubJSON(create?{url:origin+base}:{commitOid:pin,commitUrl:origin+base+"/commit/"+pin});
  }
  const headers={"x-repo-commit":head.pin};
  if(file){
    const f=files.find(f=>f.path===file.join("/"));
    if(!f)return bad(404);
    if(f.lfs)return res(302,null,{...headers,"x-linked-size":String(f.size),"x-linked-etag":'"'+f.sha256+'"',
      location:await transferURL(env,"GET",f.sha256,f.size)});
    return deliver(env,stub,req,f,headers);
  }
  if(tree && url.searchParams.get("recursive")?.toLowerCase()!=="true")return bad(400);
  if(!tree&&path!==api&&path!==api+"/revision/"+rev)return bad(404);
  const info=tree?files.map(f=>({path:f.path,size:f.size,type:"file",oid:f.sha256,
    lfs:f.lfs?{oid:f.sha256,size:f.size,pointerSize:0}:null})):
    {id,sha:head.pin,private:true,siblings:files.map(f=>({rfilename:f.path,size:f.size}))};
  return res(200,method==="HEAD"?null:JSON.stringify(info),{...headers,"content-type":"application/json"});
}

export default {async fetch(request,env){
  try{
    if(env.IOTADB_MODE!=="single-bucket-v1")return bad(503);
    if(!/^[a-z0-9][a-z0-9-]{2,62}$/.test(env.IOTADB_BUCKET))return bad(503);
    const url=new URL(request.url),key=splitPath(url.pathname,env.IOTADB_BUCKET);
    if(env.IOTADB_HUB==="artifact-v1")return await artifactHub(request,env,url);
    if(key===null && env.IOTADB_HUB==="read-v1"){
      if(!env.IOTADB_HUB_TOKEN || env.IOTADB_HUB_TOKEN===env.IOTADB_OPERATOR_TOKEN)return bad(503);
      if(!await authorized(request,env,env.IOTADB_HUB_TOKEN))return bad(401);
      return await hubRead(request,env,url);
    }
    if(!await authorized(request,env))return bad(401);
    if(key===null)return bad(404);
    const bucket=env.CONTENT;
    if(key===""){
      if(request.method==="PUT"&&!url.search)return res(200);
      if(request.method==="GET")return list(request,env);
      return bad(405);
    }
    const kind=keyKind(key);if(!kind)return bad(404);
    // Rebuild a new DO catalogue over a previously populated R2 bucket in
    // dependency order, with no upload or object rewrite. Only exact existing
    // content is admitted. The operator can walk LIST pages using this command.
    if(request.method==="POST"&&url.search==="?register=1"&&(kind==="chunk"||kind==="manifest")){
      if(await limited(request,0)===null)return bad(400);
      const max=kind==="chunk"?MAX_CHUNK:MAX_MANIFEST;
      const existing=await bucket.get(key);
      if(!existing||!existing.body)return bad(404);
      if(existing.size>max)return bad(413);
      const data=new Uint8Array(await existing.arrayBuffer()),stub=env.COORDINATOR.getByName(env.IOTADB_BUCKET);
      if(kind==="chunk"){
        if(run(data,"chunk_digest")!==key.slice(7)||!await stub.noteChunk(key.slice(7),data.length))return bad(422);
        return res(200,null,{"etag":existing.httpEtag});
      }
      const out=await stub.putManifest(key.slice(10),data.buffer,true);
      return res(out.status===412?200:out.status,null,out.etag?{"etag":out.etag}:{});
    }
    if(url.search)return bad(400);
    if(request.method==="HEAD"||request.method==="GET")return readObject(request,bucket,key,kind);
    if(request.method==="DELETE"&&kind==="probe"){await bucket.delete(key);return res(204);}
    if(request.method!=="PUT")return bad(405);
    if(kind!=="probe"&&!guardCondition(request,kind))return bad(428);
    const data=await limited(request,kind==="chunk"?MAX_CHUNK:kind==="manifest"?MAX_MANIFEST:kind==="ref"?64:1024);
    if(data===null)return bad(413);
    if(kind==="probe"){
      const headers=new Headers();
      for(const h of ["if-none-match","if-match"])if(request.headers.has(h))headers.set(h,request.headers.get(h));
      const o=await bucket.put(key,data,{onlyIf:headers});return o?res(200,null,{"etag":o.httpEtag}):bad(412);
    }
    const stub=env.COORDINATOR.getByName(env.IOTADB_BUCKET);
    if(kind==="chunk"){
      const h=key.slice(7);
      if(run(data,"chunk_digest")!==h)return bad(422);
      let o=await bucket.put(key,data,{onlyIf:conditional("if-none-match","*")}),status=200;
      if(!o){
        const existing=await bucket.get(key);
        if(!existing||!existing.body||existing.size!==data.length||run(new Uint8Array(await existing.arrayBuffer()),"chunk_digest")!==h)return bad(422);
        o=existing;status=412;
      }
      if(!await stub.noteChunk(h,data.length))return bad(422);
      return res(status,null,{"etag":o.httpEtag});
    }
    const out=kind==="manifest"?await stub.putManifest(key.slice(10),data.buffer):await stub.putRef(key.slice(5),readHash(data)||"",request.headers.get("if-none-match"),request.headers.get("if-match"));
    return res(out.status,null,out.etag?{"etag":out.etag}:{});
  }catch{return bad(503);}
}};

