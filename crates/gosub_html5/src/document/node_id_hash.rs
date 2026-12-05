//! A hasher for maps keyed by `NodeId`.
//!
//! The default SipHash is built to resist keys chosen to collide. A `NodeId` is handed out by the
//! arena in sequence, so a page can only choose which nodes end up as keys, not their ids. To make
//! keys share a bucket it has to space them a power of two apart, and every such key costs it that
//! many nodes, so the extra work stays in proportion to the size of the page. The id registry
//! hashes one for every node the parser attaches, which is why SipHash is too slow here.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

/// 2^64 divided by the golden ratio, rounded to odd. Multiplying by it spreads consecutive ids over
/// the high bits too, which the map uses besides the low ones.
const SEED: u64 = 0x9E37_79B9_7F4A_7C15;

#[derive(Default)]
pub(crate) struct NodeIdHasher(u64);

impl Hasher for NodeIdHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    // `NodeId` hashes as one `usize`; this is only reached by other key types.
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(byte)).wrapping_mul(SEED);
        }
    }

    fn write_usize(&mut self, n: usize) {
        self.0 = (self.0.rotate_left(5) ^ n as u64).wrapping_mul(SEED);
    }
}

pub(crate) type NodeIdMap<V> = HashMap<gosub_shared::node::NodeId, V, BuildHasherDefault<NodeIdHasher>>;
pub(crate) type NodeIdSet = HashSet<gosub_shared::node::NodeId, BuildHasherDefault<NodeIdHasher>>;

#[cfg(test)]
mod tests {
    use super::*;
    use gosub_shared::node::NodeId;
    use std::hash::BuildHasher;

    fn hash(id: usize) -> u64 {
        BuildHasherDefault::<NodeIdHasher>::default().hash_one(NodeId::from(id))
    }

    #[test]
    fn distinct_node_ids_hash_apart_in_the_low_and_high_bits() {
        let ids = 0..4096_usize;
        let hashes: HashSet<u64> = ids.clone().map(hash).collect();
        assert_eq!(hashes.len(), 4096);
        // The map picks a bucket from the low bits and a tag from the top 7: both must vary.
        let low: HashSet<u64> = ids.clone().map(|id| hash(id) & 0xFFF).collect();
        let top: HashSet<u64> = ids.map(|id| hash(id) >> 57).collect();
        assert_eq!(low.len(), 4096);
        assert_eq!(top.len(), 128);
        assert_eq!(hash(7), hash(7));
    }
}
