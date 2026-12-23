//! session.ps1 with the program itself, in Windows PowerShell, on a Windows without the service: it says
//! so, and soon. Only on Windows, where CI runs it; src/in_session/tests.rs has what the service's
//! answers come to, and guest/scripts what the script makes of the program's.
#![cfg(windows)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// A folder that stands for both Program Files and ProgramData, with the program in it.
struct Guest(PathBuf);

impl Guest {
    fn new(name: &str) -> Self {
        let folder =
            std::env::temp_dir().join(format!("guesthouse-session-test-{}-{name}", std::process::id()));
        fs::create_dir_all(folder.join(r"Guesthouse\keys")).unwrap();
        fs::copy(env!("CARGO_BIN_EXE_guesthouse-guest"), folder.join(r"Guesthouse\guesthouse-guest.exe"))
            .unwrap();
        Self(folder)
    }

    /// What a script writes that has session.ps1's functions, with nothing on the error output.
    fn run(&self, script: &str) -> String {
        let session = Path::new(env!("CARGO_MANIFEST_DIR")).join(r"..\session.ps1");
        let file = self.0.join("test.ps1");
        let folder = self.0.display();
        let text = format!(
            "\u{feff}$env:ProgramFiles = '{folder}'\r\n$env:ProgramData = '{folder}'\r\n. '{}'\r\n{script}",
            session.display()
        );
        fs::write(&file, text).unwrap();
        let done = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&file)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&done.stdout).into_owned();
        assert!(done.stderr.is_empty(), "{said}\n{}", String::from_utf8_lossy(&done.stderr));
        said
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn without_the_service_it_says_so_at_once() {
    let guest = Guest::new("none");
    let begun = Instant::now();
    let said = guest.run(
        r#"$long = "'" + ('"x" ' * 25000) + "'"
$one = Invoke-SessionCommand $long 600
"$($one.Ran) $($one.Nobody) $($one.Trouble)"
$two = Invoke-SessionScript 'C:\a b.ps1' 600
"$($two.Ran) $($two.Nobody) $($two.Trouble)"
"user '$(Get-SessionUser)'"
Start-ViewerHelper files 8767 (New-HelperDeadline 600) -Tell
Send-SessionRequest quit
'done'
"#,
    );
    let lines: Vec<&str> = said.lines().collect();
    assert_eq!(
        lines,
        [
            "False False the service didn't answer",
            "False False the service didn't answer",
            "user ''",
            "not started: the service didn't answer",
            "done",
        ]
    );
    assert!(begun.elapsed() < Duration::from_secs(60), "{:?}", begun.elapsed());
}

#[test]
fn a_stop_takes_the_key_away_without_the_service_too() {
    let guest = Guest::new("key");
    let key = guest.0.join(r"Guesthouse\keys\files.key");
    fs::write(&key, "0123456789abcdef").unwrap();
    let said = guest.run(
        r"Get-ViewerHelperKey files
Stop-ViewerHelper files
'after' + (Get-ViewerHelperKey files)
Start-ViewerHelper ..\files 8767
",
    );
    let lines: Vec<&str> = said.lines().collect();
    let refused = "not started: guesthouse-guest.exe doesn't know this (64): update Guesthouse Tools";
    assert_eq!(lines, ["0123456789abcdef", "after", refused]);
    assert!(!key.exists());
}
