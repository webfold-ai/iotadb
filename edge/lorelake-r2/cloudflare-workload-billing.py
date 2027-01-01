#!/usr/bin/env python3
"""Attribute Cloudflare analytics to isolated workload windows, not invoices.
Use a dedicated script/bucket/namespace per workload OR disjoint UTC-minute
windows with no other activity. Do not apportion shared totals by bytes.
"""
import argparse
import datetime as dt
from decimal import Decimal
import json
import os
import urllib.request

A={"PutObject","CopyObject","CreateMultipartUpload","UploadPart","CompleteMultipartUpload","ListObjects","ListMultipartUploads","ListParts"}
B={"GetObject","HeadObject"}
FREE={"DeleteObject","DeleteObjects","AbortMultipartUpload"}
METRICS=("r2_class_a","r2_class_b","worker_requests","worker_cpu_us","do_requests","do_active_raw","sql_rows_read","sql_rows_written")

def utc_minute(s):
    x=dt.datetime.fromisoformat(s.replace("Z","+00:00"))
    if x.utcoffset()!=dt.timedelta(0) or x.second or x.microsecond:raise ValueError("UTC-minute aligned boundaries required")
    return x

def validate(runs):
    for i,r in enumerate(runs):
        a,b=utc_minute(r["start"]),utc_minute(r["end"])
        if b<=a or not r.get("exclusive_resources") or r.get("successful",0)<=0:raise ValueError("exclusive workload and positive successes required")
        for old in runs[:i]:
            overlapping=max(a,utc_minute(old["start"]))<min(b,utc_minute(old["end"]))
            if overlapping and any(r.get(k) and r.get(k)==old.get(k) for k in ("bucket","script","namespace")):
                raise ValueError("overlapping workload attribution")

def queries(account,run):
    def lit(s):return json.dumps(s)
    f=f'datetime_geq:{lit(run["start"])},datetime_lt:{lit(run["end"])}'
    selections=[]
    if run.get("bucket"):
        selections.append(f'r2OperationsAdaptiveGroups(limit:1000,filter:{{{f},bucketName:{lit(run["bucket"])}}}){{dimensions{{datetimeMinute actionType}} sum{{requests}}}}')
    if run.get("script"):
        selections.append(f'workersInvocationsAdaptive(limit:1000,filter:{{{f},scriptName:{lit(run["script"])}}}){{dimensions{{datetimeMinute}} sum{{requests subrequests errors cpuTimeUs}}}}')
    if run.get("namespace"):
        for name,fields in [("durableObjectsInvocationsAdaptiveGroups","requests"),("durableObjectsPeriodicGroups","activeTime cpuTime")]:
            selections.append(f'{name}(limit:1000,filter:{{{f},namespaceId:{lit(run["namespace"])}}}){{dimensions{{datetimeMinute}} sum{{{fields}}}}}')
    if not selections:raise ValueError("no billable resource selected")
    return 'query {viewer{accounts(filter:{accountTag:'+lit(account)+'}){'+ ' '.join(selections)+'}}}'

def collect(account,run,token):
    data=json.dumps({"query":queries(account,run)}).encode()
    req=urllib.request.Request("https://api.cloudflare.com/client/v4/graphql",data=data,headers={"Authorization":"Bearer "+token,"Content-Type":"application/json"})
    with urllib.request.urlopen(req,timeout=60) as f: response=json.load(f)
    if response.get("errors"):raise ValueError(response["errors"])
    rows=response["data"]["viewer"]["accounts"]
    if len(rows)!=1:raise ValueError("account result missing")
    if any(len(group)>=1000 for group in rows[0].values()):raise ValueError("possible analytics truncation; shorten window")
    return rows[0]

def attribute(run,rows,rates):
    def sums(key,field):
        group=rows.get(key)
        # Empty provider data can reflect reporting lag; do not claim zero.
        return sum(r["sum"][field] for r in group) if group else None
    actions={}
    for row in rows.get("r2OperationsAdaptiveGroups",[]):
        a=row["dimensions"]["actionType"];actions[a]=actions.get(a,0)+row["sum"]["requests"]
    unknown=set(actions)-A-B-FREE
    metrics=dict(r2_class_a=sum(actions.get(a,0) for a in A) if actions and not unknown else None,
                 r2_class_b=sum(actions.get(a,0) for a in B) if actions and not unknown else None,
                 worker_requests=sums("workersInvocationsAdaptive","requests"),
                 worker_cpu_us=sums("workersInvocationsAdaptive","cpuTimeUs"),
                 do_requests=sums("durableObjectsInvocationsAdaptiveGroups","requests"),
                 do_active_raw=sums("durableObjectsPeriodicGroups","activeTime"),
                 sql_rows_read=run.get("sql_rows_read"),sql_rows_written=run.get("sql_rows_written"))
    if any(v is not None and v<0 for v in metrics.values()):raise ValueError("negative meter")
    costs={k:str(Decimal(str(metrics[k]))*Decimal(str(rates[k]))) for k in METRICS if metrics[k] is not None and k in rates and k!="do_active_raw"}
    subtotal=sum((Decimal(v) for v in costs.values()),Decimal(0))
    return dict(workload=run["name"],successful=run["successful"],metrics=metrics,r2_actions=actions,
                unclassified_actions=sorted(unknown),marginal_components_usd=costs,
                priced_subtotal_usd=str(subtotal),priced_subtotal_per_million_successes_usd=str(subtotal*1_000_000/run["successful"]),
                unpriced_or_missing=[k for k in METRICS if k not in costs],invoice=False,raw_provider_rows=rows)

if __name__=="__main__":
    p=argparse.ArgumentParser(description=__doc__);p.add_argument("manifest");p.add_argument("--offline-rows");a=p.parse_args()
    with open(a.manifest) as f:manifest=json.load(f)
    runs=manifest["runs"];validate(runs)
    saved=None
    if a.offline_rows:
        with open(a.offline_rows) as f:saved=json.load(f)
    for run in runs:
        rows=saved[run["name"]] if saved is not None else collect(manifest["account"],run,os.environ["CLOUDFLARE_API_TOKEN"])
        print(json.dumps(attribute(run,rows,manifest.get("rates_usd_per_unit",{}))))
