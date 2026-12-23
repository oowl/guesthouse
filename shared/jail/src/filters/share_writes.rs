// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What `guesthouse-fsd` may do to a file besides writing to it, in a share the guest may write to.
//! Landlock doesn't confine any of it, so every call here is one on a file it has open, which it only
//! has from inside the share.

use super::all;
use crate::seccomp::{Action, Condition, Rule};
use libc::{SYS_fremovexattr, SYS_fsetxattr, SYS_utimensat, c_long};

const ATTRIBUTES: &[c_long] = &[SYS_fsetxattr, SYS_fremovexattr];

/// `futimens`, which is `utimensat` without a path. With one it would reach every file of the user.
const NO_PATH: &[Condition] = &[Condition::Equals(1, 0), Condition::UpperEquals(1, 0)];

pub(super) const TIMES: Rule = Rule::when(SYS_utimensat, Condition::All(NO_PATH), Action::Allow);

pub(super) fn rules() -> impl Iterator<Item = Rule> {
    all(ATTRIBUTES, Action::Allow).chain([TIMES])
}

#[cfg(test)]
mod tests {
    use super::super::kosm_fs_supervisor;
    use super::*;

    #[test]
    fn only_a_writable_share_s_open_files_get_other_times() {
        let times = |writable| {
            let rules = kosm_fs_supervisor(writable).rules;
            rules.into_iter().filter(|rule| rule.call == SYS_utimensat).collect::<Vec<_>>()
        };
        assert_eq!(times(true), [Rule::when(SYS_utimensat, Condition::All(NO_PATH), Action::Allow)]);
        assert_eq!(times(false), []);
    }
}
