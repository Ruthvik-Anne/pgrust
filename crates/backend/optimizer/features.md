# Advanced Planner & Adaptive Optimizer Features (`crates/backend/optimizer`)

This document outlines the target feature set to evolve `pgrust`'s query planner (`crates/backend/optimizer`) from a static PostgreSQL 18 System-R / GEQO planner into a **state-of-the-art adaptive, columnar- and Gravity-aware optimizer**.

---

## 0. Current Baseline (Already Implemented in `pgrust`)

Before adding new capabilities, note what `pgrust` already ships beyond stock PostgreSQL 18:

- **Holistic Unnesting & Decorrelation:** `plan/planner/src/unnest.rs` (Neumann BTW 2025 holistic unnesting) and `plan/planner/src/decorrelate.rs` (costed scalar-aggregate decorrelation).
- **Aggregate Algebra:** `plan/planner/src/agg_algebra.rs` (sharing base `sum`/`count`/`min`/`max` across affine expression aggregates with exact interval-arithmetic overflow guards).
- **Columnar & Zone-Walk Costing:** `path/costsize/src/pgrc_cost.rs` (257-quantile `ZoneSummary`, Bloom, and dictionary cost model) and `plan/planner/src/gravity_paths.rs` (adaptive zone-walk top-k costing).
- **Parallel Width Costing:** `plan/planner/src/gravity_width_cost.rs` and `util/pathnode/src/gwcost.rs` (per-pipeline parallel width cost model).
- **JSONB Path Statistics:** `plan/planner/src/jsonb_stats.rs` (path-level selectivity estimation for `->`, `->>`, `#>`, `#>>`, `?`, `?|`, `?&`).
- **Targeted Rewrites:** `plan/planner/src/groupkey_trim.rs` (functional-dependency `GROUP BY` trimming) and `plan/planner/src/cte_or.rs`.

**Core limitation today:** Once `standard_planner` returns a `PlannedStmt`, join orders, join algorithms, scan choices, and parallel widths are **frozen** and blind to runtime cardinalities, skew, live memory pressure, and cross-pipeline filtering.

---

## 1. Mid-Execution Adaptive Planning (Pipeline-Breaker Re-Optimization)

Because `gravity_decompose` splits queries into **pipelines separated by materializing breakers** (`HashBuild`, `Sort`, `HashAgg`, `Spool`), `pgrust` observes exact intermediate row counts and byte sizes before downstream pipelines start—and `tpde` can recompile adapted downstream pipelines in sub-milliseconds.

- [ ] **Breaker Cardinality Checkpoints:** Attach `(estimated_rows, estimated_bytes)` metadata to every pipeline breaker so `gravity_driver` / `gravity_exec` can detect `q-error` divergence (e.g., `> 10x` over/under-estimation) immediately upon breaker completion.
- [ ] **Dynamic `HashJoin` Build/Probe Role Reversal:** When the assumed-small build side exceeds the probe side's estimate (or threatens spill under `mempolicy`), dynamically invert build/probe roles before executing the probe pipeline.
- [ ] **Adaptive Join Algorithm Switching:** Support safe mid-flight switching between `NestedLoop`, `HashJoin`, and `MergeJoin` at materialization boundaries when actual cardinality invalidates the static choice.
- [ ] **Spill-Aware Partition & Fanout Re-Sizing:** Dynamically adjust hash-table partitioning / grace-hash fanout at `HashBuild` / `HashAgg` boundaries based on actual distinct-key count and tuple width rather than stale static estimates.
- [ ] **Adaptive Parallel Width Scaling:** Adjust Gravity morsel worker width (`gwcost`) at downstream section launch when an upstream breaker yields vastly fewer or more rows than planned.
- [ ] **Adaptive Scan / Index Cutoff:** Allow `gravity_paths` zone-walks or index-vs-columnar scans to bail or switch strategy cleanly when early granule/row density violates assumptions.

---

## 2. Cross-Execution Cardinality & Selectivity Feedback

