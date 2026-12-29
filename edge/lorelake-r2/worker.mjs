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
async function authorized(request,env) {
  if(env.IOTADB_MODE!=="single-bucket-v1"||typeof env.IOTADB_OPERATOR_TOKEN!=="string"||env.IOTADB_OPERATOR_TOKEN.length<32||env.IOTADB_OPERATOR_TOKEN.length>256)return false;
  const supplied=request.headers.get("authorization");
  if(!supplied?.startsWith("Bearer ")||supplied.length>263)return false;
  // Fixed-length comparison via Web Crypto. No credential or private content is logged.
  const key=await crypto.subtle.importKey("raw",enc.encode(env.IOTADB_OPERATOR_TOKEN),{name:"HMAC",hash:"SHA-256"},false,["sign","verify"]);
  const tag=await crypto.subtle.sign("HMAC",key,enc.encode(env.IOTADB_OPERATOR_TOKEN));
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
    this.sql.exec("CREATE TABLE IF NOT EXISTS chunks(hash TEXT PRIMARY KEY,size INTEGER NOT NULL)");
    this.sql.exec("CREATE TABLE IF NOT EXISTS manifests(hash TEXT PRIMARY KEY,parents TEXT NOT NULL,etag TEXT NOT NULL)");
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

export default {async fetch(request,env){
  try{
    if(env.IOTADB_MODE!=="single-bucket-v1")return bad(503);
    if(!await authorized(request,env))return bad(401);
    if(!/^[a-z0-9][a-z0-9-]{2,62}$/.test(env.IOTADB_BUCKET))return bad(503);
    const url=new URL(request.url),key=splitPath(url.pathname,env.IOTADB_BUCKET);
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

