# JavaScript and TypeScript (Node, Bun, Deno)

Harness options change between versions. Find the installed version first: `npm ls tinybench vitest mitata`.

## Harnesses

| Harness | Fixed-work setting | Traps |
|---|---|---|
| tinybench 6, and 2.x (used by Vitest 1 to 4) | `new Bench({ time: 0, iterations: N, warmupTime: 0, warmupIterations: W, throws: true })`. Use `runSync()` for synchronous tasks. | `time` and `iterations` are both minimums, so the longer one wins (defaults: 1000 ms and 64 in v6, 500 ms and 10 in 2.x). `throws` is `false` by default: errors are recorded and the run continues. |
| Vitest 1 to 4 (`bench` from `'vitest'`) | `bench(name, fn, { time: 0, iterations: N, warmupTime: 0, warmupIterations: W, throws: true })` | A task that throws is dropped from the table and the process exits 0. `throws: true` makes it exit 1. |
| Vitest 5 (`test(name, async ({ bench }) => ...)`) | `bench(name, fn).run({ time: 0, iterations: N, warmupTime: 0, warmupIterations: W })`. Give the same object as the last argument of `bench.compare(...)`. | A throwing task fails the test. |
| mitata | No fixed mode in `run()`. Keep it for maintainers and add a fixed-loop script with the same cases. | Return `do_not_optimize(result)`. A `!` in the output marks a case that was likely optimized out. |
| Benchmark.js, bench-node | Time-based. Add a fixed-loop script. | Benchmark.js is archived (April 2024). Do not add it to a new project. |
| cronometro | `errorThreshold: 0` and an explicit `iterations`. | `errorThreshold` (default 1) stops a case early. |
| `deno bench` | Set `n` in each `Deno.bench()`. Make `n` times one call much larger than 20 ms. Run `deno bench --no-check`. | About 10 ms warm-up and 10 ms of time-based measurement come before the `n` calls. The `warmup` option has no effect. |
| Node core (`bench.start()`, `bench.end(n)`) | Run one benchmark file with a fixed `n`. | None. |
| Bun | No built-in bench command. Bun recommends mitata for functions and hyperfine for CLIs. | None. |
| hyperfine | Run the command directly as `bench`. Verdict repeats it. | Repeats inside one round. |

Put the cases in one module. Import it from the maintainer harness and from the fixed-loop script, so that both measure the same code. Warm up with a fixed count, never with a time budget.

## Find existing benchmarks

- Files: `*.bench.{ts,js,mts}`, `*.benchmark.ts`, `*_bench.ts` (Deno), `bench/`, `benchmark/`, `benchmarks/`, `perf/`. Imports: `tinybench`, `mitata`, `benchmark`, `bench-node`, `cronometro`, `bench(` from `vitest`, `({ bench })`, `Deno.bench(`.
- Config: `bench` scripts in each workspace `package.json`, `benchmark` in `vitest.config.*`, `bench` in `turbo.json`, `nx.json` and `deno.json`, CI jobs. Read `main` and `exports` to find what users import.

## Verdict commands

Install with the lockfile in `build`. `build` can be empty only with no dependencies, no generated input, and source that the runtime runs directly.

| Lockfile | Install |
|---|---|
| `package-lock.json` | `npm ci` |
| `pnpm-lock.yaml` | `pnpm install --frozen-lockfile` |
| `yarn.lock` with `.yarnrc.yml` (Yarn 2+) | `yarn install --immutable` |
| `yarn.lock` without `.yarnrc.yml` (Yarn 1) | `yarn install --frozen-lockfile` |
| `bun.lock`, `bun.lockb` | `bun install --frozen-lockfile` |
| `deno.lock` | `deno install --frozen-lockfile` |
| none | `npm install`. Tell the user that the sides can resolve different versions. |

If `packageManager` pins a version, use it: `npx -y pnpm@9.15.0 install --frozen-lockfile`. Do not set `NODE_ENV=production` in `build`: npm and pnpm then skip `devDependencies`.

