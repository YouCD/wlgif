//! Interactive region selection for the CLI, implemented directly with
//! wayland-client — no `slurp` subprocess.
//!
//! The technique mirrors the GUI overlay and the pointer probe: one
//! `zwlr_layer_shell_v1` surface per output on the overlay layer. Its buffer
//! is a dimming mask with a fully transparent hole where the selection is,
//! so the screen shows through undimmed inside the box (a better WYSIWYG
//! than slurp's frozen screenshot). Pointer motion maps surface-local
//! physical pixels to global logical coordinates; a drag followed by Enter
//! (or a second click) confirms, Esc cancels.
//!
//! Requires a layer-shell compositor (niri, sway, river, Hyprland, ...).
//! On others this returns an error and callers suggest `-g` or `--gui`.

use std::io::Write;
use std::os::fd::AsFd;

use wayland_client::{
    Connection, EventQueue, Proxy, QueueHandle,
    protocol::{
        wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm,
        wl_shm::Format, wl_shm_pool, wl_surface,
    },
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1, zxdg_output_v1::ZxdgOutputV1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

mod dispatch;
mod render;
use render::render;

use crate::error::Error;
use crate::region::Region;
use crate::screenshot::shm_file;

/// Selection in global logical coordinates: `(x, y, width, height)`.
type Sel = (f64, f64, f64, f64);

/// One output: geometry plus its selection surface.
struct Out {
    /// Global logical origin (`zxdg_output`).
    log_x: i32,
    log_y: i32,
    /// Physical mode size and integer scale factor (`wl_output`).
    mode_w: u32,
    mode_h: u32,
    scale: i32,
    surface: wl_surface::WlSurface,
    layer: ZwlrLayerSurfaceV1,
    /// Buffer attached and waiting for the compositor to release it.
    pending: bool,
    /// A newer selection wants this surface redrawn.
    dirty: bool,
    pool: Option<wl_shm_pool::WlShmPool>,
    buffer: Option<wl_buffer::WlBuffer>,
}

/// Output geometry as it arrives, before the selection surfaces exist.
#[derive(Clone)]
struct Geo {
    output: wl_output::WlOutput,
    mode_w: u32,
    mode_h: u32,
    scale: i32,
    log_x: i32,
    log_y: i32,
    ready: bool,
}

/// State for the selection event loop.
struct State {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<ZwlrLayerShellV1>,
    xdg_manager: Option<ZxdgOutputManagerV1>,
    geo: Vec<Geo>,
    xdg_outputs: Vec<(usize, ZxdgOutputV1)>,
    outputs: Vec<Out>,
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    /// Output the pointer is currently over.
    enter_idx: Option<usize>,
    cursor: Option<(f64, f64)>,
    drag: Option<Sel>,
    done: Option<std::result::Result<Region, Error>>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            compositor: None,
            shm: None,
            layer_shell: None,
            xdg_manager: None,
            geo: Vec::new(),
            xdg_outputs: Vec::new(),
            outputs: Vec::new(),
            seat: None,
            pointer: None,
            keyboard: None,
            enter_idx: None,
            cursor: None,
            drag: None,
            done: None,
        }
    }
}

/// Normalize a drag rect (any corner order); `None` for degenerate drags.
fn normalize(sel: Sel) -> Option<Region> {
    let (x0, y0, x1, y1) = (sel.0, sel.1, sel.0 + sel.2, sel.1 + sel.3);
    let x = x0.min(x1).floor();
    let y = y0.min(y1).floor();
    let w = (x0 - x1).abs().floor();
    let h = (y0 - y1).abs().floor();
    if w < 1.0 || h < 1.0 {
        return None;
    }
    Some(Region {
        x: x as u32,
        y: y as u32,
        width: w as u32,
        height: h as u32,
    })
}

/// Surface-local physical pixels -> global logical coordinates.
fn to_global(out: &Out, lx: f64, ly: f64) -> (f64, f64) {
    to_global_impl(out.log_x, out.log_y, out.scale, lx, ly)
}

fn to_global_impl(log_x: i32, log_y: i32, scale: i32, lx: f64, ly: f64) -> (f64, f64) {
    let scale = scale.max(1) as f64;
    (log_x as f64 + lx / scale, log_y as f64 + ly / scale)
}

impl State {
    fn mark_dirty(&mut self) {
        for o in &mut self.outputs {
            o.dirty = true;
        }
    }

    fn confirm(&mut self) {
        if let Some(sel) = self.drag
            && let Some(region) = normalize(sel)
        {
            self.done = Some(Ok(region));
            for o in &mut self.outputs {
                o.layer.destroy();
                o.surface.destroy();
            }
        }
    }
}

