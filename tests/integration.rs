use rustix::event::{PollFd, PollFlags, poll};
use rustix::process::{Pid, Signal, WaitOptions};
use std::collections::HashMap;
use std::io::Write;
use std::mem::ManuallyDrop;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::{
    Arc, Mutex, Once,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use wayland_protocols::xdg::{
    decoration::zv1::server::zxdg_toplevel_decoration_v1, shell::server::xdg_toplevel,
};
use wayland_server::Resource;
use wayland_server::protocol::{wl_output, wl_pointer};
use xcb::{Xid, x};
use xwayland_satellite as xwls;
use xwayland_satellite::xstate::{MoveResizeDirection, WmSizeHintsFlags, WmState};
use xwls::timespec_from_millis;

#[derive(Default)]
struct TestDataInner {
    server_created: AtomicBool,
    server_connected: AtomicBool,
    display: Mutex<Option<String>>,
    server: Mutex<Option<UnixStream>>,
    pid: Mutex<Option<u32>>,
    quit_rx: Mutex<Option<UnixStream>>,
}

#[derive(Default, Clone)]
struct TestData(Arc<TestDataInner>);

impl TestData {
    fn new(server: UnixStream, quit_rx: UnixStream) -> Self {
        Self(Arc::new(TestDataInner {
            server: Mutex::new(server.into()),
            quit_rx: Mutex::new(Some(quit_rx)),
            ..Default::default()
        }))
    }
}

impl std::ops::Deref for TestData {
    type Target = Arc<TestDataInner>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl xwls::RunData for TestData {
    fn created_server(&self) {
        self.server_created.store(true, Ordering::Relaxed);
    }

    fn connected_server(&self) {
        self.server_connected.store(true, Ordering::Relaxed);
    }

    fn quit_rx(&self) -> Option<UnixStream> {
        self.quit_rx.lock().unwrap().take()
    }

    fn xwayland_ready(&self, display: String, pid: u32) {
        *self.display.lock().unwrap() = Some(display);
        *self.pid.lock().unwrap() = Some(pid);
    }

    fn display(&self) -> Option<&str> {
        None
    }

    fn listenfds(&mut self) -> Vec<OwnedFd> {
        Vec::new()
    }

    fn server(&self) -> Option<UnixStream> {
        let mut server = self.server.lock().unwrap();
        assert!(server.is_some());
        server.take()
    }

    fn max_req_len_bytes(&self) -> Option<usize> {
        Some(500)
    }
}

struct Fixture {
    testwl: testwl::Server,
    thread: ManuallyDrop<JoinHandle<Option<()>>>,
    pollfd: PollFd<'static>,
    display: String,
    pid: Pid,
    quit_tx: UnixStream,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let thread = unsafe { ManuallyDrop::take(&mut self.thread) };
        // Sending anything to the quit receiver to stop the main loop. Then we guarantee a main
        // thread does not use file descriptors which outlive the Fixture's BorrowedFd
        // If the receiver end of the pipe closed, the main thread dropped it, which means that
        // thread already terminated
        if self
            .quit_tx
            .write_all(&0_i32.to_ne_bytes())
            .is_err_and(|e| e.kind() != std::io::ErrorKind::BrokenPipe)
        {
            panic!("could not message the main thread to terminate");
        }
        if thread.join().is_err() {
            log::error!("main thread panicked");
        }
        if rustix::process::test_kill_process(self.pid).is_ok() {
            rustix::process::kill_process(self.pid, Signal::TERM).unwrap();
            rustix::process::waitpid(Some(self.pid), WaitOptions::NOHANG).unwrap();
        }
    }
}

impl Fixture {
    fn new_preset(pre_connect: impl FnOnce(&mut testwl::Server)) -> Self {
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            pretty_env_logger::formatted_timed_builder()
                .is_test(true)
                .filter_level(log::LevelFilter::Debug)
                .parse_default_env()
                .init();
        });

        let (quit_tx, quit_rx) = UnixStream::pair().unwrap();

        let (a, b) = UnixStream::pair().unwrap();
        let mut testwl = testwl::Server::new(false);
        pre_connect(&mut testwl);
        testwl.connect(a);
        let our_data = TestData::new(b, quit_rx);
        let data = our_data.clone();
        let thread = std::thread::spawn(move || xwls::main(data));

        // wait for connection
        let fd = unsafe { BorrowedFd::borrow_raw(testwl.poll_fd().as_raw_fd()) };
        let pollfd = PollFd::from_borrowed_fd(fd, PollFlags::IN);
        let timeout = timespec_from_millis(1000);
        assert!(poll(&mut [pollfd.clone()], Some(&timeout)).unwrap() > 0);
        testwl.dispatch();

        let try_bool_timeout = |b: &AtomicBool| {
            let timeout = Duration::from_secs(1);
            let mut res = b.load(Ordering::Relaxed);
            let start = Instant::now();
            while !res && start.elapsed() < timeout {
                res = b.load(Ordering::Relaxed);
            }

            res
        };
        assert!(
            try_bool_timeout(&our_data.server_created),
            "creating server"
        );
        assert!(
            try_bool_timeout(&our_data.server_connected),
            "connecting to server"
        );

        let mut f = [pollfd.clone()];
        let start = std::time::Instant::now();
        // Give Xwayland time to do its thing

        let mut ready = our_data.display.lock().unwrap().is_some();
        while !ready && start.elapsed() < Duration::from_millis(20000) {
            let timeout = timespec_from_millis(100);
            let n = poll(&mut f, Some(&timeout)).unwrap();
            if n > 0 {
                testwl.dispatch();
            }
            ready = our_data.display.lock().unwrap().is_some();
        }

        assert!(ready, "connecting to xwayland failed");

        let display = our_data.display.lock().unwrap().take().unwrap();
        let pid = our_data.pid.lock().unwrap().take().unwrap();
        Self {
            testwl,
            thread: ManuallyDrop::new(thread),
            pollfd,
            display,
            pid: Pid::from_raw(pid as _).expect("Xwayland PID was invalid?"),
            quit_tx,
        }
    }
    fn new() -> Self {
        Self::new_preset(|_| {})
    }

    #[track_caller]
    fn wait_and_dispatch(&mut self) {
        let mut pollfd = [self.pollfd.clone()];
        self.testwl.dispatch();
        let timeout = timespec_from_millis(50);

        while poll(&mut pollfd, Some(&timeout)).unwrap() > 0 {
            self.testwl.dispatch();
            self.pollfd.clear_revents();
        }
    }

    fn configure_and_verify_new_toplevel(
        &mut self,
        connection: &mut Connection,
        window: x::Window,
        surface: testwl::SurfaceId,
    ) {
        self.configure_and_verify_new_toplevel_with_scale(connection, window, surface, 1.0);
    }

    fn configure_and_verify_new_toplevel_with_scale(
        &mut self,
        connection: &mut Connection,
        window: x::Window,
        surface: testwl::SurfaceId,
        scale: f32,
    ) {
        let unscaled_geo = connection.get_reply(&x::GetGeometry {
            drawable: x::Drawable::Window(window),
        });
        let (u_width, u_height) = (unscaled_geo.width(), unscaled_geo.height());

        let data = self.testwl.get_surface_data(surface).unwrap();
        assert!(
            matches!(data.role, Some(testwl::SurfaceRole::Toplevel(_))),
            "surface role was wrong: {:?}",
            data.role
        );

        self.testwl.configure_toplevel(
            surface,
            u_width as _,
            u_height as _,
            vec![xdg_toplevel::State::Activated],
        );
        self.testwl.focus_toplevel(surface);
        self.wait_and_dispatch();

        let geometry = connection.get_reply(&x::GetGeometry {
            drawable: x::Drawable::Window(window),
        });
        assert_eq!(geometry.x(), 0);
        assert_eq!(geometry.y(), 0);
        assert_eq!(geometry.width(), (u_width as f32 * scale) as _);
        assert_eq!(geometry.height(), (u_height as f32 * scale) as _);
    }

    #[track_caller]
    fn map_as_toplevel(
        &mut self,
        connection: &mut Connection,
        window: x::Window,
    ) -> testwl::SurfaceId {
        self.map_as_toplevel_with_scale(connection, window, 1.0)
    }

    #[track_caller]
    fn map_as_toplevel_with_scale(
        &mut self,
        connection: &mut Connection,
        window: x::Window,
        scale: f32,
    ) -> testwl::SurfaceId {
        connection.map_window(window);
        self.wait_and_dispatch();
        let surface = self
            .testwl
            .last_created_surface_id()
            .expect("No surface created");
        self.configure_and_verify_new_toplevel_with_scale(connection, window, surface, scale);
        surface
    }

    #[track_caller]
    fn map_as_popup(
        &mut self,
        connection: &mut Connection,
        window: x::Window,
    ) -> testwl::SurfaceId {
        connection.map_window(window);
        self.wait_and_dispatch();
        let surface = self
            .testwl
            .last_created_surface_id()
            .expect("No surface created");
        let data = self.testwl.get_surface_data(surface).unwrap();
        assert!(
            matches!(data.role, Some(testwl::SurfaceRole::Popup(_))),
            "surface role was wrong: {:?}",
            data.role
        );
        self.testwl.configure_popup(surface);
        self.wait_and_dispatch();
        surface
    }

    /// Triggers a Wayland side toplevel Close event and processes the corresponding
    /// X11 side WM_DELETE_WINDOW client message
    fn wm_delete_window(
        &mut self,
        connection: &mut Connection,
        window: x::Window,
        surface: testwl::SurfaceId,
    ) {
        connection.set_property(
            window,
            x::ATOM_ATOM,
            connection.atoms.wm_protocols,
            &[connection.atoms.wm_delete_window],
        );
        self.testwl.close_toplevel(surface);

        let event = connection.await_event();
        let xcb::Event::X(x::Event::ClientMessage(event)) = event else {
            panic!("Expected ClientMessage event, got {event:?}");
        };

        assert_eq!(event.window(), window);
        assert_eq!(event.format(), 32);
        assert_eq!(event.r#type(), connection.atoms.wm_protocols);
        match event.data() {
            x::ClientMessageData::Data32(d) => {
                assert_eq!(d[0], connection.atoms.wm_delete_window.resource_id())
            }
            other => panic!("wrong data type: {other:?}"),
        }
    }

    fn create_output(&mut self, x: i32, y: i32) -> wayland_server::protocol::wl_output::WlOutput {
        self.testwl.new_output();
        self.wait_and_dispatch();
        self.testwl.finalize_output(x, y)
    }
}

xcb::atoms_struct! {
    struct Atoms {
        wm_protocols => b"WM_PROTOCOLS",
        net_active_window => b"_NET_ACTIVE_WINDOW",
        wm_delete_window => b"WM_DELETE_WINDOW",
        net_wm_state => b"_NET_WM_STATE",
        skip_taskbar => b"_NET_WM_STATE_SKIP_TASKBAR",
        transient_for => b"WM_TRANSIENT_FOR",
        clipboard => b"CLIPBOARD",
        primary => b"PRIMARY",
        targets => b"TARGETS",
        multiple => b"MULTIPLE",
        wm_state => b"WM_STATE",
        wm_check => b"_NET_SUPPORTING_WM_CHECK",
        win_type => b"_NET_WM_WINDOW_TYPE",
        win_type_normal => b"_NET_WM_WINDOW_TYPE_NORMAL",
        win_type_menu => b"_NET_WM_WINDOW_TYPE_MENU",
        win_type_popup_menu => b"_NET_WM_WINDOW_TYPE_POPUP_MENU",
        win_type_dropdown_menu => b"_NET_WM_WINDOW_TYPE_DROPDOWN_MENU",
        win_type_tooltip => b"_NET_WM_WINDOW_TYPE_TOOLTIP",
        win_type_utility => b"_NET_WM_WINDOW_TYPE_UTILITY",
        win_type_dnd => b"_NET_WM_WINDOW_TYPE_DND",
        win_type_combo => b"_NET_WM_WINDOW_TYPE_COMBO",
        motif_wm_hints => b"_MOTIF_WM_HINTS" only_if_exists = false,
        wm_hints => b"WM_HINTS",
        mime1 => b"text/plain" only_if_exists = false,
        mime2 => b"blah/blah" only_if_exists = false,
        incr => b"INCR",
        xsettings => b"_XSETTINGS_S0",
        xsettings_setting => b"_XSETTINGS_SETTINGS",
        resource_manager => b"RESOURCE_MANAGER",
        moveresize => b"_NET_WM_MOVERESIZE",
    }
}

struct Settings {
    serial: u32,
    data: HashMap<String, Setting>,
}
struct Setting {
    value: i32,
    last_change: u32,
}

struct Connection {
    inner: xcb::Connection,
    pollfd: PollFd<'static>,
    atoms: Atoms,
    root: x::Window,
    visual: u32,
    wm_window: x::Window,
}

impl std::ops::Deref for Connection {
    type Target = xcb::Connection;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl Connection {
    fn new(display: &str) -> Self {
        let (inner, _) = xcb::Connection::connect_with_extensions(
            Some(display),
            &[xcb::Extension::XFixes, xcb::Extension::RandR],
            &[],
        )
        .unwrap();
        // xfixes init
        let reply = inner
            .wait_for_reply(inner.send_request(&xcb::xfixes::QueryVersion {
                client_major_version: 1,
                client_minor_version: 0,
            }))
            .unwrap();
        assert_eq!(reply.major_version(), 1);

        let fd = unsafe { BorrowedFd::borrow_raw(inner.as_raw_fd()) };
        let pollfd = PollFd::from_borrowed_fd(fd, PollFlags::IN);
        let atoms = Atoms::intern_all(&inner).unwrap();
        let screen = inner.get_setup().roots().next().unwrap();
        let root = screen.root();
        let visual = screen.root_visual();

        let wm_window: x::Window = inner
            .wait_for_reply(inner.send_request(&x::GetProperty {
                delete: false,
                window: root,
                property: atoms.wm_check,
                r#type: x::ATOM_WINDOW,
                long_offset: 0,
                long_length: 1,
            }))
            .expect("Couldn't get WM window")
            .value()[0];

        Self {
            inner,
            pollfd,
            atoms,
            root,
            visual,
            wm_window,
        }
    }

    fn new_window(
        &self,
        parent: x::Window,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        override_redirect: bool,
    ) -> x::Window {
        let wid = self.inner.generate_id();
        let req = x::CreateWindow {
            depth: 0,
            wid,
            parent,
            x,
            y,
            width,
            height,
            border_width: 0,
            class: x::WindowClass::InputOutput,
            visual: self.visual,
            value_list: &[x::Cw::OverrideRedirect(override_redirect)],
        };
        self.inner
            .send_and_check_request(&req)
            .expect("creating window failed");

        wid
    }

    /// Checks events can be sent and received; useful for testing if main thread crashed
    #[track_caller]
    fn is_alive(&self) -> bool {
        let req = &xcb::x::InternAtom {
            only_if_exists: true,
            name: b"WM_HINTS",
        };
        self.wait_for_reply(self.send_request(req))
            .is_ok_and(|res| res.atom() == self.atoms.wm_hints)
    }

    #[track_caller]
    fn map_window(&self, window: x::Window) {
        self.send_and_check_request(&x::MapWindow { window })
            .unwrap();
    }

    #[track_caller]
    fn unmap_window(&self, window: x::Window) {
        self.send_and_check_request(&x::UnmapWindow { window })
            .unwrap();
    }

    #[track_caller]
    fn destroy_window(&self, window: x::Window) {
        self.send_and_check_request(&x::DestroyWindow { window })
            .unwrap();
    }

    #[track_caller]
    fn set_property<P: x::PropEl>(
        &self,
        window: x::Window,
        r#type: x::Atom,
        property: x::Atom,
        data: &[P],
    ) {
        self.send_and_check_request(&x::ChangeProperty {
            mode: x::PropMode::Replace,
            window,
            r#type,
            property,
            data,
        })
        .unwrap();
    }

    #[track_caller]
    #[must_use]
    fn await_event(&mut self) -> xcb::Event {
        if let Some(event) = self.poll_for_event().expect("Failed to poll for event") {
            return event;
        }
        let timeout = timespec_from_millis(100);
        assert!(
            poll(&mut [self.pollfd.clone()], Some(&timeout)).expect("poll failed") > 0,
            "Did not get any X11 events"
        );
        self.pollfd.clear_revents();
        self.poll_for_event()
            .expect("Failed to poll for event after pollfd")
            .unwrap()
    }

    #[track_caller]
    fn get_reply<R: xcb::Request>(
        &self,
        req: &R,
    ) -> <R::Cookie as xcb::CookieWithReplyChecked>::Reply
    where
        R::Cookie: xcb::CookieWithReplyChecked,
    {
        self.wait_for_reply(self.send_request(req)).unwrap()
    }

    #[track_caller]
    fn set_selection_owner(&self, window: x::Window, selection: x::Atom) {
        self.send_and_check_request(&x::SetSelectionOwner {
            owner: window,
            selection,
            time: x::CURRENT_TIME,
        })
        .unwrap();
        let owner = self.get_reply(&x::GetSelectionOwner { selection });

        assert_eq!(window, owner.owner(), "Unexpected selection owner");
    }

    #[track_caller]
    fn await_selection_request(&mut self) -> x::SelectionRequestEvent {
        match self.await_event() {
            xcb::Event::X(x::Event::SelectionRequest(r)) => r,
            other => panic!("Didn't get selection request event, instead got {other:?}"),
        }
    }

    #[track_caller]
    fn await_selection_notify(&mut self) -> x::SelectionNotifyEvent {
        match self.await_event() {
            xcb::Event::X(x::Event::SelectionNotify(r)) => r,
            other => panic!("Didn't get selection notify event, instead got {other:?}"),
        }
    }

    #[track_caller]
    fn send_selection_notify(&self, request: &x::SelectionRequestEvent) {
        self.send_and_check_request(&x::SendEvent {
            propagate: false,
            destination: x::SendEventDest::Window(request.requestor()),
            event_mask: x::EventMask::empty(),
            event: &x::SelectionNotifyEvent::new(
                request.time(),
                request.requestor(),
                request.selection(),
                request.target(),
                request.property(),
            ),
        })
        .unwrap();
    }

    #[track_caller]
    fn await_property_notify(&mut self) -> x::PropertyNotifyEvent {
        match self.await_event() {
            xcb::Event::X(x::Event::PropertyNotify(r)) => r,
            other => panic!("Didn't get property notify event, instead got {other:?}"),
        }
    }

    #[track_caller]
    fn await_button_press(&mut self) -> x::ButtonPressEvent {
        match self.await_event() {
            xcb::Event::X(x::Event::ButtonPress(e)) => e,
            other => panic!("Didn't get button press event, instead got {other:?}"),
        }
    }

    #[track_caller]
    fn get_property_change_events(&self, window: x::Window) {
        self.send_and_check_request(&x::ChangeWindowAttributes {
            window,
            value_list: &[x::Cw::EventMask(x::EventMask::PROPERTY_CHANGE)],
        })
        .unwrap();
    }

    #[track_caller]
    fn get_button_press_events(&self, window: x::Window) {
        self.send_and_check_request(&x::ChangeWindowAttributes {
            window,
            value_list: &[x::Cw::EventMask(x::EventMask::BUTTON_PRESS)],
        })
        .unwrap();
    }

    #[track_caller]
    fn verify_clipboard_owner(&self, window: x::Window) {
        let owner = self.get_reply(&x::GetSelectionOwner {
            selection: self.atoms.clipboard,
        });
        assert_eq!(owner.owner(), window, "Clipboard owner does not match");
    }

    #[track_caller]
    fn await_selection_owner_change(&mut self) -> xcb::xfixes::SelectionNotifyEvent {
        match self.await_event() {
            xcb::Event::XFixes(xcb::xfixes::Event::SelectionNotify(e)) => e,
            other => panic!("Expected XFixes SelectionNotify, got {other:?}"),
        }
    }

    #[track_caller]
    fn get_selection_owner_change_events(&self, enable: bool, window: x::Window) {
        let event_mask = if enable {
            xcb::xfixes::SelectionEventMask::SET_SELECTION_OWNER
        } else {
            xcb::xfixes::SelectionEventMask::empty()
        };
        self.send_and_check_request(&xcb::xfixes::SelectSelectionInput {
            window,
            selection: self.atoms.clipboard,
            event_mask,
        })
        .unwrap();
    }

    #[track_caller]
    fn get_crtc_change_events(&mut self) {
        self.send_and_check_request(&xcb::randr::SelectInput {
            window: self.root,
            enable: xcb::randr::NotifyMask::CRTC_CHANGE,
        })
        .unwrap();
    }

    #[track_caller]
    fn await_crtc_change_events(&mut self, count: u32) {
        for _ in 1..=count {
            match self.await_event() {
                xcb::Event::RandR(xcb::randr::Event::Notify(e))
                    if matches!(e.u(), xcb::randr::NotifyData::Cc(_)) => {}
                other => panic!("Didn't get output change event, instead got {other:?}"),
            }
        }
        assert!(
            self.poll_for_event()
                .expect("Failed to poll for event")
                .is_none()
        );
    }

    #[track_caller]
    fn send_client_message(&self, request: &x::ClientMessageEvent) {
        self.send_and_check_request(&x::SendEvent {
            propagate: false,
            destination: x::SendEventDest::Window(self.root),
            event_mask: x::EventMask::SUBSTRUCTURE_NOTIFY | x::EventMask::SUBSTRUCTURE_REDIRECT,
            event: request,
        })
        .unwrap();
    }

    fn get_xsettings(&self) -> Settings {
        let owner = self
            .get_reply(&x::GetSelectionOwner {
                selection: self.atoms.xsettings,
            })
            .owner();

        let reply = self.get_reply(&x::GetProperty {
            delete: false,
            window: owner,
            property: self.atoms.xsettings_setting,
            r#type: self.atoms.xsettings_setting,
            long_offset: 0,
            long_length: 60,
        });
        assert_eq!(reply.r#type(), self.atoms.xsettings_setting);

        let data = reply.value::<u8>();

        let byte_order = data[0];
        assert_eq!(byte_order, 0);
        let serial = u32::from_le_bytes(data[4..8].try_into().unwrap());
        let num_settings = u32::from_le_bytes(data[8..12].try_into().unwrap());

        let mut current_idx = 12;
        let mut settings = HashMap::new();
        for _ in 0..num_settings {
            assert_eq!(&data[current_idx..current_idx + 2], &[0, 0]);
            let name_len =
                u16::from_le_bytes(data[current_idx + 2..current_idx + 4].try_into().unwrap());

            let padding_start = current_idx + 4 + name_len as usize;
            let name = String::from_utf8(data[current_idx + 4..padding_start].to_vec()).unwrap();
            let num_padding_bytes = (4 - (name_len as usize % 4)) % 4;
            let data_start = padding_start + num_padding_bytes;
            let last_change =
                u32::from_le_bytes(data[data_start..data_start + 4].try_into().unwrap());
            let value =
                i32::from_le_bytes(data[data_start + 4..data_start + 8].try_into().unwrap());

            settings.insert(name, Setting { value, last_change });
            current_idx = data_start + 8;
        }

        Settings {
            serial,
            data: settings,
        }
    }

    fn get_resource_manager(&self) -> Vec<u8> {
        self.get_reply(&x::GetProperty {
            delete: false,
            window: self.root,
            property: self.atoms.resource_manager,
            r#type: x::ATOM_STRING,
            long_offset: 0,
            long_length: u32::MAX,
        })
        .value()
        .to_vec()
    }
}

#[test]
fn dispatch_already_queued_request() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, window);

