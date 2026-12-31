//! Espressif's NVS partition format, read and written in pure Rust: the
//! [`Kv`] seam's home on Track B, where there is no ESP-IDF to ask.
//!
//! **The format** (version 2, what every ESP-IDF since 4.x reads and what
//! `espino-nvs` writes byte for byte with `nvs_partition_gen.py`): a
//! partition is pages of 4,096 bytes. A page starts with a 32-byte header
//! (state, sequence number, version, CRC), then a 32-byte entry-state
//! bitmap (two bits per entry: `11` empty, `10` written, `00` erased),
//! then up to 126 entries of 32 bytes. An entry is a namespace index, a
//! type, a span (entries it occupies), a chunk index, a CRC over its own
//! header, a 16-byte key and 8 bytes of data. A namespace is an entry of
//! type `U8` in namespace 0 whose key is the name and whose value is the
//! index. A primitive is one entry; a string is a header (length and the
//! data's CRC) followed by the bytes in the next entries; a blob is
//! `BLOB_DATA` chunks — each a header plus data entries, never split across
//! a page — and one `BLOB_IDX` entry naming the total size, the chunk count
//! and the first chunk index. Every bit in flash goes only from 1 to 0
//! until a page is erased, which is what lets an entry be added, or marked
//! erased, in place.
//!
//! **What this reads:** everything — primitives, strings, blobs, old
//! single-page blobs — from every page, with the header and data CRCs
//! checked. **What this writes:** blobs, and namespaces as it needs them,
//! and the erasure of any entry; that is what a device key needs
//! (`rusty_esp_mid` stores it as a 32-byte blob under one key, once per
//! lifetime), and it is exactly what ESP-IDF's `nvs_set_blob` leaves in
//! flash, so a partition written here reads under Track A and the other
//! way round. **Reclaiming space:** one page is kept free, as NVS
//! requires, and when every other page is full a `put` compacts: the full
//! page with the most erased entries has its live entries copied, header and
//! span together, into the reserve page, which becomes the active page with
//! the next sequence number, and the old page is erased. Until that erase
//! every value is in flash twice, identical, so a power loss in between
//! loses nothing. Before this (2026-10-04) `put` failed with
//! `BufferTooSmall` once the pages were full: four adoptions and a few
//! setup sessions filled the bench XIAO's 3-page identity partition (E3's
//! C16, run 3: the adoption's record refused by the store).
//!
//! Replacing a value writes the new version whole, under other chunk
//! numbers, and then marks the old one erased, as ESP-IDF does. A power
//! loss in between leaves both: a reader gets the old one, and the next
//! write or removal of that key erases whatever its value is not made of
//! before it does anything else.
//!
//! The flash behind it is the [`Flash`] trait: reads and writes of
//! four-byte-aligned words at partition-relative offsets, and page erase —
//! `esp-storage` on the chip, a `Vec` in the tests. [`NvsKv`] is one
//! namespace of one partition as a [`Kv`].

use core::cell::RefCell;

use crate::error::{Error, Result};
use crate::hal::{Kv, check_key};

/// Bytes per page.
pub const PAGE_SIZE: u32 = 4096;
/// Bytes per entry.
pub const ENTRY_SIZE: u32 = 32;
/// Entries a page holds after its header and bitmap.
pub const ENTRIES_PER_PAGE: u32 = 126;
/// Longest key, as NVS defines it.
pub const MAX_KEY: usize = 15;
/// Longest namespace name.
pub const MAX_NAMESPACE: usize = 15;
/// Pages this reader will index: 256 KB of partition.
pub const MAX_PAGES: usize = 64;

const BITMAP_OFFSET: u32 = 32;
const ENTRIES_OFFSET: u32 = 64;
/// Pages whose verified entry headers the reader remembers (W17).
const VERIFIED_PAGES: usize = 8;
/// Chunk numbers a blob `get` notes on its first scan (W14).
const NOTED: usize = 4;
/// The noted chunks: number, place, header.
type Noted = [Option<(u8, At, Entry)>; NOTED];

const STATE_UNINITIALIZED: u32 = 0xFFFF_FFFF;
const STATE_ACTIVE: u32 = 0xFFFF_FFFE;
const STATE_FULL: u32 = 0xFFFF_FFFC;
const VERSION2: u8 = 0xFE;
const CHUNK_ANY: u8 = 0xFF;

const ENTRY_EMPTY: u8 = 0b11;
const ENTRY_WRITTEN: u8 = 0b10;
const ENTRY_ERASED: u8 = 0b00;

const TYPE_U8: u8 = 0x01;
const TYPE_SZ: u8 = 0x21;
const TYPE_BLOB: u8 = 0x41;
const TYPE_BLOB_DATA: u8 = 0x42;
const TYPE_BLOB_IDX: u8 = 0x48;

/// CRC-32 as NVS computes it: the reflected polynomial, seed `0xFFFFFFFF`,
/// the final inversion — `zlib.crc32(data, 0xFFFFFFFF)`.
#[must_use]
pub fn crc32(data: &[u8]) -> u32 {
    !crc32_update(!0xFFFF_FFFFu32, data)
}

/// The reflected polynomial's remainders, slicing-by-4: `CRC_TABLES[0]` is
/// the one-byte table, and `CRC_TABLES[k][b]` is byte `b` followed by `k`
/// zero bytes, so four bytes fold in one step of four lookups where the
/// bitwise form took thirty-two shift-and-branch steps (W1 for the table,
/// W18 for the slicing; the bitwise form is the tests' oracle).
const CRC_TABLES: [[u32; 256]; 4] = {
    let mut t = [[0u32; 256]; 4];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut i = 0;
    while i < 256 {
        let mut k = 1;
        while k < 4 {
            let prev = t[k - 1][i];
            t[k][i] = (prev >> 8) ^ t[0][(prev & 0xFF) as usize];
            k += 1;
        }
        i += 1;
    }
    t
};

/// Fold a little-endian word into a running CRC.
#[inline(always)]
fn crc32_word(crc: u32, word: u32) -> u32 {
    let x = crc ^ word;
    CRC_TABLES[3][(x & 0xFF) as usize]
        ^ CRC_TABLES[2][((x >> 8) & 0xFF) as usize]
        ^ CRC_TABLES[1][((x >> 16) & 0xFF) as usize]
        ^ CRC_TABLES[0][(x >> 24) as usize]
}

/// Fold a byte into a running CRC.
#[inline(always)]
fn crc32_byte(crc: u32, b: u8) -> u32 {
    (crc >> 8) ^ CRC_TABLES[0][((crc ^ u32::from(b)) & 0xFF) as usize]
}

/// Fold `data` into a running (uninverted) CRC. `data` may start anywhere, so
/// its words are put together from bytes; [`Entry::crc`] and [`Run::crc`]
/// load them whole.
fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    let mut words = data.chunks_exact(4);
    for w in &mut words {
        crc = crc32_word(crc, u32::from_le_bytes([w[0], w[1], w[2], w[3]]));
    }
    for &b in words.remainder() {
        crc = crc32_byte(crc, b);
    }
    crc
}

/// A flash region holding one NVS partition.
///
/// Offsets are relative to the partition. Reads and writes are of whole
/// four-byte words at four-byte offsets (what `esp-storage` accepts); a
/// write only clears bits; [`Flash::erase_page`] sets a whole page to
/// `0xFF`.
pub trait Flash {
    /// Bytes in the partition: a multiple of [`PAGE_SIZE`].
    fn len(&self) -> u32;
    /// Copy `buf.len()` bytes from `offset`.
    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<()>;
    /// Program `data` at `offset`: every `0` bit in `data` clears the bit
    /// in flash, every `1` leaves it.
    fn write(&mut self, offset: u32, data: &[u8]) -> Result<()>;
    /// Set the page at `offset` (a multiple of [`PAGE_SIZE`]) to `0xFF`.
    fn erase_page(&mut self, offset: u32) -> Result<()>;
    /// True when the partition holds no pages.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// One 32-byte entry, on a word boundary: a flash driver reads straight into
/// it, and the CRC takes it a word at a time.
#[derive(Clone, Copy)]
#[repr(align(4))]
struct Entry([u8; 32]);

impl Entry {
    fn ns(&self) -> u8 {
        self.0[0]
    }
    fn ty(&self) -> u8 {
        self.0[1]
    }
    fn span(&self) -> u32 {
        u32::from(self.0[2]).max(1)
    }
    fn chunk(&self) -> u8 {
        self.0[3]
    }
    #[cfg(test)]
    fn key(&self) -> &[u8] {
        let field = &self.0[8..24];
        let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
        &field[..end]
    }
    /// `self.key() == key`, for a key without a NUL in it (none may have
    /// one): `key`'s bytes, then the field's end or a NUL.
    fn is_key(&self, key: &[u8]) -> bool {
        self.0[8..24].starts_with(key) && (key.len() == 16 || self.0[8 + key.len()] == 0)
    }
    fn data(&self) -> &[u8] {
        &self.0[24..32]
    }
    fn u16_at(&self, at: usize) -> u16 {
        u16::from_le_bytes([self.0[at], self.0[at + 1]])
    }
    fn u32_at(&self, at: usize) -> u32 {
        u32::from_le_bytes([self.0[at], self.0[at + 1], self.0[at + 2], self.0[at + 3]])
    }
    /// Word `i` of the eight, in one load.
    #[inline(always)]
    fn word(&self, i: usize) -> u32 {
        <[u8; 4]>::try_from(&self.0[i * 4..i * 4 + 4]).map_or(0, u32::from_le_bytes)
    }
    /// The header CRC: over bytes 0..4 and 8..32.
    fn crc(&self) -> u32 {
        let head = crc32_word(!0xFFFF_FFFFu32, self.word(0));
        !(2..8).fold(head, |crc, i| crc32_word(crc, self.word(i)))
    }
    fn crc_ok(&self) -> bool {
        self.crc() == self.u32_at(4)
    }
    fn seal(&mut self) {
        let crc = self.crc();
        self.0[4..8].copy_from_slice(&crc.to_le_bytes());
    }
    fn new(ns: u8, ty: u8, span: u8, chunk: u8, key: &[u8]) -> Self {
        let mut e = [0xFFu8; 32];
        e[0] = ns;
        e[1] = ty;
        e[2] = span;
        e[3] = chunk;
        e[8..24].fill(0);
        e[8..8 + key.len()].copy_from_slice(key);
        Entry(e)
    }
}

/// Eight entries read together, on a word boundary.
#[repr(align(4))]
struct Run([u8; 8 * ENTRY_SIZE as usize]);

impl Run {
    /// Fold the first `len` bytes into a running CRC.
    fn crc(&self, mut crc: u32, len: usize) -> u32 {
        let len = len.min(self.0.len());
        for word in 0..len / 4 {
            // the mask changes nothing: it shows each index to be in range
            let b = |i: usize| self.0[((word * 4) & 0xFC) | i];
            crc = crc32_word(crc, u32::from_le_bytes([b(0), b(1), b(2), b(3)]));
        }
        let rest = self.0.iter().take(len).skip(len & !3);
        rest.fold(crc, |crc, &b| crc32_byte(crc, b))
    }

    /// True when `count` entries from the `first` of the eight are `0xFF`
    /// throughout. They are found by number, not by walking a slice: from
    /// the start of the buffer the compiler knows each to be on a word
    /// boundary, and would otherwise put every word together from bytes.
    fn is_blank(&self, first: u32, count: u32) -> bool {
        (first..first + count).all(|slot| {
            let at = (slot % 8 * ENTRY_SIZE) as usize;
            let half = |at: usize| {
                <[u8; 16]>::try_from(&self.0[at..at + 16]).map_or(0, u128::from_le_bytes)
            };
            half(at) & half(at + 16) == !0
        })
    }
}

/// Where an entry sits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct At {
    page: u32,
    index: u32,
}

/// A page's header, decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PageHeader {
    state: u32,
    seq: u32,
}

/// An NVS partition over a [`Flash`].
pub struct Nvs<F: Flash> {
    flash: F,
    pages: u32,
    /// Data pages in sequence order (oldest first), then their count.
    order: [u32; MAX_PAGES],
    ordered: usize,
    /// The data pages that are active and those that are full, one bit
    /// each, as their headers said when they were indexed: at open and
    /// after every write to one.
    active: u64,
    full: u64,
    /// The highest sequence number among them, once there is one.
    max_seq: Option<u32>,
    /// The last namespace resolved: its name, the name's length, its index.
    /// Good until a page is erased: a namespace is never removed or
    /// renumbered, but its entry moves with a compaction, and may then lie
    /// behind a damaged one that the lookup has to report (W2 of the
    /// optimization campaign).
    ns_cache: Option<([u8; 16], u8, u8)>,
    /// Entry headers whose CRC has been checked, one bit each, for the
    /// first [`VERIFIED_PAGES`] pages (W17). Entries are only ever written
    /// into empty slots, so nothing short of the page's erase changes a
    /// header that has been checked, and that clears its page.
    verified: [[u64; 2]; VERIFIED_PAGES],
    /// Compactions so far: an [`At`] taken before one may name a page that
    /// has been erased since.
    compactions: u32,
    /// Pages whose empty slots are known to be blank, one bit each. NOR
    /// flash only clears bits, so a slot a power loss left half used (its
    /// bytes down, its bitmap not) must not be written again; a page is
    /// checked before the first append since the partition was opened.
    blank_tail: u64,
    /// Whether the partition has been looked over for a compaction that
    /// lost its power, which the first write or removal does.
    settled: bool,
    /// A write or an erase failed since the pages were indexed: what is
    /// remembered of them may not be so. They are indexed again before
    /// anything else is done.
    unsure: bool,
}

