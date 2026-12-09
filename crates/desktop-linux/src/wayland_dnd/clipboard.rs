//! 标准 Wayland 核心协议（`wl_data_device_manager`）剪贴板读写：
//! 复用窗口共用的 Wayland 连接与每个 seat 的 `wl_data_device`，在合成器不提供
//! `zwlr_data_control_manager_v1` / `ext_data_control_manager_v1`（例如 GNOME Mutter）时
//! 提供多 MIME 写入，并直接通过 `wl_data_offer` 读取剪贴板，避免启动 `wl-paste` 抢焦点。

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::string::FromUtf8Error;
use std::sync::Arc;
use std::time::{Duration, Instant};

use smithay_client_toolkit::data_device_manager::data_offer::SelectionOffer;
use smithay_client_toolkit::data_device_manager::data_source::CopyPasteSource;
use smithay_client_toolkit::data_device_manager::WritePipe;
use smithay_client_toolkit::reexports::calloop::generic::NoIoDrop;
use smithay_client_toolkit::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay_client_toolkit::reexports::calloop::{PostAction, RegistrationToken};
use thiserror::Error;
use tokio::sync::oneshot;
use wayland_client::protocol::wl_data_source::WlDataSource;
use wayland_client::{Proxy, QueueHandle};

use super::payload::send_when_writable;
use super::WaylandFileDnd;
use crate::dropped_content::MAX_DROPPED_CONTENT_BYTES;
use crate::file_clipboard::{
    parse_gnome_copied_files, parse_uri_list, select_image_mime, select_text_mime, ClipboardImage,
    DesktopClipboardContent, FileClipboardOperation, FileClipboardPayloadError,
    FileClipboardSelection, GNOME_COPIED_FILES_MIME, URI_LIST_MIME,
};

const CLIPBOARD_READ_TIMEOUT: Duration = Duration::from_secs(5);
const CLIPBOARD_READ_CHUNK_BYTES: usize = 8192;

#[derive(Debug, Clone)]
pub struct WaylandClipboardEntry {
    pub mime_type: String,
    pub bytes: Arc<[u8]>,
}

#[derive(Debug, Error)]
pub enum WaylandClipboardError {
    #[error("Wayland window does not have keyboard focus for clipboard access")]
    NoFocus,
    #[error("Wayland seat has not received an input serial for clipboard access")]
    NoSerial,
    #[error("Wayland clipboard worker is not running")]
    WorkerStopped,
    #[error("could not read Wayland clipboard payload: {0}")]
    ReceiveFailed(String),
    #[error("timed out waiting for Wayland clipboard payload")]
    Timeout,
    #[error("Wayland clipboard payload is larger than {limit_mib} MB")]
    PayloadTooLarge { limit_mib: usize },
    #[error("Wayland clipboard payload for {mime} is not valid UTF-8: {source}")]
    InvalidUtf8 {
        mime: String,
        #[source]
        source: FromUtf8Error,
    },
    #[error("clipboard payload for {mime} is invalid: {source}")]
    InvalidPayload {
        mime: &'static str,
        #[source]
        source: FileClipboardPayloadError,
    },
}

pub(super) struct ClipboardSourceSession {
    pub(super) source: CopyPasteSource,
    entries: Vec<WaylandClipboardEntry>,
}

