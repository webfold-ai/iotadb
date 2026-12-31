#!/usr/bin/env python3
"""Linux process-tree CPU, peak sampled aggregate RSS/PSS and wall time.
Run isolated workloads sequentially; sampled peaks are lower bounds.
Output of the child is inherited; JSON summary goes to stderr.
"""
import argparse,json,pathlib,resource,subprocess,sys,time
def process_map():
    result={}
    for entry in pathlib.Path("/proc").iterdir():
        if not entry.name.isdigit():continue
        try:
            tail=(entry/"stat").read_text().rsplit(")",1)[1].split()
            result.setdefault(int(tail[1]),set()).add(int(entry.name))
        except (OSError,IndexError,ValueError):pass
    return result
def sample(pid):
    pending=[pid];seen=set();rss=pss=0;count=0;parents=process_map()
    while pending:
        p=pending.pop()
        if p in seen:continue
        seen.add(p);pending.extend(parents.get(p,set())-seen)
        try:
            vals={l.split(":")[0]:int(l.split()[1]) for l in pathlib.Path(f"/proc/{p}/smaps_rollup").read_text().splitlines() if l.startswith(("Rss:","Pss:"))}
            rss+=vals["Rss"];pss+=vals["Pss"];count+=1
        except (OSError,KeyError,ValueError):pass
    return rss,pss,count,len(seen)
if __name__=="__main__":
    p=argparse.ArgumentParser(description=__doc__);p.add_argument("--interval-ms",type=int,default=50);p.add_argument("command",nargs=argparse.REMAINDER);a=p.parse_args()
    if not 10<=a.interval_ms<=1000 or not a.command:raise ValueError("sampling interval and command required")
    command=a.command[1:] if a.command[0]=="--" else a.command
    before=resource.getrusage(resource.RUSAGE_CHILDREN);start=time.monotonic();child=subprocess.Popen(command)
    rss=pss=count=samples=processes=0
    while child.poll() is None:
        r,s,c,n=sample(child.pid);rss=max(rss,r);pss=max(pss,s);count=max(count,c);processes=max(processes,n);samples+=1
        time.sleep(a.interval_ms/1000)
    after=resource.getrusage(resource.RUSAGE_CHILDREN)
    print(json.dumps(dict(exit_code=child.returncode,wall_ms=(time.monotonic()-start)*1000,cpu_user_s=after.ru_utime-before.ru_utime,cpu_system_s=after.ru_stime-before.ru_stime,peak_sampled_tree_rss_kib=rss,peak_sampled_tree_pss_kib=pss,peak_readable_processes=count,peak_discovered_processes=processes,samples=samples,interval_ms=a.interval_ms)),file=sys.stderr,flush=True)
    sys.exit(child.returncode)
