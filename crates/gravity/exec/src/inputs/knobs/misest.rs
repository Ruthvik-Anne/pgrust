//! Estimate-vs-exact telemetry at aggregate breakers (runner/misest.rs; the pure scoring is `planner_adaptive`).

use super::{Kind, Knob};

pub static KNOBS: &[Knob] = &[Knob {
    name: "PGRUST_GRAVITY_MISEST",
    kind: Kind::Env,
    default: "unset (off)",
    doc: "a q-error threshold (>= 1, e.g. 32): after each pipeline that ends in an aggregate breaker, a `gravity: misest` log line when the exact records it took in differ from the statement's planned rows by at least that factor (planner_adaptive::q_error). Observe-only: it never changes a plan or a result (read once)",
}];

/// The threshold, or `None` (off): unset, unparsable, non-finite or below 1.
pub(crate) fn threshold() -> Option<f64> {
    static T: pgsync::OnceLock<Option<f64>> = pgsync::OnceLock::new();
    *T.get_or_init(|| {
        let v = gravity_driver::env::os("PGRUST_GRAVITY_MISEST")?;
        v.to_str()?.trim().parse::<f64>().ok().filter(|q| q.is_finite() && *q >= 1.0)
    })
}
