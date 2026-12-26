//! `mapi32` handler tests: the session table, `MapiMessage`/`MapiMessageW`
//! parsing, the `mailto:` encoding they feed, and the return codes of every
//! other export.
//!
//! Everything runs through the real dispatcher with a `test_support` engine, so a
//! wrong argument index or a wrong return code fails here rather than in a guest.
//! No mail client is ever launched: [`super::mail_delivery`] captures under
//! `cfg!(test)`.

use super::*;
use crate::WinApiState;
use crate::guest_string::utf16_units_to_le;
use crate::test_support::{test_engine, test_environment, test_state};
use wie_cpu::{CpuEngine, IcedCpu};

/// Guest scratch addresses inside the `test_support` page range.
const MESSAGE_VA: u64 = 0x1_0000;
const RECIPS_VA: u64 = 0x2_0000;
const FILES_VA: u64 = 0x3_0000;
const STRINGS_VA: u64 = 0x4_0000;
const OUT_VA: u64 = 0x8_0000;

/// Write bytes into the mapped guest pages.
fn write_guest(engine: &mut IcedCpu, at: u64, bytes: &[u8]) {
    engine.mem_write(at, bytes).expect("guest write");
}

/// Write a NUL-terminated ANSI string and return its guest address.
fn ansi_at(engine: &mut IcedCpu, at: u64, text: &str) -> u64 {
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    write_guest(engine, at, &bytes);
    at
}

/// Write a NUL-terminated UTF-16 string and return its guest address.
fn wide_at(engine: &mut IcedCpu, at: u64, text: &str) -> u64 {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    units.push(0);
    write_guest(engine, at, &utf16_units_to_le(&units));
    at
}

/// Set the four register arguments, then the stack arguments from index 4.
///
/// The stack slots are written after reading `rsp` rather than against a constant:
/// `test_support` leaves it at its handler-entry value, and every handler restores
/// it, but reading it is what keeps this honest if that ever changes.
fn set_args(engine: &mut IcedCpu, regs: [u64; 4], stack: &[u64]) {
    engine.write_rcx(regs[0]).expect("rcx");
    engine.write_rdx(regs[1]).expect("rdx");
    engine.write_r8(regs[2]).expect("r8");
    engine.write_r9(regs[3]).expect("r9");
    let rsp = engine.read_rsp().expect("rsp");
    for (index, value) in stack.iter().enumerate() {
        let at = rsp + 0x28 + 8 * u64::try_from(index).expect("stack index fits");
        engine
            .mem_write(at, &value.to_le_bytes())
            .expect("stack argument write");
    }
}

/// Dispatch one export and return its raw return value.
fn call(engine: &mut IcedCpu, state: &mut WinApiState, name: &str) -> u64 {
    let mut ctx = HandlerContext::new(engine, test_environment(), state);
    dispatch_mapi32(&mut ctx, name)
        .expect("handler ran without an internal error")
        .expect("export is in the table")
        .return_value
}

/// Read one guest struct or scalar back.
fn read_back<T: KnownLayout + Immutable + FromBytes + Copy>(engine: &mut IcedCpu, at: u64) -> T {
    read_typed_copy::<T>(engine, at).expect("read guest struct")
}

/// A `MapiMessage` with every field the handlers read left empty, for tests that
/// then set the two or three fields they care about.
fn empty_message() -> MapiMessage {
    MapiMessage {
        ul_reserved: 0,
        _pad: [0; 4],
        lpsz_subject: 0,
        lpsz_note_text: 0,
        lpsz_message_type: 0,
        lpsz_date_received: 0,
        lpsz_conversation_id: 0,
        fl_flags: 0,
        _pad2: [0; 4],
        lp_originator: 0,
        n_recip_count: 0,
        _pad3: [0; 4],
        lp_recips: 0,
        n_file_count: 0,
        _pad4: [0; 4],
        lp_files: 0,
    }
}

