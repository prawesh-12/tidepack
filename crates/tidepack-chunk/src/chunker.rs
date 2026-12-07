use std::collections::VecDeque;
use std::io::{self, Read};

use aes::Aes256;
use aes::cipher::{BlockCipherEncrypt, KeyInit};
use tidepack_core::{IdKey, ObjectId};

use crate::field::{add_mod_p, mul_mod_p, sub_mod_p};
use crate::keys::ChunkKeys;
use crate::params::ChunkParams;

/// The batch width for the AES stage. The paper allows any batching that keeps
/// the canonical decisions; 64 fills the AES pipeline once per 64 positions.
const AES_BATCH: usize = 64;

/// A chunk of file content before compression or encryption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawChunk {
    pub id: ObjectId,
    pub data: Vec<u8>,
}

/// Split a file into chunks. Small files are a single chunk; larger ones use
/// keyed content-defined chunking with the store's pinned parameters.
///
/// The parameters must already have passed [`ChunkParams::validate`].
pub fn chunk_reader<'a, R: Read>(
    reader: R,
    size_hint: u64,
    params: &'a ChunkParams,
    keys: &'a ChunkKeys,
    id_key: &'a IdKey,
) -> ChunkIter<'a, R> {
    assert!(
        params.validate().is_ok(),
        "chunk_reader called with invalid ChunkParams"
    );
    ChunkIter {
        reader,
        size_hint,
        id_key,
        phte: Phte::new(keys, params),
        buffer: Vec::with_capacity(params.max_len as usize),
        eof: false,
        done: false,
        started: false,
    }
}

pub struct ChunkIter<'a, R> {
    reader: R,
    size_hint: u64,
    id_key: &'a IdKey,
    phte: Phte,
    buffer: Vec<u8>,
    eof: bool,
    done: bool,
    started: bool,
}

impl<R: Read> Iterator for ChunkIter<'_, R> {
    type Item = io::Result<RawChunk>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        if !self.started {
            self.started = true;
            if self.size_hint <= self.phte.small_file_max as u64 {
                // The file may have grown since it was stat'ed. Read one byte
                // past the small-file limit: if it is there, the size rule says
                // CDC, so hand what was read to the chunking loop instead of
                // emitting one oversized chunk that no reader would accept.
                let limit = self.phte.small_file_max as u64 + 1;
                let mut bytes = Vec::with_capacity(self.size_hint as usize + 1);
                if let Err(error) = (&mut self.reader).take(limit).read_to_end(&mut bytes) {
                    self.done = true;
                    return Some(Err(error));
                }
                if bytes.len() as u64 <= self.phte.small_file_max as u64 {
                    self.done = true;
                    if bytes.is_empty() {
                        return None;
                    }
                    return Some(Ok(self.seal(bytes)));
                }
                self.buffer = bytes;
            }
        }

        loop {
            if let Some(cut) = self.phte.find_cut(&self.buffer) {
                let data: Vec<u8> = self.buffer.drain(..cut).collect();
                return Some(Ok(self.seal(data)));
            }

            if self.buffer.len() >= self.phte.max_len {
                let data: Vec<u8> = self.buffer.drain(..self.phte.max_len).collect();
                return Some(Ok(self.seal(data)));
            }

            if self.eof {
                if self.buffer.is_empty() {
                    self.done = true;
                    return None;
                }
                let data = std::mem::take(&mut self.buffer);
                self.done = true;
                return Some(Ok(self.seal(data)));
            }

            if let Err(error) = self.fill() {
                self.done = true;
                return Some(Err(error));
            }
        }
    }
}

impl<R: Read> ChunkIter<'_, R> {
    fn fill(&mut self) -> io::Result<()> {
        let mut scratch = [0u8; 64 * 1024];
        while self.buffer.len() < self.phte.max_len && !self.eof {
            let remaining = self.phte.max_len - self.buffer.len();
            let want = remaining.min(scratch.len());
            let read = self.reader.read(&mut scratch[..want])?;
            if read == 0 {
                self.eof = true;
            } else {
                self.buffer.extend_from_slice(&scratch[..read]);
            }
        }
        Ok(())
    }

    fn seal(&self, data: Vec<u8>) -> RawChunk {
        RawChunk {
            id: self.id_key.for_chunk(&data),
            data,
        }
    }
}

