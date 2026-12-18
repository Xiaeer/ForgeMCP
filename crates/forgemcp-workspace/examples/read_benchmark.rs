use forgemcp_workspace::{ReadFilesInput, ReadTextInput, SafeFs};
use serde::Serialize;
use serde_json::json;
use std::fs;
use std::hint::black_box;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const SINGLE_FILE_BYTES: usize = 1024 * 1024;
const BATCH_FILE_BYTES: usize = 128 * 1024;
const BATCH_FILE_COUNT: usize = 50;
const WARMUP_RUNS: usize = 3;
const MEASURED_RUNS: usize = 15;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let temporary = std::env::temp_dir().join(format!("forgemcp-read-benchmark-{unique}"));
    let _temporary_guard = TemporaryFixture(temporary.clone());
    let root = temporary.join("project");
    fs::create_dir_all(&root)?;
    fs::write(root.join("single.txt"), text_fixture(SINGLE_FILE_BYTES))?;
    let mut batch_paths = Vec::with_capacity(BATCH_FILE_COUNT);
    for index in 0..BATCH_FILE_COUNT {
        let path = format!("batch-{index:02}.txt");
        fs::write(root.join(&path), text_fixture(BATCH_FILE_BYTES))?;
        batch_paths.push(path);
    }
    let safe_fs = SafeFs::open(&root)?;

    let single = time(|| {
        let result = safe_fs.read_text_file(&ReadTextInput {
            path: "single.txt".to_owned(),
            start_line: None,
            end_line: None,
        })?;
        black_box(result.bytes);
        Ok(())
    })?;
    let mut batches = serde_json::Map::new();
    for count in [1usize, 10, 50] {
        let input = ReadFilesInput {
            paths: batch_paths[..count].to_vec(),
            max_total_bytes: 10 * 1024 * 1024,
        };
        let timing = time(|| {
            let result = safe_fs.read_files(&input)?;
            black_box(result.total_bytes);
            Ok(())
        })?;
        batches.insert(count.to_string(), serde_json::to_value(timing)?);
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "formatVersion": 1,
            "platform": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            "runs": { "warmup": WARMUP_RUNS, "measured": MEASURED_RUNS },
            "single": { "bytes": SINGLE_FILE_BYTES, "timing": single },
            "batch": { "bytesPerFile": BATCH_FILE_BYTES, "timingsByFileCount": batches },
        }))?
    );
    drop(safe_fs);
    Ok(())
}

fn text_fixture(bytes: usize) -> Vec<u8> {
    let mut content = vec![b'x'; bytes];
    content[bytes - 1] = b'\n';
    content
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Timing {
    p50_ms: f64,
    p95_ms: f64,
    samples_ms: Vec<f64>,
}

fn time(
    mut operation: impl FnMut() -> Result<(), Box<dyn std::error::Error>>,
) -> Result<Timing, Box<dyn std::error::Error>> {
    for _ in 0..WARMUP_RUNS {
        operation()?;
    }
    let mut samples = Vec::with_capacity(MEASURED_RUNS);
    for _ in 0..MEASURED_RUNS {
        let started = Instant::now();
        operation()?;
        samples.push(rounded(started.elapsed().as_secs_f64() * 1_000.0));
    }
    let mut sorted = samples.clone();
    sorted.sort_by(f64::total_cmp);
    Ok(Timing {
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
