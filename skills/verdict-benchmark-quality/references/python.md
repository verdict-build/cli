# Python benchmarks

## Harnesses

| Harness | Fixed-work setting | Traps |
|---|---|---|
| [pytest-benchmark](https://pytest-benchmark.readthedocs.io/en/latest/pedantic.html) | `benchmark.pedantic(fn, args=(...), rounds=R, iterations=I, warmup_rounds=W)` in the test. On the command line: `--benchmark-min-time=0 --benchmark-max-time=0 --benchmark-min-rounds=R --benchmark-warmup=off`. | `benchmark(fn)` alone runs for a target time. Do not set `--benchmark-precision`. |
| [pyperf](https://pyperf.readthedocs.io/en/latest/runner.html) | `--processes 1 --values V --warmups W --loops L --quiet` | The default is 20 worker processes. Each one runs the script again: check the result before `runner.bench_func`. |
| [asv](https://asv.readthedocs.io/en/latest/writing_benchmarks.html) | None for `bench`. Write a script that creates the class, calls `setup(*params)` and calls `time_*` N times. | `number`, `repeat`, `rounds` and `warmup_time` fix the work of `asv run`, but `asv run` needs Git and `asv machine --yes`. |
| `timeit` | `python3 -m timeit -n N -r 1 -s "<setup>" "<stmt>"` | Without `-n`, it runs for a target time. |
| pytest-codspeed | `pytest` without `--codspeed` and without `CODSPEED_ENV`: each case runs once. | One call is often too short. Add a fixed-loop script. |
| Fixed-loop script | An iteration count or a scale as argument. | |

## Verdict commands

| Layout | `build` | `bench` |
|---|---|---|
| Standard library only | `python3 --version && python3 -m compileall -q src bench` | `python3 bench/fixed.py` |
| pip | `python3 --version && python3 -m venv .venv && .venv/bin/pip install -q . pytest pytest-benchmark && .venv/bin/python -m compileall -q bench benchmarks && .venv/bin/pytest benchmarks --collect-only -q -p no:cacheprovider` | `.venv/bin/pytest benchmarks --benchmark-only -q -p no:cacheprovider` |
| uv | `uv --version && UV_LINK_MODE=copy UV_COMPILE_BYTECODE=1 uv sync --locked --no-editable --group bench` | `.venv/bin/python bench/fixed.py` |
| Poetry | `python3 --version && python3 -m venv .tools && .tools/bin/pip install -q poetry && POETRY_VIRTUALENVS_IN_PROJECT=true .tools/bin/poetry install --no-interaction --with bench --compile` | `.venv/bin/python bench/fixed.py` |

- Install into `.venv` in the repository, not into the system Python.
- In `bench`, call `.venv/bin/python` or `.venv/bin/pytest`. Do not use `uv run`, `poetry run`, `hatch run`, `tox` or `nox`, because they check the environment in the timed round.
- Compile the bytecode in `build`, or round 1 does it. `pytest --collect-only` in `build` does this for the test files.
- If `uv` is not installed, install it in `build`: `python3 -m venv .tools && .tools/bin/pip install -q uv`. Then call `.tools/bin/uv`.
- To pin Python with uv, add `--python <version>` and `UV_PYTHON_INSTALL_DIR="$PWD/.uv-python"`.
- Do not install C, Cython or Rust extensions as editable: some rebuild on import. `maturin develop` needs `--release`; `pip install .` builds a release.
- Django and ASGI apps: send N requests in the process, with `django.test.Client` or `httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://bench")`. Create the database in `build`, and copy it to a temporary file in each round. Set `DEBUG = False`: with `True`, Django keeps every query.

## Example

`bench/fixed.py` works with every harness. `--scale 0` is the empty run.

```python
import argparse, sys, time
from pathlib import Path
from mypkg import order_total, parse_orders

BLOB = (Path(__file__).resolve().parent.parent / "benchmarks/data/orders.json").read_bytes()
# name: (work that returns True when the result is correct, iterations)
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

With pytest-benchmark, a failed `assert` after `benchmark.pedantic(...)` makes pytest exit non-zero.

## Pitfalls

| Pitfall | Sign | Fix |
|---|---|---|
| pyperf workers do not get most environment variables. | `OMP_NUM_THREADS` or `DJANGO_SETTINGS_MODULE` has no effect. | Add `--inherit-environ OMP_NUM_THREADS,DJANGO_SETTINGS_MODULE` or `--copy-env`. |
| `pyperf system tune` in the commands | It needs root and breaks perf. | Remove it. |
| `python -m pytest` puts the source folder first on `sys.path`. | The benchmark imports the source and uses a pure-Python fallback, not the extension. | Use `.venv/bin/pytest`. Assert that `mypkg._speedups.__file__` ends with `.so`. |
| Hash randomization changes the order of a `set` in each process. | An order-dependent check fails, or the times vary. | Sort before the check. If the work depends on the order, set `PYTHONHASHSEED=0`. |
| Lazy work never runs: generators, `map`, a coroutine without `await`, Django `QuerySet`, Polars `LazyFrame`. | Impossible speed. | Use the result: `list()`, `sum()`, `await`, `.collect()`. |
| `lru_cache` or `cached_property` returns the result. | Only the first iteration works. | Call `fn.cache_clear()`, or use new inputs. |
| Garbage collection is off (`--benchmark-disable-gc`, `gc.disable()`). | A real cost is missing. | Keep it on, with the thresholds of production. |
| Files stay between rounds: SQLite, `joblib.Memory`, Numba `cache=True`. | Round 1 differs from the others. | Use a temporary folder and delete it. |

## Profiling

- With Python 3.12 or later, the profile names Python functions (`py::<function>:<file>`) with no extra setting. An older Python, or a build without frame pointers, shows only interpreter functions.
- Native extensions keep their own names. Do not strip them: no maturin `--strip`, no `strip = true` in `[tool.maturin]` or Cargo, no `-s` in `LDFLAGS`.

## Threads

Set the counts in `bench`: `OMP_NUM_THREADS`, `OPENBLAS_NUM_THREADS` and `MKL_NUM_THREADS` for NumPy and SciPy, `POLARS_MAX_THREADS`, `NUMBA_NUM_THREADS`. `PYTHON_CPU_COUNT=<cores>` (Python 3.13 or later) sets `os.cpu_count()`. The start of a `multiprocessing` pool is in the round, so create one pool.