pub(super) enum PendingClipboardCommand {
    Set {
        entries: Vec<WaylandClipboardEntry>,
        reply: oneshot::Sender<Result<(), WaylandClipboardError>>,
    },
    Read {
        reply: oneshot::Sender<Result<Option<DesktopClipboardContent>, WaylandClipboardError>>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClipboardReadCandidate {
    GnomeCopiedFiles,
    UriList,
    Image {
        mime: String,
        extension: &'static str,
    },
    Text {
        mime: String,
    },
}

impl ClipboardReadCandidate {
    fn mime(&self) -> &str {
        match self {
            Self::GnomeCopiedFiles => GNOME_COPIED_FILES_MIME,
            Self::UriList => URI_LIST_MIME,
            Self::Image { mime, .. } | Self::Text { mime } => mime,
        }
    }
}

pub(super) struct ClipboardRead {
    id: u64,
    offer: SelectionOffer,
    remaining_candidates: Vec<ClipboardReadCandidate>,
    current: ClipboardReadCandidate,
    data: Vec<u8>,
    reply: Option<oneshot::Sender<Result<Option<DesktopClipboardContent>, WaylandClipboardError>>>,
    pipe_token: Option<RegistrationToken>,
    timer_token: Option<RegistrationToken>,
}

impl WaylandFileDnd {
    /// 先把剪贴板命令排到下一次 idle：主线程（winit）可能已经把 Wayland 套接字读空，
    /// 发给本线程 `wl_keyboard`/`wl_pointer`/`wl_data_device` 的事件还躺在本线程的
    /// `EventQueue` 里；经过一次 `WaylandSource::before_sleep()` 再处理命令，才能保证
    /// 焦点、serial 和 `selection_offer` 都是最新的。
    pub(super) fn enqueue_clipboard_command(
        &mut self,
        command: PendingClipboardCommand,
        qh: &QueueHandle<Self>,
    ) {
        self.pending_clipboard_commands.push(command);
        if self.clipboard_idle_scheduled {
            return;
        }
        self.clipboard_idle_scheduled = true;
        let idle_qh = qh.clone();
        self.loop_handle.insert_idle(move |dnd| {
            dnd.process_pending_clipboard_commands(&idle_qh);
        });
    }

    fn process_pending_clipboard_commands(&mut self, qh: &QueueHandle<Self>) {
        self.clipboard_idle_scheduled = false;
        let commands = std::mem::take(&mut self.pending_clipboard_commands);
        for command in commands {
            match command {
                PendingClipboardCommand::Set { entries, reply } => {
                    let result = self.handle_set_clipboard(entries, qh);
                    let _ = reply.send(result);
                }
                PendingClipboardCommand::Read { reply } => {
                    self.handle_read_clipboard(reply);
                }
            }
        }
    }

    fn active_clipboard_seat_index(&self) -> Option<usize> {
        if let Some(latest_id) = &self.latest_clipboard_seat {
            if let Some(index) = self
                .seat_objects
                .iter()
                .position(|seat| seat.seat.id() == *latest_id && seat.has_keyboard_focus)
            {
                return Some(index);
            }
        }
        self.seat_objects
            .iter()
            .position(|seat| seat.has_keyboard_focus)
    }

    fn handle_set_clipboard(
        &mut self,
        entries: Vec<WaylandClipboardEntry>,
        qh: &QueueHandle<Self>,
    ) -> Result<(), WaylandClipboardError> {
        let seat_index = self
            .active_clipboard_seat_index()
            .ok_or(WaylandClipboardError::NoFocus)?;
        let serial = self.seat_objects[seat_index]
            .latest_serial
            .ok_or(WaylandClipboardError::NoSerial)?;

        let mut seen = HashSet::with_capacity(entries.len());
        let mut unique_entries = Vec::with_capacity(entries.len());
        let mut mime_types = Vec::with_capacity(entries.len());
        for entry in entries {
            if seen.insert(entry.mime_type.clone()) {
                mime_types.push(entry.mime_type.clone());
                unique_entries.push(entry);
            }
        }

        let source = self
            .data_device_state
            .create_copy_paste_source(qh, mime_types);
        source.set_selection(&self.seat_objects[seat_index].data_device, serial);
        let _ = self.conn.flush();
        tracing::debug!(
            serial,
            mime_count = unique_entries.len(),
            "Wayland multi-MIME clipboard selection set"
        );
        self.clipboard_sources.push(ClipboardSourceSession {
            source,
            entries: unique_entries,
        });
        Ok(())
    }

    fn handle_read_clipboard(
        &mut self,
        reply: oneshot::Sender<Result<Option<DesktopClipboardContent>, WaylandClipboardError>>,
    ) {
        let Some(seat_index) = self.active_clipboard_seat_index() else {
            let _ = reply.send(Err(WaylandClipboardError::NoFocus));
            return;
        };
        let Some(offer) = self.seat_objects[seat_index]
            .data_device
            .data()
            .selection_offer()
        else {
            let _ = reply.send(Ok(None));
            return;
        };
        let mime_types = offer.with_mime_types(|mimes| mimes.to_vec());
        let mut candidates = clipboard_read_candidates(&mime_types);
        if candidates.is_empty() {
            let _ = reply.send(Ok(None));
            return;
        }
        let current = candidates.remove(0);
        let id = self.next_clipboard_read_id;
        self.next_clipboard_read_id = self.next_clipboard_read_id.wrapping_add(1);

        let timer_token = match self.loop_handle.insert_source(
            Timer::from_deadline(Instant::now() + CLIPBOARD_READ_TIMEOUT),
            move |_, _, dnd| {
                dnd.timeout_clipboard_read(id);
                TimeoutAction::Drop
            },
        ) {
            Ok(token) => Some(token),
            Err(error) => {
                let _ = reply.send(Err(WaylandClipboardError::ReceiveFailed(format!(
                    "could not register clipboard timeout: {error}"
                ))));
                return;
            }
        };

        let read = ClipboardRead {
            id,
            offer,
            remaining_candidates: candidates,
            current,
            data: Vec::new(),
            reply: Some(reply),
            pipe_token: None,
            timer_token,
        };
        self.start_clipboard_read_pipe(read);
    }

    fn start_clipboard_read_pipe(&mut self, mut read: ClipboardRead) {
        let mime = read.current.mime().to_owned();
        let read_pipe = match read.offer.receive(mime.clone()) {
            Ok(pipe) => pipe,
            Err(error) => {
                self.finish_clipboard_read(
                    read,
                    Err(WaylandClipboardError::ReceiveFailed(format!(
                        "could not receive {mime}: {error:?}"
                    ))),
                );
                return;
            }
        };
        let _ = self.conn.flush();
        if let Err(error) = rustix::io::ioctl_fionbio(&read_pipe, true) {
            self.finish_clipboard_read(
                read,
                Err(WaylandClipboardError::ReceiveFailed(format!(
                    "could not make clipboard pipe non-blocking: {error}"
                ))),
            );
            return;
        }

        let read_id = read.id;
        match self
            .loop_handle
            .insert_source(read_pipe, move |_, file, dnd| {
                dnd.read_clipboard_pipe(read_id, file)
            }) {
            Ok(pipe_token) => {
                read.pipe_token = Some(pipe_token);
                self.clipboard_reads.push(read);
            }
            Err(error) => {
                self.finish_clipboard_read(
                    read,
                    Err(WaylandClipboardError::ReceiveFailed(format!(
                        "could not register clipboard pipe reader: {error}"
                    ))),
                );
            }
        }
    }

    fn read_clipboard_pipe(
        &mut self,
        read_id: u64,
        file: &mut NoIoDrop<fs::File>,
    ) -> PostAction {
        let Some(position) = self
            .clipboard_reads
            .iter()
            .position(|read| read.id == read_id)
        else {
            return PostAction::Remove;
        };
        let mut read = self.clipboard_reads.remove(position);
        let mut buffer = [0u8; CLIPBOARD_READ_CHUNK_BYTES];
        let outcome = {
            let file = unsafe { file.get_mut() };
            loop {
                match file.read(&mut buffer) {
                    Ok(0) => break PipeReadOutcome::Finished,
                    Ok(count) => {
                        if read.data.len() + count > MAX_DROPPED_CONTENT_BYTES {
                            break PipeReadOutcome::TooLarge;
                        }
                        read.data.extend_from_slice(&buffer[..count]);
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        break PipeReadOutcome::Continue;
                    }
                    Err(error) => break PipeReadOutcome::Failed(error),
                }
            }
        };

        match outcome {
            PipeReadOutcome::Continue => {
                self.clipboard_reads.push(read);
                PostAction::Continue
            }
            PipeReadOutcome::Finished => {
                read.pipe_token = None;
                self.complete_clipboard_candidate(read);
                PostAction::Remove
            }
            PipeReadOutcome::TooLarge => {
                read.pipe_token = None;
                self.finish_clipboard_read(
                    read,
                    Err(WaylandClipboardError::PayloadTooLarge {
                        limit_mib: MAX_DROPPED_CONTENT_BYTES / 1024 / 1024,
                    }),
                );
                PostAction::Remove
            }
            PipeReadOutcome::Failed(error) => {
                read.pipe_token = None;
                self.finish_clipboard_read(
                    read,
                    Err(WaylandClipboardError::ReceiveFailed(error.to_string())),
                );
                PostAction::Remove
            }
        }
    }

    fn complete_clipboard_candidate(&mut self, mut read: ClipboardRead) {
        let parsed = parse_clipboard_candidate(&read.current, std::mem::take(&mut read.data));
        match parsed {
            Ok(Some(content)) => self.finish_clipboard_read(read, Ok(Some(content))),
            Err(error) => self.finish_clipboard_read(read, Err(error)),
            Ok(None) => {
                if read.remaining_candidates.is_empty() {
                    self.finish_clipboard_read(read, Ok(None));
                } else {
                    read.current = read.remaining_candidates.remove(0);
                    self.start_clipboard_read_pipe(read);
                }
            }
        }
    }

    fn timeout_clipboard_read(&mut self, read_id: u64) {
        let Some(position) = self
            .clipboard_reads
            .iter()
            .position(|read| read.id == read_id)
        else {
            return;
        };
        let mut read = self.clipboard_reads.remove(position);
        read.timer_token = None;
        self.finish_clipboard_read(read, Err(WaylandClipboardError::Timeout));
    }

    fn finish_clipboard_read(
        &mut self,
        mut read: ClipboardRead,
        result: Result<Option<DesktopClipboardContent>, WaylandClipboardError>,
    ) {
        if let Some(token) = read.pipe_token.take() {
            self.loop_handle.remove(token);
        }
        if let Some(token) = read.timer_token.take() {
            self.loop_handle.remove(token);
        }
        if let Some(reply) = read.reply.take() {
            let _ = reply.send(result);
        }
    }

    pub(super) fn send_clipboard_request(
        &mut self,
        source: &WlDataSource,
        mime: &str,
        write_pipe: WritePipe,
    ) -> bool {
        let Some(session) = self
            .clipboard_sources
            .iter()
            .find(|session| session.source.inner() == source)
        else {
            return false;
        };

        if let Some(entry) = session.entries.iter().find(|entry| entry.mime_type == mime) {
            tracing::debug!(mime, "Wayland clipboard target requested payload");
            send_when_writable(&self.loop_handle, write_pipe, entry.bytes.clone());
        }
        true
    }

    pub(super) fn cancel_clipboard_source(&mut self, source: &WlDataSource) {
        let before = self.clipboard_sources.len();
        self.clipboard_sources
            .retain(|session| session.source.inner() != source);
        if self.clipboard_sources.len() != before {
            tracing::debug!("Wayland clipboard selection source cancelled");
        }
    }
}

enum PipeReadOutcome {
    Continue,
    Finished,
    TooLarge,
    Failed(io::Error),
}

fn clipboard_read_candidates(mime_types: &[String]) -> Vec<ClipboardReadCandidate> {
    let mut candidates = Vec::new();
    if mime_types
        .iter()
        .any(|mime_type| mime_type == GNOME_COPIED_FILES_MIME)
    {
        candidates.push(ClipboardReadCandidate::GnomeCopiedFiles);
        // 与 file_clipboard::read_file_clipboard_from_mime_types 保持一致：
        // 存在 x-special/gnome-copied-files 时只认它，解析失败也直接报错，不回退到其他 MIME。
        return candidates;
    }

    if mime_types
        .iter()
        .any(|mime_type| mime_type == URI_LIST_MIME)
    {
        candidates.push(ClipboardReadCandidate::UriList);
    }

    if let Some((mime, extension)) = select_image_mime(mime_types) {
        candidates.push(ClipboardReadCandidate::Image {
            mime: mime.to_owned(),
            extension,
        });
    }

    if let Some(mime) = select_text_mime(mime_types) {
        candidates.push(ClipboardReadCandidate::Text {
            mime: mime.to_owned(),
        });
    }

    candidates
}

fn parse_clipboard_candidate(
    candidate: &ClipboardReadCandidate,
    bytes: Vec<u8>,
) -> Result<Option<DesktopClipboardContent>, WaylandClipboardError> {
    match candidate {
        ClipboardReadCandidate::GnomeCopiedFiles => {
            let payload = String::from_utf8(bytes).map_err(|source| {
                WaylandClipboardError::InvalidUtf8 {
                    mime: GNOME_COPIED_FILES_MIME.to_owned(),
                    source,
                }
            })?;
            let selection = parse_gnome_copied_files(&payload).map_err(|source| {
                WaylandClipboardError::InvalidPayload {
                    mime: GNOME_COPIED_FILES_MIME,
                    source,
                }
            })?;
            Ok(Some(DesktopClipboardContent::Files(selection)))
        }
        ClipboardReadCandidate::UriList => {
            let payload =
                String::from_utf8(bytes).map_err(|source| WaylandClipboardError::InvalidUtf8 {
                    mime: URI_LIST_MIME.to_owned(),
                    source,
                })?;
            let (paths, access) =
                parse_uri_list(&payload).map_err(|source| WaylandClipboardError::InvalidPayload {
                    mime: URI_LIST_MIME,
                    source,
                })?;
            if paths.is_empty() {
                return Ok(None);
            }
            Ok(Some(DesktopClipboardContent::Files(
                FileClipboardSelection::new(FileClipboardOperation::Copy, paths, access),
            )))
        }
        ClipboardReadCandidate::Image { mime, extension } => {
            if bytes.is_empty() {
                return Ok(None);
            }
            Ok(Some(DesktopClipboardContent::Image(ClipboardImage::new(
                mime.clone(),
                *extension,
                bytes,
            ))))
        }
        ClipboardReadCandidate::Text { mime } => {
            let text =
                String::from_utf8(bytes).map_err(|source| WaylandClipboardError::InvalidUtf8 {
                    mime: mime.clone(),
                    source,
                })?;
            if text.is_empty() {
                return Ok(None);
            }
            Ok(Some(DesktopClipboardContent::Text(text)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_stop_at_gnome_copied_files_when_present() {
        let mimes = vec![
            "text/plain".to_owned(),
            URI_LIST_MIME.to_owned(),
            GNOME_COPIED_FILES_MIME.to_owned(),
            "image/png".to_owned(),
        ];

        assert_eq!(
            clipboard_read_candidates(&mimes),
            vec![ClipboardReadCandidate::GnomeCopiedFiles]
        );
    }

    #[test]
    fn candidates_order_uri_list_then_image_then_text() {
        let mimes = vec![
            "text/plain;charset=utf-8".to_owned(),
            "image/webp".to_owned(),
            URI_LIST_MIME.to_owned(),
        ];

        assert_eq!(
            clipboard_read_candidates(&mimes),
            vec![
                ClipboardReadCandidate::UriList,
                ClipboardReadCandidate::Image {
                    mime: "image/webp".to_owned(),
                    extension: "webp",
                },
                ClipboardReadCandidate::Text {
                    mime: "text/plain;charset=utf-8".to_owned(),
                },
            ]
        );
    }
}
