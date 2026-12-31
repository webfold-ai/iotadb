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

export function gateway(kind, authorize) {
  if (!["models","datasets"].includes(kind)) throw Error("unknown Hub kind");
  return {async fetch(request,env) {
    try {
      const {method,headers} = request;
      if (!["GET","HEAD"].includes(method)) return fail(405);
      const auth = headers.get("authorization");
      if (!/^Bearer [!-~]+$/.test(auth || "")) return fail(401);
      if (!env.LORELAKE || !env.HUB_READER || env.HUB_READER.length<32) return fail(503);
      if (auth==="Bearer "+env.HUB_READER) return fail(403);
      const entries = JSON.parse(env.PUBLICATIONS);
      if (!Array.isArray(entries) || entries.length>12 ||
          new Set(entries.map(e=>e.id)).size!==entries.length ||
          entries.some(e=>!name.test(e.id)||!digest.test(e.sha))) return fail(503);
      const url = new URL(request.url);
      const api = "/api/"+kind;
      const prefix = kind==="datasets"?"/datasets/":"/";
      const check = entry=>authorize(env,entry,auth,AbortSignal.timeout(5000));
      if (url.pathname===api) {
        const query = (url.searchParams.get("search")||"").toLowerCase();
        const limit = Number(url.searchParams.get("limit")??12);
        if (!Number.isInteger(limit)||limit<0) return fail(400);
        const results = await Promise.all(entries.filter(e=>e.id.toLowerCase().includes(query))
          .map(async e=>await check(e)?{id:e.id,sha:e.sha,private:true}:null));
        return json(results.filter(Boolean).slice(0,limit),method);
      }
      const info = /^\/api\/(models|datasets)\/([^/]+\/[^/]+)(?:\/(revision|tree|refs)(?:\/([^/]+))?)?$/.exec(url.pathname);
      const file = /^\/(?:(datasets)\/)?([^/]+\/[^/]+)\/resolve\/([^/]+)\/(.+)$/.exec(url.pathname);
      if (!(info||file) || ((info||file)[1]||"models")!==kind) return fail(404);
      const entry = entries.find(e=>e.id===(info||file)[2]);
      if (!entry) return fail(404);
      const {id,sha} = entry;
      const action = info?.[3];
      const rev = info?info[4]:file[3];
      if (rev && rev!=="main" && rev!==sha) return fail(404);
      if ((action==="refs" && rev) || (action && action!=="refs" && !rev)) return fail(404);
      if (file && file[4].split("/").some(s=>!s||s==="."||s===".."||!/^[-a-zA-Z0-9_.]+$/.test(s))) return fail(400);
      if (!await check(entry)) return fail(404);
      if (action==="refs") return json({branches:[{name:"main",ref:"refs/heads/main",targetCommit:sha}],tags:[],converts:[]},method);
      const path = file ? prefix+id+"/resolve/"+sha+"/"+file[4]
        : api+"/"+id+(action==="tree"?"/tree/"+sha+"?recursive=true":"/revision/"+sha);
      if (action==="tree" && url.searchParams.get("recursive")?.toLowerCase()!=="true") return fail(400);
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
