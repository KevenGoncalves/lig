# Packaging

The release workflow (`.github/workflows/release.yml`) builds every package from the release
binaries and publishes to each channel whose secret is set; a channel without one is skipped.

| Channel | Files |
| --- | --- |
| `.deb`, `.rpm` on the GitHub release | `nfpm.yaml`, `postinstall.sh` |
| Homebrew ([KevenGoncalves/homebrew-tap](https://github.com/KevenGoncalves/homebrew-tap)) | `homebrew/` |
| Fedora Copr (built from source) | `rpm/lig.spec`, `../.copr/Makefile` |
| APT repository on GitHub Pages | `apt/repo.sh` |
| AUR (`lig-bin`, not published yet) | `aur/` |
| Windows zips (and `install.ps1`) | `windows/conpty.sh`, `windows/THIRD-PARTY-NOTICES.txt` |

The Windows zips carry Microsoft's ConPTY (`conpty.dll`, `OpenConsole.exe`) beside `lig.exe`,
which uses it instead of Windows' own console host when it's there (that one drops images, #71).
`windows/conpty.sh` takes them from the `Microsoft.Windows.Console.ConPTY` NuGet package at a
pinned version, checked against NuGet's SHA-512; to update, change `VERSION` and `SHA512` there
(the hash is the package's `packageHash` in NuGet's catalog).
