//! Bigram + unigram in delta-encoded compressed sparse row (CSR) format
//!
//! Column indexes are delta-encoded within each row and stored as LEB128
//! varints on disk. At load time, the caller can choose between:
//!
//! - **Eager mode**: decode all varints into a flat `u32` array for O(log n)
//!   binary search per row. Best for high-throughput lookups (training).
//! - **Lazy mode**: keep the raw varint blob and decode per-row on `get()`.
//!   Best for memory-constrained or interactive use.

use std::{
    collections::BTreeMap,
    io::{Read, Write},
    ops::Neg,
    path::Path,
    sync::{Arc, LazyLock},
};

use scoped_error::{bail, expect_error, impl_context_error};

use crate::{
    bare::{BareDecoder, BareEncoder},
    blob::Blob,
    model::{WordId, WordOrig},
};

/// Controls how column indexes are stored in memory after loading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadMode {
    /// Decode all varints at load time into a flat `u32` array.
    /// Enables O(log n) binary search per row.
    /// Uses 4 times more memory for the column index, but lookups are fast.
    Eager,

    /// Keep the raw LEB128 varint blob and decode per-row on `get()`.
    /// Minimal memory footprint, but slower per lookup. Usually fast enough
    /// for interactive use.
    Lazy,
}

fn encode_varint(mut value: u32, buf: &mut Vec<u8>) {
    while value >= 0x80 {
        buf.push((value as u8) | 0x80);
        value >>= 7;
    }
    buf.push(value as u8);
}

/// Decode a varint starting at `offset` in `data`.
/// Returns `(decoded_value, bytes_consumed)`.
///
/// # Panics
/// Panics if the varint is truncated (runs past the end of `data`),
/// starts beyond the end of `data`, or overflows `u32`.
fn decode_varint(data: &[u8], offset: usize) -> (u32, usize) {
    let mut result: u32 = 0;
    let mut shift: u32 = 0;
    let mut pos = offset;
    loop {
        let byte = *data
            .get(pos)
            .unwrap_or_else(|| panic!("varint at offset {offset} is truncated"));
        pos += 1;

        if shift == 28 {
            // Final (5th) byte: only the low 4 bits fit in a u32.
            assert!(byte <= 0x0F, "varint at offset {offset} overflows u32");
            result |= (byte as u32) << 28;
            return (result, pos - offset);
        }

        result |= ((byte & 0x7F) as u32) << shift;

        if byte & 0x80 == 0 {
            return (result, pos - offset);
        }
        shift += 7;
    }
}

/// Static bigram and unigram model stored in a compact CSR format.
#[derive(Clone, Debug)]
pub struct StaticLm {
    inner: Arc<StaticLmInner>,
}

#[derive(Debug)]
struct StaticLmInner {
    /// Quantized unigram log-probabilities
    unigrams: Blob,

    /// Cumulative entry counts as `u32`s: row_index[i+1] - row_index[i] = nnz in row i.
    row_index: Blob,

    /// Quantized log-probabilities, one per entry.
    values: Blob,

    /// Column storage - either decoded or raw varints depending on load mode.
    cols: ColStorage,
}

#[derive(Debug)]
enum ColStorage {
    /// Decoded absolute column IDs as a flat `u32` array.
    /// Enables O(log n) binary search per row.
    Decoded(Box<[u32]>),

    /// Raw LEB128 varint blob + byte offset table for per-row decoding.
    Varint {
        /// Byte offsets into `col_deltas` for each row boundary, as `u32`s.
        row_byte_offsets: Blob,
        /// LEB128-encoded column deltas (first entry per row is absolute column).
        col_deltas: Blob,
    },
}

impl StaticLm {
    pub fn new() -> StaticLm {
        StaticLm {
            inner: Arc::new(StaticLmInner {
                unigrams: Blob::default(),
                row_index: Blob::default(),
                values: Blob::default(),
                cols: ColStorage::Decoded(Box::new([])),
            }),
        }
    }

