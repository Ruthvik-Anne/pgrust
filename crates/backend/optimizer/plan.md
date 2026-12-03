# Full-Scale Super-Advanced Optimizer Plan (`crates/backend/optimizer` ↔ `crates/gravity`)

**Target:** Transform `pgrust`'s planner (`crates/backend/optimizer`) and its Gravity integration (`crates/gravity/*`, `pgrc_scan`) into a **runtime-adaptive, feedback-driven, columnar-aware, hypergraph & WCOJ optimizer**—while preserving 100% PostgreSQL 18.6 semantic and error-order equivalence (`crates/README.md`).

**Reference spec:** [`features.md`](./features.md)

---

## Architectural Overview

Today, `standard_planner` (`plan/planner/src/lib.rs`) already runs multiple costed alternatives (e.g., `decorrelate.rs`, `unnest.rs`, `groupingsets_union.rs`) compared via `gravity_width_cost::cheaper`, and prices columnar scans via `pgrc_cost.rs` and `jsonb_stats.rs`. However, once `PlannedStmt` is emitted, execution is static.

The new architecture closes the loop between **Planning (`optimizer`)**, **Decomposition/Compilation (`gravity_decompose`, `lowerv4`, `tpde`)**, **Execution (`gravity_exec`, `gravity_driver`, `pgrc_scan`)**, and **Resource Governance (`mempolicy`, `memledger`)**:

```mermaid
flowchart LR
    SQL["Query / Parse Tree"] --> Planner["optimizer/plan/planner<br/>(DPhyp, WCOJ, Unnest, Rewrites)"]
    Feedback["Shared FeedbackStore<br/>(Selectivity, NDV, Cost Telemetry)"] --> Planner
    Mem["mempolicy::snapshot<br/>(Budget B, Pressure, Concurrency)"] --> Planner
    Planner -->|"PlannedStmt + Breaker Checkpoints + SIP Specs"| Decompose["gravity_decompose → lowerv4 → tpde"]
    Decompose --> Exec["gravity_exec / gravity_driver"]
    Exec -->|"1. SIP Bloom + [min,max]"| PgrcScan["pgrc_scan::meta + ZoneSummary"]
    Exec -->|"2. Breaker divergence (> q-error)"| Replan["Mid-Execution Adaptive Re-Plan<br/>(Role Swap / Join Switch / Width)"]
    Replan --> Decompose
    Exec -->|"3. Actual vs Est Telemetry"| Feedback
```

### Hard Engineering Invariants
1. **Error & Laziness Parity:** Rewrites, SIP filters, and adaptive switches must never evaluate a raising expression (division by zero, `int8` overflow, strict cast) on rows PostgreSQL's short-circuiting (`CASE`, `AND`/`OR`, `FILTER`, `LIMIT`) would not touch.
2. **Zero-Drop & `alloclint` Compliance:** Planner structs stay in `mcx` arenas (`!needs_drop`); Gravity runtime structures (breaker checkpoints, SIP Bloom filters, feedback snapshots) must use approved homes (`mcx`, `OpArena`, `ArenaRef`, or `memledger::Charge` / `ChargedVec`).
3. **No PG `Gather` Nodes:** Parallel plans target Gravity's morsel pool (`gwcost.rs`), never Postgres worker processes.
4. **`wasm32-wasip1` Clean:** All new planner/runtime code compiles cleanly under `wasm32-wasip1` (single-threaded / `pgsync`-safe).
5. **Kill Switches & Gradual Rollout:** Every major feature is gated behind an explicit `pgrust.*` GUC (defaulting safely during bring-up, traceable via `EXPLAIN`).

---

## Phased Implementation Plan

### Phase 0 — Foundations: Seams, Fingerprinting, Memory Bridge & Diagnostics
**Goal:** Establish clean cross-crate interfaces and observability before changing any plan shapes.

1. **GUC & Seam Plumbing (`guc_tables`, `planner_seams`, `gravity_exec`)**
   - Add GUCs:
     - `pgrust.adaptive_planner` (`off | feedback | full`, default `off` initially, then `feedback` / `full`)
     - `pgrust.cardinality_feedback` (`bool`)
     - `pgrust.sip_enabled` (`bool`)
     - `pgrust.join_enumerator` (`dp | dphyp | auto`)
     - `pgrust.wcoj_enabled` (`bool`)
     - `pgrust.adaptive_qerror_threshold` (`f64`, e.g., `10.0`)
   - Expose read-only seams from `gravity_exec` / `mempolicy` into `optimizer` (`planner_seams`) so `optimizer` never takes forbidden runtime dependencies.
2. **Canonical Predicate & Join Fingerprinting**
   - Build a deterministic, arena-allocated fingerprint module (`plan/planner/src/fingerprint.rs`) hashing normalized `(RelOid/JoinRelids, canonicalized RestrictInfo AST, collation, opno)` independent of parameter literal values or alias numbering (`Var` resolved to `(relid, attno)`).
