//! Wayland data-control clipboard state and protocol management.
//!
//! Maintains clipboard integration across the Wayland event loop and portal
//! D-Bus runtime paths, handling selection offers, source publication, and
//! cross-thread state updates.
use std::{
    collections::HashMap,
    os::unix::io::OwnedFd,
    sync::{Arc, Mutex},
};

use wayland_client::{QueueHandle, protocol::wl_seat::WlSeat};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::ExtDataControlDeviceV1,
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::ExtDataControlOfferV1,
    ext_data_control_source_v1::ExtDataControlSourceV1,
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
    zwlr_data_control_source_v1::ZwlrDataControlSourceV1,
};

use super::dispatch::WaylandState;

// === Protocol object enums ===
// These wrap both ext and wlr variants so DataControlState can work
// with either protocol transparently.

/// Data control manager (either ext or wlr).
#[non_exhaustive]
pub enum DataControlManager {
    /// ext-data-control-v1 manager.
    Ext(ExtDataControlManagerV1),
    /// wlr-data-control-unstable-v1 manager.
    Wlr(ZwlrDataControlManagerV1),
}

/// Data control device (either ext or wlr).
#[non_exhaustive]
pub enum DataControlDevice {
    /// ext-data-control-v1 device.
    Ext(ExtDataControlDeviceV1),
    /// wlr-data-control-unstable-v1 device.
    Wlr(ZwlrDataControlDeviceV1),
}

/// Data control offer (either ext or wlr).
#[non_exhaustive]
pub enum DataControlOffer {
    /// ext-data-control-v1 offer.
    Ext(ExtDataControlOfferV1),
    /// wlr-data-control-unstable-v1 offer.
    Wlr(ZwlrDataControlOfferV1),
}

impl DataControlOffer {
    /// Request data transfer for a MIME type.
    ///
    /// Tells the source client to write data to the provided fd.
    pub fn receive(&self, mime_type: &str, fd: &OwnedFd) {
        use std::os::unix::io::AsFd;
        match self {
            DataControlOffer::Ext(offer) => offer.receive(mime_type.to_string(), fd.as_fd()),
            DataControlOffer::Wlr(offer) => offer.receive(mime_type.to_string(), fd.as_fd()),
        }
    }

    /// Destroy this offer.
    pub fn destroy(&self) {
        match self {
            DataControlOffer::Ext(offer) => offer.destroy(),
            DataControlOffer::Wlr(offer) => offer.destroy(),
        }
    }
}

/// Data control source (either ext or wlr).
enum DataControlSource {
    /// ext-data-control-v1 source.
    Ext(ExtDataControlSourceV1),
    /// wlr-data-control-unstable-v1 source.
    Wlr(ZwlrDataControlSourceV1),
}

impl DataControlSource {
    /// Advertise a MIME type on this source.
    fn offer(&self, mime_type: &str) {
        match self {
            DataControlSource::Ext(source) => source.offer(mime_type.to_string()),
            DataControlSource::Wlr(source) => source.offer(mime_type.to_string()),
        }
    }

    /// Destroy this source.
    fn destroy(&self) {
        match self {
            DataControlSource::Ext(source) => source.destroy(),
            DataControlSource::Wlr(source) => source.destroy(),
        }
    }
}

// === Commands and shared state ===

/// Commands sent from clipboard backends to the Wayland event loop thread.
#[derive(Debug)]
#[non_exhaustive]
pub enum ClipboardCommand {
    /// Set the clipboard selection on the compositor.
    ///
    /// Creates a data control source with the offered MIME types and
    /// stores the data for responding to `send` events.
    SetSelection {
        /// MIME types to advertise.
        mime_types: Vec<String>,
        /// Data for each MIME type (written to fd on `send` event).
        data: HashMap<String, Vec<u8>>,
        /// Id from [`SharedClipboardState::begin_local_selection`], recorded
        /// as owned once the source holding this selection is installed.
        selection_id: u64,
    },
    /// Update source data for a MIME type without re-creating the source.
    ///
    /// Used when data wasn't available at `SetSelection` time (eager fetch
    /// from a remote clipboard). The Wayland data source stays unchanged;
    /// only the cached data map is updated so the next `send` event can
    /// serve the requested MIME type.
    UpdateSourceData {
        /// MIME type key for the data.
        mime_type: String,
        /// Data bytes to cache.
        data: Vec<u8>,
    },
    /// Receive clipboard data from the current compositor offer.
    ///
    /// Calls `offer.receive(mime_type, fd)` on the event loop thread.
    /// The caller reads from the other end of the pipe.
    ReceiveFromOffer {
        /// MIME type to request.
        mime_type: String,
        /// Write end of the pipe (compositor writes data here).
        fd: OwnedFd,
    },
}

