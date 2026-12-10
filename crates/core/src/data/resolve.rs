//! 解析 slice 之间的遮蔽关系：对一个读范围，决定每一段应该读哪个 slice。

/// 一个 slice 在 blob 偏移空间里的位置。序号大者遮住序号小者。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SliceSpan {
    pub blob_offset: u64,
    pub length: u64,
    pub object_offset: u64,
    pub seq: u64,
}

/// 读范围里的一段：从 blob 偏移 `start` 起 `len` 字节，来自第 `slice` 个 slice，
/// 对应 object 里从 `object_offset` 开始的位置。没有被任何段覆盖的部分是稀疏零。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment {
    pub start: u64,
    pub len: u64,
    pub slice: usize,
    pub object_offset: u64,
}

pub fn resolve(slices: &[SliceSpan], start: u64, end: u64) -> Vec<Segment> {
    let mut order: Vec<usize> = (0..slices.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(slices[i].seq));

    let mut segments = Vec::new();
    let mut uncovered = vec![(start, end)];
    for i in order {
        if uncovered.is_empty() {
            break;
        }
        let s = &slices[i];
        let (s_start, s_end) = (s.blob_offset, s.blob_offset + s.length);
        let mut still = Vec::new();
        for (a, b) in uncovered {
            let lo = a.max(s_start);
            let hi = b.min(s_end);
            if lo < hi {
                segments.push(Segment {
                    start: lo,
                    len: hi - lo,
                    slice: i,
                    object_offset: s.object_offset + (lo - s_start),
                });
                if a < lo {
                    still.push((a, lo));
                }
                if hi < b {
                    still.push((hi, b));
                }
            } else {
                still.push((a, b));
            }
        }
        uncovered = still;
    }
    segments.sort_by_key(|s| s.start);
    segments
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn later_slice_hides_earlier_one() {
        let slices = [
            SliceSpan {
                blob_offset: 0,
                length: 10,
                object_offset: 0,
                seq: 1,
            },
            SliceSpan {
                blob_offset: 4,
                length: 2,
                object_offset: 100,
                seq: 2,
            },
        ];
        let segs = resolve(&slices, 0, 10);
        assert_eq!(
            segs,
            vec![
                Segment {
                    start: 0,
                    len: 4,
                    slice: 0,
                    object_offset: 0
                },
                Segment {
                    start: 4,
                    len: 2,
                    slice: 1,
                    object_offset: 100
                },
                Segment {
                    start: 6,
                    len: 4,
                    slice: 0,
                    object_offset: 6
                },
            ]
        );
    }

    #[test]
    fn holes_are_not_covered() {
        let slices = [SliceSpan {
            blob_offset: 5,
            length: 2,
            object_offset: 0,
            seq: 1,
        }];
        let segs = resolve(&slices, 0, 10);
        assert_eq!(
            segs,
            vec![Segment {
                start: 5,
                len: 2,
                slice: 0,
                object_offset: 0
            }]
        );
    }

    #[test]
    fn range_is_clipped() {
        let slices = [SliceSpan {
            blob_offset: 0,
            length: 100,
            object_offset: 7,
            seq: 1,
        }];
        let segs = resolve(&slices, 10, 20);
        assert_eq!(
            segs,
            vec![Segment {
                start: 10,
                len: 10,
                slice: 0,
                object_offset: 17
            }]
        );
    }

    fn span() -> impl Strategy<Value = (u64, u64)> {
        (0u64..40, 1u64..15)
    }

    proptest! {
        /// 与最朴素的做法比较：按序号从小到大依次涂到数组上。
        #[test]
        fn equals_painting_in_seq_order(
            spans in prop::collection::vec(span(), 0..8),
            start in 0u64..30,
            len in 0u64..30,
        ) {
            let slices: Vec<SliceSpan> = spans
                .iter()
                .enumerate()
                .map(|(i, (o, l))| SliceSpan {
                    blob_offset: *o,
                    length: *l,
                    object_offset: i as u64 * 1000,
                    seq: i as u64 + 1,
                })
                .collect();
            let end = start + len;

            // 朴素做法：每个位置记录最后一个覆盖它的 slice 以及该位置对应的 object 偏移。
            let mut painted: Vec<Option<(usize, u64)>> = vec![None; 100];
            for (i, s) in slices.iter().enumerate() {
                for p in s.blob_offset..s.blob_offset + s.length {
                    painted[p as usize] = Some((i, s.object_offset + (p - s.blob_offset)));
                }
            }
            let mut from_segments: Vec<Option<(usize, u64)>> = vec![None; 100];
            for seg in resolve(&slices, start, end) {
                for k in 0..seg.len {
                    let slot = &mut from_segments[(seg.start + k) as usize];
                    prop_assert!(slot.is_none(), "段重叠");
                    *slot = Some((seg.slice, seg.object_offset + k));
                }
            }
            for p in start..end {
                prop_assert_eq!(from_segments[p as usize], painted[p as usize], "位置 {}", p);
            }
            for p in (0..start).chain(end..100) {
                prop_assert!(from_segments[p as usize].is_none(), "越界位置 {}", p);
            }
        }
    }
}
