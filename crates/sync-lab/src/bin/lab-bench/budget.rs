//! The work each step may do, and how a run compares with it.

use std::collections::BTreeMap;

pub type Counts = BTreeMap<String, u64>;
/// Counts by workload, then by step.
pub type Budget = BTreeMap<String, BTreeMap<String, Counts>>;

pub const ALLOCATIONS: &str = "allocations";

/// Threads race for a few allocations. Every other count is exact.
fn slack(count: &str, budget: u64) -> u64 {
    match count {
        ALLOCATIONS if budget > 0 => budget.div_ceil(200).max(16),
        _ => 0,
    }
}

/// Every count that differs, in both directions. A saving must lower the budget too.
pub fn compare(budget: &Budget, found: &Budget) -> Vec<String> {
    let flat = |budget: &Budget| -> BTreeMap<(String, String, String), u64> {
        let mut flat = BTreeMap::new();
        for (workload, steps) in budget {
            for (step, counts) in steps {
                for (count, value) in counts {
                    flat.insert((workload.clone(), step.clone(), count.clone()), *value);
                }
            }
        }
        flat
    };
    let (budget, found) = (flat(budget), flat(found));
    let mut keys: Vec<_> = budget.keys().chain(found.keys()).collect();
    keys.sort();
    keys.dedup();
    let differs = keys.into_iter().filter_map(|key| {
        let place = format!("{} / {}: {}", key.0, key.1, key.2);
        match (budget.get(key), found.get(key)) {
            (Some(budget), Some(found)) if budget.abs_diff(*found) <= slack(&key.2, *budget) => {
                None
            }
            (Some(budget), Some(found)) => Some(format!("{place} {budget} -> {found}")),
            (None, Some(found)) => Some(format!("{place} has no budget, found {found}")),
            (Some(_), None) => Some(format!("{place} was not measured")),
            (None, None) => None,
        }
    });
    differs.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget(counts: &[(&str, u64)]) -> Budget {
        let counts = counts.iter().map(|(name, n)| ((*name).to_owned(), *n));
        let steps = BTreeMap::from([("rescan".to_owned(), counts.collect())]);
        BTreeMap::from([("small".to_owned(), steps)])
    }

    #[test]
    fn one_more_or_one_less_differs() {
        let saved = budget(&[("requests", 45), ("disk syncs", 0)]);
        assert!(compare(&saved, &saved).is_empty());
        for (requests, syncs) in [(46, 0), (44, 0), (45, 1)] {
            let found = budget(&[("requests", requests), ("disk syncs", syncs)]);
            assert_eq!(compare(&saved, &found).len(), 1);
        }
    }

    #[test]
    fn a_missing_or_new_count_differs() {
        let (one, two) = (budget(&[("a", 1)]), budget(&[("a", 1), ("b", 0)]));
        assert_eq!(compare(&one, &two).len(), 1);
        assert_eq!(compare(&two, &one).len(), 1);
    }

    #[test]
    fn an_idle_daemon_may_not_allocate() {
        let saved = budget(&[(ALLOCATIONS, 0)]);
        assert_eq!(compare(&saved, &budget(&[(ALLOCATIONS, 1)])).len(), 1);
    }

    #[test]
    fn a_short_step_may_vary_by_sixteen_allocations() {
        let saved = budget(&[(ALLOCATIONS, 375)]);
        assert!(compare(&saved, &budget(&[(ALLOCATIONS, 391)])).is_empty());
        assert_eq!(compare(&saved, &budget(&[(ALLOCATIONS, 392)])).len(), 1);
    }

    #[test]
    fn allocations_may_vary_by_half_a_percent() {
        let saved = budget(&[(ALLOCATIONS, 10_000)]);
        assert!(compare(&saved, &budget(&[(ALLOCATIONS, 10_050)])).is_empty());
        assert_eq!(compare(&saved, &budget(&[(ALLOCATIONS, 10_051)])).len(), 1);
    }
}
