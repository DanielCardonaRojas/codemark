#!/usr/bin/env bash
#
# Regenerate the README screenshot gallery from the live TUI.
#
# The TUI is run against a curated *fixture* knowledge base, never the repo's
# live working database (.codemark/codemark.db). That DB keeps gaining issue and
# WIP collections as we dogfood codemark, which would leak into the recordings
# and shift the tapes' position-based keystrokes.
#
# The fixture is a throwaway clone of this repo at FIXTURE_REV (a pinned commit,
# so previews and health states are stable between captures), seeded by
# seed-fixture.sh with a known set of bookmarks and collections. The previews
# resolve against real source files at that commit.
#
# Pipeline:
#   1. build the `codemark-tui` (TUI) and `codemark` (CLI) binaries
#   2. clone the repo at FIXTURE_REV into a sandbox and seed the fixture DB
#   3. run each vhs tape from the fixture clone, capturing into screenshots/images/
#
# Requirements: cargo, git, and `vhs` (https://github.com/charmbracelet/vhs).
# Install vhs locally with: brew install vhs   (Linux: see the vhs README).
#
# Usage: screenshots/capture.sh
#
# Environment:
#   FIXTURE_REV  commit the fixture clone checks out (default: the pin in
#                seed-fixture.sh). Bump the pin there to refresh the code shown
#                in the gallery; the seed fails if a bookmarked function is gone.
#
# Output (overwrites the committed gallery images in screenshots/images/):
#   codemark_tui_demo.gif           (the animated tour — the README's lead visual)
#   codemark_tui_theme_<slug>.png   (one per color scheme)

set -euo pipefail

# Unset NO_COLOR if it was set by the environment (e.g. CI or an AI harness)
# so that the TUI renders with full color for the screenshots.
unset NO_COLOR
export COLORTERM=truecolor

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SHOTS_DIR="$REPO_ROOT/screenshots"
IMAGES_DIR="$SHOTS_DIR/images"
mkdir -p "$IMAGES_DIR"

command -v vhs   >/dev/null || { echo "error: vhs not found (brew install vhs)"; exit 1; }
command -v cargo >/dev/null || { echo "error: cargo not found"; exit 1; }

# The tapes render with SF Mono Nerd Font so the TUI's Nerd Font icons appear.
# Warn (don't fail) if it's missing — vhs falls back to a default font, which
# produces iconless screenshots.
if command -v fc-list >/dev/null && ! fc-list | grep -qi "SFMono Nerd Font"; then
  echo "warning: 'SFMono Nerd Font' not found; icons will not render."
  echo "         Install it (macOS: brew tap epk/epk && brew install font-sf-mono-nerd-font)."
fi

echo "==> Building binaries"
# Build both the TUI (what we screenshot) and the CLI (used below to seed the
# fixture database and the sandboxed global registry).
cargo build --release -p codemark-tui --bin codemark-tui
cargo build --release -p codemark-cli --bin codemark

BIN_DIR="$REPO_ROOT/target/release"

# Sandbox the *global* codemark state (registry/config/cache) so capturing never
# touches the developer's real global state and stays reproducible.
SANDBOX="$(mktemp -d)"
trap 'rm -rf "$SANDBOX"' EXIT
unset CODEMARK_DB # would override the fixture DB the CLI finds from its cwd
export CODEMARK_DATA_DIR="$SANDBOX/data"
export XDG_CONFIG_HOME="$SANDBOX/config"
export XDG_DATA_HOME="$SANDBOX/data"
export XDG_CACHE_HOME="$SANDBOX/cache"

# Grammars aren't compiled in (since 0.8.0), and the gallery's bookmarks are
# Rust. Parse with the same pinned registry grammars the test suite uses, so the
# shots are reproducible and don't depend on network access mid-capture.
"$REPO_ROOT/scripts/fetch-test-grammars.sh"
export CODEMARK_GRAMMARS_DIR="$REPO_ROOT/tests/grammars"

