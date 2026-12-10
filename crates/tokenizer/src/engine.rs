//! The min-cost tiling of the marked stream over the vocabulary.
//!
//! Port of ctok's `engine.py`, count-only: marker atoms are in the vocabulary
//! as cost-1 tokens, so a marker no piece absorbs tiles as itself; the count
//! is the number of tiles.
//!
//! The pieces are matched with one table lookup per stream byte: their
//! Aho-Corasick automaton as a full table of the state after each byte, where
//! each state names the lengths of all pieces that end there. The DP scores
//! exactly the candidate tiles that exist.
//!
//! Pieces end in ⟨eow⟩ but never hold it before their end, so no tile crosses
//! the end of an ⟨eow⟩: what the stream costs is the sum of what its segments
//! cost, each up to and with an ⟨eow⟩. Segments repeat (`⟨bow⟩the⟨eow⟩`), so
//! each thread remembers what short ones cost.
//!
//! Only pieces that end where a tile ends are candidates, and all of them are
//! scored: `best` is *not* monotone, because a long piece can cover a prefix
//! that is expensive to tile, so the longest match is not always the cheapest.
//!
//! Stream and vocabulary are both UTF-8 byte strings, never decoded character
//! sequences: a tile boundary is a byte offset, a transition is one byte, and a
//! character is decoded only where no piece covers it. Byte matching is exact
//! because a substring of valid UTF-8 that is itself valid UTF-8 must start on
//! a character boundary — a continuation byte cannot open a sequence — so no
//! piece can match across a character seam, and no match can be shorter than
//! its final character.

use std::cell::Cell;
use std::collections::{HashSet, VecDeque};

use crate::constants::{EOW, is_marker_byte};

/// The longest piece, in bytes: the lengths of the pieces that end in a state
/// are the bits of a `u32`.
const LONGEST: usize = 32;
/// The DP's ring of costs, as a mask: room for the longest piece.
const MASK: usize = 2 * LONGEST - 1;

/// How many segments a thread remembers the cost of, as a power of two.
const KNOWN_BITS: u32 = 12;

thread_local! {
    /// What segments cost, by [`key`], each in the slot that a hash of its key
    /// picks. A segment whose slot holds another is tiled again.
    static KNOWN: Cell<Vec<(u128, u32)>> = const { Cell::new(Vec::new()) };
}

/// A segment's bytes and length in one number, for one of fewer than 16 bytes.
fn key(segment: &[u8]) -> Option<u128> {
    let mut key = [0; 16];
    key.get_mut(..segment.len())
        .filter(|_| segment.len() < 16)?
        .copy_from_slice(segment);
    key[15] = segment.len() as u8;
    Some(u128::from_le_bytes(key))
}

/// Whether `b` continues a multi-byte UTF-8 sequence, so it is not the start of
/// a character and no tile may begin or end there.
#[inline]
const fn is_continuation(b: u8) -> bool {
    b & 0xc0 == 0x80
}

/// The vocabulary: its pieces as an automaton, and what a character that no
/// piece covers costs.
pub struct Vocabulary {
    /// The state after each byte, by state: the longest end of the stream that
    /// begins a piece. State 0 is the empty end.
    next: Vec<[u16; 256]>,
    /// The lengths of the pieces that end in each state, as bits: bit `n` for
    /// a piece of `n + 1` bytes.
    ends: Vec<u32>,
    /// Sorted codepoints of the cost-1 whole-character pieces.
    unit_pieces: Vec<u32>,
    floor: ByteFloor,
}

/// The trie of the pieces, grown in their sorted order (the blob is
/// front-coded) along one path stack, so each parent's edges are created in
/// increasing byte order.
struct Trie {
    /// For each state, how many bytes lead to it and whether a piece ends there.
    depth: Vec<usize>,
    terminal: Vec<bool>,
    edges: Vec<(usize, u8, usize)>,
    /// States along the piece last inserted, indexed by prefix length.
    path: Vec<usize>,
}

