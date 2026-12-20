pub const BLOCK: usize = 4096;

pub const MAX_ENTRY: usize = 16 << 20;

pub const MAX_GROUP: usize = 64 << 20;

pub const VERSION: u32 = 1;

const ALIGN: usize = 8;
const SEGMENT_MAGIC: [u8; 8] = *b"jobstate";
const SEGMENT_SUMMED: usize = 36;
const GROUP_MAGIC: [u8; 4] = *b"jgrp";
pub const GROUP_HEADER: usize = 32;
const GROUP_SUMMED: usize = 20;
pub const ENTRY_HEADER: usize = 17;

fn padded(length: usize, to: usize) -> Option<usize> {
    Some(length.checked_add(to - 1)? / to * to)
}

fn part(bytes: &[u8], at: usize, length: usize) -> Option<&[u8]> {
    bytes.get(at..at.checked_add(length)?)
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(part(bytes, at, 4)?.try_into().ok()?))
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(part(bytes, at, 8)?.try_into().ok()?))
}

/// Whether every byte is zero. A log segment is laid out ahead at its full
/// size, so a reader checks megabytes of its unwritten end; whole blocks are
/// or-ed together without stopping inside one, which the compiler turns into
/// wide instructions, unlike a byte loop that may stop at any byte.
pub(super) fn zero(bytes: &[u8]) -> bool {
    let (blocks, tail) = bytes.as_chunks::<64>();
    blocks
        .iter()
        .all(|block| block.iter().fold(0, |seen, byte| seen | byte) == 0)
        && tail.iter().all(|byte| *byte == 0)
}

fn entry_sum(salt: u64, lsn: u64, kind: u8, length: u32, body: &[u8]) -> u32 {
    let mut sum = crc32c::crc32c(&salt.to_le_bytes());
    sum = crc32c::crc32c_append(sum, &lsn.to_le_bytes());
    sum = crc32c::crc32c_append(sum, &[kind]);
    sum = crc32c::crc32c_append(sum, &length.to_le_bytes());
    crc32c::crc32c_append(sum, body)
}

