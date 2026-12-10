//! Media organization: moves completed downloads into the media library.
//!
//! One task works through completed downloads whose post-processing is
//! `pending`, oldest first and one at a time, so moves never compete for the
//! disk. The engine wakes it when a transfer completes. For each download it:
//!
//! 1. claims it (`pending -> processing`, compare-and-swap);
//! 2. plans the destination with [`library::plan`], using the title and year
//!    from the confirmation step, or a metadata lookup for downloads
//!    submitted without one (an outage only means the parsed title is used);
//! 3. records the destination, then moves the file there without ever
//!    replacing an existing file;
//! 4. records the outcome: `completed` with the new path, `skipped` (no
//!    library for it), or `failed` with the reason. The file stays in the
//!    download folder unless the move succeeded.
//!
//! Archives (`.zip`, `.rar`, `.7z`, split volumes) of movies and series are
//! extracted with 7-Zip into a private folder next to them, and each video
//! inside is organized as above. The archive itself stays in the download
//! folder. A later volume of a split archive only wakes the download of the
//! first volume, which extracts the whole set once every part is there.
//!
//! Disc images (`.iso`) of movies and series are converted to MKV with
//! FFmpeg, copying the streams without re-encoding (a remux), into a private
//! folder next to them: the main title of a movie (or of an episode named
//! `S01E03`), and every episode-length title of a season disc, which go to
//! the fallback folder to be named by hand. The converted videos are then
//! organized like those of an archive. Copy-protected discs are refused.
//!
//! While it works, it reports its step (identifying, extracting, copying…)
//! and progress in [`Activity`], for the UI and the API.
//!
//! The transfer state is never changed. A restart during a move puts the
//! download back to `pending`; the recorded destination lets the next run
//! recognize a move that finished just before. A restart during extraction
//! redoes it; videos an earlier attempt already placed are recognized in the
//! library (same name and size) and not counted as collisions.

use super::ArtworkService;
use super::Lookup;
use super::activity::{Activity, Step};
use super::archive::{self, ArchiveError, Role, SevenZip};
use super::disc::{self, DiscError, Ffmpeg};
use super::library::{self, LibraryPaths, Metadata, Placement};
use super::parse;
use crate::domain::{Download, DownloadError, MediaType, PostState};
use crate::error::ErrorKind;
use crate::fsutil;
use crate::settings::{LibraryCell, ProcessingFlags};
use crate::store::{PostDetails, Store};
use chrono::Utc;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// How often the queue is checked without a wake-up.
const IDLE_POLL: Duration = Duration::from_secs(60);
/// Pause after a database error, so a failing database is not hammered.
const ERROR_PAUSE: Duration = Duration::from_secs(5);
/// How long organization waits for a metadata lookup.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(20);
/// How long shutdown waits for a move in progress.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(20);
/// Attempts at a free name in the fallback folder.
const MAX_NAME_RACES: usize = 5;
/// Free space left over after extracting an archive.
const EXTRACT_SPACE_MARGIN: u64 = 256 * 1024 * 1024;
/// Deepest folder searched for videos in an extracted archive.
const MAX_EXTRACT_DEPTH: usize = 8;
/// Largest Blu-ray playlist file read.
const MAX_PLAYLIST_BYTES: u64 = 1024 * 1024;
/// Most organized names listed in an event message.
const MAX_LISTED: usize = 30;

#[derive(Clone)]
pub struct Organizer {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    library: LibraryCell,
    artwork: ArtworkService,
    tools: MediaTools,
    /// Deleting archives, converting disc images.
    flags: ProcessingFlags,
    wake: Arc<Notify>,
    shutdown: CancellationToken,
    /// The step the download being organized is on, for display.
    activity: Activity,
}

/// The programs that unpack downloads. Without one, what it handles stays
/// in the download folder.
#[derive(Debug, Clone, Default)]
pub struct MediaTools {
    /// Extracts archives.
    pub sevenzip: Option<SevenZip>,
    /// Converts disc images.
    pub ffmpeg: Option<Ffmpeg>,
}

/// Where a title converted from a disc image goes.
struct DiscTarget {
    dest: PathBuf,
    /// What it was identified as, in the library; `None` in the fallback
    /// folder.
    label: Option<String>,
}

/// What videos were taken out of: an archive or a disc image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Container {
    Archive,
    Disc,
}

impl Container {
    fn noun(self) -> &'static str {
        match self {
            Self::Archive => "the archive",
            Self::Disc => "the disc image",
        }
    }
}

/// What became of a download.
#[derive(Debug)]
enum Outcome {
    Organized {
        path: PathBuf,
        label: String,
    },
    /// Not identified; moved to the fallback folder.
    Fallback {
        path: PathBuf,
        reason: String,
    },
    /// An archive was extracted, or a disc image converted, and its videos
    /// organized.
    Extracted {
        from: Container,
        /// What each video was organized as.
        organized: Vec<String>,
        /// Where they are now, in the library.
        placed: Vec<PathBuf>,
        /// Videos moved to the fallback folder.
        fallback: Vec<PathBuf>,
        /// The archive's files (all volumes), or the disc image, to delete
        /// once this is recorded; empty when they are kept.
        delete: Vec<PathBuf>,
    },
    Skipped {
        note: Option<String>,
    },
    Failed {
        kind: ErrorKind,
        message: String,
    },
    /// Shutdown stopped it; it stays `processing` and is redone on restart.
    Interrupted,
}

impl Outcome {
    fn failed(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self::Failed {
            kind,
            message: message.into(),
        }
    }

    fn transition(self) -> (PostState, PostDetails) {
        let note = |kind, message: String| {
            Some(DownloadError {
                kind,
                message: capitalize(&message),
            })
        };
        match self {
            Self::Organized { path, label } => (
                PostState::Completed,
                PostDetails {
                    message: Some(format!("organized as {label}: {}", path.display())),
                    file_path: Some(path.to_string_lossy().into_owned()),
                    error: None,
                },
            ),
            Self::Fallback { path, reason } => (
                PostState::Completed,
                PostDetails {
                    message: Some(format!(
                        "not identified ({reason}); moved to {}",
                        path.display()
                    )),
                    error: note(
                        ErrorKind::MediaIdentification,
                        format!("not identified ({reason}); moved to the fallback folder"),
                    ),
                    file_path: Some(path.to_string_lossy().into_owned()),
                },
            ),
            Self::Extracted {
                from,
                organized,
                placed,
                fallback,
                delete,
            } => {
                let fallback_count = fallback.len();
                let videos = count(organized.len() + fallback_count, "video");
                let mut message = match from {
                    Container::Archive => format!("extracted {videos} from the archive"),
                    Container::Disc => {
                        format!("converted {videos} from the disc image to MKV (lossless remux)")
                    }
                };
                if !organized.is_empty() {
                    message.push_str(&format!("; organized as {}", list(&organized)));
                }
                if fallback_count > 0 {
                    message.push_str(&format!(
                        "; {} not identified, moved to the fallback folder",
                        count(fallback_count, "video")
                    ));
                }
                // Once the archive is deleted, the download's file is where
                // its videos went; otherwise it is still the archive.
                let file_path = if delete.is_empty() {
                    None
                } else {
                    message.push_str(&match from {
                        Container::Archive => {
                            format!("; deleting the archive ({})", count(delete.len(), "file"))
                        }
                        Container::Disc => "; deleting the disc image".into(),
                    });
                    location(if placed.is_empty() {
                        &fallback
                    } else {
                        &placed
                    })
                    .map(|p| p.to_string_lossy().into_owned())
                };
                (
                    PostState::Completed,
                    PostDetails {
                        message: Some(message),
                        error: (fallback_count > 0)
                            .then(|| {
                                note(
                                    ErrorKind::MediaIdentification,
                                    format!(
                                        "{} from {} not identified; moved to the fallback folder",
                                        count(fallback_count, "video"),
                                        from.noun()
                                    ),
                                )
                            })
                            .flatten(),
                        file_path,
                    },
                )
            }
            Self::Skipped { note: reason } => (
                PostState::Skipped,
                PostDetails {
                    message: Some(match &reason {
                        Some(r) => format!("not organized: {r}"),
                        None => "not organized: no library for this type".into(),
                    }),
                    error: reason.and_then(|r| note(ErrorKind::MediaIdentification, r)),
                    file_path: None,
                },
            ),
            Self::Failed { kind, message } => (
                PostState::Failed,
                PostDetails {
                    error: note(kind, message),
                    ..Default::default()
                },
            ),
            Self::Interrupted => unreachable!("an interrupted download is not recorded"),
        }
    }
}

/// `1 video`, `3 videos`.
fn count(n: usize, what: &str) -> String {
    if n == 1 {
        format!("1 {what}")
    } else {
        format!("{n} {what}s")
    }
}

/// `a, b, c`, shortened when long.
fn list(items: &[String]) -> String {
    let mut out = items[..items.len().min(MAX_LISTED)].join(", ");
    if items.len() > MAX_LISTED {
        out.push_str(&format!(" and {} more", items.len() - MAX_LISTED));
    }
    out
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

impl Organizer {
    /// `wake` is notified when there may be work: [`Engine::completions`].
    /// Without 7-Zip in `tools`, archives are not extracted, and without
    /// FFmpeg disc images are not converted; `flags` say whether to convert
    /// them, and whether to delete what was extracted or converted.
    ///
    /// [`Engine::completions`]: crate::engine::Engine::completions
    pub fn new(
        store: Store,
        library: LibraryCell,
        artwork: ArtworkService,
        tools: MediaTools,
        flags: ProcessingFlags,
        wake: Arc<Notify>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                library,
                artwork,
                tools,
                flags,
                wake,
                shutdown: CancellationToken::new(),
                activity: Activity::default(),
            }),
        }
    }

    /// What the download being organized is doing, for the UI and API.
    pub fn activity(&self) -> Activity {
        self.inner.activity.clone()
    }

    pub fn start(&self) -> JoinHandle<()> {
        tokio::spawn(run(self.inner.clone()))
    }

    /// Stop after the download being organized, waiting a while for it. A
    /// move still running then is finished or redone after the restart.
    pub async fn shutdown(&self, handle: JoinHandle<()>) {
        self.inner.shutdown.cancel();
        match tokio::time::timeout(SHUTDOWN_GRACE, handle).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::error!(error = %e, "media organizer terminated abnormally"),
            Err(_) => {
                tracing::warn!("media organization did not stop in time; it resumes on restart")
            }
        }
    }

    /// Organize the oldest pending download. Returns `false` when none is
    /// pending.
    #[cfg(test)]
    async fn organize_next(&self) -> bool {
        match self.inner.store.next_post_pending().await.unwrap() {
            Some(id) => {
                self.inner.organize(id).await.unwrap();
                true
            }
            None => false,
        }
    }
}

async fn run(inner: Arc<Inner>) {
    tracing::info!("media organizer started");
    loop {
        if inner.shutdown.is_cancelled() {
            break;
        }
        let pause = match inner.store.next_post_pending().await {
            Ok(Some(id)) => match inner.organize(id).await {
                Ok(()) => continue,
                Err(()) => ERROR_PAUSE,
            },
            Ok(None) => IDLE_POLL,
            Err(e) => {
                tracing::error!(error = %e, "failed to read the organization queue");
                ERROR_PAUSE
            }
        };
        tokio::select! {
            () = inner.shutdown.cancelled() => break,
            () = inner.wake.notified() => {}
            () = tokio::time::sleep(pause) => {}
        }
    }
}

impl Inner {
    /// `Err` means the database failed; the caller pauses before retrying.
    async fn organize(&self, id: Uuid) -> Result<(), ()> {
        let download = match self
            .store
            .transition_post(
                id,
                PostState::Pending,
                PostState::Processing,
                None,
                Utc::now(),
            )
            .await
        {
            Ok(d) => d,
            // Deleted or changed in the meantime: nothing to do.
            Err(e) if matches!(e.kind, ErrorKind::Conflict | ErrorKind::NotFound) => return Ok(()),
            Err(e) => {
                tracing::error!(%id, error = %e, "could not start organizing");
                return Err(());
            }
        };
        let outcome = {
            let _report = self.activity.begin(id);
            self.place(&download).await
        };
        match &outcome {
            Outcome::Interrupted => {
                tracing::info!(%id, "organizing interrupted by shutdown; it is redone on restart");
                return Ok(());
            }
            Outcome::Extracted {
                from,
                organized,
                fallback,
                ..
            } => {
                let what = match from {
                    Container::Archive => "archive extracted and organized",
                    Container::Disc => "disc image converted and organized",
                };
                tracing::info!(%id, organized = organized.len(), fallback = fallback.len(), "{what}");
            }
            Outcome::Organized { path, label } => {
                tracing::info!(%id, %label, path = %path.display(), "download organized");
            }
            Outcome::Fallback { path, reason } => {
                tracing::info!(%id, %reason, path = %path.display(), "download not identified; moved to the fallback folder");
            }
            Outcome::Skipped { note } => tracing::info!(%id, ?note, "download not organized"),
            Outcome::Failed { message, .. } => {
                tracing::warn!(%id, error = %message, "organizing failed");
            }
        }
        let delete = match &outcome {
            Outcome::Extracted { delete, .. } => delete.clone(),
            _ => Vec::new(),
        };
        let (to, details) = outcome.transition();
        if let Err(e) = self
            .store
            .transition_post_with(id, PostState::Processing, to, details, Utc::now())
            .await
        {
            // Restart recovery puts it back to `pending`; the recorded
            // destination shows whether the move happened.
            tracing::error!(%id, error = %e, "failed to record the organization result");
            return Err(());
        }
        // Only after the result is recorded: a restart before this keeps the
        // archive, never loses track of it.
        if !delete.is_empty() {
            delete_archive(id, delete).await;
        }
        Ok(())
    }

