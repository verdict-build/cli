//! Reads the time of each benchmark case from the text that a benchmark tool prints.
//!
//! The runner and the CLI use the same copy of this file. The input is one line at a time, so
//! the size of the output has no effect on the memory.
//!
//! Most tools print either one line for each case or a table with a time column. The table
//! reader finds the columns by their titles, so it also reads tables of tools that this file
//! does not name. A program with its own output format can print one JSON line for each case:
//! `{"verdict_case": "parse/large", "ns": 512.5}`. The keys `us`, `ms` and `s` also work.
//! This line can also have `metrics`, or `skipped` with a reason in place of the time.

/// One case from the output.
#[derive(Clone, Debug, PartialEq)]
pub struct CaseTime {
    /// The Go package of the case. Empty for all other tools.
    pub package: String,
    pub name: String,
    /// Nanoseconds for one operation. `None` if the program skipped the case.
    pub ns: Option<f64>,
    /// Why the program skipped the case.
    pub skipped: Option<String>,
    pub metrics: Vec<Metric>,
}

/// One more value of a case, for example its peak memory.
#[derive(Clone, Debug, PartialEq)]
pub struct Metric {
    pub name: String,
    /// Zero or more.
    pub value: f64,
    pub unit: String,
    pub higher_is_better: bool,
}

/// A long line is program data, not a result.
const MAX_LINE_BYTES: usize = 4096;
const MAX_NAME_CHARS: usize = 300;
/// The metrics that a case can have. The documentation gives this number to the customer.
pub const MAX_METRICS: usize = 16;

/// What the last header line said about the rows that follow it.
#[derive(Default)]
enum Table {
    #[default]
    None,
    /// A table with `|` or `│` between the columns.
    Columns(Columns),
    /// The tree of Divan. The names of the open branches, from the root.
    Divan(Vec<String>),
    /// pytest-benchmark: the number of columns after the name, the time column and its unit.
    Pytest {
        columns: usize,
        time: usize,
        unit: f64,
    },
    /// Vitest: the number of columns after the name. The first one is the rate in Hz.
    Vitest { columns: usize },
    /// JMH: the titles of the parameter columns.
    Jmh(Vec<String>),
    /// `Benchmark.bm` of Ruby.
    RubyBm,
    /// Catch2 prints the name of a case on one line and its times on the next line.
    Catch2 { name: String },
}

struct Columns {
    /// The title of a nanobench table. It is the title of the name column.
    title: Option<String>,
    names: Vec<usize>,
    time: usize,
    /// The unit from the title, for cells that have only a number.
    unit: Option<f64>,
}

/// The reader. It keeps only what it needs from earlier lines.
#[derive(Default)]
pub struct CaseLines {
    package: String,
    /// The group of the next cases (mitata and Vitest).
    group: String,
    /// The last line that can be a case name. Criterion puts a long name on its own line.
    pending: String,
    table: Table,
}

impl CaseLines {
    /// Reads one line. Call it for each line of one round, in order.
    pub fn push(&mut self, line: &str) -> Option<CaseTime> {
        if line.len() > MAX_LINE_BYTES {
            return None;
        }
        let line = strip_ansi(line);
        let line = line.trim_end();
        if let Some(case) = json_line(line) {
            // The JSON line has the full name of its case. It ends the output of a Go package.
            self.package.clear();
            return Some(case);
        }
        let found = self.read(line).filter(|(name, _)| !name.is_empty());
        if found.is_none() && !line.trim().is_empty() {
            self.pending = line.trim().to_string();
        }
        found.map(|(name, ns)| CaseTime {
            package: self.package.clone(),
            name: name.chars().take(MAX_NAME_CHARS).collect(),
            ns: Some(ns),
            skipped: None,
            metrics: Vec::new(),
        })
    }

    fn read(&mut self, line: &str) -> Option<(String, f64)> {
        if let Some(package) = line.strip_prefix("pkg: ") {
            self.package = package.trim().to_string();
            return None;
        }
        // Go prints one of these lines after the last case of a package. The next cases can be
        // from another tool.
        if ["PASS", "FAIL"].contains(&line) || line.starts_with("ok  \t") {
            self.package.clear();
        }
        if let Some(found) = go(line)
            .or_else(|| criterion(line, &self.pending))
            .or_else(|| hyperfine(line, &self.pending))
            .or_else(|| google_benchmark(line))
            .or_else(|| pyperf(line))
            .or_else(|| benchmark_js(line))
            .or_else(|| benchmark_ips(line))
        {
            return Some(found);
        }
        if let Some(found) = rust_test_harness(line) {
            return Some(found);
        }
        if let Some((name, ns)) = per_iteration(line) {
            return Some((self.in_group(&name), ns));
        }
        if let Some(group) = group_line(line) {
            self.group = group;
            return None;
        }
        if let Some(table) = header(line) {
            self.table = table;
            return None;
        }
        self.row(line)
    }

