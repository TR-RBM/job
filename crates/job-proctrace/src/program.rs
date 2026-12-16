use job_bpf::code::{
    ADD_ATOMIC_DOUBLE, ADD_VALUE, AND_VALUE, BOOT_TIME, CALL, CURRENT_ANCESTOR_CGROUP_ID,
    CURRENT_CGROUP_ID, CURRENT_PID_TGID, CURRENT_TASK, EXIT, FRAME, Insn, JUMP, JUMP_IF_EQUAL,
    JUMP_IF_NOT_EQUAL, JUMP_IF_REGISTERS_DIFFER, JUMP_IF_REGISTERS_EQUAL, LOAD_BYTE, LOAD_DOUBLE,
    LOAD_WORD, LOOKUP_ELEM, MOVE_REGISTER, MOVE_VALUE, RINGBUF_OUTPUT, SHIFT_LEFT, SHIFT_RIGHT,
    STORE_BYTE, STORE_DOUBLE, STORE_WORD, insn, map_address, wide,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    NewTask,
    Exec,
    Exit,
}

pub const EVENTS: [Event; 3] = [Event::NewTask, Event::Exec, Event::Exit];

impl Event {
    pub fn tracepoint(self) -> &'static str {
        match self {
            Self::NewTask => "task_newtask",
            Self::Exec => "sched_process_exec",
            Self::Exit => "sched_process_exit",
        }
    }

    pub fn number(self) -> u32 {
        match self {
            Self::NewTask => 1,
            Self::Exec => 2,
            Self::Exit => 3,
        }
    }
}

pub const REPORT_SIZE: usize = 64;
pub const AT: usize = 0;
pub const CGROUP: usize = 8;
pub const KIND: usize = 16;
pub const PID: usize = 20;
pub const OTHER: usize = 24;
pub const NAME: usize = 32;
pub const NAME_SIZE: usize = 16;
pub const START: usize = 48;
pub const STARTER_START: usize = 56;
pub const SENT: usize = 0;
pub const LOST: usize = 1;
pub const RING_BYTES: usize = 2;

pub struct Fields {
    pub tgid: i16,
    pub exit_code: i16,
    pub comm: i16,
    pub start: i16,
    pub group_leader: i16,
    pub exit_says_group_dead: bool,
}

pub struct Place {
    pub ring: i32,
    pub counts: i32,
    pub jobs_level: u32,
    pub jobs_id: u64,
    pub tree_id: u64,
}

const CLONE_THREAD: i32 = 0x10000;
const SECOND_ARGUMENT: i16 = 8;
const REPORT: i16 = -(REPORT_SIZE as i16);
const KEY: i16 = REPORT - 8;
const CONTEXT: u8 = 6;
const TASK: u8 = 7;
const LEADER: u8 = 8;
const OUTCOME: u8 = 9;

fn at(field: usize) -> i16 {
    REPORT + field as i16
}

fn ancestor(level: u32) -> [Insn; 2] {
    [
        insn(MOVE_VALUE, 1, 0, 0, level as i32),
        insn(CALL, 0, 0, 0, CURRENT_ANCESTOR_CGROUP_ID),
    ]
}

