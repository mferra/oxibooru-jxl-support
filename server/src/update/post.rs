use crate::api::error::{self, ApiError, ApiResult};
use crate::app::Context;
use crate::config::Config;
use crate::content::hash::PostHash;
use crate::content::thumbnail::{ThumbnailCategory, ThumbnailType};
use crate::content::{decode, encode, hash, transcode, thumbnail};
use crate::filesystem;
use crate::model::comment::OrphanedComment;
use crate::model::enums::{MimeType, PostType, ResourceProperty, ResourceType};
use crate::model::pool::PoolPost;
use crate::model::post::{
    CompressedSignature, OrphanedPostFeature, Post, PostFavorite, PostNote, PostRelation, PostScore, PostTag,
    SignatureIndexes,
};
use crate::resource::post::Note;
use crate::schema::{
    comment, pool_post, post, post_favorite, post_feature, post_note, post_relation, post_score, post_signature,
    post_tag,
};
use crate::time::DateTime;
use diesel::dsl::exists;
use diesel::{ExpressionMethods, Insertable, OptionalExtension, PgConnection, QueryDsl, QueryResult, RunQueryDsl};
use image::DynamicImage;
use std::collections::HashSet;
use tracing::warn;

/// Updates `last_edit_time` of post associated with `post_id`.
pub fn last_edit_time(conn: &mut PgConnection, post_id: i64) -> ApiResult<()> {
    diesel::update(post::table.find(post_id))
        .set(post::last_edit_time.eq(DateTime::now()))
        .execute(conn)?;
    Ok(())
}

/// Updates thumbnail for post. Returns the size in bytes of the saved thumbnail.
pub fn thumbnail(
    conn: &mut PgConnection,
    post_hash: &PostHash,
    thumbnail: DynamicImage,
    thumbnail_type: ThumbnailCategory,
) -> ApiResult<i64> {
    filesystem::delete_post_thumbnail(post_hash, thumbnail_type)?;
    let thumbnail_size = filesystem::save_post_thumbnail(post_hash, thumbnail, thumbnail_type)?;
    match thumbnail_type {
        ThumbnailCategory::Generated => diesel::update(post::table.find(post_hash.id()))
            .set(post::generated_thumbnail_size.eq(thumbnail_size))
            .execute(conn)?,
        ThumbnailCategory::Custom => diesel::update(post::table.find(post_hash.id()))
            .set(post::custom_thumbnail_size.eq(thumbnail_size))
            .execute(conn)?,
    };
    Ok(thumbnail_size)
}

/// Removes the custom thumbnail for post, reverting it to the generated thumbnail.
pub fn remove_custom_thumbnail(conn: &mut PgConnection, post_hash: &PostHash) -> ApiResult<()> {
    filesystem::delete_post_thumbnail(post_hash, ThumbnailCategory::Custom)?;
    diesel::update(post::table.find(post_hash.id()))
        .set(post::custom_thumbnail_size.eq(0))
        .execute(conn)?;
    Ok(())
}

/// Replaces the current set of relations with `relations` for post associated with `post_id`.
pub fn set_relations(
    conn: &mut PgConnection,
    ctx: &Context,
    post_id: i64,
    new_related_posts: &mut Vec<i64>,
) -> ApiResult<()> {
    // Add relations client doesn't know about
    if let Some(hidden_posts) = ctx.preferences().hidden_posts(post_relation::child_id) {
        let hidden_relations: Vec<i64> = post_relation::table
            .select(post_relation::child_id)
            .filter(post_relation::parent_id.eq(post_id))
            .filter(exists(hidden_posts))
            .load(conn)?;
        new_related_posts.extend(hidden_relations);
    }

    // Delete old relations and return old related posts ids.
    // Post relations are bi-directional, so it doesn't matter whether we return parent_id or child_id.
    let old_related_posts: HashSet<_> = diesel::delete(post_relation::table)
        .filter(post_relation::parent_id.eq(post_id))
        .or_filter(post_relation::child_id.eq(post_id))
        .returning(post_relation::child_id)
        .get_results(conn)?
        .into_iter()
        .collect();

    add_relations(conn, post_id, new_related_posts)?;

    // Update last edit time for any posts involved in removed or added relations.
    let new_related_posts: HashSet<_> = new_related_posts.iter().copied().collect();
    let updated_posts: Vec<_> = old_related_posts
        .symmetric_difference(&new_related_posts)
        .copied()
        .collect();
    diesel::update(post::table)
        .set(post::last_edit_time.eq(DateTime::now()))
        .filter(post::id.eq_any(updated_posts))
        .execute(conn)?;
    Ok(())
}