impl<F: Flash> core::fmt::Debug for Nvs<F> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Nvs")
            .field("pages", &self.pages)
            .field("data_pages", &self.ordered)
            .finish_non_exhaustive()
    }
}

impl<F: Flash> Nvs<F> {
    /// Open the partition: index its pages. `InvalidGeometry` when the
    /// flash is not whole pages, fewer than two of them, or more than
    /// [`MAX_PAGES`]; `Corrupt` when a page header fails its CRC.
    pub fn open(flash: F) -> Result<Self> {
        let len = flash.len();
        if len == 0 || len % PAGE_SIZE != 0 {
            return Err(Error::InvalidGeometry);
        }
        let pages = len / PAGE_SIZE;
        if pages < 2 || pages as usize > MAX_PAGES {
            return Err(Error::InvalidGeometry);
        }
        let mut nvs = Nvs {
            flash,
            pages,
            order: [0; MAX_PAGES],
            ordered: 0,
            active: 0,
            full: 0,
            max_seq: None,
            ns_cache: None,
            verified: [[0; 2]; VERIFIED_PAGES],
            compactions: 0,
            blank_tail: 0,
            settled: false,
            unsure: false,
        };
        nvs.index_pages()?;
        Ok(nvs)
    }

    /// The flash back, for a caller that wants to close the partition.
    pub fn into_flash(self) -> F {
        self.flash
    }

    // ---- pages -----------------------------------------------------------

    fn header(&mut self, page: u32) -> Result<PageHeader> {
        let mut h = [0u8; 32];
        self.flash.read(page * PAGE_SIZE, &mut h)?;
        let state = u32::from_le_bytes([h[0], h[1], h[2], h[3]]);
        let seq = u32::from_le_bytes([h[4], h[5], h[6], h[7]]);
        if state == STATE_ACTIVE || state == STATE_FULL {
            if h[8] != VERSION2 {
                return Err(Error::Unsupported);
            }
            let crc = u32::from_le_bytes([h[28], h[29], h[30], h[31]]);
            if crc32(&h[4..28]) != crc {
                return Err(Error::Corrupt);
            }
        }
        Ok(PageHeader { state, seq })
    }

    /// Sort the data pages by sequence number, oldest first.
    fn index_pages(&mut self) -> Result<()> {
        let mut seqs = [0u32; MAX_PAGES];
        let mut n = 0usize;
        let (mut active, mut full) = (0u64, 0u64);
        for page in 0..self.pages {
            let h = self.header(page)?;
            if h.state == STATE_ACTIVE || h.state == STATE_FULL {
                *if h.state == STATE_ACTIVE {
                    &mut active
                } else {
                    &mut full
                } |= 1 << page;
                // insertion sort: MAX_PAGES is small and this runs once
                let mut i = n;
                while i > 0 && seqs[i - 1] > h.seq {
                    seqs[i] = seqs[i - 1];
                    self.order[i] = self.order[i - 1];
                    i -= 1;
                }
                seqs[i] = h.seq;
                self.order[i] = page;
                n += 1;
            }
        }
        self.ordered = n;
        self.active = active;
        self.full = full;
        self.max_seq = n.checked_sub(1).map(|last| seqs[last]);
        Ok(())
    }

    /// `page` was erased: its headers are to be checked again, and the
    /// namespace looked up again.
    fn forget(&mut self, page: u32) {
        self.ns_cache = None;
        if let Some(headers) = self.verified.get_mut(page as usize) {
            *headers = [0; 2];
        }
    }

    /// An operation that writes has failed, and may have left the flash in
    /// between: nothing remembered of it holds any more.
    #[cold]
    #[inline(never)]
    fn failed(&mut self) {
        self.unsure = true;
        self.settled = false;
        self.blank_tail = 0;
        self.ns_cache = None;
        self.verified = [[0; 2]; VERIFIED_PAGES];
    }