fn group_sum(salt: u64, summed: &[u8], area: &[u8]) -> u32 {
    let mut sum = crc32c::crc32c(&salt.to_le_bytes());
    sum = crc32c::crc32c_append(sum, summed);
    crc32c::crc32c_append(sum, area)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment {
    pub number: u64,
    pub salt: u64,
    pub first_lsn: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeaderFault {
    Short,
    Magic,
    Version(u32),
    Sum,
    Padding,
}

impl Segment {
    pub fn encode(&self) -> [u8; BLOCK] {
        let mut block = [0u8; BLOCK];
        block[0..8].copy_from_slice(&SEGMENT_MAGIC);
        block[8..12].copy_from_slice(&VERSION.to_le_bytes());
        block[12..20].copy_from_slice(&self.number.to_le_bytes());
        block[20..28].copy_from_slice(&self.salt.to_le_bytes());
        block[28..36].copy_from_slice(&self.first_lsn.to_le_bytes());
        let sum = crc32c::crc32c(&block[..SEGMENT_SUMMED]);
        block[36..40].copy_from_slice(&sum.to_le_bytes());
        block
    }

    pub fn decode(bytes: &[u8]) -> Result<Segment, HeaderFault> {
        let block = bytes.get(..BLOCK).ok_or(HeaderFault::Short)?;
        if block[..8] != SEGMENT_MAGIC {
            return Err(HeaderFault::Magic);
        }
        let field32 = |at| u32_at(block, at).ok_or(HeaderFault::Short);
        let field64 = |at| u64_at(block, at).ok_or(HeaderFault::Short);
        if field32(36)? != crc32c::crc32c(&block[..SEGMENT_SUMMED]) {
            return Err(HeaderFault::Sum);
        }
        let version = field32(8)?;
        if version != VERSION {
            return Err(HeaderFault::Version(version));
        }
        if !zero(&block[40..]) {
            return Err(HeaderFault::Padding);
        }
        Ok(Segment {
            number: field64(12)?,
            salt: field64(20)?,
            first_lsn: field64(28)?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry<'a> {
    pub lsn: u64,
    pub kind: u8,
    pub body: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    Empty,
    Entry { index: usize, length: usize },
    Group { length: usize },
    Lsn,
}

pub fn entry_size(body: usize) -> Option<usize> {
    padded(ENTRY_HEADER.checked_add(body)?, ALIGN)
}

pub fn entry(salt: u64, bytes: &[u8]) -> Option<Entry<'_>> {
    let (entry, sum, _) = entry_at(bytes, u64_at(bytes, 8)?)?;
    let length = u32::try_from(entry.body.len()).ok()?;
    (sum == entry_sum(salt, entry.lsn, entry.kind, length, entry.body)).then_some(entry)
}

pub fn group_size(bodies: impl Iterator<Item = usize>) -> Option<usize> {
    let mut area = 0usize;
    for body in bodies {
        let entry = padded(ENTRY_HEADER.checked_add(body)?, ALIGN)?;
        area = area.checked_add(entry)?;
    }
    padded(area.checked_add(GROUP_HEADER)?, BLOCK)
}

pub fn encode(
    salt: u64,
    first_lsn: u64,
    entries: &[(u8, &[u8])],
    out: &mut Vec<u8>,
) -> Result<u64, Refused> {
    let count = u32::try_from(entries.len()).map_err(|_| Refused::Lsn)?;
    if count == 0 {
        return Err(Refused::Empty);
    }
    let next_lsn = first_lsn
        .checked_add(u64::from(count))
        .ok_or(Refused::Lsn)?;
    let mut area = 0usize;
    for (index, (_, body)) in entries.iter().enumerate() {
        let too_long = Refused::Entry {
            index,
            length: body.len(),
        };
        if body.len() > MAX_ENTRY {
            return Err(too_long);
        }
        let size = padded(ENTRY_HEADER + body.len(), ALIGN).ok_or(too_long)?;
        area = area.checked_add(size).ok_or(too_long)?;
    }
    let too_long = Refused::Group { length: area };
    let size = area
        .checked_add(GROUP_HEADER)
        .and_then(|length| padded(length, BLOCK))
        .filter(|size| *size <= MAX_GROUP)
        .ok_or(too_long)?;
    let area_length = u32::try_from(area).map_err(|_| too_long)?;
    let start = out.len();
    out.resize(start + size, 0);
    let group = &mut out[start..];
    group[0..4].copy_from_slice(&GROUP_MAGIC);
    group[4..8].copy_from_slice(&count.to_le_bytes());
    group[8..16].copy_from_slice(&first_lsn.to_le_bytes());
    group[16..20].copy_from_slice(&area_length.to_le_bytes());
    let mut at = GROUP_HEADER;
    for (lsn, (kind, body)) in (first_lsn..).zip(entries) {
        let length = body.len() as u32;
        let sum = entry_sum(salt, lsn, *kind, length, body);
        group[at..at + 4].copy_from_slice(&length.to_le_bytes());
        group[at + 4..at + 8].copy_from_slice(&sum.to_le_bytes());
        group[at + 8..at + 16].copy_from_slice(&lsn.to_le_bytes());
        group[at + 16] = *kind;
        group[at + ENTRY_HEADER..at + ENTRY_HEADER + body.len()].copy_from_slice(body);
        at += (ENTRY_HEADER + body.len()).div_ceil(ALIGN) * ALIGN;
    }
    let (head, rest) = group.split_at_mut(GROUP_HEADER);
    let sum = group_sum(salt, &head[..GROUP_SUMMED], &rest[..area]);
    head[20..24].copy_from_slice(&sum.to_le_bytes());
    Ok(next_lsn)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Torn { offset: usize, lsn: u64 },
    Corrupt { offset: usize, lsn: u64 },
}

#[derive(Clone, Copy, Debug)]
pub struct Group<'a> {
    pub first_lsn: u64,
    pub count: u32,
    pub size: usize,
    area: &'a [u8],
}

#[derive(Clone, Debug)]
pub struct Entries<'a> {
    area: &'a [u8],
    lsn: u64,
    left: u32,
}

fn entry_at(area: &[u8], lsn: u64) -> Option<(Entry<'_>, u32, usize)> {
    let length = u32_at(area, 0)?;
    let sum = u32_at(area, 4)?;
    if u64_at(area, 8)? != lsn {
        return None;
    }
    let kind = *area.get(16)?;
    let wide = usize::try_from(length).ok().filter(|l| *l <= MAX_ENTRY)?;
    let body = part(area, ENTRY_HEADER, wide)?;
    let size = padded(ENTRY_HEADER.checked_add(wide)?, ALIGN)?;
    Some((Entry { lsn, kind, body }, sum, size))
}

impl<'a> Iterator for Entries<'a> {
    type Item = Entry<'a>;

    fn next(&mut self) -> Option<Entry<'a>> {
        if self.left == 0 {
            return None;
        }
        let (entry, _, size) = entry_at(self.area, self.lsn)?;
        self.area = self.area.get(size..)?;
        self.lsn = self.lsn.checked_add(1)?;
        self.left -= 1;
        Some(entry)
    }
}

impl<'a> Group<'a> {
    pub fn entries(&self) -> Entries<'a> {
        Entries {
            area: self.area,
            lsn: self.first_lsn,
            left: self.count,
        }
    }
}