/// Inserts relations between `post_id` and `new_related_posts`, bidirectionally.
pub fn add_relations(conn: &mut PgConnection, post_id: i64, new_related_posts: &[i64]) -> ApiResult<()> {
    let new_relations: Vec<_> = new_related_posts
        .iter()
        .filter(|&&id| id != post_id)
        .flat_map(|&other_id| PostRelation::new_pair(post_id, other_id))
        .collect();
    let insert_result = new_relations.insert_into(post_relation::table).execute(conn);
    error::map_unique_or_foreign_key_violation(insert_result, ResourceProperty::PostRelation, ResourceType::Post)?;
    Ok(())
}

/// Replaces the current set of tags with `tags` for post associated with `post_id`.
pub fn set_tags(conn: &mut PgConnection, post_id: i64, tags: &[i64]) -> QueryResult<()> {
    let new_post_tags: Vec<_> = tags.iter().map(|&tag_id| PostTag { post_id, tag_id }).collect();

    diesel::delete(post_tag::table)
        .filter(post_tag::post_id.eq(post_id))
        .execute(conn)?;
    new_post_tags.insert_into(post_tag::table).execute(conn)?;
    Ok(())
}

/// Replaces the current set of notes with `notes` for post associated with `post_id`.
pub fn set_notes(conn: &mut PgConnection, post_id: i64, notes: &[Note]) -> QueryResult<()> {
    let new_post_notes: Vec<_> = notes.iter().map(|note| note.to_new_post_note(post_id)).collect();

    diesel::delete(post_note::table)
        .filter(post_note::post_id.eq(post_id))
        .execute(conn)?;
    new_post_notes.insert_into(post_note::table).execute(conn)?;
    Ok(())
}

