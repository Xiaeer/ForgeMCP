use crate::error::{WorkspaceError, WorkspaceResult};
use crate::model::{
    ContentSearchMatch, CountSearchMatch, FileSearchMatch, ListProjectFilesInput, MAX_FILE_BYTES,
    MAX_REGEX_PATTERN_CHARS, MAX_SEARCH_LINE_CHARS, MAX_SEARCH_RESPONSE_BYTES, MAX_SEARCH_RESULTS,
    MatchMode, REGEX_MATCH_TIMEOUT_MS, SearchOutputMode, SearchPage, SearchResult, SearchTextInput,
    SuggestedRead,
};
use crate::read_cancellation::{ReadCancellation, ReadScope};
use crate::safe_fs::{SafeFs, count_text_lines, search_read_pipeline_width, submit_search_read};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::ops::Bound;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const SEARCH_FILE_COMPLETE_LINE: usize = 9_007_199_254_740_991;
const REGEX_INITIALIZATION_TIMEOUT_MS: u64 = 1_000;
const MAX_REGEX_FRAME_BYTES: usize = MAX_FILE_BYTES * 6 + 4_096;
const MAX_REGEX_RESPONSE_BYTES: usize = 1024 * 1024;
const INTERNAL_REGEX_ARGUMENT: &str = "__forgemcp_internal_regex_worker_v1";

impl SafeFs {
    pub fn search_text(&self, input: &SearchTextInput) -> WorkspaceResult<SearchPage> {
        self.search_text_with_cancellation(input, &ReadCancellation::default())
    }

    pub fn search_text_with_cancellation(
        &self,
        input: &SearchTextInput,
        cancellation: &ReadCancellation,
    ) -> WorkspaceResult<SearchPage> {
        cancellation.check()?;
        let scope = ReadScope::new(cancellation);
        validate_search_input(input)?;
        let fingerprint = search_request_fingerprint(input);
        let cursor =
            decode_search_cursor(input.cursor.as_deref(), input.output_mode, &fingerprint)?;
        let mut matcher = SearchMatcher::new(input, cancellation)?;
        let listing_cursor = cursor.as_ref().map_or(Bound::Unbounded, |cursor| {
            if cursor.line == SEARCH_FILE_COMPLETE_LINE {
                Bound::Excluded(cursor.path.as_str())
            } else {
                Bound::Included(cursor.path.as_str())
            }
        });
        let mut walker = self.start_text_file_search(
            &ListProjectFilesInput {
                path: input.path.clone(),
                recursive: true,
                limit: 2_000,
                cursor: None,
                include_ignored: input.include_ignored,
                include_globs: input.include_globs.clone(),
                exclude_globs: input.exclude_globs.clone(),
            },
            listing_cursor,
            cancellation,
        )?;
        let mut matches = Vec::new();
        let mut response_bytes = 0usize;
        let mut scanned_files = 0usize;

        let stopped_cursor = 'search: loop {
            cancellation.check()?;
            let mut tickets = Vec::with_capacity(search_read_pipeline_width());
            for _ in 0..search_read_pipeline_width() {
                let Some(job) = walker.next_job()? else {
                    break;
                };
                tickets.push(submit_search_read(job, &scope)?);
            }
            if tickets.is_empty() {
                break None;
            }
            for ticket in tickets {
                let Some(file) = ticket.receive()? else {
                    continue;
                };
                scanned_files += 1;
                let total_lines = if matcher.needs_line_count(input.output_mode) {
                    count_text_lines(&file.content, cancellation)?
                } else {
                    0
                };
                let skipped_lines = cursor
                    .as_ref()
                    .filter(|cursor| cursor.path == file.path)
                    .map_or(0, |cursor| cursor.line.min(total_lines));
                let remaining = input.limit.saturating_sub(matches.len());
                let summary_mode = match input.output_mode {
                    SearchOutputMode::Content => SearchSummaryMode::Content(remaining),
                    SearchOutputMode::Files => SearchSummaryMode::Files,
                    SearchOutputMode::Count => SearchSummaryMode::Count,
                };
                let summary = matcher.summarize(
                    &file.content,
                    total_lines,
                    skipped_lines,
                    summary_mode,
                    cancellation,
                )?;
                if summary.count == 0 {
                    continue;
                }

                if input.output_mode == SearchOutputMode::Content {
                    for line in summary.lines {
                        cancellation.check()?;
                        let index = line.index;
                        let result = ContentSearchMatch {
                            path: file.path.clone(),
                            line: index + 1,
                            text: truncate_chars(
                                search_line_text(&file.content[line.start..line.end]),
                                MAX_SEARCH_LINE_CHARS,
                            ),
                            suggested_read: SuggestedRead {
                                path: file.path.clone(),
                                start_line: (index + 1).saturating_sub(20).max(1),
                                end_line: (index + 21).min(total_lines),
                            },
                            before: (input.context_lines > 0).then(|| {
                                let mut before: Vec<_> = file.content[..line.start]
                                    .rsplit_terminator('\n')
                                    .take(input.context_lines)
                                    .map(|line| {
                                        truncate_chars(
                                            search_line_text(line),
                                            MAX_SEARCH_LINE_CHARS,
                                        )
                                    })
                                    .collect();
                                before.reverse();
                                before
                            }),
                            after: (input.context_lines > 0).then(|| {
                                file.content[line.end..]
                                    .split_terminator('\n')
                                    .take(input.context_lines)
                                    .map(|line| {
                                        truncate_chars(
                                            search_line_text(line),
                                            MAX_SEARCH_LINE_CHARS,
                                        )
                                    })
                                    .collect()
                            }),
                        };
                        let result = SearchResult::Content(result);
                        let result_bytes = serde_json::to_vec(&result)
                            .map_err(|_| {
                                WorkspaceError::denied("Search result could not be encoded.")
                            })?
                            .len();
                        if !matches.is_empty()
                            && response_bytes.saturating_add(result_bytes)
                                > MAX_SEARCH_RESPONSE_BYTES
                        {
                            break 'search matches
                                .last()
                                .and_then(|value| content_cursor_from_value(value, &fingerprint));
                        }
                        matches.push(result);
                        response_bytes += result_bytes;
                        if matches.len() >= input.limit {
                            break 'search Some(encode_search_cursor(
                                &file.path,
                                index + 1,
                                input.output_mode,
                                &fingerprint,
                            ));
                        }
                    }
                } else {
                    let result = if input.output_mode == SearchOutputMode::Files {
                        SearchResult::File(FileSearchMatch {
                            path: file.path.clone(),
                        })
                    } else {
                        SearchResult::Count(CountSearchMatch {
                            path: file.path.clone(),
                            matching_lines: summary.count,
                        })
                    };
                    let result_bytes = serde_json::to_vec(&result)
                        .map_err(|_| WorkspaceError::denied("Search result could not be encoded."))?
                        .len();
                    if !matches.is_empty()
                        && response_bytes.saturating_add(result_bytes) > MAX_SEARCH_RESPONSE_BYTES
                    {
                        let last_path = matches
                            .last()
                            .map(search_result_path)
                            .unwrap_or(&file.path)
                            .to_owned();
                        break 'search Some(encode_search_cursor(
                            &last_path,
                            SEARCH_FILE_COMPLETE_LINE,
                            input.output_mode,
                            &fingerprint,
                        ));
                    }
                    matches.push(result);
                    response_bytes += result_bytes;
                    if matches.len() >= input.limit {
                        break 'search Some(encode_search_cursor(
                            &file.path,
                            SEARCH_FILE_COMPLETE_LINE,
                            input.output_mode,
                            &fingerprint,
                        ));
                    }
                }
            }
        };

        drop(scope);
        cancellation.check()?;
        let scan = self.finish_text_file_search(walker)?;
        if let Some(next_cursor) = stopped_cursor {
            return Ok(search_page(
                input.output_mode,
                matches,
                true,
                Some(next_cursor),
                scanned_files,
                scan.scanned_entries,
            ));
        }

        let next_cursor = if scan.truncated {
            scan.last_entry_path.as_ref().map(|path| {
                encode_search_cursor(
                    path,
                    SEARCH_FILE_COMPLETE_LINE,
                    input.output_mode,
                    &fingerprint,
                )
            })
        } else {
            None
        };
        Ok(search_page(
            input.output_mode,
            matches,
            scan.truncated,
            next_cursor,
            scanned_files,
            scan.scanned_entries,
        ))
    }
}

