//! Estimate-vs-exact telemetry (PGRUST_GRAVITY_MISEST): glue between a finished pipeline and `planner_adaptive`.
//! Observe-only. Everything it needs is read after the pipeline ended; it writes one LOG line and nothing else.

use gravity_abi::breaker::Breaker;
use gravity_program::End;

use super::*;

/// The statement-bound planned rows at the end of each pipeline (`end_rows`, this statement's, not the lowering's: a
/// cached program may carry another statement's), or `None` when the knob is off (the hook then costs one `Option` test).
pub(super) fn planned(a: &Admitted) -> Option<Box<[u64]>> {
    crate::inputs::knobs::misest::threshold()?;
    Some(crate::admit::bound_all(a).iter().map(|p| p.end_rows).collect()) // alloc: Cold
}

/// After pipeline `pipeline` ran: when it ends in an aggregate breaker whose exact record count is known, score it
/// against the plan and log a line past the threshold.
pub(super) fn observe(planned: &[u64], program: &Program, pipeline: usize, exec: &Exec) {
    let (Some(limit), Some(&est), Some(p)) = (crate::inputs::knobs::misest::threshold(), planned.get(pipeline), program.pipelines.get(pipeline)) else { return };
    let End::Breaker(Breaker { slot, .. }) = p.ends_in else { return };
    if est == 0 {
        return; // the plan named no rows here: nothing to score
    }
    let Some((records, _)) = gravity_abi::breaker::Owned::counts(exec.node().slot_region(slot)) else { return };
    let Some(q) = planner_adaptive::q_error(est as f64, records as f64) else { return };
    if q >= limit {
        let dir = if (records as f64) > est as f64 { "under" } else { "over" };
        let _ = crate::with_existing_backend(|b| b.report_line(&format!("gravity: misest pipeline={pipeline} planned={est} exact={records} q={q:.1} {dir}estimated"))); // alloc: Cold
    }
}
