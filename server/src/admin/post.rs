use crate::admin::input::PostEditor;
use crate::admin::{AdminResult, PRINT_INTERVAL, ProgressReporter, input};
use crate::api::error::ApiResult;
use crate::app::AppState;
use crate::config::ThumbnailFormat;
use crate::content::encode;
use crate::content::hash::{Checksum, PostHash};
use crate::content::signature::SIGNATURE_VERSION;
use crate::content::thumbnail::{ThumbnailCategory, ThumbnailType};
use crate::content::transcode;
use crate::content::{decode, hash, signature, thumbnail};
use crate::extract::Ctx;
use crate::filesystem;
use crate::model::enums::{MimeType, PostType};
use crate::model::post::{CompressedSignature, NewPostSignature, Post};
use crate::schema::{database_statistics, post, post_relation, post_signature};
use crate::search::Builder;
use crate::search::post::{QueryBuilder, Token};
use crate::time::{DateTime, Timer};
use crate::{admin, snapshot, update};
use diesel::dsl::{count_star, exists};
use diesel::{
    Connection, ExpressionMethods, Insertable, OptionalExtension, PgConnection, QueryDsl, QueryResult, RunQueryDsl,
    SelectableHelper,
};
use image::{DynamicImage, GenericImageView, RgbaImage};
use rayon::iter::{IntoParallelIterator, ParallelIterator};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::path::Path;
use tracing::{Level, debug, error, info, warn};

/// Checks the integrity of all posts on the filesystem by comparing the stored
/// checksum with the checksum of the post content in its current state.
/// Meant to detect file corruption or silent modification.
pub fn check_integrity(state: &AppState, editor: &mut PostEditor) {
    input::user_input_loop(state, editor, |state: &AppState, editor: &mut PostEditor| {
        let post_ids = user_query(state, editor)?;

        let _timer = Timer::new("check_integrity");
        let progress = ProgressReporter::new(Level::INFO, "Posts checked", PRINT_INTERVAL);
        let failures = ProgressReporter::new(Level::WARN, "Integrity checks failed", None);
        let metadata = post_checksums(state, &post_ids)?;
        metadata.into_par_iter().try_for_each(|(post_id, mime_type, checksum)| {
            check_integrity_in_parallel(state, post_id, mime_type, &checksum, &progress, &failures)
        })?;
        Ok(())
    });
}

/// Recomputes posts checksums.
/// Useful when the way we compute checksums changes.
pub fn recompute_checksums(state: &AppState, editor: &mut PostEditor) {
    input::user_input_loop(state, editor, |state: &AppState, editor: &mut PostEditor| {
        let post_ids = user_query(state, editor)?;

        let _timer = Timer::new("recompute_checksums");
        let progress = ProgressReporter::new(Level::INFO, "Checksums computed", PRINT_INTERVAL);
        let duplicate_count = ProgressReporter::new(Level::WARN, "Duplicates found", PRINT_INTERVAL);
        let metadata = post_mime_types(state, &post_ids)?;
        metadata.into_par_iter().try_for_each(|(post_id, mime_type)| {
            recompute_checksum_in_parallel(state, post_id, mime_type, &progress, &duplicate_count)
        })?;
        Ok(())
    });
}

/// Recomputes both post signatures and signature indexes.
/// Useful when the post signature parameters change.
pub fn recompute_signatures(state: &AppState, editor: &mut PostEditor) {
    input::user_input_loop(state, editor, |state: &AppState, editor: &mut PostEditor| {
        let post_ids = user_query(state, editor)?;

        // Update signature version only after a successful data retrieval.
        // We do this before actually recomputing signatures so that server
        // can continue running during computation.
        diesel::update(database_statistics::table)
            .set(database_statistics::signature_version.eq(SIGNATURE_VERSION))
            .execute(&mut state.connection_pool.get_blocking()?)?;

        let _timer = Timer::new("recompute_signatures");
        let progress = ProgressReporter::new(Level::INFO, "Signatures computed", PRINT_INTERVAL);
        let metadata = post_mime_types(state, &post_ids)?;
        metadata
            .into_par_iter()
            .try_for_each(|(post_id, mime_type)| recompute_signature_in_parallel(state, post_id, mime_type, &progress))
    });
}

/// Recomputes post signature indexes.
/// Useful when the post signature index parameters change.
///
/// This is much faster than recomputing the signatures, as this function doesn't require
/// reading post content from disk.
pub fn recompute_indexes(state: &AppState, editor: &mut PostEditor) {
    input::user_input_loop(state, editor, |state: &AppState, editor: &mut PostEditor| {
        let post_ids = user_query(state, editor)?;

        let _timer = Timer::new("recompute_indexes");
        let progress = ProgressReporter::new(Level::INFO, "Indexes computed", PRINT_INTERVAL);
        post_ids
            .into_par_iter()
            .try_for_each(|post_id| recompute_index_in_parallel(state, post_id, &progress))
    });
}

/// Recomputes post types.
/// Meant to apply changes to existing posts when post type detection changes,
/// such as picking up posts that are/aren't actually animated.
pub fn recompute_post_types(state: &AppState, editor: &mut PostEditor) {
    input::user_input_loop(state, editor, |state: &AppState, editor: &mut PostEditor| {
        let post_ids = user_query(state, editor)?;

        let _timer = Timer::new("recompute_post_types");
        let progress = ProgressReporter::new(Level::INFO, "Post types computed", PRINT_INTERVAL);
        let metadata = post_mime_types(state, &post_ids)?;
        metadata
            .into_par_iter()
            .try_for_each(|(post_id, mime_type)| recompute_post_type_in_parallel(state, post_id, mime_type, &progress))
    });
}

/// Regenerates the generated thumbnails of the selected posts.
///
/// Posts whose thumbnail already exists on disk in the format configured under
/// `[thumbnails]` are left alone, since that file is exactly what the server serves and
/// re-encoding it would only cost CPU. A thumbnail is regenerated when it is missing,
/// empty, or only present in the other format, which is the state left behind after
/// switching `thumbnails.format` between JPEG and JXL. Use `regenerate_thumbnails_force`
/// to rebuild thumbnails that are already in the configured format, such as after
/// changing the thumbnail dimensions or JXL quality.
pub fn regenerate_thumbnails(state: &AppState, editor: &mut PostEditor) {
    regenerate_thumbnails_impl(state, editor, false);
}

/// Regenerates the generated thumbnails of the selected posts unconditionally,
/// replacing thumbnails that already exist in the configured format.
pub fn force_regenerate_thumbnails(state: &AppState, editor: &mut PostEditor) {
    regenerate_thumbnails_impl(state, editor, true);
}

fn regenerate_thumbnails_impl(state: &AppState, editor: &mut PostEditor, force: bool) {
    input::user_input_loop(state, editor, |state: &AppState, editor: &mut PostEditor| {
        let post_ids = user_query(state, editor)?;

        let _timer = Timer::new("regenerate_thumbnails");
        let progress = ProgressReporter::new(Level::INFO, "Thumbnails regenerated", PRINT_INTERVAL);
        let skipped = ProgressReporter::new(Level::INFO, "Posts skipped (thumbnail already in configured format)", None);
        let failed = ProgressReporter::new(Level::INFO, "Posts skipped (content could not be decoded)", None);
        let metadata = thumbnail_metadata(state, &post_ids)?;
        metadata.into_par_iter().try_for_each(|(post_id, mime_type, thumbnail_size)| {
            regenerate_thumbnail_in_parallel(
                state,
                post_id,
                mime_type,
                thumbnail_size,
                force,
                &progress,
                &skipped,
                &failed,
            )
        })?;
        Ok(())
    });
}

/// Checks content integrity for post with id `post_id`. Designed to operate in a parallel iterator.
///
/// Needs no database connection: the stored checksum is passed in from the bulk metadata query.
fn check_integrity_in_parallel(
    state: &AppState,
    post_id: i64,
    mime_type: MimeType,
    checksum: &Checksum,
    progress: &ProgressReporter,
    failures: &ProgressReporter,
) -> AdminResult<()> {
    admin::is_cancelled()?;

    let content_path = PostHash::new(&state.config, post_id, None).content_path(mime_type);
    let file_checksum = match hash::compute_checksums(&content_path) {
        Ok((checksum, _)) => checksum,
        Err(err) => {
            error!("Unable to read content file {} for post {post_id}: {err}", content_path.display());
            return Ok(());
        }
    };

    if *checksum != file_checksum {
        warn!(
            "Post {post_id} failed integrity check (file: {}). \
             The file may have been corrupted or silently modified.",
            content_path.display()
        );
        failures.increment();
    }
    progress.increment();
    Ok(())
}