Because `pgrust` runs all backends as threads in a single process, runtime observations can be shared across sessions with zero IPC.

- [ ] **Process-Shared Feedback Table:** Bounded, lock-striped/concurrent cache inside `gravity_exec` ↔ `optimizer` keyed by normalized `(relid / join_relids, canonical predicate fingerprint)` storing smoothed `(estimated_rows, actual_rows, selectivity_multiplier, sample_count)`.
- [ ] **Correlated-Column & UDF Self-Correction:** Automatically apply learned selectivity correction factors in `clausesel.rs` and `joinrels.rs` when multi-column predicates, complex expressions, or black-box UDFs consistently misestimate—without requiring manual `CREATE STATISTICS`.
- [ ] **Feedback-Driven `plancache` Re-Optimization:** Automatically mark cached plans (`CachedPlan` / `PlanMemo`) for re-planning when observed execution counts deviate significantly from plan-time assumptions, with hysteresis and exponential backoff to prevent plan thrashing.
- [ ] **Skew & NDV Calibration:** Track actual distinct-value counts and heavy-hitter skew from `HashAgg` / `HashBuild` breakers to refine `num_distinct` and `mcv` estimates for future plans.
- [ ] **Automated Extended Statistics Discovery:** Optionally promote recurring misestimated column pairs detected by the feedback loop into persistent `pg_statistic_ext` recommendations or auto-maintained statistics.

---

## 3. Sideways Information Passing (SIP) & Runtime Filter Pushdown

One of the highest-ROI analytical optimizations missing from stock PostgreSQL: passing runtime selectivity from join build sides directly down into scans.

- [ ] **Runtime Bloom Filter & Min/Max Pushdown (`HashBuild` → `pgrc_scan`):** Construct a compact SIMD-friendly Bloom filter (or exact bitset for small builds) plus `[min, max]` bounds during `HashBuild`, and pass it into probe-side scans.
- [ ] **`ZoneSummary` & Condition-Cache Integration:** Use pushed-down runtime `[min, max]` and Bloom filters inside `pgrc_scan/src/meta.rs` to skip entire `pgrcolumnar` granules before decompression or dictionary decoding.
- [ ] **Cost-Model Support for SIP:** Teach `joinpath.rs` and `pgrc_cost.rs` to credit `HashJoin` probe scans for expected SIP granule/row reduction so the optimizer favors hash-join trees that maximize early filtering.
- [ ] **Multi-Hop / Transitive SIP Propagation:** Propagate runtime filters across multi-level star and snowflake join chains (e.g., `dim1 -> fact -> dim2`) and across `Append` / partitioned probe relations.
- [ ] **Semi-Join / `IN` / `EXISTS` Runtime Bitset Pushdown:** Unify `SemiJoin` and `AntiJoin` hash builds with the same runtime filter pushdown path.

---

## 4. Next-Generation Join Ordering & WCOJ

PostgreSQL's `standard_join_search` struggles on complex analytical join graphs (high relation counts, cyclic joins, bushy trees, and `geqo` heuristic cliffs).

- [ ] **Hypergraph Join Enumeration (`DPhyp`):** Replace or augment the `geqo_threshold` fallback with `DPhyp` (connected subgraph enumeration over join hypergraphs) to handle bushy join trees, non-inner/outer/semi/anti reorderings, and hyperedges without exponential blowup on sparse schemas.
- [ ] **Worst-Case Optimal Joins (WCOJ / Free Join):** Detect cyclic multi-way join patterns (triangles, 4-cliques, graph/fraud/path queries) and generate multi-way WCOJ plans (leveraging `pgrcolumnar` sorted/indexed columns or trie-indexed hash builds) to avoid quadratic/cubic intermediate blowups of binary join trees.
- [ ] **Costed Bushy Join Trees for Gravity Parallelism:** Explicitly unlock and cost bushy parallel plans where independent subtrees execute or warm `PlanMemo` concurrently under `gravity_pool`.
- [ ] **Eager Aggregation & Join-Aggregate Commutation:** Costed pushdown of partial `GROUP BY` / `DISTINCT` / `agg` below `Join` nodes (splitting into partial + final combine phases) when pre-aggregation shrinks join inputs dramatically.

