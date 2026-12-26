//! A look at a running WIE from another terminal: `wie ps` and `wie snapshot`.
//!
//! A run listens on a socket of its own in the user's temporary directory. The
//! client asks for a window, the run samples what its guest threads publish
//! ([`wie_cpu::activity`]) for that long, and answers with the report as text.
//! Nothing is sampled or counted before somebody asks.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use foldhash::HashMap;
use wie_cpu::activity::{self, Activity, Sampling, Thread, Totals};

/// Time between two looks at the threads.
const PERIOD: Duration = Duration::from_millis(1);
/// The longest window a client may ask for.
const LONGEST: Duration = Duration::from_secs(600);
/// Rows of the thread, handler and wait tables.
const ROWS: usize = 12;
/// Threads the timeline follows, and the most rows it has for each.
const TIMELINE_THREADS: usize = 3;
const TIMELINE_ROWS: u32 = 60;

const PREFIX: &str = "wie-";
const SUFFIX: &str = ".sock";

static BEGUN: OnceLock<Instant> = OnceLock::new();
/// Guest process id and its command line.
static PROCESSES: Mutex<BTreeMap<u32, String>> = Mutex::new(BTreeMap::new());

/// Remember what the guest process `pid` runs.
pub(crate) fn name_process(pid: u32, command_line: &str) {
    let mut processes = PROCESSES.lock().unwrap_or_else(|e| e.into_inner());
    processes.insert(pid, short_command(command_line));
}

/// `"C:\dir\app.exe" --type=x …` as `app.exe --type=x …`, cut to one column.
fn short_command(command_line: &str) -> String {
    const WIDTH: usize = 60;
    let line = command_line.trim();
    let (program, arguments) = match line.strip_prefix('"') {
        Some(quoted) => quoted.split_once('"').unwrap_or((quoted, "")),
        None => line.split_once(' ').unwrap_or((line, "")),
    };
    let name = program.rsplit(['\\', '/']).next().unwrap_or(program);
    let all = format!("{name} {}", arguments.trim());
    let all = all.trim();
    if all.chars().count() <= WIDTH {
        return all.to_owned();
    }
    all.chars().take(WIDTH - 1).chain(['…']).collect()
}

// ── The run's side ─────────────────────────────────────────────────────────

/// Listen for `wie snapshot`, for as long as the process lives.
///
/// A run works without it, so a socket that cannot be made is only logged.
pub fn serve() {
    BEGUN.get_or_init(Instant::now);
    let path = socket_path(std::process::id());
    // Left by an earlier process that had this pid.
    drop(std::fs::remove_file(&path));
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(error) => {
            tracing::debug!(path = %path.display(), %error, "no snapshot socket");
            return;
        }
    };
    let serving = std::thread::Builder::new()
        .name("wie-snapshot".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                // The client went away: its loss.
                drop(answer(stream));
            }
        });
    if let Err(error) = serving {
        tracing::debug!(%error, "no snapshot thread");
    }
}

/// Take the socket of this process away.
pub fn stop_serving() {
    drop(std::fs::remove_file(socket_path(std::process::id())));
}

fn answer(mut stream: UnixStream) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    let mut request = String::new();
    BufReader::new(&stream).read_line(&mut request)?;
    let mut words = request.split_whitespace();
    let reply = match (words.next(), words.next().map(str::parse::<u64>)) {
        (Some("who"), _) => who(),
        (Some("snapshot"), Some(Ok(ms))) => {
            let window = Duration::from_millis(ms).min(LONGEST);
            let timeline = words.next() == Some("timeline");
            report(&Samples::take(window), timeline)
        }
        _ => "unknown request\n".to_owned(),
    };
    stream.write_all(reply.as_bytes())
}

fn who() -> String {
    let processes = PROCESSES.lock().unwrap_or_else(|e| e.into_inner());
    let first = processes.values().next().map_or("starting", String::as_str);
    let mut live: Vec<u32> = activity::threads().iter().map(|t| t.process()).collect();
    live.sort_unstable();
    live.dedup();
    let up = BEGUN
        .get()
        .map_or(0.0, |begun| begun.elapsed().as_secs_f64());
    format!("{up:.0} s, {} guest processes, {first}\n", live.len())
}

/// The states a table has a column for, in the order it shows them.
const COLUMNS: [&str; 6] = ["guest", "translate", "handler", "lock", "host", "wait"];