| Layout | `build` | `bench` |
|---|---|---|
| JS or TS library | `node --version && npm ci && npm run build` | `node bench/fixed.ts` (imports `../dist/`) |
| Older Node, no type stripping | `... && npx esbuild bench/fixed.ts --bundle --platform=node --format=esm --outfile=bench-out/fixed.mjs` | `node bench-out/fixed.mjs` |
| pnpm monorepo | `pnpm --version && pnpm install --frozen-lockfile && pnpm --filter <pkg>... run build` | `cd packages/<pkg> && node bench/fixed.ts` |
| npm workspaces | `node --version && npm ci && npm run build -w packages/<pkg>` | same |
| Vitest bench | `node --version && npm ci && npm run build` | `./node_modules/.bin/vitest bench --run` (with fixed options) |
| CLI, startup matters | `node --version && npm ci && npm run build` | `for i in $(seq 40); do node dist/cli.js --version > /dev/null \|\| exit 1; done` |
| HTTP handler | `node --version && npm ci && npm run build` | `NODE_ENV=production node bench/inject.mjs` |
| Bun | `bun --version && bun install --frozen-lockfile` | `bun bench/fixed.ts` |
| Deno | `deno --version && deno install --frozen-lockfile && deno check bench/fixed.ts` | `deno run --allow-read bench/fixed.ts` |

- Node strips types by default from 22.18 and 23.6. Older Node 22 needs `--experimental-strip-types`. Node does not strip `.ts` under `node_modules`, and does not support `enum`, namespaces with runtime code, parameter properties or `tsconfig` `paths`. Compile such files in `build`.
- Call `./node_modules/.bin/<tool>`, not `npx`: `npx` adds startup and can download. `node --run bench` starts faster than `npm run bench`, but skips `pre` and `post` scripts.
- To pin Node (`.nvmrc`, `engines`), download the official tarball in `build` (`curl -fsSL https://nodejs.org/dist/v20.18.0/node-v20.18.0-linux-x64.tar.xz | tar -xJ -C .tools`) and call that `node` in `bench`.
- HTTP: prefer an in-process loop of fixed requests with `app.inject()` (Fastify) or `app.request()` (Hono), and check each status. For real sockets use `autocannon -a <requests>` or `oha -n <requests>`, never `-d`. Wait for the port, stop the server at the end, and set `cores` to at least 2.
- Front end: measure pure logic, `renderToString` with `NODE_ENV=production`, or a production build of a fixture app. jsdom and happy-dom speed is not browser speed. Layout, paint, frame rate and Web Vitals need browser tools outside Verdict.

## Example

```ts
// bench/fixed.ts. Usage: node bench/fixed.ts [scale] [filter]
import { readFileSync } from 'node:fs'
import { parseCsv } from '../dist/index.js' // the build output that users install

const load = (f: string) => readFileSync(new URL(`./fixtures/${f}`, import.meta.url), 'utf8')
const cases = [
  { name: 'parseCsv/orders/20k', iterations: 150, input: load('orders-20k.csv'), rows: 20_000 },
  { name: 'parseCsv/orders/500', iterations: 6000, input: load('orders-500.csv'), rows: 500 },
]
const scale = Number(process.argv[2] ?? 1)
const filter = process.argv[3] ?? ''

for (const c of cases.filter((x) => x.name.includes(filter))) {
  const n = Math.max(1, Math.round(c.iterations * scale))
  let bad = 0
  const start = performance.now()
  for (let i = 0; i < n; i++) if (parseCsv(c.input).length !== c.rows) bad++
  const ms = performance.now() - start
  if (bad > 0) { console.error(`${c.name}: ${bad} wrong results`); process.exit(1) }
  console.log(`${c.name}: ${n} iterations, ${(ms / n).toFixed(3)} ms/op`)
}
```

- Empty run: `node bench/fixed.ts 0` (one iteration of each case).
- Give each case its own `iterations`, so that each case has a similar share of the round.
- For an async function, `await` each call in the loop.