# Clone the repo at FIXTURE_REV into the sandbox and seed the fixture DB there
# (see seed-fixture.sh). The TUI finds the database from its working directory
# and resolves previews relative to it, so the tapes run from this clone. It's
# named `codemark` so the TUI's repo label matches the project.
FIXTURE_REPO="$SANDBOX/codemark"
echo "==> Seeding fixture"
CODEMARK="$BIN_DIR/codemark" "$SHOTS_DIR/seed-fixture.sh" "$FIXTURE_REPO"

# Seed the sandboxed global registry. The Repos tab reads the global registry.db
# (under CODEMARK_DATA_DIR), which the sandbox above points at an empty temp dir.
# The registry is only ever populated as a side effect of running a codemark CLI
# command in a repo — the TUI just reads it. seed-fixture.sh already ran CLI
# commands in the fixture clone; run one more so this doesn't hinge on it.
echo "==> Seeding sandboxed registry (Repos tab)"
( cd "$FIXTURE_REPO" && "$BIN_DIR/codemark" init >/dev/null )

# The search tapes demo semantic search. Seeding embeds bookmarks best-effort,
# so a model that failed to load or download would leave the recordings showing
# empty results. Reindex explicitly: it fails loudly if embeddings can't be made.
echo "==> Indexing fixture for semantic search"
( cd "$FIXTURE_REPO" && "$BIN_DIR/codemark" reindex >/dev/null )

echo "==> Capturing screenshots"
# vhs does not interpolate env vars in `Screenshot`/`Output` paths, so we
# template the tapes instead: each uses a literal `__OUT__` token for its output
# dir, substituted with the absolute images dir into a rendered copy. vhs runs
# from the fixture clone (so the TUI auto-detects the fixture DB) while the
# rendered output path stays absolute — decoupling cwd from output location.
RENDER_DIR="$SANDBOX/tapes"
mkdir -p "$RENDER_DIR"

# record_gif <tape-basename> <gif-name> [width]: render a GIF tape from the
# fixture clone, then downscale + repalette it with ffmpeg (default 1280px wide)
# into the images dir, like the hand-written blocks below. The tape writes
# <gif-name> into __OUT__.
record_gif() {
  local tape="$1" gif="$2" width="${3:-1280}" rendered="$RENDER_DIR/$1.tape"
  echo "    - $tape.tape (gif)"
  if command -v ffmpeg >/dev/null; then
    sed "s#__OUT__#$SANDBOX#g" "$SHOTS_DIR/$tape.tape" > "$rendered"
    ( cd "$FIXTURE_REPO" && PATH="$BIN_DIR:$PATH" vhs "$rendered" )
    local raw="$SANDBOX/${tape}_raw.gif" pal="$SANDBOX/${tape}_palette.png"
    mv "$SANDBOX/$gif" "$raw"
    ffmpeg -y -loglevel error -i "$raw" \
      -vf "scale=$width:-1:flags=lanczos,palettegen=stats_mode=diff" "$pal"
    ffmpeg -y -loglevel error -i "$raw" -i "$pal" \
      -lavfi "scale=$width:-1:flags=lanczos[x];[x][1:v]paletteuse=dither=bayer:bayer_scale=3" \
      "$IMAGES_DIR/$gif"
  else
    echo "      warning: ffmpeg not found; recording GIF at full size (large file)."
    sed "s#__OUT__#$IMAGES_DIR#g" "$SHOTS_DIR/$tape.tape" > "$rendered"
    ( cd "$FIXTURE_REPO" && PATH="$BIN_DIR:$PATH" vhs "$rendered" )
  fi
}

# record_png <tape-basename>: render a still (thumbnail) tape into the images dir.
record_png() {
  local tape="$1" rendered="$RENDER_DIR/$1.tape"
  echo "    - $tape.tape (png)"
  sed "s#__OUT__#$IMAGES_DIR#g" "$SHOTS_DIR/$tape.tape" > "$rendered"
  ( cd "$FIXTURE_REPO" && PATH="$BIN_DIR:$PATH" vhs "$rendered" )
}