fn column(activity: Activity) -> usize {
    match activity {
        Activity::Guest => 0,
        Activity::Translate => 1,
        Activity::Handler(_) | Activity::Unlocked(_) => 2,
        Activity::StateLock => 3,
        Activity::Host => 4,
        Activity::Wait(_) => 5,
    }
}

/// Seconds in each of [`COLUMNS`].
#[derive(Clone, Copy, Default)]
struct Spent([f64; COLUMNS.len()]);

impl Spent {
    fn add(&mut self, activity: Activity, seconds: f64) {
        if let Some(slot) = self.0.get_mut(column(activity)) {
            *slot += seconds;
        }
    }

    fn merge(&mut self, other: &Self) {
        for (mine, theirs) in self.0.iter_mut().zip(other.0) {
            *mine += theirs;
        }
    }

    /// Everything but waiting.
    fn busy(&self) -> f64 {
        self.0.iter().sum::<f64>() - self.0.last().copied().unwrap_or(0.0)
    }

    fn cells(&self) -> String {
        self.0.iter().fold(String::new(), |mut row, seconds| {
            let _ = write!(row, "{:>10.0}", seconds * 1e3);
            row
        })
    }
}

struct Seen {
    thread: Arc<Thread>,
    before: Totals,
    spent: Spent,
    by_activity: HashMap<Activity, f64>,
    /// One per timeline row.
    rows: Vec<Spent>,
}

impl Seen {
    fn new(thread: Arc<Thread>, before: Totals) -> Self {
        Self {
            thread,
            before,
            spent: Spent::default(),
            by_activity: HashMap::default(),
            rows: Vec::new(),
        }
    }
}

struct Samples {
    seconds: f64,
    looks: u32,
    cpu_seconds: f64,
    row: Duration,
    threads: Vec<Seen>,
    calls: Vec<(Box<str>, u64)>,
    /// Seconds others waited for the state lock while a handler ran with it.
    blocked: HashMap<Option<u32>, f64>,
}

impl Samples {
    fn take(window: Duration) -> Self {
        let row = (window / TIMELINE_ROWS).max(Duration::from_millis(100));
        let sampling = Sampling::begin();
        let cpu = process_cpu_seconds();
        let begun = Instant::now();
        // Threads that started before the window count from here, later ones
        // from their first unit.
        let mut started = activity::started();
        let mut threads: Vec<Seen> = activity::threads()
            .into_iter()
            .map(|thread| {
                let before = thread.totals();
                Seen::new(thread, before)
            })
            .collect();
        let (mut last, mut looks) = (begun, 0_u32);
        let mut blocked: HashMap<Option<u32>, f64> = HashMap::default();
        // Guest process → its threads that wait for the lock, and the handler
        // that runs with it.
        let mut locks: HashMap<u32, (u32, Option<u32>)> = HashMap::default();
        while begun.elapsed() < window {
            std::thread::sleep(PERIOD);
            if activity::started() != started {
                started = activity::started();
                for thread in activity::threads() {
                    if !threads
                        .iter()
                        .any(|seen| Arc::ptr_eq(&seen.thread, &thread))
                    {
                        threads.push(Seen::new(thread, Totals::default()));
                    }
                }
            }
            let now = Instant::now();
            let seconds = now.duration_since(last).as_secs_f64();
            let at = last.duration_since(begun).as_nanos() / row.as_nanos();
            let at = usize::try_from(at).unwrap_or(usize::MAX);
            locks.clear();
            for seen in &mut threads {
                // Held here only: the thread has ended.
                if Arc::strong_count(&seen.thread) == 1 {
                    continue;
                }
                let doing = seen.thread.activity();
                seen.spent.add(doing, seconds);
                match doing {
                    Activity::StateLock => {
                        locks.entry(seen.thread.process()).or_default().0 += 1;
                    }
                    Activity::Handler(name) => {
                        locks.entry(seen.thread.process()).or_default().1 = name;
                    }
                    _ => {}
                }
                *seen.by_activity.entry(doing).or_default() += seconds;
                if seen.rows.len() <= at {
                    seen.rows.resize(at + 1, Spent::default());
                }
                if let Some(row) = seen.rows.get_mut(at) {
                    row.add(doing, seconds);
                }
            }
            for &(waiting, holder) in locks.values() {
                if waiting > 0 {
                    *blocked.entry(holder).or_default() += f64::from(waiting) * seconds;
                }
            }
            last = now;
            looks = looks.saturating_add(1);
        }
        let seconds = begun.elapsed().as_secs_f64();
        let cpu_seconds = process_cpu_seconds() - cpu;
        drop(sampling);
        Self {
            seconds,
            looks,
            cpu_seconds,
            row,
            threads,
            calls: activity::calls(),
            blocked,
        }
    }
}