    async fn place(&self, d: &Download) -> Outcome {
        let Some(source) = d.file_path.as_deref().map(PathBuf::from) else {
            return Outcome::failed(
                ErrorKind::Filesystem,
                "the downloaded file's location is unknown",
            );
        };
        if let Some(target) = d.post_target.as_deref().map(PathBuf::from) {
            let (src, dst, total) = (source.clone(), target.clone(), d.total_bytes);
            if blocking(move || Ok(moved_before_restart(&src, &dst, total)))
                .await
                .unwrap_or(false)
            {
                return Outcome::Organized {
                    path: target,
                    label: "the move that finished before a restart".into(),
                };
            }
        }
        let src = source.clone();
        match blocking(move || fs_kind(&src)).await {
            Ok(Some(kind)) if kind.is_file() => {}
            Ok(_) => {
                return Outcome::failed(
                    ErrorKind::Filesystem,
                    format!(
                        "the downloaded file is missing or not a regular file: {}",
                        source.display()
                    ),
                );
            }
            Err(e) => {
                return Outcome::failed(
                    ErrorKind::Filesystem,
                    format!("cannot read the downloaded file: {e}"),
                );
            }
        }
        let paths = self.library.get();
        if !paths.any_library() {
            return Outcome::Skipped {
                note: Some(
                    "no media library folders are set (DIREKT_MOVIES_DIR, DIREKT_TV_DIR)".into(),
                ),
            };
        }
        let Some(file_name) = source.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            return Outcome::failed(ErrorKind::Filesystem, "the downloaded file has no name");
        };
        let typed_without_library = matches!(
            d.media_type,
            Some(MediaType::Game | MediaType::Music | MediaType::Software)
        );
        if !typed_without_library && let Some(role) = archive::role(&file_name) {
            return self
                .place_archive(d, source, &file_name, role, &paths)
                .await;
        }
        if disc::is_disc_image(&file_name) {
            if typed_without_library {
                return Outcome::Skipped { note: None };
            }
            return self.place_disc(d, source, &file_name, &paths).await;
        }
        let metadata = self.metadata(d, d.media_type, &file_name).await;
        match library::plan(&file_name, d.media_type, metadata.as_ref(), &paths) {
            Placement::Library {
                root,
                folders,
                file_name,
                label,
            } => {
                self.move_to_library(d.id, source, root, folders, file_name, label)
                    .await
            }
            Placement::Unidentified { reason } => {
                self.move_to_fallback(d.id, source, &paths, &file_name, reason)
                    .await
            }
            Placement::Skip { note } => Outcome::Skipped { note },
        }
    }

    /// The title and year to name the file by: from the confirmation step,
    /// or looked up now for downloads submitted without it.
    async fn metadata(
        &self,
        d: &Download,
        media_type: Option<MediaType>,
        file_name: &str,
    ) -> Option<Metadata> {
        if let (Some(title), Some(MediaType::Movie | MediaType::Tv)) = (&d.title, d.media_type) {
            return Some(Metadata {
                title: title.clone(),
                year: d.year,
            });
        }
        let guess = library::lookup_guess(file_name, media_type)?;
        // A title found for another type (e.g. Steam, for a game) says
        // nothing here; only movies and series are looked up.
        match tokio::time::timeout(LOOKUP_TIMEOUT, self.artwork.find(&guess)).await {
            Ok(Lookup::Found(found)) => Some(Metadata {
                title: found.title,
                year: found.year,
            }),
            Ok(Lookup::Unavailable(reason)) => {
                tracing::warn!(id = %d.id, %reason, "metadata lookup failed; using the file name");
                None
            }
            Ok(Lookup::NotFound | Lookup::NeedsKey) => None,
            Err(_) => {
                tracing::warn!(id = %d.id, "metadata lookup timed out; using the file name");
                None
            }
        }
    }

    /// Extract the archive `source` and organize the videos in it.
    async fn place_archive(
        &self,
        d: &Download,
        source: PathBuf,
        file_name: &str,
        role: Role,
        paths: &LibraryPaths,
    ) -> Outcome {
        if let Role::Volume { first } = role {
            self.wake_first_volume(d.id, &source.with_file_name(&first))
                .await;
            return Outcome::Skipped {
                note: Some(format!(
                    "part of the archive {first}, which is extracted with that download"
                )),
            };
        }
        // Downloads submitted without a type: what the archive's name says.
        let media_type = d
            .media_type
            .unwrap_or_else(|| parse::detect(file_name).media_type);
        let missing_library = match media_type {
            MediaType::Movie if paths.movies.is_none() => Some("no movie library folder is set"),
            MediaType::Tv if paths.tv.is_none() => Some("no TV library folder is set"),
            MediaType::Movie | MediaType::Tv | MediaType::Unsorted => None,
            // A game or program is used as it is: never unpacked into a library.
            _ => return Outcome::Skipped { note: None },
        };
        if let Some(note) = missing_library {
            return Outcome::Skipped {
                note: Some(note.into()),
            };
        }
        let Some(sevenzip) = &self.tools.sevenzip else {
            return Outcome::Skipped {
                note: Some(
                    "archives are not extracted because 7-Zip (the 7z command) is not \
                     installed, so it stays in the download folder"
                        .into(),
                ),
            };
        };
        self.activity.step(Step::Checking);
        let entries = match sevenzip.list(&source, &self.shutdown).await {
            Ok(entries) => entries,
            Err(e) => return archive_failed(e),
        };
        let has_video = entries.iter().any(|e| {
            !e.is_dir
                && library::is_video(e.path.rsplit(['/', '\\']).next().unwrap_or_default())
                && !archive::is_sample(&e.path)
        });
        if !has_video {
            return Outcome::Skipped {
                note: Some(
                    "the archive holds no videos, so it stays in the download folder".into(),
                ),
            };
        }
        let Some(folder) = source.parent().map(Path::to_path_buf) else {
            return Outcome::failed(ErrorKind::Filesystem, "the archive has no folder");
        };
        let needed: u64 = entries.iter().map(|e| e.size).sum();
        let space_folder = folder.clone();
        match blocking(move || fsutil::available_space(&space_folder)).await {
            Ok(free) if free < needed.saturating_add(EXTRACT_SPACE_MARGIN) => {
                return Outcome::failed(
                    ErrorKind::InsufficientDiskSpace,
                    format!(
                        "extracting the archive needs {} but only {} is free in {}",
                        gib(needed),
                        gib(free),
                        folder.display()
                    ),
                );
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(id = %d.id, error = %e, "could not check free space"),
        }
        // Next to the archive, so moving out of it into a library on the same
        // filesystem is a rename.
        let staging = folder.join(format!(".direkt-extract-{}", d.id));
        let fresh = staging.clone();
        if let Err(e) = blocking(move || fresh_dir(&fresh)).await {
            return Outcome::failed(
                ErrorKind::Filesystem,
                format!(
                    "could not create the extraction folder {}: {e}",
                    staging.display()
                ),
            );
        }
        tracing::info!(id = %d.id, entries = entries.len(), bytes = needed, "extracting archive");
        self.activity.step(Step::Extracting);
        let extracted = sevenzip
            .extract(&source, &staging, &self.shutdown, |p| {
                self.activity.percent(p)
            })
            .await;
        let mut outcome = match extracted {
            Ok(()) => {
                self.organize_extracted(d, &source, &staging, Some(media_type), paths)
                    .await
            }
            Err(e) => archive_failed(e),
        };
        // An interrupted extraction is cleared by the next attempt; killing
        // 7-Zip may not have finished yet.
        if !matches!(outcome, Outcome::Interrupted) {
            let leftover = staging.clone();
            if let Err(e) = blocking(move || remove_dir(&leftover)).await {
                tracing::warn!(
                    id = %d.id,
                    path = %staging.display(),
                    error = %e,
                    "could not remove the extraction folder"
                );
            }
        }
        if let Outcome::Extracted { delete, .. } = &mut outcome
            && self.flags.delete_archives.get()
        {
            let archive = source.clone();
            match blocking(move || archive_volumes(&archive)).await {
                Ok(files) => *delete = files,
                Err(e) => tracing::warn!(
                    id = %d.id,
                    error = %e,
                    "could not list the archive's parts; it is kept"
                ),
            }
        }
        outcome
    }

    /// Convert the disc image `source` to MKV and place the result: the main
    /// title of a movie, or of a disc named after one episode, where its
    /// name says; every episode-length title of a season disc, into the
    /// fallback folder. Every title is checked before anything is written,
    /// and written once, straight into its destination folder.
    async fn place_disc(
        &self,
        d: &Download,
        source: PathBuf,
        file_name: &str,
        paths: &LibraryPaths,
    ) -> Outcome {
        let skip = |note: &str| Outcome::Skipped {
            note: Some(note.to_owned()),
        };
        if !self.flags.convert_iso.get() {
            return skip(
                "converting disc images is turned off (Settings, Media library), so it stays \
                 in the download folder",
            );
        }
        // Downloads submitted without a type: what the image's name says.
        let media_type = d
            .media_type
            .unwrap_or_else(|| parse::detect(file_name).media_type);
        match media_type {
            MediaType::Movie if paths.movies.is_none() => {
                return skip("no movie library folder is set");
            }
            MediaType::Tv if paths.tv.is_none() => return skip("no TV library folder is set"),
            MediaType::Movie | MediaType::Tv => {}
            MediaType::Unsorted => {
                return skip(
                    "the disc image was not recognized as a movie or a series, so it is not \
                     converted and stays in the download folder",
                );
            }
            // A game or program disc is used as it is.
            _ => return Outcome::Skipped { note: None },
        }
        // A movie, or one episode (`Show.S01E03.iso`): the main title, named
        // like the image so that it is placed by its name. Any other show
        // disc holds several episodes, whose numbers Direkt can't tell.
        let one_title = media_type == MediaType::Movie
            || parse::guess_as(file_name, MediaType::Tv)
                .is_some_and(|g| g.episode.is_some() && g.last_episode.is_none());
        let unsorted = paths.unsorted.clone();
        if !one_title && unsorted.is_none() {
            return skip(
                "the episodes of a season disc are converted into the fallback folder, to be \
                 named by hand; set one with DIREKT_UNSORTED_DIR to convert this disc",
            );
        }
        let Some(ffmpeg) = &self.tools.ffmpeg else {
            return skip(
                "disc images are not converted because FFmpeg is not installed, so it stays in \
                 the download folder",
            );
        };
        // A conversion that finished just before a restart: its destination
        // was recorded when nothing was there yet, and only the finished
        // file is renamed to it.
        if one_title && let Some(target) = d.post_target.as_deref().map(PathBuf::from) {
            let check = target.clone();
            if blocking(move || Ok(fs::symlink_metadata(&check)?.is_file()))
                .await
                .unwrap_or(false)
            {
                let in_fallback = unsorted.as_ref().is_some_and(|u| target.starts_with(u));
                return self.disc_converted(
                    source,
                    if in_fallback {
                        Vec::new()
                    } else {
                        vec!["the conversion that finished before a restart".into()]
                    },
                    vec![target],
                    in_fallback,
                );
            }
        }

        self.activity.step(Step::ReadingDisc);
        let found = match ffmpeg.read(&source, &self.shutdown).await {
            Ok(found) => found,
            Err(e) => return disc_failed(e),
        };
        let titles: Vec<disc::Title> = if one_title {
            disc::main_title(&found.titles)
                .into_iter()
                .cloned()
                .collect()
        } else {
            disc::episode_titles(&found.titles)
                .into_iter()
                .cloned()
                .collect()
        };
        let Some(first) = titles.first() else {
            return disc_failed(DiscError::NoTitles);
        };
        if found.format == disc::Format::Dvd
            && let Err(e) = ffmpeg
                .check_dvd_title(&source, first.number, &self.shutdown)
                .await
        {
            return disc_failed(e);
        }
        // A Blu-ray's playlists: its audio tracks and their languages, and
        // the size of its clips.
        let (playlists, clip_bytes) = match found.format {
            disc::Format::BluRay => self.bluray_playlists(d.id, &source, &titles).await,
            disc::Format::Dvd => (vec![None; titles.len()], None),
        };
        // Every title is checked before anything is written: a track that
        // can't be kept stops the conversion now.
        let mut prepared = Vec::with_capacity(titles.len());
        for (title, playlist) in titles.iter().zip(&playlists) {
            match ffmpeg
                .prepare(
                    &source,
                    found.format,
                    title,
                    playlist.as_ref(),
                    &self.shutdown,
                )
                .await
            {
                Ok(p) => {
                    if !p.plan.dropped.is_empty() {
                        tracing::warn!(
                            id = %d.id,
                            title = title.number,
                            dropped = ?p.plan.dropped,
                            "subtitles Matroska can't hold are left out"
                        );
                    }
                    prepared.push(p);
                }
                Err(e) => return disc_failed(e),
            }
        }

        // Where each title goes, decided before converting.
        let stem = disc_stem(file_name);
        let (dir, targets) = if one_title {
            match self
                .disc_target(d, media_type, &format!("{stem}.mkv"), paths)
                .await
            {
                Ok((dir, target)) => (dir, vec![target]),
                Err(outcome) => return outcome,
            }
        } else {
            let dir = unsorted.expect("checked above");
            let mut targets = Vec::new();
            for title in &titles {
                let raw = format!("{stem} - {}.mkv", title.name(found.format));
                let Some(name) = fsutil::sanitize_filename(&raw) else {
                    return Outcome::failed(
                        ErrorKind::Filesystem,
                        "the disc image's name is unusable",
                    );
                };
                targets.push(DiscTarget {
                    dest: dir.join(name),
                    label: None,
                });
            }
            (dir, targets)
        };
        // The titles are at most as large as their clips, or the image.
        let (image, space_dir) = (source.clone(), dir.clone());
        match blocking(move || {
            let needed = match clip_bytes {
                Some(bytes) => bytes,
                None => fs::metadata(&image)?.len(),
            };
            Ok((needed, fsutil::available_space(&space_dir)?))
        })
        .await
        {
            Ok((needed, free)) if free < needed.saturating_add(EXTRACT_SPACE_MARGIN) => {
                return Outcome::failed(
                    ErrorKind::InsufficientDiskSpace,
                    format!(
                        "converting the disc image needs up to {} but only {} is free in {}",
                        gib(needed),
                        gib(free),
                        dir.display()
                    ),
                );
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(id = %d.id, error = %e, "could not check free space"),
        }
        if one_title && let Err(e) = self.record_target(d.id, &targets[0].dest).await {
            return move_failed(&e);
        }

        tracing::info!(
            id = %d.id,
            format = found.format.name(),
            titles = titles.len(),
            "converting disc image to MKV"
        );
        let (mut organized, mut placed) = (Vec::new(), Vec::new());
        let total = prepared.len();
        for (index, (job, target)) in prepared.iter().zip(targets).enumerate() {
            self.activity.item(index + 1, total);
            self.activity.step(Step::Converting);
            let partial = match fsutil::partial_path(&target.dest) {
                Ok(partial) => partial,
                Err(e) => return Outcome::failed(ErrorKind::Filesystem, e.to_string()),
            };
            // Left by an interrupted attempt.
            let leftover = partial.clone();
            if let Err(e) = blocking(move || remove_if_present(&leftover)).await {
                return Outcome::failed(
                    ErrorKind::Filesystem,
                    format!("could not remove {}: {e}", partial.display()),
                );
            }
            let converted = ffmpeg
                .remux(job, &partial, &self.shutdown, |p| self.activity.percent(p))
                .await;
            if let Err(e) = converted {
                let leftover = partial.clone();
                let _ = blocking(move || remove_if_present(&leftover)).await;
                return disc_failed(e);
            }
            self.activity.step(Step::Moving);
            let (image, from, dest) = (source.clone(), partial.clone(), target.dest.clone());
            let season = !one_title;
            let result = blocking(move || {
                // Readable like the download, whatever FFmpeg's umask gave.
                fs::set_permissions(&from, fs::metadata(&image)?.permissions())?;
                put_converted(&from, &dest, season)
            })
            .await;
            match result {
                Ok(dest) => {
                    if let Some(label) = target.label {
                        organized.push(label);
                    }
                    placed.push(dest);
                }
                Err(e) => {
                    let _ = blocking(move || remove_if_present(&partial)).await;
                    let done = match placed.len() {
                        0 => String::new(),
                        n => format!(
                            " ({} placed; Organize again converts the rest)",
                            count(n, "title")
                        ),
                    };
                    return Outcome::failed(
                        ErrorKind::Filesystem,
                        if e.kind() == io::ErrorKind::AlreadyExists {
                            format!(
                                "{} already exists; Direkt never replaces files{done}",
                                target.dest.display()
                            )
                        } else {
                            format!("{}{done}", move_error(&e))
                        },
                    );
                }
            }
        }
        let in_fallback = organized.is_empty();
        self.disc_converted(source, organized, placed, in_fallback)
    }

    /// The outcome of a converted disc image whose titles are at `placed`:
    /// in the library (`organized` says as what), or in the fallback
    /// folder. The image is deleted afterwards when that is set.
    fn disc_converted(
        &self,
        image: PathBuf,
        organized: Vec<String>,
        placed: Vec<PathBuf>,
        in_fallback: bool,
    ) -> Outcome {
        let (placed, fallback) = if in_fallback {
            (Vec::new(), placed)
        } else {
            (placed, Vec::new())
        };
        Outcome::Extracted {
            from: Container::Disc,
            organized,
            placed,
            fallback,
            delete: if self.flags.delete_converted_iso.get() {
                vec![image]
            } else {
                Vec::new()
            },
        }
    }

    /// Where the main title converted from a disc image goes: its folder
    /// (created as needed) and file, which must be free. `Err` is the
    /// outcome when it can't be placed.
    async fn disc_target(
        &self,
        d: &Download,
        media_type: MediaType,
        name: &str,
        paths: &LibraryPaths,
    ) -> Result<(PathBuf, DiscTarget), Outcome> {
        self.activity.step(Step::Identifying);
        let metadata = self.metadata(d, Some(media_type), name).await;
        match library::plan(name, Some(media_type), metadata.as_ref(), paths) {
            Placement::Library {
                root,
                folders,
                file_name,
                label,
            } => {
                let dir = library_dir(root, folders)
                    .await
                    .map_err(|message| Outcome::failed(ErrorKind::Filesystem, message))?;
                let dest = dir.join(&file_name);
                let check = dest.clone();
                if blocking(move || Ok(fs::symlink_metadata(&check).is_ok()))
                    .await
                    .unwrap_or(true)
                {
                    return Err(Outcome::failed(
                        ErrorKind::Filesystem,
                        format!(
                            "{} already exists in the library; Direkt never replaces files, so \
                             the disc image was not converted",
                            dest.display()
                        ),
                    ));
                }
                Ok((
                    dir,
                    DiscTarget {
                        dest,
                        label: Some(label),
                    },
                ))
            }
            Placement::Unidentified { reason } => {
                let Some(dir) = paths.unsorted.clone() else {
                    return Err(Outcome::failed(
                        ErrorKind::MediaIdentification,
                        format!(
                            "not identified ({reason}); set a fallback folder with \
                             DIREKT_UNSORTED_DIR, or convert it yourself"
                        ),
                    ));
                };
                let (folder, raw) = (dir.clone(), name.to_owned());
                let dest = blocking(move || {
                    if !fs::metadata(&folder)?.is_dir() {
                        return Err(io::Error::from(io::ErrorKind::NotFound));
                    }
                    let name = fsutil::sanitize_filename(&raw).ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidInput, "the name is unusable")
                    })?;
                    fsutil::unique_destination(&folder, &name)
                })
                .await
                .map_err(|e| {
                    Outcome::failed(
                        ErrorKind::Filesystem,
                        format!(
                            "not identified ({reason}), and the fallback folder {} cannot be \
                             used: {e}",
                            dir.display()
                        ),
                    )
                })?;
                Ok((dir, DiscTarget { dest, label: None }))
            }
            Placement::Skip { note } => Err(Outcome::Skipped { note }),
        }
    }

    /// Record where a download's file goes before it is written there.
    async fn record_target(&self, id: Uuid, dest: &Path) -> io::Result<()> {
        match self
            .store
            .set_post_target(id, &dest.to_string_lossy(), Utc::now())
            .await
        {
            Ok(true) => Ok(()),
            Ok(false) => Err(io::Error::other("the download changed while organizing")),
            Err(e) => {
                tracing::error!(%id, error = %e, "could not record the organization target");
                Err(io::Error::other("the database is unavailable"))
            }
        }
    }

    /// The playlists of the Blu-ray `image` that play `titles`, read with
    /// 7-Zip, and the size of the clips they play. Without 7-Zip, or when
    /// the image can't be read that way, none: the conversion goes on
    /// without the disc's list of tracks (each track found is still kept
    /// and checked) and without languages.
    async fn bluray_playlists(
        &self,
        id: Uuid,
        image: &Path,
        titles: &[disc::Title],
    ) -> (Vec<Option<disc::Playlist>>, Option<u64>) {
        let none = || (vec![None; titles.len()], None);
        let Some(sevenzip) = &self.tools.sevenzip else {
            tracing::warn!(%id, "7-Zip is not installed; the Blu-ray's track languages are not read");
            return none();
        };
        let entries = match sevenzip.list(image, &self.shutdown).await {
            Ok(entries) => entries,
            Err(e) => {
                tracing::warn!(%id, error = %e, "could not list the Blu-ray image; its track languages are not read");
                return none();
            }
        };
        let path_of = |number: u32| {
            let wanted = disc::playlist_path(number);
            entries
                .iter()
                .find(|e| !e.is_dir && e.path.replace('\\', "/").eq_ignore_ascii_case(&wanted))
                .map(|e| e.path.clone())
        };
        let paths: Vec<Option<String>> = titles.iter().map(|t| path_of(t.number)).collect();
        let wanted: Vec<String> = paths.iter().flatten().cloned().collect();
        if wanted.is_empty() {
            return none();
        }
        let Some(folder) = image.parent() else {
            return none();
        };
        let staging = folder.join(format!(".direkt-convert-{id}"));
        let fresh = staging.clone();
        if let Err(e) = blocking(move || fresh_dir(&fresh)).await {
            tracing::warn!(%id, error = %e, "could not create a folder for the Blu-ray's playlists");
            return none();
        }
        let extracted = sevenzip
            .extract_paths(image, &staging, &wanted, &self.shutdown)
            .await;
        let root = staging.clone();
        let playlists = blocking(move || {
            let read = paths
                .iter()
                .map(|path| {
                    let file = root.join(path.as_deref()?);
                    // Only a small regular file: never through a link.
                    let meta = fs::symlink_metadata(&file).ok()?;
                    if !meta.is_file() || meta.len() > MAX_PLAYLIST_BYTES {
                        return None;
                    }
                    disc::parse_mpls(&fs::read(&file).ok()?)
                })
                .collect::<Vec<_>>();
            remove_dir(&root)?;
            Ok(read)
        })
        .await;
        let playlists = match (extracted, playlists) {
            (Ok(()), Ok(playlists)) => playlists,
            (Err(e), _) => {
                tracing::warn!(%id, error = %e, "could not read the Blu-ray's playlists");
                return none();
            }
            (_, Err(e)) => {
                tracing::warn!(%id, error = %e, "could not read the Blu-ray's playlists");
                return none();
            }
        };
        let sizes = entries.iter().map(|e| (e.path.as_str(), e.size));
        let clip_bytes = playlists.iter().try_fold(0u64, |sum, p| {
            sum.checked_add(disc::clip_bytes(p.as_ref()?, sizes.clone())?)
        });
        (playlists, clip_bytes)
    }

    /// Organize the videos extracted into `staging` from `archive`, one by
    /// one.
    async fn organize_extracted(
        &self,
        d: &Download,
        archive: &Path,
        staging: &Path,
        media_type: Option<MediaType>,
        paths: &LibraryPaths,
    ) -> Outcome {
        let from = Container::Archive;
        let (root, like) = (staging.to_path_buf(), archive.to_path_buf());
        let videos = match blocking(move || find_videos(&root, &like)).await {
            Ok(videos) => videos,
            Err(e) => {
                return Outcome::failed(
                    ErrorKind::Filesystem,
                    format!("could not read the extracted files: {e}"),
                );
            }
        };
        if videos.is_empty() {
            return Outcome::Skipped {
                note: Some(format!(
                    "{} holds no videos, so it stays in the download folder",
                    from.noun()
                )),
            };
        }
        let total = videos.len();
        // Episodes in a season pack may be named `S01E03.mkv`: their show is
        // then the one the archive is named after.
        let show = archive
            .file_name()
            .and_then(|n| parse::guess_as(&n.to_string_lossy(), MediaType::Tv))
            .map(|g| g.title)
            .filter(|_| media_type == Some(MediaType::Tv));
        let (mut organized, mut placed, mut fallback) = (Vec::new(), Vec::new(), Vec::new());
        let mut failures: Vec<(ErrorKind, String)> = Vec::new();
        let mut skipped = None;
        // Lookups by the name they were made for: episodes of one show share
        // a title, so one lookup serves them all.
        let mut lookups: Vec<(String, Option<Metadata>)> = Vec::new();
        for (index, video) in videos.into_iter().enumerate() {
            if self.shutdown.is_cancelled() {
                return Outcome::Interrupted;
            }
            self.activity.item(index + 1, total);
            self.activity.step(Step::Identifying);
            let name = video
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let key = library::lookup_guess(&name, media_type).map(|g| g.title.to_lowercase());
            let metadata = match lookups.iter().find(|(k, _)| Some(k) == key.as_ref()) {
                Some((_, found)) => found.clone(),
                None => {
                    let found = self.metadata(d, media_type, &name).await;
                    if let Some(key) = key {
                        lookups.push((key, found.clone()));
                    }
                    found
                }
            };
            let mut placement = library::plan(&name, media_type, metadata.as_ref(), paths);
            if let (Placement::Unidentified { .. }, Some(show)) = (&placement, &show) {
                let named = format!("{show}.{name}");
                let retry = library::plan(&named, media_type, metadata.as_ref(), paths);
                if matches!(retry, Placement::Library { .. }) {
                    placement = retry;
                }
            }
            match placement {
                Placement::Library {
                    root,
                    folders,
                    file_name,
                    label,
                } => {
                    let dir = match library_dir(root, folders).await {
                        Ok(dir) => dir,
                        Err(message) => {
                            failures.push((ErrorKind::Filesystem, message));
                            continue;
                        }
                    };
                    let dest = dir.join(&file_name);
                    let (from, to) = (video.clone(), dest.clone());
                    let activity = self.activity.clone();
                    match blocking(move || move_extracted(&activity, &from, &to)).await {
                        Ok(()) => {
                            organized.push(label);
                            placed.push(dest);
                        }
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => failures.push((
                            ErrorKind::Filesystem,
                            format!(
                                "{} already exists in the library; Direkt never replaces files",
                                dest.display()
                            ),
                        )),
                        Err(e) => failures.push((ErrorKind::Filesystem, move_error(&e))),
                    }
                }
                Placement::Unidentified { reason } => {
                    let Some(dir) = paths.unsorted.clone() else {
                        failures.push((
                            ErrorKind::MediaIdentification,
                            format!(
                                "{name} was not identified ({reason}); set a fallback folder \
                                 with DIREKT_UNSORTED_DIR, or extract it yourself"
                            ),
                        ));
                        continue;
                    };
                    let from = video.clone();
                    let activity = self.activity.clone();
                    match blocking(move || move_to_unsorted(&activity, &from, &dir)).await {
                        Ok(path) => fallback.push(path),
                        Err(e) => failures.push((
                            ErrorKind::Filesystem,
                            format!(
                                "{name} was not identified ({reason}), and could not be moved to \
                                 the fallback folder: {e}"
                            ),
                        )),
                    }
                }
                Placement::Skip { note } => skipped = note.or(skipped),
            }
        }
        if let Some((kind, first)) = failures.first().cloned() {
            let done = organized.len() + fallback.len();
            let more = match failures.len() {
                1 => String::new(),
                n => format!(" (and {} more)", n - 1),
            };
            let message = if done == 0 {
                format!(
                    "none of the {} from {} could be organized: {first}{more}",
                    count(total, "video"),
                    from.noun()
                )
            } else {
                format!(
                    "{} of {total} videos from {} could not be organized: {first}{more}. \
                     The others are in the library; Organize again retries the rest",
                    failures.len(),
                    from.noun()
                )
            };
            return Outcome::failed(kind, message);
        }
        if organized.is_empty() && fallback.is_empty() {
            return Outcome::Skipped { note: skipped };
        }
        Outcome::Extracted {
            from,
            organized,
            placed,
            fallback,
            delete: Vec::new(),
        }
    }

    /// A later volume of a split archive finished: if the first volume's
    /// download waits for the others, queue it again so it extracts.
    async fn wake_first_volume(&self, id: Uuid, first: &Path) {
        let waiting = match self.store.skipped_with_file(&first.to_string_lossy()).await {
            Ok(Some(waiting)) if waiting != id => waiting,
            Ok(_) => return,
            Err(e) => {
                tracing::warn!(%id, error = %e, "could not look up the archive's first part");
                return;
            }
        };
        match self
            .store
            .transition_post(
                waiting,
                PostState::Skipped,
                PostState::Pending,
                None,
                Utc::now(),
            )
            .await
        {
            Ok(_) => {
                tracing::info!(%id, first = %waiting, "archive part done; extracting the archive again")
            }
            Err(e) => tracing::warn!(%id, error = %e, "could not queue the archive's first part"),
        }
    }

    async fn move_to_library(
        &self,
        id: Uuid,
        source: PathBuf,
        root: PathBuf,
        folders: Vec<String>,
        file_name: String,
        label: String,
    ) -> Outcome {
        let dir = match library_dir(root, folders).await {
            Ok(dir) => dir,
            Err(message) => return Outcome::failed(ErrorKind::Filesystem, message),
        };
        let dest = dir.join(&file_name);
        match self.move_to(id, source.clone(), dest.clone()).await {
            Ok(()) => Outcome::Organized { path: dest, label },
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Outcome::failed(
                ErrorKind::Filesystem,
                format!(
                    "{} already exists in the library; Direkt never replaces files, so this \
                     download stays in {}",
                    dest.display(),
                    source.display()
                ),
            ),
            Err(e) => move_failed(&e),
        }
    }

    async fn move_to_fallback(
        &self,
        id: Uuid,
        source: PathBuf,
        paths: &LibraryPaths,
        file_name: &str,
        reason: String,
    ) -> Outcome {
        let Some(dir) = paths.unsorted.clone() else {
            return Outcome::failed(
                ErrorKind::MediaIdentification,
                format!(
                    "not identified ({reason}). Move the file yourself, or set a fallback \
                     folder with DIREKT_UNSORTED_DIR"
                ),
            );
        };
        for _ in 0..MAX_NAME_RACES {
            let (folder, name) = (dir.clone(), file_name.to_owned());
            let dest = match blocking(move || {
                if !std::fs::metadata(&folder)?.is_dir() {
                    return Err(io::Error::from(io::ErrorKind::NotFound));
                }
                fsutil::unique_destination(&folder, &name)
            })
            .await
            {
                Ok(dest) => dest,
                Err(e) => {
                    return Outcome::failed(
                        ErrorKind::Filesystem,
                        format!(
                            "not identified ({reason}), and the fallback folder {} cannot be \
                             used: {e}",
                            dir.display()
                        ),
                    );
                }
            };
            match self.move_to(id, source.clone(), dest.clone()).await {
                Ok(()) => return Outcome::Fallback { path: dest, reason },
                // Someone took the name in the meantime; pick another.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return move_failed(&e),
            }
        }
        Outcome::failed(
            ErrorKind::Filesystem,
            "could not find a free file name in the fallback folder",
        )
    }

    /// Record `dest`, then move the file there without replacing anything.
    async fn move_to(&self, id: Uuid, source: PathBuf, dest: PathBuf) -> io::Result<()> {
        match self
            .store
            .set_post_target(id, &dest.to_string_lossy(), Utc::now())
            .await
        {
            Ok(true) => {}
            Ok(false) => return Err(io::Error::other("the download changed while organizing")),
            Err(e) => {
                tracing::error!(%id, error = %e, "could not record the organization target");
                return Err(io::Error::other("the database is unavailable"));
            }
        }
        let activity = self.activity.clone();
        blocking(move || move_reporting(&activity, &source, &dest)).await
    }
}

