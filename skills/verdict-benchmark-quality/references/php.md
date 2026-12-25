# PHP benchmarks (libraries, Laravel, Symfony, scripts)

Use PHPBench for a library, or a console command with a loop for a Laravel or Symfony app. In both cases, turn on OPcache. PHP turns it off on the command line, so without it you measure much slower code than your users run.

## Commands for Verdict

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

- Do not call your benchmark with `composer bench`. Composer has to start first, and its time limit for scripts can stop the run.
- Symfony needs the `.env` file, which Verdict does not upload. If the file holds no secrets, add `"!/.env"` to `exclude`. If it does, put values that are not secret in `bench/env`, commit that file, and start `build` with `[ -f .env ] || cp bench/env .env`.
- To measure HTTP requests, write a script that starts the app once. In a loop, create a request with `Request::create($path)`, pass it to `$kernel->handle()`, check the status and call `$kernel->terminate()`. Do not start `php -S`, FPM or Octane.

For Laravel:

- `php artisan optimize` saves the configuration, so `.env` and environment variables have no effect after it. Set the values on the `optimize` command in `build`, as in the example above.
- `key:generate` only works if `.env` has a line with `APP_KEY=`. If you have no `.env.example`, create one with `printf 'APP_KEY=\n' > .env`.
- If your seeders use Faker, remove `--no-dev`.

## Benchmark tools

| Tool | How to use it | Good to know |
|---|---|---|
| [PHPBench](https://phpbench.readthedocs.io/en/latest/annotributes.html) | Set `#[Revs(N)]`, `#[Iterations(5)]` and `#[Warmup(1)]`. The number of calls is revs × iterations, plus the warm-up. | Turn off the retry threshold for Verdict, because it repeats work. PHPBench starts a new PHP process for each iteration and runs `BeforeMethods` again, and Verdict times this too. |
| Your own script with a loop | Take the number of iterations from an argument, for example `php -d opcache.enable_cli=1 bench/fixed.php 60`. Measure with `hrtime(true)`. | |
| A console command in Artisan or Symfony | Add an `--iterations=N` option. Start the app once, then loop. | |
| `Illuminate\Support\Benchmark::measure($fn, $n)` | Set `$n` to a fixed number. | It ignores the result of your function. Check the result inside the function, and throw an exception if it is wrong. |

This `phpbench.json` has a separate profile for Verdict, which you select with `--profile=verdict`:

```json
{
    "runner.bootstrap": "vendor/autoload.php",
    "runner.path": "bench",
    "runner.php_config": { "opcache.enable_cli": 1 },
    "runner.retry_threshold": 5,
    "core.profiles": { "verdict": { "runner.retry_threshold": null, "runner.progress": "plain" } }
}
```

- If you use `--php-config`, it replaces all of `runner.php_config`. Repeat `opcache.enable_cli` in it.
- The `local` executor ignores `runner.php_config`. Pass the `-d` options to `php` instead.
- `--warmup=0` is not valid.

For the empty run, use `--revs=1 --iterations=1`.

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

If you need large input files, create them in `build` and not in `setUp`. A benchmark method must not print anything.

## Common mistakes

| Mistake | How you notice it | How to fix it |
|---|---|---|
| OPcache is off, which is the default on the command line. | PHP runs without its optimizer and without the JIT. | Add `-d opcache.enable_cli=1`, or set it in `runner.php_config`. |
| The OPcache extension is not loaded. | You get no message. Before PHP 8.5, PHP just ignores the `opcache.*` options. | Check it in `build` with `php -d opcache.enable_cli=1 -r 'exit((opcache_get_status(false)["opcache_enabled"] ?? false) ? 0 : 1);'`. |
| The JIT is not set as in production. | The default depends on the PHP version and on `php.ini`. | To turn it on, use `-d opcache.jit=tracing -d opcache.jit_buffer_size=64M`. To turn it off, use `-d opcache.jit=disable`. |
| Xdebug, PCOV or a monitoring extension is loaded. | Your PHP code is much slower, and Xdebug turns off the JIT. | Do not load it, or set `XDEBUG_MODE=off`. Do not use `php -n`, because it also removes OPcache. |
| PHPBench turns off garbage collection. | The result leaves out the cost of cleaning up objects that point to each other. | If your code creates many of these, use your own script with a loop. |
| Laravel keeps sessions, cache and queues in the database. | The tables grow in each round. | Set `SESSION_DRIVER=array CACHE_STORE=array`, and undo your own writes with a transaction. |
| `bench` sets `opcache.preload` or `opcache.file_cache`. | Preload runs each time PHP starts, and the file cache stays from one round to the next. | Do not set them. |

## Profiling

Without the JIT, PHP cannot show the names of your functions. The profile only has `execute_ex` and the built-in C functions.

With the JIT on, add `-d opcache.jit_debug=16`. With `opcache.jit=function`, you see each method as `JIT$Class::method`. With `opcache.jit=tracing`, you only see the parts that run most often.

If production does not use the JIT, you can still turn it on for a separate run to get names. Use `-d opcache.jit=function -d opcache.jit_buffer_size=64M -d opcache.jit_debug=16`. Remember that the JIT changes where the time goes.

## Threads

PHP uses one process and one thread, and PHPBench runs its processes one after the other, so one core is enough. If you use `pcntl_fork`, `parallel`, `amphp/parallel` or Swoole, take the number of workers from a setting.
