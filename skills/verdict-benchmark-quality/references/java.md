# JVM benchmarks (Java, Kotlin, Scala)

Use JMH, the standard benchmark tool for the JVM. Its normal modes (`thrpt`, `avgt` and `sample`) run for a set time. For Verdict, use the single-shot mode, `-bm ss`, which makes a fixed number of calls. You do not have to change your benchmark classes, because the options in the `bench` command replace the annotations.

## Commands for Verdict

With Maven and the JMH archetype, use these two commands:

```sh
# build
java -version && ./mvnw -B -q -DskipTests package
# bench
java -XX:+UnlockDiagnosticVMOptions -XX:+DumpPerfMapAtExit -jar target/benchmarks.jar 'ParserBench.parseLarge$' -p size=large -bm ss -wi 5 -wbs 20 -i 40 -bs 20 -opi 20 -f 1 -foe true -tu ms
```

For another build tool, keep the options of `bench` and change only the build and the jar.

If the benchmarks are in a Maven module called `benchmarks`, use `-jar benchmarks/target/benchmarks.jar` and this build:

```sh
java -version && ./mvnw -B -q -DskipTests -pl benchmarks -am package
```

With Gradle and the `me.champeau.jmh` plugin, use `-jar build/jmh.jar` and this build:

```sh
java -version && ./gradlew --no-daemon -q jmhJar && cp build/libs/*-jmh.jar build/jmh.jar
```

With Kotlin and kotlinx-benchmark, use `-jar build/jmh.jar` and this build. In a multiplatform project, the task is usually called `jvmBenchmarkJar`.

```sh
java -version && ./gradlew --no-daemon -q -Pkotlin.compiler.execution.strategy=in-process mainBenchmarkJar && cp build/benchmarks/main/jars/*.jar build/jmh.jar
```

With Scala and sbt-jmh, use `-cp "$(cat target/jmh.cp)" org.openjdk.jmh.Main` instead of `-jar`. Save the script below as `bench/jmh-build.sh`, and use `bash bench/jmh-build.sh` as your build. If your project has several modules, write `<project>/Jmh/compile` and `<project>/Jmh/fullClasspath` in it.

```bash
#!/usr/bin/env bash
set -euo pipefail
java -version
sbt -batch -error "Jmh/compile" "export Jmh/fullClasspath" | tail -n 1 > target/jmh.cp.raw
mkdir -p target/jmh-lib; cp_out=""
IFS=: read -ra parts < target/jmh.cp.raw
for p in "${parts[@]}"; do
  case "$p" in
    *.jar) cp "$p" target/jmh-lib/; cp_out+="target/jmh-lib/$(basename "$p"):" ;;
    *) cp_out+="$p:" ;;
  esac
done
echo "${cp_out%:}" > target/jmh.cp
```

If you wrote your own `main` method with a loop, build your project as usual and run it without any JMH options:

```sh
java -Xms1g -Xmx1g -XX:+UseParallelGC -cp target/app.jar com.example.bench.FixedLoop 300
```

- Do not call Maven, Gradle or sbt in `bench`, because they take a long time to start.
- Do not leave a build daemon running after `build`, because it uses memory and CPU time during the benchmark. Use `--no-daemon`, and do not use `mvnd`.
- `bench` must find its jars in the repository, and not in `~/.m2`, `~/.gradle` or `~/.cache/coursier`. The script for sbt copies them for you.

## Benchmark tools