/// The library folder for `folders` inside `root`, created as needed. The
/// root itself must exist.
async fn library_dir(root: PathBuf, folders: Vec<String>) -> Result<PathBuf, String> {
    let which = if folders.len() > 1 { "TV" } else { "movie" };
    let root_check = root.clone();
    match blocking(move || Ok(std::fs::metadata(&root_check)?.is_dir())).await {
        Ok(true) => {}
        _ => {
            return Err(format!(
                "the {which} library folder {} is missing; check the path (and the volume \
                 mounts, in Docker)",
                root.display()
            ));
        }
    }
    blocking(move || {
        let parts: Vec<&str> = folders.iter().map(String::as_str).collect();
        fsutil::create_dirs_in(&root, &parts)
    })
    .await
    .map_err(|e| format!("could not create the library folder: {e}"))
}

fn move_failed(e: &io::Error) -> Outcome {
    Outcome::failed(ErrorKind::Filesystem, move_error(e))
}

fn move_error(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotFound => {
            "the downloaded file disappeared before it could be moved".into()
        }
        io::ErrorKind::PermissionDenied => format!(
            "Direkt is not allowed to write to the library folder ({e}); check its owner and \
             permissions"
        ),
        _ => format!("could not move the file: {e}"),
    }
}

fn archive_failed(e: ArchiveError) -> Outcome {
    let kind = match &e {
        ArchiveError::Cancelled => return Outcome::Interrupted,
        ArchiveError::MissingVolume => {
            return Outcome::Skipped {
                note: Some(
                    "waiting for the other parts of the archive; it is extracted when they \
                     have downloaded"
                        .into(),
                ),
            };
        }
        ArchiveError::Io(_) => ErrorKind::Filesystem,
        _ => ErrorKind::MediaIdentification,
    };
    let advice = match &e {
        ArchiveError::Encrypted => "; Direkt does not extract password-protected archives",
        ArchiveError::Unsafe(_) | ArchiveError::TooManyEntries => "; it was not extracted",
        _ => "",
    };
    Outcome::failed(kind, format!("{e}{advice}"))
}

