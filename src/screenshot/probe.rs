//! Pointer probe: which output the mouse sits on, via transparent
//! layer-shell surfaces and the `wl_pointer.enter` the compositor sends to
//! the topmost input surface under the pointer. Pure Wayland — no
//! compositor-specific IPC.

#[cfg(feature = "gui")]
use super::shm_file;
use super::{Capture, State};
#[cfg(feature = "gui")]
use std::os::unix::io::AsFd;

#[cfg(feature = "gui")]
use wayland_client::protocol::{wl_buffer, wl_shm::Format};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    protocol::{wl_compositor, wl_pointer, wl_region, wl_seat, wl_surface},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, ZwlrLayerSurfaceV1},
};

impl Dispatch<wl_compositor::WlCompositor, ()> for State {
    fn event(
        _state: &mut Self,
        _compositor: &wl_compositor::WlCompositor,
        _event: wl_compositor::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_region::WlRegion, ()> for State {
    fn event(
        _state: &mut Self,
        _region: &wl_region::WlRegion,
        _event: wl_region::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for State {
    fn event(
        _state: &mut Self,
        _surface: &wl_surface::WlSurface,
        _event: wl_surface::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrLayerShellV1, ()> for State {
    fn event(
        _state: &mut Self,
        _shell: &ZwlrLayerShellV1,
        _event: zwlr_layer_shell_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        // Bind the pointer as soon as the seat reports pointer capability.
        // (Bit 1 per the protocol's `capabilities` enum — the generated
        // constant name is codegen-dependent, the bit is not.)
        if let wl_seat::Event::Capabilities { capabilities } = event
            && let WEnum::Value(cap) = capabilities
            && cap.bits() & (1 << 1) != 0
            && state.pointer.is_none()
        {
            state.pointer = Some(seat.get_pointer(qh, ()));
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // `enter` is the only pointer event that names a surface: whichever
        // probe surface the pointer focus lands on reveals which output the
        // pointer is on. (There is no standard Wayland request to query the
        // global pointer position — this is the pure-protocol trick.)
        if let wl_pointer::Event::Enter { surface, .. } = event
            && let Some((idx, _)) = state.probes.iter().find(|(_, s)| s.id() == surface.id())
        {
            state.pointer_hit = Some(*idx);
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        surface: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // Record the configure serial: the protocol forbids attaching a
        // buffer before the initial configure is acked.
        if let zwlr_layer_surface_v1::Event::Configure { serial, .. } = event {
            state.layer_serials.push((surface.clone(), serial));
        }
    }
}

impl Capture {
    /// compositor-specific IPC: map one fully transparent layer-shell probe
    /// surface per output, then read the `wl_pointer.enter` the compositor
    /// sends to the topmost input surface under the pointer. The probes are
    /// destroyed again right away; on compositors without layer-shell (or
    /// when nothing enters in time) this returns `None` and callers fall
    /// back to another signal.
    #[cfg(feature = "gui")]
    pub fn pointer_output_index(&mut self) -> Option<usize> {
        let compositor = self.state.compositor.clone()?;
        let shell = self.state.layer_shell.clone()?;
        let shm = self.state.shm.clone()?;
        if self.state.pointer.is_none() {
            // Seat capabilities may not have arrived with the first roundtrip.
            self.queue.roundtrip(&mut self.state).ok()?;
        }
        let mut buffers: Vec<wl_buffer::WlBuffer> = Vec::new();
        let mut layer_surfaces: Vec<ZwlrLayerSurfaceV1> = Vec::new();
        let mut surfaces: Vec<wl_surface::WlSurface> = Vec::new();
        let mut indices: Vec<usize> = Vec::new();
        let qh = self.queue.handle();
        for (idx, (output, info)) in self.state.outputs.iter().enumerate() {
            let (w, h) = (info.width as u32, info.height as u32);
            if w == 0 || h == 0 {
                continue;
            }
            let surface = compositor.create_surface(&qh, ());
            let ls = shell.get_layer_surface(
                &surface,
                Some(output),
                zwlr_layer_shell_v1::Layer::Overlay,
                String::new(),
                &qh,
                (),
            );
            ls.set_size(w, h);
            ls.set_anchor(zwlr_layer_surface_v1::Anchor::empty());
            if ls.version() >= 3 {
                ls.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
            }
            // Full-output input region so the pointer focus lands here.
            let region = compositor.create_region(&qh, ());
            region.add(0, 0, w as i32, h as i32);
            surface.set_input_region(Some(&region));
            region.destroy();
            // All-zero ARGB8888 buffer: fully transparent, never visible.
            // Created now but attached only after the configure ack — the
            // protocol forbids a buffer before that.
            let size = (w as usize) * (h as usize) * 4;
            let file = shm_file(size).ok()?;
            let pool = shm.create_pool(file.as_fd(), size as i32, &qh, ());
            let buffer = pool.create_buffer(
                0,
                w as i32,
                h as i32,
                (w * 4) as i32,
                Format::Argb8888,
                &qh,
                (),
            );
            pool.destroy();
            // Initial commit without a buffer (protocol requirement).
            surface.commit();
            buffers.push(buffer);
            layer_surfaces.push(ls);
            surfaces.push(surface);
            indices.push(idx);
        }
        if surfaces.is_empty() {
            return None;
        }
        self.state.layer_serials.clear();
        self.queue.roundtrip(&mut self.state).ok()?;
        // Ack each configure, then attach the transparent buffer so the
        // surface is mapped and can receive pointer focus.
        for (i, ls) in layer_surfaces.iter().enumerate() {
            let serial = self
                .state
                .layer_serials
                .iter()
                .find(|(l, _)| l.id() == ls.id())
                .map(|(_, s)| *s);
            let Some(serial) = serial else { continue };
            ls.ack_configure(serial);
            surfaces[i].attach(Some(&buffers[i]), 0, 0);
            surfaces[i].commit();
        }
        self.state
            .probes
            .extend(indices.iter().copied().zip(surfaces.iter().cloned()));
        self.queue.roundtrip(&mut self.state).ok()?;
        // The enter arrives right after mapping; poll briefly instead of
        // blocking forever (a stationary pointer may need a roundtrip or two).
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
        while self.state.pointer_hit.is_none() && std::time::Instant::now() < deadline {
            let _ = self.queue.dispatch_pending(&mut self.state);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let hit = self.state.pointer_hit.take();
        // Tear the probes down again — they must not linger over the screen.
        for (_, s) in self.state.probes.drain(..) {
            s.destroy();
        }
        self.state.layer_serials.clear();
        for ls in layer_surfaces {
            ls.destroy();
        }
        for b in buffers {
            b.destroy();
        }
        let _ = self.queue.roundtrip(&mut self.state);
        hit
    }
}