    /// Index the pages again after a failure, as an open would.
    fn be_sure(&mut self) -> Result<()> {
        if self.unsure {
            return self.index_again();
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn index_again(&mut self) -> Result<()> {
        self.index_pages()?;
        self.unsure = false;
        Ok(())
    }

    fn bitmap(&mut self, page: u32) -> Result<[u8; 32]> {
        let mut b = [0u8; 32];
        self.flash.read(page * PAGE_SIZE + BITMAP_OFFSET, &mut b)?;
        Ok(b)
    }

    fn entry_state(bitmap: &[u8; 32], index: u32) -> u8 {
        let bit = (index * 2) as usize;
        (bitmap[bit / 8] >> (bit & 7)) & 0b11
    }

    /// The first slot at or after `from` in `state`, `ENTRIES_PER_PAGE`
    /// when there is none: sixteen slots to a word of the bitmap.
    fn next_in(bitmap: &[u8; 32], from: u32, state: u8) -> u32 {
        Self::next_slot(bitmap, from, |word| slots_in(word, state))
    }

    /// The first slot at or after `from` that `slots` picks out of its word
    /// of the bitmap (the low bit of each slot, as [`slots_in`] answers).
    fn next_slot(bitmap: &[u8; 32], from: u32, slots: impl Fn(u32) -> u32) -> u32 {
        let mut mask = !0u32 << ((from % 16) * 2);
        for (i, w) in bitmap
            .chunks_exact(4)
            .enumerate()
            .skip((from / 16) as usize)
        {
            let hit = slots(u32::from_le_bytes([w[0], w[1], w[2], w[3]])) & mask;
            if hit != 0 {
                return (i as u32 * 16 + hit.trailing_zeros() / 2).min(ENTRIES_PER_PAGE);
            }
            mask = !0;
        }
        ENTRIES_PER_PAGE
    }

    /// The slot after the last one that is not empty, 0 when all are.
    fn marked_end(bitmap: &[u8; 32]) -> u32 {
        for (i, w) in bitmap.chunks_exact(4).enumerate().rev() {
            let word = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
            let hit = !slots_in(word, ENTRY_EMPTY) & 0x5555_5555;
            // the two slots the last word has over are not entries
            let hit = if i == 7 { hit & 0x0FFF_FFFF } else { hit };
            if hit != 0 {
                return i as u32 * 16 + (31 - hit.leading_zeros()) / 2 + 1;
            }
        }
        0
    }

    /// The slots of a page in `state`.
    fn count_in(bitmap: &[u8; 32], state: u8) -> u32 {
        // the two slots a page's last word has over are not entries
        bitmap
            .chunks_exact(4)
            .enumerate()
            .map(|(i, w)| {
                let slots = slots_in(u32::from_le_bytes([w[0], w[1], w[2], w[3]]), state);
                (if i == 7 { slots & 0x0FFF_FFFF } else { slots }).count_ones()
            })
            .sum()
    }

    fn entry(&mut self, at: At) -> Result<Entry> {
        let mut e = Entry([0u8; 32]);
        self.read_entry(at, &mut e)?;
        Ok(e)
    }

    fn read_entry(&mut self, at: At, e: &mut Entry) -> Result<()> {
        self.flash.read(
            at.page * PAGE_SIZE + ENTRIES_OFFSET + at.index * ENTRY_SIZE,
            &mut e.0,
        )
    }

    /// Visit every written entry header, oldest page first, in order;
    /// data entries are stepped over by their header's span. The visitor
    /// returns `true` to stop.
    fn scan(&mut self, mut visit: impl FnMut(At, &Entry) -> bool) -> Result<()> {
        // every header and every bitmap is read into the same two places
        let mut e = Entry([0u8; 32]);
        let mut bitmap = [0u8; 32];
        for i in 0..self.ordered {
            let page = self.order[i];
            self.flash
                .read(page * PAGE_SIZE + BITMAP_OFFSET, &mut bitmap)?;
            let mut index = 0u32;
            while index < ENTRIES_PER_PAGE {
                match Self::entry_state(&bitmap, index) {
                    ENTRY_WRITTEN => {
                        let at = At { page, index };
                        self.read_entry(at, &mut e)?;
                        // a header that has been checked is not checked
                        // again (W17): the flash cannot have changed under
                        // it since
                        let (p, w, bit) =
                            (page as usize, (index / 64) as usize, 1u64 << (index % 64));
                        let known = p < VERIFIED_PAGES && self.verified[p][w] & bit != 0;
                        if !known {
                            if !e.crc_ok() {
                                return Err(Error::Corrupt);
                            }
                            if p < VERIFIED_PAGES {
                                self.verified[p][w] |= bit;
                            }
                        }
                        if visit(at, &e) {
                            return Ok(());
                        }
                        index += e.span();
                    }
                    ENTRY_ERASED => {
                        // a rewritten value leaves a run of them: to the
                        // next slot that is not
                        index = Self::next_slot(&bitmap, index, |word| {
                            !slots_in(word, ENTRY_ERASED) & 0x5555_5555
                        });
                    }
                    // an empty slot ends the page: entries are appended in order
                    _ => break,
                }
            }
        }
        Ok(())
    }

    // ---- namespaces ------------------------------------------------------

    fn namespace_index(&mut self, name: &[u8]) -> Result<Option<u8>> {
        if let Some((cached, len, index)) = &self.ns_cache {
            if &cached[..usize::from(*len)] == name {
                return Ok(Some(*index));
            }
        }
        let found = self.namespace_index_scan(name)?;
        if let (Some(index), Ok(len)) = (found, u8::try_from(name.len())) {
            if name.len() <= 16 {
                let mut cached = [0u8; 16];
                cached[..name.len()].copy_from_slice(name);
                self.ns_cache = Some((cached, len, index));
            }
        }
        Ok(found)
    }

    fn namespace_index_scan(&mut self, name: &[u8]) -> Result<Option<u8>> {
        let mut found = None;
        self.scan(|_, e| {
            if e.ns() == 0 && e.ty() == TYPE_U8 && e.is_key(name) {
                found = Some(e.data()[0]);
                true
            } else {
                false
            }
        })?;
        Ok(found)
    }

    /// The smallest namespace index not in use, 1..=254.
    fn free_namespace_index(&mut self) -> Result<u8> {
        let mut used = [false; 256];
        self.scan(|_, e| {
            if e.ns() == 0 && e.ty() == TYPE_U8 {
                used[usize::from(e.data()[0])] = true;
            }
            false
        })?;
        (1..=254u8)
            .find(|&i| !used[usize::from(i)])
            .ok_or(Error::BufferTooSmall { needed: 0 })
    }

    // ---- lookup ----------------------------------------------------------

    /// The `BLOB_DATA` header for chunk `chunk` of `key` in `ns`.
    fn find_chunk(&mut self, ns: u8, key: &[u8], chunk: u8) -> Result<Option<(At, Entry)>> {
        let mut found = None;
        self.scan(|at, e| {
            if e.ns() == ns && e.ty() == TYPE_BLOB_DATA && e.chunk() == chunk && e.is_key(key) {
                found = Some((at, *e));
                true
            } else {
                false
            }
        })?;
        Ok(found)
    }

    /// [`Self::find_chunk`], from the notes of the scan that found the
    /// value when it is among them.
    fn chunk_noted(
        &mut self,
        ns: u8,
        key: &[u8],
        chunk: u8,
        noted: &Noted,
    ) -> Result<Option<(At, Entry)>> {
        match noted.iter().flatten().find(|(n, _, _)| *n == chunk) {
            Some(&(_, at, e)) => Ok(Some((at, e))),
            None => self.find_chunk(ns, key, chunk),
        }
    }

    /// The `stored` data bytes that follow the header at `at`, checked
    /// against `crc`, the first `out.len()` of them into `out`: all of a
    /// blob's, all but the NUL of a string's. They lie in one run, so the
    /// whole words are read in one, straight to where they go. An `out` off
    /// the word boundary gets them entry by entry instead: a flash driver
    /// would have to bounce it, and `esp-storage` does that through 4 KB of
    /// stack.
    fn read_data(&mut self, at: At, stored: usize, crc: u32, out: &mut [u8]) -> Result<()> {
        let first = at.index + 1;
        if first as usize + stored.div_ceil(ENTRY_SIZE as usize) > ENTRIES_PER_PAGE as usize {
            return Err(Error::Corrupt);
        }
        let from = at.page * PAGE_SIZE + ENTRIES_OFFSET + first * ENTRY_SIZE;
        let mut running = !0xFFFF_FFFFu32;
        let mut done = 0usize;
        while done < stored {
            let rest = &mut out[done..];
            let whole = rest.len() & !3;
            if whole > 0 && rest.as_ptr() as usize % 4 == 0 {
                self.flash.read(from + done as u32, &mut rest[..whole])?;
                running = crc32_update(running, &rest[..whole]);
                done += whole;
            } else {
                let mut e = Entry([0; ENTRY_SIZE as usize]);
                let take = (stored - done).min(e.0.len());
                self.flash
                    .read(from + done as u32, &mut e.0[..take.next_multiple_of(4)])?;
                running = crc32_update(running, &e.0[..take]);
                let kept = take.min(rest.len());
                rest[..kept].copy_from_slice(&e.0[..kept]);
                done += take;
            }
        }
        if !running != crc {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    /// The length of the value under `key` in `ns`, with its bytes in
    /// `out` when it fits: strings without their NUL, primitives as
    /// little-endian bytes, blobs assembled from their chunks. `Ok(None)`
    /// when the namespace or the key is absent; `BufferTooSmall` names the
    /// length when `out` is short.
    pub fn get(&mut self, ns: &str, key: &str, out: &mut [u8]) -> Result<Option<usize>> {
        check_namespace(ns)?;
        check_key(key)?;
        self.be_sure()?;
        let Some(ns) = self.namespace_index(ns.as_bytes())? else {
            return Ok(None);
        };
        // a blob's chunks are found by key too; the index is what names the
        // value. On the way to it, the first header of each chunk number of
        // this key is noted (W14), so the chunks need no second scan.
        let mut noted: Noted = [None; NOTED];
        let Some((at, e)) = self.find_not_chunk_noting(ns, key.as_bytes(), &mut noted)? else {
            return Ok(None);
        };
        match e.ty() {
            TYPE_BLOB_IDX => {
                let total = e.u32_at(24) as usize;
                let count = e.0[28];
                let start = e.0[29];
                if out.len() < total {
                    return Err(Error::BufferTooSmall { needed: total });
                }
                let mut done = 0usize;
                for c in 0..count {
                    let chunk = start.wrapping_add(c);
                    let found = self.chunk_noted(ns, key.as_bytes(), chunk, &noted)?;
                    let Some((cat, ce)) = found else {
                        return Err(Error::Corrupt);
                    };
                    let size = usize::from(ce.u16_at(24));
                    if done + size > total {
                        return Err(Error::Corrupt);
                    }
                    self.read_data(cat, size, ce.u32_at(28), &mut out[done..done + size])?;
                    done += size;
                }
                if done != total {
                    return Err(Error::Corrupt);
                }
                Ok(Some(total))
            }
            TYPE_SZ | TYPE_BLOB => {
                let stored = usize::from(e.u16_at(24));
                let crc = e.u32_at(28);
                // a string is stored with its NUL and handed back without
                let want = if e.ty() == TYPE_SZ {
                    stored.saturating_sub(1)
                } else {
                    stored
                };
                if out.len() < want {
                    return Err(Error::BufferTooSmall { needed: want });
                }
                self.read_data(at, stored, crc, &mut out[..want])?;
                Ok(Some(want))
            }
            ty => {
                let width = match ty & 0x0F {
                    0x01 => 1,
                    0x02 => 2,
                    0x04 => 4,
                    0x08 => 8,
                    _ => return Err(Error::Unsupported),
                };
                if out.len() < width {
                    return Err(Error::BufferTooSmall { needed: width });
                }
                out[..width].copy_from_slice(&e.data()[..width]);
                Ok(Some(width))
            }
        }
    }

    /// The entry that names the value under `key` in `ns` (its `BLOB_DATA`
    /// chunks carry the key too, and are not it), noting the first header
    /// of each chunk number of `key` it passes (up to [`NOTED`] numbers; the
    /// first occurrence only, so a noted chunk is the one `find_chunk` would
    /// find).
    fn find_not_chunk_noting(
        &mut self,
        ns: u8,
        key: &[u8],
        noted: &mut Noted,
    ) -> Result<Option<(At, Entry)>> {
        let mut found = None;
        self.scan(|at, e| {
            if e.ns() != ns || !e.is_key(key) {
                return false;
            }
            if e.ty() != TYPE_BLOB_DATA {
                found = Some((at, *e));
                return true;
            }
            let chunk = e.chunk();
            // the first occurrence of a number only; with no slot free the
            // number is simply not noted and its lookup scans
            if !noted.iter().flatten().any(|(n, _, _)| *n == chunk) {
                if let Some(free) = noted.iter_mut().find(|slot| slot.is_none()) {
                    *free = Some((chunk, at, *e));
                }
            }
            false
        })?;
        Ok(found)
    }

    fn find_not_chunk(&mut self, ns: u8, key: &[u8]) -> Result<Option<(At, Entry)>> {
        let mut found = None;
        self.scan(|at, e| {
            if e.ns() == ns && e.ty() != TYPE_BLOB_DATA && e.is_key(key) {
                found = Some((at, *e));
                true
            } else {
                false
            }
        })?;
        Ok(found)
    }

    /// The value under `key` in `ns`, the one a reader gets, after erasing
    /// whatever else is there under that key: the chunks of a write that
    /// lost its power before its index was down, or the whole new version
    /// of one that lost it before the old version was erased. Left alone,
    /// either answers for the next version written under its chunk numbers.
    /// The value's own chunks are noted on the way, as a `get` notes them.
    fn only_value(&mut self, ns: u8, key: &[u8], noted: &mut Noted) -> Result<Option<(At, Entry)>> {
        let mut value: Option<(At, Entry)> = None;
        let mut twice = false;
        let mut seen = ChunkSet::default();
        self.scan(|at, e| {
            if e.ns() == ns && e.is_key(key) {
                if e.ty() == TYPE_BLOB_DATA {
                    if !seen.insert(e.chunk()) {
                        twice = true;
                    } else if let Some(free) = noted.iter_mut().find(|slot| slot.is_none()) {
                        *free = Some((e.chunk(), at, *e));
                    }
                } else if value.is_none() {
                    value = Some((at, *e));
                } else {
                    twice = true;
                }
            }
            false
        })?;
        let own = ChunkSet::of(value.as_ref().map(|(_, e)| e));
        if !twice && seen.within(&own) {
            return Ok(value);
        }
        loop {
            let mut stray = None;
            let mut index = false;
            let mut kept = ChunkSet::default();
            self.scan(|at, e| {
                if e.ns() != ns || !e.is_key(key) {
                    return false;
                }
                let keep = if e.ty() == TYPE_BLOB_DATA {
                    own.contains(e.chunk()) && kept.insert(e.chunk())
                } else {
                    !core::mem::replace(&mut index, true)
                };
                if !keep {
                    stray = Some((at, *e));
                }
                !keep
            })?;
            let Some((at, e)) = stray else {
                return Ok(value);
            };
            self.erase_span(at, &e)?;
        }
    }

    // ---- writing ---------------------------------------------------------

    /// Clear bits in the entry-state bitmap: the two bits of `index` to
    /// `state`.
    fn mark(&mut self, page: u32, index: u32, state: u8) -> Result<()> {
        self.mark_run(page, index, 1, state)
    }

    /// [`Self::mark`] for the `count` slots from `first`, a word of the
    /// bitmap (sixteen slots) at a time and the last slots first: a value's
    /// header is in front of its data, and must not be erased before it.
    fn mark_run(&mut self, page: u32, first: u32, count: u32, state: u8) -> Result<()> {
        let mut end = first + count;
        while end > first {
            let start = first.max((end - 1) & !15);
            // two bits a slot, from `start` to `end` within their word
            let slots = (!0u32 >> (32 - 2 * (end - start))) << (2 * (start % 16));
            let at = page * PAGE_SIZE + BITMAP_OFFSET + start / 16 * 4;
            // a `1` leaves its bit as it is, so the other slots of the word
            // need not be read first
            let word = !slots | (u32::from(state) * 0x5555_5555);
            self.flash.write(at, &word.to_le_bytes())?;
            end = start;
        }
        Ok(())
    }

    /// The slot the next entry of `page` goes to, or `ENTRIES_PER_PAGE`
    /// when it is full: the first empty one, with only blank slots after it.
    ///
    /// A write that lost its power leaves slots with bytes in them behind
    /// the last entry: marked (a value's data goes down before its header)
    /// or not. The first time a page is asked for since the partition was
    /// opened, those are marked erased and stepped over, as ESP-IDF does
    /// when it loads a page; writing into them would `AND` two values.
    fn next_free(&mut self, page: u32) -> Result<u32> {
        let bitmap = self.bitmap(page)?;
        let free = Self::next_in(&bitmap, 0, ENTRY_EMPTY);
        if self.blank_tail & (1 << page) != 0 {
            return Ok(free);
        }
        let mut end = Self::marked_end(&bitmap).max(free);
        let mut run = Run([0; 8 * ENTRY_SIZE as usize]);
        for first in (free..ENTRIES_PER_PAGE).step_by(8) {
            let slots = (ENTRIES_PER_PAGE - first).min(8);
            self.flash.read(
                page * PAGE_SIZE + ENTRIES_OFFSET + first * ENTRY_SIZE,
                &mut run.0[..(slots * ENTRY_SIZE) as usize],
            )?;
            if !run.is_blank(0, slots) {
                let last = (0..slots).rev().find(|&slot| !run.is_blank(slot, 1));
                end = end.max(first + last.map_or(0, |slot| slot + 1));
            }
        }
        self.mark_run(page, free, end - free, ENTRY_ERASED)?;
        self.blank_tail |= 1 << page;
        Ok(end)
    }

    /// The active page, if there is one: the oldest, were there several.
    fn active_page(&self) -> Option<u32> {
        let data = &self.order[..self.ordered];
        data.iter().copied().find(|&p| self.active & (1 << p) != 0)
    }

    /// Bring a free page into use as the active one: erase it if it is not
    /// blank, write its header with the next sequence number. The last free
    /// page is the reserve NVS keeps: rather than take it, a full page with
    /// erased entries is compacted into it ([`Self::compact`]), and the
    /// compacted page comes back as the active one. `entries` is what the
    /// caller wants room for.
    fn activate_page(&mut self, entries: u32) -> Result<u32> {
        let mut free = self.free_pages();
        let Some(page) = free.next() else {
            return Err(Error::BufferTooSmall { needed: 0 });
        };
        if free.next().is_none() {
            return self.compact(page, entries);
        }
        self.start_page(page)?;
        Ok(page)
    }

    /// The pages that hold no data.
    fn free_pages(&self) -> impl Iterator<Item = u32> + use<F> {
        let data = self.active | self.full;
        (0..self.pages).filter(move |page| data & (1 << page) == 0)
    }

    /// True when every byte of `page` is `0xFF`.
    fn is_blank(&mut self, page: u32) -> Result<bool> {
        let mut run = Run([0; 8 * ENTRY_SIZE as usize]);
        for at in (0..PAGE_SIZE).step_by(run.0.len()) {
            self.flash.read(page * PAGE_SIZE + at, &mut run.0)?;
            if !run.is_blank(0, 8) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `page`, free, becomes the active page with the next sequence number
    /// (erased first unless blank, all of it: an erase cut short can leave
    /// a blank header over old bytes).
    fn start_page(&mut self, page: u32) -> Result<()> {
        let state = self.header(page)?.state;
        let known = self.blank_tail & (1 << page) != 0;
        if state != STATE_UNINITIALIZED || !(known || self.is_blank(page)?) {
            self.flash.erase_page(page * PAGE_SIZE)?;
        }
        self.blank_tail |= 1 << page;
        let seq = self.max_seq.map_or(0, |m| m.wrapping_add(1));
        let mut h = [0xFFu8; 32];
        h[0..4].copy_from_slice(&STATE_ACTIVE.to_le_bytes());
        h[4..8].copy_from_slice(&seq.to_le_bytes());
        h[8] = VERSION2;
        let crc = crc32(&h[4..28]);
        h[28..32].copy_from_slice(&crc.to_le_bytes());
        self.flash.write(page * PAGE_SIZE, &h)?;
        self.reindex(page)
    }

    /// Take in the header just written to `page`, read back and checked:
    /// only that page's place in the index can have changed.
    fn reindex(&mut self, page: u32) -> Result<()> {
        let h = self.header(page)?;
        let bit = 1 << page;
        let new = (self.active | self.full) & bit == 0;
        // a page new to the index is the newest, unless the sequence wrapped
        let last = !new || self.max_seq.is_none_or(|m| h.seq > m);
        let set = match h.state {
            STATE_ACTIVE if last => &mut self.active,
            STATE_FULL if last => &mut self.full,
            _ => return self.index_pages(),
        };
        *set |= bit;
        if h.state == STATE_FULL {
            self.active &= !bit;
        }
        if new {
            self.order[self.ordered] = page;
            self.ordered += 1;
            self.max_seq = Some(h.seq);
        }
        Ok(())
    }

    /// Take `page`, erased, out of the index.
    fn unindex(&mut self, page: u32) -> Result<()> {
        let pages = &mut self.order[..self.ordered];
        if pages.last() == Some(&page) {
            // the highest number goes with it, which a compaction does only
            // once the numbers have wrapped
            return self.index_pages();
        }
        if let Some(i) = pages.iter().position(|&p| p == page) {
            pages.copy_within(i + 1.., i);
            self.ordered -= 1;
        }
        self.active &= !(1 << page);
        self.full &= !(1 << page);
        Ok(())
    }

    /// Reclaim the erased entries of one full page, into the reserve page
    /// `target`: the full page with the most erased entries is the victim;
    /// its live entries are copied, each header with the data entries of its
    /// span, into `target`, which becomes the active page; then the victim
    /// is erased and is the new reserve. Until that erase every value is in
    /// flash twice, identical. `Err(BufferTooSmall)` when no full page has
    /// anything to reclaim: the partition is truly full.
    ///
    /// A page that would come back with `entries` free slots goes before one
    /// that would not, and counts even with nothing erased on it: a scrub, or
    /// a write that failed, marks the active page full with its slots unused,
    /// and nothing else would give them back. With `entries` 0 only erased
    /// entries count.
    fn compact(&mut self, target: u32, entries: u32) -> Result<u32> {
        let mut victim: Option<(u32, (bool, u32))> = None;
        for page in 0..self.pages {
            if self.full & (1 << page) == 0 {
                continue;
            }
            let bitmap = self.bitmap(page)?;
            let erased = Self::count_in(&bitmap, ENTRY_ERASED);
            let written = Self::count_in(&bitmap, ENTRY_WRITTEN);
            let roomy = entries > 0 && ENTRIES_PER_PAGE - written >= entries;
            let gain = (roomy, erased);
            if gain > (false, 0) && victim.is_none_or(|(_, most)| gain > most) {
                victim = Some((page, gain));
            }
        }
        let Some((victim, _)) = victim else {
            return Err(Error::BufferTooSmall { needed: 0 });
        };
        self.start_page(target)?;
        let bitmap = self.bitmap(victim)?;
        let mut i = 0u32;
        let mut free = 0u32;
        let mut run = Run([0; 8 * ENTRY_SIZE as usize]);
        loop {
            i = Self::next_in(&bitmap, i, ENTRY_WRITTEN);
            if i >= ENTRIES_PER_PAGE {
                break;
            }
            let e = self.entry(At {
                page: victim,
                index: i,
            })?;
            let span = e.span().clamp(1, ENTRIES_PER_PAGE - i);
            // header and data in runs of up to eight entries, the data's
            // marks before the header's
            let from = victim * PAGE_SIZE + ENTRIES_OFFSET + i * ENTRY_SIZE;
            let to = target * PAGE_SIZE + ENTRIES_OFFSET + free * ENTRY_SIZE;
            let bytes = span * ENTRY_SIZE;
            for at in (0..bytes).step_by(run.0.len()) {
                let run = &mut run.0[..(bytes - at).min(8 * ENTRY_SIZE) as usize];
                self.flash.read(from + at, run)?;
                self.flash.write(to + at, run)?;
            }
            self.mark_run(target, free, span, ENTRY_WRITTEN)?;
            free += span;
            i += span;
        }
        self.flash.erase_page(victim * PAGE_SIZE)?;
        self.blank_tail |= 1 << victim;
        self.compactions = self.compactions.wrapping_add(1);
        self.forget(victim);
        self.unindex(victim)?;
        Ok(target)
    }

    /// Undo a compaction that lost its power between the first entry copied
    /// and the old page's erase, before anything is written: the newest page
    /// is then a copy of part of an older one, and holds a second version of
    /// each value that no later write or removal would find. The older page
    /// is whole until its erase, so the copy is what goes. A newest page
    /// with anything of its own on it is left as it is.
    fn settle(&mut self) -> Result<()> {
        if self.settled {
            return Ok(());
        }
        self.be_sure()?;
        if self.ordered >= 2 {
            let newest = self.order[self.ordered - 1];
            let bitmap = self.bitmap(newest)?;
            let undo = match Self::entry_state(&bitmap, 0) {
                // nothing copied yet: only the reserve is to be given back
                ENTRY_EMPTY => self.ordered as u32 == self.pages,
                ENTRY_WRITTEN => {
                    let mut copy = false;
                    for i in 0..self.ordered - 1 {
                        copy = copy || self.is_copy(newest, &bitmap, self.order[i])?;
                    }
                    copy
                }
                _ => false,
            };
            if undo {
                self.flash.erase_page(newest * PAGE_SIZE)?;
                self.blank_tail |= 1 << newest;
                self.forget(newest);
                self.index_pages()?;
            }
        }
        self.settled = true;
        Ok(())
    }

    /// True when the entries of `page` are the first live entries of `of`,
    /// in order: what a compaction of `of` into `page` writes. An entry's
    /// header carries its key, its size and its data's CRC, so headers that
    /// are equal name equal values.
    fn is_copy(&mut self, page: u32, bitmap: &[u8; 32], of: u32) -> Result<bool> {
        let live = self.bitmap(of)?;
        let (mut index, mut from) = (0, 0);
        while index < ENTRIES_PER_PAGE && Self::entry_state(bitmap, index) == ENTRY_WRITTEN {
            from = Self::next_in(&live, from, ENTRY_WRITTEN);
            if from >= ENTRIES_PER_PAGE {
                return Ok(false);
            }
            let e = self.entry(At { page, index })?;
            if self
                .entry(At {
                    page: of,
                    index: from,
                })?
                .0
                != e.0
            {
                return Ok(false);
            }
            index += e.span();
            from += e.span();
        }
        // an erased slot after the copies is a value that came later
        Ok(index >= ENTRIES_PER_PAGE || Self::entry_state(bitmap, index) == ENTRY_EMPTY)
    }

    /// Erase every value that is no longer live from the flash itself.
    ///
    /// NVS rewrites and removes by marking the old entry erased in its
    /// page's bitmap: the old bytes stay on the flash until that page is
    /// erased, which only a full partition's compaction ever does. For a
    /// secret that was rewritten -- a passphrase sealed where it lay, a key
    /// rotated -- that leaves the old value readable off a dumped flash
    /// (found 2026-10-15 on an encrypted C6: the settings sealed, the
    /// plaintext still there). This compacts every page that holds an erased
    /// entry, so each such page is erased once its live entries are copied
    /// out. Returns the pages scrubbed. Every live value survives it, as
    /// [`Self::compact`] guarantees for one page.
    pub fn scrub(&mut self) -> Result<u32> {
        let done = self.scrub_in();
        if done.is_err() {
            self.failed();
        }
        done
    }

    fn scrub_in(&mut self) -> Result<u32> {
        let mut scrubbed = 0;
        self.settle()?;
        // what a cut-off write left behind the last entry is stale too, and
        // must not be taken for entries when its page is compacted
        if let Some(active) = self.active_page() {
            self.next_free(active)?;
        }
        loop {
            let mut stale = false;
            for page in 0..self.pages {
                if (self.active | self.full) & (1 << page) == 0 {
                    continue;
                }
                let bitmap = self.bitmap(page)?;
                if Self::next_in(&bitmap, 0, ENTRY_ERASED) < ENTRIES_PER_PAGE {
                    stale = true;
                    break;
                }
            }
            if !stale {
                return Ok(scrubbed);
            }
            // one active page at a time: the current one becomes full, so it
            // can be a victim and the compacted page is the only active one
            if let Some(active) = self.active_page() {
                self.mark_full(active)?;
            }
            let Some(page) = self.free_pages().next() else {
                return Err(Error::BufferTooSmall { needed: 0 });
            };
            self.compact(page, 0)?;
            scrubbed += 1;
        }
    }

    fn mark_full(&mut self, page: u32) -> Result<()> {
        self.flash
            .write(page * PAGE_SIZE, &STATE_FULL.to_le_bytes())?;
        self.reindex(page)
    }

    /// The active page with at least `entries` free slots, moving to a
    /// fresh page when the current one is short. A fresh page may be a
    /// compacted one with entries already on it; one that is still short is
    /// marked full and the next taken, once.
    fn page_with_room(&mut self, entries: u32) -> Result<(u32, u32)> {
        if let Some(page) = self.active_page() {
            let free = self.next_free(page)?;
            if ENTRIES_PER_PAGE - free >= entries {
                return Ok((page, free));
            }
            self.mark_full(page)?;
        }
        for _ in 0..2 {
            let page = self.activate_page(entries)?;
            let free = self.next_free(page)?;
            if ENTRIES_PER_PAGE - free >= entries {
                return Ok((page, free));
            }
            self.mark_full(page)?;
        }
        Err(Error::BufferTooSmall {
            needed: entries as usize,
        })
    }

    /// Write one entry at a slot and mark it written.
    fn write_entry(&mut self, at: At, e: &Entry) -> Result<()> {
        self.flash.write(
            at.page * PAGE_SIZE + ENTRIES_OFFSET + at.index * ENTRY_SIZE,
            &e.0,
        )?;
        self.mark(at.page, at.index, ENTRY_WRITTEN)
    }

    /// Write `data` into the entries after `at` (already counted in the
    /// caller's room), eight entries at a time and the last word padded with
    /// `0xFF` as the rest of its entry already is, then mark them written.
    /// The bytes go through the stack: `data` may be off the word boundary,
    /// or in the flash itself. Answers the CRC of `data`, taken on the way.
    fn write_data(&mut self, at: At, data: &[u8]) -> Result<u32> {
        let first = at.index + 1;
        let mut to = at.page * PAGE_SIZE + ENTRIES_OFFSET + first * ENTRY_SIZE;
        let mut run = Run([0xFF; 8 * ENTRY_SIZE as usize]);
        let mut crc = !0xFFFF_FFFFu32;
        for part in data.chunks(run.0.len()) {
            let words = part.len().next_multiple_of(4);
            run.0[..part.len()].copy_from_slice(part);
            run.0[part.len()..words].fill(0xFF);
            crc = run.crc(crc, part.len());
            self.flash.write(to, &run.0[..words])?;
            to += words as u32;
        }
        self.mark_run(
            at.page,
            first,
            data.len().div_ceil(ENTRY_SIZE as usize) as u32,
            ENTRY_WRITTEN,
        )?;
        Ok(!crc)
    }

    /// Mark the entries of the value at `at` erased: its header and, for a
    /// string or a chunk, the data entries its span covers. The header goes
    /// last: a data entry left marked with its header gone would be read as
    /// a header itself, and the page as corrupt from there on.
    fn erase_span(&mut self, at: At, e: &Entry) -> Result<()> {
        let span = e.span().min(ENTRIES_PER_PAGE - at.index);
        self.mark_run(at.page, at.index, span, ENTRY_ERASED)
    }

    /// The namespace's index, creating the namespace when it is new.
    fn namespace_index_or_create(&mut self, name: &[u8]) -> Result<u8> {
        if let Some(i) = self.namespace_index(name)? {
            return Ok(i);
        }
        let i = self.free_namespace_index()?;
        let (page, index) = self.page_with_room(1)?;
        let mut e = Entry::new(0, TYPE_U8, 1, CHUNK_ANY, name);
        e.0[24] = i;
        e.seal();
        self.write_entry(At { page, index }, &e)?;
        Ok(i)
    }

    /// Remove `key` from `ns`, whatever its type; `Ok(false)` when it was
    /// not there.
    pub fn remove(&mut self, ns: &str, key: &str) -> Result<bool> {
        check_namespace(ns)?;
        check_key(key)?;
        self.be_sure()?;
        let Some(ns) = self.namespace_index(ns.as_bytes())? else {
            return Ok(false);
        };
        let done = self.remove_in(ns, key.as_bytes());
        if done.is_err() {
            self.failed();
        }
        done
    }

    fn remove_in(&mut self, ns: u8, key: &[u8]) -> Result<bool> {
        self.settle()?;
        let mut noted: Noted = [None; NOTED];
        let Some((at, e)) = self.only_value(ns, key, &mut noted)? else {
            return Ok(false);
        };
        self.erase_value(ns, key, at, &e, &noted)?;
        Ok(true)
    }

    /// Mark the value named by the entry at `at` erased, its chunks too.
    fn erase_value(&mut self, ns: u8, key: &[u8], at: At, e: &Entry, noted: &Noted) -> Result<()> {
        if e.ty() != TYPE_BLOB_IDX {
            return self.erase_span(at, e);
        }
        // the index first, so a reader never sees an index without its chunks
        self.mark(at.page, at.index, ENTRY_ERASED)?;
        for c in 0..e.0[28] {
            let chunk = e.0[29].wrapping_add(c);
            if let Some((cat, ce)) = self.chunk_noted(ns, key, chunk, noted)? {
                self.erase_span(cat, &ce)?;
            }
        }
        Ok(())
    }

    /// Store `value` as a blob under `key` in `ns`, replacing what was
    /// there. The new value is written whole before the old one is erased,
    /// under the other chunk version (chunk numbers from 0 or from 128, as
    /// ESP-IDF alternates them), so a reader sees the old value or the new
    /// one and never a mix; a write that fails erases what it wrote and
    /// leaves the old value as it was. `BufferTooSmall { needed: 0 }` when
    /// the partition's pages are used up (one is always kept free);
    /// `InvalidFormat` for an empty value, a value of more than 127 chunks,
    /// or a name outside the rules.
    pub fn put_blob(&mut self, ns: &str, key: &str, value: &[u8]) -> Result<()> {
        check_namespace(ns)?;
        check_key(key)?;
        if value.is_empty() || value.len() > 0xFFFF * 64 {
            return Err(Error::InvalidFormat);
        }
        let done = self.put_blob_in(ns.as_bytes(), key.as_bytes(), value);
        if done.is_err() {
            self.failed();
        }
        done
    }

    fn put_blob_in(&mut self, ns: &[u8], key: &[u8], value: &[u8]) -> Result<()> {
        self.settle()?;
        let ns = self.namespace_index_or_create(ns)?;
        // the value there now decides the new version's chunk numbers
        let mut noted: Noted = [None; NOTED];
        let old = self.only_value(ns, key, &mut noted)?;
        let start = match old {
            Some((_, e)) if e.ty() == TYPE_BLOB_IDX => e.0[29] ^ 0x80,
            _ => 0,
        };
        let compactions = self.compactions;
        let mut written: u8 = 0;
        match self.write_blob(ns, key, value, start, &mut written) {
            Ok(()) => {}
            Err(e) => {
                // the chunks this write put down go; the old value stays.
                // Half a compaction goes first, or its copies of them stay;
                // on a flash that refuses that, it is left for the next write
                self.failed();
                if self.settle().is_err() {
                    return Err(e);
                }
                for c in 0..written {
                    if let Some((cat, ce)) = self.find_chunk(ns, key, start.wrapping_add(c))? {
                        self.erase_span(cat, &ce)?;
                    }
                }
                return Err(e);
            }
        }
        // the new index is down: the old value goes, index first. Making
        // room may have compacted the page it was on; it is still in front
        // of the new one, wherever it went
        let Some((mut at, mut e)) = old else {
            return Ok(());
        };
        if self.compactions != compactions {
            noted = [None; NOTED];
            let Some(moved) = self.find_not_chunk(ns, key)? else {
                return Ok(());
            };
            (at, e) = moved;
        }
        self.erase_value(ns, key, at, &e, &noted)
    }

    /// The chunks of `value` numbered from `start`, then its index;
    /// `written` counts the chunks put down, for the caller to undo.
    fn write_blob(
        &mut self,
        ns: u8,
        key: &[u8],
        value: &[u8],
        start: u8,
        written: &mut u8,
    ) -> Result<()> {
        // chunks as large as the page's tail allows, as the reference writes
        // them; the index after the last, on a fresh page if the tail is short
        let mut offset = 0usize;
        let mut remaining = value.len();
        loop {
            if *written >= 127 {
                return Err(Error::InvalidFormat);
            }
            // room for a header and at least one data entry
            let (page, free) = self.page_with_room(2)?;
            let tailroom = ((ENTRIES_PER_PAGE - free - 1) * ENTRY_SIZE) as usize;
            let chunk_size = remaining.min(tailroom);
            let chunk = &value[offset..offset + chunk_size];
            let data_entries = chunk_size.div_ceil(ENTRY_SIZE as usize);
            let mut e = Entry::new(
                ns,
                TYPE_BLOB_DATA,
                u8::try_from(data_entries + 1).map_err(|_| Error::InvalidFormat)?,
                start.wrapping_add(*written),
                key,
            );
            e.0[24..26].copy_from_slice(&(chunk_size as u16).to_le_bytes());
            let at = At { page, index: free };
            // data first, header last: an interrupted write leaves no header
            let crc = self.write_data(at, chunk)?;
            e.0[28..32].copy_from_slice(&crc.to_le_bytes());
            e.seal();
            self.write_entry(at, &e)?;
            *written += 1;
            offset += chunk_size;
            remaining -= chunk_size;
            if remaining > 0 || tailroom - chunk_size < ENTRY_SIZE as usize {
                self.mark_full(page)?;
            }
            if remaining == 0 {
                let (page, free) = self.page_with_room(1)?;
                let mut idx = Entry::new(ns, TYPE_BLOB_IDX, 1, CHUNK_ANY, key);
                idx.0[24..28].copy_from_slice(&(value.len() as u32).to_le_bytes());
                idx.0[28] = *written;
                idx.0[29] = start;
                idx.seal();
                self.write_entry(At { page, index: free }, &idx)?;
                return Ok(());
            }
        }
    }
}

/// Of sixteen slots' states, two bits each, the low bit of each slot that is
/// in `state`.
fn slots_in(word: u32, state: u8) -> u32 {
    let differ = word ^ (u32::from(state) * 0x5555_5555);
    !(differ | (differ >> 1)) & 0x5555_5555
}

/// A set of chunk numbers.
#[derive(Default)]
struct ChunkSet([u32; 8]);

impl ChunkSet {
    /// The numbers the value `e` is made of: none unless it is a blob's index.
    fn of(e: Option<&Entry>) -> Self {
        let mut set = ChunkSet::default();
        if let Some(e) = e.filter(|e| e.ty() == TYPE_BLOB_IDX) {
            for c in 0..e.0[28] {
                set.insert(e.0[29].wrapping_add(c));
            }
        }
        set
    }
    fn contains(&self, n: u8) -> bool {
        self.0[usize::from(n / 32)] & (1 << (n % 32)) != 0
    }
    /// Add `n`; false when it was there already.
    fn insert(&mut self, n: u8) -> bool {
        let new = !self.contains(n);
        self.0[usize::from(n / 32)] |= 1 << (n % 32);
        new
    }
    fn within(&self, other: &Self) -> bool {
        self.0.iter().zip(&other.0).all(|(a, b)| a & !b == 0)
    }
}

fn check_namespace(ns: &str) -> Result<()> {
    if ns.is_empty() || ns.len() > MAX_NAMESPACE || ns.bytes().any(|b| b == 0 || b >= 0x80) {
        return Err(Error::InvalidFormat);
    }
    Ok(())
}

/// One namespace of one NVS partition as a [`Kv`]: `get` reads a value of
/// any type, `put` writes a blob (what ESP-IDF's `set_blob` writes, so the
/// two tracks read each other's), `remove` erases.
pub struct NvsKv<F: Flash> {
    nvs: RefCell<Nvs<F>>,
    namespace: [u8; MAX_NAMESPACE],
    namespace_len: usize,
}

impl<F: Flash> core::fmt::Debug for NvsKv<F> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NvsKv")
            .field("namespace", &self.namespace())
            .finish_non_exhaustive()
    }
}

impl<F: Flash> NvsKv<F> {
    /// `namespace` on the partition `flash` holds.
    pub fn open(flash: F, namespace: &str) -> Result<Self> {
        check_namespace(namespace)?;
        let mut name = [0u8; MAX_NAMESPACE];
        name[..namespace.len()].copy_from_slice(namespace.as_bytes());
        Ok(NvsKv {
            nvs: RefCell::new(Nvs::open(flash)?),
            namespace: name,
            namespace_len: namespace.len(),
        })
    }

    /// The namespace this reads and writes.
    #[must_use]
    pub fn namespace(&self) -> &str {
        core::str::from_utf8(&self.namespace[..self.namespace_len]).unwrap_or("")
    }

    /// The partition, for anything beyond this namespace.
    pub fn partition(&self) -> core::cell::RefMut<'_, Nvs<F>> {
        self.nvs.borrow_mut()
    }
}

impl<F: Flash> Kv for NvsKv<F> {
    fn get(&self, key: &str, out: &mut [u8]) -> Result<Option<usize>> {
        let ns = self.namespace();
        self.nvs.borrow_mut().get(ns, key, out)
    }

    fn put(&mut self, key: &str, value: &[u8]) -> Result<()> {
        let ns = self.namespace();
        self.nvs.borrow_mut().put_blob(ns, key, value)
    }

    fn remove(&mut self, key: &str) -> Result<bool> {
        let ns = self.namespace();
        self.nvs.borrow_mut().remove(ns, key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bitwise CRC the reader used before the table (W1): the oracle.
    fn crc32_bitwise(data: &[u8]) -> u32 {
        let mut crc = !0xFFFF_FFFFu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    #[test]
    fn the_table_crc_is_the_bitwise_crc_for_every_length_and_byte() {
        let mut x = 0x2545_F491u32;
        let data: Vec<u8> = (0..4096)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect();
        for len in 0..300 {
            assert_eq!(
                crc32(&data[..len]),
                crc32_bitwise(&data[..len]),
                "len {len}"
            );
        }
        assert_eq!(crc32(&data), crc32_bitwise(&data));
        for b in 0..=255u8 {
            assert_eq!(crc32(&[b]), crc32_bitwise(&[b]), "byte {b}");
        }
        // zlib's check value
        assert_eq!(
            crc32(b"123456789") ^ 0xFFFF_FFFF ^ 0xFFFF_FFFF,
            crc32_bitwise(b"123456789")
        );
    }
    use std::vec;
    use std::vec::Vec;

    /// NOR flash in memory: a write clears bits, an erase sets a page, and
    /// every access is word-aligned or the test fails.
    struct RamFlash(Vec<u8>);

    impl RamFlash {
        fn blank(pages: usize) -> Self {
            RamFlash(vec![0xFF; pages * PAGE_SIZE as usize])
        }
        fn from_image(image: &[u8]) -> Self {
            RamFlash(image.to_vec())
        }
    }

    impl Flash for RamFlash {
        fn len(&self) -> u32 {
            self.0.len() as u32
        }
        fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<()> {
            assert_eq!(offset % 4, 0, "read offset alignment");
            assert_eq!(buf.len() % 4, 0, "read length alignment");
            let o = offset as usize;
            buf.copy_from_slice(&self.0[o..o + buf.len()]);
            Ok(())
        }
        fn write(&mut self, offset: u32, data: &[u8]) -> Result<()> {
            assert_eq!(offset % 4, 0, "write offset alignment");
            assert_eq!(data.len() % 4, 0, "write length alignment");
            let o = offset as usize;
            for (cell, &b) in self.0[o..o + data.len()].iter_mut().zip(data) {
                *cell &= b;
            }
            Ok(())
        }
        fn erase_page(&mut self, offset: u32) -> Result<()> {
            assert_eq!(offset % PAGE_SIZE, 0);
            let o = offset as usize;
            self.0[o..o + PAGE_SIZE as usize].fill(0xFF);
            Ok(())
        }
    }

    // Written by `espino-nvs` (byte-identical to Espressif's
    // nvs_partition_gen.py); see tests/fixtures/nvs/README.md.
    const SETTINGS: &[u8] = include_bytes!("../tests/fixtures/nvs/janus-settings.bin");
    const IDENTITY: &[u8] = include_bytes!("../tests/fixtures/nvs/identity-blob.bin");
    const MIXED: &[u8] = include_bytes!("../tests/fixtures/nvs/mixed.bin");

    fn get(nvs: &mut Nvs<RamFlash>, ns: &str, key: &str) -> Option<Vec<u8>> {
        let mut out = vec![0u8; 8192];
        let n = nvs.get(ns, key, &mut out).unwrap()?;
        out.truncate(n);
        Some(out)
    }

    /// W14: blob reads that take their chunks from the first scan return
    /// what was written, across rewrites, removals, blobs of one chunk and
    /// of more chunks than the reader notes (which falls back to a scan).
    /// Full pages are compacted, not fatal (E3's C16, 2026-10-04): a
    /// three-page partition takes a key written once (the device key's
    /// shape) and a value rewritten far past what two pages hold without
    /// reclaiming; every live value reads back after each write, and the
    /// pages never exceed what NVS allows (one in reserve).
    fn contains(hay: &[u8], needle: &[u8]) -> bool {
        hay.windows(needle.len()).any(|w| w == needle)
    }

    /// A rewritten secret stays on the flash until its page is erased (the
    /// sealed settings on the encrypted C6, 2026-10-15); `scrub` erases it
    /// and keeps every live value, readable after a fresh open, with a page
    /// still in reserve.
    #[test]
    fn scrub_erases_what_was_rewritten_and_keeps_what_is_live() {
        let secret = b"hunter2-the-old-passphrase";
        let mut nvs = Nvs::open(RamFlash::blank(4)).unwrap();
        nvs.put_blob("janus", "wifi.ssid", b"home-network").unwrap();
        nvs.put_blob("janus", "wifi.psk", secret).unwrap();
        nvs.put_blob("janus", "name", b"kitchen").unwrap();
        // sealed where it lay: the same key, other bytes
        nvs.put_blob("janus", "wifi.psk", b"\0JS\x01sealed-bytes-now")
            .unwrap();
        // and one removed outright
        nvs.put_blob("janus", "old", b"removed-secret-value")
            .unwrap();
        assert!(nvs.remove("janus", "old").unwrap());
        let image = nvs.into_flash().0;
        assert!(
            contains(&image, secret),
            "the hazard: rewritten, still there"
        );
        assert!(
            contains(&image, b"removed-secret-value"),
            "removed, still there"
        );

        let mut nvs = Nvs::open(RamFlash::from_image(&image)).unwrap();
        assert!(nvs.scrub().unwrap() >= 1);
        assert_eq!(nvs.scrub().unwrap(), 0, "nothing stale is left to scrub");
        let image = nvs.into_flash().0;
        assert!(!contains(&image, secret), "the old passphrase is gone");
        assert!(
            !contains(&image, b"removed-secret-value"),
            "the removed one too"
        );

        let mut again = Nvs::open(RamFlash::from_image(&image)).unwrap();
        assert_eq!(
            get(&mut again, "janus", "wifi.psk").unwrap(),
            b"\0JS\x01sealed-bytes-now"
        );
        assert_eq!(
            get(&mut again, "janus", "wifi.ssid").unwrap(),
            b"home-network"
        );
        assert_eq!(get(&mut again, "janus", "name").unwrap(), b"kitchen");
        assert_eq!(get(&mut again, "janus", "old"), None);
        let actives = (0..4)
            .filter(|&p| again.header(p).unwrap().state == STATE_ACTIVE)
            .count();
        assert_eq!(actives, 1, "one active page");
        let free = (0..4)
            .filter(|&p| {
                let st = again.header(p).unwrap().state;
                st != STATE_ACTIVE && st != STATE_FULL
            })
            .count();
        assert!(free >= 1, "a reserve page");
        // and it still takes writes
        again.put_blob("janus", "wifi.psk", b"rotated").unwrap();
        assert_eq!(get(&mut again, "janus", "wifi.psk").unwrap(), b"rotated");
    }

    #[test]
    fn scrub_on_a_clean_partition_changes_nothing() {
        let mut nvs = Nvs::open(RamFlash::blank(3)).unwrap();
        nvs.put_blob("janus", "a", b"one").unwrap();
        nvs.put_blob("janus", "b", b"two").unwrap();
        let before = nvs.into_flash().0;
        let mut nvs = Nvs::open(RamFlash::from_image(&before)).unwrap();
        assert_eq!(nvs.scrub().unwrap(), 0);
        assert_eq!(nvs.into_flash().0, before, "not a byte moved");
    }

    #[test]
    fn a_full_partition_compacts_and_keeps_every_live_value() {
        let mut nvs = Nvs::open(RamFlash::blank(3)).unwrap();
        let key_once = [0x5au8; 32];
        nvs.put_blob("identity", "device_key", &key_once).unwrap();
        // 322 bytes, as an adoption record: 11 entries a write; two pages
        // hold ~22 writes, so 60 rewrites compact several times over
        let mut record = [0u8; 322];
        let mut out = [0u8; 400];
        for round in 0..60u32 {
            record[..4].copy_from_slice(&round.to_le_bytes());
            record[4..].fill(round as u8);
            nvs.put_blob("identity", "adoption", &record)
                .unwrap_or_else(|e| panic!("round {round}: {e:?}"));
            nvs.put_blob("identity", "owner_pin", &[round as u8; 48])
                .unwrap();
            let n = nvs.get("identity", "adoption", &mut out).unwrap().unwrap();
            assert_eq!(&out[..n], &record[..], "round {round}: the adoption");
            let n = nvs.get("identity", "owner_pin", &mut out).unwrap().unwrap();
            assert_eq!(&out[..n], &[round as u8; 48], "round {round}: the pin");
            let n = nvs
                .get("identity", "device_key", &mut out)
                .unwrap()
                .unwrap();
            assert_eq!(
                &out[..n],
                &key_once[..],
                "round {round}: the key written once"
            );
            // one page free, as NVS requires
            let free = (0..3)
                .filter(|&p| {
                    let st = nvs.header(p).unwrap().state;
                    st != STATE_ACTIVE && st != STATE_FULL
                })
                .count();
            assert!(free >= 1, "round {round}: no reserve page");
        }
        // what came back is readable by a fresh open too
        let image = nvs.into_flash().0;
        let mut again = Nvs::open(RamFlash::from_image(&image)).unwrap();
        let n = again
            .get("identity", "device_key", &mut out)
            .unwrap()
            .unwrap();
        assert_eq!(&out[..n], &key_once[..]);
        let n = again
            .get("identity", "adoption", &mut out)
            .unwrap()
            .unwrap();
        assert_eq!(&out[..4], &59u32.to_le_bytes());
        assert_eq!(n, 322);
    }

    /// A partition whose live entries fill both usable pages is truly full:
    /// the put fails and what was there stays readable.
    #[test]
    fn a_truly_full_partition_still_refuses_and_keeps_its_values() {
        let mut nvs = Nvs::open(RamFlash::blank(3)).unwrap();
        let mut n = 0;
        loop {
            let key = format!("k{n}");
            match nvs.put_blob("ns", &key, &[n as u8; 200]) {
                Ok(()) => n += 1,
                Err(Error::BufferTooSmall { .. }) => break,
                Err(e) => panic!("{e:?}"),
            }
            assert!(n < 200, "never fills");
        }
        assert!(n >= 20, "two pages hold more than {n} values of 200 bytes");
        let mut out = [0u8; 256];
        for k in 0..n {
            let got = nvs.get("ns", &format!("k{k}"), &mut out).unwrap().unwrap();
            assert_eq!(&out[..got], &[k as u8; 200], "k{k} after the refusal");
        }
    }

    #[test]
    fn noted_chunks_read_back_exactly_what_was_written() {
        let mut nvs = Nvs::open(RamFlash::blank(8)).unwrap();
        let mut truth: std::collections::BTreeMap<std::string::String, Vec<u8>> =
            std::collections::BTreeMap::new();
        let mut x = 0x2545_F491u32;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        let sizes = [1usize, 16, 31, 33, 322, 900, 4000, 20_000];
        for round in 0..60 {
            let key = std::format!("k{}", next() % 5);
            if next() % 4 == 0 {
                let removed = nvs.remove("janus", &key).unwrap();
                assert_eq!(removed, truth.remove(&key).is_some(), "round {round}");
            } else {
                let len = sizes[(next() as usize) % sizes.len()];
                let value: Vec<u8> = (0..len).map(|i| (i as u32 ^ next()) as u8).collect();
                match nvs.put_blob("janus", &key, &value) {
                    Ok(()) => {
                        truth.insert(key.clone(), value);
                    }
                    // a full partition refuses; nothing changed for that key
                    Err(Error::BufferTooSmall { .. }) => {}
                    Err(e) => panic!("round {round}: {e:?}"),
                }
            }
            for (k, v) in &truth {
                let mut out = vec![0u8; 32 * 1024];
                let n = nvs.get("janus", k, &mut out).unwrap();
                assert_eq!(n.map(|n| &out[..n]), Some(&v[..]), "round {round} key {k}");
            }
        }
    }

    /// W2: a reader that has cached a namespace answers every get exactly
    /// as a reader opened fresh on the same flash, across writes, removals
    /// and namespaces created after the cache was filled.
    #[test]
    fn the_namespace_cache_answers_as_a_fresh_reader_would() {
        let mut nvs = Nvs::open(RamFlash::blank(3)).unwrap();
        nvs.put_blob("janus", "a", b"one").unwrap();
        let keys = [
            ("janus", "a"),
            ("janus", "b"),
            ("other", "a"),
            ("third", "z"),
        ];
        let check = |nvs: &mut Nvs<RamFlash>| {
            let mut fresh = Nvs::open(RamFlash(nvs.flash.0.clone())).unwrap();
            for (ns, key) in keys {
                assert_eq!(get(nvs, ns, key), get(&mut fresh, ns, key), "{ns}/{key}");
            }
        };
        check(&mut nvs);
        nvs.put_blob("other", "a", b"two").unwrap();
        check(&mut nvs);
        nvs.put_blob("janus", "b", &[7; 300]).unwrap();
        check(&mut nvs);
        assert!(nvs.remove("janus", "a").unwrap());
        check(&mut nvs);
        nvs.put_blob("third", "z", b"three").unwrap();
        check(&mut nvs);
        // the same namespace asked again and again, with no write between
        for _ in 0..3 {
            assert_eq!(get(&mut nvs, "other", "a").unwrap(), b"two");
        }
    }

    /// Strings and blobs of every length around the word and entry
    /// boundaries read back as they were written, NUL aside, and damage to
    /// any byte of them, the NUL too, is `Corrupt`.
    #[test]
    fn values_of_every_length_read_whole_and_checked() {
        for len in 1..=100usize {
            for string in [false, true] {
                let data: Vec<u8> = (0..len).map(|i| (i * 7 + len) as u8 | 1).collect();
                let mut nvs = Nvs::open(RamFlash::blank(2)).unwrap();
                nvs.put_blob("janus", "k", &data).unwrap();
                // the chunk is entry 1, its data from entry 2; a string is
                // made of it by giving the header the string's type
                let mut flash = nvs.into_flash();
                let header = 64 + 32;
                if string {
                    let mut raw = [0u8; 32];
                    raw.copy_from_slice(&flash.0[header..header + 32]);
                    let mut e = Entry(raw);
                    e.0[1] = TYPE_SZ;
                    e.0[3] = CHUNK_ANY;
                    e.seal();
                    flash.0[header..header + 32].copy_from_slice(&e.0);
                }
                let want = len - usize::from(string);
                let mut nvs = Nvs::open(RamFlash(flash.0.clone())).unwrap();
                // on every place in a word
                let mut buf = [0x55u8; 132];
                for off in 0..4 {
                    buf.fill(0x55);
                    let out = &mut buf[off..off + 128];
                    assert_eq!(nvs.get("janus", "k", out), Ok(Some(want)));
                    assert_eq!(&out[..want], &data[..want]);
                    assert_eq!(out[want..], [0x55; 128][want..], "nothing past the value");
                }
                let mut out = [0x55u8; 128];
                assert_eq!(
                    nvs.get("janus", "k", &mut out[..want.max(1) - 1]).is_err(),
                    want > 0
                );
                for at in [0, want.saturating_sub(1), len - 1] {
                    let mut bad = RamFlash(flash.0.clone());
                    bad.0[header + 32 + at] ^= 0x40;
                    let mut nvs = Nvs::open(bad).unwrap();
                    assert_eq!(nvs.get("janus", "k", &mut out), Err(Error::Corrupt));
                }
            }
        }
    }

    #[test]
    fn reads_a_provisioning_image_key_for_key() {
        let mut nvs = Nvs::open(RamFlash::from_image(SETTINGS)).unwrap();
        assert_eq!(get(&mut nvs, "janus", "name").unwrap(), b"porch-cam");
        assert_eq!(get(&mut nvs, "janus", "wifi.ssid").unwrap(), b"census");
        assert_eq!(get(&mut nvs, "janus", "wifi.psk").unwrap(), b"census-pass");
        assert_eq!(get(&mut nvs, "janus", "maker").unwrap(), b"did:mata:test");
        assert_eq!(
            get(&mut nvs, "janus", "blink_ms").unwrap(),
            250u32.to_le_bytes()
        );
        assert_eq!(get(&mut nvs, "janus", "fps").unwrap(), [10u8]);
        assert_eq!(get(&mut nvs, "janus", "absent"), None);
        assert_eq!(get(&mut nvs, "other", "name"), None);
    }

    #[test]
    fn reads_the_identity_blob_and_refuses_a_short_buffer() {
        let mut nvs = Nvs::open(RamFlash::from_image(IDENTITY)).unwrap();
        let want: Vec<u8> = (0u8..32).collect();
        assert_eq!(get(&mut nvs, "janus", "mid.devkey").unwrap(), want);
        let mut short = [0u8; 16];
        assert_eq!(
            nvs.get("janus", "mid.devkey", &mut short),
            Err(Error::BufferTooSmall { needed: 32 })
        );
    }

    #[test]
    fn reads_a_blob_that_spans_pages_and_two_namespaces() {
        let mut nvs = Nvs::open(RamFlash::from_image(MIXED)).unwrap();
        assert_eq!(get(&mut nvs, "ns1", "small").unwrap(), [7u8]);
        let big: Vec<u8> = (0..5000u32).map(|i| (i * 7 % 251) as u8).collect();
        assert_eq!(get(&mut nvs, "ns1", "big").unwrap(), big);
        assert_eq!(get(&mut nvs, "ns2", "str").unwrap(), b"hello");
        assert_eq!(
            get(&mut nvs, "ns1", "after").unwrap(),
            (-5i32).to_le_bytes()
        );
    }

    #[test]
    fn writes_the_identity_blob_byte_for_byte_as_the_reference_does() {
        let mut nvs = Nvs::open(RamFlash::blank(3)).unwrap();
        let secret: Vec<u8> = (0u8..32).collect();
        nvs.put_blob("janus", "mid.devkey", &secret).unwrap();
        assert_eq!(nvs.into_flash().0, IDENTITY);
    }

    #[test]
    fn put_get_replace_remove() {
        let mut nvs = Nvs::open(RamFlash::blank(3)).unwrap();
        assert_eq!(get(&mut nvs, "janus", "mid.devkey"), None);
        nvs.put_blob("janus", "mid.devkey", &[1u8; 32]).unwrap();
        assert_eq!(get(&mut nvs, "janus", "mid.devkey").unwrap(), [1u8; 32]);
        nvs.put_blob("janus", "mid.devkey", &[2u8; 100]).unwrap();
        assert_eq!(get(&mut nvs, "janus", "mid.devkey").unwrap(), [2u8; 100]);
        assert!(nvs.remove("janus", "mid.devkey").unwrap());
        assert!(!nvs.remove("janus", "mid.devkey").unwrap());
        assert_eq!(get(&mut nvs, "janus", "mid.devkey"), None);
        nvs.put_blob("janus", "mid.devkey", &[3u8; 32]).unwrap();
        assert_eq!(get(&mut nvs, "janus", "mid.devkey").unwrap(), [3u8; 32]);
        // reopening reads the same
        let mut again = Nvs::open(nvs.into_flash()).unwrap();
        assert_eq!(get(&mut again, "janus", "mid.devkey").unwrap(), [3u8; 32]);
    }

    #[test]
    fn a_blob_larger_than_a_page_and_the_reserved_page() {
        let mut nvs = Nvs::open(RamFlash::blank(4)).unwrap();
        let big: Vec<u8> = (0..5000u32).map(|i| (i % 253) as u8).collect();
        nvs.put_blob("ns", "big", &big).unwrap();
        assert_eq!(get(&mut nvs, "ns", "big").unwrap(), big);
        // the blob fills page 0 and part of page 1; `more` fills page 1 and
        // starts page 2; `over` fits in page 2; `over2` would need page 3,
        // the one kept free, and is refused
        let more: Vec<u8> = vec![9u8; 3000];
        nvs.put_blob("ns", "more", &more).unwrap();
        assert_eq!(get(&mut nvs, "ns", "more").unwrap(), more);
        nvs.put_blob("ns", "over", &[1u8; 3000]).unwrap();
        assert_eq!(
            nvs.put_blob("ns", "over2", &[1u8; 3000]),
            Err(Error::BufferTooSmall { needed: 0 })
        );
        // what was written is still readable after the refusal
        assert_eq!(get(&mut nvs, "ns", "big").unwrap(), big);
        assert_eq!(get(&mut nvs, "ns", "more").unwrap(), more);
        assert_eq!(get(&mut nvs, "ns", "over").unwrap(), [1u8; 3000]);
        assert_eq!(get(&mut nvs, "ns", "over2"), None);
    }

    #[test]
    fn a_damaged_entry_is_corrupt_not_wrong() {
        let mut flash = RamFlash::from_image(IDENTITY);
        // page 0: the namespace entry, the chunk header, then the data entry
        let data = 64 + 2 * 32;
        flash.0[data + 3] ^= 0x01;
        let mut nvs = Nvs::open(flash).unwrap();
        let mut out = [0u8; 32];
        assert_eq!(
            nvs.get("janus", "mid.devkey", &mut out),
            Err(Error::Corrupt)
        );
    }

    /// W17: a damaged header is `Corrupt` on every get, before and after
    /// other gets have verified the headers in front of it.
    #[test]
    fn a_damaged_header_stays_corrupt_across_cached_gets() {
        let mut nvs = Nvs::open(RamFlash::blank(3)).unwrap();
        nvs.put_blob("janus", "a", b"first").unwrap();
        nvs.put_blob("janus", "b", b"second").unwrap();
        let mut flash = nvs.into_flash();
        // the last header written is `b`'s index: damage its size field
        let last = (0..ENTRIES_PER_PAGE as usize)
            .rev()
            .map(|i| 64 + i * 32)
            .find(|&o| flash.0[o..o + 32].iter().any(|&x| x != 0xFF))
            .unwrap();
        flash.0[last + 24] ^= 0x01;
        let mut nvs = Nvs::open(flash).unwrap();
        let mut out = [0u8; 32];
        for _ in 0..3 {
            // `a` is found before the damaged header and reads fine
            assert_eq!(nvs.get("janus", "a", &mut out), Ok(Some(5)));
            assert_eq!(&out[..5], b"first");
            // `b`'s lookup reaches the damaged header every time
            assert_eq!(nvs.get("janus", "b", &mut out), Err(Error::Corrupt));
        }
    }

    #[test]
    fn the_kv_seam_over_a_namespace() {
        let mut kv = NvsKv::open(RamFlash::blank(3), "janus").unwrap();
        let mut out = [0u8; 32];
        assert_eq!(kv.get("mid.devkey", &mut out).unwrap(), None);
        kv.put("mid.devkey", &[5u8; 32]).unwrap();
        assert_eq!(kv.get("mid.devkey", &mut out).unwrap(), Some(32));
        assert_eq!(out, [5u8; 32]);
        assert!(kv.remove("mid.devkey").unwrap());
        assert_eq!(kv.get("bad key!", &mut out), Err(Error::InvalidFormat));
    }

    /// Flash that loses its power after a number of writes and erases:
    /// every one after that fails and leaves the bytes as they are.
    struct CutFlash {
        ram: RamFlash,
        left: usize,
    }

    impl CutFlash {
        fn spend(&mut self) -> Result<()> {
            self.left = self.left.checked_sub(1).ok_or(Error::Hardware)?;
            Ok(())
        }
    }

    impl Flash for CutFlash {
        fn len(&self) -> u32 {
            self.ram.len()
        }
        fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<()> {
            self.ram.read(offset, buf)
        }
        fn write(&mut self, offset: u32, data: &[u8]) -> Result<()> {
            self.spend()?;
            self.ram.write(offset, data)
        }
        fn erase_page(&mut self, offset: u32) -> Result<()> {
            self.spend()?;
            self.ram.erase_page(offset)
        }
    }

    /// `op` on `image` with the power lost after every possible number of
    /// writes: `check` gets what each left on the flash. Returns the cuts.
    fn at_every_cut(
        image: &[u8],
        op: impl Fn(&mut Nvs<CutFlash>) -> Result<()>,
        mut check: impl FnMut(usize, &[u8]),
    ) -> usize {
        for left in 0.. {
            let ram = RamFlash::from_image(image);
            let mut nvs = Nvs::open(CutFlash { ram, left }).unwrap();
            let done = op(&mut nvs).is_ok();
            check(left, &nvs.into_flash().ram.0);
            if done {
                return left;
            }
        }
        unreachable!()
    }

    /// A partition of `pages` with a value written once and one rewritten
    /// `rounds` times.
    fn used(pages: usize, rounds: usize) -> Vec<u8> {
        let mut nvs = Nvs::open(RamFlash::blank(pages)).unwrap();
        nvs.put_blob("janus", "cold", &[0xC0; 200]).unwrap();
        for i in 0..rounds {
            nvs.put_blob("janus", "hot", &[i as u8; 322]).unwrap();
        }
        nvs.into_flash().0
    }

    /// A value whose page is compacted to make room for its own new version
    /// is still replaced: the old one must be found where it went, not where
    /// it was. Every number of rewrites before it, so that some of them put
    /// the compaction exactly there.
    #[test]
    fn a_value_moved_by_its_own_rewrite_is_still_replaced() {
        for rounds in 0..60 {
            let mut nvs = Nvs::open(RamFlash::from_image(&used(3, rounds))).unwrap();
            for v in [1u8, 2, 3] {
                nvs.put_blob("janus", "cold", &[v; 200]).unwrap();
                assert_eq!(
                    get(&mut nvs, "janus", "cold").unwrap(),
                    [v; 200],
                    "after {rounds} rewrites of the other"
                );
            }
        }
    }

    /// The slots a cut-off write dirtied are not written into again.
    #[test]
    fn a_write_after_a_power_loss_reads_back() {
        let image = used(3, 3);
        let cuts = at_every_cut(
            &image,
            |nvs| nvs.put_blob("janus", "new", &[0x0F; 300]),
            |cut, left| {
                let mut nvs = Nvs::open(RamFlash::from_image(left)).unwrap();
                nvs.put_blob("janus", "next", &[0xF0; 300]).unwrap();
                assert_eq!(
                    get(&mut nvs, "janus", "next").unwrap(),
                    [0xF0; 300],
                    "cut {cut}"
                );
                assert_eq!(
                    get(&mut nvs, "janus", "cold").unwrap(),
                    [0xC0; 200],
                    "cut {cut}"
                );
            },
        );
        assert!(cuts > 4, "{cuts} cuts");
    }

    /// `scrub`, which the next boot may do before any write, neither takes
    /// what a cut-off write left for entries nor leaves its bytes there.
    #[test]
    fn a_scrub_after_a_power_loss_keeps_the_partition_readable() {
        let image = used(4, 3);
        at_every_cut(
            &image,
            |nvs| {
                nvs.put_blob(
                    "janus",
                    "new",
                    b"the-passphrase-that-was-cut-off-in-the-middle",
                )
            },
            |cut, left| {
                let mut nvs = Nvs::open(RamFlash::from_image(left)).unwrap();
                nvs.scrub().unwrap();
                assert_eq!(
                    get(&mut nvs, "janus", "cold").unwrap(),
                    [0xC0; 200],
                    "cut {cut}"
                );
                assert_eq!(
                    get(&mut nvs, "janus", "hot").unwrap(),
                    [2; 322],
                    "cut {cut}"
                );
            },
        );
    }

    /// An erase cut short can leave a blank header over old bytes: such a
    /// page is erased before it is used.
    #[test]
    fn a_page_with_a_blank_header_over_old_bytes_is_erased_first() {
        let mut flash = RamFlash::blank(3);
        flash.0[64 + 3 * 32] = 0x12;
        let mut nvs = Nvs::open(flash).unwrap();
        nvs.put_blob("janus", "a", &[0xFF; 300]).unwrap();
        assert_eq!(get(&mut nvs, "janus", "a").unwrap(), [0xFF; 300]);
    }

    /// Removing or replacing a value never leaves a page unreadable, wherever
    /// the power goes: blobs, and strings as the provisioning tools write
    /// them.
    #[test]
    fn an_erase_cut_short_leaves_every_other_value_readable() {
        at_every_cut(
            &used(3, 3),
            |nvs| nvs.remove("janus", "cold").map(|_| ()),
            |cut, left| {
                let mut nvs = Nvs::open(RamFlash::from_image(left)).unwrap();
                assert_eq!(
                    get(&mut nvs, "janus", "hot").unwrap(),
                    [2; 322],
                    "cut {cut}"
                );
            },
        );
        at_every_cut(
            SETTINGS,
            |nvs| nvs.put_blob("janus", "wifi.psk", b"sealed where it lay"),
            |cut, left| {
                let mut nvs = Nvs::open(RamFlash::from_image(left)).unwrap();
                assert_eq!(
                    get(&mut nvs, "janus", "maker").unwrap(),
                    b"did:mata:test",
                    "cut {cut}"
                );
                let psk = get(&mut nvs, "janus", "wifi.psk").unwrap();
                assert!(
                    psk == b"census-pass" || psk == b"sealed where it lay",
                    "cut {cut}"
                );
            },
        );
    }

    /// What a cut-off write left under a key does not answer for the next
    /// one, and does not come back when the key is removed.
    #[test]
    fn a_rewrite_after_a_power_loss_is_the_value() {
        at_every_cut(
            &used(3, 3),
            |nvs| nvs.put_blob("janus", "cold", &[0xAA; 200]),
            |cut, left| {
                for removed in [false, true] {
                    let mut nvs = Nvs::open(RamFlash::from_image(left)).unwrap();
                    let now = get(&mut nvs, "janus", "cold").unwrap();
                    assert!(now == [0xC0; 200] || now == [0xAA; 200], "cut {cut}");
                    if removed {
                        assert!(nvs.remove("janus", "cold").unwrap());
                        assert_eq!(get(&mut nvs, "janus", "cold"), None, "cut {cut}");
                    }
                    for v in [1u8, 2, 3] {
                        nvs.put_blob("janus", "cold", &[v; 200]).unwrap();
                        assert_eq!(
                            get(&mut nvs, "janus", "cold").unwrap(),
                            [v; 200],
                            "cut {cut}"
                        );
                    }
                }
            },
        );
    }

    /// The power lost anywhere in a write that compacts, or in a scrub: every
    /// value reads, and the partition keeps taking writes and removals for
    /// good.
    #[test]
    fn a_compaction_cut_short_loses_nothing_and_blocks_nothing() {
        // the last number of rewrites before one compacts
        let page_of = |image: &[u8]| {
            let nvs = Nvs::open(RamFlash::from_image(image)).unwrap();
            nvs.order[0]
        };
        let rounds = (0..60).find(|&n| page_of(&used(3, n + 1)) != 0).unwrap();
        let after = |cut: usize, left: &[u8], what: &str| {
            let mut nvs = Nvs::open(RamFlash::from_image(left)).unwrap();
            assert_eq!(
                get(&mut nvs, "janus", "cold").unwrap(),
                [0xC0; 200],
                "{what} {cut}"
            );
            for v in 0..40u8 {
                nvs.put_blob("janus", "cold", &[v; 200])
                    .unwrap_or_else(|e| panic!("{what} {cut}, write {v}: {e:?}"));
                assert_eq!(
                    get(&mut nvs, "janus", "cold").unwrap(),
                    [v; 200],
                    "{what} {cut}"
                );
            }
            assert!(get(&mut nvs, "janus", "hot").is_some(), "{what} {cut}");
            for key in ["hot", "cold"] {
                assert!(nvs.remove("janus", key).unwrap());
                assert_eq!(
                    get(&mut nvs, "janus", key),
                    None,
                    "{what} {cut}: {key} came back"
                );
            }
        };
        let mut first = 0;
        at_every_cut(
            &used(3, rounds),
            |nvs| nvs.put_blob("janus", "hot", &[0xEE; 322]),
            |cut, left| {
                first = page_of(left);
                after(cut, left, "write, cut");
            },
        );
        assert_ne!(first, 0, "no compaction in it");
        for pages in [3, 6] {
            at_every_cut(
                &used(pages, 13),
                |nvs| nvs.scrub().map(|_| ()),
                |cut, left| after(cut, left, "scrub, cut"),
            );
        }
    }

    /// One flash call that fails, whole or halfway, at every place in a
    /// write, a removal and a scrub, and the same handle used on: it reads
    /// what an open reads, and keeps taking writes.
    #[test]
    fn a_handle_that_saw_a_failure_goes_on_as_a_fresh_one() {
        /// Fails call `left` once; half of what it was to do is done.
        struct Once {
            ram: RamFlash,
            left: Option<usize>,
            half: bool,
        }
        impl Once {
            fn fails(&mut self) -> bool {
                let now = self.left == Some(0);
                self.left = self.left.and_then(|n| n.checked_sub(1));
                now
            }
        }
        impl Flash for Once {
            fn len(&self) -> u32 {
                self.ram.len()
            }
            fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<()> {
                self.ram.read(offset, buf)
            }
            fn write(&mut self, offset: u32, data: &[u8]) -> Result<()> {
                if !self.fails() {
                    return self.ram.write(offset, data);
                }
                // a page header goes down whole or not at all
                if self.half && offset % PAGE_SIZE != 0 {
                    self.ram.write(offset, &data[..data.len() / 8 * 4])?;
                }
                Err(Error::Hardware)
            }
            fn erase_page(&mut self, offset: u32) -> Result<()> {
                if !self.fails() {
                    return self.ram.erase_page(offset);
                }
                if self.half {
                    let o = offset as usize;
                    self.ram.0[o..o + 2048].fill(0xFF);
                }
                Err(Error::Hardware)
            }
        }
        let mut failures = 0;
        for (rounds, half, op) in (0..40).flat_map(|r| {
            [(r, false), (r, true)]
                .into_iter()
                .flat_map(|(r, h)| (0..3).map(move |o| (r, h, o)))
        }) {
            let image = used(3, rounds);
            for left in 0.. {
                let what = format!("{rounds} rewrites, op {op}, half {half}, call {left}");
                let ram = RamFlash::from_image(&image);
                let mut nvs = Nvs::open(Once {
                    ram,
                    left: Some(left),
                    half,
                })
                .unwrap();
                let done = match op {
                    0 => nvs.put_blob("janus", "hot", &[0xEE; 322]),
                    1 => nvs.remove("janus", "hot").map(|_| ()),
                    _ => nvs.scrub().map(|_| ()),
                };
                if done.is_ok() {
                    break;
                }
                failures += 1;
                let mut fresh = Nvs::open(RamFlash::from_image(&nvs.flash.ram.0)).unwrap();
                let mut out = [[0u8; 400]; 2];
                for key in ["hot", "cold"] {
                    let kept = nvs.get("janus", key, &mut out[0]);
                    assert_eq!(kept, fresh.get("janus", key, &mut out[1]), "{what}: {key}");
                    assert_eq!(out[0], out[1], "{what}: {key}");
                }
                assert_eq!(out[0][..200], [0xC0; 200], "{what}");
                for v in 0..30u8 {
                    nvs.put_blob("janus", "hot", &[v; 322])
                        .unwrap_or_else(|e| panic!("{what}, write {v}: {e:?}"));
                    let n = nvs.get("janus", "hot", &mut out[0]);
                    assert_eq!(
                        (n, &out[0][..322]),
                        (Ok(Some(322)), &[v; 322][..]),
                        "{what}"
                    );
                }
                nvs.scrub()
                    .unwrap_or_else(|e| panic!("{what}, scrub: {e:?}"));
                let n = nvs.get("janus", "cold", &mut out[0]);
                assert_eq!(
                    (n, &out[0][..200]),
                    (Ok(Some(200)), &[0xC0; 200][..]),
                    "{what}"
                );
            }
        }
        assert!(failures > 1000, "{failures}");
    }

    /// A page marked full with its slots unused gives them back: a scrub
    /// leaves one when the stale entries are on another page, and what the
    /// partition holds after it is what a fresh one would.
    #[test]
    fn a_page_marked_full_with_room_on_it_is_used_again() {
        // values of 200 bytes until one is refused, with nothing erased
        let fill = |nvs: &mut Nvs<RamFlash>| {
            let mut n = 0u8;
            while nvs.put_blob("janus", &format!("k{n}"), &[n; 200]).is_ok() {
                n += 1;
            }
            for k in 0..n {
                assert_eq!(get(nvs, "janus", &format!("k{k}")).unwrap(), [k; 200]);
            }
            n
        };
        let mut fresh = Nvs::open(RamFlash::blank(3)).unwrap();
        fresh.put_blob("janus", "cold", &[0xC0; 200]).unwrap();
        fresh.put_blob("janus", "hot", &[0; 322]).unwrap();
        let most = fill(&mut fresh);
        let mut idle = 0;
        for rounds in 1..60 {
            let mut nvs = Nvs::open(RamFlash::from_image(&used(3, rounds))).unwrap();
            nvs.scrub().unwrap();
            for i in 0..nvs.ordered {
                let page = nvs.order[i];
                let bitmap = nvs.bitmap(page).unwrap();
                let empty = Nvs::<RamFlash>::count_in(&bitmap, ENTRY_EMPTY);
                idle += u32::from(nvs.full & (1 << page) != 0 && empty > 20);
            }
            // a value split over two pages may cost one more header
            assert!(fill(&mut nvs) + 1 >= most, "after {rounds} rewrites");
            assert_eq!(get(&mut nvs, "janus", "cold").unwrap(), [0xC0; 200]);
        }
        assert!(idle > 0, "no scrub left such a page");
    }

    /// A handle that has compacted says what a fresh one says about a
    /// partition with a damaged entry on it: the namespace moved behind the
    /// damage, and its place is not remembered.
    #[test]
    fn a_damaged_entry_is_reported_after_a_compaction_as_after_an_open() {
        let mut nvs = Nvs::open(RamFlash::blank(3)).unwrap();
        while nvs.ordered < 2 {
            nvs.put_blob("janus", "hot", &[7; 322]).unwrap();
        }
        nvs.put_blob("janus", "late", &[1; 40]).unwrap();
        nvs.put_blob("janus", "last", &[2; 40]).unwrap();
        let (at, _) = nvs.find_not_chunk(1, b"last").unwrap().unwrap();
        assert_eq!(at.page, nvs.order[1]);
        let mut image = nvs.into_flash().0;
        image[(at.page * PAGE_SIZE + ENTRIES_OFFSET + at.index * ENTRY_SIZE) as usize + 9] ^= 1;

        let mut nvs = Nvs::open(RamFlash(image)).unwrap();
        let mut out = [0u8; 40];
        assert_eq!(nvs.get("janus", "late", &mut out), Ok(Some(40)));
        assert_eq!(nvs.scrub(), Ok(1));
        let kept = nvs.get("janus", "late", &mut out);
        let mut fresh = Nvs::open(nvs.into_flash()).unwrap();
        assert_eq!(kept, fresh.get("janus", "late", &mut out));
        assert_eq!(kept, Err(Error::Corrupt));
    }

    /// The index kept across writes, compactions and scrubs is the one an
    /// open would read, before and after the sequence numbers wrap.
    #[test]
    fn the_index_kept_is_the_index_read() {
        for first in [0, u32::MAX - 6, u32::MAX - 1, u32::MAX] {
            let mut image = std::vec![0xFFu8; 4 * PAGE_SIZE as usize];
            image[..4].copy_from_slice(&STATE_ACTIVE.to_le_bytes());
            image[4..8].copy_from_slice(&first.to_le_bytes());
            image[8] = VERSION2;
            let crc = crc32(&image[4..28]);
            image[28..32].copy_from_slice(&crc.to_le_bytes());
            let mut nvs = Nvs::open(RamFlash(image)).unwrap();
            for i in 0..300usize {
                nvs.put_blob(
                    "janus",
                    ["a", "b", "c"][i % 3],
                    &[i as u8; 700][..i % 700 + 1],
                )
                .unwrap();
                if i % 50 == 49 {
                    nvs.scrub().unwrap();
                }
                let fresh = Nvs::open(RamFlash::from_image(&nvs.flash.0)).unwrap();
                let of = |n: &Nvs<RamFlash>| {
                    let order = n.order[..n.ordered].to_vec();
                    (order, n.active, n.full, n.max_seq)
                };
                assert_eq!(of(&nvs), of(&fresh), "from {first}, write {i}");
            }
        }
    }

    /// Values a firmware without that look wrote behind such a copy stay:
    /// the page then has something of its own, erased or live.
    #[test]
    fn a_copy_with_later_values_behind_it_is_left_alone() {
        let mut seen = 0;
        at_every_cut(
            &used(3, 13),
            |nvs| nvs.scrub().map(|_| ()),
            |cut, left| {
                let mut nvs = Nvs::open(RamFlash::from_image(left)).unwrap();
                if nvs.ordered < 2 || nvs.order[1] == 0 {
                    return;
                }
                nvs.settled = true;
                let late = nvs
                    .put_blob("janus", "late", &[1; 40])
                    .and_then(|()| nvs.put_blob("janus", "late", &[2; 40]))
                    .and_then(|()| nvs.get("janus", "late", &mut [0; 40]));
                // cut within a value's copy, that page was lost before this
                if late != Ok(Some(40)) {
                    return;
                }
                let mut nvs = Nvs::open(nvs.into_flash()).unwrap();
                seen += 1;
                nvs.put_blob("janus", "more", &[3; 40]).unwrap();
                assert_eq!(
                    get(&mut nvs, "janus", "late").unwrap(),
                    [2; 40],
                    "cut {cut}"
                );
                assert_eq!(
                    get(&mut nvs, "janus", "cold").unwrap(),
                    [0xC0; 200],
                    "cut {cut}"
                );
            },
        );
        assert!(seen > 3, "{seen} copies");
    }

    /// The blank check sees one cleared bit in any byte of the entries it
    /// is asked about, and none in the others.
    #[test]
    fn the_blank_check_looks_at_every_byte() {
        let mut run = Run([0xFF; 256]);
        for at in 0..256u32 {
            run.0[at as usize] = !(1 << (at % 8));
            for (first, count) in (0..8).flat_map(|f| (0..=8 - f).map(move |c| (f, c))) {
                let hit = (first..first + count).contains(&(at / ENTRY_SIZE));
                assert_eq!(run.is_blank(first, count), !hit, "byte {at}");
            }
            run.0[at as usize] = 0xFF;
        }
    }

    /// An entry's CRC, a word at a time, is the bitwise one over the bytes
    /// before and after its own field.
    #[test]
    fn the_crc_of_an_entry_is_the_bitwise_crc() {
        let mut x = 5u32;
        for _ in 0..500 {
            let mut e = Entry([0; 32]);
            e.0.fill_with(|| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (x >> 24) as u8
            });
            let mut covered = e.0[..4].to_vec();
            covered.extend_from_slice(&e.0[8..]);
            assert_eq!(e.crc(), crc32_bitwise(&covered));
        }
    }

    /// The CRC taken a word at a time from the aligned buffer is the bitwise
    /// one, for every length.
    #[test]
    fn the_crc_of_a_run_is_the_bitwise_crc() {
        let mut run = Run([0; 256]);
        let mut x = 7u32;
        run.0.fill_with(|| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (x >> 24) as u8
        });
        for len in 0..=256 {
            let whole = !run.crc(!0xFFFF_FFFFu32, len);
            assert_eq!(whole, crc32_bitwise(&run.0[..len]), "{len} bytes");
        }
    }

    /// The word-wise bitmap walks are the slot-by-slot ones, over random
    /// bitmaps, runs of one state and every starting slot.
    #[test]
    fn the_bitmap_words_answer_as_the_slots_do() {
        let mut x = 0x2545_F491u32;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        for round in 0..400u32 {
            let mut bitmap = [0u8; 32];
            for b in &mut bitmap {
                *b = match round % 5 {
                    0 => next() as u8,
                    1 => (next() | next() | next()) as u8,
                    2 => [0xFF, 0xAA, 0x00][(next() % 3) as usize],
                    3 => 0xFF,
                    _ => 0x00,
                };
            }
            let marked = (0..ENTRIES_PER_PAGE)
                .rev()
                .find(|&i| Nvs::<RamFlash>::entry_state(&bitmap, i) != ENTRY_EMPTY);
            assert_eq!(
                Nvs::<RamFlash>::marked_end(&bitmap),
                marked.map_or(0, |i| i + 1)
            );
            for state in [ENTRY_EMPTY, ENTRY_WRITTEN, ENTRY_ERASED] {
                let is = |i: &u32| Nvs::<RamFlash>::entry_state(&bitmap, *i) == state;
                for from in 0..=ENTRIES_PER_PAGE + 40 {
                    let want = (from..ENTRIES_PER_PAGE)
                        .find(is)
                        .unwrap_or(ENTRIES_PER_PAGE);
                    assert_eq!(Nvs::<RamFlash>::next_in(&bitmap, from, state), want);
                }
                let want = (0..ENTRIES_PER_PAGE).filter(is).count() as u32;
                assert_eq!(Nvs::<RamFlash>::count_in(&bitmap, state), want);
            }
        }
    }

    /// The key test against the key read out, over short, full and damaged
    /// fields (bytes after the NUL are not the key's).
    #[test]
    fn a_key_matches_as_its_field_reads() {
        let keys: [&[u8]; 8] = [
            b"a",
            b"ab",
            b"abc",
            b"b",
            b"wifi.psk",
            b"wifi.psk2",
            b"abcdefghijklmno",
            b"abcdefghijklmnop",
        ];
        for stored in keys {
            for junk in [0u8, b'x'] {
                let mut e = Entry::new(1, TYPE_U8, 1, CHUNK_ANY, stored);
                if stored.len() < 15 {
                    e.0[8 + stored.len() + 1..24].fill(junk);
                }
                for key in keys {
                    assert_eq!(e.is_key(key), e.key() == key, "{stored:?} {key:?}");
                }
            }
        }
        let empty = Entry::new(1, TYPE_U8, 1, CHUNK_ANY, b"");
        assert!(!empty.is_key(b"a"));
    }

    #[test]
    fn geometry_is_checked() {
        assert!(matches!(
            Nvs::open(RamFlash(vec![0xFF; 100])),
            Err(Error::InvalidGeometry)
        ));
        assert!(matches!(
            Nvs::open(RamFlash::blank(1)),
            Err(Error::InvalidGeometry)
        ));
    }
}
