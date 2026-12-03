# Super-Advanced Optimizer Engineering Tasks (`tasks.md`)

**Plan reference:** [`plan.md`](./plan.md) | **Feature checklist:** [`features.md`](./features.md)

Every task must preserve PostgreSQL 18.6 observable semantics & error order (`crates/README.md`), obey `mcx` zero-drop / `alloclint` memory homes (`LOWER-A-ROW.md`), avoid PG `Gather` nodes, and compile cleanly for `wasm32-wasip1`.

---

## Phase 0 — Foundations, Seams, Fingerprinting & Diagnostics

- [ ] **T0.1 — Planner & Adaptive Execution GUCs**
  - **Files:** `crates/backend/utils/misc/guc_tables/src/tables.rs`, `crates/backend/utils/misc/guc_seams/src/lib.rs`, `crates/backend/optimizer/plan/planner/src/lib.rs`
  - **Work:** Add `pgrust.adaptive_planner` (`off|feedback|full`), `pgrust.cardinality_feedback`, `pgrust.sip_enabled`, `pgrust.join_enumerator` (`dp|dphyp|auto`), `pgrust.wcoj_enabled`, and `pgrust.adaptive_qerror_threshold`.
  - **Gate:** GUC unit tests + `--describe-config` / `pg_settings` parity check.

- [ ] **T0.2 — Canonical Predicate & Join Fingerprinting (`fingerprint.rs`)**
  - **Files:** `crates/backend/optimizer/plan/planner/src/fingerprint.rs` (new), `crates/backend/optimizer/plan/planner/src/lib.rs`
  - **Work:** Implement `!needs_drop` arena-allocated canonical hashing for `(RelOid / Relids set, normalized RestrictInfo AST, collation, opno)` stripping parameter literal values and local `Var.varno` offsets.
  - **Gate:** Unit tests proving identical fingerprints across renamed aliases, commuted `=`/`<` operands, and differing parameter constants.

- [ ] **T0.3 — Live `mempolicy` Pressure Seam into `costsize` & `gwcost`**
  - **Files:** `crates/_support/mempolicy/src/snapshot.rs`, `crates/backend/optimizer/path/costsize/src/exec_sizing.rs`, `crates/backend/optimizer/util/pathnode/src/gwcost.rs`, `crates/backend/optimizer/plan/planner_seams/src/lib.rs`
  - **Work:** Expose current grant-pool headroom and active query count from `mempolicy::snapshot` via `planner_seams`; adjust `get_hash_memory_limit()` and `hash_choose_num_partitions()` / `gwcost` spill penalties dynamically when headroom is tight.
  - **Gate:** Unit tests simulating low-headroom vs. unconstrained `mempolicy` snapshots choosing spill-safe vs. wide hash plans.

- [ ] **T0.4 — `EXPLAIN (ADAPTIVE, FEEDBACK, SIP)` Plumbing**
  - **Files:** `crates/backend/commands/explain/`, `crates/gravity/exec/src/admit/entry/explain.rs`, `instrument.rs`
  - **Work:** Add `EXPLAIN` options and render applied feedback multipliers, SIP filters, memory scaling, and breaker re-plan events cleanly without breaking existing `EXPLAIN` output when flags are omitted.
  - **Gate:** `pg_regress` `explain` tests unchanged; new `EXPLAIN (ADAPTIVE)` snapshot tests pass.

---

## Phase 1 — Cross-Execution Cardinality, NDV & Selectivity Feedback

- [ ] **T1.1 — Process-Shared Bounded `FeedbackStore`**
  - **Files:** `crates/backend/optimizer/plan/planner/src/feedback.rs` (new), `crates/_support/pgsync/`
  - **Work:** Implement a lock-striped, bounded concurrent map (TinyLFU/LRU eviction, fixed `memledger` charge, `wasm32`-compatible) storing `(fingerprint, catalog_epoch) -> (est_rows, actual_rows, ema_multiplier, obs_ndv, samples)`.
  - **Gate:** Multi-threaded concurrency/stress tests + `wasm32-wasip1` compile check + `alloclint` clean.

