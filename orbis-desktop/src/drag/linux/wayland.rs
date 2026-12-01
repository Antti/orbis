//! A private Wayland queue on winit's display receives the button serial and URI requests.
use super::Status;
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use std::{
    collections::HashMap,
    ffi::{CString, c_void},
    fs::File,
    io::{ErrorKind, Write},
};
use wayland_backend::client::{Backend, ObjectId};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
    event_created_child,
    protocol::{
        wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source, wl_pointer,
        wl_registry, wl_seat, wl_surface,
    },
};
use wl_data_device::WlDataDevice;
use wl_data_device_manager::WlDataDeviceManager;
use wl_data_offer::WlDataOffer;
use wl_data_source::WlDataSource;
use wl_pointer::WlPointer;
use wl_registry::WlRegistry;
use wl_seat::WlSeat;
use wl_surface::WlSurface;

const URI_LIST: &str = "text/uri-list";

pub(super) struct Wayland {
    queue: EventQueue<State>,
    state: State,
}

struct State {
    origin: WlSurface,
    manager: Option<WlDataDeviceManager>,
    seats: HashMap<u32, Seat>,
    drag: Option<Drag>,
}

struct Seat {
    seat: WlSeat,
    pointer: Option<WlPointer>,
    focused: bool,
    press: Option<u32>,
}

struct Drag {
    source: WlDataSource,
    device: WlDataDevice,
    hover: Option<WlDataOffer>,
    pipes: Vec<(File, usize)>,
    uri: Option<CString>,
    finished: bool,
    delivered: bool,
}

impl Drop for Drag {
    fn drop(&mut self) {
        if let Some(offer) = self.hover.take() {
            offer.destroy();
        }
        self.source.destroy();
        self.device.release();
    }
}

impl Wayland {
    // The borrowed display and surface belong to the eframe window and outlive this source.
    pub(super) unsafe fn attach(display: *mut c_void, surface: *mut c_void) -> Option<Self> {
        let connection =
            Connection::from_backend(unsafe { Backend::from_foreign_display(display.cast()) });
        let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.cast()) }.ok()?;
        let origin = WlSurface::from_id(&connection, id).ok()?;
        let mut queue = connection.new_event_queue();
        connection.display().get_registry(&queue.handle(), ());
        let mut state = State {
            origin,
            manager: None,
            seats: HashMap::new(),
            drag: None,
        };
        // Discover globals, then initialize the seats' pointer capabilities before the first drag.
        queue.roundtrip(&mut state).ok()?;
        queue.roundtrip(&mut state).ok()?;
        Some(Self { queue, state })
    }

    pub(super) fn begin(&mut self) -> bool {
        if self.queue.dispatch_pending(&mut self.state).is_err() || self.state.drag.is_some() {
            return false;
        }
        let Some(manager) = &self.state.manager else {
            return false;
        };
        let Some((seat, serial)) = self
            .state
            .seats
            .values_mut()
            .find_map(|s| Some((&s.seat, s.press.take()?)))
        else {
            return false;
        };
        let qh = self.queue.handle();
        let source = manager.create_data_source(&qh, ());
        source.offer(URI_LIST.to_owned());
        source.set_actions(wl_data_device_manager::DndAction::Copy);
        let device = manager.get_data_device(seat, &qh, ());
        device.start_drag(Some(&source), &self.state.origin, None, serial);
        self.state.drag = Some(Drag {
            source,
            device,
            hover: None,
            pipes: Vec::new(),
            uri: None,
            finished: false,
            delivered: false,
        });
        let _ = self.queue.flush();
        true
    }

    pub(super) fn poll(&mut self) -> Status {
        if self.queue.dispatch_pending(&mut self.state).is_err() {
            self.cancel();
        }
        let Some(drag) = &mut self.state.drag else {
            return Status::Cancelled;
        };
        if let Some(uri) = &drag.uri {
            drag.pipes.retain_mut(|(pipe, offset)| {
                let bytes = &uri.as_bytes()[*offset..];
                match pipe.write(bytes) {
                    Ok(n) if n == bytes.len() => {
                        drag.delivered = true;
                        false
                    }
                    Ok(0) => false,
                    Ok(n) => {
                        *offset += n;
                        true
                    }
                    Err(e) => matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted),
                }
            });
        }
        if drag.finished && drag.pipes.is_empty() {
            let delivered = drag.delivered;
            self.cancel();
            return if delivered {
                Status::Finished
            } else {
                Status::Cancelled
            };
        }
        if drag.pipes.is_empty() {
            Status::Active
        } else {
            Status::Requested
        }
    }

    pub(super) fn supply(&mut self, uri: CString) {
        if let Some(drag) = &mut self.state.drag {
            drag.uri = Some(uri);
        }
    }

    pub(super) fn cancel(&mut self) {
        self.state.drag = None;
        let _ = self.queue.flush();
    }
}

