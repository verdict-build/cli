# Benchmarks on the JVM: Java, Kotlin and Scala

JMH is the standard harness. Kotlin (kotlinx-benchmark) and Scala (sbt-jmh) wrap it. Keep JMH. Do not replace it with `System.nanoTime()` loops. One Verdict round is one fresh JVM, so Verdict rounds do the job of JMH forks.

## Harnesses

JMH modes `thrpt`, `avgt` and `sample` run for a fixed time. Only `-bm ss` (single shot) with fixed batch sizes does fixed work. In `-bm ss`, `-w` and `-r` have no effect, and each fork makes `wi × wbs + i × bs` calls.

| Harness | Fixed-work setting | Traps |
|---|---|---|
| JMH (Maven, Gradle) | `-bm ss -wi W -wbs N -i I -bs N -opi N -f 1 -foe true -tu ms` | `-wbs` defaults to 1: without it, warm-up is only `W` calls. |
| JMH, one case | Add an anchored regex (`'Bench.method$'`) and `-p name=value` for each `@Param` | Each matched benchmark and each `@Param` value adds one JVM start and one warm-up. |
| kotlinx-benchmark (JVM) | Run the jar of `<target>BenchmarkJar` with the JMH flags | Its `mode` setting accepts only `thrpt` and `avgt`. |
| sbt-jmh | `java -cp "$(cat target/jmh.cp)" org.openjdk.jmh.Main` with the JMH flags | It makes no uber jar. `Jmh/run` runs sbt in the round. |
| Plain `main` | Iteration count as an argument | No per-call score. Keep a JMH class for maintainers. |

Flag rules:

- `-bs`: each batch at least 10 ms. `-wbs` equal to `-bs`. `-opi` equal to `-bs`, so the printed score is per call.
- `-i`: enough to make the round 3 to 8 s (two JVM starts: harness and fork). Measurement calls (`i × bs`) at least 3 times the warm-up calls (`wi × wbs`). Warm-up is long enough when the `# Warmup Iteration` times stop falling.
- `-foe true` is required. Without it, JMH exits 0 after an exception.
- `-f 1`. `-f 0` runs in the harness JVM, drops `@Fork(jvmArgsAppend=...)` and shares the JIT profile with the harness. The default `-f 5` repeats warm-up five times.
- Empty run: the same command with `-wi 0 -i 1 -bs 1`. It measures JVM starts, class loading, JMH setup and `@Setup`.
- Defaults (5 forks, 5 + 5 iterations of 10 s) take about 500 s for each benchmark and each `@Param` value.
- Warm-up is in the round. If a change makes warm-up slower and the steady state faster, Verdict and the JMH score can disagree. Report both.

## Find existing benchmarks

`org.openjdk.jmh` in `pom.xml`, `build.gradle(.kts)` or `build.sbt`; `@Benchmark`, `@State`; `src/jmh/`; `me.champeau.jmh`; `org.jetbrains.kotlinx.benchmark`; `sbt-jmh` in `project/plugins.sbt`; modules named `benchmarks`, `jmh` or `perf`; `maven-shade-plugin` with `org.openjdk.jmh.Main`.

Then check two points:

1. The benchmark module must depend on the project's own modules (`project(":core")`, Maven reactor), not on a released artifact. Otherwise both sides measure the same code.
2. Read the JDK level (`maven.compiler.release`, `<release>`, `jvmToolchain(...)`, `.java-version`). A toolchain can compile for a newer JDK than the `java` that `bench` runs. The round then fails with `UnsupportedClassVersionError`. Do not let `bench` use a JDK from a build tool cache. Lower the release level of the benchmark module, or tell the user that the run cannot use that JDK.

## Verdict commands

`build` is always needed. Never put `mvn`, `./mvnw`, `gradle`, `./gradlew`, `sbt` or `./gradlew jmh` in `bench`. Use the wrapper when it exists. Copy the jar to a fixed name: the version in the jar name can change. Use `--no-daemon`, and for Kotlin `-Pkotlin.compiler.execution.strategy=in-process`, so that no daemon JVM runs during the rounds. Do not use `mvnd`. `bench` must not read jars from `~/.m2`, `~/.gradle` or `~/.cache/coursier`.

```sh
# Maven, JMH archetype (maven-shade-plugin makes target/benchmarks.jar)
build: java -version && ./mvnw -B -q -DskipTests package
bench: java -XX:+UnlockDiagnosticVMOptions -XX:+DumpPerfMapAtExit -jar target/benchmarks.jar 'ParserBench.parseLarge$' -p size=large -bm ss -wi 5 -wbs 20 -i 40 -bs 20 -opi 20 -f 1 -foe true -tu ms
# Maven, multi-module (-am builds the dependencies from this checkout)
build: java -version && ./mvnw -B -q -DskipTests -pl benchmarks -am package
bench: java -XX:+UnlockDiagnosticVMOptions -XX:+DumpPerfMapAtExit -jar benchmarks/target/benchmarks.jar '<regex>' -bm ss -wi 5 -wbs 20 -i 40 -bs 20 -opi 20 -f 1 -foe true -tu ms
# Gradle, me.champeau.jmh (subproject: :benchmarks:jmhJar)
build: java -version && ./gradlew --no-daemon -q jmhJar && cp build/libs/*-jmh.jar build/jmh.jar
bench: java -XX:+UnlockDiagnosticVMOptions -XX:+DumpPerfMapAtExit -jar build/jmh.jar '<regex>' -bm ss -wi 5 -wbs 20 -i 40 -bs 20 -opi 20 -f 1 -foe true -tu ms
# Kotlin, kotlinx-benchmark (target: main for Kotlin/JVM, usually jvm for multiplatform); bench as Gradle
build: java -version && ./gradlew --no-daemon -q -Pkotlin.compiler.execution.strategy=in-process mainBenchmarkJar && cp build/benchmarks/main/jars/*.jar build/jmh.jar
# Scala, sbt-jmh (script below)
build: bash bench/jmh-build.sh
bench: java -XX:+UnlockDiagnosticVMOptions -XX:+DumpPerfMapAtExit -cp "$(cat target/jmh.cp)" org.openjdk.jmh.Main '<regex>' -bm ss -wi 5 -wbs 20 -i 40 -bs 20 -opi 20 -f 1 -foe true -tu ms
# Plain main (Gradle application plugin: JAVA_OPTS="..." build/install/<name>/bin/<name>)
bench: java -XX:+UnlockDiagnosticVMOptions -XX:+DumpPerfMapAtExit -Xms1g -Xmx1g -XX:+UseParallelGC -cp target/app.jar com.example.bench.FixedLoop 300
```