/// Merges `absorbed_post` to `merge_to_post`.
///
/// Merged post resources typically follow a delete-then-insert pattern even
/// if just updating the rows is more efficient. This is because we use triggers
/// to count post statistics like tag count, comment count, etc. and most of
/// these triggers only fire when inserting or deleting rows.
///
/// The notes of `absorbed_post` are only kept if `merge_notes` is set, as their positions
/// are only meaningful if both posts show the same image.
pub fn merge(
    conn: &mut PgConnection,
    config: &Config,
    absorbed_post: &Post,
    merge_to_post: &Post,
    replace_content: bool,
    merge_notes: bool,
) -> ApiResult<()> {
    let absorbed_id = absorbed_post.id;
    let merge_to_id = merge_to_post.id;
    let absorbed_hash = PostHash::new(config, absorbed_id, Some(absorbed_post.custom_thumbnail_size));
    let merge_to_hash = PostHash::new(config, merge_to_id, Some(merge_to_post.custom_thumbnail_size));

    // Merge relations
    let involved_relations: Vec<PostRelation> = post_relation::table
        .filter(post_relation::parent_id.eq(absorbed_id))
        .or_filter(post_relation::child_id.eq(absorbed_id))
        .or_filter(post_relation::parent_id.eq(merge_to_id))
        .or_filter(post_relation::child_id.eq(merge_to_id))
        .load(conn)?;
    let merged_relations: HashSet<_> = involved_relations
        .iter()
        .copied()
        .map(|mut relation| {
            if relation.parent_id == absorbed_id {
                relation.parent_id = merge_to_id;
            } else if relation.child_id == absorbed_id {
                relation.child_id = merge_to_id;
            }
            relation
        })
        .filter(|relation| relation.parent_id != relation.child_id)
        .collect();
    diesel::delete(post_relation::table)
        .filter(post_relation::parent_id.eq(merge_to_id))
        .or_filter(post_relation::child_id.eq(merge_to_id))
        .execute(conn)?;
    let merged_relations: Vec<_> = merged_relations.into_iter().collect();
    merged_relations.insert_into(post_relation::table).execute(conn)?;

    // Merge tags
    let merge_to_tags = post_tag::table
        .select(post_tag::tag_id)
        .filter(post_tag::post_id.eq(merge_to_id))
        .into_boxed();
    let new_tags: Vec<_> = post_tag::table
        .select(post_tag::tag_id)
        .filter(post_tag::post_id.eq(absorbed_id))
        .filter(post_tag::tag_id.ne_all(merge_to_tags))
        .load(conn)?
        .into_iter()
        .map(|tag_id| PostTag {
            post_id: merge_to_id,
            tag_id,
        })
        .collect();
    new_tags.insert_into(post_tag::table).execute(conn)?;

    // Merge pools
    let merge_to_pools = pool_post::table
        .select(pool_post::pool_id)
        .filter(pool_post::post_id.eq(merge_to_id))
        .into_boxed();
    let new_pools: Vec<_> = pool_post::table
        .select((pool_post::pool_id, pool_post::order))
        .filter(pool_post::post_id.eq(absorbed_id))
        .filter(pool_post::pool_id.ne_all(merge_to_pools))
        .load(conn)?
        .into_iter()
        .map(|(pool_id, order)| PoolPost {
            pool_id,
            post_id: merge_to_id,
            order,
        })
        .collect();
    new_pools.insert_into(pool_post::table).execute(conn)?;

    // Merge scores
    let merge_to_scores = post_score::table
        .select(post_score::user_id)
        .filter(post_score::post_id.eq(merge_to_id))
        .into_boxed();
    let new_scores: Vec<_> = post_score::table
        .select((post_score::user_id, post_score::score, post_score::time))
        .filter(post_score::post_id.eq(absorbed_id))
        .filter(post_score::user_id.ne_all(merge_to_scores))
        .load(conn)?
        .into_iter()
        .map(|(user_id, score, time)| PostScore {
            post_id: merge_to_id,
            user_id,
            score,
            time,
        })
        .collect();
    new_scores.insert_into(post_score::table).execute(conn)?;

    // Merge favorites
    let merge_to_favorites = post_favorite::table
        .select(post_favorite::user_id)
        .filter(post_favorite::post_id.eq(merge_to_id))
        .into_boxed();
    let new_favorites: Vec<_> = post_favorite::table
        .select((post_favorite::user_id, post_favorite::time))
        .filter(post_favorite::post_id.eq(absorbed_id))
        .filter(post_favorite::user_id.ne_all(merge_to_favorites))
        .load(conn)?
        .into_iter()
        .map(|(user_id, time)| PostFavorite {
            post_id: merge_to_id,
            user_id,
            time,
        })
        .collect();
    new_favorites.insert_into(post_favorite::table).execute(conn)?;

    // Merge features
    let new_features: Vec<_> = diesel::delete(post_feature::table.filter(post_feature::post_id.eq(absorbed_id)))
        .returning((post_feature::user_id, post_feature::time))
        .get_results(conn)?
        .into_iter()
        .map(|(user_id, time)| OrphanedPostFeature {
            post_id: merge_to_id,
            user_id,
            time,
        })
        .collect();
    new_features.insert_into(post_feature::table).execute(conn)?;

    // Merge comments
    let removed_comments: Vec<(_, String, _, _)> =
        diesel::delete(comment::table.filter(comment::post_id.eq(absorbed_id)))
            .returning((comment::user_id, comment::text, comment::creation_time, comment::last_edit_time))
            .get_results(conn)?;
    let new_comments: Vec<_> = removed_comments
        .into_iter()
        .map(|(user_id, text, creation_time, last_edit_time)| OrphanedComment {
            user_id,
            post_id: merge_to_id,
            text,
            creation_time,
            last_edit_time,
        })
        .collect();
    new_comments.insert_into(comment::table).execute(conn)?;

    // Merge descriptions
    let merged_description = merge_to_post.description.to_string() + "\n\n" + &absorbed_post.description;
    diesel::update(post::table.find(merge_to_id))
        .set(post::description.eq(merged_description.trim()))
        .execute(conn)?;

    // Merge notes, skipping those the post already has
    if merge_notes {
        let merge_to_notes: Vec<PostNote> = post_note::table.filter(post_note::post_id.eq(merge_to_id)).load(conn)?;
        let absorbed_notes: Vec<PostNote> = post_note::table
            .filter(post_note::post_id.eq(absorbed_id))
            .order(post_note::id)
            .load(conn)?;
        let new_notes: Vec<Note> = absorbed_notes
            .into_iter()
            .filter(|note| {
                !merge_to_notes
                    .iter()
                    .any(|existing| existing.polygon == note.polygon && existing.text == note.text)
            })
            .map(Note::new)
            .collect();
        let new_notes: Vec<_> = new_notes
            .iter()
            .map(|note| note.to_new_post_note(merge_to_id))
            .collect();
        new_notes.insert_into(post_note::table).execute(conn)?;
    }

    // Merge sources and keep the most restrictive safety
    diesel::update(post::table.find(merge_to_id))
        .set((
            post::source.eq(merge_sources(&merge_to_post.source, &absorbed_post.source)),
            post::safety.eq(merge_to_post.safety.max(absorbed_post.safety)),
        ))
        .execute(conn)?;

    // If replacing content, update post signature. This needs to be done before deletion because post signatures cascade
    if replace_content {
        let (signature, indexes): (CompressedSignature, SignatureIndexes) = post_signature::table
            .find(absorbed_id)
            .select((post_signature::signature, post_signature::words))
            .first(conn)?;
        diesel::update(post_signature::table.find(merge_to_id))
            .set((post_signature::signature.eq(signature), post_signature::words.eq(indexes)))
            .execute(conn)?;
    }

    diesel::delete(post::table.find(absorbed_id)).execute(conn)?;

    if replace_content {
        filesystem::swap_posts(&absorbed_hash, absorbed_post.mime_type, &merge_to_hash, merge_to_post.mime_type)?;

        // If replacing content, update metadata. This needs to be done after deletion because checksum has UNIQUE constraint
        diesel::update(post::table.find(merge_to_post.id))
            .set((
                post::file_size.eq(absorbed_post.file_size),
                post::width.eq(absorbed_post.width),
                post::height.eq(absorbed_post.height),
                post::type_.eq(absorbed_post.type_),
                post::mime_type.eq(absorbed_post.mime_type),
                post::checksum.eq(&absorbed_post.checksum),
                post::checksum_md5.eq(&absorbed_post.checksum_md5),
                post::flags.eq(absorbed_post.flags),
                post::generated_thumbnail_size.eq(absorbed_post.generated_thumbnail_size),
                post::custom_thumbnail_size.eq(absorbed_post.custom_thumbnail_size),
            ))
            .execute(conn)?;
    }

    if config.delete_source_files {
        let deleted_content_type = if replace_content {
            merge_to_post.mime_type
        } else {
            absorbed_post.mime_type
        };
        filesystem::delete_post(&absorbed_hash, deleted_content_type)?;
    }
    last_edit_time(conn, merge_to_id)?;
    Ok(())
}

