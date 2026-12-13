//! Pure logic for pbd: no I/O, no async. Everything here is driven by values
//! the daemon passes in (sysfs attribute maps, timestamps, commands) and
//! answers with values (decisions, effects).

pub mod health;
pub mod smoothing;
pub mod sysfs;
pub mod timeleft;
