//! Wayland -> X11 drag and drop: satellite plays the XDND source for a Wayland drag that hovers
//! one of our X windows, and feeds the drop from the Wayland data offer.
use super::selection::WaylandIncrInfo;
use super::{XState, get_atom_name};
use crate::RealServerState;
use crate::server::dnd::DndEvent;
use log::{debug, warn};
use smithay_client_toolkit::data_device_manager::data_offer::DragOffer;
use std::time::{Duration, Instant};
use wayland_client::protocol::wl_data_device_manager::DndAction;
use xcb::{Xid, x};

const XDND_VERSION: u32 = 5;

struct Target {
    /// Window named in XDND messages.
    window: x::Window,
    /// Window the messages go to (differs when the target uses XdndProxy).
    dest: x::Window,
    version: u32,
}

struct WlDrag {
    offer: DragOffer,
    /// (Wayland source mime type, advertised X target atom).
    mimes: Vec<(String, x::Atom)>,
    toplevel: x::Window,
    pos: (i16, i16),
    target: Option<Target>,
    awaiting_status: bool,
    moved_while_waiting: bool,
    accepted: bool,
    dropped: bool,
    drop_deadline: Option<Instant>,
}

pub(super) struct Dnd {
    window: x::Window,
    drag: Option<WlDrag>,
    /// Outgoing X11 INCR transfer for the current drop, if any.
    incr: Option<WaylandIncrInfo>,
}

impl Dnd {
    pub fn new(connection: &xcb::Connection, root: x::Window) -> Self {
        let window = connection.generate_id();
        connection
            .send_and_check_request(&x::CreateWindow {
                wid: window,
                width: 1,
                height: 1,
                depth: 0,
                parent: root,
                x: 0,
                y: 0,
                border_width: 0,
                class: x::WindowClass::InputOnly,
                visual: x::COPY_FROM_PARENT,
                value_list: &[],
            })
            .expect("Couldn't create window for drag and drop");
        Self {
            window,
            drag: None,
            incr: None,
        }
    }
}

/// Build the XdndEnter data words for a list of advertised target atoms.
fn xdnd_enter_message(version: u32, types: &[x::Atom]) -> [u32; 4] {
    let more = (types.len() > 3) as u32;
    let t = |i: usize| types.get(i).map(|a| a.resource_id()).unwrap_or(0);
    [(version << 24) | more, t(0), t(1), t(2)]
}

/// X11 atom name used to advertise a Wayland MIME type.
pub(super) fn atom_name_for_mime(mime: &str) -> &str {
    match mime {
        "text/plain;charset=utf-8" | "UTF8_STRING" => "UTF8_STRING",
        "text/plain" | "TEXT" => "TEXT",
        other => other,
    }
}

/// Canonical Wayland MIME type for an X11 target atom name.
pub(super) fn mime_from_atom_name(name: &str) -> &str {
    match name {
        "UTF8_STRING" => "text/plain;charset=utf-8",
        "TEXT" => "text/plain",
        other => other,
    }
}

fn send_xdnd(
    connection: &xcb::Connection,
    source: x::Window,
    target: &Target,
    r#type: x::Atom,
    data: [u32; 4],
) {
    let event = x::ClientMessageEvent::new(
        target.window,
        r#type,
        x::ClientMessageData::Data32([source.resource_id(), data[0], data[1], data[2], data[3]]),
    );
    if let Err(e) = connection.send_and_check_request(&x::SendEvent {
        propagate: false,
        destination: x::SendEventDest::Window(target.dest),
        event_mask: x::EventMask::empty(),
        event: &event,
    }) {
        warn!("Failed to send XDND message: {e:?}");
    }
}

impl XState {
    fn intern(&self, name: &str) -> x::Atom {
        self.connection
            .wait_for_reply(self.connection.send_request(&x::InternAtom {
                only_if_exists: false,
                name: name.as_bytes(),
            }))
            .map(|r| r.atom())
            .unwrap_or(x::ATOM_NONE)
    }

    fn atom_from_mime(&self, mime: &str) -> x::Atom {
        let name = atom_name_for_mime(mime);
        if name == "UTF8_STRING" {
            self.atoms.utf8_string
        } else if name == "TEXT" {
            self.atoms.text
        } else {
            self.intern(name)
        }
    }

