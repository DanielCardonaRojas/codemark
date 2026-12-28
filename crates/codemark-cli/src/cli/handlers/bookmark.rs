//! Bookmark CRUD operations: add, show, remove, annotate, resolve.

use std::io::Read;

use crate::cli::output::{
    self, OutputMode, short_id, write_bookmark_markdown, write_json_success, write_success,
};
use crate::cli::*;
use codemark_core::engine::bookmark::{
    Annotation, Bookmark, BookmarkComment, BookmarkFilter, BookmarkHealth, Resolution,
    ResolutionMethod, Tag,
};
use codemark_core::engine::{hash, health, resolution};
use codemark_core::error::{Error, Result};
use codemark_core::git::context as git_context;
use codemark_core::parser::languages::{Language, ParseCache};
use codemark_core::query::generator as qgen;

use super::{
    add_bookmark_to_collection, find_bookmark, generate_embedding_for_bookmark, now_iso,
    open_all_dbs, open_db_for_write, resolve_batch, resolve_identity,
    resolve_or_create_repo_metadata, write_resolution_output,
};
use codemark_core::storage::Workspace;

/// Build a flat list of `BookmarkComment`s from repeatable `--comment` values.
///
/// Comments are durable, markdown-bodied discussion entries (tasks, tickets,
/// debugging notes) authored by `author`. They are stored separately from
/// annotations/notes, which explain the code itself.
fn build_comments(bookmark_id: &str, bodies: &[String], author: &str) -> Vec<BookmarkComment> {
    bodies
        .iter()
        .map(|body| BookmarkComment {
            created_at: now_iso(),
            ..BookmarkComment::new(bookmark_id, author, body.clone())
        })
        .collect()
}

