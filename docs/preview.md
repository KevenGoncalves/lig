# File previews

lig can show the selected file or folder in a pane beside the completion menu. Previews are off
by default; turn them on in the file `lig config path` prints:

```toml
[preview]
enabled = true
```

Then start a new `lig shell`. Previews show local files: there are none during a `lig ssh`
session.

| Key | |
| --- | --- |
| `Alt+P` | close the pane for this file, or open it again |
| `Alt+Z` | make the pane larger: a file takes the terminal's width, a folder more rows |
| `Alt+Up`, `Alt+Down`, `Page Up`, `Page Down`, mouse wheel | scroll |

`[preview.keys]` changes them. The mouse is captured only while the pane is open
(`mouse = false` leaves it alone).

## What is shown

- **Text** goes through [`bat`](https://github.com/sharkdp/bat) (`batcat` on Debian and Ubuntu).
- **Folders** go through [`eza`](https://github.com/eza-community/eza), as a tree.
- Without these tools, or when one fails, lig shows the text with line numbers, or the folder's
  entries.
- For a **binary file** there is only its size, unless a rule below names a tool for it.

## Other tools

A rule picks the tool for a file extension:

```toml
[preview.rules.json]
backend = "command"
command = ["jq", "--color-output", ".", "{file}"]

[preview.rules."tar.gz"]
backend = "command"
command = ["tar", "tzf", "{file}"]
```

`[preview.text]` and `[preview.directory]` take the same options, for all other files and for
folders:

| Option | |
| --- | --- |
| `backend` | `"command"` runs `command` directly, `"shell"` runs `script` |
| `command` | the program and its arguments |
| `script`, `interpreter` | the script, and what runs it: `sh`, or `powershell.exe` on Windows |
| `output` | `"ansi"` keeps the colors, `"plain"` drops them |
| `max_lines` | lines to read, 1–4096 |

Arguments can use `{file}`, `{width}`, `{height}`, `{extension}` and `{max_lines}`. A script gets
the same values as `LIG_PREVIEW_FILE`, `LIG_PREVIEW_WIDTH`, `LIG_PREVIEW_HEIGHT`,
`LIG_PREVIEW_EXT` and `LIG_PREVIEW_MAX_LINES`:

```toml
[preview.rules.csv]
backend = "shell"
script = 'column -s, -t < "$LIG_PREVIEW_FILE"'
```

A tool has `timeout_ms` (2 seconds) to finish, and its output past `max_bytes` is left out. Only
text and colors reach the terminal. `lig config default` prints every option with its default.
