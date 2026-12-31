//! `runs.jsonl` and its monthly gzip archives (spec 0.2 P11, replacing D27's
//! 30-day prune). [`append`] rotates and appends under the caller's state
//! lock; [`read`] gives `report` the lines of a period; [`stats`] gives
//! `doctor` the sizes.
//!
//! Archives are `runs-YYYY-MM.jsonl.gz`, named for the month of their first
//! readable line, then `-2`, `-3`, … when that name is taken (a crash, a
//! clock jump, a size rotation). They are kept forever: about 2–5 MB of
//! gzip a year at linuxpc's rate.
//!
//! What an archive can hold (rv020r_archive_month_label): a rotation runs
//! just before an append, so every line of an archive ends no later than
//! the first line of the next file (the next archive, or `runs.jsonl` for
//! the newest). An archive named M therefore holds lines from M up to the
//! next file's month, which is more than M when a size rotation, a failing
//! rotation or a clock jump let later months in. [`read`] opens an archive
//! when that span meets the period. Only a clock jump backwards can put a
//! line before its archive's name; that is not handled.
//!
//! A pruned holder's run ended when it was last seen, which can be a month
//! before the prune. Such a line goes straight to the archive whose span
//! covers its month ([`archive_late`]), never behind a newer line of
//! `runs.jsonl`, where the next archive's name would hide it.
//!
//! Rotation is best effort (rv020r_rotation_failure_wedges): a failure is
//! one stderr line and the append still happens, because the append runs
//! under the state lock inside a prune and failing it would wedge the host.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::Context;
use flate2::Compression;
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use serde::Serialize;

use crate::state::RunRecord;

pub const LIVE: &str = "runs.jsonl";
/// P11: a busy month rotates once the live file passes this, so it can't
/// grow without bound. Doctor warns above it: rotation is failing.
pub const LIVE_MAX_BYTES: u64 = 16 * 1024 * 1024;
/// P11: doctor warns once the archives pass this.
pub const ARCHIVES_WARN_BYTES: u64 = 256 * 1024 * 1024;

/// Appends `records` to `runs.jsonl`, rotating it first when its first line
/// is from an earlier UTC month than `now_ms` or it has passed
/// [`LIVE_MAX_BYTES`]. The caller holds the state lock, so nothing appends
/// between the archive and the truncate. A record that ended in an
/// earlier month than `now_ms` goes to that month's archive instead.
pub fn append(dir: &Path, records: &[RunRecord], now_ms: u64) -> anyhow::Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    let now_month = &crate::admit::rfc3339(now_ms)[..7];
    let rotated = rotate(dir, now_month)
        .inspect_err(|e| {
            eprintln!("muzzle: runs.jsonl rotation failed: {e:#}; appending anyway");
        })
        .is_ok();
    let mut live = Vec::new();
    let mut late: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
    for r in records {
        let month = r.end.get(..7).filter(|m| month_start(m).is_some());
        let lines = match month {
            Some(m) if rotated && m < now_month => late.entry(m).or_default(),
            _ => &mut live,
        };
        serde_json::to_writer(&mut *lines, r)?;
        lines.push(b'\n');
    }
    let mut buf = Vec::new();
    for (month, lines) in late {
        if let Err(e) = archive_late(dir, month, &lines) {
            eprintln!("muzzle: archiving a run of {month} failed: {e:#}; appending it instead");
            buf.extend(lines);
        }
    }
    buf.extend(live);
    if buf.is_empty() {
        return Ok(());
    }
    let path = dir.join(LIVE);
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut f| f.write_all(&buf))
        .with_context(|| format!("appending to {}", path.display()))
}

fn rotate(dir: &Path, now_month: &str) -> anyhow::Result<()> {
    let path = dir.join(LIVE);
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("opening {}", path.display())),
    };
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(());
    }
    // Torn or hand-edited lines are skipped. A file with no readable `end`
    // never forces a month rotation; the size bound still applies, named
    // for now.
    let month = first_month(BufReader::new(file))?.unwrap_or_else(|| now_month.to_string());
    if month.as_str() >= now_month && len <= LIVE_MAX_BYTES {
        return Ok(());
    }
    archive(dir, &month)?;
    // Only after the archive is durable: a crash before this leaves the
    // lines in both files, which `read` drops as duplicates.
    File::create(&path).with_context(|| format!("truncating {}", path.display()))?;
    Ok(())
}

/// Gzips `runs.jsonl` into the next free `runs-<month>[-N].jsonl.gz`.
/// Leaves `runs.jsonl` as it was.
fn archive(dir: &Path, month: &str) -> anyhow::Result<PathBuf> {
    let dest = (1..)
        .map(|n| dir.join(archive_name(month, n)))
        .find(|p| !p.exists())
        .expect("an unbounded range has a free name");
    write_archive(dir, month, &dest, None, &mut File::open(dir.join(LIVE))?)?;
    Ok(dest)
}

/// Adds `lines`, which ended in `month`, to the newest archive named no
/// later than it: the one whose span (see the module docs) covers `month`.
/// A new `runs-<month>` between two archives would instead cut short the
/// span of the one before it, so one is made only when none is that old.
fn archive_late(dir: &Path, month: &str, mut lines: &[u8]) -> anyhow::Result<()> {
    let covering = archives(dir)?
        .into_iter()
        .rfind(|(m, _, _)| m.as_str() <= month)
        .map(|(_, _, path)| path);
    let dest = covering
        .clone()
        .unwrap_or_else(|| dir.join(archive_name(month, 1)));
    write_archive(dir, month, &dest, covering.as_deref(), &mut lines)
}

