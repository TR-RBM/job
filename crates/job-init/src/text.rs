use core::fmt::{self, Write};

#[derive(Clone, Copy)]
pub struct Text<const N: usize> {
    bytes: [u8; N],
    used: usize,
    cut: bool,
}

impl<const N: usize> Text<N> {
    pub const fn new() -> Text<N> {
        Text {
            bytes: [0; N],
            used: 0,
            cut: false,
        }
    }

    pub fn clear(&mut self) {
        self.used = 0;
        self.cut = false;
    }

    pub fn is_empty(&self) -> bool {
        self.used == 0
    }

    pub fn is_cut(&self) -> bool {
        self.cut
    }

    pub fn as_str(&self) -> &str {
        let bytes = self.bytes.get(..self.used).unwrap_or(&[]);
        match core::str::from_utf8(bytes) {
            Ok(text) => text,
            Err(error) => {
                core::str::from_utf8(bytes.get(..error.valid_up_to()).unwrap_or(&[])).unwrap_or("")
            }
        }
    }

    fn push_char(&mut self, character: char) -> bool {
        if self.cut {
            return false;
        }
        let shown = if character.is_control() {
            ' '
        } else {
            character
        };
        let mut encoded = [0u8; 4];
        let bytes = shown.encode_utf8(&mut encoded).as_bytes();
        let end = self.used.saturating_add(bytes.len());
        match self.bytes.get_mut(self.used..end) {
            Some(slot) => {
                slot.copy_from_slice(bytes);
                self.used = end;
                true
            }
            None => {
                self.cut = true;
                false
            }
        }
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) {
        for chunk in bytes.utf8_chunks() {
            for character in chunk.valid().chars() {
                if !self.push_char(character) {
                    return;
                }
            }
            if !chunk.invalid().is_empty() && !self.push_char(char::REPLACEMENT_CHARACTER) {
                return;
            }
        }
    }

    pub fn set(&mut self, bytes: &[u8]) {
        self.clear();
        self.push_bytes(bytes);
    }
}

impl<const N: usize> Write for Text<N> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.push_bytes(text.as_bytes());
        Ok(())
    }
}

pub fn trimmed(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .map_or(start, |at| at.saturating_add(1));
    bytes.get(start..end).unwrap_or(&[])
}

pub fn number(bytes: &[u8]) -> Option<u64> {
    let digits = trimmed(bytes);
    if digits.is_empty() {
        return None;
    }
    let mut value = 0u64;
    for digit in digits {
        let step = u64::from(digit.checked_sub(b'0').filter(|d| *d < 10)?);
        value = value.checked_mul(10)?.checked_add(step)?;
    }
    Some(value)
}

pub fn hex(bytes: &[u8]) -> Option<u32> {
    let digits = trimmed(bytes);
    if digits.is_empty() || digits.len() > 8 {
        return None;
    }
    let mut value = 0u32;
    for digit in digits {
        let step = char::from(*digit).to_digit(16)?;
        value = value.checked_mul(16)?.checked_add(step)?;
    }
    Some(value)
}

pub fn seconds_ms(out: &mut impl Write, ms: u64) {
    let _ = write!(out, "{}.{:03}", ms / 1000, ms % 1000);
}

const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];

fn hundredths(value: u64, scale: u128) -> u128 {
    u128::from(value)
        .saturating_mul(100)
        .saturating_add(scale / 2)
        .checked_div(scale)
        .unwrap_or(0)
}

pub fn size_pair(out: &mut impl Write, part: u64, whole: u64) {
    let mut unit = 0usize;
    let mut scale: u128 = 1;
    while hundredths(whole, scale) >= 100_000 && unit < UNITS.len().saturating_sub(1) {
        scale = scale.saturating_mul(1024);
        unit = unit.saturating_add(1);
    }
    let (part, whole) = (hundredths(part, scale), hundredths(whole, scale));
    let _ = write!(
        out,
        "{:>3}.{:02}/{:>3}.{:02} {}",
        part / 100,
        part % 100,
        whole / 100,
        whole % 100,
        UNITS.get(unit).copied().unwrap_or("?")
    );
}

