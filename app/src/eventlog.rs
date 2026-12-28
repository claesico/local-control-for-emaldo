// SPDX-License-Identifier: GPL-3.0-only
//
// The driver's event log: what `Store::add_event` and the OCPP `logt!` lines leave
// behind for the web UI (`GET /api/v1/log`, `GET /api/v1/events`).
//
// Memory. Two rings, so that a chatty source can never push out the lines that
// matter: the normal ring holds info/warn/error, the debug ring only the OCPP
// frames. Each ring has an age limit (RETENTION_S = 96 h) and its own byte cap
// (10 MB each); the oldest line goes first and `dropped` counts them. An entry
// is compact (source interned to a u16, level and category u8, 32-bit time) and
// consecutive identical (source, level, message) lines are coalesced into one
// entry with a repeat count `n` and the time of the last repeat. A coalesced entry
// gets a NEW seq (it moved to the end), so `after=<seq>` polling sees the update.
//
// Flash. When persistence is on (`start_persistence`) every new line is also put in
// a pending buffer. A background thread appends the buffer to
// `<dir>/events-YYYYMMDD.jsonl` (UTC day of the line, newline-delimited JSON, only
// the redacted and truncated text) with an fsync, and
//  - at most once per FLUSH_EVERY (15 min) and only when something is pending;
//  - at once when a CRITICAL line arrives (level error, a message containing
//    STOP_ZERO, or category security at warn or above): the writer thread is woken
//    (add_event itself never touches the disk), but critical flushes are at most
//    one per CRITICAL_MIN_GAP (60 s): critical lines inside the gap are written
//    when the gap ends, so a fault loop cannot write all the time.
// A power cut can lose up to 15 minutes (accepted); there is no shutdown flush
// because the process is simply killed by systemd. Old segments are never
// rewritten; whole days older than 96 h are deleted at each flush. Flash volume
// (measured): about 2.7 MB per 50k OCPP frames; the real battery logs about 11k
// frames a day, so the debug lines cost roughly 3 MB a day and the whole 96 h log
// stays in the low tens of MB. The pending buffer keeps normal and debug lines in
// separate queues, so a burst of frames can never push a warning out of it. A repeat of an
// entry that was already written is appended as a delta line (`n` = repeats since),
// and the loader merges consecutive identical lines again.
// At start a background thread reads the segments back (a corrupt or half-written
// line is skipped), the sequence numbers continue after the highest loaded one.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};

use crate::telemetry::now_unix;

/// How long a line is kept, in memory and on flash.
pub const RETENTION_S: u64 = 96 * 3600;
/// Byte caps (estimated, see `rec_bytes`) of the normal and the debug ring.
pub const MAX_NORMAL_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_DEBUG_BYTES: usize = 10 * 1024 * 1024;
/// A stored message is cut here, at a character boundary, and gets an ellipsis.
pub const MAX_MSG_CHARS: usize = 400;
/// What `GET /api/v1/log` returns without `limit`, and the largest it ever returns.
pub const DEFAULT_LIMIT: usize = 300;
pub const MAX_LIMIT: usize = 2000;
/// What `Store::events()` (the Status tab card) returns.
pub const RECENT: usize = 200;
/// The periodic flush.
pub const FLUSH_EVERY: u64 = 900;
/// Minimum time between two flushes caused by critical lines.
pub const CRITICAL_MIN_GAP: u64 = 60;
/// Lines waiting for the disk are capped per queue (normal, debug) when the disk keeps failing.
const PENDING_MAX: usize = 20_000;
/// Heap bookkeeping per message allocation, added to the byte estimate.
const ALLOC_OVERHEAD: usize = 16;
/// Source names are interned; a log that somehow has more falls back to "other".
const MAX_SOURCES: usize = 4096;

pub const LEVELS: [&str; 4] = ["debug", "info", "warn", "error"];
const DEBUG: u8 = 0;
const WARN: u8 = 2;
const ERROR: u8 = 3;

fn level_id(level: &str) -> u8 {
    match level {
        "debug" => 0,
        "warn" => 2,
        "error" => 3,
        _ => 1, // info and anything unknown
    }
}

/// One log line as the UI and `/api/v1/events` see it. `n` (repeats) is left out when 1.
#[derive(Clone, Debug, Serialize)]
pub struct Entry {
    pub seq: u64,
    pub time: u64,
    pub level: String,
    pub cat: String,
    pub source: String,
    pub message: String,
    #[serde(skip_serializing_if = "is_one")]
    pub n: u32,
}

fn is_one(n: &u32) -> bool {
    *n == 1
}

/// The categories, in the order the UI shows them: (id, label).
pub const CATS: [(&str, &str); 8] = [
    ("ev", "Charging (EV)"),
    ("ocpp", "OCPP messages"),
    ("battery", "Battery & power"),
    ("market", "Prices & plan"),
    ("network", "Network"),
    ("update", "Updates"),
    ("security", "Security"),
    ("system", "System"),
];
const SECURITY: u8 = 6;

/// The category of an event source. Fixed at insert time; a source nobody
/// listed lands in "system" so no line is ever hidden by a missing mapping.
pub fn category_of(source: &str) -> &'static str {
    match source {
        "ev" => "ev",
        "ocpp" => "ocpp",
        "control" | "policy" | "limits" | "boost" | "sleep" | "can" | "mcu" | "hermes"
        | "meter" | "extpv" | "solar" | "outtemp" => "battery",
        "prices" | "tariff" | "geo" => "market",
        "mqtt" | "mqtt-override" | "mdns" | "wled" | "web" => "network",
        "update" => "update",
        "auth" => "security",
        _ => "system",
    }
}

fn cat_index(source: &str) -> u8 {
    let c = category_of(source);
    CATS.iter()
        .position(|(id, _)| *id == c)
        .unwrap_or(CATS.len() - 1) as u8
}

/// A stored line, as small as it gets: ~40 bytes plus the message.
#[derive(Clone)]
struct Rec {
    seq: u64,
    /// Unix seconds of the last repeat (u32 holds it until 2106).
    time: u32,
    /// How many times this (source, level, message) came in a row.
    n: u32,
    /// Index into `Inner::names`.
    src: u16,
    lvl: u8,
    cat: u8,
    msg: Box<str>,
}

/// The memory a record is charged: the struct, the text, the allocator's header.
fn rec_bytes(r: &Rec) -> usize {
    std::mem::size_of::<Rec>() + r.msg.len() + ALLOC_OVERHEAD
}

struct Persist {
    dir: PathBuf,
    /// Info/warn/error lines not on disk yet (delta lines, see the module comment).
    pending: Vec<Rec>,
    /// The same for debug lines, so frames cannot push a warning out of the queue.
    pending_dbg: Vec<Rec>,
    last_flush: u64,
    last_crit_flush: u64,
    /// A critical line is waiting in `pending`.
    crit: bool,
}

impl Persist {
    fn queue(&mut self, debug: bool) -> &mut Vec<Rec> {
        if debug {
            &mut self.pending_dbg
        } else {
            &mut self.pending
        }
    }

    fn is_empty(&self) -> bool {
        self.pending.is_empty() && self.pending_dbg.is_empty()
    }
}

/// Keep the newest `PENDING_MAX` lines of a queue.
fn cap_queue(q: &mut Vec<Rec>) {
    if q.len() > PENDING_MAX {
        let excess = q.len() - PENDING_MAX;
        q.drain(..excess);
    }
}

struct Inner {
    normal: VecDeque<Rec>,
    debug: VecDeque<Rec>,
    nbytes: usize,
    dbytes: usize,
    cap_normal: usize,
    cap_debug: usize,
    seq: u64,
    dropped: u64,
    /// Entries held per category (index into `CATS`).
    counts: [u32; CATS.len()],
    /// Interned source names; id 0 is the fallback.
    names: Vec<Box<str>>,
    /// Lines with a seq up to this one were loaded from disk (they predate this start).
    loaded_max: u64,
    persist: Option<Persist>,
}

impl Default for Inner {
    fn default() -> Self {
        Inner {
            normal: VecDeque::new(),
            debug: VecDeque::new(),
            nbytes: 0,
            dbytes: 0,
            cap_normal: MAX_NORMAL_BYTES,
            cap_debug: MAX_DEBUG_BYTES,
            seq: 0,
            dropped: 0,
            counts: [0; CATS.len()],
            names: vec!["other".into()],
            loaded_max: 0,
            persist: None,
        }
    }
}

impl Inner {
    fn intern(&mut self, name: &str) -> u16 {
        if let Some(i) = self.names.iter().position(|n| &**n == name) {
            return i as u16;
        }
        if self.names.len() >= MAX_SOURCES {
            return 0;
        }
        self.names.push(name.into());
        (self.names.len() - 1) as u16
    }

    fn ring(&mut self, debug: bool) -> &mut VecDeque<Rec> {
        if debug {
            &mut self.debug
        } else {
            &mut self.normal
        }
    }

    fn evict_front(&mut self, debug: bool) -> bool {
        let Some(r) = self.ring(debug).pop_front() else {
            return false;
        };
        let b = rec_bytes(&r);
        if debug {
            self.dbytes = self.dbytes.saturating_sub(b);
        } else {
            self.nbytes = self.nbytes.saturating_sub(b);
        }
        self.counts[r.cat as usize] = self.counts[r.cat as usize].saturating_sub(1);
        self.dropped += 1;
        true
    }

    /// Age and byte limits of one ring.
    fn enforce(&mut self, debug: bool, now: u64) {
        let cutoff = now.saturating_sub(RETENTION_S);
        while self
            .ring(debug)
            .front()
            .is_some_and(|r| (r.time as u64) < cutoff)
        {
            self.evict_front(debug);
        }
        loop {
            let (bytes, cap) = if debug {
                (self.dbytes, self.cap_debug)
            } else {
                (self.nbytes, self.cap_normal)
            };
            // Always keep the newest line, even when it alone is over a tiny cap.
            if bytes <= cap || self.ring(debug).len() <= 1 {
                break;
            }
            self.evict_front(debug);
        }
    }