/// Writes `lines` gzipped to `dest`, after the bytes of the archive `keep`
/// if given (a gzip file may have several members): temp file, fsync,
/// rename, so a crash leaves the old archive or the new one. An added member
/// starts with a newline: the archive may end in a line a crash tore, which
/// would swallow the first added one. Readers skip the blank line.
fn write_archive(
    dir: &Path,
    month: &str,
    dest: &Path,
    keep: Option<&Path>,
    lines: &mut dyn Read,
) -> anyhow::Result<()> {
    let tmp = dir.join(format!("runs-{month}.jsonl.gz.tmp"));
    // A crash mid-archive leaves the temp file; an empty directory there is
    // cleared too. Anything else makes the create below fail, which
    // `append` survives.
    let _ = fs::remove_file(&tmp).or_else(|_| fs::remove_dir(&tmp));
    let mut write = || -> anyhow::Result<()> {
        let mut out = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        if let Some(old) = keep {
            File::open(old)
                .and_then(|mut f| io::copy(&mut f, &mut out))
                .with_context(|| format!("copying {}", old.display()))?;
        }
        let mut gz = GzEncoder::new(out, Compression::default());
        if keep.is_some() {
            gz.write_all(b"\n")?;
        }
        io::copy(lines, &mut gz)?;
        gz.finish()?
            .sync_all()
            .with_context(|| format!("syncing {}", tmp.display()))?;
        fs::rename(&tmp, dest).with_context(|| format!("renaming to {}", dest.display()))
    };
    let written = write();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written?;
    // The rename is durable only once the directory is. Best effort: not
    // every filesystem lets a directory be fsynced.
    let _ = File::open(dir).and_then(|d| d.sync_all());
    Ok(())
}

fn archive_name(month: &str, n: u32) -> String {
    if n == 1 {
        format!("runs-{month}.jsonl.gz")
    } else {
        format!("runs-{month}-{n}.jsonl.gz")
    }
}

/// `YYYY-MM` of the first line with a readable `end`.
fn first_month(r: impl BufRead) -> io::Result<Option<String>> {
    for line in r.split(b'\n') {
        if let Some(m) = line_month(&String::from_utf8_lossy(&line?)) {
            return Ok(Some(m));
        }
    }
    Ok(None)
}

/// `YYYY-MM` of a line's `end`, which is RFC 3339 UTC.
fn line_month(line: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct End {
        end: String,
    }
    let end = serde_json::from_str::<End>(line.trim_end()).ok()?.end;
    let m = end.get(..7)?;
    month_start(m).is_some().then(|| m.to_string())
}

/// Unix seconds at the start of month `YYYY-MM`, UTC.
fn month_start(m: &str) -> Option<f64> {
    let (y, mo) = m.split_once('-')?;
    if y.len() != 4 || mo.len() != 2 {
        return None;
    }
    let date = jiff::civil::Date::new(y.parse().ok()?, mo.parse().ok()?, 1).ok()?;
    let ts = date.to_zoned(jiff::tz::TimeZone::UTC).ok()?.timestamp();
    Some(ts.as_second() as f64)
}

/// `[start, end)` of month `YYYY-MM` in Unix seconds.
fn month_span(m: &str) -> Option<(f64, f64)> {
    let start = month_start(m)?;
    let (y, mo) = m.split_once('-')?;
    let (y, mo): (i32, u32) = (y.parse().ok()?, mo.parse().ok()?);
    let next = if mo == 12 {
        format!("{:04}-01", y + 1)
    } else {
        format!("{y:04}-{:02}", mo + 1)
    };
    Some((start, month_start(&next)?))
}

/// The archives in `dir` as `(month, suffix, path)`, oldest first.
fn archives(dir: &Path) -> anyhow::Result<Vec<(String, u32, PathBuf)>> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("listing {}", dir.display())),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(stem) = name
            .to_str()
            .and_then(|n| n.strip_prefix("runs-")?.strip_suffix(".jsonl.gz"))
        else {
            continue;
        };
        let (month, n) = match stem.get(7..) {
            Some("") => (&stem[..7], 1),
            Some(rest) => match rest.strip_prefix('-').and_then(|n| n.parse().ok()) {
                Some(n) => (&stem[..7], n),
                None => continue,
            },
            None => continue,
        };
        if month_start(month).is_some() {
            out.push((month.to_string(), n, entry.path()));
        }
    }
    out.sort();
    Ok(out)
}