    pub fn open<P: AsRef<Path>>(path: P, mode: LoadMode) -> Result<StaticLm, StaticLmError> {
        expect_error("Failed to open static language model", || {
            Ok(Self::from_blob(Blob::open(path)?, mode)?)
        })
    }

    pub fn from_reader<R>(reader: R, mode: LoadMode) -> Result<StaticLm, StaticLmError>
    where
        R: Read,
    {
        expect_error("Failed to read static language model", || {
            Ok(Self::from_blob(Blob::from_reader(reader)?, mode)?)
        })
    }

    fn from_blob(blob: Blob, mode: LoadMode) -> Result<StaticLm, StaticLmError> {
        expect_error("Failed to parse static language model", || {
            let mut decoder = BareDecoder::new(&*blob);

            let magic = decoder.read_data_exact(4)?;
            if magic != b"CHLM" {
                bail!("Unknown file format");
            }

            let version = decoder.read_uint()?;
            if version != 0 {
                bail!("Incompatible file format: {version}, expected: 0");
            }

            let num_unigrams = decoder.read_u32()?;
            let num_rows = decoder.read_u32()?;
            let num_values = decoder.read_u64()?;
            let col_deltas_len = decoder.read_u64()?;

            let num_extensions = decoder.read_uint()?;
            // Ignore all unknown extensions
            for _ in 0..num_extensions {
                let _tag = decoder.read_u32()?;
                let _data = decoder.skip_data()?;
            }

            let row_table_len = (num_rows as usize + 1) * size_of::<u32>();
            let unigrams = blob.take(&mut decoder, num_unigrams as usize)?;
            let row_index = blob.take(&mut decoder, row_table_len)?;
            let row_byte_offsets = blob.take(&mut decoder, row_table_len)?;
            let col_deltas = blob.take(&mut decoder, col_deltas_len as usize)?;
            let values = blob.take(&mut decoder, num_values as usize)?;

            // Build column storage based on load mode
            let cols = match mode {
                LoadMode::Eager => {
                    let decoded = decode_all_columns(
                        &row_index,
                        &row_byte_offsets,
                        &col_deltas,
                        num_rows,
                        num_values,
                    );
                    ColStorage::Decoded(decoded.into_boxed_slice())
                }
                LoadMode::Lazy => ColStorage::Varint {
                    row_byte_offsets,
                    col_deltas,
                },
            };

            Ok(StaticLm {
                inner: Arc::new(StaticLmInner {
                    unigrams,
                    row_index,
                    values,
                    cols,
                }),
            })
        })
    }

    fn get(&self, row: u32, col: u32) -> Option<f64> {
        match &self.inner.cols {
            ColStorage::Decoded(decoded) => self.get_eager(row, col, decoded),
            ColStorage::Varint {
                row_byte_offsets,
                col_deltas,
            } => {
                let mut value = None;
                self.get_lazy(row, [col].into_iter(), row_byte_offsets, col_deltas, |_, v| {
                    value = Some(v)
                });
                value
            }
        }
    }

    const USER_FLOOR: f64 = -10.0;
    const UNIGRAM_FLOOR: f64 = -20.0;

    pub fn unigram(&self, wid: WordId) -> f64 {
        let raw = self
            .inner
            .unigrams
            .get(wid.0 as usize)
            .map(|&q| unquantize_log_prob(q))
            .unwrap_or(f64::NEG_INFINITY);
        let floor = if matches!(wid.orig(), WordOrig::User) {
            Self::USER_FLOOR
        } else {
            Self::UNIGRAM_FLOOR
        };
        raw.max(floor)
    }

    pub fn bigram(&self, wid1: WordId, wid2: WordId) -> f64 {
        if matches!(wid1.orig(), WordOrig::User) || matches!(wid2.orig(), WordOrig::User) {
            return f64::NEG_INFINITY;
        }
        self.get(wid1.0, wid2.0).unwrap_or(f64::NEG_INFINITY)
    }