impl Trie {
    /// Insert the next piece of the sorted list: `shared` leading bytes the
    /// previous piece already walked, then `suffix`.
    fn push_piece(&mut self, shared: usize, suffix: &[u8]) {
        self.path.truncate(shared + 1);
        let mut at = *self.path.last().expect("root state");
        for &b in suffix {
            let child = self.depth.len();
            self.depth.push(self.depth[at] + 1);
            self.terminal.push(false);
            self.edges.push((at, b, child));
            self.path.push(child);
            at = child;
        }
        assert!(self.depth[at] <= LONGEST, "a piece of more than {LONGEST} bytes");
        self.terminal[at] = true;
    }

    /// The automaton's table and the pieces' ends, breadth-first: a state's
    /// fail state, the longest proper end of its path that is a state, is
    /// shallower, so its row and ends are complete when the state's are made
    /// from them.
    fn automaton(self) -> (Vec<[u16; 256]>, Vec<u32>) {
        let count = self.depth.len();
        assert!(count <= usize::from(u16::MAX) + 1, "too many states");
        let mut children = vec![Vec::new(); count];
        for (parent, b, child) in self.edges {
            children[parent].push((b, child));
        }
        let mut next = vec![[0u16; 256]; count];
        let mut ends = vec![0u32; count];
        let mut fail = vec![0usize; count];
        let mut queue = VecDeque::from([0]);
        while let Some(at) = queue.pop_front() {
            let back = fail[at];
            if at != 0 {
                next[at] = next[back];
            }
            ends[at] = ends[back] | u32::from(self.terminal[at]) << self.depth[at].saturating_sub(1);
            for &(b, child) in &children[at] {
                fail[child] = if at == 0 {
                    0
                } else {
                    usize::from(next[back][usize::from(b)])
                };
                next[at][usize::from(b)] = child as u16;
                queue.push_back(child);
            }
        }
        (next, ends)
    }
}

/// The tokens of a marked stream fed in chunks ([`push`](Self::push)), so the
/// stream is never materialized whole: the sum of what its segments cost.
pub struct Tiler<'a> {
    vocabulary: &'a Vocabulary,
    tokens: u32,
    /// The start of a segment that the chunks so far did not end.
    open: Vec<u8>,
    /// The thread's [`KNOWN`], while the tiler has it.
    known: Vec<(u128, u32)>,
}

impl Tiler<'_> {
    /// Consume the next stream bytes.
    pub fn push(&mut self, mut bytes: &[u8]) {
        while let Some(at) = bytes.iter().position(|&b| b == EOW) {
            let (segment, rest) = bytes.split_at(at + 1);
            self.tokens += if self.open.is_empty() {
                self.cost(segment)
            } else {
                let mut open = std::mem::take(&mut self.open);
                open.extend_from_slice(segment);
                self.cost(&open)
            };
            bytes = rest;
        }
        self.open.extend_from_slice(bytes);
    }

    /// Token count of everything pushed (0 for an empty stream).
    pub fn finish(mut self) -> u32 {
        let open = std::mem::take(&mut self.open);
        let tokens = self.tokens + self.cost(&open);
        KNOWN.set(self.known);
        tokens
    }

    /// What a segment costs.
    fn cost(&mut self, segment: &[u8]) -> u32 {
        let Some(key) = key(segment) else {
            return self.vocabulary.tile(segment);
        };
        let hash = (key as u64 ^ (key >> 64) as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let slot = &mut self.known[(hash >> (64 - KNOWN_BITS)) as usize];
        if slot.0 != key {
            *slot = (key, self.vocabulary.tile(segment));
        }
        slot.1
    }
}

/// What a codepoint costs when no piece covers it: a min-cost tiling of its
/// UTF-8 bytes over the partial byte-prefix tokens, every single byte
/// costing 1.
struct ByteFloor {
    /// Sorted sentinel-packed byte strings (≤ 4 bytes): membership is all that
    /// is needed, since every token costs 1.
    tokens: Vec<u64>,
    max_len: usize,
}

#[inline]
fn pack_bytes(bs: &[u8]) -> u64 {
    bs.iter().fold(1u64, |acc, &b| (acc << 8) | u64::from(b))
}

