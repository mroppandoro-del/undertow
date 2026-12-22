//! Sliding-window systematic RLNC encoder and decoder.
//!
//! Symbols are indexed by `u32` from 0 and are exactly `symbol_size` bytes. A repair over
//! `(start, len, seed)` carries `sum_{k<len} c_k * S_{start+k}` with
//! `c = rng::repair_coeffs(seed, start, len)`, so the coefficients never travel on the wire.
//!
//! # Decoder design
//!
//! The decoder keeps one [`Slot`] per symbol in `[decoded_upto, known_end)`: `Free` (unknown and
//! not the pivot of any equation), `Pivot(r)` (pivot column of pending row `r`) or `Solved`.
//! Pending rows are kept in reduced row-echelon form (RREF):
//!
//! * a row's first coefficient is its pivot and equals 1;
//! * a row has zero coefficients in every other pivot column and every solved column, so its
//!   nonzero entries are its pivot plus `Free` columns to the right of the pivot;
//! * coefficient vectors are dense, indexed relative to the row's own pivot, and trimmed of
//!   trailing zeros, so their cost scales with the span of unknowns, not with absolute indices.
//!
//! Consequences: `dof_missing == #Free` and `pending_rows == #Pivot`. Solving a pivot column never
//! touches other rows; only solving a `Free` column (a late source packet) or inserting a new row
//! (back-substitution) does.
//!
//! A repair is first reduced on its *coefficients* only (unsolved columns, recording which pivot
//! rows were used). If nothing innovative remains it is rejected without any payload work.
//! Otherwise the payload is formed once: subtract solved symbols, replay the recorded row
//! operations, normalize and insert with back-substitution.
//!
//! Repairs may reference symbols that were already popped (feedback lags the receiver). To
//! subtract those, the decoder keeps a bounded *history* of the most recently popped symbols
//! (default `min(max_window, 65535)` symbols). A repair reaching below the history is rejected
//! (return false); with the sender's window capped at `max_window` this never happens in the
//! protocol. Everything older is freed.

use std::collections::VecDeque;

use crate::gf256;
use crate::rng;

/// Sliding-window systematic encoder: holds source symbols `[base, end)` and computes repairs.
#[derive(Debug, Clone)]
pub struct Encoder {
    symbol_size: usize,
    base: u32,
    syms: VecDeque<Box<[u8]>>,
    /// Released buffers kept for reuse by `push` (bounded).
    spare: Vec<Box<[u8]>>,
}

/// How many released encoder buffers are kept for reuse.
const ENCODER_SPARE_MAX: usize = 64;

impl Encoder {
    /// New encoder for symbols of `symbol_size` bytes.
    pub fn new(symbol_size: usize) -> Self {
        Encoder { symbol_size, base: 0, syms: VecDeque::new(), spare: Vec::new() }
    }

    /// Bytes per symbol.
    pub fn symbol_size(&self) -> usize {
        self.symbol_size
    }

    /// Append one source symbol (data.len() <= symbol_size; zero-padded). Returns its index.
    ///
    /// Input longer than `symbol_size` is truncated (programmer error; debug builds assert).
    /// Panics if more than `u32::MAX` symbols are pushed.
    pub fn push(&mut self, data: &[u8]) -> u32 {
        debug_assert!(data.len() <= self.symbol_size, "symbol longer than symbol_size");
        let idx = self.end();
        assert!(idx < u32::MAX, "Encoder: symbol index space exhausted");
        let mut buf = self
            .spare
            .pop()
            .unwrap_or_else(|| vec![0u8; self.symbol_size].into_boxed_slice());
        let n = data.len().min(self.symbol_size);
        buf[..n].copy_from_slice(&data[..n]);
        buf[n..].fill(0);
        self.syms.push_back(buf);
        idx
    }

    /// Source symbol idx if still held.
    pub fn source(&self, idx: u32) -> Option<&[u8]> {
        let rel = idx.checked_sub(self.base)? as usize;
        self.syms.get(rel).map(|b| &b[..])
    }

