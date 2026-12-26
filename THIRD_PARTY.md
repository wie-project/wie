# Third-party code in the `wie` binary

## Wine

`wie` runs guests on Wine's builds of these Windows runtime DLLs: `ucrtbase`,
`msvcrt`, `vcruntime140`, `vcruntime140_1`, `msvcp140` and the `msvcr`/`msvcp`
71 to 120 families, the COM/OLE foundation (`rpcrt4`, `coml2`, `combase`,
`propsys`, `oleaut32`, `ole32`), the URL layer (`urlmon`), the theme
library (`uxtheme`), the shell (`shell32`), the common controls
(`comctl32`), the common dialogs (`comdlg32`), the certificate and
base64 layer (`crypt32`) and the debug helpers (`dbghelp`, `imagehlp`). The
command interpreter (`cmd.exe`) and the small tools beside it are Wine's too. They
are not in the binary: `wie` downloads
the ones a program needs from the project's GitHub release on first use (or
with `wie dlls fetch`), verifies each against a pinned sha256, and caches them
in `~/Library/Caches/WIE/guest-dlls`.

- Version: Wine 11.0, from the WineHQ package named in `scripts/fetch.sh`.
  Debug information is stripped; the code is unmodified.
- License: GNU Lesser General Public License, version 2.1 or later.
  <https://www.gnu.org/licenses/old-licenses/lgpl-2.1.html>
- Source: <https://dl.winehq.org/wine/source/11.0/wine-11.0.tar.xz>
- Replacing them: set `WIE_GUEST_DLLS=<dir>` to run with your own builds.
