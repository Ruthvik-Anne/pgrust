//! Adaptive planner core (README roadmap: "Adaptive planner to prevent bad plans").
//!
//! Three pieces, all pure and std-only:
//!
//! 1. [`q_error`]: the standard symmetric cardinality-estimate error, `max(e/a, a/e)` with both sides floored at 1 row.
//! 2. [`check_running`]: a mid-flight test. A node that has already produced `seen` rows has `actual >= seen`, so
//!    `seen / est` is a *proven lower bound* on the underestimate. Overestimates cannot be proven before the node ends,
//!    so this never reports one.
//! 3. [`FeedbackStore`]: per plan-fingerprint, per node correction factors learned from finished runs (an EWMA of
//!    `ln(actual/est)`), with a bounded footprint and a consistency gate so one odd run does not move the next plan.
//!
//! NOT wired into the planner or executor yet. The default thresholds are conventional, not measured on pgrust
//! workloads: treat them as starting points to tune against a benchmark before enabling anything by default.

use std::collections::HashMap;

/// One node's estimate against what it produced. `act_rows` is the per-loop average, the same unit as `est_rows`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NodeObs {
    pub node: u32,
    pub est_rows: f64,
    pub act_rows: f64,
}

/// `max(est/act, act/est)` with both floored at 1 so empty results do not blow up the ratio. `None` for a
/// non-finite or negative input: such an observation carries no information and must not enter the store.
pub fn q_error(est_rows: f64, act_rows: f64) -> Option<f64> {
    if !est_rows.is_finite() || !act_rows.is_finite() || est_rows < 0.0 || act_rows < 0.0 {
        return None;
    }
    let (e, a) = (est_rows.max(1.0), act_rows.max(1.0));
    Some(if e > a { e / a } else { a / e })
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Thresholds {
    /// q-error at or above which a finished node counts as misestimated.
    pub suspect: f64,
    /// Rows a running node must have produced before [`check_running`] may speak (guards tiny-count noise).
    pub min_rows: f64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Thresholds { suspect: 32.0, min_rows: 1000.0 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Misestimate {
    pub node: u32,
    /// Proven (running) or observed (finished) q-error.
    pub q: f64,
}

/// The worst proven underestimate among nodes still running; `seen_rows` is what each has produced so far.
/// Returns `None` when nothing is provably off. Never flags an overestimate (unprovable mid-flight).
pub fn check_running(running: &[NodeObs], t: Thresholds) -> Option<Misestimate> {
    running
        .iter()
        .filter(|o| o.act_rows.is_finite() && o.act_rows >= t.min_rows)
        .filter_map(|o| q_error(o.est_rows, o.act_rows).filter(|_| o.act_rows > o.est_rows.max(1.0)).map(|q| Misestimate { node: o.node, q }))
        .filter(|m| m.q >= t.suspect)
        .max_by(|a, b| a.q.total_cmp(&b.q))
}

/// The worst misestimate among finished nodes (either direction), for deciding whether a run is worth recording
/// and for reporting.
pub fn worst_finished(done: &[NodeObs], t: Thresholds) -> Option<Misestimate> {
    done.iter()
        .filter_map(|o| q_error(o.est_rows, o.act_rows).map(|q| Misestimate { node: o.node, q }))
        .filter(|m| m.q >= t.suspect)
        .max_by(|a, b| a.q.total_cmp(&b.q))
}

/// Correction factors are clamped to this band so a pathological run cannot drive the planner to zero or infinity.
const LN_CLAMP: f64 = 13.815_510_557_964_274; // ln(1e6)

#[derive(Clone, Debug)]
struct NodeStat {
    /// EWMA of ln(actual/estimate) (both floored at 1).
    mean: f64,
    /// EWMA of the squared deviation from `mean`, for the consistency gate.
    var: f64,
    runs: u32,
}

#[derive(Clone, Debug)]
struct Entry {
    nodes: HashMap<u32, NodeStat>,
    last_use: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StoreConfig {
    /// Maximum fingerprints held; the oldest eighth is dropped when full (amortised O(1) per insert).
    pub capacity: usize,
    /// EWMA weight of the newest run.
    pub alpha: f64,
    /// Runs a node needs before its factor is offered.
    pub min_runs: u32,
    /// Largest std-dev of ln(actual/estimate) at which a factor is still offered (0.7 ~ runs within ~2x of each other).
    pub max_sd: f64,
}

impl Default for StoreConfig {
    fn default() -> Self {
        StoreConfig { capacity: 4096, alpha: 0.3, min_runs: 3, max_sd: 0.7 }
    }
}

/// Learned per-fingerprint row corrections. `fingerprint` is whatever stable hash the caller derives from the
/// normalised plan shape (not defined here).
#[derive(Debug)]
pub struct FeedbackStore {
    cfg: StoreConfig,
    map: HashMap<u64, Entry>,
    tick: u64,
}

impl FeedbackStore {
    pub fn new(cfg: StoreConfig) -> Self {
        assert!(cfg.capacity >= 8 && cfg.alpha > 0.0 && cfg.alpha <= 1.0 && cfg.max_sd > 0.0, "bad StoreConfig");
        FeedbackStore { cfg, map: HashMap::new(), tick: 0 }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Fold one finished run in. Observations with invalid numbers are skipped individually.
    pub fn record(&mut self, fingerprint: u64, done: &[NodeObs]) {
        self.tick += 1;
        if !self.map.contains_key(&fingerprint) && self.map.len() >= self.cfg.capacity {
            self.evict();
        }
        let (tick, alpha) = (self.tick, self.cfg.alpha);
        let e = self.map.entry(fingerprint).or_insert_with(|| Entry { nodes: HashMap::new(), last_use: tick });
        e.last_use = tick;
        for o in done {
            if q_error(o.est_rows, o.act_rows).is_none() {
                continue;
            }
            let x = (o.act_rows.max(1.0) / o.est_rows.max(1.0)).ln().clamp(-LN_CLAMP, LN_CLAMP);
            match e.nodes.get_mut(&o.node) {
                None => {
                    e.nodes.insert(o.node, NodeStat { mean: x, var: 0.0, runs: 1 });
                }
                Some(s) => {
                    let d = x - s.mean;
                    s.mean += alpha * d;
                    s.var = (1.0 - alpha) * (s.var + alpha * d * d); // standard EW variance update
                    s.runs = s.runs.saturating_add(1);
                }
            }
        }
    }

    /// Multiplier to apply to the planner's row estimate for `node`, or `None` when there is too little or too
    /// inconsistent evidence (the planner then keeps its own estimate). Reading refreshes recency.
    pub fn factor(&mut self, fingerprint: u64, node: u32) -> Option<f64> {
        self.tick += 1;
        let (min_runs, max_sd, tick) = (self.cfg.min_runs, self.cfg.max_sd, self.tick);
        let e = self.map.get_mut(&fingerprint)?;
        e.last_use = tick;
        let s = e.nodes.get(&node)?;
        (s.runs >= min_runs && s.var.sqrt() <= max_sd).then(|| s.mean.exp())
    }

    pub fn forget(&mut self, fingerprint: u64) {
        self.map.remove(&fingerprint);
    }

    fn evict(&mut self) {
        let drop_n = (self.cfg.capacity / 8).max(1);
        let mut ages: Vec<(u64, u64)> = self.map.iter().map(|(k, v)| (v.last_use, *k)).collect();
        ages.sort_unstable();
        for (_, k) in ages.into_iter().take(drop_n) {
            self.map.remove(&k);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ob(node: u32, est: f64, act: f64) -> NodeObs {
        NodeObs { node, est_rows: est, act_rows: act }
    }

    #[test]
    fn q_error_is_symmetric_floored_and_rejects_garbage() {
        assert_eq!(q_error(10.0, 1000.0), Some(100.0));
        assert_eq!(q_error(1000.0, 10.0), Some(100.0));
        assert_eq!(q_error(0.0, 0.0), Some(1.0));
        assert_eq!(q_error(0.2, 5.0), Some(5.0)); // estimate floored at 1
        assert_eq!(q_error(f64::NAN, 1.0), None);
        assert_eq!(q_error(1.0, f64::INFINITY), None);
        assert_eq!(q_error(-1.0, 1.0), None);
    }

    #[test]
    fn running_check_flags_only_proven_underestimates() {
        let t = Thresholds::default();
        // est 10, already seen 5000: provably >= 500x off
        let m = check_running(&[ob(1, 10.0, 5000.0)], t).unwrap();
        assert_eq!((m.node, m.q), (1, 500.0));
        // est 1e6 but only 2000 seen so far: could still be right, must not flag
        assert_eq!(check_running(&[ob(2, 1e6, 2000.0)], t), None);
        // below min_rows: silent even at huge ratio
        assert_eq!(check_running(&[ob(3, 1.0, 999.0)], t), None);
        // picks the worst
        let m = check_running(&[ob(1, 10.0, 5000.0), ob(2, 10.0, 90_000.0)], t).unwrap();
        assert_eq!(m.node, 2);
    }

    #[test]
    fn finished_check_flags_both_directions() {
        let t = Thresholds::default();
        assert_eq!(worst_finished(&[ob(1, 1e6, 10.0)], t).unwrap().q, 1e5);
        assert_eq!(worst_finished(&[ob(1, 100.0, 120.0)], t), None);
    }

    #[test]
    fn factor_needs_enough_consistent_runs() {
        let mut s = FeedbackStore::new(StoreConfig::default());
        for _ in 0..2 {
            s.record(7, &[ob(0, 100.0, 10_000.0)]);
        }
        assert_eq!(s.factor(7, 0), None, "two runs are below min_runs");
        s.record(7, &[ob(0, 100.0, 10_000.0)]);
        let f = s.factor(7, 0).unwrap();
        assert!((f - 100.0).abs() < 1e-6, "got {f}");
        assert_eq!(s.factor(7, 99), None);
        assert_eq!(s.factor(8, 0), None);
    }

    #[test]
    fn erratic_runs_withhold_the_factor() {
        let mut s = FeedbackStore::new(StoreConfig::default());
        for act in [10.0, 100_000.0, 10.0, 100_000.0, 10.0, 100_000.0] {
            s.record(1, &[ob(0, 100.0, act)]);
        }
        assert_eq!(s.factor(1, 0), None, "a bimodal node must not steer the planner");
    }

    #[test]
    fn factor_follows_a_shift_and_stays_clamped() {
        let mut s = FeedbackStore::new(StoreConfig::default());
        for _ in 0..40 {
            s.record(1, &[ob(0, 100.0, 1_000.0)]);
        }
        for _ in 0..40 {
            s.record(1, &[ob(0, 100.0, 100.0)]);
        }
        let f = s.factor(1, 0).unwrap();
        assert!((f - 1.0).abs() < 0.05, "EWMA should have forgotten the old regime, got {f}");
        let mut s = FeedbackStore::new(StoreConfig::default());
        for _ in 0..5 {
            s.record(2, &[ob(0, 1.0, 1e300)]);
        }
        assert!(s.factor(2, 0).unwrap() <= 1e6 * 1.0000001);
    }

    #[test]
    fn invalid_observations_are_ignored() {
        let mut s = FeedbackStore::new(StoreConfig::default());
        for _ in 0..5 {
            s.record(1, &[ob(0, f64::NAN, 5.0), ob(1, 10.0, 100.0)]);
        }
        assert_eq!(s.factor(1, 0), None);
        assert!(s.factor(1, 1).is_some());
    }

    #[test]
    fn capacity_is_bounded_and_recent_entries_survive() {
        let cfg = StoreConfig { capacity: 64, ..StoreConfig::default() };
        let mut s = FeedbackStore::new(cfg);
        for fp in 0..10_000u64 {
            s.record(fp, &[ob(0, 10.0, 20.0)]);
            assert!(s.len() <= 64);
        }
        assert!(s.map.contains_key(&9_999));
        assert!(!s.map.contains_key(&0));
        // reading keeps an entry alive
        let mut s = FeedbackStore::new(cfg);
        s.record(1, &[ob(0, 10.0, 20.0)]);
        for fp in 100..400u64 {
            s.factor(1, 0);
            s.record(fp, &[ob(0, 10.0, 20.0)]);
        }
        assert!(s.map.contains_key(&1));
    }
}
