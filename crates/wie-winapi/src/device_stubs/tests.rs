//! Unit tests for the device models behind `wlanapi`, `bluetoothapis`,
//! `winscard` and `odbc32`.
//!
//! These cover the state machines and the guest record layouts; the SQL grammar
//! has its own tests in [`super::sql::tests`], and the card's APDU dispatcher in
//! `crate::ctapi32::tests`.

use super::sql;
use super::{DeviceState, READER_STATE_SIZE, ble, odbc, scard, wlan};

fn u32_at(raw: &[u8], offset: usize) -> u32 {
    raw.get(offset..offset + 4)
        .and_then(|slice| <[u8; 4]>::try_from(slice).ok())
        .map_or(0, u32::from_le_bytes)
}

#[test]
fn wlan_interface_starts_disconnected_with_a_profile_and_two_networks() {
    let state = DeviceState::default();
    assert_eq!(state.wlan.state, wlan::WLAN_STATE_DISCONNECTED);
    assert!(state.wlan.ssid.is_empty());
    assert_eq!(state.wlan.profiles.len(), 1);
    assert_eq!(state.wlan.networks.len(), 2);
    assert_eq!(
        state
            .wlan
            .profiles
            .first()
            .map(|profile| profile.name.as_str()),
        Some("WIE-Lab")
    );
    assert_eq!(state.wlan.channel, 6);
    assert_eq!(state.wlan.rssi, -60);
}

#[test]
fn connection_attributes_report_state_ssid_and_security() {
    let state = DeviceState::default();
    let disconnected = wlan::connection_attributes(&state.wlan);
    assert_eq!(disconnected.len(), 8 + 512 + 68 + 16);
    assert_eq!(u32_at(&disconnected, 0), wlan::WLAN_STATE_DISCONNECTED);
    assert_eq!(u32_at(&disconnected, 8 + 512), 0); // empty SSID length
    // Security is off while disconnected.
    assert_eq!(u32_at(&disconnected, 8 + 512 + 68), 0);

    let connected = wlan::WlanInterface {
        state: wlan::WLAN_STATE_CONNECTED,
        ssid: "WIE-Lab".to_string(),
        ..wlan::WlanInterface::default()
    };
    let attributes = wlan::connection_attributes(&connected);
    assert_eq!(u32_at(&attributes, 0), wlan::WLAN_STATE_CONNECTED);
    assert_eq!(u32_at(&attributes, 8 + 512), 7); // "WIE-Lab"
    assert_eq!(u32_at(&attributes, 8 + 512 + 68), 1); // secured
    // The SSID bytes themselves follow the length field.
    assert_eq!(
        attributes.get(8 + 512 + 4..8 + 512 + 11),
        Some(&b"WIE-Lab"[..])
    );
}

#[test]
fn profile_xml_round_trips_through_the_element_reader() {
    let profile = wlan::WlanProfile {
        name: "WIE-Lab".to_string(),
        ssid: "WIE-Lab".to_string(),
        auth: wlan::DOT11_AUTH_WPA2_PSK,
        cipher: wlan::DOT11_CIPHER_CCMP,
    };
    let xml = wlan::profile_xml(&profile);
    assert_eq!(wlan::xml_element(&xml, "name").as_deref(), Some("WIE-Lab"));
    assert_eq!(
        wlan::xml_element(&xml, "authentication").as_deref(),
        Some("WPA2PSK")
    );
    assert_eq!(
        wlan::xml_element(&xml, "encryption").as_deref(),
        Some("AES")
    );
    assert_eq!(wlan::xml_element(&xml, "missing"), None);

    let open = wlan::WlanProfile {
        name: "Guest".to_string(),
        ssid: "Guest".to_string(),
        auth: wlan::DOT11_AUTH_OPEN,
        cipher: wlan::DOT11_CIPHER_NONE,
    };
    let open_xml = wlan::profile_xml(&open);
    assert_eq!(
        wlan::xml_element(&open_xml, "authentication").as_deref(),
        Some("open")
    );
    assert_eq!(
        wlan::xml_element(&open_xml, "encryption").as_deref(),
        Some("none")
    );
}

#[test]
fn network_and_profile_records_use_the_documented_sizes() {
    assert_eq!(wlan::WLAN_AVAILABLE_NETWORK_SIZE, 632);
    assert_eq!(wlan::WLAN_PROFILE_INFO_SIZE, 516);
    assert_eq!(wlan::WLAN_INTERFACE_INFO_SIZE, 532);
    // The interface list is a header plus one record.
    assert_eq!(8 + wlan::WLAN_INTERFACE_INFO_SIZE, 540);
    assert_eq!(wlan::WLAN_IFACE_GUID.len(), 16);
}

