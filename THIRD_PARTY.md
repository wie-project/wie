# Third-party code in the `wie` binary

## Wine

`wie` embeds Wine's builds of these Windows runtime DLLs: `ucrtbase`, `msvcrt`,
`vcruntime140`, `vcruntime140_1`, `msvcp140` and the `msvcr`/`msvcp` 71 to 120
families.

- Version: Wine 11.0, from the WineHQ package named in `scripts/fetch.sh`.
  Debug information is stripped; the code is unmodified.
- License: GNU Lesser General Public License, version 2.1 or later.
  <https://www.gnu.org/licenses/old-licenses/lgpl-2.1.html>
- Source: <https://dl.winehq.org/wine/source/11.0/wine-11.0.tar.xz>
- Replacing them: set `WIE_GUEST_DLLS=<dir>` to run with your own builds.