/// Add a new bookmark from a file range or git hunk.
pub async fn handle_add(cli: &Cli, mode: &OutputMode, args: &AddArgsOriginal) -> Result<()> {
    let lang = resolve_language(args.lang.as_deref(), &args.file)?;
    let (abs_path, rel_path, checkout) = resolve_file_path(&args.file)?;

    let mut parser = codemark_core::parser::languages::Parser::new(lang.clone())?;
    // `Parser::new` may fall back to the built-in when a dynamic override fails
    // to load, so the grammar that actually parsed this file is the parser's,
    // not the one we asked for. Record *that* one: a query generated against
    // the fallback must not be filed as the override's, or it would be run
    // against the override once it is repaired.
    let lang = parser.codemark_language().clone();
    let provider = codemark_core::vfs::LocalFileProvider;
    let (tree, source) = parser.parse_file(&abs_path, &provider).await?;
    let ts_lang = parser.language().clone();

    // Resolve byte range from --range or --hunk
    let byte_range = if let Some(ref hunk) = args.hunk {
        let (start_line, end_line) = super::parse_hunk(hunk)?;
        super::line_range_to_bytes(&source, start_line, end_line)?
    } else if let Some(ref range) = args.range {
        super::parse_range(range, &source)?
    } else {
        return Err(Error::Input("either --range or --hunk is required".into()));
    };

    let generated =
        qgen::generate_query(&tree, source.as_bytes(), byte_range, &ts_lang, lang.profile())?;
    let content_hash = hash::content_hash(&source[generated.byte_range.0..generated.byte_range.1]);

    // Count matches for uniqueness info
    let match_count = codemark_core::query::matcher::run_query(
        &generated.query,
        &tree,
        source.as_bytes(),
        &ts_lang,
    )
    .map(|m| m.len())
    .unwrap_or(0);

    // Compute the line range of the target for display
    let target_start_line = super::byte_to_line(&source, generated.byte_range.0);
    let target_end_line = super::byte_to_line(&source, generated.byte_range.1.saturating_sub(1));
    warn_if_not_unique(match_count, target_start_line, target_end_line);

    if args.dry_run {
        return write_dry_run(
            mode,
            &generated,
            &content_hash,
            &rel_path,
            target_start_line,
            target_end_line,
            match_count,
        );
    }

    let db = open_db_for_write(cli)?;
    let cwd = std::env::current_dir()?;
    let commit_hash = git_context::detect_context(&cwd).and_then(|ctx| ctx.head_commit);

    // Resolve identity and create/update repo metadata
    let config = super::load_config(cli);
    let (db_owner_email, db_owner_name) = resolve_identity(&config);
    let repo_id = match resolve_or_create_repo_metadata(
        &db,
        &config,
        &db_owner_email,
        db_owner_name.as_deref(),
    ) {
        Ok(id) => id,
        Err(e) => {
            eprintln!("codemark: warning: failed to record repo metadata: {e}");
            None
        }
    };

    let bookmark_id = uuid::Uuid::new_v4().to_string();
    let bookmark = Bookmark {
        id: bookmark_id.clone(),
        query: generated.query.clone(),
        language: lang.to_string(),
        // Record *which* grammar generated this query, not just its name: a
        // dynamic grammar can share a name with the built-in it overrides, so
        // resolution needs the identity to ask for the same one back.
        grammar_source: Some(lang.identity()),
        forked_from: None,
        // A file read from a linked worktree keeps opening there (#395).
        branch: checkout.worktree_branch.clone(),
        file_path: rel_path.clone(),
        content_hash: Some(content_hash.clone()),
        commit_hash: commit_hash.clone(),
        health: BookmarkHealth::Active,
        resolution_method: Some(ResolutionMethod::Exact),
        last_resolved_at: Some(now_iso()),
        stale_since: None,
        created_at: now_iso(),
        created_by: Some(args.created_by.clone()),
        current_resolution_id: None,
        repo_id,
        tags: Vec::new(),

        annotations: vec![],
        comments: vec![],
    };

    // Insert bookmark - will return existing ID if duplicate
    // A tour that already owns a fork of this code keeps adding to that fork;
    // otherwise insert (which returns the existing unforked row on a duplicate).
    let existing_fork = match args.collection.as_deref() {
        Some(coll) => db.find_fork_in_collection(coll, &bookmark.file_path, &bookmark.query)?,
        None => None,
    };
    let actual_bookmark_id = match existing_fork {
        Some(id) => id,
        None => db.insert_bookmark(&bookmark)?,
    };
    let is_new = actual_bookmark_id == bookmark_id;
    if !is_new {
        refuse_hash_collision(&db, &actual_bookmark_id, &content_hash, match_count)?;
        // Nothing is written yet: reusing a bookmark that opens in another
        // checkout would attach these notes to that checkout's code (#395).
        codemark_core::engine::new_bookmark::refuse_other_checkout(
            &db,
            &actual_bookmark_id,
            checkout.worktree_branch.as_deref(),
            args.collection.is_some(),
        )?;
    }

    // Insert annotations with notes and context if provided
    if !args.note.is_empty() || args.context.is_some() {
        let mut annotations = Vec::new();
        // If context is provided, attach it to the first note
        let first_note = args.note.first();
        if first_note.is_some() || args.context.is_some() {
            annotations.push(Annotation {
                id: uuid::Uuid::new_v4().to_string(),
                bookmark_id: actual_bookmark_id.clone(),
                added_at: now_iso(),
                added_by: Some(args.created_by.clone()),
                notes: first_note.cloned(),
                context: args.context.clone(),
                source: Some("cli".to_string()),
            });
        }
        // Additional notes without context
        for note in args.note.iter().skip(1) {
            annotations.push(Annotation {
                id: uuid::Uuid::new_v4().to_string(),
                bookmark_id: actual_bookmark_id.clone(),
                added_at: now_iso(),
                added_by: Some(args.created_by.clone()),
                notes: Some(note.clone()),
                context: None,
                source: Some("cli".to_string()),
            });
        }
        db.insert_annotations(&annotations)?;
    }

    // Insert comments if provided (durable markdown discussion entries)
    if !args.comment.is_empty() {
        let comments = build_comments(&actual_bookmark_id, &args.comment, &args.created_by);
        db.insert_comments(&comments)?;
    }

    // Insert tags if provided
    if !args.tag.is_empty() {
        let tags: Vec<Tag> = args
            .tag
            .iter()
            .map(|t| Tag {
                bookmark_id: actual_bookmark_id.clone(),
                tag: t.clone(),
                added_at: now_iso(),
                added_by: Some(args.created_by.clone()),
            })
            .collect();
        db.insert_tags(&tags)?;
    }

    // For output, we need the full bookmark with metadata
    let bookmark = db.get_bookmark(&actual_bookmark_id)?.unwrap();

    // Generate embedding for semantic search
    let config = super::load_config(cli);
    // Ignore embedding errors - shouldn't block bookmark creation
    let _ = generate_embedding_for_bookmark(cli, &config, &bookmark).await;

    // Record initial resolution as baseline (only if new bookmark)
    if is_new {
        let breadcrumbs = if let Some(node) = tree
            .root_node()
            .descendant_for_byte_range(generated.byte_range.0, generated.byte_range.1)
        {
            codemark_core::engine::breadcrumbs::extract_breadcrumbs(node, &source, lang, 3)
        } else {
            Vec::new()
        };
        let breadcrumbs_json =
            if breadcrumbs.is_empty() { None } else { serde_json::to_string(&breadcrumbs).ok() };

        // In the checkout the file was read from (`rel_path` is relative to it).
        let is_dirty = !git_context::is_file_clean(&checkout.root, &rel_path).unwrap_or(false);

        let initial_res = Resolution {
            is_dirty,
            id: uuid::Uuid::new_v4().to_string(),
            bookmark_id: actual_bookmark_id.clone(),
            resolved_at: now_iso(),
            health: BookmarkHealth::Active,
            commit_hash,
            method: ResolutionMethod::Exact,
            match_count: Some(match_count as i32),
            file_path: Some(bookmark.file_path.clone()),
            byte_range: Some(format!("{}-{}", generated.byte_range.0, generated.byte_range.1)),
            line_range: Some(format!("{}-{}", target_start_line, target_end_line)),
            content_hash: Some(content_hash.clone()),
            headline: None,
            snapshot: Some(source[generated.byte_range.0..generated.byte_range.1].to_string()),
            breadcrumbs: breadcrumbs_json,
        };
        let res_id = initial_res.id.clone();
        if db.insert_resolution_if_changed(&initial_res, config.storage.max_resolutions())? {
            db.update_bookmark_resolution_id(&actual_bookmark_id, &res_id)?;
        }
    }

    // Add to collection if specified
    let collection_name = if let Some(ref coll_name) = args.collection {
        add_bookmark_to_collection(&db, &actual_bookmark_id, coll_name)?
    } else {
        None
    };

    match mode {
        OutputMode::Json => {
            let mut json_data = serde_json::json!({
                "id": actual_bookmark_id,
                "query": generated.query,
                "node_type": generated.target_node_type,
                "name": generated.target_name,
                "lines": format!("{target_start_line}-{target_end_line}"),
                "content_hash": content_hash,
                "unique": match_count == 1,
                "created_by": bookmark.created_by,
                "new": is_new,
            });
            if let Some(ref coll) = collection_name {
                json_data["collection"] = serde_json::json!(coll);
            }
            write_json_success(&json_data)?;
        }
        _ => {
            let action = if is_new { "created" } else { "updated" };
            println!("Bookmark {action}: {}", output::short_id(&actual_bookmark_id));
            println!("  Node type: {}", generated.target_node_type);
            if let Some(ref name) = generated.target_name {
                println!("  Target: {name}");
            }
            println!("  Lines: {target_start_line}-{target_end_line}");
            if let Some(ref coll) = collection_name {
                println!("  Collection: {coll}");
            }
        }
    }
    Ok(())
}

