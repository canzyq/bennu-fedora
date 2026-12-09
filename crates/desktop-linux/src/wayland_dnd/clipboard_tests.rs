//! 进程内 Wayland 服务端测试：模拟不支持 `zwlr_data_control_manager_v1` 的合成器（如 GNOME Mutter），
//! 验证通过核心协议 `wl_data_device_manager` 进行多 MIME 剪贴板写入、读取、焦点检查与源取消清理。

use std::collections::HashMap;
use std::ffi::CString;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_server::backend::protocol::{Argument, Message};
use wayland_server::backend::smallvec::smallvec;
use wayland_server::backend::{
    Backend, ClientData, ClientId, GlobalHandler, GlobalId, Handle, ObjectData, ObjectId,
};
use wayland_server::protocol as server_protocol;
use wayland_server::Resource;

use super::{
    spawn_wayland_file_dnd, WaylandClipboardError, WaylandDndController, WaylandDndWindowHandle,
};
use crate::file_clipboard::{
    file_clipboard_wayland_entries, text_clipboard_wayland_entries, DesktopClipboardContent,
    FileClipboardOperation, FileClipboardSelection, GNOME_COPIED_FILES_MIME, URI_LIST_MIME,
};
use crate::{DropAcceptance, FileAccess};

const SEAT_CAPABILITIES: u16 = 0;
const SEAT_CAPABILITY_POINTER: u32 = 1;
const SEAT_CAPABILITY_KEYBOARD: u32 = 2;

const KEYBOARD_ENTER: u16 = 1;
const KEYBOARD_LEAVE: u16 = 2;

const DATA_DEVICE_DATA_OFFER: u16 = 0;
const DATA_DEVICE_SELECTION: u16 = 5;
const DATA_DEVICE_SET_SELECTION: u16 = 1;

const DATA_SOURCE_OFFER: u16 = 0;
const DATA_SOURCE_SEND: u16 = 1;
const DATA_SOURCE_CANCELLED: u16 = 2;

const DATA_OFFER_RECEIVE: u16 = 1;
const DATA_OFFER_OFFER: u16 = 0;

#[derive(Default)]
struct ServerState {
    client_id: Option<ClientId>,
    surface_id: Option<ObjectId>,
    keyboard_id: Option<ObjectId>,
    data_device_id: Option<ObjectId>,
    live: HashMap<&'static str, usize>,
    offered_mimes: HashMap<ObjectId, Vec<String>>,
    selection: Option<(Option<ObjectId>, u32)>,
    offer_payloads: HashMap<ObjectId, HashMap<String, Vec<u8>>>,
}

impl ServerState {
    fn live(&self, interface: &str) -> usize {
        self.live.get(interface).copied().unwrap_or(0)
    }

    fn created(&mut self, object: &ObjectId) {
        let name = object.interface().name;
        *self.live.entry(name).or_default() += 1;
        match name {
            "wl_surface" if self.surface_id.is_none() => self.surface_id = Some(object.clone()),
            "wl_keyboard" => self.keyboard_id = Some(object.clone()),
            "wl_data_device" => self.data_device_id = Some(object.clone()),
            _ => {}
        }
    }
}

type SharedState = Arc<Mutex<ServerState>>;

enum ServerCommand {
    KeyboardEnter {
        serial: u32,
    },
    KeyboardLeave {
        serial: u32,
    },
    RequestSourceSend {
        source: ObjectId,
        mime: String,
        write_fd: OwnedFd,
    },
    CancelSource {
        source: ObjectId,
    },
    SetIncomingSelection {
        payloads: Option<Vec<(String, Vec<u8>)>>,
    },
}

struct Tracked {
    state: SharedState,
}

