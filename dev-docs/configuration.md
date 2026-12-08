# Configuration

Codemark reads configuration from two locations, allowing for global defaults and per-repository overrides.

## Config File Locations

| Platform | Global Config Path |
|----------|-------------------|
| All (if `$XDG_CONFIG_HOME` is set) | `$XDG_CONFIG_HOME/codemark/config.toml` |
| macOS | `~/Library/Application Support/codemark/config.toml` |
| Linux | `~/.config/codemark/config.toml` |
| Windows | `%APPDATA%\codemark\config.toml` |

### Local Override

You can also place a `.codemark/config.toml` file in your repository root. Values in the local config will override global defaults.

## Editor Configuration (`[open]`)

The `[open]` section configures the `codemark open` command, which allows you to jump directly to bookmarked code.

```toml
[open]
# Default editor command (supports placeholders)
default = "nvim +{LINE_START} {FILE}"

# Extension-specific overrides
[open.extensions]
rs = "nvim +{LINE_START} {FILE}"
swift = "xed --line {LINE_START} {FILE}"
py = "code --goto {FILE}:{LINE_START}:{LINE_END}"
ts = "code --goto {FILE}:{LINE_START}:{LINE_END}"
md = "typora {FILE}"

# Terminal editors (codemark waits for them to exit)
[open.editor_types]
terminal = ["vim", "vi", "nvim", "neovim", "emacs", "nano", "micro", "helix", "hx"]
# GUI editors (codemark spawns and returns immediately)
gui = ["xed", "code", "idea", "subl", "typora"]
```

### Placeholders

| Placeholder | Description |
|-------------|-------------|
| `{FILE}` | Absolute path to the file |
| `{LINE_START}` | Starting line number (1-indexed) |
| `{LINE_END}` | Ending line number (1-indexed) |
| `{ID}` | Bookmark ID |

## Semantic Search (`[semantic]`)

Configure how vector embeddings are generated for semantic search.

```toml
[semantic]
enabled = true
model = "all-MiniLM-L6-v2"  # or "bge-small-en-v1.5"
batch_size = 32
```

## Dashboard Layout (`[tui]`)

`layout` picks how the TUI arranges its two columns:

```toml
[tui]
layout = "auto"   # "auto" (default), "portrait" or "landscape"
```

- `landscape` puts the lists column beside the preview column.
- `portrait` stacks the lists above the preview and folds every unfocused
  section to a one-line title bar. It's meant for narrow terminal splits.
- `auto` uses portrait when the terminal is narrower than 100 columns and at
  least 24 rows tall, and landscape otherwise. Unknown values count as `auto`.

The side-by-side comments layout isn't available in portrait. Pressing `+` on
the preview skips it.

## Environment Variables

| Variable | Description |
|----------|-------------|
| `CODEMARK_DB` | Path to the database. Supports multiple paths using OS-specific separator (`:` on Unix, `;` on Windows). **Note:** Setting this forces "explicit override" mode, skipping auto-detection and `additional` databases from config. |
| `CODEMARK_FORMAT` | Default output format (json, table, line, etc.). |
| `CODEMARK_COLLECTION_FILTER` | Default collection to filter by for list, search, resolve, heal, and reindex commands. |
| `CODEMARK_LOG` | Log level (error, warn, info, debug, trace). |
| `NO_COLOR` | Disable colored output. |
| `CODMARK_MODELS_DIR` | Override the local embedding-model cache directory (note the spelling). |
