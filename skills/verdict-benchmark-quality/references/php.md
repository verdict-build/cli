# PHP benchmarks (libraries, Laravel, Symfony, scripts)

## 1. Harnesses

| Harness | Fixed-work setting | Traps |
|---|---|---|
| PHPBench (`phpbench/phpbench`) | Fixed by default: `revs × iterations` (+ `warmup`). Set `#[Revs(N)]`, `#[Iterations(3..5)]`, `#[Warmup(1)]`; one iteration ≥ 10 ms. Empty run: `--revs=1 --iterations=1`. | Default is 1 rev, 1 iteration. A retry threshold makes work variable: turn it off for Verdict. The remote executor starts one process per iteration and reruns `BeforeMethods` there, inside the round. |
| Fixed-loop script with `hrtime(true)` | Count is the first argument: `php -d opcache.enable_cli=1 bench/fixed.php 60`. | Use `hrtime(true)` (monotonic ns), not `microtime(true)`. Uncaught exception exits 255. |
| Console command (`php artisan bench:x`, `php bin/console app:bench`) | `--iterations=N` option with a default. | Boot the app once, then loop. |
| `Illuminate\Support\Benchmark::measure($fn, $n)` | Fixed `$n`. | Ignores the closure result: check it inside and throw. Calls `gc_collect_cycles()` before each iteration. |
| hyperfine, Xdebug profiler, SPX, Blackfire | Local only. | Never inside `bench`. |

PHPBench `phpbench.json` with a Verdict profile:

```json
{
    "runner.bootstrap": "vendor/autoload.php",
    "runner.path": "bench",
    "runner.php_config": { "opcache.enable_cli": 1 },
    "runner.retry_threshold": 5,
    "core.profiles": { "verdict": { "runner.retry_threshold": null, "runner.progress": "plain" } }
}
```

- Select it with `--profile=verdict`. In `phpbench run --help` the texts of `--profile` and `--config` are swapped. `--profile` selects a `core.profiles` entry.
- `--php-config` replaces all of `runner.php_config`. It does not merge. Repeat `opcache.enable_cli` in it.
- The `local` executor runs all iterations in one process, but ignores `runner.php_config`. Pass `-d` flags to `php`.
- `--warmup=0` is rejected. Prefer attribute values to CLI overrides, so that maintainers and Verdict run the same work.
- PHPBench 1.7 needs PHP 8.3+. Check options with `vendor/bin/phpbench run --help`.

## 2. Find existing benchmarks

`phpbench/phpbench` in `composer.json` `require-dev`; `phpbench.json(.dist)` (read `runner.retry_threshold`, `runner.executor`, `runner.php_config`); `*Bench` classes in `bench/`, `benchmarks/`, `tests/Benchmark/` (attributes or `@Revs` docblocks); a `bench` Composer script; `hrtime(`, `Benchmark::measure(`; `bench:*` console commands. Load-test files (k6, wrk, ab) need a server: use them only to find the important routes.

## 3. Verdict commands

`vendor/` is not in Git, so `build` runs `composer install`. `build` is empty only for a script with no Composer packages and no generated input. If `composer` is missing in the build log, download `composer.phar` in `build`. Add `composer check-platform-reqs` to check extensions. Run the harness directly in `bench`, never `composer bench` (Composer boots first, and its 300 s script timeout can stop the run).

