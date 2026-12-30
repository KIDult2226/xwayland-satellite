//! Wayland -> X11 drag and drop: satellite plays the XDND source for a Wayland drag that hovers
//! one of our X windows, and feeds the drop from the Wayland data offer.
use super::selection::{Selection, WaylandIncrInfo};
use super::{XState, get_atom_name};
use crate::RealServerState;
use crate::server::dnd::DndEvent;
use log::{debug, warn};
use smithay_client_toolkit::data_device_manager::data_offer::DragOffer;
use std::rc::Rc;
use std::time::{Duration, Instant};
use wayland_client::protocol::wl_data_device_manager::DndAction;
use xcb::{Raw, Xid, XidNew, x};

const XDND_VERSION: u32 = 5;
/// X11 keysym for Escape (XK_Escape).
const XK_ESCAPE: u32 = 0xff1b;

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
    offer_actions_sent: bool,
    dropped: bool,
    drop_deadline: Option<Instant>,
}

/// An active X11 drag source (X11 -> Wayland), seen through our XDND proxy window.
struct X11Source {
    /// XdndSelection owner from XFixes. XDND defines the source window as the
    /// XdndSelection owner; GTK uses the same window for both.
    owner: x::Window,
    /// Whether the Wayland drag was started from a touch press.
    touch: bool,
    /// Serial of the Wayland press that started this drag (for same-gesture checks).
    press_serial: Option<u32>,
    /// Synthetic release was already sent to the X11 source for this drag.
    synthetic_release_sent: bool,
    /// The Wayland drag reported a drop, so the physical release was consumed
    /// by the Wayland DnD grab rather than delivered to the X11 source.
    release_consumed: bool,
    /// TARGETS list returned by the X11 selection owner, used if XdndEnter omits types.
    targets_atoms: Option<Vec<x::Atom>>,
    version: u32,
    /// (Wayland MIME, source X11 target atom)
    mimes: Vec<(String, x::Atom)>,
    selection: Option<Rc<Selection>>,
    timestamp: u32,
    last_pos: (i16, i16),
    last_action: x::Atom,
    entered: bool,
    dropped: bool,
    wayland_started: bool,
    wayland_accepted: bool,
    wayland_dropped: bool,
    wayland_finished: bool,
    deadline: Option<Instant>,
}

impl X11Source {
    fn target_window(&self) -> x::Window {
        self.owner
    }

    fn matches_sender(&self, window: x::Window) -> bool {
        window != x::WINDOW_NONE && window == self.owner
    }
}

/// An X11 target we are forwarding an X11-originated drag to (drag over an X11 window).
struct ForwardedTarget {
    window: x::Window,
    dest: x::Window,
    version: u32,
    awaiting_status: bool,
    moved_while_waiting: bool,
    accepted: bool,
    dropped: bool,
    pos: (i16, i16),
}

pub(super) struct Dnd {
    window: x::Window,
    drag: Option<WlDrag>,
    /// Outgoing X11 INCR transfer for the current W->X drop, if any.
    incr: Option<WaylandIncrInfo>,
    /// Fullscreen XdndAware proxy used to intercept X11-originated drags.
    proxy: Option<x::Window>,
    /// Requestor window for XdndSelection conversions when serving X11 data to Wayland.
    x11_window: x::Window,
    x11_source: Option<X11Source>,
    x11_target: Option<ForwardedTarget>,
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
        let x11_window = connection.generate_id();
        connection
            .send_and_check_request(&x::CreateWindow {
                wid: x11_window,
                width: 1,
                height: 1,
                depth: 0,
                parent: root,
                x: 0,
                y: 0,
                border_width: 0,
                class: x::WindowClass::InputOnly,
                visual: x::COPY_FROM_PARENT,
                value_list: &[x::Cw::EventMask(x::EventMask::PROPERTY_CHANGE)],
            })
            .expect("Couldn't create XDND selection window");
        Self {
            window,
            drag: None,
            incr: None,
            proxy: None,
            x11_window,
            x11_source: None,
            x11_target: None,
        }
    }

    pub(super) fn is_internal_window(&self, window: x::Window) -> bool {
        window == self.window || window == self.x11_window || self.proxy == Some(window)
    }
}

/// Build the XdndEnter data words for a list of advertised target atoms.
fn xdnd_enter_message(version: u32, types: &[x::Atom]) -> [u32; 4] {
    let more = (types.len() > 3) as u32;
    let t = |i: usize| types.get(i).map(|a| a.resource_id()).unwrap_or(0);
    [(version << 24) | more, t(0), t(1), t(2)]
}

/// Payload words passed to `send_xdnd` for XdndDrop: `send_xdnd` prepends the
/// source XID as data.l[0], so data.l[1] is reserved and data.l[2] is the
/// timestamp here.
fn xdnd_drop_message(timestamp: u32) -> [u32; 4] {
    [0, timestamp, 0, 0]
}

/// XdndFinished data: a rejected drop (v5) must carry action None.
fn xdnd_finished_message(target: u32, success: bool, action: x::Atom) -> [u32; 5] {
    let action = if success { action.resource_id() } else { 0 };
    [target, u32::from(success), action, 0, 0]
}

/// A source version is usable only if the target supports it (2..=5 here);
/// XDND says to ignore a source announcing a higher version than we support.
fn accept_source_version(version: u32) -> Option<u32> {
    (2..=XDND_VERSION).contains(&version).then_some(version)
}