# Per-theme gallery: one main-view shot per base16/base24 scheme (the themes
# that re-theme the whole TUI). The scheme list comes from the binary itself, so
# the gallery grows automatically as schemes are added. CODEMARK_TUI_THEME
# selects the scheme at runtime; theme.tape uses Padding 0 so vhs's own theme is
# irrelevant.
echo "    - theme.tape (per scheme)"
slugify() { echo "$1" | tr '[:upper:]' '[:lower:]' | sed -E 's/[^a-z0-9]+/-/g; s/^-+|-+$//g'; }
while IFS= read -r scheme; do
  [ -n "$scheme" ] || continue
  slug="$(slugify "$scheme")"
  shot="codemark_tui_theme_${slug}.png"
  echo "        - $scheme -> $shot"
  rendered="$RENDER_DIR/theme-$slug.tape"
  sed -e "s#__OUT__#$IMAGES_DIR#g" -e "s#__SHOT__#$shot#g" "$SHOTS_DIR/theme.tape" > "$rendered"
  ( cd "$FIXTURE_REPO" && PATH="$BIN_DIR:$PATH" CODEMARK_TUI_THEME="$scheme" vhs "$rendered" )
done < <("$BIN_DIR/codemark-tui" --list-schemes)

# Animated demo GIF: browse through bookmarks with the arrow keys. vhs records
# at full TUI resolution; we then downscale + repalette with ffmpeg to keep the
# committed GIF README-friendly (~1280px wide). Skipped if ffmpeg is missing.
echo "    - demo.tape (gif)"
GIF_FINAL="$IMAGES_DIR/codemark_tui_demo.gif"
if command -v ffmpeg >/dev/null; then
  GIF_RAW="$SANDBOX/demo_raw.gif"
  rendered="$RENDER_DIR/demo.tape"
  sed "s#__OUT__#$SANDBOX#g" "$SHOTS_DIR/demo.tape" > "$rendered"
  # demo.tape writes codemark_tui_demo.gif into the __OUT__ dir (the sandbox).
  ( cd "$FIXTURE_REPO" && PATH="$BIN_DIR:$PATH" vhs "$rendered" )
  mv "$SANDBOX/codemark_tui_demo.gif" "$GIF_RAW"
  # Two-pass palette for clean colors at the smaller size.
  PAL="$SANDBOX/palette.png"
  ffmpeg -y -loglevel error -i "$GIF_RAW" \
    -vf "scale=1280:-1:flags=lanczos,palettegen=stats_mode=diff" "$PAL"
  ffmpeg -y -loglevel error -i "$GIF_RAW" -i "$PAL" \
    -lavfi "scale=1280:-1:flags=lanczos[x];[x][1:v]paletteuse=dither=bayer:bayer_scale=3" \
    "$GIF_FINAL"
else
  echo "      warning: ffmpeg not found; recording GIF at full size (large file)."
  rendered="$RENDER_DIR/demo.tape"
  sed "s#__OUT__#$IMAGES_DIR#g" "$SHOTS_DIR/demo.tape" > "$rendered"
  ( cd "$FIXTURE_REPO" && PATH="$BIN_DIR:$PATH" vhs "$rendered" )
fi

# Settings overlay demo GIF: open Settings and cycle its tabs. Same two-pass
# ffmpeg downscale as the main demo so the committed GIF stays README-friendly.
echo "    - settings.tape (gif)"
SETTINGS_GIF_FINAL="$IMAGES_DIR/codemark_tui_settings.gif"
if command -v ffmpeg >/dev/null; then
  SETTINGS_GIF_RAW="$SANDBOX/settings_raw.gif"
  rendered="$RENDER_DIR/settings.tape"
  sed "s#__OUT__#$SANDBOX#g" "$SHOTS_DIR/settings.tape" > "$rendered"
  # settings.tape writes codemark_tui_settings.gif into the __OUT__ dir (sandbox).
  ( cd "$FIXTURE_REPO" && PATH="$BIN_DIR:$PATH" vhs "$rendered" )
  mv "$SANDBOX/codemark_tui_settings.gif" "$SETTINGS_GIF_RAW"
  PAL="$SANDBOX/settings_palette.png"
  ffmpeg -y -loglevel error -i "$SETTINGS_GIF_RAW" \
    -vf "scale=1280:-1:flags=lanczos,palettegen=stats_mode=diff" "$PAL"
  ffmpeg -y -loglevel error -i "$SETTINGS_GIF_RAW" -i "$PAL" \
    -lavfi "scale=1280:-1:flags=lanczos[x];[x][1:v]paletteuse=dither=bayer:bayer_scale=3" \
    "$SETTINGS_GIF_FINAL"
