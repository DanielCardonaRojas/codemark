# vhs tape: animated demo GIF — the single-column (portrait) layout.
#
# Produces: codemark_tui_single_column.gif
#
# On a narrow, tall terminal (a vertical split beside your editor or agent) the
# dashboard stacks its two columns: the lists on top, the preview below. With
# the default `[tui].layout = "auto"` this happens whenever the terminal is
# narrower than 100 columns and at least 24 rows tall; `layout = "portrait"`
# forces it. Unfocused sections fold to a one-line title bar, so the focused one
# gets the room.
#
# The window below is ~70 columns wide, so `auto` picks portrait on its own.
#
# Rendered by capture.sh, which substitutes __OUT__ with the absolute output dir
# and runs from the seeded fixture clone so the TUI uses the fixture DB (see
# seed-fixture.sh), not the repo's live .codemark/codemark.db.
#
# Key map used (see docs/guide/keybindings.md):
#   ↑ / ↓    move in the collections list (the overview below follows)
#   Enter    open the collection's steps
#   →        next step
#   5 / 3    focus the details pane / the collections list
#   ]        next tab (Collections -> Bookmarks)

Output "__OUT__/codemark_tui_single_column.gif"

Set FontFamily "SFMono Nerd Font"
Set FontSize 24
Set Width 1100
Set Height 1500
Set Padding 24
Set Theme "Catppuccin Mocha"
Set Framerate 12

# Launch off-camera so the GIF starts on the loaded TUI, not the typing.
Hide
Type "codemark-tui"
Enter
Sleep 2.5s
Show

Sleep 1.2s

# --- 1. Browse collections: the overview below follows the selection ---------
Down
Sleep 1s
Down
Sleep 1s
Up 2
Sleep 1.2s

# --- 2. Open the top collection and step through it --------------------------
Enter
Sleep 1.8s
Right
Sleep 1.5s
Right
Sleep 1.5s

# --- 3. Focus the details pane: it takes the room the code gave up -----------
Type "5"
Sleep 1.8s

# --- 4. Back to the lists, then over to the Bookmarks tab ---------------------
Type "3"
Sleep 1.2s
Type "]"
Sleep 1.2s
Down 2
Sleep 1.5s
