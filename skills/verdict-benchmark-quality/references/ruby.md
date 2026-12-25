# Ruby benchmarks (gems, scripts and Rails apps)

Install the gems in `build`, and run a script with a fixed number of iterations in `bench`. If you use benchmark-ips, keep it for yourself and add a second mode to the script for Verdict, as in the [example](#example) below.

## Commands for Verdict

For a gem:

```toml
build = "ruby --version && bundle config set --local path vendor/bundle && bundle install --jobs 4 && ruby bench/gen_corpus.rb"
bench = "ruby bench/wordfreq_bench.rb 20"
```

If the gem has a native extension, compile it at the end of `build`:

```toml
build = "ruby --version && bundle config set --local path vendor/bundle && bundle install --jobs 4 && bundle exec rake compile"
bench = "ruby -Ilib bench/parse_bench.rb 50"
```

For a script or a command-line program that needs no gems, leave `build` empty:

```toml
bench = "ruby --disable-gems bin/mytool fixtures/large.input > /dev/null"
```

For a Rails app:

```toml
build = "ruby --version && bundle config set --local path vendor/bundle && bundle install --jobs 4 && RAILS_ENV=test bin/rails db:prepare && bundle exec bootsnap precompile --gemfile app/ lib/ config/"
bench = "RAILS_ENV=test DISABLE_SPRING=1 ruby script/benchmarks/checkout.rb 300"
```

- Call your script directly. `rake`, `bin/rails runner` and `bundle exec` take time to start, and Verdict would time that too. If the script needs gems, use `ruby -rbundler/setup`.
- Load the code from your repository, with `require_relative "../lib/wordfreq"` or `ruby -Ilib`. A plain `require` can load a gem that is already installed, and then both versions run the same code.
- If your extension is written in Rust with rb_sys, compile it with `RB_SYS_CARGO_PROFILE=release bundle exec rake compile`.

If Bundler stops with "Your Ruby version is X, but your Gemfile specified Y", install that version of Ruby in `build`. Then call `.ruby-local/bin/ruby` in `bench`. For this command, `.ruby-version` must have the full version number:

```sh
git clone --depth 1 https://github.com/rbenv/ruby-build.git /tmp/ruby-build && RUBY_CONFIGURE_OPTS="--enable-yjit --disable-install-doc" /tmp/ruby-build/bin/ruby-build "$(cat .ruby-version)" "$PWD/.ruby-local"
```

For a Rails app, load the app with `require_relative "../../config/environment"`, and note these points:

- It is often easier to use `RAILS_ENV=test` with SQLite. `RAILS_ENV=production` needs `SECRET_KEY_BASE_DUMMY=1` and a database that you create in `build`.
- In `test`, Rails loads all your code at the start only if the `CI` variable is set. Decide which one you want, and set it in `bench`.
- YJIT is on by default from Rails 7.2. From Rails 8.1, it is off in `development` and `test`.

## Benchmark tools

| Tool | How to use it | Good to know |
|---|---|---|
| `benchmark` (`bm`, `realtime`) | Write your own loop with `N.times { ... }`, and read the number with `N = Integer(ARGV[0])`. | `bmbm` does the work twice. From Ruby 4.0, add `gem "benchmark"` to the Gemfile. |
| benchmark-ips | It has no setting for a fixed amount of work. Keep it and add a second mode with a loop. | `iterations:` and the block form with `times` do not change this. |
| [benchmark-driver](https://github.com/benchmark-driver/benchmark-driver) | Set `loop_count: N` in the YAML file, then run `benchmark-driver bench.yml --runner time -o simple`. | Without `loop_count`, it runs for a set time. Do not add `--repeat-count`. |
| [ruby-bench](https://github.com/ruby/ruby-bench) (`run_benchmark`) | `WARMUP_ITRS=5 MIN_BENCH_ITRS=10 MIN_BENCH_TIME=0 OUT_CSV_PATH=/tmp/out.csv ruby benchmarks/NAME.rb` | By default, it runs for at least 10 seconds. |
| [derailed_benchmarks](https://github.com/zombocom/derailed_benchmarks) for Rails | `RAILS_ENV=production TEST_COUNT=2000 WARM_COUNT=200 PATH_TO_HIT=/products bundle exec derailed exec perf:test` | Do not use `perf:ips`, because it runs for a set time. |

For the empty run, use `0` iterations.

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

## Common mistakes

| Mistake | How you notice it | How to fix it |
|---|---|---|
| The script uses `bundler/inline` (`gemfile do ... end`). | Bundler checks or installs the gems in each round. | Move the gems to the Gemfile. |
| YJIT is on for only one version, or is not set as in production. | `RUBY_DESCRIPTION` does not include `+YJIT`. | Add `--yjit` to `bench`, or leave it out for both. Print `RUBY_DESCRIPTION` to stderr to check. |
| The script uses `GC.disable`, or `RUBY_GC_*` variables that production does not have. | The result does not show the real cost of garbage collection. | Remove them. |
| The code creates lazy work that never runs, for example with `Enumerator::Lazy` or an Active Record relation. | The benchmark is impossibly fast. | Call `.to_a` or `.load`, and check the value. |
| A cache returns a saved result, for example `@x` with `\|\|=`, or `Rails.cache`. | Only the first iteration does any work. | Create a new object or clear the cache, unless your users also get the saved result. |
| The bootsnap cache is empty. | The first round is slower. | Run `bootsnap precompile` in `build`. |
| Spring keeps the app running in the background. | The app starts too fast. | Set `DISABLE_SPRING=1`. |
| The database grows. | Later rounds are slower. | Do the work in a transaction, and undo it with `raise ActiveRecord::Rollback`. |
| The code uses `shuffle`, `sample`, Faker or `Time.now`. | The times vary from round to round. | Use fixed values, for example `shuffle(random: Random.new(42))`, `Faker::Config.random = Random.new(42)` or `Time.utc(2024, 1, 1)`. |
| `Gemfile.lock` is not in Git, or the candidate changes it. | The two versions use different gems. | Commit the file. If the change is intended, remember that the result includes it. |

## Profiling

To see the names of your Ruby methods, add `--yjit-perf` to the `ruby` command in `bench`. This also turns on YJIT, and needs Ruby 3.3 or later. For ZJIT in Ruby 4.0 or later, use `--zjit --zjit-perf`. Do not use `--yjit-perf=map`, because it can show the names of the compiler and not of your methods.

Without a JIT, you only see the functions of Ruby itself. In that case, use `vernier` or `stackprof` on your own computer.

If `vm_exec_core` uses a lot of time, your most important code runs in the interpreter and not in the JIT.

## Threads

Only one thread can run Ruby code at a time, so more threads do not make calculations faster. Set `WEB_CONCURRENCY=1 RAILS_MAX_THREADS=1 PARALLEL_WORKERS=1` in `bench`.
