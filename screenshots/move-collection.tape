# vhs tape: animated demo GIF — moving (and copying) a collection to another branch.
#
# Produces: codemark_tui_move_collection.gif
#
# A collection belongs to a branch. When the work moves to a feature branch,
# `m` on the Collections tab moves the collection there and `c` copies it (the
# TUI versions of `codemark tour move` / `tour copy`). Both open a branch picker:
# type to filter, Enter to pick. Codemark plans the transfer against the
# branch's committed tip and asks before writing, saying how many steps match.
#
# The fixture has two local branches to pick from, `feature/query-cache` and
# `release/0.9` (see seed-fixture.sh).
#
# Rendered by capture.sh, which substitutes __OUT__ with the absolute output dir
# and runs from the seeded fixture clone so the TUI uses the fixture DB (see
# seed-fixture.sh), not the repo's live .codemark/codemark.db. The tape moves
# and copies collections in the fixture DB; capture.sh restores it afterwards.
#
# Key map used (see docs/guide/keybindings.md, "Copying and moving collections
# between branches"):
#   ↓        select the next collection
#   m / c    move / copy the selected collection (opens the branch picker)
#   <text>   filter the branches;  Enter picks the highlighted one
#   Tab      move to Confirm (the dialog opens on Cancel);  Enter confirms

Output "__OUT__/codemark_tui_move_collection.gif"

Set FontFamily "SFMono Nerd Font"
Set FontSize 24
Set Width 2100
Set Height 1290
Set Padding 24
Set Theme "Catppuccin Mocha"
Set Framerate 12
Set TypingSpeed 80ms

# Launch off-camera so the GIF starts on the loaded TUI, not the typing.
Hide
Type "codemark-tui"
Enter
Sleep 2.5s
Show

Sleep 1.2s

# --- 1. Move semantic-search to feature/query-cache --------------------------
Down
Sleep 1s
Type "m"
Sleep 1.8s
Type "query"
Sleep 1.2s
Enter
Sleep 2.2s
Tab
Sleep 600ms
Enter
Sleep 2.5s

# --- 2. Copy bookmark-resolution to release/0.9 -------------------------------
# The copy is named <collection>-<branch>; the original stays on main.
Up
Sleep 1s
Type "c"
Sleep 1.5s
Type "rel"
Sleep 1.2s
Enter
Sleep 2.2s
Tab
Sleep 600ms
Enter
Sleep 2.5s
Up
Sleep 2.5s
