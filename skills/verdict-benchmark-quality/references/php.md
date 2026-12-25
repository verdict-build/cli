# PHP benchmarks (libraries, Laravel, Symfony, scripts)

## Harnesses

| Harness | Fixed-work setting | Traps |
|---|---|---|
| [PHPBench](https://phpbench.readthedocs.io/en/latest/annotributes.html) | `#[Revs(N)]`, `#[Iterations(5)]`, `#[Warmup(1)]`: the work is revs × iterations, plus warm-up. Empty run: `--revs=1 --iterations=1`. | A retry threshold changes the amount of work: turn it off for Verdict. Each iteration starts a PHP process and runs `BeforeMethods` again, inside the round. |
| Fixed-loop script with `hrtime(true)` | An iteration count as argument: `php -d opcache.enable_cli=1 bench/fixed.php 60`. | |
| Console command (Artisan, Symfony) | An `--iterations=N` option. Boot the app once, then loop. | |
| `Illuminate\Support\Benchmark::measure($fn, $n)` | Fixed `$n`. | It ignores the result: check it in the closure and throw. |

This `phpbench.json` has a profile for Verdict. Select it with `--profile=verdict`.

```json
{
    "runner.bootstrap": "vendor/autoload.php",
    "runner.path": "bench",
    "runner.php_config": { "opcache.enable_cli": 1 },
    "runner.retry_threshold": 5,
    "core.profiles": { "verdict": { "runner.retry_threshold": null, "runner.progress": "plain" } }
}
```

- `--php-config` replaces all of `runner.php_config`. Repeat `opcache.enable_cli` in it.
- The `local` executor ignores `runner.php_config`. Pass `-d` flags to `php`.
- `--warmup=0` is not valid.

## Verdict commands

```sh
# Library with PHPBench: build, bench
php -v && php -m && composer install --no-interaction --no-progress --prefer-dist --optimize-autoloader
vendor/bin/phpbench run --profile=verdict --report=aggregate

# Fixed-loop script: build as above, bench
php -d opcache.enable_cli=1 bench/fixed.php 60

# Laravel: build, bench
php -v && php -m && composer install --no-dev --no-interaction --no-progress --optimize-autoloader && php -r "file_exists('.env') || copy('.env.example', '.env');" && php artisan key:generate --force && touch database/database.sqlite && php artisan migrate --force && APP_ENV=production APP_DEBUG=false SESSION_DRIVER=array CACHE_STORE=array LOG_CHANNEL=null php artisan optimize
php -d opcache.enable_cli=1 artisan bench:invoices --iterations=300

# Symfony: build, bench
export APP_ENV=prod APP_DEBUG=0 && php -v && php -m && composer install --no-dev --no-interaction --no-progress --optimize-autoloader --classmap-authoritative && php bin/console cache:warmup
APP_ENV=prod APP_DEBUG=0 php -d opcache.enable_cli=1 bin/console app:bench --iterations=20000
```

- Do not use `composer bench` in `bench`: Composer starts first, and its script timeout can stop the run.
- Laravel: after `optimize`, `.env` and environment variables have no effect. Set the values on the `optimize` command in `build`.
- Laravel: `key:generate` does not work when `.env` has no `APP_KEY=` line. With no `.env.example`, write one: `printf 'APP_KEY=\n' > .env`.
- Laravel: remove `--no-dev` if the seeders use Faker.
- Symfony needs `.env`, which Verdict does not upload. If it holds no secrets, add `"!/.env"` to `exclude`. Otherwise, commit values that are not secret in `bench/env` and start `build` with `[ -f .env ] || cp bench/env .env`.
- HTTP requests: write a script that boots the app once and then loops over `Request::create($path)`, `$kernel->handle()`, a check of the status and `$kernel->terminate()`. Do not start `php -S`, FPM or Octane.

## Example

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

Generate large fixtures in `build`, not in `setUp`. A benchmark method must not print.

## Pitfalls

| Pitfall | Sign | Fix |
|---|---|---|
| OPcache is off on the command line by default. | No optimizer and no JIT. | `-d opcache.enable_cli=1`, or `runner.php_config`. |
| The OPcache extension is not loaded. | Before PHP 8.5, PHP ignores the `opcache.*` flags without a message. | Check in `build`: `php -d opcache.enable_cli=1 -r 'exit((opcache_get_status(false)["opcache_enabled"] ?? false) ? 0 : 1);'` |
| The JIT differs from production. | The defaults depend on the PHP version and `php.ini`. | On: `-d opcache.jit=tracing -d opcache.jit_buffer_size=64M`. Off: `-d opcache.jit=disable`. |
| Xdebug, PCOV or an APM extension is loaded. | PHP code is much slower, and Xdebug turns off the JIT. | Do not load it, or set `XDEBUG_MODE=off`. Do not use `php -n`: it also removes OPcache. |
| PHPBench turns off garbage collection. | The cost of cycle collection is missing. | For code with many object cycles, use a fixed-loop script. |
| Laravel keeps sessions, cache and queues in the database. | The tables grow in each round. | `SESSION_DRIVER=array CACHE_STORE=array`. Roll back writes in a transaction. |
| `opcache.preload` or `opcache.file_cache` in `bench` | Preload runs at each start. The file cache stays between rounds. | Do not set them. |

## Profiling

- Without the JIT, the profile shows `execute_ex` and built-in C functions. It cannot name PHP functions.
- With the JIT on, add `-d opcache.jit_debug=16`, which writes the perf map. `opcache.jit=function` names each method (`JIT$Class::method`). `opcache.jit=tracing` names only the hot traces.
- If production has no JIT, use it only for a separate profile run (`-d opcache.jit=function -d opcache.jit_buffer_size=64M -d opcache.jit_debug=16`). The JIT changes where the time goes.

## Threads

PHP uses one process and one thread, and PHPBench runs its processes one after the other: use 1 core. For `pcntl_fork`, `parallel`, `amphp/parallel` or Swoole, take the worker count from a setting.
