// A deployment owns its publication map. Never pass through a client URL or token.
const digest = /^[a-f0-9]{64}$/;
const name = /^[a-zA-Z0-9_][a-zA-Z0-9_.-]*\/[a-zA-Z0-9_][a-zA-Z0-9_.-]*$/;
const policy = {"cache-control":"private, no-store", "vary":"Authorization"};
function fail(status) {
  return new Response(null,{status,headers:policy});
}
function json(data, method) {
  return new Response(method==="HEAD"?null:JSON.stringify(data),
    {headers:{...policy,"content-type":"application/json"}});
}

async function tokenHash(auth) {
  const bytes = new TextEncoder().encode(auth.slice(7));
  const hash = await crypto.subtle.digest("SHA-256",bytes);
  return Array.from(new Uint8Array(hash),b=>b.toString(16).padStart(2,"0")).join("");
}

// Native repositories are opt-in, separate from immutable edge publications.
// Bind each product/tenant to a distinct native lake. Never share a backing ID.
async function native(request,env,entry,auth,path,body,download=false,kind) {
  const grant = JSON.parse(env.NATIVE_GRANTS)[entry.id];
  const write = request.method==="POST";
  const key = write && !download ? grant?.writers?.[await tokenHash(auth)] : grant?.reader;
  if (!key || typeof key!=="string") return fail(403);
  const headers = new Headers({authorization:"Bearer "+key});
  for (const h of ["content-type","range","if-range","if-none-match"]) {
    if (request.headers.has(h)) headers.set(h,request.headers.get(h));
  }
  const result = await env.NATIVE_HUB.fetch("https://native.internal"+path,{
    method:request.method,redirect:"manual",headers,body:write?body:null
  });
  const out = new Headers(policy);
  for (const h of ["content-type","content-length","content-range","accept-ranges","etag",
      "x-repo-commit","x-linked-size","x-linked-etag"]) {
    if (result.headers.has(h)) out.set(h,result.headers.get(h));
  }
  if (result.status===302 && !write) {
    const url = new URL(result.headers.get("location"));
    if (url.origin!==env.BLOB_ORIGIN || url.username || url.password || url.search || url.hash ||
        !/^\/hub-lfs\/[a-f0-9]{64}\/[a-f0-9]{64}\/\d+\/\d+\/[a-f0-9]{64}$/.test(url.pathname)) return fail(502);
    out.set("location",url.href);
  } else if (result.status>=300 && result.status<400 && result.status!==304) return fail(502);
  if (write && result.ok && (path==="/api/repos/create" || path.endsWith("/commit/main"))) {
    const data=await result.json();
    const base=new URL(request.url).origin+(kind==="models"?"/":"/datasets/")+entry.id;
    if (path==="/api/repos/create") data.url=base;
    else data.commitUrl=base+"/commit/"+data.commitOid;
    return json(data,request.method);
  }
  if (path.endsWith("/info/lfs/objects/batch") && result.ok) {
    const envelope=await result.json();
    for (const obj of envelope.objects) {
      for (const action of Object.values(obj.actions||{})) {
        const u=new URL(action.href);
        if (u.origin!==env.BLOB_ORIGIN || u.username || u.password || u.search || u.hash ||
            !/^\/hub-lfs\/[a-f0-9]{64}\/[a-f0-9]{64}\/\d+\/\d+\/[a-f0-9]{64}$/.test(u.pathname)) return fail(502);
      }
    }
    out.delete("content-length");
    out.set("content-type","application/vnd.git-lfs+json");
    return new Response(JSON.stringify(envelope),{headers:out});
  }
  return new Response(request.method==="HEAD"?null:result.body,{status:result.status,headers:out});
}