    /// Store `n` occurrences of one line. `time` is the line's time, `now` the clock for
    /// the age limit; `seq` forces the number (the loader), `pend` queues it for the disk.
    /// True when the line is critical.
    #[allow(clippy::too_many_arguments)]
    fn add(
        &mut self,
        time: u64,
        now: u64,
        lvl: u8,
        source: &str,
        msg: &str,
        n: u32,
        seq: Option<u64>,
        pend: bool,
    ) -> bool {
        let src = self.intern(source);
        let cat = cat_index(source);
        let debug = lvl == DEBUG;
        let new_seq = match seq {
            Some(s) => s.max(self.seq + 1),
            None => self.seq + 1,
        };
        self.seq = new_seq;
        let t32 = time.min(u32::MAX as u64) as u32;
        let same_as_last = self
            .ring(debug)
            .back()
            .is_some_and(|l| l.src == src && l.lvl == lvl && *l.msg == *msg);
        let old_seq;
        if same_as_last {
            let l = self.ring(debug).back_mut().unwrap();
            old_seq = Some(l.seq);
            l.n = l.n.saturating_add(n);
            l.time = t32;
            l.seq = new_seq;
        } else {
            old_seq = None;
            let r = Rec {
                seq: new_seq,
                time: t32,
                n,
                src,
                lvl,
                cat,
                msg: msg.into(),
            };
            let b = rec_bytes(&r);
            if debug {
                self.dbytes += b;
            } else {
                self.nbytes += b;
            }
            self.counts[cat as usize] += 1;
            self.ring(debug).push_back(r);
        }
        self.enforce(debug, now);
        let critical =
            lvl == ERROR || msg.contains("STOP_ZERO") || (cat == SECURITY && lvl >= WARN);
        if pend {
            if let Some(p) = self.persist.as_mut() {
                match (old_seq, p.queue(debug).last_mut()) {
                    // The entry's previous state is still waiting: fold the repeat in.
                    (Some(old), Some(last)) if last.seq == old => {
                        last.n = last.n.saturating_add(n);
                        last.time = t32;
                        last.seq = new_seq;
                    }
                    _ => p.queue(debug).push(Rec {
                        seq: new_seq,
                        time: t32,
                        n,
                        src,
                        lvl,
                        cat,
                        msg: msg.into(),
                    }),
                }
                cap_queue(p.queue(debug));
                if critical {
                    p.crit = true;
                }
            }
        }
        critical
    }

    fn entry(&self, r: &Rec) -> Entry {
        Entry {
            seq: r.seq,
            time: r.time as u64,
            level: LEVELS[r.lvl as usize].to_string(),
            cat: CATS[r.cat as usize].0.to_string(),
            source: self.names[r.src as usize].to_string(),
            message: r.msg.to_string(),
            n: r.n,
        }
    }
}

pub struct EventLog {
    inner: Mutex<Inner>,
    boot: u64,
    /// The writer thread waits here; a critical line wakes it.
    wake: (Mutex<()>, Condvar),
    /// Held while lines are on their way to the disk, so `flush_now` cannot
    /// return (and the process exit) in the middle of the writer's flush.
    writing: Mutex<()>,
}

impl Default for EventLog {
    fn default() -> Self {
        EventLog {
            inner: Mutex::new(Inner::default()),
            boot: now_unix(),
            wake: (Mutex::new(()), Condvar::new()),
            writing: Mutex::new(()),
        }
    }
}

impl EventLog {
    pub fn new() -> Arc<EventLog> {
        Arc::new(EventLog::default())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A panicked writer must not take the log away from the UI.
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Store one line now. Level "debug" goes to the debug ring. The category comes from the source.
    pub fn push(&self, level: &str, source: &str, message: &str) {
        self.push_at(now_unix(), level, source, message);
    }

    /// `push` with an explicit clock (tests).
    pub fn push_at(&self, now: u64, level: &str, source: &str, message: &str) {
        let message = truncate(&redact(message), MAX_MSG_CHARS);
        let critical = self
            .lock()
            .add(now, now, level_id(level), source, &message, 1, None, true);
        if critical {
            self.wake.1.notify_one();
        }
    }

    /// The newest `n` non-debug entries, oldest first (the Status tab card).
    pub fn recent(&self, n: usize) -> Vec<Entry> {
        let g = self.lock();
        let skip = g.normal.len().saturating_sub(n);
        g.normal.iter().skip(skip).map(|r| g.entry(r)).collect()
    }

    /// (normal entries held, debug entries held, estimated bytes of both, dropped so far).
    #[cfg(test)]
    pub fn stats(&self) -> (usize, usize, usize, u64) {
        let g = self.lock();
        (
            g.normal.len(),
            g.debug.len(),
            g.nbytes + g.dbytes,
            g.dropped,
        )
    }

    /// Age limit on both rings; run by the writer thread, also drops spare capacity.
    pub fn prune(&self, now: u64) {
        let mut g = self.lock();
        g.enforce(false, now);
        g.enforce(true, now);
        if g.normal.capacity() > 2 * g.normal.len() + 1024 {
            g.normal.shrink_to_fit();
        }
        if g.debug.capacity() > 2 * g.debug.len() + 1024 {
            g.debug.shrink_to_fit();
        }
    }

    /// The `/api/v1/log` answer.
    pub fn query(&self, f: &Filter) -> Value {
        let g = self.lock();
        let mut hits: Vec<&Rec> = Vec::new();
        hits.extend(select(&g.normal, f, &g.names));
        if f.min_level == DEBUG {
            hits.extend(select(&g.debug, f, &g.names));
        }
        hits.sort_by_key(|r| r.seq);
        // Polling (`after`) walks forward from the cursor so nothing is skipped when
        // more than `limit` lines arrived; otherwise the newest `limit` (an older page
        // with `before`).
        let picked: Vec<&Rec> = if f.after.is_some() {
            hits.into_iter().take(f.limit).collect()
        } else {
            let skip = hits.len().saturating_sub(f.limit);
            hits.into_iter().skip(skip).collect()
        };
        let entries: Vec<Value> = picked
            .iter()
            .map(|r| {
                let mut e = json!({
                    "seq": r.seq, "t": r.time, "lvl": LEVELS[r.lvl as usize], "cat": CATS[r.cat as usize].0,
                    "src": &*g.names[r.src as usize], "msg": &*r.msg,
                });
                if r.n > 1 {
                    e["n"] = json!(r.n);
                }
                if r.seq <= g.loaded_max {
                    e["old"] = json!(true);
                }
                e
            })
            .collect();
        let cats: Vec<Value> = CATS
            .iter()
            .zip(g.counts)
            .map(|((id, label), n)| json!({"id": id, "label": label, "count": n}))
            .collect();
        let oldest = [g.normal.front(), g.debug.front()]
            .into_iter()
            .flatten()
            .map(|r| r.time)
            .min();
        json!({
            "boot": self.boot,
            "now": now_unix(),
            "seq": g.seq,
            "dropped": g.dropped,
            "oldest": oldest,
            "retention_h": RETENTION_S / 3600,
            "cats": cats,
            "entries": entries,
        })
    }

    // -- persistence ---------------------------------------------------------

    /// Turn the pending buffer on. `now` starts the 15 minute timer.
    pub fn enable_persistence(&self, dir: PathBuf, now: u64) {
        self.lock().persist = Some(Persist {
            dir,
            pending: Vec::new(),
            pending_dbg: Vec::new(),
            last_flush: now,
            last_crit_flush: 0,
            crit: false,
        });
    }

    /// Append the pending lines to their day files when a flush is due (see the module
    /// comment). True when something was written.
    pub fn flush_at(&self, now: u64) -> bool {
        self.flush(now, false)
    }

    /// Append whatever is pending now, due or not: the process is about to exit.
    pub fn flush_now(&self) -> bool {
        self.flush(now_unix(), true)
    }

    fn flush(&self, now: u64, force: bool) -> bool {
        let _writing = self.writing.lock().unwrap_or_else(|p| p.into_inner());
        let (dir, taken, lines, was_crit) = {
            let mut guard = self.lock();
            let Inner { persist, names, .. } = &mut *guard;
            let Some(p) = persist.as_mut() else {
                return false;
            };
            if p.is_empty() {
                p.crit = false;
                return false;
            }
            let timer = now >= p.last_flush + FLUSH_EVERY;
            let critical = p.crit && now >= p.last_crit_flush + CRITICAL_MIN_GAP;
            if !timer && !critical && !force {
                return false;
            }
            p.last_flush = now;
            if critical {
                p.last_crit_flush = now;
            }
            let was_crit = std::mem::take(&mut p.crit);
            // Both queues, in the order the lines were logged.
            let mut taken = std::mem::take(&mut p.pending);
            taken.append(&mut p.pending_dbg);
            taken.sort_by_key(|r| r.seq);
            let mut lines: BTreeMap<String, String> = BTreeMap::new();
            for r in &taken {
                let buf = lines.entry(day_of(r.time as u64)).or_default();
                buf.push_str(&line_of(r, names));
                buf.push('\n');
            }
            (p.dir.clone(), taken, lines, was_crit)
        };
        if append_days(&dir, &lines).is_err() {
            // Keep them for the next flush; a dead disk must not eat memory.
            let mut g = self.lock();
            if let Some(p) = g.persist.as_mut() {
                // Back in front of what arrived meanwhile, each line in its own queue.
                let (mut dbg, mut normal): (Vec<Rec>, Vec<Rec>) =
                    taken.into_iter().partition(|r| r.lvl == DEBUG);
                normal.append(&mut p.pending);
                dbg.append(&mut p.pending_dbg);
                p.pending = normal;
                p.pending_dbg = dbg;
                p.crit |= was_crit;
                cap_queue(&mut p.pending);
                cap_queue(&mut p.pending_dbg);
            }
            return false;
        }
        delete_old_segments(&dir, now);
        true
    }

    /// Seconds the writer thread may sleep before something could be due.
    pub fn wait_secs(&self, now: u64) -> u64 {
        let g = self.lock();
        let Some(p) = g.persist.as_ref() else {
            return 30;
        };
        if p.is_empty() {
            return 10;
        }
        let mut due = p.last_flush + FLUSH_EVERY;
        if p.crit {
            due = due.min(p.last_crit_flush + CRITICAL_MIN_GAP);
        }
        due.saturating_sub(now).clamp(1, 10)
    }

    /// Read the day files newer than the retention back in (the writer thread does this
    /// first). Returns the number of lines read. Live lines logged meanwhile are renumbered
    /// to follow the loaded ones.
    pub fn load_from_disk(&self, now: u64) -> usize {
        let Some(dir) = self.lock().persist.as_ref().map(|p| p.dir.clone()) else {
            return 0;
        };
        let loaded = read_segments(&dir, now);
        let count = loaded.len();
        let base = loaded.iter().map(|l| l.seq).max().unwrap_or(0);
        let mut g = self.lock();
        // Park what was logged since start, load the old lines, put the live ones after them.
        let live_normal = std::mem::take(&mut g.normal);
        let live_debug = std::mem::take(&mut g.debug);
        let live_seq = g.seq;
        g.nbytes = 0;
        g.dbytes = 0;
        g.counts = [0; CATS.len()];
        g.seq = 0;
        for l in &loaded {
            let lvl = l.lvl;
            g.add(l.t, now, lvl, &l.src, &l.msg, l.n, Some(l.seq), false);
        }
        g.loaded_max = g.seq;
        let mut live: Vec<Rec> = live_normal.into_iter().chain(live_debug).collect();
        live.sort_by_key(|r| r.seq);
        for r in live {
            let src = g.names[r.src as usize].to_string();
            g.add(
                r.time as u64,
                now,
                r.lvl,
                &src,
                &r.msg,
                r.n,
                Some(base + r.seq),
                false,
            );
        }
        g.seq = g.seq.max(base + live_seq);
        if let Some(p) = g.persist.as_mut() {
            for r in p.pending.iter_mut().chain(p.pending_dbg.iter_mut()) {
                r.seq += base;
            }
        }
        count
    }

    /// Everything the writer thread does in one round.
    pub fn tick(&self, now: u64) {
        self.prune(now);
        self.flush_at(now);
    }
}

/// The records of one ring that pass the filter, in seq order, at most `limit`:
/// the first ones after a cursor, else the newest ones. The ring is seq-sorted, so the
/// `after` / `before` window is found by bisection and a poll costs O(new lines).
fn select<'a>(ring: &'a VecDeque<Rec>, f: &Filter, names: &[Box<str>]) -> Vec<&'a Rec> {
    let lo = f.after.map_or(0, |a| ring.partition_point(|r| r.seq <= a));
    let hi = f
        .before
        .map_or(ring.len(), |b| ring.partition_point(|r| r.seq < b));
    if lo >= hi {
        return Vec::new();
    }
    let range = ring.range(lo..hi);
    if f.after.is_some() {
        range
            .filter(|r| f.matches(r, names))
            .take(f.limit)
            .collect()
    } else {
        let mut v: Vec<&Rec> = range
            .rev()
            .filter(|r| f.matches(r, names))
            .take(f.limit)
            .collect();
        v.reverse();
        v
    }
}