    /// Write the repair payload for (start, len, seed) into out (resized to symbol_size).
    /// Returns false (and leaves out unspecified) if [start, start+len) is not fully held.
    /// `len == 0` also returns false (an empty combination carries no information).
    pub fn repair(&self, start: u32, len: u16, seed: u32, out: &mut Vec<u8>) -> bool {
        let end = start as u64 + len as u64;
        if len == 0 || start < self.base || end > self.end() as u64 {
            return false;
        }
        out.clear();
        out.resize(self.symbol_size, 0);
        let mut coeffs = rng::repair_rng(seed, start);
        let first = (start - self.base) as usize;
        for sym in self.syms.range(first..first + len as usize) {
            gf256::mul_add_row(out, sym, coeffs.next_coeff());
        }
        true
    }

    /// Forget symbols < idx (the receiver has them). Never moves base backwards; `idx` beyond
    /// `end()` releases everything (base becomes `end()`, indices are not skipped).
    pub fn release_upto(&mut self, idx: u32) {
        let idx = idx.min(self.end());
        while self.base < idx {
            if let Some(buf) = self.syms.pop_front() {
                if self.spare.len() < ENCODER_SPARE_MAX {
                    self.spare.push(buf);
                }
            }
            self.base += 1;
        }
    }

    /// Held window is [base, end).
    pub fn base(&self) -> u32 {
        self.base
    }

    /// One past the last pushed symbol.
    pub fn end(&self) -> u32 {
        self.base + self.syms.len() as u32
    }

    /// Number of symbols currently held (`end - base`).
    pub fn held(&self) -> usize {
        self.syms.len()
    }
}

/// State of one symbol inside the decoder window.
#[derive(Debug, Clone)]
enum Slot {
    /// Unknown, and not the pivot of any pending row.
    Free,
    /// Pivot column of `rows[i]`.
    Pivot(usize),
    /// Known (decoded but not yet popped).
    Solved(Vec<u8>),
}

/// A pending equation in RREF: `sum_i coeffs[i] * S_{pivot+i} = payload`, `coeffs[0] == 1`,
/// last coefficient nonzero, nonzeros only at the pivot and at `Free` columns.
#[derive(Debug, Clone)]
struct Row {
    pivot: u32,
    coeffs: Vec<u8>,
    payload: Vec<u8>,
}

impl Row {
    /// Coefficient of column `col` (0 outside the stored span).
    #[inline]
    fn coeff(&self, col: u32) -> u8 {
        match col.checked_sub(self.pivot) {
            Some(off) => self.coeffs.get(off as usize).copied().unwrap_or(0),
            None => 0,
        }
    }

    fn trim(&mut self) {
        while self.coeffs.len() > 1 && self.coeffs.last() == Some(&0) {
            self.coeffs.pop();
        }
    }

    #[inline]
    fn is_single(&self) -> bool {
        self.coeffs.len() == 1
    }
}

/// Online sliding-window RLNC decoder (Gaussian elimination in RREF over the unsolved window).
#[derive(Debug, Clone)]
pub struct Decoder {
    symbol_size: usize,
    max_window: u32,
    decoded_upto: u32,
    solved_upto: u32,
    known_end: u32,
    /// `slots[i]` describes symbol `decoded_upto + i`; `len == known_end - decoded_upto`.
    slots: VecDeque<Slot>,
    rows: Vec<Row>,
    /// Number of `Free` + `Pivot` slots.
    unsolved: u32,
    /// Most recently popped symbols: `history[i]` is symbol `decoded_upto - history.len() + i`.
    history: VecDeque<Vec<u8>>,
    history_cap: usize,
    // Scratch buffers reused across calls.
    coeff_buf: Vec<u8>,
    work: Vec<u8>,
    ops: Vec<(usize, u8)>,
    singles: Vec<u32>,
}

