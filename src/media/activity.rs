//! What media organization is doing right now, for the UI and the API.
//!
//! The organizer handles one download at a time, so this holds at most one
//! entry: the step it is on (identifying, extracting, copying…) and how far
//! along that step is, when that can be measured. It lives in memory only;
//! the persisted `post_state` stays `processing` throughout, and a restart
//! simply starts the step list again.

use serde::Serialize;
use std::sync::{Arc, Mutex, MutexGuard};
use uuid::Uuid;

/// A step of organizing a download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    /// Working out what it is and where it goes (may look the title up).
    Identifying,
    /// Listing an archive and checking it is safe to extract.
    Checking,
    /// Extracting an archive with 7-Zip.
    Extracting,
    /// Reading a disc image: its format and titles, and whether it is
    /// copy-protected.
    ReadingDisc,
    /// Converting a title of a disc image to MKV with FFmpeg (a remux).
    Converting,
    /// Moving a file into place: a rename, unless it has to be copied.
    Moving,
    /// Copying a file to a library on another filesystem.
    Copying,
}

impl Step {
    pub fn label(self) -> &'static str {
        match self {
            Self::Identifying => "Identifying",
            Self::Checking => "Checking archive",
            Self::Extracting => "Extracting",
            Self::ReadingDisc => "Reading disc",
            Self::Converting => "Converting",
            Self::Moving => "Moving",
            Self::Copying => "Copying",
        }
    }
}

/// The step a download being organized is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, utoipa::ToSchema)]
pub struct ActivitySnapshot {
    pub step: Step,
    /// How far along the step is, 0–100, when it can be measured.
    pub percent: Option<u8>,
    /// Bytes copied so far, while copying.
    pub done_bytes: Option<u64>,
    /// Size of the file being copied.
    pub total_bytes: Option<u64>,
    /// For an archive or a disc image: which of its videos is being
    /// converted or placed (from 1)…
    pub item: Option<u32>,
    /// …out of how many.
    pub items: Option<u32>,
}

impl ActivitySnapshot {
    fn new(step: Step) -> Self {
        Self {
            step,
            percent: None,
            done_bytes: None,
            total_bytes: None,
            item: None,
            items: None,
        }
    }
}

/// Shared between the organizer, which updates it, and the services that
/// display it. Cheap to clone.
#[derive(Debug, Clone, Default)]
pub struct Activity {
    current: Arc<Mutex<Option<(Uuid, ActivitySnapshot)>>>,
}

impl Activity {
    /// What the download `id` is doing, if it is being organized.
    pub fn get(&self, id: Uuid) -> Option<ActivitySnapshot> {
        self.lock()
            .as_ref()
            .filter(|(current, _)| *current == id)
            .map(|(_, snapshot)| *snapshot)
    }

    fn lock(&self) -> MutexGuard<'_, Option<(Uuid, ActivitySnapshot)>> {
        // Only plain values are written under the lock.
        self.current.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Start reporting on `id`. The report ends when the guard is dropped.
    pub(crate) fn begin(&self, id: Uuid) -> ActivityGuard {
        *self.lock() = Some((id, ActivitySnapshot::new(Step::Identifying)));
        ActivityGuard {
            activity: self.clone(),
            id,
        }
    }

    fn update(&self, f: impl FnOnce(&mut ActivitySnapshot)) {
        if let Some((_, snapshot)) = self.lock().as_mut() {
            f(snapshot);
        }
    }

    /// Move on to `step`; the measured progress of the previous one is
    /// dropped, the video being placed is kept.
    pub(crate) fn step(&self, step: Step) {
        self.update(|s| {
            *s = ActivitySnapshot {
                item: s.item,
                items: s.items,
                ..ActivitySnapshot::new(step)
            }
        });
    }

    /// The step is `percent` done.
    pub(crate) fn percent(&self, percent: u8) {
        self.update(|s| s.percent = Some(percent.min(100)));
    }

    /// Placing video `item` (from 1) of `items` from an archive.
    pub(crate) fn item(&self, item: usize, items: usize) {
        let n = |v: usize| Some(u32::try_from(v).unwrap_or(u32::MAX));
        self.update(|s| {
            s.item = n(item);
            s.items = n(items);
        });
    }

    /// `done` bytes of a `total`-byte file are copied.
    pub(crate) fn copied(&self, done: u64, total: Option<u64>) {
        self.update(|s| {
            s.step = Step::Copying;
            s.done_bytes = Some(done);
            s.total_bytes = total;
            s.percent = total
                .filter(|&t| t > 0)
                .map(|t| (done.min(t).saturating_mul(100) / t) as u8);
        });
    }
}

/// Clears the report when organizing the download ends, however it ends.
pub(crate) struct ActivityGuard {
    activity: Activity,
    id: Uuid,
}

impl Drop for ActivityGuard {
    fn drop(&mut self) {
        let mut current = self.activity.lock();
        if current.as_ref().is_some_and(|(id, _)| *id == self.id) {
            *current = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_only_while_organizing() {
        let activity = Activity::default();
        let (id, other) = (Uuid::new_v4(), Uuid::new_v4());
        assert_eq!(activity.get(id), None);
        let guard = activity.begin(id);
        assert_eq!(activity.get(id).unwrap().step, Step::Identifying);
        assert_eq!(activity.get(other), None);
        drop(guard);
        assert_eq!(activity.get(id), None);
    }

    #[test]
    fn steps_keep_the_item_and_drop_the_progress() {
        let activity = Activity::default();
        let id = Uuid::new_v4();
        let _guard = activity.begin(id);
        activity.step(Step::Extracting);
        activity.percent(42);
        assert_eq!(activity.get(id).unwrap().percent, Some(42));
        activity.item(2, 5);
        activity.step(Step::Moving);
        let s = activity.get(id).unwrap();
        assert_eq!(
            (s.step, s.percent, s.item, s.items),
            (Step::Moving, None, Some(2), Some(5))
        );
    }

    #[test]
    fn copying_reports_bytes_and_percent() {
        let activity = Activity::default();
        let id = Uuid::new_v4();
        let _guard = activity.begin(id);
        activity.copied(250, Some(1000));
        let s = activity.get(id).unwrap();
        assert_eq!(s.step, Step::Copying);
        assert_eq!(
            (s.done_bytes, s.total_bytes, s.percent),
            (Some(250), Some(1000), Some(25))
        );
        activity.copied(10, None);
        assert_eq!(activity.get(id).unwrap().percent, None);
        activity.copied(5000, Some(1000));
        assert_eq!(activity.get(id).unwrap().percent, Some(100));
    }

    #[test]
    fn an_old_guard_does_not_clear_a_newer_report() {
        let activity = Activity::default();
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        let old = activity.begin(first);
        let _new = activity.begin(second);
        drop(old);
        assert!(activity.get(second).is_some());
    }
}
