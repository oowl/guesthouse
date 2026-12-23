//! Shared CUPS printers for a Windows VM: which local queues may be offered, what the guest's printer
//! script may be given and what it may answer. Nothing here changes a machine. The checks have no OS
//! calls; only [`find`] asks this PC's CUPS and DNS-SD.
use std::collections::BTreeSet;
use std::process::Command;

/// The socket of this PC's own CUPS scheduler. A queue is local only if this scheduler has it.
const CUPS_SOCKET: &str = "/run/cups/cups.sock";
/// How long `lpstat` may run before `timeout` ends it, so a hung cupsd can't hold the panel.
const LPSTAT_SECONDS: &str = "5";
/// How long `ippfind` looks for advertisements, in seconds.
const IPPFIND_SECONDS: &str = "2";
/// The port CUPS serves IPPS on, the only one a queue address may name.
const IPPS_PORT_SUFFIX: &str = ":631";
/// The prefix and the path a queue address has, and the longest queue name CUPS keeps.
const SCHEME: &str = "ipps://";
const QUEUE_PATH: &str = "/printers/";
const QUEUE_NAME_MAX: usize = 127;
const HOST_MAX: usize = 253;
const LABEL_MAX: usize = 63;
/// A receipt is 128 bits in lower case hex.
pub const RECEIPT_LEN: usize = 32;
/// The width the guest agent wraps an answer at: its `Out-String -Width`, in
/// `guest/windows/app/src/agent.rs`. A test below keeps the two the same.
pub const AGENT_ANSWER_WIDTH: usize = 220;
/// Seconds the guest gets to list its queues, and to add or remove one.
pub const LIST_SECONDS: u64 = 15;
pub const CHANGE_SECONDS: u64 = 35;

const SCRIPT: &str = include_str!("../data/printers.ps1");

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub uri: String,
    pub receipt: String,
}

fn label(part: &str) -> bool {
    (1..=LABEL_MAX).contains(&part.len())
        && !part.starts_with('-')
        && !part.ends_with('-')
        && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// A list row in the guest's answer: the receipt, a space, the address. It has to stay under the
/// width the agent wraps at, or one long address would spoil the whole list.
fn row_fits(uri: &str) -> bool {
    RECEIPT_LEN + 1 + uri.len() < AGENT_ANSWER_WIDTH
}

/// Only a DNS name and one literal CUPS queue. No credentials, query, script, path escape or IP.
pub fn queue(uri: &str) -> Option<&str> {
    let (server, name) = uri.strip_prefix(SCHEME)?.split_once(QUEUE_PATH)?;
    let host = server.strip_suffix(IPPS_PORT_SUFFIX).unwrap_or(server);
    let host = host.strip_suffix('.').unwrap_or(host);
    if !row_fits(uri)
        || host.len() > HOST_MAX
        || !host.contains('.')
        || !host.split('.').all(label)
        || !host.rsplit('.').next()?.bytes().any(|c| c.is_ascii_alphabetic())
        || host.to_ascii_lowercase().ends_with(".localhost")
        || !(1..=QUEUE_NAME_MAX).contains(&name.len())
        || !name.as_bytes()[0].is_ascii_alphanumeric()
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return None;
    }
    Some(name)
}

/// The advertised addresses that are also destinations of this PC's own CUPS.
pub fn selected(services: &str, destinations: &str) -> Vec<String> {
    let names: BTreeSet<_> = destinations
        .lines()
        .filter_map(|l| l.strip_prefix("device for ")?.split_once(':').map(|(name, _)| name))
        .collect();
    let mut result: Vec<String> = services
        .lines()
        .filter(|uri| queue(uri).is_some_and(|q| names.contains(q)))
        .map(str::to_owned)
        .collect();
    result.sort();
    result.dedup();
    result
}

/// The secure CUPS shares of this PC. Asks `lpstat` and `ippfind`.
pub fn find() -> Result<Vec<String>, String> {
    // DNS-SD advertisements alone do not establish that the queue belongs to this PC.
    let destinations = Command::new("timeout")
        .arg(LPSTAT_SECONDS)
        .arg("lpstat")
        .env("LC_ALL", "C")
        .args(["-h", CUPS_SOCKET, "-r", "-v"])
        .output()
        .map_err(|_| "Install the CUPS client tools to list local printers.")?;
    let local = String::from_utf8_lossy(&destinations.stdout);
    if !local.lines().any(|l| l == "scheduler is running") {
        return Err("The local CUPS service is unavailable.".into());
    }
    if !local.lines().any(|l| l.starts_with("device for ")) {
        return Ok(Vec::new());
    }
    let found = Command::new("ippfind")
        .args(["-T", IPPFIND_SECONDS, "_ipps._tcp", "--local", "--print"])
        .output()
        .map_err(|_| "Install ippfind to discover secure CUPS shares.")?;
    if !matches!(found.status.code(), Some(0 | 1)) {
        return Err("Secure printer discovery failed. Check the local DNS-SD service.".into());
    }
    Ok(selected(&String::from_utf8_lossy(&found.stdout), &local))
}

