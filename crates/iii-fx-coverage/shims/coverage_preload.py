import os, signal, coverage
_state = os.environ["III_FX_COVERAGE_STATE"]
_pids = os.environ["III_FX_COVERAGE_PIDS"]
_cov = coverage.Coverage(data_file=f"{_state}/coverage.data", branch=True, source=[os.environ["III_FX_COVERAGE_ROOT"]])
_cov.start()
_cov.switch_context("c0")
_n = [0]
os.makedirs(_pids, exist_ok=True)
open(f"{_pids}/{os.getpid()}", "w").close()
def _snapshot(signum, frame):
    _cov.save()
    _n[0] += 1
    _cov.switch_context(f"c{_n[0]}")
    with open(f"{_pids}/{os.getpid()}.ack", "w") as ack:
        ack.write(str(_n[0]))
signal.signal(signal.SIGUSR2, _snapshot)