- [ ] **T1.2 — Runtime Row & NDV Telemetry from `gravity_exec`**
  - **Files:** `crates/gravity/exec/src/runner/execute.rs`, `crates/gravity/exec/src/runner/producers.rs`, `crates/gravity/exec/src/instrument.rs`
  - **Work:** Collect per-breaker / per-scan actual row counts and hash-table NDV at statement completion (zero hot-path overhead) and record into `FeedbackStore`.
  - **Gate:** Overhead benchmark (`pgbench` / OLTP microbench ≤ 1% regression with feedback on).

- [ ] **T1.3 — Selectivity Correction in `clausesel.rs` & `joinrels.rs`**
  - **Files:** `crates/backend/optimizer/plan/planner/src/clausesel.rs`, `crates/backend/optimizer/plan/planner/src/joinrels.rs`, `crates/backend/optimizer/plan/planner/src/costsize.rs`
  - **Work:** Apply smoothed feedback multipliers when `samples >= min_samples` and divergence exceeds threshold; handle multi-column correlation and UDF predicates safely.
  - **Gate:** Correlated-column and skewed-join test suite showing bad NestedLoop plans flipping to HashJoin on run 2+.

- [ ] **T1.4 — Catalog Epoch Invalidation & `plancache` Re-Optimization with Hysteresis**
  - **Files:** `crates/backend/utils/cache/plancache/`, `crates/backend/access/pgrcolumnar/pgrc_am/src/inval.rs`, `crates/backend/optimizer/plan/planner/src/feedback.rs`
  - **Work:** Invalidate feedback entries on `ANALYZE`, DDL, or high `pgrcolumnar` write churn; trigger `CachedPlan` re-planning with exponential backoff to prevent oscillation.
  - **Gate:** Prepared-statement oscillation test + `ANALYZE` invalidation test.

- [ ] **T1.5 — Columnar Warm-Residency & Condition-Cache Costing**
  - **Files:** `crates/backend/access/pgrcolumnar/pgrc_colcache/`, `crates/backend/optimizer/path/costsize/src/pgrc_cost.rs`, `crates/backend/optimizer/plan/planner/src/plancat.rs`
  - **Work:** Expose `PartRegistry` / `pgrc_colcache` hit/residency metrics via seam to `pgrc_cost.rs` for accurate warm vs. cold columnar scan costing.
  - **Gate:** Cost-model unit tests and index-vs-columnar plan crossover verification.

---

## Phase 2 — Sideways Information Passing (SIP) & Runtime Filter Pushdown

- [ ] **T2.1 — SIP Opportunity Detection & Costing in Planner**
  - **Files:** `crates/backend/optimizer/plan/planner/src/joinpath.rs`, `crates/backend/optimizer/path/costsize/src/pgrc_cost.rs`, `crates/backend/optimizer/plan/planner/src/createplan.rs`
  - **Work:** Annotate eligible `HashJoin` / `HashSemi` / `HashAnti` plans with `SipProducerSpec` / `SipConsumerSpec`; credit probe scans in `pgrc_cost.rs` for expected granule/row pruning.
  - **Gate:** Plan-shape tests confirming selective star-schema dimension builds attach SIP to fact probe scans.

- [ ] **T2.2 — Runtime `[min, max]` & SIMD Bloom Filter Construction in `HashBuild`**
  - **Files:** `crates/gravity/hosts/src/ops/hashjoin/`, `crates/gravity/lowerv4/src/ops/hashjoin/`, `crates/gravity/driver/src/mem/`
  - **Work:** Build cache-aligned blocked Bloom filter + `[min, max]` key summary during `HashBuild` (or exact bitset for tiny builds), allocated via `OpArena` / `Charge`, with automatic bailout when NDV exceeds selectivity cutoff.
  - **Gate:** `alloclint` clean; unit tests verifying zero false negatives and bounded false-positive rate across integer/text/dict-coded keys.

- [ ] **T2.3 — `pgrc_scan` Zone-Map & Dictionary-Code SIP Filtering**
  - **Files:** `crates/backend/access/pgrcolumnar/pgrc_scan/src/meta.rs`, `crates/backend/access/pgrcolumnar/pgrc_scan/src/scan.rs`, `crates/gravity/hosts/src/ops/scan/pgrc/`
  - **Work:** Inject runtime `[min, max]` into `GranuleConsult` (`ZoneSummary` pruning) and probe SIMD Bloom filters on dictionary codes / decoded key batches before decompressing payload columns.
  - **Gate:** End-to-end star-join benchmark + `sitediff` differential parity check (including `NULL` handling and outer/anti join semantics).

