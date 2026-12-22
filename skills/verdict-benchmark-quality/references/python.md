# Python benchmarks

Tested with pytest-benchmark 5.3, pyperf 2.11, asv 0.6, pytest-codspeed 5.1. Check the installed version (`pip show <package>`) when a setting depends on it.

## Harnesses

| Harness | Fixed-work setting | Traps |
|---|---|---|
| pytest-benchmark | In the test: `benchmark.pedantic(fn, args=(...), rounds=R, iterations=I, warmup_rounds=W)`. Command line only: `--benchmark-min-time=0 --benchmark-max-time=0 --benchmark-min-rounds=R --benchmark-warmup=off`. | Plain `benchmark(fn)` calibrates to time (a fast test ran 3,000,039 calls). Do not set `--benchmark-precision`. |
| pyperf (`Runner`, `python -m pyperf timeit`) | `--processes 1 --values V --warmups W --loops L --quiet`. With `--loops` and `--warmups`, it does not calibrate. | Default: 20 worker processes. Each worker runs the script again: check the result in `main()`, before `runner.bench_func`. |
| asv | Class attributes `number = N`, `repeat = R`, `rounds = 1`, `warmup_time = 0` (or `asv run -a number=N ...`). | `asv run` needs Git and `asv machine --yes`. In `bench`, use a fixed-loop script that creates the class, calls `setup(*params)`, then `time_*` N times. |
| `timeit` | `python3 -m timeit -n N -r 1 -s "<setup>" "<stmt>"` | Without `-n`, it calibrates to about 0.2 s. `timeit "1 + 2"` measures a folded constant. |
| pytest-codspeed | `pytest` without `--codspeed` and without `CODSPEED_ENV`: each case runs once. | `--codspeed` calibrates to time. One call is often too small: add a fixed-loop script. |
| pyperformance | Not in `bench` (it creates environments). For a CPython fork, run one suite script with the pyperf flags. | — |

## Find existing benchmarks

`pytest-benchmark`, `pytest-codspeed`, `pyperf`, `asv` in `pyproject.toml`, `requirements*.txt`, `tox.ini`, `noxfile.py`; `benchmark.pedantic`, `@pytest.mark.benchmark`, `pyperf.Runner`, `asv.conf.json`, `time_*` methods; `bench/`, `benchmarks/`, `scripts/bench*.py`, `bench` sessions in nox, tox or `[tool.poe.tasks]`; `asv continuous` or `codspeed` in `.github/workflows/`.

## Verdict commands

1. Create `.venv` in the repository in `build`. Never install into the system Python (PEP 668, `externally-managed-environment`). If `python3 -m venv` fails (no `python3-venv`), use uv.
2. In `bench`, call `.venv/bin/python` or `.venv/bin/pytest`. Never `uv run`, `poetry run`, `pipenv run`, `hatch run`, `tox` or `nox`: they sync the environment (the first `uv run` took 487 ms, later ones 9 ms).
3. Compile bytecode in `build`, or round 1 does it. uv needs `UV_COMPILE_BYTECODE=1`, Poetry `--compile`. For repository code: `.venv/bin/python -m compileall -q <source dirs> bench benchmarks`. Never set `-B` or `PYTHONDONTWRITEBYTECODE` in `bench`.
4. End `build` with `.venv/bin/pytest <bench dir> --collect-only -q -p no:cacheprovider`: pytest caches rewritten test bytecode on its first run (329 ms, then 165 ms).
5. Install compiled extensions non-editable (`pip install .`, which builds maturin in release). Editable meson-python rebuilds on import. `maturin develop` needs `--release`.
6. uv: set `UV_LINK_MODE=copy` (Verdict can remove the cache before the timed rounds). When uv installs Python, set `UV_PYTHON_INSTALL_DIR="$PWD/.uv-python"`.

