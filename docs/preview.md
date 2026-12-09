# File previews in Lig

Run `lig config default` and use its output as the starting configuration at
the path printed by `lig config path`. If you already have a configuration,
copy in the provider tables you want to use. Then set the existing
`[preview]` table to enabled:

```toml
[preview]
enabled = true
```

Preview content is produced by external tools configured for each file category.
For example, the generated providers use `bat` for highlighted text and `eza`
for directory listings when those tools are available.
Alt+P toggles the pane and Alt+Z changes its size. Alt+Up, Alt+Down, Page Up,
Page Down and the mouse wheel scroll the preview. Mouse reporting is only
active while the pane is visible. Preview is disabled by default.

`lig config default` prints providers for text, images, directories, media,
archives and Git diffs. The output keeps `preview.enabled = false`;
set it to `true` to display previews. Copy the generated provider sections to
your configuration and install their tools on the shell's `PATH`. If a provider
is missing or fails, Lig reports that the preview is unavailable, except for
Git diffs, which fall back to unformatted Git output.
`lig config` selects shell providers for the operating system where it runs:
POSIX `sh` on Linux and macOS, and PowerShell (`powershell.exe`) on Windows.
The generated image provider uses Chafa, so install `chafa` and use this
generated configuration (or copy its `[preview.image]` section) to display
images. A commented example alone does not enable Chafa.
The generated provider lets Chafa choose the output format automatically.
Lig supports Kitty and iTerm2 graphics and falls back to Unicode symbols for
unsupported formats and inside tmux or screen.
Graphics support also requires `output = "graphics"` in the image provider.
Existing configurations that use `output = "ansi"` continue to show symbols.
Pixel graphics have a separate output limit, `preview.graphics_max_bytes`
(4 MiB by default); `preview.max_bytes` continues to limit text and symbol
output. If graphics exceed their limit, the generated provider retries with
symbols.

The generated archive provider uses only `7zz` or `7z`. It displays the
standard archive information and file table, starting at `Path =`, without
extracting contents to disk. For compressed TAR archives, 7-Zip lists the
intermediate TAR file rather than its contents.
To use it with an existing config, replace its `[preview.archive]` table with
the one from `lig config default`.

To use the generated providers with an existing config, copy the six
`[preview.<category>]` sections from `lig config default` into it, replacing any
matching tables. Keep your other settings, and set `[preview] enabled = true`
when ready to show the pane. Providers are selected from the file extension;
files without a recognized extension use the text provider unless a rule matches.
Legacy `backend = "native"`, `fallback`, `line_numbers` and
`syntax_highlighting` settings are accepted for compatibility, but do not
enable internal preview rendering or modify external tool output.

The generated `[preview.git]` provider runs Git to preview the selected path.
It covers `git add`, `git diff` and `git restore`, including
`git diff --cached` and `git restore --staged`. Commands with other options
or an explicit revision such as `git diff HEAD` use the normal file provider.
Without a configured Git provider, Git commands also use the normal file provider.

Git scripts receive `LIG_PREVIEW_FILE` and `LIG_PREVIEW_GIT_MODE`. The mode is
`add` for `git add`, `staged` for an index comparison, and `worktree` for
an ordinary diff or restore. Command providers can use `{file}` and
`{git_mode}`. If you have an older `[preview.git]` table, replace it with the
one from `lig config default`.

In the same table, the generated `formatter` value is
`["delta", "--paging=never", "--width={width}"]`. The formatter reads the diff
from standard input. Delta reads its Git configuration and runs without an
interactive pager. Omit `formatter` to show Git's output directly. Lig also
shows the original diff if the configured formatter fails, produces no output,
or is unavailable.
Alt+Z expands the pane. A Git diff preview reloads when the selection or layout
changes.

### Configure a command

```toml
[preview.rules.md]
backend = "command"
command = ["bat", "--paging=never", "--color=always", "--", "{file}"]
output = "ansi"
```

Commands receive literal argument values for `{file}`, `{width}`, `{height}`,
`{extension}` and `{max_lines}`. Use `output = "plain"` to remove color.

## Archive preview with PowerShell

This provider works with Windows PowerShell and PowerShell 7. It is included in
the Windows defaults; use it on another system by replacing its
`[preview.archive]` table and enabling `[preview]`.

```toml
[preview.archive]
backend = "shell"
interpreter = "powershell.exe"
script = '''
$tool = Get-Command 7zz, 7z -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
if (-not $tool) { exit 1 }
$lines = @(& $tool.Source l -bd -p- -- $env:LIG_PREVIEW_FILE); if ($LASTEXITCODE -ne 0) { exit 1 }
$show = $false; foreach ($line in $lines) { if ($line -like 'Path = *') { $show = $true; $line = 'Path = ' + [IO.Path]::GetFileName($line.Substring(7)) }; if ($show) { $line } }
'''
max_lines = 300
output = "plain"
```

7-Zip may omit the compression method for some formats. It shows the
intermediate `.tar` inside compressed TAR archives.
