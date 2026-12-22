//! Persistent per-port serial logs and the boardlab log query contract.
//!
//! Every serial port the hub reads has its output appended to day files under
//! `<log_root>/<port directory>/YYYY-MM-DD.log`, one line per complete line of
//! device output prefixed with the local time it was read:
//!
//! ```text
//! [2026-12-22 09:00:00] U-Boot SPL 2022.10
//! ```
//!
//! Lines are numbered from 0 across the kept day files in date order, and each
//! line also has a stable position `<day>:<byte offset>` for as long as that day
//! file is kept. The reader answers boardlab's optional `GET /logs` query
//! (`meta`, windows around `at`, searches with `grep`/`regex`/`since`/`until`/
//! `hits`, `fromLine`, boot `marks`, and boot slicing with `boot=N`) over those
//! files without any board-specific knowledge beyond the boot banner patterns
//! the caller supplies.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use time::{Date, Duration, OffsetDateTime};

/// Subdirectory of the application's log directory holding serial logs.
pub const SERIAL_LOG_DIR_NAME: &str = "serial-logs";
/// Serial log day files older than this many days are removed when a port's
/// writer opens today's file.
pub const SERIAL_LOG_RETENTION_DAYS: i64 = 7;
/// Default number of lines a search returns when the query names no `limit`.
pub const DEFAULT_SEARCH_LIMIT: usize = 20_000;
/// Largest number of lines a search returns.
pub const MAX_SEARCH_LIMIT: usize = 200_000;
/// Default cap on match numbers returned for a `hits` search.
pub const DEFAULT_MAX_HITS: usize = 200_000;
/// Largest cap on match numbers returned for a `hits` search.
pub const MAX_HITS_LIMIT: usize = 1_000_000;
/// Default cap on boot mark lines returned (and scanned for boot slicing).
pub const DEFAULT_MAX_MARKS: usize = 100_000;
/// Largest number of lines on either side of a window read.
pub const MAX_WINDOW_SPAN: usize = 5_000;
/// A line of output still missing its newline is written out after this many
/// bytes so one binary stream cannot grow the writer's buffer without bound.
const MAX_LINE_BYTES: usize = 256 * 1024;
/// The common boot stage banners, plus the K3/K1 boot ROM masks the nyaterm
/// boardlab module adds for those SoCs. Callers may send their own marks too.
const DEFAULT_BOOT_MARK_IDS: &[(&str, &str, u32, &str, &str)] = &[
    (
        "spl",
        "U-Boot SPL",
        1,
        "U-Boot (?:SPL|TPL|VPL) \\d{4}\\.\\d{2}",
        "spl",
    ),
    (
        "edk2",
        "EDK2",
        2,
        "(?:UEFI firmware \\(version|EDK II|Tianocore/EDK2|BdsDxe: loading Boot)",
        "firmware",
    ),
    (
        "opensbi",
        "OpenSBI",
        2,
        "^\\s*(?:\\[[^\\]]*\\]\\s*)?OpenSBI v\\d+\\.\\d+",
        "firmware",
    ),
    (
        "uboot",
        "U-Boot",
        3,
        "U-Boot \\d{4}\\.\\d{2}(?:[-.\\w+]*)? \\(",
        "loader",
    ),
    (
        "linux",
        "Linux",
        4,
        "Linux version \\d+\\.\\d+[\\w.+~-]* \\(",
        "kernel",
    ),
    ("rom", "Boot ROM", 0, "sys: 0x(?:10001200|1200\\b)", "rom"),
];

/// Why a log query was refused or could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogError {
    Invalid(String),
    Io(String),
}

impl std::fmt::Display for LogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) | Self::Io(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for LogError {}

/// Where serial day logs live for an application log directory.
pub fn serial_log_root(log_dir: &Path) -> PathBuf {
    log_dir.join(SERIAL_LOG_DIR_NAME)
}

/// The directory one port's day files live in. The directory name is derived
/// from the port id alone so the writer, the bridge and the desktop agree.
pub fn port_log_directory(root: &Path, port: &str) -> PathBuf {
    root.join(port_directory_name(port))
}

fn port_directory_name(port: &str) -> String {
    let mut slug = String::new();
    for ch in port.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            slug.push(ch);
        } else {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "port" } else { slug };
    format!("{slug}-{:08x}", fnv1a32(port.as_bytes()))
}

fn fnv1a32(bytes: &[u8]) -> u32 {
    let mut hash = 0x811c_9dc5_u32;
    for &byte in bytes {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// How a backend prefixes each line with the time it was read, for a page to
/// strip and draw separately.
pub fn line_stamp_pattern() -> &'static str {
    r"^\[(\d{4}-\d\d-\d\d \d\d:\d\d:\d\d)\]"
}

/// The time a line starts with (`YYYY-MM-DD HH:MM:SS`), when it carries one.
pub fn line_timestamp(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    if bytes.len() < 21
        || bytes[0] != b'['
        || bytes[20] != b']'
        || bytes[5] != b'-'
        || bytes[8] != b'-'
        || bytes[11] != b' '
        || bytes[14] != b':'
        || bytes[17] != b':'
    {
        return None;
    }
    for (index, byte) in bytes[1..20].iter().enumerate() {
        let digit_position = !matches!(index, 4 | 7 | 10 | 13 | 16);
        if digit_position && !byte.is_ascii_digit() {
            return None;
        }
    }
    line.get(1..20)
}

fn format_day(date: Date) -> String {
    let (year, month, day) = date.to_calendar_date();
    format!("{year:04}-{:02}-{day:02}", u8::from(month))
}

fn format_stamp(now: OffsetDateTime) -> String {
    let (year, month, day) = now.date().to_calendar_date();
    let (hour, minute, second) = now.time().as_hms();
    format!(
        "{year:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        u8::from(month),
        day,
        hour,
        minute,
        second
    )
}

fn local_now() -> OffsetDateTime {
    OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc())
}

/// One line of a boot mark definition, as boardlab passes it to `/logs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootMarkDef {
    pub id: String,
    pub pattern: String,
    #[serde(default)]
    pub flags: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub stage: Option<u32>,
    #[serde(default)]
    pub tone: String,
}

/// The marks used when a query asks for boot handling without supplying its own.
pub fn default_boot_marks() -> Vec<BootMarkDef> {
    DEFAULT_BOOT_MARK_IDS
        .iter()
        .map(|(id, title, stage, pattern, tone)| BootMarkDef {
            id: (*id).to_string(),
            pattern: (*pattern).to_string(),
            flags: String::new(),
            title: (*title).to_string(),
            stage: Some(*stage),
            tone: (*tone).to_string(),
        })
        .collect()
}

/// A boot mark found in the log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootLine {
    pub line: usize,
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<String>,
}

/// One boot's marks, with the line range up to the next boot (or the end).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootGroup {
    pub start_line: usize,
    pub end_line: usize,
    pub marks: Vec<BootLine>,
}