impl ObjectData<()> for Tracked {
    fn request(
        self: Arc<Self>,
        _handle: &Handle,
        _: &mut (),
        _: ClientId,
        msg: Message<ObjectId, OwnedFd>,
    ) -> Option<Arc<dyn ObjectData<()>>> {
        let interface = msg.sender_id.interface().name;
        if interface == "wl_data_source" && msg.opcode == DATA_SOURCE_OFFER {
            if let Some(Argument::Str(Some(mime))) = msg.args.first() {
                let mime = mime.to_string_lossy().into_owned();
                self.state
                    .lock()
                    .unwrap()
                    .offered_mimes
                    .entry(msg.sender_id.clone())
                    .or_default()
                    .push(mime);
            }
        } else if interface == "wl_data_device" && msg.opcode == DATA_DEVICE_SET_SELECTION {
            let source = match msg.args.first() {
                Some(Argument::Object(id)) if !id.is_null() => Some(id.clone()),
                _ => None,
            };
            let serial = match msg.args.get(1) {
                Some(Argument::Uint(serial)) => *serial,
                _ => 0,
            };
            self.state.lock().unwrap().selection = Some((source, serial));
        } else if interface == "wl_data_offer" && msg.opcode == DATA_OFFER_RECEIVE {
            let mime = match msg.args.first() {
                Some(Argument::Str(Some(mime))) => mime.to_string_lossy().into_owned(),
                _ => String::new(),
            };
            let fd = msg.args.into_iter().find_map(|arg| match arg {
                Argument::Fd(fd) => Some(fd),
                _ => None,
            });
            if let Some(fd) = fd {
                let payload = self
                    .state
                    .lock()
                    .unwrap()
                    .offer_payloads
                    .get(&msg.sender_id)
                    .and_then(|map| map.get(&mime))
                    .cloned()
                    .unwrap_or_default();
                thread::spawn(move || {
                    let mut file = std::fs::File::from(fd);
                    let _ = file.write_all(&payload);
                });
            }
            return None;
        }

        let created = msg.args.iter().find_map(|argument| match argument {
            Argument::NewId(id) => Some(id.clone()),
            _ => None,
        })?;
        self.state.lock().unwrap().created(&created);
        Some(Arc::new(Tracked {
            state: self.state.clone(),
        }))
    }

    fn destroyed(self: Arc<Self>, _: &Handle, _: &mut (), _: ClientId, object: ObjectId) {
        let mut state = self.state.lock().unwrap();
        let name = object.interface().name;
        if let Some(count) = state.live.get_mut(name) {
            *count = count.saturating_sub(1);
        }
        state.offered_mimes.remove(&object);
        state.offer_payloads.remove(&object);
    }
}

impl GlobalHandler<()> for Tracked {
    fn bind(
        self: Arc<Self>,
        handle: &Handle,
        _: &mut (),
        _: ClientId,
        _: GlobalId,
        object: ObjectId,
    ) -> Arc<dyn ObjectData<()>> {
        self.state.lock().unwrap().created(&object);
        if object.interface().name == "wl_seat" {
            let _ = handle.send_event(Message {
                sender_id: object,
                opcode: SEAT_CAPABILITIES,
                args: smallvec![Argument::Uint(
                    SEAT_CAPABILITY_POINTER | SEAT_CAPABILITY_KEYBOARD
                )],
            });
        }
        Arc::new(Tracked {
            state: self.state.clone(),
        })
    }
}

struct AnyClient;
impl ClientData for AnyClient {}

