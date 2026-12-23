import importlib.util, json, os, signal, sys, coverage
_state = os.environ["III_FX_COVERAGE_STATE"]
_pids = os.environ["III_FX_COVERAGE_PIDS"]
_root = os.environ["III_FX_COVERAGE_ROOT"]
def _places(code):
    lines = getattr(code, "co_linetable", None) or code.co_lnotab
    return [code.co_firstlineno, code.co_code, lines, *(_places(c) for c in code.co_consts if hasattr(c, "co_code"))]
# Each module that runs. An import hook can change the text of a file: then the
# lines that run are not the lines of the file, and the summary leaves it out.
def _check(event, args):
    if event != "exec" or not hasattr(args[0], "co_filename"):
        return
    file = args[0].co_filename
    if not file.startswith(_root + "/") or "/site-packages/" in file:
        return
    try:
        with open(file, "rb") as source:
            same = _places(compile(source.read(), file, "exec", dont_inherit=True)) == _places(args[0])
    except Exception:
        same = False
    if not same:
        with open(f"{_state}/other-text", "a") as out:
            out.write(json.dumps(file) + "\n")
sys.addaudithook(_check)
# No setting of the worker for coverage.py is in effect (`omit`, `exclude_also`,
# a plugin): it can take a line out. Each process has its own data file: the
# first save of a process removes the file of that name.
#
# A trace function gives lines of a greenlet (gevent, eventlet, SQLAlchemy) to
# the file of another one. sys.monitoring (Python 3.12) does not; it has the
# branches from Python 3.14 on. Before 3.12, no line is proof with greenlets.
_monitor, _branch = hasattr(sys, "monitoring"), True
if _monitor and importlib.util.find_spec("greenlet"):
    _branch = sys.version_info >= (3, 14)
_cov = coverage.Coverage(data_file=f"{_state}/coverage.data", data_suffix=True, config_file=False,
                         branch=_branch, source=[_root])
if _monitor and (not _branch or sys.version_info >= (3, 14)):
    _cov.set_option("run:core", "sysmon")
_cov.start()
_cov.switch_context(f"{os.getpid()}.0")
_n = [0]
os.makedirs(_pids, exist_ok=True)
open(f"{_pids}/{os.getpid()}", "w").close()
def _snapshot(signum, frame):
    if not _monitor and "greenlet" in sys.modules:
        open(f"{_state}/greenlets", "w").close()
    _cov.save()
    _n[0] += 1
    _cov.switch_context(f"{os.getpid()}.{_n[0]}")
    if _monitor:
        sys.monitoring.restart_events()  # else it gives each line only once
    with open(f"{_pids}/{os.getpid()}.ack", "w") as ack:
        ack.write(str(_n[0]))
signal.signal(signal.SIGUSR2, _snapshot)
