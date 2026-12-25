pub mod external;
pub mod handlers;
pub mod output;
pub mod templates;

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{CommandFactory, Parser, Subcommand, ValueEnum};

/// Build the CLI command struct.
/// This is used by both the main binary and the man page generation in build.rs.
#[allow(dead_code)]
pub fn build_cli() -> clap::Command {
    Cli::command()
}

/// A structural bookmarking system for code using tree-sitter queries.
///
/// Codemark stores tree-sitter queries that identify code by AST shape.
/// Bookmarks self-heal through layered resolution and integrate with
/// fzf, television, and other Unix tools.
#[derive(Debug, Parser)]
#[command(name = "codemark", version, about, long_about = None)]
pub struct Cli {
    /// Database location; repeatable for cross-repo queries
    #[arg(
        long,
        env = "CODEMARK_DB",
        value_delimiter = if cfg!(windows) { ';' } else { ':' }
    )]
    pub db: Vec<PathBuf>,

    /// Repository reference (owner/name) for identity-based discovery; repeatable
    #[arg(long)]
    pub repo: Vec<String>,

    /// Output format: json (default), table, line, markdown (or a custom template)
    #[arg(long, env = "CODEMARK_FORMAT")]
    pub format: Option<String>,

    #[command(subcommand)]
    pub command: Command,
}

// --- Shared option groups flattened into subcommands ---

/// `--db`, `--repo`, and `--format` for commands that query the bookmark
/// database (potentially across repositories).
#[derive(Debug, Clone, Default, clap::Args)]
pub struct GlobalArgs {
    /// Database location; repeatable for cross-repo queries
    #[arg(
        long,
        value_delimiter = if cfg!(windows) { ';' } else { ':' }
    )]
    pub db: Vec<PathBuf>,

    /// Repository reference (owner/name) for identity-based discovery; repeatable
    #[arg(long)]
    pub repo: Vec<String>,

    /// Output format: json (default), table, line, markdown (or a custom template)
    #[arg(long)]
    pub format: Option<String>,
}

/// `--db` and `--format` only (no `--repo`), for commands that already define
/// their own `--repo` field and would otherwise collide on the clap arg id.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct DbFormatArgs {
    /// Database location; repeatable for cross-repo queries
    #[arg(
        long,
        value_delimiter = if cfg!(windows) { ';' } else { ':' }
    )]
    pub db: Vec<PathBuf>,

    /// Output format: json (default), table, line, markdown (or a custom template)
    #[arg(long)]
    pub format: Option<String>,
}

/// `--format` only, for commands that produce output but never touch the
/// bookmark database (languages, auth, install-skill).
#[derive(Debug, Clone, Default, clap::Args)]
pub struct OutputArgs {
    /// Output format: json (default), table, line, markdown (or a custom template)
    #[arg(long)]
    pub format: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Initialize a new codemark repository
    Init(InitArgs),

    /// Create a bookmark from a file and byte range
    Add(AddArgs),

    /// Create a bookmark by matching a code snippet from stdin against a file
    #[command(name = "add-from-snippet", hide = true)]
    AddFromSnippet(AddFromSnippetArgs),

    /// Create a bookmark from a file and a raw tree-sitter query
    #[command(name = "add-from-query", hide = true)]
    AddFromQuery(AddFromQueryArgs),

    /// Resolve a bookmark to its current file location
    #[command(name = "resolve", hide = true)]
    Resolve(ResolveArgs),

    /// Display bookmark details and code preview
    Show(ShowArgs),

    /// Show the current location of a bookmark (file, line, byte range)
    #[command(name = "preview", hide = true)]
    Preview(PreviewArgs),

    /// Remove bookmarks by ID
    Remove(RemoveArgs),

    /// List bookmarks with optional filters
    List(ListArgs),

    /// Full-text search across notes and context
    Search(SearchArgs),

    /// Manage supported languages (list built-ins, add dynamic WASM grammars)
    Languages(LanguagesArgs),

    /// Manage tags: list, create, rename and delete them across collections and bookmarks
    Tag(TagArgs),

    /// Update metadata for an existing bookmark
    Edit(EditArgs),

    /// Add notes, context, or tags to an existing bookmark
    #[command(name = "annotate", hide = true)]
    Annotate(AnnotateArgs),

    /// Comment on a bookmark, or on one node inside it
    Comment(CommentArgs),

    /// Live agent sessions that answer comment replies (experimental)
    Agent(AgentArgs),

    /// Open a bookmarked file in your editor
    Open(OpenArgs),

    /// Manage collections and remote sync (tours)
    Tour(TourArgs),

    /// Publish a local collection to a Codetours server
    #[command(name = "publish", hide = true)]
    Publish(PublishArgs),

    /// Manage named groups of bookmarks
    #[command(name = "collection", hide = true)]
    Collection(CollectionArgs),

    /// Database health and maintenance
    Health(HealthArgs),

    /// Heal bookmarks by resolving and updating their status
    #[command(name = "heal", hide = true)]
    Heal(HealArgs),

    /// Print a summary of bookmark health
    #[command(name = "status", hide = true)]
    Status(StatusArgs),

    /// Import, export, and indexing
    Data(DataArgs),

    /// Rebuild semantic search embeddings for all bookmarks
    #[cfg(feature = "semantic")]
    #[command(name = "reindex", hide = true)]
    Reindex(ReindexArgs),

    /// Export bookmarks to stdout
    #[command(name = "export", hide = true)]
    Export(ExportArgs),

    /// Import bookmarks from a JSON file
    #[command(name = "import", hide = true)]
    Import(ImportArgs),

    /// Remove old archived bookmarks
    #[command(name = "gc", hide = true)]
    Gc(GcArgs),

    /// Show bookmarks affected by recent changes
    #[command(name = "diff", hide = true)]
    Diff(DiffArgs),

    /// Generate shell completions
    Completions(CompletionsArgs),

    /// Pull a tour from a Codetours server
    #[command(name = "pull", hide = true)]
    Pull(PullArgs),

    /// Manage authentication and login
    Auth(AuthArgs),

    /// Manage repository registry and server configuration
    Repo(RepoArgs),

    /// Install the codemark agent skill for an AI coding agent
    InstallSkill(InstallSkillArgs),

    /// Run an external plugin: `codemark <name>` executes `codemark-<name>`
    /// (e.g. `codemark tui` launches the `codemark-tui` binary).
    ///
    /// Uses `OsString` so non-UTF-8 trailing arguments (e.g. odd file paths on
    /// Unix) are captured and forwarded verbatim rather than rejected at parse.
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

// --- Subcommand argument structs ---

#[derive(Debug, clap::Args)]
pub struct AddArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Path to the file (relative or absolute) — required unless using --snippet
    #[arg(long)]
    pub file: Option<PathBuf>,

    /// Line range (42, 42-67, 10:5-12:20) or byte range with b prefix (b1024-1280)
    #[arg(long, conflicts_with = "snippet", conflicts_with = "query", conflicts_with = "hunk")]
    pub range: Option<String>,

    /// Git diff hunk header (@@ -a,b +c,d @@) to derive line range
    #[arg(long, conflicts_with = "snippet", conflicts_with = "query", conflicts_with = "range")]
    pub hunk: Option<String>,

    /// Language identifier; auto-detected from file extension if omitted
    #[arg(long)]
    pub lang: Option<String>,

    /// Tag label; repeatable for multiple tags
    #[arg(long)]
    pub tag: Vec<String>,