- [ ] **T2.4 — Multi-Hop & Partitioned SIP Propagation**
  - **Files:** `crates/gravity/decompose/src/`, `crates/backend/optimizer/plan/planner/src/createplan.rs`
  - **Work:** Propagate SIP filters transitively across multi-level join chains and down into `Append` / partitioned probe leaves.
  - **Gate:** Multi-table snowflake join + partitioned `pgrcolumnar` e2e test.

---

## Phase 3 — Mid-Execution Adaptive Re-Planning at Gravity Breakers

- [ ] **T3.1 — Breaker Checkpoints & Divergence Detector**
  - **Files:** `crates/gravity/decompose/src/breakers.rs`, `crates/gravity/program/src/`, `crates/gravity/exec/src/runner/producers.rs`
  - **Work:** Carry `(est_rows, est_bytes, adaptive_policy)` on pipeline descriptors; evaluate actual breaker cardinality/bytes after producer completion against `pgrust.adaptive_qerror_threshold`.
  - **Gate:** Unit tests confirming zero overhead when `q-error` is within threshold and clean trigger when exceeded.

- [ ] **T3.2 — Dynamic `HashJoin` Build/Probe Role Swap**
  - **Files:** `crates/gravity/exec/src/ops/hashjoin/`, `crates/gravity/exec/src/runner/`, `crates/gravity/lowerv4/src/ops/hashjoin/`
  - **Work:** When `HashBuild` exceeds probe estimates (or approaches spill), re-lower/compile the consumer pipeline via `tpde` with inverted build/probe roles (for inner/compatible join types) before probing begins.
  - **Gate:** Skewed/underestimated join tests verifying role swap executes without spill and matches PostgreSQL result rows byte-for-byte.

- [ ] **T3.3 — Runtime Join Algorithm Switch (`NestedLoop` ↔ `HashJoin`) & Fanout Re-Sizing**
  - **Files:** `crates/gravity/exec/src/runner/`, `crates/gravity/decompose/src/join/`, `crates/gravity/driver/src/`
  - **Work:** Support upgrading materialized `NestedLoop` inner/outer inputs into `HashBuild`/`HashJoin` on cardinality explosion, and dynamically sizing grace-hash partition fanout to match actual breaker NDV/bytes and `mempolicy` headroom.
  - **Gate:** Adversarial misestimate tests (force planner to think outer=1 row, actual=500k rows) verifying sub-second completion and exact Postgres parity.

- [ ] **T3.4 — Dynamic Parallel Width & Zone-Walk Adaptation**
  - **Files:** `crates/gravity/exec/src/inputs/knobs/width.rs`, `crates/backend/optimizer/plan/planner/src/gravity_paths.rs`, `crates/gravity/hosts/src/ops/scan/pgrc/`
  - **Work:** Re-scale Gravity section worker width after upstream breakers based on actual row counts; allow top-k zone-walks (`gravity_paths.rs`) to switch to parallel unordered scan + bounded top-k merge if initial granules saturate ties/NULLs.
  - **Gate:** `tie-ordering.md` conformance checks + throughput benchmarks.

---

## Phase 4 — Hypergraph Join Ordering (`DPhyp`), WCOJ & Eager Aggregation

- [ ] **T4.1 — `DPhyp` Connected-Subgraph Hypergraph Enumerator**
  - **Files:** `crates/backend/optimizer/plan/planner/src/dphyp.rs` (new), `crates/backend/optimizer/plan/planner/src/joinrels.rs`
  - **Work:** Implement `DPhyp` over `SpecialJoinInfo` hyperedges + inner join edges, producing bushy plans with a bounded subgraph-pair budget before falling back to `geqo`.
  - **Gate:** Join-order tests on 10–25 table star/snowflake/chain schemas + `pg_regress` join suite green.

- [ ] **T4.2 — Parallel Bushy Join Costing in `gwcost.rs`**
  - **Files:** `crates/backend/optimizer/util/pathnode/src/gwcost.rs`, `crates/backend/optimizer/plan/planner/src/gravity_width_cost.rs`
  - **Work:** Model concurrent execution / critical-path latency of independent bushy join subtrees under `gravity_pool`.
  - **Gate:** Unit & multi-join benchmark verifying bushy plans win when two large build subtrees can run concurrently.

