# CONTEXT: shared vocabulary

Glossary only. How things work belongs in the code or the wiki.

| Term | Meaning |
| --- | --- |
| **Guest / host** | The Windows program being emulated / macOS and WIE's own Rust code. "Guest VA" is a guest virtual address; it never equals a host pointer. |
| **Bottle** | The host folder that stands in for a Windows machine; guest `C:\` is its `drive_c`. |
| **Host stop** | The guest leaving translated code so Rust can handle an API call. The unit `stops_per_1k` counts. |
| **Unit** | A run of ARM64 words translated from one guest entry address, with its stubs and literal pool. |
| **Code cache** | Each vCPU's own memory for units, recycled one segment at a time. |
| **Translation store** | One per host process, for all its guest processes: units any vCPU may place in its cache, once their guest bytes compare equal. |
| **Surface** | `WindowSurface`: a window's pixels, accumulated by the guest's drawing. |
| **Frame** | `SurfaceFrame`: finished pixels, or a GPU IOSurface, that the host shows. |
| **Publish** | Turn a surface into a frame and hand it to the host (`PresentChannel::publish_frame`). |
| **Present** | The host putting the newest frame on screen (`wie-cli/src/gui/present_layer.rs`). |
| **Dirty region** | The part of a frame that changed since the previous publish. An optimization only: a frame always holds all its pixels. |
| **Micro-exe** | A small guest program in `micro-exes/` that tests one behaviour. |