/// What a log query asks for. Mirrors boardlab's `LogQuery`, plus an internal
/// `end_line` so the desktop panel can show one boot's exact line range.
#[derive(Debug, Clone, Default)]
pub struct LogQuery {
    pub since: Option<String>,
    pub until: Option<String>,
    pub grep: Option<String>,
    pub regex: bool,
    pub limit: Option<usize>,
    pub first: bool,
    pub meta: bool,
    pub hits: bool,
    pub max_hits: Option<usize>,
    pub at: Option<String>,
    pub before: Option<usize>,
    pub after: Option<usize>,
    pub marks: Vec<BootMarkDef>,
    pub max_marks: Option<usize>,
    pub from_line: Option<usize>,
    pub boot: Option<u64>,
    /// Exclusive upper bound, used by the desktop panel to show one boot.
    pub end_line: Option<usize>,
}

/// A boardlab `LogRange` answer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogRange {
    pub lines: Vec<String>,
    pub matched: usize,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub positions: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub numbers: Option<Vec<usize>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hits: Option<Vec<usize>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hits_truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub marks: Option<Vec<BootLine>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub marks_truncated: Option<bool>,
    /// `Some(None)` serializes as `"at": null` for a `start`/`end` window;
    /// `None` omits the field outside a window answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub more_before: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub more_after: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapped: Option<bool>,
}

/// Parse a `/logs` query string (URL form encoding, percent escapes and `+`).
pub fn parse_query_string(query: &str) -> Result<LogQuery, LogError> {
    let mut parsed = LogQuery::default();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = form_decode(raw_key);
        let value = form_decode(raw_value);
        match key.as_str() {
            "since" if !value.is_empty() => {
                parsed.since = Some(normalize_bound("since", &value)?);
            }
            "until" if !value.is_empty() => {
                parsed.until = Some(normalize_bound("until", &value)?);
            }
            "grep" if !value.is_empty() => parsed.grep = Some(value),
            "regex" => parsed.regex = flag(&value),
            "limit" if !value.is_empty() => {
                parsed.limit = Some(parse_positive("limit", &value)?);
            }
            "first" => parsed.first = flag(&value),
            "meta" => parsed.meta = flag(&value),
            "hits" => parsed.hits = flag(&value),
            "maxHits" | "max_hits" if !value.is_empty() => {
                parsed.max_hits = Some(parse_positive("maxHits", &value)?);
            }
            "at" if !value.is_empty() => {
                if value.len() > 80 || !value.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
                    return Err(LogError::Invalid(format!("at 不对：{value}")));
                }
                parsed.at = Some(value);
            }
            "before" if !value.is_empty() => {
                parsed.before = Some(parse_offset("before", &value)?);
            }
            "after" if !value.is_empty() => {
                parsed.after = Some(parse_offset("after", &value)?);
            }
            "marks" if !value.is_empty() => {
                parsed.marks = serde_json::from_str::<Vec<BootMarkDef>>(&value)
                    .map_err(|error| LogError::Invalid(format!("marks 不对：{error}")))?;
            }
            "maxMarks" | "max_marks" if !value.is_empty() => {
                parsed.max_marks = Some(parse_positive("maxMarks", &value)?);
            }
            "fromLine" | "from_line" if !value.is_empty() => {
                parsed.from_line = Some(parse_line_number("fromLine", &value)?);
            }
            "boot" if !value.is_empty() => {
                parsed.boot = Some(parse_boot(&value)?);
            }
            _ => {}
        }
    }
    Ok(parsed)
}

fn flag(value: &str) -> bool {
    matches!(value, "1" | "true")
}

fn parse_positive(name: &str, value: &str) -> Result<usize, LogError> {
    match value.parse::<usize>() {
        Ok(0) | Err(_) => Err(LogError::Invalid(format!("{name} 要写正整数：{value}"))),
        Ok(parsed) => Ok(parsed),
    }
}

fn parse_line_number(name: &str, value: &str) -> Result<usize, LogError> {
    value
        .parse::<usize>()
        .map_err(|_| LogError::Invalid(format!("{name} 要写行号：{value}")))
}

fn parse_offset(name: &str, value: &str) -> Result<usize, LogError> {
    match value.parse::<i64>() {
        Ok(number) => Ok(number.max(0) as usize),
        Err(_) => Err(LogError::Invalid(format!("{name} 要写整数：{value}"))),
    }
}

fn parse_boot(value: &str) -> Result<u64, LogError> {
    let valid = !value.is_empty()
        && !value.starts_with('0')
        && value.bytes().all(|byte| byte.is_ascii_digit());
    if !valid {
        return Err(LogError::Invalid(format!("boot 要写正整数：{value}")));
    }
    value
        .parse::<u64>()
        .map_err(|_| LogError::Invalid(format!("boot 要写正整数：{value}")))
}

fn normalize_bound(name: &str, value: &str) -> Result<String, LogError> {
    let trimmed = value.trim().replace('T', " ");
    let bytes = trimmed.as_bytes();
    let shape_ok = bytes.len() >= 10
        && bytes.len() <= 19
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && (bytes.len() == 10
            || (bytes.len() >= 16
                && bytes[10] == b' '
                && bytes[13] == b':'
                && (bytes.len() == 16 || (bytes.len() == 19 && bytes[16] == b':'))));
    let digits_ok = shape_ok
        && bytes.iter().enumerate().all(|(index, byte)| {
            if matches!(index, 4 | 7 | 10 | 13 | 16) {
                matches!(byte, b'-' | b' ' | b':')
            } else {
                byte.is_ascii_digit()
            }
        });
    if !digits_ok {
        return Err(LogError::Invalid(format!(
            "{name} 要写成 YYYY-MM-DD HH:MM:SS：{value}"
        )));
    }
    let normalized = match bytes.len() {
        10 if name == "until" => format!("{trimmed} 23:59:59"),
        10 => format!("{trimmed} 00:00:00"),
        16 => format!("{trimmed}:00"),
        19 => trimmed,
        _ => {
            return Err(LogError::Invalid(format!(
                "{name} 要写成 YYYY-MM-DD HH:MM:SS：{value}"
            )));
        }
    };
    Ok(normalized)
}

fn form_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'+' => {
                out.push(b' ');
                at += 1;
            }
            b'%' if at + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[at + 1..at + 3]).ok();
                if let Some(byte) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                    out.push(byte);
                    at += 3;
                } else {
                    out.push(bytes[at]);
                    at += 1;
                }
            }
            byte => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Append the bytes a serial reader received to a port's day log.
pub struct SerialLogWriter {
    root: PathBuf,
    port: String,
    partial: Vec<u8>,
    day: Option<String>,
    file: Option<File>,
    disabled: bool,
}

impl SerialLogWriter {
    pub fn new(root: PathBuf, port: &str) -> Self {
        Self {
            root,
            port: port.to_string(),
            partial: Vec::new(),
            day: None,
            file: None,
            disabled: false,
        }
    }