- [ ] **T4.3 — Worst-Case Optimal Join (WCOJ / Free Join)**
  - **Files:** `crates/backend/optimizer/plan/planner/src/wcoj.rs` (new), `crates/backend/optimizer/plan/planner/src/createplan.rs`, `crates/gravity/decompose/`, `crates/gravity/lowerv4/`, `crates/gravity/hosts/`
  - **Work:** Detect cyclic join cliques (triangles, 4-cliques) in `DPhyp`, cost a `WcojJoin` path against binary join plans, and execute multi-way trie/hash intersections in Gravity.
  - **Gate:** Triangle/clique graph query benchmarks (10x–100x intermediate-row reduction vs. binary joins) + `sitediff` parity against C Postgres.

- [ ] **T4.4 — Costed Eager Aggregation Pushdown**
  - **Files:** `crates/backend/optimizer/plan/planner/src/eager_agg.rs` (new), `crates/backend/optimizer/plan/planner/src/agg_algebra.rs`, `crates/backend/optimizer/plan/planner/src/grouping.rs`
  - **Work:** Push partial `GROUP BY` + combinable aggregates (`sum`, `count`, `min`, `max`, `avg`) below joins as a costed alternative, preserving exact NULL/error semantics.
  - **Gate:** TPC-H-style join+agg plan tests + `sitediff` error-parity checks.

---

## Phase 5 — Expanded Unnesting, Semantic Rewrites, Auto-Calibration & Guardrails

- [ ] **T5.1 — General `LATERAL`, SRF & Disjunctive Subquery Decorrelation**
  - **Files:** `crates/backend/optimizer/plan/planner/src/unnest.rs`, `crates/backend/optimizer/plan/planner/src/decorrelate.rs`
  - **Work:** Extend unnesting to general `LATERAL` subqueries, correlated SRFs, and `OR`/`CASE`/`COALESCE` guarded sublinks while preserving exact PostgreSQL laziness/error semantics.
  - **Gate:** Error-order differential fuzzing (`fuzzgen` / `sitediff`) + `pg_regress` subquery suite green.

- [ ] **T5.2 — Window Pushdown, Frame Merging & Costed CTE Inline/Spool**
  - **Files:** `crates/backend/optimizer/plan/planner/src/window.rs`, `crates/backend/optimizer/plan/planner/src/cte.rs`, `crates/backend/optimizer/plan/planner/src/allpaths.rs`
  - **Work:** Push `PARTITION BY` filters below `WindowAgg`, merge compatible window sorts, elide sorts via `pgrcolumnar` `sorted_by`, and replace fixed CTE inline heuristics with costed inline-vs-`Spool` comparisons.
  - **Gate:** Window & CTE regression suites + analytical benchmarks.

- [ ] **T5.3 — Semantic Rewrites (FK Join Elimination, `DISTINCT` Elision, MV Matching, `OR`-to-`UNION ALL`, Interval Pruning)**
  - **Files:** `crates/backend/optimizer/plan/planner/src/analyzejoins.rs`, `crates/backend/optimizer/plan/planner/src/predtest.rs`, `crates/backend/optimizer/plan/planner/src/orclauses.rs`, `crates/backend/optimizer/plan/planner/src/mv_match.rs` (new)
  - **Work:** Add FK+`NOT NULL` redundant inner-join elimination, PK/unique-driven `DISTINCT`/`GROUP BY` elision, SPJG materialized-view / `pgrcolumnar` rollup matching, costed `OR`-to-`UNION ALL`, and transitive interval contradiction folding.
  - **Gate:** Differential parity tests on `pg_regress` + `sitediff` (including `NULL`s, outer joins, and deferred constraints).

- [ ] **T5.4 — Auto-Calibrating Cost Constants, Plan Pinning & Regression Guardrails**
  - **Files:** `crates/backend/optimizer/path/costsize/src/lib.rs`, `crates/gravity/exec/src/admit/memo.rs`, `crates/backend/optimizer/plan/planner/src/feedback.rs`
  - **Work:** Calibrate CPU/I/O/SIMD cost constants from `gravity_exec` telemetry; retain baseline `PlanKey` in `PlanMemo` for "no-worse-than" automatic rollback on regression; add structured plan-pinning hints.
  - **Gate:** Full `pg_regress`, `isolation`, `sitediff`, `alloclint`, `wasm-build.sh`, and PGO corpus lint (`lint-training-overlap.sh`) green.