else
  echo "      warning: ffmpeg not found; recording GIF at full size (large file)."
  rendered="$RENDER_DIR/settings.tape"
  sed "s#__OUT__#$IMAGES_DIR#g" "$SHOTS_DIR/settings.tape" > "$rendered"
  ( cd "$FIXTURE_REPO" && PATH="$BIN_DIR:$PATH" vhs "$rendered" )
fi

# Settings thumbnail: a single still (Theme tab) used as the gallery poster.
echo "    - settings-thumb.tape (png)"
rendered="$RENDER_DIR/settings-thumb.tape"
sed "s#__OUT__#$IMAGES_DIR#g" "$SHOTS_DIR/settings-thumb.tape" > "$rendered"
( cd "$FIXTURE_REPO" && PATH="$BIN_DIR:$PATH" vhs "$rendered" )

# Search demo GIF: full-text vs semantic search. Same two-pass ffmpeg downscale
# as the other demo GIFs so the committed GIF stays README-friendly.
echo "    - search.tape (gif)"
SEARCH_GIF_FINAL="$IMAGES_DIR/codemark_tui_search.gif"
if command -v ffmpeg >/dev/null; then
  SEARCH_GIF_RAW="$SANDBOX/search_raw.gif"
  rendered="$RENDER_DIR/search.tape"
  sed "s#__OUT__#$SANDBOX#g" "$SHOTS_DIR/search.tape" > "$rendered"
  # search.tape writes codemark_tui_search.gif into the __OUT__ dir (sandbox).
  ( cd "$FIXTURE_REPO" && PATH="$BIN_DIR:$PATH" vhs "$rendered" )
  mv "$SANDBOX/codemark_tui_search.gif" "$SEARCH_GIF_RAW"
  PAL="$SANDBOX/search_palette.png"
  ffmpeg -y -loglevel error -i "$SEARCH_GIF_RAW" \
    -vf "scale=1280:-1:flags=lanczos,palettegen=stats_mode=diff" "$PAL"
  ffmpeg -y -loglevel error -i "$SEARCH_GIF_RAW" -i "$PAL" \
    -lavfi "scale=1280:-1:flags=lanczos[x];[x][1:v]paletteuse=dither=bayer:bayer_scale=3" \
    "$SEARCH_GIF_FINAL"
else
  echo "      warning: ffmpeg not found; recording GIF at full size (large file)."
  rendered="$RENDER_DIR/search.tape"
  sed "s#__OUT__#$IMAGES_DIR#g" "$SHOTS_DIR/search.tape" > "$rendered"
  ( cd "$FIXTURE_REPO" && PATH="$BIN_DIR:$PATH" vhs "$rendered" )
fi

# Search thumbnail: a single still (Semantic results) used as the gallery poster.
echo "    - search-thumb.tape (png)"
rendered="$RENDER_DIR/search-thumb.tape"
sed "s#__OUT__#$IMAGES_DIR#g" "$SHOTS_DIR/search-thumb.tape" > "$rendered"
( cd "$FIXTURE_REPO" && PATH="$BIN_DIR:$PATH" vhs "$rendered" )

# Filter demo GIF: narrow pane contents with `/` (distinct from search). Same
# two-pass ffmpeg downscale as the other demo GIFs.
echo "    - filter.tape (gif)"
FILTER_GIF_FINAL="$IMAGES_DIR/codemark_tui_filter.gif"
if command -v ffmpeg >/dev/null; then
  FILTER_GIF_RAW="$SANDBOX/filter_raw.gif"
  rendered="$RENDER_DIR/filter.tape"
  sed "s#__OUT__#$SANDBOX#g" "$SHOTS_DIR/filter.tape" > "$rendered"
  # filter.tape writes codemark_tui_filter.gif into the __OUT__ dir (sandbox).
  ( cd "$FIXTURE_REPO" && PATH="$BIN_DIR:$PATH" vhs "$rendered" )
  mv "$SANDBOX/codemark_tui_filter.gif" "$FILTER_GIF_RAW"
  PAL="$SANDBOX/filter_palette.png"
  ffmpeg -y -loglevel error -i "$FILTER_GIF_RAW" \
    -vf "scale=1280:-1:flags=lanczos,palettegen=stats_mode=diff" "$PAL"
  ffmpeg -y -loglevel error -i "$FILTER_GIF_RAW" -i "$PAL" \
    -lavfi "scale=1280:-1:flags=lanczos[x];[x][1:v]paletteuse=dither=bayer:bayer_scale=3" \
    "$FILTER_GIF_FINAL"