3. **Memory-Budget Bridge (`mempolicy` ↔ `exec_sizing.rs` / `gwcost.rs`)**
   - Replace static `get_hash_memory_limit()` assumptions with a `mempolicy::snapshot`-aware budget query reflecting live headroom inside global budget `B` and current active query concurrency.
4. **Diagnostics & Plan Metadata**
   - Extend `PlannedStmt` / `ExplainState` (`commands/explain`) with `EXPLAIN (ADAPTIVE, FEEDBACK, SIP)` flags to print applied feedback multipliers, memory-pressure adjustments, SIP filter specs, and breaker re-plan events.

---

### Phase 1 — Cross-Execution Cardinality, NDV & Selectivity Feedback
**Goal:** Eliminate recurring misestimates (correlated columns, UDFs, skewed filters, `jsonb` chains) automatically across queries using `pgrust`'s single-process thread model.

1. **Process-Shared `FeedbackStore` (`crates/backend/optimizer/feedback` or `plan/planner/src/feedback.rs`)**
   - Thread-safe, bounded, lock-striped hash table (TinyLFU/LRU admission, hard byte cap charged to a fixed `memledger` holder, `wasm32`-safe).
   - Stores per-fingerprint EMA-smoothed `(est_rows, actual_rows, selectivity_corr, observed_ndv, sample_count, catalog_epoch)`.
   - Automatically invalidated on `ANALYZE`, `TRUNCATE`, DDL relcache bumps, or bulk `pgrc_am` manifest publishes past a row-churn ratio.
2. **Runtime Telemetry Capture (`gravity_exec::runner`)**
   - At statement/pipeline completion (always cheap—reading already-maintained row counters or lightweight breaker counts, not full `EXPLAIN ANALYZE` timers), emit observed `(plan_node_id / fingerprint, actual_rows, actual_ndv)` into `FeedbackStore`.
3. **Planner Integration (`clausesel.rs`, `joinrels.rs`, `selfuncs.rs`)**
   - Apply bounded, confidence-weighted correction multipliers when `sample_count >= min_samples` and `q-error` exceeds noise floor.
   - Integrate with `plancache` (`CachedPlan` / `PlanMemo`): trigger cautious re-planning when live execution consistently diverges from cached plan estimates, guarded by hysteresis + exponential backoff to avoid plan oscillation.
4. **Columnar Cache & Condition-Cache Residency Costing (`pgrc_cost.rs`)**
   - Query `pgrc_colcache` / `PartRegistry` warm-residency stats via seam so `pgrc_cost.rs` accurately prices hot memory vs. cold decompression vs. condition-cache hits.

---

### Phase 2 — Sideways Information Passing (SIP) & Runtime Filter Pushdown
**Goal:** Achieve DuckDB/ClickHouse-class star/snowflake join speedups by pushing runtime filters from join builds directly into `pgrcolumnar` and heap/index scans.

1. **Planner SIP Discovery & Costing (`joinpath.rs`, `pgrc_cost.rs`, `createplan.rs`)**
   - Identify `HashJoin`, `HashSemi`, and `HashAnti` shapes where the build side is selective (`build_rows << probe_rows`) and probe side scans `pgrcolumnar` (or large heap/index relations).
   - Model expected granule/row skip savings in `pgrc_cost.rs` so the optimizer prefers join orders that place selective dimension builds ahead of large fact probes.
   - Attach `SipProducerSpec` / `SipConsumerSpec` metadata to `Hash` and `Scan` plan nodes (or Gravity `PipelineGraph` edges).
2. **Runtime Filter Construction in `HashBuild` (`gravity_hosts`, `gravity_lowerv4`)**
   - While populating the hash table in `HashBuild`, simultaneously maintain per-key `[min, max]` bounds and build a cache-resident SIMD-friendly blocked Bloom filter (or exact bitset when `ndv` is small), allocated in `OpArena`/`Charge`.
   - Bail cleanly (skip Bloom creation) if distinct keys exceed the selectivity threshold where filtering won't pay off.
3. **Scan-Side Consumption (`pgrc_scan::meta` & `gravity_hosts`)**
   - Pass `[min, max]` into `pgrc_scan::GranuleConsult` (`ZoneSummary` / `PrunePred`) to skip entire granules before reading or decompressing columns.
   - Evaluate the SIMD Bloom filter against batch dictionary codes (`dictspace`) or decoded key vectors before materializing non-key payload columns (late materialization).
4. **Multi-Hop & Partitioned SIP Propagation**
   - Propagate transitive SIP filters across join chains (`dim1 -> dim2 -> fact`) and down through `Append` / partitioned tables.

---

### Phase 3 — Mid-Execution Adaptive Re-Planning at Gravity Breakers
**Goal:** Prevent catastrophic slowdowns on the *very first* bad execution by adapting between Gravity pipelines at materializing breakers.

1. **Breaker Checkpoints (`gravity_decompose`, `gravity_program`, `gravity_driver`)**
   - Annotate every materializing breaker (`HashBuild`, `Sort`, `HashAgg`, `Spool`) with `(estimated_rows, estimated_bytes, alt_strategy_id)`.
   - After a producer pipeline finishes (`Producers` in `gravity_exec/src/runner/producers.rs`), check actual materialized count/bytes against `pgrust.adaptive_qerror_threshold`.
