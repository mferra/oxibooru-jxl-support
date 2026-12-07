use crate::admin::input::{CancelType, PostEditor, TaskEditor, UserEditor};
use crate::api::error::ApiError;
use crate::app::{self, AppState};
use crate::auth::Client;
use crate::model::enums::UserRank;
use diesel::r2d2::PoolError;
use rayon::ThreadPoolBuilder;
use signal_hook::consts::{SIGINT, SIGTERM};
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use strum::{EnumIter, EnumMessage, EnumString, IntoEnumIterator, IntoStaticStr};
use thiserror::Error;
use tracing::{Level, debug, error, info, trace, warn};

pub mod database;
mod input;
pub mod post;
mod user;

pub type AdminResult<T> = Result<T, AdminError>;

#[derive(Debug, Error)]
#[error(transparent)]
pub enum AdminError {
    Cancel(#[from] CancelType),
    #[error("{0}")]
    Error(String),
}

impl From<&str> for AdminError {
    fn from(value: &str) -> Self {
        Self::Error(value.to_owned())
    }
}

impl From<String> for AdminError {
    fn from(value: String) -> Self {
        Self::Error(value)
    }
}

impl From<PoolError> for AdminError {
    fn from(value: PoolError) -> Self {
        Self::Error(format!(
            "Could not get a database connection: {value}. Check that the database is running, reachable, \
             and that its max_connections is high enough for the server and this task."
        ))
    }
}

impl From<diesel::result::Error> for AdminError {
    fn from(value: diesel::result::Error) -> Self {
        Self::Error(format!("Database query failed: {value}"))
    }
}

impl From<std::io::Error> for AdminError {
    fn from(value: std::io::Error) -> Self {
        Self::Error(format!("Filesystem error: {value}"))
    }
}

impl From<walkdir::Error> for AdminError {
    fn from(value: walkdir::Error) -> Self {
        Self::Error(format!("Error while scanning data directory: {value}"))
    }
}

impl From<ApiError> for AdminError {
    fn from(value: ApiError) -> Self {
        Self::Error(value.to_string())
    }
}

#[derive(Clone, Copy, EnumIter, EnumString, EnumMessage, IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum AdminTask {
    #[strum(message = "Applies tags to posts implied by their existing tags")]
    ApplyPostTagImplications,
    #[strum(message = "Checks integrity of post files")]
    CheckIntegrity,
    #[strum(message = "Recompute post checksums")]
    RecomputeChecksums,
    #[strum(message = "Rebuild post signatures")]
    RecomputeSignatures,
    #[strum(message = "Rebuild reverse search index")]
    RecomputeIndex,
    #[strum(message = "Recompute post types")]
    RecomputePostTypes,
    #[strum(message = "Regenerate post thumbnails that are missing or not in the configured format")]
    RegenerateThumbnails,
    #[strum(message = "Regenerate post thumbnails, including ones already in the configured format")]
    RegenerateThumbnailsForce,
    #[strum(message = "Reset user passwords")]
    ResetPasswords,
    #[strum(message = "Rebuild data directory")]
    ResetFilenames,
    #[strum(message = "Rebuild table statistics")]
    ResetStatistics,
    #[strum(message = "Cache thumbnail sizes")]
    ResetThumbnailSizes,
    #[strum(message = "List files in the post data directories that no post uses, optionally deleting them")]
    FindOrphanFiles,
    #[strum(message = "Re-encode image posts as JXL and regenerate thumbnails")]
    ConvertPostsToJxl,
    #[strum(message = "Compute perceptual hash (pHash) for posts that don't have one")]
    CalculatePhash,
    #[strum(message = "Recompute perceptual hash (pHash) for all posts, including ones that have one")]
    RecalculatePhashTotal,
    #[strum(message = "Merge related posts that hold the same image (highest resolution, then JXL, wins)")]
    MergeDuplicatePosts,
    #[strum(message = "Merge posts that share a pHash and hold the same image, including different resolutions")]
    MergeDuplicatePhashPosts,
}

/// Returns the task name passed immediately after `--admin`, if any (e.g. `--admin recompute_index`).
/// Used to run a single task non-interactively, without entering the REPL, so admin tasks can be
/// triggered from cron/CI. A missing or flag-like (`-`-prefixed) next argument means the REPL should
/// be used instead, preserving the old `--admin`-only behavior.
fn non_interactive_task_name() -> Option<String> {
    parse_non_interactive_task_name(std::env::args())
}

