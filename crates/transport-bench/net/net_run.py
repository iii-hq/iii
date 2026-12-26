import sys,json,subprocess,statistics as st
from net_iii import *
out=open('net.jsonl','a')
link=sys.argv[1]; secs=float(sys.argv[2]); rounds=int(sys.argv[3])
stacks={'base':stack(47400,{}),'batch':stack(47401,{'III_BENCH_SDK_BATCH':'64'})}
tests=[]
for t in sys.argv[4:]:
    p,c,mixed,lanes,variants=t.split(':')
    for v in variants.split('/'): tests.append((int(p),int(c),int(mixed),int(lanes),v))
for r in range(rounds):
    for (p,c,mixed,lanes,v) in tests:
        roles=stacks[v]
        q={'payload':p,'conc':c,'secs':secs}
        if mixed: q.update(mixed=mixed,lanes=lanes)
        roles[0].ask({**q,'secs':0.2})
        a=[x.ask({'usage':True}) for x in roles]; res=roles[0].ask(q); b=[x.ask({'usage':True}) for x in roles]
        cpu=sum(y[k]-x[k] for x,y in zip(a,b) for k in('user_us','sys_us'))/res['ops']
        res.update(link=link,payload=p,conc=c,mixed=mixed,lanes=lanes,variant=v,cpu=cpu); out.write(json.dumps(res)+'\n')
out.close()
import collections
g=collections.defaultdict(list)
for l in open('net.jsonl'):
    x=json.loads(l)
    if x['link']==link: g[tuple(x[k] for k in('payload','conc','mixed','lanes','variant'))].append(x)
print(link); print('bytes conc grande lanes variante | ops/s p50ms p99ms cpu_us grandes')
for k,rs in g.items():
    m=lambda f: st.median(x[f] for x in rs)
    print(*k,'|',f"{m('ops_s'):.0f} {m('p50_us')/1000:.2f} {m('p99_us')/1000:.2f} {m('cpu'):.0f}", m('big_calls') if k[2] else '')
for s in stacks.values():
    for x in s: x.close()