/// Create one overlay surface per output.
fn create_surfaces(state: &mut State, qh: &QueueHandle<State>) -> anyhow::Result<()> {
    let compositor = state
        .compositor
        .clone()
        .ok_or_else(|| anyhow::anyhow!("no wl_compositor"))?;
    let shell = state
        .layer_shell
        .clone()
        .ok_or_else(|| anyhow::anyhow!("no zwlr_layer_shell_v1"))?;
    let geos: Vec<Geo> = state
        .geo
        .iter()
        .filter(|g| g.ready && g.mode_w > 0 && g.mode_h > 0)
        .cloned()
        .collect();
    for g in geos {
        let surface = compositor.create_surface(qh, ());
        let layer = shell.get_layer_surface(
            &surface,
            Some(&g.output),
            Layer::Overlay,
            String::new(),
            qh,
            (),
        );
        // Explicit size: niri rejects a 0-width surface without left+right
        // anchors.
        layer.set_size(g.mode_w, g.mode_h);
        layer.set_anchor(Anchor::empty());
        if layer.version() >= 3 {
            // Exclusive: the selection is modal, Enter/Esc must reach us.
            layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        }
        let region = compositor.create_region(qh, ());
        region.add(0, 0, g.mode_w as i32, g.mode_h as i32);
        surface.set_input_region(Some(&region));
        region.destroy();
        surface.commit();
        state.outputs.push(Out {
            log_x: g.log_x,
            log_y: g.log_y,
            mode_w: g.mode_w,
            mode_h: g.mode_h,
            scale: g.scale,
            surface,
            layer,
            pending: false,
            dirty: true,
            pool: None,
            buffer: None,
        });
    }
    if state.outputs.is_empty() {
        anyhow::bail!("合成器没有报告任何输出");
    }
    Ok(())
}

/// Re-render and re-attach every dirty, non-pending output.
fn redraw(state: &mut State, qh: &QueueHandle<State>) {
    let Some(shm) = state.shm.clone() else { return };
    for i in 0..state.outputs.len() {
        let o = &mut state.outputs[i];
        if !o.dirty || o.pending {
            continue;
        }
        let mut buf = Vec::new();
        render(o, state.drag, state.cursor, &mut buf);
        let size = buf.len();
        let mut file = match shm_file(size) {
            Ok(f) => f,
            Err(_) => continue,
        };
        if file.write_all(&buf).is_err() {
            continue;
        }
        let pool = shm.create_pool(file.as_fd(), size as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            o.mode_w as i32,
            o.mode_h as i32,
            (o.mode_w * 4) as i32,
            Format::Argb8888,
            qh,
            (),
        );
        o.surface.attach(Some(&buffer), 0, 0);
        o.surface.commit();
        o.surface.frame(qh, ());
        o.pool = Some(pool);
        o.buffer = Some(buffer);
        o.pending = true;
        o.dirty = false;
    }
}

/// Run the selection overlay. Blocks until the user confirms or cancels.
pub fn select_interactive(quiet: bool) -> anyhow::Result<Region> {
    if !quiet {
        crate::output::status("Select a region");
    }
    let conn = Connection::connect_to_env()?;
    let mut queue: EventQueue<State> = conn.new_event_queue();
    let qh = queue.handle();
    let mut state = State::default();
    conn.display().get_registry(&qh, ());
    queue.roundtrip(&mut state)?;
    if state.layer_shell.is_none() {
        anyhow::bail!(
            "合成器不支持 zwlr_layer_shell，无法交互选择区域；请用 -g 指定区域或使用 --gui"
        );
    }
    // Logical geometry per output (zxdg_output), then the surfaces.
    if let Some(xdg) = state.xdg_manager.clone() {
        for (i, g) in state.geo.iter().enumerate() {
            let xout = xdg.get_xdg_output(&g.output, &qh, ());
            state.xdg_outputs.push((i, xout));
        }
        queue.roundtrip(&mut state)?;
    }
    queue.roundtrip(&mut state)?;
    create_surfaces(&mut state, &qh)?;
    queue.roundtrip(&mut state)?;
    while state.done.is_none() {
        queue.blocking_dispatch(&mut state)?;
        redraw(&mut state, &qh);
    }
    state.done.unwrap().map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_accepts_any_corner_order() {
        let r = normalize((100.0, 200.0, 300.0, 150.0)).unwrap();
        assert_eq!((r.x, r.y, r.width, r.height), (100, 200, 300, 150));
        let r = normalize((400.0, 350.0, -300.0, -150.0)).unwrap();
        assert_eq!((r.x, r.y, r.width, r.height), (100, 200, 300, 150));
    }

    #[test]
    fn normalize_rejects_degenerate_drags() {
        assert!(normalize((10.0, 10.0, 0.0, 0.0)).is_none());
        assert!(normalize((10.0, 10.0, 0.5, 0.5)).is_none());
    }

    #[test]
    fn to_global_applies_scale_and_origin() {
        // 1.25x scaled output at (2560, 0): 384x108 physical px -> 307.2x86.4
        let (x, y) = to_global_impl(2560, 0, 1, 384.0, 108.0);
        assert_eq!((x, y), (2560.0 + 384.0, 108.0));
        let (x, y) = to_global_impl(2560, 0, 2, 384.0, 108.0);
        assert_eq!((x, y), (2560.0 + 192.0, 54.0));
    }
}
