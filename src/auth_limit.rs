//! In-service failure-tolerant limits for the public authentication surface.
//!
//! The login path used to pass through the Python `spm-auth-guard`, which
//! counted per (client IP, username). The service now owns these limits so the
//! reverse proxy can talk to the service directly: no extra proxy hop that can
//! stall the login path, and no separate process whose outage takes
//! authentication down.
//!
//! The limits are deliberately generous for humans and strict for sustained
//! abuse: a retry storm or a shared NAT must not lock a player out, while a
//! scripted brute force must not be able to saturate the password hasher or the
//! database lock. Bookkeeping is best-effort and fails open: a poisoned lock
//! never rejects a login.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant},
};

/// Hard cap on tracked keys so a rotating-source flood cannot grow memory
/// without bound. Reaching it resets the bookkeeping (fail open).
const MAX_TRACKED_KEYS: usize = 20_000;
const PRUNE_INTERVAL: Duration = Duration::from_secs(60);

/// Canonical username form used for identity-scoped limits. Minecraft names are
/// case-preserving but case-insensitive for identity.
pub fn normalize_username(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().chars().take(64).collect()
}

/// Key shared by the guard-era `(IP, username)` budget and the completion
/// failure budget. `requester_hash` is already a digest, never a raw address.
pub fn failure_key(requester_hash: &str, username: &str) -> String {
    format!("{requester_hash}|{}", normalize_username(username))
}

fn wait_seconds(window: Duration, elapsed: Duration) -> u64 {
    window.saturating_sub(elapsed).as_secs() + 1
}

#[derive(Default)]
struct State {
    entries: HashMap<String, VecDeque<Instant>>,
    last_prune: Option<Instant>,
}

/// One sliding window over an opaque key.
pub struct Window {
    limit: usize,
    window: Duration,
    state: Mutex<State>,
}

impl Window {
    pub fn new(limit: usize, window: Duration) -> Self {
        Self {
            limit,
            window,
            state: Mutex::new(State::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn discard_expired(&self, stamps: &mut VecDeque<Instant>, now: Instant) {
        while stamps
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) > self.window)
        {
            stamps.pop_front();
        }
    }

    fn prune_if_due(&self, state: &mut State, now: Instant) {
        if state
            .last_prune
            .is_some_and(|at| now.saturating_duration_since(at) < PRUNE_INTERVAL)
        {
            return;
        }
        state.last_prune = Some(now);
        let window = self.window;
        state.entries.retain(|_, stamps| {
            while stamps
                .front()
                .is_some_and(|at| now.saturating_duration_since(*at) > window)
            {
                stamps.pop_front();
            }
            !stamps.is_empty()
        });
    }

    /// Remaining wait in whole seconds before `key` may try again. Zero means
    /// no limit is currently in force. Does not count the attempt.
    pub fn retry_after(&self, key: &str) -> u64 {
        let now = Instant::now();
        let mut state = self.lock();
        self.prune_if_due(&mut state, now);
        let Some(stamps) = state.entries.get_mut(key) else {
            return 0;
        };
        self.discard_expired(stamps, now);
        if stamps.len() < self.limit {
            return 0;
        }
        stamps
            .front()
            .copied()
            .map(|oldest| wait_seconds(self.window, now.saturating_duration_since(oldest)))
            .unwrap_or(1)
    }

    /// Count one attempt. Returns the wait when this attempt is over budget
    /// (and does not record it); otherwise records it and returns zero.
    pub fn hit(&self, key: &str) -> u64 {
        let now = Instant::now();
        let mut state = self.lock();
        self.prune_if_due(&mut state, now);
        if state.entries.len() >= MAX_TRACKED_KEYS {
            state.entries.clear();
        }
        let window = self.window;
        let limit = self.limit;
        let stamps = state.entries.entry(key.to_owned()).or_default();
        while stamps
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) > window)
        {
            stamps.pop_front();
        }
        if stamps.len() >= limit {
            return stamps
                .front()
                .copied()
                .map(|oldest| wait_seconds(window, now.saturating_duration_since(oldest)))
                .unwrap_or(1);
        }
        stamps.push_back(now);
        0
    }

    /// Forget a key entirely (a successful authentication clears failure
    /// history, exactly like the guard did).
    pub fn clear(&self, key: &str) {
        self.lock().entries.remove(key);
    }
}