    /// Semantic annotation; repeatable for multiple notes
    #[arg(long)]
    pub note: Vec<String>,

    /// Markdown comment (task/ticket/debug discussion); repeatable for multiple comments
    #[arg(long)]
    pub comment: Vec<String>,

    /// Agent context at time of bookmarking
    #[arg(long)]
    pub context: Option<String>,

    /// Who created this bookmark. Use the human's "user" (default), or the
    /// specific agent slug when authored by an AI agent (e.g. claude, codex,
    /// copilot, pi) rather than the generic "agent".
    #[arg(long, default_value = "user")]
    pub created_by: String,

    /// Preview what would be bookmarked without saving
    #[arg(long)]
    pub dry_run: bool,

    /// Add bookmark to this collection (auto-creates if it doesn't exist)
    #[arg(long)]
    pub collection: Option<String>,

    /// Match code from stdin against the file (reads from stdin)
    #[arg(long, conflicts_with = "range", conflicts_with = "hunk", conflicts_with = "query")]
    pub snippet: bool,

    /// Use a raw tree-sitter query to create the bookmark
    #[arg(long, conflicts_with = "range", conflicts_with = "hunk", conflicts_with = "snippet")]
    pub query: Option<String>,
}

/// Original AddArgs struct for backward compatibility with existing handlers.
/// This is the non-optional version used by bookmark::handle_add.
#[derive(Debug, clap::Args)]
pub struct AddArgsOriginal {
    /// Path to the file (relative or absolute)
    #[arg(long)]
    pub file: PathBuf,

    /// Line range (42, 42-67, 10:5-12:20) or byte range with b prefix (b1024-1280)
    #[arg(long, conflicts_with = "hunk")]
    pub range: Option<String>,

    /// Git diff hunk header (@@ -a,b +c,d @@) to derive line range
    #[arg(long, conflicts_with = "range")]
    pub hunk: Option<String>,

    /// Language identifier; auto-detected from file extension if omitted
    #[arg(long)]
    pub lang: Option<String>,

    /// Tag label; repeatable for multiple tags
    #[arg(long)]
    pub tag: Vec<String>,

    /// Semantic annotation; repeatable for multiple notes
    #[arg(long)]
    pub note: Vec<String>,

    /// Markdown comment (task/ticket/debug discussion); repeatable for multiple comments
    #[arg(long)]
    pub comment: Vec<String>,

    /// Agent context at time of bookmarking
    #[arg(long)]
    pub context: Option<String>,

    /// Who created this bookmark. Use the human's "user" (default), or the
    /// specific agent slug when authored by an AI agent (e.g. claude, codex,
    /// copilot, pi) rather than the generic "agent".
    #[arg(long, default_value = "user")]
    pub created_by: String,

    /// Preview what would be bookmarked without saving
    #[arg(long)]
    pub dry_run: bool,

    /// Add bookmark to this collection (auto-creates if it doesn't exist)
    #[arg(long)]
    pub collection: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct AddFromSnippetArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Language identifier; auto-detected from file extension if omitted
    #[arg(long)]
    pub lang: Option<String>,

    /// File to search for the snippet in
    #[arg(long)]
    pub file: PathBuf,

    /// Tag label; repeatable
    #[arg(long)]
    pub tag: Vec<String>,

    /// Semantic annotation; repeatable for multiple notes
    #[arg(long)]
    pub note: Vec<String>,

    /// Markdown comment (task/ticket/debug discussion); repeatable for multiple comments
    #[arg(long)]
    pub comment: Vec<String>,

    /// Agent context
    #[arg(long)]
    pub context: Option<String>,

    /// Who created this bookmark. Use the human's "user" (default), or the
    /// specific agent slug when authored by an AI agent (e.g. claude, codex,
    /// copilot, pi) rather than the generic "agent".
    #[arg(long, default_value = "user")]
    pub created_by: String,

    /// Preview what would be bookmarked without saving
    #[arg(long)]
    pub dry_run: bool,

    /// Add bookmark to this collection (auto-creates if it doesn't exist)
    #[arg(long)]
    pub collection: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct AddFromQueryArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Path to the file (relative or absolute)
    #[arg(long)]
    pub file: PathBuf,

    /// Raw tree-sitter S-expression query
    #[arg(long)]
    pub query: String,

    /// Language identifier; auto-detected from file extension if omitted
    #[arg(long)]
    pub lang: Option<String>,

    /// Tag label; repeatable for multiple tags
    #[arg(long)]
    pub tag: Vec<String>,

    /// Semantic annotation; repeatable for multiple notes
    #[arg(long)]
    pub note: Vec<String>,

    /// Markdown comment (task/ticket/debug discussion); repeatable for multiple comments
    #[arg(long)]
    pub comment: Vec<String>,

    /// Agent context at time of bookmarking
    #[arg(long)]
    pub context: Option<String>,

    /// Who created this bookmark. Use the human's "user" (default), or the
    /// specific agent slug when authored by an AI agent (e.g. claude, codex,
    /// copilot, pi) rather than the generic "agent".
    #[arg(long, default_value = "user")]
    pub created_by: String,

    /// Preview what would be bookmarked without saving
    #[arg(long)]
    pub dry_run: bool,

    /// Add bookmark to this collection (auto-creates if it doesn't exist)
    #[arg(long)]
    pub collection: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct ResolveArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Bookmark ID (full UUID or unambiguous prefix)
    pub id: Option<String>,

    /// Filter by tag
    #[arg(long)]
    pub tag: Option<String>,

    /// Filter by health (default: active,drifted)
    #[arg(long)]
    pub health: Option<String>,

    /// Deprecated: use --health
    #[arg(long, hide = true)]
    pub status: Option<String>,

    /// Filter by file path
    #[arg(long)]
    pub file: Option<PathBuf>,

    /// Filter by language (swift, rust, typescript, python)
    #[arg(long)]
    pub lang: Option<String>,

    /// Filter by collection
    #[arg(long, env = "CODEMARK_COLLECTION_FILTER")]
    pub collection: Option<String>,

    /// Preview what would be resolved without storing anything
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, clap::Args)]
pub struct ShowArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Bookmark ID (full UUID or unambiguous prefix)
    pub id: String,

    /// Show only the file location (was 'resolve' behavior)
    #[arg(long)]
    pub location: bool,

    /// Hide code preview (show metadata only) — not yet implemented
    #[arg(long, hide = true)]
    pub no_preview: bool,

    /// Override detected HEAD commit for UI status projection (useful for testing and remote viewing)
    #[arg(long)]
    pub current_head: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct RemoveArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Bookmark IDs to remove (full UUID or unambiguous prefix)
    #[arg(required = true)]
    pub ids: Vec<String>,

    /// Remove even when a bookmark is a step in more than one collection
    /// (deleting it removes the step from all of them)
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, clap::Args)]
pub struct HealArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Heal only bookmarks for this file
    #[arg(long)]
    pub file: Option<PathBuf>,

    /// Filter by language (swift, rust, typescript, python)
    #[arg(long)]
    pub lang: Option<String>,

    /// Filter by health (active,drifted,stale,archived)
    #[arg(long)]
    pub health: Option<String>,

    /// Deprecated: use --health
    #[arg(long, hide = true)]
    pub status: Option<String>,

    /// Archive bookmarks stale beyond grace period
    #[arg(long)]
    pub auto_archive: bool,

    /// Days before stale bookmarks are archived
    #[arg(long, default_value = "7")]
    pub archive_after: u32,

    /// Filter by collection
    #[arg(long, env = "CODEMARK_COLLECTION_FILTER")]
    pub collection: Option<String>,

    /// Skip recording resolution history (only update status)
    #[arg(long)]
    pub validate_only: bool,

    /// Bypass commit ancestry check (allow healing backward in history)
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, clap::Args)]
pub struct ListArgs {
    #[command(flatten)]
    pub dbfmt: DbFormatArgs,
    /// Filter by tag
    #[arg(long)]
    pub tag: Option<String>,

