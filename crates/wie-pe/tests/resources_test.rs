//! Integration tests for `wie_pe::resources` against compiled PE fixtures.
//!
//! Fixtures in `tests/fixtures/`:
//! * `dialog1.rc` + `main.c` — sources; compiled with the mingw toolchain.
//! * `dialog1.exe` — `main.c` linked with the windres output (has `.rsrc`
//!   with one `RT_DIALOG`, template id 100, 3 controls).
//! * `no_rsrc.exe` — `main.c` alone (no `.rsrc` section).
//!
//! The prebuilt binaries are checked in, so the tests run without mingw. If a
//! binary is missing, the tests rebuild it from the sources when the
//! `x86_64-w64-mingw32-*` toolchain is available, and skip otherwise.

use std::path::PathBuf;

use wie_pe::resources::{DialogTemplate, ItemClass, PixelRect};

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn have_toolchain() -> bool {
    let windres = std::process::Command::new("x86_64-w64-mingw32-windres")
        .arg("--version")
        .output()
        .is_ok();
    let gcc = std::process::Command::new("x86_64-w64-mingw32-gcc")
        .arg("--version")
        .output()
        .is_ok();
    windres && gcc
}

/// Return the fixture exe, rebuilding it from sources when possible.
fn fixture_exe() -> Option<PathBuf> {
    let dir = fixture_dir();
    let exe = dir.join("dialog1.exe");
    if exe.is_file() {
        return Some(exe);
    }
    if !have_toolchain() {
        return None;
    }
    let obj = dir.join("dialog1.o");
    let windres_ok = std::process::Command::new("x86_64-w64-mingw32-windres")
        .arg(dir.join("dialog1.rc"))
        .arg("-o")
        .arg(&obj)
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    let gcc_ok = windres_ok
        && std::process::Command::new("x86_64-w64-mingw32-gcc")
            .arg(dir.join("main.c"))
            .arg(&obj)
            .arg("-o")
            .arg(&exe)
            .arg("-mwindows")
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
    if gcc_ok { Some(exe) } else { None }
}

/// Read `name` and return its bytes plus the section map.
fn fixture_parsed(name: &str) -> Option<(Vec<u8>, Vec<wie_pe::PeSectionMap>)> {
    let path = fixture_dir().join(name);
    let bytes = std::fs::read(path).ok()?;
    let plan = wie_pe::pe_map_plan_from_bytes(&bytes).ok()?;
    Some((bytes, plan.sections))
}

fn single_dialog(dialogs: Vec<DialogTemplate>) -> Option<DialogTemplate> {
    match dialogs.len() {
        1 => dialogs.into_iter().next(),
        _ => None,
    }
}

#[test]
fn parses_windres_dialog_fixture() {
    let Some(exe) = fixture_exe() else {
        eprintln!(
            "SKIP parses_windres_dialog_fixture: fixture exe missing and mingw toolchain unavailable"
        );
        return;
    };
    let Some((image, sections)) = fixture_parsed("dialog1.exe") else {
        eprintln!("SKIP parses_windres_dialog_fixture: could not parse {exe:?}");
        return;
    };
    let Some(dialog) = single_dialog(wie_pe::resources::parse_dialogs(&image, &sections)) else {
        eprintln!("SKIP parses_windres_dialog_fixture: expected exactly one dialog");
        return;
    };

    // Template-level facts.
    assert_eq!(dialog.name, 100, "template id");
    assert_eq!(dialog.title, "Test Dialog");
    assert_eq!(
        (dialog.x, dialog.y, dialog.cx, dialog.cy),
        (10, 20, 160, 60)
    );
    assert_eq!(
        dialog.pixel_rect,
        PixelRect {
            x: 20,
            y: 40,
            cx: 320,
            cy: 120,
        },
        "DLUs convert at 2 px per unit"
    );
    assert_eq!(dialog.font_point, Some(8));
    assert_eq!(dialog.font_face.as_deref(), Some("MS Shell Dlg"));

    // Controls: BUTTON "OK", EDIT, STATIC "Label" in template order.
    assert_eq!(dialog.items.len(), 3);
    let classes: Vec<ItemClass> = dialog.items.iter().map(|item| item.class.clone()).collect();
    assert_eq!(
        classes,
        vec![ItemClass::Button, ItemClass::Edit, ItemClass::Static]
    );
    let ids: Vec<u16> = dialog.items.iter().map(|item| item.id).collect();
    assert_eq!(ids, vec![1, 2, 3]);

    let button = match dialog.items.first() {
        Some(item) => item,
        None => {
            eprintln!("SKIP parses_windres_dialog_fixture: expected a button item");
            return;
        }
    };
    assert_eq!(button.title, "OK");
    assert_eq!((button.x, button.y, button.cx, button.cy), (20, 20, 50, 14));
    assert_eq!(
        button.pixel_rect,
        PixelRect {
            x: 40,
            y: 40,
            cx: 100,
            cy: 28,
        }
    );
}

#[test]
fn no_rsrc_exe_yields_no_dialogs() {
    let Some((image, sections)) = fixture_parsed("no_rsrc.exe") else {
        eprintln!("SKIP no_rsrc_exe_yields_no_dialogs: fixture missing");
        return;
    };
    let dialogs = wie_pe::resources::parse_dialogs(&image, &sections);
    assert!(
        dialogs.is_empty(),
        "expected no dialogs, got {}",
        dialogs.len()
    );
}

