//! `codemark tag`: manage the tag registry (list, create, rename, delete).

use std::io::Write;

use crate::cli::output::{OutputMode, write_json_success, write_success};
use crate::cli::*;
use codemark_core::error::{Error, Result};
use codemark_core::storage::db::Database;

use super::{generate_embedding_for_collection, open_db, open_db_for_write};

/// Handle `codemark tag` subcommands.
pub async fn handle_tag(cli: &Cli, mode: &OutputMode, args: &TagArgs) -> Result<()> {
    match &args.command {
        TagCommand::List(list_args) => {
            let db = open_db(cli)?;
            let tags: Vec<_> = db
                .list_tags_with_usage()?
                .into_iter()
                .filter(|t| !list_args.unused || t.is_unused())
                .collect();
            match mode {
                OutputMode::Json => write_json_success(&tags)?,
                _ => {
                    let mut stdout = std::io::stdout().lock();
                    for t in tags {
                        writeln!(stdout, "{}\t{}\t{}", t.name, t.collections, t.bookmarks)?;
                    }
                }
            }
        }
        TagCommand::Create(create_args) => {
            let db = open_db_for_write(cli)?;
            // Validate every name before creating any, so a typo doesn't
            // leave half the list created.
            let names = create_args
                .names
                .iter()
                .map(|n| codemark_core::engine::tag::validate_tag_name(n))
                .collect::<Result<Vec<_>>>()?;
            let mut created = 0;
            for name in &names {
                if db.create_tag(name, Some(&create_args.created_by))?.1 {
                    created += 1;
                }
            }
            write_success(
                mode,
                &format!(
                    "Created {created} tag(s){}",
                    if created < names.len() { " (the rest already existed)" } else { "" }
                ),
            )?;
        }
        TagCommand::Rename(rename_args) => {
            let mut db = open_db_for_write(cli)?;
            let affected = db.collection_ids_with_tag(&rename_args.old)?;
            let new = db.rename_tag(&rename_args.old, &rename_args.new)?;
            refresh_collection_embeddings(cli, &mut db, &affected).await;
            write_success(
                mode,
                &format!(
                    "Renamed tag '{}' to '{new}'",
                    codemark_core::engine::tag::normalize_tag(&rename_args.old)
                ),
            )?;
        }
        TagCommand::Delete(delete_args) => {
            let mut db = open_db_for_write(cli)?;
            let mut affected = Vec::new();
            let mut missing = Vec::new();
            for name in &delete_args.names {
                affected.extend(db.collection_ids_with_tag(name)?);
                if !db.delete_tag(name)? {
                    missing.push(name.as_str());
                }
            }
            affected.sort();
            affected.dedup();
            refresh_collection_embeddings(cli, &mut db, &affected).await;
            if !missing.is_empty() {
                return Err(Error::Input(format!("tag(s) not found: {}", missing.join(", "))));
            }
            write_success(mode, &format!("Deleted {} tag(s)", delete_args.names.len()))?;
        }
    }
    Ok(())
}

/// Tags are part of a collection's embedded text, so re-embed the collections
/// a rename or delete touched. Best effort, like `collection tag add|rm`.
async fn refresh_collection_embeddings(cli: &Cli, db: &mut Database, collection_ids: &[String]) {
    if collection_ids.is_empty() {
        return;
    }
    let config = super::load_config(cli);
    for id in collection_ids {
        if let Ok(Some(collection)) = db.get_collection_by_id(id) {
            let _ = generate_embedding_for_collection(&config, db, &collection).await;
        }
    }
}