    connection.set_property(window, x::ATOM_STRING, x::ATOM_WM_NAME, b"queued");
    let timeout = timespec_from_millis(1000);
    assert!(poll(&mut [f.pollfd.clone()], Some(&timeout)).unwrap() > 0);
    f.wait_and_dispatch();
    assert_eq!(
        f.testwl
            .get_surface_data(surface)
            .unwrap()
            .toplevel()
            .title
            .as_deref(),
        Some("queued")
    );
}

#[test]
fn toplevel_flow() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 200, 200, false);

    // Pre-map properties
    connection.set_property(
        window,
        x::ATOM_STRING,
        x::ATOM_WM_NAME,
        c"window".to_bytes(),
    );
    connection.set_property(
        window,
        x::ATOM_STRING,
        x::ATOM_WM_CLASS,
        &[
            c"instance".to_bytes_with_nul(),
            c"class".to_bytes_with_nul(),
        ]
        .concat(),
    );

    let flags = (WmSizeHintsFlags::ProgramMaxSize | WmSizeHintsFlags::ProgramMinSize).bits();
    connection.set_property(
        window,
        x::ATOM_WM_SIZE_HINTS,
        x::ATOM_WM_NORMAL_HINTS,
        &[
            flags, 0, 0, 0, 0, 50, 100, 300, 400, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ],
    );
    connection.set_property(
        window,
        x::ATOM_STRING,
        x::ATOM_WM_NAME,
        c"window".to_bytes(),
    );
    connection.map_window(window);
    f.wait_and_dispatch();

    let reply = connection.get_reply(&x::GetProperty {
        delete: false,
        window,
        property: connection.atoms.wm_state,
        r#type: connection.atoms.wm_state,
        long_offset: 0,
        long_length: 1,
    });
    assert_eq!(reply.value::<u32>(), &[WmState::Normal as u32]);

    let surface = f
        .testwl
        .last_created_surface_id()
        .expect("No surface created!");
    f.configure_and_verify_new_toplevel(&mut connection, window, surface);

    let data = f.testwl.get_surface_data(surface).unwrap();
    assert_eq!(data.toplevel().title, Some("window".into()));
    assert_eq!(data.toplevel().app_id, Some("class".into()));
    assert_eq!(
        data.toplevel().min_size,
        Some(testwl::Vec2 { x: 50, y: 100 })
    );
    assert_eq!(
        data.toplevel().max_size,
        Some(testwl::Vec2 { x: 300, y: 400 })
    );

    // Post map properties
    connection.set_property(
        window,
        x::ATOM_STRING,
        x::ATOM_WM_NAME,
        c"bindow".to_bytes(),
    );
    connection.set_property(
        window,
        x::ATOM_STRING,
        x::ATOM_WM_CLASS,
        c"boink".to_bytes(),
    );
    connection.set_property(
        window,
        x::ATOM_WM_SIZE_HINTS,
        x::ATOM_WM_NORMAL_HINTS,
        &[
            flags, 1, 2, 3, 4, 25, 50, 150, 200, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ],
    );
    f.wait_and_dispatch();
    let data = f.testwl.get_surface_data(surface).unwrap();
    let toplevel = data.toplevel().toplevel.clone();
    assert_eq!(data.toplevel().title, Some("bindow".into()));
    assert_eq!(data.toplevel().app_id, Some("boink".into()));
    assert_eq!(
        data.toplevel().min_size,
        Some(testwl::Vec2 { x: 25, y: 50 })
    );
    assert_eq!(
        data.toplevel().max_size,
        Some(testwl::Vec2 { x: 150, y: 200 })
    );

    connection.unmap_window(window);
    f.wait_and_dispatch();

    let reply = connection.get_reply(&x::GetProperty {
        delete: false,
        window,
        property: connection.atoms.wm_state,
        r#type: connection.atoms.wm_state,
        long_offset: 0,
        long_length: 1,
    });
    assert_eq!(reply.value::<u32>(), &[WmState::Withdrawn as u32]);

    connection.map_window(window);
    f.wait_and_dispatch();
    let surface = f
        .testwl
        .last_created_surface_id()
        .expect("No surface created!");
    f.configure_and_verify_new_toplevel(&mut connection, window, surface);

    f.wm_delete_window(&mut connection, window, surface);

    // Simulate killing client
    drop(connection);
    f.wait_and_dispatch();

    assert!(!toplevel.is_alive());
}

#[test]
fn root_unmap_notify_does_not_disable_new_windows() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let existing_window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    f.map_as_toplevel(&mut connection, existing_window);

    connection
        .send_and_check_request(&x::SendEvent {
            propagate: false,
            destination: x::SendEventDest::Window(connection.root),
            event_mask: x::EventMask::SUBSTRUCTURE_REDIRECT,
            event: &x::UnmapNotifyEvent::new(connection.root, connection.root, false),
        })
        .unwrap();

    // Send an event which triggers the event loop
    connection.unmap_window(existing_window);
    f.wait_and_dispatch();

    let reply = connection.get_reply(&x::GetWindowAttributes {
        window: connection.root,
    });
    assert!(
        reply
            .all_event_masks()
            .contains(x::EventMask::SUBSTRUCTURE_NOTIFY)
    );
    // Assert the mapping of windows continues to work
    let new_window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    f.map_as_toplevel(&mut connection, new_window);
}

#[test]
fn reparent() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let parent = connection.new_window(connection.root, 0, 0, 1, 1, false);
    let child = connection.new_window(parent, 0, 0, 20, 20, false);

    connection
        .send_and_check_request(&x::ReparentWindow {
            window: child,
            parent: connection.root,
            x: 0,
            y: 0,
        })
        .unwrap();

    connection.map_window(child);
    f.wait_and_dispatch();
    let surface = f
        .testwl
        .last_created_surface_id()
        .expect("No surface created!");
    f.configure_and_verify_new_toplevel(&mut connection, child, surface);
}

#[test]
fn window_properties_after_reparent() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let child = connection.new_window(connection.root, 0, 0, 1, 1, true);
    connection.map_window(child);
    f.wait_and_dispatch();
    let child_surface = f
        .testwl
        .last_created_surface_id()
        .expect("No surface created!");
    f.configure_and_verify_new_toplevel(&mut connection, child, child_surface);

    let other = connection.new_window(connection.root, 0, 0, 100, 100, false);
    connection.map_window(other);
    f.wait_and_dispatch();
    let other_surface = f
        .testwl
        .last_created_surface_id()
        .expect("No surface created!");
    f.configure_and_verify_new_toplevel(&mut connection, other, other_surface);

    connection.send_request(&x::UnmapWindow { window: child });
    let parent = connection.new_window(connection.root, 0, 0, 20, 20, false);

    connection.send_request(&x::ReparentWindow {
        window: child,
        parent,
        x: 0,
        y: 0,
    });

    // The server should get the notifications for these properties and shouldn't crash
    connection.set_property(
        child,
        x::ATOM_WM_SIZE_HINTS,
        x::ATOM_WM_NORMAL_HINTS,
        &[16u32, 0, 0, 0, 0, 200, 400],
    );
    connection.set_property(child, x::ATOM_STRING, x::ATOM_WM_NAME, b"title\0");
    connection.set_property(child, x::ATOM_STRING, x::ATOM_WM_CLASS, c"class".to_bytes());

    f.wait_and_dispatch();
}

#[test]
fn input_focus() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let wm_state = connection.atoms.wm_state;

    let conn = std::cell::RefCell::new(&mut connection);
    let check_focus = |win: x::Window| {
        let connection = conn.borrow();
        let focus = connection.get_reply(&x::GetInputFocus {}).focus();
        assert_eq!(win, focus);

        let reply = connection.get_reply(&x::GetProperty {
            delete: false,
            window: connection.root,
            property: connection.atoms.net_active_window,
            r#type: x::ATOM_WINDOW,
            long_offset: 0,
            long_length: 1,
        });

        assert_eq!(&[win], reply.value::<x::Window>());
    };

    let mut create_win = || {
        let mut connection = conn.borrow_mut();
        let win = connection.new_window(connection.root, 0, 0, 20, 20, false);
        connection.map_window(win);
        f.wait_and_dispatch();
        let surface = f
            .testwl
            .last_created_surface_id()
            .expect("No surface created!");
        f.configure_and_verify_new_toplevel(&mut connection, win, surface);
        (win, surface)
    };

    let (win1, surface1) = create_win();
    check_focus(win1);
    let (win2, surface2) = create_win();
    check_focus(win2);

    // Simulate exclusive fullscreen clients that set window state to mimized on focus loss
    conn.borrow()
        .set_property(win1, wm_state, wm_state, &[WmState::Iconic as u32, 0]);

    f.testwl.focus_toplevel(surface1);
    // Seems the event doesn't get caught by wait_and_dispatch...
    std::thread::sleep(std::time::Duration::from_millis(10));
    check_focus(win1);
    assert_eq!(
        conn.borrow()
            .get_reply(&x::GetProperty {
                delete: false,
                window: win1,
                property: wm_state,
                r#type: wm_state,
                long_offset: 0,
                long_length: 1,
            })
            .value::<u32>()
            .first()
            .and_then(|state| WmState::try_from(*state).ok()),
        Some(WmState::Normal)
    );

    f.testwl.unfocus_toplevel();
    std::thread::sleep(std::time::Duration::from_millis(10));
    check_focus(x::WINDOW_NONE);

    f.testwl.focus_toplevel(surface2);
    std::thread::sleep(std::time::Duration::from_millis(10));
    check_focus(win2);

    conn.borrow().destroy_window(win2);
    f.wait_and_dispatch();
    check_focus(x::WINDOW_NONE);

    f.wm_delete_window(&mut connection, win1, surface1);
}

#[test]
fn activation_x11_to_x11() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let window1 = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface1 = f.map_as_toplevel(&mut connection, window1);
    let window2 = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface2 = f.map_as_toplevel(&mut connection, window2);

    f.testwl.focus_toplevel(surface2);
    std::thread::sleep(Duration::from_millis(10));
    connection.send_client_message(&x::ClientMessageEvent::new(
        window1,
        connection.atoms.net_active_window,
        x::ClientMessageData::Data32([2, x::CURRENT_TIME, 0, 0, 0]),
    ));
    f.wait_and_dispatch();

    assert_eq!(f.testwl.get_focused(), Some(surface1));
}

#[test]
fn quick_delete() {
    let mut f = Fixture::new();
    let connection = Connection::new(&f.display);

    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    connection.map_window(window);
    f.wait_and_dispatch();
    let surf = f
        .testwl
        .last_created_surface_id()
        .expect("No surface created");
    connection.set_property(
        window,
        x::ATOM_STRING,
        x::ATOM_WM_NAME,
        c"bindow".to_bytes(),
    );
    connection.set_property(
        window,
        x::ATOM_STRING,
        x::ATOM_WM_CLASS,
        &[c"f".to_bytes_with_nul(), c"ssalc".to_bytes_with_nul()].concat(),
    );
    let flags = (WmSizeHintsFlags::ProgramMaxSize | WmSizeHintsFlags::ProgramMinSize).bits();
    connection.set_property(
        window,
        x::ATOM_WM_SIZE_HINTS,
        x::ATOM_WM_NORMAL_HINTS,
        &[flags, 1, 2, 3, 4, 25, 50, 150, 200],
    );
    connection
        .send_and_check_request(&x::ConfigureWindow {
            window,
            value_list: &[x::ConfigWindow::X(10), x::ConfigWindow::Y(40)],
        })
        .unwrap();
    f.testwl
        .configure_toplevel(surf, 100, 100, vec![xdg_toplevel::State::Activated]);
    connection.destroy_window(window);
    f.wait_and_dispatch();

    assert_eq!(f.testwl.get_surface_data(surf), None);
}

#[test]
fn copy_from_x11() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    f.map_as_toplevel(&mut connection, window);

    connection.set_selection_owner(window, connection.atoms.primary);
    connection.set_selection_owner(window, connection.atoms.clipboard);

    for _ in [connection.atoms.primary, connection.atoms.clipboard] {
        let request = connection.await_selection_request();
        assert_eq!(request.target(), connection.atoms.targets);
        connection.set_property(
            request.requestor(),
            x::ATOM_ATOM,
            request.property(),
            &[connection.atoms.mime1, connection.atoms.mime2],
        );
        connection.send_selection_notify(&request);
    }
    f.wait_and_dispatch();

    struct MimeData {
        mime: x::Atom,
        data: testwl::PasteData,
    }
    let mimes_truth = [
        MimeData {
            mime: connection.atoms.mime1,
            data: testwl::PasteData {
                mime_type: "text/plain".to_string(),
                data: b"hello world".to_vec(),
            },
        },
        MimeData {
            mime: connection.atoms.mime2,
            data: testwl::PasteData {
                mime_type: "blah/blah".to_string(),
                data: vec![1, 2, 3, 4],
            },
        },
    ];

    // When requesting both primary and clipboard simultaneously, the first to be requested erases
    // its TARGETS (which is the correct behavior of a GetProperty request), but the second still
    // tried to use this data and would come up empty.
    let primary_mimes = f.testwl.primary_source_mimes();
    let clipboard_mimes = f.testwl.data_source_mimes();
    assert_eq!(
        primary_mimes.len(),
        mimes_truth.len(),
        "Wrong number of advertised primary mimes: {primary_mimes:?}"
    );
    assert_eq!(
        clipboard_mimes.len(),
        mimes_truth.len(),
        "Wrong number of advertised clipboard mimes: {clipboard_mimes:?}"
    );
    for MimeData { data, .. } in &mimes_truth {
        assert!(
            primary_mimes.contains(&data.mime_type),
            "Missing mime type {}",
            data.mime_type
        );
        assert!(
            clipboard_mimes.contains(&data.mime_type),
            "Missing mime type {}",
            data.mime_type
        );
    }

    // Type annotations hint the compiler to use HRTBs (needed since this closure is reused).
    // See: https://users.rust-lang.org/t/implementation-of-fnonce-is-not-general-enough/68294/3
    let mut send_data_for_mime = |mime: &str, _: &mut testwl::Server| {
        let request = connection.await_selection_request();
        let data = mimes_truth
            .iter()
            .find(|data| data.data.mime_type == mime)
            .unwrap_or_else(|| panic!("Asked for unknown mime: {mime}"));
        connection.set_property(
            request.requestor(),
            data.mime,
            request.property(),
            &data.data.data,
        );
        connection.send_selection_notify(&request);
        true
    };

    let clipboard_data = f.testwl.clipboard_paste_data(&mut send_data_for_mime);
    let primary_data = f.testwl.primary_paste_data(&mut send_data_for_mime);

    for data in [primary_data, clipboard_data] {
        let mut found_mimes = Vec::new();
        for testwl::PasteData { mime_type, data } in data {
            match &mime_type {
                x if x == "text/plain" => {
                    assert_eq!(&data, b"hello world");
                }
                x if x == "blah/blah" => {
                    assert_eq!(&data, &[1, 2, 3, 4]);
                }
                other => panic!("unexpected mime type: {other} ({data:?})"),
            }
            found_mimes.push(mime_type);
        }

        assert!(
            found_mimes.contains(&"text/plain".to_string()),
            "Didn't get mime data for text/plain"
        );
        assert!(
            found_mimes.contains(&"blah/blah".to_string()),
            "Didn't get mime data for blah/blah"
        );
    }
}