/// Shared clipboard state readable from any thread.
///
/// Updated by the event loop thread when the compositor's selection changes.
/// Read by clipboard backends to report current state.
#[derive(Default)]
pub struct SharedClipboardState {
    /// MIME types of the current compositor selection.
    pub mime_types: Vec<String>,
    /// Serial number, incremented on each selection change.
    pub serial: u32,
    /// Last id handed out by [`Self::begin_local_selection`].
    next_selection_id: u64,
    /// Local selection requested by a backend whose source the Wayland
    /// thread has not installed yet.
    pending_selection: Option<u64>,
    /// Local selection whose source the Wayland thread installed and that
    /// still holds the compositor selection.
    owned_selection: Option<u64>,
    /// Change notification callback.
    ///
    /// Called on the event loop thread when selection changes.
    /// Typically captures a tokio channel sender for async notification.
    pub on_change: Option<Arc<dyn Fn(Vec<String>) + Send + Sync>>,
}

impl SharedClipboardState {
    /// Start a local selection: returns its id, pending until the Wayland
    /// thread installs its source.
    pub fn begin_local_selection(&mut self) -> u64 {
        self.next_selection_id += 1;
        self.pending_selection = Some(self.next_selection_id);
        self.next_selection_id
    }

    /// Whether the local selection `id` is still ours: requested and not yet
    /// installed, or installed and not cancelled since. Backends serve their
    /// read-back cache only while this holds.
    pub fn is_local_selection(&self, id: u64) -> bool {
        self.pending_selection == Some(id) || self.owned_selection == Some(id)
    }

    /// Forget a pending local selection whose command never reached the
    /// Wayland thread.
    pub fn abandon_local_selection(&mut self, id: u64) {
        if self.pending_selection == Some(id) {
            self.pending_selection = None;
        }
    }
}

// === Data control state ===

/// Accumulated MIME types for a pending data offer.
///
/// Between `data_offer` and `selection` events, the compositor sends
/// `offer` events with MIME types. We collect them here.
#[derive(Default)]
struct PendingOffer {
    /// MIME types accumulated from `offer` events.
    mime_types: Vec<String>,
}

/// Central data-control state stored in [`WaylandState`].
///
/// Owns protocol object lifecycle and routes clipboard events into shared
/// state visible to portal-facing code.
pub struct DataControlState {
    /// The data control manager global.
    pub manager: Option<DataControlManager>,
    /// The data control device (per-seat).
    pub device: Option<DataControlDevice>,
    /// The current selection offer from the compositor.
    current_offer: Option<DataControlOffer>,
    /// The data source we created for SetSelection (if any).
    current_source: Option<DataControlSource>,
    /// Selection id of `current_source`.
    current_selection_id: Option<u64>,
    /// Data cached for our source's `send` events.
    source_data: HashMap<String, Vec<u8>>,
    /// Pending offer being built up (between data_offer and selection events).
    pending_offer: Option<(DataControlOffer, PendingOffer)>,
    /// Shared clipboard state for cross-thread access.
    pub shared_state: Arc<Mutex<SharedClipboardState>>,
}

impl Default for DataControlState {
    fn default() -> Self {
        Self {
            manager: None,
            device: None,
            current_offer: None,
            current_source: None,
            current_selection_id: None,
            source_data: HashMap::new(),
            pending_offer: None,
            shared_state: Arc::new(Mutex::new(SharedClipboardState::default())),
        }
    }
}

