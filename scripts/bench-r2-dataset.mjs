// Disposable synthetic R2 benchmark, no production bucket or user data.
// Bind BENCH_TOKEN (secret) and BUCKET (fresh Standard R2 bucket).
const encoder = new TextEncoder();
async function hash(data) {
  return Array.from(new Uint8Array(await crypto.subtle.digest("SHA-256", data)), b => b.toString(16).padStart(2,"0")).join("");
}
function rows(n) {
  return Array.from({length:n},(_,i)=>JSON.stringify({agent:{name:"synthetic"},schema_version:"ATIF-v1.7",session_id:String(i),steps:[{message:"x".repeat(160)}]}));
}
export default {
  async fetch(req, env) {
    if (req.headers.get("Authorization") !== "Bearer "+env.BENCH_TOKEN) return new Response(null,{status:401});
    const u=new URL(req.url);
    const n=Number(u.searchParams.get("n")), run=u.searchParams.get("run"), mode=u.searchParams.get("mode"), phase=u.searchParams.get("phase");
    if (![100,512].includes(n)||!run||!/^[a-z0-9-]{1,32}$/.test(run)||!["per-file","sharded"].includes(mode)||!["write","read","point","cleanup"].includes(phase)) return new Response(null,{status:400});
    const prefix=run+"/"+n+"/"+mode+"/";
    const source=rows(n);
    const payloads=mode==="per-file" ? source.map(x=>encoder.encode(x)) : [encoder.encode(source.join("\n")+"\n")];
    const objects=[];
    for (let i=0;i<payloads.length;i++) objects.push({key:prefix+"objects/"+i,data:payloads[i],sha:await hash(payloads[i])});
    if(mode==="sharded"){
      const manifest=encoder.encode(JSON.stringify({version:1,files:[{path:"data/train-00000.jsonl",sha256:objects[0].sha,size:objects[0].data.length}]}));
      objects.push({key:prefix+"manifest",data:manifest,sha:await hash(manifest)});
      const alias=encoder.encode(objects[1].sha);
      objects.push({key:prefix+"main",data:alias,sha:await hash(alias)});
    }
    let puts=0,gets=0,deletes=0,bytes=0;
    const started=Date.now();
    if(phase==="write"){
      for(const o of objects){await env.BUCKET.put(o.key,o.data);puts++;bytes+=o.data.length;}
    }else if(phase==="cleanup"){
      await env.BUCKET.delete(objects.map(o=>o.key));deletes=objects.length;
    }else{
      const selected=phase==="read"?objects:(mode==="per-file"?[objects[Math.floor(n/2)]]:objects);
      for(const o of selected){const value=await env.BUCKET.get(o.key);gets++;if(!value) return Response.json({error:"missing",key:o.key},{status:500});const data=new Uint8Array(await value.arrayBuffer());bytes+=data.length;if(await hash(data)!==o.sha) return Response.json({error:"digest mismatch"},{status:500});}
    }
    return Response.json({n,mode,phase,puts,gets,deletes,bytes,elapsed_ms:Date.now()-started,correct:true});
  }
};