fn parse_non_interactive_task_name(args: impl Iterator<Item = String>) -> Option<String> {
    let mut args = args;
    args.by_ref().find(|arg| arg == "--admin")?;
    args.next().filter(|arg| !arg.starts_with('-'))
}

/// Stack size for the worker threads that run admin tasks.
///
/// Rayon would otherwise leave them on Rust's 2 MiB default, which some image decoders
/// overflow while decoding a deeply nested file. The task then aborts the whole process, so
/// there is no per-post error to fall back on. Thread stacks are reserved address space
/// rather than committed memory, so the headroom costs nothing until it is used.
const WORKER_STACK_SIZE: usize = 16 * 1024 * 1024;

/// Starts server CLI.
pub fn command_line_mode(state: &AppState) {
    ThreadPoolBuilder::new()
        .num_threads(app::num_rayon_threads())
        .stack_size(WORKER_STACK_SIZE)
        .build_global()
        .expect("Must be able to configure to global rayon thread pool");

    if let Some(task_name) = non_interactive_task_name() {
        run_single_task(state, &task_name);
        return;
    }

    println!("Running Oxibooru admin command line interface on {} threads.", app::num_rayon_threads());
    println!("Enter \"help\" for a list of commands, \"done\" to escape current task and \"exit\" when finished.\n");

    // Set up signal handlers to cancel long-running tasks
    install_signal_handlers();

    let mut post_editor = input::create_editor();
    let mut task_editor = input::create_editor();
    let mut user_editor = input::create_editor();
    input::user_input_loop(state, &mut task_editor, |state: &AppState, editor: &mut TaskEditor| {
        let user_input = input::read("Please select a task: ", editor)?;

        let task = AdminTask::from_str(&user_input).map_err(|_| {
            let possible_arguments: Vec<&str> = AdminTask::iter().map(AdminTask::into).collect();
            format!("Unknown task \"{user_input}\". Valid tasks are {possible_arguments:?}. Enter \"help\" for descriptions.")
        })?;
        run_task(state, task, &mut post_editor, &mut user_editor);

        if CANCELLED.load(Ordering::SeqCst) {
            error!("Task aborted.\n");
        }
        Ok(())
    });
}

/// Runs a single task non-interactively (operating on all applicable posts/users, as if the operator
/// had left the selection prompt blank) and returns without entering the REPL. Reuses the same mock
/// editors the test suite uses to skip interactive prompts.
fn run_single_task(state: &AppState, task_name: &str) {
    let Ok(task) = AdminTask::from_str(task_name) else {
        let possible_arguments: Vec<&str> = AdminTask::iter().map(AdminTask::into).collect();
        eprintln!("Unknown task \"{task_name}\". Valid tasks are {possible_arguments:?}.");
        std::process::exit(1);
    };

    println!("Running task \"{task_name}\" non-interactively on {} threads.", app::num_rayon_threads());
    install_signal_handlers();

    let mut post_editor = mock_editor();
    let mut user_editor: UserEditor = input::create_mock_editor();
    run_task(state, task, &mut post_editor, &mut user_editor);

    if CANCELLED.load(Ordering::SeqCst) {
        error!("Task aborted.\n");
    }
}

pub fn mock_editor() -> PostEditor {
    input::create_mock_editor()
}

const PRINT_INTERVAL: Option<u64> = Some(1000);
static CANCELLED: LazyLock<Arc<AtomicBool>> = LazyLock::new(|| Arc::new(AtomicBool::new(false)));

/// An atomic counter that prints message with the current count at regular intervals.
struct ProgressReporter {
    level: Level,
    message: &'static str,
    print_interval: Option<u64>,
    count: AtomicU64,
}

impl ProgressReporter {
    /// Creates a new [`ProgressReporter`] that will print "`message`: {count}"
    /// to the info logs every `print_interval` increments.
    fn new(level: Level, message: &'static str, print_interval: Option<u64>) -> Self {
        Self {
            level,
            message,
            print_interval,
            count: AtomicU64::new(0),
        }
    }

    /// Atomically increments the count.
    fn increment(&self) {
        let count = self.count.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(print_interval) = self.print_interval
            && count.is_multiple_of(print_interval)
        {
            self.report();
        }
    }

    /// Immediately prints "{message}: {count}" to the info logs.
    fn report(&self) {
        let message = self.message;
        let count = self.count.load(Ordering::SeqCst);
        match self.level {
            Level::TRACE => trace!("{message}: {count}"),
            Level::DEBUG => debug!("{message}: {count}"),
            Level::INFO => info!("{message}: {count}"),
            Level::WARN => warn!("{message}: {count}"),
            Level::ERROR => error!("{message}: {count}"),
        }
    }
}

