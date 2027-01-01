#!/usr/bin/env python3
"""iii against Kova, Blood and C: nine programs, run time, memory and compile time.

  IIIC=... KOVA=... BLOOD=... ./run.py [rounds]

With 0 rounds only the compile times. A compiler that is not given is left out. All programs are built for plain x86-64 or the
default arm64, run on one core, and take turns; all outputs of one program must be equal. C is built with the flags that the
release build of iii uses. A small program starts each one and measures it, so its memory is its own and not that of Python.
"""
import hashlib, os, platform, re, resource, shutil, statistics, subprocess, sys, tempfile, time
here = os.path.dirname(os.path.abspath(__file__)); rounds = int(sys.argv[1]) if len(sys.argv) > 1 else 5
programs = 'sort map lru trees sieve raytrace nbody spectralnorm mandelbrot'.split()
NUMBERS = 'raytrace nbody spectralnorm mandelbrot'.split()
tool = {k: os.path.abspath(shutil.which(os.environ[v]) or os.environ[v]) for k, v in (('kova', 'KOVA'), ('blood', 'BLOOD'), ('iii', 'IIIC')) if os.environ.get(v)}
if 'iii' not in tool: sys.exit('IIIC must name the iii compiler')
x86 = platform.machine() == 'x86_64'; env = {**os.environ, **({'III_CPU': 'x86-64', 'BLOOD_CPU': 'generic'} if x86 else {}), 'BLOOD_CC': 'clang'}
CFLAGS = ['-std=gnu11', '-O3', '-fno-math-errno', '-fno-trapping-math']
work = tempfile.mkdtemp(prefix='against-'); shutil.copytree(here, work, dirs_exist_ok=True); bins = work + '/bin'; os.mkdir(bins)
langs = [l for l in ('kova', 'blood', 'iii') if l in tool] + ['c']
STEPS = {'iii': {'check': ['check', '.'], 'dev': ['build', '--dev', '.'], 'release': ['build', '.']},
         'kova': {'check': ['check'], 'dev': ['build'], 'release': ['build', '--release']},
         'blood': {'check': ['check', 'main.blood'], 'dev': ['build', '--dev', 'main.blood'], 'release': ['build', '--release', 'main.blood']}}
def sh(cmd, cwd):
    a = time.perf_counter(); p = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True); ms = (time.perf_counter() - a) * 1e3
    if p.returncode: sys.exit(f'{" ".join(cmd)} in {cwd}:\n{(p.stderr or p.stdout)[-800:]}')
    return ms
LAUNCH = r"""#define _GNU_SOURCE
#include <spawn.h>
#include <stdio.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <time.h>
extern char **environ;
int main(int n, char **a) {
  struct timespec s, e; struct rusage u; pid_t p; int st;
  clock_gettime(CLOCK_MONOTONIC, &s);
  if (posix_spawn(&p, a[1], 0, 0, a + 1, environ)) return 1;
  wait4(p, &st, 0, &u);
  clock_gettime(CLOCK_MONOTONIC, &e);
  fprintf(stderr, "%f %ld\\n", (e.tv_sec - s.tv_sec) * 1e3 + (e.tv_nsec - s.tv_nsec) / 1e6, u.ru_maxrss);
  return st != 0;
}""".replace("\\\\", "\\")
def source(w, l): return f'{work}/{w}/' + {'iii': 'iii/src/main.iii', 'kova': 'kova/src/main.kova', 'blood': 'blood/main.blood'}[l]
def built(w, l):
    d = f'{work}/{w}/{l}'
    if l == 'iii': return f'{d}/build/{w}'
    if l == 'blood': return d + '/main'
    r = d + '/kova-out/release'; return next(f'{r}/{f}' for f in sorted(os.listdir(r)) if os.path.isfile(f'{r}/{f}') and os.access(f'{r}/{f}', os.X_OK))
print(f'{platform.system()} {platform.machine()}, {os.cpu_count()} cores, {rounds} rounds', flush=True)
open(work + '/launch.c', 'w').write(LAUNCH); sh(['clang', '-O2', '-o', work + '/launch', 'launch.c'], work)
for w in programs:
    for l in langs:
        d = f'{work}/{w}/{l}'
        if l == 'c': sh(['clang', *(['-march=x86-64'] if x86 else []), *CFLAGS, '-ffp-contract=off', '-o', f'{bins}/{w}.c', 'main.c', '-lm'], d)
        else: sh([tool[l], *STEPS[l]['release']], d); shutil.copy(built(w, l), f'{bins}/{w}.{l}')