/// What a `/api/v1/log` request asks for.
#[derive(Clone, Debug)]
pub struct Filter {
    /// Bit i = category `CATS[i]` wanted; None = all.
    pub cat_mask: Option<u8>,
    /// 0 debug, 1 info, 2 warn, 3 error.
    pub min_level: u8,
    /// Lower-cased needle over source + message.
    pub q: String,
    pub after: Option<u64>,
    pub before: Option<u64>,
    pub limit: usize,
}

impl Default for Filter {
    fn default() -> Self {
        Filter {
            cat_mask: None,
            min_level: 1,
            q: String::new(),
            after: None,
            before: None,
            limit: DEFAULT_LIMIT,
        }
    }
}

impl Filter {
    /// Parse a raw query string (`cat=ev,ocpp&level=warn&q=a%20b`). Unknown keys
    /// and unparsable values fall back to the defaults.
    pub fn from_query(query: &str) -> Filter {
        let mut f = Filter::default();
        for kv in query.split('&') {
            let Some((k, v)) = kv.split_once('=') else {
                continue;
            };
            let v = percent_decode(v);
            match k {
                "cat" => {
                    let wanted: Vec<String> = v
                        .split(',')
                        .map(|c| c.trim().to_ascii_lowercase())
                        .filter(|c| !c.is_empty())
                        .collect();
                    f.cat_mask = if wanted.is_empty() {
                        None
                    } else {
                        Some(
                            CATS.iter()
                                .enumerate()
                                .filter(|(_, (id, _))| wanted.iter().any(|w| w == id))
                                .fold(0u8, |m, (i, _)| m | 1 << i),
                        )
                    };
                }
                "level" => {
                    f.min_level = match v.trim().to_ascii_lowercase().as_str() {
                        "debug" => 0,
                        "warn" | "warning" => 2,
                        "error" => 3,
                        _ => 1,
                    }
                }
                "q" => f.q = v.to_lowercase(),
                "after" => f.after = parse_number(&v),
                "before" => f.before = parse_number(&v),
                "limit" => {
                    if let Some(n) = parse_number(&v) {
                        f.limit = (n.min(MAX_LIMIT as u64) as usize).max(1);
                    }
                }
                _ => {}
            }
        }
        f
    }

    fn matches(&self, r: &Rec, names: &[Box<str>]) -> bool {
        if r.lvl < self.min_level {
            return false;
        }
        if self.cat_mask.is_some_and(|m| m & (1 << r.cat) == 0) {
            return false;
        }
        self.q.is_empty()
            || contains_ci(&names[r.src as usize], &self.q)
            || contains_ci(&r.msg, &self.q)
    }
}

/// A number from a query value. All digits but too big for a u64 means "the maximum"
/// (`after=99999999999999999999` is past every entry), not "not given"; anything else
/// that is not a number is not given.
fn parse_number(v: &str) -> Option<u64> {
    let v = v.trim();
    match v.parse::<u64>() {
        Ok(n) => Some(n),
        Err(_) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) => Some(u64::MAX),
        Err(_) => None,
    }
}

/// Case-insensitive substring; `needle` is already lower-cased.
fn contains_ci(hay: &str, needle: &str) -> bool {
    if needle.is_ascii() {
        let (h, n) = (hay.as_bytes(), needle.as_bytes());
        return n.len() <= h.len() && h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n));
    }
    hay.to_lowercase().contains(needle)
}

// -- disk ---------------------------------------------------------------------

/// `YYYYMMDD` (UTC) of a unix time; string order is date order.
fn day_of(t: u64) -> String {
    crate::timectl::rfc3339_utc(t as i64)[..10].replace('-', "")
}

fn segment_name(day: &str) -> String {
    format!("events-{day}.jsonl")
}

/// The day of a segment file name, if it is one.
fn segment_day(name: &str) -> Option<&str> {
    let day = name.strip_prefix("events-")?.strip_suffix(".jsonl")?;
    (day.len() == 8 && day.bytes().all(|b| b.is_ascii_digit())).then_some(day)
}

/// One line of a day file. The text is the stored (redacted, truncated) one.
fn line_of(r: &Rec, names: &[Box<str>]) -> String {
    let mut v = json!({"seq": r.seq, "t": r.time, "lvl": LEVELS[r.lvl as usize], "src": &*names[r.src as usize], "msg": &*r.msg});
    if r.n > 1 {
        v["n"] = json!(r.n);
    }
    v.to_string()
}

/// Append each day's text to its file and fsync it. A file whose last line was cut short
/// (power cut) gets a newline first, so the new lines do not glue onto the broken one.
fn append_days(dir: &Path, days: &BTreeMap<String, String>) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for (day, text) in days {
        let path = dir.join(segment_name(day));
        let needs_newline = match std::fs::File::open(&path) {
            Ok(mut f) => {
                let len = f.metadata()?.len();
                if len == 0 {
                    false
                } else {
                    f.seek(SeekFrom::Start(len - 1))?;
                    let mut b = [0u8; 1];
                    f.read_exact(&mut b)?;
                    b[0] != b'\n'
                }
            }
            Err(_) => false,
        };
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        if needs_newline {
            f.write_all(b"\n")?;
        }
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    // A new file is only durable once its directory entry is.
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Delete the day files that lie wholly before the retention window.
fn delete_old_segments(dir: &Path, now: u64) {
    let oldest_day = day_of(now.saturating_sub(RETENTION_S));
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if segment_day(&name).is_some_and(|d| d < oldest_day.as_str()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

struct Loaded {
    seq: u64,
    t: u64,
    lvl: u8,
    src: String,
    msg: String,
    n: u32,
}

/// All lines of the day files inside the retention window, oldest first. A line that
/// does not parse (a cut-off last line, garbage) is skipped.
fn read_segments(dir: &Path, now: u64) -> Vec<Loaded> {
    let cutoff = now.saturating_sub(RETENTION_S);
    let oldest_day = day_of(cutoff);
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let day = segment_day(&name)?.to_string();
            (day.as_str() >= oldest_day.as_str()).then(|| (day, e.path()))
        })
        .collect();
    files.sort();
    let mut out = Vec::new();
    let mut last_seq = 0;
    for (_, path) in files {
        let Ok(f) = std::fs::File::open(&path) else {
            continue;
        };
        let mut rd = std::io::BufReader::new(f);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match rd.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let Ok(v) = serde_json::from_slice::<Value>(&buf) else {
                continue;
            };
            let (Some(seq), Some(t), Some(src), Some(msg)) = (
                v["seq"].as_u64(),
                v["t"].as_u64(),
                v["src"].as_str(),
                v["msg"].as_str(),
            ) else {
                continue;
            };
            let lvl = level_id(v["lvl"].as_str().unwrap_or("info"));
            if t < cutoff || seq <= last_seq {
                continue; // too old, or out of order (a damaged file): never go backwards
            }
            last_seq = seq;
            let n = v["n"].as_u64().unwrap_or(1).clamp(1, u32::MAX as u64) as u32;
            out.push(Loaded {
                seq,
                t,
                lvl,
                src: src.to_string(),
                msg: msg.to_string(),
                n,
            });
        }
    }
    out
}