#[test]
fn copy_from_wayland() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    connection.get_selection_owner_change_events(true, window);
    f.map_as_toplevel(&mut connection, window);
    let offer = vec![
        testwl::PasteData {
            mime_type: "text/plain".into(),
            data: b"boingloings".to_vec(),
        },
        testwl::PasteData {
            mime_type: "yah/hah".into(),
            data: vec![1, 2, 3, 2, 1],
        },
    ];

    f.testwl.create_data_offer(offer.clone());
    connection.await_selection_owner_change();
    connection.verify_clipboard_owner(connection.wm_window);
    connection.get_selection_owner_change_events(false, window);

    let dest1_atom = connection
        .get_reply(&x::InternAtom {
            name: b"dest1",
            only_if_exists: false,
        })
        .atom();

    connection
        .send_and_check_request(&x::ConvertSelection {
            requestor: window,
            selection: connection.atoms.clipboard,
            target: connection.atoms.targets,
            property: dest1_atom,
            time: x::CURRENT_TIME,
        })
        .unwrap();

    let request = connection.await_selection_notify();
    assert_eq!(request.requestor(), window);
    assert_eq!(request.selection(), connection.atoms.clipboard);
    assert_eq!(request.target(), connection.atoms.targets);
    assert_eq!(request.property(), dest1_atom);

    let reply = connection.get_reply(&x::GetProperty {
        delete: true,
        window,
        property: dest1_atom,
        r#type: x::ATOM_ATOM,
        long_offset: 0,
        long_length: 10,
    });
    let targets: &[x::Atom] = reply.value();
    assert_eq!(targets.len(), 2);

    for testwl::PasteData { mime_type, data } in offer {
        let atom = connection
            .get_reply(&x::InternAtom {
                only_if_exists: true,
                name: mime_type.as_bytes(),
            })
            .atom();
        assert_ne!(atom, x::ATOM_NONE);
        assert!(targets.contains(&atom));

        std::thread::sleep(std::time::Duration::from_millis(50));
        connection
            .send_and_check_request(&x::ConvertSelection {
                requestor: window,
                selection: connection.atoms.clipboard,
                target: atom,
                property: dest1_atom,
                time: x::CURRENT_TIME,
            })
            .unwrap();

        f.wait_and_dispatch();
        let request = connection.await_selection_notify();
        assert_eq!(request.requestor(), window);
        assert_eq!(request.selection(), connection.atoms.clipboard);
        assert_eq!(request.target(), atom);
        assert_eq!(request.property(), dest1_atom);

        let val: Vec<u8> = connection
            .get_reply(&x::GetProperty {
                delete: true,
                window,
                property: dest1_atom,
                r#type: x::ATOM_ANY,
                long_offset: 0,
                long_length: 10,
            })
            .value()
            .to_vec();

        assert_eq!(val, data);
    }
}

#[test]
fn drag_from_wayland() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, window);

    let intern = |name: &[u8]| {
        connection
            .get_reply(&x::InternAtom {
                only_if_exists: false,
                name,
            })
            .atom()
    };
    let aware = intern(b"XdndAware");
    let enter = intern(b"XdndEnter");
    let position = intern(b"XdndPosition");
    let status = intern(b"XdndStatus");
    let drop = intern(b"XdndDrop");
    let finished = intern(b"XdndFinished");
    let selection = intern(b"XdndSelection");
    let copy = intern(b"XdndActionCopy");
    let uri_list = intern(b"text/uri-list");
    let dest = intern(b"dest1");
    connection.set_property(window, x::ATOM_ATOM, aware, &[5u32]);

    let data = b"file:///tmp/a.txt\r\n".to_vec();
    f.testwl.start_drag(
        surface,
        5.0,
        5.0,
        vec![testwl::PasteData {
            mime_type: "text/uri-list".into(),
            data: data.clone(),
        }],
    );
    f.wait_and_dispatch();

    let mut message = || match connection.await_event() {
        xcb::Event::X(x::Event::ClientMessage(e)) => {
            let x::ClientMessageData::Data32(data) = e.data() else {
                panic!("XDND message is not 32 bit");
            };
            (e.r#type(), data)
        }
        other => panic!("Expected XDND client message, got {other:?}"),
    };
    let (ty, data32) = message();
    assert_eq!(ty, enter);
    assert_eq!(data32[1] >> 24, 5);
    assert_eq!(data32[2], uri_list.resource_id());
    let source = data32[0];
    let (ty, data32) = message();
    assert_eq!(ty, position);
    assert_eq!(data32[2], (5 << 16) | 5);
    assert_eq!(data32[4], copy.resource_id());

    let source_window = <x::Window as xcb::XidNew>::new(source);
    fn reply(connection: &Connection, to: x::Window, r#type: x::Atom, data: [u32; 5]) {
        connection
            .send_and_check_request(&x::SendEvent {
                propagate: false,
                destination: x::SendEventDest::Window(to),
                event_mask: x::EventMask::empty(),
                event: &x::ClientMessageEvent::new(to, r#type, x::ClientMessageData::Data32(data)),
            })
            .unwrap();
    }
    reply(
        &connection,
        source_window,
        status,
        [window.resource_id(), 1, 0, 0, copy.resource_id()],
    );
    f.wait_and_dispatch();
    assert_eq!(f.testwl.drag_accepted(), Some("text/uri-list"));

    f.testwl.drop_drag();
    f.wait_and_dispatch();
    let (ty, _) = match connection.await_event() {
        xcb::Event::X(x::Event::ClientMessage(e)) => (e.r#type(), ()),
        other => panic!("Expected XdndDrop, got {other:?}"),
    };
    assert_eq!(ty, drop);

    connection
        .send_and_check_request(&x::ConvertSelection {
            requestor: window,
            selection,
            target: uri_list,
            property: dest,
            time: x::CURRENT_TIME,
        })
        .unwrap();
    f.wait_and_dispatch();
    let notify = connection.await_selection_notify();
    assert_eq!(notify.property(), dest);
    let val: Vec<u8> = connection
        .get_reply(&x::GetProperty {
            delete: true,
            window,
            property: dest,
            r#type: x::ATOM_ANY,
            long_offset: 0,
            long_length: 100,
        })
        .value()
        .to_vec();
    assert_eq!(val, data);

    reply(
        &connection,
        source_window,
        finished,
        [window.resource_id(), 1, copy.resource_id(), 0, 0],
    );
    f.wait_and_dispatch();
    assert!(f.testwl.drag_finished());
}

#[test]
fn drag_from_wayland_reject_clears_offer_actions() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, window);
    let aware = xdnd_atom(&connection, b"XdndAware");
    let enter = xdnd_atom(&connection, b"XdndEnter");
    let position = xdnd_atom(&connection, b"XdndPosition");
    let status = xdnd_atom(&connection, b"XdndStatus");
    let drop = xdnd_atom(&connection, b"XdndDrop");
    let leave = xdnd_atom(&connection, b"XdndLeave");
    connection.set_property(window, x::ATOM_ATOM, aware, &[5u32]);
    f.testwl.start_drag(
        surface,
        5.0,
        5.0,
        vec![testwl::PasteData {
            mime_type: "text/uri-list".into(),
            data: b"file:///tmp/a.txt\r\n".to_vec(),
        }],
    );
    f.wait_and_dispatch();

    let mut source_window = None;
    for _ in 0..50 {
        f.wait_and_dispatch();
        while let Some(event) = connection.poll_for_event().unwrap() {
            let xcb::Event::X(x::Event::ClientMessage(e)) = event else {
                continue;
            };
            let x::ClientMessageData::Data32(data) = e.data() else {
                continue;
            };
            if e.window() == window && e.r#type() == enter {
                source_window = Some(<x::Window as xcb::XidNew>::new(data[0]));
            } else if e.window() == window && e.r#type() == position {
                assert_eq!(data[4], xdnd_atom(&connection, b"XdndActionCopy").resource_id());
            }
        }
        if source_window.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let source_window = source_window.expect("no XdndEnter received");
    send_xdnd_client_message(
        &connection,
        source_window,
        status,
        [window.resource_id(), 0, 0, 0, 0],
    );
    f.wait_and_dispatch();
    assert_eq!(f.testwl.drag_accepted(), None);
    assert_eq!(f.testwl.drag_offer_actions(), Some((0, 0)));

    f.testwl.drop_drag();
    let mut saw_drop = false;
    let mut saw_leave = false;
    for _ in 0..50 {
        f.wait_and_dispatch();
        while let Some(event) = connection.poll_for_event().unwrap() {
            let xcb::Event::X(x::Event::ClientMessage(e)) = event else {
                continue;
            };
            if e.window() == window && e.r#type() == drop {
                saw_drop = true;
            }
            if e.window() == window && e.r#type() == leave {
                saw_leave = true;
            }
        }
        if saw_leave {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(saw_leave, "rejected drop did not send XdndLeave");
    assert!(!saw_drop, "rejected drop must not send XdndDrop");
    assert!(!f.testwl.drag_finished());
}