/// Add a new bookmark from a text snippet provided on stdin.
pub async fn handle_add_from_snippet(
    cli: &Cli,
    mode: &OutputMode,
    args: &AddFromSnippetArgs,
) -> Result<()> {
    let lang = resolve_language(args.lang.as_deref(), &args.file)?;
    let (abs_path, rel_path, checkout) = resolve_file_path(&args.file)?;

    // Read snippet from stdin
    let mut snippet = String::new();
    std::io::stdin().read_to_string(&mut snippet)?;
    let snippet = snippet.trim();
    if snippet.is_empty() {
        return Err(Error::Input("no snippet provided on stdin".into()));
    }

    let mut parser = codemark_core::parser::languages::Parser::new(lang.clone())?;
    // The parser's grammar, not the requested one — see `handle_add`.
    let lang = parser.codemark_language().clone();
    let provider = codemark_core::vfs::LocalFileProvider;
    let (tree, source) = parser.parse_file(&abs_path, &provider).await?;
    let ts_lang = parser.language().clone();

    let offset =
        source.find(snippet).ok_or_else(|| Error::Input("snippet not found in file".into()))?;
    let byte_range = (offset, offset + snippet.len());

    let generated =
        qgen::generate_query(&tree, source.as_bytes(), byte_range, &ts_lang, lang.profile())?;
    let content_hash = hash::content_hash(&source[generated.byte_range.0..generated.byte_range.1]);

    let match_count = codemark_core::query::matcher::run_query(
        &generated.query,
        &tree,
        source.as_bytes(),
        &ts_lang,
    )
    .map(|m| m.len())
    .unwrap_or(0);

    let target_start_line = super::byte_to_line(&source, generated.byte_range.0);
    let target_end_line = super::byte_to_line(&source, generated.byte_range.1.saturating_sub(1));
    warn_if_not_unique(match_count, target_start_line, target_end_line);

    if args.dry_run {
        return write_dry_run(
            mode,
            &generated,
            &content_hash,
            &rel_path,
            target_start_line,
            target_end_line,
            match_count,
        );
    }

    let db = open_db_for_write(cli)?;
    let cwd = std::env::current_dir()?;
    let commit_hash = git_context::detect_context(&cwd).and_then(|ctx| ctx.head_commit);

    // Resolve identity and create/update repo metadata
    let config = super::load_config(cli);
    let (db_owner_email, db_owner_name) = resolve_identity(&config);
    let repo_id = match resolve_or_create_repo_metadata(
        &db,
        &config,
        &db_owner_email,
        db_owner_name.as_deref(),
    ) {
        Ok(id) => id,
        Err(e) => {
            eprintln!("codemark: warning: failed to record repo metadata: {e}");
            None
        }
    };

    let bookmark_id = uuid::Uuid::new_v4().to_string();
    let bookmark = Bookmark {
        id: bookmark_id.clone(),
        query: generated.query.clone(),
        language: lang.to_string(),
        // Record *which* grammar generated this query, not just its name: a
        // dynamic grammar can share a name with the built-in it overrides, so
        // resolution needs the identity to ask for the same one back.
        grammar_source: Some(lang.identity()),
        forked_from: None,
        // A file read from a linked worktree keeps opening there (#395).
        branch: checkout.worktree_branch.clone(),
        file_path: rel_path.clone(),
        content_hash: Some(content_hash.clone()),
        commit_hash: commit_hash.clone(),
        health: BookmarkHealth::Active,
        resolution_method: Some(ResolutionMethod::Exact),
        last_resolved_at: Some(now_iso()),
        stale_since: None,
        created_at: now_iso(),
        created_by: Some(args.created_by.clone()),
        current_resolution_id: None,
        repo_id,
        tags: Vec::new(),

        annotations: vec![],
        comments: vec![],
    };

    // Insert bookmark - will return existing ID if duplicate
    // A tour that already owns a fork of this code keeps adding to that fork;
    // otherwise insert (which returns the existing unforked row on a duplicate).
    let existing_fork = match args.collection.as_deref() {
        Some(coll) => db.find_fork_in_collection(coll, &bookmark.file_path, &bookmark.query)?,
        None => None,
    };
    let actual_bookmark_id = match existing_fork {
        Some(id) => id,
        None => db.insert_bookmark(&bookmark)?,
    };
    let is_new = actual_bookmark_id == bookmark_id;
    if !is_new {
        refuse_hash_collision(&db, &actual_bookmark_id, &content_hash, match_count)?;
        // Nothing is written yet: reusing a bookmark that opens in another
        // checkout would attach these notes to that checkout's code (#395).
        codemark_core::engine::new_bookmark::refuse_other_checkout(
            &db,
            &actual_bookmark_id,
            checkout.worktree_branch.as_deref(),
            args.collection.is_some(),
        )?;
    }

    // Insert annotations with notes and context if provided
    if !args.note.is_empty() || args.context.is_some() {
        let mut annotations = Vec::new();
        // If context is provided, attach it to the first note
        let first_note = args.note.first();
        if first_note.is_some() || args.context.is_some() {
            annotations.push(Annotation {
                id: uuid::Uuid::new_v4().to_string(),
                bookmark_id: actual_bookmark_id.clone(),
                added_at: now_iso(),
                added_by: Some(args.created_by.clone()),
                notes: first_note.cloned(),
                context: args.context.clone(),
                source: Some("cli".to_string()),
            });
        }
        // Additional notes without context
        for note in args.note.iter().skip(1) {
            annotations.push(Annotation {
                id: uuid::Uuid::new_v4().to_string(),
                bookmark_id: actual_bookmark_id.clone(),
                added_at: now_iso(),
                added_by: Some(args.created_by.clone()),
                notes: Some(note.clone()),
                context: None,
                source: Some("cli".to_string()),
            });
        }
        db.insert_annotations(&annotations)?;
    }

    // Insert comments if provided (durable markdown discussion entries)
    if !args.comment.is_empty() {
        let comments = build_comments(&actual_bookmark_id, &args.comment, &args.created_by);
        db.insert_comments(&comments)?;
    }

    // Insert tags if provided
    if !args.tag.is_empty() {
        let tags: Vec<Tag> = args
            .tag
            .iter()
            .map(|t| Tag {
                bookmark_id: actual_bookmark_id.clone(),
                tag: t.clone(),
                added_at: now_iso(),
                added_by: Some(args.created_by.clone()),
            })
            .collect();
        db.insert_tags(&tags)?;
    }

    // For output, we need the full bookmark with metadata
    let bookmark = db.get_bookmark(&actual_bookmark_id)?.unwrap();

    // Generate embedding for semantic search
    // Ignore embedding errors - shouldn't block bookmark creation
    let _ = generate_embedding_for_bookmark(cli, &config, &bookmark).await;

    // Record initial resolution as baseline (only if new bookmark)
    if is_new {
        let breadcrumbs = if let Some(node) = tree
            .root_node()
            .descendant_for_byte_range(generated.byte_range.0, generated.byte_range.1)
        {
            codemark_core::engine::breadcrumbs::extract_breadcrumbs(node, &source, lang, 3)
        } else {
            Vec::new()
        };
        let breadcrumbs_json =
            if breadcrumbs.is_empty() { None } else { serde_json::to_string(&breadcrumbs).ok() };

        // In the checkout the file was read from (`rel_path` is relative to it).
        let is_dirty = !git_context::is_file_clean(&checkout.root, &rel_path).unwrap_or(false);

        let initial_res = Resolution {
            is_dirty,
            id: uuid::Uuid::new_v4().to_string(),
            bookmark_id: actual_bookmark_id.clone(),
            resolved_at: now_iso(),
            health: BookmarkHealth::Active,
            commit_hash,
            method: ResolutionMethod::Exact,
            match_count: Some(match_count as i32),
            file_path: Some(bookmark.file_path.clone()),
            byte_range: Some(format!("{}-{}", generated.byte_range.0, generated.byte_range.1)),
            line_range: Some(format!("{}-{}", target_start_line, target_end_line)),
            content_hash: Some(content_hash.clone()),
            headline: None,
            snapshot: Some(source[generated.byte_range.0..generated.byte_range.1].to_string()),
            breadcrumbs: breadcrumbs_json,
        };
        let res_id = initial_res.id.clone();
        if db.insert_resolution_if_changed(&initial_res, config.storage.max_resolutions())? {
            db.update_bookmark_resolution_id(&actual_bookmark_id, &res_id)?;
        }
    }

    // Add to collection if specified
    let collection_name = if let Some(ref coll_name) = args.collection {
        add_bookmark_to_collection(&db, &actual_bookmark_id, coll_name)?
    } else {
        None
    };

    match mode {
        OutputMode::Json => {
            let mut json_data = serde_json::json!({
                "id": actual_bookmark_id,
                "query": generated.query,
                "node_type": generated.target_node_type,
                "name": generated.target_name,
                "content_hash": content_hash,
                "created_by": bookmark.created_by,
                "new": is_new,
            });
            if let Some(ref coll) = collection_name {
                json_data["collection"] = serde_json::json!(coll);
            }
            write_json_success(&json_data)?;
        }
        _ => {
            let action = if is_new { "created" } else { "updated" };
            println!("Bookmark {action}: {}", output::short_id(&actual_bookmark_id));
            if let Some(ref name) = generated.target_name {
                println!("  Target: {name}");
            }
            if let Some(ref coll) = collection_name {
                println!("  Collection: {coll}");
            }
        }
    }
    Ok(())
}