    /// [`bigram`](Self::bigram) of `wid1` and each of `words`, which are in
    /// ascending order.
    pub(crate) fn bigrams(&self, wid1: WordId, words: &[WordId]) -> Vec<f64> {
        let ColStorage::Varint {
            row_byte_offsets,
            col_deltas,
        } = &self.inner.cols
        else {
            return words.iter().map(|&wid2| self.bigram(wid1, wid2)).collect();
        };
        let mut values = vec![f64::NEG_INFINITY; words.len()];
        // Words of the user's come after every static one.
        let known = words.partition_point(|wid| !matches!(wid.orig(), WordOrig::User));
        if !matches!(wid1.orig(), WordOrig::User) && known > 0 {
            let cols = words[..known].iter().map(|wid| wid.0);
            self.get_lazy(wid1.0, cols, row_byte_offsets, col_deltas, |i, value| {
                values[i] = value
            });
        }
        values
    }

    /// Eager lookup: binary search on decoded `&[u32]` columns.
    fn get_eager(&self, row: u32, col: u32, decoded: &[u32]) -> Option<f64> {
        let row_start = self.inner.row_index.u32_at(row as usize)? as usize;
        let row_end = self.inner.row_index.u32_at(row as usize + 1)? as usize;

        let cols = &decoded[row_start..row_end];
        let vals = &self.inner.values[row_start..row_end];

        cols.binary_search(&col)
            .ok()
            .map(|pos| vals[pos])
            .map(|q| unquantize_log_prob(q))
    }

    /// Lazy lookup: decode varints sequentially within the row, for `cols` in
    /// ascending order all in one pass.
    fn get_lazy(
        &self,
        row: u32,
        cols: impl Iterator<Item = u32>,
        row_byte_offsets: &Blob,
        col_deltas: &[u8],
        mut found: impl FnMut(usize, f64),
    ) -> Option<()> {
        let row = row as usize;
        let entries =
            self.inner.row_index.u32_at(row)? as usize..self.inner.row_index.u32_at(row + 1)? as usize;
        let values = self.inner.values.get(entries)?;
        let bytes =
            row_byte_offsets.u32_at(row)? as usize..row_byte_offsets.u32_at(row + 1)? as usize;
        let deltas = col_deltas.get(bytes)?;

        let mut cols = cols.enumerate().peekable();
        let mut offset = 0;
        let mut abs_col: u32 = 0;
        for &value in values {
            if offset >= deltas.len() {
                break;
            }
            let (delta, consumed) = decode_varint(deltas, offset);
            abs_col = abs_col.wrapping_add(delta);
            offset += consumed;
            while cols.next_if(|&(_, col)| col < abs_col).is_some() {}
            while let Some((i, _)) = cols.next_if(|&(_, col)| col == abs_col) {
                found(i, unquantize_log_prob(value));
            }
            // Since columns are sorted, we can stop early
            cols.peek()?;
        }
        Some(())
    }
}

/// Decode all column deltas into absolute column IDs.
///
/// Uses `row_byte_offsets` to detect row boundaries (where the delta
/// accumulator resets) and `row_index` to know how many entries each row has.
fn decode_all_columns(
    row_index: &Blob,
    row_byte_offsets: &Blob,
    col_deltas: &[u8],
    num_rows: u32,
    num_values: u64,
) -> Vec<u32> {
    let mut result: Vec<u32> = Vec::with_capacity(num_values as usize);
    let mut byte_pos: usize = 0;

    let at = |table: &Blob, i| table.u32_at(i).expect("as long as num_rows says") as usize;
    for row in 0..num_rows as usize {
        let entry_start = at(row_index, row);
        let entry_end = at(row_index, row + 1);
        let row_byte_start = at(row_byte_offsets, row);
        let row_byte_end = at(row_byte_offsets, row + 1);

        debug_assert_eq!(byte_pos, row_byte_start);

        let mut abs_col: u32 = 0;
        for _ in entry_start..entry_end {
            let (delta, consumed) = decode_varint(col_deltas, byte_pos);
            abs_col = abs_col.wrapping_add(delta);
            result.push(abs_col);
            byte_pos += consumed;
        }

        debug_assert_eq!(byte_pos, row_byte_end);
    }

    result
}