impl Decoder {
    /// max_window: largest span of undecoded symbols accepted; equations reaching beyond
    /// decoded_upto + max_window are rejected (return false).
    pub fn new(symbol_size: usize, max_window: u32) -> Self {
        Decoder {
            symbol_size,
            max_window,
            decoded_upto: 0,
            solved_upto: 0,
            known_end: 0,
            slots: VecDeque::new(),
            rows: Vec::new(),
            unsolved: 0,
            history: VecDeque::new(),
            history_cap: max_window.min(u16::MAX as u32) as usize,
            coeff_buf: Vec::new(),
            work: Vec::new(),
            ops: Vec::new(),
            singles: Vec::new(),
        }
    }

    /// Bytes per symbol.
    pub fn symbol_size(&self) -> usize {
        self.symbol_size
    }

    /// The `max_window` given at construction.
    pub fn max_window(&self) -> u32 {
        self.max_window
    }

    /// Change how many popped symbols are retained for subtracting out of late repairs
    /// (default `min(max_window, 65535)`). Repairs reaching below the retained history are
    /// rejected. Shrinking frees memory immediately.
    pub fn set_history_limit(&mut self, symbols: usize) {
        self.history_cap = symbols;
        while self.history.len() > self.history_cap {
            self.history.pop_front();
        }
    }

    /// Lowest symbol index a repair may start at (older popped symbols are forgotten).
    pub fn history_start(&self) -> u32 {
        self.decoded_upto - self.history.len() as u32
    }

    /// Returns true if the packet was innovative (increased knowledge).
    ///
    /// Rejected (false): wrong data length, index already known or popped, index beyond
    /// `decoded_upto + max_window`.
    pub fn add_source(&mut self, idx: u32, data: &[u8]) -> bool {
        if data.len() != self.symbol_size || idx < self.decoded_upto {
            return false;
        }
        let end = idx as u64 + 1;
        if !self.end_acceptable(end) {
            return false;
        }
        self.extend_to(end as u32);
        let rel = (idx - self.decoded_upto) as usize;
        match self.slots[rel] {
            Slot::Solved(_) => false,
            Slot::Free => {
                self.solve_free(idx, data.to_vec());
                self.advance_solved();
                true
            }
            Slot::Pivot(r) => {
                self.solve_pivot(r, data);
                self.advance_solved();
                true
            }
        }
    }

    /// Returns true if the repair was innovative.
    ///
    /// Rejected (false): `len == 0`, wrong data length, reaching beyond
    /// `decoded_upto + max_window`, starting below [`Decoder::history_start`], or not innovative.
    pub fn add_repair(&mut self, start: u32, len: u16, seed: u32, data: &[u8]) -> bool {
        if len == 0 || data.len() != self.symbol_size {
            return false;
        }
        let end64 = start as u64 + len as u64;
        if !self.end_acceptable(end64) || start < self.history_start() {
            return false;
        }
        let end = end64 as u32;
        self.extend_to(end);
        if end <= self.solved_upto {
            return false; // everything referenced is already known
        }
        rng::repair_coeffs(seed, start, len, &mut self.coeff_buf);

        // 1. First unsolved column referenced.
        let du = self.decoded_upto;
        let from = start.max(self.solved_upto);
        let first = (from..end).find(|&c| !matches!(self.slots[(c - du) as usize], Slot::Solved(_)));
        let Some(first) = first else { return false };

        // 2. Coefficients over unsolved columns [first, end), zero at solved columns.
        let mut work = std::mem::take(&mut self.work);
        work.clear();
        work.extend_from_slice(&self.coeff_buf[(first - start) as usize..]);
        for (i, w) in work.iter_mut().enumerate() {
            if matches!(self.slots[(first - du) as usize + i], Slot::Solved(_)) {
                *w = 0;
            }
        }

        // 3. Reduce against pivot rows (coefficients only), recording the operations.
        self.ops.clear();
        let mut i = 0;
        while i < work.len() {
            let c = work[i];
            if c != 0 {
                if let Slot::Pivot(r) = self.slots[(first - du) as usize + i] {
                    let prow = &self.rows[r];
                    let need = i + prow.coeffs.len();
                    if work.len() < need {
                        work.resize(need, 0);
                    }
                    gf256::mul_add_row(&mut work[i..need], &prow.coeffs, c);
                    self.ops.push((r, c));
                }
            }
            i += 1;
        }

        // 4. Non-innovative: nothing left. No payload work was done.
        let Some(lead) = work.iter().position(|&c| c != 0) else {
            self.work = work;
            return false;
        };

        // 5. Payload: subtract known symbols, replay row operations.
        let mut payload = data.to_vec();
        let hist_lo = self.history_start();
        for (k, &c) in self.coeff_buf.iter().enumerate() {
            let col = start + k as u32;
            if col < du {
                gf256::mul_add_row(&mut payload, &self.history[(col - hist_lo) as usize], c);
            } else if let Slot::Solved(sym) = &self.slots[(col - du) as usize] {
                gf256::mul_add_row(&mut payload, sym, c);
            }
        }
        for &(r, c) in &self.ops {
            gf256::mul_add_row(&mut payload, &self.rows[r].payload, c);
        }

        let mut row = Row { pivot: first + lead as u32, coeffs: work[lead..].to_vec(), payload };
        row.trim();
        self.work = work;
        self.insert_row(row);
        self.advance_solved();
        true
    }