fn disc_failed(e: DiscError) -> Outcome {
    match &e {
        DiscError::Cancelled => Outcome::Interrupted,
        DiscError::NotVideo(_) | DiscError::NoTitles => Outcome::Skipped {
            note: Some(format!(
                "{e}, so the disc image is not converted and stays in the download folder"
            )),
        },
        DiscError::Tracks(_) => Outcome::failed(
            ErrorKind::MediaIdentification,
            format!(
                "{e}; the disc image was not converted, so that no track is lost, and stays in \
                 the download folder"
            ),
        ),
        DiscError::Encrypted(_) => Outcome::failed(
            ErrorKind::MediaIdentification,
            format!(
                "{e}; Direkt does not decrypt discs, so the disc image stays in the download \
                 folder"
            ),
        ),
        DiscError::Io(_) => Outcome::failed(ErrorKind::Filesystem, e.to_string()),
        DiscError::Unreadable(_) | DiscError::Failed(_) => {
            Outcome::failed(ErrorKind::MediaIdentification, e.to_string())
        }
    }
}

/// Give the converted title `partial` its name `dest`, without replacing
/// anything. For a season disc (`season`), whose titles go to the fallback
/// folder: the same title an earlier attempt placed (same name and size;
/// conversions are reproducible) is recognized, and another file of that
/// name gets ` (1)`… Returns where it is.
fn put_converted(partial: &Path, dest: &Path, season: bool) -> io::Result<PathBuf> {
    if !season {
        return fsutil::rename_into_place(partial, dest).map(|()| dest.to_path_buf());
    }
    if same_size(partial, dest) {
        fs::remove_file(partial)?;
        return Ok(dest.to_path_buf());
    }
    let (Some(dir), Some(name)) = (dest.parent(), dest.file_name()) else {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    };
    let name = name.to_string_lossy();
    for _ in 0..MAX_NAME_RACES {
        let free = fsutil::unique_destination(dir, &name)?;
        match fsutil::rename_into_place(partial, &free) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            result => return result.map(|()| free),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no free file name",
    ))
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The name of a disc image without `.iso`, shortened so that the names of
/// its converted titles stay within file name limits.
fn disc_stem(file_name: &str) -> &str {
    const MAX_STEM_BYTES: usize = 180;
    let stem = file_name
        .rsplit_once('.')
        .map_or(file_name, |(stem, _)| stem);
    let mut end = stem.len().min(MAX_STEM_BYTES);
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    &stem[..end]
}

/// `1.4 GiB`.
fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

