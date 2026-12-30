//! Collection management: create, delete, add, remove, list, show, resolve, reorder.

use std::io::Write;

use crate::cli::output::{
    self, CollectionWithCount, OutputMode, write_json_success, write_success,
};
use crate::cli::*;
use codemark_core::engine::bookmark::{
    BookmarkFilter, BookmarkHealth, Collection, CollectionLink, CollectionLinkKind, CollectionTag,
    Visibility,
};
use codemark_core::error::{Error, Result};
use codemark_core::git::context as git_context;

use super::{
    find_bookmark, generate_embedding_for_collection, now_iso, open_all_dbs_with_extra_and_repos,
    open_db, open_db_for_write, resolve_batch,
};

/// Create a new bookmark collection.
pub async fn handle_collection_create(
    cli: &Cli,
    mode: &OutputMode,
    args: &CollectionCreateArgs,
) -> Result<()> {
    let mut db = open_db_for_write(cli)?;

    // A blank prompt is a mistake rather than an intent to store nothing: the
    // field is optional, so omitting the flag already records "no prompt".
    if args.prompt.as_ref().is_some_and(|p| p.trim().is_empty()) {
        return Err(Error::Input("--prompt cannot be empty; omit it instead".into()));
    }

    let cwd = std::env::current_dir()?;
    let git_ctx = codemark_core::git::context::detect_context(&cwd);
    let created_branch = git_ctx.as_ref().and_then(|ctx| ctx.branch_name.clone());

    // Resolve repo metadata for repo_id
    let config = super::load_config(cli);
    let (db_owner_email, db_owner_name) = super::resolve_identity(&config);
    let repo_id = match super::resolve_or_create_repo_metadata(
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

    // Get repo URL for repo_url field
    let repo_url = git_context::detect_repo_metadata(&cwd).and_then(|m| m.origin_url);

    let collection = Collection {
        id: uuid::Uuid::new_v4().to_string(),
        name: args.name.clone(),
        description: args.description.clone(),
        visibility: Visibility::Private,
        created_at: now_iso(),
        created_by: None,
        created_branch,
        published_at: None,
        published_commit_sha: None,
        repo_url,
        repo_id,
        status: None,
        health: None,
        health_computed_at: None,
        updated_at: None,
        imported_from_url: None,
        prompt: args.prompt.clone(),
    };
    db.insert_collection(&collection)?;

    // Add tags if provided
    if !args.tag.is_empty() {
        let now = now_iso();
        let tags: Vec<CollectionTag> = args
            .tag
            .iter()
            .map(|t| CollectionTag {
                collection_id: collection.id.clone(),
                tag: t.clone(),
                added_at: now.clone(),
                added_by: None,
            })
            .collect();
        db.insert_collection_tags(&tags)?;
    }

    // Add links if provided
    if !args.link.is_empty() {
        let now = now_iso();
        for link_str in &args.link {
            // Parse "url,label" format
            let parts: Vec<&str> = link_str.splitn(2, ',').collect();
            let url = parts.first().ok_or_else(|| {
                Error::Input(format!("invalid link format: '{}', expected 'url,label'", link_str))
            })?;
            let label = parts.get(1).unwrap_or(url).to_string();

            let link_obj = CollectionLink {
                id: uuid::Uuid::new_v4().to_string(),
                collection_id: collection.id.clone(),
                kind: CollectionLinkKind::Other,
                label,
                url: url.to_string(),
                sort_order: 0,
                added_at: now.clone(),
                added_by: None,
            };
            db.insert_collection_link(&link_obj)?;
        }
    }

    // Notes are not currently stored on collections - warn user
    if !args.note.is_empty() {
        eprintln!(
            "codemark: warning: --note is not yet persisted on collections; {} note(s) ignored",
            args.note.len()
        );
    }

    // Generate the semantic-search embedding now that name/description/tags are
    // persisted (tags are read from the DB when building the embedded text).
    // Ignore errors — embedding failure shouldn't block collection creation.
    let _ = generate_embedding_for_collection(&config, &mut db, &collection).await;

    write_success(mode, &format!("Collection '{}' created", args.name))?;
    Ok(())
}

/// Delete a bookmark collection and optionally its bookmarks.
pub async fn handle_collection_delete(
    cli: &Cli,
    mode: &OutputMode,
    args: &CollectionDeleteArgs,
) -> Result<()> {
    let mut db = open_db_for_write(cli)?;
    // Try by name first, then by ID prefix
    let collection = if let Some(c) = db.get_collection_by_name(&args.name)? {
        c
    } else {
        db.get_collection_by_id_prefix(&args.name)?
            .ok_or_else(|| Error::Input(format!("collection '{}' not found", args.name)))?
    };

    if args.with_bookmarks {
        let bm_count = db.delete_collection_recursive(&collection.id)?;
        write_success(
            mode,
            &format!("Collection '{}' and its {bm_count} bookmarks deleted", collection.name),
        )?;
    } else {
        let count = db.delete_collection_by_id(&collection.id)?;
        write_success(
            mode,
            &format!("Collection '{}' deleted ({count} bookmarks were in it)", collection.name),
        )?;
    }

    Ok(())
}

/// Add one or more bookmarks to a collection.
pub async fn handle_collection_add(
    cli: &Cli,
    mode: &OutputMode,
    args: &CollectionAddArgs,
) -> Result<()> {
    let mut db = open_db_for_write(cli)?;
    // Auto-create collection if it doesn't exist
    let (collection, created) = match db.get_collection_by_name(&args.name)? {
        Some(c) => (c, false),
        None => {
            let cwd = std::env::current_dir()?;
            let git_ctx = codemark_core::git::context::detect_context(&cwd);
            let created_branch = git_ctx.and_then(|ctx| ctx.branch_name);

            let c = Collection {
                id: uuid::Uuid::new_v4().to_string(),
                name: args.name.clone(),
                description: None,
                visibility: Visibility::Private,
                created_at: now_iso(),
                created_by: None,
                created_branch,
                published_at: None,
                published_commit_sha: None,
                repo_url: None,
                repo_id: None,
                status: None,
                health: None,
                health_computed_at: None,
                updated_at: None,
                imported_from_url: None,
                prompt: None,
            };
            db.insert_collection(&c)?;
            (c, true)
        }
    };
    let added = db.add_to_collection_at(&collection.id, &args.bookmark_ids, args.at)?;

    // Add tags if provided
    if !args.tag.is_empty() {
        let now = now_iso();
        let tags: Vec<CollectionTag> = args
            .tag
            .iter()
            .map(|t| CollectionTag {
                collection_id: collection.id.clone(),
                tag: t.clone(),
                added_at: now.clone(),
                added_by: None,
            })
            .collect();
        db.insert_collection_tags(&tags)?;
    }

    // Add links if provided
    if !args.link.is_empty() {
        let now = now_iso();
        for link_str in &args.link {
            // Parse "url,label" format
            let parts: Vec<&str> = link_str.splitn(2, ',').collect();
            let url = parts.first().ok_or_else(|| {
                Error::Input(format!("invalid link format: '{}', expected 'url,label'", link_str))
            })?;
            let label = parts.get(1).unwrap_or(url).to_string();

            let link_obj = CollectionLink {
                id: uuid::Uuid::new_v4().to_string(),
                collection_id: collection.id.clone(),
                kind: CollectionLinkKind::Other,
                label,
                url: url.to_string(),
                sort_order: 0,
                added_at: now.clone(),
                added_by: None,
            };
            db.insert_collection_link(&link_obj)?;
        }
    }

    // Notes are not currently stored on collections - warn user
    if !args.note.is_empty() {
        eprintln!(
            "codemark: warning: --note is not yet persisted on collections; {} note(s) ignored",
            args.note.len()
        );
    }

    // Recompute collection health after adding bookmarks
    if let Err(e) = db.recompute_collection_health(&collection.id) {
        eprintln!(
            "codemark: warning: failed to recompute health for collection {}: {}",
            collection.id, e
        );
    }

    // Refresh the semantic embedding when the collection was just created or its
    // tags changed — both alter the embedded name/description/tags text. Adding
    // bookmarks alone doesn't, so we skip the (model-loading) embed in that case.
    if created || !args.tag.is_empty() {
        let config = super::load_config(cli);
        let _ = generate_embedding_for_collection(&config, &mut db, &collection).await;
    }

    write_success(mode, &format!("Added {added} bookmarks to '{}'", args.name))?;
    Ok(())
}

/// Reorder bookmarks within a collection.
pub async fn handle_collection_reorder(
    cli: &Cli,
    mode: &OutputMode,
    args: &CollectionReorderArgs,
) -> Result<()> {
    let db = open_db_for_write(cli)?;
    // Try by name first, then by ID prefix
    let collection = if let Some(c) = db.get_collection_by_name(&args.name)? {
        c
    } else {
        db.get_collection_by_id_prefix(&args.name)?
            .ok_or_else(|| Error::Input(format!("collection '{}' not found", args.name)))?
    };

    db.reorder_collection(&collection.id, &args.bookmark_ids)?;
    write_success(
        mode,
        &format!("Reordered {} bookmarks in '{}'", args.bookmark_ids.len(), collection.name),
    )?;
    Ok(())
}

/// Remove one or more bookmarks from a collection.
pub async fn handle_collection_remove(
    cli: &Cli,
    mode: &OutputMode,
    args: &CollectionRemoveArgs,
) -> Result<()> {
    let db = open_db_for_write(cli)?;
    // Try by name first, then by ID prefix
    let collection = if let Some(c) = db.get_collection_by_name(&args.name)? {
        c
    } else {
        db.get_collection_by_id_prefix(&args.name)?
            .ok_or_else(|| Error::Input(format!("collection '{}' not found", args.name)))?
    };

    let removed = db.remove_from_collection(&collection.id, &args.bookmark_ids)?;
    if let Err(e) = db.recompute_collection_health(&collection.id) {
        eprintln!(
            "codemark: warning: failed to recompute health for collection {}: {}",
            collection.id, e
        );
    }
    write_success(mode, &format!("Removed {removed} bookmarks from '{}'", collection.name))?;
    Ok(())
}

/// List all bookmark collections.
pub async fn handle_collection_list(
    cli: &Cli,
    mode: &OutputMode,
    args: &CollectionListArgs,
) -> Result<()> {
    let dbs = if args.repo.is_empty() && cli.db.is_empty() {
        vec![("local".to_string(), open_db(cli)?)]
    } else {
        open_all_dbs_with_extra_and_repos(cli, &[], &args.repo)?
    };

    if let Some(ref bookmark_id) = args.bookmark {
        let bm = if dbs.len() == 1 {
            find_bookmark(&dbs[0].1, bookmark_id)?
        } else {
            // Search across all databases for the bookmark
            let mut found = None;
            for (_, db) in &dbs {
                if let Ok(b) = find_bookmark(db, bookmark_id) {
                    found = Some(b);
                    break;
                }
            }
            found.ok_or_else(|| Error::Input(format!("bookmark '{}' not found", bookmark_id)))?
        };

        // Collect collections from all databases that contain this bookmark
        let mut all_collections: Vec<(Collection, String)> = Vec::new();
        for (label, db) in &dbs {
            if let Ok(collections) = db.list_collections_for_bookmark(&bm.id) {
                for c in collections {
                    all_collections.push((c, label.clone()));
                }
            }
        }

        // Custom line format for bookmark's collections
        if let Some(ref template) = args.line_format {
            let mut stdout = std::io::stdout().lock();
            for (c, _label) in &all_collections {
                let short_id = output::short_id(&c.id);
                let line = template
                    .replace("{ID}", short_id)
                    .replace("{id}", short_id)
                    .replace("{NAME}", &c.name)
                    .replace("{name}", &c.name)
                    .replace(
                        "{HEALTH}",
                        &c.health
                            .as_ref()
                            .map(|h| h.to_string())
                            .unwrap_or_else(|| "-".to_string()),
                    )
                    .replace(
                        "{health}",
                        &c.health
                            .as_ref()
                            .map(|h| h.to_string())
                            .unwrap_or_else(|| "-".to_string()),
                    )
                    .replace("{DESCRIPTION}", c.description.as_deref().unwrap_or(""))
                    .replace("{description}", c.description.as_deref().unwrap_or(""))
                    .replace("{CREATED}", &c.created_at)
                    .replace("{created}", &c.created_at)
                    .replace("{BRANCH}", c.created_branch.as_deref().unwrap_or(""))
                    .replace("{branch}", c.created_branch.as_deref().unwrap_or(""));
                writeln!(stdout, "{line}")?;
            }
            return Ok(());
        }

        match mode {
            OutputMode::Json => {
                let collections: Vec<&Collection> =
                    all_collections.iter().map(|(c, _)| c).collect();
                write_json_success(&collections)?
            }
            OutputMode::Table => {
                let mut table = comfy_table::Table::new();
                table.set_header(vec!["Name", "Health", "Branch", "Description", "Created"]);
                for (c, _label) in &all_collections {
                    table.add_row(vec![
                        &c.name,
                        &c.health
                            .as_ref()
                            .map(|h| h.to_string())
                            .unwrap_or_else(|| "-".to_string()),
                        c.created_branch.as_deref().unwrap_or(""),
                        c.description.as_deref().unwrap_or(""),
                        &c.created_at,
                    ]);
                }
                println!("{table}");
            }
            _ => {
                let mut stdout = std::io::stdout().lock();
                for (c, _label) in &all_collections {
                    writeln!(
                        stdout,
                        "{}\t{}\t{}",
                        c.name,
                        c.created_branch.as_deref().unwrap_or(""),
                        c.description.as_deref().unwrap_or("")
                    )?;
                }
            }
        }
    } else {
        // Collect collections from all databases
        let mut all_collections: Vec<(Collection, usize, String)> = Vec::new();
        for (label, db) in &dbs {
            if let Ok(collections) = db.list_collections() {
                for (c, count) in collections {
                    all_collections.push((c, count, label.clone()));
                }
            }
        }

        // Sort by name for consistent output
        all_collections.sort_by(|a, b| a.0.name.cmp(&b.0.name));

        // Custom line format for collections with counts
        if let Some(ref template) = args.line_format {
            let mut stdout = std::io::stdout().lock();
            for (c, count, _label) in &all_collections {
                let short_id = output::short_id(&c.id);
                let line = template
                    .replace("{ID}", short_id)
                    .replace("{id}", short_id)
                    .replace("{NAME}", &c.name)
                    .replace("{name}", &c.name)
                    .replace(
                        "{HEALTH}",
                        &c.health
                            .as_ref()
                            .map(|h| h.to_string())
                            .unwrap_or_else(|| "-".to_string()),
                    )
                    .replace(
                        "{health}",
                        &c.health
                            .as_ref()
                            .map(|h| h.to_string())
                            .unwrap_or_else(|| "-".to_string()),
                    )
                    .replace("{COUNT}", &count.to_string())
                    .replace("{count}", &count.to_string())
                    .replace("{DESCRIPTION}", c.description.as_deref().unwrap_or(""))
                    .replace("{description}", c.description.as_deref().unwrap_or(""))
                    .replace("{CREATED}", &c.created_at)
                    .replace("{created}", &c.created_at)
                    .replace("{BRANCH}", c.created_branch.as_deref().unwrap_or(""))
                    .replace("{branch}", c.created_branch.as_deref().unwrap_or(""));
                writeln!(stdout, "{line}")?;
            }
            return Ok(());
        }

        match mode {
            OutputMode::Json => {
                let with_counts: Vec<CollectionWithCount> = all_collections
                    .iter()
                    .map(|(c, count, _)| CollectionWithCount::from((c.clone(), *count)))
                    .collect();
                write_json_success(&with_counts)?
            }
            OutputMode::Table => {
                let mut table = comfy_table::Table::new();
                table.set_header(vec![
                    "Name",
                    "Health",
                    "Bookmarks",
                    "Branch",
                    "Description",
                    "Created",
                ]);
                for (c, count, _label) in &all_collections {
                    table.add_row(vec![
                        c.name.clone(),
                        c.health.as_ref().map(|h| h.to_string()).unwrap_or_else(|| "-".to_string()),
                        count.to_string(),
                        c.created_branch.clone().unwrap_or_default(),
                        c.description.clone().unwrap_or_default(),
                        c.created_at.clone(),
                    ]);
                }
                println!("{table}");
            }
            _ => {
                let mut stdout = std::io::stdout().lock();
                for (c, count, _label) in &all_collections {
                    writeln!(
                        stdout,
                        "{}\t{}\t{}\t{}",
                        c.name,
                        count,
                        c.created_branch.as_deref().unwrap_or(""),
                        c.description.as_deref().unwrap_or("")
                    )?;
                }
            }
        }
    }
    Ok(())
}

/// Show all bookmarks in a collection.
pub async fn handle_collection_show(
    cli: &Cli,
    mode: &OutputMode,
    args: &CollectionShowArgs,
) -> Result<()> {
    let db = open_db(cli)?;
    // Try by name first, then by ID prefix
    let collection = if let Some(c) = db.get_collection_by_name(&args.name)? {
        c
    } else {
        db.get_collection_by_id_prefix(&args.name)?
            .ok_or_else(|| Error::Input(format!("collection '{}' not found", args.name)))?
    };

    match mode {
        OutputMode::Markdown => {
            // Render a full collection overview (description, tags, links, steps) so
            // agents can gather context from a collection in one shot. The bookmark
            // list (table/line/json) only surfaces per-bookmark rows, not collection
            // metadata, so markdown gets its own renderer.
            let bookmarks = db.list_bookmarks_in_collection(&collection.id)?;
            let tags = db
                .list_tags_for_collection(&collection.id)?
                .into_iter()
                .map(|t| t.tag)
                .collect::<Vec<_>>();
            let links = db.list_links_for_collection(&collection.id)?;
            let rendered = codemark_core::templates::render_collection_overview(
                &collection,
                &bookmarks,
                tags,
                &links,
            )
            .map_err(|e| Error::Input(format!("failed to render collection overview: {e}")))?;
            print!("{rendered}");
        }
        _ => {
            let filter =
                BookmarkFilter { collection_id: Some(collection.id), ..Default::default() };
            let bookmarks = db.list_bookmarks(&filter)?;
            output::write_bookmarks(mode, &bookmarks, None, None)?;
        }
    }
    Ok(())
}

/// Resolve all bookmarks in a collection.
pub async fn handle_collection_resolve(
    cli: &Cli,
    mode: &OutputMode,
    args: &CollectionResolveArgs,
) -> Result<()> {
    let db = open_db_for_write(cli)?;
    // Try by name first, then by ID prefix
    let collection = if let Some(c) = db.get_collection_by_name(&args.name)? {
        c
    } else {
        db.get_collection_by_id_prefix(&args.name)?
            .ok_or_else(|| Error::Input(format!("collection '{}' not found", args.name)))?
    };

    // Resolve against the worktree the collection's branch is checked out in.
    let checkout = codemark_core::git::checkout::Checkout::for_collection(db.path(), &collection);
    let filter = BookmarkFilter {
        collection_id: Some(collection.id),
        health: Some(vec![BookmarkHealth::Active, BookmarkHealth::Drifted]),
        ..Default::default()
    };
    let bookmarks = db.list_bookmarks(&filter)?;
    let config = super::load_config(cli);
    let results = resolve_batch(&db, &bookmarks, &config, false, &checkout).await?;
    super::write_batch_output(mode, &results)?;
    Ok(())
}

/// Handle collection tag subcommands.
pub async fn handle_collection_tag(
    cli: &Cli,
    mode: &OutputMode,
    args: &CollectionTagArgs,
) -> Result<()> {
    match &args.command {
        CollectionTagCommand::Add(add_args) => {
            let mut db = open_db_for_write(cli)?;
            let collection = db
                .get_collection_by_name(&add_args.name)?
                .ok_or_else(|| Error::Input(format!("collection '{}' not found", add_args.name)))?;

            let now = now_iso();
            let tags: Vec<CollectionTag> = add_args
                .tags
                .iter()
                .map(|t| {
                    Ok(CollectionTag {
                        collection_id: collection.id.clone(),
                        tag: codemark_core::engine::tag::validate_tag_name(t)?,
                        added_at: now.clone(),
                        added_by: None,
                    })
                })
                .collect::<Result<_>>()?;

            db.insert_collection_tags(&tags)?;

            // Tags are part of the embedded text, so refresh the embedding.
            let config = super::load_config(cli);
            let _ = generate_embedding_for_collection(&config, &mut db, &collection).await;

            write_success(
                mode,
                &format!("Added {} tags to collection '{}'", add_args.tags.len(), add_args.name),
            )?;
        }
        CollectionTagCommand::Rm(rm_args) => {
            let mut db = open_db_for_write(cli)?;
            let collection = db
                .get_collection_by_name(&rm_args.name)?
                .ok_or_else(|| Error::Input(format!("collection '{}' not found", rm_args.name)))?;

            for tag in &rm_args.tags {
                db.delete_collection_tag(&collection.id, tag)?;
            }

            // Tags are part of the embedded text, so refresh the embedding.
            let config = super::load_config(cli);
            let _ = generate_embedding_for_collection(&config, &mut db, &collection).await;

            write_success(
                mode,
                &format!("Removed {} tags from collection '{}'", rm_args.tags.len(), rm_args.name),
            )?;
        }
        CollectionTagCommand::List(list_args) => {
            let db = open_db(cli)?;
            let collection = db.get_collection_by_name(&list_args.name)?.ok_or_else(|| {
                Error::Input(format!("collection '{}' not found", list_args.name))
            })?;

            let tags = db.list_tags_for_collection(&collection.id)?;
            let filtered_tags: Vec<_> = if list_args.include_auto {
                tags
            } else {
                tags.into_iter().filter(|t| t.added_by.as_deref() != Some("__auto__")).collect()
            };

            match mode {
                OutputMode::Json => write_json_success(&filtered_tags)?,
                _ => {
                    let mut stdout = std::io::stdout().lock();
                    for t in filtered_tags {
                        if list_args.include_auto {
                            writeln!(stdout, "{}\t{}", t.tag, t.added_by.as_deref().unwrap_or(""))?;
                        } else {
                            writeln!(stdout, "{}", t.tag)?;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Handle collection link subcommands.
pub async fn handle_collection_link(
    cli: &Cli,
    mode: &OutputMode,
    args: &CollectionLinkArgs,
) -> Result<()> {
    match &args.command {
        CollectionLinkCommand::Add(add_args) => {
            let db = open_db_for_write(cli)?;
            let collection = db
                .get_collection_by_name(&add_args.name)?
                .ok_or_else(|| Error::Input(format!("collection '{}' not found", add_args.name)))?;

            let kind: CollectionLinkKind = add_args
                .kind
                .parse()
                .map_err(|_| Error::Input(format!("invalid link kind: {}", add_args.kind)))?;
            if kind == CollectionLinkKind::Collection
                && codemark_core::route::Route::collection_id(&add_args.url).is_none()
            {
                return Err(Error::Input(format!(
                    "a collection link needs a codemark://collection/<id> URL, got '{}'",
                    add_args.url
                )));
            }

            let link = CollectionLink {
                id: uuid::Uuid::new_v4().to_string(),
                collection_id: collection.id.clone(),
                kind,
                label: add_args.label.clone(),
                url: add_args.url.clone(),
                sort_order: add_args.position.unwrap_or(0),
                added_at: now_iso(),
                added_by: None,
            };

            db.insert_collection_link(&link)?;
            write_success(
                mode,
                &format!(
                    "Added link to collection '{}' (ID: {})",
                    add_args.name,
                    output::short_id(&link.id)
                ),
            )?;
        }
        CollectionLinkCommand::Rm(rm_args) => {
            let db = open_db_for_write(cli)?;
            let collection = db
                .get_collection_by_name(&rm_args.name)?
                .ok_or_else(|| Error::Input(format!("collection '{}' not found", rm_args.name)))?;

            let deleted = db.delete_collection_link(&rm_args.id, &collection.id)?;
            if deleted {
                write_success(mode, &format!("Removed link from collection '{}'", rm_args.name))?;
            } else {
                return Err(Error::Input(format!(
                    "link '{}' not found in collection '{}'",
                    rm_args.id, rm_args.name
                )));
            }
        }
        CollectionLinkCommand::List(list_args) => {
            let db = open_db(cli)?;
            let collection = db.get_collection_by_name(&list_args.name)?.ok_or_else(|| {
                Error::Input(format!("collection '{}' not found", list_args.name))
            })?;

            let links = db.list_links_for_collection(&collection.id)?;
            match mode {
                OutputMode::Json => write_json_success(&links)?,
                OutputMode::Table => {
                    let mut table = comfy_table::Table::new();
                    table.set_header(vec!["ID", "Kind", "Label", "URL"]);
                    for l in links {
                        table.add_row(vec![
                            output::short_id(&l.id),
                            &l.kind.to_string(),
                            &l.label,
                            &l.url,
                        ]);
                    }
                    println!("{table}");
                }
                _ => {
                    let mut stdout = std::io::stdout().lock();
                    for l in links {
                        writeln!(
                            stdout,
                            "{}\t{}\t{}\t{}",
                            output::short_id(&l.id),
                            l.kind,
                            l.label,
                            l.url
                        )?;
                    }
                }
            }
        }
        CollectionLinkCommand::Reorder(reorder_args) => {
            let db = open_db_for_write(cli)?;
            let collection = db.get_collection_by_name(&reorder_args.name)?.ok_or_else(|| {
                Error::Input(format!("collection '{}' not found", reorder_args.name))
            })?;

            db.reorder_collection_links(&collection.id, &reorder_args.ids)?;
            write_success(mode, &format!("Reordered links in collection '{}'", reorder_args.name))?;
        }
    }
    Ok(())
}

/// V2 list handler that uses TourListArgs for the tour namespace.
/// This is an alias that bridges the tour command to collection list.
pub async fn handle_collection_list_v2(
    cli: &Cli,
    mode: &OutputMode,
    args: &TourListArgs,
) -> Result<()> {
    // Warn about unimplemented remote tour flags
    if args.server.is_some() || args.repo.is_some() {
        eprintln!(
            "codemark: warning: 'tour list' remote server flags are not yet implemented; showing local collections only"
        );
    }
    if args.limit != 50 || args.offset != 0 {
        eprintln!(
            "codemark: warning: 'tour list' pagination flags are not yet implemented; showing all collections"
        );
    }

    // Convert TourListArgs to CollectionListArgs
    let list_args = CollectionListArgs {
        dbfmt: DbFormatArgs::default(),
        bookmark: None,
        repo: vec![],
        line_format: args.line_format.clone(),
    };
    handle_collection_list(cli, mode, &list_args).await
}

/// Annotate a collection with tags, links, and notes.
pub async fn handle_collection_annotate(
    cli: &Cli,
    mode: &OutputMode,
    args: &CollectionAnnotateArgs,
) -> Result<()> {
    let mut db = open_db_for_write(cli)?;

    // Validate before writing anything: the tag/link inserts below aren't part
    // of one transaction, so bailing out partway would persist them while
    // reporting failure — and a retry with a corrected prompt would then add
    // the same tags and links a second time.
    if args.prompt.as_ref().is_some_and(|p| p.trim().is_empty()) {
        return Err(Error::Input(
            "--prompt cannot be empty; use --clear-prompt to remove the recorded prompt".into(),
        ));
    }

    let collection = db
        .get_collection_by_name(&args.name)?
        .ok_or_else(|| Error::Input(format!("collection '{}' not found", args.name)))?;

    let now = now_iso();

    // Add tags if provided
    if !args.tag.is_empty() {
        let tags: Vec<CollectionTag> = args
            .tag
            .iter()
            .map(|t| CollectionTag {
                collection_id: collection.id.clone(),
                tag: t.clone(),
                added_at: now.clone(),
                added_by: None,
            })
            .collect();
        db.insert_collection_tags(&tags)?;
    }

    // Add links if provided
    if !args.link.is_empty() {
        for link_str in &args.link {
            // Parse "url,label" format
            let parts: Vec<&str> = link_str.splitn(2, ',').collect();
            let url = parts.first().ok_or_else(|| {
                Error::Input(format!("invalid link format: '{}', expected 'url,label'", link_str))
            })?;
            let label = parts.get(1).unwrap_or(url).to_string();

            let link_obj = CollectionLink {
                id: uuid::Uuid::new_v4().to_string(),
                collection_id: collection.id.clone(),
                kind: CollectionLinkKind::Other,
                label,
                url: url.to_string(),
                sort_order: 0,
                added_at: now.clone(),
                added_by: None,
            };
            db.insert_collection_link(&link_obj)?;
        }
    }

    // The prompt is single-valued, so setting it replaces rather than appends.
    // Omitting --prompt leaves the existing value alone; clearing it needs the
    // explicit --clear-prompt, since an empty string would otherwise be stored
    // as a blank prompt rather than removing the record. The empty case is
    // rejected above, before any write lands.
    // Reported separately from the added-annotation count below: replacing or
    // removing a prompt isn't an addition, so folding it into that tally would
    // claim "Added 1 annotations" for what was actually a removal.
    let prompt_change = if args.clear_prompt {
        db.update_collection_prompt(&collection.id, None)?;
        Some("prompt cleared")
    } else if let Some(prompt) = &args.prompt {
        db.update_collection_prompt(&collection.id, Some(prompt))?;
        Some("prompt updated")
    } else {
        None
    };

    // Notes are not currently stored on collections - warn user
    let added_count = args.tag.len() + args.link.len();
    if !args.note.is_empty() {
        eprintln!(
            "codemark: warning: --note is not yet persisted on collections; {} note(s) ignored",
            args.note.len()
        );
    }

    // Tags are part of the embedded text, so refresh the embedding when they change.
    if !args.tag.is_empty() {
        let config = super::load_config(cli);
        let _ = generate_embedding_for_collection(&config, &mut db, &collection).await;
    }

    let summary = match prompt_change {
        Some(change) if added_count > 0 => {
            format!("Added {added_count} annotations to collection '{}' ({change})", args.name)
        }
        Some(change) => format!("Collection '{}' {change}", args.name),
        None => format!("Added {added_count} annotations to collection '{}'", args.name),
    };
    write_success(mode, &summary)?;
    Ok(())
}