    /// Filter by health (default: active,drifted)
    #[arg(long)]
    pub health: Option<String>,

    /// Deprecated: use --health
    #[arg(long, hide = true)]
    pub status: Option<String>,

    /// Filter by file path
    #[arg(long)]
    pub file: Option<PathBuf>,

    /// Filter by language (swift, rust, typescript, python)
    #[arg(long)]
    pub lang: Option<String>,

    /// Filter by author: "user", a specific agent slug (claude, codex,
    /// copilot, pi), or any identifier
    #[arg(long)]
    pub author: Option<String>,

    /// Maximum results to return
    #[arg(long)]
    pub limit: Option<usize>,

    /// Filter by collection
    #[arg(long, env = "CODEMARK_COLLECTION_FILTER")]
    pub collection: Option<String>,

    /// Filter by collection ID
    #[arg(long, env = "CODEMARK_COLLECTION_ID_FILTER")]
    pub collection_id: Option<String>,

    /// Additional databases to query (can be specified multiple times)
    #[arg(long, value_name = "PATH")]
    pub add_db: Vec<String>,

    /// Repository reference (owner/name) for identity-based discovery; repeatable
    #[arg(long, value_name = "OWNER/NAME")]
    pub repo: Vec<String>,

    /// Filter by database owner email
    #[arg(long)]
    pub user_email: Option<String>,

    /// Filter by repository owner
    #[arg(long)]
    pub repo_owner: Option<String>,

    /// Custom line format template (placeholders: {ID}, {FILE}, {FILENAME}, {LINE}, {OFFSET}, {STATUS}, {TAGS}, {NOTE}, {CONTEXT}, {QUERY})
    #[arg(long)]
    pub line_format: Option<String>,

    /// Override detected HEAD commit for UI status projection (useful for time-travel queries)
    #[arg(long)]
    pub current_head: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct PreviewArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Bookmark ID (full UUID or unambiguous prefix)
    pub id: String,

    /// Use persisted resolution from the database instead of live resolution.
    /// Implied by --at_creation, --at_commit, and --resolution_id.
    #[arg(long)]
    pub snapshot: bool,

    /// Preview the file as it was when the bookmark was created
    #[arg(long)]
    at_creation: bool,

    /// Preview the file at a specific git commit
    #[arg(long)]
    at_commit: Option<String>,

    /// Use a specific resolution (by ID) instead of the latest
    #[arg(long)]
    resolution_id: Option<String>,

    /// Output raw file content to stdout instead of JSON metadata
    #[arg(long)]
    pub raw: bool,

    /// Include ASCII breadcrumbs in the preview
    #[arg(long)]
    pub breadcrumbs: bool,
}

#[derive(Debug, clap::Args)]
pub struct SearchArgs {
    #[command(flatten)]
    pub dbfmt: DbFormatArgs,
    /// Search query (searches both notes and context)
    pub query: Option<String>,

    /// Search only in notes
    #[arg(long)]
    pub note: Option<String>,

    /// Search only in context
    #[arg(long)]
    pub context: Option<String>,

    /// Use semantic search (vector embeddings)
    #[cfg(feature = "semantic")]
    #[arg(long)]
    pub semantic: bool,

    /// Search collections instead of bookmarks (matches name, description, tags)
    #[arg(long)]
    pub collections: bool,

    /// Filter collection results by tag (only with --collections)
    #[arg(long)]
    pub tag: Option<String>,

    /// Maximum results to return (default: 20)
    #[arg(long, default_value = "20")]
    pub limit: usize,

    /// Filter by language (swift, rust, typescript, python)
    #[arg(long)]
    pub lang: Option<String>,

    /// Filter by health (active,drifted,stale,archived)
    #[arg(long)]
    pub health: Option<String>,

    /// Deprecated: use --health
    #[arg(long, hide = true)]
    pub status: Option<String>,

    /// Filter by author: "user", a specific agent slug (claude, codex,
    /// copilot, pi), or any identifier
    #[arg(long)]
    pub author: Option<String>,

    /// Filter by collection
    #[arg(long, env = "CODEMARK_COLLECTION_FILTER")]
    pub collection: Option<String>,

    /// Additional databases to query (can be specified multiple times)
    #[arg(long, value_name = "PATH")]
    pub add_db: Vec<String>,

    /// Repository reference (owner/name) for identity-based discovery; repeatable
    #[arg(long, value_name = "OWNER/NAME")]
    pub repo: Vec<String>,

    /// Filter by database owner email
    #[arg(long)]
    pub user_email: Option<String>,

    /// Filter by repository owner
    #[arg(long)]
    pub repo_owner: Option<String>,

    /// Custom line format template (placeholders: {ID}, {FILE}, {FILENAME}, {LINE}, {OFFSET}, {STATUS}, {TAGS}, {NOTE}, {CONTEXT}, {QUERY})
    #[arg(long)]
    pub line_format: Option<String>,
}

#[cfg(feature = "semantic")]
#[derive(Debug, clap::Args)]
pub struct ReindexArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Only reindex bookmarks for this language
    #[arg(long)]
    pub lang: Option<String>,

    /// Only reindex this collection
    #[arg(long, env = "CODEMARK_COLLECTION_FILTER")]
    pub collection: Option<String>,

    /// Reindex collection embeddings only (name, description, tags)
    #[arg(long)]
    pub collections: bool,

    /// Show progress while reindexing
    #[arg(long, short = 'v')]
    pub verbose: bool,
}

#[derive(Debug, clap::Args)]
pub struct CollectionArgs {
    #[command(subcommand)]
    pub command: CollectionCommand,
}

#[derive(Debug, Subcommand)]
pub enum CollectionCommand {
    /// Create a new collection
    Create(CollectionCreateArgs),

    /// Delete a collection (bookmarks are kept by default)
    Delete(CollectionDeleteArgs),

    /// Add bookmarks to a collection
    Add(CollectionAddArgs),

    /// Remove bookmarks from a collection
    Remove(CollectionRemoveArgs),

    /// List all collections
    List(CollectionListArgs),

    /// Show bookmarks in a collection
    Show(CollectionShowArgs),

    /// Batch-resolve all bookmarks in a collection
    Resolve(CollectionResolveArgs),

    /// Reorder bookmarks in a collection
    Reorder(CollectionReorderArgs),

    /// Manage tags for a collection
    Tag(CollectionTagArgs),

    /// Manage links for a collection
    Link(CollectionLinkArgs),

    /// Clone a collection as a starting point for a new one (forks its steps)
    Copy(CollectionCopyArgs),

    /// Move a collection to another branch (forks its steps onto the target)
    Move(CollectionMoveArgs),
}