impl DataControlState {
    /// Create a data control device from the manager and seat.
    ///
    /// Must be called after both the manager and seat are bound.
    pub fn create_device(&mut self, seat: &WlSeat, qh: &QueueHandle<WaylandState>) {
        let device = match &self.manager {
            Some(DataControlManager::Ext(mgr)) => {
                DataControlDevice::Ext(mgr.get_data_device(seat, qh, ()))
            }
            Some(DataControlManager::Wlr(mgr)) => {
                DataControlDevice::Wlr(mgr.get_data_device(seat, qh, ()))
            }
            None => {
                tracing::error!("Cannot create data control device: manager not bound");
                return;
            }
        };

        tracing::debug!("Created data control device");
        self.device = Some(device);
    }

    /// Handle a `data_offer` event from the device.
    ///
    /// A new offer is being introduced. Store it and start collecting
    /// MIME types from subsequent `offer` events.
    pub fn on_data_offer_ext(&mut self, offer: ExtDataControlOfferV1) {
        self.set_pending_offer(DataControlOffer::Ext(offer));
    }

    /// Handle a `data_offer` event from the device (wlr variant).
    pub fn on_data_offer_wlr(&mut self, offer: ZwlrDataControlOfferV1) {
        self.set_pending_offer(DataControlOffer::Wlr(offer));
    }

    fn set_pending_offer(&mut self, offer: DataControlOffer) {
        // Destroy any pending offer that wasn't used
        if let Some((old_offer, _)) = self.pending_offer.take() {
            old_offer.destroy();
        }
        self.pending_offer = Some((offer, PendingOffer::default()));
    }

    /// Handle an `offer` event on a data offer (MIME type offered).
    pub fn on_offer_mime_type(&mut self, mime_type: String) {
        if let Some((_, ref mut pending)) = self.pending_offer {
            pending.mime_types.push(mime_type);
        }
    }

    /// Handle the `selection` event from the device.
    ///
    /// The compositor's selection has changed. The pending offer
    /// (with accumulated MIME types) becomes the current offer.
    pub fn on_selection(&mut self) {
        // Destroy the current offer before replacing it
        if let Some(old) = self.current_offer.take() {
            old.destroy();
        }

        // Promote the pending offer to current
        let mime_types = if let Some((offer, pending)) = self.pending_offer.take() {
            let types = pending.mime_types;
            self.current_offer = Some(offer);
            types
        } else {
            // NULL selection (clipboard cleared)
            Vec::new()
        };

        tracing::debug!(
            mime_types = ?mime_types,
            "Compositor selection changed"
        );

        // Update shared state and notify
        if let Ok(mut shared) = self.shared_state.lock() {
            shared.serial += 1;
            shared.mime_types.clone_from(&mime_types);

            if let Some(ref callback) = shared.on_change {
                callback(mime_types);
            }
        }
    }

    /// Handle the `selection` event with a NULL offer (selection cleared).
    pub fn on_selection_cleared(&mut self) {
        if let Some(old) = self.current_offer.take() {
            old.destroy();
        }
        // Clear any pending offer too
        if let Some((offer, _)) = self.pending_offer.take() {
            offer.destroy();
        }

        tracing::debug!("Compositor selection cleared");

        if let Ok(mut shared) = self.shared_state.lock() {
            shared.serial += 1;
            shared.mime_types.clear();

            if let Some(ref callback) = shared.on_change {
                callback(Vec::new());
            }
        }
    }

    /// Update cached source data for a MIME type.
    ///
    /// Inserts or replaces data in the `source_data` map without
    /// re-creating the Wayland data source. Used when data arrives
    /// after `set_selection` was called with an empty data map
    /// (eager fetch from a remote clipboard).
    pub fn update_source_data(&mut self, mime_type: String, data: Vec<u8>) {
        tracing::debug!(
            mime_type = %mime_type,
            bytes = data.len(),
            "Source data updated (post-announcement)"
        );
        self.source_data.insert(mime_type, data);
    }

