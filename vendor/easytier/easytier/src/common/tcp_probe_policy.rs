use std::net::IpAddr;

// A batch may contain multiple public addresses. Only advertise an individual
// mapping that matches an observed UDP exit when UDP probing is enabled.
pub(super) fn mapping_allowed(require_udp: bool, udp: &[IpAddr], mapped: IpAddr) -> bool {
    !require_udp || udp.contains(&mapped)
}

pub(super) fn batch_allowed(require_udp: bool, udp: &[IpAddr], tcp: &[IpAddr]) -> bool {
    tcp.iter().any(|&ip| mapping_allowed(require_udp, udp, ip))
}

#[derive(Default)]
pub(super) struct Schedule {
    epoch: u64,
    offset: usize,
    misses: u8,
    last_start: usize,
}

impl Schedule {
    pub(super) fn batch(&mut self, epoch: u64, servers: &[String]) -> Vec<String> {
        if self.epoch != epoch {
            *self = Self {
                epoch,
                ..Self::default()
            };
        }
        let n = servers.len().min(3);
        if n == 0 {
            return vec![];
        }
        let start = self.offset % servers.len();
        self.last_start = start;
        self.offset = (start + n) % servers.len();
        servers
            .iter()
            .cycle()
            .skip(start)
            .take(n)
            .cloned()
            .collect()
    }

    pub(super) fn next(
        &mut self,
        known: bool,
        require_udp: bool,
        udp: &[IpAddr],
        tcp: &[IpAddr],
    ) -> (&'static str, u64) {
        let insufficient = !known || tcp.is_empty();
        let reason = if insufficient {
            "insufficient_tcp_samples"
        } else if require_udp && udp.is_empty() {
            "waiting_for_udp"
        } else if !batch_allowed(require_udp, udp, tcp) {
            "tcp_udp_exit_mismatch"
        } else {
            self.misses = 0;
            self.offset = self.last_start;
            return ("verified", 600);
        };
        // Try different configured providers, then back off on persistent split exits.
        self.misses = self.misses.saturating_add(1);
        (
            reason,
            match self.misses {
                1 if insufficient => 10,
                1 => 30,
                2 => 90,
                _ => 600,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_each_mapping_even_if_another_tcp_exit_matches() {
        let good = "192.0.2.1".parse().unwrap();
        let other = "192.0.2.2".parse().unwrap();
        let mut s = Schedule::default();
        assert_eq!(s.next(true, true, &[good], &[other, good]).0, "verified");
        assert!(!mapping_allowed(true, &[good], other));
        assert!(mapping_allowed(true, &[good], good));
        assert!(!mapping_allowed(true, &[], good));
        assert!(mapping_allowed(false, &[], good));
    }

    #[test]
    fn disabled_udp_ignores_stale_exit_and_resets_backoff() {
        let udp = ["192.0.2.1".parse().unwrap()];
        let tcp = ["192.0.2.2".parse().unwrap()];
        let mut s = Schedule::default();
        assert_eq!(s.next(true, true, &udp, &tcp), ("tcp_udp_exit_mismatch", 30));
        assert!(mapping_allowed(false, &udp, tcp[0]));
        assert_eq!(s.next(true, false, &udp, &tcp), ("verified", 600));
        assert_eq!(s.next(true, true, &[], &tcp), ("waiting_for_udp", 30));
        assert!(!mapping_allowed(true, &[], tcp[0]));
        assert_eq!(s.next(true, true, &tcp, &tcp), ("verified", 600));
    }

    #[test]
    fn empty_tcp_samples_also_use_the_short_initial_retry() {
        let mut s = Schedule::default();
        assert_eq!(
            s.next(true, true, &[], &[]),
            ("insufficient_tcp_samples", 10)
        );
    }

    #[test]
    fn rotates_without_duplicates_and_resets_on_change() {
        let mut s = Schedule::default();
        let servers: Vec<_> = (0..7).map(|i| i.to_string()).collect();
        assert!(s.batch(0, &[]).is_empty());
        assert_eq!(s.batch(0, &servers), ["0", "1", "2"]);
        assert_eq!(s.batch(0, &servers), ["3", "4", "5"]);
        assert_eq!(s.batch(0, &servers), ["6", "0", "1"]);
        assert_eq!(s.batch(1, &servers), ["0", "1", "2"]);
        assert_eq!(s.batch(1, &servers[..1]), ["0"]);
    }
    #[test]
    fn keep_verified_batch_and_bound_failed_probes() {
        let mut s = Schedule::default();
        let servers: Vec<_> = (0..7).map(|i| i.to_string()).collect();
        let a = ["192.0.2.1".parse().unwrap()];
        s.batch(0, &servers);
        assert_eq!(s.next(false, true, &a, &[]).1, 10);
        let second = s.batch(0, &servers);
        assert_eq!(s.next(true, true, &a, &a).1, 600);
        assert_eq!(s.batch(0, &servers), second);
        for delay in [10, 90, 600, 600] {
            assert_eq!(s.next(false, true, &a, &[]).1, delay);
        }
    }
    #[test]
    fn split_exit_is_bounded_and_resets() {
        let mut s = Schedule::default();
        let a = ["192.0.2.1".parse().unwrap()];
        let b = ["192.0.2.2".parse().unwrap()];
        for delay in [30, 90, 600, 600] {
            assert_eq!(s.next(true, true, &a, &b), ("tcp_udp_exit_mismatch", delay));
        }
        s.batch(1, &[]);
        assert_eq!(s.next(true, true, &[], &b), ("waiting_for_udp", 30));
        assert_eq!(s.next(true, true, &a, &a), ("verified", 600));
        assert_eq!(s.next(true, true, &a, &b).1, 30);
        assert_eq!(s.next(false, true, &a, &[]).1, 90);
        assert_eq!(s.next(true, false, &[], &b).1, 600);
    }
}