#[derive(Debug, clap::Args)]
pub struct CollectionCreateArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Collection name (lowercase, alphanumeric, hyphens)
    pub name: String,

    /// Human-readable description
    #[arg(long)]
    pub description: Option<String>,

    /// The request this collection answers, as a polished restatement of what
    /// was asked for; kept so the collection can be recreated later
    #[arg(long)]
    pub prompt: Option<String>,

    /// Tag labels to add; repeatable
    #[arg(long)]
    pub tag: Vec<String>,

    /// Links to add (format: "url,label"); repeatable
    #[arg(long)]
    pub link: Vec<String>,

    /// Notes to add; repeatable
    #[arg(long)]
    pub note: Vec<String>,
}

#[derive(Debug, clap::Args)]
pub struct CollectionDeleteArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Collection name
    pub name: String,

    /// Delete all bookmarks in the collection as well
    #[arg(long)]
    pub with_bookmarks: bool,
}

#[derive(Debug, clap::Args)]
pub struct CollectionAddArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Collection name
    pub name: String,

    /// Bookmark IDs to add
    #[arg(required = true)]
    pub bookmark_ids: Vec<String>,

    /// Insert at this position (0-indexed); shifts existing items. Appends at end if omitted.
    #[arg(long)]
    pub at: Option<usize>,

    /// Tag labels to add to the collection; repeatable
    #[arg(long)]
    pub tag: Vec<String>,

    /// Links to add to the collection (format: "url,label"); repeatable
    #[arg(long)]
    pub link: Vec<String>,

    /// Notes to add to the collection; repeatable
    #[arg(long)]
    pub note: Vec<String>,
}

#[derive(Debug, clap::Args)]
pub struct CollectionReorderArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Collection name
    pub name: String,

    /// Bookmark IDs in the desired order
    #[arg(required = true)]
    pub bookmark_ids: Vec<String>,
}

#[derive(Debug, clap::Args)]
pub struct CollectionRemoveArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Collection name
    pub name: String,

    /// Bookmark IDs to remove
    #[arg(required = true)]
    pub bookmark_ids: Vec<String>,
}

#[derive(Debug, clap::Args)]
pub struct CollectionListArgs {
    #[command(flatten)]
    pub dbfmt: DbFormatArgs,
    /// List collections containing this bookmark
    #[arg(long)]
    pub bookmark: Option<String>,

    /// Repository reference (owner/name) for identity-based discovery; repeatable
    #[arg(long, value_name = "OWNER/NAME")]
    pub repo: Vec<String>,

    /// Custom line format template (placeholders: {ID}, {NAME}, {COUNT}, {DESCRIPTION}, {CREATED})
    #[arg(long)]
    pub line_format: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct CollectionShowArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Collection name
    pub name: String,
}

#[derive(Debug, clap::Args)]
pub struct CollectionResolveArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Collection name
    pub name: String,
}

#[derive(Debug, clap::Args)]
pub struct TagArgs {
    #[command(subcommand)]
    pub command: TagCommand,
}

/// Tags are one case-insensitive namespace shared by collections and
/// bookmarks. A tag can exist with nothing using it, so removing it from a
/// collection (`collection tag rm`) never deletes it; `tag delete` does.
#[derive(Debug, Subcommand)]
pub enum TagCommand {
    /// List every tag with how many collections and bookmarks use it
    List(TagListArgs),

    /// Create tags without applying them to anything
    Create(TagCreateArgs),

    /// Rename a tag everywhere it is used (renaming onto an existing tag merges them)
    Rename(TagRenameArgs),

    /// Delete tags and remove them from every collection and bookmark
    Delete(TagDeleteArgs),
}

#[derive(Debug, clap::Args)]
pub struct TagListArgs {
    #[command(flatten)]
    pub global: GlobalArgs,

    /// Only list tags nothing uses
    #[arg(long)]
    pub unused: bool,
}

#[derive(Debug, clap::Args)]
pub struct TagCreateArgs {
    #[command(flatten)]
    pub global: GlobalArgs,

    /// Tag names (stored lowercase; no whitespace)
    #[arg(required = true)]
    pub names: Vec<String>,

    /// Who created the tags: "user" (default) or the agent slug (e.g. claude)
    #[arg(long, default_value = "user")]
    pub created_by: String,
}

#[derive(Debug, clap::Args)]
pub struct TagRenameArgs {
    #[command(flatten)]
    pub global: GlobalArgs,

    /// Current tag name
    pub old: String,

    /// New tag name
    pub new: String,
}

#[derive(Debug, clap::Args)]
pub struct TagDeleteArgs {
    #[command(flatten)]
    pub global: GlobalArgs,

    /// Tag names to delete
    #[arg(required = true)]
    pub names: Vec<String>,
}

#[derive(Debug, clap::Args)]
pub struct CollectionTagArgs {
    #[command(subcommand)]
    pub command: CollectionTagCommand,
}

#[derive(Debug, Subcommand)]
pub enum CollectionTagCommand {
    /// Add tags to a collection
    Add(CollectionTagAddArgs),

    /// Remove tags from a collection
    Rm(CollectionTagRmArgs),

    /// List tags for a collection
    List(CollectionTagListArgs),
}

#[derive(Debug, clap::Args)]
pub struct CollectionTagAddArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Collection name
    pub name: String,

    /// Tag labels to add
    #[arg(required = true)]
    pub tags: Vec<String>,
}

#[derive(Debug, clap::Args)]
pub struct CollectionTagRmArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Collection name
    pub name: String,

    /// Tag labels to remove
    #[arg(required = true)]
    pub tags: Vec<String>,
}

#[derive(Debug, clap::Args)]
pub struct CollectionTagListArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Collection name
    pub name: String,

    /// Include auto-populated tags (default: hide)
    #[arg(long)]
    pub include_auto: bool,
}

#[derive(Debug, clap::Args)]
pub struct CollectionLinkArgs {
    #[command(subcommand)]
    pub command: CollectionLinkCommand,
}

#[derive(Debug, Subcommand)]
pub enum CollectionLinkCommand {
    /// Add a link to a collection
    Add(CollectionLinkAddArgs),

    /// Remove a link from a collection
    Rm(CollectionLinkRmArgs),

    /// List links for a collection
    List(CollectionLinkListArgs),

    /// Reorder links for a collection
    Reorder(CollectionLinkReorderArgs),
}

#[derive(Debug, clap::Args)]
pub struct CollectionLinkAddArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Collection name
    pub name: String,

    /// Link URL
    #[arg(long)]
    pub url: String,

    /// Link label
    #[arg(long)]
    pub label: String,

    /// Link kind (pr, issue, doc, discussion, dashboard, repo, tour, artifact, other)
    #[arg(long, default_value = "other")]
    pub kind: String,

    /// Position to insert at (0-indexed)
    #[arg(long)]
    pub position: Option<i32>,
}

#[derive(Debug, clap::Args)]
pub struct CollectionLinkRmArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Collection name
    pub name: String,

    /// Link ID to remove
    #[arg(long)]
    pub id: String,
}

#[derive(Debug, clap::Args)]
pub struct CollectionLinkListArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Collection name
    pub name: String,
}

#[derive(Debug, clap::Args)]
pub struct CollectionLinkReorderArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Collection name
    pub name: String,

    /// Ordered list of link IDs
    #[arg(required = true)]
    pub ids: Vec<String>,
}