/// Add a new bookmark using an explicit tree-sitter query.
pub async fn handle_add_from_query(
    cli: &Cli,
    mode: &OutputMode,
    args: &AddFromQueryArgs,
) -> Result<()> {
    let lang = resolve_language(args.lang.as_deref(), &args.file)?;
    let (abs_path, rel_path, checkout) = resolve_file_path(&args.file)?;

    let mut parser = codemark_core::parser::languages::Parser::new(lang.clone())?;
    // The parser's grammar, not the requested one — see `handle_add`. The query
    // here is the caller's, but it was validated against this parser, so it is
    // this grammar the bookmark must be resolved against.
    let lang = parser.codemark_language().clone();
    let provider = codemark_core::vfs::LocalFileProvider;
    let (tree, source) = parser.parse_file(&abs_path, &provider).await?;
    let ts_lang = parser.language().clone();

    // Validate the query by running it
    let matches =
        codemark_core::query::matcher::run_query(&args.query, &tree, source.as_bytes(), &ts_lang)
            .map_err(|e| Error::Input(format!("invalid tree-sitter query: {e}")))?;

    if matches.is_empty() {
        return Err(Error::Input("query does not match any nodes in the file".into()));
    }

    // Use the first match's content for hashing
    let first_match = &matches[0];
    let content_hash = hash::content_hash(&first_match.node_text);

    // Get the match info for output
    let target_start_line = first_match.start_point.0 + 1;
    let target_end_line = first_match.end_point.0 + 1;
    let byte_range = first_match.byte_range;

    // Extract node type from the query (first identifier after opening paren)
    let node_type = args
        .query
        .trim()
        .strip_prefix('(')
        .and_then(|s| s.split_whitespace().next())
        .unwrap_or("unknown")
        .to_string();

    if args.dry_run {
        return write_dry_run(
            mode,
            &codemark_core::query::generator::GeneratedQuery {
                query: args.query.clone(),
                byte_range,
                target_node_type: node_type.clone(),
                target_name: None,
            },
            &content_hash,
            &rel_path,
            target_start_line,
            target_end_line,
            matches.len(),
        );
    }

    let db = open_db_for_write(cli)?;
    let cwd = std::env::current_dir()?;
    let commit_hash = git_context::detect_context(&cwd).and_then(|ctx| ctx.head_commit);

    // Resolve identity and create/update repo metadata
    let config = super::load_config(cli);
    let (db_owner_email, db_owner_name) = resolve_identity(&config);
    let repo_id = match resolve_or_create_repo_metadata(
        &db,
        &config,
        &db_owner_email,
        db_owner_name.as_deref(),
    ) {
        Ok(id) => id,
        Err(e) => {
            eprintln!("codemark: warning: failed to record repo metadata: {e}");
            None
        }
    };

    let bookmark_id = uuid::Uuid::new_v4().to_string();
    let bookmark = Bookmark {
        id: bookmark_id.clone(),
        query: args.query.clone(),
        language: lang.to_string(),
        // Record *which* grammar generated this query, not just its name: a
        // dynamic grammar can share a name with the built-in it overrides, so
        // resolution needs the identity to ask for the same one back.
        grammar_source: Some(lang.identity()),
        forked_from: None,
        // A file read from a linked worktree keeps opening there (#395).
        branch: checkout.worktree_branch.clone(),
        file_path: rel_path.clone(),
        content_hash: Some(content_hash.clone()),
        commit_hash: commit_hash.clone(),
        health: BookmarkHealth::Active,
        resolution_method: Some(ResolutionMethod::Exact),
        last_resolved_at: Some(now_iso()),
        stale_since: None,
        created_at: now_iso(),
        created_by: Some(args.created_by.clone()),
        current_resolution_id: None,
        repo_id,
        tags: Vec::new(),

        annotations: vec![],
        comments: vec![],
    };

    // Insert bookmark - will return existing ID if duplicate
    // A tour that already owns a fork of this code keeps adding to that fork;
    // otherwise insert (which returns the existing unforked row on a duplicate).
    let existing_fork = match args.collection.as_deref() {
        Some(coll) => db.find_fork_in_collection(coll, &bookmark.file_path, &bookmark.query)?,
        None => None,
    };
    let actual_bookmark_id = match existing_fork {
        Some(id) => id,
        None => db.insert_bookmark(&bookmark)?,
    };
    let is_new = actual_bookmark_id == bookmark_id;
    if !is_new {
        // Nothing is written yet: reusing a bookmark that opens in another
        // checkout would attach these notes to that checkout's code (#395).
        codemark_core::engine::new_bookmark::refuse_other_checkout(
            &db,
            &actual_bookmark_id,
            checkout.worktree_branch.as_deref(),
            args.collection.is_some(),
        )?;
    }

    // Insert annotations with notes and context if provided
    if !args.note.is_empty() || args.context.is_some() {
        let mut annotations = Vec::new();
        // If context is provided, attach it to the first note
        let first_note = args.note.first();
        if first_note.is_some() || args.context.is_some() {
            annotations.push(Annotation {
                id: uuid::Uuid::new_v4().to_string(),
                bookmark_id: actual_bookmark_id.clone(),
                added_at: now_iso(),
                added_by: Some(args.created_by.clone()),
                notes: first_note.cloned(),
                context: args.context.clone(),
                source: Some("cli".to_string()),
            });
        }
        // Additional notes without context
        for note in args.note.iter().skip(1) {
            annotations.push(Annotation {
                id: uuid::Uuid::new_v4().to_string(),
                bookmark_id: actual_bookmark_id.clone(),
                added_at: now_iso(),
                added_by: Some(args.created_by.clone()),
                notes: Some(note.clone()),
                context: None,
                source: Some("cli".to_string()),
            });
        }
        db.insert_annotations(&annotations)?;
    }

    // Insert comments if provided (durable markdown discussion entries)
    if !args.comment.is_empty() {
        let comments = build_comments(&actual_bookmark_id, &args.comment, &args.created_by);
        db.insert_comments(&comments)?;
    }

    // Insert tags if provided
    if !args.tag.is_empty() {
        let tags: Vec<Tag> = args
            .tag
            .iter()
            .map(|t| Tag {
                bookmark_id: actual_bookmark_id.clone(),
                tag: t.clone(),
                added_at: now_iso(),
                added_by: Some(args.created_by.clone()),
            })
            .collect();
        db.insert_tags(&tags)?;
    }

    // For output, we need the full bookmark with metadata
    let bookmark = db.get_bookmark(&actual_bookmark_id)?.unwrap();

    // Generate embedding for semantic search
    // Ignore embedding errors - shouldn't block bookmark creation
    let _ = generate_embedding_for_bookmark(cli, &config, &bookmark).await;

    // Record initial resolution as baseline (only if new bookmark)
    if is_new {
        let breadcrumbs = if let Some(node) =
            tree.root_node().descendant_for_byte_range(byte_range.0, byte_range.1)
        {
            codemark_core::engine::breadcrumbs::extract_breadcrumbs(node, &source, lang, 3)
        } else {
            Vec::new()
        };
        let breadcrumbs_json =
            if breadcrumbs.is_empty() { None } else { serde_json::to_string(&breadcrumbs).ok() };

        // In the checkout the file was read from (`rel_path` is relative to it).
        let is_dirty = !git_context::is_file_clean(&checkout.root, &rel_path).unwrap_or(false);

        let initial_res = Resolution {
            is_dirty,
            id: uuid::Uuid::new_v4().to_string(),
            bookmark_id: actual_bookmark_id.clone(),
            resolved_at: now_iso(),
            health: BookmarkHealth::Active,
            commit_hash,
            method: ResolutionMethod::Exact,
            match_count: Some(matches.len() as i32),
            file_path: Some(bookmark.file_path.clone()),
            byte_range: Some(format!("{}-{}", byte_range.0, byte_range.1)),
            line_range: Some(format!("{}-{}", target_start_line, target_end_line)),
            content_hash: Some(content_hash.clone()),
            headline: None,
            snapshot: Some(source[byte_range.0..byte_range.1].to_string()),
            breadcrumbs: breadcrumbs_json,
        };
        let res_id = initial_res.id.clone();
        if db.insert_resolution_if_changed(&initial_res, config.storage.max_resolutions())? {
            db.update_bookmark_resolution_id(&actual_bookmark_id, &res_id)?;
        }
    }

    // Add to collection if specified
    let collection_name = if let Some(ref coll_name) = args.collection {
        add_bookmark_to_collection(&db, &actual_bookmark_id, coll_name)?
    } else {
        None
    };

    match mode {
        OutputMode::Json => {
            let mut json_data = serde_json::json!({
                "id": actual_bookmark_id,
                "query": args.query,
                "node_type": node_type,
                "content_hash": content_hash,
                "created_by": bookmark.created_by,
                "new": is_new,
            });
            if let Some(ref coll) = collection_name {
                json_data["collection"] = serde_json::json!(coll);
            }
            write_json_success(&json_data)?;
        }
        _ => {
            let action = if is_new { "created" } else { "updated" };
            println!("Bookmark {action}: {}", output::short_id(&actual_bookmark_id));
            println!("  Node type: {node_type}");
            if matches.len() > 1 {
                println!("  Warning: query matches {} nodes", matches.len());
            }
            if let Some(ref coll) = collection_name {
                println!("  Collection: {coll}");
            }
        }
    }
    Ok(())
}

