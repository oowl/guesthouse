//! A filter as the kernel's classic BPF. Each rule is a short block that jumps to the next block when
//! its call doesn't match, so no jump is ever longer than one block.

use super::{Action, Condition, Filter, Rule};
use libc::sock_filter;
use std::io;

const AUDIT_ARCH_X86_64: u32 = 0xC000_003E;
const AUDIT_ARCH_AARCH64: u32 = 0xC000_00B7;
/// Calls with this bit set are x32's on x86-64, which have numbers of their own.
const X32_CALL_BIT: u32 = 0x4000_0000;
const NUMBER_AT: u32 = 0;
const ARCH_AT: u32 = 4;
const ARGUMENTS_AT: u32 = 16;
const ARGUMENT_SIZE: u32 = 8;
const MAX_ARGUMENTS: u8 = 6;
const MOST_INSTRUCTIONS: usize = 4096;

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("guesthouse-jail seccomp BPF only supports Linux x86_64 and aarch64");

/// Target Linux architecture for compiled seccomp-BPF bytecode.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // Only `TargetArch::CURRENT` is constructed outside unit tests.
pub enum TargetArch {
    X86_64,
    Aarch64,
}

impl TargetArch {
    /// The target architecture this binary is being built for.
    #[cfg(target_arch = "x86_64")]
    pub const CURRENT: Self = Self::X86_64;

    /// The target architecture this binary is being built for.
    #[cfg(target_arch = "aarch64")]
    pub const CURRENT: Self = Self::Aarch64;

    pub const fn audit_arch(self) -> u32 {
        match self {
            Self::X86_64 => AUDIT_ARCH_X86_64,
            Self::Aarch64 => AUDIT_ARCH_AARCH64,
        }
    }
}

const LOAD_WORD: u16 = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
const JUMP_EQUAL: u16 = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
const JUMP_ANY_BIT: u16 = (libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K) as u16;
const AND: u16 = (libc::BPF_ALU | libc::BPF_AND | libc::BPF_K) as u16;
const RETURN: u16 = (libc::BPF_RET | libc::BPF_K) as u16;

const RETURN_KILL_PROCESS: u32 = 0x8000_0000;
const RETURN_TRAP: u32 = 0x0003_0000;
const RETURN_ERRNO: u32 = 0x0005_0000;
const RETURN_ALLOW: u32 = 0x7fff_0000;
const ERRNO_MASK: u32 = 0xffff;

fn statement(code: u16, k: u32) -> sock_filter {
    sock_filter { code, jt: 0, jf: 0, k }
}

fn jump(code: u16, k: u32, if_true: u8, if_false: u8) -> sock_filter {
    sock_filter { code, jt: if_true, jf: if_false, k }
}

fn verdict(action: Action) -> sock_filter {
    let k = match action {
        Action::Allow => RETURN_ALLOW,
        Action::Fail(errno) => RETURN_ERRNO | (errno as u32 & ERRNO_MASK),
        Action::Trap => RETURN_TRAP,
        Action::Kill => RETURN_KILL_PROCESS,
        Action::Ask => libc::SECCOMP_RET_USER_NOTIF,
    };
    statement(RETURN, k)
}

/// The low word of an argument, which comes first on a little-endian machine.
fn load_argument(index: u8) -> io::Result<sock_filter> {
    if index >= MAX_ARGUMENTS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("seccomp argument index {index} out of range (must be < {MAX_ARGUMENTS})"),
        ));
    }
    Ok(statement(LOAD_WORD, ARGUMENTS_AT + u32::from(index) * ARGUMENT_SIZE))
}

/// Its high word.
fn load_upper(index: u8) -> io::Result<sock_filter> {
    load_argument(index).map(|low| sock_filter { k: low.k + ARGUMENT_SIZE / 2, ..low })
}

/// One argument's test, ending in a jump whose two ways are filled in by [`test`], and whether a
/// jump taken means the test failed.
fn one_test(condition: Condition) -> io::Result<(Vec<sock_filter>, bool)> {
    let end = |code, k| jump(code, k, 0, 0);
    let pair = match condition {
        Condition::Equals(index, value) => (vec![load_argument(index)?, end(JUMP_EQUAL, value)], false),
        Condition::UpperEquals(index, value) => (vec![load_upper(index)?, end(JUMP_EQUAL, value)], false),
        Condition::HasAll(index, bits) => {
            (vec![load_argument(index)?, statement(AND, bits), end(JUMP_EQUAL, bits)], false)
        }
        Condition::Masked(index, mask, value) => {
            (vec![load_argument(index)?, statement(AND, mask), end(JUMP_EQUAL, value)], false)
        }
        Condition::HasAny(index, bits) => (vec![load_argument(index)?, end(JUMP_ANY_BIT, bits)], false),
        Condition::HasNone(index, bits) => (vec![load_argument(index)?, end(JUMP_ANY_BIT, bits)], true),
        Condition::All(_) => unreachable!("flattened first"),
    };
    Ok(pair)
}