pub fn valid_receipt(id: &str) -> bool {
    id.len() == RECEIPT_LEN && id.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

/// What the list script said. The agent only returns receipts and IPPS addresses. Never interpolate
/// guest names into PowerShell.
pub fn installed(answer: &str) -> Option<Vec<Installed>> {
    let mut lines = answer.trim().lines();
    if lines.next()? != "queues" {
        return None;
    }
    let mut result = Vec::new();
    for line in lines {
        let (id, uri) = line.split_once(' ')?;
        queue(uri)?;
        if !valid_receipt(id) || result.iter().any(|p: &Installed| p.receipt == id || p.uri == uri) {
            return None;
        }
        result.push(Installed { uri: uri.into(), receipt: id.into() });
    }
    Some(result)
}

/// The script to send: the list, or an add or a remove of one checked queue.
pub fn script(change: Option<(&Installed, bool)>) -> Option<String> {
    let (operation, uri, id) = match change {
        None => ("list", "", ""),
        Some((item, add)) => {
            queue(&item.uri)?;
            if !valid_receipt(&item.receipt) {
                return None;
            }
            (if add { "add" } else { "remove" }, item.uri.as_str(), item.receipt.as_str())
        }
    };
    Some(format!("& {{\n{SCRIPT}\n}} '{operation}' '{uri}' '{id}'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An address of exactly this many characters: the longest queue name, and a host that fills the rest.
    fn long(length: usize) -> String {
        let name = "q".repeat(QUEUE_NAME_MAX);
        let fixed = SCHEME.len() + ".local".len() + IPPS_PORT_SUFFIX.len() + QUEUE_PATH.len() + name.len();
        format!("{SCHEME}{}.local{IPPS_PORT_SUFFIX}{QUEUE_PATH}{name}", "h".repeat(length - fixed))
    }

    #[test]
    fn printer_picker_only_offers_local_queues_and_literal_ipps_addresses() {
        let local = "device for Office_1: usb://Hidden\ndevice for Desk: ipp://internal";
        let uri = "ipps://host.local:631/printers/Office_1";
        assert_eq!(selected(&format!("{uri}\n{uri}\nipps://host.local/printers/Elsewhere"), local), [uri]);
        let sample = |s: &str| Installed { uri: s.into(), receipt: "a".repeat(32) };
        let printer = sample(uri);
        let response = format!("queues\r\n{} {uri}", printer.receipt);
        assert_eq!(installed(&response), Some(vec![printer.clone()]));
        assert_eq!(installed("queues"), Some(vec![]));
        assert!(installed("failed").is_none());
        assert!(installed(&format!("{response}\n{} {uri}", printer.receipt)).is_none());
        assert!(installed(&format!("queues\nbad {uri}")).is_none());
        for (add, operation) in [(true, "add"), (false, "remove")] {
            let command = script(Some((&printer, add))).unwrap();
            assert!(command.ends_with(&format!("'{operation}' '{uri}' '{}'", printer.receipt)));
        }
        for bad in [
            "ipp://host.local/printers/Desk",
            "ipps://host.local:22/printers/Desk",
            "ipps://user@host.local/printers/Desk",
            "ipps://host.local/printers/../Desk",
            "ipps://host.local/printers/D%2fesk",
            "ipps://host.local/printers/..",
            "ipps://host.local/printers/A';exit",
            "ipps://127.0.0.1/printers/Desk",
            "ipps://host.local/printers/A\nB",
            "ipps://host.local/admin/Desk",
        ] {
            assert!(script(Some((&sample(bad), false))).is_none(), "{bad}");
        }
    }

    /// The row the app reads back is a receipt, a space and the address: it must be shorter than the
    /// width the agent wraps at. An address one character over the limit is refused.
    #[test]
    fn an_address_whose_list_row_would_wrap_is_refused() {
        let most = AGENT_ANSWER_WIDTH - RECEIPT_LEN - 2;
        let fits = long(most);
        let wraps = long(most + 1);
        assert!(queue(&fits).is_some(), "{} characters", fits.len());
        assert!(queue(&wraps).is_none(), "{} characters", wraps.len());
        let item = Installed { uri: fits, receipt: "a".repeat(RECEIPT_LEN) };
        let row = format!("{} {}", item.receipt, item.uri);
        assert!(row.len() < AGENT_ANSWER_WIDTH);
        assert_eq!(installed(&format!("queues\n{row}")), Some(vec![item]));
        assert!(installed(&format!("queues\n{} {wraps}", "a".repeat(RECEIPT_LEN))).is_none());
        assert!(script(Some((&Installed { uri: wraps, receipt: "a".repeat(RECEIPT_LEN) }, true))).is_none());
    }

    /// The width above is the agent's own.
    #[test]
    fn the_answer_width_is_the_agents() {
        let agent = include_str!("../../../guest/windows/app/src/agent/shell.rs");
        assert!(agent.contains(&format!("Out-String -Stream -Width {AGENT_ANSWER_WIDTH}")));
    }
}