async function publish(request,env,kind,entries,check,auth,url) {
  if (!env.NATIVE_HUB || url.search) return fail(405);
  const api = /^\/api\/(models|datasets)\/([^/]+\/[^/]+)\/(preupload|commit)\/main$/.exec(url.pathname);
  const batch = /^\/(?:(datasets)\/)?([^/]+\/[^/]+)\.git\/info\/lfs\/objects\/batch$/.exec(url.pathname);
  let id,path,body=request.body;
  if (url.pathname==="/api/validate-yaml") {
    // This stateless preflight has no repo id. Publishing still checks the target.
    if (!Number(request.headers.get("content-length")) || Number(request.headers.get("content-length"))>4194304)
      return Response.json({errors:[{message:"Card exceeds preflight limit"}]},{status:413,headers:policy});
    let card;
    try { card=await request.json(); } catch { card=null; }
    if (card?.repoType!==kind.slice(0,-1) || typeof card.content!=="string")
      return Response.json({errors:[{message:"Invalid card"}]},{status:400,headers:policy});
    const lines=card.content.split(/\r?\n/);
    if (lines[0]!=="---") return json({warnings:[]},request.method);
    if (!lines.slice(1).includes("---"))
      return Response.json({errors:[{message:"Unclosed YAML front matter"}]},{status:400,headers:policy});
    return json({warnings:[{message:"Only front matter boundaries checked. YAML schema validation unavailable."}]},request.method);
  }
  if (url.pathname==="/api/repos/create") {
    const size=Number(request.headers.get("content-length"));
    if (!size || size>8192) return fail(413);
    let spec;
    try { spec=await request.json(); } catch { return fail(400); }
    if (!spec || (spec.type??"model")!==kind.slice(0,-1) || !name.test(spec.organization+"/"+spec.name)
        || spec.private===false || (spec.visibility && spec.visibility!=="private")) return fail(400);
    id=spec.organization+"/"+spec.name;
    path=url.pathname;
    body=JSON.stringify({type:"dataset",name:spec.name,organization:spec.organization,private:true});
  } else {
    if (!(api||batch) || ((api||batch)[1]||"models")!==kind) return fail(405);
    id=(api||batch)[2];
    path=api?"/api/datasets/"+id+"/"+api[3]+"/main":"/datasets/"+id+".git/info/lfs/objects/batch";
  }
  const entry=entries.find(e=>e.id===id);
  if (entry?.native!==true || entry.upstream) return fail(404);
  // A new model namespace is explicit; existing dataset-backed models remain unchanged.
  if (entry.nativeKind==="model") {
    if (path==="/api/repos/create") body=JSON.stringify({...JSON.parse(body),type:"model"});
    else path=api?"/api/models/"+id+"/"+api[3]+"/main":"/"+id+".git/info/lfs/objects/batch";
  }
  let download=false;
  if (batch) {
    const size=Number(request.headers.get("content-length"));
    if (!size || size>262144) return fail(413);
    let payload;
    try { payload=await request.json(); } catch { return fail(400); }
    if (!["upload","download"].includes(payload?.operation)) return fail(400);
    if (payload.ref?.name==="refs/heads/main") payload.ref.name="main";
    download=payload.operation==="download";
    body=JSON.stringify(payload);
  }
  if (!await check(entry,!download)) return fail(404);
  return native(request,env,entry,auth,path,body,download,kind);
}

// The configured Git service owns Git refs and pack negotiation. It must
// enforce repository/ref policy itself. Never forward product credentials.
async function smartGit(request,env,url,kind,entries,auth,check,match){
  const [,dataset,id,action]=match;
  if(!env.GIT_TRANSPORT || !env.GIT_GRANTS || (dataset?"datasets":"models")!==kind)return fail(404);
  const discover=action==="info/refs",service=discover?url.searchParams.get("service"):action;
  if(!["git-upload-pack","git-receive-pack"].includes(service) ||
     (discover ? request.method!=="GET"||url.search!=="?service="+service :
       request.method!=="POST"||url.search||request.headers.get("content-type")!=="application/x-"+service+"-request"))
    return fail(400);
  const entry=entries.find(e=>e.id===id),write=service==="git-receive-pack";
  if(!entry?.native||entry.upstream)return fail(404);
  const hash=await tokenHash(auth);
  const grant=JSON.parse(env.GIT_GRANTS)[id];
  const key=write?grant?.writers?.[hash]:grant?.reader;
  if(!key || typeof key!=="string" ||
     (write && !JSON.parse(env.NATIVE_GRANTS)[id]?.writers?.[hash]) || !await check(entry,write))
    return fail(404);
  const headers=new Headers({authorization:"Bearer "+key});
  if(!discover)headers.set("content-type","application/x-"+service+"-request");
  const protocol=request.headers.get("git-protocol");
  if(protocol && /^version=[012]$/.test(protocol))headers.set("git-protocol",protocol);
  const path=(dataset?"/datasets/":"/")+id+".git/"+action+url.search;
  const reply=await env.GIT_TRANSPORT.fetch("https://git.internal"+path,{
    method:request.method,body:discover?null:request.body,headers,redirect:"manual"
  });
  const mime="application/x-"+service+(discover?"-advertisement":"-result");
  if(reply.status!==200 || reply.headers.get("content-type")!==mime)return fail(502);
  return new Response(reply.body,{headers:{...policy,"content-type":mime}});
}

