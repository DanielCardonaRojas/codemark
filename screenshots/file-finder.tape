# vhs tape: animated demo GIF — bookmark creation mode (the file finder, `f`).
#
# Produces: codemark_tui_file_finder.gif
#
# Rendered by capture.sh, which substitutes __OUT__ with the absolute output dir
# and runs from the seeded fixture clone so the TUI uses the fixture DB (see
# seed-fixture.sh), not the repo's live .codemark/codemark.db.
#
# Flow:
#   1. `f` switches the left pane to the finder: the search bar becomes a fuzzy
#      file filter over every tracked file, and the Files list replaces Content
#   2. type `engh`; the list narrows to 13 files and the matched characters light up
#   3. walk the list (each row previews in the right pane), then Enter focuses
#      the preview of crates/codemark-core/src/engine/hash.rs
#   4. `/fn normalize` puts the cursor on `normalize_for_hash`
#   5. `m` bookmarks the function around the cursor; the TUI leaves the mode and
#      opens the new bookmark on the Bookmarks tab
#
# Key map used (see crates/codemark-tui/src/browser/file_finder.rs):
#   f        enter bookmark creation mode (the search bar is focused)
#   Down/Up  move the file selection from the search bar
#   Enter    focus the selected file's preview
#   /        find in the preview; Enter keeps it and moves the cursor
#   m        bookmark the selection, or the function/type around the cursor

Output "__OUT__/codemark_tui_file_finder.gif"

Set FontFamily "SFMono Nerd Font"
Set FontSize 24
Set Width 2100
Set Height 1290
Set Padding 24
Set Theme "Catppuccin Mocha"
Set Framerate 12

# Launch off-camera so the GIF starts on the loaded TUI, not the typing.
Hide
Type "codemark-tui"
Enter
Sleep 2.5s
Show

Sleep 800ms

# --- 1. Enter bookmark creation mode ------------------------------------------
Type "f"
Sleep 1.5s

# --- 2. Fuzzy-filter the tracked files ------------------------------------------
Type@180ms "engh"
Sleep 1.5s

# --- 3. Walk the matches, then open the file's preview --------------------------
Down 1
Sleep 900ms
Up 1
Sleep 1s
Enter
Sleep 1.2s

# --- 4. Put the cursor on `normalize_for_hash` ----------------------------------
Type "/"
Sleep 400ms
Type@120ms "fn normalize"
Sleep 800ms
Enter
Sleep 1.2s

# --- 5. Bookmark the function around the cursor ---------------------------------
Type "m"
Sleep 3s
