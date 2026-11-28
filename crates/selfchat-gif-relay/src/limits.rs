//! Hourly limits: per account, per address and (if set) in all, so one
//! person can't use up the GIF service's limit for everyone.
//!
//! Each limit counts in windows of an hour that start with the first
//! request, so when one is used up the GIF relay can say exactly when it
//! frees up again ("try again in 12 minutes"). Only counts are kept, in
//! memory, and forgotten when their hour is over.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long each window lasts.
pub const WINDOW: Duration = Duration::from_secs(60 * 60);
/// Most accounts and addresses counted one by one; past this, new ones
/// share one count until old windows end.
const MAX_COUNTED: usize = 100_000;

/// The limits, per hour. 0 means no limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Searches each account may make.
    pub searches_per_account: u32,
    /// Searches from one address (IPv6 by its /64), whatever the account.
    pub searches_per_address: u32,
    /// GIFs each account may fetch: a page of results shows 24 previews.
    pub gifs_per_account: u32,
    /// GIFs fetched from one address.
    pub gifs_per_address: u32,
    /// Searches in all, from everyone: under the GIF service's own limit.
    pub searches_total: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self { searches_per_account: 200, searches_per_address: 400, gifs_per_account: 6000, gifs_per_address: 12000, searches_total: 0 }
    }
}

/// What's being counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Search,
    Gif,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Who {
    Account(String),
    Address(String),
    Everyone,
    /// New accounts and addresses while the table is full.
    Overflow,
}

#[derive(Debug, Clone, Copy)]
struct Window {
    start: Instant,
    count: u32,
}

pub struct Limiter {
    limits: Limits,
    table: Mutex<HashMap<(Kind, Who), Window>>,
}

/// An address as counted: IPv6 by its /64, which one home or phone has.
fn address_key(ip: IpAddr) -> String {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let s = v6.segments();
                format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
            }
        },
        IpAddr::V4(v4) => v4.to_string(),
    }
}