    fn mime_from_atom(&self, atom: x::Atom) -> Option<String> {
        if atom == x::ATOM_NONE {
            return None;
        }
        if atom == self.atoms.utf8_string {
            return Some("text/plain;charset=utf-8".to_string());
        }
        if atom == self.atoms.text {
            return Some("text/plain".to_string());
        }
        let name = get_atom_name(&self.connection, atom);
        if name.starts_with("ATOM_") {
            return None;
        }
        Some(mime_from_atom_name(&name).to_string())
    }

    fn get_u32_property(&self, window: x::Window, property: x::Atom) -> Option<u32> {
        let reply = self
            .connection
            .wait_for_reply(self.connection.send_request(&x::GetProperty {
                delete: false,
                window,
                property,
                r#type: x::ATOM_ANY,
                long_offset: 0,
                long_length: 1,
            }))
            .ok()?;
        if reply.r#type() == x::ATOM_NONE || reply.format() != 32 {
            return None;
        }
        reply.value::<u32>().first().copied()
    }

    /// Validated XdndProxy property: the proxy must point back to itself.
    fn xdnd_proxy_of(&self, window: x::Window) -> Option<x::Window> {
        let proxy = self
            .get_u32_property(window, self.atoms.xdnd_proxy)
            .map(<x::Window as xcb::XidNew>::new)
            .filter(|w| !w.is_none())?;
        let verify = self
            .get_u32_property(proxy, self.atoms.xdnd_proxy)
            .map(<x::Window as xcb::XidNew>::new);
        (verify == Some(proxy)).then_some(proxy)
    }

    fn xdnd_target_of(&self, window: x::Window) -> Option<Target> {
        let proxy = self.xdnd_proxy_of(window);
        let dest = proxy.unwrap_or(window);
        let version = self.get_u32_property(dest, self.atoms.xdnd_aware)?;
        Some(Target {
            window,
            dest,
            version: version.min(XDND_VERSION),
        })
    }

    /// Find an XdndAware window under the given root position, starting at our toplevel.
    fn find_xdnd_target(&self, toplevel: x::Window, _pos: (i16, i16)) -> Option<Target> {
        let mut window = toplevel;
        loop {
            if let Some(target) = self.xdnd_target_of(window) {
                return Some(target);
            }
            // Descend to the child window of `window` containing the pointer.
            let reply = self
                .connection
                .wait_for_reply(self.connection.send_request(&x::QueryPointer { window }))
                .ok()?;
            if !reply.same_screen() {
                return None;
            }
            let child = reply.child();
            if child.is_none() {
                return None;
            }
            window = child;
        }
    }

    fn send_position(&mut self) {
        let Some(drag) = &mut self.dnd.drag else {
            return;
        };
        let Some(target) = &drag.target else {
            return;
        };
        if drag.awaiting_status {
            drag.moved_while_waiting = true;
            return;
        }
        drag.awaiting_status = true;
        drag.moved_while_waiting = false;
        let (x, y) = drag.pos;
        let pos = ((x as u16 as u32) << 16) | y as u16 as u32;
        // Always copy: a "move" would let the Wayland source delete the user's file.
        let data = [
            0,
            pos,
            x::CURRENT_TIME,
            self.atoms.xdnd_action_copy.resource_id(),
        ];
        send_xdnd(
            &self.connection,
            self.dnd.window,
            target,
            self.atoms.xdnd_position,
            data,
        );
    }

    /// Point the drag at whatever X window is under it now; enter/leave as needed.
    fn retarget(&mut self, server_state: &RealServerState) {
        let Some(drag) = &self.dnd.drag else {
            return;
        };
        let new = self.find_xdnd_target(drag.toplevel, drag.pos);
        let same = match (&drag.target, &new) {
            (Some(a), Some(b)) => a.window == b.window,
            (None, None) => true,
            _ => false,
        };
        if !same {
            if let Some(old) = &drag.target {
                send_xdnd(
                    &self.connection,
                    self.dnd.window,
                    old,
                    self.atoms.xdnd_leave,
                    [0; 4],
                );
            }
            if let Some(target) = &new {
                let types: Vec<x::Atom> = drag.mimes.iter().map(|(_, a)| *a).collect();
                debug!(
                    "XDND enter {:?} (version {})",
                    target.window, target.version
                );
                send_xdnd(
                    &self.connection,
                    self.dnd.window,
                    target,
                    self.atoms.xdnd_enter,
                    xdnd_enter_message(target.version, &types),
                );
            }
            let drag = self.dnd.drag.as_mut().unwrap();
            drag.target = new;
            drag.awaiting_status = false;
            if drag.accepted {
                drag.accepted = false;
                drag.offer.accept_mime_type(drag.offer.serial, None);
                server_state.flush_wayland();
            }
        }
        self.send_position();
    }

    fn end_drag(&mut self) {
        self.dnd.incr = None;
        if let Some(drag) = self.dnd.drag.take() {
            drag.offer.destroy();
        }
    }

    pub(crate) fn handle_wl_dnd(&mut self, server_state: &mut RealServerState) {
        for event in server_state.take_dnd_events() {
            match event {
                DndEvent::Enter {
                    offer,
                    window,
                    x,
                    y,
                } => {
                    self.end_drag();
                    let offer_mimes = offer.with_mime_types(|m| m.to_vec());
                    let mut mimes: Vec<(String, x::Atom)> = Vec::new();
                    let push = |mime: &str, atom: x::Atom, list: &mut Vec<(String, x::Atom)>| {
                        if atom != x::ATOM_NONE && !list.iter().any(|(_, a)| *a == atom) {
                            list.push((mime.to_string(), atom));
                        }
                    };
                    for mime in &offer_mimes {
                        let atom = self.atom_from_mime(mime);
                        push(mime, atom, &mut mimes);
                        // Also advertise the literal MIME atom; some X clients hardcode it.
                        if mime == "text/plain;charset=utf-8" {
                            let literal = self.intern(mime);
                            push(mime, literal, &mut mimes);
                        } else if mime == "text/plain" {
                            let literal = self.intern(mime);
                            push(mime, literal, &mut mimes);
                        }
                    }
                    if !mimes.is_empty() {
                        // Put the likely payload first: X targets often look at the first types only.
                        if let Some(i) = mimes.iter().position(|(m, _)| m == "text/uri-list") {
                            mimes.swap(0, i);
                        }
                    }
                    self.dnd.incr = None;
                    let types: Vec<x::Atom> = mimes.iter().map(|(_, a)| *a).collect();
                    let _ = self.connection.send_and_check_request(&x::ChangeProperty {
                        mode: x::PropMode::Replace,
                        window: self.dnd.window,
                        property: self.atoms.xdnd_type_list,
                        r#type: x::ATOM_ATOM,
                        data: &types,
                    });
                    let _ = self
                        .connection
                        .send_and_check_request(&x::SetSelectionOwner {
                            owner: self.dnd.window,
                            selection: self.atoms.xdnd_selection,
                            time: x::CURRENT_TIME,
                        });
                    debug!("Wayland drag entered {window:?} at {x},{y}");
                    self.dnd.drag = Some(WlDrag {
                        offer,
                        mimes,
                        toplevel: window,
                        pos: (x, y),
                        target: None,
                        awaiting_status: false,
                        moved_while_waiting: false,
                        accepted: false,
                        dropped: false,
                        drop_deadline: None,
                    });
                    self.retarget(server_state);
                }
                DndEvent::Motion { x, y } => {
                    if let Some(drag) = self.dnd.drag.as_mut().filter(|d| !d.dropped) {
                        drag.pos = (x, y);
                        self.retarget(server_state);
                    }
                }
                DndEvent::Leave => {
                    if let Some(drag) = self.dnd.drag.as_ref().filter(|d| !d.dropped) {
                        if let Some(target) = &drag.target {
                            send_xdnd(
                                &self.connection,
                                self.dnd.window,
                                target,
                                self.atoms.xdnd_leave,
                                [0; 4],
                            );
                        }
                        self.end_drag();
                    }
                }
                DndEvent::Drop(offer) => {
                    let Some(drag) = &mut self.dnd.drag else {
                        offer.destroy();
                        continue;
                    };
                    // The drop snapshot of the offer is the one that may still receive data.
                    drag.offer = offer;
                    drag.dropped = true;
                    drag.drop_deadline = Some(Instant::now() + Duration::from_secs(5));
                    match &drag.target {
                        Some(target) if drag.accepted => {
                            debug!("XDND drop on {:?}", target.window);
                            send_xdnd(
                                &self.connection,
                                self.dnd.window,
                                target,
                                self.atoms.xdnd_drop,
                                [0, x::CURRENT_TIME, 0, 0],
                            );
                        }
                        target => {
                            if let Some(target) = target {
                                send_xdnd(
                                    &self.connection,
                                    self.dnd.window,
                                    target,
                                    self.atoms.xdnd_leave,
                                    [0; 4],
                                );
                            }
                            self.end_drag();
                        }
                    }
                }
            }
        }
        server_state.flush_wayland();
    }

    /// XDND replies from the target and data requests for XdndSelection.
    pub(super) fn handle_dnd_event(
        &mut self,
        event: &xcb::Event,
        server_state: &mut RealServerState,
    ) -> bool {
        match event {
            xcb::Event::X(x::Event::ClientMessage(e)) if e.window() == self.dnd.window => {
                let x::ClientMessageData::Data32(data) = e.data() else {
                    return true;
                };
                let Some(drag) = &mut self.dnd.drag else {
                    return true;
                };
                if drag.target.as_ref().map(|t| t.window.resource_id()) != Some(data[0]) {
                    return true;
                }
                if e.r#type() == self.atoms.xdnd_status {
                    let accepted = data[1] & 1 != 0;
                    drag.awaiting_status = false;
                    if accepted != drag.accepted && !drag.dropped {
                        drag.accepted = accepted;
                        let mime = accepted.then(|| drag.mimes[0].0.clone());
                        debug!("XDND target accepts: {mime:?}");
                        drag.offer.accept_mime_type(drag.offer.serial, mime);
                        drag.offer.set_actions(
                            if accepted {
                                DndAction::Copy
                            } else {
                                DndAction::empty()
                            },
                            DndAction::Copy,
                        );
                    }
                    if drag.moved_while_waiting && !drag.dropped {
                        self.send_position();
                    }
                } else if e.r#type() == self.atoms.xdnd_finished {
                    debug!("XDND finished");
                    if drag.dropped {
                        drag.offer.finish();
                    }
                    self.end_drag();
                }
                server_state.flush_wayland();
                true
            }
            xcb::Event::X(x::Event::SelectionRequest(e))
                if e.selection() == self.atoms.xdnd_selection =>
            {
                let property = self.convert_dnd(e, server_state);
                if let Err(err) = self.connection.send_and_check_request(&x::SendEvent {
                    propagate: false,
                    destination: x::SendEventDest::Window(e.requestor()),
                    event_mask: x::EventMask::empty(),
                    event: &x::SelectionNotifyEvent::new(
                        e.time(),
                        e.requestor(),
                        e.selection(),
                        e.target(),
                        property,
                    ),
                }) {
                    warn!("Failed to answer XdndSelection request: {err:?}");
                }
                true
            }
            xcb::Event::X(x::Event::SelectionClear(e))
                if e.selection() == self.atoms.xdnd_selection =>
            {
                true
            }
            xcb::Event::X(x::Event::SelectionNotify(e))
                if e.selection() == self.atoms.xdnd_selection =>
            {
                if e.property() == x::ATOM_NONE {
                    debug!("XDND selection conversion was refused");
                }
                true
            }
            _ => false,
        }
    }

    /// Drop a drag whose XDND target never sent XdndFinished after the drop.
    pub(super) fn handle_dnd_timeouts(&mut self) {
        let expired = self
            .dnd
            .drag
            .as_ref()
            .is_some_and(|d| d.drop_deadline.is_some_and(|t| Instant::now() >= t));
        if expired {
            warn!("XDND target timed out after drop; ending drag");
            self.end_drag();
        }
    }

    /// Next timeout so the main loop does not block past a pending DnD deadline.
    pub(crate) fn dnd_poll_timeout(&self) -> Option<Duration> {
        let deadline = self
            .dnd
            .drag
            .as_ref()
            .and_then(|d| d.drop_deadline)
            .or_else(|| self.dnd.incr.as_ref().and_then(|i| i.deadline()));
        deadline.map(|d| d.saturating_duration_since(Instant::now()))
    }

    /// Progress an outgoing XDND INCR transfer on PropertyNotify(Delete).
    pub(super) fn handle_dnd_property_change(&mut self, event: &x::PropertyNotifyEvent) -> bool {
        if event.state() != x::Property::Delete {
            return false;
        }
        let Some(incr) = self.dnd.incr.as_mut() else {
            return false;
        };
        if !incr.check_for_incr(event, &self.connection) {
            return false;
        }
        if incr.is_done() {
            self.dnd.incr = None;
        }
        true
    }

    pub(super) fn handle_dnd_incr_timeout(&mut self) {
        if self.dnd.incr.as_ref().is_some_and(|i| i.timed_out()) {
            warn!("XDND selection INCR transfer timed out");
            self.dnd.incr = None;
        }
    }

    fn convert_dnd(
        &mut self,
        e: &x::SelectionRequestEvent,
        server_state: &RealServerState,
    ) -> x::Atom {
        let Some(drag) = &self.dnd.drag else {
            return x::ATOM_NONE;
        };
        let property = if e.property() == x::ATOM_NONE {
            e.target()
        } else {
            e.property()
        };
        let write = |r#type: x::Atom, data: &[u8]| {
            self.connection.send_and_check_request(&x::ChangeProperty {
                mode: x::PropMode::Replace,
                window: e.requestor(),
                property,
                r#type,
                data,
            })
        };
        if e.target() == self.atoms.targets {
            let mut atoms: Vec<x::Atom> = drag.mimes.iter().map(|(_, a)| *a).collect();
            if !atoms.contains(&self.atoms.targets) {
                atoms.push(self.atoms.targets);
            }
            match self.connection.send_and_check_request(&x::ChangeProperty {
                mode: x::PropMode::Replace,
                window: e.requestor(),
                property,
                r#type: x::ATOM_ATOM,
                data: &atoms,
            }) {
                Ok(()) => property,
                Err(err) => {
                    warn!("Failed to write XDND target list: {err:?}");
                    x::ATOM_NONE
                }
            }
        } else if let Some((mime, _)) = drag.mimes.iter().find(|(_, a)| *a == e.target()) {
            let data = server_state.receive_dnd(&drag.offer, mime.clone());
            if data.len() > self.max_req_bytes {
                match WaylandIncrInfo::start(
                    &self.connection,
                    e.requestor(),
                    property,
                    e.target(),
                    self.atoms.incr,
                    data,
                    self.max_req_bytes,
                ) {
                    Ok(incr) => {
                        self.dnd.incr = Some(incr);
                        debug!(
                            "beginning incr for {}",
                            get_atom_name(&self.connection, e.target())
                        );
                        property
                    }
                    Err(err) => {
                        warn!("Failed to start XDND INCR transfer: {err:?}");
                        x::ATOM_NONE
                    }
                }
            } else {
                match write(e.target(), &data) {
                    Ok(()) => property,
                    Err(err) => {
                        warn!("Failed to write dropped data: {err:?}");
                        x::ATOM_NONE
                    }
                }
            }
        } else {
            debug!(
                "refusing XDND conversion to {}",
                get_atom_name(&self.connection, e.target())
            );
            x::ATOM_NONE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xcb::XidNew;

    #[test]
    fn mime_atom_mapping() {
        assert_eq!(
            atom_name_for_mime("text/plain;charset=utf-8"),
            "UTF8_STRING"
        );
        assert_eq!(atom_name_for_mime("text/plain"), "TEXT");
        assert_eq!(atom_name_for_mime("text/uri-list"), "text/uri-list");
        assert_eq!(atom_name_for_mime("image/png"), "image/png");
        assert_eq!(atom_name_for_mime("image/jpeg"), "image/jpeg");
        assert_eq!(
            mime_from_atom_name("UTF8_STRING"),
            "text/plain;charset=utf-8"
        );
        assert_eq!(mime_from_atom_name("TEXT"), "text/plain");
        assert_eq!(mime_from_atom_name("text/uri-list"), "text/uri-list");
        assert_eq!(mime_from_atom_name("image/png"), "image/png");
    }

    #[test]
    fn enter_message_flags_more_types() {
        let types: Vec<x::Atom> = (0..2).map(|i| x::Atom::new(0x100 + i)).collect();
        assert_eq!(xdnd_enter_message(5, &types), [5 << 24, 0x100, 0x101, 0]);
        let types: Vec<x::Atom> = (0..5).map(|i| x::Atom::new(0x100 + i)).collect();
        assert_eq!(
            xdnd_enter_message(3, &types),
            [(3 << 24) | 1, 0x100, 0x101, 0x102]
        );
    }
}