pub fn build(place: &Place, fields: &Fields, event: Event) -> Vec<Insn> {
    let mut program = vec![insn(MOVE_REGISTER, CONTEXT, 1, 0, 0)];
    let mut to_end = Vec::new();
    match event {
        Event::NewTask => {
            program.extend([
                insn(LOAD_DOUBLE, 1, CONTEXT, SECOND_ARGUMENT, 0),
                insn(AND_VALUE, 1, 0, 0, CLONE_THREAD),
            ]);
            to_end.push(program.len());
            program.push(insn(JUMP_IF_NOT_EQUAL, 1, 0, 0, 0));
        }
        Event::Exec => {}
        Event::Exit if fields.exit_says_group_dead => {
            program.push(insn(LOAD_DOUBLE, 1, CONTEXT, SECOND_ARGUMENT, 0));
            to_end.push(program.len());
            program.push(insn(JUMP_IF_EQUAL, 1, 0, 0, 0));
        }
        Event::Exit => {
            program.extend([
                insn(CALL, 0, 0, 0, CURRENT_PID_TGID),
                insn(MOVE_REGISTER, 1, 0, 0, 0),
                insn(SHIFT_RIGHT, 1, 0, 0, 32),
                insn(SHIFT_LEFT, 0, 0, 0, 32),
                insn(SHIFT_RIGHT, 0, 0, 0, 32),
            ]);
            to_end.push(program.len());
            program.push(insn(JUMP_IF_REGISTERS_DIFFER, 0, 1, 0, 0));
        }
    }
    program.extend([
        insn(LOAD_DOUBLE, TASK, CONTEXT, 0, 0),
        insn(LOAD_DOUBLE, LEADER, TASK, fields.group_leader, 0),
    ]);
    program.extend(ancestor(place.jobs_level));
    program.extend(wide(1, 0, place.jobs_id));
    if event == Event::NewTask {
        let to_job = program.len();
        program.push(insn(JUMP_IF_REGISTERS_EQUAL, 0, 1, 0, 0));
        program.extend(ancestor(place.jobs_level.saturating_sub(1)));
        program.extend(wide(1, 0, place.tree_id));
        to_end.push(program.len());
        program.push(insn(JUMP_IF_REGISTERS_DIFFER, 0, 1, 0, 0));
        program.push(insn(MOVE_VALUE, 0, 0, 0, 0));
        let to_report = program.len();
        program.push(insn(JUMP, 0, 0, 0, 0));
        program[to_job].off = (program.len() - to_job - 1) as i16;
        program.push(insn(CALL, 0, 0, 0, CURRENT_CGROUP_ID));
        to_end.push(program.len());
        program.push(insn(JUMP_IF_EQUAL, 0, 0, 0, 0));
        program[to_report].off = (program.len() - to_report - 1) as i16;
    } else {
        to_end.push(program.len());
        program.push(insn(JUMP_IF_REGISTERS_DIFFER, 0, 1, 0, 0));
        program.push(insn(CALL, 0, 0, 0, CURRENT_CGROUP_ID));
        to_end.push(program.len());
        program.push(insn(JUMP_IF_EQUAL, 0, 0, 0, 0));
    }
    program.push(insn(MOVE_VALUE, 1, 0, 0, 0));
    for slot in 0..=(REPORT_SIZE as i16 / 8) {
        program.push(insn(STORE_DOUBLE, FRAME, 1, KEY + 8 * slot, 0));
    }
    program.extend([
        insn(STORE_DOUBLE, FRAME, 0, at(CGROUP), 0),
        insn(CALL, 0, 0, 0, BOOT_TIME),
        insn(STORE_DOUBLE, FRAME, 0, at(AT), 0),
        insn(MOVE_VALUE, 1, 0, 0, event.number() as i32),
        insn(STORE_WORD, FRAME, 1, at(KIND), 0),
        insn(LOAD_WORD, 1, TASK, fields.tgid, 0),
        insn(STORE_WORD, FRAME, 1, at(PID), 0),
        insn(LOAD_DOUBLE, 1, LEADER, fields.start, 0),
        insn(STORE_DOUBLE, FRAME, 1, at(START), 0),
    ]);
    match event {
        Event::NewTask => program.extend([
            insn(CALL, 0, 0, 0, CURRENT_PID_TGID),
            insn(SHIFT_RIGHT, 0, 0, 0, 32),
            insn(STORE_WORD, FRAME, 0, at(OTHER), 0),
            insn(CALL, 0, 0, 0, CURRENT_TASK),
            insn(LOAD_DOUBLE, 0, 0, fields.group_leader, 0),
            insn(LOAD_DOUBLE, 1, 0, fields.start, 0),
            insn(STORE_DOUBLE, FRAME, 1, at(STARTER_START), 0),
        ]),
        Event::Exec => {}
        Event::Exit => program.extend([
            insn(LOAD_WORD, 1, TASK, fields.exit_code, 0),
            insn(STORE_WORD, FRAME, 1, at(OTHER), 0),
        ]),
    }
    for byte in 0..NAME_SIZE as i16 {
        program.extend([
            insn(LOAD_BYTE, 1, LEADER, fields.comm + byte, 0),
            insn(STORE_BYTE, FRAME, 1, at(NAME) + byte, 0),
        ]);
    }
    program.extend(map_address(1, place.ring));
    program.extend([
        insn(MOVE_REGISTER, 2, FRAME, 0, 0),
        insn(ADD_VALUE, 2, 0, 0, i32::from(REPORT)),
        insn(MOVE_VALUE, 3, 0, 0, REPORT_SIZE as i32),
        insn(MOVE_VALUE, 4, 0, 0, 0),
        insn(CALL, 0, 0, 0, RINGBUF_OUTPUT),
        insn(MOVE_REGISTER, OUTCOME, 0, 0, 0),
    ]);
    program.extend(map_address(1, place.counts));
    program.extend([
        insn(MOVE_REGISTER, 2, FRAME, 0, 0),
        insn(ADD_VALUE, 2, 0, 0, i32::from(KEY)),
        insn(CALL, 0, 0, 0, LOOKUP_ELEM),
    ]);
    to_end.push(program.len());
    program.push(insn(JUMP_IF_EQUAL, 0, 0, 0, 0));
    program.extend([
        insn(JUMP_IF_EQUAL, OUTCOME, 0, 1, 0),
        insn(ADD_VALUE, 0, 0, 0, 8 * LOST as i32),
        insn(MOVE_VALUE, 1, 0, 0, 1),
        insn(ADD_ATOMIC_DOUBLE, 0, 1, 0, 0),
    ]);
    let end = program.len();
    program.extend([insn(MOVE_VALUE, 0, 0, 0, 0), insn(EXIT, 0, 0, 0, 0)]);
    for from in to_end {
        program[from].off = (end - from - 1) as i16;
    }
    program
}