fn validate_search_input(input: &SearchTextInput) -> WorkspaceResult<()> {
    if input.query.is_empty()
        || input.query.chars().count() > MAX_REGEX_PATTERN_CHARS
        || (input.match_mode == MatchMode::Regex && input.query.chars().any(char::is_control))
    {
        return Err(WorkspaceError::denied(format!(
            "Search queries must contain 1 through {MAX_REGEX_PATTERN_CHARS} characters."
        )));
    }
    if input.limit == 0 || input.limit > MAX_SEARCH_RESULTS {
        return Err(WorkspaceError::denied(format!(
            "limit must be an integer from 1 through {MAX_SEARCH_RESULTS}."
        )));
    }
    if input.context_lines > 5 {
        return Err(WorkspaceError::denied(
            "contextLines must be an integer from 0 through 5.",
        ));
    }
    if input.output_mode != SearchOutputMode::Content && input.context_lines != 0 {
        return Err(WorkspaceError::denied(
            "contextLines is available only when outputMode is content.",
        ));
    }
    Ok(())
}

fn search_line_text(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

fn search_lines(content: &str) -> impl Iterator<Item = MatchedLine> + '_ {
    let mut offset = 0;
    content
        .split_inclusive('\n')
        .enumerate()
        .map(move |(index, line)| {
            let start = offset;
            offset += line.len();
            MatchedLine {
                index,
                start,
                end: offset,
            }
        })
}