enum Unread {
    Short,
    Damaged,
}

fn whole(salt: u64, bytes: &[u8]) -> Result<Group<'_>, Unread> {
    let head = bytes.get(..GROUP_HEADER).ok_or(Unread::Short)?;
    if head[..4] != GROUP_MAGIC || !zero(&head[24..]) {
        return Err(Unread::Damaged);
    }
    let field = |at| u32_at(head, at).ok_or(Unread::Damaged);
    let count = field(4)?;
    let first_lsn = u64_at(head, 8).ok_or(Unread::Damaged)?;
    let length = usize::try_from(field(16)?).map_err(|_| Unread::Damaged)?;
    let size = length
        .checked_add(GROUP_HEADER)
        .and_then(|length| padded(length, BLOCK))
        .filter(|size| *size <= MAX_GROUP)
        .ok_or(Unread::Damaged)?;
    if count == 0 || length == 0 || !length.is_multiple_of(ALIGN) {
        return Err(Unread::Damaged);
    }
    let area = part(bytes, GROUP_HEADER, length).ok_or(Unread::Short)?;
    let filling = bytes
        .get(GROUP_HEADER + length..size)
        .ok_or(Unread::Short)?;
    if !zero(filling) || field(20)? != group_sum(salt, &head[..GROUP_SUMMED], area) {
        return Err(Unread::Damaged);
    }
    let mut rest = area;
    let mut lsn = first_lsn;
    for _ in 0..count {
        let (entry, sum, size) = entry_at(rest, lsn).ok_or(Unread::Damaged)?;
        let length = entry.body.len() as u32;
        if sum != entry_sum(salt, lsn, entry.kind, length, entry.body) {
            return Err(Unread::Damaged);
        }
        let after = rest
            .get(ENTRY_HEADER + entry.body.len()..size)
            .ok_or(Unread::Damaged)?;
        if !zero(after) {
            return Err(Unread::Damaged);
        }
        rest = rest.get(size..).ok_or(Unread::Damaged)?;
        lsn = lsn.checked_add(1).ok_or(Unread::Damaged)?;
    }
    if !rest.is_empty() {
        return Err(Unread::Damaged);
    }
    Ok(Group {
        first_lsn,
        count,
        size,
        area,
    })
}

pub fn following(salt: u64, bytes: &[u8], after: usize) -> Option<(usize, u64)> {
    let mut offset = (after / BLOCK).checked_add(1)?.checked_mul(BLOCK)?;
    while let Some(rest) = bytes.get(offset..) {
        if rest.is_empty() {
            break;
        }
        if let Ok(group) = whole(salt, rest) {
            return Some((offset, group.first_lsn));
        }
        offset = offset.checked_add(BLOCK)?;
    }
    None
}