impl ByteFloor {
    fn cost_bytes(&self, bs: &[u8]) -> u32 {
        let n = bs.len();
        let mut best = [u32::MAX; 5];
        best[0] = 0;
        for i in 1..=n {
            for j in i.saturating_sub(self.max_len)..i {
                if best[j] != u32::MAX
                    && (i - j == 1 || self.tokens.binary_search(&pack_bytes(&bs[j..i])).is_ok())
                    && best[j] + 1 < best[i]
                {
                    best[i] = best[j] + 1;
                }
            }
        }
        best[n]
    }

    fn cost_char(&self, c: char) -> u32 {
        let mut buf = [0u8; 4];
        self.cost_bytes(c.encode_utf8(&mut buf).as_bytes())
    }
}

/// The first character of `bytes`, whose length the lead byte gives — valid
/// UTF-8 is guaranteed by both callers (vocabulary pieces and the encoder's own
/// output).
#[inline]
fn decode_char(bytes: &[u8]) -> char {
    #[inline]
    const fn cont(b: u8) -> u32 {
        (b & 0x3f) as u32
    }
    let lead = u32::from(bytes[0]);
    let cp = if lead < 0x80 {
        lead
    } else if lead < 0xe0 {
        (lead & 0x1f) << 6 | cont(bytes[1])
    } else if lead < 0xf0 {
        (lead & 0x0f) << 12 | cont(bytes[1]) << 6 | cont(bytes[2])
    } else {
        (lead & 0x07) << 18 | cont(bytes[1]) << 12 | cont(bytes[2]) << 6 | cont(bytes[3])
    };
    char::from_u32(cp).expect("valid UTF-8")
}

/// Byte cursor over the embedded vocabulary blob. The data is generated and
/// committed alongside the code, so malformed input is a build defect:
/// readers panic with context rather than propagating errors.
struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> &'a [u8] {
        let slice = &self.data[self.pos..self.pos + n];
        self.pos += n;
        slice
    }

    fn u8(&mut self) -> u8 {
        self.take(1)[0]
    }

    fn u16(&mut self) -> u16 {
        u16::from_le_bytes(self.take(2).try_into().expect("two bytes"))
    }

    fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.take(4).try_into().expect("four bytes"))
    }

    fn varint(&mut self) -> usize {
        let mut value = 0usize;
        let mut shift = 0u32;
        loop {
            let byte = self.u8();
            value |= usize::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return value;
            }
            shift += 7;
            assert!(shift < 32, "ctok varint overflow");
        }
    }
}

impl Vocabulary {
    /// Parse one front-coded binary vocabulary blob produced by Oh My Pi's
    /// `crates/pi-natives/tools/gen-ctok-vocab.ts` (format documented there;
    /// pieces arrive in the compact marker alphabet, sorted by those bytes).
    pub fn parse(blob: &[u8]) -> Self {
        let mut cur = Cursor { data: blob, pos: 0 };
        assert_eq!(cur.take(4), b"CTOK", "bad ctok vocabulary magic");
        assert_eq!(cur.u8(), 2, "unsupported ctok vocabulary version");
        // Claude 4.7 on folds no quotes and writes no caps marker; the size of
        // the message frame does not matter to content counts.
        assert_eq!(cur.u8() & 1, 0, "a vocabulary that folds quotes");
        cur.u8();
        assert_eq!(cur.u8(), 0, "a vocabulary with caps markers");
        let byte_token_count = usize::from(cur.u16());
        let piece_count = cur.u32();

        let mut tokens = HashSet::with_capacity(byte_token_count + 512);
        let mut max_len = 1usize;
        for _ in 0..byte_token_count {
            let len = usize::from(cur.u8());
            assert!((1..=4).contains(&len), "byte token out of range: {len}");
            max_len = max_len.max(len);
            tokens.insert(pack_bytes(cur.take(len)));
        }

        let mut trie = Trie {
            depth: vec![0],
            terminal: vec![false],
            edges: Vec::new(),
            path: vec![0],
        };
        let mut unit_pieces = Vec::new();
        let mut scratch: Vec<u8> = Vec::with_capacity(64);
        for _ in 0..piece_count {
            let shared = cur.varint();
            let suffix_len = cur.varint();
            assert!(shared <= scratch.len(), "ctok pieces should be front-coded in order");
            scratch.truncate(shared);
            let suffix = cur.take(suffix_len);
            scratch.extend_from_slice(suffix);
            trie.push_piece(shared, suffix);
            assert!(std::str::from_utf8(&scratch).is_ok(), "ctok piece should be UTF-8");
            // Cost-1 whole-character pieces fold into the byte floor's
            // membership set, so an uncovered character still prices at 1.
            // Marker atoms are pieces too, but they spell no character.
            if scratch.len() == 1 && is_marker_byte(scratch[0]) {
                continue;
            }
            let c = decode_char(&scratch);
            if scratch.len() == c.len_utf8() {
                unit_pieces.push(c as u32);
                max_len = max_len.max(scratch.len());
                tokens.insert(pack_bytes(&scratch));
            }
        }
        assert_eq!(cur.pos, blob.len(), "trailing ctok vocabulary bytes");
        unit_pieces.sort_unstable();
        let mut tokens: Vec<u64> = tokens.into_iter().collect();
        tokens.sort_unstable();

        let (next, ends) = trie.automaton();
        Self {
            next,
            ends,
            unit_pieces,
            floor: ByteFloor { tokens, max_len },
        }
    }