pub fn ipv4(out: &mut impl Write, octets: [u8; 4]) {
    let [a, b, c, d] = octets;
    let _ = write!(out, "{a}.{b}.{c}.{d}");
}

pub fn ipv6(out: &mut impl Write, groups: [u16; 8]) {
    let embedded = match groups {
        [0, 0, 0, 0, 0, 0xffff, high, low] => Some(("::ffff:", high, low)),
        [0, 0, 0, 0, 0xffff, 0, high, low] => Some(("::ffff:0:", high, low)),
        _ => None,
    };
    if let Some((prefix, high, low)) = embedded {
        let [a, b] = high.to_be_bytes();
        let [c, d] = low.to_be_bytes();
        let _ = out.write_str(prefix);
        ipv4(out, [a, b, c, d]);
        return;
    }
    let mut best = (0usize, 0usize);
    let mut run = (0usize, 0usize);
    for (index, group) in groups.iter().enumerate() {
        if *group == 0 {
            if run.1 == 0 {
                run.0 = index;
            }
            run.1 = run.1.saturating_add(1);
            if run.1 > best.1 {
                best = run;
            }
        } else {
            run = (0, 0);
        }
    }
    let skip = if best.1 >= 2 { Some(best) } else { None };
    let mut index = 0usize;
    let mut first = true;
    while let Some(group) = groups.get(index) {
        if let Some((start, length)) = skip
            && index == start
        {
            let _ = out.write_str("::");
            index = index.saturating_add(length);
            first = true;
            continue;
        }
        if !first {
            let _ = out.write_str(":");
        }
        let _ = write!(out, "{group:x}");
        first = false;
        index = index.saturating_add(1);
    }
}

