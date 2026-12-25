# Ruby benchmarks (gems, scripts and Rails apps)

## Harnesses

| Harness | Fixed-work setting | Traps |
|---|---|---|
| `benchmark` (`bm`, `realtime`) | Your own loop: `N.times { ... }` with `N = Integer(ARGV[0])`. Empty run: `0`. | `bmbm` does the work twice. From Ruby 4.0, add `gem "benchmark"` to the Gemfile. |
| benchmark-ips | None. Keep it for maintainers and add a fixed-loop mode. | `iterations:` and the `\|times\|` block form do not fix the count. |
| [benchmark-driver](https://github.com/benchmark-driver/benchmark-driver) | `loop_count: N` in the YAML, then `benchmark-driver bench.yml --runner time -o simple` | Without `loop_count`, it runs for a target time. Do not add `--repeat-count`. |
| [ruby-bench](https://github.com/ruby/ruby-bench) (`run_benchmark`) | `WARMUP_ITRS=5 MIN_BENCH_ITRS=10 MIN_BENCH_TIME=0 OUT_CSV_PATH=/tmp/out.csv ruby benchmarks/NAME.rb` | The default runs for at least 10 s. |
| [derailed_benchmarks](https://github.com/zombocom/derailed_benchmarks) (Rails) | `RAILS_ENV=production TEST_COUNT=2000 WARM_COUNT=200 PATH_TO_HIT=/products bundle exec derailed exec perf:test` | `perf:ips` is time-based. |

## Verdict commands

| Layout | `build` | `bench` |
|---|---|---|
| Gem | `ruby --version && bundle config set --local path vendor/bundle && bundle install --jobs 4 && ruby bench/gen_corpus.rb` | `ruby bench/wordfreq_bench.rb 20` |
| Gem with a native extension | The same, then `&& bundle exec rake compile` | `ruby -Ilib bench/parse_bench.rb 50` |
| Script or command-line program | The gem install, or empty if it needs no gems. | `ruby --disable-gems bin/mytool fixtures/large.input > /dev/null` |
| Rails app | `ruby --version && bundle config set --local path vendor/bundle && bundle install --jobs 4 && RAILS_ENV=test bin/rails db:prepare && bundle exec bootsnap precompile --gemfile app/ lib/ config/` | `RAILS_ENV=test DISABLE_SPRING=1 ruby script/benchmarks/checkout.rb 300` |

- Call the script directly, not with `rake`, `bin/rails runner` or `bundle exec`, because they add start-up time to each round. If the benchmark needs gems, use `ruby -rbundler/setup`. Use `--disable-gems` only when it needs none.
- Load the checkout with `require_relative "../lib/wordfreq"` or `ruby -Ilib`. A plain `require` can load an installed gem, and then both sides run the same code.
- For a Rust extension with rb_sys, compile with `RB_SYS_CARGO_PROFILE=release bundle exec rake compile`.
- If Bundler stops with "Your Ruby version is X, but your Gemfile specified Y", install that Ruby in `build` and call `.ruby-local/bin/ruby` in `bench`. `.ruby-version` must have a full version:

  ```sh
  git clone --depth 1 https://github.com/rbenv/ruby-build.git /tmp/ruby-build && RUBY_CONFIGURE_OPTS="--enable-yjit --disable-install-doc" /tmp/ruby-build/bin/ruby-build "$(cat .ruby-version)" "$PWD/.ruby-local"
  ```

For a Rails app:

- Load the app with `require_relative "../../config/environment"`.
- `RAILS_ENV=production` needs `SECRET_KEY_BASE_DUMMY=1` and a database that `build` creates. `test` with SQLite is often simpler. In `test`, `eager_load` follows the `CI` variable: set it, or not, in `bench`.
- YJIT is on from Rails 7.2. From Rails 8.1, it is off in `development` and `test`.

## Example

```ruby
# frozen_string_literal: true
# Maintainers: bundle exec ruby bench/wordfreq_bench.rb   (benchmark-ips)
# Verdict, CI: ruby bench/wordfreq_bench.rb 20            (20 calls per case; 0 = empty run)
require_relative "../lib/wordfreq"

CORPUS = File.read(File.join(__dir__, "fixtures", "corpus.txt")).freeze # made in build, Random.new(42)
CASES = { # name => [work, expected]
  "count words, 1 MB" => [-> { WordFreq.count(CORPUS).size }, 5000],
  "top 10 words, 1 MB" => [-> { WordFreq.top(CORPUS, 10).first.first }, "w0"],
}.freeze

def check!(name, got, want)
  return if got == want
  warn "FAIL #{name}: got #{got.inspect}, want #{want.inspect}"
  exit 1
end

if ARGV[0]
  n = Integer(ARGV[0])
  CASES.each do |name, (work, want)|
    result = nil
    t0 = Process.clock_gettime(Process::CLOCK_MONOTONIC)
    n.times { result = work.call }
    ms = (Process.clock_gettime(Process::CLOCK_MONOTONIC) - t0) * 1000
    check!(name, result, want) if n.positive?
    printf("%-20s %10.3f ms/op\n", name, ms / [n, 1].max)
  end
else
  require "benchmark/ips"
  Benchmark.ips { |x| CASES.each { |name, (work, want)| check!(name, work.call, want); x.report(name) { work.call } } }
end
```

## Pitfalls

| Pitfall | Sign | Fix |
|---|---|---|
| `bundler/inline` (`gemfile do ... end`) in the script | Bundler resolves or installs gems in each round. | Move the gems to the Gemfile. |
| YJIT is on for one side only, or differs from production. | `+YJIT` is missing from `RUBY_DESCRIPTION`. | Set `--yjit`, or no flag, in `bench`. Print `RUBY_DESCRIPTION` to stderr. |
| `GC.disable`, or `RUBY_GC_*` variables that production does not use | The cost of garbage collection is not real. | Remove them. |
| Lazy work: `Enumerator::Lazy`, Active Record relations | Impossible speed. | Call `.to_a` or `.load`, and check the value. |
| A cache returns the result: `@x \|\|=`, `Rails.cache`. | Iterations after the first are free. | Use a new object or clear the cache, unless real calls also hit the cache. |
| The bootsnap cache is empty. | Round 1 is slower. | Run `bootsnap precompile` in `build`. |
| Spring keeps a booted app. | The boot is too fast. | `DISABLE_SPRING=1` |
| The database grows. | Later rounds are slower. | Do the work in a transaction and `raise ActiveRecord::Rollback`. |
| `shuffle`, `sample`, Faker or `Time.now` | The times vary between rounds. | `shuffle(random: Random.new(42))`, `Faker::Config.random = Random.new(42)`, `Time.utc(2024, 1, 1)` |
| `Gemfile.lock` is not in Git, or the candidate changes it. | The sides run different gem versions. | Commit it, or expect the dependency change in the result. |

## Profiling

- Put `--yjit-perf` (Ruby 3.3 or later) in `bench`. It turns on YJIT and writes the perf map, and the profile then names Ruby methods. Do not use `--yjit-perf=map`, because it can show names of the code generator. For ZJIT (Ruby 4.0 or later): `--zjit --zjit-perf`.
- Without a JIT, the profile shows only functions of the Ruby VM. Use `vernier` or `stackprof` locally to see Ruby methods.
- Much time in `vm_exec_core` means that the hot code runs in the interpreter.

## Threads

Ruby threads do not make CPU-bound Ruby code faster: one thread runs Ruby code at a time. Set `WEB_CONCURRENCY=1 RAILS_MAX_THREADS=1 PARALLEL_WORKERS=1` in `bench`.
