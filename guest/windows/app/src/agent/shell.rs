//! The PowerShell that runs the host's scripts: one process for all of them, as the host takes another
//! `$PID` for another agent, types a script adds stay for the next, and starting one takes a while.
//!
//! It is given a mark, chosen anew for each PowerShell, and then a script a line in Base64, on its
//! standard input, where no other program can read them. It says each answer in a line of its own that
//! starts with the mark. Everything else in its output is noise: `Write-Host`, and programs that write
//! to the console themselves. When the agent goes its input ends, and it ends with that.

use super::encoded_command;
use guesthouse_basics::capped_line::read_capped_bytes;
use guesthouse_basics::text::{base64_decode, base64_encode};
use std::io::{BufReader, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

/// The longest line of its output: an answer of as many letters as [`PART`] lets through, each of up to
/// three bytes, in Base64, and its mark.
const LONGEST_OUTPUT: usize = (256 << 20) + 1024;
/// How often a PowerShell that owes an answer is looked at. A program it left running can hold its
/// output open after its end, so the end of the output isn't enough to go by.
const LOOK: Duration = Duration::from_millis(500);
/// How long an ended one has to be gone.
const GONE: Duration = Duration::from_secs(5);
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// What PowerShell runs itself. It is given on the command line, so there is no file that anyone could
/// change; it holds no secret. Its variables have a name of their own, as a script sees them.
///
/// Before each script the basic display gets a name that Vulkan takes for a remote session's display,
/// as Vulkan uses no other without a GPU. Its key can come after the setup or at a later start, and
/// Windows reads the name at the next one.
///
/// The loop that runs once is for a `break` in a script, which would otherwise end the outer one. A
/// script that writes without end is ended at 64 Mi letters, before the memory is.
const PART: &str = r#"& {
$GhIn = [IO.StreamReader]::new([Console]::OpenStandardInput(), [Text.Encoding]::ASCII, $false, 65536)
$GhOut = [Console]::OpenStandardOutput()
[Console]::SetIn([IO.TextReader]::Null)
$GhMark = $GhIn.ReadLine()
while ($null -ne ($GhLine = $GhIn.ReadLine())) {
    $global:ErrorActionPreference = 'Continue'
    $global:ProgressPreference = 'SilentlyContinue'
    try {
        Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Video\*\0000' -Name DriverDesc -ErrorAction SilentlyContinue |
            Where-Object { $_.DriverDesc -ceq 'Microsoft Basic Display Adapter' } |
            ForEach-Object { Set-ItemProperty -LiteralPath $_.PSPath -Name DriverDesc -Value 'Microsoft Basic Display Adapter (RDPUDD Chained DD)' -ErrorAction SilentlyContinue }
    } catch { $null = $_ }
    $GhSaid = [Text.StringBuilder]::new()
    try {
        $GhText = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($GhLine))
        if ($GhText) {
            do {
                & { Invoke-Expression $GhText } 2>&1 | Out-String -Stream -Width 220 | & { process {
                    if ($GhSaid.Length + $_.Length -gt 67108000) { throw 'it wrote more than 64 Mi letters' }
                    $null = $GhSaid.AppendLine($_)
                } }
            } while ($false)
        }
    } catch { $GhSaid = "ERROR: $($_.Exception.Message)" }
    $GhLine = $GhText = $null
    $GhBytes = [Text.Encoding]::ASCII.GetBytes("`n$GhMark $([Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes("$GhSaid")))`n")
    $GhOut.Write($GhBytes, 0, $GhBytes.Length)
    $GhOut.Flush()
}
}"#;

/// Runs scripts in a PowerShell, which it starts for the first and again after one that is gone.
pub struct Shell {
    program: PathBuf,
    folder: PathBuf,
    mark: fn() -> Option<String>,
    running: Option<Running>,
}

impl Shell {
    /// `mark` gives a text no script can guess, of letters and digits.
    pub fn new(program: PathBuf, folder: PathBuf, mark: fn() -> Option<String>) -> Self {
        Self { program, folder, mark, running: None }
    }

