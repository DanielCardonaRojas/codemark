use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::parser::languages::GrammarIdentity;

// --- Enums ---

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BookmarkHealth {
    Active,
    Drifted,
    Stale,
    Archived,
}

impl fmt::Display for BookmarkHealth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BookmarkHealth::Active => write!(f, "active"),
            BookmarkHealth::Drifted => write!(f, "drifted"),
            BookmarkHealth::Stale => write!(f, "stale"),
            BookmarkHealth::Archived => write!(f, "archived"),
        }
    }
}

impl FromStr for BookmarkHealth {
    type Err = crate::error::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "active" => Ok(BookmarkHealth::Active),
            "drifted" => Ok(BookmarkHealth::Drifted),
            "stale" => Ok(BookmarkHealth::Stale),
            "archived" => Ok(BookmarkHealth::Archived),
            _ => Err(crate::error::Error::Input(format!("invalid bookmark health: {s}"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectionHealth {
    Active,
    Drifted,
    Stale,
}

impl fmt::Display for CollectionHealth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CollectionHealth::Active => write!(f, "active"),
            CollectionHealth::Drifted => write!(f, "drifted"),
            CollectionHealth::Stale => write!(f, "stale"),
        }
    }
}

impl FromStr for CollectionHealth {
    type Err = crate::error::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "active" => Ok(CollectionHealth::Active),
            "drifted" => Ok(CollectionHealth::Drifted),
            "stale" => Ok(CollectionHealth::Stale),
            _ => Err(crate::error::Error::Input(format!("invalid collection health: {s}"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectionLinkKind {
    Pr,
    Issue,
    Doc,
    Discussion,
    Dashboard,
    Repo,
    Tour,
    /// An artifact the agent itself produced (plan, generated doc/diagram,
    /// gist, published report), as opposed to a human-authored reference.
    Artifact,
    /// Another collection in this database, linked as related context. The
    /// URL is a `codemark://collection/<id>` route (see [`crate::route`]),
    /// so the TUI can follow it; build these with
    /// [`CollectionLink::to_collection`].
    Collection,
    Other,
}

impl CollectionLinkKind {
    pub const ALL_VARIANTS: &'static [&'static str] = &[
        "pr",
        "issue",
        "doc",
        "discussion",
        "dashboard",
        "repo",
        "tour",
        "artifact",
        "collection",
        "other",
    ];
}

impl fmt::Display for CollectionLinkKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CollectionLinkKind::Pr => write!(f, "pr"),
            CollectionLinkKind::Issue => write!(f, "issue"),
            CollectionLinkKind::Doc => write!(f, "doc"),
            CollectionLinkKind::Discussion => write!(f, "discussion"),
            CollectionLinkKind::Dashboard => write!(f, "dashboard"),
            CollectionLinkKind::Repo => write!(f, "repo"),
            CollectionLinkKind::Tour => write!(f, "tour"),
            CollectionLinkKind::Artifact => write!(f, "artifact"),
            CollectionLinkKind::Collection => write!(f, "collection"),
            CollectionLinkKind::Other => write!(f, "other"),
        }
    }
}

impl FromStr for CollectionLinkKind {
    type Err = crate::error::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pr" => Ok(CollectionLinkKind::Pr),
            "issue" => Ok(CollectionLinkKind::Issue),
            "doc" => Ok(CollectionLinkKind::Doc),
            "discussion" => Ok(CollectionLinkKind::Discussion),
            "dashboard" => Ok(CollectionLinkKind::Dashboard),
            "repo" => Ok(CollectionLinkKind::Repo),
            "tour" => Ok(CollectionLinkKind::Tour),
            "artifact" => Ok(CollectionLinkKind::Artifact),
            "collection" => Ok(CollectionLinkKind::Collection),
            "other" => Ok(CollectionLinkKind::Other),
            _ => Err(crate::error::Error::Input(format!("invalid collection link kind: {s}"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionMethod {
    Exact,
    Relaxed,
    HashFallback,
    Failed,
}

impl fmt::Display for ResolutionMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResolutionMethod::Exact => write!(f, "exact"),
            ResolutionMethod::Relaxed => write!(f, "relaxed"),
            ResolutionMethod::HashFallback => write!(f, "hash_fallback"),
            ResolutionMethod::Failed => write!(f, "failed"),
        }
    }
}

impl FromStr for ResolutionMethod {
    type Err = crate::error::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "exact" => Ok(ResolutionMethod::Exact),
            "relaxed" => Ok(ResolutionMethod::Relaxed),
            "hash_fallback" => Ok(ResolutionMethod::HashFallback),
            "failed" => Ok(ResolutionMethod::Failed),
            _ => Err(crate::error::Error::Input(format!("invalid resolution method: {s}"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    Public,
    Private,
}

impl fmt::Display for Visibility {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Visibility::Public => write!(f, "public"),
            Visibility::Private => write!(f, "private"),
        }
    }
}

impl FromStr for Visibility {
    type Err = crate::error::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "public" => Ok(Visibility::Public),
            "private" => Ok(Visibility::Private),
            _ => Err(crate::error::Error::Input(format!("invalid visibility: {s}"))),
        }
    }
}

// --- Domain structs ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookmarkComment {
    pub id: String,
    pub bookmark_id: String,
    pub author: String,
    pub body: String,
    pub created_at: String,
    pub parent_id: Option<String>,
    /// Tree-sitter query anchoring this comment to a node inside the
    /// bookmark's deepest landmark (see [`crate::engine::comment_anchor`]).
    /// `None` means the comment is about the whole bookmark. Replies leave it
    /// `None` and inherit their root comment's anchor.
    #[serde(default)]
    pub query: Option<String>,
    /// Hash of the anchored node's text at creation; breaks ties when
    /// `query` matches more than once.
    #[serde(default)]
    pub content_hash: Option<String>,
    /// Where the anchor pointed at creation (`L12-L14: <first line>`), shown
    /// when it no longer resolves.
    #[serde(default)]
    pub anchor_hint: Option<String>,
}

