//! Frame pumping, Vulkan hybrid-offload fallback, and dmabuf/CPU presentation for
//! `WaylandScreen`. Kept separate from `mod.rs` so each file stays well under 1000 lines.

use super::WaylandScreen;
use crate::frames::screen_frame::fit_picture;
use crate::frames::{CursorUpdate, FrameSource, SlotFrame};
use crate::gpu_reset;
use crate::vulkan::{PresentError, SurfaceTarget, VulkanPresenter};
use std::time::Instant;
use wayland_client::Proxy;

impl WaylandScreen {
    pub(super) fn try_enable_vulkan_offload(&mut self) {
        self.vulkan_tried = true;
        let Some(surf) = &self.surface else { return };
        let disp_ptr = self.conn.backend().display_ptr().cast();
        let surf_ptr = surf.id().as_ptr().cast();
        let pw = (f64::from(self.width) * self.scale).round().max(1.0) as u32;
        let ph = (f64::from(self.height) * self.scale).round().max(1.0) as u32;
        match VulkanPresenter::new(
            SurfaceTarget::Wayland { display: disp_ptr, surface: surf_ptr },
            pw,
            ph,
            &self.session.guest_card_pci,
        ) {
            Ok(vk) => {
                if vk.matched_guest_gpu {
                    self.session.log(&format!(
                        "vulkan: Wayland offload active on {} (matched guest GPU, dmabuf={})",
                        vk.device_name, vk.supports_dmabuf
                    ));
                    if let Some(own) = &mut self.own_surface {
                        own.hide();
                    }
                    // Vulkan paints the bar into the picture, and the one from the boot would stay above it.
                    if let Some(overlays) = &mut self.overlays {
                        overlays.hide_all();
                    }
                    self.vulkan = Some(vk);
                    self.use_vulkan = true;
                } else {
                    self.session.log(&format!(
                        "vulkan: guest GPU {} not visible to Vulkan (saw {}); falling back to linear dmabuf",
                        self.session.guest_card_pci, vk.device_name
                    ));
                }
            }
            Err(err) => {
                self.session.log(&format!(
                    "vulkan: Wayland offload unavailable ({err}); using linear dmabuf fallback"
                ));
            }
        }
    }

    pub(super) fn reconnect_frame_socket(&mut self) {
        if let Some(tok) = self.socket_fd_token.take() {
            self.loop_handle.remove(tok);
        }
        self.session.gpu_socket = None;
        if let Some(own) = &mut self.own_surface {
            own.dmabuf_failed = false;
            own.release_all();
        }
        self.ensure_sources();
    }