#[cfg(test)]
mod tests {
    use super::*;
    use job_bpf::code::{LOAD_WIDE, is_jump};

    const FIELDS: Fields = Fields {
        tgid: 100,
        exit_code: 200,
        comm: 300,
        start: 400,
        group_leader: 500,
        exit_says_group_dead: true,
    };
    const PLACE: Place = Place {
        ring: 5,
        counts: 6,
        jobs_level: 2,
        jobs_id: 0x1_0000_0002,
        tree_id: 0x3_0000_0004,
    };

    #[test]
    fn every_jump_lands_ahead_and_inside_the_program() {
        for group_dead in [true, false] {
            let fields = Fields {
                exit_says_group_dead: group_dead,
                ..FIELDS
            };
            for event in EVENTS {
                let program = build(&PLACE, &fields, event);
                for (from, found) in program.iter().enumerate() {
                    if is_jump(found.code) {
                        let target = from as i64 + 1 + i64::from(found.off);
                        assert!(target > from as i64 && (target as usize) < program.len());
                    }
                }
                assert_eq!(program[program.len() - 1].code, EXIT);
                assert_eq!(program[program.len() - 2], insn(MOVE_VALUE, 0, 0, 0, 0));
            }
        }
    }

    #[test]
    fn only_a_new_task_is_also_reported_from_the_tree_outside_the_jobs() {
        for event in EVENTS {
            let program = build(&PLACE, &FIELDS, event);
            let names_tree = program
                .windows(2)
                .any(|pair| pair[0].code == LOAD_WIDE && pair[0].imm == 4 && pair[1].imm == 3);
            assert_eq!(names_tree, event == Event::NewTask);
        }
    }

    #[test]
    fn a_report_is_as_long_as_the_stack_the_program_clears() {
        let program = build(&PLACE, &FIELDS, Event::Exec);
        let cleared: Vec<i16> = program
            .iter()
            .filter(|found| found.code == STORE_DOUBLE && found.regs == (FRAME | (1 << 4)))
            .map(|found| found.off)
            .filter(|off| *off >= KEY)
            .collect();
        assert!((0..=(REPORT_SIZE as i16 / 8)).all(|slot| cleared.contains(&(KEY + 8 * slot))));
        assert!(program.contains(&insn(MOVE_VALUE, 3, 0, 0, REPORT_SIZE as i32)));
    }
}