else
  echo "      warning: ffmpeg not found; recording GIF at full size (large file)."
  rendered="$RENDER_DIR/filter.tape"
  sed "s#__OUT__#$IMAGES_DIR#g" "$SHOTS_DIR/filter.tape" > "$rendered"
  ( cd "$FIXTURE_REPO" && PATH="$BIN_DIR:$PATH" vhs "$rendered" )
fi

# Filter thumbnail: a single still (filtered Bookmarks pane) — gallery poster.
echo "    - filter-thumb.tape (png)"
rendered="$RENDER_DIR/filter-thumb.tape"
sed "s#__OUT__#$IMAGES_DIR#g" "$SHOTS_DIR/filter-thumb.tape" > "$rendered"
( cd "$FIXTURE_REPO" && PATH="$BIN_DIR:$PATH" vhs "$rendered" )

# Layout demo GIF: resize/cycle panes with +/- (preview, details, left pane).
# Same two-pass ffmpeg downscale as the other demo GIFs.
echo "    - layout.tape (gif)"
LAYOUT_GIF_FINAL="$IMAGES_DIR/codemark_tui_layout.gif"
if command -v ffmpeg >/dev/null; then
  LAYOUT_GIF_RAW="$SANDBOX/layout_raw.gif"
  rendered="$RENDER_DIR/layout.tape"
  sed "s#__OUT__#$SANDBOX#g" "$SHOTS_DIR/layout.tape" > "$rendered"
  # layout.tape writes codemark_tui_layout.gif into the __OUT__ dir (sandbox).
  ( cd "$FIXTURE_REPO" && PATH="$BIN_DIR:$PATH" vhs "$rendered" )
  mv "$SANDBOX/codemark_tui_layout.gif" "$LAYOUT_GIF_RAW"
  PAL="$SANDBOX/layout_palette.png"
  ffmpeg -y -loglevel error -i "$LAYOUT_GIF_RAW" \
    -vf "scale=1280:-1:flags=lanczos,palettegen=stats_mode=diff" "$PAL"
  ffmpeg -y -loglevel error -i "$LAYOUT_GIF_RAW" -i "$PAL" \
    -lavfi "scale=1280:-1:flags=lanczos[x];[x][1:v]paletteuse=dither=bayer:bayer_scale=3" \
    "$LAYOUT_GIF_FINAL"
else
  echo "      warning: ffmpeg not found; recording GIF at full size (large file)."
  rendered="$RENDER_DIR/layout.tape"
  sed "s#__OUT__#$IMAGES_DIR#g" "$SHOTS_DIR/layout.tape" > "$rendered"
  ( cd "$FIXTURE_REPO" && PATH="$BIN_DIR:$PATH" vhs "$rendered" )
fi

# Layout thumbnail: a single still (full-width preview) — gallery poster.
echo "    - layout-thumb.tape (png)"
rendered="$RENDER_DIR/layout-thumb.tape"
sed "s#__OUT__#$IMAGES_DIR#g" "$SHOTS_DIR/layout-thumb.tape" > "$rendered"
( cd "$FIXTURE_REPO" && PATH="$BIN_DIR:$PATH" vhs "$rendered" )

# Preview-find demo GIF: vim-style `/` search inside the code preview.
record_gif preview-find codemark_tui_preview_find.gif
record_png preview-find-thumb

