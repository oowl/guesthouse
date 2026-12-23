//! Everything Guesthouse's desktop app does that needs no display.
//!
//! Each machine is one JSON file. Anything slow runs as a task: a process of its own that outlives
//! the app and writes each step to a small file, so the app can close at any moment and read where
//! things are when it opens again. [`context::Context`] holds what the code needs from the PC, and
//! tests swap those parts for stand-ins. How a VM starts is behind [`vm_host::VmHost`].

// Linux only: it starts QEMU and the daemon, and reads a Linux host. Other systems get an empty crate.
#![cfg(target_os = "linux")]
// Tests read their own sockets with plain `read_line`.
#![cfg_attr(test, allow(clippy::disallowed_methods))]

/// Optional Linux scheduling for the selected VM's vCPU threads.
pub mod backend_offer;
pub mod backend_switch;
pub mod cpu_scheduling;

pub mod account;
pub mod actions;
pub mod agent;
pub mod android_setup;
pub mod app_windows;
pub mod auto_snapshot;
pub mod bridge;
pub mod capped_log;
pub mod card_choice;
pub mod card_share;
pub mod carry;
pub mod clock;
pub mod context;
pub mod cpu_placement;
mod cut;
pub mod daemon;
pub mod defaults;
#[cfg(test)]
mod delete_rules_tests;
pub mod disk_image;
pub(crate) mod disk_users;
pub mod display;
pub mod downloads;
pub mod driver_modes;
pub mod duplicate;
pub mod ending;
pub mod export;
pub mod extra_disks;
pub mod failure;
pub mod firmware;
pub mod forwarded_input;
pub mod gpu_identity;
pub mod gpu_maker;
pub mod gpu_sample;
pub mod gpu_support;
pub mod guest_driver_store;
pub mod guest_end;
pub mod guest_files;
pub mod guest_memory;
pub mod guest_shell;
pub mod headless;
pub mod held_memory;
pub mod helper_key; // mutual helper HMAC handshake
pub mod host;
pub mod host_drives;
pub mod host_sensors;
pub mod idle;
pub mod import;
pub mod input;
pub mod intel_desktop;
pub mod iso;
pub mod jailing;
pub mod kept_logs;
pub mod lean;
pub mod library;
#[cfg(test)]
mod library_tests;
pub mod limits;
pub mod linux;
#[cfg(feature = "live-ram-preview")]
mod live_ram;
pub mod log;
pub mod machine;
pub mod machine_save;
pub mod machine_use;
pub mod macos_part;
pub mod macos_setup;
pub mod made_for_native;
pub mod monitor;
pub mod native_limits;
mod native_screendump;
pub mod native_vmm;
pub mod network;
pub mod network_settings;
pub mod old_disk;
pub mod only_through;
pub mod overlay;
pub(crate) mod own_files;
pub mod own_socket;
pub mod parking;
pub mod paths;
pub mod pause;
pub mod payload_install;
pub mod pin_cores;
pub mod pin_layout;
pub mod plugins;
pub mod printers;
pub mod process_stat;
pub mod processes;
pub mod profile;
pub mod random;
pub mod recipe;
pub mod remote_access;
pub mod remote_view;
pub mod render_cards;
pub mod report;
pub mod run_files;
pub mod scan_exclusions;
pub mod screen;
pub mod screen_gpu;
pub mod settings;
pub mod setup;
pub mod share;
pub mod slots;
pub mod snapshot_state;
pub mod snapshots;
pub mod start_checks;
pub mod started_on;
mod startup_ram;
pub mod stopped;
pub mod system_drive;
pub mod tasks;
#[doc(hidden)]
pub mod testing;
pub mod text;
pub mod throwaway;
pub mod token_change;
pub mod updates;
pub mod usb;
mod vcpu_control;
pub mod vcpu_move;
pub mod vcpu_pin;
pub mod vm_args;
pub mod vm_control;
pub mod vm_host;
pub mod vmm_backend;
pub mod vmm_control;
pub mod writable_copy;
pub mod zones;

#[cfg(test)]
mod answers_golden;

pub use failure::{Failure, Result};
