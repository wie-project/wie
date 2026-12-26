# Guest DLLs

`wine/` holds the Windows system DLLs that WIE loads into guests (the C and
C++ runtimes, COM, the shell and common-control libraries, 2D imaging/text,
crypto/trust, XML/scripting, input/multimedia, the shader compiler, and their
dependencies) and the console programs of the terminal (`cmd.exe`, …). They are
unmodified Wine 11.0 PE builds, committed so that what runs inside a guest is
visible in the repository rather than downloaded at build time.

## Where they come from

| | |
|---|---|
| Project | [Wine](https://www.winehq.org), version 11.0 |
| Package | WineHQ's official Debian build, `wine-stable-amd64_11.0.0.0~bookworm-1_amd64.deb` |
| Download | `https://dl.winehq.org/wine-builds/debian/pool/main/w/wine/` |
| Package SHA-256 | `e9c3d15171cd8d3bb164d742cdab7af43c0159dd8a91cd7ef237c7e5c8259675` |
| Files taken | `opt/wine-stable/lib/wine/x86_64-windows/<name>` |
| Only change | debug sections removed with `x86_64-w64-mingw32-strip --strip-debug` (GNU Binutils 2.47) |

The exact list, the download and the strip step are in `fetch_wine` in
`scripts/fetch.sh`. Each file's size and SHA-256 are pinned in
`crates/wie-winapi/src/vfs/guest_dlls.rs`, and the same bytes are attached to
the `guest-dlls-wine-11.0` GitHub release.

## Reproducing and checking them

```bash
# Re-extract from WineHQ's package into the working tree (verifies the .deb hash).
./scripts/fetch.sh wine --force
git status guest-dlls/wine          # no change means the bytes are identical

# Print the pin rows for comparison with vfs/guest_dlls.rs.
./scripts/guest-dll-pins.sh
```

A different Binutils version can strip to different bytes, which shows up as a
pin mismatch rather than going unnoticed.

## License

Wine is free software under the GNU Lesser General Public License, version 2.1
or later; the text is in `wine/COPYING.LIB`. The corresponding source is the
Wine 11.0 release, `https://dl.winehq.org/wine/source/11.0/wine-11.0.tar.xz`
(also tagged `wine-11.0` at `https://gitlab.winehq.org/wine/wine`).
