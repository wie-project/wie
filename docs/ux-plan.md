# UX plan: make Windows apps behave like Mac apps

26 December 2026, on `857a710b` plus uncommitted work. macOS 26.5, Retina display, dark mode, French system.

## Status

27 December 2026: all six steps are implemented on `feat/mac-ux`. The findings below describe the state before that work.

| Step | Seen in a real run | Covered by unit tests only, or not checked |
|---|---|---|
| 1. Losing work | Notepad asks before it quits; Force Quit; message box buttons | Links and folders that open on the Mac; a real drag of files from Finder |
| 2. Menus | Qt menu in the macOS bar; Notepad's right-click menu pastes; app and Window menus | |
| 3. Title bars | VSCodium, Audacity and Notepad windows; the title follows Save As | Dragging and resizing by hand along the top edge |
| 4. Clipboard and typing | Text, HTML, pictures and files both ways through a private pasteboard; composition with a test program | A real Japanese input method, the accent menu, the emoji panel |
| 5. Dark mode and Retina | Dark start-up; Notepad, Qt and VSCodium at 192 DPI | Switching light and dark while an app runs |
| 6. System integration | Tray icon, its tooltip, click and menu; an application per installed program | Several displays (one was at hand), Dock bar and bounce, the pointer on screen, a notification from start to end |

Frame times at 96 and 192 DPI: DOOM Retro 16.7 ms and 16.7 ms (median), VSCodium scrolling 19.4 ms and 20.2 ms.

Known limits:

- Programs are told 96 DPI unless `WIE_DPI=192` is set, so text is still soft by default on a Retina display.
- Notifications go through `osascript`, so macOS shows them as coming from Script Editor.
- Programs installed before this change get their application when they are installed again with `--force`.
- The applications in `~/Applications` start the `wie` that made them. If it moves, they say so and ask for a new install.
- Icons from `.ico` files (`LR_LOADFROMFILE`) are not loaded, and `DrawIcon` still draws nothing.

## Verdict

**Menus.** WIE already moves a real Win32 menu to the macOS menu bar. Menus that stay in the window belong to toolkits that draw their own, and these fall into two groups:

- **Qt Widgets apps can be fixed with one environment variable.** Tested: the whole menu of an unmodified Qt app moved to the macOS bar, and a click there reached the app.
- **Electron, Avalonia and custom Qt Quick menus cannot be moved by an option.** Windows never sees a menu. For VSCodium, ILSpy and Audacity it stays in the window.

