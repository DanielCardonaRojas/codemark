# vhs tape: static thumbnail — find in the preview.
#
# Produces: codemark_tui_preview_find_thumb.png
#
# A single still used as the poster/thumbnail for the preview-find demo in the
# demo gallery (dev-docs/guides/demo-gallery.md). Rendered by capture.sh, which
# substitutes __OUT__ with the absolute output dir and runs from the seeded
# fixture clone so the TUI uses the fixture DB (see seed-fixture.sh).
#
# Flow: open bookmark-resolution, step to `resolve` (step 3), search the preview
# for `run_query` (/ ... Enter), jump to the next match (n), capture.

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

Enter
Sleep 800ms
Right 2
Sleep 1s
Type "/"
Sleep 300ms
Type "run_query"
Enter
Sleep 600ms
Type "n"
Sleep 1s

Screenshot "__OUT__/codemark_tui_preview_find_thumb.png"
