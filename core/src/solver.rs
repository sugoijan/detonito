use alloc::string::String;
use alloc::vec::Vec;

use hashbrown::HashMap;
use smallvec::SmallVec;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::analysis::{
    AnalysisConfig, CellVarId, ConstraintEquation, ConstraintProblem, ConstraintScope,
    ConstraintVariable, EquationId, build_constraints, reduce_equations_inplace,
};
use crate::analysis::{FlagSemantics, MineCountUsage};
use crate::*;

mod propagation;
mod sat_check;

// Public types

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GuessStatus {
    /// At least one forced move or flag was found; the caller should apply them.
    ForcedMovesAvailable,
    /// No forced moves exist; a guess is required.
    GuessRequired,
    /// The board state is contradictory (should not happen on a valid board).
    Contradiction,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SolverStats {
    /// Total SAT calls (phase2 + phase3 combined). Kept for backward compatibility.
    pub sat_calls: u64,
    pub elapsed_micros: u128,
    /// Cells forced safe by Phase 1 (constraint propagation).
    #[serde(default)]
    pub phase1_forced_safe: usize,
    /// Cells forced mine by Phase 1.
    #[serde(default)]
    pub phase1_forced_mines: usize,
    /// SAT calls made during Phase 2 (per-component 2-query SAT).
    #[serde(default)]
    pub phase2_sat_calls: u64,
    /// Cells forced safe by Phase 2.
    #[serde(default)]
    pub phase2_forced_safe: usize,
    /// Cells forced mine by Phase 2.
    #[serde(default)]
    pub phase2_forced_mines: usize,
    /// SAT calls made during Phase 3 (global fallback SAT).
    #[serde(default)]
    pub phase3_sat_calls: u64,
    /// Cells forced safe by Phase 3.
    #[serde(default)]
    pub phase3_forced_safe: usize,
    /// Cells forced mine by Phase 3.
    #[serde(default)]
    pub phase3_forced_mines: usize,
    /// Number of connected components evaluated in Phase 2.
    #[serde(default)]
    pub components_checked: usize,
    /// Components for which a cached solver was reused (cache hit).
    #[serde(default)]
    pub components_cache_hits: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SolverOutput {
    pub forced_safe: Vec<Coord2>,
    pub forced_mines: Vec<Coord2>,
    pub guess_status: GuessStatus,
    pub stats: SolverStats,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SolverConfig {
    pub flag_semantics: FlagSemantics,
    pub mine_count_usage: MineCountUsage,
}

impl Default for SolverConfig {
    fn default() -> Self {
        Self {
            flag_semantics: FlagSemantics::Strict,
            mine_count_usage: MineCountUsage::UseIfKnown,
        }
    }
}

#[derive(Error, Clone, Debug, PartialEq, Eq)]
pub enum SolverError {
    #[error("SAT backend error: {0}")]
    Backend(String),
    #[error("Arithmetic overflow in {0}")]
    ArithmeticOverflow(&'static str),
}

// SolveDepth controls how much work solve() does

/// Controls the cost/completeness tradeoff for a `StatefulSolver::solve()` call.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SolveDepth {
    /// Phase 1 (BFS constraint propagation) only. Microseconds; no SAT calls.
    PropagateOnly,
    /// Phases 1 + 2 + 3 - the standard mode. Returns `ForcedMovesAvailable` or
    /// `GuessRequired` based on a single pass. Used for game-loop stepping.
    UntilGuessConclusion,
    /// Exhaustive: runs phases 1 + 2 + 3, then iteratively applies forced-mine
    /// assignments to the constraint equations and re-propagates until no new
    /// cells are found. Returns the maximal set of logically forced cells
    /// reachable without an actual board reveal. Used by TUI peek.
    Exhaustive,
}

// StatefulSolver reuses per-component SAT solvers across steps

/// A solver that caches per-component `BasicSolver` instances across consecutive
/// `solve()` calls on the same game. CDCL learned clauses are preserved, and
/// previously-resolved variables are passed as additional assumptions rather than
/// requiring a full CNF rebuild.
///
/// # Cache invalidation
/// After each call, cache entries are pruned to only those whose equation-ID key
/// still matches a component in the current problem. When a component's equations
/// change structurally (new equation added, or component merges/splits), its key
/// changes and the old solver is naturally evicted via key mismatch.
///
/// Variables that shrink from equations (cells revealed safe) are NOT evicted -
/// instead they are passed as SAT assumptions via `cumulative_assignments`, which
/// keeps the old CNF valid without a rebuild.
pub struct StatefulSolver {
    cfg: SolverConfig,
    /// Key: sorted `SmallVec<[EquationId; 8]>` (component identity).
    component_cache: HashMap<SmallVec<[EquationId; 8]>, sat_check::ComponentSolverHandle>,
    /// All variable assignments (safe/mine) accumulated across `solve()` calls.
    /// Used as cumulative assumptions when reusing a cached solver so that
    /// previously-resolved variables are correctly handled by the old CNF.
    cumulative_assignments: alloc::collections::BTreeMap<CellVarId, bool>,
    /// Cells proven to be mines in a previous `solve()` call. Injected into the
    /// constraint problem before Phase 1 on the next call to amplify propagation.
    certain_mines: alloc::collections::BTreeSet<CellVarId>,
    /// Cells proven safe in a previous `solve()` call. Injected similarly.
    certain_safe: alloc::collections::BTreeSet<CellVarId>,
    /// Under `FlagSemantics::Strict`, the flags the previous call took on trust
    /// as mines. Everything above was derived assuming them, so it is discarded
    /// if one is withdrawn (see `forget_if_trusted_flags_withdrawn`).
    trusted_flags: alloc::collections::BTreeSet<CellVarId>,
}

impl StatefulSolver {
    pub fn new(cfg: SolverConfig) -> Self {
        Self {
            cfg,
            component_cache: HashMap::new(),
            cumulative_assignments: alloc::collections::BTreeMap::new(),
            certain_mines: alloc::collections::BTreeSet::new(),
            certain_safe: alloc::collections::BTreeSet::new(),
            trusted_flags: alloc::collections::BTreeSet::new(),
        }
    }

    /// Under strict semantics a flag is taken as a mine without proof, and
    /// earlier deductions (certain cells, cached solvers and their learned
    /// assumptions) rest on it. If such a flag is gone, by unflagging or by
    /// the cell having been revealed, that knowledge may be wrong, so start
    /// over. A flag on a cell this solver proved to be a mine is not "trusted"
    /// in that sense: removing it changes nothing.
    fn forget_if_trusted_flags_withdrawn(&mut self, obs: &Observation) {
        if !matches!(self.cfg.flag_semantics, FlagSemantics::Strict) {
            return;
        }
        let current_flags: alloc::collections::BTreeSet<CellVarId> = obs
            .flags
            .indexed_iter()
            .filter(|&(index, &flagged)| flagged && obs.revealed[index].is_none())
            .map(|((x, y), _)| CellVarId::from_coords(obs.size, (x as Coord, y as Coord)))
            .collect();
        let withdrawn = self
            .trusted_flags
            .iter()
            .any(|id| !current_flags.contains(id) && !self.certain_mines.contains(id));
        if withdrawn {
            self.component_cache.clear();
            self.cumulative_assignments.clear();
            self.certain_mines.clear();
            self.certain_safe.clear();
        }
        self.trusted_flags = current_flags;
    }

    /// Adds deductions from earlier calls that the caller has not acted on yet
    /// (safe cells still hidden, mines still unflagged). Without this, solving
    /// the same position twice would report "guess required" the second time,
    /// because known cells are stripped from the problem before solving.
    fn extend_with_pending_certain(
        &self,
        obs: &Observation,
        safe_ids: &mut Vec<CellVarId>,
        mine_ids: &mut Vec<CellVarId>,
    ) {
        safe_ids.extend(self.certain_safe.iter().copied());
        mine_ids.extend(
            self.certain_mines
                .iter()
                .copied()
                .filter(|id| !obs.flags[id.to_coords(obs.size).to_nd_index()]),
        );
    }

    pub fn solve(
        &mut self,
        obs: &Observation,
        depth: SolveDepth,
    ) -> core::result::Result<SolverOutput, SolverError> {
        use alloc::collections::BTreeMap;
        use web_time::Instant;

        let start = Instant::now();

        let analysis_cfg = AnalysisConfig {
            flag_semantics: self.cfg.flag_semantics,
            mine_count_usage: self.cfg.mine_count_usage,
            scope: ConstraintScope::FullBoard,
            frontier_seed_clues: Vec::new(),
        };

        self.forget_if_trusted_flags_withdrawn(obs);

        let build = build_constraints(obs, analysis_cfg);

        if !build.contradictions.is_empty() {
            return Ok(contradiction_output(start.elapsed().as_micros()));
        }

        // Invalidate certain entries for cells that are no longer hidden (already
        // revealed by a prior step). Flagged cells stay since they are still hidden.
        {
            let mut hidden_var_ids: Vec<CellVarId> =
                build.problem.variables.iter().map(|v| v.id).collect();
            hidden_var_ids.sort_unstable();
            self.certain_mines
                .retain(|id| hidden_var_ids.binary_search(id).is_ok());
            self.certain_safe
                .retain(|id| hidden_var_ids.binary_search(id).is_ok());
        }

        // A trusted flag on a cell already proven safe: the position has no
        // consistent reading.
        if matches!(self.cfg.flag_semantics, FlagSemantics::Strict)
            && build
                .problem
                .variables
                .iter()
                .any(|var| var.flagged && self.certain_safe.contains(&var.id))
        {
            return Ok(contradiction_output(start.elapsed().as_micros()));
        }

        // Prune cache entries whose equation-ID key no longer matches any current
        // component. When equations are added or components restructure, the key
        // changes and the old solver is evicted naturally here.
        // Variables that merely shrank from equations (revealed cells) are handled
        // via cumulative_assignments assumptions instead.
        self.prune_stale_cache(&build.problem);

        // Apply solver-proven assignments from previous calls to reduce the problem
        // before Phase 1 runs, enabling stronger cascade propagation.
        // BTreeSet iteration is already sorted, so collect directly to a Vec.
        let initial_problem = if !self.certain_mines.is_empty() || !self.certain_safe.is_empty() {
            let certain_mines_vec: Vec<CellVarId> = self.certain_mines.iter().copied().collect();
            let certain_safe_vec: Vec<CellVarId> = self.certain_safe.iter().copied().collect();
            build
                .problem
                .apply_prior_assignments(&certain_mines_vec, &certain_safe_vec)
        } else {
            build.problem
        };

        let board_size = obs.size;

        // Phase 1 only (PropagateOnly depth)
        if matches!(depth, SolveDepth::PropagateOnly) {
            let prop = propagation::run_propagation(&initial_problem);
            if prop.contradiction {
                return Ok(contradiction_output(start.elapsed().as_micros()));
            }

            let p1_safe = prop.forced_safe.len();
            let p1_mines = prop.forced_mines.len();
            let mut forced_safe_ids = prop.forced_safe;
            let mut forced_mines_ids = prop.forced_mines;

            self.extend_with_pending_certain(obs, &mut forced_safe_ids, &mut forced_mines_ids);
            forced_safe_ids.sort_unstable();
            forced_safe_ids.dedup();
            forced_mines_ids.sort_unstable();
            forced_mines_ids.dedup();

            let forced_safe: Vec<Coord2> = forced_safe_ids
                .iter()
                .map(|id| id.to_coords(board_size))
                .collect();
            let forced_mines: Vec<Coord2> = forced_mines_ids
                .iter()
                .map(|id| id.to_coords(board_size))
                .collect();
            let has_moves = !forced_safe.is_empty() || !forced_mines.is_empty();

            return Ok(SolverOutput {
                forced_safe,
                forced_mines,
                guess_status: if has_moves {
                    GuessStatus::ForcedMovesAvailable
                } else {
                    GuessStatus::GuessRequired
                },
                stats: SolverStats {
                    sat_calls: 0,
                    elapsed_micros: start.elapsed().as_micros(),
                    phase1_forced_safe: p1_safe,
                    phase1_forced_mines: p1_mines,
                    ..Default::default()
                },
            });
        }

        // Phase 1: Constraint propagation
        let mut all_safe_ids: Vec<CellVarId> = Vec::new();
        let mut all_mines_ids: Vec<CellVarId> = Vec::new();

        let mut total_p1_safe: usize = 0;
        let mut total_p1_mines: usize = 0;
        let mut total_sat_calls: u64 = 0;
        let mut total_p2_sat_calls: u64 = 0;
        let mut total_p2_forced_safe: usize = 0;
        let mut total_p2_forced_mines: usize = 0;
        let mut total_components_checked: usize = 0;
        let mut total_components_cache_hits: usize = 0;

        let mut current_problem = initial_problem;

        {
            let prop = propagation::run_propagation(&current_problem);
            if prop.contradiction {
                return Ok(contradiction_output(start.elapsed().as_micros()));
            }
            total_p1_safe += prop.forced_safe.len();
            total_p1_mines += prop.forced_mines.len();
            let prop_assignments = prop.assignments;
            all_safe_ids.extend_from_slice(&prop.forced_safe);
            all_mines_ids.extend_from_slice(&prop.forced_mines);

            // Phase 2: 2-query SAT per connected component (with solver cache)
            {
                let var_to_dense = propagation::build_var_to_dense(&current_problem.variables);

                let eq_by_id: BTreeMap<EquationId, &ConstraintEquation> = current_problem
                    .equations
                    .iter()
                    .map(|eq| (eq.id, eq))
                    .collect();

                for component in &current_problem.components {
                    total_components_checked += 1;

                    let mut unresolved_vars: Vec<CellVarId> = Vec::new();
                    let mut phase1_priors: Vec<(CellVarId, bool)> = Vec::new();

                    for &var_id in &component.variable_ids {
                        let raw = var_id.0 as usize;
                        let dense = if raw < var_to_dense.len() {
                            var_to_dense[raw]
                        } else {
                            usize::MAX
                        };
                        match prop_assignments.get(dense).copied().flatten() {
                            Some(value) => phase1_priors.push((var_id, value)),
                            None => unresolved_vars.push(var_id),
                        }
                    }

                    if unresolved_vars.is_empty() {
                        continue;
                    }

                    // Sort in-place so we can use binary_search for membership tests.
                    unresolved_vars.sort_unstable();

                    let result = if let Some(cached) = self
                        .component_cache
                        .get_mut(component.equation_ids.as_slice())
                    {
                        total_components_cache_hits += 1;

                        let mut phase1_ids: Vec<CellVarId> =
                            phase1_priors.iter().map(|(id, _)| *id).collect();
                        phase1_ids.sort_unstable();
                        let mut all_priors = phase1_priors;

                        // The cached CNF still has a variable for every cell
                        // the component had when it was built. Pin the ones
                        // that have since left it; a variable left free here
                        // weakens the query and hides forced cells. The board
                        // is the authority (a cell revealed by a guess or a
                        // flood fill was never "resolved" by this solver),
                        // then this solver's own earlier conclusions.
                        let strict_flags = matches!(self.cfg.flag_semantics, FlagSemantics::Strict);
                        for &var_id in &cached.all_var_ids {
                            if unresolved_vars.binary_search(&var_id).is_ok()
                                || phase1_ids.binary_search(&var_id).is_ok()
                            {
                                continue;
                            }
                            let index = var_id.to_coords(board_size).to_nd_index();
                            let known = if obs.revealed[index].is_some() {
                                Some(false)
                            } else if strict_flags && obs.flags[index] {
                                Some(true)
                            } else {
                                self.cumulative_assignments.get(&var_id).copied()
                            };
                            if let Some(is_mine) = known {
                                all_priors.push((var_id, is_mine));
                            }
                        }

                        cached.query_forced(&unresolved_vars, &all_priors)?
                    } else {
                        let component_equations: Vec<&ConstraintEquation> = component
                            .equation_ids
                            .iter()
                            .filter_map(|&eq_id| eq_by_id.get(&eq_id).copied())
                            .collect();
                        let mut handle = sat_check::ComponentSolverHandle::new(
                            &component_equations,
                            &component.variable_ids,
                        )?;
                        let result = handle.query_forced(&unresolved_vars, &phase1_priors)?;
                        self.component_cache
                            .insert(component.equation_ids.clone(), handle);
                        result
                    };

                    if result.contradiction {
                        return Ok(contradiction_output(start.elapsed().as_micros()));
                    }
                    total_p2_sat_calls += result.sat_calls;
                    total_p2_forced_safe += result.forced_safe.len();
                    total_p2_forced_mines += result.forced_mines.len();
                    total_sat_calls += result.sat_calls;
                    all_safe_ids.extend_from_slice(&result.forced_safe);
                    all_mines_ids.extend_from_slice(&result.forced_mines);
                }
                // eq_by_id and var_to_dense borrows of current_problem end here.
            }
        }

        // Post-Phase-2 Phase 1 cascade
        //
        // If Phase 2 found mines, those mines may tighten constraints in adjacent
        // components, enabling Phase 1 to propagate further without any extra SAT
        // calls. Reduce the problem once and re-run a single Phase 1 pass.
        if !all_mines_ids.is_empty() || !all_safe_ids.is_empty() {
            let mut mines_sorted = all_mines_ids.clone();
            mines_sorted.sort_unstable();
            let mut safe_sorted = all_safe_ids.clone();
            safe_sorted.sort_unstable();
            current_problem = current_problem.apply_prior_assignments(&mines_sorted, &safe_sorted);

            if !current_problem.variables.is_empty() {
                let cascade = propagation::run_propagation(&current_problem);
                if !cascade.contradiction {
                    total_p1_safe += cascade.forced_safe.len();
                    total_p1_mines += cascade.forced_mines.len();
                    all_safe_ids.extend_from_slice(&cascade.forced_safe);
                    all_mines_ids.extend_from_slice(&cascade.forced_mines);

                    // Reduce for Phase 3 using only the new cascade results - the
                    // original Phase 1+2 cells are already absent from current_problem.
                    if !cascade.forced_safe.is_empty() || !cascade.forced_mines.is_empty() {
                        let mut cascade_mines = cascade.forced_mines;
                        cascade_mines.sort_unstable();
                        let mut cascade_safe = cascade.forced_safe;
                        cascade_safe.sort_unstable();
                        current_problem =
                            current_problem.apply_prior_assignments(&cascade_mines, &cascade_safe);
                    }
                }
            }
        }

        // Phase 3: Global fallback SAT (when no forced-safe cells found yet)
        let mut p3_sat_calls: u64 = 0;
        let mut p3_forced_safe: usize = 0;
        let mut p3_forced_mines: usize = 0;

        if all_safe_ids.is_empty()
            && current_problem
                .equations
                .iter()
                .any(|eq| matches!(eq.id, EquationId::GlobalMineCount))
        {
            // After the loop, current_problem has all Phase 1+2 discoveries removed.
            // Its variables are exactly the remaining unknowns; its equations are fully
            // reduced. No explicit prior list needed - the equations encode everything.
            let mut global_unresolved: Vec<CellVarId> =
                current_problem.variables.iter().map(|v| v.id).collect();
            global_unresolved.extend_from_slice(&current_problem.unconstrained_variable_ids);
            global_unresolved.sort_unstable();
            global_unresolved.dedup();

            if !global_unresolved.is_empty() {
                let all_eqs: Vec<&ConstraintEquation> = current_problem.equations.iter().collect();

                // current_problem.equations are already fully reduced (resolved cells
                // removed, targets decremented), so no explicit priors are required.
                let result =
                    sat_check::find_forced_in_component(&all_eqs, &global_unresolved, &[])?;
                if result.contradiction {
                    return Ok(contradiction_output(start.elapsed().as_micros()));
                }
                p3_sat_calls = result.sat_calls;
                p3_forced_safe = result.forced_safe.len();
                p3_forced_mines = result.forced_mines.len();
                total_sat_calls += result.sat_calls;
                all_safe_ids.extend_from_slice(&result.forced_safe);
                all_mines_ids.extend_from_slice(&result.forced_mines);
            }
        }

        // Update cumulative assignments and certain sets.
        for &id in &all_safe_ids {
            self.cumulative_assignments.insert(id, false);
            self.certain_safe.insert(id);
        }
        for &id in &all_mines_ids {
            self.cumulative_assignments.insert(id, true);
            self.certain_mines.insert(id);
        }

        // Exhaustive loop: re-propagate after applying forced assignments
        if matches!(depth, SolveDepth::Exhaustive)
            && (!all_safe_ids.is_empty() || !all_mines_ids.is_empty())
        {
            // Use the original (pre-loop-reduction) problem as the equation base so
            // that the exhaustive loop works with the full local-clue set. The loop
            // internally reduces incrementally.
            // NOTE: current_problem is fully reduced; we need the original equations
            // for the exhaustive loop. Reconstruct by re-building from obs is expensive;
            // instead pass the accumulated safe/mines to exhaustive_propagation_loop
            // using initial_problem is no longer available. Use current_problem but
            // seed it with the already-found cells - the loop handles that gracefully.
            let (ex_safe, ex_mines) =
                exhaustive_propagation_loop(&current_problem, all_safe_ids, all_mines_ids);
            all_safe_ids = ex_safe;
            all_mines_ids = ex_mines;

            // Update cumulative assignments with exhaustive loop results too.
            for &id in &all_safe_ids {
                self.cumulative_assignments.insert(id, false);
            }
            for &id in &all_mines_ids {
                self.cumulative_assignments.insert(id, true);
            }
        }

        self.extend_with_pending_certain(obs, &mut all_safe_ids, &mut all_mines_ids);

        // Deduplicate and convert CellVarId -> Coord2
        all_safe_ids.sort_unstable();
        all_safe_ids.dedup();
        all_mines_ids.sort_unstable();
        all_mines_ids.dedup();

        let forced_safe: Vec<Coord2> = all_safe_ids
            .iter()
            .map(|id| id.to_coords(board_size))
            .collect();
        let forced_mines: Vec<Coord2> = all_mines_ids
            .iter()
            .map(|id| id.to_coords(board_size))
            .collect();

        let has_moves = !forced_safe.is_empty() || !forced_mines.is_empty();
        let guess_status = if has_moves {
            GuessStatus::ForcedMovesAvailable
        } else {
            GuessStatus::GuessRequired
        };

        Ok(SolverOutput {
            forced_safe,
            forced_mines,
            guess_status,
            stats: SolverStats {
                sat_calls: total_sat_calls,
                elapsed_micros: start.elapsed().as_micros(),
                phase1_forced_safe: total_p1_safe,
                phase1_forced_mines: total_p1_mines,
                phase2_sat_calls: total_p2_sat_calls,
                phase2_forced_safe: total_p2_forced_safe,
                phase2_forced_mines: total_p2_forced_mines,
                phase3_sat_calls: p3_sat_calls,
                phase3_forced_safe: p3_forced_safe,
                phase3_forced_mines: p3_forced_mines,
                components_checked: total_components_checked,
                components_cache_hits: total_components_cache_hits,
            },
        })
    }

    /// Remove cache entries that no longer correspond to any component in `problem`.
    /// An entry becomes stale when its equation-ID key is absent from the current
    /// component list (new equations were added, or the component restructured).
    fn prune_stale_cache(&mut self, problem: &ConstraintProblem) {
        self.component_cache.retain(|key, _| {
            problem
                .components
                .iter()
                .any(|c| c.equation_ids.as_slice() == key.as_slice())
        });
    }
}

// Clone + Debug for StatefulSolver

/// Cloning discards the component cache and cumulative assignments.
/// Returns a fresh solver with the same config.
impl Clone for StatefulSolver {
    fn clone(&self) -> Self {
        Self::new(self.cfg.clone())
    }
}

impl core::fmt::Debug for StatefulSolver {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StatefulSolver")
            .field("cfg", &self.cfg)
            .field("cache_entries", &self.component_cache.len())
            .finish()
    }
}

// Exhaustive propagation loop (used by SolveDepth::Exhaustive)

/// After phases 1+2+3 have found initial forced assignments, iteratively apply
/// those assignments to a copy of the constraint equations and re-run Phase 1
/// propagation until no new cells are found.
///
/// Returns the extended (safe, mines) lists including all exhaustive discoveries.
fn exhaustive_propagation_loop(
    problem: &ConstraintProblem,
    initial_safe: Vec<CellVarId>,
    initial_mines: Vec<CellVarId>,
) -> (Vec<CellVarId>, Vec<CellVarId>) {
    use alloc::collections::BTreeSet;

    // Work on a mutable copy of the local equations (exclude GlobalMineCount
    // since it references unconstrained cells and complicates propagation).
    let mut equations: Vec<ConstraintEquation> = problem
        .equations
        .iter()
        .filter(|eq| !matches!(eq.id, EquationId::GlobalMineCount))
        .cloned()
        .collect();

    let mut all_safe = initial_safe;
    let mut all_mines = initial_mines;

    // Apply the initial forced assignments.
    reduce_equations(&mut equations, &all_safe, &all_mines);

    // Maintain the resolved set incrementally across iterations.
    let mut resolved: BTreeSet<CellVarId> =
        all_safe.iter().chain(all_mines.iter()).copied().collect();

    loop {
        let temp_vars: Vec<ConstraintVariable> = problem
            .variables
            .iter()
            .filter(|v| !resolved.contains(&v.id))
            .cloned()
            .collect();

        if temp_vars.is_empty() {
            break;
        }

        let temp_problem = ConstraintProblem {
            variables: temp_vars,
            equations: equations.clone(),
            components: Vec::new(),
            unconstrained_variable_ids: Vec::new(),
        };

        let prop = propagation::run_propagation(&temp_problem);
        if prop.contradiction || (prop.forced_safe.is_empty() && prop.forced_mines.is_empty()) {
            break;
        }

        resolved.extend(
            prop.forced_safe
                .iter()
                .chain(prop.forced_mines.iter())
                .copied(),
        );
        reduce_equations(&mut equations, &prop.forced_safe, &prop.forced_mines);
        all_safe.extend_from_slice(&prop.forced_safe);
        all_mines.extend_from_slice(&prop.forced_mines);
    }

    (all_safe, all_mines)
}

fn contradiction_output(elapsed_micros: u128) -> SolverOutput {
    SolverOutput {
        forced_safe: Vec::new(),
        forced_mines: Vec::new(),
        guess_status: GuessStatus::Contradiction,
        stats: SolverStats {
            sat_calls: 0,
            elapsed_micros,
            ..Default::default()
        },
    }
}

/// Remove `safe_ids` and `mine_ids` from each equation's variable list,
/// decrementing the target for each mine removed. Equations that become empty
/// are dropped. Sorts copies of the slices and delegates to [`reduce_equations_inplace`].
fn reduce_equations(
    equations: &mut Vec<ConstraintEquation>,
    safe_ids: &[CellVarId],
    mine_ids: &[CellVarId],
) {
    if safe_ids.is_empty() && mine_ids.is_empty() {
        return;
    }
    let mut safe_sorted = safe_ids.to_vec();
    safe_sorted.sort_unstable();
    let mut mine_sorted = mine_ids.to_vec();
    mine_sorted.sort_unstable();
    reduce_equations_inplace(equations, &safe_sorted, &mine_sorted);
}

// Tests

#[cfg(test)]
mod tests {
    use super::*;
    use ndarray::Array2;

    /// Regression test for safe/mine argument order in `apply_prior_assignments`.
    ///
    /// In this 5x1 scenario, swapping safe/mine prior arguments would incorrectly
    /// force the mine at (3,0) to appear in `forced_safe` on step 2.
    #[test]
    fn stateful_solver_does_not_mark_mine_as_safe_across_steps() {
        let mut solver = StatefulSolver::new(SolverConfig::default());

        // Step 1: only (0,0) revealed, clue=0. Neighbors of (0,0) in 5x1 = {(1,0)}.
        // Phase 1 forces (1,0) safe; no mine identified yet.
        let rev1 = Array2::from_shape_vec([5, 1], vec![Some(0u8), None, None, None, None]).unwrap();
        let flags = Array2::from_elem([5, 1], false);
        let obs1 = Observation::new((5, 1), Some(1), rev1, flags.clone()).unwrap();

        let out1 = solver
            .solve(&obs1, SolveDepth::UntilGuessConclusion)
            .unwrap();
        assert!(
            out1.forced_safe.contains(&(1, 0)),
            "step 1 should force (1,0) safe from the clue=0 equation"
        );

        // Step 2: (2,0) is now also revealed (clue=1), but (1,0) is still hidden.
        // `certain_safe` from step 1 contains (1,0).  The solver must remove (1,0)
        // as a safe prior without decrementing the equation target.
        let rev2 =
            Array2::from_shape_vec([5, 1], vec![Some(0u8), None, Some(1u8), None, None]).unwrap();
        let obs2 = Observation::new((5, 1), Some(1), rev2, flags).unwrap();

        let out2 = solver
            .solve(&obs2, SolveDepth::UntilGuessConclusion)
            .unwrap();

        assert!(
            !out2.forced_safe.contains(&(3, 0)),
            "mine at (3,0) must not appear in forced_safe; swapped safe/mine args in \
             apply_prior_assignments would decrement the equation target for the safe \
             prior (1,0), reducing ((3,0))=1 to ((3,0))=0 and falsely forcing the \
             mine as safe"
        );
        assert!(
            out2.forced_mines.contains(&(3, 0)),
            "mine at (3,0) should be identified as forced_mine"
        );
    }

    fn observation(
        size: Coord2,
        mine_count: Option<CellCount>,
        revealed: Vec<Option<u8>>,
        flagged: &[Coord2],
    ) -> Observation {
        // Row-major input for readability; the arrays are indexed [x, y].
        let (width, height) = (usize::from(size.0), usize::from(size.1));
        let revealed = Array2::from_shape_fn([width, height], |(x, y)| revealed[y * width + x]);
        let mut flags = Array2::from_elem([width, height], false);
        for &coords in flagged {
            flags[coords.to_nd_index()] = true;
        }
        Observation::new(size, mine_count, revealed, flags).unwrap()
    }

    #[test]
    fn repeated_solve_keeps_reporting_unapplied_deductions() {
        let mut solver = StatefulSolver::new(SolverConfig::default());
        let obs = observation((5, 1), None, vec![Some(0), None, None, None, None], &[]);

        let first = solver
            .solve(&obs, SolveDepth::UntilGuessConclusion)
            .unwrap();
        let second = solver
            .solve(&obs, SolveDepth::UntilGuessConclusion)
            .unwrap();

        assert_eq!(first.forced_safe, vec![(1, 0)]);
        assert_eq!(second.forced_safe, first.forced_safe);
        assert_eq!(second.guess_status, GuessStatus::ForcedMovesAvailable);
    }

    #[test]
    fn flagged_proven_mines_are_not_reported_again() {
        let mut solver = StatefulSolver::new(SolverConfig::default());
        // [1, ?]: the only neighbour of the clue is a mine.
        let unflagged = observation((2, 1), None, vec![Some(1), None], &[]);
        let flagged = observation((2, 1), None, vec![Some(1), None], &[(1, 0)]);

        let first = solver
            .solve(&unflagged, SolveDepth::UntilGuessConclusion)
            .unwrap();
        let second = solver
            .solve(&flagged, SolveDepth::UntilGuessConclusion)
            .unwrap();

        assert_eq!(first.forced_mines, vec![(1, 0)]);
        assert!(second.forced_mines.is_empty());
        assert_eq!(second.guess_status, GuessStatus::GuessRequired);
    }

    #[test]
    fn withdrawing_a_wrong_flag_discards_what_was_derived_from_it() {
        let mut solver = StatefulSolver::new(SolverConfig::default());
        // [?, 1, ?] with the mine really at (2,0) and a wrong flag on (0,0).
        let wrong_flag = observation((3, 1), None, vec![None, Some(1), None], &[(0, 0)]);
        let no_flag = observation((3, 1), None, vec![None, Some(1), None], &[]);

        let poisoned = solver
            .solve(&wrong_flag, SolveDepth::UntilGuessConclusion)
            .unwrap();
        assert_eq!(poisoned.forced_safe, vec![(2, 0)]);

        let after_unflag = solver
            .solve(&no_flag, SolveDepth::UntilGuessConclusion)
            .unwrap();

        assert!(after_unflag.forced_safe.is_empty());
        assert!(after_unflag.forced_mines.is_empty());
        assert_eq!(after_unflag.guess_status, GuessStatus::GuessRequired);
    }

    #[test]
    fn flag_on_a_proven_safe_cell_is_a_contradiction() {
        let mut solver = StatefulSolver::new(SolverConfig::default());
        let plain = observation((5, 1), None, vec![Some(0), None, None, None, None], &[]);
        let flagged = observation(
            (5, 1),
            None,
            vec![Some(0), None, None, None, None],
            &[(1, 0)],
        );

        solver
            .solve(&plain, SolveDepth::UntilGuessConclusion)
            .unwrap();
        let out = solver
            .solve(&flagged, SolveDepth::UntilGuessConclusion)
            .unwrap();

        assert_eq!(out.guess_status, GuessStatus::Contradiction);
    }

    #[test]
    fn component_without_models_is_a_contradiction_not_forced_moves() {
        // x0 + x1 = 1, x1 + x2 = 1, x0 + x2 = 1 has no 0/1 solution, though
        // each equation is fine on its own.
        let ids = [CellVarId(0), CellVarId(1), CellVarId(2)];
        let equation = |clue: Coord2, a: usize, b: usize| ConstraintEquation {
            id: EquationId::LocalClue(clue),
            variable_ids: [ids[a], ids[b]].into_iter().collect(),
            target_mines: 1,
        };
        let equations = [
            equation((0, 0), 0, 1),
            equation((1, 0), 1, 2),
            equation((2, 0), 0, 2),
        ];
        let equation_refs: Vec<&ConstraintEquation> = equations.iter().collect();

        let result = sat_check::find_forced_in_component(&equation_refs, &ids, &[]).unwrap();

        assert!(result.contradiction);
        assert!(result.forced_safe.is_empty());
        assert!(result.forced_mines.is_empty());
    }

    #[test]
    fn phase3_deduplicates_unresolved_variables_before_sat_queries() {
        // 2x1 board, no revealed clues, known total mines = 1.
        // This produces only a global equation {x0, x1} = 1 and no local equations,
        // so both variables are unconstrained and phase 3 runs.
        let revealed = Array2::from_shape_vec([2, 1], vec![None, None]).unwrap();
        let flags = Array2::from_elem([2, 1], false);
        let obs = Observation::new((2, 1), Some(1), revealed, flags).unwrap();

        let mut solver = StatefulSolver::new(SolverConfig::default());
        let out = solver
            .solve(&obs, SolveDepth::UntilGuessConclusion)
            .unwrap();

        assert_eq!(out.guess_status, GuessStatus::GuessRequired);
        assert_eq!(
            out.stats.phase3_sat_calls, 4,
            "phase 3 should query each unresolved variable once (2 vars x 2 SAT queries)"
        );
        assert_eq!(out.stats.sat_calls, 4);
    }
}