fn truncate_chars(line: &str, maximum: usize) -> String {
    line.chars().take(maximum).collect()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct SearchCursor {
    fingerprint: String,
    path: String,
    line: usize,
    #[serde(default)]
    output_mode: SearchOutputMode,
}

fn search_request_fingerprint(input: &SearchTextInput) -> String {
    let request = serde_json::json!({
        "query": input.query,
        "path": input.path,
        "caseSensitive": input.case_sensitive,
        "contextLines": input.context_lines,
        "includeIgnored": input.include_ignored,
        "matchMode": input.match_mode,
        "outputMode": input.output_mode,
        "includeGlobs": input.include_globs,
        "excludeGlobs": input.exclude_globs,
    });
    hex::encode(Sha256::digest(
        serde_json::to_vec(&request).expect("search request fingerprint must serialize"),
    ))
}

fn encode_search_cursor(
    path: &str,
    line: usize,
    output_mode: SearchOutputMode,
    fingerprint: &str,
) -> String {
    URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&SearchCursor {
            fingerprint: fingerprint.to_owned(),
            path: path.to_owned(),
            line,
            output_mode,
        })
        .expect("search cursor must serialize"),
    )
}

fn decode_search_cursor(
    cursor: Option<&str>,
    output_mode: SearchOutputMode,
    expected_fingerprint: &str,
) -> WorkspaceResult<Option<SearchCursor>> {
    let Some(cursor) = cursor else {
        return Ok(None);
    };
    if cursor.is_empty()
        || cursor.len() > 4096
        || !cursor
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err(WorkspaceError::denied("Invalid search cursor."));
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(cursor)
        .map_err(|_| WorkspaceError::denied("Invalid search cursor."))?;
    let parsed: SearchCursor = serde_json::from_slice(&bytes)
        .map_err(|_| WorkspaceError::denied("Invalid search cursor."))?;
    if parsed.fingerprint != expected_fingerprint
        || parsed.path.is_empty()
        || parsed.path.contains('\0')
        || parsed.line == 0
        || parsed.output_mode != output_mode
        || (output_mode != SearchOutputMode::Content && parsed.line != SEARCH_FILE_COMPLETE_LINE)
    {
        return Err(WorkspaceError::denied("Invalid search cursor."));
    }
    Ok(Some(parsed))
}

fn content_cursor_from_value(value: &SearchResult, fingerprint: &str) -> Option<String> {
    let SearchResult::Content(value) = value else {
        return None;
    };
    Some(encode_search_cursor(
        &value.path,
        value.line,
        SearchOutputMode::Content,
        fingerprint,
    ))
}

fn search_result_path(value: &SearchResult) -> &str {
    match value {
        SearchResult::Content(value) => &value.path,
        SearchResult::File(value) => &value.path,
        SearchResult::Count(value) => &value.path,
    }
}

fn search_page(
    output_mode: SearchOutputMode,
    matches: Vec<SearchResult>,
    truncated: bool,
    next_cursor: Option<String>,
    scanned_files: usize,
    scanned_entries: usize,
) -> SearchPage {
    SearchPage {
        output_mode,
        matches,
        truncated,
        next_cursor,
        scanned_files,
        scanned_entries,
    }
}

struct LineSummary {
    count: usize,
    lines: Vec<MatchedLine>,
}

struct MatchedLine {
    index: usize,
    start: usize,
    end: usize,
}

enum SearchMatcher {
    Literal(String),
    FastRegex(Regex),
    AdvancedRegex(AdvancedRegexWorker),
}

impl SearchMatcher {
    fn new(input: &SearchTextInput, cancellation: &ReadCancellation) -> WorkspaceResult<Self> {
        cancellation.check()?;
        if input.match_mode == MatchMode::Literal {
            if input.case_sensitive {
                return Ok(Self::Literal(input.query.clone()));
            }
            return RegexBuilder::new(&regex::escape(&input.query))
                .case_insensitive(true)
                .unicode(true)
                .build()
                .map(Self::FastRegex)
                .map_err(|_| WorkspaceError::denied("Search matcher could not be compiled."));
        }
        match RegexBuilder::new(&input.query)
            .case_insensitive(!input.case_sensitive)
            .unicode(true)
            .build()
        {
            Ok(regex) => Ok(Self::FastRegex(regex)),
            Err(_) => AdvancedRegexWorker::spawn(&input.query, input.case_sensitive, cancellation)
                .map(Self::AdvancedRegex),
        }
    }

    fn summarize(
        &mut self,
        content: &str,
        total_lines: usize,
        start_line: usize,
        mode: SearchSummaryMode,
        cancellation: &ReadCancellation,
    ) -> WorkspaceResult<LineSummary> {
        cancellation.check()?;
        if start_line > total_lines {
            return Err(WorkspaceError::denied("Invalid search cursor."));
        }
        match self {
            Self::Literal(query) => {
                summarize_lines(content, start_line, mode, cancellation, |line| {
                    line.contains(query.as_str())
                })
            }
            Self::FastRegex(regex) => {
                summarize_lines(content, start_line, mode, cancellation, |line| {
                    regex.is_match(line)
                })
            }
            Self::AdvancedRegex(worker) => {
                let (max_indexes, count_all) = match mode {
                    SearchSummaryMode::Content(maximum) => (maximum, false),
                    SearchSummaryMode::Files => (0, false),
                    SearchSummaryMode::Count => (0, true),
                };
                let response = worker.match_content(
                    content,
                    total_lines,
                    start_line,
                    max_indexes,
                    count_all,
                    cancellation,
                )?;
                Ok(LineSummary {
                    count: response.count,
                    lines: locate_matching_lines(
                        content,
                        start_line,
                        &response.indexes,
                        cancellation,
                    )?,
                })
            }
        }
    }