#[test]
fn logon_hands_out_a_session_that_logoff_retires() {
    let mut engine = test_engine();
    let mut state = test_state();

    // Log on twice: the handles must differ and both must be live.
    set_args(&mut engine, [0, 0, 0, 0], &[0, OUT_VA]);
    assert_eq!(call(&mut engine, &mut state, "MAPILogon"), 0);
    let first = read_back::<u64>(&mut engine, OUT_VA);
    set_args(&mut engine, [0, 0, 0, 0], &[0, OUT_VA]);
    assert_eq!(call(&mut engine, &mut state, "MAPILogon"), 0);
    let second = read_back::<u64>(&mut engine, OUT_VA);
    assert_ne!(first, 0, "a session handle is never zero");
    assert_ne!(first, second, "each logon gets its own handle");
    assert_eq!(state.mapi().session_count(), 2);

    // Logoff retires exactly the handle it is given.
    set_args(&mut engine, [first, 0, 0, 0], &[]);
    assert_eq!(call(&mut engine, &mut state, "MAPILogoff"), 0);
    assert_eq!(state.mapi().session_count(), 1);
    assert!(!state.mapi().is_open(first));
    assert!(state.mapi().is_open(second));

    // Logging off a handle that is gone reports MAPI_E_INVALID_SESSION.
    set_args(&mut engine, [first, 0, 0, 0], &[]);
    assert_eq!(
        call(&mut engine, &mut state, "MAPILogoff"),
        u64::from(MAPI_E_INVALID_SESSION)
    );

    // A logon with nowhere to write the handle is a failure, and opens nothing.
    set_args(&mut engine, [0, 0, 0, 0], &[0, 0]);
    assert_eq!(
        call(&mut engine, &mut state, "MAPILogon"),
        u64::from(MAPI_E_FAILURE)
    );
    assert_eq!(state.mapi().session_count(), 1);
}

/// Build one ANSI message with every field Simple MAPI reads, and return the guest
/// address of its `MapiMessage`.
fn build_message_a(engine: &mut IcedCpu) -> u64 {
    let subject = ansi_at(engine, STRINGS_VA, "Hi & bye");
    let note = ansi_at(engine, STRINGS_VA + 0x100, "Line one\r\nLine two");
    let alice = ansi_at(engine, STRINGS_VA + 0x200, "alice@example.com");
    let carol_name = ansi_at(engine, STRINGS_VA + 0x300, "Carol");
    let carol = ansi_at(engine, STRINGS_VA + 0x400, "carol@example.com");
    let dave = ansi_at(engine, STRINGS_VA + 0x500, "dave@example.com");
    let origin = ansi_at(engine, STRINGS_VA + 0x600, "origin@example.com");
    let path = ansi_at(engine, STRINGS_VA + 0x700, r"C:\Docs\report.txt");
    let file_name = ansi_at(engine, STRINGS_VA + 0x800, "report.txt");

    let recip = |class: u32, name: u64, address: u64| MapiRecipDesc {
        ul_reserved: 0,
        ul_recip_class: class,
        lpsz_name: name,
        lpsz_address: address,
        ul_eid_size: 0,
        _pad: [0; 4],
        lp_entry_id: 0,
    };
    let recipients = [
        // MAPI_ORIG: the originator is not a send target and must be skipped.
        recip(MAPI_ORIG, origin, origin),
        recip(MAPI_TO, 0, alice),
        recip(MAPI_CC, carol_name, carol),
        // No address: the name is the addr-spec.
        recip(MAPI_BCC, dave, 0),
    ];
    for (index, desc) in recipients.iter().enumerate() {
        let at = RECIPS_VA + 40 * u64::try_from(index).expect("index fits");
        write_typed_copy(engine, at, *desc).expect("recipient write");
    }
    let file = MapiFileDesc {
        ul_reserved: 0,
        fl_flags: 0,
        n_position: 0,
        _pad: [0; 4],
        lpsz_path_name: path,
        lpsz_file_name: file_name,
        lp_file_type: 0,
    };
    write_typed_copy(engine, FILES_VA, file).expect("file write");

    let message = MapiMessage {
        lpsz_subject: subject,
        lpsz_note_text: note,
        n_recip_count: 4,
        lp_recips: RECIPS_VA,
        n_file_count: 1,
        lp_files: FILES_VA,
        ..empty_message()
    };
    write_typed_copy(engine, MESSAGE_VA, message).expect("message write");
    MESSAGE_VA
}

/// The URL `build_message_a`'s message must compose, shared by the two tests that
/// assert it (through `compose_mailto` and through the handler).
const EXPECTED_URL: &str = "mailto:alice@example.com?cc=carol@example.com\
                            &bcc=dave@example.com&subject=Hi%20%26%20bye\
                            &body=Line%20one%0D%0ALine%20two";

