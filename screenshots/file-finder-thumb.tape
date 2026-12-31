# vhs tape: static thumbnail — bookmark creation mode (the file finder).
#
# Produces: codemark_tui_file_finder_thumb.png
#
# A single still used as the poster/thumbnail for the file-finder demo in the
# demo gallery (dev-docs/guides/demo-gallery.md). Rendered by capture.sh, which
# substitutes __OUT__ with the absolute output dir and runs from the seeded
# fixture clone so the TUI uses the fixture DB (see seed-fixture.sh).
#
# Flow: `f` enters the finder, type `engh` (matched characters highlighted on every row,
# hash.rs previewed on the right), capture.

Set FontFamily "SFMono Nerd Font"
Set FontSize 24
Set Width 2100
Set Height 1290
Set Padding 24
Set Theme "Catppuccin Mocha"

Hide
Type "codemark-tui"
Enter
Sleep 2.5s
Show

Type "f"
Sleep 800ms
Type "engh"
Sleep 1.5s

Screenshot "__OUT__/codemark_tui_file_finder_thumb.png"
