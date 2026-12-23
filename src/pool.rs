//! `--pools`: the runner pools an agent serves.
//!
//! cirun hands a requested on_prem runner to whichever agent of the account
//! polls first, so two hosts on one API token can each take the other's
//! runners. `.cirun.yml` can name a runner's pool in `extra_config.pool`;
//! an agent started with `--pools` serves only runners of those pools and
//! hands every other runner back (see `CirunClient`), so cirun gives it to
//! another agent.

use std::collections::BTreeSet;

/// How long cirun keeps a runner this agent handed back away from it.
pub const HAND_BACK_SECS: u64 = 60;

/// The runner pools this agent serves. The default serves every runner,
/// pooled or not.
#[derive(Debug, Clone, Default)]
pub struct Pools {
    only: Option<BTreeSet<String>>,
}

impl Pools {
    /// Parse a `--pools` value: a comma-separated list of pool names.
    /// `None` (no flag) serves every runner.
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        let Some(raw) = raw else {
            return Ok(Self::default());
        };
        let only: BTreeSet<String> = raw
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(String::from)
            .collect();
        if only.is_empty() {
            return Err(format!("no pool names in '{raw}'"));
        }
        Ok(Self { only: Some(only) })
    }

    /// True when this agent serves a runner with this `extra_config`.
    pub fn serves(&self, extra_config: Option<&serde_json::Value>) -> bool {
        match &self.only {
            None => true,
            Some(only) => runner_pool(extra_config).is_some_and(|p| only.contains(p)),
        }
    }

    /// The pool names, comma-separated, or `None` when every runner is served.
    pub fn names(&self) -> Option<String> {
        self.only
            .as_ref()
            .map(|o| o.iter().cloned().collect::<Vec<_>>().join(","))
    }
}

/// The runner's pool from `.cirun.yml`'s `extra_config.pool`.
pub fn runner_pool(extra_config: Option<&serde_json::Value>) -> Option<&str> {
    extra_config?.get("pool")?.as_str()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_trims_names_and_ignores_empty_entries() {
        let pools = Pools::parse(Some(" a , b,,")).unwrap();
        assert_eq!(pools.names().as_deref(), Some("a,b"));
    }

    #[test]
    fn parse_rejects_a_value_without_pool_names() {
        assert!(Pools::parse(Some(" , ")).is_err());
    }

    #[test]
    fn serves_only_runners_of_its_pools() {
        let pools = Pools::parse(Some("a")).unwrap();
        assert!(pools.serves(Some(&json!({"pool": "a"}))));
        assert!(!pools.serves(Some(&json!({"pool": "b"}))));
        assert!(!pools.serves(Some(&json!({"pool": 1}))));
        assert!(!pools.serves(None));
    }
}
