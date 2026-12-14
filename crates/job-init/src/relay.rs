pub const LINE: usize = 448;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    Newline,
    Cut,
    Unended,
}

pub struct Relay {
    pending: [u8; LINE],
    used: usize,
    cutting: bool,
}

impl Relay {
    pub const fn new() -> Relay {
        Relay {
            pending: [0; LINE],
            used: 0,
            cutting: false,
        }
    }

    pub fn feed(&mut self, bytes: &[u8], mut line: impl FnMut(&[u8], End)) {
        let mut rest = bytes;
        while !rest.is_empty() {
            let newline = rest.iter().position(|byte| *byte == b'\n');
            let (piece, after) = match newline {
                Some(at) => (
                    rest.get(..at).unwrap_or(&[]),
                    rest.get(at.saturating_add(1)..).unwrap_or(&[]),
                ),
                None => (rest, &[][..]),
            };
            self.take(piece, &mut line);
            if newline.is_some() {
                if !self.cutting {
                    line(self.held(), End::Newline);
                }
                self.used = 0;
                self.cutting = false;
            }
            rest = after;
        }
    }

    pub fn finish(&mut self, mut line: impl FnMut(&[u8], End)) {
        if self.used > 0 && !self.cutting {
            line(self.held(), End::Unended);
        }
        self.used = 0;
        self.cutting = false;
    }

    fn take(&mut self, piece: &[u8], line: &mut impl FnMut(&[u8], End)) {
        if self.cutting {
            return;
        }
        let room = LINE.saturating_sub(self.used);
        let (fits, over) = piece.split_at(piece.len().min(room));
        if let Some(slot) = self
            .pending
            .get_mut(self.used..self.used.saturating_add(fits.len()))
        {
            slot.copy_from_slice(fits);
            self.used = self.used.saturating_add(fits.len());
        }
        if !over.is_empty() {
            line(self.held(), End::Cut);
            self.used = 0;
            self.cutting = true;
        }
    }

    fn held(&self) -> &[u8] {
        self.pending.get(..self.used).unwrap_or(&[])
    }
}

pub fn shown(bytes: &[u8], mut each: impl FnMut(u8)) {
    for chunk in bytes.utf8_chunks() {
        for character in chunk.valid().chars() {
            let mut encoded = [0u8; 4];
            let encoded = character.encode_utf8(&mut encoded).as_bytes();
            if character.is_control() && character != '\t' {
                encoded.iter().for_each(|_| each(b' '));
            } else {
                encoded.iter().for_each(|byte| each(*byte));
            }
        }
        chunk.invalid().iter().for_each(|_| each(b' '));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    All,
    Notice,
    Nothing,
}

pub fn within(kept: usize, more: usize, limit: usize) -> Keep {
    if kept >= limit {
        Keep::Nothing
    } else if kept.saturating_add(more) <= limit {
        Keep::All
    } else {
        Keep::Notice
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(relay: &mut Relay, reads: &[&[u8]]) -> Vec<(String, End)> {
        let mut out = Vec::new();
        for bytes in reads {
            relay.feed(bytes, |text, end| {
                out.push((String::from_utf8_lossy(text).into_owned(), end));
            });
        }
        out
    }

    #[test]
    fn a_line_split_over_reads_comes_out_whole() {
        let mut relay = Relay::new();
        let out = lines(&mut relay, &[b"jobd sta", b"rted\nsecond", b" line\n"]);
        assert_eq!(
            out,
            [
                ("jobd started".to_owned(), End::Newline),
                ("second line".to_owned(), End::Newline)
            ]
        );
    }

    #[test]
    fn a_long_line_is_cut_once_and_its_rest_dropped() {
        let mut relay = Relay::new();
        let long = vec![b'x'; LINE * 3];
        let out = lines(&mut relay, &[&long, b"tail of the long line\nnext\n"]);
        assert_eq!(out.len(), 2);
        assert_eq!(
            out.first().map(|(text, end)| (text.len(), *end)),
            Some((LINE, End::Cut))
        );
        assert_eq!(out.get(1), Some(&("next".to_owned(), End::Newline)));
    }

    #[test]
    fn a_line_of_exactly_the_capacity_is_not_cut() {
        let mut relay = Relay::new();
        let mut exact = vec![b'y'; LINE];
        exact.push(b'\n');
        let out = lines(&mut relay, &[&exact]);
        assert_eq!(
            out.first().map(|(text, end)| (text.len(), *end)),
            Some((LINE, End::Newline))
        );
    }

    #[test]
    fn a_line_one_byte_over_the_capacity_is_cut() {
        let mut relay = Relay::new();
        let mut over = vec![b'z'; LINE + 1];
        over.push(b'\n');
        let out = lines(&mut relay, &[&over, b"after\n"]);
        assert_eq!(
            out.iter()
                .map(|(text, end)| (text.len(), *end))
                .collect::<Vec<_>>(),
            [(LINE, End::Cut), (5, End::Newline)]
        );
    }

    #[test]
    fn an_unended_last_line_comes_out_at_the_finish() {
        let mut relay = Relay::new();
        let mut out = lines(&mut relay, &[b"done\nthread 'main' panicked at"]);
        relay.finish(|text, end| out.push((String::from_utf8_lossy(text).into_owned(), end)));
        assert_eq!(
            out,
            [
                ("done".to_owned(), End::Newline),
                ("thread 'main' panicked at".to_owned(), End::Unended)
            ]
        );
        let after = lines(&mut relay, &[b"a new start\n"]);
        assert_eq!(after, [("a new start".to_owned(), End::Newline)]);
    }

    #[test]
    fn control_bytes_become_spaces_and_text_stays() {
        let mut out = Vec::new();
        shown(
            b"a\x1b[2Jb\rc\td\x7fe\xc2\x9bf \xc3\xa4 \x9b\xe2\x82\xac",
            |byte| out.push(byte),
        );
        assert_eq!(out, b"a [2Jb c\td e  f \xc3\xa4  \xe2\x82\xac");
    }

    #[test]
    fn the_limit_keeps_whole_blocks_then_one_notice() {
        assert_eq!(within(0, 100, 100), Keep::All);
        assert_eq!(within(1, 100, 100), Keep::Notice);
        assert_eq!(within(100, 1, 100), Keep::Nothing);
        assert_eq!(within(usize::MAX, usize::MAX, 100), Keep::Nothing);
    }
}
