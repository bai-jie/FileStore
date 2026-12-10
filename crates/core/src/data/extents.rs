//! 内存里的脏缓冲：一组互不重叠、互不相邻的区间，后写的覆盖先写的。

use std::collections::BTreeMap;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Extents {
    map: BTreeMap<u64, Vec<u8>>,
}

impl Extents {
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn clear(&mut self) {
        self.map.clear();
    }

    /// 写入一段数据，与已有的重叠或相邻的区间合并。
    pub fn write(&mut self, offset: u64, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let end = offset + data.len() as u64;
        // 区间互不重叠，起点和终点都有序，所以从右往左碰到第一个够不着的就可以停。
        let touching: Vec<u64> = self
            .map
            .range(..=end)
            .rev()
            .take_while(|(start, v)| **start + v.len() as u64 >= offset)
            .map(|(start, _)| *start)
            .collect();
        let new_start = touching.last().copied().map_or(offset, |s| s.min(offset));
        let new_end = touching
            .first()
            .map(|s| *s + self.map[s].len() as u64)
            .map_or(end, |e| e.max(end));
        let mut merged = vec![0u8; (new_end - new_start) as usize];
        for start in &touching {
            let v = self.map.remove(start).unwrap();
            let at = (*start - new_start) as usize;
            merged[at..at + v.len()].copy_from_slice(&v);
        }
        let at = (offset - new_start) as usize;
        merged[at..at + data.len()].copy_from_slice(data);
        self.map.insert(new_start, merged);
    }

    /// 丢弃 `len` 之后的数据。
    pub fn truncate(&mut self, len: u64) {
        let doomed: Vec<u64> = self.map.range(len..).map(|(s, _)| *s).collect();
        for s in doomed {
            self.map.remove(&s);
        }
        if let Some((&start, v)) = self.map.range_mut(..len).next_back() {
            let keep = len.saturating_sub(start) as usize;
            if keep < v.len() {
                v.truncate(keep);
            }
        }
    }

    /// 用缓冲里的数据覆盖 `out`，`out[0]` 对应 blob 偏移 `offset`。
    pub fn overlay(&self, offset: u64, out: &mut [u8]) {
        let end = offset + out.len() as u64;
        for (&start, v) in self.map.range(..end) {
            let v_end = start + v.len() as u64;
            if v_end <= offset {
                continue;
            }
            let from = start.max(offset);
            let to = v_end.min(end);
            out[(from - offset) as usize..(to - offset) as usize]
                .copy_from_slice(&v[(from - start) as usize..(to - start) as usize]);
        }
    }

    /// 只拷贝与 `[start, end)` 重叠的部分。
    pub fn clip(&self, start: u64, end: u64) -> Extents {
        let mut out = Extents::default();
        for (s, v) in self.map.range(..end) {
            let v_end = s + v.len() as u64;
            if v_end <= start {
                continue;
            }
            let from = (*s).max(start);
            let to = v_end.min(end);
            out.map
                .insert(from, v[(from - s) as usize..(to - s) as usize].to_vec());
        }
        out
    }

    pub fn iter(&self) -> impl Iterator<Item = (u64, &[u8])> {
        self.map.iter().map(|(s, v)| (*s, v.as_slice()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn adjacent_and_overlapping_writes_merge() {
        let mut e = Extents::default();
        e.write(0, b"aaaa");
        e.write(4, b"bb");
        e.write(2, b"XY");
        let all: Vec<_> = e.iter().collect();
        assert_eq!(all, vec![(0, b"aaXYbb".as_slice())]);
    }

    #[test]
    fn disjoint_writes_stay_apart() {
        let mut e = Extents::default();
        e.write(10, b"x");
        e.write(0, b"y");
        assert_eq!(e.iter().count(), 2);
    }

    #[test]
    fn truncate_cuts_and_drops() {
        let mut e = Extents::default();
        e.write(0, b"abcdef");
        e.write(10, b"zz");
        e.truncate(3);
        assert_eq!(e.iter().collect::<Vec<_>>(), vec![(0, b"abc".as_slice())]);
        e.truncate(0);
        assert!(e.is_empty());
    }

    proptest! {
        /// 先裁剪再叠加，等于直接叠加到同一段范围上。
        #[test]
        fn clip_then_overlay_equals_overlay(
            writes in prop::collection::vec((0u64..40, prop::collection::vec(any::<u8>(), 1..12)), 0..12),
            start in 0u64..50,
            len in 0u64..30,
        ) {
            let mut e = Extents::default();
            for (off, data) in &writes {
                e.write(*off, data);
            }
            let mut direct = vec![7u8; len as usize];
            e.overlay(start, &mut direct);
            let mut clipped = vec![7u8; len as usize];
            e.clip(start, start + len).overlay(start, &mut clipped);
            prop_assert_eq!(direct, clipped);
        }

        /// 无论怎么写，叠加出来的结果都等于按顺序直接往字节数组里写。
        #[test]
        fn overlay_equals_plain_byte_array(
            writes in prop::collection::vec((0u64..40, prop::collection::vec(any::<u8>(), 1..12)), 0..20),
            cut in prop::option::of(0u64..60),
        ) {
            let mut e = Extents::default();
            let mut plain = [None; 64];
            for (off, data) in &writes {
                e.write(*off, data);
                for (i, b) in data.iter().enumerate() {
                    plain[*off as usize + i] = Some(*b);
                }
            }
            if let Some(c) = cut {
                e.truncate(c);
                for slot in plain.iter_mut().skip(c as usize) { *slot = None; }
            }
            let mut out = vec![0u8; 64];
            e.overlay(0, &mut out);
            let expected: Vec<u8> = plain.iter().map(|b| b.unwrap_or(0)).collect();
            prop_assert_eq!(out, expected);
            // 区间互不重叠、互不相邻。
            let ranges: Vec<_> = e.iter().map(|(s, v)| (s, s + v.len() as u64)).collect();
            for w in ranges.windows(2) {
                prop_assert!(w[0].1 < w[1].0);
            }
        }
    }
}