    fn needs_line_count(&self, output_mode: SearchOutputMode) -> bool {
        matches!(self, Self::AdvancedRegex(_)) || output_mode == SearchOutputMode::Content
    }
}

#[derive(Clone, Copy)]
enum SearchSummaryMode {
    Content(usize),
    Files,
    Count,
}

fn summarize_lines(
    content: &str,
    start_line: usize,
    mode: SearchSummaryMode,
    cancellation: &ReadCancellation,
    mut is_match: impl FnMut(&str) -> bool,
) -> WorkspaceResult<LineSummary> {
    let mut count = 0;
    let mut lines = Vec::new();
    for line in search_lines(content) {
        if line.index % 256 == 0 {
            cancellation.check()?;
        }
        if line.index < start_line || !is_match(search_line_text(&content[line.start..line.end])) {
            continue;
        }
        count += 1;
        match mode {
            SearchSummaryMode::Content(maximum) => {
                lines.push(line);
                if lines.len() >= maximum {
                    break;
                }
            }
            SearchSummaryMode::Files => break,
            SearchSummaryMode::Count => {}
        }
    }
    cancellation.check()?;
    Ok(LineSummary { count, lines })
}

fn locate_matching_lines(
    content: &str,
    start_line: usize,
    indexes: &[usize],
    cancellation: &ReadCancellation,
) -> WorkspaceResult<Vec<MatchedLine>> {
    cancellation.check()?;
    if indexes.is_empty() {
        return Ok(Vec::new());
    }
    let mut lines = Vec::with_capacity(indexes.len());
    for line in search_lines(content) {
        if line.index % 256 == 0 {
            cancellation.check()?;
        }
        let Some(&relative) = indexes.get(lines.len()) else {
            break;
        };
        let target = start_line.checked_add(relative).ok_or_else(|| {
            WorkspaceError::denied("Regular expression worker returned invalid line indexes.")
        })?;
        if line.index < target {
            continue;
        }
        if line.index != target {
            return Err(WorkspaceError::denied(
                "Regular expression worker returned invalid line indexes.",
            ));
        }
        lines.push(line);
        if lines.len() == indexes.len() {
            break;
        }
    }
    cancellation.check()?;
    if lines.len() != indexes.len() {
        return Err(WorkspaceError::denied(
            "Regular expression worker returned invalid line indexes.",
        ));
    }
    Ok(lines)
}

enum RegexWorkerFrame {
    Initialize {
        pattern: String,
        case_sensitive: bool,
    },
    Match {
        content: String,
        total_lines: usize,
        start_line: usize,
        max_indexes: usize,
        count_all: bool,
    },
}

struct RegexWorkerResponse {
    ok: bool,
    count: usize,
    indexes: Vec<usize>,
}

struct AdvancedRegexWorker {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    responses: mpsc::Receiver<Result<RegexWorkerResponse, ()>>,
    reader: Option<thread::JoinHandle<()>>,
    required_literal: Option<String>,
}

