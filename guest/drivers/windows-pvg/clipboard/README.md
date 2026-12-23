# Windows session transfers

The Mac viewer uses the existing per-machine Clipboard switch under Sharing and the existing virtio serial port. No shared directory or network is required. See [the Mac guide](../../../../mac/README.md) for the gestures and limits.

In a separate Windows application window, press Control-Command-V while the program has focus to send the Mac clipboard. Command-V pastes the Windows clipboard. The progress indicator is in the desktop viewer.

## Installation

The Mac installer and driver updater concatenate `guesthouse-clipboard.cs`, `port.cs`, and `transfer.cs` in that order into the single `guesthouse-clipboard.cs` on the install stick. The existing PowerShell entry point compiles the combined source with the in-box .NET Framework compiler. All three files are C# 5. The updated helper reports `ready-v8` or `sign-in-v8` (or `v7` without bundled Osmose) through the install entry, `0xportclosed-v8` for a helper that is in while its port is still shut, and `0xoldpolicy-v8` for one that is in when the port policy of older installs could not be looked at or undone. A pre-v7 success or a record without a version leaves an upgrade available. The program runs once per signed-in session.

## Formats

Each connection starts with a JSON hello. A v1 peer can still exchange UTF-8 text with a v2 helper. Extra formats require a matching kind in the other end's v2 hello. The [wire definitions](../../../../shared/clipboard/src/wire.rs) define the framing. A guest copy sends an offer and only serves its matching request. The Mac viewer fetches it on a worker and discards stale results. With sharing enabled the default is Automatic. While focused the viewer offers the available formats to helpers advertising `mac-offer`. The Windows helper registers delayed formats and requests one item on WM_RENDERFORMAT. A clipboard manager can trigger this before a paste. Requests expire on focus loss, a newer copy, a settings change or a new helper session. Choose **On Command** to require **Send Mac Clipboard to Guest** (Control-Command-V) or **Off** to stop sending. Older helpers still accept the explicit command. Transfers with incomplete bodies, invalid sizes or a wrong SHA-256 cannot publish new clipboard contents.

- `image/png` carries a PNG. Windows also publishes a bitmap. The Mac publishes PNG and TIFF.
- `text/rtf+plain` carries plain UTF-8, a NUL separator and the RTF payload. An application can paste plain text without understanding RTF. HTML-only formatting is outside this format.
- `files` carries a tree to stage in a fresh temporary directory. Windows publishes CF_HDROP and macOS publishes file URLs. The user confirms Finder copies before file contents are read. Keep the viewer open until the paste completes.
- `drop` sends the same tree directly to the foreground local Explorer folder, with numbered conflict names. On Windows 11 the helper matches the frontmost ShellTabWindowClass child to its shell browser. Covered tabs can still have the visible style. It refuses to guess if the window or tab changes or the mapping is ambiguous. With a different application in front, it uses the Windows Desktop. `drag` hands an Explorer drag at the right edge to a Mac copy-only dragging session. The source remains in place. The drag gesture is separate from the system clipboard.

Tree records use little-endian 32-bit lengths. Each record contains a UTF-8 name length, the relative slash-separated name, and a signed content length followed by that many bytes. A directory has length −1 and must precede its children. The receiver builds only ordinary files and directories. No executable permissions, metadata or links are transferred. Staging and checksums cover a whole tree. Moving several roots from staging into an Explorer folder is a sequence of individual renames, so an I/O failure can leave completed roots in place.

## Focused acceptance

Use only a disposable Windows guest. Run `transfer-test.ps1` in an interactive Windows PowerShell STA session with the combined source beside it and the clipboard port available exclusively to the fixture. The script replaces the test session's clipboard. On the Mac the ignored Rust test `clipboard::windows_acceptance::windows_transfer` takes `GH_TRANSFER_RUN` (the guest's private run directory) and `GH_TRANSFER_PNG` (a generated 31 × 23 PNG with red channel 123 at 10,11). Set `GH_TRANSFER_OFFERS=1` on the Mac to exercise delayed rendering for text and all three binary kinds. The test exercises the Mac core and the real Windows clipboard. The Mac viewer test `private_pasteboard_round_trip` uses a unique AppKit pasteboard. Neither test drives an Explorer or Finder mouse gesture.

### File drag acceptance

