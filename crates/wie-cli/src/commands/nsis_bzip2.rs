//! The bzip2 of NSIS: blocks without the stream header, the checksums and the
//! randomised flag, so no ordinary decoder reads it.

use std::io::{self, Read};

const BLOCK: u32 = 0x31;
const END: u32 = 0x17;
/// NSIS always compresses at level 9.
const BLOCK_SIZE: usize = 900_000;
/// Symbols decoded with one table before the next selector.
const GROUP: usize = 50;
const MAX_CODE_LENGTH: u32 = 20;

fn damaged() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "damaged bzip2 data")
}

pub(super) struct Decoder<'a> {
    input: &'a [u8],
    /// Bits read from `input` and not used, the low `bit_count` of them.
    bits: u64,
    bit_count: u32,
    output: Vec<u8>,
    position: usize,
    done: bool,
}

/// One Huffman table: symbols by code, and per length the first code, one past
/// the last, and where its symbols start.
struct Table {
    symbols: Vec<u16>,
    lengths: Vec<(u32, u32, usize)>,
}

impl Table {
    fn new(code_lengths: &[u32]) -> Self {
        let mut symbols = Vec::with_capacity(code_lengths.len());
        let mut lengths = Vec::new();
        let mut code = 0u32;
        for length in 1..=MAX_CODE_LENGTH {
            let (first, start) = (code, symbols.len());
            for (symbol, _) in (0u16..).zip(code_lengths).filter(|(_, l)| **l == length) {
                symbols.push(symbol);
                code += 1;
            }
            lengths.push((first, code, start));
            code <<= 1;
        }
        Self { symbols, lengths }
    }
}

impl<'a> Decoder<'a> {
    pub(super) fn new(input: &'a [u8]) -> Self {
        Self {
            input,
            bits: 0,
            bit_count: 0,
            output: Vec::new(),
            position: 0,
            done: false,
        }
    }

    fn take(&mut self, count: u32) -> io::Result<u32> {
        while self.bit_count < count {
            let (byte, rest) = self.input.split_first().ok_or_else(damaged)?;
            self.input = rest;
            self.bits = self.bits << 8 | u64::from(*byte);
            self.bit_count += 8;
        }
        self.bit_count -= count;
        let value = self.bits >> self.bit_count & ((1 << count) - 1);
        u32::try_from(value).map_err(|_| damaged())
    }

    fn flag(&mut self) -> io::Result<bool> {
        Ok(self.take(1)? != 0)
    }

    fn symbol(&mut self, table: &Table) -> io::Result<u16> {
        let mut code = 0;
        for (first, end, start) in &table.lengths {
            code = code << 1 | self.take(1)?;
            if code < *end && code >= *first {
                let at = usize::try_from(code - first).map_err(|_| damaged())?;
                return table.symbols.get(start + at).copied().ok_or_else(damaged);
            }
        }
        Err(damaged())
    }

    /// The bytes that occur in the block.
    fn alphabet(&mut self) -> io::Result<Vec<u8>> {
        let rows = self.take(16)?;
        let mut used = Vec::new();
        for row in (0..16u8).filter(|row| rows >> (15 - row) & 1 != 0) {
            let columns = self.take(16)?;
            let columns = (0..16u8).filter(|column| columns >> (15 - column) & 1 != 0);
            used.extend(columns.map(|column| row << 4 | column));
        }
        if used.is_empty() {
            return Err(damaged());
        }
        Ok(used)
    }

    /// The table of each group of symbols, and the tables.
    fn tables(&mut self, symbols: usize) -> io::Result<(Vec<u8>, Vec<Table>)> {
        let count = u8::try_from(self.take(3)?).map_err(|_| damaged())?;
        let mut recent: Vec<u8> = (0..count).collect();
        let mut selectors = Vec::new();
        for _ in 0..self.take(15)? {
            let mut index = 0;
            while self.flag()? {
                index += 1;
                if index >= recent.len() {
                    return Err(damaged());
                }
            }
            selectors.push(to_front(&mut recent, index).ok_or_else(damaged)?);
        }
        let mut tables = Vec::new();
        for _ in 0..count {
            let mut length = self.take(5)?;
            let mut lengths = Vec::with_capacity(symbols);
            for _ in 0..symbols {
                while self.flag()? {
                    let down = self.flag()?;
                    length = length.wrapping_add_signed(if down { -1 } else { 1 });
                }
                if !(1..=MAX_CODE_LENGTH).contains(&length) {
                    return Err(damaged());
                }
                lengths.push(length);
            }
            tables.push(Table::new(&lengths));
        }
        Ok((selectors, tables))
    }

