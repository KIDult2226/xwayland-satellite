use super::InnerServerState;
use super::WindowData;
use super::clientside::WlDndEvent;
use super::event::SurfaceScaleFactor;
use crate::X11Selection;
use hecs::Entity;
use log::{debug, warn};
use rustix::event::{PollFd, PollFlags, poll};
use smithay_client_toolkit::data_device_manager::ReadPipe;
use smithay_client_toolkit::data_device_manager::data_offer::DragOffer;
use std::io::Read;
use wayland_client::Proxy;
use wayland_client::protocol::wl_data_device_manager::DndAction;
use xcb::x;

/// Serial and surface of the most recent pointer/touch press, used to start a Wayland drag
/// when an X11 client begins an XDND drag.
#[derive(Clone)]
pub(crate) struct LastPress {
    pub serial: u32,
    pub surface: wayland_client::protocol::wl_surface::WlSurface,
    pub entity: Entity,
    pub seat: Option<wayland_client::protocol::wl_seat::WlSeat>,
    pub touch: bool,
    pub touch_id: Option<i32>,
}

/// A Wayland drag over one of our X windows, in X root coordinates.
pub enum DndEvent {
    Enter {
        offer: DragOffer,
        window: x::Window,
        x: i16,
        y: i16,
    },
    Motion {
        x: i16,
        y: i16,
    },
    Leave,
    Drop(DragOffer),
    /// Events from our own wl_data_source while an X11 drag is active.
    SourceTarget(Option<String>),
    SourceCancelled,
    SourceDropped,
    SourceFinished,
    SourceAction(DndAction),
    /// Our Wayland drag source hovering one of our own Xwayland windows (X11 target).
    LocalEnter {
        window: x::Window,
        x: i16,
        y: i16,
    },
    LocalMotion {
        window: x::Window,
        x: i16,
        y: i16,
    },
    LocalLeave,
    LocalDrop,
}

/// Read a Wayland transfer to the end, giving up if the source goes quiet: a stuck source
/// must not freeze every X client.
pub(crate) fn read_pipe(mut pipe: ReadPipe) -> Vec<u8> {
    let mut data = Vec::new();
    let mut buf = [0; 65536];
    loop {
        let mut fds = [PollFd::new(&pipe, PollFlags::IN)];
        match poll(&mut fds, Some(&crate::timespec_from_millis(2000))) {
            Ok(0) => {
                warn!("Wayland data source timed out after {} bytes", data.len());
                break;
            }
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => {
                warn!("Failed polling Wayland data source: {e}");
                break;
            }
        }
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => data.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => {
                warn!("Failed reading Wayland data source: {e}");
                break;
            }
        }
    }
    data
}

impl<S: X11Selection> InnerServerState<S> {
    fn dnd_root_pos(&self, entity: Entity, x: f64, y: f64) -> Option<(x::Window, i16, i16)> {
        let mut query = self
            .world
            .query_one::<(&x::Window, &WindowData, &SurfaceScaleFactor)>(entity)
            .ok()?;
        let (window, data, scale) = query.get()?;
        let dims = &data.attrs.dims;
        Some((
            *window,
            dims.x.saturating_add((x * scale.0) as i16),
            dims.y.saturating_add((y * scale.0) as i16),
        ))
    }

