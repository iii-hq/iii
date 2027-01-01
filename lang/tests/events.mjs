// Who joins an event and leaves it, work that goes on by itself, and requests that can not be read, over the plain
// protocol: `III=.. node events.mjs <the built clock>`.
import { randomUUID } from 'node:crypto'; import { spawn } from 'node:child_process';
import { mkdtempSync, writeFileSync } from 'node:fs'; import { tmpdir } from 'node:os';
const port = 49700 + process.pid % 200, url = `ws://127.0.0.1:${port}`, env = { ...process.env, III_TELEMETRY_ENABLED: 'false' };
const at = mkdtempSync(tmpdir() + '/events-'); writeFileSync(at + '/config.yaml', `workers:\n  - name: iii-worker-manager\n    config:\n      port: ${port}\n      host: 127.0.0.1\n`);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms)); let bad = 0, count = 0;
const same = (what, a, b) => { count++; const ok = JSON.stringify(a) === JSON.stringify(b); if (!ok) bad++; console.log((ok ? 'ok     ' : 'FAILED ') + what + (ok ? '' : `: ${JSON.stringify(a)} and not ${JSON.stringify(b)}`)); };
async function connect(name) {
  const c = { got: [], states: [], waits: new Map() }; const ws = c.ws = new WebSocket(url);
  c.raw = (m) => ws.send(JSON.stringify(m));
  await new Promise((r, no) => { ws.onopen = r; ws.onerror = no; });
  ws.onmessage = (e) => { const m = JSON.parse(e.data);
    if (m.type === 'invocationresult') c.waits.get(m.invocation_id)?.(m);
    if (m.type === 'invokefunction' && m.function_id.startsWith(name)) c.got.push(m.data);
    if (m.type === 'observeresult') if (process.env.SHOW) console.log(e.data); if (m.type === 'observeresult' || m.type === 'observerstatechanged') c.states.push([m.id, m.state, (m.error ?? m.reason)?.code ?? null]); };
  c.call = (function_id, data) => new Promise((r) => { const invocation_id = randomUUID(); c.waits.set(invocation_id, (m) => r(m.error ? { code: m.error.code, details: m.error.details } : m.result)); c.raw({ type: 'invokefunction', invocation_id, function_id, data }); setTimeout(() => r('nothing'), 3000); });
  c.raw({ type: 'invokefunction', function_id: 'engine::workers::register', action: { type: 'void' }, data: { runtime: 'node', version: '0.29.0', name, features: ['observe.v1'] } });
  c.raw({ type: 'registerfunction', id: name + '::hear' }); await sleep(100);
  c.observe = async (id, expression) => { c.raw({ type: 'observe', id, source: { function_id: 'clock::on_tick', args: { expression } }, target: { function_id: name + '::hear' } }); await sleep(150); };
  return c;
}
const engine = spawn(process.env.III, ['--config', at + '/config.yaml'], { env, stdio: 'ignore' }); let worker;
const start = async () => { worker = spawn(process.argv[2], ['--url', url], { env: { ...env, III_URL: url }, stdio: ['ignore','ignore','inherit'] }); await sleep(500); };
try {
  let a; for (let i = 0; i < 100 && !a; i++) { await sleep(100); a = await connect('one').catch(() => null); }
  await start();
  const ids = [0, 1, 2].map(() => randomUUID());
  await a.observe(ids[0], 'x'); await a.observe(ids[1], 'y'); await a.observe(ids[2], 'never');
  same('two are there, and the third is told why not', a.states.filter((s) => s[1] !== 'pending').map((s) => [ids.indexOf(s[0]), s[1], s[2]]), [[0, 'active', null], [1, 'active', null], [2, 'error', 'no_such']]);
  same('the worker knows who observes', await a.call('clock::watched', {}), ['x', 'y']);
  await a.call('clock::tick', { expression: 'x' }); await a.call('clock::tick', { expression: 'never' }); await sleep(100);
  same('a tick reaches who asked for it', a.got.map((d) => d.output?.expression ?? d.expression), ['x']);
  a.raw({ type: 'unobserve', id: ids[0] }); await sleep(150);
  same('one leaves', await a.call('clock::watched', {}), ['y']);
  const b = await connect('two'); await b.observe(randomUUID(), 'z'); same('one of another worker', await a.call('clock::watched', {}), ['y', 'z']);
  b.ws.close(); await sleep(300); same('it leaves with its worker', await a.call('clock::watched', {}), ['y']);
  same('the hooks ran once each', await a.call('clock::said', {}), ['joins x', 'joins y', 'leaves x', 'joins z', 'leaves z']);
  same('null is not the same as nothing', [await a.call('clock::add', { a: 1, b: 2, note: null }), await a.call('clock::add', { a: 1, b: 2 }), await a.call('clock::add', { a: 1, b: 2, note: [1], _by: 'x' })], ['3 null', '3 absent', '3 [1]']);
  same('a request that is none', [await a.call('clock::add', { a: 'x', b: 2 }), await a.call('clock::add', { a: 1, b: 2, c: 3 })], [
    { code: 'invalid_request', details: { why: '`a`: a value of the type Int is needed, and this is "x"' } }, { code: 'invalid_request', details: { why: 'unknown field `c`, expected one of `a`, `b`, `note`' } }]);
  same('work goes on after the answer', [await a.call('clock::begin', { name: 'q' }), (await a.call('clock::said', {})).length, (await sleep(100), (await a.call('clock::said', {})).slice(5))], ['free', 5, [0, 1, 2].map((n) => `later q ${n} {"n":${n}}`)]);
  worker.kill('SIGKILL'); await sleep(200); await start();
  same('a worker that starts again hears who is there', await a.call('clock::watched', {}), ['y']);
} finally { worker?.kill('SIGKILL'); engine.kill('SIGKILL'); }
console.log(`${count - bad} of ${count}`); process.exit(bad ? 1 : 0);