fn process_cpu_seconds() -> f64 {
    let (user, system) = wie_cpu::process_cpu_times_us();
    user.saturating_add(system) as f64 / 1e6
}

fn report(samples: &Samples, timeline: bool) -> String {
    let mut out = String::new();
    // Writing to a string cannot fail.
    let _ = write_report(&mut out, samples, timeline);
    out
}

fn write_report(
    out: &mut String,
    samples: &Samples,
    timeline: bool,
) -> std::result::Result<(), std::fmt::Error> {
    writeln!(out, "wie {}: up {}", std::process::id(), who().trim_end())?;
    writeln!(
        out,
        "window {:.1} s, {} samples, CPU {:.0}% of one core\n",
        samples.seconds,
        samples.looks,
        100.0 * samples.cpu_seconds / samples.seconds.max(1e-9),
    )?;
    let memory = wie_cpu::guest_bytes().into_iter().collect();
    write_memory(out, &memory)?;
    write_processes(out, samples, &memory)?;
    write_threads(out, samples)?;
    write_calls(out, samples)?;
    write_lock(out, samples)?;
    write_waits(out, samples)?;
    if timeline {
        write_timeline(out, samples)?;
    }
    Ok(())
}

fn header(out: &mut String, title: &str) -> std::fmt::Result {
    write!(out, "{title:<34}")?;
    for name in COLUMNS {
        write!(out, "{name:>10}")?;
    }
    writeln!(out)
}

fn busiest(samples: &Samples) -> Vec<&Seen> {
    let mut threads: Vec<&Seen> = samples.threads.iter().collect();
    threads.sort_by(|a, b| b.spent.busy().total_cmp(&a.spent.busy()));
    threads
}

fn write_processes(out: &mut String, samples: &Samples, memory: &GuestBytes) -> std::fmt::Result {
    let names = PROCESSES.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut processes: BTreeMap<u32, (u32, Spent, Totals)> = BTreeMap::new();
    for seen in &samples.threads {
        let (threads, spent, sum) = processes.entry(seen.thread.process()).or_default();
        *threads += 1;
        spent.merge(&seen.spent);
        let (now, before) = (seen.thread.totals(), seen.before);
        sum.entries += now.entries.saturating_sub(before.entries);
        sum.units += now.units.saturating_sub(before.units);
        sum.reused += now.reused.saturating_sub(before.reused);
        sum.translate_ns += now.translate_ns.saturating_sub(before.translate_ns);
    }
    header(out, "Guest processes (ms, all threads)")?;
    for (pid, (threads, spent, sum)) in &processes {
        writeln!(
            out,
            "{:<34}{}",
            format!("{pid}: {threads} threads"),
            spent.cells()
        )?;
        writeln!(
            out,
            "    {}\n    entered guest code {} times; placed {} units, {} of them reused, in {:.0} ms",
            names.get(pid).map_or("not started yet", String::as_str),
            sum.entries,
            sum.units,
            sum.reused,
            sum.translate_ns as f64 / 1e6,
        )?;
        if let Some(uses) = memory.get(pid) {
            let mut uses: Vec<_> = uses.iter().collect();
            uses.sort_by_key(|(_, bytes)| std::cmp::Reverse(**bytes));
            let all: u64 = uses.iter().map(|(_, bytes)| **bytes).sum();
            write!(out, "    {:.0} MB of memory:", all as f64 / MB)?;
            for (purpose, bytes) in uses.into_iter().take(4) {
                write!(out, " {purpose} {:.0}", *bytes as f64 / MB)?;
            }
            writeln!(out)?;
        }
    }
    writeln!(out)
}

fn write_threads(out: &mut String, samples: &Samples) -> std::fmt::Result {
    header(out, "Busiest threads (ms)")?;
    for seen in busiest(samples).into_iter().take(ROWS) {
        let title = format!("{} in {}", seen.thread.name(), seen.thread.process());
        writeln!(out, "{title:<34}{}", seen.spent.cells())?;
    }
    writeln!(out)
}