export function gateway(kind, authorize) {
  if (!["models","datasets"].includes(kind)) throw Error("unknown Hub kind");
  return {async fetch(request,env) {
    try {
      const {method,headers} = request;
      if (!["GET","HEAD","POST"].includes(method)) return fail(405);
      const auth = headers.get("authorization");
      if (!/^Bearer [!-~]+$/.test(auth || "")) return fail(401);

      if (env.HUB_READER && auth==="Bearer "+env.HUB_READER) return fail(403);
      const entries = JSON.parse(env.PUBLICATIONS);
      if (!Array.isArray(entries) || entries.length>10000 ||
          new Set(entries.map(e=>e.id)).size!==entries.length ||
          entries.some(e=>!name.test(e.id)||(e.native===true ? e.sha!==undefined : !digest.test(e.sha)) ||
            (e.nativeKind!==undefined && (e.nativeKind!=="model" || kind!=="models" || e.native!==true || e.upstream)))) return fail(503);
      const url = new URL(request.url);
      const api = "/api/"+kind;
      const prefix = kind==="datasets"?"/datasets/":"/";
      const check = (entry,write=false)=>authorize(env,entry,auth,AbortSignal.timeout(5000),write);
      const git=/^\/(?:(datasets)\/)?([^/]+\/[^/]+?)(?:\.git)?\/(info\/refs|git-upload-pack|git-receive-pack)$/.exec(url.pathname);
      if(git)return await smartGit(request,env,url,kind,entries,auth,check,git);
      if (method==="POST") return publish(request,env,kind,entries,check,auth,url).catch(()=>fail(503));
      if (url.pathname===api) {
        const query = (url.searchParams.get("search")||"").toLowerCase();
        const limit = Number(url.searchParams.get("limit")??12);
        const offset = Number(url.searchParams.get("cursor")??0);
        if (![limit,offset].every(n=>Number.isSafeInteger(n)&&n>=0)) return fail(400);
        const matches=entries.filter(e=>e.id.toLowerCase().includes(query));
        const page=matches.slice(offset,offset+12);
        const results = await Promise.all(page.map(async e=>await check(e)?
          {id:e.id,sha:e.sha,private:true}:null));
        const visible=results.filter(Boolean).slice(0,limit);
        const response=json(visible,method);
        if (offset+12<matches.length && (!url.searchParams.has("limit") || visible.length<limit)) {
          url.searchParams.set("cursor",String(offset+12));
          if (url.searchParams.has("limit")) url.searchParams.set("limit",String(limit-visible.length));
          response.headers.set("link",'<'+url.href+'>; rel="next"');
        }
        return response;
      }
      const issue=/^\/api\/(models|datasets)\/([^/]+\/[^/]+)\/xet-write-token\/main$/.exec(url.pathname);
      if (issue && issue[1]===kind && method==="GET" && !url.search && env.XET_ISSUER) {
        const entry=entries.find(e=>e.id===issue[2]);
        if (entry?.native!==true || (entry.nativeKind??"dataset")!==(env.XET_NATIVE_KIND??"dataset") || entry.upstream || !env.XET_KEY || env.XET_KEY.length<32 ||
            !JSON.parse(env.NATIVE_GRANTS)[entry.id]?.writers?.[await tokenHash(auth)] ||
            !await authorize(env,entry,auth,AbortSignal.timeout(5000),true)) return fail(404);
        const ticket=await env.XET_ISSUER.fetch("https://issuer.internal/token/"+kind+"/"+entry.id,
          {method:"POST",headers:{authorization:"Bearer "+env.XET_KEY},redirect:"manual"});
        if (!ticket.ok) return fail(502);
        const grant=await ticket.json();
        if (!env.XET_ORIGIN || grant.casUrl!==env.XET_ORIGIN) return fail(502);
        return json(grant,method);
      }
      const info = /^\/api\/(models|datasets)\/([^/]+\/[^/]+)(?:\/(revision|tree|refs)(?:\/([^/]+))?)?$/.exec(url.pathname);
      const file = /^\/(?:(datasets)\/)?([^/]+\/[^/]+)\/resolve\/([^/]+)\/(.+)$/.exec(url.pathname);
      if (!(info||file) || ((info||file)[1]||"models")!==kind) return fail(404);
      const entry = entries.find(e=>e.id===(info||file)[2]);
      if (!entry) return fail(404);
      const {id,sha} = entry;
      const action = info?.[3];
      const rev = info?info[4]:file[3];
      if (rev && rev!=="main" && (entry.native===true ? !digest.test(rev) : rev!==sha)) return fail(404);
      if ((action==="refs" && rev) || (action && action!=="refs" && !rev)) return fail(404);
      if (file && file[4].split("/").some(s=>!s||s==="."||s===".."||!/^[-a-zA-Z0-9_.]+$/.test(s))) return fail(400);
      if (!await check(entry)) return fail(404);
      if (action==="tree" && url.searchParams.get("recursive")?.toLowerCase()!=="true") return fail(400);
      if (entry.native===true) {
        let version=rev||"main";
        if(entry.upstream) {
          // The private importer owns the allowlist, source and scoped destination key.
          if(!/^[a-f0-9]{40}$/.test(entry.upstream) || !env.MIRROR_KEY || env.MIRROR_KEY.length<32) return fail(503);
          const receipt=await env.MIRROR.fetch("https://mirror.internal/ensure/"+kind+"/"+id+"/"+entry.upstream,
            {method:"POST",headers:{authorization:"Bearer "+env.MIRROR_KEY},redirect:"manual"});
          if(receipt.status!==200) return fail(502);
          const pinned=await receipt.text();
          if(!digest.test(pinned)) return fail(502);
          if(version!=="main" && version!==pinned) return fail(404);
          version=pinned;
        }
        const nativeModel=entry.nativeKind==="model";
        const route=file?(nativeModel?"/":"/datasets/")+id+"/resolve/"+version+"/"+file[4]:
          "/api/"+(nativeModel?"models":"datasets")+"/"+id+(action==="tree"?"/tree/"+version+"?recursive=true":"/revision/"+version);
        const refresh=file && method==="GET" && url.search==="?xet=read";
        const probe=refresh?new Request(request.url,{method:"HEAD"}):request;
        const response=await native(probe,env,entry,auth,route);
        if (file && (method==="HEAD" || refresh) && response.status===302 && env.XET_ISSUER &&
            env.XET_KEY?.length>=32 && env.XET_ORIGIN && !entry.upstream && (entry.nativeKind??"dataset")===(env.XET_NATIVE_KIND??"dataset")) {
          const oid=response.headers.get("x-linked-etag")?.replaceAll('"',"");
          const pin=response.headers.get("x-repo-commit");
          if (!digest.test(oid) || !digest.test(pin)) return fail(502);
          const ticket=await env.XET_ISSUER.fetch("https://issuer.internal/read/"+kind+"/"+id+"/"+oid,
            {method:"POST",headers:{authorization:"Bearer "+env.XET_KEY},redirect:"manual"});
          if (ticket.ok) {
            const grant=await ticket.json();
            if (grant.casUrl!==env.XET_ORIGIN || !digest.test(grant.hash)) return fail(502);
            if (refresh) return json(grant,method);
            response.headers.set("x-xet-hash",grant.hash);
            response.headers.set("x-xet-refresh-route",url.origin+prefix+id+"/resolve/"+pin+"/"+file[4]+"?xet=read");
          }
        }
        if (refresh) return fail(404);
        if (action!=="refs" || !response.ok || method==="HEAD") return response;
        const head=(await response.json()).sha;
        return json({branches:[{name:"main",ref:"refs/heads/main",targetCommit:head}],tags:[],converts:[]},method);
      }
      if (!env.LORELAKE || !env.HUB_READER || env.HUB_READER.length<32) return fail(503);
      if (action==="refs") return json({branches:[{name:"main",ref:"refs/heads/main",targetCommit:sha}],tags:[],converts:[]},method);
      const path = file ? prefix+id+"/resolve/"+sha+"/"+file[4]
        : api+"/"+id+(action==="tree"?"/tree/"+sha+"?recursive=true":"/revision/"+sha);
      const outgoing = new Headers({authorization:"Bearer "+env.HUB_READER});
      for (const h of ["range","if-range","if-none-match"]) {
        if (file && headers.has(h)) outgoing.set(h,headers.get(h));
      }
      const result = await env.LORELAKE.fetch("https://lake.internal"+path,
        {method,headers:outgoing,redirect:"manual"});
      const {status} = result;
      if (![200,206,304,416].includes(status) ||
          (status!==416 && result.headers.get("x-repo-commit")!==sha)) {
        await result.body?.cancel();
        return fail(status===404?404:502);
      }
      const output = new Headers(policy);
      for (const h of ["content-type","content-length","content-range","accept-ranges","etag","x-repo-commit"]) {
        if (result.headers.has(h)) output.set(h,result.headers.get(h));
      }
      return new Response(method==="HEAD"||status===304||status===416?null:result.body,{status,headers:output});
    } catch {
      return fail(503);
    }
  }};
}