    pub(super) fn pump_frames(&mut self) {
        if !self.configured {
            return;
        }
        // Drain pending socket messages (including cursor-only packets) before reading state.
        if let Some(sock) = self.session.gpu_socket.as_mut() {
            sock.keep_up();
        }
        if self.session.qemu_dmabuf_unsupported() {
            self.ensure_sources();
        }
        let unlisted = self.own_surface.as_mut().and_then(|own| own.settle_unlisted(Instant::now()));
        let rows_unlisted = unlisted.as_ref().is_some_and(|note| note.gave_up && note.rows);
        if let Some(note) = unlisted {
            self.session.log(&note.text);
        }
        // Handle dmabuf import failure automatically: tiles -> linear -> memory frames (or QEMU CPU readback).
        if self.own_surface.as_ref().is_some_and(|o| o.dmabuf_failed) {
            if !self.vulkan_tried && !self.session.memory_frames {
                self.try_enable_vulkan_offload();
            }
            if !self.use_vulkan {
                if self.session.qemu_uses_dmabuf() {
                    self.session.disable_qemu_dmabuf(
                        "frames: QEMU dmabuf refused by compositor; falling back to CPU readback",
                    );
                    if let Some(own) = &mut self.own_surface {
                        own.dmabuf_failed = false;
                        own.release_all();
                    }
                    self.ensure_sources();
                } else if self.wants_tiles && !rows_unlisted {
                    self.session
                        .log("frames: tiled dmabuf refused by compositor; falling back to linear dmabuf");
                    self.wants_tiles = false;
                    self.reconnect_frame_socket();
                } else if !self.session.memory_frames {
                    self.session
                        .log("frames: linear dmabuf refused by compositor; falling back to memory frames");
                    self.session.memory_frames = true;
                    self.reconnect_frame_socket();
                }
            }
        }

        // Import explicit sync DRM timelines when a new ring generation arrives.
        if let Some(ring_sync) = self.session.gpu_socket.as_mut().and_then(FrameSource::take_ring_sync)
            && let (Some(mgr), Some(own)) = (&self.syncobj_mgr, &mut self.own_surface)
        {
            own.import_sync_timelines(mgr, &ring_sync, &self.qh);
            self.session.log(&format!(
                "frames: explicit sync (wp_linux_drm_syncobj_v1) active for ring {}",
                ring_sync.generation
            ));
        }

        if let Some(upd) = self.session.take_cursor_update() {
            match upd {
                CursorUpdate::Hidden => self.seat.set_guest_cursor(None, true),
                CursorUpdate::Picture(pic) => self.seat.set_guest_cursor(Some(pic), false),
            }
            self.refresh_cursor();
        }

        // Pull newest GPU / forwarded / QEMU frame, unless the last one isn't on screen yet.
        let t0 = Instant::now();
        let paced = self.holding_for_frame_callback(t0);
        let was_qemu = self.session.shows_qemu();
        let slot = if paced {
            None
        } else {
            self.session.newest_own_slot().or_else(|| self.session.newest_qemu_slot())
        };
        if was_qemu
            && !self.session.shows_qemu()
            && let Some(own) = &mut self.own_surface
        {
            own.release_all();
        }

        if let Some(slot) = slot {
            let d = slot.descriptor;
            let fsize = (d.width as i32, d.height as i32);
            if self.session.frame_size != Some(fsize) {
                self.session.frame_size = Some(fsize);
                self.placement = fit_picture(self.width, self.height, self.scale, self.session.frame_size);
            }
            let slot = self.session.preview_from_slot(slot);

            let mut committed = false;
            if self.use_vulkan {
                self.present_vulkan(Some(slot), None);
                committed = true;
            } else {
                let comp = self.compositor.clone();
                let shm = self.shm.clone();
                let dm = self.dmabuf.clone();
                let pres = self.presentation.clone();
                let qh = self.qh.clone();
                let sdr_nits = self.session.gpu_socket.as_ref().and_then(FrameSource::sdr_white_nits);
                if let (Some(own), Some(comp)) = (&mut self.own_surface, &comp) {
                    match own.show_slot(
                        slot,
                        self.placement,
                        None,
                        comp,
                        shm.as_ref(),
                        dm.as_ref(),
                        pres.as_ref(),
                        &self.colour,
                        self.active_output,
                        sdr_nits,
                        &qh,
                    ) {
                        Ok(did_commit) => {
                            committed = did_commit;
                            if own.take_parent_commit()
                                && let Some(surf) = &self.surface
                            {
                                surf.commit();
                            }
                        }
                        Err(err) => {
                            self.session.log(&format!("frames: OwnSurface show_slot error: {err}"));
                            own.dmabuf_failed = true;
                        }
                    }
                }
            }
            if committed {
                if !self.session.bar.has_picture {
                    self.session.bar.has_picture = true;
                    self.overlay_dirty = true;
                }
                self.session.frames_shown += 1;
                self.session.bench.record_recv_to_commit(t0.elapsed());
            }
        } else if !paced && let Some(cpu) = self.session.newest_qemu_frame() {
            // After a restart the guest's last frame is still held, and it would win over this one.
            self.last_slot_present = None;
            let fsize = (cpu.width as i32, cpu.height as i32);
            if self.session.frame_size != Some(fsize) {
                self.session.frame_size = Some(fsize);
                self.placement = fit_picture(self.width, self.height, self.scale, self.session.frame_size);
            }
            if !self.session.bar.has_picture {
                self.session.bar.has_picture = true;
                self.overlay_dirty = true;
            }
            self.session.preview.cpu_frame_came(&cpu);
            if self.use_vulkan {
                self.present_vulkan(None, Some(&cpu));
            } else if let (Some(own), Some(comp), Some(shm)) =
                (&mut self.own_surface, &self.compositor, &self.shm)
            {
                own.show_cpu(&cpu, self.placement, comp, shm, self.presentation.as_ref(), &self.qh);
                if own.take_parent_commit()
                    && let Some(surf) = &self.surface
                {
                    surf.commit();
                }
            }
            self.session.last_cpu_frame = Some(cpu);
            self.session.frames_shown += 1;
            self.session.bench.record_recv_to_commit(t0.elapsed());
        } else if !self.use_vulkan
            && self.session.bar.has_picture
            && let (Some(own), Some(comp)) = (&mut self.own_surface, &self.compositor)
            && own.place(self.placement, comp, &self.qh)
        {
            own.surface.commit();
            if own.take_parent_commit()
                && let Some(surf) = &self.surface
            {
                surf.commit();
            }
        }

        self.sync_captured_cursor();
    }