impl Limiter {
    pub fn new(limits: Limits) -> Self {
        Self { limits, table: Mutex::default() }
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Counts one `kind` for `account`, from `address` when it's known (a
    /// device that connects through a relay has none). Over any limit,
    /// nothing is counted and the answer is how long until it frees up.
    pub fn take(&self, kind: Kind, account: &str, address: Option<IpAddr>) -> Result<(), Duration> {
        self.take_at(kind, account, address, Instant::now())
    }

    fn take_at(&self, kind: Kind, account: &str, address: Option<IpAddr>, now: Instant) -> Result<(), Duration> {
        let l = self.limits;
        let (per_account, per_address, total) = match kind {
            Kind::Search => (l.searches_per_account, l.searches_per_address, l.searches_total),
            Kind::Gif => (l.gifs_per_account, l.gifs_per_address, 0),
        };
        let mut wanted = vec![(Who::Account(account.to_owned()), per_account)];
        if let Some(ip) = address {
            wanted.push((Who::Address(address_key(ip)), per_address));
        }
        wanted.push((Who::Everyone, total));
        wanted.retain(|(_, max)| *max > 0);

        let mut table = self.table.lock().unwrap_or_else(|p| p.into_inner());
        if table.len() >= MAX_COUNTED {
            table.retain(|_, w| now.duration_since(w.start) < WINDOW);
        }
        let keys: Vec<((Kind, Who), u32)> = wanted
            .into_iter()
            .map(|(who, max)| {
                let key = (kind, who);
                let full = table.len() >= MAX_COUNTED && !table.contains_key(&key);
                (if full { (kind, Who::Overflow) } else { key }, max)
            })
            .collect();
        // Check every limit first, so a refused request counts against none.
        let mut wait = Duration::ZERO;
        for (key, max) in &keys {
            if let Some(w) = table.get(key) {
                let age = now.duration_since(w.start);
                if age < WINDOW && w.count >= *max {
                    wait = wait.max(WINDOW - age);
                }
            }
        }
        if !wait.is_zero() {
            return Err(wait);
        }
        for (key, _) in keys {
            let w = table.entry(key).or_insert(Window { start: now, count: 0 });
            if now.duration_since(w.start) >= WINDOW {
                *w = Window { start: now, count: 0 };
            }
            w.count += 1;
        }
        Ok(())
    }
}

/// Whole minutes to wait, rounded up, at least one.
pub fn minutes(wait: Duration) -> u64 {
    wait.as_secs().div_ceil(60).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limiter(searches_per_account: u32, searches_per_address: u32, searches_total: u32) -> Limiter {
        Limiter::new(Limits { searches_per_account, searches_per_address, gifs_per_account: 0, gifs_per_address: 0, searches_total })
    }

    #[test]
    fn each_account_has_its_own_hour() {
        let l = limiter(2, 0, 0);
        let t = Instant::now();
        assert!(l.take_at(Kind::Search, "alice", None, t).is_ok());
        assert!(l.take_at(Kind::Search, "alice", None, t).is_ok());
        let wait = l.take_at(Kind::Search, "alice", None, t + Duration::from_secs(48 * 60)).unwrap_err();
        assert_eq!(minutes(wait), 12);
        // Bob isn't held up by Alice.
        assert!(l.take_at(Kind::Search, "bob", None, t).is_ok());
        // An hour after Alice's first search, she can search again.
        assert!(l.take_at(Kind::Search, "alice", None, t + WINDOW).is_ok());
    }

    #[test]
    fn many_accounts_from_one_address_share_its_limit() {
        let l = limiter(10, 2, 0);
        let t = Instant::now();
        let home: IpAddr = "2001:db8:1:2::5".parse().unwrap();
        let same_home: IpAddr = "2001:db8:1:2::99".parse().unwrap();
        assert!(l.take_at(Kind::Search, "alice", Some(home), t).is_ok());
        assert!(l.take_at(Kind::Search, "bob", Some(same_home), t).is_ok());
        assert!(l.take_at(Kind::Search, "carol", Some(home), t).is_err());
        // A refused search didn't count against Carol's account.
        assert!(l.take_at(Kind::Search, "carol", Some("192.0.2.1".parse().unwrap()), t).is_ok());
    }

    #[test]
    fn searches_and_gifs_are_counted_apart() {
        let l = Limiter::new(Limits { searches_per_account: 1, searches_per_address: 0, gifs_per_account: 2, gifs_per_address: 0, searches_total: 0 });
        let t = Instant::now();
        assert!(l.take_at(Kind::Search, "alice", None, t).is_ok());
        assert!(l.take_at(Kind::Gif, "alice", None, t).is_ok());
        assert!(l.take_at(Kind::Gif, "alice", None, t).is_ok());
        assert!(l.take_at(Kind::Gif, "alice", None, t).is_err());
        assert!(l.take_at(Kind::Search, "alice", None, t).is_err());
    }

    #[test]
    fn a_total_limit_covers_everyone() {
        let l = limiter(0, 0, 2);
        let t = Instant::now();
        assert!(l.take_at(Kind::Search, "alice", None, t).is_ok());
        assert!(l.take_at(Kind::Search, "bob", None, t).is_ok());
        assert!(l.take_at(Kind::Search, "carol", None, t).is_err());
    }

    #[test]
    fn no_limit_when_zero() {
        let l = limiter(0, 0, 0);
        for _ in 0..1000 {
            assert!(l.take(Kind::Search, "alice", None).is_ok());
        }
    }

    #[test]
    fn ipv4_in_ipv6_counts_as_ipv4() {
        assert_eq!(address_key("::ffff:192.0.2.1".parse().unwrap()), "192.0.2.1");
        assert_eq!(address_key("2001:db8:a:b:c:d:e:f".parse().unwrap()), "2001:db8:a:b::/64");
    }

    #[test]
    fn waits_round_up_to_whole_minutes() {
        assert_eq!(minutes(Duration::from_secs(1)), 1);
        assert_eq!(minutes(Duration::from_secs(61)), 2);
        assert_eq!(minutes(Duration::ZERO), 1);
    }

    #[test]
    fn a_burst_of_threads_cannot_slip_past_a_limit() {
        // Checking and counting happen under one lock: with a limit of 5,
        // exactly 5 of 64 simultaneous requests get through, for the
        // account, the address and the total alike.
        let l = std::sync::Arc::new(limiter(5, 0, 0));
        let by_address = std::sync::Arc::new(limiter(0, 7, 0));
        let in_all = std::sync::Arc::new(limiter(0, 0, 9));
        let gate = std::sync::Arc::new(std::sync::Barrier::new(64));
        let ip: IpAddr = "192.0.2.9".parse().unwrap();
        let handles: Vec<_> = (0..64)
            .map(|i| {
                let (l, a, t, gate) = (l.clone(), by_address.clone(), in_all.clone(), gate.clone());
                std::thread::spawn(move || {
                    gate.wait();
                    (
                        l.take(Kind::Search, "alice", None).is_ok(),
                        a.take(Kind::Search, &format!("acct{i}"), Some(ip)).is_ok(),
                        t.take(Kind::Search, &format!("acct{i}"), None).is_ok(),
                    )
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| r.0).count(), 5);
        assert_eq!(results.iter().filter(|r| r.1).count(), 7);
        assert_eq!(results.iter().filter(|r| r.2).count(), 9);
    }
}