impl Drop for ProgressReporter {
    fn drop(&mut self) {
        if self.level >= Level::INFO || self.count.load(Ordering::SeqCst) != 0 {
            self.report();
        }
    }
}

fn is_cancelled() -> Result<(), CancelType> {
    if CANCELLED.load(Ordering::SeqCst) {
        Err(CancelType::Stop)
    } else {
        Ok(())
    }
}

fn client() -> Client {
    Client {
        id: None,
        rank: UserRank::Administrator,
    }
}

/// Runs a single task. This function is designed to only establish a connection to the database
/// if necessary. That way users can run tasks that don't require database connection without
/// spinning up the database.
fn run_task(state: &AppState, task: AdminTask, post_editor: &mut PostEditor, user_editor: &mut UserEditor) {
    CANCELLED.store(false, Ordering::SeqCst);
    match task {
        AdminTask::ApplyPostTagImplications => post::apply_implications(state, post_editor),
        AdminTask::CheckIntegrity => post::check_integrity(state, post_editor),
        AdminTask::RecomputeChecksums => post::recompute_checksums(state, post_editor),
        AdminTask::RecomputeSignatures => post::recompute_signatures(state, post_editor),
        AdminTask::RecomputeIndex => post::recompute_indexes(state, post_editor),
        AdminTask::RecomputePostTypes => post::recompute_post_types(state, post_editor),
        AdminTask::RegenerateThumbnails => post::regenerate_thumbnails(state, post_editor),
        AdminTask::RegenerateThumbnailsForce => post::force_regenerate_thumbnails(state, post_editor),
        AdminTask::ResetPasswords => user::reset_password(state, user_editor),
        AdminTask::ResetFilenames => database::reset_filenames(state),
        AdminTask::ResetStatistics => database::reset_statistics(state),
        AdminTask::ResetThumbnailSizes => database::reset_thumbnail_sizes(state),
        AdminTask::FindOrphanFiles => database::find_orphan_files(state, post_editor),
        AdminTask::ConvertPostsToJxl => post::convert_posts_to_jxl(state, post_editor),
        AdminTask::CalculatePhash => post::compute_phash(state, post_editor),
        AdminTask::RecalculatePhashTotal => post::recalculate_phash_total(state, post_editor),
        AdminTask::MergeDuplicatePosts => post::merge_duplicate_posts(state, post_editor),
        AdminTask::MergeDuplicatePhashPosts => post::merge_duplicate_phash_posts(state, post_editor),
    }
}

/// Extrats the post ID from a `path` to post content.
fn get_post_id(path: &Path) -> Option<i64> {
    let path_str = path.file_name()?.to_string_lossy();
    path_str.split('_').next().and_then(|id| id.parse().ok())
}

fn install_signal_handlers() {
    const MESSAGE: &str = "Must be able to register signal handler";
    signal_hook::flag::register(SIGINT, CANCELLED.clone()).expect(MESSAGE);
    signal_hook::flag::register(SIGTERM, CANCELLED.clone()).expect(MESSAGE);
}

#[cfg(test)]
mod test {
    use super::parse_non_interactive_task_name;

    fn args(values: &[&str]) -> impl Iterator<Item = String> {
        values.iter().map(|value| (*value).to_owned()).collect::<Vec<_>>().into_iter()
    }

    #[test]
    fn no_admin_flag() {
        assert_eq!(parse_non_interactive_task_name(args(&["oxibooru_server"])), None);
    }

    #[test]
    fn admin_flag_alone_uses_repl() {
        assert_eq!(parse_non_interactive_task_name(args(&["oxibooru_server", "--admin"])), None);
    }

    #[test]
    fn admin_flag_followed_by_another_flag_uses_repl() {
        assert_eq!(
            parse_non_interactive_task_name(args(&["oxibooru_server", "--admin", "--verbose"])),
            None
        );
    }

    #[test]
    fn admin_flag_followed_by_task_name_is_non_interactive() {
        assert_eq!(
            parse_non_interactive_task_name(args(&["oxibooru_server", "--admin", "recompute_index"])),
            Some("recompute_index".to_owned())
        );
    }

    #[test]
    fn task_name_recognized_regardless_of_other_argument_order() {
        assert_eq!(
            parse_non_interactive_task_name(args(&["oxibooru_server", "--config", "x.toml", "--admin", "recompute_index"])),
            Some("recompute_index".to_owned())
        );
    }
}