    /// Feed raw device output, writing each complete line with a timestamp.
    pub fn push(&mut self, data: &[u8]) {
        self.push_at(data, local_now());
    }

    /// Feed device output stamped with an explicit time (tests reset the clock).
    pub fn push_at(&mut self, data: &[u8], now: OffsetDateTime) {
        if self.disabled {
            return;
        }
        for &byte in data {
            if byte == b'\n' {
                let line = std::mem::take(&mut self.partial);
                self.write_line_at(&line, now);
            } else {
                self.partial.push(byte);
                if self.partial.len() >= MAX_LINE_BYTES {
                    let line = std::mem::take(&mut self.partial);
                    self.write_line_at(&line, now);
                }
            }
        }
    }

    /// Flush a trailing line without a newline, then close today's file.
    pub fn finish(&mut self) {
        self.finish_at(local_now());
    }

    /// Flush a trailing line stamped with an explicit time (tests reset the clock).
    pub fn finish_at(&mut self, now: OffsetDateTime) {
        if !self.partial.is_empty() {
            let line = std::mem::take(&mut self.partial);
            self.write_line_at(&line, now);
        }
        self.file = None;
        self.day = None;
    }

    fn write_line_at(&mut self, raw: &[u8], now: OffsetDateTime) {
        if self.disabled {
            return;
        }
        let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
        let text = String::from_utf8_lossy(raw);
        let day = format_day(now.date());
        let line = format!("[{}] {text}\n", format_stamp(now));
        if let Err(error) = self.append(&day, now.date(), line.as_bytes()) {
            tracing::warn!(
                %error,
                port = %self.port,
                "serial log write failed; logging for this open is disabled"
            );
            self.disabled = true;
            self.file = None;
            self.day = None;
        }
    }

    fn append(&mut self, day: &str, today: Date, bytes: &[u8]) -> io::Result<()> {
        if self.day.as_deref() != Some(day) || self.file.is_none() {
            let dir = port_log_directory(&self.root, &self.port);
            fs::create_dir_all(&dir)?;
            prune_day_files(&dir, today);
            let path = dir.join(format!("{day}.log"));
            let file = OpenOptions::new().create(true).append(true).open(&path)?;
            self.file = Some(file);
            self.day = Some(day.to_string());
        }
        let file = self.file.as_mut().expect("serial log file opened above");
        file.write_all(bytes)?;
        file.flush()
    }
}

fn prune_day_files(dir: &Path, today: Date) {
    let cutoff = format_day(today - Duration::days(SERIAL_LOG_RETENTION_DAYS));
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if path.extension().and_then(|ext| ext.to_str()) != Some("log")
            || !is_day_name(stem)
            || stem >= cutoff.as_str()
        {
            continue;
        }
        let _ = fs::remove_file(path);
    }
}

fn is_day_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes.iter().enumerate().all(|(index, byte)| {
            if matches!(index, 4 | 7) {
                true
            } else {
                byte.is_ascii_digit()
            }
        })
}

struct DayInfo {
    day: String,
    path: PathBuf,
    size: u64,
    lines: usize,
}

struct LogIndex {
    days: Vec<DayInfo>,
    starts: Vec<usize>,
    total: usize,
}

impl LogIndex {
    fn open(dir: &Path) -> Result<Self, LogError> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self {
                    days: Vec::new(),
                    starts: Vec::new(),
                    total: 0,
                });
            }
            Err(error) => return Err(LogError::Io(format!("读串口日志目录失败：{error}"))),
        };
        let mut files = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("log") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if !is_day_name(stem) {
                continue;
            }
            let Ok(metadata) = path.metadata() else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let size = metadata.len();
            let lines = count_day_lines(&path, size)
                .map_err(|error| LogError::Io(format!("读串口日志失败：{error}")))?;
            files.push(DayInfo {
                day: stem.to_string(),
                path,
                size,
                lines,
            });
        }
        files.sort_by(|left, right| left.day.cmp(&right.day));
        let mut starts = Vec::with_capacity(files.len());
        let mut total = 0usize;
        for day in &files {
            starts.push(total);
            total += day.lines;
        }
        Ok(Self {
            days: files,
            starts,
            total,
        })
    }

    fn origin(&self) -> Option<String> {
        if self.total == 0 {
            return None;
        }
        let index = self.days.iter().position(|day| day.lines > 0)?;
        Some(format!("{}:0", self.days[index].day))
    }

    /// Visit every kept line as `(number, day, offset, text)`; the visitor
    /// returns `false` to stop before the end of the log.
    fn visit<F>(&self, mut visit: F) -> Result<(), LogError>
    where
        F: FnMut(usize, &str, u64, &str) -> Result<bool, LogError>,
    {
        let mut number = 0usize;
        for day in &self.days {
            if day.lines == 0 {
                continue;
            }
            let path = &day.path;
            let day_name = &day.day;
            let size = day.size;
            let continued = read_day_lines(path, size, |offset, raw| {
                let text = String::from_utf8_lossy(raw);
                let keep = visit(number, day_name, offset, &text)
                    .map_err(|error| io::Error::other(error.to_string()))?;
                number += 1;
                Ok(keep)
            })
            .map_err(|error| LogError::Io(format!("读串口日志失败：{error}")))?;
            if !continued {
                break;
            }
        }
        Ok(())
    }

    fn forward(&self, from: usize, count: usize) -> Result<Vec<LogRow>, LogError> {
        if count == 0 || from >= self.total {
            return Ok(Vec::new());
        }
        let mut rows = Vec::with_capacity(count.min(1024));
        self.visit(|number, day, offset, text| {
            if number < from {
                return Ok(true);
            }
            if rows.len() >= count {
                return Ok(false);
            }
            rows.push(LogRow {
                number,
                position: format!("{day}:{offset}"),
                text: text.to_string(),
            });
            Ok(rows.len() < count)
        })?;
        Ok(rows)
    }

    /// Resolve a `<day>:<offset>` position to a line number and whether it
    /// snapped to another line.
    fn resolve_position(&self, position: &str) -> Result<(usize, bool), LogError> {
        let Some((day, offset_text)) = position.split_once(':') else {
            return Ok((self.total.saturating_sub(1), true));
        };
        if !is_day_name(day) {
            return Ok((self.total.saturating_sub(1), true));
        }
        let Ok(offset) = offset_text.parse::<u64>() else {
            return Ok((self.total.saturating_sub(1), true));
        };
        if self.total == 0 {
            return Ok((0, true));
        }
        match self
            .days
            .binary_search_by(|info| info.day.as_str().cmp(day))
        {
            Ok(index) => {
                let info = &self.days[index];
                if offset < info.size {
                    if info.lines > 0
                        && let Some((local, start)) = locate_in_day(info, offset)
                            .map_err(|error| LogError::Io(format!("读串口日志失败：{error}")))?
                    {
                        return Ok((self.starts[index] + local, start != offset));
                    }
                    return Ok((self.starts[index], true));
                }
                if info.lines > 0 {
                    let next = self.starts[index] + info.lines;
                    return Ok((next.min(self.total - 1), true));
                }
                let next_day = index + 1;
                let line = self
                    .starts
                    .get(next_day)
                    .copied()
                    .unwrap_or(self.total)
                    .min(self.total - 1);
                Ok((line, true))
            }
            Err(index) => {
                let line = self
                    .starts
                    .get(index)
                    .copied()
                    .unwrap_or(self.total)
                    .min(self.total - 1);
                Ok((line, true))
            }
        }
    }
}