/// Refuse to merge a fallback bookmark into an existing one for other code.
///
/// Bookmarks are unique per `(file_path, query)`, so adding code that shares
/// a query with an existing bookmark returns that bookmark. That is right for
/// the same code, but a fallback query (several look-alikes match, told apart
/// by content hash) is shared by every look-alike: the second one would get
/// the first one's bookmark, and its notes and collection membership would
/// attach to the wrong code. Nothing has been written yet when this runs.
fn refuse_hash_collision(
    db: &codemark_core::storage::db::Database,
    existing_id: &str,
    content_hash: &str,
    match_count: usize,
) -> Result<()> {
    if match_count <= 1 {
        return Ok(());
    }
    let Some(existing) = db.get_bookmark(existing_id)? else { return Ok(()) };
    if existing.content_hash.as_deref().is_none_or(|h| h == content_hash) {
        return Ok(());
    }
    Err(Error::AmbiguousQuery(format!(
        "bookmark {existing_id} already uses the same query for a look-alike of this code, \
         told apart only by content. Pass --query with a query unique to this code to \
         bookmark it separately."
    )))
}

/// Warn that a bookmark relies on its content hash to be found.
///
/// The generator accepts a query that matches several look-alikes when the
/// target's text tells it apart: resolution then picks the match by content
/// hash. That works until the target itself is edited, so say so.
fn warn_if_not_unique(match_count: usize, start_line: usize, end_line: usize) {
    if match_count > 1 {
        eprintln!(
            "codemark: warning: no query is unique to lines {start_line}-{end_line} \
             ({match_count} look-alikes match); the bookmark is told apart by its content \
             and may be lost when that code is edited. Pass --query to write a unique query."
        );
    }
}

