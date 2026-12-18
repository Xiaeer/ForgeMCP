use forgemcp_workspace::{
    MatchMode, SafeFs, SearchOutputMode, SearchTextInput, run_regex_worker_if_requested,
};
use serde_json::json;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const DIRECTORY_COUNT: usize = 40;
const FILES_PER_DIRECTORY: usize = 40;
const LINES_PER_FILE: usize = 96;
const WARMUP_RUNS: usize = 2;
const MEASURED_RUNS: usize = 7;

#[derive(Clone, Copy)]
struct BenchmarkCase {
    name: &'static str,
    query: &'static str,
    mode: MatchMode,
    pcre2: bool,
}

const CASES: [BenchmarkCase; 4] = [
    BenchmarkCase {
        name: "literal-absent",
        query: "FORGEMCP_ABSENT_NEEDLE",
        mode: MatchMode::Literal,
        pcre2: false,
    },
    BenchmarkCase {
        name: "literal-sparse",
        query: "FORGEMCP_MATCH_",
        mode: MatchMode::Literal,
        pcre2: false,
    },
    BenchmarkCase {
        name: "regex-sparse",
        query: "FORGEMCP_MATCH_[0-9]+",
        mode: MatchMode::Regex,
        pcre2: false,
    },
    BenchmarkCase {
        name: "advanced-regex-sparse",
        query: "(?<=FORGEMCP_MATCH_)[0-9]+",
        mode: MatchMode::Regex,
        pcre2: true,
    },
];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if let Some(exit_code) = run_regex_worker_if_requested() {
        std::process::exit(exit_code);
    }
    let arguments = std::env::args_os().skip(1).collect::<Vec<_>>();
    if arguments.len() == 2 && arguments[0] == "--workspace" {
        return benchmark_existing_workspace(Path::new(&arguments[1]));
    }
    if !arguments.is_empty() {
        return Err("usage: search_benchmark [--workspace <absolute-or-relative-path>]".into());
    }
    let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let temporary = std::env::temp_dir().join(format!("forgemcp-rust-search-benchmark-{unique}"));
    let _temporary_guard = TemporaryFixture(temporary.clone());
    let root = temporary.join("project");
    fs::create_dir_all(&root)?;
    let total_bytes = create_fixture(&root)?;
    let safe_fs = SafeFs::open(&root)?;
    let mut results = serde_json::Map::new();
    let mut fast_regex = None;
    let mut advanced_regex = None;
    for case in CASES {
        let rust = time(|| {
            safe_fs.search_text(&SearchTextInput {
                query: case.query.to_owned(),
                path: ".".to_owned(),
                case_sensitive: true,
                limit: 200,
                cursor: None,
                context_lines: 0,
                include_ignored: true,
                match_mode: case.mode,
                output_mode: SearchOutputMode::Count,
                include_globs: Vec::new(),
                exclude_globs: Vec::new(),
            })?;
            Ok::<_, Box<dyn std::error::Error>>(())
        })?;
        let ripgrep = time(|| run_ripgrep(&root, case))?;
        if case.name != "advanced-regex-sparse"
            && (rust.p50_ms > ripgrep.p50_ms * 2.0 || rust.p95_ms >= 100.0)
        {
            return Err(format!(
                "{} exceeded the search gate: Rust p50 {:.2} ms, rg p50 {:.2} ms, Rust p95 {:.2} ms",
                case.name, rust.p50_ms, ripgrep.p50_ms, rust.p95_ms
            )
            .into());
        }
        if case.name == "regex-sparse" {
            fast_regex = Some((rust.p50_ms, rust.p95_ms));
        } else if case.name == "advanced-regex-sparse" {
            advanced_regex = Some((rust.p50_ms, rust.p95_ms));
        }
        results.insert(
            case.name.to_owned(),
            json!({
                "query": case.query,
                "matchMode": case.mode,
                "rust": rust,
                "ripgrep": ripgrep,
                "rustToRipgrepP50Ratio": rounded(rust.p50_ms / ripgrep.p50_ms),
            }),
        );
    }
    let advanced_to_fast = fast_regex.zip(advanced_regex).map(|(fast, advanced)| {
        json!({
            "p50Ratio": rounded(advanced.0 / fast.0),
            "p95Ratio": rounded(advanced.1 / fast.1),
        })
    });
    if let (Some(fast), Some(advanced)) = (fast_regex, advanced_regex)
        && (advanced.0 > fast.0 * 3.0 || advanced.1 >= 200.0)
    {
        return Err(format!(
            "advanced regex exceeded the search gate: p50 {:.2} ms ({:.2}x fast regex), p95 {:.2} ms",
            advanced.0,
            advanced.0 / fast.0,
            advanced.1
        )
        .into());
    }
    let output = json!({
        "formatVersion": 1,
        "implementation": concat!("ForgeMCP ", env!("CARGO_PKG_VERSION")),
        "platform": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        "fixture": {
            "files": DIRECTORY_COUNT * FILES_PER_DIRECTORY,
            "bytes": total_bytes,
            "directories": DIRECTORY_COUNT,
            "linesPerFile": LINES_PER_FILE,
        },
        "runs": { "warmup": WARMUP_RUNS, "measured": MEASURED_RUNS },
        "advancedToFastRegex": advanced_to_fast,
        "cases": results,
    });
    println!("{}", serde_json::to_string_pretty(&output)?);
    drop(safe_fs);
    Ok(())
}