`bench/jmh-build.sh` copies the sbt class path into `target/` (multi-project: `<project>/Jmh/compile`):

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

Maintainers run `java -jar target/benchmarks.jar JsonParseBench` with the annotation settings. Command-line flags override them.

- Return the result, or take `Blackhole bh` and call `bh.consume(x)` for each value.
- Read inputs from non-final `@State` fields. A `static final` input lets the JIT fold the work.
- Do not write loops in a `@Benchmark` method: the JIT merges the bodies. Use `-bs`.
- Fixed-loop `main`: add each result to a checksum, compare it with a known value, and call `System.exit(1)` when it is wrong.

## Pitfalls

| Pitfall | Sign | Fix |
|---|---|---|
| JDK 23+: `javac` runs no annotation processor by default | Jar has no `META-INF/BenchmarkList` | Add `jmh-generator-annprocess` to `annotationProcessorPaths` of `maven-compiler-plugin` |
| Kotlin classes are final | `Benchmark classes should not be final.` | `kotlin("plugin.allopen")` with `allOpen { annotation("org.openjdk.jmh.annotations.State") }` |
| Command-line `-jvmArgsAppend` replaces `@Fork(jvmArgsAppend=...)`; `-jvmArgs` replaces inherited flags | Heap or GC flags missing in the fork | Put flags before `-jar` (the fork inherits them), or repeat all of them |
| Default heap is a fraction of machine memory | Different GC counts on laptop and Verdict | `-Xms` equal to `-Xmx` |
| Default GC follows CPU count: 1 CPU (or below about 1.8 GB) gives Serial GC, else G1 | Laptop and 1-core run use different collectors | Set the GC that production uses (`-XX:+UseParallelGC`, `UseG1GC`, `UseSerialGC`) |
| `-XX:TieredStopAtLevel=1` or `-Xint` to start faster | Measures C1 or interpreter code (C1 only was 2 times slower) | Do not use them |
| `-XX:+AlwaysPreTouch` with a large heap | Start time grows with heap size | Use it only with a small heap |
| Heavy `@Setup(Level.Invocation)` | Setup time dominates the round | `Level.Trial`; copy the input inside the method if the method changes it |
| Two JMH runs on one `/tmp` | `Another JMH instance might be running` | Run them one after the other. Do not set `-Djmh.ignoreLock=true` |
| AppCDS archive written by a round (`-XX:+AutoCreateSharedArchive`) | Round 1 differs | Create it in `build` with `-XX:ArchiveClassesAtExit`, use `-XX:SharedArchiveFile` in `bench`, only if production uses it and the empty run shows large class loading |
| `-XX:CompileCommand=dontinline` on project code | Changes the measured code | Use `@CompilerControl(DONT_INLINE)` on benchmark helpers only |

## Profiling with perf

- Put `-XX:+UnlockDiagnosticVMOptions -XX:+DumpPerfMapAtExit` (Linux, JDK 17+) before `-jar` in the normal `bench` command. The fork inherits it and writes `/tmp/perf-<pid>.map` at exit. Without it, perf shows `[JIT] tid ... 0x...`. The cost is within noise.
- Code freed before exit stays as hex addresses. Inlined methods show as their caller. Do not disable inlining.
- A large `Interpreter` share means that warm-up is too short.
- Do not add `-XX:+PreserveFramePointer`: Verdict records no call graph. Verdict cannot read async-profiler output. Use both locally.

## Threads

JMH uses `-t 1`. Never use `-t max`. The JVM sizes GC threads, JIT threads, `ForkJoinPool.commonPool()` and the default GC from the CPU count. Set `-Djava.util.concurrent.ForkJoinPool.common.parallelism=N`, and make code that reads `Runtime.availableProcessors()` read a setting. Locally, `-XX:ActiveProcessorCount=N` copies a run with `cores = N`. Do not put it in `bench` unless it equals `cores`.

## Maintainer comparison

Build the jar in two worktrees. Run each in alternating order with `java -jar target/benchmarks.jar <Name> -rf json -rff /tmp/<side>.json` and compare scores with their error bars. `-prof gc` gives `gc.alloc.rate.norm` (bytes per operation, stable across machines). A CI smoke job with `-wi 1 -i 1 -f 1 -foe true` proves that each benchmark runs and checks its result.

## Sources

- JMH and its samples (08 to 13, 26): https://github.com/openjdk/jmh
- Aleksey Shipilëv, "JMH: The Lesser of Two Evils": https://shipilev.net/talks/devoxx-Nov2013-benchmarking.pdf
- kotlinx-benchmark: https://github.com/Kotlin/kotlinx-benchmark
- sbt-jmh: https://github.com/sbt/sbt-jmh
- JDK 23 annotation processing change: https://bugs.openjdk.org/browse/JDK-8321314