#[test]
fn send_mail_parses_the_message_and_composes_a_mailto_url() {
    let mut engine = test_engine();
    let mut state = test_state();
    let message = build_message_a(&mut engine);

    // The parsed request is what a send hands to the composer.
    let request = read_message(&mut engine, message, false).expect("message parses");
    assert_eq!(request.subject, "Hi & bye");
    assert_eq!(request.note_text, "Line one\r\nLine two");
    assert_eq!(
        request.recipients,
        vec![
            Recipient {
                class: MAPI_TO,
                address: "alice@example.com".to_owned(),
            },
            Recipient {
                class: MAPI_CC,
                address: "carol@example.com".to_owned(),
            },
            Recipient {
                class: MAPI_BCC,
                address: "dave@example.com".to_owned(),
            },
        ],
        "MAPI_ORIG is not a send target, and an address wins over a display name"
    );
    assert_eq!(
        request.attachments,
        vec![Attachment {
            path: r"C:\Docs\report.txt".to_owned(),
            file_name: "report.txt".to_owned(),
        }]
    );

    // …and the URL keeps every part in its own field, encoded.
    assert_eq!(compose_mailto(&request), EXPECTED_URL);

    // The handler itself succeeds and records what it composed.
    set_args(&mut engine, [0, 0, message, 0], &[0]);
    assert_eq!(call(&mut engine, &mut state, "MAPISendMail"), 0);
    assert_eq!(state.mapi().last_delivered(), Some(EXPECTED_URL));
}

#[test]
fn send_mail_w_reads_the_wide_message() {
    let mut engine = test_engine();
    let mut state = test_state();
    let subject = wide_at(&mut engine, STRINGS_VA, "Résumé");
    let note = wide_at(&mut engine, STRINGS_VA + 0x100, "wide text");
    let to = wide_at(&mut engine, STRINGS_VA + 0x200, "alice@example.com");
    let desc = MapiRecipDesc {
        ul_reserved: 0,
        ul_recip_class: MAPI_TO,
        lpsz_name: 0,
        lpsz_address: to,
        ul_eid_size: 0,
        _pad: [0; 4],
        lp_entry_id: 0,
    };
    write_typed_copy(&mut engine, RECIPS_VA, desc).expect("recipient write");
    let message = MapiMessage {
        lpsz_subject: subject,
        lpsz_note_text: note,
        n_recip_count: 1,
        lp_recips: RECIPS_VA,
        ..empty_message()
    };
    write_typed_copy(&mut engine, MESSAGE_VA, message).expect("message write");

    // The same layout, read as `MapiMessageW`: the two differ only in the strings.
    set_args(&mut engine, [0, 0, MESSAGE_VA, 0], &[0]);
    assert_eq!(call(&mut engine, &mut state, "MAPISendMailW"), 0);
    // "é" is C3 A9 in UTF-8, so it is percent-encoded byte-wise.
    assert_eq!(
        state.mapi().last_delivered(),
        Some("mailto:alice@example.com?subject=R%C3%A9sum%C3%A9&body=wide%20text")
    );
}

#[test]
fn send_mail_rejects_a_bad_message_and_a_stale_session() {
    let mut engine = test_engine();
    let mut state = test_state();

    // NULL message.
    set_args(&mut engine, [0, 0, 0, 0], &[0]);
    assert_eq!(
        call(&mut engine, &mut state, "MAPISendMail"),
        u64::from(MAPI_E_INVALID_MESSAGE)
    );

    // A recipient array that is not there.
    let message = MapiMessage {
        n_recip_count: 2,
        lp_recips: 0,
        ..empty_message()
    };
    write_typed_copy(&mut engine, MESSAGE_VA, message).expect("message write");
    set_args(&mut engine, [0, 0, MESSAGE_VA, 0], &[0]);
    assert_eq!(
        call(&mut engine, &mut state, "MAPISendMail"),
        u64::from(MAPI_E_INVALID_RECIPS)
    );

    // An unknown recipient class.
    let bad = MapiRecipDesc {
        ul_reserved: 0,
        ul_recip_class: 7,
        lpsz_name: 0,
        lpsz_address: 0,
        ul_eid_size: 0,
        _pad: [0; 4],
        lp_entry_id: 0,
    };
    write_typed_copy(&mut engine, RECIPS_VA, bad).expect("recipient write");
    let message = MapiMessage {
        n_recip_count: 1,
        lp_recips: RECIPS_VA,
        ..empty_message()
    };
    write_typed_copy(&mut engine, MESSAGE_VA, message).expect("message write");
    set_args(&mut engine, [0, 0, MESSAGE_VA, 0], &[0]);
    assert_eq!(
        call(&mut engine, &mut state, "MAPISendMail"),
        u64::from(MAPI_E_BAD_RECIPTYPE)
    );

    // A nonzero session handle that was never logged on. `lhSession = 0` is the
    // implicit session and stays legal; a stale handle is not.
    let message = empty_message();
    write_typed_copy(&mut engine, MESSAGE_VA, message).expect("message write");
    set_args(&mut engine, [0xdead_beef, 0, MESSAGE_VA, 0], &[0]);
    assert_eq!(
        call(&mut engine, &mut state, "MAPISendMail"),
        u64::from(MAPI_E_INVALID_SESSION)
    );
}