    pub(crate) fn take_dnd_events(&mut self) -> Vec<DndEvent> {
        let mut out = Vec::new();
        for event in std::mem::take(&mut self.world.dnd) {
            match event {
                WlDndEvent::Enter(offer) => {
                    // Decoration surfaces carry no Entity: they are no drop target.
                    self.dnd_surface = offer.surface.data::<Entity>().copied();
                    match self
                        .dnd_surface
                        .and_then(|e| self.dnd_root_pos(e, offer.x, offer.y))
                    {
                        Some((window, x, y)) => out.push(DndEvent::Enter {
                            offer,
                            window,
                            x,
                            y,
                        }),
                        None => self.dnd_surface = None,
                    }
                }
                WlDndEvent::Motion(x, y) => {
                    if let Some((_, x, y)) =
                        self.dnd_surface.and_then(|e| self.dnd_root_pos(e, x, y))
                    {
                        out.push(DndEvent::Motion { x, y });
                    }
                }
                WlDndEvent::Leave => {
                    if self.dnd_surface.take().is_some() {
                        out.push(DndEvent::Leave);
                    }
                }
                WlDndEvent::Drop(offer) => {
                    if self.dnd_surface.is_some() {
                        out.push(DndEvent::Drop(offer));
                    }
                }
                WlDndEvent::LocalEnter { surface, x, y } => {
                    // The X11 drag source's own Xwayland surface also receives
                    // local drag enter events; it is not a drop target.
                    if surface.is_some() && surface == self.last_press.as_ref().map(|p| p.entity) {
                        self.x11_dnd_surface = None;
                        continue;
                    }
                    self.x11_dnd_surface = surface;
                    if let Some((window, x, y)) = self
                        .x11_dnd_surface
                        .and_then(|e| self.dnd_root_pos(e, x, y))
                    {
                        out.push(DndEvent::LocalEnter { window, x, y });
                    }
                }
                WlDndEvent::LocalMotion(x, y) => {
                    if let Some((window, x, y)) = self
                        .x11_dnd_surface
                        .and_then(|e| self.dnd_root_pos(e, x, y))
                    {
                        out.push(DndEvent::LocalMotion { window, x, y });
                    }
                }
                WlDndEvent::LocalLeave => {
                    if self.x11_dnd_surface.take().is_some() {
                        out.push(DndEvent::LocalLeave);
                    }
                }
                WlDndEvent::LocalDrop => {
                    if self.x11_dnd_surface.take().is_some() {
                        out.push(DndEvent::LocalDrop);
                    }
                }
            }
        }
        let state = &mut self.world.x11_dnd;
        if let Some(target) = state.target.take() {
            out.push(DndEvent::SourceTarget(target));
        }
        if let Some(action) = state.action.take() {
            out.push(DndEvent::SourceAction(action));
        }
        let dropped = std::mem::take(&mut state.dropped);
        let cancelled = std::mem::take(&mut state.cancelled);
        let finished = std::mem::take(&mut state.finished);
        // `dnd_drop_performed` only records the physical release; a rejected
        // drop can still deliver `cancelled` in the same batch. Keep both, in
        // order, and process cancel before finish so a same-batch cancel is
        // never turned into a false success.
        if dropped {
            out.push(DndEvent::SourceDropped);
        }
        if cancelled {
            out.push(DndEvent::SourceCancelled);
        }
        if finished {
            out.push(DndEvent::SourceFinished);
        }
        out
    }

    pub(crate) fn start_x11_dnd(
        &mut self,
        mimes: Vec<String>,
        selection: std::rc::Weak<S>,
    ) -> Option<(bool, u32)> {
        let Some(press) = self.last_press.clone() else {
            warn!("Cannot start Wayland drag for X11 source: no recent pointer/touch press");
            return None;
        };
        if let Some(seat) = &press.seat {
            debug!(
                "using press serial {} from seat {:?}",
                press.serial,
                seat.id()
            );
        }
        let Some(source) = self.selection_states.start_dnd_source(
            &self.qh,
            mimes,
            press.serial,
            &press.surface,
            selection,
        ) else {
            warn!("Could not start Wayland drag: data device unavailable");
            return None;
        };
        self.world.x11_dnd_source = Some(source);
        self.world.x11_dnd = Default::default();
        self.world.local_dnd = false;
        self.x11_dnd_surface = None;
        debug!(
            "started Wayland drag source (serial {}, touch {})",
            press.serial, press.touch
        );
        Some((press.touch, press.serial))
    }

    pub(crate) fn end_x11_dnd(&mut self) {
        if self.world.x11_dnd_source.take().is_some() {
            debug!("ended Wayland drag source");
        }
        self.selection_states.end_dnd_source();
        self.world.x11_dnd = Default::default();
        self.world.local_dnd = false;
        self.x11_dnd_surface = None;
    }

    pub(crate) fn receive_dnd(&self, offer: &DragOffer, mime: String) -> Vec<u8> {
        match offer.receive(mime) {
            Ok(pipe) => {
                self.flush_wayland();
                read_pipe(pipe)
            }
            Err(e) => {
                warn!("Could not receive dropped data: {e}");
                Vec::new()
            }
        }
    }

    pub(crate) fn flush_wayland(&self) {
        if let Err(e) = self.queue.flush() {
            warn!("Failed to flush Wayland requests: {e}");
        }
    }
}
