use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;

use crate::collect::Update;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Crash,
    Anr,
    Died,
    Start,
    Gc,
    StrictMode,
}

impl Kind {
    pub const ALL: [Kind; 6] = [
        Kind::Crash,
        Kind::Anr,
        Kind::Died,
        Kind::Start,
        Kind::Gc,
        Kind::StrictMode,
    ];

    pub fn index(self) -> usize {
        self as usize
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Crash => "crash",
            Kind::Anr => "ANR",
            Kind::Died => "died",
            Kind::Start => "start",
            Kind::Gc => "GC",
            Kind::StrictMode => "StrictMode",
        }
    }

    pub fn on_charts(self) -> bool {
        matches!(self, Kind::Crash | Kind::Anr | Kind::Died | Kind::Start)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LogEvent {
    pub kind: Kind,
    pub pid: u32,
    pub process: Option<String>,
    pub label: String,
    pub detail: Vec<String>,
    pub ms: Option<f32>,
    pub seen: Option<Instant>,
}

impl LogEvent {
    fn single(
        kind: Kind,
        pid: u32,
        process: Option<&str>,
        label: String,
        msg: &str,
        ms: Option<f32>,
    ) -> Self {
        LogEvent {
            kind,
            pid,
            process: process.map(str::to_string),
            label,
            detail: vec![untab(msg)],
            ms,
            seen: None,
        }
    }
}

fn untab(s: &str) -> String {
    s.replace('\t', "    ")
}

pub fn belongs(process: &str, package: &str) -> bool {
    process
        .strip_prefix(package)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
}

#[derive(Debug, PartialEq)]
pub struct Line<'a> {
    pub pid: u32,
    pub tag: &'a str,
    pub msg: &'a str,
    pub time: &'a str,
    pub level: char,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RawLine {
    pub seq: u64,
    pub secs: f64,
    pub time: String,
    pub pid: u32,
    pub level: char,
    pub tag: String,
    pub msg: String,
    pub kind: Option<Kind>,
    pub owner: Option<String>,
}

pub fn level_rank(level: char) -> u8 {
    match level {
        'V' => 0,
        'D' => 1,
        'I' => 2,
        'W' => 3,
        'E' => 4,
        _ => 5,
    }
}

#[derive(Debug, Default)]
pub struct Fed {
    pub events: Vec<LogEvent>,
    pub line: Option<RawLine>,
}

fn token(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    let end = s.find(char::is_whitespace).unwrap_or(s.len());
    Some((&s[..end], &s[end..]))
}

pub fn parse_line(line: &str) -> Option<Line<'_>> {
    let (_date, r) = token(line)?;
    let (time, r) = token(r)?;
    let (pid, r) = token(r)?;
    let (_tid, r) = token(r)?;
    let (level, r) = token(r)?;
    if level.len() != 1 {
        return None;
    }
    let pid = pid.parse().ok()?;
    let (tag, msg) = match r.find(": ") {
        Some(i) => (&r[..i], &r[i + 2..]),
        None => (r.trim_end().strip_suffix(':')?, ""),
    };
    Some(Line {
        pid,
        tag: tag.trim(),
        msg,
        time,
        level: level.chars().next()?,
    })
}

impl Line<'_> {
    fn raw(&self, kind: Option<Kind>, owner: Option<String>) -> RawLine {
        RawLine {
            seq: 0,
            secs: 0.0,
            time: self.time.to_string(),
            pid: self.pid,
            level: self.level,
            tag: self.tag.to_string(),
            msg: untab(self.msg),
            kind,
            owner,
        }
    }
}