/// Make `dir` an empty private folder, removing what an interrupted attempt
/// left there.
fn fresh_dir(dir: &Path) -> io::Result<()> {
    remove_dir(dir)?;
    fs::create_dir(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Remove `dir` and its contents, never following a symlink.
fn remove_dir(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(dir),
        Ok(_) => fs::remove_file(dir),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// The videos in an extracted archive, by path, without samples. Only
/// regular files count: links are never followed. Each gets the permissions
/// of `archive` (which the download created), so a media server can read
/// it whatever modes the archive stored.
fn find_videos(root: &Path, archive: &Path) -> io::Result<Vec<PathBuf>> {
    let permissions = fs::metadata(archive)?.permissions();
    let mut videos = Vec::new();
    let mut dirs = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = dirs.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() && depth < MAX_EXTRACT_DEPTH {
                dirs.push((path, depth + 1));
            } else if kind.is_file() {
                let relative = path.strip_prefix(root).unwrap_or(&path).to_string_lossy();
                let name = entry.file_name();
                if library::is_video(&name.to_string_lossy()) && !archive::is_sample(&relative) {
                    fs::set_permissions(&path, permissions.clone())?;
                    videos.push(path);
                }
            }
        }
    }
    videos.sort();
    Ok(videos)
}

/// [`fsutil::move_no_clobber`], reporting the step, and a copy's progress.
fn move_reporting(activity: &Activity, src: &Path, dst: &Path) -> io::Result<()> {
    activity.step(Step::Moving);
    let total = fs::metadata(src).ok().map(|m| m.len());
    fsutil::move_no_clobber_reporting(src, dst, &mut |done| activity.copied(done, total))
}

/// Move an extracted video to `dest`, never replacing a file. A file of the
/// same size already at `dest` is this one, placed by an attempt that was
/// interrupted.
fn move_extracted(activity: &Activity, video: &Path, dest: &Path) -> io::Result<()> {
    match move_reporting(activity, video, dest) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && same_size(video, dest) => Ok(()),
        result => result,
    }
}

/// Move an extracted video into the fallback folder under its own (safe)
/// name, adding ` (1)`… when the name is taken by another file.
fn move_to_unsorted(activity: &Activity, video: &Path, dir: &Path) -> io::Result<PathBuf> {
    if !fs::metadata(dir)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} is not a folder", dir.display()),
        ));
    }
    let raw = video
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = fsutil::sanitize_filename(&raw)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the name is unusable"))?;
    let placed = dir.join(&name);
    if same_size(video, &placed) {
        return Ok(placed);
    }
    for _ in 0..MAX_NAME_RACES {
        let dest = fsutil::unique_destination(dir, &name)?;
        match move_reporting(activity, video, &dest) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            result => return result.map(|()| dest),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no free file name",
    ))
}

/// The files of the archive whose first volume is `first`: it and its other
/// volumes, regular files in the same folder.
fn archive_volumes(first: &Path) -> io::Result<Vec<PathBuf>> {
    let (Some(dir), Some(name)) = (first.parent(), first.file_name()) else {
        return Ok(Vec::new());
    };
    let name = name.to_string_lossy();
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && archive::in_set(&entry.file_name().to_string_lossy(), &name)
        {
            files.push(entry.path());
        }
    }
    files.sort();
    Ok(files)
}

/// Delete an extracted archive's files. They are in the download folder,
/// next to each other; anything else is refused by `remove_file_in`.
async fn delete_archive(id: Uuid, files: Vec<PathBuf>) {
    let Some(dir) = files
        .first()
        .and_then(|f| f.parent())
        .map(Path::to_path_buf)
    else {
        return;
    };
    let total = files.len();
    let result = blocking(move || {
        let mut failed = Vec::new();
        for file in &files {
            if let Err(e) = fsutil::remove_file_in(&dir, file) {
                failed.push(format!("{}: {e}", file.display()));
            }
        }
        Ok(failed)
    })
    .await;
    match result {
        Ok(failed) if failed.is_empty() => {
            tracing::info!(%id, files = total, "extracted archive deleted");
        }
        Ok(failed) => {
            tracing::warn!(%id, failed = ?failed, "could not delete all of the extracted archive");
        }
        Err(e) => tracing::warn!(%id, error = %e, "could not delete the extracted archive"),
    }
}

/// Where a download's videos went: the file, if one, else the folder that
/// holds them all (a season folder, for a season pack).
fn location(paths: &[PathBuf]) -> Option<PathBuf> {
    let (first, rest) = paths.split_first()?;
    if rest.is_empty() {
        return Some(first.clone());
    }
    let mut common = first.parent()?;
    for path in rest {
        while !path.starts_with(common) {
            common = common.parent()?;
        }
    }
    Some(common.to_path_buf())
}

/// Whether `other` is a regular file as large as `file`.
fn same_size(file: &Path, other: &Path) -> bool {
    match (fs::metadata(file), fs::symlink_metadata(other)) {
        (Ok(a), Ok(b)) => b.file_type().is_file() && a.len() == b.len(),
        _ => false,
    }
}

/// True if an earlier run moved the file to `target` but stopped before
/// recording it: the source is gone and the target is a whole regular file.
fn moved_before_restart(source: &Path, target: &Path, total_bytes: Option<i64>) -> bool {
    if !matches!(std::fs::symlink_metadata(source), Err(e) if e.kind() == io::ErrorKind::NotFound) {
        return false;
    }
    match std::fs::symlink_metadata(target) {
        Ok(meta) => {
            meta.file_type().is_file()
                && total_bytes.is_none_or(|total| i64::try_from(meta.len()) == Ok(total))
        }
        Err(_) => false,
    }
}

fn fs_kind(path: &Path) -> io::Result<Option<std::fs::FileType>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta.file_type())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Run blocking filesystem work off the async threads.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| io::Error::other("internal task failed"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::TransferState;
    use crate::settings::{FlagCell, SecretCell};
    use crate::store::{NewDownload, TransitionDetails};
    use std::fs;

    struct Setup {
        store: Store,
        organizer: Organizer,
        library: LibraryCell,
        root: tempfile::TempDir,
        /// TMDB lookups: unset by default.
        tmdb_key: SecretCell,
        /// Delete archives after extraction: off by default.
        delete_archives: FlagCell,
        /// Delete disc images after conversion: off by default. Converting
        /// them is on.
        flags: ProcessingFlags,
    }

    /// A stand-in for 7-Zip. An "archive" is a list of the paths it holds;
    /// extracting writes `video` to each. One starting with `MISSING` lacks
    /// a volume.
    const FAKE_7Z: &str = r#"#!/bin/sh
cmd=$1; shift
out=; archive=
while [ $# -gt 0 ]; do
  case "$1" in -o*) out="${1#-o}" ;; --) archive="$2"; break ;; esac
  shift
done
if [ "$(head -c 7 "$archive")" = MISSING ]; then
  echo "ERROR: Missing volume : next" >&2; exit 2
fi
if [ "$cmd" = l ]; then
  while IFS= read -r p; do printf 'Path = %s\nFolder = -\nSize = 5\n\n' "$p"; done < "$archive"
else
  while IFS= read -r p; do mkdir -p "$out/$(dirname "$p")"; printf video > "$out/$p"; done < "$archive"
fi
"#;

    /// Stand-ins for FFprobe and FFmpeg. A "disc image" is a description:
    /// `format=bluray` or `format=dvd`, `title <number> <seconds>` lines,
    /// `stream <kind> <codec> <pid> <sample_fmt> <bits> <flag>` lines (`-`
    /// for none; default: H.264 video and AC-3 audio; the flag `late`: only
    /// the deep probe identifies it), and optionally `encrypted=aacs` or
    /// `encrypted=css`, `fail` (the conversion fails) or `drop-audio` (the
    /// converted file lacks its audio). A converted title holds
    /// `converted title <n>` and the `stream <kind> <codec>` lines it was
    /// written with.
    const FAKE_FFPROBE: &str = r#"#!/bin/sh
title=; input=; deep=; streams=; matroska=
while [ $# -gt 0 ]; do
  case "$1" in
    -title) title=$2; shift ;;
    -i) input=$2; shift ;;
    4G) deep=1 ;;
    matroska) matroska=1 ;;
    stream=*) streams=1 ;;
  esac
  shift
done
case "$input" in bluray:*) disc=${input#bluray:}; kind=bluray ;; *) disc=$input; kind=dvd ;; esac
json() {
  i=0; printf '{"streams":['
  while read -r _ type codec pid fmt bits flag; do
    [ $i -gt 0 ] && printf ','
    ch=0; [ "$type" = audio ] && ch=2
    if [ "$flag" = late ] && [ -z "$deep" ]; then codec=none; ch=0; fi
    printf '{"index":%d,"codec_type":"%s","codec_name":"%s","channels":%d' $i "$type" "$codec" $ch
    [ -n "$pid" ] && [ "$pid" != - ] && printf ',"id":"%s"' "$pid"
    [ -n "$fmt" ] && [ "$fmt" != - ] && printf ',"sample_fmt":"%s"' "$fmt"
    [ -n "$bits" ] && [ "$bits" != - ] && printf ',"bits_per_raw_sample":"%s"' "$bits"
    printf '}'
    i=$((i+1))
  done
  printf ']}\n'
}
if [ -n "$matroska" ]; then grep '^stream ' "$input" | json; exit 0; fi
if [ -n "$streams" ]; then
  { grep '^stream ' "$disc" || printf 'stream video h264 0x1011\nstream audio ac3 0x1100\n'; } | json
  exit 0
fi
format=$(sed -n 's/^format=//p' "$disc")
if [ "$kind" = bluray ]; then
  if grep -q '^encrypted=aacs' "$disc"; then
    echo "[bluray @ 0x1] Media stream encrypted with AACS, install and configure libaacs" >&2; exit 1
  fi
  if [ "$format" != bluray ]; then echo "[bluray @ 0x1] bd_open() failed" >&2; exit 1; fi
  grep '^title ' "$disc" | while read -r _ n t; do
    printf '[bluray @ 0x1] playlist %05d.mpls (%d:%02d:%02d)\n' "$n" $((t/3600)) $((t/60%60)) $((t%60)) >&2
  done
  echo 6000.000000; exit 0
fi
if [ "$format" != dvd ]; then echo "[dvdvideo @ 0x1] Unable to open the VMG (VIDEO_TS.IFO)" >&2; exit 1; fi
t=$(sed -n "s/^title $title //p" "$disc")
if [ -z "$t" ]; then echo "[dvdvideo @ 0x1] Title $title not found" >&2; exit 1; fi
echo "$t.000000"
"#;
    const FAKE_FFMPEG: &str = r#"#!/bin/sh
title=; input=; out=; null=; encoders=
while [ $# -gt 0 ]; do
  case "$1" in
    -title|-playlist) title=$2; shift ;;
    -i) input=$2; shift ;;
    -c:a:*) encoders="$encoders $2"; shift ;;
    null) null=1 ;;
  esac
  out=$1; shift
