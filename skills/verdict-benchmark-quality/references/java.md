# JVM benchmarks (Java, Kotlin, Scala)

## Harnesses

JMH is the standard harness. Its modes `thrpt`, `avgt` and `sample` run for a fixed time. Only `-bm ss` (single shot) with batch sizes does fixed work.

| Harness | Fixed-work setting | Traps |
|---|---|---|
| [JMH](https://github.com/openjdk/jmh) (Maven, Gradle) | `-bm ss -wi W -wbs N -i I -bs N -opi N -f 1 -foe true -tu ms` | `-wbs` defaults to 1: without it, warm-up is only `W` calls. `-w` and `-r` have no effect. |
| [kotlinx-benchmark](https://github.com/Kotlin/kotlinx-benchmark) | Build the `<target>BenchmarkJar` and run it with the JMH flags. | Its `mode` setting accepts only `thrpt` and `avgt`. |
| [sbt-jmh](https://github.com/sbt/sbt-jmh) | `java -cp "$(cat target/jmh.cp)" org.openjdk.jmh.Main` with the JMH flags. | `Jmh/run` runs sbt in the round. |
| Fixed-loop `main` | An iteration count as argument. | |

- Select one case with an anchored regex (`'ParserBench.parseLarge$'`) and `-p name=value` for each `@Param`. Each extra case adds a JVM start and a warm-up.
- The fork makes `wi × wbs + i × bs` calls. Give `-wbs`, `-bs` and `-opi` the same value, so large that one batch takes at least 10 ms.
- The warm-up is long enough when the `# Warmup Iteration` times stop falling. Make at least 3 times as many measured calls.
- Make a round 3 to 8 seconds long, because it includes two JVM starts.
- `-foe true` is necessary. Without it, JMH exits 0 after an exception.
- Use `-f 1`. `-f 0` ignores `@Fork(jvmArgsAppend=...)` and shares the JIT profile with the harness.
- Empty run: the same command with `-wi 0 -i 1 -bs 1`.
- The round includes the warm-up and the JMH score does not, so Verdict and JMH can disagree. Look at both.

## Verdict commands

Maven, with the JMH archetype:

```sh
# build
java -version && ./mvnw -B -q -DskipTests package
# bench
java -XX:+UnlockDiagnosticVMOptions -XX:+DumpPerfMapAtExit -jar target/benchmarks.jar 'ParserBench.parseLarge$' -p size=large -bm ss -wi 5 -wbs 20 -i 40 -bs 20 -opi 20 -f 1 -foe true -tu ms
```

The other layouts use the same `bench` flags with another jar:

| Layout | `build` | Jar or class path in `bench` |
|---|---|---|
| Maven, module `benchmarks` | `java -version && ./mvnw -B -q -DskipTests -pl benchmarks -am package` | `-jar benchmarks/target/benchmarks.jar` |
| Gradle, `me.champeau.jmh` | `java -version && ./gradlew --no-daemon -q jmhJar && cp build/libs/*-jmh.jar build/jmh.jar` | `-jar build/jmh.jar` |
| Kotlin, kotlinx-benchmark | `java -version && ./gradlew --no-daemon -q -Pkotlin.compiler.execution.strategy=in-process mainBenchmarkJar && cp build/benchmarks/main/jars/*.jar build/jmh.jar` | `-jar build/jmh.jar` |
| Scala, sbt-jmh | `bash bench/jmh-build.sh` (below) | `-cp "$(cat target/jmh.cp)" org.openjdk.jmh.Main` |
| Fixed-loop `main` | The build of the project. | `-Xms1g -Xmx1g -XX:+UseParallelGC -cp target/app.jar com.example.bench.FixedLoop 300` (no JMH flags) |

- Do not call Maven, Gradle or sbt in `bench`. Do not leave a daemon running after `build`: use `--no-daemon`, and do not use `mvnd`.
- For Kotlin Multiplatform, the task is usually `jvmBenchmarkJar`.
- `bench` must read its jars from the checkout, not from `~/.m2`, `~/.gradle` or `~/.cache/coursier`. For sbt, this script copies them. In a multi-project build, write `<project>/Jmh/compile` and `<project>/Jmh/fullClasspath`.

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

The annotations are for maintainers. The flags in `bench` replace them.

## Pitfalls

| Pitfall | Sign | Fix |
|---|---|---|
| The benchmark module depends on a released artifact. | Both sides measure the same code. | Depend on the project's own module (`project(":core")`, or the Maven reactor). |
| The jar is compiled for a newer JDK than the `java` in `bench`. | `UnsupportedClassVersionError` | Lower the release level of the benchmark module, or install that JDK in `build` and call it in `bench`. |
| JDK 23 or later: `javac` runs no annotation processor by default. | The jar has no `META-INF/BenchmarkList`. | Add `jmh-generator-annprocess` to `annotationProcessorPaths` of `maven-compiler-plugin`. |
| Kotlin classes are final. | `Benchmark classes should not be final.` | `kotlin("plugin.allopen")` with `allOpen { annotation("org.openjdk.jmh.annotations.State") }` |
| `-jvmArgsAppend` on the command line replaces the one in `@Fork`. | Heap or GC flags are missing in the fork. | Put the flags before `-jar`: the fork inherits them. |
| The default heap and collector depend on memory and CPU count. | A laptop and a 1-core run use different collectors. | Set `-Xms` equal to `-Xmx`, and set the collector that production uses. |
| `-XX:TieredStopAtLevel=1` or `-Xint` | Shorter start, but production does not run this code. | Remove them. |
| A loop in a `@Benchmark` method, or a `static final` input | The JIT merges or folds the work. | Use `-bs`. Read inputs from non-final `@State` fields. |
| `@Setup(Level.Invocation)` does much work. | Setup uses most of the round. | Use `Level.Trial`. If the method changes the input, copy it in the method. |

## Profiling

- Keep `-XX:+UnlockDiagnosticVMOptions -XX:+DumpPerfMapAtExit` (JDK 17 or later) before `-jar`. The fork inherits them. Without them, Java code shows as `[JIT] tid ...`. Remove both flags for an older JDK, because it does not start with an unknown flag.
- An inlined method shows as its caller. Do not disable inlining in project code.
- A large `Interpreter` share means that the warm-up is too short.

## Threads

JMH uses one thread (`-t 1`). Do not use `-t max`. The JVM sizes its GC and JIT threads and `ForkJoinPool.commonPool()` from the CPU count. Set `-Djava.util.concurrent.ForkJoinPool.common.parallelism=<n>`, and take other pool sizes from a setting.
