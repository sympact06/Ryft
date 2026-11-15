use smallvec::SmallVec;

pub const LANE_COLOR_COUNT: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Half {
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment {
    pub from_lane: u16,
    pub to_lane: u16,
    pub color: u8,
    pub half: Half,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GraphRow {
    pub node_lane: u16,
    pub node_color: u8,
    pub parent_count: u16,
    pub segments: SmallVec<[Segment; 8]>,
    pub lane_count: u16,
}

/// Assigns commits to lanes one row at a time, in topological order (children
/// before parents). Lanes never move once assigned, so a line of history keeps
/// its horizontal position for its whole length.
#[derive(Clone, Debug)]
pub struct GraphBuilder<Id> {
    lanes: Vec<Option<Id>>,
    lane_colors: Vec<u8>,
    next_color: u8,
}

impl<Id: Copy + Eq> Default for GraphBuilder<Id> {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParentLane {
    New,
    Existing,
}

impl<Id: Copy + Eq> GraphBuilder<Id> {
    pub fn new() -> Self {
        Self {
            lanes: Vec::new(),
            lane_colors: Vec::new(),
            next_color: 0,
        }
    }

    fn allocate_lane(&mut self) -> usize {
        let slot = match self.lanes.iter().position(Option::is_none) {
            Some(slot) => slot,
            None => {
                self.lanes.push(None);
                self.lane_colors.push(0);
                self.lanes.len() - 1
            }
        };
        self.lane_colors[slot] = self.next_color;
        self.next_color = (self.next_color + 1) % LANE_COLOR_COUNT;
        slot
    }

    pub fn push(&mut self, id: Id, parents: &[Id]) -> GraphRow {
        let lanes_before = self.lanes.len();
        let matching: SmallVec<[usize; 4]> = self
            .lanes
            .iter()
            .enumerate()
            .filter(|(_, lane)| **lane == Some(id))
            .map(|(ix, _)| ix)
            .collect();
        let node_lane = match matching.first() {
            Some(&lane) => lane,
            None => self.allocate_lane(),
        };

        let mut segments = SmallVec::new();
        for (ix, lane) in self.lanes.iter().enumerate() {
            if let Some(occupant) = lane {
                let to_lane = if *occupant == id { node_lane } else { ix };
                segments.push(Segment {
                    from_lane: ix as u16,
                    to_lane: to_lane as u16,
                    color: self.lane_colors[ix],
                    half: Half::Top,
                });
            }
        }

        for &converged in matching.iter().skip(1) {
            self.lanes[converged] = None;
        }
        let node_color = self.lane_colors[node_lane];

        let mut parent_lanes: SmallVec<[(usize, ParentLane); 4]> = SmallVec::new();
        match parents.split_first() {
            None => self.lanes[node_lane] = None,
            Some((first, rest)) => {
                self.lanes[node_lane] = Some(*first);
                for parent in rest {
                    let existing = self.lanes.iter().position(|lane| *lane == Some(*parent));
                    match existing {
                        Some(lane) => parent_lanes.push((lane, ParentLane::Existing)),
                        None => {
                            let lane = self.allocate_lane();
                            self.lanes[lane] = Some(*parent);
                            parent_lanes.push((lane, ParentLane::New));
                        }
                    }
                }
            }
        }

        for (ix, lane) in self.lanes.iter().enumerate() {
            if lane.is_none() {
                continue;
            }
            let color = self.lane_colors[ix];
            let straight = Segment {
                from_lane: ix as u16,
                to_lane: ix as u16,
                color,
                half: Half::Bottom,
            };
            let from_node = Segment {
                from_lane: node_lane as u16,
                to_lane: ix as u16,
                color,
                half: Half::Bottom,
            };
            if ix == node_lane {
                segments.push(straight);
                continue;
            }
            match parent_lanes
                .iter()
                .find(|(lane, _)| *lane == ix)
                .map(|(_, kind)| *kind)
            {
                Some(ParentLane::New) => segments.push(from_node),
                Some(ParentLane::Existing) => {
                    segments.push(straight);
                    segments.push(from_node);
                }
                None => segments.push(straight),
            }
        }

        let lane_count = lanes_before.max(self.lanes.len()) as u16;
        while self.lanes.last().is_some_and(Option::is_none) {
            self.lanes.pop();
            self.lane_colors.pop();
        }

        GraphRow {
            node_lane: node_lane as u16,
            node_color,
            parent_count: parents.len() as u16,
            segments,
            lane_count,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;

    fn top(from_lane: u16, to_lane: u16, color: u8) -> Segment {
        Segment {
            from_lane,
            to_lane,
            color,
            half: Half::Top,
        }
    }

    fn bottom(from_lane: u16, to_lane: u16, color: u8) -> Segment {
        Segment {
            from_lane,
            to_lane,
            color,
            half: Half::Bottom,
        }
    }

    fn row(
        node_lane: u16,
        node_color: u8,
        parent_count: u16,
        segments: &[Segment],
        lane_count: u16,
    ) -> GraphRow {
        GraphRow {
            node_lane,
            node_color,
            parent_count,
            segments: segments.iter().copied().collect(),
            lane_count,
        }
    }

    fn layout(commits: &[(u32, &[u32])]) -> Vec<GraphRow> {
        let mut builder = GraphBuilder::new();
        commits
            .iter()
            .map(|(id, parents)| builder.push(*id, parents))
            .collect()
    }

    #[test]
    fn linear_history_stays_in_lane_zero() {
        let rows = layout(&[(3, &[2]), (2, &[1]), (1, &[0]), (0, &[])]);
        assert_eq!(
            rows,
            vec![
                row(0, 0, 1, &[bottom(0, 0, 0)], 1),
                row(0, 0, 1, &[top(0, 0, 0), bottom(0, 0, 0)], 1),
                row(0, 0, 1, &[top(0, 0, 0), bottom(0, 0, 0)], 1),
                row(0, 0, 0, &[top(0, 0, 0)], 1),
            ]
        );
    }

    #[test]
    fn two_tips_sharing_a_parent_converge() {
        let rows = layout(&[(2, &[0]), (1, &[0]), (0, &[])]);
        assert_eq!(
            rows,
            vec![
                row(0, 0, 1, &[bottom(0, 0, 0)], 1),
                row(
                    1,
                    1,
                    1,
                    &[top(0, 0, 0), bottom(0, 0, 0), bottom(1, 1, 1)],
                    2
                ),
                row(0, 0, 0, &[top(0, 0, 0), top(1, 0, 1)], 2),
            ]
        );
    }

    #[test]
    fn merge_with_new_second_parent_opens_a_lane() {
        let rows = layout(&[(3, &[2, 1]), (2, &[0]), (1, &[0]), (0, &[])]);
        assert_eq!(
            rows,
            vec![
                row(0, 0, 2, &[bottom(0, 0, 0), bottom(0, 1, 1)], 2),
                row(
                    0,
                    0,
                    1,
                    &[top(0, 0, 0), top(1, 1, 1), bottom(0, 0, 0), bottom(1, 1, 1)],
                    2
                ),
                row(
                    1,
                    1,
                    1,
                    &[top(0, 0, 0), top(1, 1, 1), bottom(0, 0, 0), bottom(1, 1, 1)],
                    2
                ),
                row(0, 0, 0, &[top(0, 0, 0), top(1, 0, 1)], 2),
            ]
        );
    }

    #[test]
    fn merge_with_awaited_second_parent_joins_existing_lane() {
        let rows = layout(&[(4, &[1]), (3, &[2, 1])]);
        assert_eq!(
            rows[1],
            row(
                1,
                1,
                2,
                &[
                    top(0, 0, 0),
                    bottom(0, 0, 0),
                    bottom(1, 0, 0),
                    bottom(1, 1, 1)
                ],
                2
            )
        );
    }

    #[test]
    fn octopus_merge_opens_one_lane_per_extra_parent() {
        let rows = layout(&[(4, &[3, 2, 1]), (3, &[0]), (2, &[0]), (1, &[0]), (0, &[])]);
        assert_eq!(
            rows[0],
            row(
                0,
                0,
                3,
                &[bottom(0, 0, 0), bottom(0, 1, 1), bottom(0, 2, 2)],
                3
            )
        );
        assert_eq!(
            rows[4],
            row(0, 0, 0, &[top(0, 0, 0), top(1, 0, 1), top(2, 0, 2)], 3)
        );
    }

    #[test]
    fn two_roots_each_get_a_lane() {
        let rows = layout(&[(2, &[1]), (1, &[]), (0, &[])]);
        assert_eq!(
            rows,
            vec![
                row(0, 0, 1, &[bottom(0, 0, 0)], 1),
                row(0, 0, 0, &[top(0, 0, 0)], 1),
                row(0, 1, 0, &[], 1),
            ]
        );
    }

    #[test]
    fn criss_cross_merge() {
        let rows = layout(&[
            (5, &[3, 4]),
            (4, &[2, 1]),
            (3, &[1, 2]),
            (2, &[0]),
            (1, &[0]),
            (0, &[]),
        ]);
        assert_eq!(
            rows,
            vec![
                row(0, 0, 2, &[bottom(0, 0, 0), bottom(0, 1, 1)], 2),
                row(
                    1,
                    1,
                    2,
                    &[
                        top(0, 0, 0),
                        top(1, 1, 1),
                        bottom(0, 0, 0),
                        bottom(1, 1, 1),
                        bottom(1, 2, 2)
                    ],
                    3
                ),
                row(
                    0,
                    0,
                    2,
                    &[
                        top(0, 0, 0),
                        top(1, 1, 1),
                        top(2, 2, 2),
                        bottom(0, 0, 0),
                        bottom(1, 1, 1),
                        bottom(0, 1, 1),
                        bottom(2, 2, 2)
                    ],
                    3
                ),
                row(
                    1,
                    1,
                    1,
                    &[
                        top(0, 0, 0),
                        top(1, 1, 1),
                        top(2, 2, 2),
                        bottom(0, 0, 0),
                        bottom(1, 1, 1),
                        bottom(2, 2, 2)
                    ],
                    3
                ),
                row(
                    0,
                    0,
                    1,
                    &[
                        top(0, 0, 0),
                        top(1, 1, 1),
                        top(2, 0, 2),
                        bottom(0, 0, 0),
                        bottom(1, 1, 1)
                    ],
                    3
                ),
                row(0, 0, 0, &[top(0, 0, 0), top(1, 0, 1)], 2),
            ]
        );
    }

    #[test]
    fn freed_lane_is_reused_without_moving_other_lanes() {
        let rows = layout(&[
            (5, &[0]),
            (4, &[1]),
            (3, &[0]),
            (1, &[]),
            (2, &[0]),
            (0, &[]),
        ]);
        assert_eq!(
            rows[3],
            row(
                1,
                1,
                0,
                &[
                    top(0, 0, 0),
                    top(1, 1, 1),
                    top(2, 2, 2),
                    bottom(0, 0, 0),
                    bottom(2, 2, 2)
                ],
                3
            )
        );
        assert_eq!(
            rows[4],
            row(
                1,
                3,
                1,
                &[
                    top(0, 0, 0),
                    top(2, 2, 2),
                    bottom(0, 0, 0),
                    bottom(1, 1, 3),
                    bottom(2, 2, 2)
                ],
                3
            )
        );
        assert_eq!(
            rows[5],
            row(0, 0, 0, &[top(0, 0, 0), top(1, 0, 3), top(2, 0, 2)], 3)
        );
    }

    struct XorShift(u64);

    impl XorShift {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, bound: usize) -> usize {
            (self.next() % bound as u64) as usize
        }
    }

    fn random_dag(random: &mut XorShift, count: usize) -> Vec<Vec<usize>> {
        (0..count)
            .map(|ix| {
                let remaining = count - ix - 1;
                if remaining == 0 {
                    return Vec::new();
                }
                let parent_count = match random.below(100) {
                    0..=3 => 0,
                    4..=79 => 1,
                    80..=95 => 2,
                    _ => 3,
                }
                .min(remaining);
                let mut parents = Vec::new();
                while parents.len() < parent_count {
                    let reach = remaining.min(if random.below(10) == 0 { 60 } else { 8 });
                    let parent = ix + 1 + random.below(reach);
                    if !parents.contains(&parent) {
                        parents.push(parent);
                    }
                }
                parents
            })
            .collect()
    }

    #[test]
    fn random_dags_keep_lanes_continuous() {
        let mut random = XorShift(0x9E37_79B9_7F4A_7C15);
        for _ in 0..200 {
            let count = 50 + random.below(351);
            let dag = random_dag(&mut random, count);
            let mut builder = GraphBuilder::new();
            let mut has_children = vec![false; count];
            let mut previous: Option<GraphRow> = None;
            for (id, parents) in dag.iter().enumerate() {
                let row = builder.push(id, parents);

                let bottoms_from_node = row
                    .segments
                    .iter()
                    .filter(|segment| {
                        segment.half == Half::Bottom && segment.from_lane == row.node_lane
                    })
                    .count();
                assert_eq!(bottoms_from_node, row.parent_count as usize);

                if has_children[id] {
                    assert!(row.segments.iter().any(
                        |segment| segment.half == Half::Top && segment.to_lane == row.node_lane
                    ));
                }
                for &parent in parents {
                    has_children[parent] = true;
                }

                if let Some(previous) = &previous {
                    let mut ends: BTreeMap<u16, BTreeSet<u8>> = BTreeMap::new();
                    for segment in previous.segments.iter().filter(|s| s.half == Half::Bottom) {
                        ends.entry(segment.to_lane)
                            .or_default()
                            .insert(segment.color);
                    }
                    let mut starts: BTreeMap<u16, BTreeSet<u8>> = BTreeMap::new();
                    for segment in row.segments.iter().filter(|s| s.half == Half::Top) {
                        starts
                            .entry(segment.from_lane)
                            .or_default()
                            .insert(segment.color);
                    }
                    assert_eq!(ends, starts);
                }
                previous = Some(row);
            }
        }
    }
}