fn parse_plus_ms(s: &str) -> Option<f32> {
    let s = s.strip_prefix('+')?;
    let s = s.split(|c: char| c.is_whitespace() || c == '(').next()?;
    let (secs, ms) = match s.split_once('s') {
        Some((secs, rest)) if !secs.ends_with('m') => (secs.parse::<f32>().ok()?, rest),
        _ => (0.0, s),
    };
    let ms = match ms.strip_suffix("ms") {
        Some(v) => v.parse::<f32>().ok()?,
        None if ms.is_empty() => 0.0,
        None => return None,
    };
    Some(secs * 1000.0 + ms)
}

fn parse_duration_ms(s: &str) -> Option<f32> {
    let s = s.trim_end_matches([',', ')']);
    if let Some(v) = s.strip_suffix("ms") {
        v.parse().ok()
    } else if let Some(v) = s.strip_suffix("us") {
        v.parse::<f32>().ok().map(|v| v / 1000.0)
    } else if let Some(v) = s.strip_suffix("ns") {
        v.parse::<f32>().ok().map(|v| v / 1e6)
    } else if let Some(v) = s.strip_suffix('s') {
        v.parse::<f32>().ok().map(|v| v * 1000.0)
    } else {
        None
    }
}

fn short_class(name: &str) -> &str {
    name.rsplit(['.', '$']).next().unwrap_or(name)
}

