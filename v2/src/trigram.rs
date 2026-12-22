//! A lossy bucket key can only add candidates. The scorer verifies every hit.
use skb::FileIndex;

const BUCKETS: usize = 1 << 16;
const MAX_POSTINGS: usize = 24_000_000;

fn key(bytes: &[u8]) -> usize {
    let hash = bytes.iter().fold(0u32, |acc, &b| acc * 257 + u32::from(b));
    ((hash ^ (hash >> 16)) as usize) & (BUCKETS - 1)
}

pub(crate) struct Trigrams {
    lists: Vec<Vec<u32>>,
}

impl Trigrams {
    pub(crate) fn build(index: &FileIndex) -> Option<Self> {
        let mut lists = vec![Vec::new(); BUCKETS];
        let mut remaining = MAX_POSTINGS;
        for id in 0..index.entry_count() as u32 {
            let folded = index.entry_name(id).to_lowercase();
            let name = crate::search::normalize_fuzzy_text(&folded);
            for triple in name.as_bytes().windows(3) {
                let list = &mut lists[key(triple)];
                if list.last() != Some(&id) {
                    remaining = remaining.checked_sub(1)?;
                    list.push(id);
                }
            }
        }
        Some(Self { lists })
    }

    pub(crate) fn rarest(&self, query: &str) -> Option<&[u32]> {
        query
            .as_bytes()
            .windows(3)
            .map(|triple| self.lists[key(triple)].as_slice())
            .min_by_key(|ids| ids.len())
    }
}
