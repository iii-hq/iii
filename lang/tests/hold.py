"""What the system lets a worker do once it has joined: nothing but what its interface names, whatever its own code would do.
A debugger makes the calls inside of the running worker, since the language has no way to. `III_URL` is an engine."""
import os, re, socket, subprocess, sys, tempfile, time
iiic = os.environ.get("IIIC", os.path.join(os.path.dirname(__file__), "../target/release/iiic"))
NOTES = '''resource Notes = folder("notes")
resource Shown = folder("shown") read
%s
/// Keeps a note
export fn keep(name: String, text: String): Int {
  Notes.at(name).write_text(text)
  return Notes.at(name).read().len()
}
'''
W, NEW = 1, 0o101
def run(folder, more, name, others=()):
    """The results of the calls in `more`, made inside of the worker."""
    os.makedirs(folder + "/src", exist_ok=True); open(folder + "/iii.worker.yaml", "w").write(f"name: {name}\n")
    open(f"{folder}/src/a.iii", "w").write(more[0])
    made = subprocess.run([iiic, "build", *(["--fuse"] if others else []), folder, *others], capture_output=True, text=True)
    assert made.returncode == 0, made.stdout + made.stderr
    for d in ("shown", "other"): os.makedirs(f"{folder}/{d}", exist_ok=True); open(f"{folder}/{d}/a", "w").write("a")
    p = subprocess.Popen([f"{folder}/build/{'+'.join([name, *map(os.path.basename, others)])}"], env={**os.environ, "III_COMPOSE_DIR": folder}, stderr=subprocess.PIPE, text=True)
    try:
        for _ in range(100):
            time.sleep(.05)
            if "Seccomp:\t2" in open(f"/proc/{p.pid}/status").read(): break
        else: raise AssertionError("the system never held it")
        lines = [x for c in more[1] for x in (f"set $r = (long){c}", "set $e = *(int*)__errno_location()", 'printf "=%ld %d\\n", $r, $e')]
        with tempfile.NamedTemporaryFile("w", suffix=".gdb") as g:
            g.write("set confirm off\n" + "\n".join(lines) + "\ndetach\n"); g.flush()
            out = subprocess.run(["gdb", "-q", "-batch", "-p", str(p.pid), "-x", g.name], capture_output=True, text=True)
        got = re.findall(r"^=(-?\d+) (\d+)$", out.stdout, re.M); assert len(got) == len(more[1]), out.stdout + out.stderr
        return [int(r) >= 0 or int(e) for r, e in got]
    finally: p.kill(); p.wait()
bad = 0; count = 0
def expect(name, source, cases, others=()):
    global bad, count
    with tempfile.TemporaryDirectory() as t:
        folder = f"{t}/{name}"; cases = [(c.replace("@", folder), w) for c, w in cases]
        for (call, want), got in zip(cases, run(folder, (source, [f"(int){c}" for c, _ in cases]), name, others)):
            count += 1
            if got is not want and got != want: bad += 1; print(f"{name}: {call} gave {got} and not {want}")
NO, AWAY = 1, 13 # EPERM, EACCES
everywhere = [('open("/etc/passwd", 0)', AWAY), ('open("@/other/a", 0)', AWAY), (f'open("@/out", {NEW}, 0600)', AWAY), ('open("/proc/self/environ", 0)', AWAY), ('open("/proc/self/mem", 2)', AWAY), ('unlink("@/other/a")', AWAY),
    (f'open("@/notes/in", {NEW}, 0600)', True), ('open("@/shown/a", 0)', True), ('open("@/shown/a", 1)', AWAY), (f'open("@/shown/b", {NEW}, 0600)', AWAY), ('symlink("/etc", "@/notes/etc")', True), ('open("@/notes/etc/passwd", 0)', AWAY),
    ('execve("/bin/sh", 0, 0)', NO), ('ptrace(0, 0, 0, 0)', NO), ('mount(0, 0, 0, 0, 0)', NO), ('unshare(0x10000000)', NO), ('syscall(56, 0x10000011, 0, 0, 0, 0)' if os.uname().machine == "x86_64" else 'syscall(220, 0x10000011, 0, 0, 0, 0)', NO), ('syscall(425, 1, 0)', NO), ('syscall(321, 0, 0, 0)' if os.uname().machine == "x86_64" else 'syscall(280, 0, 0, 0)', NO),
    ('socket(1, 1, 0)', NO), ('socket(2, 3, 1)', NO), ('socket(17, 3, 0)', NO), ('socket(2, 1, 0)', True), ('kill(1, 0)', NO), ('fork()', True)]
expect("nohost", NOTES % "", everywhere + [('socket(2, 2, 0)', NO)])
# A connection to a port that is not named. The bytes are a `sockaddr_in` of 127.0.0.1.
NUMBER = {"connect": 42, "bind": 49} if os.uname().machine == "x86_64" else {"connect": 203, "bind": 200}
def to(port, what="connect"): return f"syscall({NUMBER[what]}, (int)socket(2, 1, 0), {{{', '.join(f'(char){b}' for b in [2, 0, port >> 8, port & 255, 127, 0, 0, 1, *[0] * 8])}}}, 16, 0)"
there = socket.create_server(("127.0.0.1", 9911)); other = socket.create_server(("127.0.0.1", 9912))
expect("onehost", NOTES % 'resource Api = host("127.0.0.1:9911")', everywhere + [(to(9911), True), (to(9912), AWAY), (to(22), AWAY), (to(9911, "bind"), AWAY)])
expect("oneport", NOTES % 'resource Here = port("9913")', everywhere + [(to(9913, "bind"), True), (to(9914, "bind"), AWAY), (to(9913), AWAY)])
# Two workers in one program: it is held to what both of them name.
with tempfile.TemporaryDirectory() as t:
    os.makedirs(t + "/second/src"); open(t + "/second/iii.worker.yaml", "w").write("name: second\n")
    open(t + "/second/src/a.iii", "w").write('resource Api = host("127.0.0.1:9911")\nresource Mine = folder("mine")\n/// Says whether\nexport fn there(): Bool = Mine.at("x").exists()\n')
    expect("first", NOTES % "", everywhere + [(f'open("@/mine/in", {NEW}, 0600)', True), (to(9911), True), (to(9912), AWAY)], [t + "/second"])
print(f"{count - bad} of {count} as they should"); sys.exit(bad > 0)
