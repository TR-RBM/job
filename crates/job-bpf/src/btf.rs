use std::io;

const MAGIC: u16 = 0xeb9f;
const STRUCT: u32 = 4;
const UNION: u32 = 5;
const TYPEDEF: u32 = 8;
const PTR: u32 = 2;
const FUNC_PROTO: u32 = 13;

struct Type {
    name: u32,
    info: u32,
    size_or_type: u32,
    extra: usize,
}

pub struct Btf {
    data: Vec<u8>,
    strings: usize,
    types: Vec<Type>,
}

fn bad(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("the kernel's type data: {what}"),
    )
}

fn word(data: &[u8], at: usize) -> io::Result<u32> {
    data.get(at..at + 4)
        .and_then(|bytes| bytes.try_into().ok())
        .map(u32::from_le_bytes)
        .ok_or_else(|| bad("it ends inside a value"))
}

impl Type {
    fn kind(&self) -> u32 {
        (self.info >> 24) & 0x1f
    }

    fn count(&self) -> usize {
        (self.info & 0xffff) as usize
    }

    fn extra_size(&self) -> io::Result<usize> {
        let count = self.count();
        Ok(match self.kind() {
            1 | 14 | 17 => 4,
            3 => 12,
            4 | 5 | 15 | 19 => 12 * count,
            6 | 13 => 8 * count,
            2 | 7 | 8 | 9 | 10 | 11 | 12 | 16 | 18 => 0,
            other => return Err(bad(&format!("kind {other} is not known"))),
        })
    }
}

impl Btf {
    pub fn read() -> io::Result<Self> {
        Self::parse(std::fs::read("/sys/kernel/btf/vmlinux")?)
    }

    pub fn parse(data: Vec<u8>) -> io::Result<Self> {
        if data.len() < 24 || u16::from_le_bytes([data[0], data[1]]) != MAGIC {
            return Err(bad("the header is not one"));
        }
        let header = word(&data, 4)? as usize;
        let type_at = header + word(&data, 8)? as usize;
        let type_end = type_at + word(&data, 12)? as usize;
        let strings = header + word(&data, 16)? as usize;
        let mut types = vec![Type {
            name: 0,
            info: 0,
            size_or_type: 0,
            extra: 0,
        }];
        let mut at = type_at;
        while at < type_end {
            let found = Type {
                name: word(&data, at)?,
                info: word(&data, at + 4)?,
                size_or_type: word(&data, at + 8)?,
                extra: at + 12,
            };
            at += 12 + found.extra_size()?;
            types.push(found);
        }
        Ok(Self {
            data,
            strings,
            types,
        })
    }

    fn name(&self, at: u32) -> &[u8] {
        let from = self.strings + at as usize;
        let rest = self.data.get(from..).unwrap_or(&[]);
        let end = rest.iter().position(|&byte| byte == 0).unwrap_or(0);
        &rest[..end]
    }

    fn named(&self, kind: u32, name: &str) -> io::Result<usize> {
        self.types
            .iter()
            .position(|found| {
                found.kind() == kind && found.name != 0 && self.name(found.name) == name.as_bytes()
            })
            .ok_or_else(|| bad(&format!("`{name}` is not in it")))
    }

    fn member_in(&self, id: usize, member: &str) -> io::Result<Option<u32>> {
        let found = self.types.get(id).ok_or_else(|| bad("a type is missing"))?;
        let flagged = found.info >> 31 == 1;
        for index in 0..found.count() {
            let at = found.extra + 12 * index;
            let name = word(&self.data, at)?;
            let kind_of = word(&self.data, at + 4)? as usize;
            let raw = word(&self.data, at + 8)?;
            let bits = if flagged { raw & 0x00ff_ffff } else { raw };
            if name != 0 && self.name(name) == member.as_bytes() {
                return Ok(Some(bits / 8));
            }
            if name == 0
                && let Some(inner) = self.types.get(kind_of)
                && matches!(inner.kind(), STRUCT | UNION)
                && let Some(offset) = self.member_in(kind_of, member)?
            {
                return Ok(Some(bits / 8 + offset));
            }
        }
        Ok(None)
    }

    pub fn offset(&self, of: &str, member: &str) -> io::Result<i16> {
        let id = self.named(STRUCT, of)?;
        let found = self
            .member_in(id, member)?
            .ok_or_else(|| bad(&format!("`{of}` has no `{member}`")))?;
        i16::try_from(found).map_err(|_| bad(&format!("`{member}` of `{of}` lies too far in")))
    }

    pub fn tracepoint(&self, name: &str) -> io::Result<(u32, usize)> {
        let id = self.named(TYPEDEF, &format!("btf_trace_{name}"))?;
        let pointer = self
            .types
            .get(self.types[id].size_or_type as usize)
            .filter(|found| found.kind() == PTR)
            .ok_or_else(|| bad("a tracepoint is not a pointer to a function"))?;
        let proto = self
            .types
            .get(pointer.size_or_type as usize)
            .filter(|found| found.kind() == FUNC_PROTO)
            .ok_or_else(|| bad("a tracepoint is not a pointer to a function"))?;
        Ok((id as u32, proto.count().saturating_sub(1)))
    }
}