/// Recomputes index for post with id `post_id`. Designed to operate in a parallel iterator.
fn recompute_index_in_parallel(state: &AppState, post_id: i64, progress: &ProgressReporter) -> AdminResult<()> {
    admin::is_cancelled()?;

    let mut conn = state.connection_pool.get_blocking()?;
    let signature: CompressedSignature = match post_signature::table
        .find(post_id)
        .select(post_signature::signature)
        .for_no_key_update()
        .first(&mut conn)
        .optional()
    {
        Ok(Some(signature)) => signature,
        Ok(None) => {
            warn!("Post {post_id} has no signature; run recompute_signatures to create one. Skipping.");
            return Ok(());
        }
        Err(err) => {
            error!("Cannot retrieve signature for post {post_id}: {err}");
            return Ok(());
        }
    };

    let indexes = signature::generate_indexes(&signature);
    match diesel::update(post_signature::table.find(post_id))
        .set(post_signature::words.eq(indexes.as_slice()))
        .execute(&mut conn)
    {
        Ok(_) => progress.increment(),
        Err(err) => error!("Index update failed for post {post_id} for reason: {err}"),
    }
    Ok(())
}

/// Recomputes post type for post with id `post_id`. Designed to operate in a parallel iterator.
fn recompute_post_type_in_parallel(
    state: &AppState,
    post_id: i64,
    mime_type: MimeType,
    progress: &ProgressReporter,
) -> AdminResult<()> {
    admin::is_cancelled()?;

    let content_path = PostHash::new(&state.config, post_id, None).content_path(mime_type);
    let is_animated_webp = mime_type == MimeType::Webp && transcode::webp_is_animated(&content_path);
    let post_type = if is_animated_webp {
        PostType::Animation
    } else {
        match decode::detect_post_type(&state.config, &content_path, mime_type) {
            Ok(post_type) => post_type,
            Err(err) => {
                error!("Cannot detect post type for post {post_id} for reason: {err}");
                return Ok(());
            }
        }
    };

    let mut conn = state.connection_pool.get_blocking()?;
    match diesel::update(post::table.find(post_id))
        .set(post::type_.eq(post_type))
        .execute(&mut conn)
    {
        Ok(_) => progress.increment(),
        Err(err) => error!("Type update failed for post {post_id} for reason: {err}"),
    }
    Ok(())
}

/// Recomputes checksum for post with id `post_id`. Designed to operate in a parallel iterator.
fn recompute_checksum_in_parallel(
    state: &AppState,
    post_id: i64,
    mime_type: MimeType,
    progress: &ProgressReporter,
    duplicate_count: &ProgressReporter,
) -> AdminResult<()> {
    admin::is_cancelled()?;

    let image_path = PostHash::new(&state.config, post_id, None).content_path(mime_type);
    let (checksum, md5_checksum) = match hash::compute_checksums(&image_path) {
        Ok(checksums) => checksums,
        Err(err) => {
            error!("Unable to compute checksum for post {post_id} from {}: {err}", image_path.display());
            return Ok(());
        }
    };

    // Only now, with the file hashed, is a connection needed.
    let mut conn = state.connection_pool.get_blocking()?;
    let duplicate: Option<i64> = match post::table
        .select(post::id)
        .filter(post::checksum.eq(&checksum))
        .filter(post::id.ne(post_id))
        .first(&mut conn)
        .optional()
    {
        Ok(dup) => dup,
        Err(err) => {
            error!("Duplicate check failed for post {post_id} for reason: {err}");
            return Ok(());
        }
    };
    if let Some(dup_id) = duplicate {
        warn!("Potential duplicate post {dup_id} for post {post_id}");
        duplicate_count.increment();
        return Ok(());
    }

    match diesel::update(post::table.find(post_id))
        .set((
            post::checksum.eq(checksum),
            post::checksum_md5.eq(md5_checksum),
            post::last_edit_time.eq(DateTime::now()),
        ))
        .execute(&mut conn)
    {
        Ok(_) => progress.increment(),
        Err(err) => error!("Checksum update failed for post {post_id} for reason: {err}"),
    }
    Ok(())
}

/// Recomputes signature for post with id `post_id`. Designed to operate in a parallel iterator.
fn recompute_signature_in_parallel(
    state: &AppState,
    post_id: i64,
    mime_type: MimeType,
    progress: &ProgressReporter,
) -> AdminResult<()> {
    admin::is_cancelled()?;

    let content_path = PostHash::new(&state.config, post_id, None).content_path(mime_type);
    let image = match decode::representative_image(&state.config, &content_path, mime_type) {
        Ok(image) => image,
        Err(err) => {
            error!(
                "Unable to decode representative image for post {post_id} from {}: {err}",
                content_path.display()
            );
            return Ok(());
        }
    };

    let image_signature = signature::compute(&image);
    let signature_indexes = signature::generate_indexes(&image_signature);

    // Only now, with the image decoded and its signature computed, is a connection needed.
    let mut conn = state.connection_pool.get_blocking()?;
    let transaction_result = conn.transaction(|conn| {
        // Post may have been deleted, so make sure it still exists first
        let post_exists: bool = diesel::select(exists(post::table.find(post_id))).first(conn)?;
        if !post_exists {
            return Ok(0);
        }

        let signature_exists: bool = diesel::select(exists(post_signature::table.find(post_id))).first(conn)?;
        if signature_exists {
            diesel::update(post_signature::table.find(post_id))
                .set((
                    post_signature::signature.eq(image_signature.as_slice()),
                    post_signature::words.eq(signature_indexes.as_slice()),
                ))
                .execute(conn)
        } else {
            NewPostSignature {
                post_id,
                signature: image_signature.into(),
                words: signature_indexes.into(),
            }
            .insert_into(post_signature::table)
            .execute(conn)
        }
    });

    match transaction_result {
        Ok(_) => progress.increment(),
        Err(err) => error!("Unable to update post signature for post {post_id} for reason: {err}"),
    }
    Ok(())
}

/// Regenerates the thumbnail of post `post_id`. Designed to operate in a parallel iterator.
///
/// Unless `force` is set, a thumbnail that already exists on disk in the configured format is
/// kept and the post is counted as skipped. A database connection is only checked out for the
/// final update, never while decoding or encoding, because a connection held across image work
/// keeps the whole pool busy for as long as the slowest decode takes.
fn regenerate_thumbnail_in_parallel(
    state: &AppState,
    post_id: i64,
    mime_type: MimeType,
    recorded_thumbnail_size: i64,
    force: bool,
    progress: &ProgressReporter,
    skipped: &ProgressReporter,
    failed: &ProgressReporter,
) -> AdminResult<()> {
    admin::is_cancelled()?;

    let post_hash = PostHash::new(&state.config, post_id, None);
    if !force && let Some(thumbnail_size) = usable_thumbnail_size(&post_hash.generated_thumbnail_path()) {
        // The thumbnail is up to date, but the size cached in the database may not be,
        // so correct it while we have the file size at hand.
        if thumbnail_size != recorded_thumbnail_size {
            let mut conn = state.connection_pool.get_blocking()?;
            let update_result = diesel::update(post::table.find(post_id))
                .set(post::generated_thumbnail_size.eq(thumbnail_size))
                .execute(&mut conn);
            if let Err(err) = update_result {
                warn!("Cannot update cached thumbnail size for post {post_id}: {err}");
            }
        }
        skipped.increment();
        return Ok(());
    }

    let content_path = post_hash.content_path(mime_type);
    let thumbnail = match decode::representative_image(&state.config, &content_path, mime_type) {
        Ok(image) => thumbnail::create(&state.config, image, ThumbnailType::Post),
        Err(err) => {
            // Decoding is where FFmpeg can time out on a wedged video, so keep the post's
            // existing thumbnail and move on to the next one rather than aborting the run.
            error!("Cannot decode content for post {post_id} from {}: {err}", content_path.display());
            failed.increment();
            return Ok(());
        }
    };

    // Remove thumbnails left behind in the other format so that switching
    // thumbnails.format doesn't leave orphans in the data directory.
    if let Err(err) = filesystem::delete_post_thumbnails_all_formats(&post_hash, ThumbnailCategory::Generated) {
        warn!("Cannot remove old thumbnail for post {post_id}: {err}");
    }

    let mut conn = state.connection_pool.get_blocking()?;
    if let Err(err) = update::post::thumbnail(&mut conn, &post_hash, thumbnail, ThumbnailCategory::Generated) {
        error!("Cannot save thumbnail for post {post_id} for reason: {err}");
    } else {
        progress.increment();
    }
    Ok(())
}