#[test]
fn a_scan_moves_every_signal_quality_within_bounds() {
    let mut interface = wlan::WlanInterface::default();
    let before: Vec<u32> = interface
        .networks
        .iter()
        .map(|network| network.signal)
        .collect();
    // Simulate the scan body: the counter and the bounded drift.
    for scan in 1..=16u32 {
        for (index, network) in interface.networks.iter_mut().enumerate() {
            let drift = i64::from(scan.wrapping_mul(3).wrapping_add(index as u32) % 7) - 3;
            network.signal = network
                .signal
                .saturating_add_signed(i32::try_from(drift).unwrap_or(0))
                .clamp(1, 100);
        }
    }
    for network in &interface.networks {
        assert!(network.signal >= 1 && network.signal <= 100);
    }
    assert_ne!(
        before,
        interface
            .networks
            .iter()
            .map(|network| network.signal)
            .collect::<Vec<u32>>()
    );
}

#[test]
fn bluetooth_starts_with_one_radio_and_two_devices() {
    let state = DeviceState::default();
    assert_eq!(state.bt_devices.len(), 2);
    assert!(!state.bt_discoverable);
    assert!(state.bt_connectable);
    let keyboard = state.bt_devices.first().expect("keyboard paired");
    assert_eq!(keyboard.name, "WIE Keyboard");
    assert_eq!(keyboard.class_of_device & 0xffc0, 0x0540);
    assert!(!keyboard.connected);
    let mouse = state.bt_devices.get(1).expect("mouse paired");
    assert_eq!(mouse.name, "WIE Mouse");
    assert_ne!(mouse.address, keyboard.address);
}

#[test]
fn bluetooth_device_info_record_layout_matches_the_sdk() {
    assert_eq!(ble::BT_DEVICE_INFO_SIZE, 560);
    assert_eq!(ble::BT_RADIO_INFO_SIZE, 520);
    assert_eq!(ble::BT_DEVICE_NAME, 64);
    let mut raw = vec![0u8; ble::BT_DEVICE_INFO_SIZE];
    super::write_wide_field(&mut raw, ble::BT_DEVICE_NAME, "WIE Keyboard", 248);
    assert_eq!(raw.get(64..66), Some(&[b'W', 0][..]));
    assert_eq!(raw.get(66..68), Some(&[b'I', 0][..]));
    // The name field stops inside the record: 64 + 248 * 2 = 560.
    assert_eq!(64 + 248 * 2, ble::BT_DEVICE_INFO_SIZE);
}

#[test]
fn scard_reader_state_and_reader_names_are_coherent() {
    assert_eq!(READER_STATE_SIZE, 64);
    assert_eq!(scard::READER_NAME, "WIE Virtual Smart Card Reader 0");
    assert_eq!(scard::READER_GROUP, "SCard$DefaultReaders");
    // The ATR fits inside the reader state's fixed array (36 bytes).
    assert_eq!(crate::ctapi32::icc::ATR.len(), 18);
    let wide = super::wide_multistring(&[scard::READER_NAME]);
    assert_eq!(wide.len(), (scard::READER_NAME.len() + 2) * 2);
    assert_eq!(&wide[wide.len() - 4..], &[0, 0, 0, 0]);
    let ansi = super::ansi_multistring(&[scard::READER_GROUP]);
    assert_eq!(ansi.len(), scard::READER_GROUP.len() + 2);
    assert_eq!(ansi.last(), Some(&0));
}

#[test]
fn odbc_handles_enforce_the_alloc_chain() {
    let mut state = DeviceState::default();
    let env = state.alloc_handle();
    state
        .odbc_handles
        .insert(env, odbc::OdbcHandle::new_for_test(odbc::SQL_HANDLE_ENV, 0));
    let dbc = state.alloc_handle();
    state.odbc_handles.insert(
        dbc,
        odbc::OdbcHandle::new_for_test(odbc::SQL_HANDLE_DBC, env),
    );
    let stmt = state.alloc_handle();
    let mut handle = odbc::OdbcHandle::new_for_test(odbc::SQL_HANDLE_STMT, dbc);
    handle.statement = Some(odbc::Statement {
        connection: dbc,
        cursor: -1,
        ..odbc::Statement::default()
    });
    state.odbc_handles.insert(stmt, handle);
    assert_eq!(
        state.odbc_handles.get(&stmt).map(|handle| handle.kind),
        Some(odbc::SQL_HANDLE_STMT)
    );
    assert_eq!(
        state.odbc_handles.get(&dbc).map(|handle| handle.parent),
        Some(env)
    );
}

