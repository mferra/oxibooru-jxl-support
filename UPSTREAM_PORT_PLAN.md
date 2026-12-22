# Upstream port plan (master → main)

Internal tracking doc for reconciling upstream `oxibooru` fixes into this fork's
`main` branch. Not part of the published docs site.

- Fork point (merge-base): `f39cbfdda11631a99d52e5ea38c4419ecf93449f`
- `master` (upstream mirror): synced through `81ac2b61` (2026-12-10), see "Round 3" below
- `main` (this fork): own work on JXL, pHash, admin maintenance actions, SSRF hardening, FFmpeg handling
- CBZ import (`comic.rs`, `POST /pool-from-archive`, `import_cbz_as_pool`, `allow_lan_archive_downloads`) was removed from `main` on 2026-10-03; the pool reader stayed. Mentions of CBZ below are historical.

## Strategy

(Round 1, items 1–8 below. Round 2 switched to per-commit cherry-picks; see its section.)

**No full `git merge`/rebase of `master` into `main`.** The custom JXL/pHash/CBZ
work heavily diverges from upstream in `content/decode.rs`, `download.rs`,
`cache.rs`, and `hash.rs` — a full merge would produce a large, risky conflict
resolution in exactly the files that matter most.

Instead: port upstream improvements one at a time, as small standalone commits
on `main`, in priority order below. After each port:
- confirm it compiles and the server test suite / `functional-tests` pass
- if a port needs a schema change, add a new numbered migration (`023_...`);
  never edit an already-applied migration
- update this file's status column

## Backlog (priority order)