    /// Handle a `send` event on our data source.
    ///
    /// The compositor (or another client pasting) wants data in the
    /// specified MIME type. Write it to the provided fd.
    pub fn on_source_send(&self, mime_type: &str, fd: OwnedFd) {
        use std::io::Write;

        // Try exact match first, then fall back to base MIME type without
        // parameters (e.g., "text/plain;charset=utf-8" → "text/plain").
        // Compositors commonly request charset variants of text MIME types.
        let data = self.source_data.get(mime_type).or_else(|| {
            let base = mime_type.split(';').next()?.trim();
            tracing::debug!(
                requested = mime_type,
                matched = base,
                "MIME charset fallback"
            );
            self.source_data.get(base)
        });

        if let Some(data) = data {
            let mut file = fd_to_file(fd);
            if let Err(e) = file.write_all(data) {
                tracing::error!(
                    mime_type,
                    error = %e,
                    "Failed to write clipboard data for send event"
                );
            }
            // File (and fd) is dropped/closed here
        } else {
            tracing::warn!("Source send event for unknown MIME type");
            // fd is dropped/closed here, signaling no data
        }
    }

    /// Handle the `cancelled` event on our data source.
    ///
    /// Our source has been replaced by another. Clean up.
    pub fn on_source_cancelled(&mut self) {
        tracing::debug!("Data control source cancelled");
        if let Some(source) = self.current_source.take() {
            source.destroy();
        }
        self.source_data.clear();
        self.release_selection();
    }

    /// Mark the selection of the current source as no longer ours.
    ///
    /// Only the selection installed by this thread is released, so a source
    /// cancelled before a newer `SetSelection` is processed does not
    /// invalidate the selection that is still pending.
    fn release_selection(&mut self) {
        if let Some(id) = self.current_selection_id.take()
            && let Ok(mut shared) = self.shared_state.lock()
            && shared.owned_selection == Some(id)
        {
            shared.owned_selection = None;
        }
    }

    /// Record that the source for selection `id` holds the selection now.
    fn own_selection(&mut self, id: u64) {
        self.current_selection_id = Some(id);
        if let Ok(mut shared) = self.shared_state.lock() {
            shared.owned_selection = Some(id);
            if shared.pending_selection == Some(id) {
                shared.pending_selection = None;
            }
        }
    }

    /// Do the selection bookkeeping of a successful [`Self::set_selection`]
    /// without a compositor.
    #[cfg(test)]
    pub(crate) fn install_selection_for_test(&mut self, id: u64) {
        self.release_selection();
        self.own_selection(id);
    }

    /// Record that the source for selection `id` could not be installed.
    fn fail_selection(&self, id: u64) {
        if let Ok(mut shared) = self.shared_state.lock() {
            shared.abandon_local_selection(id);
        }
    }

    /// Handle the `finished` event on the device.
    ///
    /// The data control device is no longer valid.
    pub fn on_device_finished(&mut self) {
        tracing::debug!("Data control device finished");
        self.device = None;

        if let Some(offer) = self.current_offer.take() {
            offer.destroy();
        }
        if let Some((offer, _)) = self.pending_offer.take() {
            offer.destroy();
        }
        if let Some(source) = self.current_source.take() {
            source.destroy();
        }
        self.source_data.clear();
        // Without a device no selection of ours can be set or kept, so a
        // pending one is dropped as well.
        self.release_selection();
        if let Ok(mut shared) = self.shared_state.lock() {
            shared.pending_selection = None;
        }
    }