impl BookmarkComment {
    /// A new whole-bookmark comment with a fresh id and the current time
    /// (millisecond precision, so `ORDER BY created_at` is stable).
    pub fn new(
        bookmark_id: impl Into<String>,
        author: impl Into<String>,
        body: impl Into<String>,
    ) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            bookmark_id: bookmark_id.into(),
            author: author.into(),
            body: body.into(),
            created_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            parent_id: None,
            query: None,
            content_hash: None,
            anchor_hint: None,
        }
    }

    /// Attach a structural anchor, making this a comment on one node.
    pub fn with_anchor(mut self, anchor: crate::engine::comment_anchor::CommentAnchor) -> Self {
        self.query = Some(anchor.query);
        self.content_hash = Some(anchor.content_hash);
        self.anchor_hint = Some(anchor.anchor_hint);
        self
    }

    /// Whether this comment points at a node rather than the whole bookmark.
    pub fn is_anchored(&self) -> bool {
        self.query.is_some()
    }

    /// Order `comments` so each comes after its parent, as the `parent_id`
    /// foreign key requires on insert. Replies may nest at any depth and
    /// arrive in any order; a parent missing from the batch counts as
    /// already present. Errors on a cycle, which only a malformed pack holds.
    pub fn parents_first(comments: Vec<Self>) -> crate::error::Result<Vec<Self>> {
        let in_batch: std::collections::HashSet<String> =
            comments.iter().map(|c| c.id.clone()).collect();
        let mut placed = std::collections::HashSet::new();
        let mut ordered = Vec::with_capacity(comments.len());
        let mut pending = comments;
        while !pending.is_empty() {
            let (ready, waiting): (Vec<Self>, Vec<Self>) =
                pending.into_iter().partition(|c| match &c.parent_id {
                    Some(parent) => !in_batch.contains(parent) || placed.contains(parent),
                    None => true,
                });
            if ready.is_empty() {
                return Err(crate::error::Error::Operation(format!(
                    "comment replies form a cycle ({} comments)",
                    waiting.len()
                )));
            }
            placed.extend(ready.iter().map(|c| c.id.clone()));
            ordered.extend(ready);
            pending = waiting;
        }
        Ok(ordered)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Annotation {
    pub id: String,
    pub bookmark_id: String,
    pub added_at: String,
    pub added_by: Option<String>,
    pub notes: Option<String>,
    pub context: Option<String>,
    pub source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tag {
    pub bookmark_id: String,
    pub tag: String,
    pub added_at: String,
    pub added_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectionTag {
    pub collection_id: String,
    pub tag: String,
    pub added_at: String,
    pub added_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectionLink {
    pub id: String,
    pub collection_id: String,
    pub kind: CollectionLinkKind,
    pub label: String,
    pub url: String,
    pub sort_order: i32,
    pub added_at: String,
    pub added_by: Option<String>,
}

impl CollectionLink {
    /// A link from collection `from_id` to `target`, labelled with the
    /// target's name. The URL routes by full id (`codemark://collection/<id>`),
    /// so it stays unambiguous and survives the target being renamed.
    pub fn to_collection(from_id: &str, target: &Collection, added_by: Option<String>) -> Self {
        CollectionLink {
            id: uuid::Uuid::new_v4().to_string(),
            collection_id: from_id.to_string(),
            kind: CollectionLinkKind::Collection,
            label: target.name.clone(),
            url: crate::route::Route::Collection(target.id.clone()).to_string(),
            sort_order: 0,
            added_at: chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            added_by,
        }
    }

    /// The id (or id prefix) of the collection this link routes to, if its
    /// URL is a `codemark://collection/` route. Decided by the URL rather than
    /// [`kind`](Self::kind), so a hand-added link of another kind that points
    /// at a collection still counts.
    pub fn linked_collection_id(&self) -> Option<String> {
        crate::route::Route::collection_id(&self.url)
    }

    /// Whether this link is a link to a collection: by kind, or by its URL
    /// routing to one. Such links name local ids, so they stay out of packs.
    pub fn is_collection_link(&self) -> bool {
        self.kind == CollectionLinkKind::Collection || self.linked_collection_id().is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bookmark {
    pub id: String,
    pub query: String,
    pub language: String,
    /// Which grammar generated [`query`](Self::query) — see
    /// [`GrammarIdentity`](crate::parser::languages::GrammarIdentity).
    ///
    /// `language` is only a *name*, and a dynamic grammar can share a name with
    /// the built-in it overrides, so the name alone does not identify the
    /// grammar the query was written against. Resolution pairs the two via
    /// [`Language::from_identity`](crate::parser::languages::Language::from_identity).
    ///
    /// `None` for bookmarks created before schema v25 (and for packs written by
    /// an older codemark): they carry no record of which grammar they used, and
    /// those fall back to name-only resolution.
    #[serde(default)]
    pub grammar_source: Option<GrammarIdentity>,
    /// The bookmark this row was forked from when a collection was copied or
    /// moved (schema v27). `None` for ordinary bookmarks. Forked rows sit
    /// outside the `(repo_id, file_path, query)` dedup rule, so each tour owns
    /// its own copy of the step and its notes. See ADR 0001 (discussion #300).
    #[serde(default)]
    pub forked_from: Option<String>,
    /// The branch a forked row belongs to. Forks are only re-resolved when HEAD
    /// is on this branch, so healing from another worktree can't mix branches.
    #[serde(default)]
    pub branch: Option<String>,
    pub file_path: String,
    pub content_hash: Option<String>,
    pub commit_hash: Option<String>,
    pub health: BookmarkHealth,
    pub resolution_method: Option<ResolutionMethod>,
    pub last_resolved_at: Option<String>,
    pub stale_since: Option<String>,
    pub created_at: String,
    pub created_by: Option<String>,
    pub current_resolution_id: Option<String>,
    pub repo_id: Option<String>,
    // Aggregated from related tables
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub annotations: Vec<Annotation>,
    #[serde(default)]
    pub comments: Vec<BookmarkComment>,
}

impl Bookmark {
    /// Resolve the grammar this bookmark's query was generated against.
    ///
    /// The single place that pairs [`language`](Self::language) with
    /// [`grammar_source`](Self::grammar_source), so every reader agrees on which
    /// grammar a bookmark means. Prefer this over parsing `language` directly:
    /// a bare name can select a different grammar than the one that wrote the
    /// query (issue #244).
    ///
    /// Falls back to name-only resolution when no identity was recorded, which
    /// is the case for bookmarks created before schema v25.
    pub fn grammar(&self) -> crate::error::Result<crate::parser::languages::Language> {
        use crate::parser::languages::Language;
        let language = match self.grammar_source {
            Some(identity) => Language::from_identity(&self.language, identity)?,
            None => self.language.parse()?,
        };
        // Log requested *and* selected so the three outcomes are distinguishable
        // in a trace: an exact match, a recorded identity whose grammar is gone
        // (selected differs from requested), and a pre-v25 row with nothing
        // recorded at all (requested is None).
        tracing::debug!(
            target: "codemark::languages",
            name = %self.language,
            requested = ?self.grammar_source,
            selected = %language.identity(),
            "resolved bookmark grammar"
        );
        Ok(language)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolution {
    pub id: String,
    pub bookmark_id: String,
    pub resolved_at: String,
    pub health: BookmarkHealth,
    pub commit_hash: Option<String>,
    pub method: ResolutionMethod,
    pub match_count: Option<i32>,
    pub file_path: Option<String>,
    pub byte_range: Option<String>,
    pub line_range: Option<String>,
    pub content_hash: Option<String>,
    pub headline: Option<String>,
    pub snapshot: Option<String>,
    pub breadcrumbs: Option<String>,
    #[serde(default)]
    pub is_dirty: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Collection {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub visibility: Visibility,
    pub created_at: String,
    pub created_by: Option<String>,
    pub created_branch: Option<String>,
    pub published_at: Option<String>,
    pub published_commit_sha: Option<String>,
    pub repo_url: Option<String>,
    pub repo_id: Option<String>,
    pub status: Option<String>,
    pub health: Option<CollectionHealth>,
    pub health_computed_at: Option<String>,
    pub updated_at: Option<String>,
    pub imported_from_url: Option<String>,
    /// The prompt that motivated this collection, as a polished restatement of
    /// what the author asked for. Kept so a collection whose bookmarks have all
    /// drifted beyond repair can be recreated from the original intent.
    #[serde(default)]
    pub prompt: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Repo {
    pub id: String,
    pub repo_owner: String,
    pub repo_name: String,
    pub origin_url: Option<String>,
    pub repo_root: String,
    pub db_owner_email: String,
    pub db_owner_name: Option<String>,
    pub detected_at: String,
}

// --- Filter ---

#[derive(Debug, Default)]
pub struct BookmarkFilter {
    pub tag: Option<String>,
    pub health: Option<Vec<BookmarkHealth>>,
    pub file_path: Option<String>,
    pub language: Option<String>,
    pub created_by: Option<String>,
    pub collection: Option<String>,
    pub collection_id: Option<String>,
    pub limit: Option<usize>,
}

impl BookmarkFilter {
    pub fn health(mut self, health: Vec<BookmarkHealth>) -> Self {
        self.health = Some(health);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bookmark_health_round_trip() {
        for health in [
            BookmarkHealth::Active,
            BookmarkHealth::Drifted,
            BookmarkHealth::Stale,
            BookmarkHealth::Archived,
        ] {
            let s = health.to_string();
            let parsed: BookmarkHealth = s.parse().unwrap();
            assert_eq!(health, parsed);
        }
    }

    #[test]
    fn resolution_method_round_trip() {
        for method in [
            ResolutionMethod::Exact,
            ResolutionMethod::Relaxed,
            ResolutionMethod::HashFallback,
            ResolutionMethod::Failed,
        ] {
            let s = method.to_string();
            let parsed: ResolutionMethod = s.parse().unwrap();
            assert_eq!(method, parsed);
        }
    }

    #[test]
    fn collection_links_are_recognized_by_kind_or_route() {
        let link = |kind, url: &str| CollectionLink {
            id: "l".into(),
            collection_id: "c".into(),
            kind,
            label: "x".into(),
            url: url.into(),
            sort_order: 0,
            added_at: "2026-12-29T00:00:00Z".into(),
            added_by: None,
        };
        assert!(link(CollectionLinkKind::Collection, "https://example.com").is_collection_link());
        assert!(
            link(CollectionLinkKind::Tour, "codemark://collection/deadbeef").is_collection_link()
        );
        assert!(!link(CollectionLinkKind::Tour, "https://example.com").is_collection_link());
        assert!(
            !link(CollectionLinkKind::Doc, "codemark://bookmark/deadbeef").is_collection_link()
        );
    }

    #[test]
    fn collection_link_kind_round_trips_every_variant() {
        for name in CollectionLinkKind::ALL_VARIANTS {
            let kind: CollectionLinkKind = name.parse().unwrap();
            assert_eq!(kind.to_string(), *name);
        }
        assert_eq!("artifact".parse::<CollectionLinkKind>().unwrap(), CollectionLinkKind::Artifact);
    }

    #[test]
    fn invalid_health_returns_error() {
        assert!("bogus".parse::<BookmarkHealth>().is_err());
    }

    #[test]
    fn bookmark_serializes_to_json() {
        let bookmark = Bookmark {
            id: "test-id".into(),
            query: "(function_declaration) @target".into(),
            language: "swift".into(),
            grammar_source: None,
            forked_from: None,
            branch: None,
            file_path: "src/main.swift".into(),
            content_hash: Some("sha256:abcd1234abcd1234".into()),
            commit_hash: None,
            health: BookmarkHealth::Active,
            resolution_method: Some(ResolutionMethod::Exact),
            last_resolved_at: None,
            stale_since: None,
            created_at: "2026-04-01T00:00:00Z".into(),
            created_by: None,
            current_resolution_id: None,
            repo_id: None,
            tags: vec!["auth".into()],
            annotations: vec![],
            comments: vec![],
        };
        let json = serde_json::to_string(&bookmark).unwrap();
        let parsed: Bookmark = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.id, "test-id");
        assert_eq!(parsed.health, BookmarkHealth::Active);
    }
}