#[test]
fn resolve_name_echoes_the_name_and_free_buffer_releases_it() {
    let mut engine = test_engine();
    let mut state = test_state();
    let name = ansi_at(&mut engine, STRINGS_VA, "alice@example.com");

    set_args(&mut engine, [0, 0, name, 0], &[0, OUT_VA]);
    assert_eq!(call(&mut engine, &mut state, "MAPIResolveName"), 0);
    let desc_va = read_back::<u64>(&mut engine, OUT_VA);
    assert_ne!(desc_va, 0, "the recipient descriptor is allocated");
    let desc = read_back::<MapiRecipDesc>(&mut engine, desc_va);
    assert_eq!(desc.ul_recip_class, MAPI_TO);
    assert_eq!(desc.ul_eid_size, 0);
    assert_eq!(desc.lp_entry_id, 0);
    let resolved =
        crate::guest_string::read_ansi_lossy(&mut engine, desc.lpsz_name, 64).expect("name");
    assert_eq!(resolved, "alice@example.com");
    let address =
        crate::guest_string::read_ansi_lossy(&mut engine, desc.lpsz_address, 64).expect("address");
    assert_eq!(address, "alice@example.com");

    // MAPIFreeBuffer releases it, and a second free (or a NULL free) is harmless.
    set_args(&mut engine, [desc_va, 0, 0, 0], &[]);
    assert_eq!(call(&mut engine, &mut state, "MAPIFreeBuffer"), 0);
    set_args(&mut engine, [desc_va, 0, 0, 0], &[]);
    assert_eq!(call(&mut engine, &mut state, "MAPIFreeBuffer"), 0);
    set_args(&mut engine, [0, 0, 0, 0], &[]);
    assert_eq!(call(&mut engine, &mut state, "MAPIFreeBuffer"), 0);

    // An empty name has nothing to resolve, and no out-pointer is a failure.
    let empty = ansi_at(&mut engine, STRINGS_VA + 0x100, "");
    set_args(&mut engine, [0, 0, empty, 0], &[0, OUT_VA]);
    assert_eq!(
        call(&mut engine, &mut state, "MAPIResolveName"),
        u64::from(MAPI_E_UNKNOWN_RECIPIENT)
    );
    set_args(&mut engine, [0, 0, name, 0], &[0, 0]);
    assert_eq!(
        call(&mut engine, &mut state, "MAPIResolveName"),
        u64::from(MAPI_E_FAILURE)
    );
}

