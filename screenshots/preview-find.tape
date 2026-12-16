# vhs tape: animated demo GIF — find in the preview with `/` (vim-style).
#
# Produces: codemark_tui_preview_find.gif
#
# Rendered by capture.sh, which substitutes __OUT__ with the absolute output dir
# and runs from the seeded fixture clone so the TUI uses the fixture DB (see
# seed-fixture.sh), not the repo's live .codemark/codemark.db.
#
# Flow:
#   1. open bookmark-resolution (the top collection) and step to `resolve`
#      (step 3), which calls `run_query` once per resolution tier
#   2. `/run_query` highlights every match as you type; Enter keeps the search
#   3. `n` / `N` walk the matches (the code cursor lands on each)
#   4. Esc leaves cursor mode, a second Esc clears the search
#
# Key map used (see crates/codemark-tui/src/browser):
#   Enter    open the selected collection (focuses the right pane, step 1)
#   Right    next step within an open collection
#   /        on the right pane: find in the preview (on a list: filter it)
#   n / N    next / previous match while a search is active
#   Esc      leave cursor mode, then clear the search

Output "__OUT__/codemark_tui_preview_find.gif"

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

Sleep 500ms

# --- 1. Open bookmark-resolution and step to `resolve` ----------------------
Enter
Sleep 1s
Right 1
Sleep 700ms
Right 1
Sleep 1.2s

# --- 2. Search the preview; matches light up as you type --------------------
Type "/"
Sleep 500ms
Type@120ms "run_query"
Sleep 1.2s
Enter
Sleep 900ms

# --- 3. Walk the matches -----------------------------------------------------
Type "n"
Sleep 1s
Type "n"
Sleep 1s
Type "N"
Sleep 1s

# --- 4. Clear it: Esc leaves cursor mode, Esc again drops the search --------
Escape
Sleep 500ms
Escape
Sleep 1s

Sleep 600ms