fn benchmark_existing_workspace(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let safe_fs = SafeFs::open(root)?;
    let timing = time(|| {
        safe_fs.search_text(&SearchTextInput {
            query: "FORGEMCP_BENCHMARK_ABSENT_NEEDLE".to_owned(),
            path: ".".to_owned(),
            case_sensitive: true,
            limit: 200,
            cursor: None,
            context_lines: 0,
            include_ignored: false,
            match_mode: MatchMode::Literal,
            output_mode: SearchOutputMode::Count,
            include_globs: Vec::new(),
            exclude_globs: Vec::new(),
        })?;
        Ok::<_, Box<dyn std::error::Error>>(())
    })?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "workspace": safe_fs.display_root(),
            "case": "literal-absent",
            "timing": timing,
        }))?
    );
    Ok(())
}

struct TemporaryFixture(std::path::PathBuf);

impl Drop for TemporaryFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Timing {
    p50_ms: f64,
    p95_ms: f64,
    samples_ms: Vec<f64>,
}

fn time<F>(mut operation: F) -> Result<Timing, Box<dyn std::error::Error>>
where
    F: FnMut() -> Result<(), Box<dyn std::error::Error>>,
{
    for _ in 0..WARMUP_RUNS {
        operation()?;
    }
    let mut samples = Vec::with_capacity(MEASURED_RUNS);
    for _ in 0..MEASURED_RUNS {
        let started = Instant::now();
        operation()?;
        samples.push(rounded(started.elapsed().as_secs_f64() * 1000.0));
    }
    let mut sorted = samples.clone();
    sorted.sort_by(f64::total_cmp);
    Ok(Timing {
        p50_ms: sorted[sorted.len() / 2],
        p95_ms: sorted[(sorted.len() * 95).div_ceil(100).saturating_sub(1)],
        samples_ms: samples,
    })
}

fn create_fixture(root: &Path) -> Result<usize, Box<dyn std::error::Error>> {
    let mut total_bytes = 0;
    for directory_index in 0..DIRECTORY_COUNT {
        let directory = root.join(format!("group-{directory_index:02}"));
        fs::create_dir(&directory)?;
        for file_offset in 0..FILES_PER_DIRECTORY {
            let file_index = directory_index * FILES_PER_DIRECTORY + file_offset;
            let content = file_content(file_index);
            total_bytes += content.len();
            fs::write(directory.join(format!("file-{file_offset:02}.ts")), content)?;
        }
    }
    Ok(total_bytes)
}

fn file_content(file_index: usize) -> String {
    let mut lines = (0..LINES_PER_FILE)
        .map(|line_index| {
            let prefix = format!("const field_{line_index:03} = \"");
            format!("{prefix}{}\";", "x".repeat(88 - prefix.len()))
        })
        .collect::<Vec<_>>();
    if file_index.is_multiple_of(80) {
        lines[LINES_PER_FILE / 2] = format!("FORGEMCP_MATCH_{file_index}");
    }
    format!("{}\n", lines.join("\n"))
}

fn run_ripgrep(root: &Path, case: BenchmarkCase) -> Result<(), Box<dyn std::error::Error>> {
    let mut command = Command::new("rg");
    command
        .current_dir(root)
        .args(["--no-heading", "--line-number", "--color", "never"]);
    if case.mode == MatchMode::Literal {
        command.arg("--fixed-strings");
    }
    if case.pcre2 {
        command.arg("--pcre2");
    }
    let status = command.arg(case.query).arg(".").output()?.status;
    if !matches!(status.code(), Some(0 | 1)) {
        return Err(format!("rg failed with status {status}").into());
    }
    Ok(())
}

fn rounded(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}