#[test]
fn extended_entry_points_report_no_profile() {
    let mut engine = test_engine();
    let mut state = test_state();

    set_args(&mut engine, [0, 0, 0, 0], &[]);
    assert_eq!(call(&mut engine, &mut state, "MAPIInitialize"), 0);
    set_args(&mut engine, [0, 0, 0, 0], &[]);
    assert_eq!(call(&mut engine, &mut state, "MAPIUninitialize"), 0);

    // MAPILogonEx: MAPI_E_NOT_FOUND, with the session pointer cleared.
    write_guest(&mut engine, OUT_VA, &0xAA_u64.to_le_bytes());
    set_args(&mut engine, [0, 0, 0, 0], &[OUT_VA]);
    assert_eq!(
        call(&mut engine, &mut state, "MAPILogonEx"),
        MAPI_E_NOT_FOUND
    );
    assert_eq!(read_back::<u64>(&mut engine, OUT_VA), 0);

    // MAPIAdminProfiles: the same absence, on its own out pointer.
    write_guest(&mut engine, OUT_VA, &0xAA_u64.to_le_bytes());
    set_args(&mut engine, [0, OUT_VA, 0, 0], &[]);
    assert_eq!(
        call(&mut engine, &mut state, "MAPIAdminProfiles"),
        MAPI_E_NOT_FOUND
    );
    assert_eq!(read_back::<u64>(&mut engine, OUT_VA), 0);

    // MAPIAllocateBuffer / MAPIAllocateMore hand back writable, distinct blocks.
    set_args(&mut engine, [64, OUT_VA, 0, 0], &[]);
    assert_eq!(call(&mut engine, &mut state, "MAPIAllocateBuffer"), 0);
    let buffer = read_back::<u64>(&mut engine, OUT_VA);
    assert_ne!(buffer, 0);
    write_guest(&mut engine, buffer, &[0x11; 64]);
    let mut read_back_bytes = [0_u8; 4];
    crate::guest_memory::read_bytes(&mut engine, buffer, &mut read_back_bytes)
        .expect("the allocated block is readable");
    assert_eq!(read_back_bytes, [0x11; 4]);

    set_args(&mut engine, [32, buffer, OUT_VA, 0], &[]);
    assert_eq!(call(&mut engine, &mut state, "MAPIAllocateMore"), 0);
    let more = read_back::<u64>(&mut engine, OUT_VA);
    assert_ne!(more, 0);
    assert_ne!(more, buffer, "each block has its own address");

    // Both release, and a NULL out-pointer is a parameter error.
    for address in [buffer, more] {
        set_args(&mut engine, [address, 0, 0, 0], &[]);
        assert_eq!(call(&mut engine, &mut state, "MAPIFreeBuffer"), 0);
    }
    set_args(&mut engine, [16, 0, 0, 0], &[]);
    assert_eq!(
        call(&mut engine, &mut state, "MAPIAllocateBuffer"),
        MAPI_E_INVALID_PARAMETER
    );
}

#[test]
fn read_side_reports_the_empty_store() {
    let mut engine = test_engine();
    let mut state = test_state();

    set_args(&mut engine, [0, 0, 0, 0], &[0, 0, OUT_VA]);
    assert_eq!(
        call(&mut engine, &mut state, "MAPIFindNext"),
        u64::from(MAPI_E_NO_MESSAGES)
    );
    for export in ["MAPIReadMail", "MAPISaveMail", "MAPIDeleteMail"] {
        set_args(&mut engine, [0, 0, 0, 0], &[0, 0, OUT_VA]);
        assert_eq!(
            call(&mut engine, &mut state, export),
            u64::from(MAPI_E_INVALID_MESSAGE),
            "{export} on an empty store"
        );
    }
    for export in ["MAPIAddress", "MAPIDetails"] {
        set_args(&mut engine, [0, 0, 0, 0], &[0, 0, 0, 0]);
        assert_eq!(
            call(&mut engine, &mut state, export),
            u64::from(MAPI_E_NOT_SUPPORTED),
            "{export} needs an address book"
        );
    }
}

#[test]
fn send_documents_puts_the_paths_in_the_note_text() {
    let mut engine = test_engine();
    let mut state = test_state();
    let delim = ansi_at(&mut engine, STRINGS_VA, ";");
    let paths = ansi_at(
        &mut engine,
        STRINGS_VA + 0x100,
        r"C:\Docs\a.txt;C:\Docs\b.txt",
    );
    let names = ansi_at(&mut engine, STRINGS_VA + 0x200, "a.txt;b.txt");

    set_args(&mut engine, [0, delim, paths, names], &[0]);
    assert_eq!(call(&mut engine, &mut state, "MAPISendDocuments"), 0);
    assert_eq!(
        state.mapi().last_delivered(),
        Some(
            "mailto:?subject=a.txt%2C%20b.txt\
             &body=C%3A%5CDocs%5Ca.txt%0D%0AC%3A%5CDocs%5Cb.txt"
        )
    );

    // No document at all is not a message.
    set_args(&mut engine, [0, 0, 0, 0], &[0]);
    assert_eq!(
        call(&mut engine, &mut state, "MAPISendDocuments"),
        u64::from(MAPI_E_FAILURE)
    );
}

#[test]
fn every_export_dispatches_case_insensitively() {
    let mut engine = test_engine();
    let mut state = test_state();
    assert_eq!(EXPORTS.len(), 19, "the Simple MAPI + extended export set");
    for export in EXPORTS {
        let upper = export.to_ascii_uppercase();
        let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
        assert!(
            dispatch_mapi32(&mut ctx, &upper).is_ok_and(|result| result.is_some()),
            "{export} is not claimed by dispatch_mapi32"
        );
    }
    let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
    assert!(
        dispatch_mapi32(&mut ctx, "MapNoSuchExport")
            .expect("an unknown name is not an error")
            .is_none()
    );
}