/// Returns the size of the thumbnail at `path`, or `None` if it doesn't exist or is empty.
/// An empty file is treated as missing: it's what an interrupted write leaves behind and
/// it can't be served.
fn usable_thumbnail_size(path: &Path) -> Option<i64> {
    filesystem::file_size(path).ok().filter(|&size| size > 0)
}

/// Re-encodes image-type post content as JPEG XL and regenerates thumbnails.
///
/// Skips animated (GIF), video, and Flash posts. For each eligible post:
/// 1. Decodes the existing content file.
/// 2. Encodes to JXL and writes the new file.
/// 3. Removes the old content file.
/// 4. Updates `mime_type` and `checksum` in the database.
/// 5. Regenerates and saves the thumbnail.
pub fn convert_posts_to_jxl(state: &AppState, editor: &mut PostEditor) {
    input::user_input_loop(state, editor, |state: &AppState, editor: &mut PostEditor| {
        let post_ids = user_query(state, editor)?;

        let _timer = Timer::new("convert_posts_to_jxl");
        let converted = ProgressReporter::new(Level::INFO, "Posts converted to JXL", PRINT_INTERVAL);
        let skipped = ProgressReporter::new(Level::INFO, "Posts skipped", None);
        let failed = ProgressReporter::new(Level::WARN, "Posts failed", None);
        let metadata = post_phashes(state, &post_ids)?;
        metadata.into_par_iter().try_for_each(|(post_id, mime_type, existing_phash)| {
            convert_post_to_jxl_in_parallel(state, post_id, mime_type, existing_phash, &converted, &skipped, &failed)
        })?;
        Ok(())
    });
}

/// Converts a single post to JXL. Designed for use inside a parallel iterator.
///
/// No database connection is held while the post is decoded and re-encoded, which is by far
/// the slowest part of the task; one is checked out once there are results to store.
fn convert_post_to_jxl_in_parallel(
    state: &AppState,
    post_id: i64,
    mime_type: MimeType,
    existing_phash: Option<i64>,
    converted: &ProgressReporter,
    skipped: &ProgressReporter,
    failed: &ProgressReporter,
) -> AdminResult<()> {
    admin::is_cancelled()?;

    // Skip already-JXL posts.
    if mime_type == MimeType::Jxl {
        skipped.increment();
        return Ok(());
    }

    // Skip non-still-image types (animation, video, flash).
    if PostType::from(mime_type) != PostType::Image {
        info!("Post {post_id}: skipped — type is {:?} ({mime_type})", PostType::from(mime_type));
        skipped.increment();
        return Ok(());
    }

    // Skip formats not configured for conversion (already-compressed formats like
    // WebP usually grow when re-encoded as JXL).
    if !state.config.transcoding.converts_to_jxl(mime_type) {
        info!("Post {post_id}: skipped — {mime_type} is not listed in transcoding.image_formats");
        skipped.increment();
        return Ok(());
    }

    let post_hash = PostHash::new(&state.config, post_id, None);
    let old_content_path = post_hash.content_path(mime_type);

    // Skip animated WebP (maps to PostType::Image but is an animation).
    if mime_type == MimeType::Webp && transcode::webp_is_animated(&old_content_path) {
        info!("Post {post_id}: skipped — animated WebP");
        skipped.increment();
        return Ok(());
    }

    // Record original file size for the completion log.
    let orig_size = std::fs::metadata(&old_content_path)
        .map(|m| m.len())
        .unwrap_or(0);

    // Decode the original file.
    let decoded = match decode::image(&state.config, &old_content_path, mime_type) {
        Ok(img) => img,
        Err(err) => {
            error!(
                "Post {post_id}: failed — cannot decode {mime_type} content at {}: {err}",
                old_content_path.display()
            );
            failed.increment();
            return Ok(());
        }
    };

    // Encode to JXL using the quality configured under [transcoding].
    let jxl_bytes = match encode::to_jxl(&decoded, state.config.transcoding.image_quality) {
        Ok(bytes) => bytes,
        Err(err) => {
            error!("Post {post_id}: failed — JXL encode error: {err}");
            failed.increment();
            return Ok(());
        }
    };

    // Keep the original when conversion doesn't actually save space.
    if orig_size > 0 && jxl_bytes.len() as u64 >= orig_size {
        info!(
            "Post {post_id}: skipped — JXL would be {} B, original {mime_type} is {orig_size} B; keeping original",
            jxl_bytes.len()
        );
        skipped.increment();
        return Ok(());
    }

    // Write new JXL content file.
    let new_content_path = post_hash.content_path(MimeType::Jxl);
    if let Err(err) = filesystem::create_parent_directories(&new_content_path)
        .and_then(|_| std::fs::write(&new_content_path, &jxl_bytes).map_err(Into::into))
    {
        error!(
            "Post {post_id}: failed — cannot write JXL file to {}: {err}. \
             Check free disk space and data directory permissions.",
            new_content_path.display()
        );
        failed.increment();
        return Ok(());
    }

    // Compute new checksum.
    let (new_checksum, new_md5) = match hash::compute_checksums(&new_content_path) {
        Ok(cs) => cs,
        Err(err) => {
            error!("Post {post_id}: failed — cannot compute checksum: {err}");
            let _ = std::fs::remove_file(&new_content_path);
            failed.increment();
            return Ok(());
        }
    };

    // Pixel-identical duplicates stored in different formats encode to the same JXL
    // bytes, which would violate the unique checksum constraint. Detect this up front
    // and report the duplicate pair instead of failing on the database update.
    let mut conn = state.connection_pool.get_blocking()?;
    match post::table
        .select(post::id)
        .filter(post::checksum.eq(new_checksum.as_ref()))
        .filter(post::id.ne(post_id))
        .first::<i64>(&mut conn)
        .optional()
    {
        Ok(Some(duplicate_id)) => {
            warn!(
                "Post {post_id}: skipped — converting would produce content identical to post \
                 {duplicate_id} (pixel-perfect duplicate in a different format). Keeping the \
                 original file; consider merging these posts."
            );
            relate_duplicate_posts(&mut conn, post_id, duplicate_id);
            let _ = std::fs::remove_file(&new_content_path);
            skipped.increment();
            return Ok(());
        }
        Ok(None) => (),
        Err(err) => {
            error!("Post {post_id}: failed — duplicate check error: {err}");
            let _ = std::fs::remove_file(&new_content_path);
            failed.increment();
            return Ok(());
        }
    }

    // Compute the pHash from the already-decoded image when missing, so the pHash
    // backfill task doesn't have to decode this file a second time.
    let phash_value = existing_phash.unwrap_or_else(|| hash::compute_phash(&decoded));

    // Generate thumbnail. This consumes the decoded image, so it comes last.
    let thumb = thumbnail::create(&state.config, decoded, ThumbnailType::Post);

    // Persist everything atomically-ish: update DB then swap files.
    let db_result = conn.transaction(|conn| {
        diesel::update(post::table.find(post_id))
            .set((
                post::mime_type.eq(MimeType::Jxl),
                post::checksum.eq(new_checksum.as_ref()),
                post::checksum_md5.eq(new_md5.as_ref()),
                post::file_size.eq(jxl_bytes.len() as i64),
                post::phash.eq(phash_value),
            ))
            .execute(conn)
    });

    // An update that matched no rows means the post was deleted while it was being converted,
    // so the file just written belongs to nothing and has to go.
    if let Ok(0) = db_result {
        info!("Post {post_id}: skipped — deleted while it was being converted");
        let _ = std::fs::remove_file(&new_content_path);
        skipped.increment();
        return Ok(());
    }

    if let Err(err) = db_result {
        // The up-front duplicate check can race with another worker converting the
        // other half of a duplicate pair, so a unique violation here still means
        // "pixel-perfect duplicate", not a real failure.
        if let diesel::result::Error::DatabaseError(diesel::result::DatabaseErrorKind::UniqueViolation, _) = err {
            warn!(
                "Post {post_id}: skipped — converted JXL is byte-identical to another post's \
                 content (pixel-perfect duplicate). Keeping the original file; consider \
                 merging these posts."
            );
            // Identify the post that owns the conflicting checksum to record the pair.
            match post::table
                .select(post::id)
                .filter(post::checksum.eq(new_checksum.as_ref()))
                .filter(post::id.ne(post_id))
                .first::<i64>(&mut conn)
                .optional()
            {
                Ok(Some(duplicate_id)) => relate_duplicate_posts(&mut conn, post_id, duplicate_id),
                Ok(None) => (),
                Err(query_err) => {
                    warn!("Post {post_id}: could not identify the duplicate post: {query_err}");
                }
            }
            skipped.increment();
        } else {
            error!("Post {post_id}: failed — database update error: {err}");
            failed.increment();
        }
        let _ = std::fs::remove_file(&new_content_path);
        return Ok(());
    }

    // Remove old content file.
    if let Err(err) = std::fs::remove_file(&old_content_path) {
        warn!("Post {post_id}: converted but could not remove old {mime_type} file: {err}");
    }

    // Regenerate thumbnail (delete old format variants first).
    if let Err(err) = filesystem::delete_post_thumbnails_all_formats(&post_hash, ThumbnailCategory::Generated) {
        warn!("Post {post_id}: converted but could not remove old thumbnail: {err}");
    }
    if let Err(err) = update::post::thumbnail(&mut conn, &post_hash, thumb, ThumbnailCategory::Generated) {
        warn!("Post {post_id}: converted but thumbnail regeneration failed: {err}");
    }

    let new_size = jxl_bytes.len() as u64;
    let ratio = if orig_size > 0 { new_size * 100 / orig_size } else { 0 };
    info!(
        "Post {post_id}: converted {mime_type} → JXL  \
         ({orig_size} B → {new_size} B, {ratio}% of original)"
    );
    converted.increment();
    Ok(())
}