---

## 5. Expanded Subquery, CTE & Window Decorrelation

Build on `unnest.rs` and `decorrelate.rs` to eliminate remaining correlated bottlenecks that force per-row subplan execution.

- [ ] **General `LATERAL` & Multi-Column Correlated Subquery Unnesting:** Broaden `unnest.rs` to handle arbitrary `LATERAL` joins, `ROWS FROM`, and correlated set-returning functions (`unnest`, `jsonb_array_elements`).
- [ ] **Disjunctive & Conditional Subquery Decorrelation:** Safely decorrelate `EXISTS` / `NOT EXISTS` / `ANY` / scalar sublinks nested inside `OR`, `CASE`, and `COALESCE` via guard predicates / domain tables (`D`) while preserving exact PostgreSQL error/laziness semantics.
- [ ] **Window Function Optimization & Pushdown:** Push qualifying filters *below* `WindowAgg` when partitioning keys allow, merge compatible window frames sharing partition/sort prefixes into a single sort/pass, and eliminate redundant `Sort` nodes using `pgrcolumnar` `sorted_by` guarantees.
- [ ] **CTE Materialization vs. Inlining Costing:** Cost-based decision (rather than heuristic) on whether a non-recursive `WITH` CTE should be inlined (for predicate/SIP pushdown) or materialized once in a Gravity `Spool` (when shared across multiple consumers).

---

## 6. Unified Memory-Budget & Hardware-Aware Cost Modeling (`mempolicy` ↔ `costsize`)

PostgreSQL's `costsize.c` assumes static per-node `work_mem`; `pgrust` operates under a **single machine-wide memory budget `B`** (`memledger` + `mempolicy`).

- [ ] **Live Memory-Pressure Costing:** Query `mempolicy::snapshot` and active query admission state in `exec_sizing.rs` / `gravity_width_cost.rs` so the planner penalizes large concurrent `HashBuild` / `Sort` / `HashAgg` footprints when free grant-pool headroom is low, preferring streaming `MergeJoin`, smaller build sides, or spilled-safe plans.
- [ ] **Columnar Cache & Condition-Cache Residency Awareness:** Factor `pgrc_colcache` / `PartRegistry` / condition-cache residency into `pgrc_cost.rs` so warm columnar scans and cached predicate verdicts are priced accurately against B-tree/GIN index scans.
- [ ] **Auto-Calibrating Cost Constants:** Periodically calibrate `costsize` / `gwcost` hardware parameters (SIMD scan throughput, decompression cost per codec, hash probe L2/L3 cliff at `WIDE_GROUPS`, disk vs. NVMe random I/O) from actual `gravity_exec` cycle/timing telemetry.
- [ ] **Partition-Wise & Sharded Execution Costing:** Expand partition-wise join and partition-wise aggregation across heterogeneous AM mixes (`heap` + `pgrcolumnar` partitions in the same partitioned table).

---

## 7. Semantic & Algebraic Query Rewrites