/// One instance of the keyed chunker for a given key and parameter set.
struct Phte {
    poly: u128,
    table: [u128; 256],
    cipher: Aes256,
    window: usize,
    lambda_mask: u64,
    small_file_max: usize,
    min_len: usize,
    max_len: usize,
}

impl Phte {
    #[expect(
        clippy::expect_used,
        reason = "AES-256 accepts keys of exactly 32 bytes, which ChunkKeys guarantees"
    )]
    fn new(keys: &ChunkKeys, params: &ChunkParams) -> Self {
        let poly = keys.poly();
        let window = usize::from(params.window);
        let top = crate::field::pow_mod_p(poly, window as u64 - 1);
        let mut table = [0u128; 256];
        for (byte, slot) in table.iter_mut().enumerate() {
            *slot = mul_mod_p(byte as u128 + 1, top);
        }
        let cipher = Aes256::new_from_slice(keys.aes()).expect("AES-256 key length");
        Self {
            poly,
            table,
            cipher,
            window,
            lambda_mask: (1u64 << params.lambda_log2) - 1,
            small_file_max: params.small_file_max as usize,
            min_len: params.min_len as usize,
            max_len: params.max_len as usize,
        }
    }

    fn new_state(&self) -> State {
        State {
            u: 0,
            window: VecDeque::with_capacity(self.window),
        }
    }

    fn update(&self, state: &mut State, byte: u8) {
        if state.window.len() == self.window
            && let Some(old) = state.window.pop_front()
        {
            state.u = sub_mod_p(state.u, self.table[usize::from(old)]);
        }
        state.u = add_mod_p(mul_mod_p(state.u, self.poly), u128::from(byte) + 1);
        state.window.push_back(byte);
    }

    /// Return the first cut position in `data`, or `None` if the chunk should
    /// run to `max_len` (or to the end of a short final buffer).
    fn find_cut(&self, data: &[u8]) -> Option<usize> {
        self.find_cut_with_batch(data, AES_BATCH)
    }

    fn find_cut_with_batch(&self, data: &[u8], batch_width: usize) -> Option<usize> {
        if data.len() <= self.min_len {
            return None;
        }
        let limit = data.len().min(self.max_len);
        let mut state = self.new_state();
        let mut position = self.min_len;
        let mut blocks: Vec<aes::Block> = Vec::with_capacity(batch_width);

        while position < limit {
            let batch = (limit - position).min(batch_width);
            blocks.clear();
            for offset in 0..batch {
                let mut block = aes::Block::default();
                block.copy_from_slice(&state.u.to_le_bytes());
                blocks.push(block);
                self.update(&mut state, data[position + offset]);
            }
            self.cipher.encrypt_blocks(&mut blocks);
            for (offset, block) in blocks.iter().enumerate() {
                let mut word = [0u8; 8];
                word.copy_from_slice(&block[..8]);
                if u64::from_le_bytes(word) & self.lambda_mask == 0 {
                    return Some(position + offset);
                }
            }
            position += batch;
        }
        None
    }
}

struct State {
    u: u128,
    window: VecDeque<u8>,
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::keys::ChunkKeys;

    fn reference_cut(data: &[u8], phte: &Phte) -> Option<usize> {
        if data.len() <= phte.min_len {
            return None;
        }
        let limit = data.len().min(phte.max_len);
        let mut state = phte.new_state();
        let mut position = phte.min_len;
        while position < limit {
            // The cut predicate, written out here (the test module
            // can see the cipher) instead of via a test-only seam.
            let block = state.u.to_le_bytes();
            let mut blocks = [aes::Block::default()];
            blocks[0].copy_from_slice(&block);
            phte.cipher.encrypt_blocks(&mut blocks);
            let mut word = [0u8; 8];
            word.copy_from_slice(&blocks[0][..8]);
            if u64::from_le_bytes(word) & phte.lambda_mask == 0 {
                return Some(position);
            }
            phte.update(&mut state, data[position]);
            position += 1;
        }
        None
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn batched_matches_reference(
            data in prop::collection::vec(any::<u8>(), 0..=600_000),
            batch in prop::sample::select(vec![1usize, 2, 7, 8, 64, 257]),
        ) {
            let keys = ChunkKeys::for_tests();
            let params = ChunkParams::default();
            let phte = Phte::new(&keys, &params);
            prop_assert_eq!(
                phte.find_cut_with_batch(&data, batch),
                reference_cut(&data, &phte)
            );
        }
    }
}