#[derive(Debug, clap::Args)]
pub struct DiffArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Show bookmarks affected since this commit
    #[arg(long)]
    pub since: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct GcArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Remove archived bookmarks older than this duration (e.g., 30d, 2w, 6m)
    #[arg(long, default_value = "30d")]
    pub older_than: String,

    /// Show what would be removed without removing
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, clap::Args)]
pub struct ExportArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Export format (json or csv)
    #[arg(long = "export-format", default_value = "json")]
    pub export_format: ExportFormat,

    /// Filter by tag
    #[arg(long)]
    pub tag: Option<String>,

    /// Filter by health
    #[arg(long)]
    pub health: Option<String>,

    /// Deprecated: use --health
    #[arg(long, hide = true)]
    pub status: Option<String>,
}

#[derive(Debug, Clone, ValueEnum)]
pub enum ExportFormat {
    Json,
    Csv,
}

#[derive(Debug, clap::Args)]
pub struct ImportArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Path to JSON export file
    pub file: PathBuf,
}

#[derive(Debug, clap::Args)]
pub struct CompletionsArgs {
    /// Shell to generate completions for
    pub shell: clap_complete::Shell,
}

#[derive(Debug, clap::Args)]
pub struct EditArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Bookmark ID (full UUID or unambiguous prefix)
    pub id: String,

    /// Semantic annotation to add; repeatable for multiple notes
    #[arg(long)]
    pub note: Vec<String>,

    /// Markdown comment to add (task/ticket/debug discussion); repeatable
    #[arg(long)]
    pub comment: Vec<String>,

    /// Agent context to add
    #[arg(long)]
    pub context: Option<String>,

    /// Tag label to add; repeatable
    #[arg(long)]
    pub tag: Vec<String>,
}

#[derive(Debug, clap::Args)]
pub struct AnnotateArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Bookmark ID (full UUID or unambiguous prefix)
    pub id: String,

    /// Semantic annotation to add; repeatable for multiple notes
    #[arg(long)]
    pub note: Vec<String>,

    /// Markdown comment to add (task/ticket/debug discussion); repeatable
    #[arg(long)]
    pub comment: Vec<String>,

    /// Agent context to add
    #[arg(long)]
    pub context: Option<String>,

    /// Tag label to add; repeatable for multiple tags
    #[arg(long)]
    pub tag: Vec<String>,

    /// Who is adding this annotation. Use "user" (default) for the human, or
    /// the specific agent slug (claude, codex, copilot, pi) when an AI agent
    /// adds it rather than the generic "agent".
    #[arg(long, default_value = "user")]
    pub added_by: String,

    /// Source of this annotation (defaults to "cli")
    #[arg(long, default_value = "cli")]
    pub source: String,
}

#[derive(Debug, clap::Args)]
pub struct OpenArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Bookmark ID (full UUID or unambiguous prefix)
    pub id: String,
}

#[derive(Debug, clap::Args)]
pub struct PublishArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Local collection name to publish
    pub collection: String,

    /// Server URL or name from config
    #[arg(long)]
    pub server: Option<String>,

    /// API token (overrides config)
    #[arg(long)]
    pub token: Option<String>,

    /// Visibility of the tour (public or private)
    #[arg(long, default_value = "private")]
    pub visibility: String,

    /// Title of the tour (defaults to collection name)
    #[arg(long)]
    pub title: Option<String>,

    /// Description of the tour
    #[arg(long)]
    pub description: Option<String>,

    /// Build the pack and print its path, but do not upload
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, clap::Args)]
pub struct PullArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Tour URL or ID
    pub tour: String,

    /// Server URL or name (required if tour is a bare ID)
    #[arg(long)]
    pub server: Option<String>,

    /// API token
    #[arg(long)]
    pub token: Option<String>,

    /// Save the tour locally as a collection with a custom name (defaults to tour's title)
    #[arg(long)]
    pub name: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct CommentArgs {
    #[command(subcommand)]
    pub command: CommentCommand,
}

#[derive(Debug, Subcommand)]
pub enum CommentCommand {
    /// Add a comment to a bookmark. With --range, the comment points at the
    /// code in that range, which must lie inside the bookmark's enclosing
    /// function, method or class.
    Add(CommentAddArgs),

    /// Reply to a comment
    Reply(CommentReplyArgs),

    /// List a bookmark's comments with where each one points now
    List(CommentListArgs),

    /// Replace a comment's body
    Edit(CommentEditArgs),

    /// Delete a comment and its replies
    Rm(CommentRmArgs),

    /// Point a comment at new code, or detach it to the whole bookmark
    Reanchor(CommentReanchorArgs),
}

#[derive(Debug, clap::Args)]
pub struct CommentAddArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Bookmark ID (full UUID or unambiguous prefix)
    pub bookmark_id: String,

    /// Markdown body of the comment
    #[arg(long, allow_hyphen_values = true)]
    pub body: String,

    /// Code to comment on, in the bookmark's file: a line range (42, 42-67,
    /// 10:5-12:20) or a byte range (b1024-1280). Omit to comment on the whole
    /// bookmark.
    #[arg(long)]
    pub range: Option<String>,

    /// Author: "user" (default) or the agent slug (claude, codex, ...)
    #[arg(long, default_value = "user")]
    pub created_by: String,

    /// Agent session that owns the new thread: replies to it are pushed to
    /// that session (see `codemark agent`).
    #[arg(long)]
    pub session: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct CommentReplyArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Comment ID to reply to (full UUID or unambiguous prefix)
    pub comment_id: String,

    /// Markdown body of the reply
    #[arg(long, allow_hyphen_values = true)]
    pub body: String,

    /// Author: "user" (default) or the agent slug (claude, codex, ...)
    #[arg(long, default_value = "user")]
    pub created_by: String,

    /// Answer as this agent session: closes the replies waiting on it in
    /// the thread, so the TUI stops showing them as pending.
    #[arg(long)]
    pub session: Option<String>,

    /// With --session: the delivery being answered. Closes it and the ones
    /// the session received before it; a comment pushed after it stays open.
    #[arg(long, requires = "session")]
    pub delivery: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct AgentArgs {
    #[command(subcommand)]
    pub command: AgentCommand,
}

#[derive(Debug, Subcommand)]
pub enum AgentCommand {
    /// List agent sessions and whether each is live, including the repo's
    /// running Claude Code sessions (found through their inbox)
    Sessions(AgentSessionsArgs),

    /// Send a comment to a running agent session: a Claude Code session in
    /// this repo (by name, pid or session id prefix) or any agent session.
    /// The thread becomes the session's when no agent owns it yet.
    Send(AgentSendArgs),

    /// Write every queued comment for a session with an inbox (a Claude Code
    /// session, or an agent extension's socket) to it
    Dispatch(AgentDispatchArgs),

    /// Register a session for an agent; prints its id. With --address,
    /// replies are pushed to the agent's socket; without, it pulls them
    Register(AgentRegisterArgs),

    /// Print and claim the replies waiting for a session, then exit
    Inbox(AgentInboxArgs),

    /// Run the codemark MCP server for any MCP client (Codex, Gemini CLI, ...)
    /// on stdio. Replies are not pushed: the agent fetches them with
    /// codemark_inbox
    Mcp(AgentMcpArgs),

    /// Configure an agent to use the bridge
    Setup(AgentSetupArgs),
}

#[derive(Debug, clap::Args)]
pub struct AgentSessionsArgs {
    #[command(flatten)]
    pub db: DbFormatArgs,
    /// Include sessions that ended
    #[arg(long)]
    pub all: bool,
}