/// Computes and stores perceptual hashes for posts that do not yet have one.
///
/// Skips posts whose `phash` column is already set.  Safe to run multiple times.
pub fn compute_phash(state: &AppState, editor: &mut PostEditor) {
    compute_phash_impl(state, editor, false);
}

/// Recomputes the pHash of every selected post, replacing hashes that already exist.
///
/// Useful when the hash is derived differently than it was, or to make a library consistent
/// after some posts were hashed from their original and others fell back to a thumbnail.
pub fn recalculate_phash_total(state: &AppState, editor: &mut PostEditor) {
    compute_phash_impl(state, editor, true);
}

fn compute_phash_impl(state: &AppState, editor: &mut PostEditor, force: bool) {
    input::user_input_loop(state, editor, |state: &AppState, editor: &mut PostEditor| {
        let post_ids = user_query(state, editor)?;

        let _timer = Timer::new("compute_phash");
        let progress = ProgressReporter::new(Level::INFO, "pHash computed", PRINT_INTERVAL);
        let skipped = ProgressReporter::new(Level::INFO, "Posts skipped (pHash already set)", None);
        let targets = if force {
            post_mime_types(state, &post_ids)?
        } else {
            posts_missing_phash(state, &post_ids, &skipped)?
        };

        // Deliberately serial. Decoding holds a whole image in memory, and the peak for one
        // large post is already large enough that doing several at once is what runs the
        // machine out of memory. Each post here is decoded, hashed, written and freed before
        // the next one is touched, so the ceiling is one image rather than one per thread.
        for (post_id, mime_type) in targets {
            compute_phash_for_post(state, post_id, mime_type, &progress)?;
        }
        Ok(())
    });
}

/// Computes and stores the pHash for a single post.  Designed for use in a parallel iterator.
///
/// A database connection is checked out only for the final update. Decoding a post can take
/// seconds, and a connection held for that long by every worker leaves the pool with nothing
/// to hand out, so the checkout eventually fails and aborts the task.
fn compute_phash_for_post(
    state: &AppState,
    post_id: i64,
    mime_type: MimeType,
    progress: &ProgressReporter,
) -> AdminResult<()> {
    admin::is_cancelled()?;

    let post_hash = PostHash::new(&state.config, post_id, None);
    let content_path = post_hash.content_path(mime_type);

    // Decoding can abort the process outright rather than returning an error, by overflowing
    // the worker's stack. Naming the post first is the only way to learn which file did it,
    // since an abort leaves nothing else behind.
    debug!("Computing pHash for post {post_id} from {}", content_path.display());

    let image = match decode::representative_image(&state.config, &content_path, mime_type) {
        Ok(img) => img,
        // Fall back to the generated thumbnail. compute_phash downscales to 32x32 anyway,
        // so a thumbnail-derived hash is nearly identical to one from the original.
        Err(err) => match decode_generated_thumbnail(state, post_id) {
            Ok(img) => {
                warn!(
                    "Post {post_id}: content at {} undecodable ({err}); computing pHash from generated thumbnail",
                    content_path.display()
                );
                img
            }
            Err(thumbnail_err) => {
                error!(
                    "Cannot compute pHash for post {post_id}: content at {} undecodable ({err}) \
                     and thumbnail fallback failed ({thumbnail_err}). Post will be excluded from \
                     similar: searches until its pHash is computed.",
                    content_path.display()
                );
                return Ok(());
            }
        },
    };

    let phash_value = hash::compute_phash(&image);

    // The hash is 8 bytes; the image it came from may be hundreds of megabytes. Free it
    // before taking a connection so the two are never held at the same time.
    drop(image);

    let mut conn = state.connection_pool.get_blocking()?;
    match diesel::update(post::table.find(post_id))
        .set(post::phash.eq(phash_value))
        .execute(&mut conn)
    {
        Ok(_) => progress.increment(),
        Err(err) => error!("pHash update failed for post {post_id}: {err}"),
    }
    Ok(())
}

/// Records a bidirectional relation between two posts discovered to be pixel-perfect
/// duplicates, so the pair remains visible in the UI for later review or merging.
/// Does nothing if the posts are already related.
fn relate_duplicate_posts(conn: &mut PgConnection, post_id: i64, duplicate_id: i64) {
    let already_related: bool = match diesel::select(exists(
        post_relation::table
            .filter(post_relation::parent_id.eq(post_id))
            .filter(post_relation::child_id.eq(duplicate_id)),
    ))
    .first(conn)
    {
        Ok(related) => related,
        Err(err) => {
            warn!("Post {post_id}: could not check for existing relation with duplicate post {duplicate_id}: {err}");
            return;
        }
    };
    if already_related {
        return;
    }

    match update::post::add_relations(conn, post_id, &[duplicate_id]) {
        Ok(()) => info!("Post {post_id}: created relation with duplicate post {duplicate_id}"),
        // A parallel worker converting the other half of the pair may have just inserted it.
        Err(err) => warn!("Post {post_id}: could not create relation with duplicate post {duplicate_id}: {err}"),
    }
}

/// Merges pairs of related posts whose content is the same image.
///
/// Candidate pairs come from existing post relations (such as those created by the
/// convert_posts_to_jxl task when it detects duplicates). The relation alone is not
/// proof — users can create relations manually — so each pair is verified by decoding
/// both files; related posts that are not true duplicates are left untouched.
///
/// Verification accepts a pair on any of three grounds, strongest first: the decoded pixels
/// are byte-identical; or re-encoding the non-JXL side reproduces the JXL side's file exactly,
/// which is the same test that discovered the pair; or the pixels differ by no more than
/// [`MAX_CHANNEL_DIFF`] and [`MAX_MEAN_DIFF`]. The last two exist because a post converted to
/// JXL has been through a lossy encode and no longer decodes back to the bytes of the original
/// it was made from, so a byte comparison alone rejects every pair the converter records. The
/// grounds a merge was accepted on are named in its log line.
///
/// Merge policy: the post with the lower ID survives, and the higher-resolution content
/// file is kept — with JXL preferred on equal resolution, and the smaller file preferred
/// when the formats match too. Tags, pools, scores, favorites, features,
/// comments, descriptions, and relations are merged into the surviving post via the
/// same logic as the post merge API, including a merge snapshot for auditing.
pub fn merge_duplicate_posts(state: &AppState, editor: &mut PostEditor) {
    input::user_input_loop(state, editor, |state: &AppState, editor: &mut PostEditor| {
        let post_ids = user_query(state, editor)?;
        let selected: HashSet<i64> = post_ids.into_iter().collect();

        let _timer = Timer::new("merge_duplicate_posts");
        let merged = ProgressReporter::new(Level::INFO, "Duplicate pairs merged", PRINT_INTERVAL);
        let skipped = ProgressReporter::new(Level::INFO, "Related pairs skipped (not duplicates)", None);
        let failed = ProgressReporter::new(Level::WARN, "Merges failed", None);

        // Relations are stored bidirectionally; parent_id < child_id picks each pair once.
        let pairs: Vec<(i64, i64)> = post_relation::table
            .select((post_relation::parent_id, post_relation::child_id))
            .filter(post_relation::parent_id.lt(post_relation::child_id))
            .load(&mut state.connection_pool.get_blocking()?)?;
        info!("Examining {} related post pairs", pairs.len());

        // Merges mutate many shared tables and can cascade into other pairs,
        // so pairs are processed sequentially.
        for (merge_to_id, absorbed_id) in pairs {
            admin::is_cancelled()?;
            if !selected.contains(&merge_to_id) || !selected.contains(&absorbed_id) {
                continue;
            }
            merge_pair_if_duplicate(state, merge_to_id, absorbed_id, &merged, &skipped, &failed);
        }

        if !state.config.delete_source_files {
            info!(
                "delete_source_files is disabled, so absorbed posts' files were left on disk. \
                 Enable it in config.toml for merges to free disk space."
            );
        }
        Ok(())
    });
}