| Layout | `build` | `bench` |
|---|---|---|
| Standard library and pure-Python code only | Empty, or `python3 --version && python3 -m compileall -q src bench` | `python3 bench/fixed.py` |
| pip | `python3 --version && python3 -m venv .venv && .venv/bin/pip install -q . pytest pytest-benchmark && .venv/bin/python -m compileall -q bench benchmarks && .venv/bin/pytest benchmarks --collect-only -q -p no:cacheprovider` | `.venv/bin/pytest benchmarks --benchmark-only -q -p no:cacheprovider` |
| uv (`uv.lock`) | `python3 --version; uv --version && UV_LINK_MODE=copy UV_COMPILE_BYTECODE=1 uv sync --locked --no-editable --group bench`. No uv: `python3 -m venv .tools && .tools/bin/pip install -q uv`, then `.tools/bin/uv`. Pinned Python: add `UV_PYTHON_INSTALL_DIR` and `--python 3.13`. | `.venv/bin/python bench/fixed.py` or the pytest command |
| Poetry | `python3 --version && python3 -m venv .tools && .tools/bin/pip install -q poetry && POETRY_VIRTUALENVS_IN_PROJECT=true .tools/bin/poetry install --no-interaction --with bench --compile` | `.venv/bin/python bench/fixed.py` |
| C, Cython, pybind11, PyO3 extension | The pip row (add `cargo --version` for Rust). | The pip row. Not `python -m pytest`. |
| Django | Install, then a template database: `manage.py migrate --noinput && manage.py loaddata bench_fixture.json` with `DJANGO_SETTINGS_MODULE` set. | A script copies the database to a temporary file, calls `django.setup()`, sends N requests with `django.test.Client`. |
| FastAPI or ASGI | Install. | A script sends N in-process requests: `httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://bench")`. |
| NumPy, pandas, Polars | Install. Write input with `numpy.random.default_rng(1234)` to a Git-ignored file. | `OMP_NUM_THREADS=1 OPENBLAS_NUM_THREADS=1 MKL_NUM_THREADS=1 .venv/bin/python bench/fixed.py` |

## Example

pytest-benchmark, fixed work. The input file comes from a seeded generator. A failed `assert` makes pytest exit non-zero.

```python
from pathlib import Path
import pytest
from mypkg import order_total, parse_orders

@pytest.fixture(scope="module")
def blob() -> bytes:  # the file read stays out of the timed call
    return (Path(__file__).parent / "data" / "orders.json").read_bytes()

def test_parse_orders(benchmark, blob):
    orders = benchmark.pedantic(parse_orders, args=(blob,), rounds=20, iterations=1, warmup_rounds=1)
    assert len(orders) == 20_000 and order_total(orders) == 2_253_591_774
```

Fixed-loop script, for a harness with no fixed mode or a large startup. `--scale 0` is the empty run.

```python
import argparse, sys, time
from pathlib import Path
from mypkg import order_total, parse_orders

BLOB = (Path(__file__).resolve().parent.parent / "benchmarks/data/orders.json").read_bytes()
CASES = {"parse_orders": (lambda: order_total(parse_orders(BLOB)) == 2_253_591_774, 40)}

def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--scale", type=float, default=1.0)
    scale, status = ap.parse_args().scale, 0
    for name, (case, iters) in CASES.items():
        n = int(iters * scale)
        start = time.perf_counter()
        ok = all(case() for _ in range(n))
        ms = (time.perf_counter() - start) / max(n, 1) * 1e3
        print(f"{name:<16} {n:>5} iterations {ms:9.3f} ms/op {'ok' if ok else 'WRONG'}")
        status |= not ok
    return status

if __name__ == "__main__":
    sys.exit(main())
```

## Pitfalls