/// Keep the log on flash: pending buffer on, then a thread that loads the old days and
/// flushes on the timer and on critical lines. Returns at once.
pub fn start_persistence(log: Arc<EventLog>, dir: PathBuf) {
    log.enable_persistence(dir, now_unix());
    let spawned = std::thread::Builder::new()
        .name("eventlog".into())
        .spawn(move || {
            let loaded = log.load_from_disk(now_unix());
            eprintln!("eventlog: loaded {loaded} lines from flash");
            loop {
                let now = now_unix();
                log.tick(now);
                let wait = log.wait_secs(now);
                let guard = log.wake.0.lock().unwrap_or_else(|p| p.into_inner());
                let _ = log.wake.1.wait_timeout(guard, Duration::from_secs(wait));
            }
        });
    if let Err(e) = spawned {
        eprintln!("eventlog: cannot start the writer thread: {e}");
    }
}

/// `%XX` and `+` (space) decoding for one query value. A `%` that is not followed
/// by two hex digits stays as it is; the bytes are read as UTF-8 (lossy).
pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < b.len() && hex(b[i + 1]).is_some() && hex(b[i + 2]).is_some() => {
                out.push(hex(b[i + 1]).unwrap() * 16 + hex(b[i + 2]).unwrap());
                i += 3;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(c: u8) -> Option<u8> {
    (c as char).to_digit(16).map(|d| d as u8)
}

/// Cut to `max` characters (never inside one) and mark the cut with an ellipsis.
pub fn truncate(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        None => s.to_string(),
        Some((at, _)) => format!("{}…", &s[..at]),
    }
}

/// First two characters of a secret, then `***`.
fn mask(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    // A short value would show most of itself: hide it whole.
    if value.chars().count() <= 3 {
        return "***".to_string();
    }
    let head: String = value.chars().take(2).collect();
    format!("{head}***")
}

/// Hide what must not sit in a log that the web UI serves: the value of the
/// OCPP keys idTag / idTagInfo / parentIdTag (a charge card number) when it is a
/// string, and the value after `password` / `Authorization` followed by `:` or `=`.
pub fn redact(text: &str) -> String {
    const JSON_KEYS: [&str; 3] = ["\"idtag\"", "\"idtaginfo\"", "\"parentidtag\""];
    const FREE_KEYS: [&str; 2] = ["password", "authorization"];
    // ASCII lower-casing keeps every byte offset, so the same index works on `text`.
    let lower = text.to_ascii_lowercase();
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let next = JSON_KEYS
            .iter()
            .map(|k| (k, true))
            .chain(FREE_KEYS.iter().map(|k| (k, false)))
            .filter_map(|(k, json)| lower[i..].find(k).map(|p| (i + p, k.len(), json)))
            .min_by_key(|(at, _, _)| *at);
        let Some((at, klen, json)) = next else {
            out.push_str(&text[i..]);
            break;
        };
        let key_end = at + klen;
        out.push_str(&text[i..key_end]);
        i = key_end;
        // `"password"` is a JSON key: step over the closing quote.
        if !json && i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
            out.push(b[i] as char);
            i += 1;
        }
        let ws = |i: &mut usize, out: &mut String| {
            while *i < b.len() && (b[*i] == b' ' || b[*i] == b'\t') {
                out.push(b[*i] as char);
                *i += 1;
            }
        };
        ws(&mut i, &mut out);
        if i >= b.len() || (b[i] != b':' && !(b[i] == b'=' && !json)) {
            continue; // the word without a value after it: leave the text alone
        }
        out.push(b[i] as char);
        i += 1;
        ws(&mut i, &mut out);
        if json {
            // A string or a number is a card number; an object (idTagInfo) is scanned on.
            if i < b.len() && (b[i].is_ascii_digit() || b[i] == b'-') {
                let start = i;
                while i < b.len() && matches!(b[i], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
                {
                    i += 1;
                }
                out.push_str(&mask(&text[start..i]));
            } else if i < b.len() && b[i] == b'"' {
                out.push('"');
                i += 1;
                let start = i;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                let end = i.min(b.len());
                out.push_str(&mask(&text[start..end]));
                // Keep the closing quote when there is one (a clipped payload has none).
                if end < b.len() {
                    out.push('"');
                    i = end + 1;
                } else {
                    i = end;
                }
            }
            continue;
        }
        // password: "x" / password=x / Authorization: Basic x
        let quoted = i < b.len() && (b[i] == b'"' || b[i] == b'\'');
        let quote = if quoted { Some(b[i]) } else { None };
        if quoted {
            out.push(b[i] as char);
            i += 1;
        }
        for scheme in ["basic ", "bearer "] {
            if lower[i..].starts_with(scheme) {
                out.push_str(&text[i..i + scheme.len()]);
                i += scheme.len();
                break;
            }
        }
        let start = i;
        while i < b.len() {
            let stop = match quote {
                Some(q) => b[i] == q,
                None => matches!(b[i], b' ' | b'\t' | b'"' | b'\'' | b',' | b'}' | b'&'),
            };
            if stop {
                break;
            }
            i += 1;
        }
        out.push_str(&mask(&text[start..i]));
    }
    out
}

// -- the process-wide sink for the OCPP lines ---------------------------------

/// Where `capture` puts lines. Empty until the driver installs its store's log,
/// so the bridge role captures nothing. Under test the sink belongs to the
/// installing thread, so parallel tests that log OCPP lines cannot leak into it.
#[cfg(not(test))]
static SINK: Mutex<Option<Arc<EventLog>>> = Mutex::new(None);
#[cfg(test)]
thread_local! {
    static SINK: std::cell::RefCell<Option<Arc<EventLog>>> = const { std::cell::RefCell::new(None) };
}

/// Route captured `logt!` lines into `log` from now on.
pub fn install(log: Arc<EventLog>) {
    #[cfg(not(test))]
    {
        *SINK.lock().unwrap_or_else(|p| p.into_inner()) = Some(log);
    }
    #[cfg(test)]
    SINK.with(|s| *s.borrow_mut() = Some(log));
}

#[cfg(test)]
pub fn uninstall() {
    SINK.with(|s| *s.borrow_mut() = None);
}

/// The installed log, without ever waiting for it.
fn sink() -> Option<Arc<EventLog>> {
    #[cfg(not(test))]
    {
        SINK.try_lock()
            .ok()
            .and_then(|g| g.as_ref().map(Arc::clone))
    }
    #[cfg(test)]
    SINK.with(|s| s.borrow().clone())
}

fn warns(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    ["cannot", "failed", "refused", "rejected", "ignored"]
        .iter()
        .any(|w| t.contains(w))
}

/// Put one `logt!` line (without its time stamp) in the log. Never blocks on the
/// sink and never panics: a busy sink drops the line, stderr has it anyway.
pub fn capture(line: &str) {
    let Some(log) = sink() else { return };
    if let Some(rest) = line.strip_prefix("ocpp: ") {
        if rest.starts_with("< ") || rest.starts_with("> ") {
            log.push("debug", "ocpp", rest);
        } else {
            log.push(if warns(rest) { "warn" } else { "info" }, "ocpp", rest);
        }
    } else if let Some(rest) = line.strip_prefix("ev: ") {
        log.push("info", "ev", rest);
    } else {
        log.push("info", "main", line);
    }
}

/// Counts the bytes the test thread has allocated and not freed, to measure what an entry
/// really costs (requested sizes; the allocator's own headers come on top).
#[cfg(test)]
mod counting {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        static LIVE: Cell<isize> = const { Cell::new(0) };
    }

    pub struct Counting;

    fn add(n: isize) {
        let _ = LIVE.try_with(|c| c.set(c.get() + n));
    }

    pub fn live() -> isize {
        LIVE.with(|c| c.get())
    }

    // SAFETY: forwards every call to the system allocator unchanged.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            let p = unsafe { System.alloc(l) };
            if !p.is_null() {
                add(l.size() as isize);
            }
            p
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            unsafe { System.dealloc(p, l) };
            add(-(l.size() as isize));
        }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
            let q = unsafe { System.realloc(p, l, new) };
            if !q.is_null() {
                add(new as isize - l.size() as isize);
            }
            q
        }
    }
}