/// Largest per-channel difference tolerated when a pair can only be accepted on tolerance.
///
/// A JXL written by convert_posts_to_jxl is always lossy: `jpeg_quality_to_distance` never
/// returns a distance of 0, and the default quality of 90 maps to a butteraugli distance of
/// 1.0. Individual pixels around sharp edges can therefore drift a long way from the original
/// even though the two files came from the same source image, which is what this bound allows
/// for. It is deliberately loose because it is not the discriminating test — [`MAX_MEAN_DIFF`]
/// is.
const MAX_CHANNEL_DIFF: u8 = 48;

/// Largest mean per-channel difference tolerated when a pair can only be accepted on tolerance.
///
/// This is what actually separates a lossy copy of an image from a different image: a copy
/// stays well below one level on average no matter how badly a handful of pixels ring, while
/// two genuinely different images average several levels apart even when they look alike.
const MAX_MEAN_DIFF: f64 = 1.0;

/// Returns the largest and the mean per-channel absolute difference between two images of
/// equal dimensions, over RGBA. A result of `(0, 0.0)` means the two are byte-identical.
fn pixel_difference(left: &RgbaImage, right: &RgbaImage) -> (u8, f64) {
    let (left, right) = (left.as_raw(), right.as_raw());
    let mut max_diff = 0;
    let mut total_diff = 0u64;
    for (left_channel, right_channel) in left.iter().zip(right) {
        let diff = left_channel.abs_diff(*right_channel);
        max_diff = max_diff.max(diff);
        total_diff += u64::from(diff);
    }
    let mean_diff = if left.is_empty() {
        0.0
    } else {
        total_diff as f64 / left.len() as f64
    };
    (max_diff, mean_diff)
}

/// Reproduces the test that made convert_posts_to_jxl record the pair in the first place:
/// encoding the non-JXL side at the configured quality has to yield the JXL side's file byte
/// for byte. That is exact rather than approximate, and it holds however lossy the conversion
/// was, so it is tried before falling back to a tolerance.
///
/// Only meaningful when exactly one side of the pair is stored as JXL; with both or neither
/// there is no lossy hop to reproduce. It also fails, correctly but unhelpfully, if
/// `transcoding.image_quality` has been changed or libjxl has been updated since the JXL was
/// written, which is what the tolerance fallback exists for.
fn reencodes_to_jxl_file(
    state: &AppState,
    left: (MimeType, &Path, &DynamicImage),
    right: (MimeType, &Path, &DynamicImage),
) -> bool {
    let (jxl_path, source_image) = match (left.0 == MimeType::Jxl, right.0 == MimeType::Jxl) {
        (true, false) => (left.1, right.2),
        (false, true) => (right.1, left.2),
        _ => return false,
    };

    let reencoded = match encode::to_jxl(source_image, state.config.transcoding.image_quality) {
        Ok(bytes) => bytes,
        Err(err) => {
            debug!("Could not re-encode content for comparison against {}: {err}", jxl_path.display());
            return false;
        }
    };
    match std::fs::read(jxl_path) {
        Ok(stored) => stored == reencoded,
        Err(err) => {
            debug!("Could not read {} for comparison: {err}", jxl_path.display());
            false
        }
    }
}

/// Verifies that a candidate pair really is the same image and merges `absorbed_id` into
/// `merge_to_id` if so. `merge_to_id` must be the lower ID of the pair.
fn merge_pair_if_duplicate(
    state: &AppState,
    merge_to_id: i64,
    absorbed_id: i64,
    merged: &ProgressReporter,
    skipped: &ProgressReporter,
    failed: &ProgressReporter,
) {
    let mut conn = match state.connection_pool.get_blocking() {
        Ok(conn) => conn,
        Err(err) => {
            error!("Cannot merge posts {merge_to_id} and {absorbed_id}: could not get a database connection: {err}");
            failed.increment();
            return;
        }
    };

    let load_result = post::table
        .find(merge_to_id)
        .select(Post::as_select())
        .first(&mut conn)
        .optional()
        .and_then(|merge_to| {
            post::table
                .find(absorbed_id)
                .select(Post::as_select())
                .first(&mut conn)
                .optional()
                .map(|absorbed| merge_to.zip(absorbed))
        });
    let (merge_to, absorbed) = match load_result {
        Ok(Some(posts)) => posts,
        // One of the posts no longer exists, e.g. it was absorbed by an earlier merge.
        Ok(None) => {
            info!("Posts {merge_to_id} and {absorbed_id}: skipped — one of them no longer exists");
            return;
        }
        Err(err) => {
            error!("Cannot retrieve posts {merge_to_id} and {absorbed_id}: {err}");
            failed.increment();
            return;
        }
    };

    // Pixel comparison of a single frame only proves identity for still images.
    if merge_to.type_ != PostType::Image || absorbed.type_ != PostType::Image {
        info!("Posts {merge_to_id} and {absorbed_id}: skipped — related pair is not a pair of still images");
        skipped.increment();
        return;
    }

    let merge_to_path = PostHash::new(&state.config, merge_to_id, None).content_path(merge_to.mime_type);
    let absorbed_path = PostHash::new(&state.config, absorbed_id, None).content_path(absorbed.mime_type);
    let merge_to_image = match decode::image(&state.config, &merge_to_path, merge_to.mime_type) {
        Ok(image) => image,
        Err(err) => {
            error!("Cannot decode content for post {merge_to_id} from {}: {err}", merge_to_path.display());
            failed.increment();
            return;
        }
    };
    let absorbed_image = match decode::image(&state.config, &absorbed_path, absorbed.mime_type) {
        Ok(image) => image,
        Err(err) => {
            error!("Cannot decode content for post {absorbed_id} from {}: {err}", absorbed_path.display());
            failed.increment();
            return;
        }
    };

    if merge_to_image.dimensions() != absorbed_image.dimensions() {
        let (merge_to_width, merge_to_height) = merge_to_image.dimensions();
        let (absorbed_width, absorbed_height) = absorbed_image.dimensions();
        info!(
            "Posts {merge_to_id} and {absorbed_id}: skipped — contents differ in size \
             ({merge_to_width}x{merge_to_height} vs {absorbed_width}x{absorbed_height})"
        );
        skipped.increment();
        return;
    }

    // Scoped so the two RGBA copies are freed before the re-encode below, which needs a
    // large buffer of its own.
    let (max_diff, mean_diff) = {
        let merge_to_rgba = merge_to_image.to_rgba8();
        let absorbed_rgba = absorbed_image.to_rgba8();
        pixel_difference(&merge_to_rgba, &absorbed_rgba)
    };

    // Three ways to accept a pair, strongest evidence first. Exact equality only holds while
    // both files are still in the format they were uploaded in; as soon as one side has been
    // converted to JXL its pixels have been through a lossy hop and can never match the other
    // side's byte for byte, which is the case for every pair convert_posts_to_jxl records.
    let evidence = if max_diff == 0 {
        String::from("pixels are identical")
    } else if reencodes_to_jxl_file(
        state,
        (merge_to.mime_type, merge_to_path.as_path(), &merge_to_image),
        (absorbed.mime_type, absorbed_path.as_path(), &absorbed_image),
    ) {
        format!(
            "re-encoding reproduces the JXL file byte for byte \
             (max channel diff {max_diff}, mean {mean_diff:.4})"
        )
    } else if max_diff <= MAX_CHANNEL_DIFF && mean_diff <= MAX_MEAN_DIFF {
        format!("pixels match within the lossy-JXL tolerance (max channel diff {max_diff}, mean {mean_diff:.4})")
    } else {
        info!(
            "Posts {merge_to_id} and {absorbed_id}: skipped — contents are not the same image \
             (max channel diff {max_diff}, mean {mean_diff:.4}; tolerated up to {MAX_CHANNEL_DIFF} \
             and {MAX_MEAN_DIFF:.4})"
        );
        skipped.increment();
        return;
    };

    // Keep the higher-resolution file; on equal resolution prefer JXL, then the smaller file.
    // Verification requires the two to have the same dimensions today, so the tiebreakers are
    // what actually decide; the resolution comparison is what should hold first if the duplicate
    // check is ever relaxed to accept content that isn't the same size. Dimensions come from the
    // decoded images rather than the database so a stale width/height can't pick the wrong file.
    let absorbed_pixels = u64::from(absorbed_image.width()) * u64::from(absorbed_image.height());
    let merge_to_pixels = u64::from(merge_to_image.width()) * u64::from(merge_to_image.height());
    let keep_absorbed_content = match absorbed_pixels.cmp(&merge_to_pixels) {
        Ordering::Greater => true,
        Ordering::Less => false,
        Ordering::Equal => match (absorbed.mime_type == MimeType::Jxl, merge_to.mime_type == MimeType::Jxl) {
            (true, false) => true,
            (false, true) => false,
            // Both JXL, or neither: fall back to the smaller file.
            _ => absorbed.file_size < merge_to.file_size,
        },
    };

    let merge_result: ApiResult<()> = conn.transaction(|conn| {
        update::post::merge(conn, &state.config, &absorbed, &merge_to, keep_absorbed_content)?;
        snapshot::post::merge_snapshot(conn, admin::client(), absorbed_id, merge_to_id)?;
        Ok(())
    });
    match merge_result {
        Ok(()) => {
            let (kept_mime, kept_size, kept_pixels) = if keep_absorbed_content {
                (absorbed.mime_type, absorbed.file_size, absorbed_pixels)
            } else {
                (merge_to.mime_type, merge_to.file_size, merge_to_pixels)
            };
            info!(
                "Merged post {absorbed_id} into post {merge_to_id} \
                 (kept {kept_mime} content, {kept_pixels} px, {kept_size} B; {evidence})"
            );
            merged.increment();
        }
        Err(err) => {
            error!("Failed to merge post {absorbed_id} into post {merge_to_id}: {err}");
            failed.increment();
        }
    }
}