| # | Status | Upstream commit(s) | Summary | Files | Notes |
|---|--------|--------------------|---------|-------|-------|
| 1 | **DONE** (2026-08-23) | `4740805f` (+ equivalent gap in `user_token.rs`) | Rank check on non-self user/user-token edits — prevents lower-ranked staff (e.g. moderator) from editing/taking over a higher-ranked account (admin) via `user_edit_any_*` privileges | `server/src/api/user.rs`, `server/src/api/user_token.rs` | Ported to all 4 `user_token.rs` handlers (list/create/update/delete), not just `user.rs`, since the same gap existed in all of them |
| 2 | **DONE** (2026-08-23) | `c655b70c` | Byte-sniffing (`infer` crate) instead of trusting extension/`Content-Type` for uploads | `content/decode.rs`, `content/upload.rs`, `content/download.rs`, `filesystem.rs`, `api/error.rs`, `error.rs` | Verified `infer` 0.22.0 recognizes all 11 of our `MimeType` variants (including JXL) with matching MIME strings before porting. `extract.rs` was intentionally left untouched — `main`'s request-dispatch error handling already diverged from upstream's pre-patch version and isn't part of the upload MIME-trust issue. `ContentTypeMismatch`/old `get_mime_type` removed since bytes are now authoritative. Verified via podman: `cargo check` + `cargo clippy` clean, full test suite (106/106) passing against a real Postgres instance |
| 3 | **DONE** (2026-08-23) | `846b656c` + `d9107f2c` | Replace `EnumTables`/`FieldTable<bool>` field-selection with `Mask<Field>` (bitmask) + `Batcher<F>` | new `resource/field.rs`, 22 files under `api/*.rs`, `resource/*.rs` | Applied the transform to `main`'s own code (not a copy of upstream's files) to preserve every divergence: the rank-check fix (item 1), the `custom_thumbnails_exist` batching optimization in `resource/post.rs` (kept intact, adapted to the new `Batcher`), and JXL/pHash/CBZ-specific logic in `post.rs`/`pool.rs` untouched. `string.rs`'s purely cosmetic `Infallible` import change was skipped as not worth the diff. `create_from_archive` (CBZ import) doesn't use `ResourceParams`/`PostInfo` and was untouched. `api/mod.rs`'s `ResourceParams<F>` uses the same `u64: From<F>` trait-bound style as the final polished `field.rs` (not the earlier `F: Into<u64>` style from the raw 846b656c diff) for consistency. Verified via podman: `cargo check` + `cargo clippy` clean (zero new warnings vs. baseline), full test suite (106/106) passing against a real Postgres instance |
| 4 | **DONE, targeted scope** (2026-08-23) | `81287297`, `2ee0b375`, `de6b69ed`, `e49e3f65`, `698ca3ff` | Accurate GIF/AVIF animation detection + `recompute_post_types` admin task | `content/decode.rs`, `content/cache.rs`, `admin/mod.rs`, `admin/post.rs` | User chose the targeted-fix option over full upstream parity (see chat): upstream's final design removes `PostType::from(MimeType)`/`to_image_format` entirely, but `main` has 5+ call sites (`comic.rs` CBZ page filtering, `admin/post.rs`, `update/post.rs` JXL-conversion guard) that rely on the fast mime-only check without a file handle available. Kept `PostType::from`/`to_image_format` intact; added `decode::detect_post_type(file_path, mime_type)` — checks real content for GIF (`image` crate `GifDecoder`) and AVIF (`FFmpeg`-based frame count, matching upstream's *final* de6b69ed approach, not the earlier FFprobe-based one, so no Dockerfile/FFprobe changes needed) and falls back to `PostType::from(mime_type)` for everything else. Wired into `cache.rs`'s upload-time classification alongside the existing animated-WebP special case, and into the new `recompute_post_types` admin task (mirrors `recompute_indexes`' structure) so already-uploaded posts can be reclassified. Verified via podman: `cargo check` + `cargo clippy` clean (one new doc-lint warning found and fixed), full test suite (106/106) passing |
| 5 | **DONE** (2026-08-23) | `9cc21ee7` | Malformed privilege fields were silently ignored | `config.rs`, `app.rs`, `db.rs` | Confirmed `main` had the gap: `PrivilegeConfig::deserialize` never checked for leftover/unknown keys after matching known `Action`s. Also ported the bundled `run_database_migrations` fix (was always returning a sentinel `RangeInclusive::new(1,0)` and unconditionally running `run_server_migrations` on every startup — now returns `Option<RangeInclusive>` and only runs when migrations were actually pending) and `can_send_mails` switching from `#[serde(default)]` to `#[serde(skip)]` (it's server-computed, not user-settable, and the struct has `deny_unknown_fields`) |
| 5 | **DONE** (2026-08-23) | `e8d13f3f` | Avatar path-traversal guard for non-default username regexes | `config.rs` | Confirmed `main`'s `custom_avatar_url`/`custom_avatar_path` built filesystem paths straight from `username.to_lowercase()` with no traversal-character sanitization. Ported upstream's `TRAVERSAL` `AsciiSet` (encodes `/`, `\`, `.`, `%`, controls) and the double-encoding scheme for the URL variant |
| 5 | **DONE** (2026-08-23) | `b9453912` | Lowered max image allocation (4GB→256MB) + added 16384×16384 width/height caps | `content/decode.rs` | Confirmed `main` still had the old 4GB `max_alloc` with no dimension caps — a DoS vector via oversized/malicious image uploads. Applies to the `image` crate's `GifDecoder`/`WebPDecoder`/`ImageReader` paths (not the separate `jxl-oxide`-based JXL decoder, which doesn't use these `Limits`) |
| 5 | **DONE** (2026-08-23) | `1fadaee0` | File-move errors were silently swallowed | `filesystem.rs` | Confirmed real bug: `move_file` pattern-matched only `ErrorKind::CrossesDevices` on the mapped error, so every other rename failure (permission denied, disk full, etc.) fell through silently and execution continued as if the move succeeded. Fixing this surfaced a **pre-existing latent bug in the test fixture setup**: `swap_posts` assumes generated thumbnails always exist on disk (true in production), but `test.rs`'s `create_posts` never created one, so `api::post::test::merge` started failing once the real error was no longer swallowed. Ported upstream's matching test-fixture fix (copy the source media to `generated_thumbnail_path` too) — this is exactly why upstream bundled that same change into this commit |
| — | no action needed | `571790bb` (upstream) vs `5f960a05`/`ec16b4a2`/`dc24d882` (ours) | SSRF hardening on `content/download.rs` | `content/download.rs` | Both sides independently hardened this file; ours looks at least as thorough. Flagged only as a merge-conflict hotspot below, not a missing fix |
| 7 | **DONE** (2026-08-24) | `2c00f3c2`, `f72a108b` (+ `fc365f13`) | Mobile swipe/scroll fix on the post view; correct custom-thumbnail removal (client + server) | `client/js/util/touch.js`, `client/css/post-main-view.styl`, `client/js/controllers/post_main_controller.js`, `client/js/controls/post_edit_sidebar_control.js`, `client/js/models/post.js`, `server/src/api/post.rs`, `server/src/update/post.rs` | `2c00f3c2` (edge-detection so horizontal swipe-nav doesn't fight a horizontally-scrolled post container) ported directly. `f72a108b` (client "remove thumbnail" now sends an explicit `null` vs. omitting the field) was a no-op on its own — `main`'s `PostUpdateBody.thumbnail_token` was a single `Option`, collapsing "absent" and "null" to the same `None`. Required also porting the relevant part of `fc365f13` (double-`Option` + `remove_custom_thumbnail`), adapted to `main`'s diverged `post.rs`/`update/post.rs`. Skipped `fc365f13`'s `admin/database.rs` hunk — confirmed via direct before/after diff it's a pure cosmetic reordering, no functional difference, not worth the diff noise against `main`'s own divergence there. Also fixed a real pre-existing bug surfaced while adding thumbnail-upload test coverage: `update::post::thumbnail()`'s direct diesel writes to `*_thumbnail_size` were being silently clobbered by the later unconditional `new_post.save_changes(conn)` (which rewrites every `Post` column from the stale in-memory struct) — fixed by returning the written size and assigning it back onto `new_post` before `save_changes`. Verified via podman (`cargo check`/`clippy` clean vs. baseline, 115/115 tests). Committed as `5719c078` (touch/scroll) and `56f25e84` (thumbnail removal) |
| 8 | **DONE** (2026-08-24), split into sub-items 8a-8d | `8e36712a` | Missing `verify_visibility` (blacklist/preferences) checks on mutation endpoints that echo the resource back in the response | `server/src/api/comment.rs`, `server/src/api/post.rs`, `server/src/api/tag.rs`, `server/src/api/tag_category.rs` | Same shape of leak as item #6 (a restricted/blacklisted resource's state can be read back via a mutating request's response) but for visibility/blacklist preferences rather than rank-based view privileges. See "Item #8" section below for the sub-item breakdown |

## Item #6 — missing view-privilege checks (IN PROGRESS, split into sub-items below)

**Upstream commit:** `e8d6c4a5` ("Fixed multiple issues with privilege handling").
**Confirmed against `main` directly** (not just by the research fork): `api/comment.rs`'s `list` only
checks `Action::CommentList`, and `update`/`rate` check no view privilege at all. **Bug:** if an admin
restricts `*_view` privilege to hide a resource type from some rank, that rank can still **list** it, or
**read it back** by sending an edit/rate/etc. request with an empty/no-op body and inspecting the
response. Same pattern expected in every other resource file. Also bundles two smaller, unrelated
privilege bugs: content downloadable without `upload_use_downloader` privilege, and post `source`
editable with only `post_score` privilege.

**The actual code diff is small per file** (741 lines total across 15 files) — the commit's 345-file /
13,817-line stat is 99% new upstream test *fixture* files (`test/request/**/*.toml|json`) in a snapshot-test
format `main` does not use (`main`'s tests are inline `#[tokio::test]` + `verify_response(query, "fixture/name")`
against `main`'s own fixture files, a different, incompatible layout) — **do not try to port those fixture
files directly**; new coverage for `main` means writing new `#[tokio::test]` cases in each file's existing
`mod test` block, following its established style.

**Pattern to apply everywhere** (confirmed in `main`'s `app.rs:70,75` — already present, no new
infrastructure needed):
- Every `list`/`get`/similar read handler: keep its existing narrower check (e.g. `Action::CommentList`),
  and additionally the resource's `*View` action if not already implied.
- Every `update`/`rate`/`favorite`/mutation-type handler that can leak resource state via its response
  (i.e. returns the resource, even on a no-op edit): add `ctx.verify_privilege(Action::<Resource>View)?`
  near the top, alongside its existing edit-privilege checks.
- Content download / avatar download: gate on `Action::UploadUseDownloader`-equivalent (check `main`'s
  `Action` enum for the exact name) in `content/download.rs` / `content/mod.rs`.
- Post `source` field edit: currently gated only by `post_score`-adjacent privilege in `main`'s
  `update_impl` — needs its own edit-source privilege check (verify `main`'s `Action` enum already has
  a `PostEditSource`-equivalent variant, or whether this needs adding — check before assuming).

**⚠️ Wrinkle for `user.rs`/`user_token.rs` specifically:** upstream's `e8d6c4a5` also deletes the shared
`api::verify_privilege(client, required_rank: UserRank)` free function from `api/mod.rs` (the one our
own item #1 fix uses for the target-rank check) and replaces it with a **private** `fn verify_rank(...)`
defined inside `user.rs` alone. Do **NOT** delete `main`'s `api::verify_privilege` when porting this —
`user_token.rs` also depends on it (from item #1). Recommend keeping it as the shared free function in
`api/mod.rs` under its current name rather than following upstream's later private-per-file refactor;
that's a cosmetic rename we don't need, and duplicating the helper into both files would be worse.
(Note: upstream itself later renames `verify_privilege`→`verify_rank` again in a further commit not yet
investigated — irrelevant to us either way since we're not chasing upstream's exact naming.)

**Sub-items — each independently committable, do in this order (foundational → simple → most-diverged):**

| Sub-item | Status | Files | Approx. code diff (upstream) | Notes |
|---|---|---|---|---|
| 6a | **DONE** (2026-08-23) | `api/info.rs` | 14 lines | `info.rs` gates `featured_post`/`featuring_time`/`featuring_user` on `ctx.has_privilege(Action::PostViewFeatured)`. Skipped `middleware.rs`/`password_reset.rs` (upstream's diff there is test-only style, `Ok(...).await` vs `...await?; Ok(())`, no behavior change). **No new test added** — `/info` has zero existing test coverage in `main` because its response includes fully dynamic fields (`server_time`, `disk_usage`) and `verify_json` does strict exact-equality with no field-exclusion mechanism; building that infrastructure is out of scope for this fix |
| 6b | **DONE** (2026-08-23) | `api/comment.rs` | 109 lines (applied as a smaller, targeted diff — see below) | Confirmed gap directly in `main`'s code before porting. Added `ctx.verify_privilege(Action::CommentView)?` to `list`, `update`, and `rate` (matching what already existed in `get`). Deliberately did **not** port upstream's parallel restructuring of `update`/`delete`'s ownership-based privilege check (`api::verify_privilege(client, required_rank)` → unconditional-then-conditional `ctx.verify_privilege(Action::X)` calls) — confirmed behaviorally equivalent under the reasonable assumption `edit_any` requires >= rank than `edit_own`, so porting it would only add risk with no security benefit. Added a new `unauthorized` test (3 scenarios: list/edit/rate all rejected when `comment_view` is raised above the other comment privileges). **Porting this surfaced 2 pre-existing test fixtures that assumed the old (buggy) behavior** and needed a `comment_view` privilege added to their `config.toml` to keep passing: `comment/list_with_preferences` (anonymous listing test) and `comment/rating_anonymously` (was relying on hitting `NotLoggedIn` before any privilege check). **When doing 6c-6g, check every resource's existing fixtures the same way** — grep each `test/request/<resource>/*/config.toml` for privilege overrides that don't also cover the resource's `*_view` privilege |
| 6c | **DONE** (2026-08-23) | `api/pool.rs`, `api/pool_category.rs` | 28 + 33 lines | Confirmed `create_from_archive` (CBZ import) doesn't need a view check — it only creates, matching the plan's prediction. Added `ctx.verify_privilege(Action::PoolView)?`/`PoolCategoryView` to `list`, `merge` (pool only), `update`, and `pool_category`'s `set_default` (all confirmed via upstream's diff to need it — `set_default` returns `PoolCategoryInfo` so it leaks state same as an edit). **Fixture gaps found and fixed** (unlike `tag_view`, `pool_view`/`pool_category_view` default to `"anonymous"` too, but two fixtures used `UserRank::Anonymous` while only overriding the OTHER privilege): `pool/list_with_preferences` and `pool/edit_with_preferences` (both add `pool_view = "anonymous"`). Added `unauthorized` tests to both files (list/merge/edit for pool; list/edit/set_default for pool_category), each isolating the view check by raising only `*_view` to `"moderator"` while explicitly lowering the action's own privilege to `"anonymous"` — matches upstream's exact fixture pattern (confirmed by reading upstream's actual `pool/*_view_unauthorized/config.toml` fixtures directly) |
| 6d | **DONE** (2026-08-23) | `api/tag.rs`, `api/tag_category.rs` | 67 + 64 lines | Added `ctx.verify_privilege(Action::TagView)?`/`TagCategoryView` to `list`, `get_siblings` (also added the `TagList` check upstream adds there — it's effectively a list operation), `merge`, `update`, and `tag_category`'s `set_default`. `create_from_archive`-style non-issue doesn't apply here (no analogous create-only endpoint). ~~No fixture gaps found~~ **Correction (found during consolidated 6c-6g test run):** `get_siblings`'s new `TagList` check (default rank `"regular"`) broke `tag/get_siblings_with_preferences` and `tag/get_siblings_of_blacklisted`, both of which use `UserRank::Anonymous` and only overrode `tag_view`, not `tag_list`. Fixed by adding `tag_list = "anonymous"` to both fixtures — matches upstream's own identical fix to `get_siblings_with_preferences/config.toml` in `e8d6c4a5` (confirmed via `git show`), which we'd initially missed since `tag_view`/`tag_category_view` alone default permissively but `tag_list` does not. Added `unauthorized` tests to both files' `mod test` (list/get_siblings/edit/merge for tag; list/edit/set_default for tag_category), each overriding only the `*_view` privilege to a stricter rank than the action's own default, confirming rejection |
| 6e | **DONE** (2026-08-23) | `api/user.rs` | 1 line (targeted) | `user.rs` needed surprisingly little: `list`/`get`/`create_impl`/`delete` were already correct or untouched by upstream's diff (`get` already had the viewing-self-bypass pattern); only `update` (the wrapper) needed `ctx.verify_privilege(Action::UserView)?` added. Deliberately skipped upstream's cosmetic ownership-restructuring (unconditional `EditSelf` + conditional `EditAny` vs. main's `required_rank = if editing_self {...}`) for the same behavioral-equivalence reason as 6b. **`user_token.rs` deliberately scoped OUT entirely** — confirmed no `UserTokenView`/`user_token_view` action exists in `main`'s `Action` enum or `config.toml.dist` at all; upstream's 86-line diff there is 100% the same cosmetic restructuring (no `UserView`-equivalent check added), and `user_token.rs` already correctly gates by Self/Any privilege plus item #1's `target_rank` check — there is no actual security gap to fix. Added `user/unauthorized` test (list + edit) |
| 6f | **DONE** (2026-08-23) | `api/post.rs`, `api/snapshot.rs` | 103 + 15 lines (+ our own extension) | Added `Action::PostView` to `list`, `feature`, `reverse_search` (moved out of `reverse_search_impl` into the wrapper, matching upstream — rejects before the potentially-expensive multipart extraction work), `merge`, `favorite`, `rate`, `update` (wrapper), `unfavorite`; **replaced** (not added) `get_neighbors`'s incorrect `Action::PostList` check with `Action::PostView`, matching upstream exactly. Fixed the real `post_edit_source` bug: was gated by `Action::PostScore` (copy-paste error) instead of the already-existing `Action::PostEditSource`. `snapshot.rs` needed no code change (no separate `SnapshotView` action exists — there's no `get` endpoint to leak from) — added a test. **Our own extension beyond upstream**: also added `PostView` to `main`'s independent JXL/pHash admin handlers (`recompute_phash`, `regenerate_thumbnail`, `convert_to_jxl`) for defense-in-depth — a no-op under default config (all three default to `"administrator"`, the rank ceiling, so they can never fail *any* possible `post_view` value), but a real gap if an admin ever reconfigures one of them to a lower rank than `post_view`. Added `post/unauthorized` test (list/edit/edit_source) |
| 6g | **DONE** (2026-08-23) | `api/upload.rs`, `content/download.rs`, `content/mod.rs`, `api/pool.rs` | 26 + 9 + 19 lines (+ our own extension) | Confirmed `Action::UploadUseDownloader` was defined in the `Action` enum and `config.toml.dist` (default `"power"`) but **never actually checked anywhere in the code** — any user able to trigger a URL-based upload could make the server fetch arbitrary URLs regardless of this privilege. Deviated from upstream's exact typing: threaded `&Context` (not the full `&Ctx` with connection pool) through `download::from_url`/`Content::save`/`Content::thumbnail`, since the privilege check only needs `client`+`config` — this made updating `download.rs`'s existing SSRF unit tests much simpler (just construct a bare `Context`, no live DB pool needed) while still working via `Deref` coercion at the 2 call sites that still hold a full `Ctx`. **Our own extension**: applied the identical fix to `download::archive_from_url` (the CBZ-import URL fetch main added independently) and its `pool.rs` call site — same arbitrary-fetch exposure, upstream has no equivalent function to have fixed |

**After each sub-item:** run `cargo check` + `cargo clippy` + full test suite in an ephemeral podman
container (see earlier items for the exact pattern — pull `rust:1.95-bookworm`, install
`build-essential cmake nasm pkg-config perl git postgresql`, set up a local `oxi_test` role/db, write
`/.env`), add a few new `#[tokio::test]` cases per file confirming an unauthorized (view-privilege-less)
client is rejected on list/edit, then commit that sub-item alone before moving to the next. Update this
table's Status column as you go so a future session can resume from exactly where this one stopped.

**Consolidated verification (2026-08-23):** 6c and 6d were implemented by parallel fork subagents while
6e/6f/6g were done directly; all five were then verified together in one podman container (`cargo check`
clean, `cargo clippy --all-targets` matching the established 36 bin / 40 test warning baseline exactly —
no new warnings across ~13 touched files, and a full `cargo test -- --test-threads=4` run). First test run
surfaced the `tag/get_siblings_*` fixture gap described in the 6d row above; after fixing both fixtures, a
second full run passed 115/115. Container destroyed after (`stop`/`rm -f`/`rmi -f`/`system prune -f`).

## Item #8 — missing visibility (blacklist/preferences) checks on mutation endpoints (DONE, split into sub-items below)

**Upstream commit:** `8e36712a` ("Preferences are now applied on edit and delete operations").
**Confirmed against `main` directly:** `verify_visibility`/blacklist-hiding helpers already exist in
`comment.rs`, `tag.rs`, `tag_category.rs`, and `post.rs` (each resource already applies its check to
`get`/`get_siblings`/`get_neighbors`), but are missing from every mutation endpoint that echoes the
resource back in its response (`update`/`rate`/`delete` for comments; `merge`/`update`/`delete` for tags;
`update`/`set_default`/`delete` for tag categories; `feature`/`merge`/`favorite`/`rate`/`update`/`delete`/
`unfavorite` for posts). **Bug:** a rank/privilege-restricted client can still read back a
blacklisted/hidden resource's state by sending a no-op edit, rate, or delete request and inspecting the
response, bypassing the same-shaped protection item #6 added for rank-based view privileges.

**Not a copy of upstream's diff** — `main` already diverged from upstream's pre-patch code in several of
these functions (own `merge`/`unfavorite`/`update_impl` implementations, `tagging_update` helper not
present upstream, double-`Option` thumbnail handling from item #7). Each sub-item below applies the same
*pattern* (call `verify_visibility`/equivalent at the top of the mutating transaction, before any state is
read or changed) adapted to `main`'s current code, not a line-for-line port.

**`main`'s own extra gap found while scoping this** (not present in upstream, so not part of `8e36712a`'s
diff): `post.rs`'s `unfavorite` is a diverged, simpler implementation than upstream's (single direct
`diesel::delete` + `returning`, no transaction closure) and has **no** `verify_visibility` call at all —
upstream's own `unfavorite` already had it before `8e36712a` (confirmed via `git show 8e36712a^`). Include
this fix in sub-item 8d alongside the others.

**Sub-items — each independently committable, do in this order (foundational → simple → most-diverged):**

| Sub-item | Status | Files | Functions | Notes |
|---|---|---|---|---|
| 8a | **DONE** (2026-08-24) | `api/comment.rs` | `update`, `rate`, `delete` | Added `verify_visibility(conn, &ctx, comment_id)?` at the top of each mutating transaction closure. `delete`'s closure already captured `ctx` by move; `update`/`rate` needed `let ctx = ctx.clone();` moved into the transaction, since `ctx` is still needed after for the trailing `CommentInfo::new_from_id` call. Added `comment/edit_of_blacklisted` and `comment/delete_of_blacklisted` fixtures/tests |
| 8b | **DONE** (2026-08-24) | `api/tag.rs` | `merge`, `update`, `delete` | `verify_visibility` already returns `tag_id` in `main`. `merge`'s local `get_tag_info` closure gained a `ctx: &Context` param, calling `verify_visibility` to get `tag_id` then looking up `last_edit_time` by id. `update`/`delete` call `verify_visibility` first, then look up by `tag::table.find(tag_id)` instead of by name+join. Dropped the now-unused top-level `SelectableHelper` import (matches upstream's own identical import cleanup in `8e36712a`, confirmed by the diff). Added `tag/edit_of_blacklisted`, `tag/merge_of_blacklisted`, `tag/delete_of_blacklisted` fixtures/tests |
| 8c | **DONE** (2026-08-24) | `api/tag_category.rs` | `update`, `set_default`, `delete` | `verify_visibility` already returns the full `TagCategory` in `main`. Replaced each function's manual `tag_category::table.filter(tag_category::name.eq(name)).first(conn)...` lookup with `verify_visibility(conn, &ctx, &name)?`. Added `tag_category/edit_of_blacklisted`, `tag_category/set_default_of_blacklisted`, `tag_category/delete_of_blacklisted` fixtures/tests |
| 8d | **DONE** (2026-08-24) | `api/post.rs` | `feature`, `merge`, `favorite`, `rate`, `update_impl`, `delete`, `unfavorite` | `feature`/`favorite`/`rate`/`delete` needed `let ctx = ctx.clone();` added to their transaction closures. `merge`'s `tagging_update` closure changed from `let config = Arc::clone(&ctx.config)` to `let ctx = ctx.clone();` (`Arc` import still used elsewhere in the file, kept). `update_impl`'s closure already captured `ctx` by clone — just added the `verify_visibility` call at the top. `unfavorite` (our own extra gap, see above) was converted from its direct non-transactional `diesel::delete(...).returning(...).get_result(...)` into a `connection_pool.transaction(...)` closure so `verify_visibility` runs first, matching `favorite`/`rate`. Added `post/edit_of_blacklisted`, `post/merge_of_blacklisted`, `post/delete_of_blacklisted` fixtures/tests |

**Key limitation discovered while writing tests:** `main`'s blacklist-hiding (`anonymous_preferences`) only
applies to `UserRank::Anonymous`, and the test harness's `UserRank::Anonymous` is always unauthenticated
(no `ctx.client.id`). Upstream supports *per-rank* preferences (its `blacklisted` test rates a hidden
comment as `UserRank::Regular`), which `main` never ported. As a result, endpoints that require a logged-in
client (`rate` for comments; `feature`/`favorite`/`rate`/`unfavorite` for posts) always hit `NotLoggedIn`
before reaching the new `verify_visibility` call when tested as Anonymous, so those specific call sites
could not get fixture-backed test coverage in this pass — the code fix is still correct and in place
(matches the pattern applied to every sibling function, and defends a real gap if `main` ever gains
per-rank preferences or an admin-demoted logged-in "Anonymous" account), just untested. Documented inline
in each `preferences()` test with a comment explaining the gap.

**Verification (2026-08-24):** all four sub-items implemented and verified together in one podman
container (`cargo check` clean after removing the one now-unused `tag.rs` import; `cargo clippy
--all-targets` matching the established 36 bin / 40 test warning baseline exactly; `cargo test --
--test-threads=4` hit unrelated database-contention flakiness — `"__test" is being accessed by other
users"` — across ~80 unrelated tests, not caused by these changes; a rerun with `--test-threads=2` passed
115/115 cleanly, including all four `preferences()` tests carrying the new fixtures). Container destroyed
after (`stop`/`rm -f`/`rmi -f`/`system prune -f`).

## Round 2 (2026-09-27) — bulk cherry-pick of `master` through `0e9a7da0`

Round 1 (items 1–8 above) ported upstream fixes by hand. By September upstream had
161 commits past the fork point, so round 2 switched to `git cherry-pick -x` of every
wanted upstream commit, oldest first, resolving each conflict against `main`'s code.
Each upstream commit is kept as its own commit on `main` with its
`(cherry picked from commit …)` trailer, so `git log --grep 'cherry picked from'`
lists what has been taken.

- Last upstream commit of this round: `0e9a7da0` (2026-09-20).
- 101 upstream commits applied, plus fork-side follow-up commits for tests and config.
- Verified in podman (`rust:1.95-bookworm` + PostgreSQL 15): `cargo check`/`clippy` clean of errors,
  **150/150 tests passing** (123 before the round), client bundle builds with esbuild.

### Not ported, and why

| Upstream commit(s) | Reason |
|---|---|
| `846b656c` `d9107f2c` `81287297` `2ee0b375` `de6b69ed` `e49e3f65` `698ca3ff` `c616fd1c` `9cc21ee7` `e8d13f3f` `b9453912` `1fadaee0` `2c00f3c2` `c655b70c` `4740805f` `8e36712a` `e8d6c4a5` `f72a108b` `fc365f13` `75ec1b14` `571790bb` | Already ported in round 1 (items 1–8) or equivalent fix already on `main` |
| `f6c83a24` `4140ad2b` `8c6f4607` `70f6865b` `9ca69382` `bc53c4bc` `24dc009a` `90832f46` | `ffmpeg-sidecar` fixes; `main` dropped the sidecar for its own `content::ffmpeg` (timeouts, reaping, stdout draining) |
| `3d734b84` `37f7111c` `7f024d08` `99c018ff` `eea86886` `7b57f9c1` `c8eb8c25` `88ae0907` `78439da8` `cb20cc83` `7d3d38f5` `d232f50c` `83249cf3` `2f242b31` `3893b708` `4c77ab4c` `ae9767d8` `aee5d1bf` `587f034c` `0e9a7da0` `24c9fdff` | PDF / `Document` post type — skipped in round 2, ported later, see "PDF support" below |
| `3db55f0c` `738983c7` `abfbbb3b` | Upstream JPEG XL decoding through the `jxl` crate; `main` keeps jxl-oxide (decode) + libjxl (encode) |
| `5ab9b5fd` `b3106342` | Merge/version bump, empty test fix |
| `9ceb2cd1` `8ca37c38` | Empty after conflict resolution (`main` already had the result) |

### Deliberate divergences from upstream

- **Downloader**: `main` keeps its own SSRF-hardened downloader (per-request client pinned
  to a validated address, http+https; it had an `allow_lan_archive_downloads` opt-in for CBZ URLs until CBZ import was removed) instead
  of upstream's shared client with a filtering DNS resolver (https only). The
  `downloader` field from `1d37d126` was not added to `AppState`. The `[limits]`
  download settings (`download_timeout_minutes`, `download_connect_timeout_seconds`,
  `max_download_redirects`, `max_upload_size`) are wired into it; the overall download
  timeout therefore went from a hard-coded 60 s to 10 min.
- **FFmpeg**: `main`'s `content::ffmpeg` stays. Upstream's `--ffmpeg-path` argument and
  `limits.ffmpeg_timeout_seconds` are applied through `content::ffmpeg::configure` at
  startup. `FFMPEG_TIMEOUT` (env) still overrides the config value; the dist default is
  120 s (upstream uses 60 s).
- **`max_image_allocation` default stays at 256MB** (upstream raised it to 1GB in
  `dcdff3ba`). jxl-oxide peaks at roughly 9x the output size while decoding, so 1GB
  would bring back the out-of-memory risk fixed in `ce9e2f1e`.
- **Custom thumbnail detection** now follows upstream's `dae78aeb`: `PostHash` decides
  between custom and generated thumbnail from `custom_thumbnail_size` instead of the
  filesystem, and `main`'s per-bucket `read_dir` batching was removed. **After
  deploying, run the `reset_thumbnail_sizes` admin task once**, so posts whose size was
  zeroed by the old save bug (fixed in item 7) show their custom thumbnail again.
- **EXIF orientation** (`a3e088e3`) is applied in `main`'s `decode::image`, which also
  feeds `convert_posts_to_jxl` and upload transcoding. Before this, JXL conversion
  dropped the orientation of rotated JPEGs and deleted the original, so posts already
  converted from such JPEGs stay sideways and can only be fixed by hand or from a backup.
- `server/Dockerfile`, `docker-compose.yml` and `README.md` keep `main`'s versions.
- `api/user.rs` / `api/comment.rs` keep `main`'s action-based own/any privilege checks
  (see 6b and 6e); only the ordering fix from `f8647769` (privileges before version) was
  applied on top.
- `ProgressReporter` (`11429f10`) now reports on drop; `main`'s own admin tasks were
  given levels (`WARN` for failure counters) and their explicit final `report()` calls
  were removed.

### Tests

The `mod test` blocks of `server/src/api/*.rs` and the `server/test/request` tree match
upstream's final layout (`<resource>/<action>/<case>`, from `3f5ed51c`). Fork-only tests
were moved into it:

- `post/list/similar_{filtered,sorted}` (the `similar:` token)
- `post/convert_to_jxl/{typical,unauthorized,unsupported}`
- `post/recompute_phash/{typical,unauthorized}`
- `post/regenerate_thumbnail/{typical,unauthorized}`

`main`'s own round-1 fixtures for the blacklist and view-privilege checks (items 6 and
8) were replaced by upstream's equivalents (`*/blacklisted`, `*/view_unauthorized`).

## Round 3 (2026-12-22): cherry-picks of `0e9a7da0..81ac2b61`

Same method as round 2. All 10 upstream commits were taken, none skipped.

- **Last synced upstream commit: `81ac2b61`** (2026-12-10). The next round starts from
  `git log --reverse --no-merges 81ac2b61..master`.
- The toolchain is now Rust 1.100 (the code uses the `!` type, so older versions don't build).

Where the result differs from upstream:

- `7aa3277c`: `turndown` was also removed from `client/package-lock.json`, which upstream missed.
- `98e5884e`: the NGINX image keeps its `docker.io/` prefix, for Podman.
- `450fbc90`: FFmpeg stays at 8.1.1; the content/thumbnail URL getters keep returning plain vectors.
- `f2726120`, `240b021d`: the crate version stayed at 0.8.0 (since then it follows the fork's own tags, e.g. `0.9.10-mia`). `Cargo.lock` is upstream's plus the
  fork's own crates at the versions they already had.
- `489a6fe3`: only the update steps and notes that apply to the fork's compose files were taken.
- `af6e6113`: only the task itself was taken in `admin/post.rs`, not the log rewording. Added a test.
- `81ac2b61`: applied on top of the fork's own/any privilege checks in `api/user.rs`.

## Known merge-conflict hotspots

Files touched by both histories since the fork point — expect conflicts if any
future rebase/merge is attempted, review carefully when porting individual
fixes that touch these:

`content/decode.rs`, `content/download.rs`, `content/cache.rs`, `content/hash.rs`
(heaviest — JXL/pHash core), `api/post.rs`, `admin/post.rs`, `admin/mod.rs`,
`model/enums.rs`, `config.rs`, `search/post.rs`, `resource/post.rs`,
`update/post.rs`, `Cargo.toml`/`Cargo.lock`, `Dockerfile`, `docker-compose.yml`.

## PDF support (2026-12-22, branch `pdf-support`)

Ported as one change from upstream's merge `938d3463` (the 20 commits between `3d734b84`
and `24c9fdff`), plus the docs commit `0e9a7da0`. Differences from upstream:

- **`MimeType` numbering**: these numbers are stored in the database. Upstream has PDF = 10
  and JXL = 11; this fork already stores JXL as 10, so PDF is 11 here. **Never take
  upstream's order for this enum**: existing JXL posts would turn into PDFs. The
  `stored_values_are_stable` test guards it.
- `PostType::from(MimeType)` is kept and maps PDF to `Document`, so PDFs are left out of JXL
  conversion, on-upload transcoding and the pHash merge tasks.
- The preview is at least 1 px on each side; upstream rounds very thin pages down to 0.
- The related-posts view and the pool reader show the thumbnail of a PDF, linked to its post.

No Content-Security-Policy was added for PDFs. A PDF with open actions, JavaScript, form
submission and an external image made no outside request in Chromium or Firefox, with or
without the header. `hayro` has no network code. Links inside a PDF still work when clicked.

Known limits: rendering has no timeout (FFmpeg has one), and a build without PDF support
can't read PDF posts, so delete them before going back to one.