    /// Next symbol in order, once it is solved. Advances decoded_upto.
    pub fn pop_decoded(&mut self) -> Option<(u32, Vec<u8>)> {
        if self.decoded_upto >= self.solved_upto {
            return None;
        }
        let data = match self.slots.pop_front() {
            Some(Slot::Solved(d)) => d,
            other => {
                // Unreachable by the solved_upto invariant; restore and refuse rather than panic.
                if let Some(s) = other {
                    self.slots.push_front(s);
                }
                debug_assert!(false, "solved_upto invariant broken");
                return None;
            }
        };
        let idx = self.decoded_upto;
        self.decoded_upto += 1;
        self.remember(&data);
        Some((idx, data))
    }

    /// Every symbol < decoded_upto has been popped.
    pub fn decoded_upto(&self) -> u32 {
        self.decoded_upto
    }

    /// Every symbol < solved_upto is solved (popped or ready to pop).
    pub fn solved_upto(&self) -> u32 {
        self.solved_upto
    }

    /// One past the highest symbol index referenced by any packet so far.
    pub fn known_end(&self) -> u32 {
        self.known_end
    }

    /// Unsolved symbols in [decoded_upto, known_end) minus pending (partially solved) equations.
    pub fn dof_missing(&self) -> u32 {
        self.unsolved - self.rows.len() as u32
    }

    /// Number of pending equations not yet fully solved.
    pub fn pending_rows(&self) -> usize {
        self.rows.len()
    }

    /// Unsolved symbols in [decoded_upto, known_end) (solved ones count as known).
    pub fn unsolved(&self) -> u32 {
        self.unsolved
    }

    /// Whether symbol `idx` is solved (and not yet popped).
    pub fn is_solved(&self, idx: u32) -> bool {
        idx.checked_sub(self.decoded_upto)
            .and_then(|rel| self.slots.get(rel as usize))
            .is_some_and(|s| matches!(s, Slot::Solved(_)))
    }

    /// Memory held, as (window slots, popped symbols retained in history).
    pub fn held_symbols(&self) -> (usize, usize) {
        (self.slots.len(), self.history.len())
    }

    // ---------------------------------------------------------------- internals

    /// Whether an equation ending (exclusive) at `end` is inside the accepted window.
    fn end_acceptable(&self, end: u64) -> bool {
        end <= self.decoded_upto as u64 + self.max_window as u64 && end <= u32::MAX as u64
    }

    /// Grow the window so that `known_end >= end`. New symbols are `Free`.
    fn extend_to(&mut self, end: u32) {
        if end > self.known_end {
            let add = end - self.known_end;
            self.slots.extend(std::iter::repeat_with(|| Slot::Free).take(add as usize));
            self.unsolved += add;
            self.known_end = end;
        }
    }

