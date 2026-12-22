# Ruby benchmarks (gems, scripts and Rails apps)

## Harnesses

| Harness | Fixed-work setting | Traps |
|---|---|---|
| `benchmark` (`bm`, `bmbm`, `realtime`) | You write the loop: `N.times { ... }`, `N = Integer(ARGV[0])`. `0` gives the empty run. | `bmbm` does the work twice. Ruby 4.0 under Bundler: `require "benchmark"` raises `LoadError` (bundled gem). Add `gem "benchmark"`, or time with `Process.clock_gettime(Process::CLOCK_MONOTONIC)`. |
| benchmark-ips | None. It is time-based. `iterations:` and the `\|times\|` block form do not fix the count. | Keep it for maintainers. Add a fixed-loop mode (Example). |
| benchmark-driver | `loop_count: N` in the YAML. `benchmark-driver bench.yml --runner time -o simple`. No `--repeat-count`. | Without `loop_count`, it calibrates to 3 s. Each job starts a new Ruby process. |
| ruby-bench (`run_benchmark`) | `WARMUP_ITRS=5 MIN_BENCH_ITRS=10 MIN_BENCH_TIME=0 OUT_CSV_PATH=/tmp/out.csv ruby benchmarks/NAME.rb` | The default runs at least 10 s. |
| derailed_benchmarks (Rails) | `RAILS_ENV=production TEST_COUNT=2000 WARM_COUNT=200 PATH_TO_HIT=/products bundle exec derailed exec perf:test` | `perf:ips` is time-based. |
| `rake bench` | Call the script directly: `ruby bench/x.rb 20`. | Rake loads the Rakefile in the timed round. |
| `bin/rails generate benchmark NAME` | Writes a benchmark-ips script in `script/benchmarks/`. Add a fixed mode. | It puts `benchmark-ips` in the `development` and `test` groups. |

## Find existing benchmarks

- `bench/`, `benchmark/`, `script/benchmarks/`; `grep -rnE 'Benchmark\.(ips|bm|bmbm|realtime|measure)|run_benchmark\(|benchmark-driver|derailed'`; `benchmark-ips`, `benchmark_driver`, `derailed_benchmarks` in the Gemfile or gemspec; `bench` tasks in `Rakefile` and `lib/tasks/*.rake`.
- Also read `.ruby-version`, the Gemfile `ruby` line, `ext/` (`extconf.rb`, `Rake::ExtensionTask`, `RbSys::ExtensionTask`), and for Rails: bootsnap in `config/boot.rb`, Spring, `config/database.yml`, `config.yjit`.

## Verdict commands

| Layout | `build` | `bench` |
|---|---|---|
| Pure Ruby gem | `ruby --version && bundle config set --local path vendor/bundle && bundle install --jobs 4 && ruby bench/gen_corpus.rb` | `ruby bench/wordfreq_bench.rb 20` |
| Native extension | same, then `&& bundle exec rake compile` | `ruby -Ilib bench/parse_bench.rb 50` |
| Script or CLI | empty, or the gem install above | `ruby --disable-gems bin/mytool fixtures/large.input > /dev/null` |
| Rails app | `ruby --version && bundle config set --local path vendor/bundle && bundle install --jobs 4 && RAILS_ENV=test bin/rails db:prepare && bundle exec bootsnap precompile --gemfile app/ lib/ config/` | `RAILS_ENV=test DISABLE_SPRING=1 ruby script/benchmarks/checkout.rb 300` |

- **`build` can be empty** for a script that uses only the standard library, with no gems, no extension and no generated input.
- **No `bundle exec` in `bench`.** It added about 90 ms to each start (`-rbundler/setup`: about 40 ms). Use plain `ruby` when the benchmark needs no gems, else `ruby -rbundler/setup`. `--disable-gems` saves about 20 ms more, only when no gems are needed.
- **Install gems into the checkout** with `bundle config set --local path vendor/bundle`. Add `bundle config set --local deployment true` only when `Gemfile.lock` is in Git. Do not use `bundle install --deployment` (Bundler 4 removes it). Do not set `without development test`: benchmark gems are often there.
- **Load the checkout, not an installed gem:** `require_relative "../lib/wordfreq"`, `ruby -Ilib`, or `gemspec` in the Gemfile. A plain `require` can load an installed copy, and then both sides run the same code.
- **Native extensions:** run `rake compile` in `build`, never in `bench`. For rb_sys, use `RB_SYS_CARGO_PROFILE=release bundle exec rake compile`. Locally, a stale `.so` hides a change: run `bundle exec rake clobber compile`.
- **Wrong Ruby version:** Bundler stops with "Your Ruby version is X, but your Gemfile specified Y". Install the needed Ruby in `build`. Do not edit the project's version rule.
  - ruby-build: `git clone --depth 1 https://github.com/rbenv/ruby-build.git /tmp/ruby-build && RUBY_CONFIGURE_OPTS="--enable-yjit --disable-install-doc" /tmp/ruby-build/bin/ruby-build "$(cat .ruby-version)" "$PWD/.ruby-local"`, then call `.ruby-local/bin/ruby`. It needs the libyaml, OpenSSL, zlib and libffi headers, and `rustc` for YJIT. `.ruby-version` must hold a full version (`3.4.8`). It takes minutes: check `max_run_duration_sec`.
  - Docker image: pass `-e BUNDLE_PATH=vendor/bundle` to `docker run`, because the image sets `BUNDLE_APP_CONFIG` and `bundle config set --local` is lost. Use `--network none` in `bench`. Container start (about 0.2 s) is in the round.

**Rails apps:**

