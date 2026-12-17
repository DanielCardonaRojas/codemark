//! `codemark tag`: manage the tag registry (list, create, rename, delete).

use std::io::Write;

use crate::cli::output::{OutputMode, write_json_success, write_success};
use crate::cli::*;
use codemark_core::error::{Error, Result};
use codemark_core::storage::db::Database;

use super::{
    generate_embedding_for_collection, generate_embeddings_for_bookmarks_on, open_all_dbs, open_db,
    open_db_for_write,
};

/// Handle `codemark tag` subcommands.
pub async fn handle_tag(cli: &Cli, mode: &OutputMode, args: &TagArgs) -> Result<()> {
    match &args.command {
        TagCommand::List(list_args) => {
            let db = open_tag_db(cli, false)?;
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
            let db = open_tag_db(cli, true)?;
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
            let mut db = open_tag_db(cli, true)?;
            let affected = Affected::collect(&db, std::slice::from_ref(&rename_args.old))?;
            let new = db.rename_tag(&rename_args.old, &rename_args.new)?;
            affected.refresh_embeddings(cli, &mut db).await;
            write_success(
                mode,
                &format!(
                    "Renamed tag '{}' to '{new}'",
                    codemark_core::engine::tag::normalize_tag(&rename_args.old)
                ),
            )?;
        }
        TagCommand::Delete(delete_args) => {
            let mut db = open_tag_db(cli, true)?;
            // Names that differ only in case are the same tag; delete it once.
            let mut names: Vec<String> = delete_args
                .names
                .iter()
                .map(|n| codemark_core::engine::tag::normalize_tag(n))
                .collect();
            names.sort();
            names.dedup();
            // All or nothing: check every name exists before deleting any.
            let mut missing = Vec::new();
            for name in &names {
                if !db.tag_exists(name)? {
                    missing.push(name.as_str());
                }
            }
            if !missing.is_empty() {
                return Err(Error::Input(format!(
                    "tag(s) not found: {} (nothing was deleted)",
                    missing.join(", ")
                )));
            }
            let affected = Affected::collect(&db, &names)?;
            for name in &names {
                db.delete_tag(name)?;
            }
            affected.refresh_embeddings(cli, &mut db).await;
            write_success(mode, &format!("Deleted {} tag(s)", names.len()))?;
        }
    }
    Ok(())
}

/// Open the one database a tag command works on. `--repo` resolves through
/// the registry like the read commands; tags belong to one repository, so
/// naming several is an error rather than a silent pick.
fn open_tag_db(cli: &Cli, write: bool) -> Result<Database> {
    // Checked first, so neither several --db paths nor --db plus --repo
    // silently fall back to one of them.
    if cli.repo.len() + cli.db.len() > 1 {
        return Err(Error::Input(
            "tag commands work on one repository at a time: pass a single --repo or --db"
                .to_string(),
        ));
    }
    if cli.repo.is_empty() {
        return if write { open_db_for_write(cli) } else { open_db(cli) };
    }
    let mut dbs = open_all_dbs(cli)?;
    match dbs.len() {
        1 => Ok(dbs.remove(0).1),
        0 => Err(Error::Input(format!("repository '{}' not found", cli.repo[0]))),
        _ => Err(Error::Input(format!(
            "repository '{}' matches several databases; pass --db instead",
            cli.repo[0]
        ))),
    }
}

/// The collections and bookmarks using some tags, collected before a rename
/// or delete so their embeddings can be refreshed after it: tags are part of
/// both embedded texts.
struct Affected {
    collections: Vec<String>,
    bookmarks: Vec<String>,
}

impl Affected {
    fn collect(db: &Database, names: &[String]) -> Result<Self> {
        let (mut collections, mut bookmarks) = (Vec::new(), Vec::new());
        for name in names {
            collections.extend(db.collection_ids_with_tag(name)?);
            bookmarks.extend(db.bookmark_ids_with_tag(name)?);
        }
        for ids in [&mut collections, &mut bookmarks] {
            ids.sort();
            ids.dedup();
        }
        Ok(Self { collections, bookmarks })
    }

    /// Best effort, like `collection tag add|rm` and `annotate --tag`.
    async fn refresh_embeddings(&self, cli: &Cli, db: &mut Database) {
        if self.collections.is_empty() && self.bookmarks.is_empty() {
            return;
        }
        let config = super::load_config(cli);
        for id in &self.collections {
            if let Ok(Some(collection)) = db.get_collection_by_id(id) {
                let _ = generate_embedding_for_collection(&config, db, &collection).await;
            }
        }
        let bookmarks: Vec<_> =
            self.bookmarks.iter().filter_map(|id| db.get_bookmark(id).ok().flatten()).collect();
        let _ = generate_embeddings_for_bookmarks_on(&config, db, &bookmarks).await;
    }
}