- [ ] **FK-Driven Redundant Join Elimination:** Eliminate inner joins on guaranteed `NOT NULL` + foreign-key / unique relationships when the referenced table's columns are unreferenced in `SELECT`/`WHERE`/`GROUP BY` (extending `analyzejoins.rs`).
- [ ] **Constraint-Based `DISTINCT` & `GROUP BY` Simplification:** Elide redundant `DISTINCT`, `UNION` deduplication, or `Sort` nodes when unique indexes, `PRIMARY KEY`s, or predicate equalities (`x = const`) prove uniqueness or single-value invariance.
- [ ] **Materialized View & Rollup Matching (SPJG Rewrite):** Transparently rewrite analytical queries (`SELECT ... FROM fact JOIN dim GROUP BY ...`) onto matching materialized views or pre-aggregated `pgrcolumnar` summary tables when freshness/snapshot rules allow.
- [ ] **`OR`-to-`UNION ALL` / Index-Combine Costing:** Explore rewriting selective `OR` predicates across different columns/tables into `UNION ALL` (with duplicate guard) as a costed alternative when `pgrcolumnar` zone maps or distinct indexes benefit.
- [ ] **Contradiction & Implied-Constraint Propagation:** Strengthen `predtest.rs` with transitive interval propagation (`a < b AND b < 10 => a < 10`, `CHECK` constraints, and partition bounds) to prune impossible joins and `pgrcolumnar` partitions at plan time.

---

## 8. Plan Stability, Guardrails & Observability

Adaptive optimizers must never silently trade a predictable plan for an erratic regression.

- [ ] **Plan Regression Guardrails ("No-Worse-Than" Baseline):** Keep baseline plan fingerprints and historical latency/cost envelopes in `PlanMemo`; if a newly adapted or feedback-revised plan regresses significantly (or triggers OOM/spill), automatically fall back or freeze the known-good plan.
- [ ] **Bounded Planning & Re-Optimization Budgets:** Enforce strict time/memory budgets (`check_for_interrupts`, `mcx` arena caps, and `gravity_tier0_rows` compile-cost awareness) so advanced search (`DPhyp`, multi-alternative decorrelation) never dominates short OLTP queries.
- [ ] **Plan Hinting / Pinning Interface:** Structured per-query plan pinning / override mechanism (for operators debugging edge cases) integrated with `PlanMemo`.
- [ ] **Rich Diagnostics (`EXPLAIN (ADAPTIVE, FEEDBACK, SIP)`):** Surface estimated vs. actual breaker cardinalities, applied feedback multipliers, SIP filter prune rates, memory-budget scaling factors, and mid-execution re-plan events directly in `EXPLAIN` / `EXPLAIN ANALYZE`.

---

## 9. Engineering Constraints & Repo Invariants (from `docs/`, `crates/README.md`, `alloclint`, `wasm/`)

Any planner or adaptive-execution feature added here must respect `pgrust`'s standing repository invariants:

- **Strict Error & Laziness Parity (`crates/README.md`, `decorrelate.rs`, `unnest.rs`):** Observable behavior (results, SQLSTATEs, error messages) must match C PostgreSQL 18.6. Rewrites, SIP pushdowns, and adaptive re-plans must not evaluate raising expressions (e.g., division by zero, `int8` overflow, casts) on rows PostgreSQL would skip via short-circuiting (`CASE`, `AND`/`OR`, `FILTER`, `LIMIT`).
- **Zero-Drop Arenas & `alloclint` Homes (`docs/no-drop.md`, `crates/gravity/lint/alloclint/LOWER-A-ROW.md`):** Planner-side structs live in `mcx` arenas (`!needs_drop`), and any runtime structures added to `crates/gravity/*` (breaker checkpoints, SIP Bloom filters, feedback records) must allocate through an explicit memory home (`mcx::Mcx`, `ArenaRef`, `OpArena`, or `memledger::Charge` / `ChargedVec`), never untracked global-heap `Vec`/`HashMap` allocations.
- **No PostgreSQL `Gather` Nodes (`regress/isolation-overlay/README.md`):** Gravity uses its own morsel work-stealing pool (`gravity_parallel`), never PG parallel worker processes; parallel costing (`gwcost.rs`) and adaptive width scaling must target Gravity sections directly.
- **`wasm32-wasip1` Compile Cleanliness (`wasm/wasm-crate-ledger.md`):** 788/789 workspace crates must compile cleanly for `wasm32-wasip1` (`no threads` on Wasm); process-shared feedback tables or adaptive runtime hooks in planner/Gravity crates must remain `wasm32`-compatible (e.g., guarded or single-thread safe via `pgsync`).

