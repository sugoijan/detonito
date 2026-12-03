use super::*;

/// Random board generation with optional first-move constraints.
#[derive(Clone, Debug, PartialEq)]
pub struct RandomLayoutGenerator {
    seed: u64,
    first_move: Coord2,
    first_move_policy: FirstMovePolicy,
}

impl RandomLayoutGenerator {
    pub fn new(seed: u64, first_move: Coord2, first_move_policy: FirstMovePolicy) -> Self {
        Self {
            seed,
            first_move,
            first_move_policy,
        }
    }
}

impl LayoutGenerator for RandomLayoutGenerator {
    fn generate(self, config: GameConfig) -> MineLayout {
        use FirstMovePolicy::*;
        use rand::prelude::*;

        let total_cells = config.total_cells();

        if config.mines >= total_cells {
            if config.mines > total_cells {
                log::warn!(
                    "Layout already full, generated anyway, requested {} but only fits {}",
                    config.mines,
                    total_cells
                );
            }
            return MineLayout {
                mine_mask: Array2::from_elem(config.size.to_nd_index(), true),
                // The actual count, not the request: `safe_cell_count` and
                // friends subtract it from the cell count.
                mine_count: total_cells,
            };
        }

        let effective_policy = match self.first_move_policy {
            Random => Random,
            FirstMoveSafe | FirstMoveZero if config.mines + 1 > total_cells => {
                log::warn!("Cannot make first move safe, fallback to random");
                Random
            }
            FirstMoveSafe => FirstMoveSafe,
            FirstMoveZero if config.mines + 9 > total_cells => {
                log::warn!("Cannot make first move zero, fallback to first-move-safe");
                FirstMoveSafe
            }
            FirstMoveZero => FirstMoveZero,
        };

        let mut mine_mask: Array2<bool> = Array2::default(config.size.to_nd_index());
        let mut available_cells = match effective_policy {
            Random => total_cells,
            FirstMoveSafe => {
                mine_mask[self.first_move.to_nd_index()] = true;
                total_cells - 1
            }
            FirstMoveZero => {
                // Count the cells actually reserved: the zone is smaller than
                // 3x3 when the first move is on an edge or corner, and assuming
                // 9 would leave the last free cells unable to receive a mine.
                mine_mask[self.first_move.to_nd_index()] = true;
                let mut reserved_cells: CellCount = 1;
                for coord in mine_mask.iter_neighbors(self.first_move) {
                    mine_mask[coord.to_nd_index()] = true;
                    reserved_cells += 1;
                }
                total_cells - reserved_cells
            }
        };
        let mut placed_mines = 0;

        let mut rng = SmallRng::seed_from_u64(self.seed);
        {
            let cells = mine_mask.as_slice_mut().expect("layout should be standard");
            while placed_mines < config.mines {
                if available_cells == 0 {
                    break;
                }

                let mut place: CellCount = rng.random_range(0..available_cells);
                for (i, is_reserved) in cells.iter_mut().enumerate() {
                    let i = i as CellCount;
                    if *is_reserved {
                        place += 1;
                    }
                    if i == place {
                        *is_reserved = true;
                        placed_mines += 1;
                        available_cells -= 1;
                        break;
                    }
                }
            }
        }

        match effective_policy {
            Random => {}
            FirstMoveSafe => {
                mine_mask[self.first_move.to_nd_index()] = false;
            }
            FirstMoveZero => {
                mine_mask[self.first_move.to_nd_index()] = false;
                for coord in mine_mask.iter_neighbors(self.first_move) {
                    mine_mask[coord.to_nd_index()] = false;
                }
            }
        }

        let mine_count = mine_mask.iter().filter(|&&cell| cell).count() as CellCount;
        if mine_count != config.mines {
            log::warn!(
                "Generated mine count mismatch, actual: {}, requested: {}",
                mine_count,
                config.mines
            );
        }

        MineLayout {
            mine_mask,
            mine_count,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_start_at_corner_can_place_mines_in_every_free_cell() {
        let config = GameConfig::new((4, 4), 7);
        let mut last_cell_mined = false;

        for seed in 0..50 {
            let layout = RandomLayoutGenerator::new(seed, (0, 0), FirstMovePolicy::FirstMoveZero)
                .generate(config);

            assert_eq!(layout.mine_count(), 7);
            for coords in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                assert!(!layout[coords], "zero-start zone must stay mine-free");
            }
            last_cell_mined |= layout[(3, 3)];
        }

        assert!(last_cell_mined);
    }
}