fn flattened(condition: Condition, into: &mut Vec<Condition>) {
    match condition {
        Condition::All(each) => each.iter().for_each(|condition| flattened(*condition, into)),
        one => into.push(one),
    }
}

/// The tests, ending right before the verdict, which they fall through to when every one passes. A
/// test that fails jumps one past the verdict.
fn test(condition: Condition) -> io::Result<Vec<sock_filter>> {
    let mut conditions = Vec::new();
    flattened(condition, &mut conditions);
    let tests: Vec<(Vec<sock_filter>, bool)> =
        conditions.into_iter().map(one_test).collect::<io::Result<_>>()?;
    let mut after = tests.iter().map(|(test, _)| test.len()).sum::<usize>();
    let mut program = Vec::new();
    for (mut test, failed_if_taken) in tests {
        after -= test.len();
        let fail = after.checked_add(1).and_then(|n| u8::try_from(n).ok()).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "seccomp condition jump offset exceeds BPF u8 limit")
        })?;
        let pass = 0;
        let last = test.last_mut().expect("every test ends in a jump");
        (last.jt, last.jf) = if failed_if_taken { (fail, pass) } else { (pass, fail) };
        program.extend(test);
    }
    Ok(program)
}

/// One rule's block. It starts and ends with the call's number in the accumulator.
fn block(rule: &Rule) -> io::Result<Vec<sock_filter>> {
    let call = u32::try_from(rule.call).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("seccomp syscall number {} out of u32 range", rule.call),
        )
    })?;
    let Some(condition) = rule.when else {
        return Ok(vec![jump(JUMP_EQUAL, call, 0, 1), verdict(rule.action)]);
    };
    let mut body = test(condition)?;
    body.push(verdict(rule.action));
    body.push(statement(LOAD_WORD, NUMBER_AT));
    let skip = u8::try_from(body.len()).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "seccomp rule block exceeds BPF u8 jump limit")
    })?;
    let mut block = vec![jump(JUMP_EQUAL, call, 0, skip)];
    block.extend(body);
    Ok(block)
}

/// Compiles `filter` into classic BPF bytecode for `arch`.
pub fn compile_for_arch(filter: &Filter, arch: TargetArch) -> io::Result<Vec<sock_filter>> {
    let mut program = vec![
        statement(LOAD_WORD, ARCH_AT),
        jump(JUMP_EQUAL, arch.audit_arch(), 1, 0),
        verdict(Action::Kill),
        statement(LOAD_WORD, NUMBER_AT),
    ];
    // Only x86-64 has the x32 ABI sharing AUDIT_ARCH_X86_64 via bit 30 of `nr`.
    // On AArch64, foreign 32-bit ARM calls carry AUDIT_ARCH_ARM and are already killed above.
    if arch == TargetArch::X86_64 {
        program.push(jump(JUMP_ANY_BIT, X32_CALL_BIT, 0, 1));
        program.push(verdict(Action::Kill));
    }
    for rule in &filter.rules {
        program.extend(block(rule)?);
    }
    program.push(verdict(filter.otherwise));
    if program.len() > MOST_INSTRUCTIONS {
        return Err(io::Error::other("the filter is longer than the kernel takes"));
    }
    Ok(program)
}