**Title bars.** Keep the **standard** macOS title bar for windows that let the system draw it. Use the **hidden** style for windows that draw their own. Do not use "unified" or "compact". See [Title bars](#title-bars).

**Do first:** four faults matter more than appearance. Cmd+Q loses unsaved work, a web link stops the whole app, right-click menus never open, and copy and paste do not cross between Windows and Mac apps.

## What was tested

Apps ran in a copy of the bottle. Their windows were captured and the macOS menu bar was read through System Events.

| App | Toolkit | Menu | Title bar |
|---|---|---|---|
| Notepad | Win32 | macOS bar | macOS |
| Small Qt Widgets app | Qt 6 | in the window; **macOS bar with the option** | macOS |
| ILSpy | Avalonia | in the window | macOS, dark above a light app |
| VSCodium | Electron | in the window | its own, no traffic lights |
| VSCodium, `window.titleBarStyle: native` | Electron | in the window, as a white strip | macOS |
| Audacity 4 | Qt Quick | in the window, also with the option | its own, no traffic lights |
| PPSSPP | Win32 | not visible | black window, then a crash: a separate fault, not diagnosed |

Two small test programs also called the shell, menu, clipboard and display functions directly.

## Findings

"Tested" means seen in a run. "Code" means read in the source only.

### Loses work or stops the app

| Finding | Evidence | Where |
|---|---|---|
| Cmd+Q ends the app at once, with no question about unsaved text | Tested, Notepad | `gui/app.rs`, `MenuEvent` |
| `ShellExecute("https://…")` stops the app: `PathIsURLW` is unsupported | Tested | `kernelbase` exports |
| `ShellExecute` on a folder fails with error 2 | Tested | same path |
| Files dropped on a window: the app is told, then finds 0 files | Tested with the handle WIE passes | `user32/dragdrop.rs`, `FAKE_HDROP` |
| Abort/Retry/Ignore, Retry/Cancel and Cancel/Try/Continue show a single OK and return `IDOK`, which the app never offered | Code | `gui/app/native_dialog.rs` |

### Menus

| Finding | Evidence | Where |
|---|---|---|
| Right-click menus never open: `TrackPopupMenu` returns 0 | Tested | `user32/menu.rs` |
| The app menu is named "wie" and holds only Quit | Tested | `gui/menu_bar.rs` |
| Checked items show the Windows `&`: "&Grid" | Tested; `muda` strips it from plain items only | `LeafItem::new` |
| A menu command goes to the app's first window, not the one whose menu is shown | Code | `gui/app.rs`, `primary_hwnd` |
| Apps are not told a menu is opening (`WM_INITMENUPOPUP`), so greyed and checked items can be out of date | Code | no sender found |
| A class menu given by name is not loaded | Code | `resolve_class_menu` |
| With its native menu, the Qt window is laid out too short and shows the status bar twice | Tested | probably the client size after `SetMenu` |

### Text, clipboard and windows

| Finding | Evidence | Where |
|---|---|---|
| The clipboard is private to WIE | Tested | `clipboard.rs` |
| Accents by dead key, press-and-hold and Chinese, Japanese or Korean input do not work | Code: input methods are never enabled | `gui/app/input_events.rs`, `imm32.rs` |
| Window titles never change after creation: still "Sans-titre" after Save As | Tested, Notepad | no `set_title` call |
| The wheel scrolls the focused window, not the one under the pointer | Code | `gui/app/input_events.rs` |

### Look

| Finding | Evidence | Where |
|---|---|---|
| Text is blocky on Retina: apps are told 96 DPI and enlarged with a nearest filter | Tested | `present_layer.rs`, `user32/stubs.rs` |
| Light apps get a dark title bar, and apps cannot learn that the Mac is dark | Tested: `AppsUseLightTheme` is missing | `registry.rs`, `sys_color` |
| Windows that draw their own title bar are square, with no system frame | Tested | `gui/app.rs`, `set_decorations(false)` |

### System integration

| Finding | Evidence |
|---|---|
| No tray icons or notifications: `Shell_NotifyIcon` returns 0 | Tested |
| No Dock progress or bounce, no `MessageBeep`; custom cursors become an arrow | Code |
| One display only, measured once at launch | Code |
| Nothing for VoiceOver | Code |

## Title bars

The question was whether windows should use the default style or another one: unified, compact or hidden. The styles were compared in a small AppKit program with real captures as content.

| Style | Bar height | Result |
|---|---|---|
| Standard | 32 pt | Correct for normal windows |
| Unified | 66 pt | Twice the height, and empty |
| Unified compact | 40 pt | Taller, and empty |
| Hidden, traffic lights shown | 0 pt | **They cover the app's icon and File menu** |
| Hidden, traffic lights removed | 0 pt | Rounded corners and system shadow; content untouched |
| Borderless (today) | 0 pt | Square corners |
| Standard above an app's own bar | 32 pt | Two title bars |

Unified and compact exist to hold an [`NSToolbar`](https://developer.apple.com/documentation/appkit/nswindow/toolbarstyle-swift.enum). A Windows app draws its toolbar inside its own window, so WIE has nothing to put there. The space would be lost, and the app would not know that its window is taller.

**Decision:** the guest's window decides. There is no user setting.

| Guest window | macOS style |
|---|---|
| Has a caption drawn by the system | Standard. Light or dark follows the app, not the Mac. Uses the app's caption colour if it sets one |
| Draws its own caption (`GUEST_FRAME`, already detected) | Hidden: full-size content, transparent bar, no title, no traffic lights. The app's own buttons stay |
| Popup, menu, tooltip, splash, full-screen game | Borderless, as today |

**The cost:** VSCodium and Audacity keep Windows buttons on the right. Showing traffic lights would need free space at the top left, and a Windows app has no way to reserve it. A user who prefers them in VSCodium can set `window.titleBarStyle` to `native`, which works today.

## Steps

Effort: S is up to a day, M a few days, L a week or more.

### 1. Stop losing work (S to M)

1. **Cmd+Q asks first.** Send `WM_CLOSE` to each top-level window. If the app shows a question, wait for the user. If it does not answer within about 3 s, offer Force Quit. The current instant stop was chosen because a stuck app might never answer, so it must stay as the fallback.
2. **Links and folders open on the Mac.** Implement `PathIsURLW`, then hand `http`, `https` and folders to `/usr/bin/open`, as `mapi32` does for mail. Allow only these: a guest must not start Mac programs or other URL schemes.
3. **Dropped files arrive.** Build a real `DROPFILES` block in guest memory, with all files in one message.
4. **Message boxes** show the buttons the app asked for and respect the default button.

*Done when:* Notepad with unsaved text asks before quitting; a guest that never answers can still be quit; test programs cover the link, the drop and each button set.

### 2. Menus (M)

1. **Repair the mirror:** strip `&` from checked items; send commands to the window whose menu is shown; load class menus by name; send `WM_INITMENUPOPUP` before a menu opens, with a short time limit so a busy app cannot freeze the menu bar; fix the size after `SetMenu`.
2. **Right-click menus.** Show the guest menu as a native macOS menu; `muda` has `show_context_menu_for_nsview`. Return the chosen id for `TPM_RETURNCMD`, else post `WM_COMMAND`. The handler must release the shared state lock while the menu is open.
3. **Qt Widgets in the macOS bar.** Set `QT_QPA_PLATFORM=windows:menus=native` in the guest's default environment, next to the existing SDL entry in `memory.rs`. Let `WIE_GUEST_ENV` override it. [Qt documents the limits](https://doc.qt.io/qt-6/qguiapplication.html#platform-specific-arguments): no widgets inside menus, no custom fonts, no hover signals.
4. **A normal app menu:** the app's name, Hide, Hide Others, Quit, and a Window menu with Minimise and Zoom. Setting `CFBundleName` in memory before AppKit starts changes the menu name without a bundle. This was tested; the Dock and app switcher keep the binary's name.

Do 2.1 before 2.3, or Qt windows get the double status bar.

*Done when:* the Qt test app shows its menu only in the macOS bar with a correct layout; Notepad's right-click menu pastes; a command in a second window acts on that window.

### 3. Title bars (S)

1. Apply the hidden style to `GUEST_FRAME` windows instead of `set_decorations(false)`. The flag can change after creation and `winit` offers these options only at creation, so change the `NSWindow` directly.
2. Update the title when the guest changes it.
3. Use a light title bar unless the app asks for a dark one through [`DwmSetWindowAttribute`](https://learn.microsoft.com/en-us/windows/win32/api/dwmapi/ne-dwmapi-dwmwindowattribute).
4. After step 2.4, drop the "AppName — " prefix when the app has its own title. The menu bar then carries the name.

*Done when:* VSCodium and Audacity have rounded corners and still drag, resize and accept clicks along their top edge; Notepad's title follows Save As.

*Risk:* in the test program, scripted clicks 10 pt below the top edge reached the content. Real dragging through `winit` was not tested.

### 4. Clipboard and typing (M to L)

1. **Clipboard text both ways,** then images and files. Read the Mac clipboard only when the guest asks for it.
2. **Accents and input methods:** enable them in `winit` and send committed text as `WM_CHAR`. Then place the candidate window at the guest's caret. Text shown while composing (`WM_IME_*`) comes last. Shortcuts and games must keep raw keys.
3. **Send the wheel to the window under the pointer.**

*Done when:* text copies between Notepad and TextEdit in both directions; "é" can be typed by dead key and by press-and-hold; a Japanese word can be entered.

### 5. Dark mode and Retina (M, then L)

1. **Dark mode:** set `AppsUseLightTheme` from macOS and announce changes with `WM_SETTINGCHANGE`. Keep `sys_color` light: classic Win32 apps are light on Windows too.
2. **Retina:** use a smoother filter first for apps that are not DPI-aware, but keep nearest for pixel-exact scales and games. Then report 192 DPI to apps that declare DPI awareness.

Real DPI is the largest visual gain and the riskiest change: it affects every size, mouse position and capture, and draws four times the pixels. Put it behind a knob until Notepad, VSCodium, a Qt app and a game are correct.

*Done when:* VSCodium's text is as sharp as a Mac app's, and frame times are measured before and after.

### 6. System integration (S to M each, on demand)

In this order: tray icons and notifications, Dock progress and bounce, custom cursors, several displays, an `.app` per installed program for its own Dock name and icon. Start each when an app needs it.

## Order

1, then 2 and 3, then 4, then 5, then 6. Steps 2.2 and 4.1 are the most useful to everyday work. If only one day is available, do 1.1, 1.2 and 3.1.

## Not worth doing

- **Moving Electron menus to the macOS bar.** VS Code builds its menu as web content, and Electron's own Windows menu bar is drawn by Chromium. It would take a patched app or code injected into it, and would break on updates.
- **Reading menus through UI Automation.** A general answer in theory, but it needs a large interface, and toolkits often create submenu items only once opened. Reconsider if a WinForms or WPF app matters and a test shows its closed menus can be read.
- **Reading menus from the picture.** Not reliable.
- **An invented Edit menu** for apps that have none. WIE cannot know which commands apply, and Cmd+C already arrives as Ctrl+C.
- **A title bar setting per app.** The guest's window already says which style fits.
- **Replacing an app's Windows buttons with traffic lights.** It would need the position of each app's buttons.

## Not covered

WinForms, WPF, Java and GTK apps were not run. Real keyboard, trackpad and drag input were not used, so findings marked "Code" on typing and the wheel need a check by hand. VoiceOver, several displays and full screen were not tested. The effort figures are estimates.