#[derive(Debug, clap::Args)]
pub struct AgentSendArgs {
    #[command(flatten)]
    pub db: DbFormatArgs,
    /// Comment to send (full id or unambiguous prefix); a reply sends its
    /// thread's context too
    pub comment_id: String,
    /// The session: a Claude Code session's name (`codemark-47`), pid or
    /// session id prefix, or an agent session's label or id
    #[arg(long)]
    pub to: String,
}

#[derive(Debug, clap::Args)]
pub struct AgentDispatchArgs {
    #[command(flatten)]
    pub db: DbFormatArgs,
}

#[derive(Debug, clap::Args)]
pub struct AgentRegisterArgs {
    #[command(flatten)]
    pub db: DbFormatArgs,
    /// Agent kind: pull (default), pi, codex, ...
    #[arg(long, default_value = "pull")]
    pub kind: String,
    /// Name shown in the TUI (defaults to the kind)
    #[arg(long)]
    pub label: Option<String>,
    /// Unix socket the agent's extension listens on: replies are pushed to it
    /// as inbox frames, and the session lives as long as the socket does
    #[arg(long, requires = "pid")]
    pub address: Option<std::path::PathBuf>,
    /// Process serving `--address`; the session ends when it exits
    #[arg(long, requires = "address")]
    pub pid: Option<u32>,
}

#[derive(Debug, clap::Args)]
pub struct AgentInboxArgs {
    #[command(flatten)]
    pub db: DbFormatArgs,
    /// Session whose replies to fetch
    #[arg(long)]
    pub session: String,
}

#[derive(Debug, clap::Args)]
pub struct AgentMcpArgs {
    #[command(flatten)]
    pub db: DbFormatArgs,
    /// Agent kind recorded for the session: codex, gemini, cursor, ...
    pub kind: String,
    /// Name shown in the TUI (defaults to the kind)
    #[arg(long)]
    pub label: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct AgentSetupArgs {
    /// Which agent to configure
    #[arg(value_enum)]
    pub agent: SetupAgent,
    /// Print the configuration instead of writing it
    #[arg(long)]
    pub print: bool,
    /// opencode: install the plugin for every repo (~/.config/opencode)
    /// instead of this one. pi's extension is always installed for every repo
    #[arg(long)]
    pub global: bool,
}

/// Agents `codemark agent setup` can configure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum SetupAgent {
    /// Codex CLI: an MCP server in ~/.codex/config.toml ($CODEX_HOME)
    Codex,
    /// Gemini CLI: an MCP server in the repo's .gemini/settings.json
    Gemini,
    /// opencode: a plugin in the repo's .opencode/plugins/ (comments are pushed)
    Opencode,
    /// pi: an extension in ~/.pi/agent/extensions/codemark/ (comments are pushed)
    Pi,
}

#[derive(Debug, clap::Args)]
pub struct CommentListArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Bookmark ID (full UUID or unambiguous prefix)
    pub bookmark_id: String,
}

#[derive(Debug, clap::Args)]
pub struct CommentEditArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Comment ID (full UUID or unambiguous prefix)
    pub comment_id: String,

    /// New Markdown body for the comment
    #[arg(long)]
    pub body: String,
}

#[derive(Debug, clap::Args)]
pub struct CommentRmArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Comment ID (full UUID or unambiguous prefix)
    pub comment_id: String,
}

#[derive(Debug, clap::Args)]
pub struct CommentReanchorArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Comment ID (full UUID or unambiguous prefix)
    pub comment_id: String,

    /// New code to point at, same syntax as `comment add --range`
    #[arg(long, required_unless_present = "detach", conflicts_with = "detach")]
    pub range: Option<String>,

    /// Drop the anchor so the comment is about the whole bookmark
    #[arg(long)]
    pub detach: bool,
}

#[derive(Debug, clap::Args)]
pub struct TourArgs {
    #[command(subcommand)]
    pub command: TourCommand,
}

#[derive(Debug, Subcommand)]
pub enum TourCommand {
    /// List local collections and remote tours
    List(TourListArgs),

    /// Create a new local collection
    Create(CollectionCreateArgs),

    /// Add bookmarks to a collection
    Add(CollectionAddArgs),

    /// Remove bookmarks from a collection
    Remove(CollectionRemoveArgs),

    /// Delete a collection (bookmarks are kept by default)
    Delete(CollectionDeleteArgs),

    /// Show bookmarks in a collection
    Show(CollectionShowArgs),

    /// Publish a collection to Codetours
    Push(PublishArgs),

    /// Pull a tour from Codetours
    Pull(PullArgs),

    /// Show changes since last publish
    Diff(DiffArgs),

    /// Batch-resolve all bookmarks in a collection
    Resolve(CollectionResolveArgs),

    /// Reorder bookmarks in a collection
    Reorder(CollectionReorderArgs),

    /// Manage tags for a collection
    Tag(CollectionTagArgs),

    /// Manage links for a collection
    Link(CollectionLinkArgs),

    /// Add notes, tags, or links to a collection
    Annotate(CollectionAnnotateArgs),

    /// Clone a collection as a starting point for a new one (forks its steps)
    Copy(CollectionCopyArgs),

    /// Move a collection to another branch (forks its steps onto the target)
    Move(CollectionMoveArgs),
}

/// Options shared by `copy` and `move`.
#[derive(Debug, clap::Args)]
pub struct TransferArgs {
    /// Re-resolve every step on this branch (read from git, no checkout
    /// needed). Defaults to the current branch's working tree.
    #[arg(long, value_name = "BRANCH")]
    pub to: Option<String>,

    /// What to do with steps that don't match on the target: `fail` writes
    /// nothing; `drop` leaves them out (a move never deletes their bookmarks)
    #[arg(long, value_name = "fail|drop", default_value = "fail")]
    pub on_unmatched: String,

    /// Also accept relaxed, minimized and hash-fallback matches. Off by default
    /// because a loose query can land on unrelated code; accepted fuzzy steps
    /// are recorded as drifted
    #[arg(long)]
    pub allow_fuzzy: bool,

    /// Report what would happen without writing anything
    #[arg(long)]
    pub dry_run: bool,

    /// Who is performing the transfer (recorded as the copy's creator)
    #[arg(long)]
    pub created_by: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct CollectionCopyArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Collection to copy
    pub name: String,

    /// Name for the new collection (default: `<name>-<branch>`)
    #[arg(long = "as", value_name = "NEW_NAME")]
    pub new_name: Option<String>,

    #[command(flatten)]
    pub transfer: TransferArgs,
}

#[derive(Debug, clap::Args)]
pub struct CollectionMoveArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Collection to move
    pub name: String,

    #[command(flatten)]
    pub transfer: TransferArgs,
}

#[derive(Debug, clap::Args)]
pub struct TourListArgs {
    #[command(flatten)]
    pub dbfmt: DbFormatArgs,
    /// Server URL or name (for remote tours)
    #[arg(long)]
    pub server: Option<String>,

    /// Filter by repository URL
    #[arg(long)]
    pub repo: Option<String>,

    /// List all tours, ignoring the current repository context
    #[arg(long, conflicts_with = "repo")]
    pub all: bool,

    /// Maximum results to return
    #[arg(long, default_value = "50")]
    pub limit: usize,

    /// Offset for pagination
    #[arg(long, default_value = "0")]
    pub offset: usize,

