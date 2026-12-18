//! One bounded recovery per wake or verified physical-network change.
//! Runs on the existing supervisor heartbeat; no polling thread or GUI required.
use std::time::Duration;

const GRACE: Duration = Duration::from_secs(25);
const COOLDOWN: Duration = Duration::from_secs(120);

#[derive(Clone, Copy)]
pub(super) struct Sample {
    elapsed: Duration,
    asleep: Duration,
    epoch: u64,
}

impl Sample {
    pub(super) fn now(epoch: u64) -> Option<Self> {
        // Darwin MONOTONIC_RAW includes sleep, UPTIME_RAW excludes it.
        // Unlike wall time, neither moves with NTP or time-zone changes.
        fn read(id: libc::clockid_t) -> Option<Duration> {
            let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
            // SAFETY: both Darwin clock IDs are valid, t is writable.
            let rc = unsafe { libc::clock_gettime(id, &mut t) };
            (rc == 0).then(|| Duration::new(t.tv_sec as u64, t.tv_nsec as u32))
        }
        let elapsed = read(libc::CLOCK_MONOTONIC_RAW)?;
        let asleep = elapsed.saturating_sub(read(libc::CLOCK_UPTIME_RAW)?);
        Some(Self { elapsed, asleep, epoch })
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Action {
    Wait,
    Refresh,
    Restart,
}

#[derive(Default)]
pub(super) struct Recovery {
    last: Option<Sample>,
    due: Option<Duration>,
    next_allowed: Duration,
}

impl Recovery {
    pub(super) fn reset_instance(&mut self) {
        self.last = None;
        self.due = None;
    }

    pub(super) fn observe(&mut self, sample: Sample, direct: bool, always_on: bool) -> Action {
        let Some(prev) = self.last.replace(sample) else {
            return Action::Wait;
        };
        let now = sample.elapsed;
        let woke = sample.asleep.saturating_sub(prev.asleep) >= Duration::from_secs(1);
        if woke || sample.epoch != prev.epoch {
            tracing::info!(woke, network_epoch = sample.epoch, always_on, "检测到唤醒或物理网络变化");
            // The network watcher already invalidated caches on an epoch change.
            // Give the old path time to expire and the new path time to connect.
            self.due = always_on.then_some((now + GRACE).max(self.next_allowed));
            if woke && sample.epoch == prev.epoch {
                return Action::Refresh;
            }
        }
        if !always_on {
            self.due = None;
        }
        if self.due.is_some_and(|deadline| now >= deadline) {
            self.due = None;
            if !direct {
                self.next_allowed = now + COOLDOWN;
                return Action::Restart;
            }
        }
        Action::Wait
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: u64, slept: u64, epoch: u64) -> Sample {
        Sample {
            elapsed: Duration::from_secs(seconds),
            asleep: Duration::from_secs(slept),
            epoch,
        }
    }

    #[test]
    fn darwin_clocks_are_readable() {
        let sample = Sample::now(0).unwrap();
        assert!(sample.elapsed > Duration::ZERO);
        assert!(sample.asleep <= sample.elapsed);
    }

    #[test]
    fn wake_same_ip_stale_peer_then_one_restart() {
        let mut r = Recovery::default();
        assert_eq!(r.observe(at(0, 0, 0), true, true), Action::Wait);
        assert_eq!(r.observe(at(600, 590, 0), true, true), Action::Refresh);
        assert_eq!(r.observe(at(624, 590, 0), false, true), Action::Wait);
        assert_eq!(r.observe(at(625, 590, 0), false, true), Action::Restart);
        r.reset_instance();
        assert_eq!(r.observe(at(627, 590, 0), false, true), Action::Wait);
        assert_eq!(r.observe(at(1000, 590, 0), false, true), Action::Wait);
    }

    #[test]
    fn wifi_flap_coalesces_and_preserves_recovered_path() {
        let mut r = Recovery::default();
        r.observe(at(0, 0, 0), true, true);
        r.observe(at(5, 0, 1), false, true);
        r.observe(at(10, 0, 2), false, true);
        assert_eq!(r.observe(at(30, 0, 2), false, true), Action::Wait);
        assert_eq!(r.observe(at(35, 0, 2), true, true), Action::Wait);
        assert_eq!(r.observe(at(99, 0, 2), false, true), Action::Wait);
    }

    #[test]
    fn wifi_change_uses_cooldown_across_instances() {
        let mut r = Recovery::default();
        r.observe(at(0, 0, 0), true, true);
        r.observe(at(5, 0, 1), false, true);
        assert_eq!(r.observe(at(30, 0, 1), false, true), Action::Restart);
        r.reset_instance();
        r.observe(at(32, 0, 0), false, true);
        r.observe(at(40, 0, 1), false, true);
        assert_eq!(r.observe(at(65, 0, 1), false, true), Action::Wait);
        assert_eq!(r.observe(at(150, 0, 1), false, true), Action::Restart);
    }

    #[test]
    fn lazy_and_unchanged_networks_do_not_force_restarts() {
        let mut r = Recovery::default();
        r.observe(at(0, 0, 0), false, true);
        assert_eq!(r.observe(at(500, 0, 0), false, true), Action::Wait);
        assert_eq!(r.observe(at(510, 5, 0), false, false), Action::Refresh);
        assert_eq!(r.observe(at(600, 5, 0), false, false), Action::Wait);
    }
}
