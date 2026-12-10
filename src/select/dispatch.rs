//! Wayland event dispatch for the selection overlay.

use super::{Error, Geo, State, to_global};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_region,
        wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
    },
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::{self, ZxdgOutputManagerV1},
    zxdg_output_v1::{self, ZxdgOutputV1},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::ZwlrLayerShellV1,
    zwlr_layer_surface_v1::{self, ZwlrLayerSurfaceV1},
};

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        match interface.as_str() {
            "wl_compositor" => {
                state.compositor = Some(registry.bind::<wl_compositor::WlCompositor, _, _>(
                    name,
                    4.min(version),
                    qh,
                    (),
                ));
            }
            "wl_shm" => {
                state.shm =
                    Some(registry.bind::<wl_shm::WlShm, _, _>(name, 1.min(version), qh, ()));
            }
            "wl_seat" => {
                let seat = registry.bind::<wl_seat::WlSeat, _, _>(name, 9.min(version), qh, ());
                state.seat = Some(seat);
            }
            "zwlr_layer_shell_v1" => {
                state.layer_shell =
                    Some(registry.bind::<ZwlrLayerShellV1, _, _>(name, 4.min(version), qh, ()));
            }
            "zxdg_output_manager_v1" => {
                state.xdg_manager =
                    Some(registry.bind::<ZxdgOutputManagerV1, _, _>(name, 3.min(version), qh, ()));
            }
            "wl_output" => {
                registry.bind::<wl_output::WlOutput, _, _>(name, 4.min(version), qh, ());
            }
            _ => {}
        }
    }
}
impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut entry = state.geo.iter_mut().find(|g| g.output.id() == output.id());
        if entry.is_none() {
            state.geo.push(Geo {
                output: output.clone(),
                mode_w: 0,
                mode_h: 0,
                scale: 1,
                log_x: 0,
                log_y: 0,
                ready: false,
            });
            entry = state.geo.last_mut();
        }
        let Some(g) = entry else { return };
        match event {
            wl_output::Event::Mode { width, height, .. } => {
                g.mode_w = width as u32;
                g.mode_h = height as u32;
            }
            wl_output::Event::Scale { factor } => g.scale = factor,
            wl_output::Event::Done => g.ready = true,
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputV1, ()> for State {
    fn event(
        state: &mut Self,
        xout: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some((idx, _)) = state.xdg_outputs.iter().find(|(_, x)| x.id() == xout.id()) else {
            return;
        };
        let Some(g) = state.geo.get_mut(*idx) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                g.log_x = x;
                g.log_y = y;
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_seat::Event::Capabilities { capabilities } = event else {
            return;
        };
        let WEnum::Value(cap) = capabilities else {
            return;
        };
        if state.pointer.is_none() && cap.bits() & (1 << 1) != 0 {
            state.pointer = Some(seat.get_pointer(qh, ()));
        }
        if state.keyboard.is_none() && cap.bits() & (1 << 0) != 0 {
            state.keyboard = Some(seat.get_keyboard(qh, ()));
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter { surface, .. } => {
                state.enter_idx = state
                    .outputs
                    .iter()
                    .position(|o| o.surface.id() == surface.id());
                state.cursor = None;
            }
            wl_pointer::Event::Leave { .. } => {
                state.enter_idx = None;
                state.cursor = None;
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                let Some(idx) = state.enter_idx else { return };
                let g = to_global(&state.outputs[idx], surface_x, surface_y);
                state.cursor = Some(g);
                if let Some((x, y, _, _)) = state.drag {
                    state.drag = Some((x, y, g.0 - x, g.1 - y));
                }
                state.mark_dirty();
            }
            wl_pointer::Event::Button {
                button,
                state: btn_state,
                ..
            } => {
                let pressed = btn_state == WEnum::Value(wl_pointer::ButtonState::Pressed);
                if !pressed || button != 0x110 {
                    return;
                }
                if state.drag.is_some() {
                    state.confirm();
                } else if let Some(c) = state.cursor {
                    state.drag = Some((c.0, c.1, 0.0, 0.0));
                }
                state.mark_dirty();
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let wl_keyboard::Event::Key {
            key,
            state: key_state,
            ..
        } = event
        else {
            return;
        };
        let pressed = key_state == WEnum::Value(wl_keyboard::KeyState::Pressed);
        if !pressed {
            return;
        }
        // Linux input event codes: 135 = Enter, 9 = Esc.
        if key == 135 {
            state.confirm();
        } else if key == 9 {
            state.done = Some(Err(Error::SelectionCancelled));
            for o in &mut state.outputs {
                o.layer.destroy();
                o.surface.destroy();
            }
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // The protocol forbids attaching a buffer before the initial
        // configure is acked.
        if let zwlr_layer_surface_v1::Event::Configure { serial, .. } = event
            && let Some(o) = state
                .outputs
                .iter_mut()
                .find(|o| o.layer.id() == layer.id())
        {
            o.layer.ack_configure(serial);
            o.dirty = true;
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        for o in &mut state.outputs {
            o.pending = false;
        }
    }
}

macro_rules! empty_dispatch {
    ($t:ty) => {
        impl Dispatch<$t, ()> for State {
            fn event(
                _: &mut Self,
                _: &$t,
                _: <$t as Proxy>::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
            }
        }
    };
}

empty_dispatch!(wl_compositor::WlCompositor);
empty_dispatch!(wl_shm::WlShm);
empty_dispatch!(wl_shm_pool::WlShmPool);
empty_dispatch!(wl_buffer::WlBuffer);
empty_dispatch!(wl_region::WlRegion);
empty_dispatch!(wl_surface::WlSurface);
empty_dispatch!(ZwlrLayerShellV1);
empty_dispatch!(zxdg_output_manager_v1::ZxdgOutputManagerV1);
