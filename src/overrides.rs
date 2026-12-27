//! What the admin changes at runtime: stations always or never monitored,
//! extra phrases that are never songs, and the check budget. Stored in the
//! `admin_*` tables and held here, so the scheduler and title cleaning read
//! them without touching the database.

use std::collections::{HashMap, HashSet};

use crate::scheduler::Candidate;

#[derive(Debug, Clone, Default)]
pub struct Overrides {
    /// Monitored whatever their rank, never dropped for the budget.
    pub pinned: HashMap<String, Candidate>,
    /// Never monitored, even when in the top list.
    pub excluded: HashSet<String>,
    /// Lowercase phrases: a title containing one (as whole words) is not a song.
    pub blocklist: Vec<String>,
    /// Replaces `RADIO_CHECK_BUDGET_PER_H` while set.
    pub budget: Option<u32>,
}

/// `admin_settings` key for the budget.
pub const BUDGET_KEY: &str = "check_budget_per_h";

/// A blocklist phrase as stored: trimmed, lowercase, single spaces.
pub fn phrase(s: &str) -> Option<String> {
    let p = s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    (p.chars().count() >= 2 && p.len() <= 100).then_some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phrases_are_normalised() {
        assert_eq!(phrase("  Werbung   Block ").as_deref(), Some("werbung block"));
        assert_eq!(phrase(" x "), None);
        assert_eq!(phrase(&"a".repeat(101)), None);
    }
}