done
disc=${input#bluray:}
if [ -n "$null" ]; then
  if grep -q '^encrypted=css' "$disc"; then
    i=0; while [ $i -lt 30 ]; do echo "[mpeg2video @ 0x1] ac-tex damaged at $i 8" >&2; i=$((i+1)); done
  fi
  exit 0
fi
if grep -q '^fail' "$disc"; then echo "[matroska @ 0x1] Error writing trailer" >&2; exit 1; fi
if [ -e "$out" ]; then echo "File '$out' already exists. Exiting." >&2; exit 1; fi
t=$(sed -n "s/^title $title //p" "$disc")
{
  printf 'converted title %s\n' "$title"
  { grep '^stream ' "$disc" || printf 'stream video h264 0x1011\nstream audio ac3 0x1100\n'; } |
  while read -r _ type codec _rest; do
    case "$type:$codec" in
      audio:pcm_bluray|audio:pcm_dvd) set -- $encoders; codec=$1; shift; encoders="$*" ;;
      subtitle:hdmv_text_subtitle) continue ;;
    esac
    if [ "$type" = audio ] && grep -q '^drop-audio' "$disc"; then continue; fi
    printf 'stream %s %s\n' "$type" "$codec"
  done
} > "$out"
echo "out_time_us=$((t*500000))"; echo "out_time_us=$((t*1000000))"; echo progress=end
"#;

    /// An executable script `name` in `bin`.
    fn script(bin: &Path, name: &str, text: &str) -> PathBuf {
        let program = bin.join(name);
        fs::write(&program, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        }
        program
    }

    impl Setup {
        /// With the stand-in 7-Zip.
        async fn new() -> Self {
            Self::with_sevenzip(|bin| Some(SevenZip::at(script(bin, "7z", FAKE_7Z)))).await
        }

        async fn with_sevenzip(sevenzip: impl FnOnce(&Path) -> Option<SevenZip>) -> Self {
            let root = tempfile::tempdir().unwrap();
            for dir in ["dl", "movies", "tv", "unsorted", "bin"] {
                fs::create_dir(root.path().join(dir)).unwrap();
            }
            let bin = root.path().join("bin");
            let sevenzip = sevenzip(&bin);
            let ffmpeg = Some(Ffmpeg::at(
                script(&bin, "ffmpeg", FAKE_FFMPEG),
                script(&bin, "ffprobe", FAKE_FFPROBE),
            ));
            let flags = ProcessingFlags::default();
            flags.convert_iso.set(true);
            let delete_archives = flags.delete_archives.clone();
            let library = LibraryCell::new(LibraryPaths {
                movies: Some(root.path().join("movies")),
                tv: Some(root.path().join("tv")),
                unsorted: Some(root.path().join("unsorted")),
            });
            let store = Store::open_in_memory().await.unwrap();
            let (metadata, _) = crate::media::artwork_tests::mock_server().await;
            let tmdb_key = SecretCell::default();
            let artwork = crate::media::artwork_tests::service(
                &metadata,
                root.path().join("artwork"),
                tmdb_key.clone(),
            );
            let organizer = Organizer::new(
                store.clone(),
                library.clone(),
                artwork,
                MediaTools { sevenzip, ffmpeg },
                flags.clone(),
                Arc::new(Notify::new()),
            );
            Self {
                store,
                organizer,
                library,
                root,
                tmdb_key,
                delete_archives,
                flags,
            }
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.root.path().join(rel)
        }

        /// A completed download of `name` (in the download folder).
        async fn completed(
            &self,
            name: &str,
            media_type: Option<MediaType>,
            title: Option<(&str, u16)>,
        ) -> Uuid {
            self.completed_with(name, b"video", media_type, title).await
        }

        /// A completed download of a (stand-in) archive holding `paths`.
        async fn archive(
            &self,
            name: &str,
            paths: &[&str],
            media_type: Option<MediaType>,
            title: Option<(&str, u16)>,
        ) -> Uuid {
            let listing = paths.join("\n") + "\n";
            self.completed_with(name, listing.as_bytes(), media_type, title)
                .await
        }

        async fn completed_with(
            &self,
            name: &str,
            contents: &[u8],
            media_type: Option<MediaType>,
            title: Option<(&str, u16)>,
        ) -> Uuid {
            let path = self.path("dl").join(name);
            fs::write(&path, contents).unwrap();
            let now = Utc::now();
            self.store
                .insert_download(
                    NewDownload {
                        url: "https://example.com/x".into(),
                        display_url: "https://example.com/x".into(),
                        provider: "http".into(),
                        media_type,
                        title: title.map(|(t, _)| t.to_owned()),
                        year: title.map(|(_, y)| y),
                        ..Default::default()
                    },
                    now,
                )
                .await
                .unwrap();
            let d = self.store.claim_next(now).await.unwrap().unwrap();
            self.store
                .set_file_path(d.id, &path.to_string_lossy(), now)
                .await
                .unwrap();
            self.store
                .transition(
                    d.id,
                    TransferState::Downloading,
                    TransferState::Completed,
                    TransitionDetails::default(),
                    now,
                )
                .await
                .unwrap();
            d.id
        }

        /// A completed download of a (stand-in) disc image described by
        /// `spec`.
        async fn disc(
            &self,
            name: &str,
            spec: &str,
            media_type: Option<MediaType>,
            title: Option<(&str, u16)>,
        ) -> Uuid {
            self.completed_with(name, spec.as_bytes(), media_type, title)
                .await
        }

        async fn organize(&self, id: Uuid) -> Download {
            assert!(self.organizer.organize_next().await);
            self.store.get_download(id).await.unwrap().unwrap()
        }
    }

    #[tokio::test]
    async fn movies_and_episodes_land_in_their_libraries() {
        let s = Setup::new().await;
        let movie = s
            .completed(
                "Blade.Runner.2049.2017.1080p.BluRay.x264.mkv",
                Some(MediaType::Movie),
                Some(("Blade Runner 2049", 2017)),
            )
            .await;
        let episode = s
            .completed(
                "The.Office.US.S03E10.720p.HDTV.mkv",
                Some(MediaType::Tv),
                None,
            )
            .await;

        let d = s.organize(movie).await;
        let expected = s.path("movies/Blade Runner 2049 (2017)/Blade Runner 2049 (2017).mkv");
        assert_eq!(d.post_state, PostState::Completed);
        assert_eq!(d.state, TransferState::Completed);
        assert_eq!(d.post_error, None);
        assert_eq!(d.file_path.as_deref(), Some(&*expected.to_string_lossy()));
        assert_eq!(d.post_target, None);
        assert_eq!(fs::read(&expected).unwrap(), b"video");
        assert!(
            !s.path("dl/Blade.Runner.2049.2017.1080p.BluRay.x264.mkv")
                .exists()
        );

        let d = s.organize(episode).await;
        let expected = s.path("tv/The Office US/Season 03/The Office US - S03E10.mkv");
        assert_eq!(d.post_state, PostState::Completed);
        assert!(expected.is_file());
        let events = s.store.list_events(episode).await.unwrap();
        let last = events.last().unwrap();
        assert_eq!(last.kind, "post_completed");
        assert!(
            last.message.contains("The Office US - S03E10"),
            "{}",
            last.message
        );

        assert!(!s.organizer.organize_next().await, "nothing left");
    }

    #[tokio::test]
    async fn existing_library_files_are_never_replaced() {
        let s = Setup::new().await;
        let dir = s.path("movies/Some Movie (2019)");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Some Movie (2019).mkv"), b"original").unwrap();
        let id = s
            .completed("Some.Movie.2019.mkv", Some(MediaType::Movie), None)
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Failed);
        assert_eq!(d.state, TransferState::Completed, "the transfer stays done");
        let error = d.post_error.unwrap();
        assert_eq!(error.kind, ErrorKind::Filesystem);
        assert!(
            error.message.contains("already exists"),
            "{}",
            error.message
        );
        assert_eq!(
            fs::read(dir.join("Some Movie (2019).mkv")).unwrap(),
            b"original"
        );
        assert!(
            s.path("dl/Some.Movie.2019.mkv").is_file(),
            "the download is kept"
        );
        assert_eq!(
            d.file_path.as_deref(),
            Some(&*s.path("dl/Some.Movie.2019.mkv").to_string_lossy())
        );
    }

    #[tokio::test]
    async fn unidentified_videos_go_to_the_fallback_folder() {
        let s = Setup::new().await;
        fs::write(s.path("unsorted/holiday.mp4"), b"other").unwrap();
        let id = s.completed("holiday.mp4", None, None).await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Completed);
        let fallback = s.path("unsorted/holiday (1).mp4");
        assert_eq!(d.file_path.as_deref(), Some(&*fallback.to_string_lossy()));
        assert_eq!(fs::read(&fallback).unwrap(), b"video");
        assert_eq!(fs::read(s.path("unsorted/holiday.mp4")).unwrap(), b"other");
        let note = d.post_error.unwrap();
        assert_eq!(note.kind, ErrorKind::MediaIdentification);
        assert!(note.message.contains("fallback folder"), "{}", note.message);

        // Without a fallback folder, the file stays and the download says why.
        s.library.set(LibraryPaths {
            unsorted: None,
            ..s.library.get()
        });
        let id = s
            .completed("Show.S01E01.mkv", Some(MediaType::Movie), None)
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Failed);
        let error = d.post_error.unwrap();
        assert_eq!(error.kind, ErrorKind::MediaIdentification);
        assert!(error.message.contains("TV episode"), "{}", error.message);
        assert!(s.path("dl/Show.S01E01.mkv").is_file());
    }

    #[tokio::test]
    async fn other_types_and_archives_are_skipped() {
        let s = Setup::new().await;
        let game = s
            .completed("Hades.II-TENOKE.zip", Some(MediaType::Game), None)
            .await;
        let d = s.organize(game).await;
        assert_eq!(d.post_state, PostState::Skipped);
        assert_eq!(d.post_error, None, "no note for types without a library");

        // Single-file compression is not extracted (disc images are
        // converted: see the disc tests).
        let archive = s
            .completed("Some.Movie.2019.tar.gz", Some(MediaType::Movie), None)
            .await;
        let d = s.organize(archive).await;
        assert_eq!(d.post_state, PostState::Skipped);
        assert!(d.post_error.unwrap().message.contains("rchive"));
        assert!(s.path("dl/Some.Movie.2019.tar.gz").is_file());

        s.library.set(LibraryPaths::default());
        let id = s
            .completed("Some.Movie.2019.mkv", Some(MediaType::Movie), None)
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Skipped);
        assert!(d.post_error.unwrap().message.contains("DIREKT_MOVIES_DIR"));
    }

    #[tokio::test]
    async fn missing_files_and_folders_fail_clearly() {
        let s = Setup::new().await;
        let id = s
            .completed("Some.Movie.2019.mkv", Some(MediaType::Movie), None)
            .await;
        fs::remove_file(s.path("dl/Some.Movie.2019.mkv")).unwrap();
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Failed);
        assert!(d.post_error.unwrap().message.contains("missing"));

        fs::remove_dir(s.path("tv")).unwrap();
        let id = s
            .completed("Show.S01E01.mkv", Some(MediaType::Tv), None)
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Failed);
        let message = d.post_error.unwrap().message;
        assert!(message.contains("TV library folder"), "{message}");
        assert!(!s.path("tv").exists(), "the library root is never created");
    }

    #[tokio::test]
    async fn a_move_finished_before_a_restart_is_recognized() {
        let s = Setup::new().await;
        let id = s
            .completed("Some.Movie.2019.mkv", Some(MediaType::Movie), None)
            .await;
        // The previous run recorded the target, moved the file, and stopped.
        let target = s.path("movies/Some Movie (2019)/Some Movie (2019).mkv");
        let now = Utc::now();
        s.store
            .transition_post(id, PostState::Pending, PostState::Processing, None, now)
            .await
            .unwrap();
        s.store
            .set_post_target(id, &target.to_string_lossy(), now)
            .await
            .unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::rename(s.path("dl/Some.Movie.2019.mkv"), &target).unwrap();
        let report = s.store.recover_interrupted(now).await.unwrap();
        assert_eq!(report.requeued_post_processing, 1);

        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Completed, "{:?}", d.post_error);
        assert_eq!(d.file_path.as_deref(), Some(&*target.to_string_lossy()));
    }

    #[tokio::test]
    async fn downloads_without_a_title_are_looked_up() {
        let s = Setup::new().await;
        s.tmdb_key.set(Some(crate::config::Secret::new(
            "0123456789abcdef0123456789abcdef",
        )));
        // The mock TMDB knows "Cyberpunk: Edgerunners" (2022).
        let id = s
            .completed("Cyberpunk.Edgerunners.S01E02.1080p.mkv", None, None)
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Completed, "{:?}", d.post_error);
        assert!(
            s.path("tv/Cyberpunk - Edgerunners (2022)/Season 01/Cyberpunk - Edgerunners (2022) - S01E02.mkv")
                .is_file()
        );
    }

    #[tokio::test]
    async fn retried_after_failure() {
        let s = Setup::new().await;
        s.library.set(LibraryPaths::default());
        let id = s
            .completed("Some.Movie.2019.mkv", Some(MediaType::Movie), None)
            .await;
        assert_eq!(s.organize(id).await.post_state, PostState::Skipped);
        s.store
            .transition_post(id, PostState::Skipped, PostState::Pending, None, Utc::now())
            .await
            .unwrap();
        s.library.set(LibraryPaths {
            movies: Some(s.path("movies")),
            ..Default::default()
        });
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Completed);
        assert_eq!(d.post_error, None, "the old note is cleared");
    }

    const SPIDER_MAN: &str = "Your.Friendly.Neighborhood.Spider-Man.S01.MULTI.2160p.WEBRip.zip";

    /// The files under `dir`, relative to it.
    fn files_in(dir: &Path) -> Vec<String> {
        let mut found = Vec::new();
        let mut dirs = vec![dir.to_path_buf()];
        while let Some(d) = dirs.pop() {
            for entry in fs::read_dir(&d).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    let rel = path.strip_prefix(dir).unwrap();
                    found.push(rel.to_string_lossy().into_owned());
                }
            }
        }
        found.sort();
        found
    }

    #[tokio::test]
    async fn season_packs_are_extracted_into_the_tv_library() {
        let s = Setup::new().await;
        let id = s
            .archive(
                SPIDER_MAN,
                &[
                    "Spider-Man.S01/Your.Friendly.Neighborhood.Spider-Man.S01E01.MULTI.2160p.mkv",
                    "Spider-Man.S01/Your.Friendly.Neighborhood.Spider-Man.S01E02.MULTI.2160p.mkv",
                    "Spider-Man.S01/Sample/spider-man.s01e01.sample.mkv",
                    "Spider-Man.S01/S01E03.mkv",
                    "Spider-Man.S01/info.nfo",
                ],
                Some(MediaType::Tv),
                Some(("Your Friendly Neighborhood Spider-Man", 2025)),
            )
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Completed, "{:?}", d.post_error);
        assert_eq!(d.post_error, None);
        let show = "Your Friendly Neighborhood Spider-Man (2025)";
        assert_eq!(
            files_in(&s.path("tv")),
            [1, 2, 3].map(|e| format!("{show}/Season 01/{show} - S01E0{e}.mkv"))
        );
        // The archive stays, and stays the download's file; the extraction
        // folder is gone.
        let archive = s.path("dl").join(SPIDER_MAN);
        assert!(archive.is_file());
        assert_eq!(d.file_path.as_deref(), Some(&*archive.to_string_lossy()));
        assert_eq!(files_in(&s.path("dl")), [SPIDER_MAN]);
        let events = s.store.list_events(id).await.unwrap();
        let last = &events.last().unwrap().message;
        assert!(last.contains("extracted 3 videos"), "{last}");
        assert!(last.contains("S01E02"), "{last}");
    }

    #[tokio::test]
    async fn extracting_again_recognizes_videos_already_placed() {
        let s = Setup::new().await;
        // An interrupted attempt placed the first episode.
        let season = s.path("tv/Show/Season 01");
        fs::create_dir_all(&season).unwrap();
        fs::write(season.join("Show - S01E01.mkv"), b"video").unwrap();
        let id = s
            .archive(
                "Show.S01.1080p.rar",
                &["Show.S01E01.mkv", "Show.S01E02.mkv"],
                Some(MediaType::Tv),
                None,
            )
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Completed, "{:?}", d.post_error);
        assert!(season.join("Show - S01E02.mkv").is_file());

        // A different file of that name is never replaced; the rest is placed.
        fs::write(season.join("Show - S01E03.mkv"), b"another release").unwrap();
        let id = s
            .archive(
                "Show.S01.part2.Extras.zip",
                &["Show.S01E03.mkv", "Show.S01E04.mkv"],
                Some(MediaType::Tv),
                None,
            )
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Failed);
        let error = d.post_error.unwrap();
        assert!(error.message.contains("1 of 2 videos"), "{}", error.message);
        assert!(
            error.message.contains("already exists"),
            "{}",
            error.message
        );
        assert_eq!(
            fs::read(season.join("Show - S01E03.mkv")).unwrap(),
            b"another release"
        );
        assert!(season.join("Show - S01E04.mkv").is_file());
        assert!(s.path("dl/Show.S01.part2.Extras.zip").is_file());
        assert!(
            !files_in(&s.path("dl"))
                .iter()
                .any(|f| f.contains("direkt-extract")),
            "the extraction folder is removed"
        );
    }

    #[tokio::test]
    async fn unidentified_videos_in_archives_go_to_the_fallback_folder() {
        let s = Setup::new().await;
        let id = s
            .archive(
                "Some.Movie.2019.zip",
                &["Some.Movie.2019.mkv", "Bonus/holiday.mp4"],
                Some(MediaType::Movie),
                None,
            )
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Completed, "{:?}", d.post_error);
        assert!(
            s.path("movies/Some Movie (2019)/Some Movie (2019).mkv")
                .is_file()
        );
        assert!(s.path("unsorted/holiday.mp4").is_file());
        let note = d.post_error.unwrap();
        assert_eq!(note.kind, ErrorKind::MediaIdentification);
        assert!(note.message.contains("fallback folder"), "{}", note.message);
    }

    #[tokio::test]
    async fn split_archives_are_extracted_once_every_part_is_there() {
        let s = Setup::new().await;
        // The first part arrives before the second.
        let first = s
            .completed_with("Show.S02.part1.rar", b"MISSING", Some(MediaType::Tv), None)
            .await;
        let d = s.organize(first).await;
        assert_eq!(d.post_state, PostState::Skipped);
        assert!(
            d.post_error.unwrap().message.contains("other parts"),
            "waiting for the rest"
        );

        // Now the set is complete (the stand-in reads the first part).
        fs::write(s.path("dl/Show.S02.part1.rar"), "Show.S02E01.mkv\n").unwrap();
        let second = s
            .completed("Show.S02.part2.rar", Some(MediaType::Tv), None)
            .await;
        let d = s.organize(second).await;
        assert_eq!(d.post_state, PostState::Skipped);
        assert!(
            d.post_error.unwrap().message.contains("Show.S02.part1.rar"),
            "points to the first part"
        );
        // ...which is queued again, and extracts the archive.
        let d = s.organize(first).await;
        assert_eq!(d.post_state, PostState::Completed, "{:?}", d.post_error);
        assert!(s.path("tv/Show/Season 02/Show - S02E01.mkv").is_file());
        assert!(!s.organizer.organize_next().await, "nothing left");
    }

    #[tokio::test]
    async fn archives_without_videos_or_7zip_stay() {
        let s = Setup::new().await;
        let id = s
            .archive(
                "Show.S01.Subtitles.zip",
                &["Show.S01E01.srt"],
                Some(MediaType::Tv),
                None,
            )
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Skipped);
        assert!(d.post_error.unwrap().message.contains("no videos"));

        let s = Setup::with_sevenzip(|_| None).await;
        let id = s
            .archive(
                "Show.S01.zip",
                &["Show.S01E01.mkv"],
                Some(MediaType::Tv),
                None,
            )
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Skipped);
        assert!(d.post_error.unwrap().message.contains("7-Zip"));
        assert!(s.path("dl/Show.S01.zip").is_file());
        assert!(files_in(&s.path("tv")).is_empty());
    }

    /// With a real 7-Zip, when one is installed (or `DIREKT_TEST_7Z` names
    /// it): a zip made by 7-Zip itself is extracted and organized.
    #[tokio::test]
    async fn real_7zip_extracts_season_packs() {
        let Some(sevenzip) = archive::tests::real() else {
            eprintln!("7-Zip not found; skipping");
            return;
        };
        let program = sevenzip.program().to_path_buf();
        let s = Setup::with_sevenzip(|_| Some(sevenzip)).await;
        let src = s.path("src/Snowfall.S01");
        fs::create_dir_all(src.join("Sample")).unwrap();
        for e in 1..=2 {
            fs::write(
                src.join(format!("Snowfall.2017.S01E0{e}.mkv")),
                vec![e; 4096],
            )
            .unwrap();
        }
        fs::write(src.join("Sample/snowfall.mkv"), b"sample").unwrap();
        let name = "Snowfall.2017.S01.MULTi.1080p.zip";
        let made = std::process::Command::new(&program)
            .args(["a", "-bso0", "-bsp0", "--"])
            .arg(s.path("dl").join(name))
            .arg(&src)
            .status()
            .unwrap();
        assert!(made.success());
        let id = s
            .completed_with(
                name,
                &fs::read(s.path("dl").join(name)).unwrap(),
                Some(MediaType::Tv),
                Some(("Snowfall", 2017)),
            )
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Completed, "{:?}", d.post_error);
        assert_eq!(
            files_in(&s.path("tv")),
            [
                "Snowfall (2017)/Season 01/Snowfall (2017) - S01E01.mkv",
                "Snowfall (2017)/Season 01/Snowfall (2017) - S01E02.mkv",
            ]
        );
        assert_eq!(
            fs::read(s.path("tv/Snowfall (2017)/Season 01/Snowfall (2017) - S01E02.mkv")).unwrap(),
            vec![2; 4096]
        );
        assert_eq!(files_in(&s.path("dl")), [name]);
    }

    #[tokio::test]
    async fn archives_can_be_deleted_once_extracted() {
        let s = Setup::new().await;
        s.delete_archives.set(true);
        let id = s
            .archive(
                SPIDER_MAN,
                &["Show.S01E01.mkv", "Show.S01E02.mkv"],
                Some(MediaType::Tv),
                Some(("Your Friendly Neighborhood Spider-Man", 2025)),
            )
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Completed, "{:?}", d.post_error);
        assert!(!s.path("dl").join(SPIDER_MAN).exists(), "archive deleted");
        // The download now points at the season folder.
        let season = s.path("tv/Your Friendly Neighborhood Spider-Man (2025)/Season 01");
        assert_eq!(d.file_path.as_deref(), Some(&*season.to_string_lossy()));
        assert_eq!(files_in(&season).len(), 2);
        let events = s.store.list_events(id).await.unwrap();
        let last = &events.last().unwrap().message;
        assert!(last.contains("deleting the archive (1 file)"), "{last}");

        // A single movie: the download points at the movie file.
        let id = s
            .archive(
                "Some.Movie.2019.7z",
                &["Some.Movie.2019.mkv", "Sample/sample.mkv"],
                Some(MediaType::Movie),
                None,
            )
            .await;
        let d = s.organize(id).await;
        let movie = s.path("movies/Some Movie (2019)/Some Movie (2019).mkv");
        assert_eq!(d.file_path.as_deref(), Some(&*movie.to_string_lossy()));
        assert!(!s.path("dl/Some.Movie.2019.7z").exists());
    }

    #[tokio::test]
    async fn every_part_of_a_split_archive_is_deleted() {
        let s = Setup::new().await;
        s.delete_archives.set(true);
        for other in ["Show.S02.part3.rar", "Other.part2.rar", "Show.S02.nfo"] {
            fs::write(s.path("dl").join(other), b"x").unwrap();
        }
        let second = s
            .completed("Show.S02.part2.rar", Some(MediaType::Tv), None)
            .await;
        s.organize(second).await;
        let first = s
            .archive(
                "Show.S02.part1.rar",
                &["Show.S02E01.mkv"],
                Some(MediaType::Tv),
                None,
            )
            .await;
        let d = s.organize(first).await;
        assert_eq!(d.post_state, PostState::Completed, "{:?}", d.post_error);
        assert_eq!(files_in(&s.path("dl")), ["Other.part2.rar", "Show.S02.nfo"]);
    }

    #[tokio::test]
    async fn archives_are_kept_when_a_video_could_not_be_placed() {
        let s = Setup::new().await;
        s.delete_archives.set(true);
        let season = s.path("tv/Show/Season 01");
        fs::create_dir_all(&season).unwrap();
        fs::write(season.join("Show - S01E01.mkv"), b"another release").unwrap();
        let id = s
            .archive(
                "Show.S01.zip",
                &["Show.S01E01.mkv", "Show.S01E02.mkv"],
                Some(MediaType::Tv),
                None,
            )
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Failed);
        assert!(
            s.path("dl/Show.S01.zip").is_file(),
            "kept for Organize again"
        );
        assert_eq!(
            d.file_path.as_deref(),
            Some(&*s.path("dl/Show.S01.zip").to_string_lossy())
        );
    }

    #[test]
    fn locations() {
        let p = |s: &str| PathBuf::from(s);
        assert_eq!(location(&[]), None);
        assert_eq!(
            location(&[p("/tv/S/Season 01/a.mkv")]),
            Some(p("/tv/S/Season 01/a.mkv"))
        );
        assert_eq!(
            location(&[p("/tv/S/Season 01/a.mkv"), p("/tv/S/Season 01/b.mkv")]),
            Some(p("/tv/S/Season 01"))
        );
        assert_eq!(
            location(&[p("/tv/S/Season 01/a.mkv"), p("/tv/S/Season 02/b.mkv")]),
            Some(p("/tv/S"))
        );
    }

    /// A Blu-ray movie: its feature, two extras and a duplicate playlist.
    const BLURAY_MOVIE: &str =
        "format=bluray\ntitle 1 250\ntitle 800 6733\ntitle 801 6733\ntitle 5 900\n";

    fn last_event(events: &[crate::domain::DownloadEvent]) -> &str {
        &events.last().unwrap().message
    }

    #[tokio::test]
    async fn movie_discs_are_converted_into_the_library() {
        let s = Setup::new().await;
        let name = "Blade.Runner.2049.2017.1080p.BluRay.iso";
        let id = s
            .disc(
                name,
                BLURAY_MOVIE,
                Some(MediaType::Movie),
                Some(("Blade Runner 2049", 2017)),
            )
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Completed, "{:?}", d.post_error);
        assert_eq!(d.post_error, None);
        let movie = s.path("movies/Blade Runner 2049 (2017)/Blade Runner 2049 (2017).mkv");
        // The main feature: the longest playlist, the first of a tie.
        assert!(
            fs::read_to_string(&movie)
                .unwrap()
                .starts_with("converted title 800\n")
        );
        // The image stays, and stays the download's file; the conversion
        // folder is gone.
        assert_eq!(files_in(&s.path("dl")), [name]);
        let image = s.path("dl").join(name);
        assert_eq!(d.file_path.as_deref(), Some(&*image.to_string_lossy()));
        let events = s.store.list_events(id).await.unwrap();
        let last = last_event(&events);
        assert!(
            last.contains("converted 1 video from the disc image to MKV"),
            "{last}"
        );
        assert!(last.contains("Blade Runner 2049 (2017)"), "{last}");

        // A DVD submitted without a type: its name says movie.
        let id = s
            .disc(
                "Some.Movie.2019.PAL.DVD9.iso",
                "format=dvd\ntitle 1 30\ntitle 2 6600\ntitle 3 1200\n",
                None,
                None,
            )
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Completed, "{:?}", d.post_error);
        let movie = s.path("movies/Some Movie (2019)/Some Movie (2019).mkv");
        assert!(
            fs::read_to_string(movie)
                .unwrap()
                .starts_with("converted title 2\n")
        );
    }

    #[tokio::test]
    async fn a_disc_named_after_an_episode_becomes_that_episode() {
        let s = Setup::new().await;
        let id = s
            .disc(
                "Show.S01E03.1080p.BluRay.iso",
                "format=bluray\ntitle 10 2700\ntitle 11 300\n",
                Some(MediaType::Tv),
                None,
            )
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Completed, "{:?}", d.post_error);
        assert_eq!(
            files_in(&s.path("tv")),
            ["Show/Season 01/Show - S01E03.mkv"]
        );
    }

    #[tokio::test]
    async fn season_discs_are_converted_into_the_fallback_folder() {
        let s = Setup::new().await;
        // Four episodes, their "play all" title and a trailer.
        let spec = "format=dvd\ntitle 1 5280\ntitle 2 1320\ntitle 3 1290\n\
                    title 4 1344\ntitle 5 1332\ntitle 6 120\n";
        let id = s
            .disc(
                "Show.S01.Disc1.PAL.DVD9.iso",
                spec,
                Some(MediaType::Tv),
                Some(("Show", 2005)),
            )
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Completed, "{:?}", d.post_error);
        assert!(files_in(&s.path("tv")).is_empty(), "no episode is guessed");
        assert_eq!(
            files_in(&s.path("unsorted")),
            [2, 3, 4, 5].map(|t| format!("Show.S01.Disc1.PAL.DVD9 - Title 0{t}.mkv"))
        );
        assert!(
            d.post_error
                .as_ref()
                .is_some_and(|e| e.message.contains("fallback folder")),
            "{:?}",
            d.post_error
        );
        // Even when the name looks like a range of episodes.
        let id = s
            .disc(
                "Other.Show.S02E01-E02.iso",
                "format=bluray\ntitle 7 2700\ntitle 8 2650\n",
                Some(MediaType::Tv),
                None,
            )
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Completed, "{:?}", d.post_error);
        assert!(files_in(&s.path("tv")).is_empty());
        assert_eq!(files_in(&s.path("unsorted")).len(), 6);

        // Without a fallback folder, a season disc is not converted.
        let mut paths = s.library.get();
        paths.unsorted = None;
        s.library.set(paths);
        let id = s
            .disc("Show.S01.Disc2.iso", spec, Some(MediaType::Tv), None)
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Skipped);
        assert!(
            d.post_error
                .as_ref()
                .is_some_and(|e| e.message.contains("DIREKT_UNSORTED_DIR")),
            "{:?}",
            d.post_error
        );
    }

    #[tokio::test]
    async fn copy_protected_discs_are_not_converted() {
        let s = Setup::new().await;
        for (name, spec, protection) in [
            (
                "Movie.2019.BluRay.iso",
                "format=bluray\nencrypted=aacs\n",
                "AACS",
            ),
            (
                "Movie.2018.DVD9.iso",
                "format=dvd\nencrypted=css\ntitle 1 6000\n",
                "CSS",
            ),
        ] {
            let id = s.disc(name, spec, Some(MediaType::Movie), None).await;
            let d = s.organize(id).await;
            assert_eq!(d.post_state, PostState::Failed, "{name}");
            let error = d.post_error.unwrap();
            assert_eq!(error.kind, ErrorKind::MediaIdentification);
            assert!(
                error
                    .message
                    .contains(&format!("copy-protected ({protection})")),
                "{}",
                error.message
            );
        }
        assert!(files_in(&s.path("movies")).is_empty());
        // Nothing but the images is left behind.
        assert_eq!(
            files_in(&s.path("dl")),
            ["Movie.2018.DVD9.iso", "Movie.2019.BluRay.iso"]
        );
    }

    #[tokio::test]
    async fn disc_images_that_are_not_converted_stay() {
        let s = Setup::new().await;
        let note = |d: &Download| d.post_error.as_ref().map(|e| e.message.clone());
        // A data disc called a movie.
        let id = s
            .disc("Movie.2019.iso", "data\n", Some(MediaType::Movie), None)
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Skipped);
        assert!(
            note(&d)
                .unwrap()
                .contains("not a DVD or Blu-ray video disc"),
            "{:?}",
            note(&d)
        );
        // Not recognized as a movie or a series.
        let id = s.disc("backup.iso", BLURAY_MOVIE, None, None).await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Skipped);
        assert!(
            note(&d)
                .unwrap()
                .contains("not recognized as a movie or a series"),
            "{:?}",
            note(&d)
        );
        // Games and software: left alone, without a note.
        for (name, media_type) in [
            ("Cyberpunk.2077-CODEX.iso", None),
            ("Movie.2019.iso", Some(MediaType::Software)),
        ] {
            let id = s.disc(name, BLURAY_MOVIE, media_type, None).await;
            let d = s.organize(id).await;
            assert_eq!(
                (d.post_state, note(&d)),
                (PostState::Skipped, None),
                "{name}"
            );
        }
        // A disc without a title long enough.
        let id = s
            .disc(
                "Short.2019.iso",
                "format=dvd\ntitle 1 60\n",
                Some(MediaType::Movie),
                None,
            )
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Skipped);
        assert!(note(&d).unwrap().contains("no title long enough"));
        // Conversion turned off.
        s.flags.convert_iso.set(false);
        let id = s
            .disc("Movie.2020.iso", BLURAY_MOVIE, Some(MediaType::Movie), None)
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Skipped);
        assert!(note(&d).unwrap().contains("turned off"), "{:?}", note(&d));
        assert!(files_in(&s.path("movies")).is_empty());
    }

    #[tokio::test]
    async fn disc_images_without_ffmpeg_stay() {
        let s = Setup::new().await;
        let organizer = Organizer::new(
            s.store.clone(),
            s.library.clone(),
            s.organizer.inner.artwork.clone(),
            MediaTools::default(),
            s.flags.clone(),
            Arc::new(Notify::new()),
        );
        let id = s
            .disc("Movie.2019.iso", BLURAY_MOVIE, Some(MediaType::Movie), None)
            .await;
        assert!(organizer.organize_next().await);
        let d = s.store.get_download(id).await.unwrap().unwrap();
        assert_eq!(d.post_state, PostState::Skipped);
        assert!(
            d.post_error
                .unwrap()
                .message
                .contains("FFmpeg is not installed")
        );
    }

    #[tokio::test]
    async fn a_failed_conversion_leaves_nothing_behind() {
        let s = Setup::new().await;
        let id = s
            .disc(
                "Movie.2019.iso",
                "format=bluray\ntitle 800 6000\nfail\n",
                Some(MediaType::Movie),
                None,
            )
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Failed);
        let error = d.post_error.unwrap();
        assert!(
            error.message.contains("Error writing trailer"),
            "{}",
            error.message
        );
        assert_eq!(files_in(&s.path("dl")), ["Movie.2019.iso"]);
        assert!(files_in(&s.path("movies")).is_empty());
    }

    #[tokio::test]
    async fn disc_images_can_be_deleted_once_converted() {
        let s = Setup::new().await;
        // Deleting archives says nothing about disc images.
        s.delete_archives.set(true);
        let id = s
            .disc("Movie.2019.iso", BLURAY_MOVIE, Some(MediaType::Movie), None)
            .await;
        s.organize(id).await;
        assert!(s.path("dl/Movie.2019.iso").is_file());

        s.flags.delete_converted_iso.set(true);
        let id = s
            .disc(
                "Other.Movie.2020.iso",
                BLURAY_MOVIE,
                Some(MediaType::Movie),
                None,
            )
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Completed, "{:?}", d.post_error);
        assert!(!s.path("dl/Other.Movie.2020.iso").exists(), "image deleted");
        let movie = s.path("movies/Other Movie (2020)/Other Movie (2020).mkv");
        assert_eq!(d.file_path.as_deref(), Some(&*movie.to_string_lossy()));
        let events = s.store.list_events(id).await.unwrap();
        assert!(last_event(&events).contains("deleting the disc image"));

        // Not when something could not be placed: the movie is already there.
        let id = s
            .disc(
                "Other.Movie.2020.iso",
                BLURAY_MOVIE,
                Some(MediaType::Movie),
                None,
            )
            .await;
        fs::write(&movie, b"another release").unwrap();
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Failed);
        assert!(s.path("dl/Other.Movie.2020.iso").is_file(), "image kept");
    }

    #[tokio::test]
    async fn every_audio_track_of_a_disc_is_kept() {
        let s = Setup::new().await;
        // DTS-HD, TrueHD, 24-bit LPCM, and a commentary that starts late,
        // which only the deep probe identifies; a text subtitle Matroska
        // can't hold.
        let spec = "format=bluray\ntitle 800 6733\n\
                    stream video h264 0x1011 - - -\n\
                    stream audio dts 0x1100 - - -\n\
                    stream audio truehd 0x1101 - - -\n\
                    stream audio pcm_bluray 0x1102 s32 24 -\n\
                    stream audio ac3 0x1a00 - - late\n\
                    stream subtitle hdmv_pgs_subtitle 0x1200 - - -\n\
                    stream subtitle hdmv_text_subtitle 0x1800 - - -\n";
        let id = s
            .disc("Movie.2019.BluRay.iso", spec, Some(MediaType::Movie), None)
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Completed, "{:?}", d.post_error);
        let movie = s.path("movies/Movie (2019)/Movie (2019).mkv");
        assert_eq!(
            fs::read_to_string(movie).unwrap(),
            "converted title 800\nstream video h264\nstream audio dts\nstream audio truehd\n\
             stream audio pcm_s24le\nstream audio ac3\nstream subtitle hdmv_pgs_subtitle\n"
        );
        // Written once, straight into the library: nothing else anywhere.
        assert_eq!(
            files_in(&s.path("movies")),
            ["Movie (2019)/Movie (2019).mkv"]
        );
        assert_eq!(files_in(&s.path("dl")), ["Movie.2019.BluRay.iso"]);
    }

    #[tokio::test]
    async fn a_disc_whose_audio_can_not_all_be_kept_is_not_converted() {
        let s = Setup::new().await;
        // A format Matroska can't hold: refused before anything is written.
        let id = s
            .disc(
                "Movie.2019.iso",
                "format=dvd\ntitle 1 6000\nstream video mpeg2video - - - -\n\
                 stream audio ac3 - - - -\nstream audio wmav2 - - - -\n",
                Some(MediaType::Movie),
                None,
            )
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Failed);
        let error = d.post_error.unwrap();
        assert!(
            error
                .message
                .contains("Not every audio track could be kept"),
            "{}",
            error.message
        );
        assert!(error.message.contains("wmav2"), "{}", error.message);

        // A converted file that lost a track is not placed.
        let id = s
            .disc(
                "Other.Movie.2019.iso",
                "format=bluray\ntitle 800 6000\ndrop-audio\n",
                Some(MediaType::Movie),
                None,
            )
            .await;
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Failed);
        let error = d.post_error.unwrap();
        assert!(
            error
                .message
                .contains("0 audio track(s) () instead of 1 (ac3)"),
            "{}",
            error.message
        );
        // No converted file, not even a partial one.
        assert!(
            files_in(&s.path("movies")).is_empty(),
            "{:?}",
            files_in(&s.path("movies"))
        );
        assert_eq!(
            files_in(&s.path("dl")),
            ["Movie.2019.iso", "Other.Movie.2019.iso"]
        );
    }

    #[tokio::test]
    async fn a_conversion_finished_before_a_restart_is_not_redone() {
        let s = Setup::new().await;
        // The conversion would fail now: it must not run.
        let id = s
            .disc(
                "Movie.2019.iso",
                "format=bluray\ntitle 800 6000\nfail\n",
                Some(MediaType::Movie),
                None,
            )
            .await;
        // The previous run recorded the target, converted the title into
        // place, and stopped before recording the result.
        let movie = s.path("movies/Movie (2019)/Movie (2019).mkv");
        let now = Utc::now();
        s.store
            .transition_post(id, PostState::Pending, PostState::Processing, None, now)
            .await
            .unwrap();
        assert!(
            s.store
                .set_post_target(id, &movie.to_string_lossy(), now)
                .await
                .unwrap()
        );
        fs::create_dir_all(movie.parent().unwrap()).unwrap();
        fs::write(&movie, b"converted").unwrap();
        s.store.recover_interrupted(now).await.unwrap();
        let d = s.organize(id).await;
        assert_eq!(d.post_state, PostState::Completed, "{:?}", d.post_error);
        assert_eq!(fs::read(&movie).unwrap(), b"converted");
    }

    #[tokio::test]
    async fn converting_a_season_disc_again_adds_no_duplicates() {
        let s = Setup::new().await;
        let spec = "format=dvd\ntitle 1 1320\ntitle 2 1290\n";
        for _ in 0..2 {
            let id = s
                .disc("Show.S01.Disc1.iso", spec, Some(MediaType::Tv), None)
                .await;
            let d = s.organize(id).await;
            assert_eq!(d.post_state, PostState::Completed, "{:?}", d.post_error);
        }
        assert_eq!(
            files_in(&s.path("unsorted")),
            [
                "Show.S01.Disc1 - Title 01.mkv",
                "Show.S01.Disc1 - Title 02.mkv"
            ]
        );
    }

    #[test]
    fn disc_stems_fit_file_names() {
        assert_eq!(disc_stem("Movie.2019.iso"), "Movie.2019");
        let long = format!("{}.iso", "é".repeat(200));
        let stem = disc_stem(&long);
        assert!(stem.len() <= 180 && long.starts_with(stem));
    }
}