/// Build a ButtonRelease event. xcb 1.7.1 aliases `ButtonReleaseEvent` to
/// `ButtonPressEvent` and only generates the opcode-4 constructor, so the
/// identical wire layout needs its response type byte patched to opcode 5.
fn button_release_event(
    root: x::Window,
    window: x::Window,
    root_x: i16,
    root_y: i16,
    state: x::KeyButMask,
) -> x::ButtonReleaseEvent {
    let event = x::ButtonPressEvent::new(
        1,
        x::CURRENT_TIME,
        root,
        window,
        x::WINDOW_NONE,
        root_x,
        root_y,
        0,
        0,
        state,
        true,
    );
    // SAFETY: `x::ButtonReleaseEvent` is a type alias for `ButtonPressEvent`;
    // both are a fixed 32-byte event whose first byte is the response type.
    unsafe {
        *(event.as_raw() as *mut u8) = 5;
    }
    event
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

/// Add the conventional `text/plain` alias for a genuinely UTF-8 text
/// X11 target when the source does not already provide a `text/plain` atom.
/// The alias points at the same X atom so the data stays UTF-8.
fn plain_text_alias_atom(mimes: &[(String, x::Atom)]) -> Option<x::Atom> {
    if mimes.iter().any(|(mime, _)| mime == "text/plain") {
        return None;
    }
    mimes
        .iter()
        .find(|(mime, _)| mime == "text/plain;charset=utf-8")
        .map(|(_, atom)| *atom)
}

/// X11 target atoms for an XDND source, without duplicate atoms.
fn unique_source_atoms(mimes: &[(String, x::Atom)]) -> Vec<x::Atom> {
    let mut atoms = Vec::new();
    for (_, atom) in mimes {
        if !atoms.contains(atom) {
            atoms.push(*atom);
        }
    }
    atoms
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
        if name.starts_with("ATOM_") || name == "DELETE" {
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
            let _ = self
                .connection
                .send_and_check_request(&x::SetSelectionOwner {
                    owner: x::WINDOW_NONE,
                    selection: self.atoms.xdnd_selection,
                    time: x::CURRENT_TIME,
                });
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
                        offer_actions_sent: false,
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
                                xdnd_drop_message(x::CURRENT_TIME),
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
                DndEvent::SourceTarget(target) => self.handle_source_target(target),
                DndEvent::SourceCancelled => self.handle_source_cancelled(server_state),
                DndEvent::SourceDropped => self.handle_source_dropped(),
                DndEvent::SourceFinished => self.handle_source_finished(server_state),
                DndEvent::SourceAction(action) => {
                    debug!("Wayland target action: {action:?}");
                }
                DndEvent::LocalEnter { window, x, y } => self.handle_local_position(window, (x, y)),
                DndEvent::LocalMotion { window, x, y } => {
                    self.handle_local_position(window, (x, y));
                }
                DndEvent::LocalLeave => self.handle_local_leave(),
                DndEvent::LocalDrop => self.handle_local_drop(server_state),
            }
        }
        server_state.flush_wayland();
    }

    fn ensure_xdnd_proxy(&mut self) -> Option<x::Window> {
        if let Some(proxy) = self.dnd.proxy {
            let _ = self
                .connection
                .send_and_check_request(&x::MapWindow { window: proxy });
            let _ = self.connection.send_and_check_request(&x::ConfigureWindow {
                window: proxy,
                value_list: &[x::ConfigWindow::StackMode(x::StackMode::Above)],
            });
            return Some(proxy);
        }
        let (width, height) = {
            let screen = self.connection.get_setup().roots().next()?;
            let w = screen.width_in_pixels();
            let h = screen.height_in_pixels();
            // Xwayland may report a 0x0 screen when no output is connected yet.
            if w == 0 || h == 0 {
                (32767, 32767)
            } else {
                (w, h)
            }
        };
        let proxy = self.connection.generate_id();
        if let Err(e) = self.connection.send_and_check_request(&x::CreateWindow {
            wid: proxy,
            width,
            height,
            depth: 0,
            parent: self.root,
            x: 0,
            y: 0,
            border_width: 0,
            class: x::WindowClass::InputOutput,
            visual: x::COPY_FROM_PARENT,
            value_list: &[x::Cw::OverrideRedirect(true)],
        }) {
            warn!("Failed to create XDND proxy window: {e:?}");
            return None;
        }
        if let Err(e) = self.connection.send_and_check_request(&x::ChangeProperty {
            mode: x::PropMode::Replace,
            window: proxy,
            property: self.atoms.xdnd_aware,
            r#type: x::ATOM_ATOM,
            data: &[XDND_VERSION],
        }) {
            warn!("Failed to set XdndAware on proxy: {e:?}");
            return None;
        }
        self.dnd.proxy = Some(proxy);
        if let Err(e) = self
            .connection
            .send_and_check_request(&x::MapWindow { window: proxy })
        {
            warn!("Failed to map XDND proxy: {e:?}");
            return None;
        }
        let _ = self.connection.send_and_check_request(&x::ConfigureWindow {
            window: proxy,
            value_list: &[x::ConfigWindow::StackMode(x::StackMode::Above)],
        });
        debug!("mapped XDND proxy window {proxy:?}");
        Some(proxy)
    }

    fn unmap_xdnd_proxy(&mut self) {
        if let Some(proxy) = self.dnd.proxy {
            let _ = self
                .connection
                .send_and_check_request(&x::UnmapWindow { window: proxy });
        }
    }

    fn send_xdnd_message(&self, destination: x::Window, r#type: x::Atom, data: [u32; 5]) {
        let event =
            x::ClientMessageEvent::new(destination, r#type, x::ClientMessageData::Data32(data));
        if let Err(e) = self.connection.send_and_check_request(&x::SendEvent {
            propagate: false,
            destination: x::SendEventDest::Window(destination),
            event_mask: x::EventMask::empty(),
            event: &event,
        }) {
            warn!("Failed to send XDND message: {e:?}");
        }
    }

    fn send_source_status(&mut self) {
        let (Some(source), Some(proxy)) = (self.dnd.x11_source.as_ref(), self.dnd.proxy) else {
            return;
        };
        if !source.entered && source.last_pos == (0, 0) {
            return;
        }
        let accepted = if let Some(target) = &self.dnd.x11_target {
            target.accepted
        } else {
            source.wayland_accepted || (source.wayland_started && !source.wayland_dropped)
        };
        let destination = source.target_window();
        let flags = 2 | u32::from(accepted);
        let action = if accepted {
            self.atoms.xdnd_action_copy.resource_id()
        } else {
            0
        };
        self.send_xdnd_message(
            destination,
            self.atoms.xdnd_status,
            [proxy.resource_id(), flags, 0, 0, action],
        );
    }

    fn x11_pointer_state(&self) -> Option<(x::KeyButMask, x::Window, i16, i16)> {
        let window = self.dnd.proxy.unwrap_or(self.dnd.window);
        let reply = self
            .connection
            .wait_for_reply(self.connection.send_request(&x::QueryPointer { window }))
            .ok()?;
        Some((reply.mask(), reply.root(), reply.root_x(), reply.root_y()))
    }

    /// Send one synthetic motion directly to the X11 drag source. This lets a
    /// source that already consumed its motion events before the proxy mapped
    /// discover the proxy as its XDND destination and establish an action.
    fn send_synthetic_motion(&mut self) {
        let Some((_, root, root_x, root_y)) = self.x11_pointer_state() else {
            return;
        };
        let Some(source) = self.dnd.x11_source.as_ref() else {
            return;
        };
        let window = source.target_window();
        let event = x::MotionNotifyEvent::new(
            x::Motion::Normal,
            x::CURRENT_TIME,
            root,
            window,
            x::WINDOW_NONE,
            root_x,
            root_y,
            0,
            0,
            x::KeyButMask::BUTTON1,
            true,
        );
        if let Err(e) = self.connection.send_and_check_request(&x::SendEvent {
            propagate: false,
            destination: x::SendEventDest::Window(window),
            event_mask: x::EventMask::empty(),
            event: &event,
        }) {
            debug!("failed to send synthetic X11 motion to {window:?}: {e:?}");
        } else {
            debug!("sent synthetic X11 motion to {window:?} at {root_x},{root_y}");
        }
    }

    /// Look up the current X11 keycode for Escape in the server keymap.
    fn keycode_for_keysym(&self, keysym: u32) -> Option<x::Keycode> {
        let setup = self.connection.get_setup();
        let min = setup.min_keycode();
        let max = setup.max_keycode();
        let count = max.checked_sub(min)?.checked_add(1)?;
        let reply = self
            .connection
            .wait_for_reply(self.connection.send_request(&x::GetKeyboardMapping {
                first_keycode: min,
                count,
            }))
            .ok()?;
        let per = reply.keysyms_per_keycode() as usize;
        if per == 0 {
            return None;
        }
        let index = reply.keysyms().iter().position(|sym| *sym == keysym)?;
        Some(min.wrapping_add((index / per) as u8))
    }

    /// Cancel the current X11 XDND source by delivering a directed Escape
    /// key press to its IPC/source window. GTK3's X11 drag source only runs
    /// `gtk_drag_end` (ungrab) and destroys its drag window on a real cancel
    /// or button-release path; `XdndFinished` alone leaves its DND popup
    /// mapped and its device grab active. Escape does not fabricate a button
    /// release, so a pointer that is still physically down is left alone.
    fn send_synthetic_escape(&mut self, server_state: &RealServerState) -> bool {
        let Some(source) = self.dnd.x11_source.as_ref() else {
            return false;
        };
        // Only cancel the current, properly entered drag with the same
        // recorded press; never send keys to an unrelated or finished gesture.
        if !source.entered || !source.wayland_started {
            return false;
        }
        let Some(press_serial) = source.press_serial else {
            return false;
        };
        let same_press = server_state
            .last_press
            .as_ref()
            .is_some_and(|p| p.serial == press_serial);
        if !same_press {
            return false;
        }
        let window = source.target_window();
        let Some(keycode) = self.keycode_for_keysym(XK_ESCAPE) else {
            warn!("could not resolve Escape keycode to cancel XDND source");
            return false;
        };
        let Some((_, root, root_x, root_y)) = self.x11_pointer_state() else {
            return false;
        };
        let event = x::KeyPressEvent::new(
            keycode,
            x::CURRENT_TIME,
            root,
            window,
            x::WINDOW_NONE,
            root_x,
            root_y,
            0,
            0,
            x::KeyButMask::empty(),
            true,
        );
        if let Err(e) = self.connection.send_and_check_request(&x::SendEvent {
            propagate: false,
            destination: x::SendEventDest::Window(window),
            event_mask: x::EventMask::empty(),
            event: &event,
        }) {
            debug!("failed to send synthetic X11 Escape to {window:?}: {e:?}");
            return false;
        }
        debug!("sent synthetic X11 Escape to {window:?} to cancel drag source");
        true
    }

    /// Cancel the X11 source drag through GTK's own cancel path without
    /// fabricating a button release.
    fn cancel_x11_source(&mut self, server_state: &mut RealServerState) {
        if self.dnd.x11_source.is_none() {
            return;
        }
        let _ = self.send_synthetic_escape(server_state);
        self.end_x11_drag(server_state);
    }

    /// Deliver the physical release swallowed by the Wayland DnD grab to the
    /// X11 source that still owns the button grab. Only sent for the same
    /// still-active press after a Wayland drop consumed the release, and only
    /// while Xwayland still reports button 1 down (no natural release yet).
    fn send_synthetic_button_release(&mut self, server_state: &RealServerState) -> bool {
        let Some(source) = self.dnd.x11_source.as_mut() else {
            return false;
        };
        if source.synthetic_release_sent
            || !source.wayland_started
            || source.touch
            || !source.release_consumed
        {
            return false;
        }
        let Some(press_serial) = source.press_serial else {
            return false;
        };
        let same_press = server_state
            .last_press
            .as_ref()
            .is_some_and(|p| !p.touch && p.serial == press_serial);
        if !same_press {
            return false;
        }
        let Some((mask, root, root_x, root_y)) = self.x11_pointer_state() else {
            return false;
        };
        if !mask.contains(x::KeyButMask::BUTTON1) {
            return false;
        }
        let window = match self.dnd.x11_source.as_ref() {
            Some(s) => s.target_window(),
            None => return false,
        };
        let event = button_release_event(root, window, root_x, root_y, x::KeyButMask::BUTTON1);
        if let Err(e) = self.connection.send_and_check_request(&x::SendEvent {
            propagate: false,
            destination: x::SendEventDest::Window(window),
            event_mask: x::EventMask::empty(),
            event: &event,
        }) {
            debug!("failed to send synthetic X11 release to {window:?}: {e:?}");
            return false;
        }
        if let Some(source) = self.dnd.x11_source.as_mut() {
            source.synthetic_release_sent = true;
        }
        debug!("sent synthetic X11 button release to {window:?}");
        true
    }

    fn finish_x11_source(&mut self, server_state: &mut RealServerState, success: bool) {
        debug!(
            "finish_x11_source success={success} target={}",
            self.dnd.x11_target.is_some()
        );
        let source_state = self
            .dnd
            .x11_source
            .as_ref()
            .map(|s| (s.entered, s.target_window()));
        if let (Some((entered, destination)), Some(proxy)) = (source_state, self.dnd.proxy)
            && !success
        {
            // Clear any previous copy action before synthesising the release;
            // GTK then cancels the drag instead of treating it as a drop.
            let target_id = if entered {
                proxy.resource_id()
            } else {
                x::WINDOW_NONE.resource_id()
            };
            self.send_xdnd_message(destination, self.atoms.xdnd_status, [target_id, 0, 0, 0, 0]);
        }
        let release_sent = self.send_synthetic_button_release(server_state);
        if let (Some((entered, destination)), Some(proxy)) = (source_state, self.dnd.proxy) {
            let target_id = if entered {
                proxy.resource_id()
            } else {
                x::WINDOW_NONE.resource_id()
            };
            debug!(
                "sending XdndFinished to {destination:?} success={success} proxy={:?} entered={entered} release_sent={release_sent}",
                proxy
            );
            self.send_xdnd_message(
                destination,
                self.atoms.xdnd_finished,
                xdnd_finished_message(target_id, success, self.atoms.xdnd_action_copy),
            );
        }
        self.end_x11_drag(server_state);
    }

    fn end_x11_drag(&mut self, server_state: &mut RealServerState) {
        if let (Some(target), Some(proxy)) = (self.dnd.x11_target.as_ref(), self.dnd.proxy) {
            let t = Target {
                window: target.window,
                dest: target.dest,
                version: target.version,
            };
            send_xdnd(&self.connection, proxy, &t, self.atoms.xdnd_leave, [0; 4]);
        }
        self.dnd.x11_source = None;
        self.dnd.x11_target = None;
        self.unmap_xdnd_proxy();
        server_state.end_x11_dnd();
    }

    fn start_x11_source(
        &mut self,
        owner: x::Window,
        timestamp: u32,
        server_state: &mut RealServerState,
    ) {
        self.end_x11_drag(server_state);
        if self.ensure_xdnd_proxy().is_none() {
            return;
        }
        let timestamp = if timestamp == 0 {
            x::CURRENT_TIME
        } else {
            timestamp
        };
        let action = self.atoms.xdnd_action_copy;
        self.dnd.x11_source = Some(X11Source {
            owner,
            touch: false,
            press_serial: None,
            synthetic_release_sent: false,
            release_consumed: false,
            targets_atoms: None,
            version: 0,
            mimes: Vec::new(),
            selection: None,
            timestamp,
            last_pos: (0, 0),
            last_action: action,
            entered: false,
            dropped: false,
            wayland_started: false,
            wayland_accepted: false,
            wayland_dropped: false,
            wayland_finished: false,
            deadline: Some(Instant::now() + Duration::from_secs(5)),
        });
        if let Err(e) = self
            .connection
            .send_and_check_request(&x::ConvertSelection {
                requestor: self.dnd.x11_window,
                selection: self.atoms.xdnd_selection,
                target: self.atoms.targets,
                property: self.atoms.xdnd_targets,
                time: timestamp,
            })
        {
            warn!("Failed to query XdndSelection TARGETS: {e:?}");
            self.end_x11_drag(server_state);
        } else {
            debug!("new X11 XDND source {owner:?} timestamp {timestamp}");
        }
    }

    fn start_wayland_source_from_atoms(
        &mut self,
        atoms: Vec<x::Atom>,
        server_state: &mut RealServerState,
    ) {
        let Some((timestamp, already_started)) = self
            .dnd
            .x11_source
            .as_ref()
            .map(|s| (s.timestamp, s.wayland_started))
        else {
            return;
        };
        if already_started {
            return;
        }
        let mut targets = Vec::new();
        let mut mimes = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        for atom in atoms {
            if atom == x::ATOM_NONE
                || [
                    self.atoms.targets,
                    self.atoms.timestamp,
                    self.atoms.multiple,
                    self.atoms.save_targets,
                ]
                .contains(&atom)
            {
                continue;
            }
            let Some(mime) = self.mime_from_atom(atom) else {
                continue;
            };
            if seen.contains(&mime) {
                continue;
            }
            seen.push(mime.clone());
            let property = self.intern(&format!("{mime}_XdndSelection"));
            targets.push((mime.clone(), atom, property));
            mimes.push((mime, atom));
        }
        if let Some(atom) = plain_text_alias_atom(&mimes) {
            let mime = "text/plain".to_string();
            let property = self.intern(&format!("{mime}_XdndSelection"));
            targets.push((mime.clone(), atom, property));
            mimes.push((mime, atom));
        }
        if targets.is_empty() {
            warn!("X11 XDND source offered no usable targets");
            return;
        }
        let names: Vec<String> = targets.iter().map(|(name, _, _)| name.clone()).collect();
        debug!("starting X11 XDND selection time {timestamp} mimes {names:?}");
        let selection = Rc::new(Selection::new_xdnd(
            self.connection.clone(),
            self.dnd.x11_window,
            self.atoms.xdnd_selection,
            timestamp,
            self.atoms.incr,
            targets,
        ));
        let started = server_state.start_x11_dnd(names, Rc::downgrade(&selection));
        let wayland_started = started.is_some();
        if let Some(source) = self.dnd.x11_source.as_mut() {
            source.mimes = mimes;
            source.selection = Some(selection);
            source.wayland_started = wayland_started;
            if let Some((touch, serial)) = started {
                source.touch = touch;
                source.press_serial = Some(serial);
            }
            source.deadline = if wayland_started {
                None
            } else {
                Some(Instant::now() + Duration::from_secs(2))
            };
        }
        if !wayland_started {
            debug!("Wayland drag source unavailable; keeping X11 drag for fallback/timeout");
        }
        // Some sources have already moved before the proxy window was mapped
        // and will not send XdndEnter/Position on their own. Drive one motion
        // over the proxy so GTK establishes this proxy as its XDND destination.
        let needs_motion = self
            .dnd
            .x11_source
            .as_ref()
            .is_some_and(|s| s.wayland_started && !s.touch);
        if needs_motion {
            self.send_synthetic_motion();
        }
        self.send_source_status();
    }

    fn handle_source_enter(&mut self, data: [u32; 5], server_state: &mut RealServerState) {
        let source_window = x::Window::new(data[0]);
        let Some(source) = self.dnd.x11_source.as_mut() else {
            debug!("ignoring XdndEnter without active X11 source {source_window:?}");
            return;
        };
        if !source.matches_sender(source_window) {
            debug!("ignoring XdndEnter from unknown source {source_window:?}");
            return;
        }
        let version = data[1] >> 24;
        let Some(version) = accept_source_version(version) else {
            warn!("ignoring XDND source with unsupported version {version}");
            return;
        };
        debug!(
            "XdndEnter from source_window {source_window:?} (selection owner {:?})",
            source.owner
        );
        source.version = version;
        source.entered = true;
        let atoms: Vec<x::Atom> = if data[1] & 1 == 0 {
            [data[2], data[3], data[4]]
                .into_iter()
                .filter(|v| *v != 0)
                .map(x::Atom::new)
                .collect()
        } else {
            match self
                .connection
                .wait_for_reply(self.connection.send_request(&x::GetProperty {
                    delete: false,
                    window: source_window,
                    property: self.atoms.xdnd_type_list,
                    r#type: x::ATOM_ANY,
                    long_offset: 0,
                    long_length: 4096,
                })) {
                Ok(reply) => reply
                    .value::<u32>()
                    .iter()
                    .map(|a| x::Atom::new(*a))
                    .collect(),
                Err(e) => {
                    warn!("Failed to read XdndTypeList from {source_window:?}: {e:?}");
                    Vec::new()
                }
            }
        };
        let mut atoms = atoms;
        if atoms.is_empty()
            && let Some(stored) = self
                .dnd
                .x11_source
                .as_ref()
                .and_then(|s| s.targets_atoms.clone())
        {
            atoms = stored;
        }
        let already = self
            .dnd
            .x11_source
            .as_ref()
            .is_some_and(|s| s.wayland_started);
        if !already && !atoms.is_empty() {
            self.start_wayland_source_from_atoms(atoms, server_state);
        } else {
            self.send_source_status();
        }
    }

    fn handle_source_position(&mut self, data: [u32; 5]) {
        let sender = x::Window::new(data[0]);
        let Some(source) = self.dnd.x11_source.as_mut() else {
            return;
        };
        if !source.entered || !source.matches_sender(sender) {
            return;
        }
        let pos = (
            (data[2] >> 16) as u16 as i16,
            (data[2] & 0xffff) as u16 as i16,
        );
        source.last_pos = pos;
        source.timestamp = data[3];
        source.last_action = x::Atom::new(data[4]);
        self.send_source_status();
    }

    fn handle_source_leave(&mut self, data: [u32; 5], server_state: &mut RealServerState) {
        let sender = x::Window::new(data[0]);
        let Some(source) = self.dnd.x11_source.as_mut() else {
            return;
        };
        if !source.entered || !source.matches_sender(sender) {
            return;
        }
        source.entered = false;
        debug!("X11 XDND source sent XdndLeave");
        if !source.wayland_started {
            self.end_x11_drag(server_state);
        }
    }

    fn handle_source_drop(&mut self, data: [u32; 5], server_state: &mut RealServerState) {
        let sender = x::Window::new(data[0]);
        let Some(source) = self.dnd.x11_source.as_mut() else {
            return;
        };
        if !source.entered || !source.matches_sender(sender) {
            return;
        }
        source.dropped = true;
        source.timestamp = data[2];
        source.deadline = Some(Instant::now() + Duration::from_secs(5));
        let Some(target) = self.dnd.x11_target.as_mut() else {
            if source.wayland_finished {
                let success = source.wayland_accepted;
                self.finish_x11_source(server_state, success);
            }
            return;
        };
        if target.accepted && !target.dropped {
            if let Some(proxy) = self.dnd.proxy {
                let t = Target {
                    window: target.window,
                    dest: target.dest,
                    version: target.version,
                };
                let timestamp = data[2];
                target.dropped = true;
                send_xdnd(
                    &self.connection,
                    proxy,
                    &t,
                    self.atoms.xdnd_drop,
                    xdnd_drop_message(timestamp),
                );
            }
        } else {
            self.finish_x11_source(server_state, false);
        }
    }

    fn handle_source_target(&mut self, mime: Option<String>) {
        if let Some(source) = self.dnd.x11_source.as_mut() {
            source.wayland_accepted = mime.is_some();
        }
        debug!("Wayland target accepts: {mime:?}");
        self.send_source_status();
    }

    fn handle_source_cancelled(&mut self, server_state: &mut RealServerState) {
        if self.dnd.x11_source.is_none() {
            return;
        }
        debug!(
            "Wayland drag source cancelled (x11_target={})",
            self.dnd.x11_target.is_some()
        );
        // A client-local drop also emits wl_data_source.cancelled; that is handled through
        // the forwarded X11 target instead.
        if self.dnd.x11_target.is_some() {
            return;
        }
        // `dnd_drop_performed` records a physical release; a rejected drop
        // may follow it with `cancelled` in the same batch. In that case the
        // release was consumed by the DnD grab and a normal rejected finish
        // (including the synthetic release) is safe. Without a recorded
        // physical release this is a raw cancel (e.g. Escape while held):
        // use GTK's cancel path without fabricating a button release.
        let release_recorded = self
            .dnd
            .x11_source
            .as_ref()
            .is_some_and(|s| s.release_consumed || s.dropped);
        if release_recorded {
            self.finish_x11_source(server_state, false);
        } else {
            self.cancel_x11_source(server_state);
        }
    }

    fn handle_source_dropped(&mut self) {
        debug!("Wayland drag source dropped");
        if let Some(source) = self.dnd.x11_source.as_mut() {
            source.wayland_dropped = true;
            source.release_consumed = true;
            source.deadline = Some(Instant::now() + Duration::from_secs(5));
        }
    }

    fn handle_source_finished(&mut self, server_state: &mut RealServerState) {
        debug!(
            "Wayland drag source finished (x11_target={})",
            self.dnd.x11_target.is_some()
        );
        let Some(source) = self.dnd.x11_source.as_mut() else {
            return;
        };
        source.wayland_finished = true;
        source.release_consumed = true;
        if self.dnd.x11_target.is_some() {
            return;
        }
        self.finish_x11_source(server_state, true);
    }

    fn send_forwarded_position(&mut self) {
        let Some(proxy) = self.dnd.proxy else {
            return;
        };
        let timestamp = self
            .dnd
            .x11_source
            .as_ref()
            .map(|s| s.timestamp)
            .unwrap_or(x::CURRENT_TIME);
        let Some(target) = self.dnd.x11_target.as_mut() else {
            return;
        };
        if target.awaiting_status {
            target.moved_while_waiting = true;
            return;
        }
        target.awaiting_status = true;
        target.moved_while_waiting = false;
        let (x, y) = target.pos;
        let pos = ((x as u16 as u32) << 16) | (y as u16 as u32);
        let t = Target {
            window: target.window,
            dest: target.dest,
            version: target.version,
        };
        send_xdnd(
            &self.connection,
            proxy,
            &t,
            self.atoms.xdnd_position,
            [0, pos, timestamp, self.atoms.xdnd_action_copy.resource_id()],
        );
    }

    fn handle_local_position(&mut self, window: x::Window, pos: (i16, i16)) {
        let Some(source_owner) = self.dnd.x11_source.as_ref().map(|s| s.owner) else {
            return;
        };
        let new_target = self
            .find_xdnd_target(window, pos)
            .filter(|t| t.window != source_owner && Some(t.window) != self.dnd.proxy);
        let Some(new_target) = new_target else {
            self.handle_local_leave();
            return;
        };
        let same = self
            .dnd
            .x11_target
            .as_ref()
            .is_some_and(|t| t.window == new_target.window);
        if !same {
            let old = self.dnd.x11_target.take();
            if let (Some(old), Some(proxy)) = (old, self.dnd.proxy) {
                let t = Target {
                    window: old.window,
                    dest: old.dest,
                    version: old.version,
                };
                send_xdnd(&self.connection, proxy, &t, self.atoms.xdnd_leave, [0; 4]);
            }
            let Some(proxy) = self.dnd.proxy else {
                return;
            };
            let types: Vec<x::Atom> = self
                .dnd
                .x11_source
                .as_ref()
                .map(|s| unique_source_atoms(&s.mimes))
                .unwrap_or_default();
            if types.len() > 3 {
                let _ = self.connection.send_and_check_request(&x::ChangeProperty {
                    mode: x::PropMode::Replace,
                    window: proxy,
                    property: self.atoms.xdnd_type_list,
                    r#type: x::ATOM_ATOM,
                    data: &types,
                });
            } else {
                let _ = self.connection.send_and_check_request(&x::DeleteProperty {
                    window: proxy,
                    property: self.atoms.xdnd_type_list,
                });
            }
            send_xdnd(
                &self.connection,
                proxy,
                &new_target,
                self.atoms.xdnd_enter,
                xdnd_enter_message(new_target.version, &types),
            );
            debug!(
                "forwarding XDND drag to X11 target {:?} (version {})",
                new_target.window, new_target.version
            );
            self.dnd.x11_target = Some(ForwardedTarget {
                window: new_target.window,
                dest: new_target.dest,
                version: new_target.version,
                awaiting_status: false,
                moved_while_waiting: false,
                accepted: false,
                dropped: false,
                pos,
            });
        } else if let Some(target) = self.dnd.x11_target.as_mut() {
            target.pos = pos;
        }
        self.send_forwarded_position();
    }

    fn handle_local_leave(&mut self) {
        let old = self.dnd.x11_target.take();
        if let (Some(old), Some(proxy)) = (old, self.dnd.proxy) {
            let t = Target {
                window: old.window,
                dest: old.dest,
                version: old.version,
            };
            send_xdnd(&self.connection, proxy, &t, self.atoms.xdnd_leave, [0; 4]);
        }
        self.send_source_status();
    }

    fn handle_local_drop(&mut self, server_state: &mut RealServerState) {
        if let Some(source) = self.dnd.x11_source.as_mut() {
            source.release_consumed = true;
        }
        let Some(target) = self.dnd.x11_target.as_mut() else {
            return;
        };
        if target.dropped {
            return;
        }
        if !target.accepted {
            self.finish_x11_source(server_state, false);
            return;
        }
        let Some(proxy) = self.dnd.proxy else {
            return;
        };
        let timestamp = self
            .dnd
            .x11_source
            .as_ref()
            .map(|s| s.timestamp)
            .unwrap_or(x::CURRENT_TIME);
        let t = Target {
            window: target.window,
            dest: target.dest,
            version: target.version,
        };
        target.dropped = true;
        send_xdnd(
            &self.connection,
            proxy,
            &t,
            self.atoms.xdnd_drop,
            xdnd_drop_message(timestamp),
        );
    }

    fn handle_forwarded_status(&mut self, data: [u32; 5]) {
        let Some(target) = self.dnd.x11_target.as_mut() else {
            return;
        };
        if target.window.resource_id() != data[0] || !target.awaiting_status || target.dropped {
            return;
        }
        target.awaiting_status = false;
        target.accepted =
            data[1] & 1 != 0 && data[4] == self.atoms.xdnd_action_copy.resource_id();
        let moved = target.moved_while_waiting;
        if moved {
            self.send_forwarded_position();
        }
        self.send_source_status();
    }

    fn handle_forwarded_finished(&mut self, data: [u32; 5], server_state: &mut RealServerState) {
        let Some(target) = self.dnd.x11_target.as_ref() else {
            return;
        };
        if target.window.resource_id() != data[0] || !target.dropped {
            return;
        }
        // Version < 5 sources treat XdndFinished as successful
        // unconditionally. Version 5 requires the success bit and the
        // negotiated Copy action.
        let success = target.version < 5
            || (data[1] & 1 != 0 && data[2] == self.atoms.xdnd_action_copy.resource_id());
        if self.dnd.x11_source.is_some() {
            self.finish_x11_source(server_state, success);
        } else {
            self.end_x11_drag(server_state);
        }
    }

    fn handle_xfixes_xdnd(
        &mut self,
        event: &xcb::xfixes::SelectionNotifyEvent,
        server_state: &mut RealServerState,
    ) {
        match event.subtype() {
            xcb::xfixes::SelectionEvent::SetSelectionOwner => {
                let owner = event.owner();
                if owner == x::WINDOW_NONE {
                    if self.dnd.x11_source.is_some() {
                        self.end_x11_drag(server_state);
                    }
                    return;
                }
                if self.dnd.is_internal_window(owner) || owner == self.wm_window {
                    return;
                }
                if let Some(source) = self.dnd.x11_source.as_mut()
                    && source.owner == owner
                {
                    source.timestamp = event.timestamp();
                    return;
                }
                self.start_x11_source(owner, event.timestamp(), server_state);
            }
            xcb::xfixes::SelectionEvent::SelectionWindowDestroy
            | xcb::xfixes::SelectionEvent::SelectionClientClose => {
                if self
                    .dnd
                    .x11_source
                    .as_ref()
                    .is_some_and(|s| s.owner == event.owner() || event.owner() == x::WINDOW_NONE)
                {
                    self.end_x11_drag(server_state);
                }
            }
        }
    }

    fn handle_dnd_selection_notify(
        &mut self,
        event: &x::SelectionNotifyEvent,
        server_state: &mut RealServerState,
    ) {
        if event.requestor() != self.dnd.x11_window {
            return;
        }
        debug!(
            "XDND SelectionNotify target={} property={:?}",
            get_atom_name(&self.connection, event.target()),
            event.property()
        );
        if event.target() == self.atoms.targets {
            if event.property() == x::ATOM_NONE {
                debug!("XdndSelection TARGETS request refused");
                return;
            }
            match self
                .connection
                .wait_for_reply(self.connection.send_request(&x::GetProperty {
                    delete: true,
                    window: self.dnd.x11_window,
                    property: event.property(),
                    r#type: x::ATOM_ANY,
                    long_offset: 0,
                    long_length: 4096,
                })) {
                Ok(reply) => {
                    let atoms: Vec<x::Atom> = reply
                        .value::<u32>()
                        .iter()
                        .map(|a| x::Atom::new(*a))
                        .collect();
                    debug!("XdndSelection TARGETS atoms {atoms:?}");
                    if let Some(source) = self.dnd.x11_source.as_mut() {
                        source.targets_atoms = Some(atoms.clone());
                    }
                    let already = self
                        .dnd
                        .x11_source
                        .as_ref()
                        .is_some_and(|s| s.wayland_started);
                    if !already && !atoms.is_empty() {
                        self.start_wayland_source_from_atoms(atoms, server_state);
                    }
                }
                Err(e) => warn!("Failed to read XdndSelection targets: {e:?}"),
            }
        } else if event.property() == x::ATOM_NONE {
            debug!(
                "XDND selection notify refused for target {}",
                get_atom_name(&self.connection, event.target())
            );
            if let Some(selection) = self
                .dnd
                .x11_source
                .as_ref()
                .and_then(|s| s.selection.clone())
            {
                selection.fail_pending_target(event.target());
            }
        } else if let Some(selection) = self
            .dnd
            .x11_source
            .as_ref()
            .and_then(|s| s.selection.clone())
        {
            selection.handle_notify_target(event.target());
        }
    }

    /// XDND replies from the target and data requests for XdndSelection.
    pub(super) fn handle_dnd_event(
        &mut self,
        event: &xcb::Event,
        server_state: &mut RealServerState,
    ) -> bool {
        match event {
            xcb::Event::XFixes(xcb::xfixes::Event::SelectionNotify(e))
                if e.selection() == self.atoms.xdnd_selection =>
            {
                self.handle_xfixes_xdnd(e, server_state);
                true
            }
            xcb::Event::X(x::Event::ClientMessage(e))
                if e.window() == self.dnd.window || Some(e.window()) == self.dnd.proxy =>
            {
                let x::ClientMessageData::Data32(data) = e.data() else {
                    return true;
                };
                if e.window() == self.dnd.window {
                    let Some(drag) = &mut self.dnd.drag else {
                        return true;
                    };
                    if drag.target.as_ref().map(|t| t.window.resource_id()) != Some(data[0]) {
                        return true;
                    }
                    if e.r#type() == self.atoms.xdnd_status {
                        if drag.dropped || !drag.awaiting_status {
                            return true;
                        }
                        let copy = self.atoms.xdnd_action_copy.resource_id();
                        let accepted = data[1] & 1 != 0 && data[4] == copy;
                        drag.awaiting_status = false;
                        if accepted != drag.accepted
                            || (!accepted && !drag.offer_actions_sent)
                        {
                            drag.accepted = accepted;
                            let mime = if accepted {
                                drag.mimes.first().map(|(m, _)| m.clone())
                            } else {
                                None
                            };
                            debug!("XDND target accepts: {mime:?}");
                            drag.offer.accept_mime_type(drag.offer.serial, mime);
                            drag.offer.set_actions(
                                if accepted {
                                    DndAction::Copy
                                } else {
                                    DndAction::empty()
                                },
                                if accepted {
                                    DndAction::Copy
                                } else {
                                    DndAction::empty()
                                },
                            );
                            drag.offer_actions_sent = true;
                        }
                        if drag.moved_while_waiting {
                            self.send_position();
                        }
                    } else if e.r#type() == self.atoms.xdnd_finished {
                        if !drag.dropped {
                            debug!("ignoring XdndFinished before drop");
                            return true;
                        }
                        let copy = self.atoms.xdnd_action_copy.resource_id();
                        let version = drag.target.as_ref().map(|t| t.version).unwrap_or(0);
                        // Version < 5 treats the finish as successful. Version
                        // 5 requires the success bit and the negotiated Copy
                        // action; a rejected finish only cleans up the offer.
                        let success = drag.accepted
                            && (version < 5 || (data[1] & 1 != 0 && data[2] == copy));
                        if success {
                            debug!("XDND finished");
                            drag.offer.finish();
                        } else {
                            debug!("XDND drop rejected by target");
                        }
                        self.end_drag();
                    }
                    server_state.flush_wayland();
                } else {
                    match e.r#type() {
                        t if t == self.atoms.xdnd_enter => {
                            self.handle_source_enter(data, server_state)
                        }
                        t if t == self.atoms.xdnd_position => self.handle_source_position(data),
                        t if t == self.atoms.xdnd_leave => {
                            self.handle_source_leave(data, server_state)
                        }
                        t if t == self.atoms.xdnd_drop => {
                            self.handle_source_drop(data, server_state)
                        }
                        t if t == self.atoms.xdnd_status => self.handle_forwarded_status(data),
                        t if t == self.atoms.xdnd_finished => {
                            self.handle_forwarded_finished(data, server_state)
                        }
                        _ => {}
                    }
                }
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
                self.handle_dnd_selection_notify(e, server_state);
                true
            }
            _ => false,
        }
    }

    /// Drop a drag whose XDND target never sent XdndFinished after the drop.
    pub(super) fn handle_dnd_timeouts(&mut self, server_state: &mut RealServerState) {
        let now = Instant::now();
        let expired = self
            .dnd
            .drag
            .as_ref()
            .is_some_and(|d| d.drop_deadline.is_some_and(|t| now >= t));
        if expired {
            warn!("XDND target timed out after drop; ending drag");
            self.end_drag();
        }
        let x11_expired = self
            .dnd
            .x11_source
            .as_ref()
            .is_some_and(|s| s.deadline.is_some_and(|t| now >= t));
        if x11_expired {
            warn!("X11 XDND drag timed out");
            let awaiting_drop_finish = self
                .dnd
                .x11_source
                .as_ref()
                .is_some_and(|s| s.dropped || s.release_consumed);
            if awaiting_drop_finish {
                self.finish_x11_source(server_state, false);
            } else {
                self.cancel_x11_source(server_state);
            }
        }
    }

    /// Next timeout so the main loop does not block past a pending DnD deadline.
    pub(crate) fn dnd_poll_timeout(&self) -> Option<Duration> {
        let deadline = self
            .dnd
            .drag
            .as_ref()
            .and_then(|d| d.drop_deadline)
            .or_else(|| self.dnd.incr.as_ref().and_then(|i| i.deadline()))
            .or_else(|| self.dnd.x11_source.as_ref().and_then(|s| s.deadline));
        deadline.map(|d| d.saturating_duration_since(Instant::now()))
    }

    /// Progress an outgoing XDND INCR transfer on PropertyNotify(Delete), or receive
    /// X11->Wayland XdndSelection INCR data on PropertyNotify(NewValue).
    pub(super) fn handle_dnd_property_change(&mut self, event: &x::PropertyNotifyEvent) -> bool {
        match event.state() {
            x::Property::Delete => {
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
            x::Property::NewValue => {
                if let Some(selection) = self
                    .dnd
                    .x11_source
                    .as_ref()
                    .and_then(|s| s.selection.clone())
                {
                    return selection.check_for_incr_event(event);
                }
                false
            }
        }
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
        server_state: &mut RealServerState,
    ) -> x::Atom {
        let Some(drag) = &self.dnd.drag else {
            return x::ATOM_NONE;
        };
        let property = if e.property() == x::ATOM_NONE {
            e.target()
        } else {
            e.property()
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
        } else if let Some(mime) = drag
            .mimes
            .iter()
            .find(|(_, a)| *a == e.target())
            .map(|(mime, _)| mime.clone())
        {
            if let Some(drag) = self.dnd.drag.as_mut() {
                drag.offer
                    .accept_mime_type(drag.offer.serial, Some(mime.clone()));
                drag.offer.set_actions(DndAction::Copy, DndAction::Copy);
            }
            server_state.flush_wayland();
            let data = match &self.dnd.drag {
                Some(drag) => server_state.receive_dnd(&drag.offer, mime),
                None => return x::ATOM_NONE,
            };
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
                match self.connection.send_and_check_request(&x::ChangeProperty {
                    mode: x::PropMode::Replace,
                    window: e.requestor(),
                    property,
                    r#type: e.target(),
                    data: &data,
                }) {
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

    #[test]
    fn drop_timestamp_is_data2_and_finished_action_none_on_reject() {
        assert_eq!(xdnd_drop_message(0x1234), [0, 0x1234, 0, 0]);
        let action = x::Atom::new(0x41);
        assert_eq!(
            xdnd_finished_message(0x10, false, action),
            [0x10, 0, 0, 0, 0]
        );
        assert_eq!(
            xdnd_finished_message(0x10, true, action),
            [0x10, 1, 0x41, 0, 0]
        );
    }

    #[test]
    fn source_version_validation() {
        assert_eq!(accept_source_version(0), None);
        assert_eq!(accept_source_version(1), None);
        assert_eq!(accept_source_version(2), Some(2));
        assert_eq!(accept_source_version(5), Some(5));
        assert_eq!(accept_source_version(6), None);
    }

    #[test]
    fn plain_text_alias_is_same_utf8_atom_and_preserves_true_plain() {
        let utf8 = x::Atom::new(0x20);
        let plain = x::Atom::new(0x21);
        let iso = x::Atom::new(0x22);
        let utf8_and_delete = vec![
            ("text/plain;charset=utf-8".to_string(), utf8),
            ("DELETE".to_string(), x::Atom::new(0x23)),
        ];
        assert_eq!(plain_text_alias_atom(&utf8_and_delete), Some(utf8));

        let with_true_plain_later = vec![
            ("text/plain;charset=utf-8".to_string(), utf8),
            ("text/plain".to_string(), plain),
        ];
        assert_eq!(plain_text_alias_atom(&with_true_plain_later), None);

        let with_true_plain_earlier = vec![
            ("text/plain".to_string(), plain),
            ("text/plain;charset=utf-8".to_string(), utf8),
        ];
        assert_eq!(plain_text_alias_atom(&with_true_plain_earlier), None);

        let other_encoding = vec![("text/plain;charset=iso-8859-1".to_string(), iso)];
        assert_eq!(plain_text_alias_atom(&other_encoding), None);
    }

    #[test]
    fn unique_source_atoms_preserve_order_without_duplicates() {
        let a = x::Atom::new(0x30);
        let b = x::Atom::new(0x31);
        let mimes = vec![
            ("text/plain;charset=utf-8".to_string(), b),
            ("text/uri-list".to_string(), a),
            ("text/plain".to_string(), b),
        ];
        assert_eq!(unique_source_atoms(&mimes), vec![b, a]);
    }

    #[test]
    fn button_release_uses_release_opcode() {
        let event = button_release_event(
            x::Window::new(1),
            x::Window::new(2),
            1,
            2,
            x::KeyButMask::BUTTON1,
        );
        assert_eq!(event.response_type(), 5);
        assert_eq!(event.event(), x::Window::new(2));
        assert_eq!(event.detail(), 1);
    }
}