```sh
# Library + PHPBench (dev dependency: no --no-dev)
--build "php -v && php -m && composer install --no-interaction --no-progress --prefer-dist --optimize-autoloader"
--bench "vendor/bin/phpbench run --profile=verdict --report=aggregate"

# Fixed-loop script (add --no-dev if it loads no dev classes)
--bench "php -d opcache.enable_cli=1 bench/fixed.php 60"

# Laravel
--build "php -v && php -m && composer install --no-dev --no-interaction --no-progress --optimize-autoloader && php -r \"file_exists('.env') || copy('.env.example', '.env');\" && php artisan key:generate --force && touch database/database.sqlite && php artisan migrate --force && APP_ENV=production APP_DEBUG=false SESSION_DRIVER=array CACHE_STORE=array LOG_CHANNEL=null php artisan optimize"
--bench "php -d opcache.enable_cli=1 artisan bench:invoices --iterations=300"

# Symfony
--build "export APP_ENV=prod APP_DEBUG=0 && php -v && php -m && composer install --no-dev --no-interaction --no-progress --optimize-autoloader --classmap-authoritative && php bin/console cache:warmup"
--bench "APP_ENV=prod APP_DEBUG=0 php -d opcache.enable_cli=1 bin/console app:bench --iterations=20000"
```

- Laravel: after `config:cache`, `.env` and run-time env variables have no effect. Set benchmark values on `optimize` in `build`, as above.
- Laravel: `key:generate` exits 0 with an error when `.env` has no `APP_KEY=` line. Verdict does not upload `.env`. With no `.env.example`, write `printf 'APP_KEY=\n' > .env`.
- Laravel: seeders often use Faker (a dev dependency). Remove `--no-dev` if `migrate --seed` needs it.
- Symfony: set `APP_ENV=prod` before `composer install --no-dev`. The auto-scripts run `cache:clear`, and `dev` needs dev bundles.
- Symfony needs `.env`. If the committed `.env` holds no secrets, add `"!/.env"` to `exclude` (ask the user). Otherwise commit non-secret values in `bench/env` and start `build` with `[ -f .env ] || cp bench/env .env && `.
- Request level: write `bench/http.php` that boots the app once, then loops N times: `Request::create($path)`, `$kernel->handle()`, check status 200, add `strlen` of the body to a checksum, `$kernel->terminate()`. Symfony: `new App\Kernel('prod', false)` after `(new Dotenv())->bootEnv(...)`. Static caches keep state between requests: pick routes whose output does not change. Never start `php -S`, FPM or Octane in `bench`.
- Use `--cores 1`.

## 4. Example

```php
<?php
declare(strict_types=1);
namespace Acme\Csv\Bench;
use Acme\Csv\Parser;
use PhpBench\Attributes as Bench;

// Parser::parse on CSV exports of 1,000 and 20,000 rows.
#[Bench\BeforeMethods('setUp'), Bench\Revs(20), Bench\Iterations(5), Bench\Warmup(1)]
final class ParserBench
{
    private Parser $parser;
    private string $text;
    private int $rows;

    public function setUp(array $params): void
    {
        $this->parser = new Parser();
        $this->rows = $params['rows'];
        $this->text = file_get_contents(__DIR__ . "/fixtures/orders-{$this->rows}.csv");
    }

    public function provideSizes(): iterable
    {
        yield '1k rows' => ['rows' => 1_000];
        yield '20k rows' => ['rows' => 20_000];
    }

    #[Bench\ParamProviders('provideSizes')]
    public function benchParse(): void
    {
        if (count($this->parser->parse($this->text)) !== $this->rows) {
            throw new \RuntimeException('wrong row count'); // phpbench exits 1
        }
    }
}
```

Provider keys name the cases (`--variant='1k rows'`). A subject must not print ("Benchmark made some noise" fails it). Generate large fixtures in `build`, not in `setUp`.

## 5. Pitfalls