fn write_dry_run(
    mode: &OutputMode,
    generated: &qgen::GeneratedQuery,
    content_hash: &str,
    file_path: &str,
    start_line: usize,
    end_line: usize,
    match_count: usize,
) -> Result<()> {
    match mode {
        OutputMode::Json => {
            write_json_success(&serde_json::json!({
                "dry_run": true,
                "node_type": generated.target_node_type,
                "name": generated.target_name,
                "file": file_path,
                "lines": format!("{start_line}-{end_line}"),
                "query": generated.query,
                "content_hash": content_hash,
                "unique": match_count == 1,
                "match_count": match_count,
            }))?;
        }
        _ => {
            println!("Dry run — bookmark would target:\n");
            println!("  Node type:  {}", generated.target_node_type);
            if let Some(ref name) = generated.target_name {
                println!("  Name:       {name}");
            }
            println!("  File:       {file_path}");
            println!("  Lines:      {start_line}-{end_line}");
            println!("  Hash:       {content_hash}");
            println!(
                "  Unique:     {} ({match_count} match{})",
                if match_count == 1 { "yes" } else { "no" },
                if match_count == 1 { "" } else { "es" }
            );
            println!("\n  Query:");
            for line in generated.query.lines() {
                println!("    {line}");
            }
            println!("\nNo bookmark created. Remove --dry-run to save.");
        }
    }
    Ok(())
}

/// Resolve one or more bookmarks and update their health and location.
pub async fn handle_resolve(cli: &Cli, mode: &OutputMode, args: &ResolveArgs) -> Result<()> {
    super::check_deprecated_status(&args.health, &args.status);
    let dbs = open_all_dbs(cli)?;

    if let Some(ref id) = args.id {
        // Single bookmark resolution — search across all DBs
        let (bm, db) = Workspace::find_bookmark_across(&dbs, id)?;
        let lang: Language = bm.grammar()?;
        let mut cache = ParseCache::new(lang.clone())?;
        let ts_lang = cache.language().clone();
        // Read it where it is checked out, as `show` does: a bookmark added
        // from a linked worktree records that worktree's branch (#395).
        let checkout = codemark_core::git::checkout::Worktrees::for_db(db.path())
            .checkout_for_bookmark(db, &bm);
        let provider = checkout.provider();

        let result =
            resolution::resolve(&bm, &mut cache, &ts_lang, db.path(), provider.as_ref()).await?;

        let config = super::load_config(cli);
        // In dry-run mode, skip database updates and just show the result
        if args.dry_run {
            return write_resolution_output(
                mode,
                &bm,
                &result,
                db.path(),
                &checkout,
                config.health.stale_days(),
            );
        }

        let days_since = health::days_since_resolution(bm.last_resolved_at.as_deref());
        let new_status = health::transition(
            bm.health,
            result.method,
            result.hash_matches,
            days_since,
            config.health.stale_days(),
        );

        let final_status = new_status;

        // Recompute health for affected collections
        if let Ok(ids) = db.list_collection_ids_for_bookmark(&bm.id) {
            for id in ids {
                if let Err(e) = db.recompute_collection_health(&id) {
                    eprintln!(
                        "codemark: warning: failed to recompute health for collection {}: {}",
                        id, e
                    );
                }
            }
        }

        let breadcrumbs_json = if result.breadcrumbs.is_empty() {
            None
        } else {
            serde_json::to_string(&result.breadcrumbs).ok()
        };

        // The checkout it was read from: its dirty state and its commit.
        let repo_base = match checkout.worktree_root() {
            Some(root) => root,
            None => db.path().parent().unwrap_or_else(|| db.path()),
        };
        let git_ctx = git_context::detect_context(repo_base);
        let repo_root = match checkout.worktree_root() {
            Some(root) => root.to_path_buf(),
            None => git_ctx
                .as_ref()
                .map(|ctx| ctx.repo_root.clone())
                .unwrap_or_else(|| repo_base.to_path_buf()),
        };
        let is_dirty = !git_context::is_file_clean(&repo_root, &result.file_path).unwrap_or(false);

        // Record resolution
        let res = Resolution {
            is_dirty,
            id: uuid::Uuid::new_v4().to_string(),
            bookmark_id: bm.id.clone(),
            resolved_at: now_iso(),
            health: final_status,
            commit_hash: git_ctx.and_then(|ctx| ctx.head_commit),
            method: result.method,
            match_count: Some(1),
            file_path: Some(result.file_path.clone()),
            byte_range: Some(format!("{}-{}", result.byte_range.0, result.byte_range.1)),
            line_range: Some(format!("{}-{}", result.start_line + 1, result.end_line + 1)),
            content_hash: Some(result.content_hash.clone()),
            headline: None,
            snapshot: Some(result.matched_text.clone()),
            breadcrumbs: breadcrumbs_json,
        };
        let res_id = res.id.clone();
        if db.insert_resolution_if_changed(&res, config.storage.max_resolutions())? {
            db.update_bookmark_resolution_id(&bm.id, &res_id)?;
        }

        write_resolution_output(
            mode,
            &bm,
            &result,
            db.path(),
            &checkout,
            config.health.stale_days(),
        )?;
    } else {
        // Batch resolution — fan out across all DBs
        let health_input = args.health.as_deref().or(args.status.as_deref());
        let filter = BookmarkFilter {
            tag: args.tag.clone(),
            health: super::parse_health_filter(health_input)?
                .or(Some(vec![BookmarkHealth::Active, BookmarkHealth::Drifted])),
            file_path: args.file.as_ref().map(|p| p.to_string_lossy().to_string()),
            language: args.lang.clone(),
            collection: args.collection.clone(),
            ..Default::default()
        };
        let config = super::load_config(cli);
        let mut all_results = Vec::new();
        for (_label, db) in &dbs {
            let bookmarks = db.list_bookmarks(&filter)?;
            let results = resolve_batch(
                db,
                &bookmarks,
                &config,
                args.dry_run,
                &codemark_core::git::checkout::Checkout::Main,
            )
            .await?;
            all_results.extend(results);
        }
        super::write_batch_output(mode, &all_results)?;
    }
    Ok(())
}

