//! What a window's panes and panels hold to hear that their files changed,
//! whichever computer those are on.

use super::{
    Target,
    device::{DeviceWatch, DeviceWatches},
    paths::PathWatch,
};
use std::sync::Arc;

/// Watches some paths until its last clone is dropped.
#[derive(Clone, Debug)]
pub struct FileWatch {
    place: Place,
    receiver: async_channel::Receiver<()>,
}

#[derive(Clone, Debug)]
enum Place {
    Here(PathWatch),
    Device(DeviceWatch),
}

fn waker() -> (
    impl Fn() + Send + Sync + 'static,
    async_channel::Receiver<()>,
) {
    let (changed, receiver) = async_channel::bounded(1);
    let wake = move || {
        // A full channel already says that something changed.
        let _ = changed.try_send(());
    };
    (wake, receiver)
}

impl FileWatch {
    /// Watches this computer's files.
    pub fn here() -> Self {
        let (wake, receiver) = waker();
        Self {
            place: Place::Here(PathWatch::new(wake)),
            receiver,
        }
    }

    /// Watches the files of the device this window works with, over the one
    /// request it holds open there.
    pub fn on_device() -> Self {
        Self::through(DeviceWatches::of_this_window())
    }

    pub fn through(watches: &Arc<DeviceWatches>) -> Self {
        let (wake, receiver) = waker();
        Self {
            place: Place::Device(watches.watch(wake)),
            receiver,
        }
    }

    pub fn id(&self) -> uuid::Uuid {
        match &self.place {
            Place::Here(watch) => watch.id(),
            Place::Device(watch) => watch.id(),
        }
    }

    /// Moves on with every change, so a read knows whether one came during it.
    pub fn revision(&self) -> u64 {
        match &self.place {
            Place::Here(watch) => watch.revision(),
            Place::Device(watch) => watch.revision(),
        }
    }

    /// Why changes go unnoticed, if they do.
    pub fn error(&self) -> Option<String> {
        match &self.place {
            Place::Here(watch) => watch.error(),
            Place::Device(watch) => watch.error(),
        }
    }

    /// Whether changes would be noticed now. A device's link may be down.
    pub fn live(&self) -> bool {
        match &self.place {
            Place::Here(watch) => watch.error().is_none(),
            Place::Device(watch) => watch.live(),
        }
    }

    pub fn receiver(&self) -> async_channel::Receiver<()> {
        self.receiver.clone()
    }

    /// The files were read.
    pub fn arrived(&self) {
        match &self.place {
            Place::Here(_) => {}
            Place::Device(watch) => watch.arrived(),
        }
    }

    /// Counts as a change once the device answers again: a read that this led
    /// to found the link down.
    pub fn missed(&self) {
        match &self.place {
            // Its files are never out of reach.
            Place::Here(_) => {}
            Place::Device(watch) => watch.missed(),
        }
    }

    /// Watches `targets` in place of those before. Blocks until it does, so
    /// that a read that follows sees every change that isn't reported; a
    /// device that is slow to answer is waited for only briefly, and what it
    /// then says counts as a change.
    pub fn arm(&self, targets: Vec<Target>) {
        match &self.place {
            Place::Here(watch) => watch.arm(targets),
            Place::Device(watch) => watch.arm(targets),
        }
    }
}