#[cfg(test)]
#[global_allocator]
static COUNTING: counting::Counting = counting::Counting;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const T0: u64 = 1_800_000_000;

    /// A scratch folder, removed at the end of the test.
    struct Tmp(PathBuf);
    impl Tmp {
        fn new(tag: &str) -> Tmp {
            static N: AtomicUsize = AtomicUsize::new(0);
            let p = std::env::temp_dir().join(format!(
                "lce-eventlog-{}-{tag}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Tmp(p)
        }
        fn file(&self, day: &str) -> PathBuf {
            self.0.join(segment_name(day))
        }
        fn text(&self, day: &str) -> String {
            std::fs::read_to_string(self.file(day)).unwrap_or_default()
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn log() -> EventLog {
        EventLog::default()
    }

    fn persisted(dir: &Path, now: u64) -> EventLog {
        let l = log();
        l.enable_persistence(dir.to_path_buf(), now);
        l
    }

    fn q(l: &EventLog, query: &str) -> Value {
        l.query(&Filter::from_query(query))
    }

    fn msgs(v: &Value) -> Vec<String> {
        v["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["msg"].as_str().unwrap().to_string())
            .collect()
    }

    fn all(l: &EventLog) -> Vec<Value> {
        q(l, "level=debug&limit=2000")["entries"]
            .as_array()
            .unwrap()
            .clone()
    }

    #[test]
    fn categories_follow_the_source() {
        assert_eq!(category_of("control"), "battery");
        assert_eq!(category_of("auth"), "security");
        assert_eq!(category_of("ev"), "ev");
        assert_eq!(category_of("prices"), "market");
        assert_eq!(category_of("mqtt-override"), "network");
        assert_eq!(category_of("update"), "update");
        assert_eq!(category_of("main"), "system");
        assert_eq!(category_of("never-heard-of-it"), "system");
    }

    #[test]
    fn answer_has_the_documented_shape() {
        let l = log();
        assert!(q(&l, "")["oldest"].is_null());
        l.push_at(T0, "info", "control", "one");
        l.push_at(T0 + 5, "warn", "auth", "two");
        let v = q(&l, "");
        for k in [
            "boot",
            "now",
            "seq",
            "dropped",
            "oldest",
            "retention_h",
            "cats",
            "entries",
        ] {
            assert!(v.get(k).is_some(), "{k}");
        }
        assert_eq!(v["retention_h"], 96);
        assert_eq!(v["oldest"], T0);
        let ids: Vec<&str> = v["cats"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            ["ev", "ocpp", "battery", "market", "network", "update", "security", "system"]
        );
        assert_eq!(v["cats"][2]["label"], "Battery & power");
        assert_eq!(v["cats"][2]["count"], 1);
        assert_eq!(v["cats"][6]["count"], 1);
        let e = v["entries"].as_array().unwrap();
        assert_eq!(e.len(), 2);
        assert!(e[0]["seq"].as_u64() < e[1]["seq"].as_u64());
        assert_eq!(e[0]["cat"], "battery");
        assert_eq!(e[0]["src"], "control");
        assert_eq!(e[0]["lvl"], "info");
        assert_eq!(e[0]["t"], T0);
        assert!(e[0].get("n").is_none() && e[0].get("old").is_none());
        assert_eq!(e[1]["cat"], "security");
        assert_eq!(v["seq"], 2);
    }

    #[test]
    fn debug_needs_level_debug() {
        let l = log();
        l.push_at(T0, "debug", "ocpp", "< 1 BootNotification {}");
        l.push_at(T0, "warn", "ocpp", "charge point rejected X");
        assert_eq!(msgs(&q(&l, "cat=ocpp")), ["charge point rejected X"]);
        assert_eq!(msgs(&q(&l, "cat=ocpp&level=debug")).len(), 2);
        // The category count holds every entry, whatever the level filter says.
        assert_eq!(q(&l, "")["cats"][1]["count"], 2);
    }

    #[test]
    fn level_is_a_minimum() {
        let l = log();
        l.push_at(T0, "info", "main", "i");
        l.push_at(T0, "warn", "main", "w");
        l.push_at(T0, "error", "main", "e");
        assert_eq!(msgs(&q(&l, "level=warn")), ["w", "e"]);
        assert_eq!(msgs(&q(&l, "level=error")), ["e"]);
        assert_eq!(msgs(&q(&l, "level=bogus")), ["i", "w", "e"]);
    }

    #[test]
    fn category_filter_takes_a_list() {
        let l = log();
        l.push_at(T0, "info", "ev", "a");
        l.push_at(T0, "info", "control", "b");
        l.push_at(T0, "info", "ocpp", "c");
        assert_eq!(msgs(&q(&l, "cat=ev,ocpp")), ["a", "c"]);
        assert_eq!(msgs(&q(&l, "cat=battery")), ["b"]);
        assert_eq!(msgs(&q(&l, "cat=")).len(), 3);
        assert!(msgs(&q(&l, "cat=nonsense")).is_empty());
        assert_eq!(msgs(&q(&l, "cat=EV, nonsense")), ["a"]);
    }

    #[test]
    fn search_is_case_insensitive_over_source_and_message() {
        let l = log();
        l.push_at(T0, "info", "Prices", "Fetched 24 values");
        l.push_at(T0, "info", "main", "100% sure");
        l.push_at(T0, "info", "main", "other");
        l.push_at(T0, "info", "main", "Ångström unit");
        assert_eq!(msgs(&q(&l, "q=FETCHED")).len(), 1);
        assert_eq!(msgs(&q(&l, "q=prices")).len(), 1);
        assert_eq!(msgs(&q(&l, "q=fetched%2024")).len(), 1);
        assert_eq!(msgs(&q(&l, "q=fetched+24")).len(), 1);
        assert_eq!(msgs(&q(&l, "q=100%25")).len(), 1);
        assert_eq!(msgs(&q(&l, "q=100%")).len(), 1); // a lone % stays a %
        assert_eq!(msgs(&q(&l, "q=%C3%A5ngstr")).len(), 1); // non-ASCII needle
        assert!(msgs(&q(&l, "q=nope")).is_empty());
    }

    #[test]
    fn percent_decoder_edge_cases() {
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("a+b"), "a b");
        assert_eq!(percent_decode("a%2Bb"), "a+b");
        assert_eq!(percent_decode("%"), "%");
        assert_eq!(percent_decode("%4"), "%4");
        assert_eq!(percent_decode("%zz"), "%zz");
        assert_eq!(percent_decode("%C3%A5"), "å");
        assert_eq!(percent_decode("%41%"), "A%");
    }

    #[test]
    fn after_and_before_use_the_sequence() {
        let l = log();
        for i in 1..=5 {
            l.push_at(T0, "info", "main", &format!("m{i}"));
        }
        assert_eq!(msgs(&q(&l, "after=3")), ["m4", "m5"]);
        assert!(msgs(&q(&l, "after=5")).is_empty());
        assert_eq!(msgs(&q(&l, "before=3")), ["m1", "m2"]);
        assert_eq!(msgs(&q(&l, "after=1&before=4")), ["m2", "m3"]);
        assert!(msgs(&q(&l, "before=1")).is_empty());
    }

    #[test]
    fn older_pages_walk_back_through_a_long_history() {
        let l = log();
        for i in 1..=1000 {
            l.push_at(T0 + i, "info", "main", &format!("m{i}"));
        }
        let page = q(&l, "limit=300");
        let first = page["entries"][0]["seq"].as_u64().unwrap();
        assert_eq!(first, 701);
        let older = q(&l, &format!("limit=300&before={first}"));
        let e = older["entries"].as_array().unwrap();
        assert_eq!(
            (e[0]["seq"].as_u64(), e[299]["seq"].as_u64()),
            (Some(401), Some(700))
        );
        let oldest = q(&l, "limit=2000&before=401");
        assert_eq!(oldest["entries"].as_array().unwrap().len(), 400);
        assert_eq!(oldest["entries"][0]["seq"], 1);
    }

    #[test]
    fn limit_is_clamped_and_keeps_the_newest() {
        let l = log();
        for i in 1..=10 {
            l.push_at(T0, "info", "main", &format!("m{i}"));
        }
        assert_eq!(msgs(&q(&l, "limit=3")), ["m8", "m9", "m10"]);
        assert_eq!(msgs(&q(&l, "limit=0")).len(), 1);
        assert_eq!(msgs(&q(&l, "limit=junk")).len(), 10);
        assert_eq!(Filter::from_query("limit=99999").limit, MAX_LIMIT);
        assert_eq!(Filter::from_query("").limit, DEFAULT_LIMIT);
        // Polling walks forward from the cursor.
        assert_eq!(msgs(&q(&l, "after=2&limit=3")), ["m3", "m4", "m5"]);
    }

    #[test]
    fn long_messages_are_cut_on_a_char_boundary() {
        let l = log();
        l.push_at(T0, "info", "main", &"x".repeat(5000));
        l.push_at(T0, "info", "main", &"å".repeat(5000));
        l.push_at(T0, "info", "main", &"ab".repeat(100));
        let m = msgs(&q(&l, ""));
        assert_eq!(m[0].chars().count(), MAX_MSG_CHARS + 1);
        assert!(m[0].ends_with('…'));
        assert_eq!(m[1], format!("{}…", "å".repeat(MAX_MSG_CHARS)));
        assert_eq!(m[2].chars().count(), 200); // short ones are untouched
                                               // Exactly at the limit: no ellipsis.
        assert_eq!(
            truncate(&"y".repeat(MAX_MSG_CHARS), MAX_MSG_CHARS),
            "y".repeat(MAX_MSG_CHARS)
        );
    }

    #[test]
    fn lines_older_than_96_hours_are_dropped() {
        let l = log();
        l.push_at(T0, "info", "main", "old");
        l.push_at(T0, "debug", "ocpp", "< old frame");
        l.push_at(T0 + 3600, "info", "main", "newer");
        // Exactly 96 h old is still kept.
        l.push_at(T0 + RETENTION_S, "info", "main", "edge");
        assert_eq!(msgs(&q(&l, "")), ["old", "newer", "edge"]);
        // One second more and the first line is out.
        l.push_at(T0 + RETENTION_S + 1, "info", "main", "later");
        assert_eq!(msgs(&q(&l, "")), ["newer", "edge", "later"]);
        // The debug ring is cleaned by the periodic prune, not only by its own pushes.
        assert_eq!(l.stats().1, 1);
        assert_eq!(q(&l, "")["oldest"], T0);
        l.prune(T0 + RETENTION_S + 1);
        assert_eq!(l.stats().1, 0);
        assert_eq!(q(&l, "")["oldest"], T0 + 3600);
        assert_eq!(q(&l, "")["cats"][1]["count"], 0);
        assert!(q(&l, "")["dropped"].as_u64().unwrap() >= 2);
        // Everything ages out when nothing new comes.
        l.prune(T0 + 3600 + RETENTION_S + RETENTION_S);
        assert!(msgs(&q(&l, "")).is_empty());
        assert!(q(&l, "")["oldest"].is_null());
    }

    #[test]
    fn byte_caps_drop_the_oldest_first() {
        let l = log();
        l.lock().cap_normal = 50_000;
        l.lock().cap_debug = 20_000;
        let big = "z".repeat(MAX_MSG_CHARS);
        for i in 0..2000 {
            l.push_at(T0, "info", "main", &format!("{i} {big}"));
            l.push_at(T0, "debug", "ocpp", &format!("< {i} {big}"));
        }
        let g = l.lock();
        assert!(g.nbytes <= 50_000 && g.nbytes > 40_000, "{}", g.nbytes);
        assert!(g.dbytes <= 20_000 && g.dbytes > 15_000, "{}", g.dbytes);
        assert!(g.dropped > 3000);
        drop(g);
        // The newest survive.
        assert!(l.recent(1)[0].message.starts_with("1999 "));
        // The category counters follow the evictions.
        let held = l.stats().0 + l.stats().1;
        let counted: u64 = q(&l, "")["cats"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["count"].as_u64().unwrap())
            .sum();
        assert_eq!(counted as usize, held);
    }

    #[test]
    fn default_caps_hold_at_realistic_size() {
        let l = log();
        let big = "z".repeat(MAX_MSG_CHARS);
        for i in 0..30_000 {
            l.push_at(T0, "info", "main", &format!("{i} {big}"));
            l.push_at(T0, "debug", "ocpp", &format!("< {i} {big}"));
        }
        let g = l.lock();
        assert!(g.nbytes <= MAX_NORMAL_BYTES, "{}", g.nbytes);
        assert!(g.dbytes <= MAX_DEBUG_BYTES, "{}", g.dbytes);
        assert!(g.dropped > 0);
    }

    #[test]
    fn debug_never_evicts_a_warning() {
        let l = log();
        l.push_at(T0, "warn", "main", "early warning");
        l.push_at(T0, "error", "main", "early error");
        for i in 0..100_000 {
            l.push_at(
                T0 + 1,
                "debug",
                "ocpp",
                &format!("> {i} Heartbeat {{}} {}", "x".repeat(150)),
            );
        }
        assert_eq!(msgs(&q(&l, "level=warn")), ["early warning", "early error"]);
        assert!(l.stats().1 > 0 && l.lock().dropped > 0);
    }

    #[test]
    fn repeats_are_coalesced() {
        let l = log();
        l.push_at(T0, "info", "can", "seat 2-3 stuck");
        l.push_at(T0 + 10, "info", "can", "seat 2-3 stuck");
        l.push_at(T0 + 20, "info", "can", "seat 2-3 stuck");
        let v = q(&l, "");
        let e = v["entries"].as_array().unwrap();
        assert_eq!(e.len(), 1);
        assert_eq!(e[0]["n"], 3);
        assert_eq!(e[0]["t"], T0 + 20); // the last repeat
        assert_eq!(e[0]["seq"], 3); // it moved to the end: a poller sees the new count
        assert_eq!(v["cats"][2]["count"], 1);
        assert_eq!(msgs(&q(&l, "after=1")).len(), 1);
        // Another message, another level or another source breaks the run.
        l.push_at(T0 + 30, "info", "can", "other");
        l.push_at(T0 + 31, "info", "can", "seat 2-3 stuck");
        l.push_at(T0 + 32, "warn", "can", "seat 2-3 stuck");
        l.push_at(T0 + 33, "warn", "mcu", "seat 2-3 stuck");
        assert_eq!(msgs(&q(&l, "")).len(), 5);
        // The debug ring has its own run: an interleaved normal line does not break it.
        l.push_at(T0, "debug", "ocpp", "< 1 Heartbeat {}");
        l.push_at(T0, "info", "main", "between");
        l.push_at(T0, "debug", "ocpp", "< 1 Heartbeat {}");
        let d = q(&l, "level=debug&cat=ocpp");
        assert_eq!(d["entries"].as_array().unwrap().len(), 1);
        assert_eq!(d["entries"][0]["n"], 2);
        // /api/v1/events carries n only when it is more than one.
        let r = serde_json::to_value(l.recent(200)).unwrap();
        assert_eq!(r[0]["n"], 3);
        assert!(r[1].get("n").is_none());
    }

    #[test]
    fn recent_is_the_last_200_without_debug() {
        let l = log();
        for i in 0..300 {
            l.push_at(T0, "info", "main", &format!("m{i}"));
            l.push_at(T0, "debug", "ocpp", "< 1 X {}");
        }
        let r = l.recent(RECENT);
        assert_eq!(r.len(), 200);
        assert_eq!(r[0].message, "m100");
        assert_eq!(r[199].message, "m299");
        assert!(r.iter().all(|e| e.level != "debug"));
        let j = serde_json::to_value(&r[0]).unwrap();
        for k in ["time", "level", "source", "message", "seq", "cat"] {
            assert!(j.get(k).is_some(), "{k}");
        }
    }

    #[test]
    fn id_tags_are_masked() {
        let s = r#"< 5 StartTransaction {"connectorId":1,"idTag":"ABCDEF123456","meterStart":0}"#;
        let r = redact(s);
        assert!(r.contains(r#""idTag":"AB***""#), "{r}");
        assert!(!r.contains("ABCDEF"));
        let s = r#"{"idTagInfo":{"status":"Accepted","parentIdTag":"PARENT99"},"idTag" : "zz"}"#;
        let r = redact(s);
        assert!(!r.contains("PARENT99"), "{r}");
        assert!(r.contains(r#""parentIdTag":"PA***""#), "{r}");
        assert!(r.contains(r#""status":"Accepted""#), "{r}");
        assert!(r.contains(r#""idTag" : "***""#), "{r}"); // a short tag is hidden whole
                                                          // A clipped payload ends inside the value.
        let r = redact(r#"{"idTag":"SECRET12345..."#);
        assert!(!r.contains("CRET"), "{r}");
        // Escaped quote inside the value does not end it early.
        let r = redact(r#"{"idTag":"AB\"CD","x":1}"#);
        assert!(!r.contains("CD"), "{r}");
        assert!(r.ends_with(r#","x":1}"#), "{r}");
        // Nothing to hide: text is unchanged.
        assert_eq!(
            redact("charge point connected from 10.0.0.5"),
            "charge point connected from 10.0.0.5"
        );
    }

    #[test]
    fn numeric_and_short_id_tags_are_masked() {
        let r = redact(r#"{"idTag":123456789,"meterStart":0}"#);
        assert!(!r.contains("123456"), "{r}");
        assert_eq!(r, r#"{"idTag":12***,"meterStart":0}"#);
        assert_eq!(redact(r#"{"idTag": -42}"#), r#"{"idTag": ***}"#);
        assert_eq!(redact(r#"{"idTag":7}"#), r#"{"idTag":***}"#);
        assert_eq!(redact(r#"{"idTag":"X"}"#), r#"{"idTag":"***"}"#);
        assert_eq!(redact(r#"{"idTag":"ABC"}"#), r#"{"idTag":"***"}"#);
        assert_eq!(redact(r#"{"idTag":"ABCD"}"#), r#"{"idTag":"AB***"}"#);
        assert_eq!(redact(r#"{"parentIdTag":"é"}"#), r#"{"parentIdTag":"***"}"#);
        // An empty value stays empty; an object value is scanned on.
        assert_eq!(redact(r#"{"idTag":""}"#), r#"{"idTag":""}"#);
        assert_eq!(
            redact(r#"{"idTagInfo":{"status":"Accepted"}}"#),
            r#"{"idTagInfo":{"status":"Accepted"}}"#
        );
        assert_eq!(redact("password=ab"), "password=***");
    }

    #[test]
    fn cursors_that_overflow_u64_mean_the_maximum() {
        let l = log();
        for i in 1..=5 {
            l.push_at(T0, "info", "main", &format!("m{i}"));
        }
        let huge = "9999999999999999999999";
        assert!(msgs(&q(&l, &format!("after={huge}"))).is_empty());
        assert_eq!(msgs(&q(&l, &format!("before={huge}"))).len(), 5);
        assert_eq!(
            Filter::from_query(&format!("limit={huge}")).limit,
            MAX_LIMIT
        );
        assert_eq!(
            Filter::from_query("after=18446744073709551615").after,
            Some(u64::MAX)
        );
        // Not a number at all: as if it was not given.
        assert_eq!(Filter::from_query("after=abc").after, None);
        assert_eq!(Filter::from_query("before=-1").before, None);
        assert_eq!(Filter::from_query("after=").after, None);
        assert_eq!(msgs(&q(&l, "after=abc")).len(), 5);
    }

    #[test]
    fn debug_frames_cannot_push_warnings_out_of_the_flush_queue() {
        let dir = Tmp::new("prio");
        let l = persisted(&dir.0, T0);
        for i in 0..3000 {
            l.push_at(T0 + 1, "warn", "control", &format!("warning number {i}"));
        }
        for i in 0..150_000 {
            l.push_at(T0 + 2, "debug", "ocpp", &format!("< {i} Heartbeat {{}}"));
        }
        assert!(l.flush_at(T0 + FLUSH_EVERY));
        let text = dir.text(&day_of(T0));
        for i in 0..3000 {
            assert!(
                text.contains(&format!("\"warning number {i}\"")),
                "warning {i} was lost"
            );
        }
        // The frames are written too, newest PENDING_MAX of them, in logging order.
        let frames = text
            .lines()
            .filter(|l| l.contains("\"lvl\":\"debug\""))
            .count();
        assert_eq!(frames, PENDING_MAX);
        let seqs: Vec<u64> = text
            .lines()
            .map(|l| {
                serde_json::from_str::<Value>(l).unwrap()["seq"]
                    .as_u64()
                    .unwrap()
            })
            .collect();
        assert!(seqs.windows(2).all(|w| w[0] < w[1]), "file is in seq order");
    }

    #[test]
    fn a_failed_flush_keeps_both_queues_apart() {
        let dir = Tmp::new("prio-dead");
        let blocker = dir.0.join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        let l = persisted(&blocker.join("sub"), T0);
        l.push_at(T0, "warn", "control", "keep me");
        l.push_at(T0, "debug", "ocpp", "< 1 Heartbeat {}");
        assert!(!l.flush_at(T0 + FLUSH_EVERY));
        {
            let g = l.lock();
            let p = g.persist.as_ref().unwrap();
            assert_eq!((p.pending.len(), p.pending_dbg.len()), (1, 1));
        }
        std::fs::remove_file(&blocker).unwrap();
        assert!(l.flush_at(T0 + 2 * FLUSH_EVERY));
        let written =
            std::fs::read_to_string(blocker.join("sub").join(segment_name(&day_of(T0)))).unwrap();
        assert_eq!(written.lines().count(), 2);
    }

    #[test]
    fn passwords_and_authorization_are_masked() {
        assert_eq!(redact("password=hunter2 next"), "password=hu*** next");
        assert_eq!(
            redact(r#"{"password":"hunter2"}"#),
            r#"{"password":"hu***"}"#
        );
        assert_eq!(
            redact("Authorization: Basic dXNlcjpwdw=="),
            "Authorization: Basic dX***"
        );
        assert_eq!(
            redact("authorization: Bearer abcdef"),
            "authorization: Bearer ab***"
        );
        // The bare word is not a secret.
        assert_eq!(
            redact("the OCPP password is not set"),
            "the OCPP password is not set"
        );
    }

    #[test]
    fn redaction_applies_when_storing() {
        let l = log();
        l.push_at(T0, "info", "ev", r#"x {"idTag":"CARD0001"}"#);
        let m = msgs(&q(&l, ""));
        assert_eq!(m[0], r#"x {"idTag":"CA***"}"#);
        assert!(!serde_json::to_string(&l.recent(5))
            .unwrap()
            .contains("CARD0001"));
    }

    #[test]
    fn day_names_sort_like_dates() {
        assert_eq!(day_of(0), "19700101");
        assert_eq!(day_of(86_399), "19700101");
        assert_eq!(day_of(86_400), "19700102");
        assert_eq!(segment_day("events-20261223.jsonl"), Some("20261223"));
        assert_eq!(segment_day("events-2026123.jsonl"), None);
        assert_eq!(segment_day("events-20261223.jsonl.tmp"), None);
        assert_eq!(segment_day("other.txt"), None);
    }

    #[test]
    fn flush_now_writes_what_is_not_due_yet() {
        let t = Tmp::new("now");
        let now = now_unix();
        let l = persisted(&t.0, now);
        l.push("info", "main", "last words");
        assert!(!l.flush_at(now + 1), "not due");
        assert!(l.flush_now());
        assert!(t.text(&day_of(now_unix())).contains("last words"));
        assert!(!l.flush_now(), "nothing left");
    }

    #[test]
    fn flush_waits_for_the_timer_and_only_writes_what_is_pending() {
        let dir = Tmp::new("throttle");
        let l = persisted(&dir.0, T0);
        let day = day_of(T0);
        assert!(!l.flush_at(T0 + 5000), "nothing pending, nothing written");
        assert!(!dir.file(&day).exists());
        l.push_at(T0 + 1, "info", "main", "a");
        assert!(!l.flush_at(T0 + 2));
        assert!(!l.flush_at(T0 + FLUSH_EVERY - 1));
        assert!(!dir.file(&day).exists());
        assert!(l.flush_at(T0 + FLUSH_EVERY));
        assert_eq!(dir.text(&day).lines().count(), 1);
        // Nothing new: no write, however long we wait.
        assert!(!l.flush_at(T0 + FLUSH_EVERY + 1));
        assert!(!l.flush_at(T0 + 10 * FLUSH_EVERY));
        assert_eq!(dir.text(&day).lines().count(), 1);
        // A new line waits a full period from the last write.
        l.push_at(T0 + FLUSH_EVERY + 100, "info", "main", "b");
        assert!(!l.flush_at(T0 + 2 * FLUSH_EVERY - 1));
        assert!(l.flush_at(T0 + 2 * FLUSH_EVERY));
        assert_eq!(dir.text(&day).lines().count(), 2);
        // The old lines were not rewritten: the first line is still byte-identical.
        assert!(dir
            .text(&day)
            .starts_with(r#"{"lvl":"info","msg":"a","seq":1,"src":"main","t":"#));
    }

    #[test]
    fn a_critical_line_flushes_at_once_but_not_more_than_once_a_minute() {
        let dir = Tmp::new("critical");
        let l = persisted(&dir.0, T0);
        let day = day_of(T0);
        let lines = || dir.text(&day).lines().count();
        // An error flushes everything pending right away.
        l.push_at(T0 + 5, "info", "main", "before");
        l.push_at(T0 + 5, "error", "control", "e1");
        assert!(l.flush_at(T0 + 5));
        assert_eq!(lines(), 2);
        // The next one, 10 s later, waits until 60 s after that flush.
        l.push_at(T0 + 15, "error", "control", "e2");
        assert!(!l.flush_at(T0 + 15));
        assert!(!l.flush_at(T0 + 64));
        assert!(l.flush_at(T0 + 65));
        assert_eq!(lines(), 3);
        // A burst of errors every second: one write per minute.
        let mut writes = 0;
        for s in 0..=120 {
            let now = T0 + 100 + s;
            for k in 0..10 {
                l.push_at(now, "error", "control", &format!("burst {s} {k}"));
            }
            if l.flush_at(now) {
                writes += 1;
            }
        }
        // The last critical flush was at +65, so the next are due at +125 and +185.
        assert_eq!(writes, 2);
    }

    #[test]
    fn what_counts_as_critical() {
        let dir = Tmp::new("which");
        let l = persisted(&dir.0, T0);
        let due = |l: &EventLog, at: u64| l.flush_at(at);
        l.push_at(T0 + 100, "info", "main", "plain");
        l.push_at(T0 + 100, "warn", "control", "just a warning");
        l.push_at(T0 + 100, "info", "auth", "login ok");
        l.push_at(T0 + 100, "debug", "ocpp", "< 1 X {}");
        assert!(
            !due(&l, T0 + 101),
            "info, warn (not security) and debug wait for the timer"
        );
        l.push_at(
            T0 + 102,
            "info",
            "control",
            "writes blocked: STOP_ZERO engaged",
        );
        assert!(due(&l, T0 + 102));
        l.push_at(T0 + 200, "warn", "auth", "login failed");
        assert!(due(&l, T0 + 200));
        l.push_at(T0 + 300, "error", "web", "boom");
        assert!(due(&l, T0 + 300));
        l.push_at(T0 + 400, "info", "main", "x");
        assert!(
            !due(&l, T0 + 401),
            "a non-critical line alone waits for the 15 minute timer"
        );
        assert!(due(&l, T0 + 300 + FLUSH_EVERY));
    }

    #[test]
    fn a_critical_line_wakes_the_writer() {
        let dir = Tmp::new("wake");
        let l = Arc::new(persisted(&dir.0, T0));
        let l2 = Arc::clone(&l);
        let waiter = std::thread::spawn(move || {
            let g = l2.wake.0.lock().unwrap();
            let (_g, r) = l2.wake.1.wait_timeout(g, Duration::from_secs(10)).unwrap();
            !r.timed_out()
        });
        // Keep pushing until the waiter is in (it may not have started waiting yet).
        for _ in 0..200 {
            if waiter.is_finished() {
                break;
            }
            l.push_at(T0, "error", "main", "wake up");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(waiter.join().unwrap(), "the writer thread was not woken");
    }

    #[test]
    fn round_trip_through_the_day_files() {
        let dir = Tmp::new("roundtrip");
        let a = persisted(&dir.0, T0);
        a.push_at(T0 + 1, "info", "control", "mode set");
        a.push_at(T0 + 2, "warn", "auth", "login failed");
        a.push_at(T0 + 3, "debug", "ocpp", "< 7 Heartbeat {}");
        for t in 4..7 {
            a.push_at(T0 + t, "info", "can", "seat stuck");
        }
        a.push_at(T0 + 8, "error", "main", "boom");
        // A run that spans two flushes is written as two delta lines.
        assert!(a.flush_at(T0 + 900));
        a.push_at(T0 + 1000, "error", "main", "boom");
        a.push_at(T0 + 1001, "error", "main", "boom");
        assert!(a.flush_at(T0 + 2000));
        let before = all(&a);
        assert_eq!(before.last().unwrap()["n"], 3);

        let b = persisted(&dir.0, T0 + 2100);
        assert_eq!(b.load_from_disk(T0 + 2100), 6); // six lines on disk
        let mut after = all(&b);
        for e in &mut after {
            assert_eq!(e["old"], true);
            e.as_object_mut().unwrap().remove("old");
        }
        assert_eq!(before, after);
        let (va, vb) = (q(&a, ""), q(&b, ""));
        assert_eq!(va["seq"], vb["seq"]);
        assert_eq!(va["cats"], vb["cats"]);
        // The sequence goes on after the highest loaded one, and new lines are not "old".
        b.push_at(T0 + 2200, "info", "main", "after restart");
        let last = q(&b, "limit=1");
        assert_eq!(
            last["entries"][0]["seq"].as_u64().unwrap(),
            va["seq"].as_u64().unwrap() + 1
        );
        assert!(last["entries"][0].get("old").is_none());
        // The category is derived again, not read from the file.
        assert!(!dir.text(&day_of(T0)).contains("\"cat\""));
        assert_eq!(after[1]["cat"], "security");
    }

    #[test]
    fn lines_logged_during_the_load_follow_the_loaded_ones() {
        let dir = Tmp::new("liveload");
        let a = persisted(&dir.0, T0);
        for i in 0..5 {
            a.push_at(T0 + i, "info", "main", &format!("old{i}"));
        }
        assert!(a.flush_at(T0 + 900));
        let b = persisted(&dir.0, T0 + 1000);
        b.push_at(T0 + 1000, "info", "main", "live1");
        b.push_at(T0 + 1001, "debug", "ocpp", "< live frame");
        b.push_at(T0 + 1002, "info", "main", "live2");
        assert_eq!(b.load_from_disk(T0 + 1002), 5);
        let m = q(&b, "level=debug");
        assert_eq!(
            msgs(&m),
            [
                "old0",
                "old1",
                "old2",
                "old3",
                "old4",
                "live1",
                "< live frame",
                "live2"
            ]
        );
        let seqs: Vec<u64> = m["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["seq"].as_u64().unwrap())
            .collect();
        assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
        assert_eq!(seqs[5..], [6, 7, 8]);
        // What was pending during the load is written with the renumbered seq, no clash on reload.
        assert!(b.flush_at(T0 + 2000));
        let c = persisted(&dir.0, T0 + 2100);
        assert_eq!(c.load_from_disk(T0 + 2100), 5 + 3);
        assert_eq!(msgs(&q(&c, "level=debug")), msgs(&m));
    }

    #[test]
    fn a_cut_off_last_line_is_skipped_and_does_not_poison_the_next_write() {
        let dir = Tmp::new("torn");
        let day = day_of(T0);
        let good1 = r#"{"seq":1,"t":1800000001,"lvl":"info","src":"main","msg":"one"}"#;
        let good2 = r#"{"seq":2,"t":1800000002,"lvl":"warn","src":"auth","msg":"two","n":4}"#;
        let torn = r#"{"seq":3,"t":1800000003,"lvl":"info","src":"main","ms"#;
        std::fs::write(
            dir.file(&day),
            format!("{good1}\nnot json at all\n{good2}\n{torn}"),
        )
        .unwrap();
        let l = persisted(&dir.0, T0 + 10);
        assert_eq!(l.load_from_disk(T0 + 10), 2);
        let m = q(&l, "");
        assert_eq!(msgs(&m), ["one", "two"]);
        assert_eq!(m["entries"][1]["n"], 4);
        // The next flush starts on a fresh line, so the new line survives the next load.
        l.push_at(T0 + 20, "info", "main", "three");
        assert!(l.flush_at(T0 + 10 + FLUSH_EVERY));
        let l2 = persisted(&dir.0, T0 + 2000);
        assert_eq!(l2.load_from_disk(T0 + 2000), 3);
        assert_eq!(msgs(&q(&l2, "")), ["one", "two", "three"]);
        assert_eq!(
            q(&l2, "")["entries"][2]["seq"],
            3,
            "seq continues after the highest loaded one"
        );
    }

    #[test]
    fn old_segments_are_deleted_at_a_flush_and_not_loaded() {
        let dir = Tmp::new("prune");
        let now = T0 + 10 * 86_400;
        let edge_day = day_of(now - RETENTION_S);
        let older = day_of(now - RETENTION_S - 86_400);
        let oldest = day_of(now - 8 * 86_400);
        let line = |t: u64, m: &str| {
            format!("{{\"seq\":{t},\"t\":{t},\"lvl\":\"info\",\"src\":\"main\",\"msg\":\"{m}\"}}\n")
        };
        std::fs::write(dir.file(&oldest), line(now - 8 * 86_400, "very old")).unwrap();
        std::fs::write(dir.file(&older), line(now - RETENTION_S - 86_400, "older")).unwrap();
        // The edge day is kept as a file, but only its lines inside the window load.
        std::fs::write(
            dir.file(&edge_day),
            format!(
                "{}{}",
                line(now - RETENTION_S - 5, "just too old"),
                line(now - RETENTION_S + 5, "just in")
            ),
        )
        .unwrap();
        std::fs::write(dir.0.join("notes.txt"), "keep").unwrap();
        let l = persisted(&dir.0, now);
        assert_eq!(l.load_from_disk(now), 1);
        assert_eq!(msgs(&q(&l, "")), ["just in"]);
        l.push_at(now, "info", "main", "fresh");
        assert!(l.flush_at(now + FLUSH_EVERY));
        assert!(!dir.file(&oldest).exists());
        assert!(!dir.file(&older).exists());
        assert!(dir.file(&edge_day).exists());
        assert!(dir.file(&day_of(now)).exists());
        assert!(dir.0.join("notes.txt").exists());
    }

    #[test]
    fn only_the_redacted_text_reaches_the_disk() {
        let dir = Tmp::new("redacted");
        let l = persisted(&dir.0, T0);
        l.push_at(
            T0,
            "info",
            "ev",
            r#"< 5 StartTransaction {"idTag":"CARD0001","parentIdTag":"PARENT77"}"#,
        );
        l.push_at(T0, "info", "main", "login with password=hunter2");
        l.push_at(T0, "info", "main", &"y".repeat(3000));
        assert!(l.flush_at(T0 + FLUSH_EVERY));
        let text = dir.text(&day_of(T0));
        for secret in ["CARD0001", "PARENT77", "hunter2"] {
            assert!(!text.contains(secret), "{secret} reached the disk");
        }
        assert!(text.contains("CA***") && text.contains("hu***"));
        // The long line is stored cut (400 chars + ellipsis), not whole.
        assert!(text.len() < 1500, "{}", text.len());
        assert!(text.contains('…'));
    }

    #[test]
    fn a_dead_disk_keeps_the_lines_for_the_next_try() {
        let dir = Tmp::new("dead");
        // The "directory" is a file: create_dir_all fails.
        let blocker = dir.0.join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        let l = persisted(&blocker.join("sub"), T0);
        l.push_at(T0, "error", "main", "keep me");
        assert!(!l.flush_at(T0 + 100));
        assert_eq!(l.lock().persist.as_ref().unwrap().pending.len(), 1);
        std::fs::remove_file(&blocker).unwrap();
        assert!(
            l.flush_at(T0 + 200),
            "the critical flag survived the failure; 60 s gap is over"
        );
        assert!(l.lock().persist.as_ref().unwrap().is_empty());
    }

    // The sink is process-wide: one test owns it (per thread under test).
    #[test]
    fn capture_sorts_the_ocpp_lines() {
        let l = EventLog::new();
        uninstall();
        capture("ocpp: < 1 BootNotification {}"); // no sink: nothing, no panic
        install(Arc::clone(&l));
        capture("ocpp: < 1 BootNotification {\"x\":1}");
        capture("ocpp: > 2 SetChargingProfile {}");
        capture("ocpp: charge point rejected SetChargingProfile (call 2): NotSupported");
        capture("ocpp: charge point answered Heartbeat");
        capture("ocpp: cannot poll the socket; closing");
        capture("ev: restarting a stalled session (try 1)");
        capture("ocpp: < 9 StartTransaction {\"idTag\":\"CARD0001\"}");
        let all = l.query(&Filter::from_query("level=debug"));
        let e = all["entries"].as_array().unwrap();
        assert_eq!(e.len(), 7);
        assert_eq!(
            (e[0]["lvl"].as_str(), e[0]["cat"].as_str()),
            (Some("debug"), Some("ocpp"))
        );
        assert_eq!(e[0]["msg"], "< 1 BootNotification {\"x\":1}"); // prefix stripped
        assert_eq!(e[0]["src"], "ocpp");
        assert_eq!(e[1]["lvl"], "debug");
        assert_eq!(e[2]["lvl"], "warn");
        assert_eq!(e[3]["lvl"], "info");
        assert_eq!(e[4]["lvl"], "warn");
        assert_eq!(
            (e[5]["cat"].as_str(), e[5]["src"].as_str()),
            (Some("ev"), Some("ev"))
        );
        assert_eq!(e[5]["msg"], "restarting a stalled session (try 1)");
        assert_eq!(e[6]["msg"], "< 9 StartTransaction {\"idTag\":\"CA***\"}");
        // The default view has no frames.
        assert_eq!(
            l.query(&Filter::from_query(""))["entries"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        uninstall();
        capture("ocpp: charge point rejected again");
        assert_eq!(l.stats().0 + l.stats().1, 7);
    }

    /// Lines shaped like the real ones, so the byte numbers mean something.
    fn sample_normal(i: u64) -> String {
        match i % 6 {
            0 => format!("battery SoC {}% power {} W, limit {} W, mode {}", 20 + i % 70, 500 + i % 2900, 3000, ["charge", "idle", "discharge"][(i % 3) as usize]),
            1 => format!("price slot {:02}:00 {}.{:02} SEK/kWh, plan: charge {} kWh", i % 24, i % 3, i % 100, i % 9),
            2 => format!("mqtt: published {} topics in {} ms to 192.168.1.{}:1883", 20 + i % 30, 40 + i % 300, i % 250),
            3 => format!("can: seat 2-{} reporting again after {} s without a frame", i % 4, 30 + i % 600),
            4 => format!("meter: grid {} W, total import {}.{:03} kWh, export {}.{:03} kWh", i % 9000, i % 5000, i % 1000, i % 700, i % 1000),
            _ => format!("control: set discharge limit {} W (was {} W) after the safety clamp of the fuse guard", i % 3000, (i + 7) % 3000),
        }
    }

    fn sample_debug(i: u64) -> String {
        match i % 3 {
            0 => format!("< {i} MeterValues kWh={}.{:03} P={}.{}kW I={}.{}/{}.{}/{}.{}A offered=16A", i % 900, i % 1000, i % 11, i % 10, 10 + i % 6, i % 10, 10 + i % 6, i % 10, 10 + i % 6, i % 10),
            1 => format!("> {i} SetChargingProfile {{\"connectorId\":1,\"csChargingProfiles\":{{\"chargingProfileId\":1,\"stackLevel\":1,\"chargingProfilePurpose\":\"TxProfile\",\"chargingProfileKind\":\"Absolute\",\"chargingSchedule\":{{\"chargingRateUnit\":\"A\",\"chargingSchedulePeriod\":[{{\"startPeriod\":0,\"limit\":{}.0}}]}}}}}}", 6 + i % 11),
            _ => format!("< {i} StatusNotification {{\"connectorId\":1,\"errorCode\":\"NoError\",\"status\":\"Charging\",\"timestamp\":\"2026-12-23T10:{:02}:{:02}Z\"}}", i % 60, i % 60),
        }
    }

    /// Prints what an entry really costs; run with `-- --nocapture eventlog::tests::measure` to see it.
    #[test]
    fn measured_memory_per_entry() {
        const N: u64 = 30_000;
        for (name, debug) in [("normal", false), ("debug", true)] {
            let before = counting::live();
            let l = log();
            let mut text = 0usize;
            for i in 0..N {
                let (lvl, src, m) = if debug {
                    ("debug", "ocpp", sample_debug(i))
                } else {
                    (
                        ["info", "info", "info", "warn"][(i % 4) as usize],
                        ["control", "prices", "mqtt", "can", "meter", "control"][(i % 6) as usize],
                        sample_normal(i),
                    )
                };
                text += truncate(&m, MAX_MSG_CHARS).len();
                l.push_at(T0 + i / 4, lvl, src, &m);
            }
            let used = (counting::live() - before) as usize;
            let (held_n, held_d, est, dropped) = l.stats();
            let held = held_n + held_d;
            // The 10 MB debug cap can be reached before N lines: that is the cap working.
            assert_eq!(held as u64 + dropped, N);
            if !debug {
                assert_eq!(dropped, 0);
            }
            let per = used as f64 / held as f64;
            let est_per = est as f64 / held as f64;
            println!(
                "eventlog {name}: {held} entries held ({dropped} over the cap), avg text {:.0} B, measured {per:.0} B/entry (requested sizes, VecDeque slack included), cap estimate {est_per:.0} B/entry",
                text as f64 / held as f64
            );
            // The estimate that the byte caps use must not be lower than the real cost.
            assert!(per <= est_per * 1.5, "{per} vs {est_per}");
            drop(l);
        }
    }
}