/// pHash groups with more posts than this are skipped rather than merged. Many posts sharing one
/// 64-bit hash usually means a low-detail kind of image (blank pages, solid fills, plain text)
/// whose hashes collide, not reposts of the same picture.
const MAX_PHASH_GROUP_SIZE: usize = 20;

/// Maximum relative difference between two posts' aspect ratios for them to count as the same
/// picture. pHash squashes every image to 32×32, so on its own it can't tell a crop or a
/// stretched copy from the original.
const ASPECT_RATIO_TOLERANCE: f64 = 0.02;

/// Merges still-image posts that share the exact same pHash.
///
/// Meant to run after merge_duplicate_posts. That task only merges verified pairs of equal size; this
/// one also catches the same picture saved at another resolution or quality. An equal pHash is
/// strong but not conclusive evidence, so posts are only merged when both are still images with
/// matching aspect ratios, and groups larger than [`MAX_PHASH_GROUP_SIZE`] are skipped.
///
/// Merge policy: in each group the post with the highest resolution survives; on equal
/// resolution JXL is preferred, then the smaller file, then the lower ID. Every other post in
/// the group is merged into the survivor via the same logic as the post merge API, including a
/// merge snapshot for auditing. The survivor keeps its own content file.
pub fn merge_duplicate_phash_posts(state: &AppState, editor: &mut PostEditor) {
    input::user_input_loop(state, editor, |state: &AppState, editor: &mut PostEditor| {
        let post_ids = user_query(state, editor)?;
        let selected: HashSet<i64> = post_ids.into_iter().collect();

        let _timer = Timer::new("merge_duplicate_phash_posts");
        let merged = ProgressReporter::new(Level::INFO, "Posts merged", PRINT_INTERVAL);
        let mismatched = ProgressReporter::new(Level::INFO, "Posts skipped (aspect ratio differs from survivor)", None);
        let oversized = ProgressReporter::new(Level::INFO, "pHash groups skipped (too many posts)", None);
        let failed = ProgressReporter::new(Level::WARN, "Merges failed", None);

        let groups = phash_groups(state)?;
        info!("Examining {} groups of image posts sharing a pHash", groups.len());

        // Merges mutate many shared tables, so groups are processed sequentially.
        for group in groups {
            admin::is_cancelled()?;
            let group: Vec<Post> = group.into_iter().filter(|post| selected.contains(&post.id)).collect();
            if group.len() < 2 {
                continue;
            }
            if group.len() > MAX_PHASH_GROUP_SIZE {
                warn!(
                    "Skipped {} posts sharing pHash {:016x} (first post {}): too many to be copies of one picture",
                    group.len(),
                    group[0].phash.unwrap_or_default(),
                    group[0].id,
                );
                oversized.increment();
                continue;
            }
            merge_phash_group(state, group, &merged, &mismatched, &failed)?;
        }

        if !state.config.delete_source_files {
            info!(
                "delete_source_files is disabled, so absorbed posts' files were left on disk. \
                 Enable it in config.toml for merges to free disk space."
            );
        }
        Ok(())
    });
}

/// Returns every still-image post whose pHash is shared with at least one other still image,
/// grouped by pHash.
fn phash_groups(state: &AppState) -> AdminResult<Vec<Vec<Post>>> {
    let mut conn = state.connection_pool.get_blocking()?;
    let shared_phashes: Vec<Option<i64>> = post::table
        .select(post::phash)
        .filter(post::phash.is_not_null())
        .filter(post::type_.eq(PostType::Image))
        .group_by(post::phash)
        .having(count_star().gt(1))
        .load(&mut conn)?;
    let shared_phashes: Vec<i64> = shared_phashes.into_iter().flatten().collect();

    let mut groups: Vec<Vec<Post>> = Vec::new();
    for chunk in shared_phashes.chunks(METADATA_CHUNK_SIZE) {
        admin::is_cancelled()?;

        let posts: Vec<Post> = post::table
            .select(Post::as_select())
            .filter(post::phash.eq_any(chunk))
            .filter(post::type_.eq(PostType::Image))
            .order((post::phash, post::id))
            .load(&mut conn)?;
        for post in posts {
            match groups.last_mut() {
                Some(group) if group[0].phash == post.phash => group.push(post),
                _ => groups.push(vec![post]),
            }
        }
    }
    Ok(groups)
}

/// Merges every post of a pHash `group` into the group's preferred post.
fn merge_phash_group(
    state: &AppState,
    mut group: Vec<Post>,
    merged: &ProgressReporter,
    mismatched: &ProgressReporter,
    failed: &ProgressReporter,
) -> AdminResult<()> {
    group.sort_by(phash_merge_preference);
    let mut group = group.into_iter();
    let Some(survivor) = group.next() else {
        return Ok(());
    };

    for absorbed in group {
        admin::is_cancelled()?;
        if !aspect_ratios_match(&survivor, &absorbed) {
            info!(
                "Posts {} ({}x{}) and {} ({}x{}): skipped — same pHash but different aspect ratio",
                survivor.id, survivor.width, survivor.height, absorbed.id, absorbed.width, absorbed.height,
            );
            mismatched.increment();
            continue;
        }
        merge_into_phash_survivor(state, survivor.id, &absorbed, merged, failed);
    }
    Ok(())
}

/// Merges `absorbed` into the post `survivor_id`, keeping the survivor's content.
fn merge_into_phash_survivor(
    state: &AppState,
    survivor_id: i64,
    absorbed: &Post,
    merged: &ProgressReporter,
    failed: &ProgressReporter,
) {
    let absorbed_id = absorbed.id;
    let mut conn = match state.connection_pool.get_blocking() {
        Ok(conn) => conn,
        Err(err) => {
            error!(
                "Cannot merge post {absorbed_id} into post {survivor_id}: could not get a database connection: {err}"
            );
            failed.increment();
            return;
        }
    };

    let merge_result: ApiResult<Post> = conn.transaction(|conn| {
        // Reloaded on every merge: an earlier merge in the same group changed the survivor's
        // description, and merging from a stale copy would drop what it added.
        let survivor: Post = post::table.find(survivor_id).select(Post::as_select()).first(conn)?;
        update::post::merge(conn, &state.config, absorbed, &survivor, false)?;
        snapshot::post::merge_snapshot(conn, admin::client(), absorbed_id, survivor_id)?;
        Ok(survivor)
    });
    match merge_result {
        Ok(survivor) => {
            info!(
                "Merged post {absorbed_id} ({}, {}x{}, {} B) into post {survivor_id} ({}, {}x{}, {} B)",
                absorbed.mime_type,
                absorbed.width,
                absorbed.height,
                absorbed.file_size,
                survivor.mime_type,
                survivor.width,
                survivor.height,
                survivor.file_size,
            );
            merged.increment();
        }
        Err(err) => {
            error!("Failed to merge post {absorbed_id} into post {survivor_id}: {err}");
            failed.increment();
        }
    }
}

