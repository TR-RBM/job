#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Insn {
    pub code: u8,
    pub regs: u8,
    pub off: i16,
    pub imm: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Received,
    Sent,
}

impl Direction {
    pub fn field(self) -> i16 {
        match self {
            Self::Received => 0,
            Self::Sent => 16,
        }
    }

    pub fn attach_type(self) -> u32 {
        match self {
            Self::Received => 0,
            Self::Sent => 1,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Received => "received",
            Self::Sent => "sent",
        }
    }
}

pub const KEY_SIZE: u32 = 8;
pub const VALUE_SIZE: u32 = 32;

const MOVE_REGISTER: u8 = 0xbf;
const MOVE_VALUE: u8 = 0xb7;
const ADD_VALUE: u8 = 0x07;
const LOAD_WORD: u8 = 0x61;
const STORE_DOUBLE: u8 = 0x7b;
const ADD_ATOMIC_DOUBLE: u8 = 0xdb;
const LOAD_WIDE: u8 = 0x18;
const JUMP: u8 = 0x05;
const JUMP_IF_EQUAL: u8 = 0x15;
const CALL: u8 = 0x85;
const EXIT: u8 = 0x95;

const PSEUDO_MAP_FD: u8 = 1;
const LOOKUP_ELEM: i32 = 1;
const UPDATE_ELEM: i32 = 2;
const SKB_ANCESTOR_CGROUP_ID: i32 = 83;
const SKB_LEN: i16 = 0;
const SKB_IFINDEX: i16 = 40;
const LOOPBACK_IFINDEX: i32 = 1;
const NOEXIST: i32 = 1;
const ALLOW: i32 = 1;
const KEY: i16 = -8;
const VALUE: i16 = -40;

const PACKET: u8 = 6;
const FRAME: u8 = 10;

fn insn(code: u8, dst: u8, src: u8, off: i16, imm: i32) -> Insn {
    Insn {
        code,
        regs: dst | (src << 4),
        off,
        imm,
    }
}

fn map_address(dst: u8, map: i32) -> [Insn; 2] {
    [
        insn(LOAD_WIDE, dst, PSEUDO_MAP_FD, 0, map),
        insn(0, 0, 0, 0, 0),
    ]
}

fn key_address(dst: u8) -> [Insn; 2] {
    [
        insn(MOVE_REGISTER, dst, FRAME, 0, 0),
        insn(ADD_VALUE, dst, 0, 0, i32::from(KEY)),
    ]
}

pub struct Layout {
    pub skip_loopback: usize,
    pub skip_unknown: usize,
    pub to_create: usize,
    pub to_end: usize,
    pub create: usize,
    pub end: usize,
}

