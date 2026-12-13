//! Pure logic for pbd: no I/O, no async. Everything here is driven by values
//! the daemon passes in (sysfs attribute maps, timestamps, commands) and
//! answers with values (decisions, effects).

pub mod backend;
pub mod config;
pub mod duration;
pub mod engine;
pub mod faults;
pub mod health;
pub mod history;
pub mod mode;
pub mod profile;
pub mod smoothing;
pub mod sysfs;
pub mod timeleft;
pub mod warnings;
