"""An engine that lies: broken frames, calls, answers. A good call between them has to be answered each time.
hostile.py <program> <its interface.json> <seconds> <seed>"""
import socket,struct,hashlib,base64,json,random,subprocess,sys,time,os,select
CLEAN=len(sys.argv)>5 # only text that is UTF-8, as from the real engine: then each answer has to be JSON
W,iface,secs,seed=sys.argv[1],json.load(open(sys.argv[2])),float(sys.argv[3]),int(sys.argv[4]); r=random.Random(seed)
L=socket.create_server(('127.0.0.1',0)); port=L.getsockname()[1]
def KILL(p):
    import signal
    try: os.killpg(p.pid,signal.SIGKILL)
    except OSError: pass
    p.wait(); time.sleep(.1)
def start(): return subprocess.Popen([W],env={**os.environ,'III_URL':f'ws://127.0.0.1:{port}','ASAN_OPTIONS':'detect_leaks=0:abort_on_error=0','UBSAN_OPTIONS':'print_stacktrace=1'},stdout=subprocess.DEVNULL,start_new_session=True,stderr=open(f'/tmp/host{seed}.err','w'))
class C:
    quiet=False
    def __init__(s):
        s.s,_=L.accept(); s.s.settimeout(20); b=b''
        while b'\r\n\r\n' not in b: b+=s.s.recv(4096)
        k=[l.split(b': ')[1] for l in b.split(b'\r\n') if l.lower().startswith(b'sec-websocket-key')][0]
        s.s.sendall(b'HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: '+base64.b64encode(hashlib.sha1(k+b'258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest())+b'\r\n\r\n'); s.b=b''
        s.send(json.dumps({"type":"workerregistered","worker_id":"00000000-0000-4000-8000-000000000001"}).encode())
    def frame(s,d,op=1,fin=1):
        n=len(d); h=bytes([fin<<7|op]); h+=bytes([n]) if n<126 else b'\x7e'+struct.pack('>H',n) if n<65536 else b'\x7f'+struct.pack('>Q',n); return h+d
    def send(s,d,op=1,fin=1): s.s.sendall(s.frame(d,op,fin))
    def read(s,want,t):
        end=time.time()+t
        while time.time()<end:
            while len(s.b)>=2:
                n=s.b[1]&127; o=2
                if n==126: n=struct.unpack('>H',s.b[2:4])[0] if len(s.b)>=4 else 1<<60; o=4
                elif n==127: n=struct.unpack('>Q',s.b[2:10])[0] if len(s.b)>=10 else 1<<60; o=10
                if len(s.b)<o+4+n: break
                m=s.b[o:o+4]; d=s.b[o+4:o+4+n]; s.b=s.b[o+4+n:]
                k=(m*(len(d)//4+1))[:len(d)]; d=(int.from_bytes(d,'big')^int.from_bytes(k,'big')).to_bytes(len(d),'big') if d else d
                if CLEAN:
                    try: json.loads(d.decode(),strict=False)
                    except Exception as e: print('SAYS',e,d[:300]); sys.exit(1)
                if want in d and b'invocationresult' in d: return True
                if b'"invokefunction"' in d and not s.quiet:
                    try: q=json.loads(d)
                    except Exception: continue
                    if q.get('invocation_id'):
                        x={"type":"invocationresult","invocation_id":q['invocation_id'],"function_id":q['function_id']}
                        x["error" if r.random()<.3 else "result"]=r.choice([val({}),{"sku":"tea","count":3,"price":1.5},{"code":"OutOfStock","message":"no","data":{"left":1}},[],5,"a",None])
                        s.send(mutate(json.dumps(x).encode()).decode('utf8','ignore').encode() if r.random()<.4 else json.dumps(x).encode())
            if select.select([s.s],[],[],.2)[0]:
                x=s.s.recv(1<<20)
                if not x: return False
                s.b+=x
        return None
def val(sc,d=0):
    if r.random()<.12: return r.choice([None,0,-1,1,2**63-1,-2**63,2**64,1e308,1.5,'','x','é\u0000😀','\ud800'.encode('utf8','surrogatepass').decode('utf8','replace'),[],{},[[]],True,'2026-02-30T25:61:00Z','9'*400,{'a':{'a':{}}}])
    t=sc.get('type') if isinstance(sc,dict) else None
    if isinstance(t,list): t=r.choice(t)
    if 'enum' in (sc or {}): return r.choice(sc['enum'])
    for k in('anyOf','oneOf'):
        if k in (sc or {}): return val(r.choice(sc[k]),d+1)
    if 'const' in (sc or {}): return sc['const']
    if t=='object' or 'properties' in (sc or {}): return {k:val(v,d+1) for k,v in sc.get('properties',{}).items() if r.random()<.95}
    if t=='array': return [val(sc.get('items') or {},d+1) for _ in range(r.choice([0,1,2,3,300 if d<2 else 2]))]
    if t=='integer': return r.choice([0,1,2,7,100,r.randint(-2**40,2**40)])
    if t=='number': return r.choice([0,1.5,-2,r.random()*1e9])
    if t=='boolean': return r.random()<.5
    return r.choice(['a','tea','12.5','2026-01-31','x'*r.choice([1,15,16,17,4000]),'é"\\\n'])
def mutate(b):
    b=bytearray(b)
    for _ in range(r.choice([0,0,1,1,2,4])):
        if not b: break
        i=r.randrange(len(b)); k=r.randrange(5)
        if k==0: b[i]=r.randrange(256)
        elif k==1: del b[i:i+r.randint(1,9)]
        elif k==2: b[i:i]=b[i:i+r.randint(1,40)]
        elif k==3: b[i:i]=r.choice([b'"',b'\\',b'\\u',b'\\ud800',b'{',b'[',b'}',b']',b',',b':',b'null',b'1e999',b'-',b'\0',b'\xff',b'['*2000])
        else: b=b[:i]
    return bytes(b)
GOOD=next((f['id'] for f in iface['functions'] if (f.get('request') or {}).get('required')),iface['functions'][0]['id']) # {} is refused at once, and that is an answer
p=start(); c=C(); fns=iface['functions']; n=0; end=time.time()+secs; bad=0; last=[]; again=0
while time.time()<end and bad<5:
    last=[]
    for _ in range(40):
        f=r.choice(fns); n+=1; iid='%08x-0000-4000-8000-%012x'%(r.getrandbits(32),n)
        m={"type":r.choice(["invokefunction"]*12+["invocationresult","observeresult","observeradded","ping","x"]),"invocation_id":r.choice([iid]*9+[None,'x']),"function_id":f['id'],"data":val(f.get('request') or {})}
        if r.random()<.2: m['metadata']=val({}) 
        d=json.dumps(m,ensure_ascii=r.random()<.5).encode('utf8','replace'); d=mutate(d)
        if CLEAN: d=d.decode('utf8','ignore').encode()
        last.append(d)
    try:
        for d in last:
            if r.random()<.1 and len(d)>3: k=r.randrange(1,len(d)); c.send(d[:k],1,0); c.send(d[k:],0,1)
            else: c.send(d)
        ok=b'%08x-ffff-4000-8000-000000000000'%n; c.send(json.dumps({"type":"invokefunction","invocation_id":ok.decode(),"function_id":GOOD,"data":{}}).encode()); a=c.read(ok,8)
    except OSError: a=False
    if a: continue
    time.sleep(.5)
    if p.poll() is not None or a is None:
        bad+=1; open(f'/tmp/host{seed}-{bad}.bin','wb').write(b'\n'.join(last)); print(n,'STOPPED' if p.poll() is not None else 'SILENT',p.poll(),open(f'/tmp/host{seed}.err').read()[:1500]); KILL(p); p.wait(); p=start(); c=C()
    else: again+=1; c=C()
print(n,'calls',bad,'bad',again,'connected again'); KILL(p)