#[test]
fn percent_encoding_keeps_only_unreserved_characters() {
    assert_eq!(
        percent_encode("alice@example.com", true),
        "alice@example.com"
    );
    // In an hfield the `@` is not special, so it is encoded.
    assert_eq!(percent_encode("a@b.c", false), "a%40b.c");
    // URL syntax in a value must never reach the client as syntax.
    assert_eq!(
        percent_encode("x&b=1?c#d,e;f", false),
        "x%26b%3D1%3Fc%23d%2Ce%3Bf"
    );
    assert_eq!(
        percent_encode("a,b", true),
        "a%2Cb",
        "`,` separates recipients"
    );
    assert_eq!(percent_encode("ü", false), "%C3%BC");
    assert_eq!(percent_encode("a b", false), "a%20b");
    assert_eq!(percent_encode("-._~", false), "-._~");
}

#[test]
fn an_over_long_body_is_clamped_with_a_marker() {
    let request = ComposeRequest {
        note_text: "x".repeat(MAX_NOTE_CHARS + 1),
        ..ComposeRequest::default()
    };
    assert!(
        compose_mailto(&request).contains("%5Btruncated%20by%20WIE%5D"),
        "a clamped body says so"
    );
    let request = ComposeRequest {
        note_text: "short".to_owned(),
        ..ComposeRequest::default()
    };
    assert!(!compose_mailto(&request).contains("truncated"));
}

#[test]
fn delivery_captures_under_test_and_can_be_switched_off() {
    assert_eq!(
        MailDelivery::from_setting(None, true),
        MailDelivery::Capture,
        "a test build never launches a mail client"
    );
    assert_eq!(
        MailDelivery::from_setting(Some("host"), true),
        MailDelivery::Capture,
        "the setting cannot override the test build"
    );
    assert_eq!(MailDelivery::from_setting(None, false), MailDelivery::Host);
    assert_eq!(
        MailDelivery::from_setting(Some("host"), false),
        MailDelivery::Host
    );
    for off in ["capture", "NONE", " null ", "0", "off"] {
        assert_eq!(
            MailDelivery::from_setting(Some(off), false),
            MailDelivery::Capture,
            "{off} must suppress the launch"
        );
    }
}

#[test]
fn the_session_table_is_bounded() {
    let mut engine = test_engine();
    let mut state = test_state();
    for _ in 0..MAX_SESSIONS {
        set_args(&mut engine, [0, 0, 0, 0], &[0, OUT_VA]);
        assert_eq!(call(&mut engine, &mut state, "MAPILogon"), 0);
    }
    assert_eq!(state.mapi().session_count(), MAX_SESSIONS);
    set_args(&mut engine, [0, 0, 0, 0], &[0, OUT_VA]);
    assert_eq!(
        call(&mut engine, &mut state, "MAPILogon"),
        u64::from(MAPI_E_TOO_MANY_SESSIONS)
    );
}

#[test]
fn the_url_history_is_bounded_too() {
    let mut engine = test_engine();
    let mut state = test_state();
    for index in 0..=MAX_RECORDED {
        let subject = ansi_at(&mut engine, STRINGS_VA, &format!("message {index}"));
        let message = MapiMessage {
            lpsz_subject: subject,
            ..empty_message()
        };
        write_typed_copy(&mut engine, MESSAGE_VA, message).expect("message write");
        set_args(&mut engine, [0, 0, MESSAGE_VA, 0], &[0]);
        assert_eq!(call(&mut engine, &mut state, "MAPISendMail"), 0);
    }
    assert_eq!(state.mapi().dropped_urls(), 1);
    assert_eq!(
        state.mapi().last_delivered(),
        Some(&format!("mailto:?subject=message%20{latest}", latest = MAX_RECORDED)[..])
    );
}

/// Only web and mail addresses reach the host: `open` would start a program
/// for a file or an unknown scheme.
#[test]
fn only_web_and_mail_addresses_open_on_the_host() {
    for url in [
        "https://example.com/?a=1",
        "HTTP://example.com",
        "mailto:a@b.c",
    ] {
        assert!(super::open_address(url), "{url}");
    }
    for url in [
        "file:///etc/passwd",
        "/Applications/X.app",
        "x-apple:y",
        "-a",
        "",
    ] {
        assert!(!super::open_address(url), "{url}");
    }
}