Use the separate `windows_drag` test with `drag-test.ps1`. The latter runs from a disposable test stick with GHRUN.TXT, under the same interactive, unelevated account as Explorer. Install the combined helper on the clone first. The guest opens a fresh local folder in Explorer. It signals readiness using the test clipboard after checking foreground focus. The test verifies conflict handling, initiates an actual Explorer drag onto the right-edge target, checks the host acknowledgement, then copies a screenshot of the guest desktop. A failed Explorer gesture fails the test.

For the Mac leg, link [finder_drag.m](../../../../mac/screen/tests/finder_drag.m) with the viewer's screen shim. Only run with explicit permission for pointer control and Finder focus. Use a fresh absolute directory named `GH-Drag-<unique>` as `GH_TRANSFER_INPUT`. Inside it create two directories with that same name suffixed by `-Source` and `-Destination`. In the source create `probe.bin` (262144 bytes, byte i is i modulo 251), `Folder/empty/` and `Folder/nested.txt` (ASCII “into Windows” without a newline). Keep the destination empty.

1. Run `finder_drag in "$GH_TRANSFER_INPUT"` to save the Finder selection delivered to the viewer in `selection.json`.
2. Run the ignored host test against the clone with `GH_TRANSFER_RUN` as above and `GH_TRANSFER_OUTPUT` set to a fresh directory containing a copy of the clone's sharing-enabled machine.json. The test uses the recorded selection. It verifies the returned files, writes them under `Return` and saves `Explorer.png`.
3. Place this `Return` directory under `GH_TRANSFER_INPUT` and run `finder_drag out "$GH_TRANSFER_INPUT"`. It checks that an obsolete gesture is rejected, starts a copy from the viewer, releases over Finder and compares both trees.

The native gestures and the port test share the same files but run in separate stages. This avoids reading or replacing the general Mac clipboard.

### Continuous drag in the running viewer

Use a disposable offline Windows clone and an interactive Mac with explicit permission for mouse control. Build the full viewer with `GH_TEST_FULL_DRAG=1 cargo build -p guesthouse-screen-mac --bin guesthouse-screen` in the debug profile. The opt-in build links the gesture driver from the Finder test and substitutes a unique pasteboard for the Mac's general clipboard. File drags still go through the normal window, input, session, port and Explorer paths. The gesture driver requires a private `GUESTHOUSE_SUPPORT_DIR` whose final component starts with `GH-Drag-` and a fresh `GH_TEST_DRAG_DIR` with the source and empty destination described above.

Run the guest fixture with `-Viewer` on a stick containing a writable SYNC.TXT. When its first byte changes to V, start the viewer on that clone with `--machine`, `--print-stats` and a bounded `--quit-after`. No separate host socket test runs. Explorer reports its selection coordinates through the test clipboard. The Mac presses once over the Explorer row, moves to the right-edge target, waits for the AppKit dragging session while still pressed, and releases over Finder. The viewer acknowledges only after a native copy and content checks. Windows then checks its originals. Require both `PASS complete viewer drag` and `PASS complete drag`, plus a clean guest shutdown. Build again without the environment variable before packaging a viewer.

### Multiple tabs and standard users

Use `-Tabs` with the guest fixture to open two local folders in the same Explorer window. It tests the selected tab in both positions, rejects an earlier selection after switching, then checks the real transfer and verifies that the inactive folder still contains only its original marker.

For manual focus and consent checks, launch that same debug viewer with a private `GUESTHOUSE_SUPPORT_DIR` ending in `GH-Drag-*`, omit `GH_TEST_DRAG_DIR`, and set `GH_TEST_CLIPBOARD` to `text`, `rich`, `concealed`, `transient`, `generated` or `files`. The last choice needs a test file named `probe.txt` in the support directory. This mode seeds the private pasteboard without driving Finder or the pointer. The regular viewer ignores these variables and uses the general pasteboard.

Pass `-StandardSid` with the SID of a newly signed-in, non-administrator local user on the disposable clone. The runner must independently verify local group membership and match the account and session of Explorer and the automatic helper before starting the fixture. The test checks the SID and token groups and uses the existing sign-in helper without launching or restarting it. An administrator running with a filtered token does not meet the group check.

When both `-Viewer` and `-Tabs` are set, the guest also sends Alt+PrintScreen to the foreground Explorer window after both copies. Verify the resulting `Explorer.png` under the private drag directory and the screenshot receipt in the viewer log.