impl Dispatch<WlRegistry, ()> for State {
    fn event(
        s: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == WlSeat::interface().name => {
                let seat = registry.bind(name, version.min(5), qh, name);
                s.seats.insert(
                    name,
                    Seat {
                        seat,
                        pointer: None,
                        focused: false,
                        press: None,
                    },
                );
            }
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == WlDataDeviceManager::interface().name && version >= 3 => {
                s.manager = Some(registry.bind(name, 3, qh, ()));
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(seat) = s.seats.remove(&name) {
                    if let Some(pointer) = seat.pointer
                        && pointer.version() >= 3
                    {
                        pointer.release();
                    }
                    if seat.seat.version() >= 5 {
                        seat.seat.release();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, u32> for State {
    fn event(
        s: &mut Self,
        proxy: &WlSeat,
        event: wl_seat::Event,
        name: &u32,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(seat) = s.seats.get_mut(name) else {
            return;
        };
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Pointer) {
                seat.pointer
                    .get_or_insert_with(|| proxy.get_pointer(qh, *name));
            } else {
                if let Some(p) = seat.pointer.take()
                    && p.version() >= 3
                {
                    p.release();
                }
                seat.focused = false;
                seat.press = None;
            }
        }
    }
}

impl Dispatch<WlPointer, u32> for State {
    fn event(
        s: &mut Self,
        pointer: &WlPointer,
        event: wl_pointer::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(seat) = s.seats.get_mut(name) else {
            return;
        };
        if seat.pointer.as_ref() != Some(pointer) {
            return;
        }
        match event {
            wl_pointer::Event::Enter { surface, .. } => {
                seat.focused = surface.id() == s.origin.id()
            }
            wl_pointer::Event::Leave { .. } => {
                seat.focused = false;
                seat.press = None;
            }
            wl_pointer::Event::Button {
                serial,
                button: 0x110,
                state,
                ..
            } => {
                seat.press = (seat.focused
                    && state == WEnum::Value(wl_pointer::ButtonState::Pressed))
                .then_some(serial);
            }
            _ => {}
        }
    }
}

impl Dispatch<WlDataSource, ()> for State {
    fn event(
        s: &mut Self,
        source: &WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(drag) = &mut s.drag else { return };
        if source != &drag.source {
            return;
        }
        match event {
            wl_data_source::Event::Send { mime_type, fd } if mime_type == URI_LIST => {
                if fcntl_getfl(&fd)
                    .and_then(|flags| fcntl_setfl(&fd, flags | OFlags::NONBLOCK))
                    .is_ok()
                {
                    drag.pipes.push((File::from(fd), 0));
                }
            }
            wl_data_source::Event::DndFinished => drag.finished = true,
            wl_data_source::Event::Cancelled => s.drag = None,
            _ => {}
        }
    }
}

// The source can receive its own offer while the pointer is still over Orbis.
// Reject it, but keep it until Leave. Destroying it during Enter cancels the drag on Weston.
impl Dispatch<WlDataDevice, ()> for State {
    event_created_child!(State, WlDataDevice, [0 => (WlDataOffer, ())]);
    fn event(
        s: &mut Self,
        device: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::Enter {
                serial,
                id: Some(offer),
                ..
            } => {
                offer.accept(serial, None);
                if let Some(drag) = &mut s.drag
                    && device == &drag.device
                {
                    drag.hover = Some(offer);
                } else {
                    offer.destroy();
                }
            }
            wl_data_device::Event::Leave | wl_data_device::Event::Drop => {
                if let Some(drag) = &mut s.drag
                    && device == &drag.device
                    && let Some(offer) = drag.hover.take()
                {
                    offer.destroy();
                }
            }
            wl_data_device::Event::Selection { id: Some(offer) } => offer.destroy(),
            _ => {}
        }
    }
}
delegate_noop!(State: ignore WlDataOffer);
delegate_noop!(State: ignore WlDataDeviceManager);