/// The run lines of `period` (`[since, until)` in Unix seconds; `None` is
/// everything): every archive whose span (see the module docs) meets it,
/// then `runs.jsonl`. A line already seen in an earlier file is dropped:
/// that is a crash between archive and truncate. Repeats inside one file
/// are kept, since a loop of fast runs writes identical lines
/// (rv020r_dedupe_drops_runs). Archives outside the period are never
/// opened. Lines inside a read archive are not filtered: `report` filters
/// by period itself.
pub fn read(dir: &Path, period: Option<(f64, f64)>) -> anyhow::Result<String> {
    let live_path = dir.join(LIVE);
    let live = match fs::read(&live_path) {
        Ok(bytes) => into_log_text(bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", live_path.display())),
    };
    let list = archives(dir)?;
    if list.is_empty() {
        return load(&[], live);
    }
    // The month each archive's lines can reach: that of the next file's
    // first line. Unknown (an empty live file) means unbounded.
    let live_month = first_month(live.as_bytes())?;
    let nexts = list
        .iter()
        .skip(1)
        .map(|(m, _, _)| Some(m.clone()))
        .chain([live_month]);
    let mut paths = Vec::new();
    for ((month, _, path), next) in list.iter().zip(nexts) {
        if let Some((since, until)) = period {
            let start = month_start(month).unwrap_or(f64::NEG_INFINITY);
            let end = next
                .and_then(|n| month_span(&n))
                .map_or(f64::INFINITY, |(_, e)| e);
            if start >= until || since >= end {
                continue;
            }
        }
        paths.push(path.as_path());
    }
    load(&paths, live)
}

/// The newest archive and `runs.jsonl`, deduped as [`read`] does: enough
/// for doctor to see the last runs right after a rotation
/// (rv020r_doctor_live_only) without reading the whole history.
pub fn recent(dir: &Path) -> anyhow::Result<String> {
    let live = match fs::read(dir.join(LIVE)) {
        Ok(bytes) => into_log_text(bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let list = archives(dir)?;
    let newest: Vec<&Path> = list
        .last()
        .map(|(_, _, p)| p.as_path())
        .into_iter()
        .collect();
    load(&newest, live)
}

/// 0.2.3 S2: how many recent clean runs of a `(repo, rule)` its typical time
/// is taken over, and how many it needs before it has one.
const TYPICAL_WINDOW: usize = 50;
const TYPICAL_MIN_RUNS: usize = 10;

/// A `(repo, rule)` key, as `status` looks it up.
pub type RuleKey = (String, String);
/// Each key's typical run time in whole seconds, from [`typical`].
pub type Typical = HashMap<RuleKey, u64>;

/// 0.2.3 S2, S5: the typical run time, in whole seconds, of each of `keys`:
/// the nearest-rank p90 of `ran_s` over its last [`TYPICAL_WINDOW`] runs
/// with `exit == 0` and no `killed`, read from the live `runs.jsonl` only.
/// A key with fewer than [`TYPICAL_MIN_RUNS`] such runs is absent. Lines
/// that don't parse are skipped; a missing file is no history.
pub fn typical(dir: &Path, keys: &HashSet<RuleKey>) -> anyhow::Result<Typical> {
    if keys.is_empty() {
        return Ok(Typical::new());
    }
    let path = dir.join(LIVE);
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Typical::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    typical_from_reader(file, keys).with_context(|| format!("reading {}", path.display()))
}

fn typical_from_reader(reader: impl Read + Seek, keys: &HashSet<RuleKey>) -> io::Result<Typical> {
    let mut runs: HashMap<RuleKey, Vec<f64>> =
        keys.iter().map(|key| (key.clone(), Vec::new())).collect();
    let rules: HashSet<String> = keys.iter().map(|(_, rule)| format!("\"{rule}\"")).collect();
    let mut remaining = runs.len();
    read_lines_backwards(reader, |line| {
        // Escaped keys and values can spell an otherwise absent rule. Let
        // serde decide on escaped lines or lines that aren't valid UTF-8.
        if std::str::from_utf8(line)
            .is_ok_and(|text| !text.contains('\\') && !rules.iter().any(|rule| text.contains(rule)))
        {
            return true;
        }
        let Ok(r) = serde_json::from_slice::<RunRecord>(line) else {
            return true;
        };
        if r.exit != Some(0) || r.killed.is_some() {
            return true;
        }
        let (Some(repo), Some(rule)) = (r.repo, r.rule) else {
            return true;
        };
        if let Some(times) = runs
            .get_mut(&(repo, rule))
            .filter(|t| t.len() < TYPICAL_WINDOW)
        {
            times.push(r.ran_s);
            if times.len() == TYPICAL_WINDOW {
                remaining -= 1;
            }
        }
        remaining > 0
    })?;
    Ok(runs
        .into_iter()
        .filter_map(|(key, mut last)| {
            if last.len() < TYPICAL_MIN_RUNS {
                return None;
            }
            last.sort_by(f64::total_cmp);
            // Nearest rank: the ceil(0.9 n)-th smallest.
            let p90 = last[(last.len() * 9).div_ceil(10) - 1];
            // `as` saturates: a negative or NaN `ran_s` reads as 0.
            Some((key, p90.ceil() as u64))
        })
        .collect())
}

/// Visits complete lines from the end of a file until the visitor returns false.
fn read_lines_backwards(
    mut reader: impl Read + Seek,
    mut visit: impl FnMut(&[u8]) -> bool,
) -> io::Result<()> {
    let mut offset = reader.seek(SeekFrom::End(0))?;
    let mut chunk = [0; 32 * 1024];
    // Keep a split line backwards so long lines can span several chunks
    // without repeatedly shifting or decoding their bytes.
    let mut split_line = Vec::new();
    while offset > 0 {
        let len = offset.min(chunk.len() as u64) as usize;
        offset -= len as u64;
        reader.seek(SeekFrom::Start(offset))?;
        if let Err(err) = reader.read_exact(&mut chunk[..len]) {
            if err.kind() == io::ErrorKind::UnexpectedEof {
                // Concurrent log rotation truncated the file mid-scan; keep
                // whatever complete lines were already collected.
                return Ok(());
            }
            return Err(err);
        }
        let mut lines = chunk[..len].rsplit(|&b| b == b'\n');
        split_line.extend(lines.next().unwrap_or_default().iter().rev());
        if let Some(head) = lines.next_back() {
            split_line.reverse();
            if !visit(&split_line) || !lines.all(&mut visit) {
                return Ok(());
            }
            split_line.clear();
            split_line.extend(head.iter().rev());
        }
    }
    if !split_line.is_empty() {
        split_line.reverse();
        visit(&split_line);
    }
    Ok(())
}

/// Gunzips `archives`, then appends `live`, as one deduped text.
fn load(archives: &[&Path], mut live: String) -> anyhow::Result<String> {
    if archives.is_empty() {
        // Match dedupe_across's line endings while reusing the common
        // single-file input as-is.
        if live.contains("\r\n") {
            live = live.replace("\r\n", "\n");
        }
        if !live.is_empty() && !live.ends_with('\n') {
            live.push('\n');
        }
        return Ok(live);
    }
    let mut texts = Vec::new();
    for path in archives {
        let mut bytes = Vec::new();
        File::open(path)
            .and_then(|f| MultiGzDecoder::new(f).read_to_end(&mut bytes))
            .with_context(|| format!("reading {}", path.display()))?;
        texts.push(into_log_text(bytes));
    }
    texts.push(live);
    Ok(dedupe_across(&texts))
}

fn into_log_text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// The lines of `texts` in order, minus any line that appeared in an
/// earlier text; repeats within one text stay.
fn dedupe_across(texts: &[String]) -> String {
    let mut earlier: HashSet<&str> = HashSet::new();
    let mut out = String::new();
    for (i, text) in texts.iter().enumerate() {
        for line in text.lines().filter(|l| !earlier.contains(l)) {
            out.push_str(line);
            out.push('\n');
        }
        if i + 1 < texts.len() {
            earlier.extend(text.lines());
        }
    }
    out
}

/// What doctor shows of the run log (P11).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Stats {
    pub live_bytes: u64,
    pub archives: usize,
    pub archive_bytes: u64,
    /// `YYYY-MM` of the oldest archive.
    pub oldest_month: Option<String>,
}

pub fn stats(dir: &Path) -> anyhow::Result<Stats> {
    let live_bytes = match fs::metadata(dir.join(LIVE)) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e.into()),
    };
    let list = archives(dir)?;
    let mut archive_bytes = 0;
    for (_, _, p) in &list {
        archive_bytes += fs::metadata(p)?.len();
    }
    Ok(Stats {
        live_bytes,
        archives: list.len(),
        archive_bytes,
        oldest_month: list.first().map(|(m, _, _)| m.clone()),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::state::Killed;

    const DAY: u64 = 86_400_000;

    /// 2026-11-15T00:00:00Z in ms.
    fn nov15() -> u64 {
        "2026-11-15T00:00:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond() as u64
    }

    fn rec(end_ms: u64) -> RunRecord {
        let mut r: RunRecord = serde_json::from_value(json!({
            "v":1,"end":"x","rule":null,"slots":1,"class":"high","cfg":null,"agent":null,
            "cwd":"/","waited_s":0.0,"ran_s":0.0,"exit":0,"killed":null,"cpu_s":null,
            "mem_peak_mb":null,"enforced":false,"nested":false,"kept":false,"budget":4
        }))
        .unwrap();
        r.end = crate::admit::rfc3339(end_ms);
        r
    }

    fn gunzip(p: &Path) -> String {
        let mut s = String::new();
        MultiGzDecoder::new(File::open(p).unwrap())
            .read_to_string(&mut s)
            .unwrap();
        s
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn month_rollover_archives_the_previous_month() {
        let dir = tempfile::tempdir().unwrap();
        let oct = nov15() - 20 * DAY;
        append(dir.path(), &[rec(oct), rec(oct + DAY)], oct + DAY).unwrap();
        // Same month: no rotation.
        assert_eq!(names(dir.path()), ["runs.jsonl"]);
        append(dir.path(), &[rec(nov15())], nov15()).unwrap();
        assert_eq!(names(dir.path()), ["runs-2026-10.jsonl.gz", "runs.jsonl"]);
        let old = gunzip(&dir.path().join("runs-2026-10.jsonl.gz"));
        assert_eq!(old.lines().count(), 2);
        assert!(old.contains("2026-10-26T"), "{old}");
        let live = fs::read_to_string(dir.path().join(LIVE)).unwrap();
        assert_eq!(live.lines().count(), 1);
        assert!(live.contains("2026-11-15T"));
        // Everything is still readable as one log.
        assert_eq!(read(dir.path(), None).unwrap().lines().count(), 3);
    }

    #[test]
    fn size_rollover_and_taken_names_get_a_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join(LIVE);
        let line = serde_json::to_string(&rec(nov15())).unwrap() + "\n";
        // Under the bound: nothing rotates.
        fs::write(&live, line.repeat((LIVE_MAX_BYTES as usize) / line.len())).unwrap();
        append(dir.path(), &[rec(nov15())], nov15()).unwrap();
        assert_eq!(names(dir.path()), ["runs.jsonl"]);
        // Past it: same month, so the name is free and then -2.
        append(dir.path(), &[rec(nov15())], nov15()).unwrap();
        assert_eq!(names(dir.path()), ["runs-2026-11.jsonl.gz", "runs.jsonl"]);
        assert!(fs::metadata(&live).unwrap().len() < 1000);
        fs::write(
            &live,
            line.repeat((LIVE_MAX_BYTES as usize) / line.len() + 2),
        )
        .unwrap();
        append(dir.path(), &[rec(nov15())], nov15()).unwrap();
        assert_eq!(
            names(dir.path()),
            [
                "runs-2026-11-2.jsonl.gz",
                "runs-2026-11.jsonl.gz",
                "runs.jsonl"
            ]
        );
        let s = stats(dir.path()).unwrap();
        assert_eq!(
            (s.archives, s.oldest_month.as_deref()),
            (2, Some("2026-11"))
        );
        assert!(s.archive_bytes > 0 && s.live_bytes < 1000, "{s:?}");
    }

    #[test]
    fn crash_between_rename_and_truncate_leaves_duplicates_read_drops() {
        let dir = tempfile::tempdir().unwrap();
        let oct = nov15() - 20 * DAY;
        append(dir.path(), &[rec(oct), rec(oct + 1000)], oct).unwrap();
        // The crash: archived, never truncated.
        archive(dir.path(), "2026-10").unwrap();
        assert_eq!(read(dir.path(), None).unwrap().lines().count(), 2);
        // The next append archives the same lines again under -2.
        append(dir.path(), &[rec(nov15())], nov15()).unwrap();
        assert!(dir.path().join("runs-2026-10-2.jsonl.gz").exists());
        let text = read(dir.path(), None).unwrap();
        assert_eq!(text.lines().count(), 3, "{text}");
    }

    #[test]
    fn read_skips_archives_outside_the_period_unopened() {
        let dir = tempfile::tempdir().unwrap();
        // Not gzip: opening it is an error, so a pass proves it was skipped.
        fs::write(dir.path().join("runs-2026-09.jsonl.gz"), "not gzip").unwrap();
        let oct = nov15() - 20 * DAY;
        append(dir.path(), &[rec(oct)], oct).unwrap();
        append(dir.path(), &[rec(nov15())], nov15()).unwrap();
        // September's lines can reach October's first line, so it is
        // skipped only from November on.
        let nov = month_start("2026-11").unwrap();
        let text = read(dir.path(), Some((nov, f64::INFINITY))).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(read(dir.path(), Some((nov - 1.0, f64::INFINITY))).is_err());
        assert!(read(dir.path(), None).is_err());
        // Before September: every archive is skipped; the live file is
        // always read.
        let aug = month_start("2026-08").unwrap();
        let text = read(dir.path(), Some((0.0, aug))).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
    }

    /// rv020r_dedupe_drops_runs: a loop of fast runs writes identical
    /// lines into one file; all of them count.
    #[test]
    fn repeats_inside_one_file_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let oct = nov15() - 20 * DAY;
        let same: Vec<RunRecord> = (0..200).map(|_| rec(oct)).collect();
        append(dir.path(), &same, oct).unwrap();
        assert_eq!(read(dir.path(), None).unwrap().lines().count(), 200);
        // Archived, the same 200 still count once each.
        append(dir.path(), &vec![rec(nov15()); 3], nov15()).unwrap();
        assert!(dir.path().join("runs-2026-10.jsonl.gz").exists());
        assert_eq!(read(dir.path(), None).unwrap().lines().count(), 203);
    }

    /// rv020r_rotation_failure_wedges: a rotation that can't write its
    /// archive still appends, and later clears a stale temp file.
    #[test]
    fn a_failing_rotation_still_appends() {
        let dir = tempfile::tempdir().unwrap();
        let oct = nov15() - 20 * DAY;
        append(dir.path(), &[rec(oct)], oct).unwrap();
        // A non-empty directory where the temp file goes can't be cleared.
        let tmp = dir.path().join("runs-2026-10.jsonl.gz.tmp");
        fs::create_dir_all(tmp.join("x")).unwrap();
        append(dir.path(), &[rec(nov15())], nov15()).unwrap();
        assert_eq!(read(dir.path(), None).unwrap().lines().count(), 2);
        assert!(!dir.path().join("runs-2026-10.jsonl.gz").exists());
        // Once it can be (empty dir, or a stale file), rotation recovers.
        fs::remove_dir(tmp.join("x")).unwrap();
        append(dir.path(), &[rec(nov15() + 1000)], nov15()).unwrap();
        assert_eq!(names(dir.path()), ["runs-2026-10.jsonl.gz", "runs.jsonl"]);
        assert_eq!(read(dir.path(), None).unwrap().lines().count(), 3);
    }

    /// rv020r_archive_month_label: a torn first line names the archive by
    /// the first readable one, and an archive that holds later months
    /// (here, a size rotation in a month after its name) is read for them.
    #[test]
    fn archives_are_named_and_read_by_their_readable_lines() {
        let dir = tempfile::tempdir().unwrap();
        let oct = nov15() - 20 * DAY;
        let line = |ms| serde_json::to_string(&rec(ms)).unwrap() + "\n";
        fs::write(dir.path().join(LIVE), format!("torn\n{}", line(oct))).unwrap();
        append(dir.path(), &[rec(nov15())], nov15()).unwrap();
        assert_eq!(names(dir.path()), ["runs-2026-10.jsonl.gz", "runs.jsonl"]);

        // October's archive is followed by one named October that holds
        // November and December lines too, then December's live file.
        let dir = tempfile::tempdir().unwrap();
        let dec = nov15() + 20 * DAY;
        fs::write(dir.path().join(LIVE), line(oct)).unwrap();
        archive(dir.path(), "2026-10").unwrap();
        fs::write(
            dir.path().join(LIVE),
            line(oct) + &line(nov15()) + &line(dec),
        )
        .unwrap();
        archive(dir.path(), "2026-10").unwrap();
        fs::write(dir.path().join(LIVE), line(dec + DAY)).unwrap();
        let nov = month_start("2026-11").unwrap();
        let text = read(dir.path(), Some((nov, nov + 1.0))).unwrap();
        assert!(text.contains("2026-11-15T"), "{text}");
    }

    #[test]
    fn months_and_names() {
        assert_eq!(
            month_span("2026-12").unwrap().1,
            month_start("2027-01").unwrap()
        );
        assert_eq!(month_start("2026-13"), None);
        assert_eq!(
            line_month("{\"end\":\"2026-10-05T00:00:00Z\"}\n").as_deref(),
            Some("2026-10")
        );
        assert_eq!(line_month("torn"), None);
        let dir = tempfile::tempdir().unwrap();
        for n in [
            "runs-2026-10.jsonl.gz",
            "runs-2026-10-3.jsonl.gz",
            "runs-2026-10.jsonl.gz.tmp",
            "runs-2026-1x.jsonl.gz",
            "runs-2026-10-x.jsonl.gz",
        ] {
            fs::write(dir.path().join(n), "").unwrap();
        }
        let a: Vec<(String, u32)> = archives(dir.path())
            .unwrap()
            .into_iter()
            .map(|(m, n, _)| (m, n))
            .collect();
        assert_eq!(a, [("2026-10".into(), 1), ("2026-10".into(), 3)]);
    }

    /// A holder pruned after the month changed ended in the month before.
    /// Behind November's lines it was archived as November, and a report on
    /// October skipped it.
    #[test]
    fn a_run_that_ended_last_month_is_archived_there() {
        let oct = nov15() - 20 * DAY;
        let dec = nov15() + 20 * DAY;
        let oct_only = |dir: &Path| {
            let start = month_start("2026-10").unwrap();
            let text = read(dir, Some((start, start + 1.0))).unwrap();
            text.lines().filter(|l| l.contains("2026-10-")).count()
        };
        let line = |ms| serde_json::to_string(&rec(ms)).unwrap() + "\n";

        // October's archive exists: the late line joins it.
        let dir = tempfile::tempdir().unwrap();
        append(dir.path(), &[rec(oct)], oct).unwrap();
        append(dir.path(), &[rec(nov15())], nov15()).unwrap();
        append(dir.path(), &[rec(oct + 1000), rec(nov15() + 1000)], nov15()).unwrap();
        assert_eq!(names(dir.path()), ["runs-2026-10.jsonl.gz", "runs.jsonl"]);
        let gz = dir.path().join("runs-2026-10.jsonl.gz");
        assert_eq!(gunzip(&gz), line(oct) + "\n" + &line(oct + 1000));
        let live = fs::read_to_string(dir.path().join(LIVE)).unwrap();
        assert_eq!(live, line(nov15()) + &line(nov15() + 1000));
        append(dir.path(), &[rec(dec)], dec).unwrap();
        assert_eq!(oct_only(dir.path()), 2);

        // The prune's own append rotates October out first.
        let dir = tempfile::tempdir().unwrap();
        append(dir.path(), &[rec(oct)], oct).unwrap();
        append(dir.path(), &[rec(nov15()), rec(oct + 1000)], nov15()).unwrap();
        append(dir.path(), &[rec(dec)], dec).unwrap();
        assert_eq!(oct_only(dir.path()), 2);

        // No archive reaches back to October: it gets one.
        let dir = tempfile::tempdir().unwrap();
        append(dir.path(), &[rec(nov15())], nov15()).unwrap();
        append(dir.path(), &[rec(oct)], nov15()).unwrap();
        assert_eq!(names(dir.path()), ["runs-2026-10.jsonl.gz", "runs.jsonl"]);
        append(dir.path(), &[rec(dec)], dec).unwrap();
        assert_eq!(oct_only(dir.path()), 1);
    }

    /// A crash mid-append left October's last line torn, with no newline.
    /// The late line used to run into it, and both were lost.
    #[test]
    fn a_late_line_survives_a_torn_archive_tail() {
        let dir = tempfile::tempdir().unwrap();
        let oct = nov15() - 20 * DAY;
        let line = |ms| serde_json::to_string(&rec(ms)).unwrap() + "\n";
        let torn = &line(oct + 1000)[..40];
        fs::write(dir.path().join(LIVE), line(oct) + torn).unwrap();
        append(dir.path(), &[rec(nov15())], nov15()).unwrap();
        let late = [rec(oct + 2000), rec(oct + 3000)];
        append(dir.path(), &late, nov15()).unwrap();
        assert_eq!(names(dir.path()), ["runs-2026-10.jsonl.gz", "runs.jsonl"]);
        let text = read(dir.path(), None).unwrap();
        let ends: Vec<String> = text
            .lines()
            .filter_map(|l| serde_json::from_str::<RunRecord>(l).ok())
            .map(|r| r.end)
            .collect();
        let want = [oct, oct + 2000, oct + 3000, nov15()].map(crate::admit::rfc3339);
        assert_eq!(ends, want, "{text}");
        // Only the torn line itself is unreadable, blank lines aside.
        let bad = text
            .lines()
            .filter(|l| !l.is_empty() && serde_json::from_str::<RunRecord>(l).is_err());
        assert_eq!(bad.collect::<Vec<_>>(), [torn]);
    }

    /// An October archive that holds December lines too is only opened for
    /// December because the next file starts there. A late November line
    /// must not put a file in between.
    #[test]
    fn a_late_line_keeps_the_span_of_the_archive_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let (oct, dec) = (nov15() - 20 * DAY, nov15() + 20 * DAY);
        let line = |ms| serde_json::to_string(&rec(ms)).unwrap() + "\n";
        fs::write(dir.path().join(LIVE), line(oct) + &line(dec)).unwrap();
        archive(dir.path(), "2026-10").unwrap();
        fs::write(dir.path().join(LIVE), line(dec + DAY)).unwrap();
        append(dir.path(), &[rec(nov15())], dec + DAY).unwrap();
        assert_eq!(names(dir.path()), ["runs-2026-10.jsonl.gz", "runs.jsonl"]);
        for (month, day) in [("2026-11", "2026-11-15T"), ("2026-12", "2026-12-05T")] {
            let start = month_start(month).unwrap();
            let text = read(dir.path(), Some((start, start + 1.0))).unwrap();
            assert!(text.contains(day), "{month}: {text}");
        }
    }

    /// A late line whose archive can't be written is still logged, and a
    /// clock that was ahead for one line doesn't make every later run late.
    #[test]
    fn a_late_line_falls_back_to_the_live_file() {
        let oct = nov15() - 20 * DAY;
        let dir = tempfile::tempdir().unwrap();
        append(dir.path(), &[rec(nov15())], nov15()).unwrap();
        fs::create_dir_all(dir.path().join("runs-2026-10.jsonl.gz.tmp/x")).unwrap();
        append(dir.path(), &[rec(oct)], nov15()).unwrap();
        assert_eq!(read(dir.path(), None).unwrap().lines().count(), 2);

        let dir = tempfile::tempdir().unwrap();
        append(dir.path(), &[rec(nov15() + 400 * DAY)], nov15()).unwrap();
        append(dir.path(), &[rec(nov15())], nov15()).unwrap();
        assert_eq!(names(dir.path()), ["runs.jsonl"]);
    }

    #[test]
    fn an_unreadable_file_never_forces_a_month_rotation() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(LIVE), "torn\n").unwrap();
        append(dir.path(), &[rec(nov15())], nov15()).unwrap();
        assert_eq!(names(dir.path()), ["runs.jsonl"]);
    }

    fn run_line(repo: &str, rule: &str, ran_s: f64, exit: i32, killed: Option<Killed>) -> String {
        let mut r = rec(nov15());
        r.repo = Some(repo.into());
        r.rule = Some(rule.into());
        r.ran_s = ran_s;
        r.exit = Some(exit);
        r.killed = killed;
        serde_json::to_string(&r).unwrap() + "\n"
    }

    fn key(repo: &str, rule: &str) -> RuleKey {
        (repo.into(), rule.into())
    }

    #[test]
    fn typical_is_the_p90_of_the_last_clean_runs_per_key() {
        let dir = tempfile::tempdir().unwrap();
        let mut text = String::new();
        // 60 old slow runs fall out of the 50-run window.
        for _ in 0..60 {
            text += &run_line("/a", "gate", 1000.0, 0, None);
        }
        // Then 1..=50 s: nearest-rank p90 of 50 is the 45th, 45 s.
        for s in 1..=50 {
            text += &run_line("/a", "gate", s as f64 - 0.5, 0, None);
        }
        // Failed and killed runs never count, nor torn lines.
        text += &run_line("/a", "gate", 9999.0, 1, None);
        text += &run_line("/a", "gate", 9999.0, 0, Some(Killed::Timeout));
        text += "torn\n";
        // Same rule, other repo: its own key.
        for _ in 0..10 {
            text += &run_line("/b", "gate", 7.2, 0, None);
        }
        // 11 runs, 1..=11 s: nearest rank is the 10th (ceil 9.9), not the 9th.
        for s in 1..=11 {
            text += &run_line("/d", "gate", s as f64, 0, None);
        }
        // Nine runs: too few.
        for _ in 0..9 {
            text += &run_line("/c", "gate", 7.0, 0, None);
        }
        fs::write(dir.path().join(LIVE), text).unwrap();
        let keys = [
            key("/a", "gate"),
            key("/b", "gate"),
            key("/c", "gate"),
            key("/d", "gate"),
        ]
        .into();
        let t = typical(dir.path(), &keys).unwrap();
        assert_eq!(t.get(&key("/a", "gate")), Some(&45));
        assert_eq!(t.get(&key("/b", "gate")), Some(&8), "rounded up");
        assert_eq!(t.get(&key("/c", "gate")), None);
        assert_eq!(t.get(&key("/d", "gate")), Some(&10));
        // Only asked-for keys are kept.
        let only_b = [key("/b", "gate")].into();
        assert_eq!(typical(dir.path(), &only_b).unwrap().len(), 1);
    }

    fn forward_typical(text: &[u8], keys: &HashSet<RuleKey>) -> Typical {
        let mut times: HashMap<RuleKey, Vec<f64>> = HashMap::new();
        for line in text.split(|&b| b == b'\n') {
            if let Ok(r) = serde_json::from_slice::<RunRecord>(line)
                && r.exit == Some(0)
                && r.killed.is_none()
                && let (Some(repo), Some(rule)) = (r.repo, r.rule)
            {
                let key = (repo, rule);
                if keys.contains(&key) {
                    times.entry(key).or_default().push(r.ran_s);
                }
            }
        }
        times
            .into_iter()
            .filter(|(_, times)| times.len() >= 10)
            .map(|(key, times)| {
                let last = &times[times.len().saturating_sub(50)..];
                let p90 = crate::report::percentile(last, 90.0).unwrap();
                (key, p90.ceil() as u64)
            })
            .collect()
    }

    #[test]
    fn typical_matches_forward_scan_across_chunk_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LIVE);
        let keys = [
            key("/α", "gäte"),
            key("/β", "gäte"),
            key("/γ", "other"),
            key("/α", "missing"),
        ]
        .into();
        let escaped = run_line("/α", "gäte", 100.5, 0, None)
            .replace("\"rule\"", "\"r\\u0075le\"")
            .replace('ä', "\\u00e4");
        let long_repo = "/🌍".repeat(16_385);
        let long_line = run_line(&long_repo, "gäte", 5.0, 0, None);
        let mut text = run_line("/α", "gäte", 999.0, 0, None).repeat(60);
        for i in 1..=59 {
            text += &run_line("/α", "gäte", f64::from(i), 0, None).replace('\n', "\r\n");
            if i < 16 {
                text += &run_line("/β", "gäte", -1.5, 0, None);
            }
            if i < 10 {
                text += &run_line("/γ", "other", 3.0, 0, None);
            }
            text += &run_line("/α", "gäte", 999.0, 1, None);
        }
        text += &long_line;
        text += &escaped;
        let mut large = text.into_bytes();
        let clean_len = large.len();

        large.extend_from_slice(b"\xff\n\r\n{\"v\":1,\"rule\":\"unfinished");
        let long_keys = [key(&long_repo, "gäte")].into();

        for bytes in [
            &[][..],
            b"\n\r\n",
            escaped.as_bytes(),
            &large,
            &large[..clean_len],
        ] {
            fs::write(&path, bytes).unwrap();
            assert_eq!(
                typical(dir.path(), &keys).unwrap(),
                forward_typical(bytes, &keys)
            );
        }
        let without_final_newline = long_line.repeat(10).trim_end().as_bytes().to_vec();
        fs::write(&path, &without_final_newline).unwrap();
        assert_eq!(
            typical(dir.path(), &long_keys).unwrap(),
            forward_typical(&without_final_newline, &long_keys)
        );
    }

    #[test]
    fn typical_stops_reading_once_each_held_key_has_fifty_clean_runs() {
        struct CountReads<R> {
            inner: R,
            bytes: usize,
        }

        impl<R: Read> Read for CountReads<R> {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                let n = self.inner.read(out)?;
                self.bytes += n;
                Ok(n)
            }
        }

        impl<R: Seek> Seek for CountReads<R> {
            fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
                self.inner.seek(pos)
            }
        }

        let mut text = run_line("/a", "gate", 999.0, 0, None).repeat(15_000);
        text += &run_line("/b", "gate", 4.0, 0, None).repeat(50);
        text += &run_line("/a", "gate", 2.0, 0, None).repeat(50);
        text += &run_line("/b", "gate", 800.0, 1, None);
        let keys = [key("/a", "gate"), key("/b", "gate")].into();
        let mut reader = CountReads {
            inner: io::Cursor::new(text.as_bytes()),
            bytes: 0,
        };
        assert_eq!(
            typical_from_reader(&mut reader, &keys).unwrap(),
            [(key("/a", "gate"), 2), (key("/b", "gate"), 4)].into()
        );
        assert!(reader.bytes < text.len() / 2, "read {} bytes", reader.bytes);
    }

    #[test]
    fn live_only_reads_normalize_lines_like_archived_reads() {
        let dir = tempfile::tempdir().unwrap();
        for bytes in [&[][..], b"x\n\nx\n", b"x\r\n\r\nx\r", b"\xff\n"] {
            fs::write(dir.path().join(LIVE), bytes).unwrap();
            let want = dedupe_across(&[String::from_utf8_lossy(bytes).into_owned()]);
            assert_eq!(read(dir.path(), None).unwrap(), want);
            assert_eq!(recent(dir.path()).unwrap(), want);
        }
    }

    #[test]
    fn typical_without_a_log_or_keys_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let keys = [key("/a", "gate")].into();
        assert!(typical(dir.path(), &keys).unwrap().is_empty());
        fs::write(dir.path().join(LIVE), run_line("/a", "gate", 1.0, 0, None)).unwrap();
        assert!(typical(dir.path(), &HashSet::new()).unwrap().is_empty());
    }
}