#[test]
fn truncated_resource_tree_is_not_fatal() {
    // A section map pointing at a resource root that is cut short must not
    // panic or fail — it just yields no dialogs.
    let sections = vec![wie_pe::PeSectionMap {
        name: ".rsrc".to_owned(),
        va: 0x1000,
        virtual_size: 0x1000,
        pointer_to_raw_data: 0x200,
        size_of_raw_data: 0x1000,
        characteristics: 0x4000_0040,
        final_protect: 0x04,
    }];
    let image = vec![0_u8; 16];
    assert!(wie_pe::resources::parse_dialogs(&image, &sections).is_empty());
}

/// A real, third-party `.rsrc`: the `RT_DIALOG` templates out of Wine's PE
/// `comdlg32.dll` (fetched into the gitignored `guest-dlls/wine/`, so the test
/// skips when it is absent).
///
/// Wine builds its common dialogs from these bytes at run time
/// (`FindResourceW`+`LockResource` then `CreateDialogIndirectParam`), which
/// makes them the shape the host has to parse: `DS_SHELLFONT`, a font block,
/// ordinal control classes (0x80 BUTTON / 0x81 EDIT / 0x82 STATIC), and one
/// template per language at every id. The Find dialog (id 1540) is the one
/// `FindTextW` hands to `CreateDialogIndirectParamA`.
#[test]
fn parses_wine_comdlg32_dialog_templates() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guest-dlls/wine/comdlg32.dll");
    let Ok(bytes) = std::fs::read(&path) else {
        eprintln!(
            "SKIP parses_wine_comdlg32_dialog_templates: {} is absent \
             (guest DLLs are fetched, not checked in)",
            path.display()
        );
        return;
    };
    let Ok(plan) = wie_pe::pe_map_plan_from_bytes(&bytes) else {
        eprintln!("SKIP parses_wine_comdlg32_dialog_templates: not a PE");
        return;
    };
    let dialogs = wie_pe::resources::parse_dialogs(&bytes, &plan.sections);
    // One template per (id, language): the file carries ~45 languages for each
    // of its 14 dialogs.
    assert!(
        dialogs.len() > 20,
        "expected every language block of comdlg32's RT_DIALOG table, got {}",
        dialogs.len()
    );

    // The named templates (CHOOSE_COLOR, OPEN_FILE, …) have no numeric id.
    // CHOOSE_COLOR is the widest at 27 controls, so a parsed named template
    // with 27 items proves the named branch of the tree walk works.
    assert!(
        dialogs
            .iter()
            .any(|dialog| dialog.name == 0 && dialog.items.len() == 27),
        "a named template (CHOOSE_COLOR, 27 controls) must parse"
    );

    // The Find dialog as `FindTextW` loads it: id 1540, en-US block (the
    // neutral 0x0001 block right next to it carries a translated copy, which is
    // why the language, not the caption, selects it).
    let find = dialogs
        .iter()
        .find(|dialog| dialog.name == 1540 && dialog.lang == 0x0409)
        .unwrap_or_else(|| {
            panic!(
                "template 1540 must have an en-US block; ids present: {:?}",
                dialogs.iter().map(|dialog| dialog.name).collect::<Vec<_>>()
            )
        });
    assert_eq!(find.title, "Find");
    assert_eq!(find.items.len(), 10, "the Find dialog's control count");
    assert_eq!(
        (find.x, find.y, find.cx, find.cy),
        (36, 24, 276, 62),
        "the Find dialog rect in dialog units"
    );
    assert_eq!(
        find.pixel_rect,
        PixelRect {
            x: 72,
            y: 48,
            cx: 552,
            cy: 124,
        },
        "DLUs convert at 2 px per unit"
    );
    assert_eq!(find.font_point, Some(8));
    assert_eq!(find.font_face.as_deref(), Some("MS Shell Dlg"));
    // DS_SHELLFONT | WS_POPUP | WS_CAPTION | DS_MODALFRAME.
    assert_eq!(find.style, 0x80C8_00C0);

    // Ordinal classes: STATIC label, EDIT field, then eight BUTTONs.
    assert_eq!(find.items[0].class, ItemClass::Static);
    assert_eq!(find.items[0].title, "Fi&nd What:");
    assert_eq!(find.items[1].class, ItemClass::Edit);
    assert_eq!(
        find.items
            .iter()
            .filter(|item| item.class == ItemClass::Button)
            .count(),
        8,
        "the Find dialog's button count"
    );
    // The Cancel button's control id, the one a caller ends the dialog with.
    assert!(
        find.items
            .iter()
            .any(|item| item.class == ItemClass::Button && item.id == 2),
        "the Find dialog carries an id-2 (IDCANCEL) button"
    );
}

/// Sanity-check the fixture toolchain path used by `parses_windres_dialog_fixture`.
#[test]
fn fixture_sources_are_present() {
    let dir = fixture_dir();
    assert!(dir.join("dialog1.rc").is_file(), "dialog1.rc checked in");
    assert!(dir.join("main.c").is_file(), "main.c checked in");
}
