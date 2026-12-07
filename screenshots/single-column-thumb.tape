# vhs tape: static thumbnail — the single-column (portrait) layout.
#
# Produces: codemark_tui_single_column_thumb.png
#
# The poster for the single-column demo in the demo gallery
# (dev-docs/guides/demo-gallery.md). Rendered by capture.sh from the seeded
# fixture clone (see seed-fixture.sh). A narrow, tall window, so the default
# `[tui].layout = "auto"` stacks the lists above the preview; the shot is a
# collection step with the code preview focused.

Set FontFamily "SFMono Nerd Font"
Set FontSize 24
Set Padding 24
Set Theme "Catppuccin Mocha"
Set Width 1100
Set Height 1500

Hide
Type "codemark-tui"
Enter
Sleep 2.5s
Enter
Sleep 1.5s
Right
Sleep 1.2s
Show
Sleep 800ms

Screenshot "__OUT__/codemark_tui_single_column_thumb.png"
