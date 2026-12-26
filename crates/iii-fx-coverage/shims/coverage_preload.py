import importlib.util, json, os, signal, sys, coverage
_state = os.environ["III_FX_COVERAGE_STATE"]
_pids = os.environ["III_FX_COVERAGE_PIDS"]
_root = os.path.realpath(os.environ["III_FX_COVERAGE_ROOT"])
# A trace function gives lines of a greenlet (gevent, eventlet, SQLAlchemy) to
# the file of another one. The core on sys.monitoring (Python 3.12) does not,
# but it has no branches before Python 3.14. With greenlets that are not found
# here (the worker adds their folder later), or before 3.12, no line is proof.
_monitoring = hasattr(sys, "monitoring")
_found = _monitoring and importlib.util.find_spec("greenlet") is not None
# coverage.py does not combine data with branches and data without: the first
# process decides for each one.
try:
    os.symlink("lines" if _found else "branches", f"{_state}/mode")
except FileExistsError:
    pass
_lines = os.readlink(f"{_state}/mode") == "lines"
_greenlets = _monitoring and _lines
def _places(code):
    lines = getattr(code, "co_linetable", None) or code.co_lnotab
    return [code.co_firstlineno, code.co_code, lines, *(_places(c) for c in code.co_consts if hasattr(c, "co_code"))]
# Each module that runs. An import hook can change the text of a file: then the
# lines that run are not the lines of the file, and the summary leaves it out.
def _check(event, args):
    if event == "import" and args[0].endswith("._greenlet") and not _greenlets:
        open(f"{_state}/greenlets", "w").close()
    if event != "exec" or not hasattr(args[0], "co_filename"):
        return
    file = os.path.realpath(args[0].co_filename)  # as coverage.py names it
    if not file.startswith(_root + "/") or "/site-packages/" in file:
        return
    try:
        with open(file, "rb") as source:
            same = _places(compile(source.read(), file, "exec", dont_inherit=True)) == _places(args[0])
    except Exception:
        same = False
    if not same:
        with open(f"{_state}/other-text", "a") as out:
            out.write(json.dumps(os.path.relpath(file, _root)) + "\n")
sys.addaudithook(_check)
# No setting of the worker for coverage.py is in effect (`omit`, `exclude_also`,
# a plugin): it can take a line out. Each process has its own data file: the
# first save of a process removes the file of that name.
_cov = coverage.Coverage(data_file=f"{_state}/coverage.data", data_suffix=True, config_file=False,
                         branch=not _lines, source=[_root])
if _greenlets:
    _cov.set_option("run:core", "sysmon")
_cov.start()
_cov.switch_context(f"{os.getpid()}.0")
_n = [0]
os.makedirs(_pids, exist_ok=True)
open(f"{_pids}/{os.getpid()}", "w").close()
def _snapshot(signum, frame):
    _cov.save()
    _n[0] += 1
    _cov.switch_context(f"{os.getpid()}.{_n[0]}")
    if _monitoring:
        sys.monitoring.restart_events()  # else it gives each line only once
    with open(f"{_pids}/{os.getpid()}.ack", "w") as ack:
        ack.write(str(_n[0]))
signal.signal(signal.SIGUSR2, _snapshot)
