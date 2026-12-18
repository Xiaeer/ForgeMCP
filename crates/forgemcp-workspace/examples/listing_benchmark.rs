use forgemcp_workspace::{ListProjectFilesInput, SafeFs};
use serde_json::json;
use std::fs;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const FILE_COUNT: usize = 50_000;
const WARMUP_RUNS: usize = 2;
const MEASURED_RUNS: usize = 7;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let temporary = std::env::temp_dir().join(format!("forgemcp-listing-benchmark-{unique}"));
    let _temporary_guard = TemporaryFixture(temporary.clone());
    let root = temporary.join("project");
    fs::create_dir_all(&root)?;
    for index in 0..FILE_COUNT {
        fs::write(root.join(format!("file-{index:05}.txt")), [])?;
    }

    let safe_fs = SafeFs::open(&root)?;
    let first_input = ListProjectFilesInput {
        path: ".".to_owned(),
        recursive: true,
        limit: 1,
        cursor: None,
        include_ignored: true,
        include_globs: Vec::new(),
        exclude_globs: Vec::new(),
    };
    for _ in 0..WARMUP_RUNS {
        let page = safe_fs.list_project_files(&first_input)?;
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.scanned_entries, 2);
    }
    let first = time_pages(&safe_fs, &first_input, 2)?;
    if first.p95_ms >= 100.0 {
        return Err(format!(
            "50,000-entry first page exceeded the 100 ms gate: {:.2} ms",
            first.p95_ms
        )
        .into());
    }

    let first_page = safe_fs.list_project_files(&first_input)?;
    let second_input = ListProjectFilesInput {
        cursor: first_page.next_cursor,
        ..first_input.clone()
    };
    let second = time_pages(&safe_fs, &second_input, 2)?;

    let thousand_seed = safe_fs.list_project_files(&ListProjectFilesInput {
        limit: 1_000,
        ..first_input.clone()
    })?;
    let after_thousand_input = ListProjectFilesInput {
        cursor: thousand_seed.next_cursor,
        ..first_input.clone()
    };
    let after_thousand = time_pages(&safe_fs, &after_thousand_input, 2)?;

    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "formatVersion": 1,
            "platform": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            "fixture": { "entries": FILE_COUNT, "shape": "flat" },
            "request": { "path": ".", "recursive": true, "limit": 1, "includeIgnored": true },
            "runs": { "warmup": WARMUP_RUNS, "measured": MEASURED_RUNS },
            "pages": {
                "first": first,
                "second": second,
                "afterSkipping1000": after_thousand,
            },
        }))?
    );
    drop(safe_fs);
    Ok(())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct PageTiming {
    expected_scanned_entries: usize,
    p50_ms: f64,
    p95_ms: f64,
    samples_ms: Vec<f64>,
}

fn time_pages(
    safe_fs: &SafeFs,
    input: &ListProjectFilesInput,
    expected_scanned_entries: usize,
) -> Result<PageTiming, Box<dyn std::error::Error>> {
    let mut samples = Vec::with_capacity(MEASURED_RUNS);
    for _ in 0..MEASURED_RUNS {
        let started = Instant::now();
        let page = safe_fs.list_project_files(input)?;
        samples.push(rounded(started.elapsed().as_secs_f64() * 1_000.0));
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.scanned_entries, expected_scanned_entries);
        assert!(page.truncated);
    }
    let mut sorted = samples.clone();
    sorted.sort_by(f64::total_cmp);
    Ok(PageTiming {
        expected_scanned_entries,
        p50_ms: sorted[sorted.len() / 2],
        p95_ms: sorted[(sorted.len() * 95).div_ceil(100).saturating_sub(1)],
        samples_ms: samples,
    })
}

struct TemporaryFixture(std::path::PathBuf);

impl Drop for TemporaryFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn rounded(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}