| Pitfall | Sign | Fix |
|---|---|---|
| OPcache is off in the CLI by default | Slower engine than production; no optimizer, no JIT. | `-d opcache.enable_cli=1`, or `runner.php_config`. |
| OPcache extension not loaded | Before PHP 8.5, `opcache.*` flags are silently ignored. | In `build`: `php -d opcache.enable_cli=1 -r 'exit((opcache_get_status(false)["opcache_enabled"] ?? false) ? 0 : 1);'` |
| JIT differs from production | 8.0–8.3: `jit=tracing` but `jit_buffer_size=0` (off). 8.4+: `jit=disable` (off). `php.ini` can change both. | Set it explicitly. On: `-d opcache.jit=tracing -d opcache.jit_buffer_size=64M`. Off: `-d opcache.jit=disable`. Check `opcache_get_status(false)['jit']['on']`. |
| Xdebug, PCOV, Blackfire, Tideways, APM extensions | Much slower PHP code. Xdebug turns off the JIT ("JIT is incompatible with third party extensions..."). PHPBench prints `xdebug ✔`. | Do not load them. Else `XDEBUG_MODE=off`. Never `php -n` or `--php-disable-ini`: OPcache does not load either. Use `PHP_INI_SCAN_DIR`. |
| PHPBench `--progress=none` | Subject errors are hidden; only exit code 1. | `--progress=plain`. |
| PHPBench disables GC | Remote executor calls `gc_disable()`. Cycle collection is not measured. | For object-heavy code with cycles, also measure a fixed-loop script. |
| Autoloader not optimized | PSR-4 file lookups on each class load. | `--optimize-autoloader` (`--classmap-authoritative` for apps). |
| Caches built in round 1 | Round 1 slower: Blade views, Symfony container. | `php artisan optimize` / `cache:warmup` in `build`. |
| Laravel state grows | Default session, cache, queue drivers are `database`; tables grow each round. | `SESSION_DRIVER=array CACHE_STORE=array` at config cache. Roll back writes in a transaction. |
| Debug mode | Debug handlers and collectors slow each request. | Laravel `APP_ENV=production APP_DEBUG=false`. Symfony `APP_ENV=prod APP_DEBUG=0`. |
| `opcache.preload` or `opcache.file_cache` in `bench` | Preload reruns at each CLI start. File cache persists between rounds. | Do not set them. |
| Constant input | The optimizer folds constant calls and drops unused pure results. | Read fixtures or seed (`new \Random\Randomizer(new \Random\Engine\Mt19937(42))`). Check a checksum. |
| Fully qualified calls (`\strlen()`) | Special opcodes; a hot loop gets faster. | A real code change, not a benchmark setting. |
| `memory_limit` differs | 128M without `php.ini`; distro CLI ini often `-1`. | `-d memory_limit=512M` in `bench`. |

## 6. Profiling with perf

- No JIT: time shows as `execute_ex` (VM handlers) and built-in C functions (`zend_hash_find`). Tell the user the profile cannot name PHP functions.
- JIT on: add `-d opcache.jit_debug=16` (writes `/tmp/perf-<pid>.map`). `jit=function` gives `JIT$Class::method`; `jit=tracing` gives `TRACE-1$Class::method$10` for hot code only. No effect when the JIT is off. Pass it with `-d` or `runner.php_config`.
- If production has no JIT, a profile-only run may add `-d opcache.jit=function -d opcache.jit_buffer_size=64M -d opcache.jit_debug=16`. Say that the JIT moves time.

## 7. Threads

One process, one thread: `--cores 1`. PHPBench children run one after the other. For `pcntl_fork`, `parallel`, `amphp/parallel` or Swoole, read the worker count from a setting and match `cores`.

## 8. Maintainer comparison

`vendor/bin/phpbench run --tag=main --report=aggregate` on the base, then `vendor/bin/phpbench run --ref=main --report=aggregate` on the change. Optional gate: `--assert="mode(variant.time.avg) <= mode(baseline.time.avg) +/- 10%"` (exit 2 on fail). Add `.phpbench/` to `.gitignore`. For Composer, add `"bench": ["Composer\\Config::disableProcessTimeout", "phpbench run --report=aggregate"]`.

## 9. Sources

- PHPBench docs: https://phpbench.readthedocs.io/en/latest/annotributes.html
- PHPBench source: https://github.com/phpbench/phpbench
- OPcache configuration: https://www.php.net/manual/en/opcache.configuration.php
- php-src JIT debug flags: https://github.com/php/php-src/blob/PHP-8.3/ext/opcache/jit/zend_jit.h
- Symfony performance: https://symfony.com/doc/current/performance.html