## Pitfalls

| Pitfall | Sign | Fix |
|---|---|---|
| TypeScript compiles in the round (`tsx`, `ts-node`, Vitest transforms, `deno bench` type check). | Start goes from about 30 ms to 100 ms (`tsx`) or 200 ms (`npx tsx`). | Compile in `build`, or let the runtime strip types. `deno check` in `build`, `--no-check` in `bench`. |
| The bench imports `src/`, users import `dist/`. | The compile target (down-levelled classes, `async`, spread) differs. | Import the package's build output. |
| `NODE_ENV` is not `production`. Vitest sets `test`. | React and other libraries run development code. | Put `NODE_ENV=production` in `bench` when users run production mode. |
| A promise is not awaited. | Time does not grow with the work. | `await` each call, or `await Promise.all` with a fixed concurrency. |
| An open handle (server, socket, pool, `setInterval`, watcher). | The process does not exit until the timeout. | Close all handles. Use `process.exitCode = 1` when output must flush. |
| One input shape, or constant inputs. | Too fast: the JIT specialized or folded the work. | Use the real mix of shapes. Cycle `inputs[i % inputs.length]`. |
| Cases share functions. | One case changes speed when another case changes. | Keep a fixed case order. Run a critical case alone with the filter. |
| A cache in the checkout or home (`node_modules/.vite`, `node_modules/.cache`, `NODE_COMPILE_CACHE`, Deno module cache). | Round 1 is slower. | Fill it in `build`, or set `NODE_DISABLE_COMPILE_CACHE=1` in `bench`. |
| `global.gc()` or mitata `.gc('inner')` in the loop; heap flags unlike production. | GC cost unlike production. | No forced GC in the loop. Use production heap flags or none. |
| `console.log` in the loop. | Output dominates. | Print one line for each case after the loop. |

Check JIT behavior locally: `node --trace-opt --trace-deopt bench/fixed.ts 0.1 <case>`. Many deopts of a hot function in the steady state are a real problem.

## Profiling with perf

- Node: `NODE_OPTIONS=--perf-basic-prof-only-functions node bench/fixed.ts`. It adds about 2%; `--perf-basic-prof` adds about 30%.
- Deno: `deno run --v8-flags=--perf-basic-prof-only-functions --allow-read bench/fixed.ts`. Native `deno` frames can show as hex addresses.
- Bun: no perf map. JIT frames show as `[JIT] tid <n>`. Tell the user. Locally use `bun --cpu-prof`.
- The marker before a V8 name is the tier: `~` Ignition, `^` Sparkplug, `+` Maglev, `*` TurboFan. A hot function with `~` or `^` did not optimize. Much `Scavenger` or `MarkCompact` time means allocation pressure.

## Threads

Set `UV_THREADPOOL_SIZE=<n>` in `bench` (libuv default 4: `fs`, `dns.lookup`, async `crypto` and `zlib`). Read worker pool sizes (`worker_threads`, Piscina, Tinypool, `cluster`) from an environment variable, not `os.availableParallelism()`. Leave V8 and JavaScriptCore background threads.

## Maintainer comparison

`hyperfine --warmup 1 --runs 10 'cd ../base && node bench/fixed.ts' 'node bench/fixed.ts'` with a worktree of the base. Vitest 5 saves a result with `writeResult` and reads it with `bench.from()` in `bench.compare()`. Vitest 1 to 4 use `--outputJson` and `--compare`.

## Sources

- tinybench: https://github.com/tinylibs/tinybench
- Vitest benchmarking: https://vitest.dev/guide/benchmarking
- Deno bench: https://docs.deno.com/runtime/reference/cli/bench/
- Node.js core benchmarks: https://github.com/nodejs/node/blob/main/doc/contributing/writing-and-running-benchmarks.md
- Vyacheslav Egorov, microbenchmarks fairy tale: https://mrale.ph/blog/2012/12/15/microbenchmarks-fairy-tale.html
