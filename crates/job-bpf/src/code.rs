#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Insn {
    pub code: u8,
    pub regs: u8,
    pub off: i16,
    pub imm: i32,
}

pub const MOVE_REGISTER: u8 = 0xbf;
pub const MOVE_VALUE: u8 = 0xb7;
pub const ADD_VALUE: u8 = 0x07;
pub const AND_VALUE: u8 = 0x57;
pub const SHIFT_LEFT: u8 = 0x67;
pub const SHIFT_RIGHT: u8 = 0x77;
pub const LOAD_BYTE: u8 = 0x71;
pub const LOAD_WORD: u8 = 0x61;
pub const LOAD_DOUBLE: u8 = 0x79;
pub const STORE_BYTE: u8 = 0x73;
pub const STORE_WORD: u8 = 0x63;
pub const STORE_DOUBLE: u8 = 0x7b;
pub const ADD_ATOMIC_DOUBLE: u8 = 0xdb;
pub const LOAD_WIDE: u8 = 0x18;
pub const JUMP: u8 = 0x05;
pub const JUMP_IF_EQUAL: u8 = 0x15;
pub const JUMP_IF_NOT_EQUAL: u8 = 0x55;
pub const JUMP_IF_REGISTERS_EQUAL: u8 = 0x1d;
pub const JUMP_IF_REGISTERS_DIFFER: u8 = 0x5d;
pub const CALL: u8 = 0x85;
pub const EXIT: u8 = 0x95;

pub const PSEUDO_MAP_FD: u8 = 1;
pub const FRAME: u8 = 10;

pub const LOOKUP_ELEM: i32 = 1;
pub const UPDATE_ELEM: i32 = 2;
pub const CURRENT_PID_TGID: i32 = 14;
pub const CURRENT_CGROUP_ID: i32 = 80;
pub const SKB_ANCESTOR_CGROUP_ID: i32 = 83;
pub const CURRENT_ANCESTOR_CGROUP_ID: i32 = 123;
pub const BOOT_TIME: i32 = 125;
pub const RINGBUF_OUTPUT: i32 = 130;
pub const CURRENT_TASK: i32 = 158;

pub fn insn(code: u8, dst: u8, src: u8, off: i16, imm: i32) -> Insn {
    Insn {
        code,
        regs: dst | (src << 4),
        off,
        imm,
    }
}

pub fn wide(dst: u8, src: u8, value: u64) -> [Insn; 2] {
    [
        insn(LOAD_WIDE, dst, src, 0, value as u32 as i32),
        insn(0, 0, 0, 0, (value >> 32) as u32 as i32),
    ]
}

pub fn map_address(dst: u8, map: i32) -> [Insn; 2] {
    wide(dst, PSEUDO_MAP_FD, u64::from(map as u32))
}

pub fn is_jump(code: u8) -> bool {
    code & 0x07 == 0x05 && code != CALL && code != EXIT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wide_value_is_split_into_its_two_halves() {
        let [low, high] = wide(3, 0, 0x1_0000_0002);
        assert_eq!((low.code, low.regs, low.imm), (LOAD_WIDE, 3, 2));
        assert_eq!((high.code, high.imm), (0, 1));
    }

    #[test]
    fn a_call_and_an_exit_are_no_jumps() {
        assert!(is_jump(JUMP_IF_EQUAL) && is_jump(JUMP) && is_jump(JUMP_IF_REGISTERS_DIFFER));
        assert!(!is_jump(CALL) && !is_jump(EXIT) && !is_jump(MOVE_VALUE));
    }
}
