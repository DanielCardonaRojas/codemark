# vhs tape: animated demo GIF — comment threads in a rail beside the code.
#
# Produces: codemark_tui_side_comments.gif
#
# The side-by-side comments layout keeps the code in one piece and lines each
# thread up with the lines it points at, in a rail to the right. This clip opens
# a step that already has a conversation on it (an agent's comment and a reply,
# plus two more threads), walks the threads with n/N, replies to one and starts
# a new one from the rail, then goes back to the inline layout to compare.
#
# Rendered by capture.sh, which substitutes __OUT__ with the absolute output dir
# and runs from the seeded fixture clone so the TUI uses the fixture DB (see
# seed-fixture.sh), not the repo's live .codemark/codemark.db. The tape writes
# comments into the fixture DB; capture.sh restores the DB afterwards.
#
# Key map used (see crates/codemark-tui/src/browser/comment_draft.rs):
#   →        next step              n / N    next / previous comment
#   r        reply to the comment   c        comment on the line under the cursor
#   Ctrl+S   save the draft         + / -    cycle the preview layout
#            (full width -> side by side -> preview only -> split)

Output "__OUT__/codemark_tui_side_comments.gif"

Set FontFamily "SFMono Nerd Font"
Set FontSize 24
Set Width 2100
Set Height 1290
Set Padding 24
Set Theme "Catppuccin Mocha"
Set Framerate 12
Set TypingSpeed 35ms

# Off-camera: a stable reviewer name for the TUI-authored comments (the TUI
# signs comments with git's user.name), then seed three threads on run_query
# from the CLI: an agent's comment with a reply, and two more.
Hide
Type "git config user.name Ana; BM=$(codemark list --file crates/codemark-core/src/query/matcher.rs --format line --line-format '{ID}')"
Enter
Type `C=$(codemark comment add $BM --range 24-25 --created-by claude --body "This compiles the query on every call. Cache compiled queries per language?" | sed -n 's/^ *"id": "\(.*\)",$/\1/p')`
Enter
Type `codemark comment reply $C --created-by Ana --body "Agreed: a per-language cache keyed by the query string." >/dev/null`
Enter
Type `codemark comment add $BM --range 31 --created-by Ana --body "Reuse one QueryCursor across calls? Resetting it is cheap." >/dev/null`
Enter
Type `codemark comment add $BM --range 52 --created-by claude --body "unwrap_or(\"\") hides invalid UTF-8. Return an error instead?" >/dev/null`
Enter
Type "clear; codemark-tui --collection bookmark-resolution --layout preview"
Enter
Sleep 2.5s
Right
Sleep 1.5s
Show

Sleep 1.2s

# --- 1. Move the threads into the rail beside the code -----------------------
Type "+"
Sleep 2.2s

# --- 2. Walk the threads: each one is lined up with its code -----------------
Type "n"
Sleep 1.4s
Type "n"
Sleep 1.4s
Type "n"
Sleep 1.4s
Type "N"
Sleep 1.4s

# --- 3. Reply from the rail ----------------------------------------------------
Type "r"
Sleep 700ms
Type "Same struct could hold the cursor too."
Sleep 600ms
Ctrl+S
Sleep 1.8s

# --- 4. Start a new thread on the results vector --------------------------------
Down 2
Sleep 700ms
Type "c"
Sleep 600ms
Type "Pre-size this with the match count?"
Sleep 600ms
Ctrl+S
Sleep 2s

# --- 5. Back to the inline layout to compare -----------------------------------
Type "-"
Sleep 2.2s