/// Orders posts so the one that should survive a pHash merge comes first: highest resolution,
/// then JXL, then the smaller file, then the lower ID.
fn phash_merge_preference(a: &Post, b: &Post) -> Ordering {
    let pixel_count = |post: &Post| i64::from(post.width) * i64::from(post.height);
    let is_jxl = |post: &Post| post.mime_type == MimeType::Jxl;
    pixel_count(b)
        .cmp(&pixel_count(a))
        .then_with(|| is_jxl(b).cmp(&is_jxl(a)))
        .then_with(|| a.file_size.cmp(&b.file_size))
        .then_with(|| a.id.cmp(&b.id))
}

/// Returns whether two posts' aspect ratios are within [`ASPECT_RATIO_TOLERANCE`] of each other.
/// Posts with unknown (non-positive) dimensions never match.
fn aspect_ratios_match(a: &Post, b: &Post) -> bool {
    if a.width <= 0 || a.height <= 0 || b.width <= 0 || b.height <= 0 {
        return false;
    }
    let ratio_a = f64::from(a.width) / f64::from(a.height);
    let ratio_b = f64::from(b.width) / f64::from(b.height);
    (ratio_a - ratio_b).abs() <= ASPECT_RATIO_TOLERANCE * ratio_a.max(ratio_b)
}

/// Decodes a post's generated thumbnail. Thumbnails on disk may predate a thumbnail
/// format config change, so the configured format is tried first and then the other
/// known format.
fn decode_generated_thumbnail(state: &AppState, post_id: i64) -> ApiResult<DynamicImage> {
    let post_hash = PostHash::new(&state.config, post_id, None);
    let (first, second) = match state.config.thumbnails.format {
        ThumbnailFormat::Jpeg => (("jpg", MimeType::Jpeg), ("jxl", MimeType::Jxl)),
        ThumbnailFormat::Jxl => (("jxl", MimeType::Jxl), ("jpg", MimeType::Jpeg)),
    };
    decode::image(&state.config, &post_hash.generated_thumbnail_path_with_ext(first.0), first.1)
        .or_else(|_| decode::image(&state.config, &post_hash.generated_thumbnail_path_with_ext(second.0), second.1))
}

/// Number of post IDs per bulk metadata query.
const METADATA_CHUNK_SIZE: usize = 10_000;

/// Loads metadata for `post_ids` in chunks, using a single database connection.
///
/// Tasks fetch what they need from the database up front so that their parallel workers don't
/// have to hold a connection while decoding, hashing, or encoding a file. A connection held
/// across that kind of work is a connection no other worker can use, which drains the pool and
/// eventually fails the task with a connection error. Rows are returned in ID order, which is
/// also the order the data directory is laid out in.
///
/// Posts deleted between the selection query and this one are simply absent from the result.
fn load_metadata_in_chunks<T, F>(state: &AppState, post_ids: &[i64], mut load_chunk: F) -> AdminResult<Vec<T>>
where
    F: FnMut(&mut PgConnection, &[i64]) -> QueryResult<Vec<T>>,
{
    let mut conn = state.connection_pool.get_blocking()?;
    let mut metadata = Vec::with_capacity(post_ids.len());
    for chunk in post_ids.chunks(METADATA_CHUNK_SIZE) {
        admin::is_cancelled()?;

        metadata.extend(load_chunk(&mut conn, chunk)?);
    }
    Ok(metadata)
}

/// Returns the `(id, mime_type)` of every post in `post_ids`.
fn post_mime_types(state: &AppState, post_ids: &[i64]) -> AdminResult<Vec<(i64, MimeType)>> {
    load_metadata_in_chunks(state, post_ids, |conn, chunk| {
        post::table
            .select((post::id, post::mime_type))
            .filter(post::id.eq_any(chunk))
            .order(post::id)
            .load(conn)
    })
}

/// Returns the `(id, mime_type, checksum)` of every post in `post_ids`.
fn post_checksums(state: &AppState, post_ids: &[i64]) -> AdminResult<Vec<(i64, MimeType, Checksum)>> {
    load_metadata_in_chunks(state, post_ids, |conn, chunk| {
        post::table
            .select((post::id, post::mime_type, post::checksum))
            .filter(post::id.eq_any(chunk))
            .order(post::id)
            .load(conn)
    })
}

/// Returns the `(id, mime_type, phash)` of every post in `post_ids`.
fn post_phashes(state: &AppState, post_ids: &[i64]) -> AdminResult<Vec<(i64, MimeType, Option<i64>)>> {
    load_metadata_in_chunks(state, post_ids, |conn, chunk| {
        post::table
            .select((post::id, post::mime_type, post::phash))
            .filter(post::id.eq_any(chunk))
            .order(post::id)
            .load(conn)
    })
}

/// Returns the `(id, mime_type)` of every post in `post_ids` that has no pHash yet,
/// counting the posts that already have one as skipped.
fn posts_missing_phash(
    state: &AppState,
    post_ids: &[i64],
    skipped: &ProgressReporter,
) -> AdminResult<Vec<(i64, MimeType)>> {
    let mut targets = Vec::new();
    for (post_id, mime_type, phash) in post_phashes(state, post_ids)? {
        if phash.is_some() {
            skipped.increment();
        } else {
            targets.push((post_id, mime_type));
        }
    }
    Ok(targets)
}

/// Returns the `(id, mime_type, generated_thumbnail_size)` of every post in `post_ids`.
fn thumbnail_metadata(state: &AppState, post_ids: &[i64]) -> AdminResult<Vec<(i64, MimeType, i64)>> {
    load_metadata_in_chunks(state, post_ids, |conn, chunk| {
        post::table
            .select((post::id, post::mime_type, post::generated_thumbnail_size))
            .filter(post::id.eq_any(chunk))
            .order(post::id)
            .load(conn)
    })
}

