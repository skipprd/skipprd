/// Identity of one durable snapshot submit.
///
/// `OffsetKey.namespace` already names the table. Partition is this opaque token
/// so the host never parses table identity back out of the key. Tokens use only
/// `[a-z0-9_]` so [`crate::ingest_work::storage_partition`] cannot collapse two
/// chunks onto one Closed offset.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct SnapshotChunkId {
    range: u32,
    seq: u32,
}

/// Parallel snapshot ranges under a fixed ceiling. Not an env knob.
pub const SNAPSHOT_RANGE_PARALLELISM: usize = 8;

/// Rows per durable Arrow submit.
pub const SNAPSHOT_BATCH_ROWS: usize = 10_000;

/// Target rows per parallel range before splitting further (capped by [`SNAPSHOT_RANGE_PARALLELISM`]).
pub const SNAPSHOT_RANGE_TARGET_ROWS: u64 = 500_000;

impl SnapshotChunkId {
    pub fn new(range: u32, seq: u32) -> Self {
        Self { range, seq }
    }

    pub fn first_in_range(range: u32) -> Self {
        Self { range, seq: 0 }
    }

    pub fn next_seq(self) -> Self {
        Self {
            range: self.range,
            seq: self.seq.saturating_add(1),
        }
    }

    /// Opaque `OffsetKey.partition` token. Host must not split this string.
    pub fn partition_token(self) -> String {
        format!("c{}_{}", self.range, self.seq)
    }
}

/// Product YAML may lower the batch size; it cannot raise the code ceiling.
pub fn snapshot_batch_rows(configured: Option<usize>) -> usize {
    configured
        .unwrap_or(SNAPSHOT_BATCH_ROWS)
        .clamp(1, SNAPSHOT_BATCH_ROWS)
}

/// `(offset, len)` windows that cover `num_rows` in slices of at most `max_rows`.
pub fn snapshot_row_windows(
    num_rows: usize,
    max_rows: usize,
) -> impl Iterator<Item = (usize, usize)> {
    let max_rows = max_rows.max(1);
    let mut offset = 0usize;
    std::iter::from_fn(move || {
        if offset >= num_rows {
            return None;
        }
        let len = (num_rows - offset).min(max_rows);
        let start = offset;
        offset += len;
        Some((start, len))
    })
}

pub fn snapshot_range_count(estimated_rows: u64) -> u32 {
    let ranges = estimated_rows
        .div_ceil(SNAPSHOT_RANGE_TARGET_ROWS)
        .max(1)
        .min(SNAPSHOT_RANGE_PARALLELISM as u64);
    ranges as u32
}

/// Inclusive `min` through inclusive `max`, split into `ranges` half-open
/// intervals. The last range has `hi = None` (unbounded upper). Uses `i128`
/// so full `i64`/`u64` spans cannot overflow.
pub fn plan_integer_ranges(min: i128, max: i128, ranges: u32) -> Vec<(i128, Option<i128>)> {
    let ranges = ranges.max(1);
    if min > max || ranges == 1 {
        return vec![(min, None)];
    }
    let Some(span) = max.checked_sub(min).and_then(|s| s.checked_add(1)) else {
        return vec![(min, None)];
    };
    let ranges_i = i128::from(ranges);
    let mut out = Vec::with_capacity(ranges as usize);
    for range in 0..ranges {
        let lo = min + (i128::from(range) * span) / ranges_i;
        if range + 1 >= ranges {
            out.push((lo, None));
        } else {
            let hi = min + (i128::from(range.saturating_add(1)) * span) / ranges_i;
            out.push((lo, Some(hi)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partition_tokens_are_unique_per_range_and_seq() {
        let a = SnapshotChunkId::new(0, 0).partition_token();
        let b = SnapshotChunkId::new(0, 1).partition_token();
        let c = SnapshotChunkId::new(1, 0).partition_token();
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(b, c);
        for token in [a, b, c] {
            assert!(
                token
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "{token}"
            );
        }
    }

    #[test]
    fn row_windows_cover_without_overlap() {
        let got: Vec<(usize, usize)> = snapshot_row_windows(5, 2).collect();
        assert_eq!(got, vec![(0, 2), (2, 2), (4, 1)]);
        assert!(snapshot_row_windows(0, 10).next().is_none());
    }

    #[test]
    fn batch_rows_honour_product_yaml_under_ceiling() {
        assert_eq!(snapshot_batch_rows(None), SNAPSHOT_BATCH_ROWS);
        assert_eq!(snapshot_batch_rows(Some(1)), 1);
        assert_eq!(
            snapshot_batch_rows(Some(SNAPSHOT_BATCH_ROWS.saturating_mul(4))),
            SNAPSHOT_BATCH_ROWS
        );
    }

    #[test]
    fn range_count_caps_at_code_ceiling() {
        assert_eq!(snapshot_range_count(0), 1);
        assert_eq!(snapshot_range_count(1), 1);
        assert_eq!(snapshot_range_count(SNAPSHOT_RANGE_TARGET_ROWS), 1);
        assert_eq!(
            snapshot_range_count(SNAPSHOT_RANGE_TARGET_ROWS.saturating_add(1)),
            2
        );
        assert_eq!(
            snapshot_range_count(SNAPSHOT_RANGE_TARGET_ROWS.saturating_mul(100)),
            SNAPSHOT_RANGE_PARALLELISM as u32
        );
    }

    #[test]
    fn integer_ranges_cover_full_i64_span_without_overflow() {
        let ranges = plan_integer_ranges(i128::from(i64::MIN), i128::from(i64::MAX), 4);
        assert_eq!(ranges.len(), 4);
        assert_eq!(ranges[0].0, i128::from(i64::MIN));
        assert!(ranges[3].1.is_none());
        assert!(ranges[0].1.unwrap() > ranges[0].0);
        let u64_span = plan_integer_ranges(0, i128::from(u64::MAX), 8);
        assert_eq!(u64_span.len(), 8);
        assert_eq!(u64_span[0].0, 0);
        assert!(u64_span[7].1.is_none());
    }

    #[test]
    fn single_range_has_no_upper_bound() {
        assert_eq!(plan_integer_ranges(10, 20, 1), vec![(10, None)]);
        assert_eq!(plan_integer_ranges(20, 10, 4), vec![(20, None)]);
    }
}