| Tool | How to use it | Good to know |
|---|---|---|
| [JMH](https://github.com/openjdk/jmh) with Maven or Gradle | `-bm ss -wi W -wbs N -i I -bs N -opi N -f 1 -foe true -tu ms` | Set `-wbs`. It is 1 by default, which gives almost no warm-up. `-w` and `-r` have no effect in this mode. |
| [kotlinx-benchmark](https://github.com/Kotlin/kotlinx-benchmark) | Build the `<target>BenchmarkJar` and run it with the JMH options. | Its own `mode` setting only accepts `thrpt` and `avgt`. |
| [sbt-jmh](https://github.com/sbt/sbt-jmh) | `java -cp "$(cat target/jmh.cp)" org.openjdk.jmh.Main` with the JMH options | Do not use `Jmh/run`, because it runs sbt while Verdict measures. |

### Choose the JMH numbers

JMH makes `wi × wbs` calls to warm up, then `i × bs` calls that count. With the command above, that is 5 × 20 = 100 calls to warm up and 40 × 20 = 800 calls after that.

1. Give `-wbs`, `-bs` and `-opi` the same value. Make it so large that one batch takes at least 10 ms.
2. Look at the `# Warmup Iteration` lines in the output. When the times stop falling, the warm-up is long enough.
3. Make at least 3 times as many measured calls as warm-up calls.
4. Check that a round takes 3 to 8 seconds. It needs to be longer than in other languages, because it starts two JVMs.

These options also matter:

- `-foe true` makes JMH fail when your code throws an exception. Without it, JMH reports success.
- `-f 1` runs the benchmark in one new JVM. Do not use `-f 0`, because it ignores `@Fork(jvmArgsAppend=...)` and mixes your code with the code of JMH.
- To run a single case, use its exact name, for example `'ParserBench.parseLarge$'`, and set each `@Param` with `-p name=value`. Every extra case starts another JVM and warms up again.

For the empty run, use the same command with `-wi 0 -i 1 -bs 1`.

Verdict and JMH can disagree, because Verdict includes the warm-up and the JMH score does not. Look at both.

## Example

```java
@State(Scope.Benchmark)
@BenchmarkMode(Mode.AverageTime)
@OutputTimeUnit(TimeUnit.MICROSECONDS)
@Fork(value = 3, jvmArgsAppend = {"-Xms1g", "-Xmx1g", "-XX:+UseParallelGC"})
public class JsonParseBench {
    @Param({"small.json", "large.json"}) String file;
    private String doc;                       // not final: no constant folding

    @Setup(Level.Trial)
    public void load() throws Exception {
        doc = Files.readString(Path.of("bench/data", file));
        int n = Json.parse(doc).size();       // check once; -foe true makes JMH exit 1
        int want = file.equals("large.json") ? 4096 : 12;
        if (n != want) throw new IllegalStateException(file + ": size " + n);
    }

    @Benchmark
    public JsonValue parse() { return Json.parse(doc); }  // JMH consumes the result
}
```

The annotations are for the people who run JMH by hand. The options in `bench` replace them.

## Common mistakes

| Mistake | How you notice it | How to fix it |
|---|---|---|
| The benchmark module uses a released version of your library. | Both versions measure the same code. | Make it depend on the project itself, with `project(":core")` in Gradle or the reactor in Maven. |
| The jar is compiled for a newer Java than the one in `bench`. | You see `UnsupportedClassVersionError`. | Lower the release level of the benchmark module. You can also install the newer JDK in `build` and call it in `bench`. |
| You use JDK 23 or later, where `javac` does not run annotation processors by default. | The jar has no `META-INF/BenchmarkList`. | Add `jmh-generator-annprocess` to `annotationProcessorPaths` of `maven-compiler-plugin`. |
| Your Kotlin classes are final, which is the default. | You see `Benchmark classes should not be final.` | Add `kotlin("plugin.allopen")` with `allOpen { annotation("org.openjdk.jmh.annotations.State") }`. |
| You use `-jvmArgsAppend` on the command line, which replaces the one in `@Fork`. | The heap or garbage collector options are missing. | Put the options before `-jar`. The new JVM gets them too. |
| You do not set the heap size and the garbage collector. | Java chooses them from the memory and the number of cores, so your laptop and Verdict use different ones. | Set `-Xms` and `-Xmx` to the same value, and set the garbage collector that you use in production. |
| You use `-XX:TieredStopAtLevel=1` or `-Xint` to start faster. | You measure code that does not run in production. | Remove them. |
| A `@Benchmark` method has its own loop, or its input is `static final`. | The benchmark is too fast, because the JIT combines the iterations or calculates the result in advance. | Use `-bs` instead of a loop. Read the input from `@State` fields that are not final. |
| `@Setup(Level.Invocation)` does a lot of work. | The setup takes most of the round. | Use `Level.Trial`. If the method changes its input, copy the input in the method. |

## Profiling

To see the names of your Java methods, keep `-XX:+UnlockDiagnosticVMOptions -XX:+DumpPerfMapAtExit` before `-jar`. Without these options, your code shows as `[JIT] tid ...`. They need JDK 17 or later. Remove them for an older JDK, because it does not start with an option that it does not know.

When the JIT inlines a method, its time shows under the method that calls it. Do not turn off inlining in your project to avoid this.

If a lot of the time is in `Interpreter`, the warm-up is too short.

## Threads

JMH uses one thread by default (`-t 1`). Do not use `-t max`.

The JVM chooses the size of its own thread pools from the number of cores. For `ForkJoinPool.commonPool()`, set `-Djava.util.concurrent.ForkJoinPool.common.parallelism=<n>`. For the pools that you create, take the size from a setting.