impl AdvancedRegexWorker {
    fn spawn(
        pattern: &str,
        case_sensitive: bool,
        cancellation: &ReadCancellation,
    ) -> WorkspaceResult<Self> {
        cancellation.check()?;
        let executable = std::env::current_exe().map_err(|_| {
            WorkspaceError::denied("Regular expression worker executable is unavailable.")
        })?;
        let mut child = Command::new(executable)
            .arg(INTERNAL_REGEX_ARGUMENT)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| WorkspaceError::denied("Regular expression worker could not start."))?;
        let stdin = child.stdin.take().ok_or_else(|| {
            WorkspaceError::denied("Regular expression worker input is unavailable.")
        })?;
        let mut stdout = child.stdout.take().ok_or_else(|| {
            WorkspaceError::denied("Regular expression worker output is unavailable.")
        })?;
        let (sender, responses) = mpsc::sync_channel(1);
        let reader = thread::Builder::new()
            .name("forgemcp-regex-reader".to_owned())
            .spawn(move || {
                loop {
                    let response = match read_regex_response(&mut stdout) {
                        Ok(Some(response)) => Ok(response),
                        Ok(None) | Err(()) => Err(()),
                    };
                    let failed = response.is_err();
                    // Never block shutdown if a response is pending when the child exits.
                    if sender.try_send(response).is_err() || failed {
                        break;
                    }
                }
            })
            .map_err(|_| {
                let _ = child.kill();
                let _ = child.wait();
                WorkspaceError::denied("Regular expression worker reader could not start.")
            })?;
        let mut worker = Self {
            child,
            stdin: Some(stdin),
            responses,
            reader: Some(reader),
            required_literal: leading_positive_assertion_literal(pattern, case_sensitive),
        };
        write_regex_initialize(worker.stdin_mut()?, pattern, case_sensitive)
            .map_err(|_| WorkspaceError::denied("Regular expression worker input failed."))?;
        let response = worker.receive(REGEX_INITIALIZATION_TIMEOUT_MS, cancellation)?;
        if !response.ok {
            return Err(WorkspaceError::denied(
                "Regular expression syntax is invalid.",
            ));
        }
        Ok(worker)
    }

    fn match_content(
        &mut self,
        content: &str,
        total_lines: usize,
        start_line: usize,
        max_indexes: usize,
        count_all: bool,
        cancellation: &ReadCancellation,
    ) -> WorkspaceResult<RegexWorkerResponse> {
        cancellation.check()?;
        if self
            .required_literal
            .as_ref()
            .is_some_and(|literal| !content.contains(literal))
        {
            return Ok(RegexWorkerResponse {
                ok: true,
                count: 0,
                indexes: Vec::new(),
            });
        }
        write_regex_match(
            self.stdin_mut()?,
            content,
            total_lines,
            start_line,
            max_indexes,
            count_all,
        )
        .map_err(|_| WorkspaceError::denied("Regular expression worker input failed."))?;
        let response = self.receive(REGEX_MATCH_TIMEOUT_MS, cancellation)?;
        if response.ok {
            Ok(response)
        } else {
            Err(WorkspaceError::denied(
                "Regular expression matching failed.",
            ))
        }
    }

    fn stdin_mut(&mut self) -> WorkspaceResult<&mut std::process::ChildStdin> {
        self.stdin.as_mut().ok_or_else(|| {
            WorkspaceError::denied("Regular expression worker input is unavailable.")
        })
    }

    fn receive(
        &mut self,
        timeout_ms: u64,
        cancellation: &ReadCancellation,
    ) -> WorkspaceResult<RegexWorkerResponse> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if cancellation.is_cancelled() {
                self.terminate();
                return Err(WorkspaceError::cancelled());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self
                .responses
                .recv_timeout(remaining.min(Duration::from_millis(10)))
            {
                Ok(Ok(response)) => {
                    cancellation.check()?;
                    return Ok(response);
                }
                Ok(Err(())) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.terminate();
                    return Err(WorkspaceError::denied("Regular expression worker failed."));
                }
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() >= deadline => {
                    self.terminate();
                    return Err(WorkspaceError::denied(
                        "Regular expression exceeded its safety time limit.",
                    ));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    fn terminate(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for AdvancedRegexWorker {
    fn drop(&mut self) {
        self.terminate();
    }
}

fn leading_positive_assertion_literal(pattern: &str, case_sensitive: bool) -> Option<String> {
    if !case_sensitive {
        return None;
    }
    let body_start = if pattern.starts_with("(?<=") {
        4
    } else if pattern.starts_with("(?=") {
        3
    } else {
        return None;
    };
    let bytes = pattern.as_bytes();
    let mut literal = String::new();
    let mut index = body_start;
    let closing = loop {
        let byte = *bytes.get(index)?;
        if byte == b')' {
            break index;
        }
        if byte == b'\\' {
            let escaped = *bytes.get(index + 1)?;
            if !b".^$*+?()[]{}|\\".contains(&escaped) {
                return None;
            }
            literal.push(escaped as char);
            index += 2;
            continue;
        }
        if byte.is_ascii_control() || b".^$*+?([]{}|".contains(&byte) || !byte.is_ascii() {
            return None;
        }
        literal.push(byte as char);
        index += 1;
    };
    if literal.is_empty()
        || bytes
            .get(closing + 1)
            .is_some_and(|byte| matches!(byte, b'?' | b'*' | b'+' | b'{'))
        || contains_top_level_alternation(&pattern[closing + 1..])
    {
        return None;
    }
    Some(literal)
}

fn contains_top_level_alternation(pattern: &str) -> bool {
    let mut escaped = false;
    let mut in_class = false;
    let mut depth = 0usize;
    for byte in pattern.bytes() {
        if escaped {
            escaped = false;
            continue;
        }
        if byte == b'\\' {
            escaped = true;
            continue;
        }
        if in_class {
            in_class = byte != b']';
            continue;
        }
        match byte {
            b'[' => in_class = true,
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b'|' if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

/// Run the private ECMAScript regex worker when the process was invoked with
/// ForgeMCP's unadvertised internal argument. The worker accepts only bounded
/// JSON on stdin and has no project path or command surface.
pub fn run_regex_worker_if_requested() -> Option<i32> {
    let mut arguments = std::env::args_os();
    let _program = arguments.next();
    if arguments.next().as_deref() != Some(std::ffi::OsStr::new(INTERNAL_REGEX_ARGUMENT))
        || arguments.next().is_some()
    {
        return None;
    }
    Some(if run_regex_worker().is_ok() { 0 } else { 1 })
}

fn run_regex_worker() -> Result<(), ()> {
    let _memory_limit =
        forgemcp_platform::constrain_current_regex_worker(32 * 1024 * 1024).map_err(|_| ())?;
    let mut stdin = std::io::stdin().lock();
    let mut stdout = std::io::stdout().lock();
    let Some(RegexWorkerFrame::Initialize {
        pattern,
        case_sensitive,
    }) = read_regex_request(&mut stdin)?
    else {
        return Err(());
    };
    if pattern.is_empty()
        || pattern.chars().count() > MAX_REGEX_PATTERN_CHARS
        || pattern.chars().any(char::is_control)
    {
        return Err(());
    }
    let flags = if case_sensitive { "u" } else { "iu" };
    let expression = match regress::Regex::with_flags(&pattern, flags) {
        Ok(expression) => expression,
        Err(_) => {
            write_regex_response(
                &mut stdout,
                &RegexWorkerResponse {
                    ok: false,
                    count: 0,
                    indexes: Vec::new(),
                },
            )?;
            return Ok(());
        }
    };
    write_regex_response(
        &mut stdout,
        &RegexWorkerResponse {
            ok: true,
            count: 0,
            indexes: Vec::new(),
        },
    )?;
    loop {
        let Some(frame) = read_regex_request(&mut stdin)? else {
            return Ok(());
        };
        let RegexWorkerFrame::Match {
            content,
            total_lines,
            start_line,
            max_indexes,
            count_all,
        } = frame
        else {
            return Err(());
        };
        if content.len() > MAX_FILE_BYTES
            || total_lines > content.len().saturating_add(1)
            || start_line > total_lines
            || max_indexes > MAX_SEARCH_RESULTS
        {
            return Err(());
        }
        let response = evaluate_advanced_regex(
            &expression,
            &content,
            total_lines,
            start_line,
            max_indexes,
            count_all,
        );
        write_regex_response(&mut stdout, &response)?;
    }
}

fn evaluate_advanced_regex(
    expression: &regress::Regex,
    content: &str,
    total_lines: usize,
    start_line: usize,
    max_indexes: usize,
    count_all: bool,
) -> RegexWorkerResponse {
    let mut count = 0;
    let mut indexes = Vec::new();
    for (index, line) in content
        .split('\n')
        .take(total_lines)
        .skip(start_line)
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .enumerate()
    {
        if expression.find(line).is_some() {
            count += 1;
            if indexes.len() < max_indexes {
                indexes.push(index);
            }
            if !count_all && (max_indexes == 0 || indexes.len() >= max_indexes) {
                break;
            }
        }
    }
    RegexWorkerResponse {
        ok: true,
        count,
        indexes,
    }
}

const REGEX_INITIALIZE_FRAME: u8 = 1;
const REGEX_MATCH_FRAME: u8 = 2;

fn write_regex_initialize(
    writer: &mut impl Write,
    pattern: &str,
    case_sensitive: bool,
) -> Result<(), ()> {
    let length = pattern.len().checked_add(2).ok_or(())?;
    if length > MAX_REGEX_FRAME_BYTES || length > u32::MAX as usize {
        return Err(());
    }
    writer
        .write_all(&(length as u32).to_le_bytes())
        .and_then(|()| writer.write_all(&[REGEX_INITIALIZE_FRAME, u8::from(case_sensitive)]))
        .and_then(|()| writer.write_all(pattern.as_bytes()))
        .and_then(|()| writer.flush())
        .map_err(|_| ())
}

fn write_regex_match(
    writer: &mut impl Write,
    content: &str,
    total_lines: usize,
    start_line: usize,
    max_indexes: usize,
    count_all: bool,
) -> Result<(), ()> {
    let total_lines = u32::try_from(total_lines).map_err(|_| ())?;
    let start_line = u32::try_from(start_line).map_err(|_| ())?;
    let max_indexes = u32::try_from(max_indexes).map_err(|_| ())?;
    let length = content.len().checked_add(14).ok_or(())?;
    if length > MAX_REGEX_FRAME_BYTES || length > u32::MAX as usize {
        return Err(());
    }
    writer
        .write_all(&(length as u32).to_le_bytes())
        .and_then(|()| writer.write_all(&[REGEX_MATCH_FRAME]))
        .and_then(|()| writer.write_all(&total_lines.to_le_bytes()))
        .and_then(|()| writer.write_all(&start_line.to_le_bytes()))
        .and_then(|()| writer.write_all(&max_indexes.to_le_bytes()))
        .and_then(|()| writer.write_all(&[u8::from(count_all)]))
        .and_then(|()| writer.write_all(content.as_bytes()))
        .and_then(|()| writer.flush())
        .map_err(|_| ())
}

fn read_regex_request(reader: &mut impl Read) -> Result<Option<RegexWorkerFrame>, ()> {
    let mut length = [0u8; 4];
    let first = reader.read(&mut length[..1]).map_err(|_| ())?;
    if first == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut length[1..]).map_err(|_| ())?;
    let length = u32::from_le_bytes(length) as usize;
    if length == 0 || length > MAX_REGEX_FRAME_BYTES {
        return Err(());
    }
    let mut kind = [0u8; 1];
    reader.read_exact(&mut kind).map_err(|_| ())?;
    match kind[0] {
        REGEX_INITIALIZE_FRAME if length >= 2 => {
            let mut case_sensitive = [0u8; 1];
            reader.read_exact(&mut case_sensitive).map_err(|_| ())?;
            if case_sensitive[0] > 1 {
                return Err(());
            }
            let mut pattern = vec![0u8; length - 2];
            reader.read_exact(&mut pattern).map_err(|_| ())?;
            Ok(Some(RegexWorkerFrame::Initialize {
                pattern: String::from_utf8(pattern).map_err(|_| ())?,
                case_sensitive: case_sensitive[0] == 1,
            }))
        }
        REGEX_MATCH_FRAME if length >= 14 => {
            let mut header = [0u8; 13];
            reader.read_exact(&mut header).map_err(|_| ())?;
            if header[12] > 1 {
                return Err(());
            }
            let mut content = vec![0u8; length - 14];
            reader.read_exact(&mut content).map_err(|_| ())?;
            Ok(Some(RegexWorkerFrame::Match {
                content: String::from_utf8(content).map_err(|_| ())?,
                total_lines: u32::from_le_bytes(header[0..4].try_into().map_err(|_| ())?) as usize,
                start_line: u32::from_le_bytes(header[4..8].try_into().map_err(|_| ())?) as usize,
                max_indexes: u32::from_le_bytes(header[8..12].try_into().map_err(|_| ())?) as usize,
                count_all: header[12] == 1,
            }))
        }
        _ => Err(()),
    }
}

fn write_regex_response(writer: &mut impl Write, response: &RegexWorkerResponse) -> Result<(), ()> {
    let count = u32::try_from(response.count).map_err(|_| ())?;
    let index_count = u32::try_from(response.indexes.len()).map_err(|_| ())?;
    let length = response
        .indexes
        .len()
        .checked_mul(4)
        .and_then(|bytes| bytes.checked_add(9))
        .ok_or(())?;
    if length > MAX_REGEX_RESPONSE_BYTES || length > u32::MAX as usize {
        return Err(());
    }
    writer
        .write_all(&(length as u32).to_le_bytes())
        .and_then(|()| writer.write_all(&[u8::from(response.ok)]))
        .and_then(|()| writer.write_all(&count.to_le_bytes()))
        .and_then(|()| writer.write_all(&index_count.to_le_bytes()))
        .map_err(|_| ())?;
    for index in &response.indexes {
        writer
            .write_all(&u32::try_from(*index).map_err(|_| ())?.to_le_bytes())
            .map_err(|_| ())?;
    }
    writer.flush().map_err(|_| ())
}

fn read_regex_response(reader: &mut impl Read) -> Result<Option<RegexWorkerResponse>, ()> {
    let mut length = [0u8; 4];
    let first = reader.read(&mut length[..1]).map_err(|_| ())?;
    if first == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut length[1..]).map_err(|_| ())?;
    let length = u32::from_le_bytes(length) as usize;
    if !(9..=MAX_REGEX_RESPONSE_BYTES).contains(&length) || !(length - 9).is_multiple_of(4) {
        return Err(());
    }
    let mut header = [0u8; 9];
    reader.read_exact(&mut header).map_err(|_| ())?;
    if header[0] > 1 {
        return Err(());
    }
    let count = u32::from_le_bytes(header[1..5].try_into().map_err(|_| ())?) as usize;
    let index_count = u32::from_le_bytes(header[5..9].try_into().map_err(|_| ())?) as usize;
    if length != 9 + index_count.saturating_mul(4) || index_count > MAX_SEARCH_RESULTS {
        return Err(());
    }
    let mut indexes = Vec::with_capacity(index_count);
    for _ in 0..index_count {
        let mut index = [0u8; 4];
        reader.read_exact(&mut index).map_err(|_| ())?;
        indexes.push(u32::from_le_bytes(index) as usize);
    }
    Ok(Some(RegexWorkerResponse {
        ok: header[0] == 1,
        count,
        indexes,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn search_cursors_enforce_output_mode_line_semantics() {
        let fingerprint = "request-fingerprint";
        for mode in [SearchOutputMode::Files, SearchOutputMode::Count] {
            for line in [
                0,
                1,
                SEARCH_FILE_COMPLETE_LINE - 1,
                SEARCH_FILE_COMPLETE_LINE + 1,
            ] {
                let cursor = encode_search_cursor("file.txt", line, mode, fingerprint);
                let error = decode_search_cursor(Some(&cursor), mode, fingerprint)
                    .expect_err("compact modes must reject file-internal line offsets");
                assert_eq!(error.message(), "Invalid search cursor.");
            }
            let cursor =
                encode_search_cursor("file.txt", SEARCH_FILE_COMPLETE_LINE, mode, fingerprint);
            assert!(decode_search_cursor(Some(&cursor), mode, fingerprint).is_ok());
        }
        for line in [1, 2, SEARCH_FILE_COMPLETE_LINE] {
            let cursor =
                encode_search_cursor("file.txt", line, SearchOutputMode::Content, fingerprint);
            assert!(
                decode_search_cursor(Some(&cursor), SearchOutputMode::Content, fingerprint).is_ok()
            );
        }
    }

    #[test]
    fn line_matchers_reject_out_of_bounds_offsets_without_panicking() {
        for mut matcher in [
            SearchMatcher::Literal("one".to_owned()),
            SearchMatcher::FastRegex(Regex::new("one").unwrap()),
        ] {
            let result = matcher.summarize(
                "one\n",
                1,
                2,
                SearchSummaryMode::Count,
                &ReadCancellation::default(),
            );
            let error = result
                .err()
                .expect("out-of-bounds offsets must be rejected");
            assert_eq!(error.message(), "Invalid search cursor.");
        }
    }

    #[test]
    fn safe_engine_handles_pathological_nested_quantifiers_linearly() {
        let expression = Regex::new("^(a+)+$").unwrap();
        let input = format!("{}!", "a".repeat(100_000));
        let started = Instant::now();
        assert!(!expression.is_match(&input));
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn line_matching_observes_cancellation_during_a_scan() {
        let control = ReadCancellation::default();
        let mut visited = 0;
        let result = summarize_lines(
            &"line\n".repeat(2048),
            0,
            SearchSummaryMode::Count,
            &control,
            |_| {
                visited += 1;
                if visited == 1 {
                    control.cancel();
                }
                false
            },
        );
        assert!(result.err().unwrap().is_cancelled());
        assert!(visited <= 256);
    }

    #[test]
    fn streamed_and_advanced_matches_agree_on_empty_lines_and_resumed_offsets() {
        let cancellation = ReadCancellation::default();
        let advanced = regress::Regex::with_flags("(?<!.)^$", "u").unwrap();
        let empty_line = Regex::new("^$").unwrap();
        for (content, total, empty_lines) in [
            ("", 0, vec![]),
            ("\n", 1, vec![0]),
            ("a\n\n", 2, vec![1]),
            ("\r", 1, vec![0]),
            ("a\r\r\n\nneedle\r\n\nend\r", 5, vec![1, 3]),
        ] {
            for start in 0..=total {
                let expected: Vec<_> = empty_lines
                    .iter()
                    .copied()
                    .filter(|&line| line >= start)
                    .collect();
                let mut fast = SearchMatcher::FastRegex(empty_line.clone());
                let summary = fast
                    .summarize(
                        content,
                        total,
                        start,
                        SearchSummaryMode::Content(50),
                        &cancellation,
                    )
                    .unwrap();
                assert_eq!(summary.count, expected.len(), "{content:?} from {start}");
                assert_eq!(
                    summary
                        .lines
                        .iter()
                        .map(|line| line.index)
                        .collect::<Vec<_>>(),
                    expected
                );
                let response = evaluate_advanced_regex(&advanced, content, total, start, 50, false);
                let located =
                    locate_matching_lines(content, start, &response.indexes, &cancellation)
                        .unwrap();
                assert_eq!(response.count, expected.len());
                assert_eq!(
                    located.iter().map(|line| line.index).collect::<Vec<_>>(),
                    expected
                );
                for line in located {
                    assert!(search_line_text(&content[line.start..line.end]).is_empty());
                }
                for mode in [SearchSummaryMode::Files, SearchSummaryMode::Count] {
                    let summary = fast
                        .summarize(content, total, start, mode, &cancellation)
                        .unwrap();
                    assert_eq!(
                        summary.count,
                        if matches!(mode, SearchSummaryMode::Files) {
                            expected.len().min(1)
                        } else {
                            expected.len()
                        }
                    );
                    assert!(summary.lines.is_empty());
                }
            }
        }
    }

    #[test]
    fn advanced_line_locations_reject_invalid_indexes_and_keep_cancellation() {
        let cancellation = ReadCancellation::default();
        for indexes in [vec![3], vec![1, 1], vec![2, 0], vec![usize::MAX]] {
            assert!(locate_matching_lines("a\nb\nc\n", 1, &indexes, &cancellation).is_err());
        }
        cancellation.cancel();
        assert!(
            locate_matching_lines("a\n", 0, &[], &cancellation)
                .err()
                .unwrap()
                .is_cancelled()
        );
        assert!(
            locate_matching_lines("a\n", 0, &[0], &cancellation)
                .err()
                .unwrap()
                .is_cancelled()
        );
    }

    #[test]
    fn advanced_engine_supports_lookbehind_semantics() {
        let expression = regress::Regex::with_flags("(?<=alpha)beta", "u").unwrap();
        assert!(expression.find("alphabeta").is_some());
        assert!(expression.find("beta").is_none());
    }

    #[test]
    fn advanced_prefilter_requires_a_mandatory_leading_positive_assertion() {
        assert_eq!(
            leading_positive_assertion_literal("(?<=FORGEMCP_MATCH_)[0-9]+", true).as_deref(),
            Some("FORGEMCP_MATCH_")
        );
        assert_eq!(
            leading_positive_assertion_literal(r"(?=alpha\.beta)alpha", true).as_deref(),
            Some("alpha.beta")
        );
        assert!(leading_positive_assertion_literal("(?<=foo)a|bar", true).is_none());
        assert!(leading_positive_assertion_literal("(?<=foo)?bar", true).is_none());
        assert!(leading_positive_assertion_literal("(?<!foo)bar", true).is_none());
        assert!(leading_positive_assertion_literal("(?<=foo)bar", false).is_none());
    }
}