struct LogRow {
    number: usize,
    position: String,
    text: String,
}

fn locate_in_day(day: &DayInfo, target: u64) -> io::Result<Option<(usize, u64)>> {
    let mut found = None;
    let mut index = 0usize;
    read_day_lines(&day.path, day.size, |offset, _raw| {
        if offset <= target {
            found = Some((index, offset));
            index += 1;
            Ok(true)
        } else {
            Ok(false)
        }
    })?;
    Ok(found)
}

fn trim_cr(raw: &[u8]) -> &[u8] {
    raw.strip_suffix(b"\r").unwrap_or(raw)
}

/// Count lines exactly as the reader visits them: every `\n` ends a line, and
/// trailing bytes without a newline are one more line.
fn count_day_lines(path: &Path, size: u64) -> io::Result<usize> {
    let file = File::open(path)?;
    let mut reader = file.take(size);
    let mut buffer = vec![0u8; 64 * 1024];
    let mut lines = 0usize;
    let mut pending = false;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        for &byte in &buffer[..read] {
            if byte == b'\n' {
                lines += 1;
                pending = false;
            } else {
                pending = true;
            }
        }
    }
    if pending {
        lines += 1;
    }
    Ok(lines)
}

/// Stream a day file's lines to `visit`, bounded to `size` bytes; `visit`
/// returns `false` to stop.
fn read_day_lines<F>(path: &Path, size: u64, mut visit: F) -> io::Result<bool>
where
    F: FnMut(u64, &[u8]) -> io::Result<bool>,
{
    let file = File::open(path)?;
    let mut reader = file.take(size);
    let mut buffer = vec![0u8; 64 * 1024];
    let mut carry: Vec<u8> = Vec::new();
    let mut line_offset: u64 = 0;
    let mut read_offset: u64 = 0;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let chunk = &buffer[..read];
        let mut start = 0usize;
        for (index, &byte) in chunk.iter().enumerate() {
            if byte != b'\n' {
                continue;
            }
            let raw: &[u8] = if carry.is_empty() {
                &chunk[start..index]
            } else {
                carry.extend_from_slice(&chunk[start..index]);
                &carry
            };
            let keep = visit(line_offset, trim_cr(raw))?;
            if !carry.is_empty() {
                carry.clear();
            }
            if !keep {
                return Ok(false);
            }
            line_offset = read_offset + index as u64 + 1;
            start = index + 1;
        }
        if start < chunk.len() {
            carry.extend_from_slice(&chunk[start..]);
        }
        read_offset += read as u64;
    }
    Ok(carry.is_empty() || visit(line_offset, trim_cr(&carry))?)
}

struct MarkMatcher {
    id: String,
    regex: Regex,
}

fn compile_marks(defs: &[BootMarkDef]) -> Result<Vec<MarkMatcher>, LogError> {
    let mut matchers = Vec::with_capacity(defs.len());
    for def in defs {
        let valid_id = !def.id.is_empty()
            && def.id.len() <= 32
            && def
                .id
                .bytes()
                .next()
                .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
            && def.id.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
            });
        if !valid_id {
            return Err(LogError::Invalid(format!("启动标记的 id 不对：{}", def.id)));
        }
        if def.pattern.is_empty() || def.pattern.len() > 400 {
            return Err(LogError::Invalid(format!(
                "启动标记 {} 的 pattern 要写",
                def.id
            )));
        }
        if def.pattern.contains("(?<") || def.pattern.contains("(?P") {
            return Err(LogError::Invalid(format!(
                "启动标记 {} 的 pattern 不能用回看和命名组",
                def.id
            )));
        }
        let regex = RegexBuilder::new(&def.pattern)
            .case_insensitive(def.flags.contains('i'))
            .build()
            .map_err(|error| {
                LogError::Invalid(format!(
                    "启动标记 {} 的 pattern 不是合法的正则：{error}",
                    def.id
                ))
            })?;
        matchers.push(MarkMatcher {
            id: def.id.clone(),
            regex,
        });
    }
    Ok(matchers)
}

fn default_stage_for_id(id: &str) -> u32 {
    match id {
        "rom" => 0,
        "spl" => 1,
        "edk2" | "opensbi" => 2,
        "uboot" => 3,
        "linux" => 4,
        _ => 0,
    }
}

fn stage_of(defs: &[BootMarkDef], id: &str) -> u32 {
    defs.iter()
        .find(|def| def.id == id)
        .and_then(|def| def.stage)
        .unwrap_or_else(|| default_stage_for_id(id))
}

fn group_mark_lines(marks: &[BootLine], defs: &[BootMarkDef]) -> Vec<Vec<BootLine>> {
    let mut groups: Vec<Vec<BootLine>> = Vec::new();
    let mut last_stage: Option<u32> = None;
    for mark in marks {
        let stage = stage_of(defs, &mark.id);
        if last_stage.is_none_or(|previous| stage <= previous) {
            groups.push(Vec::new());
        }
        last_stage = Some(stage);
        if let Some(group) = groups.last_mut() {
            group.push(mark.clone());
        }
    }
    groups
}

/// Group boot marks into boots, each with its line range up to the next boot
/// (or `total`).
pub fn group_boots(marks: &[BootLine], defs: &[BootMarkDef], total: usize) -> Vec<BootGroup> {
    let raw = group_mark_lines(marks, defs);
    let starts: Vec<usize> = raw
        .iter()
        .filter_map(|group| group.first().map(|mark| mark.line))
        .collect();
    raw.into_iter()
        .enumerate()
        .map(|(index, group)| {
            let start_line = starts[index];
            let end_line = starts
                .get(index + 1)
                .copied()
                .unwrap_or(total)
                .max(start_line);
            BootGroup {
                start_line,
                end_line,
                marks: group,
            }
        })
        .collect()
}

/// The first line of the last `count` boots among `marks`, or `None` without
/// any boot mark (a log with no banner is one whole log).
pub fn boot_start_line(marks: &[BootLine], defs: &[BootMarkDef], count: u64) -> Option<usize> {
    let groups = group_mark_lines(marks, defs);
    if groups.is_empty() {
        return None;
    }
    let first = if count >= groups.len() as u64 {
        0
    } else {
        groups.len() - count as usize
    };
    groups
        .get(first)
        .and_then(|group| group.first())
        .map(|mark| mark.line)
}