/// Show detailed information and resolution history for a bookmark.
pub async fn handle_show(cli: &Cli, mode: &OutputMode, args: &ShowArgs) -> Result<()> {
    let dbs = open_all_dbs(cli)?;
    let (bm, db) = Workspace::find_bookmark_across(&dbs, &args.id)?;
    let resolutions = db.list_resolutions(&bm.id, 5)?;

    // Compute UI status at the presentation boundary
    let ui_status = codemark_core::engine::projection::compute_bookmark_ui_status(
        &bm,
        db,
        args.current_head.as_deref(),
    )
    .ok();

    match mode {
        OutputMode::Json => {
            let mut json = serde_json::to_value(&bm).unwrap_or_default();
            if let Some(obj) = json.as_object_mut()
                && let Some(ref status) = ui_status
            {
                obj.insert("ui_status".to_string(), serde_json::json!(status.to_string()));
            }
            write_json_success(&serde_json::json!({
                "bookmark": json,
                "resolutions": resolutions,
            }))?;
        }
        OutputMode::Markdown => {
            let repo_path = db.path().parent().unwrap_or_else(|| db.path());
            write_bookmark_markdown(&bm, &resolutions, repo_path, args.current_head.as_deref())?;
        }
        _ => {
            println!("ID:          {}", bm.id);
            println!("File:        {}", bm.file_path);
            println!("Language:    {}", bm.language);
            println!("Health:      {}", bm.health);
            if let Some(ref status) = ui_status {
                println!("UI Status:   {}", status);
            }
            if !bm.tags.is_empty() {
                println!("Tags:        {}", bm.tags.join(", "));
            }
            // Display annotations (notes and context)
            for ann in &bm.annotations {
                if let Some(ref note) = ann.notes {
                    println!("Note:        {note}");
                }
                if let Some(ref ctx) = ann.context {
                    println!("Context:     {ctx}");
                }
                if let Some(ref added_by) = ann.added_by {
                    println!("  (by {added_by}, {})", ann.added_at);
                }
            }
            if let Some(ref method) = bm.resolution_method {
                println!("Resolution:  {method}");
            }
            if let Some(ref resolved) = bm.last_resolved_at {
                println!("Resolved at: {resolved}");
            }
            if let Some(breadcrumbs) = resolutions
                .first()
                .and_then(|r| r.breadcrumbs.as_ref())
                .and_then(|s| {
                    serde_json::from_str::<Vec<codemark_core::engine::breadcrumbs::Breadcrumb>>(s)
                        .ok()
                })
                .filter(|bc| !bc.is_empty())
            {
                let bc_str = breadcrumbs
                    .iter()
                    .map(|b| format!("{}:{}", b.line, b.text))
                    .collect::<Vec<_>>()
                    .join(" › ");
                println!("Context:     {bc_str}");
            }

            if let Some(ref commit) = bm.commit_hash {
                println!("Commit:      {}", &commit[..commit.len().min(8)]);
            }
            println!("Created:     {}", bm.created_at);
            println!("\nQuery:");
            println!("{}", bm.query);

            if !resolutions.is_empty() {
                println!("\nResolution history:");
                for r in &resolutions {
                    println!(
                        "  {} | {} | {}",
                        r.resolved_at,
                        r.method,
                        r.file_path.as_deref().unwrap_or("-")
                    );
                }
            }
        }
    }
    Ok(())
}

/// Remove one or more bookmarks from the database.
pub async fn handle_remove(cli: &Cli, mode: &OutputMode, args: &RemoveArgs) -> Result<()> {
    let db = open_db_for_write(cli)?;
    let mut removed = 0;
    let mut not_found = 0;

    // Deleting a bookmark removes it from every collection it's a step in.
    // Copies make shared steps common, so refuse that unless asked, and say
    // which tours would lose the step. Checked up front so nothing is half-done.
    if !args.force {
        let mut shared = Vec::new();
        for id_input in &args.ids {
            if let Ok(bm) = find_bookmark(&db, super::extract_id(id_input)) {
                let names: Vec<String> =
                    db.list_collections_for_bookmark(&bm.id)?.into_iter().map(|c| c.name).collect();
                if names.len() > 1 {
                    shared.push(format!("{} ({})", &bm.id[..bm.id.len().min(8)], names.join(", ")));
                }
            }
        }
        if !shared.is_empty() {
            return Err(Error::Input(format!(
                "these bookmarks are steps in more than one collection and would be removed from all of them: {}. \
                 Use `collection remove` to drop a step from one tour, or pass --force",
                shared.join("; ")
            )));
        }
    }

    for id_input in &args.ids {
        let id = super::extract_id(id_input);
        match find_bookmark(&db, id) {
            Ok(bm) => {
                db.delete_bookmark(&bm.id)?;
                removed += 1;
            }
            Err(_) => {
                not_found += 1;
                eprintln!("codemark: bookmark not found: {id}");
            }
        }
    }

    write_success(
        mode,
        &format!("Removed {removed} bookmark{}", if removed == 1 { "" } else { "s" }),
    )?;

    if not_found > 0 {
        return Err(Error::Input(format!("{not_found} bookmark(s) not found")));
    }
    Ok(())
}