    pub(super) fn present_vulkan(&mut self, slot: Option<SlotFrame>, cpu: Option<&crate::frames::CpuFrame>) {
        let overlay = if self.session.bar.any_overlay_visible() {
            let pw = (f64::from(self.width) * self.scale).round().max(1.0) as u32;
            let ph = (f64::from(self.height) * self.scale).round().max(1.0) as u32;
            self.painter.layout_bar(&mut self.session.bar, self.width as f32);
            self.painter.paint_full_overlay(
                &self.session.bar,
                &self.session.palette,
                pw,
                ph,
                self.scale as f32,
                self.spinner_phase,
            )
        } else {
            None
        };
        if let Some(vk) = &mut self.vulkan {
            let active = slot.as_ref().or(self.last_slot_present.as_ref());
            match vk.present(
                active,
                cpu,
                self.placement,
                self.width as f32,
                self.height as f32,
                overlay.as_ref(),
            ) {
                Ok(()) => {
                    // `vk.present` waited on the previous frame's fence before submitting, so
                    // replacing `last_slot_present` safely drops & releases the prior ring slot.
                    if let Some(s) = slot {
                        self.last_slot_present = Some(s);
                        if let Some(sock) = self.session.gpu_socket.as_mut() {
                            sock.keep_up();
                        }
                    }
                }
                Err(PresentError::OutOfDate) => {
                    let pw = (f64::from(self.width) * self.scale).round().max(1.0) as u32;
                    let ph = (f64::from(self.height) * self.scale).round().max(1.0) as u32;
                    let _ = vk.recreate_swapchain(pw, ph);
                }
                Err(PresentError::DeviceLost) => {
                    let note = gpu_reset::Restart {
                        at: gpu_reset::now(),
                        screen: Some(self.session.machine.id.clone()),
                        fullscreen: self.fullscreen,
                    };
                    gpu_reset::start_over(&self.session.context, &note, None, &[]);
                }
                Err(PresentError::DmabufUnsupported | PresentError::Failed) => {
                    self.last_slot_present = None;
                    self.vulkan = None;
                    self.use_vulkan = false;
                    if self.session.qemu_uses_dmabuf() {
                        self.session.disable_qemu_dmabuf(
                            "vulkan: Wayland WSI present failed on QEMU dmabuf; falling back to CPU readback",
                        );
                        if let Some(own) = &mut self.own_surface {
                            own.dmabuf_failed = false;
                            own.release_all();
                        }
                        self.ensure_sources();
                    } else {
                        self.session.log("vulkan: Wayland WSI present failed; falling back to linear dmabuf");
                        self.wants_tiles = false;
                        self.reconnect_frame_socket();
                    }
                }
            }
        }
        // Without Vulkan any more, the overlays need surfaces of their own again.
        self.overlay_dirty = !self.use_vulkan;
    }
}
