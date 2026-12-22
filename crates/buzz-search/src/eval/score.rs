//! Scoring ranks: the per-probe measures, their means, and bootstrap
//! intervals of the difference between two engines.

use std::collections::BTreeMap;

use rand::{rngs::StdRng, RngExt, SeedableRng};

use super::probes::{EventId, Shape};

/// Hits a probe asks for, which is what a client fetches per page. A target
/// past them is a miss.
pub const RANK_LIMIT: u32 = 60;

/// Bootstrap resamples behind each interval.
pub const RESAMPLES: usize = if cfg!(test) { 200 } else { 2_000 };

/// A measure of one probe, from the target's rank. `None` is a miss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Measure {
    /// 1 / rank, so its mean is the MRR.
    ReciprocalRank,
    /// Whether the target is first.
    Top1,
    /// Whether the target is in the first three.
    Top3,
    /// Whether the target was returned at all.
    Recall60,
}

impl Measure {
    pub(super) fn of(self, rank: Option<u32>) -> f64 {
        let Some(rank) = rank.filter(|rank| (1..=RANK_LIMIT).contains(rank)) else {
            return 0.0;
        };
        let within = |limit| if rank <= limit { 1.0 } else { 0.0 };
        match self {
            Self::ReciprocalRank => 1.0 / f64::from(rank),
            Self::Top1 => within(1),
            Self::Top3 => within(3),
            Self::Recall60 => within(RANK_LIMIT),
        }
    }
}

/// One value per message and shape. A message drawn for a shape more than
/// once counts once, as the mean of its values.
#[derive(Debug, Default)]
pub(super) struct ByMessage(BTreeMap<EventId, BTreeMap<Shape, (f64, u32)>>);

impl ByMessage {
    pub(super) fn add(&mut self, message: EventId, shape: Shape, value: f64) {
        let entry = self
            .0
            .entry(message)
            .or_default()
            .entry(shape)
            .or_insert((0.0, 0));
        entry.0 += value;
        entry.1 += 1;
    }

    /// The mean over `shapes`, each weighted the same however many messages
    /// it has. `None` if a shape has no value.
    pub(super) fn mean(&self, shapes: &[Shape]) -> Option<f64> {
        equal_weight_mean(self.of(shapes).iter(), shapes.len())
    }

    /// [`ByMessage::mean`] with its 95% interval. The interval resamples
    /// messages rather than values, because one message's values in several
    /// shapes are not independent.
    pub(super) fn interval(&self, shapes: &[Shape], seed: u64) -> Option<(f64, [f64; 2])> {
        let messages = self.of(shapes);
        let mean = equal_weight_mean(messages.iter(), shapes.len())?;
        let mut rng = StdRng::seed_from_u64(seed);
        let mut means: Vec<f64> = (0..RESAMPLES)
            .filter_map(|_| {
                let drawn =
                    (0..messages.len()).map(|_| &messages[rng.random_range(0..messages.len())]);
                // A resample can miss a small shape, and then has no mean.
                equal_weight_mean(drawn, shapes.len())
            })
            .collect();
        means.sort_by(f64::total_cmp);
        Some((
            mean,
            [percentile(&means, 0.025)?, percentile(&means, 0.975)?],
        ))
    }

    /// Each message's values, by the index of their shape in `shapes`.
    fn of(&self, shapes: &[Shape]) -> Vec<Vec<(usize, f64)>> {
        self.0
            .values()
            .map(|values| {
                shapes
                    .iter()
                    .enumerate()
                    .filter_map(|(index, shape)| {
                        let (sum, count) = values.get(shape)?;
                        Some((index, sum / f64::from(*count)))
                    })
                    .collect::<Vec<_>>()
            })
            .filter(|values| !values.is_empty())
            .collect()
    }
}

/// The mean of the per-shape means, or `None` if a shape has no value.
fn equal_weight_mean<'a>(
    messages: impl Iterator<Item = &'a Vec<(usize, f64)>>,
    shapes: usize,
) -> Option<f64> {
    let mut totals = vec![(0.0, 0u32); shapes];
    for (shape, value) in messages.flatten() {
        totals[*shape].0 += value;
        totals[*shape].1 += 1;
    }
    if totals.is_empty() || totals.iter().any(|(_, count)| *count == 0) {
        return None;
    }
    let sum: f64 = totals
        .iter()
        .map(|(sum, count)| sum / f64::from(*count))
        .sum();
    Some(sum / shapes as f64)
}

