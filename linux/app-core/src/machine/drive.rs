//! One of the host's drives as a machine has it.

use serde::{Deserialize, Serialize};

/// One of the host's drives given to a machine: the whole drive, or some of its partitions as a disk
/// made around them (see [`crate::host_drives::partitions`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Drive {
    /// Its name under `/dev/disk/by-id`, as `sdb` and its like change from one boot to the next.
    pub id: String,
    /// The partitions given, by the GUID each has in the drive's GPT, as under
    /// `/dev/disk/by-partuuid`. None for the whole drive, which leaves it out of the file, so an
    /// older build still reads a machine with a whole drive.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub partitions: Vec<String>,
}

const NOT_A_PARTITION_NAME: &str = "A partition must be one of the names under /dev/disk/by-partuuid.";

impl Drive {
    /// The whole drive.
    pub fn new(id: impl Into<String>) -> Self {
        Self { id: id.into(), partitions: Vec::new() }
    }

    /// Some of its partitions.
    pub fn partitions(id: impl Into<String>, partitions: Vec<String>) -> Self {
        Self { id: id.into(), partitions }
    }

    /// The name is joined to a folder, so it must not lead out of it.
    pub(crate) fn has_valid_id(&self) -> bool {
        is_plain_name(&self.id)
    }

    /// Whether this and `other` would both have some of the same blocks: the same drive, and either
    /// is the whole drive or a partition is in both.
    pub fn overlaps(&self, other: &Drive) -> bool {
        let whole = self.partitions.is_empty() || other.partitions.is_empty();
        self.id == other.id && (whole || self.partitions.iter().any(|part| other.partitions.contains(part)))
    }

    /// What to call it: the drive's name, and which partitions if not all of it.
    pub fn title(&self) -> String {
        if self.partitions.is_empty() {
            return self.id.clone();
        }
        format!("{} (partitions {})", self.id, self.partitions.join(", "))
    }

    pub(super) fn partition_problems(&self) -> Vec<String> {
        let mut found = Vec::new();
        for (at, part) in self.partitions.iter().enumerate() {
            if !is_plain_name(part) {
                found.push(NOT_A_PARTITION_NAME.to_owned());
            } else if self.partitions[..at].contains(part) {
                found.push(format!("The partition {part} of {} is given twice.", self.id));
            }
        }
        found
    }
}

/// What is wrong with `id` as the name of a drive of this PC, if anything.
pub(super) fn drive_name_problem(id: &str) -> Option<String> {
    (!is_plain_name(id)).then(|| "A drive must be one of the names under /dev/disk/by-id.".to_owned())
}

/// A name that can be joined to a folder without leading out of it.
fn is_plain_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains('/')
}