pub fn civil_date(out: &mut impl Write, epoch_seconds: i64) {
    let days = epoch_seconds.div_euclid(86_400);
    let of_day = epoch_seconds.rem_euclid(86_400);
    let shifted = days.saturating_add(719_468);
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era = day_of_era
        .saturating_sub(day_of_era / 1460)
        .saturating_add(day_of_era / 36_524)
        .saturating_sub(day_of_era / 146_096)
        / 365;
    let day_of_year = day_of_era.saturating_sub(
        year_of_era
            .saturating_mul(365)
            .saturating_add(year_of_era / 4)
            .saturating_sub(year_of_era / 100),
    );
    let month_index = day_of_year.saturating_mul(5).saturating_add(2) / 153;
    let day = day_of_year
        .saturating_sub(month_index.saturating_mul(153).saturating_add(2) / 5)
        .saturating_add(1);
    let month = if month_index < 10 {
        month_index.saturating_add(3)
    } else {
        month_index.saturating_sub(9)
    };
    let year = year_of_era
        .saturating_add(era.saturating_mul(400))
        .saturating_add(i64::from(month <= 2));
    let _ = write!(
        out,
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        of_day / 3600,
        of_day % 3600 / 60,
        of_day % 60
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(write: impl Fn(&mut Text<64>)) -> Text<64> {
        let mut text = Text::new();
        write(&mut text);
        text
    }

    #[test]
    fn an_ipv6_address_compresses_its_longest_zero_run() {
        let groups = [0xfe80, 0, 0, 0, 0x5054, 0xff, 0xfe12, 0x3456];
        assert_eq!(
            shown(|t| ipv6(t, groups)).as_str(),
            "fe80::5054:ff:fe12:3456"
        );
        assert_eq!(shown(|t| ipv6(t, [0, 0, 0, 0, 0, 0, 0, 1])).as_str(), "::1");
        assert_eq!(
            shown(|t| ipv6(t, [0x2001, 0xdb8, 0, 1, 0, 0, 0, 1])).as_str(),
            "2001:db8:0:1::1"
        );
    }

    #[test]
    fn a_date_is_shown_in_utc_from_the_epoch() {
        assert_eq!(
            shown(|t| civil_date(t, 0)).as_str(),
            "1970-01-01 00:00:00 UTC"
        );
        assert_eq!(
            shown(|t| civil_date(t, 1_791_633_600)).as_str(),
            "2026-10-10 12:00:00 UTC"
        );
        assert_eq!(
            shown(|t| civil_date(t, 951_782_400)).as_str(),
            "2000-02-29 00:00:00 UTC"
        );
    }

    #[test]
    fn sizes_and_times_have_fixed_places() {
        assert_eq!(shown(|t| seconds_ms(t, 3871)).as_str(), "3.871");
        assert_eq!(shown(|t| seconds_ms(t, 4)).as_str(), "0.004");
    }

    #[test]
    fn a_pair_of_sizes_shares_a_unit_and_keeps_its_width() {
        let gib = 1u64 << 30;
        assert_eq!(
            shown(|t| size_pair(t, gib * 17 / 10, gib * 19 / 10)).as_str(),
            "  1.70/  1.90 GiB"
        );
        assert_eq!(
            shown(|t| size_pair(t, 0, gib * 1024)).as_str(),
            "  0.00/  1.00 TiB"
        );
        assert_eq!(shown(|t| size_pair(t, 0, 999)).as_str(), "  0.00/999.00 B");
        assert_eq!(
            shown(|t| size_pair(t, u64::MAX, u64::MAX)).as_str(),
            " 16.00/ 16.00 EiB"
        );
    }

    #[test]
    fn numbers_and_hex_are_read_without_allocation() {
        assert_eq!(number(b" 1994752 \n"), Some(1_994_752));
        assert_eq!(number(b"12a"), None);
        assert_eq!(hex(b"01BCA8C0"), Some(0x01BC_A8C0));
        assert_eq!(hex(b"123456789"), None);
    }

    #[test]
    fn a_full_text_drops_what_does_not_fit_and_control_bytes_become_spaces() {
        let mut text: Text<4> = Text::new();
        text.push_bytes(b"a\tbcdef");
        assert_eq!(text.as_str(), "a bc");
    }

    #[test]
    fn a_byte_that_is_not_utf8_is_marked_and_the_rest_kept() {
        let mut text: Text<64> = Text::new();
        text.push_bytes(b"ACME \xc4rger GmbH product");
        assert_eq!(text.as_str(), "ACME \u{fffd}rger GmbH product");
    }

    #[test]
    fn every_control_character_becomes_a_space() {
        let mut text: Text<16> = Text::new();
        text.push_bytes("a\u{9b}b\u{7f}c\td".as_bytes());
        assert_eq!(text.as_str(), "a b c d");
    }

    #[test]
    fn a_size_just_below_a_change_of_unit_takes_the_larger_unit() {
        assert_eq!(
            shown(|t| size_pair(t, 341_331, 1_023_995)).as_str(),
            "  0.33/  0.98 MiB"
        );
        assert_eq!(shown(|t| size_pair(t, 0, 999)).as_str(), "  0.00/999.00 B");
    }

    #[test]
    fn an_ipv4_mapped_address_ends_in_dotted_form() {
        let groups = [0, 0, 0, 0, 0, 0xffff, 0xc000, 0x0201];
        assert_eq!(shown(|t| ipv6(t, groups)).as_str(), "::ffff:192.0.2.1");
        assert_eq!(
            shown(|t| ipv6(t, [0, 0, 0, 0, 0, 0, 0xc000, 0x0201])).as_str(),
            "::c000:201"
        );
    }

    #[test]
    fn an_ipv4_translated_address_ends_in_dotted_form() {
        let groups = [0, 0, 0, 0, 0xffff, 0, 0xc000, 0x0201];
        assert_eq!(shown(|t| ipv6(t, groups)).as_str(), "::ffff:0:192.0.2.1");
    }

    #[test]
    fn a_text_is_cut_only_when_something_did_not_fit() {
        let mut text: Text<4> = Text::new();
        text.push_bytes("abcé".as_bytes());
        assert_eq!(text.as_str(), "abc");
        assert!(text.is_cut());
        text.set(b"abcd");
        assert!(!text.is_cut());
        text.set(b"abc");
        assert!(!text.is_cut());
    }

    #[test]
    fn a_cut_text_takes_nothing_after_the_cut() {
        let mut text: Text<4> = Text::new();
        text.push_bytes(b"abc");
        text.push_bytes("é".as_bytes());
        text.push_bytes(b"d");
        assert_eq!(text.as_str(), "abc");
    }
}