# Single-column demo GIF: the portrait layout a narrow, tall terminal gets.
# Recorded in a narrow window, so keep it narrow (720px) instead of upscaling.
record_gif single-column codemark_tui_single_column.gif 720
record_png single-column-thumb

# The comment and move tapes write to the fixture DB (comments via the CLI and
# the TUI; collections moved or copied to another branch). Snapshot the whole .codemark
# dir (the DB plus any -wal/-shm sidecars) and restore it around each, so every
# comment tape starts from the same seed and the comments never leak into the
# tapes above if they're reordered.
COMMENTS_SEED="$SANDBOX/codemark-seed"
cp -R "$FIXTURE_REPO/.codemark" "$COMMENTS_SEED"
restore_fixture_db() {
  rm -rf "$FIXTURE_REPO/.codemark"
  cp -R "$COMMENTS_SEED" "$FIXTURE_REPO/.codemark"
}

# Comments demo GIF: an agent comments via the CLI, then reply / comment / edit
# / delete in the TUI, inline and side by side. Same two-pass ffmpeg downscale.
echo "    - comments.tape (gif)"
COMMENTS_GIF_FINAL="$IMAGES_DIR/codemark_tui_comments.gif"
restore_fixture_db
if command -v ffmpeg >/dev/null; then
  COMMENTS_GIF_RAW="$SANDBOX/comments_raw.gif"
  rendered="$RENDER_DIR/comments.tape"
  sed "s#__OUT__#$SANDBOX#g" "$SHOTS_DIR/comments.tape" > "$rendered"
  # comments.tape writes codemark_tui_comments.gif into the __OUT__ dir (sandbox).
  ( cd "$FIXTURE_REPO" && PATH="$BIN_DIR:$PATH" vhs "$rendered" )
  mv "$SANDBOX/codemark_tui_comments.gif" "$COMMENTS_GIF_RAW"
  PAL="$SANDBOX/comments_palette.png"
  ffmpeg -y -loglevel error -i "$COMMENTS_GIF_RAW" \
    -vf "scale=1280:-1:flags=lanczos,palettegen=stats_mode=diff" "$PAL"
  ffmpeg -y -loglevel error -i "$COMMENTS_GIF_RAW" -i "$PAL" \
    -lavfi "scale=1280:-1:flags=lanczos[x];[x][1:v]paletteuse=dither=bayer:bayer_scale=3" \
    "$COMMENTS_GIF_FINAL"
else
  echo "      warning: ffmpeg not found; recording GIF at full size (large file)."
  rendered="$RENDER_DIR/comments.tape"
  sed "s#__OUT__#$IMAGES_DIR#g" "$SHOTS_DIR/comments.tape" > "$rendered"
  ( cd "$FIXTURE_REPO" && PATH="$BIN_DIR:$PATH" vhs "$rendered" )
fi

# Comments thumbnail: threads beside the code (side-by-side layout) — poster.
echo "    - comments-thumb.tape (png)"
restore_fixture_db
rendered="$RENDER_DIR/comments-thumb.tape"
sed "s#__OUT__#$IMAGES_DIR#g" "$SHOTS_DIR/comments-thumb.tape" > "$rendered"
( cd "$FIXTURE_REPO" && PATH="$BIN_DIR:$PATH" vhs "$rendered" )
restore_fixture_db

# Side comments demo GIF: threads in a rail beside the code. Writes comments.
record_gif side-comments codemark_tui_side_comments.gif
restore_fixture_db
record_png side-comments-thumb
restore_fixture_db

# Move-collection demo GIF: move / copy a collection to another branch with the
# branch picker. Rewrites collections, so restore the seed around it too.
record_gif move-collection codemark_tui_move_collection.gif
restore_fixture_db
record_png move-collection-thumb
restore_fixture_db

# File-finder demo GIF: bookmark creation mode (`f`). `m` creates a bookmark,
# so restore the seed after it. The thumbnail only browses, so it needs none.
record_gif file-finder codemark_tui_file_finder.gif
restore_fixture_db
record_png file-finder-thumb

echo "==> Done. Updated:"
ls -1 "$IMAGES_DIR"/codemark_tui_*.png "$IMAGES_DIR"/codemark_tui_*.gif 2>/dev/null