    /// Custom line format template (placeholders: {ID}, {NAME}, {COUNT}, {DESCRIPTION}, {CREATED})
    #[arg(long)]
    pub line_format: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct CollectionAnnotateArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
    /// Collection name
    pub name: String,

    /// Tag labels to add
    #[arg(long)]
    pub tag: Vec<String>,

    /// Links to add (format: "url,label")
    #[arg(long)]
    pub link: Vec<String>,

    /// Notes to add
    #[arg(long)]
    pub note: Vec<String>,

    /// Replace the collection's recorded creation prompt (there is only one,
    /// so this overwrites any previous value). Omitting this leaves the
    /// existing prompt unchanged; use --clear-prompt to remove it.
    #[arg(long)]
    pub prompt: Option<String>,

    /// Remove the collection's recorded creation prompt
    #[arg(long, conflicts_with = "prompt")]
    pub clear_prompt: bool,
}

// === Health Namespace ===

#[derive(Debug, clap::Args)]
pub struct HealthArgs {
    #[command(subcommand)]
    pub command: HealthCommand,
}

#[derive(Debug, Subcommand)]
pub enum HealthCommand {
    /// Print health summary
    Status(HealthStatusArgs),

    /// Run resolution/validation pass
    Check(HealArgs),

    /// Remove old archived bookmarks
    Gc(GcArgs),
}

// === Data Namespace ===

#[derive(Debug, clap::Args)]
pub struct DataArgs {
    #[command(subcommand)]
    pub command: DataCommand,
}

#[derive(Debug, Subcommand)]
pub enum DataCommand {
    /// Export bookmarks to JSON/CSV
    Export(ExportArgs),

    /// Import bookmarks from JSON
    Import(ImportArgs),

    /// Rebuild semantic search embeddings
    #[cfg(feature = "semantic")]
    Reindex(ReindexArgs),
}

/// Arguments for the `codemark repo` subcommand.
#[derive(Debug, clap::Args)]
pub struct RepoArgs {
    #[command(subcommand)]
    pub command: RepoCommand,
}

#[derive(Debug, Subcommand)]
pub enum RepoCommand {
    /// List all known repositories in the global registry
    List(RepoListArgs),

    /// Show details for a repository (current or by owner/name)
    #[command(name = "show")]
    ShowRepo(RepoShowArgs),

    /// Set the server URL for a repository
    #[command(name = "set-server")]
    SetServer(RepoSetServerArgs),

    /// Reconcile the current repository's path in the global registry.
    ///
    /// Run this from the repository's new location after moving it on disk to update
    /// the registry without recreating .codemark/.
    Sync(RepoSyncArgs),

    /// Remove registry entries whose repo_root no longer exists on disk
    Prune(RepoPruneArgs),
}

#[derive(Debug, clap::Args)]
pub struct RepoPruneArgs {
    #[command(flatten)]
    pub output: OutputArgs,
    /// Show what would be removed without modifying the registry
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, clap::Args)]
pub struct RepoShowArgs {
    #[command(flatten)]
    pub dbfmt: DbFormatArgs,
    /// Repository reference (owner/name) - defaults to current repo
    pub repo: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct RepoSetServerArgs {
    #[command(flatten)]
    pub dbfmt: DbFormatArgs,
    /// Server URL (e.g., https://codemark.example.com)
    pub server: String,

    /// Repository reference (owner/name) - defaults to current repo
    pub repo: Option<String>,
}

/// Arguments for the `codemark auth` subcommand.
#[derive(Debug, clap::Args)]
pub struct AuthArgs {
    #[command(subcommand)]
    pub command: AuthCommand,
}

#[derive(Debug, Subcommand)]
pub enum AuthCommand {
    /// Login to a Codetours server
    Login(AuthLoginArgs),

    /// Logout from a server
    Logout(AuthLogoutArgs),

    /// List authenticated servers
    List(AuthListArgs),
}

#[derive(Debug, clap::Args)]
pub struct AuthLoginArgs {
    #[command(flatten)]
    pub output: OutputArgs,
    /// Server URL (defaults to the public Codetours server)
    #[arg(default_value = crate::DEFAULT_SERVER_URL)]
    pub server: String,

    /// Auth token (if you have one already)
    #[arg(long)]
    pub token: Option<String>,

    /// Username for this account (defaults to "default")
    #[arg(long)]
    pub username: Option<String>,

    /// Forge type (github, gitlab, bitbucket, generic)
    #[arg(long, default_value = "github")]
    pub forge: String,
}

#[derive(Debug, clap::Args)]
pub struct AuthLogoutArgs {
    #[command(flatten)]
    pub output: OutputArgs,
    /// Server URL (e.g., https://codemark.example.com)
    pub server: String,

    /// Username to log out (omit to log out all accounts for this server)
    #[arg(long)]
    pub user: Option<String>,
}

/// Arguments for the `codemark install-skill` subcommand.
#[derive(Debug, clap::Args)]
pub struct InstallSkillArgs {
    #[command(flatten)]
    pub output: OutputArgs,
    /// Target AI coding agent (determines the install directory). Claude's
    /// user scope honors `CLAUDE_CONFIG_DIR`.
    #[arg(
        long,
        value_enum,
        required_unless_present_any = ["check", "update", "dir", "print"],
        conflicts_with = "dir"
    )]
    pub agent: Option<SkillAgent>,

    /// Install scope: user (global) or project (current repo)
    #[arg(
        long,
        value_enum,
        required_unless_present_any = ["check", "update", "dir", "print"],
        conflicts_with = "dir"
    )]
    pub scope: Option<SkillScope>,

    /// Skills directory to install into (or check/update) instead of an
    /// agent's default, e.g. a config dir mounted elsewhere in a sandbox. The
    /// skill lands in `<DIR>/codemark`.
    #[arg(long, value_name = "DIR")]
    pub dir: Option<PathBuf>,

    /// Install the skill of another release, downloaded from GitHub. Defaults
    /// to the skill built into this binary (offline). A different version is
    /// pinned: --check and --update leave it alone.
    #[arg(long, conflicts_with_all = ["check", "update"])]
    pub version: Option<String>,

    /// Overwrite an existing install without confirmation
    #[arg(long, conflicts_with_all = ["check", "update"])]
    pub force: bool,

    /// Don't install: report every installed codemark skill whose version
    /// doesn't match this binary, with the command that updates it.
    /// Narrow the scan with --agent/--scope, or point it at --dir.
    #[arg(long, conflicts_with = "update")]
    pub check: bool,

    /// Rewrite every installed codemark skill that doesn't match this binary
    /// from the skill built into it (offline). Skips pinned installs. Narrow
    /// with --agent/--scope, or point it at --dir.
    #[arg(long)]
    pub update: bool,

    /// Print a skill file built into this binary (default SKILL.md) to stdout
    /// instead of installing, e.g. `--print queries/rust.md`.
    #[arg(
        long,
        value_name = "FILE",
        num_args = 0..=1,
        default_missing_value = "SKILL.md",
        conflicts_with_all = ["agent", "scope", "dir", "version", "force", "check", "update"]
    )]
    pub print: Option<String>,
}

/// Supported agent targets for skill installation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SkillAgent {
    /// Claude Code (~/.claude/skills or ./.claude/skills)
    Claude,
    /// GitHub Copilot (~/.copilot/skills or ./.github/skills)
    Copilot,
    /// Generic Agent Skills location (~/.agents/skills or ./.agents/skills)
    Agents,
    /// Gemini CLI (~/.gemini or ./.gemini)
    Gemini,
}