fn user_query(state: &AppState, editor: &mut PostEditor) -> AdminResult<Vec<i64>> {
    loop {
        let Ctx(ctx, _) = state.clone().make_context(admin::client());
        let user_input =
            input::read("Select posts (leave blank to select all, enter \"done\" when finished): ", editor)?;
        match QueryBuilder::new_with_anonymous_token(&ctx, &user_input, Token::Tag) {
            Err(err) => error!("Could not parse query for reason: {err}"),
            Ok(mut builder) => {
                let mut conn = state.connection_pool.get_blocking()?;
                let post_ids = conn.transaction(|conn| builder.load(conn))?;
                info!("Found {} posts", post_ids.len());
                return Ok(post_ids);
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::{
        MAX_CHANNEL_DIFF, MAX_MEAN_DIFF, aspect_ratios_match, merge_duplicate_phash_posts, merge_duplicate_posts,
        phash_merge_preference, pixel_difference,
    };
    use crate::admin::{self, AdminResult};
    use crate::content::hash::PostHash;
    use crate::content::{decode, encode};
    use crate::model::enums::{MimeType, PostType};
    use crate::model::post::Post;
    use crate::schema::{post, post_relation};
    use crate::test::*;
    use diesel::dsl::exists;
    use diesel::{ExpressionMethods, QueryDsl, RunQueryDsl, SelectableHelper};
    use image::{DynamicImage, Rgb, RgbImage, RgbaImage};
    use serial_test::{parallel, serial};
    use std::cmp::Ordering;

    const WIDTH: u32 = 8;
    const HEIGHT: u32 = 8;
    const CHANNELS: usize = (WIDTH * HEIGHT * 4) as usize;

    fn load_post(post_id: i64) -> AdminResult<Post> {
        Ok(post::table
            .find(post_id)
            .select(Post::as_select())
            .first(&mut get_connection()?)?)
    }

    fn variant(base: &Post, id: i64, width: i32, height: i32, mime_type: MimeType, file_size: i64) -> Post {
        let mut post = base.clone();
        post.id = id;
        post.width = width;
        post.height = height;
        post.mime_type = mime_type;
        post.file_size = file_size;
        post
    }

    #[test]
    #[parallel]
    fn phash_survivor_preference() -> AdminResult<()> {
        let base = load_post(1)?;
        let big_png = variant(&base, 10, 2000, 1000, MimeType::Png, 9000);
        let small_jxl = variant(&base, 11, 1000, 500, MimeType::Jxl, 10);
        let jxl = variant(&base, 12, 2000, 1000, MimeType::Jxl, 9500);
        let small_png = variant(&base, 13, 2000, 1000, MimeType::Png, 8000);
        let small_png_newer = variant(&base, 14, 2000, 1000, MimeType::Png, 8000);

        // Resolution beats format and size.
        assert_eq!(phash_merge_preference(&big_png, &small_jxl), Ordering::Less);
        // On equal resolution JXL beats a smaller file.
        assert_eq!(phash_merge_preference(&jxl, &small_png), Ordering::Less);
        // Same resolution and format: smaller file, then lower ID.
        assert_eq!(phash_merge_preference(&small_png, &big_png), Ordering::Less);
        assert_eq!(phash_merge_preference(&small_png, &small_png_newer), Ordering::Less);

        let mut group = vec![small_png_newer, small_jxl, small_png, big_png, jxl];
        group.sort_by(phash_merge_preference);
        let order: Vec<i64> = group.iter().map(|post| post.id).collect();
        assert_eq!(order, [12, 13, 14, 10, 11]);
        Ok(())
    }

    #[test]
    #[parallel]
    fn phash_aspect_ratio_guard() -> AdminResult<()> {
        let base = load_post(1)?;
        let original = variant(&base, 10, 1920, 1080, MimeType::Png, 1);
        assert!(aspect_ratios_match(&original, &variant(&base, 11, 1280, 720, MimeType::Png, 1)));
        // Rounding in a downscale shifts the ratio slightly.
        assert!(aspect_ratios_match(&original, &variant(&base, 12, 1279, 720, MimeType::Png, 1)));
        assert!(!aspect_ratios_match(&original, &variant(&base, 13, 1080, 1080, MimeType::Png, 1)));
        assert!(!aspect_ratios_match(&original, &variant(&base, 14, 0, 0, MimeType::Png, 1)));
        Ok(())
    }

    #[test]
    #[serial]
    fn merge_posts_sharing_phash() -> AdminResult<()> {
        const PHASH: i64 = 0x0123_4567_89ab_cdef;
        let state = get_state();
        let mut conn = get_connection()?;

        // Post 3 (BMP, 11146x7479) is the largest, so it survives. Post 4 becomes a downscaled
        // copy of it, post 1 (1000x2000) is a different shape, and post 2 is an animation.
        diesel::update(post::table.filter(post::id.eq_any([1, 2, 3, 4])))
            .set(post::phash.eq(PHASH))
            .execute(&mut conn)?;
        diesel::update(post::table.find(4))
            .set((post::width.eq(2229), post::height.eq(1496)))
            .execute(&mut conn)?;
        let survivor = load_post(3)?;
        let absorbed_description = load_post(4)?.description;

        merge_duplicate_phash_posts(&state, &mut admin::mock_editor());

        let post_exists = |post_id: i64| -> AdminResult<bool> {
            Ok(diesel::select(exists(post::table.find(post_id))).first(&mut get_connection()?)?)
        };
        assert!(post_exists(1)?, "post with a different aspect ratio must not be merged");
        assert!(post_exists(2)?, "animations must not be merged");
        assert!(post_exists(3)?, "highest-resolution post must survive");
        assert!(!post_exists(4)?, "downscaled copy must be merged");

        let merged = load_post(3)?;
        assert_eq!(merged.mime_type, survivor.mime_type);
        assert_eq!(merged.checksum, survivor.checksum);
        assert_eq!(merged.width, survivor.width);
        assert!(merged.description.contains(&*absorbed_description));

        reset_database();
        Ok(())
    }

    /// A post converted to JXL no longer decodes to the exact pixels of its original, so the pair
    /// must be recognized despite the lossy encode. A related but different image must survive.
    #[test]
    #[serial]
    fn merge_original_with_its_lossy_jxl_copy() -> AdminResult<()> {
        const SIZE: u32 = 128;
        let state = get_state();
        let mut conn = get_connection()?;

        let texture = |blue: u8| {
            DynamicImage::ImageRgb8(RgbImage::from_fn(SIZE, SIZE, |x, y| {
                Rgb([
                    (x * 2) as u8,
                    (y * 2) as u8,
                    blue.wrapping_add(((x * 7) ^ (y * 5)) as u8 / 8),
                ])
            }))
        };
        let original = texture(20);
        let different = texture(180);
        let jxl = encode::to_jxl(&original, state.config.transcoding.image_quality).unwrap();

        // Post 1 is the original PNG, post 3 its converted copy, and post 4 another picture.
        let content_path = |post_id, mime_type| PostHash::new(&state.config, post_id, None).content_path(mime_type);
        original.save(content_path(1, MimeType::Png)).unwrap();
        std::fs::write(content_path(3, MimeType::Jxl), jxl).unwrap();
        different.save(content_path(4, MimeType::Png)).unwrap();
        for (post_id, mime_type) in [(1, MimeType::Png), (3, MimeType::Jxl), (4, MimeType::Png)] {
            diesel::update(post::table.find(post_id))
                .set((post::mime_type.eq(mime_type), post::type_.eq(PostType::Image)))
                .execute(&mut conn)?;
        }

        let decoded = decode::image(&state.config, &content_path(3, MimeType::Jxl), MimeType::Jxl)?;
        assert_ne!(decoded.to_rgba8(), original.to_rgba8(), "the copy must be lossy for this test to mean anything");

        diesel::delete(post_relation::table).execute(&mut conn)?;
        for (parent_id, child_id) in [(1, 3), (3, 1), (1, 4), (4, 1)] {
            diesel::insert_into(post_relation::table)
                .values((post_relation::parent_id.eq(parent_id), post_relation::child_id.eq(child_id)))
                .execute(&mut conn)?;
        }

        merge_duplicate_posts(&state, &mut admin::mock_editor());

        let remaining: Vec<i64> = post::table
            .select(post::id)
            .filter(post::id.eq_any([1, 3, 4]))
            .order(post::id)
            .load(&mut conn)?;
        assert_eq!(remaining, [1, 4], "only the lossy copy must be absorbed, into the lower ID");
        assert_eq!(load_post(1)?.mime_type, MimeType::Jxl, "JXL content wins at equal resolution");

        reset_database();
        Ok(())
    }

    /// An image of a single repeated RGBA pixel.
    fn flat(pixel: [u8; 4]) -> RgbaImage {
        RgbaImage::from_raw(WIDTH, HEIGHT, pixel.repeat((WIDTH * HEIGHT) as usize)).unwrap()
    }

    #[test]
    fn identical_images_have_no_difference() {
        assert_eq!(pixel_difference(&flat([12, 34, 56, 255]), &flat([12, 34, 56, 255])), (0, 0.0));
    }

    #[test]
    fn difference_is_absolute_and_symmetric() {
        let (left, right) = (flat([0, 0, 0, 0]), flat([10, 10, 10, 10]));
        assert_eq!(pixel_difference(&left, &right), (10, 10.0));
        assert_eq!(pixel_difference(&right, &left), (10, 10.0));
    }

    #[test]
    fn alpha_differences_are_counted() {
        // Only one channel in four differs, and it differs by the full range.
        assert_eq!(pixel_difference(&flat([0, 0, 0, 255]), &flat([0, 0, 0, 0])), (255, 255.0 / 4.0));
    }

    /// A handful of badly rung pixels is what a lossy JXL hop looks like: the worst channel
    /// lands far from the original, but the average barely moves.
    #[test]
    fn a_few_outliers_stay_within_tolerance() {
        let mut rung = vec![0; CHANNELS];
        rung[0] = MAX_CHANNEL_DIFF;
        let rung = RgbaImage::from_raw(WIDTH, HEIGHT, rung).unwrap();

        let (max_diff, mean_diff) = pixel_difference(&flat([0, 0, 0, 0]), &rung);
        assert_eq!(max_diff, MAX_CHANNEL_DIFF);
        assert!(mean_diff <= MAX_MEAN_DIFF, "mean {mean_diff} should be within {MAX_MEAN_DIFF}");
    }

    /// A shift of a few levels spread over every channel is not compression noise, and the mean
    /// bound is what has to reject it even though no single channel is anywhere near the
    /// per-channel bound.
    #[test]
    fn a_uniform_shift_exceeds_the_mean_tolerance() {
        let (max_diff, mean_diff) = pixel_difference(&flat([0, 0, 0, 0]), &flat([4, 4, 4, 4]));
        assert!(max_diff <= MAX_CHANNEL_DIFF);
        assert!(mean_diff > MAX_MEAN_DIFF, "mean {mean_diff} should exceed {MAX_MEAN_DIFF}");
    }
}