pub fn build(map: i32, level: u32, direction: Direction) -> (Vec<Insn>, Layout) {
    let field = direction.field();
    let mut program = vec![
        insn(MOVE_REGISTER, PACKET, 1, 0, 0),
        insn(LOAD_WORD, 1, PACKET, SKB_IFINDEX, 0),
    ];
    let skip_loopback = program.len();
    program.push(insn(JUMP_IF_EQUAL, 1, 0, 0, LOOPBACK_IFINDEX));
    program.extend([
        insn(MOVE_REGISTER, 1, PACKET, 0, 0),
        insn(MOVE_VALUE, 2, 0, 0, level as i32),
        insn(CALL, 0, 0, 0, SKB_ANCESTOR_CGROUP_ID),
    ]);
    let skip_unknown = program.len();
    program.push(insn(JUMP_IF_EQUAL, 0, 0, 0, 0));
    program.push(insn(STORE_DOUBLE, FRAME, 0, KEY, 0));
    program.extend(map_address(1, map));
    program.extend(key_address(2));
    program.push(insn(CALL, 0, 0, 0, LOOKUP_ELEM));
    let to_create = program.len();
    program.push(insn(JUMP_IF_EQUAL, 0, 0, 0, 0));
    program.extend([
        insn(LOAD_WORD, 1, PACKET, SKB_LEN, 0),
        insn(ADD_ATOMIC_DOUBLE, 0, 1, field, 0),
        insn(MOVE_VALUE, 1, 0, 0, 1),
        insn(ADD_ATOMIC_DOUBLE, 0, 1, field + 8, 0),
    ]);
    let to_end = program.len();
    program.push(insn(JUMP, 0, 0, 0, 0));
    let create = program.len();
    program.push(insn(MOVE_VALUE, 1, 0, 0, 0));
    for slot in 0..4 {
        program.push(insn(STORE_DOUBLE, FRAME, 1, VALUE + 8 * slot, 0));
    }
    program.extend([
        insn(LOAD_WORD, 1, PACKET, SKB_LEN, 0),
        insn(STORE_DOUBLE, FRAME, 1, VALUE + field, 0),
        insn(MOVE_VALUE, 1, 0, 0, 1),
        insn(STORE_DOUBLE, FRAME, 1, VALUE + field + 8, 0),
    ]);
    program.extend(map_address(1, map));
    program.extend(key_address(2));
    program.extend([
        insn(MOVE_REGISTER, 3, FRAME, 0, 0),
        insn(ADD_VALUE, 3, 0, 0, i32::from(VALUE)),
        insn(MOVE_VALUE, 4, 0, 0, NOEXIST),
        insn(CALL, 0, 0, 0, UPDATE_ELEM),
    ]);
    let end = program.len();
    program.extend([insn(MOVE_VALUE, 0, 0, 0, ALLOW), insn(EXIT, 0, 0, 0, 0)]);
    let layout = Layout {
        skip_loopback,
        skip_unknown,
        to_create,
        to_end,
        create,
        end,
    };
    for (at, target) in [
        (skip_loopback, end),
        (skip_unknown, end),
        (to_create, create),
        (to_end, end),
    ] {
        program[at].off = (target - at - 1) as i16;
    }
    (program, layout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lands(program: &[Insn], at: usize) -> usize {
        (at as i64 + 1 + i64::from(program[at].off)) as usize
    }

    #[test]
    fn every_jump_lands_where_the_layout_says() {
        let (program, layout) = build(7, 3, Direction::Sent);
        assert_eq!(lands(&program, layout.skip_loopback), layout.end);
        assert_eq!(lands(&program, layout.skip_unknown), layout.end);
        assert_eq!(lands(&program, layout.to_create), layout.create);
        assert_eq!(lands(&program, layout.to_end), layout.end);
        assert_eq!(layout.end, program.len() - 2);
    }

    #[test]
    fn the_program_ends_by_letting_the_packet_pass() {
        let (program, _) = build(7, 3, Direction::Received);
        let last = &program[program.len() - 2..];
        assert_eq!(last[0], insn(MOVE_VALUE, 0, 0, 0, 1));
        assert_eq!(last[1].code, EXIT);
    }

    #[test]
    fn each_direction_adds_to_its_own_two_fields() {
        for (direction, bytes) in [(Direction::Received, 0), (Direction::Sent, 16)] {
            let (program, _) = build(7, 3, direction);
            let added: Vec<i16> = program
                .iter()
                .filter(|insn| insn.code == ADD_ATOMIC_DOUBLE)
                .map(|insn| insn.off)
                .collect();
            assert_eq!(added, [bytes, bytes + 8]);
        }
    }

    #[test]
    fn a_new_entry_is_zero_but_for_its_own_direction() {
        let (program, layout) = build(7, 3, Direction::Sent);
        let stored: Vec<i16> = program[layout.create..layout.end]
            .iter()
            .filter(|insn| insn.code == STORE_DOUBLE)
            .map(|insn| insn.off)
            .collect();
        assert_eq!(stored, [-40, -32, -24, -16, -24, -16]);
    }

    #[test]
    fn the_level_and_the_map_are_written_into_the_program() {
        let (program, _) = build(9, 5, Direction::Sent);
        assert!(program.contains(&insn(MOVE_VALUE, 2, 0, 0, 5)));
        let maps = program
            .iter()
            .filter(|insn| insn.code == LOAD_WIDE && insn.imm == 9)
            .count();
        assert_eq!(maps, 2);
    }
}