#[derive(Clone, Debug)]
pub struct Reader<'a> {
    salt: u64,
    bytes: &'a [u8],
    offset: usize,
    lsn: u64,
}

impl<'a> Reader<'a> {
    pub fn new(salt: u64, first_lsn: u64, bytes: &'a [u8]) -> Reader<'a> {
        Reader {
            salt,
            bytes,
            offset: 0,
            lsn: first_lsn,
        }
    }

    pub fn offset(&self) -> usize {
        self.offset
    }

    pub fn lsn(&self) -> u64 {
        self.lsn
    }

    pub fn group(&mut self) -> Result<Option<Group<'a>>, Fault> {
        let rest = self.bytes.get(self.offset..).unwrap_or_default();
        if zero(&rest[..rest.len().min(GROUP_HEADER)]) {
            return Ok(None);
        }
        let (offset, lsn) = (self.offset, self.lsn);
        match whole(self.salt, rest) {
            Ok(group) if group.first_lsn == lsn => {
                let next = lsn
                    .checked_add(u64::from(group.count))
                    .ok_or(Fault::Corrupt { offset, lsn })?;
                self.offset = offset
                    .checked_add(group.size)
                    .ok_or(Fault::Corrupt { offset, lsn })?;
                self.lsn = next;
                Ok(Some(group))
            }
            Ok(_) => Err(Fault::Corrupt { offset, lsn }),
            Err(_) if following(self.salt, self.bytes, offset).is_some() => {
                Err(Fault::Corrupt { offset, lsn })
            }
            Err(_) => Err(Fault::Torn { offset, lsn }),
        }
    }
}