fn find_marks_in_index(
    index: &LogIndex,
    matchers: &[MarkMatcher],
    from_line: usize,
    end_line: usize,
    max_marks: usize,
) -> Result<(Vec<BootLine>, bool), LogError> {
    let mut marks = Vec::new();
    let mut truncated = false;
    if matchers.is_empty() {
        return Ok((marks, false));
    }
    index.visit(|number, day, offset, text| {
        if number < from_line {
            return Ok(true);
        }
        if number >= end_line {
            return Ok(false);
        }
        if truncated {
            return Ok(true);
        }
        if let Some(id) = first_matching_mark(matchers, text) {
            if marks.len() >= max_marks {
                truncated = true;
            } else {
                marks.push(BootLine {
                    line: number,
                    id,
                    text: truncate_chars(text, 200),
                    position: Some(format!("{day}:{offset}")),
                });
            }
        }
        Ok(true)
    })?;
    Ok((marks, truncated))
}

fn first_matching_mark(matchers: &[MarkMatcher], text: &str) -> Option<String> {
    matchers
        .iter()
        .find(|matcher| matcher.regex.is_match(text))
        .map(|matcher| matcher.id.clone())
}

fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// The boots found in a port's saved logs by the default boot banners, in
/// line order, with the log's total line count.
pub fn boot_groups(root: &Path, port: &str) -> Result<(Vec<BootGroup>, usize), LogError> {
    let index = LogIndex::open(&port_log_directory(root, port))?;
    let defs = default_boot_marks();
    let matchers = compile_marks(&defs)?;
    let (marks, _) = find_marks_in_index(&index, &matchers, 0, index.total, DEFAULT_MAX_MARKS)?;
    Ok((group_boots(&marks, &defs, index.total), index.total))
}

/// Query a port's saved day logs as boardlab's `LogQuery` asks.
pub fn query_logs(root: &Path, port: &str, query: &LogQuery) -> Result<LogRange, LogError> {
    let index = LogIndex::open(&port_log_directory(root, port))?;
    query_index(&index, query)
}

fn query_index(index: &LogIndex, query: &LogQuery) -> Result<LogRange, LogError> {
    let since = match query.since.as_deref() {
        Some(value) if !value.is_empty() => Some(normalize_bound("since", value)?),
        _ => None,
    };
    let until = match query.until.as_deref() {
        Some(value) if !value.is_empty() => Some(normalize_bound("until", value)?),
        _ => None,
    };
    if let Some(boot) = query.boot {
        if boot == 0 {
            return Err(LogError::Invalid(format!("boot 要写正整数：{boot}")));
        }
        if query.at.is_some() {
            return Err(LogError::Invalid(
                "boot（最近 N 次启动）和 at（一段窗口）不能一起用：要读某一行前后用 at，要最近 N 次启动用 boot"
                    .to_string(),
            ));
        }
    }
    if let Some(at) = query.at.as_deref()
        && (at.is_empty() || at.len() > 80 || !at.bytes().all(|byte| (0x21..=0x7e).contains(&byte)))
    {
        return Err(LogError::Invalid(format!("at 不对：{at}")));
    }
    let matchers = compile_marks(&query.marks)?;
    let grep_regex = if query.regex {
        match query.grep.as_deref().filter(|grep| !grep.is_empty()) {
            Some(pattern) => Some(
                Regex::new(pattern)
                    .map_err(|error| LogError::Invalid(format!("不是合法的正则：{error}")))?,
            ),
            None => None,
        }
    } else {
        None
    };
    let grep_lower = if query.regex {
        None
    } else {
        query
            .grep
            .as_deref()
            .filter(|grep| !grep.is_empty())
            .map(str::to_lowercase)
    };
    let has_grep = grep_lower.is_some() || grep_regex.is_some();
    let has_marks = !query.marks.is_empty();
    let origin = index.origin();

    if query.meta {
        return Ok(LogRange {
            lines: Vec::new(),
            matched: index.total,
            truncated: false,
            positions: Some(Vec::new()),
            numbers: Some(Vec::new()),
            total: Some(index.total),
            base: Some(0),
            origin,
            at: None,
            ..Default::default()
        });
    }

    if let Some(at) = query.at.as_deref() {
        return Ok(window_answer(index, at, query, origin));
    }

    let limit = query
        .limit
        .unwrap_or(DEFAULT_SEARCH_LIMIT)
        .clamp(1, MAX_SEARCH_LIMIT);
    let max_hits = query
        .max_hits
        .unwrap_or(DEFAULT_MAX_HITS)
        .clamp(1, MAX_HITS_LIMIT);
    let max_marks = query
        .max_marks
        .unwrap_or(DEFAULT_MAX_MARKS)
        .clamp(1, DEFAULT_MAX_MARKS);
    let mut from_line = query.from_line.unwrap_or(0);
    let end_line = query
        .end_line
        .unwrap_or(index.total)
        .min(index.total)
        .max(from_line.min(index.total));

    if let Some(count) = query.boot {
        let boot_defs = if query.marks.is_empty() {
            default_boot_marks()
        } else {
            query.marks.clone()
        };
        let boot_matchers = compile_marks(&boot_defs)?;
        let (marks, truncated) =
            find_marks_in_index(index, &boot_matchers, 0, index.total, DEFAULT_MAX_MARKS)?;
        if truncated {
            return Err(LogError::Invalid(
                "日志里的启动标记超过 100000 个，无法定位最近 N 次启动".to_string(),
            ));
        }
        if let Some(start) = boot_start_line(&marks, &boot_defs, count) {
            from_line = from_line.max(start);
        }
    }

    let lines_mode = !(has_marks && !has_grep);
    let mut rows: VecDeque<LogRow> = VecDeque::new();
    let mut matched = 0usize;
    let mut found_hits: Vec<usize> = Vec::new();
    let mut reviewed_marks: Vec<BootLine> = Vec::new();
    let mut marks_truncated = false;
    let mut inside = since.is_none();

    if from_line < index.total && end_line > from_line {
        index.visit(|number, day, offset, text| {
            if number < from_line {
                return Ok(true);
            }
            if number >= end_line {
                return Ok(false);
            }
            if let Some(said) = line_timestamp(text) {
                inside = stamp_within(said, since.as_deref(), until.as_deref());
            }
            if lines_mode && inside {
                let text_matches = match (&grep_lower, &grep_regex) {
                    (Some(needle), _) => text.to_lowercase().contains(needle.as_str()),
                    (_, Some(regex)) => regex.is_match(text),
                    _ => true,
                };
                if text_matches {
                    matched += 1;
                    if query.hits {
                        if found_hits.len() < max_hits {
                            found_hits.push(number);
                        }
                    } else if query.first {
                        if rows.len() < limit {
                            rows.push_back(LogRow {
                                number,
                                position: format!("{day}:{offset}"),
                                text: text.to_string(),
                            });
                        }
                    } else if limit > 0 {
                        if rows.len() == limit {
                            rows.pop_front();
                        }
                        rows.push_back(LogRow {
                            number,
                            position: format!("{day}:{offset}"),
                            text: text.to_string(),
                        });
                    }
                }
            }
            if has_marks
                && inside
                && !marks_truncated
                && let Some(id) = first_matching_mark(&matchers, text)
            {
                if reviewed_marks.len() >= max_marks {
                    marks_truncated = true;
                } else {
                    reviewed_marks.push(BootLine {
                        line: number,
                        id,
                        text: truncate_chars(text, 200),
                        position: Some(format!("{day}:{offset}")),
                    });
                }
            }
            Ok(true)
        })?;
    }

    let rows: Vec<LogRow> = rows.into_iter().collect();
    let (positions, numbers): (Vec<String>, Vec<usize>) = rows
        .iter()
        .map(|row| (row.position.clone(), row.number))
        .unzip();
    let displayed = rows.len();
    let lines: Vec<String> = rows.into_iter().map(|row| row.text).collect();
    let mut answer = LogRange {
        lines,
        matched,
        truncated: if query.hits {
            false
        } else {
            matched > displayed
        },
        positions: Some(positions),
        numbers: Some(numbers),
        total: Some(index.total),
        base: Some(0),
        origin,
        ..Default::default()
    };
    if query.hits && lines_mode {
        let truncated = matched > found_hits.len();
        answer.hits = Some(found_hits);
        answer.hits_truncated = Some(truncated);
    }
    if has_marks {
        answer.marks = Some(reviewed_marks);
        answer.marks_truncated = Some(marks_truncated);
    }
    Ok(answer)
}