/// All authentication budgets used by the public endpoints.
pub struct AuthLimits {
    /// Challenge creations per (IP, username). The client creates one challenge
    /// per identity provider on each attempt, so a single login costs four.
    pub challenge_per_identity: Window,
    /// Safety cap for username rotation from one address.
    pub challenge_per_ip: Window,
    /// Failed completions per (IP, username): a typo is free, a sustained
    /// brute force is not.
    pub failure_per_identity: Window,
    /// All password logins from one address (protects the hasher / DB lock).
    pub password_per_ip: Window,
    /// Failed password logins per (IP, account).
    pub password_failure: Window,
    /// Public account creations from one address.
    pub registration_per_ip: Window,
    exempt_usernames: Vec<String>,
}

impl Default for AuthLimits {
    fn default() -> Self {
        Self::from_env()
    }
}

impl AuthLimits {
    pub fn from_env() -> Self {
        let exempt_usernames = std::env::var("SPM_CLOUD_AUTH_EXEMPT_USERNAMES")
            .unwrap_or_default()
            .split(',')
            .map(normalize_username)
            .filter(|name| !name.is_empty())
            .collect();
        Self {
            // ~12 full login attempts per 120 s; the previous 20/IP cap was
            // exhausted after a handful of players shared one NAT address.
            challenge_per_identity: Window::new(60, Duration::from_secs(120)),
            challenge_per_ip: Window::new(600, Duration::from_secs(120)),
            failure_per_identity: Window::new(120, Duration::from_secs(600)),
            password_per_ip: Window::new(240, Duration::from_secs(60)),
            password_failure: Window::new(30, Duration::from_secs(600)),
            registration_per_ip: Window::new(10, Duration::from_secs(600)),
            exempt_usernames,
        }
    }

    /// Operator accounts are exempt from the per-identity budgets (not from
    /// authentication itself: a challenge still needs a real signature).
    pub fn is_exempt(&self, username: &str) -> bool {
        if self.exempt_usernames.is_empty() {
            return false;
        }
        let normalized = normalize_username(username);
        self.exempt_usernames.contains(&normalized)
    }
}

#[cfg(test)]
mod tests {
    use super::{AuthLimits, Window, failure_key, normalize_username};
    use std::time::Duration;

    #[test]
    fn window_reports_and_recovers_budget() {
        let window = Window::new(2, Duration::from_secs(60));
        assert_eq!(window.retry_after("k"), 0);
        assert_eq!(window.hit("k"), 0);
        assert_eq!(window.hit("k"), 0);
        assert!(window.retry_after("k") >= 1);
        assert!(window.hit("k") >= 1);
        // Other keys keep their own budget.
        assert_eq!(window.hit("other"), 0);
        window.clear("k");
        assert_eq!(window.retry_after("k"), 0);
        assert_eq!(window.hit("k"), 0);
    }

    #[test]
    fn window_expires_old_attempts() {
        let window = Window::new(1, Duration::from_millis(120));
        assert_eq!(window.hit("k"), 0);
        assert!(window.retry_after("k") >= 1);
        std::thread::sleep(Duration::from_millis(180));
        assert_eq!(window.retry_after("k"), 0);
        assert_eq!(window.hit("k"), 0);
    }

    #[test]
    fn username_keys_are_case_and_space_insensitive() {
        assert_eq!(normalize_username(" Steve "), "steve");
        assert_eq!(failure_key("abc", "Steve"), failure_key("abc", "steve"));
        assert_ne!(failure_key("abc", "steve"), failure_key("abc", "alex"));
    }

    #[test]
    fn operator_exemptions_are_optional_and_normalized() {
        // The default instance has no exemptions: privilege requires explicit
        // operator configuration.
        let limits = AuthLimits {
            exempt_usernames: Vec::new(),
            ..AuthLimits::from_env()
        };
        assert!(!limits.is_exempt("Micaftic"));
        let limits = AuthLimits {
            exempt_usernames: vec!["micaftic".into(), "micaftic1".into()],
            ..AuthLimits::from_env()
        };
        assert!(limits.is_exempt(" Micaftic "));
        assert!(limits.is_exempt("micaftic1"));
        assert!(!limits.is_exempt("someone"));
    }
}