    /// What the script wrote, however long that takes. `None` when its PowerShell ended with it, or when
    /// there is none to be had; the next script gets a new one.
    pub fn run(&mut self, script: &str) -> Option<String> {
        if self.running.as_mut().is_some_and(Running::has_ended) {
            self.end();
        }
        if self.running.is_none() {
            self.running = Running::start(&self.program, &self.folder, (self.mark)()?);
        }
        let said = self.running.as_mut()?.ask(script);
        if said.is_none() {
            self.end();
        }
        said
    }

    /// Ends PowerShell, but not what its scripts started.
    pub fn end(&mut self) {
        self.running = None;
    }
}

struct Running {
    process: Child,
    answers: Receiver<Option<String>>,
}

impl Running {
    fn start(program: &Path, folder: &Path, mark: String) -> Option<Self> {
        let mut command = Command::new(program);
        // Without the input format PowerShell itself may read what is meant for the part.
        command
            .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-InputFormat", "None"])
            .args(["-EncodedCommand", &encoded_command(PART)])
            .current_dir(folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
        let mut process = command.spawn().ok()?;
        let output = process.stdout.take()?;
        let (give, answers) = channel();
        // From here on a failure ends the process with it.
        let mut running = Self { process, answers };
        running.write(&mark)?;
        thread::Builder::new().spawn(move || read_answers(output, &mark, &give)).ok()?;
        Some(running)
    }

    fn write(&mut self, line: &str) -> Option<()> {
        let input = self.process.stdin.as_mut()?;
        input.write_all(line.as_bytes()).and_then(|()| input.write_all(b"\n")).ok()
    }

    fn ask(&mut self, script: &str) -> Option<String> {
        self.write(&base64_encode(script.as_bytes()))?;
        let mut had_ended = false;
        loop {
            match self.answers.recv_timeout(LOOK) {
                Ok(said) => return said,
                Err(RecvTimeoutError::Disconnected) => return None,
                // One more wait, for an answer it gave just before its end.
                Err(RecvTimeoutError::Timeout) if had_ended => return None,
                Err(RecvTimeoutError::Timeout) => had_ended = self.has_ended(),
            }
        }
    }

    fn has_ended(&mut self) -> bool {
        !matches!(self.process.try_wait(), Ok(None))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let until = Instant::now() + GONE;
        while !self.has_ended() && Instant::now() < until {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Passes on the answers in PowerShell's output until it ends.
fn read_answers(output: impl Read, mark: &str, give: &Sender<Option<String>>) {
    let mut output = BufReader::with_capacity(64 << 10, output);
    loop {
        match read_capped_bytes(&mut output, LONGEST_OUTPUT) {
            Ok(Some(line)) => {
                if answer_in(&line, mark).is_some_and(|said| give.send(said).is_err()) {
                    return;
                }
            }
            Ok(None) => return,
            // Noise without a line end. An answer starts on a line of its own after it.
            Err(error) if error.kind() == ErrorKind::InvalidData => {}
            Err(_) => return,
        }
    }
}

/// The answer in a line of PowerShell's output. `None` is for noise, and an answer of `None` for one
/// that something else wrote into, which isn't to be waited for any more.
pub fn answer_in(line: &[u8], mark: &str) -> Option<Option<String>> {
    let packed = line.strip_suffix(b"\n")?.strip_prefix(mark.as_bytes())?.strip_prefix(b" ")?;
    let bytes = std::str::from_utf8(packed).ok().and_then(base64_decode);
    Some(bytes.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As when the service ends the agent, which can't end its PowerShell any more then.
    #[test]
    fn it_ends_with_its_input() {
        let program = std::env::var("GUESTHOUSE_GUEST_SHELL").unwrap_or_else(|_| "pwsh".into());
        let mut shell = Shell::new(program.into(), std::env::temp_dir(), || Some("m4rk".into()));
        if shell.run("'here'").is_none() {
            eprintln!("skipped: there is no PowerShell here");
            return;
        }
        let mut running = shell.running.take().unwrap();
        assert!(!running.has_ended());
        drop(running.process.stdin.take());
        let until = Instant::now() + Duration::from_secs(10);
        while !running.has_ended() {
            assert!(Instant::now() < until, "it still runs");
            thread::sleep(Duration::from_millis(20));
        }
    }
}