/// Install scope for a skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SkillScope {
    /// Install globally for the current user
    User,
    /// Install into the current project/repository
    Project,
}

/// Arguments for the languages command group.
#[derive(Debug, clap::Args)]
pub struct LanguagesArgs {
    #[command(subcommand)]
    pub command: Option<LanguagesCommand>,
}

/// Subcommands for managing languages and WASM grammars.
#[derive(Debug, Subcommand)]
pub enum LanguagesCommand {
    /// Add a new language from a compiled .wasm grammar file
    Add(LanguagesAddArgs),

    /// List all supported languages (built-in and dynamic)
    List(LanguagesListArgs),

    /// Validate installed dynamic WASM grammars
    Validate(LanguagesValidateArgs),

    /// Download and install a language from the registry
    Install(LanguagesInstallArgs),

    /// Browse the grammar-profile registry
    Registry(LanguagesRegistryArgs),

    /// Author a language profile (registry contributors)
    #[cfg(feature = "profile-authoring")]
    #[command(subcommand)]
    Profile(ProfileCommand),
}

/// Profile-authoring subcommands.
///
/// Gated behind the off-by-default `profile-authoring` feature: these are needed
/// by people contributing profiles to the grammar registry, not by people
/// installing a language. Consumers get `languages add`, `list` and `validate`.
#[cfg(feature = "profile-authoring")]
#[derive(Debug, Subcommand)]
pub enum ProfileCommand {
    /// Propose a profile by parsing sample files with a grammar
    Init(ProfileInitArgs),
}

#[cfg(feature = "profile-authoring")]
#[derive(Debug, clap::Args)]
pub struct ProfileInitArgs {
    #[command(flatten)]
    pub output: OutputArgs,

    /// Path to the compiled .wasm grammar file
    pub wasm_file: std::path::PathBuf,

    /// Sample source file to learn the grammar's structure from (repeatable).
    /// More samples covering more constructs give a better proposal.
    #[arg(long, short, required = true)]
    pub sample: Vec<std::path::PathBuf>,

    /// The language name to write into the manifest
    #[arg(long, short)]
    pub name: Option<String>,

    /// Comma-separated file extensions to write into the manifest
    #[arg(long, short)]
    pub extensions: Option<String>,

    /// Write the proposed manifest here instead of printing it. Never writes to
    /// the grammar cache — installing stays a separate, explicit step.
    #[arg(long, short)]
    pub out: Option<std::path::PathBuf>,
}

#[derive(Debug, clap::Args)]
pub struct LanguagesAddArgs {
    #[command(flatten)]
    pub output: OutputArgs,
    /// Path to the compiled .wasm grammar file
    pub wasm_file: std::path::PathBuf,

    /// The language name (e.g., "ruby", "lua").
    /// Required unless --from-registry supplies it.
    #[arg(long, short, required_unless_present = "from_registry")]
    pub name: Option<String>,

    /// Comma-separated list of file extensions (e.g., "rb,ru").
    /// Required unless --from-registry supplies them.
    #[arg(long, short, required_unless_present = "from_registry")]
    pub extensions: Option<String>,

    /// Install with the curated profile for this language from the grammar
    /// registry, instead of an empty profile. --name/--extensions still win.
    #[arg(long, value_name = "LANGUAGE")]
    pub from_registry: Option<String>,

    /// Bypass the cached registry index and re-fetch it
    #[arg(long, requires = "from_registry")]
    pub refresh: bool,

    /// Let this grammar replace a built-in language of the same name or
    /// extension. Without it, such an install is refused.
    #[arg(long)]
    pub override_builtin: bool,
}

#[derive(Debug, clap::Args)]
pub struct LanguagesInstallArgs {
    #[command(flatten)]
    pub output: OutputArgs,

    /// Language to install (see `codemark languages registry list`)
    pub language: String,

    /// Override the language name written into the manifest
    #[arg(long, short)]
    pub name: Option<String>,

    /// Override the comma-separated file extensions
    #[arg(long, short)]
    pub extensions: Option<String>,

    /// Bypass the cached registry index and re-fetch it
    #[arg(long)]
    pub refresh: bool,

    /// Let this grammar replace a built-in language of the same name or
    /// extension. Without it, such an install is refused.
    #[arg(long)]
    pub override_builtin: bool,
}

#[derive(Debug, clap::Args)]
pub struct LanguagesRegistryArgs {
    #[command(subcommand)]
    pub command: RegistryCommand,
}

/// Browse the grammar-profile registry.
#[derive(Debug, Subcommand)]
pub enum RegistryCommand {
    /// List the languages with a curated profile available
    List(RegistryListArgs),
}

#[derive(Debug, clap::Args)]
pub struct RegistryListArgs {
    #[command(flatten)]
    pub output: OutputArgs,

    /// Bypass the cached index and re-fetch it
    #[arg(long)]
    pub refresh: bool,
}

// --- Args structs for formerly unit-variant subcommands ---

#[derive(Debug, clap::Args)]
pub struct InitArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
}

#[derive(Debug, clap::Args)]
pub struct StatusArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
}

#[derive(Debug, clap::Args)]
pub struct HealthStatusArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
}

#[derive(Debug, clap::Args)]
pub struct RepoListArgs {
    #[command(flatten)]
    pub output: OutputArgs,
}

#[derive(Debug, clap::Args)]
pub struct RepoSyncArgs {
    #[command(flatten)]
    pub global: GlobalArgs,
}

#[derive(Debug, clap::Args)]
pub struct AuthListArgs {
    #[command(flatten)]
    pub output: OutputArgs,
}

#[derive(Debug, clap::Args)]
pub struct LanguagesListArgs {
    #[command(flatten)]
    pub output: OutputArgs,
}

#[derive(Debug, clap::Args)]
pub struct LanguagesValidateArgs {
    #[command(flatten)]
    pub output: OutputArgs,
}

#[cfg(test)]
mod tests {
    use super::*;

    // @lat: [[tests#Collection Creation Prompt#Clearing The Prompt Is Explicit]]
    #[test]
    fn clear_prompt_is_explicit_and_exclusive() {
        // Omitting --prompt must stay distinguishable from clearing it, so the
        // handler can leave an existing prompt untouched.
        let cli = Cli::try_parse_from(["codemark", "tour", "annotate", "t1"]).unwrap();
        let Command::Tour(TourArgs { command: TourCommand::Annotate(a) }) = cli.command else {
            panic!("expected tour annotate");
        };
        assert_eq!(a.prompt, None);
        assert!(!a.clear_prompt);

        let cli =
            Cli::try_parse_from(["codemark", "tour", "annotate", "t1", "--clear-prompt"]).unwrap();
        let Command::Tour(TourArgs { command: TourCommand::Annotate(a) }) = cli.command else {
            panic!("expected tour annotate");
        };
        assert_eq!(a.prompt, None);
        assert!(a.clear_prompt, "--clear-prompt must be the explicit removal signal");

        // Setting and clearing in one invocation is contradictory, so clap rejects it
        // rather than letting the handler pick a winner.
        assert!(
            Cli::try_parse_from([
                "codemark",
                "tour",
                "annotate",
                "t1",
                "--prompt",
                "x",
                "--clear-prompt",
            ])
            .is_err(),
            "--prompt and --clear-prompt must conflict"
        );
    }
}