1. Load the app with `require_relative "../../config/environment"`. `config/boot.rb` already loads Bundler. Do not use `bin/rails runner`.
2. Set `RAILS_ENV` in the command. `production` needs `SECRET_KEY_BASE_DUMMY=1` and a database that `build` creates; `test` with SQLite is often practical. In `test`, `eager_load` follows `ENV["CI"]`: set `CI` (or not) in the command.
3. Rails 7.2+ enables YJIT at boot (`config.yjit`). From Rails 8.1, the default is on only outside `development` and `test`. Print `Rails.env` and `RubyVM::YJIT.enabled?` to stderr.
4. Boot is often a large share. If the empty run is above 10% and more iterations make the round longer than 10 s, benchmark the class with only `active_support`, or state the share.
5. When boot is the target: `bash -c 'for i in $(seq 10); do ruby -e "require_relative %q(config/environment)" || exit 1; done'`.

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

The fixed mode needs no gems, so `bench` uses plain `ruby`.

## Pitfalls

| Pitfall | Sign | Fix |
|---|---|---|
| `bundler/inline` (`gemfile do ... end`) in the script | Gems resolve, or install from the network, in each round. | Move the gems to the Gemfile. Install them in `build`. |
| The YJIT state differs (`RUBY_YJIT_ENABLE`, `RUBYOPT`, `RubyVM::YJIT.enable`, `config.yjit`), or Ruby has no YJIT | `+YJIT` is missing from `RUBY_DESCRIPTION` on one side. | Set `--yjit` (or no flag) in `bench`. Print `RUBY_DESCRIPTION` to stderr; read it in the run logs. |
| GC variables (`RUBY_GC_HEAP_GROWTH_FACTOR`, `RUBY_GC_MALLOC_LIMIT`, ...) on one machine | Different GC counts. | Same values in `bench`, or none. `RUBY_GC_HEAP_INIT_SLOTS` is deprecated since 3.3: use `RUBY_GC_HEAP_0_INIT_SLOTS` to `_4_`. |
| `GC.disable` around the work | Fewer `gc_*` frames than users get. | Remove it. `GC.start` and `GC.compact` are not needed: the process starts with a new heap. |
| Lazy work: `Enumerator::Lazy`, ActiveRecord relations (`Post.where(...)`) | Impossible speed. | Call `.to_a`, `.load` or `.count`, and check the value. |
| Memoization: `@x \|\|=`, `Rails.cache`, class-level caches | Iterations after the first are free. | New object or cleared cache in each iteration, unless the user call also hits the cache. |
| `rescue => e` around the work | A broken case is fast. | Remove it. |
| Cold bootsnap cache | Round 1 is slower (0.62 s cold, 0.25 s warm boot). | `bootsnap precompile` in `build`. Do not set `DISABLE_BOOTSNAP=1` unless production does. |
| Spring keeps a booted app | Boot is too fast. | `DISABLE_SPRING=1`. |
| The database grows | Later rounds are slower. | Do the work in `ActiveRecord::Base.transaction` and `raise ActiveRecord::Rollback`. |
| Unseeded `rand`, `shuffle`, `sample`, Faker; `Time.now`, `Date.today` | Spread or clusters between rounds. | `rng = Random.new(42)`, `shuffle(random: rng)`, `Faker::Config.random = Random.new(42)`, `Time.utc(2024, 1, 1)`. |
| No committed `Gemfile.lock`, or the candidate changes it | The sides run different gem versions. | Report it as a dependency change. |

## Profiling with perf

- Put `--yjit-perf` (Ruby 3.3+) in `bench` for both sides. It turns on YJIT and frame pointers and writes `/tmp/perf-<pid>.map`. perf then shows `[JIT] fib@lib/x.rb:3` (3.4+). Do not use `--yjit-perf=map`: on 3.4 it shows code-generation names. ZJIT (4.0+, experimental): `--zjit --zjit-perf`.
- Without a JIT, perf shows only VM functions. A large `vm_exec_core` share means that the hot code ran in the interpreter (YJIT off, run too short, or not compiled). A large `gc_*` share means allocations: count them with `GC.stat(:total_allocated_objects)` before and after the work.
- `libruby` must not be stripped: `file -L "$(ruby -e 'c = RbConfig::CONFIG; print File.join(c["libdir"], c["LIBRUBY_SO"])')"`. Some distribution packages strip it.
- For Ruby method names in the interpreter, maintainers use vernier (Ruby 3.3+) or stackprof locally: `vernier run -- ruby bench/wordfreq_bench.rb 20`.

## Threads

The GVL lets one thread run Ruby code at a time, so threads do not speed up CPU-bound Ruby. Set `WEB_CONCURRENCY=1 RAILS_MAX_THREADS=1 PARALLEL_WORKERS=1` in `bench`, not `Etc.nprocessors`. Keep `RUBY_MN_THREADS` and `RUBY_MAX_CPU` the same on both sides.

## Maintainer comparison

- Run the benchmark-ips mode in a baseline worktree and in the checkout. A difference smaller than the deviation is noise.
- Ruby versions or YJIT on and off: `benchmark-driver bench.yml -e "interp::$(command -v ruby)" -e "yjit::$(command -v ruby) --yjit"`. Library commits in a Rails app: `SHAS_TO_TEST="<sha1>,<sha2>" bundle exec derailed exec perf:library`.
- In CI tests, run `ruby bench/wordfreq_bench.rb 1` so that the result checks run.

## Sources

- YJIT documentation (`--yjit-perf`, options): https://github.com/ruby/ruby/blob/master/doc/jit/yjit.md
- benchmark-ips: https://github.com/evanphx/benchmark-ips
- benchmark-driver: https://github.com/benchmark-driver/benchmark-driver
- ruby-bench harness: https://github.com/ruby/ruby-bench
- derailed_benchmarks: https://github.com/zombocom/derailed_benchmarks