    /// The block as the block-sorting transform left it.
    fn sorted(&mut self) -> io::Result<Vec<u8>> {
        let mut recent = self.alphabet()?;
        let end = u16::try_from(recent.len() + 1).map_err(|_| damaged())?;
        let (selectors, tables) = self.tables(recent.len() + 2)?;
        let mut sorted = Vec::new();
        // The length of a run is written in digits 1 and 2, lowest first.
        let (mut run, mut digit) = (0usize, 1usize);
        for selector in selectors {
            let table = tables.get(usize::from(selector)).ok_or_else(damaged)?;
            for _ in 0..GROUP {
                let symbol = self.symbol(table)?;
                if symbol <= 1 {
                    run += digit << symbol;
                    digit <<= 1;
                    if run > BLOCK_SIZE {
                        return Err(damaged());
                    }
                    continue;
                }
                let front = *recent.first().ok_or_else(damaged)?;
                sorted.extend(std::iter::repeat_n(front, run));
                (run, digit) = (0, 1);
                if symbol == end {
                    return Ok(sorted);
                }
                let index = usize::from(symbol) - 1;
                sorted.push(to_front(&mut recent, index).ok_or_else(damaged)?);
                if sorted.len() > BLOCK_SIZE {
                    return Err(damaged());
                }
            }
        }
        Err(damaged())
    }

    /// Decode the next block into `output`.
    fn block(&mut self) -> io::Result<()> {
        self.output.clear();
        self.position = 0;
        match self.take(8)? {
            BLOCK => {}
            END => {
                self.done = true;
                return Ok(());
            }
            _ => return Err(damaged()),
        }
        let origin = self.take(24)?;
        let sorted = self.sorted()?;

        // Undo the transform: for each byte, where the one after it is.
        let mut starts = [0u32; 256];
        for byte in &sorted {
            if let Some(count) = starts.get_mut(usize::from(*byte)) {
                *count += 1;
            }
        }
        let mut sum = 0;
        for start in &mut starts {
            sum += std::mem::replace(start, sum);
        }
        let mut next = vec![0u32; sorted.len()];
        for (at, byte) in (0u32..).zip(&sorted) {
            let start = starts.get_mut(usize::from(*byte)).ok_or_else(damaged)?;
            let slot = usize::try_from(*start).map_err(|_| damaged())?;
            *next.get_mut(slot).ok_or_else(damaged)? = at;
            *start += 1;
        }

        // Undo the first run-length code: four equal bytes, then how many more.
        let mut at = origin;
        let (mut same, mut last) = (0, None);
        for _ in 0..sorted.len() {
            let index = usize::try_from(at).map_err(|_| damaged())?;
            at = *next.get(index).ok_or_else(damaged)?;
            let index = usize::try_from(at).map_err(|_| damaged())?;
            let byte = *sorted.get(index).ok_or_else(damaged)?;
            if same == 4 {
                let run = std::iter::repeat_n(last.unwrap_or_default(), usize::from(byte));
                self.output.extend(run);
                (same, last) = (0, None);
                continue;
            }
            same = if last == Some(byte) { same + 1 } else { 1 };
            last = Some(byte);
            self.output.push(byte);
        }
        Ok(())
    }
}

/// Move the item at `index` to the front, and return it.
fn to_front(recent: &mut [u8], index: usize) -> Option<u8> {
    recent.get_mut(..=index)?.rotate_right(1);
    recent.first().copied()
}

impl Read for Decoder<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while self.position == self.output.len() && !self.done {
            self.block()?;
        }
        let mut rest = self.output.get(self.position..).unwrap_or_default();
        let count = rest.read(buffer)?;
        self.position += count;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Python: `bz2.compress(b"files files files files\n" * 3)`, less what NSIS
    /// leaves out.
    const STREAM: &[u8] = b"\x31\x00\x00\x21\xa3\x00\x00\x20\x80\x00\x06\x48\x10\x00\x40\x00\
        \x62\x18\x00\xa9\x46\x9b\x52\x92\x93\x21\x93\x49\x49\x49\xf1\x70";

    #[test]
    fn a_block_is_read_and_a_cut_one_is_an_error() {
        let mut text = String::new();
        let _len = Decoder::new(STREAM).read_to_string(&mut text).unwrap();
        assert_eq!(text, "files files files files\n".repeat(3));
        for len in 0..STREAM.len() {
            let cut = STREAM.get(..len).unwrap();
            assert!(
                Decoder::new(cut).read_to_end(&mut Vec::new()).is_err(),
                "{len} bytes"
            );
        }
    }
}
