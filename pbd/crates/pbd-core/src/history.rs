//! The rolling sample log kept in `/var/lib/pbd/`, and what it teaches about
//! the previous session.
//!
//! One record per line, comma-separated, so a torn write loses at most one
//! line:
//!
//! ```text
//! B,<unix>                          session start
//! S,<unix>,<pct>,<volts>,<watts>,<ac>  sample (empty field = unknown)
//! Z,<unix>                          going to sleep
//! W,<unix>                          woke up
//! C,<unix>                          clean shutdown
//! ```

use crate::faults::Learned;
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    pub t: i64,
    pub pct: Option<f64>,
    pub voltage_v: Option<f64>,
    pub power_w: Option<f64>,
    pub on_ac: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Record {
    Boot(i64),
    Sample(Sample),
    Sleep(i64),
    Wake(i64),
    Clean(i64),
}

impl Record {
    pub fn time(&self) -> i64 {
        match *self {
            Record::Boot(t) | Record::Sleep(t) | Record::Wake(t) | Record::Clean(t) => t,
            Record::Sample(s) => s.t,
        }
    }

    pub fn encode(&self) -> String {
        fn opt(v: Option<f64>, digits: usize) -> String {
            v.map(|v| format!("{v:.digits$}")).unwrap_or_default()
        }
        match *self {
            Record::Boot(t) => format!("B,{t}"),
            Record::Sleep(t) => format!("Z,{t}"),
            Record::Wake(t) => format!("W,{t}"),
            Record::Clean(t) => format!("C,{t}"),
            Record::Sample(s) => format!(
                "S,{},{},{},{},{}",
                s.t,
                opt(s.pct, 1),
                opt(s.voltage_v, 3),
                opt(s.power_w, 2),
                u8::from(s.on_ac)
            ),
        }
    }

    pub fn decode(line: &str) -> Option<Record> {
        let mut f = line.trim().split(',');
        let tag = f.next()?;
        let t: i64 = f.next()?.parse().ok()?;
        let opt = |s: Option<&str>| -> Option<Option<f64>> {
            let s = s?;
            if s.is_empty() { Some(None) } else { s.parse().ok().map(Some) }
        };
        Some(match tag {
            "B" => Record::Boot(t),
            "Z" => Record::Sleep(t),
            "W" => Record::Wake(t),
            "C" => Record::Clean(t),
            "S" => {
                let pct = opt(f.next())?;
                let voltage_v = opt(f.next())?;
                let power_w = opt(f.next())?;
                let on_ac = match f.next()? {
                    "1" => true,
                    "0" => false,
                    _ => return None,
                };
                Record::Sample(Sample { t, pct, voltage_v, power_w, on_ac })
            }
            _ => return None,
        })
    }
}

/// Parse a whole log, skipping damaged lines.
pub fn parse_log(text: &str) -> Vec<Record> {
    text.lines().filter_map(Record::decode).collect()
}

/// The in-memory log: bounded by age, with a count of records not yet on disk.
#[derive(Debug, Clone)]
pub struct History {
    records: VecDeque<Record>,
    max_age_s: i64,
    unflushed: usize,
}

impl History {
    pub fn new(max_age_s: i64, loaded: Vec<Record>) -> Self {
        let mut h = Self { records: loaded.into(), max_age_s, unflushed: 0 };
        if let Some(last) = h.records.back().map(Record::time) {
            h.prune(last);
        }
        h
    }

    pub fn set_max_age(&mut self, max_age_s: i64) {
        self.max_age_s = max_age_s;
    }

    pub fn push(&mut self, r: Record) {
        let now = r.time();
        self.records.push_back(r);
        self.unflushed += 1;
        self.prune(now);
    }

    fn prune(&mut self, now: i64) {
        while self.records.front().is_some_and(|r| r.time() < now - self.max_age_s) {
            self.records.pop_front();
        }
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn records(&self) -> impl DoubleEndedIterator<Item = &Record> {
        self.records.iter()
    }

    /// The newest `limit` samples, oldest first.
    pub fn recent_samples(&self, limit: usize) -> Vec<Sample> {
        let mut v: Vec<Sample> = self
            .records
            .iter()
            .rev()
            .filter_map(|r| match r {
                Record::Sample(s) => Some(*s),
                _ => None,
            })
            .take(limit)
            .collect();
        v.reverse();
        v
    }

    pub fn unflushed(&self) -> usize {
        self.unflushed
    }

    /// Records not yet written, as lines to append. Marks them written.
    pub fn take_unflushed(&mut self) -> Vec<String> {
        let n = self.unflushed.min(self.records.len());
        self.unflushed = 0;
        self.records.iter().skip(self.records.len() - n).map(Record::encode).collect()
    }

    /// The whole log as file contents (for compaction).
    pub fn encode_all(&self) -> String {
        let mut s = String::new();
        for r in &self.records {
            s.push_str(&r.encode());
            s.push('\n');
        }
        s
    }
}

/// How the previous session ended.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LastSession {
    /// No previous session in the log.
    Unknown,
    Clean,
    /// Ended asleep (the battery may have drained in suspend; not learned).
    Asleep,
    /// Ended abruptly on AC (crash or power cut; nothing to learn).
    AbruptOnAc,
    /// Ended abruptly on battery: this is where the battery really dies.
    AbruptOnBattery(Sample),
}

/// Look at the log as loaded at start-up (before this session's `Boot`).
pub fn analyze_last_session(records: &[Record]) -> LastSession {
    match records.last() {
        None => LastSession::Unknown,
        Some(Record::Clean(_)) => LastSession::Clean,
        Some(Record::Sleep(_)) => LastSession::Asleep,
        // A session that died before recording any sample teaches nothing.
        Some(Record::Boot(_)) | Some(Record::Wake(_)) => LastSession::Unknown,
        Some(Record::Sample(s)) if s.on_ac => LastSession::AbruptOnAc,
        Some(Record::Sample(s)) => LastSession::AbruptOnBattery(*s),
    }
}

