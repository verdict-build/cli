# Python benchmarks

Install everything in `build`, and run the benchmark with a fixed number of iterations in `bench`. You can keep pytest-benchmark or pyperf if you set the number of rounds yourself. A small script with a loop also works well, and is often the simplest choice.

## Commands for Verdict

If your code only needs the standard library:

```toml
build = "python3 --version && python3 -m compileall -q src bench"
bench = "python3 bench/fixed.py"
```

With pip and pytest-benchmark:

```toml
build = "python3 --version && python3 -m venv .venv && .venv/bin/pip install -q . pytest pytest-benchmark && .venv/bin/python -m compileall -q bench benchmarks && .venv/bin/pytest benchmarks --collect-only -q -p no:cacheprovider"
bench = ".venv/bin/pytest benchmarks --benchmark-only -q -p no:cacheprovider"
```

With uv:

```toml
build = "uv --version && UV_LINK_MODE=copy UV_COMPILE_BYTECODE=1 uv sync --locked --no-editable --group bench"
bench = ".venv/bin/python bench/fixed.py"
```

With Poetry:

```toml
build = "python3 --version && python3 -m venv .tools && .tools/bin/pip install -q poetry && POETRY_VIRTUALENVS_IN_PROJECT=true .tools/bin/poetry install --no-interaction --with bench --compile"
bench = ".venv/bin/python bench/fixed.py"
```

- Install into a `.venv` folder in the repository, and not into the Python of the system.
- In `bench`, call `.venv/bin/python` or `.venv/bin/pytest` directly. `uv run`, `poetry run`, `hatch run`, `tox` and `nox` first check the environment, and Verdict would time that too.
- Python compiles each file the first time that it loads it. Do this in `build`, or the first round does it. For the test files, `pytest --collect-only` is enough.
- If `uv` is not installed, add `python3 -m venv .tools && .tools/bin/pip install -q uv` to `build`, then call `.tools/bin/uv`.
- To choose the Python version with uv, add `--python <version>` and set `UV_PYTHON_INSTALL_DIR="$PWD/.uv-python"`.
- Do not install C, Cython or Rust extensions as editable, because some of them compile again when you import them. `pip install .` makes a release build. `maturin develop` only does this with `--release`.
- For Django and ASGI apps, send a fixed number of requests from inside the same process. Use `django.test.Client`, or `httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://bench")`. Create the database in `build`, and copy it to a temporary file in each round. Set `DEBUG = False`, because Django otherwise remembers every query.

## Benchmark tools

| Tool | How to use it | Good to know |
|---|---|---|
| [pytest-benchmark](https://pytest-benchmark.readthedocs.io/en/latest/pedantic.html) | Call `benchmark.pedantic(fn, args=(...), rounds=R, iterations=I, warmup_rounds=W)` in the test. If you cannot change the test, use `--benchmark-min-time=0 --benchmark-max-time=0 --benchmark-min-rounds=R --benchmark-warmup=off`. | A plain `benchmark(fn)` runs for a set time. Do not set `--benchmark-precision`. |
| [pyperf](https://pyperf.readthedocs.io/en/latest/runner.html) | `--processes 1 --values V --warmups W --loops L --quiet` | By default, pyperf starts 20 processes, and each one runs your script again. Check the result before you call `runner.bench_func`. |
| [asv](https://asv.readthedocs.io/en/latest/writing_benchmarks.html) | Write a small script that creates the class, calls `setup(*params)`, and then calls `time_*` a fixed number of times. | `number`, `repeat`, `rounds` and `warmup_time` do fix the work of `asv run`, but `asv run` needs Git and `asv machine --yes`. |
| `timeit` | `python3 -m timeit -n N -r 1 -s "<setup>" "<stmt>"` | Without `-n`, it chooses the number of loops from the time. |
| pytest-codspeed | Run `pytest` without `--codspeed` and without the `CODSPEED_ENV` variable. | Each case then runs only once, which is often too short. In that case, add a small script. |

## Example

`bench/fixed.py` does not need any benchmark tool. For the empty run, use `--scale 0`.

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

If you use pytest-benchmark, put an `assert` after `benchmark.pedantic(...)`. When it fails, pytest exits with an error, and Verdict reports the failure.

## Common mistakes

| Mistake | How you notice it | How to fix it |
|---|---|---|
| pyperf does not pass most environment variables to its processes. | `OMP_NUM_THREADS` or `DJANGO_SETTINGS_MODULE` has no effect. | Add `--inherit-environ OMP_NUM_THREADS,DJANGO_SETTINGS_MODULE` or `--copy-env`. |
| The commands include `pyperf system tune`. | It needs root access and breaks the profile. | Remove it. |
| You start pytest with `python -m pytest`, which looks in the source folder first. | The benchmark uses the slow Python version of your code instead of the compiled extension. | Use `.venv/bin/pytest`. Also check that `mypkg._speedups.__file__` ends with `.so`. |
| The order of a `set` changes each time Python starts. | A check that depends on the order fails, or the times vary. | Sort before you check. If the work itself depends on the order, set `PYTHONHASHSEED=0`. |
| The code creates lazy work that never runs. This happens with generators, `map`, a coroutine without `await`, a Django `QuerySet` or a Polars `LazyFrame`. | The benchmark is impossibly fast. | Use the result with `list()`, `sum()`, `await` or `.collect()`. |
| `lru_cache` or `cached_property` returns a saved result. | Only the first iteration does any work. | Call `fn.cache_clear()`, or use new inputs. |
| Garbage collection is off, because of `--benchmark-disable-gc` or `gc.disable()`. | The result leaves out a cost that your users pay. | Keep it on, with the same settings as in production. |
| Files stay from one round to the next, for example from SQLite, `joblib.Memory` or Numba with `cache=True`. | The first round differs from the others. | Use a temporary folder and delete it. |

## Profiling

With Python 3.12 or later, the profile shows your Python functions as `py::<function>:<file>`. You do not have to change anything. With an older version, or a Python that was built without frame pointers, you only see the functions of the interpreter.

C, Cython and Rust extensions show their own function names, if you do not strip them. Do not use `--strip` with maturin, `strip = true` in `[tool.maturin]` or Cargo, or `-s` in `LDFLAGS`.

## Threads

Many libraries start one thread for each core that they find. Set the number in `bench`:

- NumPy and SciPy use `OMP_NUM_THREADS`, `OPENBLAS_NUM_THREADS` and `MKL_NUM_THREADS`.
- Polars uses `POLARS_MAX_THREADS`.
- Numba uses `NUMBA_NUM_THREADS`.
- `os.cpu_count()` follows `PYTHON_CPU_COUNT`, from Python 3.13.

If you use a `multiprocessing` pool, create it only once, because Verdict also times how long it takes to start.