/// Add notes, context, or tags to an existing bookmark.
pub async fn handle_annotate(cli: &Cli, mode: &OutputMode, args: &AnnotateArgs) -> Result<()> {
    let db = open_db_for_write(cli)?;

    // Validate that at least one of note, comment, context, or tag is provided
    if args.note.is_empty()
        && args.comment.is_empty()
        && args.context.is_none()
        && args.tag.is_empty()
    {
        return Err(Error::Input(
            "At least one of --note, --comment, --context, or --tag must be provided".to_string(),
        ));
    }

    // Find the bookmark
    let id = super::extract_id(&args.id);
    let mut bm = find_bookmark(&db, id)?;
    // What the embedding text is built from before this annotate (see below).
    let tags_before = bm.tags.clone();
    let had_annotation = !bm.annotations.is_empty();

    // Track inserted annotations for output
    let mut inserted_annotation_count = 0;

    // Create annotations if notes or context is provided
    if !args.note.is_empty() || args.context.is_some() {
        let mut annotations = Vec::new();
        // If context is provided, attach it to the first note
        let first_note = args.note.first();
        if first_note.is_some() || args.context.is_some() {
            annotations.push(Annotation {
                id: uuid::Uuid::new_v4().to_string(),
                bookmark_id: bm.id.clone(),
                added_at: now_iso(),
                added_by: Some(args.added_by.clone()),
                notes: first_note.cloned(),
                context: args.context.clone(),
                source: Some(args.source.clone()),
            });
        }
        // Additional notes without context
        for note in args.note.iter().skip(1) {
            annotations.push(Annotation {
                id: uuid::Uuid::new_v4().to_string(),
                bookmark_id: bm.id.clone(),
                added_at: now_iso(),
                added_by: Some(args.added_by.clone()),
                notes: Some(note.clone()),
                context: None,
                source: Some(args.source.clone()),
            });
        }
        inserted_annotation_count = annotations.len();
        db.insert_annotations(&annotations)?;

        // Re-fetch bookmark to get updated annotations
        bm = find_bookmark(&db, id)?;
    }

    // Add comments if provided (durable markdown discussion entries)
    if !args.comment.is_empty() {
        let comments = build_comments(&bm.id, &args.comment, &args.added_by);
        db.insert_comments(&comments)?;

        // Re-fetch bookmark to get updated comments
        bm = find_bookmark(&db, id)?;
    }

    // Add tags if provided
    if !args.tag.is_empty() {
        let tags: Vec<Tag> = args
            .tag
            .iter()
            .map(|t| Tag {
                bookmark_id: bm.id.clone(),
                tag: t.clone(),
                added_at: now_iso(),
                added_by: Some(args.added_by.clone()),
            })
            .collect();
        db.insert_tags(&tags)?;

        // Re-fetch bookmark to get updated tags
        bm = find_bookmark(&db, id)?;
    }

    // The embedding text is the tags plus the *first* annotation's note and
    // context (`SemanticRepo::prepare_bookmark_text`). Refresh the vector when
    // that text changes, i.e. the tag set changed or this added the first
    // annotation, so semantic search (and the vectors `tour copy`/`move` copy
    // onto forks) stay current without re-running the model for follow-up notes
    // or comments. Embedding failures never fail the annotate.
    let fresh = find_bookmark(&db, id)?;
    let tags_changed = {
        let (mut a, mut b) = (tags_before.clone(), fresh.tags.clone());
        a.sort();
        b.sort();
        a != b
    };
    let first_annotation = !had_annotation && !fresh.annotations.is_empty();
    if tags_changed || first_annotation {
        tracing::debug!(
            target: "codemark::embeddings",
            bookmark_id = %fresh.id,
            tags_changed,
            first_annotation,
            "refreshing bookmark embedding after annotate"
        );
        let config = super::load_config(cli);
        let _ = generate_embedding_for_bookmark(cli, &config, &fresh).await;
    }

    match mode {
        OutputMode::Json => {
            write_json_success(&serde_json::json!({
                "id": bm.id,
                "short_id": short_id(&bm.id),
                "file_path": bm.file_path,
                "language": bm.language,
                "health": bm.health,
                "status": bm.health,
                "tags": bm.tags,
                "annotations": bm.annotations,
                "comments": bm.comments,
                "created_at": bm.created_at,
            }))?;
        }
        _ => {
            println!("Annotated bookmark: {}", short_id(&bm.id));
            println!("  File: {}", bm.file_path);
            println!("  Language: {}", bm.language);
            println!("  Health: {}", bm.health);
            if !bm.tags.is_empty() {
                println!("  Tags: {}", bm.tags.join(", "));
            }
            // Show the count of newly added annotations
            if inserted_annotation_count > 0 {
                println!(
                    "  Added {} annotation{}",
                    inserted_annotation_count,
                    if inserted_annotation_count == 1 { "" } else { "s" }
                );
            }
            // Show the newly added annotation (last one)
            let latest_ann = bm.annotations.last();
            if let Some(ann) = latest_ann {
                if let Some(ref note) = ann.notes {
                    println!("  Latest note: {}", note);
                }
                if let Some(ref ctx) = ann.context {
                    println!("  Context: {}", ctx);
                }
                println!("  Added by: {}", ann.added_by.as_deref().unwrap_or("unknown"));
            }
            // Show the count of newly added comments
            if !args.comment.is_empty() {
                println!(
                    "  Added {} comment{}",
                    args.comment.len(),
                    if args.comment.len() == 1 { "" } else { "s" }
                );
            }
            // Show newly added tags
            let added_tags: Vec<&str> = args.tag.iter().map(|t| t.as_str()).collect();
            if !added_tags.is_empty() {
                println!("  Tags: {}", added_tags.join(", "));
            }
        }
    }

    Ok(())
}

// Helper functions for the bookmark module

fn resolve_language(lang_flag: Option<&str>, file: &std::path::Path) -> Result<Language> {
    if let Some(lang) = lang_flag {
        return lang.parse();
    }
    let ext = file.extension().and_then(|e| e.to_str()).ok_or_else(|| {
        Error::Input(format!(
            "cannot infer language from '{}'; use --lang to specify",
            file.display()
        ))
    })?;
    Language::from_extension(ext).ok_or_else(|| {
        // A language that was built in before 0.8.0 is a known grammar that
        // just isn't installed yet — say which one, so it can be installed.
        match Language::unbundled_grammar_for_extension(ext) {
            Some(name) => Error::GrammarNotInstalled { language: name.to_string() },
            None => Error::Input(format!(
                "cannot infer language from extension '.{ext}'; use --lang to specify"
            )),
        }
    })
}

/// The file's absolute path, its repo-relative path, and the checkout that
/// path is relative to (the linked worktree the file is in, else the main
/// checkout; the current directory outside git).
fn resolve_file_path(
    file: &std::path::Path,
) -> Result<(std::path::PathBuf, String, git_context::FileCheckout)> {
    let abs =
        if file.is_absolute() { file.to_path_buf() } else { std::env::current_dir()?.join(file) };
    if !abs.exists() {
        return Err(Error::Input(format!("file not found: {}", file.display())));
    }
    let cwd = std::env::current_dir()?;
    let (rel, checkout) = if let Some(ctx) = git_context::detect_context(&cwd) {
        // From the checkout the file is in: `ctx.repo_root` is the main
        // checkout (it holds the shared database), so a file in a linked
        // worktree measured from there gained a `.worktrees/<name>/` prefix,
        // or wasn't "under the repo root" at all (#395).
        let checkout = git_context::checkout_for_file(&ctx.repo_root, &abs);
        (git_context::relative_to_root(&checkout.root, &abs)?, checkout)
    } else {
        let checkout = git_context::FileCheckout { root: cwd, worktree_branch: None };
        (file.to_string_lossy().to_string(), checkout)
    };
    Ok((abs, rel, checkout))
}