#[test]
fn drag_from_wayland_v5_finished_requires_success_and_copy() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, window);
    let aware = xdnd_atom(&connection, b"XdndAware");
    let enter = xdnd_atom(&connection, b"XdndEnter");
    let status = xdnd_atom(&connection, b"XdndStatus");
    let drop = xdnd_atom(&connection, b"XdndDrop");
    let finished = xdnd_atom(&connection, b"XdndFinished");
    let copy = xdnd_atom(&connection, b"XdndActionCopy");
    connection.set_property(window, x::ATOM_ATOM, aware, &[5u32]);
    f.testwl.start_drag(
        surface,
        5.0,
        5.0,
        vec![testwl::PasteData {
            mime_type: "text/uri-list".into(),
            data: b"file:///tmp/a.txt\r\n".to_vec(),
        }],
    );
    f.wait_and_dispatch();
    let mut source_window = None;
    for _ in 0..50 {
        f.wait_and_dispatch();
        while let Some(event) = connection.poll_for_event().unwrap() {
            let xcb::Event::X(x::Event::ClientMessage(e)) = event else {
                continue;
            };
            let x::ClientMessageData::Data32(data) = e.data() else {
                continue;
            };
            if e.window() == window && e.r#type() == enter {
                source_window = Some(<x::Window as xcb::XidNew>::new(data[0]));
            }
        }
        if source_window.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let source_window = source_window.expect("no XdndEnter received");
    send_xdnd_client_message(
        &connection,
        source_window,
        status,
        [window.resource_id(), 1, 0, 0, copy.resource_id()],
    );
    f.wait_and_dispatch();
    f.testwl.drop_drag();
    for _ in 0..50 {
        f.wait_and_dispatch();
        let mut got_drop = false;
        while let Some(event) = connection.poll_for_event().unwrap() {
            if let xcb::Event::X(x::Event::ClientMessage(e)) = event
                && e.window() == window
                && e.r#type() == drop
            {
                got_drop = true;
            }
        }
        if got_drop {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // v5 success bit set but action is None/wrong -> rejected, cleanup only.
    send_xdnd_client_message(
        &connection,
        source_window,
        finished,
        [window.resource_id(), 1, 0, 0, 0],
    );
    f.wait_and_dispatch();
    assert!(
        !f.testwl.drag_finished(),
        "v5 XdndFinished with non-Copy action reported success"
    );
    // Late correct finish after end must not resurrect the offer.
    send_xdnd_client_message(
        &connection,
        source_window,
        finished,
        [window.resource_id(), 1, copy.resource_id(), 0, 0],
    );
    f.wait_and_dispatch();
    assert!(!f.testwl.drag_finished());
}

#[test]
fn drag_from_wayland_v3_finished_uses_old_success_semantics() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, window);
    let aware = xdnd_atom(&connection, b"XdndAware");
    let enter = xdnd_atom(&connection, b"XdndEnter");
    let status = xdnd_atom(&connection, b"XdndStatus");
    let drop = xdnd_atom(&connection, b"XdndDrop");
    let finished = xdnd_atom(&connection, b"XdndFinished");
    let copy = xdnd_atom(&connection, b"XdndActionCopy");
    connection.set_property(window, x::ATOM_ATOM, aware, &[3u32]);
    f.testwl.start_drag(
        surface,
        5.0,
        5.0,
        vec![testwl::PasteData {
            mime_type: "text/uri-list".into(),
            data: b"file:///tmp/a.txt\r\n".to_vec(),
        }],
    );
    f.wait_and_dispatch();
    let mut source_window = None;
    for _ in 0..50 {
        f.wait_and_dispatch();
        while let Some(event) = connection.poll_for_event().unwrap() {
            let xcb::Event::X(x::Event::ClientMessage(e)) = event else {
                continue;
            };
            let x::ClientMessageData::Data32(data) = e.data() else {
                continue;
            };
            if e.window() == window && e.r#type() == enter {
                assert_eq!(data[1] >> 24, 3);
                source_window = Some(<x::Window as xcb::XidNew>::new(data[0]));
            }
        }
        if source_window.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let source_window = source_window.expect("no XdndEnter received");
    send_xdnd_client_message(
        &connection,
        source_window,
        status,
        [window.resource_id(), 1, 0, 0, copy.resource_id()],
    );
    f.wait_and_dispatch();
    f.testwl.drop_drag();
    for _ in 0..50 {
        f.wait_and_dispatch();
        let mut got_drop = false;
        while let Some(event) = connection.poll_for_event().unwrap() {
            if let xcb::Event::X(x::Event::ClientMessage(e)) = event
                && e.window() == window
                && e.r#type() == drop
            {
                got_drop = true;
            }
        }
        if got_drop {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // v3 has no success/action fields: Finished means success regardless.
    send_xdnd_client_message(
        &connection,
        source_window,
        finished,
        [window.resource_id(), 0, 0, 0, 0],
    );
    f.wait_and_dispatch();
    assert!(
        f.testwl.drag_finished(),
        "v3 XdndFinished must keep legacy success semantics"
    );
}

#[test]
fn drag_from_wayland_mime_atoms() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, window);

    let intern = |name: &[u8]| {
        connection
            .get_reply(&x::InternAtom {
                only_if_exists: false,
                name,
            })
            .atom()
    };
    let aware = intern(b"XdndAware");
    let enter = intern(b"XdndEnter");
    let position = intern(b"XdndPosition");
    let status = intern(b"XdndStatus");
    let selection = intern(b"XdndSelection");
    let copy = intern(b"XdndActionCopy");
    let utf8 = intern(b"UTF8_STRING");
    let literal_utf8 = intern(b"text/plain;charset=utf-8");
    let image = intern(b"image/png");
    let dest = intern(b"dest1");
    connection.set_property(window, x::ATOM_ATOM, aware, &[5u32]);

    let text_data = b"hello from wayland".to_vec();
    f.testwl.start_drag(
        surface,
        5.0,
        5.0,
        vec![
            testwl::PasteData {
                mime_type: "text/plain;charset=utf-8".into(),
                data: text_data.clone(),
            },
            testwl::PasteData {
                mime_type: "image/png".into(),
                data: vec![1, 2, 3],
            },
        ],
    );
    f.wait_and_dispatch();

    let mut message = || match connection.await_event() {
        xcb::Event::X(x::Event::ClientMessage(e)) => {
            let x::ClientMessageData::Data32(data) = e.data() else {
                panic!("XDND message is not 32 bit");
            };
            (e.r#type(), data)
        }
        other => panic!("Expected XDND client message, got {other:?}"),
    };
    let (ty, data32) = message();
    assert_eq!(ty, enter);
    let source = data32[0];
    let source_window = <x::Window as xcb::XidNew>::new(source);
    // First three advertised types include UTF8_STRING, the literal MIME atom, and image/png.
    let first_types = [data32[2], data32[3], data32[4]];
    assert!(first_types.contains(&utf8.resource_id()));
    assert!(first_types.contains(&literal_utf8.resource_id()));
    assert!(first_types.contains(&image.resource_id()));
    let (ty, data32) = message();
    assert_eq!(ty, position);
    assert_eq!(data32[2], (5 << 16) | 5);
    assert_eq!(data32[4], copy.resource_id());

    // Target lists the rest through TARGETS.
    connection
        .send_and_check_request(&x::ConvertSelection {
            requestor: window,
            selection,
            target: connection.atoms.targets,
            property: dest,
            time: x::CURRENT_TIME,
        })
        .unwrap();
    f.wait_and_dispatch();
    let notify = connection.await_selection_notify();
    assert_eq!(notify.property(), dest);
    let reply = connection.get_reply(&x::GetProperty {
        delete: true,
        window,
        property: dest,
        r#type: x::ATOM_ATOM,
        long_offset: 0,
        long_length: 100,
    });
    let advertised: Vec<x::Atom> = reply.value::<x::Atom>().to_vec();
    assert!(advertised.contains(&utf8));
    assert!(advertised.contains(&literal_utf8));
    assert!(advertised.contains(&image));

    fn send_reply(connection: &Connection, to: x::Window, r#type: x::Atom, data: [u32; 5]) {
        connection
            .send_and_check_request(&x::SendEvent {
                propagate: false,
                destination: x::SendEventDest::Window(to),
                event_mask: x::EventMask::empty(),
                event: &x::ClientMessageEvent::new(to, r#type, x::ClientMessageData::Data32(data)),
            })
            .unwrap();
    }
    send_reply(
        &connection,
        source_window,
        status,
        [window.resource_id(), 1, 0, 0, copy.resource_id()],
    );
    f.wait_and_dispatch();

    // Request through the UTF8_STRING alias; data comes from text/plain;charset=utf-8.
    connection
        .send_and_check_request(&x::ConvertSelection {
            requestor: window,
            selection,
            target: utf8,
            property: dest,
            time: x::CURRENT_TIME,
        })
        .unwrap();
    f.wait_and_dispatch();
    let notify = connection.await_selection_notify();
    assert_eq!(notify.target(), utf8);
    assert_eq!(notify.property(), dest);
    let value: Vec<u8> = connection
        .get_reply(&x::GetProperty {
            delete: true,
            window,
            property: dest,
            r#type: x::ATOM_ANY,
            long_offset: 0,
            long_length: 100,
        })
        .value()
        .to_vec();
    assert_eq!(value, text_data);
}

#[test]
fn drag_from_wayland_incr() {
    const BYTES: usize = 4096;
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, window);

    let intern = |name: &[u8]| {
        connection
            .get_reply(&x::InternAtom {
                only_if_exists: false,
                name,
            })
            .atom()
    };
    let aware = intern(b"XdndAware");
    let enter = intern(b"XdndEnter");
    let position = intern(b"XdndPosition");
    let status = intern(b"XdndStatus");
    let drop = intern(b"XdndDrop");
    let finished = intern(b"XdndFinished");
    let selection = intern(b"XdndSelection");
    let copy = intern(b"XdndActionCopy");
    let image = intern(b"image/png");
    let dest = intern(b"dest1");
    connection.set_property(window, x::ATOM_ATOM, aware, &[5u32]);

    let data: Vec<u8> = std::iter::successors(Some(0u8), |n| Some(n.wrapping_add(7)))
        .take(BYTES)
        .collect();
    f.testwl.start_drag(
        surface,
        5.0,
        5.0,
        vec![testwl::PasteData {
            mime_type: "image/png".into(),
            data: data.clone(),
        }],
    );
    f.wait_and_dispatch();

    let mut message = || match connection.await_event() {
        xcb::Event::X(x::Event::ClientMessage(e)) => {
            let x::ClientMessageData::Data32(data) = e.data() else {
                panic!("XDND message is not 32 bit");
            };
            (e.r#type(), data)
        }
        other => panic!("Expected XDND client message, got {other:?}"),
    };
    let (ty, data32) = message();
    assert_eq!(ty, enter);
    assert_eq!(data32[2], image.resource_id());
    let source = data32[0];
    let source_window = <x::Window as xcb::XidNew>::new(source);
    let (ty, data32) = message();
    assert_eq!(ty, position);
    assert_eq!(data32[2], (5 << 16) | 5);
    assert_eq!(data32[4], copy.resource_id());

    fn send_reply(connection: &Connection, to: x::Window, r#type: x::Atom, data: [u32; 5]) {
        connection
            .send_and_check_request(&x::SendEvent {
                propagate: false,
                destination: x::SendEventDest::Window(to),
                event_mask: x::EventMask::empty(),
                event: &x::ClientMessageEvent::new(to, r#type, x::ClientMessageData::Data32(data)),
            })
            .unwrap();
    }
    send_reply(
        &connection,
        source_window,
        status,
        [window.resource_id(), 1, 0, 0, copy.resource_id()],
    );
    f.wait_and_dispatch();

    f.testwl.drop_drag();
    f.wait_and_dispatch();
    let (ty, _) = match connection.await_event() {
        xcb::Event::X(x::Event::ClientMessage(e)) => (e.r#type(), ()),
        other => panic!("Expected XdndDrop, got {other:?}"),
    };
    assert_eq!(ty, drop);

    connection
        .send_and_check_request(&x::ConvertSelection {
            requestor: window,
            selection,
            target: image,
            property: dest,
            time: x::CURRENT_TIME,
        })
        .unwrap();
    f.wait_and_dispatch();
    let notify = connection.await_selection_notify();
    assert_eq!(notify.property(), dest);

    connection.get_property_change_events(window);
    let reply = connection.get_reply(&x::GetProperty {
        delete: true,
        window,
        property: dest,
        r#type: x::ATOM_ANY,
        long_offset: 0,
        long_length: 100,
    });
    assert_eq!(reply.r#type(), connection.atoms.incr);
    assert_eq!(reply.value::<u32>(), &[BYTES as u32]);

    let delete_property = connection.await_property_notify();
    assert_eq!(delete_property.state(), x::Property::Delete);
    assert_eq!(delete_property.atom(), dest);

    for (idx, chunk) in data.chunks(500).chain([]).enumerate() {
        let new_property = connection.await_property_notify();
        assert_eq!(new_property.state(), x::Property::NewValue, "chunk {idx}");
        assert_eq!(new_property.atom(), dest, "chunk {idx}");

        let incr_reply = connection.get_reply(&x::GetProperty {
            delete: true,
            window,
            property: dest,
            r#type: x::ATOM_ANY,
            long_offset: 0,
            long_length: 200,
        });
        assert_eq!(incr_reply.r#type(), image, "chunk {idx}");
        assert_eq!(incr_reply.value::<u8>(), chunk, "chunk {idx}");

        let delete_property = connection.await_property_notify();
        assert_eq!(delete_property.state(), x::Property::Delete, "chunk {idx}");
        assert_eq!(delete_property.atom(), dest, "chunk {idx}");
    }

    send_reply(
        &connection,
        source_window,
        finished,
        [window.resource_id(), 1, copy.resource_id(), 0, 0],
    );
    f.wait_and_dispatch();
    assert!(f.testwl.drag_finished());
}

fn find_xdnd_proxy(connection: &Connection) -> x::Window {
    let xdnd_aware = connection
        .get_reply(&x::InternAtom {
            only_if_exists: false,
            name: b"XdndAware",
        })
        .atom();
    for _ in 0..200 {
        let tree = connection.get_reply(&x::QueryTree {
            window: connection.root,
        });
        for child in tree.children() {
            if *child == connection.wm_window {
                continue;
            }
            let attrs = connection.get_reply(&x::GetWindowAttributes { window: *child });
            if attrs.map_state() != x::MapState::Viewable || !attrs.override_redirect() {
                continue;
            }
            let prop = connection.get_reply(&x::GetProperty {
                delete: false,
                window: *child,
                property: xdnd_aware,
                r#type: x::ATOM_ANY,
                long_offset: 0,
                long_length: 1,
            });
            if prop.value::<u32>().first() == Some(&5) {
                return *child;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("XDND proxy window not found");
}

fn send_xdnd_client_message(
    connection: &Connection,
    to: x::Window,
    r#type: x::Atom,
    data: [u32; 5],
) {
    connection
        .send_and_check_request(&x::SendEvent {
            propagate: false,
            destination: x::SendEventDest::Window(to),
            event_mask: x::EventMask::empty(),
            event: &x::ClientMessageEvent::new(to, r#type, x::ClientMessageData::Data32(data)),
        })
        .unwrap();
}

fn xdnd_atom(connection: &Connection, name: &[u8]) -> x::Atom {
    connection
        .get_reply(&x::InternAtom {
            only_if_exists: false,
            name,
        })
        .atom()
}

/// Start an X11-originated drag: press, take XdndSelection, answer TARGETS,
/// and wait for the satellite's Wayland drag source.
fn begin_x11_source_drag(
    f: &mut Fixture,
    connection: &mut Connection,
    window: x::Window,
    surface: testwl::SurfaceId,
    serial: u32,
    targets: &[x::Atom],
) -> x::Window {
    f.testwl.move_pointer_to(surface, 5.0, 5.0);
    f.wait_and_dispatch();
    f.testwl.pointer_button(serial, 0, 0x110, true);
    f.wait_and_dispatch();
    let xdnd_selection = xdnd_atom(connection, b"XdndSelection");
    connection.set_selection_owner(window, xdnd_selection);
    f.wait_and_dispatch();
    let request = loop {
        match connection.await_event() {
            xcb::Event::X(x::Event::SelectionRequest(r)) => break r,
            xcb::Event::X(x::Event::SelectionClear(_))
            | xcb::Event::X(x::Event::ClientMessage(_))
            | xcb::Event::X(x::Event::MotionNotify(_))
            | xcb::Event::X(x::Event::ButtonRelease(_)) => continue,
            other => panic!("Didn't get selection request event, instead got {other:?}"),
        }
    };
    assert_eq!(request.selection(), xdnd_selection);
    assert_eq!(request.target(), connection.atoms.targets);
    connection.set_property(
        request.requestor(),
        x::ATOM_ATOM,
        request.property(),
        targets,
    );
    connection.send_selection_notify(&request);
    f.wait_and_dispatch();
    for _ in 0..20 {
        f.wait_and_dispatch();
        if f.testwl.drag_started() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(f.testwl.drag_started(), "satellite did not start drag");
    find_xdnd_proxy(connection)
}

/// Pump the fixture for a short fixed window and collect XDND client messages,
/// ButtonRelease events, and KeyPress events delivered to the test client.
fn pump_events(
    f: &mut Fixture,
    connection: &mut Connection,
    wait_ms: u64,
) -> (
    Vec<(x::Window, x::Atom, [u32; 5])>,
    usize,
    Vec<(x::Window, x::Keycode)>,
) {
    let start = Instant::now();
    let mut messages = Vec::new();
    let mut releases = 0;
    let mut keys = Vec::new();
    loop {
        f.wait_and_dispatch();
        while let Some(event) = connection.poll_for_event().unwrap() {
            match event {
                xcb::Event::X(x::Event::ClientMessage(e)) => {
                    if let x::ClientMessageData::Data32(data) = e.data() {
                        messages.push((e.window(), e.r#type(), data));
                    }
                }
                xcb::Event::X(x::Event::ButtonRelease(_)) => releases += 1,
                xcb::Event::X(x::Event::KeyPress(e)) => keys.push((e.event(), e.detail())),
                _ => {}
            }
        }
        if start.elapsed() >= Duration::from_millis(wait_ms) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    (messages, releases, keys)
}

fn pump_xdnd_events(
    f: &mut Fixture,
    connection: &mut Connection,
    wait_ms: u64,
) -> (Vec<(x::Window, x::Atom, [u32; 5])>, usize) {
    let (messages, releases, _) = pump_events(f, connection, wait_ms);
    (messages, releases)
}

#[test]
fn drag_from_x11_to_wayland() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, window);

    // Press the left pointer button over the X11 window; this serial must be used for
    // wl_data_device.start_drag.
    f.testwl.move_pointer_to(surface, 5.0, 5.0);
    f.wait_and_dispatch();
    f.testwl.pointer_button(77, 0, 0x110, true);
    f.wait_and_dispatch();

    let intern = |name: &[u8]| {
        connection
            .get_reply(&x::InternAtom {
                only_if_exists: false,
                name,
            })
            .atom()
    };
    let xdnd_selection = intern(b"XdndSelection");
    let xdnd_enter = intern(b"XdndEnter");
    let xdnd_position = intern(b"XdndPosition");
    let xdnd_status = intern(b"XdndStatus");
    let xdnd_finished = intern(b"XdndFinished");
    let copy = intern(b"XdndActionCopy");
    let uri_list = intern(b"text/uri-list");
    let image = intern(b"image/png");

    connection.set_selection_owner(window, xdnd_selection);
    f.wait_and_dispatch();

    // Satellite asks the X11 source for its TARGETS list.
    let request = connection.await_selection_request();
    assert_eq!(request.selection(), xdnd_selection);
    assert_eq!(request.target(), connection.atoms.targets);
    connection.set_property(
        request.requestor(),
        x::ATOM_ATOM,
        request.property(),
        &[uri_list, image],
    );
    connection.send_selection_notify(&request);
    f.wait_and_dispatch();

    // The satellite only takes the Wayland pointer grab after the X11 source
    // announces the proxy as its XDND destination via XdndEnter.
    let proxy = find_xdnd_proxy(&connection);
    send_xdnd_client_message(
        &connection,
        proxy,
        xdnd_enter,
        [
            window.resource_id(),
            5 << 24,
            uri_list.resource_id(),
            image.resource_id(),
            0,
        ],
    );
    // Satellite starts a Wayland drag with the stored press serial.
    for _ in 0..20 {
        f.wait_and_dispatch();
        if f.testwl.drag_started() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(f.testwl.drag_started(), "satellite did not start drag");
    assert_eq!(f.testwl.drag_serial(), Some(77));
    let mimes = f.testwl.drag_source_mimes();
    assert!(mimes.contains(&"text/uri-list".to_string()), "{mimes:?}");
    assert!(mimes.contains(&"image/png".to_string()), "{mimes:?}");

    send_xdnd_client_message(
        &connection,
        proxy,
        xdnd_position,
        [
            window.resource_id(),
            0,
            (5 << 16) | 5,
            x::CURRENT_TIME,
            copy.resource_id(),
        ],
    );
    // Expect XdndStatus back at the source window.
    for _ in 0..20 {
        f.wait_and_dispatch();
        if let Some(xcb::Event::X(x::Event::ClientMessage(e))) =
            connection.poll_for_event().unwrap()
        {
            if e.r#type() == xdnd_status {
                let x::ClientMessageData::Data32(data) = e.data() else {
                    panic!("status not 32-bit");
                };
                assert_eq!(data[0], proxy.resource_id());
                assert_ne!(data[1] & 1, 0);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    // Wayland target accepts a MIME type.
    f.testwl.drag_source_target(Some("text/uri-list".into()));
    f.wait_and_dispatch();

    // Target requests the data; satellite converts it from the X11 source.
    let payload = b"file:///tmp/from-x11.txt\r\n".to_vec();
    let mut file = f.testwl.drag_source_send_request("text/uri-list");
    let request = loop {
        f.wait_and_dispatch();
        match connection.await_event() {
            xcb::Event::X(x::Event::SelectionRequest(r)) => break r,
            xcb::Event::X(x::Event::ClientMessage(_))
            | xcb::Event::X(x::Event::MotionNotify(_))
            | xcb::Event::X(x::Event::ButtonRelease(_)) => continue,
            other => panic!("Expected SelectionRequest, got {other:?}"),
        }
    };
    assert_eq!(request.selection(), xdnd_selection);
    assert_eq!(request.target(), uri_list);
    connection.set_property(request.requestor(), uri_list, request.property(), &payload);
    connection.send_selection_notify(&request);

    let mut got = Vec::new();
    use std::io::Read;
    for _ in 0..100 {
        f.wait_and_dispatch();
        if got.len() < payload.len() {
            let mut chunk = [0u8; 1024];
            match file.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => got.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("read failed: {e}"),
            }
        } else {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(got, payload);

    // A second MIME type can be requested from the same X11 source.
    let image_payload = vec![0x89, 0x50, 0x4e, 0x47, 1, 2, 3, 4];
    let mut image_file = f.testwl.drag_source_send_request("image/png");
    let request = loop {
        f.wait_and_dispatch();
        match connection.await_event() {
            xcb::Event::X(x::Event::SelectionRequest(r)) => break r,
            xcb::Event::X(x::Event::ClientMessage(_))
            | xcb::Event::X(x::Event::MotionNotify(_))
            | xcb::Event::X(x::Event::ButtonRelease(_)) => continue,
            other => panic!("Expected SelectionRequest, got {other:?}"),
        }
    };
    assert_eq!(request.selection(), xdnd_selection);
    assert_eq!(request.target(), image);
    connection.set_property(
        request.requestor(),
        image,
        request.property(),
        &image_payload,
    );
    connection.send_selection_notify(&request);
    let mut got_image = Vec::new();
    for _ in 0..100 {
        f.wait_and_dispatch();
        if got_image.len() < image_payload.len() {
            let mut chunk = [0u8; 64];
            match image_file.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => got_image.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("read failed: {e}"),
            }
        } else {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(got_image, image_payload);

    // Wayland drop and finish are translated to XdndFinished for the X11 source.
    f.testwl.drag_source_drop_performed();
    f.testwl.drag_source_finished();
    for _ in 0..50 {
        f.wait_and_dispatch();
        if let Some(xcb::Event::X(x::Event::ClientMessage(e))) =
            connection.poll_for_event().unwrap()
        {
            if e.r#type() == xdnd_finished {
                let x::ClientMessageData::Data32(data) = e.data() else {
                    panic!("finished not 32-bit");
                };
                assert_eq!(data[0], proxy.resource_id());
                assert_eq!(data[1] & 1, 1);
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("did not receive XdndFinished at the X11 source");
}

#[test]
fn drag_from_x11_to_x11_target() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let source = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let source_surface = f.map_as_toplevel(&mut connection, source);
    let target = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let target_surface = f.map_as_toplevel(&mut connection, target);

    let intern = |name: &[u8]| {
        connection
            .get_reply(&x::InternAtom {
                only_if_exists: false,
                name,
            })
            .atom()
    };
    let xdnd_selection = intern(b"XdndSelection");
    let xdnd_aware = intern(b"XdndAware");
    let xdnd_enter = intern(b"XdndEnter");
    let xdnd_position = intern(b"XdndPosition");
    let xdnd_status = intern(b"XdndStatus");
    let xdnd_drop = intern(b"XdndDrop");
    let xdnd_finished = intern(b"XdndFinished");
    let copy = intern(b"XdndActionCopy");
    let uri_list = intern(b"text/uri-list");
    connection.set_property(target, x::ATOM_ATOM, xdnd_aware, &[5u32]);

    f.testwl.move_pointer_to(source_surface, 5.0, 5.0);
    f.wait_and_dispatch();
    f.testwl.pointer_button(91, 0, 0x110, true);
    f.wait_and_dispatch();

    connection.set_selection_owner(source, xdnd_selection);
    f.wait_and_dispatch();
    let request = connection.await_selection_request();
    assert_eq!(request.selection(), xdnd_selection);
    assert_eq!(request.target(), connection.atoms.targets);
    connection.set_property(
        request.requestor(),
        x::ATOM_ATOM,
        request.property(),
        &[uri_list],
    );
    connection.send_selection_notify(&request);
    f.wait_and_dispatch();
    let entry_proxy = find_xdnd_proxy(&connection);
    send_xdnd_client_message(
        &connection,
        entry_proxy,
        xdnd_enter,
        [source.resource_id(), 5 << 24, uri_list.resource_id(), 0, 0],
    );
    for _ in 0..20 {
        f.wait_and_dispatch();
        if f.testwl.drag_started() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(f.testwl.drag_started());

    // Host compositor reports our drag source hovering one of our own X11 windows.
    f.testwl.drag_local_enter(target_surface, 5.0, 5.0);
    f.wait_and_dispatch();

    let mut proxy = None;
    let mut got_enter = false;
    let mut got_position = false;
    for _ in 0..50 {
        f.wait_and_dispatch();
        while let Some(event) = connection.poll_for_event().unwrap() {
            let xcb::Event::X(x::Event::ClientMessage(e)) = event else {
                continue;
            };
            let x::ClientMessageData::Data32(data) = e.data() else {
                continue;
            };
            if e.r#type() == xdnd_enter && e.window() == target {
                let source_win = <x::Window as xcb::XidNew>::new(data[0]);
                if source_win != source {
                    proxy = Some(source_win);
                }
                got_enter = true;
                assert_eq!(data[1] >> 24, 5);
                assert_eq!(data[2], uri_list.resource_id());
            } else if e.r#type() == xdnd_position && e.window() == target {
                got_position = true;
                assert_eq!(data[2], (5 << 16) | 5);
                assert_eq!(data[4], copy.resource_id());
            }
        }
        if got_enter && got_position {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(got_enter, "X11 target did not receive XdndEnter");
    assert!(got_position, "X11 target did not receive XdndPosition");
    let proxy = proxy.expect("proxy window id missing from Enter");

    fn send_msg(connection: &Connection, to: x::Window, r#type: x::Atom, data: [u32; 5]) {
        connection
            .send_and_check_request(&x::SendEvent {
                propagate: false,
                destination: x::SendEventDest::Window(to),
                event_mask: x::EventMask::empty(),
                event: &x::ClientMessageEvent::new(to, r#type, x::ClientMessageData::Data32(data)),
            })
            .unwrap();
    }
    // Target accepts; satellite records the forwarded status.
    send_msg(
        &connection,
        proxy,
        xdnd_status,
        [target.resource_id(), 1, 0, 0, copy.resource_id()],
    );
    f.wait_and_dispatch();

    // Host drop over the X11 target is forwarded as XdndDrop; target's Finished is relayed
    // to the original X11 source.
    f.testwl.drag_local_drop();
    let mut got_drop = false;
    for _ in 0..50 {
        f.wait_and_dispatch();
        while let Some(event) = connection.poll_for_event().unwrap() {
            let xcb::Event::X(x::Event::ClientMessage(e)) = event else {
                continue;
            };
            if e.r#type() == xdnd_drop && e.window() == target {
                got_drop = true;
            }
        }
        if got_drop {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(got_drop, "forwarded XdndDrop missing");
    send_msg(
        &connection,
        proxy,
        xdnd_finished,
        [target.resource_id(), 1, copy.resource_id(), 0, 0],
    );
    let mut got_finished = false;
    for _ in 0..50 {
        f.wait_and_dispatch();
        while let Some(event) = connection.poll_for_event().unwrap() {
            let xcb::Event::X(x::Event::ClientMessage(e)) = event else {
                continue;
            };
            if e.r#type() == xdnd_finished && e.window() == source {
                let x::ClientMessageData::Data32(data) = e.data() else {
                    panic!("finished not 32-bit");
                };
                assert_eq!(data[0], proxy.resource_id());
                assert_eq!(data[1] & 1, 1);
                got_finished = true;
            }
        }
        if got_finished {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        got_finished,
        "original X11 source never received XdndFinished"
    );
}

#[test]
fn drag_from_x11_touch_serial_and_cancel() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, window);

    let intern = |name: &[u8]| {
        connection
            .get_reply(&x::InternAtom {
                only_if_exists: false,
                name,
            })
            .atom()
    };
    let xdnd_selection = intern(b"XdndSelection");
    let xdnd_enter = intern(b"XdndEnter");
    let uri_list = intern(b"text/uri-list");

    f.testwl.touch_down(88, surface, 0, 5.0, 5.0);
    f.wait_and_dispatch();

    connection.set_selection_owner(window, xdnd_selection);
    f.wait_and_dispatch();
    let request = connection.await_selection_request();
    assert_eq!(request.target(), connection.atoms.targets);
    connection.set_property(
        request.requestor(),
        x::ATOM_ATOM,
        request.property(),
        &[uri_list],
    );
    connection.send_selection_notify(&request);
    let proxy = find_xdnd_proxy(&connection);
    send_xdnd_client_message(
        &connection,
        proxy,
        xdnd_enter,
        [window.resource_id(), 5 << 24, uri_list.resource_id(), 0, 0],
    );
    for _ in 0..20 {
        f.wait_and_dispatch();
        if f.testwl.drag_started() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(f.testwl.drag_started(), "touch drag did not start");
    assert_eq!(f.testwl.drag_serial(), Some(88));

    let mut got_escape = false;
    let mut releases = 0;
    f.testwl.drag_source_cancelled();
    for _ in 0..50 {
        f.wait_and_dispatch();
        while let Some(event) = connection.poll_for_event().unwrap() {
            match event {
                xcb::Event::X(x::Event::KeyPress(e)) if e.event() == window => {
                    got_escape = true;
                }
                xcb::Event::X(x::Event::ButtonRelease(_)) => releases += 1,
                _ => {}
            }
        }
        if got_escape {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        got_escape,
        "cancelled Wayland drag did not cancel X11 source via directed Escape"
    );
    assert_eq!(releases, 0, "touch cancel synthesized a button release");
}

#[test]
fn drag_from_x11_drop_timestamp_and_rejected_finished() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let source = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let source_surface = f.map_as_toplevel(&mut connection, source);
    let target = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let target_surface = f.map_as_toplevel(&mut connection, target);

    let xdnd_aware = xdnd_atom(&connection, b"XdndAware");
    let enter = xdnd_atom(&connection, b"XdndEnter");
    let position = xdnd_atom(&connection, b"XdndPosition");
    let status = xdnd_atom(&connection, b"XdndStatus");
    let drop = xdnd_atom(&connection, b"XdndDrop");
    let finished = xdnd_atom(&connection, b"XdndFinished");
    let copy = xdnd_atom(&connection, b"XdndActionCopy");
    let uri_list = xdnd_atom(&connection, b"text/uri-list");
    connection.set_property(target, x::ATOM_ATOM, xdnd_aware, &[5u32]);

    let proxy = begin_x11_source_drag(
        &mut f,
        &mut connection,
        source,
        source_surface,
        201,
        &[uri_list],
    );
    send_xdnd_client_message(
        &connection,
        proxy,
        enter,
        [source.resource_id(), 5 << 24, uri_list.resource_id(), 0, 0],
    );
    f.testwl.drag_local_enter(target_surface, 5.0, 5.0);
    f.wait_and_dispatch();

    let mut got_enter = false;
    let mut got_position = false;
    for _ in 0..50 {
        f.wait_and_dispatch();
        while let Some(event) = connection.poll_for_event().unwrap() {
            let xcb::Event::X(x::Event::ClientMessage(e)) = event else {
                continue;
            };
            if e.window() != target {
                continue;
            }
            let x::ClientMessageData::Data32(data) = e.data() else {
                continue;
            };
            if e.r#type() == enter {
                got_enter = true;
            } else if e.r#type() == position {
                assert_eq!(data[2], (5 << 16) | 5);
                got_position = true;
            }
        }
        if got_enter && got_position {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        got_enter && got_position,
        "target did not receive Enter+Position"
    );

    send_xdnd_client_message(
        &connection,
        proxy,
        status,
        [target.resource_id(), 1, 0, 0, copy.resource_id()],
    );
    f.wait_and_dispatch();

    // XdndDrop carries the timestamp in data.l[2]; data.l[1] is reserved.
    let timestamp = 0x1234_5678;
    send_xdnd_client_message(
        &connection,
        proxy,
        drop,
        [source.resource_id(), 0xdead_beef, timestamp, 0, 0],
    );
    let mut forwarded_drop = None;
    for _ in 0..50 {
        f.wait_and_dispatch();
        while let Some(event) = connection.poll_for_event().unwrap() {
            let xcb::Event::X(x::Event::ClientMessage(e)) = event else {
                continue;
            };
            if e.window() == target && e.r#type() == drop {
                let x::ClientMessageData::Data32(data) = e.data() else {
                    continue;
                };
                forwarded_drop = Some(data);
            }
        }
        if forwarded_drop.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let forwarded_drop = forwarded_drop.expect("forwarded XdndDrop missing");
    assert_eq!(forwarded_drop[0], proxy.resource_id());
    assert_eq!(forwarded_drop[1], 0);
    assert_eq!(forwarded_drop[2], timestamp);

    // Rejecting the drop must finish with success=0 and action=None.
    send_xdnd_client_message(
        &connection,
        proxy,
        finished,
        [target.resource_id(), 0, 0, 0, 0],
    );
    let (messages, releases) = pump_xdnd_events(&mut f, &mut connection, 300);
    let finished_msg = messages
        .iter()
        .find(|(window, ty, _)| *window == source && *ty == finished)
        .expect("source did not receive XdndFinished");
    assert_eq!(finished_msg.2[0], proxy.resource_id());
    assert_eq!(finished_msg.2[1] & 1, 0);
    assert_eq!(finished_msg.2[2], 0);
    assert_eq!(releases, 0);
}

#[test]
fn drag_from_x11_rejects_foreign_and_invalid_source_messages() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let source = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let source_surface = f.map_as_toplevel(&mut connection, source);
    let foreign = connection.new_window(connection.root, 0, 0, 20, 20, false);

    let enter = xdnd_atom(&connection, b"XdndEnter");
    let position = xdnd_atom(&connection, b"XdndPosition");
    let status = xdnd_atom(&connection, b"XdndStatus");
    let drop = xdnd_atom(&connection, b"XdndDrop");
    let finished = xdnd_atom(&connection, b"XdndFinished");
    let copy = xdnd_atom(&connection, b"XdndActionCopy");
    let uri_list = xdnd_atom(&connection, b"text/uri-list");

    let proxy = begin_x11_source_drag(
        &mut f,
        &mut connection,
        source,
        source_surface,
        202,
        &[uri_list],
    );
    let _ = pump_xdnd_events(&mut f, &mut connection, 50);

    // Foreign sources cannot claim the gesture, and Position/Drop before a
    // valid Enter are ignored even from the selection owner.
    send_xdnd_client_message(
        &connection,
        proxy,
        enter,
        [foreign.resource_id(), 5 << 24, uri_list.resource_id(), 0, 0],
    );
    send_xdnd_client_message(
        &connection,
        proxy,
        position,
        [
            foreign.resource_id(),
            0,
            (5 << 16) | 5,
            x::CURRENT_TIME,
            copy.resource_id(),
        ],
    );
    send_xdnd_client_message(
        &connection,
        proxy,
        drop,
        [foreign.resource_id(), 0, 0x1111, 0, 0],
    );
    send_xdnd_client_message(
        &connection,
        proxy,
        position,
        [
            source.resource_id(),
            0,
            (5 << 16) | 5,
            x::CURRENT_TIME,
            copy.resource_id(),
        ],
    );
    send_xdnd_client_message(
        &connection,
        proxy,
        drop,
        [source.resource_id(), 0, 0x2222, 0, 0],
    );
    // Versions outside 2..=5 must not start or claim a session.
    send_xdnd_client_message(
        &connection,
        proxy,
        enter,
        [source.resource_id(), 6 << 24, uri_list.resource_id(), 0, 0],
    );
    send_xdnd_client_message(
        &connection,
        proxy,
        enter,
        [source.resource_id(), 1 << 24, uri_list.resource_id(), 0, 0],
    );
    let (messages, _) = pump_xdnd_events(&mut f, &mut connection, 120);
    assert!(
        !messages
            .iter()
            .any(|(_, ty, _)| *ty == status || *ty == finished),
        "invalid/foreign source messages produced XDND replies: {messages:?}"
    );

    send_xdnd_client_message(
        &connection,
        proxy,
        enter,
        [source.resource_id(), 5 << 24, uri_list.resource_id(), 0, 0],
    );
    send_xdnd_client_message(
        &connection,
        proxy,
        position,
        [
            source.resource_id(),
            0,
            (5 << 16) | 5,
            x::CURRENT_TIME,
            copy.resource_id(),
        ],
    );
    let (messages, _) = pump_xdnd_events(&mut f, &mut connection, 300);
    assert!(
        messages.iter().any(|(window, ty, data)| *window == source
            && *ty == status
            && data[0] == proxy.resource_id()),
        "valid source did not receive XdndStatus: {messages:?}"
    );

    send_xdnd_client_message(
        &connection,
        proxy,
        drop,
        [foreign.resource_id(), 0, 0x3333, 0, 0],
    );
    let (messages, _) = pump_xdnd_events(&mut f, &mut connection, 100);
    assert!(
        !messages.iter().any(|(_, ty, _)| *ty == finished),
        "foreign Drop finished the active source: {messages:?}"
    );
}

#[test]
fn drag_from_x11_cancel_while_pressed_does_not_release_and_can_drag_again() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let source = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let source_surface = f.map_as_toplevel(&mut connection, source);

    let xdnd_selection = xdnd_atom(&connection, b"XdndSelection");
    let enter = xdnd_atom(&connection, b"XdndEnter");
    let finished = xdnd_atom(&connection, b"XdndFinished");
    let copy = xdnd_atom(&connection, b"XdndActionCopy");
    let uri_list = xdnd_atom(&connection, b"text/uri-list");

    let proxy = begin_x11_source_drag(
        &mut f,
        &mut connection,
        source,
        source_surface,
        203,
        &[uri_list],
    );
    send_xdnd_client_message(
        &connection,
        proxy,
        enter,
        [source.resource_id(), 5 << 24, uri_list.resource_id(), 0, 0],
    );
    let _ = pump_xdnd_events(&mut f, &mut connection, 50);

    // Cancel while the same pointer press is still down: cancel the X11
    // source through GTK's cancel path (directed Escape), never synthesizing
    // a button release and not forging an XdndFinished.
    f.testwl.drag_source_cancelled();
    f.wait_and_dispatch();
    let (messages, releases, keys) = pump_events(&mut f, &mut connection, 300);
    assert!(
        keys.iter().any(|(window, keycode)| *window == source && *keycode != 0),
        "cancel did not send a directed Escape key event: {keys:?}"
    );
    assert!(
        !messages
            .iter()
            .any(|(window, ty, _)| *window == source && *ty == finished),
        "cancel must not forge XdndFinished: {messages:?}"
    );
    assert_eq!(releases, 0, "cancel while pressed sent a synthetic release");
    assert!(
        !f.testwl.drag_started(),
        "cancel left a Wayland drag source running"
    );

    // A natural release, then a fresh selection/new press can start a new drag.
    f.testwl.pointer_button(203, 0, 0x110, false);
    f.wait_and_dispatch();
    let _ = pump_xdnd_events(&mut f, &mut connection, 100);
    connection
        .send_and_check_request(&x::SetSelectionOwner {
            owner: x::WINDOW_NONE,
            selection: xdnd_selection,
            time: x::CURRENT_TIME,
        })
        .unwrap();
    f.wait_and_dispatch();

    let proxy2 = begin_x11_source_drag(
        &mut f,
        &mut connection,
        source,
        source_surface,
        204,
        &[uri_list],
    );
    send_xdnd_client_message(
        &connection,
        proxy2,
        enter,
        [source.resource_id(), 5 << 24, uri_list.resource_id(), 0, 0],
    );
    f.wait_and_dispatch();
    f.testwl.drag_source_drop_performed();
    f.testwl.drag_source_finished();
    let (messages, releases) = pump_xdnd_events(&mut f, &mut connection, 300);
    let finished_msg = messages
        .iter()
        .find(|(window, ty, _)| *window == source && *ty == finished)
        .expect("second drag did not finish");
    assert_eq!(finished_msg.2[0], proxy2.resource_id());
    assert_eq!(finished_msg.2[1] & 1, 1);
    assert_eq!(finished_msg.2[2], copy.resource_id());
    assert_eq!(releases, 1);
}

#[test]
fn drag_from_x11_drop_then_cancel_is_rejected_not_success() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let source = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let source_surface = f.map_as_toplevel(&mut connection, source);
    let enter = xdnd_atom(&connection, b"XdndEnter");
    let finished = xdnd_atom(&connection, b"XdndFinished");
    let uri_list = xdnd_atom(&connection, b"text/uri-list");
    let proxy = begin_x11_source_drag(
        &mut f,
        &mut connection,
        source,
        source_surface,
        209,
        &[uri_list],
    );
    send_xdnd_client_message(
        &connection,
        proxy,
        enter,
        [source.resource_id(), 5 << 24, uri_list.resource_id(), 0, 0],
    );
    let _ = pump_xdnd_events(&mut f, &mut connection, 50);

    // Physical release may be reported (dnd_drop_performed) before the drop
    // is rejected with cancelled; the terminal result must be rejection.
    f.testwl.drag_source_drop_performed();
    f.testwl.drag_source_cancelled();
    let (messages, releases) = pump_xdnd_events(&mut f, &mut connection, 500);
    let finished_msg = messages
        .iter()
        .find(|(window, ty, _)| *window == source && *ty == finished)
        .expect("rejected drop did not finish X11 source");
    assert_eq!(finished_msg.2[0], proxy.resource_id());
    assert_eq!(finished_msg.2[1] & 1, 0);
    assert_eq!(finished_msg.2[2], 0);
    assert_eq!(releases, 1, "consumed release should be delivered once");
    assert!(!f.testwl.drag_started());
}

#[test]
fn drag_from_x11_success_releases_once_and_respects_new_press_or_natural_release() {
    // Successful drop: one targeted synthetic release, then XdndFinished.
    {
        let mut f = Fixture::new();
        let mut connection = Connection::new(&f.display);
        let source = connection.new_window(connection.root, 0, 0, 20, 20, false);
        let source_surface = f.map_as_toplevel(&mut connection, source);
        let enter = xdnd_atom(&connection, b"XdndEnter");
        let finished = xdnd_atom(&connection, b"XdndFinished");
        let copy = xdnd_atom(&connection, b"XdndActionCopy");
        let uri_list = xdnd_atom(&connection, b"text/uri-list");
        let proxy = begin_x11_source_drag(
            &mut f,
            &mut connection,
            source,
            source_surface,
            205,
            &[uri_list],
        );
        send_xdnd_client_message(
            &connection,
            proxy,
            enter,
            [source.resource_id(), 5 << 24, uri_list.resource_id(), 0, 0],
        );
        f.wait_and_dispatch();
        f.testwl.drag_source_drop_performed();
        f.testwl.drag_source_finished();
        let (messages, releases) = pump_xdnd_events(&mut f, &mut connection, 300);
        let finished_msg = messages
            .iter()
            .find(|(window, ty, _)| *window == source && *ty == finished)
            .expect("source did not receive XdndFinished");
        assert_eq!(finished_msg.2[1] & 1, 1);
        assert_eq!(finished_msg.2[2], copy.resource_id());
        assert_eq!(releases, 1);
    }

    // A different press after drag start must not receive the old drag's release.
    {
        let mut f = Fixture::new();
        let mut connection = Connection::new(&f.display);
        let source = connection.new_window(connection.root, 0, 0, 20, 20, false);
        let source_surface = f.map_as_toplevel(&mut connection, source);
        let enter = xdnd_atom(&connection, b"XdndEnter");
        let finished = xdnd_atom(&connection, b"XdndFinished");
        let uri_list = xdnd_atom(&connection, b"text/uri-list");
        let proxy = begin_x11_source_drag(
            &mut f,
            &mut connection,
            source,
            source_surface,
            206,
            &[uri_list],
        );
        send_xdnd_client_message(
            &connection,
            proxy,
            enter,
            [source.resource_id(), 5 << 24, uri_list.resource_id(), 0, 0],
        );
        f.wait_and_dispatch();
        f.testwl.pointer_button(207, 0, 0x110, true);
        f.wait_and_dispatch();
        f.testwl.drag_source_drop_performed();
        f.testwl.drag_source_finished();
        let (messages, releases) = pump_xdnd_events(&mut f, &mut connection, 300);
        assert!(
            messages
                .iter()
                .any(|(window, ty, _)| *window == source && *ty == finished),
            "different press drag did not finish"
        );
        assert_eq!(releases, 0);
    }

    // If the natural release already reached Xwayland, do not send another one.
    {
        let mut f = Fixture::new();
        let mut connection = Connection::new(&f.display);
        let source = connection.new_window(connection.root, 0, 0, 20, 20, false);
        let source_surface = f.map_as_toplevel(&mut connection, source);
        let enter = xdnd_atom(&connection, b"XdndEnter");
        let finished = xdnd_atom(&connection, b"XdndFinished");
        let uri_list = xdnd_atom(&connection, b"text/uri-list");
        let proxy = begin_x11_source_drag(
            &mut f,
            &mut connection,
            source,
            source_surface,
            208,
            &[uri_list],
        );
        send_xdnd_client_message(
            &connection,
            proxy,
            enter,
            [source.resource_id(), 5 << 24, uri_list.resource_id(), 0, 0],
        );
        f.wait_and_dispatch();
        f.testwl.pointer_button(208, 0, 0x110, false);
        f.wait_and_dispatch();
        let _ = pump_xdnd_events(&mut f, &mut connection, 150);
        f.testwl.drag_source_drop_performed();
        f.testwl.drag_source_finished();
        let (messages, releases) = pump_xdnd_events(&mut f, &mut connection, 300);
        assert!(
            messages
                .iter()
                .any(|(window, ty, _)| *window == source && *ty == finished),
            "natural release drag did not finish"
        );
        assert_eq!(releases, 0);
    }
}

#[test]
fn drag_from_wayland_ignores_late_finished_and_duplicate_status() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, window);

    let aware = xdnd_atom(&connection, b"XdndAware");
    let enter = xdnd_atom(&connection, b"XdndEnter");
    let status = xdnd_atom(&connection, b"XdndStatus");
    let finished = xdnd_atom(&connection, b"XdndFinished");
    let copy = xdnd_atom(&connection, b"XdndActionCopy");
    connection.set_property(window, x::ATOM_ATOM, aware, &[5u32]);

    f.testwl.start_drag(
        surface,
        5.0,
        5.0,
        vec![testwl::PasteData {
            mime_type: "text/uri-list".into(),
            data: b"file:///tmp/a.txt\r\n".to_vec(),
        }],
    );
    f.wait_and_dispatch();

    let mut source_window = None;
    for _ in 0..50 {
        f.wait_and_dispatch();
        while let Some(event) = connection.poll_for_event().unwrap() {
            let xcb::Event::X(x::Event::ClientMessage(e)) = event else {
                continue;
            };
            if e.r#type() == enter && e.window() == window {
                let x::ClientMessageData::Data32(data) = e.data() else {
                    continue;
                };
                source_window = Some(<x::Window as xcb::XidNew>::new(data[0]));
            }
        }
        if source_window.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let source_window = source_window.expect("no XdndEnter received");

    // A Finished before Drop is a late receipt from an old gesture and must not
    // end the active drag.
    send_xdnd_client_message(
        &connection,
        source_window,
        finished,
        [window.resource_id(), 1, copy.resource_id(), 0, 0],
    );
    f.wait_and_dispatch();
    send_xdnd_client_message(
        &connection,
        source_window,
        status,
        [window.resource_id(), 1, 0, 0, copy.resource_id()],
    );
    f.wait_and_dispatch();
    assert_eq!(f.testwl.drag_accepted(), Some("text/uri-list"));

    // A duplicate late Status without a pending Position must not revoke it.
    send_xdnd_client_message(
        &connection,
        source_window,
        status,
        [window.resource_id(), 0, 0, 0, 0],
    );
    f.wait_and_dispatch();
    assert_eq!(f.testwl.drag_accepted(), Some("text/uri-list"));
}

#[test]
fn drag_from_x11_touch_drop_does_not_synthesize_release() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, window);

    let xdnd_selection = xdnd_atom(&connection, b"XdndSelection");
    let enter = xdnd_atom(&connection, b"XdndEnter");
    let finished = xdnd_atom(&connection, b"XdndFinished");
    let copy = xdnd_atom(&connection, b"XdndActionCopy");
    let uri_list = xdnd_atom(&connection, b"text/uri-list");

    f.testwl.touch_down(89, surface, 0, 5.0, 5.0);
    f.wait_and_dispatch();
    connection.set_selection_owner(window, xdnd_selection);
    f.wait_and_dispatch();
    let request = connection.await_selection_request();
    assert_eq!(request.target(), connection.atoms.targets);
    connection.set_property(
        request.requestor(),
        x::ATOM_ATOM,
        request.property(),
        &[uri_list],
    );
    connection.send_selection_notify(&request);
    let proxy = find_xdnd_proxy(&connection);
    send_xdnd_client_message(
        &connection,
        proxy,
        enter,
        [window.resource_id(), 5 << 24, uri_list.resource_id(), 0, 0],
    );
    for _ in 0..20 {
        f.wait_and_dispatch();
        if f.testwl.drag_started() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(f.testwl.drag_started(), "touch drag did not start");
    f.testwl.drag_source_drop_performed();
    f.testwl.drag_source_finished();
    let (messages, releases) = pump_xdnd_events(&mut f, &mut connection, 300);
    let finished_msg = messages
        .iter()
        .find(|(win, ty, _)| *win == window && *ty == finished)
        .expect("touch source did not receive XdndFinished");
    assert_eq!(finished_msg.2[0], proxy.resource_id());
    assert_eq!(finished_msg.2[1] & 1, 1);
    assert_eq!(finished_msg.2[2], copy.resource_id());
    assert_eq!(releases, 0, "touch drag synthesized a button release");
}

#[test]
fn drag_from_x11_timeout_while_pressed_does_not_release() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, window);
    let xdnd_selection = xdnd_atom(&connection, b"XdndSelection");

    f.testwl.move_pointer_to(surface, 5.0, 5.0);
    f.wait_and_dispatch();
    f.testwl.pointer_button(210, 0, 0x110, true);
    f.wait_and_dispatch();
    connection.set_selection_owner(window, xdnd_selection);
    // Do not answer the TARGETS request; the source times out while pressed
    // before the Wayland drag was started, so nothing may be injected into it.
    let (messages, releases, keys) = pump_events(&mut f, &mut connection, 5500);
    assert!(
        messages.is_empty(),
        "timeout before drag start sent XDND messages: {messages:?}"
    );
    assert!(keys.is_empty(), "timeout before drag start sent keys: {keys:?}");
    assert_eq!(
        releases, 0,
        "timeout while pressed sent a synthetic release"
    );
}

#[test]
fn drag_from_x11_utf8_targets_aliases_text_plain_and_filters_delete() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let source = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let source_surface = f.map_as_toplevel(&mut connection, source);
    let xdnd_enter = xdnd_atom(&connection, b"XdndEnter");
    let utf8 = xdnd_atom(&connection, b"UTF8_STRING");
    let delete = xdnd_atom(&connection, b"DELETE");

    let proxy = begin_x11_source_drag(
        &mut f,
        &mut connection,
        source,
        source_surface,
        203,
        &[utf8, delete],
    );
    assert_eq!(
        f.testwl.drag_source_mimes(),
        vec![
            "text/plain;charset=utf-8".to_string(),
            "text/plain".to_string()
        ]
    );
    send_xdnd_client_message(
        &connection,
        proxy,
        xdnd_enter,
        [source.resource_id(), 5 << 24, utf8.resource_id(), delete.resource_id(), 0],
    );
    f.wait_and_dispatch();
    assert_eq!(
        f.testwl.drag_source_mimes(),
        vec![
            "text/plain;charset=utf-8".to_string(),
            "text/plain".to_string()
        ]
    );

    // The aliased text/plain request converts the same UTF8_STRING X atom.
    f.testwl.drag_source_target(Some("text/plain".into()));
    f.wait_and_dispatch();
    let payload = b"utf8 payload".to_vec();
    let mut file = f.testwl.drag_source_send_request("text/plain");
    let request = loop {
        f.wait_and_dispatch();
        match connection.await_event() {
            xcb::Event::X(x::Event::SelectionRequest(r)) => break r,
            xcb::Event::X(x::Event::ClientMessage(_))
            | xcb::Event::X(x::Event::MotionNotify(_))
            | xcb::Event::X(x::Event::ButtonRelease(_)) => continue,
            other => panic!("Expected SelectionRequest, got {other:?}"),
        }
    };
    assert_eq!(request.selection(), xdnd_atom(&connection, b"XdndSelection"));
    assert_eq!(request.target(), utf8);
    connection.set_property(request.requestor(), utf8, request.property(), &payload);
    connection.send_selection_notify(&request);
    let mut got = Vec::new();
    use std::io::Read;
    for _ in 0..100 {
        f.wait_and_dispatch();
        if got.len() < payload.len() {
            let mut chunk = [0u8; 64];
            match file.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => got.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("read failed: {e}"),
            }
        } else {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(got, payload);
}

#[test]
fn drag_from_x11_enter_utf8_delete_matches_targets_mapping() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let source = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let source_surface = f.map_as_toplevel(&mut connection, source);
    let xdnd_selection = xdnd_atom(&connection, b"XdndSelection");
    let xdnd_enter = xdnd_atom(&connection, b"XdndEnter");
    let utf8 = xdnd_atom(&connection, b"UTF8_STRING");
    let delete = xdnd_atom(&connection, b"DELETE");

    f.testwl.move_pointer_to(source_surface, 5.0, 5.0);
    f.wait_and_dispatch();
    f.testwl.pointer_button(204, 0, 0x110, true);
    f.wait_and_dispatch();
    connection.set_selection_owner(source, xdnd_selection);
    f.wait_and_dispatch();
    // Do not answer TARGETS; drive the source from XdndEnter instead.
    let proxy = find_xdnd_proxy(&connection);
    send_xdnd_client_message(
        &connection,
        proxy,
        xdnd_enter,
        [source.resource_id(), 5 << 24, utf8.resource_id(), delete.resource_id(), 0],
    );
    for _ in 0..20 {
        f.wait_and_dispatch();
        if f.testwl.drag_started() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(f.testwl.drag_started(), "Enter did not start Wayland drag");
    assert_eq!(
        f.testwl.drag_source_mimes(),
        vec![
            "text/plain;charset=utf-8".to_string(),
            "text/plain".to_string()
        ]
    );
}

#[test]
fn drag_from_x11_existing_plain_mapping_and_order_are_preserved() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let source = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let source_surface = f.map_as_toplevel(&mut connection, source);
    let text = xdnd_atom(&connection, b"TEXT");
    let utf8 = xdnd_atom(&connection, b"UTF8_STRING");
    let iso = xdnd_atom(&connection, b"text/plain;charset=iso-8859-1");

    let _proxy = begin_x11_source_drag(
        &mut f,
        &mut connection,
        source,
        source_surface,
        205,
        &[text, utf8, iso],
    );
    assert_eq!(
        f.testwl.drag_source_mimes(),
        vec![
            "text/plain".to_string(),
            "text/plain;charset=utf-8".to_string(),
            "text/plain;charset=iso-8859-1".to_string()
        ]
    );
    f.testwl.drag_source_target(Some("text/plain".into()));
    f.wait_and_dispatch();
    let _file = f.testwl.drag_source_send_request("text/plain");
    let request = loop {
        f.wait_and_dispatch();
        match connection.await_event() {
            xcb::Event::X(x::Event::SelectionRequest(r)) => break r,
            xcb::Event::X(x::Event::ClientMessage(_))
            | xcb::Event::X(x::Event::MotionNotify(_))
            | xcb::Event::X(x::Event::ButtonRelease(_)) => continue,
            other => panic!("Expected SelectionRequest, got {other:?}"),
        }
    };
    // The real TEXT/plain mapping wins; no alias to UTF8_STRING is added.
    assert_eq!(request.target(), text);
}

#[test]
fn drag_from_x11_to_x11_enter_uses_unique_filtered_source_atoms() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let source = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let source_surface = f.map_as_toplevel(&mut connection, source);
    let target = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let target_surface = f.map_as_toplevel(&mut connection, target);
    let xdnd_aware = xdnd_atom(&connection, b"XdndAware");
    let xdnd_enter = xdnd_atom(&connection, b"XdndEnter");
    let utf8 = xdnd_atom(&connection, b"UTF8_STRING");
    let delete = xdnd_atom(&connection, b"DELETE");
    connection.set_property(target, x::ATOM_ATOM, xdnd_aware, &[5u32]);

    let proxy = begin_x11_source_drag(
        &mut f,
        &mut connection,
        source,
        source_surface,
        206,
        &[utf8, delete],
    );
    send_xdnd_client_message(
        &connection,
        proxy,
        xdnd_enter,
        [source.resource_id(), 5 << 24, utf8.resource_id(), delete.resource_id(), 0],
    );
    f.wait_and_dispatch();
    f.testwl.drag_local_enter(target_surface, 5.0, 5.0);
    let mut got_enter = None;
    for _ in 0..50 {
        f.wait_and_dispatch();
        while let Some(event) = connection.poll_for_event().unwrap() {
            let xcb::Event::X(x::Event::ClientMessage(e)) = event else {
                continue;
            };
            if e.window() == target && e.r#type() == xdnd_enter {
                let x::ClientMessageData::Data32(data) = e.data() else {
                    continue;
                };
                got_enter = Some(data);
            }
        }
        if got_enter.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let data = got_enter.expect("target did not receive XdndEnter");
    assert_eq!(data[2], utf8.resource_id());
    assert_eq!(data[3], 0, "alias atom must not be duplicated in XdndEnter");
    assert_eq!(data[4], 0);
    assert_ne!(data[2], delete.resource_id());
    assert_ne!(data[3], delete.resource_id());
    assert_ne!(data[4], delete.resource_id());
}

#[test]
fn drag_from_x11_to_wayland_incr() {
    const BYTES: usize = 4096;
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, window);

    let intern = |name: &[u8]| {
        connection
            .get_reply(&x::InternAtom {
                only_if_exists: false,
                name,
            })
            .atom()
    };
    let xdnd_selection = intern(b"XdndSelection");
    let xdnd_finished = intern(b"XdndFinished");
    let xdnd_enter = intern(b"XdndEnter");
    let image = intern(b"image/png");
    let incr = intern(b"INCR");

    f.testwl.move_pointer_to(surface, 5.0, 5.0);
    f.wait_and_dispatch();
    f.testwl.pointer_button(99, 0, 0x110, true);
    f.wait_and_dispatch();

    connection.set_selection_owner(window, xdnd_selection);
    f.wait_and_dispatch();
    let request = connection.await_selection_request();
    assert_eq!(request.target(), connection.atoms.targets);
    connection.set_property(
        request.requestor(),
        x::ATOM_ATOM,
        request.property(),
        &[image],
    );
    connection.send_selection_notify(&request);
    let proxy = find_xdnd_proxy(&connection);
    send_xdnd_client_message(
        &connection,
        proxy,
        xdnd_enter,
        [window.resource_id(), 5 << 24, image.resource_id(), 0, 0],
    );
    for _ in 0..20 {
        f.wait_and_dispatch();
        if f.testwl.drag_started() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(f.testwl.drag_started());
    assert_eq!(f.testwl.drag_serial(), Some(99));
    assert_eq!(f.testwl.drag_source_mimes(), vec!["image/png".to_string()]);

    f.testwl.drag_source_target(Some("image/png".into()));
    let mut file = f.testwl.drag_source_send_request("image/png");

    let request = loop {
        f.wait_and_dispatch();
        match connection.await_event() {
            xcb::Event::X(x::Event::SelectionRequest(r)) => break r,
            xcb::Event::X(x::Event::ClientMessage(_))
            | xcb::Event::X(x::Event::MotionNotify(_))
            | xcb::Event::X(x::Event::ButtonRelease(_)) => continue,
            other => panic!("Expected SelectionRequest, got {other:?}"),
        }
    };
    assert_eq!(request.selection(), xdnd_selection);
    assert_eq!(request.target(), image);
    let requestor = request.requestor();
    let property = request.property();
    connection.get_property_change_events(requestor);

    let data: Vec<u8> = std::iter::successors(Some(0u8), |n| Some(n.wrapping_add(13)))
        .take(BYTES)
        .collect();

    // Start an X11 INCR transfer: announce total size, then feed chunks on each Delete.
    connection.set_property(requestor, incr, property, &[BYTES as u32]);
    connection.send_selection_notify(&request);

    let wait_delete = |f: &mut Fixture, connection: &mut Connection| {
        for _ in 0..500 {
            f.wait_and_dispatch();
            while let Some(event) = connection.poll_for_event().unwrap() {
                if let xcb::Event::X(x::Event::PropertyNotify(e)) = event
                    && e.window() == requestor
                    && e.atom() == property
                    && e.state() == x::Property::Delete
                {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("timed out waiting for INCR property delete");
    };
    wait_delete(&mut f, &mut connection);
    let mut offset = 0;
    loop {
        let end = (offset + 500).min(BYTES);
        let chunk = &data[offset..end];
        connection
            .send_and_check_request(&x::ChangeProperty {
                mode: x::PropMode::Replace,
                window: requestor,
                property,
                r#type: image,
                data: chunk,
            })
            .unwrap();
        offset = end;
        wait_delete(&mut f, &mut connection);
        if offset >= BYTES {
            // Zero-length property marks the end of an INCR transfer.
            connection
                .send_and_check_request(&x::ChangeProperty {
                    mode: x::PropMode::Replace,
                    window: requestor,
                    property,
                    r#type: image,
                    data: &[] as &[u8],
                })
                .unwrap();
            wait_delete(&mut f, &mut connection);
            break;
        }
    }

    use std::io::Read;
    let mut got = Vec::new();
    file.read_to_end(&mut got).unwrap();
    assert_eq!(got, data);

    let mut finished = false;
    f.testwl.drag_source_drop_performed();
    f.testwl.drag_source_finished();
    for _ in 0..50 {
        f.wait_and_dispatch();
        while let Some(event) = connection.poll_for_event().unwrap() {
            if let xcb::Event::X(x::Event::ClientMessage(e)) = event
                && e.r#type() == xdnd_finished
                && e.window() == window
            {
                finished = true;
            }
        }
        if finished {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(finished, "XDND source did not receive XdndFinished");
}

#[test]
fn incr_copy_from_wayland() {
    const BYTES: usize = 3000;
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    connection.get_selection_owner_change_events(true, window);
    f.map_as_toplevel(&mut connection, window);
    let mut offer = vec![testwl::PasteData {
        mime_type: "text/plain".into(),
        data: std::iter::successors(Some(0u8), |n| Some(n.wrapping_add(1)))
            .take(BYTES)
            .collect(),
    }];

    f.testwl.create_data_offer(offer.clone());
    connection.await_selection_owner_change();
    connection.verify_clipboard_owner(connection.wm_window);
    connection.get_selection_owner_change_events(false, window);

    let dest1_atom = connection
        .get_reply(&x::InternAtom {
            name: b"dest1",
            only_if_exists: false,
        })
        .atom();

    connection
        .send_and_check_request(&x::ConvertSelection {
            requestor: window,
            selection: connection.atoms.clipboard,
            target: connection.atoms.targets,
            property: dest1_atom,
            time: x::CURRENT_TIME,
        })
        .unwrap();

    let request = connection.await_selection_notify();
    assert_eq!(request.requestor(), window);
    assert_eq!(request.selection(), connection.atoms.clipboard);
    assert_eq!(request.target(), connection.atoms.targets);
    assert_eq!(request.property(), dest1_atom);

    let reply = connection.get_reply(&x::GetProperty {
        delete: true,
        window,
        property: dest1_atom,
        r#type: x::ATOM_ATOM,
        long_offset: 0,
        long_length: 10,
    });
    let targets: &[x::Atom] = reply.value();
    assert_eq!(targets.len(), 1);

    let offer_data = offer.pop().unwrap();
    let (mime_type, data) = (offer_data.mime_type, offer_data.data);
    let atom = connection
        .get_reply(&x::InternAtom {
            only_if_exists: true,
            name: mime_type.as_bytes(),
        })
        .atom();
    assert_ne!(atom, x::ATOM_NONE);
    assert!(targets.contains(&atom));

    connection
        .send_and_check_request(&x::ConvertSelection {
            requestor: window,
            selection: connection.atoms.clipboard,
            target: atom,
            property: dest1_atom,
            time: x::CURRENT_TIME,
        })
        .unwrap();

    f.wait_and_dispatch();
    let request = connection.await_selection_notify();
    assert_eq!(request.requestor(), window);
    assert_eq!(request.selection(), connection.atoms.clipboard);
    assert_eq!(request.target(), atom);
    assert_eq!(request.property(), dest1_atom);

    connection.get_property_change_events(window);
    let reply = connection.get_reply(&x::GetProperty {
        delete: true,
        window,
        property: dest1_atom,
        r#type: x::ATOM_ANY,
        long_offset: 0,
        long_length: (BYTES / 4 + BYTES % 4) as u32,
    });
    assert_eq!(reply.r#type(), connection.atoms.incr);
    assert_eq!(reply.value::<u32>().len(), 1);
    assert!(reply.value::<u32>()[0] <= data.len() as u32);

    let delete_property = connection.await_property_notify();
    assert_eq!(delete_property.state(), x::Property::Delete);
    assert_eq!(delete_property.atom(), dest1_atom);

    for (idx, chunk) in data.chunks(500).chain([]).enumerate() {
        let new_property = connection.await_property_notify();
        assert_eq!(new_property.state(), x::Property::NewValue, "chunk {idx}");
        assert_eq!(new_property.atom(), dest1_atom, "chunk {idx}");

        let incr_reply = connection.get_reply(&x::GetProperty {
            delete: true,
            window,
            property: dest1_atom,
            r#type: x::ATOM_ANY,
            long_offset: 0,
            long_length: (BYTES / 4 + BYTES % 4) as u32,
        });
        assert_eq!(incr_reply.r#type(), atom, "chunk {idx}");
        assert_eq!(incr_reply.value::<u8>(), chunk, "chunk {idx}");

        let delete_property = connection.await_property_notify();
        assert_eq!(delete_property.state(), x::Property::Delete, "chunk {idx}");
        assert_eq!(delete_property.atom(), dest1_atom, "chunk {idx}");
    }
}

// TODO: this test doesn't actually match real behavior for some reason...
#[test]
fn different_output_position() {
    let mut f = Fixture::new();
    //f.testwl.enable_xdg_output_manager();
    let mut connection = Connection::new(&f.display);

    let window = connection.new_window(connection.root, 0, 0, 200, 200, false);
    connection.map_window(window);
    f.wait_and_dispatch();
    let surface = f
        .testwl
        .last_created_surface_id()
        .expect("No surface created!");
    f.configure_and_verify_new_toplevel(&mut connection, window, surface);

    let output = f.create_output(0, 0);
    f.testwl.move_surface_to_output(surface, &output);
    f.testwl.move_pointer_to(surface, 10.0, 10.0);
    f.wait_and_dispatch();
    let reply = connection.get_reply(&x::QueryPointer { window });
    assert!(reply.same_screen());
    assert_eq!(reply.win_x(), 10);
    assert_eq!(reply.win_y(), 10);

    let output = f.create_output(100, 0);
    //f.testwl.move_xdg_output(&output, 100, 0);
    f.testwl.move_surface_to_output(surface, &output);
    f.testwl.move_pointer_to(surface, 150.0, 12.0);
    f.wait_and_dispatch();
    let reply = connection.get_reply(&x::QueryPointer { window });
    assert!(reply.same_screen());
    assert_eq!(reply.win_x(), 150);
    assert_eq!(reply.win_y(), 12);
}

#[test]
fn bad_clipboard_data() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    f.map_as_toplevel(&mut connection, window);
    connection.set_selection_owner(window, connection.atoms.clipboard);

    let request = connection.await_selection_request();
    assert_eq!(request.target(), connection.atoms.targets);
    connection.set_property(
        request.requestor(),
        x::ATOM_ATOM,
        request.property(),
        &[connection.atoms.mime2],
    );
    connection.send_selection_notify(&request);

    f.wait_and_dispatch();
    let mut data = f.testwl.clipboard_paste_data(|_, _| {
        let request = connection.await_selection_request();
        assert_eq!(request.target(), connection.atoms.mime2);
        // Don't actually set any data as requested - just report success
        connection.send_selection_notify(&request);
        true
    });

    connection.verify_clipboard_owner(window);
    assert_eq!(data.len(), 1, "Unexpected data: {data:?}");
    let data = data.pop().unwrap();
    assert_eq!(data.mime_type, "blah/blah");
    assert!(data.data.is_empty(), "Unexpected data: {:?}", data.data);
}

// issue #42 for title + #441 for class
#[test]
fn funny_window_title_class() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    connection.set_property(window, x::ATOM_STRING, x::ATOM_WM_NAME, b"title\0\0\0\0");
    connection.set_property(
        window,
        x::ATOM_STRING,
        x::ATOM_WM_CLASS,
        b"instance\0class\0\0\0\0",
    );
    connection.map_window(window);
    f.wait_and_dispatch();

    let surface = f
        .testwl
        .last_created_surface_id()
        .expect("No surface created!");
    f.configure_and_verify_new_toplevel(&mut connection, window, surface);
    let data = f.testwl.get_surface_data(surface).unwrap();
    assert_eq!(data.toplevel().title, Some("title".into()));
    assert_eq!(data.toplevel().app_id, Some("class".into()));

    connection.set_property(
        window,
        x::ATOM_STRING,
        x::ATOM_WM_NAME,
        b"title\0irrelevantdata\0",
    );
    f.wait_and_dispatch();

    let data = f.testwl.get_surface_data(surface).unwrap();
    assert_eq!(data.toplevel().title, Some("title".into()));
}

#[test]
fn close_window() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    connection.map_window(window);
    f.wait_and_dispatch();
    let surface = f
        .testwl
        .last_created_surface_id()
        .expect("No surface created");
    f.configure_and_verify_new_toplevel(&mut connection, window, surface);
    f.wm_delete_window(&mut connection, window, surface);

    connection
        .send_and_check_request(&x::DeleteProperty {
            window,
            property: connection.atoms.wm_protocols,
        })
        .unwrap();
    f.testwl.close_toplevel(surface);
    f.wait_and_dispatch();

    // Connection should no longer work (KillClient)
    assert!(connection.poll_for_event().is_err());
}

// TODO: figure out if the sleeps in this test can be dealt with...
#[test]
fn primary_output() {
    let mut f = Fixture::new_preset(|testwl| {
        testwl.new_output(); // WL-1
        testwl.new_output(); // WL-2
    });
    let mut conn = Connection::new(&f.display);

    let reply = conn.get_reply(&xcb::randr::GetScreenResources { window: conn.root });
    let config_timestamp = reply.config_timestamp();
    let mut it = reply.outputs().iter().copied().map(|output| {
        let reply = conn.get_reply(&xcb::randr::GetOutputInfo {
            output,
            config_timestamp,
        });
        let name = std::str::from_utf8(reply.name()).unwrap();
        (
            f.testwl
                .get_output(name)
                .unwrap_or_else(|| panic!("Couldn't find output {name}")),
            output,
        )
    });
    let (wl_output1, output1) = it.next().expect("Couldn't find first output");
    let (wl_output2, output2) = it.next().expect("Couldn't find second output");
    assert_eq!(it.collect::<Vec<_>>(), vec![]);

    let window1 = conn.new_window(conn.root, 0, 0, 20, 20, false);
    let surface1 = f.map_as_toplevel(&mut conn, window1);
    f.testwl.move_surface_to_output(surface1, &wl_output1);
    let window2 = conn.new_window(conn.root, 0, 0, 20, 20, false);
    std::thread::sleep(std::time::Duration::from_millis(10));
    let surface2 = f.map_as_toplevel(&mut conn, window2);
    f.testwl.move_surface_to_output(surface2, &wl_output2);
    assert_ne!(surface1, surface2);
    f.wait_and_dispatch();

    f.testwl.focus_toplevel(surface1);
    std::thread::sleep(std::time::Duration::from_millis(10));
    let reply = conn.get_reply(&xcb::randr::GetOutputPrimary { window: conn.root });
    assert_eq!(reply.output(), output1);

    f.testwl.focus_toplevel(surface2);
    std::thread::sleep(std::time::Duration::from_millis(10));
    let reply = conn.get_reply(&xcb::randr::GetOutputPrimary { window: conn.root });
    assert_eq!(reply.output(), output2);

    let wl_output3 = f.create_output(24, 46);
    f.testwl.move_surface_to_output(surface2, &wl_output3);
    std::thread::sleep(std::time::Duration::from_millis(10));

    let reply = conn.get_reply(&xcb::randr::GetScreenResources { window: conn.root });
    assert_eq!(reply.outputs().len(), 3);
    let output3 = reply
        .outputs()
        .iter()
        .copied()
        .find(|o| ![output1, output2].contains(o))
        .unwrap();
    let reply = conn.get_reply(&xcb::randr::GetOutputPrimary { window: conn.root });
    assert_eq!(reply.output(), output3);
}

#[test]
fn incr_copy_from_x11() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    f.map_as_toplevel(&mut connection, window);

    connection.set_selection_owner(window, connection.atoms.clipboard);
    let request = connection.await_selection_request();
    assert_eq!(request.target(), connection.atoms.targets);
    assert_eq!(request.selection(), connection.atoms.clipboard);
    connection.set_property(
        request.requestor(),
        x::ATOM_ATOM,
        request.property(),
        &[connection.atoms.targets, connection.atoms.mime1],
    );
    connection.send_selection_notify(&request);
    f.wait_and_dispatch();

    // Also give the window the primary selection.
    // Due to a bug introduced in primary selection support, `XState::selection_state` having both
    // a primary and clipboard X selection prevented clipboard INCR checks from occuring.
    connection.set_selection_owner(window, connection.atoms.primary);
    let request = connection.await_selection_request();
    assert_eq!(request.target(), connection.atoms.targets);
    assert_eq!(request.selection(), connection.atoms.primary);
    connection.set_property(
        request.requestor(),
        x::ATOM_ATOM,
        request.property(),
        &[connection.atoms.targets, connection.atoms.mime2],
    );
    connection.send_selection_notify(&request);
    f.wait_and_dispatch();

    let mut destination_property = x::Atom::none();
    let mut begin_incr = Some(|connection: &mut Connection| {
        let request = connection.await_selection_request();
        assert_eq!(request.target(), connection.atoms.mime1);

        connection.get_property_change_events(request.requestor());
        connection.set_property(
            request.requestor(),
            connection.atoms.incr,
            request.property(),
            &[3000u32],
        );
        connection.send_selection_notify(&request);
        // skip NewValue
        let notify = connection.await_property_notify();
        assert_eq!(notify.atom(), request.property());
        assert_eq!(notify.state(), x::Property::NewValue);
        request.property()
    });

    let data: Vec<u8> = std::iter::successors(Some(1u8), |n| Some(n.wrapping_add(1)))
        .take(3000)
        .collect();
    let mut it = data.chunks(500).enumerate();
    let mut paste_data = f.testwl.clipboard_paste_data(|_, testwl| {
        if let Some(begin) = begin_incr.take() {
            destination_property = begin(&mut connection);
            testwl.dispatch();
            return false;
        }
        assert_ne!(destination_property, x::Atom::none());

        let notify = connection.await_property_notify();
        match it.next() {
            Some((idx, chunk)) => {
                assert_eq!(notify.atom(), destination_property, "chunk {idx}");
                assert_eq!(notify.state(), x::Property::Delete, "chunk {idx}");
                connection.set_property(
                    notify.window(),
                    connection.atoms.mime1,
                    destination_property,
                    chunk,
                );
                testwl.dispatch();
                // skip NewValue
                let notify = connection.await_property_notify();
                assert_eq!(notify.atom(), destination_property, "chunk {idx}");
                assert_eq!(notify.state(), x::Property::NewValue, "chunk {idx}");
                false
            }
            None => {
                // INCR completed!
                assert_eq!(notify.atom(), destination_property);
                assert_eq!(notify.state(), x::Property::Delete);
                connection.set_property::<u8>(
                    notify.window(),
                    connection.atoms.mime1,
                    destination_property,
                    &[],
                );
                true
            }
        }
    });

    assert_eq!(f.testwl.data_source_mimes(), vec!["text/plain"]);
    assert_eq!(paste_data.len(), 1);
    let paste_data = paste_data.swap_remove(0);
    assert_eq!(paste_data.mime_type, "text/plain");
    assert_eq!(&paste_data.data, &data);
}

#[test]
fn wayland_then_x11_clipboard_owner() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    connection.get_selection_owner_change_events(true, window);

    f.map_as_toplevel(&mut connection, window);
    let offer = vec![
        testwl::PasteData {
            mime_type: "text/plain".into(),
            data: b"boingloings".to_vec(),
        },
        testwl::PasteData {
            mime_type: "yah/hah".into(),
            data: vec![1, 2, 3, 2, 1],
        },
    ];
    f.testwl.create_data_offer(offer.clone());

    connection.await_selection_owner_change();
    connection.verify_clipboard_owner(connection.wm_window);
    connection.get_selection_owner_change_events(false, window);

    connection.set_selection_owner(window, connection.atoms.clipboard);
    f.testwl.dispatch();
    connection.verify_clipboard_owner(window);

    let request = connection.await_selection_request();
    assert_eq!(request.selection(), connection.atoms.clipboard);
    assert_eq!(request.target(), connection.atoms.targets);
}

#[test]
fn fake_selection_targets() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    connection.get_selection_owner_change_events(true, window);

    let data = b"boingloings";
    f.map_as_toplevel(&mut connection, window);
    let offer = vec![testwl::PasteData {
        mime_type: "text/plain;charset=utf-8".into(),
        data: data.to_vec(),
    }];
    f.testwl.create_data_offer(offer.clone());

    connection.await_selection_owner_change();
    connection.verify_clipboard_owner(connection.wm_window);
    connection.get_selection_owner_change_events(false, window);

    let utf8_string = connection
        .get_reply(&x::InternAtom {
            only_if_exists: false,
            name: b"UTF8_STRING",
        })
        .atom();

    connection
        .send_and_check_request(&x::ConvertSelection {
            requestor: window,
            selection: connection.atoms.clipboard,
            target: utf8_string,
            property: utf8_string,
            time: x::CURRENT_TIME,
        })
        .unwrap();

    f.wait_and_dispatch();
    let notify = connection.await_selection_notify();
    assert_eq!(notify.property(), utf8_string, "ConvertSelection failed");

    let reply = connection.get_reply(&x::GetProperty {
        delete: false,
        window,
        property: utf8_string,
        r#type: utf8_string,
        long_offset: 0,
        long_length: data.len() as u32,
    });
    let paste_data: &[u8] = reply.value();

    assert_eq!(
        std::str::from_utf8(paste_data).unwrap(),
        std::str::from_utf8(data).unwrap()
    );
}

#[test]
fn popup_done() {
    let mut f = Fixture::new();
    let mut conn = Connection::new(&f.display);
    let toplevel = conn.new_window(conn.root, 0, 0, 20, 20, false);
    f.map_as_toplevel(&mut conn, toplevel);

    let popup = conn.new_window(conn.root, 0, 0, 20, 20, true);
    let surface = f.map_as_popup(&mut conn, popup);
    let geometry = conn.get_reply(&x::GetGeometry {
        drawable: x::Drawable::Window(popup),
    });

    assert_eq!(geometry.x(), 0);
    assert_eq!(geometry.y(), 0);
    assert_eq!(geometry.width(), 20);
    assert_eq!(geometry.height(), 20);

    f.testwl.popup_done(surface);
    f.wait_and_dispatch();

    let reply = conn
        .wait_for_reply(conn.send_request(&x::GetWindowAttributes { window: popup }))
        .expect("Couldn't get window attributes");

    assert_eq!(reply.map_state(), x::MapState::Unmapped);
}

#[test]
fn negative_output_coordinates() {
    let mut f = Fixture::new();
    let output = f.create_output(-500, -500);
    let mut connection = Connection::new(&f.display);

    let window = connection.new_window(connection.root, 0, 0, 200, 200, false);
    let surface = f.map_as_toplevel(&mut connection, window);
    f.testwl.move_surface_to_output(surface, &output);
    f.testwl.move_pointer_to(surface, 30.0, 40.0);
    f.wait_and_dispatch();

    let tree = connection.get_reply(&x::QueryTree { window });
    let geo = connection.get_reply(&x::GetGeometry {
        drawable: x::Drawable::Window(window),
    });
    let reply = connection.get_reply(&x::TranslateCoordinates {
        src_window: tree.parent(),
        dst_window: connection.root,
        src_x: geo.x(),
        src_y: geo.y(),
    });

    assert!(reply.same_screen());
    assert_eq!(reply.dst_x(), 0);
    assert_eq!(reply.dst_y(), 0);

    let ptr_reply = connection.get_reply(&x::QueryPointer {
        window: connection.root,
    });
    assert!(ptr_reply.same_screen());
    assert_eq!(ptr_reply.child(), window);
    assert_eq!(ptr_reply.win_x(), 30);
    assert_eq!(ptr_reply.win_y(), 40);
}

#[test]
fn mode_resends_logical_size() {
    for version in 2..=3 {
        let mut f = Fixture::new_preset(|testwl| {
            testwl.enable_xdg_output_manager_version(version);
        });
        let mut connection = Connection::new(&f.display);
        connection.get_crtc_change_events();

        f.create_output(0, 0);
        let output = f.testwl.get_output("WL-1").unwrap();
        output.mode(wl_output::Mode::Current, 1600, 900, 60);
        output.done();
        f.wait_and_dispatch();

        // 1 event each for zero-initializing the CRTC, setting it to the 1000x1000 default, and responding to the `Mode` event
        connection.await_crtc_change_events(3);

        let resources = connection.get_reply(&xcb::randr::GetScreenResources {
            window: connection.root,
        });
        let output_reply = connection.get_reply(&xcb::randr::GetOutputInfo {
            output: resources.outputs()[0],
            config_timestamp: resources.config_timestamp(),
        });
        let crtc_reply = connection.get_reply(&xcb::randr::GetCrtcInfo {
            crtc: output_reply.crtc(),
            config_timestamp: resources.config_timestamp(),
        });
        assert_eq!((crtc_reply.width(), crtc_reply.height()), (1600, 900));
    }
}

#[test]
fn output_offset_xdg_matches_crtcs() {
    let mut f = Fixture::new_preset(|testwl| {
        testwl.enable_xdg_output_manager();
    });
    let mut connection = Connection::new(&f.display);
    connection.get_crtc_change_events();

    #[derive(Debug, PartialEq, Eq)]
    struct OutputInfo {
        name: String,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    }
    let mut outputs = vec![
        OutputInfo {
            name: "WL-1".into(),
            x: 2560,
            y: 0,
            width: 1920,
            height: 1080,
        },
        OutputInfo {
            name: "WL-2".into(),
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
        },
    ];

    // WL-1 is added first, then WL-2. They are positioned so the addition of WL-2 triggers a
    // global output offset change. Additionally, they specify wl_output and zxdg_output
    // simultaneously, meaning when the global offset change code is ran, they will always use the
    // Xdg output codepath. This leaves only the required wl_output::geometry event sent at global
    // binding to be forwarded to Xwayland.
    for info in outputs.iter() {
        let out = f.create_output(info.x, info.y);
        out.geometry(
            info.x,
            info.y,
            16,
            9,
            wl_output::Subpixel::Unknown,
            "satellite".into(),
            info.name.clone(),
            wl_output::Transform::Normal,
        );
        out.mode(wl_output::Mode::Current, info.width, info.height, 60);
        out.name(info.name.clone());
        out.done();
        let out_xdg = f.testwl.get_xdg_output(&out).unwrap();
        out_xdg.logical_position(info.x, info.y);
        out_xdg.logical_size(info.width, info.height);
        out_xdg.done();
        f.testwl.dispatch();
    }

    // 7 events: 2 for each CRTC 0-initialization, 4 for setting each size (2 each for `wl_output`
    // and `xdg_output, 1 for the output offset adjustment
    connection.await_crtc_change_events(7);

    // If the required wl_output::geometry event on binding is not sent, Xwayland will leave the
    // cathode-ray tube controller (CRTC; a representation of the area to be sent to output(s) in
    // RandR) with an uninitialized rotation, which swaps the width and height of the CRTC.
    let resources = connection.get_reply(&xcb::randr::GetScreenResources {
        window: connection.root,
    });
    assert_eq!(resources.outputs().len(), 2);
    for output in resources.outputs().iter().copied() {
        let output_reply = connection.get_reply(&xcb::randr::GetOutputInfo {
            output,
            config_timestamp: resources.config_timestamp(),
        });
        let name = std::str::from_utf8(output_reply.name()).unwrap();
        let info_idx = outputs.iter().position(|o| o.name == name).unwrap();
        let crtc_reply = connection.get_reply(&xcb::randr::GetCrtcInfo {
            crtc: output_reply.crtc(),
            config_timestamp: resources.config_timestamp(),
        });
        let crtc_info = OutputInfo {
            name: name.into(),
            x: crtc_reply.x() as _,
            y: crtc_reply.y() as _,
            width: crtc_reply.width() as _,
            height: crtc_reply.height() as _,
        };
        assert_eq!(crtc_info, outputs[info_idx]);
        assert_eq!(crtc_reply.rotation(), xcb::randr::Rotation::ROTATE_0);
        outputs.swap_remove(info_idx);
    }
}

#[test]
fn xdg_decorations() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, window);
    let data = f.testwl.get_surface_data(surface).unwrap();
    // The default decoration mode in x11 is SSD
    assert_eq!(
        data.toplevel()
            .decoration
            .as_ref()
            .and_then(|(_, decoration)| *decoration),
        Some(zxdg_toplevel_decoration_v1::Mode::ServerSide)
    );

    // CSD
    connection.set_property(
        window,
        connection.atoms.motif_wm_hints,
        connection.atoms.motif_wm_hints,
        &[2u32, 0, 0, 0, 0],
    );
    f.wait_and_dispatch();
    let data = f.testwl.get_surface_data(surface).unwrap();
    assert_eq!(
        data.toplevel()
            .decoration
            .as_ref()
            .and_then(|(_, decoration)| *decoration),
        Some(zxdg_toplevel_decoration_v1::Mode::ClientSide)
    );

    // SSD
    connection.set_property(
        window,
        connection.atoms.motif_wm_hints,
        connection.atoms.motif_wm_hints,
        &[2u32, 0, 1, 0, 0],
    );
    f.wait_and_dispatch();
    let data = f.testwl.get_surface_data(surface).unwrap();
    assert_eq!(
        data.toplevel()
            .decoration
            .as_ref()
            .and_then(|(_, decoration)| *decoration),
        Some(zxdg_toplevel_decoration_v1::Mode::ServerSide)
    );
}

#[test]
fn empty_and_truncated_wm_hints() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    for hints in [&[][..], &[0u32][..]] {
        let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
        connection.set_property(
            window,
            connection.atoms.motif_wm_hints,
            connection.atoms.motif_wm_hints,
            hints,
        );
        connection.set_property(
            window,
            x::ATOM_WM_SIZE_HINTS,
            x::ATOM_WM_NORMAL_HINTS,
            hints,
        );
        connection.set_property(window, x::ATOM_WM_HINTS, x::ATOM_WM_HINTS, hints);

        let surface = f.map_as_toplevel(&mut connection, window);
        let data = f.testwl.get_surface_data(surface).unwrap();
        assert_eq!(
            data.toplevel()
                .decoration
                .as_ref()
                .and_then(|(_, decoration)| *decoration),
            Some(zxdg_toplevel_decoration_v1::Mode::ServerSide)
        );
        assert_eq!(data.toplevel().min_size, None);
        assert_eq!(data.toplevel().max_size, None);
    }
}

#[test]
fn forced_1x_scale_consistent_x11_size() {
    let mut f = Fixture::new();
    f.testwl.enable_xdg_output_manager();
    let output = f.create_output(0, 0);
    let xdg_out = f.testwl.get_xdg_output(&output).unwrap();
    xdg_out.logical_position(0, 0);
    xdg_out.logical_size(1000, 1000);
    output.scale(2);
    output.done();

    let mut conn = Connection::new(&f.display);
    let window = conn.new_window(conn.root, 0, 0, 200, 200, false);
    let surface = f.map_as_toplevel_with_scale(&mut conn, window, 2.0);
    f.testwl.move_surface_to_output(surface, &output);
    f.testwl.move_pointer_to(surface, 30.0, 40.0);
    f.wait_and_dispatch();

    let tree = conn.get_reply(&x::QueryTree { window });
    let geo = conn.get_reply(&x::GetGeometry {
        drawable: x::Drawable::Window(window),
    });
    let reply = conn.get_reply(&x::TranslateCoordinates {
        src_window: tree.parent(),
        dst_window: conn.root,
        src_x: geo.x(),
        src_y: geo.y(),
    });

    assert!(reply.same_screen());
    assert_eq!(reply.dst_x(), 0);
    assert_eq!(reply.dst_y(), 0);

    let ptr_reply = conn.get_reply(&x::QueryPointer { window: conn.root });
    assert!(ptr_reply.same_screen());
    assert_eq!(ptr_reply.child(), window);
    assert_eq!(ptr_reply.win_x(), 60);
    assert_eq!(ptr_reply.win_y(), 80);

    // Update scale
    output.scale(3);
    output.done();
    f.wait_and_dispatch();

    f.testwl
        .configure_toplevel(surface, 100, 100, vec![xdg_toplevel::State::Activated]);
    f.testwl.focus_toplevel(surface);
    f.testwl.move_pointer_to(surface, 30.0, 40.0);
    f.wait_and_dispatch();

    let ptr_reply = conn.get_reply(&x::QueryPointer { window: conn.root });
    assert!(ptr_reply.same_screen());
    assert_eq!(ptr_reply.child(), window);
    assert_eq!(ptr_reply.win_x(), 90);
    assert_eq!(ptr_reply.win_y(), 120);

    // Popup
    let popup = conn.new_window(conn.root, 60, 60, 30, 30, true);
    f.map_as_popup(&mut conn, popup);
    let tree = conn.get_reply(&x::QueryTree { window: popup });
    let geo = conn.get_reply(&x::GetGeometry {
        drawable: x::Drawable::Window(popup),
    });
    let reply = conn.get_reply(&x::TranslateCoordinates {
        src_window: tree.parent(),
        dst_window: conn.root,
        src_x: geo.x(),
        src_y: geo.y(),
    });

    assert_eq!(reply.dst_x(), 60);
    assert_eq!(reply.dst_y(), 60);
    assert_eq!(geo.width(), 30);
    assert_eq!(geo.height(), 30);
}

#[test]
fn xsettings_scale() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let owner = connection
        .get_reply(&x::GetSelectionOwner {
            selection: connection.atoms.xsettings,
        })
        .owner();
    connection.get_property_change_events(owner);
    f.create_output(0, 0);
    let reply = connection.await_property_notify();
    assert_eq!(reply.atom(), connection.atoms.xsettings_setting);
    f.testwl.enable_xdg_output_manager();

    let settings = connection.get_xsettings();
    let settings_serial = settings.serial;
    assert_eq!(settings.data["Xft/DPI"].value, 96 * 1024);
    let dpi_serial = settings.data["Xft/DPI"].last_change;
    assert_eq!(settings.data["Gdk/WindowScalingFactor"].value, 1);
    let window_serial = settings.data["Gdk/WindowScalingFactor"].last_change;
    assert_eq!(settings.data["Gdk/UnscaledDPI"].value, 96 * 1024);
    let unscaled_serial = settings.data["Gdk/UnscaledDPI"].last_change;

    let output = f.testwl.get_output("WL-1").unwrap();
    output.scale(2);
    output.done();
    f.testwl.dispatch();
    let reply = connection.await_property_notify();
    assert_eq!(reply.atom(), connection.atoms.xsettings_setting);

    let settings = connection.get_xsettings();
    assert!(settings.serial > settings_serial);
    assert_eq!(settings.data["Xft/DPI"].value, 2 * 96 * 1024);
    assert!(settings.data["Xft/DPI"].last_change > dpi_serial);
    assert_eq!(settings.data["Gdk/WindowScalingFactor"].value, 2);
    assert!(settings.data["Gdk/WindowScalingFactor"].last_change > window_serial);
    assert_eq!(settings.data["Gdk/UnscaledDPI"].value, 96 * 1024);
    assert!(settings.data["Gdk/UnscaledDPI"].last_change > unscaled_serial);

    let output2 = f.create_output(0, 0);
    let reply = connection.await_property_notify();
    assert_eq!(reply.atom(), connection.atoms.xsettings_setting);
    let settings = connection.get_xsettings();
    assert_eq!(settings.data["Xft/DPI"].value, 96 * 1024);
    assert_eq!(settings.data["Gdk/WindowScalingFactor"].value, 1);
    assert_eq!(settings.data["Gdk/UnscaledDPI"].value, 96 * 1024);

    output2.scale(2);
    output2.done();
    f.testwl.dispatch();
    let reply = connection.await_property_notify();
    assert_eq!(reply.atom(), connection.atoms.xsettings_setting);

    let settings = connection.get_xsettings();
    assert_eq!(settings.data["Xft/DPI"].value, 2 * 96 * 1024);
    assert_eq!(settings.data["Gdk/WindowScalingFactor"].value, 2);
    assert_eq!(settings.data["Gdk/UnscaledDPI"].value, 96 * 1024);
}

#[test]
fn xsettings_fractional_scale() {
    let mut f = Fixture::new_preset(|testwl| {
        testwl.enable_fractional_scale();
    });
    let mut connection = Connection::new(&f.display);
    f.testwl.enable_xdg_output_manager();
    let owner = connection
        .get_reply(&x::GetSelectionOwner {
            selection: connection.atoms.xsettings,
        })
        .owner();
    connection.get_property_change_events(owner);
    let output = f.create_output(0, 0); // WL-1
    let reply = connection.await_property_notify();
    assert_eq!(reply.atom(), connection.atoms.xsettings_setting);

    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, window);

    let data = f
        .testwl
        .get_surface_data(surface)
        .expect("Missing surface data");
    let fractional = data
        .fractional
        .as_ref()
        .expect("No fractional scale for surface");

    fractional.preferred_scale(180); // 1.5 scale
    f.testwl.move_surface_to_output(surface, &output);

    f.testwl.dispatch();
    let reply = connection.await_property_notify();
    assert_eq!(reply.atom(), connection.atoms.xsettings_setting);
    let settings = connection.get_xsettings();

    assert_eq!(
        settings.data["Xft/DPI"].value,
        (1.5 * 96_f64 * 1024_f64).round() as i32
    );
    assert_eq!(settings.data["Gdk/WindowScalingFactor"].value, 1);
    assert_eq!(
        settings.data["Gdk/UnscaledDPI"].value,
        (1.5 * 96_f64 * 1024_f64).round() as i32
    );

    let data = f.testwl.get_surface_data(surface).unwrap();
    let fractional = data.fractional.as_ref().unwrap();
    fractional.preferred_scale(300); // 2.5 scale
    f.testwl.dispatch();
    let reply = connection.await_property_notify();
    assert_eq!(reply.atom(), connection.atoms.xsettings_setting);

    let settings = connection.get_xsettings();
    assert_eq!(
        settings.data["Xft/DPI"].value,
        (2.5 * 96_f64 * 1024_f64).round() as i32
    );
    assert_eq!(settings.data["Gdk/WindowScalingFactor"].value, 2);
    assert_eq!(
        settings.data["Gdk/UnscaledDPI"].value,
        (2.5 / 2.0 * 96_f64 * 1024_f64).round() as i32
    );
}

#[test]
fn resource_manager_scale() {
    let mut f = Fixture::new_preset(|testwl| {
        testwl.enable_fractional_scale();
    });
    let mut connection = Connection::new(&f.display);
    f.testwl.enable_xdg_output_manager();
    let output = f.create_output(0, 0);

    assert_eq!(connection.get_resource_manager(), b"Xft.dpi:\t96\n");
    connection.set_property(
        connection.root,
        x::ATOM_STRING,
        connection.atoms.resource_manager,
        b"Xcursor.theme:\tAdwaita\nXft.dpi:\t96\n",
    );

    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, window);
    let data = f.testwl.get_surface_data(surface).unwrap();
    let fractional = data.fractional.as_ref().unwrap();

    fractional.preferred_scale(180); // 1.5 scale
    f.testwl.move_surface_to_output(surface, &output);
    f.wait_and_dispatch();
    assert_eq!(
        connection.get_resource_manager(),
        b"Xcursor.theme:\tAdwaita\nXft.dpi:\t144\n"
    );

    let data = f.testwl.get_surface_data(surface).unwrap();
    let fractional = data.fractional.as_ref().unwrap();
    fractional.preferred_scale(300); // 2.5 scale
    f.wait_and_dispatch();
    assert_eq!(
        connection.get_resource_manager(),
        b"Xcursor.theme:\tAdwaita\nXft.dpi:\t240\n"
    );
}

#[test]
fn xsettings_switch_owner() {
    let f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let owner = connection
        .get_reply(&x::GetSelectionOwner {
            selection: connection.atoms.xsettings,
        })
        .owner();

    let win = connection.generate_id();
    connection
        .send_and_check_request(&x::CreateWindow {
            wid: win,
            x: 0,
            y: 0,
            parent: connection.root,
            depth: 0,
            width: 1,
            height: 1,
            border_width: 0,
            class: x::WindowClass::InputOnly,
            visual: x::COPY_FROM_PARENT,
            value_list: &[],
        })
        .unwrap();

    connection
        .send_and_check_request(&x::SetSelectionOwner {
            owner: win,
            selection: connection.atoms.xsettings,
            time: x::CURRENT_TIME,
        })
        .unwrap();

    assert_eq!(
        connection
            .get_reply(&x::GetSelectionOwner {
                selection: connection.atoms.xsettings,
            })
            .owner(),
        win
    );

    connection
        .send_and_check_request(&xcb::xfixes::SelectSelectionInput {
            window: connection.root,
            selection: connection.atoms.xsettings,
            event_mask: xcb::xfixes::SelectionEventMask::SET_SELECTION_OWNER
                | xcb::xfixes::SelectionEventMask::SELECTION_WINDOW_DESTROY
                | xcb::xfixes::SelectionEventMask::SELECTION_CLIENT_CLOSE,
        })
        .unwrap();

    connection
        .send_and_check_request(&x::DestroyWindow { window: win })
        .unwrap();

    match connection.await_event() {
        xcb::Event::XFixes(xcb::xfixes::Event::SelectionNotify(x))
            if x.subtype() == xcb::xfixes::SelectionEvent::SelectionWindowDestroy => {}
        other => panic!("unexpected event {other:?}"),
    }
    match connection.await_event() {
        xcb::Event::XFixes(xcb::xfixes::Event::SelectionNotify(x))
            if x.subtype() == xcb::xfixes::SelectionEvent::SetSelectionOwner => {}
        other => panic!("unexpected event {other:?}"),
    }

    assert_eq!(
        connection
            .get_reply(&x::GetSelectionOwner {
                selection: connection.atoms.xsettings,
            })
            .owner(),
        owner
    );
}

#[test]
fn rotated_output() {
    let mut f = Fixture::new_preset(|testwl| {
        testwl.enable_xdg_output_manager();
        testwl.new_output();
    });
    let mut connection = Connection::new(&f.display);

    connection
        .send_and_check_request(&x::ChangeWindowAttributes {
            window: connection.root,
            value_list: &[x::Cw::EventMask(x::EventMask::STRUCTURE_NOTIFY)],
        })
        .unwrap();

    let output = f.testwl.get_output("WL-1").unwrap();
    output.mode(wl_output::Mode::Current, 100, 1000, 60);
    output.geometry(
        0,
        0,
        50,
        50,
        wl_output::Subpixel::Unknown,
        "satellite".to_string(),
        "WL-1".to_string(),
        wl_output::Transform::_90,
    );
    output.done();
    f.testwl.dispatch();

    match connection.await_event() {
        xcb::Event::X(x::Event::ConfigureNotify(e)) => {
            assert_eq!(e.window(), connection.root);
            assert_eq!(e.width(), 1000);
            assert_eq!(e.height(), 100);
        }
        other => panic!("unexpected event {other:?}"),
    }
}

const BTN_LEFT: u32 = 0x110;

#[test]
fn client_init_move() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let win_toplevel = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, win_toplevel);
    connection.get_button_press_events(win_toplevel);
    f.testwl.move_pointer_to(surface, 10., 10.);
    let ptr = f.testwl.pointer();
    ptr.motion(10, 10.0, 10.0);
    ptr.frame();
    ptr.button(10, 20, BTN_LEFT, wl_pointer::ButtonState::Pressed);
    ptr.frame();
    f.testwl.dispatch();
    let press = connection.await_button_press();
    assert_eq!(press.event(), win_toplevel);
    assert_eq!(press.detail(), 1);

    connection.send_client_message(&x::ClientMessageEvent::new(
        win_toplevel,
        connection.atoms.moveresize,
        x::ClientMessageData::Data32([0, 0, MoveResizeDirection::Move.into(), 1, 0]),
    ));

    f.wait_and_dispatch();
    let data = f.testwl.get_surface_data(surface).unwrap();
    assert!(data.moving);
}

#[test]
fn client_init_resize() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let win_toplevel = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, win_toplevel);
    connection.get_button_press_events(win_toplevel);
    f.testwl.move_pointer_to(surface, 10., 10.);
    let ptr = f.testwl.pointer();
    ptr.motion(10, 10.0, 10.0);
    ptr.frame();
    ptr.button(10, 20, BTN_LEFT, wl_pointer::ButtonState::Pressed);
    ptr.frame();
    f.testwl.dispatch();
    let press = connection.await_button_press();
    assert_eq!(press.event(), win_toplevel);
    assert_eq!(press.detail(), 1);

    connection.send_client_message(&x::ClientMessageEvent::new(
        win_toplevel,
        connection.atoms.moveresize,
        x::ClientMessageData::Data32([0, 0, MoveResizeDirection::SizeBottomRight.into(), 1, 0]),
    ));

    f.wait_and_dispatch();
    let data = f.testwl.get_surface_data(surface).unwrap();
    assert!(
        matches!(data.resizing, Some(xdg_toplevel::ResizeEdge::BottomRight)),
        "Got wrong resizing edge: {:?}",
        data.resizing
    );
}

#[test]
fn focus_data_unmapped_window() {
    let mut f = Fixture::new();
    let mut conn = Connection::new(&f.display);

    let toplevel = conn.new_window(conn.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut conn, toplevel);

    conn.unmap_window(toplevel);
    f.testwl.focus_toplevel(surface);
    f.wait_and_dispatch();

    // Try to make a pop-up with the last_focused_toplevel being unmapped, and thus stale
    // Current fallback is to make a toplevel, similar to override-redirect root windows
    let win2 = conn.new_window(conn.root, 0, 0, 20, 20, true);
    conn.map_window(win2);
    f.wait_and_dispatch();
    assert!(conn.is_alive());
}
