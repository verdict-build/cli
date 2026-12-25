# JavaScript and TypeScript benchmarks (Node, Bun, Deno)

## Harnesses

Options change between versions. Find yours with `npm ls tinybench vitest mitata`.

| Harness | Fixed-work setting | Traps |
|---|---|---|
| [tinybench](https://github.com/tinylibs/tinybench) 2.x and 6 | `new Bench({ time: 0, iterations: N, warmupTime: 0, warmupIterations: W, throws: true })` | `time` and `iterations` are both minimums, so set `time: 0`. Without `throws: true`, an error does not stop the run. |
| [Vitest](https://vitest.dev/guide/benchmarking) 1 to 4 (`bench` from `'vitest'`) | `bench(name, fn, { time: 0, iterations: N, warmupTime: 0, warmupIterations: W, throws: true })` | Without `throws: true`, a task that throws leaves the table and the process exits 0. |
| Vitest 5 (`test(name, async ({ bench }) => ...)`) | `bench(name, fn).run({ time: 0, iterations: N, warmupTime: 0, warmupIterations: W })`. `bench.compare(...)` takes the same object last. | |
| mitata, Benchmark.js, bench-node | None. Keep them for maintainers and add a fixed-loop script. | mitata: return `do_not_optimize(result)`. |
| [`deno bench`](https://docs.deno.com/runtime/reference/cli/bench/) | `n` in each `Deno.bench()`, with `deno bench --no-check`. | About 20 ms of time-based work comes before the `n` calls. Make `n` calls much longer than that. |
| Fixed-loop script | An iteration count or a scale as argument. | Warm up with a count, not with a time. |

Put the cases in one module. Import it from the project's harness and from the fixed-loop script.

## Verdict commands

Install with the lockfile in `build`: `npm ci`, `pnpm install --frozen-lockfile`, `yarn install --immutable` (Yarn 2 or later), `yarn install --frozen-lockfile` (Yarn 1), `bun install --frozen-lockfile` or `deno install --frozen-lockfile`. With no lockfile, the sides can resolve different versions.

| Layout | `build` | `bench` |
|---|---|---|
| Library | `node --version && npm ci && npm run build` | `node bench/fixed.ts` |
| Library, older Node | The same, then `&& npx esbuild bench/fixed.ts --bundle --platform=node --format=esm --outfile=bench-out/fixed.mjs` | `node bench-out/fixed.mjs` |
| pnpm monorepo | `pnpm --version && pnpm install --frozen-lockfile && pnpm --filter <pkg>... run build` | `cd packages/<pkg> && node bench/fixed.ts` |
| Vitest | `node --version && npm ci && npm run build` | `./node_modules/.bin/vitest bench --run` |
| Start time of a command-line tool | `node --version && npm ci && npm run build` | `for i in $(seq 40); do node dist/cli.js --version > /dev/null \|\| exit 1; done` |
| Bun | `bun --version && bun install --frozen-lockfile` | `bun bench/fixed.ts` |
| Deno | `deno --version && deno install --frozen-lockfile && deno check bench/fixed.ts` | `deno run --allow-read bench/fixed.ts` |

- Node runs `.ts` files directly from 22.18 and 23.6. It does not support `enum`, parameter properties, namespaces with code or `tsconfig` `paths`, and it does not strip types below `node_modules`. Compile such files in `build`.
- In `bench`, call `./node_modules/.bin/<tool>`, not `npx`: `npx` adds start-up time and can download.
- Do not set `NODE_ENV=production` in `build`, because npm and pnpm then skip `devDependencies`.
- To pin Node, download it in `build` and call that `node` in `bench`: `mkdir -p .tools && curl -fsSL https://nodejs.org/dist/v20.18.0/node-v20.18.0-linux-x64.tar.xz | tar -xJ -C .tools`.
- HTTP: send a fixed number of requests in one process with `app.inject()` (Fastify) or `app.request()` (Hono), and check each status. For real sockets, use `autocannon -a <requests>` or `oha -n <requests>`, never `-d`, and at least 2 `cores`.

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

Empty run: `node bench/fixed.ts 0` runs one iteration of each case. For an async function, `await` each call in the loop.

## Pitfalls

| Pitfall | Sign | Fix |
|---|---|---|
| TypeScript compiles in the round (`tsx`, `ts-node`, the type check of `deno bench`). | The empty run is long. | Compile in `build`, or let the runtime strip the types. |
| The benchmark imports `src/`, but users import `dist/`. | The compiled code is different. | Import the build output of the package. |
| `NODE_ENV` is not `production`. Vitest sets `test`. | React and other libraries run development code. | Set `NODE_ENV=production` in `bench`. |
| A promise is not awaited. | The time does not grow with the work. | `await` each call. |
| A server, socket, pool or timer stays open. | The process does not exit. | Close it after the last case. |
| The input has one shape, or it is constant. | Too fast: the JIT specialized or folded the work. | Use a real mix of inputs: `inputs[i % inputs.length]`. |
| Cases share functions. | One case changes speed when another case changes. | Run an important case alone. |
| Round 1 fills a cache (`node_modules/.vite`, `node_modules/.cache`, `NODE_COMPILE_CACHE`). | Round 1 is slower. | Fill it in `build`, or set `NODE_DISABLE_COMPILE_CACHE=1` in `bench`. |

## Profiling

- Node: `NODE_OPTIONS=--perf-basic-prof-only-functions node bench/fixed.ts`.
- Deno: `deno run --v8-flags=--perf-basic-prof-only-functions --allow-read bench/fixed.ts`.
- Bun has no perf map. Its JIT code shows as `[JIT] tid <n>`. Use `bun --cpu-prof` locally.
- V8 puts the compiler tier before each name. A hot function with `~` or `^` is not optimized.

## Threads

Set `UV_THREADPOOL_SIZE=<cores>` in `bench` when the code uses `fs`, `dns.lookup`, or async `crypto` or `zlib`. Take the size of worker pools from an environment variable, not from `os.availableParallelism()`.
