# engine em tb-a; worker e caller em tb-b
import json,subprocess,sys,time
B='/b/transport-bench'
class Role:
    def __init__(s,c,args,env={}):
        e=sum((['-e',f'{k}={v}'] for k,v in env.items()),[])
        s.p=subprocess.Popen(['docker','exec','-i',*e,c,B,*args],stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.DEVNULL,text=True)
    def read(s):
        while True:
            l=s.p.stdout.readline()
            if not l: raise SystemExit('um papel saiu')
            try: return json.loads(l)
            except ValueError: pass
    def ask(s,r):
        s.p.stdin.write(json.dumps(r)+'\n'); s.p.stdin.flush(); return s.read()
    def close(s):
        s.p.stdin.close(); s.p.wait(5)
def stack(port,env):
    e=Role('tb-a',['engine','--host','0.0.0.0','--port',str(port)],env); time.sleep(1)
    w=Role('tb-b',['worker','--url',f'ws://tb-a:{port}'],env)
    c=Role('tb-b',['caller','--url',f'ws://tb-a:{port}'],env); c.read()
    return c,e,w