pin = ['taskset', '-c', str(max(os.sched_getaffinity(0)))] if shutil.which('taskset') else []
ms, mem, out = {}, {}, {}
for w in programs:
    for r in range(rounds):
        k = r % len(langs)
        for l in langs[k:] + langs[:k]:
            p = subprocess.run([*pin, work + '/launch', f'{bins}/{w}.{l}'], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            if p.returncode: sys.exit(f'{w}.{l} failed')
            t, kb = p.stderr.split()[-2:]
            ms.setdefault((w, l), []).append(float(t)); mem[w, l] = int(kb) / (1 << 10 if sys.platform != 'darwin' else 1 << 20)
            out.setdefault(w, set()).add(hashlib.sha256(p.stdout).hexdigest())
    if len(out.get(w, ())) > 1: sys.exit(f'{w}: the outputs differ')
if rounds:
    # Between two rounds of one program lies more than between some of the languages: the last column says how much.
    print('\nRun time, median ms, against iii; memory in MB; `noise` is how far the rounds of one program lie apart\n' + ' ' * 13 + ''.join(f'{l:>22}' for l in langs) + '   noise'); g = {k: dict.fromkeys(langs, 1.0) for k in (0, 1)}
    for w in programs:
        m = {l: statistics.median(ms[w, l]) for l in langs}
        for l in langs: g[w in NUMBERS][l] *= m[l] / m['iii']
        noise = max((max(ms[w, l]) - min(ms[w, l])) / m[l] for l in langs)
        print(f'{w:13}' + ''.join(f'{m[l]:9.0f} {m[l] / m["iii"]:5.2f}x {mem[w, l]:4.0f}M' for l in langs) + f'{noise:7.0%}')
    for k, name in ((0, 'collections'), (1, 'numbers')):
        n = sum((w in NUMBERS) == bool(k) for w in programs)
        print(f'{name:13}' + ''.join(f'{g[k][l] ** (1 / n):15.2f}x      ' for l in langs))
print('\nCompile time after an edit, median ms of five\n' + ' ' * 13 + ''.join(f'{l + " " + s:>15}' for s in ('check', 'dev', 'release') for l in langs[:-1]))
for w in ('lru', 'nbody'):
    row = f'{w:13}'
    for s in ('check', 'dev', 'release'):
        for l in langs[:-1]:
            f = source(w, l); text = open(f).read(); t = []
            for i in range(5):
                # a real edit: another number in the program each time
                new, n = re.subn(r'(?<![\w.])(?!4_?294)\d[\d_]{2,}(?![\w.])', lambda m: str(int(m[0].replace('_', '')) + 2 * i + 2), text, count=1)
                if not n: new, n = re.subn(r'\d\.\d+', lambda m: m[0] + str(i + 1), text, count=1)
                if not n: sys.exit(f'no number to change in {f}')
                open(f, 'w').write(new); t.append(sh([tool[l], *STEPS[l][s]], f'{work}/{w}/{l}'))
            open(f, 'w').write(text); row += f'{statistics.median(t):15.0f}'
    print(row, flush=True)
# How it grows with the program: functions that call each other, as in a large worker.
print('\nCompile time of iii by size, ms\n' + f'{"lines":>13}{"check":>10}{"dev":>10}{"release":>10}')
for n in (1000, 5000, 20000):
    d = f'{work}/big'; shutil.rmtree(d, ignore_errors=True); os.makedirs(d + '/src'); open(d + '/iii.worker.yaml', 'w').write('name: big\n')
    body = ''.join(f"""type R{i} = {{ id: Int, name: String, tags: String[] }}
fn f{i}(n: Int, s: String): R{i} {{
  let tags: String[] = []
  for k in 0..n {{
    if k % {i % 7 + 2} == 0 {{ tags.push("${{s}}-${{k}}") }}
  }}
  return {{ id: n + {i}, name: {f"f{i - 1}(n, s).name + s" if i % 10 else "s"}, tags }}
}}
/// Number {i}.
export fn e{i}(n: Int): Int = f{i}(n, "x").tags.len()
""" for i in range(n // 11))
    open(d + '/src/big.iii', 'w').write(body)
    print(f'{body.count(chr(10)):13}' + ''.join(f'{statistics.median(sh([tool["iii"], *STEPS["iii"][s]], d) for _ in range(3 if s != "release" else 1)):10.0f}' for s in ('check', 'dev', 'release')), flush=True)
shutil.rmtree(work)