/// `wins` out of `of` as a share, with its 95% Wilson interval. `None`
/// without any.
pub(super) fn wilson(wins: u32, of: u32) -> Option<(f64, [f64; 2])> {
    const Z: f64 = 1.959_964;
    if of == 0 {
        return None;
    }
    let n = f64::from(of);
    let share = f64::from(wins) / n;
    let scale = 1.0 + Z * Z / n;
    let center = (share + Z * Z / (2.0 * n)) / scale;
    let half = Z * (share * (1.0 - share) / n + Z * Z / (4.0 * n * n)).sqrt() / scale;
    Some((share, [center - half, center + half]))
}

/// The nearest-rank `quantile` of `sorted`.
fn percentile(sorted: &[f64], quantile: f64) -> Option<f64> {
    let last = sorted.len().checked_sub(1)?;
    sorted
        .get((quantile * last as f64).round() as usize)
        .copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u32) -> EventId {
        let mut id = [0; 32];
        id[..4].copy_from_slice(&n.to_be_bytes());
        EventId(id)
    }

    #[test]
    fn measures_follow_the_rank() {
        let of = |rank| {
            [
                Measure::ReciprocalRank,
                Measure::Top1,
                Measure::Top3,
                Measure::Recall60,
            ]
            .map(|measure| measure.of(rank))
        };
        assert_eq!(of(Some(1)), [1.0, 1.0, 1.0, 1.0]);
        assert_eq!(of(Some(2)), [0.5, 0.0, 1.0, 1.0]);
        assert_eq!(of(Some(4)), [0.25, 0.0, 0.0, 1.0]);
        assert_eq!(of(Some(60)), [1.0 / 60.0, 0.0, 0.0, 1.0]);
        for miss in [Some(61), Some(0), None] {
            assert_eq!(of(miss), [0.0; 4]);
        }
    }

    #[test]
    fn shapes_weigh_the_same_however_many_messages_they_have() {
        let mut values = ByMessage::default();
        for n in 0..90 {
            values.add(id(n), Shape::Rare2, 0.0);
        }
        for n in 100..110 {
            values.add(id(n), Shape::Url, 1.0);
        }
        assert_eq!(values.mean(&[Shape::Rare2, Shape::Url]), Some(0.5));
        assert!(values.mean(&[Shape::Rare2, Shape::Stem]).is_none());
        assert!(ByMessage::default().interval(&[Shape::Rare2], 1).is_none());
    }

    #[test]
    fn a_message_drawn_twice_counts_once() {
        let mut values = ByMessage::default();
        for _ in 0..9 {
            values.add(id(1), Shape::Rare2, 1.0);
        }
        values.add(id(2), Shape::Rare2, 0.0);
        assert_eq!(values.mean(&[Shape::Rare2]), Some(0.5));
    }

    #[test]
    fn a_win_rate_has_its_wilson_interval() {
        let low = |wins, of| wilson(wins, of).unwrap().1[0];
        assert!((low(21, 30) - 0.521).abs() < 1e-3);
        assert!((low(20, 30) - 0.488).abs() < 1e-3);
        let (share, [low, high]) = wilson(1, 1).unwrap();
        assert!(share == 1.0 && low > 0.2 && (high - 1.0).abs() < 1e-9);
        assert!(wilson(0, 0).is_none());
    }

    #[test]
    fn the_interval_holds_the_mean_and_narrows_with_messages() {
        let interval = |messages: u32| {
            let mut values = ByMessage::default();
            for n in 0..messages {
                values.add(id(n), Shape::Rare2, f64::from(n % 2));
            }
            let (mean, [low, high]) = values.interval(&[Shape::Rare2], 3).unwrap();
            assert!(low < mean && mean < high, "{low} {mean} {high}");
            high - low
        };
        // The 95% interval of a proportion of one half: 2 × 1.96 × 0.5 / √n.
        assert!((interval(100) - 0.196).abs() < 0.03);
        assert!((interval(1_600) - 0.049).abs() < 0.01);
    }
}
