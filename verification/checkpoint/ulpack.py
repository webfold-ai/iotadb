"""Symbolic word and rANS step laws for src/ulpack.rs. Run with z3-solver."""
from z3 import *
def law(label,conditions,claim,want=unsat):
    s=Solver();s.add(*conditions,Not(claim));s.set(timeout=30000)
    result=s.check();print(label,result,flush=True);assert result==want
for w in [16,32]:
    x,r=BitVecs('x r',w);h=1<<(w-1)
    key=lambda v:If(v<0,~v,v^h)
    inv=lambda v:If(v<0,v^h,~v)
    d=key(x)-key(r);z=(d<<1)^(d>>(w-1))
    unfold=lambda a:LShR(a,1)^-(a&1)
    law(str(w)+' modular',[],inv(key(r)+unfold(z))==x)
    law(str(w)+' bad sign',[],inv(key(r)+LShR(z,1))==x,sat)
    for k in range(1,w):
        q=LShR(z,k)|(z&1)
        law(str(w)+' shift '+str(k),[d&((1<<k)-1)==0],And(unfold(q)<<k==d,LShR(q,w-k)==0))
    for n in range(1,w+1):
        low=max(0,n-3);prefix=1<<(n-1)
        for j in range(max(0,n-3),n-1):prefix=prefix|(z&(1<<j))
        law(str(w)+' tail '+str(n),[LShR(z,n-1)==1],prefix|(z&((1<<low)-1))==z)
# Euclidean quotient and remainder of a renormalized state by its symbol frequency
q,t,start,f=Ints('q t start f')
a=[q>=0,t>=0,t<f,f>0,start>=0,start+f<=4096]
y=q*4096+t+start
law('rANS inverse',a,And(y%4096>=start,y%4096<start+f,y/4096==q,y%4096-start==t))
law('rANS bad start',a,y%4096==t,sat)