    fn in_group(&self, name: &str) -> String {
        if self.group.is_empty() || name.is_empty() {
            name.to_string()
        } else {
            format!("{}/{name}", self.group)
        }
    }

    fn row(&mut self, line: &str) -> Option<(String, f64)> {
        match &mut self.table {
            Table::None => None,
            Table::Columns(columns) => columns.row(line),
            Table::Divan(branches) => divan_row(line, branches),
            Table::Pytest {
                columns,
                time,
                unit,
            } => {
                let words: Vec<&str> = line
                    .split_whitespace()
                    .filter(|w| !in_parentheses(w))
                    .collect();
                let at = words.len().checked_sub(*columns).filter(|n| *n > 0)?;
                Some((words[..at].join(" "), number(words[at + *time])? * *unit))
            }
            Table::Vitest { columns } => {
                let columns = *columns;
                let row = line.trim_start().strip_prefix('·')?;
                let mut words: Vec<&str> = row.split_whitespace().collect();
                while matches!(words.last(), Some(&("fastest" | "slowest"))) {
                    words.pop();
                }
                let at = words.len().checked_sub(columns).filter(|n| *n > 0)?;
                let name = words[..at].join(" ");
                Some((self.in_group(&name), 1e9 / number(words[at])?))
            }
            Table::Jmh(parameters) => jmh_row(line, parameters),
            Table::Catch2 { name } => {
                let words: Vec<&str> = line.split_whitespace().collect();
                if words.len() == 6 && !name.is_empty() {
                    let times: Option<Vec<f64>> = words
                        .chunks(2)
                        .map(|c| Some(number(c[0])? * unit_ns(c[1])?))
                        .collect();
                    // The first line of times has the mean. The next one has the deviation.
                    return Some((std::mem::take(name), times?[0]));
                }
                // `small one    5    360    117 us`: the name, the samples, the iterations.
                let at = words.len().checked_sub(4).filter(|n| *n > 0)?;
                let numbers = words[at..at + 3].iter().all(|w| number(w).is_some());
                if numbers && unit_ns(words[at + 3]).is_some() {
                    *name = words[..at].join(" ");
                }
                None
            }
            Table::RubyBm => {
                let words: Vec<&str> = line.split_whitespace().filter(|w| *w != "(").collect();
                let at = words.len().checked_sub(4).filter(|n| *n > 0)?;
                let real = words[at + 3].strip_suffix(')')?.trim_start_matches('(');
                words[at..at + 3]
                    .iter()
                    .all(|w| w.parse::<f64>().is_ok())
                    .then_some(())?;
                Some((words[..at].join(" "), number(real)? * 1e9))
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// Tables

fn header(line: &str) -> Option<Table> {
    if let Some(cells) = cells(line) {
        let first = cells[0].to_ascii_lowercase();
        if let Some(root) = first.strip_suffix("fastest") {
            let root = cells[0][..root.len()].trim().to_string();
            return Some(Table::Divan(vec![root]));
        }
        return Columns::from_titles(&cells).map(Table::Columns);
    }
    let words: Vec<&str> = line.split_whitespace().collect();
    if let Some(rest) = line.strip_prefix("Name (time in ") {
        let (unit, titles) = rest.split_once(')')?;
        let titles: Vec<&str> = titles
            .split_whitespace()
            .filter(|w| !in_parentheses(w))
            .collect();
        let time = ["Median", "Mean", "Min"]
            .iter()
            .find_map(|t| titles.iter().position(|w| w == t))?;
        return Some(Table::Pytest {
            columns: titles.len(),
            time,
            unit: unit_ns(unit)?,
        });
    }
    if words.first() == Some(&"Benchmark")
        && words.last() == Some(&"Units")
        && words.contains(&"Mode")
    {
        let parameters = words.iter().filter(|w| in_parentheses(w));
        return Some(Table::Jmh(
            parameters.map(|w| w[1..w.len() - 1].to_string()).collect(),
        ));
    }
    if words.starts_with(&["name", "hz"]) {
        return Some(Table::Vitest {
            columns: words.len() - 1,
        });
    }
    if words.starts_with(&["benchmark", "name", "samples", "iterations"]) {
        return Some(Table::Catch2 {
            name: String::new(),
        });
    }
    (words == ["user", "system", "total", "real"]).then_some(Table::RubyBm)
}

/// The cells of a table line. A border line gives `None`.
fn cells(line: &str) -> Option<Vec<&str>> {
    let line = line.trim();
    let bar = if line.contains('│') { '│' } else { '|' };
    if !line.contains(bar) {
        return None;
    }
    // Divan has no bar at the start of a line, so an empty first cell is a border only here.
    let line = if bar == '|' || line.starts_with("│ ") && line.ends_with('│') {
        line.strip_prefix(bar).unwrap_or(line)
    } else {
        line
    };
    let cells: Vec<&str> = line
        .strip_suffix(bar)
        .unwrap_or(line)
        .split(bar)
        .map(str::trim)
        .collect();
    let border = cells
        .iter()
        .all(|c| c.chars().all(|x| "-:=─┼├┤ ".contains(x)));
    (cells.len() >= 2 && !border).then_some(cells)
}

/// Titles of a column with the time of one operation. An earlier title wins, because a median
/// is less sensitive to one slow sample than a mean.
const TIME_TITLES: &[&str] = &[
    "median",
    "latency med",
    "mode",
    "mean",
    "latency avg",
    "time_avg",
    "avg",
    "average",
    "ns/op",
    "time/op",
    "time/iter",
];
/// Titles of columns that do not name the case.
const OTHER_TITLES: &[&str] = &[
    "",
    "(index)",
    "index",
    "iter",
    "iters",
    "iterations",
    "revs",
    "its",
    "mem_peak",
    "samples",
    "runs",
    "min",
    "max",
    "error",
    "stddev",
    "rstdev",
    "op/s",
    "err%",
    "total",
    "throughput",
    "ops/sec",
    "ops/s",
];

impl Columns {
    fn from_titles(cells: &[&str]) -> Option<Columns> {
        // `Latency med (ns)`, `Mean [us]`: the title and the unit.
        let titles: Vec<(String, Option<f64>)> = cells
            .iter()
            .map(|cell| {
                let low = cell.to_ascii_lowercase();
                match low
                    .split_once([' ', '(', '['])
                    .and_then(|_| low.rsplit_once(['(', '[']))
                {
                    Some((title, unit)) => {
                        let unit = unit_ns(unit.trim_end_matches([')', ']']).trim());
                        (
                            if unit.is_some() {
                                title.trim().to_string()
                            } else {
                                low.clone()
                            },
                            unit,
                        )
                    }
                    None => (low, None),
                }
            })
            .collect();
        let time = TIME_TITLES
            .iter()
            .find_map(|t| titles.iter().position(|(title, _)| title == t))?;
        let names_case = |i: &usize| {
            let title = titles[*i].0.as_str();
            !OTHER_TITLES.contains(&title)
                && !TIME_TITLES.contains(&title)
                && !title.starts_with("latency ")
        };
        let mut names: Vec<usize> = (0..time).filter(names_case).collect();
        let mut title = None;
        if names.is_empty() && titles[time].0 == "ns/op" {
            // nanobench puts the name in the last column, below the title of the table.
            let last = cells.len() - 1;
            names = (last > time).then_some(last).into_iter().collect();
            title = Some(cells[last])
                .filter(|t| *t != "benchmark")
                .map(str::to_string);
        }
        let unit = titles[time]
            .1
            .or((titles[time].0 == "ns/op").then_some(1.0));
        (!names.is_empty()).then_some(Columns {
            title,
            names,
            time,
            unit,
        })
    }

    fn row(&self, line: &str) -> Option<(String, f64)> {
        let cells = cells(line)?;
        let ns = time_in(cells.get(self.time)?, self.unit)?;
        let name: Vec<&str> = self
            .names
            .iter()
            .filter_map(|i| cells.get(*i))
            .map(|c| c.trim_matches(['\'', '`', '"']))
            .filter(|c| !c.is_empty())
            .collect();
        let name = name.join(" ");
        Some((
            match &self.title {
                Some(title) if !name.is_empty() => format!("{title}/{name}"),
                _ => name,
            },
            ns,
        ))
    }
}

/// `│  ├─ 10      4.995 ns      │ 5.075 ns      │ 5.054 ns      │ ...`
fn divan_row(line: &str, branches: &mut Vec<String>) -> Option<(String, f64)> {
    let at = line.find(['├', '╰'])?;
    // Each level of the tree is 3 characters wide.
    let depth = line[..at].chars().count() / 3 + 1;
    let rest = line[at..].trim_start_matches(['├', '╰', '─']).trim();
    let mut cells = rest.split('│').map(str::trim);
    let name = cells.next()?.split("  ").next()?.trim().to_string();
    branches.truncate(depth);
    branches.push(name);
    let median = cells.nth(1)?;
    Some((branches.join("/"), time_in(median, None)?))
}

/// `B.avg   1000   avgt   5   809.266 ± 1.2   ns/op`
fn jmh_row(line: &str, parameters: &[String]) -> Option<(String, f64)> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let mode = words
        .iter()
        .position(|w| ["thrpt", "avgt", "sample", "ss"].contains(w))?;
    let (name, values) = words[..mode].split_first()?;
    // `B.avg:gc.alloc.rate` and `B.avg:p0.99` are more data about a case, not cases.
    if name.contains(':') || values.len() != parameters.len() {
        return None;
    }
    let (units, numbers) = words[mode + 1..].split_last()?;
    let score = number(numbers.split(|w| *w == "±").next()?.last()?)?;
    let ns = match units.split_once('/')? {
        (unit, "op") => score * unit_ns(unit)?,
        ("ops", unit) => unit_ns(unit)? / score,
        _ => return None,
    };
    let values = parameters
        .iter()
        .zip(values)
        .filter(|(_, v)| **v != "N/A")
        .map(|(p, v)| format!(" {p}={v}"));
    Some((format!("{name}{}", values.collect::<String>()), ns))
}

// ---------------------------------------------------------------------------------------
// Tools with one line for each case

/// `BenchmarkParse/large-8   2000   512 ns/op   ...`
fn go(line: &str) -> Option<(String, f64)> {
    let mut fields = line.split_whitespace();
    let name = fields.next().filter(|n| n.starts_with("Benchmark"))?;
    fields.next()?.parse::<u64>().ok()?;
    let rest: Vec<&str> = fields.collect();
    let at = rest.iter().position(|f| *f == "ns/op")?;
    Some((name.to_string(), number(rest.get(at.checked_sub(1)?)?)?))
}

/// `{"verdict_case": "parse/large", "ns": 512.5}`, or `"skipped": "reason"` in place of the time.
fn json_line(line: &str) -> Option<CaseTime> {
    let line = line.trim();
    if !line.starts_with('{') || !line.contains("\"verdict_case\"") {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    let short = |text: &str| -> String { text.trim().chars().take(MAX_NAME_CHARS).collect() };
    let name = short(value["verdict_case"].as_str()?);
    let ns = ["ns", "us", "ms", "s"]
        .iter()
        .find_map(|u| Some(value[*u].as_f64()? * unit_ns(u)?))
        .filter(|ns| ns.is_finite() && *ns > 0.0);
    let skipped = match ns {
        Some(_) => None,
        None => Some(short(value["skipped"].as_str()?)).filter(|reason| !reason.is_empty()),
    };
    if name.is_empty() || (ns.is_none() && skipped.is_none()) {
        return None;
    }
    let metrics = value["metrics"].as_object().filter(|_| ns.is_some());
    let metrics = metrics.into_iter().flatten().filter_map(|(name, metric)| {
        Some(Metric {
            name: short(name),
            value: metric["value"]
                .as_f64()
                .filter(|v| v.is_finite() && *v >= 0.0)?,
            unit: short(metric["unit"].as_str().unwrap_or_default()),
            higher_is_better: match metric["better"].as_str() {
                Some("higher") => true,
                Some("lower") | None => false,
                Some(_) => return None,
            },
        })
    });
    Some(CaseTime {
        package: String::new(),
        name,
        ns,
        skipped,
        metrics: metrics.take(MAX_METRICS).collect(),
    })
}

/// `parse/large   time:   [1.01 ms 1.02 ms 1.03 ms]`: the middle value is the estimate.
fn criterion(line: &str, pending: &str) -> Option<(String, f64)> {
    let (before, after) = line.split_once("time:")?;
    let inside = after.trim().strip_prefix('[')?.strip_suffix(']')?;
    let parts: Vec<&str> = inside.split_whitespace().collect();
    if parts.len() != 6 {
        return None;
    }
    let ns = number(parts[2])? * unit_ns(parts[3])?;
    let name = if before.trim().is_empty() {
        pending
    } else {
        before.trim()
    };
    Some((name.to_string(), ns))
}

/// `Benchmark 1: sleep 0.01`, then `  Time (mean ± σ):   10.7 ms ±   0.4 ms   [...]`.
fn hyperfine(line: &str, pending: &str) -> Option<(String, f64)> {
    let line = line.trim_start();
    let after = line
        .strip_prefix("Time (mean ± σ):")
        .or_else(|| line.strip_prefix("Time (abs ≡):"))?;
    let name = pending.strip_prefix("Benchmark ")?.split_once(": ")?.1;
    Some((
        name.trim().to_string(),
        time_in(after.split('[').next()?, None)?,
    ))
}

/// `BM_Parse/64   512 ns   511 ns   1000000`: the first time is wall-clock time.
fn google_benchmark(line: &str) -> Option<(String, f64)> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() < 6 {
        return None;
    }
    let ns = number(parts[1])? * unit_ns(parts[2])?;
    parts[3].parse::<f64>().ok()?;
    unit_ns(parts[4])?;
    parts[5].parse::<u64>().ok()?;
    // Rows such as `BM_Parse_mean` repeat the numbers of the case.
    let name = parts[0];
    let repeats = ["_mean", "_median", "_stddev", "_cv"]
        .iter()
        .any(|s| name.ends_with(s));
    (!repeats).then(|| (name.to_string(), ns))
}

/// `parse: Mean +- std dev: 524 ns +- 1 ns`
fn pyperf(line: &str) -> Option<(String, f64)> {
    let (name, after) = line.split_once("Mean +- std dev:")?;
    let name = name.trim().trim_end_matches(':');
    let ns = time_in(after.split("+-").next()?, None)?;
    Some((
        if name.is_empty() { "timeit" } else { name }.to_string(),
        ns,
    ))
}

/// `parse x 10,476,581 ops/sec ±2.12% (5 runs sampled)`
fn benchmark_js(line: &str) -> Option<(String, f64)> {
    let (before, _) = line.split_once(" ops/sec ±")?;
    let (name, rate) = before.rsplit_once(" x ")?;
    Some((name.trim().to_string(), 1e9 / number(rate.trim())?))
}

/// `   parse    188.503k (± 0.0%) i/s    (5.30 μs/i) -     56.592k in   0.300217s`
fn benchmark_ips(line: &str) -> Option<(String, f64)> {
    let (before, after) = line.split_once("(±")?;
    after.split_once("%)")?.1.trim_start().strip_prefix("i/s")?;
    let (name, rate) = before.trim().rsplit_once(char::is_whitespace)?;
    let digits = rate.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let scale = match &rate[digits.len()..] {
        "" => 1.0,
        "k" => 1e3,
        "M" => 1e6,
        "B" => 1e9,
        "T" => 1e12,
        _ => return None,
    };
    Some((name.trim().to_string(), 1e9 / (number(digits)? * scale)))
}

/// The test harness of Rust: `test parse ... bench:       1,234 ns/iter (+/- 56)`.
fn rust_test_harness(line: &str) -> Option<(String, f64)> {
    let (name, after) = line.strip_prefix("test ")?.split_once("... bench:")?;
    let (time, _) = after.split_once("/iter")?;
    Some((name.trim().to_string(), time_in(time, None)?))
}

/// mitata: `parse   87.06 ns/iter  85.04 ns █`
fn per_iteration(line: &str) -> Option<(String, f64)> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let at = words.iter().position(|w| w.ends_with("/iter"))?;
    let ns = number(words[at.checked_sub(1)?])? * unit_ns(words[at].strip_suffix("/iter")?)?;
    Some((words[..at - 1].join(" "), ns))
}

/// The group of the next cases: `• group` of mitata, ` ✓ parse.bench.ts > group 736ms` of Vitest.
fn group_line(line: &str) -> Option<String> {
    let line = line.trim_start();
    if let Some(group) = line.strip_prefix("• ") {
        return Some(group.trim().to_string());
    }
    let file = line.strip_prefix("✓ ")?;
    let group = file.split_once(" > ").map_or("", |(_, group)| group);
    let is_time = |w: &str| w.trim_end_matches(['m', 's']).parse::<f64>().is_ok();
    Some(match group.rsplit_once(' ') {
        Some((group, last)) if is_time(last) => group.trim().to_string(),
        _ => group.trim().to_string(),
    })
}

// ---------------------------------------------------------------------------------------
// Numbers and units

pub fn unit_ns(unit: &str) -> Option<f64> {
    Some(match unit {
        "ps" => 1e-3,
        "ns" => 1.0,
        "us" | "µs" | "μs" => 1e3,
        "ms" => 1e6,
        "s" | "sec" => 1e9,
        _ => return None,
    })
}

/// A number above zero. `1,234.5` has a thousands separator.
fn number(raw: &str) -> Option<f64> {
    raw.replace(',', "")
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.0)
}

/// The first time in a cell: `790.599 ns`, `0.370μs`, `'130.00 ± 1.00'` with a unit from the title.
fn time_in(cell: &str, unit: Option<f64>) -> Option<f64> {
    let cell = cell.trim().trim_matches(['\'', '`', '"', '*']).trim();
    let end = cell
        .find(|c: char| !c.is_ascii_digit() && c != '.' && c != ',')
        .unwrap_or(cell.len());
    let value = number(&cell[..end])?;
    let word = cell[end..].split_whitespace().next().unwrap_or("");
    Some(value * unit_ns(word).or(unit)?)
}

fn in_parentheses(word: &str) -> bool {
    word.len() > 2 && word.starts_with('(') && word.ends_with(')')
}

/// Removes color codes (`ESC [ ... letter`).
fn strip_ansi(line: &str) -> std::borrow::Cow<'_, str> {
    if !line.contains('\u{1b}') {
        return line.into();
    }
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
        } else if chars.next() == Some('[') {
            let _ = chars.by_ref().find(|c| c.is_ascii_alphabetic());
        }
    }
    out.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn check(output: &str, want: &[(&str, f64)]) {
        let mut lines = CaseLines::default();
        let found: Vec<CaseTime> = output.lines().filter_map(|l| lines.push(l)).collect();
        let names: Vec<&str> = found.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, want.iter().map(|w| w.0).collect::<Vec<_>>());
        for (case, (name, ns)) in found.iter().zip(want) {
            let got = case.ns.unwrap();
            assert!((got / ns - 1.0).abs() < 1e-3, "{name}: {got} is not {ns}");
        }
    }

    // The outputs below are from real runs of each tool, with fewer columns or rows in some. The
    // `tree::get` line of the Rust test harness has the form for a time above 1,000 ns.

    #[test]
    fn divan() {
        check(
            "Timer precision: 20 ns
dv            fastest       │ slowest       │ median        │ mean          │ samples │ iters
├─ plain      801.2 ns      │ 806.2 ns      │ 803.7 ns      │ 803.9 ns      │ 100     │ 400
├─ sized                    │               │               │               │         │
│  ├─ 10      4.995 ns      │ 5.075 ns      │ 5.054 ns      │ 5.041 ns      │ 100     │ 51200
│  ╰─ 1000    801.2 ns      │ 806.2 ns      │ 803.7 ns      │ 803.2 ns      │ 100     │ 400
╰─ inner                    │               │               │               │         │
   ╰─ nested  80.14 µs      │ 88.68 µs      │ 80.17 µs      │ 80.32 µs      │ 100     │ 100",
            &[
                ("dv/plain", 803.7),
                ("dv/sized/10", 5.054),
                ("dv/sized/1000", 803.7),
                ("dv/inner/nested", 80_170.0),
            ],
        );
    }

    #[test]
    fn criterion_with_a_long_name() {
        check(
            "Benchmarking grp/small: Analyzing
grp/small               time:   [71.967 ns 71.973 ns 71.980 ns]
Benchmarking grp/a_very_long_case_name_for_wrapping: Analyzing
grp/a_very_long_case_name_for_wrapping
                        time:   [797.94 ns 798.12 ns 798.29 ns]
                        thrpt:  [6.2634 Melem/s 6.2647 Melem/s 6.2661 Melem/s]",
            &[
                ("grp/small", 71.973),
                ("grp/a_very_long_case_name_for_wrapping", 798.12),
            ],
        );
    }

    #[test]
    fn tinybench() {
        check(
            "┌─────────┬─────────────┬──────────────────┬───────────────────┬────────────────────────┬─────────┐
│ (index) │ Task name   │ Latency avg (ns) │ Latency med (ns)  │ Throughput avg (ops/s) │ Samples │
├─────────┼─────────────┼──────────────────┼───────────────────┼────────────────────────┼─────────┤
│ 0       │ 'small one' │ '164.44 ± 2.06%' │ '130.00 ± 1.00'   │ '6998557 ± 0.08%'      │ 304070  │
│ 1       │ 'big'       │ '502340 ± 0.15%' │ '501968 ± 3230.5' │ '1991 ± 0.15%'         │ 100     │
└─────────┴─────────────┴──────────────────┴───────────────────┴────────────────────────┴─────────┘",
            &[("small one", 130.0), ("big", 501_968.0)],
        );
    }

    #[test]
    fn mitata_with_groups() {
        check(
            "benchmark                   avg (min … max) p75 / p99    (min … top 1%)
• grp
small one                     87.06 ns/iter  85.04 ns █
                     (85.04 ns … 502.18 ns)  90.09 ns █
big                          486.52 µs/iter 505.24 µs  ▆              ▅▅█",
            &[("grp/small one", 87.06), ("grp/big", 486_520.0)],
        );
    }

    #[test]
    fn benchmark_js_and_the_rust_test_harness() {
        check(
            "small one x 10,476,581 ops/sec ±2.12% (5 runs sampled)
test tree::get ... bench:       1,234 ns/iter (+/- 56)
test get ... bench:         152.20 ns/iter (+/- 0.47)",
            &[("small one", 95.451), ("tree::get", 1234.0), ("get", 152.2)],
        );
    }

    #[test]
    fn pytest_benchmark_with_and_without_the_ratio_to_the_best() {
        check(
            "Name (time in ns)                   Min                        Max                       Mean                StdDev                     Median                   IQR            Outliers             OPS            Rounds  Iterations
------------------------------------------------------------------------------------------
test_small                     556.0000 (1.0)           2,190.1000 (1.0)             560.7337 (1.0)         34.0037 (1.0)             558.1000 (1.0)          2.1000 (1.0)      144;2025  1,783,378.2 (1.0)       90001        10
test_sized[1000000]     11,499,968.0000 (>1000.0)  11,512,511.0000 (>1000.0)  11,505,662.6000 (>1000.0)  4,575.8343 (134.57)   11,505,969.0000 (>1000.0)  5,052.0000 (>1000.0)       1;0         86.9 (0.00)          5         1
------------------------------------------------------------------------------------------
Name (time in us)     Min     Max    Mean  StdDev  Median     IQR  Outliers  OPS (Kops/s)  Rounds  Iterations
test_one           1.5000  9.0000  1.7000  0.1000  1.6000  0.0100     10;20      588.2000    9000           1",
            &[("test_small", 558.1), ("test_sized[1000000]", 11_505_969.0), ("test_one", 1600.0)],
        );
    }

    #[test]
    fn vitest_keeps_the_group_and_the_next_tool_does_not_get_it() {
        check(
            " RUN  v3.2.7 /work/side/repo/js
 ✓ v.bench.js > grp 736ms
     name                 hz     min     max    mean     p75     p99    p995    p999     rme  samples
   · small one  5,716,115.43  0.0001  1.9469  0.0002  0.0001  0.0004  0.0005  0.0008  ±7.72%   285806
   · big            2,239.86  0.4442  0.4562  0.4465  0.4476  0.4552  0.4562  0.4562  ±0.12%      112
 BENCH  Summary
  small one - v.bench.js > grp
    2552.00x faster than big
test get ... bench:         152.20 ns/iter (+/- 0.47)",
            &[
                ("grp/small one", 174.94),
                ("grp/big", 446_456.0),
                ("get", 152.2),
            ],
        );
    }

    #[test]
    fn catch2() {
        check(
            "benchmark name                       samples       iterations    est run time
                                     mean          low mean      high mean
                                     std dev       low std dev   high std dev
-------------------------------------------------------------------------------
small one                                        5           360        117 us 
                                        65.5211 ns    65.4867 ns    65.6161 ns 
                                      0.0629177 ns  0.0108866 ns  0.0830105 ns 
===============================================================================",
            &[("small one", 65.5211)],
        );
    }

    #[test]
    fn pyperf_and_hyperfine() {
        check(
            "...
small one: Mean +- std dev: 524 ns +- 1 ns
Benchmark 1: sleep 0.01
  Time (mean ± σ):      10.7 ms ±   0.4 ms    [User: 0.2 ms, System: 0.2 ms]
  Range (min … max):    10.5 ms …  11.1 ms    3 runs",
            &[("small one", 524.0), ("sleep 0.01", 10.7e6)],
        );
    }

    #[test]
    fn ruby_tools() {
        check(
            "Warming up --------------------------------------
           small one    18.864k i/100ms
Calculating -------------------------------------
           small one    188.503k (± 0.0%) i/s    (5.30 μs/i) -     56.592k in   0.300217s
                 big    193.631 (± 0.0%) i/s    (5.16 ms/i) -     76.000 in   0.392499s
Comparison:
small one:   188503.4 i/s
      big:      193.6 i/s - 973.52x  slower
               user     system      total        real
bm one     0.009449   0.000000   0.009449 (  0.009447)",
            &[
                ("small one", 5305.0),
                ("big", 5_164_462.0),
                ("bm one", 9_447_000.0),
            ],
        );
    }

    #[test]
    fn phpbench_reports() {
        check(
            "+------+-----------+------------+-----+------+------------+-----------+--------------+----------------+
| iter | benchmark | subject    | set | revs | mem_peak   | time_avg  | comp_z_value | comp_deviation |
+------+-----------+------------+-----+------+------------+-----------+--------------+----------------+
| 0    | WorkBench | benchSized | ten | 10   | 459,120b   | 0.900μs   | -1.34σ       | -15.62%        |
+------+-----------+------------+-----+------+------------+-----------+--------------+----------------+
| benchmark | subject    | set | revs | its | mem_peak  | mode      | rstdev |
+-----------+------------+-----+------+-----+-----------+-----------+--------+
| WorkBench | benchSmall |     | 100  | 3   | 458.712kb | 0.393μs   | ±5.31% |
| WorkBench | benchSized | big | 10   | 3   | 2.522mb   | 855.251μs | ±3.66% |",
            &[
                ("WorkBench benchSized ten", 900.0),
                ("WorkBench benchSmall", 393.0),
                ("WorkBench benchSized big", 855_251.0),
            ],
        );
    }

    #[test]
    fn jmh_times_rates_and_parameters() {
        check(
            "Iteration   1: 812.361 ns/op
Benchmark   (n)   Mode  Cnt          Score   Error  Units
B.thr        10  thrpt    2  207441672.261          ops/s
B.avg      1000   avgt    5        809.266 ± 1.200  ns/op
B.avg:gc.alloc.rate  1000  avgt  5  0.001 ± 0.001  MB/sec",
            &[("B.thr n=10", 4.8206), ("B.avg n=1000", 809.266)],
        );
    }

    #[test]
    fn benchmark_dotnet_and_nanobench() {
        check(
            "| Method | N    | Mean       | Error    | StdDev    |
|------- |----- |-----------:|---------:|----------:|
| Work   | 10   |   2.887 ns | 1.634 ns | 0.0036 ns |
| Work   | 1000 | 790.599 ns | 4.096 ns | 0.0091 ns |
|               ns/op |                op/s |    err% |     total | grp
|--------------------:|--------------------:|--------:|----------:|:----------
|                0.80 |    1,247,568,371.50 |    0.0% |      0.01 | `small one`",
            &[
                ("Work 10", 2.887),
                ("Work 1000", 790.599),
                ("grp/small one", 0.8),
            ],
        );
    }

    #[test]
    fn the_json_line_for_any_program() {
        check(
            "{\"verdict_case\": \"parse/large\", \"ms\": 1.5, \"note\": \"x\"}
{\"verdict_case\": \"no time\"}
{\"other\": 1}",
            &[("parse/large", 1.5e6)],
        );
    }

    #[test]
    fn the_json_line_can_have_metrics_or_a_reason_to_skip() {
        let mut lines = CaseLines::default();
        let case = lines
            .push(
                r#"{"verdict_case": "parse", "ns": 5, "metrics": {
                "allocs": {"value": 0}, "bad": {"value": -1}, "wrong": {"value": 1, "better": "x"},
                "rate": {"value": 250.4, "unit": "MB/s", "better": "higher"}}}"#,
            )
            .unwrap();
        let metric = |name: &str, value: f64, unit: &str, higher_is_better: bool| Metric {
            name: name.into(),
            value,
            unit: unit.into(),
            higher_is_better,
        };
        assert_eq!(case.ns, Some(5.0));
        assert_eq!(
            case.metrics,
            [
                metric("allocs", 0.0, "", false),
                metric("rate", 250.4, "MB/s", true)
            ]
        );
        let case = lines
            .push(r#"{"verdict_case": "stream", "skipped": "no streaming API"}"#)
            .unwrap();
        assert_eq!(
            (case.ns, case.skipped.as_deref()),
            (None, Some("no streaming API"))
        );
        assert_eq!(
            lines.push(r#"{"verdict_case": "stream", "skipped": " "}"#),
            None
        );
    }

    #[test]
    fn the_go_package_ends_with_the_output_of_go() {
        for end in ["PASS", "ok  \texample.com/kv\t1.2s"] {
            let mut lines = CaseLines::default();
            lines.push("pkg: example.com/kv");
            assert!(lines.push("BenchmarkGet-8   2000   512 ns/op").is_some());
            lines.push(end);
            let case = lines
                .push("BM_Parse/64   512 ns   511 ns   1000000")
                .unwrap();
            assert_eq!(case.package, "");
        }
        let mut lines = CaseLines::default();
        lines.push("pkg: example.com/kv");
        let case = lines
            .push("{\"verdict_case\": \"py/parse\", \"ns\": 5}")
            .unwrap();
        assert_eq!(
            (case.package.as_str(), case.name.as_str()),
            ("", "py/parse")
        );
    }

    #[test]
    fn go_and_google_benchmark_keep_the_package_and_skip_the_summary_rows() {
        let mut lines = CaseLines::default();
        assert_eq!(lines.push("pkg: example.com/kv"), None);
        let case = lines
            .push("BenchmarkGet-8   2000   512 ns/op   16 B/op")
            .unwrap();
        assert_eq!(
            (case.package.as_str(), case.name.as_str(), case.ns),
            ("example.com/kv", "BenchmarkGet-8", Some(512.0))
        );
        assert!(
            lines
                .push("BM_Parse/64   512 ns   511 ns   1000000")
                .is_some()
        );
        assert_eq!(lines.push("BM_Parse/64_mean   512 ns   511 ns   3"), None);
    }

    #[test]
    fn colors_have_no_effect_and_normal_text_is_not_a_result() {
        check(
            "\u{1b}[32mparse\u{1b}[0m   time:   [1.0 ms 2.0 ms 3.0 ms]",
            &[("parse", 2e6)],
        );
        check(
            "hello 1 2 3
| user | age | city |
| Ann  | 20  | Rome |
listening on port 8080 after 12 ms
=== 5 passed in 0.12s ===
{\"level\":\"info\",\"ms\":12}
a | b │ c",
            &[],
        );
    }
}
