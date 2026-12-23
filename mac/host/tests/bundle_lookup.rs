// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
#![cfg(target_os = "macos")]
//! The app finds its helpers inside its bundle, by the same call the app makes: with
//! GUESTHOUSE_BUNDLE_APP naming a Guesthouse.app that mac/nightly.sh made with --helpers,
//! guesthouse-vmm, guesthouse-kosm-helper, guesthouse-fsd, the graphics process, rmhost, the share
//! helper and the decoder are found in Contents/Helpers, and EDK2 firmware plus Kosmodrom's option
//! ROM in Contents/Resources/firmware. Without the variable there is nothing to
//! look in, and the test says so and passes. mac/Nightly/check-bundle.sh --lookup runs it.

use guesthouse_core::install::steps::{find_firmware, firmware_dirs_of};
use guesthouse_core::launch::KOSM_ROM_FILE;
use guesthouse_core::security::find_swtpm;
use guesthouse_core::tools::{Places, Tool, find_kosm_helper, locate_checked};
use guesthouse_core::vmm::{find_fsd_binary, find_native_vmm_binary_in};
use std::path::PathBuf;

#[test]
fn the_helpers_and_the_firmware_are_found_inside_the_bundle() {
    let Some(app) = std::env::var_os("GUESTHOUSE_BUNDLE_APP").map(PathBuf::from) else {
        eprintln!("\n*** bundle_lookup SKIPPED: GUESTHOUSE_BUNDLE_APP names no app ***\n");
        return;
    };
    let helpers = app.join("Contents/Helpers");
    let main_exe = app.join("Contents/MacOS/Guesthouse");
    assert!(
        !helpers.join("qemu-system-aarch64").exists(),
        "qemu-system-aarch64 must not be bundled in Contents/Helpers"
    );
    for tool in [Tool::PvgHost, Tool::Rmhost, Tool::Share, Tool::Vdec] {
        let bundled = helpers.join(tool.file_name());
        // Nothing else offered: no setting, no environment, and no developer's place.
        let places = Places { bundled: Some(bundled.clone()), ..Places::default() };
        let found = locate_checked(tool, &places).unwrap_or_else(|why| panic!("{tool:?}: {why}"));
        assert_eq!(found.path, bundled, "{tool:?}");
        assert_eq!(found.source.name(), "bundled", "{tool:?}");
    }
    let vmm_bin = helpers.join("guesthouse-vmm");
    // The app and its agent lie in Contents/MacOS, and guesthouse-vm in Contents/Helpers.
    for exe in [&main_exe, &helpers.join("guesthouse-vm")] {
        assert_eq!(find_native_vmm_binary_in(None, None, Some(exe), false).as_ref(), Some(&vmm_bin));
        // A bundle made without swtpm has none to find.
        let swtpm = Some(helpers.join("swtpm")).filter(|swtpm| swtpm.is_file());
        assert_eq!(find_swtpm(Some(exe), true), swtpm);
    }
    assert_eq!(find_kosm_helper(Some(&vmm_bin), false), Some(helpers.join("guesthouse-kosm-helper")));
    assert_eq!(find_fsd_binary(&vmm_bin, None), Some(helpers.join("guesthouse-fsd")));
    let dirs = firmware_dirs_of(&vmm_bin);
    let (code, vars) = find_firmware(&dirs).unwrap_or_else(|why| panic!("firmware: {}", why.message));
    assert!(!code.is_empty() && !vars.is_empty());
    // The graphics device's option ROM, which a machine's picture before its driver comes from.
    let rom = dirs.iter().map(|dir| dir.join(KOSM_ROM_FILE)).find(|rom| rom.is_file());
    let rom = rom.expect("kosmfb.rom is in Contents/Resources/firmware");
    assert!(std::fs::metadata(rom).is_ok_and(|meta| meta.len() > 0 && meta.len() % 16384 == 0));
}
