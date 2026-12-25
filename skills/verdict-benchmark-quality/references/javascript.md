# JavaScript and TypeScript benchmarks (Node, Bun, Deno)

Install and compile in `build`, and run a fixed number of iterations in `bench`. Most JavaScript benchmark tools run for a set time by default, so you need to change their options. If your tool has no such option, add a small script with a loop.

A good way to organize this is to put the cases in one module. Then you can import them from your benchmark tool and from the script for Verdict.

## Commands for Verdict

For a library:

```toml
build = "node --version && npm ci && npm run build"
bench = "node bench/fixed.ts"
```

Node runs `.ts` files directly from versions 22.18 and 23.6. For an older version, compile the script in `build`:

```toml
build = "node --version && npm ci && npm run build && npx esbuild bench/fixed.ts --bundle --platform=node --format=esm --outfile=bench-out/fixed.mjs"
bench = "node bench-out/fixed.mjs"
```

For a package in a pnpm monorepo:

```toml
build = "pnpm --version && pnpm install --frozen-lockfile && pnpm --filter <pkg>... run build"
bench = "cd packages/<pkg> && node bench/fixed.ts"
```

With Vitest:

```toml
build = "node --version && npm ci && npm run build"
bench = "./node_modules/.bin/vitest bench --run"
```

To measure how long a command-line tool takes to start:

```toml
build = "node --version && npm ci && npm run build"
bench = "for i in $(seq 40); do node dist/cli.js --version > /dev/null || exit 1; done"
```

With Bun:

```toml
build = "bun --version && bun install --frozen-lockfile"
bench = "bun bench/fixed.ts"
```

With Deno:

```toml
build = "deno --version && deno install --frozen-lockfile && deno check bench/fixed.ts"
bench = "deno run --allow-read bench/fixed.ts"
```

- Always install from the lockfile. Otherwise, your two versions can get different dependencies. With npm, use `npm ci`. With Yarn 2 or later, use `yarn install --immutable`. With pnpm, Yarn 1, Bun and Deno, add `--frozen-lockfile` to the install command.
- In `bench`, call `./node_modules/.bin/<tool>` and not `npx`, because `npx` takes time to start and can download packages.
- Do not set `NODE_ENV=production` in `build`, because npm and pnpm then skip your `devDependencies`.
- When Node runs a `.ts` file, it only removes the types. It does not support `enum`, parameter properties, namespaces with code or the `paths` of `tsconfig`, and it does not work for files in `node_modules`. Compile such files in `build`.
- To use a specific version of Node, download it in `build` with `mkdir -p .tools && curl -fsSL https://nodejs.org/dist/v20.18.0/node-v20.18.0-linux-x64.tar.xz | tar -xJ -C .tools`. Then call that `node` in `bench`.
- For a web server, send a fixed number of requests from inside the same process, with `app.inject()` in Fastify or `app.request()` in Hono, and check each status. If you need real network connections, use `autocannon -a <requests>` or `oha -n <requests>` with at least 2 `cores`. Do not use their `-d` option, because it runs for a set time.

## Benchmark tools

The options change between versions. To see which version you have, run `npm ls tinybench vitest mitata`.

| Tool | How to use it | Good to know |
|---|---|---|
| [tinybench](https://github.com/tinylibs/tinybench) 2.x and 6 | `new Bench({ time: 0, iterations: N, warmupTime: 0, warmupIterations: W, throws: true })` | `time` and `iterations` are both minimums, so `time` must be 0. Without `throws: true`, an error does not stop the run. |
| [Vitest](https://vitest.dev/guide/benchmarking) 1 to 4, with `bench` from `'vitest'` | `bench(name, fn, { time: 0, iterations: N, warmupTime: 0, warmupIterations: W, throws: true })` | Without `throws: true`, Vitest hides a case that fails and still reports success. |
| Vitest 5, with `test(name, async ({ bench }) => ...)` | `bench(name, fn).run({ time: 0, iterations: N, warmupTime: 0, warmupIterations: W })` | For `bench.compare(...)`, pass the same options as the last argument. |
| [`deno bench`](https://docs.deno.com/runtime/reference/cli/bench/) | Set `n` in each `Deno.bench()`, and run `deno bench --no-check`. | Deno first runs your code for about 20 ms. Choose `n` so that your own calls take much longer than that. |
| mitata, Benchmark.js and bench-node | They have no setting for a fixed amount of work. Keep them for yourself and add a small script. | In mitata, return `do_not_optimize(result)`. |

If your script has a warm-up, give it a number of iterations too, and not a time.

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

For the empty run, `node bench/fixed.ts 0` runs each case once. If your function is async, `await` each call in the loop.

## Common mistakes

| Mistake | How you notice it | How to fix it |
|---|---|---|
| TypeScript compiles while Verdict measures, for example with `tsx`, `ts-node` or the type check of `deno bench`. | The empty run is long. | Compile in `build`, or let the runtime remove the types. |
| The benchmark imports `src/`, but your users import `dist/`. | You measure different code than your users run. | Import the built files of the package. |
| `NODE_ENV` is not `production`. Vitest sets it to `test`. | React and other libraries run their slower development code. | Set `NODE_ENV=production` in `bench`. |
| You forgot to `await` a promise. | The time does not grow when you add work. | `await` each call. |
| A server, socket, pool or timer stays open. | The process does not end. | Close it after the last case. |
| The input is always the same, or always has the same shape. | The benchmark is too fast, because the JIT optimized for this one input. | Use a realistic mix, for example `inputs[i % inputs.length]`. |
| Several cases call the same functions. | One case gets faster or slower when you change another one. | Run an important case alone. |
| The first round fills a cache, such as `node_modules/.vite`, `node_modules/.cache` or `NODE_COMPILE_CACHE`. | The first round is slower. | Fill the cache in `build`, or set `NODE_DISABLE_COMPILE_CACHE=1` in `bench`. |

## Profiling

To see the names of your JavaScript functions, change the `bench` command:

- With Node, use `NODE_OPTIONS=--perf-basic-prof-only-functions node bench/fixed.ts`.
- With Deno, use `deno run --v8-flags=--perf-basic-prof-only-functions --allow-read bench/fixed.ts`.
- Bun cannot do this, so its functions show as `[JIT] tid <n>`. Use `bun --cpu-prof` on your own computer instead.

Node and Deno put a sign before each name. If a function that uses a lot of time has `~` or `^`, the JIT has not fully optimized it.

## Threads

If your code uses `fs`, `dns.lookup`, or async `crypto` or `zlib`, set `UV_THREADPOOL_SIZE=<cores>` in `bench`. If it starts its own workers, take their number from an environment variable and not from `os.availableParallelism()`.
