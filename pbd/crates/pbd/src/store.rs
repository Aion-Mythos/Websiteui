//! `/var/lib/pbd/`: the history log and the learned cutoff.

use pbd_core::faults::Learned;
use pbd_core::history::{analyze_last_session, learn_from, parse_log, History, LastSession, Record};
use std::io::Write;
use std::path::{Path, PathBuf};

pub struct Store {
    dir: PathBuf,
    pub history: History,
    appended_since_compact: usize,
    last_flush: f64,
}

#[derive(Debug)]
pub struct Startup {
    pub last_session: LastSession,
    pub learned: Learned,
    /// Set when this start learned something new.
    pub newly_learned: Option<Learned>,
}

impl Store {
    fn history_path(&self) -> PathBuf {
        self.dir.join("history.log")
    }

    fn learned_path(dir: &Path) -> PathBuf {
        dir.join("learned.toml")
    }

    /// Load the log, learn from how the last session ended, start this one.
    pub fn open(dir: &Path, max_age_s: i64, max_learned_pct: f64, now_wall: i64) -> (Self, Startup) {
        if let Err(e) = std::fs::create_dir_all(dir) {
            tracing::warn!("state dir {}: {e}", dir.display());
        }
        let records = std::fs::read_to_string(dir.join("history.log"))
            .map(|t| parse_log(&t))
            .unwrap_or_default();
        let last_session = analyze_last_session(&records);
        let stored = std::fs::read_to_string(Self::learned_path(dir))
            .ok()
            .and_then(|t| toml::from_str::<Learned>(&t).ok())
            .unwrap_or_default();
        let newly_learned = learn_from(last_session, max_learned_pct);
        let learned = match newly_learned {
            Some(n) => stored.merge(n),
            None => stored,
        };
        let mut store = Store {
            dir: dir.to_path_buf(),
            history: History::new(max_age_s, records),
            appended_since_compact: 0,
            last_flush: 0.0,
        };
        if newly_learned.is_some() {
            store.save_learned(&learned);
        }
        store.history.push(Record::Boot(now_wall));
        store.compact();
        (store, Startup { last_session, learned, newly_learned })
    }

    pub fn save_learned(&self, l: &Learned) {
        let path = Self::learned_path(&self.dir);
        let text = toml::to_string(l).unwrap_or_default();
        if let Err(e) = write_atomic(&path, &text) {
            tracing::warn!("{}: {e}", path.display());
        }
    }

    /// Rewrite the log with only what is still within the age bound.
    pub fn compact(&mut self) {
        let _ = self.history.take_unflushed();
        let path = self.history_path();
        if let Err(e) = write_atomic(&path, &self.history.encode_all()) {
            tracing::warn!("{}: {e}", path.display());
        }
        self.appended_since_compact = 0;
    }

    /// Append unwritten records (batched by the caller's cadence).
    pub fn flush(&mut self, now_mono: f64) {
        self.last_flush = now_mono;
        if self.history.unflushed() == 0 {
            return;
        }
        // The file is compacted once it has grown to about twice the bound.
        if self.appended_since_compact > self.history.len().max(100) {
            self.compact();
            return;
        }
        let lines = self.history.take_unflushed();
        self.appended_since_compact += lines.len();
        let path = self.history_path();
        let r = std::fs::OpenOptions::new().create(true).append(true).open(&path).and_then(|mut f| {
            let mut buf = lines.join("\n");
            buf.push('\n');
            f.write_all(buf.as_bytes())
        });
        if let Err(e) = r {
            tracing::warn!("{}: {e}", path.display());
        }
    }

    /// When the next batch is due, given the cadence for the current state.
    pub fn flush_due(&self, interval_s: f64) -> Option<f64> {
        (self.history.unflushed() > 0).then_some(self.last_flush + interval_s)
    }
}

fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pbd_core::history::Sample;

    fn sample(t: i64, pct: f64, v: f64, ac: bool) -> Record {
        Record::Sample(Sample { t, pct: Some(pct), voltage_v: Some(v), power_w: Some(10.0), on_ac: ac })
    }

    #[test]
    fn learns_from_abrupt_end_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        {
            let (mut s, start) = Store::open(dir.path(), 86400, 40.0, 1000);
            assert_eq!(start.last_session, LastSession::Unknown);
            s.history.push(sample(1010, 25.0, 11.1, false));
            s.history.push(sample(1030, 20.0, 10.9, false));
            s.flush(1.0);
            // power cut: no clean marker
        }
        let (mut s, start) = Store::open(dir.path(), 86400, 40.0, 2000);
        assert!(matches!(start.last_session, LastSession::AbruptOnBattery(_)));
        assert_eq!(start.learned.cutoff_pct, Some(20.0));
        assert_eq!(start.learned.voltage_floor_v, Some(10.9));
        // clean shutdown this time
        s.history.push(Record::Clean(2100));
        s.flush(2.0);
        drop(s);
        let (_, start) = Store::open(dir.path(), 86400, 40.0, 3000);
        assert_eq!(start.last_session, LastSession::Clean);
        assert!(start.newly_learned.is_none());
        assert_eq!(start.learned.cutoff_pct, Some(20.0), "kept from learned.toml");
    }

    #[test]
    fn bounded_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let (mut s, _) = Store::open(dir.path(), 3600, 40.0, 0);
        for k in 0..2000 {
            s.history.push(sample(k * 20, 50.0, 11.0, true));
            if k % 6 == 0 {
                s.flush(k as f64);
            }
        }
        s.flush(9999.0);
        let lines = std::fs::read_to_string(dir.path().join("history.log")).unwrap().lines().count();
        assert!(lines <= 2 * 181 + 100, "{lines} lines");
    }
}