/// Combines the sources of two posts, of which there can be several per post, one per line.
/// Those of `merge_to` come first, followed by any of `absorbed` it doesn't already have.
fn merge_sources(merge_to: &str, absorbed: &str) -> String {
    let mut sources: Vec<&str> = Vec::new();
    for source in merge_to.lines().chain(absorbed.lines()).map(str::trim) {
        if !source.is_empty() && !sources.contains(&source) {
            sources.push(source);
        }
    }
    sources.join("\n")
}

/// Recomputes and stores the perceptual hash for a post, overwriting any existing value.
pub fn recompute_phash(config: &Config, conn: &mut PgConnection, post_id: i64) -> ApiResult<()> {
    let mime_type: MimeType = post::table
        .find(post_id)
        .select(post::mime_type)
        .first(conn)
        .optional()?
        .ok_or(ApiError::NotFound(ResourceType::Post))?;

    let content_path = PostHash::new(config, post_id, None).content_path(mime_type);
    let image = decode::representative_image(config, &content_path, mime_type)?;
    let phash_value = hash::compute_phash(&image);

    diesel::update(post::table.find(post_id))
        .set(post::phash.eq(phash_value))
        .execute(conn)?;
    Ok(())
}

/// Regenerates the thumbnail for a post from its current content.
pub fn regenerate_thumbnail(config: &Config, conn: &mut PgConnection, post_id: i64) -> ApiResult<()> {
    let mime_type: MimeType = post::table
        .find(post_id)
        .select(post::mime_type)
        .first(conn)
        .optional()?
        .ok_or(ApiError::NotFound(ResourceType::Post))?;

    let post_hash = PostHash::new(config, post_id, None);
    let content_path = post_hash.content_path(mime_type);
    let image = decode::representative_image(config, &content_path, mime_type)?;
    let thumb = thumbnail::create(config, image, ThumbnailType::Post);
    thumbnail(conn, &post_hash, thumb, ThumbnailCategory::Generated)?;
    Ok(())
}