/// Turn an abrupt death on battery into a learned cutoff, unless the % was so
/// high that it was surely a crash, not the battery.
pub fn learn_from(last: LastSession, max_learned_cutoff_pct: f64) -> Option<Learned> {
    match last {
        LastSession::AbruptOnBattery(s) => {
            let pct = s.pct?;
            (pct <= max_learned_cutoff_pct).then_some(Learned {
                cutoff_pct: Some(pct),
                voltage_floor_v: s.voltage_v,
                learned_at: Some(s.t),
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(t: i64, pct: f64, v: f64, ac: bool) -> Record {
        Record::Sample(Sample { t, pct: Some(pct), voltage_v: Some(v), power_w: Some(9.5), on_ac: ac })
    }

    #[test]
    fn codec_round_trip() {
        let recs = [
            Record::Boot(100),
            sample(120, 55.0, 11.42, false),
            Record::Sample(Sample { t: 140, pct: None, voltage_v: None, power_w: None, on_ac: true }),
            Record::Sleep(150),
            Record::Wake(900),
            Record::Clean(1000),
        ];
        for r in recs {
            assert_eq!(Record::decode(&r.encode()), Some(r), "{}", r.encode());
        }
        assert_eq!(sample(1, 20.0, 10.9, false).encode(), "S,1,20.0,10.900,9.50,0");
    }

    #[test]
    fn damaged_lines_are_skipped() {
        let log = "B,1\nS,2,50.0,11.0,9.0,0\nS,3,5\ngarbage\nS,4,49.0,11.0,9.0,1\nX,5\n";
        let r = parse_log(log);
        assert_eq!(r.len(), 3);
    }

    #[test]
    fn bounded_by_age() {
        let mut h = History::new(3600, vec![]);
        for k in 0..200 {
            h.push(sample(k * 60, 50.0, 11.0, false));
        }
        // only the last hour (61 samples: 0..=60 minutes back) remain
        assert_eq!(h.len(), 61);
        let loaded = parse_log(&h.encode_all());
        let h2 = History::new(1800, loaded);
        assert_eq!(h2.len(), 31);
    }

    #[test]
    fn unflushed_batches() {
        let mut h = History::new(86400, vec![Record::Boot(0)]);
        assert_eq!(h.unflushed(), 0, "loaded records are already on disk");
        h.push(sample(10, 50.0, 11.0, false));
        h.push(sample(30, 49.0, 11.0, false));
        assert_eq!(h.unflushed(), 2);
        let lines = h.take_unflushed();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("S,10,"));
        assert_eq!(h.unflushed(), 0);
        assert!(h.take_unflushed().is_empty());
    }

    #[test]
    fn recent_samples_skip_markers() {
        let mut h = History::new(86400, vec![]);
        h.push(Record::Boot(0));
        for k in 1..=5 {
            h.push(sample(k, 50.0 - k as f64, 11.0, false));
        }
        h.push(Record::Clean(9));
        let s = h.recent_samples(3);
        assert_eq!(s.iter().map(|s| s.t).collect::<Vec<_>>(), vec![3, 4, 5]);
    }

    #[test]
    fn clean_shutdown_learns_nothing() {
        let log = [Record::Boot(0), sample(10, 30.0, 11.0, false), Record::Clean(20)];
        assert_eq!(analyze_last_session(&log), LastSession::Clean);
        assert_eq!(learn_from(analyze_last_session(&log), 40.0), None);
    }

    #[test]
    fn abrupt_death_on_battery_is_learned() {
        let log = [Record::Boot(0), sample(10, 23.0, 11.1, false), sample(30, 20.0, 10.9, false)];
        let last = analyze_last_session(&log);
        assert!(matches!(last, LastSession::AbruptOnBattery(_)));
        let l = learn_from(last, 40.0).unwrap();
        assert_eq!(l.cutoff_pct, Some(20.0));
        assert_eq!(l.voltage_floor_v, Some(10.9));
        assert_eq!(l.learned_at, Some(30));
    }

    #[test]
    fn abrupt_end_on_ac_or_asleep_is_not_learned() {
        let on_ac = [Record::Boot(0), sample(10, 50.0, 12.0, true)];
        assert_eq!(analyze_last_session(&on_ac), LastSession::AbruptOnAc);
        assert_eq!(learn_from(analyze_last_session(&on_ac), 40.0), None);
        let asleep = [Record::Boot(0), sample(10, 30.0, 11.0, false), Record::Sleep(11)];
        assert_eq!(analyze_last_session(&asleep), LastSession::Asleep);
        assert_eq!(analyze_last_session(&[]), LastSession::Unknown);
        assert_eq!(analyze_last_session(&[Record::Boot(1)]), LastSession::Unknown);
    }

    #[test]
    fn crash_at_high_charge_is_not_learned() {
        let log = [Record::Boot(0), sample(10, 75.0, 11.9, false)];
        assert_eq!(learn_from(analyze_last_session(&log), 40.0), None);
    }

    #[test]
    fn resumed_session_that_then_died_is_learned() {
        let log = [
            Record::Boot(0),
            sample(10, 50.0, 11.5, false),
            Record::Sleep(20),
            Record::Wake(500),
            sample(510, 21.0, 10.95, false),
        ];
        let l = learn_from(analyze_last_session(&log), 40.0).unwrap();
        assert_eq!(l.cutoff_pct, Some(21.0));
    }
}