pub fn decode<'a>(
    salt: u64,
    first_lsn: u64,
    bytes: &'a [u8],
    mut each: impl FnMut(Entry<'a>),
) -> Result<(usize, u64), Fault> {
    let mut reader = Reader::new(salt, first_lsn, bytes);
    while let Some(group) = reader.group()? {
        group.entries().for_each(&mut each);
    }
    Ok((reader.offset(), reader.lsn()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SALT: u64 = 0x5a17_5a17_5a17_5a17;

    fn group(first_lsn: u64, bodies: &[&[u8]]) -> Vec<u8> {
        let entries: Vec<(u8, &[u8])> = bodies.iter().map(|body| (7u8, *body)).collect();
        let mut out = Vec::new();
        encode(SALT, first_lsn, &entries, &mut out).unwrap();
        out
    }

    fn read(salt: u64, first_lsn: u64, bytes: &[u8]) -> Result<Vec<(u64, u8, Vec<u8>)>, Fault> {
        let mut found = Vec::new();
        decode(salt, first_lsn, bytes, |entry| {
            found.push((entry.lsn, entry.kind, entry.body.to_vec()));
        })?;
        Ok(found)
    }

    fn summed_again(group: &mut [u8]) {
        let length = u32_at(group, 16).unwrap() as usize;
        let sum = group_sum(
            SALT,
            &group[..GROUP_SUMMED],
            &group[GROUP_HEADER..GROUP_HEADER + length],
        );
        group[20..24].copy_from_slice(&sum.to_le_bytes());
    }

    #[test]
    fn a_single_set_byte_anywhere_is_not_zero() {
        for length in 0..200 {
            let mut bytes = vec![0u8; length];
            assert!(zero(&bytes));
            for at in 0..length {
                for bit in 0..8 {
                    bytes[at] = 1 << bit;
                    assert!(!zero(&bytes), "length {length}, byte {at}, bit {bit}");
                    assert!(!zero(&bytes[at..]));
                    bytes[at] = 0;
                }
            }
        }
    }

    #[test]
    fn the_checksum_is_the_castagnoli_one_of_rfc_3720() {
        assert_eq!(crc32c::crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c::crc32c(&[0u8; 32]), 0x8A91_36AA);
        assert_eq!(crc32c::crc32c(&[0xFFu8; 32]), 0x62A8_AB43);
    }

    #[test]
    fn one_entry_reads_back() {
        let bytes = group(41, &[b"{\"a\":1}"]);
        assert_eq!(bytes.len(), BLOCK);
        assert_eq!(
            read(SALT, 41, &bytes),
            Ok(vec![(41, 7, b"{\"a\":1}".to_vec())])
        );
    }

    #[test]
    fn many_entries_in_several_groups_read_back_in_order() {
        let long = vec![b'x'; 3 * BLOCK];
        let mut bytes = group(1, &[b"", b"one", &long]);
        bytes.extend(group(4, &[b"four", b"five"]));
        bytes.extend([0u8; BLOCK]);
        let found = read(SALT, 1, &bytes).unwrap();
        let lsns: Vec<u64> = found.iter().map(|entry| entry.0).collect();
        assert_eq!(lsns, [1, 2, 3, 4, 5]);
        assert_eq!(found[2].2, long);
        assert_eq!(found[4].2, b"five");
    }

    #[test]
    fn decoding_says_where_the_log_ends_and_which_lsn_comes_next() {
        let mut bytes = group(1, &[b"a", b"b"]);
        bytes.extend([0u8; 2 * BLOCK]);
        assert_eq!(decode(SALT, 1, &bytes, |_| {}), Ok((BLOCK, 3)));
    }

    #[test]
    fn every_flipped_byte_of_a_group_is_refused() {
        let bytes = group(9, &[b"first", b"second body", b""]);
        for at in 0..bytes.len() {
            for mask in [0x01u8, 0x80, 0xFF] {
                let mut damaged = bytes.clone();
                damaged[at] ^= mask;
                assert!(read(SALT, 9, &damaged).is_err(), "byte {at} mask {mask:#x}");
            }
        }
    }

    #[test]
    fn every_truncation_of_a_group_is_torn() {
        let bytes = group(9, &[b"first", b"second body"]);
        for length in 1..bytes.len() {
            assert_eq!(
                read(SALT, 9, &bytes[..length]),
                Err(Fault::Torn { offset: 0, lsn: 9 }),
                "length {length}"
            );
        }
    }

    #[test]
    fn a_truncated_second_group_is_torn_at_its_own_offset() {
        let mut bytes = group(1, &[b"a"]);
        bytes.extend(group(2, &[b"b"]));
        assert_eq!(
            read(SALT, 1, &bytes[..BLOCK + 100]),
            Err(Fault::Torn {
                offset: BLOCK,
                lsn: 2
            })
        );
    }

    #[test]
    fn a_group_written_under_another_salt_is_refused() {
        let bytes = group(1, &[b"a"]);
        assert_eq!(
            read(SALT + 1, 1, &bytes),
            Err(Fault::Torn { offset: 0, lsn: 1 })
        );
    }

    #[test]
    fn a_group_that_does_not_continue_the_numbering_is_corrupt() {
        let mut bytes = group(1, &[b"a"]);
        bytes.extend(group(3, &[b"c"]));
        assert_eq!(
            read(SALT, 1, &bytes),
            Err(Fault::Corrupt {
                offset: BLOCK,
                lsn: 2
            })
        );
        assert_eq!(
            read(SALT, 2, &bytes),
            Err(Fault::Corrupt { offset: 0, lsn: 2 })
        );
    }

    #[test]
    fn an_entry_numbered_out_of_turn_is_refused_even_with_a_matching_group_sum() {
        let mut bytes = group(1, &[b"a", b"b"]);
        let second = GROUP_HEADER + 24;
        bytes[second + 8..second + 16].copy_from_slice(&5u64.to_le_bytes());
        summed_again(&mut bytes);
        assert!(read(SALT, 1, &bytes).is_err());
    }

    #[test]
    fn a_group_length_beyond_the_bytes_is_refused() {
        let mut bytes = group(1, &[b"a"]);
        bytes[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            read(SALT, 1, &bytes),
            Err(Fault::Torn { offset: 0, lsn: 1 })
        );
        bytes[16..20].copy_from_slice(&((MAX_GROUP - BLOCK) as u32).to_le_bytes());
        assert_eq!(
            read(SALT, 1, &bytes),
            Err(Fault::Torn { offset: 0, lsn: 1 })
        );
    }

    #[test]
    fn an_entry_length_beyond_the_bound_or_the_group_is_refused() {
        for length in [u32::MAX, MAX_ENTRY as u32 + 1, 4000] {
            let mut bytes = group(1, &[b"a"]);
            bytes[GROUP_HEADER..GROUP_HEADER + 4].copy_from_slice(&length.to_le_bytes());
            summed_again(&mut bytes);
            assert_eq!(
                read(SALT, 1, &bytes),
                Err(Fault::Torn { offset: 0, lsn: 1 }),
                "length {length}"
            );
        }
    }

    #[test]
    fn an_entry_count_beyond_the_entries_is_refused() {
        let mut bytes = group(1, &[b"a"]);
        bytes[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        summed_again(&mut bytes);
        assert_eq!(
            read(SALT, 1, &bytes),
            Err(Fault::Torn { offset: 0, lsn: 1 })
        );
    }

    #[test]
    fn a_damaged_group_before_a_valid_one_is_corrupt() {
        let mut bytes = group(1, &[b"a"]);
        bytes.extend(group(2, &[b"b"]));
        bytes.extend(group(3, &[b"c"]));
        bytes[BLOCK + 40] ^= 1;
        assert_eq!(following(SALT, &bytes, BLOCK), Some((2 * BLOCK, 3)));
        let mut seen = Vec::new();
        let fault = decode(SALT, 1, &bytes, |entry| seen.push(entry.lsn));
        assert_eq!(
            fault,
            Err(Fault::Corrupt {
                offset: BLOCK,
                lsn: 2
            })
        );
        assert_eq!(seen, [1]);
    }

    #[test]
    fn a_damaged_last_group_is_torn_and_nothing_valid_follows() {
        let mut bytes = group(1, &[b"a"]);
        bytes.extend(group(2, &[b"b"]));
        bytes.extend([0u8; 3 * BLOCK]);
        bytes[BLOCK + 40] ^= 1;
        assert_eq!(following(SALT, &bytes, BLOCK), None);
        assert_eq!(
            read(SALT, 1, &bytes),
            Err(Fault::Torn {
                offset: BLOCK,
                lsn: 2
            })
        );
    }

    #[test]
    fn a_body_over_the_bound_and_an_empty_group_are_not_encoded() {
        let mut out = Vec::new();
        let long = vec![0u8; MAX_ENTRY + 1];
        assert_eq!(
            encode(SALT, 1, &[(1, &long)], &mut out),
            Err(Refused::Entry {
                index: 0,
                length: MAX_ENTRY + 1
            })
        );
        assert_eq!(encode(SALT, 1, &[], &mut out), Err(Refused::Empty));
        assert_eq!(
            encode(SALT, u64::MAX, &[(1, b"a")], &mut out),
            Err(Refused::Lsn)
        );
        assert!(out.is_empty());
    }

    #[test]
    fn a_segment_header_reads_back() {
        let segment = Segment {
            number: 12,
            salt: SALT,
            first_lsn: 9000,
        };
        assert_eq!(Segment::decode(&segment.encode()), Ok(segment));
    }

    #[test]
    fn every_flipped_byte_of_a_segment_header_is_refused() {
        let block = Segment {
            number: 12,
            salt: SALT,
            first_lsn: 9000,
        }
        .encode();
        for at in 0..BLOCK {
            let mut damaged = block;
            damaged[at] ^= 0x01;
            assert!(Segment::decode(&damaged).is_err(), "byte {at}");
        }
        assert_eq!(
            Segment::decode(&block[..BLOCK - 1]),
            Err(HeaderFault::Short)
        );
    }
}