/// Builds collected unigrams and bigrams to a compact CSR format.
#[derive(Debug)]
pub struct StaticLmCompiler {
    unigrams: Vec<f64>,
    matrix: BTreeMap<(WordId, WordId), f64>,
    rows: u32,
    bigram_len: u64,
}

impl StaticLmCompiler {
    pub fn new() -> StaticLmCompiler {
        StaticLmCompiler {
            unigrams: Vec::new(),
            matrix: BTreeMap::new(),
            rows: 0,
            bigram_len: 0,
        }
    }

    pub fn reserve_unigrams(&mut self, size: usize) {
        self.unigrams = vec![f64::NEG_INFINITY; size];
    }

    pub fn insert_unigram(&mut self, wid: WordId, value: f64) {
        if wid.0 as usize >= self.unigrams.len() {
            eprintln!("unigram word id too large: {}", wid);
            return;
        }
        self.unigrams[wid.0 as usize] = value;
    }

    pub fn insert_bigram(&mut self, row: WordId, col: WordId, value: f64) {
        if self.matrix.contains_key(&(row, col)) {
            eprintln!("Multiple entries for ({}, {})", row, col);
            return;
        }
        self.matrix.insert((row, col), value);
        self.rows = self.rows.max(row.0 + 1);
        self.bigram_len += 1;
    }

    pub fn to_writer<W>(&self, writer: W) -> Result<(), StaticLmError>
    where
        W: Write,
    {
        expect_error("Failed to serialize StaticLm", || {
            let mut encoder = BareEncoder::new(writer);

            let q_unigrams: Vec<u8> = self
                .unigrams
                .iter()
                .filter_map(|&log10_prob| {
                    let quantized = quantize_log_prob(log10_prob);
                    if quantized == 0 {
                        None
                    } else {
                        Some(quantized)
                    }
                })
                .collect();
            let q_matrix: BTreeMap<(u32, u32), u8> = self
                .matrix
                .iter()
                .filter_map(|(&k, &log10_prob)| {
                    let quantized = quantize_log_prob(log10_prob);
                    if quantized == 0 {
                        None
                    } else {
                        Some(((k.0.0, k.1.0), quantized))
                    }
                })
                .collect();

            // Build CSR arrays in a single pass.
            // Within each row, columns are ascending, so deltas are non-negative.

            let mut row_ptr = vec![0u32; (self.rows + 1) as usize];
            let mut row_byte_offsets = vec![0u32; (self.rows + 1) as usize];
            let mut col_deltas_buf: Vec<u8> = Vec::new();
            let mut values_buf: Vec<u8> = Vec::new();

            let mut entry_count: u32 = 0;
            let mut current_row: u32 = 0;
            let mut prev_col: Option<u32> = None;

            for (&(row, col), &val) in q_matrix.iter() {
                // Advance past any empty rows
                while current_row < row {
                    row_ptr[current_row as usize + 1] = entry_count;
                    row_byte_offsets[current_row as usize + 1] = col_deltas_buf.len() as u32;
                    current_row += 1;
                    prev_col = None;
                }

                // Delta-encode the column
                let delta = match prev_col {
                    None => col,              // first entry: absolute column
                    Some(prev) => col - prev, // subsequent: delta from previous
                };
                encode_varint(delta, &mut col_deltas_buf);
                values_buf.push(val);

                prev_col = Some(col);
                entry_count += 1;
            }

            // Fill remaining empty rows
            while current_row < self.rows {
                row_ptr[current_row as usize + 1] = entry_count;
                row_byte_offsets[current_row as usize + 1] = col_deltas_buf.len() as u32;
                current_row += 1;
            }
            row_byte_offsets[self.rows as usize] = col_deltas_buf.len() as u32;

            // Magic
            encoder.write_data_exact(b"CHLM")?;
            // Version 0
            encoder.write_uint(0)?;
            // num_unigrams
            encoder.write_u32(self.unigrams.len() as u32)?;
            // num_rows
            encoder.write_u32(self.rows)?;
            // num_values
            encoder.write_u64(entry_count as u64)?;
            // col_deltas byte length
            encoder.write_u64(col_deltas_buf.len() as u64)?;
            // Write extensions
            encoder.write_uint(0)?;

            // unigrams
            for uni in q_unigrams {
                encoder.write_u8(uni)?;
            }

            // row_index (cumulative entry counts)
            for &ptr in &row_ptr {
                encoder.write_u32(ptr)?;
            }
            // row_byte_offsets
            for &off in &row_byte_offsets {
                encoder.write_u32(off)?;
            }
            // col_deltas (varint stream)
            encoder.write_data_exact(&col_deltas_buf)?;
            // values
            encoder.write_data_exact(&values_buf)?;

            Ok(())
        })
    }
}