    /// Process a SetSelection command.
    ///
    /// Creates a new data-control source, advertises MIME types, and sets it
    /// as the active compositor selection.
    pub fn set_selection(
        &mut self,
        mime_types: &[String],
        data: HashMap<String, Vec<u8>>,
        selection_id: u64,
        qh: &QueueHandle<WaylandState>,
    ) {
        // Destroy the existing source before replacing it
        if let Some(source) = self.current_source.take() {
            source.destroy();
        }
        self.release_selection();

        let new_source = match &self.manager {
            Some(DataControlManager::Ext(mgr)) => {
                DataControlSource::Ext(mgr.create_data_source(qh, ()))
            }
            Some(DataControlManager::Wlr(mgr)) => {
                DataControlSource::Wlr(mgr.create_data_source(qh, ()))
            }
            None => {
                tracing::error!("Cannot set selection: manager not bound");
                self.fail_selection(selection_id);
                return;
            }
        };

        // Advertise MIME types
        for mime_type in mime_types {
            new_source.offer(mime_type);
        }

        // Set as selection on the device
        match (&self.device, &new_source) {
            (Some(DataControlDevice::Ext(dev)), DataControlSource::Ext(src)) => {
                dev.set_selection(Some(src));
            }
            (Some(DataControlDevice::Wlr(dev)), DataControlSource::Wlr(src)) => {
                dev.set_selection(Some(src));
            }
            _ => {
                tracing::error!(
                    "Cannot set selection: device/source protocol mismatch or no device"
                );
                new_source.destroy();
                self.fail_selection(selection_id);
                return;
            }
        }

        tracing::debug!(
            mime_types = ?mime_types,
            "Set clipboard selection on compositor"
        );

        self.source_data = data;
        self.current_source = Some(new_source);
        self.own_selection(selection_id);
    }

    /// Process a ReceiveFromOffer command.
    ///
    /// Calls `offer.receive(mime_type, fd)` to request data from the
    /// compositor. The caller reads from the other end of the pipe.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "OwnedFd must be owned so it is dropped after the receive call"
    )]
    pub fn receive_from_offer(&self, mime_type: &str, fd: OwnedFd) {
        match &self.current_offer {
            Some(offer) => {
                offer.receive(mime_type, &fd);
                tracing::debug!("Requested clipboard data from compositor offer");
            }
            None => {
                tracing::warn!("ReceiveFromOffer but no current offer");
                // fd is dropped, closing the pipe — caller will get EOF
            }
        }
    }
}

/// Convert an OwnedFd to a File, taking ownership.
#[expect(
    unsafe_code,
    reason = "from_raw_fd requires unsafe to take ownership of the file descriptor"
)]
fn fd_to_file(fd: OwnedFd) -> std::fs::File {
    use std::os::unix::io::{AsRawFd, FromRawFd};
    let file = unsafe { std::fs::File::from_raw_fd(fd.as_raw_fd()) };
    std::mem::forget(fd);
    file
}

#[cfg(test)]
#[expect(
    unsafe_code,
    reason = "tests use from_raw_fd to create OwnedFd from pipe file descriptors"
)]
mod tests {
    use std::os::unix::io::FromRawFd;

    use super::*;

    #[test]
    fn test_shared_clipboard_state_default() {
        let state = SharedClipboardState::default();
        assert!(state.mime_types.is_empty());
        assert_eq!(state.serial, 0);
        assert!(state.on_change.is_none());
    }

    #[test]
    fn test_data_control_state_default() {
        let state = DataControlState::default();
        assert!(state.manager.is_none());
        assert!(state.device.is_none());
        assert!(state.current_offer.is_none());
        assert!(state.current_source.is_none());
        assert!(state.source_data.is_empty());
        assert!(state.pending_offer.is_none());
    }

    #[test]
    fn test_on_selection_cleared() {
        let mut state = DataControlState::default();

        // Register a callback to verify it's called
        let called = Arc::new(Mutex::new(false));
        let called_clone = Arc::clone(&called);
        if let Ok(mut shared) = state.shared_state.lock() {
            shared.on_change = Some(Arc::new(move |types: Vec<String>| {
                assert!(types.is_empty());
                *called_clone.lock().unwrap() = true;
            }));
        }

        state.on_selection_cleared();

        assert!(*called.lock().unwrap());
        assert!(state.shared_state.lock().unwrap().mime_types.is_empty());
        assert_eq!(state.shared_state.lock().unwrap().serial, 1);
    }

    #[test]
    fn test_on_source_cancelled() {
        let mut state = DataControlState::default();
        state
            .source_data
            .insert("text/plain".to_string(), b"hello".to_vec());

        state.on_source_cancelled();

        assert!(state.current_source.is_none());
        assert!(state.source_data.is_empty());
    }