struct MockCompositor {
    state: SharedState,
    commands: std::sync::mpsc::Sender<ServerCommand>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MockCompositor {
    fn start() -> (Self, UnixStream) {
        let (server_end, client_end) = UnixStream::pair().unwrap();
        let state = SharedState::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<ServerCommand>();

        let thread = thread::spawn({
            let state = state.clone();
            let stop = stop.clone();
            move || {
                let mut backend = Backend::<()>::new().unwrap();
                let mut handle = backend.handle();
                for (interface, version) in [
                    (server_protocol::wl_compositor::WlCompositor::interface(), 6),
                    (server_protocol::wl_shm::WlShm::interface(), 1),
                    (server_protocol::wl_seat::WlSeat::interface(), 7),
                    (
                        server_protocol::wl_data_device_manager::WlDataDeviceManager::interface(),
                        3,
                    ),
                ] {
                    handle.create_global::<()>(
                        interface,
                        version,
                        Arc::new(Tracked {
                            state: state.clone(),
                        }),
                    );
                }
                let client_id = handle
                    .insert_client(server_end, Arc::new(AnyClient))
                    .unwrap();
                state.lock().unwrap().client_id = Some(client_id);

                while !stop.load(Ordering::Relaxed) {
                    while let Ok(command) = cmd_rx.try_recv() {
                        Self::apply_command(&mut handle, &state, command);
                    }
                    backend.dispatch_all_clients(&mut ()).unwrap();
                    backend.flush(None).unwrap();
                    thread::sleep(Duration::from_millis(1));
                }
            }
        });

        (
            Self {
                state,
                commands: cmd_tx,
                stop,
                thread: Some(thread),
            },
            client_end,
        )
    }

    fn apply_command(handle: &mut Handle, state: &SharedState, command: ServerCommand) {
        match command {
            ServerCommand::KeyboardEnter { serial } => {
                let (keyboard, surface) = {
                    let guard = state.lock().unwrap();
                    (guard.keyboard_id.clone(), guard.surface_id.clone())
                };
                if let (Some(keyboard), Some(surface)) = (keyboard, surface) {
                    let _ = handle.send_event(Message {
                        sender_id: keyboard,
                        opcode: KEYBOARD_ENTER,
                        args: smallvec![
                            Argument::Uint(serial),
                            Argument::Object(surface),
                            Argument::Array(Box::default()),
                        ],
                    });
                }
            }
            ServerCommand::KeyboardLeave { serial } => {
                let (keyboard, surface) = {
                    let guard = state.lock().unwrap();
                    (guard.keyboard_id.clone(), guard.surface_id.clone())
                };
                if let (Some(keyboard), Some(surface)) = (keyboard, surface) {
                    let _ = handle.send_event(Message {
                        sender_id: keyboard,
                        opcode: KEYBOARD_LEAVE,
                        args: smallvec![Argument::Uint(serial), Argument::Object(surface)],
                    });
                }
            }
            ServerCommand::RequestSourceSend {
                source,
                mime,
                write_fd,
            } => {
                let mime = CString::new(mime).unwrap();
                let _ = handle.send_event(Message {
                    sender_id: source,
                    opcode: DATA_SOURCE_SEND,
                    args: smallvec![
                        Argument::Str(Some(Box::new(mime))),
                        Argument::Fd(write_fd.as_raw_fd())
                    ],
                });
                drop(write_fd);
            }
            ServerCommand::CancelSource { source } => {
                let _ = handle.send_event(Message {
                    sender_id: source,
                    opcode: DATA_SOURCE_CANCELLED,
                    args: smallvec![],
                });
            }
            ServerCommand::SetIncomingSelection { payloads } => {
                let (client_id, data_device) = {
                    let guard = state.lock().unwrap();
                    (guard.client_id.clone(), guard.data_device_id.clone())
                };
                let (Some(client_id), Some(data_device)) = (client_id, data_device) else {
                    return;
                };
                let Some(payloads) = payloads else {
                    let _ = handle.send_event(Message {
                        sender_id: data_device,
                        opcode: DATA_DEVICE_SELECTION,
                        args: smallvec![Argument::Object(ObjectId::null())],
                    });
                    return;
                };

                let offer_id = handle
                    .create_object::<()>(
                        client_id,
                        server_protocol::wl_data_offer::WlDataOffer::interface(),
                        3,
                        Arc::new(Tracked {
                            state: state.clone(),
                        }),
                    )
                    .unwrap();
                {
                    let mut guard = state.lock().unwrap();
                    guard.created(&offer_id);
                    let map = guard.offer_payloads.entry(offer_id.clone()).or_default();
                    for (mime, bytes) in &payloads {
                        map.insert(mime.clone(), bytes.clone());
                    }
                }
                let _ = handle.send_event(Message {
                    sender_id: data_device.clone(),
                    opcode: DATA_DEVICE_DATA_OFFER,
                    args: smallvec![Argument::NewId(offer_id.clone())],
                });
                for (mime, _) in payloads {
                    let mime = CString::new(mime).unwrap();
                    let _ = handle.send_event(Message {
                        sender_id: offer_id.clone(),
                        opcode: DATA_OFFER_OFFER,
                        args: smallvec![Argument::Str(Some(Box::new(mime)))],
                    });
                }
                let _ = handle.send_event(Message {
                    sender_id: data_device,
                    opcode: DATA_DEVICE_SELECTION,
                    args: smallvec![Argument::Object(offer_id)],
                });
            }
        }
    }

    fn wait_for(&self, what: &str, reached: impl Fn(&ServerState) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !reached(&self.state.lock().unwrap()) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn read_from_source(&self, source: ObjectId, mime: &str) -> Vec<u8> {
        let (mut reader, writer) = std::io::pipe().unwrap();
        self.commands
            .send(ServerCommand::RequestSourceSend {
                source,
                mime: mime.to_owned(),
                write_fd: OwnedFd::from(writer),
            })
            .unwrap();
        let mut received = Vec::new();
        reader.read_to_end(&mut received).unwrap();
        received
    }
}

impl Drop for MockCompositor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

#[derive(Default)]
struct DummyWindow;

impl Dispatch<WlRegistry, GlobalListContents> for DummyWindow {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

wayland_client::delegate_noop!(DummyWindow: WlCompositor);
wayland_client::delegate_noop!(DummyWindow: ignore WlSurface);

#[tokio::test]
async fn wayland_clipboard_serves_multi_mime_files_and_cleans_up_on_cancel() {
    let (server, socket) = MockCompositor::start();
    let conn = Connection::from_socket(socket).unwrap();
    let (globals, mut queue) = registry_queue_init::<DummyWindow>(&conn).unwrap();
    let qh = queue.handle();
    let compositor: WlCompositor = globals.bind(&qh, 1..=6, ()).unwrap();
    let surface = compositor.create_surface(&qh, ());
    let mut window = DummyWindow;
    queue.roundtrip(&mut window).unwrap();

    let controller = WaylandDndController::new();
    let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
    let runtime = spawn_wayland_file_dnd(
        WaylandDndWindowHandle::new(
            conn.backend().display_ptr() as usize,
            surface.id().as_ptr() as usize,
        ),
        controller.clone(),
        DropAcceptance::FilesAndContent,
        events,
    )
    .unwrap();

    server.wait_for("keyboard and data device", |state| {
        state.keyboard_id.is_some() && state.data_device_id.is_some()
    });

    // 未获得键盘焦点时不能写剪贴板（符合标准 wl_data_device 协议约束）。
    let no_focus = controller
        .set_clipboard(text_clipboard_wayland_entries("hello".to_owned()))
        .await;
    assert!(matches!(no_focus, Err(WaylandClipboardError::NoFocus)));

    // 合成器发送键盘进入事件，且刻意让主线程先 roundtrip 抽干套接字，
    // 验证 worker 在处理剪贴板命令前会先 dispatch 自己队列里的焦点/serial 事件。
    server
        .commands
        .send(ServerCommand::KeyboardEnter { serial: 42 })
        .unwrap();
    queue.roundtrip(&mut window).unwrap();

    let selection = FileClipboardSelection::new(
        FileClipboardOperation::Move,
        vec![PathBuf::from("/tmp/a b"), PathBuf::from("/tmp/c")],
        FileAccess::Own,
    );
    controller
        .set_clipboard(file_clipboard_wayland_entries(&selection))
        .await
        .unwrap();

    server.wait_for("clipboard set_selection", |state| state.selection.is_some());
    let (source_id, serial) = server.state.lock().unwrap().selection.clone().unwrap();
    let source_id = source_id.expect("selection source object");
    assert_eq!(serial, 42);

    let offered = server
        .state
        .lock()
        .unwrap()
        .offered_mimes
        .get(&source_id)
        .cloned()
        .unwrap();
    for expected_mime in [
        "text/plain;charset=utf-8",
        "text/plain",
        "UTF8_STRING",
        "TEXT",
        "STRING",
        URI_LIST_MIME,
        GNOME_COPIED_FILES_MIME,
    ] {
        assert!(
            offered.iter().any(|mime| mime == expected_mime),
            "missing MIME {expected_mime} in {offered:?}"
        );
    }

    assert_eq!(
        server.read_from_source(source_id.clone(), "text/plain;charset=utf-8"),
        b"/tmp/a b\n/tmp/c"
    );
    assert_eq!(
        server.read_from_source(source_id.clone(), URI_LIST_MIME),
        b"file:///tmp/a%20b\nfile:///tmp/c"
    );
    assert_eq!(
        server.read_from_source(source_id.clone(), GNOME_COPIED_FILES_MIME),
        b"cut\nfile:///tmp/a%20b\nfile:///tmp/c"
    );

    // 合成器取消该源后，客户端销毁 wl_data_source，不留僵尸对象。
    server
        .commands
        .send(ServerCommand::CancelSource { source: source_id })
        .unwrap();
    server.wait_for("cancelled data_source destroyed", |state| {
        state.live("wl_data_source") == 0
    });

    // 失去焦点后拒绝写入。
    server
        .commands
        .send(ServerCommand::KeyboardLeave { serial: 43 })
        .unwrap();
    queue.roundtrip(&mut window).unwrap();
    let after_leave = controller
        .set_clipboard(text_clipboard_wayland_entries("after".to_owned()))
        .await;
    assert!(matches!(after_leave, Err(WaylandClipboardError::NoFocus)));

    drop(runtime);
}

#[tokio::test]
async fn wayland_clipboard_reads_files_images_text_and_empty_selections() {
    let (server, socket) = MockCompositor::start();
    let conn = Connection::from_socket(socket).unwrap();
    let (globals, mut queue) = registry_queue_init::<DummyWindow>(&conn).unwrap();
    let qh = queue.handle();
    let compositor: WlCompositor = globals.bind(&qh, 1..=6, ()).unwrap();
    let surface = compositor.create_surface(&qh, ());
    let mut window = DummyWindow;
    queue.roundtrip(&mut window).unwrap();

    let controller = WaylandDndController::new();
    let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
    let runtime = spawn_wayland_file_dnd(
        WaylandDndWindowHandle::new(
            conn.backend().display_ptr() as usize,
            surface.id().as_ptr() as usize,
        ),
        controller.clone(),
        DropAcceptance::FilesAndContent,
        events,
    )
    .unwrap();

    server.wait_for("keyboard and data device", |state| {
        state.keyboard_id.is_some() && state.data_device_id.is_some()
    });
    server
        .commands
        .send(ServerCommand::KeyboardEnter { serial: 100 })
        .unwrap();
    queue.roundtrip(&mut window).unwrap();

    // 1. 空选区返回 Ok(None)。
    assert_eq!(controller.read_clipboard().await.unwrap(), None);

    // 2. 文件选区（优先识别 x-special/gnome-copied-files，保留 cut 操作）。
    server
        .commands
        .send(ServerCommand::SetIncomingSelection {
            payloads: Some(vec![
                ("text/plain".to_owned(), b"/tmp/ignored".to_vec()),
                (
                    URI_LIST_MIME.to_owned(),
                    b"file:///tmp/a%20b\nfile:///tmp/c".to_vec(),
                ),
                (
                    GNOME_COPIED_FILES_MIME.to_owned(),
                    b"cut\nfile:///tmp/a%20b\nfile:///tmp/c".to_vec(),
                ),
            ]),
        })
        .unwrap();
    queue.roundtrip(&mut window).unwrap();
    assert_eq!(
        controller.read_clipboard().await.unwrap(),
        Some(DesktopClipboardContent::Files(FileClipboardSelection::new(
            FileClipboardOperation::Move,
            vec![PathBuf::from("/tmp/a b"), PathBuf::from("/tmp/c")],
            FileAccess::Own,
        )))
    );

    // 3. 图片选区（优先于纯文本）。
    server
        .commands
        .send(ServerCommand::SetIncomingSelection {
            payloads: Some(vec![
                ("text/plain".to_owned(), b"alt text".to_vec()),
                ("image/png".to_owned(), vec![0x89, b'P', b'N', b'G']),
            ]),
        })
        .unwrap();
    queue.roundtrip(&mut window).unwrap();
    match controller.read_clipboard().await.unwrap() {
        Some(DesktopClipboardContent::Image(image)) => {
            assert_eq!(image.mime, "image/png");
            assert_eq!(image.extension, "png");
            assert_eq!(image.bytes, vec![0x89, b'P', b'N', b'G']);
        }
        other => panic!("expected image clipboard content, got {other:?}"),
    }

    // 4. 纯文本选区。
    server
        .commands
        .send(ServerCommand::SetIncomingSelection {
            payloads: Some(vec![(
                "text/plain;charset=utf-8".to_owned(),
                b"hello bennu".to_vec(),
            )]),
        })
        .unwrap();
    queue.roundtrip(&mut window).unwrap();
    assert_eq!(
        controller.read_clipboard().await.unwrap(),
        Some(DesktopClipboardContent::Text("hello bennu".to_owned()))
    );

    // 5. 清空选区后返回 Ok(None)。
    server
        .commands
        .send(ServerCommand::SetIncomingSelection { payloads: None })
        .unwrap();
    queue.roundtrip(&mut window).unwrap();
    assert_eq!(controller.read_clipboard().await.unwrap(), None);

    drop(runtime);
}