const MIN_LOGLOG: f64 = -0.3;
const MAX_LOGLOG: f64 = 1.3;

fn quantize_log_prob(log10prob: f64) -> u8 {
    let loglog = log10prob.neg().log10().clamp(MIN_LOGLOG, MAX_LOGLOG);
    let quantized = ((loglog - MIN_LOGLOG) / (MAX_LOGLOG - MIN_LOGLOG) * 255.0) as u8;
    quantized
}

fn unquantize_log_prob(quantum: u8) -> f64 {
    static LOG_PROBS: LazyLock<[f64; 256]> = LazyLock::new(|| {
        std::array::from_fn(|quantum| {
            let loglog = (quantum as f64) / 255.0 * (MAX_LOGLOG - MIN_LOGLOG) + MIN_LOGLOG;
            10.0_f64.powf(loglog).neg()
        })
    });
    LOG_PROBS[quantum as usize]
}

impl_context_error!(pub StaticLmError);

#[cfg(test)]
mod test {
    use super::decode_varint;
    use crate::{
        lm::{
            StaticLmCompiler,
            static_lm::{LoadMode, StaticLm, quantize_log_prob, unquantize_log_prob},
        },
        model::WordId,
    };

    #[test]
    fn simple_values() {
        assert_eq!(decode_varint(&[0x00], 0), (0, 1));
        assert_eq!(decode_varint(&[0x01], 0), (1, 1));
        assert_eq!(decode_varint(&[0x7F], 0), (127, 1));
    }

    #[test]
    fn multi_byte() {
        assert_eq!(decode_varint(&[0xAC, 0x02], 0), (300, 2));
        assert_eq!(decode_varint(&[0x80, 0x80, 0x01], 0), (16384, 3));
    }

    #[test]
    fn max_value() {
        // u32::MAX takes exactly 5 bytes, last byte = 0x0F
        assert_eq!(
            decode_varint(&[0xFF, 0xFF, 0xFF, 0xFF, 0x0F], 0),
            (u32::MAX, 5)
        );
    }

    #[test]
    fn respects_offset() {
        let data = [0xAA, 0xAC, 0x02];
        assert_eq!(decode_varint(&data, 1), (300, 2));
    }

    #[test]
    fn extra_bytes_ignored() {
        assert_eq!(decode_varint(&[0x2A, 0xFF, 0x01], 0), (42, 1));
    }

    #[test]
    #[should_panic(expected = "truncated")]
    fn truncated_input() {
        decode_varint(&[0x80], 0);
    }

    #[test]
    #[should_panic(expected = "truncated")]
    fn truncated_after_continuation() {
        decode_varint(&[0xFF, 0xFF], 0);
    }