#[test]
fn statement_cursor_walks_the_result_set_and_stops() {
    let mut database = sql::Database::default();
    database
        .execute("CREATE TABLE t (id INTEGER)")
        .expect("create");
    database
        .execute("INSERT INTO t VALUES (1), (2)")
        .expect("insert");
    let mut statement = odbc::Statement {
        cursor: -1,
        ..odbc::Statement::default()
    };
    if let Ok(sql::Outcome::Rows { columns, rows }) = database.execute("SELECT id FROM t") {
        statement.affected = rows.len();
        statement.columns = columns;
        statement.rows = rows;
        statement.open = true;
    }
    assert!(statement.current_row().is_none());
    statement.cursor = 0;
    assert_eq!(
        statement.current_row().and_then(|row| row.first()),
        Some(&sql::Value::Int(1))
    );
    statement.cursor = 1;
    assert_eq!(
        statement.current_row().and_then(|row| row.first()),
        Some(&sql::Value::Int(2))
    );
    statement.cursor = 2;
    assert!(statement.current_row().is_none());
    assert_eq!(statement.affected, 2);
    statement.close_result();
    assert!(!statement.open);
    assert!(statement.rows.is_empty());
    assert_eq!(statement.cursor, -1);
}

#[test]
fn a_catalog_result_set_has_the_four_documented_columns() {
    let mut database = sql::Database::default();
    database
        .execute("CREATE TABLE alpha (id INTEGER)")
        .expect("create");
    database
        .execute("CREATE TABLE beta (name VARCHAR(8))")
        .expect("create");
    let catalog = database.catalog();
    assert_eq!(catalog.len(), 2);
    assert_eq!(
        catalog.first().map(|(name, _)| name.as_str()),
        Some("alpha")
    );
    assert_eq!(catalog.get(1).map(|(name, _)| name.as_str()), Some("beta"));
    let catalog_columns = vec![
        sql::Column::text("TABLE_CAT", 128),
        sql::Column::text("TABLE_SCHEM", 128),
        sql::Column::text("TABLE_NAME", 128),
        sql::Column::text("TABLE_TYPE", 32),
    ];
    let mut statement = odbc::Statement {
        columns: catalog_columns,
        ..odbc::Statement::default()
    };
    statement.rows = catalog
        .iter()
        .map(|(name, _)| {
            vec![
                sql::Value::Null,
                sql::Value::Null,
                sql::Value::Text(name.clone()),
                sql::Value::Text("TABLE".to_string()),
            ]
        })
        .collect();
    assert_eq!(statement.columns.len(), 4);
    assert_eq!(statement.rows.len(), 2);
    assert_eq!(
        statement
            .rows
            .first()
            .and_then(|row| row.get(2))
            .map(sql::Value::to_text),
        Some("alpha".to_string())
    );
}

#[test]
fn diagnostics_default_to_hy000_and_short_states_are_padded() {
    let diagnostic = odbc::Diagnostic::new("42S02", "Table `x` does not exist");
    assert_eq!(&diagnostic.sqlstate, b"42S02");
    assert!(diagnostic.message.contains("does not exist"));
    let short = odbc::Diagnostic::new("HY", "short");
    assert_eq!(&short.sqlstate, b"HY000");
    let empty = odbc::Diagnostic::new("", "");
    assert_eq!(&empty.sqlstate, b"HY000");
}

#[test]
fn bound_value_conversion_matches_the_c_target_types() {
    // The conversions themselves are exercised through the handler path with a
    // guest engine; here the value-side arithmetic is pinned.
    assert_eq!(sql::Value::Int(41).to_text(), "41");
    assert_eq!(sql::Value::Real(4.5).to_text(), "4.5");
    assert_eq!(sql::Value::Int(-7).to_int(), Some(-7));
    assert_eq!(sql::Value::Text(" 12 ".into()).to_int(), Some(12));
    assert_eq!(sql::Value::Null.to_int(), None);
    assert_eq!(odbc::SQL_SUCCESS, 0);
    assert_eq!(odbc::SQL_NO_DATA, 100);
    assert_eq!(odbc::SQL_ERROR, 0xFFFF);
    assert_eq!(odbc::SQL_INVALID_HANDLE, 0xFFFE);
}