2. **Dynamic `HashJoin` Role Reversal (Build ↔ Probe Swap)**
   - When an inner/outer `HashBuild` overflows its estimate and becomes larger than the expected probe relation (or threatens spill), support inverting the join direction at the breaker—or spilling cleanly while switching the downstream probe pipeline via `tpde` sub-ms re-compile.
3. **Adaptive Join Algorithm Switching (`NestedLoop` ↔ `HashJoin` ↔ `MergeJoin`)**
   - Allow plans with materialized inputs (`Material` / `Spool` / `HashBuild`) to switch between `NestedLoop` and `HashJoin` when the outer cardinality diverges drastically from estimate (e.g., planned 10 rows turns out to be 1,000,000 rows).
4. **Dynamic Parallel Width & Spill-Fanout Re-Sizing**
   - Re-evaluate `gwcost` parallel section width (`statement_width` / `GrantLease`) and `hash_choose_num_partitions` before launching downstream consumer pipelines using actual observed upstream row counts and live `mempolicy` headroom.
5. **Adaptive Zone-Walk Cutoff (`gravity_paths.rs`)**
   - If a top-k zone-ordered scan discovers high-density ties or unexpected NULL distribution in its initial granules, switch dynamically to parallel unsorted scan + bounded top-k merge.

---

### Phase 4 — Next-Generation Join Ordering (`DPhyp`), WCOJ & Eager Aggregation
**Goal:** Eliminate System-R left-deep/GEQO limitations on complex analytical queries, cyclic joins, and join-before-aggregate bottlenecks.

1. **`DPhyp` Hypergraph Join Enumerator (`plan/planner/src/dphyp.rs`)**
   - Implement Neumann/Moerkotte `DPhyp` over join hypergraphs (`SpecialJoinInfo` hyperedges + inner join edges) to generate optimal **bushy** and non-inner-join plans without `geqo` randomness, up to a configurable hypergraph edge budget.
   - Integrate with `gravity_width_cost` so parallel bushy subtrees are costed accurately.
2. **Worst-Case Optimal Join (WCOJ / Free Join) (`wcoj.rs` + `gravity_lowerv4`)**
   - Detect cyclic multi-way join subgraphs (triangles, 4-cliques, self-join cycles) where binary joins produce quadratic/cubic intermediate blowups.
   - Generate a multi-way `WcojJoin` plan node lowered to trie-indexed / hash-intersected probes in `gravity_lowerv4` / `gravity_hosts`, costed against binary `DPhyp` plans as a costed alternative.
3. **Costed Eager Aggregation & Join-Agg Commutation (`eager_agg.rs`)**
   - Push partial `GROUP BY` / `COUNT` / `SUM` / `MIN` / `MAX` below joins (expanding on `agg_algebra.rs` and `dependent.rs` groupjoin) whenever the reduction factor outweighs extra partial-aggregation cost.

---

### Phase 5 — Expanded Unnesting, Semantic Rewrites, Auto-Calibration & Guardrails
**Goal:** Maximize analytical rewrite coverage and guarantee production-grade plan stability.

1. **Expanded Unnesting & Window Optimization**
   - Extend `unnest.rs` / `decorrelate.rs` to general `LATERAL`, correlated SRFs, and disjunctive/conditional subqueries (`OR`, `CASE`, `COALESCE`) with formal laziness/error-order checks.
   - Add window filter pushdown (on `PARTITION BY` keys), compatible window-frame sort merging, and `pgrcolumnar` `sorted_by` sort elimination.
   - Replace heuristic CTE inlining with cost-based inline vs. Gravity `Spool` selection.
2. **Semantic & Algebraic Rewrites**
   - **FK-driven inner-join elimination** (`analyzejoins.rs` extension when FK + `NOT NULL` guarantees 1:1 and inner attributes are unreferenced).
   - **Constraint-driven `DISTINCT` / `GROUP BY` / `Sort` elision** via PK/unique constraints and equivalence classes.
   - **SPJG Materialized View & Rollup Matching** (matching analytical queries onto `pgrcolumnar` summary/materialized tables).
   - **Costed `OR`-to-`UNION ALL`** expansion & strengthened transitive interval contradiction elimination (`predtest.rs`).
3. **Auto-Calibrating Hardware Constants & Regression Guardrails**
   - Periodically calibrate `costsize` / `gwcost` hardware ratios from `gravity_exec` telemetry.
   - **"No-Worse-Than" Plan Guardrail:** Retain previous baseline `PlanKey` in `PlanMemo`; if a feedback-revised or adapted plan regresses in wall time or memory, automatically revert and pin the safer baseline.
   - **Explicit Plan Pinning / Hints & Differential Fuzzing:** Add operator plan-pinning hooks and wire `fuzzgen` / `sitediff` + Kani/unit tests to verify byte-identical SQL/error semantics across all rewrites.