fn stamp_within(said: &str, since: Option<&str>, until: Option<&str>) -> bool {
    if since.is_some_and(|since| said < since) {
        return false;
    }
    if until.is_some_and(|until| said > until) {
        return false;
    }
    true
}

fn window_answer(index: &LogIndex, at: &str, query: &LogQuery, origin: Option<String>) -> LogRange {
    let before = query.before.unwrap_or(0).min(MAX_WINDOW_SPAN);
    let after = query.after.unwrap_or(0).min(MAX_WINDOW_SPAN);
    let total = index.total;
    if total == 0 {
        let snapped = !matches!(at, "start" | "end");
        return LogRange {
            lines: Vec::new(),
            matched: 0,
            truncated: false,
            positions: Some(Vec::new()),
            numbers: Some(Vec::new()),
            total: Some(0),
            base: Some(0),
            origin,
            at: Some(None),
            more_before: Some(false),
            more_after: Some(false),
            snapped: Some(snapped),
            ..Default::default()
        };
    }
    let (from, to, anchor, snapped) = match at {
        "start" => (0, after.min(total), None, false),
        "end" => (total.saturating_sub(before), total, None, false),
        _ => {
            let (line, snapped) = if let Some(number) = at.strip_prefix("line:") {
                match number.parse::<usize>() {
                    Ok(number) => (number.min(total - 1), number >= total),
                    Err(_) => (total - 1, true),
                }
            } else {
                match index.resolve_position(at) {
                    Ok((line, snapped)) => (line.min(total - 1), snapped),
                    Err(_) => (total - 1, true),
                }
            };
            let from = line.saturating_sub(before);
            let to = (line + after + 1).min(total);
            (from, to, Some(line), snapped)
        }
    };
    let rows = index.forward(from, to - from).unwrap_or_default();
    let at_position = anchor.and_then(|line| {
        rows.get(line.saturating_sub(from))
            .map(|row| Some(row.position.clone()))
            .unwrap_or(None)
    });
    let positions: Vec<String> = rows.iter().map(|row| row.position.clone()).collect();
    let numbers: Vec<usize> = rows.iter().map(|row| row.number).collect();
    let lines: Vec<String> = rows.into_iter().map(|row| row.text).collect();
    LogRange {
        matched: lines.len(),
        lines,
        truncated: false,
        positions: Some(positions),
        numbers: Some(numbers),
        total: Some(total),
        base: Some(0),
        origin,
        at: Some(at_position),
        more_before: Some(from > 0),
        more_after: Some(to < total),
        snapped: Some(snapped),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BootMarkDef, LogError, LogQuery, SerialLogWriter, boot_groups, boot_start_line,
        default_boot_marks, group_boots, line_timestamp, parse_query_string, port_log_directory,
        query_logs,
    };
    use serde_json::json;
    use time::{Date, Month, OffsetDateTime, Time};

    fn temp_root(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nyaterm-serial-log-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp root");
        dir
    }

    fn at(year: i32, month: Month, day: u8, hour: u8, minute: u8, second: u8) -> OffsetDateTime {
        OffsetDateTime::new_utc(
            Date::from_calendar_date(year, month, day).unwrap(),
            Time::from_hms(hour, minute, second).unwrap(),
        )
    }

    fn write_day(root: &std::path::Path, port: &str, day: &str, body: &str) {
        let dir = port_log_directory(root, port);
        std::fs::create_dir_all(&dir).expect("port dir");
        std::fs::write(dir.join(format!("{day}.log")), body).expect("day file");
    }

    fn k3_boot(stamp: &str, suffix: &str) -> String {
        [
            format!("[{stamp}] sys: 0x10001200"),
            format!("[{stamp}] U-Boot SPL 2022.10 (Nov 10 2026)"),
            format!("[{stamp}] OpenSBI v1.3"),
            format!("[{stamp}] U-Boot 2022.10 (Nov 10 2026)"),
            format!("[{stamp}] [    0.000000] Linux version 6.6.36 (builder) #1 {suffix}"),
            format!("[{stamp}] login:"),
        ]
        .join("\n")
            + "\n"
    }

    fn boot_mark(id: &str, pattern: &str, stage: u32) -> BootMarkDef {
        BootMarkDef {
            id: id.to_string(),
            pattern: pattern.to_string(),
            flags: String::new(),
            title: id.to_string(),
            stage: Some(stage),
            tone: String::new(),
        }
    }

    #[test]
    fn writer_appends_stamped_lines_and_flushes_a_trailing_partial_line() {
        let root = temp_root("writer");
        let mut writer = SerialLogWriter::new(root.clone(), "/dev/ttyUSB0");
        writer.push_at(b"boot\r\nsecond\n", at(2026, Month::December, 22, 9, 8, 7));
        writer.push_at(b"no newline", at(2026, Month::December, 22, 9, 8, 8));
        writer.finish_at(at(2026, Month::December, 22, 9, 8, 8));
        let file = port_log_directory(&root, "/dev/ttyUSB0").join("2026-12-22.log");
        let body = std::fs::read_to_string(&file).expect("day file");
        assert_eq!(
            body,
            "[2026-12-22 09:08:07] boot\n[2026-12-22 09:08:07] second\n[2026-12-22 09:08:08] no newline\n"
        );
        // A later day rotates into a new day file.
        let mut writer = SerialLogWriter::new(root.clone(), "/dev/ttyUSB0");
        writer.push_at(b"next\n", at(2026, Month::December, 23, 1, 2, 3));
        writer.finish_at(at(2026, Month::December, 23, 1, 2, 3));
        let next = port_log_directory(&root, "/dev/ttyUSB0").join("2026-12-23.log");
        assert_eq!(
            std::fs::read_to_string(next).expect("next day"),
            "[2026-12-23 01:02:03] next\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn day_files_number_lines_and_positions_across_days() {
        let root = temp_root("days");
        write_day(
            &root,
            "COM3",
            "2026-12-19",
            "[2026-12-19 09:00:00] first\r\n[2026-12-19 09:00:01] second\n",
        );
        write_day(&root, "COM3", "2026-12-20", "[2026-12-20 09:00:00] third");
        let meta = query_logs(
            &root,
            "COM3",
            &LogQuery {
                meta: true,
                ..Default::default()
            },
        )
        .expect("meta");
        assert_eq!(meta.total, Some(3));
        assert_eq!(meta.matched, 3);
        assert_eq!(meta.base, Some(0));
        assert_eq!(meta.origin.as_deref(), Some("2026-12-19:0"));
        assert!(meta.lines.is_empty());

        let all = query_logs(&root, "COM3", &LogQuery::default()).expect("all");
        assert_eq!(
            all.lines,
            vec![
                "[2026-12-19 09:00:00] first",
                "[2026-12-19 09:00:01] second",
                "[2026-12-20 09:00:00] third",
            ]
        );
        assert_eq!(
            all.positions.unwrap(),
            vec!["2026-12-19:0", "2026-12-19:29", "2026-12-20:0"]
        );
        assert_eq!(all.numbers.unwrap(), vec![0, 1, 2]);
        assert_eq!(all.total, Some(3));

        let meta_with_at = query_logs(
            &root,
            "COM3",
            &LogQuery {
                meta: true,
                at: Some("start".into()),
                before: Some(0),
                after: Some(0),
                ..Default::default()
            },
        )
        .expect("meta at start");
        assert_eq!(meta_with_at.total, Some(3));
        assert!(meta_with_at.lines.is_empty());
        assert_eq!(meta_with_at.origin.as_deref(), Some("2026-12-19:0"));

        let missing = query_logs(&root, "no-such-port", &LogQuery::default()).expect("empty");
        assert!(missing.lines.is_empty());
        assert_eq!(missing.total, Some(0));
        assert_eq!(missing.origin, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_resolve_positions_and_snap_to_the_nearest_line() {
        let root = temp_root("window");
        write_day(&root, "COM3", "2026-12-19", "aaa\nbbb\n");
        write_day(&root, "COM3", "2026-12-20", "ccc\nddd\n");
        let window = |value: &str, before: usize, after: usize| {
            query_logs(
                &root,
                "COM3",
                &LogQuery {
                    at: Some(value.to_string()),
                    before: Some(before),
                    after: Some(after),
                    ..Default::default()
                },
            )
            .expect("window")
        };
        let exact = window("2026-12-19:0", 0, 0);
        assert_eq!(exact.lines, vec!["aaa"]);
        assert_eq!(exact.at, Some(Some("2026-12-19:0".into())));
        assert_eq!(exact.snapped, Some(false));
        assert_eq!(exact.more_before, Some(false));
        assert_eq!(exact.more_after, Some(true));

        let inside = window("2026-12-19:1", 0, 0);
        assert_eq!(inside.lines, vec!["aaa"]);
        assert_eq!(inside.snapped, Some(true));
        assert_eq!(inside.at, Some(Some("2026-12-19:0".into())));

        let past = window("2026-12-19:99", 0, 0);
        assert_eq!(past.lines, vec!["ccc"]);
        assert_eq!(past.at, Some(Some("2026-12-20:0".into())));
        assert_eq!(past.snapped, Some(true));

        let last = window("2026-12-20:99", 0, 0);
        assert_eq!(last.lines, vec!["ddd"]);
        assert_eq!(last.at, Some(Some("2026-12-20:4".into())));

        let purged = window("2026-12-18:0", 0, 0);
        assert_eq!(purged.lines, vec!["aaa"]);
        assert_eq!(purged.snapped, Some(true));

        let wide = window("2026-12-20:0", 1, 1);
        assert_eq!(wide.lines, vec!["bbb", "ccc", "ddd"]);
        assert_eq!(wide.numbers.unwrap(), vec![1, 2, 3]);
        assert_eq!(
            wide.positions.unwrap(),
            vec!["2026-12-19:4", "2026-12-20:0", "2026-12-20:4"]
        );
        assert_eq!(wide.more_before, Some(true));
        assert_eq!(wide.more_after, Some(false));

        let start = window("start", 0, 2);
        assert_eq!(start.lines, vec!["aaa", "bbb"]);
        assert_eq!(start.at, Some(None));
        assert_eq!(start.snapped, Some(false));
        let end = window("end", 1, 0);
        assert_eq!(end.lines, vec!["ddd"]);
        assert_eq!(end.at, Some(None));
        assert_eq!(end.more_before, Some(true));

        let line = window("line:1", 0, 0);
        assert_eq!(line.lines, vec!["bbb"]);
        assert_eq!(line.snapped, Some(false));
        let snapped = window("line:99", 0, 0);
        assert_eq!(snapped.lines, vec!["ddd"]);
        assert_eq!(snapped.snapped, Some(true));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn searches_filter_stamp_range_grep_regex_hits_and_from_line() {
        let root = temp_root("search");
        write_day(
            &root,
            "COM3",
            "2026-12-19",
            "[2026-12-19 09:00:00] first\n[2026-12-19 09:00:01] second\n",
        );
        write_day(
            &root,
            "COM3",
            "2026-12-20",
            "[2026-12-20 09:00:00] third\nLinux version 6.6.36 (builder)\n",
        );
        let grep = |value: &str, regex: bool| {
            query_logs(
                &root,
                "COM3",
                &LogQuery {
                    grep: Some(value.to_string()),
                    regex,
                    ..Default::default()
                },
            )
            .expect("grep")
        };
        assert_eq!(
            grep("SECOND", false).lines,
            vec!["[2026-12-19 09:00:01] second"]
        );
        assert_eq!(grep("Linux", false).matched, 1);
        assert_eq!(grep("linux", true).matched, 0);

        let hits = query_logs(
            &root,
            "COM3",
            &LogQuery {
                grep: Some("linux".into()),
                hits: true,
                max_hits: Some(1),
                ..Default::default()
            },
        )
        .expect("hits");
        assert_eq!(hits.lines, Vec::<String>::new());
        assert_eq!(hits.hits, Some(vec![3]));
        assert_eq!(hits.hits_truncated, Some(false));

        let limited = query_logs(
            &root,
            "COM3",
            &LogQuery {
                limit: Some(2),
                ..Default::default()
            },
        )
        .expect("limit");
        assert_eq!(limited.lines.len(), 2);
        assert_eq!(limited.matched, 4);
        assert!(limited.truncated);
        assert_eq!(limited.numbers.unwrap(), vec![2, 3]);

        let first = query_logs(
            &root,
            "COM3",
            &LogQuery {
                limit: Some(2),
                first: true,
                from_line: Some(1),
                ..Default::default()
            },
        )
        .expect("first");
        assert_eq!(first.numbers.unwrap(), vec![1, 2]);
        assert_eq!(first.matched, 3);

        let ranged = query_logs(
            &root,
            "COM3",
            &LogQuery {
                since: Some("2026-12-19 09:00:01".into()),
                until: Some("2026-12-20 09:00:00".into()),
                ..Default::default()
            },
        )
        .expect("range");
        assert!(ranged.lines.iter().any(|line| line.contains("second")));
        assert!(ranged.lines.iter().any(|line| line.contains("third")));
        assert!(!ranged.lines.iter().any(|line| line.contains("first")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn marks_and_boot_slicing_group_k3_boots_across_days() {
        let root = temp_root("boots");
        let first = format!(
            "[2026-12-19 23:59:58] noise\n{}",
            k3_boot("2026-12-19 23:59:59", "first")
        );
        let second = k3_boot("2026-12-20 09:00:00", "second");
        write_day(&root, "COM3", "2026-12-19", &first);
        write_day(&root, "COM3", "2026-12-20", &second);
        let defs = default_boot_marks();
        let marked = query_logs(
            &root,
            "COM3",
            &LogQuery {
                marks: defs.clone(),
                max_marks: Some(100_000),
                ..Default::default()
            },
        )
        .expect("marks");
        assert!(marked.lines.is_empty());
        assert_eq!(marked.matched, 0);
        let marks = marked.marks.expect("marks");
        let pairs: Vec<(usize, &str)> = marks
            .iter()
            .map(|mark| (mark.line, mark.id.as_str()))
            .collect();
        assert_eq!(
            &pairs[..6],
            &[
                (1, "rom"),
                (2, "spl"),
                (3, "opensbi"),
                (4, "uboot"),
                (5, "linux"),
                (7, "rom")
            ]
        );
        let (listed, total) = boot_groups(&root, "COM3").expect("boot groups");
        assert_eq!(total, 13);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[1].start_line, 7);
        let boots = group_boots(&marks, &defs, 13);
        assert_eq!(boots.len(), 2);
        assert_eq!(boots[0].start_line, 1);
        assert_eq!(boots[0].end_line, 7);
        assert_eq!(boots[1].start_line, 7);
        assert_eq!(boots[1].end_line, 13);
        assert_eq!(boot_start_line(&marks, &defs, 1), Some(7));
        assert_eq!(boot_start_line(&marks, &defs, 2), Some(1));
        assert_eq!(boot_start_line(&marks, &defs, 99), Some(1));

        let latest = query_logs(
            &root,
            "COM3",
            &LogQuery {
                boot: Some(1),
                ..Default::default()
            },
        )
        .expect("boot");
        assert_eq!(latest.matched, 6);
        assert_eq!(latest.lines.len(), 6);
        assert!(latest.lines[0].contains("sys: 0x10001200"));
        assert_eq!(latest.numbers.unwrap().first().copied(), Some(7));

        // Marks without a grep answer only the mark lines, as boardlab's
        // readLog does: lines stay empty and marks name the selected boots.
        let marked_boot = query_logs(
            &root,
            "COM3",
            &LogQuery {
                boot: Some(1),
                marks: defs.clone(),
                ..Default::default()
            },
        )
        .expect("boot marks");
        assert!(marked_boot.lines.is_empty());
        assert_eq!(marked_boot.marks.unwrap()[0].line, 7);

        let both = query_logs(
            &root,
            "COM3",
            &LogQuery {
                boot: Some(2),
                grep: Some("second".into()),
                ..Default::default()
            },
        )
        .expect("boot grep");
        assert_eq!(both.lines.len(), 1);
        assert!(both.lines[0].contains("second"));

        // Explicit boot marks (a vendor ROM line, say) drive the slice too.
        let custom = vec![boot_mark("rom", "sys: 0x10001200", 0)];
        let custom_boot = query_logs(
            &root,
            "COM3",
            &LogQuery {
                boot: Some(1),
                grep: Some("login".into()),
                marks: custom,
                ..Default::default()
            },
        )
        .expect("custom boot");
        assert_eq!(custom_boot.lines.len(), 1);
        assert!(custom_boot.lines.iter().all(|line| line.contains("login")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn query_string_parsing_validates_parameters() {
        let parsed = parse_query_string(
            "since=2026-12-19&until=2026-12-20%2009:00:00&grep=OpenSBI&regex=1&hits=1&maxHits=10&fromLine=3&boot=1&maxMarks=100&marks=%5B%7B%22id%22%3A%22rom%22%2C%22pattern%22%3A%22sys%22%7D%5D",
        )
        .expect("parse");
        assert_eq!(parsed.since.as_deref(), Some("2026-12-19 00:00:00"));
        assert_eq!(parsed.until.as_deref(), Some("2026-12-20 09:00:00"));
        assert_eq!(parsed.grep.as_deref(), Some("OpenSBI"));
        assert!(parsed.regex && parsed.hits && !parsed.meta);
        assert_eq!(parsed.max_hits, Some(10));
        assert_eq!(parsed.from_line, Some(3));
        assert_eq!(parsed.boot, Some(1));
        assert_eq!(parsed.max_marks, Some(100));
        assert_eq!(parsed.marks.len(), 1);
        assert!(matches!(
            parse_query_string("boot=0"),
            Err(LogError::Invalid(_))
        ));
        assert!(matches!(
            parse_query_string("boot=01"),
            Err(LogError::Invalid(_))
        ));
        assert!(matches!(
            parse_query_string("at=bad%20at"),
            Err(LogError::Invalid(_))
        ));
        assert!(matches!(
            parse_query_string("marks=nope"),
            Err(LogError::Invalid(_))
        ));
        assert!(matches!(
            parse_query_string("since=tomorrow"),
            Err(LogError::Invalid(_))
        ));
    }

    #[test]
    fn timestamps_are_recognized_only_in_the_log_stamp_form() {
        assert_eq!(
            line_timestamp("[2026-12-22 09:08:07] boot"),
            Some("2026-12-22 09:08:07")
        );
        assert_eq!(line_timestamp("boot"), None);
        assert_eq!(line_timestamp("[2026-12-22 09:08:07"), None);
    }

    #[test]
    fn json_serializes_boardlab_field_names() {
        let root = temp_root("json");
        write_day(&root, "COM3", "2026-12-19", "a\nb\n");
        let window = query_logs(
            &root,
            "COM3",
            &LogQuery {
                at: Some("start".into()),
                after: Some(1),
                ..Default::default()
            },
        )
        .expect("window");
        let value = serde_json::to_value(&window).expect("json");
        assert_eq!(value["moreAfter"], json!(true));
        assert_eq!(value["moreBefore"], json!(false));
        assert_eq!(value["at"], serde_json::Value::Null);
        assert_eq!(value["snapped"], json!(false));
        assert_eq!(value["positions"][0], json!("2026-12-19:0"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