    #[test]
    fn test_source_cancelled_releases_owned_selection() {
        let mut state = DataControlState::default();
        let id = state.shared_state.lock().unwrap().begin_local_selection();
        state.own_selection(id);
        assert!(state.shared_state.lock().unwrap().is_local_selection(id));

        state.on_source_cancelled();

        assert!(!state.shared_state.lock().unwrap().is_local_selection(id));
    }

    #[test]
    fn test_old_source_cancelled_keeps_pending_selection() {
        // A backend requests a new selection while the source of the
        // previous one is still installed; that source is cancelled before
        // the Wayland thread processes the new SetSelection.
        let mut state = DataControlState::default();
        let old = state.shared_state.lock().unwrap().begin_local_selection();
        state.own_selection(old);
        let new = state.shared_state.lock().unwrap().begin_local_selection();

        state.on_source_cancelled();

        let shared = state.shared_state.lock().unwrap();
        assert!(!shared.is_local_selection(old));
        assert!(shared.is_local_selection(new));
    }

    #[test]
    fn test_installing_new_selection_releases_previous() {
        let mut state = DataControlState::default();
        let old = state.shared_state.lock().unwrap().begin_local_selection();
        state.own_selection(old);
        let new = state.shared_state.lock().unwrap().begin_local_selection();

        state.install_selection_for_test(new);

        let shared = state.shared_state.lock().unwrap();
        assert!(!shared.is_local_selection(old));
        assert!(shared.is_local_selection(new));
        assert_eq!(shared.pending_selection, None);
    }

    #[test]
    fn test_failed_selection_is_not_local() {
        let state = DataControlState::default();
        let id = state.shared_state.lock().unwrap().begin_local_selection();

        state.fail_selection(id);

        assert!(!state.shared_state.lock().unwrap().is_local_selection(id));
    }

    #[test]
    fn test_device_finished_drops_pending_and_owned_selection() {
        let mut state = DataControlState::default();
        let owned = state.shared_state.lock().unwrap().begin_local_selection();
        state.own_selection(owned);
        let pending = state.shared_state.lock().unwrap().begin_local_selection();

        state.on_device_finished();

        let shared = state.shared_state.lock().unwrap();
        assert!(!shared.is_local_selection(owned));
        assert!(!shared.is_local_selection(pending));
    }

    #[test]
    fn test_on_device_finished() {
        let mut state = DataControlState::default();
        state
            .source_data
            .insert("text/plain".to_string(), b"hello".to_vec());

        state.on_device_finished();

        assert!(state.device.is_none());
        assert!(state.current_offer.is_none());
        assert!(state.current_source.is_none());
        assert!(state.source_data.is_empty());
    }

    #[test]
    fn test_on_offer_mime_type_without_pending() {
        let mut state = DataControlState::default();
        // Should not panic when there's no pending offer
        state.on_offer_mime_type("text/plain".to_string());
    }

    #[test]
    fn test_on_source_send_unknown_mime() {
        let state = DataControlState::default();
        // Should not panic for unknown MIME type
        let (read_fd, write_fd) = nix::unistd::pipe().unwrap();
        std::mem::forget(read_fd); // leak the read end for the test
        let owned_fd =
            unsafe { OwnedFd::from_raw_fd(std::os::unix::io::AsRawFd::as_raw_fd(&write_fd)) };
        std::mem::forget(write_fd);
        state.on_source_send("text/unknown", owned_fd);
    }

    #[test]
    fn test_on_source_send_writes_data() {
        let mut state = DataControlState::default();
        state
            .source_data
            .insert("text/plain".to_string(), b"hello world".to_vec());

        let (read_fd, write_fd) = nix::unistd::pipe().unwrap();
        let write_owned =
            unsafe { OwnedFd::from_raw_fd(std::os::unix::io::AsRawFd::as_raw_fd(&write_fd)) };
        std::mem::forget(write_fd);

        state.on_source_send("text/plain", write_owned);

        // Read from the pipe
        use std::io::Read;
        let mut file =
            unsafe { std::fs::File::from_raw_fd(std::os::unix::io::AsRawFd::as_raw_fd(&read_fd)) };
        std::mem::forget(read_fd);
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, b"hello world");
    }
}