    #[test]
    #[should_panic(expected = "truncated")]
    fn truncated_needing_fifth_byte() {
        decode_varint(&[0xFF; 4], 0);
    }

    #[test]
    #[should_panic(expected = "truncated")]
    fn offset_past_end() {
        decode_varint(&[0x01], 5);
    }

    #[test]
    #[should_panic(expected = "overflows")]
    fn overflow_fifth_byte() {
        decode_varint(&[0xFF, 0xFF, 0xFF, 0xFF, 0x10], 0);
    }

    #[test]
    #[should_panic(expected = "overflows")]
    fn overflow_fifth_byte_max() {
        decode_varint(&[0xFF, 0xFF, 0xFF, 0xFF, 0x7F], 0);
    }

    #[test]
    fn quantize_unquantize() {
        let e = 0.6;
        assert!((0.0 - unquantize_log_prob(quantize_log_prob(0.0))).abs() < e);
        assert!((-1.0 - unquantize_log_prob(quantize_log_prob(-1.0))).abs() < e);
        assert!((-5.0 - unquantize_log_prob(quantize_log_prob(-5.0))).abs() < e);
        assert!((-10.0 - unquantize_log_prob(quantize_log_prob(-10.0))).abs() < e);
    }

    /// Helper: compile, serialize, deserialize in the given mode, and return the LM.
    fn roundtrip(mode: LoadMode) -> StaticLm {
        let mut compiler = StaticLmCompiler::new();
        compiler.reserve_unigrams(1);
        compiler.insert_unigram(WordId(0), 0.01_f64.log10());
        compiler.insert_bigram(WordId(1), WordId(1), 0.02_f64.log10());
        compiler.insert_bigram(WordId(2), WordId(2), 0.03_f64.log10());
        compiler.insert_bigram(WordId(3), WordId(1), 0.04_f64.log10());
        compiler.insert_bigram(WordId(3), WordId(2), 0.05_f64.log10());

        let mut buf: Vec<u8> = vec![];
        compiler.to_writer(&mut buf).unwrap();

        StaticLm::from_reader(buf.as_slice(), mode).unwrap()
    }

    #[test]
    fn eager_mode_roundtrip() {
        let lm = roundtrip(LoadMode::Eager);

        let entries = [
            (1, 1, 0.02_f64.log10()),
            (2, 2, 0.03_f64.log10()),
            (3, 1, 0.04_f64.log10()),
            (3, 2, 0.05_f64.log10()),
        ];

        for &(row, col, expected_log10) in &entries {
            let got = lm
                .get(row, col)
                .expect(&format!("missing ({}, {})", row, col));
            let err = (got - expected_log10).abs();
            assert!(
                err < 0.1,
                "({},{}) expected ~{}, got {} (err={})",
                row,
                col,
                expected_log10,
                got,
                err
            );
        }

        assert_eq!(None, lm.get(2, 1));
        assert_eq!(None, lm.get(0, 3));
        assert_eq!(None, lm.get(5, 0));
    }

    #[test]
    fn lazy_mode_roundtrip() {
        let lm = roundtrip(LoadMode::Lazy);

        let entries = [
            (1, 1, 0.02_f64.log10()),
            (2, 2, 0.03_f64.log10()),
            (3, 1, 0.04_f64.log10()),
            (3, 2, 0.05_f64.log10()),
        ];

        for &(row, col, expected_log10) in &entries {
            let got = lm
                .get(row, col)
                .expect(&format!("missing ({}, {})", row, col));
            let err = (got - expected_log10).abs();
            assert!(
                err < 0.1,
                "({},{}) expected ~{}, got {} (err={})",
                row,
                col,
                expected_log10,
                got,
                err
            );
        }

        assert_eq!(None, lm.get(2, 1));
        assert_eq!(None, lm.get(0, 3));
        assert_eq!(None, lm.get(5, 0));
    }