| Pitfall | Sign | Fix |
|---|---|---|
| pyperf workers keep only `PATH`, `HOME`, `TEMP`, `PYTHONPATH`, `PYTHON_CPU_COUNT`, `PYTHON_GIL` and locale. | `OMP_NUM_THREADS` or `DJANGO_SETTINGS_MODULE` has no effect. | `--inherit-environ OMP_NUM_THREADS,DJANGO_SETTINGS_MODULE` or `--copy-env`. |
| `pyperf system tune` in the commands. | Needs root. Sets `kernel.perf_event_max_sample_rate` to 1, which breaks perf. | Do not run it. |
| `python -m` puts the source tree first on `sys.path`. | A flat layout imports the source folder and silently uses a pure-Python fallback. | `src/` layout or `.venv/bin/pytest`. Assert `mypkg._speedups.__file__.endswith(".so")`. |
| Debug extension build (`maturin develop` without `--release`, `CFLAGS=-O0`). | Many times slower. | `pip install .` or `--release`. Read the profile in the build log. |
| Imports or pytest startup (about 0.15 s) dominate. | Large empty run. | `python -X importtime -c "import mypkg" 2> imports.txt`. Add iterations. For CLI start time, loop the CLI in one script. |
| Hash randomization changes `set` order in each process. | Order-dependent check fails, or noisy work. | Check with sort or sum. `PYTHONHASHSEED=0` only when the work depends on order, with a comment. |
| Lazy work never runs: `map`, generators, a coroutine without `await`, Django `QuerySet`, SQLAlchemy `select()`, Polars `LazyFrame`, Dask. | Impossible speed. `coroutine ... was never awaited`. | `list()`, `sum()`, `deque(it, maxlen=0)`, `.all()`, `.collect()`, `.compute()`. Run with `-W error::RuntimeWarning`. |
| Memoization: `functools.cache`, `lru_cache`, `cached_property`, the `re` cache, Django templates. | Only the first iteration works. | `fn.cache_clear()` or new inputs. Measure cold and warm as separate cases. |
| GC off (`--benchmark-disable-gc`, `gc.disable()`). | A real cost is missing. | Keep GC on. Copy production `gc.freeze()` or thresholds. |
| `DEBUG = True` in Django. | Time grows per request: Django keeps every query. | `DEBUG = False` in the benchmark settings. |
| Files that persist: SQLite, `joblib.Memory`, Numba `cache=True`, `.pytest_cache`. | Round 1 differs. | `tempfile.mkdtemp()`, then delete. `-p no:cacheprovider`. |
| Free-threaded build: an extension without support enables the GIL on import. | `RuntimeWarning` on import. | `uv python install 3.14t`. Assert `sys._is_gil_enabled() is False`. Same build on both sides. |

## Profiling with perf

- With Python 3.12 or later, Verdict's symbol profile names Python functions (`py::<function>:<file>`) without `-X perf`: it gives interpreter time to the Python function that runs. Native extension code keeps its own name. Python older than 3.12, or a build without frame pointers, shows only interpreter functions.
- Interpreter costs that stay visible: `_PyObject_Malloc`/`_PyObject_Free` (allocation), `_Py_dict_lookup`/`insertdict` (dicts), `siphash13` (string hashing), `gc_collect_main`/`visit_reachable` (GC: many container objects), and extension functions (Cython: `__pyx_pf_<module>_<function>`).
- Keep extension symbols: no maturin `--strip`, no `strip = true` in `[tool.maturin]` or Cargo, no `-s` in `LDFLAGS`.
- Python names, locally: `perf record -F 999 -g -- python -X perf bench/fixed.py` or `python -m cProfile -s tottime bench/fixed.py`.

## Threads

Set counts from a setting equal to `cores`, not `os.cpu_count()`. `PYTHON_CPU_COUNT=n` (3.13+) overrides `os.cpu_count()`. Native pools: `OMP_NUM_THREADS`, `OPENBLAS_NUM_THREADS`, `MKL_NUM_THREADS` (or `threadpoolctl`), `POLARS_MAX_THREADS`, `NUMBA_NUM_THREADS`, `torch.set_num_threads(n)`. A `multiprocessing` pool starts in the timed round (3.14 default on Linux: `forkserver`). Create one pool per round.

## Maintainer comparison

- pytest-benchmark: baseline `--benchmark-autosave`, candidate `--benchmark-compare --benchmark-compare-fail=mean:5%`.
- pyperf: `-o base.json`, `-o new.json`, then `python -m pyperf compare_to base.json new.json --table`. Not `--fast` for small changes (an A/A pair showed "1.03x faster"). asv: `asv continuous main HEAD --factor 1.1`.

## Sources

- https://pytest-benchmark.readthedocs.io/en/latest/pedantic.html
- https://pyperf.readthedocs.io/en/latest/runner.html
- https://asv.readthedocs.io/en/latest/writing_benchmarks.html
- https://docs.python.org/3/howto/perf_profiling.html
- https://docs.astral.sh/uv/reference/environment/