fn trunc(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(n.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn classify(line: &Line) -> Option<LogEvent> {
    let Line { pid, tag, msg, .. } = *line;
    let system = matches!(tag, "ActivityManager" | "ActivityTaskManager");
    if system {
        if let Some(rest) = msg.strip_prefix("Displayed ") {
            let (component, time) = rest.split_once(": ")?;
            let component = component.split(" for user ").next()?;
            let (process, activity) = component.split_once('/')?;
            let ms = parse_plus_ms(time);
            let label = match ms {
                Some(ms) => format!("{} {}", short_class(activity), fmt_ms(ms)),
                None => short_class(activity).to_string(),
            };
            return Some(LogEvent::single(
                Kind::Start,
                0,
                Some(process),
                label,
                msg,
                ms,
            ));
        }
    }
    if tag == "ActivityManager" {
        if let Some(rest) = msg.strip_prefix("Process ") {
            let (head, reason) = rest.split_once(" has died")?;
            let (process, pid_part) = head.split_once(" (pid ")?;
            let app_pid = pid_part.trim_end_matches(')').parse().unwrap_or(0);
            let reason = reason
                .trim_start_matches(':')
                .split_whitespace()
                .filter_map(|w| w.split('(').next().filter(|w| !w.is_empty()))
                .collect::<Vec<_>>()
                .join(" ");
            let label = if reason.is_empty() {
                "died".into()
            } else {
                format!("died ({reason})")
            };
            return Some(LogEvent::single(
                Kind::Died,
                app_pid,
                Some(process),
                label,
                msg,
                None,
            ));
        }
        if let Some(rest) = msg.strip_prefix("Killing ") {
            let (who, reason) = rest.split_once("): ").unwrap_or((rest, ""));
            let (app_pid, name) = who.split_once(':')?;
            let process = name.split(['/', ' ']).next()?;
            return Some(LogEvent::single(
                Kind::Died,
                app_pid.parse().unwrap_or(0),
                Some(process),
                format!("killed: {}", trunc(reason.trim(), 40)),
                msg,
                None,
            ));
        }
    }
    if matches!(tag, "lowmemorykiller" | "lmkd") {
        let rest = msg.strip_prefix("Kill '")?;
        let (process, rest) = rest.split_once('\'')?;
        let app_pid = rest
            .trim_start()
            .strip_prefix('(')
            .and_then(|r| r.split(')').next())
            .and_then(|p| p.parse().ok())
            .unwrap_or(0);
        return Some(LogEvent::single(
            Kind::Died,
            app_pid,
            Some(process),
            "killed: low memory".into(),
            msg,
            None,
        ));
    }
    if msg.contains(" GC freed ") {
        let kind = msg.split(" GC freed ").next().unwrap_or("").trim();
        if kind.starts_with("Explicit") {
            return None;
        }
        let ms = msg
            .rsplit_once(" total ")
            .and_then(|(_, t)| parse_duration_ms(t.split_whitespace().next()?));
        let kind = kind
            .strip_suffix(" concurrent copying")
            .or_else(|| kind.strip_suffix(" concurrent mark compact"))
            .unwrap_or(kind);
        let label = match ms {
            Some(ms) => format!("GC {} {}", kind.to_lowercase(), fmt_ms(ms)),
            None => format!("GC {}", kind.to_lowercase()),
        };
        return Some(LogEvent::single(Kind::Gc, pid, None, label, msg, ms));
    }
    None
}

pub fn fmt_ms(ms: f32) -> String {
    if ms >= 1000.0 {
        format!("{:.1}s", ms / 1000.0)
    } else {
        format!("{ms:.0}ms")
    }
}

struct Pending {
    pid: u32,
    tag: String,
    level: char,
    event: LogEvent,
    last: Instant,
}

const MAX_DETAIL: usize = 80;
const SETTLE: Duration = Duration::from_millis(400);

fn group_start(line: &Line) -> Option<LogEvent> {
    let (kind, label) = match line.tag {
        "AndroidRuntime" if line.msg.starts_with("FATAL EXCEPTION") => (Kind::Crash, "crash"),
        "DEBUG" if line.msg.contains("*** *** ***") => (Kind::Crash, "native crash"),
        "ActivityManager" if line.msg.starts_with("ANR in ") => (Kind::Anr, "ANR"),
        "StrictMode" if line.msg.starts_with("StrictMode policy violation") => {
            (Kind::StrictMode, "StrictMode")
        }
        _ => return None,
    };
    let mut e = LogEvent::single(kind, line.pid, None, label.into(), line.msg, None);
    if kind == Kind::Anr {
        e.pid = 0;
        e.process = line.msg["ANR in ".len()..]
            .split([' ', '('])
            .next()
            .map(str::to_string);
    }
    Some(e)
}

#[derive(Default)]
pub struct LogParser {
    pending: Vec<Pending>,
}

impl LogParser {
    pub fn feed(&mut self, raw: &str, now: Instant) -> Fed {
        let Some(line) = parse_line(raw) else {
            return Fed::default();
        };
        let mut events = Vec::new();
        let raw = if let Some(mut event) = group_start(&line) {
            if let Some(i) = self
                .pending
                .iter()
                .position(|p| p.pid == line.pid && p.tag == line.tag)
            {
                events.push(finish(self.pending.remove(i).event));
            }
            event.seen = Some(now);
            let raw = line.raw(Some(event.kind), event.process.clone());
            self.pending.push(Pending {
                pid: line.pid,
                tag: line.tag.to_string(),
                level: line.level,
                event,
                last: now,
            });
            raw
        } else if let Some(mut e) = classify(&line) {
            e.seen = Some(now);
            let raw = line.raw(Some(e.kind), e.process.clone());
            events.push(e);
            raw
        } else if let Some(p) = self
            .pending
            .iter_mut()
            .find(|p| p.pid == line.pid && p.tag == line.tag && p.level == line.level)
        {
            p.last = now;
            if p.event.detail.len() < MAX_DETAIL {
                p.event.detail.push(untab(line.msg));
            }
            let owner = p.event.process.clone().or_else(|| {
                line.msg
                    .strip_prefix("Process: ")
                    .and_then(|r| r.split(',').next())
                    .map(|n| n.trim().to_string())
            });
            line.raw(Some(p.event.kind), owner)
        } else {
            line.raw(None, None)
        };
        Fed {
            events,
            line: Some(raw),
        }
    }

    pub fn flush(&mut self, now: Instant) -> Vec<LogEvent> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.pending.len() {
            if now.duration_since(self.pending[i].last) >= SETTLE {
                out.push(finish(self.pending.remove(i).event));
            } else {
                i += 1;
            }
        }
        out
    }

    pub fn flush_all(&mut self) -> Vec<LogEvent> {
        self.pending.drain(..).map(|p| finish(p.event)).collect()
    }
}

fn finish(mut e: LogEvent) -> LogEvent {
    match e.kind {
        Kind::Crash if e.label == "native crash" => {
            for l in &e.detail {
                if let Some((_, rest)) = l.split_once(">>> ") {
                    if let Some((name, _)) = rest.split_once(" <<<") {
                        e.process = Some(name.trim().to_string());
                    }
                    if let Some(pid) = l
                        .strip_prefix("pid: ")
                        .and_then(|r| r.split(',').next())
                        .and_then(|p| p.trim().parse().ok())
                    {
                        e.pid = pid;
                    }
                }
                if let Some(rest) = l.strip_prefix("signal ") {
                    if let Some(sig) = rest.split_once('(').and_then(|(_, r)| r.split(')').next()) {
                        e.label = format!("native crash: {sig}");
                    }
                }
            }
        }
        Kind::Crash => {
            for l in &e.detail {
                if let Some(rest) = l.strip_prefix("Process: ") {
                    if let Some((name, pid)) = rest.split_once(", PID: ") {
                        e.process = Some(name.trim().to_string());
                        if let Ok(pid) = pid.trim().parse() {
                            e.pid = pid;
                        }
                    }
                }
            }
            if let Some(ex) = e.detail.iter().find(|l| {
                !l.starts_with("FATAL EXCEPTION")
                    && !l.starts_with("Process: ")
                    && !l.trim_start().starts_with("at ")
                    && (l.contains("Exception") || l.contains("Error"))
            }) {
                let class = ex.split(':').next().unwrap_or(ex).trim();
                e.label = format!("crash: {}", short_class(class));
            }
        }
        Kind::Anr => {
            for l in &e.detail {
                if let Some(pid) = l.strip_prefix("PID: ").and_then(|p| p.trim().parse().ok()) {
                    e.pid = pid;
                }
                if let Some(reason) = l.strip_prefix("Reason: ") {
                    e.label = format!("ANR: {}", trunc(reason.trim(), 40));
                }
            }
        }
        Kind::StrictMode => {
            let first = e.detail.first().cloned().unwrap_or_default();
            if let Some(v) = first.split([' ', ':']).find(|w| w.ends_with("Violation")) {
                e.label = format!("StrictMode: {}", short_class(v));
            }
            e.ms = first
                .split_once("~duration=")
                .and_then(|(_, r)| r.split_whitespace().next()?.parse().ok());
        }
        _ => {}
    }
    e
}

const RETRY: Duration = Duration::from_secs(2);
const HISTORY_LINES: &str = "500";
const BATCH_EVERY: Duration = Duration::from_millis(200);

fn logcat(serial: Option<&str>, crash_buffer: bool) -> tokio::process::Command {
    let mut cmd = crate::adb::command(serial);
    cmd.args(["logcat", "-v", "threadtime", "-b", "main", "-b", "system"]);
    if crash_buffer {
        cmd.args(["-b", "crash"]);
    }
    cmd.stdin(Stdio::null()).stderr(Stdio::null());
    cmd
}

fn trim_eol(mut b: &[u8]) -> &[u8] {
    while let [rest @ .., b'\n' | b'\r'] = b {
        b = rest;
    }
    b
}

async fn history(serial: Option<&str>, crash_buffer: bool) -> Option<(Vec<RawLine>, Vec<u8>)> {
    let out = logcat(serial, crash_buffer)
        .args(["-d", "-t", HISTORY_LINES])
        .output()
        .await
        .ok()
        .filter(|o| o.status.success())?;
    let text = String::from_utf8_lossy(&out.stdout);
    let lines = text
        .lines()
        .filter_map(parse_line)
        .map(|l| l.raw(None, None))
        .collect();
    let newest = text
        .lines()
        .rev()
        .find(|l| parse_line(l).is_some())
        .unwrap_or("")
        .as_bytes()
        .to_vec();
    Some((lines, newest))
}

async fn emit(tx: &mpsc::Sender<Update>, lines: Vec<RawLine>, events: Vec<LogEvent>) -> bool {
    if !lines.is_empty() && tx.send(Update::LogLines(lines)).await.is_err() {
        return false;
    }
    for e in events {
        if tx.send(Update::Log(e)).await.is_err() {
            return false;
        }
    }
    true
}

pub async fn logcat_task(tx: mpsc::Sender<Update>, serial: Option<String>) {
    let serial = serial.as_deref();
    let mut crash_buffer = true;
    let mut has_history = false;
    let mut last: Vec<u8> = Vec::new();
    loop {
        if !has_history {
            if let Some((lines, newest)) = history(serial, crash_buffer).await {
                has_history = true;
                last = newest;
                if !emit(&tx, lines, Vec::new()).await {
                    return;
                }
            }
        }
        let spawned = logcat(serial, crash_buffer)
            .args(["-T", "1"])
            .stdout(Stdio::piped())
            .spawn();
        let Ok(mut child) = spawned else {
            tokio::time::sleep(RETRY).await;
            continue;
        };
        let Some(stdout) = child.stdout.take() else {
            tokio::time::sleep(RETRY).await;
            continue;
        };
        let started = Instant::now();
        let mut reader = BufReader::with_capacity(64 * 1024, stdout);
        let mut buf = Vec::with_capacity(1024);
        let mut parser = LogParser::default();
        let mut lines = 0u64;
        let mut first = true;
        let mut batch: Vec<RawLine> = Vec::new();
        let mut settle = tokio::time::interval(BATCH_EVERY);
        settle.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let (flush, events) = tokio::select! {
                read = reader.read_until(b'\n', &mut buf) => match read {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        lines += 1;
                        let text = trim_eol(&buf);
                        let mut events = Vec::new();
                        if first && text == last.as_slice() {
                            first = false;
                        } else {
                            let fed = parser.feed(&String::from_utf8_lossy(text), Instant::now());
                            if fed.line.is_some() {
                                first = false;
                                last.clear();
                                last.extend_from_slice(text);
                            }
                            batch.extend(fed.line);
                            events = fed.events;
                        }
                        buf.clear();
                        (false, events)
                    }
                },
                _ = settle.tick() => (true, parser.flush(Instant::now())),
            };
            let lines_out = if flush {
                std::mem::take(&mut batch)
            } else {
                Vec::new()
            };
            if !emit(&tx, lines_out, events).await {
                return;
            }
        }
        let _ = child.kill().await;
        if !emit(&tx, batch, parser.flush_all()).await {
            return;
        }
        if crash_buffer && lines == 0 && started.elapsed() < Duration::from_secs(2) {
            crash_buffer = false;
            continue;
        }
        tokio::time::sleep(RETRY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_all(lines: &[&str]) -> Vec<LogEvent> {
        let mut p = LogParser::default();
        let t0 = Instant::now();
        let mut out = Vec::new();
        for l in lines {
            out.extend(p.feed(l, t0).events);
        }
        out.extend(p.flush(t0 + Duration::from_secs(1)));
        out
    }

    #[test]
    fn threadtime_lines() {
        let l =
            parse_line("11-29 19:41:17.123  1234  1250 E AndroidRuntime: FATAL EXCEPTION: main")
                .unwrap();
        assert_eq!(l.pid, 1234);
        assert_eq!(l.tag, "AndroidRuntime");
        assert_eq!(l.msg, "FATAL EXCEPTION: main");
        let l = parse_line("11-29 19:41:17.123   812   830 I art     : msg: with colon").unwrap();
        assert_eq!(l.tag, "art");
        assert_eq!(l.msg, "msg: with colon");
        assert!(parse_line("--------- beginning of main").is_none());
        assert!(parse_line("").is_none());
    }

    #[test]
    fn java_crash_with_stack() {
        let ev = feed_all(&[
            "11-29 19:41:17.100  4321  4321 E AndroidRuntime: FATAL EXCEPTION: main",
            "11-29 19:41:17.100  4321  4321 E AndroidRuntime: Process: com.example.app, PID: 4321",
            "11-29 19:41:17.100   900   950 I ActivityManager: unrelated",
            "11-29 19:41:17.100  4321  4321 E AndroidRuntime: java.lang.NullPointerException: Attempt to invoke virtual method",
            "11-29 19:41:17.100  4321  4321 E AndroidRuntime: \tat com.example.app.Main.onCreate(Main.kt:12)",
        ]);
        assert_eq!(ev.len(), 1);
        let e = &ev[0];
        assert_eq!(e.kind, Kind::Crash);
        assert_eq!(e.pid, 4321);
        assert_eq!(e.process.as_deref(), Some("com.example.app"));
        assert_eq!(e.label, "crash: NullPointerException");
        assert_eq!(e.detail.len(), 4);
    }

    #[test]
    fn native_crash() {
        let ev = feed_all(&[
            "11-29 19:41:17.100  5000  5000 F DEBUG   : *** *** *** *** *** *** *** *** *** *** *** *** *** *** *** ***",
            "11-29 19:41:17.100  5000  5000 F DEBUG   : pid: 4321, tid: 4400, name: RenderThread  >>> com.example.app <<<",
            "11-29 19:41:17.100  5000  5000 F DEBUG   : signal 11 (SIGSEGV), code 1 (SEGV_MAPERR), fault addr 0x0",
        ]);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].label, "native crash: SIGSEGV");
        assert_eq!(ev[0].pid, 4321);
        assert_eq!(ev[0].process.as_deref(), Some("com.example.app"));
    }

    #[test]
    fn anr_report() {
        let ev = feed_all(&[
            "11-29 19:41:17.100   900   950 E ActivityManager: ANR in com.example.app (com.example.app/.MainActivity)",
            "11-29 19:41:17.100   900   950 E ActivityManager: PID: 4321",
            "11-29 19:41:17.100   900   950 E ActivityManager: Reason: Input dispatching timed out (Waiting to send key event)",
        ]);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].kind, Kind::Anr);
        assert_eq!(ev[0].pid, 4321);
        assert_eq!(ev[0].process.as_deref(), Some("com.example.app"));
        assert!(ev[0].label.starts_with("ANR: Input dispatching timed out"));
    }

    #[test]
    fn groups_keep_to_their_level() {
        let mut p = LogParser::default();
        let t0 = Instant::now();
        p.feed(
            "11-29 19:41:17.100   900   950 E ActivityManager: ANR in com.example.app",
            t0,
        );
        let other = p
            .feed(
                "11-29 19:41:17.110   900   950 I ActivityManager: Start proc 999:com.other/u0a9 for service",
                t0,
            )
            .line
            .unwrap();
        assert_eq!((other.kind, other.owner), (None, None));
        let more = p
            .feed(
                "11-29 19:41:17.120   900   950 E ActivityManager: Load: 1.0 / 0.5 / 0.2",
                t0,
            )
            .line
            .unwrap();
        assert_eq!(more.kind, Some(Kind::Anr));
        let ev = p.flush(t0 + SETTLE);
        assert_eq!(ev[0].detail.len(), 2);
        let v ="11-29 19:41:18.000  4321  4321 D StrictMode: StrictMode policy violation; ~duration=5 ms: android.os.strictmode.DiskReadViolation";
        assert!(p.feed(v, t0).events.is_empty());
        assert_eq!(p.feed(v, t0).events.len(), 1);
    }

    #[test]
    fn tabs_are_expanded_once_at_ingest() {
        let mut p = LogParser::default();
        let t0 = Instant::now();
        p.feed(
            "11-29 19:41:17.200  4321  4321 E AndroidRuntime: FATAL EXCEPTION: main",
            t0,
        );
        let frame = p
            .feed(
                "11-29 19:41:17.200  4321  4321 E AndroidRuntime: \tat a.B.c(B.kt:1)",
                t0,
            )
            .line
            .unwrap();
        assert_eq!(frame.msg, "    at a.B.c(B.kt:1)");
        let ev = p.flush(t0 + SETTLE);
        assert_eq!(ev[0].detail[1], "    at a.B.c(B.kt:1)");
        assert_eq!(trim_eol(b"line\r\n"), b"line");
        assert_eq!(trim_eol(b"\n"), b"");
    }

    #[test]
    fn single_line_events() {
        let ev = feed_all(&[
            "11-29 19:41:17.100   900   950 I ActivityTaskManager: Displayed com.example.app/.ui.SettingsActivity: +1s234ms",
            "11-29 19:41:17.100   900   950 I ActivityManager: Displayed com.example.app/com.example.app.Main: +412ms (total +2s)",
            "11-29 19:41:17.100   900   950 I ActivityManager: Process com.example.app:sync (pid 4400) has died: cch CRE",
            "11-29 19:41:17.100   900   950 I ActivityManager: Killing 4321:com.example.app/u0a123 (adj 900): stop com.example.app due to from pid 7000",
            "11-29 19:41:17.100   600   600 I lowmemorykiller: Kill 'com.example.app' (4321), uid 10123, oom_score_adj 900 to free 51234kB",
            "11-29 19:41:17.100  4321  4330 I com.example.app: Background concurrent copying GC freed 12345(1MB) AllocSpace objects, 0(0B) LOS objects, 49% free, 5MB/10MB, paused 37us,36us total 120.531ms",
        ]);
        assert_eq!(ev.len(), 6);
        assert_eq!(ev[0].kind, Kind::Start);
        assert_eq!(ev[0].label, "SettingsActivity 1.2s");
        assert_eq!(ev[0].ms, Some(1234.0));
        assert_eq!(ev[1].label, "Main 412ms");
        assert_eq!(ev[2].kind, Kind::Died);
        assert_eq!(ev[2].pid, 4400);
        assert_eq!(ev[2].process.as_deref(), Some("com.example.app:sync"));
        assert_eq!(ev[2].label, "died (cch CRE)");
        assert_eq!(ev[3].pid, 4321);
        assert!(ev[3].label.starts_with("killed: stop com.example.app"));
        assert_eq!(ev[4].label, "killed: low memory");
        assert_eq!(ev[4].pid, 4321);
        assert_eq!(ev[5].kind, Kind::Gc);
        assert_eq!(ev[5].pid, 4321);
        assert_eq!(ev[5].label, "GC background 121ms");
    }

    #[test]
    fn android_14_lines_and_explicit_gc() {
        let ev = feed_all(&[
            "11-29 19:55:06.781  2082  2092 I ndroid.settings: Explicit concurrent mark compact GC freed 1307KB AllocSpace bytes, 7(196KB) LOS objects, 49% free, 3768KB/7537KB, paused 58us,218us total 5.289ms",
            "11-29 19:55:06.900   600   650 I ActivityTaskManager: Displayed com.android.settings/.Settings for user 0: +344ms",
            "11-29 19:55:07.000   600   650 I ActivityManager: Process com.android.settings (pid 1081) has died: fg  TPSL",
            "11-29 19:55:08.000   600   650 I ActivityManager: Process com.android.settings (pid 1090) has died: fg TOP (12,345)",
            "11-29 19:55:09.000   600   650 I ActivityManager: Process com.android.settings (pid 1099) has died: fg TPSL(12,345)",
        ]);
        assert_eq!(ev.len(), 4);
        assert_eq!(ev[0].label, "Settings 344ms");
        assert_eq!(ev[0].process.as_deref(), Some("com.android.settings"));
        assert_eq!(ev[1].label, "died (fg TPSL)");
        assert_eq!(ev[2].label, "died (fg TOP)");
        assert_eq!(ev[3].label, "died (fg TPSL)");
        assert!(ev.iter().all(|e| e.seen.is_some()));
    }

    #[test]
    fn strict_mode_violation() {
        let ev = feed_all(&[
            "11-29 19:41:17.100  4321  4321 D StrictMode: StrictMode policy violation; ~duration=12 ms: android.os.strictmode.DiskReadViolation",
            "11-29 19:41:17.100  4321  4321 D StrictMode: \tat android.os.StrictMode$AndroidBlockGuardPolicy.onReadFromDisk(StrictMode.java:1)",
        ]);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].label, "StrictMode: DiskReadViolation");
        assert_eq!(ev[0].ms, Some(12.0));
        assert_eq!(ev[0].detail.len(), 2);
    }

    #[test]
    fn groups_wait_until_quiet() {
        let mut p = LogParser::default();
        let t0 = Instant::now();
        assert!(p
            .feed(
                "11-29 19:41:17.100  4321  4321 E AndroidRuntime: FATAL EXCEPTION: main",
                t0
            )
            .events
            .is_empty());
        assert!(p.flush(t0 + Duration::from_millis(100)).is_empty());
        assert_eq!(p.flush(t0 + SETTLE).len(), 1);
    }

    #[test]
    fn every_line_is_kept_and_event_lines_are_tagged() {
        let mut p = LogParser::default();
        let t0 = Instant::now();
        let mut feed = |l: &str| p.feed(l, t0).line.unwrap();
        let plain = feed("11-29 19:41:17.100  4321  4330 D OkHttp  : --> GET https://x/y");
        assert_eq!(
            (plain.level, plain.tag.as_str(), plain.kind),
            ('D', "OkHttp", None)
        );
        assert_eq!(plain.time, "19:41:17.100");
        let first = feed("11-29 19:41:17.200  4321  4321 E AndroidRuntime: FATAL EXCEPTION: main");
        assert_eq!(first.kind, Some(Kind::Crash));
        let named = feed(
            "11-29 19:41:17.200  4321  4321 E AndroidRuntime: Process: com.example.app, PID: 4321",
        );
        assert_eq!(named.owner.as_deref(), Some("com.example.app"));
        let frame = feed("11-29 19:41:17.200  4321  4321 E AndroidRuntime: \tat a.B.c(B.kt:1)");
        assert_eq!(frame.kind, Some(Kind::Crash));
        let start = feed("11-29 19:41:18.000   600   650 I ActivityTaskManager: Displayed com.example.app/.Main for user 0: +300ms");
        assert_eq!(start.kind, Some(Kind::Start));
        assert_eq!(start.owner.as_deref(), Some("com.example.app"));
        assert!(p.feed("--------- beginning of main", t0).line.is_none());
    }

    #[test]
    fn process_ownership() {
        assert!(belongs("com.example.app", "com.example.app"));
        assert!(belongs("com.example.app:sync", "com.example.app"));
        assert!(!belongs("com.example.application", "com.example.app"));
        assert!(!belongs("com.other", "com.example.app"));
    }

    #[test]
    fn durations() {
        assert_eq!(parse_plus_ms("+412ms"), Some(412.0));
        assert_eq!(parse_plus_ms("+1s234ms"), Some(1234.0));
        assert_eq!(parse_plus_ms("+2s"), Some(2000.0));
        assert_eq!(parse_duration_ms("120.5ms"), Some(120.5));
        assert_eq!(parse_duration_ms("37us"), Some(0.037));
        assert_eq!(parse_duration_ms("1.5s"), Some(1500.0));
    }
}