    #[test]
    fn eager_and_lazy_agree() {
        // Both modes should return identical results for the same queries
        let eager = roundtrip(LoadMode::Eager);
        let lazy = roundtrip(LoadMode::Lazy);

        // Check all existing entries
        for row in 1..4 {
            for col in 1..4 {
                assert_eq!(
                    eager.get(row, col),
                    lazy.get(row, col),
                    "mismatch at ({}, {})",
                    row,
                    col
                );
            }
        }

        // Check some non-existing entries
        assert_eq!(eager.get(0, 1), lazy.get(0, 1));
        assert_eq!(eager.get(2, 0), lazy.get(2, 0));
        assert_eq!(eager.get(100, 0), lazy.get(100, 0));
    }

    #[test]
    fn delta_encoding_correctness() {
        let mut compiler = StaticLmCompiler::new();

        // Row 10: columns [100, 105, 200, 201, 5000]
        // Deltas:  [100,   5,  95,   1, 4799]
        for &col in &[100u32, 105, 200, 201, 5000] {
            compiler.insert_bigram(WordId(10), WordId(col), -2.0);
        }

        let mut buf: Vec<u8> = vec![];
        compiler.to_writer(&mut buf).unwrap();

        // Test both modes
        for mode in [LoadMode::Eager, LoadMode::Lazy] {
            let lm = StaticLm::from_reader(buf.as_slice(), mode).unwrap();

            for &col in &[100u32, 105, 200, 201, 5000] {
                assert!(
                    lm.get(10, col).is_some(),
                    "missing column {} in {:?} mode",
                    col,
                    mode
                );
            }

            assert!(lm.get(10, 99).is_none());
            assert!(lm.get(10, 101).is_none());
            assert!(lm.get(10, 5001).is_none());
        }
    }

    #[test]
    fn dcsr_compression_columns() {
        let mut compiler = StaticLmCompiler::new();

        // Row 0: 1000 unigram entries (columns 0..1000)
        compiler.reserve_unigrams(1000);
        for col in 0..1000u32 {
            compiler.insert_unigram(WordId(col), -3.0);
        }

        // Row 1: 500 bigram entries with clustered columns
        for col in (1000..2000u32).step_by(2) {
            compiler.insert_bigram(WordId(1), WordId(col), -4.0);
        }

        let mut buf: Vec<u8> = vec![];
        compiler.to_writer(&mut buf).unwrap();

        for mode in [LoadMode::Eager, LoadMode::Lazy] {
            let lm = StaticLm::from_reader(buf.as_slice(), mode).unwrap();

            assert!(lm.unigram(WordId(0)) > f64::NEG_INFINITY, "mode {:?}", mode);
            assert!(
                lm.unigram(WordId(999)) > f64::NEG_INFINITY,
                "mode {:?}",
                mode
            );
            assert!(lm.get(1, 1000).is_some(), "mode {:?}", mode);
            assert!(lm.get(1, 1998).is_some(), "mode {:?}", mode);
            assert!(lm.get(1, 1001).is_none(), "mode {:?}", mode);
        }
    }

    /// Candidates are scored a whole row at a time; each must cost what it
    /// did looked up alone, or the conversion changes.
    #[test]
    fn bigrams_of_a_row_are_those_of_each_word() {
        let user_word = WordId(WordId::MIN_USER);
        let words = [0, 1, 1, 2, 3, 9].map(WordId);
        let words = [words.as_slice(), &[user_word]].concat();
        for mode in [LoadMode::Lazy, LoadMode::Eager] {
            let lm = roundtrip(mode);
            for wid1 in [0, 1, 2, 3, 9].map(WordId).into_iter().chain([user_word]) {
                let each: Vec<f64> = words.iter().map(|&wid2| lm.bigram(wid1, wid2)).collect();
                assert_eq!(each, lm.bigrams(wid1, &words), "{wid1:?}");
            }
            assert!(lm.bigrams(WordId(3), &words)[1].is_finite());
        }
    }
}