/// `(seconds, key)`, longest first.
fn ranked<K>(sums: HashMap<K, f64>) -> Vec<(f64, K)> {
    let mut rows: Vec<(f64, K)> = sums.into_iter().map(|(key, sum)| (sum, key)).collect();
    rows.sort_by(|a, b| b.0.total_cmp(&a.0));
    rows
}

fn write_calls(out: &mut String, samples: &Samples) -> std::fmt::Result {
    let mut spent: HashMap<Option<u32>, f64> = HashMap::default();
    for seen in &samples.threads {
        for (&doing, seconds) in &seen.by_activity {
            if let Activity::Handler(name) | Activity::Unlocked(name) = doing {
                *spent.entry(name).or_default() += seconds;
            }
        }
    }
    let of = |id: usize| {
        let id = u32::try_from(id).ok();
        spent.get(&id).copied().unwrap_or(0.0)
    };
    let mut rows: Vec<(f64, u64, &str)> = samples
        .calls
        .iter()
        .enumerate()
        .map(|(id, (name, calls))| (of(id), *calls, &**name))
        .collect();
    let all: u64 = rows.iter().map(|row| row.1).sum();
    writeln!(out, "WinAPI handlers: {all} calls that stopped the guest")?;
    rows.sort_by_key(|row| std::cmp::Reverse(row.1));
    let by_calls: Vec<_> = rows.iter().copied().take(ROWS).collect();
    rows.sort_by(|a, b| b.0.total_cmp(&a.0));
    writeln!(
        out,
        "{:<40}{:>8}   {:<40}{:>8}",
        "by time", "ms", "by calls", "calls"
    )?;
    for (time, calls) in rows.iter().zip(&by_calls) {
        writeln!(
            out,
            "{:<40}{:>8.0}   {:<40}{:>8}",
            time.2,
            time.0 * 1e3,
            calls.2,
            calls.1
        )?;
    }
    writeln!(out)
}

/// Who had the state lock while others waited for it, as of each look.
fn write_lock(out: &mut String, samples: &Samples) -> std::fmt::Result {
    let all: f64 = samples.blocked.values().sum();
    writeln!(out, "Waiting for the WinAPI lock: {:.0} ms", all * 1e3)?;
    for (seconds, holder) in ranked(samples.blocked.clone()).into_iter().take(ROWS) {
        let name = holder
            .and_then(|id| samples.calls.get(id as usize))
            .map_or("no handler: it changed hands", |(name, _)| &**name);
        writeln!(out, "{name:<40}{:>8.0}", seconds * 1e3)?;
    }
    writeln!(out)
}

fn write_waits(out: &mut String, samples: &Samples) -> std::fmt::Result {
    let mut spent: HashMap<activity::Wait, f64> = HashMap::default();
    for seen in &samples.threads {
        for (&doing, seconds) in &seen.by_activity {
            if let Activity::Wait(wait) = doing {
                *spent.entry(wait).or_default() += seconds;
            }
        }
    }
    writeln!(out, "Waits (s, all threads)")?;
    for (seconds, wait) in ranked(spent) {
        writeln!(out, "{:<40}{seconds:>8.1}", wait.name())?;
    }
    writeln!(out)
}

fn write_timeline(out: &mut String, samples: &Samples) -> std::fmt::Result {
    for seen in busiest(samples).into_iter().take(TIMELINE_THREADS) {
        let title = format!("{} in {} (ms)", seen.thread.name(), seen.thread.process());
        header(out, &title)?;
        // A thread that started late has nothing before that.
        let rows = seen.rows.iter().enumerate();
        for (at, spent) in rows.skip_while(|(_, spent)| spent.0.iter().all(|s| *s == 0.0)) {
            let from = samples.row.as_millis() as usize * at;
            writeln!(out, "{:<34}{}", format!("  from {from} ms"), spent.cells())?;
        }
        writeln!(out)?;
    }
    Ok(())
}

const MB: f64 = (1 << 20) as f64;

/// Guest process → what its memory is for → bytes.
type GuestBytes = BTreeMap<u32, BTreeMap<String, u64>>;

