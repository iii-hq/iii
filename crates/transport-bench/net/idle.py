import sys,time,statistics as st
from net_iii import *
c,e,w=stack(47410,{})
c.ask({'payload':1000000,'conc':1,'secs':0.5}); r=[]
for _ in range(6):
    time.sleep(1.5); r.append(c.ask({'payload':1000000,'conc':1,'secs':0.01})['mean_us']/1000)
print(sys.argv[1],'1 MB depois de 1,5 s parado, ms:',[round(x) for x in r],'mediana',round(st.median(r)))