    #[inline]
    fn slot_mut(&mut self, col: u32) -> &mut Slot {
        let rel = (col - self.decoded_upto) as usize;
        &mut self.slots[rel]
    }

    /// Keep a copy of a popped symbol for subtracting out of late repairs (bounded).
    fn remember(&mut self, data: &[u8]) {
        if self.history_cap == 0 {
            return;
        }
        let mut buf = if self.history.len() >= self.history_cap {
            self.history.pop_front().unwrap_or_default()
        } else {
            Vec::with_capacity(data.len())
        };
        buf.clear();
        buf.extend_from_slice(data);
        self.history.push_back(buf);
    }

    fn advance_solved(&mut self) {
        while self.solved_upto < self.known_end
            && matches!(self.slots[(self.solved_upto - self.decoded_upto) as usize], Slot::Solved(_))
        {
            self.solved_upto += 1;
        }
    }

    /// Remove `rows[r]` (swap-remove, fixing the moved row's slot). The caller must update the
    /// slot of the removed row's pivot.
    fn remove_row(&mut self, r: usize) -> Row {
        let row = self.rows.swap_remove(r);
        if r < self.rows.len() {
            let moved = self.rows[r].pivot;
            *self.slot_mut(moved) = Slot::Pivot(r);
        }
        row
    }

    /// A row that became `S_pivot = payload` turns its pivot into a solved symbol. Pivot columns
    /// are zero in every other row, so no other row changes.
    fn finish_if_single(&mut self, pivot: u32) {
        if let Slot::Pivot(r) = *self.slot_mut(pivot) {
            if self.rows[r].is_single() {
                let row = self.remove_row(r);
                *self.slot_mut(pivot) = Slot::Solved(row.payload);
                self.unsolved -= 1;
            }
        }
    }

    fn finish_singles(&mut self) {
        let singles = std::mem::take(&mut self.singles);
        for &p in &singles {
            self.finish_if_single(p);
        }
        self.singles = singles;
        self.singles.clear();
    }

    /// A source arrived for a `Free` column: store it and eliminate it from every row.
    fn solve_free(&mut self, col: u32, data: Vec<u8>) {
        self.singles.clear();
        for row in &mut self.rows {
            let c = row.coeff(col);
            if c != 0 {
                gf256::mul_add_row(&mut row.payload, &data, c);
                row.coeffs[(col - row.pivot) as usize] = 0;
                row.trim();
                if row.is_single() {
                    self.singles.push(row.pivot);
                }
            }
        }
        *self.slot_mut(col) = Slot::Solved(data);
        self.unsolved -= 1;
        self.finish_singles();
    }

    /// A source arrived for the pivot column of `rows[r]`: the column becomes solved and the row,
    /// with that symbol subtracted, is re-inserted with its next (Free) column as pivot.
    fn solve_pivot(&mut self, r: usize, data: &[u8]) {
        let mut row = self.remove_row(r);
        let col = row.pivot;
        *self.slot_mut(col) = Slot::Solved(data.to_vec());
        self.unsolved -= 1;
        gf256::mul_add_row(&mut row.payload, data, row.coeffs[0]);
        // Not single (singles are solved eagerly), so a further nonzero exists; be defensive.
        if let Some(k) = row.coeffs[1..].iter().position(|&c| c != 0) {
            row.coeffs.drain(..=k);
            row.pivot = col + 1 + k as u32;
            self.insert_row(row);
        }
    }