    /// One character standing where the vocabulary covers nothing: markers and
    /// whole-character pieces cost one token, everything else falls to the byte
    /// floor.
    fn uncovered_cost(&self, bytes: &[u8]) -> u32 {
        if bytes.len() == 1 && is_marker_byte(bytes[0]) {
            return 1; // a marker no piece absorbs tiles as itself
        }
        let c = decode_char(bytes);
        if self.unit_pieces.binary_search(&(c as u32)).is_ok() {
            1
        } else {
            self.floor.cost_char(c)
        }
    }

    /// A tiler for one marked stream.
    pub fn tiler(&self) -> Tiler<'_> {
        let mut known = KNOWN.take();
        // The empty segment, whose key is 0, costs nothing.
        known.resize(1 << KNOWN_BITS, (0, 0));
        Tiler {
            vocabulary: self,
            tokens: 0,
            open: Vec::new(),
            known,
        }
    }

    /// The fewest tokens that tile `segment` over the cost-1 vocabulary plus a
    /// guaranteed one-character floor. A character no piece covers is priced by
    /// [`Vocabulary::uncovered_cost`] (may be > 1: a 4-byte letter with no piece
    /// costs its byte tiling).
    ///
    /// Long pieces make `best` non-monotone — covering a longer prefix can cost
    /// fewer tokens than covering a shorter one — so every piece ending at a
    /// position is scored, not just the longest. The one-character floor is
    /// needed only when no piece spells that character alone: any piece ending
    /// here covers at least the final character (a piece cannot start
    /// mid-character), and the character's own piece costs 1, never more than
    /// its floor.
    fn tile(&self, segment: &[u8]) -> u32 {
        // `best[end & MASK]`: min cost of the segment's prefix ending at byte
        // `end`. It is read only at `end - len` for a piece ending at `end` and at
        // the start of the final character, so a ring over that reach replaces a
        // segment-length array. Offsets inside a character are never written or
        // read, so their stale slots are harmless.
        let mut best = [0u32; MASK + 1];
        let mut state = 0;
        // Where the character being read starts.
        let mut start = 0;
        for (end, &b) in (1..).zip(segment) {
            state = usize::from(self.next[state][usize::from(b)]);
            // Tiles start and end on character boundaries only.
            if segment.get(end).is_some_and(|&b| is_continuation(b)) {
                continue;
            }
            let mut lengths = self.ends[state];
            let spelled = lengths >> (end - start - 1) & 1 != 0;
            let mut cost = u32::MAX;
            while lengths != 0 {
                let len = lengths.trailing_zeros() as usize + 1;
                cost = cost.min(best[(end - len) & MASK] + 1);
                lengths &= lengths - 1;
            }
            if !spelled {
                cost = cost.min(best[start & MASK] + self.uncovered_cost(&segment[start..end]));
            }
            best[end & MASK] = cost;
            start = end;
        }
        best[segment.len() & MASK]
    }
}