fn write_memory(out: &mut String, memory: &GuestBytes) -> std::fmt::Result {
    let (code, maps) = wie_cpu::vm::code_cache_bytes();
    let (code, maps) = (code as f64 / MB, maps as f64 / MB);
    let store = wie_cpu::vm::translation_store_bytes() as f64 / MB;
    let Some(footprint) = Footprint::of_this_process() else {
        writeln!(out, "Memory: /usr/bin/footprint did not answer")?;
        return writeln!(
            out,
            "  code caches {code:.0} MB, their maps {maps:.0} MB, translation store {store:.0} MB\n"
        );
    };
    let mut row = |indent: usize, name: &str, mb: f64| {
        let name = format!("{:indent$}{name}", "");
        writeln!(out, "{name:<40}{mb:>8.0}")
    };
    let guest: u64 = memory.values().flat_map(BTreeMap::values).sum();
    let guest = guest as f64 / MB;
    // `footprint` has only the guest pages that WIE touched too, among the
    // anonymous ones; they count here once, with the others of the guest.
    let named = footprint.heap + footprint.anonymous + footprint.graphics;
    let other = (footprint.total - named).max(0.0);
    let total = footprint.heap + code + guest + footprint.graphics + other;
    row(0, "Memory (MB)", total)?;
    row(2, "WIE's own heap", footprint.heap)?;
    row(4, "maps of the code caches", maps)?;
    row(4, "translation store", store)?;
    row(
        4,
        "everything else",
        (footprint.heap - maps - store).max(0.0),
    )?;
    row(2, "code caches", code)?;
    row(2, "guest memory", guest)?;
    row(2, "graphics", footprint.graphics)?;
    row(2, "stacks, page tables, libraries", other)?;
    writeln!(out)
}

/// What `footprint(1)` charges this process for, in megabytes.
#[derive(Debug, Default, PartialEq)]
struct Footprint {
    total: f64,
    heap: f64,
    anonymous: f64,
    graphics: f64,
}

impl Footprint {
    fn of_this_process() -> Option<Self> {
        let output = std::process::Command::new("/usr/bin/footprint")
            .args(["-p", &std::process::id().to_string()])
            .output()
            .ok()?;
        Self::parse(&String::from_utf8_lossy(&output.stdout))
    }

    fn parse(text: &str) -> Option<Self> {
        let size = |number: &str, unit: &str| {
            let number: f64 = number.parse().ok()?;
            Some(match unit {
                "B" => number / MB,
                "KB" => number / 1024.0,
                "MB" => number,
                "GB" => number * 1024.0,
                _ => return None,
            })
        };
        let mut found = Self::default();
        for line in text.lines() {
            let words: Vec<&str> = line.split_whitespace().collect();
            if let Some(at) = words.iter().position(|word| *word == "Footprint:") {
                found.total = size(words.get(at + 1)?, words.get(at + 2)?)?;
            }
            // Dirty, clean, reclaimable, regions, category.
            let [number, unit, _, _, _, _, _, category @ ..] = &*words else {
                continue;
            };
            let (Some(dirty), Some(first)) = (size(number, unit), category.first()) else {
                continue;
            };
            if first.starts_with("MALLOC") {
                found.heap += dirty;
            } else if *first == "untagged" {
                found.anonymous += dirty;
            } else if first.starts_with("IOAccelerator")
                || *first == "IOSurface"
                || category.last() == Some(&"(graphics)")
            {
                found.graphics += dirty;
            }
        }
        (found.total > 0.0).then_some(found)
    }
}

// ── The client's side ──────────────────────────────────────────────────────

/// The user's own temporary directory: macOS gives each user a private one, and
/// its name is short enough for a socket address.
fn socket_dir() -> PathBuf {
    std::env::temp_dir()
}

fn socket_path(pid: u32) -> PathBuf {
    socket_dir().join(format!("{PREFIX}{pid}{SUFFIX}"))
}

fn ask(pid: u32, request: &str, patience: Option<Duration>) -> std::io::Result<String> {
    let mut stream = UnixStream::connect(socket_path(pid))?;
    stream.set_read_timeout(patience)?;
    writeln!(stream, "{request}")?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply)?;
    Ok(reply)
}

/// Host pid of every WIE that has a socket, killed ones included.
fn sockets() -> Result<Vec<u32>> {
    let dir = socket_dir();
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
        let name = entry?.file_name();
        let pid = name
            .to_str()
            .and_then(|name| name.strip_prefix(PREFIX)?.strip_suffix(SUFFIX))
            .and_then(|pid| pid.parse::<u32>().ok());
        found.extend(pid);
    }
    found.sort_unstable();
    Ok(found)
}

