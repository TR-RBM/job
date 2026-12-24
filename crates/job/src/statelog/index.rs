use std::collections::HashMap;

use roaring::RoaringBitmap;

/// Fewer removed entries are not worth new ordinals.
const REBUILT_FROM: u64 = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: u64,
    pub attempt: u32,
    pub finished_ms: u64,
    pub state: u8,
    pub queue: u32,
    pub owner: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Query {
    pub state: Option<u8>,
    pub queue: Option<u32>,
    pub owner: Option<u32>,
    pub newest_first: bool,
    pub limit: usize,
    pub cursor: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Page {
    pub ordinals: Vec<u32>,
    pub cursor: Option<u32>,
}

#[derive(Default)]
pub struct Index {
    entries: Vec<Entry>,
    ordinals: HashMap<(u64, u32), u32>,
    states: HashMap<u8, RoaringBitmap>,
    queues: HashMap<u32, RoaringBitmap>,
    owners: HashMap<u32, RoaringBitmap>,
    removed: RoaringBitmap,
}

impl Index {
    pub fn push(&mut self, entry: Entry) -> Option<u32> {
        let ordinal = u32::try_from(self.entries.len()).ok()?;
        if self.ordinals.contains_key(&(entry.id, entry.attempt)) {
            return None;
        }
        self.ordinals.insert((entry.id, entry.attempt), ordinal);
        self.states.entry(entry.state).or_default().insert(ordinal);
        self.queues.entry(entry.queue).or_default().insert(ordinal);
        self.owners.entry(entry.owner).or_default().insert(ordinal);
        self.entries.push(entry);
        Some(ordinal)
    }

    pub fn remove(&mut self, id: u64, attempt: u32) -> bool {
        let removed = match self.ordinals.get(&(id, attempt)) {
            Some(ordinal) => self.removed.insert(*ordinal),
            None => false,
        };
        if self.removed.len() >= REBUILT_FROM && self.removed.len() * 2 > self.entries.len() as u64
        {
            self.rebuilt();
        }
        removed
    }

    /// Lets go of the entries that were removed. The others get new ordinals in the same order.
    fn rebuilt(&mut self) {
        let old = std::mem::take(self);
        for (ordinal, entry) in old.entries.into_iter().enumerate() {
            if !old.removed.contains(ordinal as u32) {
                self.push(entry);
            }
        }
    }

    pub fn ordinal(&self, id: u64, attempt: u32) -> Option<u32> {
        self.ordinals
            .get(&(id, attempt))
            .copied()
            .filter(|ordinal| !self.removed.contains(*ordinal))
    }

    pub fn entry(&self, ordinal: u32) -> Option<&Entry> {
        self.entries
            .get(ordinal as usize)
            .filter(|_| !self.removed.contains(ordinal))
    }

    pub fn len(&self) -> u64 {
        self.entries.len() as u64 - self.removed.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn query(&self, query: &Query) -> Page {
        let nothing = RoaringBitmap::new();
        let chosen = [
            query.state.map(|state| self.states.get(&state)),
            query.queue.map(|queue| self.queues.get(&queue)),
            query.owner.map(|owner| self.owners.get(&owner)),
        ];
        let mut found: Option<RoaringBitmap> = None;
        for bitmap in chosen.into_iter().flatten() {
            let bitmap = bitmap.unwrap_or(&nothing);
            found = Some(match found {
                Some(found) => found & bitmap,
                None => bitmap.clone(),
            });
        }
        let mut found = found.unwrap_or_else(|| {
            let mut all = RoaringBitmap::new();
            all.insert_range(0..self.entries.len() as u32);
            all
        });
        found -= &self.removed;
        match (query.cursor, query.newest_first) {
            (Some(cursor), false) => {
                found.remove_range(0..=cursor);
            }
            (Some(cursor), true) => {
                found.remove_range(cursor..);
            }
            (None, _) => {}
        }
        let ordinals: Vec<u32> = if query.newest_first {
            found.iter().rev().take(query.limit).collect()
        } else {
            found.iter().take(query.limit).collect()
        };
        let more = found.len() > ordinals.len() as u64;
        Page {
            cursor: ordinals.last().copied().filter(|_| more),
            ordinals,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Random(u64);

    impl Random {
        fn below(&mut self, bound: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % bound
        }

        fn some(&mut self, bound: u64) -> Option<u64> {
            (self.below(3) > 0).then(|| self.below(bound))
        }
    }

    fn entry(id: u64, state: u8, queue: u32, owner: u32) -> Entry {
        Entry {
            id,
            attempt: 1,
            finished_ms: id * 3,
            state,
            queue,
            owner,
        }
    }

    fn modelled(model: &[(Entry, bool)], query: &Query) -> Vec<u32> {
        let mut found: Vec<u32> = model
            .iter()
            .enumerate()
            .filter(|(_, (entry, removed))| {
                !removed
                    && query.state.is_none_or(|state| entry.state == state)
                    && query.queue.is_none_or(|queue| entry.queue == queue)
                    && query.owner.is_none_or(|owner| entry.owner == owner)
            })
            .map(|(at, _)| at as u32)
            .collect();
        if query.newest_first {
            found.reverse();
        }
        found
    }

    #[test]
    fn an_index_lets_go_of_removed_entries_once_they_are_most_of_it() {
        let mut index = Index::default();
        let count = 2 * REBUILT_FROM;
        for id in 1..=count {
            index.push(entry(id, 6, 1, 1));
        }
        for id in 1..=REBUILT_FROM + 1 {
            assert!(index.remove(id, 1));
        }
        assert_eq!(index.entries.len() as u64, REBUILT_FROM - 1);
        assert_eq!(index.len(), REBUILT_FROM - 1);
        assert_eq!(index.ordinal(REBUILT_FROM + 2, 1), Some(0));
        assert_eq!(index.ordinal(1, 1), None);
        assert!(!index.remove(1, 1));
    }

    fn paged(index: &Index, mut query: Query) -> Vec<u32> {
        let mut all = Vec::new();
        loop {
            let page = index.query(&query);
            assert!(page.ordinals.len() <= query.limit);
            all.extend(&page.ordinals);
            match page.cursor {
                Some(cursor) => query.cursor = Some(cursor),
                None => return all,
            }
        }
    }

    #[test]
    fn queries_agree_with_a_plain_list_under_random_pushes_and_removals() {
        for seed in 1..=20u64 {
            let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let mut index = Index::default();
            let mut model: Vec<(Entry, bool)> = Vec::new();
            for step in 0..400 {
                match random.below(10) {
                    0..=5 => {
                        let made = entry(
                            model.len() as u64 + 1,
                            random.below(4) as u8,
                            random.below(5) as u32,
                            1000 + random.below(3) as u32,
                        );
                        assert_eq!(index.push(made), Some(model.len() as u32));
                        model.push((made, false));
                    }
                    6..=7 if !model.is_empty() => {
                        let at = random.below(model.len() as u64) as usize;
                        let fresh = !model[at].1;
                        assert_eq!(index.remove(model[at].0.id, 1), fresh);
                        model[at].1 = true;
                    }
                    _ => {
                        let query = Query {
                            state: random.some(5).map(|state| state as u8),
                            queue: random.some(6).map(|queue| queue as u32),
                            owner: random.some(4).map(|owner| 1000 + owner as u32),
                            newest_first: random.below(2) == 0,
                            limit: 1 + random.below(7) as usize,
                            cursor: None,
                        };
                        let said = format!("seed {seed}, step {step}, {query:?}");
                        assert_eq!(paged(&index, query), modelled(&model, &query), "{said}");
                    }
                }
            }
            let live = model.iter().filter(|(_, removed)| !removed).count();
            assert_eq!(index.len(), live as u64);
        }
    }

    #[test]
    fn ordinals_are_dense_in_finish_order_and_an_id_maps_to_its_own() {
        let mut index = Index::default();
        for id in 10..15 {
            assert_eq!(index.push(entry(id, 1, 1, 1000)), Some(id as u32 - 10));
        }
        assert_eq!(index.ordinal(12, 1), Some(2));
        assert_eq!(index.entry(2).map(|entry| entry.id), Some(12));
        assert_eq!(index.push(entry(12, 1, 1, 1000)), None);
        assert!(index.remove(12, 1));
        assert_eq!((index.ordinal(12, 1), index.entry(2)), (None, None));
        assert_eq!(index.len(), 4);
    }

    #[test]
    fn a_page_ends_with_a_cursor_only_while_more_follows() {
        let mut index = Index::default();
        for id in 0..5 {
            index.push(entry(id, 1, 1, 1000));
        }
        let query = Query {
            limit: 2,
            ..Query::default()
        };
        let first = index.query(&query);
        assert_eq!(
            (first.ordinals.as_slice(), first.cursor),
            (&[0, 1][..], Some(1))
        );
        let last = index.query(&Query {
            cursor: Some(3),
            ..query
        });
        assert_eq!((last.ordinals.as_slice(), last.cursor), (&[4][..], None));
        let newest = index.query(&Query {
            newest_first: true,
            ..query
        });
        assert_eq!(newest.ordinals, [4, 3]);
        assert!(
            index
                .query(&Query {
                    state: Some(9),
                    ..query
                })
                .ordinals
                .is_empty()
        );
    }
}