    /// Insert a row whose leading column is `Free` and which is zero at every pivot and solved
    /// column. Normalizes it, back-substitutes it into the other rows, and solves any row that
    /// became a single.
    fn insert_row(&mut self, mut row: Row) {
        let c0 = row.coeffs[0];
        if c0 != 1 {
            let ic = gf256::inv(c0);
            gf256::scale_row(&mut row.coeffs, ic);
            gf256::scale_row(&mut row.payload, ic);
        }
        let p = row.pivot;
        self.singles.clear();
        for other in &mut self.rows {
            let f = other.coeff(p);
            if f == 0 {
                continue;
            }
            let off = (p - other.pivot) as usize;
            let need = off + row.coeffs.len();
            if other.coeffs.len() < need {
                other.coeffs.resize(need, 0);
            }
            gf256::mul_add_row(&mut other.coeffs[off..need], &row.coeffs, f);
            gf256::mul_add_row(&mut other.payload, &row.payload, f);
            other.trim();
            if other.is_single() {
                self.singles.push(other.pivot);
            }
        }
        if row.is_single() {
            self.singles.push(p);
        }
        let idx = self.rows.len();
        self.rows.push(row);
        *self.slot_mut(p) = Slot::Pivot(idx);
        self.finish_singles();
    }

    /// Test helper: check every structural invariant, and (if `truth` is given, indexed by symbol)
    /// that every stored symbol and every pending equation is consistent with the true data.
    #[cfg(test)]
    pub(crate) fn check_invariants(&self, truth: Option<&[Vec<u8>]>) {
        let du = self.decoded_upto;
        assert_eq!(self.slots.len() as u32, self.known_end - du, "slots length");
        assert!(du <= self.solved_upto && self.solved_upto <= self.known_end);
        let mut free = 0u32;
        let mut pivots = 0usize;
        for (i, s) in self.slots.iter().enumerate() {
            let col = du + i as u32;
            match s {
                Slot::Solved(d) => {
                    assert_eq!(d.len(), self.symbol_size);
                    if let Some(t) = truth {
                        assert_eq!(d, &t[col as usize], "solved symbol {col} wrong");
                    }
                }
                Slot::Free => free += 1,
                Slot::Pivot(r) => {
                    pivots += 1;
                    assert_eq!(self.rows[*r].pivot, col, "pivot slot -> row mismatch");
                }
            }
            if col < self.solved_upto {
                assert!(matches!(s, Slot::Solved(_)), "hole below solved_upto at {col}");
            } else if col == self.solved_upto {
                assert!(!matches!(s, Slot::Solved(_)), "solved_upto not advanced at {col}");
            }
        }
        assert_eq!(pivots, self.rows.len());
        assert_eq!(self.unsolved, free + pivots as u32);
        assert_eq!(self.dof_missing(), free);
        for (r, row) in self.rows.iter().enumerate() {
            assert!(row.pivot >= self.solved_upto);
            assert!(matches!(self.slots[(row.pivot - du) as usize], Slot::Pivot(x) if x == r));
            assert_eq!(row.coeffs[0], 1, "row not normalized");
            assert!(row.coeffs.len() >= 2, "single row left pending");
            assert_ne!(*row.coeffs.last().unwrap(), 0, "row not trimmed");
            assert!(row.pivot as u64 + row.coeffs.len() as u64 <= self.known_end as u64);
            for (j, &c) in row.coeffs.iter().enumerate().skip(1) {
                if c != 0 {
                    let s = &self.slots[(row.pivot - du) as usize + j];
                    assert!(matches!(s, Slot::Free), "row not reduced at column {}", row.pivot + j as u32);
                }
            }
            if let Some(t) = truth {
                let mut acc = vec![0u8; self.symbol_size];
                for (j, &c) in row.coeffs.iter().enumerate() {
                    gf256::mul_add_row(&mut acc, &t[row.pivot as usize + j], c);
                }
                assert_eq!(acc, row.payload, "pending equation inconsistent with data");
            }
        }
        assert!(self.history.len() <= self.history_cap);
        if let Some(t) = truth {
            let lo = self.history_start();
            for (i, h) in self.history.iter().enumerate() {
                assert_eq!(h, &t[lo as usize + i], "history symbol wrong");
            }
        }
    }
}

#[cfg(test)]
#[path = "coding_tests.rs"]
mod tests;