/// Host pid of every WIE that runs now, and what it says it runs.
pub fn running() -> Result<Vec<(u32, String)>> {
    let mut found = Vec::new();
    for pid in sockets()? {
        match ask(pid, "who", Some(Duration::from_secs(1))) {
            Ok(who) => found.push((pid, who.trim_end().to_owned())),
            // Its process was killed before it could take the socket away.
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
                drop(std::fs::remove_file(socket_path(pid)));
            }
            // It answers one client at a time.
            Err(_) => found.push((pid, "busy with another snapshot".to_owned())),
        }
    }
    Ok(found)
}

/// Wait for a WIE that does not run yet, to look at its launch.
pub fn next_to_start() -> Result<u32> {
    let known = sockets()?;
    loop {
        if let Some(pid) = sockets()?.into_iter().find(|pid| !known.contains(pid)) {
            return Ok(pid);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The report of the WIE `pid` over the next `window`.
pub fn request(pid: u32, window: Duration, timeline: bool) -> Result<String> {
    let timeline = if timeline { " timeline" } else { "" };
    let report = ask(
        pid,
        &format!("snapshot {}{timeline}", window.as_millis()),
        None,
    )
    .with_context(|| format!("no answer from WIE {pid} (`wie ps` lists the ones running)"))?;
    if report.is_empty() {
        bail!("WIE {pid} ended before the snapshot was complete");
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_line_is_named_by_its_program_and_arguments() {
        assert_eq!(
            short_command(r#""C:\Program Files\a b\App.exe" --type=gpu-process"#),
            "App.exe --type=gpu-process"
        );
        assert_eq!(short_command("tool.exe"), "tool.exe");
        let long = short_command(&format!("a.exe {}", "é".repeat(200)));
        assert_eq!(long.chars().count(), 60);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn footprint_output_is_split_by_owner() {
        let text = "\
======================================================================
wie [38992]: 64-bit    Footprint: 7817 MB (16384 bytes per page)
======================================================================

  Dirty      Clean  Reclaimable    Regions    Category
    ---        ---          ---        ---    ---
2867 MB        0 B        10 MB        772    MALLOC_SMALL
2529 MB        0 B      9104 KB       9073    untagged (VM_ALLOCATE)
   2 GB        0 B          0 B        149    MALLOC_LARGE
  14 MB        0 B          0 B        361    IOAccelerator (graphics)
 512 KB        0 B        71 MB         50    Owned physical footprint (unmapped) (graphics)
   0 B      15 MB          0 B       1040    __TEXT
    ---        ---          ---        ---    ---
7817 MB      31 MB        91 MB      19081    TOTAL
";
        assert_eq!(
            Footprint::parse(text),
            Some(Footprint {
                total: 7817.0,
                heap: 2867.0 + 2048.0,
                anonymous: 2529.0,
                graphics: 14.5,
            })
        );
        assert_eq!(Footprint::parse("footprint: no such process"), None);
    }

    /// One thread that is in a handler for the whole window, seen through the
    /// report a client would read.
    #[test]
    fn a_window_reports_what_a_thread_did() {
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let worker = std::thread::Builder::new()
            .name("snapshot-test".into())
            .spawn(move || {
                name_process(4242, "guest.exe --flag");
                activity::bind(4242);
                loop {
                    let _handler = activity::enter_handler("SnapshotTestApi");
                    if stopped.recv_timeout(Duration::from_millis(2)).is_ok() {
                        break;
                    }
                }
            })
            .expect("spawn");
        let samples = Samples::take(Duration::from_millis(150));
        let report = report(&samples, true);
        stop.send(()).expect("the worker listens");
        worker.join().expect("join");
        let seen = samples
            .threads
            .iter()
            .find(|seen| seen.thread.name() == "snapshot-test")
            .expect("the thread is seen");
        let [.., handler, _, _, _] = seen.spent.0;
        assert!(handler > 0.1, "{handler} s in the handler\n{report}");
        for part in [
            "guest.exe --flag",
            "SnapshotTestApi",
            "snapshot-test in 4242",
        ] {
            assert!(report.contains(part), "{part} is missing:\n{report}");
        }
    }
}