/// Converts a post's image content to JPEG XL in-place, updating mime_type, checksums,
/// file_size, and regenerating the thumbnail.
///
/// Returns `ApiError::JxlConversionUnsupported` if the post is already JXL, is not a
/// still image, or is an animated WebP.
pub fn convert_to_jxl(config: &Config, conn: &mut PgConnection, post_id: i64) -> ApiResult<()> {
    let mime_type: MimeType = post::table
        .find(post_id)
        .select(post::mime_type)
        .first(conn)
        .optional()?
        .ok_or(ApiError::NotFound(ResourceType::Post))?;

    if mime_type == MimeType::Jxl || PostType::from(mime_type) != PostType::Image {
        return Err(ApiError::JxlConversionUnsupported(mime_type));
    }

    let post_hash = PostHash::new(config, post_id, None);
    let old_content_path = post_hash.content_path(mime_type);
    if mime_type == MimeType::Webp && transcode::webp_is_animated(&old_content_path) {
        return Err(ApiError::JxlConversionUnsupported(mime_type));
    }

    let decoded = decode::image(config, &old_content_path, mime_type)?;
    let jxl_bytes = encode::to_jxl(&decoded, config.transcoding.image_quality)?;

    let new_content_path = post_hash.content_path(MimeType::Jxl);
    filesystem::create_parent_directories(&new_content_path)?;
    std::fs::write(&new_content_path, &jxl_bytes)?;

    let (new_checksum, new_md5) = match hash::compute_checksums(&new_content_path) {
        Ok(checksums) => checksums,
        Err(err) => {
            let _ = std::fs::remove_file(&new_content_path);
            return Err(err.into());
        }
    };

    if let Err(err) = diesel::update(post::table.find(post_id))
        .set((
            post::mime_type.eq(MimeType::Jxl),
            post::checksum.eq(new_checksum.as_ref()),
            post::checksum_md5.eq(new_md5.as_ref()),
            post::file_size.eq(jxl_bytes.len() as i64),
        ))
        .execute(conn)
    {
        let _ = std::fs::remove_file(&new_content_path);
        return Err(err.into());
    }

    // Best-effort cleanup/regen, matching admin CLI semantics: the critical mime/checksum
    // update above has already succeeded, so failures here are logged, not propagated
    // (the "Regenerate thumbnail" action remains available as a fallback).
    if let Err(err) = std::fs::remove_file(&old_content_path) {
        warn!("Post {post_id}: converted but could not remove old {mime_type} file: {err}");
    }
    let thumb = thumbnail::create(config, decoded, ThumbnailType::Post);
    if let Err(err) = filesystem::delete_post_thumbnails_all_formats(&post_hash, ThumbnailCategory::Generated) {
        warn!("Post {post_id}: converted but could not remove old thumbnail: {err}");
    }
    if let Err(err) = thumbnail(conn, &post_hash, thumb, ThumbnailCategory::Generated) {
        warn!("Post {post_id}: converted but thumbnail regeneration failed: {err}");
    }
    Ok(())
}

#[cfg(test)]
mod test {
    use super::merge_sources;

    #[test]
    fn merging_sources() {
        assert_eq!(merge_sources("", ""), "");
        assert_eq!(merge_sources("a", ""), "a");
        assert_eq!(merge_sources("", "b"), "b");
        assert_eq!(merge_sources("a", "a"), "a");
        assert_eq!(merge_sources("b\na", "a\nc"), "b\na\nc");
        assert_eq!(merge_sources("a\r\n\n b ", "b\nc\n"), "a\nb\nc");
    }
}
