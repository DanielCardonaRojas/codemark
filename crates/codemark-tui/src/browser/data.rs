//! Database operations and background task handlers.

use crate::event::Event;
use codemark_core::config::Config;
use codemark_core::engine::bookmark::BookmarkHealth;
use codemark_core::engine::heal;
use codemark_core::storage::db::Database;

use super::types::HealTarget;

/// Perform heal operation in a background task.
pub async fn perform_heal(
    db_path: std::path::PathBuf,
    target: HealTarget,
    event_handler: crate::event::EventHandler,
) -> anyhow::Result<()> {
    let db = Database::open(&db_path)?;
    let Some(codemark_dir) = db_path.parent() else {
        let _ = event_handler
            .send(Event::HealComplete("Failed to determine codemark directory".to_string(), false));
        return Ok(());
    };

    let config = Config::load_layered(codemark_dir);
    let heal_options = heal::HealOptions {
        force: false,
        auto_archive: false,
        archive_after: config.health.auto_archive_days(),
        validate_only: false,
    };

    match target {
        HealTarget::Bookmark(bookmark_id) => {
            let bm_result = db.get_bookmark(&bookmark_id);
            if let Ok(Some(bm)) = bm_result {
                // Heal against the code the preview shows: the worktree of a
                // collection holding the bookmark, if any.
                let checkout =
                    super::worktree_cache::for_db(&db_path).checkout_for_bookmark(&db, &bm);
                match heal::heal_bookmark_in(&db, &bm, &config, &heal_options, &checkout).await {
                    // Nothing was checked: say why instead of "Already …".
                    Ok(result) if result.was_skipped => {
                        let msg = match checkout.branch() {
                            Some(branch) if checkout.ensure_present(&bm, &db_path).is_err() => {
                                format!(
                                    "Skipped: on branch {branch}, which no worktree has checked out"
                                )
                            }
                            _ => "Skipped: not healable from this checkout".to_string(),
                        };
                        let _ = event_handler.send(Event::HealComplete(msg, false));
                    }
                    Ok(result) => {
                        let status = match result.new_health {
                            BookmarkHealth::Active => "Active",
                            BookmarkHealth::Drifted => "Drifted",
                            BookmarkHealth::Stale => "Stale",
                            BookmarkHealth::Archived => "Archived",
                        };
                        let _ = event_handler.send(Event::HealComplete(
                            if result.previous_health != result.new_health {
                                format!("Healed: {} → {}", result.previous_health, status)
                            } else {
                                format!("Already {}", status)
                            },
                            true,
                        ));
                    }
                    Err(_) => {
                        let _ = event_handler
                            .send(Event::HealComplete("Heal failed".to_string(), false));
                    }
                }
            } else {
                let _ = event_handler
                    .send(Event::HealComplete("Bookmark not found".to_string(), false));
            }
        }
        HealTarget::Collection(collection_id) => {
            // Heal every step in the worktree the collection is read from.
            let checkout = match db.get_collection_by_id(&collection_id) {
                Ok(Some(c)) => super::worktree_cache::for_db(&db_path).checkout_for_collection(&c),
                _ => codemark_core::git::checkout::Checkout::Main,
            };
            match heal::heal_collection_in(&db, &collection_id, &config, &heal_options, &checkout)
                .await
            {
                Ok(result) => {
                    let msg = if result.skipped > 0 {
                        format!("Healed {}, skipped {}", result.healed, result.skipped)
                    } else {
                        format!("Healed {}", result.healed)
                    };
                    let _ = event_handler.send(Event::HealComplete(msg, result.failed == 0));
                }
                Err(_) => {
                    let _ =
                        event_handler.send(Event::HealComplete("Heal failed".to_string(), false));
                }
            }
        }
    }

    Ok(())
}
