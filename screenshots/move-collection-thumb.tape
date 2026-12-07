# vhs tape: static thumbnail — the branch picker for moving a collection.
#
# Produces: codemark_tui_move_collection_thumb.png
#
# The poster for the move-collection demo in the demo gallery
# (dev-docs/guides/demo-gallery.md). Rendered by capture.sh from the seeded
# fixture clone (see seed-fixture.sh), which adds the local branches the picker
# lists. Nothing is moved: the shot is the open picker.

Set FontFamily "SFMono Nerd Font"
Set FontSize 24
Set Padding 24
Set Theme "Catppuccin Mocha"
Set Width 2100
Set Height 1290

Hide
Type "codemark-tui"
Enter
Sleep 2.5s
Down
Sleep 500ms
Type "m"
Sleep 1.5s
Show
Sleep 800ms

Screenshot "__OUT__/codemark_tui_move_collection_thumb.png"
