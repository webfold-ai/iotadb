// Isolated benchmark only: bind BUCKET to a disposable R2 Standard bucket.
// Scheduled handler does one run, fenced by conditional create. No public API.
const enc = new TextEncoder();
const dec = new TextDecoder();
const bytes = v => enc.encode(JSON.stringify(v));
async function sha(v) {
  return Array.from(new Uint8Array(await crypto.subtle.digest("SHA-256", v)), b => b.toString(16).padStart(2, "0")).join("");
}
export async function bench(bucket) {
  const n = 512, session = "256", repeats = 8;
  const source = Array.from({length:n}, (_,i)=>String(i)).sort();
  const lines = source.map(id=>JSON.stringify({agent:{name:"synthetic"},schema_version:"ATIF-v1.7",session_id:id,steps:[{message:"x".repeat(160)}]})+"\n");
  const data = enc.encode(lines.join(""));
  const offset = enc.encode(lines.slice(0,source.indexOf(session)).join("")).length;
  const row = enc.encode(lines[source.indexOf(session)]);
  const target = await sha(row), dataHash = await sha(data);
  // Fixture independently pins the exact point entry and manifest; no claim
  // that a digest returned by R2 itself authenticates the bytes.
  const index = bytes({offset,length:row.length,digest:target,dataHash});
  const indexHash = await sha(index), manifest = bytes({indexHash,dataHash,size:data.length});
  const manifestHash = await sha(manifest);
  let puts = 0, gets = 0, transferred = 0;
  const put = async (k,v) => {await bucket.put(k,v); puts++;};
  const get = async (k,expected,range) => {
    const obj = await bucket.get(k,range?{range}:undefined); gets++;
    if(!obj?.body) throw Error("missing object");
    const value = new Uint8Array(await obj.arrayBuffer()); transferred += value.length;
    if(await sha(value)!==expected) throw Error("digest mismatch");
    return value;
  };
  await put("objects/"+dataHash,data);
  await put("objects/"+indexHash,index);
  await put("revisions/"+manifestHash,manifest);
  const setup={puts,bytes:data.length+index.length+manifest.length};
  const results=[];
  for(const mode of ["full","indexed-cold","indexed-warm","verified-full-reuse"]){
    gets=0; transferred=0; const start=Date.now();
    let pinned, entry, full;
    for(let i=0;i<repeats;i++){
      if(mode==="full" || mode==="verified-full-reuse"){
        if(!full || mode==="full") full=await get("objects/"+dataHash,dataHash);
        if(await sha(full.slice(offset,offset+row.length))!==target)throw Error("row mismatch");
      }else{
        if(!pinned || mode==="indexed-cold"){
          pinned=JSON.parse(dec.decode(await get("revisions/"+manifestHash,manifestHash)));
          entry=JSON.parse(dec.decode(await get("objects/"+pinned.indexHash,pinned.indexHash)));
        }
        const result=await get("objects/"+entry.dataHash,entry.digest,{offset:entry.offset,length:entry.length});
        if(result.length!==row.length || await sha(result)!==target)throw Error("row mismatch");
      }
    }
    results.push({mode,n,repeats,gets,bytes:transferred,elapsed_ms:Date.now()-start,correct:true});
  }
  // Negative control: valid range, independently pinned wrong digest.
  let rejected=false;
  try{await get("objects/"+dataHash,"0".repeat(64),{offset,length:row.length});}catch(e){rejected=String(e).includes("digest mismatch");}
  if(!rejected)throw Error("negative control accepted");
  return {setup,results,negative_control:rejected,data_bytes:data.length,row_bytes:row.length};
}
export default {
  async fetch(){return new Response(null,{status:404});},
  async scheduled(event,env){
    const lock=await env.BUCKET.put("lock","running",{onlyIf:new Headers({"If-None-Match":"*"})});
    if(!lock)return;
    let receipt;
    try{receipt=await bench(env.BUCKET);}catch(e){receipt={error:String(e)};}
    await env.BUCKET.put("receipt",JSON.stringify(receipt));
  }
};