pub fn compile(filter: &Filter) -> io::Result<Vec<sock_filter>> {
    compile_for_arch(filter, TargetArch::CURRENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUDIT_ARCH_ARM: u32 = 0x4000_0028;
    const AUDIT_ARCH_I386: u32 = 0x4000_0003;

    /// Runs the program as the kernel would, on one call with explicit `arch`, and gives the
    /// verdict's value.
    fn run_with_arch(program: &[sock_filter], arch: u32, number: u32, arguments: [u64; 6]) -> u32 {
        let mut data = [0u32; 16];
        data[0] = number;
        data[1] = arch;
        for (index, argument) in arguments.iter().enumerate() {
            data[4 + 2 * index] = *argument as u32;
            data[5 + 2 * index] = (*argument >> 32) as u32;
        }
        let (mut at, mut accumulator) = (0, 0u32);
        loop {
            let instruction = program[at];
            at += 1;
            match instruction.code {
                LOAD_WORD => accumulator = data[instruction.k as usize / 4],
                AND => accumulator &= instruction.k,
                RETURN => return instruction.k,
                JUMP_EQUAL | JUMP_ANY_BIT => {
                    let taken = if instruction.code == JUMP_EQUAL {
                        accumulator == instruction.k
                    } else {
                        accumulator & instruction.k != 0
                    };
                    at += usize::from(if taken { instruction.jt } else { instruction.jf });
                }
                other => panic!("no such instruction {other:#x}"),
            }
        }
    }

    fn run(program: &[sock_filter], number: u32, arguments: [u64; 6]) -> u32 {
        run_with_arch(program, TargetArch::CURRENT.audit_arch(), number, arguments)
    }

    fn filter() -> Filter {
        Filter {
            rules: vec![
                Rule::always(libc::SYS_read, Action::Allow),
                Rule::when(libc::SYS_clone, Condition::HasAll(0, libc::CLONE_THREAD as u32), Action::Allow),
                Rule::when(
                    libc::SYS_ioctl,
                    Condition::Equals(1, libc::TIOCSTI as u32),
                    Action::Fail(libc::EPERM),
                ),
                Rule::when(
                    libc::SYS_unshare,
                    Condition::HasNone(0, libc::CLONE_NEWUSER as u32),
                    Action::Allow,
                ),
                Rule::when(libc::SYS_socket, Condition::HasAny(0, 0), Action::Allow),
                Rule::always(libc::SYS_ioctl, Action::Allow),
            ],
            otherwise: Action::Trap,
        }
    }

    #[test]
    fn each_rule_decides_its_own_call() {
        let program = compile(&filter()).unwrap();
        let call = |number: libc::c_long, first: u64, second: u64| {
            run(&program, number as u32, [first, second, 0, 0, 0, 0])
        };
        assert_eq!(call(libc::SYS_read, 0, 0), RETURN_ALLOW);
        assert_eq!(call(libc::SYS_write, 0, 0), RETURN_TRAP);
        assert_eq!(call(libc::SYS_clone, libc::CLONE_THREAD as u64 | libc::CLONE_VM as u64, 0), RETURN_ALLOW);
        assert_eq!(call(libc::SYS_clone, libc::SIGCHLD as u64, 0), RETURN_TRAP, "a fork is no thread");
        assert_eq!(call(libc::SYS_ioctl, 3, libc::TIOCSTI), RETURN_ERRNO | libc::EPERM as u32);
        assert_eq!(call(libc::SYS_ioctl, 3, 0x5401), RETURN_ALLOW, "the next rule for the call still counts");
        assert_eq!(call(libc::SYS_unshare, libc::CLONE_NEWNS as u64, 0), RETURN_ALLOW);
        assert_eq!(call(libc::SYS_unshare, (libc::CLONE_NEWUSER | libc::CLONE_NEWNS) as u64, 0), RETURN_TRAP);
        assert_eq!(call(libc::SYS_socket, 2, 0), RETURN_TRAP, "no bit in an empty mask");
    }

    const STREAM_TCP: &[Condition] = &[
        Condition::Equals(0, libc::AF_INET as u32),
        Condition::Masked(1, 0xf, libc::SOCK_STREAM as u32),
        Condition::HasNone(2, !0x3f),
    ];

    #[test]
    fn a_rule_with_every_test_holds_only_when_all_of_them_do() {
        let filter = Filter {
            rules: vec![
                Rule::when(libc::SYS_socket, Condition::All(STREAM_TCP), Action::Allow),
                Rule::always(libc::SYS_socket, Action::Fail(libc::EACCES)),
            ],
            otherwise: Action::Allow,
        };
        let program = compile(&filter).unwrap();
        let socket = |family: i32, kind: i32, protocol: i32| {
            run(&program, libc::SYS_socket as u32, [family as u64, kind as u64, protocol as u64, 0, 0, 0])
        };
        let refused = RETURN_ERRNO | libc::EACCES as u32;
        assert_eq!(socket(libc::AF_INET, libc::SOCK_STREAM, 0), RETURN_ALLOW);
        assert_eq!(socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 6), RETURN_ALLOW, "flags");
        assert_eq!(socket(libc::AF_INET6, libc::SOCK_STREAM, 0), refused, "the first test");
        assert_eq!(socket(libc::AF_INET, libc::SOCK_RAW, 0), refused, "the second");
        assert_eq!(socket(libc::AF_INET, libc::SOCK_STREAM, libc::IPPROTO_SCTP), refused, "the last");
        assert_eq!(run(&program, libc::SYS_read as u32, [0; 6]), RETURN_ALLOW, "other calls go on");
    }

    #[test]
    fn a_pointer_is_null_only_if_both_its_words_are() {
        const NULL: &[Condition] = &[Condition::Equals(1, 0), Condition::UpperEquals(1, 0)];
        let filter = Filter {
            rules: vec![Rule::when(libc::SYS_utimensat, Condition::All(NULL), Action::Allow)],
            otherwise: Action::Fail(libc::EPERM),
        };
        let program = compile(&filter).unwrap();
        let call = |path: u64| run(&program, libc::SYS_utimensat as u32, [3, path, 0, 0, 0, 0]);
        assert_eq!(call(0), RETURN_ALLOW);
        for path in [1, 0x7f00_0000_0000, 0x7f00_0000_1000] {
            assert_eq!(call(path), RETURN_ERRNO | libc::EPERM as u32, "{path:#x}");
        }
    }

    #[test]
    fn x86_64_kills_foreign_architectures_and_x32() {
        let program = compile_for_arch(&filter(), TargetArch::X86_64).unwrap();
        assert_eq!(run_with_arch(&program, AUDIT_ARCH_X86_64, libc::SYS_read as u32, [0; 6]), RETURN_ALLOW);
        assert_eq!(
            run_with_arch(&program, AUDIT_ARCH_X86_64, libc::SYS_read as u32 | X32_CALL_BIT, [0; 6]),
            RETURN_KILL_PROCESS
        );
        assert_eq!(
            run_with_arch(&program, AUDIT_ARCH_AARCH64, libc::SYS_read as u32, [0; 6]),
            RETURN_KILL_PROCESS
        );
        assert_eq!(
            run_with_arch(&program, AUDIT_ARCH_I386, libc::SYS_read as u32, [0; 6]),
            RETURN_KILL_PROCESS
        );
        assert_eq!(
            run_with_arch(&program, AUDIT_ARCH_ARM, libc::SYS_read as u32, [0; 6]),
            RETURN_KILL_PROCESS
        );
    }

    #[test]
    fn aarch64_allows_native_and_kills_foreign_architectures_without_x32_check() {
        const AARCH64_READ: libc::c_long = 63;
        const AARCH64_WRITE: libc::c_long = 64;
        const AARCH64_IOCTL: libc::c_long = 29;
        const SYNTHETIC_HIGH_BIT_CALL: libc::c_long = (AARCH64_READ as u32 | X32_CALL_BIT) as libc::c_long;

        let arm_filter = Filter {
            rules: vec![
                Rule::always(AARCH64_READ, Action::Allow),
                Rule::when(AARCH64_IOCTL, Condition::Masked(1, 0x0000_FF00, 0x0000_AE00), Action::Allow),
                Rule::always(SYNTHETIC_HIGH_BIT_CALL, Action::Allow),
            ],
            otherwise: Action::Fail(libc::EPERM),
        };
        let program = compile_for_arch(&arm_filter, TargetArch::Aarch64).unwrap();

        // Native AArch64 matching calls succeed; unmatched calls hit `otherwise`.
        assert_eq!(run_with_arch(&program, AUDIT_ARCH_AARCH64, AARCH64_READ as u32, [0; 6]), RETURN_ALLOW);
        assert_eq!(
            run_with_arch(&program, AUDIT_ARCH_AARCH64, AARCH64_IOCTL as u32, [5, 0x0000_AE80, 0, 0, 0, 0]),
            RETURN_ALLOW
        );
        assert_eq!(
            run_with_arch(&program, AUDIT_ARCH_AARCH64, AARCH64_IOCTL as u32, [5, 0x0000_5412, 0, 0, 0, 0]),
            RETURN_ERRNO | libc::EPERM as u32
        );
        assert_eq!(
            run_with_arch(&program, AUDIT_ARCH_AARCH64, AARCH64_WRITE as u32, [0; 6]),
            RETURN_ERRNO | libc::EPERM as u32
        );
        // No x32 kill-bit instruction is emitted for AArch64.
        assert_eq!(
            run_with_arch(&program, AUDIT_ARCH_AARCH64, SYNTHETIC_HIGH_BIT_CALL as u32, [0; 6]),
            RETURN_ALLOW
        );
        // Foreign architectures (x86_64 and 32-bit ARM EABI) are killed immediately.
        assert_eq!(
            run_with_arch(&program, AUDIT_ARCH_X86_64, AARCH64_READ as u32, [0; 6]),
            RETURN_KILL_PROCESS
        );
        assert_eq!(run_with_arch(&program, AUDIT_ARCH_ARM, AARCH64_READ as u32, [0; 6]), RETURN_KILL_PROCESS);

        // Verify prologue instruction counts: 4 for AArch64 (no x32 check) vs 6 for x86_64.
        let empty = Filter { rules: Vec::new(), otherwise: Action::Allow };
        assert_eq!(compile_for_arch(&empty, TargetArch::Aarch64).unwrap().len(), 5);
        assert_eq!(compile_for_arch(&empty, TargetArch::X86_64).unwrap().len(), 7);
    }

    #[test]
    fn rejects_invalid_argument_index_negative_syscall_and_oversized_jump() {
        for bad_condition in [
            Condition::Equals(6, 0),
            Condition::HasAll(7, 1),
            Condition::Masked(255, 0xff, 0),
            Condition::HasAny(6, 1),
            Condition::HasNone(6, 1),
        ] {
            let bad = Filter {
                rules: vec![Rule::when(libc::SYS_read, bad_condition, Action::Allow)],
                otherwise: Action::Fail(libc::EPERM),
            };
            for arch in [TargetArch::X86_64, TargetArch::Aarch64] {
                let err = compile_for_arch(&bad, arch).unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            }
        }

        let negative_call =
            Filter { rules: vec![Rule::always(-1, Action::Allow)], otherwise: Action::Fail(libc::EPERM) };
        let err = compile_for_arch(&negative_call, TargetArch::CURRENT).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        // 128 Conditions * 2 instructions each + 2 (verdict + reload) = 258 > u8::MAX (255).
        const TOO_MANY_CONDITIONS: &[Condition] = &[Condition::Equals(0, 1); 128];
        let oversized = Filter {
            rules: vec![Rule::when(libc::SYS_read, Condition::All(TOO_MANY_CONDITIONS), Action::Allow)],
            otherwise: Action::Fail(libc::EPERM),
        };
        let err = compile_for_arch(&oversized, TargetArch::CURRENT).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn all_production_filters_compile_for_x86_64_and_aarch64() {
        use crate::filters;

        let production_filters = [
            ("vmm_strict", filters::vmm_strict()),
            ("vmm_strict_with_drives", filters::vmm_strict_with_drives()),
            ("kosm_fs_supervisor(false)", filters::kosm_fs_supervisor(false)),
            ("kosm_fs_supervisor(true)", filters::kosm_fs_supervisor(true)),
            ("kosm_net_helper", filters::kosm_net_helper()),
            ("kosm_net_helper_with_guestfwd", filters::kosm_net_helper_with_guestfwd()),
            ("kosm_net_helper_only_through(false,true)", filters::kosm_net_helper_only_through(false, true)),
            ("kosm_net_helper_bridged", filters::kosm_net_helper_bridged()),
            ("kosm_audio_helper", filters::kosm_audio_helper()),
            ("kosm_usb_helper", filters::kosm_usb_helper()),
            ("kosm_swtpm", filters::kosm_swtpm()),
            ("nvfwd_worker(false)", filters::nvfwd_worker(false)),
            ("nvfwd_worker(true)", filters::nvfwd_worker(true)),
            ("nvfwd_sensord", filters::nvfwd_sensord()),
            ("virgl_worker(false)", filters::virgl_worker(false)),
            ("virgl_worker(true)", filters::virgl_worker(true)),
            ("virgl_worker_software", filters::virgl_worker_software()),
            ("daemon", filters::daemon(1)),
            ("qemu(false,false,false)", filters::qemu(false, false, false)),
            ("qemu(true,true,true)", filters::qemu(true, true, true)),
            ("tpm", filters::tpm()),
            ("share_server(false)", filters::share_server(false)),
            ("share_server(true)", filters::share_server(true)),
        ];

        for (name, filter) in &production_filters {
            for (arch, foreign_arch) in
                [(TargetArch::X86_64, AUDIT_ARCH_AARCH64), (TargetArch::Aarch64, AUDIT_ARCH_X86_64)]
            {
                let program = compile_for_arch(filter, arch)
                    .unwrap_or_else(|err| panic!("{name} failed to compile for {arch:?}: {err}"));
                assert!(!program.is_empty(), "{name} ({arch:?}) produced empty BPF program");
                assert!(
                    program.len() <= MOST_INSTRUCTIONS,
                    "{name} ({arch:?}) exceeded {MOST_INSTRUCTIONS} instructions: {}",
                    program.len()
                );
                assert_eq!(
                    run_with_arch(&program, foreign_arch, 0, [0; 6]),
                    RETURN_KILL_PROCESS,
                    "{name} ({arch:?}) must kill foreign arch {foreign_arch:#x}"
                );
            }
        }
    }
}
